//! Tests for reporting the issued pools and their changes through RPC.

mod arbitrary;
mod prop;
mod vectors;

use proptest::prelude::*;
use serde_json::Value;
use zebra_chain::{
    amount::NonNegative,
    block::{Hash, Height},
    chain_tip::NoChainTip,
    parameters::Network,
    serialization::DateTime32,
    value_balance::ValueBalance,
    work::difficulty::{ExpandedDifficulty, U256},
};
use zebra_state::{GetBlockTemplateChainInfo, ReadRequest, ReadResponse};

use super::prop::mock_services;
use crate::methods::{GetBlockchainInfoResponse, RpcServer};

const POOL_IDS: [&str; 7] = [
    "transparent",
    "sprout",
    "sapling",
    "orchard",
    "lockbox",
    "ironwood",
    "fdldf",
];

/// Generates pool balances small enough for their sum to fit in issued supply.
fn balance_strategy() -> impl Strategy<Value = u32> + Clone {
    prop_oneof![
        Just(0),
        Just(1),
        Just(99_999_999),
        Just(100_000_001),
        0..=200_000_000_u32
    ]
}

/// Constructs state balances from the seven issued pools in wire order, followed by NSM.
fn state_balances(values: [u32; 8]) -> ValueBalance<NonNegative> {
    let [transparent, sprout, sapling, orchard, deferred, ironwood, fdldf, nsm] =
        values.map(|value| i64::from(value).try_into().unwrap());

    let mut balances = ValueBalance::from_transparent_amount(transparent);

    balances.set_sprout_value_balance(ValueBalance::from_sprout_amount(sprout));
    balances.set_sapling_value_balance(ValueBalance::from_sapling_amount(sapling));
    balances.set_orchard_value_balance(ValueBalance::from_orchard_amount(orchard));
    balances.set_deferred_amount(deferred);
    balances.set_ironwood_value_balance(ValueBalance::from_ironwood_amount(ironwood));
    balances.set_fdldf_amount(fdldf);
    balances.set_nsm_amount(nsm);

    balances
}

/// Reads chain info from a mock state that supplies the requested tip and balances.
async fn read_chain_info(
    network: Network,
    tip_height: Height,
    tip_hash: Hash,
    size: u64,
    target: u32,
    balances: ValueBalance<NonNegative>,
) -> GetBlockchainInfoResponse {
    let (_mempool, mut state, rpc, _queue) = mock_services(network, NoChainTip);
    let now = DateTime32::now();

    let requests = async {
        state
            .expect_request(ReadRequest::UsageInfo)
            .await
            .unwrap()
            .respond(ReadResponse::UsageInfo(size));

        state
            .expect_request(ReadRequest::TipPoolValues)
            .await
            .unwrap()
            .respond(ReadResponse::TipPoolValues {
                tip_height,
                tip_hash,
                value_balance: balances,
            });

        state
            .expect_request(ReadRequest::ChainInfo)
            .await
            .unwrap()
            .respond(ReadResponse::ChainInfo(GetBlockTemplateChainInfo {
                tip_height,
                tip_hash,
                chain_history_root: None,
                expected_difficulty: ExpandedDifficulty::from(U256::from(target)).to_compact(),
                cur_time: now,
                min_time: now,
                max_time: now,
                chain_value_pools: balances,
            }));
    };

    let (response, ()) = tokio::join!(rpc.get_blockchain_info(), requests);

    response.unwrap()
}

/// Checks integer and decimal RPC amounts against a zatoshi input.
fn assert_amount(entry: &Value, zec_key: &str, zat_key: &str, amount: u32) {
    assert_eq!(entry[zat_key], amount);
    assert_eq!(
        entry[zec_key].as_f64(),
        Some(f64::from(amount) / 100_000_000.0)
    );
}
