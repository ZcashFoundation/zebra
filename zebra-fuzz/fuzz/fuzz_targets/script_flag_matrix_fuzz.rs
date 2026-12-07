#![no_main]

//! BIP-66 / BIP-65 / BIP-62 script verification flag matrix fuzz harness.
//!
//! Spec axes:
//!   * BIP-66 — strict DER signature encoding (`StrictEnc` + `LowS`).
//!   * BIP-65 — `OP_CHECKLOCKTIMEVERIFY` (`CHECKLOCKTIMEVERIFY` flag).
//!   * BIP-62 — multiple anti-malleability rules (`NullDummy`,
//!     `SigPushOnly`, `MinimalData`, `CleanStack`).
//!   * Misc   — `P2SH` (BIP-16), `DiscourageUpgradableNOPs`.
//!
//! `zebra_script::CachedFfiTransaction::is_valid` hardcodes the flag
//! set to `P2SH | CHECKLOCKTIMEVERIFY` (plus `SigHashAllOnly` for V7) — that is the production policy
//! — and evaluates scripts with the Rust `zcash_script` interpreter.
//! That interpreter, and zcashd's C++ interpreter in `libzcash_script`,
//! support the full BIP-62/BIP-66 flag bitfield
//! (`zcash_script::interpreter::Flags`) and dispatch on every bit of
//! that field; a bit combination that panics or loops would be a
//! Critical-Core DoS regression on any future Zcash NU that activates
//! the corresponding policy. (NU activations historically *expand* the
//! mandatory flag set — see `zebra-state` / `zebra-consensus` script-
//! flag bumps over time.)
//!
//! This harness goes one layer below `zebra_script::is_valid` and calls
//! both interpreters directly with attacker-controlled `flags` bits.
//! Zebra no longer runs the C++ interpreter in production. Here it is
//! the reference that the Rust interpreter's verdicts and Zebra's sigop
//! counts are compared with. The flag-control surface is reached
//! entirely through public APIs; this target needs no `fuzzing`
//! feature.
//!
//! ───────────────────────────────────────────────────────────────────
//! Input format
//! ───────────────────────────────────────────────────────────────────
//!
//! ```text
//!   [scriptSig_len:u32_le] [scriptSig...]
//!   [scriptPubKey_len:u32_le] [scriptPubKey...]
//!   [hashType:u8] [input_amount:u64_le] [flag_mask:u32_le]
//! ```
//!
//! `flag_mask` is fed into `Flags::from_bits_truncate` so unknown bits
//! are silently dropped — the fuzzer cannot fabricate a bit position
//! that the bitflags struct rejects, which keeps every attempt landing
//! on a *real* dispatch path inside the C interpreter.
//!
//! ───────────────────────────────────────────────────────────────────
//! Oracle
//! ───────────────────────────────────────────────────────────────────
//!
//! Per fuzz iteration we drive the (script_sig, script_pub_key, flags)
//! tuple through five observers:
//!
//!   1. `CxxInterpreter::verify_callback` — primary FFI panic hunt;
//!      SIGSEGV / SIGABRT / SIGFPE / unbounded loop in the C library
//!      surfaces as a libfuzzer crash artifact.
//!   2. `RustInterpreter::verify_callback` (pure Rust, no FFI) — the
//!      same input through the Rust port; a panic here is a Rust-side
//!      regression.
//!   3. **Monotonicity probe** — adding a strict flag (StrictEnc, LowS,
//!      NullDummy, SigPushOnly, MinimalData, CleanStack,
//!      DiscourageUpgradableNOPs) MUST NOT turn an `Err(_)` result
//!      into `Ok(true)` — strict flags are reject-only. We test by
//!      running once with `flags` and once with `flags | one_strict`
//!      and asserting the strict run did not become *more* permissive.
//!      A violation here is a candidate finding for a flag-handling
//!      regression in either the C or Rust interpreter.
//!   4. **Sigop count differential** — `zebra_script::legacy_sigop_count`
//!      MUST return the same count as the C++ interpreter's
//!      `legacy_sigop_count_script` for both scripts. Zebra counts
//!      legacy sigops with the Rust `zcash_script` counter, so a
//!      difference would make Zebra and zcashd disagree on the block
//!      sigop limit.
//!   5. **Production verdict differential** — under the flags Zebra
//!      verifies with (`P2SH | CHECKLOCKTIMEVERIFY`), and with the same
//!      sighash callback, lock time and finality, the Rust interpreter
//!      MUST accept exactly the scripts that the C++ interpreter
//!      accepts. A difference is a consensus split between Zebra and
//!      zcashd.
//!
//! Observers 1 and 2 are *not* a differential oracle: the two results
//! are never compared, because the C++ side is driven by the sighash
//! callback while the Rust side uses `NullSignatureChecker`. Under
//! those semantics a divergence would not mean a bug, so comparing
//! them would only produce noise. Observer 5 gives both sides the same
//! checker, and compares them for the one flag set that is consensus.
//!
//! ───────────────────────────────────────────────────────────────────
//! Compile (debug build):
//!
//! ```text
//! cargo +nightly fuzz build script_flag_matrix_fuzz
//! ```

use std::panic::{self, AssertUnwindSafe};

use libfuzzer_sys::fuzz_target;

use libzcash_script::{CxxInterpreter, RustInterpreter, ZcashScript};
use zcash_script::{
    interpreter::{CallbackTransactionSignatureChecker, Flags},
    script,
};
use zebra_script::legacy_sigop_count;

/// Strict flags that, when added, MUST NOT turn an `Err` into `Ok(true)`.
/// `P2SH` and `CHECKLOCKTIMEVERIFY` are *not* in this set because they
/// can both *enable* new accept paths (P2SH adds the redeem-script eval
/// step; CLTV gates an OP_CLTV opcode that under the no-flag policy is
/// a NOP that always succeeds).
const STRICT_FLAGS: &[Flags] = &[
    Flags::StrictEnc,
    Flags::LowS,
    Flags::NullDummy,
    Flags::SigPushOnly,
    Flags::MinimalData,
    Flags::CleanStack,
    Flags::DiscourageUpgradableNOPs,
];

/// Minimum input length: 4 + 0 + 4 + 0 + 1 + 8 + 4 = 21 bytes (allow
/// empty scripts so the fuzzer can probe the empty-script edge cases).
const MIN_INPUT_LEN: usize = 4 + 4 + 1 + 8 + 4;

/// Cap each script at 16 KiB. Real Zcash transparent scripts top out
/// at ~10 KB (MAX_SCRIPT_SIZE in zcashd is 10000); 16 KiB lets the
/// fuzzer push slightly past to exercise the size-reject path without
/// runaway allocation.
const MAX_SCRIPT_SIZE: usize = 16 * 1024;

fuzz_target!(|data: &[u8]| {
    if data.len() < MIN_INPUT_LEN {
        return;
    }

    // ───────────────────────────────────────────────────────────────────
    // Layout decode.
    // ───────────────────────────────────────────────────────────────────
    let mut cur = 0usize;

    let sig_len_bytes: [u8; 4] = match data[cur..cur + 4].try_into() {
        Ok(b) => b,
        Err(_) => return,
    };
    cur += 4;
    let sig_len = u32::from_le_bytes(sig_len_bytes) as usize;
    let sig_take = sig_len
        .min(MAX_SCRIPT_SIZE)
        .min(data.len().saturating_sub(cur));
    if cur + sig_take > data.len() {
        return;
    }
    let script_sig = data[cur..cur + sig_take].to_vec();
    cur += sig_take;

    if cur + 4 > data.len() {
        return;
    }
    let pk_len_bytes: [u8; 4] = match data[cur..cur + 4].try_into() {
        Ok(b) => b,
        Err(_) => return,
    };
    cur += 4;
    let pk_len = u32::from_le_bytes(pk_len_bytes) as usize;
    let pk_take = pk_len
        .min(MAX_SCRIPT_SIZE)
        .min(data.len().saturating_sub(cur));
    if cur + pk_take > data.len() {
        return;
    }
    let script_pub_key = data[cur..cur + pk_take].to_vec();
    cur += pk_take;

    // Trailing fixed-size fields — bail if not enough left.
    if cur + 1 + 8 + 4 > data.len() {
        return;
    }
    let _hash_type = data[cur];
    cur += 1;
    let _input_amount_bytes: [u8; 8] = match data[cur..cur + 8].try_into() {
        Ok(b) => b,
        Err(_) => return,
    };
    cur += 8;
    let flag_mask_bytes: [u8; 4] = match data[cur..cur + 4].try_into() {
        Ok(b) => b,
        Err(_) => return,
    };

    let flag_mask = u32::from_le_bytes(flag_mask_bytes);

    // `from_bits_truncate` drops unknown bits silently — every attempt
    // lands on a real dispatch path inside the interpreter.
    //
    // We always force-set `Flags::P2SH`. The C++ implementation in
    // `libzcash_script-0.1.0/depend/zcash/src/script/interpreter.cpp:
    // 1097` has a hardcoded `assert((flags & SCRIPT_VERIFY_P2SH) != 0)`
    // — without P2SH the C++ library aborts via SIGABRT. This is a
    // documented zcashd caller-contract panic (P2SH has been mandatory
    // since BIP-16, and `zebra_script::is_valid` always sets it), not
    // a finding. Per `feedback_fuzz_known_panic_filter`, magic-byte
    // filter to keep libfuzzer exploring the actually-reachable
    // BIP-66/65/62 surface.
    let flags = Flags::from_bits_truncate(flag_mask) | Flags::P2SH;

    let raw = script::Raw::from_raw_parts(script_sig, script_pub_key);

    // ───────────────────────────────────────────────────────────────────
    // Sighash callback — returns a fixed sentinel. Signature checks will
    // not validate any real key; we are exclusively probing the
    // interpreter dispatch + flag-handling surface, NOT the ECDSA layer
    // (that lives in `script_verify_fuzz` against real txs).
    // ───────────────────────────────────────────────────────────────────
    let sighash_cb: zcash_script::interpreter::SighashCalculator<'_> =
        &|_script_code, _hash_type| Some([0u8; 32]);

    let oracle = CxxInterpreter {
        sighash: sighash_cb,
        lock_time: 0,
        is_final: false,
    };

    // ───────────────────────────────────────────────────────────────────
    // Sigop count differential.
    //
    // The C++ counter is zcashd's `CScript::GetSigOpCount(false)`, which
    // Zebra's counter must match on every script, including ones that
    // could never be evaluated.
    // ───────────────────────────────────────────────────────────────────
    for counted in [&raw.sig, &raw.pub_key] {
        assert_eq!(
            Ok(legacy_sigop_count(&counted.0)),
            oracle.legacy_sigop_count_script(counted),
            "Zebra's legacy sigop count differs from the C++ interpreter's"
        );
    }

    // ───────────────────────────────────────────────────────────────────
    // Production verdict differential.
    //
    // Only accept or reject is compared, because the two interpreters
    // report a failed script with different error types.
    // ───────────────────────────────────────────────────────────────────
    let production_flags = Flags::P2SH | Flags::CHECKLOCKTIMEVERIFY;
    let cxx_accepts = matches!(oracle.verify_callback(&raw, production_flags), Ok(true));
    let rust_accepts = matches!(
        raw.eval(
            production_flags,
            &CallbackTransactionSignatureChecker {
                sighash: sighash_cb,
                lock_time: 0,
                is_final: false,
            },
        ),
        Ok(true)
    );
    assert_eq!(
        cxx_accepts, rust_accepts,
        "the Rust interpreter's verdict differs from the C++ interpreter's under Zebra's \
         verification flags"
    );

    // The C++ interpreter doesn't have the `SigHashAllOnly` rule.
    let cxx_flags = flags - Flags::SigHashAllOnly;

    // ───────────────────────────────────────────────────────────────────
    // Layer 1 — CxxInterpreter::verify_callback (FFI primary).
    // ───────────────────────────────────────────────────────────────────
    let cxx_result = panic::catch_unwind(AssertUnwindSafe(|| {
        let cxx = CxxInterpreter {
            sighash: sighash_cb,
            lock_time: 0,
            is_final: false,
        };
        cxx.verify_callback(&raw, cxx_flags)
    }));

    // ───────────────────────────────────────────────────────────────────
    // Layer 2 — RustInterpreter::verify_callback (pure Rust port).
    // We need a SignatureChecker; use the upstream NullSignatureChecker
    // if exposed, else a custom one that fails everything (matches the
    // sentinel-sighash design above).
    // ───────────────────────────────────────────────────────────────────
    let rust_result = panic::catch_unwind(AssertUnwindSafe(|| {
        use zcash_script::interpreter::NullSignatureChecker;
        // NullSignatureChecker::check_sig / check_lock_time always
        // return false — exactly the behaviour we want (sentinel
        // sighash, no real key material).
        let interp = RustInterpreter::new(NullSignatureChecker());
        interp.verify_callback(&raw, flags)
    }));

    // The two verdicts are deliberately not compared. The C++ side runs
    // with the sighash callback and the Rust side with
    // `NullSignatureChecker`, so any `CHECK*SIG` script diverges by
    // construction and a comparison would report noise rather than bugs.
    // For these two observers the oracle is reaching the code at all:
    // a crash inside the C library, or a panic in the Rust port, is the
    // finding. See the module docs for what making this differential
    // would take.
    let _ = (cxx_result, rust_result);

    // ───────────────────────────────────────────────────────────────────
    // Layer 3 — Monotonicity probe.
    //
    // For each strict flag s: running with `flags | s` MUST NOT change
    // an `Err(_)` outcome from the no-s run into `Ok(true)`. (The reverse
    // direction — Ok→Err — is allowed; that is what strict flags do.)
    //
    // We pick one strict flag per iteration via the `flag_mask` low bits
    // to keep work bounded; libfuzzer coverage feedback steers through
    // all 7 strict flags over time.
    // ───────────────────────────────────────────────────────────────────
    let strict_idx = (flag_mask as usize) % STRICT_FLAGS.len();
    let strict = STRICT_FLAGS[strict_idx];

    // Compute base (without the strict flag) and strict (with it).
    // Always re-force P2SH on both — see C++ assert note above.
    let base_flags = (cxx_flags - strict) | Flags::P2SH;
    let strict_flags = (cxx_flags | strict) | Flags::P2SH;
    if base_flags == strict_flags {
        // Strict flag is already absent or already present in both —
        // nothing to compare.
        return;
    }

    // The two runs happen inside `catch_unwind` because a crash in the C
    // interpreter is a finding in its own right. The verdict is returned
    // and asserted below, outside the guard, so the oracle does not depend
    // on unwind behaviour.
    let violated = panic::catch_unwind(AssertUnwindSafe(|| {
        let cxx = CxxInterpreter {
            sighash: sighash_cb,
            lock_time: 0,
            is_final: false,
        };
        let base = cxx.verify_callback(&raw, base_flags);
        let strict_run = cxx.verify_callback(&raw, strict_flags);

        // Monotonicity: if base failed (Err or Ok(false)), the strict run
        // cannot become Ok(true). Strict flags are reject-only, so this
        // direction is a real flag-handling bug, not a policy question.
        let base_failed = !matches!(&base, Ok(true));
        let strict_succeeded = matches!(&strict_run, Ok(true));
        base_failed && strict_succeeded
    }));

    if let Ok(true) = violated {
        panic!(
            "monotonicity violated: adding the strict flag {strict:?} to {base_flags:?} turned a \
             script that failed verification into one that passes"
        );
    }
});
