<!--
Write every section (Summary, Evidence, and Merge Danger) in plain English for a
reviewer who has not opened Files changed. Use short, normal sentences — avoid
internal file paths, internal type/method/test names, cloud resource names, and
slash-packed shorthand. Keep prose under 400 words (target under 300) outside
fenced code blocks and Markdown tables — never drop a helpful diagram, `diff`, or
table for word count unless it is excessive and hurts readability. Remove all
HTML comments before opening.

First lines above Summary, one per line (include only relationships that apply):
  Fixes #123                                  # issue or sub-issue this PR closes (keep on stacked PRs too)
  Closes #456: <why this PR replaces PR #456> # superseding PR only
  Depends on #789: <why>                      # unstacked or cross-repo prerequisites only; omit when base is the parent PR's branch
-->

## Summary

<!--
2–3 sentences in plain domain language:
1. Why we are making this change (what is broken, slow, unsafe, or missing today
   and why it matters — ALWAYS include this, even when `Fixes #N` is linked;
   skip the issue's investigation history, not the reason).
2. What changes at the outcome level (not which files or methods were edited).
If covering only part of an umbrella issue with no sub-issue, note what remains.

Name a technical identifier only when callers or operators interact with it
directly (RPC, config key, env var, CLI flag, metric, or breaking public type).

Prefer a visual whenever it helps visualize the change, and add bullets or
sources only when needed:
- Preferred visual (excluded from the prose word budget): a compact diagram,
  plain-domain `diff` (4–12 lines), shallow tree, or Markdown table. Never drop a
  helpful visual for word count; skip only on trivial changes or if it is
  excessive and hurts readability.
- 0–3 short bullets for high-level tradeoffs, out-of-scope boundaries, or
  caller/operator actions. Put low-level implementation reasons in code comments.
- A `Sources:` footer only for pinned external code (40-char SHA permalinks),
  moving draft PRs (`owner/repo#N` shorthand), advisories, or conflicting docs.
-->

## Evidence

<!--
Keep a line only when it tells the reviewer something the diff, the Summary,
and the CI checks do not: a reproduced failure, a measurement, or a run of
something CI does not run. Delete this section when no line does that
(prose-only docs, routine dependency updates, version bumps, and mechanical
changes). A claim the diff cannot prove, such as a speedup or a fixed failure,
still needs its evidence.

Observed outcomes in plain English using short, clear sentences (never "should
pass", dense slash-packed lists, or catalogs of internal test names; name a test
only when helpful to locate a specific regression test or run an ignored/stateful
command). Keep the PR in Draft with `- **Missing before ready:** <what>` until
required evidence exists (if a required hosted check skips Draft PRs and local
checks cannot cover it, mark ready only to run it before requesting review and
update Evidence with the result):
- Bug fix: `- **Before:** ...` and `- **After:** ...` showing the failure without
  the fix and passing outcome on head.
- Performance: workload, network or hardware, and isolated Before vs. After numbers,
  with the change stated beside them (`2.6x faster`, `41% less time`, `88 ms sooner`)
  so the reader does not do the math.
- Workflow, Docker, script, or DB upgrade: how it ran (local `docker build`/`docker run`,
  dry-run, `dev` dispatch, or an upgrade and fresh-sync check); name the first
  live trigger if unrunnable on PRs.
- Visual (`book/`, dashboard, TUI): screenshot plus a one-sentence caption.
- `- **Not tested:** <what and why>` only when a reviewer might assume coverage.

Skip `cargo fmt`, `clippy`, lint results, and routine CI suite runs.
-->

## Merge Danger

<!--
Evaluate AT MERGE TIME in plain English (`main` redeploys the stage nodes and
updates `zebra.zfnd.org`; `next` redeploys the next nodes and updates `/next`;
for stacked branches, evaluate landing on the target trunk). Say "stage nodes",
"next nodes' disks", or "production nodes" instead of cloud resource names:
- **Door:** write bare lowercase `two-way` or `one-way` alone on the line
  (parsed by automation, no trailing period):
  - `two-way`: reverting the PR (plus ordinary CD redeploy) leaves nothing behind.
  - `one-way`: merging mutates state or artifacts outside git that revert does
    not undo (database format upgrades on stage or next nodes' disks, deleted
    or renamed infrastructure, Release PR publishes, or secrets, permissions, or
    required checks).
- Add 1–2 plain sentences below Door only when `one-way` (what remains and how
  to recover), when merging immediately exposes live `main` assets (such as
  `curl` scripts), or for non-obvious rollout constraints.
- If a later release creates a contract or rolls to production (consensus, peer
  protocol, crate API breaking `!` or new `pub` items, RPC, config, CLI,
  metrics, or release-triggered production deploys), add a line:
  `**After release:** <plain description of the release boundary and who is affected>`
- **Blast radius:** affected feature, callers, or environment in plain words
  (plus 1 sentence only for a non-obvious security or performance tradeoff).
-->

**Door:**

**Blast radius:**

## AI Disclosure

<!-- One sentence naming the tool and what it did, or "No AI tools." -->
