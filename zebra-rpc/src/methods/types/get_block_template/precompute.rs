//! A precomputed block template for the `getblocktemplate` RPC.
//!
//! Miners call `getblocktemplate` far more often than the chain tip or the mempool change, and
//! building a template needs a state read, a mempool read, ZIP-317 transaction selection, and a
//! coinbase transaction, which re-runs a shielded proof when the miner address has a shielded
//! component. So [`run()`] keeps a template for the current chain tip ready in a [`TemplateCache`],
//! and the RPC only has to check that the template still extends the tip.
//!
//! The precomputed template can be a few seconds behind the mempool, which costs the miner the fees
//! of the transactions that arrived in the meantime, until the next refresh. But it is never behind
//! the chain: the RPC ignores a template whose previous block hash isn't the current tip, and
//! [`run()`] publishes a coinbase-only template for a new tip as soon as it sees one. If the state
//! is already verifying a block on top of that tip, the template on that block is built first.
//!
//! When a block from a peer has a valid proof of work, the state publishes early mining work on it
//! while it verifies the block's transactions. [`run()`] builds the coinbase-only template on that
//! block straight away, but only publishes it once the block is the chain tip. So miners never work
//! on a block that Zebra hasn't committed, and they get work on a new block from a peer as soon as
//! it is committed, without waiting for a template build.

use std::{sync::Arc, time::Duration};

use jsonrpsee::core::RpcResult;
use tokio::{
    sync::{broadcast, watch},
    task::JoinHandle,
    time::{sleep, sleep_until, Instant},
};

use tower::ServiceExt;

use zebra_chain::{
    amount::{Amount, NegativeOrZero},
    block::{self, Height},
    chain_sync_status::ChainSyncStatus,
    chain_tip::ChainTip,
    parameters::{Network, NetworkUpgrade},
    serialization::{DateTime32, Duration32, ZcashSerialize},
    work::difficulty::ParameterDifficulty,
};
use zebra_consensus::router::service_trait::BlockVerifierService;
use zebra_node_services::mempool::{MempoolChange, MempoolService};
use zebra_state::{GetBlockTemplateChainInfo, ReadRequest, ReadResponse, ReadState};

use crate::{
    methods::types::{
        long_poll::{LongPollId, LongPollInput},
        transaction::TransactionTemplate,
    },
    server::error::MapError,
};

use super::{
    check_synced_to_tip,
    constants::MEMPOOL_LONG_POLL_INTERVAL,
    fetch_chain_info, fetch_mempool_transactions, nsm_value_balance_for_next_block,
    proposal::{proposal_block_from_template, BlockTemplateTimeSource, ProposalTransactions},
    zip317::select_mempool_transactions,
    BlockTemplateResponse, CoinbaseCache, MinerParams,
};

#[cfg(test)]
mod tests;

/// How long `getblocktemplate` waits for [`run()`] to publish a template for the current chain
/// tip, before building a template itself.
///
/// [`run()`] publishes a coinbase-only template as soon as it sees a tip change, so this timeout
/// only expires if that task is busy building a template, or isn't running at all.
pub(crate) const NEW_TIP_TIMEOUT: Duration = Duration::from_secs(1);

/// The same wait, for a miner address with a shielded component.
///
/// Building a template for a shielded address runs a coinbase proof, which takes seconds. So
/// giving up on the updater is the expensive option, not the cheap one: every waiting request
/// starts a proof of its own, alongside the one the updater is already running, which is the
/// per-request proving this cache exists to avoid.
///
/// Wait long enough to cover a proof and the rest of the build, but not forever, so a wedged
/// updater still can't stall `getblocktemplate` indefinitely.
pub(crate) const SHIELDED_NEW_TIP_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `getblocktemplate` waits for [`run()`] to publish a template for the current chain
/// tip, when it pays `miner_params`.
pub(crate) fn new_tip_timeout(miner_params: &MinerParams) -> Duration {
    if miner_params.has_shielded_component() {
        SHIELDED_NEW_TIP_TIMEOUT
    } else {
        NEW_TIP_TIMEOUT
    }
}

/// The shortest time between a template build and the next build for a newly verified mempool
/// transaction.
///
/// The first transaction after a quiet time rebuilds the template straight away, so miners pick
/// up its fee without waiting for the periodic refresh.
pub(crate) const MEMPOOL_REBUILD_PAUSE: Duration = Duration::from_secs(1);

/// How long [`validate_templates()`] waits for the validation of one block template, including
/// the wait for the block the template is on to become the chain tip.
///
/// A validation normally takes milliseconds. But the block verifier waits for a transparent input
/// that isn't in the chain yet, for much longer than a template is useful, and no other template
/// is validated in the meantime. A template whose validation takes longer than this has been
/// replaced many times over, so the validation is dropped and the latest template gets its turn.
pub(crate) const TEMPLATE_VALIDATION_TIMEOUT: Duration = Duration::from_secs(30);

/// How long [`run()`] waits before retrying, when Zebra isn't synced to the chain tip, or the state
/// and the mempool disagree about the tip.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// The task that builds the coinbase transaction [`run()`] precomputes, and its result.
type CoinbaseBuild = JoinHandle<RpcResult<TransactionTemplate<NegativeOrZero>>>;

/// A block template for the block after the current chain tip, shared between [`run()`] and the
/// `getblocktemplate` RPC.
#[derive(Clone)]
pub(crate) struct TemplateCache(Arc<watch::Sender<Option<Arc<BlockTemplateResponse>>>>);

impl Default for TemplateCache {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(None)))
    }
}

/// A subscription to the templates [`run()`] publishes.
pub(crate) struct TemplateChanges(watch::Receiver<Option<Arc<BlockTemplateResponse>>>);

impl TemplateChanges {
    /// Waits for a template published since this subscription was created, or since the last wait
    /// returned.
    ///
    /// Returns immediately if one was published in the meantime, so a caller that reads the cache
    /// and then waits cannot miss the publish in between.
    pub(crate) async fn changed(&mut self) {
        if self.0.changed().await.is_err() {
            // No sender, so no template will ever be published. Waiting forever lets the caller's
            // other wait conditions drive it, where returning would spin it.
            std::future::pending::<()>().await
        }
    }

    /// Waits for a published template that doesn't extend `previous_block_hash`.
    ///
    /// Doesn't mark any template as seen, so the next [`Self::changed()`] still returns for the
    /// templates published during this wait.
    async fn extends_another_block(&self, previous_block_hash: block::Hash) {
        let mut templates = self.0.clone();

        loop {
            if templates.changed().await.is_err() {
                // No sender, so no other template will ever be published.
                std::future::pending::<()>().await
            }

            let extends_another_block = templates
                .borrow_and_update()
                .as_ref()
                .is_some_and(|template| template.previous_block_hash != previous_block_hash);

            if extends_another_block {
                return;
            }
        }
    }
}

impl TemplateCache {
    /// Returns `true` if the precomputed template extends `tip_hash`.
    fn holds_tip(&self, tip_hash: block::Hash) -> bool {
        self.0
            .borrow()
            .as_ref()
            .is_some_and(|template| template.previous_block_hash == tip_hash)
    }

    /// Returns `true` if no [`run()`] task has published a template yet.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.borrow().is_none()
    }

    /// Returns `true` if the currently cached template has `long_poll_id`.
    pub(crate) fn holds_long_poll_id(&self, long_poll_id: LongPollId) -> bool {
        self.0
            .borrow()
            .as_ref()
            .is_some_and(|template| template.long_poll_id == long_poll_id)
    }

    /// Subscribes to the templates [`run()`] publishes from now on.
    ///
    /// Subscribe before reading the cache, and keep the subscription across the wait:
    /// `watch::Sender::subscribe()` marks the current template as seen and everything published
    /// after it as unseen, so a template published while the caller decides what to do with the
    /// one it just read still wakes it.
    pub(crate) fn subscribe(&self) -> TemplateChanges {
        TemplateChanges(self.0.subscribe())
    }

    /// Publishes `template` as the precomputed template.
    pub(crate) fn publish(&self, template: BlockTemplateResponse) {
        self.0.send_replace(Some(Arc::new(template)));
    }

    /// Returns a template for `tip_hash` whose timestamp range still satisfies the local-clock
    /// bound, unless Testnet's time-dependent difficulty may have become easier since it was built.
    pub(crate) fn template_for_tip(
        &self,
        tip_hash: block::Hash,
        network: &Network,
        now: DateTime32,
    ) -> Option<Arc<BlockTemplateResponse>> {
        let cached = self.0.borrow();
        let template = cached.as_ref()?;

        // Mining on a template for another tip extends a chain Zebra has already seen a block for.
        if template.previous_block_hash != tip_hash {
            return None;
        }

        // Recheck the whole advertised range: the clock can move backwards between refreshes,
        // and a failed refresh leaves the previous template cached.
        if template.max_time > now.saturating_add(Duration32::from_hours(2)) {
            return None;
        }

        // Only an abbreviated standard-difficulty Testnet time range can become unprofitable.
        // At the full 90-minute median-time cap, even a fresh build clamps to the same max_time.
        // Regtest deliberately uses historical chain time rather than the wall clock.
        if now > template.max_time
            && !network.is_regtest()
            && NetworkUpgrade::minimum_difficulty_spacing_for_height(
                network,
                Height(template.height),
            )
            .is_some()
            && template.bits != network.target_difficulty_limit().to_compact()
            && (!network.is_max_block_time_enforced(Height(template.height))
                || template
                    .max_time
                    .saturating_duration_since(template.min_time)
                    .seconds()
                    < Duration32::from_minutes(90).seconds() - 1)
        {
            return None;
        }

        Some(Arc::clone(template))
    }
}

/// Keeps `cache` filled with a block template for the current chain tip.
///
/// Publishes a coinbase-only template as soon as the chain tip changes, then replaces it with a
/// template that contains mempool transactions. Refreshes that template every
/// [`MEMPOOL_LONG_POLL_INTERVAL`] seconds, so it picks up new mempool transactions and a recent
/// `cur_time`.
///
/// While the state verifies a block with a valid proof of work on top of the chain tip, builds the
/// coinbase-only template on that block from the state's early mining work, and keeps it without
/// publishing it. Publishes it once the block is the chain tip, so the new tip's first template
/// doesn't wait for a build. Keeps one such template, and drops it when the chain tip changes to
/// another block, or the state has early work on another block.
///
/// Runs until the task is aborted.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run<Mempool, ReadStateService, Tip, SyncStatus>(
    network: Network,
    miner_params: MinerParams,
    coinbase_cache: CoinbaseCache,
    cache: TemplateCache,
    mempool: Mempool,
    mut mempool_changes: broadcast::Receiver<MempoolChange>,
    read_state: ReadStateService,
    mut latest_chain_tip: Tip,
    sync_status: SyncStatus,
) where
    Mempool: MempoolService,
    ReadStateService: ReadState,
    Tip: ChainTip + Clone + Send + Sync + 'static,
    SyncStatus: ChainSyncStatus + Clone + Send + Sync + 'static,
{
    // The coinbase transaction for a coinbase-only block at this height, built while we're idle. A
    // shielded coinbase takes seconds to prove, which is too slow to do after the tip changes.
    let mut next_coinbase: Option<(Height, CoinbaseBuild)> = None;

    // Whether the last build failed, so a failing spell is logged once rather than every second.
    let mut was_failing = false;

    // The coinbase-only template on a block that the state was still verifying, which is
    // published once that block is the chain tip.
    let mut early_template: Option<EarlyTemplate> = None;

    // The chain tip, and when its template is due for a refresh, after the state withdrew early
    // work on a block on that tip. Withdrawals of early work on more blocks don't postpone it.
    let mut withdrawn_refresh: Option<(block::Hash, Instant)> = None;

    // Subscribing tells the state to compute early mining work on blocks it is still verifying.
    // Templates are only precomputed once this succeeds, so it is retried.
    let mut is_first_attempt = true;
    let mut candidate_changes = loop {
        match read_state
            .clone()
            .oneshot(ReadRequest::MiningCandidateChanges)
            .await
        {
            Ok(ReadResponse::MiningCandidateChanges(candidate_changes)) => break candidate_changes,
            response => {
                if is_first_attempt {
                    tracing::warn!(
                        ?response,
                        "the state is unavailable, so block templates are not precomputed yet"
                    );
                    is_first_attempt = false;
                }
                sleep(RETRY_DELAY).await;
            }
        }
    };

    loop {
        // `getblocktemplate` returns an error until Zebra is synced to the tip, so there's nothing
        // to precompute before then.
        if let Err(error) =
            check_synced_to_tip(&network, latest_chain_tip.clone(), sync_status.clone())
        {
            tracing::trace!(
                ?error,
                "waiting to sync to the tip before building templates"
            );
            sleep(RETRY_DELAY).await;
            continue;
        }

        // Mark tip changes up to this point as seen, so a change while we build a template wakes up
        // the wait at the end of this iteration, rather than being missed.
        latest_chain_tip.mark_best_tip_seen();
        candidate_changes.mark_seen();

        // A template on a block that was still being verified is published as soon as this task
        // sees that block become the chain tip.
        let tip_hash = latest_chain_tip.best_tip_hash();
        publish_early_template(&mut early_template, tip_hash, &cache);

        // A block with a valid proof of work that is still being verified is the next block
        // miners are likely to build on. Build a coinbase-only template on top of it, without
        // publishing it, then wait until the block is committed, which makes it the chain tip, or
        // its work is withdrawn.
        if let Some(candidate) = mining_candidate(read_state.clone()).await {
            let is_built = early_template
                .as_ref()
                .is_some_and(|early| early.template.previous_block_hash == candidate.tip_hash);

            if !is_built {
                // The state can commit the kept template's block during the read, and then have
                // early work on a child of that block when it answers, so publish the template
                // before replacing it.
                publish_early_template(
                    &mut early_template,
                    latest_chain_tip.best_tip_hash(),
                    &cache,
                );

                // The state has early work on one block at a time, so work on another block
                // replaces the kept template.
                early_template = None;

                // The state updates the chain tip before it computes early work on a child of the
                // tip, so the chain tip is now the block's parent, or a newer block.
                let parent_hash = latest_chain_tip.best_tip_hash();

                if let Ok(height) = candidate.tip_height.next() {
                    store_precomputed_coinbase(&mut next_coinbase, height, &coinbase_cache).await;
                }

                match build(
                    &network,
                    &miner_params,
                    &coinbase_cache,
                    read_state.clone(),
                    None::<Mempool>,
                    Some(candidate),
                )
                .await
                {
                    Ok(Some(template)) => {
                        early_template = Some(EarlyTemplate {
                            parent_hash,
                            template,
                        })
                    }
                    Ok(None) => {}
                    Err(error) => {
                        tracing::debug!(?error, "failed to build a template for a mining candidate")
                    }
                }
            }

            let mut tip_change = latest_chain_tip.clone();
            tokio::select! {
                _ = candidate_changes.changed() => {}
                tip_changed = tip_change.best_tip_changed() => {
                    if tip_changed.is_err() {
                        return;
                    }
                }
            }

            // The state withdraws a candidate's work when the block is rejected, and when it
            // takes too long to verify. A block that took too long can still be committed, and
            // its template is published straight away if this task is waiting then. So if miners
            // have a template on the chain tip, it isn't refreshed until it is due: a refresh can
            // take a shielded coinbase proof. If they have none, because the state was already
            // verifying the block when this task saw the chain tip change, the tip's template is
            // built straight away. The state updates the chain tip before it withdraws the work of
            // a committed block.
            let is_withdrawn = early_template.is_some()
                && latest_chain_tip.best_tip_hash() == tip_hash
                && tip_hash.is_some_and(|tip_hash| cache.holds_tip(tip_hash))
                && mining_candidate(read_state.clone()).await.is_none();
            if is_withdrawn {
                // The refresh is due a fixed time after the first withdrawal on this chain tip, so
                // early work on more blocks that the state withdraws can't keep postponing it. A
                // later withdrawal waits for less time, or not at all.
                let refresh_due = match withdrawn_refresh {
                    Some((hash, due)) if Some(hash) == tip_hash => due,
                    _ => Instant::now() + Duration::from_secs(MEMPOOL_LONG_POLL_INTERVAL),
                };
                withdrawn_refresh = tip_hash.map(|tip_hash| (tip_hash, refresh_due));

                tokio::select! {
                    biased;
                    tip_changed = tip_change.best_tip_changed() => {
                        if tip_changed.is_err() {
                            return;
                        }
                    }
                    _ = candidate_changes.published() => {}
                    _ = sleep_until(refresh_due) => {}
                }
            }

            continue;
        }

        // If we have no template for the current tip, publish a coinbase-only one immediately, so
        // miners extend the new tip instead of wasting work on a shorter chain while we select
        // mempool transactions for it.
        if let Some((tip_height, tip_hash)) = latest_chain_tip.best_tip_height_and_hash() {
            // The state stops reporting early work on a block when it commits the block, so the
            // block of the kept template can have become the chain tip since it was checked above.
            publish_early_template(&mut early_template, Some(tip_hash), &cache);

            if !cache.holds_tip(tip_hash) {
                if let Ok(height) = tip_height.next() {
                    store_precomputed_coinbase(&mut next_coinbase, height, &coinbase_cache).await;
                }

                match build(
                    &network,
                    &miner_params,
                    &coinbase_cache,
                    read_state.clone(),
                    None::<Mempool>,
                    None,
                )
                .await
                {
                    Ok(Some(template)) => cache.publish(template),
                    // A coinbase-only template doesn't read the mempool, so it can't be out of
                    // sync with the state.
                    Ok(None) => {}
                    Err(error) => {
                        tracing::debug!(?error, "failed to build a template for the new tip")
                    }
                }
            }
        }

        // This build is the refresh that withdrawn early work waits for.
        withdrawn_refresh = None;

        // Only wait for mempool changes that this build's mempool snapshot can't include.
        mempool_changes = mempool_changes.resubscribe();
        let build_started = Instant::now();

        // Await the full build even if the tip changes: dropping it would detach its
        // `spawn_blocking` proof, letting repeated tip changes accumulate CPU-heavy work.
        let built = match build(
            &network,
            &miner_params,
            &coinbase_cache,
            read_state.clone(),
            Some(mempool.clone()),
            None,
        )
        .await
        {
            Ok(Some(template)) => match state_tip_hash(read_state.clone()).await {
                Ok(tip_hash) if tip_hash == Some(template.previous_block_hash) => {
                    Ok(Some(template))
                }
                Ok(_) => {
                    // The state advanced while the template was being built. Retry immediately
                    // rather than waiting for the chain tip notification to catch up.
                    tracing::debug!("discarding a template for a superseded chain tip");
                    continue;
                }
                Err(error) => Err(error),
            },
            result => result,
        };

        let is_built = match built {
            Ok(Some(template)) => {
                if was_failing {
                    tracing::info!("block template builds recovered");
                    was_failing = false;
                }

                cache.publish(template);
                true
            }
            // The state and the mempool disagreed about the tip, so retry with fresh data.
            Ok(None) => false,
            Err(error) => {
                // While this keeps failing the RPC serves the last template, so miners silently
                // lose the fees of everything that has arrived since. Log the start of a failing
                // spell loudly, then stay quiet: the retry delay is a second, so warning on every
                // attempt would bury the rest of the log.
                if was_failing {
                    tracing::debug!(?error, "failed to build a block template");
                } else {
                    tracing::warn!(
                        ?error,
                        "failed to build a block template, serving the last one until this \
                         recovers"
                    );
                    was_failing = true;
                }

                false
            }
        };

        if !is_built {
            // Wait before retrying the build, but not past a new chain tip, or early work on a
            // block, whose template is built straight away.
            let mut tip_change = latest_chain_tip.clone();
            tokio::select! {
                biased;
                tip_changed = tip_change.best_tip_changed() => {
                    if tip_changed.is_err() {
                        return;
                    }
                }
                _ = candidate_changes.published() => {}
                _ = sleep(RETRY_DELAY) => {}
            }

            continue;
        }

        // A steady flow of transactions rebuilds the template at most once per pause, and a
        // build that takes longer than the pause, like one that proves a shielded coinbase, is
        // followed by a pause of at least its own duration.
        let build_finished = Instant::now();
        let next_mempool_build =
            build_finished + MEMPOOL_REBUILD_PAUSE.max(build_finished - build_started);

        // Build the coinbase transaction for the block after next while we're idle, so the next tip
        // change doesn't have to wait for a shielded coinbase proof.
        if let Some(height) = latest_chain_tip
            .best_tip_height()
            .and_then(|tip_height| tip_height.next().ok())
            .and_then(|next_height| next_height.next().ok())
        {
            start_precomputing_coinbase(&mut next_coinbase, &network, &miner_params, height);
        }

        // Refresh the template when the chain tip changes, or when the mempool has had time to
        // change. Miners can keep working on an old set of transactions, so they don't need to know
        // about new mempool transactions immediately.
        //
        // The state withdraws a mining candidate just after it commits the candidate's block.
        // That block is the tip this template is for, so a withdrawal doesn't rebuild it.
        let mut tip_change = latest_chain_tip.clone();
        tokio::select! {
            biased;
            tip_changed = tip_change.best_tip_changed() => {
                if tip_changed.is_err() {
                    return;
                }
            }
            _ = candidate_changes.published() => {}
            _ = verified_transaction_added(&mut mempool_changes, next_mempool_build) => {}
            _ = sleep(Duration::from_secs(MEMPOOL_LONG_POLL_INTERVAL)) => {}
        }
    }
}

/// A coinbase-only template on a block that the state was still verifying when it was built.
struct EarlyTemplate {
    /// The chain tip after the state's early work was read, which is the parent of the template's
    /// block, unless the chain tip has already moved on.
    parent_hash: Option<block::Hash>,

    /// The template on the block.
    template: BlockTemplateResponse,
}

/// Publishes `early_template` to `cache` if its block is the chain tip `tip_hash`, unless `cache`
/// already has a template on that block. Keeps the template while `tip_hash` is still the block's
/// parent, because the block can still be committed, and drops it otherwise.
fn publish_early_template(
    early_template: &mut Option<EarlyTemplate>,
    tip_hash: Option<block::Hash>,
    cache: &TemplateCache,
) {
    let Some(early) = early_template.take() else {
        return;
    };

    if tip_hash == Some(early.template.previous_block_hash) {
        // A template built from the state's early work on a block is the coinbase-only template
        // that a build on the committed block would publish, apart from its current time.
        if !cache.holds_tip(early.template.previous_block_hash) {
            cache.publish(early.template);
        }
    } else if tip_hash == early.parent_hash {
        *early_template = Some(early);
    }
}

/// Waits until the mempool has verified a new transaction, and it is at least `not_before`.
///
/// Never returns if the mempool has shut down, so it can be used in a `select!`.
async fn verified_transaction_added(
    mempool_changes: &mut broadcast::Receiver<MempoolChange>,
    not_before: Instant,
) {
    loop {
        match mempool_changes.recv().await {
            Ok(change) if change.is_added() => break,
            // Rejected and mined transactions don't add anything to a template. Mined ones come
            // with a chain tip change, which rebuilds the template anyway.
            Ok(_) => {}
            // The missed changes could include a verified transaction.
            Err(broadcast::error::RecvError::Lagged(_)) => break,
            Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
        }
    }

    sleep_until(not_before).await;
}

/// Validates each block template that [`run()`] publishes as a block proposal, one at a time.
///
/// The block verifier keeps the result of each successful validation, and `proposal_transactions`
/// keeps the validated transactions. So when a miner submits a solved template, Zebra only checks
/// its proof of work before committing it, without decoding its transactions. A template that is
/// published during a validation waits for it, and then only the latest template is validated.
///
/// The state only accepts a proposal on its chain tip, and it commits a block before it updates
/// `latest_chain_tip`. So a template is validated once `latest_chain_tip` reports the block the
/// template is on, which it normally does by the time [`run()`] publishes the template.
///
/// A validation, and its wait for the chain tip, is dropped when a template is published on
/// another block, because miners no longer work on the template it validates, and after
/// [`TEMPLATE_VALIDATION_TIMEOUT`]. Dropping it also drops the block verifier's request, so the
/// verifier stops waiting for it. A template that isn't validated is verified like any other block
/// when a miner submits it.
///
/// Runs until the task is aborted.
pub(crate) async fn validate_templates<BlockVerifierRouter, Tip>(
    mut templates: TemplateChanges,
    network: Network,
    block_verifier_router: BlockVerifierRouter,
    proposal_transactions: ProposalTransactions,
    mut latest_chain_tip: Tip,
) where
    BlockVerifierRouter: BlockVerifierService,
    Tip: ChainTip + Clone + Send + Sync + 'static,
{
    loop {
        templates.changed().await;

        let Some(template) = templates.0.borrow_and_update().clone() else {
            continue;
        };
        let previous_block_hash = template.previous_block_hash;

        let validation = tokio::time::timeout(TEMPLATE_VALIDATION_TIMEOUT, async {
            // The state rejects a proposal that isn't on its tip, and it commits a block before
            // it updates the chain tip.
            while latest_chain_tip.best_tip_hash() != Some(previous_block_hash) {
                latest_chain_tip.best_tip_changed().await?;
            }

            validate_template(
                template,
                &network,
                block_verifier_router.clone(),
                &proposal_transactions,
            )
            .await
        });

        let result = tokio::select! {
            biased;

            () = templates.extends_another_block(previous_block_hash) => {
                Err("a template was published on another block".into())
            }
            result = validation => match result {
                Ok(result) => result,
                Err(elapsed) => Err(elapsed.into()),
            },
        };

        // This is expected when the chain tip changes during the validation.
        if let Err(error) = result {
            tracing::debug!(
                ?error,
                "could not validate a block template as a block proposal"
            );
        }
    }
}

/// Validates `template` as a block proposal, and keeps its transactions in
/// `proposal_transactions` if it is valid.
async fn validate_template<BlockVerifierRouter>(
    template: Arc<BlockTemplateResponse>,
    network: &Network,
    block_verifier_router: BlockVerifierRouter,
    proposal_transactions: &ProposalTransactions,
) -> Result<(), zebra_consensus::BoxError>
where
    BlockVerifierRouter: BlockVerifierService,
{
    // Miners that don't change a template submit it with its current time, so that is the
    // block to validate. Building it re-serializes the template, so it runs off the executor.
    // A miner's block has the same transaction bytes as this block, so serialize them here,
    // rather than when the solved block is submitted.
    let (proposal, proposal_bytes) = {
        let network = network.clone();
        let proposal_transactions = proposal_transactions.clone();
        tokio::task::spawn_blocking(move || {
            let proposal = proposal_block_from_template(
                &template,
                BlockTemplateTimeSource::CurTime,
                &network,
            )?;
            let proposal_bytes = proposal.zcash_serialize_to_vec()?;

            // A refreshed template often only has a new time. Its proposal takes the
            // transactions of the validated proposal with the same transaction bytes, so a
            // block that solves either proposal has the transaction objects of both.
            let proposal = proposal_transactions
                .block_with_validated_transactions(&proposal_bytes)
                .unwrap_or(proposal);

            Ok::<_, zebra_chain::serialization::SerializationError>((
                Arc::new(proposal),
                proposal_bytes,
            ))
        })
        .await??
    };

    block_verifier_router
        .oneshot(zebra_consensus::Request::CheckProposal(proposal.clone()))
        .await?;
    proposal_transactions.insert(proposal, &proposal_bytes);

    Ok(())
}

/// Returns the state information for mining on top of a block with a valid proof of work that
/// is still being verified, if there is one.
async fn mining_candidate<ReadStateService>(
    read_state: ReadStateService,
) -> Option<GetBlockTemplateChainInfo>
where
    ReadStateService: ReadState,
{
    match read_state.oneshot(ReadRequest::MiningCandidate).await {
        Ok(ReadResponse::MiningCandidate(candidate)) => candidate,
        _ => None,
    }
}

/// Returns the hash of the chain tip the state has committed, if any.
async fn state_tip_hash<ReadStateService>(
    read_state: ReadStateService,
) -> RpcResult<Option<block::Hash>>
where
    ReadStateService: ReadState,
{
    let ReadResponse::Tip(tip) = read_state
        .oneshot(ReadRequest::Tip)
        .await
        .map_misc_error()?
    else {
        unreachable!("state service returned the wrong response to a Tip request");
    };

    Ok(tip.map(|(_, tip_hash)| tip_hash))
}

/// Builds a block template for the block after the current chain tip, or after the block that
/// `candidate` is the state information for.
///
/// Selects mempool transactions if `mempool` is `Some`, and builds a coinbase-only template
/// otherwise. Returns `None` if the state and the mempool disagree about the chain tip.
async fn build<Mempool, ReadStateService>(
    network: &Network,
    miner_params: &MinerParams,
    coinbase_cache: &CoinbaseCache,
    read_state: ReadStateService,
    mempool: Option<Mempool>,
    candidate: Option<GetBlockTemplateChainInfo>,
) -> RpcResult<Option<BlockTemplateResponse>>
where
    Mempool: MempoolService,
    ReadStateService: ReadState,
{
    let chain_info = match candidate {
        Some(candidate) => candidate,
        None => fetch_chain_info(read_state).await?,
    };
    let height = chain_info.tip_height.next().map_misc_error()?;

    let (mempool_txs, mempool_tx_deps) = match mempool {
        Some(mempool) => {
            match fetch_mempool_transactions(mempool, chain_info.tip_hash).await? {
                Some(mempool_data) => mempool_data,
                // The state and the mempool were out of sync, so a template built from this data
                // could contain transactions that are already mined.
                None => return Ok(None),
            }
        }
        None => Default::default(),
    };

    let long_poll_id = LongPollInput::new(
        chain_info.tip_height,
        chain_info.tip_hash,
        chain_info.max_time,
        mempool_txs.iter().map(|tx| tx.transaction.id),
    )
    .generate_id();

    let network = network.clone();
    let miner_params = miner_params.clone();
    let coinbase_cache = coinbase_cache.clone();
    let parent_nsm_value_balance = nsm_value_balance_for_next_block(&network, &chain_info);

    // Transaction selection, the coinbase transaction, and the block roots are all CPU-bound, and
    // a shielded coinbase takes seconds to prove, so keep them off the async executor.
    tokio::task::spawn_blocking(move || {
        let started = std::time::Instant::now();
        let mempool_txs = select_mempool_transactions(
            &network,
            height,
            &miner_params,
            mempool_txs,
            mempool_tx_deps,
            Some(&coinbase_cache),
            parent_nsm_value_balance,
        )
        .map_misc_error()?;

        // `submit_old` depends on the long poll ID the client sent, so the RPC sets it.
        let template = BlockTemplateResponse::new_internal(
            &network,
            &coinbase_cache,
            &miner_params,
            &chain_info,
            long_poll_id,
            mempool_txs,
            None,
        )?;
        metrics::histogram!("rpc.getblocktemplate.build.duration_seconds")
            .record(started.elapsed().as_secs_f64());
        RpcResult::Ok(Some(template))
    })
    .await
    .map_misc_error()?
}

/// Starts building the coinbase transaction for a coinbase-only block at `height`, unless it is
/// already built or another coinbase is still being built.
fn start_precomputing_coinbase(
    next_coinbase: &mut Option<(Height, CoinbaseBuild)>,
    network: &Network,
    miner_params: &MinerParams,
    height: Height,
) {
    // The future parent does not exist yet, so its NSM balance is unknown.
    if zebra_chain::parameters::subsidy::nsm_reissuance_is_active(height, network) {
        return;
    }
    if next_coinbase
        .as_ref()
        .is_some_and(|(precomputed_height, task)| {
            *precomputed_height == height || !task.is_finished()
        })
    {
        return;
    }

    let (network, miner_params) = (network.clone(), miner_params.clone());

    *next_coinbase = Some((
        height,
        tokio::task::spawn_blocking(move || {
            TransactionTemplate::new_coinbase(&network, height, &miner_params, Amount::zero())
                .map_misc_error()
        }),
    ));
}

/// Moves the precomputed coinbase transaction into `coinbase_cache`, if it was built for `height`.
///
/// A coinbase built for another height has the wrong BIP-34 height and subsidy. Keep tracking it
/// until it finishes, so a later precomputation cannot detach an unfinished proof.
async fn store_precomputed_coinbase(
    next_coinbase: &mut Option<(Height, CoinbaseBuild)>,
    height: Height,
    coinbase_cache: &CoinbaseCache,
) {
    if next_coinbase
        .as_ref()
        .is_none_or(|(precomputed_height, _)| *precomputed_height != height)
    {
        return;
    }

    let (_, coinbase) = next_coinbase
        .take()
        .expect("the precomputed height was checked above");
    coinbase_cache.select(height, None);

    match coinbase.await {
        // A coinbase-only block pays no fees, so this also caches the zero-fee coinbase that
        // ZIP-317 transaction selection needs for its size and sigop limits.
        Ok(Ok(coinbase)) => coinbase_cache.store(height, Amount::zero(), None, coinbase),
        Ok(Err(error)) => tracing::debug!(?error, "failed to precompute a coinbase transaction"),
        Err(error) => tracing::warn!(?error, "precomputed coinbase transaction task failed"),
    }
}
