# Zebrad Test Architecture

Tests are organized into a single binary (`zebrad-tests`) with module-based
tiers. The canonical tier definitions and local `cargo nextest` examples live in
[`main.rs`](main.rs). Nextest profile filters and timeouts live in
[`../../.config/nextest.toml`](../../.config/nextest.toml).

## Structure

```shell
zebrad/tests/
  main.rs               # Entry point (mod common, integration, live, e2e)
  common/               # Shared test helpers (not test functions)
  integration/          # Several Zebra components on one machine, no outside network
  live/                 # Tests that need public Zcash peers
  e2e/                  # Tests that need a chain disk, grouped by network and disk
```

## Adding a new test

1. Put the test in the first tier where it can pass: `integration`, then `live`, then `e2e`
2. Add `#[ignore = "..."]` to `live`, `e2e`, and `integration::zcashd_compat` tests,
   naming what the test needs
3. No nextest or workflow changes are needed: each profile selects a whole tier,
   and the End-to-End Tests workflow starts one job for each test in an existing
   `e2e` module. A new `e2e` module needs a job in `.github/workflows/tests-e2e.yml`
   and an entry in `.github/scripts/e2e-jobs.py`

## Nextest profiles

| Profile | Scope | Used by |
| --------- | ------- | --------- |
| `default` | unit + integration | Local dev |
| `ci` | unit + integration | Tests (`tests-unit.yml`), on every PR |
| `live` | `live::` | Live Network Tests (`tests-live.yml`), weekly |
| `e2e` | `e2e::`, narrowed by `--filter-expr` | End-to-End Tests (`tests-e2e.yml`), one job per test |

## Keeping the gate bounded

- `default` and `ci` retain the unit/integration scope and use a conservative
  twenty-minute outer backstop, above the in-test deadlines and cleanup allowance.
  Use the `live` and `e2e` profiles for tests that need public peers or a chain
  disk. PR CI runs no ignored tests except `integration::lightwalletd::`, which it runs
  after installing lightwalletd, so `#[ignore]` keeps other tests out of PR CI.
- Local startup, configuration, conflict, and RPC checks disable public seeders
  and peer-cache loading. Wait for the resource or response being tested, not a
  fixed startup sleep. Only tests that actually contact public peers belong in
  the `live` tier.
- Use paused Tokio time for in-memory timer tests. Do not auto-advance time past
  real socket or database work; synchronize those tests on observable progress.
- `TestChild::with_timeout` bounds quiet or partial-line reads and natural
  process exit. It returns an error for a duration that cannot fit in `Instant`;
  use `?` to propagate that error. Reset it when moving from a short startup phase
  to a longer observation phase; inspect the current budget with `deadline()`.
  Explicit termination and post-exit draining use an independent one-second
  cleanup grace, so separately bounded HTTP or RPC operations do not require a
  cleanup-only timeout reset. The `wait_with_output` method drains both remaining
  streams, including after earlier log matches; already-consumed lines are not returned.
