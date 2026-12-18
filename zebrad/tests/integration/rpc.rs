use color_eyre::eyre::Result;

use zebra_chain::parameters::Network::*;
use zebra_rpc::server::OPENED_RPC_ENDPOINT_MSG;
use zebra_test::{args, prelude::*};

use crate::common::{
    config::{os_assigned_rpc_port_config, read_listen_addr_from_logs, testdir},
    launch::{ZebradTestDirExt, LAUNCH_DELAY},
};

// Used by metrics_endpoint and tracing_endpoint (feature gated).
#[cfg(any(feature = "prometheus", feature = "filter-reload"))]
use crate::common::config::default_test_config;

#[tokio::test]
#[cfg(feature = "prometheus")]
async fn metrics_endpoint() -> Result<()> {
    use std::time::Duration;

    use color_eyre::eyre::eyre;

    /// How long to wait for the first process metrics sample after the endpoint opens.
    const PROCESS_METRICS_TIMEOUT: Duration = Duration::from_secs(10);
    // Zebra doesn't record process metrics on Windows.
    #[cfg(not(windows))]
    const PROCESS_METRICS_TYPE_LINE: &str = "# TYPE process_resident_memory_bytes gauge";
    #[cfg(windows)]
    const PROCESS_METRICS_TYPE_LINE: &str = "# TYPE zebrad_build_info counter";

    let _init_guard = zebra_test::init();

    // TODO: exporter hides its bound address; this handoff can race until it accepts a listener.
    // Keep the reservation through config writing, then release it immediately before spawning.
    let reservation = std::net::TcpListener::bind("127.0.0.1:0")?;
    let endpoint = reservation.local_addr()?;

    // Write a configuration that has metrics endpoint_addr set
    let mut config = default_test_config(&Mainnet);
    config.network.cache_dir = false.into();
    config.metrics.endpoint_addr = Some(endpoint);

    let dir = testdir()?.with_config(&mut config)?;
    drop(reservation);
    let mut child = dir
        .spawn_child(args!["start"])?
        .with_timeout(LAUNCH_DELAY)?;
    let endpoint = read_listen_addr_from_logs(&mut child, "Opened metrics endpoint at ")?;
    let url = format!("http://{endpoint}");

    // Create an http client
    let client = reqwest::Client::builder().timeout(LAUNCH_DELAY).build()?;

    // The endpoint opens before the first process sample is recorded, so poll until it appears.
    let body = tokio::time::timeout(PROCESS_METRICS_TIMEOUT, async {
        loop {
            let res = client.get(&url).send().await?.error_for_status()?;
            let body = res.bytes().await?;
            if String::from_utf8_lossy(&body).contains(PROCESS_METRICS_TYPE_LINE) {
                return Ok::<_, reqwest::Error>(body);
            }

            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .map_err(|_| {
        eyre!("metrics endpoint did not report process metrics within {PROCESS_METRICS_TIMEOUT:?}")
    })
    .and_then(|body| body.map_err(Into::into));
    let (body, mut child) = child.kill_on_error(body)?;
    child.kill(false)?;

    let output = child.wait_with_output()?;
    let output = output.assert_failure()?;

    output.any_output_line_contains(
        "# TYPE zebrad_build_info counter",
        &body,
        "metrics exporter response",
        "the metrics response header",
    )?;
    std::str::from_utf8(&body).expect("unexpected invalid UTF-8 in metrics exporter response");

    output.any_output_line_contains(
        "# HELP zebrad_build_info ",
        &body,
        "metrics exporter response",
        "the build info description",
    )?;

    output.any_output_line_contains(
        "commit=\"",
        &body,
        "metrics exporter response",
        "the build info commit label",
    )?;

    #[cfg(not(windows))]
    {
        output.any_output_line_contains(
            PROCESS_METRICS_TYPE_LINE,
            &body,
            "metrics exporter response",
            "the process metrics",
        )?;

        output.any_output_line_contains(
            "# TYPE process_cpu_seconds_total counter",
            &body,
            "metrics exporter response",
            "the standard CPU time counter",
        )?;
    }

    output.assert_was_killed()?;

    Ok(())
}

/// Test that each JSON-RPC request adds one to its method's request count and request duration
/// count on the metrics endpoint, and leaves another method's request count unchanged.
#[tokio::test]
#[cfg(feature = "prometheus")]
async fn metrics_endpoint_counts_each_rpc_request() -> Result<()> {
    use color_eyre::eyre::eyre;
    use zebra_node_services::rpc_client::RpcRequestClient;

    const GETINFO: &str = r#"method="getinfo""#;
    const VALIDATEADDRESS: &str = r#"method="validateaddress""#;
    const SUCCESS: &str = r#"status="success""#;

    /// Returns the value of the `name` series with exactly `labels`, in any order, in the
    /// exported `metrics`, or zero if the series isn't exported.
    fn exported_count(metrics: &str, name: &str, labels: &[&str]) -> u64 {
        let mut labels = labels.to_vec();
        labels.sort_unstable();

        metrics
            .lines()
            .filter_map(|line| line.strip_prefix(name)?.strip_prefix('{')?.split_once("} "))
            .find(|(series_labels, _)| {
                let mut series_labels: Vec<&str> = series_labels.split(',').collect();
                series_labels.sort_unstable();
                series_labels == labels
            })
            .map_or(0, |(_, count)| {
                count
                    .parse()
                    .expect("the exporter renders counters and histogram counts as whole numbers")
            })
    }

    /// Returns the metrics that the endpoint at `url` exports.
    async fn scrape(client: &reqwest::Client, url: &str) -> reqwest::Result<String> {
        client
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await
    }

    let _init_guard = zebra_test::init();

    // The exporter hides its bound address, so reserve a port for it, like `metrics_endpoint`.
    let reservation = std::net::TcpListener::bind("127.0.0.1:0")?;
    let metrics_addr = reservation.local_addr()?;

    let mut config = os_assigned_rpc_port_config(false, &Mainnet)?;
    config.network.cache_dir = false.into();
    config.metrics.endpoint_addr = Some(metrics_addr);

    let dir = testdir()?.with_config(&mut config)?;
    drop(reservation);
    let mut child = dir
        .spawn_child(args!["start"])?
        .with_timeout(LAUNCH_DELAY)?;

    // Reading a log line skips the lines before it, and the metrics endpoint opens first.
    read_listen_addr_from_logs(&mut child, "Opened metrics endpoint at ")?;
    let rpc_address = read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?;

    let rpc = RpcRequestClient::new(rpc_address);
    let client = reqwest::Client::builder().timeout(LAUNCH_DELAY).build()?;
    let metrics_url = format!("http://{metrics_addr}");

    let checks = async {
        // Count a request to another method, which the getinfo requests must leave unchanged.
        rpc.json_result_from_call::<serde_json::Value>("validateaddress", r#"["x"]"#)
            .await
            .map_err(|err| eyre!(err))?;

        let metrics = scrape(&client, &metrics_url).await?;
        let other_requests =
            exported_count(&metrics, "rpc_requests_total", &[VALIDATEADDRESS, SUCCESS]);
        assert!(
            other_requests > 0,
            "the validateaddress request is counted:\n{metrics}",
        );
        let mut requests = exported_count(&metrics, "rpc_requests_total", &[GETINFO, SUCCESS]);
        let mut durations =
            exported_count(&metrics, "rpc_request_duration_seconds_count", &[GETINFO]);

        // Send each request on its own, not in a batch.
        for _ in 0..2 {
            rpc.json_result_from_call::<serde_json::Value>("getinfo", "[]")
                .await
                .map_err(|err| eyre!(err))?;
            requests += 1;
            durations += 1;

            let metrics = scrape(&client, &metrics_url).await?;
            assert_eq!(
                exported_count(&metrics, "rpc_requests_total", &[GETINFO, SUCCESS]),
                requests,
                "each getinfo request adds one to its request count:\n{metrics}",
            );
            assert_eq!(
                exported_count(&metrics, "rpc_request_duration_seconds_count", &[GETINFO]),
                durations,
                "each getinfo request adds one to its request duration count:\n{metrics}",
            );
            assert_eq!(
                exported_count(&metrics, "rpc_requests_total", &[VALIDATEADDRESS, SUCCESS]),
                other_requests,
                "getinfo requests leave the validateaddress request count unchanged:\n{metrics}",
            );
        }

        Ok::<_, color_eyre::Report>(())
    }
    .await;
    let ((), mut child) = child.kill_on_error(checks)?;
    child.kill(false)?;

    let output = child.wait_with_output()?;
    let output = output.assert_failure()?;
    output.assert_was_killed()?;

    Ok(())
}

#[cfg(feature = "filter-reload")]
#[tokio::test]
async fn tracing_endpoint() -> Result<()> {
    let _init_guard = zebra_test::init();

    // Write a configuration that has tracing endpoint_addr option set
    let mut config = default_test_config(&Mainnet);
    config.network.cache_dir = false.into();
    config.tracing.endpoint_addr = Some("127.0.0.1:0".parse()?);

    let dir = testdir()?.with_config(&mut config)?;
    let mut child = dir
        .spawn_child(args!["start"])?
        .with_timeout(LAUNCH_DELAY)?;
    let endpoint = read_listen_addr_from_logs(&mut child, "Opened tracing endpoint at ")?;
    let url_default = format!("http://{endpoint}");
    let url_filter = format!("{url_default}/filter");

    // Create an http client
    let client = reqwest::Client::builder().timeout(LAUNCH_DELAY).build()?;

    // Test tracing endpoint
    let res = client.get(url_default).send().await;
    let (res, child) = child.kill_on_error(res)?;
    assert!(res.status().is_success());

    // Get the body of the response
    let body = res.bytes().await;
    let (body, child) = child.kill_on_error(body)?;

    // Set a filter and make sure it was changed
    let post = client.post(&url_filter).body("zebrad=debug").send().await;
    let (_post, child) = child.kill_on_error(post)?;

    let tracing_res = client.get(url_filter).send().await;

    let (tracing_res, child) = child.kill_on_error(tracing_res)?;
    assert!(tracing_res.status().is_success());

    // Get the body of the response
    let tracing_body = tracing_res.bytes().await;
    let (tracing_body, mut child) = child.kill_on_error(tracing_body)?;

    child.kill(false)?;

    let output = child.wait_with_output()?;
    let output = output.assert_failure()?;

    // Make sure the endpoint header is correct
    // The header is split over two lines. But we don't want to require line
    // breaks at a specific word, so we run two checks for different substrings.

    output.any_output_line_contains(
        "HTTP endpoint allows dynamic control of the filter",
        &body,
        "tracing filter endpoint response",
        "the tracing response header",
    )?;
    output.any_output_line_contains(
        "tracing events",
        &body,
        "tracing filter endpoint response",
        "the tracing response header",
    )?;
    std::str::from_utf8(&tracing_body)
        .expect("unexpected invalid UTF-8 in tracing filter response");

    // Make sure endpoint requests change the filter
    output.any_output_line_contains(
        "zebrad=debug",
        &tracing_body,
        "tracing filter endpoint response",
        "the modified tracing filter",
    )?;
    std::str::from_utf8(&tracing_body)
        .expect("unexpected invalid UTF-8 in modified tracing filter response");

    output.assert_was_killed()?;

    Ok(())
}

/// Test that the JSON-RPC endpoint responds to a request,
/// when configured with a single thread.
#[tokio::test]
async fn rpc_endpoint_single_thread() -> Result<()> {
    rpc_endpoint(false).await
}

/// Test that the JSON-RPC endpoint responds to a request,
/// when configured with multiple threads.
#[tokio::test]
async fn rpc_endpoint_parallel_threads() -> Result<()> {
    rpc_endpoint(true).await
}

/// Test that the JSON-RPC endpoint responds to a request.
///
/// Set `parallel_cpu_threads` to true to auto-configure based on the number of CPU cores.
#[tracing::instrument]
async fn rpc_endpoint(parallel_cpu_threads: bool) -> Result<()> {
    use serde_json::Value;
    use zebra_node_services::rpc_client::RpcRequestClient;

    let _init_guard = zebra_test::init();
    // Write a configuration that has RPC listen_addr set
    let mut config = os_assigned_rpc_port_config(parallel_cpu_threads, &Mainnet)?;
    config.network.cache_dir = false.into();

    let dir = testdir()?.with_config(&mut config)?;
    let mut child = dir
        .spawn_child(args!["start"])?
        .with_timeout(LAUNCH_DELAY)?;

    // Wait until port is open.
    let rpc_address = read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?;
    // Create an http client
    let client = RpcRequestClient::new(rpc_address);

    // Make the call to the `getinfo` RPC method
    let res = client.call("getinfo", "[]".to_string()).await?;

    // Test rpc endpoint response
    assert!(res.status().is_success());

    let body = res.bytes().await;
    let (body, mut child) = child.kill_on_error(body)?;

    let parsed: Value = serde_json::from_slice(&body)?;

    // Check that we have at least 4 characters in the `build` field.
    let build = parsed["result"]["build"].as_str().unwrap();
    assert!(build.len() > 4, "Got {build}");

    // Check that the `subversion` field has "Zebra" in it.
    let subversion = parsed["result"]["subversion"].as_str().unwrap();
    assert!(subversion.contains("Zebra"), "Got {subversion}");

    child.kill(false)?;

    let output = child.wait_with_output()?;
    let output = output.assert_failure()?;

    output.assert_was_killed()?;

    Ok(())
}

/// Test that the JSON-RPC endpoint requires the static user and password when they are
/// configured, and that they replace the cookie even with cookie authentication enabled.
#[tokio::test]
async fn rpc_endpoint_static_credentials() -> Result<()> {
    use reqwest::StatusCode;

    const PASSWORD: &str = "s3cret:with:colons";

    let _init_guard = zebra_test::init();
    let mut config = os_assigned_rpc_port_config(false, &Mainnet)?;
    config.network.cache_dir = false.into();

    let dir = testdir()?;
    let password_file = dir.path().join("rpc_password");
    std::fs::write(&password_file, format!("{PASSWORD}\n"))?;
    let cookie_path = dir.path().join(".cookie");
    config.rpc.rpc_user = Some("zebra".to_string());
    config.rpc.rpc_password_file = Some(password_file);
    config.rpc.enable_cookie_auth = true;
    config.rpc.cookie_dir = dir.path().to_path_buf();

    let mut child = dir
        .with_config(&mut config)?
        .spawn_child(args!["start"])?
        .with_timeout(LAUNCH_DELAY)?;
    let rpc_address = read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?;

    let client = reqwest::Client::builder().timeout(LAUNCH_DELAY).build()?;
    let checks = async {
        for (credentials, expected) in [
            (None, StatusCode::UNAUTHORIZED),
            (Some(("zebra", "wrong")), StatusCode::UNAUTHORIZED),
            (Some(("other", PASSWORD)), StatusCode::UNAUTHORIZED),
            (Some(("zebra", PASSWORD)), StatusCode::OK),
        ] {
            let mut request = client
                .post(format!("http://{rpc_address}"))
                .header("Content-Type", "application/json")
                .body(r#"{"jsonrpc":"2.0","method":"getinfo","params":[],"id":1}"#);
            if let Some((user, password)) = credentials {
                request = request.basic_auth(user, Some(password));
            }
            let response = request.send().await?;
            assert_eq!(response.status(), expected);
            if expected == StatusCode::OK {
                let body: serde_json::Value = serde_json::from_slice(&response.bytes().await?)?;
                assert!(body["result"].is_object());
            } else {
                assert_eq!(
                    response.headers()[reqwest::header::WWW_AUTHENTICATE],
                    r#"Basic realm="jsonrpc""#
                );
            }
        }
        Result::<()>::Ok(())
    }
    .await;
    let ((), mut child) = child.kill_on_error(checks)?;
    child.kill(false)?;
    assert!(
        !cookie_path.exists(),
        "static credentials should replace the cookie"
    );

    let output = child.wait_with_output()?;
    let output = output.assert_failure()?;
    output.assert_was_killed()?;

    Ok(())
}

/// Test that `zebrad` exits with an error naming the missing field, instead of panicking,
/// when the RPC server has a static user but no password.
#[test]
fn rpc_endpoint_static_credentials_require_password() -> Result<()> {
    let _init_guard = zebra_test::init();
    let mut config = os_assigned_rpc_port_config(false, &Mainnet)?;
    config.network.cache_dir = false.into();
    config.rpc.rpc_user = Some("zebra".to_string());

    let output = testdir()?
        .with_config(&mut config)?
        .spawn_child(args!["start"])?
        .with_timeout(LAUNCH_DELAY)?
        .wait_with_output()?;

    output.stdout_line_contains(
        "rpc.rpc_user is set, but neither rpc.rpc_password nor rpc.rpc_password_file is",
    )?;
    output.assert_failure()?.assert_was_not_killed()?;

    Ok(())
}

/// Test that the JSON-RPC endpoint responds to requests with different content types.
///
/// This test ensures that the curl examples of zcashd rpc methods will also work in Zebra.
///
/// https://zcash.github.io/rpc/getblockchaininfo.html
#[tokio::test]
async fn rpc_endpoint_client_content_type() -> Result<()> {
    use zebra_node_services::rpc_client::RpcRequestClient;

    let _init_guard = zebra_test::init();
    // Write a configuration that has RPC listen_addr set
    let mut config = os_assigned_rpc_port_config(true, &Mainnet)?;
    config.network.cache_dir = false.into();

    let dir = testdir()?.with_config(&mut config)?;
    let mut child = dir
        .spawn_child(args!["start"])?
        .with_timeout(LAUNCH_DELAY)?;

    // Wait until port is open.
    let rpc_address = read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?;

    // Create an http client
    let client = RpcRequestClient::new(rpc_address);

    // Call to `getinfo` RPC method with a no content type.
    let res = client
        .call_with_no_content_type("getinfo", "[]".to_string())
        .await?;

    // Zebra will insert valid `application/json` content type and succeed.
    assert!(res.status().is_success());

    // Call to `getinfo` RPC method with a `text/plain`.
    let res = client
        .call_with_content_type("getinfo", "[]".to_string(), "text/plain".to_string())
        .await?;

    // Zebra will replace to the valid `application/json` content type and succeed.
    assert!(res.status().is_success());

    // Call to `getinfo` RPC method with a `text/plain` content type as the zcashd rpc docs.
    let res = client
        .call_with_content_type("getinfo", "[]".to_string(), "text/plain;".to_string())
        .await?;

    // Zebra will replace to the valid `application/json` content type and succeed.
    assert!(res.status().is_success());

    // Call to `getinfo` RPC method with a `text/plain; other string` content type.
    let res = client
        .call_with_content_type(
            "getinfo",
            "[]".to_string(),
            "text/plain; other string".to_string(),
        )
        .await?;

    // Zebra will replace to the valid `application/json` content type and succeed.
    assert!(res.status().is_success());

    // Call to `getinfo` RPC method with a valid `application/json` content type.
    let res = client
        .call_with_content_type("getinfo", "[]".to_string(), "application/json".to_string())
        .await?;

    // Zebra will not replace valid content type and succeed.
    assert!(res.status().is_success());

    // Call to `getinfo` RPC method with invalid string as content type.
    let res = client
        .call_with_content_type("getinfo", "[]".to_string(), "whatever".to_string())
        .await?;

    // Zebra will not replace unrecognized content type and fail.
    assert!(res.status().is_client_error());

    Ok(())
}
