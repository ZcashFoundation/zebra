<!--
Remove all HTML comments before opening. Keep visible prose under 400 words
(target under 300) outside fenced code blocks.

First lines above Summary, one per line (omit if standalone):
  Fixes #123
  Part of #123: <slice this PR delivers; what remains>
  Closes #456: <why this PR replaces PR #456>
  Depends on #789: <commits to review>
  Related to #790: <how it affects review or merge order>
-->

## Summary

<!--
1–3 sentences: what changes and why (outcomes, not file-by-file narration).
- With Fixes / Part of: one-sentence anchor + landed outcome; don't repeat the
  issue's backstory. Note any deviation from the issue.
- Standalone or Depends on only: sentence 1 must state the concrete trigger,
  bug, or bottleneck today.

Add below only when it helps review:
- One compact visual (4–12 line pseudocode `diff`, Mermaid diagram, shallow
  tree, or table) that replaces the prose it illustrates.
- Up to 4 bold-lead bullets (`- **Why X:** ...`) for non-obvious constraints,
  tradeoffs, caller/operator actions, or inline spec citations (`ZIP 317 §...`).
- A `Sources:` footer with pinned 40-char SHA permalinks only for external code
  (`zcashd`, `librustzcash`), moving drafts, advisories, or conflicting docs.
-->

## Evidence

<!--
Observed results from this PR's head commit (never "should pass"). Keep the PR
in Draft with `- **Missing before ready:** <what>` until required evidence exists:
- Bug fix: `- **Before:** ...` and `- **After:** ...` naming the regression test
  and confirming it fails without the fix.
- Performance: workload, network/hardware, and isolated Before vs. After numbers.
- Workflow, script, or DB upgrade: how it ran (dry-run, `dev` dispatch, or
  upgrade + fresh-sync check); name the first live trigger if unrunnable on PRs.
- Visual (`book/`, dashboard, TUI): screenshot + one-sentence caption.
- `- **Not tested:** <what and why>` only when a reviewer might assume coverage.

Skip `cargo fmt`, `clippy`, and routine CI suite runs. Delete this section only
when nothing changes at runtime (prose-only docs or version bumps).
-->

## Merge Danger

<!--
Evaluate AT MERGE TIME for this base branch (`main` deploys `stage` MIGs and
`zebra.zfnd.org`; `next` deploys `next` MIGs and `/next` book):
- **Door:** write bare lowercase `two-way` or `one-way` alone on the line
  (parsed by automation, no trailing period):
  - `two-way`: reverting the PR (plus ordinary CD redeploy) leaves nothing behind.
  - `one-way`: merging mutates state or artifacts outside git that revert does
    not undo (state-DB format upgrade on `stage`/`next` disks, deleted/renamed
    infra, Release PR publish, or secrets/permissions/required checks).
- Add 1–2 sentences below Door only when `one-way` (what remains and recovery)
  or when merging immediately exposes live `main` assets (e.g., `curl` scripts).
- If a later release turns this into a contract (consensus, P2P wire, crate API
  `!`, RPC, config, CLI, metrics), add a line:
  `**After release:** <exact release boundary and affected callers>`
- **Blast radius:** affected runtime surface, callers, or environment in a few
  words (+ 1 sentence only for a non-obvious security or performance tradeoff).
-->

**Door:**

**Blast radius:**

## AI Disclosure

<!-- One sentence naming the tool and what it did, or "No AI tools." -->
