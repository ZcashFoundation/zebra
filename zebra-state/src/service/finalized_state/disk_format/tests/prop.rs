//! Randomised tests for the finalized disk format.

use proptest::prelude::*;

use zebra_chain::{
    amount::{Amount, NonNegative},
    block::{self, Height},
    block_info::BlockInfo,
    orchard, sapling, sprout,
    subtree::{NoteCommitmentSubtreeData, NoteCommitmentSubtreeIndex},
    transaction::{self, Transaction},
    transparent,
    value_balance::ValueBalance,
};

use crate::service::finalized_state::{
    arbitrary::assert_value_properties,
    disk_format::{
        block::MAX_ON_DISK_HEIGHT,
        transparent::{
            AddressBalanceLocation, AddressLocation, AddressTransaction, AddressUnspentOutput,
            OutputLocation, StoredCoin,
        },
        FromDisk, IntoDisk, TransactionLocation,
    },
};

// Common

/// This test has a fixed value, so testing it once is sufficient.
#[test]
fn roundtrip_unit_type() {
    let _init_guard = zebra_test::init();

    // The unit type `()` is serialized to the empty (zero-length) array `[]`.
    #[allow(clippy::let_unit_value)]
    let value = ();
    assert_value_properties(value);
}

// Block
// TODO: split these tests into the disk_format sub-modules

#[test]
fn roundtrip_block_height() {
    let _init_guard = zebra_test::init();

    proptest!(
        |(mut val in any::<Height>())| {
            // Limit the random height to the valid on-disk range.
            // Blocks outside this range are rejected before they reach the state.
            // (It would take decades to generate a valid chain this high.)
            val.0 %= MAX_ON_DISK_HEIGHT.0 + 1;
            assert_value_properties(val)
        }
    );
}

#[test]
fn roundtrip_block_hash() {
    let _init_guard = zebra_test::init();

    proptest!(|(val in any::<block::Hash>())| assert_value_properties(val));
}

#[test]
fn roundtrip_block_header() {
    let _init_guard = zebra_test::init();

    proptest!(|(val in any::<block::Header>())| assert_value_properties(val));
}

// Transaction

#[test]
fn roundtrip_transaction_location() {
    let _init_guard = zebra_test::init();

    proptest!(
        |(mut val in any::<TransactionLocation>())| {
            val.height.0 %= MAX_ON_DISK_HEIGHT.0 + 1;
            assert_value_properties(val)
        }
    );
}

#[test]
fn roundtrip_transaction_hash() {
    let _init_guard = zebra_test::init();

    proptest!(|(val in any::<transaction::Hash>())| assert_value_properties(val));
}

#[test]
fn roundtrip_transaction() {
    let _init_guard = zebra_test::init();

    proptest!(|(val in any::<Transaction>())| {
        // Coinbase transactions with Sapling spends are rejected during deserialization
        // (GHSA-rgwx-8r98-p34c), so they cannot round-trip through `IntoDisk`/`FromDisk`.
        // The arbitrary `Transaction` strategy still produces them so the
        // `transaction_roundtrip` proptest in `zebra-chain` can exercise the rejection path.
        prop_assume!(!(val.is_coinbase() && val.sapling_spends().count() > 0));
        assert_value_properties(val)
    });
}

// Transparent

// TODO: turn this into a generic function like assert_value_properties()
#[test]
fn serialized_transparent_address_equal() {
    let _init_guard = zebra_test::init();

    proptest!(|(val1 in any::<transparent::Address>(), val2 in any::<transparent::Address>())| {
        if val1 == val2 {
            prop_assert_eq!(
                val1.as_bytes(),
                val2.as_bytes(),
                "struct values were equal, but serialized bytes were not.\n\
                 Values:\n\
                 {:?}\n\
                 {:?}",
                val1,
                val2,
            );
        } else {
            prop_assert_ne!(
                val1.as_bytes(),
                val2.as_bytes(),
                "struct values were not equal, but serialized bytes were equal.\n\
                 Values:\n\
                 {:?}\n\
                 {:?}",
                val1,
                val2,
            );
        }
    }
    );
}

#[test]
fn roundtrip_transparent_address() {
    let _init_guard = zebra_test::init();

    proptest!(|(val in any::<transparent::Address>())| assert_value_properties(val));
}

#[test]
fn roundtrip_pq_lookup_key() {
    let _init_guard = zebra_test::init();

    proptest!(|(val in any::<transparent::PqLock>())| {
        assert_eq!(val.as_bytes(), val.lookup_key());
        assert_value_properties(val)
    });
}

#[test]
fn roundtrip_output_location() {
    let _init_guard = zebra_test::init();

    proptest!(
        |(mut val in any::<OutputLocation>())| {
            val.height_mut().0 %= MAX_ON_DISK_HEIGHT.0 + 1;
            assert_value_properties(val)
        }
    );
}

#[test]
fn roundtrip_address_location() {
    let _init_guard = zebra_test::init();

    proptest!(
        |(mut val in any::<AddressLocation>())| {
            val.height_mut().0 %= MAX_ON_DISK_HEIGHT.0 + 1;
            assert_value_properties(val)
        }
    );
}

#[test]
fn roundtrip_address_balance_location() {
    let _init_guard = zebra_test::init();

    proptest!(
        |(mut val in any::<AddressBalanceLocation>())| {
            val.height_mut().0 %= MAX_ON_DISK_HEIGHT.0 + 1;
            assert_value_properties(val)
        }
    );
}

#[test]
fn roundtrip_transparent_output() {
    let _init_guard = zebra_test::init();

    proptest!(|(val in any::<transparent::Output>())| assert_value_properties(val));
}

/// A stored coin round-trips with its kind, and a legacy coin keeps the bytes of its output.
#[test]
fn roundtrip_stored_coin() {
    let _init_guard = zebra_test::init();

    proptest!(
        |(utxo in any::<transparent::Utxo>(), mut location in any::<OutputLocation>())| {
            location.height_mut().0 %= MAX_ON_DISK_HEIGHT.0 + 1;

            let coin = StoredCoin {
                output: utxo.output.clone(),
                pq_lock: utxo.pq_lock.as_deref().cloned(),
            };
            prop_assert_eq!(utxo.as_bytes(), coin.as_bytes());
            if !utxo.is_pq() {
                prop_assert_eq!(coin.as_bytes(), utxo.output.as_bytes());
            }
            assert_value_properties(coin);

            let read = StoredCoin::from_bytes(utxo.as_bytes()).into_ordered_utxo(location);
            prop_assert_eq!(read.tx_index_in_block, location.transaction_index().as_usize());
            prop_assert_eq!(read.utxo.height, location.height());
            prop_assert_eq!(read.utxo.from_coinbase, read.tx_index_in_block == 0);
            prop_assert_eq!(&read.utxo.output, &utxo.output);
            prop_assert_eq!(read.utxo.pq_lock, utxo.pq_lock);
        }
    );
}

/// A stored PQ coin whose format and scheme pair consensus rules do not define reads back with
/// its lock, instead of panicking the reader.
#[test]
fn stored_coin_with_an_undefined_lock_reads_back() {
    let _init_guard = zebra_test::init();

    for (format, scheme) in [(0, 2), (1, 1), (0xff, 0xff)] {
        let lock = transparent::PqLock {
            format: transparent::PqFormat::from_u8(format),
            scheme: transparent::PqScheme::from_u8(scheme),
            commitment: [7; transparent::PQ_COMMITMENT_LEN],
        };
        assert!(!lock.is_defined());

        let coin = StoredCoin {
            output: transparent::Output::new(
                Amount::try_from(1_000).expect("valid amount"),
                transparent::Script::new(&transparent::PQ_COIN_LEGACY_SCRIPT),
            ),
            pq_lock: Some(lock),
        };

        let read = StoredCoin::from_bytes(coin.as_bytes());
        assert_eq!(read.pq_lock, Some(lock));
        assert_eq!(read.output, coin.output);
        assert_eq!(transparent::PqLock::from_bytes(lock.as_bytes()), lock);
    }
}

#[test]
fn roundtrip_address_unspent_output() {
    let _init_guard = zebra_test::init();

    proptest!(
        |(mut val in any::<AddressUnspentOutput>())| {
            val.address_location_mut().height_mut().0 %= MAX_ON_DISK_HEIGHT.0 + 1;
            val.unspent_output_location_mut().height_mut().0 %= MAX_ON_DISK_HEIGHT.0 + 1;

            assert_value_properties(val)
        }
    );
}

#[test]
fn roundtrip_address_transaction() {
    let _init_guard = zebra_test::init();

    proptest!(
        |(mut val in any::<AddressTransaction>())| {
            val.address_location_mut().height_mut().0 %= MAX_ON_DISK_HEIGHT.0 + 1;
            val.transaction_location_mut().height.0 %= MAX_ON_DISK_HEIGHT.0 + 1;

            assert_value_properties(val)
        }
    );
}

#[test]
fn roundtrip_amount() {
    let _init_guard = zebra_test::init();

    proptest!(|(val in any::<Amount::<NonNegative>>())| assert_value_properties(val));
}

#[test]
fn roundtrip_note_commitment_subtree_index() {
    let _init_guard = zebra_test::init();

    proptest!(|(val in any::<NoteCommitmentSubtreeIndex>())| {
        assert_value_properties(val)
    });
}

// Sprout

#[test]
fn serialized_sprout_nullifier_equal() {
    let _init_guard = zebra_test::init();

    proptest!(|(val1 in any::<sprout::Nullifier>(), val2 in any::<sprout::Nullifier>())| {
        if val1 == val2 {
            prop_assert_eq!(
                val1.as_bytes(),
                val2.as_bytes(),
                "struct values were equal, but serialized bytes were not.\n\
                 Values:\n\
                 {:?}\n\
                 {:?}",
                val1,
                val2,
            );
        } else {
            prop_assert_ne!(
                val1.as_bytes(),
                val2.as_bytes(),
                "struct values were not equal, but serialized bytes were equal.\n\
                 Values:\n\
                 {:?}\n\
                 {:?}",
                val1,
                val2,
            );
        }
    }
    );
}

#[test]
fn serialized_sprout_tree_root_equal() {
    let _init_guard = zebra_test::init();

    proptest!(|(val1 in any::<sprout::tree::Root>(), val2 in any::<sprout::tree::Root>())| {
        if val1 == val2 {
            prop_assert_eq!(
                val1.as_bytes(),
                val2.as_bytes(),
                "struct values were equal, but serialized bytes were not.\n\
                 Values:\n\
                 {:?}\n\
                 {:?}",
                val1,
                val2,
            );
        } else {
            prop_assert_ne!(
                val1.as_bytes(),
                val2.as_bytes(),
                "struct values were not equal, but serialized bytes were equal.\n\
                 Values:\n\
                 {:?}\n\
                 {:?}",
                val1,
                val2,
            );
        }
    }
    );
}

#[test]
fn roundtrip_sprout_tree_root() {
    let _init_guard = zebra_test::init();

    proptest!(|(val in any::<sprout::tree::Root>())| assert_value_properties(val));
}

// TODO: test note commitment tree round-trip, after implementing proptest::Arbitrary

// Sapling

#[test]
fn serialized_sapling_nullifier_equal() {
    let _init_guard = zebra_test::init();

    proptest!(|(val1 in any::<sapling::Nullifier>(), val2 in any::<sapling::Nullifier>())| {
        if val1 == val2 {
            prop_assert_eq!(
                val1.as_bytes(),
                val2.as_bytes(),
                "struct values were equal, but serialized bytes were not.\n\
                 Values:\n\
                 {:?}\n\
                 {:?}",
                val1,
                val2,
            );
        } else {
            prop_assert_ne!(
                val1.as_bytes(),
                val2.as_bytes(),
                "struct values were not equal, but serialized bytes were equal.\n\
                 Values:\n\
                 {:?}\n\
                 {:?}",
                val1,
                val2,
            );
        }
    }
    );
}

#[test]
fn serialized_sapling_tree_root_equal() {
    let _init_guard = zebra_test::init();

    proptest!(|(val1 in any::<sapling::tree::Root>(), val2 in any::<sapling::tree::Root>())| {
        if val1 == val2 {
            prop_assert_eq!(
                val1.as_bytes(),
                val2.as_bytes(),
                "struct values were equal, but serialized bytes were not.\n\
                 Values:\n\
                 {:?}\n\
                 {:?}",
                val1,
                val2,
            );
        } else {
            prop_assert_ne!(
                val1.as_bytes(),
                val2.as_bytes(),
                "struct values were not equal, but serialized bytes were equal.\n\
                 Values:\n\
                 {:?}\n\
                 {:?}",
                val1,
                val2,
            );
        }
    }
    );
}

#[test]
fn roundtrip_sapling_tree_root() {
    let _init_guard = zebra_test::init();

    proptest!(|(val in any::<sapling::tree::Root>())| assert_value_properties(val));
}

#[test]
fn roundtrip_sapling_subtree_data() {
    let _init_guard = zebra_test::init();

    proptest!(|(mut val in any::<NoteCommitmentSubtreeData<sapling::tree::legacy::Node>>())| {
        val.end_height.0 %= MAX_ON_DISK_HEIGHT.0 + 1;
        assert_value_properties(val.root.0)
    });
}

// TODO: test note commitment tree round-trip, after implementing proptest::Arbitrary

// Orchard

#[test]
fn serialized_orchard_nullifier_equal() {
    let _init_guard = zebra_test::init();

    proptest!(|(val1 in any::<orchard::Nullifier>(), val2 in any::<orchard::Nullifier>())| {
        if val1 == val2 {
            prop_assert_eq!(
                val1.as_bytes(),
                val2.as_bytes(),
                "struct values were equal, but serialized bytes were not.\n\
                 Values:\n\
                 {:?}\n\
                 {:?}",
                val1,
                val2,
            );
        } else {
            prop_assert_ne!(
                val1.as_bytes(),
                val2.as_bytes(),
                "struct values were not equal, but serialized bytes were equal.\n\
                 Values:\n\
                 {:?}\n\
                 {:?}",
                val1,
                val2,
            );
        }
    }
    );
}

#[test]
fn serialized_orchard_tree_root_equal() {
    let _init_guard = zebra_test::init();

    proptest!(|(val1 in any::<orchard::tree::Root>(), val2 in any::<orchard::tree::Root>())| {
        if val1 == val2 {
            prop_assert_eq!(
                val1.as_bytes(),
                val2.as_bytes(),
                "struct values were equal, but serialized bytes were not.\n\
                 Values:\n\
                 {:?}\n\
                 {:?}",
                val1,
                val2,
            );
        } else {
            prop_assert_ne!(
                val1.as_bytes(),
                val2.as_bytes(),
                "struct values were not equal, but serialized bytes were equal.\n\
                 Values:\n\
                 {:?}\n\
                 {:?}",
                val1,
                val2,
            );
        }
    }
    );
}

#[test]
fn roundtrip_orchard_tree_root() {
    let _init_guard = zebra_test::init();

    proptest!(|(val in any::<orchard::tree::Root>())| assert_value_properties(val));
}

#[test]
fn roundtrip_orchard_subtree_data() {
    let _init_guard = zebra_test::init();

    proptest!(|(mut val in any::<NoteCommitmentSubtreeData<orchard::tree::Node>>())| {
        val.end_height.0 %= MAX_ON_DISK_HEIGHT.0 + 1;
        assert_value_properties(val)
    });
}

// TODO: test note commitment tree round-trip, after implementing proptest::Arbitrary

// Chain

// TODO: test NonEmptyHistoryTree round-trip, after implementing proptest::Arbitrary

#[test]
fn roundtrip_value_balance() {
    let _init_guard = zebra_test::init();

    proptest!(|(val in any::<ValueBalance::<NonNegative>>())| assert_value_properties(val));
}

#[test]
fn roundtrip_block_info() {
    let _init_guard = zebra_test::init();

    proptest!(
        |(value_pools in any::<ValueBalance<NonNegative>>(), size in any::<u32>())| {
            assert_value_properties(BlockInfo::new(value_pools, size))
        }
    );
}

/// The v30 record starts with the block size followed by the eight pool amounts.
#[test]
fn fdldf_block_info_layout() {
    let _guard = zebra_test::init();

    proptest!(|(
        size in any::<u32>(),
        mut pools in any::<ValueBalance<NonNegative>>(),
        fdldf in any::<Amount<NonNegative>>(),
    )| {
        pools.set_fdldf_amount(fdldf);

        let mut expected = size.to_le_bytes().to_vec();
        for amount in [
            pools.transparent_amount(),
            pools.sprout_amount(),
            pools.sapling_amount(),
            pools.orchard_amount(),
            pools.deferred_amount(),
            pools.ironwood_amount(),
            pools.nsm_amount(),
            fdldf,
        ] {
            expected.extend(amount.zatoshis().to_le_bytes());
        }

        let info = BlockInfo::new(
            pools,
            size,
        );

        let encoded = info.as_bytes();

        prop_assert_eq!(
            encoded.as_slice(),
            expected.as_slice(),
        );
        prop_assert_eq!(
            BlockInfo::from_bytes(&expected),
            info.clone(),
        );

        // The decoder must ignore bytes after the v30 record.
        expected.push(0xff);

        prop_assert_eq!(
            BlockInfo::from_bytes(&expected),
            info,
        );
    });
}

/// Read legacy records and preserve the v28 prefix when appending the NSM reserve.
#[test]
fn block_info_reads_every_record_layout() {
    let _init_guard = zebra_test::init();

    let size = 0x0000_069c_u32;
    let size_bytes = size.to_le_bytes();
    let nsm_reserve = Amount::<NonNegative>::try_from(60_001).expect("valid amount");
    let nsm_bytes = nsm_reserve.to_bytes();

    // A pre-NU6.3 record: a 40-byte value pool, then the size.
    let legacy_40 = [[0; 40].as_slice(), &size_bytes].concat();
    // A pre-NU7 record: a 48-byte value pool, then the size.
    let narrow = [[0; 48].as_slice(), &size_bytes].concat();
    // NSM follows the complete pre-NU7 record, preserving the block-size offset.
    let wide_zero = [narrow.as_slice(), &[0; 8]].concat();
    let wide = [narrow.as_slice(), &nsm_bytes].concat();

    for (bytes, layout, expected_nsm_reserve) in [
        (legacy_40, "pre-NU6.3", Amount::zero()),
        (narrow, "pre-NU7", Amount::zero()),
        (wide_zero, "zero NSM reserve", Amount::zero()),
        (wide, "non-zero NSM reserve", nsm_reserve),
    ] {
        let block_info = <BlockInfo as FromDisk>::from_bytes(&bytes);

        assert_eq!(
            block_info.size(),
            size,
            "the block size must be read from the right offset in a {layout} record",
        );

        let mut expected_pools = ValueBalance::zero();
        expected_pools.set_nsm_amount(expected_nsm_reserve);

        assert_eq!(
            *block_info.value_pools(),
            expected_pools,
            "the pools of a zeroed {layout} record must be zero apart from its NSM reserve",
        );
    }
}
