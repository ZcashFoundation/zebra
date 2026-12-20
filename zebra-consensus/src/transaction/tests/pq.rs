//! Post-quantum (PQ) transparent inputs and outputs of V7 transactions, through the block and
//! mempool transaction verifiers.
//!
//! `block::tests::pq` shares the fixtures in this module.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

use chrono::{DateTime, Utc};
use tower::{service_fn, util::BoxCloneService, ServiceExt};
use zcash_primitives::transaction::{
    zip248::{BundleId, BundleType, BundleVariant, CoinbaseBundle, ValuePoolDeltas},
    Authorized, TransactionData, TxVersion, V7ConsensusError,
};
use zcash_protocol::{
    consensus::BranchId,
    value::{ZatBalance, Zatoshis},
};
use zcash_script::{interpreter, pq, script};
use zcash_transparent::{
    address::Script,
    bundle::{self, pq as zp_pq, TxIn, TxOut},
};
use zebra_chain::{
    amount::{Amount, NonNegative, MAX_MONEY},
    block::Height,
    parameters::{
        test_networks, testnet::ConfiguredActivationHeights, Network, NetworkKind, NetworkUpgrade,
        ShieldedPoolFreezes,
    },
    serialization::{DateTime32, ZcashDeserializeInto, ZcashSerialize},
    transaction::{
        test_signing_pq::pq_unlock_script, Hash, LockTime, PqSigningKey, SigHasher, Transaction,
        TransparentSigningKey,
    },
    transparent::{self, OrderedUtxo, OutPoint, Utxo},
};
use zebra_node_services::mempool;
use zebra_script::{CachedFfiTransaction, Sigops as _};
use zebra_state as zs;

use crate::{
    error::TransactionError,
    transaction::{
        check, check_common_consensus_rules, sighasher_error, BlockRequest, BlockResponse,
        BlockTxVerifier, MempoolRequest, MempoolResponse, MempoolTxVerifier,
    },
    BoxError,
};

mod relay;

/// The height that NU8 activates at on [`network`].
pub(crate) const NU8: Height = Height(10);

/// The opcode that checks one PQ signature and pushes whether it is valid.
const OP_CHECKPQSIG: u8 = pq::OP_CHECKPQSIG;

/// The opcode that checks one PQ signature and fails the script if it is invalid.
const OP_CHECKPQSIGVERIFY: u8 = pq::OP_CHECKPQSIGVERIFY;

/// The opcode that removes the top stack item.
const OP_DROP: u8 = 0x75;

/// The opcode that checks one legacy signature.
const OP_CHECKSIG: u8 = 0xac;

/// The legacy script that anyone can spend with an empty unlock script.
const OP_TRUE: u8 = 0x51;

/// The coin that the legacy input of a [`Spend::unsigned`] spends.
const LEGACY_OUTPOINT: OutPoint = OutPoint {
    hash: Hash([7; 32]),
    index: 0,
};

/// The coin that the PQ input of a [`Spend::unsigned`] spends.
const PQ_OUTPOINT: OutPoint = OutPoint {
    hash: Hash([8; 32]),
    index: 3,
};

/// The Bonsai key that owns the PQ coins of these tests. Making a key takes tens of milliseconds,
/// so the tests share one.
pub(crate) static KEY: LazyLock<PqSigningKey> =
    LazyLock::new(|| PqSigningKey::from_seed(&[7; PqSigningKey::SEED_BYTES]));

/// Returns a Regtest network that activates NU8, and every upgrade after Canopy, at [`NU8`].
pub(crate) fn network() -> Network {
    test_networks::with_activations(ConfiguredActivationHeights {
        nu8: Some(NU8.0),
        ..Default::default()
    })
}

/// Returns `value` as an amount.
pub(crate) fn amount(value: u64) -> Amount<NonNegative> {
    value.try_into().expect("a valid amount")
}

/// Returns a legacy output of `value` zatoshis, locked by `lock_script`.
pub(crate) fn output(value: u64, lock_script: &[u8]) -> transparent::Output {
    transparent::Output::new(amount(value), transparent::Script::new(lock_script))
}

/// Returns a final legacy input that spends `outpoint` with an empty unlock script.
pub(crate) fn input(outpoint: OutPoint) -> transparent::Input {
    transparent::Input::PrevOut {
        outpoint,
        unlock_script: transparent::Script::new(&[]),
        sequence: u32::MAX,
    }
}

/// Returns a final PQ input that spends `outpoint` with an empty unlock script.
pub(crate) fn pq_input(outpoint: OutPoint) -> transparent::PqInput {
    transparent::PqInput {
        outpoint,
        sequence: u32::MAX,
        unlock_script: transparent::Script::new(&[]),
    }
}

/// Returns the lock of a PQ coin that the script `body` spends.
pub(crate) fn lock_to(body: &[u8]) -> transparent::PqLock {
    transparent::PqLock {
        format: transparent::PqFormat::ZERO,
        scheme: transparent::PqScheme::BONSAI,
        commitment: transparent::pq_commitment(body),
    }
}

/// Returns a PQ coin of `value` zatoshis that [`KEY`] spends alone.
pub(crate) fn pq_coin(value: u64) -> transparent::PqOutput {
    transparent::PqOutput::new(amount(value), KEY.lock())
}

/// Returns a body that runs `checks` signature checks of [`KEY`], and succeeds only if every
/// check passes.
pub(crate) fn body_with_checks(checks: usize) -> Vec<u8> {
    let single_key_body = KEY.body();
    let key_push = &single_key_body[..single_key_body.len() - 1];
    let mut body = Vec::new();
    for _ in 1..checks {
        body.extend_from_slice(key_push);
        body.push(OP_CHECKPQSIGVERIFY);
    }
    body.extend_from_slice(key_push);
    body.push(OP_CHECKPQSIG);
    body
}

/// The parts of a V7 transaction with only transparent inputs and outputs.
#[derive(Clone, Debug)]
pub(crate) struct V7Parts {
    pub(crate) inputs: Vec<transparent::Input>,
    pub(crate) outputs: Vec<transparent::Output>,
    pub(crate) pq_inputs: Vec<transparent::PqInput>,
    pub(crate) pq_outputs: Vec<transparent::PqOutput>,
    pub(crate) lock_time: LockTime,
    pub(crate) expiry_height: Height,
    /// The transparent value pool delta: the value of the spent coins less the value of the legacy
    /// and PQ outputs. The transaction pays it as its fee, less [`Self::nsm_removal`].
    pub(crate) transparent_delta: i64,
    /// The value that the transaction removes from circulation ([ZIP 233]).
    ///
    /// [ZIP 233]: https://zips.z.cash/zip-0233
    pub(crate) nsm_removal: i64,
}

impl V7Parts {
    /// Returns the parts of a transaction without a lock time, which expires after height 1,000.
    pub(crate) fn new(
        inputs: Vec<transparent::Input>,
        outputs: Vec<transparent::Output>,
        pq_inputs: Vec<transparent::PqInput>,
        pq_outputs: Vec<transparent::PqOutput>,
        transparent_delta: i64,
    ) -> Self {
        Self {
            inputs,
            outputs,
            pq_inputs,
            pq_outputs,
            lock_time: LockTime::unlocked(),
            expiry_height: Height(1_000),
            transparent_delta,
            nsm_removal: 0,
        }
    }

    /// Returns the `zcash_primitives` transaction data of these parts, at NU8. It has no
    /// transparent bundle if it has no inputs or outputs.
    pub(crate) fn data(&self) -> TransactionData<Authorized> {
        let has_bundle = !(self.inputs.is_empty()
            && self.outputs.is_empty()
            && self.pq_inputs.is_empty()
            && self.pq_outputs.is_empty());
        let bundle = has_bundle.then(|| {
            bundle::Bundle::from_parts(
                self.inputs.iter().map(tx_in).collect(),
                self.outputs.iter().map(tx_out).collect(),
                self.pq_inputs.iter().map(pq_tx_in).collect(),
                self.pq_outputs.iter().copied().map(pq_tx_out).collect(),
                bundle::Authorized,
            )
        });

        // The parts state their transparent delta, which need not match the coins they spend,
        // so they give the deltas that `from_parts_v7_balanced` would derive from it: the
        // transparent delta, the ZIP 233 removal if any, and the fee that balances them.
        let balance = |value: i64| ZatBalance::from_i64(value).expect("a valid delta");
        let mut entries = vec![
            (BundleType::TRANSPARENT, balance(self.transparent_delta)),
            (
                BundleType::FEE,
                balance(self.nsm_removal - self.transparent_delta),
            ),
        ];
        if self.nsm_removal != 0 {
            entries.push((BundleType::ZIP233_NSM, balance(-self.nsm_removal)));
        }
        let deltas = ValuePoolDeltas::from_entries(
            entries
                .into_iter()
                .map(|(kind, value)| (BundleId::new(kind, BundleVariant::DEFAULT), value)),
        )
        .expect("distinct bundle types");

        TransactionData::from_parts_with_value_pool_deltas(
            TxVersion::V7,
            BranchId::Nu8,
            lock_time_u32(self.lock_time),
            self.expiry_height.0.into(),
            deltas,
            bundle,
            None,
            None,
            None,
            None,
            None,
            BTreeMap::new(),
        )
        .expect("a transparent-only V7 transaction has no conflicting bundles")
    }

    /// Returns the transaction with these parts, as Zebra reads it.
    pub(crate) fn build(&self) -> Transaction {
        read(self.data())
    }
}

/// Returns `data` as Zebra reads it.
pub(crate) fn read(data: TransactionData<Authorized>) -> Transaction {
    let mut bytes = Vec::new();
    data.freeze()
        .expect("the transaction has a valid format")
        .write(&mut bytes)
        .expect("writing to a vector does not fail");

    bytes
        .zcash_deserialize_into()
        .expect("Zebra reads a transaction that zcash_primitives wrote")
}

/// Returns `input` as a `zcash_transparent` input.
fn tx_in(input: &transparent::Input) -> TxIn<bundle::Authorized> {
    let transparent::Input::PrevOut {
        outpoint,
        unlock_script,
        sequence,
    } = input
    else {
        panic!("V7 transactions spend previous outputs")
    };

    TxIn::from_parts(
        bundle::OutPoint::new(outpoint.hash.0, outpoint.index),
        Script(script::Code(unlock_script.as_raw_bytes().to_vec())),
        *sequence,
    )
}

/// Returns `output` as a `zcash_transparent` output.
fn tx_out(output: &transparent::Output) -> TxOut<Zatoshis> {
    TxOut::new(
        Zatoshis::from_u64(output.value.into()).expect("a valid amount"),
        Script(script::Code(output.lock_script.as_raw_bytes().to_vec())),
    )
}

/// Returns `input` as a `zcash_transparent` PQ input.
fn pq_tx_in(input: &transparent::PqInput) -> zp_pq::Input<bundle::Authorized> {
    input
        .try_into()
        .expect("the tests never spend the null outpoint")
}

/// Returns `output` as a `zcash_transparent` PQ output.
fn pq_tx_out(output: transparent::PqOutput) -> zp_pq::Output<Zatoshis> {
    output
        .try_into()
        .expect("the tests only lock coins to defined format and scheme pairs")
}

/// Returns `lock_time` as a transaction field.
fn lock_time_u32(lock_time: LockTime) -> u32 {
    match lock_time {
        LockTime::Height(height) => height.0,
        LockTime::Time(time) => u32::try_from(time.timestamp()).expect("a valid lock time"),
    }
}

/// Returns a V7 coinbase transaction at `height` that pays `outputs` and `pq_outputs` from the
/// subsidy of its block, which is their total value, and has `pq_inputs`. The block has no fees.
pub(crate) fn v7_coinbase(
    height: Height,
    outputs: &[transparent::Output],
    pq_inputs: &[transparent::PqInput],
    pq_outputs: &[transparent::PqOutput],
) -> Transaction {
    let paid: u64 = outputs
        .iter()
        .map(|output| u64::from(output.value))
        .chain(pq_outputs.iter().map(|output| u64::from(output.value)))
        .sum();
    let subsidy = Zatoshis::from_u64(paid).expect("a valid subsidy");
    let coinbase = CoinbaseBundle::from_parts(height.0.into(), subsidy, Vec::new(), vec![0], None)
        .expect("a valid coinbase bundle");
    let paid = i64::try_from(paid).expect("a valid amount");
    let deltas = ValuePoolDeltas::from_entries([
        (
            BundleId::new(BundleType::TRANSPARENT, BundleVariant::DEFAULT),
            ZatBalance::from_i64(-paid).expect("a valid delta"),
        ),
        (
            BundleId::new(BundleType::COINBASE, BundleVariant::DEFAULT),
            ZatBalance::from_i64(paid).expect("a valid delta"),
        ),
    ])
    .expect("distinct bundle types");
    let bundle = bundle::Bundle::from_parts(
        Vec::new(),
        outputs.iter().map(tx_out).collect(),
        pq_inputs.iter().map(pq_tx_in).collect(),
        pq_outputs.iter().copied().map(pq_tx_out).collect(),
        bundle::Authorized,
    );

    read(
        TransactionData::from_parts_with_value_pool_deltas(
            TxVersion::V7,
            BranchId::Nu8,
            0,
            height.0.into(),
            deltas,
            Some(bundle),
            None,
            None,
            None,
            None,
            Some(coinbase),
            BTreeMap::new(),
        )
        .expect("valid coinbase parts"),
    )
}

/// A V7 transaction and the coins that its legacy and PQ inputs spend.
#[derive(Clone, Debug)]
pub(crate) struct Spend {
    pub(crate) parts: V7Parts,
    /// The coins of the legacy inputs, in input order.
    pub(crate) legacy_coins: Vec<transparent::Output>,
    /// The coins of the PQ inputs, in input order.
    pub(crate) pq_coins: Vec<transparent::PqOutput>,
}

impl Spend {
    /// Returns a spend of a legacy coin and a PQ coin of 100,000 zatoshis each, into two legacy
    /// outputs of 85,000 zatoshis and a PQ output of 10,000 zatoshis. It pays the 20,000 zatoshis
    /// left as its fee. Anyone can spend the legacy coin, and [`KEY`] spends the PQ coin, but the
    /// PQ input isn't signed yet.
    pub(crate) fn unsigned() -> Self {
        Self {
            parts: V7Parts::new(
                vec![input(LEGACY_OUTPOINT)],
                vec![output(85_000, &[OP_TRUE]); 2],
                vec![pq_input(PQ_OUTPOINT)],
                vec![pq_coin(10_000)],
                20_000,
            ),
            legacy_coins: vec![output(100_000, &[OP_TRUE])],
            pq_coins: vec![pq_coin(100_000)],
        }
    }

    /// Returns [`Spend::unsigned`], signed for Regtest.
    pub(crate) fn signed() -> Self {
        let mut spend = Self::unsigned();
        spend.sign();
        spend
    }

    /// Signs each PQ input with [`KEY`] alone.
    pub(crate) fn sign(&mut self) {
        let sighasher = self.sighasher();
        for index in 0..self.parts.pq_inputs.len() {
            let signature = KEY.sign_pq_input(&sighasher, index);
            self.parts.pq_inputs[index].unlock_script =
                pq_unlock_script(&[&signature], &KEY.body());
        }
    }

    /// Returns the signature of PQ input `index` by [`KEY`].
    pub(crate) fn signature(&self, index: usize) -> Vec<u8> {
        KEY.sign_pq_input(&self.sighasher(), index)
    }

    /// Returns the sighasher of this spend at NU8. A sighash doesn't cover input scripts, so it
    /// is the same before and after signing.
    pub(crate) fn sighasher(&self) -> SigHasher {
        SigHasher::new(
            &self.transaction(),
            NetworkUpgrade::Nu8,
            Arc::new(self.legacy_coins.clone()),
            Arc::new(self.pq_spent()),
        )
        .expect("the spend is a V7 transaction with its coins")
    }

    /// Returns the outpoint and coin that each PQ input spends, in PQ input order.
    pub(crate) fn pq_spent(&self) -> Vec<(OutPoint, transparent::PqOutput)> {
        self.parts
            .pq_inputs
            .iter()
            .map(|input| input.outpoint)
            .zip(self.pq_coins.iter().copied())
            .collect()
    }

    /// Returns the transaction.
    pub(crate) fn transaction(&self) -> Transaction {
        self.parts.build()
    }

    /// Returns the coins that the inputs spend, created at height 1 by a transaction other than a
    /// coinbase transaction.
    pub(crate) fn coins(&self) -> HashMap<OutPoint, Utxo> {
        let legacy = self
            .parts
            .inputs
            .iter()
            .zip(&self.legacy_coins)
            .map(|(input, coin)| {
                (
                    input.outpoint().expect("a previous output"),
                    Utxo::new(coin.clone(), Height(1), false),
                )
            });
        let pq = self
            .parts
            .pq_inputs
            .iter()
            .zip(&self.pq_coins)
            .map(|(input, coin)| (input.outpoint, Utxo::new_pq(*coin, Height(1), false)));

        legacy.chain(pq).collect()
    }

    /// Returns the script verifier of `transaction`, which spends the coins of this spend that
    /// its inputs name, at NU8.
    pub(crate) fn cached(&self, transaction: Transaction) -> CachedFfiTransaction {
        let coins = self.coins();
        let legacy = transaction
            .inputs()
            .iter()
            .map(|input| {
                coins[&input.outpoint().expect("a previous output")]
                    .output
                    .clone()
            })
            .collect();
        let pq = transaction
            .pq_spent_outpoints()
            .map(|outpoint| {
                (
                    outpoint,
                    coins[&outpoint]
                        .pq_output()
                        .expect("PQ inputs spend PQ coins"),
                )
            })
            .collect();

        CachedFfiTransaction::new(
            Arc::new(transaction),
            Arc::new(legacy),
            Arc::new(pq),
            NetworkUpgrade::Nu8,
        )
        .expect("the transaction is V7 and has its coins")
    }
}

/// A state service for the transaction verifiers.
pub(crate) type State = BoxCloneService<zs::Request, zs::Response, BoxError>;

/// Returns a state service whose best chain holds `coins`. It answers the requests of the block
/// and mempool transaction verifiers, and fails every other request.
pub(crate) fn state(coins: HashMap<OutPoint, Utxo>) -> State {
    BoxCloneService::new(service_fn(move |request: zs::Request| {
        let response = match &request {
            zs::Request::AwaitUtxo(outpoint) => {
                coins.get(outpoint).cloned().map(zs::Response::Utxo)
            }
            zs::Request::UnspentBestChainUtxo(outpoint) => Some(
                zs::Response::UnspentBestChainUtxo(coins.get(outpoint).cloned()),
            ),
            zs::Request::CheckBestChainTipNullifiersAndAnchors(_) => {
                Some(zs::Response::ValidBestChainTipNullifiersAndAnchors)
            }
            zs::Request::BestChainNextMedianTimePast => {
                Some(zs::Response::BestChainNextMedianTimePast(DateTime32::MAX))
            }
            _ => None,
        };
        let result =
            response.ok_or_else(|| format!("unexpected state request: {request:?}").into());
        async move { result }
    }))
}

/// Returns a state service that fails every request.
pub(crate) fn no_state() -> State {
    BoxCloneService::new(service_fn(|request: zs::Request| async move {
        Err::<zs::Response, BoxError>(format!("unexpected state request: {request:?}").into())
    }))
}

/// Verifies `transaction` in a block at `height` with `time`, on `network`. `known_utxos` holds
/// the outputs of earlier transactions in the block, and `state` the rest of the coins.
pub(crate) async fn verify_in_block(
    network: &Network,
    transaction: &Transaction,
    known_utxos: HashMap<OutPoint, OrderedUtxo>,
    state: State,
    height: Height,
    time: DateTime<Utc>,
) -> Result<BlockResponse, TransactionError> {
    let transaction = Arc::new(transaction.clone());

    BlockTxVerifier::new(network, state)
        .oneshot(BlockRequest {
            transaction_hash: transaction.hash(),
            transaction,
            known_utxos: Arc::new(known_utxos),
            height,
            time,
        })
        .await
}

/// Verifies `transaction` in a block at `height` on [`network`], with `coins` in the state.
async fn verify_block_with(
    transaction: &Transaction,
    coins: HashMap<OutPoint, Utxo>,
    height: Height,
) -> Result<BlockResponse, TransactionError> {
    verify_in_block(
        &network(),
        transaction,
        HashMap::new(),
        state(coins),
        height,
        DateTime::<Utc>::MAX_UTC,
    )
    .await
}

/// Verifies `spend` in a block at `height` on [`network`].
async fn verify_block(spend: &Spend, height: Height) -> Result<BlockResponse, TransactionError> {
    verify_block_with(&spend.transaction(), spend.coins(), height).await
}

/// Verifies `transaction` for the mempool, for the block at `height` on `network`, with `state`
/// as the best chain and no mempool.
pub(crate) async fn verify_in_mempool(
    network: &Network,
    transaction: &Transaction,
    state: State,
    height: Height,
) -> Result<MempoolResponse, TransactionError> {
    MempoolTxVerifier::new_for_tests(network, state)
        .oneshot(MempoolRequest {
            transaction: Arc::new(transaction.clone()).into(),
            height,
        })
        .await
}

/// Returns the pay-to-public-key-hash script of `hash`, which relay policy allows.
fn p2pkh_script(hash: [u8; 20]) -> Vec<u8> {
    [&[0x76, 0xa9, 0x14][..], &hash, &[0x88, OP_CHECKSIG]].concat()
}

/// Returns a signed spend of one PQ coin of 1,000,000 zatoshis into a P2PKH output, which relay
/// policy allows. Its fee of 500,000 zatoshis pays for the bytes of its PQ input.
fn standard_pq_spend() -> Spend {
    let mut spend = Spend {
        parts: V7Parts::new(
            Vec::new(),
            vec![output(500_000, &p2pkh_script([0x21; 20]))],
            vec![pq_input(PQ_OUTPOINT)],
            Vec::new(),
            500_000,
        ),
        legacy_coins: Vec::new(),
        pq_coins: vec![pq_coin(1_000_000)],
    };
    spend.sign();
    spend
}

/// Returns `spend` without its PQ input and PQ output: a V7 transaction that spends the same
/// legacy coin into one legacy output of 80,000 zatoshis, and pays the same fee.
fn without_pq_entries(spend: &Spend) -> Spend {
    let mut spend = spend.clone();
    spend.parts.outputs.truncate(1);
    spend.parts.outputs[0].value = amount(80_000);
    spend.parts.pq_inputs.clear();
    spend.parts.pq_outputs.clear();
    spend.pq_coins.clear();
    spend
}

/// Returns a spend of the legacy coin of [`Spend::unsigned`] into one PQ output of 90,000
/// zatoshis: a transaction that funds a PQ coin.
fn pq_funding() -> Spend {
    let mut spend = without_pq_entries(&Spend::unsigned());
    spend.parts.outputs.clear();
    spend.parts.pq_outputs = vec![pq_coin(90_000)];
    spend.parts.transparent_delta = 10_000;
    spend
}

/// A PQ spend can also remove value from circulation ([ZIP 233]). The removed value is not part
/// of its fee, in block verification or in the mempool.
///
/// [ZIP 233]: https://zips.z.cash/zip-0233
#[tokio::test]
async fn a_pq_spend_that_removes_value_pays_the_rest_as_its_fee() {
    let _init_guard = zebra_test::init();

    let mut spend = Spend::unsigned();
    spend.parts.nsm_removal = 5_000;
    spend.sign();

    let response = verify_block(&spend, NU8)
        .await
        .expect("a signed PQ spend that removes value is valid from NU8");
    assert_eq!(response.miner_fee, Some(amount(15_000)));

    let mut standard = standard_pq_spend();
    standard.parts.nsm_removal = 100_000;
    standard.sign();

    let response = verify_in_mempool(
        &network(),
        &standard.transaction(),
        state(standard.coins()),
        NU8,
    )
    .await
    .expect("the mempool accepts a standard PQ spend that removes value");
    assert_eq!(response.transaction.miner_fee, amount(400_000));
}

#[tokio::test]
async fn a_pq_spend_beside_a_legacy_spend_verifies_from_nu8() {
    let _init_guard = zebra_test::init();

    let response = verify_block(&Spend::signed(), NU8)
        .await
        .expect("a signed PQ spend is valid from NU8");

    assert_eq!(response.miner_fee, Some(amount(20_000)));
    // The legacy input and outputs have no signature operations, and the PQ input checks one
    // signature.
    assert_eq!(response.sigops, 1);
}

/// V7 transactions, and the PQ inputs and outputs in them, activate at the NU8 height. Below it,
/// and on a network without NU8, the block and mempool verifiers reject a PQ spend with the same
/// error as a V7 transaction without PQ entries, before they look up any coin. From the NU8
/// height, they accept both.
#[tokio::test]
async fn pq_entries_activate_at_the_nu8_height() {
    let _init_guard = zebra_test::init();

    let spend = Spend::signed();
    let legacy_only = without_pq_entries(&spend);
    let without_nu8 = test_networks::with_activations(ConfiguredActivationHeights {
        nu7: Some(NU8.0),
        ..Default::default()
    });

    for (network, height, upgrade) in [
        (network(), Height(NU8.0 - 1), NetworkUpgrade::Canopy),
        (without_nu8, NU8, NetworkUpgrade::Nu7),
    ] {
        assert_eq!(NetworkUpgrade::current(&network, height), upgrade);
        let not_active = not_active_before_nu8(upgrade);

        for transaction in [spend.transaction(), legacy_only.transaction()] {
            for state in [state(spend.coins()), no_state()] {
                assert_eq!(
                    verify_in_block(
                        &network,
                        &transaction,
                        HashMap::new(),
                        state,
                        height,
                        DateTime::<Utc>::MAX_UTC,
                    )
                    .await
                    .map(|_| ()),
                    Err(not_active.clone()),
                );
            }
        }

        // The mempool checks the standardness of legacy inputs first, so it gets a PQ spend
        // without a legacy input.
        // It also looks up the coins before it checks the version, so it gets the coins.
        let standard = standard_pq_spend();
        assert_eq!(
            verify_in_mempool(
                &network,
                &standard.transaction(),
                state(standard.coins()),
                height
            )
            .await
            .map(|_| ()),
            Err(not_active),
        );
    }

    assert_eq!(NetworkUpgrade::Nu8.activation_height(&network()), Some(NU8));
    verify_block(&spend, NU8)
        .await
        .expect("the first NU8 block accepts PQ entries");
    verify_block(&legacy_only, NU8)
        .await
        .expect("the first NU8 block accepts a V7 transaction without PQ entries");
}

/// Returns the error for a V7 transaction with the NU8 branch ID at a height where `upgrade`, an
/// upgrade before NU8, is active. Before NU5 no branch ID is checked, so the version rule
/// rejects it. From NU5 the branch ID check runs first.
fn not_active_before_nu8(upgrade: NetworkUpgrade) -> TransactionError {
    if upgrade >= NetworkUpgrade::Nu5 {
        TransactionError::WrongConsensusBranchId
    } else {
        TransactionError::UnsupportedByNetworkUpgrade(7, upgrade)
    }
}

/// A block one below the NU8 height rejects a signed PQ spend, a PQ funding transaction and a
/// V7 transaction without PQ entries, before it looks up any coin. A block at the NU8 height and
/// one above it accept all three.
#[tokio::test]
async fn pq_activation_boundaries_exercise_h_minus_1_h_and_h_plus_1() {
    let _init_guard = zebra_test::init();

    let spend = Spend::signed();
    let spends = [spend.clone(), pq_funding(), without_pq_entries(&spend)];

    let before = Height(NU8.0 - 1);
    for spend in &spends {
        assert_eq!(
            verify_block_with(&spend.transaction(), HashMap::new(), before).await,
            Err(TransactionError::UnsupportedByNetworkUpgrade(
                7,
                NetworkUpgrade::Canopy
            )),
        );
    }

    for height in [NU8, NU8.next().expect("a valid height")] {
        for spend in &spends {
            verify_block(spend, height)
                .await
                .unwrap_or_else(|error| panic!("a block at {height:?} accepts {spend:?}: {error}"));
        }
    }
}

/// The mempool rejects a valid PQ spend for the block below the NU8 height because V7
/// transactions aren't active yet, not because its scripts fail.
///
/// Before NU5 the error has no misbehaviour score. From NU5 it is `WrongConsensusBranchId`,
/// which scores 100 here, and the mempool in `zebrad` clears that score for the branch ID of an
/// upgrade that activates later, so the peer isn't penalized for a spend that becomes valid at
/// NU8.
#[tokio::test]
async fn a_valid_pq_spend_one_block_before_nu8_fails_without_a_script_error() {
    let _init_guard = zebra_test::init();

    let spend = standard_pq_spend();
    let nu8_after = |nu7: Option<u32>| {
        test_networks::with_activations(ConfiguredActivationHeights {
            nu7,
            nu8: Some(NU8.0),
            ..Default::default()
        })
    };
    let before = Height(NU8.0 - 1);

    for (network, upgrade_before) in [
        (nu8_after(Some(1)), NetworkUpgrade::Nu7),
        (nu8_after(None), NetworkUpgrade::Canopy),
    ] {
        assert_eq!(NetworkUpgrade::current(&network, before), upgrade_before);

        let error = verify_in_mempool(&network, &spend.transaction(), state(spend.coins()), before)
            .await
            .expect_err("V7 transactions activate at NU8");
        assert_eq!(error, not_active_before_nu8(upgrade_before));
        let expected_score = if upgrade_before < NetworkUpgrade::Nu5 {
            // Before NU5, a peer can't tell that a V7 transaction is for a later upgrade.
            0
        } else {
            100
        };
        assert_eq!(
            error.mempool_misbehavior_score(),
            expected_score,
            "{upgrade_before:?}"
        );
    }

    verify_in_mempool(&network(), &spend.transaction(), state(spend.coins()), NU8)
        .await
        .expect("the mempool accepts the same spend from NU8");
}

/// A PQ signature commits to the transaction: here, to the sequence number of the PQ input.
#[tokio::test]
async fn a_signature_for_another_digest_fails() {
    let _init_guard = zebra_test::init();

    let mut other_digest = Spend::signed();
    other_digest.parts.pq_inputs[0].sequence = 1;

    let result = verify_block(&other_digest, NU8).await;
    assert!(
        matches!(result, Err(TransactionError::Script(_))),
        "{result:?}"
    );
}

/// A legacy input spends only a legacy coin, and a PQ input spends only a PQ coin.
#[tokio::test]
async fn coins_are_spent_only_by_inputs_of_their_kind() {
    let _init_guard = zebra_test::init();

    let spend = Spend::signed();

    let mut legacy_coin_for_pq_input = spend.coins();
    legacy_coin_for_pq_input.insert(
        PQ_OUTPOINT,
        Utxo::new(spend.legacy_coins[0].clone(), Height(1), false),
    );
    assert_eq!(
        verify_block_with(&spend.transaction(), legacy_coin_for_pq_input, NU8).await,
        Err(TransactionError::PqInputSpendsLegacyCoin { pq_input_index: 0 }),
    );

    let mut pq_coin_for_legacy_input = spend.coins();
    pq_coin_for_legacy_input.insert(
        LEGACY_OUTPOINT,
        Utxo::new_pq(pq_coin(100_000), Height(1), false),
    );
    assert_eq!(
        verify_block_with(&spend.transaction(), pq_coin_for_legacy_input, NU8).await,
        Err(TransactionError::LegacyInputSpendsPqCoin { input_index: 0 }),
    );
}

/// Every source of the coins that the transaction verifiers look up keeps the kinds apart: the
/// outputs of earlier transactions in the block, the state's `AwaitUtxo` for blocks, and the
/// state's best chain for the mempool. The state checks the kinds again when it commits a block,
/// which covers the transactions that a block takes from the mempool without verifying them.
#[tokio::test]
async fn wrong_kind_coin_isolation_across_every_coin_source() {
    let _init_guard = zebra_test::init();

    let pq_only = standard_pq_spend();
    let mut legacy_only = without_pq_entries(&Spend::signed());
    legacy_only.parts.outputs = vec![output(75_000, &p2pkh_script([0x21; 20]))];
    legacy_only.parts.transparent_delta = 25_000;

    let legacy_utxo = Utxo::new(output(1_000_000, &[OP_TRUE]), Height(1), false);
    let pq_utxo = Utxo::new_pq(pq_coin(100_000), Height(1), false);

    for (spend, outpoint, wrong_coin, expected) in [
        (
            &pq_only,
            PQ_OUTPOINT,
            &legacy_utxo,
            TransactionError::PqInputSpendsLegacyCoin { pq_input_index: 0 },
        ),
        (
            &legacy_only,
            LEGACY_OUTPOINT,
            &pq_utxo,
            TransactionError::LegacyInputSpendsPqCoin { input_index: 0 },
        ),
    ] {
        let transaction = spend.transaction();
        let wrong_coins = HashMap::from([(outpoint, wrong_coin.clone())]);

        let known_utxos = HashMap::from([(
            outpoint,
            OrderedUtxo {
                utxo: wrong_coin.clone(),
                tx_index_in_block: 0,
            },
        )]);
        let block_with_known_utxo = verify_in_block(
            &network(),
            &transaction,
            known_utxos,
            no_state(),
            NU8,
            DateTime::<Utc>::MAX_UTC,
        )
        .await;
        assert_eq!(block_with_known_utxo, Err(expected.clone()), "known UTXOs");

        let block_with_state = verify_block_with(&transaction, wrong_coins.clone(), NU8).await;
        assert_eq!(block_with_state, Err(expected.clone()), "state AwaitUtxo");

        let mempool = verify_in_mempool(&network(), &transaction, state(wrong_coins), NU8).await;
        assert_eq!(
            mempool.map(|_| ()),
            Err(expected.clone()),
            "state best chain"
        );
        assert_eq!(expected.mempool_misbehavior_score(), 100);
    }
}

/// The transparent value pool delta must count the PQ coins that the transaction spends.
#[tokio::test]
async fn the_transparent_delta_must_count_the_spent_pq_coins() {
    let _init_guard = zebra_test::init();

    // Move value from the transparent delta to nothing: the deltas still balance, because the fee
    // shrinks too, but the transparent delta no longer counts the PQ coin.
    let mut spend = Spend::unsigned();
    spend.parts.transparent_delta = 10_000;
    spend.sign();
    let mismatch = Err(TransactionError::SpentValueDeltaMismatch);

    assert_eq!(verify_block(&spend, NU8).await, mismatch);
    assert_eq!(
        verify_in_mempool(&network(), &spend.transaction(), state(spend.coins()), NU8)
            .await
            .map(|_| ()),
        mismatch.map(|_: BlockResponse| ()),
    );
}

/// A transparent value pool delta above the value of the legacy and PQ coins that the
/// transaction spends, less its outputs, would create value.
#[tokio::test]
async fn a_transparent_delta_above_the_legacy_and_pq_coins_spent_is_rejected() {
    let _init_guard = zebra_test::init();

    // The coins are worth 200,000 zatoshis and the outputs 180,000, so the delta is 20,000.
    // Claiming 30,000, with a larger fee, would create 10,000 zatoshis.
    let mut spend = Spend::unsigned();
    spend.parts.transparent_delta = 30_000;
    spend.sign();

    assert_eq!(
        verify_block(&spend, NU8).await,
        Err(TransactionError::SpentValueDeltaMismatch),
    );
}

/// Only a branch ID error from the signature hasher makes a transaction unsupported by its
/// network upgrade. Other errors, such as too many inputs for a V7 signature hash to encode,
/// are script errors.
#[test]
fn only_a_branch_id_error_makes_the_sighasher_refuse_the_upgrade() {
    use zebra_chain::Error::{Conversion, InvalidConsensusBranchId};
    use zebra_script::Error::TxInvalid;

    let nu = NetworkUpgrade::Nu8;
    assert_eq!(
        sighasher_error(TxInvalid(InvalidConsensusBranchId), 7, nu),
        TransactionError::UnsupportedByNetworkUpgrade(7, nu),
    );

    let position_limit = TxInvalid(Conversion("too many inputs".to_string()));
    assert_eq!(
        sighasher_error(position_limit.clone(), 7, nu),
        TransactionError::Script(position_limit),
    );
    assert_eq!(
        sighasher_error(zebra_script::Error::PqCoinsMissing, 7, nu),
        TransactionError::Script(zebra_script::Error::PqCoinsMissing),
    );
}

/// The coinbase maturity check returns an error for a spent coin that the loaders didn't return,
/// legacy or PQ, instead of relying on an earlier check to catch it.
#[test]
fn the_maturity_check_returns_an_error_for_a_missing_coin() {
    let _init_guard = zebra_test::init();

    let transaction = Spend::unsigned().parts.build();
    let mut legacy_only = HashMap::new();
    legacy_only.insert(
        LEGACY_OUTPOINT,
        Utxo::new(output(100_000, &[OP_TRUE]), Height(1), false),
    );

    for spent_utxos in [HashMap::new(), legacy_only] {
        assert_eq!(
            check::tx_transparent_coinbase_spends_maturity(
                &network(),
                &transaction,
                Height(1_000),
                Arc::new(HashMap::new()),
                &spent_utxos,
            ),
            Err(TransactionError::TransparentInputNotFound),
        );
    }
}

/// A transparent value pool delta needs a transparent bundle with a legacy or PQ input or output.
/// `zcash_primitives` rejects a transaction without one, so Zebra never reads it.
#[test]
fn a_transparent_delta_needs_a_legacy_or_pq_input_or_output() {
    let _init_guard = zebra_test::init();

    let mut parts = Spend::unsigned().parts;
    parts.inputs.clear();
    parts.outputs.clear();
    parts.pq_inputs.clear();
    parts.pq_outputs.clear();

    let data = parts.data();
    assert_eq!(
        data.check_v7_consensus_rules(),
        Err(V7ConsensusError::MissingEffectBundle {
            bundle_type: BundleType::TRANSPARENT,
        }),
    );
}

/// Zebra doesn't read a PQ output in a format that no rules define, or whose value is above
/// `MAX_MONEY`, so no verifier sees it.
#[test]
fn a_pq_output_with_an_undefined_format_or_an_out_of_range_value_does_not_parse() {
    let _init_guard = zebra_test::init();

    let spend = Spend::unsigned();
    let mut bytes = spend
        .transaction()
        .zcash_serialize_to_vec()
        .expect("a valid transaction");
    // A PQ output is its 8-byte value, its format, its scheme, then its commitment.
    let pq_output = spend.parts.pq_outputs[0];
    let encoded = [
        &u64::from(pq_output.value).to_le_bytes()[..],
        &pq_output.lock.lookup_key(),
    ]
    .concat();
    let start = bytes
        .windows(encoded.len())
        .position(|window| window == encoded)
        .expect("the transaction has the PQ output");
    assert!(bytes.zcash_deserialize_into::<Transaction>().is_ok());

    let undefined_format = {
        let mut bytes = bytes.clone();
        bytes[start + 8] = 1;
        bytes
    };
    let max_money = u64::try_from(MAX_MONEY).expect("a positive amount");
    bytes[start..start + 8].copy_from_slice(&(max_money + 1).to_le_bytes());

    for bytes in [undefined_format, bytes] {
        assert!(bytes.zcash_deserialize_into::<Transaction>().is_err());
    }
}

/// Zebra reads a format 0 PQ output whose scheme no rules define, and both verifiers reject it by
/// the V7 rules of `zcash_primitives`, before they look up any coin.
#[tokio::test]
async fn a_pq_output_with_an_undefined_scheme_fails_the_v7_rules() {
    let _init_guard = zebra_test::init();

    let mut spend = Spend::unsigned();
    spend.parts.pq_outputs[0].lock.scheme = transparent::PqScheme::from_u8(2);
    spend.sign();
    let transaction = spend.transaction();
    let bytes = transaction
        .zcash_serialize_to_vec()
        .expect("a valid transaction");
    assert_eq!(
        bytes
            .zcash_deserialize_into::<Transaction>()
            .expect("an undefined scheme parses"),
        transaction,
    );

    let undefined = Err(TransactionError::V7ConsensusRule(
        V7ConsensusError::UndefinedPqOutputProtocol {
            index: 0,
            format: zp_pq::Format::V0,
            scheme: zp_pq::Scheme::from_byte(2),
        }
        .to_string(),
    ));
    assert_eq!(
        verify_in_block(
            &network(),
            &transaction,
            HashMap::new(),
            no_state(),
            NU8,
            DateTime::<Utc>::MAX_UTC,
        )
        .await,
        undefined,
    );
    assert_eq!(
        verify_in_mempool(&network(), &transaction, no_state(), NU8)
            .await
            .map(|_| ()),
        undefined.map(|_: BlockResponse| ()),
    );
}

/// Returns a signed spend whose legacy input is final, so only the sequence number of its PQ
/// input, `pq_sequence`, can turn `lock_time` on.
fn locked_spend(pq_sequence: u32, lock_time: LockTime) -> Spend {
    let mut spend = Spend::unsigned();
    spend.parts.lock_time = lock_time;
    spend.parts.pq_inputs[0].sequence = pq_sequence;
    spend.sign();
    spend
}

#[tokio::test]
async fn a_pq_input_enforces_a_lock_height() {
    let _init_guard = zebra_test::init();

    let locked = locked_spend(0, LockTime::Height(NU8));
    assert_eq!(
        verify_block(&locked, NU8).await,
        Err(TransactionError::LockedUntilAfterBlockHeight(NU8)),
    );
    verify_block(&locked, NU8.next().expect("a valid height"))
        .await
        .expect("the lock height has passed");

    // Every input is final, so the lock time does not apply.
    let unlocked = locked_spend(u32::MAX, LockTime::Height(NU8));
    verify_block(&unlocked, NU8)
        .await
        .expect("final sequence numbers disable the lock time");
}

#[tokio::test]
async fn a_pq_input_enforces_a_lock_time() {
    let _init_guard = zebra_test::init();

    let unlock_time =
        DateTime::from_timestamp(LockTime::MIN_TIMESTAMP + 1_000, 0).expect("valid timestamp");
    let verify_at = |spend: Spend, time: DateTime<Utc>| async move {
        verify_in_block(
            &network(),
            &spend.transaction(),
            HashMap::new(),
            state(spend.coins()),
            NU8,
            time,
        )
        .await
    };

    let locked = locked_spend(0, LockTime::Time(unlock_time));
    assert_eq!(
        verify_at(locked.clone(), unlock_time).await,
        Err(TransactionError::LockedUntilAfterBlockTime(unlock_time)),
    );
    verify_at(locked, unlock_time + chrono::Duration::seconds(1))
        .await
        .expect("the lock time has passed");

    // Every input is final, so the lock time does not apply.
    let unlocked = locked_spend(u32::MAX, LockTime::Time(unlock_time));
    verify_at(unlocked, unlock_time)
        .await
        .expect("final sequence numbers disable the lock time");
}

/// Returns the serialized `transaction`, with the outpoint `outpoint` replaced by the null
/// outpoint, which only a coinbase input names.
///
/// `zcash_primitives` doesn't build a PQ input that spends the null outpoint, so the tests write
/// one into the bytes of a transaction.
pub(crate) fn with_null_outpoint(transaction: &Transaction, outpoint: OutPoint) -> Vec<u8> {
    let mut bytes = transaction
        .zcash_serialize_to_vec()
        .expect("serializing to a vector never fails");
    let mut encoded = outpoint.hash.0.to_vec();
    encoded.extend_from_slice(&outpoint.index.to_le_bytes());
    let mut null = vec![0; 32];
    null.extend_from_slice(&u32::MAX.to_le_bytes());

    let positions: Vec<_> = bytes
        .windows(encoded.len())
        .enumerate()
        .filter(|(_, window)| *window == encoded.as_slice())
        .map(|(position, _)| position)
        .collect();
    let [position] = positions[..] else {
        panic!("the outpoint occurs once in the transaction, at {positions:?}");
    };
    bytes[position..position + null.len()].copy_from_slice(&null);
    bytes
}

/// A PQ input must not spend the null outpoint, which only a coinbase input names.
/// `zcash_primitives` doesn't build or read a transaction with such an input, so no verifier
/// sees one.
#[test]
fn a_pq_input_must_not_spend_the_null_outpoint() {
    let _init_guard = zebra_test::init();

    let spend = Spend::unsigned();
    let null = OutPoint {
        hash: Hash([0; 32]),
        index: u32::MAX,
    };
    assert_eq!(
        zp_pq::Input::<bundle::Authorized>::try_from(&transparent::PqInput {
            outpoint: null,
            ..spend.parts.pq_inputs[0].clone()
        }),
        Err(zp_pq::Error::NullPrevout),
    );

    let bytes = with_null_outpoint(&spend.transaction(), spend.parts.pq_inputs[0].outpoint);
    assert!(bytes.zcash_deserialize_into::<Transaction>().is_err());
}

/// A coinbase transaction has no PQ inputs, because PQ inputs are transparent inputs.
#[test]
fn a_coinbase_transaction_has_no_pq_inputs() {
    let _init_guard = zebra_test::init();

    let coinbase = v7_coinbase(
        NU8,
        &[output(1_000, &[OP_TRUE])],
        &[pq_input(PQ_OUTPOINT)],
        &[],
    );
    assert!(coinbase.is_coinbase());

    assert_eq!(
        check_common_consensus_rules(
            &coinbase,
            NU8,
            NetworkUpgrade::Nu8,
            &network(),
            &ShieldedPoolFreezes::builtin(&network())
        ),
        Err(TransactionError::V7ConsensusRule(
            // The count covers legacy and PQ inputs.
            V7ConsensusError::CoinbaseTransparentInputs { tx_in_count: 1 }.to_string()
        )),
    );

    // The script checks refuse the input too, without reading its script.
    let coins = vec![(PQ_OUTPOINT, pq_coin(1_000))];
    assert_eq!(zebra_script::pq_sigop_count(&coinbase, &coins), 0);
    let cached = CachedFfiTransaction::new(
        Arc::new(coinbase),
        Arc::new(Vec::new()),
        Arc::new(coins),
        NetworkUpgrade::Nu8,
    )
    .expect("the coin is paired with the PQ input");
    assert_eq!(cached.pq_context_digest(), None);
    assert_eq!(cached.is_valid_pq(0), Err(zebra_script::Error::TxCoinbase));
}

/// The mempool looks up missing legacy and PQ coins via `AwaitOutput`, preserves PQ input order
/// across mixed mempool and best-chain coins, and enforces spend-kind isolation on unmined coins.
#[tokio::test]
async fn mempool_inputs_resolve_unmined_coins_and_enforce_kind_isolation() {
    let _init_guard = zebra_test::init();

    let run = |spend: Spend,
               best_chain: HashMap<OutPoint, Utxo>,
               unmined: HashMap<OutPoint, transparent::CreatedOutput>| {
        let (asked, asked_outpoints) = std::sync::mpsc::channel();
        let mempool = service_fn(move |request: mempool::Request| {
            let response = match request {
                mempool::Request::AwaitOutput(outpoint) => {
                    asked.send(outpoint).expect("the test holds the receiver");
                    mempool::Response::UnspentOutput(
                        unmined
                            .get(&outpoint)
                            .cloned()
                            .expect("the test populates every expected unmined outpoint"),
                    )
                }
                _ => mempool::Response::CheckedForVerifiedTransactions,
            };
            async move { Ok::<_, BoxError>(response) }
        });
        let (sender, receiver) = tokio::sync::oneshot::channel();
        assert!(sender.send(mempool).is_ok());

        let fut = MempoolTxVerifier::new(&network(), state(best_chain), receiver).oneshot(
            MempoolRequest {
                transaction: Arc::new(spend.transaction()).into(),
                height: NU8,
            },
        );
        (fut, asked_outpoints)
    };

    // 1. A PQ input missing from the best chain resolves from the mempool and verifies.
    let spend = standard_pq_spend();
    let (fut, asked_outpoints) = run(
        spend.clone(),
        HashMap::new(),
        HashMap::from([(
            PQ_OUTPOINT,
            transparent::CreatedOutput::Pq(spend.pq_coins[0]),
        )]),
    );
    let response = fut.await.expect("unmined PQ spend verifies");
    assert_eq!(
        asked_outpoints.try_iter().collect::<Vec<_>>(),
        vec![PQ_OUTPOINT],
    );
    assert_eq!(response.spent_mempool_outpoints, vec![PQ_OUTPOINT]);

    // 2. Two PQ inputs where input 0 is unmined and input 1 is in the best chain preserve input
    //    order when paired with their coins for signature hashing.
    let chain_pq_outpoint = OutPoint {
        hash: Hash([0x18; 32]),
        index: 1,
    };
    let mut mixed_pq = standard_pq_spend();
    let unmined_coin = pq_coin(600_000);
    let mut chain_coin = pq_coin(400_000);
    chain_coin.lock = lock_to(&body_with_checks(2));
    mixed_pq.pq_coins = vec![unmined_coin, chain_coin];
    mixed_pq.parts.pq_inputs = vec![pq_input(PQ_OUTPOINT), pq_input(chain_pq_outpoint)];
    let sighasher = mixed_pq.sighasher();
    let sig0 = KEY.sign_pq_input(&sighasher, 0);
    let sig1 = KEY.sign_pq_input(&sighasher, 1);
    mixed_pq.parts.pq_inputs[0].unlock_script = pq_unlock_script(&[&sig0], &KEY.body());
    mixed_pq.parts.pq_inputs[1].unlock_script =
        pq_unlock_script(&[&sig1, &sig1], &body_with_checks(2));

    let (fut, asked_outpoints) = run(
        mixed_pq,
        HashMap::from([(
            chain_pq_outpoint,
            Utxo::new_pq(chain_coin, Height(1), false),
        )]),
        HashMap::from([(PQ_OUTPOINT, transparent::CreatedOutput::Pq(unmined_coin))]),
    );
    let response = fut
        .await
        .expect("mixed unmined + best-chain PQ inputs preserve input order and verify");
    assert_eq!(
        asked_outpoints.try_iter().collect::<Vec<_>>(),
        vec![PQ_OUTPOINT]
    );
    assert_eq!(response.spent_mempool_outpoints, vec![PQ_OUTPOINT]);

    // 3. Cross-kind unmined spends fail immediately with misbehavior score 100.
    let (fut, _asked) = run(
        spend,
        HashMap::new(),
        HashMap::from([(
            PQ_OUTPOINT,
            transparent::CreatedOutput::Legacy(output(1_000_000, &[OP_TRUE])),
        )]),
    );
    let error = fut
        .await
        .expect_err("PQ input spending an unmined legacy output must be rejected");
    assert_eq!(
        error,
        TransactionError::PqInputSpendsLegacyCoin { pq_input_index: 0 }
    );
    assert_eq!(error.mempool_misbehavior_score(), 100);

    let with_legacy = Spend::signed();
    let (fut, _asked) = run(
        with_legacy.clone(),
        HashMap::from([(PQ_OUTPOINT, with_legacy.coins()[&PQ_OUTPOINT].clone())]),
        HashMap::from([(
            LEGACY_OUTPOINT,
            transparent::CreatedOutput::Pq(pq_coin(100_000)),
        )]),
    );
    let error = fut
        .await
        .expect_err("legacy input spending an unmined PQ output must be rejected");
    assert_eq!(
        error,
        TransactionError::LegacyInputSpendsPqCoin { input_index: 0 }
    );
    assert_eq!(error.mempool_misbehavior_score(), 100);
}

/// Returns a spend whose PQ coin commits to `body`, and whose PQ input pushes `signatures` copies
/// of one valid signature by [`KEY`], then the body.
fn signed_spend_with_body(body: &[u8], signatures: usize) -> Spend {
    let mut spend = Spend::unsigned();
    spend.pq_coins[0].lock = lock_to(body);
    let signature = spend.signature(0);
    spend.parts.pq_inputs[0].unlock_script =
        pq_unlock_script(&vec![&signature[..]; signatures], body);
    spend
}

/// Returns whether `result` is the failure of a PQ input that runs more signature checks than it
/// may.
fn exceeds_check_budget<T>(result: &Result<T, TransactionError>) -> bool {
    matches!(
        result,
        Err(TransactionError::Script(zebra_script::Error::Pq(
            pq::Error::Script(script::Error::Interpreter(
                _,
                interpreter::Error::PqCheckBudget
            ))
        )))
    )
}

/// A block accepts a PQ input that checks 20 valid signatures, and rejects one that checks 21.
#[tokio::test]
async fn a_block_enforces_twenty_checks_per_pq_input() {
    let _init_guard = zebra_test::init();

    verify_block(&signed_spend_with_body(&body_with_checks(20), 20), NU8)
        .await
        .expect("twenty valid signatures pass");

    let result = verify_block(&signed_spend_with_body(&body_with_checks(21), 21), NU8).await;
    assert!(exceeds_check_budget(&result), "{result:?}");
}

/// The consensus limit on a whole PQ input script, its arguments and its body included: 174,080
/// bytes (170 KiB). The tests name the value only here.
const DECIDED_MAX_PQ_INPUT_SCRIPT_BYTES: usize = 174_080;

/// A block accepts a signed PQ input script of up to the limit, and rejects one byte more by the
/// evaluator's size check. `zcash_primitives` builds and reads a transaction with such an input
/// script, so the evaluator is the only check. The sizes derive from the limit in `zcash_script`,
/// which must equal the decided one.
#[tokio::test]
async fn a_block_bounds_a_signed_pq_input_script_at_the_decided_limit() {
    let _init_guard = zebra_test::init();

    assert_eq!(
        pq::MAX_INPUT_SCRIPT_BYTES,
        DECIDED_MAX_PQ_INPUT_SCRIPT_BYTES,
        "zcash_script enforces the decided PQ input script limit"
    );
    let limit = pq::MAX_INPUT_SCRIPT_BYTES;
    // A maximal argument, such as the signature, with its 3-byte push prefix.
    let full_push = pq::MAX_ARGUMENT_BYTES + 3;
    // The fewest filler arguments after the signature that reach one byte past the limit.
    let fillers = (limit + 1 - full_push).div_ceil(full_push);

    // The body drops every filler argument, then checks the signature.
    let mut body = vec![OP_DROP; fillers];
    body.extend(KEY.body());
    let mut spend = Spend::unsigned();
    spend.pq_coins[0].lock = lock_to(&body);
    let signature = spend.signature(0);
    let body_push = pq_unlock_script(&[], &body).as_raw_bytes().len();

    for size in [limit - 1, limit, limit + 1] {
        // The fillers share the bytes that the signature and the body leave.
        let filler_bytes = size - full_push - body_push;
        let arguments: Vec<Vec<u8>> = (0..fillers)
            .map(|index| {
                let pushed = filler_bytes / fillers + usize::from(index < filler_bytes % fillers);
                let argument = pushed - 3;
                assert!((0x100..=pq::MAX_ARGUMENT_BYTES).contains(&argument));
                vec![0x33; argument]
            })
            .collect();
        let arguments: Vec<&[u8]> = [&signature[..]]
            .into_iter()
            .chain(arguments.iter().map(Vec::as_slice))
            .collect();
        let unlock_script = pq_unlock_script(&arguments, &body);
        assert_eq!(unlock_script.as_raw_bytes().len(), size);

        spend.parts.pq_inputs[0].unlock_script = unlock_script;
        let result = verify_block(&spend, NU8).await;
        if size <= limit {
            result.unwrap_or_else(|error| {
                panic!("a block accepts a signed {size}-byte PQ input script: {error}")
            });
        } else {
            assert!(
                matches!(
                    result,
                    Err(TransactionError::Script(zebra_script::Error::Pq(
                        pq::Error::InputSize
                    )))
                ),
                "a block rejects a {size}-byte PQ input script by its size: {result:?}",
            );
        }
    }
}

/// A V7 transaction that spends two P2PKH coins and two PQ coins into a P2PKH output and a PQ
/// output. The coins of each kind share a key and differ in value, so only the digest that an
/// input signs ties it to its coin.
fn built_spend() -> Spend {
    static LEGACY_KEY: LazyLock<TransparentSigningKey> =
        LazyLock::new(TransparentSigningKey::random);
    let p2pkh = LEGACY_KEY.address(NetworkKind::Regtest).script();
    let outpoint = |byte, index| OutPoint {
        hash: Hash([byte; 32]),
        index,
    };

    let mut spend = Spend {
        parts: V7Parts::new(
            vec![input(outpoint(1, 0)), input(outpoint(2, 1))],
            vec![output(12_000_000, &p2pkh_script([0; 20]))],
            vec![pq_input(outpoint(3, 2)), pq_input(outpoint(4, 3))],
            vec![pq_coin(1_000_000)],
            1_000_000,
        ),
        legacy_coins: vec![
            output(3_000_000, p2pkh.as_raw_bytes()),
            output(2_000_000, p2pkh.as_raw_bytes()),
        ],
        pq_coins: vec![pq_coin(5_000_000), pq_coin(4_000_000)],
    };

    let sighasher = spend.sighasher();
    for (index, coin) in spend.legacy_coins.iter().enumerate() {
        let transparent::Input::PrevOut { unlock_script, .. } = &mut spend.parts.inputs[index]
        else {
            unreachable!("the spend has previous outputs");
        };
        *unlock_script = LEGACY_KEY.p2pkh_unlock_script(&sighasher, index, coin);
    }
    spend.sign();

    spend
}

/// Each legacy and PQ input verifies only with the coin that it signed for. Swapping the coins
/// of two inputs of the same kind keeps the transaction's value, but changes the digest that each
/// input signs.
#[tokio::test]
async fn signed_legacy_and_pq_inputs_verify_only_in_their_signed_order() {
    let _init_guard = zebra_test::init();

    let spend = built_spend();
    verify_block(&spend, NU8)
        .await
        .expect("every input of the transaction is signed");

    let mut legacy_swapped = spend.clone();
    legacy_swapped.parts.inputs.swap(0, 1);
    for (input, original) in legacy_swapped
        .parts
        .inputs
        .iter_mut()
        .zip(&spend.parts.inputs)
    {
        let (
            transparent::Input::PrevOut { unlock_script, .. },
            transparent::Input::PrevOut {
                unlock_script: original_script,
                ..
            },
        ) = (input, original)
        else {
            unreachable!("the spend has previous outputs");
        };
        *unlock_script = original_script.clone();
    }
    let transaction = legacy_swapped.transaction();
    let cached = spend.cached(transaction.clone());
    for index in 0..2 {
        assert!(cached.is_valid(index).is_err(), "legacy input {index}");
    }
    let result = verify_block_with(&transaction, spend.coins(), NU8).await;
    assert!(
        matches!(result, Err(TransactionError::Script(_))),
        "{result:?}"
    );

    let mut pq_swapped = spend.clone();
    let outpoints = [
        spend.parts.pq_inputs[0].outpoint,
        spend.parts.pq_inputs[1].outpoint,
    ];
    pq_swapped.parts.pq_inputs[0].outpoint = outpoints[1];
    pq_swapped.parts.pq_inputs[1].outpoint = outpoints[0];
    let transaction = pq_swapped.transaction();
    let cached = spend.cached(transaction.clone());
    for index in 0..2 {
        assert!(
            matches!(cached.is_valid_pq(index), Err(zebra_script::Error::Pq(_))),
            "PQ input {index}"
        );
    }
    let result = verify_block_with(&transaction, spend.coins(), NU8).await;
    assert!(
        matches!(result, Err(TransactionError::Script(_))),
        "{result:?}"
    );
}

/// Returns `unlock_script` with one bit of its first push, the signature, flipped. The bit is in
/// the byte at `offset(length)` of a signature of `length` bytes, so the script keeps its encoding
/// and only the signature check can fail.
fn with_signature_bit_flipped(
    unlock_script: &transparent::Script,
    offset: impl FnOnce(usize) -> usize,
) -> transparent::Script {
    let mut bytes = unlock_script.as_raw_bytes().to_vec();
    let (header, length) = match bytes[0] {
        0x4c => (2, usize::from(bytes[1])),
        0x4d => (3, usize::from(u16::from_le_bytes([bytes[1], bytes[2]]))),
        length => (1, usize::from(length)),
    };
    // The last byte of the push is the hash type, not part of the signature.
    bytes[header + offset(length - 1)] ^= 1;
    transparent::Script::new(&bytes)
}

/// The verifiers check the signature of every legacy and PQ input: a bad signature in any one of
/// them fails that input alone, and the transaction.
#[tokio::test]
async fn every_legacy_and_pq_signature_is_checked() {
    let _init_guard = zebra_test::init();

    let spend = built_spend();
    verify_block(&spend, NU8)
        .await
        .expect("every input of the transaction is signed");
    let (legacy_count, pq_count) = (spend.parts.inputs.len(), spend.parts.pq_inputs.len());
    assert_eq!((legacy_count, pq_count), (2, 2));

    for corrupted in 0..legacy_count + pq_count {
        let mut parts = spend.parts.clone();
        if let Some(input) = parts.inputs.get_mut(corrupted) {
            let transparent::Input::PrevOut { unlock_script, .. } = input else {
                unreachable!("the spend has previous outputs");
            };
            // The last byte of a DER signature ends `s`, so flipping a bit in it keeps the
            // encoding.
            *unlock_script = with_signature_bit_flipped(unlock_script, |length| length - 1);
        } else {
            let input = &mut parts.pq_inputs[corrupted - legacy_count];
            input.unlock_script =
                with_signature_bit_flipped(&input.unlock_script, |length| length / 2);
        }
        let transaction = parts.build();

        let cached = spend.cached(transaction.clone());
        for index in 0..legacy_count {
            assert_eq!(
                cached.is_valid(index).is_err(),
                index == corrupted,
                "legacy input {index} with input {corrupted} corrupted"
            );
        }
        for index in 0..pq_count {
            assert_eq!(
                cached.is_valid_pq(index).is_err(),
                legacy_count + index == corrupted,
                "PQ input {index} with input {corrupted} corrupted"
            );
        }
        let result = verify_block_with(&transaction, spend.coins(), NU8).await;
        assert!(
            matches!(result, Err(TransactionError::Script(_))),
            "input {corrupted} corrupted: {result:?}"
        );
    }
}

/// A block response and a mempool response for the same transaction report the same sigop total:
/// one legacy sigop in its P2PKH output, no P2SH sigops, and one check for each of its two
/// single-key PQ inputs.
#[tokio::test]
async fn block_and_mempool_responses_report_the_same_sigop_total() {
    let _init_guard = zebra_test::init();

    let spend = built_spend();
    let block = verify_block(&spend, NU8)
        .await
        .expect("a block accepts the spend");
    let mempool = verify_in_mempool(&network(), &spend.transaction(), state(spend.coins()), NU8)
        .await
        .expect("the mempool accepts the spend");

    let verified = &mempool.transaction;
    assert_eq!(
        (verified.legacy_sigop_count, verified.p2sh_sigop_count),
        (1, 2)
    );
    assert_eq!((block.sigops, verified.block_sigop_count()), (3, 3));
}

/// The mempool rejects a transaction whose legacy sigops and PQ signature checks together exceed
/// `MAX_STANDARD_TX_SIGOPS`, before it verifies any signature.
///
/// The transaction has 3,986 legacy sigops in its output, and a PQ input that runs 15 checks: a
/// total of 4,001. Its PQ signatures are zeros of the signature length, which fail verification,
/// so a verifier that checked them first would return a script error.
#[tokio::test]
async fn the_mempool_counts_pq_checks_towards_the_sigop_limit_before_verifying_them() {
    let _init_guard = zebra_test::init();

    const COIN: u64 = 100_000_000;
    let body = body_with_checks(15);
    let mut signature = vec![0; pq::MAX_ARGUMENT_BYTES - 1];
    signature.push(0x01);

    let mut pq_input = pq_input(PQ_OUTPOINT);
    pq_input.unlock_script = pq_unlock_script(&vec![&signature[..]; 15], &body);
    let fee = COIN / 10;
    let spend = Spend {
        parts: V7Parts::new(
            Vec::new(),
            vec![output(COIN - fee, &vec![OP_CHECKSIG; 3_986])],
            vec![pq_input],
            Vec::new(),
            i64::try_from(fee).expect("a valid fee"),
        ),
        legacy_coins: Vec::new(),
        pq_coins: vec![transparent::PqOutput::new(amount(COIN), lock_to(&body))],
    };
    let transaction = spend.transaction();
    assert_eq!(transaction.sigops(), 3_986);
    assert_eq!(
        zebra_script::pq_sigop_count(&transaction, &spend.pq_spent()),
        15
    );

    assert_eq!(
        verify_in_mempool(&network(), &transaction, state(spend.coins()), NU8)
            .await
            .map(|_| ()),
        Err(TransactionError::NonStandardSigops { sigops: 4_001 }),
    );
}

/// A legacy input and a PQ input can't spend the same coin, and neither can two inputs of the
/// same kind. The V7 rules of `zcash_primitives` reject such a transaction, before the verifiers
/// look up any coin.
#[tokio::test]
async fn duplicate_outpoints_across_and_within_legacy_and_pq_fail_before_state_lookup() {
    let _init_guard = zebra_test::init();

    let spend = Spend::signed();

    let mut duplicate_pq = spend.parts.clone();
    duplicate_pq
        .pq_inputs
        .push(duplicate_pq.pq_inputs[0].clone());

    let mut across_kinds = spend.parts.clone();
    across_kinds.inputs[0] = input(PQ_OUTPOINT);

    let mut duplicate_legacy = spend.parts.clone();
    duplicate_legacy.inputs.push(input(LEGACY_OUTPOINT));

    for (parts, outpoint) in [
        (duplicate_pq, PQ_OUTPOINT),
        (across_kinds, PQ_OUTPOINT),
        (duplicate_legacy, LEGACY_OUTPOINT),
    ] {
        let transaction = parts.build();
        let library_error = V7ConsensusError::DuplicateTransparentPrevout {
            prevout: bundle::OutPoint::new(outpoint.hash.0, outpoint.index),
        };
        let duplicate = Err(TransactionError::V7ConsensusRule(library_error.to_string()));

        assert_eq!(
            verify_in_block(
                &network(),
                &transaction,
                HashMap::new(),
                no_state(),
                NU8,
                DateTime::<Utc>::MAX_UTC,
            )
            .await,
            duplicate,
        );
        assert_eq!(
            verify_in_mempool(&network(), &transaction, no_state(), NU8)
                .await
                .map(|_| ()),
            duplicate.map(|_: BlockResponse| ()),
        );
        assert_eq!(parts.data().check_v7_consensus_rules(), Err(library_error));
    }
}

/// The verifiers sum the values of the spent coins and the outputs without wrapping, and reject a
/// transparent value pool delta that is off by one zatoshi in either direction.
#[tokio::test]
async fn v7_transparent_value_sums_reject_overflow_wrapping_and_off_by_one_deltas() {
    let _init_guard = zebra_test::init();

    let max_money = u64::try_from(MAX_MONEY).expect("a positive amount");
    // 8,785 coins of `MAX_MONEY` total more than `u64::MAX`, and wrap modulo 2^64 to the value of
    // the output. 4,393 coins of `MAX_MONEY` total more than `i64::MAX`.
    for (count, created) in [
        (
            8_785,
            u64::try_from(8_785 * u128::from(max_money) % (1 << 64)).expect("a remainder"),
        ),
        (4_393, 1_000),
    ] {
        let pq_inputs: Vec<_> = (0..count)
            .map(|index| {
                pq_input(OutPoint {
                    hash: Hash([0xaa; 32]),
                    index,
                })
            })
            .collect();
        let spent_utxos: HashMap<_, _> = pq_inputs
            .iter()
            .map(|input| {
                (
                    input.outpoint,
                    Utxo::new_pq(pq_coin(max_money), Height(1), false),
                )
            })
            .collect();
        let transaction = V7Parts::new(
            Vec::new(),
            vec![output(created, &[OP_TRUE])],
            pq_inputs,
            Vec::new(),
            0,
        )
        .build();

        assert_eq!(
            check::transparent_delta_matches_spent_coins(&transaction, &spent_utxos),
            Err(TransactionError::SpentValueDeltaMismatch),
            "the sum of {count} PQ coins of MAX_MONEY must not wrap",
        );
    }

    for delta_offset in [-1, 1] {
        let mut spend = Spend::unsigned();
        spend.parts.transparent_delta += delta_offset;
        spend.sign();

        assert_eq!(
            verify_block(&spend, NU8).await,
            Err(TransactionError::SpentValueDeltaMismatch),
            "a transparent delta off by {delta_offset} is invalid",
        );
    }
}

/// A coinbase coin of either kind can be spent only once it has 100 confirmations. On Mainnet, a
/// transaction that spends one can't have legacy or PQ outputs.
#[test]
fn coinbase_coins_of_both_kinds_obey_maturity_and_shielding() {
    let _init_guard = zebra_test::init();

    let spend = Spend {
        parts: V7Parts::new(
            vec![input(LEGACY_OUTPOINT)],
            vec![output(50_000, &[OP_TRUE])],
            vec![pq_input(PQ_OUTPOINT)],
            vec![pq_coin(50_000)],
            100_000,
        ),
        legacy_coins: vec![output(100_000, &[OP_TRUE])],
        pq_coins: vec![pq_coin(100_000)],
    };
    let created = Height(12);

    for coinbase_coin in [LEGACY_OUTPOINT, PQ_OUTPOINT] {
        let mut coins = spend.coins();
        let utxo = coins.get_mut(&coinbase_coin).expect("a spent coin");
        utxo.from_coinbase = true;
        utxo.height = created;

        for keep_legacy_output in [false, true] {
            for keep_pq_output in [false, true] {
                let mut parts = spend.parts.clone();
                if !keep_legacy_output {
                    parts.outputs.clear();
                }
                if !keep_pq_output {
                    parts.pq_outputs.clear();
                }
                parts.transparent_delta = 200_000
                    - parts
                        .outputs
                        .iter()
                        .map(|output| i64::from(output.value))
                        .chain(
                            parts
                                .pq_outputs
                                .iter()
                                .map(|output| i64::from(output.value)),
                        )
                        .sum::<i64>();
                let transaction = parts.build();

                for age in [99, 100] {
                    let result = check::tx_transparent_coinbase_spends_maturity(
                        &Network::Mainnet,
                        &transaction,
                        Height(created.0 + age),
                        Arc::new(HashMap::new()),
                        &coins,
                    );
                    let Err(TransactionError::ValidateContextError(error)) = &result else {
                        assert!(
                            !keep_legacy_output && !keep_pq_output && age == 100,
                            "{result:?}"
                        );
                        continue;
                    };

                    if keep_legacy_output || keep_pq_output {
                        assert!(
                            matches!(
                                **error,
                                zs::ValidateContextError::UnshieldedTransparentCoinbaseSpend {
                                    outpoint,
                                    ..
                                } if outpoint == coinbase_coin
                            ),
                            "{error:?}"
                        );
                    } else {
                        assert_eq!(age, 99);
                        assert!(
                            matches!(
                                **error,
                                zs::ValidateContextError::ImmatureTransparentCoinbaseSpend {
                                    outpoint,
                                    ..
                                } if outpoint == coinbase_coin
                            ),
                            "{error:?}"
                        );
                    }
                }
            }
        }
    }
}

/// The mempool rejects a spend of a PQ coinbase coin with 99 confirmations, and accepts it with
/// 100. Regtest allows coinbase coins to be spent into transparent outputs.
#[tokio::test]
async fn the_mempool_enforces_the_maturity_of_a_pq_coinbase_coin_at_99_and_100() {
    let _init_guard = zebra_test::init();

    let spend = standard_pq_spend();
    let created = Height(12);
    let coins = HashMap::from([(PQ_OUTPOINT, Utxo::new_pq(spend.pq_coins[0], created, true))]);
    let transaction = spend.transaction();

    let immature = verify_in_mempool(
        &network(),
        &transaction,
        state(coins.clone()),
        Height(created.0 + 99),
    )
    .await;
    assert!(
        matches!(
            &immature,
            Err(TransactionError::ValidateContextError(error))
                if matches!(
                    **error,
                    zs::ValidateContextError::ImmatureTransparentCoinbaseSpend { outpoint, .. }
                        if outpoint == PQ_OUTPOINT
                )
        ),
        "{:?}",
        immature.map(|_| ())
    );

    verify_in_mempool(
        &network(),
        &transaction,
        state(coins),
        Height(created.0 + 100),
    )
    .await
    .expect("a PQ coinbase coin with 100 confirmations can be spent");
}
