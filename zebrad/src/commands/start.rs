//! `start` subcommand - entry point for starting a zebra node
//!
//! ## Application Structure
//!
//! A zebra node consists of the following major services and tasks:
//!
//! Peers:
//!  * Peer Connection Pool Service
//!    * primary external interface for outbound requests from this node to remote peers
//!    * accepts requests from services and tasks in this node, and sends them to remote peers
//!  * Peer Discovery Service
//!    * maintains a list of peer addresses, and connection priority metadata
//!    * discovers new peer addresses from existing peer connections
//!    * initiates new outbound peer connections in response to demand from tasks within this node
//!  * Peer Cache Service
//!    * Reads previous peer cache on startup, and adds it to the configured DNS seed peers
//!    * Periodically updates the peer cache on disk from the latest address book state
//!
//! Blocks & Mempool Transactions:
//!  * Consensus Service
//!    * handles all validation logic for the node
//!    * verifies blocks using zebra-chain, then stores verified blocks in zebra-state
//!    * verifies mempool and block transactions using zebra-chain and zebra-script,
//!      and returns verified mempool transactions for mempool storage
//!  * Inbound Service
//!    * primary external interface for inbound peer requests to this node
//!    * handles requests from peers for network data, chain data, and mempool transactions
//!    * spawns download and verify tasks for each gossiped block
//!    * sends gossiped transactions to the mempool service
//!
//! Blocks:
//!  * Sync Task
//!    * runs in the background and continuously queries the network for
//!      new blocks to be verified and added to the local state
//!    * spawns download and verify tasks for each crawled block
//!  * State Service
//!    * contextually verifies blocks
//!    * handles in-memory storage of multiple non-finalized chains
//!    * handles permanent storage of the best finalized chain
//!  * Old State Version Cleanup Task
//!    * deletes outdated state versions
//!  * Block Gossip Task
//!    * runs in the background and continuously queries the state for
//!      newly committed blocks to be gossiped to peers
//!  * Block Notify Task
//!    * if the user has configured a `notify.block_notify_command`, runs that command
//!      whenever the best chain tip changes (Zebra's equivalent of zcashd's `-blocknotify`)
//!  * Progress Task
//!    * logs progress towards the chain tip
//!
//! Block Mining:
//!  * Internal Miner Task
//!    * if the user has configured Zebra to mine blocks, spawns tasks to generate new blocks,
//!      and submits them for verification. This automatically shares these new blocks with peers.
//!
//! Mempool Transactions:
//!  * Mempool Service
//!    * activates when the syncer is near the chain tip
//!    * spawns download and verify tasks for each crawled or gossiped transaction
//!    * handles in-memory storage of unmined transactions
//!  * Queue Checker Task
//!    * runs in the background, polling the mempool to store newly verified transactions
//!  * Transaction Gossip Task
//!    * runs in the background and gossips newly added mempool transactions
//!      to peers
//!
//! Remote Procedure Calls:
//!  * JSON-RPC Service
//!    * answers RPC client requests using the State Service and Mempool Service
//!    * submits client transactions to the node's mempool
//!
//! Zebra also has diagnostic support:
//! * [metrics](https://github.com/ZcashFoundation/zebra/blob/main/book/src/user/metrics.md)
//! * [tracing](https://github.com/ZcashFoundation/zebra/blob/main/book/src/user/tracing.md)
//! * [progress-bar](https://docs.rs/howudoin/0.1.1/howudoin)
//!
//! Some of the diagnostic features are optional, and need to be enabled at compile-time.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::Arc,
};

use abscissa_core::{config, Command, FrameworkError};
use color_eyre::eyre::{eyre, Report};
use futures::FutureExt;
use tokio::{
    pin, select,
    sync::{oneshot, watch},
};
use tower::{builder::ServiceBuilder, util::BoxService, ServiceExt};
use tracing::Instrument;

use zebra_chain::{block::genesis::regtest_genesis_block, parameters::NetworkUpgrade};
use zebra_consensus::router::BackgroundTaskHandles;
use zebra_rpc::{
    config::rpc::StaticCredentialsError, methods::RpcImpl, server::RpcServer, MinerParams,
    SubmitBlockChannel,
};

use crate::{
    application::{build_version, user_agent, LAST_WARN_ERROR_LOG_SENDER},
    components::{
        health,
        inbound::{self, InboundSetupData, MAX_INBOUND_RESPONSE_TIME},
        mempool::{self, config::ShieldedPool, Mempool},
        metrics::node_context,
        notify::{self, BlockNotifyError},
        sync::{
            self, record_tip_block_delay, show_block_chain_progress,
            VERIFICATION_PIPELINE_SCALING_MULTIPLIER,
        },
        tokio::{RuntimeRun, TokioComponent},
        zcashd_compat, ChainSync, Inbound,
    },
    config::ZebradConfig,
    prelude::*,
};

#[cfg(feature = "internal-miner")]
use crate::components;

/// Start the application (default command)
#[derive(Command, Debug, Default, clap::Parser)]
pub struct StartCmd {
    /// Filter strings which override the config file and defaults
    #[clap(help = "tracing filters which override the zebrad.toml config")]
    filters: Vec<String>,

    /// Enable zcashd-compat mode.
    #[clap(long)]
    zcashd_compat: bool,

    /// Continue startup even when zcashd-compat preflight detects minimum hardware shortfalls.
    #[clap(long = "unsafe-low-specs")]
    unsafe_low_specs: bool,

    /// Also refuse the transactions of these shielded pools (see `mempool.reject_shielded_pools`).
    #[clap(long, value_delimiter = ',')]
    #[clap(value_parser = |pool: &str| toml::Value::from(pool).try_into::<ShieldedPool>())]
    reject_shielded_pool: Vec<ShieldedPool>,
}

/// Warns if Linux TCP slow-start-after-idle is enabled, which significantly
/// reduces single-peer throughput for block propagation.
///
/// See `book/src/user/troubleshooting.md`.
#[cfg(target_os = "linux")]
fn check_tcp_slow_start_after_idle() {
    const PATH: &str = "/proc/sys/net/ipv4/tcp_slow_start_after_idle";

    let raw = match std::fs::read_to_string(PATH) {
        Ok(raw) => raw,
        Err(error) => {
            debug!(
                ?error,
                path = PATH,
                "could not read TCP sysctl, skipping check"
            );
            return;
        }
    };

    if raw.trim() == "0" {
        return;
    }

    warn!(
        setting = "net.ipv4.tcp_slow_start_after_idle",
        "TCP slow-start-after-idle is enabled, which resets TCP's congestion window \
         between block requests and significantly reduces single-peer throughput for \
         block propagation. \
         Hint: set `net.ipv4.tcp_slow_start_after_idle=0` via sysctl. \
         See https://zebra.zfnd.org/user/troubleshooting.html#linux-tcp-tuning-for-block-propagation"
    );
}

#[cfg(not(target_os = "linux"))]
fn check_tcp_slow_start_after_idle() {}

/// Returns an error if `mining.miner_address` has no receiver that the coinbase transaction of a
/// block template can pay, because it only has post-quantum or unrecognized receivers, because
/// NU8 closes the Sapling pool to coinbase outputs, or because `mempool.reject_shielded_pools`
/// leaves none.
fn check_miner_address_receivers(config: &ZebradConfig) -> Result<(), FrameworkError> {
    // Zebra starts without miner parameters when the miner address is missing or invalid.
    let network = &config.network.network;
    let Ok(miner_params) = MinerParams::new(network, config.mining.clone()) else {
        return Ok(());
    };

    // A Unified Address whose only receivers are post-quantum P2SH or unrecognized typecodes has
    // no shielded or legacy transparent (P2PKH or P2SH) receiver, so no block template coinbase
    // transaction can ever pay it.
    if !miner_params.has_shielded_component()
        && miner_params.addr().to_transparent_address().is_none()
    {
        let detail = if miner_params
            .addr()
            .as_understood_unified_receivers()
            .is_empty()
        {
            "mining.miner_address has no receiver that a block template coinbase transaction can \
             pay"
        } else {
            "mining.miner_address has only a post-quantum P2SH receiver, which block template \
             coinbase transactions cannot pay"
        };
        return Err(std::io::Error::other(format!(
            "{detail}. Use an address with an Orchard or legacy transparent (P2PKH or P2SH) \
             receiver"
        ))
        .into());
    }

    // ZIP 219 forbids Sapling outputs in coinbase transactions from NU8, and asks block template
    // software to reject a Sapling-only miner address with a clear error.
    if let Some(nu8) = NetworkUpgrade::Nu8
        .activation_height(network)
        .filter(|_| miner_params.is_sapling_only(network))
    {
        return Err(std::io::Error::other(format!(
            "mining.miner_address has no receiver other than Sapling that a block template can \
             pay, and coinbase transactions can't pay into the Sapling pool from NU8 (ZIP 219), \
             which activates at height {} on {network}. Use a unified address with an Orchard or \
             legacy transparent (P2PKH or P2SH) receiver",
            nu8.0,
        ))
        .into());
    }

    // An address that no block template can pay without the list is not this check's to refuse.
    let has_receiver = |pools: &[ShieldedPool]| miner_params.has_receiver_outside(pools, network);
    if has_receiver(&config.mempool.reject_shielded_pools) || !has_receiver(&[]) {
        return Ok(());
    }

    let pools = config.mempool.reject_shielded_pools.iter();
    Err(std::io::Error::other(format!(
        "mempool.reject_shielded_pools lists {}, which leaves mining.miner_address without a \
         receiver that a block template can pay. Use a miner address with a transparent \
         receiver, or remove a pool from the list",
        pools
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", "),
    ))
    .into())
}

/// Report credential configuration errors while preserving panic diagnostics for other RPC failures.
fn rpc_startup_error(error: tower::BoxError) -> Report {
    match error.downcast::<StaticCredentialsError>() {
        Ok(credentials_error) => Report::new(*credentials_error),
        Err(error) => panic!("server should start: {error:?}"),
    }
}

impl StartCmd {
    /// Extra time Zebra waits for the zcashd-compat supervisor task beyond the
    /// child's `shutdown_grace_period`. The supervisor's `terminate_child` waits
    /// the full grace period before its SIGKILL last resort, so the outer wait
    /// must be strictly longer or aborting the task races the graceful path.
    const ZCASHD_COMPAT_SHUTDOWN_TIMEOUT_MARGIN: std::time::Duration =
        std::time::Duration::from_secs(30);

    /// Returns the Zebra P2P address supervised zcashd should `-connect` to.
    ///
    /// Uses `zcashd_compat.p2p_connect_addr` when set, otherwise Zebra's bound
    /// P2P listener, substituting loopback for unspecified addresses so
    /// zcashd gets a dialable target on the same host.
    fn zcashd_compat_p2p_connect_addr(
        config: &ZebradConfig,
        local_listener: SocketAddr,
    ) -> SocketAddr {
        if let Some(addr) = config.zcashd_compat.p2p_connect_addr {
            return addr;
        }

        if local_listener.ip().is_unspecified() {
            // Substitute the loopback address of the same IP family: an
            // IPv6-only listener is not reachable via 127.0.0.1.
            match local_listener.ip() {
                IpAddr::V4(_) => SocketAddr::from(([127, 0, 0, 1], local_listener.port())),
                IpAddr::V6(_) => {
                    SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), local_listener.port())
                }
            }
        } else {
            local_listener
        }
    }

    /// Returns the default inbound peer IPs that always receive block gossip in
    /// zcashd-compat mode.
    fn zcashd_compat_default_block_gossip_peer_ips() -> Vec<IpAddr> {
        vec![
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ]
    }

    /// Returns the supervisor shutdown timeout when zcashd-compat `zcashd` supervision is active.
    ///
    /// This is the configured `shutdown_grace_period` plus a fixed margin, so the
    /// supervisor task always gets to finish its own SIGTERM → grace → SIGKILL
    /// sequence before Zebra gives up on the task.
    fn zcashd_compat_supervisor_shutdown_timeout(
        config: &ZebradConfig,
    ) -> Option<std::time::Duration> {
        (config.zcashd_compat.enabled && config.zcashd_compat.manage_zcashd).then_some(
            config
                .zcashd_compat
                .shutdown_grace_period
                .saturating_add(Self::ZCASHD_COMPAT_SHUTDOWN_TIMEOUT_MARGIN),
        )
    }

    /// Returns `false` so Zebra keeps running if zcashd-compat supervision exits unexpectedly.
    fn zcashd_compat_supervisor_should_exit(
        zcashd_compat_result: Result<Result<(), Report>, tokio::task::JoinError>,
    ) -> bool {
        zcashd_compat::set_supervision_unexpectedly_disabled_metrics();

        match zcashd_compat_result {
            Ok(Ok(())) => {
                warn!(
                    "zcashd-compat supervisor task exited unexpectedly in supervision mode; \
                     continuing without zcashd supervision"
                );
            }
            Ok(Err(err)) => {
                warn!(
                    ?err,
                    "zcashd-compat supervisor task failed in supervision mode; \
                     continuing without zcashd supervision"
                );
            }
            Err(join_err) => {
                warn!(
                    ?join_err,
                    "zcashd-compat supervisor task panicked in supervision mode; \
                     continuing without zcashd supervision"
                );
            }
        }

        false
    }

    async fn start(&self) -> Result<(), Report> {
        check_tcp_slow_start_after_idle();

        let config = APPLICATION.config();
        let is_regtest = config.network.network.is_regtest();

        let config = if is_regtest {
            Arc::new(ZebradConfig {
                mempool: mempool::Config {
                    debug_enable_at_height: Some(0),
                    ..config.mempool.clone()
                },
                ..Arc::unwrap_or_clone(config)
            })
        } else {
            config
        };

        let zcashd_compat_block_gossip_peer_ips = if config.zcashd_compat.enabled {
            if config.zcashd_compat.block_gossip_peer_ips.is_empty() {
                // The sidecar privileges (pinned gossip, reserved slot, stall
                // exemption) match on the sidecar's *source* IP. In
                // cross-container/cross-host topologies that source is not
                // loopback, so the default list would silently strip the
                // sidecar of everything this mode provides.
                if config
                    .zcashd_compat
                    .p2p_connect_addr
                    .is_some_and(|addr| !addr.ip().is_loopback())
                {
                    warn!(
                        p2p_connect_addr = ?config.zcashd_compat.p2p_connect_addr,
                        "zcashd_compat.p2p_connect_addr is not loopback, but \
                         zcashd_compat.block_gossip_peer_ips defaults to loopback only; \
                         if the sidecar connects from a non-loopback IP, set \
                         block_gossip_peer_ips to that IP or it will not receive \
                         pinned block gossip"
                    );
                }

                Self::zcashd_compat_default_block_gossip_peer_ips()
            } else {
                config.zcashd_compat.block_gossip_peer_ips.clone()
            }
        } else {
            Vec::new()
        };

        if config.zcashd_compat.enabled {
            // Preflight does blocking filesystem and /proc reads, and can hash
            // the cached zcashd binary, so keep it off the async runtime.
            let preflight_config = config.clone();
            let unsafe_low_specs = self.unsafe_low_specs;
            tokio::task::spawn_blocking(move || {
                zcashd_compat::run_preflight(&preflight_config, unsafe_low_specs)
            })
            .await
            .map_err(|err| eyre!("failed to join zcashd-compat preflight task: {err}"))??;
        }

        let resolved_zcashd_path = if config.zcashd_compat.enabled
            && config.zcashd_compat.manage_zcashd
        {
            let zcashd_compat_config = config.zcashd_compat.clone();
            let state_cache_dir = config.state.cache_dir.clone();
            Some(
                tokio::task::spawn_blocking(move || {
                    zcashd_compat::resolve_zcashd_binary_path(
                        &zcashd_compat_config,
                        &state_cache_dir,
                    )
                })
                .await
                .map_err(|err| eyre!("failed to join managed zcashd binary resolver: {err}"))??,
            )
        } else {
            None
        };

        info!("initializing node state");
        let (_, max_checkpoint_height) = zebra_consensus::router::init_checkpoint_list(
            config.consensus.clone(),
            &config.network.network,
        );

        info!("opening database, this may take a few minutes");

        let (state_service, read_only_state_service, latest_chain_tip, chain_tip_change) =
            zebra_state::init(
                config.state.clone(),
                &config.network.network,
                max_checkpoint_height,
                config.sync.checkpoint_verify_concurrency_limit
                    * (VERIFICATION_PIPELINE_SCALING_MULTIPLIER + 1),
            )
            .await;

        info!("logging database metrics on startup");
        read_only_state_service.log_db_metrics();

        let state = ServiceBuilder::new()
            .buffer(Self::state_buffer_bound())
            .service(state_service);

        info!("initializing network");
        // The service that our node uses to respond to requests by peers. The
        // load_shed middleware ensures that we reduce the size of the peer set
        // in response to excess load.
        //
        // # Security
        //
        // This layer stack is security-sensitive, modifying it can cause hangs,
        // or enable denial of service attacks.
        //
        // See `zebra_network::Connection::drive_peer_request()` for details.
        let (setup_tx, setup_rx) = oneshot::channel();
        let inbound = ServiceBuilder::new()
            .load_shed()
            .buffer(inbound::downloads::MAX_INBOUND_CONCURRENCY)
            .timeout(MAX_INBOUND_RESPONSE_TIME)
            .service(
                Inbound::new(config.sync.full_verify_concurrency_limit, setup_rx)
                    .with_compact_relay(
                        config.network.network.clone(),
                        read_only_state_service.clone(),
                    ),
            );

        let (peer_set, address_book, misbehavior_sender, block_advertiser) =
            zebra_network::init_with_block_gossip_peer_ips(
                config.network.clone(),
                inbound,
                latest_chain_tip.clone(),
                user_agent(),
                zcashd_compat_block_gossip_peer_ips,
            )
            .await;

        // Start health server if configured (after sync_status is available)

        info!("initializing verifiers");
        let (tx_verifier_setup_tx, tx_verifier_setup_rx) = oneshot::channel();
        let (block_verifier_router, tx_verifier, consensus_task_handles, max_checkpoint_height) =
            zebra_consensus::router::init(
                config.consensus.clone(),
                &config.network.network,
                state.clone(),
                tx_verifier_setup_rx,
            )
            .await;

        info!("initializing syncer");
        let (mut syncer, sync_status) = ChainSync::new(
            &config,
            max_checkpoint_height,
            peer_set.clone(),
            block_verifier_router.clone(),
            state.clone(),
            read_only_state_service.clone(),
            latest_chain_tip.clone(),
            misbehavior_sender.clone(),
        );

        info!("initializing mempool");
        let (mempool, mempool_transaction_subscriber, mempool_transaction_verified) = Mempool::new(
            &config.network.network,
            &config.mempool,
            peer_set.background_service(),
            state.clone(),
            tx_verifier,
            sync_status.clone(),
            latest_chain_tip.clone(),
            chain_tip_change.clone(),
            misbehavior_sender.clone(),
        );

        // Subscribe as soon as possible to not miss any events
        let mempool_change_receiver = mempool_transaction_subscriber.subscribe();

        let mempool = BoxService::new(mempool);
        let mempool = ServiceBuilder::new()
            .buffer(mempool::downloads::MAX_INBOUND_CONCURRENCY)
            .service(mempool);

        if tx_verifier_setup_tx.send(mempool.clone()).is_err() {
            warn!("error setting up the transaction verifier with a handle to the mempool service");
        };

        info!("fully initializing inbound peer request handler");
        // Fully start the inbound service as soon as possible
        let setup_data = InboundSetupData {
            address_book: address_book.clone(),
            block_download_peer_set: peer_set.background_service(),
            block_verifier: block_verifier_router.clone(),
            mempool: mempool.clone(),
            state: state.clone(),
            latest_chain_tip: latest_chain_tip.clone(),
            misbehavior_sender,
        };
        setup_tx
            .send(setup_data)
            .map_err(|_| eyre!("could not send setup data to inbound service"))?;
        // And give it time to clear its queue
        tokio::task::yield_now().await;

        // Create a channel to send mined blocks to the gossip task
        let submit_block_channel = SubmitBlockChannel::new();

        // Launch RPC server
        let (rpc_impl, mut rpc_tx_queue_handle) = RpcImpl::new_with_options(
            config.network.network.clone(),
            config.mining.clone(),
            config.rpc.debug_force_finished_sync,
            build_version(),
            user_agent(),
            mempool.clone(),
            state.clone(),
            read_only_state_service.clone(),
            block_verifier_router.clone(),
            sync_status.clone(),
            latest_chain_tip.clone(),
            address_book.clone(),
            LAST_WARN_ERROR_LOG_SENDER.subscribe(),
            Some(submit_block_channel.sender()),
            config.mempool.reject_shielded_pools.clone(),
        );
        let rpc_impl = rpc_impl.with_end_of_support_height(
            sync::end_of_support::end_of_support_height(&config.network.network),
        );

        // Keep a block template ready for the `getblocktemplate` RPC, if this node is configured
        // for mining, and something can actually ask for a template. Without the RPC server and
        // without the internal miner, nothing can call `getblocktemplate`, so precomputing
        // templates would build coinbase transactions that no one reads.
        #[cfg(feature = "internal-miner")]
        let is_internal_miner_enabled = config.mining.is_internal_miner_enabled();
        #[cfg(not(feature = "internal-miner"))]
        let is_internal_miner_enabled = false;

        let block_template_task_handle =
            if config.rpc.listen_addr.is_some() || is_internal_miner_enabled {
                rpc_impl
                    .spawn_block_template_updater(&mempool_transaction_subscriber)
                    .inspect(|_| info!("spawned block template updater task"))
            } else {
                None
            };

        // Supervise the updater like every other ongoing task: if it exits or panics, the RPC
        // keeps serving the last template it published, and pays the new-tip timeout on every call
        // after the next tip change, so a silent exit has to be visible.
        let block_template_task_handle: tokio::task::JoinHandle<()> = block_template_task_handle
            .unwrap_or_else(|| tokio::spawn(std::future::pending().in_current_span()));

        let rpc_task_handle = if config.rpc.listen_addr.is_some() {
            RpcServer::start(rpc_impl.clone(), config.rpc.clone())
                .await
                .map_err(rpc_startup_error)?
        } else {
            tokio::spawn(std::future::pending().in_current_span())
        };

        let zcashd_compat_shutdown_timeout =
            Self::zcashd_compat_supervisor_shutdown_timeout(&config);
        let (zcashd_compat_shutdown_tx, zcashd_compat_shutdown_rx) = watch::channel(false);
        let mut zcashd_compat_task_handle = if let Some(resolved_zcashd_path) = resolved_zcashd_path
        {
            let local_listener = address_book
                .lock()
                .expect("unexpected panic in address book mutex guard")
                .local_listener_socket_addr();
            let supervisor_config = zcashd_compat::SupervisorConfig::new(
                &config.zcashd_compat,
                resolved_zcashd_path,
                &config.state.cache_dir,
                config.network.network.kind(),
                Self::zcashd_compat_p2p_connect_addr(&config, local_listener),
            );

            info!(
                connect = %supervisor_config.zebra_p2p_addr,
                "zcashd-compat mode enabled"
            );

            tokio::spawn(
                zcashd_compat::run_supervisor(supervisor_config, zcashd_compat_shutdown_rx)
                    .in_current_span(),
            )
        } else {
            if config.zcashd_compat.enabled {
                zcashd_compat::set_supervision_config_disabled_metrics();
                info!("zcashd-compat mode enabled: zcashd supervision disabled");
            }

            tokio::spawn(std::future::pending().in_current_span())
        };

        // TODO: Add a shutdown signal and start the server with `serve_with_incoming_shutdown()` if
        //       any related unit tests sometimes crash with memory errors
        let indexer_rpc_task_handle = {
            if let Some(indexer_listen_addr) = config.rpc.indexer_listen_addr {
                info!("spawning indexer RPC server");
                let (indexer_rpc_task_handle, _listen_addr) = zebra_rpc::indexer::server::init(
                    indexer_listen_addr,
                    read_only_state_service.clone(),
                    latest_chain_tip.clone(),
                    mempool_transaction_subscriber.clone(),
                )
                .await
                .map_err(|err| eyre!(err))?;

                indexer_rpc_task_handle
            } else {
                warn!("configure an indexer_listen_addr to start the indexer RPC server");
                tokio::spawn(std::future::pending().in_current_span())
            }
        };

        let lightwalletd_rpc_task_handle = {
            if let Some(lightwalletd_listen_addr) = config.rpc.lightwalletd_listen_addr {
                info!("spawning lightwalletd gRPC server");
                let (lightwalletd_rpc_task_handle, _listen_addr) =
                    zebra_rpc::lightwalletd::server::init(
                        lightwalletd_listen_addr,
                        rpc_impl.clone(),
                        read_only_state_service.clone(),
                        mempool.clone(),
                        latest_chain_tip.clone(),
                        mempool_transaction_subscriber.clone(),
                        config.network.network.clone(),
                    )
                    .await
                    .map_err(|err| eyre!(err))?;

                lightwalletd_rpc_task_handle
            } else {
                tokio::spawn(std::future::pending().in_current_span())
            }
        };

        // Start concurrent tasks which don't add load to other tasks
        info!("spawning block gossip task");
        let block_gossip_task_handle = tokio::spawn(
            sync::gossip_best_tip_block_hashes(
                sync_status.clone(),
                chain_tip_change.clone(),
                block_advertiser,
                Some(submit_block_channel.receiver()),
            )
            .in_current_span(),
        );

        info!("spawning block notify task");
        let block_notify_task_handle: tokio::task::JoinHandle<Result<(), BlockNotifyError>> =
            if let Some(command) = config.notify.block_notify_command.clone() {
                tokio::spawn(
                    notify::run_block_notify(
                        command,
                        sync_status.clone(),
                        chain_tip_change.clone(),
                    )
                    .in_current_span(),
                )
            } else {
                tokio::spawn(std::future::pending().in_current_span())
            };

        info!("spawning mempool queue checker task");
        let mempool_queue_checker_task_handle =
            mempool::QueueChecker::spawn(mempool.clone(), mempool_transaction_verified);

        info!("spawning mempool transaction gossip task");
        let tx_gossip_task_handle = tokio::spawn(
            mempool::gossip_mempool_transaction_id(mempool_change_receiver, peer_set.clone())
                .in_current_span(),
        );

        info!("spawning delete old databases task");
        let mut old_databases_task_handle = zebra_state::check_and_delete_old_state_databases(
            &config.state,
            &config.network.network,
        );

        info!("spawning progress logging task");
        let (chain_tip_metrics_sender, chain_tip_metrics_receiver) =
            health::ChainTipMetrics::channel();
        let progress_task_handle = tokio::spawn(
            show_block_chain_progress(
                config.network.network.clone(),
                latest_chain_tip.clone(),
                sync_status.clone(),
                chain_tip_metrics_sender,
                config.health.ready_max_tip_age,
            )
            .in_current_span(),
        );

        // Like the health endpoint, this task only reports metrics, so Zebra doesn't stop when it exits.
        info!("spawning tip block delay metrics task");
        node_context::set_network(&config.network.network);
        let tip_delay_task_handle =
            tokio::spawn(record_tip_block_delay(chain_tip_change.clone()).in_current_span());

        // Like the tip block delay task, this task only reports metrics.
        info!("spawning process memory metrics task");
        let process_memory_task_handle =
            tokio::spawn(crate::components::metrics::record_process_memory().in_current_span());

        // Start health server if configured
        info!("initializing health endpoints");
        let (health_task_handle, _) = health::init(
            config.health.clone(),
            config.network.network.clone(),
            chain_tip_metrics_receiver,
            sync_status.clone(),
            address_book.clone(),
        )
        .await;

        // Spawn never ending end of support task.
        info!("spawning end of support checking task");
        let end_of_support_task_handle = tokio::spawn(
            sync::end_of_support::start(config.network.network.clone(), latest_chain_tip.clone())
                .in_current_span(),
        );

        // Give the inbound service more time to clear its queue,
        // then start concurrent tasks that can add load to the inbound service
        // (by opening more peer connections, so those peers send us requests)
        tokio::task::yield_now().await;

        // The crawler only activates immediately in tests that use mempool debug mode
        info!("spawning mempool crawler task");
        let mempool_crawler_task_handle = mempool::Crawler::spawn(
            &config.mempool,
            peer_set,
            mempool.clone(),
            sync_status.clone(),
            chain_tip_change.clone(),
        );

        info!("spawning syncer task");
        // In regtest, commit the genesis block directly (bypassing the syncer's genesis
        // download, which requires a connected peer). Then run the syncer normally so
        // that multi-hop block propagation works: gossiped blocks that arrive out of
        // order (e.g. only the latest tip hash was gossiped) will be recovered by the
        // syncer using block locators within Regtest's sync restart delay (2 seconds).
        if is_regtest
            && !syncer
                .state_contains(config.network.network.genesis_hash())
                .await?
        {
            let genesis_hash = block_verifier_router
                .clone()
                .oneshot(zebra_consensus::Request::Commit(regtest_genesis_block()))
                .await
                .expect("should validate Regtest genesis block");

            assert_eq!(
                genesis_hash,
                config.network.network.genesis_hash(),
                "validated block hash should match network genesis hash"
            )
        }
        let syncer_task_handle = tokio::spawn(syncer.sync().in_current_span());

        // And finally, spawn the internal Zcash miner, if it is enabled.
        //
        // TODO: add a config to enable the miner rather than a feature.
        #[cfg(feature = "internal-miner")]
        let miner_task_handle = if config.mining.is_internal_miner_enabled() {
            info!("spawning Zcash miner");
            components::miner::spawn_init(&config.metrics, rpc_impl)
        } else {
            tokio::spawn(std::future::pending().in_current_span())
        };

        #[cfg(not(feature = "internal-miner"))]
        // Spawn a dummy miner task which doesn't do anything and never finishes.
        let miner_task_handle: tokio::task::JoinHandle<Result<(), Report>> =
            tokio::spawn(std::future::pending().in_current_span());

        info!("spawned initial Zebra tasks");

        // TODO: put tasks into an ongoing FuturesUnordered and a startup FuturesUnordered?

        // ongoing tasks
        pin!(rpc_task_handle);
        pin!(indexer_rpc_task_handle);
        pin!(lightwalletd_rpc_task_handle);
        pin!(syncer_task_handle);
        pin!(block_gossip_task_handle);
        pin!(block_notify_task_handle);
        pin!(mempool_crawler_task_handle);
        pin!(mempool_queue_checker_task_handle);
        pin!(tx_gossip_task_handle);
        pin!(progress_task_handle);
        pin!(end_of_support_task_handle);
        pin!(miner_task_handle);
        pin!(block_template_task_handle);

        // startup tasks
        let BackgroundTaskHandles {
            mut state_checkpoint_verify_handle,
        } = consensus_task_handles;

        let state_checkpoint_verify_handle_fused = (&mut state_checkpoint_verify_handle).fuse();
        pin!(state_checkpoint_verify_handle_fused);

        let old_databases_task_handle_fused = (&mut old_databases_task_handle).fuse();
        pin!(old_databases_task_handle_fused);

        // The zcashd-compat supervisor exits when supervision is disabled or fails,
        // but Zebra keeps running, so its handle must be fused.
        let mut zcashd_compat_task_finished = false;
        let zcashd_compat_task_handle_fused = (&mut zcashd_compat_task_handle).fuse();
        pin!(zcashd_compat_task_handle_fused);

        // Wait for tasks to finish
        let exit_status = loop {
            let mut exit_when_task_finishes = true;

            let result = select! {
                rpc_join_result = &mut rpc_task_handle => {
                    let rpc_server_result = rpc_join_result
                        .expect("unexpected panic in the rpc task");
                    info!(?rpc_server_result, "rpc task exited");
                    Ok(())
                }

                rpc_tx_queue_result = &mut rpc_tx_queue_handle => {
                    rpc_tx_queue_result
                        .expect("unexpected panic in the rpc transaction queue task");
                    info!("rpc transaction queue task exited");
                    Ok(())
                }

                indexer_rpc_join_result = &mut indexer_rpc_task_handle => {
                    let indexer_rpc_server_result = indexer_rpc_join_result
                        .expect("unexpected panic in the indexer task");
                    info!(?indexer_rpc_server_result, "indexer rpc task exited");
                    Ok(())
                }

                lightwalletd_rpc_join_result = &mut lightwalletd_rpc_task_handle => {
                    let lightwalletd_rpc_server_result = lightwalletd_rpc_join_result
                        .expect("unexpected panic in the lightwalletd gRPC task");
                    info!(?lightwalletd_rpc_server_result, "lightwalletd gRPC task exited");
                    Ok(())
                }

                sync_result = &mut syncer_task_handle => sync_result
                    .expect("unexpected panic in the syncer task")
                    .map(|_| info!("syncer task exited")),

                block_gossip_result = &mut block_gossip_task_handle => block_gossip_result
                    .expect("unexpected panic in the chain tip block gossip task")
                    .map(|_| info!("chain tip block gossip task exited"))
                    .map_err(|e| eyre!(e)),

                block_notify_result = &mut block_notify_task_handle => block_notify_result
                    .expect("unexpected panic in the block notify task")
                    .map(|_| info!("block notify task exited"))
                    .map_err(|e| eyre!(e)),

                mempool_crawl_result = &mut mempool_crawler_task_handle => mempool_crawl_result
                    .expect("unexpected panic in the mempool crawler")
                    .map(|_| info!("mempool crawler task exited"))
                    .map_err(|e| eyre!(e)),

                mempool_queue_result = &mut mempool_queue_checker_task_handle => mempool_queue_result
                    .expect("unexpected panic in the mempool queue checker")
                    .map(|_| info!("mempool queue checker task exited"))
                    .map_err(|e| eyre!(e)),

                tx_gossip_result = &mut tx_gossip_task_handle => tx_gossip_result
                    .expect("unexpected panic in the transaction gossip task")
                    .map(|_| info!("transaction gossip task exited"))
                    .map_err(|e| eyre!(e)),

                // The progress task runs forever, unless it panics.
                // So we don't need to provide an exit status for it.
                progress_result = &mut progress_task_handle => {
                    info!("chain progress task exited");
                    progress_result
                        .expect("unexpected panic in the chain progress task");
                }

                end_of_support_result = &mut end_of_support_task_handle => end_of_support_result
                    .expect("unexpected panic in the end of support task")
                    .map(|_| info!("end of support task exited")),

                // We also expect the state checkpoint verify task to finish.
                state_checkpoint_verify_result = &mut state_checkpoint_verify_handle_fused => {
                    state_checkpoint_verify_result
                        .unwrap_or_else(|_| panic!(
                            "unexpected panic in checkpoint validation or Orchard tree precomputation"));

                    exit_when_task_finishes = false;
                    Ok(())
                }

                // And the old databases task should finish while Zebra is running.
                old_databases_result = &mut old_databases_task_handle_fused => {
                    old_databases_result
                        .unwrap_or_else(|_| panic!(
                            "unexpected panic deleting old database directories"));

                    exit_when_task_finishes = false;
                    Ok(())
                }

                block_template_result = &mut block_template_task_handle => {
                    block_template_result
                        .expect("unexpected panic in the block template updater task");
                    info!("block template updater task exited");

                    Ok(())
                }

                miner_result = &mut miner_task_handle => miner_result
                    .expect("unexpected panic in the miner task")
                    .map(|_| info!("miner task exited")),

                zcashd_compat_result = &mut zcashd_compat_task_handle_fused => {
                    zcashd_compat_task_finished = true;
                    exit_when_task_finishes =
                        Self::zcashd_compat_supervisor_should_exit(zcashd_compat_result);
                    Ok(())
                },
            };

            // Stop Zebra if a task finished and returned an error,
            // or if an ongoing task exited.
            if let Err(err) = result {
                break Err(err);
            }

            if exit_when_task_finishes {
                break Ok(());
            }
        };

        info!("exiting Zebra because an ongoing task exited: asking other tasks to stop");

        // ongoing tasks
        rpc_task_handle.abort();
        rpc_tx_queue_handle.abort();
        block_template_task_handle.abort();
        health_task_handle.abort();
        tip_delay_task_handle.abort();
        process_memory_task_handle.abort();
        syncer_task_handle.abort();
        block_gossip_task_handle.abort();
        block_notify_task_handle.abort();
        mempool_crawler_task_handle.abort();
        mempool_queue_checker_task_handle.abort();
        tx_gossip_task_handle.abort();
        progress_task_handle.abort();
        end_of_support_task_handle.abort();
        miner_task_handle.abort();
        if zcashd_compat_task_finished {
            debug!("zcashd-compat supervisor task already exited before shutdown");
        } else if let Some(zcashd_compat_shutdown_timeout) = zcashd_compat_shutdown_timeout {
            info!(
                ?zcashd_compat_shutdown_timeout,
                "requesting zcashd-compat supervisor shutdown"
            );
            if zcashd_compat_shutdown_tx.send(true).is_err() {
                warn!("zcashd-compat supervisor shutdown request was not delivered");
            }
            if tokio::time::timeout(
                zcashd_compat_shutdown_timeout,
                &mut zcashd_compat_task_handle,
            )
            .await
            .is_err()
            {
                warn!(
                    ?zcashd_compat_shutdown_timeout,
                    "zcashd-compat supervisor did not finish before shutdown timeout; \
                     abandoning child process handle"
                );
                // The supervisor spawns zcashd without kill_on_drop, so this
                // abort abandons an already-signalled child rather than
                // SIGKILLing it mid-flush.
                zcashd_compat_task_handle.abort();
            }
        } else {
            debug!("aborting zcashd-compat supervisor task without managed child shutdown");
            zcashd_compat_task_handle.abort();
        }

        // startup tasks
        state_checkpoint_verify_handle.abort();
        old_databases_task_handle.abort();

        info!(
            "exiting Zebra: all tasks have been asked to stop, waiting for remaining tasks to finish"
        );

        exit_status
    }

    /// Returns the bound for the state service buffer,
    /// based on the configurations of the services that use the state concurrently.
    fn state_buffer_bound() -> usize {
        let config = APPLICATION.config();

        // Ignore the checkpoint verify limit, because it is very large.
        //
        // TODO: do we also need to account for concurrent use across services?
        //       we could multiply the maximum by 3/2, or add a fixed constant
        [
            config.sync.download_concurrency_limit,
            config.sync.full_verify_concurrency_limit,
            inbound::downloads::MAX_INBOUND_CONCURRENCY,
            mempool::downloads::MAX_INBOUND_CONCURRENCY,
        ]
        .into_iter()
        .max()
        .unwrap()
    }
}

impl Runnable for StartCmd {
    /// Start the application.
    fn run(&self) {
        info!("Starting zebrad");
        let rt = APPLICATION
            .state()
            .components_mut()
            .get_downcast_mut::<TokioComponent>()
            .expect("TokioComponent should be available")
            .rt
            .take();

        rt.expect("runtime should not already be taken")
            .run(self.start());

        info!("stopping zebrad");
    }
}

impl config::Override<ZebradConfig> for StartCmd {
    // Process the given command line options, overriding settings from
    // a configuration file using explicit flags taken from command-line
    // arguments.
    fn override_config(&self, mut config: ZebradConfig) -> Result<ZebradConfig, FrameworkError> {
        if !self.filters.is_empty() {
            config.tracing.filter = Some(self.filters.join(","));
        }

        // `--zcashd-compat` is a one-way override that enables zcashd-compat mode.
        // The actual zcashd-compat guardrails are applied below using
        // `config.zcashd_compat.enabled` so CLI and config-file activation share one path.
        if self.zcashd_compat {
            config.zcashd_compat.enabled = true;
        }

        if !config.zcashd_compat.enabled && !config.zcashd_compat.block_gossip_peer_ips.is_empty() {
            return Err(std::io::Error::other(
                "zcashd_compat.block_gossip_peer_ips requires zcashd_compat.enabled = true",
            )
            .into());
        }

        let pools = &mut config.mempool.reject_shielded_pools;
        pools.extend(&self.reject_shielded_pool);
        check_miner_address_receivers(&config)?;

        if config.zcashd_compat.enabled && config.zcashd_compat.manage_zcashd {
            zcashd_compat::reject_peer_selection_extra_args(
                &config.zcashd_compat.zcashd_extra_args,
            )
            .map_err(|err| std::io::Error::other(err.to_string()))?;

            match zcashd_compat::effective_zcashd_source(&config.zcashd_compat) {
                Ok(zcashd_compat::ZcashdBinarySource::Path(path))
                    if !zcashd_compat::is_command_resolvable(Path::new(&path)) =>
                {
                    return Err(std::io::Error::other(format!(
                        "zcashd-compat mode could not resolve zcashd_path={}",
                        path.display()
                    ))
                    .into());
                }
                Ok(_) => {}
                Err(err) => return Err(std::io::Error::other(err.to_string()).into()),
            }
        }

        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use abscissa_core::config::Override;
    use color_eyre::eyre::eyre;

    use super::StartCmd;
    use crate::components::zcashd_compat;
    use crate::config::ZebradConfig;

    #[test]
    fn zcashd_compat_flag_enables_mode() {
        let cmd = StartCmd {
            filters: Vec::new(),
            zcashd_compat: true,
            unsafe_low_specs: false,
            reject_shielded_pool: Vec::new(),
        };
        let mut config = ZebradConfig::default();
        config.zcashd_compat.manage_zcashd = false;

        let config = cmd
            .override_config(config)
            .expect("zcashd-compat override config should succeed");

        assert!(config.zcashd_compat.enabled);
    }

    #[test]
    fn zcashd_compat_config_enables_mode() {
        let cmd = StartCmd {
            filters: Vec::new(),
            zcashd_compat: false,
            unsafe_low_specs: false,
            reject_shielded_pool: Vec::new(),
        };
        let mut config = ZebradConfig::default();
        config.zcashd_compat.enabled = true;
        config.zcashd_compat.manage_zcashd = false;

        let config = cmd
            .override_config(config)
            .expect("zcashd-compat override config should succeed");

        assert!(config.zcashd_compat.enabled);
    }

    #[test]
    fn block_gossip_peer_ips_require_zcashd_compat() {
        let cmd = StartCmd {
            filters: Vec::new(),
            zcashd_compat: false,
            unsafe_low_specs: false,
            reject_shielded_pool: Vec::new(),
        };
        let mut config = ZebradConfig::default();
        config.zcashd_compat.block_gossip_peer_ips =
            vec![std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)];

        let error = cmd
            .override_config(config)
            .expect_err("block gossip peers should require zcashd-compat");

        assert!(
            error
                .to_string()
                .contains("zcashd_compat.block_gossip_peer_ips requires"),
            "error should explain the zcashd-compat requirement: {error}"
        );
    }

    #[test]
    fn zcashd_compat_config_rejects_peer_selection_extra_args() {
        let cmd = StartCmd {
            filters: Vec::new(),
            zcashd_compat: false,
            unsafe_low_specs: false,
            reject_shielded_pool: Vec::new(),
        };
        let mut config = ZebradConfig::default();
        config.zcashd_compat.enabled = true;
        config.zcashd_compat.manage_zcashd = true;
        config.zcashd_compat.zcashd_source = zcashd_compat::ConfigZcashdBinarySource::Embedded;
        config.zcashd_compat.zcashd_extra_args = vec!["-addnode=1.2.3.4".to_string()];

        let error = cmd
            .override_config(config)
            .expect_err("peer-selection extra args should be rejected");
        assert!(
            error.to_string().contains("peer-selection"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn zcashd_compat_manage_zcashd_requires_resolvable_path() {
        let cmd = StartCmd {
            filters: Vec::new(),
            zcashd_compat: true,
            unsafe_low_specs: false,
            reject_shielded_pool: Vec::new(),
        };
        let mut config = ZebradConfig::default();
        config.zcashd_compat.manage_zcashd = true;
        config.zcashd_compat.zcashd_path = Some("/definitely/missing/zcashd-compat".into());

        let error = cmd
            .override_config(config)
            .expect_err("zcashd-compat override should fail for an unresolvable zcashd path");

        assert!(
            error
                .to_string()
                .contains("zcashd-compat mode could not resolve zcashd_path"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn zcashd_compat_path_source_requires_explicit_path() {
        let cmd = StartCmd {
            filters: Vec::new(),
            zcashd_compat: true,
            unsafe_low_specs: false,
            reject_shielded_pool: Vec::new(),
        };
        let mut config = ZebradConfig::default();
        config.zcashd_compat.manage_zcashd = true;
        config.zcashd_compat.zcashd_source = zcashd_compat::ConfigZcashdBinarySource::Path;
        config.zcashd_compat.zcashd_path = None;

        let error = cmd
            .override_config(config)
            .expect_err("path source should require explicit zcashd_path");
        assert!(
            error.to_string().contains("zcashd_source=path"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn zcashd_compat_embedded_source_allows_missing_local_path() {
        let cmd = StartCmd {
            filters: Vec::new(),
            zcashd_compat: true,
            unsafe_low_specs: false,
            reject_shielded_pool: Vec::new(),
        };
        let mut config = ZebradConfig::default();
        config.zcashd_compat.manage_zcashd = true;
        config.zcashd_compat.zcashd_source = zcashd_compat::ConfigZcashdBinarySource::Embedded;
        config.zcashd_compat.zcashd_path = None;

        cmd.override_config(config)
            .expect("embedded source should be validated at runtime, not override-time");
    }

    #[test]
    fn zcashd_compat_config_manage_zcashd_requires_resolvable_path() {
        let cmd = StartCmd {
            filters: Vec::new(),
            zcashd_compat: false,
            unsafe_low_specs: false,
            reject_shielded_pool: Vec::new(),
        };
        let mut config = ZebradConfig::default();
        config.zcashd_compat.enabled = true;
        config.zcashd_compat.manage_zcashd = true;
        config.zcashd_compat.zcashd_path = Some("/definitely/missing/zcashd-compat".into());

        let error = cmd
            .override_config(config)
            .expect_err("zcashd-compat config should fail for an unresolvable zcashd path");

        assert!(
            error
                .to_string()
                .contains("zcashd-compat mode could not resolve zcashd_path"),
            "unexpected error: {error}"
        );
    }

    /// Zebra refuses to start when `mempool.reject_shielded_pools`, with the pools that
    /// `--reject-shielded-pool` adds to it, leaves `mining.miner_address` without a receiver to pay.
    #[test]
    fn rejected_shielded_pools_need_a_miner_address_receiver_outside_them() {
        use zebra_chain::parameters::{
            testnet::ConfiguredActivationHeights,
            Network,
            NetworkKind::{self, Mainnet},
            NetworkUpgrade,
        };
        use zebra_rpc::config::mining::{default_miner_address, MinerAddressType};

        use crate::components::mempool::config::ShieldedPool::{self, Ironwood, Orchard, Sapling};

        // Unified addresses with only an Orchard receiver, and with an Orchard and a Sapling one.
        const ORCHARD: &str = "u1hmfjpqdxaec3mvqypl7fkqcy53u438csydljpuepsfs7jx6sjwyznuzlna8qsslj3tg6sn9ua4q653280aqv4m2fjd4csptwxq3fjpwy";
        const SHIELDED: &str = "u1447hfyu2pd04u5tpxzwt383pnvlvkscun86qjaduvpnk34w2j83usfuyd68s5l7h03x6q5hl0dncgl0js73h5wcw8phcurtp6mue5kegek20me0cql39xh666gn0pp2qv8lcdvvgsqwy5ameux6usxuq88ds0wht0kzu75275cg56cw2";
        let unified = default_miner_address(Mainnet, &MinerAddressType::Unified);
        let sapling = default_miner_address(Mainnet, &MinerAddressType::Sapling);
        // A Sapling receiver is paid only on a network that doesn't schedule NU8 (ZIP 219).
        let pays_sapling = NetworkUpgrade::Nu8
            .activation_height(&Network::Mainnet)
            .is_none();

        let cases: [(Option<&str>, &[ShieldedPool], bool); 8] = [
            (None, &[Sapling, Orchard, Ironwood], true),
            (Some(unified), &[Sapling, Orchard, Ironwood], true),
            (Some(sapling), &[Orchard, Ironwood], pays_sapling),
            (Some(sapling), &[Sapling], false),
            (Some(ORCHARD), &[Sapling, Orchard], true),
            (Some(ORCHARD), &[Ironwood], false),
            (Some(SHIELDED), &[Orchard, Ironwood], pays_sapling),
            (Some(SHIELDED), &[Sapling, Ironwood], false),
        ];
        for (address, pools, starts) in cases {
            let mut config = ZebradConfig::default();
            config.mining.miner_address = address.map(|address| address.parse().unwrap());
            config.mempool.reject_shielded_pools = pools.to_vec();

            let result = StartCmd::default().override_config(config);
            assert_eq!(result.is_ok(), starts, "{address:?}, {pools:?}: {result:?}");
        }

        // An Orchard receiver is paid into the Orchard pool on a network that never activates
        // NU6.3, and into the Ironwood pool on a network that does.
        const REGTEST_ORCHARD: &str = "uregtest1pszqlgxaf5w8mu2yd9uygg8cswp0ec4f7eejqnqc35tztw4tk0sxnt3pym2f3s2872cy2ruuc5n8y9cen5q6ngzlmzu8ztrjesv8zm9j";
        let heights = |nu6_3| ConfiguredActivationHeights {
            nu6_2: Some(1),
            nu6_3,
            ..Default::default()
        };
        for (nu6_3, pool, starts) in [
            (None, Ironwood, true),
            (None, Orchard, false),
            (Some(10), Orchard, true),
            (Some(10), Ironwood, false),
        ] {
            let mut config = ZebradConfig::default();
            config.network.network = Network::new_regtest(heights(nu6_3).into());
            config.mining.miner_address = Some(REGTEST_ORCHARD.parse().unwrap());
            config.mempool.reject_shielded_pools = vec![pool];

            let result = StartCmd::default().override_config(config);
            assert_eq!(result.is_ok(), starts, "{nu6_3:?}, {pool:?}: {result:?}");
        }

        // ZIP 219 closes the Sapling pool to coinbase outputs from NU8, so a network that schedules
        // NU8 refuses a miner address with only a Sapling receiver, whatever the list.
        let sapling = default_miner_address(NetworkKind::Regtest, &MinerAddressType::Sapling);
        let unified = default_miner_address(NetworkKind::Regtest, &MinerAddressType::Unified);
        let heights = |nu8| ConfiguredActivationHeights {
            nu7: Some(5),
            nu8,
            ..Default::default()
        };
        for (nu8, address, starts) in [
            (None, sapling, true),
            (Some(10), sapling, false),
            (Some(10), unified, true),
        ] {
            let mut config = ZebradConfig::default();
            config.network.network = Network::new_regtest(heights(nu8).into());
            config.mining.miner_address = Some(address.parse().unwrap());

            let result = StartCmd::default().override_config(config);
            assert_eq!(result.is_ok(), starts, "{nu8:?}, {address}: {result:?}");
            if let Err(error) = result {
                let error = format!("{error:?}");
                assert!(
                    error.contains("at height 10") && error.contains("(ZIP 219)"),
                    "{error}"
                );
            }
        }

        // An address that no block template can pay without the list is not refused for the list:
        // a default Regtest never activates NU5, so it never pays an Orchard receiver.
        let mut config = ZebradConfig::default();
        config.network.network = Network::new_regtest(Default::default());
        config.mining.miner_address = Some(REGTEST_ORCHARD.parse().unwrap());
        config.mempool.reject_shielded_pools = vec![Sapling];
        assert!(StartCmd::default().override_config(config).is_ok());

        let parse = |flags: &str| <StartCmd as clap::Parser>::try_parse_from(flags.split(' '));
        let mut config = ZebradConfig::default();
        config.mining.miner_address = Some(SHIELDED.parse().unwrap());
        let flags = "start --reject-shielded-pool orchard,sapling --reject-shielded-pool ironwood";
        // The error names the pools as the config and the flag do.
        let error = parse(flags).unwrap().override_config(config).unwrap_err();
        let error = format!("{error:?}");
        assert!(
            error.contains("lists orchard, sapling, ironwood, which"),
            "{error}"
        );
        assert!(parse("start --reject-shielded-pool sprout").is_err());
    }

    /// `--reject-shielded-pool` adds to the pools that `mempool.reject_shielded_pools` already
    /// lists, also when both name a pool, and the startup check sees the pools of both. A
    /// transparent miner address starts with every pool listed.
    #[test]
    fn reject_shielded_pool_flag_adds_to_the_configured_pools() {
        use zebra_chain::parameters::NetworkKind::Mainnet;
        use zebra_rpc::config::mining::{default_miner_address, MinerAddressType};

        use crate::components::mempool::config::ShieldedPool::{self, Ironwood, Orchard, Sapling};

        // A unified address with an Orchard and a Sapling receiver, and no transparent one.
        const SHIELDED: &str = "u1447hfyu2pd04u5tpxzwt383pnvlvkscun86qjaduvpnk34w2j83usfuyd68s5l7h03x6q5hl0dncgl0js73h5wcw8phcurtp6mue5kegek20me0cql39xh666gn0pp2qv8lcdvvgsqwy5ameux6usxuq88ds0wht0kzu75275cg56cw2";
        let unified = default_miner_address(Mainnet, &MinerAddressType::Unified);
        let transparent = default_miner_address(Mainnet, &MinerAddressType::Transparent);

        let start = |flags: &str, address: &str, pools: &[ShieldedPool]| {
            let mut config = ZebradConfig::default();
            config.mining.miner_address = Some(address.parse().unwrap());
            config.mempool.reject_shielded_pools = pools.to_vec();
            <StartCmd as clap::Parser>::try_parse_from(flags.split(' '))
                .unwrap()
                .override_config(config)
        };

        // Sapling is in the config and in the flag.
        let config = start(
            "start --reject-shielded-pool sapling,ironwood",
            unified,
            &[Sapling],
        )
        .expect("the unified address has a transparent receiver");
        let pools = config.mempool.reject_shielded_pools;
        assert!(
            pools.contains(&Sapling) && pools.contains(&Ironwood),
            "{pools:?}"
        );
        assert!(!pools.contains(&Orchard), "{pools:?}");

        // On Mainnet the Orchard receiver is paid into Ironwood. The config or the flag alone
        // leaves this address a receiver, and the two together leave it none.
        assert!(start("start", SHIELDED, &[Sapling]).is_ok());
        assert!(start("start --reject-shielded-pool ironwood", SHIELDED, &[]).is_ok());
        let error = start(
            "start --reject-shielded-pool ironwood",
            SHIELDED,
            &[Sapling],
        )
        .expect_err("no receiver is left");
        let error = format!("{error:?}");
        assert!(error.contains("lists sapling, ironwood, which"), "{error}");

        assert!(start("start", transparent, &[Sapling, Orchard, Ironwood]).is_ok());
    }

    #[test]
    fn zcashd_compat_supervisor_shutdown_timeout_matches_config() {
        let mut config = ZebradConfig::default();

        config.zcashd_compat.enabled = true;
        config.zcashd_compat.manage_zcashd = true;
        config.zcashd_compat.shutdown_grace_period = std::time::Duration::from_secs(42);
        assert_eq!(
            StartCmd::zcashd_compat_supervisor_shutdown_timeout(&config),
            Some(
                std::time::Duration::from_secs(42)
                    + StartCmd::ZCASHD_COMPAT_SHUTDOWN_TIMEOUT_MARGIN
            ),
            "outer supervisor wait must exceed the child grace period so task \
             abort cannot preempt graceful termination",
        );

        config.zcashd_compat.manage_zcashd = false;
        assert_eq!(
            StartCmd::zcashd_compat_supervisor_shutdown_timeout(&config),
            None
        );

        config.zcashd_compat.enabled = false;
        config.zcashd_compat.manage_zcashd = true;
        assert_eq!(
            StartCmd::zcashd_compat_supervisor_shutdown_timeout(&config),
            None
        );
    }

    #[test]
    fn zcashd_compat_supervisor_ok_exit_does_not_exit_zebra() {
        assert!(!StartCmd::zcashd_compat_supervisor_should_exit(Ok(Ok(()))));
    }

    #[test]
    fn zcashd_compat_supervisor_error_does_not_exit_zebra() {
        assert!(!StartCmd::zcashd_compat_supervisor_should_exit(Ok(Err(
            eyre!("simulated zcashd supervisor runtime failure"),
        ))));
    }

    #[tokio::test]
    async fn zcashd_compat_supervisor_panic_does_not_exit_zebra() {
        let join_err = tokio::spawn(async {
            panic!("simulated zcashd supervisor panic");
        })
        .await
        .expect_err("task should panic");

        assert!(!StartCmd::zcashd_compat_supervisor_should_exit(Err(
            join_err
        )));
    }

    /// Revision 2 Unified Addresses whose only receivers are post-quantum P2SH or unrecognized
    /// typecodes cannot be paid by any block template coinbase transaction and must be rejected at
    /// startup, while Revision 2 Unified Addresses with an Orchard or legacy P2PKH receiver start.
    #[test]
    fn post_quantum_and_unknown_only_miner_addresses_are_rejected_at_startup() {
        use zebra_chain::parameters::{
            testnet::ConfiguredActivationHeights, Network, NetworkKind::Mainnet,
        };
        use zebra_chain::transparent::{pq_address, PqFormat, PqLock, PqScheme};

        use crate::components::mempool::config::ShieldedPool::{Ironwood, Orchard, Sapling};

        // Shared ZIP 316 Revision 2 / ZIP 273 vectors from `pq_ua_lookup_vectors.json`.
        const PQ_ONLY_MAINNET: &str =
            "tu1yweadkt6xp0s309relwhm44njehv35xdy64edhdmt9kwezxzyl3ecd6xnr3tapsgwqfv8u3j4dserc6h8ctuvh58";
        const PQ_WITH_EXPIRY_MAINNET: &str =
            "tu1hqlp6sxr2sqh6xv5v77f6hgn6gysr4ag9psen325xfr26fs7a0tcdq7gf677vnh5d6sctj5lmc25f5k5xrp6lms3dpwqm6lwdy";
        const PQ_AND_UNKNOWN_MAINNET: &str =
            "tu1lmyt6mvgyxln5c96hsg7qnt4lrvw49yfn2s3lzy9nhu8zw70njktv2jxqzyh9xdjpv4uv5n6nkaumjk5v6z500n7g8rl4p9ypsftjysm4h5tc049tls7kjm6udqu9ql9y989w036e7vu2y";
        const UNKNOWN_ONLY_MAINNET: &str =
            "tu1hnyvmqa37u44xad2evkrx2saj477atmurftmws888vcq8cuadn32wlzj278s4dxg4m3ttjv4xmv343umswraxf";
        const ORCHARD_AND_PQ_MAINNET: &str =
            "tu1dzxx3k83tgyatunps4l7ws0865phznk4yjs0hvsd4m5fkuclwsen2njhd0prsrxzd2w8hjns4em7yg2lyxneq2xn6t3jtaagj3jc9st2qlql2f2ksmpsdfg2ycarjd2k7wccx2pyg57fhspcr7skr7y5as5epver";
        const ORCHARD_PQ_AND_UNKNOWN_MAINNET: &str =
            "tu13hyw3huz0z7h2us4zjdje98egp04xeljpjq98k8dxs5ymlkr0uh93m8738a9tmpn8hheeqg0g9z2dmcj5vspkkekgdwwjc65nsg54mty7v2vpn6mxdss8adjkwczgzejmcx59chxxnxeg749aecf54dc6267fmx0xes2zs42ddyn92au6dddmygawyq9232mgqr6tmpmweq5wzvl6x2qet";
        const P2PKH_ONLY_R2_MAINNET: &str =
            "tu16dk4wl785c4hzgse0h38aqra3mm0nuvy9xx0scyncg3lz9qt93l9xek092rv24vuaz2";
        const PQ_ONLY_REGTEST: &str =
            "turegtest1mhglswmzvy6tezcwhg9ka3gtk4wpz4d2fhncx0fyw0jyg5qcn4ex66te43g332hutsrayxuglaxlg46ry5uyjr6z";

        let encoded_pq = pq_address::encode_lock(
            Mainnet,
            &PqLock {
                format: PqFormat::ZERO,
                scheme: PqScheme::BONSAI,
                commitment: [0x42; 32],
            },
        )
        .expect("format 0 Bonsai lock encodes as a Revision 2 tu1 lookup string");

        for (addr, expected_fragment) in [
            (PQ_ONLY_MAINNET, "post-quantum P2SH receiver"),
            (PQ_WITH_EXPIRY_MAINNET, "post-quantum P2SH receiver"),
            (PQ_AND_UNKNOWN_MAINNET, "post-quantum P2SH receiver"),
            (encoded_pq.as_str(), "post-quantum P2SH receiver"),
            (UNKNOWN_ONLY_MAINNET, "no receiver that a block template"),
        ] {
            let mut config = ZebradConfig::default();
            config.mining.miner_address = Some(addr.parse().unwrap());
            let err = StartCmd::default()
                .override_config(config)
                .expect_err("unpayable Revision 2 Unified Address must be rejected at startup");
            let err = format!("{err:?}");
            assert!(
                err.contains(expected_fragment),
                "expected `{expected_fragment}` in `{err}` for {addr}",
            );
        }

        // Also reject PQ-only Unified Addresses on NU8 Regtest.
        let mut regtest_config = ZebradConfig::default();
        regtest_config.network.network = Network::new_regtest(
            ConfiguredActivationHeights {
                nu8: Some(10),
                ..Default::default()
            }
            .into(),
        );
        regtest_config.mining.miner_address = Some(PQ_ONLY_REGTEST.parse().unwrap());
        let err = StartCmd::default()
            .override_config(regtest_config)
            .expect_err("PQ-only Regtest miner address must be rejected at startup");
        assert!(format!("{err:?}").contains("post-quantum P2SH receiver"));

        // `Orchard + PqP2sh` (with or without unknown receivers) starts when Ironwood is open,
        // and fails if Ironwood is in `mempool.reject_shielded_pools` because coinbase cannot fall
        // back to the post-quantum P2SH receiver.
        for addr in [ORCHARD_AND_PQ_MAINNET, ORCHARD_PQ_AND_UNKNOWN_MAINNET] {
            let mut config = ZebradConfig::default();
            config.mining.miner_address = Some(addr.parse().unwrap());
            assert!(StartCmd::default().override_config(config.clone()).is_ok());

            config.mempool.reject_shielded_pools = vec![Ironwood];
            let err = StartCmd::default().override_config(config).expect_err(
                "rejecting Ironwood leaves Orchard + PqP2sh without a payable receiver",
            );
            assert!(format!("{err:?}").contains("lists ironwood"));
        }

        // A Revision 2 `tu1...` Unified Address carrying a legacy P2PKH receiver starts even when
        // every shielded pool is rejected.
        let mut p2pkh_r2_config = ZebradConfig::default();
        p2pkh_r2_config.mining.miner_address = Some(P2PKH_ONLY_R2_MAINNET.parse().unwrap());
        p2pkh_r2_config.mempool.reject_shielded_pools = vec![Sapling, Orchard, Ironwood];
        assert!(StartCmd::default().override_config(p2pkh_r2_config).is_ok());
    }
}
