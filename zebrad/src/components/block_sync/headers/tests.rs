//! Tests for headers-first sync, with fake peers on Regtest.

use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use chrono::Duration as TimeDelta;
use futures::{future::BoxFuture, FutureExt};
use tokio::sync::{mpsc, watch};
use tower::{service_fn, Service, ServiceExt};

use zebra_chain::{
    block::{self, genesis::regtest_genesis_block, Block, CountedHeader, Height},
    parameters::{
        testnet::{ConfiguredCheckpoints, RegtestParameters},
        Network,
    },
};
use zebra_network as zn;
use zebra_state as zs;

use super::{HeaderSync, Round, HEADER_CALLS, HEADER_LIMIT_RETRY_DELAY, HEADER_LIMIT_WAIT};
use crate::{
    components::block_sync::{
        net::PeerSetNet,
        tests::{chain as block_chain, network as block_network},
    },
    BoxError,
};

/// The genesis header, and `count` synthetic Regtest headers above it on fork
/// `fork`, 75 seconds apart. Regtest has a fixed difficulty, no maximum block
/// time, and skips the proof of work, so these pass every header check.
fn chain(count: u32, fork: u8) -> Vec<Arc<block::Header>> {
    let genesis = regtest_genesis_block().header.clone();
    let mut headers = vec![genesis.clone()];

    for height in 1..=count {
        let previous = *headers[headers.len() - 1];
        let mut header = previous;
        header.previous_block_hash = previous.hash();
        header.time = genesis.time + TimeDelta::seconds(75 * i64::from(height));
        header.nonce[0] = fork;
        header.nonce[1..5].copy_from_slice(&height.to_le_bytes());
        headers.push(Arc::new(header));
    }

    headers
}

/// `base` up to `at`, and `count` synthetic headers above it on fork `fork`.
fn fork_of(base: &[Arc<block::Header>], at: u32, count: u32, fork: u8) -> Vec<Arc<block::Header>> {
    let mut headers: Vec<Arc<block::Header>> = base[..=at as usize].to_vec();
    let genesis = base[0].clone();

    for height in at + 1..=at + count {
        let previous = *headers[headers.len() - 1];
        let mut header = previous;
        header.previous_block_hash = previous.hash();
        header.time = genesis.time + TimeDelta::seconds(75 * i64::from(height));
        header.nonce[0] = fork;
        header.nonce[1..5].copy_from_slice(&height.to_le_bytes());
        headers.push(Arc::new(header));
    }

    headers
}

/// Regtest with checkpoints at `heights` of `chain`.
fn regtest(chain: &[Arc<block::Header>], heights: &[u32]) -> Network {
    let checkpoints = heights
        .iter()
        .map(|height| (Height(*height), chain[*height as usize].hash()))
        .collect();

    Network::new_regtest(RegtestParameters {
        checkpoints: Some(ConfiguredCheckpoints::HeightsAndHashes(checkpoints)),
        ..Default::default()
    })
}

type State = tower::buffer::Buffer<
    tower::util::BoxService<zs::Request, zs::Response, BoxError>,
    zs::Request,
>;

/// A state with the Regtest genesis block.
async fn state(network: &Network) -> State {
    let (state, _, _, _) = zs::init_test_services(network).await;
    state
        .clone()
        .oneshot(zs::Request::CommitCheckpointVerifiedBlock(
            regtest_genesis_block().into(),
        ))
        .await
        .expect("the genesis block commits");

    state
}

/// Answers `FindHeaders` from `chain` like an honest peer: the headers after
/// the first known hash, up to and including `stop`, at most 160.
fn answer(
    chain: &[Arc<block::Header>],
    known_blocks: &[block::Hash],
    stop: Option<block::Hash>,
) -> Vec<Arc<block::Header>> {
    let hashes: Vec<block::Hash> = chain.iter().map(|header| header.hash()).collect();
    let Some(start) = known_blocks
        .iter()
        .find_map(|known| hashes.iter().position(|hash| hash == known))
    else {
        return chain[1..].iter().take(160).cloned().collect();
    };

    let mut headers = Vec::new();
    for (header, hash) in chain.iter().zip(&hashes).skip(start + 1).take(160) {
        headers.push(header.clone());
        if Some(*hash) == stop {
            break;
        }
    }
    headers
}

type Peers = tower::util::BoxCloneService<zn::Request, zn::Response, BoxError>;

/// A peer set whose peers serve `chain`, and count requests and the most
/// requests in flight at once.
fn honest_peers(
    chain: Vec<Arc<block::Header>>,
    requests: Arc<AtomicUsize>,
    max_in_flight: Arc<AtomicUsize>,
) -> Peers {
    let chain = Arc::new(chain);
    let in_flight = Arc::new(AtomicUsize::new(0));

    tower::util::BoxCloneService::new(service_fn(move |request: zn::Request| {
        let chain = chain.clone();
        let requests = requests.clone();
        let in_flight = in_flight.clone();
        let max_in_flight = max_in_flight.clone();

        let future: BoxFuture<'static, Result<zn::Response, BoxError>> = Box::pin(async move {
            let zn::Request::FindHeaders { known_blocks, stop } = request else {
                panic!("headers-first sync only sends FindHeaders");
            };

            requests.fetch_add(1, Ordering::SeqCst);
            let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            max_in_flight.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
            in_flight.fetch_sub(1, Ordering::SeqCst);

            Ok(zn::Response::BlockHeaders(
                answer(&chain, &known_blocks, stop)
                    .into_iter()
                    .map(|header| CountedHeader { header })
                    .collect(),
            ))
        });
        future
    }))
}

/// A header syncer that asks `peers`.
fn header_sync(
    network: &Network,
    peers: Peers,
    state: State,
    concurrency: usize,
) -> HeaderSync<PeerSetNet<Peers>, State> {
    let (misbehavior, _reports) = mpsc::channel(1);
    let net = PeerSetNet::new(peers, misbehavior, 1);

    HeaderSync::new(network, net, state, concurrency, watch::Sender::default())
}

/// Runs a round, and returns how many new headers it stored.
async fn store_once(
    sync: &mut HeaderSync<PeerSetNet<Peers>, State>,
) -> Result<usize, color_eyre::Report> {
    sync.sync_once().await.map(|round| round.stored)
}

async fn header_tip(state: &mut State) -> Option<(Height, block::Hash)> {
    match state
        .ready()
        .await
        .expect("the state is ready")
        .call(zs::Request::HeaderTip)
        .await
    {
        Ok(zs::Response::HeaderTip(tip)) => tip,
        response => panic!("unexpected response: {response:?}"),
    }
}

/// Below the last checkpoint, spans download in parallel up to the
/// concurrency limit and are stored in order. Above it, the header chain is
/// extended from a locator until the peer has no more headers.
#[tokio::test(flavor = "multi_thread")]
async fn spans_then_tip_headers_reach_the_peer_tip() {
    let _init_guard = zebra_test::init();

    let headers = chain(45, 0);
    let network = regtest(&headers, &[0, 10, 20, 30, 40]);
    let requests = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let peers = honest_peers(headers.clone(), requests.clone(), max_in_flight.clone());
    let mut state = state(&network).await;

    let mut sync = header_sync(&network, peers, state.clone(), 2);

    assert_eq!(store_once(&mut sync).await.expect("spans are valid"), 40);
    assert_eq!(requests.load(Ordering::SeqCst), 4, "one request per span");
    assert!(
        max_in_flight.load(Ordering::SeqCst) <= 2,
        "spans download at most `concurrency` at a time"
    );
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(40), headers[40].hash()))
    );

    assert_eq!(
        store_once(&mut sync).await.expect("tip headers are valid"),
        5
    );
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(45), headers[45].hash()))
    );

    assert_eq!(
        store_once(&mut sync)
            .await
            .expect("the peer has no more headers"),
        0
    );
}

/// A span from a peer that doesn't continue it is dropped without a penalty,
/// and another peer completes it.
#[tokio::test(flavor = "multi_thread")]
async fn headers_that_do_not_continue_a_span_are_dropped() {
    let _init_guard = zebra_test::init();

    let headers = chain(20, 0);
    let other = chain(20, 1);
    let network = regtest(&headers, &[0, 20]);
    let calls = Arc::new(AtomicUsize::new(0));
    let honest = honest_peers(headers.clone(), Arc::default(), Arc::default());

    let peers = tower::util::BoxCloneService::new(service_fn(move |request: zn::Request| {
        let calls = calls.clone();
        let honest = honest.clone();
        let other = other.clone();
        async move {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                // Another chain, from its first header: it doesn't connect.
                return Ok(zn::Response::BlockHeaders(
                    other[5..10]
                        .iter()
                        .map(|header| CountedHeader {
                            header: header.clone(),
                        })
                        .collect(),
                ));
            }
            honest.oneshot(request).await
        }
    }));

    let mut state = state(&network).await;
    let mut sync = header_sync(&network, peers, state.clone(), 1);

    assert_eq!(store_once(&mut sync).await.expect("the span completes"), 20);
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(20), headers[20].hash()))
    );
}

/// A span that doesn't end on its checkpoint isn't stored. It is tried again,
/// alone, until a peer sends the right one.
#[tokio::test(flavor = "multi_thread")]
async fn a_span_that_misses_its_checkpoint_is_tried_again() {
    let _init_guard = zebra_test::init();

    let checkpointed = chain(20, 0);
    let network = regtest(&checkpointed, &[0, 10, 20]);
    let second_start = checkpointed[10].hash();
    let requests_of_second = Arc::new(AtomicUsize::new(0));
    let is_honest = watch::Sender::new(false);

    let other = honest_peers(chain(20, 1), Arc::default(), Arc::default());
    let honest = honest_peers(checkpointed.clone(), Arc::default(), Arc::default());
    let peers = {
        let requests_of_second = requests_of_second.clone();
        let is_honest = is_honest.subscribe();
        tower::util::BoxCloneService::new(service_fn(move |request: zn::Request| {
            let zn::Request::FindHeaders { known_blocks, .. } = &request else {
                panic!("headers-first sync only sends FindHeaders");
            };
            // The peers for the second span are always honest.
            let peers = if known_blocks.contains(&second_start) {
                requests_of_second.fetch_add(1, Ordering::SeqCst);
                honest.clone()
            } else if *is_honest.borrow() {
                honest.clone()
            } else {
                other.clone()
            };
            peers.oneshot(request)
        }))
    };

    let mut state = state(&network).await;
    let mut sync = header_sync(&network, peers, state.clone(), 2);
    let round = tokio::spawn(async move { store_once(&mut sync).await });

    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!round.is_finished(), "the span is tried again");
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(0), checkpointed[0].hash())),
        "nothing is stored"
    );

    is_honest.send_replace(true);
    let stored = round
        .await
        .expect("the round doesn't panic")
        .expect("both spans are valid");
    assert_eq!(stored, 20);
    assert_eq!(
        requests_of_second.load(Ordering::SeqCst),
        1,
        "the other span is only downloaded once"
    );
}

/// Above the last checkpoint, headers that don't connect to the locator are
/// dropped without a penalty.
#[tokio::test(flavor = "multi_thread")]
async fn tip_headers_that_do_not_connect_are_dropped() {
    let _init_guard = zebra_test::init();

    let headers = chain(10, 0);
    let network = regtest(&headers, &[0]);
    let other = chain(10, 2);

    let peers = tower::util::BoxCloneService::new(service_fn(move |_request: zn::Request| {
        let other = other.clone();
        async move {
            Ok::<_, BoxError>(zn::Response::BlockHeaders(
                other[3..]
                    .iter()
                    .map(|header| CountedHeader {
                        header: header.clone(),
                    })
                    .collect(),
            ))
        }
    }));

    let mut state = state(&network).await;
    let mut sync = header_sync(&network, peers, state.clone(), 1);

    assert_eq!(
        store_once(&mut sync)
            .await
            .expect("dropping is not an error"),
        0
    );
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(0), headers[0].hash()))
    );
}

/// Above the last checkpoint, a fork deeper than one response, with more work
/// than the stored headers above its fork point, replaces them.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_deeper_than_one_response_with_more_work_replaces_the_headers() {
    let _init_guard = zebra_test::init();

    let stored = chain(300, 0);
    // Regtest headers all have the same work, so the longer fork has more.
    let fork = fork_of(&stored, 10, 400, 3);
    let network = regtest(&stored, &[0]);
    let mut state = state(&network).await;

    let mut sync = header_sync(
        &network,
        honest_peers(stored.clone(), Arc::default(), Arc::default()),
        state.clone(),
        1,
    );
    while store_once(&mut sync).await.expect("the headers are valid") > 0 {}
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(300), stored[300].hash()))
    );

    let mut sync = header_sync(
        &network,
        honest_peers(fork.clone(), Arc::default(), Arc::default()),
        state.clone(),
        1,
    );
    let added = store_once(&mut sync)
        .await
        .expect("the fork's headers are valid");
    assert!(
        added > 290,
        "the fork replaces the 290 headers above its fork point at once: {added}"
    );
    while store_once(&mut sync).await.expect("the headers are valid") > 0 {}
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(410), fork[410].hash()))
    );
}

/// Above the last checkpoint, a fork deeper than one response with less work
/// than the stored headers above its fork point doesn't replace them.
#[tokio::test(flavor = "multi_thread")]
async fn a_deep_fork_with_less_work_is_dropped() {
    let _init_guard = zebra_test::init();

    let stored = chain(400, 0);
    let fork = fork_of(&stored, 10, 300, 3);
    let network = regtest(&stored, &[0]);
    let mut state = state(&network).await;

    let mut sync = header_sync(
        &network,
        honest_peers(stored.clone(), Arc::default(), Arc::default()),
        state.clone(),
        1,
    );
    while store_once(&mut sync).await.expect("the headers are valid") > 0 {}

    let mut sync = header_sync(
        &network,
        honest_peers(fork, Arc::default(), Arc::default()),
        state.clone(),
        1,
    );
    assert_eq!(
        store_once(&mut sync)
            .await
            .expect("dropping is not an error"),
        0
    );
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(400), stored[400].hash()))
    );
}

/// A peer that continues a span with headers from another chain can't stop
/// honest peers from completing it: they don't have that chain's last header,
/// so they answer from the span's start, and the span starts again.
#[tokio::test(flavor = "multi_thread")]
async fn a_bogus_partial_span_is_replaced_by_honest_headers() {
    let _init_guard = zebra_test::init();

    let headers = chain(20, 0);
    let bogus = fork_of(&headers, 0, 20, 1);
    let network = regtest(&headers, &[0, 20]);
    let calls = Arc::new(AtomicUsize::new(0));
    let honest = honest_peers(headers.clone(), Arc::default(), Arc::default());

    let peers = tower::util::BoxCloneService::new(service_fn(move |request: zn::Request| {
        let calls = calls.clone();
        let honest = honest.clone();
        let bogus = bogus.clone();
        async move {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                // Another chain, from the span's start: it connects, but
                // doesn't reach the checkpoint.
                return Ok(zn::Response::BlockHeaders(
                    bogus[1..6]
                        .iter()
                        .map(|header| CountedHeader {
                            header: header.clone(),
                        })
                        .collect(),
                ));
            }
            honest.oneshot(request).await
        }
    }));

    let mut state = state(&network).await;
    let mut sync = header_sync(&network, peers, state.clone(), 1);

    assert_eq!(store_once(&mut sync).await.expect("the span completes"), 20);
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(20), headers[20].hash()))
    );
}

/// A span that needs more requests than can fail in a row, between checkpoints
/// further apart than Mainnet's, still completes.
#[tokio::test(flavor = "multi_thread")]
async fn a_span_longer_than_the_request_budget_completes() {
    let _init_guard = zebra_test::init();

    let length = u32::try_from(super::MAX_SPAN_FAILURES * super::MAX_HEADERS_PER_RESPONSE)
        .expect("the test span fits in a u32")
        + 100;
    let headers = chain(length, 0);
    let network = regtest(&headers, &[0, length]);
    let requests = Arc::new(AtomicUsize::new(0));
    let peers = honest_peers(
        headers.clone(),
        requests.clone(),
        Arc::new(AtomicUsize::new(0)),
    );
    let mut state = state(&network).await;

    let mut sync = header_sync(&network, peers, state.clone(), 2);

    assert_eq!(
        store_once(&mut sync).await.expect("the span is valid"),
        usize::try_from(length).expect("the test span fits in a usize")
    );
    assert!(requests.load(Ordering::SeqCst) > super::MAX_SPAN_FAILURES);
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(length), headers[length as usize].hash()))
    );
}

/// An invalid reply that links to a span's start, or a reply that runs past the
/// span's checkpoint, doesn't erase the span's verified progress: invalid replies
/// alternating with honest ones still let the span complete.
#[tokio::test(flavor = "multi_thread")]
async fn an_invalid_reply_from_the_span_start_keeps_progress() {
    let _init_guard = zebra_test::init();

    let headers = chain(400, 0);
    // The same chain, longer than the span, for replies that run past its checkpoint.
    let longer = chain(1000, 0);
    let network = regtest(&headers, &[0, 400]);
    let calls = Arc::new(AtomicUsize::new(0));
    let honest = honest_peers(headers.clone(), Arc::default(), Arc::default());

    let peers = tower::util::BoxCloneService::new(service_fn(move |request: zn::Request| {
        let calls = calls.clone();
        let honest = honest.clone();
        let headers = headers.clone();
        let longer = longer.clone();
        async move {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            let zn::Request::FindHeaders { known_blocks, .. } = &request else {
                panic!("headers-first sync only sends FindHeaders");
            };
            let reply = match call % 4 {
                // A header that links to the span's start, but is too far in the future.
                1 => {
                    let mut header = *headers[1];
                    header.time = chrono::Utc::now() + TimeDelta::hours(3);
                    vec![Arc::new(header)]
                }
                // Headers that continue the span, but run past its checkpoint.
                3 => {
                    let start = longer
                        .iter()
                        .position(|header| header.hash() == known_blocks[0])
                        .expect("the requester's last header is on the chain");
                    longer[start + 1..].iter().take(401).cloned().collect()
                }
                _ => return honest.oneshot(request).await,
            };
            Ok(zn::Response::BlockHeaders(
                reply
                    .into_iter()
                    .map(|header| CountedHeader { header })
                    .collect(),
            ))
        }
    }));

    let mut state = state(&network).await;
    let mut sync = header_sync(&network, peers, state.clone(), 1);

    assert_eq!(
        store_once(&mut sync).await.expect("the span completes"),
        400
    );
    assert_eq!(
        header_tip(&mut state).await.map(|tip| tip.0),
        Some(Height(400))
    );
}

/// Above the last checkpoint, a fork more than `MAX_BLOCK_REORG_HEIGHT` below
/// the header tip, whose shared prefix above the finalized tip is longer than
/// one response, still replaces the stored headers once it has more work.
#[tokio::test(flavor = "multi_thread")]
async fn a_fork_below_the_locator_with_a_long_shared_prefix_replaces_the_headers() {
    let _init_guard = zebra_test::init();

    // Finalized tip 0, header tip 1400: the locator covers 1400 down to 400, then 0.
    let stored = chain(1400, 0);
    // Forks at 300, more than 1000 below the tip and more than 160 above the
    // finalized tip, and is longer, so it has more work.
    let fork = fork_of(&stored, 300, 1150, 3);
    let network = regtest(&stored, &[0]);
    let mut state = state(&network).await;

    let mut sync = header_sync(
        &network,
        honest_peers(stored.clone(), Arc::default(), Arc::default()),
        state.clone(),
        1,
    );
    while store_once(&mut sync).await.expect("the headers are valid") > 0 {}
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(1400), stored[1400].hash()))
    );

    let mut sync = header_sync(
        &network,
        honest_peers(fork.clone(), Arc::default(), Arc::default()),
        state.clone(),
        1,
    );
    // Bounded, so the test fails rather than hangs.
    for _ in 0..20 {
        if store_once(&mut sync)
            .await
            .expect("the fork's headers are valid")
            == 0
        {
            break;
        }
    }
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(1450), fork[1450].hash()))
    );
}

/// Empty replies from peers that don't have a fork's last header don't drop a
/// fork that is still being collected.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_reply_does_not_drop_a_fork_being_collected() {
    let _init_guard = zebra_test::init();

    let stored = chain(300, 0);
    let fork = fork_of(&stored, 10, 400, 3);
    let network = regtest(&stored, &[0]);
    let state = state(&network).await;

    let mut sync = header_sync(
        &network,
        honest_peers(stored.clone(), Arc::default(), Arc::default()),
        state.clone(),
        1,
    );
    while store_once(&mut sync).await.expect("the headers are valid") > 0 {}

    // The first two fork continuations, which carry only the fork's last hash,
    // go to peers that don't have it.
    let empty = Arc::new(AtomicUsize::new(2));
    let honest = honest_peers(fork.clone(), Arc::default(), Arc::default());
    let peers = tower::util::BoxCloneService::new(service_fn(move |request: zn::Request| {
        let empty = empty.clone();
        let honest = honest.clone();
        async move {
            if let zn::Request::FindHeaders { known_blocks, .. } = &request {
                if known_blocks.len() == 1
                    && empty
                        .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                            left.checked_sub(1)
                        })
                        .is_ok()
                {
                    return Ok(zn::Response::BlockHeaders(Vec::new()));
                }
            }
            honest.oneshot(request).await
        }
    }));

    let mut sync = header_sync(&network, peers, state.clone(), 1);
    let added = store_once(&mut sync)
        .await
        .expect("the fork's headers are valid");
    assert!(
        added > 290,
        "the fork replaces the 290 headers above its fork point: {added}"
    );
}

/// The headers that the header chain already has are found without checking their proof of work, up
/// to the first one that differs.
#[tokio::test(flavor = "multi_thread")]
async fn known_headers_are_counted() {
    let _init_guard = zebra_test::init();

    let stored = chain(5, 0);
    let network = regtest(&stored, &[0]);
    let state = state(&network).await;
    let peers = honest_peers(stored.clone(), Arc::default(), Arc::default());
    let mut sync = header_sync(&network, peers, state, 1);
    assert_eq!(
        store_once(&mut sync).await.expect("the headers are valid"),
        5
    );

    let longer = chain(8, 0);
    let fork = fork_of(&stored, 2, 4, 1);
    let unknown = chain(3, 2);
    for (headers, known) in [
        (&stored[1..], 5),
        (&longer[4..], 2),
        (&fork[1..], 2),
        (&unknown[2..], 0),
        (&[], 0),
    ] {
        assert_eq!(
            sync.count_known(headers).await.expect("the state answers"),
            known
        );
    }
}

/// At the state's lookahead limit, the task keeps the headers that didn't fit, instead of asking
/// its peers again, and the state stores them when the limit has moved up. A restart ends the
/// wait too.
#[tokio::test(flavor = "multi_thread")]
async fn the_task_waits_for_room_at_the_limit() {
    let _init_guard = zebra_test::init();

    let limit = zs::MAX_BLOCK_REORG_HEIGHT + zs::MAX_HEADER_LOOKAHEAD;
    // The headers of blocks, so the state can commit the first ones, which moves its limit.
    let blocks = block_chain(limit + 10);
    let headers: Vec<_> = blocks.iter().map(|block| block.header.clone()).collect();
    let network = block_network(&blocks, &[0]);
    let requests = Arc::new(AtomicUsize::new(0));
    let peers = honest_peers(headers.clone(), requests.clone(), Arc::default());
    let mut state = state(&network).await;

    let mut sync = header_sync(&network, peers, state.clone(), 1);
    while store_once(&mut sync).await.expect("the headers are valid") > 0 {}
    assert_eq!(
        sync.sync_once().await.expect("the headers are valid"),
        Round {
            stored: 0,
            at_limit: true,
            quiet: true
        }
    );
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(limit), headers[limit as usize].hash()))
    );

    let restart = watch::Sender::new(());
    let before = requests.load(Ordering::SeqCst);
    let task = tokio::spawn(sync.run(restart.subscribe()));

    // Waits for the requests of a round after `count` requests, and returns the new count.
    let a_round_after = async |count: usize| {
        tokio::time::timeout(Duration::from_secs(30), async {
            while requests.load(Ordering::SeqCst) <= count {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the task asks its peers");

        // A round can send several requests.
        loop {
            let count = requests.load(Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(500)).await;
            if requests.load(Ordering::SeqCst) == count {
                return count;
            }
        }
    };

    // The task asks once. Then it doesn't ask again while the limit stays, also not after the
    // time that it waits between two polls.
    let asked = a_round_after(before).await;
    tokio::time::sleep(super::HEADER_POLL_INTERVAL + Duration::from_secs(1)).await;
    assert_eq!(requests.load(Ordering::SeqCst), asked);

    // The state commits a few blocks, so its limit moves up by as many. Then it stores the
    // headers that it had no room for, and the task asks for more.
    for block in &blocks[1..=10] {
        state
            .clone()
            .oneshot(zs::Request::CommitCheckpointVerifiedBlock(
                block.clone().into(),
            ))
            .await
            .expect("the synthetic blocks are valid checkpoint blocks");
    }
    let asked = a_round_after(asked).await;
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(limit + 10), headers[headers.len() - 1].hash()))
    );
    restart.send_replace(());
    a_round_after(asked).await;

    task.abort();
}

/// A state that only has a header chain: the headers of `chain` up to the height in `tip`. Like
/// the real state at its lookahead limit, it stores no header above the height in `limit`, which
/// the test moves. It counts the batches that it `refused` there.
///
/// It answers on the test's own thread, so a test can pause the clock.
fn header_state(
    chain: &[Arc<block::Header>],
    tip: Arc<AtomicUsize>,
    limit: watch::Receiver<usize>,
    refused: Arc<AtomicUsize>,
) -> State {
    let hashes: Vec<block::Hash> = chain.iter().map(|header| header.hash()).collect();

    State::new(
        tower::util::BoxService::new(service_fn(move |request: zs::Request| {
            let height = |height: usize| {
                Height(u32::try_from(height).expect("the heights of the test chain fit in a u32"))
            };
            let stored = tip.load(Ordering::SeqCst);
            let limit = *limit.borrow();
            let height_of = |hash: block::Hash| {
                hashes[..=stored]
                    .iter()
                    .position(|stored_hash| *stored_hash == hash)
            };

            let response: Result<zs::Response, BoxError> = match request {
                zs::Request::HeaderTip => Ok(zs::Response::HeaderTip(Some((
                    height(stored),
                    hashes[stored],
                )))),
                zs::Request::HeaderLocator => Ok(zs::Response::HeaderLocator(vec![(
                    height(stored),
                    hashes[stored],
                )])),
                zs::Request::HeaderChainHashes {
                    known_blocks,
                    limit: count,
                } => Ok(zs::Response::HeaderChainHashes(
                    known_blocks.into_iter().find_map(height_of).map(|known| {
                        let count = usize::try_from(count).expect("a u32 fits in a usize");
                        let above = hashes[known + 1..=stored].iter().take(count);
                        (height(known + 1), above.copied().collect())
                    }),
                )),
                zs::Request::CommitHeaders(headers) => {
                    let parent = height_of(headers[0].previous_block_hash)
                        .expect("the task only sends headers that link to the header chain");
                    let last = parent + headers.len();

                    if last > stored && stored >= limit {
                        refused.fetch_add(1, Ordering::SeqCst);
                        Err(zs::CommitHeadersError::AboveLookahead {
                            height: height(stored + 1),
                            limit: height(limit),
                        }
                        .into())
                    } else {
                        let new_tip = last.min(limit).max(stored);
                        tip.store(new_tip, Ordering::SeqCst);
                        Ok(zs::Response::HeadersCommitted(zs::HeadersCommitted {
                            tip: (height(new_tip), hashes[new_tip]),
                            added: new_tip - stored,
                            reorged: false,
                        }))
                    }
                }
                request => panic!("the header task doesn't send {request:?}"),
            };

            async move { response }
        })),
        1,
    )
}

/// Waits until `done` returns `true`, at most for `limit` of a paused clock. Returns whether it
/// did.
///
/// A paused clock jumps to the next timer when no task can run. It doesn't wait for the thread
/// that checks the headers. So this waits in short steps: the clock reaches `limit` long after
/// that thread has finished.
async fn within(limit: Duration, done: impl Fn() -> bool) -> bool {
    tokio::time::timeout(limit, async {
        while !done() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .is_ok()
}

/// The header task on a [`header_state`], and what a test moves and reads.
struct ScriptedTask {
    /// Moves the lookahead limit.
    limit_sender: watch::Sender<usize>,
    /// The height of the header tip.
    tip: Arc<AtomicUsize>,
    /// How many header requests the peers got.
    requests: Arc<AtomicUsize>,
    /// How many batches the state refused at the lookahead limit.
    refused: Arc<AtomicUsize>,
    /// The task.
    task: tokio::task::JoinHandle<()>,
}

/// Starts the header task on a [`header_state`] that has the first `tip` headers of a chain of
/// 2,000, and stores headers up to the height `limit`. The peers have all of the chain.
fn scripted_task(tip: usize, limit: usize) -> ScriptedTask {
    let headers = chain(2_000, 0);
    let network = regtest(&headers, &[0]);
    let requests = Arc::new(AtomicUsize::new(0));
    let peers = honest_peers(headers.clone(), requests.clone(), Arc::default());

    let tip = Arc::new(AtomicUsize::new(tip));
    let limit_sender = watch::Sender::new(limit);
    let refused = Arc::new(AtomicUsize::new(0));
    let state = header_state(
        &headers,
        tip.clone(),
        limit_sender.subscribe(),
        refused.clone(),
    );
    let sync = header_sync(&network, peers, state, 1);

    // Nothing starts the task's round again.
    let (_, restart) = watch::channel(());
    let task = tokio::spawn(sync.run(restart));

    ScriptedTask {
        limit_sender,
        tip,
        requests,
        refused,
        task,
    }
}

/// The height of the lookahead limit in [`at_the_limit`].
const SCRIPTED_LIMIT: usize = 1_500;

/// Starts the header task on a header chain that is at the lookahead limit, and waits until the
/// state has refused every answer of the first round.
///
/// Needs a paused clock.
async fn at_the_limit() -> ScriptedTask {
    let scripted = scripted_task(SCRIPTED_LIMIT, SCRIPTED_LIMIT);

    assert!(
        within(Duration::from_secs(60), || {
            scripted.refused.load(Ordering::SeqCst) >= HEADER_CALLS
        })
        .await,
        "the first round ends at the limit"
    );
    assert_eq!(scripted.requests.load(Ordering::SeqCst), HEADER_CALLS);
    assert_eq!(scripted.tip.load(Ordering::SeqCst), SCRIPTED_LIMIT);

    scripted
}

/// The state stores the headers that it had no room for soon after its lookahead limit has moved
/// up. Nothing else has to happen for that: the block chain can be at the header tip, where it
/// gets no further.
#[tokio::test(start_paused = true)]
async fn the_wait_at_the_limit_ends_when_the_limit_moves() {
    let _init_guard = zebra_test::init();

    let ScriptedTask {
        limit_sender,
        tip,
        requests,
        task,
        ..
    } = at_the_limit().await;

    // The limit stays where it is.
    tokio::time::sleep(3 * HEADER_LIMIT_RETRY_DELAY).await;
    assert_eq!(tip.load(Ordering::SeqCst), SCRIPTED_LIMIT);
    assert_eq!(
        requests.load(Ordering::SeqCst),
        HEADER_CALLS,
        "the task doesn't ask its peers while no header fits"
    );

    // The limit moves up.
    limit_sender.send_replace(SCRIPTED_LIMIT + 500);
    assert!(
        within(Duration::from_secs(60), || {
            tip.load(Ordering::SeqCst) > SCRIPTED_LIMIT
        })
        .await,
        "the task stores headers when the limit has moved"
    );

    task.abort();
}

/// While the lookahead limit stays where it is, the task doesn't ask its peers again and again.
/// But no wait of the task is without an end: it asks them when [`HEADER_LIMIT_WAIT`] has passed.
#[tokio::test(start_paused = true)]
async fn the_task_asks_again_slowly_while_the_limit_stays() {
    let _init_guard = zebra_test::init();

    let ScriptedTask {
        tip,
        requests,
        refused,
        task,
        ..
    } = at_the_limit().await;

    tokio::time::sleep(HEADER_LIMIT_WAIT - 2 * HEADER_LIMIT_RETRY_DELAY).await;
    assert_eq!(
        requests.load(Ordering::SeqCst),
        HEADER_CALLS,
        "the task doesn't ask its peers while no header fits"
    );
    assert!(
        refused.load(Ordering::SeqCst) > 2 * HEADER_CALLS,
        "the task sends the headers to the state again"
    );

    assert!(
        within(Duration::from_secs(60), || {
            requests.load(Ordering::SeqCst) > HEADER_CALLS
        })
        .await,
        "the wait at the limit ends without a change of the limit"
    );
    assert_eq!(tip.load(Ordering::SeqCst), SCRIPTED_LIMIT);

    task.abort();
}

/// The task keeps the headers of a response that the state had no room for, and the state stores
/// them when its lookahead limit has moved up. The task doesn't ask its peers for them again.
#[tokio::test(start_paused = true)]
async fn the_headers_that_did_not_fit_are_not_asked_for_again() {
    let _init_guard = zebra_test::init();

    // The peers have 200 more headers, and 100 of them fit.
    let ScriptedTask {
        limit_sender,
        tip,
        requests,
        task,
        ..
    } = scripted_task(1_800, 1_900);

    assert!(
        within(Duration::from_secs(60), || {
            tip.load(Ordering::SeqCst) == 1_900
        })
        .await,
        "the first round stores the headers that fit"
    );
    tokio::time::sleep(3 * HEADER_LIMIT_RETRY_DELAY).await;
    assert_eq!(
        requests.load(Ordering::SeqCst),
        HEADER_CALLS,
        "the task doesn't ask its peers while no header fits"
    );
    assert_eq!(tip.load(Ordering::SeqCst), 1_900);

    // All the headers fit. The state stores the rest of the first response, the second round
    // brings the last headers, and the third one brings nothing.
    limit_sender.send_replace(2_050);
    assert!(
        within(Duration::from_secs(60), || {
            requests.load(Ordering::SeqCst) >= 3 * HEADER_CALLS
        })
        .await,
        "the task asks for the headers above the first response"
    );
    assert_eq!(tip.load(Ordering::SeqCst), 2_000);
    tokio::time::sleep(2 * HEADER_LIMIT_RETRY_DELAY).await;
    assert_eq!(requests.load(Ordering::SeqCst), 3 * HEADER_CALLS);

    task.abort();
}

/// A round that stored all the headers that its peers had is followed by the next one at once,
/// also when less than a response fits below the lookahead limit. So the task finds out that it
/// has reached its peers' tip.
#[tokio::test(start_paused = true)]
async fn a_short_answer_is_followed_by_the_next_round() {
    let _init_guard = zebra_test::init();

    // The peers have 100 more headers, and 150 fit.
    let ScriptedTask {
        tip,
        requests,
        task,
        ..
    } = scripted_task(1_900, 2_050);

    assert!(
        within(Duration::from_secs(10), || {
            requests.load(Ordering::SeqCst) >= 2 * HEADER_CALLS
        })
        .await,
        "the next round follows the last headers"
    );
    assert_eq!(tip.load(Ordering::SeqCst), 2_000);

    task.abort();
}

/// A sync that follows the lookahead limit asks for each response of headers once, while the
/// block chain moves up block by block. It doesn't ask again every few blocks.
#[tokio::test(flavor = "multi_thread")]
async fn a_sync_at_the_limit_asks_for_each_response_once() {
    let _init_guard = zebra_test::init();

    // Half of the headers fit above the genesis block. The other half only fits as blocks are
    // committed.
    let limit = zs::MAX_BLOCK_REORG_HEIGHT + zs::MAX_HEADER_LOOKAHEAD;
    let blocks = block_chain(2 * limit);
    let headers: Vec<_> = blocks.iter().map(|block| block.header.clone()).collect();
    let hashes: Vec<_> = headers.iter().map(|header| header.hash()).collect();
    let tip = (Height(2 * limit), hashes[hashes.len() - 1]);
    let network = block_network(&blocks, &[0]);

    let mut state = state(&network).await;
    let commit = |block: Arc<Block>| {
        state
            .clone()
            .oneshot(zs::Request::CommitCheckpointVerifiedBlock(block.into()))
    };

    // A peer takes as long to answer as the state takes to commit two blocks, or a moment once
    // the block chain has stopped.
    let (committed_sender, committed) = watch::channel(0_u32);
    let requests = Arc::new(AtomicUsize::new(0));
    let peers = {
        let (headers, hashes) = (Arc::new(headers), Arc::new(hashes));
        let requests = requests.clone();
        tower::util::BoxCloneService::new(service_fn(move |request: zn::Request| {
            let (headers, hashes) = (headers.clone(), hashes.clone());
            let requests = requests.clone();
            let mut committed = committed.clone();
            async move {
                let zn::Request::FindHeaders { known_blocks, .. } = request else {
                    panic!("headers-first sync only sends FindHeaders");
                };
                requests.fetch_add(1, Ordering::SeqCst);

                let asked_at = *committed.borrow();
                let two_blocks = committed.wait_for(|height| *height >= asked_at + 2);
                let _ = tokio::time::timeout(Duration::from_millis(100), two_blocks).await;

                let known = known_blocks
                    .iter()
                    .find_map(|known| hashes.iter().position(|hash| hash == known))
                    .expect("the locator ends at the genesis block");
                Ok::<_, BoxError>(zn::Response::BlockHeaders(
                    headers[known + 1..]
                        .iter()
                        .take(super::MAX_HEADERS_PER_RESPONSE)
                        .map(|header| CountedHeader {
                            header: header.clone(),
                        })
                        .collect(),
                ))
            }
        }))
    };

    let sync = header_sync(&network, peers, state.clone(), 1);
    let (_, restart) = watch::channel(());
    let task = tokio::spawn(sync.run(restart));

    // The block chain moves up at a steady pace, until all the headers fit.
    let last_block = usize::try_from(limit).expect("the limit fits in a usize");
    for (block, height) in blocks[1..=last_block].iter().zip(1_u32..) {
        commit(block.clone())
            .await
            .expect("the synthetic blocks are valid checkpoint blocks");
        committed_sender.send_replace(height);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    tokio::time::timeout(Duration::from_secs(60), async {
        while header_tip(&mut state).await != Some(tip) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the header chain reaches the peer's tip");
    task.abort();

    // A few more rounds are fine. The last one finds no new headers.
    let asked = requests.load(Ordering::SeqCst);
    let responses = blocks.len().div_ceil(super::MAX_HEADERS_PER_RESPONSE);
    assert!(
        asked <= HEADER_CALLS * (responses + 8),
        "the task asked its peers {asked} times for {responses} responses of headers"
    );
}

/// Headers that find the state's queue full are sent again.
#[tokio::test(flavor = "multi_thread")]
async fn headers_are_sent_again_when_the_queue_is_full() {
    let _init_guard = zebra_test::init();

    let headers = chain(5, 0);
    let network = regtest(&headers, &[0]);
    let peers = honest_peers(headers.clone(), Arc::default(), Arc::default());
    let mut state = state(&network).await;

    let full = Arc::new(AtomicUsize::new(2));
    let real_state = state.clone();
    let busy_state = State::new(
        tower::util::BoxService::new(service_fn(move |request: zs::Request| {
            let is_refused = matches!(request, zs::Request::CommitHeaders(_))
                && full
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
                    .is_ok();
            let answer = real_state.clone().oneshot(request).boxed();
            async move {
                if is_refused {
                    return Err(zs::CommitHeadersError::QueueFull.into());
                }
                answer.await
            }
        })),
        1,
    );

    let mut sync = header_sync(&network, peers, busy_state, 1);
    assert_eq!(
        store_once(&mut sync).await.expect("the headers are valid"),
        5
    );
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(5), headers[5].hash()))
    );
}

/// The headers below a rejected one are stored, although a peer sends them
/// together.
#[tokio::test(flavor = "multi_thread")]
async fn the_headers_below_a_rejected_one_are_stored() {
    let _init_guard = zebra_test::init();

    let headers = chain(8, 0);
    let network = regtest(&headers, &[0]);
    let peers = honest_peers(headers.clone(), Arc::default(), Arc::default());
    let mut state = state(&network).await;
    state
        .clone()
        .oneshot(zs::Request::RejectHeader(headers[6].hash()))
        .await
        .expect("the header isn't final");

    let mut sync = header_sync(&network, peers, state.clone(), 1);
    for expected in [5, 0] {
        assert_eq!(
            store_once(&mut sync)
                .await
                .expect("a rejected header isn't an error"),
            expected
        );
        assert_eq!(
            header_tip(&mut state).await,
            Some((Height(5), headers[5].hash()))
        );
    }
}

/// One peer that doesn't answer, and one that has no more headers, don't hide
/// the headers of a third one.
#[tokio::test(flavor = "multi_thread")]
async fn a_round_uses_the_first_new_headers() {
    let _init_guard = zebra_test::init();

    let headers = chain(5, 0);
    let network = regtest(&headers, &[0]);
    let calls = Arc::new(AtomicUsize::new(0));
    let honest = honest_peers(headers.clone(), Arc::default(), Arc::default());
    let peers = tower::util::BoxCloneService::new(service_fn(move |request: zn::Request| {
        let calls = calls.clone();
        let honest = honest.clone();
        async move {
            match calls.fetch_add(1, Ordering::SeqCst) {
                0 => std::future::pending().await,
                1 => Ok(zn::Response::BlockHeaders(Vec::new())),
                _ => honest.oneshot(request).await,
            }
        }
    }));

    let mut state = state(&network).await;
    let mut sync = header_sync(&network, peers, state.clone(), 1);
    let stored = tokio::time::timeout(Duration::from_secs(4), store_once(&mut sync))
        .await
        .expect("the round doesn't wait for the first peer");
    assert_eq!(stored.expect("the headers are valid"), 5);
    assert_eq!(
        header_tip(&mut state).await,
        Some((Height(5), headers[5].hash()))
    );
}

/// A round is quiet when a peer answered, and no peer has a valid header that the header chain
/// follows.
#[tokio::test(flavor = "multi_thread")]
async fn a_round_without_news_is_quiet() {
    let _init_guard = zebra_test::init();

    let headers = chain(5, 0);
    let fork = fork_of(&headers, 3, 2, 1);
    let network = regtest(&headers, &[0]);
    let state = state(&network).await;

    // The same peer answers all calls, unless the call has this number.
    let peers = |other_call: usize, other: Option<Vec<Arc<block::Header>>>| {
        let calls = Arc::new(AtomicUsize::new(0));
        let honest = honest_peers(headers.clone(), Arc::default(), Arc::default());
        let other = other.map(|other| honest_peers(other, Arc::default(), Arc::default()));
        tower::util::BoxCloneService::new(service_fn(move |request: zn::Request| {
            let is_other = calls.fetch_add(1, Ordering::SeqCst) == other_call;
            let answer = match (&other, is_other) {
                (Some(other), true) => other.clone().oneshot(request).boxed(),
                (None, true) => async { Err("the peer doesn't answer".into()) }.boxed(),
                (_, false) => honest.clone().oneshot(request).boxed(),
            };
            answer
        }))
    };

    let mut sync = header_sync(&network, peers(9, None), state.clone(), 1);
    let round = sync.sync_once().await.expect("the headers are valid");
    assert_eq!(
        round,
        Round {
            stored: 5,
            ..Round::default()
        }
    );

    for (other, quiet) in [
        // A peer that is behind, and one that doesn't answer.
        (Some(headers[..3].to_vec()), true),
        (None, true),
        // Headers that don't connect to the node's chain.
        (Some(chain(5, 2)[3..].to_vec()), true),
        // A branch without more work isn't stored. A peer that is on it can't keep the node from
        // being close to the tip.
        (Some(fork), true),
    ] {
        let mut sync = header_sync(&network, peers(1, other), state.clone(), 1);
        let round = sync.sync_once().await.expect("a peer answers");
        assert_eq!(
            round,
            Round {
                quiet,
                ..Round::default()
            }
        );
    }
}
