//! A peer set whose size is dynamically determined by resource constraints.
//!
//! The [`PeerSet`] implementation is adapted from the one in [tower::Balance][tower-balance].
//!
//! [tower-balance]: https://github.com/tower-rs/tower/tree/master/tower/src/balance

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    convert::Infallible,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use futures::{future::FutureExt, sink::SinkExt, stream::StreamExt, TryFutureExt};
use rand::seq::SliceRandom;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{broadcast, mpsc, watch},
    task::JoinSet,
    time::{sleep, Instant},
};
use tokio_stream::wrappers::IntervalStream;
use tower::{discover::Change, layer::Layer, Service, ServiceExt};
use tracing::Instrument;

use zebra_chain::{
    chain_tip::ChainTip,
    diagnostic::task::{CheckForPanics, WaitForPanics},
    parameters::Network,
};

use crate::{
    address_book_updater::{
        AddressBookChangeSender, AddressBookRequest, AddressBookService, AddressBookUpdater,
        ReconnectPriority, MIN_CHANNEL_SIZE,
    },
    connection_metrics::{
        network_kind_label, record_connection_attempt_finished, record_connection_attempt_started,
        record_inbound_connection_rejected, ConnectionDirection,
    },
    constants,
    meta_addr::MetaAddr,
    peer::{
        self, address_is_valid_for_inbound_listeners, AttributePreference, HandshakeRequest,
        MinimumPeerVersion, OutboundConnectorRequest, PeerPreference,
    },
    peer_cache_updater::peer_cache_updater,
    peer_set::{
        crawl_once, crawler_services, next_reconnect_peer_with_priority, ready_peer_count,
        set::MorePeers, ActiveConnectionCounter, ConnectionTracker, CrawlService, NextPeerService,
        PeerSet,
    },
    protocol::external::{canonical_peer_addr, canonical_socket_addr},
    types::PeerServices,
    AddressBook, BanList, BoxError, Config, InventoryResponse, MisbehaviorReport, NetworkService,
    PeerSocketAddr, Request, Response, SharedPeerError, MAX_TX_INV_IN_SENT_MESSAGE,
};

#[cfg(test)]
mod tests;

mod recent_by_ip;

/// A successful outbound peer connection attempt or inbound connection handshake.
///
/// The [`Handshake`](peer::Handshake) service returns a [`Result`]. Only successful connections
/// should be sent on the channel. Errors should be logged or ignored.
///
/// We don't allow any errors in this type, because:
/// - The connection limits don't include failed connections
/// - tower::Discover interprets an error as stream termination
type DiscoveredPeer = (PeerSocketAddr, peer::Client);

/// Initialize a peer set, using a network `config`, `inbound_service`,
/// and `latest_chain_tip`.
///
/// The peer set abstracts away peer management to provide a
/// [`tower::Service`] representing "the network" that load-balances requests
/// over available peers.  The peer set automatically crawls the network to
/// find more peer addresses and opportunistically connects to new peers.
///
/// Each peer connection's message handling is isolated from other
/// connections, unlike in `zcashd`.  The peer connection first attempts to
/// interpret inbound messages as part of a response to a previously-issued
/// request.  Otherwise, inbound messages are interpreted as requests and sent
/// to the supplied `inbound_service`.
///
/// Wrapping the `inbound_service` in [`tower::load_shed`] middleware will
/// cause the peer set to shrink when the inbound service is unable to keep up
/// with the volume of inbound requests.
///
/// Releasing the last [`NetworkService`] handle and unfinished response stops the network's
/// background tasks and releases its listener and peer connections. Internal polling and
/// crawling do not keep the network alive.
/// Services retained by `inbound_service` must use [`NetworkService::background_service`]
/// rather than retain an owning network handle.
///
/// Use [`NoChainTip`][1] to explicitly provide no chain tip receiver.
/// For peer discovery without serving blocks, use [`init_crawler`].
///
/// In addition to returning a service for outbound requests, this method
/// returns a shared [`AddressBook`] updated with last-seen timestamps for
/// connected peers. The shared address book should be accessed using a
/// [blocking thread](https://docs.rs/tokio/1.15.0/tokio/task/index.html#blocking-and-yielding),
/// to avoid async task deadlocks.
///
/// The fourth result is an independently bounded [`crate::BlockAdvertiser`]. Outbound block
/// adverts must use it, not the ordinary buffered service. Its success acknowledges completed
/// local transport writes to selected peers; admission alone and zero-peer fanout are not success.
/// Readiness waits for an eligible connected peer, independently of ordinary request readiness.
///
/// # Panics
///
/// If `config.config.peerset_initial_target_size` is zero.
/// (zebra-network expects to be able to connect to at least one peer.)
///
/// [1]: zebra_chain::chain_tip::NoChainTip
pub async fn init<S, C>(
    config: Config,
    inbound_service: S,
    latest_chain_tip: C,
    user_agent: String,
) -> (
    NetworkService,
    Arc<std::sync::Mutex<AddressBook>>,
    mpsc::Sender<MisbehaviorReport>,
    super::BlockAdvertiser<C>,
)
where
    S: Service<Request, Response = Response, Error = BoxError> + Clone + Send + Sync + 'static,
    S::Future: Send + 'static,
    C: ChainTip + Clone + Send + Sync + 'static,
{
    init_with_block_gossip_peer_ips(
        config,
        inbound_service,
        latest_chain_tip,
        user_agent,
        Vec::new(),
    )
    .await
}

/// Initialize a peer set like [`init`], additionally pinning block inventory
/// broadcasts to the inbound peers at `block_gossip_peer_ips`.
///
/// Inbound peers connecting from these IP addresses always receive block
/// inventory broadcasts, and one inbound connection slot is reserved for them.
/// This is used by zcashd-compat mode, where a zcashd wallet sidecar makes a
/// single P2P connection to this node and must reliably learn about new blocks.
pub async fn init_with_block_gossip_peer_ips<S, C>(
    config: Config,
    inbound_service: S,
    latest_chain_tip: C,
    user_agent: String,
    block_gossip_peer_ips: Vec<IpAddr>,
) -> (
    NetworkService,
    Arc<std::sync::Mutex<AddressBook>>,
    mpsc::Sender<MisbehaviorReport>,
    super::BlockAdvertiser<C>,
)
where
    S: Service<Request, Response = Response, Error = BoxError> + Clone + Send + Sync + 'static,
    S::Future: Send + 'static,
    C: ChainTip + Clone + Send + Sync + 'static,
{
    init_peer_set(
        config,
        inbound_service,
        latest_chain_tip,
        user_agent,
        block_gossip_peer_ips,
        PeerServices::NODE_NETWORK,
    )
    .await
}

/// Discover peers without advertising services or sharing local data.
///
/// The crawler uses the same peer selection and protocol version checks as [`init`].
/// It ignores [`Config::compact_block_relay`] and omits its listener from address gossip.
/// It returns empty address and mempool lists and reports requested inventory as
/// missing. It declines `getblocks` and `getheaders` with `reject`. Peers that
/// ignore this message can still time out waiting for block hashes or headers.
///
/// Keep the returned guard alive while using the address book. Dropping the guard
/// stops the crawler and releases its connections.
///
/// ```no_run
/// # async fn crawl(config: zebra_network::Config) {
/// use zebra_chain::chain_tip::NoChainTip;
///
/// let (address_book, _guard) =
///     zebra_network::init_crawler(config, NoChainTip, "/crawler:1.0/".to_owned()).await;
/// # }
/// ```
///
/// # Panics
///
/// Panics under the same conditions as [`init`].
#[must_use = "keep the returned guard alive while discovering peers"]
pub async fn init_crawler<C>(
    mut config: Config,
    latest_chain_tip: C,
    user_agent: String,
) -> (Arc<std::sync::Mutex<AddressBook>>, impl Send + 'static)
where
    C: ChainTip + Clone + Send + Sync + 'static,
{
    config.compact_block_relay = false;
    let inbound = tower::service_fn(|request| async move {
        Ok(match request {
            Request::Peers => Response::Peers(Vec::new()),
            Request::MempoolTransactionIds => Response::TransactionIds(Vec::new()),
            Request::BlocksByHash(hashes) => {
                Response::Blocks(hashes.into_iter().map(InventoryResponse::Missing).collect())
            }
            Request::TransactionsById(ids) => Response::Transactions(
                ids.into_iter()
                    .take(
                        usize::try_from(MAX_TX_INV_IN_SENT_MESSAGE)
                            .expect("constant fits in usize"),
                    )
                    .map(InventoryResponse::Missing)
                    .collect(),
            ),
            // An empty inventory answers `mempool`. Some peers count empty headers as stalls.
            Request::FindBlocks { .. } | Request::FindHeaders { .. } => {
                return Err(SharedPeerError::BLOCK_DISCOVERY_UNSUPPORTED.into())
            }
            _ => Response::Nil,
        })
    });
    let (network, address_book, misbehavior, _) = init_peer_set(
        config,
        inbound,
        latest_chain_tip,
        user_agent,
        Vec::new(),
        PeerServices::empty(),
    )
    .await;

    (address_book, (network, misbehavior))
}

async fn init_peer_set<S, C>(
    config: Config,
    inbound_service: S,
    latest_chain_tip: C,
    user_agent: String,
    block_gossip_peer_ips: Vec<IpAddr>,
    advertised_services: PeerServices,
) -> (
    NetworkService,
    Arc<std::sync::Mutex<AddressBook>>,
    mpsc::Sender<MisbehaviorReport>,
    super::BlockAdvertiser<C>,
)
where
    S: Service<Request, Response = Response, Error = BoxError> + Clone + Send + Sync + 'static,
    S::Future: Send + 'static,
    C: ChainTip + Clone + Send + Sync + 'static,
{
    let (tcp_listener, listen_addr) = open_listener(&config.clone()).await;

    let (
        address_book,
        bans_receiver,
        address_book_updater,
        address_book_service,
        address_metrics,
        address_book_updater_guard,
    ) = AddressBookUpdater::spawn_with_services(&config, listen_addr, advertised_services);

    let (misbehavior_tx, misbehavior_rx) = mpsc::channel::<MisbehaviorReport>(
        // Leave enough room for a misbehaviour update on every peer connection
        // before the channel is drained.
        config
            .peerset_total_connection_limit()
            .max(MIN_CHANNEL_SIZE),
    );

    let misbehavior_guard = tokio::spawn(
        batch_misbehavior_updates(
            misbehavior_rx,
            address_book_updater.clone(),
            constants::MISBEHAVIOR_FLUSH_INTERVAL,
        )
        .in_current_span(),
    );

    // Create a broadcast channel for peer inventory advertisements.
    // If it reaches capacity, this channel drops older inventory advertisements.
    //
    // When Zebra is at the chain tip with an up-to-date mempool,
    // we expect to have at most 1 new transaction per connected peer,
    // and 1-2 new blocks across the entire network.
    // (The block syncer and mempool crawler handle bulk fetches of blocks and transactions.)
    let (inv_sender, inv_receiver) = broadcast::channel(config.peerset_total_connection_limit());

    // Construct services that handle inbound handshakes and perform outbound
    // handshakes. These use the same handshake service internally to detect
    // self-connection attempts. Both are decorated with a tower TimeoutLayer to
    // enforce timeouts as specified in the Config.
    let (listen_handshaker, outbound_connector) = {
        use tower::timeout::TimeoutLayer;
        let hs_timeout = TimeoutLayer::new(constants::HANDSHAKE_TIMEOUT);
        let hs = peer::Handshake::builder()
            .with_config(config.clone())
            .with_inbound_service(inbound_service)
            .with_inventory_collector(inv_sender)
            .with_address_book_updater(address_book_updater.clone())
            .with_bans(bans_receiver.clone())
            .with_advertised_services(advertised_services)
            .with_user_agent(user_agent)
            .with_latest_chain_tip(latest_chain_tip.clone())
            .want_transactions(true)
            .finish()
            .expect("configured all required parameters");
        (
            hs_timeout.layer(hs.clone()),
            hs_timeout.layer(peer::Connector::new(hs)),
        )
    };

    // Create an mpsc channel for peer changes,
    // based on the maximum number of inbound and outbound peers.
    //
    // The connection limit does not apply to errors,
    // so they need to be handled before sending to this channel.
    let (peerset_tx, peerset_rx) =
        futures::channel::mpsc::channel::<DiscoveredPeer>(config.peerset_total_connection_limit());

    let discovered_peers = peerset_rx.map(|(address, client)| {
        Result::<_, Infallible>::Ok(Change::Insert(address, client.into()))
    });

    // Create an mpsc channel for peerset demand signaling,
    // based on the maximum number of outbound peers.
    let (mut demand_tx, demand_rx) =
        futures::channel::mpsc::channel::<MorePeers>(config.peerset_outbound_connection_limit());

    // Create a oneshot to send background task JoinHandles to the peer set
    let (handle_tx, handle_rx) = tokio::sync::oneshot::channel();

    // Connect the rx end to a PeerSet, wrapping new peers in load instruments.
    let peer_set = PeerSet::new(
        &config,
        block_gossip_peer_ips.clone(),
        discovered_peers,
        demand_tx.clone(),
        handle_rx,
        inv_receiver,
        bans_receiver.clone(),
        address_metrics,
        MinimumPeerVersion::new(latest_chain_tip, &config.network),
        None,
    );
    // Also route queued peer set requests as soon as a peer that might serve them is ready.
    let block_advertiser = peer_set.block_advertiser();
    let (mut peer_set, poll_peer_set_guard) = peer_set.into_buffer(constants::PEERSET_BUFFER_SIZE);
    peer_set.extend_tasks([
        address_book_updater_guard.abort_handle(),
        misbehavior_guard.abort_handle(),
    ]);

    // Connect peerset_tx to the 3 peer sources:
    //
    // 1. Incoming peer connections, via a listener.
    let listen_fut = accept_inbound_connections(
        config.clone(),
        tcp_listener,
        constants::MIN_INBOUND_PEER_CONNECTION_INTERVAL,
        listen_handshaker,
        peerset_tx.clone(),
        bans_receiver,
        block_gossip_peer_ips,
    );
    let listen_guard = tokio::spawn(listen_fut.in_current_span());
    peer_set.extend_tasks([listen_guard.abort_handle()]);

    // 2. Initial peers, specified in the config and cached on disk.
    let initial_peers_fut = add_initial_peers(
        config.clone(),
        outbound_connector.clone(),
        peerset_tx.clone(),
        address_book_service.clone(),
    );
    let initial_peers_join = tokio::spawn(initial_peers_fut.in_current_span());
    peer_set.extend_tasks([initial_peers_join.abort_handle()]);

    // 3. Outgoing peers we connect to in response to load.
    let (next_peer_service, mut crawl_service) =
        crawler_services(address_book_service.clone(), peer_set.background_service());

    // Wait for the initial seed peer count
    let mut initial_connections = initial_peers_join
        .wait_for_panics()
        .await
        .expect("unexpected error connecting to initial peers");
    let active_initial_peer_count = initial_connections.active.update_count();

    // We need to await the initial crawl here,
    // because zcashd rate-limits `addr`/`addrv2` messages per connection,
    // and if we only have one initial peer,
    // we need to ensure that its `Response::Addr` is used by the crawler.
    //
    // TODO: this might not be needed after we added the Connection peer address cache,
    //       try removing it in a future release?
    info!(
        ?active_initial_peer_count,
        "sending initial request for peers"
    );
    let _ = crawl_once(&mut crawl_service, Some(active_initial_peer_count)).await;

    // Compute remaining connections to open.
    let demand_count = config
        .peerset_initial_target_size
        .saturating_sub(initial_connections.active.update_count());

    for _ in 0..demand_count {
        let _ = demand_tx.try_send(MorePeers);
    }

    // Start the peer crawler
    let crawl_fut = crawl_and_dial(
        config.clone(),
        demand_tx,
        demand_rx,
        next_peer_service,
        crawl_service,
        address_book_service.clone(),
        outbound_connector,
        peerset_tx,
        initial_connections,
        address_book_updater,
    );
    let crawl_guard = tokio::spawn(crawl_fut.in_current_span());
    peer_set.extend_tasks([crawl_guard.abort_handle()]);

    // Start the peer disk cache updater
    let peer_cache_updater_fut = peer_cache_updater(config, address_book_service);
    let peer_cache_updater_guard = tokio::spawn(peer_cache_updater_fut.in_current_span());
    peer_set.extend_tasks([peer_cache_updater_guard.abort_handle()]);

    handle_tx
        .send(vec![
            listen_guard,
            crawl_guard,
            address_book_updater_guard,
            peer_cache_updater_guard,
            poll_peer_set_guard,
        ])
        .unwrap();

    (peer_set, address_book, misbehavior_tx, block_advertiser)
}

/// Outbound connections and untried bootstrap peers passed to the crawler at startup.
#[derive(Debug)]
struct InitialConnections {
    active: ActiveConnectionCounter,
    untried: ReconnectPriority,
    /// Startup dials leave no attempt in the address book, so recovery marks these as retries.
    dialed: HashSet<PeerSocketAddr>,
}

/// Use the provided `outbound_connector` to connect to the configured DNS seeder and
/// disk cache initial peers, then send the resulting peer connections over `peerset_tx`.
///
/// Also adds every initial peer address to the address book.
#[instrument(skip(config, outbound_connector, peerset_tx, address_book_service))]
async fn add_initial_peers<S>(
    config: Config,
    outbound_connector: S,
    mut peerset_tx: futures::channel::mpsc::Sender<DiscoveredPeer>,
    address_book_service: AddressBookService,
) -> Result<InitialConnections, BoxError>
where
    S: Service<
            OutboundConnectorRequest,
            Response = (PeerSocketAddr, peer::Client),
            Error = BoxError,
        > + Clone
        + Send
        + 'static,
    S::Future: Send + 'static,
{
    let (initial_peers, mut recovery) = select_initial_peers(&config, &address_book_service).await;
    let mut handshake_success_total: usize = 0;
    let mut handshake_error_total: usize = 0;

    let mut active_outbound_connections = ActiveConnectionCounter::new_counter_with(
        config.peerset_outbound_connection_limit(),
        "Outbound Connections",
    );

    // TODO: update when we add Tor peers or other kinds of addresses.
    let ipv4_peer_count = initial_peers.iter().filter(|ip| ip.is_ipv4()).count();
    let ipv6_peer_count = initial_peers.iter().filter(|ip| ip.is_ipv6()).count();
    info!(
        ?ipv4_peer_count,
        ?ipv6_peer_count,
        "connecting to initial peer set"
    );

    // # Security
    //
    // Resists distributed denial of service attacks by making sure that
    // new peer connections are initiated at least `MIN_OUTBOUND_PEER_CONNECTION_INTERVAL` apart.
    //
    // Seed attempts belong to this task, including when initialization is cancelled.
    let network = config.network.clone();
    let mut handshakes = JoinSet::new();
    for (i, addr) in initial_peers.iter().copied().enumerate() {
        let connection_tracker = active_outbound_connections.track_connection();
        let req = OutboundConnectorRequest {
            addr,
            connection_tracker,
        };
        let outbound_connector = outbound_connector.clone();
        let network = network.clone();

        // Spawn a new task to make the outbound connection.
        handshakes.spawn(
            async move {
                // Only spawn one outbound connector per
                // `MIN_OUTBOUND_PEER_CONNECTION_INTERVAL`,
                // by sleeping for the interval multiplied by the peer's index in the list.
                sleep(constants::MIN_OUTBOUND_PEER_CONNECTION_INTERVAL.saturating_mul(i as u32))
                    .await;

                // As soon as we create the connector future,
                // the handshake starts running as a spawned task.
                record_connection_attempt_started(&network, ConnectionDirection::Outbound, addr);
                let result = outbound_connector
                    .oneshot(req)
                    .map_err(move |e| (addr, e))
                    .await;
                record_connection_attempt_finished(
                    &network,
                    ConnectionDirection::Outbound,
                    addr,
                    result.as_ref().err().map(|(_, error)| error),
                );
                result
            }
            .in_current_span(),
        );
    }

    while let Some(handshake_result) = handshakes.join_next().await {
        let Ok(handshake_result) = handshake_result.panic_if_task_has_panicked() else {
            continue;
        };
        match handshake_result {
            Ok(change) => {
                handshake_success_total += 1;
                debug!(
                    ?handshake_success_total,
                    ?handshake_error_total,
                    ?change,
                    "an initial peer handshake succeeded"
                );

                // The connection limit makes sure this send doesn't block
                peerset_tx.send(change).await?;
            }
            Err((addr, ref e)) => {
                handshake_error_total += 1;

                if matches!(
                    e.downcast_ref::<peer::HandshakeError>(),
                    Some(peer::HandshakeError::RemoteNonceReuse)
                ) {
                    // Apply suppression before startup finishes, so the crawler cannot
                    // retry this initial target before its failure has been processed.
                    address_book_service
                        .clone()
                        .oneshot(AddressBookRequest::Change(MetaAddr::new_self_connection(
                            addr,
                        )))
                        .boxed()
                        .await?;
                }

                // this is verbose, but it's better than just hanging with no output when there are errors
                let mut expected_error = false;
                if let Some(io_error) = e.downcast_ref::<tokio::io::Error>() {
                    // Some systems only have IPv4, or only have IPv6,
                    // so these errors are not particularly interesting.
                    if io_error.kind() == tokio::io::ErrorKind::AddrNotAvailable {
                        expected_error = true;
                    }
                }

                if expected_error {
                    debug!(
                        successes = ?handshake_success_total,
                        errors = ?handshake_error_total,
                        ?addr,
                        ?e,
                        "an initial peer connection failed"
                    );
                } else {
                    info!(
                        successes = ?handshake_success_total,
                        errors = ?handshake_error_total,
                        ?addr,
                        %e,
                        "an initial peer connection failed"
                    );
                }
            }
        }

        // Security: Let other tasks run after each connection is processed.
        //
        // Avoids remote peers starving other Zebra tasks using initial connection successes or errors.
        tokio::task::yield_now().await;
    }

    let outbound_connections = active_outbound_connections.update_count();
    info!(
        ?handshake_success_total,
        ?handshake_error_total,
        ?outbound_connections,
        "finished connecting to initial seed and disk cache peers"
    );

    let untried = if active_outbound_connections.open_count() == 0 {
        recovery.retain(|(addr, _)| !initial_peers.contains(addr));
        recovery
            .into_iter()
            .map(|(addr, group)| (addr, group, false))
            .collect()
    } else {
        Arc::default()
    };
    Ok(InitialConnections {
        active: active_outbound_connections,
        untried,
        dialed: initial_peers,
    })
}

/// Adds every valid initial peer to the address book, then returns the peers to dial now
/// and the crawler's reconnection priority list.
///
/// The selection takes configured peers first, then public seeds and recent responders,
/// then older cached addresses, up to `peerset_initial_target_size`. It prefers the
/// network's default P2P port within each group, and picks randomly among equal peers.
///
/// The priority list pairs each selected, configured, or cached peer with the rank of its
/// group, lowest first. The crawler uses it only while Zebra has no outbound connection:
/// startup passes the peers it did not dial, and recovery passes the whole list.
///
/// Unselected DNS results stay ordinary address book candidates, behind eligible priority
/// peers. Once the dialed peers have failed, Zebra tries peers it already knows before more
/// answers from the seeders. DNS answers have no fixed limit, so leaving them out also keeps
/// the list within the configured peers, the cache, and the target. Priority does not skip
/// reconnection delays, so the crawler still reaches those DNS results.
async fn select_initial_peers(
    config: &Config,
    address_book_service: &AddressBookService,
) -> (HashSet<PeerSocketAddr>, Vec<(PeerSocketAddr, usize)>) {
    let peers = config.initial_peers_with_sources().await;
    let mut preferred_peers: BTreeMap<_, Vec<PeerSocketAddr>> = BTreeMap::new();

    let all_peers_count = peers.all.len();
    if all_peers_count > config.peerset_initial_target_size {
        info!(
            "limiting the initial peers list from {} to {}",
            all_peers_count, config.peerset_initial_target_size,
        );
    }

    for &peer_addr in &peers.all {
        let source = AttributePreference::preferred_from(peers.configured.contains(&peer_addr));
        let fallback = peers.fallback.contains(&peer_addr);
        let preference = PeerPreference::new(peer_addr, config.network.clone());

        match preference {
            Ok(preference) => preferred_peers
                .entry((source, fallback, preference))
                .or_default()
                .push(peer_addr),
            Err(error) => info!(
                ?peer_addr,
                ?error,
                "invalid initial peer from DNS seeder, configured IP address, or disk cache",
            ),
        }
    }

    // Send every initial peer to the address book, in preferred order.
    //
    // # Security
    //
    // Initial peers are limited because:
    // - the number of initial peers is limited
    // - this code runs at startup, then at most once every
    //   `MIN_INITIAL_PEER_RECOVERY_INTERVAL` while the node has no established outbound peers
    //
    // # Correctness
    //
    // Add peers through the address book service, rather than the change channel,
    // so later service requests, like the crawler's ready peer count, see them.
    for peer in preferred_peers.values().flatten() {
        // The address book serves each request without waiting, so this is quick.
        let added = address_book_service
            .clone()
            .oneshot(AddressBookRequest::Change(MetaAddr::new_initial_peer(
                *peer,
            )))
            .boxed()
            .await;
        if let Err(error) = added {
            debug!(?error, "error adding initial peer, is Zebra shutting down?");
            break;
        }
    }

    let mut selected = HashSet::new();
    let mut recovery = Vec::new();
    for (group, mut candidates) in preferred_peers.into_values().enumerate() {
        let (chosen, _) = candidates.partial_shuffle(
            &mut rand::rng(),
            config.peerset_initial_target_size - selected.len(),
        );
        selected.extend(chosen.iter().copied());

        // Keep configured and cached peers in priority order even outside the first batch.
        recovery.extend(
            candidates
                .into_iter()
                .filter(|addr| {
                    selected.contains(addr)
                        || peers.configured.contains(addr)
                        || peers.cached.contains(addr)
                })
                .map(|addr| (addr, group)),
        );
    }
    (selected, recovery)
}

/// Batches peer misbehaviour reports from `misbehavior_rx`, and sends them to the address
/// book every `flush_interval`.
///
/// Batching stops peers from keeping the address book mutex locked by repeatedly sending
/// invalid blocks or transactions.
///
/// Senders use `try_send()`, so this task keeps receiving while a flush is waiting for the
/// address book updater. Otherwise the channel could fill up during the flush, and new
/// reports would be dropped.
///
/// # Security
///
/// A report that bans a peer is sent right away, not at the next flush. A peer that serves a
/// forged body for a block that only it advertised would otherwise keep getting the requests for
/// that block until its ban landed, and the requester gives up after a few retries
/// (GHSA-g9rc-89v4-hhvf). Each peer address gets at most one early ban per `flush_interval`, and
/// banned peers are disconnected, so peers still can't keep the address book busy.
async fn batch_misbehavior_updates(
    mut misbehavior_rx: mpsc::Receiver<MisbehaviorReport>,
    address_book_updater: AddressBookChangeSender,
    flush_interval: Duration,
) {
    let mut batch = MisbehaviorBatch::default();
    let mut flush_timer = IntervalStream::new(tokio::time::interval(flush_interval));

    loop {
        tokio::select! {
            msg = misbehavior_rx.recv() => match msg {
                Some(report) => batch.add(report),
                None => break,
            },

            _ = flush_timer.next() => {
                for (_, report) in batch.start_interval() {
                    send_misbehavior_update(
                        &address_book_updater,
                        report,
                        &mut batch,
                        &mut misbehavior_rx,
                    )
                    .await;
                }
            },
        };

        while let Some(report) = batch.next_early_ban() {
            send_misbehavior_update(
                &address_book_updater,
                report,
                &mut batch,
                &mut misbehavior_rx,
            )
            .await;
        }
    }

    tracing::warn!("exiting misbehavior update batch task");
}

/// Sends `report` to the address book, and batches the reports received while the address book
/// updater is busy, which are sent later.
async fn send_misbehavior_update(
    address_book_updater: &AddressBookChangeSender,
    report: MisbehaviorReport,
    batch: &mut MisbehaviorBatch,
    misbehavior_rx: &mut mpsc::Receiver<MisbehaviorReport>,
) {
    let update = address_book_updater.send(MetaAddr::new_misbehavior(
        report.addr,
        report.score,
        report.reason,
    ));
    tokio::pin!(update);

    loop {
        tokio::select! {
            _ = &mut update => break,
            Some(report) = misbehavior_rx.recv() => batch.add(report),
        }
    }
}

/// The misbehavior reports batched during a flush interval.
#[derive(Debug, Default)]
struct MisbehaviorBatch {
    /// The batched reports, with the scores for the same peer summed.
    reports: HashMap<PeerSocketAddr, MisbehaviorReport>,

    /// The peers whose batched score reached the ban threshold during this flush interval.
    /// Each of them gets one early ban.
    early_bans: HashSet<PeerSocketAddr>,

    /// The peers in `early_bans` whose ban hasn't been sent yet.
    unsent_early_bans: Vec<PeerSocketAddr>,
}

impl MisbehaviorBatch {
    /// Adds `report` to the batch, summing the scores for the same peer.
    ///
    /// Only the peer in `report` can reach the ban threshold, so this never scans the batch.
    fn add(&mut self, report: MisbehaviorReport) {
        let addr = report.addr;
        // Keep the first reason: any report can cross the ban threshold.
        let score = report.score;
        let batched = self
            .reports
            .entry(addr)
            .and_modify(|batched| batched.score = batched.score.saturating_add(score))
            .or_insert(report);

        if batched.score >= constants::MAX_PEER_MISBEHAVIOR_SCORE && self.early_bans.insert(addr) {
            self.unsent_early_bans.push(addr);
        }
    }

    /// Returns the batched report for a peer that reached the ban threshold, if its early ban
    /// hasn't been sent yet.
    fn next_early_ban(&mut self) -> Option<MisbehaviorReport> {
        while let Some(addr) = self.unsent_early_bans.pop() {
            if let Some(report) = self.reports.remove(&addr) {
                return Some(report);
            }
        }

        None
    }

    /// Starts a new flush interval, and returns the reports batched during the last one.
    fn start_interval(&mut self) -> HashMap<PeerSocketAddr, MisbehaviorReport> {
        self.early_bans.clear();
        self.unsent_early_bans.clear();

        std::mem::take(&mut self.reports)
    }
}

/// Open a peer connection listener on `config.listen_addr`,
/// returning the opened [`TcpListener`], and the address it is bound to.
///
/// If the listener is configured to use an automatically chosen port (port `0`),
/// then the returned address will contain the actual port.
///
/// # Panics
///
/// If opening the listener fails.
#[instrument(skip(config), fields(addr = ?config.listen_addr))]
pub(crate) async fn open_listener(config: &Config) -> (TcpListener, SocketAddr) {
    // Warn if we're configured using the wrong network port.
    if let Err(wrong_addr) =
        address_is_valid_for_inbound_listeners(config.listen_addr, config.network.clone())
    {
        warn!(
            "We are configured with address {} on {:?}, but it could cause network issues. \
             The default port for {:?} is {}. Error: {wrong_addr:?}",
            config.listen_addr,
            config.network,
            config.network,
            config.network.default_port(),
        );
    }

    info!(
        "Trying to open Zcash protocol endpoint at {}...",
        config.listen_addr
    );
    let listener_result = TcpListener::bind(config.listen_addr).await;

    let listener = match listener_result {
        Ok(l) => l,
        Err(e) => panic!(
            "Opening Zcash network protocol listener {:?} failed: {e:?}. \
             Hint: Check if another zebrad or zcashd process is running. \
             Try changing the network listen_addr in the Zebra config.",
            config.listen_addr,
        ),
    };

    let local_addr = listener
        .local_addr()
        .expect("unexpected missing local addr for open listener");
    info!("Opened Zcash protocol endpoint at {}", local_addr);

    (listener, local_addr)
}

/// Listens for peer connections on `addr`, then sets up each connection as a
/// Zcash peer.
///
/// Uses `handshaker` to perform a Zcash network protocol handshake, and sends
/// the [`peer::Client`] result over `peerset_tx`.
///
/// Limits the number of active inbound connections based on `config`,
/// and waits `min_inbound_peer_connection_interval` between connections.
#[instrument(skip(config, listener, handshaker, peerset_tx), fields(listener_addr = ?listener.local_addr()))]
async fn accept_inbound_connections<S>(
    config: Config,
    listener: TcpListener,
    min_inbound_peer_connection_interval: Duration,
    handshaker: S,
    peerset_tx: futures::channel::mpsc::Sender<DiscoveredPeer>,
    bans_receiver: watch::Receiver<BanList>,
    zcashd_compat_peer_ips: Vec<IpAddr>,
) -> Result<(), BoxError>
where
    S: Service<peer::HandshakeRequest<TcpStream>, Response = peer::Client, Error = BoxError>
        + Clone,
    S::Future: Send + 'static,
{
    let mut recent_inbound_connections =
        recent_by_ip::RecentByIp::new(None, Some(config.max_connections_per_ip));

    let mut active_inbound_connections = ActiveConnectionCounter::new_counter_with(
        config.peerset_inbound_connection_limit(),
        "Inbound Connections",
    );
    let zcashd_compat_peer_ips: HashSet<_> = zcashd_compat_peer_ips
        .into_iter()
        .map(|ip| canonical_socket_addr(SocketAddr::new(ip, 0)).ip())
        .collect();
    // Reserve one inbound slot per configured sidecar IP, always leaving at
    // least one public slot. Reserved slots are a fast path, not a cap:
    // when they are taken, further connections from listed IPs compete for
    // public slots like any other peer, so an unrelated local process (or a
    // sidecar reconnecting before its dead connection is noticed) can never
    // lock the real sidecar out of the node.
    let zcashd_compat_reserved_slots = zcashd_compat_peer_ips
        .len()
        .min(config.peerset_inbound_connection_limit().saturating_sub(1));
    let mut active_zcashd_compat_connections = ActiveConnectionCounter::new_counter_with(
        zcashd_compat_reserved_slots,
        "zcashd-compat Inbound Connections",
    );
    let public_inbound_connection_limit = config
        .peerset_inbound_connection_limit()
        .saturating_sub(zcashd_compat_reserved_slots);

    // Dropping the listener also aborts unfinished handshakes.
    let mut handshakes = JoinSet::new();

    loop {
        // Check for panics in finished tasks, before accepting new connections
        let inbound_result = tokio::select! {
            biased;
            next_handshake_res = handshakes.join_next(), if !handshakes.is_empty() => {
                // The task has already sent the peer change to the peer set.
                let _ = next_handshake_res
                    .expect("the handshake set is not empty")
                    .panic_if_task_has_panicked();
                continue;
            },

            // This future must wait until new connections are available: it can't have a timeout.
            inbound_result = listener.accept() => inbound_result,
        };

        if let Ok((tcp_stream, addr)) = inbound_result {
            // # Security
            //
            // Canonicalize the accepted address before it is used as a key. On a
            // dual-stack listener an IPv4 peer connects as IPv4-mapped IPv6, but
            // bans and misbehaviour updates are keyed on the canonical IPv4 address.
            // This address also becomes the peer set key and the per-IP limiter key
            // below, so canonicalizing once here keeps all of them in the same form.
            let addr: PeerSocketAddr = canonical_peer_addr(addr);
            record_connection_attempt_started(&config.network, ConnectionDirection::Inbound, addr);

            // # Security
            //
            // Bans are keyed by peer group, which unmaps IPv4-mapped IPv6 and
            // masks IPv6 to its `/64`. So a peer cannot dodge a ban — and then
            // be granted the zcashd-compat sidecar privileges below — by
            // connecting as IPv4-mapped IPv6 on a dual-stack listener, or from
            // another address in a banned `/64`.
            let canonical_ip = canonical_socket_addr(addr.remove_socket_addr_privacy()).ip();
            let bans = bans_receiver.borrow().clone();
            if bans.is_banned(addr.ip()) {
                debug!(?addr, "banned inbound connection attempt");
                record_inbound_connection_rejected(&config.network, addr, "banned");
                std::mem::drop(tcp_stream);
                continue;
            }

            let active_public_inbound_connections = active_inbound_connections.update_count();
            let active_zcashd_compat_inbound_connections =
                active_zcashd_compat_connections.update_count();
            let active_total_inbound_connections =
                active_public_inbound_connections + active_zcashd_compat_inbound_connections;
            let is_zcashd_compat_peer = zcashd_compat_peer_ips.contains(&canonical_ip);

            // The peer already opened a connection to us.
            // So we want to increment the connection count as soon as possible.
            //
            // Sidecar-listed IPs use a reserved slot when one is free, and
            // otherwise fall back to competing for a public slot (including
            // the recent-IP rate limit), so a taken reserved slot delays a
            // sidecar rather than locking it out.
            let use_reserved_slot = is_zcashd_compat_peer
                && active_zcashd_compat_inbound_connections < zcashd_compat_reserved_slots
                && active_total_inbound_connections < config.peerset_inbound_connection_limit();

            let connection_tracker = if use_reserved_slot {
                active_zcashd_compat_connections.track_connection()
            } else if active_public_inbound_connections >= public_inbound_connection_limit
                || active_total_inbound_connections >= config.peerset_inbound_connection_limit()
                || recent_inbound_connections.is_past_limit_or_add(addr.ip())
            {
                // Too many open inbound connections or pending handshakes already.
                // Close the connection.
                record_inbound_connection_rejected(
                    &config.network,
                    addr,
                    "capacity_or_rate_limited",
                );
                std::mem::drop(tcp_stream);
                // Allow invalid connections to be cleared quickly,
                // but still put a limit on our CPU and network usage from failed connections.
                tokio::time::sleep(constants::MIN_INBOUND_PEER_FAILED_CONNECTION_INTERVAL).await;
                continue;
            } else {
                active_inbound_connections.track_connection()
            };
            debug!(
                inbound_connections = ?active_total_inbound_connections,
                ?is_zcashd_compat_peer,
                "handshaking on an open inbound peer connection"
            );

            accept_inbound_handshake(
                config.network.clone(),
                addr,
                handshaker.clone(),
                tcp_stream,
                connection_tracker,
                peerset_tx.clone(),
                &mut handshakes,
            )
            .await?;

            // Rate-limit inbound connection handshakes.
            // But sleep longer after a successful connection,
            // so we can clear out failed connections at a higher rate.
            //
            // If there is a flood of connections,
            // this stops Zebra overloading the network with handshake data.
            //
            // Zebra can't control how many queued connections are waiting,
            // but most OSes also limit the number of queued inbound connections on a listener port.
            tokio::time::sleep(min_inbound_peer_connection_interval).await;
        } else {
            // Allow invalid connections to be cleared quickly,
            // but still put a limit on our CPU and network usage from failed connections.
            debug!(?inbound_result, "error accepting inbound connection");
            tokio::time::sleep(constants::MIN_INBOUND_PEER_FAILED_CONNECTION_INTERVAL).await;
        }

        // Security: Let other tasks run after each connection is processed.
        //
        // Avoids remote peers starving other Zebra tasks using inbound connection successes or
        // errors.
        //
        // Preventing a denial of service is important in this code, so we want to sleep *and* make
        // the next connection after other tasks have run. (Sleeps are not guaranteed to do that.)
        tokio::task::yield_now().await;
    }
}

/// Set up a new inbound connection as a Zcash peer.
///
/// Uses `handshaker` to perform a Zcash network protocol handshake, and sends
/// the [`peer::Client`] result over `peerset_tx`.
//
// TODO: when we support inbound proxies, distinguish between proxied listeners and
//       direct listeners in the span generated by this instrument macro
#[instrument(skip(handshaker, tcp_stream, connection_tracker, peerset_tx, handshakes))]
async fn accept_inbound_handshake<S>(
    network: Network,
    addr: PeerSocketAddr,
    mut handshaker: S,
    tcp_stream: TcpStream,
    connection_tracker: ConnectionTracker,
    peerset_tx: futures::channel::mpsc::Sender<DiscoveredPeer>,
    handshakes: &mut JoinSet<()>,
) -> Result<(), BoxError>
where
    S: Service<peer::HandshakeRequest<TcpStream>, Response = peer::Client, Error = BoxError>
        + Clone,
    S::Future: Send + 'static,
{
    let connected_addr = peer::ConnectedAddr::new_inbound_direct(addr);

    debug!("got incoming connection");

    peer::set_tcp_nodelay(&tcp_stream);

    // # Correctness
    //
    // Holding the drop guard returned by Span::enter across .await points will
    // result in incorrect traces if it yields.
    //
    // This await is okay because the handshaker's `poll_ready` method always returns Ready.
    handshaker.ready().await?;

    // Construct a handshake future but do not drive it yet....
    let handshake = handshaker.call(HandshakeRequest {
        data_stream: tcp_stream,
        connected_addr,
        connection_tracker,
    });
    // ... instead, spawn a new task to handle this connection
    let mut peerset_tx = peerset_tx.clone();

    handshakes.spawn(
        async move {
            let handshake_result = handshake.await;
            record_connection_attempt_finished(
                &network,
                ConnectionDirection::Inbound,
                addr,
                handshake_result.as_ref().err(),
            );

            if let Ok(client) = handshake_result {
                // The connection limit makes sure this send doesn't block
                let _ = peerset_tx.send((addr, client)).await;
            } else {
                debug!(?handshake_result, "error handshaking with inbound peer");
            }
        }
        .in_current_span(),
    );

    Ok(())
}

/// An action that the peer crawler can take.
enum CrawlerAction {
    /// Drop the demand signal because there are too many pending handshakes.
    DemandDrop,
    /// Initiate a handshake to the next candidate peer in response to demand.
    ///
    /// If there are no available candidates, crawl existing peers.
    DemandHandshakeOrCrawl,
    /// Crawl existing peers for more peers, and queue dial attempts to fill
    /// any spare outbound connection capacity, in response to a timer `tick`.
    TimerCrawl { tick: Instant },
    /// Clear a finished handshake.
    HandshakeFinished,
    /// Clear a finished demand crawl (DemandHandshakeOrCrawl with no peers).
    DemandCrawlFinished,
    /// Clear a finished TimerCrawl, with `ready_candidates` candidates ready after crawling.
    TimerCrawlFinished { ready_candidates: usize },
    /// Clear a finished re-add of the initial peers, with the chosen `recovered_peers`
    /// and the number of `ready_candidates` left ready to dial.
    InitialPeersReadded {
        recovered_peers: Vec<(PeerSocketAddr, usize)>,
        ready_candidates: usize,
    },
}

/// Given a channel `demand_rx` that signals a need for new peers, try to find
/// and connect to new peers, and send the resulting `peer::Client`s through the
/// `peerset_tx` channel.
///
/// Crawl for new peers every `config.crawl_new_peer_interval`.
/// Also crawl whenever there is demand, but no new candidate peers.
/// After crawling, try to connect to one new peer using `outbound_connector`.
///
/// On every crawl timer tick, also queue a dial attempt for each spare outbound
/// connection slot that has a candidate ready to dial, so the peer set keeps
/// growing until it reaches `config.peerset_outbound_connection_limit()` or
/// runs out of ready candidates.
///
/// If a handshake fails, restore the unused demand signal by sending it to
/// `demand_tx`.
///
/// The crawler terminates when a crawl or `peerset_tx` returns a
/// permanent internal error. Transient errors and individual peer errors should
/// be handled within the crawler.
///
/// If a timer crawl finishes with no ready candidates and no outbound connections or
/// handshakes, or with no established outbound connections for at least
/// [`constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL`], re-add the initial peers to the
/// address book, at most once every [`constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL`].
/// This resolves the DNS seeders and reloads the disk cache again, and makes failed
/// initial peers eligible for another connection attempt after the usual reconnection delay.
///
/// Uses `initial_connections` to limit the number of active outbound connections
/// across both the initial peers and crawler. The limit is based on `config`.
#[allow(clippy::too_many_arguments)]
#[instrument(
    skip(
        config,
        demand_tx,
        demand_rx,
        next_peer_service,
        crawl_service,
        address_book_service,
        outbound_connector,
        peerset_tx,
        initial_connections,
        address_book_updater,
    ),
    fields(
        new_peer_interval = ?config.crawl_new_peer_interval,
    )
)]
async fn crawl_and_dial<C, S>(
    config: Config,
    mut demand_tx: futures::channel::mpsc::Sender<MorePeers>,
    mut demand_rx: futures::channel::mpsc::Receiver<MorePeers>,
    next_peer_service: NextPeerService,
    crawl_service: CrawlService<S>,
    address_book_service: AddressBookService,
    outbound_connector: C,
    peerset_tx: futures::channel::mpsc::Sender<DiscoveredPeer>,
    initial_connections: InitialConnections,
    address_book_updater: AddressBookChangeSender,
) -> Result<(), BoxError>
where
    C: Service<
            OutboundConnectorRequest,
            Response = (PeerSocketAddr, peer::Client),
            Error = BoxError,
        > + Clone
        + Send
        + 'static,
    C::Future: Send + 'static,
    S: Service<Request, Response = Response, Error = BoxError> + Clone + Send + Sync + 'static,
    S::Future: Send + 'static,
{
    use CrawlerAction::*;

    let mut active_outbound_connections = initial_connections.active;
    info!(
        crawl_new_peer_interval = ?config.crawl_new_peer_interval,
        outbound_connections = ?active_outbound_connections.update_count(),
        "starting the peer address crawler",
    );

    // # Concurrency
    //
    // The candidate selection and crawl services are cheap cloneable handles,
    // sharing their rate limits across clones. So tasks using them can be
    // spawned and run concurrently, without any locking. Previously, Zebra
    // has had deadlocks and long hangs caused by running dependent candidate
    // set futures in the same async task.

    // Dropping the crawler also aborts unfinished crawls and outbound handshakes.
    let mut handshakes = JoinSet::new();

    let mut crawl_timer = tokio::time::interval(config.crawl_new_peer_interval);
    // If the crawl is delayed, also delay all future crawls.
    // (Shorter intervals just add load, without any benefit.)
    crawl_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut crawl_timer = IntervalStream::new(crawl_timer).map(|tick| TimerCrawl { tick });

    // With only local initial peers, or without any configured peers or disk cache, there is nothing to re-add.
    let has_initial_peer_sources = !config.initial_peer_hostnames().is_empty()
        || (config.cache_dir.is_enabled() && !config.network.local_initial_peers_only());
    let mut last_initial_peer_readd: Option<Instant> = None;
    let mut recovered_initial_peers = initial_connections.untried;
    let mut disconnected_since: Option<Instant> =
        (active_outbound_connections.open_count() == 0).then(Instant::now);

    // # Concurrency
    //
    // To avoid hangs and starvation, the crawler must spawn a separate task for each crawl
    // and handshake, so they can make progress independently (and avoid deadlocking each other).
    loop {
        metrics::gauge!(
            "crawler.in_flight_handshakes",
            "network" => network_kind_label(&config.network),
        )
        // Precision loss only affects this diagnostic count; usize values fit within f64's range.
        .set(handshakes.len() as f64);

        let crawler_action = tokio::select! {
            biased;
            // Check for completed handshakes first, because the rest of the app needs them.
            // Pending handshakes are limited by the connection limit.
            next_handshake_res = handshakes.join_next(), if !handshakes.is_empty() => {
                match next_handshake_res
                    .expect("the handshake set is not empty")
                    .panic_if_task_has_panicked()
                {
                    Ok(action) => action,
                    Err(_cancelled) => continue,
                }
            },
            // The timer is rate-limited
            next_timer = crawl_timer.next() => Ok(next_timer.expect("timers never terminate")),
            // Turn any new demand into an action, based on the crawler's current state.
            //
            // # Concurrency
            //
            // Demand is potentially unlimited, so it must go last in a biased select!.
            next_demand = demand_rx.next() => next_demand.ok_or("demand stream closed, is Zebra shutting down?".into()).map(|MorePeers|{
                if active_outbound_connections.update_count() >= config.peerset_outbound_connection_limit() {
                    // Too many open outbound connections or pending handshakes already
                    DemandDrop
                } else {
                    DemandHandshakeOrCrawl
                }
            })
        };

        match crawler_action {
            // Dummy actions
            Ok(DemandDrop) => {
                // This is set to trace level because when the peerset is
                // congested it can generate a lot of demand signal very rapidly.
                trace!("too many open connections or in-flight handshakes, dropping demand signal");
            }

            // Spawned tasks
            Ok(DemandHandshakeOrCrawl) => {
                let mut next_peer_service = next_peer_service.clone();
                let crawl_service = crawl_service.clone();
                let outbound_connector = outbound_connector.clone();
                let peerset_tx = peerset_tx.clone();
                let address_book_updater = address_book_updater.clone();
                let demand_tx = demand_tx.clone();
                let network = config.network.clone();
                let priority_addrs = recovered_initial_peers.clone();

                // Increment the connection count before we spawn the connection.
                let outbound_connection_tracker = active_outbound_connections.track_connection();
                let outbound_connections = active_outbound_connections.update_count();
                debug!(?outbound_connections, "opening an outbound peer connection");

                // Spawn each handshake or crawl into an independent task, so handshakes can make
                // progress while crawls are running.
                //
                // # Concurrency
                //
                // The peer crawler must be able to make progress even if some handshakes are
                // rate-limited. So the next peer pacing is awaited inside the spawned task.
                handshakes.spawn(
                    async move {
                        // Try to get the next available peer for a handshake, preferring
                        // eligible recovered initial peers ahead of untried gossiped peers
                        // while sharing `next_peer_service`'s rate limiter.
                        let candidate = next_reconnect_peer_with_priority(
                            &mut next_peer_service,
                            priority_addrs,
                        )
                        .await;

                        if let Some(candidate) = candidate {
                            // we don't need to spawn here, because there's nothing running concurrently
                            dial(
                                network,
                                candidate,
                                outbound_connector,
                                outbound_connection_tracker,
                                outbound_connections,
                                peerset_tx,
                                address_book_updater,
                                demand_tx,
                            )
                            .await?;

                            Ok(HandshakeFinished)
                        } else {
                            // There weren't any peers, so try to get more peers.
                            debug!("demand for peers but no available candidates");

                            crawl(crawl_service, demand_tx).await?;

                            Ok(DemandCrawlFinished)
                        }
                    }
                    .in_current_span(),
                );
            }
            Ok(TimerCrawl { tick }) => {
                let crawl_service = crawl_service.clone();
                let address_book_service = address_book_service.clone();
                let crawl_demand_tx = demand_tx.clone();
                let spare_capacity = config
                    .peerset_outbound_connection_limit()
                    .saturating_sub(active_outbound_connections.update_count());

                handshakes.spawn(
                    async move {
                        debug!(
                            ?tick,
                            spare_capacity,
                            "crawling for more peers in response to the crawl timer"
                        );

                        // Keep trying to fill the peer set up to the outbound connection limit.
                        queue_ready_candidate_demand(
                            &address_book_service,
                            crawl_demand_tx.clone(),
                            spare_capacity,
                        )
                        .await;

                        crawl(crawl_service, crawl_demand_tx).await?;

                        // The crawl may have found candidates, so refresh the recovery snapshot.
                        let ready_candidates = ready_peer_count(&address_book_service).await;
                        Ok(TimerCrawlFinished { ready_candidates })
                    }
                    .in_current_span(),
                );
            }

            // Completed spawned tasks
            Ok(HandshakeFinished) => {
                // Already logged in dial()
            }
            Ok(DemandCrawlFinished) => {
                // This is set to trace level because when the peerset is
                // congested it can generate a lot of demand signal very rapidly.
                trace!("demand-based crawl finished");
            }
            Ok(TimerCrawlFinished { ready_candidates }) => {
                debug!("timer-based crawl finished");

                let established_outbound_connections = active_outbound_connections.open_count();
                let total_outbound_connections = active_outbound_connections.update_count();
                if established_outbound_connections > 0 {
                    disconnected_since = None;
                    if !recovered_initial_peers.is_empty() {
                        recovered_initial_peers = Arc::default();
                    }
                } else {
                    disconnected_since.get_or_insert_with(Instant::now);
                }

                let readd_is_due = last_initial_peer_readd.is_none_or(|last_readd| {
                    last_readd.elapsed() >= constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL
                });
                let stuck_disconnected = disconnected_since.is_some_and(|since| {
                    since.elapsed() >= constants::MIN_INITIAL_PEER_RECOVERY_INTERVAL
                });

                // Inbound peers don't stop a re-add: outbound peers are chosen by this node,
                // so they are harder for an attacker to control.
                //
                // Re-add immediately when completely idle with no ready candidates and no
                // outbound connections or in-flight handshakes, or after a full recovery
                // interval with no established outbound connections (even if unverified
                // gossiped candidates are still ready or being dialed).
                let idle_without_peers = ready_candidates == 0 && total_outbound_connections == 0;
                if has_initial_peer_sources
                    && readd_is_due
                    && (idle_without_peers || stuck_disconnected)
                {
                    warn!(
                        ?ready_candidates,
                        "no established outbound peer connections, \
                         adding the initial peers again. \
                         Hint: check the network connection and the configured initial peers",
                    );
                    last_initial_peer_readd = Some(Instant::now());

                    let config = config.clone();
                    let address_book_service = address_book_service.clone();

                    handshakes.spawn(
                        async move {
                            // Resolving DNS retries until it finds a peer when there are no
                            // cached peers, so stop it before the next re-add.
                            let recovered_peers = match tokio::time::timeout(
                                constants::INITIAL_PEER_RECOVERY_TIMEOUT,
                                select_initial_peers(&config, &address_book_service),
                            )
                            .await
                            {
                                Ok((_, recovery)) => recovery,
                                Err(_elapsed) => {
                                    info!(
                                        timeout = ?constants::INITIAL_PEER_RECOVERY_TIMEOUT,
                                        "timed out resolving the initial peers, \
                                         retrying after the next recovery interval",
                                    );
                                    Vec::new()
                                }
                            };

                            let ready_candidates = ready_peer_count(&address_book_service).await;

                            Ok(InitialPeersReadded {
                                recovered_peers,
                                ready_candidates,
                            })
                        }
                        .in_current_span(),
                    );
                }
            }
            Ok(InitialPeersReadded {
                recovered_peers,
                ready_candidates,
            }) => {
                // Prioritize eligible recovered initial peers ahead of untried gossiped
                // peers on subsequent outbound dials until an outbound peer connects.
                recovered_initial_peers = recovered_peers
                    .into_iter()
                    .map(|(addr, group)| (addr, group, initial_connections.dialed.contains(&addr)))
                    .collect();

                // Recompute spare capacity after DNS resolution finishes so dials that
                // failed while resolving initial peers don't suppress recovery demand.
                let spare_capacity = config
                    .peerset_outbound_connection_limit()
                    .saturating_sub(active_outbound_connections.update_count());
                for _ in 0..spare_capacity.min(ready_candidates) {
                    if demand_tx.try_send(MorePeers).is_err() {
                        break;
                    }
                }
                info!(?ready_candidates, "finished adding the initial peers again");
            }

            // Fatal errors and shutdowns
            Err(error) => {
                info!(?error, "crawler task exiting due to an error");
                return Err(error);
            }
        }

        // Security: Let other tasks run after each crawler action is processed.
        //
        // Avoids remote peers starving other Zebra tasks using outbound connection errors.
        tokio::task::yield_now().await;
    }
}

/// Queue a dial attempt using `demand_tx` for each of the `spare_capacity` outbound slots
/// that has a candidate ready to dial. Returns the number of ready candidates.
///
/// Capping the queued attempts at the ready candidate count avoids spawning fallback crawls
/// for demand that can't be met. The demand handler re-checks the connection limit before
/// each handshake, so excess signals are dropped, and failed handshakes restore their
/// demand signal.
async fn queue_ready_candidate_demand(
    address_book_service: &AddressBookService,
    mut demand_tx: futures::channel::mpsc::Sender<MorePeers>,
    spare_capacity: usize,
) -> usize {
    let ready_candidates = ready_peer_count(address_book_service).await;

    for _ in 0..spare_capacity.min(ready_candidates) {
        if demand_tx.try_send(MorePeers).is_err() {
            break;
        }
    }

    ready_candidates
}

/// Try to get more peers using `crawl_service`, then queue a connection attempt using `demand_tx`.
/// If there were no new peers, the connection attempt is skipped.
#[instrument(skip(crawl_service, demand_tx))]
async fn crawl<S>(
    mut crawl_service: CrawlService<S>,
    mut demand_tx: futures::channel::mpsc::Sender<MorePeers>,
) -> Result<(), BoxError>
where
    S: Service<Request, Response = Response, Error = BoxError> + Clone + Send + Sync + 'static,
    S::Future: Send + 'static,
{
    // Crawls have timeouts, and are served without locks,
    // so this call shouldn't hang.
    let more_peers = match crawl_once(&mut crawl_service, None).await {
        Ok(more_peers) => more_peers,
        Err(e) => {
            info!(
                ?e,
                "crawl service returned an error, is Zebra shutting down?"
            );
            return Err(e);
        }
    };

    // If we got more peers, try to connect to a new peer on our next loop.
    //
    // # Security
    //
    // Crawls are rate-limited by the crawl service,
    // and we only try peers if a crawl actually ran.
    //
    // So if all peers have had a recent attempt, and there was recent crawl
    // with no peers, the channel will drain. This prevents useless crawl attempt
    // loops.
    if let Some(more_peers) = more_peers {
        if let Err(send_error) = demand_tx.try_send(more_peers) {
            if send_error.is_disconnected() {
                // Zebra is shutting down
                return Err(send_error.into());
            }
        }
    }

    Ok(())
}

/// Try to connect to `candidate` using `outbound_connector`.
/// Uses `outbound_connection_tracker` to track the active connection count.
///
/// On success, sends peers to `peerset_tx`.
/// On failure, marks the peer as failed in the address book,
/// then re-adds demand to `demand_tx`.
#[allow(clippy::too_many_arguments)]
#[instrument(skip(
    outbound_connector,
    outbound_connection_tracker,
    outbound_connections,
    peerset_tx,
    address_book_updater,
    demand_tx
))]
async fn dial<C>(
    network: Network,
    candidate: MetaAddr,
    mut outbound_connector: C,
    outbound_connection_tracker: ConnectionTracker,
    outbound_connections: usize,
    mut peerset_tx: futures::channel::mpsc::Sender<DiscoveredPeer>,
    address_book_updater: AddressBookChangeSender,
    mut demand_tx: futures::channel::mpsc::Sender<MorePeers>,
) -> Result<(), BoxError>
where
    C: Service<
            OutboundConnectorRequest,
            Response = (PeerSocketAddr, peer::Client),
            Error = BoxError,
        > + Clone
        + Send
        + 'static,
    C::Future: Send + 'static,
{
    // If Zebra only has a few connections, we log connection failures at info level,
    // so users can diagnose and fix the problem. This defines the threshold for info logs.
    const MAX_CONNECTIONS_FOR_INFO_LOG: usize = 5;

    // # Correctness
    //
    // To avoid hangs, the dialer must only await:
    // - functions that return immediately, or
    // - functions that have a reasonable timeout

    debug!(?candidate.addr, "attempting outbound connection in response to demand");

    // the connector is always ready, so this can't hang
    let outbound_connector = outbound_connector.ready().await?;

    let req = OutboundConnectorRequest {
        addr: candidate.addr,
        connection_tracker: outbound_connection_tracker,
    };

    // the handshake has timeouts, so it shouldn't hang
    record_connection_attempt_started(&network, ConnectionDirection::Outbound, candidate.addr);
    let handshake_result: Result<(PeerSocketAddr, peer::Client), BoxError> =
        outbound_connector.call(req).map(Into::into).await;
    record_connection_attempt_finished(
        &network,
        ConnectionDirection::Outbound,
        candidate.addr,
        handshake_result.as_ref().err(),
    );

    match handshake_result {
        Ok((address, client)) => {
            debug!(?candidate.addr, "successfully dialed new peer");

            // The connection limit makes sure this send doesn't block.
            peerset_tx.send((address, client)).await?;
        }
        // The connection was never opened, or it failed the handshake and was dropped.
        Err(error) => {
            // Silence verbose info logs in production, but keep logs if the number of connections is low.
            // Also silence them completely in tests.
            if outbound_connections <= MAX_CONNECTIONS_FOR_INFO_LOG && !cfg!(test) {
                info!(?error, ?candidate.addr, "failed to make outbound connection to peer");
            } else {
                debug!(?error, ?candidate.addr, "failed to make outbound connection to peer");
            }
            report_failed(address_book_updater.clone(), candidate, &error).await;

            // The demand signal that was taken out of the queue to attempt to connect to the
            // failed candidate never turned into a connection, so add it back.
            //
            // # Security
            //
            // Handshake failures are rate-limited by peer attempt timeouts.
            if let Err(send_error) = demand_tx.try_send(MorePeers) {
                if send_error.is_disconnected() {
                    // Zebra is shutting down
                    return Err(send_error.into());
                }
            }
        }
    }

    Ok(())
}

/// Mark `addr` as a failed peer to `address_book_updater`.
#[instrument(skip(address_book_updater))]
async fn report_failed(
    address_book_updater: AddressBookChangeSender,
    addr: MetaAddr,
    error: &BoxError,
) {
    let addr = if matches!(
        error.downcast_ref::<peer::HandshakeError>(),
        Some(peer::HandshakeError::RemoteNonceReuse)
    ) {
        MetaAddr::new_self_connection(addr.addr)
    } else {
        // Preserve ordinary retry behavior for other connection failures.
        MetaAddr::new_errored(addr.addr, None)
    };

    // Ignore send errors on Zebra shutdown.
    let _ = address_book_updater.send(addr).await;
}
