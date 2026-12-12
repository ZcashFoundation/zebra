//! A chain of blocks with V7 coinbase transactions in the real state.

use std::convert::Infallible;

use futures::{future::BoxFuture, FutureExt};
use rand::{rngs::StdRng, SeedableRng};
use zcash_primitives::transaction::{
    builder::{BuildConfig, Builder, BundlePadding},
    fees::{transparent::InputSize, FeeRule},
    TxVersion,
};
use zcash_protocol::{memo::MemoBytes, value::Zatoshis};
use zcash_transparent::{
    address::TransparentAddress,
    builder::{NoPqKeys, TransparentSigningSet},
    bundle::OutPoint,
};

use zebra_chain::{
    block::ChainHistoryBlockTxAuthCommitmentHash, parameters::NetworkKind, transaction::UnminedTx,
};
use zebra_state as zs;

use crate::transaction::{MempoolRequest, MempoolTxVerifier};

use super::{coinbase_attacks::overpaying, *};

const NU8: u32 = 3;
/// The first height where the NSM value balance is paid out again.
const REISSUANCE: u32 = 105;
/// The first height after the funding streams, which pay 12% into the lockbox.
const STREAMS_STOP: u32 = 700;
/// The first height after the first halving: 2 + 864 * (1 - 1/144 - 1/288), rounded up.
const HALVING: u32 = 857;
/// The state finalizes the blocks that are 1,000 blocks below the tip.
const TIP: u32 = 1_130;
const FINALIZED_TIP: u32 = TIP - 1_000;
/// `floor(6,931,680,000 / 864)`, in units of 10^-10 of the NSM value balance.
const REISSUED_FRACTION: i128 = 8_022_777;
const INITIAL_NSM: i64 = 5_000_000_000;

/// The total fees of the blocks at these heights, whose second transaction shields the coinbase
/// output of an earlier height.
const SPENDS: [(u32, u32, i64); 3] = [
    // The first height where the first V7 coinbase is mature, before the reissuance.
    (NU8 + 100, NU8, 100_000_004),
    (REISSUANCE, NU8 + 1, 100_000_009),
    // 60% of these fees are more than the block subsidy.
    (900, NU8 + 2, 183_000_001),
];
/// The heights of the coinbase transactions that pay an Ironwood output.
const IRONWOOD_PAYOUTS: [u32; 2] = [REISSUANCE - 1, REISSUANCE + 1];

type State = tower::buffer::Buffer<
    tower::util::BoxService<zs::Request, zs::Response, BoxError>,
    zs::Request,
>;

/// A fee rule for any fee. The one of `zcash_primitives` needs a feature.
struct FixedFee(Zatoshis);

impl FeeRule for FixedFee {
    type Error = Infallible;

    fn fee_required<P: zcash_protocol::consensus::Parameters>(
        &self,
        _params: &P,
        _target_height: zcash_protocol::consensus::BlockHeight,
        _transparent_input_sizes: impl IntoIterator<Item = InputSize>,
        _transparent_output_sizes: impl IntoIterator<Item = usize>,
        _sapling_input_count: usize,
        _sapling_output_count: usize,
        _orchard_action_count: usize,
        _ironwood_action_count: usize,
    ) -> Result<Zatoshis, Infallible> {
        Ok(self.0)
    }
}

/// The chain's balances after a block, and what its coinbase pays, worked out by this test.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Balances {
    transparent: i64,
    ironwood: i64,
    deferred: i64,
    nsm: i64,
    /// The balance of the miner's address, and everything that it got.
    address: i64,
    received: i64,
}

/// Returns the subsidy, lockbox deposit and payout of the block at `height`, and the balances
/// after it.
fn next(height: u32, before: Balances, outputs: &[i64]) -> ([i64; 3], Balances) {
    let mut after = before;
    let scheduled = match height {
        1 => 625_000_000,
        2..HALVING => 208_333_333,
        _ => 104_166_666,
    };
    if height == 2 {
        after.nsm += INITIAL_NSM;
    }
    let reissued = if height >= REISSUANCE {
        let product = i128::from(before.nsm) * REISSUED_FRACTION;
        i64::try_from((product + 9_999_999_999) / 10_000_000_000).unwrap()
    } else {
        0
    };
    let subsidy = scheduled + reissued;
    let deposit = if (NU8..STREAMS_STOP).contains(&height) {
        subsidy * 12 / 100
    } else {
        0
    };
    let spend = SPENDS.iter().find(|spend| spend.0 == height);
    let fees = spend.map_or(0, |spend| spend.2);
    let burned = fees * 6 / 10;
    let payout = subsidy - deposit + fees - burned;

    if let Some((_, created, fees)) = spend {
        let spent = outputs[*created as usize];
        after.transparent -= spent;
        after.address -= spent;
        after.ironwood += spent - fees;
    }
    if IRONWOOD_PAYOUTS.contains(&height) {
        after.ironwood += payout;
    } else {
        after.transparent += payout;
        if height >= NU8 {
            after.address += payout;
            after.received += payout;
        }
    }
    after.deferred += deposit;
    after.nsm += burned - reissued;

    ([subsidy, deposit, payout], after)
}

fn secret_key() -> (TransparentSigningSet, secp256k1::PublicKey) {
    let mut keys = TransparentSigningSet::new();
    let key = keys.add_key(secp256k1::SecretKey::from_secret_bytes([7; 32]).unwrap());
    (keys, key)
}

fn miner_address() -> transparent::Address {
    match TransparentAddress::from_pubkey(&secret_key().1) {
        TransparentAddress::PublicKeyHash(hash) => {
            transparent::Address::from_pub_key_hash(NetworkKind::Testnet, hash)
        }
        _ => unreachable!("a public key hashes to a P2PKH address"),
    }
}

/// Returns a V7 transaction that spends the first output of `coinbase` to an Ironwood output, or
/// to a transparent output.
fn spend(
    network: &Network,
    height: u32,
    coinbase: &Transaction,
    fee: i64,
    shield: bool,
) -> Arc<Transaction> {
    let (keys, public_key) = secret_key();
    let output = coinbase.transparent_bundle().unwrap().vout()[0].clone();
    let fee = Zatoshis::from_nonnegative_i64(fee).unwrap();
    let value = (output.value() - fee).unwrap();

    let mut builder = Builder::new(
        network.clone(),
        height.into(),
        BuildConfig::Standard {
            sapling_anchor: None,
            orchard_anchor: None,
            ironwood_anchor: Some(orchard::Anchor::empty_tree()),
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    );
    builder
        .propose_version::<Infallible>(TxVersion::V7)
        .unwrap();
    builder
        .add_transparent_p2pkh_input(public_key, OutPoint::new(coinbase.hash().0, 0), output)
        .unwrap();
    if shield {
        let key = orchard::keys::SpendingKey::from_bytes([1; 32]).unwrap();
        let address = orchard::keys::FullViewingKey::from(&key)
            .address_at(0u32, orchard::keys::Scope::External);
        builder
            .add_ironwood_output::<Infallible>(None, address, value, MemoBytes::empty())
            .unwrap();
    } else {
        builder
            .add_transparent_output(&TransparentAddress::from_pubkey(&public_key), value)
            .unwrap();
    }
    let prover = crate::primitives::sapling::prover();
    let result = builder
        .build(
            &keys,
            &NoPqKeys,
            &[],
            &[],
            StdRng::seed_from_u64(height.into()),
            prover,
            prover,
            &FixedFee(fee),
        )
        .expect("the test transaction is balanced");
    let mut bytes = Vec::new();
    result.transaction().write(&mut bytes).unwrap();
    bytes.zcash_deserialize_into().unwrap()
}

/// Returns `block` with one bit of the Ironwood binding signature of its coinbase flipped.
fn broken_signature(block: &Block) -> Arc<Block> {
    let bundle = block.transactions[0].ironwood_bundle().unwrap();
    let signature = <[u8; 64]>::from(bundle.authorization().binding_signature());
    let mut bytes = block.zcash_serialize_to_vec().unwrap();
    let position = bytes
        .windows(signature.len())
        .position(|window| window == signature)
        .expect("the block has the signature");
    bytes[position + 32] ^= 1;
    let broken: Arc<Block> = bytes.zcash_deserialize_into().unwrap();
    assert_eq!(broken.hash(), block.hash());
    assert_eq!(broken.transactions[0].hash(), block.transactions[0].hash());
    broken
}

/// A real state, on its own runtime, so that dropping it closes its database.
struct Node {
    network: Network,
    state: State,
    read: zs::ReadStateService,
    _runtime: tokio::runtime::Runtime,
}

impl Node {
    fn open(network: &Network, dir: &std::path::Path, backup: bool) -> Self {
        let config = zs::Config {
            cache_dir: dir.to_owned(),
            ephemeral: false,
            should_backup_non_finalized_state: backup,
            ..Default::default()
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let (state, read) = runtime.block_on(async {
            let (state, read, _, _) = zs::init(
                config,
                network,
                Height(0),
                zebra_chain::parameters::ShieldedPoolFreezes::builtin(network),
                0,
            )
            .await;
            (tower::buffer::Buffer::new(state, 10), read)
        });

        Self {
            network: network.clone(),
            state,
            read,
            _runtime: runtime,
        }
    }

    async fn read(&self, request: zs::ReadRequest) -> zs::ReadResponse {
        self.read.clone().oneshot(request).await.unwrap()
    }

    /// Returns the block with `transactions` on top of the best chain.
    async fn block(&self, transactions: Vec<Arc<Transaction>>) -> Arc<Block> {
        let mut block = block_with(&self.network, transactions);
        let zs::ReadResponse::ChainInfo(info) = self.read(zs::ReadRequest::ChainInfo).await else {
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
        block
    }

    /// Returns a real semantic block verifier. It keeps the proposals that it validates.
    fn verifier(&self) -> impl FnMut(Request) -> BoxFuture<'static, Result<(), String>> {
        let transactions = BlockTxVerifier::new(&self.network, self.state.clone());
        let transactions = tower::buffer::Buffer::new(transactions, 1);
        let mut verifier =
            SemanticBlockVerifier::new(&self.network, self.state.clone(), transactions);

        move |request| {
            tower::Service::call(&mut verifier, request)
                .map(|result| match result {
                    Ok(_hash) => Ok(()),
                    Err(error) => Err(format!("{error:?}")),
                })
                .boxed()
        }
    }

    async fn mempool(&self, height: u32, transaction: &Arc<Transaction>) -> Result<(), String> {
        MempoolTxVerifier::new_for_tests(&self.network, self.state.clone())
            .oneshot(MempoolRequest {
                transaction: UnminedTx::from(transaction.clone()),
                height: Height(height),
            })
            .await
            .map(|_response| ())
            .map_err(|error| format!("{error:?}"))
    }

    /// Checks that the block and the proposal with `transactions` are rejected for `expected`.
    async fn rejects(&self, name: &str, transactions: Vec<Arc<Transaction>>, expected: &str) {
        let block = self.block(transactions).await;
        let mut verify = self.verifier();
        for request in [
            Request::CheckProposal(block.clone()),
            Request::Commit(block),
        ] {
            let error = verify(request).await.expect_err(name);
            assert!(error.contains(expected), "{name}: {error}");
        }
    }

    /// Checks the tip, the value pools and the balance of the miner's address.
    async fn check_balances(&self, height: u32, expected: Balances) {
        let zs::ReadResponse::TipPoolValues {
            tip_height,
            value_balance: pools,
            ..
        } = self.read(zs::ReadRequest::TipPoolValues).await
        else {
            panic!("expected the pool values")
        };
        let request = zs::ReadRequest::AddressBalance([miner_address()].into());
        let zs::ReadResponse::AddressBalance {
            balance, received, ..
        } = self.read(request).await
        else {
            panic!("expected the address balance")
        };
        let balances = Balances {
            transparent: pools.transparent_amount().zatoshis(),
            ironwood: pools.ironwood_amount().zatoshis(),
            deferred: pools.deferred_amount().zatoshis(),
            nsm: pools.nsm_amount().zatoshis(),
            address: balance.zatoshis(),
            received: received.try_into().unwrap(),
        };
        assert_eq!((tip_height, balances), (Height(height), expected));
    }

    /// Checks the height, the transaction ID and the output of the V7 coinbase of each block up
    /// to `tip`, as the state reads them.
    async fn check_coinbases(&self, blocks: &[Arc<Block>], outputs: &[i64], tip: u32) {
        for height in NU8..=tip {
            let expected = &blocks[height as usize];
            let coinbase = &expected.transactions[0];
            let hash = coinbase.hash();

            let request = zs::ReadRequest::Block(Height(height).into());
            let zs::ReadResponse::Block(Some(block)) = self.read(request).await else {
                panic!("the state has block {height}")
            };
            assert_eq!(&block, expected);
            assert_eq!(block.coinbase_height(), Some(Height(height)));

            let zs::ReadResponse::Transaction(Some(mined)) =
                self.read(zs::ReadRequest::Transaction(hash)).await
            else {
                panic!("the state has the coinbase of block {height}")
            };
            assert_eq!((&mined.tx, mined.height), (coinbase, Height(height)));
            assert_eq!(mined.confirmations, tip - height + 1);

            let outpoint = transparent::OutPoint { hash, index: 0 };
            let zs::ReadResponse::UnspentBestChainUtxo(utxo) = self
                .read(zs::ReadRequest::UnspentBestChainUtxo(outpoint))
                .await
            else {
                panic!("expected a UTXO response")
            };
            let spent = SPENDS
                .iter()
                .any(|&(spend, created, _)| created == height && spend <= tip);
            let expected = (!spent && !IRONWOOD_PAYOUTS.contains(&height)).then(|| {
                let value = outputs[height as usize].try_into().unwrap();
                let output = transparent::Output::new(value, miner_address().script());
                transparent::Utxo::new(output, Height(height), true)
            });
            assert_eq!(utxo, expected, "the output of block {height}");
        }
    }
}

/// The real verifiers and the real state accept a chain of blocks with V7 coinbase transactions,
/// before and after the NSM reissuance height, and keep the right heights, transaction IDs,
/// outputs, address balances and value pools for them: in memory, after blocks are invalidated
/// and reconsidered, in the database, after a restart with and without the backup of the blocks
/// that are not final, and when the same blocks are committed as checkpoint blocks.
///
/// They reject a coinbase that overpays, a second coinbase, a wrong height, and a transaction
/// that spends a V7 coinbase output too early or to a transparent output.
#[test]
fn nu8_state_keeps_a_chain_of_v7_coinbases() {
    let _init_guard = zebra_test::init();
    let network = Network::new_regtest(RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu7: Some(2),
            nu8: Some(NU8),
            canopy: Some(1),
            nu5: Some(1),
            nu6: Some(1),
            nu6_1: Some(1),
            nu6_2: Some(1),
            nu6_3: Some(1),
            ..Default::default()
        },
        funding_streams: Some(vec![ConfiguredFundingStreams {
            height_range: Some(Height(NU8)..Height(STREAMS_STOP)),
            recipients: Some(vec![ConfiguredFundingStreamRecipient {
                numerator: 12,
                ..ConfiguredFundingStreamRecipient::new_for(Deferred)
            }]),
        }]),
        should_allow_unshielded_coinbase_spends: Some(false),
        initial_nsm_value_balance: Some(amount(INITIAL_NSM as u64)),
        nsm_reissuance_height: Some(Height(REISSUANCE)),
        ..Default::default()
    });
    let dir = tempfile::tempdir().unwrap();

    // The blocks, the payouts of their coinbases, and the balances after them, by height.
    let mut blocks = vec![block::genesis::regtest_genesis_block()];
    let mut outputs = vec![0];
    let mut balances = vec![Balances::default()];

    let node = Node::open(&network, dir.path(), true);
    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        let genesis = blocks[0].clone();
        let request = zs::Request::CommitCheckpointVerifiedBlock(genesis.into());
        node.state.clone().oneshot(request).await.unwrap();

        for height in 1..=TIP {
            let ([subsidy, deposit, payout], after) =
                next(height, balances[height as usize - 1], &outputs);
            let spent = SPENDS.iter().find(|spend| spend.0 == height);
            let valid = Stated {
                height: Height(height),
                subsidy: subsidy as u64,
                deposits: Vec::from_iter((deposit > 0).then_some((0, deposit as u64))),
                fees: spent.map_or(0, |spend| spend.2) as u64,
            };
            let coinbase = if height < NU8 {
                v5_coinbase(&network, Height(height), payout as u64)
            } else if IRONWOOD_PAYOUTS.contains(&height) {
                valid.built_with_ironwood_payout(&network, [0; 32])
            } else {
                let mut coinbase = valid.coinbase();
                assert_eq!(coinbase.payout().unwrap().zatoshis(), payout);
                coinbase.transparent_outputs = vec![(miner_address(), amount(payout as u64))];
                Arc::new(Transaction::v7_coinbase(&network, &coinbase).unwrap())
            };
            let mut transactions = vec![coinbase.clone()];

            // The first V7 coinbase has 99 confirmations at this height.
            if height == NU8 + 99 {
                let created = &blocks[NU8 as usize].transactions[0];
                let early = spend(&network, height, created, SPENDS[0].2, true);
                let immature = "ImmatureTransparentCoinbaseSpend";
                let error = node.mempool(height, &early).await.unwrap_err();
                assert!(error.contains(immature), "{error}");
                let coinbase = Stated {
                    fees: SPENDS[0].2 as u64,
                    ..valid.clone()
                };
                let block = vec![coinbase.built(&network), early];
                node.rejects("an early spend", block, immature).await;
            }

            if let Some(&(_, created, fees)) = spent {
                let created = &blocks[created as usize].transactions[0];

                let unshielded = spend(&network, height, created, fees, false);
                let error = node.mempool(height, &unshielded).await.unwrap_err();
                let not_shielded = "UnshieldedTransparentCoinbaseSpend";
                assert!(error.contains(not_shielded), "{error}");
                let block = vec![coinbase.clone(), unshielded];
                node.rejects("a transparent spend", block, not_shielded)
                    .await;

                let shielding = spend(&network, height, created, fees, true);
                node.mempool(height, &shielding).await.unwrap();
                transactions.push(shielding.clone());

                for (name, coinbase, error) in overpaying(&network, &valid, true) {
                    let name = format!("{name} at {height}");
                    node.rejects(&name, vec![coinbase, shielding.clone()], error)
                        .await;
                }
                let second = vec![coinbase.clone(), shielding.clone(), valid.built(&network)];
                node.rejects("a second coinbase", second, "CoinbaseAfterFirst")
                    .await;
                for wrong_height in [height - 1, height + 1] {
                    // Below the reissuance height, the stated values are checked first.
                    if (wrong_height < REISSUANCE) != (height < REISSUANCE) {
                        continue;
                    }
                    let coinbase = Stated {
                        height: Height(wrong_height),
                        ..valid.clone()
                    };
                    let block = vec![coinbase.built(&network), shielding.clone()];
                    node.rejects("a wrong height", block, "NonSequentialBlock")
                        .await;
                }
            }

            let block = node.block(transactions).await;
            let mut verify = node.verifier();
            // Every second block is a proposal first, which the same verifier then commits.
            if height % 2 == 0 {
                let request = Request::CheckProposal(block.clone());
                verify(request).await.unwrap();

                // Another body with the same header and transaction IDs doesn't get the
                // proposal's result.
                if IRONWOOD_PAYOUTS.contains(&height) {
                    let error = verify(Request::Commit(broken_signature(&block)))
                        .await
                        .unwrap_err();
                    assert!(error.contains("Halo2VerificationFailed"), "{error}");
                }
            }
            verify(Request::Commit(block.clone()))
                .await
                .unwrap_or_else(|error| panic!("block {height} is valid: {error}"));
            blocks.push(block);
            outputs.push(payout);
            balances.push(after);
            node.check_balances(height, after).await;

            // Remove and restore blocks on both sides of the reissuance height, and the spends.
            if [REISSUANCE + 5, TIP].contains(&height) {
                let first = if height == TIP { 850 } else { SPENDS[0].0 };
                let hash = blocks[first as usize].hash();
                let request = zs::Request::InvalidateBlock(hash);
                node.state.clone().oneshot(request).await.unwrap();
                node.check_balances(first - 1, balances[first as usize - 1])
                    .await;
                node.check_coinbases(&blocks, &outputs, first - 1).await;

                let request = zs::Request::ReconsiderBlock(hash);
                node.state.clone().oneshot(request).await.unwrap();
                node.check_balances(height, after).await;
                node.check_coinbases(&blocks, &outputs, height).await;
            }
        }

        // The backup of the blocks that are not final is written every 5 seconds.
        tokio::time::sleep(Duration::from_secs(12)).await;
    });
    drop(node);

    // Without the backup, the state only has its database. It accepts the next blocks again.
    let node = Node::open(&network, dir.path(), false);
    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        node.check_balances(FINALIZED_TIP, balances[FINALIZED_TIP as usize])
            .await;
        node.check_coinbases(&blocks, &outputs, FINALIZED_TIP).await;
        for height in FINALIZED_TIP + 1..=FINALIZED_TIP + 20 {
            let request = Request::Commit(blocks[height as usize].clone());
            node.verifier()(request).await.unwrap();
            node.check_balances(height, balances[height as usize]).await;
        }
    });
    drop(node);

    let node = Node::open(&network, dir.path(), true);
    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        node.check_balances(TIP, balances[TIP as usize]).await;
        node.check_coinbases(&blocks, &outputs, TIP).await;
    });
    drop(node);

    // A state that gets the same blocks as checkpoint blocks, which are final at once, has the
    // same balances after each of them.
    let dir = tempfile::tempdir().unwrap();
    let node = Node::open(&network, dir.path(), false);
    zebra_test::MULTI_THREADED_RUNTIME.block_on(async {
        for (height, block) in (0..).zip(&blocks) {
            let request = zs::Request::CommitCheckpointVerifiedBlock(block.clone().into());
            node.state.clone().oneshot(request).await.unwrap();
            node.check_balances(height, balances[height as usize]).await;
        }
        node.check_coinbases(&blocks, &outputs, TIP).await;
    });
}
