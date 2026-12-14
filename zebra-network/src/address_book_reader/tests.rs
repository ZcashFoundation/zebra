//! Tests for the address book reader and its refresher task.

use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use chrono::{TimeDelta, Utc};
use futures::future::{self, join_all};
use tokio::{
    task::JoinHandle,
    time::{advance, timeout, Instant},
};
use tower::service_fn;
use tracing::Span;

use zebra_chain::{
    parameters::Network::Mainnet,
    serialization::{DateTime32, Duration32},
};

use crate::{
    address_book_updater::{AddressBookRequest, AddressBookResponse},
    constants::{
        CURRENT_NETWORK_PROTOCOL_VERSION, DEFAULT_MAX_CONNS_PER_IP, MAX_ADDRS_IN_ADDRESS_BOOK,
        MAX_PEER_ACTIVE_FOR_GOSSIP,
    },
    meta_addr::MetaAddr,
    protocol::types::PeerServices,
    AddressBook, BoxError, PeerSocketAddr,
};

use super::{AddressBookReader, AddressBookSnapshot, ReadError, MAX_SNAPSHOT_AGE, REFRESH_TIMEOUT};

/// The longest a test waits for a read, which is longer than [`REFRESH_TIMEOUT`].
const TEST_BOUND: Duration = Duration::from_secs(10);

/// The longest time a read that returns "at once" may take. With a paused clock, a read that
/// waits on a timer moves the clock by the whole timer.
const AT_ONCE: Duration = Duration::from_secs(1);

/// How long the test updater takes to answer with [`Answer::Slowly`].
const SLOW_ANSWER: Duration = Duration::from_millis(100);

/// The local listener of the test readers.
const LISTEN_ADDR: &str = "203.0.113.1:8233";

/// The user agent of the connected peers in [`test_entries`].
const USER_AGENT: &str = "/test peer:1.0.0/";

/// How the test updater answers a `FullBook` request.
#[derive(Clone, Copy, Debug)]
enum Answer {
    Entries,
    Slowly,
    Fail,
    Never,
}

/// Returns address book entries in several states: two that the gossip selection keeps, and
/// five that it leaves out.
fn test_entries() -> Vec<MetaAddr> {
    let addr = |addr: &str| -> PeerSocketAddr { addr.parse().expect("test addresses are valid") };
    let instant_now = std::time::Instant::now();
    let now = DateTime32::now();
    let stale = now
        .checked_sub(MAX_PEER_ACTIVE_FOR_GOSSIP)
        .and_then(|time| time.checked_sub(Duration32::from_hours(1)))
        .expect("the current time is more than 4 hours after the epoch");
    let connected = |address, is_inbound| {
        MetaAddr::new_connected(
            addr(address),
            &PeerServices::NODE_NETWORK,
            is_inbound,
            USER_AGENT.to_owned(),
            CURRENT_NETWORK_PROTOCOL_VERSION,
        )
        .into_new_meta_addr(instant_now, now)
    };
    let gossiped = |address, services, last_seen| {
        MetaAddr::new_gossiped_meta_addr(addr(address), services, last_seen)
    };

    vec![
        // Kept: a recently gossiped node, and an outbound peer.
        gossiped("198.51.100.1:8233", PeerServices::NODE_NETWORK, now),
        connected("[2001:db8::1]:8233", false),
        // Left out: an inbound entry, a failed peer with unknown services, a stale node, and a
        // peer that is not a node.
        connected("198.51.100.2:41234", true),
        MetaAddr::new_errored(addr("198.51.100.3:8233"), None).into_new_meta_addr(instant_now, now),
        gossiped("198.51.100.4:8233", PeerServices::NODE_NETWORK, stale),
        gossiped("198.51.100.5:8233", PeerServices::empty(), now),
        // Replaced by the local listener.
        gossiped(LISTEN_ADDR, PeerServices::NODE_NETWORK, stale),
    ]
}

/// Spawns a reader over a test updater that answers its `n`th request, counting from zero, as
/// `answer(n)` says.
///
/// Returns the reader, its refresher task, and the number of requests the updater received.
fn spawn_reader(
    answer: fn(usize) -> Answer,
) -> (AddressBookReader, JoinHandle<()>, Arc<AtomicUsize>) {
    let requests = Arc::new(AtomicUsize::new(0));
    let service_requests = requests.clone();

    let service = service_fn(move |request: AddressBookRequest| {
        assert!(matches!(request, AddressBookRequest::FullBook));
        let answer = answer(service_requests.fetch_add(1, Ordering::SeqCst));

        async move {
            match answer {
                Answer::Entries => Ok(AddressBookResponse::Peers(test_entries())),
                Answer::Slowly => {
                    tokio::time::sleep(SLOW_ANSWER).await;
                    Ok(AddressBookResponse::Peers(test_entries()))
                }
                Answer::Fail => Err(BoxError::from("the test updater failed")),
                Answer::Never => future::pending().await,
            }
        }
    });

    let listen_addr = LISTEN_ADDR.parse().expect("the test listener is valid");
    let (reader, refresher) = AddressBookReader::spawn(service, Mainnet, listen_addr);

    (reader, refresher, requests)
}

/// Reads a snapshot from `reader`, and returns the result and how long the read took.
async fn read(
    reader: &AddressBookReader,
) -> (Result<Arc<AddressBookSnapshot>, ReadError>, Duration) {
    let start = Instant::now();
    let result = timeout(TEST_BOUND, reader.full_book())
        .await
        .expect("reads wait at most REFRESH_TIMEOUT, which is shorter than TEST_BOUND")
        .map_err(|error| {
            error
                .downcast_ref::<ReadError>()
                .expect("full_book only returns ReadErrors")
                .clone()
        });

    (result, start.elapsed())
}

/// `gossiped` selects what `AddressBook::sanitized` selects from the same entries.
#[tokio::test]
async fn gossiped_matches_address_book_sanitized() {
    let _init_guard = zebra_test::init();

    let entries = test_entries();
    let listen_addr: SocketAddr = LISTEN_ADDR.parse().expect("the test listener is valid");
    let reader = AddressBookReader::from_entries(entries.clone(), Mainnet, listen_addr);
    let now = Utc::now();

    let mut gossiped = timeout(TEST_BOUND, reader.gossiped(now))
        .await
        .expect("reads wait at most REFRESH_TIMEOUT, which is shorter than TEST_BOUND")
        .expect("the test updater answers, and the current time fits in a DateTime32");
    let mut sanitized = AddressBook::new_with_addrs(
        listen_addr,
        &Mainnet,
        DEFAULT_MAX_CONNS_PER_IP,
        MAX_ADDRS_IN_ADDRESS_BOOK,
        Span::none(),
        entries,
    )
    .sanitized(now);

    gossiped.sort_unstable_by_key(|entry| entry.addr);
    sanitized.sort_unstable_by_key(|entry| entry.addr);
    assert_eq!(gossiped, sanitized);

    // The entries cover every rule of the selection. `PeerSocketAddr`'s `Display` redacts
    // addresses, so this formats the `SocketAddr`.
    let addrs: Vec<String> = gossiped
        .iter()
        .map(|entry| (*entry.addr).to_string())
        .collect();
    assert_eq!(
        addrs,
        ["198.51.100.1:8233", LISTEN_ADDR, "[2001:db8::1]:8233"]
    );
}

/// Concurrent reads in both modes cause one request, even when they ask while the refresher
/// waits for the updater. A fresh snapshot causes no request, and a stale one causes one more,
/// however many reads need it.
#[tokio::test(start_paused = true)]
async fn reads_cause_one_request_per_stale_snapshot() {
    let _init_guard = zebra_test::init();

    let (reader, _refresher, requests) = spawn_reader(|_| Answer::Slowly);

    // Nothing is read until the first call.
    advance(MAX_SNAPSHOT_AGE * 2).await;
    assert_eq!(requests.load(Ordering::SeqCst), 0);

    // Each read starts a millisecond after the previous one, and all of them start before the
    // updater answers. So reads queue another refresh after the refresher has sent its request,
    // and the refresher must skip it.
    assert!(Duration::from_millis(50) < SLOW_ANSWER);
    let reads = (0..50).map(|task| {
        let reader = reader.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(task)).await;
            if task % 2 == 0 {
                reader.full_book().await.map(|_| ())
            } else {
                reader.gossiped(Utc::now()).await.map(|_| ())
            }
        })
    });
    let results = timeout(TEST_BOUND, join_all(reads))
        .await
        .expect("reads wait at most REFRESH_TIMEOUT, which is shorter than TEST_BOUND");
    for result in results {
        result
            .expect("read tasks don't panic")
            .expect("the test updater answers with the test entries");
    }

    // Give the refresher time to skip the queued refresh.
    tokio::time::sleep(SLOW_ANSWER * 2).await;
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    advance(MAX_SNAPSHOT_AGE - Duration::from_secs(1)).await;
    read(&reader).await.0.expect("the snapshot is fresh");
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    advance(Duration::from_secs(2)).await;
    let results = timeout(TEST_BOUND, join_all((0..10).map(|_| reader.full_book())))
        .await
        .expect("reads wait at most REFRESH_TIMEOUT, which is shorter than TEST_BOUND");
    for result in results {
        result.expect("the test updater answers with the test entries");
    }
    assert_eq!(requests.load(Ordering::SeqCst), 2);
}

/// A failed refresh answers every waiting read at once, and the next read tries again.
#[tokio::test(start_paused = true)]
async fn failed_refresh_answers_waiting_reads_at_once() {
    let _init_guard = zebra_test::init();

    let (reader, _refresher, requests) = spawn_reader(|request| {
        if request == 0 {
            Answer::Fail
        } else {
            Answer::Entries
        }
    });

    let start = Instant::now();
    let results = timeout(TEST_BOUND, join_all((0..10).map(|_| reader.full_book())))
        .await
        .expect("reads wait at most REFRESH_TIMEOUT, which is shorter than TEST_BOUND");
    assert!(
        start.elapsed() < AT_ONCE,
        "reads took {:?}",
        start.elapsed()
    );
    for result in results {
        let error = result.expect_err("the first request fails");
        assert!(
            matches!(
                error.downcast_ref::<ReadError>(),
                Some(ReadError::Failed(_))
            ),
            "{error:?}"
        );
    }
    assert_eq!(requests.load(Ordering::SeqCst), 1);

    // The next read sends a new request, without waiting for the snapshot age.
    read(&reader).await.0.expect("the second request succeeds");
    assert_eq!(requests.load(Ordering::SeqCst), 2);
}

/// A read waits at most `REFRESH_TIMEOUT` for an updater that never answers.
#[tokio::test(start_paused = true)]
async fn stuck_refresh_times_out() {
    let _init_guard = zebra_test::init();

    let (reader, _refresher, requests) = spawn_reader(|_| Answer::Never);

    let (result, elapsed) = read(&reader).await;
    assert_eq!(
        result.expect_err("the updater never answers"),
        ReadError::TimedOut
    );
    assert!(
        elapsed >= REFRESH_TIMEOUT && elapsed < REFRESH_TIMEOUT + AT_ONCE,
        "the read took {elapsed:?}",
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

/// The refresher keeps running while any reader is left, and returns when every reader has been
/// dropped.
#[tokio::test(start_paused = true)]
async fn dropping_every_reader_stops_the_refresher() {
    let _init_guard = zebra_test::init();

    let (reader, refresher, _requests) = spawn_reader(|_| Answer::Entries);
    let reader_clone = reader.clone();
    drop(reader);

    read(&reader_clone)
        .await
        .0
        .expect("a clone keeps the refresher running");
    assert!(!refresher.is_finished());

    drop(reader_clone);
    timeout(TEST_BOUND, refresher)
        .await
        .expect("the refresher returns when every reader has been dropped")
        .expect("the refresher returns without panicking");
}

/// A snapshot converts monotonic times to wall clock times with the clocks it sampled together.
#[test]
fn snapshot_converts_monotonic_times() {
    let snapshot = AddressBookSnapshot::new(Vec::new());
    let (instant, wall) = snapshot.taken_at;
    let ten_seconds = Duration::from_secs(10);
    let before = instant
        .checked_sub(ten_seconds)
        .expect("the monotonic clock started more than 10 seconds ago");

    assert_eq!(snapshot.wall_time(before), wall - TimeDelta::seconds(10));
    assert_eq!(snapshot.wall_time(instant + ten_seconds), wall);
}

/// The `Debug` output of readers and snapshots has counts, but no peer addresses or user agents.
#[tokio::test]
async fn debug_output_has_no_addresses() {
    let _init_guard = zebra_test::init();

    let entries = test_entries();
    let listen_addr: SocketAddr = LISTEN_ADDR.parse().expect("the test listener is valid");
    let reader = AddressBookReader::from_entries(entries.clone(), Mainnet, listen_addr);
    let snapshot = read(&reader).await.0.expect("the test updater answers");

    for debug in [format!("{reader:?}"), format!("{snapshot:?}")] {
        assert!(
            debug.contains(&format!("entries: {}", entries.len())),
            "{debug}"
        );
        assert!(!debug.contains(USER_AGENT), "{debug}");
        // The reader prints the local listener, which is this node's own address.
        for entry in entries
            .iter()
            .filter(|entry| entry.addr != PeerSocketAddr::from(listen_addr))
        {
            let ip = entry.addr.ip().to_string();
            assert!(!debug.contains(&ip), "{debug} contains {ip}");
        }
    }
}
