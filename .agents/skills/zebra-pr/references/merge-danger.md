# Merge Danger Reference

`Merge Danger` separates what happens **at merge time** (`**Door:**`) from any compatibility contract or production rollout that happens at a **later release** (`**After release:**`). Write every line in plain, natural English — avoid cloud resource names (`zebrad-cache-next-*`, `MIGs`, `zfnd-prod-zebra`), slash-packed noun piles, and dense parenthetical lists.

## Template Shape

```markdown
## Merge Danger

**Door:** two-way | one-way

<Optional 1–2 plain sentences: required when `one-way` (what remains and how to recover), when merging immediately exposes live `main` scripts or docs, or for non-obvious rollout constraints.>

**After release:** <Optional: delete unless changing consensus, peer protocol, crate API (breaking `!` or new `pub` items), RPC, config, CLI, metrics, or release-triggered production deploys; state in plain English which release locks it in and who is affected.>

**Blast radius:** <Affected feature, callers, or environment in plain words, plus 1 sentence only for a non-obvious security or performance tradeoff.>
```

## Merge-Time Door Values

Write `**Door:**` with exactly one bare lowercase value alone on its line and no trailing period (`^\*\*Door:\*\* (two-way|one-way)$`):

- **`two-way`:** Merging a `git revert` (plus ordinary CD redeploy) leaves nothing from this PR behind. Routine rolling container redeploys on `stage` or `next` nodes are `two-way`.
- **`one-way`:** Merging mutates state or artifacts outside git that a revert commit cannot undo on its own. `one-way` tracks _deterministic_ merge-time external mutations, not hypothetical runtime bugs (put failure modes in `**Blast radius:**`).

Never write `"two-way until the next release"` or add inline prose on the `**Door:**` line.

## Zebra Merge-Time Trigger Lookup

Per `book/src/dev/continuous-delivery.md`, `book/src/dev/next-branch.md`, `.github/workflows/zfnd-deploy-nodes-gcp.yml`, `.github/workflows/book.yml`, and `.github/workflows/book-next.yml`:

| Base branch | Changed paths or trigger | Immediate effect on merge |
|---|---|---|
| `main` | `**/*.rs` (including Rust tests), `**/*.txt`, `**/Cargo.toml`, `**/Cargo.lock`, `.cargo/config.toml`, `**/clippy.toml`, `docker/**`, `.dockerignore`, or GCP deploy/build workflows | Redeploys the stage nodes (keeping their persistent disks). |
| `next` | Same paths as above | Redeploys the next nodes (keeping their persistent disks). |
| `main` | Any push (`book.yml` has no push path filter) | Publishes the book at `zebra.zfnd.org`. |
| `next` | `book/**`, `README.md`, or `CONTRIBUTING.md` (`book-next.yml`) | Builds and publishes the preview book at `zebra.zfnd.org/next/`. |
| `main` | Files users fetch directly from `main` (such as installer scripts) | Live to external users immediately on merge. |
| Feature stack branch (`gh stack` or stacked base branch) | Any | Nothing deploys until the stack lands on `main` or `next`; evaluate `Door` for landing on its target trunk (`main` or `next`). |

Check each workflow's `on.push.paths` filter rather than assuming a PR category skips deployment — for example, Rust test-only changes match `**/*.rs` in `zfnd-deploy-nodes-gcp.yml` and trigger a node rollout, whereas `.changes/` or non-deploy `.github/` edits trigger no node rollout.

What counts as **`one-way` at merge time** in Zebra:

- Database format upgrades (`DATABASE_FORMAT_*` or on-disk storage changes) when merging to `next` or `main`, because the `next` and `stage` nodes auto-upgrade their persistent disks in place and a revert never downgrades a disk.
- Release PR merges on `main` (`release-plz` or release automation) that publish crates, tags, GitHub Releases, Docker images, or deploy production nodes.
- Destructive infrastructure changes (deleting or renaming disks, node groups, snapshots, or reserved IPs) and merge-applied secrets, permissions, or required check changes.

## Canonical `After release:` Boundaries

Include `**After release:**` only when the PR changes a public, protocol, or production-deployment contract. Explain in plain English **which** release locks it in and who is affected:

- **Crate public API (breaking `!` or new `pub` items):** The next `crates.io` release of `<crate>` from `main` (`next` pre-releases do not publish crates).
- **`zebrad` RPC, CLI, `zebrad.toml`, metrics:** The next stable `zebrad` release from `main` (or the next release candidate if production operators rely on it).
- **Consensus or peer protocol:** Pre-releases from `next` and release candidates or stable releases from `main`.
- **Release-triggered production deployments:** Release candidates and stable releases from `main` rolling out to production nodes.

## Seven Worked Examples

### (a) Pure internal Rust bug fix (for example, mempool or inbound request handling)

```markdown
**Door:** two-way

**Blast radius:** inbound peer request tracking.
```

### (b) Breaking `zebra-state` crate API (`!`) merged to `next`

```markdown
**Door:** two-way

**After release:** The next `zebra-state` release to `crates.io` from `main` changes `Request`, so downstream crates matching on it (`zaino`, `zallet`) must update.

**Blast radius:** `zebra-state` request callers.
```

### (c) Additive RPC field or `zebrad.toml` config option merged to `main`

```markdown
**Door:** two-way

If documented in `book/`, mark the release version so current nodes do not reject the new setting.

**After release:** The next stable `zebrad` release locks in the field under the deprecation policy.

**Blast radius:** `getblockchaininfo` RPC callers and node startup configuration.
```

### (d) State database format upgrade (`29.0.0` to `29.1.0`) merged to `next`

```markdown
**Door:** one-way

Merging to `next` upgrades the `next` nodes' disks to 29.1.0 in place. A revert does not downgrade those disks, so recovery requires restoring from snapshots or resyncing if 29.0.0 cannot open them.

**After release:** Pre-releases from `next` upgrade early-tester disks, promotion to `main` upgrades `stage` disks, and `main` releases upgrade production and operator nodes.

**Blast radius:** finalized state on disk and startup upgrades.
```

### (e) Cloud deploy workflow or container startup change (`#12445`)

```markdown
**Door:** two-way

Merging rolls the new container startup config out to the stage or `next` nodes while keeping their disks intact. Reverting triggers a rolling redeploy back to the previous startup setup. (Mark `one-way` if the change deletes or renames disks, node groups, or static IPs.)

**After release:** Release candidates and stable releases from `main` roll this startup change to production nodes.

**Blast radius:** deployed node container startup and health checks.
```

### (f) Book installer script fetched directly from `main` (`#11869`)

```markdown
**Door:** two-way

Changes to scripts referenced by `curl` commands in `book/` go live to users immediately on merge to `main`, with no release involved; reverting restores the script for new runs. (Mark `one-way` if the script performs destructive changes on the user's host.)

**Blast radius:** users installing Zebra from the book instructions.
```

### (g) `chore(release): set zebrad version` on `next` (`#12519`)

```markdown
**Door:** two-way

This only updates the version manifest and lockfile on `next`. Running `gh release create --prerelease` afterward is the separate one-way step that publishes binaries and images.

**Blast radius:** `zebrad --version` on `next` and pre-release preparation.
```
