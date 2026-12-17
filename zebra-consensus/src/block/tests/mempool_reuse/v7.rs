//! The block verifier's reuse of the mempool's verification of a V7 transaction ([ZIP 248]).
//!
//! [ZIP 248]: https://zips.z.cash/zip-0248

use zebra_chain::{
    parameters::subsidy::{block_subsidy, nsm_fee_contribution},
    serialization::ZcashSerialize,
    transaction::TransparentSigningKey,
};

use super::*;

/// The height of the test blocks, where NU8 is active on [`nu8_network`].
const HEIGHT: Height = Height(11);

/// A Regtest network with NU7 active from height 5 and NU8 from height 10.
fn nu8_network() -> Network {
    Network::new_regtest(
        ConfiguredActivationHeights {
            nu7: Some(5),
            nu8: Some(10),
            ..Default::default()
        }
        .into(),
    )
}

/// A state whose best chain has `output` at every outpoint, and which accepts every block,
/// nullifier and anchor.
fn state_with(output: transparent::Output) -> State {
    BoxCloneService::new(service_fn(move |request| {
        let utxo = transparent::Utxo::new(output.clone(), Height(1), false);

        ready(Ok(match request {
            zs::Request::KnownBlock(_) => zs::Response::KnownBlock(None),
            zs::Request::MiningCandidate(_) => zs::Response::MiningCandidate(None),
            zs::Request::AwaitUtxo(_) => zs::Response::Utxo(utxo),
            zs::Request::UnspentBestChainUtxo(_) => zs::Response::UnspentBestChainUtxo(Some(utxo)),
            zs::Request::CheckBestChainTipNullifiersAndAnchors(_) => {
                zs::Response::ValidBestChainTipNullifiersAndAnchors
            }
            zs::Request::CommitSemanticallyVerifiedBlock(block) => {
                zs::Response::Committed(block.hash)
            }
            _ => panic!("unexpected state request: {request:?}"),
        }))
    }))
}

/// A block at [`HEIGHT`] on `network` with `transaction` after a V5 coinbase transaction, which
/// claims the block subsidy and the part of `fee` that the miner gets from NU7.
fn block_with_fee(
    network: &Network,
    transaction: Arc<Transaction>,
    fee: Amount<NonNegative>,
) -> Arc<Block> {
    let subsidy = block_subsidy(HEIGHT, network).unwrap();
    let miner_fee = (fee - nsm_fee_contribution(HEIGHT, network, fee)).unwrap();
    let coinbase = Arc::new(Transaction::test_v5(
        NetworkUpgrade::Nu8,
        vec![transparent::Input::Coinbase {
            height: HEIGHT,
            data: vec![0],
            sequence: u32::MAX,
        }],
        vec![transparent::Output::new(
            (subsidy + miner_fee).unwrap(),
            transparent::Script::new(&[0xac]),
        )],
        LockTime::unlocked(),
        HEIGHT,
    ));
    let genesis = block::genesis::regtest_genesis_block();
    let mut header = *genesis.header;
    header.previous_block_hash = genesis.hash();
    let transactions = vec![coinbase, transaction];
    header.merkle_root = transactions.iter().map(|tx| tx.hash()).collect();

    Arc::new(Block {
        header: Arc::new(header),
        transactions,
    })
}

/// Returns `transaction`, which spends a P2PKH output with its first input, with one bit of that
/// input's signature flipped.
fn with_broken_signature(transaction: &Transaction) -> Arc<Transaction> {
    let inputs = transaction.inputs();
    let transparent::Input::PrevOut { unlock_script, .. } = &inputs[0] else {
        unreachable!("the test transaction spends a previous output")
    };
    let unlock_script = unlock_script.as_raw_bytes();

    let mut bytes = transaction.zcash_serialize_to_vec().unwrap();
    let position = bytes
        .windows(unlock_script.len())
        .position(|window| window == unlock_script)
        .expect("the transaction's bytes have its unlock script");
    // The script starts with the length of its first push, the signature and one hash type
    // byte, so this is the last byte of the signature.
    bytes[position + usize::from(unlock_script[0]) - 1] ^= 1;

    bytes.zcash_deserialize_into().unwrap()
}

/// A block with a V7 transaction gets the same verdict when the block verifier takes the
/// mempool's verification of that transaction, and only checks the block context rules for it
/// again, as when it verifies the transaction itself.
///
/// The transaction is signed, and the mempool transaction verifier makes the mempool's entry.
/// The block's coinbase transaction claims the fee of that entry, so the block verifier only
/// accepts the block if it gets the same fee on both paths. A block with the same transaction
/// and a broken signature is rejected on both paths: it has the mined ID of the mempool's entry,
/// but not its authorizing data, so the block verifier does not take the entry for it.
#[tokio::test]
async fn v7_transaction_gets_the_same_verdict_with_and_without_the_mempools_verification() {
    let _init_guard = zebra_test::init();
    let network = nu8_network();

    let key = TransparentSigningKey::random();
    let spent_output = transparent::Output::new(
        1_000_000.try_into().unwrap(),
        key.address(network.kind()).script(),
    );
    let spent_outpoint = transparent::OutPoint {
        hash: [8; 32].into(),
        index: 0,
    };
    let transaction = Arc::new(
        Transaction::signed_transparent_v7(
            &network,
            HEIGHT,
            &key,
            &[(spent_outpoint, spent_output.clone())],
            &[],
        )
        .unwrap(),
    );
    assert_eq!(transaction.version(), 7);

    // The mempool verifies a transaction for the block after its tip.
    let mut entry =
        transaction::MempoolTxVerifier::new_for_tests(&network, state_with(spent_output.clone()))
            .oneshot(transaction::MempoolRequest {
                transaction: transaction.clone().into(),
                height: HEIGHT,
            })
            .await
            .expect("the mempool transaction verifier accepts the transaction")
            .transaction;
    entry.height = Some(Height(HEIGHT.0 - 1));
    let fee = entry.miner_fee;
    assert_eq!(
        transaction.value_pool_deltas().fee().map(u64::from),
        Some(u64::from(fee)),
        "the mempool's fee is the fee that the transaction states"
    );

    let valid = block_with_fee(&network, transaction.clone(), fee);
    let broken = with_broken_signature(&transaction);
    assert_eq!(broken.hash(), transaction.hash());
    let broken = block_with_fee(&network, broken, fee);

    // A block, whether the mempool has verified its transaction's mined ID, whether the block
    // is valid, and the number of transactions that the block verifier sends to the
    // transaction verifier after the coinbase transaction.
    for (name, block, in_mempool, is_valid, dispatched) in [
        ("valid, in the mempool", &valid, true, true, 0),
        ("valid, not in the mempool", &valid, false, true, 1),
        ("broken, in the mempool", &broken, true, false, 1),
        ("broken, not in the mempool", &broken, false, false, 1),
    ] {
        let entries = if in_mempool {
            vec![entry.clone()]
        } else {
            Vec::new()
        };
        let (result, calls) = verify(
            &network,
            block.clone(),
            mempool(block, entries),
            state_with(spent_output.clone()),
        )
        .await;

        if is_valid {
            assert_eq!(result.unwrap(), block.hash(), "{name}");
        } else {
            assert!(
                matches!(
                    result,
                    Err(VerifyBlockError::Transaction(TransactionError::Script(
                        zebra_script::Error::ScriptInvalid
                    )))
                ),
                "{name}: {result:?}"
            );
        }
        assert_eq!(
            calls.non_coinbase.load(Ordering::SeqCst),
            dispatched,
            "{name}"
        );
        assert_eq!(
            calls.commits.load(Ordering::SeqCst),
            usize::from(is_valid),
            "{name}"
        );
    }
}
