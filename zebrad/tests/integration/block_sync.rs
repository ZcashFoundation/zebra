//! What a block syncer must do, whichever way it fetches the blocks.
//!
//! Each scenario takes the [`Syncer`] as a parameter, so every syncer runs the same ones. The
//! blocks are mined on a private network without proof of work, then served by a local peer.

use std::sync::Arc;

use color_eyre::eyre::{eyre, Result};
use tokio::runtime::Runtime;

use zebra_chain::{
    block::{Block, Height},
    parameters::{
        testnet::{self, ConfiguredActivationHeights, ConfiguredCheckpoints},
        Magic, Network,
    },
};

use crate::common::{
    config::testdir,
    regtest::Miner,
    sync::{ChainPeer, PeerFault},
    sync_node::{Action, SyncNode, Syncer},
};

/// The number of blocks behind the network's tip that counts as close to it.
const CLOSE_TO_TIP: u32 = 20;

mod chain_sync {
    use super::*;

    const SYNCER: Syncer = Syncer::ChainSync;

    #[test]
    fn syncs_the_chain_of_one_peer() -> Result<()> {
        super::syncs_the_chain_of_one_peer(SYNCER)
    }

    #[test]
    fn restarts_without_committing_a_block_again() -> Result<()> {
        super::restarts_without_committing_a_block_again(SYNCER)
    }

    /// This test is slow.
    #[test]
    fn syncs_across_the_last_checkpoint() -> Result<()> {
        super::syncs_across_the_last_checkpoint(SYNCER)
    }

    #[test]
    #[ignore = "passes with the fix in the next change"]
    fn syncs_a_few_blocks_past_the_last_checkpoint() -> Result<()> {
        super::syncs_a_few_blocks_past_the_last_checkpoint(SYNCER)
    }

    #[test]
    #[ignore = "ChainSync hands blocks above the last checkpoint to the verifier while blocks below \
                it are still to commit"]
    fn verifies_no_block_in_full_before_the_last_checkpoint_is_committed() -> Result<()> {
        super::verifies_no_block_in_full_before_the_last_checkpoint_is_committed(SYNCER)
    }

    #[test]
    fn follows_a_one_block_reorg() -> Result<()> {
        super::follows_the_branch_with_more_work(SYNCER, 1)
    }

    #[test]
    fn follows_a_three_block_reorg() -> Result<()> {
        super::follows_the_branch_with_more_work(SYNCER, 3)
    }

    #[test]
    fn is_close_to_tip_once_at_the_end_of_a_sync() -> Result<()> {
        super::is_close_to_tip_once_at_the_end_of_a_sync(SYNCER)
    }

    #[test]
    fn syncs_on_after_a_restart_with_a_newer_last_checkpoint() -> Result<()> {
        super::syncs_on_after_a_restart_with_a_newer_last_checkpoint(SYNCER)
    }
}

/// A node with an empty state syncs every block of its only peer.
fn syncs_the_chain_of_one_peer(syncer: Syncer) -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = regtest();
    let chain = mine(&network, 200)?;
    let peer = ChainPeer::spawn(&network, chain.clone())?;
    let dir = testdir()?;

    SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?.wait_for_chain(&chain)
}

/// A node that stops in the middle of a sync finishes it when it starts again, and sends no block
/// to the state that the state already has.
fn restarts_without_committing_a_block_again(syncer: Syncer) -> Result<()> {
    const STOP_HEIGHT: Height = Height(100);

    let _init_guard = zebra_test::init();

    let network = regtest();
    let chain = mine(&network, 200)?;
    let dir = testdir()?;

    // Without block 101, the node can't get past block 100, whatever it does with later blocks.
    let peer = ChainPeer::spawn_with_faults(
        &network,
        chain.clone(),
        [PeerFault::WithholdsBlock(Height(STOP_HEIGHT.0 + 1))],
    )?;
    let mut node = SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?;
    node.wait_for_chain(&chain[..=STOP_HEIGHT.0 as usize])?;
    node.stop();

    let peer = ChainPeer::spawn(&network, chain.clone())?;
    let mut node = SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?;
    node.wait_for_chain(&chain)?;

    let mut committed: Vec<_> = node
        .stop()
        .into_iter()
        .filter_map(|step| match step.action {
            Action::Commit(height) => Some(height),
            _ => None,
        })
        .collect();
    committed.sort();
    assert_eq!(
        committed,
        (STOP_HEIGHT.0 + 1..=200).map(Height).collect::<Vec<_>>(),
        "a restarted node must commit each block that it doesn't have once, and no other block",
    );

    Ok(())
}

/// A node syncs from blocks that are verified with checkpoints to blocks that are verified in
/// full.
fn syncs_across_the_last_checkpoint(syncer: Syncer) -> Result<()> {
    syncs_past_the_last_checkpoint(syncer, 80)
}

/// A node reaches a tip that is only a few blocks above the last checkpoint: so few that a syncer
/// can hand all of them to the verifier before the last checkpoint is committed.
fn syncs_a_few_blocks_past_the_last_checkpoint(syncer: Syncer) -> Result<()> {
    syncs_past_the_last_checkpoint(syncer, 10)
}

/// A node with an empty state syncs to a tip that is `blocks_above` blocks above the last
/// checkpoint.
fn syncs_past_the_last_checkpoint(syncer: Syncer, blocks_above: u32) -> Result<()> {
    const LAST_CHECKPOINT: u32 = 120;

    let _init_guard = zebra_test::init();

    let chain = mine(&private_testnet(false)?, LAST_CHECKPOINT + blocks_above)?;
    let network = private_testnet(checkpoints(&chain, &[0, 60, LAST_CHECKPOINT]))?;
    let peer = ChainPeer::spawn(&network, chain.clone())?;
    let dir = testdir()?;

    SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?.wait_for_chain(&chain)
}

/// While blocks up to the last checkpoint are still to commit, no block above it is handed to the
/// verifier, which would verify it in full.
fn verifies_no_block_in_full_before_the_last_checkpoint_is_committed(syncer: Syncer) -> Result<()> {
    const LAST_CHECKPOINT: u32 = 120;

    let _init_guard = zebra_test::init();

    let chain = mine(&private_testnet(false)?, 200)?;
    let network = private_testnet(checkpoints(&chain, &[0, 60, LAST_CHECKPOINT]))?;
    let peer = ChainPeer::spawn(&network, chain.clone())?;
    let dir = testdir()?;

    let mut node = SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?;
    node.wait_for_chain(&chain)?;

    let last_checkpoint = Height(LAST_CHECKPOINT);
    let last_checkpoint_hash = chain[LAST_CHECKPOINT as usize].hash();
    let mut is_committed = false;
    let mut too_early = Vec::new();
    for step in node.stop() {
        // The state can answer just before or just after it updates the tip.
        is_committed |= step.tip >= Some(last_checkpoint)
            || step.action == Action::Committed(last_checkpoint_hash);

        if let Action::Verify(height) = step.action {
            if height > last_checkpoint && !is_committed {
                too_early.push((height, step.tip));
            }
        }
    }
    assert!(
        too_early.is_empty(),
        "these blocks were verified in full before the last checkpoint was committed, \
         with these state tips: {too_early:?}",
    );

    Ok(())
}

/// When a peer's best chain changes to a branch with more work, the node follows it. The branch
/// replaces `depth` blocks of the node's best chain.
fn follows_the_branch_with_more_work(syncer: Syncer, depth: u32) -> Result<()> {
    const FORK_HEIGHT: u32 = 10;

    let _init_guard = zebra_test::init();

    let network = regtest();
    let (old_chain, new_chain) = Runtime::new()?.block_on(async {
        let miner = Miner::start(&network).await?;
        let old_chain = miner.mine(FORK_HEIGHT + depth).await?;
        miner.rewind(FORK_HEIGHT).await?;
        // Every block on this network has the same work.
        let new_chain = miner.mine(depth + 1).await?;
        miner.stop()?;

        Ok::<_, color_eyre::Report>((old_chain, new_chain))
    })?;
    assert_ne!(
        old_chain[FORK_HEIGHT as usize + 1].hash(),
        new_chain[FORK_HEIGHT as usize + 1].hash(),
        "the branches must differ from the first block after the fork",
    );

    let peer = ChainPeer::spawn(&network, old_chain.clone())?;
    let dir = testdir()?;
    let mut node = SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?;
    node.wait_for_chain(&old_chain)?;

    peer.serve(&network, new_chain.clone())?;
    node.wait_for_chain(&new_chain)
}

/// The syncer reports that the node is close to the tip at the end of a sync, and not before:
/// the mempool starts, and block gossip is used, when it does.
fn is_close_to_tip_once_at_the_end_of_a_sync(syncer: Syncer) -> Result<()> {
    const TIP: u32 = 200;

    let _init_guard = zebra_test::init();

    // A node on Regtest always reports that it is close to the tip.
    let network = private_testnet(false)?;
    let chain = mine(&network, TIP)?;
    // With shorter answers, the syncer asks for hashes more than once before it reaches the tip.
    let peer =
        ChainPeer::spawn_with_faults(&network, chain.clone(), [PeerFault::SendsFewHashes(50)])?;
    let dir = testdir()?;

    let mut node = SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?;
    node.wait_for_chain(&chain)?;
    node.wait_until_close_to_tip()?;
    let steps = node.stop();

    for step in &steps {
        let missing_blocks = TIP - step.tip.map_or(0, |tip| tip.0);
        assert!(
            !step.close_to_tip || missing_blocks <= CLOSE_TO_TIP,
            "the node must not be close to the tip while it is {missing_blocks} blocks behind: \
             {step:?}",
        );
    }
    // The change can come after the last step, so the steps don't have to show it.
    let changes = steps
        .windows(2)
        .filter(|steps| steps[0].close_to_tip != steps[1].close_to_tip)
        .count();
    assert!(
        changes <= 1,
        "the status must change once during a sync, but it changed {changes} times",
    );

    Ok(())
}

/// A node can start with non-finalized blocks that an older release verified in full, below the
/// last checkpoint of its own release. It syncs on to that checkpoint.
fn syncs_on_after_a_restart_with_a_newer_last_checkpoint(syncer: Syncer) -> Result<()> {
    const OLD_TIP: usize = 60;
    const NEW_TIP: u32 = 100;

    let _init_guard = zebra_test::init();

    // The genesis block is the only checkpoint of the older release.
    let old_network = private_testnet(false)?;
    let chain = mine(&old_network, NEW_TIP)?;
    let new_network = private_testnet(checkpoints(&chain, &[0, NEW_TIP]))?;
    let dir = testdir()?;

    let peer = ChainPeer::spawn(&old_network, chain[..=OLD_TIP].to_vec())?;
    let config = SyncNode::config(&old_network, &dir, &peer)?;
    let mut node = SyncNode::start(&config, syncer)?;
    node.wait_for_chain(&chain[..=OLD_TIP])?;
    node.stop();

    let backup_dir = config
        .state
        .non_finalized_state_backup_dir(&old_network)
        .ok_or_else(|| eyre!("a persistent state has a non-finalized backup"))?;
    assert_eq!(
        std::fs::read_dir(backup_dir)?.count(),
        OLD_TIP,
        "the stopped node must leave the blocks above its last checkpoint in the backup",
    );

    let peer = ChainPeer::spawn(&new_network, chain.clone())?;
    SyncNode::start(&SyncNode::config(&new_network, &dir, &peer)?, syncer)?.wait_for_chain(&chain)
}

/// Returns a Regtest network, where a syncer starts again 2 seconds after it reaches the tip.
fn regtest() -> Network {
    Network::new_regtest(
        ConfiguredActivationHeights {
            nu5: Some(1),
            ..Default::default()
        }
        .into(),
    )
}

/// Returns a private Testnet without proof of work, where a syncer behaves like on the public
/// networks.
fn private_testnet(checkpoints: impl Into<ConfiguredCheckpoints>) -> Result<Network> {
    Ok(testnet::Parameters::build()
        .with_network_name("BlockSyncTestnet")?
        .with_network_magic(Magic([0; 4]))?
        .with_activation_heights(ConfiguredActivationHeights {
            canopy: Some(1),
            nu5: Some(2),
            nu6: Some(3),
            ..Default::default()
        })?
        .with_slow_start_interval(Height::MIN)
        .with_disable_pow(true)
        .with_checkpoints(checkpoints)?
        .to_network()?)
}

/// Returns checkpoints for the blocks of `chain` at `heights`.
fn checkpoints(chain: &[Arc<Block>], heights: &[u32]) -> ConfiguredCheckpoints {
    ConfiguredCheckpoints::HeightsAndHashes(
        heights
            .iter()
            .map(|&height| (Height(height), chain[height as usize].hash()))
            .collect(),
    )
}

/// Mines `num_blocks` blocks on `network`, and returns the chain from the genesis block.
fn mine(network: &Network, num_blocks: u32) -> Result<Vec<Arc<Block>>> {
    Runtime::new()?.block_on(async {
        let miner = Miner::start(network).await?;
        let chain = miner.mine(num_blocks).await?;
        miner.stop()?;

        Ok(chain)
    })
}
