# Evidence by PR Class

Evidence is an observed result from this PR's head commit, not a test plan or a summary of CI status. Gather it before opening the PR as ready for review.

Evidence exists to prove a claim the reviewer cannot check from the diff, the `Summary`, or the CI checks: a reproduced failure, a measurement, or a run of something CI does not run. Keep a line only when it does that. When no line does, delete `## Evidence`, whatever the PR class.

## Evidence That Proves Each Kind of Claim

The table lists what proves the claim each PR class usually makes. A row applies only when the PR makes that claim and the diff, `Summary`, and CI do not already show it. When a PR spans multiple classes (for example, `perf!` changing a public crate API), check every applicable row.

| PR class | Evidence that proves the claim |
|---|---|
| Bug fix (`fix`) | Triggering condition, observed failure on the base commit or with the fix reverted, and passing outcome on head (name a specific regression test only when helpful to locate it). |
| Performance (`perf`) | Workload or benchmark, network or state height, hardware, baseline commit, and isolated Before vs. After numbers for this PR alone, with the change stated beside them (name any stacked PRs if included). |
| New or changed RPC, config, CLI, or crate API (`feat` or `!`) | Real request and response, config output, or type contract through the public entrypoint, plus the old-client, default, or rejection case; compare with `zcashd` where parity applies. |
| Consensus or P2P wire protocol | Test vectors with their source (`ZIP`, `Zcash Protocol Spec`, or `zcashd`) and boundary checks (such as `activation_height - 1` and `activation_height`), observed peer interop, or differential and mutation checks demonstrating equivalence for consensus-preserving optimizations. |
| State DB format (`zebra-state`) | Upgrade run from prior cached state plus a fresh-sync equivalence check and restart verification (see `book/src/dev/state-db-upgrades.md`), plus how an older binary behaves against the upgraded state. |
| Refactor (`refactor`) | None when existing tests cover the behavior, because CI runs them. Add a line only for a check CI does not run, such as a comparison of output before and after. |
| New or changed tests only (`test`) | Target behavior plus a mutation check showing the new test fails when the guarded production check breaks; state the invocation command if the test is ignored, stateful, or regtest. |
| CI workflow, Docker, deploy, or shell script | An actual run of the changed path (local `docker build`/`docker run`, `workflow_dispatch` on `dev`, fork run, or dry run; or mark ready solely to trigger `.github/workflows/test-docker.yml` before requesting review when a hosted Docker job skips Drafts and local Docker is unavailable); if runnable only on `main`, release, or schedule, name the first live trigger. |
| Dependency update | None for a routine update: the lockfile diff and CI show it, and the motivating `RUSTSEC-*` advisory or upstream changelog entry belongs in `Summary`. When the update is there to fix an observed behavior, show that behavior before and after. |
| Visual (dashboard, `zebra-tui`, or `book/` layout) | Rendered screenshot or terminal capture with a one-sentence caption naming what to inspect. Prose edits to `book/` need none. |
| Prose-only docs or version bump | No runtime behavior to demonstrate — delete `## Evidence`. |

## Gate Rules

1. **Observed facts only.** Write results in past or present tense from the current head commit. Never claim a `- **Before:**` failure unless you actually observed it fail.
2. **Draft when missing.** If the central claim lacks evidence (for example, a live cluster or `dev` dispatch has not run yet, or a baseline benchmark is pending), keep the work local or open via `gh pr create --draft` with `- **Missing before ready:** <exact observation needed>` as the first line under `## Evidence`. Do not mark the PR ready or request review while that line remains — except when the only way to collect required evidence is a hosted check that skips Draft PRs (such as `.github/workflows/test-docker.yml` when local Docker validation is unavailable), in which case leave reviewers unrequested until the job finishes and `## Evidence` records the observed outcome (return to Draft if it fails).
3. **Ban redundancy, CI recitals, and speculation.** Never repeat the `Summary`, narrate the diff (such as the command that produced a lockfile change), or list `cargo fmt`, `cargo clippy`, lint results, routine `cargo nextest run` totals, or file counts — the diff and CI already show them. Never write speculative claims such as `"should pass"`, `"will fix"`, or `"expected to reduce"`.
4. **Honest caveats.** Use `- **Not tested:** <what and why>` only for gaps a reviewer might otherwise assume were covered (such as a live node run after unit-level simulation). Do not add one for evidence the PR never needed.
5. **Re-verify after scope changes.** Whenever new commits alter behavior, configuration, or stack base, re-run the affected check and rewrite `## Evidence` to match the final head commit.
6. **State the change, not only the numbers.** Every Before and After comparison gives the size of the change as a ratio (`2.6x faster`), a percentage (`41% less time`), or an absolute difference (`88 ms sooner`), in a `Change` column or in the sentence. Compute it from the numbers shown, name the direction in words, and write `no significant change` when a confidence interval includes zero or the runs are not comparable. Use a ratio for changes of about 2x or more and a percentage below that.
7. **Plain, readable outcomes over jargon and test-name lists.** Write short, plain sentences describing what failed before and passes now. Split distinct observations into short bullets instead of cramming many checks into one slash-packed or parenthetical sentence, and include a test function name only to point a reviewer to a targeted regression test or an ignored or stateful command.
