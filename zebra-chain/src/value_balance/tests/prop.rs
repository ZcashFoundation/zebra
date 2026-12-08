//! Randomised property tests for value balances.

use proptest::prelude::*;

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
