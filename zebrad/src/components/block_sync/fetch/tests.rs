//! Tests of the block fetcher.

use std::sync::Arc;

use futures::{future::BoxFuture, FutureExt};
use tokio::time::Instant;

use zebra_chain::{
    block::{self, Block, Height},
    serialization::ZcashSerialize,
};

use super::{fetch, CallSizes, EMPTY_CALL_TIME, MEAN_FROM, MEAN_OF};
use crate::{
    components::block_sync::{
        net::{Got, SyncNet},
        pipeline::Unit,
        tests::chain,
    },
    BoxError,
};

/// A network that gives every call the same answer.
#[derive(Clone)]
struct OneAnswer(Option<Vec<Arc<Block>>>);

impl SyncNet for OneAnswer {
    type Sender = &'static str;

    fn headers(
        &self,
        _locator: Vec<block::Hash>,
        _stop: Option<block::Hash>,
    ) -> BoxFuture<'static, Result<Got<Arc<block::Header>, Self::Sender>, BoxError>> {
        unreachable!("the fetcher only asks for blocks")
    }

    fn blocks(
        &self,
        _hashes: Arc<[block::Hash]>,
        _avoid: Vec<Self::Sender>,
    ) -> BoxFuture<'static, Result<Got<Arc<Block>, Self::Sender>, BoxError>> {
        let answer = self
            .0
            .clone()
            .map(|items| Got {
                items,
                from: Some("peer"),
            })
            .ok_or_else(|| "no peer is ready".into());
        async move { answer }.boxed()
    }

    fn blame(&self, _sender: Self::Sender) {}

    fn call_size(&self, _mean_block_bytes: Option<u64>) -> u32 {
        1
    }

    fn open_calls(&self) -> u32 {
        1
    }
}

/// The blocks of `chain` from height 1.
fn unit(chain: &[Arc<Block>]) -> Unit {
    Unit {
        first: Height(1),
        hashes: chain[1..].iter().map(|block| block.hash()).collect(),
    }
}

/// Bodies get the heights of their stored headers, in any order, and a forged one is left out.
#[tokio::test]
async fn bodies_are_matched_to_their_headers() {
    let _init_guard = zebra_test::init();

    let chain = chain(3);
    let mut forged = chain[2].as_ref().clone();
    forged.transactions = chain[1].transactions.clone();
    let net = OneAnswer(Some(vec![
        chain[3].clone(),
        Arc::new(forged),
        chain[1].clone(),
    ]));

    let fetched = fetch(net, unit(&chain), Vec::new()).await;

    let bound: Vec<_> = fetched
        .bound
        .iter()
        .map(|bound| (bound.height, bound.block.hash(), bound.wire_bytes))
        .collect();
    let expected: Vec<_> = [3, 1]
        .into_iter()
        .map(|height| {
            let block = &chain[height];
            (
                Height(u32::try_from(height).expect("small")),
                block.hash(),
                u64::try_from(block.zcash_serialized_size()).expect("small"),
            )
        })
        .collect();
    assert_eq!(bound, expected);
    assert_eq!(fetched.bad, Some("peer"));
    assert_eq!(fetched.from, Some("peer"));
}

/// A block whose header commits to another height than its place on the header chain is left
/// out, and reported: no copy of it is valid there.
#[tokio::test]
async fn a_block_at_another_height_is_reported() {
    let _init_guard = zebra_test::init();

    let chain = chain(2);
    let net = OneAnswer(Some(vec![chain[2].clone(), chain[1].clone()]));
    // The header chain has the two blocks the other way around.
    let unit = Unit {
        first: Height(1),
        hashes: [chain[2].hash(), chain[1].hash()].into(),
    };

    let fetched = fetch(net, unit, Vec::new()).await;

    assert!(fetched.bound.is_empty());
    assert_eq!(
        fetched.wrong_height,
        [(Height(1), chain[2].hash()), (Height(2), chain[1].hash())]
    );
    assert_eq!(fetched.bad, Some("peer"));
}

/// A call that delivers nothing takes some time, so the engine doesn't ask in a tight loop.
#[tokio::test(start_paused = true)]
async fn an_empty_call_takes_some_time() {
    let _init_guard = zebra_test::init();

    let chain = chain(1);
    for (answer, time) in [
        (None, EMPTY_CALL_TIME),
        (Some(Vec::new()), EMPTY_CALL_TIME),
        (Some(vec![chain[1].clone()]), std::time::Duration::ZERO),
    ] {
        let start = Instant::now();
        let fetched = fetch(OneAnswer(answer), unit(&chain), Vec::new()).await;
        assert_eq!(start.elapsed(), time);
        assert!(fetched.bad.is_none());
    }
}

#[test]
fn the_mean_size_is_of_the_latest_bodies() {
    let mut sizes = CallSizes::default();
    for _ in 1..MEAN_FROM {
        sizes.add(1, [100].into_iter());
        assert_eq!(sizes.mean(), None);
    }
    sizes.add(1, [100].into_iter());
    assert_eq!(sizes.mean(), Some(100));

    sizes.add(MEAN_OF, [200; MEAN_OF].into_iter());
    assert_eq!(sizes.mean(), Some(200));
}

/// Calls get shorter when an answer with several blocks is lost, and longer again when answers
/// arrive in full.
#[test]
fn lost_answers_make_calls_shorter() {
    let mut sizes = CallSizes::default();
    let lost = || [].into_iter();

    sizes.add(16, [100; 16].into_iter());
    assert_eq!(sizes.call_limit(), u32::MAX);
    for expected in [8, 4, 2, 1] {
        sizes.add(2 * expected as usize, lost());
        assert_eq!(sizes.call_limit(), expected);
    }
    // A call for one block can't be shorter, and a part of the blocks says nothing about the time.
    sizes.add(1, lost());
    sizes.add(16, [100; 15].into_iter());
    assert_eq!(sizes.call_limit(), 1);

    sizes.add(1, [100].into_iter());
    sizes.add(2, [100; 2].into_iter());
    assert_eq!(sizes.call_limit(), 3);
}
