use std::{
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::bounded;

use super::{CancelFormatChange, DbFormatChangeThreadHandle};

impl DbFormatChangeThreadHandle {
    /// Wait for the worker and propagate its panic. On timeout, request cancellation and detach it.
    pub(crate) fn wait_for_exit_with_timeout(&mut self, timeout: Duration) -> bool {
        let started = Instant::now();
        while self
            .update_task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                self.force_cancel();
                // Dropping the last format change handle would otherwise join the stalled worker.
                self.update_task = None;
                return false;
            }
            thread::sleep(remaining.min(Duration::from_millis(1)));
        }

        self.check_for_panics();
        true
    }
}

#[test]
fn format_change_wait_times_out_and_detaches_worker() {
    let (release, stalled) = bounded::<()>(0);
    let (cancel_handle, cancel_receiver) = bounded(1);
    let mut handle = DbFormatChangeThreadHandle {
        update_task: Some(Arc::new(thread::spawn(move || {
            let _ = stalled.recv_timeout(Duration::from_secs(10));
            Ok(())
        }))),
        cancel_handle,
    };

    assert!(!handle.wait_for_exit_with_timeout(Duration::from_millis(10)));
    assert!(handle.update_task.is_none());
    assert_eq!(cancel_receiver.try_recv(), Ok(CancelFormatChange));
    drop(release);
}
