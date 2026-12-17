//! The chain value pools that the real state keeps for V7 transactions between all pools.

use std::convert::Infallible;

use incrementalmerkletree::{Hashable, Level};
use orchard::{
    keys::{FullViewingKey, Scope, SpendAuthorizingKey, SpendingKey},
    tree::MerkleHashOrchard,
};
use rand::{rngs::StdRng, SeedableRng};
use sapling_crypto::{
    keys::PreparedIncomingViewingKey,
    note_encryption::{try_sapling_note_decryption, Zip212Enforcement},
    zip32::ExtendedSpendingKey,
};
use zcash_primitives::transaction::{
    builder::{BuildConfig, Builder, BundlePadding},
    fees::zip317::FeeRule,
    TxVersion,
};
use zcash_protocol::{memo::MemoBytes, value::Zatoshis};
use zcash_transparent::{
    address::TransparentAddress,
    builder::{NoPqKeys, TransparentSigningSet},
    bundle::{OutPoint, TxOut},
};

use zebra_chain::{
    block::ChainHistoryBlockTxAuthCommitmentHash, parameters::testnet::ConfiguredActivationHeights,
};
use zebra_state as zs;

use super::*;

/// The block subsidy before NU7: 12.5 ZEC, halved by the Blossom block interval.
pub(super) const SUBSIDY: i64 = 625_000_000;
/// The block subsidy from NU7, which has three blocks in the time of one.
const NU7_SUBSIDY: i64 = 208_333_333;

/// Returns the siblings on the path from the leaf at `position` to the root.
pub(super) fn path<H: Hashable + Clone>(leaves: &[H], mut position: usize) -> Vec<H> {
    let mut nodes = leaves.to_vec();
    (0..32)
        .map(|level| {
            let level = Level::from(level);
            let empty = H::empty_root(level);
            let sibling = nodes.get(position ^ 1).unwrap_or(&empty).clone();
            nodes = nodes
                .chunks(2)
                .map(|pair| H::combine(level, &pair[0], pair.get(1).unwrap_or(&empty)))
                .collect();
            position /= 2;
            sibling
        })
        .collect()
}

pub(super) fn zatoshis(value: i64) -> Zatoshis {
    Zatoshis::from_nonnegative_i64(value).unwrap()
}

/// What a test transaction spends or creates in each pool, in zatoshis. Zero is nothing.
#[derive(Clone, Copy, Default)]
pub(super) struct Values {
    pub(super) transparent: i64,
    pub(super) sapling: i64,
    pub(super) orchard: i64,
    pub(super) ironwood: i64,
}

/// The note commitments of the chain, and the notes and outputs of the test's keys.
pub(super) struct Wallet {
    pub(super) network: Network,
    pub(super) sapling_leaves: Vec<sapling_crypto::Node>,
    /// The Orchard and the Ironwood note commitments.
    pub(super) orchard_leaves: [Vec<MerkleHashOrchard>; 2],
    pub(super) sapling_notes: Vec<(usize, sapling_crypto::Note)>,
    pub(super) orchard_notes: [Vec<(usize, orchard::Note)>; 2],
    pub(super) outputs: Vec<(OutPoint, TxOut<Zatoshis>)>,
}

impl Wallet {
    pub(super) fn sapling_key() -> ExtendedSpendingKey {
        ExtendedSpendingKey::master(&[]).unwrap()
    }

    pub(super) fn orchard_key() -> SpendingKey {
        SpendingKey::from_bytes([7; 32]).unwrap()
    }

    fn transparent_key() -> (TransparentSigningSet, secp256k1::PublicKey) {
        let mut keys = TransparentSigningSet::new();
        let key = keys.add_key(secp256k1::SecretKey::from_secret_bytes([7; 32]).unwrap());
        (keys, key)
    }

    /// Adds the outputs of `transaction` to the trees, and the ones of the test's keys to the
    /// notes and outputs that can be spent.
    pub(super) fn scan(&mut self, transaction: &Transaction) {
        let ivk = Self::sapling_key()
            .to_diversifiable_full_viewing_key()
            .fvk()
            .vk
            .ivk();
        let ivk = PreparedIncomingViewingKey::new(&ivk);
        for output in transaction
            .sapling_bundle()
            .iter()
            .flat_map(|bundle| bundle.shielded_outputs())
        {
            if let Some((note, ..)) =
                try_sapling_note_decryption(&ivk, output, Zip212Enforcement::On)
            {
                if note.value().inner() > 0 {
                    self.sapling_notes.push((self.sapling_leaves.len(), note));
                }
            }
            self.sapling_leaves
                .push(sapling_crypto::Node::from_cmu(output.cmu()));
        }

        let ivk = FullViewingKey::from(&Self::orchard_key()).to_ivk(Scope::External);
        for (pool, bundle) in [transaction.orchard_bundle(), transaction.ironwood_bundle()]
            .into_iter()
            .enumerate()
        {
            let Some(bundle) = bundle else { continue };
            for (index, action) in bundle.actions().iter().enumerate() {
                let leaves = &mut self.orchard_leaves[pool];
                if let Some((note, ..)) = bundle.decrypt_output_with_key(index, &ivk) {
                    if note.value().inner() > 0 {
                        self.orchard_notes[pool].push((leaves.len(), note));
                    }
                }
                leaves.push(MerkleHashOrchard::from_cmx(action.cmx()));
            }
        }

        let script = TransparentAddress::from_pubkey(&Self::transparent_key().1).script();
        let script = zcash_transparent::address::Script::from(script);
        for (index, output) in transaction
            .transparent_bundle()
            .iter()
            .flat_map(|bundle| bundle.vout().iter().enumerate())
        {
            if *output.script_pubkey() == script {
                let outpoint = OutPoint::new(transaction.hash().0, index.try_into().unwrap());
                self.outputs.push((outpoint, output.clone()));
            }
        }
    }

    /// Returns a signed and proven V7 transaction that spends the one note or output of each
    /// value in `spent`, and creates `created`.
    pub(super) fn v7(
        &mut self,
        height: Height,
        spent: Values,
        created: Values,
    ) -> Arc<Transaction> {
        let sapling_key = Self::sapling_key();
        let sapling_viewing_key = sapling_key.to_diversifiable_full_viewing_key();
        let orchard_viewing_key = FullViewingKey::from(&Self::orchard_key());
        let orchard_address = orchard_viewing_key.address_at(0u32, Scope::External);
        let (transparent_keys, public_key) = Self::transparent_key();

        let sapling_spend = (spent.sapling > 0).then(|| {
            let index = self
                .sapling_notes
                .iter()
                .position(|(_, note)| note.value().inner() == spent.sapling as u64)
                .expect("the wallet has the Sapling note");
            let (position, note) = self.sapling_notes.remove(index);
            let path = sapling_crypto::MerklePath::from_parts(
                path(&self.sapling_leaves, position),
                (position as u64).into(),
            )
            .unwrap();
            (note, path)
        });
        let orchard_leaves = &self.orchard_leaves;
        let orchard_notes = &mut self.orchard_notes;
        let mut orchard_spend = |pool: usize, value: i64| {
            (value > 0).then(|| {
                let notes = &mut orchard_notes[pool];
                let index = notes
                    .iter()
                    .position(|(_, note)| note.value().inner() == value as u64)
                    .expect("the wallet has the Orchard or Ironwood note");
                let (position, note) = notes.remove(index);
                let siblings = path(&orchard_leaves[pool], position).try_into().unwrap();
                let path =
                    orchard::tree::MerklePath::from_parts(position.try_into().unwrap(), siblings);
                (note, path)
            })
        };
        let orchard = orchard_spend(0, spent.orchard);
        let ironwood = orchard_spend(1, spent.ironwood);
        let orchard_anchor = |spend: &Option<(orchard::Note, orchard::tree::MerklePath)>| {
            spend
                .as_ref()
                .map_or(orchard::Anchor::empty_tree(), |(note, path)| {
                    path.root(note.commitment().into())
                })
        };

        let mut builder = Builder::new(
            self.network.clone(),
            height.0.into(),
            BuildConfig::Standard {
                sapling_anchor: Some(sapling_spend.as_ref().map_or(
                    sapling_crypto::Anchor::empty_tree(),
                    |(note, path)| {
                        path.root(sapling_crypto::Node::from_cmu(&note.cmu()))
                            .into()
                    },
                )),
                orchard_anchor: Some(orchard_anchor(&orchard)),
                ironwood_anchor: Some(orchard_anchor(&ironwood)),
                orchard_padding: BundlePadding::DEFAULT,
                ironwood_padding: BundlePadding::DEFAULT,
            },
        );
        builder
            .propose_version::<Infallible>(TxVersion::V7)
            .unwrap();

        if spent.transparent > 0 {
            let index = self
                .outputs
                .iter()
                .position(|(_, output)| output.value() == zatoshis(spent.transparent))
                .expect("the wallet has the transparent output");
            let (outpoint, output) = self.outputs.remove(index);
            builder
                .add_transparent_p2pkh_input(public_key, outpoint, output)
                .unwrap();
        }
        if let Some((note, path)) = sapling_spend {
            builder
                .add_sapling_spend::<Infallible>(sapling_viewing_key.fvk().clone(), note, path)
                .unwrap();
        }
        if let Some((note, path)) = orchard {
            builder
                .add_orchard_spend::<Infallible>(orchard_viewing_key.clone(), note, path)
                .unwrap();
        }
        if let Some((note, path)) = ironwood {
            builder
                .add_ironwood_spend::<Infallible>(orchard_viewing_key.clone(), note, path)
                .unwrap();
        }
        let memo = MemoBytes::empty;
        if created.transparent > 0 {
            let address = TransparentAddress::from_pubkey(&public_key);
            builder
                .add_transparent_output(&address, zatoshis(created.transparent))
                .unwrap();
        }
        if created.sapling > 0 {
            let (_, address) = sapling_viewing_key.default_address();
            builder
                .add_sapling_output::<Infallible>(None, address, zatoshis(created.sapling), memo())
                .unwrap();
        }
        // An Orchard output can only be change, to the address of a spent note.
        if created.orchard > 0 {
            builder
                .add_orchard_change_output::<Infallible>(
                    orchard_viewing_key.clone(),
                    None,
                    orchard_address,
                    zatoshis(created.orchard),
                    memo(),
                )
                .unwrap();
        }
        if created.ironwood > 0 {
            builder
                .add_ironwood_output::<Infallible>(
                    None,
                    orchard_address,
                    zatoshis(created.ironwood),
                    memo(),
                )
                .unwrap();
        }

        let orchard_keys = [SpendAuthorizingKey::from(&Self::orchard_key())];
        build(
            builder,
            height,
            &transparent_keys,
            &[sapling_key],
            &orchard_keys,
        )
    }
}

/// Builds a transaction. Each height has its own seed, because equal seeds can repeat the
/// nullifiers of padding notes.
pub(super) fn build(
    builder: Builder<Network, ()>,
    height: Height,
    transparent_keys: &TransparentSigningSet,
    sapling_keys: &[ExtendedSpendingKey],
    orchard_keys: &[SpendAuthorizingKey],
) -> Arc<Transaction> {
    let prover = crate::primitives::sapling::prover();
    let result = builder
        .build(
            transparent_keys,
            &NoPqKeys,
            sapling_keys,
            orchard_keys,
            StdRng::seed_from_u64(height.0.into()),
            prover,
            prover,
            &FeeRule::standard(),
        )
        .expect("the test transaction is balanced");
    let mut bytes = Vec::new();
    result.transaction().write(&mut bytes).unwrap();
    bytes.zcash_deserialize_into().unwrap()
}

/// The real state keeps the right chain value pools when V7 transactions move value out of the
/// Orchard and Sapling pools, and in both directions between the transparent and Ironwood pools.
///
/// Every note, anchor, proof and signature is real. The expected changes are written out by
/// hand, and the pools always add up to the block subsidies.
#[test]
fn nu8_state_value_pools_follow_v7_transactions() {
    let _init_guard = zebra_test::init();
    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            canopy: Some(1),
            nu5: Some(1),
            nu6: Some(1),
            nu6_1: Some(1),
            nu6_2: Some(1),
            nu6_3: Some(2),
            nu7: Some(3),
            nu8: Some(4),
            ..Default::default()
        }
        .into(),
    );
    let mut wallet = Wallet {
        network: network.clone(),
        sapling_leaves: Vec::new(),
        orchard_leaves: Default::default(),
        sapling_notes: Vec::new(),
        orchard_notes: Default::default(),
        outputs: Vec::new(),
    };

    // What the V7 transaction of each block from NU8 spends and creates. Each logical action
    // costs 1,000 zatoshis, and each shielded bundle has two of them.
    let v7 = [
        // 1 transparent output, Sapling, Orchard and Ironwood: 7 actions.
        (
            Values {
                sapling: SUBSIDY,
                orchard: SUBSIDY,
                ..Default::default()
            },
            Values {
                transparent: 199_993_000,
                sapling: 200_000_000,
                orchard: 100_000_000,
                ironwood: 750_000_000,
            },
            7_000,
        ),
        // 1 transparent input and output, Sapling and Ironwood: 5 actions.
        (
            Values {
                transparent: 199_993_000,
                sapling: 200_000_000,
                ..Default::default()
            },
            Values {
                transparent: 99_988_000,
                ironwood: 300_000_000,
                ..Default::default()
            },
            5_000,
        ),
        // 1 transparent output, Orchard and Ironwood: 5 actions.
        (
            Values {
                orchard: 100_000_000,
                ironwood: 300_000_000,
                ..Default::default()
            },
            Values {
                transparent: 349_995_000,
                ironwood: 50_000_000,
                ..Default::default()
            },
            5_000,
        ),
    ];
    // The change of the transparent, Sapling, Orchard and Ironwood pools and of the burned fees
    // in each block. The miner gets 40% of the fees.
    let changes: [[i64; 5]; 6] = [
        [0, 0, SUBSIDY, 0, 0],
        [0, SUBSIDY, 0, 0, 0],
        [NU7_SUBSIDY, 0, 0, 0, 0],
        [
            NU7_SUBSIDY + 2_800 + 199_993_000,
            -425_000_000,
            -525_000_000,
            750_000_000,
            4_200,
        ],
        [
            NU7_SUBSIDY + 2_000 - 100_005_000,
            -200_000_000,
            0,
            300_000_000,
            3_000,
        ],
        [
            NU7_SUBSIDY + 2_000 + 349_995_000,
            0,
            -100_000_000,
            -250_000_000,
            3_000,
        ],
    ];

    // The state's tasks belong to this runtime, which shuts down before the test returns. Only
    // the proof and signature verifiers' workers use the shared runtime.
    let state_runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let (state, read) = state_runtime.block_on(async {
        let (state, read, _, _) = zs::init(
            zs::Config::ephemeral(),
            &network,
            Height(0),
            zebra_chain::parameters::ShieldedPoolFreezes::builtin(&network),
            0,
        )
        .await;
        (tower::buffer::Buffer::new(state, 10), read)
    });

    zebra_test::MULTI_THREADED_RUNTIME.block_on(async move {
        state
            .clone()
            .oneshot(zs::Request::CommitCheckpointVerifiedBlock(
                block::genesis::regtest_genesis_block().into(),
            ))
            .await
            .unwrap();

        let mut expected = [0; 5];
        for (height, change) in (1..).map(Height).zip(changes) {
            let mut block = if height < Height(3) {
                // A coinbase transaction can pay to the Orchard pool until NU6.3, and to the
                // Sapling pool until NU8.
                let mut builder = Builder::new(
                    network.clone(),
                    height.0.into(),
                    BuildConfig::Coinbase { miner_data: None },
                );
                if height == Height(1) {
                    builder
                        .add_orchard_output::<Infallible>(
                            Some([0; 32].into()),
                            FullViewingKey::from(&Wallet::orchard_key())
                                .address_at(0u32, Scope::External),
                            zatoshis(SUBSIDY),
                            MemoBytes::empty(),
                        )
                        .unwrap();
                } else {
                    let viewing_key = Wallet::sapling_key().to_diversifiable_full_viewing_key();
                    builder
                        .add_sapling_output::<Infallible>(
                            Some(sapling_crypto::keys::OutgoingViewingKey([0; 32])),
                            viewing_key.default_address().1,
                            zatoshis(SUBSIDY),
                            MemoBytes::empty(),
                        )
                        .unwrap();
                }
                let coinbase = build(builder, height, &Default::default(), &[], &[]);
                block_with(&network, vec![coinbase])
            } else if height < Height(4) {
                block_at(&network, height, 0, Vec::new())
            } else {
                let (spent, created, fee) = v7[height.0 as usize - 4];
                let transaction = wallet.v7(height, spent, created);
                assert_eq!(transaction.version(), 7);
                assert_eq!(stated_fee(&transaction), Some(fee));
                block_at(&network, height, fee * 4 / 10, vec![transaction])
            };

            let zs::ReadResponse::ChainInfo(info) = read
                .clone()
                .oneshot(zs::ReadRequest::ChainInfo)
                .await
                .unwrap()
            else {
                panic!("expected chain info")
            };
            let auth_root = block.auth_data_root();
            let header = Arc::make_mut(&mut Arc::make_mut(&mut block).header);
            header.previous_block_hash = info.tip_hash;
            header.time = info.cur_time.into();
            header.difficulty_threshold = info.expected_difficulty;
            header.commitment_bytes =
                <[u8; 32]>::from(ChainHistoryBlockTxAuthCommitmentHash::from_commitments(
                    &info
                        .chain_history_root
                        .unwrap_or(block::CHAIN_HISTORY_ACTIVATION_RESERVED.into()),
                    &auth_root,
                ))
                .into();

            let transactions = BlockTxVerifier::new(&network, state.clone());
            let transactions = tower::buffer::Buffer::new(transactions, 1);
            SemanticBlockVerifier::new(&network, state.clone(), transactions)
                .oneshot(Request::Commit(block.clone()))
                .await
                .unwrap_or_else(|error| panic!("block {height:?} is valid: {error:?}"));
            for transaction in &block.transactions {
                wallet.scan(transaction);
            }

            let zs::ReadResponse::TipPoolValues {
                tip_height,
                value_balance: pools,
                ..
            } = read
                .clone()
                .oneshot(zs::ReadRequest::TipPoolValues)
                .await
                .unwrap()
            else {
                panic!("expected the pool values")
            };
            assert_eq!(tip_height, height);
            for (total, change) in expected.iter_mut().zip(change) {
                *total += change;
            }
            assert_eq!(
                [
                    pools.transparent_amount(),
                    pools.sapling_amount(),
                    pools.orchard_amount(),
                    pools.ironwood_amount(),
                    pools.nsm_amount(),
                ]
                .map(|amount| amount.zatoshis()),
                expected,
                "pools after {height:?}"
            );
            let issued = 2 * SUBSIDY.min(i64::from(height.0) * SUBSIDY / 2)
                + i64::from(height.0.saturating_sub(2)) * NU7_SUBSIDY;
            assert_eq!(expected.iter().sum::<i64>(), issued, "{height:?}");
        }
    });
}
