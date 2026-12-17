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

Include the fragment when you first open the PR that introduces a user-visible change. In a stack, put it in the PR that changes the behavior. Update it as the PR evolves. Never edit generated changelogs or release notes by hand.

- Use [Changie](https://changie.dev) once per distinct change since the last release. Use `changie new -j zebrad -k Fixed -b '...'` for operators or `changie new -j zebra-chain -j zebra-state -k breaking -b '...'` for library users. Skip internal changes and fixes for unreleased bugs.
- Choose `breaking`, `Added`, `Changed`, `Deprecated`, `Removed`, `Fixed`, or `Security`. Reserve `network-upgrade` for a `zebrad` activation. Start `body` with a verb and describe the observable change in one short entry.
- For `zebrad`, check whether existing setups can start, keep serving clients, and recover. Can the operator replace the binary or Docker image and restart? Answer for the affected setup, even for a fix. Keep Changie's `time` and add `custom` alongside `body` in the same file under `.changes/unreleased/`.

```yaml
project: zebrad
kind: breaking
body: Rejected Sapling-only mining addresses at startup on networks with NU8.
custom:
  Area: mining
  Setup: Miners with Sapling-only payout addresses
  Impact: before
  Action: >-
    If you mine with a Sapling-only address, set `mining.miner_address` to a
    transparent address or a Unified Address with an Orchard receiver before restarting.
```

- Use `before` for a required setup or recovery step and `integration` when Zebra can restart but a client needs an update. Name the affected `Setup`. Write `Action` as a standalone instruction with the timing and any recovery link.
- Use `Impact: none` only when you verified this change needs no setup, state, or client changes. Omit unknown fields. Routine fragments still work without `custom`. Omit operator fields on crate entries.
- Use `Notice` for a shared deadline, `Upgrade` for instructions that name the starting version, and `Highlight` for a short operator benefit. Leave out `Setup` and `Action` for shared advice.
- Stable notes include each release candidate’s warnings and upgrade steps. Use `CandidateNotice` for advice that applies only to that candidate. The workflow adds each release’s Mainnet support cutoff from `EOS_HEIGHT` automatically.

Preview with `python3 .github/scripts/render-release-notes.py 8.1.0` using the intended version. Changie checks that the fragments batch. Check the restart answer and instructions against the change. See [Upgrade instructions](book/src/dev/changelog-guidelines.md#upgrade-instructions) for area names and examples.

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
