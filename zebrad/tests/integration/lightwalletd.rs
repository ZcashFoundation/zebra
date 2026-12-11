//! `lightwalletd` tests against a populated local Regtest state.

use color_eyre::eyre::{eyre, Result};
use serde::de::DeserializeOwned;
use serde_json::Value;

use zebra_chain::{
    block::{self, Height},
    parameters::{testnet::ConfiguredActivationHeights, Network},
    serialization::ZcashDeserializeInto,
    transaction::Transaction,
};
use zebra_node_services::rpc_client::RpcRequestClient;
use zebra_rpc::server::OPENED_RPC_ENDPOINT_MSG;
use zebra_test::args;

use crate::common::{
    config::{os_assigned_rpc_port_config, read_listen_addr_from_logs, testdir},
    launch::ZebradTestDirExt,
    lightwalletd::{
        wallet_grpc::{
            connect_to_lightwalletd, Address, AddressList, BlockId, BlockRange, ChainSpec, Empty,
            GetAddressUtxosArg, GetSubtreeRootsArg, LightwalletdRpcClient, ShieldedProtocol,
            TransparentAddressBlockFilter, TxFilter,
        },
        LightWalletdTestDirExt,
    },
    test_type::TestType,
};

/// The height of the generated Regtest chain.
const TIP: u32 = 120;

/// A UTXO as `(txid, output index, value, height)`, in the shape both APIs can produce.
type Utxo = (Option<String>, Option<u64>, Option<i64>, Option<u64>);

/// Check the gRPC methods a wallet calls, with `lightwalletd` synced from `zebrad` on a
/// populated Regtest state. Each answer must match what `zebrad` returns for the same query.
///
/// `SendTransaction` and the mempool methods need valid transactions, so
/// `e2e::mainnet::tip_lwd::lwd_rpc_send_tx` covers them.
#[tokio::test]
#[ignore = "needs lightwalletd"]
async fn wallet_grpc() -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu5: Some(1),
            nu6_3: Some(1),
            ..Default::default()
        }
        .into(),
    );

    let state_dir = testdir()?;
    let cache_dir = state_dir.path().join("state");
    let tip_hash = zebra_state::mock::build(cache_dir.clone(), &network, Height(TIP))
        .map_err(|error| eyre!(error))?;

    let mut config = os_assigned_rpc_port_config(false, &network)?;
    config.state.cache_dir = cache_dir;
    config.state.ephemeral = false;
    config.network.cache_dir = zebra_network::CacheDir::disabled();

    let test_type = TestType::LaunchWithEmptyState {
        launches_lightwalletd: true,
    };
    let mut zebrad = testdir()?
        .with_exact_config(&config)?
        .spawn_child(args!["start"])?
        .with_timeout(test_type.zebrad_timeout())?;
    let rpc_address = read_listen_addr_from_logs(&mut zebrad, OPENED_RPC_ENDPOINT_MSG)?;
    let zebra = RpcRequestClient::new(rpc_address);

    let (failure_messages, ignore_messages) = test_type.lightwalletd_failure_messages();
    let (lightwalletd, lightwalletd_port) = testdir()?
        .with_lightwalletd_config(rpc_address)?
        .spawn_lightwalletd_child(None, test_type)?;
    let mut lightwalletd = lightwalletd
        .with_timeout(test_type.lightwalletd_timeout())?
        .with_failure_regex_iter(failure_messages, ignore_messages);
    lightwalletd.expect_stdout_line_matches(format!("Waiting for block: {}", TIP + 1))?;

    let mut wallet = connect_to_lightwalletd(lightwalletd_port).await?;

    check_blocks(&mut wallet, &zebra, tip_hash).await?;
    check_transparent_address(&mut wallet, &zebra).await?;
    check_tree_state(&mut wallet, &zebra, tip_hash).await?;
    check_subtree_roots(&mut wallet, &zebra).await?;

    let info = wallet.get_lightd_info(Empty {}).await?.into_inner();
    assert_eq!(info.zcashd_subversion, zebrad::application::user_agent());
    assert_eq!(info.block_height, u64::from(TIP));

    lightwalletd.kill(false)?;
    zebrad.kill(false)?;

    Ok(())
}

/// Calls a `zebrad` JSON-RPC method.
async fn rpc<T: DeserializeOwned>(
    zebra: &RpcRequestClient,
    method: &str,
    params: String,
) -> Result<T> {
    zebra
        .json_result_from_call(method, params)
        .await
        .map_err(|error| eyre!(error))
}

fn height_range(start: u64, end: u64) -> BlockRange {
    BlockRange {
        start: Some(BlockId {
            height: start,
            hash: vec![],
        }),
        end: Some(BlockId {
            height: end,
            hash: vec![],
        }),
    }
}

/// Checks `GetLatestBlock`, `GetBlock`, `GetBlockRange`, and `GetTransaction`.
async fn check_blocks(
    wallet: &mut LightwalletdRpcClient,
    zebra: &RpcRequestClient,
    tip_hash: block::Hash,
) -> Result<()> {
    let latest = wallet.get_latest_block(ChainSpec {}).await?.into_inner();
    assert_eq!(latest.height, u64::from(TIP));
    assert_eq!(latest.hash, tip_hash.0.to_vec());

    let tip_block = wallet
        .get_block(BlockId {
            height: u64::from(TIP),
            hash: vec![],
        })
        .await?
        .into_inner();
    assert_eq!(tip_block.height, u64::from(TIP));
    let zebra_tip: Value = rpc(zebra, "getblock", format!(r#"["{TIP}", 1]"#)).await?;
    let metadata = tip_block
        .chain_metadata
        .ok_or_else(|| eyre!("the tip block has chain metadata"))?;
    let sapling_size = zebra_tip["trees"]["sapling"]["size"]
        .as_u64()
        .ok_or_else(|| eyre!("getblock returns the Sapling tree size"))?;
    assert!(sapling_size > 0, "the fixture has Sapling notes");
    assert_eq!(
        u64::from(metadata.sapling_commitment_tree_size),
        sapling_size
    );
    assert_eq!(
        Some(u64::from(metadata.orchard_commitment_tree_size)),
        zebra_tip["trees"]["orchard"]["size"].as_u64(),
    );

    let mut range = wallet
        .get_block_range(height_range(1, 10))
        .await?
        .into_inner();
    let mut expected_height = 1;
    while let Some(block) = range.message().await? {
        assert_eq!(block.height, expected_height);
        expected_height += 1;
    }
    assert_eq!(expected_height, 11);

    let coinbase_txid = zebra_tip["tx"][0]
        .as_str()
        .ok_or_else(|| eyre!("the tip block has a coinbase transaction"))?;
    let transaction = wallet
        .get_transaction(TxFilter {
            block: None,
            index: 0,
            hash: hex::decode(coinbase_txid)?.into_iter().rev().collect(),
        })
        .await?
        .into_inner();
    assert_eq!(transaction.height, u64::from(TIP));

    Ok(())
}

/// Checks the transparent address methods for an address with funding and spending
/// transactions.
async fn check_transparent_address(
    wallet: &mut LightwalletdRpcClient,
    zebra: &RpcRequestClient,
) -> Result<()> {
    // The fixture spends the first coinbase output later.
    let (first_coinbase_txid, address) = coinbase_address(zebra, 1).await?;

    let zebra_txids: Vec<String> = rpc(
        zebra,
        "getaddresstxids",
        format!(r#"[{{"addresses": ["{address}"], "start": 1, "end": {TIP}}}]"#),
    )
    .await?;
    assert!(
        zebra_txids.len() > 1,
        "the address has more than one transaction"
    );
    let mut txids = wallet
        .get_taddress_txids(TransparentAddressBlockFilter {
            address: address.clone(),
            range: Some(height_range(1, u64::from(TIP))),
        })
        .await?
        .into_inner();
    let mut wallet_txids = Vec::new();
    while let Some(transaction) = txids.message().await? {
        let transaction: Transaction = transaction.data.zcash_deserialize_into()?;
        wallet_txids.push(transaction.hash().to_string());
    }
    assert_eq!(wallet_txids, zebra_txids);

    // The fixture pays each block's coinbase to one of ten addresses, so block 2 pays another.
    let (_, second_address) = coinbase_address(zebra, 2).await?;
    assert_ne!(address, second_address);
    check_balance(wallet, zebra, &[address.clone(), second_address]).await?;
    check_utxos(wallet, zebra, &address, &first_coinbase_txid).await
}

/// Returns the coinbase transaction ID of the block at `height`, and the address it pays.
async fn coinbase_address(zebra: &RpcRequestClient, height: u32) -> Result<(String, String)> {
    let block: Value = rpc(zebra, "getblock", format!(r#"["{height}", 1]"#)).await?;
    let txid = block["tx"][0]
        .as_str()
        .ok_or_else(|| eyre!("block {height} has a coinbase transaction"))?
        .to_string();
    let coinbase: Value = rpc(zebra, "getrawtransaction", format!(r#"["{txid}", 1]"#)).await?;
    let address = coinbase["vout"][0]["scriptPubKey"]["addresses"][0]
        .as_str()
        .ok_or_else(|| eyre!("the block {height} coinbase pays a transparent address"))?
        .to_string();
    Ok((txid, address))
}

/// Checks `GetTaddressBalance` for each address, and that `GetTaddressBalanceStream` adds
/// up the balances of all of them.
async fn check_balance(
    wallet: &mut LightwalletdRpcClient,
    zebra: &RpcRequestClient,
    addresses: &[String],
) -> Result<()> {
    let mut total = 0;
    for address in addresses {
        let zebra_balance: Value = rpc(
            zebra,
            "getaddressbalance",
            format!(r#"[{{"addresses": ["{address}"]}}]"#),
        )
        .await?;
        let zebra_balance = zebra_balance["balance"]
            .as_i64()
            .ok_or_else(|| eyre!("getaddressbalance returns a balance"))?;
        assert!(zebra_balance > 0);

        let balance = wallet
            .get_taddress_balance(AddressList {
                addresses: vec![address.clone()],
            })
            .await?
            .into_inner();
        assert_eq!(balance.value_zat, zebra_balance);
        total += zebra_balance;
    }

    let stream = addresses.iter().map(|address| Address {
        address: address.clone(),
    });
    let balance_stream = wallet
        .get_taddress_balance_stream(tokio_stream::iter(stream.collect::<Vec<_>>()))
        .await?
        .into_inner();
    assert_eq!(balance_stream.value_zat, total);

    Ok(())
}

/// Checks `GetAddressUtxos` and `GetAddressUtxosStream`, and that the spent output is gone.
async fn check_utxos(
    wallet: &mut LightwalletdRpcClient,
    zebra: &RpcRequestClient,
    address: &str,
    spent_txid: &str,
) -> Result<()> {
    let zebra_utxos: Vec<Value> = rpc(
        zebra,
        "getaddressutxos",
        format!(r#"[{{"addresses": ["{address}"]}}]"#),
    )
    .await?;
    let zebra_utxos: Vec<Utxo> = zebra_utxos
        .iter()
        .map(|utxo| {
            (
                utxo["txid"].as_str().map(ToString::to_string),
                utxo["outputIndex"].as_u64(),
                utxo["satoshis"].as_i64(),
                utxo["height"].as_u64(),
            )
        })
        .collect();
    assert!(zebra_utxos.len() > 2, "the address has more than two UTXOs");
    assert!(
        zebra_utxos
            .iter()
            .all(|(txid, ..)| txid.as_deref() != Some(spent_txid)),
        "the spent first coinbase output is not a UTXO"
    );

    let wallet_utxo = |txid: &[u8], index: i32, value: i64, height: u64| -> Utxo {
        let txid: Vec<u8> = txid.iter().rev().copied().collect();
        (
            Some(hex::encode(txid)),
            u64::try_from(index).ok(),
            Some(value),
            Some(height),
        )
    };
    let arg = |max_entries| GetAddressUtxosArg {
        addresses: vec![address.to_string()],
        start_height: 1,
        max_entries,
    };

    let utxos: Vec<Utxo> = wallet
        .get_address_utxos(arg(0))
        .await?
        .into_inner()
        .address_utxos
        .iter()
        .map(|utxo| wallet_utxo(&utxo.txid, utxo.index, utxo.value_zat, utxo.height))
        .collect();
    assert_eq!(utxos, zebra_utxos);

    let mut utxo_stream = wallet.get_address_utxos_stream(arg(2)).await?.into_inner();
    let mut streamed_utxos = Vec::new();
    while let Some(utxo) = utxo_stream.message().await? {
        streamed_utxos.push(wallet_utxo(
            &utxo.txid,
            utxo.index,
            utxo.value_zat,
            utxo.height,
        ));
    }
    assert_eq!(streamed_utxos, zebra_utxos[..2]);

    Ok(())
}

/// Checks `GetTreeState` at the tip.
async fn check_tree_state(
    wallet: &mut LightwalletdRpcClient,
    zebra: &RpcRequestClient,
    tip_hash: block::Hash,
) -> Result<()> {
    let tree_state = wallet
        .get_tree_state(BlockId {
            height: u64::from(TIP),
            hash: vec![],
        })
        .await?
        .into_inner();
    let zebra_tree_state: Value = rpc(zebra, "z_gettreestate", format!(r#"["{TIP}"]"#)).await?;
    assert_eq!(tree_state.height, u64::from(TIP));
    assert_eq!(tree_state.hash, tip_hash.to_string());

    for (pool, wallet_tree) in [
        ("sapling", &tree_state.sapling_tree),
        ("orchard", &tree_state.orchard_tree),
    ] {
        let zebra_tree = zebra_tree_state[pool]["commitments"]["finalState"]
            .as_str()
            .ok_or_else(|| eyre!("z_gettreestate returns the {pool} tree"))?;
        assert!(!zebra_tree.is_empty(), "the fixture has a {pool} tree");
        assert_eq!(wallet_tree, zebra_tree);
    }

    Ok(())
}

/// Checks `GetSubtreeRoots` for each shielded pool.
async fn check_subtree_roots(
    wallet: &mut LightwalletdRpcClient,
    zebra: &RpcRequestClient,
) -> Result<()> {
    for (pool, protocol) in [
        ("sapling", ShieldedProtocol::Sapling),
        ("orchard", ShieldedProtocol::Orchard),
    ] {
        let zebra_subtrees: Value = rpc(
            zebra,
            "z_getsubtreesbyindex",
            format!(r#"["{pool}", 0, 2]"#),
        )
        .await?;
        let zebra_subtrees: Vec<(Option<String>, Option<u64>)> = zebra_subtrees["subtrees"]
            .as_array()
            .ok_or_else(|| eyre!("z_getsubtreesbyindex returns subtrees"))?
            .iter()
            .map(|subtree| {
                (
                    subtree["root"].as_str().map(ToString::to_string),
                    subtree["end_height"].as_u64(),
                )
            })
            .collect();
        assert!(
            !zebra_subtrees.is_empty(),
            "the fixture has {pool} subtrees"
        );

        let mut subtrees = wallet
            .get_subtree_roots(GetSubtreeRootsArg {
                start_index: 0,
                shielded_protocol: protocol.into(),
                max_entries: 2,
            })
            .await?
            .into_inner();
        let mut wallet_subtrees = Vec::new();
        while let Some(subtree) = subtrees.message().await? {
            wallet_subtrees.push((
                Some(hex::encode(&subtree.root_hash)),
                Some(subtree.completing_block_height),
            ));
        }
        assert_eq!(wallet_subtrees, zebra_subtrees);
    }

    Ok(())
}
