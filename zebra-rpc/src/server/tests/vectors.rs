//! Fixed test vectors for the RPC server.

// These tests call functions which can take unit arguments if some features aren't enabled.
#![allow(clippy::unit_arg)]

use std::net::{Ipv4Addr, SocketAddrV4};

use tokio::sync::watch;
use tower::buffer::Buffer;

use zebra_chain::{
    chain_sync_status::MockSyncStatus, chain_tip::NoChainTip, parameters::Network::*,
};
use zebra_network::address_book_peers::MockAddressBookPeers;
use zebra_node_services::BoxError;
use zebra_test::mock_service::{MockService, PanicAssertion};

use super::super::*;

use config::rpc::Config;

/// Test that the JSON-RPC server spawns.
#[tokio::test]
async fn rpc_server_spawn_test() {
    rpc_server_spawn().await
}

/// Test if the RPC server will spawn on a randomly generated port.
#[tracing::instrument]
async fn rpc_server_spawn() {
    let _init_guard = zebra_test::init();

    let conf = Config {
        listen_addr: Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0).into()),
        indexer_listen_addr: None,
        lightwalletd_listen_addr: None,
        parallel_cpu_threads: 0,
        debug_force_finished_sync: false,
        cookie_dir: Default::default(),
        enable_cookie_auth: false,
        max_response_body_size: Default::default(),
        ..Default::default()
    };

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut block_verifier_router: MockService<_, _, _, BoxError> =
        MockService::build().for_unit_tests();

    info!("spawning RPC server...");

    let (_tx, rx) = watch::channel(None);
    let (rpc_impl, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        false,
        "RPC test",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        Buffer::new(block_verifier_router.clone(), 1),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    RpcServer::start(rpc_impl, conf)
        .await
        .expect("RPC server should start");

    info!("spawned RPC server, checking services...");

    mempool.expect_no_requests().await;
    read_state.expect_no_requests().await;
    block_verifier_router.expect_no_requests().await;
}

/// Test that the JSON-RPC server spawns on an OS-assigned unallocated port.
#[tokio::test]
async fn rpc_server_spawn_unallocated_port() {
    rpc_spawn_unallocated_port(false).await
}

/// Test that the JSON-RPC server spawns and shuts down on an OS-assigned unallocated port.
#[tokio::test]
async fn rpc_server_spawn_unallocated_port_shutdown() {
    rpc_spawn_unallocated_port(true).await
}

/// Test if the RPC server will spawn on an OS-assigned unallocated port.
///
/// Set `do_shutdown` to true to close the server using the close handle.
#[tracing::instrument]
async fn rpc_spawn_unallocated_port(do_shutdown: bool) {
    let _init_guard = zebra_test::init();

    let port = zebra_test::net::random_unallocated_port();
    #[allow(unknown_lints)]
    #[allow(clippy::bool_to_int_with_if)]
    let conf = Config {
        listen_addr: Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).into()),
        indexer_listen_addr: None,
        lightwalletd_listen_addr: None,
        parallel_cpu_threads: 0,
        debug_force_finished_sync: false,
        cookie_dir: Default::default(),
        enable_cookie_auth: false,
        max_response_body_size: Default::default(),
        ..Default::default()
    };

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut block_verifier_router: MockService<_, _, _, BoxError> =
        MockService::build().for_unit_tests();

    info!("spawning RPC server...");

    let (_tx, rx) = watch::channel(None);
    let (rpc_impl, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        false,
        "RPC test",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        Buffer::new(block_verifier_router.clone(), 1),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let rpc = RpcServer::start(rpc_impl, conf)
        .await
        .expect("server should start");

    info!("spawned RPC server, checking services...");

    mempool.expect_no_requests().await;
    state.expect_no_requests().await;
    read_state.expect_no_requests().await;
    block_verifier_router.expect_no_requests().await;

    if do_shutdown {
        rpc.abort();
    }
}

/// Test that the RPC server rejects an address held by another RPC server.
#[tokio::test]
async fn rpc_server_spawn_port_conflict() {
    let _init_guard = zebra_test::init();

    let mut conf = Config {
        listen_addr: Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0).into()),
        indexer_listen_addr: None,
        lightwalletd_listen_addr: None,
        debug_force_finished_sync: false,
        parallel_cpu_threads: 0,
        cookie_dir: Default::default(),
        enable_cookie_auth: false,
        max_response_body_size: Default::default(),
        ..Default::default()
    };

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut block_verifier_router: MockService<_, _, _, BoxError> =
        MockService::build().for_unit_tests();

    let (_tx, rx) = watch::channel(None);
    let (rpc_impl, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        false,
        "RPC test",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        Buffer::new(block_verifier_router.clone(), 1),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx.clone(),
        None,
    );

    let server = Server::builder()
        .build(conf.listen_addr.expect("the test config enables RPC"))
        .await
        .expect("RPC server should bind");
    conf.listen_addr = Some(
        server
            .local_addr()
            .expect("the RPC server has bound its listener"),
    );
    let _server_handle = server.start(rpc_impl.clone().into_rpc());

    RpcServer::start(rpc_impl, conf)
        .await
        .expect_err("RPC server should not start");

    mempool.expect_no_requests().await;
    state.expect_no_requests().await;
    read_state.expect_no_requests().await;
    block_verifier_router.expect_no_requests().await;
}

/// Sends `body` to the RPC server at `addr` over a plain HTTP/1.1 connection.
///
/// Returns the HTTP status code and the raw response body.
async fn post_raw(addr: std::net::SocketAddr, body: &str) -> (u16, Vec<u8>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("RPC server should accept connections");
    let request = format!(
        "POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("request should be sent");
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .await
        .expect("response should be read");

    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response should have a header block");
    let head = std::str::from_utf8(&response[..split]).expect("headers should be UTF-8");
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|status| status.parse().ok())
        .expect("response should have a status code");
    // The parser below only handles fixed-length bodies.
    assert!(
        !head.to_ascii_lowercase().contains("transfer-encoding"),
        "unexpected chunked response: {head}"
    );

    (status, response[split + 4..].to_vec())
}

/// Parses a JSON response body for end-to-end HTTP compatibility assertions.
fn parse_json_body(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice(body).expect("response body should be JSON")
}

/// Verifies a canonical JSON-RPC 2.0 response and returns it parsed as JSON.
async fn assert_v2_dialect_responses(listen_addr: std::net::SocketAddr) -> serde_json::Value {
    /// A JSON-RPC 2.0 success response; derived deserialization rejects duplicate fields.
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictSuccess {
        jsonrpc: String,
        result: serde_json::Value,
        id: serde_json::Value,
    }

    // 1. A canonical 2.0 request is forwarded unchanged, and so is its response.
    let (status, canonical_raw) = post_raw(
        listen_addr,
        r#"{"jsonrpc":"2.0","method":"validateaddress","params":["x"],"id":1}"#,
    )
    .await;
    assert_eq!(status, 200);
    let strict: StrictSuccess =
        serde_json::from_slice(&canonical_raw).expect("response should have no duplicate fields");
    assert_eq!(strict.jsonrpc, "2.0");
    assert_eq!(strict.id, serde_json::json!(1));
    assert!(
        strict.result.is_object(),
        "unexpected result: {}",
        strict.result
    );
    let canonical = parse_json_body(&canonical_raw);

    // 2. A spaced 2.0 request is re-encoded, and gets the same response.
    let (status, body) = post_raw(
        listen_addr,
        r#"{"jsonrpc": "2.0", "method": "validateaddress", "params": ["x"], "id": 1}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(parse_json_body(&body), canonical);

    canonical["result"].clone()
}

/// Verifies lightwalletd 1.0 and zcash-cli responses against `expected_result`.
async fn assert_v1_dialect_responses(
    listen_addr: std::net::SocketAddr,
    expected_result: &serde_json::Value,
) {
    // 3. A lightwalletd 1.0 request gets a 1.0 response with a null error.
    let (status, body) = post_raw(
        listen_addr,
        r#"{"jsonrpc":"1.0","method":"validateaddress","params":["x"],"id":"lwd"}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        parse_json_body(&body),
        serde_json::json!({"jsonrpc": "1.0", "result": expected_result, "error": null, "id": "lwd"})
    );

    // 4. A zcash-cli request without a version gets a response without a version.
    let (status, body) = post_raw(
        listen_addr,
        r#"{"method":"validateaddress","params":["x"],"id":"cli"}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        parse_json_body(&body),
        serde_json::json!({"result": expected_result, "error": null, "id": "cli"})
    );
}

/// Verifies notification and batch requests against `expected_result`.
async fn assert_notification_and_batch_responses(
    listen_addr: std::net::SocketAddr,
    expected_result: &serde_json::Value,
) {
    // 5. A notification gets jsonrpsee's empty HTTP 200 reply, not a middleware error.
    let (status, body) = post_raw(
        listen_addr,
        r#"{"jsonrpc":"2.0","method":"validateaddress","params":["x"]}"#,
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        body.is_empty(),
        "unexpected body: {}",
        String::from_utf8_lossy(&body)
    );

    // 6. A batch of two canonical requests gets two responses.
    let (status, body) = post_raw(
        listen_addr,
        r#"[{"jsonrpc":"2.0","method":"validateaddress","params":["x"],"id":1},{"jsonrpc":"2.0","method":"validateaddress","params":["x"],"id":2}]"#,
    )
    .await;
    assert_eq!(status, 200);
    let mut batch = parse_json_body(&body)
        .as_array()
        .cloned()
        .expect("batch response should be an array");
    batch.sort_by_key(|response| response["id"].as_u64());
    assert_eq!(
        batch,
        vec![
            serde_json::json!({"jsonrpc": "2.0", "result": expected_result, "id": 1}),
            serde_json::json!({"jsonrpc": "2.0", "result": expected_result, "id": 2}),
        ]
    );
}

/// Test that each client's JSON-RPC dialect round-trips through the real server and its
/// HTTP compatibility middleware.
#[tokio::test]
async fn rpc_server_http_compatibility_end_to_end() {
    let _init_guard = zebra_test::init();

    // `RpcServer::start` doesn't return its bound address, so reserve a free port first.
    let listen_addr = std::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .and_then(|listener| listener.local_addr())
        .expect("a free local port should exist");
    let conf = Config {
        listen_addr: Some(listen_addr),
        indexer_listen_addr: None,
        lightwalletd_listen_addr: None,
        parallel_cpu_threads: 0,
        debug_force_finished_sync: false,
        cookie_dir: Default::default(),
        enable_cookie_auth: false,
        // A zero limit rejects every response, so use the real default.
        max_response_body_size: Config::default().max_response_body_size,
        ..Default::default()
    };

    let mut mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut read_state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let mut block_verifier_router: MockService<_, _, _, BoxError> =
        MockService::build().for_unit_tests();

    let (_tx, rx) = watch::channel(None);
    let (rpc_impl, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        false,
        "RPC test",
        "RPC test",
        Buffer::new(mempool.clone(), 1),
        Buffer::new(state.clone(), 1),
        Buffer::new(read_state.clone(), 1),
        Buffer::new(block_verifier_router.clone(), 1),
        MockSyncStatus::default(),
        NoChainTip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let rpc = RpcServer::start(rpc_impl, conf)
        .await
        .expect("RPC server should start");

    // `validateaddress` needs no service calls and returns a deterministic object.
    let result = assert_v2_dialect_responses(listen_addr).await;
    assert_v1_dialect_responses(listen_addr, &result).await;
    assert_notification_and_batch_responses(listen_addr, &result).await;

    mempool.expect_no_requests().await;
    state.expect_no_requests().await;
    read_state.expect_no_requests().await;
    block_verifier_router.expect_no_requests().await;

    rpc.abort();
}

/// The bound of every wait on a mocked state request, so a missing request fails the test.
const MOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The transparent address queried by the address RPC tests.
const ADDRESS_TEST_ADDR: &str = "t3Vz22vK5z2LcKEdg16Yv4FFneEL1zg9ojd";

/// A mocked read state service.
type MockReadState =
    MockService<zebra_state::ReadRequest, zebra_state::ReadResponse, PanicAssertion, BoxError>;

/// Starts a real RPC server backed by a mocked read state and a mocked chain tip at
/// `tip_height`, and returns its address, the read state mock, and the server handle.
async fn start_address_rpc_server(
    tip_height: zebra_chain::block::Height,
) -> (
    std::net::SocketAddr,
    MockReadState,
    tokio::task::JoinHandle<Result<(), BoxError>>,
) {
    // `RpcServer::start` doesn't return its bound address, so reserve a free port first.
    let listen_addr = std::net::TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .and_then(|listener| listener.local_addr())
        .expect("a free local port should exist");
    let conf = Config {
        listen_addr: Some(listen_addr),
        indexer_listen_addr: None,
        lightwalletd_listen_addr: None,
        parallel_cpu_threads: 0,
        debug_force_finished_sync: false,
        cookie_dir: Default::default(),
        enable_cookie_auth: false,
        max_response_body_size: Config::default().max_response_body_size,
        ..Default::default()
    };

    let mempool: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let state: MockService<_, _, _, BoxError> = MockService::build().for_unit_tests();
    let read_state: MockReadState = MockService::build().for_unit_tests();
    let block_verifier_router: MockService<_, _, _, BoxError> =
        MockService::build().for_unit_tests();

    let (chain_tip, chain_tip_sender) = zebra_chain::chain_tip::mock::MockChainTip::new();
    chain_tip_sender.send_best_tip_height(tip_height);

    let (_tx, rx) = watch::channel(None);
    let (rpc_impl, _) = RpcImpl::new(
        Mainnet,
        Default::default(),
        false,
        "RPC test",
        "RPC test",
        Buffer::new(mempool, 1),
        Buffer::new(state, 1),
        Buffer::new(read_state.clone(), 1),
        Buffer::new(block_verifier_router, 1),
        MockSyncStatus::default(),
        chain_tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    let rpc = RpcServer::start(rpc_impl, conf)
        .await
        .expect("RPC server should start");

    (listen_addr, read_state, rpc)
}

/// Posts a JSON-RPC 2.0 request for `method` with `params`, answers the one read state
/// request it makes with `response`, and returns the JSON-RPC `result`.
async fn post_address_rpc(
    listen_addr: std::net::SocketAddr,
    read_state: &mut MockReadState,
    method: &str,
    params: serde_json::Value,
    expected_request: impl Fn(&zebra_state::ReadRequest) -> bool,
    response: zebra_state::ReadResponse,
) -> serde_json::Value {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": method,
        "params": params,
        "id": 1,
    })
    .to_string();

    let (post, ()) = tokio::join!(
        tokio::time::timeout(MOCK_WAIT, post_raw(listen_addr, &body)),
        async {
            tokio::time::timeout(MOCK_WAIT, read_state.expect_request_that(expected_request))
                .await
                .expect("the RPC should send a read state request")
                .respond(response);
        }
    );

    let (status, body) = post.expect("the RPC server should respond");
    assert_eq!(status, 200);
    let mut response = parse_json_body(&body);
    assert!(
        response.get("error").is_none(),
        "unexpected error: {response}"
    );
    response["result"].take()
}

/// Test that `getaddresstxids` routes `chainInfo` through the real JSON-RPC server, and keeps
/// the legacy array response without it.
#[tokio::test]
async fn rpc_server_getaddresstxids_chain_info_end_to_end() {
    use zebra_chain::{block, transaction};
    use zebra_state::{ReadRequest, ReadResponse, TransactionLocation};

    let _init_guard = zebra_test::init();

    let tip_height = block::Height(100);
    let tip_hash = block::Hash([7; 32]);
    let tx_ids = [transaction::Hash([1; 32]), transaction::Hash([2; 32])];
    let read_response = || ReadResponse::AddressesTransactionIds {
        tx_ids: tx_ids
            .iter()
            .zip(1u32..)
            .map(|(tx_id, height)| {
                (
                    TransactionLocation::from_usize(block::Height(height), 0),
                    *tx_id,
                )
            })
            .collect(),
        tip: Some((tip_height, tip_hash)),
    };
    let is_tx_ids_request =
        |request: &ReadRequest| matches!(request, ReadRequest::TransactionIdsByAddresses { .. });
    let expected_tx_ids: Vec<String> = tx_ids.iter().map(ToString::to_string).collect();

    let (listen_addr, mut read_state, rpc) = start_address_rpc_server(tip_height).await;

    let with_chain_info = post_address_rpc(
        listen_addr,
        &mut read_state,
        "getaddresstxids",
        serde_json::json!([{
            "addresses": [ADDRESS_TEST_ADDR],
            "start": 1,
            "end": 100,
            "chainInfo": true,
        }]),
        is_tx_ids_request,
        read_response(),
    )
    .await;
    assert_eq!(
        with_chain_info,
        serde_json::json!({
            "txids": expected_tx_ids,
            "hash": tip_hash.to_string(),
            "height": 100,
        })
    );

    let legacy = post_address_rpc(
        listen_addr,
        &mut read_state,
        "getaddresstxids",
        serde_json::json!([{
            "addresses": [ADDRESS_TEST_ADDR],
            "start": 1,
            "end": 100,
        }]),
        is_tx_ids_request,
        read_response(),
    )
    .await;
    assert_eq!(legacy, serde_json::json!(expected_tx_ids));

    read_state.expect_no_requests().await;
    rpc.abort();
}

/// Test that `getaddressbalance` routes `chainInfo` through the real JSON-RPC server, and keeps
/// the legacy response shape without it.
#[tokio::test]
async fn rpc_server_getaddressbalance_chain_info_end_to_end() {
    use zebra_chain::{amount::Amount, block};
    use zebra_state::{ReadRequest, ReadResponse};

    let _init_guard = zebra_test::init();

    let tip_height = block::Height(100);
    let tip_hash = block::Hash([7; 32]);
    let read_response = || ReadResponse::AddressBalance {
        balance: Amount::try_from(1_500).expect("valid amount"),
        received: 2_500,
        tip: Some((tip_height, tip_hash)),
    };
    let is_balance_request =
        |request: &ReadRequest| matches!(request, ReadRequest::AddressBalance(_));

    let (listen_addr, mut read_state, rpc) = start_address_rpc_server(tip_height).await;

    let with_chain_info = post_address_rpc(
        listen_addr,
        &mut read_state,
        "getaddressbalance",
        serde_json::json!([{
            "addresses": [ADDRESS_TEST_ADDR],
            "chainInfo": true,
        }]),
        is_balance_request,
        read_response(),
    )
    .await;
    assert_eq!(
        with_chain_info,
        serde_json::json!({
            "balance": 1_500,
            "received": 2_500,
            "hash": tip_hash.to_string(),
            "height": 100,
        })
    );

    for legacy_params in [
        serde_json::json!([{ "addresses": [ADDRESS_TEST_ADDR] }]),
        serde_json::json!([{ "addresses": [ADDRESS_TEST_ADDR], "chainInfo": false }]),
        serde_json::json!([ADDRESS_TEST_ADDR]),
    ] {
        let legacy = post_address_rpc(
            listen_addr,
            &mut read_state,
            "getaddressbalance",
            legacy_params.clone(),
            is_balance_request,
            read_response(),
        )
        .await;
        assert_eq!(
            legacy,
            serde_json::json!({ "balance": 1_500, "received": 2_500 }),
            "legacy request {legacy_params}"
        );
    }

    read_state.expect_no_requests().await;
    rpc.abort();
}
