//! A real non-coinbase Ironwood spend through two nodes' mempools, mining and persisted state.

use std::{convert::Infallible, time::Duration};

use color_eyre::eyre::{eyre, Result};
use hex::FromHex as _;
use incrementalmerkletree::{Hashable, Level};
use orchard::{
    keys::{FullViewingKey, Scope, SpendAuthorizingKey, SpendingKey},
    tree::MerkleHashOrchard,
};
use zcash_primitives::transaction::{
    builder::{BuildConfig, Builder, BundlePadding},
    fees::zip317::{self, FeeRule},
    TxVersion,
};
use zcash_protocol::value::Zatoshis;
use zcash_transparent::{
    address::TransparentAddress,
    builder::{NoPqKeys, TransparentSigningSet},
    bundle::{OutPoint, TxOut},
};
use zebra_chain::{
    block::{
        self, merkle::AuthDataRoot, ChainHistoryBlockTxAuthCommitmentHash, ChainHistoryMmrRootHash,
        Height,
    },
    parameters::{testnet::ConfiguredActivationHeights, Network},
    serialization::{BytesInDisplayOrder as _, ZcashDeserializeInto as _, ZcashSerialize as _},
    transaction::{AuthDigest, Transaction},
    transparent,
};
use zebra_node_services::rpc_client::RpcRequestClient;
use zebra_rpc::server::OPENED_RPC_ENDPOINT_MSG;
use zebra_test::{args, prelude::*};

use super::nu7::{mempool, send};
use crate::common::{
    config::{os_assigned_rpc_port_config, read_listen_addr_from_logs, testdir},
    launch::{kill_and_assert_stopped, wait_for_mempool_activation, ZebradTestDirExt},
    regtest::MiningRpcMethods,
};

const NOTE_VALUE: u64 = 100_000_000;

fn builder(
    network: &Network,
    height: u32,
    anchor: orchard::Anchor,
) -> Result<Builder<Network, ()>> {
    let mut builder = Builder::new(
        network.clone(),
        height.into(),
        BuildConfig::Standard {
            sapling_anchor: None,
            orchard_anchor: None,
            ironwood_anchor: Some(anchor),
            orchard_padding: BundlePadding::DEFAULT,
            ironwood_padding: BundlePadding::DEFAULT,
        },
    );
    builder
        .propose_version::<Infallible>(TxVersion::V7)
        .map_err(|err| eyre!("cannot select V7: {err}"))?;
    Ok(builder)
}

fn build(
    builder: Builder<Network, ()>,
    transparent_keys: &TransparentSigningSet,
    orchard_keys: &[SpendAuthorizingKey],
) -> Result<Transaction> {
    let prover = zebra_consensus::sapling_prover();
    let built = builder
        .build(
            transparent_keys,
            &NoPqKeys,
            &[],
            orchard_keys,
            rand::rng(),
            prover,
            prover,
            &FeeRule::standard(),
        )
        .map_err(|err| eyre!("SDK build failed: {err:?}"))?;
    let sdk = built.transaction();
    let mut raw = Vec::new();
    sdk.write(&mut raw)?;
    let parsed = raw.as_slice().zcash_deserialize_into::<Transaction>()?;
    let sdk_digest: [u8; 32] = sdk
        .auth_commitment(&())?
        .as_ref()
        .try_into()
        .map_err(|_| eyre!("SDK V7 authorizing digest is not 32 bytes"))?;
    assert_eq!(parsed.auth_digest(), Some(AuthDigest(sdk_digest)));
    assert_eq!(parsed.zcash_serialize_to_vec()?, raw);
    Ok(parsed)
}

async fn template_with(
    client: &RpcRequestClient,
    network: &Network,
    transaction: &Transaction,
) -> Result<zebra_chain::block::Block> {
    tokio::time::timeout(Duration::from_secs(45), async {
        loop {
            let (block, _) = client.block_from_template(network).await?;
            if block
                .transactions
                .iter()
                .any(|tx| tx.hash() == transaction.hash())
            {
                return Ok(block);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| eyre!("block template did not include {}", transaction.hash()))?
}

async fn assert_stored(
    rpc: &RpcRequestClient,
    transaction: &Transaction,
    height: u32,
) -> Result<()> {
    let verbose: serde_json::Value = rpc
        .json_result_from_call(
            "getrawtransaction",
            format!(r#"["{}",1]"#, transaction.hash()),
        )
        .await
        .map_err(|err| eyre!(err))?;
    assert_eq!(verbose["version"], 7, "{verbose}");
    assert_eq!(verbose["height"], height, "{verbose}");
    assert_eq!(
        verbose["hex"],
        hex::encode(transaction.zcash_serialize_to_vec()?),
        "{verbose}"
    );
    Ok(())
}

/// SDK proofs and authorizations for a non-coinbase Ironwood note must survive P2P delivery,
/// mempool verification on both nodes, block commitment checks and a disk-backed restart.
#[tokio::test(flavor = "multi_thread")]
async fn v7_ironwood_note_spend_relay_mine_and_restart() -> Result<()> {
    let _init_guard = zebra_test::init();
    tokio::time::timeout(Duration::from_secs(540), async {
        let network = Network::new_regtest(
            ConfiguredActivationHeights {
                nu7: Some(1),
                nu8: Some(2),
                ..Default::default()
            }
            .into(),
        );
        // Both fixture keys are public; never use them on a shared network.
        let mut transparent_keys = TransparentSigningSet::new();
        let public = transparent_keys.add_key(secp256k1::SecretKey::from_secret_bytes([7; 32])?);
        let miner_address = transparent::Address::from_pub_key_hash(
            network.kind(),
            match TransparentAddress::from_pubkey(&public) {
                TransparentAddress::PublicKeyHash(hash) => hash,
                _ => unreachable!("a public key always produces a P2PKH address"),
            },
        );
        let shielded_key = SpendingKey::from_bytes([7; 32])
            .into_option()
            .ok_or_else(|| eyre!("fixture spending key is invalid"))?;
        let viewing_key = FullViewingKey::from(&shielded_key);
        let shielded_address = viewing_key.address_at(0u32, Scope::External);
        let mut config = os_assigned_rpc_port_config(false, &network)?;
        config.network.initial_testnet_peers = [].into();
        config.network.cache_dir = false.into();
        config.network.peerset_initial_target_size = 1;
        config.mempool.debug_enable_at_height = Some(0);
        config.mining.miner_address = Some(miner_address.into());
        config.state.ephemeral = false;
        config.state.should_backup_non_finalized_state = true;
        config.state.debug_skip_non_finalized_state_backup_task = true;
        config.tracing.filter =
            Some("warn,zebra_network::peer_set::initialize=info,zebra_rpc::server=info".to_owned());
        let mut node = testdir()?
            .with_config(&mut config)?
            .spawn_child(args!["start"])?;
        let persistent_dir = node.dir.take().expect("the test directory is retained");
        let p2p = read_listen_addr_from_logs(&mut node, "Opened Zcash protocol endpoint at")?;
        let client = RpcRequestClient::new_with_timeout(
            read_listen_addr_from_logs(&mut node, OPENED_RPC_ENDPOINT_MSG)?,
            Duration::from_secs(15),
        );
        wait_for_mempool_activation(&client).await?;

        // The height-2 v7 coinbase matures at height 102. Avoid long single RPC calls.
        for _ in 0..20 {
            client.generate(5).await?;
        }
        client.generate(1).await?;
        let coinbase = &client
            .get_block(2)
            .await
            .map_err(|err| eyre!(err))?
            .ok_or_else(|| eyre!("no block 2"))?
            .transactions[0];
        let (index, coinbase_output) = coinbase
            .outputs()
            .into_iter()
            .enumerate()
            .find(|(_, output)| output.lock_script == miner_address.script())
            .ok_or_else(|| eyre!("coinbase did not pay the test miner"))?;
        let input_value = Zatoshis::try_from(coinbase_output.value())?;
        // One transparent input, one change output and two padded Ironwood actions
        // require one more logical action than the ZIP 317 minimum.
        let funding_fee = (zip317::minimum_fee(&network, 102u32.into())
            + Zatoshis::from_u64(1_000)?)
        .ok_or_else(|| eyre!("fee overflow"))?;
        let spend_fee = zip317::minimum_fee(&network, 103u32.into());
        let note_value = Zatoshis::from_u64(NOTE_VALUE)?;
        let change = (input_value - note_value)
            .and_then(|balance| balance - funding_fee)
            .ok_or_else(|| eyre!("coinbase does not cover note and fee"))?;
        let mut funding_builder = builder(&network, 102, orchard::Anchor::empty_tree())?;
        funding_builder.add_transparent_p2pkh_input(
            public,
            OutPoint::new(coinbase.hash().0, u32::try_from(index)?),
            TxOut::new(input_value, coinbase_output.lock_script.into()),
        )?;
        funding_builder
            .add_transparent_output(&TransparentAddress::from_pubkey(&public), change)?;
        funding_builder.add_ironwood_output::<Infallible>(
            None,
            shielded_address,
            note_value,
            zcash_protocol::memo::MemoBytes::empty(),
        )?;
        let funding = build(funding_builder, &transparent_keys, &[])?;
        send(&client, &funding).await?;
        mempool(&client, &[funding.hash()]).await?;
        let funding_block = template_with(&client, &network, &funding).await?;
        client.submit_block(funding_block).await?;
        mempool(&client, &[]).await?;

        // Decrypt the actual mined output, and construct its authentication path in the
        // live Ironwood note tree. The padded bundle has two actions.
        let bundle = funding
            .ironwood_bundle()
            .ok_or_else(|| eyre!("missing Ironwood bundle"))?;
        let ivk = viewing_key.to_ivk(Scope::External);
        let leaves: Vec<_> = bundle
            .actions()
            .iter()
            .map(|action| MerkleHashOrchard::from_cmx(action.cmx()))
            .collect();
        let (position, note) = (0..leaves.len())
            .find_map(|index| {
                bundle
                    .decrypt_output_with_key(index, &ivk)
                    .filter(|(note, ..)| note.value().inner() == NOTE_VALUE)
                    .map(|(note, ..)| (index, note))
            })
            .ok_or_else(|| eyre!("cannot decrypt the non-coinbase note"))?;
        assert_eq!(leaves.len(), 2);
        let mut siblings = [MerkleHashOrchard::empty_root(Level::from(0)); 32];
        siblings[0] = leaves[position ^ 1];
        for (level, sibling) in siblings.iter_mut().enumerate().skip(1) {
            *sibling = MerkleHashOrchard::empty_root(Level::from(u8::try_from(level)?));
        }
        let path = orchard::tree::MerklePath::from_parts(u32::try_from(position)?, siblings);
        let anchor = path.root(note.commitment().into());
        let mut spend_builder = builder(&network, 103, anchor)?;
        spend_builder.add_ironwood_spend::<Infallible>(viewing_key, note, path)?;
        spend_builder.add_ironwood_output::<Infallible>(
            None,
            shielded_address,
            (note_value - spend_fee).ok_or_else(|| eyre!("note does not cover fee"))?,
            zcash_protocol::memo::MemoBytes::empty(),
        )?;
        let spend = build(
            spend_builder,
            &TransparentSigningSet::new(),
            &[SpendAuthorizingKey::from(&shielded_key)],
        )?;
        assert!(!spend.is_coinbase());

        // Start B after the funding block. It syncs the real anchor before hearing the spend.
        let mut peer_config = config.clone();
        peer_config.network.initial_testnet_peers = [p2p.to_string()].into();
        let mut peer_node = testdir()?
            .with_config(&mut peer_config)?
            .spawn_child(args!["start"])?;
        let peer = RpcRequestClient::new_with_timeout(
            read_listen_addr_from_logs(&mut peer_node, OPENED_RPC_ENDPOINT_MSG)?,
            Duration::from_secs(15),
        );
        tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                if peer.blockchain_info().await?.blocks() == Height(102)
                    && peer
                        .get_block(102)
                        .await
                        .map_err(|err| eyre!(err))?
                        .is_some()
                {
                    break Ok::<_, color_eyre::Report>(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await??;
        wait_for_mempool_activation(&peer).await?;
        send(&client, &spend).await?;
        mempool(&client, &[spend.hash()]).await?;
        mempool(&peer, &[spend.hash()]).await?;
        let mined = template_with(&peer, &network, &spend).await?;
        assert_eq!(mined.coinbase_height(), Some(Height(103)));
        let auth_root: AuthDataRoot = [
            mined.transactions[0]
                .auth_digest()
                .ok_or_else(|| eyre!("v7 coinbase has no authorization digest"))?,
            spend
                .auth_digest()
                .ok_or_else(|| eyre!("v7 spend has no authorization digest"))?,
        ]
        .into_iter()
        .collect();
        assert_eq!(mined.auth_data_root(), auth_root);
        let template: serde_json::Value = peer
            .json_result_from_call("getblocktemplate", "[]")
            .await
            .map_err(|err| eyre!(err))?;
        let roots = &template["defaultroots"];
        assert_eq!(
            roots["authdataroot"].as_str(),
            Some(hex::encode(auth_root.bytes_in_display_order()).as_str())
        );
        let history_root = ChainHistoryMmrRootHash::from_hex(
            roots["chainhistoryroot"]
                .as_str()
                .ok_or_else(|| eyre!("template omitted chain history root"))?,
        )?;
        let expected_commitment =
            ChainHistoryBlockTxAuthCommitmentHash::from_commitments(&history_root, &auth_root);
        assert_eq!(
            *mined.header.commitment_bytes,
            expected_commitment.bytes_in_serialized_order()
        );
        assert!(matches!(
            mined.commitment(&network)?,
            block::Commitment::ChainHistoryBlockTxAuthCommitment(commitment)
                if commitment == expected_commitment
        ));
        assert_eq!(mined.transactions[1].auth_digest(), spend.auth_digest());
        let mined_hash = mined.hash();
        peer.submit_block(mined).await?;
        tokio::time::timeout(Duration::from_secs(120), async {
            loop {
                if client.blockchain_info().await?.best_block_hash() == mined_hash {
                    break Ok::<_, color_eyre::Report>(());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await??;
        for rpc in [&client, &peer] {
            let stored = rpc
                .get_block(103)
                .await
                .map_err(|err| eyre!(err))?
                .ok_or_else(|| eyre!("spend block missing"))?;
            assert_eq!(stored.hash(), mined_hash);
            assert_eq!(
                stored.transactions[1].zcash_serialize_to_vec()?,
                spend.zcash_serialize_to_vec()?
            );
            assert_stored(rpc, &funding, 102).await?;
            assert_stored(rpc, &spend, 103).await?;
            mempool(rpc, &[]).await?;
        }

        kill_and_assert_stopped(peer_node)?;
        kill_and_assert_stopped(node)?;
        let mut restarted = persistent_dir.spawn_child(args!["start"])?;
        let restored = RpcRequestClient::new(read_listen_addr_from_logs(
            &mut restarted,
            OPENED_RPC_ENDPOINT_MSG,
        )?);
        assert_eq!(
            restored
                .get_block(103)
                .await
                .map_err(|err| eyre!(err))?
                .ok_or_else(|| eyre!("lost spend on restart"))?
                .hash(),
            mined_hash
        );
        assert_stored(&restored, &funding, 102).await?;
        assert_stored(&restored, &spend, 103).await?;
        kill_and_assert_stopped(restarted)
    })
    .await?
}
