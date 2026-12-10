//! Properties of the chain-info and block responses.

use proptest::prelude::*;
use serde_json::Value;
use zebra_chain::{
    block::{Hash, Height},
    block_info::BlockInfo,
    parameters::Network,
    serialization::ZcashDeserializeInto,
};

use super::super::vectors::getblock_with_block_info;
use super::{assert_amount, balance_strategy, read_chain_info, state_balances, POOL_IDS};
use crate::methods::GetBlockchainInfoResponse;

proptest! {
    /// Tip balances preserve every issued pool and exclude NSM from the supply sum.
    #[test]
    fn issued_pool_balances_match_state(
        values in prop::array::uniform8(balance_strategy()),
        network in any::<Network>(),
        // The RPC needs a representable successor for the next consensus branch.
        height in 1..=Height::MAX_AS_U32 - 1,
        hash in any::<[u8; 32]>(),
        size in any::<u64>(),
        target in 1..=u32::MAX,
    ) {
        let (runtime, _guard) = zebra_test::init_async();

        let response = runtime.block_on(
            read_chain_info(
                network,
                Height(height),
                Hash(hash),
                size,
                target,
                state_balances(values),
            ),
        );

        let json = serde_json::to_value(response).unwrap();
        let pools = json["valuePools"].as_array().unwrap();

        prop_assert_eq!(pools.len(), POOL_IDS.len());

        for ((entry, id), amount) in pools.iter().zip(POOL_IDS).zip(values) {
            prop_assert_eq!(&entry["id"], id);
            assert_amount(entry, "chainValue", "chainValueZat", amount);
            prop_assert_eq!(&entry["monitored"], amount != 0);
            prop_assert!(entry.get("valueDelta").is_none());
            prop_assert!(entry.get("valueDeltaZat").is_none());
        }

        assert_amount(
            &json["chainSupply"],
            "chainValue",
            "chainValueZat",
            values[..7].iter().sum(),
        );
        assert_amount(&json["nsmValueBalance"], "chainValue", "chainValueZat", values[7]);
    }

    /// A block retains both lockbox balances when its parent's records are unavailable.
    #[test]
    fn lockbox_balances_without_parent(
        fdldf in balance_strategy(),
        deferred in balance_strategy(),
    ) {
        let (runtime, _guard) = zebra_test::init_async();

        let child_block_info = block_info_with_balances(fdldf, deferred);

        let pools = runtime.block_on(query_block_value_pools(None, child_block_info));

        for (id, expected) in [("fdldf", fdldf), ("lockbox", deferred)] {
            let entry = pools.iter().find(|entry| entry["id"] == id).unwrap();

            assert_amount(entry, "chainValue", "chainValueZat", expected);
            prop_assert!(entry.get("valueDelta").is_none());
            prop_assert!(entry.get("valueDeltaZat").is_none());
        }
    }

    /// A known parent gives each lockbox its own delta, including a known zero.
    #[test]
    fn lockbox_deltas_with_parent(
        fdldf in balance_strategy(),
        deferred in balance_strategy(),
        deposit in balance_strategy(),
        deferred_deposit in balance_strategy(),
    ) {
        let (runtime, _guard) = zebra_test::init_async();

        let parent_block_info = block_info_with_balances(fdldf, deferred);
        let child_block_info =
            block_info_with_balances(fdldf + deposit, deferred + deferred_deposit);

        let pools = runtime.block_on(
            query_block_value_pools(Some(parent_block_info), child_block_info),
        );

        for (id, balance, change) in [
            ("fdldf", fdldf + deposit, deposit),
            ("lockbox", deferred + deferred_deposit, deferred_deposit),
        ] {
            let entry = pools.iter().find(|entry| entry["id"] == id).unwrap();

            assert_amount(entry, "chainValue", "chainValueZat", balance);
            assert_amount(entry, "valueDelta", "valueDeltaZat", change);
        }
    }

    /// A seven-pool response survives the public JSON codec with its wire order intact.
    #[test]
    fn chain_info_round_trip(response in any::<GetBlockchainInfoResponse>()) {
        let _guard = zebra_test::init();

        let encoded = serde_json::to_vec(&response)?;
        let decoded: GetBlockchainInfoResponse = serde_json::from_slice(&encoded)?;

        prop_assert_eq!(&decoded, &response);

        let json: Value = serde_json::from_slice(&encoded)?;
        let pools = json["valuePools"].as_array().unwrap();

        prop_assert_eq!(pools.len(), POOL_IDS.len());

        for ((entry, id), original) in pools.iter().zip(POOL_IDS).zip(response.value_pools()) {
            prop_assert_eq!(&entry["id"], id);
            prop_assert_eq!(&entry["chainValueZat"], original.chain_value_zat().zatoshis());
        }
    }
}

/// Returns a block's stored balances in the two lockboxes.
fn block_info_with_balances(fdldf: u32, deferred: u32) -> BlockInfo {
    BlockInfo::new(state_balances([0, 0, 0, 0, deferred, 0, fdldf, 0]), 0)
}

/// Queries a non-genesis block so a missing parent represents unknown deltas.
async fn query_block_value_pools(
    parent_block_info: Option<BlockInfo>,
    child_block_info: BlockInfo,
) -> Vec<Value> {
    let block = zebra_test::vectors::BLOCK_MAINNET_1_BYTES
        .zcash_deserialize_into()
        .unwrap();

    let response =
        getblock_with_block_info(block, 1, Height(1), parent_block_info, child_block_info).await;

    response
        .value_pools
        .unwrap()
        .iter()
        .map(|pool| serde_json::to_value(pool).unwrap())
        .collect()
}
