---
name: zebra-pr
description: Prepare, open, or update a Zebra pull request, including its title and description. Use before running `gh pr create`, when drafting or revising a PR title or description, and after pushing changes that alter a PR's scope.
---

# Open a Zebra pull request

Release PRs from `release-plz`, checkpoint update PRs, and dependabot PRs write their own descriptions, so this skill doesn't apply to them. A break-glass manual release follows `.github/PULL_REQUEST_TEMPLATE/release-checklist-legacy.md`.

## 1. Confirm the PR can be opened

Check the contribution gate in `AGENTS.md`. Maintainers skip it:

```bash
gh api repos/ZcashFoundation/zebra --jq '.permissions.maintain'
```

Otherwise, the change needs an issue that a Zebra team member has acknowledged. Without one, keep the work local.

If the change fixes a vulnerability that affects a tagged release, follow `SECURITY.md` before opening a public PR.

## 2. Gather evidence and prepare the branch

Gather the observed evidence required for the PR class ([`references/evidence-by-class.md`](references/evidence-by-class.md)) _before_ opening the PR as ready for review.

- Capture pre-fix failures (or revert-falsification) and isolated performance baselines during implementation rather than writing post-hoc assertions.
- If central evidence cannot be gathered yet (for example, it needs a hosted dispatch run or a cluster comparison), keep work local or open as a Draft (`gh pr create --draft`) with `- **Missing before ready:** <what>` at the top of `## Evidence`. Never mark the PR ready until that evidence is observed on the head commit.

Run the local quality checks for what the PR changes (CI runs them too, and a failure costs a review round):

| The PR changes | Run |
|---|---|
| Rust code | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo nextest run` for the affected crates |
| Workflows and actions | `actionlint` and `zizmor`, comparing findings before and after the change |
| Shell scripts | `shellcheck`, and the script's tests under `.github/scripts/` if it has them |
| Markdown and the book | `markdownlint` with `.trunk/configs/.markdownlint.yaml`, `codespell`, and `mdbook build book` for book changes |
| Dependencies | `cargo deny check` |
| Dashboards and alerts | Load them in `docker/docker-compose.observability.yml` |

Then:

- The PR gate requires a change fragment for each changed publishable crate when the title type is `feat`, `fix`, `perf`, `refactor`, or `build`, or the title has `!`. See "Changelog" in `AGENTS.md`. `test`, `ci`, `docs`, and `chore` PRs don't need one. Write user- or caller-visible entries symptom-first (what callers observe before any internal cause).
- Update the docs in the same PR when the change affects what users, operators, or contributors do: configuration, RPC methods, metrics, CLI behavior, or a procedure in `book/`.
- Write every commit message in conventional commit format. Branch commits land on `main`, and `release-plz` reads them. Add no `Co-Authored-By` trailers or "Generated with" footers.

## 3. Write the title

Use conventional commit format: `type(scope): description`, in at most **72 characters** including the prefix. The title is the merge commit message, and the PR gate checks it.

- Name the single behavior a reviewer is approving, not the files you touched.
- Pick the type by what changes for users of the code: `fix(ci)` and `ci` both fit a workflow fix, but `fix(state)` on a crate change requires a change fragment, and `test(state)` doesn't.
- Mark a breaking change to a published crate with `!` on the title and on the commit that introduces it.
- If one title can't honestly cover the change, split the PR.

## 4. Write the description

Build the body from `.github/pull_request_template.md` and remove all HTML comments. Write for a reviewer deciding whether to approve without having opened the diff yet. Keep the visible prose (outside fenced code blocks) **under 400 words** (target **under 300 words**), regardless of diff size. If a PR cannot fit inside this budget, split the PR or move durable architecture/design prose into the issue, an ADR in `docs/decisions/`, or `book/` and link it.

### Links

Put every relation to an issue or another PR on its own line above `## Summary` (replace unstructured `#N` mentions inside prose):

```markdown
Fixes #123
Part of #124: adds the RPC field; the state index is left for a later PR
Closes #456: supersedes it with a smaller fix
Depends on #789: review only the last commit until it merges
Related to #790: changes the same function and needs a rebase onto this PR
```

- `Fixes` resolves an issue. Note that GitHub ignores closing keywords when the PR merges into `next` instead of the default branch `main`; close the issue when promoting `next` to `main`.
- `Part of` partly resolves an issue; name the slice delivered here and what remains.
- `Closes` supersedes another PR, with a one-line reason. GitHub doesn't close a PR through this keyword, so close the replaced PR by hand once this one merges.
- `Depends on` marks a stacked PR. Say which commits to review and describe only this layer.
- `Related to` notes another issue or PR that affects review or landing order.

A maintainer PR with no issue omits the link block.

### Summary

Say what changes and why, starting with the concrete problem/outcome and sizing context to the PR's links:

1. **Opening (1–3 sentences):** Name the broken invariant, symptom, or operational outcome in present tense with concrete subjects (for example, `"The inbound service drops..."` instead of `"This PR edits..."`).
   - **Issue-linked (`Fixes` / `Part of`):** One-sentence anchor + landed outcome + any deviation from the issue's plan. Do not copy the issue's background, investigation timeline, or acceptance checklist.
   - **Standalone or `Depends on` only:** Sentence 1 must state the concrete trigger, bug, measured bottleneck, or operational failure today — never describe only the mechanism or bury motivation in `AI Disclosure`.
2. **Optional visual (at most 1 per concern):** Replace prose when control flow, message ordering, state transitions, file splits, or multi-option comparisons are clearer visually. Default to a 4–12 line compressed pseudocode `diff` for Rust logic; use Mermaid `sequenceDiagram`, `stateDiagram-v2`, `flowchart`, shallow trees, or tables per [`references/visuals-and-citations.md`](references/visuals-and-citations.md).
3. **Decision bullets (0–4 bold-lead bullets, <=2 sentences each):** `- **Why <choice>:** ...`, `- **Out of scope:** ...`, `- **Operator / caller action:** ...`. Include only constraints, tradeoffs, rejected alternatives, or migrations a reviewer would otherwise question. Delete when the diff is self-explanatory.
4. **Citations & `Sources:`:** Cite stable specs inline (`ZIP 317 §Fee calculation`, `Zcash Protocol Spec §7.1.2`, `RFC ...`) without URLs, distinguishing consensus rules from `zcashd` parity and Zebra policy. Add a `Sources:` footer with 40-char commit SHA permalinks only for external code, moving drafts, advisories, or conflicting docs ([`references/visuals-and-citations.md`](references/visuals-and-citations.md)).

### Evidence

Give concrete observations from the current head commit matching the PR class ([`references/evidence-by-class.md`](references/evidence-by-class.md)):

- Prefer `- **Before:** ...` / `- **After:** ...` behavioral contrasts, named failing-then-passing regression tests, isolated benchmark comparisons, or screenshots/dry-runs.
- Keep `- **Not tested:** <what and why>` beside the result only for material gaps a reviewer might assume were covered.
- Skip `cargo fmt`, `clippy`, and routine CI suite counts; ban `"should pass"` or `"expected to"`.
- Delete `## Evidence` only when nothing changes at runtime (prose-only docs or version bumps).

### Merge Danger

Evaluate reversibility **at merge time** for the PR's actual target branch (`main` or `next`), keeping `**Door:**` machine-parseable and separate from post-release contract lock-in ([`references/merge-danger.md`](references/merge-danger.md)):

- **`Door:`** — write bare lowercase `two-way` or `one-way` alone on its line with no period:
  - `two-way`: reverting the PR (plus ordinary CD redeploy on `stage` or `next`) leaves nothing behind.
  - `one-way`: merging mutates persistent node disks (`stage`/`next` DB format upgrades), deletes/renames infrastructure, runs a `main` release publish, or mutates secrets/permissions/required checks that a revert cannot undo.
- Add 1–2 sentences below `**Door:**` only when `one-way` (naming what remains and recovery steps) or when merging immediately exposes live `main` assets (such as `curl` installer scripts or `book/` docs for unreleased flags).
- **`After release:`** _(optional — delete when internal-only)_ — when changing consensus, P2P wire protocol, published crate API (`!`), RPC, config, CLI, or metrics, name the exact release boundary (`<crate>` on `crates.io` via `main` Release PR, `main` stable `zebrad` release, or `next` pre-release) and affected callers.
- **`Blast radius:`** — what a defect would affect in a few words (`sync`, `mempool`, `RPC clients`, `state on disk`, `CI only`), plus 1 sentence only for a non-obvious security or performance tradeoff.

### AI Disclosure

One sentence naming the tool and what it did (plus human review), for example `"Claude Code wrote the implementation and tests; I reviewed both."` or `"No AI tools."`.

### Deletion pass

Before opening or updating, apply these cuts to every sentence:

- **Restates the diff or linked issue:** cut file-by-file narration, repeated issue backstory, and implementation details that belong in a code comment.
- **Duplicates a visual or CI:** cut prose that narrates a `diff`/diagram/table beside it, or recites CI checks.
- **Session history or future plans:** cut drafting history, review-round logs, and follow-up plans (put follow-ups in an issue).
- **Zero-impact sentence or empty section:** delete any sentence whose removal leaves the approval decision intact, and delete sections with nothing to add rather than writing `"None"` or `"N/A"`.

## 5. Open and maintain the PR

Write the body to a file and pass it with `--body-file` so formatting survives:

```bash
gh pr create --repo ZcashFoundation/zebra --base main --title "fix(network): ..." --body-file pr-body.md
```

Use `--base next` for changes targeting `next`, and `--draft` whenever required evidence is not yet observed.

After pushing changes that alter the scope, base branch, or behavior, re-verify the evidence and `Merge Danger` against the final head diff and rewrite the affected sections in place — never append a `## Update after review` section. Explain review-comment fixes in replies on the review thread; update the PR body only when the PR's behavior, evidence, or risk changes. When a PR this one depends on merges, retarget or rebase and remove the `Depends on` line.
