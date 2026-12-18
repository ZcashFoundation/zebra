//! Regression checkpoints for inventory failure eligibility, attribution, and wakeups.

use std::{collections::HashSet, future::Future, sync::Arc, task::Context};

use futures::{channel::mpsc, SinkExt};
use zebra_chain::serialization::SerializationError;
use zebra_test::mock_service::{MockService, PanicAssertion};

use crate::{
    constants::REQUEST_TIMEOUT,
    peer::{register_inventory_status, Connection, ErrorSlot},
    peer_set::{
        inventory_registry::{RepeatRequests, MAX_INV_PER_MAP},
        ActiveConnectionCounter,
    },
    protocol::{external::Message, internal::InventoryResponse},
};

use super::*;

/// A real block and matching download request, so successful routing also completes the download.
fn block_download() -> (Request, InventoryHash, Response) {
    let block: block::Block = zebra_test::vectors::BLOCK_MAINNET_10_BYTES
        .zcash_deserialize_into()
        .expect("the historical block vector is valid");
    let hash = block::Hash::from(&block);
    (
        Request::BlocksByHash(iter::once(hash).collect()),
        InventoryHash::Block(hash),
        Response::Blocks(vec![InventoryResponse::Available((Arc::new(block), None))]),
    )
}

/// Complete an already dispatched download through the real client response channel.
async fn finish_download(
    handle: &mut ClientTestHarness,
    request: Request,
    response: Response,
    response_fut: impl Future<Output = Result<Response, BoxError>>,
) {
    let client_request = handle
        .try_to_receive_outbound_client_request()
        .request()
        .expect("the eligible peer must receive the download before its queue deadline");
    assert_eq!(client_request.request, request);
    client_request
        .tx
        .send(Ok(response.clone()))
        .expect("the download is still waiting for its response");
    assert_eq!(
        timeout(INVENTORY_BUSY_PEER_WAIT_TIMEOUT, response_fut)
            .await
            .expect("a dispatched download must not hang")
            .expect("the peer returned the requested block"),
        response,
    );
}

/// A compact discovery answer cannot let duplicate finds get ahead of its admitted download.
#[tokio::test]
async fn compact_find_response_releases_the_sole_peer_for_a_buffered_download() {
    let _init_guard = zebra_test::init();
    let (mut peer_set, mut inventory_sender, addrs, mut handles, _tip) =
        peer_set_with_services(&[PeerServices::NODE_NETWORK]);
    let (_, inventory, response) = block_download();
    let InventoryHash::Block(hash) = inventory else {
        unreachable!("the fixture contains block inventory");
    };
    peer_set.ready().await.unwrap();
    let find_request = Request::FindBlocks {
        known_blocks: vec![block::Hash([1; 32])],
        stop: None,
    };
    let download_request = Request::BlockDownload {
        hash,
        advertiser: Some(addrs[0]),
    };
    let (network, _poll_task) = peer_set.into_buffer(16);
    let mut first = Box::pin(network.clone().oneshot(find_request.clone()));
    assert!(futures::poll!(first.as_mut()).is_pending());
    let initial = timeout(Duration::from_millis(250), async {
        loop {
            if let Some(request) = handles[0]
                .try_to_receive_outbound_client_request()
                .request()
            {
                break request;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the first find reaches the peer");
    assert_eq!(initial.request, find_request);

    let mut others = Vec::new();
    for _ in 0..2 {
        let mut pending = Box::pin(network.clone().oneshot(find_request.clone()));
        assert!(futures::poll!(pending.as_mut()).is_pending());
        others.push(pending);
    }
    let mut download = Box::pin(network.clone().oneshot(download_request.clone()));
    assert!(futures::poll!(download.as_mut()).is_pending());
    send_inventory(
        &mut inventory_sender,
        InventoryStatus::new_available(inventory, addrs[0]),
    );
    initial
        .tx
        .send(Ok(Response::BlockHashes(vec![hash])))
        .unwrap();
    assert_eq!(first.await.unwrap(), Response::BlockHashes(vec![hash]));

    let next = timeout(Duration::from_millis(250), async {
        loop {
            if let Some(request) = handles[0]
                .try_to_receive_outbound_client_request()
                .request()
            {
                break request;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the admitted download must not need a later inventory message");
    assert_eq!(next.request, download_request);
    next.tx.send(Ok(response.clone())).unwrap();
    assert_eq!(download.await.unwrap(), response);

    for find in others {
        let request = timeout(Duration::from_millis(250), async {
            loop {
                if let Some(request) = handles[0]
                    .try_to_receive_outbound_client_request()
                    .request()
                {
                    break request;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("discovery continues after the download");
        assert_eq!(request.request, find_request);
        request.tx.send(Ok(Response::BlockHashes(vec![]))).unwrap();
        assert_eq!(find.await.unwrap(), Response::BlockHashes(vec![]));
    }
}

/// Different peers can answer discovery concurrently; only duplicate finds on one peer wait.
#[tokio::test]
async fn finds_still_fan_out_to_distinct_peers() {
    let _init_guard = zebra_test::init();
    let (peer_set, _guard, _, mut handles, _tip) =
        peer_set_with_services(&[PeerServices::NODE_NETWORK; 2]);
    let (network, _poll_task) = peer_set.into_buffer(16);
    let find = Request::FindBlocks {
        known_blocks: vec![block::Hash([1; 32])],
        stop: None,
    };
    let mut first = Box::pin(network.clone().oneshot(find.clone()));
    assert!(futures::poll!(first.as_mut()).is_pending());
    let mut second = Box::pin(network.clone().oneshot(find.clone()));
    assert!(futures::poll!(second.as_mut()).is_pending());

    for (index, handle) in handles.iter_mut().enumerate() {
        let request = timeout(Duration::from_millis(250), async {
            loop {
                if let Some(request) = handle.try_to_receive_outbound_client_request().request() {
                    break request;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("each independent peer receives a find");
        assert_eq!(request.request, find);
        let hash = block::Hash(
            [u8::try_from(index + 2).expect("two mock peer indexes fit in a byte"); 32],
        );
        request
            .tx
            .send(Ok(Response::BlockHashes(vec![hash])))
            .unwrap();
    }
    let (first, second) = tokio::join!(first, second);
    let mut answers = HashSet::new();
    for result in [first, second] {
        let Response::BlockHashes(hashes) = result.unwrap() else {
            panic!("find requests return block hashes");
        };
        assert_eq!(hashes.len(), 1);
        answers.insert(hashes[0]);
    }
    assert_eq!(
        answers,
        HashSet::from([block::Hash([2; 32]), block::Hash([3; 32])]),
    );
}

/// Cancellation and timeout release find ownership without scoring a live connection.
#[tokio::test]
async fn canceled_find_releases_connection_ownership() {
    let _init_guard = zebra_test::init();
    for timeout_first in [false, true] {
        let (mut peer_set, _guard, addrs, _handles, _tip) =
            peer_set_with_services(&[PeerServices::NODE_NETWORK]);
        let request = Request::FindBlocks {
            known_blocks: vec![block::Hash([1; 32])],
            stop: None,
        };
        let mut find = peer_set.ready().await.unwrap().call(request);
        assert!(peer_set.find_in_flight.contains_key(&addrs[0]));
        if timeout_first {
            assert!(
                timeout(Duration::from_millis(10), &mut find).await.is_err(),
                "an unanswered find reaches its caller's deadline"
            );
        }
        drop(find);
        let waker = futures::task::noop_waker();
        peer_set.drain_stall_events(&mut Context::from_waker(&waker));
        assert!(!peer_set.find_in_flight.contains_key(&addrs[0]));
    }
}

/// A late completion from a disconnected peer cannot clear its replacement's find marker.
#[tokio::test]
async fn old_find_completion_does_not_release_replacement() {
    let _init_guard = zebra_test::init();
    let (mut peer_set, _guard, addrs, _handles, _tip) =
        peer_set_with_services(&[PeerServices::NODE_NETWORK]);
    let find = peer_set.ready().await.unwrap().call(Request::FindBlocks {
        known_blocks: vec![block::Hash([1; 32])],
        stop: None,
    });
    let addr = addrs[0];
    let old = peer_set.find_in_flight[&addr].clone();
    peer_set.remove(&addr);
    let replacement = Arc::new((*old).clone());
    peer_set
        .find_peer_queue
        .push_back((addr, replacement.clone()));
    peer_set.find_in_flight.insert(addr, replacement.clone());
    drop(find);
    let waker = futures::task::noop_waker();
    peer_set.drain_stall_events(&mut Context::from_waker(&waker));
    assert!(Arc::ptr_eq(&peer_set.find_in_flight[&addr], &replacement));
}

/// Revoking a connection outside `remove` releases its find marker on late completion.
#[tokio::test]
async fn revoked_find_completion_releases_marker_without_scoring() {
    let _init_guard = zebra_test::init();
    let (mut peer_set, _guard, addrs, mut handles, _tip) =
        peer_set_with_services(&[PeerServices::NODE_NETWORK]);
    let (bans_tx, bans_rx) = tokio::sync::watch::channel(crate::BanList::default());
    peer_set.bans_receiver = bans_rx;
    let addr = addrs[0];
    let find = peer_set.ready().await.unwrap().call(Request::FindBlocks {
        known_blocks: vec![block::Hash([1; 32])],
        stop: None,
    });
    let request = handles[0]
        .try_to_receive_outbound_client_request()
        .request()
        .expect("find reached the connection");
    let connection = peer_set.find_in_flight[&addr].clone();

    bans_tx.send_modify(|bans| bans.ban(addr.ip()));
    peer_set.disconnect_from_ineligible_peers();
    assert!(!peer_set.is_current_connection(addr, &connection));
    assert!(peer_set.find_in_flight.contains_key(&addr));

    request
        .tx
        .send(Err(PeerError::ConnectionReceiveTimeout.into()))
        .expect("the old find still awaits its response");
    assert!(find.await.is_err());
    let waker = futures::task::noop_waker();
    peer_set.drain_stall_events(&mut Context::from_waker(&waker));
    assert!(!peer_set.find_in_flight.contains_key(&addr));
    assert!(!peer_set.find_response_stalls.record_stall(addr));
    assert!(
        !peer_set.find_response_stalls.record_stall(addr),
        "a revoked connection must not contribute a stall to this address",
    );
}

/// Queued discovery resumes when an advertised-block reservation expires, even with Buffer traffic.
#[tokio::test]
async fn queued_find_progresses_with_idle_and_busy_buffers() {
    let _init_guard = zebra_test::init();
    for buffered_count in [0, 4] {
        let (peer_set, mut inventory_sender, addrs, mut handles, _tip) =
            peer_set_with_services(&[PeerServices::NODE_NETWORK]);
        let (network, _poll_task) = peer_set.into_buffer(16);
        let request = Request::FindBlocks {
            known_blocks: vec![block::Hash([1; 32])],
            stop: None,
        };
        let mut first = Box::pin(network.clone().oneshot(request.clone()));
        assert!(futures::poll!(first.as_mut()).is_pending());
        let initial = timeout(Duration::from_millis(250), async {
            loop {
                if let Some(request) = handles[0]
                    .try_to_receive_outbound_client_request()
                    .request()
                {
                    break request;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the first find reaches the peer");
        let mut next_find = Box::pin(network.clone().oneshot(request.clone()));
        assert!(futures::poll!(next_find.as_mut()).is_pending());
        tokio::task::yield_now().await;
        assert!(
            handles[0]
                .try_to_receive_outbound_client_request()
                .request()
                .is_none(),
            "duplicate finds cannot take the peer before its first response",
        );
        let mut buffered = Vec::new();
        for _ in 0..buffered_count {
            let mut call = Box::pin(network.clone().oneshot(Request::Peers));
            assert!(futures::poll!(call.as_mut()).is_pending());
            buffered.push(call);
        }
        let advertised_hash = block::Hash([2; 32]);
        send_inventory(
            &mut inventory_sender,
            InventoryStatus::new_available(InventoryHash::Block(advertised_hash), addrs[0]),
        );
        initial
            .tx
            .send(Ok(Response::BlockHashes(vec![advertised_hash])))
            .unwrap();
        assert_eq!(
            first.await.unwrap(),
            Response::BlockHashes(vec![block::Hash([2; 32])])
        );
        let mut found = false;
        for _ in 0..=buffered_count {
            let next = timeout(Duration::from_millis(250), async {
                loop {
                    if let Some(request) = handles[0]
                        .try_to_receive_outbound_client_request()
                        .request()
                    {
                        break request;
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("buffer traffic cannot starve queued discovery");
            match next.request {
                Request::FindBlocks { .. } => {
                    found = true;
                    next.tx.send(Ok(Response::BlockHashes(vec![]))).unwrap();
                }
                Request::Peers => next.tx.send(Ok(Response::Nil)).unwrap(),
                other => panic!("unexpected peer request: {other:?}"),
            }
        }
        assert!(found, "queued discovery must make progress");
        assert_eq!(next_find.await.unwrap(), Response::BlockHashes(vec![]));
        for call in buffered {
            assert_eq!(call.await.unwrap(), Response::Nil);
        }
    }
}

/// Carried provenance cannot override explicit missing inventory or a completed peer failure.
#[tokio::test(start_paused = true)]
async fn carried_advertiser_respects_missing_and_failed_candidates() {
    let _init_guard = zebra_test::init();
    for failed in [false, true] {
        let (mut peer_set, mut guard, addrs, mut handles, _best_tip) =
            peer_set_with_services(&SERVING_AND_NON_SERVING);
        let (_, inventory, response) = block_download();
        let InventoryHash::Block(hash) = inventory else {
            unreachable!("the helper constructs block inventory");
        };
        let request = Request::BlockDownload {
            hash,
            advertiser: Some(addrs[1]),
        };

        if failed {
            assert!(respond_to_request(
                &mut peer_set,
                &mut handles[1],
                request.clone(),
                Err(PeerError::ConnectionReceiveTimeout.into()),
            )
            .await
            .is_err());
        } else {
            send_inventory(
                &mut guard,
                InventoryStatus::new_missing(inventory, addrs[1]),
            );
        }

        let download = peer_set
            .ready()
            .await
            .expect("the healthy serving connection remains ready")
            .call(request.clone());
        assert_eq!(
            received_request(&mut handles[1]),
            None,
            "known provenance must not restore an ineligible source",
        );
        finish_download(&mut handles[0], request, response, download).await;
    }
}

/// Returns which of three serving peers gets the first download of a block that all of them
/// advertised, when the request carries the last peer as its advertiser.
///
/// `advertiser_services` are the services the last peer advertises as well as serving blocks.
async fn first_download_peer(advertiser_services: PeerServices) -> usize {
    let services = [
        PeerServices::NODE_NETWORK,
        PeerServices::NODE_NETWORK,
        PeerServices::NODE_NETWORK | advertiser_services,
    ];
    let (discovered_peers, addrs, mut handles) = mock_peers_with_services(&services);
    let (minimum_peer_version, _best_tip) =
        MinimumPeerVersion::with_mock_chain_tip(&Network::Mainnet);
    let (mut peer_set, mut guard) = PeerSetBuilder::new()
        .with_discover(discovered_peers)
        .with_minimum_peer_version(minimum_peer_version)
        .max_conns_per_ip(max(services.len(), DEFAULT_MAX_CONNS_PER_IP))
        .build();

    let (_, inventory, _response) = block_download();
    let InventoryHash::Block(hash) = inventory else {
        unreachable!("the helper constructs block inventory");
    };
    let request = Request::BlockDownload {
        hash,
        advertiser: Some(addrs[2]),
    };

    // The test inventory channel holds one change, so the peer set reads each one before the next.
    for addr in &addrs[..2] {
        send_inventory(&mut guard, InventoryStatus::new_available(inventory, *addr));
        peer_set
            .ready()
            .await
            .expect("the peer set has ready peers");
    }

    let download = peer_set
        .ready()
        .await
        .expect("the peer set has ready peers")
        .call(request.clone());

    let peer = (0..handles.len())
        .find(|&index| received_request(&mut handles[index]).is_some())
        .expect("a peer gets the download");
    drop(download);
    peer
}

/// The first download of a block goes to the peer that announced it, if that peer negotiated
/// compact block relay, because only its connection can rebuild the block from its announcement.
/// For any other advertiser, the choice among the block's advertisers stays random, so a peer
/// can't take every first download by announcing each block first.
#[tokio::test(start_paused = true)]
async fn compact_relay_sends_the_first_download_to_the_advertiser() {
    let _init_guard = zebra_test::init();

    for _ in 0..20 {
        assert_eq!(
            first_download_peer(PeerServices::NODE_COMPACT_BLOCKS).await,
            2,
        );
    }

    let mut other_peer = false;
    for _ in 0..60 {
        other_peer |= first_download_peer(PeerServices::empty()).await != 2;
    }
    assert!(
        other_peer,
        "the carried advertiser is one of three advertisers, so it rarely gets every download",
    );
}

/// An advertiser that negotiated compact block relay, and failed to return the block, gets no
/// preference.
#[tokio::test(start_paused = true)]
async fn compact_relay_does_not_prefer_a_failed_advertiser() {
    let _init_guard = zebra_test::init();

    let services = [
        PeerServices::NODE_NETWORK,
        PeerServices::NODE_COMPACT_BLOCKS,
    ];
    let (discovered_peers, addrs, mut handles) = mock_peers_with_services(&services);
    let (minimum_peer_version, _best_tip) =
        MinimumPeerVersion::with_mock_chain_tip(&Network::Mainnet);
    let (mut peer_set, _guard) = PeerSetBuilder::new()
        .with_discover(discovered_peers)
        .with_minimum_peer_version(minimum_peer_version)
        .max_conns_per_ip(max(services.len(), DEFAULT_MAX_CONNS_PER_IP))
        .build();

    let (_, inventory, response) = block_download();
    let InventoryHash::Block(hash) = inventory else {
        unreachable!("the helper constructs block inventory");
    };
    let request = Request::BlockDownload {
        hash,
        advertiser: Some(addrs[1]),
    };

    // The advertiser gets the first request, and fails it.
    assert!(respond_to_request(
        &mut peer_set,
        &mut handles[1],
        request.clone(),
        Err(PeerError::ConnectionReceiveTimeout.into()),
    )
    .await
    .is_err());

    let download = peer_set
        .ready()
        .await
        .expect("the healthy serving connection remains ready")
        .call(request.clone());
    assert_eq!(
        received_request(&mut handles[1]),
        None,
        "a failed advertiser is only asked again as a last resort",
    );
    finish_download(&mut handles[0], request, response, download).await;
}

/// N7: a failed connected advertisement must not redirect historic work to unrelated peers.
#[tokio::test(start_paused = true)]
async fn failed_advertiser_does_not_enable_nonserving_fallback() {
    let _init_guard = zebra_test::init();
    let (mut peer_set, mut guard, addrs, mut handles, _best_tip) = peer_set_with_services(&[
        PeerServices::NODE_NETWORK,
        PeerServices::empty(),
        PeerServices::empty(),
    ]);
    let (request, hash, response) = block_download();
    send_inventory(&mut guard, InventoryStatus::new_available(hash, addrs[1]));
    assert!(respond_to_request(
        &mut peer_set,
        &mut handles[1],
        request.clone(),
        Err(PeerError::ConnectionReceiveTimeout.into()),
    )
    .await
    .is_err());

    let _busy_futs = make_serving_peer_busy(&mut peer_set, addrs[0]).await;
    assert!(peer_set.has_peer_with_addr(addrs[1]));
    assert!(peer_set
        .inventory_registry
        .failed_peers(hash)
        .any(|p| *p == addrs[1]));
    let mut queued = peer_set
        .ready()
        .await
        .expect("fallback peers are ready")
        .call(request.clone());
    assert!(timeout(INVENTORY_BUSY_PEER_WAIT_TIMEOUT / 4, &mut queued)
        .await
        .is_err());
    assert_eq!(received_request(&mut handles[1]), None);
    assert_eq!(
        received_request(&mut handles[2]),
        None,
        "the failed advertisement must not enable a non-serving fallback",
    );

    assert_eq!(received_request(&mut handles[0]), Some(block_request(1)));
    assert_eq!(received_request(&mut handles[0]), Some(block_request(9)));
    timeout(INVENTORY_BUSY_PEER_WAIT_TIMEOUT / 4, peer_set.ready())
        .await
        .expect("released client capacity must become ready")
        .expect("the peer set remains healthy");
    finish_download(&mut handles[0], request, response, queued).await;
}

#[derive(Clone, Copy)]
enum CandidateChange {
    Failure,
    Removal,
    Advertisement,
}

/// Keep both serving-channel slots full across the event: no readiness transition can help.
async fn queued_block_reroutes_on_candidate_change(change: CandidateChange) {
    let _init_guard = zebra_test::init();
    let (initial_peers, addrs, mut handles) = mock_peers_with_services(&SERVING_AND_NON_SERVING);
    let (mut discovery_tx, discovery_rx) = mpsc::channel(2);
    let (minimum_peer_version, _best_tip) =
        MinimumPeerVersion::with_mock_chain_tip(&Network::Mainnet);
    let (mut peer_set, mut guard) = PeerSetBuilder::new()
        .with_discover(stream::select(initial_peers, discovery_rx))
        .with_minimum_peer_version(minimum_peer_version)
        .max_conns_per_ip(max(SERVING_AND_NON_SERVING.len(), DEFAULT_MAX_CONNS_PER_IP))
        .build();
    let (request, hash, response) = block_download();

    let first_response = peer_set
        .ready()
        .await
        .expect("serving peer is ready")
        .call(request.clone());
    let first_request = handles[0]
        .try_to_receive_outbound_client_request()
        .request()
        .expect("the serving peer receives the original download");
    assert_eq!(first_request.request, request);
    let _busy_futs = make_serving_peer_busy(&mut peer_set, addrs[0]).await;
    let (mut peer_set, poll_task) = peer_set.into_buffer(10);
    let mut queued = peer_set
        .ready()
        .await
        .expect("the buffer has room")
        .call(request.clone());
    assert!(timeout(INVENTORY_BUSY_PEER_WAIT_TIMEOUT / 4, &mut queued)
        .await
        .is_err());
    assert_eq!(received_request(&mut handles[1]), None);

    match change {
        CandidateChange::Failure => {
            first_request
                .tx
                .send(Err(PeerError::ConnectionReceiveTimeout.into()))
                .expect("the original download is still waiting");
            timeout(INVENTORY_BUSY_PEER_WAIT_TIMEOUT / 4, first_response)
                .await
                .expect("the real client must deliver its error")
                .expect_err("the original download failed");
        }
        CandidateChange::Removal => {
            discovery_tx
                .try_send(Ok(Change::Remove(addrs[0])))
                .expect("the discovery channel has room");
        }
        CandidateChange::Advertisement => {
            send_inventory(&mut guard, InventoryStatus::new_available(hash, addrs[1]));
        }
    }

    // No request or readiness poll is sent to Buffer after the candidate change. Only the
    // production notification task can wake it and dispatch the already queued download.
    tokio::time::sleep(INVENTORY_BUSY_PEER_WAIT_TIMEOUT / 4).await;
    finish_download(&mut handles[1], request, response, queued).await;
    poll_task.abort();
}

/// N9: an actual response error must wake and reroute queued work behind Buffer.
#[tokio::test(start_paused = true)]
async fn queued_block_reroutes_on_failure_behind_buffer() {
    queued_block_reroutes_on_candidate_change(CandidateChange::Failure).await;
}

/// N9: removing the only busy serving peer must immediately enable the ready fallback.
#[tokio::test(start_paused = true)]
async fn queued_block_reroutes_on_removal_behind_buffer() {
    queued_block_reroutes_on_candidate_change(CandidateChange::Removal).await;
}

/// N9: a useful advertisement must wake the idle Buffer without any peer becoming ready.
#[tokio::test(start_paused = true)]
async fn queued_block_reroutes_on_advertisement_behind_buffer() {
    queued_block_reroutes_on_candidate_change(CandidateChange::Advertisement).await;
}

/// N13: dropping a pending caller is not evidence that its connected peer failed.
#[tokio::test(start_paused = true)]
async fn caller_drop_does_not_record_block_failure() {
    let _init_guard = zebra_test::init();
    let (mut peer_set, _guard, addrs, mut handles, _best_tip) =
        peer_set_with_services(&SERVING_AND_NON_SERVING);
    let (request, hash, response) = block_download();
    let mut pending = peer_set
        .ready()
        .await
        .expect("serving peer is ready")
        .call(request.clone());
    let in_flight = handles[0]
        .try_to_receive_outbound_client_request()
        .request()
        .expect("the serving peer received the download");
    assert!(pending.as_mut().now_or_never().is_none());
    drop(pending);
    assert!(in_flight.tx.is_canceled());

    peer_set
        .ready()
        .await
        .expect("caller cancellation leaves the peer usable");
    assert_eq!(peer_set.inventory_registry.failed_peers(hash).count(), 0);
    assert_eq!(peer_set.inventory_registry.missing_peers(hash).count(), 0);
    assert!(peer_set.has_peer_with_addr(addrs[0]));
    let retry = peer_set.call(request.clone());
    assert_eq!(received_request(&mut handles[1]), None);
    finish_download(&mut handles[0], request, response, retry).await;
}

/// Feed a real peer response (or silence) through Connection, Client, and PeerSet accounting.
///
/// A `notfound` response lists `notfound_padding` other hashes before the requested block.
async fn connection_block_error_attribution(not_found: bool, notfound_padding: usize) {
    let _init_guard = zebra_test::init();
    let (mut peer_set, mut guard, addrs, mut handles, _best_tip) =
        peer_set_with_services(&SERVING_AND_NON_SERVING);
    let (request, hash, response) = block_download();
    peer_set.ready().await.expect("serving peer is ready");
    let connection_info = peer_set.ready_services[&addrs[0]].connection_info().clone();
    let pending = peer_set.call(request.clone());
    let client_request = handles[0]
        .try_to_receive_outbound_client_request()
        .request()
        .expect("the serving client received the download");

    // Use the wire inventory filter before the connection interprets the response.
    let inv_collector = guard.inventory_sender().as_ref().unwrap().clone();
    let connected_addr = crate::peer::ConnectedAddr::new_inbound_direct(addrs[0]);
    let (mut client_tx, client_rx) = mpsc::channel(1);
    let (_advert_tx, advert_rx) = tokio::sync::mpsc::channel(1);
    let (mut remote_tx, remote_rx) = mpsc::channel(1);
    let (outbound_tx, mut outbound_rx) = mpsc::channel(1);
    let inbound: MockService<Request, Response, PanicAssertion> = MockService::build().finish();
    let connection = Connection::new(
        inbound,
        (
            client_rx,
            advert_rx,
            peer_set.minimum_peer_version.clone(),
            peer_set.bans_receiver.clone(),
        ),
        ErrorSlot::default(),
        outbound_tx.sink_map_err(|_| {
            SerializationError::from(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "test peer message receiver closed",
            ))
        }),
        ActiveConnectionCounter::new_counter().track_connection(),
        connection_info,
        Vec::new(),
    );
    let remote_rx = remote_rx
        .then(move |msg| register_inventory_status(msg, connected_addr, inv_collector.clone()));
    let connection_task = tokio::spawn(connection.run(remote_rx.boxed()));
    client_tx
        .try_send(client_request)
        .expect("the client channel has room");
    assert_eq!(
        timeout(REQUEST_TIMEOUT / 4, outbound_rx.next())
            .await
            .expect("the connection must send getdata before its response timeout"),
        Some(Message::GetData(vec![hash])),
    );
    if not_found {
        let mut missing = vec![InventoryHash::Block([0x5a; 32].into()); notfound_padding];
        missing.push(hash);
        remote_tx
            .try_send(Ok(Message::NotFound(missing)))
            .expect("the peer response channel has room");
    }
    let error = timeout(REQUEST_TIMEOUT + Duration::from_secs(1), pending)
        .await
        .expect("the production response deadline must complete the request")
        .expect_err("the peer either refused the block or timed out");
    let error = error
        .downcast_ref::<SharedPeerError>()
        .expect("client errors retain their type");
    if not_found {
        assert!(error.inner_debug().contains("NotFoundResponse"));
    } else {
        assert_eq!(error.inner_debug(), "ConnectionReceiveTimeout");
    }

    peer_set
        .ready()
        .await
        .expect("the fallback peer remains ready");
    assert_eq!(
        peer_set
            .inventory_registry
            .missing_peers(hash)
            .copied()
            .collect::<Vec<_>>(),
        if not_found { vec![addrs[0]] } else { vec![] },
    );
    assert_eq!(
        peer_set
            .inventory_registry
            .failed_peers(hash)
            .copied()
            .collect::<Vec<_>>(),
        if not_found { vec![] } else { vec![addrs[0]] },
    );
    let retry = peer_set.call(request.clone());
    assert_eq!(received_request(&mut handles[0]), None);
    finish_download(&mut handles[1], request, response, retry).await;
    connection_task.abort();
}

/// Preservation: an explicit wire notfound records missing inventory, never a peer failure.
#[tokio::test(start_paused = true)]
async fn explicit_notfound_records_missing_without_block_failure() {
    connection_block_error_attribution(true, 0).await;
}

/// A `notfound` records the requested block as missing, even if it comes after the entries that
/// the inventory collector keeps. Otherwise, a peer that advertised the block gets every retry.
#[tokio::test(start_paused = true)]
async fn oversized_notfound_records_requested_block_as_missing() {
    connection_block_error_attribution(true, MAX_INV_PER_MAP).await;
}

/// A peer can't undo its refusal of a block by evicting the inventory statuses with other hashes
/// and advertising the block again. Otherwise, it could get every retry for the block.
#[tokio::test(start_paused = true)]
async fn refusal_survives_inventory_eviction_and_new_advertisement() {
    let _init_guard = zebra_test::init();
    let (mut peer_set, mut guard, addrs, mut handles, _best_tip) =
        peer_set_with_services(&[PeerServices::NODE_NETWORK; 2]);
    let (request, hash, response) = block_download();
    send_inventory(&mut guard, InventoryStatus::new_available(hash, addrs[0]));
    assert!(respond_to_request(
        &mut peer_set,
        &mut handles[0],
        request.clone(),
        Err(PeerError::NotFoundResponse(vec![hash]).into()),
    )
    .await
    .is_err());

    // The test inventory channel holds one change, so register each change before the next.
    let other_hashes: Vec<_> = (0_u32..)
        .take(MAX_INV_PER_MAP)
        .map(|i| {
            let mut bytes = [0xa5; 32];
            bytes[..4].copy_from_slice(&i.to_le_bytes());
            InventoryHash::Block(block::Hash(bytes))
        })
        .collect();
    peer_set.ready().await.expect("the peers are ready");
    send_inventory(
        &mut guard,
        InventoryStatus::new_missing_multi(&other_hashes, addrs[0]).expect("hashes are listed"),
    );
    peer_set.ready().await.expect("the peers are ready");
    assert_eq!(peer_set.inventory_registry.status_peers(hash).count(), 0);
    send_inventory(&mut guard, InventoryStatus::new_available(hash, addrs[0]));

    // A retry after a `notfound` goes to a peer that didn't advertise the block first, so the
    // routing below doesn't show whether the refusal was kept. Check the records as well.
    peer_set.ready().await.expect("the peers are ready");
    assert_eq!(peer_set.inventory_registry.status_peers(hash).count(), 1);
    assert_eq!(
        peer_set.inventory_registry.advertising_peers(hash).count(),
        0
    );
    assert_eq!(
        peer_set
            .inventory_registry
            .missing_peers(hash)
            .copied()
            .collect::<Vec<_>>(),
        vec![addrs[0]],
    );

    let retry = peer_set
        .ready()
        .await
        .expect("the peers are ready")
        .call(request.clone());
    assert_eq!(received_request(&mut handles[0]), None);
    finish_download(&mut handles[1], request, response, retry).await;
}

/// Preservation/N13 control: real response-deadline expiry still records a genuine failure.
#[tokio::test(start_paused = true)]
async fn connection_timeout_records_block_failure_without_missing() {
    connection_block_error_attribution(false, 0).await;
}

/// N14: busy non-serving failed peers have the same last-resort eligibility as ready ones.
#[tokio::test(start_paused = true)]
async fn busy_failed_nonserving_peer_remains_last_resort() {
    let _init_guard = zebra_test::init();
    let (mut peer_set, mut guard, addrs, mut handles, _best_tip) =
        peer_set_with_services(&[PeerServices::empty(), PeerServices::empty()]);
    let (request, hash, response) = block_download();
    send_inventory(&mut guard, InventoryStatus::new_missing(hash, addrs[1]));
    assert!(respond_to_request(
        &mut peer_set,
        &mut handles[0],
        request.clone(),
        Err(PeerError::ConnectionReceiveTimeout.into()),
    )
    .await
    .is_err());

    // Advertise only the unrelated requests used to fill this client's channel. The target
    // block has no advertisement and its only other ready peer explicitly lacks it.
    let mut busy = Vec::new();
    for byte in [1, 9] {
        send_inventory(
            &mut guard,
            InventoryStatus::new_available(InventoryHash::Block(block::Hash([byte; 32])), addrs[0]),
        );
        busy.push(
            peer_set
                .ready()
                .await
                .expect("a peer is ready")
                .call(block_request(byte)),
        );
    }
    peer_set
        .ready()
        .await
        .expect("the missing peer is still ready");
    assert!(peer_set.cancel_handles.contains_key(&addrs[0]));
    let mut queued = peer_set.call(request.clone());
    assert!(
        timeout(INVENTORY_BUSY_PEER_WAIT_TIMEOUT / 4, &mut queued)
            .await
            .is_err(),
        "the only non-missing peer must be awaited rather than immediately refused",
    );
    assert_eq!(received_request(&mut handles[1]), None);
    assert_eq!(received_request(&mut handles[0]), Some(block_request(1)));
    assert_eq!(received_request(&mut handles[0]), Some(block_request(9)));
    timeout(INVENTORY_BUSY_PEER_WAIT_TIMEOUT / 4, peer_set.ready())
        .await
        .expect("released client capacity must become ready")
        .expect("the peer set remains healthy");
    finish_download(&mut handles[0], request, response, queued).await;
}

#[derive(Clone, Copy)]
enum ReplacementFailure {
    Current,
    Previous,
    Delayed,
}

async fn replacement_connection_ignores_old_failure(failure: ReplacementFailure) {
    let _init_guard = zebra_test::init();
    let (initial_peers, addrs, mut handles) = mock_peers_with_services(&SERVING_AND_NON_SERVING);
    let (mut discovery_tx, discovery_rx) = mpsc::channel(2);
    let (minimum_peer_version, _best_tip) =
        MinimumPeerVersion::with_mock_chain_tip(&Network::Mainnet);
    let (mut peer_set, _guard) = PeerSetBuilder::new()
        .with_discover(stream::select(initial_peers, discovery_rx))
        .with_minimum_peer_version(minimum_peer_version)
        .max_conns_per_ip(max(SERVING_AND_NON_SERVING.len(), DEFAULT_MAX_CONNS_PER_IP))
        .build();
    let (request, hash, response) = block_download();
    let old_response = peer_set
        .ready()
        .await
        .expect("old connection is ready")
        .call(request.clone());
    let old_request = handles[0]
        .try_to_receive_outbound_client_request()
        .request()
        .expect("the old connection receives the download");
    let delayed = if matches!(failure, ReplacementFailure::Delayed) {
        Some((old_response, old_request))
    } else {
        old_request
            .tx
            .send(Err(PeerError::ConnectionReceiveTimeout.into()))
            .expect("the old request is waiting for its response");
        timeout(INVENTORY_BUSY_PEER_WAIT_TIMEOUT, old_response)
            .await
            .expect("the old response must not hang")
            .expect_err("the old connection failed");
        peer_set.ready().await.expect("fallback remains ready");
        assert_eq!(
            peer_set
                .inventory_registry
                .failed_peers(hash)
                .copied()
                .collect::<Vec<_>>(),
            vec![addrs[0]]
        );
        if matches!(failure, ReplacementFailure::Previous) {
            tokio::time::advance(crate::constants::INVENTORY_ROTATION_INTERVAL).await;
            peer_set
                .ready()
                .await
                .expect("rotation leaves connected peers usable");
        }
        None
    };

    let (replacement, mut replacement_handle) = ClientTestHarness::build()
        .with_version(CURRENT_NETWORK_PROTOCOL_VERSION)
        .with_services(PeerServices::NODE_NETWORK)
        .finish();
    discovery_tx
        .try_send(Ok(Change::Remove(addrs[0])))
        .expect("the discovery channel has room");
    discovery_tx
        .try_send(Ok(Change::Insert(addrs[0], replacement.into())))
        .expect("the discovery channel has room for the replacement");
    timeout(INVENTORY_BUSY_PEER_WAIT_TIMEOUT, peer_set.ready())
        .await
        .expect("the replacement must become ready")
        .expect("the peer set remains healthy");
    assert!(!handles[0].wants_connection_heartbeats());

    if let Some((old_response, old_request)) = delayed {
        old_request
            .tx
            .send(Err(PeerError::ConnectionReceiveTimeout.into()))
            .expect("the old request still owns its response receiver");
        timeout(INVENTORY_BUSY_PEER_WAIT_TIMEOUT, old_response)
            .await
            .expect("the delayed response must not hang")
            .expect_err("the old request failed");
        peer_set
            .ready()
            .await
            .expect("the replacement remains ready");
    }
    let retry = peer_set.call(request.clone());
    assert_eq!(
        received_request(&mut handles[1]),
        None,
        "the replacement must not lose serving preference to its predecessor's failure",
    );
    finish_download(&mut replacement_handle, request, response, retry).await;
    assert_eq!(peer_set.inventory_registry.failed_peers(hash).count(), 0);
}

/// N15: neither failure-cache generation may carry an old connection's failures forward.
#[tokio::test(start_paused = true)]
async fn replacement_connection_does_not_inherit_cached_block_failure() {
    for failure in [ReplacementFailure::Current, ReplacementFailure::Previous] {
        replacement_connection_ignores_old_failure(failure).await;
    }
}

/// N15: clearing the cache on replacement is insufficient if delayed events lack identity.
#[tokio::test(start_paused = true)]
async fn replacement_connection_ignores_delayed_old_block_failure() {
    replacement_connection_ignores_old_failure(ReplacementFailure::Delayed).await;
}

/// Missed rotations must not immediately age out a newly registered block failure.
#[tokio::test(start_paused = true)]
async fn overdue_inventory_rotations_preserve_new_block_failure() {
    let _init_guard = zebra_test::init();
    let (mut peer_set, _guard, addrs, mut handles, _best_tip) =
        peer_set_with_services(&SERVING_AND_NON_SERVING);
    let (request, hash, _) = block_download();
    respond_to_request(
        &mut peer_set,
        &mut handles[0],
        request,
        Err(PeerError::ConnectionReceiveTimeout.into()),
    )
    .await
    .expect_err("the serving peer failed the block request");

    // Leave the completed failure queued while three rotation ticks become overdue.
    tokio::time::advance(3 * crate::constants::INVENTORY_ROTATION_INTERVAL).await;
    for _ in 0..3 {
        peer_set.ready().await.expect("fallback remains ready");
    }
    assert!(
        peer_set
            .inventory_registry
            .failed_peers(hash)
            .any(|peer| *peer == addrs[0]),
        "missed ticks must not expire a failure registered on the first poll",
    );
}

/// Regression test for GHSA-g9rc-89v4-hhvf: once a peer returned a block it was asked for because
/// the block was advertised, the next request for that block goes to a peer that didn't advertise
/// it.
///
/// A block hash only commits to the header, so a peer can advertise a block, then serve its header
/// with other transactions. The downloader rejects that block, and asks for it again. If
/// advertisers kept their preference, one advertiser could get every retry until its ban arrived,
/// and four advertisers could take the first request and all three retries in turn. The mock
/// peers here are never banned or disconnected, so the routing can't depend on a ban arriving
/// before the retry.
#[tokio::test(start_paused = true)]
async fn repeat_request_for_served_advertised_block_asks_another_peer_first() {
    let _init_guard = zebra_test::init();

    // The syncer asks for a block once, then at most 3 more times.
    const REQUESTS: usize = 4;

    // One advertiser, then enough advertisers for every request.
    for advertiser_count in [1, REQUESTS] {
        // Peers 0 and 1 don't advertise the block. The others do.
        const OTHER_PEERS: usize = 2;
        let services = vec![PeerServices::NODE_NETWORK; OTHER_PEERS + advertiser_count];
        let (mut peer_set, mut guard, addrs, mut handles, _best_tip) =
            peer_set_with_services(&services);
        let (_, inventory, response) = block_download();
        let InventoryHash::Block(hash) = inventory else {
            unreachable!("the helper constructs block inventory");
        };
        // The syncer doesn't know who advertised the block.
        let request = Request::BlockDownload {
            hash,
            advertiser: None,
        };

        for advertiser in &addrs[OTHER_PEERS..] {
            send_inventory(
                &mut guard,
                InventoryStatus::new_available(inventory, *advertiser),
            );
            peer_set.ready().await.expect("the peers are ready");
        }

        // The first request goes to an advertiser, which returns a block.
        let download = peer_set
            .ready()
            .await
            .expect("the peers are ready")
            .call(request.clone());
        let first_peer = answer_request(&mut handles, Ok(response.clone()))
            .expect("a peer received the first request");
        assert!(
            first_peer >= OTHER_PEERS,
            "the first request must prefer an advertiser, but peer {first_peer} got it",
        );
        download.await.expect("the advertiser returned a block");

        // The downloader rejected that block, so it asks again. The repeat goes to a peer that
        // didn't advertise the block, even though the advertisers are still connected and ready.
        let download = peer_set
            .ready()
            .await
            .expect("the peers are ready")
            .call(request.clone());
        let second_peer = answer_request(&mut handles, Ok(response.clone()))
            .expect("a peer received the first repeat request");
        assert!(
            second_peer < OTHER_PEERS,
            "an advertiser must not get the first repeat request, but peer {second_peer} did, \
             with {advertiser_count} advertisers",
        );
        download.await.expect("the peer returned a block");
        peer_set.ready().await.expect("the peers are ready");

        assert_eq!(
            peer_set
                .inventory_registry
                .served_peers(inventory)
                .collect::<HashSet<_>>(),
            HashSet::from([&addrs[first_peer], &addrs[second_peer]]),
            "a block from a peer chosen for its advertisement, or returned in a repeat request, \
             is recorded",
        );
        assert_eq!(
            peer_set.inventory_registry.repeat_requests(inventory),
            RepeatRequests {
                advertisers: 0,
                other_peers: 1,
            },
        );

        // If the block is requested once more, it is the turn of the advertisers that haven't
        // returned it yet. If there are none, the request goes to the peer that hasn't returned
        // it, not back to the only advertiser.
        let download = peer_set
            .ready()
            .await
            .expect("the peers are ready")
            .call(request.clone());
        let third_peer = answer_request(&mut handles, Ok(response.clone()))
            .expect("a peer received the second repeat request");
        assert!(
            third_peer != first_peer && third_peer != second_peer,
            "a peer that returned the block must not get it again while another peer might have \
             it, but peer {third_peer} did, with {advertiser_count} advertisers",
        );
        assert_eq!(
            third_peer >= OTHER_PEERS,
            advertiser_count > 1,
            "the second repeat request must prefer another advertiser, but peer {third_peer} got \
             it, with {advertiser_count} advertisers",
        );
        download.await.expect("the peer returned a block");
        peer_set.ready().await.expect("the peers are ready");

        // Control: the records expire with the advertisements, after two rotations.
        tokio::time::advance(2 * crate::constants::INVENTORY_ROTATION_INTERVAL).await;
        for _ in 0..2 {
            peer_set.ready().await.expect("the peers are ready");
            tokio::time::advance(crate::constants::INVENTORY_ROTATION_INTERVAL).await;
        }
        peer_set.ready().await.expect("the peers are ready");
        assert_eq!(
            peer_set.inventory_registry.served_peers(inventory).count(),
            0,
        );
        assert_eq!(
            peer_set.inventory_registry.repeat_requests(inventory),
            RepeatRequests::default(),
        );
    }
}

/// Regression test for GHSA-g9rc-89v4-hhvf: near the tip, after one advertiser returns a block
/// that the syncer rejects, the syncer's 3 retries reach an honest advertiser, even if the peers
/// that didn't advertise the block don't answer.
///
/// The peers that advertised a block and the peers that didn't take turns to get the repeat
/// requests. If the peers that didn't advertise it got them all, a peer could keep the block from
/// the syncer with one address that advertises and forges it, and three that never answer.
#[tokio::test(start_paused = true)]
async fn repeat_request_reaches_an_honest_advertiser() {
    let _init_guard = zebra_test::init();

    // The syncer asks for a block again at most 3 times.
    const RETRIES: usize = 3;

    // Whether the peers that didn't advertise the block answer with a timeout or a `notfound`.
    for not_found in [false, true] {
        // Peer 0 advertises the block and forges it, peers 1..=3 are honest advertisers, and
        // peers 4..=6 don't advertise the block or have it.
        let honest_advertisers = 1..=3;
        let services = vec![PeerServices::NODE_NETWORK; 7];
        let (mut peer_set, mut guard, addrs, mut handles, _best_tip) =
            peer_set_with_services(&services);
        let (_, inventory, response) = block_download();
        let InventoryHash::Block(hash) = inventory else {
            unreachable!("the helper constructs block inventory");
        };
        let request = Request::BlockDownload {
            hash,
            advertiser: None,
        };

        // The forging peer advertises the block and gets the first request.
        send_inventory(
            &mut guard,
            InventoryStatus::new_available(inventory, addrs[0]),
        );
        peer_set.ready().await.expect("the peers are ready");
        let download = peer_set
            .ready()
            .await
            .expect("the peers are ready")
            .call(request.clone());
        finish_download(&mut handles[0], request.clone(), response.clone(), download).await;
        peer_set.ready().await.expect("the peers are ready");

        // The honest peers advertise the same block.
        for advertiser in &addrs[honest_advertisers.clone()] {
            send_inventory(
                &mut guard,
                InventoryStatus::new_available(inventory, *advertiser),
            );
            peer_set.ready().await.expect("the peers are ready");
        }

        let mut recipients = Vec::new();
        for _ in 0..RETRIES {
            let download = peer_set
                .ready()
                .await
                .expect("the peers are ready")
                .call(request.clone());
            let recipient = handles
                .iter_mut()
                .enumerate()
                .find_map(|(index, handle)| {
                    let client_request =
                        handle.try_to_receive_outbound_client_request().request()?;
                    let answer = if honest_advertisers.contains(&index) {
                        Ok(response.clone())
                    } else if not_found {
                        Err(PeerError::NotFoundResponse(vec![inventory]).into())
                    } else {
                        Err(PeerError::ConnectionReceiveTimeout.into())
                    };
                    let _ = client_request.tx.send(answer);
                    Some(index)
                })
                .expect("a peer received the retry");
            recipients.push(recipient);
            let _ = download.await;

            if not_found {
                // The connection handler marks the block as missing from a peer that answers
                // `notfound`.
                send_inventory(
                    &mut guard,
                    InventoryStatus::new_missing(inventory, addrs[recipient]),
                );
            }
            peer_set.ready().await.expect("the peers are ready");

            if honest_advertisers.contains(&recipient) {
                break;
            }
        }

        assert!(
            recipients
                .last()
                .is_some_and(|recipient| honest_advertisers.contains(recipient)),
            "the retries went to peers {recipients:?}, but none of them is an honest advertiser \
             (not_found: {not_found})",
        );
        assert!(
            !recipients.contains(&0),
            "the peer that returned the block must not get a retry",
        );
    }
}

/// Regression test for GHSA-g9wm-xjq3-x3c2: once a peer failed to return a block, the next request
/// for that block goes to a peer that didn't advertise it, even if other peers that advertised it
/// are still connected and ready.
///
/// Advertising a block is free, and a peer that doesn't answer a request is only skipped for that
/// block afterwards. So if advertisers kept their preference, a peer with enough addresses could
/// advertise a block from all of them, never answer, and get the first request and every retry.
/// The honest peers that have the block would never be asked for it.
#[tokio::test(start_paused = true)]
async fn repeat_request_for_withheld_advertised_block_asks_another_peer_first() {
    let _init_guard = zebra_test::init();

    // The syncer asks for a block once, then at most 3 more times.
    const REQUESTS: usize = 4;
    // The reporters measured that 16 to 24 withholding advertisers took every request.
    const ADVERTISERS: usize = 24;

    // The advertisers let the request time out, disconnect without answering, or answer
    // `notfound`. A `notfound` isn't a failure, but it leaves the request unanswered as well.
    for (disconnect, not_found) in [(false, false), (true, false), (false, true)] {
        // Peer 0 is honest: it has the block, but didn't advertise it. The others advertise the
        // block and never return it.
        let services = vec![PeerServices::NODE_NETWORK; 1 + ADVERTISERS];
        let (initial_peers, addrs, mut handles) = mock_peers_with_services(&services);
        let (mut discovery_tx, discovery_rx) = mpsc::channel(1);
        let (minimum_peer_version, _best_tip) =
            MinimumPeerVersion::with_mock_chain_tip(&Network::Mainnet);
        let (mut peer_set, mut guard) = PeerSetBuilder::new()
            .with_discover(stream::select(initial_peers, discovery_rx))
            .with_minimum_peer_version(minimum_peer_version)
            .max_conns_per_ip(max(services.len(), DEFAULT_MAX_CONNS_PER_IP))
            .build();
        let (_, inventory, response) = block_download();
        let InventoryHash::Block(hash) = inventory else {
            unreachable!("the helper constructs block inventory");
        };
        // The syncer doesn't know who advertised the block.
        let request = Request::BlockDownload {
            hash,
            advertiser: None,
        };

        for advertiser in &addrs[1..] {
            send_inventory(
                &mut guard,
                InventoryStatus::new_available(inventory, *advertiser),
            );
            peer_set.ready().await.expect("the peers are ready");
        }

        let mut recipients = Vec::new();
        let mut delivered = false;
        for _ in 0..REQUESTS {
            let download = peer_set
                .ready()
                .await
                .expect("the peers are ready")
                .call(request.clone());
            let recipient = handles
                .iter_mut()
                .enumerate()
                .find_map(|(index, handle)| {
                    let client_request =
                        handle.try_to_receive_outbound_client_request().request()?;
                    if index == 0 {
                        let _ = client_request.tx.send(Ok(response.clone()));
                    } else if not_found {
                        let _ = client_request
                            .tx
                            .send(Err(PeerError::NotFoundResponse(vec![inventory]).into()));
                    } else if !disconnect {
                        let _ = client_request
                            .tx
                            .send(Err(PeerError::ConnectionReceiveTimeout.into()));
                    }
                    // Otherwise, the advertiser disconnects without answering, which drops
                    // `client_request`.
                    Some(index)
                })
                .expect("a peer received the request");
            recipients.push(recipient);

            if disconnect && recipient != 0 {
                // The request fails after the peer is removed, so the failure isn't recorded
                // against its address.
                discovery_tx
                    .try_send(Ok(Change::Remove(addrs[recipient])))
                    .expect("the discovery channel has room");
                peer_set.ready().await.expect("the other peers are ready");
            }
            delivered = download.await.is_ok();
            peer_set.ready().await.expect("the peers are ready");

            if disconnect && recipient != 0 {
                assert_eq!(
                    peer_set.inventory_registry.failed_peers(inventory).count(),
                    0,
                    "a disconnected peer's failure isn't recorded against its address",
                );
            }

            if delivered {
                break;
            }
        }

        assert_ne!(
            recipients[0], 0,
            "the first request must prefer an advertiser (disconnect: {disconnect}, not_found: {not_found})",
        );
        assert_eq!(
            recipients.get(1),
            Some(&0),
            "the first request after a failure must go to a peer that didn't advertise the \
             block, but the requests went to peers {recipients:?} (disconnect: {disconnect}, not_found: {not_found})",
        );
        assert!(
            delivered,
            "the honest peer returned the block (disconnect: {disconnect}, not_found: {not_found})",
        );
        assert_eq!(
            peer_set.inventory_registry.repeat_requests(inventory),
            RepeatRequests {
                advertisers: 0,
                other_peers: 1,
            },
        );

        // Control: the record expires with the advertisements, after two rotations.
        tokio::time::advance(2 * crate::constants::INVENTORY_ROTATION_INTERVAL).await;
        for _ in 0..2 {
            peer_set.ready().await.expect("the peers are ready");
            tokio::time::advance(crate::constants::INVENTORY_ROTATION_INTERVAL).await;
        }
        peer_set.ready().await.expect("the peers are ready");
        assert!(!peer_set.inventory_registry.is_repeat_request(inventory));
    }
}

/// Answers the block request that one of the peers in `handles` received with `answer`, and
/// returns the index of that peer.
fn answer_request(
    handles: &mut [ClientTestHarness],
    answer: Result<Response, SharedPeerError>,
) -> Option<usize> {
    handles.iter_mut().enumerate().find_map(|(index, handle)| {
        let client_request = handle.try_to_receive_outbound_client_request().request()?;
        client_request
            .tx
            .send(answer.clone())
            .expect("the download is still waiting for its response");
        Some(index)
    })
}

/// A block from a peer that wasn't chosen for an advertisement isn't recorded, so historic block
/// downloads don't fill the registry, and a later advertiser of the block is still preferred.
#[tokio::test(start_paused = true)]
async fn served_block_without_advertisement_keeps_advertiser_preference() {
    let _init_guard = zebra_test::init();
    let (mut peer_set, mut guard, addrs, mut handles, _best_tip) =
        peer_set_with_services(&[PeerServices::NODE_NETWORK, PeerServices::empty()]);
    let (_, inventory, response) = block_download();
    let InventoryHash::Block(hash) = inventory else {
        unreachable!("the helper constructs block inventory");
    };
    let request = Request::BlockDownload {
        hash,
        advertiser: None,
    };

    // Nobody advertised the block, so the serving peer gets the request.
    let download = peer_set
        .ready()
        .await
        .expect("the peers are ready")
        .call(request.clone());
    finish_download(&mut handles[0], request.clone(), response.clone(), download).await;
    peer_set.ready().await.expect("the peers are ready");
    assert_eq!(
        peer_set.inventory_registry.served_peers(inventory).count(),
        0,
    );

    // The non-serving peer advertises the block, so it gets the next request.
    send_inventory(
        &mut guard,
        InventoryStatus::new_available(inventory, addrs[1]),
    );
    let download = peer_set
        .ready()
        .await
        .expect("the peers are ready")
        .call(request.clone());
    assert_eq!(received_request(&mut handles[0]), None);
    finish_download(&mut handles[1], request, response, download).await;
}

/// A block from a connection that negotiated compact block relay is recorded like any other block
/// that an advertiser returned, so the next request for it asks another peer first.
#[tokio::test(start_paused = true)]
async fn served_early_block_from_advertiser_is_recorded() {
    let _init_guard = zebra_test::init();
    let (mut peer_set, mut guard, addrs, mut handles, _best_tip) =
        peer_set_with_services(&[PeerServices::NODE_NETWORK, PeerServices::empty()]);
    let (_, inventory, response) = block_download();
    let Response::Blocks(blocks) = response else {
        unreachable!("the helper constructs a block response");
    };
    let response = Response::EarlyBlocks(blocks);
    let InventoryHash::Block(hash) = inventory else {
        unreachable!("the helper constructs block inventory");
    };
    let request = Request::BlockDownload {
        hash,
        advertiser: None,
    };

    // Only the non-serving peer advertises the block, so it gets the request.
    send_inventory(
        &mut guard,
        InventoryStatus::new_available(inventory, addrs[1]),
    );
    let download = peer_set
        .ready()
        .await
        .expect("the peers are ready")
        .call(request.clone());
    assert_eq!(received_request(&mut handles[0]), None);
    finish_download(&mut handles[1], request, response, download).await;
    peer_set.ready().await.expect("the peers are ready");

    assert_eq!(
        peer_set
            .inventory_registry
            .served_peers(inventory)
            .collect::<Vec<_>>(),
        vec![&addrs[1]],
        "a block from a connection that negotiated compact block relay must be recorded",
    );
}

/// Regression test for GHSA-g9rc-89v4-hhvf: repeat requests that are in flight at the same time
/// take turns too, so one of them reaches an honest advertiser.
///
/// The syncer's hedged request, or the inbound downloader and the syncer, can send two repeat
/// requests before either is answered. If the turn only moved when a request was answered, both
/// requests would go to the peers that didn't advertise the block, and their answers would leave
/// the turn where it was.
#[tokio::test(start_paused = true)]
async fn concurrent_repeats_still_reach_an_honest_advertiser() {
    let _init_guard = zebra_test::init();

    // Peer 0 advertises the block and forges it, peers 1..=3 are honest advertisers, and peers
    // 4..=7 don't advertise the block or answer.
    let honest_advertisers = 1..=3;
    let services = vec![PeerServices::NODE_NETWORK; 8];
    let (mut peer_set, mut guard, addrs, mut handles, _best_tip) =
        peer_set_with_services(&services);
    let (_, inventory, response) = block_download();
    let InventoryHash::Block(hash) = inventory else {
        unreachable!("the helper constructs block inventory");
    };
    let request = Request::BlockDownload {
        hash,
        advertiser: None,
    };

    // The forging peer advertises the block and gets the first request.
    send_inventory(
        &mut guard,
        InventoryStatus::new_available(inventory, addrs[0]),
    );
    peer_set.ready().await.expect("the peers are ready");
    let download = peer_set
        .ready()
        .await
        .expect("the peers are ready")
        .call(request.clone());
    finish_download(&mut handles[0], request.clone(), response.clone(), download).await;
    peer_set.ready().await.expect("the peers are ready");

    // The honest peers advertise the same block.
    for advertiser in &addrs[honest_advertisers.clone()] {
        send_inventory(
            &mut guard,
            InventoryStatus::new_available(inventory, *advertiser),
        );
        peer_set.ready().await.expect("the peers are ready");
    }

    // Two repeat requests are sent before either is answered.
    let first = peer_set
        .ready()
        .await
        .expect("the peers are ready")
        .call(request.clone());
    let second = peer_set
        .ready()
        .await
        .expect("the peers are ready")
        .call(request.clone());
    let mut recipients = Vec::new();
    for (index, handle) in handles.iter_mut().enumerate() {
        if let Some(client_request) = handle.try_to_receive_outbound_client_request().request() {
            let answer = if honest_advertisers.contains(&index) {
                Ok(response.clone())
            } else {
                Err(PeerError::ConnectionReceiveTimeout.into())
            };
            let _ = client_request.tx.send(answer);
            recipients.push(index);
        }
    }
    let _ = first.await;
    let _ = second.await;

    assert_eq!(recipients.len(), 2, "both repeat requests were sent");
    assert!(
        recipients
            .iter()
            .any(|recipient| honest_advertisers.contains(recipient)),
        "the concurrent repeat requests went to peers {recipients:?}, but none of them is an \
         honest advertiser",
    );
    assert!(
        recipients.iter().any(|recipient| *recipient > 3),
        "the concurrent repeat requests went to peers {recipients:?}, but none of them is a peer \
         that didn't advertise the block",
    );
}

/// Regression test for GHSA-g9rc-89v4-hhvf: if the peers whose turn it is to get a repeat request
/// are all busy, the other group gets the request, and the next turn goes back to the group that
/// missed out.
#[tokio::test(start_paused = true)]
async fn repeat_turn_returns_to_the_group_that_had_no_ready_peer() {
    let _init_guard = zebra_test::init();

    // Peer 0 advertises the block and forges it, peers 1 and 2 also advertise it, and peer 3
    // doesn't.
    const OTHER_PEER: usize = 3;
    let services = vec![PeerServices::NODE_NETWORK; 4];
    let (mut peer_set, mut guard, addrs, mut handles, _best_tip) =
        peer_set_with_services(&services);
    let (_, inventory, response) = block_download();
    let InventoryHash::Block(hash) = inventory else {
        unreachable!("the helper constructs block inventory");
    };
    let request = Request::BlockDownload {
        hash,
        advertiser: None,
    };

    // The forging peer advertises the block and gets the first request.
    send_inventory(
        &mut guard,
        InventoryStatus::new_available(inventory, addrs[0]),
    );
    peer_set.ready().await.expect("the peers are ready");
    let download = peer_set
        .ready()
        .await
        .expect("the peers are ready")
        .call(request.clone());
    finish_download(&mut handles[0], request.clone(), response.clone(), download).await;
    peer_set.ready().await.expect("the peers are ready");

    for advertiser in &addrs[1..OTHER_PEER] {
        send_inventory(
            &mut guard,
            InventoryStatus::new_available(inventory, *advertiser),
        );
        peer_set.ready().await.expect("the peers are ready");
    }

    // The peer that didn't advertise the block is busy with other blocks.
    let mut busy = Vec::new();
    for byte in [7, 9] {
        send_inventory(
            &mut guard,
            InventoryStatus::new_available(
                InventoryHash::Block(block::Hash([byte; 32])),
                addrs[OTHER_PEER],
            ),
        );
        busy.push(
            peer_set
                .ready()
                .await
                .expect("the peers are ready")
                .call(block_request(byte)),
        );
    }
    peer_set.ready().await.expect("the advertisers are ready");
    assert!(peer_set.cancel_handles.contains_key(&addrs[OTHER_PEER]));

    // It is that peer's turn, but it is busy, so an advertiser gets the repeat request.
    let download = peer_set
        .ready()
        .await
        .expect("the peers are ready")
        .call(request.clone());
    let first_repeat_peer = answer_request(
        &mut handles,
        Err(PeerError::ConnectionReceiveTimeout.into()),
    )
    .expect("a peer received the first repeat request");
    assert!(
        (1..OTHER_PEER).contains(&first_repeat_peer),
        "an advertiser must get the repeat request when no other peer is ready, but peer \
         {first_repeat_peer} got it",
    );
    let _ = download.await;

    // The other peer becomes ready again.
    for _ in 0..busy.len() {
        let other_request = handles[OTHER_PEER]
            .try_to_receive_outbound_client_request()
            .request()
            .expect("the busy peer got the other block requests");
        let _ = other_request
            .tx
            .send(Err(PeerError::ConnectionReceiveTimeout.into()));
    }
    for other_download in busy {
        let _ = other_download.await;
    }
    peer_set.ready().await.expect("the peers are ready");

    // The peer that missed its turn gets the next repeat request, before the other advertiser.
    let download = peer_set
        .ready()
        .await
        .expect("the peers are ready")
        .call(request.clone());
    let second_repeat_peer = answer_request(
        &mut handles,
        Err(PeerError::ConnectionReceiveTimeout.into()),
    )
    .expect("a peer received the second repeat request");
    assert_eq!(
        second_repeat_peer, OTHER_PEER,
        "the group that had no ready peer must get the next repeat request",
    );
    let _ = download.await;
}
