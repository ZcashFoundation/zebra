# Zebra fuzz harnesses

Coverage-guided (libFuzzer) fuzz targets for Zebra's untrusted-input surfaces:
the P2P wire protocol, block and transaction deserialization, script
verification, the RPC dispatch layer, and the NU6.3 ("Ironwood") v6 transaction
format.

The targets are built with [`cargo-fuzz`] and are intended to be run
continuously by [OSS-Fuzz]. They can also be run locally against a single
target; see [Running locally](#running-locally).

[`cargo-fuzz`]: https://github.com/rust-fuzz/cargo-fuzz
[OSS-Fuzz]: https://github.com/google/oss-fuzz

## Layout

```
zebra-fuzz/
└── fuzz/                    # cargo-fuzz crate, a member of Zebra's workspace
    ├── Cargo.toml
    ├── fuzz_targets/        # 19 targets, one file each
    ├── dicts/               # libFuzzer dictionaries, named <target>.dict
    ├── src/                 # oracles shared by targets, with unit tests
    ├── seed_gen.rs          # helper binary, not a fuzz target
    ├── nu8_seed_gen.rs      # helper binary, not a fuzz target
    └── corpus/              # runtime corpus, git-ignored
```

Two properties of this layout are deliberate:

- **`fuzz/` is nested one level below `zebra-fuzz/`.** `cargo-fuzz` expects the
  harness crate at `<crate>/fuzz`, and the targets reach the node crates through
  relative paths (`../../zebra-chain`, …). Flattening the directory breaks those
  paths.
- **`fuzz/Cargo.toml` belongs to the root workspace.** Existing workspace
  compilation, Clippy, formatting, dependency checks, and the per-crate CI
  matrix include it. These are ordinary stable-Rust builds, not fuzzing runs.
  Fuzzer binaries set `test = false` so ordinary test discovery does not run
  them as libtest binaries. The root `default-members` list excludes this
  package, keeping it out of ordinary root `cargo build` and `cargo test`;
  use `--workspace` or `-p zebra-fuzz-targets` to select it explicitly.

Fuzz builds inherit the root release profile (`panic = "abort"`, `lto = "thin"`,
`debug = "line-tables-only"`), unless overridden by the build tooling. This is
intentional; compared with the former standalone profile, it can change build
time and the debug information available in crash stack traces.

## The `fuzzing` feature

Seven of the targets need three modules that are private in normal builds. Rather
than making them public unconditionally, `zebra-network` and `zebra-consensus`
each declare a `fuzzing` feature that changes only the visibility of modules:

| Crate | Module | Used by |
| --- | --- | --- |
| `zebra-network` | `protocol` | `p2p_message_parse`, `p2p_deep_fuzz`, `addr_message_fuzz` |
| `zebra-consensus` | `block` | `equihash_fuzz`, `block_deserialize`, `block_deep_fuzz` |
| `zebra-consensus` | `transaction::epoch` | `nu8_freeze_and_rules_fuzz` |

The feature is **off by default** on the node crates and activates no
dependencies. Building the fuzz package enables it, including in a whole
workspace build. Default root builds exclude the fuzz package. Build the
production node with `cargo build -p zebrad` (and `--release` for release mode)
to explicitly select only the node and its dependencies.
The remaining twelve targets use public APIs only.

`fuzzing` is a test-only feature in the same category as `proptest-impl`: it is
not part of the crates' stability surface, and the items it exposes carry no
semver guarantee.

## Targets

| Target | Surface |
| --- | --- |
| `p2p_message_parse` | P2P codec framing: round-trip byte equality, size limits, protocol version range, command-name UTF-8 |
| `p2p_deep_fuzz` | P2P codec multi-message extraction, then per-variant body invariants; re-encode is compared against the attacker-supplied byte range |
| `addr_message_fuzz` | `addr` / `addrv2` application-layer invariants, complementing the framing-only target above |
| `block_deserialize` | `Block` deserialization plus six structural invariants |
| `block_parallel_decode` | The parallel block decoder against the serial one: the same block or error, and the same consumed bytes |
| `block_deep_fuzz` | Block consensus checks swept across mainnet network-upgrade activation heights |
| `equihash_fuzz` | `Solution::check()` and the `equihash_solution_is_valid` consensus wrapper — the PoW verifier every inbound header passes through |
| `script_verify_fuzz` | `CachedFfiTransaction::is_valid` and sigop counting, where transparent scripts reach the Rust script interpreter |
| `address_fuzz` | Transparent and shielded address decoding, cross-checked between three parsers |
| `nu8_pq_address_fuzz` | ZIP 273 post-quantum lookup strings, cross-checked between Zebra's decoder and `zcash_address` in both directions, plus canonical form, case, network and lock round trips |
| `nu8_pq_spend_fuzz` | ZIP 273 / ZIP 274 post-quantum spends: arbitrary unlock scripts and locks through `authenticate_pq_input`, `mempool_standard_pq_inputs` and `is_valid_pq`, and a tamper check that changes one committed field of a Bonsai-signed spend |
| `note_commitment_tree_fuzz` | Append/root/read op sequences against the Sprout, Sapling and Orchard note-commitment trees in parallel |
| `rpc_handler_fuzz` | `RpcImpl` trait dispatch with always-fail Tower mocks, exercising each method's pre-service input parsing |
| `jsonrpsee_envelope_fuzz` | Raw JSON-RPC envelope deserialization via `RpcModule::raw_json_request` |
| `v6_transaction_fuzz` | NU6.3 v6 transaction wire decode ↔ encode round-trip |
| `v6_transaction_semantic_fuzz` | The parsed v6 transaction driven through accessors and consensus structure checks |
| `v7_transaction_fuzz` | ZIP 248 (V7): Zebra's V7 framer against `zcash_primitives`' parser, parse-time checks against the V7 consensus rules, round-trip canonicality, and the `SigHasher` position mapping. Digests come from `zcash_primitives` itself, so this target can't detect a disagreement with another ZIP 248 implementation |
| `nu8_freeze_and_rules_fuzz` | Shielded pool freezes (#12826): with fuzzed freeze heights, nothing that the block verifier's mempool reuse skips may change inside a `VerificationRulesEpoch`; a freeze rejects transactions that use its pool; ZIP 219 is inactive before NU8; the V7 transparent delta check; ZIP 317 fee consistency |
| `ironwood_value_balance_codec_fuzz` | `ValueBalance` on-disk state record codec, which grew a 48-byte form under NU6.3 |

Only panics, aborts, and broken invariants are bugs. Parser errors on malformed
input are expected and are not failures.

### Known limitation: P2P frame size

`p2p_message_parse` and `addr_message_fuzz` build their codecs with
`Codec::builder()`, which starts at `MAX_HANDSHAKE_BODY_LEN` (1 KiB) — the
pre-handshake limit. Zebra raises a codec to `MAX_PROTOCOL_MESSAGE_LEN` (2 MiB)
only after a peer handshake completes. These two targets exercise only the
pre-handshake framing rules; a frame declaring a longer body is rejected at the
header before its body is ever parsed.

`p2p_deep_fuzz` fuzzes both codec states rather than swapping one for the
other, since the 1 KiB check is itself a rule worth testing: one framed-body
path models the pre-handshake codec and truncates to `MAX_HANDSHAKE_BODY_LEN`,
a second models the post-handshake codec (`reconfigure_full_body_len()`) and
truncates only to `MAX_PROTOCOL_MESSAGE_LEN`. The multi-message decode loop
that reads raw fuzzer bytes directly is still pre-handshake-capped, since it
needs a correct checksum baked into the input to get past framing at all,
corpus-seeded inputs aside.

Extending `p2p_message_parse` and `addr_message_fuzz` the same way is left as
follow-up work.

## Seed corpora

Each target has a seed corpus, which libFuzzer takes as its starting corpus.
Without one, a run spends its first weeks rediscovering the input format instead
of exercising the code under test.

The archives live in
[`ZcashFoundation/zebra-fuzz-corpora`](https://github.com/ZcashFoundation/zebra-fuzz-corpora),
one `seeds/<target>_seed_corpus.zip` per target, and not in this repository:
they are binaries, and binaries committed here would stay in Zebra's git history
permanently. That repository carries `SHA256SUMS` and a `verify.sh` for checking
an archive against it. The OSS-Fuzz Dockerfile clones it, and `build.sh` takes
the seeds from that clone.

The archives are minimised with `cargo fuzz cmin`, which is libFuzzer's
`-merge=1`: it keeps an input only when that input contributes a coverage
feature the ones before it did not, so the result is a reduced subset that
retains every coverage feature of what went in. It is not necessarily the
smallest such subset — the pass is greedy and order-dependent — but no coverage
is lost by construction. The inputs are derived from public chain data.

`corpus/` is git-ignored: it is the evolving corpus `cargo fuzz run` writes at
runtime, kept separate from the fixed starting point the archives provide.

To run a target against its seed corpus:

```sh
git clone --depth 1 https://github.com/ZcashFoundation/zebra-fuzz-corpora \
      /tmp/zebra-fuzz-corpora
mkdir -p zebra-fuzz/fuzz/corpus/<target>
unzip -o /tmp/zebra-fuzz-corpora/seeds/<target>_seed_corpus.zip \
      -d zebra-fuzz/fuzz/corpus/<target>
cargo +nightly fuzz run --fuzz-dir zebra-fuzz/fuzz <target>
```

## Running locally

`cargo-fuzz` requires a nightly toolchain for `-Z sanitizer`:

```sh
cargo install cargo-fuzz
cargo +nightly fuzz build --fuzz-dir zebra-fuzz/fuzz
cargo +nightly fuzz run --fuzz-dir zebra-fuzz/fuzz <target>
```

`cargo fuzz` writes its evolving corpus to `zebra-fuzz/fuzz/corpus/<target>/`,
which is git-ignored.

Two things to expect on a first run: `cargo fuzz` rebuilds the dependency tree
under nightly with sanitizer instrumentation, which takes a while and produces a
large `target/` directory; and `cargo fuzz run` then fuzzes indefinitely. Append
`-- -runs=1000` to exercise the seeds once and exit, which is enough to check
that a target builds and runs.

The OSS-Fuzz build script lives in the
[oss-fuzz repository](https://github.com/google/oss-fuzz), not here. It clones
Zebra and runs `cargo fuzz build` against this directory. Unless overridden
with `CARGO_TARGET_DIR`, build artifacts now use the root workspace's `target/`
directory, not `zebra-fuzz/fuzz/target/`.

## Dependencies and `Cargo.lock`

The fuzz package uses the repository-root `Cargo.lock` and inherits shared
external dependencies through `workspace = true`. There is no separate fuzz
lockfile to update. Fuzz-only dependencies such as `libfuzzer-sys` remain local
to the fuzz manifest.

When triaging a crash, preserve the source revision, root lockfile, toolchain,
and fuzz build flags used by the failing build. A shared lockfile does not make
an instrumented nightly fuzz build identical to a production build.

For a compile-only check without running fuzzers:

```sh
cargo check --locked -p zebra-fuzz-targets --all-targets
```

## Adding a target

1. Add `fuzz_targets/<name>.rs` and a `[[bin]]` entry in `fuzz/Cargo.toml`.
2. If the target needs a dictionary, add `dicts/<name>.dict`. The name must
   match the target exactly — the OSS-Fuzz build script looks it up by name and
   silently ships nothing if it does not match. This is why the transaction
   token dictionary appears four times under four target names rather than once
   under a shared name.
3. Prefer public APIs. The `fuzzing` feature exists only for the modules
   listed above; widening it is a change to Zebra's API surface and should be
   discussed first.

## Generating V6 seeds

Run `cargo run --manifest-path zebra-fuzz/fuzz/Cargo.toml --bin generate_v6_seeds -- <output_dir>`
from the repository root with a fresh output directory. The generator reports
written and skipped candidates and exits unsuccessfully if any candidate is
skipped. On failure, discard the partial output and fix the rejected candidates
before publishing the corpus.

## Generating NU8 seeds

Run `cargo run --manifest-path zebra-fuzz/fuzz/Cargo.toml --bin generate_nu8_seeds -- <output_dir>`
from the repository root with a fresh output directory. It writes each NU8
target's seeds to `<output_dir>/<target>/`. The seeds are deterministic, so two
runs write identical files, and every V7 seed must pass the `v7_transaction_fuzz`
oracle before it is written. The generator exits unsuccessfully if any candidate
is skipped; discard the partial output in that case.

## Oracles with unit tests

Newer targets keep their checks in `fuzz/src/`, a library that the fuzz
binaries share, so that the checks have unit tests:
`cargo test -p zebra-fuzz-targets --lib`.
