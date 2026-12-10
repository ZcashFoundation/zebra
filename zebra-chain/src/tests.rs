//!Chain functionality for fetching test vectors.
//!

#[cfg(test)]
use proptest::prelude::*;

mod vectors;

/// Generates nonnegative integers whose sum is exactly the supplied total.
#[cfg(test)]
pub(crate) fn partition_total(
    total: i64,
    count: usize,
) -> proptest::strategy::BoxedStrategy<Vec<i64>> {
    assert!(total >= 0 && count > 0);

    if count == 1 {
        return Just(vec![total]).boxed();
    }

    (0..=total)
        .prop_flat_map(move |last| {
            partition_total(total - last, count - 1).prop_map(move |mut parts| {
                parts.push(last);
                parts
            })
        })
        .boxed()
}
