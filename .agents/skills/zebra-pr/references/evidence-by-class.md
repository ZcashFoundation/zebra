# Evidence by PR Class

Evidence is an observed result from this PR's head commit, not a test plan or a summary of CI status. Gather it before opening the PR as ready for review.

## Required Evidence Before Ready

When a PR spans multiple classes (for example, `perf!` changing a public crate API), satisfy every applicable row.

| PR class | Minimum evidence required |
|---|---|
| Bug fix (`fix`) | Triggering condition, observed failure on the base commit or with the fix reverted, and passing outcome on head (name a specific regression test only when helpful to locate it). |
| Performance (`perf`) | Workload or benchmark, network or state height, hardware, baseline commit, and isolated Before vs. After numbers for this PR alone (name any stacked PRs if included). |
| New or changed RPC, config, CLI, or crate API (`feat` or `!`) | Real request and response, config output, or type contract through the public entrypoint, plus the old-client, default, or rejection case; compare with `zcashd` where parity applies. |
| Consensus or P2P wire protocol | Test vectors with their source (`ZIP`, `Zcash Protocol Spec`, or `zcashd`) and boundary checks (such as `activation_height - 1` and `activation_height`), observed peer interop, or differential and mutation checks demonstrating equivalence for consensus-preserving optimizations. |
| State DB format (`zebra-state`) | Upgrade run from prior cached state plus a fresh-sync equivalence check and restart verification (see `book/src/dev/state-db-upgrades.md`), plus how an older binary behaves against the upgraded state. |
| Refactor (`refactor`) | Observed preservation of the covered behavior through existing tests without weakening assertions (no need to list internal test function names). |
| New or changed tests only (`test`) | Target behavior plus a mutation check showing the new test fails when the guarded production check breaks; state the invocation command if the test is ignored, stateful, or regtest. |
| CI workflow, Docker, deploy, or shell script | Before and after `actionlint` and `zizmor` findings, `hadolint`, or `shellcheck` plus script tests, and an actual run (local `docker build`/`docker run`, `workflow_dispatch` on `dev`, fork run, or dry run; or mark ready solely to trigger `.github/workflows/test-docker.yml` before requesting review when a hosted Docker job skips Drafts and local Docker is unavailable); if runnable only on `main`, release, or schedule, name the first live trigger. |
| Dependency update | Motivating `RUSTSEC-*` advisory or upstream changelog entry, the command that updated `Cargo.lock`, and affected feature build or test outcome. |
| Visual (`book/`, dashboard, `zebra-tui`) | Rendered screenshot or terminal capture with a one-sentence caption naming what to inspect. |
| Prose-only docs or `chore(release)` bump | No runtime behavior to demonstrate — delete `## Evidence`. |

## Gate Rules

1. **Observed facts only.** Write results in past or present tense from the current head commit. Never claim a `- **Before:**` failure unless you actually observed it fail.
2. **Draft when missing.** If the central claim lacks evidence (for example, a live cluster or `dev` dispatch has not run yet, or a baseline benchmark is pending), keep the work local or open via `gh pr create --draft` with `- **Missing before ready:** <exact observation needed>` as the first line under `## Evidence`. Do not mark the PR ready or request review while that line remains — except when the only way to collect required evidence is a hosted check that skips Draft PRs (such as `.github/workflows/test-docker.yml` when local Docker validation is unavailable), in which case leave reviewers unrequested until the job finishes and `## Evidence` records the observed outcome (return to Draft if it fails).
3. **Ban CI recitals and speculation.** Never list `cargo fmt`, `cargo clippy`, routine `cargo nextest run` totals, or file counts — CI already reports them. Never write speculative claims such as `"should pass"`, `"will fix"`, or `"expected to reduce"`.
4. **Honest caveats.** Use `- **Not tested:** <what and why>` only for gaps a reviewer might otherwise assume were covered (such as a live node run after unit-level simulation).
5. **Re-verify after scope changes.** Whenever new commits alter behavior, configuration, or stack base, re-run the affected check and rewrite `## Evidence` to match the final head commit.
6. **Plain, readable outcomes over jargon and test-name lists.** Write short, plain sentences describing what failed before and passes now. Split distinct observations into short bullets instead of cramming many checks into one slash-packed or parenthetical sentence, and include a test function name only to point a reviewer to a targeted regression test or an ignored or stateful command.
