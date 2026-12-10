//! Post-quantum (PQ) transparent inputs and outputs in blocks, through the semantic block verifier
//! and the block transaction verifier.

use std::{collections::HashMap, sync::Arc, time::Duration};

use tower::{service_fn, ServiceExt};
use zcash_script::pq::{MAX_ARGUMENT_BYTES, OP_CHECKPQSIG};
use zebra_chain::{
    amount::{Amount, DeferredPoolBalanceChange},
    block::{self, Block, Height},
    parameters::{
        subsidy::{miner_fees_are_valid, CoinbaseTransactionError, SubsidyError},
        testnet::{ConfiguredActivationHeights, Parameters},
        Network, NetworkUpgrade,
    },
    serialization::{ZcashDeserialize, ZcashDeserializeInto},
    transaction::{test_signing_pq::pq_unlock_script, Hash, LockTime, Transaction},
    transparent::{self, OutPoint, Utxo},
};
use zebra_script::Sigops as _;
use zebra_state as zs;

use crate::{
    block::{Request, SemanticBlockVerifier, VerifyBlockError, MAX_BLOCK_SIGOPS},
    error::BlockError,
    transaction::{
        tests::pq::{
            amount, body_with_checks, lock_to, output, pq_coin, pq_input, v7_coinbase,
            with_null_outpoint, Spend, V7Parts, KEY,
        },
        BlockTxVerifier,
    },
    BoxError,
};

/// The height of the blocks in these tests, where NU8 activates.
const HEIGHT: Height = Height(10);

/// The coin of an earlier block that the PQ input of each test block spends.
const PARENT_PQ_OUTPOINT: OutPoint = OutPoint {
    hash: Hash([9; 32]),
    index: 0,
};

/// The legacy script that anyone can spend with an empty unlock script.
const OP_TRUE: u8 = 0x51;

/// Returns a configured Testnet without proof of work that activates NU8 at [`HEIGHT`]. From that
/// height, the state checks the block subsidy, so the block verifier accepts any coinbase.
fn network() -> Network {
    Parameters::build()
        .with_activation_heights(ConfiguredActivationHeights {
            canopy: Some(1),
            nu5: Some(1),
            nu6: Some(1),
            nu6_3: Some(1),
            nu7: Some(HEIGHT.0),
            nu8: Some(HEIGHT.0),
            ..Default::default()
        })
        .expect("activation heights are valid")
        .with_slow_start_interval(Height::MIN)
        .with_nsm_reissuance_height(HEIGHT)
        .with_disable_pow(true)
        .clear_funding_streams()
        .with_lockbox_disbursements(Vec::new())
        .to_network()
        .expect("network parameters are valid")
}

/// Returns a block at [`HEIGHT`] with a V5 coinbase transaction, then `transaction`.
fn block_with(transaction: Transaction) -> Arc<Block> {
    let mut block = Block::zcash_deserialize(&zebra_test::vectors::BLOCK_MAINNET_1_BYTES[..])
        .expect("block is valid");
    let coinbase = Transaction::test_v5(
        NetworkUpgrade::Nu8,
        vec![transparent::Input::Coinbase {
            height: HEIGHT,
            data: vec![0],
            sequence: u32::MAX,
        }],
        vec![output(1, &[OP_TRUE])],
        LockTime::unlocked(),
        HEIGHT,
    );
    block.transactions = vec![Arc::new(coinbase), Arc::new(transaction)];
    Arc::make_mut(&mut block.header).merkle_root =
        block.transactions.iter().map(|tx| tx.hash()).collect();

    Arc::new(block)
}

/// Checks `block` as a block proposal on [`network`], with `coins` from earlier blocks in the
/// state. The state accepts every proposal that passes the semantic checks.
async fn check_proposal(
    block: Arc<Block>,
    coins: HashMap<OutPoint, Utxo>,
) -> Result<block::Hash, VerifyBlockError> {
    let network = network();
    let state = service_fn(move |request: zs::Request| {
        let response = match request {
            zs::Request::KnownBlock(_) => zs::Response::KnownBlock(None),
            zs::Request::AwaitUtxo(outpoint) => zs::Response::Utxo(coins[&outpoint].clone()),
            zs::Request::CheckBlockProposalValidity(prepared) => zs::Response::ValidBlockProposal(
                Box::new(zs::ContextuallyVerifiedBlock::test_with_zero_chain_pool_change(prepared)),
            ),
            request => panic!("unexpected state request: {request:?}"),
        };
        async move { Ok::<_, BoxError>(response) }
    });
    let transactions = tower::buffer::Buffer::new(BlockTxVerifier::new(&network, state.clone()), 1);

    tokio::time::timeout(
        Duration::from_secs(60),
        SemanticBlockVerifier::new(&network, state, transactions)
            .oneshot(Request::CheckProposal(block)),
    )
    .await
    .expect("block verification finishes")
}

/// Returns a legacy script with exactly `count` legacy sigops: `OP_CHECKMULTISIG` counts 20, and
/// `OP_CHECKSIG` counts one.
fn legacy_sigop_script(count: u32) -> Vec<u8> {
    const OP_CHECKSIG: u8 = 0xac;
    const OP_CHECKMULTISIG: u8 = 0xae;

    let multisigs = usize::try_from(count / 20).expect("a small count");
    let singles = usize::try_from(count % 20).expect("a small count");
    [
        vec![OP_CHECKMULTISIG; multisigs],
        vec![OP_CHECKSIG; singles],
    ]
    .concat()
}

/// The block sigop limit, `MAX_BLOCK_SIGOPS`, counts the signature checks of real signed PQ
/// inputs: 1-of-1, 2-of-2 and 3-of-3 spends cross 19,999, 20,000 and 20,001 sigops. A 1-of-3
/// threshold with one signature counts one check, and a body with 25 signature opcodes counts at
/// most 20 checks.
#[tokio::test]
async fn block_proposal_sigop_limit_counts_real_pq_inputs_at_19999_20000_and_20001() {
    let _init_guard = zebra_test::init();

    assert_eq!(MAX_BLOCK_SIGOPS, 20_000);

    // Checks a proposal with a PQ spend of a coin locked to `body`, whose PQ input pushes
    // `signatures` copies of a valid signature and `fillers` arguments of the signature length,
    // then the body. One of its outputs has `legacy_sigops` legacy sigops.
    let check_case = |body: Vec<u8>,
                      signatures: usize,
                      fillers: usize,
                      legacy_sigops: u32,
                      pq_checks: u32| async move {
        let coin = transparent::PqOutput::new(amount(10_000), lock_to(&body));
        let mut spend = Spend {
            parts: V7Parts::new(
                Vec::new(),
                vec![
                    output(1_000, &legacy_sigop_script(legacy_sigops)),
                    output(8_000, &[OP_TRUE]),
                ],
                vec![pq_input(PARENT_PQ_OUTPOINT)],
                Vec::new(),
                1_000,
            ),
            legacy_coins: Vec::new(),
            pq_coins: vec![coin],
        };
        let signature = KEY.sign_pq_input(&spend.sighasher(), 0);
        let filler = vec![0; MAX_ARGUMENT_BYTES];
        let arguments: Vec<&[u8]> = std::iter::repeat_n(&signature[..], signatures)
            .chain(std::iter::repeat_n(&filler[..], fillers))
            .collect();
        spend.parts.pq_inputs[0].unlock_script = pq_unlock_script(&arguments, &body);

        let transaction = spend.transaction();
        assert_eq!(transaction.sigops(), legacy_sigops);
        assert_eq!(
            zebra_script::pq_sigop_count(&transaction, &spend.pq_spent()),
            pq_checks
        );

        check_proposal(block_with(transaction), spend.coins()).await
    };
    let too_many_sigops = |result: &Result<block::Hash, VerifyBlockError>| {
        matches!(
            result,
            Err(VerifyBlockError::Block {
                source: BlockError::TooManyTransparentSignatureOperations { sigops: 20_001, .. }
            })
        )
    };

    // 19,998 legacy sigops, and 1, 2 or 3 PQ checks.
    check_case(KEY.body(), 1, 0, 19_998, 1)
        .await
        .expect("19,998 legacy sigops and 1 PQ check make 19,999 sigops");
    check_case(body_with_checks(2), 2, 0, 19_998, 2)
        .await
        .expect("19,998 legacy sigops and 2 PQ checks make 20,000 sigops");
    let result = check_case(body_with_checks(3), 3, 0, 19_998, 3).await;
    assert!(too_many_sigops(&result), "{result:?}");

    // `OP_0 OP_IF OP_CHECKPQSIG OP_CHECKPQSIG OP_ENDIF`, then a single-key body: a 1-of-3 whose
    // one signature pays for one check.
    let threshold = [
        &[0x00, 0x63, OP_CHECKPQSIG, OP_CHECKPQSIG, 0x68][..],
        &KEY.body(),
    ]
    .concat();
    check_case(threshold.clone(), 1, 0, 19_999, 1)
        .await
        .expect("19,999 legacy sigops and 1 PQ check make 20,000 sigops");
    let result = check_case(threshold, 1, 0, 20_000, 1).await;
    assert!(too_many_sigops(&result), "{result:?}");

    // Nine `OP_2DROP`s and an `OP_DROP` drop 19 fillers. `OP_0 OP_IF` skips 24 `OP_CHECKPQSIG`s,
    // and a single-key body checks the signature. The 20 arguments pay for 20 checks, so the
    // input counts 20 of its 25 signature opcodes.
    let capped = [
        &[0x6d; 9][..],
        &[0x75, 0x00, 0x63],
        &[OP_CHECKPQSIG; 24],
        &[0x68],
        &KEY.body(),
    ]
    .concat();
    check_case(capped.clone(), 1, 19, 19_980, 20)
        .await
        .expect("19,980 legacy sigops and 20 PQ checks make 20,000 sigops");
    let result = check_case(capped, 1, 19, 19_981, 20).await;
    assert!(too_many_sigops(&result), "{result:?}");
}

/// A block can't hold a transaction whose PQ input spends the null outpoint: `zcash_primitives`
/// doesn't read one, so the block doesn't parse.
#[test]
fn a_block_rejects_a_pq_input_that_spends_the_null_outpoint() {
    let _init_guard = zebra_test::init();

    let placeholder = OutPoint {
        hash: Hash([0x77; 32]),
        index: 3,
    };
    let spend = V7Parts::new(
        Vec::new(),
        vec![output(9_000, &[OP_TRUE])],
        vec![pq_input(PARENT_PQ_OUTPOINT), pq_input(placeholder)],
        Vec::new(),
        1_000,
    )
    .build();
    assert!(!spend.is_coinbase());

    let bytes = with_null_outpoint(&spend, placeholder);
    assert!(bytes.zcash_deserialize_into::<Transaction>().is_err());
}

/// The miner fee rule counts the PQ outputs of a coinbase transaction once, as transparent
/// outputs. Moving a zatoshi from the legacy output to a PQ output keeps the coinbase balanced,
/// and adding a PQ output to the full legacy payout overpays.
#[test]
fn miner_fees_count_a_coinbase_pq_output_once() {
    let _init_guard = zebra_test::init();

    let network = network();
    let subsidy = 10_000;
    let miner_fees_are_valid = |legacy_payout: u64, pq_payout: Option<u64>| {
        let pq_outputs: Vec<_> = pq_payout.map(pq_coin).into_iter().collect();
        let coinbase = v7_coinbase(
            HEIGHT,
            &[output(legacy_payout, &[OP_TRUE])],
            &[],
            &pq_outputs,
        );
        miner_fees_are_valid(
            &coinbase,
            HEIGHT,
            Amount::zero(),
            amount(subsidy),
            DeferredPoolBalanceChange::zero(),
            &network,
        )
    };

    assert_eq!(miner_fees_are_valid(subsidy, None), Ok(()));
    assert_eq!(miner_fees_are_valid(subsidy - 1, Some(1)), Ok(()));
    assert_eq!(
        miner_fees_are_valid(subsidy, Some(1)),
        Err(CoinbaseTransactionError::Subsidy(
            SubsidyError::InvalidMinerFees
        )),
    );
}

/// A V7 coinbase transaction can pay a PQ output from the first NU8 block, and the PQ output
/// counts towards its total output value like a legacy output.
///
/// This test checks the rules that apply to the coinbase transaction alone. The tests below check
/// blocks with such a coinbase transaction.
#[test]
fn v7_coinbase_can_pay_a_pq_output_from_the_first_nu8_block() {
    let _init_guard = zebra_test::init();

    let network = network();
    assert_eq!(
        NetworkUpgrade::Nu8.activation_height(&network),
        Some(HEIGHT)
    );

    let coinbase = v7_coinbase(HEIGHT, &[output(9_999, &[OP_TRUE])], &[], &[pq_coin(1)]);
    assert!(coinbase.is_coinbase());
    assert_eq!(coinbase.pq_outputs(), vec![pq_coin(1)]);

    assert_eq!(coinbase.check_v7_consensus_rules(), Ok(()));
    assert_eq!(
        crate::transaction::check::transparent_delta_matches_spent_coins(
            &coinbase,
            &HashMap::new()
        ),
        Ok(()),
    );
    assert_eq!(
        miner_fees_are_valid(
            &coinbase,
            HEIGHT,
            Amount::zero(),
            amount(10_000),
            DeferredPoolBalanceChange::zero(),
            &network,
        ),
        Ok(()),
    );
}

/// Returns a block at [`HEIGHT`] whose only transaction is `coinbase`.
fn block_with_coinbase(coinbase: Transaction) -> Arc<Block> {
    let mut block = Block::zcash_deserialize(&zebra_test::vectors::BLOCK_MAINNET_1_BYTES[..])
        .expect("block is valid");
    block.transactions = vec![Arc::new(coinbase)];
    Arc::make_mut(&mut block.header).merkle_root =
        block.transactions.iter().map(|tx| tx.hash()).collect();

    Arc::new(block)
}

/// The block verifier accepts a block proposal whose V7 coinbase transaction pays a PQ output
/// beside a legacy output.
#[tokio::test]
async fn a_block_with_a_v7_coinbase_that_pays_a_pq_output_is_accepted() {
    let _init_guard = zebra_test::init();

    let coinbase = v7_coinbase(HEIGHT, &[output(9_000, &[OP_TRUE])], &[], &[pq_coin(1_000)]);
    let block = block_with_coinbase(coinbase);

    assert_eq!(
        check_proposal(block.clone(), HashMap::new()).await.ok(),
        Some(block.hash())
    );
}

/// A funding stream is paid only by a legacy output to its address ([ZIP 273] leaves the funding
/// stream rules unchanged). A V7 coinbase transaction that pays the stream's value to a PQ output
/// instead has no funding stream output, even though its outputs add up to the block subsidy.
///
/// [ZIP 273]: https://zips.z.cash/zip-0273
#[test]
fn a_funding_stream_paid_only_to_a_pq_output_is_not_found() {
    use zebra_chain::parameters::{
        subsidy::{
            block_subsidy, funding_stream_address, funding_stream_values, subsidy_is_valid,
            FundingStreamReceiver,
        },
        testnet::{ConfiguredFundingStreamRecipient, ConfiguredFundingStreams},
    };

    let _init_guard = zebra_test::init();

    let network = Parameters::build()
        .with_activation_heights(ConfiguredActivationHeights {
            canopy: Some(1),
            nu5: Some(1),
            nu6: Some(1),
            nu6_3: Some(1),
            nu7: Some(HEIGHT.0),
            nu8: Some(HEIGHT.0),
            ..Default::default()
        })
        .expect("activation heights are valid")
        .with_slow_start_interval(Height::MIN)
        .with_disable_pow(true)
        .clear_funding_streams()
        .with_funding_streams(vec![ConfiguredFundingStreams {
            height_range: Some(HEIGHT..Height(HEIGHT.0 + 100)),
            recipients: Some(vec![ConfiguredFundingStreamRecipient::new_for(
                FundingStreamReceiver::ZcashFoundation,
            )]),
        }])
        .with_lockbox_disbursements(Vec::new())
        .to_network()
        .expect("network parameters are valid");

    let subsidy = block_subsidy(HEIGHT, &network).expect("the height has a subsidy");
    let stream_value = funding_stream_values(HEIGHT, &network, subsidy)
        .expect("the stream values are valid")[&FundingStreamReceiver::ZcashFoundation];
    let stream_script =
        funding_stream_address(HEIGHT, &network, FundingStreamReceiver::ZcashFoundation)
            .expect("the stream has an address")
            .script();
    let miner_value = u64::from(subsidy) - u64::from(stream_value) - 1_000;

    let to_address = v7_coinbase(
        HEIGHT,
        &[
            transparent::Output::new(stream_value, stream_script),
            output(miner_value, &[OP_TRUE]),
        ],
        &[],
        &[pq_coin(1_000)],
    );
    let to_pq_output = v7_coinbase(
        HEIGHT,
        &[output(miner_value, &[OP_TRUE])],
        &[],
        &[pq_coin(u64::from(stream_value)), pq_coin(1_000)],
    );

    assert!(subsidy_is_valid(&block_with_coinbase(to_address), &network, subsidy).is_ok());
    assert_eq!(
        subsidy_is_valid(&block_with_coinbase(to_pq_output), &network, subsidy),
        Err(CoinbaseTransactionError::Subsidy(
            SubsidyError::FundingStreamNotFound
        )),
    );
}
