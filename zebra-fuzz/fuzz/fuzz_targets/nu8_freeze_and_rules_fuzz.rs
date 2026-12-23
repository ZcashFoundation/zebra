#![no_main]

//! `nu8_freeze_and_rules_fuzz` — shielded pool freezes (#12826): epochs that the block
//! verifier's mempool reuse depends on, freeze rejection, and the NU8 transaction rules
//! next to them.
//!
//! See `zebra_fuzz_targets::nu8_freeze` for the checks and the input layout.

use libfuzzer_sys::fuzz_target;
use zebra_fuzz_targets::nu8_freeze::check_freeze_and_rules;

fuzz_target!(|data: &[u8]| {
    let _ = check_freeze_and_rules(data);
});
