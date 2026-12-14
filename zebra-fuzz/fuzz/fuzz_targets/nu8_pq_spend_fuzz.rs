#![no_main]

//! `nu8_pq_spend_fuzz` — ZIP 273 / ZIP 274 post-quantum transparent spends: arbitrary unlock
//! scripts and locks, committed script bodies, and a tamper check against a Bonsai-signed spend.
//!
//! See `zebra_fuzz_targets::nu8_pq_spend` for the checks.

use libfuzzer_sys::fuzz_target;
use zebra_fuzz_targets::nu8_pq_spend::check_pq_spend;

fuzz_target!(|data: &[u8]| {
    check_pq_spend(data);
});
