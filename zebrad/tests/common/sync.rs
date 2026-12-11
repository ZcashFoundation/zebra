//! `zebrad` sync-specific shared code for the `zebrad` tests.
//!
//! # Warning
//!
//! Test functions in this file will not be run.
//! This file is only for test library code.

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use indexmap::IndexSet;
use tempfile::TempDir;
use tower::{service_fn, BoxError};

use zebra_chain::{
    block::{Block, Height},
    chain_tip::NoChainTip,
    parameters::Network,
    serialization::ZcashDeserializeInto,
};
use zebra_network::{AddressBook, InventoryResponse, Request, Response};
use zebra_rpc::server::OPENED_RPC_ENDPOINT_MSG;
use zebrad::{components::sync, config::ZebradConfig};

use color_eyre::eyre::eyre;
use zebra_test::{args, prelude::*};

use super::{
    config::{live_peers, parse_listen_addr, persistent_test_config, testdir, use_live_peers},
    launch::ZebradTestDirExt,
};

pub const TINY_CHECKPOINT_TEST_HEIGHT: Height = Height(0);
pub const MEDIUM_CHECKPOINT_TEST_HEIGHT: Height =
    Height(zebra_consensus::MAX_CHECKPOINT_HEIGHT_GAP as u32);
pub const LARGE_CHECKPOINT_TEST_HEIGHT: Height =
    Height((zebra_consensus::MAX_CHECKPOINT_HEIGHT_GAP * 2) as u32);

pub const STOP_AT_HEIGHT_REGEX: &str = "stopping at configured height";

/// The text that should be logged when Zebra's initial sync finishes at the estimated chain tip.
///
/// This message is only logged if:
/// - we have reached the estimated chain tip,
/// - we have synced all known checkpoints,
/// - the syncer has stopped downloading lots of blocks, and
/// - we are regularly downloading some blocks via the syncer or block gossip.
///
/// The trailing `\.` is required, so the regex finds the fractional percentage,
/// and the other integers on that line are ignored.
pub const SYNC_FINISHED_REGEX: &str =
    r"finished initial sync to chain tip, using gossiped blocks .*sync_percent.*=.*100\.";

/// The text that should be logged every time Zebra checks the sync progress.
#[cfg(feature = "lightwalletd-grpc-tests")]
pub const SYNC_PROGRESS_REGEX: &str = r"sync_percent";

/// The text that should be logged when Zebra loads its compiled-in checkpoints.
#[cfg(feature = "zebra-checkpoints")]
pub const CHECKPOINT_VERIFIER_REGEX: &str =
    r"initializing block verifier router.*max_checkpoint_height.*=.*Height";

/// The maximum amount of time Zebra should take to reload after shutting down.
///
/// This should only take a second, but sometimes CI VMs or RocksDB can be slow.
pub const STOP_ON_LOAD_TIMEOUT: Duration = Duration::from_secs(10);

/// The maximum amount of time Zebra should take to sync a few hundred blocks.
///
/// Usually the small checkpoint is much shorter than this.
//
// Temporarily increased to 4 minutes to get more diagnostic info in failed tests.
// TODO: reduce to 120 when #6506 is fixed
pub const TINY_CHECKPOINT_TIMEOUT: Duration = Duration::from_secs(240);

/// The maximum amount of time Zebra should take to sync a thousand blocks.
//
// Temporarily increased to 8 minutes due to sync performance issues.
pub const LARGE_CHECKPOINT_TIMEOUT: Duration = Duration::from_secs(480);

/// The maximum time to wait for Zebrad to synchronize up to the chain tip starting from a
/// partially synchronized state.
///
/// The partially synchronized state is expected to be close to the tip, so this timeout can be
/// lower than what's expected for a full synchronization. However, a value that's too short may
/// cause the test to fail.
pub const FINISH_PARTIAL_SYNC_TIMEOUT: Duration = Duration::from_secs(11 * 60 * 60);

/// The maximum time to wait for Zebrad to synchronize up to the chain tip starting from the
/// genesis block.
pub const FINISH_FULL_SYNC_TIMEOUT: Duration = Duration::from_secs(72 * 60 * 60);

/// The test sync height where we switch to using the default lookahead limit.
///
/// Most tests only download a few blocks. So tests default to the minimum lookahead limit,
/// to avoid downloading extra blocks, and slowing down the test.
///
/// But if we're going to be downloading lots of blocks, we use the default lookahead limit,
/// so that the sync is faster. This can increase the RAM needed for tests.
pub const MIN_HEIGHT_FOR_DEFAULT_LOOKAHEAD: Height =
    Height(3 * sync::DEFAULT_CHECKPOINT_CONCURRENCY_LIMIT as u32);

/// What the expected behavior of the mempool is for a test that uses [`sync_until`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum MempoolBehavior {
    /// The mempool should be forced to activate at a certain height, for debug purposes.
    ///
    /// [`sync_until`] will kill `zebrad` after it logs mempool activation,
    /// then the `stop_regex`.
    ForceActivationAt(Height),

    /// The mempool should be automatically activated.
    ///
    /// [`sync_until`] will kill `zebrad` after it logs mempool activation,
    /// then the `stop_regex`.
    #[allow(dead_code)]
    ShouldAutomaticallyActivate,

    /// The mempool should not become active during the test.
    ///
    /// # Correctness
    ///
    /// Unlike the other mempool behaviours, `zebrad` must stop after logging the stop regex,
    /// without being killed by [`sync_until`] test harness.
    ///
    /// Since it needs to collect all the output,
    /// the test harness can't kill `zebrad` after it logs the `stop_regex`.
    ShouldNotActivate,
}

impl MempoolBehavior {
    /// Return the height value that the mempool should be enabled at, if available.
    pub fn enable_at_height(&self) -> Option<u32> {
        match self {
            MempoolBehavior::ForceActivationAt(height) => Some(height.0),
            MempoolBehavior::ShouldAutomaticallyActivate | MempoolBehavior::ShouldNotActivate => {
                None
            }
        }
    }

    /// Returns `true` if the mempool should activate,
    /// either by forced or automatic activation.
    pub fn require_activation(&self) -> bool {
        self.require_forced_activation() || self.require_automatic_activation()
    }

    /// Returns `true` if the mempool should be forcefully activated at a specified height.
    pub fn require_forced_activation(&self) -> bool {
        matches!(self, MempoolBehavior::ForceActivationAt(_))
    }

    /// Returns `true` if the mempool should automatically activate.
    pub fn require_automatic_activation(&self) -> bool {
        matches!(self, MempoolBehavior::ShouldAutomaticallyActivate)
    }

    /// Returns `true` if the mempool should not activate.
    #[allow(dead_code)]
    pub fn require_no_activation(&self) -> bool {
        matches!(self, MempoolBehavior::ShouldNotActivate)
    }
}

/// Sync on `network` until `zebrad` reaches `height`, or until it logs `stop_regex`.
///
/// If `stop_regex` is encountered before the process exits, kills the
/// process, and mark the test as successful, even if `height` has not
/// been reached. To disable the height limit, and just stop at `stop_regex`,
/// use `Height::MAX` for the `height`.
///
/// # Test Settings
///
/// If `reuse_tempdir` is supplied, use it as the test's temporary directory.
///
/// Configures `zebrad` to debug-enable the mempool based on `mempool_behavior`,
/// then check the logs for the expected `mempool_behavior`.
///
/// If `checkpoint_sync` is true, configures `zebrad` to use as many checkpoints as possible.
/// If it is false, only use the mandatory checkpoints.
///
/// If `check_legacy_chain` is true, make sure the logs contain the legacy chain check.
///
/// Requires access to live network peers.
///
/// # Test Status
///
/// On success, returns the associated `TempDir`. Returns an error if
/// the child exits or `timeout` elapses before `stop_regex` is found.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip(reuse_tempdir))]
pub fn sync_until(
    height: Height,
    network: &Network,
    stop_regex: &str,
    timeout: Duration,
    // Test Settings
    // TODO: turn these into an argument struct
    reuse_tempdir: impl Into<Option<TempDir>>,
    mempool_behavior: MempoolBehavior,
    checkpoint_sync: bool,
    check_legacy_chain: bool,
) -> Result<TempDir> {
    sync_until_with_peers(
        height,
        network,
        stop_regex,
        timeout,
        reuse_tempdir,
        mempool_behavior,
        checkpoint_sync,
        check_legacy_chain,
        live_peers(network),
    )
}

/// Sync on `network` until `zebrad` reaches `height`, or until it logs `stop_regex`,
/// connecting only to `initial_peers`.
///
/// [`sync_until`] passes the default DNS seeders for `network`. Tests that pass local peers don't
/// depend on live network peers.
///
/// With [`MempoolBehavior::ShouldNotActivate`], `zebrad` has to exit by itself so the test can
/// collect its whole output. The child deadline bounds this wait; the profile `slow-timeout` in
/// `.config/nextest.toml` provides an additional process-level backstop.
///
/// See [`sync_until`] for the other arguments and the return value.
#[allow(clippy::too_many_arguments)]
#[tracing::instrument(skip(reuse_tempdir))]
pub fn sync_until_with_peers(
    height: Height,
    network: &Network,
    stop_regex: &str,
    timeout: Duration,
    // Test Settings
    // TODO: turn these into an argument struct
    reuse_tempdir: impl Into<Option<TempDir>>,
    mempool_behavior: MempoolBehavior,
    checkpoint_sync: bool,
    check_legacy_chain: bool,
    initial_peers: IndexSet<String>,
) -> Result<TempDir> {
    let _init_guard = zebra_test::init();

    let reuse_tempdir = reuse_tempdir.into();

    // Use a persistent state, so we can handle large syncs
    let mut config = persistent_test_config(network)?;
    // `zebrad` only uses the peers for its configured network.
    config.network.initial_mainnet_peers = initial_peers.clone();
    config.network.initial_testnet_peers = initial_peers;
    config.state.debug_stop_at_height = Some(height.0);
    config.mempool.debug_enable_at_height = mempool_behavior.enable_at_height();
    config.consensus.checkpoint_sync = checkpoint_sync;

    // Use the default lookahead limit if we're syncing lots of blocks.
    // (Most tests use a smaller limit to minimise redundant block downloads.)
    if height > MIN_HEIGHT_FOR_DEFAULT_LOOKAHEAD {
        config.sync.checkpoint_verify_concurrency_limit =
            sync::DEFAULT_CHECKPOINT_CONCURRENCY_LIMIT;
    }

    let tempdir = if let Some(reuse_tempdir) = reuse_tempdir {
        reuse_tempdir.replace_config(&mut config)?
    } else {
        testdir()?.with_config(&mut config)?
    };

    let child = tempdir.spawn_child(args!["start"])?.with_timeout(timeout)?;

    let network_log = format!("network: {network},");

    if mempool_behavior.require_activation() {
        // require that the mempool activated,
        // checking logs as they arrive

        let (mut child, _) = check_sync_logs_until(
            child,
            network,
            stop_regex,
            mempool_behavior,
            check_legacy_chain,
        )?;

        // make sure the child process is dead
        // if it has already exited, ignore that error
        child.kill(true)?;
        let dir = child.dir.take().expect("dir was not already taken");
        // Wait for zebrad to fully terminate to ensure database lock is released.
        child.wait_with_output()?;
        std::thread::sleep(std::time::Duration::from_secs(3));

        Ok(dir)
    } else {
        // Require that the mempool didn't activate,
        // checking the entire `zebrad` output after it exits.
        //
        // # Correctness
        //
        // Unlike the other mempool behaviours, `zebrad` must stop after logging the stop regex,
        // without being killed by [`sync_until`] test harness.
        //
        // Since it needs to collect all the output,
        // the test harness can't kill `zebrad` after it logs the `stop_regex`.
        assert!(
            height.0 < 2_000_000,
            "zebrad must exit by itself, so we can collect all the output",
        );
        let output = child.wait_with_output()?;

        output.stdout_line_contains(&network_log)?;

        if check_legacy_chain {
            output.stdout_line_contains("starting legacy chain check")?;
            output.stdout_line_contains("no legacy chain found")?;
        }

        // check it did not activate or use the mempool
        assert!(output.stdout_line_contains("activating mempool").is_err());
        assert!(output
            .stdout_line_contains("sending mempool transaction broadcast")
            .is_err());

        // check it logged the stop regex before exiting
        output.stdout_line_matches(stop_regex)?;

        // check exited by itself, successfully
        output.assert_was_not_killed()?;
        let output = output.assert_success()?;

        Ok(output.dir.expect("wait_with_output sets dir"))
    }
}

/// Check sync logs on `network` until `zebrad` logs `stop_regex`.
///
/// ## Test Settings
///
/// Checks the logs for the expected `mempool_behavior`.
///
/// If `check_legacy_chain` is true, make sure the logs contain the legacy chain check.
///
/// ## Test Status
///
/// Returns the child and any bound RPC address logged before `stop_regex`.
///
/// Returns an error if the child exits or `timeout` elapses before `stop_regex` is found.
#[tracing::instrument(skip(zebrad))]
pub fn check_sync_logs_until(
    mut zebrad: TestChild<TempDir>,
    network: &Network,
    stop_regex: &str,
    // Test Settings
    mempool_behavior: MempoolBehavior,
    check_legacy_chain: bool,
) -> Result<(TestChild<TempDir>, Option<SocketAddr>)> {
    let network_log = format!("network: {network},");
    let expected_logs = [
        Some(network_log.as_str()),
        check_legacy_chain.then_some("starting legacy chain check"),
        check_legacy_chain.then_some("no legacy chain found"),
        check_legacy_chain.then_some("starting state checkpoint validation"),
        check_legacy_chain.then_some("finished state checkpoint validation"),
        mempool_behavior
            .require_forced_activation()
            .then_some("enabling mempool for debugging"),
        Some("activating mempool"),
        Some(stop_regex),
    ];
    let mut rpc_address = None;

    // Preserve the startup checks' order while collecting the independently spawned RPC endpoint.
    for expected_log in expected_logs.into_iter().flatten() {
        let matching_logs = regex::RegexSet::new([expected_log, OPENED_RPC_ENDPOINT_MSG])?;
        loop {
            let line = zebrad.expect_stdout_line_matches(&matching_logs)?;
            if rpc_address.is_none() && line.contains(OPENED_RPC_ENDPOINT_MSG) {
                rpc_address = Some(parse_listen_addr(&line, OPENED_RPC_ENDPOINT_MSG)?);
            }
            if matching_logs.matches(&line).matched(0) {
                break;
            }
        }
    }

    Ok((zebrad, rpc_address))
}

/// Returns the cache directory for Zebra's state, as configured with [`ZebradConfig::load`] with config-rs.
///
/// Uses the resolved configuration from [`ZebradConfig::load(None)`](ZebradConfig::load), which
/// incorporates defaults, optional TOML, and environment overrides.
fn get_zebra_cached_state_dir() -> PathBuf {
    ZebradConfig::load(None)
        .map(|c| c.state.cache_dir)
        .unwrap_or_else(|_| "/zebrad-cache".into())
}

/// Returns a test config for caching Zebra's state up to the mandatory checkpoint.
pub fn cached_mandatory_checkpoint_test_config(network: &Network) -> Result<ZebradConfig> {
    let mut config = persistent_test_config(network)?;
    use_live_peers(&mut config);
    config.state.cache_dir = get_zebra_cached_state_dir();

    // To get to the mandatory checkpoint, we need to sync lots of blocks.
    // (Most tests use a smaller limit to minimise redundant block downloads.)
    //
    // If we're syncing past the checkpoint with cached state, we don't need the extra lookahead.
    // But the extra downloaded blocks shouldn't slow down the test that much,
    // and testing with the defaults gives us better test coverage.
    config.sync.checkpoint_verify_concurrency_limit = sync::DEFAULT_CHECKPOINT_CONCURRENCY_LIMIT;

    Ok(config)
}

/// Create or update a cached state for `network`, stopping at `height`.
///
/// # Test Settings
///
/// If `checkpoint_sync` is true, configures `zebrad` to use as many checkpoints as possible.
/// If it is false, only use the mandatory checkpoints.
///
/// If `check_legacy_chain` is true, make sure the logs contain the legacy chain check.
///
/// The test passes when `zebrad` logs the `stop_regex`.
/// Typically this is `STOP_AT_HEIGHT_REGEX`,
/// with an extra check for checkpoint or full validation.
///
/// # Test Status
///
/// Returns an error if the child exits or the fixed timeout elapses
/// before `STOP_AT_HEIGHT_REGEX` is found.
#[allow(clippy::print_stderr)]
#[tracing::instrument]
pub fn create_cached_database_height(
    network: &Network,
    height: Height,
    checkpoint_sync: bool,
    stop_regex: &str,
) -> Result<()> {
    eprintln!("creating cached database");

    // Use a persistent state, so we can handle large syncs
    let mut config = cached_mandatory_checkpoint_test_config(network)?;
    // TODO: add convenience methods?
    config.state.debug_stop_at_height = Some(height.0);
    config.consensus.checkpoint_sync = checkpoint_sync;

    let dir = get_zebra_cached_state_dir();
    let mut child = dir
        .with_exact_config(&config)?
        .spawn_child(args!["start"])?
        .with_timeout(FINISH_FULL_SYNC_TIMEOUT)?
        .bypass_test_capture(true);

    let network = format!("network: {network},");
    child.expect_stdout_line_matches(network)?;

    child.expect_stdout_line_matches("starting legacy chain check")?;
    child.expect_stdout_line_matches("no legacy chain found")?;

    child.expect_stdout_line_matches(stop_regex)?;

    // make sure the child process is dead
    // if it has already exited, ignore that error
    child.kill(true)?;

    Ok(())
}

/// Sync `network` to its mandatory checkpoint height using checkpoints, and save the state.
#[tracing::instrument]
pub fn sync_to_mandatory_checkpoint(network: Network) -> Result<()> {
    let checkpoint_stop_regex =
        format!("{STOP_AT_HEIGHT_REGEX}.*commit checkpoint-verified request");

    create_cached_database_height(
        &network,
        network.mandatory_checkpoint_height(),
        // Use checkpoints to increase sync performance while caching the database
        true,
        // Check that we're still using checkpoints when we finish the cached sync
        &checkpoint_stop_regex,
    )
}

/// Sync 33,457 blocks past the mandatory checkpoint with full validation.
///
/// The state must start at or near the mandatory checkpoint.
#[tracing::instrument]
pub fn sync_past_mandatory_checkpoint(network: Network) -> Result<()> {
    let height = network.mandatory_checkpoint_height() + (32_257 + 1200);
    let full_validation_stop_regex =
        format!("{STOP_AT_HEIGHT_REGEX}.*commit contextually-verified request");

    create_cached_database_height(
        &network,
        height.expect("the mandatory checkpoint is far below the maximum height"),
        // Test full validation by turning checkpoints off
        false,
        // Check that we're doing full validation when we finish the cached sync
        &full_validation_stop_regex,
    )
}

/// Sync `network` until the chain tip, using checkpoints then full validation, and save the state.
#[tracing::instrument]
pub fn sync_full(network: Network) -> Result<()> {
    create_cached_database_height(
        &network,
        // Just keep going until we reach the chain tip
        Height::MAX,
        // Use the checkpoints to sync quickly, then do full validation until the chain tip
        true,
        // Finish when we reach the chain tip
        SYNC_FINISHED_REGEX,
    )
}

/// The maximum number of connections a [`GenesisPeer`] accepts from each IP address.
const GENESIS_PEER_MAX_CONNECTIONS_PER_IP: usize = 8;

/// A local peer that serves the genesis block of a network, so sync tests can download it
/// without connecting to live network peers.
///
/// Runs `zebra-network` on an OS-assigned IPv4 localhost port, with an inbound service that
/// answers block requests with the genesis block (or `Missing` for any other block), answers
/// peer requests with an empty list, and returns `Nil` for everything else.
pub struct GenesisPeer {
    /// The address the peer listens on.
    listen_addr: SocketAddr,

    /// Keeps the peer's network tasks running until the peer is dropped.
    _network_handles: (
        zebra_network::NetworkService,
        Arc<std::sync::Mutex<AddressBook>>,
        tokio::sync::mpsc::Sender<zebra_network::MisbehaviorReport>,
    ),

    /// Runs the peer's network tasks.
    ///
    /// Declared last, so it is dropped after the network handles.
    _runtime: tokio::runtime::Runtime,
}

impl GenesisPeer {
    /// Starts a local peer that serves the genesis block of `network`.
    ///
    /// Only Mainnet and the default Testnet have genesis block test vectors.
    pub fn spawn(network: &Network) -> Result<Self> {
        let genesis_bytes = match network {
            Network::Mainnet => zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES.as_slice(),
            _ if network.is_default_testnet() => {
                zebra_test::vectors::BLOCK_TESTNET_GENESIS_BYTES.as_slice()
            }
            _ => return Err(eyre!("no genesis block test vector for {network}")),
        };
        let genesis: Arc<Block> = genesis_bytes.zcash_deserialize_into()?;
        let genesis_hash = genesis.hash();

        if genesis_hash != network.genesis_hash() {
            return Err(eyre!(
                "genesis block test vector for {network} has the wrong hash: {genesis_hash:?}"
            ));
        }

        let inbound_service = service_fn(move |request: Request| {
            let genesis = genesis.clone();

            async move {
                let response = match request {
                    Request::BlocksByHash(hashes) => Response::Blocks(
                        hashes
                            .into_iter()
                            .map(|hash| {
                                if hash == genesis_hash {
                                    InventoryResponse::Available((genesis.clone(), None))
                                } else {
                                    InventoryResponse::Missing(hash)
                                }
                            })
                            .collect(),
                    ),
                    Request::Peers => Response::Peers(Vec::new()),
                    _ => Response::Nil,
                };

                Ok::<_, BoxError>(response)
            }
        });

        // The peer only accepts connections: it must never dial the public network.
        let config = zebra_network::Config {
            listen_addr: "127.0.0.1:0"
                .parse()
                .expect("hard-coded IPv4 localhost address is valid"),
            network: network.clone(),
            initial_mainnet_peers: IndexSet::new(),
            initial_testnet_peers: IndexSet::new(),
            cache_dir: zebra_network::CacheDir::disabled(),
            // Every `zebrad` under test connects from 127.0.0.1. The default limit of one
            // connection per IP would make the peer reject a restarted `zebrad` for about two
            // minutes, so a test that needs to sync again would stall rather than fail quickly.
            max_connections_per_ip: GENESIS_PEER_MAX_CONNECTIONS_PER_IP,
            ..zebra_network::Config::default()
        };

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;

        let (peer_set, address_book, misbehavior_tx, _advertiser, _) =
            runtime.block_on(zebra_network::init(
                config,
                inbound_service,
                NoChainTip,
                "Genesis test peer".to_string(),
            ));

        let listen_addr = address_book
            .lock()
            .expect("the address book lock is not held by a panicked thread")
            .local_listener_socket_addr();

        Ok(Self {
            listen_addr,
            _network_handles: (peer_set, address_book, misbehavior_tx),
            _runtime: runtime,
        })
    }

    /// Returns a peer list containing only this peer, for `zebrad`'s initial peer config.
    pub fn initial_peers(&self) -> IndexSet<String> {
        [self.listen_addr.to_string()].into_iter().collect()
    }
}
