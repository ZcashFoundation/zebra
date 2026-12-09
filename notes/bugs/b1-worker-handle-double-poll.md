# B1 — completed batch worker handle is polled twice

**Status:** fixed on `bug/b1-worker-handle-double-poll`; not upstreamed.
**Severity:** Medium–High — verification task/shutdown panic.
**Base:** `main` at audit time.

## Finding

`Batch::poll_ready` locks `worker_handle`, polls the `JoinHandle`, and returns
an error on `Ready(Ok)` or `Ready(Err(Cancelled))` without removing the handle.
The next call polls the completed handle again and panics with
`JoinHandle polled after completion`. Because the poll happens while the mutex
guard is held, the panic poisons the mutex and later clones panic with
`PoisonError`.

## Fix

Take the handle only when polling returns `Ready`; keep it registered while
`Pending`. This makes a second poll see `None` instead of a completed handle.
The panic path drops the guard before resuming the panic, so it cannot poison
the mutex.

## Test

`tower-batch-control/tests/worker_exit.rs`

- `first_poll_after_worker_cancellation_returns_error` sanity-checks the
  harness.
- `second_poll_after_worker_cancellation_returns_error_without_panicking`
  asserts the first and second polls return errors, and a clone also returns an
  error without seeing a poisoned mutex.

```sh
cargo nextest run -p tower-batch-control --test worker_exit
```

Result on this branch: **2 passed** (first poll and second poll/clone).

## Evidence

Original ignored repro and Loom model: `devices/t480/fv-state-core`
(`tower-batch-control/tests/worker_exit.rs`, `fv/state-core/loom-worker`).

## Residuals

The fix changes only the completed-handle lifecycle. Worker errors still
surface through the existing `get_worker_error` path. No changelog fragment yet.
