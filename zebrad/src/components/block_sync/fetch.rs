//! Fetches the bodies of one unit.

use std::{collections::VecDeque, time::Duration};

use tokio::time::{sleep_until, Instant};

use zebra_chain::{
    block::{self, Height},
    serialization::ZcashSerialize,
};

use super::{
    bind::{bind, BindError},
    net::SyncNet,
    pipeline::{Bound, Unit},
};

#[cfg(test)]
mod tests;

/// The shortest time that a call takes when it delivers nothing.
///
/// The network refuses a call at once if it has no peer for it, and the engine asks for the lowest
/// missing block again as soon as a call ends.
pub const EMPTY_CALL_TIME: Duration = Duration::from_millis(500);

/// How many of the latest bodies count for their mean size.
const MEAN_OF: usize = 64;

/// How many bodies must have arrived before their mean size is used.
const MEAN_FROM: usize = 16;

/// What a call delivered.
#[derive(Clone, Debug)]
pub struct Fetched<S> {
    /// The blocks that were asked for.
    pub unit: Unit,
    /// The bodies that match their stored headers.
    pub bound: Vec<Bound<S>>,
    /// The blocks whose headers commit to another height than their place on the header chain.
    /// No copy of them is valid there.
    pub wrong_height: Vec<(Height, block::Hash)>,
    /// The sender of a body that doesn't.
    pub bad: Option<S>,
    /// The peer that answered, if it is known.
    pub from: Option<S>,
}

/// Asks one peer for the bodies of `unit`, if possible not one in `avoid`, and matches them to
/// their stored headers.
pub async fn fetch<N: SyncNet>(net: N, unit: Unit, avoid: Vec<N::Sender>) -> Fetched<N::Sender> {
    let start = Instant::now();
    let call = net.blocks(unit.hashes.clone(), avoid);

    let mut fetched = Fetched {
        bound: Vec::with_capacity(unit.hashes.len()),
        wrong_height: Vec::new(),
        bad: None,
        from: None,
        unit,
    };
    match call.await {
        Ok(got) => {
            for block in got.items {
                let hash = block.hash();
                let asked_for = fetched.unit.hashes.iter().zip(fetched.unit.first.0..);
                // The network only returns blocks that were asked for.
                let Some((_, height)) = asked_for.into_iter().find(|(asked, _)| **asked == hash)
                else {
                    continue;
                };
                let height = Height(height);

                match bind(&block, height) {
                    Ok(()) => fetched.bound.push(Bound {
                        height,
                        // Sizes fit in a u64.
                        wire_bytes: block.zcash_serialized_size() as u64,
                        block,
                        from: got.from.clone(),
                    }),
                    Err(error) => {
                        info!(?error, from = ?got.from, "dropped a body that doesn't match its header");
                        if matches!(
                            error,
                            BindError::Height {
                                actual: Some(_),
                                ..
                            }
                        ) {
                            fetched.wrong_height.push((height, hash));
                        }
                        fetched.bad = got.from.clone();
                    }
                }
            }
            fetched.from = got.from;
        }
        Err(error) => debug!(?error, first = ?fetched.unit.first, "a call for blocks failed"),
    }

    if fetched.bound.is_empty() && fetched.bad.is_none() {
        sleep_until(start + EMPTY_CALL_TIME).await;
    }
    fetched
}

/// What the latest calls say about the size of the next one.
#[derive(Clone, Debug)]
pub struct CallSizes {
    /// The wire sizes of the latest bodies.
    bytes: VecDeque<u64>,
    /// The most blocks that a call should ask for.
    limit: u32,
}

impl Default for CallSizes {
    fn default() -> Self {
        Self {
            bytes: VecDeque::new(),
            limit: u32::MAX,
        }
    }
}

impl CallSizes {
    /// Adds a call that asked for `asked_for` blocks, and delivered bodies with these sizes.
    ///
    /// On a slow connection, an answer with many blocks isn't complete before its time limit, and
    /// then all of them are lost. So a call for several blocks that delivers nothing halves the
    /// limit, and a complete one raises it by a block.
    pub fn add(&mut self, asked_for: usize, bodies: impl ExactSizeIterator<Item = u64>) {
        // Calls are for at most `call_limit` blocks, so this fits in a u32.
        let blocks = asked_for as u32;
        if blocks > 1 && bodies.len() == 0 {
            self.limit = (blocks / 2).min(self.limit);
        } else if bodies.len() == asked_for {
            self.limit = self.limit.saturating_add(1);
        }

        self.bytes.extend(bodies);
        let extra = self.bytes.len().saturating_sub(MEAN_OF);
        self.bytes.drain(..extra);
    }

    /// Returns the mean size of a body, or `None` until enough bodies have arrived.
    pub fn mean(&self) -> Option<u64> {
        // At most 64, so the cast is exact.
        let count = self.bytes.len() as u64;

        (self.bytes.len() >= MEAN_FROM).then(|| self.bytes.iter().sum::<u64>() / count)
    }

    /// Returns the most blocks that the next call should ask for.
    pub fn call_limit(&self) -> u32 {
        self.limit
    }
}
