//! Fixed NU8 block verification cases.

use super::*;

/// A v7 coinbase can both deposit into FDLDF and remove value under ZIP 233.
#[tokio::test(flavor = "multi_thread")]
async fn fdldf_deposit_and_zip233_removal_in_one_coinbase() {
    let _guard = zebra_test::init();

    let network = network_with_lockboxes(&[
        (Deferred, 12),
        (FundingStreamReceiver::FutureDevAndLegalDefenseFund, 8),
    ]);
    let subsidy = block_subsidy(NU8_HEIGHT, &network).unwrap();
    let subsidy_zat = u64::from(subsidy);
    let deferred = subsidy_zat * 12 / 100;
    let fdldf = subsidy_zat * 8 / 100;
    let removed = 25_000;
    let miner_payout = subsidy_zat - deferred - fdldf - removed;

    let mut coinbase = Stated {
        height: NU8_HEIGHT,
        subsidy: subsidy_zat,
        deposits: vec![(0, deferred), (1, fdldf)],
        fees: 0,
    }
    .coinbase();
    let miner = TransparentSigningKey::random().address(network.kind());
    coinbase.transparent_outputs = vec![(miner, amount(miner_payout))];

    let tx = coinbase
        .build_transparent_with_zip233(&network, amount(removed))
        .unwrap();
    let block = block_with(&network, vec![Arc::new(tx)]);
    let utxos = Utxos::new();
    assert_eq!(verify(&network, &block, &utxos).await, Verdict::Accepted);

    let deferred_change = subsidy_is_valid(&block, &network, subsidy).unwrap();
    let change = block
        .chain_value_pool_change(&utxos, deferred_change, &network, ValueBalance::zero())
        .unwrap();
    assert_eq!(change.transparent_amount(), amount(miner_payout));
    assert_eq!(change.deferred_amount(), amount(deferred));
    assert_eq!(change.fdldf_amount(), amount(fdldf));
    assert_eq!(change.nsm_amount(), amount(removed));
}
