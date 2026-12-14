//! Tests for chain verification

#![allow(clippy::unwrap_in_result)]

use std::{sync::Arc, time::Duration};

use color_eyre::eyre::Report;
use once_cell::sync::Lazy;
use tower::{layer::Layer, timeout::TimeoutLayer};

use zebra_chain::{
    block::Block,
    serialization::{ZcashDeserialize, ZcashDeserializeInto},
};
use zebra_state as zs;
use zebra_test::transcript::{ExpectedTranscriptError, Transcript};

use super::*;

/// The timeout we apply to each verify future during testing.
///
/// The checkpoint verifier uses `tokio::sync::oneshot` channels as futures.
/// If the verifier doesn't send a message on the channel, any tests that
/// await the channel future will hang.
///
/// The block verifier waits for the previous block to reach the state service.
/// If that never happens, the test can hang.
///
/// This value is set to a large value, to avoid spurious failures due to
/// high system load.
const VERIFY_TIMEOUT_SECONDS: u64 = 10;

/// Startup stays responsive while its completion handle covers the actual table initializer.
#[test]
fn startup_preload_initializes_orchard_tree_tables_without_waiting() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let result = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(120), async {
            let (release, blocked) = std::sync::mpsc::channel();
            let (started, ready) = oneshot::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                started.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(120)).unwrap();
            });
            ready.await.unwrap();

            let state = tower::service_fn(|request| async move {
                Ok::<_, BoxError>(match request {
                    zs::Request::Tip => zs::Response::Tip(None),
                    zs::Request::BestChainBlockHash(_) => zs::Response::BlockHash(None),
                    _ => panic!("unexpected state request during initialization"),
                })
            });
            let (_router, _transaction, handles, _) = tokio::time::timeout(
                Duration::from_secs(VERIFY_TIMEOUT_SECONDS),
                init(
                    Config::default(),
                    &Network::Mainnet,
                    state,
                    oneshot::channel::<
                        Buffer<
                            BoxService<mempool::Request, mempool::Response, BoxError>,
                            mempool::Request,
                        >,
                    >()
                    .1,
                ),
            )
            .await
            .expect("router initialization must not await queued table construction");
            tokio::task::yield_now().await;
            assert!(
                !handles.state_checkpoint_verify_handle.is_finished(),
                "the startup handle must cover queued table construction"
            );

            release.send(()).unwrap();
            blocker.await.unwrap();
            handles.state_checkpoint_verify_handle.await.unwrap();
            let orchard_merkle = sinsemilla::HashDomain::new("z.cash:Orchard-MerkleCRH");
            assert!(orchard_merkle.precomputed_message_words() >= 52);
        })
        .await
    });
    runtime.shutdown_timeout(Duration::from_secs(5));
    result.expect("startup table preload must finish without delaying initialization");
}

/// Generate a block with no transactions (not even a coinbase transaction).
///
/// The generated block should fail validation.
pub fn block_no_transactions() -> Block {
    Block {
        header: zebra_test::vectors::DUMMY_HEADER[..]
            .zcash_deserialize_into()
            .unwrap(),
        transactions: Vec::new(),
    }
}

/// Return a new chain verifier and state service,
/// using the hard-coded checkpoint list for `network`.
async fn verifiers_from_network(
    network: Network,
) -> (
    Buffer<BoxService<Request, block::Hash, RouterError>, Request>,
    Buffer<BoxService<zs::Request, zs::Response, BoxError>, zs::Request>,
) {
    let state_service = zs::init_test(&network).await;
    let (
        block_verifier_router,
        _transaction_verifier,
        _groth16_download_handle,
        _max_checkpoint_height,
    ) = crate::router::init_test(Config::default(), &network, state_service.clone()).await;

    // We can drop the download task handle here, because:
    // - if the download task fails, the tests will panic, and
    // - if the download task hangs, the tests will hang.

    (block_verifier_router, state_service)
}

static BLOCK_VERIFY_TRANSCRIPT_GENESIS: Lazy<
    Vec<(Request, Result<block::Hash, ExpectedTranscriptError>)>,
> = Lazy::new(|| {
    let block: Arc<_> =
        Block::zcash_deserialize(&zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES[..])
            .unwrap()
            .into();
    let hash = Ok(block.hash());

    vec![(Request::Commit(block), hash)]
});

static BLOCK_VERIFY_TRANSCRIPT_GENESIS_FAIL: Lazy<
    Vec<(Request, Result<block::Hash, ExpectedTranscriptError>)>,
> = Lazy::new(|| {
    let block: Arc<_> =
        Block::zcash_deserialize(&zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES[..])
            .unwrap()
            .into();

    vec![(Request::Commit(block), Err(ExpectedTranscriptError::Any))]
});

static NO_COINBASE_TRANSCRIPT: Lazy<Vec<(Request, Result<block::Hash, ExpectedTranscriptError>)>> =
    Lazy::new(|| {
        let block = block_no_transactions();

        vec![(
            Request::Commit(Arc::new(block)),
            Err(ExpectedTranscriptError::Any),
        )]
    });

static NO_COINBASE_STATE_TRANSCRIPT: Lazy<
    Vec<(zs::Request, Result<zs::Response, ExpectedTranscriptError>)>,
> = Lazy::new(|| {
    let block = block_no_transactions();
    let hash = block.hash();

    vec![(
        zs::Request::Block(hash.into()),
        Ok(zs::Response::Block(None)),
    )]
});

static STATE_VERIFY_TRANSCRIPT_GENESIS: Lazy<
    Vec<(zs::Request, Result<zs::Response, ExpectedTranscriptError>)>,
> = Lazy::new(|| {
    let block: Arc<_> =
        Block::zcash_deserialize(&zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES[..])
            .unwrap()
            .into();
    let hash = block.hash();

    vec![(
        zs::Request::Block(hash.into()),
        Ok(zs::Response::Block(Some(block))),
    )]
});

#[tokio::test(flavor = "multi_thread")]
async fn verify_checkpoint_test() -> Result<(), Report> {
    verify_checkpoint(Config {
        checkpoint_sync: true,
        ..Config::default()
    })
    .await?;
    verify_checkpoint(Config {
        checkpoint_sync: false,
        ..Config::default()
    })
    .await?;

    Ok(())
}

/// Test that checkpoint verifies work.
///
/// Also tests the `chain::init` function.
#[spandoc::spandoc]
async fn verify_checkpoint(config: Config) -> Result<(), Report> {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;

    // Test that the chain::init function works. Most of the other tests use
    // init_from_verifiers.
    //
    // Download task panics and timeouts are propagated to the tests that use Groth16 verifiers.
    let (
        block_verifier_router,
        _transaction_verifier,
        _groth16_download_handle,
        _max_checkpoint_height,
    ) = super::init_test(config.clone(), &network, zs::init_test(&network).await).await;

    // Add a timeout layer
    let block_verifier_router =
        TimeoutLayer::new(Duration::from_secs(VERIFY_TIMEOUT_SECONDS)).layer(block_verifier_router);

    let transcript = Transcript::from(BLOCK_VERIFY_TRANSCRIPT_GENESIS.iter().cloned());
    transcript.check(block_verifier_router).await.unwrap();

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_fail_no_coinbase_test() -> Result<(), Report> {
    verify_fail_no_coinbase().await
}

/// Test that blocks with no coinbase height are rejected by the BlockVerifierRouter
///
/// BlockVerifierRouter uses the block height to decide between the CheckpointVerifier
/// and SemanticBlockVerifier. This is the error case, where there is no height.
#[spandoc::spandoc]
async fn verify_fail_no_coinbase() -> Result<(), Report> {
    let _init_guard = zebra_test::init();

    let (router, state_service) = verifiers_from_network(Network::Mainnet).await;

    // Add a timeout layer
    let block_verifier_router =
        TimeoutLayer::new(Duration::from_secs(VERIFY_TIMEOUT_SECONDS)).layer(router);

    let transcript = Transcript::from(NO_COINBASE_TRANSCRIPT.iter().cloned());
    transcript.check(block_verifier_router).await.unwrap();

    let transcript = Transcript::from(NO_COINBASE_STATE_TRANSCRIPT.iter().cloned());
    transcript.check(state_service).await.unwrap();

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn round_trip_checkpoint_test() -> Result<(), Report> {
    round_trip_checkpoint().await
}

/// Test that state updates work
#[spandoc::spandoc]
async fn round_trip_checkpoint() -> Result<(), Report> {
    let _init_guard = zebra_test::init();

    let (block_verifier_router, state_service) = verifiers_from_network(Network::Mainnet).await;

    // Add a timeout layer
    let block_verifier_router =
        TimeoutLayer::new(Duration::from_secs(VERIFY_TIMEOUT_SECONDS)).layer(block_verifier_router);

    let transcript = Transcript::from(BLOCK_VERIFY_TRANSCRIPT_GENESIS.iter().cloned());
    transcript.check(block_verifier_router).await.unwrap();

    let transcript = Transcript::from(STATE_VERIFY_TRANSCRIPT_GENESIS.iter().cloned());
    transcript.check(state_service).await.unwrap();

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn verify_fail_add_block_checkpoint_test() -> Result<(), Report> {
    verify_fail_add_block_checkpoint().await
}

/// Test that the state rejects duplicate block adds
#[spandoc::spandoc]
async fn verify_fail_add_block_checkpoint() -> Result<(), Report> {
    let _init_guard = zebra_test::init();

    let (block_verifier_router, state_service) = verifiers_from_network(Network::Mainnet).await;

    // Add a timeout layer
    let block_verifier_router =
        TimeoutLayer::new(Duration::from_secs(VERIFY_TIMEOUT_SECONDS)).layer(block_verifier_router);

    let transcript = Transcript::from(BLOCK_VERIFY_TRANSCRIPT_GENESIS.iter().cloned());
    transcript
        .check(block_verifier_router.clone())
        .await
        .unwrap();

    let transcript = Transcript::from(STATE_VERIFY_TRANSCRIPT_GENESIS.iter().cloned());
    transcript.check(state_service.clone()).await.unwrap();

    let transcript = Transcript::from(BLOCK_VERIFY_TRANSCRIPT_GENESIS_FAIL.iter().cloned());
    transcript
        .check(block_verifier_router.clone())
        .await
        .unwrap();

    let transcript = Transcript::from(STATE_VERIFY_TRANSCRIPT_GENESIS.iter().cloned());
    transcript.check(state_service.clone()).await.unwrap();

    Ok(())
}

/// A shielded pool freeze height in the config reaches the mempool transaction verifier that the
/// router returns.
#[tokio::test]
async fn router_applies_configured_shielded_pool_freeze_heights() {
    use ::orchard::{bundle::Flags, ValuePool};
    use zebra_chain::{
        parameters::ShieldedPoolFreezeHeights,
        parameters::{test_networks, testnet::ConfiguredActivationHeights, NetworkUpgrade},
        shielded_pool::ShieldedPool::Ironwood,
        transaction::arbitrary::{fake_orchard_bundle, fake_v6_transaction},
    };

    use crate::{error::TransactionError, transaction::MempoolRequest};

    let _init_guard = zebra_test::init();

    // A Regtest network with NU6.3 active from height 5. Its only checkpoint is its genesis
    // block, so the freeze height can be low.
    let network = test_networks::with_activations(ConfiguredActivationHeights {
        nu6_3: Some(5),
        ..Default::default()
    });
    let version = zcash_primitives::transaction::components::orchard::bundle_version_for_branch(
        zcash_protocol::consensus::BranchId::Nu6_3,
        ValuePool::Ironwood,
    )
    .expect("the Ironwood pool is defined at NU6.3");
    let bundle = fake_orchard_bundle(
        Flags::ENABLED,
        zcash_protocol::value::ZatBalance::zero(),
        2,
        1,
        version,
    );
    let ironwood_spend = Arc::new(fake_v6_transaction(
        NetworkUpgrade::Nu6_3,
        None,
        Some(bundle),
    ));
    let freeze_height = Height(10);

    let verify = |config: Config| {
        let network = network.clone();
        let ironwood_spend = ironwood_spend.clone();
        async move {
            let state = zs::init_test(&network).await;
            let (_router, mempool_verifier, _handles, _max_checkpoint_height) =
                init_test(config, &network, state).await;
            mempool_verifier
                .oneshot(MempoolRequest {
                    transaction: ironwood_spend.into(),
                    height: freeze_height,
                })
                .await
                .map(|_response| ())
                .map_err(|error| {
                    *error
                        .downcast::<TransactionError>()
                        .expect("the mempool verifier returns transaction errors")
                })
        }
    };

    let frozen = Config {
        shielded_pool_freeze_heights: ShieldedPoolFreezeHeights {
            ironwood: Some(freeze_height),
            ..Default::default()
        },
        ..Config::default()
    };
    assert_eq!(
        verify(frozen).await,
        Err(TransactionError::FrozenShieldedPool {
            pool: Ironwood,
            freeze_height,
        })
    );

    // Without the config, the transaction fails a later check.
    let result = verify(Config::default()).await;
    assert!(
        !matches!(result, Err(TransactionError::FrozenShieldedPool { .. })),
        "{result:?}"
    );
}
