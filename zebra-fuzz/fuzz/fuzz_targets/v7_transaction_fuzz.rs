#![no_main]

//! `v7_transaction_fuzz` — ZIP 248 (V7) transactions: Zebra's V7 wire framer
//! against `zcash_primitives`, parse-time checks against the V7 consensus
//! rules, round-trip canonicality, and the `SigHasher` glue.
//!
//! See `zebra_fuzz_targets::v7_transaction` for the checks and their limits.

use libfuzzer_sys::fuzz_target;
use zebra_fuzz_targets::v7_transaction::check_v7_transaction;

fuzz_target!(|data: &[u8]| {
    let _ = check_v7_transaction(data);
});
