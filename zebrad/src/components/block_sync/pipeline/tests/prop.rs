//! The property test of the pipeline: random orders of its events, with a clock
//! that the test controls.
//!
//! Each case runs the pipeline in a simulated engine (see [`super::sim`]) through a
//! random list of things that can happen: calls that end with all, part, nothing or a
//! wrong body, verifier answers in any order or never, other copies of blocks that
//! commit, fail or never end, more headers, and jumps of
//! the clock that restart the round. After every event the simulation checks the
//! pipeline's rules. Then every call and answer arrives, and the state must reach the
//! end of the line.
//!
//! A failure prints what happened, event by event, as well as the list of actions.

use std::{cell::RefCell, env};

use proptest::{
    prelude::*,
    test_runner::{Config, TestCaseError, TestRunner},
};

use super::sim::{Action, CopyEnd, Coverage, How, Params, Sim, TimeStep};

/// The number of cases each test runs, unless `PROPTEST_CASES` says otherwise.
///
/// Below this number the test does not require every kind of event to have happened.
const DEFAULT_CASES: u32 = 256;

fn cases() -> u32 {
    env::var("PROPTEST_CASES")
        .ok()
        .and_then(|cases| cases.parse().ok())
        .unwrap_or(DEFAULT_CASES)
}

fn how() -> impl Strategy<Value = How> {
    prop_oneof![
        10 => Just(How::Full),
        3 => any::<bool>().prop_map(|named| How::Nothing { named }),
        3 => any::<u8>().prop_map(|keep| How::Short { keep }),
        2 => any::<u8>().prop_map(|at| How::WrongBody { at }),
        2 => any::<u8>().prop_map(|at| How::Tamper { at }),
    ]
}

fn copy_end() -> impl Strategy<Value = CopyEnd> {
    prop_oneof![
        Just(CopyEnd::Commits),
        Just(CopyEnd::Fails),
        Just(CopyEnd::Never),
    ]
}

fn action() -> impl Strategy<Value = Action> {
    prop_oneof![
        30 => (any::<u8>(), how()).prop_map(|(pick, how)| Action::EndCall { pick, how }),
        30 => any::<u8>().prop_map(|pick| Action::Deliver { pick }),
        6 => (0u16..3000).prop_map(|ms| Action::Advance(TimeStep::Millis(ms))),
        3 => Just(Action::Advance(TimeStep::Retry)),
        1 => Just(Action::Advance(TimeStep::Stall)),
        4 => Just(Action::JumpToDeadline),
        2 => any::<u8>().prop_map(|pick| Action::LoseAnswer { pick }),
        2 => any::<u8>().prop_map(|pick| Action::VerifierDrops { pick }),
        4 => any::<u8>().prop_map(|by| Action::ExtendHeaders { by }),
        2 => Just(Action::ReadLine),
        3 => (any::<u8>(), copy_end()).prop_map(|(ahead, end)| Action::OtherCopy { ahead, end }),
        3 => any::<u8>().prop_map(|pick| Action::ResolveCopy { pick }),
        1 => any::<u8>().prop_map(Action::SetCallSize),
    ]
}

fn params(careful: bool) -> impl Strategy<Value = Params> {
    let len = if careful { 3u32..=30 } else { 10u32..=120 };
    (
        len,
        0.0f64..=1.0,
        2u32..=40,
        1u32..=4,
        1u64..=12,
        1u32..=6,
        1u64..=8,
        1u32..=4,
        any::<u64>(),
    )
        .prop_map(
            move |(
                len,
                headers,
                checkpoint_every,
                call_size,
                window_mb,
                out_blocks,
                out_mb,
                open_calls,
                size_seed,
            )| Params {
                careful,
                len,
                headers_at_start: ((f64::from(len) * headers) as u32).max(1),
                checkpoint_every,
                call_size,
                window: window_mb * 1_000_000,
                out_blocks: if careful { 1 } else { out_blocks },
                out_bytes: out_mb * 1_000_000,
                open_calls,
                size_seed,
            },
        )
}

fn run(careful: bool) {
    let _init_guard = zebra_test::init();
    let cases = cases();
    let mut runner = TestRunner::new(Config {
        cases,
        failure_persistence: None,
        ..Config::default()
    });
    let coverage = RefCell::new(Coverage::default());
    let strategy = (params(careful), prop::collection::vec(action(), 0..250));
    let result = runner.run(&strategy, |(params, actions)| {
        let mut sim = Sim::new(params);
        let result = sim.run(&actions);
        coverage.borrow_mut().add(&sim.coverage);
        result.map_err(TestCaseError::fail)
    });
    if let Err(error) = result {
        panic!("{error}");
    }

    let coverage = coverage.into_inner();
    if cases >= DEFAULT_CASES {
        let missing = coverage.missing(careful);
        assert!(
            missing.is_empty(),
            "the generated cases never had: {}\n{coverage:#?}",
            missing.join("; ")
        );
    }
}

/// Under the bulk rules, every generated order of events keeps the pipeline's rules,
/// and the state reaches the end of the line once every call is answered.
#[test]
fn bulk_rules_keep_every_rule_and_finish() {
    run(false);
}

/// The same under the careful rules: one block with the verifier at a time.
#[test]
fn careful_rules_keep_every_rule_and_finish() {
    run(true);
}
