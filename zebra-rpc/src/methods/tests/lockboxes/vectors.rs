//! Fixed vectors for lockbox RPC responses.

use zebra_chain::{
    block::{Hash, Height},
    parameters::Network,
};

use super::{assert_amount, read_chain_info, state_balances, POOL_IDS};

/// Distinct balances pin the wire units, pool identity, and issued supply.
#[tokio::test]
async fn chain_info_reports_distinct_pool_balances() {
    let _guard = zebra_test::init();

    let values = [3, 4, 5, 2, 100_000_000, 6, 1, 7];

    let response = read_chain_info(
        Network::Mainnet,
        Height(1),
        Hash([1; 32]),
        0,
        1,
        state_balances(values),
    )
    .await;

    let json = serde_json::to_value(response).unwrap();
    let pools = json["valuePools"].as_array().unwrap();

    assert_eq!(pools.len(), POOL_IDS.len());

    for ((entry, id), amount) in pools.iter().zip(POOL_IDS).zip(values) {
        assert_eq!(entry["id"], id);
        assert_amount(entry, "chainValue", "chainValueZat", amount);
    }

    assert_amount(
        &json["chainSupply"],
        "chainValue",
        "chainValueZat",
        100_000_021,
    );
    assert_amount(&json["nsmValueBalance"], "chainValue", "chainValueZat", 7);
}
