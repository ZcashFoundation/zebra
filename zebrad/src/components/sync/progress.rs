//! Progress tracking for blockchain syncing.

use std::{
    cmp::min,
    ops::Add,
    time::{Duration, Instant},
};

use chrono::{DateTime, TimeDelta, Utc};
use metrics::Label;

use tokio::sync::watch;
use zebra_chain::{
    block::{self, Height, HeightDiff},
    chain_sync_status::ChainSyncStatus,
    chain_tip::NetworkChainTipHeightEstimator,
    fmt::humantime_seconds,
    parameters::{Network, NetworkUpgrade},
};
use zebra_state::{
    ChainTipBlock, ChainTipChange, LatestChainTip, TipAction, MAX_BLOCK_REORG_HEIGHT,
};

use crate::components::{
    health::ChainTipMetrics,
    metrics::node_context,
    sync::{RestartReason, SyncStatus},
};

/// The tracing target of the sync progress logs.
#[cfg_attr(not(feature = "sentry"), allow(dead_code))]
pub(crate) const LOG_TARGET: &str = module_path!();

/// The amount of time between progress logs.
const LOG_INTERVAL: Duration = Duration::from_secs(60);

/// The amount of time between progress bar updates.
const PROGRESS_BAR_INTERVAL: Duration = Duration::from_secs(5);

/// The number of blocks we consider to be close to the tip.
///
/// Most chain forks are 1-7 blocks long.
const MAX_CLOSE_TO_TIP_BLOCKS: HeightDiff = 1;

/// Skip slow sync warnings when we are this close to the tip.
///
/// In testing, we've seen warnings around 30 blocks.
///
/// TODO: replace with `MAX_CLOSE_TO_TIP_BLOCKS` after fixing slow syncing near tip (#3375)
const MIN_SYNC_WARNING_BLOCKS: HeightDiff = 60;

/// The number of fractional digits in sync percentages.
const SYNC_PERCENT_FRAC_DIGITS: usize = 3;

/// The minimum number of extra blocks mined between updating a checkpoint list,
/// and running an automated test that depends on that list.
///
/// Makes sure that the block finalization code always runs in sync tests,
/// even if the miner or test node clock is wrong by a few minutes.
///
/// This is an estimate based on the time it takes to:
/// - get the tip height from `zcashd`,
/// - run `zebra-checkpoints` to update the checkpoint list,
/// - submit a pull request, and
/// - run a CI test that logs progress based on the new checkpoint height.
///
/// We might add tests that sync from a cached tip state,
/// so we only allow a few extra blocks here.
//
// TODO: change to HeightDiff?
const MIN_BLOCKS_MINED_AFTER_CHECKPOINT_UPDATE: u32 = 10;

/// How long before its parent became this node's tip a block can have been mined, and still have
/// its tip delay recorded.
///
/// A block often arrives while its parent is still being verified, and a slower node sees that
/// more often, so requiring the parent first would drop a slower node's largest delays. This is
/// longer than a healthy node's block delay, and most of a restart's or a stall's backlog is older.
const TIP_BLOCK_DELAY_BACKLOG_MARGIN: TimeDelta = TimeDelta::minutes(2);

/// Logs Zebra's estimated progress towards the chain tip every minute or so, and
/// updates a terminal progress bar every few seconds.
///
/// TODO:
/// - log progress towards, remaining blocks before, and remaining time to next network upgrade
/// - add some progress info to the metrics
pub async fn show_block_chain_progress(
    network: Network,
    latest_chain_tip: LatestChainTip,
    sync_status: SyncStatus,
    chain_tip_metrics_sender: watch::Sender<ChainTipMetrics>,
    ready_max_tip_age: Duration,
) -> ! {
    // The minimum number of extra blocks after the highest checkpoint, based on:
    // - the non-finalized state limit, and
    // - the minimum number of extra blocks mined between a checkpoint update,
    //   and the automated tests for that update.
    let min_after_checkpoint_blocks =
        MAX_BLOCK_REORG_HEIGHT + MIN_BLOCKS_MINED_AFTER_CHECKPOINT_UPDATE;
    let min_after_checkpoint_blocks: HeightDiff = min_after_checkpoint_blocks.into();

    // The minimum height of the valid best chain, based on:
    // - the hard-coded checkpoint height,
    // - the minimum number of blocks after the highest checkpoint.
    let after_checkpoint_height = network
        .checkpoint_list()
        .max_height()
        .add(min_after_checkpoint_blocks)
        .expect("hard-coded checkpoint height is far below Height::MAX");

    // The blocks after a checkpoint update are mined just above the highest checkpoint.
    let target_spacing_seconds = u64::try_from(
        NetworkUpgrade::target_spacing_for_height(&network, network.checkpoint_list().max_height())
            .num_seconds(),
    )
    .expect("target spacings are positive");
    let min_minutes_after_checkpoint_update =
        (u64::from(MIN_BLOCKS_MINED_AFTER_CHECKPOINT_UPDATE) * target_spacing_seconds).div_ceil(60);

    let mut tip_growth = TipGrowth::new(Utc::now(), Instant::now(), ready_max_tip_age);

    // The last time we logged an update.
    let mut last_log_time = Instant::now();

    let mut last_network_upgrade = None;

    // Logs while waiting for the genesis block start immediately, then follow `LOG_INTERVAL`.
    let mut last_genesis_wait_log: Option<Instant> = None;

    #[cfg(feature = "progress-bar")]
    let block_bar = howudoin::new().label("Blocks");
    let mut is_chain_metrics_chan_closed = false;

    loop {
        let now = Utc::now();
        let instant_now = Instant::now();

        let is_syncer_stopped = sync_status.is_close_to_tip();

        // Measured before the tip is known too, so a stalled genesis block download shows up, and
        // measured here, so the age keeps growing while the syncer waits on that block.
        let diagnostics = sync_status.diagnostics();
        let oldest_in_flight_age = diagnostics.oldest_in_flight_age(instant_now);
        metrics::gauge!("sync.downloads.oldest_age_seconds")
            .set(oldest_in_flight_age.unwrap_or_default().as_secs_f64());

        if let Some(tip) = latest_chain_tip.best_tip_block() {
            let current_height = tip.height;
            let estimated_height =
                NetworkChainTipHeightEstimator::new(tip.time, current_height, &network)
                    .estimate_height_at(now);
            let network_upgrade = NetworkUpgrade::current(&network, current_height);

            node_context::record(&network, current_height, is_syncer_stopped);

            if let Some(previous_network_upgrade) = last_network_upgrade
                .replace(network_upgrade)
                .filter(|previous| *previous != network_upgrade)
            {
                info!(
                    ?current_height,
                    ?network_upgrade,
                    ?previous_network_upgrade,
                    activation_height = network_upgrade
                        .activation_height(&network)
                        .map(|height| height.0),
                    "best chain tip changed network upgrade",
                );
            }

            // Send progress reports for block height
            //
            // TODO: split the progress bar height update into its own function.
            #[cfg(feature = "progress-bar")]
            if matches!(howudoin::cancelled(), Some(true)) {
                block_bar.close();
            } else {
                block_bar
                    .set_pos(current_height.0)
                    .set_len(u64::from(estimated_height.0));
            }

            let mut remaining_sync_blocks = estimated_height - current_height;

            if remaining_sync_blocks < 0 {
                remaining_sync_blocks = 0;
            }

            // Export sync distance metrics for observability
            metrics::gauge!("sync.estimated_network_tip_height").set(estimated_height.0 as f64);
            metrics::gauge!("sync.estimated_distance_to_tip").set(remaining_sync_blocks as f64);

            let chain_tip_metrics = tip_growth.observe(&network, &tip, now, instant_now);
            let last_state_change_time = tip_growth.time;

            if !is_chain_metrics_chan_closed {
                if let Err(err) = chain_tip_metrics_sender.send(chain_tip_metrics) {
                    tracing::warn!(?err, "chain tip metrics channel closed");
                    is_chain_metrics_chan_closed = true
                };
            }

            // Skip logging and status updates if it isn't time for them yet.
            let elapsed_since_log = instant_now.saturating_duration_since(last_log_time);
            if elapsed_since_log < LOG_INTERVAL {
                tokio::time::sleep(PROGRESS_BAR_INTERVAL).await;
                continue;
            } else {
                last_log_time = instant_now;
            }

            // Use the spacing at the estimated network tip, which changes at NU7 (ZIP 218).
            let target_block_spacing =
                NetworkUpgrade::target_spacing_for_height(&network, estimated_height);
            let max_block_spacing =
                NetworkUpgrade::minimum_difficulty_spacing_for_height(&network, estimated_height);

            // We expect the state height to increase at least once in this interval.
            //
            // Most chain forks are 1-7 blocks long.
            //
            // TODO: remove the target_block_spacing multiplier,
            //       after fixing slow syncing near tip (#3375)
            let min_state_block_interval =
                max_block_spacing.unwrap_or(target_block_spacing * 4) * 2;

            // Formatted strings for logging.
            let target_block_spacing = humantime_seconds(
                target_block_spacing
                    .to_std()
                    .expect("constant fits in std::Duration"),
            );
            let max_block_spacing = max_block_spacing
                .map(|duration| {
                    humantime_seconds(duration.to_std().expect("constant fits in std::Duration"))
                })
                .unwrap_or_else(|| "None".to_string());

            // TODO: split logging / status updates into their own function.

            // Work out the sync progress towards the estimated tip.
            let sync_progress = f64::from(current_height.0) / f64::from(estimated_height.0);
            let sync_percent = format!(
                "{:.frac$}%",
                sync_progress * 100.0,
                frac = SYNC_PERCENT_FRAC_DIGITS,
            );

            let time_since_last_state_block_chrono =
                now.signed_duration_since(last_state_change_time);
            let time_since_last_state_block = humantime_seconds(
                time_since_last_state_block_chrono
                    .to_std()
                    .unwrap_or_default(),
            );

            if time_since_last_state_block_chrono > min_state_block_interval {
                // The state tip height hasn't increased for a long time.
                //
                // Block verification can fail if the local node's clock is wrong.
                warn!(
                    %sync_percent,
                    ?current_height,
                    ?network_upgrade,
                    %time_since_last_state_block,
                    %target_block_spacing,
                    %max_block_spacing,
                    ?is_syncer_stopped,
                    last_restart = diagnostics.last_restart.map(RestartReason::as_str),
                    restarts_without_progress = diagnostics.restarts_without_progress,
                    in_flight = diagnostics.in_flight,
                    oldest_in_flight_secs = oldest_in_flight_age.map(|age| age.as_secs()),
                    "chain updates have stalled, \
                     state height has not increased for {} minutes. \
                     Hint: check your network connection, \
                     and your computer clock and time zone",
                    time_since_last_state_block_chrono.num_minutes(),
                );

                // TODO: use add_warn(), but only add each warning once
                #[cfg(feature = "progress-bar")]
                block_bar.desc(format!("{network_upgrade}: sync has stalled"));
            } else if is_syncer_stopped && remaining_sync_blocks > MIN_SYNC_WARNING_BLOCKS {
                // We've stopped syncing blocks, but we estimate we're a long way from the tip.
                //
                // TODO: warn after fixing slow syncing near tip (#3375)
                info!(
                    %sync_percent,
                    ?current_height,
                    ?network_upgrade,
                    ?remaining_sync_blocks,
                    ?after_checkpoint_height,
                    %time_since_last_state_block,
                    "initial sync is very slow, or estimated tip is wrong. \
                     Hint: check your network connection, \
                     and your computer clock and time zone",
                );

                #[cfg(feature = "progress-bar")]
                block_bar.desc(format!(
                    "{network_upgrade}: sync is very slow, or estimated tip is wrong"
                ));
            } else if is_syncer_stopped && current_height <= after_checkpoint_height {
                // We've stopped syncing blocks,
                // but we're below the minimum height estimated from our checkpoints.
                warn!(
                    %sync_percent,
                    ?current_height,
                    ?network_upgrade,
                    ?remaining_sync_blocks,
                    ?after_checkpoint_height,
                    %time_since_last_state_block,
                    "initial sync is very slow, and state is below the highest checkpoint. \
                     Hint: check your network connection, \
                     and your computer clock and time zone. \
                     Dev Hint: were the checkpoints updated in the last {} minutes?",
                    min_minutes_after_checkpoint_update,
                );

                #[cfg(feature = "progress-bar")]
                block_bar.desc(format!("{network_upgrade}: sync is very slow"));
            } else if is_syncer_stopped {
                // We've stayed near the tip for a while, and we've stopped syncing lots of blocks.
                // So we're mostly using gossiped blocks now.
                info!(
                    %sync_percent,
                    ?current_height,
                    ?network_upgrade,
                    ?remaining_sync_blocks,
                    %time_since_last_state_block,
                    "finished initial sync to chain tip, using gossiped blocks",
                );

                #[cfg(feature = "progress-bar")]
                block_bar.desc(format!("{network_upgrade}: waiting for next block"));
            } else if remaining_sync_blocks <= MAX_CLOSE_TO_TIP_BLOCKS {
                // We estimate we're near the tip, but we have been syncing lots of blocks recently.
                // We might also be using some gossiped blocks.
                info!(
                    %sync_percent,
                    ?current_height,
                    ?network_upgrade,
                    ?remaining_sync_blocks,
                    %time_since_last_state_block,
                    "close to finishing initial sync, \
                     confirming using syncer and gossiped blocks",
                );

                #[cfg(feature = "progress-bar")]
                block_bar.desc(format!("{network_upgrade}: finishing initial sync"));
            } else {
                // We estimate we're far from the tip, and we've been syncing lots of blocks.
                info!(
                    %sync_percent,
                    ?current_height,
                    ?network_upgrade,
                    ?remaining_sync_blocks,
                    %time_since_last_state_block,
                    "estimated progress to chain tip",
                );

                #[cfg(feature = "progress-bar")]
                block_bar.desc(format!("{network_upgrade}: syncing blocks"));
            }
        } else {
            let sync_percent = format!("{:.SYNC_PERCENT_FRAC_DIGITS$} %", 0.0f64,);
            #[cfg(feature = "progress-bar")]
            let network_upgrade = NetworkUpgrade::Genesis;

            let should_log = last_genesis_wait_log.is_none_or(|last_log| {
                instant_now.saturating_duration_since(last_log) >= LOG_INTERVAL
            });
            if should_log {
                last_genesis_wait_log = Some(instant_now);
            }

            if is_syncer_stopped && should_log {
                // We've stopped syncing blocks,
                // but we haven't downloaded and verified the genesis block.
                warn!(
                    %sync_percent,
                    current_height = %"None",
                    "initial sync can't download and verify the genesis block. \
                     Hint: check your network connection, \
                     and your computer clock and time zone",
                );
            } else if should_log {
                // We're waiting for the genesis block to be committed to the state,
                // before we can estimate the best chain tip.
                info!(
                    %sync_percent,
                    current_height = %"None",
                    "initial sync is waiting to download the genesis block",
                );
            }

            #[cfg(feature = "progress-bar")]
            if is_syncer_stopped {
                block_bar.desc(format!("{network_upgrade}: can't download genesis block"));
            } else {
                block_bar.desc(format!(
                    "{network_upgrade}: waiting to download genesis block"
                ));
            }
        }

        tokio::time::sleep(min(LOG_INTERVAL, PROGRESS_BAR_INTERVAL)).await;
    }
}

/// Records how long after its header time each new best chain tip block was committed, with the
/// block's network upgrade once the network this node runs on is known, and sends each value to
/// Sentry with the block's height.
///
/// A block is only recorded if it was mined at most [`TIP_BLOCK_DELAY_BACKLOG_MARGIN`] before its
/// parent became this node's tip, so a node catching up after a restart or a stall doesn't record
/// most of its backlog. The block before a network upgrade activation isn't recorded either,
/// because [`ChainTipChange`] reports it as a reset so that the mempool is cleared, and a reset
/// doesn't include the block's time.
pub async fn record_tip_block_delay(mut chain_tip_change: ChainTipChange) {
    let mut tip_block_delay = TipBlockDelay::new(Utc::now());

    while let Ok(tip_action) = chain_tip_change.wait_for_tip_change().await {
        if let Some((height, delay)) = tip_block_delay.observe(&tip_action, Utc::now()) {
            // The network upgrade comes from the block's own height, because the tip height that
            // the node context reports lags behind a new tip.
            let labels: Vec<Label> = node_context::network()
                .map(|network| {
                    Label::new(
                        "chain.network_upgrade",
                        NetworkUpgrade::current(network, height).to_string(),
                    )
                })
                .into_iter()
                .collect();
            metrics::histogram!("zcash.chain.tip.block_delay_seconds", labels).record(delay);

            #[cfg(feature = "sentry")]
            crate::sentry::send_tip_block_delay(height, delay);
        }
    }
}

/// Measures tip block delays from the tip changes this node observes.
struct TipBlockDelay {
    /// When this node's current tip became its tip.
    tip_since: DateTime<Utc>,
}

impl TipBlockDelay {
    /// Starts measuring from the tip this node has at `now`.
    fn new(now: DateTime<Utc>) -> Self {
        Self { tip_since: now }
    }

    /// Returns the height of the block that `tip_action` added and the seconds from its header
    /// time to `now`, if it grew the tip by a block mined at most
    /// [`TIP_BLOCK_DELAY_BACKLOG_MARGIN`] before its parent became this node's tip.
    ///
    /// The delay is negative when the block's miner set its clock ahead of this node's.
    fn observe(&mut self, tip_action: &TipAction, now: DateTime<Utc>) -> Option<(Height, f64)> {
        let delay = match tip_action {
            TipAction::Grow { block }
                if block.time >= self.tip_since - TIP_BLOCK_DELAY_BACKLOG_MARGIN =>
            {
                Some((block.height, (now - block.time).as_seconds_f64()))
            }
            _ => None,
        };
        self.tip_since = now;

        delay
    }
}

/// Tracks when the best chain tip height last increased, and the block lag measured when the tip
/// last changed.
pub(crate) struct TipGrowth {
    /// Starts at genesis, so any later tip is an increase.
    height: Height,
    time: DateTime<Utc>,
    instant: Instant,
    /// The last observed tip's hash, and when it was first observed.
    tip: Option<(block::Hash, DateTime<Utc>)>,
    blocks_behind: Option<HeightDiff>,
    max_wait: TimeDelta,
}

impl TipGrowth {
    pub(crate) fn new(now: DateTime<Utc>, instant_now: Instant, max_wait: Duration) -> Self {
        Self {
            height: Height(0),
            time: now,
            instant: instant_now,
            tip: None,
            blocks_behind: None,
            max_wait: TimeDelta::from_std(max_wait).unwrap_or(TimeDelta::MAX),
        }
    }

    /// Records the current tip and returns the metrics that `/ready` checks.
    ///
    /// When the tip changes to a child of the last observed tip, the lag is measured when the node
    /// got that parent, but no earlier than `max_wait` before `now`. Blocks mined at the network
    /// tip have later header times, so waiting for a slow block doesn't add lag. Fork switches,
    /// skipped blocks, and the first tip are measured at `now`.
    pub(crate) fn observe(
        &mut self,
        network: &Network,
        tip: &ChainTipBlock,
        now: DateTime<Utc>,
        instant_now: Instant,
    ) -> ChainTipMetrics {
        if self.tip.map(|(hash, _)| hash) != Some(tip.hash) {
            let parent_time = match self.tip {
                Some((hash, since)) if hash == tip.previous_block_hash => since,
                _ => now,
            };
            let wait_start = now
                .checked_sub_signed(self.max_wait)
                .map_or(parent_time, |earliest| parent_time.max(earliest));

            let estimated_height =
                NetworkChainTipHeightEstimator::new(tip.time, tip.height, network)
                    .estimate_height_at(wait_start);

            // A tip mined after the wait started has a negative estimate.
            self.blocks_behind = Some((estimated_height - tip.height).max(0));
            self.tip = Some((tip.hash, now));
        }

        // Non-finalized forks can decrease the height, the tip age only counts increases.
        if tip.height > self.height {
            self.height = tip.height;
            self.time = now;
            self.instant = instant_now;
        }

        ChainTipMetrics::new(self.instant, self.blocks_behind)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use zebra_chain::{block, parameters::Network};
    use zebra_state::{ChainTipBlock, ChainTipSender};

    use super::*;

    /// A Mainnet height after NU7, where the target spacing is 25 seconds.
    const MAINNET_AFTER_NU7: u32 = 3_600_000;

    /// The default `ready_max_tip_age`.
    const MAX_WAIT: Duration = Duration::from_secs(5 * 60);

    /// Each step sets the tip to (blocks above [`MAINNET_AFTER_NU7`], fork, mined), then checks
    /// (seen, expected lag, expected growth time), with times in seconds after the start.
    fn check_tip_lag(steps: &[(u32, u8, i64, u32, HeightDiff, u32)]) {
        check_tip_lag_above(block::Height(MAINNET_AFTER_NU7), steps);
    }

    /// Like [`check_tip_lag`], with blocks above `base`.
    fn check_tip_lag_above(base: block::Height, steps: &[(u32, u8, i64, u32, HeightDiff, u32)]) {
        let start = Utc::now();
        let start_instant = Instant::now();
        let mut tip_growth = TipGrowth::new(start, start_instant, MAX_WAIT);

        for &(blocks, fork, mined, seen, lag, grew) in steps {
            let height = block::Height(base.0 + blocks);
            let mined_time = start + TimeDelta::seconds(mined);

            let metrics = tip_growth.observe(
                &Network::Mainnet,
                &fork_block(height, fork, mined_time),
                start + TimeDelta::seconds(seen.into()),
                start_instant + Duration::from_secs(seen.into()),
            );

            assert_eq!(
                metrics,
                ChainTipMetrics::new(start_instant + Duration::from_secs(grew.into()), Some(lag)),
                "tip {blocks} on fork {fork} mined at {mined}s and seen at {seen}s",
            );
        }
    }

    #[test]
    fn tip_lag_ignores_slow_blocks_at_the_network_tip() {
        check_tip_lag(&[
            (0, 0, -1, 0, 0, 0),
            // A slow block doesn't add lag.
            (0, 0, -1, 280, 0, 0),
            (1, 0, 283, 285, 0, 285),
            // A block that arrives 4 minutes after its header time.
            (2, 0, 287, 527, 0, 527),
            // A header time before the node got its parent counts.
            (3, 0, 467, 534, 2, 534),
            // Two blocks between observations.
            (5, 0, 554, 555, 0, 555),
        ]);
    }

    #[test]
    fn tip_lag_ignores_late_blocks_before_an_activation() {
        let nu7 = NetworkUpgrade::Nu7
            .activation_height(&Network::Mainnet)
            .expect("NU7 has a Mainnet activation height");
        let orchard_soft_fork = Network::Mainnet
            .temporary_orchard_disabling_soft_fork_height()
            .expect("the soft fork has a Mainnet activation height");

        for activation in [nu7, orchard_soft_fork] {
            check_tip_lag_above(
                block::Height(activation.0 - 2),
                &[
                    (0, 0, -1, 0, 0, 0),
                    // The tip's child arrives 4 minutes after its header time, just before the
                    // activation, where `ChainTipChange` reports it as a reset.
                    (1, 0, 70, 310, 0, 310),
                ],
            );
        }
    }

    #[test]
    fn tip_lag_counts_blocks_behind_while_catching_up() {
        check_tip_lag(&[
            // After a restart with a tip mined an hour before.
            (0, 0, -3600, 0, 144, 0),
            (0, 0, -3600, 5, 144, 0),
            (100, 0, -1100, 10, 44, 10),
            (101, 0, -1075, 15, 43, 15),
            (144, 0, 0, 20, 0, 20),
        ]);
    }

    #[test]
    fn tip_lag_counts_blocks_missed_while_stalled() {
        check_tip_lag(&[
            (0, 0, -1, 0, 0, 0),
            // No blocks for 8 minutes: the tip age fails `/ready`, not the lag.
            (0, 0, -1, 480, 0, 0),
            (5, 0, 124, 485, 14, 485),
            (19, 0, 474, 490, 0, 490),
        ]);

        check_tip_lag(&[
            (0, 0, -1, 0, 0, 0),
            // After 30 minutes, only the last `MAX_WAIT` of the wait is left out of the lag.
            (1, 0, 24, 1800, 59, 1800),
        ]);

        check_tip_lag(&[
            (0, 0, -1, 0, 0, 0),
            // One block just before `MAX_WAIT` hides the stall until the next block.
            (1, 0, 24, 290, 0, 290),
            (2, 0, 49, 295, 9, 295),
        ]);
    }

    #[test]
    fn tip_lag_is_measured_again_after_a_fork_switch() {
        check_tip_lag(&[
            (1, 0, -100, 0, 4, 0),
            // A tip at the same height, mined just before the switch.
            (1, 1, 9, 10, 0, 0),
            // A lower tip with more work, mined long before the switch.
            (0, 2, -140, 20, 6, 0),
            // Its child is measured from the switch.
            (1, 2, 100, 200, 0, 0),
        ]);

        check_tip_lag(&[
            (0, 0, -1, 0, 0, 0),
            // A tip one block higher that isn't the last tip's child.
            (1, 1, 100, 290, 7, 290),
        ]);
    }

    #[test]
    fn tip_lag_is_measured_for_the_genesis_tip() {
        let start = Utc::now();
        let start_instant = Instant::now();
        let mut tip_growth = TipGrowth::new(start, start_instant, MAX_WAIT);

        let metrics = tip_growth.observe(
            &Network::Mainnet,
            &fork_block(block::Height(0), 0, start),
            start + TimeDelta::seconds(5),
            start_instant + Duration::from_secs(5),
        );

        assert_eq!(metrics, ChainTipMetrics::new(start_instant, Some(0)));
    }

    /// Returns a block at `height` on `fork`, whose parent is one block lower on the same fork.
    pub(crate) fn fork_block(
        height: block::Height,
        fork: u8,
        time: DateTime<Utc>,
    ) -> ChainTipBlock {
        let hash = |height: u32| {
            let mut hash = [fork; 32];
            hash[..4].copy_from_slice(&height.to_le_bytes());
            block::Hash(hash)
        };

        ChainTipBlock {
            hash: hash(height.0),
            height,
            time,
            transactions: Vec::new(),
            transaction_hashes: Vec::new().into(),
            previous_block_hash: hash(height.0.wrapping_sub(1)),
        }
    }

    fn tip_block(height: u8, parent: u8, time: DateTime<Utc>) -> ChainTipBlock {
        ChainTipBlock {
            hash: block::Hash([height; 32]),
            height: block::Height(height.into()),
            time,
            transactions: Vec::new(),
            transaction_hashes: Vec::new().into(),
            previous_block_hash: block::Hash([parent; 32]),
        }
    }

    #[tokio::test]
    async fn tip_block_delay_skips_the_backlog_after_a_restart() {
        let start = Utc::now();
        let at = |seconds| start + TimeDelta::seconds(seconds);

        let (mut sender, _, mut change) =
            ChainTipSender::new(tip_block(10, 9, at(-1_000)), &Network::Mainnet);
        let mut tip_block_delay = TipBlockDelay::new(start);

        // Each step sets a new tip, then observes it at the given time.
        let steps = [
            // The tip loaded from disk at startup.
            (None, at(0), None),
            // Blocks mined while the node was down, committed one at a time as it catches up.
            (Some(tip_block(11, 10, at(-300))), at(1), None),
            (Some(tip_block(12, 11, at(-225))), at(2), None),
            (Some(tip_block(13, 12, at(-150))), at(3), None),
            // Blocks mined after their parent was the tip.
            (
                Some(tip_block(14, 13, at(60))),
                at(62),
                Some((block::Height(14), 2.0)),
            ),
            (
                Some(tip_block(15, 14, at(130))),
                at(125),
                Some((block::Height(15), -5.0)),
            ),
            (
                Some(tip_block(16, 15, at(140))),
                at(170),
                Some((block::Height(16), 30.0)),
            ),
            // Mined while its parent was still being verified.
            (
                Some(tip_block(17, 16, at(160))),
                at(175),
                Some((block::Height(17), 15.0)),
            ),
            // A different chain.
            (Some(tip_block(19, 18, at(200))), at(201), None),
        ];

        for (new_tip, now, expected) in steps {
            if let Some(new_tip) = new_tip {
                sender.set_best_non_finalized_tip(new_tip);
            }
            let tip_action = change
                .wait_for_tip_change()
                .await
                .expect("the sender is still in scope");

            assert_eq!(tip_block_delay.observe(&tip_action, now), expected);
        }
    }
}
