//! B1 regression: a completed batch-worker `JoinHandle` must not be polled
//! twice.
//!
//! `Batch::poll_ready` used to poll the registered `JoinHandle` on every call
//! and leave it registered after it completed. The second poll panicked with
//! `JoinHandle polled after completion`, and because the poll happened under
//! the shared mutex, later clones saw `PoisonError`.
//!
//! These tests use the real batch worker: spawn it, cancel it, register the
//! completed handle, then poll the batch (and a clone) repeatedly.

use std::{
    task::{Context, Poll},
    time::Duration,
};

use futures::future::poll_fn;
use tower::Service;

type TestError = Box<dyn std::error::Error + Send + Sync>;

#[derive(Clone, Debug)]
struct UnitService;

impl Service<tower_batch_control::BatchControl<()>> for UnitService {
    type Response = ();
    type Error = TestError;
    type Future = std::future::Ready<Result<(), TestError>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, _req: tower_batch_control::BatchControl<()>) -> Self::Future {
        std::future::ready(Ok(()))
    }
}

/// Spawn a worker, cancel it, and register the completed handle on `batch`.
async fn batch_with_cancelled_worker() -> tower_batch_control::Batch<UnitService, ()> {
    let (mut batch, worker) = tower_batch_control::Batch::pair(
        UnitService,
        1,
        Some(1),
        Duration::from_secs(1),
        Duration::from_secs(1),
    );

    let handle = tokio::spawn(worker.run());
    handle.abort();

    // Wait until the handle is completed without awaiting it: awaiting would
    // consume the handle, and the regression needs a completed handle that is
    // still registered.
    for _ in 0..1_000 {
        if handle.is_finished() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        handle.is_finished(),
        "the cancelled worker must be complete"
    );

    batch.register_worker(handle);
    batch
}

#[tokio::test]
async fn first_poll_after_worker_cancellation_returns_error() {
    let mut batch = batch_with_cancelled_worker().await;

    let result = poll_fn(|cx| batch.poll_ready(cx)).await;
    assert!(result.is_err(), "a cancelled worker must report an error");
}

#[tokio::test]
async fn second_poll_after_worker_cancellation_returns_error_without_panicking() {
    let mut batch = batch_with_cancelled_worker().await;

    let first = poll_fn(|cx| batch.poll_ready(cx)).await;
    assert!(first.is_err(), "a cancelled worker must report an error");

    // Before the fix this panicked with `JoinHandle polled after completion`.
    let second = poll_fn(|cx| batch.poll_ready(cx)).await;
    assert!(
        second.is_err(),
        "a second poll must return an error, not panic"
    );

    // Before the fix the first panic poisoned the shared handle mutex, so a
    // clone panicked with `PoisonError`.
    let mut clone = batch.clone();
    let third = poll_fn(|cx| clone.poll_ready(cx)).await;
    assert!(
        third.is_err(),
        "a clone must see an error, not a poisoned mutex"
    );
}
