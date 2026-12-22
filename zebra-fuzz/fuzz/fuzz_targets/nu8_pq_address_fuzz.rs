#![no_main]

//! `nu8_pq_address_fuzz` — ZIP 273 post-quantum lookup strings: Zebra's decoder against
//! `zcash_address`, canonical form, case handling, network isolation, and lock round trips.
//!
//! See `zebra_fuzz_targets::nu8_pq_address` for the checks.

use libfuzzer_sys::fuzz_target;
use zebra_fuzz_targets::nu8_pq_address::check_pq_lookup_string;

fuzz_target!(|data: &[u8]| {
    let _ = check_pq_lookup_string(data);
});
