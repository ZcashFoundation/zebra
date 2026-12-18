//! Tests of single steps of the body pipeline.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use zebra_chain::{
    block::{self, Block, Height},
    serialization::ZcashDeserializeInto,
};

use super::super::{
    Answer, Attempt, Bound, Checked, Pipeline, Place, Rules, Step, Unit, WaitingFor, MEMORY_FACTOR,
    NO_COMMIT, NO_PROGRESS, RETRY,
};

/// A sender of bodies.
type Sender = u8;

const BULK: Rules = Rules {
    careful: false,
    window: 1_000 * MEMORY_FACTOR,
    out_blocks: 100,
    out_bytes: 100_000,
    open_calls: 10,
};

const CAREFUL: Rules = Rules {
    careful: true,
    out_blocks: 1,
    ..BULK
};

/// Blocks at the heights from 1 to `count`, with different hashes. The pipeline doesn't look at
/// anything else.
fn blocks(count: u32, fork: u8) -> Vec<Arc<Block>> {
    let template: Block = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into()
        .expect("the test block deserializes");

    (1..=count)
        .map(|height| {
            let mut block = template.clone();
            let header = Arc::make_mut(&mut block.header);
            header.nonce[0] = fork;
            header.nonce[1..5].copy_from_slice(&height.to_le_bytes());
            Arc::new(block)
        })
        .collect()
}

fn hashes(blocks: &[Arc<Block>]) -> Vec<block::Hash> {
    blocks.iter().map(|block| block.hash()).collect()
}

/// A pipeline whose line is `blocks` from height 1, where the lowest range ends at `range_end`.
fn pipeline(rules: Rules, blocks: &[Arc<Block>], range_end: u32, now: Instant) -> Pipeline<Sender> {
    let mut pipeline = Pipeline::new(rules, now);
    pipeline.line(Height(1), hashes(blocks), Height(range_end), now);
    pipeline
}

/// The units that `steps` ask for, as the heights of their first and last blocks.
fn asked_for(steps: &[Step<Sender>]) -> Vec<(u32, u32)> {
    steps
        .iter()
        .filter_map(|step| match step {
            Step::Fetch { unit, .. } => Some((
                unit.first.0,
                unit.first.0 + u32::try_from(unit.hashes.len()).expect("units are short") - 1,
            )),
            _ => None,
        })
        .collect()
}

/// The attempts that `steps` hand down.
fn handed_down(steps: &[Step<Sender>]) -> Vec<Attempt> {
    steps
        .iter()
        .filter_map(|step| match step {
            Step::HandDown { attempt, .. } => Some(*attempt),
            _ => None,
        })
        .collect()
}

fn heights(attempts: &[Attempt]) -> Vec<u32> {
    attempts.iter().map(|attempt| attempt.height.0).collect()
}

/// The bodies of `blocks` at `heights`, with a wire size of `wire_bytes` each.
fn bound(
    blocks: &[Arc<Block>],
    heights: std::ops::RangeInclusive<u32>,
    wire_bytes: u64,
) -> (Unit, Vec<Bound<Sender>>) {
    let first = Height(*heights.start());
    let bound: Vec<_> = heights
        .map(|height| Bound {
            height: Height(height),
            block: blocks[height as usize - 1].clone(),
            wire_bytes,
            from: Some(1),
        })
        .collect();
    let unit = Unit {
        first,
        hashes: bound.iter().map(|bound| bound.block.hash()).collect(),
    };

    (unit, bound)
}

/// Delivers the bodies of `blocks` at `heights`.
fn deliver(
    pipeline: &mut Pipeline<Sender>,
    blocks: &[Arc<Block>],
    heights: std::ops::RangeInclusive<u32>,
    wire_bytes: u64,
    now: Instant,
) {
    let (unit, bound) = bound(blocks, heights, wire_bytes);
    pipeline.fetched(unit, bound, None, Some(1), now);
}

#[test]
fn units_stop_at_the_end_of_the_lowest_range() {
    let _init_guard = zebra_test::init();

    let now = Instant::now();
    let blocks = blocks(12, 0);
    let mut pipeline = pipeline(BULK, &blocks, 6, now);
    pipeline.set_call_size(4);

    // Before the first body arrives, every body can be as large as the largest block, so there is
    // no room above the lowest range.
    assert_eq!(asked_for(&pipeline.steps(now)), [(1, 4), (5, 6)]);
    assert_eq!(
        asked_for(&pipeline.steps(now)),
        [],
        "a step is returned once"
    );

    deliver(&mut pipeline, &blocks, 1..=4, 100, now);
    assert_eq!(asked_for(&pipeline.steps(now)), [(7, 10), (11, 12)]);
}

/// Nothing more is asked for above the lowest range while the window is full, also when bodies were
/// larger than the ones before them.
#[test]
fn larger_bodies_fill_the_window() {
    let _init_guard = zebra_test::init();

    let now = Instant::now();
    let blocks = blocks(20, 0);
    let mut pipeline = pipeline(BULK, &blocks, 2, now);
    pipeline.set_call_size(10);
    pipeline.steps(now);
    deliver(&mut pipeline, &blocks, 1..=2, 100, now);
    assert_eq!(asked_for(&pipeline.steps(now)), [(3, 12)]);

    // Each body is four times as large as expected.
    deliver(&mut pipeline, &blocks, 3..=12, 400, now);
    assert_eq!(asked_for(&pipeline.steps(now)), []);

    // Three bodies of that size fit in the window, so two leave room for one more.
    let held = blocks[..10]
        .iter()
        .zip(1..)
        .map(|(block, height)| (Height(height), block.hash()))
        .collect::<Vec<_>>();
    pipeline.best_chain(Height(10), &held, now);
    pipeline.line(Height(11), hashes(&blocks[10..]), Height(11), now);
    assert_eq!(asked_for(&pipeline.steps(now)), [(13, 13)]);
}

/// A block can be committed while the line is read. Then the line still has it, but it isn't asked
/// for again. If the state still doesn't have it later, it is.
#[test]
fn a_line_that_was_read_before_a_commit_does_not_bring_the_block_back() {
    let _init_guard = zebra_test::init();

    let now = Instant::now();
    let blocks = blocks(3, 0);
    let mut pipeline = pipeline(BULK, &blocks, 3, now);
    pipeline.steps(now);
    deliver(&mut pipeline, &blocks, 1..=1, 100, now);
    let attempts = handed_down(&pipeline.steps(now));
    pipeline.answered(attempts[0], Answer::Committed, now);

    pipeline.line(Height(1), hashes(&blocks), Height(3), now);
    assert_eq!(asked_for(&pipeline.steps(now)), []);
    assert_eq!(pipeline.place(Height(1)), None);
    assert_eq!(pipeline.place(Height(2)), Some(Place::AskedFor));

    let later = now + RETRY;
    pipeline.line(Height(1), hashes(&blocks), Height(3), later);
    assert!(asked_for(&pipeline.steps(later)).contains(&(1, 1)));
}

/// A new line keeps the blocks that are on both lines, and drops the other ones.
#[test]
fn a_fork_replaces_the_blocks_above_it() {
    let _init_guard = zebra_test::init();

    let now = Instant::now();
    let old = blocks(4, 0);
    let mut new = blocks(5, 1);
    new[..2].clone_from_slice(&old[..2]);
    let mut pipeline = pipeline(CAREFUL, &old, 1, now);
    pipeline.steps(now);
    deliver(&mut pipeline, &old, 1..=4, 100, now);

    pipeline.line(Height(1), hashes(&new), Height(1), now);
    assert_eq!(pipeline.place(Height(2)), Some(Place::Held));
    let steps = pipeline.steps(now);
    assert_eq!(asked_for(&steps), [(3, 3), (4, 4), (5, 5)]);
}

/// The answer of a block below a failed one can come after the failure. That isn't the failed block
/// committing, so the lowest block still goes down again every 5 seconds.
#[test]
fn a_late_answer_does_not_end_the_recovery_from_a_failed_commit() {
    let _init_guard = zebra_test::init();

    let mut now = Instant::now();
    let blocks = blocks(4, 0);
    let mut pipeline = pipeline(BULK, &blocks, 4, now);
    pipeline.steps(now);
    deliver(&mut pipeline, &blocks, 1..=4, 100, now);
    let attempts = handed_down(&pipeline.steps(now));
    assert_eq!(heights(&attempts), [1, 2, 3, 4]);

    pipeline.answered(attempts[1], Answer::WrongAuthData, now);
    pipeline.answered(attempts[0], Answer::Committed, now);
    let steps = pipeline.steps(now);
    assert!(matches!(steps[0], Step::Blame { from: 1 }));
    assert_eq!(asked_for(&steps), [(2, 2)]);
    deliver(&mut pipeline, &blocks, 2..=2, 100, now);
    assert_eq!(heights(&handed_down(&pipeline.steps(now))), [2]);

    for _ in 0..3 {
        assert_eq!(pipeline.next_deadline(), Some(now + RETRY));
        now += RETRY;
        let attempts = handed_down(&pipeline.steps(now));
        assert_eq!(heights(&attempts), [2]);
    }

    pipeline.best_chain(Height(2), &[(Height(2), blocks[1].hash())], now);
    now += RETRY;
    assert!(handed_down(&pipeline.steps(now)).is_empty());
}

/// Every answer but "committed" only counts for the latest attempt.
#[test]
fn old_attempts_only_count_when_they_commit() {
    let _init_guard = zebra_test::init();

    let now = Instant::now();
    let blocks = blocks(1, 0);
    let mut pipeline = pipeline(BULK, &blocks, 1, now);
    pipeline.steps(now);
    deliver(&mut pipeline, &blocks, 1..=1, 100, now);
    let first = handed_down(&pipeline.steps(now))[0];

    let later = now + NO_PROGRESS;
    let second = handed_down(&pipeline.steps(later))[0];
    assert_ne!(first.number, second.number);

    for answer in [
        Answer::Duplicate,
        Answer::WrongAuthData,
        Answer::Rejected,
        Answer::Failed,
    ] {
        pipeline.answered(first, answer, later);
        assert_eq!(pipeline.place(Height(1)), Some(Place::WithTheVerifier));
    }
    pipeline.answered(first, Answer::Committed, later);
    assert_eq!(pipeline.place(Height(1)), None);
}

/// Below the last checkpoint, nothing that the verifier says can reject a header.
#[test]
fn the_bulk_rules_never_reject_a_header() {
    let _init_guard = zebra_test::init();

    let mut now = Instant::now();
    let blocks = blocks(1, 0);
    let mut pipeline = pipeline(BULK, &blocks, 1, now);

    for _ in 0..4 {
        assert_eq!(asked_for(&pipeline.steps(now)), [(1, 1)]);
        deliver(&mut pipeline, &blocks, 1..=1, 100, now);
        let attempts = handed_down(&pipeline.steps(now));
        pipeline.answered(attempts[0], Answer::Rejected, now);

        let steps = pipeline.steps(now);
        assert!(steps.is_empty(), "the block is asked for later: {steps:?}");
        now += RETRY;
    }
}

/// A block that was checked is rejected once, then handed down again. The second time, its header
/// is rejected.
#[test]
fn the_careful_rules_reject_a_header_after_two_rejections() {
    let _init_guard = zebra_test::init();

    let now = Instant::now();
    let blocks = blocks(2, 0);
    let mut pipeline = pipeline(CAREFUL, &blocks, 1, now);
    pipeline.steps(now);
    deliver(&mut pipeline, &blocks, 1..=2, 100, now);

    let steps = pipeline.steps(now);
    assert!(matches!(
        &steps[..],
        [Step::Check { bound }] if bound.height == Height(1)
    ));
    pipeline.checked(Height(1), Checked::Valid, now);

    for attempt in 1..=2 {
        let attempts = handed_down(&pipeline.steps(now));
        assert_eq!(heights(&attempts), [1], "attempt {attempt}");
        pipeline.answered(attempts[0], Answer::Rejected, now);
    }
    let steps = pipeline.steps(now);
    assert!(
        matches!(
            &steps[..],
            [Step::RejectHeader { hash }, Step::ReadLine] if *hash == blocks[0].hash()
        ),
        "{steps:?}"
    );
}

/// Before NU5, a body that matches its header is all that the header commits to. So its header is
/// rejected after two rejections, like the header of a block whose commitments were checked.
#[test]
fn the_careful_rules_reject_a_header_before_nu5() {
    let _init_guard = zebra_test::init();

    let now = Instant::now();
    let blocks = blocks(1, 0);
    let mut pipeline = pipeline(CAREFUL, &blocks, 1, now);
    pipeline.steps(now);
    deliver(&mut pipeline, &blocks, 1..=1, 100, now);
    pipeline.steps(now);
    pipeline.checked(Height(1), Checked::BeforeNu5, now);

    for attempt in 1..=2 {
        let attempts = handed_down(&pipeline.steps(now));
        assert_eq!(heights(&attempts), [1], "attempt {attempt}");
        pipeline.answered(attempts[0], Answer::Rejected, now);
    }
    let steps = pipeline.steps(now);
    assert!(
        matches!(
            &steps[..],
            [Step::RejectHeader { hash }, Step::ReadLine] if *hash == blocks[0].hash()
        ),
        "{steps:?}"
    );
}

/// A header that commits to another height than its place on the header chain is rejected at
/// once: no copy of its block is valid there. Below the last checkpoint that can't happen, and
/// nothing is rejected.
#[test]
fn a_header_that_commits_to_another_height_is_rejected() {
    let _init_guard = zebra_test::init();

    let now = Instant::now();
    let blocks = blocks(2, 0);
    for (rules, is_rejected) in [(CAREFUL, true), (BULK, false)] {
        let mut pipeline = pipeline(rules, &blocks, 2, now);
        let asked = pipeline.steps(now);
        let Some(Step::Fetch { unit, .. }) = asked.first() else {
            panic!("the blocks are asked for: {asked:?}");
        };
        pipeline.fetched(unit.clone(), Vec::new(), Some(1), Some(1), now);
        pipeline.wrong_height(Height(1), blocks[0].hash(), now);
        // A block that is not on the line changes nothing.
        pipeline.wrong_height(Height(1), blocks[1].hash(), now);

        let rejected: Vec<_> = pipeline
            .steps(now)
            .into_iter()
            .filter_map(|step| match step {
                Step::RejectHeader { hash } => Some(hash),
                _ => None,
            })
            .collect();
        let expected = if is_rejected {
            vec![blocks[0].hash()]
        } else {
            Vec::new()
        };
        assert_eq!(rejected, expected, "careful: {}", rules.careful);
    }
}

/// A call for the lowest missing block that takes too long isn't made again: the block is asked for
/// alone, every 5 seconds. If a call fails, its blocks are asked for one by one.
#[test]
fn the_lowest_missing_block_is_asked_for_again_alone() {
    let _init_guard = zebra_test::init();

    let mut now = Instant::now();
    let blocks = blocks(8, 0);
    let mut pipeline = pipeline(BULK, &blocks, 8, now);
    pipeline.set_call_size(4);
    assert_eq!(asked_for(&pipeline.steps(now)), [(1, 4), (5, 8)]);

    for _ in 0..2 {
        now += RETRY;
        assert_eq!(asked_for(&pipeline.steps(now)), [(1, 1)]);
    }

    // The call for several blocks fails, while calls for its lowest block are open. Its other
    // blocks are asked for one by one, and the lowest block again when that is due.
    let (unit, _) = bound(&blocks, 1..=4, 100);
    pipeline.fetched(unit, Vec::new(), None, Some(2), now);
    let steps = pipeline.steps(now);
    assert_eq!(asked_for(&steps), [(2, 2), (3, 3), (4, 4)]);
    assert!(matches!(&steps[0], Step::Fetch { avoid, .. } if *avoid == [2]));
    now += RETRY;
    assert_eq!(asked_for(&pipeline.steps(now)), [(1, 1)]);

    // The blocks above them were asked for long enough ago when they are the lowest ones.
    for height in 1..=4 {
        deliver(&mut pipeline, &blocks, height..=height, 100, now);
    }
    assert_eq!(asked_for(&pipeline.steps(now)), [(5, 5)]);
}

/// Above the lowest range, the calls for the lowest missing block count as one open call. So the
/// block isn't asked for again while the other open calls are at the limit, and a call for a block
/// that has arrived from another call is one of them until it ends.
#[test]
fn a_block_above_the_lowest_range_is_asked_for_again_within_the_limit() {
    let _init_guard = zebra_test::init();

    let mut now = Instant::now();
    let blocks = blocks(5, 0);
    let rules = Rules {
        open_calls: 1,
        ..BULK
    };
    let mut pipeline = pipeline(rules, &blocks, 1, now);
    pipeline.set_call_size(2);
    assert_eq!(asked_for(&pipeline.steps(now)), [(1, 1)]);
    deliver(&mut pipeline, &blocks, 1..=1, 100, now);
    assert_eq!(asked_for(&pipeline.steps(now)), [(2, 3)]);

    for _ in 0..2 {
        now += RETRY;
        assert_eq!(asked_for(&pipeline.steps(now)), [(2, 2)]);
    }

    // One of the two calls for block 2 alone delivers it. Block 3 was asked for long enough ago,
    // but the other call is still open.
    deliver(&mut pipeline, &blocks, 2..=2, 100, now);
    assert_eq!(asked_for(&pipeline.steps(now)), []);

    let (unit, _) = bound(&blocks, 2..=2, 100);
    pipeline.fetched(unit, Vec::new(), None, Some(2), now);
    assert_eq!(asked_for(&pipeline.steps(now)), [(3, 3)]);
}

/// Only the last block that left the line is the pipeline's own progress. A best chain tip at a
/// block that left before it means that the best chain has moved back, so the engine reads the
/// line again.
#[test]
fn only_the_last_committed_block_is_the_pipelines_own_progress() {
    let _init_guard = zebra_test::init();

    let now = Instant::now();
    let blocks = blocks(3, 0);
    let mut pipeline = pipeline(BULK, &blocks, 3, now);
    let tip = |height: u32| (Height(height), blocks[height as usize - 1].hash());
    assert!(!pipeline.left_last(tip(1).0, tip(1).1));

    pipeline.steps(now);
    deliver(&mut pipeline, &blocks, 1..=3, 100, now);
    for attempt in handed_down(&pipeline.steps(now)) {
        pipeline.answered(attempt, Answer::Committed, now);
    }
    pipeline.steps(now);

    assert!(pipeline.left_last(tip(3).0, tip(3).1));
    for height in 1..=2 {
        assert!(
            !pipeline.left_last(tip(height).0, tip(height).1),
            "the best chain is back at block {height}"
        );
    }
    assert_eq!(pipeline.line_up_to(tip(2).0, tip(2).1), []);
}

#[test]
fn a_stalled_round_starts_again_and_the_operator_is_told() {
    let _init_guard = zebra_test::init();

    let start = Instant::now();
    let blocks = blocks(3, 0);
    let mut pipeline = pipeline(BULK, &blocks, 3, start);
    pipeline.steps(start);
    deliver(&mut pipeline, &blocks, 3..=3, 100, start);

    let mut restarts = 0;
    let mut told = Vec::new();
    while let Some(now) = pipeline
        .next_deadline()
        .filter(|deadline| *deadline <= start + NO_COMMIT)
    {
        for step in pipeline.steps(now) {
            match step {
                Step::RestartRound => {
                    restarts += 1;
                    assert_eq!(now, start + NO_PROGRESS);
                    assert_eq!(pipeline.place(Height(3)), Some(Place::Held));
                    assert_eq!(pipeline.place(Height(1)), Some(Place::OnTheLine));

                    pipeline.line(Height(1), hashes(&blocks), Height(3), now);
                    assert_eq!(asked_for(&pipeline.steps(now)), [(1, 1), (2, 2)]);
                }
                Step::TellOperator { waiting_for, since } => told.push((waiting_for, since)),
                Step::Fetch { unit, .. } => assert_ne!(unit.first, Height(3)),
                step => panic!("unexpected step: {step:?}"),
            }
        }
    }
    assert_eq!(restarts, 1);
    assert_eq!(told, [(WaitingFor::Peers, NO_COMMIT)]);
}

/// Whatever the events are, the next deadline is always in the future. Otherwise the engine would
/// use all of a CPU core.
#[test]
fn the_next_deadline_is_in_the_future() {
    let _init_guard = zebra_test::init();

    let mut now = Instant::now();
    for rules in [BULK, CAREFUL] {
        for answer in [
            Answer::Committed,
            Answer::Duplicate,
            Answer::WrongAuthData,
            Answer::Rejected,
            Answer::Failed,
        ] {
            let blocks = blocks(5, 0);
            let mut pipeline = pipeline(rules, &blocks, 2, now);

            for round in 0..200_u32 {
                for step in pipeline.steps(now) {
                    match step {
                        Step::Fetch { unit, .. } => {
                            let first = unit.first.0;
                            let last = first + u32::try_from(unit.hashes.len()).expect("short") - 1;
                            if round % 3 != 0 {
                                deliver(&mut pipeline, &blocks, first..=last, 100, now);
                            }
                        }
                        Step::Check { bound } => {
                            let answer = if round % 2 == 0 {
                                Checked::Valid
                            } else {
                                Checked::ParentUnknown
                            };
                            pipeline.checked(bound.height, answer, now);
                        }
                        Step::HandDown { attempt, .. } if round % 4 != 0 => {
                            pipeline.answered(attempt, answer, now)
                        }
                        Step::AskState { height, hash } => {
                            pipeline.state_answered(height, hash, round % 5 == 0, now)
                        }
                        _ => {}
                    }
                }

                if let Some(deadline) = pipeline.next_deadline() {
                    assert!(deadline > now, "{rules:?} {answer:?} {round}");
                    now += Duration::from_millis(1).max((deadline - now) / 2);
                }
            }
        }
    }
}

/// The answer of a check doesn't count for the block that replaced the checked one on the line.
#[test]
fn an_answer_for_another_block_is_not_used() {
    let _init_guard = zebra_test::init();

    let now = Instant::now();
    let old = blocks(1, 0);
    let new = blocks(1, 1);
    let mut pipeline = pipeline(CAREFUL, &old, 1, now);
    pipeline.steps(now);
    deliver(&mut pipeline, &old, 1..=1, 100, now);
    assert!(matches!(&pipeline.steps(now)[..], [Step::Check { .. }]));

    pipeline.line(Height(1), hashes(&new), Height(1), now);
    pipeline.steps(now);
    deliver(&mut pipeline, &new, 1..=1, 100, now);
    let steps = pipeline.steps(now);
    assert!(steps.is_empty(), "one check runs at a time: {steps:?}");

    pipeline.checked(Height(1), Checked::Valid, now);
    let steps = pipeline.steps(now);
    assert!(
        matches!(&steps[..], [Step::Check { bound }] if bound.block.hash() == new[0].hash()),
        "{steps:?}"
    );
    pipeline.checked(Height(1), Checked::Valid, now);
    assert_eq!(heights(&handed_down(&pipeline.steps(now))), [1]);
}

/// A line can end below the header chain. When all of it is committed, it is read again.
#[test]
fn a_line_that_is_used_up_is_read_again() {
    let _init_guard = zebra_test::init();

    let now = Instant::now();
    let blocks = blocks(2, 0);
    for rules in [BULK, CAREFUL] {
        let mut pipeline = pipeline(rules, &blocks, 2, now);
        let held: Vec<_> = hashes(&blocks).into_iter().zip(1..).collect();

        pipeline.best_chain(Height(1), &[(Height(1), held[0].0)], now);
        assert!(!pipeline
            .steps(now)
            .iter()
            .any(|step| matches!(step, Step::ReadLine)));
        pipeline.best_chain(Height(2), &[(Height(2), held[1].0)], now);
        assert!(pipeline
            .steps(now)
            .iter()
            .any(|step| matches!(step, Step::ReadLine)));

        // The header chain has nothing more.
        pipeline.line(Height(3), Vec::new(), Height(3), now);
        assert!(pipeline.steps(now).is_empty());
    }
}
