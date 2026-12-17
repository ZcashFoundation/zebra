//! Tests for types and functions for the `getblocktemplate` RPC.

mod prop;

use anyhow::anyhow;
use std::iter;
use zebra_chain::amount::Amount;

use strum::IntoEnumIterator;
use zcash_keys::address::Address;

use zebra_chain::parameters::testnet::ConfiguredFundingStreamRecipient;

use zebra_chain::{
    block::Height,
    parameters::{
        subsidy::FundingStreamReceiver::{Deferred, Ecc, MajorGrants, ZcashFoundation},
        test_networks,
        testnet::{self, ConfiguredActivationHeights, ConfiguredFundingStreams},
        Network, NetworkUpgrade,
    },
    serialization::ZcashDeserializeInto,
    transaction::Transaction,
};

use crate::client::TransactionTemplate;
use crate::config::mining::{default_miner_address, MinerAddressType};

use super::{MinerParams, ShieldedPool::*};

/// PoW test networks can restart a stalled chain, but must still be synchronized.
#[test]
fn mining_requires_sync_but_only_mainnet_requires_a_recent_tip() {
    use zebra_chain::{chain_sync_status::MockSyncStatus, chain_tip::mock::MockChainTip};

    let (tip, sender) = MockChainTip::new();
    let mut sync = MockSyncStatus::default();
    sender.send_best_tip_height(Height(1_000_000));

    let custom_testnet = testnet::Parameters::build()
        .with_network_name("MiningTestnet")
        .expect("custom network name is valid")
        .to_network()
        .expect("custom Testnet parameters are valid");
    for network in [
        Network::Mainnet,
        Network::new_default_testnet(),
        custom_testnet,
    ] {
        assert!(!network.disable_pow());
        for (age, close, valid) in [
            (chrono::Duration::minutes(1), true, true),
            (chrono::Duration::hours(3), true, !network.is_mainnet()),
            (chrono::Duration::days(3650), true, !network.is_mainnet()),
            (chrono::Duration::minutes(1), false, false),
            (chrono::Duration::hours(3), false, false),
        ] {
            sender.send_best_tip_block_time(chrono::Utc::now() - age);
            sync.set_is_close_to_tip(close);
            assert_eq!(
                super::check_synced_to_tip(&network, tip.clone(), sync.clone()).is_ok(),
                valid,
                "{network:?}, age {age}, sync status {close}",
            );
        }
    }

    let regtest = Network::new_regtest(Default::default());
    let pow_disabled = testnet::Parameters::build()
        .with_disable_pow(true)
        .to_network()
        .expect("PoW-disabled Testnet parameters are valid");
    for network in [regtest, pow_disabled] {
        let (empty_tip, _sender) = MockChainTip::new();
        assert!(super::check_synced_to_tip(&network, empty_tip, sync.clone()).is_ok());
    }
}

/// Dependency metadata uses the final template order and lists each parent only once.
#[test]
fn template_reports_selected_transaction_dependencies() {
    use zebra_chain::{
        block,
        serialization::DateTime32,
        transaction::{self, LockTime, VerifiedUnminedTx},
        transparent::{Input, OutPoint, Output, Script},
        work::difficulty::{CompactDifficulty, ExpandedDifficulty, U256},
    };
    use zebra_node_services::mempool::TransactionDependencies;
    use zebra_state::GetBlockTemplateChainInfo;

    use super::{zip317::select_mempool_transactions, BlockTemplateResponse, CoinbaseCache};
    use crate::methods::types::long_poll::LongPollInput;

    let net = Network::new_regtest(testnet::RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu7: Some(1),
            ..Default::default()
        },
        ..Default::default()
    });
    let transaction = |outpoints: Vec<OutPoint>, output_value: u64| {
        let tx = Transaction::test_v5(
            NetworkUpgrade::Nu7,
            outpoints
                .into_iter()
                .map(|outpoint| Input::PrevOut {
                    outpoint,
                    unlock_script: Script::new(&[]),
                    sequence: u32::MAX,
                })
                .collect(),
            vec![
                Output {
                    value: output_value.try_into().unwrap(),
                    lock_script: Script::new(&[0x51]),
                };
                2
            ],
            LockTime::unlocked(),
            Height(100),
        );
        VerifiedUnminedTx::new(
            std::sync::Arc::new(tx).into(),
            10_000u64.try_into().unwrap(),
            0,
            0,
            Default::default(),
        )
        .unwrap()
    };
    let parent = transaction(
        vec![OutPoint::from_usize(transaction::Hash([1; 32]), 0)],
        50_000,
    );
    let unrelated = transaction(
        vec![OutPoint::from_usize(transaction::Hash([2; 32]), 0)],
        50_000,
    );
    let parent_hash = parent.transaction.id.mined_id();
    let parent_outputs = vec![
        OutPoint::from_usize(parent_hash, 0),
        OutPoint::from_usize(parent_hash, 1),
    ];
    let child = transaction(parent_outputs.clone(), 45_000);
    let child_hash = child.transaction.id.mined_id();
    let mut dependencies = TransactionDependencies::default();
    dependencies.add(child_hash, parent_outputs);
    let height = Height(11);
    let miner_params = MinerParams::from(
        Address::decode(
            &net,
            default_miner_address(net.kind(), &MinerAddressType::Transparent),
        )
        .unwrap(),
    );
    let selected = select_mempool_transactions(
        &net,
        height,
        &miner_params,
        vec![child, unrelated, parent],
        dependencies,
        None,
        Some(Amount::zero()),
    )
    .unwrap();
    let chain_info = GetBlockTemplateChainInfo {
        expected_difficulty: CompactDifficulty::from(ExpandedDifficulty::from(U256::one())),
        chain_value_pools: Default::default(),
        tip_height: Height(10),
        tip_hash: block::Hash([3; 32]),
        cur_time: DateTime32::from(1_700_000_000),
        min_time: DateTime32::from(1_699_999_999),
        max_time: DateTime32::from(1_700_000_001),
        chain_history_root: Some([4; 32].into()),
    };
    let long_poll_id = LongPollInput::new(
        chain_info.tip_height,
        chain_info.tip_hash,
        chain_info.max_time,
        iter::empty(),
    )
    .generate_id();
    let template = BlockTemplateResponse::new_internal(
        &net,
        &CoinbaseCache::default(),
        &miner_params,
        &chain_info,
        long_poll_id,
        selected,
        None,
    )
    .unwrap();
    let [parent_index, child_index] = [parent_hash, child_hash].map(|hash| {
        template
            .transactions
            .iter()
            .position(|tx| tx.hash == hash)
            .unwrap()
    });
    let json = serde_json::to_value(&template).unwrap();
    assert!(parent_index < child_index);
    assert_eq!(
        json["transactions"][parent_index]["depends"],
        serde_json::json!([])
    );
    assert_eq!(
        json["transactions"][child_index]["depends"],
        serde_json::json!([parent_index + 1])
    );
}

#[test]
fn template_reports_selected_pq_transaction_dependencies() {
    use zebra_chain::{
        block,
        serialization::DateTime32,
        transaction::{self, LockTime, VerifiedUnminedTx},
        transparent::{self, OutPoint, PqInput, PqLock, PqOutput, Script},
        work::difficulty::{CompactDifficulty, ExpandedDifficulty, U256},
    };
    use zebra_node_services::mempool::TransactionDependencies;
    use zebra_state::GetBlockTemplateChainInfo;

    use super::{zip317::select_mempool_transactions, BlockTemplateResponse, CoinbaseCache};
    use crate::methods::types::long_poll::LongPollInput;

    let net = Network::new_regtest(testnet::RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu8: Some(1),
            ..Default::default()
        },
        ..Default::default()
    });
    let mut lookup_key = [0x11; transparent::PQ_LOOKUP_KEY_BYTES];
    lookup_key[..2].copy_from_slice(&[0, 1]);
    let lock = PqLock::from_lookup_key(&lookup_key).expect("format 0 and Bonsai are defined");

    let pq_transaction = |outpoints: Vec<OutPoint>, output_value: u64| {
        let tx = Transaction::test_v7(
            Vec::new(),
            Vec::new(),
            outpoints
                .into_iter()
                .map(|outpoint| PqInput {
                    outpoint,
                    sequence: u32::MAX,
                    unlock_script: Script::new(&[]),
                })
                .collect(),
            vec![PqOutput::new(output_value.try_into().unwrap(), lock); 2],
            LockTime::unlocked(),
            Height(100),
        );
        let unmined: transaction::UnminedTx = std::sync::Arc::new(tx).into();
        let fee = unmined.conventional_fee;
        VerifiedUnminedTx::new(unmined, fee, 0, 1, Default::default()).unwrap()
    };

    let parent = pq_transaction(
        vec![OutPoint::from_usize(transaction::Hash([1; 32]), 0)],
        50_000,
    );
    let unrelated = pq_transaction(
        vec![OutPoint::from_usize(transaction::Hash([2; 32]), 0)],
        50_000,
    );
    let parent_hash = parent.transaction.id.mined_id();
    let parent_outputs = vec![
        OutPoint::from_usize(parent_hash, 0),
        OutPoint::from_usize(parent_hash, 1),
    ];
    let child = pq_transaction(parent_outputs.clone(), 45_000);
    let child_hash = child.transaction.id.mined_id();

    let mut dependencies = TransactionDependencies::default();
    dependencies.add(child_hash, parent_outputs);

    let height = Height(11);
    let miner_params = MinerParams::from(
        Address::decode(
            &net,
            default_miner_address(net.kind(), &MinerAddressType::Transparent),
        )
        .unwrap(),
    );
    let selected = select_mempool_transactions(
        &net,
        height,
        &miner_params,
        vec![child, unrelated, parent],
        dependencies,
        None,
        Some(Amount::zero()),
    )
    .unwrap();
    let chain_info = GetBlockTemplateChainInfo {
        expected_difficulty: CompactDifficulty::from(ExpandedDifficulty::from(U256::one())),
        chain_value_pools: Default::default(),
        tip_height: Height(10),
        tip_hash: block::Hash([3; 32]),
        cur_time: DateTime32::from(1_700_000_000),
        min_time: DateTime32::from(1_699_999_999),
        max_time: DateTime32::from(1_700_000_001),
        chain_history_root: Some([4; 32].into()),
    };
    let long_poll_id = LongPollInput::new(
        chain_info.tip_height,
        chain_info.tip_hash,
        chain_info.max_time,
        iter::empty(),
    )
    .generate_id();
    let template = BlockTemplateResponse::new_internal(
        &net,
        &CoinbaseCache::default(),
        &miner_params,
        &chain_info,
        long_poll_id,
        selected,
        None,
    )
    .unwrap();
    let [parent_index, child_index] = [parent_hash, child_hash].map(|hash| {
        template
            .transactions
            .iter()
            .position(|tx| tx.hash == hash)
            .unwrap()
    });
    let json = serde_json::to_value(&template).unwrap();
    assert!(
        parent_index < child_index,
        "parent PQ transaction must appear before its dependent PQ child in block templates"
    );
    assert_eq!(
        json["transactions"][parent_index]["depends"],
        serde_json::json!([])
    );
    assert_eq!(
        json["transactions"][child_index]["depends"],
        serde_json::json!([parent_index + 1])
    );
}

/// Tests that coinbase transactions can be generated.
///
/// The shielded outputs need proofs. The workspace `dev` profile optimizes the proving crates, so
/// this test runs without `--release`.
#[test]
fn coinbase() -> anyhow::Result<()> {
    let regtest = testnet::Parameters::build()
        .with_slow_start_interval(Height::MIN)
        .with_activation_heights(ConfiguredActivationHeights {
            overwinter: Some(1),
            sapling: Some(2),
            blossom: Some(3),
            heartwood: Some(4),
            canopy: Some(5),
            nu5: Some(6),
            nu6: Some(7),
            nu6_1: Some(8),
            nu7: Some(9),
            ..Default::default()
        })?
        .with_funding_streams(vec![
            ConfiguredFundingStreams {
                height_range: Some(Height(1)..Height(7)),
                recipients: Some(vec![
                    ConfiguredFundingStreamRecipient::new_for(Ecc),
                    ConfiguredFundingStreamRecipient::new_for(ZcashFoundation),
                    ConfiguredFundingStreamRecipient::new_for(MajorGrants),
                ]),
            },
            ConfiguredFundingStreams {
                // NU6 replaces ECC and ZF payments with the deferred stream.
                height_range: Some(Height(7)..Height(100)),
                recipients: Some(vec![
                    ConfiguredFundingStreamRecipient::new_for(MajorGrants),
                    ConfiguredFundingStreamRecipient {
                        receiver: Deferred,
                        numerator: 12,
                        addresses: None,
                    },
                ]),
            },
        ])
        .to_network()?;

    for net in test_networks::public()
        .into_iter()
        .chain(iter::once(regtest))
    {
        for nu in NetworkUpgrade::iter().filter(|nu| nu >= &NetworkUpgrade::Sapling) {
            if let Some(height) = nu.activation_height(&net) {
                for addr_type in MinerAddressType::iter() {
                    let addr = Address::decode(&net, default_miner_address(net.kind(), &addr_type))
                        .ok_or(anyhow!("hard-coded addr must be valid"))?;

                    // Build expensive shielded proofs on Mainnet at every upgrade. Keep transparent
                    // coinbases on every network to cover their subsidy, funding-stream, and
                    // lockbox rules.
                    if addr_type != MinerAddressType::Transparent && net.is_a_test_network() {
                        continue;
                    }

                    let coinbase = TransactionTemplate::new_coinbase_with_parent_pools(
                        &net,
                        height,
                        &MinerParams::from(addr),
                        Amount::zero(),
                        Some(Amount::zero()),
                    );

                    // ZIP 219 forbids Sapling outputs in coinbase transactions from NU8, so a
                    // coinbase transaction can't pay a Sapling address.
                    if addr_type == MinerAddressType::Sapling
                        && NetworkUpgrade::current(&net, height) >= NetworkUpgrade::Nu8
                    {
                        assert!(
                            coinbase.is_err_and(|error| error.to_string().contains("(ZIP 219)")),
                            "{nu:?} on {net:?}"
                        );
                        continue;
                    }

                    coinbase?
                        .data()
                        .as_ref()
                        // Deserialization contains checks for elementary consensus rules, which must
                        // pass.
                        .zcash_deserialize_into::<Transaction>()?;
                }
            }
        }
    }

    Ok(())
}

/// The Zebra marker is always prepended, and `extra_coinbase_data` can't exceed the limit.
#[test]
fn coinbase_tag_and_limit() {
    use zcash_address::ZcashAddress;

    use crate::config::mining::{
        Config, ExtraCoinbaseData, MAX_USER_COINBASE_DATA_LEN, ZEBRA_COINBASE_MARKER,
        ZEBRA_COINBASE_SEPARATOR,
    };

    // `ExtraCoinbaseData` accepts data up to the limit and rejects one byte over. Its `Deserialize`
    // impl delegates here, so an oversized `mining.extra_coinbase_data` makes the config fail to
    // load and the node refuse to start.
    assert!(ExtraCoinbaseData::try_from("x".repeat(MAX_USER_COINBASE_DATA_LEN)).is_ok());
    assert!(ExtraCoinbaseData::try_from("x".repeat(MAX_USER_COINBASE_DATA_LEN + 1)).is_err());

    let net = Network::Mainnet;
    let addr: ZcashAddress = default_miner_address(net.kind(), &MinerAddressType::Transparent)
        .parse()
        .expect("default miner address parses");

    let params = |extra: Option<ExtraCoinbaseData>| {
        MinerParams::new(
            &net,
            Config {
                miner_address: Some(addr.clone()),
                extra_coinbase_data: extra,
                ..Default::default()
            },
        )
    };

    // The marker is prepended whether or not `extra_coinbase_data` is set, so every block Zebra
    // builds is tagged. Without extra data, the coinbase data is exactly the marker.
    let untagged = params(None).expect("valid config");
    let untagged = untagged.data().as_ref().expect("marker is always present");
    assert_eq!(
        untagged.value().as_slice(),
        ZEBRA_COINBASE_MARKER.as_bytes()
    );

    // With extra data, the marker and separator precede it.
    let tag = ExtraCoinbaseData::try_from("/pool/".to_string()).expect("within the limit");
    let tagged = params(Some(tag)).expect("valid config");
    let tagged = tagged.data().as_ref().expect("marker is always present");
    assert_eq!(
        tagged.value().as_slice(),
        [ZEBRA_COINBASE_MARKER, ZEBRA_COINBASE_SEPARATOR, "/pool/"]
            .concat()
            .as_bytes()
    );
}

/// Tests that the coinbase cache reuses a previously built coinbase for the same height and fees,
/// so a short-polling miner doesn't re-run the shielded-coinbase proof on every request.
#[test]
fn coinbase_cache_reuses_built_coinbase() {
    use super::CoinbaseCache;

    let net = Network::Mainnet;
    let height = NetworkUpgrade::Nu5
        .activation_height(&net)
        .expect("Nu5 is active on Mainnet");
    let miner_params = MinerParams::from(
        Address::decode(
            &net,
            default_miner_address(net.kind(), &MinerAddressType::Sapling),
        )
        .expect("hard-coded Sapling address is valid"),
    );
    let fee = Amount::zero();

    let build = || {
        TransactionTemplate::new_coinbase(&net, height, &miner_params, fee)
            .expect("valid coinbase tx")
    };

    // A shielded coinbase carries a randomized proof, so two fresh builds differ. Identical bytes
    // therefore prove the cache returned a reused transaction rather than rebuilding it.
    let coinbase = build();
    assert_ne!(
        build(),
        coinbase,
        "fresh shielded coinbases differ (randomized proof)"
    );

    let cache = CoinbaseCache::default();
    assert!(
        cache.get(height, fee, None).is_none(),
        "an empty cache misses"
    );

    cache.store(height, fee, None, coinbase.clone());
    assert_eq!(
        cache.get(height, fee, None),
        Some(coinbase.clone()),
        "a cache hit reuses the stored coinbase",
    );

    // A different height key misses, so the next request rebuilds.
    let next_height = height.next().expect("height is below Height::MAX");
    assert!(
        cache.get(next_height, fee, None).is_none(),
        "a different height misses"
    );
}

/// Verifies the fix for #10907: the multi-entry coinbase cache retains both the zero-fee fake
/// coinbase (used for ZIP-317 weight sizing) and the real-fee coinbase simultaneously, so
/// `getblocktemplate` doesn't rebuild shielded proofs on every short-poll.
#[test]
fn coinbase_cache_retains_both_fake_and_real_fee_entries() {
    use super::CoinbaseCache;

    let height = Height(1_000_000);
    let zero_fee = Amount::zero();
    let real_fee: Amount<zebra_chain::amount::NonNegative> =
        Amount::try_from(10_000).expect("valid amount");

    let cache = CoinbaseCache::default();

    // Simulate what getblocktemplate does: store a fake coinbase at zero fee (ZIP-317 sizing),
    // then store the real coinbase at the actual fee.
    let fake_coinbase = TransactionTemplate::new_coinbase(
        &Network::Mainnet,
        height,
        &MinerParams::from(
            Address::decode(
                &Network::Mainnet,
                default_miner_address(
                    zebra_chain::parameters::NetworkKind::Mainnet,
                    &MinerAddressType::Sapling,
                ),
            )
            .unwrap(),
        ),
        zero_fee,
    )
    .unwrap();

    let real_coinbase = TransactionTemplate::new_coinbase(
        &Network::Mainnet,
        height,
        &MinerParams::from(
            Address::decode(
                &Network::Mainnet,
                default_miner_address(
                    zebra_chain::parameters::NetworkKind::Mainnet,
                    &MinerAddressType::Sapling,
                ),
            )
            .unwrap(),
        ),
        real_fee,
    )
    .unwrap();

    cache.store(height, zero_fee, None, fake_coinbase.clone());
    cache.store(height, real_fee, None, real_coinbase.clone());

    // Both entries coexist — the zero-fee sizing coinbase survives the real-fee store.
    assert_eq!(
        cache.get(height, zero_fee, None),
        Some(fake_coinbase),
        "zero-fee fake coinbase should still be cached after storing real-fee coinbase"
    );
    assert_eq!(
        cache.get(height, real_fee, None),
        Some(real_coinbase),
        "real-fee coinbase should be cached"
    );

    // Height transition: a request at the new height evicts stale entries before building.
    let next_height = Height(height.0 + 1);
    let next_coinbase = TransactionTemplate::new_coinbase(
        &Network::Mainnet,
        next_height,
        &MinerParams::from(
            Address::decode(
                &Network::Mainnet,
                default_miner_address(
                    zebra_chain::parameters::NetworkKind::Mainnet,
                    &MinerAddressType::Sapling,
                ),
            )
            .unwrap(),
        ),
        zero_fee,
    )
    .unwrap();

    cache.select(next_height, None);
    assert!(cache.get(next_height, zero_fee, None).is_none());
    cache.store(next_height, zero_fee, None, next_coinbase.clone());
    assert_eq!(
        cache.get(next_height, zero_fee, None),
        Some(next_coinbase),
        "new-height entry should be cached"
    );
    assert!(
        cache.get(height, zero_fee, None).is_none(),
        "old-height entry should be evicted"
    );
}

/// A proof started before a same-height reorg must not evict the new parent's coinbases.
#[test]
fn coinbase_cache_discards_late_old_parent_builds() {
    use super::CoinbaseCache;

    let network = Network::new_regtest(testnet::RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu7: Some(1),
            ..Default::default()
        },
        nsm_reissuance_height: Some(Height(1)),
        ..Default::default()
    });
    let height = Height(10);
    let parent = Some(Amount::try_from(1_000_000_000u64).unwrap());
    let other_parent = Some(Amount::try_from(2_000_000_000u64).unwrap());
    let fee = Amount::zero();
    let miner_params = MinerParams::from(
        Address::decode(
            &network,
            default_miner_address(network.kind(), &MinerAddressType::Transparent),
        )
        .unwrap(),
    );
    let build = |parent| {
        TransactionTemplate::new_coinbase_with_parent_pools(
            &network,
            height,
            &miner_params,
            fee,
            parent,
        )
        .unwrap()
    };
    let cache = CoinbaseCache::default();
    cache.select(height, parent);
    let old_coinbase = build(parent);
    cache.select(height, other_parent);
    let current_coinbase = build(other_parent);
    assert_ne!(old_coinbase, current_coinbase);
    cache.store(height, fee, other_parent, current_coinbase.clone());
    cache.store(height, fee, parent, old_coinbase);
    assert!(cache.get(height, fee, parent).is_none());
    assert_eq!(
        cache.get(height, fee, other_parent),
        Some(current_coinbase),
        "finishing an old proof must not evict the active parent's reusable coinbase",
    );
}

/// Verifies that fee churn beyond the cache cap (4 entries) evicts stale nonzero-fee entries
/// while preserving the zero-fee sizing coinbase. Without this, the cap would clear the
/// entire map — including the zero-fee entry — recreating the original #10907 churn.
#[test]
fn coinbase_cache_preserves_zero_fee_entry_at_capacity() {
    use super::CoinbaseCache;

    let height = Height(2_000_000);
    let zero_fee = Amount::zero();
    let cache = CoinbaseCache::default();

    let miner_params = MinerParams::from(
        Address::decode(
            &Network::Mainnet,
            default_miner_address(
                zebra_chain::parameters::NetworkKind::Mainnet,
                &MinerAddressType::Sapling,
            ),
        )
        .unwrap(),
    );

    let make_coinbase = |fee: Amount<zebra_chain::amount::NonNegative>| {
        TransactionTemplate::new_coinbase(&Network::Mainnet, height, &miner_params, fee).unwrap()
    };

    // Store the zero-fee sizing coinbase first.
    let fake_coinbase = make_coinbase(zero_fee);
    cache.store(height, zero_fee, None, fake_coinbase.clone());

    // Reuse one shielded coinbase transaction across distinct fee keys to avoid generating
    // a proof for each entry. Eviction depends only on the keys, so the transaction's fee
    // need not match each key. Keep it distinct from the zero-fee entry to detect replacement.
    let paid_coinbase = make_coinbase(Amount::try_from(1_000).expect("valid amount"));
    for i in 1..=5u64 {
        let fee = Amount::try_from(i * 1_000).expect("valid amount");
        cache.store(height, fee, None, paid_coinbase.clone());
        assert!(
            cache
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .transactions
                .len()
                <= 4
        );
    }

    // The zero-fee entry must survive eviction at capacity.
    assert_eq!(
        cache.get(height, zero_fee, None),
        Some(fake_coinbase.clone()),
        "zero-fee sizing coinbase must survive fee churn at capacity"
    );

    // Updating an existing key at capacity should not trigger eviction.
    let fee_5k: Amount<zebra_chain::amount::NonNegative> =
        Amount::try_from(5_000).expect("valid amount");
    let updated_coinbase = make_coinbase(fee_5k);
    cache.store(height, fee_5k, None, updated_coinbase.clone());
    assert_eq!(
        cache.get(height, fee_5k, None),
        Some(updated_coinbase),
        "updating an existing key should replace in place"
    );
    assert_eq!(
        cache.get(height, zero_fee, None),
        Some(fake_coinbase),
        "zero-fee entry must still be present after in-place update"
    );
}

/// From NU6.3 onward, a shielded coinbase paid to a Unified miner address with an Orchard
/// receiver routes newly minted value into the Ironwood pool, not the Orchard pool, and remains
/// recoverable with the consensus-required all-zero outgoing viewing key.
#[test]
fn coinbase_at_nu6_3_routes_shielded_output_to_ironwood() {
    let net = Network::new_default_testnet();
    let height = NetworkUpgrade::Nu6_3
        .activation_height(&net)
        .expect("Nu6.3 is scheduled on Testnet");
    let miner_params = MinerParams::from(
        Address::decode(
            &net,
            default_miner_address(net.kind(), &MinerAddressType::Unified),
        )
        .expect("hard-coded Unified address is valid"),
    );

    let template = TransactionTemplate::new_coinbase(&net, height, &miner_params, Amount::zero())
        .expect("valid coinbase tx");
    let coinbase: Transaction = template.data.as_ref().zcash_deserialize_into().unwrap();

    // The coinbase is a v6 transaction with Ironwood shielded data and no Orchard shielded data.
    // ZIP-229: from NU6.3, coinbase MUST have an empty Orchard component.
    assert_eq!(coinbase.version(), 6, "coinbase is v6 at NU6.3");
    assert!(
        coinbase.has_ironwood_shielded_data(),
        "coinbase creates an Ironwood output"
    );
    assert!(
        !coinbase.has_orchard_shielded_data(),
        "coinbase must not create Orchard components on NU6.3"
    );
    zebra_consensus::transaction::check::coinbase_outputs_are_decryptable(&coinbase, &net, height)
        .expect("Ironwood coinbase output is recoverable with the zero outgoing viewing key");
}

/// The coinbase skips each miner address receiver that it would pay into a rejected pool at its
/// height, ending at the transparent receiver. It fails when no receiver is left, naming the
/// rejected pools when they are the reason, and `has_receiver_outside` gives the same answer for
/// the last regime of a network.
#[test]
fn coinbase_skips_receivers_in_rejected_pools() {
    // Unified addresses with only an Orchard receiver, and with an Orchard and a Sapling one.
    const ORCHARD: &str = "u1hmfjpqdxaec3mvqypl7fkqcy53u438csydljpuepsfs7jx6sjwyznuzlna8qsslj3tg6sn9ua4q653280aqv4m2fjd4csptwxq3fjpwy";
    const SHIELDED: &str = "u1447hfyu2pd04u5tpxzwt383pnvlvkscun86qjaduvpnk34w2j83usfuyd68s5l7h03x6q5hl0dncgl0js73h5wcw8phcurtp6mue5kegek20me0cql39xh666gn0pp2qv8lcdvvgsqwy5ameux6usxuq88ds0wht0kzu75275cg56cw2";

    let net = Network::Mainnet;
    let nu6_3 = NetworkUpgrade::Nu6_3.activation_height(&net).unwrap();
    let before = nu6_3.previous().unwrap();
    let canopy = NetworkUpgrade::Canopy.activation_height(&net).unwrap();
    let unified = default_miner_address(net.kind(), &MinerAddressType::Unified);
    let sapling_addr = default_miner_address(net.kind(), &MinerAddressType::Sapling);

    // The last regime of a network that activates NU7 but never NU8 pays an Orchard receiver into
    // the Ironwood pool and still pays a Sapling receiver, like Mainnet at NU6.3. The last regime
    // of one that never activates NU6.3 pays an Orchard receiver into the Orchard pool, and the
    // last regime of one that never activates NU5 can't pay it.
    let regtest = |activation_heights: ConfiguredActivationHeights| {
        Network::new_regtest(activation_heights.into())
    };
    let without_nu8 = regtest(ConfiguredActivationHeights {
        nu7: Some(1),
        ..Default::default()
    });
    let without_nu6_3 = regtest(ConfiguredActivationHeights {
        nu6_2: Some(1),
        ..Default::default()
    });
    let without_nu5 = regtest(Default::default());
    let scheduled = |net| NetworkUpgrade::Nu5.activation_height(net).is_some();
    assert!(scheduled(&without_nu6_3) && !scheduled(&without_nu5));
    let nu6_3_height = |net| NetworkUpgrade::Nu6_3.activation_height(net);
    assert_eq!(nu6_3_height(&without_nu6_3), None);
    assert!(nu6_3_height(&without_nu8).is_some());
    assert_eq!(NetworkUpgrade::Nu8.activation_height(&without_nu8), None);

    for (address, pools, height, paid) in [
        (ORCHARD, vec![], canopy, "no receiver"),
        (ORCHARD, vec![Sapling], canopy, "no receiver"),
        (SHIELDED, vec![Sapling], canopy, "no receiver"),
        (SHIELDED, vec![Orchard, Ironwood], canopy, "sapling"),
        (unified, vec![Sapling], canopy, "transparent"),
        (ORCHARD, vec![Orchard], before, "no receiver"),
        (ORCHARD, vec![Orchard], nu6_3, "ironwood"),
        (ORCHARD, vec![Ironwood], before, "orchard"),
        (ORCHARD, vec![Ironwood], nu6_3, "no receiver"),
        (SHIELDED, vec![Orchard, Sapling], before, "no receiver"),
        (unified, vec![Ironwood], before, "orchard"),
        (unified, vec![Orchard], before, "sapling"),
        (unified, vec![Orchard], nu6_3, "ironwood"),
        (unified, vec![Ironwood], nu6_3, "sapling"),
        (unified, vec![Sapling, Ironwood], nu6_3, "transparent"),
        (sapling_addr, vec![Orchard, Ironwood], nu6_3, "sapling"),
        (sapling_addr, vec![Sapling], nu6_3, "no receiver"),
    ] {
        let mut params = MinerParams::from(Address::decode(&net, address).unwrap());
        params.rejected_pools = pools.clone();
        let coinbase = TransactionTemplate::new_coinbase(&net, height, &params, Amount::zero());

        // The error names the pools, as the config does, when the address has a receiver that a
        // coinbase transaction at this height can pay without them.
        let orchard_pool = super::orchard_receiver_pool(&net, height);
        let sapling_pool = super::sapling_receiver_pool(&net, height);
        let names: Vec<_> = pools.iter().map(ToString::to_string).collect();
        assert_eq!(serde_json::json!(names), serde_json::json!(pools));
        let named = format!("rejected shielded pools ({})", names.join(", "));
        if let Err(error) = &coinbase {
            let is_named = error.to_string().contains(&named);
            assert_eq!(
                is_named,
                params.can_be_paid_outside(
                    &[],
                    orchard_pool,
                    sapling_pool,
                    super::coinbase_is_v7(&net, height)
                ),
                "{error}"
            );
        }

        // Startup judges the address as the coinbase pays it from the last network upgrade on.
        let last_net = match height {
            height if height == nu6_3 => &without_nu8,
            height if height == before => &without_nu6_3,
            _ => &without_nu5,
        };
        assert_eq!(
            params.has_receiver_outside(&pools, last_net),
            coinbase.is_ok(),
            "{address}, {pools:?}, {height:?}"
        );

        let tx: Result<Transaction, _> =
            coinbase.map(|tx| tx.data.as_ref().zcash_deserialize_into().unwrap());
        let paid_pool = match &tx {
            Err(_) => "no receiver",
            Ok(tx) if tx.has_sapling_shielded_data() => "sapling",
            Ok(tx) if tx.has_orchard_shielded_data() => "orchard",
            Ok(tx) if tx.has_ironwood_shielded_data() => "ironwood",
            Ok(_) => "transparent",
        };
        assert_eq!(paid_pool, paid, "{address}, {height:?}");

        // A coinbase that pays no shielded pool pays the address's transparent receiver: its
        // outputs are those of a coinbase for the transparent address alone. The default
        // transparent address is the transparent receiver of the default unified address.
        if let (Ok(tx), "transparent") = (&tx, paid) {
            let transparent = default_miner_address(net.kind(), &MinerAddressType::Transparent);
            let params = MinerParams::from(Address::decode(&net, transparent).unwrap());
            let expected: Transaction =
                TransactionTemplate::new_coinbase(&net, height, &params, Amount::zero())
                    .unwrap()
                    .data
                    .as_ref()
                    .zcash_deserialize_into()
                    .unwrap();
            assert_eq!(tx.outputs(), expected.outputs(), "{address}, {height:?}");
        }
    }
}

/// The coinbase skips each miner address receiver in a pool that is frozen at its height, like a
/// receiver in a rejected pool. It fails when no receiver is left, naming the frozen pools, the
/// rejected pools, or both, whichever it takes, and the startup warning names the lowest height
/// where that happens.
#[test]
fn coinbase_skips_receivers_in_frozen_pools() {
    use zebra_chain::parameters::ShieldedPoolFreezes;

    use super::ShieldedPool;

    // Unified addresses with only an Orchard receiver, and with an Orchard and a Sapling one.
    const ORCHARD: &str = "u1hmfjpqdxaec3mvqypl7fkqcy53u438csydljpuepsfs7jx6sjwyznuzlna8qsslj3tg6sn9ua4q653280aqv4m2fjd4csptwxq3fjpwy";
    const SHIELDED: &str = "u1447hfyu2pd04u5tpxzwt383pnvlvkscun86qjaduvpnk34w2j83usfuyd68s5l7h03x6q5hl0dncgl0js73h5wcw8phcurtp6mue5kegek20me0cql39xh666gn0pp2qv8lcdvvgsqwy5ameux6usxuq88ds0wht0kzu75275cg56cw2";

    let _init_guard = zebra_test::init();
    let net = Network::Mainnet;
    let nu6_3 = NetworkUpgrade::Nu6_3.activation_height(&net).unwrap();
    let nu8 = NetworkUpgrade::Nu8.activation_height(&net).unwrap();
    let before = nu6_3.previous().unwrap();
    let unified = default_miner_address(net.kind(), &MinerAddressType::Unified);

    // Each pool is frozen from NU6.3, and the Sapling pool is also frozen before it.
    let freezes = |pools: &[ShieldedPool]| {
        pools
            .iter()
            .fold(ShieldedPoolFreezes::default(), |freezes, pool| {
                let height = if *pool == Sapling { before } else { nu6_3 };
                freezes.with_configured_height(*pool, height)
            })
    };

    for (address, frozen, rejected, height, paid) in [
        (unified, vec![Ironwood], vec![], nu6_3, "sapling"),
        (
            unified,
            vec![Ironwood, Sapling],
            vec![],
            nu6_3,
            "transparent",
        ),
        (unified, vec![Sapling], vec![], before, "orchard"),
        (ORCHARD, vec![Ironwood], vec![], before, "orchard"),
        (ORCHARD, vec![Ironwood], vec![], nu6_3, "frozen"),
        // Neither the freeze nor the rejection leaves the address without a receiver alone, so
        // the error names both.
        (SHIELDED, vec![Sapling], vec![Orchard], before, "both"),
        (
            SHIELDED,
            vec![Sapling, Ironwood],
            vec![Orchard],
            nu6_3,
            "frozen",
        ),
        (SHIELDED, vec![Ironwood], vec![], nu6_3, "sapling"),
        (SHIELDED, vec![Ironwood], vec![Sapling], nu6_3, "both"),
        // The rejected pools leave no receiver without the freeze, so the error names only them.
        (
            SHIELDED,
            vec![Ironwood],
            vec![Sapling, Ironwood],
            nu6_3,
            "rejected",
        ),
        (SHIELDED, vec![Ironwood, Sapling], vec![], nu6_3, "frozen"),
    ] {
        let mut params = MinerParams::from(Address::decode(&net, address).unwrap());
        params.rejected_pools = rejected.clone();
        params.shielded_pool_freezes = freezes(&frozen);
        let coinbase = TransactionTemplate::new_coinbase(&net, height, &params, Amount::zero());

        let tx: Result<Transaction, _> =
            coinbase.map(|tx| tx.data.as_ref().zcash_deserialize_into().unwrap());
        let paid_pool = match &tx {
            Err(error)
                if error.to_string().contains("frozen shielded pools")
                    && error.to_string().contains("rejected shielded pools") =>
            {
                "both"
            }
            Err(error) if error.to_string().contains("frozen shielded pools") => "frozen",
            Err(error) if error.to_string().contains("rejected shielded pools") => "rejected",
            Err(error) => panic!("unexpected error: {error}"),
            Ok(tx) if tx.has_sapling_shielded_data() => "sapling",
            Ok(tx) if tx.has_orchard_shielded_data() => "orchard",
            Ok(tx) if tx.has_ironwood_shielded_data() => "ironwood",
            Ok(_) => "transparent",
        };
        assert_eq!(
            paid_pool, paid,
            "{address}, {frozen:?}, {rejected:?}, {height:?}"
        );
        if let Ok(tx) = &tx {
            assert_eq!(
                params.shielded_pool_freezes.frozen_pool_used_by(tx, height),
                None
            );
        }
    }

    // The startup warning names the lowest height where the frozen pools, alone or with the
    // rejected pools, leave the address without a receiver, and whether it takes the rejected pools.
    for (address, frozen, rejected, warning) in [
        (unified, vec![Sapling, Ironwood], vec![], None),
        (ORCHARD, vec![Sapling], vec![], None),
        (
            ORCHARD,
            vec![Ironwood],
            vec![],
            Some((nu6_3, vec![Ironwood], false)),
        ),
        // The freeze alone leaves the address without a receiver, so the rejection isn't needed.
        (
            ORCHARD,
            vec![Ironwood],
            vec![Sapling],
            Some((nu6_3, vec![Ironwood], false)),
        ),
        (
            ORCHARD,
            vec![Orchard],
            vec![],
            Some((before, vec![Orchard], false)),
        ),
        // Sapling remains payable until NU8 closes it to coinbase outputs.
        (
            SHIELDED,
            vec![Ironwood],
            vec![],
            Some((nu8, vec![Ironwood], false)),
        ),
        // Neither the freeze nor the rejection leaves the address without a receiver alone.
        (
            SHIELDED,
            vec![Ironwood],
            vec![Sapling],
            Some((nu6_3, vec![Ironwood], true)),
        ),
        // The rejection alone leaves the address without a receiver, which the startup check
        // refuses, so the freeze isn't the reason.
        (SHIELDED, vec![Ironwood], vec![Sapling, Ironwood], None),
        (
            SHIELDED,
            vec![Sapling, Ironwood],
            vec![],
            Some((nu6_3, vec![Sapling, Ironwood], false)),
        ),
    ] {
        let params = MinerParams::from(Address::decode(&net, address).unwrap());
        let frozen = match frozen.as_slice() {
            // The Orchard pool is frozen before NU6.3, from the Sapling freeze height.
            [Orchard] => ShieldedPoolFreezes::default().with_configured_height(Orchard, before),
            pools => freezes(pools),
        };
        assert_eq!(
            params.first_height_frozen_pools_leave_without_receiver(&net, &frozen, &rejected),
            warning,
            "{address}, {rejected:?}"
        );
    }

    // On Testnet, NU8 closes the Sapling pool to coinbase outputs after NU6.3. So an Ironwood
    // freeze from NU6.3 leaves an address with only Orchard and Sapling receivers without a
    // receiver from NU8, or from the freeze height when the Sapling pool is also rejected.
    let testnet = Network::new_default_testnet();
    let testnet_nu6_3 = NetworkUpgrade::Nu6_3.activation_height(&testnet).unwrap();
    let testnet_nu8 = NetworkUpgrade::Nu8.activation_height(&testnet).unwrap();
    let Some(Address::Unified(testnet_unified)) = Address::decode(
        &testnet,
        default_miner_address(testnet.kind(), &MinerAddressType::Unified),
    ) else {
        panic!("hard-coded Unified address is valid");
    };
    assert!(testnet_unified.orchard().is_some() && testnet_unified.sapling().is_some());
    let testnet_shielded = zcash_keys::address::UnifiedAddress::from_receivers(
        testnet_unified.orchard().cloned(),
        testnet_unified.sapling().cloned(),
        None,
        None,
        None,
    )
    .expect("the address has a receiver");
    let params = MinerParams::from(Address::Unified(Box::new(testnet_shielded)));
    let frozen = ShieldedPoolFreezes::default().with_configured_height(Ironwood, testnet_nu6_3);

    for (rejected, warning) in [
        (vec![], Some((testnet_nu8, vec![Ironwood], false))),
        (vec![Sapling], Some((testnet_nu6_3, vec![Ironwood], true))),
    ] {
        assert_eq!(
            params.first_height_frozen_pools_leave_without_receiver(&testnet, &frozen, &rejected),
            warning,
            "{rejected:?}"
        );
    }
}

/// From NU8, ZIP 219 forbids Sapling outputs in coinbase transactions. The coinbase skips a Sapling
/// receiver from NU8, and fails with an error that names ZIP 219 when the miner address has no
/// other receiver. Startup refuses such an address on a network that schedules NU8.
#[test]
fn coinbase_skips_sapling_receivers_from_nu8() {
    use zcash_keys::address::UnifiedAddress;
    use zebra_chain::parameters::test_networks;

    let _init_guard = zebra_test::init();
    let heights = |nu8| ConfiguredActivationHeights {
        nu7: Some(5),
        nu8,
        ..Default::default()
    };
    let net = test_networks::with_activations(heights(Some(10)));
    let without_nu8 = test_networks::with_activations(heights(None));
    let nu8 = NetworkUpgrade::Nu8.activation_height(&net).unwrap();
    let before = nu8.previous().unwrap();

    let decode = |addr_type| Address::decode(&net, default_miner_address(net.kind(), addr_type));
    let sapling_addr = decode(&MinerAddressType::Sapling).expect("hard-coded address is valid");
    let Some(Address::Unified(unified)) = decode(&MinerAddressType::Unified) else {
        panic!("hard-coded Unified address is valid");
    };
    let sapling = unified.sapling().cloned();
    let transparent = unified
        .transparent()
        .and_then(zcash_keys::address::TransparentReceiver::legacy)
        .cloned();
    assert!(sapling.is_some() && transparent.is_some() && unified.orchard().is_some());
    let unified_with = |sapling, transparent| {
        Address::Unified(Box::new(
            UnifiedAddress::from_receivers(None, sapling, transparent, None, None)
                .expect("the address has a receiver"),
        ))
    };
    let sapling_ua = unified_with(sapling, None);
    let sapling_transparent_ua = unified_with(sapling, transparent);

    for (address, height, paid) in [
        (&sapling_addr, before, "sapling"),
        (&sapling_addr, nu8, "no receiver"),
        (&sapling_ua, nu8, "no receiver"),
        (&sapling_transparent_ua, before, "sapling"),
        (&sapling_transparent_ua, nu8, "transparent"),
    ] {
        let params = MinerParams::from(address.clone());
        let coinbase = TransactionTemplate::new_coinbase(&net, height, &params, Amount::zero());
        if let Err(error) = &coinbase {
            assert!(error.to_string().contains("(ZIP 219)"), "{error}");
        }

        let tx: Result<Transaction, _> =
            coinbase.map(|tx| tx.data.as_ref().zcash_deserialize_into().unwrap());
        let paid_pool = match &tx {
            Err(_) => "no receiver",
            Ok(tx) if tx.has_sapling_shielded_data() => "sapling",
            Ok(tx) if tx.has_orchard_shielded_data() || tx.has_ironwood_shielded_data() => {
                "orchard"
            }
            Ok(_) => "transparent",
        };
        assert_eq!(paid_pool, paid, "{height:?}");
    }

    let full_ua = Address::Unified(unified);
    for (address, is_sapling_only) in [
        (&sapling_addr, true),
        (&sapling_ua, true),
        (&sapling_transparent_ua, false),
        (&full_ua, false),
    ] {
        let params = MinerParams::from(address.clone());
        assert_eq!(params.is_sapling_only(&net), is_sapling_only);
        assert_eq!(params.has_receiver_outside(&[], &net), !is_sapling_only);
        // A network that never schedules NU8 always pays a Sapling receiver.
        assert!(!params.is_sapling_only(&without_nu8));
        assert!(params.has_receiver_outside(&[], &without_nu8));
    }
}

/// Coinbase fee metadata reports the value collected, with ZIP 235 rounded once per block.
#[test]
fn coinbase_fee_metadata_matches_collected_fees() {
    use zcash_transparent::address::TransparentAddress;
    use zebra_chain::parameters::{subsidy::scheduled_block_subsidy, testnet::RegtestParameters};

    let _init_guard = zebra_test::init();
    let net = Network::new_regtest(RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu6_3: Some(1),
            nu7: Some(10),
            ..Default::default()
        },
        nsm_reissuance_height: Some(Height(12)),
        ..Default::default()
    });
    let miner = MinerParams::from(Address::from(TransparentAddress::PublicKeyHash([0x7e; 20])));
    for height in [Height(9), Height(10)] {
        let subsidy = scheduled_block_subsidy(height, &net).unwrap().zatoshis();
        // 20,002 can be two 10,001-zatoshi fees: per-transaction rounding would yield 8,002.
        for (gross, after_nu7) in [(0, 0), (1, 1), (2, 1), (10_000, 4_000), (20_002, 8_001)] {
            let collected = if height == Height(9) {
                gross
            } else {
                after_nu7
            };
            let template =
                TransactionTemplate::new_coinbase(&net, height, &miner, gross.try_into().unwrap())
                    .unwrap();
            let coinbase: Transaction = template.data.as_ref().zcash_deserialize_into().unwrap();
            let paid = coinbase
                .outputs()
                .iter()
                .map(|output| output.value.zatoshis())
                .sum::<i64>();
            assert_eq!(paid - subsidy, collected);
            assert_eq!(template.fee.zatoshis(), -collected);
        }
    }
}

/// From the NSM reissuance height, the coinbase pays the block subsidy computed
/// from the parent block's chain value pools, and can't be built without them.
#[test]
fn coinbase_pays_nsm_subsidy() {
    use zcash_transparent::address::TransparentAddress;
    use zebra_chain::{
        amount::NonNegative,
        parameters::{
            subsidy::{additional_block_subsidy, nsm_fee_contribution, scheduled_block_subsidy},
            testnet::RegtestParameters,
        },
    };
    use zebra_consensus::error::TransactionError;

    use super::CoinbaseCache;

    let _init_guard = zebra_test::init();

    let initial_seed = Amount::<NonNegative>::try_from(2_000_000_000u64).unwrap();
    let net = Network::new_regtest(RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu5: Some(1),
            nu6: Some(1),
            nu6_3: Some(1),
            nu7: Some(10),
            ..Default::default()
        },
        initial_nsm_value_balance: Some(initial_seed),
        nsm_reissuance_height: Some(Height(10)),
        ..Default::default()
    });
    let miner_params =
        MinerParams::from(Address::from(TransparentAddress::PublicKeyHash([0x7e; 20])));
    let fee = Amount::<NonNegative>::try_from(1_000).unwrap();

    let miner_output = |height, parent_nsm_value_balance| {
        let template = TransactionTemplate::new_coinbase_with_parent_pools(
            &net,
            height,
            &miner_params,
            fee,
            parent_nsm_value_balance,
        )
        .expect("valid coinbase tx");
        let coinbase: Transaction = template.data.as_ref().zcash_deserialize_into().unwrap();
        assert_eq!(coinbase.outputs().len(), 1);
        coinbase.outputs()[0].value()
    };

    let height = Height(12);
    let nsm_value_balance = Amount::<NonNegative>::try_from(1_000_000_000_i64).unwrap();

    // Before activation, the parent's NSM value balance doesn't affect the coinbase.
    let before = Height(9);
    let scheduled = (scheduled_block_subsidy(before, &net).unwrap() + fee).unwrap();
    assert_eq!(miner_output(before, None), scheduled);
    assert_eq!(miner_output(before, Some(nsm_value_balance)), scheduled);
    // The explicit seed is available at activation even though the stored parent balance is zero.
    let activation = Height(10);
    let activation_subsidy = (scheduled_block_subsidy(activation, &net).unwrap()
        + additional_block_subsidy(activation, &net, initial_seed))
    .unwrap();
    assert_eq!(
        miner_output(activation, Some(Amount::zero())),
        (activation_subsidy + Amount::try_from(400).unwrap()).unwrap(),
    );

    let subsidy = (scheduled_block_subsidy(height, &net).unwrap()
        + additional_block_subsidy(height, &net, nsm_value_balance))
    .unwrap();
    // From NU7 activation the miner gets only the fees ZIP 235 leaves in circulation.
    let miner_fees = (fee - nsm_fee_contribution(height, &net, fee)).unwrap();
    assert_eq!(miner_fees, Amount::<NonNegative>::try_from(400).unwrap());
    assert_eq!(
        miner_output(height, Some(nsm_value_balance)),
        (subsidy + miner_fees).unwrap()
    );

    assert!(matches!(
        TransactionTemplate::new_coinbase(&net, height, &miner_params, fee),
        Err(TransactionError::Subsidy(_))
    ));

    // The coinbase cache doesn't reuse a coinbase built after a different parent.
    let coinbase = TransactionTemplate::new_coinbase_with_parent_pools(
        &net,
        height,
        &miner_params,
        fee,
        Some(nsm_value_balance),
    )
    .unwrap();
    let cache = CoinbaseCache::default();
    cache.store(height, fee, Some(nsm_value_balance), coinbase.clone());
    assert_eq!(
        cache.get(height, fee, Some(nsm_value_balance)),
        Some(coinbase)
    );
    assert!(cache.get(height, fee, Some(Amount::zero())).is_none());
}

/// The offset of the nonce in a serialized block header: it follows the version, the previous
/// block hash, the Merkle root, the block commitments, the time and the difficulty threshold.
const HEADER_NONCE_OFFSET: usize = 4 + 32 + 32 + 32 + 4 + 4;

/// Returns the bytes of a block with several transactions.
fn proposal_bytes() -> Vec<u8> {
    zebra_test::vectors::BLOCK_MAINNET_1687107_BYTES.to_vec()
}

/// A solved block gets the decoded transactions of the validated proposal with the same
/// transaction bytes, and is the block that the decoder returns for its bytes.
#[test]
fn solved_block_reuses_validated_proposal_transactions() {
    use std::sync::Arc;

    use zebra_chain::block::Block;

    use super::proposal::ProposalTransactions;

    let _init_guard = zebra_test::init();

    let proposal_bytes = proposal_bytes();
    let proposal: Arc<Block> = proposal_bytes
        .zcash_deserialize_into()
        .expect("the test vector is a valid block");
    assert!(proposal.transactions.len() > 1);

    let proposals = ProposalTransactions::default();
    assert_eq!(
        proposals.block_with_validated_transactions(&proposal_bytes),
        None,
        "a block that wasn't validated as a proposal is left for the decoder",
    );

    proposals.insert(proposal.clone(), &proposal_bytes);

    // Solving a proposal only changes the nonce and solution in its header.
    let mut solved_bytes = proposal_bytes.clone();
    solved_bytes[HEADER_NONCE_OFFSET] ^= 1;

    let solved = proposals
        .block_with_validated_transactions(&solved_bytes)
        .expect("a solved block has the transaction bytes of its proposal");
    let decoded: Block = solved_bytes
        .zcash_deserialize_into()
        .expect("only the nonce changed");

    assert_eq!(solved, decoded);
    assert_ne!(solved.hash(), proposal.hash());
    assert!(
        solved
            .transactions
            .iter()
            .zip(&proposal.transactions)
            .all(|(solved, proposal)| Arc::ptr_eq(solved, proposal)),
        "the proposal's transactions are reused rather than decoded again",
    );
}

/// Bytes that differ from a validated proposal after the header are left for the decoder, so
/// their transactions are never assumed.
#[test]
fn solved_block_requires_the_exact_transaction_bytes() {
    use std::sync::Arc;

    use zebra_chain::block::{Block, MAX_BLOCK_BYTES};

    use super::proposal::ProposalTransactions;

    let _init_guard = zebra_test::init();

    let proposal_bytes = proposal_bytes();
    let proposal: Arc<Block> = proposal_bytes
        .zcash_deserialize_into()
        .expect("the test vector is a valid block");

    let proposals = ProposalTransactions::default();
    proposals.insert(proposal.clone(), &proposal_bytes);

    let mut changed_transaction = proposal_bytes.clone();
    *changed_transaction.last_mut().expect("a block has bytes") ^= 1;
    assert_eq!(
        proposals.block_with_validated_transactions(&changed_transaction),
        None
    );

    let missing_byte = &proposal_bytes[..proposal_bytes.len() - 1];
    assert_eq!(
        proposals.block_with_validated_transactions(missing_byte),
        None
    );

    let mut extra_byte = proposal_bytes.clone();
    extra_byte.push(0);
    assert_eq!(
        proposals.block_with_validated_transactions(&extra_byte),
        None
    );

    let header_only = &proposal_bytes[..HEADER_NONCE_OFFSET];
    assert_eq!(
        proposals.block_with_validated_transactions(header_only),
        None
    );
    assert_eq!(proposals.block_with_validated_transactions(&[]), None);

    // The decoder rejects bytes past the block size limit, so they are left for it, even when
    // they match a proposal that was kept with them.
    let mut oversized = proposal_bytes.clone();
    oversized.resize(
        usize::try_from(MAX_BLOCK_BYTES).expect("the block size limit fits in memory") + 1,
        0,
    );
    proposals.insert(proposal, &oversized);
    assert_eq!(
        proposals.block_with_validated_transactions(&oversized),
        None
    );
}

/// Only the latest validated proposals are kept.
#[test]
fn proposal_transactions_are_bounded() {
    use std::sync::Arc;

    use zebra_chain::block::Block;

    use super::proposal::{ProposalTransactions, MAX_PROPOSAL_TRANSACTIONS};

    let _init_guard = zebra_test::init();

    let proposal_bytes = proposal_bytes();
    let proposal: Arc<Block> = proposal_bytes
        .zcash_deserialize_into()
        .expect("the test vector is a valid block");

    // Bytes after the block make each proposal's transaction bytes different.
    let proposal_with_suffix = |suffix: u8| {
        let mut bytes = proposal_bytes.clone();
        bytes.push(suffix);
        bytes
    };

    let proposals = ProposalTransactions::default();
    for suffix in 0..=MAX_PROPOSAL_TRANSACTIONS {
        let suffix = u8::try_from(suffix).expect("the proposal limit is small");
        proposals.insert(proposal.clone(), &proposal_with_suffix(suffix));
        // Keeping the same proposal again doesn't use another slot.
        proposals.insert(proposal.clone(), &proposal_with_suffix(suffix));
    }

    assert_eq!(
        proposals.block_with_validated_transactions(&proposal_with_suffix(0)),
        None
    );
    for suffix in 1..=MAX_PROPOSAL_TRANSACTIONS {
        let suffix = u8::try_from(suffix).expect("the proposal limit is small");
        assert!(proposals
            .block_with_validated_transactions(&proposal_with_suffix(suffix))
            .is_some());
    }

    // A proposal that is validated again is the latest one again, so the next proposal replaces
    // another one.
    proposals.insert(proposal.clone(), &proposal_with_suffix(1));
    proposals.insert(proposal, &proposal_with_suffix(0));

    assert!(proposals
        .block_with_validated_transactions(&proposal_with_suffix(1))
        .is_some());
    assert_eq!(
        proposals.block_with_validated_transactions(&proposal_with_suffix(2)),
        None
    );
}

/// From NU8, a coinbase transaction pays a post-quantum (PQ) P2SH receiver ([ZIP 273]) with a PQ
/// output in its V7 transparent bundle ([ZIP 248]). It pays an Orchard receiver beside one first,
/// and pays the PQ receiver when the Orchard receiver's pool is rejected. Before NU8, it can't pay
/// one, and fails with an error that names ZIP 273 when the miner address has no other receiver.
/// A miner address whose PQ receiver has a scheme that consensus rules don't define is invalid.
///
/// The Orchard receiver's output needs a proof. The workspace `dev` profile optimizes the proving
/// crates, so this test runs without `--release`.
///
/// [ZIP 248]: https://zips.z.cash/zip-0248
/// [ZIP 273]: https://zips.z.cash/zip-0273
#[test]
fn miner_addresses_with_a_pq_receiver_are_paid_from_nu8() {
    use zcash_address::{
        unified::{self, Container, Encoding, PqP2shReceiver, PqScheme, Receiver, Revision},
        ZcashAddress,
    };
    use zcash_transparent::address::TransparentAddress;
    use zebra_chain::{
        parameters::test_networks,
        transparent::{self, PqFormat, PqLock},
    };

    use crate::config::mining::Config;

    let _init_guard = zebra_test::init();

    let heights = |nu8| ConfiguredActivationHeights {
        nu7: Some(5),
        nu8,
        ..Default::default()
    };
    let net = test_networks::with_activations(heights(Some(10)));
    let without_nu8 = test_networks::with_activations(heights(None));
    let nu8 = NetworkUpgrade::Nu8.activation_height(&net).unwrap();
    let before = nu8.previous().unwrap();

    let (network_type, _, default_ua) = unified::Address::decode(default_miner_address(
        net.kind(),
        &MinerAddressType::Unified,
    ))
    .expect("the default Unified miner address decodes");
    let orchard = default_ua
        .items()
        .into_iter()
        .find(|item| matches!(item, Receiver::Orchard(_)))
        .expect("the default Unified miner address has an Orchard receiver");
    let commitment = [7; 32];
    let pq = |scheme| Receiver::PqP2sh(PqP2shReceiver::from_parts(scheme, commitment));
    let encode = |items: Vec<Receiver>| {
        unified::Address::try_from_items(
            Revision::R2,
            items.into_iter().map(unified::Uitem::Data).collect(),
        )
        .expect("the items make a valid Unified Address")
        .encode(&network_type)
    };
    let params = |encoded: &str| {
        let address: ZcashAddress = encoded.parse().expect("the address parses");
        MinerParams::new(
            &net,
            Config {
                miner_address: Some(address),
                ..Default::default()
            },
        )
    };

    let pq_only = params(&encode(vec![pq(PqScheme::BONSAI)])).expect("Bonsai is defined");
    let orchard_and_pq =
        params(&encode(vec![orchard, pq(PqScheme::BONSAI)])).expect("Bonsai is defined");
    let lock = PqLock {
        format: PqFormat::ZERO,
        scheme: transparent::PqScheme::BONSAI,
        commitment,
    };
    assert_eq!(pq_only.pq_receiver(), Some(lock));
    assert_eq!(orchard_and_pq.pq_receiver(), Some(lock));

    // Consensus rules define no scheme but Bonsai, so an output that pays another one is invalid.
    let error = params(&encode(vec![pq(PqScheme::from_u8(2))]))
        .expect_err("scheme 2 isn't defined")
        .to_string();
    assert!(error.contains("signature scheme"), "{error}");

    // Startup judges the address as the coinbase pays it from NU8 on.
    assert!(!pq_only.can_be_paid_outside(&[], Some(Ironwood), Some(Sapling), false));
    assert!(pq_only.can_be_paid_outside(&[], Some(Ironwood), None, true));
    assert!(pq_only.has_receiver_outside(&[], &net));
    assert!(!pq_only.has_receiver_outside(&[], &without_nu8));
    assert!(!pq_only.has_shielded_component());
    assert!(orchard_and_pq.has_receiver_outside(&[Ironwood], &net));
    assert!(!orchard_and_pq.has_receiver_outside(&[Ironwood], &without_nu8));
    assert!(orchard_and_pq.has_shielded_component());

    let coinbase = |params: &MinerParams, height| {
        TransactionTemplate::new_coinbase(&net, height, params, Amount::zero()).map(|template| {
            template
                .data
                .as_ref()
                .zcash_deserialize_into::<Transaction>()
                .expect("the coinbase transaction deserializes")
        })
    };
    let with_rejected = |params: &MinerParams, pools: Vec<_>| {
        let mut params = params.clone();
        params.rejected_pools = pools;
        params
    };

    // Before NU8, the coinbase can't pay the PQ receiver.
    let error = coinbase(&pq_only, before).expect_err("no V7 coinbase before NU8");
    assert!(error.to_string().contains("(ZIP 273)"), "{error}");
    let error = coinbase(&with_rejected(&orchard_and_pq, vec![Ironwood]), before)
        .expect_err("no V7 coinbase before NU8");
    assert!(
        error
            .to_string()
            .contains("rejected shielded pools (ironwood)"),
        "{error}"
    );

    // From NU8, the coinbase pays the PQ receiver what it would pay a transparent address.
    let miner = TransparentAddress::PublicKeyHash([0x7e; 20]);
    let miner_script = transparent::Address::from_pub_key_hash(net.kind(), [0x7e; 20]).script();
    let transparent_coinbase = coinbase(&MinerParams::from(Address::from(miner)), nu8)
        .expect("a coinbase can pay a transparent address");
    let (miner_outputs, other_outputs): (Vec<_>, Vec<_>) = transparent_coinbase
        .outputs()
        .into_iter()
        .partition(|output| output.lock_script == miner_script);
    let [miner_output] = &miner_outputs[..] else {
        panic!("the coinbase pays the transparent address once");
    };

    for params in [&pq_only, &with_rejected(&orchard_and_pq, vec![Ironwood])] {
        let pq_coinbase = coinbase(params, nu8).expect("a V7 coinbase can pay a PQ receiver");
        assert_eq!(pq_coinbase.version(), 7);
        assert!(!pq_coinbase.has_ironwood_shielded_data());
        assert_eq!(pq_coinbase.outputs(), other_outputs);
        assert_eq!(
            pq_coinbase.pq_outputs(),
            [transparent::PqOutput::new(miner_output.value(), lock)],
        );
    }

    // An Orchard receiver beside the PQ receiver is paid first, into the Ironwood pool.
    let shielded_coinbase = coinbase(&orchard_and_pq, nu8).expect("a coinbase can pay Ironwood");
    assert!(shielded_coinbase.has_ironwood_shielded_data());
    assert!(shielded_coinbase.pq_outputs().is_empty());
}
