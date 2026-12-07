# Visuals and Citations Playbook

Prefer a visual (compact plain-domain `diff`, Mermaid diagram, shallow tree, or Markdown table) whenever it helps a reviewer visualize the change. Fenced visuals and Markdown tables do not count toward the prose word budget, so never drop a helpful diagram or table to save words — only trim or omit a visual or table if it is excessive enough to make the PR harder to understand, or on trivial/mechanical diffs (renames, version bumps, prose-only docs) where a visual adds noise. Never paste raw git hunks into the PR body.

## Visual Decision Matrix

| Change type | Best visual | Bounds and formatting |
|---|---|---|
| Control flow, validation bounds, admission order, or workflow condition change | Compressed pseudocode `diff` (default for Rust logic) | 4–12 lines using plain domain labels (such as `block verifier`, `batch UTXO lookup`); strip Rust signatures, internal module paths, `Arc`, and `.await?`, showing `- old rule` vs `+ new rule`. |
| User-visible RPC JSON, `zebrad.toml`, or CLI behavior change | Output or config `diff` | Trim to the changed fields or flags users actually observe. |
| Async actor, Tower service, P2P, or RPC-to-state message ordering or cancellation | Mermaid `sequenceDiagram` | At most 5 participants and 12 arrows with plain domain names covering only the affected interaction window. |
| Lifecycle or FSM with 3+ states (peer connection, sync phase, DB upgrade stages) | Mermaid `stateDiagram-v2` | At most 8 states with plain domain labels; use a `diff` block instead when only one transition changes. |
| Multi-branch verification pipeline or CI job graph | Mermaid `flowchart LR` or `TD` | At most 10 nodes with plain domain labels; quote labels containing `()`, `[]`, or `:`; avoid HTML tags. |
| Crate or module split, file move, or synchronous call order | Shallow file or call tree (`diff` or `text`) | At most 12 lines with 3–6 word ownership comments on new or moved entries. |
| Comparing options, versions, column families, or Before vs. After benchmark workloads | Markdown table | Keep it scannable (avoid excessive tables that obscure the takeaway); contrast a single scalar pair in one sentence when a table adds no clarity. |
| Grafana dashboard, `book/` rendering, or `zebra-tui` appearance | Screenshot (or Before/After table) | Pair with one sentence stating what visual delta to inspect. |

### Placement and Standalone Prose

- Place each visual directly beside the sentence it supports and delete the prose that narrated those same steps or branches.
- One visual per concern is enough (for example, a control-flow `diff` in `Summary` plus a benchmark table in `Evidence` is fine when each serves a distinct concern).
- For all Mermaid diagrams (`sequenceDiagram`, `stateDiagram-v2`, `flowchart`), quote labels containing `()`, `[]`, or `:`, avoid HTML tags, and avoid unescaped semicolons.
- Because Mermaid diagrams do not render in email notifications or `gh pr view`, the adjacent sentence must still state the core takeaway on its own.

## Citation and Reference Rules

1. **Stable specs inline without URLs.** Cite `Zcash Protocol Spec §...`, `ZIP ...`, `BIP ...`, `RFC ...`, and `RUSTSEC-...` inline by exact section where the body relies on them. Explicitly distinguish consensus mandates, `zcashd` compatibility behavior, and Zebra local policy.
2. **Compact `Sources:` footer only when needed.** Add a `Sources:` line or list (at most 5 entries) at the end of `## Summary` only when the change depends on external code (`zcashd`, `librustzcash`, `zaino`, `zallet`, `rocksdb`), moving draft ZIP PRs, vendor or tool changelogs, or conflicting documentation.
3. **Pin external code to immutable commit SHAs.** Use 40-character commit SHA permalinks with `#Lstart-Lend` line ranges for pinned external code rather than mutable `main` or `master` links; moving draft PRs (such as `zcash/zips#1344`, which rebase and force-push) may use `owner/repo#N` shorthand. When two sources disagree, link both and state which one Zebra follows.
4. **Verify and keep public.** Open every external URL before publishing, omit `"checked on <date>"` notes (the PR timestamp dates the citation), and cite only sources every reader can access. Omit `Sources:` on routine internal PRs.
5. **Keep internal code details in Files changed.** Avoid naming repo file paths, internal structs, or helper functions in PR prose unless callers or operators interact with them directly; when a repo path or public symbol _is_ needed, write it in backticks (never as a GitHub URL), and use `#123` or short commit SHAs for same-repo history.
