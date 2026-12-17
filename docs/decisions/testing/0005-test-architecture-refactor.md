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
- **Chain data that a real sync wrote stays on a chain disk.** A Regtest fixture replaces a chain disk only when the test checks how processes work together, such as the lightwalletd wallet gRPC test. Tests that read what a real sync wrote, such as the spending index, keep their chain disk. The crate tests already check the same logic on synthetic blocks.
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

Inside a tier, modules name the subject, such as `network`, `rpc`, `sync`, or `database`.

Property, vector, and snapshot tests are testing techniques, not tiers. They stay as file names such as `prop.rs` and `vectors.rs`.

Some `integration` tests need another program: zcashd or Go lightwalletd. These tests live in `integration::zcashd_compat` and `integration::lightwalletd`, and are ignored with a reason. The `integration::zcashd_compat` tests get their own CI job, which runs weekly and on PRs that change those tests. The `integration::lightwalletd` tests run on every PR, in the same job as the other `integration` tests, after it installs lightwalletd.

A `live` test must finish within 10 minutes. A `live` test failure never blocks a merge, because the result depends on peers that Zebra does not control. When a local setup can check the same behavior, move the test to `integration`.

### End-to-end tests

An `e2e` test either builds a chain disk or reads one:

- A **builder** saves a new chain disk. Most builders start from an empty disk, and `lwd_cache` starts from the `tip` disk. Builders run for hours or days. Each builder module holds one test.
- A **reader** starts from a chain that a builder saved.

Modules are grouped by network, then named after the chain disk. Builders live in `e2e::<network>::build::<disk>`, such as `e2e::mainnet::build::tip`, and readers in `e2e::<network>::<disk>`, such as `e2e::mainnet::tip`. The `lwd_cache` builder starts from the `tip` disk with an empty lightwalletd cache.

Each `e2e` test runs on its own copy of its starting disk. Separate copies let a runner run the tests in parallel. They also stop one test from seeing another test's changes. Several readers change their disk: for example, `sync_past_mandatory_checkpoint` adds 33,457 blocks, so a second test on the same disk would start from the wrong height.

A reader whose name ends in `sync_update` also saves the disk it synced to the tip. Later runs then start their readers closer to the tip, between the weekly builder runs.

### How CI selects tests

- **One test binary**, as in the April 2026 decision.
- **`#[ignore]` with a reason** marks every `live` and `e2e` test, and every test that needs zcashd or Go lightwalletd. The reason names what the test needs, such as `"needs public peers"`. Plain `cargo test` skips these tests and prints the reason.
- **One nextest profile per tier.** Each profile sets its own default filter. Without one, nextest 0.9.140 uses the `default` profile's filter even when the profile sets `inherits`, while 0.9.152 uses the parent's filter. CI and the Docker image install different nextest versions, so only an explicit filter behaves the same everywhere.
- **Workflows select by module, never by a hard-coded test name.** For example, a job may add `-E 'test(/^e2e::mainnet::tip::/)'`. nextest runs only the tests that match both this filter and the profile's default filter.
- **One command per tier.** CI and forks run the same command. It sets the profile, the Cargo features, and which ignored tests to run.
- **The End-to-End Tests workflow builds its job list** from a listing of the `e2e` tier, and fails when an `e2e` module has no job.

### Runners

A runner gets the test image, a nextest profile, a module filter, a network, and, for `e2e`, a disk. `docker/entrypoint.sh` already accepts the profile and the filter.

The End-to-End Tests workflow lists the tests in a module with `cargo nextest list`, and starts one job per listed test, each with a new disk copy. Each job selects its test by the name the listing returned, so a new test in the module gets its own job without a workflow edit. A repository variable chooses where the jobs run: GCP virtual machines today, and Kubernetes once validated. A fork can point the variable at its own cluster, or leave it unset to skip `e2e`.

The runner depends on whether the test needs a chain disk:

- **No chain disk.** The test runs on a GitHub-hosted runner, with a kind or k3d cluster when it needs several processes. Every fork runs these tests without setup.
- **A chain disk.** The test runs on a self-hosted runner in a Kubernetes cluster, managed by the Actions Runner Controller, and mounts its own clone of a volume snapshot of the disk. These runners never run code from an untrusted pull request.

A fork seeds its tip disks from the public snapshots at snapshots.zfnd.org.

### Required checks

The required status checks keep their names: `lint`, `pr-gate-result`, `merge-policy`, `test-crates`, and `unit-tests`. To rename `unit-tests` to `tests` later, follow this order. Otherwise every open PR waits for a check that never reports.

1. Make the workflow report both names.
2. Switch all three branch rulesets to `tests`.
3. Remove the old name.

### Expected Consequences

- A new test runs because of its module path. No workflow edit is needed.
- The module path tells you what a test needs, and whether a fork can run it.
- The `stateful` tier and the `ci-stateful` profile are removed.
- Each `e2e` test pays for one disk copy. Today's GCP jobs already create one disk per test.
- PR runners still compile every tier. Revisit Option 4 if a measurement shows the build time matters.

### Helpers stay in `zebrad/tests/common/`

The shared test helpers stay in `zebrad/tests/common/` instead of the `zebra-test` crate. `failure_messages.rs` imports `zebrad::components::sync::end_of_support::EOS_PANIC_MESSAGE_HEADER`, so moving it to `zebra-test` would create a circular dependency. `TestType` describes what a test needs, such as cached state or a lightwalletd process. It does not decide when a test runs.

## Revision History

- 2026-12-07. Kept tests that read what a real sync wrote on a chain disk, and moved the lightwalletd wallet gRPC test to a Regtest fixture that runs on every PR.
- 2026-12-07. Chose runners by whether a test needs a chain disk, and let forks seed tip disks from the public snapshots.
- 2026-12-06. Replaced the `stateful::` and `e2e::` tiers with tiers named after what a test needs: `unit`, `integration`, `live`, and `e2e`. Split `e2e` into builders and readers, with one disk copy per test. CI jobs now select whole modules, never single tests.
- 2026-12-02. Removed the lightwalletd and zcashd-compat suite enable flags, and moved the live Mainnet handshake to scheduled advisory CI.
- 2026-04-08. Replaced `acceptance.rs` and 23 single-test nextest profiles with one test binary and the `unit::`, `integration::`, `stateful::`, and `e2e::` modules.

## More Information

- [Delete Cargo Integration Tests (matklad)](https://matklad.github.io/2021/02/27/delete-cargo-integration-tests.html): why one integration test binary compiles faster
- [Nextest filterset reference](https://nexte.st/docs/filtersets/reference/): module filters, and how `-E` combines with a profile's default filter
- [Nextest per-test overrides](https://nexte.st/docs/configuration/per-test-overrides/): timeouts and retries without single-test profiles
