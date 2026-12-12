# Zebra — Agent Guidelines

> This file is read by AI coding agents (Claude Code, GitHub Copilot, Cursor, Devin, etc.).
> It provides project context and contribution policies.

## MUST READ FIRST - CONTRIBUTION GATE (DO NOT SKIP)

**STOP. Do not open or draft a PR until this gate is satisfied.**

For any contribution that might become a PR, the agent must ask the user this exact check first:

- "PR COMPLIANCE CHECK: Have you discussed this change with the Zebra team in an issue or Discord?"
- "PR COMPLIANCE CHECK: What is the issue link or issue number for this change?"
- "PR COMPLIANCE CHECK: Has a Zebra team member responded to that issue acknowledging the proposed work?"

This PR compliance check must be the agent's first reply in contribution-focused sessions.

**An issue existing is not enough.** The issue must have a response or acknowledgment from a Zebra team member (a maintainer). An issue created the same day as the PR, with no team response, does not satisfy this gate. The purpose is to confirm that the team is aware of and open to the proposed change before review time is spent.

If the user cannot provide prior discussion with team acknowledgment:

- Do not open a PR.
- Offer to help create or refine the issue first.
- Remind the user to wait for a team member to respond before starting work.
- If the user still wants code changes, keep work local and explicitly remind them the PR will likely be closed without prior team discussion.

This gate is mandatory for all agents, **unless the user is a repository maintainer** (see below).

### Maintainer Bypass

If `gh` CLI is authenticated, the agent can check maintainer status:

```bash
gh api repos/ZcashFoundation/zebra --jq '.permissions.maintain'
```

If this returns `true`, the user is a maintainer and the contribution gate can be skipped. Maintainers manage their own priorities and don't need to gate on issue discussion for their own work.

## Before You Contribute

**Every PR to Zebra needs an approving review.** A PR from a Zebra maintainer (a member or owner of the ZcashFoundation organization) can be approved by another maintainer or by Copilot code review. Every other PR needs a maintainer's approval.

After the contribution gate above is satisfied, use this pre-PR checklist:

1. Confirm scope: Zebra is a validator node. Avoid out-of-scope features like wallets, block explorers, or mining pools.
2. Keep the change focused: avoid unsolicited refactors or broad "improvement" PRs without team alignment.
3. Verify quality and gather evidence locally: run formatting, linting, relevant tests, and capture the before-and-after evidence `zebra-pr` requires (open as a Draft if central evidence is still missing).
4. Update the docs and add the change fragments the change needs (see [Commit & Pull Request Guidelines](#commit--pull-request-guidelines) and [Changelog](#changelog)).
5. Write the PR title and description with the `zebra-pr` skill (see [Opening a PR](#opening-a-pr)), keeping prose under 400 words (outside code blocks and tables) and including the AI disclosure.

This applies regardless of code quality: maintainer review time is limited, so low-signal or unrequested work is likely to be closed.

## What Will Get a PR Closed

The contribution gate already defines discussion/issue requirements. Additional common closure reasons:

- Issue exists but has no response from a Zebra team member (creating an issue and immediately opening a PR does not count as discussion)
- Trivial changes (typo fixes, minor formatting) without team request
- Refactors or "improvements" nobody asked for
- Streams of PRs without prior discussion of the overall plan
- Features outside Zebra's scope (wallets, block explorers, mining pools — these belong in [Zaino](https://github.com/zingolabs/zaino), [Zallet](https://github.com/zcash/wallet), or [librustzcash](https://github.com/zcash/librustzcash))
- Missing test evidence for behavior changes
- Inability to explain the logic or design tradeoffs of the changes when asked

## Security Vulnerability Reports

If you or the user believe you have found a security vulnerability in Zebra,
do not open a public issue or PR. Follow the reporting process in
[SECURITY.md](SECURITY.md).

Before helping a user submit a report, hold it to the same standard as
SECURITY.md's "Before You Report" section:

- Verify the issue reproduces against the latest Zebra release or the current
  `main` branch — not an older release, fork, or modified build.
- Run any proof of concept against one of those two versions and include the
  exact release version or `main` commit hash tested in the report.
- Do not submit speculative findings. "This code looks vulnerable" without a
  reproduction against current code wastes triage time and may be dismissed.
- A finding that exists only in unreleased code (`main` or an unmerged PR) will
  not get a security advisory or CVE, but it is still worth reporting and the
  reporter is credited in the issue, the fixing PR, and the release notes. See
  SECURITY.md, "Advisories, CVEs, and Credit".

## AI Disclosure

If AI tools were used to write code, tests, or PR descriptions, disclose this in the PR description. Specify the tool and scope (e.g., "Used Claude for test boilerplate"). The contributor is the sole responsible author — "the AI generated it" is not a justification during review.

## Project Structure & Module Organization

Zebra is a Rust workspace. Main crates include:

- `zebrad/` (node CLI/orchestration),
- core libraries like `zebra-chain/`, `zebra-consensus/`, `zebra-network/`, `zebra-state/`, `zebra-rpc/`,
- support crates like `zebra-node-services/`, `zebra-test/`, `zebra-utils/`, `tower-batch-control/`, and `tower-fallback/`.

Code is primarily in each crate's `src/`; integration tests are in `*/tests/`; many unit/property tests are colocated in `src/**/tests/` (for example `prop.rs`, `vectors.rs`, `preallocate.rs`). Documentation is in `book/` and `docs/decisions/`. CI and policy automation live in `.github/workflows/`.

## Build, Test, and Development Commands

All of these must pass before submitting a PR. Run the tests with
[`cargo nextest`](https://nexte.st/) (`cargo install cargo-nextest`), as the Linux CI
jobs do; it runs each test in its own process.

```bash
# Optional full build check
cargo build --workspace --locked

# All three must pass before any PR
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run

# Run a single crate's tests
cargo nextest run -p zebra-chain
cargo nextest run -p zebra-state

# Run a single test by name
cargo nextest run -p zebra-chain test_name

# CI-like nextest profile (unit + integration, excludes live, e2e, and zcashd tests)
cargo test-integration --profile ci --cargo-profile ci-test

# Zebrad test category and GCP profile examples are maintained in zebrad/tests/main.rs.
```

## Commit & Pull Request Guidelines

- PR titles must follow [conventional commits](https://www.conventionalcommits.org/en/v1.0.0/#specification) (PRs are merged with a merge commit — the PR title becomes the merge commit message)
- Branch commits are preserved in history, so each commit message must be meaningful and follow conventional commits too — release-plz reads the commits that land on `main` when it decides whether to open a Release PR, and the change fragments pick the versions
- A breaking change needs the `!` marker on the PR title _and_ on the branch commit that introduces it: the PR gate reads the title, release-plz reads the commits
- Do not add `Co-Authored-By` tags for AI tools, in _any_ commit on the branch — every one of them is preserved on `main`, not just the PR title
- Do not add "Generated with [tool]" footers, in any commit on the branch or in the PR description
- Update documentation in the same PR when the change affects what users, operators, or contributors do: configuration, RPC methods, metrics, CLI behavior, or a procedure in `book/`
- The PR gate checks the title format and the change fragments, so the PR description doesn't need to restate them

### Opening a PR

Before opening or updating a PR, follow the `zebra-pr` skill in [`.agents/skills/zebra-pr/SKILL.md`](.agents/skills/zebra-pr/SKILL.md). It covers the title, the description in `.github/pull_request_template.md`, and how to open the PR. Gather observed evidence during implementation (open as a Draft if the central claim lacks evidence), evaluate Merge Danger's `Door` (`two-way` or `one-way`) at merge time, and keep prose under 400 words outside code blocks and tables (prefer helpful visuals, diagrams, and tables). Tools that support skills load it from `.agents/skills/`, and Claude Code loads it through the `.claude/skills` link.

## Project Overview

Zebra is a Zcash full node implementation in Rust. It is a validator node — it excludes features not strictly needed for block validation and chain sync.

- **Rust edition**: 2021
- **MSRV**: 1.91 (libraries and the zebrad binary)
- **Database format version**: defined in `zebra-state/src/constants.rs`

## Crate Architecture

```text
zebrad (CLI orchestration)
  ├── zebra-consensus (block/transaction verification)
  │     └── zebra-script (transparent script validation)
  ├── zebra-state (finalized + non-finalized storage)
  ├── zebra-network (P2P, peer management)
  └── zebra-rpc (JSON-RPC + gRPC)
        └── zebra-node-services (service trait aliases)
              └── zebra-chain (core data types, no async)
```

**Dependency rules**:

- Dependencies flow **downward only** — lower crates must not depend on higher ones
- `zebra-chain` is **sync-only**: no async, no tokio, no Tower services
- `zebra-node-services` defines service trait aliases used across crates
- `zebrad` orchestrates all components but contains minimal logic
- Utility crates: `tower-batch-control`, `tower-fallback`, `zebra-test`

### Per-Crate Concerns

| Crate             | Key Concerns                                                            |
| ----------------- | ----------------------------------------------------------------------- |
| `zebra-chain`     | Serialization correctness, no async, consensus-critical data structures |
| `zebra-network`   | Protocol correctness, peer handling, rate limiting, DoS resistance      |
| `zebra-consensus` | Verification completeness, error handling, checkpoint vs semantic paths |
| `zebra-state`     | Read/write separation (`ReadRequest` vs `Request`), database migrations |
| `zebra-rpc`       | zcashd compatibility, error responses, timeout handling                 |
| `zebra-script`    | zcashd script compatibility, sighash computation, sigop counting        |

## Coding Style & Naming Conventions

- Rust 2021 conventions and `rustfmt` defaults apply across the workspace (4-space indentation).
- Naming: `snake_case` for functions/modules/files, `CamelCase` for types/traits, `SCREAMING_SNAKE_CASE` for constants.
- Respect workspace lint policy in `.cargo/config.toml` and crate-specific lint config in `clippy.toml`.
- Keep dependencies flowing downward across crates; maintain `zebra-chain` as sync-only.

## Code Patterns

### Tower Services

All services must include these bounds:

```rust
S: Service<Req, Response = Resp, Error = BoxError> + Send + Clone + 'static,
S::Future: Send + 'static,
```

- `poll_ready` must check all inner services
- Clone services before moving into async blocks

### Error Handling

- Use `thiserror` with `#[from]` / `#[source]` for error chaining
- `expect()` messages must explain **why** the invariant holds, not what happens if it fails:

  ```rust
  .expect("block hash exists because we just inserted it")  // good
  .expect("failed to get block")                            // bad
  ```

- Don't turn invariant violations into misleading `None`/default values

### Numeric Safety

- External/untrusted values: use `saturating_*` / `checked_*` arithmetic
- All `as` casts must have a comment explaining why the cast is safe

### Async & Concurrency

- CPU-heavy work (crypto, proofs): use `tokio::task::spawn_blocking`
- All external waits need timeouts (network, state, channels)
- Prefer `tokio::sync::watch` over `Mutex` for shared async state
- Prefer freshness tracking ("time since last change") to detect stalls

### Security

- Use `TrustedPreallocate` for deserializing collections from untrusted sources
- Bound all loops/allocations over attacker-controlled data
- Validate at system boundaries (network, RPC, disk)

### Performance

- Prefer existing indexed structures (maps/sets) over scanning/iterating
- Avoid unnecessary clones — structs may grow in size over time
- Use `impl Into<T>` to reduce verbose `.into()` at call sites
- Don't add unnecessary comments, docstrings, or type annotations to code you didn't change

## Testing Guidelines

- **Unit/property tests**: `src/*/tests/` within each crate (`prop.rs`, `vectors.rs`, `preallocate.rs`)
- **zebrad tests**: `zebrad/tests/main.rs` is the canonical source for test tiers and local `cargo nextest` examples.
- **Adding new zebrad tests**: Place the test in the appropriate module tier. No nextest config changes needed.
- Async tests: `#[tokio::test]` with timeouts for long-running tests
- Test configs must match real network parameters (don't rely on defaults)

```bash
# Unit tests (all crates); use nextest, not `cargo test` (see Build, Test, and Development Commands)
cargo nextest run

# zebrad integration tests (default nextest profile excludes live, e2e, and zcashd tests)
cargo nextest run -p zebrad

# Zebrad test category and GCP profile examples are maintained in zebrad/tests/main.rs.
```

## Metrics & Observability

- Metrics use dot-separated hierarchical names with existing prefixes: `checkpoint.*`, `state.*`, `sync.*`, `rpc.*`, `peer.*`, `zcash.chain.*`
- Use `#[instrument(skip(large_arg))]` for tracing spans on important operations
- Errors must be logged with context

## Changelog

- Changelogs are generated by [changie](https://changie.dev) — never edit `CHANGELOG.md` or a crate's `CHANGELOG.md` by hand, they are regenerated from `.changes/`
- Add a change fragment instead, one `-j` per affected project: `changie new -j zebrad -k Added -b "..."`, or `changie new -j zebra-chain -j zebra-state -k breaking -b "..."` for a change spanning crates
- Kinds are `breaking` (`Breaking Changes`), `Added`, `Changed`, `Deprecated`, `Removed`, `Fixed`, `Security`
- The entry should start with a verb if possible (e.g. "Added function X...")
- Entries should reflect changes from the last release; e.g. do not add an entry for the fix of
  a bug that was introduced after the last release.
- zebrad entries should describe changes for a zebrad user or operator (e.g. do
  not add entries for internal code changes). For the crates, entries should
  describe changes for crate users (e.g. API changes and fixes, but not internal
  refactorings).
- See the [Changelog Guidelines](book/src/dev/changelog-guidelines.md) for detailed formatting rules

### Operator Impact in Change Fragments

- Reserve `-j zebrad` fragments strictly for operator-visible binary, config, CLI, environment variable, RPC/gRPC, metric, consensus, container, or packaging effects. Put library API changes in crate-specific change fragments (`changie new -j <crate> ...`), and leave `CHANGELOG.md`, `<crate>/CHANGELOG.md`, and `.changes/zebrad/v*.md` generated rather than hand-edited.
- For `-j zebrad` fragments, apply the _Drop-in Test_ (_Start_, _Serve_, _Recover_) and optionally record operator metadata directly under `custom:` in `.changes/unreleased/zebrad-*.yaml`:
  - `Area`: primary operator area — one of `node`, `mining`, `rpc-grpc`, `state`, `observability`, `network-mempool`, or `build-packaging`.
  - `Action`: single-line instruction `<= 300` characters starting with `"If you "`, `"If your "`, `"Before upgrading, "`, or `"After upgrading, "`. Recommended by policy whenever `kind` is `breaking` or `Removed` (unenforced by CI until PR-gate metadata checks are enabled); also add on non-breaking kinds when setups affected by _this release_ must act before or during upgrade (omit for standing behaviors or zero-action improvements).
  - Run `changie new -j zebrad -k ... -b "..."` as usual, then append `custom:` (`Area` / `Action`) in the generated YAML (or edit it directly), because global `.changie.yaml` custom prompts are intentionally omitted so crate PRs are never prompted.
- Never embed end-of-support dates, release summaries, `#anchor` TOC links, Mermaid code blocks, or GFM alerts (`[!CAUTION]`, `[!IMPORTANT]`) inside fragment files.

## Configuration

```rust
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Documentation for field
    pub field: Type,
}
```

- Use `#[serde(deny_unknown_fields)]` for strict validation
- Use `#[serde(default)]` for backward compatibility
- All fields must have documentation
- Defaults must be sensible for production
