//! Template timestamp bounds and Testnet minimum-difficulty intervals.

use zebra_chain::{
    block::Block,
    parameters::{
        testnet::{ConfiguredActivationHeights, Parameters},
        TESTNET_MAX_TIME_START_HEIGHT,
    },
    serialization::ZcashDeserializeInto,
};

use super::*;

/// The Blossom candidate uses a 450-second minimum-difficulty gap, not its parent's 900 seconds.
#[test]
fn spacing_uses_candidate_height_across_nu_boundary() {
    // A candidate height well above the minimum-difficulty start height (299188).
    let previous_block_height = Height(1_000_000);
    let candidate_block_height = Height(1_000_001);

    let network = Parameters::build()
        .with_activation_heights(ConfiguredActivationHeights {
            before_overwinter: Some(1),
            sapling: Some(2),
            blossom: Some(candidate_block_height.0),
            // Canopy must be set for `to_network` (it defines the mandatory checkpoint); put
            // it just above the boundary so it doesn't affect the two heights under test.
            heartwood: Some(candidate_block_height.0 + 1),
            canopy: Some(candidate_block_height.0 + 2),
            ..Default::default()
        })
        .expect("activation heights are valid")
        .with_funding_streams(Vec::new())
        .to_network()
        .expect("configured testnet is valid");

    // The boundary this test depends on: the spacing changes between the two heights.
    assert_eq!(
        NetworkUpgrade::current(&network, previous_block_height),
        NetworkUpgrade::Sapling
    );
    assert_eq!(
        NetworkUpgrade::current(&network, candidate_block_height),
        NetworkUpgrade::Blossom
    );

    // Past the candidate's 450 s gap, but within the previous block's stale 900 s gap.
    let cur = PREV + 500;
    let mut result = chain_info(cur);

    adjust_difficulty_and_time_for_testnet(
        &mut result,
        &network,
        previous_block_height,
        recent_block_data(&network),
    );

    // The old spacing leaves the sentinel difficulty and minimum time unchanged.
    assert_eq!(
        result.expected_difficulty,
        network.target_difficulty_limit().to_compact()
    );
    assert_eq!(result.min_time, DateTime32::from(PREV + 6 * 75 + 1));
}

/// Header-only queries must retain genesis and follow the best fork's timestamps.
#[test]
fn header_context_queries_preserve_genesis_and_fork_ancestry() {
    use crate::{
        arbitrary::Prepare,
        tests::{setup::new_state_with_mainnet_genesis, FakeChainHelper},
    };

    let _init_guard = zebra_test::init();
    let (finalized_state, mut non_finalized_state, genesis) = new_state_with_mainnet_genesis();
    let db = &finalized_state.db;
    let network = Network::Mainnet;
    let genesis_time = DateTime32::try_from(genesis.block.header.time).unwrap();
    let genesis_info = get_block_template_chain_info(&non_finalized_state, db, &network).unwrap();
    assert_eq!(genesis_info.tip_hash, genesis.hash);
    assert_eq!(genesis_info.tip_height, Height(0));
    assert_eq!(
        genesis_info.min_time,
        genesis_time
            .checked_add(Duration32::from_seconds(1))
            .unwrap()
    );
    assert_eq!(
        read::next_median_time_past(&non_finalized_state, db).unwrap(),
        genesis_time
    );

    let base = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into::<Arc<Block>>()
        .unwrap();
    let base_time = base.header.time;
    non_finalized_state
        .commit_new_chain(base.clone().prepare(), db)
        .unwrap();
    let mut best = base.make_fake_child().set_work(100);
    Arc::make_mut(&mut Arc::make_mut(&mut best).header).time =
        base_time + chrono::Duration::seconds(10);
    let mut side = base.make_fake_child().set_work(50);
    Arc::make_mut(&mut Arc::make_mut(&mut side).header).time =
        base_time + chrono::Duration::seconds(30);
    let mut best_tip = best.make_fake_child();
    Arc::make_mut(&mut Arc::make_mut(&mut best_tip).header).time =
        base_time + chrono::Duration::seconds(20);
    for block in [best, best_tip.clone(), side] {
        non_finalized_state
            .commit_block(block.prepare(), db)
            .unwrap();
    }

    let expected_median = DateTime32::try_from(base_time + chrono::Duration::seconds(10)).unwrap();
    let info = get_block_template_chain_info(&non_finalized_state, db, &network).unwrap();
    assert_eq!(info.tip_hash, best_tip.hash());
    assert_eq!(info.tip_height, Height(3));
    assert_eq!(
        info.min_time,
        expected_median
            .checked_add(Duration32::from_seconds(1))
            .unwrap()
    );
    assert_eq!(
        read::next_median_time_past(&non_finalized_state, db).unwrap(),
        expected_median
    );
}

#[test]
fn nu7_template_times_match_difficulty_across_activation() {
    let _init_guard = zebra_test::init();
    const NU7_HEIGHT: u32 = 400_000;
    let network = Parameters::build()
        .with_activation_heights(ConfiguredActivationHeights {
            blossom: Some(1),
            nu7: Some(NU7_HEIGHT),
            ..Default::default()
        })
        .expect("activation heights are valid")
        .with_funding_streams(Vec::new())
        .with_slow_start_interval(Height(0))
        .to_network()
        .expect("configured Testnet parameters are valid");
    assert!(!network.is_regtest());

    let limit = network.target_difficulty_limit().to_compact();
    let threshold = (network.target_difficulty_limit() / 8_u64).to_compact();
    let context: Vec<_> = (0..MAX_POW_ADJUSTMENT_BLOCK_SPAN)
        .map(|index| {
            let time = PREV - u32::try_from(index).unwrap() * 75;
            (threshold, DateTime32::from(time).into())
        })
        .collect();

    for (candidate_height, gap, standard_gap) in [
        (NU7_HEIGHT - 1, 450, 450),
        (NU7_HEIGHT - 1, 451, 450),
        (NU7_HEIGHT, 450, 450),
        (NU7_HEIGHT, 451, 450),
        (NU7_HEIGHT + 1, 450, 450),
        (NU7_HEIGHT + 1, 451, 450),
    ] {
        let parent_height = Height(candidate_height - 1);
        let difficulty_at = |time: DateTime32| {
            AdjustedDifficulty::new_from_header_time(
                time.into(),
                parent_height,
                &network,
                context.iter().cloned(),
            )
            .expected_difficulty_threshold()
        };
        let standard = difficulty_at(DateTime32::from(PREV + standard_gap));
        assert_ne!(
            standard, limit,
            "ordinary retargeting must not produce powLimit"
        );

        let mut result = chain_info(PREV + gap);
        result.tip_height = parent_height;
        result.expected_difficulty = difficulty_at(result.cur_time);
        adjust_difficulty_and_time_for_testnet(
            &mut result,
            &network,
            parent_height,
            context.clone(),
        );

        assert_eq!(result.cur_time, DateTime32::from(PREV + gap));
        if gap <= standard_gap {
            assert_eq!(result.expected_difficulty, standard);
            assert_eq!(result.max_time, DateTime32::from(PREV + standard_gap));
        } else {
            assert_eq!(result.expected_difficulty, limit);
            assert_eq!(result.min_time, DateTime32::from(PREV + standard_gap + 1));
        }

        // Difficulty is constant on each side of the time threshold: checking
        // both endpoints verifies that no advertised timestamp crosses it.
        for time in [result.min_time, result.cur_time, result.max_time] {
            assert_eq!(
                result.expected_difficulty,
                difficulty_at(time),
                "candidate height {candidate_height}, initial gap {gap}, advertised time {time:?}"
            );
        }
    }
}

/// Templates below the Testnet time gate retain the context-free two-hour window.
#[test]
fn template_max_time_respects_network_height_gate() {
    let _init_guard = zebra_test::init();
    let custom_testnet = Parameters::build()
        .with_activation_heights(ConfiguredActivationHeights {
            blossom: Some(1),
            nu7: Some(2),
            ..Default::default()
        })
        .expect("activation heights are valid")
        .with_funding_streams(Vec::new())
        .with_slow_start_interval(Height(0))
        .to_network()
        .expect("configured Testnet parameters are valid");
    let now = DateTime32::from(PREV + 24 * 60 * 60);

    for (network, candidate_height, enforced) in [
        (custom_testnet, Height(100), false),
        (
            Network::new_default_testnet(),
            (TESTNET_MAX_TIME_START_HEIGHT - 1).unwrap(),
            false,
        ),
        (
            Network::new_default_testnet(),
            TESTNET_MAX_TIME_START_HEIGHT,
            true,
        ),
        (Network::Mainnet, Height(2_000_000), true),
        (Network::new_regtest(Default::default()), Height(100), false),
    ] {
        let context = template_block_context(&network, PREV);
        let result = difficulty_time_and_history_tree(
            context,
            (candidate_height - 1).unwrap(),
            Hash([0; 32]),
            &network,
            Arc::new(HistoryTree::default()),
            zebra_chain::value_balance::ValueBalance::zero(),
            now,
        )
        .expect("the template has a valid timestamp range");

        if enforced {
            let median = PREV - u32::try_from(POW_MEDIAN_BLOCK_SPAN / 2).unwrap() * 75;
            assert_eq!(
                result.max_time,
                DateTime32::from(median + BLOCK_MAX_TIME_SINCE_MEDIAN),
            );
        } else {
            assert_eq!(
                result.max_time,
                now.checked_add(Duration32::from_hours(2)).unwrap(),
                "candidate height {candidate_height:?}",
            );
        }
        assert!(result.min_time <= result.cur_time);
        assert!(result.cur_time <= result.max_time);
        if network.is_regtest() {
            assert_eq!(result.cur_time, result.min_time);
        }
    }
}

/// Future median times must not move the independent local-clock upper bound.
#[test]
fn template_times_respect_local_clock_bound() {
    let _init_guard = zebra_test::init();
    let now = DateTime32::from(PREV);
    let max_time = now.checked_add(Duration32::from_hours(2)).unwrap();
    let median_offset = u32::try_from(POW_MEDIAN_BLOCK_SPAN / 2).unwrap() * 75;
    let mut header = *zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into::<Block>()
        .expect("block fixture must deserialize")
        .header;

    for (network, candidate_height) in [
        (Network::Mainnet, Height(2_000_000)),
        (Network::new_default_testnet(), Height(100)),
        (Network::new_regtest(Default::default()), Height(100)),
    ] {
        for future_median_seconds in [60 * 60, 2 * 60 * 60 - 1, 2 * 60 * 60] {
            let context =
                template_block_context(&network, PREV + future_median_seconds + median_offset);
            let result = difficulty_time_and_history_tree(
                context,
                (candidate_height - 1).unwrap(),
                Hash([0; 32]),
                &network,
                Arc::new(HistoryTree::default()),
                zebra_chain::value_balance::ValueBalance::zero(),
                now,
            );

            if future_median_seconds == 2 * 60 * 60 {
                assert!(
                    result.is_err(),
                    "no timestamp is valid until the clock advances"
                );
                continue;
            }

            let result = result.expect("there is a timestamp inside the local-clock bound");
            assert_eq!(result.max_time, max_time);
            assert_eq!(
                result.min_time,
                DateTime32::from(PREV + future_median_seconds + 1),
            );
            assert!(result.min_time <= result.cur_time);
            assert!(result.cur_time <= result.max_time);

            for time in [result.min_time, result.cur_time, result.max_time] {
                header.time = time.into();
                header
                    .time_is_valid_at(now.into(), &candidate_height, &Hash([0; 32]))
                    .expect("every advertised timestamp must pass context-free time validation");
            }
        }
    }
}

/// An unrepresentable minimum-difficulty threshold leaves the entire valid range standard.
#[test]
fn template_times_near_timestamp_ceiling_stay_standard_difficulty() {
    let _init_guard = zebra_test::init();
    let network = Network::new_default_testnet();
    let median_offset = u32::try_from(POW_MEDIAN_BLOCK_SPAN / 2).unwrap() * 75;

    // Overflow the parent-plus-gap sum, then isolate overflow of its strict successor.
    for previous_time in [u32::MAX - 100, u32::MAX - GAP] {
        let context = template_block_context(&network, previous_time);
        let difficulty_at = |time: DateTime32| {
            AdjustedDifficulty::new_from_header_time(
                time.into(),
                ACTIVE_HEIGHT,
                &network,
                context.iter().cloned(),
            )
            .expected_difficulty_threshold()
        };
        let now = DateTime32::from(previous_time);
        let standard = difficulty_at(now);
        assert_ne!(standard, network.target_difficulty_limit().to_compact());

        let result = difficulty_time_and_history_tree(
            context.clone(),
            ACTIVE_HEIGHT,
            Hash([0; 32]),
            &network,
            Arc::new(HistoryTree::default()),
            zebra_chain::value_balance::ValueBalance::zero(),
            now,
        )
        .expect("standard-difficulty timestamps remain representable");

        assert_eq!(
            result.min_time,
            DateTime32::from(previous_time - median_offset + 1),
        );
        assert_eq!(result.cur_time, now);
        assert_eq!(result.max_time, DateTime32::from(u32::MAX));
        assert_eq!(result.expected_difficulty, standard);

        for time in [result.min_time, result.cur_time, result.max_time] {
            assert_eq!(
                difficulty_at(time),
                result.expected_difficulty,
                "parent time {previous_time}, advertised time {time:?}",
            );
        }
    }
}

/// `next_difficulty` and `next_difficulty_from_chain` match `get_block_template_chain_info` on
/// Mainnet, skip the wall-clock Testnet minimum-difficulty override, and return `None` on empty
/// state.
#[test]
fn next_difficulty_matches_template_and_skips_testnet_wall_clock_override() {
    use crate::{
        arbitrary::Prepare,
        service::{
            check::difficulty::MAX_POW_ADJUSTMENT_BLOCK_SPAN, finalized_state::FinalizedState,
        },
        tests::{setup::new_state_with_mainnet_genesis, FakeChainHelper},
        Config,
    };
    use zebra_chain::work::difficulty::ParameterDifficulty as _;

    let _init_guard = zebra_test::init();
    let network = Network::Mainnet;

    let empty_state = FinalizedState::new(&Config::ephemeral(), &network)
        .expect("opening an ephemeral database should succeed");
    assert_eq!(
        next_difficulty(None, &empty_state.db, &network).unwrap(),
        None
    );

    let (finalized_state, mut non_finalized_state, _genesis) = new_state_with_mainnet_genesis();
    let db = &finalized_state.db;

    // With 1..=3 non-finalized blocks (< averaging window), `next_difficulty_from_chain` returns
    // `None` and `next_difficulty` matches `get_block_template_chain_info`.
    let base = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into::<Arc<Block>>()
        .unwrap();
    non_finalized_state
        .commit_new_chain(base.clone().prepare(), db)
        .unwrap();

    let mut prev_block = base;
    let mut history: Vec<(CompactDifficulty, DateTime<Utc>)> = vec![
        (
            zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
                .zcash_deserialize_into::<Block>()
                .unwrap()
                .header
                .difficulty_threshold,
            zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
                .zcash_deserialize_into::<Block>()
                .unwrap()
                .header
                .time,
        ),
        (
            prev_block.header.difficulty_threshold,
            prev_block.header.time,
        ),
    ];

    // Uneven block times, faster than the target spacing, so a wrong window changes the result.
    let mut below_limit = 0;
    for height in 2..=48u32 {
        let prev_height = Height(height - 1);
        let spacing = if height % 3 == 0 { 200 } else { 20 };
        let next_time = prev_block.header.time + chrono::Duration::seconds(spacing);
        let expected_difficulty = AdjustedDifficulty::new_from_header_time(
            next_time,
            prev_height,
            &network,
            history.iter().rev().copied(),
        )
        .expected_difficulty_threshold();

        let mut child = prev_block.make_fake_child();
        {
            let header = Arc::make_mut(&mut Arc::make_mut(&mut child).header);
            header.time = next_time;
            header.difficulty_threshold = expected_difficulty;
        }
        history.push((expected_difficulty, next_time));
        non_finalized_state
            .commit_block(child.clone().prepare(), db)
            .unwrap();
        prev_block = child;

        let expected = get_block_template_chain_info(&non_finalized_state, db, &network)
            .unwrap()
            .expected_difficulty;
        assert_eq!(
            next_difficulty(non_finalized_state.best_chain().cloned(), db, &network).unwrap(),
            Some(expected),
            "height {height}: next_difficulty must match get_block_template_chain_info on Mainnet"
        );

        let chain = non_finalized_state.best_chain().unwrap();
        let block_span = pow_adjustment_block_span(&network, Height(height + 1));
        if chain.len() < block_span {
            assert_eq!(next_difficulty_from_chain(chain, &network), None);
        } else {
            assert_eq!(
                next_difficulty_from_chain(chain, &network),
                Some(expected),
                "height {height}: in-memory fast path must match next_difficulty"
            );
            if expected != network.target_difficulty_limit().to_compact() {
                below_limit += 1;
            }
        }
    }

    assert!(
        below_limit > 10,
        "only {below_limit} results were below the limit"
    );

    // On Testnet, `standard_difficulty_threshold()` ignores the wall-clock min-difficulty override
    // (matching `zcashd`'s `GetNetworkDifficulty`), even when candidate time is far after tip.
    let testnet = Network::new_default_testnet();
    let threshold = (testnet.target_difficulty_limit() / 8_u64).to_compact();
    let context: Vec<_> = (0..MAX_POW_ADJUSTMENT_BLOCK_SPAN)
        .map(|index| {
            let time = DateTime32::from(PREV - u32::try_from(index).unwrap() * 75);
            (threshold, time.into())
        })
        .collect();
    let stale_candidate_time = DateTime32::from(PREV + GAP + 100);
    let testnet_adj = AdjustedDifficulty::new_from_header_time(
        stale_candidate_time.into(),
        ACTIVE_HEIGHT,
        &testnet,
        context.clone(),
    );
    assert_eq!(
        testnet_adj.expected_difficulty_threshold(),
        testnet.target_difficulty_limit().to_compact(),
        "template calculation applies Testnet min-difficulty rule when time gap > threshold"
    );
    assert_ne!(
        testnet_adj.standard_difficulty_threshold(),
        testnet.target_difficulty_limit().to_compact(),
        "standard_difficulty_threshold must not apply Testnet min-difficulty override"
    );

    // On Regtest, `standard_difficulty_threshold()` returns powLimit.
    let regtest = Network::new_regtest(Default::default());
    let regtest_adj = AdjustedDifficulty::new_from_header_time(
        DateTime32::from(PREV).into(),
        Height(100),
        &regtest,
        context,
    );
    assert_eq!(
        regtest_adj.standard_difficulty_threshold(),
        regtest.target_difficulty_limit().to_compact()
    );
}

/// With only genesis committed, `next_difficulty` matches the `ChainInfo` difficulty that the
/// info RPCs previously reported on Mainnet.
#[test]
fn next_difficulty_genesis_only_matches_chain_info() {
    use crate::tests::setup::new_state_with_mainnet_genesis;

    let _init_guard = zebra_test::init();
    let network = Network::Mainnet;
    let (finalized_state, non_finalized_state, _genesis) = new_state_with_mainnet_genesis();
    let db = &finalized_state.db;

    let chain_info_difficulty = get_block_template_chain_info(&non_finalized_state, db, &network)
        .unwrap()
        .expected_difficulty;

    assert_eq!(
        next_difficulty(None, db, &network).unwrap(),
        Some(chain_info_difficulty)
    );
}

/// `next_difficulty` returns an error instead of retargeting a partial window, or reporting an
/// empty state, when headers in the window are missing for a known tip.
#[test]
fn next_difficulty_rejects_incomplete_header_window() {
    use crate::{
        tests::setup::new_state_with_mainnet_genesis, CheckpointVerifiedBlock, DiskWriteBatch,
        WriteDisk,
    };

    let _init_guard = zebra_test::init();
    let network = Network::Mainnet;
    let (mut finalized_state, _non_finalized_state, _genesis) = new_state_with_mainnet_genesis();
    let block_1 = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into::<Arc<Block>>()
        .unwrap();
    finalized_state
        .commit_finalized_direct(CheckpointVerifiedBlock::from(block_1).into(), None, "test")
        .unwrap();
    let db = &finalized_state.db;
    assert!(next_difficulty(None, db, &network).unwrap().is_some());

    let delete_header = |height: Height| {
        let mut batch = DiskWriteBatch::new();
        batch.zs_delete(&db.cf_handle("block_header_by_height").unwrap(), height);
        db.write_batch(batch).unwrap();
    };

    // A missing ancestor header shortens the window.
    delete_header(Height(0));
    assert!(next_difficulty(None, db, &network).is_err());

    // A missing tip header empties the window.
    delete_header(Height(1));
    assert!(next_difficulty(None, db, &network).is_err());
}

/// Header difficulties and times for template calculation, newest first.
fn template_block_context(
    network: &Network,
    previous_time: u32,
) -> Vec<(CompactDifficulty, DateTime<Utc>)> {
    let threshold = (network.target_difficulty_limit() / 8_u64).to_compact();
    (0..MAX_POW_ADJUSTMENT_BLOCK_SPAN)
        .map(|index| {
            let time = DateTime32::from(previous_time - u32::try_from(index).unwrap() * 75);
            (threshold, time.into())
        })
        .collect()
}

/// The commitments of a child of the finalized tip are checked against that tip's history tree,
/// and a parent that the state doesn't have is never mixed up with it.
#[test]
fn parent_block_commitments_are_checked_against_the_parent() {
    use zebra_chain::{
        block::{
            genesis::regtest_genesis_block, merkle::AuthDataRoot,
            ChainHistoryBlockTxAuthCommitmentHash, CHAIN_HISTORY_ACTIVATION_RESERVED,
        },
        parameters::testnet::ConfiguredActivationHeights,
        serialization::BytesInDisplayOrder,
    };

    use crate::{
        service::{
            finalized_state::FinalizedState, non_finalized_state::NonFinalizedState,
            read::difficulty::check_parent_block_commitments,
        },
        BlockCommitments, CheckpointVerifiedBlock, Config,
    };

    let _init_guard = zebra_test::init();

    let genesis = regtest_genesis_block();
    let auth_data_root = genesis.auth_data_root();
    let other_root: AuthDataRoot =
        std::iter::empty::<zebra_chain::transaction::AuthDigest>().collect();

    // The header of a block 1 with the authorizing data of the genesis block.
    let mut header = *genesis.header;
    header.previous_block_hash = genesis.hash();
    header.commitment_bytes = ChainHistoryBlockTxAuthCommitmentHash::from_commitments(
        &CHAIN_HISTORY_ACTIVATION_RESERVED.into(),
        &auth_data_root,
    )
    .bytes_in_serialized_order()
    .into();
    let mut orphan = header;
    orphan.previous_block_hash = block::Hash([1; 32]);

    for nu5 in [1, 10] {
        let network = Network::new_regtest(
            ConfiguredActivationHeights {
                nu5: Some(nu5),
                ..Default::default()
            }
            .into(),
        );
        let mut state = FinalizedState::new_with_debug(&Config::ephemeral(), &network, true, false)
            .expect("opening an ephemeral database should succeed");
        state
            .commit_finalized_direct(
                CheckpointVerifiedBlock::from(genesis.clone()).into(),
                None,
                "commitment test",
            )
            .expect("the genesis block is valid");
        let non_finalized_state = NonFinalizedState::new(&network);

        for (header, height, root, expected) in [
            (&header, 1, auth_data_root, BlockCommitments::Valid),
            (&header, 1, other_root, BlockCommitments::Mismatch),
            (&header, 2, auth_data_root, BlockCommitments::ParentUnknown),
            (&orphan, 1, auth_data_root, BlockCommitments::ParentUnknown),
        ] {
            let expected = if nu5 == 1 {
                expected
            } else {
                BlockCommitments::BeforeNu5
            };
            assert_eq!(
                check_parent_block_commitments(
                    &non_finalized_state,
                    &state.db,
                    &network,
                    header,
                    Height(height),
                    root,
                ),
                Ok(expected),
                "NU5 at {nu5}, height {height}"
            );
        }
    }
}
