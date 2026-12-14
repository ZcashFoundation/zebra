//! Relay policy for post-quantum (PQ) transparent inputs and outputs: what the mempool
//! transaction verifier accepts, beside what the block transaction verifier accepts.
//!
//! `zebrad`'s mempool storage tests cover the policy that the mempool applies after
//! verification, such as PQ output dust.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use chrono::Utc;
use tower::{service_fn, ServiceExt};
use zcash_script::pq;
use zebra_chain::{
    block::{self, Height},
    parameters::NetworkUpgrade,
    transaction::test_signing_pq::{minimal_push, pq_unlock_script},
    transparent::OutPoint,
};
use zebra_node_services::mempool;
use zebra_state as zs;

use super::{
    amount, body_with_checks, exceeds_check_budget, lock_to, network, output, pq_coin, pq_funding,
    signed_spend_with_body, standard_pq_spend, state, verify_block, verify_in_mempool, Spend, KEY,
    NU8, OP_CHECKPQSIG, OP_DROP, OP_TRUE,
};
use crate::{
    error::TransactionError,
    transaction::{check, MempoolRequest, MempoolTxVerifier},
    BoxError,
};

/// The opcode that removes the top two stack items.
const OP_2DROP: u8 = 0x6d;

/// The opcode that pushes the number of stack items.
const OP_DEPTH: u8 = 0x74;

/// The opcode that pushes an empty item, which is false.
const OP_0: u8 = 0x00;

/// The opcode that pushes the number 1.
const OP_1: u8 = 0x51;

/// The opcode that compares the top two stack items as numbers.
const OP_GREATERTHAN: u8 = 0xa0;

/// The opcode that runs the next instructions only if the top stack item is true.
const OP_IF: u8 = 0x63;

/// The opcode that ends an `OP_IF`.
const OP_ENDIF: u8 = 0x68;

/// The opcode that checks one PQ signature, and adds whether it is valid to a count.
const OP_CHECKPQSIGADD: u8 = pq::OP_CHECKPQSIGADD;

/// The opcode that compares the top two stack items as numbers, and pushes whether they are
/// equal.
const OP_NUMEQUAL: u8 = 0x9c;

/// The size of a push of the largest argument: a prefix of 3 bytes, then the argument.
const FULL_PUSH: usize = pq::MAX_ARGUMENT_BYTES + 3;

/// Returns [`standard_pq_spend`] with a PQ coin locked to `body`. Its PQ input pushes the
/// arguments that `arguments` makes from the input's signature by [`KEY`], then `body`.
fn standard_spend_with_body(body: &[u8], arguments: impl FnOnce(Vec<u8>) -> Vec<Vec<u8>>) -> Spend {
    let mut spend = standard_pq_spend();
    spend.pq_coins[0].lock = lock_to(body);
    let arguments = arguments(spend.signature(0));
    let arguments: Vec<&[u8]> = arguments.iter().map(Vec::as_slice).collect();
    spend.parts.pq_inputs[0].unlock_script = pq_unlock_script(&arguments, body);
    spend
}

/// Returns [`standard_pq_spend`] with a PQ output of `value` zatoshis, paid from its P2PKH
/// output, signed again.
fn standard_spend_with_pq_output(value: u64) -> Spend {
    let mut spend = standard_pq_spend();
    spend.parts.outputs[0].value = amount(500_000 - value);
    spend.parts.pq_outputs = vec![pq_coin(value)];
    spend.sign();
    spend
}

/// Returns the arguments of a spend whose body drops every filler argument, then checks one
/// signature: `signature`, then `fillers` arguments of the largest size, except the last one,
/// which has `last_filler` bytes.
fn signature_and_fillers(signature: Vec<u8>, fillers: usize, last_filler: usize) -> Vec<Vec<u8>> {
    let mut arguments = vec![signature];
    arguments.extend(vec![vec![0x33; pq::MAX_ARGUMENT_BYTES]; fillers - 1]);
    arguments.push(vec![0x33; last_filler]);
    arguments
}

/// Returns `spend` with argument pushes before its PQ input script, which make the script
/// `size` bytes long. The body doesn't drop them, so the input fails verification.
fn padded_to(mut spend: Spend, size: usize) -> Spend {
    let script = spend.parts.pq_inputs[0]
        .unlock_script
        .as_raw_bytes()
        .to_vec();
    let mut padded = Vec::new();
    let mut remaining = size - script.len();
    while remaining > FULL_PUSH {
        padded.extend(minimal_push(&[0; pq::MAX_ARGUMENT_BYTES]));
        remaining -= FULL_PUSH;
    }
    padded.extend(minimal_push(&vec![0; remaining - 3]));
    padded.extend(script);
    assert_eq!(padded.len(), size);
    spend.parts.pq_inputs[0].unlock_script = zebra_chain::transparent::Script::new(&padded);
    spend
}

/// Returns the size of the PQ input script of `spend`.
fn pq_script_size(spend: &Spend) -> usize {
    spend.parts.pq_inputs[0].unlock_script.as_raw_bytes().len()
}

/// Verifies `spend` for the mempool, for the block at `height` on [`network`].
async fn verify_mempool(spend: &Spend, height: Height) -> Result<(), TransactionError> {
    verify_in_mempool(
        &network(),
        &spend.transaction(),
        state(spend.coins()),
        height,
    )
    .await
    .map(|_| ())
}

/// Returns whether `result` is a script failure, which bans the peer that sent it.
fn is_script_failure(result: &Result<(), TransactionError>) -> bool {
    matches!(result, Err(error @ TransactionError::Script(_)) if error.mempool_misbehavior_score() == 100)
}

/// The mempool verifies a transaction for the next block. It rejects a standard spend with a PQ
/// input and a PQ output for the block below the NU8 height, and accepts it for the NU8 block and
/// the block after. The legacy scriptSig size limit doesn't apply to the PQ input.
#[tokio::test]
async fn the_mempool_accepts_pq_entries_from_the_nu8_height() {
    let _init_guard = zebra_test::init();

    let spend = standard_spend_with_pq_output(100_000);
    assert!(pq_script_size(&spend) > check::MAX_STANDARD_SCRIPTSIG_SIZE);

    assert_eq!(
        verify_mempool(&spend, Height(NU8.0 - 1)).await,
        Err(TransactionError::UnsupportedByNetworkUpgrade(
            7,
            NetworkUpgrade::Canopy
        )),
    );
    for height in [NU8, NU8.next().expect("a valid height")] {
        verify_mempool(&spend, height)
            .await
            .unwrap_or_else(|error| {
                panic!("the mempool accepts PQ entries at {height:?}: {error}")
            });
    }
}

/// The mempool verifies transactions for the next block, so the chain tip resets the mempool when
/// the next block is the first NU8 block, also after a fork moves the tip back below it. At each
/// next height, the mempool and a block accept the PQ spend exactly from NU8 on.
#[tokio::test]
async fn the_nu8_boundary_resets_the_mempool_and_gates_pq_spends_across_a_reorg() {
    let _init_guard = zebra_test::init();

    let spend = standard_pq_spend();
    let (mut tips, _, mut changes) = zs::ChainTipSender::new(None, &network());

    // Extend one chain past the block before NU8, fork below it, and extend the fork past it.
    for (height, hash, parent, reset) in [
        (7, 7, 6, true),
        (8, 8, 7, false),
        (9, 9, 8, true),
        (10, 10, 9, false),
        (8, 18, 7, true),
        (9, 19, 18, true),
        (10, 20, 19, false),
    ] {
        tips.set_best_non_finalized_tip(zs::ChainTipBlock {
            hash: block::Hash([hash; 32]),
            height: Height(height),
            time: Utc::now(),
            transactions: Vec::new(),
            transaction_hashes: Arc::from([]),
            previous_block_hash: block::Hash([parent; 32]),
        });
        let action = changes
            .last_tip_change()
            .expect("the sender published a tip");
        assert_eq!(action.is_reset(), reset, "tip {height} with hash {hash}");

        let next = action.best_tip_height().next().expect("a valid height");
        let mempool = verify_mempool(&spend, next).await;
        assert_eq!(
            mempool.is_ok(),
            next >= NU8,
            "mempool at {next:?}: {mempool:?}"
        );
        let block = verify_block(&spend, next).await;
        assert_eq!(block.is_ok(), next >= NU8, "block at {next:?}: {block:?}");
    }
}

/// A mempool PQ input can spend the PQ output of an unmined transaction in the mempool per
/// ZIP 273. The verifier queries `AwaitOutput` for the missing PQ coin, verifies the PQ input
/// against the returned `CreatedOutput::Pq`, and reports the outpoint in `spent_mempool_outpoints`.
/// If the mempool reports a legacy output at that outpoint, the verifier rejects the transaction
/// with `PqInputSpendsLegacyCoin` (score 100).
#[tokio::test]
async fn a_mempool_pq_input_spends_an_unmined_pq_coin() {
    let _init_guard = zebra_test::init();

    // The funding transaction has no legacy outputs, so its PQ output is output 0.
    let funding = pq_funding().transaction();
    assert!(funding.outputs().is_empty());
    let unmined_pq_coin = OutPoint {
        hash: funding.hash(),
        index: 0,
    };
    let mut spend = standard_pq_spend();
    spend.parts.pq_inputs[0].outpoint = unmined_pq_coin;
    spend.sign();
    let best_chain = HashMap::new();
    let pq_output = spend.pq_coins[0];

    // 1. Unmined PQ output resolves via AwaitOutput and verifies.
    let (asked, asked_outpoints) = std::sync::mpsc::channel();
    let mempool = service_fn(move |request: mempool::Request| {
        let response = match request {
            mempool::Request::AwaitOutput(outpoint) => {
                asked.send(outpoint).expect("the test holds the receiver");
                mempool::Response::UnspentOutput(zebra_chain::transparent::CreatedOutput::Pq(
                    pq_output,
                ))
            }
            _ => mempool::Response::CheckedForVerifiedTransactions,
        };
        async move { Ok::<_, BoxError>(response) }
    });
    let (sender, receiver) = tokio::sync::oneshot::channel();
    assert!(sender.send(mempool).is_ok());

    let response = MempoolTxVerifier::new(&network(), state(best_chain.clone()), receiver)
        .oneshot(MempoolRequest {
            transaction: Arc::new(spend.transaction()).into(),
            height: NU8,
        })
        .await
        .expect("a mempool PQ input may spend an unmined PQ coin");

    assert_eq!(
        asked_outpoints.try_iter().collect::<Vec<_>>(),
        vec![unmined_pq_coin]
    );
    assert_eq!(response.spent_mempool_outpoints, vec![unmined_pq_coin]);

    // 2. Unmined legacy output at that outpoint is rejected as a cross-kind spend with score 100.
    let mempool = service_fn(move |request: mempool::Request| {
        let response = match request {
            mempool::Request::AwaitOutput(_) => mempool::Response::UnspentOutput(
                zebra_chain::transparent::CreatedOutput::Legacy(output(100_000, &[OP_TRUE])),
            ),
            _ => mempool::Response::CheckedForVerifiedTransactions,
        };
        async move { Ok::<_, BoxError>(response) }
    });
    let (sender, receiver) = tokio::sync::oneshot::channel();
    assert!(sender.send(mempool).is_ok());

    let error = MempoolTxVerifier::new(&network(), state(best_chain), receiver)
        .oneshot(MempoolRequest {
            transaction: Arc::new(spend.transaction()).into(),
            height: NU8,
        })
        .await
        .expect_err("PQ input spending an unmined legacy output must fail");
    assert_eq!(
        error,
        TransactionError::PqInputSpendsLegacyCoin { pq_input_index: 0 }
    );
    assert_eq!(error.mempool_misbehavior_score(), 100);
}

/// A single-key PQ input counts one signature check, verifies, and is standard. An input that
/// doesn't reveal the body of its coin is invalid, not just non-standard.
#[test]
fn pq_inputs_count_their_signature_checks_and_are_standard() {
    let _init_guard = zebra_test::init();

    let spend = Spend::signed();
    let transaction = spend.transaction();
    let cached = spend.cached(transaction.clone());
    // The legacy input spends a bare `OP_TRUE` coin, which has no sigops.
    assert_eq!(cached.p2sh_sigops(), 1);
    assert_eq!(cached.is_valid_pq(0), Ok(()));
    assert_eq!(
        check::mempool_standard_pq_inputs(&transaction, &spend.pq_spent()),
        Ok(1)
    );

    let mut unrevealed = spend.clone();
    unrevealed.parts.pq_inputs[0].unlock_script = pq_unlock_script(&[], &[OP_TRUE; 4]);
    assert_eq!(
        check::mempool_standard_pq_inputs(&unrevealed.transaction(), &unrevealed.pq_spent()),
        Err(TransactionError::Script(
            zebra_script::Error::PqCommitmentMismatch
        )),
    );
}

/// A PQ input may run the 20 signature checks that consensus allows, so relay policy adds no
/// stricter check limit.
#[test]
fn a_pq_input_with_twenty_checks_is_standard() {
    let _init_guard = zebra_test::init();

    let spend = signed_spend_with_body(&body_with_checks(20), 20);
    let transaction = spend.transaction();
    assert_eq!(spend.cached(transaction.clone()).p2sh_sigops(), 20);
    assert_eq!(
        check::mempool_standard_pq_inputs(&transaction, &spend.pq_spent()),
        Ok(20)
    );
}

/// Coins that name a different outpoint from the PQ input they are paired with are a caller
/// bug: the checks refuse them instead of reading the coin as the input's.
#[test]
fn pq_checks_refuse_coins_paired_with_the_wrong_outpoint() {
    let _init_guard = zebra_test::init();

    let spend = Spend::signed();
    let transaction = spend.transaction();
    let mut misaligned = spend.pq_spent();
    misaligned[0].0.index += 1;

    assert!(matches!(
        check::mempool_standard_pq_inputs(&transaction, &misaligned),
        Err(TransactionError::Other(_))
    ));
    assert_eq!(zebra_script::pq_sigop_count(&transaction, &misaligned), 0);

    // The signature hashes pair the coins with the inputs too, so a verifier can't be built.
    let coins = spend.coins();
    let legacy = transaction
        .inputs()
        .iter()
        .map(|input| {
            coins[&input.outpoint().expect("a previous output")]
                .output
                .clone()
        })
        .collect();
    assert!(zebra_script::CachedFfiTransaction::new(
        Arc::new(transaction),
        Arc::new(legacy),
        Arc::new(misaligned),
        NetworkUpgrade::Nu8,
    )
    .is_err());
}

/// The mempool accepts a signed 20-of-20 threshold spend. The threshold, 20, needs a minimal push
/// of a number above `OP_16`. One key fills every slot, so one signature serves all 20 checks.
#[tokio::test]
async fn the_mempool_accepts_a_twenty_of_twenty_pq_spend() {
    let _init_guard = zebra_test::init();

    let key_push = &KEY.body()[..KEY.body().len() - 1];
    let mut body = KEY.body();
    for _ in 1..20 {
        body.extend_from_slice(key_push);
        body.push(OP_CHECKPQSIGADD);
    }
    body.extend([0x01, 20, OP_NUMEQUAL]);
    let spend = standard_spend_with_body(&body, |signature| vec![signature; 20]);
    assert_eq!(
        zebra_script::pq_sigop_count(&spend.transaction(), &spend.pq_spent()),
        20
    );

    verify_mempool(&spend, NU8)
        .await
        .expect("a signed 20-of-20 PQ spend passes relay policy");
}

/// The mempool accepts a PQ input script of up to 166,912 bytes, and rejects a longer one as
/// non-standard before it verifies the input.
#[tokio::test]
async fn the_mempool_bounds_a_pq_input_script_before_verifying_it() {
    let _init_guard = zebra_test::init();

    assert_eq!(check::MAX_STANDARD_PQ_SCRIPTSIG_SIZE, 166_912);
    let limit = check::MAX_STANDARD_PQ_SCRIPTSIG_SIZE;

    for (size, expected) in [
        (limit, Ok(())),
        (limit + 1, Err(TransactionError::NonStandardInputs)),
    ] {
        let spend = padded_to(Spend::signed(), size);
        assert_eq!(
            check::mempool_standard_pq_inputs(&spend.transaction(), &spend.pq_spent())
                .map(|_sigops| ()),
            expected,
            "{size} bytes",
        );
    }

    // The padded input fails verification. A script error shows that the verifier ran the input
    // at the limit, and the policy error shows that it didn't run the input above the limit.
    let result = verify_mempool(&padded_to(standard_pq_spend(), limit), NU8).await;
    assert!(is_script_failure(&result), "{result:?}");
    assert_eq!(
        verify_mempool(&padded_to(standard_pq_spend(), limit + 1), NU8).await,
        Err(TransactionError::NonStandardInputs),
    );
    assert_eq!(
        TransactionError::NonStandardInputs.mempool_misbehavior_score(),
        0
    );
}

/// Relay policy and block admission of signed PQ spends at their boundaries:
///
/// - a single-key spend passes both;
/// - 20 counted checks pass both, even when 19 of them are in a branch that doesn't run;
/// - a PQ input script of 166,912 bytes passes both, and one of 166,913 bytes passes only blocks;
/// - 21 checks fail both with a script error;
/// - PQ outputs of 0, 56 and 57 zatoshis pass both here, and `zebrad`'s mempool rejects the
///   first two as dust;
/// - a PQ input that spends a coin missing from both the best chain and the mempool fails with
///   `TransparentInputNotFound` (score 0).
#[tokio::test]
async fn relay_policy_boundaries_vs_block_admission_for_pq_spends() {
    let _init_guard = zebra_test::init();

    let limit = check::MAX_STANDARD_PQ_SCRIPTSIG_SIZE;

    let single_key = standard_spend_with_pq_output(1_000);
    verify_mempool(&single_key, NU8)
        .await
        .expect("the mempool accepts a single-key spend");
    verify_block(&single_key, NU8)
        .await
        .expect("a block accepts a single-key spend");

    // The body drops 19 fillers, skips 19 checks, then checks the signature.
    let mut body = vec![OP_2DROP; 9];
    body.extend([OP_DROP, OP_0, OP_IF]);
    body.extend([OP_CHECKPQSIG; 19]);
    body.push(OP_ENDIF);
    body.extend(KEY.body());
    let unexecuted_checks = standard_spend_with_body(&body, |signature| {
        signature_and_fillers(signature, 19, pq::MAX_ARGUMENT_BYTES)
    });
    assert_eq!(
        zebra_script::pq_sigop_count(
            &unexecuted_checks.transaction(),
            &unexecuted_checks.pq_spent()
        ),
        20
    );
    verify_mempool(&unexecuted_checks, NU8)
        .await
        .expect("the mempool accepts 20 counted checks");
    verify_block(&unexecuted_checks, NU8)
        .await
        .expect("a block accepts 20 counted checks");

    // The body drops 21 fillers, then checks the signature.
    let mut body = vec![OP_2DROP; 10];
    body.push(OP_DROP);
    body.extend(KEY.body());
    let body_push = pq_unlock_script(&[], &body).as_raw_bytes().len();
    for size in [limit, limit + 1] {
        let last_filler = size - 21 * FULL_PUSH - body_push - 3;
        let spend = standard_spend_with_body(&body, |signature| {
            signature_and_fillers(signature, 21, last_filler)
        });
        assert_eq!(pq_script_size(&spend), size);

        let relay = verify_mempool(&spend, NU8).await;
        if size == limit {
            relay.expect("the mempool accepts the largest standard PQ input script");
        } else {
            assert_eq!(relay, Err(TransactionError::NonStandardInputs));
        }
        verify_block(&spend, NU8)
            .await
            .unwrap_or_else(|error| panic!("a block accepts a {size}-byte PQ input: {error}"));
    }

    let twenty_one_checks =
        standard_spend_with_body(&body_with_checks(21), |signature| vec![signature; 21]);
    let relay = verify_mempool(&twenty_one_checks, NU8).await;
    assert!(exceeds_check_budget(&relay), "{relay:?}");
    let block = verify_block(&twenty_one_checks, NU8).await;
    assert!(exceeds_check_budget(&block), "{block:?}");

    for value in [0, 56, 57] {
        let spend = standard_spend_with_pq_output(value);
        verify_mempool(&spend, NU8).await.unwrap_or_else(|error| {
            panic!("the verifier accepts a {value}-zatoshi PQ output: {error}")
        });
        verify_block(&spend, NU8)
            .await
            .unwrap_or_else(|error| panic!("a block accepts a {value}-zatoshi PQ output: {error}"));
    }

    assert_eq!(
        verify_in_mempool(
            &network(),
            &single_key.transaction(),
            state(HashMap::new()),
            NU8
        )
        .await
        .map(|_| ()),
        Err(TransactionError::TransparentInputNotFound),
    );
    assert_eq!(
        TransactionError::TransparentInputNotFound.mempool_misbehavior_score(),
        0,
    );
}

/// Spends that share a txid, and differ in their PQ input script, have different witnessed
/// transaction IDs, which the mempool keys its verification rejections by. So a spend that is
/// invalid or non-standard doesn't stop the valid spend with the same txid:
///
/// - a flipped signature bit, a body that the coin doesn't commit to,
///   and a body pushed with a longer encoding than needed fail the mempool and blocks;
/// - a 166,913-byte input script fails the mempool as non-standard, and passes blocks;
/// - the valid spend passes both.
#[tokio::test]
async fn same_txid_invalid_and_nonstandard_variants_do_not_block_valid_pq_spend() {
    let _init_guard = zebra_test::init();

    // The body drops 21 fillers if it has more than one argument, then checks the signature.
    let mut body = vec![OP_DEPTH, OP_1, OP_GREATERTHAN, OP_IF];
    body.extend([OP_2DROP; 10]);
    body.extend([OP_DROP, OP_ENDIF]);
    body.extend(KEY.body());
    let valid = standard_spend_with_body(&body, |signature| vec![signature]);
    let signature = valid.signature(0);
    let with_script = |script: Vec<u8>| {
        let mut spend = valid.clone();
        spend.parts.pq_inputs[0].unlock_script = zebra_chain::transparent::Script::new(&script);
        spend
    };

    let mut flipped = signature.clone();
    flipped[100] ^= 1;
    assert!(body.len() <= 0x4b, "the body has a direct push");
    let mut non_minimal = minimal_push(&signature);
    non_minimal.extend([0x4c, u8::try_from(body.len()).expect("a short body")]);
    non_minimal.extend(&body);

    let invalid = [
        (
            "flipped signature bit",
            with_script(pq_unlock_script(&[&flipped], &body).as_raw_bytes().to_vec()),
        ),
        (
            "uncommitted body",
            with_script(
                pq_unlock_script(&[&signature], &[OP_TRUE])
                    .as_raw_bytes()
                    .to_vec(),
            ),
        ),
        ("non-minimal body push", with_script(non_minimal)),
    ];

    let body_push = pq_unlock_script(&[], &body).as_raw_bytes().len();
    let oversized_size = check::MAX_STANDARD_PQ_SCRIPTSIG_SIZE + 1;
    let last_filler = oversized_size - 21 * FULL_PUSH - body_push - 3;
    let oversized = standard_spend_with_body(&body, |signature| {
        signature_and_fillers(signature, 21, last_filler)
    });
    assert_eq!(pq_script_size(&oversized), oversized_size);

    let valid_transaction = valid.transaction();
    let mut unmined_ids = HashSet::from([valid_transaction.unmined_id()]);
    for spend in invalid.iter().map(|(_, spend)| spend).chain([&oversized]) {
        let transaction = spend.transaction();
        assert_eq!(transaction.hash(), valid_transaction.hash());
        assert!(unmined_ids.insert(transaction.unmined_id()));
    }

    for (case, spend) in &invalid {
        let relay = verify_mempool(spend, NU8).await;
        assert!(is_script_failure(&relay), "{case}: {relay:?}");
        let block = verify_block(spend, NU8).await;
        assert!(
            matches!(block, Err(TransactionError::Script(_))),
            "{case}: {block:?}"
        );
    }

    assert_eq!(
        verify_mempool(&oversized, NU8).await,
        Err(TransactionError::NonStandardInputs),
    );
    verify_block(&oversized, NU8)
        .await
        .expect("a block accepts a 166,913-byte PQ input script");

    verify_mempool(&valid, NU8)
        .await
        .expect("the mempool accepts the valid spend");
    verify_block(&valid, NU8)
        .await
        .expect("a block accepts the valid spend");
}

/// A PQ input that consensus rejects fails the mempool with the script error that blocks return,
/// not as non-standard, so the peer that sent it gets the misbehavior score of an invalid script.
///
/// An input script above the consensus size limit never reaches the mempool: `zcash_primitives`
/// doesn't build or read a transaction with one.
#[tokio::test]
async fn mempool_consensus_invalid_pq_input_reports_script_error_not_non_standard() {
    let _init_guard = zebra_test::init();

    let valid = standard_pq_spend();
    let body = KEY.body();
    let with_script = |script: Vec<u8>| {
        let mut spend = valid.clone();
        spend.parts.pq_inputs[0].unlock_script = zebra_chain::transparent::Script::new(&script);
        spend
    };

    const OP_NOP: u8 = 0x61;
    let mut non_push = vec![OP_NOP];
    non_push.extend(minimal_push(&body));
    let mut non_minimal = vec![0x4c, u8::try_from(body.len()).expect("a short body")];
    non_minimal.extend(&body);
    let mut oversized_argument = minimal_push(&vec![0xaa; pq::MAX_ARGUMENT_BYTES + 1]);
    oversized_argument.extend(minimal_push(&body));

    for (case, script) in [
        (
            "uncommitted body",
            pq_unlock_script(&[], &[OP_TRUE]).as_raw_bytes().to_vec(),
        ),
        ("non-push opcode", non_push),
        ("non-minimal body push", non_minimal),
        ("argument above the push limit", oversized_argument),
        ("empty input script", Vec::new()),
    ] {
        let result = verify_mempool(&with_script(script), NU8).await;
        assert!(is_script_failure(&result), "{case}: {result:?}");
    }
}

/// The mempool transaction verifier accepts a signed transaction of 320,000 bytes and rejects one
/// of 320,001 bytes as non-standard (with zero misbehavior score) after structural consensus
/// checks and before state lookups, while block verification still accepts the 320,001-byte
/// transaction.
#[tokio::test]
async fn the_mempool_limits_whole_transaction_size_to_320_000_bytes() {
    use zebra_chain::{serialization::ZcashSerialize as _, transparent};

    let _init_guard = zebra_test::init();

    assert_eq!(check::MAX_STANDARD_TX_SIZE, 320_000);

    let mut body = vec![OP_2DROP; 10];
    body.extend(KEY.body());
    let lock = lock_to(&body);
    let coin = transparent::PqOutput::new(amount(50_000_000), lock);
    let second_outpoint = OutPoint {
        hash: zebra_chain::transaction::Hash([0x88; 32]),
        index: 1,
    };

    let spend_of_size = |target_size: usize| -> Spend {
        let mut spend = standard_pq_spend();
        spend.parts.inputs.clear();
        spend.legacy_coins.clear();
        spend.pq_coins = vec![coin, coin];
        spend.parts.pq_inputs = vec![
            super::pq_input(super::PQ_OUTPOINT),
            super::pq_input(second_outpoint),
        ];
        spend.parts.outputs = vec![output(85_000_000, &super::p2pkh_script([0x21; 20]))];
        spend.parts.transparent_delta = 15_000_000;

        let sig0 = spend.signature(0);
        let sig1 = spend.signature(1);
        let script_with_tail = |sig: &[u8], last_filler: usize| {
            let args = signature_and_fillers(sig.to_vec(), 20, last_filler);
            let refs: Vec<&[u8]> = args.iter().map(Vec::as_slice).collect();
            let script = pq_unlock_script(&refs, &body);
            assert!(script.as_raw_bytes().len() <= check::MAX_STANDARD_PQ_SCRIPTSIG_SIZE);
            script
        };

        let first_tail = 3_500;
        let probe_tail = 3_500;
        spend.parts.pq_inputs[0].unlock_script = script_with_tail(&sig0, first_tail);
        spend.parts.pq_inputs[1].unlock_script = script_with_tail(&sig1, probe_tail);
        let probe_size = spend.transaction().zcash_serialized_size();
        let second_tail = if target_size >= probe_size {
            probe_tail + (target_size - probe_size)
        } else {
            probe_tail - (probe_size - target_size)
        };
        spend.parts.pq_inputs[1].unlock_script = script_with_tail(&sig1, second_tail);
        assert_eq!(spend.transaction().zcash_serialized_size(), target_size);
        spend
    };

    let at_limit = spend_of_size(check::MAX_STANDARD_TX_SIZE);
    let oversized = spend_of_size(check::MAX_STANDARD_TX_SIZE + 1);

    verify_mempool(&at_limit, NU8)
        .await
        .expect("the mempool accepts a 320,000-byte transaction");
    verify_block(&at_limit, NU8)
        .await
        .expect("a block accepts a 320,000-byte transaction");

    let error = TransactionError::NonStandardTransactionSize {
        size: check::MAX_STANDARD_TX_SIZE + 1,
    };
    assert_eq!(verify_mempool(&oversized, NU8).await, Err(error.clone()));
    assert_eq!(error.mempool_misbehavior_score(), 0);
    verify_block(&oversized, NU8)
        .await
        .expect("a block accepts a 320,001-byte transaction");
}
