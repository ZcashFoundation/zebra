//! Tests for the rules of V7 transactions ([ZIP 248]) that need no signature or proof.
//!
//! The transactions in these tests carry no valid signature or proof, except where a test says
//! so. The tests of the signatures and proofs are in [`signatures`].
//!
//! `zcash_primitives` only builds V7 transactions that follow its rules, so the rejected ones
//! are made from their parts, serialized by that library, and parsed by Zebra.
//!
//! [ZIP 248]: https://zips.z.cash/zip-0248

use std::{collections::HashMap, sync::Arc};

use chrono::{DateTime, Utc};
use orchard::bundle::{BundleVersion, Flags};
use tower::{service_fn, util::BoxCloneService, ServiceExt};

use zcash_primitives::transaction::{
    zip248::{BundleId, BundleType, BundleVariant, CoinbaseBundle, LockboxId, ValuePoolDeltas},
    Authorized, TransactionData, TxVersion, V7ConsensusError,
};
use zcash_protocol::{
    consensus::BranchId,
    value::{ZatBalance, Zatoshis},
};
use zcash_script::script;
use zcash_transparent::{
    address::Script,
    bundle::{self, TxIn, TxOut},
};

use zebra_chain::{
    amount::Amount,
    block::Height,
    parameters::{
        test_networks, testnet::ConfiguredActivationHeights, Network, NetworkUpgrade,
        ShieldedPoolFreezes,
    },
    serialization::ZcashDeserializeInto,
    shielded_pool::ShieldedPool,
    transaction::{
        self, arbitrary::fake_orchard_bundle, LockTime, Transaction, TransparentSigningKey,
        V7Coinbase,
    },
    transparent,
};
use zebra_state as zs;

use crate::{error::TransactionError, BoxError};

use super::{
    super::{
        check, check_block_context_rules, check_common_consensus_rules, v7_bundle_with_sighashes,
        verify_v7_transaction_network_upgrade, BlockContext, BlockRequest, BlockTxVerifier,
        MempoolRequest, MempoolTxVerifier,
    },
    mock_coinbase_transparent_output, mock_transparent_transfer, v5_transactions,
};

pub(crate) mod signatures;

/// A height before NU5, where transactions are not checked for a consensus branch ID.
const CANOPY_HEIGHT: Height = Height(2);

/// The last height before NU8, where NU7 is active.
const NU7_HEIGHT: Height = Height(9);

/// The NU8 activation height.
pub(crate) const NU8_HEIGHT: Height = Height(10);

type TransparentBundle = bundle::Bundle<bundle::Authorized, Zatoshis>;
type SaplingBundle = sapling_crypto::Bundle<sapling_crypto::bundle::Authorized, ZatBalance>;
type OrchardBundle = orchard::Bundle<orchard::bundle::Authorized, ZatBalance>;
type Utxos = HashMap<transparent::OutPoint, transparent::OrderedUtxo>;

/// A Regtest network with Canopy active from height 1, NU7 from height 5 and NU8 from
/// [`NU8_HEIGHT`].
pub(crate) fn network() -> Network {
    test_networks::with_activations(ConfiguredActivationHeights {
        nu7: Some(5),
        nu8: Some(NU8_HEIGHT.0),
        ..Default::default()
    })
}

/// The parts of a hand-made V7 transaction.
pub(crate) struct V7Parts {
    branch_id: BranchId,
    expiry_height: u32,
    /// The value pool deltas, as a bundle type, a bundle variant and a value.
    deltas: Vec<(BundleType, u64, i64)>,
    transparent: Option<TransparentBundle>,
    sapling: Option<SaplingBundle>,
    orchard: Option<OrchardBundle>,
    ironwood: Option<OrchardBundle>,
    coinbase: Option<CoinbaseBundle>,
}

impl Default for V7Parts {
    fn default() -> Self {
        Self {
            branch_id: BranchId::Nu8,
            expiry_height: 0,
            deltas: Vec::new(),
            transparent: None,
            sapling: None,
            orchard: None,
            ironwood: None,
            coinbase: None,
        }
    }
}

impl V7Parts {
    /// Returns the transaction as Zebra parses it, and what `zcash_primitives` says about its
    /// rules.
    ///
    /// `zcash_primitives` only writes deltas that sum to zero. So this writes a transaction whose
    /// fee delta balances the others, and then writes the stated deltas over its deltas.
    pub(crate) fn build(mut self) -> (Arc<Transaction>, Result<(), V7ConsensusError>) {
        let stated_deltas = encode_deltas(&self.deltas);
        let sum: i64 = self.deltas.iter().map(|(_, _, value)| value).sum();
        if sum != 0 {
            let fee =
                |(bundle_type, _, _): &(BundleType, u64, i64)| *bundle_type == BundleType::FEE;
            match self.deltas.iter_mut().find(|delta| fee(delta)) {
                Some((_, _, value)) => *value -= sum,
                None => self.deltas.push(delta(BundleType::FEE, -sum)),
            }
            // A zero delta has no entry.
            self.deltas.retain(|(_, _, value)| *value != 0);
        }
        let balanced_deltas = encode_deltas(&self.deltas);

        let deltas = self
            .deltas
            .into_iter()
            .map(|(bundle_type, variant, value)| {
                let variant = BundleVariant::new(variant).expect("the test variants are small");
                let value =
                    ZatBalance::from_i64(value).expect("the test values are valid balances");
                (BundleId::new(bundle_type, variant), value)
            });
        let deltas = ValuePoolDeltas::from_entries(deltas)
            .expect("the test deltas have one entry for each bundle type");

        let data = TransactionData::<Authorized>::from_parts_with_value_pool_deltas(
            TxVersion::V7,
            self.branch_id,
            0,
            self.expiry_height.into(),
            deltas,
            self.transparent,
            None,
            self.sapling,
            self.orchard,
            self.ironwood,
            self.coinbase,
            Default::default(),
        )
        .expect("the test parts have no retained bundles");

        let mut bytes = Vec::new();
        data.freeze()
            .expect("the test transaction has a valid format")
            .write(&mut bytes)
            .expect("writing to a vector does not fail");
        let start = bytes
            .windows(balanced_deltas.len())
            .position(|window| window == balanced_deltas)
            .expect("the transaction has the balanced deltas");
        bytes.splice(start..start + balanced_deltas.len(), stated_deltas);
        let transaction: Arc<Transaction> = bytes
            .zcash_deserialize_into()
            .expect("Zebra reads a transaction in the V7 format");
        let library_verdict = transaction.check_v7_consensus_rules();

        (transaction, library_verdict)
    }
}

/// Returns the value pool deltas field of a V7 transaction: the number of entries, and each
/// bundle type, variant and value, in ascending order of type.
fn encode_deltas(deltas: &[(BundleType, u64, i64)]) -> Vec<u8> {
    let small = |number: u64| u8::try_from(number).expect("the test numbers take one byte");
    let mut deltas = deltas.to_vec();
    deltas.sort_by_key(|(bundle_type, _, _)| bundle_type.to_u64());

    let mut bytes = vec![small(deltas.len() as u64)];
    for (bundle_type, variant, value) in deltas {
        bytes.extend([small(bundle_type.to_u64()), small(variant)]);
        bytes.extend(value.to_le_bytes());
    }

    bytes
}

/// Returns a delta of the default variant.
fn delta(bundle_type: BundleType, value: i64) -> (BundleType, u64, i64) {
    (bundle_type, BundleVariant::DEFAULT.to_u64(), value)
}

/// Returns the outpoint of a previous output, numbered `id`.
fn outpoint(id: u8) -> bundle::OutPoint {
    bundle::OutPoint::new([id; 32], 0)
}

/// Returns a transparent bundle that spends `inputs` and creates outputs with the values
/// `outputs`.
fn transparent_bundle(inputs: &[bundle::OutPoint], outputs: &[u64]) -> Option<TransparentBundle> {
    // Zebra only parses a null prevout whose script starts with a block height.
    let height_one = Script(script::Code(vec![0x51, 0x00]));

    Some(bundle::Bundle::from_legacy_parts(
        inputs
            .iter()
            .map(|outpoint| TxIn::from_parts(outpoint.clone(), height_one.clone(), u32::MAX))
            .collect(),
        outputs
            .iter()
            .map(|value| TxOut::new(Zatoshis::const_from_u64(*value), Script::default()))
            .collect(),
        bundle::Authorized,
    ))
}

/// Returns an Orchard or Ironwood bundle with two actions, a zeroed proof and zeroed signatures.
fn shielded_bundle(flags: Flags, balance: i64, version: BundleVersion) -> Option<OrchardBundle> {
    Some(fake_orchard_bundle(
        flags,
        ZatBalance::from_i64(balance).expect("the test values are valid balances"),
        2,
        0,
        version,
    ))
}

/// Returns a Sapling bundle with one output of a Mainnet transaction, whose proof and signature
/// are not valid in a V7 transaction.
fn sapling_bundle(balance: i64) -> Option<SaplingBundle> {
    let fixture = v5_transactions(Network::Mainnet.block_iter())
        .find(|tx| tx.sapling_outputs().next().is_some())
        .expect("Mainnet fixtures contain a V5 Sapling output");
    let bundle = fixture.sapling_bundle()?;

    sapling_crypto::Bundle::from_parts(
        Vec::new(),
        bundle.shielded_outputs()[..1].to_vec(),
        ZatBalance::from_i64(balance).expect("the test values are valid balances"),
        *bundle.authorization(),
    )
}

/// Returns the parts of a transaction that follows the V7 rules: it spends one output of
/// 10,000 zatoshis, creates one of 9,000, and states the difference as its fee.
fn valid_spend() -> V7Parts {
    V7Parts {
        deltas: vec![
            delta(BundleType::TRANSPARENT, 1_000),
            delta(BundleType::FEE, -1_000),
        ],
        transparent: transparent_bundle(&[outpoint(1)], &[9_000]),
        ..Default::default()
    }
}

/// Returns the parts of a V7 transaction whose only input has a null prevout, like a coinbase
/// transaction of an earlier version. It has no coinbase bundle, so it is not a coinbase
/// transaction.
pub(crate) fn null_input_spend() -> V7Parts {
    V7Parts {
        transparent: transparent_bundle(&[bundle::OutPoint::NULL], &[9_000]),
        ..valid_spend()
    }
}

/// Returns a coinbase bundle for [`NU8_HEIGHT`] with a subsidy of 1,000 zatoshis.
fn coinbase_bundle() -> Option<CoinbaseBundle> {
    let bundle = CoinbaseBundle::from_parts(
        NU8_HEIGHT.0.into(),
        Zatoshis::const_from_u64(1_000),
        vec![],
        vec![],
        None,
    );
    assert!(bundle.is_some(), "the coinbase bundle is valid");

    bundle
}

/// Returns the parts of a V7 coinbase transaction that pays the subsidy of [`coinbase_bundle`]
/// to one output, and that also spends `inputs`.
pub(crate) fn coinbase(inputs: &[bundle::OutPoint]) -> V7Parts {
    V7Parts {
        expiry_height: NU8_HEIGHT.0,
        deltas: vec![
            delta(BundleType::TRANSPARENT, -1_000),
            delta(BundleType::COINBASE, 1_000),
        ],
        transparent: transparent_bundle(inputs, &[1_000]),
        coinbase: coinbase_bundle(),
        ..Default::default()
    }
}

/// Returns the parts of a V7 coinbase transaction that states `bundle` and `fees`, the total
/// fees of its block, and that also spends `inputs`. Its only output pays what the stated
/// values leave, as `zcash_primitives` requires.
pub(crate) fn coinbase_stating(
    bundle: CoinbaseBundle,
    fees: u64,
    inputs: &[bundle::OutPoint],
) -> V7Parts {
    let coinbase_delta = i64::from(bundle.value_pool_delta(Zatoshis::const_from_u64(fees)));
    let fee_delta = i64::try_from(fees).expect("the test fees are valid amounts");
    let payout = coinbase_delta + fee_delta;

    let mut deltas = vec![
        delta(BundleType::TRANSPARENT, -payout),
        delta(BundleType::COINBASE, coinbase_delta),
    ];
    // A zero delta has no entry.
    if fee_delta != 0 {
        deltas.push(delta(BundleType::FEE, fee_delta));
    }

    V7Parts {
        expiry_height: bundle.block_height().into(),
        deltas,
        transparent: transparent_bundle(
            inputs,
            &[u64::try_from(payout).expect("the test coinbases pay a positive value")],
        ),
        coinbase: Some(bundle),
        ..Default::default()
    }
}

/// Returns the parts of a V7 coinbase transaction with exactly these value pool deltas, output
/// values and Ironwood bundle, whatever `bundle` states. A zero delta gets no entry.
pub(crate) fn coinbase_with_deltas(
    bundle: CoinbaseBundle,
    deltas: &[(BundleType, i64)],
    outputs: &[u64],
    ironwood: Option<OrchardBundle>,
) -> V7Parts {
    V7Parts {
        expiry_height: bundle.block_height().into(),
        deltas: deltas
            .iter()
            .filter(|(_, value)| *value != 0)
            .map(|&(bundle_type, value)| delta(bundle_type, value))
            .collect(),
        transparent: if outputs.is_empty() {
            None
        } else {
            transparent_bundle(&[], outputs)
        },
        ironwood,
        coinbase: Some(bundle),
        ..Default::default()
    }
}

/// Returns a coinbase bundle for `height` that states `subsidy` and `deposits`, which are
/// lockbox identifiers and values, and has no miner data.
pub(crate) fn coinbase_bundle_stating(
    height: Height,
    subsidy: u64,
    deposits: &[(u64, u64)],
) -> CoinbaseBundle {
    let deposits = deposits
        .iter()
        .map(|&(id, value)| {
            (
                LockboxId::new(id).expect("the test identifiers are valid"),
                Zatoshis::const_from_u64(value),
            )
        })
        .collect();

    CoinbaseBundle::from_parts(
        height.0.into(),
        Zatoshis::const_from_u64(subsidy),
        deposits,
        vec![],
        None,
    )
    .expect("the test coinbase bundles have valid fields")
}

/// Returns UTXOs for the outputs that `transaction` spends, each holding `value` zatoshis and
/// locked by `lock_script`.
fn utxos(transaction: &Transaction, value: u64, lock_script: &transparent::Script) -> Utxos {
    transaction
        .spent_outpoints()
        .map(|outpoint| {
            let output = transparent::Output::new(
                value.try_into().expect("the test values are valid amounts"),
                lock_script.clone(),
            );

            (
                outpoint,
                transparent::OrderedUtxo::new(output, Height(1), 1),
            )
        })
        .collect()
}

/// A state service that holds `utxos` and has no nullifiers or anchors to check. Any other
/// request is an error.
fn state(utxos: Arc<Utxos>) -> BoxCloneService<zs::Request, zs::Response, BoxError> {
    BoxCloneService::new(service_fn(move |request: zs::Request| {
        let utxos = utxos.clone();

        async move {
            match request {
                zs::Request::UnspentBestChainUtxo(outpoint) => {
                    Ok(zs::Response::UnspentBestChainUtxo(
                        utxos.get(&outpoint).map(|utxo| utxo.utxo.clone()),
                    ))
                }
                zs::Request::CheckBestChainTipNullifiersAndAnchors(_) => {
                    Ok(zs::Response::ValidBestChainTipNullifiersAndAnchors)
                }
                other => Err(format!("unexpected state request: {other:?}").into()),
            }
        }
    }))
}

/// Returns the verdicts of the block and the mempool transaction verifier, in that order, for
/// `transaction` at `height` when the chain holds `utxos`.
async fn verdicts(
    transaction: &Arc<Transaction>,
    height: Height,
    utxos: Utxos,
) -> [Result<(), TransactionError>; 2] {
    verdicts_with_freezes(
        transaction,
        height,
        utxos,
        ShieldedPoolFreezes::builtin(&network()),
    )
    .await
}

/// Returns the verdicts of [`verdicts`] from verifiers that apply `freezes`.
async fn verdicts_with_freezes(
    transaction: &Arc<Transaction>,
    height: Height,
    utxos: Utxos,
    freezes: ShieldedPoolFreezes,
) -> [Result<(), TransactionError>; 2] {
    let network = network();
    let utxos = Arc::new(utxos);

    let block = BlockTxVerifier::new(&network, state(utxos.clone()))
        .with_shielded_pool_freezes(freezes)
        .oneshot(BlockRequest {
            transaction_hash: transaction.hash(),
            transaction: transaction.clone(),
            known_utxos: utxos.clone(),
            height,
            time: DateTime::<Utc>::MAX_UTC,
        })
        .await
        .map(|_response| ());
    let mempool = MempoolTxVerifier::new_for_tests(&network, state(utxos))
        .with_shielded_pool_freezes(freezes)
        .oneshot(MempoolRequest {
            transaction: transaction.clone().into(),
            height,
        })
        .await
        .map(|_response| ());

    [block, mempool]
}

/// The V7 version rule accepts a V7 transaction from NU8 and at no earlier network upgrade,
/// and the block context rules, which the block verifier runs alone on a transaction that it
/// takes from the mempool, apply it.
#[test]
fn v7_is_a_valid_version_from_nu8() {
    let network = network();
    let (transaction, library_verdict) = valid_spend().build();
    assert_eq!(library_verdict, Ok(()));

    for nu in NetworkUpgrade::iter() {
        let expected = if nu >= NetworkUpgrade::Nu8 {
            Ok(())
        } else {
            Err(TransactionError::UnsupportedByNetworkUpgrade(7, nu))
        };
        assert_eq!(
            verify_v7_transaction_network_upgrade(&transaction, nu),
            expected,
            "{nu:?}"
        );
    }

    // No consensus branch ID is checked before NU5, so there the version rule is the one that
    // rejects the transaction.
    for (height, expected) in [
        (
            CANOPY_HEIGHT,
            Err(TransactionError::UnsupportedByNetworkUpgrade(
                7,
                NetworkUpgrade::Canopy,
            )),
        ),
        (NU8_HEIGHT, Ok(())),
    ] {
        let block = BlockContext {
            height,
            time: DateTime::<Utc>::MAX_UTC,
            network_upgrade: NetworkUpgrade::current(&network, height),
        };
        assert_eq!(
            check_block_context_rules(
                &transaction,
                &block,
                &network,
                &ShieldedPoolFreezes::builtin(&network)
            ),
            expected,
            "{height:?}"
        );
    }
}

/// Both verifiers reject a V7 transaction before NU5, where no branch ID is checked.
#[tokio::test]
async fn v7_transaction_is_rejected_before_branch_ids_are_checked() {
    let network = network();
    let key = TransparentSigningKey::random();
    let lock_script = key.address(network.kind()).script();
    let spent_outpoint = transparent::OutPoint {
        hash: transaction::Hash([1; 32]),
        index: 0,
    };
    let spent_output = transparent::Output::new(
        Amount::try_from(1_000_000).expect("the value is a valid amount"),
        lock_script.clone(),
    );
    let transaction = Arc::new(
        Transaction::signed_transparent_v7(
            &network,
            NU8_HEIGHT,
            &key,
            &[(spent_outpoint, spent_output)],
            &[],
        )
        .expect("the spent output pays the fee"),
    );
    let expected = Err(TransactionError::UnsupportedByNetworkUpgrade(
        7,
        NetworkUpgrade::Canopy,
    ));

    assert_eq!(
        verdicts(
            &transaction,
            CANOPY_HEIGHT,
            utxos(&transaction, 1_000_000, &lock_script)
        )
        .await,
        [expected.clone(), expected]
    );
}

/// A bundle without sighashes is an error, so its signatures can't be skipped.
#[test]
fn v7_bundle_needs_sighashes() {
    assert_eq!(
        v7_bundle_with_sighashes(Some(()), None),
        Err(TransactionError::WrongVersion)
    );
}

/// At NU8, both verifiers still reject a V4 transaction and accept V5 and V6 transactions.
#[tokio::test]
async fn earlier_versions_keep_their_verdicts_at_nu8() {
    let nu8 = NetworkUpgrade::Nu8;
    let expiry_height = (NU8_HEIGHT + 1).expect("the height is valid");

    for (version, expected) in [
        (
            4,
            Err(TransactionError::UnsupportedByNetworkUpgrade(4, nu8)),
        ),
        (5, Ok(())),
        (6, Ok(())),
    ] {
        // The spent output pays the ZIP 317 fee, so the mempool accepts the transaction.
        let (input, output, known_utxos) = mock_transparent_transfer(
            Height(1),
            true,
            0,
            Amount::try_from(10_001).expect("the value is a valid amount"),
        );
        let (inputs, outputs, lock_time) = (vec![input], vec![output], LockTime::unlocked());
        let transaction = Arc::new(match version {
            4 => Transaction::test_v4(inputs, outputs, lock_time, expiry_height),
            5 => Transaction::test_v5(nu8, inputs, outputs, lock_time, expiry_height),
            _ => Transaction::test_v6(nu8, inputs, outputs, lock_time, expiry_height),
        });
        assert_eq!(transaction.version(), version);

        assert_eq!(
            verdicts(&transaction, NU8_HEIGHT, known_utxos).await,
            [expected.clone(), expected],
            "V{version}"
        );
    }
}

/// A V7 transaction that breaks a rule which needs no chain state is rejected by both
/// verifiers, before they look up any output that it spends.
///
/// `zcash_primitives` checks most of these rules, and its error is reported with its text.
/// Zebra checks some of them itself first, and the branch ID before all of them: those cases
/// name Zebra's error.
#[tokio::test]
async fn v7_transaction_that_breaks_a_rule_is_rejected() {
    use TransactionError as Zebra;
    use V7ConsensusError as Library;

    let no_flags = |version| Flags::from_byte(0, version).expect("no flag is a valid flag set");
    let balance = |value| ZatBalance::from_i64(value).expect("the test values are valid balances");
    let ironwood = |flags, balance| shielded_bundle(flags, balance, BundleVersion::ironwood_v3());
    let orchard = |flags, balance| shielded_bundle(flags, balance, BundleVersion::orchard_v3());
    let spend_with_deltas = |deltas| V7Parts {
        deltas,
        ..valid_spend()
    };

    // The name of the case, the transaction, the height it is verified at, what
    // `zcash_primitives` says about it, and the error of the check that Zebra runs before it
    // asks `zcash_primitives`, if there is one.
    let cases: Vec<(&str, V7Parts, Height, Result<(), Library>, Option<Zebra>)> = vec![
        // Rules that only `zcash_primitives` checks.
        (
            "an expiry height above the maximum",
            V7Parts {
                expiry_height: 500_000_000,
                ..valid_spend()
            },
            NU8_HEIGHT,
            Err(Library::InvalidExpiryHeight {
                expiry_height: 500_000_000,
            }),
            None,
        ),
        (
            "a delta for an unregistered bundle type",
            spend_with_deltas(vec![
                delta(BundleType::TRANSPARENT, 1_000),
                delta(BundleType::FEE, -2_000),
                delta(BundleType::new(7).expect("a small bundle type"), 1_000),
            ]),
            NU8_HEIGHT,
            Err(Library::UnregisteredBundleType {
                bundle_type: BundleType::new(7).expect("a small type"),
            }),
            None,
        ),
        (
            "a delta for an unregistered bundle variant",
            spend_with_deltas(vec![
                delta(BundleType::TRANSPARENT, 1_000),
                (BundleType::FEE, 1, -1_000),
            ]),
            NU8_HEIGHT,
            Err(Library::UnregisteredBundleVariant {
                bundle_type: BundleType::FEE,
                bundle_variant: BundleVariant::new(1).expect("a small variant"),
            }),
            None,
        ),
        (
            "a Sapling delta without a Sapling bundle",
            spend_with_deltas(vec![
                delta(BundleType::TRANSPARENT, 1_000),
                delta(BundleType::SAPLING, 1_000),
                delta(BundleType::FEE, -2_000),
            ]),
            NU8_HEIGHT,
            Err(Library::MissingEffectBundle {
                bundle_type: BundleType::SAPLING,
            }),
            None,
        ),
        (
            "a transparent delta without a transparent bundle",
            V7Parts {
                transparent: None,
                ironwood: ironwood(Flags::ENABLED, 0),
                ..valid_spend()
            },
            NU8_HEIGHT,
            Err(Library::MissingEffectBundle {
                bundle_type: BundleType::TRANSPARENT,
            }),
            None,
        ),
        (
            "a positive fee delta",
            spend_with_deltas(vec![
                delta(BundleType::TRANSPARENT, -1_000),
                delta(BundleType::FEE, 1_000),
            ]),
            NU8_HEIGHT,
            Err(Library::NonCoinbaseFeeDeltaPositive {
                value: balance(1_000),
            }),
            None,
        ),
        (
            "deltas that do not sum to zero",
            spend_with_deltas(vec![
                delta(BundleType::TRANSPARENT, 1_000),
                delta(BundleType::FEE, -400),
            ]),
            NU8_HEIGHT,
            Err(Library::ValueImbalance { sum: 600 }),
            None,
        ),
        (
            "a null prevout beside a spend",
            V7Parts {
                transparent: transparent_bundle(&[bundle::OutPoint::NULL, outpoint(1)], &[9_000]),
                ..valid_spend()
            },
            NU8_HEIGHT,
            Err(Library::NullPrevout),
            None,
        ),
        (
            // A coinbase transaction of an earlier version has this shape. A V7 transaction
            // is only a coinbase transaction if it has a coinbase bundle.
            "a null prevout as the only input",
            null_input_spend(),
            NU8_HEIGHT,
            Err(Library::NullPrevout),
            None,
        ),
        (
            "a transparent delta below minus the output total",
            V7Parts {
                deltas: vec![
                    delta(BundleType::TRANSPARENT, -9_001),
                    delta(BundleType::IRONWOOD, 9_500),
                    delta(BundleType::FEE, -499),
                ],
                ironwood: ironwood(Flags::ENABLED, 9_500),
                ..valid_spend()
            },
            NU8_HEIGHT,
            Err(Library::TransparentDeltaMismatch),
            None,
        ),
        (
            "a transparent delta above minus the output total, without inputs",
            V7Parts {
                deltas: vec![
                    delta(BundleType::TRANSPARENT, -8_000),
                    delta(BundleType::IRONWOOD, 9_500),
                    delta(BundleType::FEE, -1_500),
                ],
                transparent: transparent_bundle(&[], &[9_000]),
                ironwood: ironwood(Flags::ENABLED, 9_500),
                ..Default::default()
            },
            NU8_HEIGHT,
            Err(Library::TransparentDeltaMismatch),
            None,
        ),
        // ZIP 233 NSM delta rules: positive delta would mint value; unbalanced NSM delta fails
        // value conservation.
        (
            "a positive ZIP 233 NSM delta",
            spend_with_deltas(vec![
                delta(BundleType::TRANSPARENT, 1_000),
                delta(BundleType::FEE, -1_600),
                delta(BundleType::ZIP233_NSM, 600),
            ]),
            NU8_HEIGHT,
            Err(Library::Zip233DeltaPositive {
                value: balance(600),
            }),
            Some(Zebra::V7NsmAddsValue),
        ),
        (
            "an unbalanced ZIP 233 NSM delta",
            spend_with_deltas(vec![
                delta(BundleType::TRANSPARENT, 1_000),
                delta(BundleType::FEE, -1_000),
                delta(BundleType::ZIP233_NSM, -1),
            ]),
            NU8_HEIGHT,
            Err(Library::ValueImbalance { sum: -1 }),
            None,
        ),
        // Rules that Zebra checks before it asks `zcash_primitives`.
        (
            "no input",
            V7Parts {
                deltas: vec![
                    delta(BundleType::TRANSPARENT, -9_000),
                    delta(BundleType::IRONWOOD, 9_000),
                ],
                transparent: transparent_bundle(&[], &[9_000]),
                ironwood: ironwood(Flags::SPENDS_DISABLED, 9_000),
                ..Default::default()
            },
            NU8_HEIGHT,
            Err(Library::MissingInputSideCondition),
            Some(Zebra::NoInputs),
        ),
        (
            "no output",
            V7Parts {
                transparent: transparent_bundle(&[outpoint(1)], &[]),
                ..valid_spend()
            },
            NU8_HEIGHT,
            Err(Library::MissingOutputSideCondition),
            Some(Zebra::NoOutputs),
        ),
        (
            "an Ironwood bundle with no flag",
            V7Parts {
                ironwood: ironwood(no_flags(BundleVersion::ironwood_v3()), 0),
                ..valid_spend()
            },
            NU8_HEIGHT,
            Err(Library::NoSpendsOrOutputs {
                bundle_type: BundleType::IRONWOOD,
            }),
            Some(Zebra::NotEnoughIronwoodFlags),
        ),
        (
            "an Orchard bundle with no flag",
            V7Parts {
                orchard: orchard(no_flags(BundleVersion::orchard_v3()), 0),
                ..valid_spend()
            },
            NU8_HEIGHT,
            Err(Library::NoSpendsOrOutputs {
                bundle_type: BundleType::ORCHARD,
            }),
            Some(Zebra::NotEnoughOrchardFlags),
        ),
        (
            "a negative Orchard balance",
            V7Parts {
                deltas: vec![
                    delta(BundleType::TRANSPARENT, 1_000),
                    delta(BundleType::ORCHARD, -500),
                    delta(BundleType::FEE, -500),
                ],
                orchard: orchard(Flags::CROSS_ADDRESS_DISABLED, -500),
                ..valid_spend()
            },
            NU8_HEIGHT,
            Err(Library::OrchardPoolBalanceNegative {
                value: balance(-500),
            }),
            Some(Zebra::NegativeOrchardValueBalance),
        ),
        // `zcash_primitives` does not check ZIP 219.
        (
            "a negative Sapling balance",
            V7Parts {
                deltas: vec![
                    delta(BundleType::TRANSPARENT, 1_000),
                    delta(BundleType::SAPLING, -500),
                    delta(BundleType::FEE, -500),
                ],
                sapling: sapling_bundle(-500),
                ..valid_spend()
            },
            NU8_HEIGHT,
            Err(Library::SaplingPoolBalanceNegative {
                value: ZatBalance::from_i64(-500).unwrap(),
            }),
            Some(Zebra::NegativeSaplingValueBalance),
        ),
        // Before NU8. The branch ID is checked first, so a peer that is ahead of this node
        // gets the branch ID error for a transaction that is valid from NU8.
        (
            "the NU8 branch ID before NU8",
            valid_spend(),
            NU7_HEIGHT,
            Ok(()),
            Some(Zebra::WrongConsensusBranchId),
        ),
    ];

    for (name, parts, height, expected_library_verdict, zebra_error) in cases {
        let (transaction, library_verdict) = parts.build();
        assert!(!transaction.is_coinbase(), "{name}");
        assert_eq!(library_verdict, expected_library_verdict, "{name}");

        let expected = zebra_error.unwrap_or_else(|| {
            let library_error = library_verdict.expect_err("these cases break a library rule");
            Zebra::V7ConsensusRule(library_error.to_string())
        });
        assert_eq!(expected.mempool_misbehavior_score(), 100, "{name}");

        // The state holds no output, and both verifiers fail in another way if they ask it
        // for one.
        assert_eq!(
            verdicts(&transaction, height, Utxos::new()).await,
            [Err(expected.clone()), Err(expected)],
            "{name}"
        );
    }
}

/// Both verifiers reject a V7 transaction whose stated transparent delta is not the value of
/// the outputs it spends minus the value of its outputs, whether it spends more or less, and
/// accept it when the two are equal.
///
/// The transaction is built and signed by `zcash_primitives`, and pays that library's fee.
#[tokio::test]
async fn v7_transparent_delta_must_match_the_spent_values() {
    const SPENT_VALUE: u64 = 1_000_000;

    let network = network();
    let key = TransparentSigningKey::random();
    let lock_script = key.address(network.kind()).script();
    let spent_outpoint = transparent::OutPoint {
        hash: transaction::Hash([1; 32]),
        index: 0,
    };
    let spent_output = transparent::Output::new(
        SPENT_VALUE.try_into().expect("the value is a valid amount"),
        lock_script.clone(),
    );
    let transaction = Arc::new(
        Transaction::signed_transparent_v7(
            &network,
            NU8_HEIGHT,
            &key,
            &[(spent_outpoint, spent_output)],
            &[],
        )
        .expect("the spent output pays the fee"),
    );
    assert_eq!(transaction.version(), 7);
    assert_ne!(
        transaction
            .value_pool_deltas()
            .value_delta(BundleType::TRANSPARENT),
        None,
        "the transaction states the fee that it takes from the transparent pool"
    );

    for (spent_value, expected) in [
        (SPENT_VALUE, Ok(())),
        (
            SPENT_VALUE + 1,
            Err(TransactionError::SpentValueDeltaMismatch),
        ),
        (
            SPENT_VALUE - 1,
            Err(TransactionError::SpentValueDeltaMismatch),
        ),
        (
            2 * SPENT_VALUE,
            Err(TransactionError::SpentValueDeltaMismatch),
        ),
    ] {
        assert_eq!(
            verdicts(
                &transaction,
                NU8_HEIGHT,
                utxos(&transaction, spent_value, &lock_script)
            )
            .await,
            [expected.clone(), expected],
            "the chain's output holds {spent_value} zatoshis"
        );
    }
}

/// The transparent delta check compares the stated delta, zero if there is none, with the
/// spent values minus the outputs, and passes every transaction of an earlier version. A
/// transaction whose spent coins are missing fails it.
#[test]
fn v7_transparent_delta_check() {
    // The coins of the first `values.len()` inputs of `transaction`, worth `values`.
    let spent_values = |transaction: &Transaction, values: &[u64]| {
        transaction
            .spent_outpoints()
            .zip(values)
            .map(|(outpoint, value)| {
                let output = transparent::Output::new(
                    (*value)
                        .try_into()
                        .expect("the test values are valid amounts"),
                    transparent::Script::new(&[]),
                );
                (outpoint, transparent::Utxo::new(output, Height(1), false))
            })
            .collect::<HashMap<_, _>>()
    };
    // Spends two outputs, creates 9,000 zatoshis, and states a delta of 1,000.
    let two_inputs = V7Parts {
        transparent: transparent_bundle(&[outpoint(1), outpoint(2)], &[4_000, 5_000]),
        ..valid_spend()
    };
    // Spends one output and creates 9,000 zatoshis, with no stated delta and no fee.
    let no_delta = V7Parts {
        deltas: vec![],
        ..valid_spend()
    };
    // Creates 9,000 zatoshis from an Ironwood bundle, so its transparent delta is negative.
    let unshielding = V7Parts {
        deltas: vec![
            delta(BundleType::TRANSPARENT, -9_000),
            delta(BundleType::IRONWOOD, 9_500),
            delta(BundleType::FEE, -500),
        ],
        transparent: transparent_bundle(&[], &[9_000]),
        ironwood: shielded_bundle(Flags::ENABLED, 9_500, BundleVersion::ironwood_v3()),
        ..Default::default()
    };

    // A transaction, and whether the check passes for each list of spent values.
    let cases: [(&str, V7Parts, &[(&[u64], bool)]); 4] = [
        (
            "one input",
            valid_spend(),
            &[
                (&[10_000], true),
                (&[10_001], false),
                (&[9_999], false),
                (&[9_000], false),
                (&[], false),
            ],
        ),
        (
            "two inputs",
            two_inputs,
            &[(&[2_500, 7_500], true), (&[2_500], false)],
        ),
        ("no delta", no_delta, &[(&[9_000], true), (&[9_001], false)]),
        // It spends no coin, so no spent value can be wrong for it.
        ("a negative delta", unshielding, &[(&[], true)]),
    ];
    for (name, parts, spent_and_verdicts) in cases {
        let (transaction, library_verdict) = parts.build();
        assert_eq!(library_verdict, Ok(()), "{name}");

        for &(spent, passes) in spent_and_verdicts {
            let expected = if passes {
                Ok(())
            } else if spent.len() < transaction.spent_outpoints().count() {
                Err(TransactionError::TransparentInputNotFound)
            } else {
                Err(TransactionError::SpentValueDeltaMismatch)
            };
            assert_eq!(
                check::transparent_delta_matches_spent_coins(
                    &transaction,
                    &spent_values(&transaction, spent)
                ),
                expected,
                "{name}, spent values {spent:?}"
            );
        }
    }

    // A V6 transaction states no delta, so no spent value is wrong for it.
    let (input, output, _) = mock_transparent_transfer(
        Height(1),
        true,
        0,
        Amount::try_from(10_000).expect("the value is a valid amount"),
    );
    let v6 = Transaction::test_v6(
        NetworkUpgrade::Nu8,
        vec![input],
        vec![output],
        LockTime::unlocked(),
        NU8_HEIGHT,
    );
    for spent in [&[][..], &[1], &[10_000]] {
        assert_eq!(
            check::transparent_delta_matches_spent_coins(&v6, &spent_values(&v6, spent)),
            Ok(())
        );
    }
}

/// A V7 transaction with an Ironwood bundle that follows the rules, but has a zeroed proof and
/// zeroed signatures, is only rejected where they are verified.
///
/// It runs on the shared runtime because it reaches the Halo2 verifier, whose batch worker lives
/// on the runtime that first uses it.
#[test]
fn v7_transaction_with_zeroed_ironwood_proof_and_signatures_is_rejected() {
    let (transaction, library_verdict) = V7Parts {
        // The fee of two actions, so the mempool's fee checks pass.
        deltas: vec![
            delta(BundleType::IRONWOOD, 10_000),
            delta(BundleType::FEE, -10_000),
        ],
        ironwood: shielded_bundle(Flags::ENABLED, 10_000, BundleVersion::ironwood_v3()),
        ..Default::default()
    }
    .build();
    assert_eq!(library_verdict, Ok(()));

    assert_eq!(
        zebra_test::MULTI_THREADED_RUNTIME.block_on(verdicts(
            &transaction,
            NU8_HEIGHT,
            Utxos::new()
        )),
        [
            Err(TransactionError::Halo2VerificationFailed),
            Err(TransactionError::Halo2VerificationFailed)
        ],
    );
}

/// The block transaction verifier accepts a V7 coinbase transaction that follows the coinbase
/// rules from NU8, and rejects one that breaks a rule with the error of that rule. The mempool
/// rejects every one of them, like any coinbase transaction. A V6 coinbase transaction stays
/// valid from NU8.
///
/// The transaction verifier does not compare the values that a coinbase bundle states with the
/// block's: the block's subsidy checks do, and `block::tests::nu8` tests them.
#[tokio::test]
async fn v7_coinbase_follows_the_coinbase_rules() {
    use TransactionError as Zebra;
    use V7ConsensusError as Library;

    let network = network();
    let library = |error: Library| Zebra::V7ConsensusRule(error.to_string());
    let next_height = (NU8_HEIGHT + 1).expect("the height is valid");

    // Coinbase transactions that `zcash_primitives` builds. Each states a subsidy of 1,000
    // zatoshis and pays it to one output.
    let subsidy = Amount::try_from(1_000).expect("the value is a valid amount");
    let built = |coinbase: V7Coinbase| {
        Arc::new(
            Transaction::v7_coinbase(&network, &coinbase)
                .expect("zcash_primitives builds the test coinbase"),
        )
    };
    let transparent_payout = |height| {
        built(V7Coinbase {
            height,
            block_subsidy: subsidy,
            transparent_outputs: vec![(
                TransparentSigningKey::random().address(network.kind()),
                subsidy,
            )],
            ..Default::default()
        })
    };
    let for_next_height = transparent_payout(next_height);

    // Coinbase transactions that `zcash_primitives` does not build, with what it says about
    // their rules.
    let made = |parts: V7Parts, expected_library_verdict: Result<(), Library>| {
        let (transaction, library_verdict) = parts.build();
        assert_eq!(library_verdict, expected_library_verdict);

        transaction
    };
    let transparent_inputs = Library::CoinbaseTransparentInputs { tx_in_count: 1 };
    let orchard_outputs_only = Flags::from_byte(0b10, BundleVersion::orchard_v3())
        .expect("the outputs flag is a valid Orchard flag set");
    let unassigned_lockbox = Library::UnregisteredLockboxId {
        lockbox_id: LockboxId::new(2).expect("the identifier is valid"),
    };
    let expiry_mismatch = Library::CoinbaseExpiryHeightMismatch {
        expiry_height: next_height.0.into(),
        block_height: NU8_HEIGHT.0.into(),
    };

    // The name of the case, the coinbase transaction, the height that it is verified at, and
    // the verdict of the block transaction verifier.
    let cases: Vec<(&str, Arc<Transaction>, Height, Result<(), Zebra>)> = vec![
        (
            "a built coinbase",
            transparent_payout(NU8_HEIGHT),
            NU8_HEIGHT,
            Ok(()),
        ),
        (
            "a hand-made coinbase",
            made(coinbase(&[]), Ok(())),
            NU8_HEIGHT,
            Ok(()),
        ),
        (
            "a coinbase that spends an output",
            made(coinbase(&[outpoint(1)]), Err(transparent_inputs.clone())),
            NU8_HEIGHT,
            Err(library(transparent_inputs.clone())),
        ),
        (
            "a coinbase with the input of an earlier version's coinbase",
            made(
                coinbase(&[bundle::OutPoint::NULL]),
                Err(transparent_inputs.clone()),
            ),
            NU8_HEIGHT,
            Err(library(transparent_inputs)),
        ),
        (
            "a coinbase with a ZIP 233 amount",
            made(
                V7Parts {
                    deltas: vec![
                        delta(BundleType::TRANSPARENT, -900),
                        delta(BundleType::COINBASE, 1_000),
                        delta(BundleType::ZIP233_NSM, -100),
                    ],
                    transparent: transparent_bundle(&[], &[900]),
                    ..coinbase(&[])
                },
                Ok(()),
            ),
            NU8_HEIGHT,
            Ok(()),
        ),
        (
            "a coinbase removing all of its subsidy with no other output",
            made(
                V7Parts {
                    deltas: vec![
                        delta(BundleType::COINBASE, 1_000),
                        delta(BundleType::ZIP233_NSM, -1_000),
                    ],
                    transparent: None,
                    ..coinbase(&[])
                },
                Ok(()),
            ),
            NU8_HEIGHT,
            Ok(()),
        ),
        (
            "a coinbase with a positive ZIP 233 NSM delta",
            made(
                V7Parts {
                    deltas: vec![
                        delta(BundleType::TRANSPARENT, -1_100),
                        delta(BundleType::COINBASE, 1_000),
                        delta(BundleType::ZIP233_NSM, 100),
                    ],
                    transparent: transparent_bundle(&[], &[1_100]),
                    ..coinbase(&[])
                },
                Err(Library::Zip233DeltaPositive {
                    value: ZatBalance::from_i64(100).unwrap(),
                }),
            ),
            NU8_HEIGHT,
            Err(Zebra::V7NsmAddsValue),
        ),
        (
            "a coinbase that pays a Sapling output",
            made(
                V7Parts {
                    deltas: vec![
                        delta(BundleType::SAPLING, -1_000),
                        delta(BundleType::COINBASE, 1_000),
                    ],
                    transparent: None,
                    sapling: sapling_bundle(-1_000),
                    ..coinbase(&[])
                },
                Err(Library::CoinbaseSaplingOutputs { output_count: 1 }),
            ),
            NU8_HEIGHT,
            Err(Zebra::NegativeSaplingValueBalance),
        ),
        (
            "a coinbase with a Sapling output and no Sapling balance",
            made(
                V7Parts {
                    sapling: sapling_bundle(0),
                    ..coinbase(&[])
                },
                Err(Library::CoinbaseSaplingOutputs { output_count: 1 }),
            ),
            NU8_HEIGHT,
            Err(Zebra::CoinbaseHasSaplingOutputs),
        ),
        (
            "a coinbase with Orchard actions",
            made(
                V7Parts {
                    orchard: shielded_bundle(orchard_outputs_only, 0, BundleVersion::orchard_v3()),
                    ..coinbase(&[])
                },
                Err(Library::CoinbaseOrchardActions),
            ),
            NU8_HEIGHT,
            Err(Zebra::CoinbaseHasOrchardActions),
        ),
        (
            "a coinbase with an Ironwood bundle that enables spends",
            made(
                V7Parts {
                    ironwood: shielded_bundle(Flags::ENABLED, 0, BundleVersion::ironwood_v3()),
                    ..coinbase(&[])
                },
                Err(Library::CoinbaseEnableSpendsOrchardSet),
            ),
            NU8_HEIGHT,
            Err(library(Library::CoinbaseEnableSpendsOrchardSet)),
        ),
        (
            "a coinbase whose expiry height is not the height that it states",
            made(
                V7Parts {
                    expiry_height: next_height.0,
                    ..coinbase(&[])
                },
                Err(expiry_mismatch.clone()),
            ),
            NU8_HEIGHT,
            Err(library(expiry_mismatch)),
        ),
        (
            "a built coinbase for the next height",
            for_next_height.clone(),
            NU8_HEIGHT,
            Err(Zebra::CoinbaseExpiryBlockHeight {
                expiry_height: Some(next_height),
                block_height: NU8_HEIGHT,
                transaction_hash: for_next_height.hash(),
            }),
        ),
        (
            "a coinbase with a deposit into an unassigned lockbox",
            made(
                coinbase_stating(
                    coinbase_bundle_stating(NU8_HEIGHT, 1_000, &[(2, 100)]),
                    0,
                    &[],
                ),
                Err(unassigned_lockbox.clone()),
            ),
            NU8_HEIGHT,
            Err(library(unassigned_lockbox)),
        ),
        // Before NU8. The branch ID is checked first.
        (
            "a coinbase with the NU8 branch ID before NU8",
            made(
                coinbase_stating(coinbase_bundle_stating(NU7_HEIGHT, 1_000, &[]), 0, &[]),
                Ok(()),
            ),
            NU7_HEIGHT,
            Err(Zebra::WrongConsensusBranchId),
        ),
    ];

    for (name, transaction, height, expected) in cases {
        assert_eq!(transaction.version(), 7, "{name}");
        assert!(transaction.is_coinbase(), "{name}");
        if let Err(error) = &expected {
            assert_eq!(error.mempool_misbehavior_score(), 100, "{name}");
        }

        // The state holds no output, and both verifiers fail in another way if they ask it
        // for one.
        assert_eq!(
            verdicts(&transaction, height, Utxos::new()).await,
            [expected, Err(Zebra::CoinbaseInMempool)],
            "{name}"
        );
    }

    // The mock input's script is too short at this height, where the height takes one byte.
    let (_, output) = mock_coinbase_transparent_output(NU8_HEIGHT);
    let input = transparent::Input::Coinbase {
        height: NU8_HEIGHT,
        data: vec![0],
        sequence: u32::MAX,
    };
    let v6_coinbase = Arc::new(Transaction::test_v6(
        NetworkUpgrade::Nu8,
        vec![input],
        vec![output],
        LockTime::unlocked(),
        NU8_HEIGHT,
    ));
    assert_eq!(
        verdicts(&v6_coinbase, NU8_HEIGHT, Utxos::new()).await,
        [Ok(()), Err(TransactionError::CoinbaseInMempool)],
    );
}

/// From a pool's freeze height, both verifiers reject a V7 transaction with a bundle and a value
/// pool delta in that pool, coinbase transactions included, without penalizing the peer that
/// sent it, and the freeze still applies after a later network upgrade. The block context rules,
/// which the block verifier runs alone on a transaction from the mempool, reject it too. They
/// accept it below the freeze height, and when only other pools are frozen.
///
/// The bundles have zeroed proofs and signatures, which the verifiers would reject if they
/// reached them: the freeze rejects the transactions first.
#[tokio::test]
async fn v7_transactions_in_a_frozen_pool_are_rejected() {
    let network = network();
    let block = BlockContext {
        height: NU8_HEIGHT,
        time: DateTime::<Utc>::MAX_UTC,
        network_upgrade: NetworkUpgrade::Nu8,
    };
    let after_nu8 = (NU8_HEIGHT + 1).expect("the height is valid");
    let frozen_from =
        |pool, height| ShieldedPoolFreezes::default().with_configured_height(pool, height);

    // The name of the case, the pool it has a component in, and the transaction.
    let cases = [
        (
            "a Sapling withdrawal",
            ShieldedPool::Sapling,
            V7Parts {
                deltas: vec![
                    delta(BundleType::TRANSPARENT, 1_000),
                    delta(BundleType::SAPLING, 500),
                    delta(BundleType::FEE, -1_500),
                ],
                sapling: sapling_bundle(500),
                ..valid_spend()
            },
        ),
        (
            "an Orchard withdrawal",
            ShieldedPool::Orchard,
            V7Parts {
                deltas: vec![
                    delta(BundleType::ORCHARD, 10_000),
                    delta(BundleType::FEE, -10_000),
                ],
                orchard: shielded_bundle(
                    Flags::CROSS_ADDRESS_DISABLED,
                    10_000,
                    BundleVersion::orchard_v3(),
                ),
                ..Default::default()
            },
        ),
        (
            "an Ironwood spend",
            ShieldedPool::Ironwood,
            V7Parts {
                deltas: vec![
                    delta(BundleType::IRONWOOD, 10_000),
                    delta(BundleType::FEE, -10_000),
                ],
                ironwood: shielded_bundle(Flags::ENABLED, 10_000, BundleVersion::ironwood_v3()),
                ..Default::default()
            },
        ),
        (
            "a coinbase with an Ironwood output",
            ShieldedPool::Ironwood,
            coinbase_with_deltas(
                coinbase_bundle_stating(NU8_HEIGHT, 1_000, &[]),
                &[
                    (BundleType::COINBASE, 1_000),
                    (BundleType::IRONWOOD, -1_000),
                ],
                &[],
                shielded_bundle(Flags::SPENDS_DISABLED, -1_000, BundleVersion::ironwood_v3()),
            ),
        ),
    ];

    for (name, pool, parts) in cases {
        let (transaction, library_verdict) = parts.build();
        assert_eq!(library_verdict, Ok(()), "{name}");
        assert!(transaction.uses_shielded_pool(pool), "{name}");

        // Frozen at the transaction's height, and from a height before NU8 activated.
        for freeze_height in [NU8_HEIGHT, CANOPY_HEIGHT] {
            let frozen = TransactionError::FrozenShieldedPool {
                pool,
                freeze_height,
            };
            assert_eq!(frozen.mempool_misbehavior_score(), 0, "{name}");

            let freezes = frozen_from(pool, freeze_height);
            let expected_mempool_verdict = if transaction.is_coinbase() {
                Err(TransactionError::CoinbaseInMempool)
            } else {
                Err(frozen.clone())
            };
            assert_eq!(
                verdicts_with_freezes(&transaction, NU8_HEIGHT, Utxos::new(), freezes).await,
                [Err(frozen.clone()), expected_mempool_verdict],
                "{name}, frozen from {freeze_height:?}",
            );
            assert_eq!(
                check_block_context_rules(&transaction, &block, &network, &freezes),
                Err(frozen),
                "{name}, frozen from {freeze_height:?}",
            );
        }

        // Frozen after the transaction's height.
        assert_eq!(
            check_block_context_rules(
                &transaction,
                &block,
                &network,
                &frozen_from(pool, after_nu8)
            ),
            Ok(()),
            "{name}",
        );

        // Every other pool frozen.
        let others_frozen = ShieldedPool::ALL
            .into_iter()
            .filter(|other| *other != pool)
            .fold(ShieldedPoolFreezes::default(), |freezes, other| {
                freezes.with_configured_height(other, CANOPY_HEIGHT)
            });
        assert_eq!(
            check_block_context_rules(&transaction, &block, &network, &others_frozen),
            Ok(()),
            "{name}",
        );
    }

    // A value pool delta of any bundle variant puts a transaction in the delta's pool, even without
    // a bundle in the pool. Zebra reads such a transaction, and `zcash_primitives` rejects it.
    let (delta_only, library_verdict) = V7Parts {
        deltas: vec![
            delta(BundleType::TRANSPARENT, 1_000),
            (BundleType::SAPLING, 1, 500),
            delta(BundleType::FEE, -1_500),
        ],
        ..valid_spend()
    }
    .build();
    assert!(library_verdict.is_err());
    assert!(delta_only.uses_shielded_pool(ShieldedPool::Sapling));
    assert!(!delta_only.uses_shielded_pool(ShieldedPool::Orchard));
    assert!(!delta_only.uses_shielded_pool(ShieldedPool::Ironwood));

    // A transaction with no shielded component is unaffected by any freeze.
    let (transaction, _) = valid_spend().build();
    let all_frozen = ShieldedPool::ALL
        .into_iter()
        .fold(ShieldedPoolFreezes::default(), |freezes, pool| {
            freezes.with_configured_height(pool, CANOPY_HEIGHT)
        });
    assert_eq!(
        check_block_context_rules(&transaction, &block, &network, &all_frozen),
        Ok(()),
    );
}

/// From the note creation closure height of the Sapling pool, both verifiers reject a V7
/// transaction with a Sapling output, and from that of the Orchard pool, one with Orchard pool
/// actions that have outputs enabled, without penalizing the peer that sent it. The block context
/// rules, which the block verifier runs alone on a transaction from the mempool, reject it too.
/// They accept it below the closure height, and while only the other pool is closed. While both
/// pools are closed they accept Sapling spends, Orchard pool actions with outputs disabled, and
/// Ironwood pool actions with outputs enabled.
///
/// The bundles have zeroed proofs and signatures, which the verifiers would reject if they
/// reached them: the closure rejects the transactions first.
#[tokio::test]
async fn v7_transactions_that_create_notes_in_a_closed_pool_are_rejected() {
    let network = network();
    let block = BlockContext {
        height: NU8_HEIGHT,
        time: DateTime::<Utc>::MAX_UTC,
        network_upgrade: NetworkUpgrade::Nu8,
    };
    let after_nu8 = (NU8_HEIGHT + 1).expect("the height is valid");
    let closed_from = |pools: &[ShieldedPool], height| {
        pools
            .iter()
            .fold(ShieldedPoolFreezes::default(), |freezes, pool| {
                freezes.with_unchecked_note_creation_closure_height(*pool, height)
            })
    };
    let both = [ShieldedPool::Sapling, ShieldedPool::Orchard];

    // A Sapling bundle with one spend of a Mainnet transaction, and no outputs.
    let sapling_spend = {
        let fixture = v5_transactions(Network::Mainnet.block_iter())
            .find(|tx| tx.sapling_spends_count() > 0)
            .expect("Mainnet fixtures contain a V5 Sapling spend");
        let bundle = fixture
            .sapling_bundle()
            .expect("the fixture has a Sapling bundle");

        sapling_crypto::Bundle::from_parts(
            bundle.shielded_spends()[..1].to_vec(),
            Vec::new(),
            ZatBalance::from_i64(500).expect("the test values are valid balances"),
            *bundle.authorization(),
        )
    };
    let sapling_withdrawal = |sapling| V7Parts {
        deltas: vec![
            delta(BundleType::TRANSPARENT, 1_000),
            delta(BundleType::SAPLING, 500),
            delta(BundleType::FEE, -1_500),
        ],
        sapling,
        ..valid_spend()
    };
    // With outputs disabled, the Orchard pool actions create no notes, so the transaction needs
    // its transparent output.
    let orchard_withdrawal = |flags| V7Parts {
        deltas: vec![
            delta(BundleType::TRANSPARENT, 1_000),
            delta(BundleType::ORCHARD, 10_000),
            delta(BundleType::FEE, -11_000),
        ],
        orchard: shielded_bundle(flags, 10_000, BundleVersion::orchard_v3()),
        ..valid_spend()
    };
    // Spends enabled, outputs disabled, and no cross-address transfers, as the Orchard pool
    // requires from NU6.3.
    let outputs_disabled = Flags::from_byte(0b01, BundleVersion::orchard_v3())
        .expect("the flags are valid for the Orchard pool");

    // The name of the case, the pool that it can create a note in, and the transaction.
    let cases = [
        (
            "a Sapling output",
            Some(ShieldedPool::Sapling),
            sapling_withdrawal(sapling_bundle(500)),
        ),
        ("a Sapling spend", None, sapling_withdrawal(sapling_spend)),
        (
            "Orchard actions with outputs enabled",
            Some(ShieldedPool::Orchard),
            orchard_withdrawal(Flags::CROSS_ADDRESS_DISABLED),
        ),
        (
            "Orchard actions with outputs disabled",
            None,
            orchard_withdrawal(outputs_disabled),
        ),
        (
            "Ironwood actions with outputs enabled",
            None,
            V7Parts {
                deltas: vec![
                    delta(BundleType::IRONWOOD, 10_000),
                    delta(BundleType::FEE, -10_000),
                ],
                ironwood: shielded_bundle(Flags::ENABLED, 10_000, BundleVersion::ironwood_v3()),
                ..Default::default()
            },
        ),
    ];

    for (name, pool, parts) in cases {
        let (transaction, library_verdict) = parts.build();
        assert_eq!(library_verdict, Ok(()), "{name}");

        let block_context_rules =
            |freezes| check_block_context_rules(&transaction, &block, &network, &freezes);

        let Some(pool) = pool else {
            assert_eq!(
                block_context_rules(closed_from(&both, NU8_HEIGHT)),
                Ok(()),
                "{name}"
            );
            continue;
        };
        let other_pool = match pool {
            ShieldedPool::Sapling => ShieldedPool::Orchard,
            _ => ShieldedPool::Sapling,
        };

        let rejected = TransactionError::NoteCreationClosed {
            pool,
            closure_height: NU8_HEIGHT,
        };
        assert_eq!(rejected.mempool_misbehavior_score(), 0, "{name}");
        for closed in [
            closed_from(&[pool], NU8_HEIGHT),
            closed_from(&both, NU8_HEIGHT),
        ] {
            assert_eq!(
                verdicts_with_freezes(&transaction, NU8_HEIGHT, Utxos::new(), closed).await,
                [Err(rejected.clone()), Err(rejected.clone())],
                "{name}",
            );
            assert_eq!(block_context_rules(closed), Err(rejected.clone()), "{name}");
        }
        for open in [
            closed_from(&both, after_nu8),
            closed_from(&[other_pool], NU8_HEIGHT),
        ] {
            assert_eq!(block_context_rules(open), Ok(()), "{name}");
        }
    }
}

/// From NU8, both verifiers accept a signed V7 transaction that removes value from circulation
/// (ZIP 233), including one whose removal is its only output. Without the NSM delta, a
/// transaction with no outputs is rejected with `NoOutputs`. Before NU8, the V7 consensus branch
/// ID check rejects the transaction.
#[tokio::test]
async fn v7_zip233_nsm_removal_rules_and_activation() {
    const SPENT_VALUE: u64 = 1_000_000;
    const REMOVAL: u64 = 400_000;
    // Conventional ZIP-317 fee for 1 P2PKH input and 0 or 1 outputs (2 grace actions * 1,000).
    const FEE: u64 = 2_000;

    let network = network();
    let key = TransparentSigningKey::random();
    let lock_script = key.address(network.kind()).script();
    let spent_outpoint = transparent::OutPoint {
        hash: transaction::Hash([9; 32]),
        index: 0,
    };
    let spent_output =
        transparent::Output::new(SPENT_VALUE.try_into().unwrap(), lock_script.clone());
    let after_nu8 = (NU8_HEIGHT + 1).expect("height is valid");

    // 1. Valid removal with transparent change output: accepted at and after NU8.
    let with_change = Arc::new(
        Transaction::signed_transparent_v7_with_zip233(
            &network,
            NU8_HEIGHT,
            &key,
            &[(spent_outpoint, spent_output.clone())],
            &[],
            REMOVAL.try_into().unwrap(),
        )
        .expect("signed removal with change builds"),
    );
    assert_eq!(u64::from(with_change.zip233_amount()), REMOVAL);
    assert_eq!(
        with_change.nsm_value_balance().nsm_amount().zatoshis(),
        -(REMOVAL as i64)
    );
    assert_eq!(
        with_change.value_pool_deltas().fee().map(u64::from),
        Some(FEE)
    );
    let known = utxos(&with_change, SPENT_VALUE, &lock_script);
    assert_eq!(
        verdicts(&with_change, NU8_HEIGHT, known.clone()).await,
        [Ok(()), Ok(())]
    );
    assert_eq!(
        verdicts(&with_change, after_nu8, known.clone()).await,
        [Ok(()), Ok(())]
    );

    // Activation boundary: rejected before NU8 by the consensus branch ID check (a V7
    // transaction carries the NU8 branch ID).
    assert_eq!(
        verdicts(&with_change, NU7_HEIGHT, known).await,
        [
            Err(TransactionError::WrongConsensusBranchId),
            Err(TransactionError::WrongConsensusBranchId),
        ]
    );

    // 2. Removal-only output: zero transparent or shielded outputs, entire input minus fee
    //    removed from circulation.
    let full_removal = SPENT_VALUE - FEE;
    let removal_only = Arc::new(
        Transaction::signed_transparent_v7_with_zip233(
            &network,
            NU8_HEIGHT,
            &key,
            &[(spent_outpoint, spent_output)],
            &[],
            full_removal.try_into().unwrap(),
        )
        .expect("signed removal-only transaction builds"),
    );
    assert!(removal_only.outputs().is_empty());
    assert!(!removal_only.has_transparent_or_shielded_outputs());
    assert_eq!(u64::from(removal_only.zip233_amount()), full_removal);
    let known_removal_only = utxos(&removal_only, SPENT_VALUE, &lock_script);
    assert_eq!(
        verdicts(&removal_only, NU8_HEIGHT, known_removal_only).await,
        [Ok(()), Ok(())]
    );

    // Removing the NSM delta from a no-output transaction fails the output-side condition.
    let (no_output_no_nsm, library_verdict) = V7Parts {
        deltas: vec![
            delta(BundleType::TRANSPARENT, 1_000),
            delta(BundleType::FEE, -1_000),
        ],
        transparent: transparent_bundle(&[outpoint(1)], &[]),
        ..Default::default()
    }
    .build();
    assert_eq!(
        library_verdict,
        Err(V7ConsensusError::MissingOutputSideCondition)
    );
    assert_eq!(
        verdicts(&no_output_no_nsm, NU8_HEIGHT, Utxos::new()).await,
        [
            Err(TransactionError::NoOutputs),
            Err(TransactionError::NoOutputs),
        ]
    );
}

/// The ZIP 248 test vectors that remove value from circulation, from `zcash/zcash-test-vectors`.
/// Zebra's vector test in `zebra-chain` only checks how they parse and hash.
const ZIP248_BURN_VECTORS: [(&str, &str); 2] = [
    (
        "transparent_1in_0out_burn",
        "0700008020a387879230e142131fc00f03000060ea0000000000000500f0d8ffffffffffff0600b03cffffff\
             ffffff010000300125c9a138f49b1a537edcf04be34a9851a7af9db6990ed83dd64af3597c04323ea51b0052\
             ad8084a80000002c8d13090100000c01000952ac63526363656aac",
    ),
    (
        "transparent_1in_1out_burn",
        "0700008020a387879230e1429418ee1703000011270000000000000500f0d8ffffffffffff0600ffffffffff\
             ffffff0100003f0147f1e191e00c7a1d48af046827591e9733a97fa6b679f3dc601d008285edcbdae69ce8fc\
             1be4aac001e746040e1a700000060065516a53630000c8f7393c010000080100055251656353",
    ),
];

/// From NU8, the ZIP 248 burn vectors pass the consensus rules that the block and mempool
/// verifiers share, which include the output and ZIP 233 rules. Before NU8, the branch ID rule
/// rejects them. Their transparent scripts are random test data, so they can't pass script
/// verification.
#[test]
fn zip248_burn_vectors_pass_the_shared_rules_from_nu8() {
    let _init_guard = zebra_test::init();

    let network = network();
    for (name, tx) in ZIP248_BURN_VECTORS {
        let tx: Transaction = hex::decode(tx)
            .expect("the vector is hex")
            .zcash_deserialize_into()
            .expect("the vector parses");
        assert!(!tx.zip233_amount().is_zero(), "{name}");

        assert_eq!(
            check_common_consensus_rules(
                &tx,
                NU8_HEIGHT,
                NetworkUpgrade::Nu8,
                &network,
                &ShieldedPoolFreezes::builtin(&network)
            ),
            Ok(()),
            "{name}"
        );
        assert_eq!(
            check_common_consensus_rules(
                &tx,
                NU7_HEIGHT,
                NetworkUpgrade::Nu7,
                &network,
                &ShieldedPoolFreezes::builtin(&network)
            ),
            Err(TransactionError::WrongConsensusBranchId),
            "{name}"
        );
    }
}
