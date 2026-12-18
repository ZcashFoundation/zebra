# Zebra Continuous Integration

## Overview

Zebra has extensive continuous integration tests for node syncing and `lightwalletd` integration.

## Workflow Reference

For a comprehensive overview of all CI/CD workflows including architecture diagrams,
see the [CI/CD Architecture documentation](https://github.com/ZcashFoundation/zebra/blob/main/.github/workflows/README.md).

## Integration Tests

On PRs labeled `run-stateful-tests` and on `main` pushes, Zebra runs [these end-to-end tests](https://github.com/ZcashFoundation/zebra/blob/main/.github/workflows/tests-e2e.yml):

- Zebra update syncs from a cached state Google Cloud tip image
- lightwalletd full syncs from a cached state Google Cloud tip image
- lightwalletd update syncs from a cached state Google Cloud tip image
- lightwalletd sends transactions through Zebra JSON-RPC

When a PR is merged to the `main` branch, we also run a Zebra full sync test from genesis.

Full syncs take hours or days, so the launching workflow hands them off once started. The
[finalize workflow](https://github.com/ZcashFoundation/zebra/blob/main/.github/workflows/zfnd-e2e-long-test-finalize.yml)
polls running instances on a schedule, saves the new cached state image when a sync passes, and
reports failures to a `ci-fail/main` issue. Tests that read a disk pick up the newest image
available when they start, so a disk saved by a full sync is used starting with the next run.

Every PR also runs the lightwalletd Light Wallet gRPC test on a generated Regtest state, in the Tests workflow.

Some of our builds and tests are repeated on the `main` branch, due to:

- GitHub's cache sharing rules,
- our cached state sharing rules, or
- generating base coverage for PR coverage reports.

Currently, each Zebra and lightwalletd full and update sync will update cached state images,
which are shared by all tests. Tests prefer the latest image generated from the same commit.
But if a state from the same commit is not available, tests will use the latest image from
any branch and commit, as long as the state version is the same.

If no image exists for the current state version, tests use the newest image from the previous
state version, when zebrad can upgrade it in place.

Zebra also does [a smaller set of tests](https://github.com/ZcashFoundation/zebra/blob/main/.github/workflows/tests-unit.yml) on tier 2 platforms using GitHub actions runners.

## Automated Merges

We use [GitHub's merge queue](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/configuring-pull-request-merges/managing-a-merge-queue)
to merge pull requests. To merge, a PR has to pass all required `main` checks and have one
approving review, as stated by the `PR Requirements` ruleset. A maintainer's PR can be approved
by another maintainer or by Copilot code review. Every other PR needs a maintainer's approval.

Once a PR is approved and green, a Zebra maintainer presses **Merge when ready**. This
manual enrollment applies to Zebra-owned and fork PRs; authors do not need write access
to the queue. The queue builds the PR on top of `main` plus every PR ahead of it,
re-runs the required checks against that merged result, and merges it if they pass. A
PR whose checks fail is dequeued, and the PRs behind it are rebuilt without it.

Because the queue tests the merged result, PRs do **not** have to be up to date with `main`
before they are queued.

Some PRs don't use the queue:

- Admin merges, which happen when there are multiple failures on the `main` branch
  (see `Admin: Manually Merging PRs` below)
- PRs into the [`next` branch](next-branch.md), which run the same required checks
  except `mergefreeze`, need no approval, and merge directly

### Holding a Pull Request Back

Two independent hold checks, both required by the ruleset:

- **`merge-policy`**: fails while a PR has the `do-not-merge` label. Remove the
  label to release it. Label changes re-run only this small workflow.
- **`mergefreeze`**: the [Merge Freeze](https://www.mergefreeze.com/) GitHub App
  fails this status during a release window. Repository admins and members with
  write access can freeze and unfreeze `main` in the Merge Freeze dashboard.

The release PR passes a freeze through Merge Freeze's **Unblock 1 pull request**
action; the `release` label controls Zebra's release checks but does not bypass a
freeze. That action needs the project's freeze method to be _Push a status update to
all PRs_, which is the method this installation uses.

That method writes a status to every open pull request, one at a time, at roughly a
second per pull request. A freeze or a thaw therefore takes a little while to reach
them all, and is not stuck.

`do-not-merge` also reaches a pull request that is already enrolled. A merge group
carries no pull request metadata, so `merge-policy` reads the queued numbers back out
of the group's branch name and checks their labels: labelling an enrolled pull request
fails the group's check and the queue drops it.

Merge Freeze does not work that way. It reports on both the source PR and the merge
group, but if `mergefreeze` has already succeeded on a group, freezing afterwards does
not revoke that result. For an immediate freeze, remove every active non-release entry
from GitHub's queue after freezing. GitHub rebuilds them when maintainers enroll them
again.

The initial native queue settings are merge method `MERGE`, build concurrency `5`,
`ALLGREEN`, a 180-minute check timeout, minimum and maximum pull requests to merge of
`1`, and a two-minute minimum wait. The merge method is what gives each pull request
its own merge commit. The merge limits only throttle how many already-validated
entries merge at once; they do not group `merge_group` builds, so they are not
Mergify's CI batching. Native FIFO and manual jump-to-top replace Mergify's automatic
enrollment and high/low priority rules.

| Queue behavior | GitHub merge queue policy |
| --- | --- |
| Enrollment | A Zebra maintainer selects **Merge when ready** on an approved PR |
| Ordering | FIFO; a maintainer can manually jump an urgent PR to the top |
| CI concurrency | Up to five cumulative merge-group builds |
| Final merges | One merge commit per PR |
| Single-PR hold | `merge-policy` check and `do-not-merge` label |
| Release freeze | Merge Freeze `mergefreeze` status |
| Failed queue check | The PR is removed and later groups are rebuilt |

Unlike the previous Mergify queue, the native queue does not provide automatic
enrollment, label-based high and low priority, CI batch construction and bisection,
or Mergify's dashboard and queue statistics. The simpler policy is intentional.

### Queue configuration

The queue is repository configuration rather than anything in git, so it is changed in
the `PR Requirements` ruleset, not in a pull request. It currently requires six status
checks — `lint`, `unit-tests`, `test-crates`, `pr-gate-result`, `merge-policy` and
`mergefreeze` — each pinned to the app that produces it, so nothing else can report a
passing result in their name.

The queue itself uses merge method `MERGE`, build concurrency `5`, `ALLGREEN`, minimum
and maximum pull requests to merge of `1`, a two-minute minimum wait, and a
**180-minute check response timeout**. That last one matters: the default is 60
minutes and unit tests take up to 69, so at the default every entry that touches Rust
would be dropped from the queue as assumed-failed while its checks were still running.

Merge Freeze needs its `mergefreeze` status among the required checks, and
`Require merge queue` selected, for the freeze to gate anything — see
[their merge queue guide](https://docs.mergefreeze.com/github-merge-queue).

Adding a required check that pull requests do not already produce blocks every open
one until each is pushed to or rebased, so land the workflow first and require it
afterwards.

Each required status check is produced by exactly one workflow. A `changes` job uses [`dorny/paths-filter`](https://github.com/dorny/paths-filter) against [`.github/path-filters.yml`](https://github.com/ZcashFoundation/zebra/blob/main/.github/path-filters.yml) to gate worker jobs via `if:`; an aggregator job named after the workflow basename (`lint`, `unit-tests`, `test-crates`, ...) runs with `if: ${{ !cancelled() }}` and `re-actors/alls-green`, and is the sole producer of the required-check context. It still runs, and fails, when a worker job fails or times out. When `cancel-in-progress` cancels a superseded run, the aggregator ends as `cancelled` instead of reporting a failure, and the replacement run reports the check. The aggregator job ID, the workflow file basename, and the ruleset context name are kept identical so `grep -r '<context>:' .github/workflows/` finds the producer in one hop.

On `pull_request` and `merge_group` events, paths-filter v4 selects the event's base
and head commits, so a queue entry costs what its changes cost rather than a full
matrix. On `push` to `main` the filter step is skipped and every gated worker runs
(the `|| 'true'` default on the `changes` job outputs makes this explicit).

Workflows that are not required checks, such as `docs-check.yml` and `test-docker.yml`,
filter with native `on.pull_request.paths` instead, and have no `changes` job or
aggregator. A workflow skipped by `paths` reports no check at all, which only matters for
a required check, so a non-required workflow can skip itself outright. To make one of these
workflows a required check, convert it to the pattern above first.

### Branch Protection Rules

Branch protection rules should be added for every failure that should stop a PR merging, break a release, or cause problems for Zebra users.
We also add branch protection rules for developer or devops features that we need to keep working, like coverage.

But the following jobs don't need branch protection rules:

- Testnet jobs: testnet is unreliable.
- Optional linting jobs: some lint jobs are required, but some jobs like spelling and actions are optional.
- Jobs that rarely run: for example, cached state rebuild jobs.
- Setup jobs that will fail another later job which always runs, for example: Google Cloud setup jobs.
  We have branch protection rules for build jobs, but we could remove them if we want.

To add a new gated job to an existing required check, add it to the producing workflow, then add its job ID to the aggregator under both `needs:` and `allowed-skips:`. To add a brand-new required check:

1. Add an entry to `.github/path-filters.yml` named after the workflow basename (use underscores in the filter key to avoid expression-syntax ambiguity).
2. Build the workflow with a `changes` job that reads the filter, gated workers, and an aggregator job whose ID matches the workflow basename.
3. Ask `#devops` to add the aggregator job ID to the GitHub ruleset.

Adding a new Zebra crate automatically extends the `cargo hack --workspace` checks in [test-crates.yml](https://github.com/ZcashFoundation/zebra/blob/main/.github/workflows/test-crates.yml); no manual step is required.

#### Admin: Changing the Ruleset

[Zebra repository admins](https://github.com/orgs/ZcashFoundation/teams/zebra-admins) and
[Zcash Foundation organisation owners](https://github.com/orgs/ZcashFoundation/people?query=role%3Aowner)
can change the `PR Requirements` ruleset in the Zebra repository.

To change required checks:

Any developer:

1. Run a PR containing the new aggregator, so its job ID is available to autocomplete in the ruleset UI.

Admin:

1. Go to the [repository rules](https://github.com/ZcashFoundation/zebra/settings/rules).
2. Open the `PR Requirements` ruleset.
3. Edit **Require status checks to pass before merging**.

To add jobs:

1. Start typing the name of the job or step in the search box
2. Select the name of the job or step to add it

To remove jobs:

1. Go to `Status checks that are required.`
2. Find the job name, and click the cross on the right to remove it

Finally, save the ruleset using your security key if needed.

If you accidentally delete a lot of rules, and you can't remember what they were, ask a
ZF organisation owner to send you a copy of the rules from the [audit log](https://github.com/organizations/ZcashFoundation/settings/audit-log).

Organisation owners can also monitor rule changes and other security settings using this log.

#### Admin: Manually Merging PRs

Admins can allow merges with failing CI, to fix CI when multiple issues are causing failures.

Admin merges use the ruleset's documented bypass path. Put the reason on the PR and
restore the normal ruleset enforcement immediately after repairing `main`.

### Pull Requests from Forked Repositories

GitHub doesn't allow PRs from forked repositories to have access to our repository secret keys, even after we approve their CI.
This means that Google Cloud CI fails on these PRs.

When a fork PR requires a secret-bearing GCP integration run, we can merge it by:

1. Reviewing the code to make sure it won't give our secret keys to anyone
2. Pushing a copy of the branch to the Zebra repository
3. Opening a PR using that branch
4. Closing the original PR with a note that it will be merged
5. Asking another Zebra developer to approve the new PR

## Manual Testing Using Google Cloud

Some Zebra developers have access to the Zcash Foundation's Google Cloud instance, which also runs our automatic CI.

Please shut down large instances when they are not being used.

### Automated Deletion

The [Delete GCP Resources](https://github.com/ZcashFoundation/zebra/blob/main/.github/workflows/zfnd-delete-gcp-resources.yml)
workflow automatically deletes test instances, instance templates, disks, and images older than a few days.

If you want to keep instances, instance templates, disks, or images in Google Cloud, name them so they don't match the automated names:

- deleted instances and disks end in a commit hash, so use a name that doesn't end in `-[0-9a-f]{7,}`
- deleted instance templates start with `zebrad-`, and deleted disks and images start with `zebrad-` or `lwd-`, so use a name starting with anything else

A template that a managed instance group still uses is never deleted.

Our production Google Cloud project doesn't have automated deletion.

## Troubleshooting

To improve CI performance, some Docker tests are stateful.

Tests can depend on:

- built Zebra and `lightwalletd` docker images
- cached state images in Google cloud
- jobs that launch Google Cloud instances for each test
- multiple jobs that follow the logs from Google Cloud (to work around the 6 hour GitHub actions limit)
- a final "Run" job that checks the exit status of the Rust acceptance test
- the current height and user-submitted transactions on the blockchain, which changes every minute

To support this test state, some Docker tests depend on other tests finishing first.
This means that the entire workflow must be re-run when a single test fails.

### Finding Errors

0. Check if the same failure is happening on the `main` branch or multiple PRs.
   If it is, open a ticket and tell the Zebra team lead.

1. Look for the earliest job that failed, and find the earliest failure.

For example, this failure doesn't tell us what actually went wrong:

> Error: The template is not valid. ZcashFoundation/zebra/.github/workflows/zfnd-build-docker-image.yml@8bbc5b21c97fafc83b70fbe7f3b5e9d0ffa19593 (Line: 52, Col: 19): Error reading JToken from JsonReader. Path '', line 0, position 0.

<https://github.com/ZcashFoundation/zebra/runs/8181760421?check_suite_focus=true#step:41:4>

But the specific failure is a few steps earlier:

> #24 2117.3 error[E0308]: mismatched types
> ...

<https://github.com/ZcashFoundation/zebra/runs/8181760421?check_suite_focus=true#step:8:2112>

1. The earliest failure can also be in another job or pull request:
   - check the whole workflow run (use the "Summary" button on the top left of the job details, and zoom in)
   - if the merge queue dequeued the PR, the failure is on the merge group, not on the PR: open the queue entry from the PR timeline and read the `merge_group` run. A failure there that does not reproduce on the PR alone means the PR conflicts semantically with something ahead of it in the queue.

2. If that doesn't help, try looking for the latest failure. In Rust tests, the "failure:" notice contains the failed test names.

### Fixing CI Sync Timeouts

CI sync jobs near the tip will take different amounts of time as:

- the blockchain grows, and
- Zebra's checkpoints are updated.

To fix a CI sync timeout, follow these steps until the timeouts are fixed:

1. Check for recent PRs that could have caused a performance decrease
2. [Update Zebra's checkpoints](https://github.com/ZcashFoundation/zebra/blob/main/zebra-utils/README.md#zebra-checkpoints)
3. If a Rust test fails with "command did not log any matches for the given regex, within the ... timeout":

   a. If it's the full sync test, [increase the full sync timeout](https://github.com/ZcashFoundation/zebra/pull/5129/files)

   b. If it's an update sync test, [increase the update sync timeouts](https://github.com/ZcashFoundation/zebra/commit/9fb87425b76ba3747985ea2f22043ff0276a03bd#diff-92f93c26e696014d82c3dc1dbf385c669aa61aa292f44848f52167ab747cb6f6R51)

### Fixing Duplicate Dependencies in `Check deny`

Zebra's CI checks for duplicate crate dependencies: multiple dependencies on different versions of the same crate.
If a developer or dependabot adds a duplicate dependency, the `Check deny` CI job will fail.

You can view Zebra's entire dependency tree using `cargo tree`. It can also show the active features on each dependency.

To fix duplicate dependencies, follow these steps until the duplicate dependencies are fixed:

1. Check for updates to the crates mentioned in the `bans` errors in the `Check deny` logs, and try doing them in the same PR.
   For an example, see [PR #5009](https://github.com/ZcashFoundation/zebra/pull/5009#issuecomment-1232488943).

   a. Check for open dependabot PRs, and

   b. Manually check for updates to those crates on <https://crates.io>.

2. If there are still duplicate dependencies, try removing those dependencies by disabling crate features:

   a. Check for features that Zebra activates in its `Cargo.toml` files, and try turning them off, then

   b. Try adding `default-features = false` to Zebra's dependencies (see [PR #4082](https://github.com/ZcashFoundation/zebra/pull/4082/files)).

3. If there are still duplicate dependencies, add or update `skip-tree` in [`deny.toml`](https://github.com/ZcashFoundation/zebra/blob/main/deny.toml):

   a. Prefer exceptions for dependencies that are closer to Zebra in the dependency tree (sometimes this resolves other duplicates as well),

   b. Add or update exceptions for the earlier version of duplicate dependencies, not the later version, and

   c. Add a comment about why the dependency exception is needed: what was the direct Zebra dependency that caused it?

   d. For an example, see [PR #4890](https://github.com/ZcashFoundation/zebra/pull/4890/files).

4. Repeat step 3 until the dependency warnings are fixed. Adding a single `skip-tree` exception can resolve multiple warnings.

#### Fixing "unmatched skip root" warnings in `Check deny`

1. Run `cargo deny --all-features check bans`, or look at the output of the "Check bans, licenses, sources with all features" step in the latest `Check deny` job on the `main` branch

2. If there are any "skip tree root was not found in the dependency graph" warnings, delete those versions from `deny.toml`

### Fixing Disk Full Errors

If the Docker cached state disks are full, increase the disk sizes in:

- [zfnd-deploy-integration-tests-gcp.yml](https://github.com/ZcashFoundation/zebra/blob/main/.github/workflows/zfnd-deploy-integration-tests-gcp.yml)
- [zfnd-deploy-nodes-gcp.yml](https://github.com/ZcashFoundation/zebra/blob/main/.github/workflows/zfnd-deploy-nodes-gcp.yml)

If the GitHub Actions disks are full, follow these steps until the errors are fixed:

0. Check if error is also happening on the `main` branch. If it is, skip the next step.
1. Update your branch to the latest `main` branch, this builds with all the latest dependencies in the `main` branch cache.
2. Clear the GitHub Actions code cache for the failing branch. Code caches are named after the compiler version.
3. Clear the GitHub Actions code caches for all the branches and the `main` branch.

These errors often happen after a new compiler version is released, because the caches can end up with files from both compiler versions.

You can find a list of caches using:

```sh
gh api -H "Accept: application/vnd.github+json" repos/ZcashFoundation/Zebra/actions/caches
```

And delete a cache by `id` using:

```sh
gh api --method DELETE -H "Accept: application/vnd.github+json" /repos/ZcashFoundation/Zebra/actions/caches/<id>
```

These commands are from the [GitHub Actions Cache API reference](https://docs.github.com/en/rest/actions/cache).

### Retrying After Temporary Errors

Some errors happen due to network connection issues, high load, or other rare situations.

If it looks like a failure might be temporary, try re-running all the jobs on the PR using one of these methods:

1. click on the failed job, and select "re-run all jobs". If the workflow hasn't finished, you might need to cancel it, and wait for it to finish.
2. `@dependabot recreate` (for dependabot PRs only)

A flaky required check costs more in the queue than on a PR: it fails the merge group, dequeues
the PR, and rebuilds everything behind it. Queue the PR again after re-running it green. If the
same test flakes repeatedly, quarantine it rather than re-queueing.

Here are some of the rare and temporary errors that should be retried:

- Docker: "buildx failed with ... cannot reuse body, request must be retried"
- Failure in `local_listener_fixed_port_localhost_addr_v4` Rust test, mention [ticket #4999](https://github.com/ZcashFoundation/zebra/issues/4999) on the PR
- any network connection or download failures

We track some rare errors using tickets, so we know if they are becoming more common and we need to fix them.
