//! Fixed vectors for lockbox RPC responses.

use serde_json::json;
use zebra_chain::{
    block::{Hash, Height},
    block_info::BlockInfo,
    chain_tip::NoChainTip,
    parameters::{
        subsidy::{
            scheduled_block_subsidy,
            FundingStreamReceiver::{Deferred, FutureDevAndLegalDefenseFund, MajorGrants},
        },
        testnet::{
            ConfiguredActivationHeights, ConfiguredFundingStreamRecipient,
            ConfiguredFundingStreams, RegtestParameters,
        },
        Network, NetworkKind,
    },
    transparent,
    value_balance::ValueBalance,
};

use super::super::prop::mock_services;
use super::{assert_amount, read_chain_info, state_balances, POOL_IDS};
use crate::methods::RpcServer;
use zebra_state::{ReadRequest, ReadResponse};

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

/// The subsidy RPC transfers the ZCG share to FDLDF at NU8 and stops at expiry.
#[tokio::test]
async fn block_subsidy_reports_fdldf_at_the_handoff() {
    let _guard = zebra_test::init();

    let address = transparent::Address::from_script_hash(NetworkKind::Testnet, [9; 20]);
    let deferred = ConfiguredFundingStreamRecipient {
        numerator: 12,
        ..ConfiguredFundingStreamRecipient::new_for(Deferred)
    };

    let network = Network::new_regtest(RegtestParameters {
        activation_heights: ConfiguredActivationHeights {
            nu7: Some(1),
            nu8: Some(10),
            ..Default::default()
        },
        nsm_reissuance_height: Some(Height(10)),
        funding_streams: Some(vec![
            ConfiguredFundingStreams {
                height_range: Some(Height(9)..Height(10)),
                recipients: Some(vec![
                    ConfiguredFundingStreamRecipient {
                        receiver: MajorGrants,
                        numerator: 8,
                        addresses: Some(vec![address.to_string()]),
                    },
                    deferred.clone(),
                ]),
            },
            ConfiguredFundingStreams {
                height_range: Some(Height(10)..Height(13)),
                recipients: Some(vec![
                    ConfiguredFundingStreamRecipient {
                        numerator: 8,
                        ..ConfiguredFundingStreamRecipient::new_for(FutureDevAndLegalDefenseFund)
                    },
                    deferred,
                ]),
            },
        ]),
        ..Default::default()
    });

    let (_mempool, mut state, rpc, _queue) = mock_services(network.clone(), NoChainTip);

    for height in [9, 10, 12, 13] {
        let subsidy = u64::from(scheduled_block_subsidy(Height(height), &network).unwrap());
        let grants = subsidy * 8 / 100;
        let deferred = subsidy * 12 / 100;

        let parent_block_info_request = async {
            if height >= 10 {
                state
                    .expect_request(ReadRequest::BlockInfo(Height(height - 1).into()))
                    .await
                    .unwrap()
                    .respond(ReadResponse::BlockInfo(Some(BlockInfo::new(
                        ValueBalance::zero(),
                        0,
                    ))));
            }
        };

        let (response, ()) = tokio::join!(
            rpc.get_block_subsidy(Some(height)),
            parent_block_info_request
        );
        let response = response.unwrap();

        let json = serde_json::to_value(&response).unwrap();

        let (funding_total, lockbox_total) = match height {
            9 => {
                let funding_streams = response.funding_streams();

                assert_eq!(funding_streams.len(), 1);
                assert_eq!(funding_streams[0].recipient, "Zcash Community Grants NU6");
                assert_eq!(funding_streams[0].address, Some(address));
                assert_eq!(
                    funding_streams[0].specification,
                    "https://zips.z.cash/zip-1015"
                );
                assert_eq!(u64::from(funding_streams[0].value_zat), grants);
                assert_eq!(response.lockbox_streams().len(), 1);

                (grants, deferred)
            }
            10 | 12 => {
                assert_eq!(json["fundingstreams"], json!([]));

                let lockbox_streams = response.lockbox_streams();

                assert_eq!(lockbox_streams.len(), 2);
                assert_eq!(
                    lockbox_streams[1].recipient,
                    "Future Dev and Legal Defense Fund Lockbox"
                );
                assert_eq!(
                    lockbox_streams[1].specification,
                    "https://zips.z.cash/zip-1018"
                );
                assert_eq!(u64::from(lockbox_streams[1].value_zat), grants);
                assert_eq!(
                    lockbox_streams[1].value.zatoshis(),
                    lockbox_streams[1].value_zat.zatoshis()
                );
                assert!(json["lockboxstreams"][1].get("address").is_none());

                (0, deferred + grants)
            }
            _ => {
                assert!(json.get("lockboxstreams").is_none());
                assert_eq!(json["fundingstreams"], json!([]));

                (0, 0)
            }
        };

        if height < 13 {
            let stream = &response.lockbox_streams()[0];

            assert_eq!(stream.recipient, "Lockbox NU6");
            assert_eq!(stream.specification, "https://zips.z.cash/zip-1015");
            assert_eq!(u64::from(stream.value_zat), deferred);
            assert_eq!(stream.value.zatoshis(), stream.value_zat.zatoshis());
            assert!(json["lockboxstreams"][0].get("address").is_none());
        }

        assert_eq!(
            response.total_block_subsidy().zatoshis(),
            i64::try_from(subsidy).unwrap()
        );
        assert_eq!(
            response.funding_streams_total().zatoshis(),
            i64::try_from(funding_total).unwrap()
        );
        assert_eq!(
            response.lockbox_total().zatoshis(),
            i64::try_from(lockbox_total).unwrap()
        );
        assert_eq!(
            response.miner().zatoshis(),
            i64::try_from(subsidy - funding_total - lockbox_total).unwrap()
        );

        if height == 10 {
            insta::assert_json_snapshot!("nu8_lockbox_subsidy", response);
        }
    }
}
