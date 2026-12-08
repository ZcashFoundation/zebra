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
- If central evidence cannot be gathered yet (for example, it needs a hosted dispatch run or a cluster comparison), keep work local or open as a Draft (`gh pr create --draft`) with `- **Missing before ready:** <what>` at the top of `## Evidence`. Do not request review until that evidence is observed on the head commit. If a required hosted check skips Draft PRs (such as `Test Docker Config` in `.github/workflows/test-docker.yml` or `Build CD Docker` in `.github/workflows/zfnd-deploy-nodes-gcp.yml`), validate locally first (`docker build`/`docker run` or `workflow_dispatch` on `dev`); if local or dispatch validation is unavailable, mark the PR ready solely to trigger that job without requesting review, then update `## Evidence` with the observed result (or return to Draft if it fails) before requesting review.

Run the local quality checks for what the PR changes (CI runs them too, and a failure costs a review round):

| The PR changes | Run |
|---|---|
| Rust code | `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo nextest run` for the affected crates |
| Workflows and actions | `actionlint` and `zizmor`, comparing findings before and after the change |
| Dockerfiles and container scripts | `hadolint`, plus local `docker build --target runtime -f docker/Dockerfile .` and `docker run` checks when Docker is available |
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
- For multi-crate changes, pick the single primary behavioral scope or omit `(scope)` (for example, `feat!: ...`).
- Pick the type by what changes for users of the code: `fix(ci)` and `ci` both fit a workflow fix, but `fix(state)` on a crate change requires a change fragment, and `test(state)` doesn't.
- Mark a breaking change to a published crate with `!` on the title and on the commit that introduces it.
- If one title can't honestly cover the change, split the PR.

## 4. Write the description

Build the body from `.github/pull_request_template.md` and remove all HTML comments. Keep prose **under 400 words** (target **under 300 words**), counted outside fenced code blocks, Markdown tables, and HTML comments, regardless of diff size. Never remove a helpful diagram, `diff`, or table to fit the word budget — only omit or trim a visual or table if it is so large or noisy that it makes the PR harder to understand. If prose still cannot fit inside this budget, split the PR or move durable architecture/design prose into the issue, an ADR in `docs/decisions/`, or `book/` and link it.

**Plain English throughout:** Apply the same clear, readable style across **every section** (`Summary`, `Evidence`, and `Merge Danger`), not just `Summary`:

- Write for a reviewer who has not opened **Files changed**.
- Use short, natural sentences — avoid slash-packed shorthand (such as `"prod/operator upgrades"` or `"upgrade/restart/equivalence"`), nested parenthetical lists, internal file paths, internal struct/method/test-function catalogs, and internal cloud resource names (`zebrad-cache-next-*`, `MIGs`, `zfnd-prod-zebra` — say `"stage nodes"`, `"next nodes' disks"`, or `"production nodes"`).
- Name a technical identifier only when callers or operators directly interact with it (an RPC method, config key, environment variable, CLI flag, metric, or breaking public API type).

### Links

Put link lines above `## Summary` **only** for relationships GitHub's PR UI does not display natively:

```markdown
Fixes #123
Closes #456: supersedes it with a smaller fix
Depends on #789: deploys the new API field before this client change
```

- `Fixes` links and closes an issue. For partial work on an umbrella issue, prefer creating and linking a GitHub **sub-issue** (`Fixes #<sub-issue>`) instead of prose tags. Note that GitHub ignores closing keywords when the PR merges into `next` instead of the default branch `main`; close the issue when promoting `next` to `main`.
- `Closes` supersedes another PR, with a one-line reason (GitHub has no native PR-supersedes-PR link, so close the replaced PR manually once this one merges).
- `Depends on` is **only** for unstacked prerequisites (targeting `main` or `next`) or cross-repo prerequisites. Whenever a PR is stacked on its parent PR's branch — whether managed with `gh stack` or stacked manually — omit `Depends on` and `"review all commits"`, because GitHub already shows the base branch and isolates that layer's diff.
- Omit `Part of` and `Related to` as top-banner lines. If a PR delivers only part of an umbrella issue with no sub-issue, state the slice and what remains out of scope concisely in `## Summary` (for example, `- **Out of scope for #11281:** ...`). Inline `#N` mentions in prose are allowed for historical precedent or merged baselines.

A maintainer PR with no applicable link omits the link block.

### Summary

Explain **why** the PR exists and what outcome changes in plain domain language:

1. **Why before What (2–3 sentences, required on EVERY PR):**
   - Sentence 1 **must** explain **why** we are making this change — what is broken, slow, unsafe, or missing today and why it matters. This applies to **every** PR, whether `Fixes #N` is linked or not (linking an issue skips its investigation timeline and discussion thread, _never_ the concise reason the PR exists).
   - Sentence 2 states **what** changes as an observable outcome (not which files or functions were edited). If covering only part of an umbrella issue with no sub-issue, state what remains out of scope.
2. **Prefer a visual when it helps visualize the change (at most 1 per concern):** A plain-domain `diff`, Mermaid diagram, shallow tree, or Markdown table is preferred over prose alone whenever it clarifies behavior, flow, structure, or comparisons, and must never be cut to fit the prose word budget unless it is excessive enough to hurt readability; skip visuals only on trivial or mechanical changes where they add noise. Use plain domain labels inside `diff` and Mermaid visuals rather than Rust signatures or internal module paths ([`references/visuals-and-citations.md`](references/visuals-and-citations.md)).
3. **Restraint on bullets (0–3 bold-lead bullets, <=2 sentences each):** Include only high-level tradeoffs, out-of-scope boundaries, or required caller/operator actions. Do **not** add bullets explaining low-level implementation details (why an internal field is separated or why a guard checks a specific condition) — put those in code comments. Delete all bullets when the diff is self-explanatory.
4. **Citations & `Sources:`:** Cite stable specs inline (`ZIP 317 §Fee calculation`, `Zcash Protocol Spec §7.1.2`, `RFC ...`) without URLs, distinguishing consensus rules from `zcashd` parity and Zebra policy. Add a `Sources:` footer only for pinned external code (40-char commit SHA permalinks), moving draft ZIP PRs (`owner/repo#N` shorthand), advisories, or conflicting docs ([`references/visuals-and-citations.md`](references/visuals-and-citations.md)).

### Evidence

Give plain, readable outcomes observed on the current head commit that prove the PR's claims ([`references/evidence-by-class.md`](references/evidence-by-class.md)):

- Keep a line only when it tells the reviewer something the diff, the `Summary`, and the CI checks do not: a reproduced failure, a measurement, or a run of something CI does not run. Cut any line that repeats the `Summary` or narrates the diff.

- Write short, plain sentences leading with `- **Before:** ...` and `- **After:** ...` behavioral contrasts, isolated benchmark comparisons, or screenshots and dry-runs.
- State the size of every measured change so the reader does not do the math: put a `Change` column in the comparison table, or a figure in the sentence, next to the raw numbers. Use a ratio for a large change (`3.8x fewer runner minutes`), a percentage for a small one (`12% faster`), and add the absolute difference when it matters on its own (`88 ms sooner`). Say the direction in words (faster, slower, fewer, more), and say `no significant change` when the measurement cannot tell the two apart.
- Split distinct checks across short bullets instead of stuffing many items into one parenthetical or slash-packed sentence, and do not dump lists of internal unit-test function names (name a test only when needed to locate a specific regression test or run an ignored or stateful command).
- Keep `- **Not tested:** <what and why>` only for material gaps a reviewer might assume were covered, never for evidence the PR did not need.
- Skip `cargo fmt`, `clippy`, and routine CI suite counts; ban `"should pass"` or `"expected to"`.
- Delete `## Evidence` when no line passes that test: prose-only docs, routine dependency updates and version bumps, and mechanical changes that the diff and CI already show. A claim the diff cannot prove, such as a speedup or a fixed failure, still needs its evidence.

### Merge Danger

Evaluate reversibility **at merge time** for the PR's actual target branch (or target trunk when stacked), keeping `**Door:**` machine-parseable and writing the explanation in plain English rather than cloud infrastructure or slash-piled shorthand ([`references/merge-danger.md`](references/merge-danger.md)):

- **`Door:`** — write bare lowercase `two-way` or `one-way` alone on its line with no period:
  - `two-way`: reverting the PR (plus ordinary CD redeploy on `stage` or `next`) leaves nothing behind.
  - `one-way`: merging mutates persistent node disks (database format upgrades on `stage` or `next` nodes), deletes or renames infrastructure, runs a `main` release publish, or mutates secrets, permissions, or required checks that a revert cannot undo.
- Add 1–2 plain sentences below `**Door:**` only when `one-way` (what remains and how to recover), when merging immediately exposes live `main` assets (such as `curl` installer scripts or `book/` docs for unreleased flags), or for non-obvious rollout constraints.
- **`After release:`** _(optional — delete when internal-only)_ — when changing consensus, peer protocol, published crate API (breaking `!` or new `pub` items), RPC, config, CLI, metrics, or release-triggered production deployments, explain in one plain sentence which release locks it in (`crates.io` release from `main`, next stable `zebrad` release, release candidate, or `next` pre-release) and who is affected.
- **`Blast radius:`** — affected feature, callers, or environment in plain words, plus 1 sentence only for a non-obvious security or performance tradeoff.

### AI Disclosure

One sentence naming the tool and what it did (plus human review), for example `"Claude Code wrote the implementation and tests; I reviewed both."` or `"No AI tools."`.

### Deletion pass

Before opening or updating, apply these cuts to every sentence:

- **Jargon, code soup, and dense prose:** across `Summary`, `Evidence`, and `Merge Danger`, cut internal file paths, internal struct/method/helper names, test-function catalogs, cloud resource names, low-level implementation rationales, and slash-packed or overloaded sentences — code details belong in **Files changed** and inline code comments.
- **Restates the diff or linked issue:** cut file-by-file narration and repeated issue investigation history (keep Sentence 1's concise _why_).
- **Duplicates a visual, the `Summary`, or CI:** cut prose that narrates a `diff`/diagram/table beside it, Evidence lines that repeat the `Summary` or the diff, and recited CI checks.
- **Session history or future plans:** cut drafting history, review-round logs, and follow-up plans (put follow-ups in an issue).
- **Zero-impact sentence or empty section:** delete any sentence whose removal leaves the approval decision intact, and delete sections with nothing to add rather than writing `"None"` or `"N/A"`.

## 5. Open and maintain the PR

Write the body to a file and pass it with `--body-file` so formatting survives:

```bash
gh pr create --repo ZcashFoundation/zebra --base main --title "fix(network): ..." --body-file pr-body.md
```

Use `--base next` for changes targeting `next`, and `--draft` whenever required evidence is not yet observed.

**Stacked PRs (`gh stack`):** When splitting multi-part work into dependent layers, prefer `gh stack` (`gh stack init`, `gh stack add`, `gh stack submit --auto`, then `gh pr edit --title "..." --body-file pr-body.md` per layer). GitHub shows the parent branch and isolates each layer's diff automatically for both `gh stack` PRs and manually stacked base branches, so omit manual `Depends on` lines on any stacked PR.

After pushing changes that alter the scope, base branch, or behavior, re-verify the evidence and `Merge Danger` against the final head diff and rewrite the affected sections in place — never append a `## Update after review` section. Explain review-comment fixes in replies on the review thread; update the PR body only when the PR's behavior, evidence, or risk changes. Remove any unstacked `Depends on` line once its prerequisite merges.
