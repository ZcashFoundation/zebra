//! What a block syncer must do, whichever way it fetches the blocks.
//!
//! Each scenario takes the [`Syncer`] as a parameter, so every syncer runs the same ones. The
//! blocks are mined on a private network without proof of work, then served by a local peer.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use color_eyre::eyre::{eyre, Result};
use tokio::runtime::Runtime;

use zebra_chain::{
    block::{self, Block, Height},
    parameters::{
        testnet::{self, ConfiguredActivationHeights, ConfiguredCheckpoints},
        Magic, Network,
    },
};

use crate::common::{
    config::testdir,
    regtest::Miner,
    sync::{ChainPeer, PeerFault},
    sync_node::{Action, Step, SyncNode, Syncer, VerifierFault},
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

    /// This test is slow.
    #[test]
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

    #[test]
    fn reports_a_peer_that_changes_bodies() -> Result<()> {
        super::reports_a_peer_that_changes_bodies(SYNCER)
    }
}

/// The scenarios of the headers-first syncer.
mod headers_first {
    use super::*;

    const SYNCER: Syncer = Syncer::HeadersFirst;

    #[test]
    fn syncs_the_chain_of_one_peer_to_the_last_checkpoint() -> Result<()> {
        super::syncs_the_chain_of_one_peer_to_the_last_checkpoint(SYNCER)
    }

    #[test]
    fn restarts_without_committing_a_block_again_below_the_last_checkpoint() -> Result<()> {
        super::restarts_without_committing_a_block_again_below_the_last_checkpoint(SYNCER)
    }

    #[test]
    fn verifies_no_block_in_full_on_the_way_to_the_last_checkpoint() -> Result<()> {
        super::verifies_no_block_in_full_on_the_way_to_the_last_checkpoint(SYNCER)
    }

    #[test]
    fn commits_the_genesis_block_before_asking_for_headers() -> Result<()> {
        super::commits_the_genesis_block_before_asking_for_headers(SYNCER)
    }

    #[test]
    fn finishes_with_a_peer_that_answers_short() -> Result<()> {
        super::finishes_with_a_peer_that_answers_short(SYNCER)
    }

    #[test]
    fn reports_a_peer_that_changes_bodies() -> Result<()> {
        super::reports_a_peer_that_changes_bodies(SYNCER)
    }

    #[test]
    fn asks_for_no_body_above_a_header_that_does_not_connect() -> Result<()> {
        super::asks_for_no_body_above_a_header_that_does_not_connect(SYNCER)
    }

    #[test]
    fn finishes_with_three_peers_that_never_answer_bodies() -> Result<()> {
        super::finishes_with_three_peers_that_never_answer_bodies(SYNCER)
    }

    // The scenarios of every syncer, up to the tip.

    #[test]
    fn syncs_the_chain_of_one_peer() -> Result<()> {
        super::syncs_the_chain_of_one_peer(SYNCER)
    }

    #[test]
    fn restarts_without_committing_a_block_again() -> Result<()> {
        super::restarts_without_committing_a_block_again(SYNCER)
    }

    #[test]
    fn syncs_across_the_last_checkpoint() -> Result<()> {
        super::syncs_across_the_last_checkpoint(SYNCER)
    }

    #[test]
    fn syncs_a_few_blocks_past_the_last_checkpoint() -> Result<()> {
        super::syncs_a_few_blocks_past_the_last_checkpoint(SYNCER)
    }

    #[test]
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

    // The tip.

    #[test]
    fn stays_close_to_tip_when_no_peer_serves_the_tip_block() -> Result<()> {
        super::stays_close_to_tip_when_no_peer_serves_the_tip_block(SYNCER)
    }

    #[test]
    fn leaves_close_to_tip_once_for_41_new_headers() -> Result<()> {
        super::leaves_close_to_tip_once_for_41_new_headers(SYNCER)
    }

    #[test]
    fn follows_a_fork_whose_first_block_is_on_a_side_chain() -> Result<()> {
        super::follows_a_fork_whose_first_block_is_on_a_side_chain(SYNCER)
    }

    #[test]
    fn cuts_the_headers_of_an_invalid_block_and_follows_the_other_branch() -> Result<()> {
        super::cuts_the_headers_of_an_invalid_block_and_follows_the_other_branch(SYNCER)
    }

    #[test]
    fn keeps_the_headers_of_a_block_whose_bodies_do_not_match_its_header() -> Result<()> {
        super::keeps_the_headers_of_a_block_whose_bodies_do_not_match_its_header(SYNCER)
    }

    #[test]
    fn asks_again_after_a_state_error_without_cutting_headers() -> Result<()> {
        super::asks_again_after_a_state_error_without_cutting_headers(SYNCER)
    }

    #[test]
    fn cuts_no_header_for_a_block_rejected_once() -> Result<()> {
        super::cuts_no_header_for_a_block_rejected_once(SYNCER)
    }

    #[test]
    fn follows_the_other_branch_after_invalidateblock() -> Result<()> {
        super::follows_the_other_branch_after_invalidateblock(SYNCER)
    }

    #[test]
    fn finishes_soon_after_gossip_blocks_above_the_last_checkpoint() -> Result<()> {
        super::finishes_soon_after_gossip_blocks_above_the_last_checkpoint(SYNCER)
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

/// Mines `len` blocks on a private Testnet, and returns the chain with a network whose
/// checkpoints are the blocks at `checkpoint_heights`.
fn checkpointed_chain(len: u32, checkpoint_heights: &[u32]) -> Result<(Network, Vec<Arc<Block>>)> {
    let chain = mine(&private_testnet(false)?, len)?;
    let network = private_testnet(checkpoints(&chain, checkpoint_heights))?;
    Ok((network, chain))
}

/// The heights of the blocks of `chain`, by hash.
fn heights_by_hash(chain: &[Arc<Block>]) -> HashMap<block::Hash, u32> {
    chain
        .iter()
        .enumerate()
        .map(|(height, block)| (block.hash(), height as u32))
        .collect()
}

/// On an empty state, the syncer commits the genesis block by its hash before it asks any peer
/// for headers.
fn commits_the_genesis_block_before_asking_for_headers(syncer: Syncer) -> Result<()> {
    let _init_guard = zebra_test::init();

    let (network, chain) = checkpointed_chain(20, &[0, 20])?;
    let peer = ChainPeer::spawn(&network, chain.clone())?;
    let dir = testdir()?;

    let mut node = SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?;
    node.wait_for_chain(&chain)?;
    let steps = node.stop();

    let genesis = Action::Committed(chain[0].hash());
    let committed = steps
        .iter()
        .position(|step| step.action == genesis)
        .ok_or_else(|| eyre!("the genesis block must be committed"))?;
    let asked = steps
        .iter()
        .position(|step| step.action == Action::AskHeaders)
        .ok_or_else(|| eyre!("the syncer must ask for headers"))?;
    assert!(
        committed < asked,
        "the genesis block must be committed before any header is asked for"
    );

    Ok(())
}

/// The only peer answers a request for blocks with fewer blocks than asked: the sync finishes.
/// Once a request for more blocks than it sends has been made, the blocks of that request are
/// asked for one at a time, or in the same request again.
fn finishes_with_a_peer_that_answers_short(syncer: Syncer) -> Result<()> {
    const SHORT: usize = 2;

    let _init_guard = zebra_test::init();

    // Calls grow once some blocks are bound, so the later checkpoint ranges are asked for in
    // calls of more than a few blocks.
    let (network, chain) = checkpointed_chain(80, &[0, 20, 40, 60, 80])?;
    // With honest peers beside it, the peer set may send it no request for more blocks.
    let short =
        ChainPeer::spawn_with_faults(&network, chain.clone(), [PeerFault::AnswersShort(SHORT)])?;
    let dir = testdir()?;

    let mut node = SyncNode::start(&SyncNode::config(&network, &dir, &short)?, syncer)?;
    node.wait_for_chain(&chain)?;
    let steps = node.stop();

    let heights = heights_by_hash(&chain);
    // The blocks of each request that was longer than the peer's answers.
    let mut long_requests: Vec<HashSet<u32>> = Vec::new();
    for step in &steps {
        let Action::AskBlocks(hashes) = &step.action else {
            continue;
        };
        let asked: HashSet<u32> = hashes
            .iter()
            .filter_map(|hash| heights.get(hash))
            .copied()
            .collect();
        for earlier in &long_requests {
            // The same request again is the same call sent to another peer.
            if asked.len() > 1 && !asked.is_disjoint(earlier) && asked != *earlier {
                panic!(
                    "after a request for {earlier:?} was longer than the peer's answers, its \
                     blocks must be asked for one at a time, not as {asked:?}"
                );
            }
        }
        if asked.len() > SHORT {
            long_requests.push(asked);
        }
    }
    assert!(
        !long_requests.is_empty(),
        "the syncer must have asked for more blocks at once than the peer sends"
    );

    Ok(())
}

/// The score that a peer gets for a block whose transactions don't match its header.
const CHANGED_BODY_SCORE: u32 = 100;

/// One peer in four serves bodies with a changed transaction. The syncer reports it, with the
/// score that `ChainSync` gives, reports no other peer, and the sync finishes.
fn reports_a_peer_that_changes_bodies(syncer: Syncer) -> Result<()> {
    const LEN: u32 = 60;

    let _init_guard = zebra_test::init();

    let (network, chain) = checkpointed_chain(LEN, &[0, 30, LEN])?;
    let changes = ChainPeer::spawn_with_faults(
        &network,
        chain.clone(),
        (1..=LEN)
            .map(|height| PeerFault::ChangesTransaction(Height(height)))
            .collect::<Vec<_>>(),
    )?;
    let honest = [
        ChainPeer::spawn(&network, chain.clone())?,
        ChainPeer::spawn(&network, chain.clone())?,
        ChainPeer::spawn(&network, chain.clone())?,
    ];
    let dir = testdir()?;

    let peers = [&changes, &honest[0], &honest[1], &honest[2]];
    let mut node = SyncNode::start(
        &SyncNode::config_with_peers(&network, &dir, &peers)?,
        syncer,
    )?;
    node.wait_for_chain(&chain)?;
    let steps = node.stop();

    let reports: Vec<_> = steps
        .iter()
        .filter_map(|step| match step.action {
            Action::Misbehavior { addr, score } => Some((addr.ip(), score)),
            _ => None,
        })
        .collect();
    let changed_ip = changes.listen_addr().ip();
    assert!(
        reports.iter().all(|(ip, _)| *ip == changed_ip),
        "only the peer that changes bodies must be reported: {reports:?}"
    );
    assert!(
        !reports.is_empty(),
        "the peer that changes bodies must be reported"
    );
    assert!(
        reports
            .iter()
            .all(|(_, score)| *score == CHANGED_BODY_SCORE),
        "the peer must get the score that ChainSync gives: {reports:?}"
    );

    Ok(())
}

/// A peer serves headers that stop connecting at one height. No body above the last header that
/// connects is asked for.
fn asks_for_no_body_above_a_header_that_does_not_connect(syncer: Syncer) -> Result<()> {
    const GOOD_CHECKPOINT: u32 = 20;
    const BAD: u32 = 30;

    let _init_guard = zebra_test::init();

    let (network, chain) = checkpointed_chain(40, &[0, GOOD_CHECKPOINT, 40])?;
    let peer = ChainPeer::spawn_with_faults(
        &network,
        chain.clone(),
        [PeerFault::HeadersDoNotConnect(Height(BAD))],
    )?;
    let dir = testdir()?;

    let mut node = SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?;
    // Headers are stored up to a checkpoint, so the node can't sync past the one below them.
    node.wait_for_chain(&chain[..=GOOD_CHECKPOINT as usize])?;
    // Give the syncer a few more rounds of headers to ask for bodies it shouldn't.
    let asked = node.count(&Action::AskHeaders);
    node.wait_for_steps(&Action::AskHeaders, asked + 3)?;
    let steps = node.stop();

    let heights = heights_by_hash(&chain);
    for step in &steps {
        if let Action::AskBlocks(hashes) = &step.action {
            for hash in hashes {
                let height = heights.get(hash);
                assert!(
                    height.is_some_and(|height| *height < BAD),
                    "only the bodies below the header that doesn't connect may be asked for, \
                     not {hash:?} at {height:?}"
                );
            }
        }
    }

    Ok(())
}

/// One honest peer and three that never answer a request for blocks: the sync finishes.
fn finishes_with_three_peers_that_never_answer_bodies(syncer: Syncer) -> Result<()> {
    let _init_guard = zebra_test::init();

    let (network, chain) = checkpointed_chain(100, &[0, 50, 100])?;
    let honest = ChainPeer::spawn(&network, chain.clone())?;
    let silent = [
        ChainPeer::spawn_with_faults(&network, chain.clone(), [PeerFault::NeverAnswersBodies])?,
        ChainPeer::spawn_with_faults(&network, chain.clone(), [PeerFault::NeverAnswersBodies])?,
        ChainPeer::spawn_with_faults(&network, chain.clone(), [PeerFault::NeverAnswersBodies])?,
    ];
    let dir = testdir()?;

    let peers = [&honest, &silent[0], &silent[1], &silent[2]];
    SyncNode::start(
        &SyncNode::config_with_peers(&network, &dir, &peers)?,
        syncer,
    )?
    .wait_for_chain(&chain)
}

/// The last checkpoint of the scenarios that end there.
const TIP_CHECKPOINT: u32 = 200;

/// A node with an empty state syncs every block of its only peer, up to the last checkpoint,
/// which is the peer's tip.
fn syncs_the_chain_of_one_peer_to_the_last_checkpoint(syncer: Syncer) -> Result<()> {
    let _init_guard = zebra_test::init();

    let (network, chain) = checkpointed_chain(TIP_CHECKPOINT, &[0, 100, TIP_CHECKPOINT])?;
    let peer = ChainPeer::spawn(&network, chain.clone())?;
    let dir = testdir()?;

    SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?.wait_for_chain(&chain)
}

/// A node that stops at a checkpoint in the middle of a sync to the last checkpoint finishes it
/// when it starts again, and sends no block to the state that the state already has.
fn restarts_without_committing_a_block_again_below_the_last_checkpoint(
    syncer: Syncer,
) -> Result<()> {
    const STOP_HEIGHT: u32 = 100;

    let _init_guard = zebra_test::init();

    let (network, chain) =
        checkpointed_chain(TIP_CHECKPOINT, &[0, 50, STOP_HEIGHT, 150, TIP_CHECKPOINT])?;
    let dir = testdir()?;

    // Without block 101, the node can't commit the checkpoint range above 100.
    let peer = ChainPeer::spawn_with_faults(
        &network,
        chain.clone(),
        [PeerFault::WithholdsBlock(Height(STOP_HEIGHT + 1))],
    )?;
    let mut node = SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?;
    node.wait_for_chain(&chain[..=STOP_HEIGHT as usize])?;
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
        (STOP_HEIGHT + 1..=TIP_CHECKPOINT)
            .map(Height)
            .collect::<Vec<_>>(),
        "a restarted node must commit each block that it doesn't have once, and no other block",
    );

    Ok(())
}

/// A node syncs to the last checkpoint of a chain that goes on above it, and hands no block above
/// the last checkpoint to the verifier while the last checkpoint is still to commit.
fn verifies_no_block_in_full_on_the_way_to_the_last_checkpoint(syncer: Syncer) -> Result<()> {
    const LAST_CHECKPOINT: u32 = 120;

    let _init_guard = zebra_test::init();

    let (network, chain) = checkpointed_chain(200, &[0, 60, LAST_CHECKPOINT])?;
    let peer = ChainPeer::spawn(&network, chain.clone())?;
    let dir = testdir()?;

    let mut node = SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?;
    node.wait_for_chain(&chain[..=LAST_CHECKPOINT as usize])?;

    let last_checkpoint = Height(LAST_CHECKPOINT);
    let last_checkpoint_hash = chain[LAST_CHECKPOINT as usize].hash();
    let mut is_committed = false;
    let mut too_early = Vec::new();
    for step in node.stop() {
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

/// The node's close-to-tip status at each step from the first time it was close to the tip.
fn close_to_tip_from_first(steps: &[Step]) -> Vec<bool> {
    steps
        .iter()
        .skip_while(|step| !step.close_to_tip)
        .map(|step| step.close_to_tip)
        .collect()
}

/// How many times `statuses` change.
fn changes(statuses: &[bool]) -> usize {
    statuses
        .windows(2)
        .filter(|pair| pair[0] != pair[1])
        .count()
}

/// The peer has a header whose block it never serves. The node, one block behind, reports that
/// it is close to the tip, and goes on doing so.
fn stays_close_to_tip_when_no_peer_serves_the_tip_block(syncer: Syncer) -> Result<()> {
    const TIP: u32 = 60;

    let _init_guard = zebra_test::init();

    let network = private_testnet(false)?;
    let chain = mine(&network, TIP)?;
    let peer = ChainPeer::spawn_with_faults(
        &network,
        chain.clone(),
        [PeerFault::WithholdsBlock(Height(TIP))],
    )?;
    let dir = testdir()?;

    let mut node = SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?;
    node.wait_for_chain(&chain[..TIP as usize])?;
    node.wait_until_close_to_tip()?;
    // A few more rounds of headers, while the tip block still can't be found.
    let asked = node.count(&Action::AskHeaders);
    node.wait_for_steps(&Action::AskHeaders, asked + 3)?;
    let statuses = close_to_tip_from_first(&node.stop());

    assert!(
        statuses.iter().all(|close| *close),
        "the node must stay close to the tip while only the tip block is missing: {statuses:?}"
    );

    Ok(())
}

/// A node at the tip learns of 41 new headers at once, then gets their blocks. It stops being
/// close to the tip once, and is close to it again once.
fn leaves_close_to_tip_once_for_41_new_headers(syncer: Syncer) -> Result<()> {
    const FIRST_TIP: u32 = 100;
    const NEW: u32 = 41;

    let _init_guard = zebra_test::init();

    let network = private_testnet(false)?;
    let chain = mine(&network, FIRST_TIP + NEW)?;
    let peer = ChainPeer::spawn(&network, chain[..=FIRST_TIP as usize].to_vec())?;
    let dir = testdir()?;

    let mut node = SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?;
    node.wait_for_chain(&chain[..=FIRST_TIP as usize])?;
    node.wait_until_close_to_tip()?;

    // The headers come first: the peer doesn't serve the new blocks yet.
    let withheld: Vec<_> = (FIRST_TIP + 1..=FIRST_TIP + NEW)
        .map(|height| PeerFault::WithholdsBlock(Height(height)))
        .collect();
    peer.serve_with_faults(&network, chain.clone(), withheld)?;
    let asked = node.count(&Action::AskHeaders);
    node.wait_for_steps(&Action::AskHeaders, asked + 3)?;

    peer.serve_with_faults(&network, chain.clone(), [])?;
    node.wait_for_chain(&chain)?;
    node.wait_until_close_to_tip()?;
    let statuses = close_to_tip_from_first(&node.stop());

    assert_eq!(
        changes(&statuses),
        2,
        "the node must stop being close to the tip once, and be close again once: {statuses:?}"
    );

    Ok(())
}

/// A peer's best chain changes to a branch with more work, whose first block the node already
/// has on a side chain. The node doesn't fetch that block again, and follows the branch.
fn follows_a_fork_whose_first_block_is_on_a_side_chain(syncer: Syncer) -> Result<()> {
    const FORK_HEIGHT: u32 = 10;
    const DEPTH: u32 = 3;

    let _init_guard = zebra_test::init();

    let network = regtest();
    let (old_chain, new_chain) = Runtime::new()?.block_on(async {
        let miner = Miner::start(&network).await?;
        let old_chain = miner.mine(FORK_HEIGHT + DEPTH).await?;
        miner.rewind(FORK_HEIGHT).await?;
        let new_chain = miner.mine(DEPTH + 1).await?;
        miner.stop()?;

        Ok::<_, color_eyre::Report>((old_chain, new_chain))
    })?;
    let first_of_fork = new_chain[FORK_HEIGHT as usize + 1].clone();
    assert_ne!(
        old_chain[FORK_HEIGHT as usize + 1].hash(),
        first_of_fork.hash()
    );

    let peer = ChainPeer::spawn(&network, old_chain.clone())?;
    let dir = testdir()?;
    let mut node = SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?;
    node.wait_for_chain(&old_chain)?;

    // The first block of the fork arrives as gossip, and goes to a side chain.
    let side_chain_hash = first_of_fork.hash();
    node.submit_as_gossip(first_of_fork);
    node.wait_for_steps(&Action::Committed(side_chain_hash), 1)?;

    peer.serve(&network, new_chain.clone())?;
    node.wait_for_chain(&new_chain)?;
    for step in node.stop() {
        if let Action::AskBlocks(hashes) = &step.action {
            assert!(
                !hashes.contains(&side_chain_hash),
                "the block on the side chain must not be fetched again"
            );
        }
    }

    Ok(())
}

/// The height of the last block that two branches share.
const BRANCH_FORK: u32 = 5;

/// Mines a Regtest chain to 4 blocks above [`BRANCH_FORK`], and another branch from it to 2
/// blocks above it. Every Regtest block has the same work, so the first branch has more.
fn two_branches() -> Result<(Network, Vec<Arc<Block>>, Vec<Arc<Block>>)> {
    let network = regtest();
    let (more_work, less_work) = Runtime::new()?.block_on(async {
        let miner = Miner::start(&network).await?;
        let more_work = miner.mine(BRANCH_FORK + 4).await?;
        miner.rewind(BRANCH_FORK).await?;
        let less_work = miner.mine(2).await?;
        miner.stop()?;

        Ok::<_, color_eyre::Report>((more_work, less_work))
    })?;
    assert_ne!(
        more_work[BRANCH_FORK as usize + 1].hash(),
        less_work[BRANCH_FORK as usize + 1].hash(),
        "the branches must differ above the fork"
    );
    Ok((network, more_work, less_work))
}

/// The steps that are `action`.
fn positions(steps: &[Step], action: &Action) -> Vec<usize> {
    steps
        .iter()
        .enumerate()
        .filter(|(_, step)| step.action == *action)
        .map(|(index, _)| index)
        .collect()
}

fn assert_nobody_scored(steps: &[Step]) {
    let reports: Vec<_> = steps
        .iter()
        .filter(|step| matches!(step.action, Action::Misbehavior { .. }))
        .collect();
    assert!(reports.is_empty(), "nobody must be scored: {reports:?}");
}

/// The first block of the branch with more work has a valid header, but the verifier rejects
/// the block, a double spend, every time. After the second rejection the syncer cuts the header
/// chain at it, scores nobody, and follows the other branch.
fn cuts_the_headers_of_an_invalid_block_and_follows_the_other_branch(syncer: Syncer) -> Result<()> {
    let _init_guard = zebra_test::init();

    let (network, more_work, less_work) = two_branches()?;
    let invalid = more_work[BRANCH_FORK as usize + 1].hash();
    let first = ChainPeer::spawn(&network, more_work.clone())?;
    let second = ChainPeer::spawn(&network, less_work.clone())?;
    let dir = testdir()?;

    let config = SyncNode::config_with_peers(&network, &dir, &[&first, &second])?;
    let mut node = SyncNode::start_with_verifier_faults(
        &config,
        syncer,
        [(invalid, VerifierFault::DoubleSpend)],
    )?;
    let cut = Action::RejectHeader(invalid);
    node.wait_until("cut the header chain at the invalid block", |steps| {
        steps.iter().any(|step| step.action == cut)
    })?;
    node.wait_for_chain(&less_work)?;
    let steps = node.stop();

    let cuts = positions(&steps, &Action::RejectHeader(invalid));
    let rejections = positions(&steps, &Action::InjectedError(invalid));
    assert!(
        !cuts.is_empty(),
        "the header chain must be cut at the invalid block"
    );
    assert_eq!(
        rejections.iter().filter(|r| **r < cuts[0]).count(),
        2,
        "the header chain is cut after the second rejection, not before: rejections at \
         {rejections:?}, cuts at {cuts:?}"
    );
    assert_nobody_scored(&steps);

    Ok(())
}

/// The only peer of the branch with more work changes the authorizing data of that branch's first
/// block. Its bodies don't match the header, so the header chain is not cut, and the node doesn't
/// follow the other branch.
fn keeps_the_headers_of_a_block_whose_bodies_do_not_match_its_header(syncer: Syncer) -> Result<()> {
    let _init_guard = zebra_test::init();

    let (network, more_work, less_work) = two_branches()?;
    let changed = more_work[BRANCH_FORK as usize + 1].hash();
    let first = ChainPeer::spawn_with_faults(
        &network,
        more_work.clone(),
        [PeerFault::ChangesAuthorizingData(Height(BRANCH_FORK + 1))],
    )?;
    let second = ChainPeer::spawn(&network, less_work.clone())?;
    let dir = testdir()?;

    let config = SyncNode::config_with_peers(&network, &dir, &[&first, &second])?;
    let mut node = SyncNode::start(&config, syncer)?;
    node.wait_for_chain(&more_work[..=BRANCH_FORK as usize])?;
    // The changed body is found out, and its sender is banned.
    let changed_ip = first.listen_addr().ip();
    let changed_port = first.listen_addr().port();
    node.wait_until("report the peer that changes bodies", |steps| {
        steps
            .iter()
            .filter(|step| {
                matches!(step.action, Action::Misbehavior { addr, .. }
                    if addr.ip() == changed_ip && addr.port() == changed_port)
            })
            .count()
            >= 1
    })?;
    let steps = node.stop();

    assert!(
        positions(&steps, &Action::RejectHeader(changed)).is_empty(),
        "a body that doesn't match its header must not cut the header chain"
    );
    let last_tip = steps.iter().filter_map(|step| step.tip).max();
    assert!(
        last_tip <= Some(Height(BRANCH_FORK)),
        "the node must not follow the branch with less work: its tip reached {last_tip:?}"
    );

    Ok(())
}

/// The state is unavailable when the first block of the branch is verified. No header is cut,
/// the block is asked for again no sooner than 5 seconds later, and the sync finishes.
fn asks_again_after_a_state_error_without_cutting_headers(syncer: Syncer) -> Result<()> {
    let _init_guard = zebra_test::init();

    let (network, more_work, _less_work) = two_branches()?;
    let failed = more_work[BRANCH_FORK as usize + 1].hash();
    let peer = ChainPeer::spawn(&network, more_work.clone())?;
    let dir = testdir()?;

    let config = SyncNode::config(&network, &dir, &peer)?;
    let mut node = SyncNode::start_with_verifier_faults(
        &config,
        syncer,
        [(failed, VerifierFault::StateErrorOnce)],
    )?;
    node.wait_for_chain(&more_work)?;
    let steps = node.stop();

    assert!(positions(&steps, &Action::RejectHeader(failed)).is_empty());
    assert_nobody_scored(&steps);
    let failed_at = steps
        .iter()
        .find(|step| step.action == Action::InjectedError(failed))
        .map(|step| step.at)
        .ok_or_else(|| eyre!("the block must reach the verifier"))?;
    let asked_again = steps
        .iter()
        .filter(|step| step.at > failed_at)
        .find(|step| matches!(&step.action, Action::AskBlocks(hashes) if hashes.contains(&failed)))
        .map(|step| step.at - failed_at);
    assert!(
        asked_again.is_some_and(|after| after >= Duration::from_secs(5)),
        "the block must be asked for again no sooner than 5 seconds after the error: {asked_again:?}"
    );

    Ok(())
}

/// The verifier rejects the first block of the branch once, then commits it. No header is cut.
fn cuts_no_header_for_a_block_rejected_once(syncer: Syncer) -> Result<()> {
    let _init_guard = zebra_test::init();

    let (network, more_work, _less_work) = two_branches()?;
    let rejected = more_work[BRANCH_FORK as usize + 1].hash();
    let peer = ChainPeer::spawn(&network, more_work.clone())?;
    let dir = testdir()?;

    let config = SyncNode::config(&network, &dir, &peer)?;
    let mut node = SyncNode::start_with_verifier_faults(
        &config,
        syncer,
        [(rejected, VerifierFault::DoubleSpendOnce)],
    )?;
    node.wait_for_chain(&more_work)?;
    let steps = node.stop();

    assert_eq!(positions(&steps, &Action::InjectedError(rejected)).len(), 1);
    assert!(
        steps
            .iter()
            .all(|step| !matches!(step.action, Action::RejectHeader(_))),
        "one rejection followed by a commit must cut no header"
    );
    assert_nobody_scored(&steps);

    Ok(())
}

/// The operator invalidates the first block of the branch with more work. The syncer cuts the
/// header chain there, scores nobody, and follows the other branch.
fn follows_the_other_branch_after_invalidateblock(syncer: Syncer) -> Result<()> {
    let _init_guard = zebra_test::init();

    let (network, more_work, less_work) = two_branches()?;
    let invalidated = more_work[BRANCH_FORK as usize + 1].hash();
    let first = ChainPeer::spawn(&network, more_work.clone())?;
    let second = ChainPeer::spawn(&network, less_work.clone())?;
    let dir = testdir()?;

    let config = SyncNode::config_with_peers(&network, &dir, &[&first, &second])?;
    let mut node = SyncNode::start(&config, syncer)?;
    node.wait_for_chain(&more_work)?;

    node.invalidate(invalidated)?;
    let cut = Action::RejectHeader(invalidated);
    node.wait_until("cut the header chain at the invalidated block", |steps| {
        steps.iter().any(|step| step.action == cut)
    })?;
    node.wait_for_chain(&less_work)?;
    let steps = node.stop();

    assert_nobody_scored(&steps);

    Ok(())
}

/// Blocks just above the last checkpoint reach the verifier from gossip while the last
/// checkpoint is still to commit, and no block is announced after them. Once the peer serves the
/// last checkpoint's block, the sync finishes within 30 seconds.
fn finishes_soon_after_gossip_blocks_above_the_last_checkpoint(syncer: Syncer) -> Result<()> {
    const LAST_CHECKPOINT: u32 = 120;
    const TIP: u32 = 125;
    const LIMIT: Duration = Duration::from_secs(30);

    let _init_guard = zebra_test::init();

    let (network, chain) = checkpointed_chain(TIP, &[0, 60, LAST_CHECKPOINT])?;
    // The peer doesn't have the last checkpoint's block yet, so the node stops below it.
    let peer = ChainPeer::spawn(&network, chain[..LAST_CHECKPOINT as usize].to_vec())?;
    let dir = testdir()?;

    let mut node = SyncNode::start(&SyncNode::config(&network, &dir, &peer)?, syncer)?;
    node.wait_for_chain(&chain[..=60])?;
    for block in &chain[LAST_CHECKPOINT as usize + 1..=LAST_CHECKPOINT as usize + 2] {
        node.submit_as_gossip(block.clone());
    }
    node.wait_for_steps(&Action::Verify(Height(LAST_CHECKPOINT + 2)), 1)?;

    peer.serve(&network, chain.clone())?;
    let start = Instant::now();
    node.wait_for_chain(&chain)?;
    let elapsed = start.elapsed();
    node.stop();

    assert!(
        elapsed < LIMIT,
        "the sync took {elapsed:?} after the last checkpoint's block was served, more than \
         {LIMIT:?}"
    );

    Ok(())
}
