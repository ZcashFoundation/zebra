//! Randomised property tests for value balances.

use std::iter;

use proptest::{collection::vec, prelude::*};

use crate::{amount::*, value_balance::*};

proptest! {
    /// Updating FDLDF preserves every other pool.
    #[test]
    fn setting_fdldf_preserves_other_pools(
        mut pools in any::<ValueBalance<NegativeAllowed>>(),
        amount in any::<Amount<NegativeAllowed>>(),
    ) {
        let _guard = zebra_test::init();

        let before = pools;

        pools.set_fdldf_amount(amount);

        prop_assert_eq!(pools.remaining_transaction_value(), before.remaining_transaction_value());
        prop_assert_eq!(pools.fdldf_amount(), amount);
        prop_assert_eq!(pools, ValueBalance { fdldf: amount, ..before });
    }

    /// The persisted pool record has eight consecutive little-endian amounts.
    #[test]
    fn fdldf_pool_record_layout(fields in any::<[Amount<NonNegative>; 8]>()) {
        let _guard = zebra_test::init();

        let [transparent, sprout, sapling, orchard, deferred, ironwood, nsm, fdldf] = fields;
        let pools = ValueBalance {
            transparent,
            sprout,
            sapling,
            orchard,
            deferred,
            ironwood,
            nsm,
            fdldf,
        };
        let expected = fields.map(|amount| amount.zatoshis().to_le_bytes()).concat();

        prop_assert_eq!(ValueBalance::from_bytes(&expected)?, pools);

        let encoded = pools.to_bytes();

        prop_assert_eq!(encoded.as_slice(), expected.as_slice());
    }

    /// Legacy records preserve the encoded amounts and zero-fill every missing pool.
    #[test]
    fn fdldf_legacy_pool_widths(balances in vec(any::<Amount<NonNegative>>(), 4..=7)) {
        let _guard = zebra_test::init();

        let bytes: Vec<_> = balances.iter().flat_map(|amount| amount.to_bytes()).collect();

        let pools = ValueBalance::from_bytes(&bytes)?;

        let decoded = [
            pools.transparent_amount(),
            pools.sprout_amount(),
            pools.sapling_amount(),
            pools.orchard_amount(),
            pools.deferred_amount(),
            pools.ironwood_amount(),
            pools.nsm_amount(),
            pools.fdldf_amount(),
        ];
        let expected_balances: Vec<_> = balances
            .into_iter()
            .chain(iter::repeat(Amount::zero()))
            .take(8)
            .collect();

        prop_assert_eq!(decoded.as_slice(), expected_balances.as_slice());
    }

    /// Unsupported record widths fail independently of the bytes they contain.
    #[test]
    fn fdldf_invalid_record_widths(bytes in prop_oneof![
        vec(any::<u8>(), 0..32),
        vec(any::<u8>(), 33..40),
        vec(any::<u8>(), 41..48),
        vec(any::<u8>(), 49..56),
        vec(any::<u8>(), 57..64),
        vec(any::<u8>(), 65..=128),
    ]) {
        let _guard = zebra_test::init();

        let decoded = ValueBalance::from_bytes(&bytes);

        prop_assert!(matches!(decoded, Err(ValueBalanceError::Unparsable)));
    }

    /// A valid-width record identifies FDLDF when its final amount is out of range.
    #[test]
    fn fdldf_invalid_record_amount(zatoshis in prop_oneof![
        Just(-1_i64),
        Just(MAX_MONEY + 1),
        i64::MIN..0,
        (MAX_MONEY + 1)..=i64::MAX,
    ]) {
        let _guard = zebra_test::init();

        let mut bytes = [0; 64];
        bytes[56..].copy_from_slice(&zatoshis.to_le_bytes());

        let decoded = ValueBalance::from_bytes(&bytes);

        prop_assert!(matches!(decoded, Err(ValueBalanceError::Fdldf(_))));
    }

    /// Negating a balance reverses every pool amount independently.
    #[test]
    fn value_balance_negation(pools in any::<ValueBalance<NegativeAllowed>>()) {
        let _guard = zebra_test::init();

        let negated = -pools;

        prop_assert_eq!(negated, ValueBalance {
            transparent: -pools.transparent,
            sprout: -pools.sprout,
            sapling: -pools.sapling,
            orchard: -pools.orchard,
            deferred: -pools.deferred,
            ironwood: -pools.ironwood,
            nsm: -pools.nsm,
            fdldf: -pools.fdldf,
        });
    }

    /// Converting to a nonnegative balance rejects a negative FDLDF amount.
    #[test]
    fn fdldf_constraint_conversion_rejects_negative(zatoshis in -MAX_MONEY..0) {
        let _guard = zebra_test::init();

        let mut pools = ValueBalance::<NegativeAllowed>::zero();
        pools.set_fdldf_amount(Amount::try_from(zatoshis)?);

        let constrained = pools.constrain::<NonNegative>();

        prop_assert!(matches!(constrained, Err(ValueBalanceError::Fdldf(_))));
    }

    /// Converting to a nonnegative balance preserves zero and positive FDLDF amounts.
    #[test]
    fn fdldf_constraint_conversion_preserves_nonnegative(
        zatoshis in prop_oneof![Just(0), 0..=MAX_MONEY],
    ) {
        let _guard = zebra_test::init();

        let mut pools = ValueBalance::<NegativeAllowed>::zero();
        pools.set_fdldf_amount(Amount::try_from(zatoshis)?);

        let constrained = pools.constrain::<NonNegative>()?;

        prop_assert_eq!(constrained.fdldf_amount().zatoshis(), zatoshis);
    }

    /// FDLDF counts exactly once in issued supply, including at the cap.
    #[test]
    fn fdldf_total_within_cap(
        (subtotal, mut pools, fdldf) in (0..=MAX_MONEY).prop_flat_map(|subtotal| {
            let available_zatoshis = MAX_MONEY - subtotal;
            (
                Just(subtotal),
                issued_pools(subtotal),
                prop_oneof![Just(available_zatoshis), 0..=available_zatoshis],
            )
        }),
        nsm in any::<Amount<NonNegative>>(),
    ) {
        let _guard = zebra_test::init();

        pools.set_nsm_amount(nsm);
        pools.set_fdldf_amount(Amount::try_from(fdldf)?);

        prop_assert_eq!(pools.total()?.zatoshis(), subtotal + fdldf);
    }

    /// FDLDF alone can push otherwise valid pools above the issued supply cap.
    #[test]
    fn fdldf_total_over_cap(
        (mut pools, fdldf) in (1..=MAX_MONEY).prop_flat_map(|subtotal| {
            let first_excess = MAX_MONEY - subtotal + 1;
            (issued_pools(subtotal), prop_oneof![Just(first_excess), first_excess..=MAX_MONEY])
        }),
        nsm in any::<Amount<NonNegative>>(),
    ) {
        let _guard = zebra_test::init();

        pools.set_nsm_amount(nsm);
        pools.set_fdldf_amount(Amount::try_from(fdldf)?);

        prop_assert!(pools.total().is_err());
    }

    #[test]
    fn value_blance_add(
        value_balance1 in any::<ValueBalance<NegativeAllowed>>(),
        value_balance2 in any::<ValueBalance<NegativeAllowed>>())
    {
        let _init_guard = zebra_test::init();

        let transparent = value_balance1.transparent + value_balance2.transparent;
        let sprout = value_balance1.sprout + value_balance2.sprout;
        let sapling = value_balance1.sapling + value_balance2.sapling;
        let orchard = value_balance1.orchard + value_balance2.orchard;
        let deferred = value_balance1.deferred + value_balance2.deferred;
        let ironwood = value_balance1.ironwood + value_balance2.ironwood;
        let nsm = value_balance1.nsm + value_balance2.nsm;
        let fdldf = value_balance1.fdldf + value_balance2.fdldf;

        match (transparent, sprout, sapling, orchard, deferred, ironwood, nsm, fdldf) {
            (
                Ok(transparent),
                Ok(sprout),
                Ok(sapling),
                Ok(orchard),
                Ok(deferred),
                Ok(ironwood),
                Ok(nsm),
                Ok(fdldf),
            ) => prop_assert_eq!(
                value_balance1 + value_balance2,
                Ok(ValueBalance {
                    transparent,
                    sprout,
                    sapling,
                    orchard,
                    deferred,
                    ironwood,
                    nsm,
                    fdldf,
                })
            ),
            _ => prop_assert!(
                matches!(
                    value_balance1 + value_balance2,
                    Err(ValueBalanceError::Transparent(_)
                        | ValueBalanceError::Sprout(_)
                        | ValueBalanceError::Sapling(_)
                        | ValueBalanceError::Orchard(_)
                        | ValueBalanceError::Deferred(_)
                        | ValueBalanceError::Ironwood(_)
                        | ValueBalanceError::Nsm(_)
                        | ValueBalanceError::Fdldf(_))
                )
            ),
        }
    }
    #[test]
    fn value_balance_sub(
        value_balance1 in any::<ValueBalance<NegativeAllowed>>(),
        value_balance2 in any::<ValueBalance<NegativeAllowed>>())
    {
        let _init_guard = zebra_test::init();

        let transparent = value_balance1.transparent - value_balance2.transparent;
        let sprout = value_balance1.sprout - value_balance2.sprout;
        let sapling = value_balance1.sapling - value_balance2.sapling;
        let orchard = value_balance1.orchard - value_balance2.orchard;
        let deferred = value_balance1.deferred - value_balance2.deferred;
        let ironwood = value_balance1.ironwood - value_balance2.ironwood;
        let nsm = value_balance1.nsm - value_balance2.nsm;
        let fdldf = value_balance1.fdldf - value_balance2.fdldf;

        match (transparent, sprout, sapling, orchard, deferred, ironwood, nsm, fdldf) {
            (
                Ok(transparent),
                Ok(sprout),
                Ok(sapling),
                Ok(orchard),
                Ok(deferred),
                Ok(ironwood),
                Ok(nsm),
                Ok(fdldf),
            ) => prop_assert_eq!(
                value_balance1 - value_balance2,
                Ok(ValueBalance {
                    transparent,
                    sprout,
                    sapling,
                    orchard,
                    deferred,
                    ironwood,
                    nsm,
                    fdldf,
                })
            ),
            _ => prop_assert!(matches!(
                    value_balance1 - value_balance2,
                    Err(ValueBalanceError::Transparent(_)
                        | ValueBalanceError::Sprout(_)
                        | ValueBalanceError::Sapling(_)
                        | ValueBalanceError::Orchard(_)
                        | ValueBalanceError::Deferred(_)
                        | ValueBalanceError::Ironwood(_)
                        | ValueBalanceError::Nsm(_)
                        | ValueBalanceError::Fdldf(_))
                )),
        }
    }

    #[test]
    fn value_balance_sum(
        value_balance1 in any::<ValueBalance<NegativeAllowed>>(),
        value_balance2 in any::<ValueBalance<NegativeAllowed>>(),
    ) {
        let _init_guard = zebra_test::init();

        let collection = [value_balance1, value_balance2];

        let transparent = value_balance1.transparent + value_balance2.transparent;
        let sprout = value_balance1.sprout + value_balance2.sprout;
        let sapling = value_balance1.sapling + value_balance2.sapling;
        let orchard = value_balance1.orchard + value_balance2.orchard;
        let deferred = value_balance1.deferred + value_balance2.deferred;
        let ironwood = value_balance1.ironwood + value_balance2.ironwood;
        let nsm = value_balance1.nsm + value_balance2.nsm;
        let fdldf = value_balance1.fdldf + value_balance2.fdldf;

        match (transparent, sprout, sapling, orchard, deferred, ironwood, nsm, fdldf) {
            (
                Ok(transparent),
                Ok(sprout),
                Ok(sapling),
                Ok(orchard),
                Ok(deferred),
                Ok(ironwood),
                Ok(nsm),
                Ok(fdldf),
            ) => prop_assert_eq!(
                collection.iter().sum::<Result<ValueBalance<NegativeAllowed>, ValueBalanceError>>(),
                Ok(ValueBalance {
                    transparent,
                    sprout,
                    sapling,
                    orchard,
                    deferred,
                    ironwood,
                    nsm,
                    fdldf,
                })
            ),
            _ => prop_assert!(matches!(
                    collection.iter().sum(),
                    Err(ValueBalanceError::Transparent(_)
                        | ValueBalanceError::Sprout(_)
                        | ValueBalanceError::Sapling(_)
                        | ValueBalanceError::Orchard(_)
                        | ValueBalanceError::Deferred(_)
                        | ValueBalanceError::Ironwood(_)
                        | ValueBalanceError::Nsm(_)
                        | ValueBalanceError::Fdldf(_))
                 ))
        }
    }

    #[test]
    fn value_balance_serialization(value_balance in any::<ValueBalance<NonNegative>>()) {
        let _init_guard = zebra_test::init();

        let serialized_value_balance = ValueBalance::from_bytes(&value_balance.to_bytes())?;

        prop_assert_eq!(value_balance, serialized_value_balance);
    }

    #[test]
    fn value_balance_deserialization(bytes in any::<[u8; SERIALIZED_SIZE]>()) {
        let _init_guard = zebra_test::init();

        if let Ok(deserialized) = ValueBalance::<NonNegative>::from_bytes(&bytes) {
            prop_assert_eq!(bytes, deserialized.to_bytes());
        }
    }

    /// Legacy 32-, 40-, and 48-byte records default missing trailing pools to zero.
    #[test]
    fn legacy_value_balance_deserialization(
        bytes_32 in any::<[u8; 32]>(),
        bytes_40 in any::<[u8; 40]>(),
        bytes_48 in any::<[u8; 48]>(),
    ) {
        let _init_guard = zebra_test::init();

        if let Ok(deserialized) = ValueBalance::<NonNegative>::from_bytes(&bytes_32) {
            let deserialized = deserialized.to_bytes();
            let mut extended_bytes = [0u8; SERIALIZED_SIZE];
            extended_bytes[..32].copy_from_slice(&bytes_32);
            prop_assert_eq!(extended_bytes, deserialized);
        }

        if let Ok(deserialized) = ValueBalance::<NonNegative>::from_bytes(&bytes_40) {
            let deserialized = deserialized.to_bytes();
            let mut extended_bytes = [0u8; SERIALIZED_SIZE];
            extended_bytes[..40].copy_from_slice(&bytes_40);
            prop_assert_eq!(extended_bytes, deserialized);
        }

        if let Ok(deserialized) = ValueBalance::<NonNegative>::from_bytes(&bytes_48) {
            let deserialized = deserialized.to_bytes();
            let mut extended_bytes = [0u8; SERIALIZED_SIZE];
            extended_bytes[..48].copy_from_slice(&bytes_48);
            prop_assert_eq!(extended_bytes, deserialized);
        }
    }

}

/// Distributes the subtotal among the six issued pools preceding FDLDF.
fn issued_pools(subtotal: i64) -> impl Strategy<Value = ValueBalance<NonNegative>> {
    distributed_balances(subtotal, 6).prop_map(|amounts| {
        let [transparent, sprout, sapling, orchard, deferred, ironwood] =
            amounts.try_into().expect("six amounts were requested");

        ValueBalance {
            transparent,
            sprout,
            sapling,
            orchard,
            deferred,
            ironwood,
            nsm: Amount::zero(),
            fdldf: Amount::zero(),
        }
    })
}

/// Distributes a nonnegative zatoshi subtotal across at least one pool.
fn distributed_balances(total: i64, bins: usize) -> BoxedStrategy<Vec<Amount<NonNegative>>> {
    assert!((0..=MAX_MONEY).contains(&total) && bins > 0);

    let to_amount = |zatoshis: i64| {
        Amount::try_from(zatoshis).expect("each allocation is within the valid subtotal")
    };

    if bins == 1 {
        return Just(vec![to_amount(total)]).boxed();
    }

    (0..=total)
        .prop_flat_map(move |last_amount| {
            distributed_balances(total - last_amount, bins - 1).prop_map(move |mut amounts| {
                amounts.push(to_amount(last_amount));
                amounts
            })
        })
        .boxed()
}
