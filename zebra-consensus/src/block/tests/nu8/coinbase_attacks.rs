//! V7 coinbase transactions that pay a miner more than the block allows.

use zcash_primitives::transaction::zip248::BundleType;

use crate::transaction::tests::v7::coinbase_with_deltas;

use super::*;

/// Returns coinbase transactions that each give the miner one zatoshi more than `valid` does, or
/// burn one zatoshi less, with a part of the error that rejects them.
///
/// With `ironwood`, some of them pay an Ironwood output, with real proofs.
pub(super) fn overpaying(
    network: &Network,
    valid: &Stated,
    ironwood: bool,
) -> Vec<(&'static str, Arc<Transaction>, &'static str)> {
    let bundle = || coinbase_bundle_stating(valid.height, valid.subsidy, &valid.deposits);
    let fees = i64::try_from(valid.fees).unwrap();
    let payout = valid.coinbase().payout().unwrap().zatoshis();
    let subsidy = payout - fees;
    let more = u64::try_from(payout + 1).unwrap();
    let made = |pool, paid: i64, coinbase: i64, outputs: &[u64], ironwood| {
        let deltas = [
            (pool, -paid),
            (BundleType::COINBASE, coinbase),
            (BundleType::FEE, fees),
        ];
        coinbase_with_deltas(bundle(), &deltas, outputs, ironwood)
            .build()
            .0
    };
    use BundleType as B;

    let mut cases = vec![
        (
            "an output above the stated transparent delta",
            made(B::TRANSPARENT, payout, subsidy, &[more], None),
            "V7ConsensusRule",
        ),
        (
            "a second output above the stated transparent delta",
            made(B::TRANSPARENT, payout, subsidy, &[more - 1, 1], None),
            "V7ConsensusRule",
        ),
        (
            "an unbalanced output",
            made(B::TRANSPARENT, payout + 1, subsidy, &[more], None),
            "V7ConsensusRule",
        ),
        (
            "an output from a coinbase delta that burns less",
            made(B::TRANSPARENT, payout + 1, subsidy + 1, &[more], None),
            "V7ConsensusRule",
        ),
    ];

    let more_subsidy = Stated {
        subsidy: valid.subsidy + 1,
        ..valid.clone()
    };
    cases.push((
        "a higher stated subsidy",
        more_subsidy.built(network),
        "CoinbaseSubsidyMismatch",
    ));
    if let [(id, deposit)] = valid.deposits[..] {
        let less_deposit = Stated {
            deposits: vec![(id, deposit - 1)],
            ..valid.clone()
        };
        cases.push((
            "a lower stated deposit",
            less_deposit.built(network),
            "CoinbaseLockboxDepositsMismatch",
        ));
    }
    // The lowest stated fees that leave the miner one zatoshi more.
    let more_fees = (valid.fees + 1..)
        .map(|fees| Stated {
            fees,
            ..valid.clone()
        })
        .find(|stated| stated.coinbase().payout().unwrap().zatoshis() > payout)
        .unwrap();
    assert_eq!(
        more_fees.coinbase().payout().unwrap().zatoshis(),
        payout + 1
    );
    cases.push((
        "higher stated fees",
        more_fees.built(network),
        "CoinbaseFeesMismatch",
    ));

    if ironwood {
        let built = more_subsidy.built_with_ironwood_payout(network, [0; 32]);
        let bundle = || built.ironwood_bundle().cloned();
        let lower_balance = bundle().map(|bundle| {
            let balance = zcash_protocol::value::ZatBalance::from_i64(-payout);
            bundle
                .try_map_value_balance(|_| balance)
                .expect("the balance is valid")
        });
        cases.extend([
            (
                "an Ironwood output and a higher stated subsidy",
                built.clone(),
                "CoinbaseSubsidyMismatch",
            ),
            (
                "an Ironwood output above the stated Ironwood delta",
                made(B::IRONWOOD, payout, subsidy, &[], lower_balance),
                "Halo2VerificationFailed",
            ),
            (
                "an unbalanced Ironwood output",
                made(B::IRONWOOD, payout + 1, subsidy, &[], bundle()),
                "V7ConsensusRule",
            ),
            (
                "an Ironwood output from a coinbase delta that burns less",
                made(B::IRONWOOD, payout + 1, subsidy + 1, &[], bundle()),
                "V7ConsensusRule",
            ),
        ]);
    }

    cases
}

/// In a block with a fee total of 0 to 20 zatoshis, a V7 coinbase is accepted only if it states
/// that total, and burns 60% of it, rounded down. So a miner can't gain from the rounding.
///
/// This also holds on a network that sets no NU7 height, where NU7 activates with NU8, and at a
/// height without a subsidy, where the coinbase bundle's value is negative.
#[tokio::test(flavor = "multi_thread")]
async fn nu8_v7_coinbase_can_not_gain_from_fee_rounding() {
    /// `floor(6 * fees / 10)` for 0 to 20 zatoshis.
    const BURNED: [u64; 21] = [
        0, 0, 1, 1, 2, 3, 3, 4, 4, 5, 6, 6, 7, 7, 8, 9, 9, 10, 10, 11, 12,
    ];

    let _init_guard = zebra_test::init();
    let only_nu8 = Network::new_regtest(
        ConfiguredActivationHeights {
            nu8: Some(NU8_HEIGHT.0),
            ..Default::default()
        }
        .into(),
    );
    assert_eq!(
        NetworkUpgrade::Nu7.activation_height(&only_nu8),
        Some(NU8_HEIGHT)
    );
    let utxos: Utxos = [(outpoint(1), utxo(output(SMALL_VALUE)))].into();

    for (network, height, subsidy) in [
        (network(), NU8_HEIGHT, 208_333_333),
        (only_nu8, NU8_HEIGHT, 208_333_333),
        (network(), Height(60_000), 0),
    ] {
        assert!(!nsm_reissuance_is_active(height, &network));
        assert_eq!(block_subsidy(height, &network).unwrap(), amount(subsidy));

        for (fees, burned) in (0..).zip(BURNED) {
            let spend = Arc::new(Transaction::test_v5(
                NetworkUpgrade::Nu8,
                vec![input(1)],
                vec![output(SMALL_VALUE - fees)],
                LockTime::unlocked(),
                Height(0),
            ));
            let stating = |fees| Stated {
                height,
                subsidy,
                deposits: vec![],
                fees,
            };
            let name = |case: &str| format!("{height:?}, {fees} zatoshis of fees: {case}");
            let verdict = async |coinbase| {
                let block = block_with(&network, vec![coinbase, spend.clone()]);
                verify(&network, &block, &utxos).await
            };

            for stated_fees in 0..=22 {
                let coinbase = stating(stated_fees).built(&network);
                let expected = if stated_fees == fees {
                    assert_eq!(
                        coinbase.outputs()[0].value(),
                        amount(subsidy + fees - burned)
                    );
                    Verdict::Accepted
                } else {
                    Verdict::Block(BlockError::Transaction(TransactionError::Subsidy(
                        SubsidyError::CoinbaseFeesMismatch,
                    )))
                };
                let case = name(&format!("states {stated_fees}"));
                assert_eq!(verdict(coinbase).await, expected, "{case}");
            }

            for (case, coinbase, error) in overpaying(&network, &stating(fees), false) {
                let verdict = format!("{:?}", verdict(coinbase).await);
                assert!(verdict.contains(error), "{}: {verdict}", name(case));
            }
        }
    }
}
