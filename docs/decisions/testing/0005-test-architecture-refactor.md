---
status: accepted
date: 2026-12-06
story: Refactor test architecture for scalability, discoverability, and simplified CI configuration. https://github.com/ZcashFoundation/zebra/issues/10136
---

# Test Tiers Named After What a Test Needs to Run

## Context & Problem Statement

Zebra's `zebrad` tests build into one test binary, `zebrad-tests`. Its top-level modules sort the tests into tiers. Until this revision, the tiers were `unit::`, `integration::`, `stateful::`, and `e2e::`.

Those tier names did not tell you where a test can run:

- Most `unit::` tests start a `zebrad` process.
- Some `stateful::` tests start from an empty state, such as `sync_to_mandatory_checkpoint_*` and `lwd_integration`.
- Some `e2e::` tests need a synced chain on disk, such as `generate_checkpoints_*` and `lwd_sync_full`.

Because the tier did not say what a test needs, each CI workflow listed its tests by name. Nothing checked those lists. Seven tests ran in no workflow, and two of them broke without anyone noticing. Other tests ran but never reached an assertion, such as memory measurements that return early when an environment variable is missing.

## Priorities & Constraints

- **New tests need no CI edits.** Putting a test in the right module must be enough to run it.
- **One rule decides everything.** The same property decides a test's module, its nextest profile, and its CI job.
- **Any runner works.** Tests that need a synced chain run on GCP virtual machines today, and are moving to Kubernetes Jobs. A fork must be able to run every test that needs no synced chain without cloud credentials.
- **PRs stay fast.** PR CI must not depend on public peers or on a synced chain.
- **Real-network tests stay real.** Regtest cannot replace tests whose subject is the real Zcash network: checkpoint sync, sync past the mandatory checkpoint, full sync, checkpoint generation, and the live peer handshake.
- **Go lightwalletd stays supported.** Its tests keep running.

## Considered Options

1. **Keep the old tiers, and check the workflow lists.** PR #12751 did this with a 251-line script that reads workflow files.
2. **New tiers, plus a table of what each test needs.** Runners read a data file to build their jobs.
3. **New tiers, and each CI job runs a whole module.** The module path says what a test needs.
4. **Option 3, with a second test binary** for tests that need outside resources, instead of `#[ignore]`.

### Pros and Cons of the Options

#### Option 1: Old tiers and a list check

- Good: Smallest change.
- Bad: Every new test still needs a workflow edit.
- Bad: The script must understand workflow expressions. It accepted a misspelled Testnet test name whenever the Mainnet name was correct.

#### Option 2: Table of test needs

- Good: Records each test's needs in one public file.
- Bad: The table is a second list that can drift from the code. The module path can carry the same information.

#### Option 3: Each job runs a whole module

- Good: A new test runs because of where you put it.
- Good: Uses nextest features directly: profiles, default filters, and module filters.
- Bad: Moves many tests and renames the profiles that CI and documentation use.

#### Option 4: Two test binaries

- Good: PR runners would not compile tests they never run.
- Bad: Links `zebrad` twice. The April 2026 version of this ADR chose one binary to avoid that, and no measurement shows the single binary is too slow.

## Decision Outcome

Chosen option: [Option 3: Each job runs a whole module]

### Tiers

Each tier needs one thing more than the tier above it. Put a test in the first tier where it can pass.

| Tier | What the test needs | Where it lives | When it runs | Workflow |
|---|---|---|---|---|
| `unit` | Only its own crate | `src/**/tests` in each crate | Every PR | Tests |
| `integration` | Several Zebra components together, on one machine, with no outside network | `zebrad/tests/integration/` | Every PR | Tests |
| `live` | Public Zcash peers | `zebrad/tests/live/` | Weekly | Live Network Tests |
| `e2e` | A real chain on disk, which the test reads or builds | `zebrad/tests/e2e/` | Weekly, or on demand | End-to-End Tests |

Inside a tier, modules name the subject, such as `p2p`, `rpc`, `sync`, or `database`.

Property, vector, and snapshot tests are testing techniques, not tiers. They stay as file names such as `prop.rs` and `vectors.rs`.

Some `integration` tests need another program: zcashd or Go lightwalletd. These tests live in `integration::zcashd` and `integration::lightwalletd`. Each of these modules gets its own CI job, because the job must install the program. The jobs run weekly, and on PRs that change those tests.

A `live` test must finish within 10 minutes. A `live` test failure never blocks a merge, because the result depends on peers that Zebra does not control. When a local setup can check the same behavior, move the test to `integration`.

### End-to-end tests

An `e2e` test either builds a chain disk or reads one:

- A **builder** saves a new chain disk. Most builders start from an empty disk, and `lwd_cache` starts from the `tip` disk. Builders run for hours or days. Each builder module holds one test.
- A **reader** starts from a chain that a builder saved.

Modules are grouped by network, then named after the chain disk:

| Module | Kind | Tests |
|---|---|---|
| `e2e::mainnet::build::checkpoint` | Builder | `sync_to_mandatory_checkpoint` |
| `e2e::mainnet::build::tip` | Builder | `sync_full` |
| `e2e::mainnet::build::lwd_cache` | Builder | `lwd_sync_full`, which starts from the `tip` disk with an empty lightwalletd cache |
| `e2e::mainnet::checkpoint` | Reader | `sync_past_mandatory_checkpoint` |
| `e2e::mainnet::tip` | Reader | `sync_update`, `generate_checkpoints`, `rpc_get_block_from_cached_state`, `fully_synced_rpc_z_getsubtreesbyindex_snapshot_test` |
| `e2e::mainnet::tip_lwd` | Reader | `lwd_sync_update`, `lwd_rpc_send_tx`, `lwd_grpc_wallet` |

`e2e::testnet` follows the same pattern.

Each `e2e` test runs on its own copy of its starting disk. Separate copies let a runner run the tests in parallel. They also stop one test from seeing another test's changes. Several readers change their disk: for example, `sync_past_mandatory_checkpoint` adds 33,457 blocks, so a second test on the same disk would start from the wrong height.

### How CI selects tests

- **One test binary**, as in the April 2026 decision.
- **`#[ignore]` with a reason** marks every `live` and `e2e` test, and every test that needs zcashd or Go lightwalletd. The reason names what the test needs, such as `"needs public peers"`. Plain `cargo test` skips these tests and prints the reason.
- **One nextest profile per tier.** Each profile sets its own default filter. Without one, nextest 0.9.140 uses the `default` profile's filter even when the profile sets `inherits`, while 0.9.152 uses the parent's filter. CI and the Docker image install different nextest versions, so only an explicit filter behaves the same everywhere.
- **Workflows select by module, never by a hard-coded test name.** For example, a job may add `-E 'test(/^e2e::mainnet::tip::/)'`. nextest runs only the tests that match both this filter and the profile's default filter.
- **One command per tier.** CI, forks, and the coverage check run the same command. It sets the profile, the Cargo features, and which ignored tests to run.
- **A coverage check** runs every tier's command in list mode. It fails when a test is in no tier, or when an `e2e` module has no CI job.

### Runners

A runner gets the test image, a nextest profile, a module filter, a network, and, for `e2e`, a disk. `docker/entrypoint.sh` already accepts the profile and the filter.

The End-to-End Tests workflow lists the tests in a module with `cargo nextest list`, and starts one job per listed test, each with a new disk copy. Each job selects its test by the name the listing returned, so a new test in the module gets its own job without a workflow edit. A repository variable chooses where the jobs run: GCP virtual machines today, and Kubernetes Jobs once validated. A fork can point the variable at its own cluster, or leave it unset to skip `e2e`.

### Tests that ran in no workflow

| Test | Needs today | New home | Still to verify |
|---|---|---|---|
| `sync_large_checkpoints_empty` | Public Mainnet peers | `live::sync` | Passed locally against public peers; needs a scheduled run |
| `sync_large_checkpoints_mempool_mainnet` | Public Mainnet peers | `live::sync` | Same |
| `activate_mempool_mainnet` | Public Mainnet peers | `live::sync`, later `integration` on a local chain (#9941) | Same |
| `trusted_chain_sync_mainnet_finalized_tip_changes` | Public Mainnet peers | `live::sync`, later `integration` on a local chain | Same |
| `lwd_integration` | Go lightwalletd, and public peers only for the genesis block | `integration::lightwalletd`, once a local `GenesisPeer` serves genesis | A run with its log-check fix |
| `fully_synced_rpc_z_getsubtreesbyindex_snapshot_test` | Mainnet chain at the tip, and public peers | `e2e::mainnet::tip` | A run with its snapshot-path fix |
| `has_spending_transaction_ids` | Mainnet chain at the tip, public peers, and the `indexer` feature | `integration` on a Regtest chain fixture (#12592), built with `indexer` | Whether the fixture covers each spend type |

Until the Regtest fixture lands, `has_spending_transaction_ids` stays in `e2e::mainnet::tip` with an `indexer` build. It is not yet known whether a tip disk built without `indexer` has the data this test reads.

### Required checks

The required status checks keep their names: `lint`, `pr-gate-result`, `merge-policy`, `test-crates`, and `unit-tests`. To rename `unit-tests` to `tests` later, follow this order. Otherwise every open PR waits for a check that never reports.

1. Make the workflow report both names.
2. Switch all three branch rulesets to `tests`.
3. Remove the old name.

### Expected Consequences

- A new test runs because of its module path. No workflow edit is needed.
- The module path tells you what a test needs, and whether a fork can run it.
- The coverage check proves that every test runs in some tier.
- The `stateful` tier and the `ci-stateful` profile are removed.
- Each `e2e` test pays for one disk copy. Today's GCP jobs already create one disk per test.
- PR runners still compile every tier. Revisit Option 4 if a measurement shows the build time matters.
- Before PR CI stops running ignored tests, remove `#[ignore]` from the `coinbase` test in `zebra-rpc`. Otherwise this correctness test stops running.

### Adoption order

Each step can merge on its own.

1. Remove `#[ignore]` from `coinbase`. Move benchmarks and memory measurements to `benches/`. Stop running ignored tests on PRs.
2. Move tests into the four tiers, rename the profiles, and add the coverage check. This replaces PR #12751.
3. Give each tier its workflow and command. Move the live tests out of `advisory.yml`.
4. Split `e2e` into builders and readers, with one job and one disk copy per test.
5. Move tests that only use real chain data to Regtest fixtures, as #12592 lands.
6. Optionally, rename the `unit-tests` check.

### Helpers stay in `zebrad/tests/common/`

The shared test helpers stay in `zebrad/tests/common/` instead of the `zebra-test` crate. `failure_messages.rs` imports `zebrad::components::sync::end_of_support::EOS_PANIC_MESSAGE_HEADER`, so moving it to `zebra-test` would create a circular dependency. `TestType` describes what a test needs, such as cached state or a lightwalletd process. It does not decide when a test runs.

## Revision History

- 2026-12-06. Replaced the `stateful::` and `e2e::` tiers with tiers named after what a test needs: `unit`, `integration`, `live`, and `e2e`. Split `e2e` into builders and readers, with one disk copy per test. CI jobs now select whole modules, never single tests.
- 2026-12-02. Removed the lightwalletd and zcashd-compat suite enable flags, and moved the live Mainnet handshake to scheduled advisory CI.
- 2026-04-08. Replaced `acceptance.rs` and 23 single-test nextest profiles with one test binary and the `unit::`, `integration::`, `stateful::`, and `e2e::` modules.

## More Information

- [Delete Cargo Integration Tests (matklad)](https://matklad.github.io/2021/02/27/delete-cargo-integration-tests.html): why one integration test binary compiles faster
- [Nextest filterset reference](https://nexte.st/docs/filtersets/reference/): module filters, and how `-E` combines with a profile's default filter
- [Nextest per-test overrides](https://nexte.st/docs/configuration/per-test-overrides/): timeouts and retries without single-test profiles
