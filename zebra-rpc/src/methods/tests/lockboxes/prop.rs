//! Properties of the chain-info and block responses.

use proptest::prelude::*;
use zebra_chain::{
    block::{Hash, Height},
    parameters::Network,
};

use super::{assert_amount, balance_strategy, read_chain_info, state_balances, POOL_IDS};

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
}
