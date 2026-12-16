//! Fixed test vectors for candidate peer selection.

use std::{
    net::{IpAddr, SocketAddr},
    str::FromStr,
    time::Duration as StdDuration,
};

use chrono::{DateTime, Duration, Utc};
use tokio::time::{self, Instant};
use tower::{buffer::Buffer, util::BoxService};
use tracing::Span;

use zebra_chain::{parameters::Network::*, serialization::DateTime32};
use zebra_test::mock_service::{MockService, PanicAssertion};

use crate::{
    address_book_updater::{
        AddressBookRequest, AddressBookResponse, AddressBookUpdater, MIN_CHANNEL_SIZE,
    },
    constants::{
        DEFAULT_MAX_CONNS_PER_IP, GET_ADDR_FANOUT, GOSSIPED_ADDRS_PER_REQUEST,
        MIN_PEER_GET_ADDR_INTERVAL,
    },
    types::{MetaAddr, PeerServices},
    AddressBook, Request, Response,
};

use super::super::{crawl::validate_addrs, crawl_once, crawler_services};

/// Test that offset is applied when all addresses have `last_seen` times in the future.
#[test]
fn offsets_last_seen_times_in_the_future() {
    let last_seen_limit = DateTime32::now();
    let last_seen_limit_chrono = last_seen_limit.to_chrono();

    let input_peers = mock_gossiped_peers(vec![
        last_seen_limit_chrono + Duration::minutes(30),
        last_seen_limit_chrono + Duration::minutes(15),
        last_seen_limit_chrono + Duration::minutes(45),
    ]);

    let validated_peers: Vec<_> = validate_addrs(input_peers, last_seen_limit).collect();

    let expected_offset = Duration::minutes(45);
    let expected_peers = mock_gossiped_peers(vec![
        last_seen_limit_chrono + Duration::minutes(30) - expected_offset,
        last_seen_limit_chrono + Duration::minutes(15) - expected_offset,
        last_seen_limit_chrono + Duration::minutes(45) - expected_offset,
    ]);

    assert_eq!(validated_peers, expected_peers);
}

/// Test that offset is not applied if all addresses have `last_seen` times that are in the past.
#[test]
fn doesnt_offset_last_seen_times_in_the_past() {
    let last_seen_limit = DateTime32::now();
    let last_seen_limit_chrono = last_seen_limit.to_chrono();

    let input_peers = mock_gossiped_peers(vec![
        last_seen_limit_chrono - Duration::minutes(30),
        last_seen_limit_chrono - Duration::minutes(45),
        last_seen_limit_chrono - Duration::days(1),
    ]);

    let validated_peers: Vec<_> = validate_addrs(input_peers.clone(), last_seen_limit).collect();

    let expected_peers = input_peers;

    assert_eq!(validated_peers, expected_peers);
}

/// Test that offset is applied to all the addresses if at least one has a `last_seen` time in the
/// future.
///
/// Times that are in the past should be changed as well.
#[test]
fn offsets_all_last_seen_times_if_one_is_in_the_future() {
    let last_seen_limit = DateTime32::now();
    let last_seen_limit_chrono = last_seen_limit.to_chrono();

    let input_peers = mock_gossiped_peers(vec![
        last_seen_limit_chrono + Duration::minutes(55),
        last_seen_limit_chrono - Duration::days(3),
        last_seen_limit_chrono - Duration::hours(2),
    ]);

    let validated_peers: Vec<_> = validate_addrs(input_peers, last_seen_limit).collect();

    let expected_offset = Duration::minutes(55);
    let expected_peers = mock_gossiped_peers(vec![
        last_seen_limit_chrono + Duration::minutes(55) - expected_offset,
        last_seen_limit_chrono - Duration::days(3) - expected_offset,
        last_seen_limit_chrono - Duration::hours(2) - expected_offset,
    ]);

    assert_eq!(validated_peers, expected_peers);
}

/// Test that offset is not applied if the most recent `last_seen` time is equal to the limit.
#[test]
fn doesnt_offsets_if_most_recent_last_seen_times_is_exactly_the_limit() {
    let last_seen_limit = DateTime32::now();
    let last_seen_limit_chrono = last_seen_limit.to_chrono();

    let input_peers = mock_gossiped_peers(vec![
        last_seen_limit_chrono,
        last_seen_limit_chrono - Duration::minutes(3),
        last_seen_limit_chrono - Duration::hours(1),
    ]);

    let validated_peers: Vec<_> = validate_addrs(input_peers.clone(), last_seen_limit).collect();

    let expected_peers = input_peers;

    assert_eq!(validated_peers, expected_peers);
}

/// Rejects all addresses if underflow occurs when applying the offset.
#[test]
fn rejects_all_addresses_if_applying_offset_causes_an_underflow() {
    let last_seen_limit = DateTime32::now();

    let input_peers = mock_gossiped_peers(vec![
        DateTime32::from(u32::MIN).to_chrono(),
        last_seen_limit.to_chrono(),
        DateTime32::from(u32::MAX).to_chrono(),
    ]);

    let mut validated_peers = validate_addrs(input_peers, last_seen_limit);

    assert!(validated_peers.next().is_none());
}

/// Test that crawls are rate limited.
#[test]
fn candidate_set_updates_are_rate_limited() {
    // Run the test for enough time for `update` to actually run three times
    const INTERVALS_TO_RUN: u32 = 3;
    // How many times should `update` be called in each rate limit interval
    const POLL_FREQUENCY_FACTOR: u32 = 3;

    let (runtime, _init_guard) = zebra_test::init_async();
    let _guard = runtime.enter();

    let address_book = AddressBook::new(
        SocketAddr::from_str("0.0.0.0:0").unwrap(),
        &Mainnet,
        DEFAULT_MAX_CONNS_PER_IP,
        Span::none(),
    );
    let mut peer_service = MockService::build().for_unit_tests();
    let (
        _address_book,
        _bans_receiver,
        _change_sender,
        address_book_service,
        _address_metrics,
        _updater_guard,
    ) = AddressBookUpdater::spawn_with_address_book(address_book, MIN_CHANNEL_SIZE);
    let (_next_peer_service, mut crawl_service) =
        crawler_services(address_book_service, peer_service.clone());

    runtime.block_on(async move {
        time::pause();

        let time_limit = Instant::now()
            + INTERVALS_TO_RUN * MIN_PEER_GET_ADDR_INTERVAL
            + StdDuration::from_secs(1);
        let mut next_allowed_request_time = Instant::now();

        while Instant::now() <= time_limit {
            crawl_once(&mut crawl_service, None)
                .await
                .expect("crawls should not fail");

            if Instant::now() >= next_allowed_request_time {
                verify_fanned_out_requests(&mut peer_service).await;

                next_allowed_request_time = Instant::now() + MIN_PEER_GET_ADDR_INTERVAL;
            } else {
                peer_service.expect_no_requests().await;
            }

            time::advance(MIN_PEER_GET_ADDR_INTERVAL / POLL_FREQUENCY_FACTOR).await;
        }
    });
}

/// Test that a large gossiped batch reaches the address book in bounded chunks (#11618).
#[test]
fn gossiped_addresses_are_sent_to_the_address_book_in_chunks() {
    let (runtime, _init_guard) = zebra_test::init_async();
    let _guard = runtime.enter();

    let mut peer_service = MockService::build().for_unit_tests();
    let mut address_book_service = MockService::build().for_unit_tests();
    let (_next_peer_service, mut crawl_service) = crawler_services(
        Buffer::new(
            BoxService::new(address_book_service.clone()),
            MIN_CHANNEL_SIZE,
        ),
        peer_service.clone(),
    );

    runtime.block_on(async move {
        let addr_count = 2 * GOSSIPED_ADDRS_PER_REQUEST + GOSSIPED_ADDRS_PER_REQUEST / 2;
        let addrs = (1..=u32::try_from(addr_count).expect("a few hundred addresses fit in u32"))
            .map(|index| {
                MetaAddr::new_gossiped_meta_addr(
                    SocketAddr::new(IpAddr::from(index.to_be_bytes()), 8233).into(),
                    PeerServices::NODE_NETWORK,
                    DateTime32::now(),
                )
            })
            .collect();

        let crawl = tokio::spawn(async move { crawl_once(&mut crawl_service, Some(1)).await });

        peer_service
            .expect_request(Request::Peers)
            .await
            .respond(Response::Peers(addrs));

        let mut chunk_sizes = Vec::new();
        while chunk_sizes.iter().sum::<usize>() < addr_count {
            let request = address_book_service
                .try_next_request()
                .await
                .expect("expected an address book request");
            let AddressBookRequest::ExtendGossiped(changes) = request.request() else {
                panic!("expected `ExtendGossiped`, got: {:?}", request.request());
            };
            chunk_sizes.push(changes.len());
            request.respond(AddressBookResponse::Extended);
        }

        crawl
            .await
            .expect("crawl task should not panic")
            .expect("crawls should not fail");

        assert_eq!(
            chunk_sizes,
            [
                GOSSIPED_ADDRS_PER_REQUEST,
                GOSSIPED_ADDRS_PER_REQUEST,
                GOSSIPED_ADDRS_PER_REQUEST / 2
            ],
        );
    });
}

/// Test that a crawl after an initial crawl is rate limited.
#[test]
fn candidate_set_update_after_update_initial_is_rate_limited() {
    let (runtime, _init_guard) = zebra_test::init_async();
    let _guard = runtime.enter();

    let address_book = AddressBook::new(
        SocketAddr::from_str("0.0.0.0:0").unwrap(),
        &Mainnet,
        DEFAULT_MAX_CONNS_PER_IP,
        Span::none(),
    );
    let mut peer_service = MockService::build().for_unit_tests();
    let (
        _address_book,
        _bans_receiver,
        _change_sender,
        address_book_service,
        _address_metrics,
        _updater_guard,
    ) = AddressBookUpdater::spawn_with_address_book(address_book, MIN_CHANNEL_SIZE);
    let (_next_peer_service, mut crawl_service) =
        crawler_services(address_book_service, peer_service.clone());

    runtime.block_on(async move {
        time::pause();

        // Crawl with an initial fanout limit first
        crawl_once(&mut crawl_service, Some(GET_ADDR_FANOUT))
            .await
            .expect("crawls should not fail");

        verify_fanned_out_requests(&mut peer_service).await;

        // The following two crawls should be skipped
        crawl_once(&mut crawl_service, None)
            .await
            .expect("crawls should not fail");
        time::advance(MIN_PEER_GET_ADDR_INTERVAL / 2).await;
        crawl_once(&mut crawl_service, None)
            .await
            .expect("crawls should not fail");

        peer_service.expect_no_requests().await;

        // After waiting for at least the minimum interval the crawl should run
        time::advance(MIN_PEER_GET_ADDR_INTERVAL).await;
        crawl_once(&mut crawl_service, None)
            .await
            .expect("crawls should not fail");

        verify_fanned_out_requests(&mut peer_service).await;
    });
}

// Utility functions

/// Create a mock list of gossiped [`MetaAddr`]s with the specified `last_seen_times`.
///
/// The IP address and port of the generated ports should not matter for the test.
fn mock_gossiped_peers(last_seen_times: impl IntoIterator<Item = DateTime<Utc>>) -> Vec<MetaAddr> {
    last_seen_times
        .into_iter()
        .enumerate()
        .map(|(index, last_seen_chrono)| {
            let last_seen = last_seen_chrono
                .try_into()
                .expect("`last_seen` time doesn't fit in a `DateTime32`");

            MetaAddr::new_gossiped_meta_addr(
                SocketAddr::new(IpAddr::from([192, 168, 1, index as u8]), 20_000).into(),
                PeerServices::NODE_NETWORK,
                last_seen,
            )
        })
        .collect()
}

/// Verify that a batch of fanned out requests are sent by the candidate set.
///
/// # Panics
///
/// This will panic (causing the test to fail) if more or less requests are received than the
/// expected [`GET_ADDR_FANOUT`] amount.
async fn verify_fanned_out_requests(
    peer_service: &mut MockService<Request, Response, PanicAssertion>,
) {
    for _ in 0..GET_ADDR_FANOUT {
        peer_service
            .expect_request_that(|request| matches!(request, Request::Peers))
            .await
            .respond(Response::Peers(vec![]));
    }

    peer_service.expect_no_requests().await;
}

/// Candidate selection with `min_version` (such as Mainnet NU8 `170_210`) must drain ready
/// `priority_addrs` first — eligible or untried priority seeds ahead of priority seeds that
/// previously recorded `< min_version` before upgrading in place — so general `Failed`
/// unversioned gossiped peers cannot starve initial/seed recovery peers, and within general
/// `AddressBook` candidates must keep obsolete-version peers last behind untried and unversioned
/// failed peers.
#[tokio::test]
async fn next_reconnect_peer_with_min_version_prioritizes_initial_peers_and_deprioritizes_obsolete_gossip(
) {
    use std::sync::Arc;

    use crate::{
        constants::MIN_PEER_RECONNECTION_DELAY,
        peer_set::candidate_set::next_reconnect_peer_with_priority, PeerSocketAddr, Version,
    };

    let _init_guard = zebra_test::init();
    time::pause();

    let nu8_min = Version(170_210);
    let pre_nu8 = Version(170_190);
    let untried_seed: PeerSocketAddr = "198.51.100.10:8233".parse().unwrap();
    let upgraded_in_place_seed: PeerSocketAddr = "198.51.100.11:8233".parse().unwrap();
    let untried_gossiped: PeerSocketAddr = "198.51.100.12:8233".parse().unwrap();
    let failed_unversioned_gossiped: PeerSocketAddr = "198.51.100.13:8233".parse().unwrap();
    let failed_obsolete_gossiped: PeerSocketAddr = "198.51.100.14:8233".parse().unwrap();

    let stale_instant = std::time::Instant::now() - MIN_PEER_RECONNECTION_DELAY * 2;
    let stale_chrono = chrono::Utc::now()
        - chrono::Duration::from_std(MIN_PEER_RECONNECTION_DELAY * 2)
            .expect("constant fits in chrono::Duration");
    let stale_time = DateTime32::now()
        .checked_sub(zebra_chain::serialization::Duration32::from_seconds(300))
        .expect("timestamp is after epoch");

    let untried_seed_entry =
        MetaAddr::new_initial_peer(untried_seed).into_new_meta_addr(stale_instant, stale_time);

    let mut upgraded_in_place_seed_entry = MetaAddr::new_connected(
        upgraded_in_place_seed,
        &PeerServices::NODE_NETWORK,
        false,
        "/pre-nu8-seed/".to_string(),
        pre_nu8,
    )
    .into_new_meta_addr(stale_instant, stale_time);
    upgraded_in_place_seed_entry.set_last_response(stale_time);

    let untried_gossiped_entry =
        MetaAddr::new_gossiped_meta_addr(untried_gossiped, PeerServices::NODE_NETWORK, stale_time);

    let failed_unversioned_entry = MetaAddr::new_errored(failed_unversioned_gossiped, None)
        .apply_to_meta_addr(
            MetaAddr::new_gossiped_meta_addr(
                failed_unversioned_gossiped,
                PeerServices::NODE_NETWORK,
                stale_time,
            ),
            stale_instant,
            stale_chrono,
        )
        .expect("transport failure applies to gossiped peer");
    assert_eq!(failed_unversioned_entry.negotiated_version(), None);

    let mut failed_obsolete_entry = MetaAddr::new_errored(failed_obsolete_gossiped, None)
        .apply_to_meta_addr(
            MetaAddr::new_gossiped_meta_addr(
                failed_obsolete_gossiped,
                PeerServices::NODE_NETWORK,
                stale_time,
            ),
            stale_instant,
            stale_chrono,
        )
        .expect("obsolete-version failure applies to gossiped peer");
    failed_obsolete_entry.set_negotiated_version(pre_nu8);

    let address_book = AddressBook::new_with_addrs(
        SocketAddr::from_str("0.0.0.0:0").unwrap(),
        &Mainnet,
        DEFAULT_MAX_CONNS_PER_IP,
        10,
        Span::none(),
        [
            untried_seed_entry,
            upgraded_in_place_seed_entry,
            untried_gossiped_entry,
            failed_unversioned_entry,
            failed_obsolete_entry,
        ],
    );

    let peer_service = MockService::build().for_unit_tests();
    let (
        _address_book,
        _bans_receiver,
        _change_sender,
        address_book_service,
        _address_metrics,
        _updater_guard,
    ) = AddressBookUpdater::spawn_with_address_book(address_book, MIN_CHANNEL_SIZE);
    let (mut next_peer_service, _crawl_service) =
        crawler_services(address_book_service, peer_service);

    let priority_addrs: Arc<std::collections::HashSet<PeerSocketAddr>> =
        Arc::new([untried_seed, upgraded_in_place_seed].into_iter().collect());

    let mut selected = Vec::new();
    for step in 0..5 {
        if step > 0 {
            time::advance(crate::constants::MIN_OUTBOUND_PEER_CONNECTION_INTERVAL).await;
        }
        let next = next_reconnect_peer_with_priority(
            &mut next_peer_service,
            priority_addrs.clone(),
            Some(nu8_min),
        )
        .await
        .expect("expected a ready candidate at each step");
        selected.push(next.addr());
    }

    assert_eq!(
        selected,
        vec![
            untried_seed,
            upgraded_in_place_seed,
            untried_gossiped,
            failed_unversioned_gossiped,
            failed_obsolete_gossiped,
        ],
    );
}
