//! A simulated engine around the pipeline.
//!
//! [`Sim`] runs the steps that the pipeline asks for, against peers, a verifier
//! and a state that the test drives, and feeds the results back. After every
//! event it checks the pipeline's rules, and it keeps a trace of every event and
//! step that a person can read when a check fails.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use zebra_chain::block::{self, Block, Height};

use super::{
    super::{Answer, Attempt, Bound, Checked, Pipeline, Place, Rules, Step, Unit, WaitingFor},
    chain::{is_tampered, Chain},
};

/// A peer, by number.
pub(super) type Peer = u32;

/// How long a failed commit, a duplicate and an unanswered frontier call wait.
pub(super) const RETRY: Duration = Duration::from_secs(5);
/// How long a block with the verifier has to be answered.
pub(super) const COMMIT_LIMIT: Duration = Duration::from_secs(8 * 60);
/// How long the round runs without progress before it restarts.
pub(super) const STALL: Duration = Duration::from_secs(8 * 60);
/// How long without a commit before the operator is told.
pub(super) const TELL: Duration = Duration::from_secs(10 * 60);
/// The largest block, in bytes.
pub(super) const MAX_BLOCK_BYTES: u64 = 2_000_000;
/// The number of peers the simulated network has.
const PEERS: Peer = 4;

/// The settings of one simulated run.
#[derive(Clone, Debug)]
pub(super) struct Params {
    /// The careful rules, or the bulk rules.
    pub careful: bool,
    /// The last height of the chain. Under the bulk rules it is the last checkpoint.
    pub len: u32,
    /// The height of the header tip at the start.
    pub headers_at_start: u32,
    /// The distance between checkpoints, under the bulk rules.
    pub checkpoint_every: u32,
    /// The size of a call, in blocks.
    pub call_size: u32,
    /// The pipeline's limits.
    pub window: u64,
    pub out_blocks: u32,
    pub out_bytes: u64,
    pub open_calls: u32,
    /// Picks the wire size of each block.
    pub size_seed: u64,
}

impl Params {
    fn rules(&self) -> Rules {
        Rules {
            careful: self.careful,
            window: self.window,
            out_blocks: self.out_blocks,
            out_bytes: self.out_bytes,
            open_calls: self.open_calls,
        }
    }

    /// The wire size of the block at `height`, from 200 kB to the largest block.
    fn size(&self, height: u32) -> u64 {
        let mut x = self
            .size_seed
            .wrapping_add(u64::from(height).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        x ^= x >> 31;
        x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x ^= x >> 29;
        200_000 + x % (MAX_BLOCK_BYTES - 200_000 + 1)
    }
}

/// One thing that happens outside the pipeline.
#[derive(Clone, Debug)]
pub(super) enum Action {
    /// The clock moves on.
    Advance(TimeStep),
    /// The clock moves to the pipeline's next deadline.
    JumpToDeadline,
    /// An open call ends.
    EndCall { pick: u8, how: How },
    /// A pending answer of the verifier or the state arrives.
    Deliver { pick: u8 },
    /// A pending answer of the verifier never arrives.
    LoseAnswer { pick: u8 },
    /// The verifier drops a block that it holds, and never answers for it.
    VerifierDrops { pick: u8 },
    /// The header task stores more headers.
    ExtendHeaders { by: u8 },
    /// The engine reads the header line again.
    ReadLine,
    /// Another copy of a block reaches the verifier, as gossip would send it.
    OtherCopy { ahead: u8, end: CopyEnd },
    /// Another copy ends as it was set to.
    ResolveCopy { pick: u8 },
    /// The network changes the size of a call.
    SetCallSize(u8),
}

/// How far the clock moves.
#[derive(Clone, Debug)]
pub(super) enum TimeStep {
    Millis(u16),
    Retry,
    Stall,
}

/// How a call ends.
#[derive(Clone, Debug)]
pub(super) enum How {
    /// Every block arrives.
    Full,
    /// Nothing arrives. `named`: the network says which peer it was.
    Nothing { named: bool },
    /// The first blocks arrive, and the rest never does.
    Short { keep: u8 },
    /// One body does not bind to its header.
    WrongBody { at: u8 },
    /// One body binds, but its authorizing data was changed.
    Tamper { at: u8 },
}

/// How another copy of a block ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CopyEnd {
    Commits,
    Fails,
    Never,
}

/// What the run covered, summed over many runs.
#[derive(Clone, Debug, Default)]
pub(super) struct Coverage {
    pub two_gaps_with_window_full: u32,
    pub ended_with_nothing: u32,
    pub ended_short: u32,
    pub wrong_body: u32,
    pub tampered: u32,
    pub duplicate_other_commits: u32,
    pub duplicate_other_fails: u32,
    pub duplicate_other_never_ends: u32,
    pub answers_lost: u32,
    pub restarts: u32,
    pub restarts_with_held: u32,
    pub restarts_with_down: u32,
    pub restarts_with_open_calls: u32,
    pub runs_finished: u32,
}

impl Coverage {
    pub fn add(&mut self, other: &Coverage) {
        self.two_gaps_with_window_full += other.two_gaps_with_window_full;
        self.ended_with_nothing += other.ended_with_nothing;
        self.ended_short += other.ended_short;
        self.wrong_body += other.wrong_body;
        self.tampered += other.tampered;
        self.duplicate_other_commits += other.duplicate_other_commits;
        self.duplicate_other_fails += other.duplicate_other_fails;
        self.duplicate_other_never_ends += other.duplicate_other_never_ends;
        self.answers_lost += other.answers_lost;
        self.restarts += other.restarts;
        self.restarts_with_held += other.restarts_with_held;
        self.restarts_with_down += other.restarts_with_down;
        self.restarts_with_open_calls += other.restarts_with_open_calls;
        self.runs_finished += other.runs_finished;
    }

    /// The situations that a run of the property test must have generated.
    pub fn missing(&self, careful: bool) -> Vec<&'static str> {
        let mut checks = vec![
            (self.ended_with_nothing, "calls that end with nothing"),
            (self.ended_short, "calls that end with a part"),
            (self.wrong_body, "calls that end with a wrong body"),
            (self.tampered, "bodies with changed authorizing data"),
            (
                self.duplicate_other_commits,
                "duplicates whose other copy commits",
            ),
            (
                self.duplicate_other_fails,
                "duplicates whose other copy fails",
            ),
            (
                self.duplicate_other_never_ends,
                "duplicates whose other copy never ends",
            ),
            (self.answers_lost, "verifier answers that never come"),
            (self.restarts_with_held, "restarts while bodies are held"),
            (
                self.restarts_with_down,
                "restarts while blocks are with the verifier",
            ),
            (
                self.restarts_with_open_calls,
                "restarts while calls are open",
            ),
        ];
        if !careful {
            checks.push((
                self.two_gaps_with_window_full,
                "two gaps in the lowest range while the window is full",
            ));
        }
        checks
            .into_iter()
            .filter(|(count, _)| *count == 0)
            .map(|(_, what)| what)
            .collect()
    }
}

/// An open call, as the network sees it.
struct Call {
    first: u32,
    hashes: Arc<[block::Hash]>,
    peer: Peer,
}

impl Call {
    fn contains(&self, height: u32) -> bool {
        height >= self.first && height < self.first + self.hashes.len() as u32
    }
}

/// An answer on its way to the pipeline.
enum Pending {
    Answer {
        number: u64,
        height: u32,
        answer: VerifierAnswer,
    },
    Checked {
        height: u32,
        answer: Chk,
    },
    State {
        height: u32,
        hash: block::Hash,
    },
    BestChain,
}

/// The verifier's answer, before it is given to the pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VerifierAnswer {
    Committed,
    Duplicate,
    WrongAuthData,
    Failed,
}

/// The commitment check's answer, before it is given to the pipeline.
#[derive(Clone, Copy, Debug)]
enum Chk {
    Valid,
    Mismatch,
    ParentUnknown,
}

/// A body that the network delivered.
#[derive(Clone, Copy)]
struct Body {
    peer: Peer,
    tampered: bool,
}

/// What the pipeline has been told about one height.
#[derive(Clone, Default)]
struct Known {
    /// The latest attempt handed down.
    latest: Option<u64>,
    /// An error came for the latest attempt.
    latest_failed: bool,
    /// The latest attempt was answered "duplicate".
    latest_duplicate: bool,
    /// When the last error for the latest attempt came.
    error_at: Option<Instant>,
    /// The pipeline was told that this block is committed.
    committed: bool,
    /// A commitment check is out for this height.
    checking: bool,
    /// Bodies delivered, by sender, and whether each can still be held.
    bodies: Vec<(Peer, bool)>,
    /// Senders that failed to deliver this block, or lied about it.
    failed_senders: Vec<Peer>,
}

impl Known {
    /// Whether the pipeline should count this block as with the verifier.
    fn down(&self) -> bool {
        self.latest.is_some() && !self.latest_failed && !self.committed
    }
}

/// The verifier for blocks below the last checkpoint: it commits a whole range at once.
#[derive(Default)]
struct CheckpointVerifier {
    /// The latest copy of each queued block.
    queue: BTreeMap<u32, (u64, bool)>,
}

/// The simulated engine.
pub(super) struct Sim {
    params: Params,
    chain: Chain,
    pipeline: Pipeline<Peer>,
    start: Instant,
    now: Instant,
    call_size: u32,
    max_call_size: u32,

    // The state and the header line.
    tip: u32,
    /// When the pipeline was last told of a commit it did not know about.
    last_commit_known: Instant,
    header_tip: u32,
    line_first: u32,
    range_end: u32,
    line_due: bool,

    // The network.
    calls: Vec<Call>,
    next_peer: Peer,
    bodies: HashMap<usize, Body>,
    kept: Vec<Arc<Block>>,
    misbehaved: HashSet<Peer>,
    expected_blames: Vec<Peer>,

    // The verifier.
    verifier: CheckpointVerifier,
    pending: Vec<Pending>,
    attempts: HashMap<u64, (u32, Option<Body>)>,
    other_copies: BTreeMap<u32, (CopyEnd, bool)>,
    check_from: HashMap<u32, Option<Peer>>,

    known: Vec<Known>,
    trace: Vec<String>,
    pub coverage: Coverage,
}

impl Sim {
    pub fn new(params: Params) -> Sim {
        let chain = Chain::shared(params.len);
        let now = Instant::now();
        let mut pipeline = Pipeline::new(params.rules(), now);
        pipeline.set_call_size(params.call_size);
        let mut sim = Sim {
            chain,
            pipeline,
            start: now,
            now,
            call_size: params.call_size,
            max_call_size: params.call_size,
            tip: 0,
            last_commit_known: now,
            header_tip: params.headers_at_start.clamp(1, params.len),
            line_first: 1,
            range_end: 1,
            line_due: false,
            calls: Vec::new(),
            next_peer: 0,
            bodies: HashMap::new(),
            kept: Vec::new(),
            misbehaved: HashSet::new(),
            expected_blames: Vec::new(),
            verifier: CheckpointVerifier::default(),
            pending: Vec::new(),
            attempts: HashMap::new(),
            other_copies: BTreeMap::new(),
            check_from: HashMap::new(),
            known: vec![Known::default(); params.len as usize + 1],
            trace: Vec::new(),
            coverage: Coverage::default(),
            params,
        };
        sim.log(format!("start: {:?}", sim.params));
        sim.send_line();
        sim
    }

    /// Runs the actions, then lets every honest call and answer arrive, and checks
    /// that the state reaches the end of the line.
    pub fn run(&mut self, actions: &[Action]) -> Result<(), String> {
        self.pump().map_err(|e| self.failure(&e))?;
        for action in actions {
            self.act(action).map_err(|e| self.failure(&e))?;
        }
        self.settle().map_err(|e| self.failure(&e))?;
        self.coverage.runs_finished += 1;
        Ok(())
    }

    fn failure(&self, what: &str) -> String {
        const SHOWN: usize = 400;
        let skipped = self.trace.len().saturating_sub(SHOWN);
        let mut out = format!(
            "{what}\n\nWhat happened, with the time since the start. `->` is an event the \
             pipeline was given, `<-` a step it returned:\n"
        );
        if skipped > 0 {
            out.push_str(&format!("  ... {skipped} earlier lines\n"));
        }
        for line in &self.trace[skipped..] {
            out.push_str("  ");
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    fn log(&mut self, line: String) {
        let at = (self.now - self.start).as_secs_f64();
        self.trace.push(format!("{at:>9.3}s  {line}"));
    }

    // The header line and the state.

    /// The next checkpoint at or above `height`.
    fn checkpoint_at_or_above(&self, height: u32) -> u32 {
        let every = self.params.checkpoint_every.max(1);
        height
            .div_ceil(every)
            .saturating_mul(every)
            .min(self.params.len)
    }

    /// Gives the pipeline the line, from the lowest block that the state does not hold.
    fn send_line(&mut self) {
        let first = self.tip + 1;
        let range_end = if self.params.careful {
            first
        } else {
            self.checkpoint_at_or_above(first)
        };
        self.line_first = first;
        self.range_end = range_end;
        // The line tells the pipeline that the state holds every block below it.
        // It is not told when, so this does not count as a commit for its clocks.
        for known in &mut self.known[1..first as usize] {
            known.committed = true;
        }
        let hashes = self.chain.hashes(first, self.header_tip);
        self.log(format!(
            "-> line from {first} to {}, lowest range to {range_end}",
            self.header_tip
        ));
        self.pipeline
            .line(Height(first), hashes, Height(range_end), self.now);
    }

    /// The state commits the block at `height`, which must be the next one.
    fn commit_in_state(&mut self, height: u32) {
        debug_assert_eq!(height, self.tip + 1);
        self.tip = height;
        if !self.pending.iter().any(|p| matches!(p, Pending::BestChain)) {
            self.pending.push(Pending::BestChain);
        }
    }

    // Running the pipeline.

    /// Records that the pipeline is told that the blocks at `heights` are committed.
    fn told_committed(&mut self, heights: std::ops::Range<u32>) {
        for height in heights {
            let known = &mut self.known[height as usize];
            if !known.committed {
                known.committed = true;
                self.last_commit_known = self.now;
            }
        }
    }

    /// Asks the pipeline for its steps and runs them until it has none, then checks
    /// the pipeline's rules.
    fn pump(&mut self) -> Result<(), String> {
        for _ in 0..200 {
            let lowest = self.lowest_range();
            let charge = self.pipeline.charge();
            let places: Vec<Option<Place>> = (0..=self.params.len)
                .map(|h| self.pipeline.place(Height(h)))
                .collect();
            let lowest_bound = self.lowest_charge_bound(&places);
            let steps = self.pipeline.steps(self.now);
            if steps.is_empty() {
                return self.check_quiet();
            }
            self.check_room(&steps, lowest, charge, lowest_bound)?;
            // The steps of one batch were all due at once: the engine reads the line
            // again only after it has run every one of them.
            for step in steps {
                self.run_step(step)?;
            }
            if std::mem::take(&mut self.line_due) {
                self.send_line();
            }
        }
        Err("the pipeline returned steps 200 times in a row at one instant".into())
    }

    fn act(&mut self, action: &Action) -> Result<(), String> {
        match action {
            Action::Advance(by) => {
                let by = match by {
                    TimeStep::Millis(ms) => Duration::from_millis(u64::from(*ms)),
                    TimeStep::Retry => RETRY,
                    TimeStep::Stall => STALL + Duration::from_secs(1),
                };
                self.now += by;
            }
            Action::JumpToDeadline => {
                if let Some(deadline) = self.pipeline.next_deadline() {
                    if deadline > self.now {
                        self.now = deadline;
                    }
                }
            }
            Action::EndCall { pick, how } => {
                if self.calls.is_empty() {
                    return Ok(());
                }
                let index = usize::from(*pick) % self.calls.len();
                self.end_call(index, how)?;
            }
            Action::Deliver { pick } => {
                if self.pending.is_empty() {
                    return Ok(());
                }
                let index = usize::from(*pick) % self.pending.len();
                self.deliver(index)?;
            }
            Action::LoseAnswer { pick } => {
                let answers: Vec<usize> = (0..self.pending.len())
                    .filter(|i| matches!(self.pending[*i], Pending::Answer { .. }))
                    .collect();
                if answers.is_empty() {
                    return Ok(());
                }
                let index = answers[usize::from(*pick) % answers.len()];
                if let Pending::Answer { number, answer, .. } = self.pending.remove(index) {
                    self.log(format!(
                        "   the verifier's answer {answer:?} to attempt {number} is lost"
                    ));
                }
                self.coverage.answers_lost += 1;
            }
            Action::VerifierDrops { pick } => {
                if self.params.careful || self.verifier.queue.is_empty() {
                    return Ok(());
                }
                let heights: Vec<u32> = self.verifier.queue.keys().copied().collect();
                let height = heights[usize::from(*pick) % heights.len()];
                let (number, _) = self
                    .verifier
                    .queue
                    .remove(&height)
                    .expect("picked from the queue");
                self.log(format!(
                    "   the verifier drops attempt {number} at {height}, and never answers it"
                ));
                self.coverage.answers_lost += 1;
            }
            Action::ExtendHeaders { by } => {
                if self.header_tip >= self.params.len {
                    return Ok(());
                }
                self.header_tip = (self.header_tip + 1 + u32::from(*by) % 20).min(self.params.len);
                self.send_line();
            }
            Action::ReadLine => self.send_line(),
            Action::OtherCopy { ahead, end } => {
                let height = self.tip + 1 + u32::from(*ahead) % 3;
                if height > self.params.len || self.other_copies.contains_key(&height) {
                    return Ok(());
                }
                self.log(format!(
                    "   another copy of {height} reaches the verifier; it {}",
                    match end {
                        CopyEnd::Commits => "will commit",
                        CopyEnd::Fails => "will fail",
                        CopyEnd::Never => "never ends",
                    }
                ));
                self.other_copies.insert(height, (*end, false));
            }
            Action::ResolveCopy { pick } => {
                if self.other_copies.is_empty() {
                    return Ok(());
                }
                let heights: Vec<u32> = self.other_copies.keys().copied().collect();
                let height = heights[usize::from(*pick) % heights.len()];
                let (end, refused) = self.other_copies[&height];
                match end {
                    CopyEnd::Commits if height == self.tip + 1 => {
                        self.other_copies.remove(&height);
                        self.log(format!("   the other copy of {height} commits"));
                        if let Some((number, _)) = self.verifier.queue.remove(&height) {
                            self.pending.push(Pending::Answer {
                                number,
                                height,
                                answer: VerifierAnswer::Duplicate,
                            });
                        }
                        self.commit_in_state(height);
                        if refused {
                            self.coverage.duplicate_other_commits += 1;
                        }
                    }
                    CopyEnd::Commits => {}
                    CopyEnd::Fails => {
                        self.other_copies.remove(&height);
                        self.log(format!("   the other copy of {height} fails"));
                        if refused {
                            self.coverage.duplicate_other_fails += 1;
                        }
                    }
                    CopyEnd::Never => {}
                }
            }
            Action::SetCallSize(size) => {
                let size = u32::from(*size) % 4 + 1;
                self.call_size = size;
                self.max_call_size = self.max_call_size.max(size);
                self.log(format!("-> call size {size}"));
                self.pipeline.set_call_size(size);
            }
        }
        self.pump()
    }

    /// Lets everything arrive, and checks that the state reaches the end of the line.
    fn settle(&mut self) -> Result<(), String> {
        self.log("everything honest from here on".into());
        let copies: Vec<(u32, (CopyEnd, bool))> =
            self.other_copies.iter().map(|(h, c)| (*h, *c)).collect();
        for (height, (end, refused)) in copies {
            if end == CopyEnd::Never && refused {
                self.coverage.duplicate_other_never_ends += 1;
            }
            self.log(format!("   the other copy of {height} fails"));
        }
        self.other_copies.clear();
        if self.header_tip < self.params.len {
            self.header_tip = self.params.len;
            self.send_line();
        }
        self.pump()?;

        let settle_start = self.now;
        for _ in 0..20_000 {
            if self.tip == self.params.len && self.pending.is_empty() {
                self.pump()?;
                for height in 1..=self.params.len {
                    if let Some(place) = self.pipeline.place(Height(height)) {
                        return Err(format!(
                            "the state reached the end of the line, but the pipeline still has \
                             {height} {}",
                            place_name(&place)
                        ));
                    }
                }
                return Ok(());
            }
            if !self.pending.is_empty() {
                self.deliver(0)?;
            } else if !self.calls.is_empty() {
                self.end_call(0, &How::Full)?;
            } else {
                match self.pipeline.next_deadline() {
                    None => {
                        return Err(format!(
                            "stalled: the state is at {} of {}, nothing is in flight, and the \
                             pipeline has no deadline",
                            self.tip, self.params.len
                        ))
                    }
                    Some(deadline) => {
                        self.now = deadline.max(self.now + Duration::from_millis(1));
                        self.pump()?;
                    }
                }
            }
            if self.now - settle_start > Duration::from_secs(6 * 3600) {
                return Err(format!(
                    "every call and answer arrived for six hours, but the state is at {} of {}",
                    self.tip, self.params.len
                ));
            }
        }
        Err(format!(
            "the state is at {} of {} after 20,000 turns",
            self.tip, self.params.len
        ))
    }

    // The network.

    fn end_call(&mut self, index: usize, how: &How) -> Result<(), String> {
        let call = self.calls.remove(index);
        let len = call.hashes.len() as u32;
        let peer = call.peer;
        let mut delivered: Vec<(u32, bool)> = Vec::new();
        let mut bad = None;
        let mut named = true;
        match how {
            How::Full => delivered = (0..len).map(|i| (i, false)).collect(),
            How::Nothing { named: n } => {
                named = *n;
                self.coverage.ended_with_nothing += 1;
            }
            How::Short { keep } => {
                if len < 2 {
                    self.coverage.ended_with_nothing += 1;
                } else {
                    let keep = u32::from(*keep) % len;
                    delivered = (0..keep).map(|i| (i, false)).collect();
                    self.coverage.ended_short += 1;
                }
            }
            How::WrongBody { at } => {
                let at = u32::from(*at) % len;
                delivered = (0..len).filter(|i| *i != at).map(|i| (i, false)).collect();
                bad = Some(peer);
                self.misbehaved.insert(peer);
                self.expected_blames.push(peer);
                self.coverage.wrong_body += 1;
            }
            How::Tamper { at } => {
                let at = u32::from(*at) % len;
                delivered = (0..len).map(|i| (i, i == at)).collect();
                self.misbehaved.insert(peer);
                self.coverage.tampered += 1;
            }
        }

        let mut bound = Vec::new();
        let mut text = Vec::new();
        for (i, tampered) in &delivered {
            let height = call.first + i;
            let block = if *tampered {
                self.chain.tampered(height)
            } else {
                self.chain.body(height)
            };
            self.bodies.insert(
                Arc::as_ptr(&block) as usize,
                Body {
                    peer,
                    tampered: *tampered,
                },
            );
            self.kept.push(block.clone());
            self.known[height as usize].bodies.push((peer, true));
            text.push(if *tampered {
                format!("{height} (changed)")
            } else {
                height.to_string()
            });
            bound.push(Bound {
                height: Height(height),
                block,
                wire_bytes: self.params.size(height),
                from: Some(peer),
            });
        }
        let from = named.then_some(peer);
        if let Some(sender) = from {
            for i in 0..len {
                if !delivered.iter().any(|(d, _)| *d == i) {
                    let failed = &mut self.known[(call.first + i) as usize].failed_senders;
                    if !failed.contains(&sender) {
                        failed.push(sender);
                    }
                }
            }
        }
        self.log(format!(
            "-> fetched {}: from peer {}, bound [{}]{}",
            span(call.first, len),
            from.map_or("unknown".to_string(), |p| p.to_string()),
            text.join(", "),
            bad.map_or(String::new(), |p| format!(
                ", a body from peer {p} did not bind"
            )),
        ));
        let unit = Unit {
            first: Height(call.first),
            hashes: call.hashes,
        };
        self.pipeline.fetched(unit, bound, bad, from, self.now);
        self.pump()
    }

    // The verifier and the state.

    fn deliver(&mut self, index: usize) -> Result<(), String> {
        match self.pending.remove(index) {
            Pending::Answer {
                number,
                height,
                answer,
            } => {
                if answer == VerifierAnswer::Committed {
                    self.told_committed(height..height + 1);
                }
                let known = &mut self.known[height as usize];
                if answer != VerifierAnswer::Committed
                    && known.latest == Some(number)
                    && !known.committed
                {
                    if answer == VerifierAnswer::Duplicate {
                        known.latest_duplicate = true;
                    } else {
                        known.latest_failed = true;
                        known.error_at = Some(self.now);
                        for body in &mut known.bodies {
                            body.1 = false;
                        }
                    }
                    if answer == VerifierAnswer::WrongAuthData {
                        if let Some((_, Some(body))) = self.attempts.get(&number).copied() {
                            self.lied(height, body.peer);
                        }
                    }
                }
                self.log(format!(
                    "-> answer to attempt {number} at {height}: {answer:?}"
                ));
                let answer = match answer {
                    VerifierAnswer::Committed => Answer::Committed,
                    VerifierAnswer::Duplicate => Answer::Duplicate,
                    VerifierAnswer::WrongAuthData => Answer::WrongAuthData,
                    VerifierAnswer::Failed => Answer::Failed,
                };
                self.pipeline.answered(
                    Attempt {
                        height: Height(height),
                        number,
                    },
                    answer,
                    self.now,
                );
            }
            Pending::Checked { height, answer } => {
                let known = &mut self.known[height as usize];
                known.checking = false;
                if matches!(answer, Chk::Mismatch) && !known.committed {
                    known.error_at = Some(self.now);
                    for body in &mut known.bodies {
                        body.1 = false;
                    }
                    if let Some(Some(peer)) = self.check_from.get(&height).copied() {
                        self.lied(height, peer);
                    }
                }
                self.log(format!("-> commitment check at {height}: {answer:?}"));
                let answer = match answer {
                    Chk::Valid => Checked::Valid,
                    Chk::Mismatch => Checked::Mismatch,
                    Chk::ParentUnknown => Checked::ParentUnknown,
                };
                self.pipeline.checked(Height(height), answer, self.now);
            }
            Pending::State { height, hash } => {
                let held = height <= self.tip && self.chain.hash(height) == hash;
                if held {
                    self.told_committed(height..height + 1);
                }
                self.log(format!(
                    "-> the state {} {height}",
                    if held { "holds" } else { "does not hold" }
                ));
                self.pipeline
                    .state_answered(Height(height), hash, held, self.now);
            }
            Pending::BestChain => {
                self.told_committed(1..self.tip + 1);
                let pairs = self.chain.pairs(self.line_first, self.tip);
                self.log(format!("-> the state's best chain is at {}", self.tip));
                self.pipeline.best_chain(Height(self.tip), &pairs, self.now);
                if self.tip >= self.range_end && self.tip < self.params.len {
                    self.send_line();
                }
            }
        }
        self.pump()
    }

    /// `peer` lied about the body at `height`: the pipeline must blame it, and may hold
    /// none of its bodies.
    fn lied(&mut self, height: u32, peer: Peer) {
        self.expected_blames.push(peer);
        let failed = &mut self.known[height as usize].failed_senders;
        if !failed.contains(&peer) {
            failed.push(peer);
        }
        for known in &mut self.known {
            if known.bodies.iter().any(|body| body.0 == peer) {
                known.error_at = Some(self.now);
            }
            for body in &mut known.bodies {
                if body.0 == peer {
                    body.1 = false;
                }
            }
        }
    }

    /// The verifier gets a block.
    fn hand_down(&mut self, number: u64, height: u32, body: Option<Body>, tampered: bool) {
        if self.params.careful {
            let answer = if self.other_copies.contains_key(&height) {
                if let Some(copy) = self.other_copies.get_mut(&height) {
                    copy.1 = true;
                }
                VerifierAnswer::Duplicate
            } else if height <= self.tip {
                VerifierAnswer::Duplicate
            } else if height == self.tip + 1 {
                if tampered {
                    VerifierAnswer::WrongAuthData
                } else {
                    self.commit_in_state(height);
                    VerifierAnswer::Committed
                }
            } else {
                VerifierAnswer::Failed
            };
            self.pending.push(Pending::Answer {
                number,
                height,
                answer,
            });
            let _ = body;
            return;
        }

        if height <= self.tip {
            self.pending.push(Pending::Answer {
                number,
                height,
                answer: VerifierAnswer::Duplicate,
            });
            return;
        }
        if let Some(copy) = self.other_copies.get_mut(&height) {
            copy.1 = true;
            self.pending.push(Pending::Answer {
                number,
                height,
                answer: VerifierAnswer::Duplicate,
            });
            return;
        }
        if let Some((older, _)) = self.verifier.queue.insert(height, (number, tampered)) {
            // A newer copy replaces the older one, and the older caller gets an error.
            let answer = if older % 2 == 0 {
                VerifierAnswer::Failed
            } else {
                VerifierAnswer::Duplicate
            };
            self.pending.push(Pending::Answer {
                number: older,
                height,
                answer,
            });
        }
        self.commit_ranges();
    }

    /// The checkpoint verifier commits every complete range above the state tip.
    fn commit_ranges(&mut self) {
        loop {
            let first = self.tip + 1;
            if first > self.params.len {
                return;
            }
            let end = self.checkpoint_at_or_above(first);
            if !(first..=end).all(|h| self.verifier.queue.contains_key(&h)) {
                return;
            }
            for height in first..=end {
                let (number, tampered) = self
                    .verifier
                    .queue
                    .remove(&height)
                    .expect("the range is complete");
                if tampered {
                    self.pending.push(Pending::Answer {
                        number,
                        height,
                        answer: VerifierAnswer::WrongAuthData,
                    });
                    for later in height + 1..=end {
                        if let Some((number, _)) = self.verifier.queue.remove(&later) {
                            self.pending.push(Pending::Answer {
                                number,
                                height: later,
                                answer: VerifierAnswer::Failed,
                            });
                        }
                    }
                    self.log(format!(
                        "   the commit of {height} fails: its authorizing data was changed"
                    ));
                    return;
                }
                self.commit_in_state(height);
                self.pending.push(Pending::Answer {
                    number,
                    height,
                    answer: VerifierAnswer::Committed,
                });
            }
            self.log(format!("   the verifier commits {first} to {end}"));
        }
    }

    // The steps.

    fn run_step(&mut self, step: Step<Peer>) -> Result<(), String> {
        self.log(format!("<- {}", describe(&step)));
        match step {
            Step::Fetch { unit, avoid } => self.fetch(unit, avoid)?,
            Step::Check { bound } => {
                if !self.params.careful {
                    return Err("a commitment check under the bulk rules".into());
                }
                let height = bound.height.0;
                self.check_order(height, "checked")?;
                if self.known[height as usize].committed {
                    return Err(format!("checked {height}, which it was told is committed"));
                }
                let tampered = self
                    .body_of(&bound.block)
                    .map_or_else(|| is_tampered(&bound.block), |body| body.tampered);
                let answer = if height > self.tip + 1 {
                    Chk::ParentUnknown
                } else if tampered {
                    Chk::Mismatch
                } else {
                    Chk::Valid
                };
                self.known[height as usize].checking = true;
                self.check_from.insert(height, bound.from);
                self.pending.push(Pending::Checked { height, answer });
            }
            Step::HandDown { attempt, block } => {
                let (height, number) = (attempt.height.0, attempt.number);
                if self.attempts.contains_key(&number) {
                    return Err(format!("attempt number {number} was used twice"));
                }
                if height == 0
                    || height > self.header_tip
                    || block.hash() != self.chain.hash(height)
                {
                    return Err(format!(
                        "handed down a block at {height} that is not on the line"
                    ));
                }
                if self.known[height as usize].committed {
                    return Err(format!(
                        "handed down {height} again after it was told that it is committed"
                    ));
                }
                // A block already with the verifier may be handed down again at any time.
                if !self.known[height as usize].down() {
                    self.check_order(height, "handed down")?;
                }
                let body = self.body_of(&block);
                let tampered = body.map_or_else(|| is_tampered(&block), |b| b.tampered);
                self.attempts.insert(number, (height, body));
                let known = &mut self.known[height as usize];
                known.latest = Some(number);
                known.latest_failed = false;
                known.latest_duplicate = false;
                known.checking = false;
                self.hand_down(number, height, body, tampered);
            }
            Step::AskState { height, hash } => {
                if self.chain.hash(height.0) != hash {
                    return Err(format!(
                        "asked the state for a hash at {} that is not on the line",
                        height.0
                    ));
                }
                self.pending.push(Pending::State {
                    height: height.0,
                    hash,
                });
            }
            Step::Blame { from } => {
                if !self.misbehaved.contains(&from) {
                    return Err(format!("blamed peer {from}, which sent nothing wrong"));
                }
                if let Some(i) = self.expected_blames.iter().position(|p| *p == from) {
                    self.expected_blames.remove(i);
                }
            }
            Step::RejectHeader { hash } => {
                return Err(format!(
                    "cut the headers from {hash}, but every block of this chain is valid"
                ));
            }
            Step::ReadLine => self.line_due = true,
            Step::RestartRound => {
                if self.now - self.last_commit_known < STALL {
                    return Err(format!(
                        "restarted the round {} after the state tip rose",
                        secs(self.now - self.last_commit_known)
                    ));
                }
                self.coverage.restarts += 1;
                let places: Vec<Option<Place>> = (1..=self.params.len)
                    .map(|h| self.pipeline.place(Height(h)))
                    .collect();
                if places.iter().any(|p| matches!(p, Some(Place::Held))) {
                    self.coverage.restarts_with_held += 1;
                }
                if self.known.iter().any(Known::down) {
                    self.coverage.restarts_with_down += 1;
                }
                if !self.calls.is_empty() {
                    self.coverage.restarts_with_open_calls += 1;
                }
                self.log(format!(
                    "   the engine drops {} open calls",
                    self.calls.len()
                ));
                self.calls.clear();
                self.line_due = true;
            }
            Step::TellOperator { waiting_for, since } => {
                if self.now - self.last_commit_known < TELL || since < TELL {
                    return Err(format!(
                        "told the operator after {} without a commit (it said {})",
                        secs(self.now - self.last_commit_known),
                        secs(since)
                    ));
                }
                let _ = waiting_for;
            }
        }
        Ok(())
    }

    fn body_of(&self, block: &Arc<Block>) -> Option<Body> {
        self.bodies.get(&(Arc::as_ptr(block) as usize)).copied()
    }

    /// A block goes to the verifier only if every block below it is committed or
    /// already with the verifier.
    fn check_order(&self, height: u32, what: &str) -> Result<(), String> {
        for below in 1..height {
            let known = &self.known[below as usize];
            if !known.committed && !known.down() {
                return Err(format!(
                    "{what} {height} while {below} is neither committed nor with the verifier"
                ));
            }
        }
        Ok(())
    }

    fn fetch(&mut self, unit: Unit, avoid: Vec<Peer>) -> Result<(), String> {
        let first = unit.first.0;
        let len = unit.hashes.len() as u32;
        if len == 0 {
            return Err("asked for an empty unit".into());
        }
        let asked_again = (first..first + len).all(|h| self.calls.iter().any(|c| c.contains(h)));
        if len > self.call_size && !asked_again {
            return Err(format!(
                "asked for {len} blocks in one call, but a call takes {}",
                self.call_size
            ));
        }
        for (i, hash) in unit.hashes.iter().enumerate() {
            let height = first + i as u32;
            if height < self.line_first
                || height > self.header_tip
                || self.chain.hash(height) != *hash
            {
                return Err(format!(
                    "asked for a hash at {height} that has no stored header on the line"
                ));
            }
            let known = &self.known[height as usize];
            if known.committed {
                return Err(format!(
                    "asked for {height}, which it was told is committed"
                ));
            }
            if known.down() {
                return Err(format!("asked for {height}, which is with the verifier"));
            }
            if !known.bodies.is_empty() && known.bodies.iter().all(|b| b.1) {
                return Err(format!("asked for {height}, whose body it holds"));
            }
            for sender in &known.failed_senders {
                if !avoid.contains(sender) {
                    return Err(format!(
                        "asked for {height} without avoiding peer {sender}, which failed it before"
                    ));
                }
            }
        }
        // Pick a peer the pipeline does not avoid.
        let mut peer = None;
        for i in 0..PEERS {
            let candidate = (self.next_peer + i) % PEERS;
            if !avoid.contains(&candidate) {
                peer = Some(candidate);
                break;
            }
        }
        let peer = peer.unwrap_or(self.next_peer % PEERS);
        self.next_peer = (peer + 1) % PEERS;
        self.log(format!("   the network sends it to peer {peer}"));
        self.calls.push(Call {
            first,
            hashes: unit.hashes,
            peer,
        });
        Ok(())
    }

    // The checks after each event.

    /// The lowest range, as the pipeline knows it: from the lowest block it was not
    /// told is committed, to the end of the range it was given.
    fn lowest_range(&self) -> Option<(u32, u32)> {
        let lo = (1..=self.header_tip).find(|h| !self.known[*h as usize].committed)?;
        let hi = if self.params.careful {
            lo
        } else {
            if lo > self.range_end {
                // The pipeline has not been told where the next range ends.
                return None;
            }
            self.range_end.min(self.header_tip)
        };
        Some((lo, hi))
    }

    /// The largest wire size of a block of this chain.
    fn largest(&self) -> u64 {
        (1..=self.params.len)
            .map(|h| self.params.size(h))
            .max()
            .unwrap_or(0)
    }

    /// The most that the lowest range can add to the charge: its bodies at three times their
    /// wire bytes, and each of its open calls at the most that a call reserves.
    fn lowest_charge_bound(&self, places: &[Option<Place>]) -> u64 {
        let Some((lo, hi)) = self.lowest_range() else {
            return 0;
        };
        (lo..=hi)
            .map(|height| match places[height as usize] {
                Some(Place::AskedFor) => 4 * MAX_BLOCK_BYTES,
                Some(Place::Held | Place::WithTheVerifier | Place::Waiting) => {
                    3 * self.params.size(height)
                }
                _ => 0,
            })
            .sum()
    }

    /// Fails if `steps` ask for a new unit above the lowest range while the charge above it,
    /// `charge` less what the lowest range may hold, was already at the window.
    fn check_room(
        &self,
        steps: &[Step<Peer>],
        lowest: Option<(u32, u32)>,
        charge: u64,
        lowest_bound: u64,
    ) -> Result<(), String> {
        let Some((_, hi)) = lowest else {
            return Ok(());
        };
        let full = charge.saturating_sub(lowest_bound) >= self.params.window;
        for step in steps {
            if let Step::Fetch { unit, .. } = step {
                let first = unit.first.0;
                let again = (first..first + unit.hashes.len() as u32)
                    .any(|h| self.calls.iter().any(|c| c.contains(h)));
                if full && first > hi && !again {
                    return Err(format!(
                        "asked for {first} above the lowest range while the charge ({charge}) \
                         was at the window of {}",
                        self.params.window
                    ));
                }
            }
        }
        Ok(())
    }

    fn check_quiet(&mut self) -> Result<(), String> {
        let places: Vec<Option<Place>> = (0..=self.params.len)
            .map(|h| self.pipeline.place(Height(h)))
            .collect();

        // A block is in one place, and the place matches what the pipeline was told.
        for height in 1..=self.params.len {
            let known = &self.known[height as usize];
            let place = &places[height as usize];
            let on_line = height >= self.line_first && height <= self.header_tip;
            if known.committed {
                if let Some(place) = place {
                    return Err(format!(
                        "{height} is {} after the pipeline was told it is committed",
                        place_name(place)
                    ));
                }
                continue;
            }
            let Some(place) = place else {
                if on_line {
                    return Err(format!("{height} is on the line, but in no place"));
                }
                continue;
            };
            match place {
                Place::OnTheLine => {
                    if known.down() {
                        return Err(format!(
                            "{height} is with the verifier, but shown on the line"
                        ));
                    }
                }
                Place::AskedFor => {
                    if !self.calls.iter().any(|c| c.contains(height)) {
                        return Err(format!("{height} is asked for, but no call for it is open"));
                    }
                }
                Place::Held => {
                    if known.down() {
                        return Err(format!("{height} is with the verifier, but shown as held"));
                    }
                    if !known.bodies.iter().any(|b| b.1) {
                        return Err(format!("{height} is held, but no body it may hold arrived"));
                    }
                }
                Place::WithTheVerifier => {
                    if !known.down() && !known.checking {
                        return Err(format!(
                            "{height} is with the verifier, but it was not handed down, or its \
                             last attempt failed"
                        ));
                    }
                }
                Place::Waiting => {
                    if !known.down() || !known.latest_duplicate {
                        return Err(format!(
                            "{height} is waiting, but its last attempt was not answered duplicate"
                        ));
                    }
                }
            }
        }

        let lowest = self.lowest_range();
        let in_lowest = |h: u32| lowest.is_some_and(|(lo, hi)| h >= lo && h <= hi);

        // No limit refuses the lowest range.
        if let Some((lo, hi)) = lowest {
            for height in lo..=hi {
                if matches!(places[height as usize], Some(Place::OnTheLine)) {
                    let known = &self.known[height as usize];
                    let backing_off = known.error_at.is_some_and(|at| self.now - at < RETRY);
                    if !backing_off {
                        return Err(format!(
                            "{height} is in the lowest range ({lo} to {hi}), but it is not asked for"
                        ));
                    }
                }
            }
        }

        // The charge passes the window by at most what the calls open above the lowest
        // range can bring, and what the lowest range holds.
        let charge = self.pipeline.charge();
        let largest = self.largest();
        let allowed = self.params.window
            + self.lowest_charge_bound(&places)
            + u64::from(self.params.open_calls + 1) * u64::from(self.max_call_size) * 3 * largest;
        if charge > allowed {
            return Err(format!(
                "the charge is {charge} bytes, more than the window of {} allows with the \
                 lowest range and the open calls ({allowed})",
                self.params.window
            ));
        }

        // The caps on open calls and on blocks with the verifier.
        let frontier = (1..=self.header_tip).find(|h| {
            let known = &self.known[*h as usize];
            !known.committed
                && !known.down()
                && !known.checking
                && !known.bodies.iter().any(|b| b.1)
        });
        // A call asked for again, for the frontier, overlaps the first one: count them as one.
        let mut spans: Vec<(u32, u32)> = self
            .calls
            .iter()
            .filter(|c| {
                let all_committed = (c.first..c.first + c.hashes.len() as u32)
                    .all(|h| self.known[h as usize].committed);
                !all_committed
                    && match lowest {
                        Some((_, hi)) => c.first > hi,
                        None => true,
                    }
            })
            .map(|c| (c.first, c.first + c.hashes.len() as u32 - 1))
            .collect();
        spans.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::new();
        for (first, last) in spans {
            match merged.last_mut() {
                Some(prev) if first <= prev.1 => prev.1 = prev.1.max(last),
                _ => merged.push((first, last)),
            }
        }
        let open_above = merged
            .iter()
            .filter(|(first, last)| !frontier.is_some_and(|f| f >= *first && f <= *last))
            .count() as u32;
        if open_above > self.params.open_calls {
            return Err(format!(
                "{open_above} calls are open above the lowest range, more than {}",
                self.params.open_calls
            ));
        }
        let mut down = 0;
        let mut down_lowest = 0;
        let mut bytes = 0;
        for height in 1..=self.params.len {
            let known = &self.known[height as usize];
            if known.down() || (known.checking && !known.committed) {
                down += 1;
                bytes += self.params.size(height);
                if in_lowest(height) {
                    down_lowest += 1;
                }
            }
        }
        if down > self.params.out_blocks.max(down_lowest) {
            return Err(format!(
                "{down} blocks are with the verifier, more than {} ({down_lowest} of them in the \
                 lowest range)",
                self.params.out_blocks
            ));
        }
        if down > down_lowest && bytes > self.params.out_bytes + largest {
            return Err(format!(
                "{bytes} bytes are with the verifier, more than {}",
                self.params.out_bytes
            ));
        }

        // Every sender that lied is blamed.
        if let Some(peer) = self.expected_blames.first() {
            return Err(format!(
                "peer {peer} sent a body that was wrong, but was not blamed"
            ));
        }

        // What this run covers.
        if let Some((lo, hi)) = lowest {
            if !self.params.careful && charge >= self.params.window {
                let mut gaps = 0;
                for height in lo..=hi {
                    let gap = matches!(
                        places[height as usize],
                        Some(Place::OnTheLine | Place::AskedFor)
                    );
                    let above_held = (height + 1..=hi).any(|h| {
                        matches!(
                            places[h as usize],
                            Some(Place::Held | Place::WithTheVerifier | Place::Waiting)
                        )
                    });
                    if gap && above_held {
                        gaps += 1;
                    }
                }
                if gaps >= 2 {
                    self.coverage.two_gaps_with_window_full += 1;
                }
            }
        }
        Ok(())
    }
}

fn span(first: u32, len: u32) -> String {
    if len == 1 {
        first.to_string()
    } else {
        format!("{first}..={}", first + len - 1)
    }
}

fn secs(d: Duration) -> String {
    format!("{:.3}s", d.as_secs_f64())
}

pub(super) fn place_name(place: &Place) -> &'static str {
    match place {
        Place::OnTheLine => "on the line",
        Place::AskedFor => "asked for",
        Place::Held => "held",
        Place::WithTheVerifier => "with the verifier",
        Place::Waiting => "waiting",
    }
}

/// A step, in words.
pub(super) fn describe(step: &Step<Peer>) -> String {
    match step {
        Step::Fetch { unit, avoid } => format!(
            "fetch {}{}",
            span(unit.first.0, unit.hashes.len() as u32),
            if avoid.is_empty() {
                String::new()
            } else {
                format!(", avoiding peers {avoid:?}")
            }
        ),
        Step::Check { bound } => format!("check the commitment of {}", bound.height.0),
        Step::HandDown { attempt, .. } => {
            format!("hand down {}, attempt {}", attempt.height.0, attempt.number)
        }
        Step::AskState { height, .. } => format!("ask the state whether it holds {}", height.0),
        Step::Blame { from } => format!("blame peer {from}"),
        Step::RejectHeader { hash } => format!("cut the headers from {hash}"),
        Step::ReadLine => "read the line again".into(),
        Step::RestartRound => "restart the round".into(),
        Step::TellOperator { waiting_for, since } => format!(
            "tell the operator: waiting for {} for {}",
            match waiting_for {
                WaitingFor::Peers => "peers",
                WaitingFor::Verifier => "the verifier",
            },
            secs(*since)
        ),
    }
}
