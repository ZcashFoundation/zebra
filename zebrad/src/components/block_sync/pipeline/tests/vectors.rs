//! One test for each rule that keeps the pipeline moving when a call, an answer or a
//! commit goes wrong.
//!
//! Each test plays the engine by hand: it gives the pipeline the line, ends the calls
//! it asks for, answers for the verifier and the state, and moves the clock.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use zebra_chain::block::{self, Height};

use super::{
    super::{Answer, Attempt, Bound, Checked, Pipeline, Place, Rules, Step, Unit, WaitingFor},
    chain::Chain,
    sim::{describe, place_name, Peer, COMMIT_LIMIT, RETRY, STALL, TELL},
};

/// Limits that never bind in these tests.
fn roomy(careful: bool) -> Rules {
    Rules {
        careful,
        window: 1 << 40,
        out_blocks: if careful { 1 } else { 1_000 },
        out_bytes: 1 << 40,
        open_calls: 100,
    }
}

const BLOCK_BYTES: u64 = 1_000_000;

/// The engine, played by the test.
struct Bench {
    pipeline: Pipeline<Peer>,
    chain: Chain,
    start: Instant,
    now: Instant,
    /// The line last given, to give again after a restart: first, last, end of the lowest range.
    line: (u32, u32, u32),
    /// Calls that are open, oldest first.
    open: Vec<Unit>,
    trace: Vec<String>,
}

impl Bench {
    fn new(rules: Rules, call_size: u32, chain: Chain) -> Bench {
        let now = Instant::now();
        let mut pipeline = Pipeline::new(rules, now);
        pipeline.set_call_size(call_size);
        Bench {
            pipeline,
            chain,
            start: now,
            now,
            line: (1, 0, 1),
            open: Vec::new(),
            trace: Vec::new(),
        }
    }

    fn log(&mut self, line: String) {
        let at = (self.now - self.start).as_secs_f64();
        self.trace.push(format!("{at:>9.3}s  {line}"));
    }

    /// What happened so far, for a failure message.
    fn trace(&self) -> String {
        format!("\nWhat happened:\n  {}\n", self.trace.join("\n  "))
    }

    fn line(&mut self, first: u32, last: u32, range_end: u32) {
        self.line = (first, last, range_end);
        self.log(format!(
            "-> line from {first} to {last}, lowest range to {range_end}"
        ));
        let hashes = self.chain.hashes(first, last);
        self.pipeline
            .line(Height(first), hashes, Height(range_end), self.now);
    }

    fn advance_to(&mut self, since_start: Duration) {
        self.now = self.start + since_start;
    }

    /// Runs the pipeline's steps as the engine would, until it has none: calls become
    /// open, a commitment check is answered `Valid`, and a restart drops the open calls
    /// and gives the line again. Returns every step, in order.
    fn steps(&mut self) -> Vec<Step<Peer>> {
        let mut all = Vec::new();
        for _ in 0..50 {
            let steps = self.pipeline.steps(self.now);
            if steps.is_empty() {
                break;
            }
            let mut again = Vec::new();
            for step in &steps {
                self.log(format!("<- {}", describe(step)));
                match step {
                    Step::Fetch { unit, .. } => self.open.push(unit.clone_unit()),
                    Step::Check { bound } => again.push(bound.height),
                    Step::RestartRound => {
                        self.open.clear();
                        let (first, last, end) = self.line;
                        self.line(first, last, end);
                    }
                    Step::ReadLine => {
                        let (first, last, end) = self.line;
                        self.line(first, last, end);
                    }
                    _ => {}
                }
            }
            all.extend(steps);
            for height in again {
                self.log(format!("-> commitment check at {}: Valid", height.0));
                self.pipeline.checked(height, Checked::Valid, self.now);
            }
        }
        all
    }

    /// Ends the open call that asks for `height`. `delivered` lists the heights that
    /// arrive; the rest never does.
    fn end_call(&mut self, height: u32, delivered: &[u32], from: Option<Peer>) {
        let index = self
            .open
            .iter()
            .position(|u| contains(u, height))
            .unwrap_or_else(|| panic!("no call for {height} is open{}", self.trace()));
        let unit = self.open.remove(index);
        let bound = delivered
            .iter()
            .map(|h| {
                assert!(
                    contains(&unit, *h),
                    "the call for {height} does not ask for {h}"
                );
                Bound {
                    height: Height(*h),
                    block: self.chain.body(*h),
                    wire_bytes: BLOCK_BYTES,
                    from,
                }
            })
            .collect();
        self.log(format!(
            "-> fetched {}..: from {from:?}, bound {delivered:?}",
            unit.first.0
        ));
        self.pipeline.fetched(unit, bound, None, from, self.now);
    }

    /// Ends every open call with every block from `from`, and runs the steps, until no call
    /// is open. Returns every step.
    fn fill(&mut self, from: Peer) -> Vec<Step<Peer>> {
        let mut all = Vec::new();
        while !self.open.is_empty() {
            self.deliver_all(from);
            all.extend(self.steps());
        }
        all
    }

    /// Ends every open call, delivering every block from `from`.
    fn deliver_all(&mut self, from: Peer) {
        while let Some(unit) = self.open.first() {
            let first = unit.first.0;
            let heights: Vec<u32> = (first..first + unit.hashes.len() as u32).collect();
            self.end_call(first, &heights, Some(from));
        }
    }

    fn answer(&mut self, height: u32, number: u64, answer: Answer) {
        self.log(format!(
            "-> answer to attempt {number} at {height}: {}",
            answer_name(&answer)
        ));
        self.pipeline.answered(
            Attempt {
                height: Height(height),
                number,
            },
            answer,
            self.now,
        );
    }

    fn best_chain(&mut self, tip: u32, pairs: &[(Height, block::Hash)]) {
        self.log(format!("-> the state's best chain is at {tip}"));
        self.pipeline.best_chain(Height(tip), pairs, self.now);
    }

    fn place(&self, height: u32) -> Option<Place> {
        self.pipeline.place(Height(height))
    }

    fn place_is(&self, height: u32, expected: &[&str]) {
        let place = self.place(height);
        let name = place.as_ref().map_or("in no place", place_name);
        assert!(
            expected.contains(&name),
            "{height} is {name}, expected {expected:?}{}",
            self.trace()
        );
    }
}

trait CloneUnit {
    fn clone_unit(&self) -> Unit;
}

impl CloneUnit for Unit {
    fn clone_unit(&self) -> Unit {
        Unit {
            first: self.first,
            hashes: Arc::clone(&self.hashes),
        }
    }
}

fn contains(unit: &Unit, height: u32) -> bool {
    height >= unit.first.0 && height < unit.first.0 + unit.hashes.len() as u32
}

fn answer_name(answer: &Answer) -> &'static str {
    match answer {
        Answer::Committed => "Committed",
        Answer::Duplicate => "Duplicate",
        Answer::WrongAuthData => "WrongAuthData",
        Answer::Rejected => "Rejected",
        Answer::Failed => "Failed",
    }
}

/// Every height that the steps ask for.
fn fetched(steps: &[Step<Peer>]) -> Vec<u32> {
    steps
        .iter()
        .flat_map(|s| match s {
            Step::Fetch { unit, .. } => {
                (unit.first.0..unit.first.0 + unit.hashes.len() as u32).collect()
            }
            _ => Vec::new(),
        })
        .collect()
}

/// The calls that ask for `height`, with the peers each avoids.
fn fetches_of(steps: &[Step<Peer>], height: u32) -> Vec<Vec<Peer>> {
    steps
        .iter()
        .filter_map(|s| match s {
            Step::Fetch { unit, avoid } if contains(unit, height) => Some(avoid.clone()),
            _ => None,
        })
        .collect()
}

/// The hand-downs in the steps: height and attempt number.
fn hand_downs(steps: &[Step<Peer>]) -> Vec<(u32, u64)> {
    steps
        .iter()
        .filter_map(|s| match s {
            Step::HandDown { attempt, .. } => Some((attempt.height.0, attempt.number)),
            _ => None,
        })
        .collect()
}

/// The latest attempt handed down at `height`.
fn latest(steps: &[Step<Peer>], height: u32) -> Option<u64> {
    hand_downs(steps)
        .into_iter()
        .filter(|(h, _)| *h == height)
        .map(|(_, n)| n)
        .next_back()
}

fn asked_state(steps: &[Step<Peer>]) -> Vec<u32> {
    steps
        .iter()
        .filter_map(|s| match s {
            Step::AskState { height, .. } => Some(height.0),
            _ => None,
        })
        .collect()
}

/// A lowest range with two gaps is asked for again and commits, while the window, the
/// open calls and the verifier are all at their limits.
#[test]
fn lowest_range_with_two_gaps_commits_with_every_limit_full() {
    let _init_guard = zebra_test::init();
    let rules = Rules {
        careful: false,
        window: 1,
        out_blocks: 1,
        out_bytes: 1,
        open_calls: 1,
    };
    let mut bench = Bench::new(rules, 1, Chain::shared(40));
    bench.line(1, 40, 10);
    let steps = bench.steps();
    let asked = fetched(&steps);
    for height in 1..=10 {
        assert!(
            asked.contains(&height),
            "no limit applies to the lowest range, but {height} was not asked for{}",
            bench.trace()
        );
    }

    // Every block of the range arrives but two, whose calls end with nothing.
    for height in 1..=10 {
        if height == 4 || height == 7 {
            bench.end_call(height, &[], Some(9));
        } else {
            bench.end_call(height, &[height], Some(1));
        }
    }
    let steps = bench.steps();
    assert!(
        bench.pipeline.charge() > 1,
        "the window is full{}",
        bench.trace()
    );
    for height in 1..=3 {
        bench.place_is(height, &["with the verifier"]);
    }
    let asked = fetched(&steps);
    assert!(
        asked.contains(&4) && asked.contains(&7),
        "both gaps of the lowest range must be asked for again at once{}",
        bench.trace()
    );

    bench.end_call(4, &[4], Some(2));
    bench.end_call(7, &[7], Some(2));
    let steps = bench.steps();
    let down: Vec<u32> = hand_downs(&steps).into_iter().map(|(h, _)| h).collect();
    assert_eq!(
        down,
        (4..=10).collect::<Vec<u32>>(),
        "the rest of the lowest range goes to the verifier, in order, above its limit{}",
        bench.trace()
    );

    // The verifier commits the whole range.
    let mut numbers = Vec::new();
    for height in 1..=10 {
        let n = bench_attempt(&bench, height);
        numbers.push((height, n));
    }
    for (height, number) in numbers {
        bench.answer(height, number, Answer::Committed);
    }
    let pairs = bench.chain.pairs(1, 10);
    bench.best_chain(10, &pairs);
    bench.steps();
    for height in 1..=10 {
        bench.place_is(height, &["in no place"]);
    }
}

/// The latest attempt at `height` that the bench saw handed down.
fn bench_attempt(bench: &Bench, height: u32) -> u64 {
    bench
        .trace
        .iter()
        .filter_map(|line| {
            let rest = line.split("<- hand down ").nth(1)?;
            let (h, n) = rest.split_once(", attempt ")?;
            (h.parse::<u32>().ok()? == height).then(|| n.parse::<u64>().ok())?
        })
        .next_back()
        .unwrap_or_else(|| panic!("{height} was never handed down{}", bench.trace()))
}

/// Blocks above a gap are held: none goes to the verifier before the gap is filled.
#[test]
fn blocks_above_a_gap_wait_for_it() {
    let _init_guard = zebra_test::init();
    let mut bench = Bench::new(roomy(false), 1, Chain::shared(20));
    bench.line(1, 20, 20);
    bench.steps();
    for height in (1..=20).filter(|h| *h != 5) {
        bench.end_call(height, &[height], Some(1));
    }
    let steps = bench.steps();
    let down: Vec<u32> = hand_downs(&steps).into_iter().map(|(h, _)| h).collect();
    assert_eq!(
        down,
        vec![1, 2, 3, 4],
        "only the blocks below the gap go down{}",
        bench.trace()
    );
    for height in 6..=20 {
        bench.place_is(height, &["held"]);
    }

    bench.advance_to(Duration::from_secs(1));
    let steps = bench.steps();
    assert!(
        hand_downs(&steps).is_empty(),
        "still nothing above the gap{}",
        bench.trace()
    );

    bench.end_call(5, &[5], Some(2));
    let steps = bench.steps();
    let down: Vec<u32> = hand_downs(&steps).into_iter().map(|(h, _)| h).collect();
    assert_eq!(
        down,
        (5..=20).collect::<Vec<u32>>(),
        "once the gap is filled the rest goes down in order{}",
        bench.trace()
    );
}

/// A block answered "duplicate" waits. When the other copy fails, the state does not
/// hold the block, and this copy is handed down again and commits.
fn duplicate_whose_other_copy_fails(careful: bool) {
    let _init_guard = zebra_test::init();
    let mut bench = Bench::new(roomy(careful), 1, Chain::shared(5));
    let range_end = if careful { 1 } else { 4 };
    bench.line(1, 5, range_end);
    bench.steps();
    let steps = bench.fill(1);
    let target = if careful { 1 } else { 2 };
    let first = latest(&steps, target)
        .unwrap_or_else(|| panic!("{target} was not handed down{}", bench.trace()));

    bench.answer(target, first, Answer::Duplicate);
    let steps = bench.steps();
    bench.place_is(target, &["waiting"]);
    if careful {
        assert!(
            hand_downs(&steps).is_empty(),
            "under the careful rules nothing goes down above a waiting block{}",
            bench.trace()
        );
        bench.place_is(2, &["held"]);
    }

    bench.advance_to(RETRY);
    let steps = bench.steps();
    assert_eq!(
        asked_state(&steps),
        vec![target],
        "5 s later the pipeline asks the state about the waiting block{}",
        bench.trace()
    );
    if careful {
        assert!(hand_downs(&steps).is_empty(), "{}", bench.trace());
    }

    // The other copy failed: the state does not hold the block.
    bench.log(format!("-> the state does not hold {target}"));
    let hash = bench.chain.hash(target);
    bench
        .pipeline
        .state_answered(Height(target), hash, false, bench.now);
    let steps = bench.steps();
    let second = latest(&steps, target).unwrap_or_else(|| {
        panic!(
            "{target} must be handed down again when the state does not hold it{}",
            bench.trace()
        )
    });
    assert_ne!(first, second, "a new attempt has a new number");

    bench.answer(target, second, Answer::Committed);
    if !careful {
        for height in [1, 3, 4] {
            let number = bench_attempt(&bench, height);
            bench.answer(height, number, Answer::Committed);
        }
        let pairs = bench.chain.pairs(1, 4);
        bench.best_chain(4, &pairs);
    } else {
        let pairs = bench.chain.pairs(1, 1);
        bench.best_chain(1, &pairs);
    }
    let steps = bench.steps();
    bench.place_is(target, &["in no place"]);
    if careful {
        assert!(
            latest(&steps, 2).is_some(),
            "the next block goes down once the waiting one commits{}",
            bench.trace()
        );
    }
}

#[test]
fn duplicate_whose_other_copy_fails_commits_under_bulk_rules() {
    duplicate_whose_other_copy_fails(false);
}

#[test]
fn duplicate_whose_other_copy_fails_commits_under_careful_rules() {
    duplicate_whose_other_copy_fails(true);
}

/// A block whose other copy never ends keeps the careful rules' one place. The pipeline
/// keeps looking at it, sends nothing above it, and tells the operator that it waits for
/// the verifier.
#[test]
fn duplicate_whose_other_copy_never_ends_tells_the_operator() {
    let _init_guard = zebra_test::init();
    let mut bench = Bench::new(roomy(true), 1, Chain::shared(3));
    bench.line(1, 3, 1);
    bench.steps();
    let steps = bench.fill(1);
    let mut number = latest(&steps, 1).unwrap_or_else(|| panic!("1 goes down{}", bench.trace()));
    bench.answer(1, number, Answer::Duplicate);

    let mut told = None;
    let mut looks = 0;
    let mut second = 0;
    while second <= (TELL + RETRY + RETRY).as_secs() {
        second += 1;
        bench.advance_to(Duration::from_secs(second));
        let steps = bench.steps();
        for step in &steps {
            match step {
                Step::HandDown { attempt, .. } => {
                    assert_eq!(
                        attempt.height.0,
                        1,
                        "nothing above the waiting block goes down{}",
                        bench.trace()
                    );
                    number = attempt.number;
                    bench.answer(1, number, Answer::Duplicate);
                }
                Step::AskState { height, hash } => {
                    looks += 1;
                    bench.log(format!("-> the state does not hold {}", height.0));
                    bench
                        .pipeline
                        .state_answered(*height, *hash, false, bench.now);
                }
                Step::TellOperator { waiting_for, since } => {
                    assert!(*since >= TELL, "told after {since:?}{}", bench.trace());
                    assert!(
                        matches!(waiting_for, WaitingFor::Verifier),
                        "a block waits for the verifier{}",
                        bench.trace()
                    );
                    told.get_or_insert(second);
                }
                _ => {}
            }
        }
    }
    let told = told.unwrap_or_else(|| panic!("the operator was never told{}", bench.trace()));
    assert!(
        told >= TELL.as_secs(),
        "told after {told} s{}",
        bench.trace()
    );
    assert!(
        looks as u64 >= TELL.as_secs() / RETRY.as_secs() / 2,
        "the waiting block is looked at every 5 s, but only {looks} times in 10 minutes{}",
        bench.trace()
    );
}

/// A restart of the round after three senders failed a block keeps avoiding them, and
/// fetches nothing that the pipeline holds.
#[test]
fn restart_keeps_the_senders_to_avoid() {
    let _init_guard = zebra_test::init();
    let mut bench = Bench::new(roomy(false), 1, Chain::shared(10));
    bench.line(1, 10, 10);
    bench.steps();
    for height in (1..=10).filter(|h| *h != 3) {
        bench.end_call(height, &[height], Some(7));
    }
    for peer in 1..=3 {
        bench.end_call(3, &[], Some(peer));
        let steps = bench.steps();
        let avoid = fetches_of(&steps, 3);
        assert!(
            avoid.iter().any(|a| (1..=peer).all(|p| a.contains(&p))),
            "3 is asked for again, avoiding peers 1 to {peer}{}",
            bench.trace()
        );
    }

    // No progress for 8 minutes: the frontier call never ends.
    bench.advance_to(STALL + Duration::from_secs(1));
    let steps = bench.steps();
    let restart = steps
        .iter()
        .position(|s| matches!(s, Step::RestartRound))
        .unwrap_or_else(|| {
            panic!(
                "the round restarts after 8 minutes without progress{}",
                bench.trace()
            )
        });
    let after = &steps[restart + 1..];
    let avoid = fetches_of(after, 3);
    assert!(
        !avoid.is_empty(),
        "3 is asked for again after the restart{}",
        bench.trace()
    );
    for list in &avoid {
        assert!(
            (1..=3).all(|p| list.contains(&p)),
            "after the restart 3 is asked for avoiding peers 1, 2 and 3, not {list:?}{}",
            bench.trace()
        );
    }
    for height in fetched(after) {
        assert_eq!(
            height,
            3,
            "the restart fetches nothing it holds{}",
            bench.trace()
        );
    }
}

/// A restart in the middle of a 3-block reorg fetches the new branch from its first
/// block, not from above the state tip.
#[test]
fn restart_during_a_reorg_fetches_the_branch_from_its_first_block() {
    let _init_guard = zebra_test::init();
    let old = Chain::shared(12);
    let new = old.fork(10, 4, 1);
    let mut bench = Bench::new(roomy(false), 1, new.clone());

    // The state's best chain holds the old branch up to 12; the new one forks at 10. The
    // state still reports the old branch after the line moved: its blocks are not the new
    // branch's, though their heights are the same.
    let pairs = old.pairs(10, 12);
    bench.best_chain(12, &pairs);
    bench.line(10, 13, 13);
    bench.best_chain(12, &pairs);
    let steps = bench.steps();
    let asked = fetched(&steps);
    for height in 10..=13 {
        assert!(
            asked.contains(&height),
            "the new branch is fetched from its first block, 10, but {height} was not asked \
             for{}",
            bench.trace()
        );
    }
    for step in &steps {
        if let Step::Fetch { unit, .. } = step {
            for (i, hash) in unit.hashes.iter().enumerate() {
                assert_eq!(
                    *hash,
                    new.hash(unit.first.0 + i as u32),
                    "the new branch's hashes"
                );
            }
        }
    }

    // Nothing arrives, and the round restarts.
    bench.advance_to(STALL + Duration::from_secs(1));
    let steps = bench.steps();
    let restart = steps
        .iter()
        .position(|s| matches!(s, Step::RestartRound))
        .unwrap_or_else(|| {
            panic!(
                "the round restarts after 8 minutes without progress{}",
                bench.trace()
            )
        });
    let asked = fetched(&steps[restart + 1..]);
    for height in 10..=13 {
        assert!(
            asked.contains(&height),
            "after the restart the new branch is fetched from 10, but {height} was not asked \
             for{}",
            bench.trace()
        );
    }

    bench.deliver_all(2);
    let steps = bench.steps();
    let down: Vec<u32> = hand_downs(&steps).into_iter().map(|(h, _)| h).collect();
    assert_eq!(down, vec![10, 11, 12, 13], "{}", bench.trace());
    for height in 10..=13 {
        let number = bench_attempt(&bench, height);
        bench.answer(height, number, Answer::Committed);
    }
    let pairs = new.pairs(10, 13);
    bench.best_chain(13, &pairs);
    bench.steps();
    for height in 10..=13 {
        bench.place_is(height, &["in no place"]);
    }
}

/// A block whose answer is lost is handed down again after 8 minutes, and not before.
#[test]
fn lost_answer_is_handed_down_again_after_8_minutes_under_careful_rules() {
    let _init_guard = zebra_test::init();
    let mut bench = Bench::new(roomy(true), 1, Chain::shared(3));
    bench.line(1, 3, 1);
    bench.steps();
    let steps = bench.fill(1);
    let first = latest(&steps, 1).unwrap_or_else(|| panic!("1 goes down{}", bench.trace()));

    bench.advance_to(COMMIT_LIMIT - Duration::from_secs(1));
    let steps = bench.steps();
    assert!(
        latest(&steps, 1).is_none(),
        "not handed down again before 8 minutes{}",
        bench.trace()
    );
    bench.advance_to(COMMIT_LIMIT + Duration::from_secs(1));
    let steps = bench.steps();
    let second = latest(&steps, 1)
        .unwrap_or_else(|| panic!("handed down again after 8 minutes{}", bench.trace()));
    assert_ne!(first, second);
    bench.answer(1, second, Answer::Committed);
    bench.steps();
    bench.place_is(1, &["in no place"]);
}

/// Under the bulk rules the 8 minutes count from the last commit as well: a range that is
/// still filling up is not a lost answer.
#[test]
fn lost_answer_is_handed_down_again_8_minutes_after_the_last_commit_under_bulk_rules() {
    let _init_guard = zebra_test::init();
    let mut bench = Bench::new(roomy(false), 1, Chain::shared(6));
    bench.line(1, 6, 3);
    bench.steps();
    let steps = bench.fill(1);
    let down: Vec<u32> = hand_downs(&steps).into_iter().map(|(h, _)| h).collect();
    assert_eq!(down, vec![1, 2, 3, 4, 5, 6], "{}", bench.trace());
    let first = latest(&steps, 2).expect("checked above");

    // 1 commits after 4 minutes; nothing else is answered.
    bench.advance_to(Duration::from_secs(4 * 60));
    let number = bench_attempt(&bench, 1);
    bench.answer(1, number, Answer::Committed);
    let pairs = bench.chain.pairs(1, 1);
    bench.best_chain(1, &pairs);
    bench.steps();

    bench.advance_to(COMMIT_LIMIT + Duration::from_secs(1));
    let steps = bench.steps();
    assert!(
        latest(&steps, 2).is_none(),
        "the clock starts again at the last commit{}",
        bench.trace()
    );
    bench.advance_to(Duration::from_secs(4 * 60) + COMMIT_LIMIT + Duration::from_secs(1));
    let steps = bench.steps();
    let second = latest(&steps, 2).unwrap_or_else(|| {
        panic!(
            "handed down again 8 minutes after the last commit{}",
            bench.trace()
        )
    });
    assert_ne!(first, second);
}

/// Attempt 1 answers after attempt 2 was sent. "Committed" from it counts; an error from
/// it does not.
fn older_attempt_answers(careful: bool, older: Answer) {
    let _init_guard = zebra_test::init();
    let mut bench = Bench::new(roomy(careful), 1, Chain::shared(3));
    let range_end = if careful { 1 } else { 3 };
    bench.line(1, 3, range_end);
    bench.steps();
    let steps = bench.fill(1);
    let first = latest(&steps, 1).unwrap_or_else(|| panic!("1 goes down{}", bench.trace()));

    bench.advance_to(COMMIT_LIMIT + Duration::from_secs(1));
    let steps = bench.steps();
    let second = latest(&steps, 1)
        .unwrap_or_else(|| panic!("handed down again after 8 minutes{}", bench.trace()));

    let committed = matches!(older, Answer::Committed);
    bench.answer(1, first, older);
    let steps = bench.steps();
    if committed {
        bench.place_is(1, &["in no place"]);
        if careful {
            assert!(
                latest(&steps, 2).is_some(),
                "1 is committed, so 2 goes down{}",
                bench.trace()
            );
        }
        bench.answer(1, second, Answer::Duplicate);
        bench.advance_to(COMMIT_LIMIT + RETRY + RETRY);
        let steps = bench.steps();
        assert!(
            latest(&steps, 1).is_none() && !asked_state(&steps).contains(&1),
            "a committed block is not handed down or looked at again{}",
            bench.trace()
        );
        bench.place_is(1, &["in no place"]);
    } else {
        assert!(
            !fetched(&steps).contains(&1),
            "an error from an older attempt does not count{}",
            bench.trace()
        );
        bench.place_is(1, &["with the verifier"]);
        bench.advance_to(COMMIT_LIMIT + RETRY + RETRY);
        let steps = bench.steps();
        assert!(
            !fetched(&steps).contains(&1) && latest(&steps, 1).is_none(),
            "an error from an older attempt does not count{}",
            bench.trace()
        );
        bench.place_is(1, &["with the verifier"]);
        bench.answer(1, second, Answer::Committed);
        bench.steps();
        bench.place_is(1, &["in no place"]);
    }
}

#[test]
fn older_attempt_committed_counts_under_careful_rules() {
    older_attempt_answers(true, Answer::Committed);
}

#[test]
fn older_attempt_committed_counts_under_bulk_rules() {
    older_attempt_answers(false, Answer::Committed);
}

#[test]
fn older_attempt_error_does_not_count_under_careful_rules() {
    older_attempt_answers(true, Answer::Failed);
}

#[test]
fn older_attempt_error_does_not_count_under_bulk_rules() {
    older_attempt_answers(false, Answer::Failed);
}
