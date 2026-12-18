//! The body pipeline: which block to ask for, hold or hand to the verifier next.
//!
//! The pipeline does no work itself. Events go in, and [`Step`]s come out. It has no network, no
//! state, no task and no clock: every call takes the time as `now`. The engine's one task owns it,
//! does the steps, and feeds the results back. So it needs no lock, and it is tested without any
//! service.
//!
//! # A block's way through
//!
//! Every block is in one [`Place`] at a time. It starts on the line, the verified headers whose
//! blocks the state doesn't have. It is asked for in a [`Unit`], a run of blocks in one call. The
//! body that arrives is held until it is the block's turn, and then it is handed to the verifier in
//! height order. When the verifier or the state says that the state has the block, it leaves.
//!
//! # Rules that keep it moving
//!
//! - **No limit applies to the lowest range**, the blocks that the state needs next. Nothing above
//!   them can commit before they do, so a limit that stops them would never clear.
//! - **"Duplicate" isn't "committed".** The verifier gives that answer when it has a copy of the
//!   block from someone else, which can still fail. So the block waits, with its body, until the
//!   state has it, and goes down again if the state doesn't.
//! - **A lost answer isn't waited for.** A block that gets no answer goes down again. Attempts have
//!   numbers, because the old answer can still come. "Committed" counts from any attempt, since the
//!   hash is the same. Every other answer only counts from the latest one.
//! - **After a failed checkpoint commit, the lowest block with the verifier goes down every
//!   [`RETRY`]** until the failed block is committed. That does no harm: the verifier replaces a copy
//!   that is still queued, and refuses one that it has already verified.

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use zebra_chain::block::{self, Block, Height, MAX_BLOCK_BYTES};

#[cfg(test)]
mod tests;

/// How long the pipeline waits before it asks again: for the lowest missing block, about a block
/// whose answer was "duplicate", for a block that failed to commit, and after a failed checkpoint
/// commit.
pub const RETRY: Duration = Duration::from_secs(5);

/// How long the verifier has to answer, and how long the pipeline can make no progress before the
/// round starts again.
///
/// The same as the time that [`ChainSync`](crate::components::ChainSync) gives each block. Below
/// the last checkpoint nothing commits until a whole checkpoint range has arrived, and a busy state
/// can hold commits for minutes.
pub const NO_PROGRESS: Duration = crate::components::sync::BLOCK_VERIFY_TIMEOUT;

/// How long there can be no commit before the operator is told.
pub const NO_COMMIT: Duration = Duration::from_secs(10 * 60);

/// How much memory a decoded block can use, for each byte of its wire size.
const MEMORY_FACTOR: u64 = 3;

/// How many of the latest bodies predict the size of the bodies that are asked for.
const RECENT_BODIES: usize = 64;

/// The limits and rules that differ below and above the last checkpoint.
#[derive(Copy, Clone, Debug)]
pub struct Rules {
    /// Whether a block's commitments are checked before the verifier gets it. Only then can the
    /// verifier's answer say that the block's header is of no use.
    pub careful: bool,
    /// The most memory for the bodies that are held or asked for, in bytes.
    pub window: u64,
    /// The most blocks with the verifier, including those that wait after a duplicate answer.
    pub out_blocks: u32,
    /// The most wire bytes with the verifier, counted like `out_blocks`.
    pub out_bytes: u64,
    /// The most open calls, not counting calls for the lowest range.
    pub open_calls: u32,
}

/// Consecutive blocks that are asked for in one call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    /// The height of the first block.
    pub first: Height,
    /// The hashes of the blocks, in height order.
    pub hashes: Arc<[block::Hash]>,
}

/// A body that was matched to its stored header.
#[derive(Clone, Debug)]
pub struct Bound<P> {
    /// The height of the header.
    pub height: Height,
    /// The block.
    pub block: Arc<Block>,
    /// The serialized size of the block.
    pub wire_bytes: u64,
    /// Who sent the body, if that is known.
    pub from: Option<P>,
}

/// One time that a block was handed to the verifier.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Attempt {
    /// The height of the block.
    pub height: Height,
    /// A number that is never used again.
    pub number: u64,
}

/// The verifier's answer about a block.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    /// The state has the block.
    Committed,
    /// The verifier or the state has a copy of the block, which can still fail.
    Duplicate,
    /// The body's authorizing data isn't what the header commits to, so its sender lied.
    WrongAuthData,
    /// The block itself isn't acceptable, whoever sends it.
    Rejected,
    /// Any other error. It says nothing about the block or its sender.
    Failed,
}

/// The answer of the check that a header commits to its body and to the chain below it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Checked {
    /// The header commits to all of the body.
    Valid,
    /// The body's authorizing data isn't what the header commits to, so its sender lied.
    Mismatch,
    /// The state doesn't have the block's parent.
    ParentUnknown,
    /// The header is too old to commit to authorizing data.
    BeforeNu5,
}

/// What a sync that makes no progress is waiting for.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum WaitingFor {
    /// A peer has to send the next block or header.
    Peers,
    /// The verifier or the state has to commit the next block.
    Verifier,
}

/// Something that the engine must do for the pipeline.
#[derive(Clone, Debug)]
pub enum Step<P> {
    /// Ask for the blocks of `unit`, if possible not from the senders in `avoid`. Then call
    /// [`Pipeline::fetched`].
    Fetch {
        /// The blocks.
        unit: Unit,
        /// The senders that failed to deliver one of the blocks.
        avoid: Vec<P>,
    },
    /// Check the commitments of this block's header. Then call [`Pipeline::checked`].
    Check {
        /// The block.
        bound: Bound<P>,
    },
    /// Hand this block to the verifier. Then call [`Pipeline::answered`].
    HandDown {
        /// Identifies the answer.
        attempt: Attempt,
        /// The block.
        block: Arc<Block>,
    },
    /// Ask whether any chain of the state has this block. Then call [`Pipeline::state_answered`].
    AskState {
        /// The height of the block.
        height: Height,
        /// The hash of the block.
        hash: block::Hash,
    },
    /// Report the sender of a forged body.
    Blame {
        /// The sender.
        from: P,
    },
    /// Cut the header chain at this header, because its block isn't acceptable.
    RejectHeader {
        /// The hash of the header.
        hash: block::Hash,
    },
    /// Read the header line again. Then call [`Pipeline::line`].
    ReadLine,
    /// Drop the open calls and read the header line again. Then call [`Pipeline::line`].
    RestartRound,
    /// Tell the operator that nothing was committed for too long.
    TellOperator {
        /// What the sync is waiting for.
        waiting_for: WaitingFor,
        /// How long ago the last block was committed.
        since: Duration,
    },
}

/// Where a block is in the pipeline.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// It has a stored header, and isn't asked for.
    OnTheLine,
    /// It is in an open call.
    AskedFor,
    /// Its body is here, and waits for its turn.
    Held,
    /// The verifier has it, and hasn't answered.
    WithTheVerifier,
    /// The verifier answered that it is a duplicate.
    Waiting,
}

/// Shows that the header commits to what the block is judged by: to all of its body, or to a
/// height that isn't its place on the header chain.
///
/// Only [`Pipeline::checked`] and [`Pipeline::wrong_height`] make one. [`Pipeline::reject_header`]
/// takes one, so a header can't be rejected for a body that someone changed, or for any block
/// below the last checkpoint.
#[derive(Copy, Clone, Debug)]
struct FullyBound(());

/// A body in the pipeline.
#[derive(Clone, Debug)]
struct Body<P> {
    block: Arc<Block>,
    wire_bytes: u64,
    from: Option<P>,
    fully_bound: Option<FullyBound>,
    /// Whether the verifier rejected the block once.
    rejected_once: bool,
}

/// Whether a held block can be handed down when it is its turn.
#[derive(Copy, Clone, Debug)]
enum Check {
    /// The commitment check is due at this time.
    Due(Instant),
    /// The commitment check is running.
    Running,
    /// The block can be handed down.
    Done,
}

#[derive(Clone, Debug)]
enum State<P> {
    OnTheLine {
        /// When the block can be asked for.
        not_before: Instant,
    },
    AskedFor {
        /// When it was asked for the last time.
        last: Instant,
        /// How much of the window is reserved for the body.
        reserved: u64,
    },
    Held {
        body: Body<P>,
        check: Check,
    },
    WithTheVerifier {
        body: Body<P>,
        attempt: u64,
        since: Instant,
    },
    Waiting {
        body: Body<P>,
        /// When to ask the state about the block.
        look_at: Instant,
    },
    /// The state has the block. It leaves the line when all the blocks below it have left.
    Committed {
        since: Instant,
    },
}

/// One height of the line.
#[derive(Clone, Debug)]
struct Slot<P> {
    hash: block::Hash,
    /// Attempts with a lower number were for another block.
    first_attempt: u64,
    /// The senders that failed to deliver the block, or sent a forged body for it.
    avoid: Vec<P>,
    /// A call for the block failed, so it is asked for alone. The peer set then routes the call by
    /// the block.
    alone: bool,
    /// The block failed to commit, so it is no progress when it arrives again.
    again: bool,
    state: State<P>,
}

impl<P: Clone + Eq> Slot<P> {
    fn avoid(&mut self, sender: &P) {
        if !self.avoid.contains(sender) {
            self.avoid.push(sender.clone());
        }
    }

    fn is_missing(&self) -> bool {
        matches!(self.state, State::OnTheLine { .. } | State::AskedFor { .. })
    }

    fn is_out(&self) -> bool {
        matches!(
            self.state,
            State::WithTheVerifier { .. } | State::Waiting { .. }
        )
    }

    fn is_in_the_state(&self) -> bool {
        matches!(self.state, State::Committed { .. })
    }

    /// The wire size of the body in the pipeline, if there is one.
    fn wire_bytes(&self) -> Option<u64> {
        match &self.state {
            State::Held { body, .. }
            | State::WithTheVerifier { body, .. }
            | State::Waiting { body, .. } => Some(body.wire_bytes),
            State::OnTheLine { .. } | State::AskedFor { .. } | State::Committed { .. } => None,
        }
    }

    /// How much of the window the block uses.
    fn charge(&self) -> u64 {
        match &self.state {
            State::AskedFor { reserved, .. } => *reserved,
            _ => self
                .wire_bytes()
                .map_or(0, |bytes| bytes.saturating_mul(MEMORY_FACTOR)),
        }
    }
}

/// A checkpoint block that failed to commit, and isn't committed yet.
#[derive(Copy, Clone, Debug)]
struct FailedCommit {
    /// The highest block that failed.
    height: Height,
    /// When to hand the lowest block down again.
    next: Instant,
}

/// The body pipeline. See the [module docs](self).
#[derive(Clone, Debug)]
pub struct Pipeline<P> {
    rules: Rules,
    /// How many blocks fit in one call.
    call_size: u32,

    /// The height of the first slot.
    first: Height,
    /// The line, from the lowest block that the state doesn't have.
    slots: VecDeque<Slot<P>>,
    /// The blocks that just left the front of the line, and when. A line that was read before they
    /// were committed can still contain them.
    left: VecDeque<(Height, block::Hash, Instant)>,
    /// The last height of the lowest range, as of the last time that the line was read.
    lowest_range_end: Height,
    /// The first height and the length of each open call.
    calls: Vec<(Height, usize)>,
    /// The wire sizes of the latest bodies.
    recent_bytes: VecDeque<u64>,

    next_attempt: u64,
    /// The highest best chain tip of the state.
    tip: Option<Height>,
    failed_commit: Option<FailedCommit>,

    /// The latest time that the pipeline was called with.
    now: Instant,
    last_commit: Instant,
    last_progress: Instant,
    /// When the operator was told, or when the last block was committed.
    last_told: Instant,

    /// The block whose commitment check is running. There is one check at a time, so its answer
    /// can't be taken for another block's.
    checking: Option<(Height, block::Hash)>,
    read_line: bool,
    steps: Vec<Step<P>>,
}

impl<P: Clone + Eq> Pipeline<P> {
    /// Returns an empty pipeline.
    pub fn new(rules: Rules, now: Instant) -> Self {
        Self {
            rules,
            call_size: 1,
            first: Height(0),
            slots: VecDeque::new(),
            left: VecDeque::new(),
            lowest_range_end: Height(0),
            calls: Vec::new(),
            recent_bytes: VecDeque::new(),
            next_attempt: 0,
            tip: None,
            failed_commit: None,
            now,
            last_commit: now,
            last_progress: now,
            last_told: now,
            checking: None,
            read_line: false,
            steps: Vec::new(),
        }
    }

    /// Sets how many blocks fit in one call.
    pub fn set_call_size(&mut self, call_size: u32) {
        self.call_size = call_size.max(1);
    }

    // # Events

    /// The header line was read: `hashes` start at `first`, the lowest block on the header chain
    /// that the state doesn't have.
    ///
    /// `lowest_range_end` is the next checkpoint, or `first` above the last checkpoint. A block
    /// stays where it is if the line still has it, and leaves the pipeline otherwise.
    pub fn line(
        &mut self,
        first: Height,
        hashes: Vec<block::Hash>,
        lowest_range_end: Height,
        now: Instant,
    ) {
        let was_behind = self.is_behind();

        let old_first = self.first;
        let mut old: VecDeque<_> = std::mem::take(&mut self.slots)
            .into_iter()
            .map(Some)
            .collect();
        self.left.retain(|(height, _, _)| *height >= first);
        let left = std::mem::take(&mut self.left);

        // Heights are far below `u32::MAX`, and the caller bounds the length of the line.
        self.slots = hashes
            .into_iter()
            .zip(first.0..)
            .map(|(hash, height)| {
                let kept = height
                    .checked_sub(old_first.0)
                    .and_then(|index| old.get_mut(index as usize)?.take())
                    .filter(|slot| slot.hash == hash)
                    .or_else(|| {
                        let (_, _, since) = left.iter().find(|(left_height, left_hash, _)| {
                            *left_height == Height(height) && *left_hash == hash
                        })?;
                        Some(Slot {
                            state: State::Committed { since: *since },
                            ..self.new_slot(hash, now)
                        })
                    })
                    // The line starts below this block, so the state doesn't have it, unless it
                    // was committed while the line was read.
                    .filter(|slot| match slot.state {
                        State::Committed { since } => now < since + RETRY,
                        _ => true,
                    });

                kept.unwrap_or_else(|| self.new_slot(hash, now))
            })
            .collect();
        self.first = first;
        self.lowest_range_end = lowest_range_end;
        self.read_line = false;
        self.drop_front();
        // The lowest range can have been committed before the line was read.
        self.read_line |=
            !self.rules.careful && !self.slots.is_empty() && self.first > lowest_range_end;

        // The clocks only run while there is something to sync.
        if !was_behind {
            self.last_progress = now;
            self.last_commit = now;
            self.last_told = now;
        }
    }

    /// The call for `unit` ended.
    ///
    /// `bound` are the bodies that arrived and match their headers. `bad` is the sender of a body
    /// that doesn't. `from` is the peer that answered the call, if it is known.
    pub fn fetched(
        &mut self,
        unit: Unit,
        bound: Vec<Bound<P>>,
        bad: Option<P>,
        from: Option<P>,
        now: Instant,
    ) {
        let call = (unit.first, unit.hashes.len());
        if let Some(index) = self.calls.iter().position(|open| *open == call) {
            self.calls.swap_remove(index);
        }

        let frontier = self.frontier().map(|index| self.height(index));
        let mut delivered = Vec::with_capacity(bound.len());
        for Bound {
            height,
            block,
            wire_bytes,
            from,
        } in bound
        {
            let hash = block.hash();
            delivered.push((height, hash));
            let Some(slot) = self.slot_mut(height, hash).filter(|slot| slot.is_missing()) else {
                continue;
            };

            slot.state = State::Held {
                body: Body {
                    block,
                    wire_bytes,
                    from,
                    fully_bound: None,
                    rejected_once: false,
                },
                check: Check::Due(now),
            };
            if frontier == Some(height) && !slot.again {
                self.last_progress = now;
            }
            self.recent_bytes.push_back(wire_bytes);
            if self.recent_bytes.len() > RECENT_BODIES {
                self.recent_bytes.pop_front();
            }
        }

        for (hash, height) in unit.hashes.iter().zip(unit.first.0..) {
            let height = Height(height);
            if delivered.contains(&(height, *hash)) {
                continue;
            }
            let is_in_other_call = self.calls.iter().any(|(first, len)| {
                // The length of a call fits in a u32, because the call size is a u32.
                (first.0..first.0.saturating_add(*len as u32)).contains(&height.0)
            });
            let Some(slot) = self.slot_mut(height, *hash) else {
                continue;
            };

            // The block can be here from another call. Its sender is still one to avoid if the
            // block has to be asked for again.
            for sender in bad.iter().chain(&from) {
                slot.avoid(sender);
            }
            if matches!(slot.state, State::AskedFor { .. }) {
                slot.alone = true;
                if !is_in_other_call {
                    slot.state = State::OnTheLine { not_before: now };
                }
            }
        }

        if let Some(from) = bad {
            self.steps.push(Step::Blame { from });
        }
    }

    /// The commitment check of the block at `height` ended.
    pub fn checked(&mut self, height: Height, answer: Checked, now: Instant) {
        // The line can have changed since the check started.
        let Some(slot) = self
            .checking
            .take()
            .filter(|(checked, _)| *checked == height)
            .and_then(|(_, hash)| self.slot_mut(height, hash))
        else {
            return;
        };
        let State::Held {
            body,
            check: check @ Check::Running,
        } = &mut slot.state
        else {
            return;
        };

        match answer {
            // Before NU5, the hash and the Merkle root already bind the whole body.
            Checked::Valid | Checked::BeforeNu5 => {
                body.fully_bound = Some(FullyBound(()));
                *check = Check::Done;
            }
            // The block is only checked once the state has every block below it on the line, so the
            // line or the best chain has changed.
            Checked::ParentUnknown => {
                *check = Check::Due(now + RETRY);
                self.read_line = true;
            }
            Checked::Mismatch => self.blame_for_auth_data(height, now),
        }
    }

    /// The header of the block with `hash` commits to another height than `height`, its place on
    /// the header chain. So no copy of the block is valid, and one body is enough to know it.
    pub fn wrong_height(&mut self, height: Height, hash: block::Hash, now: Instant) {
        // Below the last checkpoint the header is the one of a valid block, so this can't happen.
        if !self.rules.careful {
            return;
        }
        let Some(index) = self.index(height).filter(|index| {
            let slot = &self.slots[*index];
            slot.hash == hash && !slot.is_in_the_state()
        }) else {
            return;
        };
        self.reject_header(index, FullyBound(()), now);
    }

    /// The verifier answered an attempt.
    pub fn answered(&mut self, attempt: Attempt, answer: Answer, now: Instant) {
        let height = attempt.height;
        let careful = self.rules.careful;
        let Some(index) = self.index(height) else {
            return;
        };
        let slot = &mut self.slots[index];
        if attempt.number < slot.first_attempt || slot.is_in_the_state() {
            return;
        }

        if answer == Answer::Committed {
            self.enters_the_state(index, now);
            self.tip_rises(height, now);
            self.drop_front();
            return;
        }

        let State::WithTheVerifier {
            body,
            attempt: latest,
            ..
        } = &mut slot.state
        else {
            return;
        };
        if attempt.number != *latest {
            return;
        }

        match answer {
            Answer::Committed | Answer::Duplicate => {
                slot.state = State::Waiting {
                    body: body.clone(),
                    look_at: now + RETRY,
                };
                return;
            }
            Answer::WrongAuthData => self.blame_for_auth_data(height, now),
            Answer::Rejected | Answer::Failed => match (answer, body.fully_bound) {
                // One answer isn't enough to cut good headers.
                (Answer::Rejected, Some(_)) if !body.rejected_once => {
                    body.rejected_once = true;
                    slot.state = State::Held {
                        body: body.clone(),
                        check: Check::Done,
                    };
                }
                (Answer::Rejected, Some(fully_bound)) => {
                    self.reject_header(index, fully_bound, now)
                }
                _ => {
                    slot.again = true;
                    slot.state = State::OnTheLine {
                        not_before: now + RETRY,
                    };
                }
            },
        }

        if !careful {
            let failed = self.failed_commit.map_or(height, |failed| failed.height);
            self.failed_commit = Some(FailedCommit {
                height: failed.max(height),
                next: now + RETRY,
            });
        }
    }

    /// The state said whether one of its chains has the block with `hash`.
    pub fn state_answered(&mut self, height: Height, hash: block::Hash, held: bool, now: Instant) {
        let Some(index) = self
            .index(height)
            .filter(|index| self.slots[*index].hash == hash)
        else {
            return;
        };

        if held {
            if !self.slots[index].is_in_the_state() {
                self.enters_the_state(index, now);
                self.tip_rises(height, now);
                self.drop_front();
            }
        } else if matches!(self.slots[index].state, State::Waiting { .. }) {
            self.hand_down_again(index, now);
        }
    }

    /// The state's best chain moved to `tip`. `hashes` are the blocks on it at the line's heights.
    pub fn best_chain(&mut self, tip: Height, hashes: &[(Height, block::Hash)], now: Instant) {
        for (height, hash) in hashes {
            if let Some(index) = self
                .index(*height)
                .filter(|index| self.slots[*index].hash == *hash)
            {
                if !self.slots[index].is_in_the_state() {
                    self.enters_the_state(index, now);
                    self.tip_rises(*height, now);
                }
            }
        }
        if self.tip.is_none_or(|old_tip| old_tip < tip) {
            self.tip = Some(tip);
            self.tip_rises(tip, now);
        }
        self.drop_front();

        // The parent of a block that couldn't be checked might have arrived.
        for slot in &mut self.slots {
            if let State::Held {
                check: Check::Due(at),
                ..
            } = &mut slot.state
            {
                *at = now.min(*at);
            }
        }
    }

    // # Steps

    /// Returns every step that is due at `now`, in the order to do them. A step is returned once.
    pub fn steps(&mut self, now: Instant) -> Vec<Step<P>> {
        self.now = now;

        let restarts = self.run_clocks(now);
        self.hand_down(now);
        // A round that starts again reads the line first.
        if !restarts {
            self.plan(now);
        }

        if std::mem::take(&mut self.read_line) {
            self.steps.push(Step::ReadLine);
        }
        std::mem::take(&mut self.steps)
    }

    /// Returns when to call [`Self::steps`] next, if no event comes first.
    pub fn next_deadline(&self) -> Option<Instant> {
        let mut deadlines = Vec::new();

        if let Some(slot) = self.frontier().map(|index| &self.slots[index]) {
            if let State::AskedFor { last, .. } = slot.state {
                deadlines.push(last + RETRY);
            }
        }
        if let Some(slot) = self.lowest_waiting().map(|index| &self.slots[index]) {
            if let State::Waiting { look_at, .. } = slot.state {
                deadlines.push(look_at);
            }
        }
        for slot in &self.slots {
            match slot.state {
                State::OnTheLine { not_before } => deadlines.push(not_before),
                State::Held {
                    check: Check::Due(at),
                    ..
                } => deadlines.push(at),
                State::WithTheVerifier { since, .. } => {
                    deadlines.push(since.max(self.last_commit) + NO_PROGRESS)
                }
                _ => {}
            }
        }
        if let Some(failed) = self.failed_commit {
            deadlines.push(failed.next);
        }
        if self.is_behind() {
            deadlines.push(self.last_progress + NO_PROGRESS);
            deadlines.push(self.last_told + NO_COMMIT);
        }

        // A block that could already be asked for or checked waits for an event, not for a time.
        deadlines
            .into_iter()
            .filter(|deadline| *deadline > self.now)
            .min()
    }

    // # For tests and metrics

    /// How much of the window is in use, including by the lowest range, which no limit applies to.
    pub fn charge(&self) -> u64 {
        self.slots.iter().map(Slot::charge).sum()
    }

    /// Where the block at `height` is, if it is in the pipeline.
    pub fn place(&self, height: Height) -> Option<Place> {
        match self.slots.get(self.index(height)?)?.state {
            State::OnTheLine { .. } => Some(Place::OnTheLine),
            State::AskedFor { .. } => Some(Place::AskedFor),
            State::Held { .. } => Some(Place::Held),
            State::WithTheVerifier { .. } => Some(Place::WithTheVerifier),
            State::Waiting { .. } => Some(Place::Waiting),
            State::Committed { .. } => None,
        }
    }

    /// What the sync is waiting for, and since when no block was committed. `None` if the state has
    /// every block on the line, so there is nothing to sync.
    pub fn waiting(&self, now: Instant) -> Option<(WaitingFor, Duration)> {
        self.is_behind().then(|| {
            let waiting_for = match self.slots.front() {
                Some(slot) if !slot.is_missing() => WaitingFor::Verifier,
                _ => WaitingFor::Peers,
            };
            (waiting_for, now.saturating_duration_since(self.last_commit))
        })
    }

    /// Whether the block with `hash` at `height` is the last one that was committed since the line
    /// was read.
    ///
    /// The blocks leave the line in the order of the chain. So a best chain tip at this block is
    /// the pipeline's own progress, and a tip at a block that left before it is not: the best
    /// chain has moved back.
    pub fn left_last(&self, height: Height, hash: block::Hash) -> bool {
        self.left
            .back()
            .is_some_and(|(left_height, left_hash, _)| (*left_height, *left_hash) == (height, hash))
    }

    /// How many blocks are on the line.
    pub fn line_len(&self) -> usize {
        self.slots.len()
    }

    /// Whether the line has all of the lowest range.
    pub fn has_lowest_range(&self) -> bool {
        self.height(self.slots.len()) > self.lowest_range_end
    }

    /// Returns the line up to the block with `hash` at `height`, or nothing if that block isn't on
    /// the line.
    pub fn line_up_to(&self, height: Height, hash: block::Hash) -> Vec<(Height, block::Hash)> {
        match self.index(height) {
            Some(last) if self.slots[last].hash == hash => (0..=last)
                .map(|index| (self.height(index), self.slots[index].hash))
                .collect(),
            _ => Vec::new(),
        }
    }

    // # The line

    fn new_slot(&self, hash: block::Hash, now: Instant) -> Slot<P> {
        Slot {
            hash,
            first_attempt: self.next_attempt,
            avoid: Vec::new(),
            alone: false,
            again: false,
            state: State::OnTheLine { not_before: now },
        }
    }

    fn index(&self, height: Height) -> Option<usize> {
        let index = height.0.checked_sub(self.first.0)? as usize;
        (index < self.slots.len()).then_some(index)
    }

    fn height(&self, index: usize) -> Height {
        // The line is much shorter than the highest block height.
        Height(self.first.0.saturating_add(index as u32))
    }

    fn slot_mut(&mut self, height: Height, hash: block::Hash) -> Option<&mut Slot<P>> {
        let index = self.index(height)?;
        self.slots.get_mut(index).filter(|slot| slot.hash == hash)
    }

    /// The lowest block whose body isn't here.
    fn frontier(&self) -> Option<usize> {
        self.slots.iter().position(Slot::is_missing)
    }

    fn lowest_waiting(&self) -> Option<usize> {
        self.slots
            .iter()
            .position(|slot| matches!(slot.state, State::Waiting { .. }))
    }

    /// Whether no limit applies to the block at `index`: it is in the range that the state needs
    /// next, or it is the next block.
    fn is_lowest(&self, index: usize) -> bool {
        index == 0 || self.height(index) <= self.lowest_range_end
    }

    /// Whether the verified headers are ahead of the state, or the state is below the last
    /// checkpoint.
    fn is_behind(&self) -> bool {
        !self.rules.careful || !self.slots.is_empty()
    }

    fn enters_the_state(&mut self, index: usize, now: Instant) {
        self.slots[index].state = State::Committed { since: now };
    }

    /// Removes the blocks at the front that the state has.
    fn drop_front(&mut self) {
        while let Some(slot) = self.slots.front() {
            let State::Committed { since } = slot.state else {
                break;
            };
            self.left.push_back((self.first, slot.hash, since));
            if self.first == self.lowest_range_end && !self.rules.careful {
                // The next checkpoint range is now the lowest one.
                self.read_line = true;
            }
            self.slots.pop_front();
            self.first = Height(self.first.0.saturating_add(1));

            // The line can be a part of the header chain, so there can be more above its end.
            self.read_line |= self.slots.is_empty();
        }
    }

    /// Records that the state committed a block at `height`.
    fn tip_rises(&mut self, height: Height, now: Instant) {
        self.last_commit = now;
        self.last_progress = now;
        self.last_told = now;
        // The answers of the blocks below the failed one can come after its own.
        self.failed_commit = self.failed_commit.filter(|failed| height < failed.height);
    }

    /// Blames the sender of the block at `height` for a body that isn't what the header commits to,
    /// and asks for that body and the other ones from that sender again.
    fn blame_for_auth_data(&mut self, height: Height, now: Instant) {
        let Some(index) = self.index(height) else {
            return;
        };
        let sender = match &self.slots[index].state {
            State::Held { body, .. } | State::WithTheVerifier { body, .. } => body.from.clone(),
            _ => None,
        };
        self.slots[index].again = true;
        self.slots[index].state = State::OnTheLine { not_before: now };

        let Some(sender) = sender else {
            return;
        };
        self.slots[index].avoid(&sender);
        for slot in &mut self.slots {
            if matches!(&slot.state, State::Held { body, .. } if body.from.as_ref() == Some(&sender))
            {
                slot.avoid(&sender);
                slot.state = State::OnTheLine { not_before: now };
            }
        }
        self.steps.push(Step::Blame { from: sender });
    }

    /// Rejects the header of the block at `index`, whose body it commits to.
    fn reject_header(&mut self, index: usize, _fully_bound: FullyBound, now: Instant) {
        let slot = &mut self.slots[index];
        slot.again = true;
        // The line is read again before this, without the block.
        slot.state = State::OnTheLine {
            not_before: now + RETRY,
        };
        self.steps.push(Step::RejectHeader { hash: slot.hash });
        self.read_line = true;
    }

    // # The clocks

    /// Does what is due at `now`, and returns whether the round starts again.
    fn run_clocks(&mut self, now: Instant) -> bool {
        let restarts = self.is_behind() && now >= self.last_progress + NO_PROGRESS;
        if restarts {
            self.last_progress = now;
            self.calls.clear();
            for slot in &mut self.slots {
                if matches!(slot.state, State::AskedFor { .. }) {
                    slot.state = State::OnTheLine { not_before: now };
                }
            }
            self.read_line = false;
            self.steps.push(Step::RestartRound);
        }

        if let Some((waiting_for, since)) = self
            .waiting(now)
            .filter(|_| now >= self.last_told + NO_COMMIT)
        {
            self.last_told = now;
            self.steps.push(Step::TellOperator { waiting_for, since });
        }

        // A commit that never answers.
        for index in 0..self.slots.len() {
            if let State::WithTheVerifier { since, .. } = self.slots[index].state {
                if now >= since.max(self.last_commit) + NO_PROGRESS {
                    self.hand_down_again(index, now);
                }
            }
        }

        // A failed checkpoint commit.
        if let Some(failed) = self
            .failed_commit
            .as_mut()
            .filter(|failed| now >= failed.next)
        {
            failed.next = now + RETRY;
            let lowest = self
                .slots
                .iter()
                .position(|slot| matches!(slot.state, State::WithTheVerifier { .. }));
            if let Some(index) = lowest {
                self.hand_down_again(index, now);
            }
        }

        // A duplicate answer.
        if let Some(index) = self.lowest_waiting() {
            let height = self.height(index);
            let slot = &mut self.slots[index];
            if let State::Waiting { look_at, .. } = &mut slot.state {
                if now >= *look_at {
                    *look_at = now + RETRY;
                    self.steps.push(Step::AskState {
                        height,
                        hash: slot.hash,
                    });
                }
            }
        }

        // A call for the lowest missing block that takes too long. The block is asked for again,
        // alone, and the first call stays open. The call's other blocks aren't asked for again with
        // it: a peer that can't answer a call for several blocks in time can still answer a call
        // for one.
        //
        // Above the lowest range the open calls have a limit. The calls for this block count as
        // one of them, so it is only asked for again while the other open calls are below the
        // limit. A call stays open until it ends, also after its blocks arrived from another one.
        if let Some(frontier) = self.frontier() {
            if let State::AskedFor { last, .. } = self.slots[frontier].state {
                if now >= last + RETRY && self.can_ask_again(frontier) {
                    self.ask_for(frontier, 1, now);
                }
            }
        }

        restarts
    }

    // # Handing down

    /// Hands down held blocks in height order, while the verifier can take more.
    fn hand_down(&mut self, now: Instant) {
        let mut out_blocks: usize = 0;
        let mut out_bytes: u64 = 0;
        for slot in self.slots.iter().filter(|slot| slot.is_out()) {
            out_blocks += 1;
            out_bytes = out_bytes.saturating_add(slot.wire_bytes().unwrap_or(0));
        }

        for index in 0..self.slots.len() {
            let height = self.height(index);
            let is_lowest = self.is_lowest(index);
            let slot = &mut self.slots[index];
            if slot.is_out() || slot.is_in_the_state() {
                continue;
            }
            let hash = slot.hash;
            let State::Held { body, check } = &mut slot.state else {
                break;
            };

            let new_out_bytes = out_bytes.saturating_add(body.wire_bytes);
            if !is_lowest
                && (out_blocks >= self.rules.out_blocks as usize
                    || new_out_bytes > self.rules.out_bytes)
            {
                break;
            }

            if self.rules.careful {
                match check {
                    Check::Done => {}
                    Check::Due(at) if *at <= now && self.checking.is_none() => {
                        *check = Check::Running;
                        self.checking = Some((height, hash));
                        self.steps.push(Step::Check {
                            bound: Bound {
                                height,
                                block: body.block.clone(),
                                wire_bytes: body.wire_bytes,
                                from: body.from.clone(),
                            },
                        });
                        break;
                    }
                    Check::Due(_) | Check::Running => break,
                }
            }
            out_blocks += 1;
            out_bytes = new_out_bytes;
            self.hand_down_again(index, now);
        }
    }

    /// Hands the block at `index` to the verifier, whether or not it has been there before.
    fn hand_down_again(&mut self, index: usize, now: Instant) {
        let height = self.height(index);
        let number = self.next_attempt;
        let slot = &mut self.slots[index];
        let body = match &slot.state {
            State::Held { body, .. }
            | State::WithTheVerifier { body, .. }
            | State::Waiting { body, .. } => body.clone(),
            State::OnTheLine { .. } | State::AskedFor { .. } | State::Committed { .. } => return,
        };

        self.steps.push(Step::HandDown {
            attempt: Attempt { height, number },
            block: body.block.clone(),
        });
        slot.state = State::WithTheVerifier {
            body,
            attempt: number,
            since: now,
        };
        self.next_attempt += 1;
    }

    /// Whether the block at `index`, which a call was made for, can be asked for again.
    fn can_ask_again(&self, index: usize) -> bool {
        if self.is_lowest(index) {
            return true;
        }

        let height = self.height(index).0;
        let lowest_end = self.lowest_range_end.max(self.first);
        let other_calls = self
            .calls
            .iter()
            .filter(|(first, len)| {
                // The length of a call fits in a u32, because the call size is a u32.
                let end = first.0.saturating_add(*len as u32);
                *first > lowest_end && !(first.0..end).contains(&height)
            })
            .count();

        // A limit on calls fits in a usize.
        other_calls < self.rules.open_calls as usize
    }

    // # Planning

    /// Asks for the missing blocks of the lowest range, and for those above it while the window and
    /// the open calls have room.
    fn plan(&mut self, now: Instant) {
        let mut charge = self.charge_above_lowest();
        let mut open_calls = self
            .calls
            .iter()
            .filter(|(first, _)| *first > self.lowest_range_end.max(self.first))
            .count();

        let mut index = 0;
        while index < self.slots.len() {
            let can_ask = |slot: &Slot<P>| matches!(slot.state, State::OnTheLine { not_before } if not_before <= now);
            if !can_ask(&self.slots[index]) {
                index += 1;
                continue;
            }

            let is_lowest = self.is_lowest(index);
            let max_len = if self.slots[index].alone {
                1
            } else {
                self.call_size as usize
            };
            let mut len = 1;
            while len < max_len
                && self.slots.get(index + len).is_some_and(|slot| {
                    can_ask(slot) && !slot.alone && self.is_lowest(index + len) == is_lowest
                })
            {
                len += 1;
            }

            if !is_lowest {
                let room = self.rules.window.saturating_sub(charge) / self.reserve();
                if open_calls >= self.rules.open_calls as usize || room == 0 {
                    break;
                }
                // The length of a unit is small, so the casts are exact.
                len = len.min(usize::try_from(room).unwrap_or(len));
                open_calls += 1;
                charge += self.reserve().saturating_mul(len as u64);
            }

            self.ask_for(index, len, now);
            index += len;
        }
    }

    /// Asks for `len` blocks from `index` in one call.
    fn ask_for(&mut self, index: usize, len: usize, now: Instant) {
        let first = self.height(index);
        let reserved = self.reserve();

        let mut hashes = Vec::with_capacity(len);
        let mut avoid: Vec<P> = Vec::new();
        for slot in self.slots.iter_mut().skip(index).take(len) {
            // A block that is asked for again is still in its first call too.
            let reserved = reserved.max(slot.charge());
            slot.state = State::AskedFor {
                last: now,
                reserved,
            };
            hashes.push(slot.hash);
            for sender in &slot.avoid {
                if !avoid.contains(sender) {
                    avoid.push(sender.clone());
                }
            }
        }

        self.calls.push((first, len));
        self.steps.push(Step::Fetch {
            unit: Unit {
                first,
                hashes: hashes.into(),
            },
            avoid,
        });
    }

    // # The window

    /// How much of the window to reserve for a body that was asked for: what the largest of the
    /// latest bodies uses.
    ///
    /// A body can still be larger than that. Then the window is passed by the bodies of the open
    /// calls at most, because nothing more is asked for until there is room again.
    fn reserve(&self) -> u64 {
        self.recent_bytes
            .iter()
            .max()
            .map_or(MAX_BLOCK_BYTES, |largest| (*largest).max(1))
            .saturating_mul(MEMORY_FACTOR)
    }

    fn charge_above_lowest(&self) -> u64 {
        (0..self.slots.len())
            .filter(|index| !self.is_lowest(*index))
            .map(|index| self.slots[index].charge())
            .sum()
    }
}
