//! Benchmarks for NU8 V7 transaction and block verification ([ZIP 248], [ZIP 273]).
//!
//! Measures end-to-end verification latency through:
//! - [`MempoolTxVerifier`]: comparing V5, V6, V7 legacy transparent (P2PKH), V7 single-input
//!   post-quantum (Bonsai) transparent, and V7 multi-input ~312 KB post-quantum transparent
//!   transactions just under the 320,000-byte standard relay limit.
//! - Semantic block verification (`router::init` -> `SemanticBlockVerifier` + `BlockTxVerifier`):
//!   verifying NU8 Regtest blocks with a V7 coinbase transaction plus V7 legacy or V7 post-quantum
//!   transactions, both cold (uncached script verification) and warm (scripts cached from prior
//!   mempool verification).
//!
//! `zebra-consensus` caches successful transparent script verifications in a process-wide bounded
//! cache keyed on `UnminedTxId` and spent-output context. Cold benchmarks therefore assign each
//! untimed `iter_batched` setup a unique `expiry_height` so every timed iteration executes real
//! secp256k1 or Bonsai signature verification instead of hitting the cache.
//!
//! [ZIP 248]: https://zips.z.cash/zip-0248
//! [ZIP 273]: https://zips.z.cash/zip-0273

// Disabled due to warnings in criterion macros
#![allow(missing_docs)]

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, LazyLock,
    },
    time::Duration,
};

use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput};
use rayon::prelude::*;
use tokio::sync::oneshot;
use tower::{
    buffer::Buffer,
    service_fn,
    util::{BoxCloneService, BoxService},
    ServiceExt,
};
use zcash_primitives::transaction::{
    zip248::{BundleId, BundleType, BundleVariant, ValuePoolDeltas},
    Authorized, TransactionData, TxVersion,
};
use zcash_protocol::value::ZatBalance;

use zebra_chain::{
    amount::{Amount, NonNegative},
    block::{self, Block, Height},
    parameters::{
        subsidy::block_subsidy,
        testnet::{ConfiguredActivationHeights, RegtestParameters},
        Network, NetworkUpgrade,
    },
    serialization::{DateTime32, ZcashDeserializeInto, ZcashSerialize},
    transaction::{
        self, test_signing_pq::pq_unlock_script, zip317, LockTime, PqSigningKey, Transaction,
        TransparentSigningKey, UnminedTx, V7Coinbase,
    },
    transparent::{self, OutPoint, Utxo},
};
use zebra_consensus::{
    router,
    transaction::{MempoolRequest, MempoolTxVerifier},
    BoxError, Config, Request,
};
use zebra_node_services::mempool;
use zebra_state as zs;

/// Height at which NU8 is active on [`nu8_regtest_network`].
const NU8_HEIGHT: Height = Height(10);

/// Number of Bonsai PQ inputs in the multi-input standard-cap V7 PQ transaction (~312 KB,
/// under the 320,000-byte standard transaction size limit).
const MULTI_PQ_INPUT_COUNT: usize = 38;

/// Number of transactions in multi-transaction block verification benchmarks.
const BLOCK_TX_COUNT: usize = 8;

/// Value of each pre-populated spent coin in zatoshis.
const INPUT_COIN_VALUE: u64 = 1_000_000;

/// Fee paid by single-input benchmark transactions (well above ZIP 317 conventional fee).
const SINGLE_INPUT_FEE: u64 = 20_000;

/// Fee paid by the 38-input PQ transaction (covers 38 logical actions under ZIP 317 Revision 3).
const MULTI_PQ_FEE: u64 = 2_500_000;

/// Monotonic counter used to give every cold-benchmark transaction a distinct `expiry_height`
/// (and therefore a distinct `UnminedTxId`), preventing cross-iteration script cache hits.
static NONCE: AtomicU32 = AtomicU32::new(1_000);

/// Shared secp256k1 signing key for legacy P2PKH benchmark inputs.
static LEGACY_KEY: LazyLock<TransparentSigningKey> = LazyLock::new(TransparentSigningKey::random);

/// Shared Bonsai post-quantum signing key for V7 PQ benchmark inputs.
static PQ_KEY: LazyLock<PqSigningKey> =
    LazyLock::new(|| PqSigningKey::from_seed(&[0x42; PqSigningKey::SEED_BYTES]));

type StateService = BoxCloneService<zs::Request, zs::Response, BoxError>;
type UnusedMempoolService =
    Buffer<BoxService<mempool::Request, mempool::Response, BoxError>, mempool::Request>;

fn next_expiry_height() -> Height {
    Height(NONCE.fetch_add(1, Ordering::Relaxed))
}

fn amount(zatoshis: u64) -> Amount<NonNegative> {
    Amount::try_from(zatoshis).expect("benchmark amount is within valid range")
}

/// Regtest network with NU7 active at height 5 and NU8 active at [`NU8_HEIGHT`], without
/// funding streams or proof-of-work checks, so `SemanticBlockVerifier` runs full V7 coinbase
/// subsidy and fee checks.
fn nu8_regtest_network() -> Network {
    Network::new_regtest(RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu7: Some(5),
            nu8: Some(NU8_HEIGHT.0),
            ..Default::default()
        },
        ..Default::default()
    })
}

fn legacy_outpoint(index: u32) -> OutPoint {
    OutPoint {
        hash: transaction::Hash([0x11; 32]),
        index,
    }
}

fn pq_outpoint(index: u32) -> OutPoint {
    OutPoint {
        hash: transaction::Hash([0x22; 32]),
        index,
    }
}

fn legacy_coin(network: &Network) -> transparent::Output {
    transparent::Output::new(
        amount(INPUT_COIN_VALUE),
        LEGACY_KEY.address(network.kind()).script(),
    )
}

fn pq_coin() -> transparent::PqOutput {
    transparent::PqOutput::new(amount(INPUT_COIN_VALUE), PQ_KEY.lock())
}

/// Pre-populates an in-memory UTXO map covering all legacy and post-quantum inputs used by the
/// mempool and block verification benchmarks.
fn benchmark_coins(network: &Network) -> Arc<HashMap<OutPoint, Utxo>> {
    let mut coins = HashMap::new();
    let legacy = legacy_coin(network);
    let pq = pq_coin();

    for index in 0..64_u32 {
        coins.insert(
            legacy_outpoint(index),
            Utxo::new(legacy.clone(), Height(1), false),
        );
        coins.insert(pq_outpoint(index), Utxo::new_pq(pq, Height(1), false));
    }

    Arc::new(coins)
}

/// Mock state service answering [`MempoolTxVerifier`] and `SemanticBlockVerifier` lookups from
/// memory so benchmark timings measure pure consensus verification without disk I/O jitter.
fn mock_state(coins: Arc<HashMap<OutPoint, Utxo>>) -> StateService {
    BoxCloneService::new(service_fn(move |request: zs::Request| {
        let coins = coins.clone();
        async move {
            match request {
                zs::Request::Tip => Ok(zs::Response::Tip(Some((
                    Height(NU8_HEIGHT.0 - 1),
                    block::Hash([0; 32]),
                )))),
                zs::Request::BestChainBlockHash(_) => Ok(zs::Response::BlockHash(None)),
                zs::Request::KnownBlock(_) => Ok(zs::Response::KnownBlock(None)),
                zs::Request::MiningCandidate(_) => Ok(zs::Response::MiningCandidate(None)),
                zs::Request::CommitSemanticallyVerifiedBlock(prepared) => {
                    Ok(zs::Response::Committed(prepared.hash))
                }
                zs::Request::AwaitUtxo(outpoint) => coins
                    .get(&outpoint)
                    .cloned()
                    .map(zs::Response::Utxo)
                    .ok_or_else(|| format!("missing benchmark UTXO: {outpoint:?}").into()),
                zs::Request::UnspentBestChainUtxo(outpoint) => Ok(
                    zs::Response::UnspentBestChainUtxo(coins.get(&outpoint).cloned()),
                ),
                zs::Request::CheckBestChainTipNullifiersAndAnchors(_) => {
                    Ok(zs::Response::ValidBestChainTipNullifiersAndAnchors)
                }
                zs::Request::BestChainNextMedianTimePast => Ok(
                    zs::Response::BestChainNextMedianTimePast(DateTime32::from(1_700_000_000)),
                ),
                other => Err(format!("unexpected state request in benchmark: {other:?}").into()),
            }
        }
    }))
}

fn two_legacy_outputs(network: &Network, total_input: u64, fee: u64) -> Vec<transparent::Output> {
    let remaining = total_input - fee;
    let first = remaining / 2;
    let second = remaining - first;
    let script = LEGACY_KEY.address(network.kind()).script();
    vec![
        transparent::Output::new(amount(first), script.clone()),
        transparent::Output::new(amount(second), script),
    ]
}

/// Builds and signs a 1-input, 2-output V5 or V6 P2PKH transaction for [`NU8_HEIGHT`].
fn signed_pre_v7_legacy_tx(
    network: &Network,
    version: u8,
    input_index: u32,
    expiry: Height,
) -> Transaction {
    let outpoint = legacy_outpoint(input_index);
    let spent = legacy_coin(network);
    let outputs = two_legacy_outputs(network, INPUT_COIN_VALUE, SINGLE_INPUT_FEE);
    let placeholder_inputs = vec![transparent::Input::PrevOut {
        outpoint,
        unlock_script: transparent::Script::new(&[]),
        sequence: u32::MAX,
    }];

    let unsigned = match version {
        5 => Transaction::test_v5(
            NetworkUpgrade::Nu8,
            placeholder_inputs,
            outputs.clone(),
            LockTime::unlocked(),
            expiry,
        ),
        6 => Transaction::test_v6(
            NetworkUpgrade::Nu8,
            placeholder_inputs,
            outputs.clone(),
            LockTime::unlocked(),
            expiry,
        ),
        _ => unreachable!("only V5 and V6 pre-V7 transactions are valid at NU8"),
    };

    let sighasher = unsigned
        .sighasher(
            NetworkUpgrade::Nu8,
            Arc::new(vec![spent.clone()]),
            Arc::new(Vec::new()),
        )
        .expect("valid pre-V7 sighasher");
    let unlock_script = LEGACY_KEY.p2pkh_unlock_script(&sighasher, 0, &spent);
    let signed_inputs = vec![transparent::Input::PrevOut {
        outpoint,
        unlock_script,
        sequence: u32::MAX,
    }];

    match version {
        5 => Transaction::test_v5(
            NetworkUpgrade::Nu8,
            signed_inputs,
            outputs,
            LockTime::unlocked(),
            expiry,
        ),
        6 => Transaction::test_v6(
            NetworkUpgrade::Nu8,
            signed_inputs,
            outputs,
            LockTime::unlocked(),
            expiry,
        ),
        _ => unreachable!(),
    }
}

/// Builds a balanced V7 transaction through full wire serialization + deserialization so it
/// matches the exact representation produced off the network.
fn build_v7_tx(
    inputs: &[transparent::Input],
    outputs: &[transparent::Output],
    pq_inputs: &[transparent::PqInput],
    pq_outputs: &[transparent::PqOutput],
    fee: u64,
    expiry: Height,
) -> Transaction {
    let unbalanced = Transaction::test_v7(
        inputs.to_vec(),
        outputs.to_vec(),
        pq_inputs.to_vec(),
        pq_outputs.to_vec(),
        LockTime::unlocked(),
        expiry,
    );
    let unbalanced: &TransactionData<Authorized> = &unbalanced;
    let fee_balance = ZatBalance::from_u64(fee).expect("valid fee delta");
    let deltas = ValuePoolDeltas::from_entries([
        (
            BundleId::new(BundleType::TRANSPARENT, BundleVariant::DEFAULT),
            fee_balance,
        ),
        (
            BundleId::new(BundleType::FEE, BundleVariant::DEFAULT),
            -fee_balance,
        ),
    ])
    .expect("distinct bundle types");

    let data = TransactionData::<Authorized>::from_parts_with_value_pool_deltas(
        TxVersion::V7,
        unbalanced.consensus_branch_id(),
        unbalanced.lock_time(),
        unbalanced.expiry_height(),
        deltas,
        unbalanced.transparent_bundle().cloned(),
        None,
        None,
        None,
        None,
        None,
        BTreeMap::new(),
    )
    .expect("valid V7 transaction data");

    let mut bytes = Vec::new();
    data.freeze()
        .expect("balanced V7 deltas")
        .write(&mut bytes)
        .expect("V7 transaction serializes");
    bytes
        .zcash_deserialize_into()
        .expect("V7 transaction deserializes")
}

/// Builds and signs a 1-input, 2-output V7 legacy P2PKH transaction.
fn signed_v7_legacy_tx(network: &Network, input_index: u32, expiry: Height) -> Transaction {
    let outpoint = legacy_outpoint(input_index);
    let spent = legacy_coin(network);
    let outputs = two_legacy_outputs(network, INPUT_COIN_VALUE, SINGLE_INPUT_FEE);
    let unsigned_inputs = vec![transparent::Input::PrevOut {
        outpoint,
        unlock_script: transparent::Script::new(&[]),
        sequence: u32::MAX,
    }];
    let unsigned = build_v7_tx(
        &unsigned_inputs,
        &outputs,
        &[],
        &[],
        SINGLE_INPUT_FEE,
        expiry,
    );

    let sighasher = unsigned
        .sighasher(
            NetworkUpgrade::Nu8,
            Arc::new(vec![spent.clone()]),
            Arc::new(Vec::new()),
        )
        .expect("valid V7 legacy sighasher");
    let unlock_script = LEGACY_KEY.p2pkh_unlock_script(&sighasher, 0, &spent);
    let signed_inputs = vec![transparent::Input::PrevOut {
        outpoint,
        unlock_script,
        sequence: u32::MAX,
    }];

    build_v7_tx(&signed_inputs, &outputs, &[], &[], SINGLE_INPUT_FEE, expiry)
}

/// Builds and signs a V7 post-quantum Bonsai transaction with `pq_input_count` PQ inputs
/// starting at `first_input_index`, signing inputs in parallel on Rayon so untimed benchmark
/// setup stays fast even for 38-input ~312 KB transactions.
fn signed_v7_pq_tx(
    network: &Network,
    first_input_index: u32,
    pq_input_count: usize,
    fee: u64,
    expiry: Height,
) -> Transaction {
    let body = PQ_KEY.body();
    let coin = pq_coin();
    let total_input = INPUT_COIN_VALUE * u64::try_from(pq_input_count).expect("small input count");
    let remaining = total_input - fee;
    let pq_out_val = remaining / 2;
    let legacy_out_val = remaining - pq_out_val;

    let outputs = vec![transparent::Output::new(
        amount(legacy_out_val),
        LEGACY_KEY.address(network.kind()).script(),
    )];
    let pq_outputs = vec![transparent::PqOutput::new(
        amount(pq_out_val),
        PQ_KEY.lock(),
    )];

    let outpoints: Vec<OutPoint> = (0..pq_input_count)
        .map(|offset| pq_outpoint(first_input_index + u32::try_from(offset).expect("small offset")))
        .collect();
    let unsigned_pq_inputs: Vec<transparent::PqInput> = outpoints
        .iter()
        .map(|&outpoint| transparent::PqInput {
            outpoint,
            sequence: u32::MAX,
            unlock_script: transparent::Script::new(&[]),
        })
        .collect();

    let unsigned = build_v7_tx(&[], &outputs, &unsigned_pq_inputs, &pq_outputs, fee, expiry);
    let pq_context: Vec<(OutPoint, transparent::PqOutput)> =
        outpoints.iter().map(|&op| (op, coin)).collect();
    let sighasher = unsigned
        .sighasher(
            NetworkUpgrade::Nu8,
            Arc::new(Vec::new()),
            Arc::new(pq_context),
        )
        .expect("valid V7 PQ sighasher");

    let signed_pq_inputs: Vec<transparent::PqInput> = (0..pq_input_count)
        .into_par_iter()
        .map(|idx| {
            let sig = PQ_KEY.sign_pq_input(&sighasher, idx);
            transparent::PqInput {
                outpoint: outpoints[idx],
                sequence: u32::MAX,
                unlock_script: pq_unlock_script(&[sig.as_slice()], &body),
            }
        })
        .collect();

    build_v7_tx(&[], &outputs, &signed_pq_inputs, &pq_outputs, fee, expiry)
}

/// Builds an NU8 Regtest block at [`NU8_HEIGHT`] with a valid V7 coinbase transaction claiming
/// the block subsidy and `total_fees`, followed by `transactions`.
fn build_nu8_v7_block(
    network: &Network,
    transactions: Vec<Arc<Transaction>>,
    total_fees: u64,
    coinbase_nonce: u32,
) -> Arc<Block> {
    let subsidy = block_subsidy(NU8_HEIGHT, network).expect("subsidy defined at NU8 height");
    let address = LEGACY_KEY.address(network.kind());
    let spec = V7Coinbase {
        height: NU8_HEIGHT,
        block_subsidy: subsidy,
        transaction_fees: amount(total_fees),
        miner_data: coinbase_nonce.to_le_bytes().to_vec(),
        ..Default::default()
    };
    let payout = spec.payout().expect("valid V7 coinbase payout");
    let coinbase = Transaction::v7_coinbase(
        network,
        &V7Coinbase {
            transparent_outputs: vec![(address, payout)],
            ..spec
        },
    )
    .expect("V7 coinbase builds");

    let mut all_txs = Vec::with_capacity(1 + transactions.len());
    all_txs.push(Arc::new(coinbase));
    all_txs.extend(transactions);

    let genesis = block::genesis::regtest_genesis_block();
    let mut header = *genesis.header;
    header.previous_block_hash = genesis.hash();
    header.merkle_root = all_txs.iter().map(|tx| tx.hash()).collect();

    Arc::new(Block {
        header: Arc::new(header),
        transactions: all_txs,
    })
}

fn bench_mempool_tx_verification(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("benchmark Tokio runtime builds");

    let network = nu8_regtest_network();
    let coins = benchmark_coins(&network);
    let state = mock_state(coins);

    // Sanity-check the 38-input V7 PQ transaction size and ZIP 317 fee compliance up front.
    let sample_multi_pq = signed_v7_pq_tx(
        &network,
        0,
        MULTI_PQ_INPUT_COUNT,
        MULTI_PQ_FEE,
        next_expiry_height(),
    );
    let multi_pq_size = sample_multi_pq
        .zcash_serialize_to_vec()
        .expect("serializes")
        .len();
    assert!(
        (300_000..=320_000).contains(&multi_pq_size),
        "38-input V7 PQ transaction should sit right below the 320,000-byte standard cap, got {multi_pq_size}"
    );
    assert!(
        amount(MULTI_PQ_FEE) >= zip317::conventional_fee(&sample_multi_pq),
        "38-input V7 PQ fee must cover ZIP 317 conventional fee"
    );

    let (_tx, rx) = oneshot::channel::<UnusedMempoolService>();
    let verifier = MempoolTxVerifier::new(&network, state, rx);
    // Wrap in a Tower buffer inside the runtime so each iteration can clone the handle cheaply.
    let verifier = {
        let _guard = rt.enter();
        Buffer::new(BoxService::new(verifier), 16)
    };

    let mut group = c.benchmark_group("mempool_tx_verify");

    type TxBuilder = Box<dyn Fn(&Network, Height) -> Transaction>;
    let cases: Vec<(&str, u64, TxBuilder)> = vec![
        (
            "v5_legacy_p2pkh_1in_2out",
            1,
            Box::new(|net, exp| signed_pre_v7_legacy_tx(net, 5, 0, exp)),
        ),
        (
            "v6_legacy_p2pkh_1in_2out",
            1,
            Box::new(|net, exp| signed_pre_v7_legacy_tx(net, 6, 0, exp)),
        ),
        (
            "v7_legacy_p2pkh_1in_2out",
            1,
            Box::new(|net, exp| signed_v7_legacy_tx(net, 0, exp)),
        ),
        (
            "v7_pq_bonsai_1in_2out",
            1,
            Box::new(|net, exp| signed_v7_pq_tx(net, 0, 1, SINGLE_INPUT_FEE, exp)),
        ),
        (
            "v7_pq_bonsai_38in_320kb",
            u64::try_from(MULTI_PQ_INPUT_COUNT).expect("constant fits in u64"),
            Box::new(|net, exp| signed_v7_pq_tx(net, 0, MULTI_PQ_INPUT_COUNT, MULTI_PQ_FEE, exp)),
        ),
    ];

    for (name, input_elements, build_tx) in cases {
        group.throughput(Throughput::Elements(input_elements));
        group.bench_function(BenchmarkId::from_parameter(name), |b| {
            b.iter_batched(
                || {
                    let tx = build_tx(&network, next_expiry_height());
                    MempoolRequest {
                        transaction: UnminedTx::from(Arc::new(tx)),
                        height: NU8_HEIGHT,
                    }
                },
                |req| {
                    let verifier = verifier.clone();
                    rt.block_on(async move {
                        verifier
                            .oneshot(req)
                            .await
                            .expect("mempool transaction verification succeeds")
                    })
                },
                BatchSize::PerIteration,
            );
        });
    }

    group.finish();
}

fn bench_semantic_block_verification(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("benchmark Tokio runtime builds");

    let network = nu8_regtest_network();
    let coins = benchmark_coins(&network);
    let state = mock_state(coins);

    let (block_verifier, mempool_verifier) = rt.block_on(async {
        let (_mempool_tx, mempool_rx) = oneshot::channel::<UnusedMempoolService>();
        let (block_verifier, mempool_verifier, handles, max_checkpoint) =
            router::init(Config::default(), &network, state, mempool_rx).await;
        assert_eq!(max_checkpoint, Height(0));
        handles
            .state_checkpoint_verify_handle
            .await
            .expect("checkpoint verify task completes cleanly");
        (block_verifier, mempool_verifier)
    });

    let mut group = c.benchmark_group("semantic_block_verify");

    let block_tx_elements = u64::try_from(BLOCK_TX_COUNT).expect("constant fits in u64");
    let multi_pq_elements = u64::try_from(MULTI_PQ_INPUT_COUNT).expect("constant fits in u64");

    // 1. Cold V7 block: V7 coinbase + 8 signed V7 legacy P2PKH transactions.
    group.throughput(Throughput::Elements(block_tx_elements));
    group.bench_function("v7_coinbase_plus_8_legacy_txs_cold", |b| {
        b.iter_batched(
            || {
                let expiry = next_expiry_height();
                let txs: Vec<Arc<Transaction>> = (0..BLOCK_TX_COUNT)
                    .map(|i| {
                        Arc::new(signed_v7_legacy_tx(
                            &network,
                            u32::try_from(i).expect("small index"),
                            expiry,
                        ))
                    })
                    .collect();
                let total_fees = SINGLE_INPUT_FEE * block_tx_elements;
                Request::Commit(build_nu8_v7_block(&network, txs, total_fees, expiry.0))
            },
            |req| {
                let verifier = block_verifier.clone();
                rt.block_on(async move {
                    verifier
                        .oneshot(req)
                        .await
                        .expect("V7 legacy block verification succeeds")
                })
            },
            BatchSize::PerIteration,
        );
    });

    // 2. Cold V7 block: V7 coinbase + 1 signed V7 Bonsai PQ transaction.
    group.throughput(Throughput::Elements(1));
    group.bench_function("v7_coinbase_plus_1_pq_tx_cold", |b| {
        b.iter_batched(
            || {
                let expiry = next_expiry_height();
                let tx = Arc::new(signed_v7_pq_tx(&network, 0, 1, SINGLE_INPUT_FEE, expiry));
                Request::Commit(build_nu8_v7_block(
                    &network,
                    vec![tx],
                    SINGLE_INPUT_FEE,
                    expiry.0,
                ))
            },
            |req| {
                let verifier = block_verifier.clone();
                rt.block_on(async move {
                    verifier
                        .oneshot(req)
                        .await
                        .expect("single-PQ V7 block verification succeeds")
                })
            },
            BatchSize::PerIteration,
        );
    });

    // 3. Cold V7 block: V7 coinbase + 8 signed V7 Bonsai PQ transactions.
    group.throughput(Throughput::Elements(block_tx_elements));
    group.bench_function("v7_coinbase_plus_8_pq_txs_cold", |b| {
        b.iter_batched(
            || {
                let expiry = next_expiry_height();
                let txs: Vec<Arc<Transaction>> = (0..BLOCK_TX_COUNT)
                    .map(|i| {
                        Arc::new(signed_v7_pq_tx(
                            &network,
                            u32::try_from(i).expect("small index"),
                            1,
                            SINGLE_INPUT_FEE,
                            expiry,
                        ))
                    })
                    .collect();
                let total_fees = SINGLE_INPUT_FEE * block_tx_elements;
                Request::Commit(build_nu8_v7_block(&network, txs, total_fees, expiry.0))
            },
            |req| {
                let verifier = block_verifier.clone();
                rt.block_on(async move {
                    verifier
                        .oneshot(req)
                        .await
                        .expect("8-PQ V7 block verification succeeds")
                })
            },
            BatchSize::PerIteration,
        );
    });

    // 4. Cold V7 block: V7 coinbase + 1 multi-input ~312 KB V7 Bonsai PQ transaction (38 PQ inputs).
    group.throughput(Throughput::Elements(multi_pq_elements));
    group.bench_function("v7_coinbase_plus_38in_320kb_pq_tx_cold", |b| {
        b.iter_batched(
            || {
                let expiry = next_expiry_height();
                let tx = Arc::new(signed_v7_pq_tx(
                    &network,
                    0,
                    MULTI_PQ_INPUT_COUNT,
                    MULTI_PQ_FEE,
                    expiry,
                ));
                Request::Commit(build_nu8_v7_block(
                    &network,
                    vec![tx],
                    MULTI_PQ_FEE,
                    expiry.0,
                ))
            },
            |req| {
                let verifier = block_verifier.clone();
                rt.block_on(async move {
                    verifier
                        .oneshot(req)
                        .await
                        .expect("38-input V7 PQ block verification succeeds")
                })
            },
            BatchSize::PerIteration,
        );
    });

    // 5. Warm V7 block (scripts already cached by prior mempool verification): V7 coinbase + 8 V7 PQ txs.
    let warm_expiry = next_expiry_height();
    let warm_pq_txs: Vec<Arc<Transaction>> = (0..BLOCK_TX_COUNT)
        .map(|i| {
            Arc::new(signed_v7_pq_tx(
                &network,
                u32::try_from(i).expect("small index"),
                1,
                SINGLE_INPUT_FEE,
                warm_expiry,
            ))
        })
        .collect();
    rt.block_on(async {
        for tx in &warm_pq_txs {
            mempool_verifier
                .clone()
                .oneshot(MempoolRequest {
                    transaction: UnminedTx::from(tx.clone()),
                    height: NU8_HEIGHT,
                })
                .await
                .expect("warming script cache via MempoolTxVerifier succeeds");
        }
    });
    let warm_total_fees = SINGLE_INPUT_FEE * block_tx_elements;

    group.throughput(Throughput::Elements(block_tx_elements));
    group.bench_function("v7_coinbase_plus_8_pq_txs_script_cached", |b| {
        b.iter_batched(
            || {
                let nonce = next_expiry_height().0;
                Request::Commit(build_nu8_v7_block(
                    &network,
                    warm_pq_txs.clone(),
                    warm_total_fees,
                    nonce,
                ))
            },
            |req| {
                let verifier = block_verifier.clone();
                rt.block_on(async move {
                    verifier
                        .oneshot(req)
                        .await
                        .expect("warm script-cached V7 PQ block verification succeeds")
                })
            },
            BatchSize::PerIteration,
        );
    });

    group.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default()
        .noise_threshold(0.1)
        .sample_size(20)
        .warm_up_time(Duration::from_millis(500))
        .measurement_time(Duration::from_secs(2));
    targets = bench_mempool_tx_verification, bench_semantic_block_verification
}
criterion_main!(benches);
