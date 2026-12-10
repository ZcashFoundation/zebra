//! Randomised property tests for Zcash blocks.

use std::{env, io::ErrorKind, ops::Range};

use proptest::{prelude::*, test_runner::Config};

use hex::{FromHex, ToHex};

use zebra_test::prelude::*;

use crate::{
    parameters::{
        subsidy::{block_subsidy_with_parent_pools, FundingStreamReceiver},
        testnet::{
            ConfiguredActivationHeights, ConfiguredFundingStreamRecipient,
            ConfiguredFundingStreams, RegtestParameters,
        },
        NetworkKind, GENESIS_PREVIOUS_BLOCK_HASH,
    },
    serialization::{SerializationError, ZcashDeserialize, ZcashDeserializeInto, ZcashSerialize},
    tests::partition_total,
    transaction::LockTime,
};

use super::super::{
    arbitrary::{allow_all_transparent_coinbase_spends, PREVOUTS_CHAIN_HEIGHT},
    *,
};

const DEFAULT_BLOCK_ROUNDTRIP_PROPTEST_CASES: u32 = 16;

proptest! {
    #[test]
    fn block_hash_roundtrip(hash in any::<Hash>()) {
        let _init_guard = zebra_test::init();

        let bytes = hash.zcash_serialize_to_vec()?;
        let other_hash: Hash = bytes.zcash_deserialize_into()?;

        prop_assert_eq![&hash, &other_hash];

        let bytes2 = other_hash
            .zcash_serialize_to_vec()
            .expect("vec serialization is infallible");
        prop_assert_eq![bytes, bytes2, "bytes must be equal if structs are equal"];
    }

    #[test]
    fn block_hash_display_fromstr_roundtrip(hash in any::<Hash>()) {
        let _init_guard = zebra_test::init();

        let display = format!("{hash}");
        let parsed = display.parse::<Hash>().expect("hash should parse");
        prop_assert_eq!(hash, parsed);
    }

    #[test]
    fn block_hash_hex_roundtrip(hash in any::<Hash>()) {
        let _init_guard = zebra_test::init();

        let hex_hash: String = hash.encode_hex();
        let new_hash = Hash::from_hex(hex_hash).expect("hex hash should parse");
        prop_assert_eq!(hash, new_hash);
    }

    #[test]
    fn blockheader_roundtrip(header in any::<Header>()) {
        let _init_guard = zebra_test::init();

        let bytes = header.zcash_serialize_to_vec()?;
        let other_header = bytes.zcash_deserialize_into()?;

        prop_assert_eq![&header, &other_header];

        let bytes2 = other_header
            .zcash_serialize_to_vec()
            .expect("vec serialization is infallible");
        prop_assert_eq![bytes, bytes2, "bytes must be equal if structs are equal"];
    }

    #[test]
    fn commitment_roundtrip(
        bytes in any::<[u8; 32]>(),
        network in any::<Network>(),
        block_height in any::<Height>()
    ) {
        let _init_guard = zebra_test::init();

        // just skip the test if the bytes don't parse, because there's nothing
        // to compare with
        if let Ok(commitment) = Commitment::from_bytes(bytes, &network, block_height) {
            let other_bytes = commitment.to_bytes();

            prop_assert_eq![bytes, other_bytes];
        }
    }
}

proptest! {
    // The block roundtrip test can be really slow, so we use fewer cases by
    // default. Set the PROPTEST_CASES env var to override this default.
    #![proptest_config(Config::with_cases(env::var("PROPTEST_CASES")
                                          .ok()
                                          .and_then(|v| v.parse().ok())
                                          .unwrap_or(DEFAULT_BLOCK_ROUNDTRIP_PROPTEST_CASES)))]

    #[test]
    fn block_roundtrip(block in any::<Block>(), network in any::<Network>()) {
        let _init_guard = zebra_test::init();

        let has_coinbase_sapling_spends = block.transactions.iter().any(|tx| {
            tx.is_coinbase() && tx.sapling_spends().count() > 0
        });

        let bytes = block.zcash_serialize_to_vec()?;

        // Check the block commitment
        let commitment = block.commitment(&network);
        if let Ok(commitment) = commitment {
            let commitment_bytes = commitment.to_bytes();
            prop_assert_eq![block.header.commitment_bytes.0, commitment_bytes];
        }

        if has_coinbase_sapling_spends {
            // GHSA-rgwx-8r98-p34c fix: the parser now rejects coinbase
            // transactions with Sapling spends before allocating.
            bytes.zcash_deserialize_into::<Block>()
                .expect_err("block with coinbase Sapling spends must be rejected");
        } else if bytes.len() <= MAX_BLOCK_BYTES as _ {
            // Check deserialization
            let other_block = bytes.zcash_deserialize_into()?;

            prop_assert_eq![&block, &other_block];

            let bytes2 = other_block
                .zcash_serialize_to_vec()
                .expect("vec serialization is infallible");
            prop_assert_eq![bytes, bytes2, "bytes must be equal if structs are equal"];
        } else {
            let serialization_err = bytes.zcash_deserialize_into::<Block>()
                .expect_err("blocks larger than the maximum size should fail");
            match serialization_err {
                SerializationError::Io(io_err) => {
                    prop_assert_eq![io_err.kind(), ErrorKind::UnexpectedEof];
                }
                _ => {
                    prop_assert!(false,
                                 "blocks larger than the maximum size should fail with an io::Error");
                }
            }
        }
    }
}

/// Test [`Block::coinbase_height`].
///
/// Also makes sure our coinbase strategy correctly generates blocks with
/// coinbase transactions.
#[test]
fn blocks_have_coinbase() -> Result<()> {
    let _init_guard = zebra_test::init();

    let strategy =
        LedgerState::coinbase_strategy(None, None, false).prop_flat_map(Block::arbitrary_with);

    proptest!(|(block in strategy)| {
        let has_coinbase = block.coinbase_height().is_some();
        prop_assert!(has_coinbase);
    });

    Ok(())
}

/// Make sure our genesis strategy generates blocks with the correct coinbase
/// height and previous block hash.
#[test]
fn block_genesis_strategy() -> Result<()> {
    let _init_guard = zebra_test::init();

    let strategy =
        LedgerState::genesis_strategy(None, None, None, false).prop_flat_map(Block::arbitrary_with);

    proptest!(|(block in strategy)| {
        prop_assert_eq!(block.coinbase_height(), Some(Height(0)));
        prop_assert_eq!(block.header.previous_block_hash, GENESIS_PREVIOUS_BLOCK_HASH);
    });

    Ok(())
}

/// Make sure our genesis partial chain strategy generates a chain with:
/// - correct coinbase heights
/// - correct previous block hashes
/// - no transparent spends in the genesis block, because genesis transparent outputs are ignored
#[test]
fn genesis_partial_chain_strategy() -> Result<()> {
    let _init_guard = zebra_test::init();

    let strategy = LedgerState::genesis_strategy(None, None, None, false).prop_flat_map(|init| {
        Block::partial_chain_strategy(
            init,
            PREVOUTS_CHAIN_HEIGHT,
            allow_all_transparent_coinbase_spends,
            false,
        )
    });

    proptest!(|(chain in strategy)| {
        let mut height = Height(0);
        let mut previous_block_hash = GENESIS_PREVIOUS_BLOCK_HASH;

        for block in chain {
            prop_assert_eq!(block.coinbase_height(), Some(height));
            prop_assert_eq!(block.header.previous_block_hash, previous_block_hash);

            // block 1 can have spends of transparent outputs
            // of previous transactions in the same block
            if height == Height(0) {
                prop_assert_eq!(
                    block
                        .transactions
                        .iter()
                        .flat_map(|t| t.inputs())
                        .filter_map(|i| i.outpoint())
                        .count(),
                    0,
                    "unexpected transparent prevout inputs at height {:?}: genesis transparent outputs are ignored",
                    height,
                );
            }

            height = Height(height.0 + 1);
            previous_block_hash = block.hash();
        }
    });

    Ok(())
}

/// Make sure our block height strategy generates a chain with:
/// - correct coinbase heights
/// - correct previous block hashes
#[test]
fn arbitrary_height_partial_chain_strategy() -> Result<()> {
    let _init_guard = zebra_test::init();

    let strategy = any::<Height>()
        .prop_flat_map(|height| LedgerState::height_strategy(height, None, None, false))
        .prop_flat_map(|init| {
            Block::partial_chain_strategy(
                init,
                PREVOUTS_CHAIN_HEIGHT,
                allow_all_transparent_coinbase_spends,
                false,
            )
        });

    proptest!(|(chain in strategy)| {
        let mut height = None;
        let mut previous_block_hash = None;

        for block in chain {
            if height.is_none() {
                prop_assert!(block.coinbase_height().is_some());
                height = block.coinbase_height();
            } else {
                height = Some(Height(height.unwrap().0 + 1));
                prop_assert_eq!(block.coinbase_height(), height);
                prop_assert_eq!(Some(block.header.previous_block_hash), previous_block_hash);
            }

            previous_block_hash = Some(block.hash());
        }
    });

    Ok(())
}

/// The default number of proptest cases for the parallel block decoder tests.
const DEFAULT_PARALLEL_DECODE_PROPTEST_CASES: u32 = 64;

/// Returns blocks that the parallel decoder decodes in parallel: the test vectors with at least
/// 64 transactions, and blocks of 64 copies of each ZIP 244 test vector transaction and of
/// each V7 transaction.
fn parallel_decode_blocks() -> Vec<Vec<u8>> {
    let mut blocks: Vec<Vec<u8>> = zebra_test::vectors::BLOCKS
        .iter()
        .filter(|bytes| {
            Block::zcash_deserialize(**bytes).is_ok_and(|block| block.transactions.len() >= 64)
        })
        .map(|bytes| bytes.to_vec())
        .collect();

    for vector in zebra_test::zip0244::TEST_VECTORS.iter() {
        let transaction = Arc::new(
            crate::transaction::Transaction::zcash_deserialize(vector.tx.as_slice())
                .expect("the test vector is a valid transaction"),
        );
        let block = Block {
            header: Arc::new(super::generate::block_header().0),
            transactions: vec![transaction; 64],
        };
        blocks.push(
            block
                .zcash_serialize_to_vec()
                .expect("vec writes can't fail"),
        );
    }

    for transaction in super::vectors::v7_transactions() {
        let transaction = Arc::new(
            crate::transaction::Transaction::zcash_deserialize(transaction.as_slice())
                .expect("the V7 transaction is valid"),
        );
        let block = Block {
            header: Arc::new(super::generate::block_header().0),
            transactions: vec![transaction; super::vectors::PAST_SERIAL_PREFIX],
        };
        blocks.push(
            block
                .zcash_serialize_to_vec()
                .expect("vec writes can't fail"),
        );
    }

    for bytes in &blocks {
        assert!(
            super::super::serialize::parallel_block(bytes).is_some(),
            "the block is decoded in parallel"
        );
    }

    blocks
}

/// The parallel decoder gives the serial decoder's block or error, and consumes the same bytes,
/// for large blocks with changed bytes, and truncated or extended.
#[test]
fn parallel_decode_matches_serial_for_changed_blocks() -> Result<()> {
    let _init_guard = zebra_test::init();

    let blocks = parallel_decode_blocks();

    proptest!(
        Config::with_cases(
            env::var("PROPTEST_CASES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(DEFAULT_PARALLEL_DECODE_PROPTEST_CASES)
        ),
        |(block in any::<prop::sample::Index>(),
          changes in prop::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..4),
          end in any::<prop::sample::Index>(),
          end_change in 0..3u8,
          extra in prop::collection::vec(any::<u8>(), 0..8))| {
            let mut bytes = block.get(&blocks).clone();
            for (position, byte) in changes {
                *position.get_mut(&mut bytes) = byte;
            }
            match end_change {
                0 => {}
                1 => bytes.truncate(end.index(bytes.len())),
                _ => bytes.extend_from_slice(&extra),
            }

            super::vectors::assert_parallel_decode_matches_serial(&bytes);
        }
    );

    Ok(())
}

proptest! {
    #![proptest_config(Config::with_cases(
        env::var("PROPTEST_CASES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_BLOCK_ROUNDTRIP_PROPTEST_CASES)
    ))]

    /// The layout scan ends every transaction where the decoder does, and a large block of
    /// copies of a transaction decodes the same in parallel as serially.
    #[test]
    fn layout_scan_finds_where_each_transaction_ends(
        transaction in any::<crate::transaction::Transaction>()
    ) {
        let _init_guard = zebra_test::init();

        let encoded = transaction.zcash_serialize_to_vec()?;
        let mut decoded = encoded.as_slice();
        if crate::transaction::Transaction::zcash_deserialize(&mut decoded).is_ok() {
            prop_assert!(decoded.is_empty());

            let mut scanned = encoded.as_slice();
            prop_assert_eq!(super::super::serialize::scan_transaction(&mut scanned), Some(()));
            prop_assert!(scanned.is_empty(), "the scan ends where the decoder ends");
        }

        // Copies of one transaction are enough for the decoder, which doesn't check duplicates.
        let transaction = Arc::new(transaction);
        let block = Block {
            header: Arc::new(super::generate::block_header().0),
            transactions: vec![transaction; 64],
        };
        super::vectors::assert_parallel_decode_matches_serial(&block.zcash_serialize_to_vec()?);
    }
}

proptest! {
    /// Inside its range, FDLDF earns its share of the subsidy including any NSM reissuance.
    #[test]
    fn fdldf_active_block_delta(
        (range, height) in fdldf_range().prop_flat_map(|range| {
            let inside = prop_oneof![Just(range.start), Just(range.end - 1), range.clone()];
            (Just(range), inside)
        }),
        funding in any::<FundingInputs>(),
        nsm_amount in nsm_reserve(),
        reissuance_height in prop::option::of(2_u32..=128),
    ) {
        let _test_guard = zebra_test::init();

        let network = funding.network(range, reissuance_height.unwrap_or(height));
        let mut parent = ValueBalance::zero();
        parent.set_nsm_amount(nsm_amount);
        let height = Height(height);

        let subsidy = block_subsidy_with_parent_pools(height, &network, parent)?;

        let delta = fdldf_block_delta(height, &network, parent)?;

        let expected = subsidy.zatoshis() * funding.fdldf_share / 100;
        prop_assert_eq!(delta.zatoshis(), expected);
    }

    /// Outside its range, FDLDF receives zero even if another recipient is active.
    #[test]
    fn fdldf_inactive_block_delta(
        (range, height) in fdldf_range().prop_flat_map(|range| {
            let outside = prop_oneof![
                Just(range.start - 1),
                Just(range.end),
                2..range.start,
                range.end..=128,
            ];
            (Just(range), outside)
        }),
        funding in any::<FundingInputs>(),
        nsm_amount in nsm_reserve(),
        reissuance_height in prop::option::of(2_u32..=128),
    ) {
        let _test_guard = zebra_test::init();

        let network = funding.network(range, reissuance_height.unwrap_or(height));
        let mut parent = ValueBalance::zero();
        parent.set_nsm_amount(nsm_amount);

        let delta = fdldf_block_delta(Height(height), &network, parent)?;

        prop_assert_eq!(delta.zatoshis(), 0);
    }
}

/// Generates short, nonempty funding intervals before the first Regtest halving.
fn fdldf_range() -> impl Strategy<Value = Range<u32>> {
    (10_u32..100, 1_u32..16).prop_map(|(start, length)| start..start + length)
}

/// The other receivers' independent ranges and the five receivers' subsidy shares.
#[derive(Debug)]
struct FundingInputs {
    other_ranges: [Range<u32>; 4],
    other_shares: [i64; 4],
    fdldf_share: i64,
}

impl Arbitrary for FundingInputs {
    type Parameters = ();
    type Strategy = BoxedStrategy<Self>;

    fn arbitrary_with((): Self::Parameters) -> Self::Strategy {
        let shares = prop_oneof![Just(100_i64), 0_i64..=100]
            .prop_flat_map(|total| partition_total(total, 5));

        (prop::array::uniform4(fdldf_range()), shares)
            .prop_map(|(other_ranges, shares)| {
                let [ecc, foundation, grants, deferred, fdldf_share] = shares
                    .try_into()
                    .expect("five receiver shares were requested");
                FundingInputs {
                    other_ranges,
                    other_shares: [ecc, foundation, grants, deferred],
                    fdldf_share,
                }
            })
            .boxed()
    }
}

impl FundingInputs {
    /// Splits overlapping receiver ranges at their endpoints into disjoint schedule entries.
    fn network(&self, fdldf_range: Range<u32>, reissuance_height: u32) -> Network {
        let receivers = [
            FundingStreamReceiver::Ecc,
            FundingStreamReceiver::ZcashFoundation,
            FundingStreamReceiver::MajorGrants,
            FundingStreamReceiver::Deferred,
            FundingStreamReceiver::FutureDevAndLegalDefenseFund,
        ];
        let ranges = self.other_ranges.iter().chain([&fdldf_range]);
        let shares = self.other_shares.into_iter().chain([self.fdldf_share]);
        let streams: Vec<_> = ranges.zip(receivers).zip(shares).collect();
        let mut endpoints: Vec<_> = streams
            .iter()
            .flat_map(|((range, _), _)| [range.start, range.end])
            .collect();
        endpoints.sort_unstable();
        endpoints.dedup();

        let address = transparent::Address::from_pub_key_hash(NetworkKind::Testnet, [0; 20]);
        let entries = endpoints.windows(2).map(|bounds| {
            let recipients = streams
                .iter()
                .filter(|((range, _), _)| range.contains(&bounds[0]))
                .map(|((_, receiver), share)| ConfiguredFundingStreamRecipient {
                    receiver: *receiver,
                    numerator: u64::try_from(*share).expect("partition shares are nonnegative"),
                    addresses: match receiver {
                        FundingStreamReceiver::Deferred
                        | FundingStreamReceiver::FutureDevAndLegalDefenseFund => None,
                        _ => Some(vec![address.to_string()]),
                    },
                })
                .collect();
            ConfiguredFundingStreams {
                height_range: Some(Height(bounds[0])..Height(bounds[1])),
                recipients: Some(recipients),
            }
        });

        Network::new_regtest(RegtestParameters {
            activation_heights: ConfiguredActivationHeights {
                nu7: Some(1),
                ..Default::default()
            },
            nsm_reissuance_height: Some(Height(reissuance_height)),
            extend_funding_stream_addresses_as_required: Some(true),
            funding_streams: Some(entries.collect()),
            ..Default::default()
        })
    }
}

/// Samples the full reserve range and explicitly exercises zero and one zatoshi.
fn nsm_reserve() -> impl Strategy<Value = Amount<NonNegative>> {
    prop_oneof![
        Just(Amount::zero()),
        Just(Amount::new(1)),
        any::<Amount<NonNegative>>()
    ]
}

/// Reads the pool delta from a coinbase-only block at the query height.
fn fdldf_block_delta(
    height: Height,
    network: &Network,
    parent: ValueBalance<NonNegative>,
) -> Result<Amount<NegativeAllowed>, ValueBalanceError> {
    let coinbase = Transaction::test_v1(
        vec![transparent::Input::Coinbase {
            height,
            data: vec![0],
            sequence: u32::MAX,
        }],
        vec![],
        LockTime::unlocked(),
    );

    let block = Block {
        header: Arc::new(super::generate::block_header().0),
        transactions: vec![Arc::new(coinbase)],
    };

    Ok(block
        .chain_value_pool_change(
            &HashMap::<_, transparent::Utxo>::new(),
            DeferredPoolBalanceChange::zero(),
            network,
            parent,
        )?
        .fdldf_amount())
}
