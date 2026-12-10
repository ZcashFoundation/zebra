//! `lightwalletd`-specific shared code for the `zebrad` tests.
//!
//! # Warning
//!
//! Test functions in this file will not be run.
//! This file is only for test library code.

use std::{
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::Stdio,
};

use tempfile::TempDir;

use zebra_chain::parameters::Network::{self, *};
use zebra_test::{
    command::{test_cmd, Arguments, CommandExt, TestDirExt},
    prelude::*,
};

use color_eyre::eyre::{eyre, WrapErr};
use zebra_rpc::server::OPENED_RPC_ENDPOINT_MSG;
use zebra_state::state_database_format_version_in_code;

use super::{
    cached_state::{
        wait_for_state_version_message, wait_for_state_version_upgrade,
        DATABASE_FORMAT_UPGRADE_IS_LONG,
    },
    config::{parse_listen_addr, read_listen_addr_from_logs, testdir},
    launch::{spawn_zebrad_for_rpc, ZebradTestDirExt, LIGHTWALLETD_STARTUP_DELAY},
    sync::SYNC_FINISHED_REGEX,
    test_type::TestType,
};

#[cfg(feature = "lightwalletd-grpc-tests")]
pub mod send_transaction_test;
#[cfg(feature = "lightwalletd-grpc-tests")]
pub mod sync;
#[cfg(feature = "lightwalletd-grpc-tests")]
pub mod wallet_grpc;
#[cfg(feature = "lightwalletd-grpc-tests")]
pub mod wallet_grpc_test;

/// Optional environment variable that points to a cached lightwalletd state directory.
///
/// - If unset, tests look for a platform-specific default (for example, `~/.cache/lwd` on Linux).
/// - Tests that require a populated lightwalletd cache (currently [`TestType::UpdateCachedState`])
///   return an error if the configured or default cache is missing.
/// - Providing a populated cache can significantly speed up certain tests (for example,
///   the sending-transactions-via-lightwalletd test), by avoiding the initial lightwalletd sync.
pub const LWD_CACHE_DIR: &str = "LWD_CACHE_DIR";

/// Spawns a lightwalletd instance on `network`, connected to `zebrad_rpc_address`,
/// with its gRPC server functionality enabled.
///
/// Expects cached state based on the `test_type`. Use the `LWD_CACHE_DIR`
/// environmental variable to provide an initial state to the lightwalletd instance.
///
/// Returns an error if the required cache or lightwalletd executable is unavailable.
#[tracing::instrument]
pub fn spawn_lightwalletd_for_rpc<S: AsRef<str> + std::fmt::Debug>(
    network: Network,
    test_name: S,
    test_type: TestType,
    zebrad_rpc_address: SocketAddr,
) -> Result<(TestChild<TempDir>, u16)> {
    assert_eq!(network, Mainnet, "this test only supports Mainnet for now");

    let test_name = test_name.as_ref();

    let lightwalletd_state_path = test_type.lightwalletd_state_path(test_name);
    let lightwalletd_dir = testdir()?.with_lightwalletd_config(zebrad_rpc_address)?;

    let (lightwalletd_failure_messages, lightwalletd_ignore_messages) =
        test_type.lightwalletd_failure_messages();

    // Bound the launch check below, so a `lightwalletd` log format change fails quickly instead
    // of blocking for the full test timeout. Never extend a test's own timeout to do it.
    let startup_timeout = LIGHTWALLETD_STARTUP_DELAY.min(test_type.lightwalletd_timeout());

    let (lightwalletd, lightwalletd_rpc_port) =
        lightwalletd_dir.spawn_lightwalletd_child(lightwalletd_state_path, test_type)?;
    let mut lightwalletd = lightwalletd
        .with_timeout(startup_timeout)?
        .with_failure_regex_iter(lightwalletd_failure_messages, lightwalletd_ignore_messages);

    // Wait until `lightwalletd` has launched.
    // This log happens very quickly, so it is ok to block for a short while here.
    //
    // This must match the first line `lightwalletd` logs: `expect_stdout_line_matches` consumes
    // every line up to and including the match, so waiting for a later line here silently
    // swallows the startup logs that callers check for. (lightwalletd v0.4 logged
    // "Starting gRPC server" before the `getblockchaininfo` response, but v0.5 logs it after,
    // which made those checks unreachable until they hit the test timeout.)
    lightwalletd
        .expect_stdout_line_matches(regex::escape("Starting lightwalletd process version"))?;

    // Now that lightwalletd has launched, restore the full timeout for the rest of the test.
    let lightwalletd = lightwalletd.with_timeout(test_type.lightwalletd_timeout())?;

    Ok((lightwalletd, lightwalletd_rpc_port))
}

/// Extension trait for methods on `tempfile::TempDir` for using it as a test
/// directory for `lightwalletd`.
pub trait LightWalletdTestDirExt: ZebradTestDirExt
where
    Self: AsRef<Path> + Sized,
{
    /// Spawn `lightwalletd` with `lightwalletd_state_path`,
    /// as a child process in this test directory,
    /// potentially taking ownership of the tempdir for the duration of the child process.
    ///
    /// Uses `test_type` to determine logging behavior for the state directory.
    ///
    /// Returns the child and its configured gRPC port.
    ///
    /// # Panics
    ///
    /// If there is no lightwalletd config in the test directory.
    fn spawn_lightwalletd_child(
        self,
        lightwalletd_state_path: impl Into<Option<PathBuf>>,
        test_type: TestType,
    ) -> Result<(TestChild<Self>, u16)>;

    /// Create a config file and use it for all subsequently spawned `lightwalletd` processes.
    /// Returns an error if the config already exists.
    ///
    /// If needed:
    ///   - recursively create directories for the config
    fn with_lightwalletd_config(self, zebra_rpc_listener: SocketAddr) -> Result<Self>;
}

impl<T> LightWalletdTestDirExt for T
where
    Self: TestDirExt + AsRef<Path> + Sized,
{
    #[allow(clippy::unwrap_in_result)]
    fn spawn_lightwalletd_child(
        self,
        lightwalletd_state_path: impl Into<Option<PathBuf>>,
        test_type: TestType,
    ) -> Result<(TestChild<Self>, u16)> {
        let test_dir = self.as_ref().to_owned();
        let default_config_path = test_dir.join("lightwalletd-zcash.conf");

        assert!(
            default_config_path.exists(),
            "lightwalletd requires a config"
        );

        // By default, launch a working test instance with logging,
        // and avoid port conflicts.
        let mut args = Arguments::new();

        // the fake zcashd conf we just wrote
        let zcash_conf_path = default_config_path
            .as_path()
            .to_str()
            .expect("Path is valid Unicode");
        args.set_parameter("--zcash-conf-path", zcash_conf_path);

        // the lightwalletd cache directory
        if let Some(lightwalletd_state_path) = lightwalletd_state_path.into() {
            tracing::info!(?lightwalletd_state_path, "using lightwalletd state path");

            // Only inspect the cached data if it is expected to exist already.
            // FullSyncFromGenesis creates this directory, so we skip checking it.
            if !matches!(test_type, TestType::FullSyncFromGenesis) {
                let lwd_cache_dir_path = lightwalletd_state_path.join("db/main");
                let lwd_cache_entries = std::fs::read_dir(&lwd_cache_dir_path)
                    .wrap_err_with(|| {
                        format!(
                            "could not open lightwalletd cache at {}. Set {LWD_CACHE_DIR} to a populated cache.",
                            lwd_cache_dir_path.display()
                        )
                    })?;

                let mut lwd_cache_dir_size = 0;
                for entry_result in lwd_cache_entries {
                    let entry = entry_result.wrap_err_with(|| {
                        format!(
                            "could not read entry in lightwalletd cache at {}",
                            lwd_cache_dir_path.display()
                        )
                    })?;
                    let meta = entry.metadata().wrap_err_with(|| {
                        format!(
                            "could not read metadata for {} in lightwalletd cache",
                            entry.path().display()
                        )
                    })?;
                    lwd_cache_dir_size += meta.len();
                    tracing::info!("{entry:?} entry in lightwalletd cache dir");
                }

                for file_name in ["lengths", "blocks"] {
                    let file_path = lwd_cache_dir_path.join(file_name);
                    let meta = std::fs::metadata(&file_path).wrap_err_with(|| {
                        format!(
                            "missing required lightwalletd cache file {}. Set {LWD_CACHE_DIR} to a populated cache.",
                            file_path.display()
                        )
                    })?;
                    if !meta.is_file() || meta.len() == 0 {
                        return Err(eyre!(
                            "lightwalletd cache file {} is empty or not a regular file. Set {LWD_CACHE_DIR} to a populated cache.",
                            file_path.display()
                        ));
                    }
                }

                tracing::info!("{lwd_cache_dir_size} bytes in lightwalletd cache dir");
            }

            args.set_parameter(
                "--data-dir",
                lightwalletd_state_path
                    .to_str()
                    .expect("path is valid Unicode"),
            );
        } else {
            tracing::info!("using lightwalletd empty state path");
            let empty_state_path = test_dir.join("lightwalletd_state");

            std::fs::create_dir(&empty_state_path)
                .expect("unexpected failure creating lightwalletd state sub-directory");

            args.set_parameter(
                "--data-dir",
                empty_state_path.to_str().expect("path is valid Unicode"),
            );
        }

        // log to standard output
        //
        // TODO: if lightwalletd needs to run on Windows,
        //       work out how to log to the terminal on all platforms
        args.set_parameter("--log-file", "/dev/stdout");

        // The HTTP endpoint is not used by these tests.
        args.set_parameter("--http-bind-addr", "127.0.0.1:0");

        // don't require a TLS certificate for the HTTP server
        args.set_argument("--no-tls-very-insecure");

        // The external server logs its configured address, not its bound address, so clients cannot
        // discover a port-0 listener. Reserve the port until immediately before spawning it.
        // TODO: release-before-spawn still races; use port 0 when upstream reports its address.
        let port_reservation = TcpListener::bind("127.0.0.1:0")?;
        let address = port_reservation.local_addr()?;
        args.set_parameter("--grpc-bind-addr", address.to_string());
        drop(port_reservation);
        let child = test_cmd("lightwalletd", self.as_ref())?
            .args(args.into_arguments())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn2(self, "lightwalletd")
            .wrap_err(
                "could not launch lightwalletd. Install an executable lightwalletd binary on PATH",
            )?;
        Ok((child, address.port()))
    }

    fn with_lightwalletd_config(self, zebra_rpc_listener: SocketAddr) -> Result<Self> {
        use std::fs;

        // zcash/lightwalletd requires rpcuser and rpcpassword, or a zcashd cookie file
        // But when a lightwalletd with this config is used by Zebra,
        // Zebra ignores any authentication and provides access regardless.
        let lightwalletd_config = format!(
            "\
            rpcbind={}\n\
            rpcport={}\n\
            rpcuser=xxxxx
            rpcpassword=xxxxx
            ",
            zebra_rpc_listener.ip(),
            zebra_rpc_listener.port(),
        );

        let dir = self.as_ref();
        fs::create_dir_all(dir)?;

        let config_file = dir.join("lightwalletd-zcash.conf");
        fs::write(config_file, lightwalletd_config.as_bytes())?;

        Ok(self)
    }
}

/// Run a lightwalletd integration test with a configuration for `test_type`.
///
/// Tests that sync `lightwalletd` to the chain tip require the `lightwalletd-grpc-tests` feature`:
/// - [`FullSyncFromGenesis`]
/// - [`UpdateCachedState`]
///
/// # Reliability
///
/// The random ports in this test can cause [rare port conflicts.](#Note on port conflict)
///
/// # Panics
///
/// If the `test_type` requires `--features=lightwalletd-grpc-tests`,
/// but Zebra was not compiled with that feature.
#[tracing::instrument]
pub fn lwd_integration_test(test_type: TestType) -> Result<()> {
    let _init_guard = zebra_test::init();

    // We run these sync tests with a network connection, for better test coverage.
    let use_internet_connection = true;
    let network = Mainnet;
    let test_name = "lwd_integration_test";

    let mut zebrad = spawn_zebrad_for_rpc(
        network.clone(),
        test_name,
        test_type,
        use_internet_connection,
    )?;

    // Store the state version message so we can wait for the upgrade later if needed.
    let state_version_message = wait_for_state_version_message(&mut zebrad)?;

    let state_loaded_regex = if test_type.needs_zebra_cached_state() {
        r"loaded Zebra state cache .*tip.*=.*Height\([0-9]{7}\)"
    } else {
        // Timeout the test if we're somehow accidentally using a cached state
        "loaded Zebra state cache .*tip.*=.*None"
    };

    // Wait for the state to load, for the RPC port, and for a short state upgrade.
    //
    // An upgrade without a migration is marked as done before the state finishes loading,
    // so these logs can appear in any order. Each ordered check discards the earlier
    // lines that don't match it, so they must all be checked together.
    //
    // If incompletely upgraded states get written to the CI cache,
    // change DATABASE_FORMAT_UPGRADE_IS_LONG to true.
    let zebra_rpc_address = if DATABASE_FORMAT_UPGRADE_IS_LONG {
        zebrad.expect_stdout_line_matches(state_loaded_regex)?;

        if test_type.launches_lightwalletd() {
            Some(read_listen_addr_from_logs(
                &mut zebrad,
                OPENED_RPC_ENDPOINT_MSG,
            )?)
        } else {
            None
        }
    } else {
        let mut required_logs = vec![state_loaded_regex.to_string()];
        if test_type.launches_lightwalletd() {
            required_logs.push(OPENED_RPC_ENDPOINT_MSG.to_string());
        }

        let startup_logs = wait_for_state_version_upgrade(
            &mut zebrad,
            &state_version_message,
            state_database_format_version_in_code(),
            required_logs,
        )?;

        if test_type.launches_lightwalletd() {
            let rpc_log = startup_logs
                .iter()
                .find(|line| line.contains(OPENED_RPC_ENDPOINT_MSG))
                .expect("the RPC endpoint log was matched");
            Some(parse_listen_addr(rpc_log, OPENED_RPC_ENDPOINT_MSG)?)
        } else {
            None
        }
    };

    // Wait for zebrad to sync the genesis block before launching lightwalletd,
    // if lightwalletd is launched and zebrad starts with an empty state.
    // This prevents lightwalletd from exiting early due to an empty state.
    if test_type.launches_lightwalletd() && !test_type.needs_zebra_cached_state() {
        tracing::info!(
            ?test_type,
            "waiting for zebrad to sync genesis block before launching lightwalletd...",
        );
        // Wait for zebrad to commit the genesis block to the state.
        // Use the syncer's state tip log message, as the specific commit log might not appear reliably.
        zebrad.expect_stdout_line_matches(
            "starting sync, obtaining new tips state_tip=Some\\(Height\\(0\\)\\)",
        )?;
    }

    // Launch lightwalletd, if needed
    let lightwalletd_and_port = if test_type.launches_lightwalletd() {
        tracing::info!(
            ?zebra_rpc_address,
            "launching lightwalletd connected to zebrad",
        );

        // Launch lightwalletd
        let (lightwalletd, lightwalletd_rpc_port) = spawn_lightwalletd_for_rpc(
            network,
            test_name,
            test_type,
            zebra_rpc_address.expect("lightwalletd test must have RPC port"),
        )?;

        tracing::info!(
            ?lightwalletd_rpc_port,
            "spawned lightwalletd connected to zebrad",
        );

        // Check that `lightwalletd` is calling the expected Zebra RPCs

        // getblockchaininfo
        //
        // This is a startup log, so bound it the same way `spawn_lightwalletd_for_rpc` bounds
        // the launch log, instead of leaving it on the full test timeout.
        let mut lightwalletd = lightwalletd
            .with_timeout(LIGHTWALLETD_STARTUP_DELAY.min(test_type.lightwalletd_timeout()))?;

        if test_type.needs_zebra_cached_state() {
            lightwalletd.expect_stdout_line_matches(
                "Got sapling height 419200 block height [0-9]{7} chain main branchID [0-9a-f]{8}",
            )?;
        } else {
            // Timeout the test if we're somehow accidentally using a cached state in our temp dir
            lightwalletd.expect_stdout_line_matches(
                "Got sapling height 419200 block height [0-9]{1,6} chain main branchID 00000000",
            )?;
        }

        // Restore the full timeout: reading a cached lightwalletd state from disk, and waiting
        // for Zebra to supply the next block, can both take much longer than the launch logs.
        let mut lightwalletd = lightwalletd.with_timeout(test_type.lightwalletd_timeout())?;

        if test_type.needs_lightwalletd_cached_state() {
            lightwalletd
                .expect_stdout_line_matches("Done reading [0-9]{7} blocks from disk cache")?;
        } else if !test_type.allow_lightwalletd_cached_state() {
            // Timeout the test if we're somehow accidentally using a cached state in our temp dir
            lightwalletd.expect_stdout_line_matches("Done reading 0 blocks from disk cache")?;
        }

        // getblock from genesis (lightwalletd v0.5+ indexes blocks starting at height 0):
        // lightwalletd either ingests blocks already in Zebra's state or waits for the next block.
        if !test_type.allow_lightwalletd_cached_state() {
            lightwalletd
                .expect_stdout_line_matches("([Aa]dding block to cache)|([Ww]aiting for block)")?;
        }

        Some((lightwalletd, lightwalletd_rpc_port))
    } else {
        None
    };

    // Wait for zebrad and lightwalletd to sync, if needed.
    let (mut zebrad, lightwalletd) = if test_type.needs_zebra_cached_state() {
        if let Some((lightwalletd, lightwalletd_rpc_port)) = lightwalletd_and_port {
            #[cfg(feature = "lightwalletd-grpc-tests")]
            {
                use super::lightwalletd::sync::wait_for_zebrad_and_lightwalletd_sync;

                tracing::info!(
                    ?lightwalletd_rpc_port,
                    "waiting for zebrad and lightwalletd to sync...",
                );

                let (lightwalletd, mut zebrad) = wait_for_zebrad_and_lightwalletd_sync(
                    lightwalletd,
                    lightwalletd_rpc_port,
                    zebrad,
                    zebra_rpc_address.expect("lightwalletd test must have RPC port"),
                    test_type,
                    // We want to wait for the mempool and network for better coverage
                    true,
                    use_internet_connection,
                )?;

                // Wait for the state to upgrade, if the upgrade is long.
                // If this line hangs, change DATABASE_FORMAT_UPGRADE_IS_LONG to false,
                // or combine "wait for sync" with "wait for state version upgrade".
                if DATABASE_FORMAT_UPGRADE_IS_LONG {
                    wait_for_state_version_upgrade(
                        &mut zebrad,
                        &state_version_message,
                        state_database_format_version_in_code(),
                        None,
                    )?;
                }

                (zebrad, Some(lightwalletd))
            }

            #[cfg(not(feature = "lightwalletd-grpc-tests"))]
            panic!(
                "the {test_type:?} test requires `cargo test --feature lightwalletd-grpc-tests`\n\
                 zebrad: {zebrad:?}\n\
                 lightwalletd: {lightwalletd:?}\n\
                 lightwalletd_rpc_port: {lightwalletd_rpc_port:?}"
            );
        } else {
            // We're just syncing Zebra, so there's no lightwalletd to check
            tracing::info!(?test_type, "waiting for zebrad to sync to the tip");
            zebrad.expect_stdout_line_matches(SYNC_FINISHED_REGEX)?;

            // Wait for the state to upgrade, if the upgrade is long.
            // If this line hangs, change DATABASE_FORMAT_UPGRADE_IS_LONG to false.
            if DATABASE_FORMAT_UPGRADE_IS_LONG {
                wait_for_state_version_upgrade(
                    &mut zebrad,
                    &state_version_message,
                    state_database_format_version_in_code(),
                    None,
                )?;
            }

            (zebrad, None)
        }
    } else {
        let lightwalletd = lightwalletd_and_port.map(|(lightwalletd, _port)| lightwalletd);

        // We don't have a cached state, so we don't do any tip checks for Zebra or lightwalletd
        (zebrad, lightwalletd)
    };

    tracing::info!(
        ?test_type,
        "cleaning up child processes and checking for errors",
    );

    // Cleanup both processes
    //
    // If the test fails here, see the [note on port conflict](#Note on port conflict)
    //
    // zcash/lightwalletd exits by itself, but
    // adityapk00/lightwalletd keeps on going, so it gets killed by the test harness.
    zebrad.kill(false)?;

    if let Some(mut lightwalletd) = lightwalletd {
        lightwalletd.kill(false)?;

        let lightwalletd_output = lightwalletd.wait_with_output()?.assert_failure()?;

        lightwalletd_output
            .assert_was_killed()
            .wrap_err("Possible port conflict. Are there other zebrad tests running?")?;
    }

    let zebrad_output = zebrad.wait_with_output()?.assert_failure()?;

    zebrad_output
        .assert_was_killed()
        .wrap_err("Possible port conflict. Are there other zebrad tests running?")?;

    Ok(())
}
