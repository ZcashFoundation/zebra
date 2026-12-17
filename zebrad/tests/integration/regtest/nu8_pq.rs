//! End-to-end checks of post-quantum (PQ) transparent coins on a running Regtest node.
//!
//! A V7 transaction funds a PQ coin from NU8. A signed V7 transaction spends it through the
//! mempool. The address RPCs and verbose `getrawtransaction` find both transactions, before and
//! after the node restarts.

use std::{sync::Arc, time::Duration};

use color_eyre::eyre::{eyre, Result};
use serde_json::{json, Value};
use zcash_primitives::transaction::{
    zip248::{BundleId, BundleType, BundleVariant, ValuePoolDeltas},
    Authorized, TransactionData, TxVersion,
};
use zcash_protocol::value::ZatBalance;

use zebra_chain::{
    block::{Block, Height},
    parameters::{
        testnet::{ConfiguredActivationHeights, RegtestParameters},
        Network, NetworkKind, NetworkUpgrade,
    },
    serialization::{ZcashDeserializeInto as _, ZcashSerialize as _},
    transaction::{
        test_signing_pq::pq_unlock_script, LockTime, PqSigningKey, SigHasher, Transaction,
    },
    transparent::{self, pq_address},
};
use zebra_node_services::rpc_client::RpcRequestClient;
use zebra_rpc::server::{error::LegacyCode, OPENED_RPC_ENDPOINT_MSG};
use zebra_test::{args, prelude::*};

use super::nu7::{mempool, rejected, send};
use crate::common::{
    config::{os_assigned_rpc_port_config, read_listen_addr_from_logs, testdir},
    launch::{wait_for_mempool_activation, ZebradTestDirExt},
    regtest::MiningRpcMethods,
};

/// The height that NU8 activates at.
///
/// The coinbase output of block 1 matures at height 101, so one block before NU8 only the
/// network upgrade makes the funding transaction invalid.
const NU8: u32 = 102;

/// The value of the PQ coin that the funding transaction creates: 1 ZEC.
const PQ_VALUE: u64 = 100_000_000;

/// The value of the PQ coin that the spend returns to the same key: 0.5 ZEC.
const PQ_CHANGE: u64 = 50_000_000;

/// The fee of each transaction. It is above the ZIP 317 conventional fee of the spend, whose PQ
/// input script holds a Bonsai signature of about 7.8 kB.
const FEE: u64 = 100_000;

/// The script hash of the P2SH script whose redeem script is `OP_TRUE`. The miner address pays
/// to it, so the unlock script `[0x01, 0x51]` spends every coinbase output.
const OP_TRUE_SCRIPT_HASH: [u8; 20] = hex_literal::hex!("da1745e9b549bd0bfa1a569971c77eba30cd5a4b");

/// Returns a V7 transaction with these inputs and outputs that pays [`FEE`] from its transparent
/// value pool.
///
/// [`Transaction::test_v7`] states no value pool deltas, so this function rebuilds its data with
/// the transparent delta that pays the fee, and the fee entry that balances it.
fn v7(
    inputs: Vec<transparent::Input>,
    outputs: Vec<transparent::Output>,
    pq_inputs: Vec<transparent::PqInput>,
    pq_outputs: Vec<transparent::PqOutput>,
) -> Result<Transaction> {
    let unbalanced = Transaction::test_v7(
        inputs,
        outputs,
        pq_inputs,
        pq_outputs,
        LockTime::unlocked(),
        Height(0),
    );
    let unbalanced: &TransactionData<Authorized> = &unbalanced;
    let fee = ZatBalance::from_u64(FEE)?;
    let deltas = ValuePoolDeltas::from_entries(
        [(BundleType::TRANSPARENT, fee), (BundleType::FEE, -fee)]
            .map(|(kind, value)| (BundleId::new(kind, BundleVariant::DEFAULT), value)),
    )
    .map_err(|error| eyre!("{error:?}"))?;
    let data = TransactionData::from_parts_with_value_pool_deltas(
        TxVersion::V7,
        unbalanced.consensus_branch_id(),
        unbalanced.lock_time(),
        unbalanced.expiry_height(),
        deltas,
        unbalanced.transparent_bundle().cloned(),
        None,
        None,
        None,
        None,
        None,
        Default::default(),
    )
    .map_err(|error| eyre!("{error:?}"))?;

    let mut bytes = Vec::new();
    data.freeze()?.write(&mut bytes)?;
    Ok(bytes.zcash_deserialize_into()?)
}

/// Mines the block template at `height`.
async fn mine(client: &RpcRequestClient, network: &Network, height: u32) -> Result<Block> {
    let (block, template_height) = client.block_from_template(network).await?;
    assert_eq!(template_height, Height(height));
    client.submit_block(block.clone()).await?;
    Ok(block)
}

/// Mines the block template at `height` once it holds `transaction`.
async fn mine_with(
    client: &RpcRequestClient,
    network: &Network,
    height: u32,
    transaction: &Transaction,
) -> Result<Block> {
    let block = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let (block, template_height) = client.block_from_template(network).await?;
            assert_eq!(template_height, Height(height));
            if block
                .transactions
                .iter()
                .any(|tx| tx.hash() == transaction.hash())
            {
                return Ok::<_, color_eyre::Report>(block);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| eyre!("no height-{height} template holds {}", transaction.hash()))??;
    client.submit_block(block.clone()).await?;
    mempool(client, &[]).await?;
    Ok(block)
}

/// Calls `method` with `params`, and returns its result as JSON.
async fn call(client: &RpcRequestClient, method: &str, params: Value) -> Result<Value> {
    client
        .json_result_from_call(method, params.to_string())
        .await
        .map_err(|err| eyre!(err))
}

/// Checks the answers of the address RPCs for the lookup string `lookup`.
async fn check_address_rpcs(
    client: &RpcRequestClient,
    lookup: &str,
    balance: Value,
    txids: Value,
    utxos: Value,
) -> Result<()> {
    let addresses = json!([{ "addresses": [lookup] }]);
    assert_eq!(
        call(client, "getaddressbalance", addresses.clone()).await?,
        balance,
        "getaddressbalance",
    );
    assert_eq!(
        call(client, "getaddresstxids", addresses.clone()).await?,
        txids,
        "getaddresstxids",
    );
    assert_eq!(
        call(client, "getaddressutxos", addresses).await?,
        utxos,
        "getaddressutxos",
    );
    Ok(())
}

/// Checks what the RPCs say about the PQ coins of `lookup` after `spend` spent the coin that
/// `funding` created and returned [`PQ_CHANGE`] to the same lock.
async fn check_rpcs_after_spend(
    client: &RpcRequestClient,
    lookup: &str,
    lock: &transparent::PqLock,
    funding: &Transaction,
    spend: &Transaction,
) -> Result<()> {
    // The spend returns its change to the same lock, so the lock has received both PQ coins.
    check_address_rpcs(
        client,
        lookup,
        json!({ "balance": PQ_CHANGE, "received": PQ_VALUE + PQ_CHANGE }),
        json!([funding.hash().to_string(), spend.hash().to_string()]),
        json!([{
            "address": lookup,
            "txid": spend.hash().to_string(),
            "outputIndex": 1,
            "script": "",
            "satoshis": PQ_CHANGE,
            "height": NU8 + 1,
        }]),
    )
    .await?;

    // Each transaction has one legacy output, so its PQ output has the index 1.
    let pq_vout = |zec: f64, zat: u64| {
        json!([{
            "value": zec,
            "valueZat": zat,
            "n": 1,
            "parameterSet": "bonsai",
            "format": 0,
            "scheme": 1,
            "commitment": hex::encode(lock.commitment),
        }])
    };
    let verbose = |tx: &Transaction| {
        call(
            client,
            "getrawtransaction",
            json!([tx.hash().to_string(), 1]),
        )
    };

    let funding_json = verbose(funding).await?;
    assert_eq!(funding_json.get("pqvin"), None, "{funding_json}");
    assert_eq!(funding_json["pqvout"], pq_vout(1.0, PQ_VALUE));

    let spend_json = verbose(spend).await?;
    let unlock_script = &spend.pq_inputs()[0].unlock_script;
    assert_eq!(
        spend_json["pqvin"],
        json!([{
            "txid": funding.hash().to_string(),
            "vout": 1,
            "scriptSig": { "hex": hex::encode(unlock_script.as_raw_bytes()) },
            "sequence": u32::MAX,
        }]),
    );
    assert_eq!(spend_json["pqvout"], pq_vout(0.5, PQ_CHANGE));
    Ok(())
}

/// A V7 transaction funds a PQ coin from a legacy coinbase coin, a signed V7 transaction spends
/// it through the mempool, and both are mined from block templates. The address RPCs find the
/// coins by their lookup string, and verbose `getrawtransaction` shows the PQ inputs and outputs,
/// before and after the node restarts on the same state.
///
/// PQ inputs and outputs activate with V7 transactions at NU8, so the mempool and the block
/// verifier refuse the funding transaction one block before NU8.
#[tokio::test(flavor = "multi_thread")]
async fn fund_and_spend_pq_coin_across_nu8() -> Result<()> {
    let _init_guard = zebra_test::init();
    tokio::time::timeout(Duration::from_secs(300), async {
        let network = Network::new_regtest(RegtestParameters {
            activation_heights: ConfiguredActivationHeights {
                canopy: Some(1),
                nu5: Some(2),
                nu6: Some(4),
                nu6_1: Some(5),
                nu6_2: Some(6),
                nu6_3: Some(7),
                nu7: Some(8),
                nu8: Some(NU8),
                ..Default::default()
            },
            should_allow_unshielded_coinbase_spends: Some(true),
            ..Default::default()
        });
        let miner = transparent::Address::from_script_hash(network.kind(), OP_TRUE_SCRIPT_HASH);
        let mut config = os_assigned_rpc_port_config(false, &network)?;
        config.state.ephemeral = false;
        // Zebra finalizes a block only 1,000 blocks below the tip, so the restarted node reads
        // the PQ blocks from the backup of its non-finalized state. The second option makes
        // each block commit write the backup.
        config.state.should_backup_non_finalized_state = true;
        config.state.debug_skip_non_finalized_state_backup_task = true;
        config.mempool.debug_enable_at_height = Some(0);
        config.mining.miner_address = Some(miner.to_string().parse()?);
        let mut child = testdir()?
            .with_config(&mut config)?
            .spawn_child(args!["start"])?;
        let test_dir = child
            .dir
            .take()
            .expect("test directory is retained for restart");
        let rpc_address = read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?;
        let client = RpcRequestClient::new(rpc_address);
        wait_for_mempool_activation(&client).await?;

        let key = PqSigningKey::from_seed(&[0x13; PqSigningKey::SEED_BYTES]);
        let lock = key.lock();
        let lookup = pq_address::encode_lock(NetworkKind::Regtest, &lock)
            .expect("a Bonsai lock has format 0");

        // Fund a PQ coin from the miner's output in block 1, with legacy change.
        let coinbase = mine(&client, &network, 1).await?.transactions[0].clone();
        let coinbase_output = coinbase.outputs()[0].clone();
        assert_eq!(coinbase_output.lock_script, miner.script());
        let legacy_change = u64::from(coinbase_output.value) - PQ_VALUE - FEE;
        let funding = v7(
            vec![transparent::Input::PrevOut {
                outpoint: transparent::OutPoint {
                    hash: coinbase.hash(),
                    index: 0,
                },
                unlock_script: transparent::Script::new(&[0x01, 0x51]),
                sequence: u32::MAX,
            }],
            vec![transparent::Output::new(
                legacy_change.try_into()?,
                miner.script(),
            )],
            Vec::new(),
            vec![transparent::PqOutput::new(PQ_VALUE.try_into()?, lock)],
        )?;
        for height in 2..NU8 - 1 {
            mine(&client, &network, height).await?;
        }

        // One block before NU8, the mempool refuses the funding transaction. It has the consensus
        // branch ID of NU8, which the mempool checks before the transaction version.
        let data = hex::encode(funding.zcash_serialize_to_vec()?);
        let response: Value = serde_json::from_str(
            &client
                .text_from_call("sendrawtransaction", format!(r#"["{data}"]"#))
                .await?,
        )?;
        assert_eq!(response["error"]["code"], i32::from(LegacyCode::Verify));
        let message = response["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("transaction uses an incorrect consensus branch id"),
            "{message}",
        );
        mempool(&client, &[]).await?;

        // The block verifier refuses it in the same block. The transaction has the consensus
        // branch ID of NU8, and the block has the one of NU7.
        let (before_nu8, height) = client.block_from_template(&network).await?;
        assert_eq!(height, Height(NU8 - 1));
        let mut with_funding = before_nu8.clone();
        with_funding.transactions.push(Arc::new(funding.clone()));
        Arc::make_mut(&mut with_funding.header).merkle_root =
            with_funding.transactions.iter().collect();
        let reason = rejected(&client, &with_funding).await?;
        assert!(
            reason.contains("wrongtransactionconsensusbranchid"),
            "{reason}"
        );
        client.submit_block(before_nu8).await?;

        // The NU8 activation block mines it.
        send(&client, &funding).await?;
        mempool(&client, &[funding.hash()]).await?;
        mine_with(&client, &network, NU8, &funding).await?;

        // The PQ coin follows the funding transaction's legacy output.
        let pq_outpoint = transparent::OutPoint {
            hash: funding.hash(),
            index: 1,
        };
        check_address_rpcs(
            &client,
            &lookup,
            json!({ "balance": PQ_VALUE, "received": PQ_VALUE }),
            json!([funding.hash().to_string()]),
            json!([{
                "address": lookup,
                "txid": funding.hash().to_string(),
                "outputIndex": pq_outpoint.index,
                "script": "",
                "satoshis": PQ_VALUE,
                "height": NU8,
            }]),
        )
        .await?;

        // Spend the PQ coin to the miner, and return the change to the same lock. A signature
        // digest doesn't cover input scripts, so signing the unsigned spend signs the spend.
        let payment =
            transparent::Output::new((PQ_VALUE - PQ_CHANGE - FEE).try_into()?, miner.script());
        let change = transparent::PqOutput::new(PQ_CHANGE.try_into()?, lock);
        let pq_input = |unlock_script| transparent::PqInput {
            outpoint: pq_outpoint,
            sequence: u32::MAX,
            unlock_script,
        };
        let unsigned = v7(
            Vec::new(),
            vec![payment.clone()],
            vec![pq_input(transparent::Script::new(&[]))],
            vec![change],
        )?;
        // The only PQ input of the spend spends the only PQ output of the funding transaction.
        let sighasher = SigHasher::new(
            &unsigned,
            NetworkUpgrade::Nu8,
            Arc::new(Vec::new()),
            Arc::new(
                unsigned
                    .pq_spent_outpoints()
                    .zip(funding.pq_outputs())
                    .collect(),
            ),
        )?;
        let signature = key.sign_pq_input(&sighasher, 0);
        let spend = v7(
            Vec::new(),
            vec![payment],
            vec![pq_input(pq_unlock_script(&[&signature], &key.body()))],
            vec![change],
        )?;
        send(&client, &spend).await?;
        mempool(&client, &[spend.hash()]).await?;
        let spend_block = mine_with(&client, &network, NU8 + 1, &spend).await?;
        check_rpcs_after_spend(&client, &lookup, &lock, &funding, &spend).await?;

        // Restart the node on the same state.
        #[cfg(unix)]
        crate::common::zcashd_compat::launch::send_signal(child.id(), "-TERM")?;
        #[cfg(not(unix))]
        child.kill(true)?;
        let output = child.wait_with_output()?;
        #[cfg(unix)]
        output.assert_success()?;
        #[cfg(not(unix))]
        output.assert_was_killed()?;

        let mut child = test_dir.spawn_child(args!["start"])?;
        let rpc_address = read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?;
        let client = RpcRequestClient::new(rpc_address);
        wait_for_mempool_activation(&client).await?;
        let tip: String = client
            .json_result_from_call("getbestblockhash", "[]")
            .await
            .map_err(|err| eyre!(err))?;
        assert_eq!(tip, spend_block.hash().to_string());
        check_rpcs_after_spend(&client, &lookup, &lock, &funding, &spend).await?;

        child.kill(false)?;
        let output = child.wait_with_output()?;
        output.assert_was_killed()?;
        output.assert_failure()?;
        Ok(())
    })
    .await?
}

/// A node whose miner address is a post-quantum (PQ) lookup string mines blocks whose V7 coinbase
/// transactions pay the PQ key with a PQ output ([ZIP 273]). The address RPCs find the coinbase
/// PQ coins, and a signed V7 transaction spends one through the mempool once it matures
/// ([ZIP 248]).
///
/// The network allows unshielded coinbase spends, so the spend can pay a legacy output.
///
/// [ZIP 248]: https://zips.z.cash/zip-0248
/// [ZIP 273]: https://zips.z.cash/zip-0273
#[tokio::test(flavor = "multi_thread")]
async fn mine_to_a_pq_address_and_spend_the_coinbase_pq_coin() -> Result<()> {
    let _init_guard = zebra_test::init();
    tokio::time::timeout(Duration::from_secs(300), async {
        let network = Network::new_regtest(RegtestParameters {
            activation_heights: ConfiguredActivationHeights {
                nu7: Some(1),
                nu8: Some(1),
                ..Default::default()
            },
            should_allow_unshielded_coinbase_spends: Some(true),
            ..Default::default()
        });
        let key = PqSigningKey::from_seed(&[0x17; PqSigningKey::SEED_BYTES]);
        let lock = key.lock();
        let lookup = pq_address::encode_lock(NetworkKind::Regtest, &lock)
            .expect("a Bonsai lock has format 0");

        let mut config = os_assigned_rpc_port_config(false, &network)?;
        config.mempool.debug_enable_at_height = Some(0);
        config.mining.miner_address = Some(lookup.parse()?);
        let mut child = testdir()?
            .with_config(&mut config)?
            .spawn_child(args!["start"])?;
        let rpc_address = read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?;
        let client = RpcRequestClient::new(rpc_address);
        wait_for_mempool_activation(&client).await?;

        // The coinbase transaction pays the miner reward to the PQ key, after any legacy outputs.
        let coinbase = mine(&client, &network, 1).await?.transactions[0].clone();
        assert_eq!(coinbase.version(), 7);
        let [reward] = coinbase.pq_outputs()[..] else {
            return Err(eyre!("the coinbase has one PQ output: {coinbase:?}"));
        };
        assert_eq!(reward.lock, lock);
        assert!(u64::from(reward.value) > FEE);
        let outpoint = transparent::OutPoint {
            hash: coinbase.hash(),
            index: u32::try_from(coinbase.outputs().len())?,
        };
        check_address_rpcs(
            &client,
            &lookup,
            json!({ "balance": u64::from(reward.value), "received": u64::from(reward.value) }),
            json!([coinbase.hash().to_string()]),
            json!([{
                "address": lookup,
                "txid": coinbase.hash().to_string(),
                "outputIndex": outpoint.index,
                "script": "",
                "satoshis": u64::from(reward.value),
                "height": 1,
            }]),
        )
        .await?;

        // Spend the coinbase PQ coin to a legacy output. A signature digest doesn't cover input
        // scripts, so signing the unsigned spend signs the spend.
        let miner = transparent::Address::from_script_hash(network.kind(), OP_TRUE_SCRIPT_HASH);
        let payment =
            transparent::Output::new((u64::from(reward.value) - FEE).try_into()?, miner.script());
        let pq_input = |unlock_script| transparent::PqInput {
            outpoint,
            sequence: u32::MAX,
            unlock_script,
        };
        let unsigned = v7(
            Vec::new(),
            vec![payment.clone()],
            vec![pq_input(transparent::Script::new(&[]))],
            Vec::new(),
        )?;
        let sighasher = SigHasher::new(
            &unsigned,
            NetworkUpgrade::Nu8,
            Arc::new(Vec::new()),
            Arc::new(vec![(outpoint, reward)]),
        )?;
        let signature = key.sign_pq_input(&sighasher, 0);
        let spend = v7(
            Vec::new(),
            vec![payment],
            vec![pq_input(pq_unlock_script(&[&signature], &key.body()))],
            Vec::new(),
        )?;

        // The coin matures 100 blocks after its coinbase, so the mempool refuses the spend for the
        // block at height 100.
        for height in 2..100 {
            mine(&client, &network, height).await?;
        }
        let data = hex::encode(spend.zcash_serialize_to_vec()?);
        let response: Value = serde_json::from_str(
            &client
                .text_from_call("sendrawtransaction", format!(r#"["{data}"]"#))
                .await?,
        )?;
        let message = response["error"]["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("immature transparent coinbase spend"),
            "{response}"
        );
        mempool(&client, &[]).await?;

        // The block at height 101 mines it.
        mine(&client, &network, 100).await?;
        send(&client, &spend).await?;
        mempool(&client, &[spend.hash()]).await?;
        mine_with(&client, &network, 101, &spend).await?;

        // The spent coin is gone, and the 100 later coinbase transactions paid the key too.
        let utxos = call(
            &client,
            "getaddressutxos",
            json!([{ "addresses": [lookup] }]),
        )
        .await?;
        let utxos = utxos.as_array().expect("the reply is an array");
        assert_eq!(utxos.len(), 100);
        assert!(utxos
            .iter()
            .all(|utxo| utxo["txid"] != json!(coinbase.hash().to_string())));

        child.kill(false)?;
        let output = child.wait_with_output()?;
        output.assert_was_killed()?;
        output.assert_failure()?;
        Ok(())
    })
    .await?
}
