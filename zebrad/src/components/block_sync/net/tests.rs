//! Tests of the engine's network calls on the peer set's requests.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use tokio::{sync::mpsc, time::Instant};
use tower::{service_fn, util::BoxCloneService};

use zebra_chain::{
    block::{self, Block},
    serialization::ZcashDeserializeInto,
};
use zebra_network::{self as zn, InventoryResponse, PeerSocketAddr};

use super::{Got, PeerSetNet, SyncNet, BLOCKS_CALL_TIMEOUT, FORGED_BODY_SCORE};
use crate::BoxError;

type Peers = BoxCloneService<zn::Request, zn::Response, BoxError>;

fn sender() -> PeerSocketAddr {
    "127.0.0.2:8233"
        .parse::<std::net::SocketAddr>()
        .expect("the address is valid")
        .into()
}

fn blocks() -> Vec<Arc<Block>> {
    zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .take(2)
        .map(|bytes| {
            bytes
                .zcash_deserialize_into()
                .expect("test blocks deserialize")
        })
        .collect()
}

/// A network whose peers answer every request with `answer`.
fn net(
    answer: impl Fn(zn::Request) -> zn::Response + Clone + Send + Sync + 'static,
) -> (PeerSetNet<Peers>, mpsc::Receiver<zn::MisbehaviorReport>) {
    let (misbehavior, reports) = mpsc::channel(1);
    let peers = Peers::new(service_fn(move |request| {
        let answer = answer(request);
        async move { Ok(answer) }
    }));

    (PeerSetNet::new(peers, misbehavior, 50), reports)
}

/// A block alone is asked for with the request that the peer set routes by the block.
#[tokio::test]
async fn one_block_is_a_block_download() {
    let _init_guard = zebra_test::init();

    let block = blocks().remove(0);
    let hash = block.hash();
    let answered = block.clone();
    let (net, _reports) = net(move |request| {
        assert_eq!(
            request,
            zn::Request::BlockDownload {
                hash,
                advertiser: None
            }
        );
        zn::Response::Blocks(vec![InventoryResponse::Available((
            answered.clone(),
            Some(sender()),
        ))])
    });

    let got = net
        .blocks([hash].into(), Vec::new())
        .await
        .expect("the peer answers");
    assert_eq!(
        got,
        Got {
            items: vec![block],
            from: Some(sender())
        }
    );
}

/// A part of the blocks is an answer too, in either kind of block answer.
#[tokio::test]
async fn several_blocks_can_be_answered_in_part() {
    let _init_guard = zebra_test::init();

    let blocks = blocks();
    let hashes: Arc<[block::Hash]> = blocks.iter().map(|block| block.hash()).collect();
    let (answered, missing) = (blocks[1].clone(), hashes[0]);
    let expected = zn::Request::BlocksByHash(hashes.iter().copied().collect());
    let (net, _reports) = net(move |request| {
        assert_eq!(request, expected);
        zn::Response::EarlyBlocks(vec![
            InventoryResponse::Missing(missing),
            InventoryResponse::Available((answered.clone(), Some(sender()))),
        ])
    });

    let got = net
        .blocks(hashes, Vec::new())
        .await
        .expect("the peer answers");
    assert_eq!(
        got,
        Got {
            items: vec![blocks[1].clone()],
            from: Some(sender())
        }
    );
}

/// A call ends at its time limit, also when no peer is ever free.
#[tokio::test(start_paused = true)]
async fn a_call_without_an_answer_ends() {
    let _init_guard = zebra_test::init();

    let (misbehavior, _reports) = mpsc::channel(1);
    let peers = Peers::new(service_fn(|_request: zn::Request| {
        std::future::pending::<Result<zn::Response, BoxError>>()
    }));
    let net = PeerSetNet::new(peers, misbehavior, 50);

    let start = Instant::now();
    net.blocks([block::Hash([0; 32])].into(), Vec::new())
        .await
        .expect_err("no peer answers");
    assert_eq!(start.elapsed(), BLOCKS_CALL_TIMEOUT);
}

#[test]
fn a_call_asks_for_what_fits_in_an_answer() {
    let (net, _reports) = net(|_request| zn::Response::Nil);

    for (mean_block_bytes, blocks) in [
        // The size isn't known yet.
        (None, 1),
        (Some(0), 16),
        (Some(2_000), 16),
        (Some(50_000), 16),
        (Some(100_000), 8),
        (Some(500_000), 1),
        (Some(2_000_000), 1),
    ] {
        assert_eq!(
            net.call_size(mean_block_bytes),
            blocks,
            "{mean_block_bytes:?}"
        );
    }
}

#[test]
fn a_forged_body_is_reported() {
    let (net, mut reports) = net(|_request| zn::Response::Nil);

    net.blame(sender());
    // The queue is full, so this report is lost. It doesn't wait.
    net.blame(sender());

    let report = reports.try_recv().expect("the sender is reported");
    assert_eq!((report.addr, report.score), (sender(), FORGED_BODY_SCORE));
    assert!(reports.try_recv().is_err());
}

/// A silent peer fails inside the peer set, where it counts toward the stall
/// threshold, before the call gives up on the request.
#[tokio::test(start_paused = true)]
async fn a_silent_peer_times_out_inside_the_peer_set() {
    let _init_guard = zebra_test::init();

    let stalls = Arc::new(AtomicUsize::new(0));
    let peers: Peers = {
        let stalls = stalls.clone();
        tower::util::BoxCloneService::new(service_fn(move |_request: zn::Request| {
            let stalls = stalls.clone();
            async move {
                // The peer set's wait for a busy serving peer, then the
                // connection's own response timer once the request is sent.
                tokio::time::sleep(zn::constants::FIND_BUSY_SERVING_PEER_WAIT_TIMEOUT).await;
                tokio::time::sleep(zn::constants::REQUEST_TIMEOUT).await;
                // The peer set records the stall when the routed future finishes.
                stalls.fetch_add(1, Ordering::SeqCst);
                Err::<zn::Response, BoxError>("connection receive timeout".into())
            }
        }))
    };

    let (misbehavior, _reports) = mpsc::channel(1);
    let net = PeerSetNet::new(peers, misbehavior, 1);
    let error = net
        .headers(vec![block::Hash([0; 32])], None)
        .await
        .expect_err("the peer is silent");
    assert_eq!(
        stalls.load(Ordering::SeqCst),
        1,
        "the peer's own timeout must finish first: {error}"
    );
    assert!(
        error.to_string().contains("connection receive timeout"),
        "{error}"
    );
}
