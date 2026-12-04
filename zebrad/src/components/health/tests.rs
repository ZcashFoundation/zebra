use super::*;

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use chrono::TimeDelta;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};
use zebra_chain::{
    block::Height,
    chain_sync_status::mock::MockSyncStatus,
    parameters::{Network, NetworkUpgrade},
};
use zebra_network::{address_book_peers::MockAddressBookPeers, PeerSocketAddr};

use crate::components::sync::progress::{tests::fork_block, TipGrowth};

// Build a config tailored for tests: enable the listener and enforce readiness
// checks on all networks.
fn config_for(addr: SocketAddr) -> Config {
    Config {
        listen_addr: Some(addr),
        enforce_on_test_networks: true,
        ..Default::default()
    }
}

// Populate the mock address book with `count` live peers so we can exercise the
// peer threshold logic without spinning up real network state.
fn peers_with_count(count: usize) -> MockAddressBookPeers {
    let mut peers = MockAddressBookPeers::default();
    for _ in 0..count {
        let socket = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let peer = PeerSocketAddr::from(socket);
        peers.add_peer(peer);
    }
    peers
}

// Minimal HTTP client used by the tests; we intentionally avoid abstractions to
// verify the exact wire responses emitted by the health server.
async fn http_get(addr: SocketAddr, path: &str) -> Option<(u16, String)> {
    let mut stream = timeout(Duration::from_secs(2), tokio::net::TcpStream::connect(addr))
        .await
        .expect("connect timeout")
        .expect("connect ok");
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        path
    );
    // A dropped connection can fail the write.
    timeout(Duration::from_secs(2), stream.write_all(request.as_bytes()))
        .await
        .expect("write timeout")
        .ok()?;

    let mut buf = Vec::new();
    timeout(Duration::from_secs(2), stream.read_to_end(&mut buf))
        .await
        .expect("read timeout")
        .ok()?;

    let text = String::from_utf8_lossy(&buf).to_string();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    Some((status, text))
}

// Start a server whose endpoints both return 200, for tests of connection handling.
async fn start_server() -> (JoinHandle<()>, SocketAddr) {
    start_server_with_tip(ChainTipMetrics::new(Instant::now(), Some(0))).await
}

// Start a Mainnet server close to the network tip that reports `chain_tip_metrics`.
async fn start_server_with_tip(chain_tip_metrics: ChainTipMetrics) -> (JoinHandle<()>, SocketAddr) {
    let cfg = config_for(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let mut sync_status = MockSyncStatus::default();
    sync_status.set_is_close_to_tip(true);

    let (chain_tip_metrics_sender, chain_tip_metrics_receiver) = ChainTipMetrics::channel();
    let _ = chain_tip_metrics_sender.send(chain_tip_metrics);

    let (task, addr) = init(
        cfg,
        Network::Mainnet,
        chain_tip_metrics_receiver,
        sync_status,
        peers_with_count(1),
    )
    .await;

    (task, addr.expect("server bound addr"))
}

#[tokio::test]
async fn healthy_and_ready_ok() {
    // Happy-path coverage: peers, sync status, lag, and tip age are all within
    // thresholds, so both endpoints return 200.
    let cfg = config_for(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    let mut sync_status = MockSyncStatus::default();
    sync_status.set_is_close_to_tip(true);

    let (chain_tip_metrics_sender, chain_tip_metrics_receiver) = ChainTipMetrics::channel();
    let _ = chain_tip_metrics_sender.send(ChainTipMetrics::new(Instant::now(), Some(0)));

    let (task, addr_opt) = init(
        cfg,
        Network::Mainnet,
        chain_tip_metrics_receiver,
        sync_status,
        peers_with_count(1),
    )
    .await;
    let addr = addr_opt.expect("server bound addr");

    let (status_h, body_h) = http_get(addr, "/healthy").await.unwrap();
    assert_eq!(status_h, 200, "healthy response: {}", body_h);

    let (status_r, body_r) = http_get(addr, "/ready").await.unwrap();
    assert_eq!(status_r, 200, "ready response: {}", body_r);

    task.abort();
}

#[tokio::test]
async fn not_ready_when_syncing_or_lagging() {
    let cfg = config_for(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));

    // Syncing -> not ready
    let sync_status = MockSyncStatus::default();
    let (chain_tip_metrics_sender, chain_tip_metrics_receiver) = ChainTipMetrics::channel();
    let _ = chain_tip_metrics_sender.send(ChainTipMetrics::new(Instant::now(), Some(0)));
    let (task_syncing, addr_syncing) = init(
        cfg.clone(),
        Network::Mainnet,
        chain_tip_metrics_receiver.clone(),
        sync_status,
        peers_with_count(1),
    )
    .await;
    let addr_syncing = addr_syncing.expect("addr");
    let (status_syncing, body_syncing) = http_get(addr_syncing, "/ready").await.unwrap();
    assert_eq!(status_syncing, 503, "body: {}", body_syncing);
    assert!(body_syncing.contains("syncing"));
    task_syncing.abort();

    // Lagging beyond threshold -> not ready
    let mut sync_status = MockSyncStatus::default();
    sync_status.set_is_close_to_tip(true);
    let _ = chain_tip_metrics_sender.send(ChainTipMetrics::new(Instant::now(), Some(5)));
    let (task_lagging, addr_lagging) = init(
        cfg,
        Network::Mainnet,
        chain_tip_metrics_receiver,
        sync_status,
        peers_with_count(1),
    )
    .await;
    let addr_lagging = addr_lagging.expect("addr");
    let (status_lagging, body_lagging) = http_get(addr_lagging, "/ready").await.unwrap();
    assert_eq!(status_lagging, 503, "body: {}", body_lagging);
    assert!(body_lagging.contains("lag=5"));
    task_lagging.abort();
}

#[tokio::test]
async fn not_ready_when_tip_is_too_old() {
    // A stale block time must cause readiness to fail even if everything else
    // looks healthy, preventing long-lived false positives.
    let mut cfg = config_for(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
    cfg.ready_max_tip_age = Duration::from_secs(1);

    let mut sync_status = MockSyncStatus::default();
    sync_status.set_is_close_to_tip(true);

    let (chain_tip_metrics_sender, chain_tip_metrics_receiver) = ChainTipMetrics::channel();
    let _ = chain_tip_metrics_sender.send(ChainTipMetrics::new(
        Instant::now()
            .checked_sub(Duration::from_secs(10))
            .expect("should not overflow"),
        Some(0),
    ));

    let (task, addr_opt) = init(
        cfg,
        Network::Mainnet,
        chain_tip_metrics_receiver,
        sync_status,
        peers_with_count(1),
    )
    .await;
    let addr = addr_opt.expect("addr");

    let (status, body) = http_get(addr, "/ready").await.unwrap();
    assert_eq!(status, 503, "body: {}", body);
    assert!(body.contains("tip_age"));

    task.abort();
}

// Returns the metrics after observing Mainnet `tips` after NU7 (25-second spacing), on one chain.
// Each tip is (blocks above NU7, seconds since mined, seconds since seen).
fn chain_tip_metrics_after(tips: &[(u32, u32, u32)]) -> ChainTipMetrics {
    let now = Utc::now();
    let instant_now = Instant::now();
    let utc_ago = |seconds: u32| now - TimeDelta::seconds(seconds.into());
    let instant_ago = |seconds: u32| {
        instant_now
            .checked_sub(Duration::from_secs(seconds.into()))
            .expect("a few minutes ago is within the range of the monotonic clock")
    };

    let nu7 = NetworkUpgrade::Nu7
        .activation_height(&Network::Mainnet)
        .expect("NU7 has a Mainnet activation height");
    let first_seen = tips.first().expect("tips are not empty").2;
    let mut tip_growth = TipGrowth::new(
        utc_ago(first_seen),
        instant_ago(first_seen),
        Config::default().ready_max_tip_age,
    );

    let mut chain_tip_metrics = None;
    for &(blocks, mined, seen) in tips {
        chain_tip_metrics = Some(tip_growth.observe(
            &Network::Mainnet,
            &fork_block(Height(nu7.0 + blocks), 0, utc_ago(mined)),
            utc_ago(seen),
            instant_ago(seen),
        ));
    }

    chain_tip_metrics.expect("tips are not empty")
}

#[tokio::test]
async fn ready_at_the_tip_while_waiting_for_a_slow_block() {
    // Waiting 280 seconds for the next block. Measured now, the tip would look 11 blocks behind.
    let (task, addr) =
        start_server_with_tip(chain_tip_metrics_after(&[(0, 281, 280), (0, 281, 0)])).await;

    let (status, body) = http_get(addr, "/ready").await.unwrap();
    assert_eq!(status, 200, "body: {body}");

    task.abort();
}

#[tokio::test]
async fn ready_at_the_tip_after_a_late_block() {
    // The next block arrives 4 minutes after its header time, but after the node got its parent.
    let (task, addr) =
        start_server_with_tip(chain_tip_metrics_after(&[(0, 241, 240), (1, 238, 0)])).await;

    let (status, body) = http_get(addr, "/ready").await.unwrap();
    assert_eq!(status, 200, "body: {body}");

    task.abort();
}

#[tokio::test]
async fn not_ready_after_restarting_with_an_old_tip() {
    // After a restart, the tip was mined an hour ago.
    let (task, addr) = start_server_with_tip(chain_tip_metrics_after(&[(0, 3600, 0)])).await;

    let (status, body) = http_get(addr, "/ready").await.unwrap();
    assert_eq!(status, 503, "body: {body}");
    assert!(body.contains("lag=144 blocks"), "body: {body}");

    task.abort();
}

#[test]
fn rate_limiting_drops_bursts() {
    let start = Instant::now();
    let mut num_recent_requests = 0;
    let mut last_request_count_reset_time = start;
    let mut allow_at = |now| {
        allow_request(
            &mut num_recent_requests,
            &mut last_request_count_reset_time,
            || now,
        )
    };

    for window_start in [
        start,
        start + RECENT_REQUEST_INTERVAL + Duration::from_nanos(1),
    ] {
        for _ in 0..MAX_RECENT_REQUESTS {
            assert!(allow_at(window_start));
        }

        assert!(!allow_at(window_start));
        assert!(!allow_at(
            window_start + RECENT_REQUEST_INTERVAL - Duration::from_nanos(1)
        ));
        assert!(!allow_at(window_start + RECENT_REQUEST_INTERVAL));

        // The reset-triggering request is allowed without incrementing the new window's counter.
        assert!(allow_at(
            window_start + RECENT_REQUEST_INTERVAL + Duration::from_nanos(1)
        ));
    }
}

#[tokio::test]
async fn connection_serves_one_request() {
    // Two pipelined requests on a kept-alive connection get one response, so a client can't send
    // requests that the request limit doesn't count.
    let (task, addr) = start_server().await;

    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connect ok");
    stream
        .write_all(
            "GET /healthy HTTP/1.1\r\nHost: localhost\r\n\r\n"
                .repeat(2)
                .as_bytes(),
        )
        .await
        .expect("write ok");

    let mut buf = Vec::new();
    timeout(Duration::from_secs(2), stream.read_to_end(&mut buf))
        .await
        .expect("the server closes the connection after one response")
        .expect("read ok");

    let text = String::from_utf8_lossy(&buf);
    assert_eq!(
        text.matches("HTTP/1.1 200 OK").count(),
        1,
        "responses: {text}"
    );

    task.abort();
}

#[tokio::test]
async fn idle_connection_is_closed() {
    // A client that never sends a request can't hold a connection open.
    let (task, addr) = start_server().await;

    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connect ok");

    let mut buf = [0; 1];
    let read = timeout(HEADER_READ_TIMEOUT * 2, stream.read(&mut buf))
        .await
        .expect("the server closes idle connections");
    assert!(matches!(read, Ok(0) | Err(_)), "unexpected read: {read:?}");

    task.abort();
}

#[tokio::test]
async fn connections_past_the_limit_are_dropped() {
    let (task, addr) = start_server().await;

    // Idle connections hold every slot until they close or time out.
    let mut idle = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        idle.push(
            tokio::net::TcpStream::connect(addr)
                .await
                .expect("connect ok"),
        );
    }

    // The server accepts connections in order, so it drops this one without serving it. Writing
    // and reading can fail once it does.
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connect ok");
    let _ = stream
        .write_all(b"GET /healthy HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await;
    let mut buf = Vec::new();
    let _ = timeout(Duration::from_secs(2), stream.read_to_end(&mut buf))
        .await
        .expect("the server closes connections past the limit");
    assert!(
        !String::from_utf8_lossy(&buf).contains("HTTP/1.1"),
        "a connection past the limit was served"
    );

    // Closing the idle connections frees their slots.
    drop(idle);
    timeout(Duration::from_secs(2), async {
        while !matches!(http_get(addr, "/healthy").await, Some((200, _))) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("closed connections free their slots");

    task.abort();
}
