# Merge Danger Reference

`Merge Danger` separates what happens **at merge time** (`**Door:**`) from any compatibility contract that only locks in at a **later release** (`**After release:**`).

## Template Shape

```markdown
## Merge Danger

**Door:** two-way | one-way

<Optional 1–2 sentences: required for `one-way` (what remains and how to recover), or for `two-way` when merging immediately exposes live `main` scripts/docs or non-obvious rollout constraints.>

**After release:** <Optional: delete unless changing consensus, P2P wire, crate API (`!`), RPC, config, CLI, or metrics; name the exact release boundary and callers.>

**Blast radius:** <Affected runtime surface, callers, or environment in a few words, plus 1 sentence only for a non-obvious security or performance tradeoff.>
```

## Merge-Time Door Values

Write `**Door:**` with exactly one bare lowercase value alone on its line and no trailing period (`^\*\*Door:\*\* (two-way|one-way)$`):

- **`two-way`:** Merging a `git revert` (plus ordinary CD redeploy) leaves nothing from this PR behind. Routine rolling container redeploys on `stage` or `next` are `two-way`.
- **`one-way`:** Merging mutates state or artifacts outside git that a revert commit cannot undo on its own.

Never write `"two-way until the next release"` or add inline prose on the `**Door:**` line.

## Zebra Merge-Time Trigger Lookup

Per `book/src/dev/continuous-delivery.md` and `book/src/dev/next-branch.md`:

| Base branch | Changed paths | Immediate effect on merge |
|---|---|---|
| `main` | Rust, `Cargo.toml`, `Cargo.lock`, `docker/**`, or deploy workflows | Rolls the 6 `stage` MIGs (persistent disks `zebrad-cache-main-*`). |
| `next` | Rust, `Cargo.toml`, `Cargo.lock`, `docker/**`, or deploy workflows | Rolls the 6 `next` MIGs (persistent disks `zebrad-cache-next-*`). |
| `main` or `next` | `book/**` | Publishes `zebra.zfnd.org` (`main`) or `zebra.zfnd.org/next/` (`next`). |
| `main` | Files users fetch directly from `main` (such as installer scripts) | Live to external users immediately on merge. |
| Feature stack branch | Any | Nothing deploys until the stack lands on `main` or `next`, so classify `Door` for landing on its target trunk (`main` or `next`). |
| Any | Tests only, `.changes/`, or internal docs | Nothing deploys. |

What counts as **`one-way` at merge time** in Zebra:

- State-DB format upgrades (`DATABASE_FORMAT_*` or on-disk column family changes) when merging to `next` or `main`, because `next` and `stage` nodes auto-upgrade persistent `zebrad-cache-*` disks in place and a revert never downgrades a disk.
- Release PR merges on `main` (`release-plz` / release automation) that publish crates, tags, GitHub Releases, Docker images, or deploy `prod`.
- Destructive infrastructure changes (deleting or renaming GCP disks, MIGs, snapshots, or reserved IP `instance-configs`) and merge-applied secrets, permissions, or required check changes.

## Canonical `After release:` Boundaries

Include `**After release:**` only when the PR changes a public or protocol contract, naming **which** Zebra release locks it in and who is affected:

- **Crate public API (`!`):** `` `<crate>` publish to `crates.io` via `main` Release PR `` (`next` pre-releases never publish crates).
- **`zebrad` RPC, CLI, `zebrad.toml`, metrics:** `` `main` stable `zebrad` release `` (or `main` `-rc` if production operators rely on it).
- **Consensus or P2P wire protocol:** `` `next` pre-release (`edge`) and `main` `-rc` / stable `zebrad` releases ``.

## Seven Worked Examples

### (a) Pure internal Rust bug fix (e.g., mempool or inbound request handling)

```markdown
**Door:** two-way

**Blast radius:** inbound peer request tracking.
```

### (b) Breaking `zebra-state` crate API (`!`) merged to `next`

```markdown
**Door:** two-way

**After release:** `zebra-state` major publish on `crates.io` via `main` Release PR; downstream crates (`zaino`, `zallet`) matching on `Request` must update.

**Blast radius:** `StateService` and `ReadStateService` callers.
```

### (c) Additive RPC field or `zebrad.toml` config option merged to `main`

```markdown
**Door:** two-way

If documented in `book/`, note the target version so current `zebrad` releases do not hit `deny_unknown_fields`.

**After release:** `main` stable `zebrad` release; removing or changing the field/key after release breaks callers under deprecation policy.

**Blast radius:** `getblockchaininfo` RPC callers / `zebrad.toml` parsing on startup.
```

### (d) State-DB format upgrade (`29.0.0 -> 29.1.0`) merged to `next`

```markdown
**Door:** one-way

Merging to `next` rolls the 6 `zebrad-next-*` MIGs and upgrades persistent `zebrad-cache-next-*` disks in place (a revert does not downgrade disks; recovery requires restoring pre-upgrade disks or resyncing if the prior minor cannot read the state).

**After release:** `next` pre-release upgrades `edge` disks; `main` promotion upgrades `stage`; `main` `-rc` / stable upgrades `prod` and operator nodes.

**Blast radius:** finalized RocksDB state on disk and startup upgrade path.
```

### (e) GCP deploy workflow or container startup change (`#12445`)

```markdown
**Door:** two-way

Merging immediately rolls new instance templates on `stage` (`main`) or `next` MIGs with persistent disks intact; a revert triggers a rolling redeploy back to the prior startup template. (Classify as `one-way` if the change deletes or renames disks, MIGs, or static IPs.)

**After release:** `main` `-rc` and stable releases roll the startup template to `zfnd-prod-zebra`.

**Blast radius:** GCP node container startup and health checks.
```

### (f) Book installer script fetched directly from `main` (`#11869`)

```markdown
**Door:** two-way

Changes to `scripts/` referenced by `curl` commands in `book/` go live to users immediately on merge to `main`, with no release involved; reverting restores the script for new runs. (Classify as `one-way` if the script performs destructive host mutations.)

**Blast radius:** users installing Zebra from the `main` book command.
```

### (g) `chore(release): set zebrad version` on `next` (`#12519`)

```markdown
**Door:** two-way

Updates only `zebrad/Cargo.toml` and `Cargo.lock` on `next`; running `gh release create --prerelease` afterward is the separate one-way publish step.

**Blast radius:** `zebrad --version` on `next` and pre-release preparation.
```
