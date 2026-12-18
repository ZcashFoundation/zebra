#![allow(clippy::unwrap_in_result)]

use std::{future::Future, time::Duration};

mod connections;
mod limits;
mod metrics;
mod vectors;

/// Runs `test` on a paused clock that only advances once its sockets are quiet.
///
/// A paused clock jumps to the next timer whenever the runtime is idle, even if the kernel is still
/// delivering loopback data. macOS delivers it from another thread, so limits could expire first.
fn run_paused(test: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        // Runs before the sockets are polled for the last time and the clock advances.
        .on_thread_park(|| std::thread::sleep(Duration::from_millis(2)))
        .build()
        .expect("the runtime builds")
        .block_on(test);
}
