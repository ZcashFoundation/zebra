use std::{sync::Arc, time::Duration};

use color_eyre::eyre::{eyre, Result};
use tower::ServiceExt;

use zebra_chain::{
    block::{genesis::regtest_genesis_block, Block, Height},
    parameters::{
        testnet::{ConfiguredActivationHeights, ConfiguredCheckpoints, RegtestParameters},
        Network,
    },
    serialization::ZcashSerialize as _,
    transparent,
};
use zebra_node_services::rpc_client::RpcRequestClient;
use zebra_rpc::{
    client::{BlockProposalResponse, SubmitBlockErrorResponse, SubmitBlockResponse},
    config::mining::ExtraCoinbaseData,
    server::OPENED_RPC_ENDPOINT_MSG,
};
use zebra_test::{args, prelude::*};

use crate::common::{
    config::{
        default_test_config, os_assigned_rpc_port_config, read_listen_addr_from_logs, testdir,
    },
    launch::{kill_and_assert_stopped, wait_for_mempool_activation, ZebradTestDirExt},
    regtest::{Miner, MiningRpcMethods},
};

mod compact_relay;
mod nu7;
mod nu8;
mod nu8_pq;
mod script_cache;

/// Checks that the Regtest genesis block can be validated.
#[tokio::test]
async fn validate_regtest_genesis_block() {
    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(Default::default());
    let state = zebra_state::init_test(&network).await;
    let (
        block_verifier_router,
        _transaction_verifier,
        _parameter_download_task_handle,
        _max_checkpoint_height,
    ) = zebra_consensus::router::init_test(zebra_consensus::Config::default(), &network, state)
        .await;

    let genesis_hash = block_verifier_router
        .oneshot(zebra_consensus::Request::Commit(regtest_genesis_block()))
        .await
        .expect("should validate Regtest genesis block");

    assert_eq!(
        genesis_hash,
        network.genesis_hash(),
        "validated block hash should match network genesis hash"
    )
}

/// Test successful `getblocktemplate` and `submitblock` RPC calls on Regtest on Canopy.
///
/// See [`crate::common::regtest::submit_blocks`] for more information.
#[tokio::test]
async fn regtest_block_templates_are_valid_block_submissions() -> Result<()> {
    crate::common::regtest::submit_blocks_test().await?;
    Ok(())
}

/// A `getblocktemplate` long poll request must return promptly with `submit_old: false` when the
/// chain tip changes, and the template it returns must be a valid block proposal.
///
/// A long poll response tells a miner whether the work it already queued is still worth
/// submitting: `submit_old: false` means the block header changed, so every queued share is now
/// mining on a stale parent and must be discarded. Getting this wrong wastes miner hash power, or
/// worse, keeps miners extending a chain that can no longer win.
///
/// This invalidation path had no assertion anywhere in the tree before this test. The stateful
/// `rpc_get_block_template` test that this replaces observed it only opportunistically: it polled
/// mainnet for a tip change it could not trigger, and never required a `submit_old: false` to
/// occur, so a regression that stopped emitting it entirely would still have passed. Here the tip
/// change is triggered deterministically with `generate`, so the response is required rather than
/// hoped for.
#[tokio::test]
async fn getblocktemplate_long_poll_returns_submit_old_false_on_new_tip() -> Result<()> {
    use zebra_rpc::{
        client::{BlockTemplateResponse, BlockTemplateTimeSource},
        proposal_block_from_template,
    };

    /// How long to wait for the long poll to return after the tip changes, before
    /// failing the test outright.
    const LONG_POLL_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

    /// The tip-change fast path responds in milliseconds; the fallback is the free-running
    /// 5-second mempool tick ([`MEMPOOL_LONG_POLL_INTERVAL`]), which typically lands 1-4
    /// seconds after `generate`. This bound catches the fallback in most runs while leaving
    /// headroom for a loaded runner. A tick landing early can still sneak under it, so it is
    /// strong but not airtight: timing against a free-running tick cannot be deterministic.
    ///
    /// [`MEMPOOL_LONG_POLL_INTERVAL`]: zebra_rpc::methods::types::get_block_template::constants::MEMPOOL_LONG_POLL_INTERVAL
    const FAST_PATH_RESPONSE_BOUND: Duration = Duration::from_secs(3);

    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu5: Some(100),
            ..Default::default()
        }
        .into(),
    );

    let mut config = os_assigned_rpc_port_config(false, &network)?;
    config.mempool.debug_enable_at_height = Some(0);

    let mut zebrad = testdir()?
        .with_config(&mut config)?
        .spawn_child(args!["start"])?;

    let rpc_address = read_listen_addr_from_logs(&mut zebrad, OPENED_RPC_ENDPOINT_MSG)?;

    let client = RpcRequestClient::new(rpc_address);
    wait_for_mempool_activation(&client).await?;

    // Get an initial template, and take the long poll id a miner would hold work against.
    let mut initial_template: BlockTemplateResponse = client
        .json_result_from_call("getblocktemplate", "[]")
        .await
        .map_err(|err| eyre!(err))?;

    // The template updater can replace the startup template without a tip change, for example
    // when its first build raced the genesis block commit. A long poll may return for such a
    // replacement, but never for an unchanged template, so hold the first one that keeps waiting.
    let mut replacements = 0;
    let long_poll = loop {
        let initial_long_poll_id = initial_template.long_poll_id().to_string();
        let long_poll_client = client.clone();
        let params = format!(r#"[{{"longpollid":"{initial_long_poll_id}"}}]"#);
        let long_poll = tokio::spawn(async move {
            long_poll_client
                .json_result_from_call::<BlockTemplateResponse>("getblocktemplate", params)
                .await
                .map_err(|err| eyre!(err))
        });

        // Let the long poll reach the RPC and start waiting before the tip moves under it.
        tokio::time::sleep(Duration::from_secs(1)).await;
        if !long_poll.is_finished() {
            break long_poll;
        }

        let replacement = long_poll.await??;
        assert_ne!(
            replacement.long_poll_id().to_string(),
            initial_long_poll_id,
            "long poll must keep waiting while the template is still valid",
        );
        assert_eq!(
            replacement.height(),
            initial_template.height(),
            "the tip must not move before the test advances it",
        );
        replacements += 1;
        assert!(
            replacements < 3,
            "the startup template must settle, it was replaced {replacements} times",
        );
        initial_template = replacement;
    };

    // Invalidate the template by advancing the tip from a second client.
    client.generate(1).await?;
    let tip_changed_at = std::time::Instant::now();

    let new_template = tokio::time::timeout(LONG_POLL_RESPONSE_TIMEOUT, long_poll)
        .await
        .map_err(|_| eyre!("long poll did not return within {LONG_POLL_RESPONSE_TIMEOUT:?} of the tip changing"))???;

    let response_delay = tip_changed_at.elapsed();
    assert!(
        response_delay < FAST_PATH_RESPONSE_BOUND,
        "the long poll must return via the tip-change fast path, not the mempool tick: \
         took {response_delay:?}, bound {FAST_PATH_RESPONSE_BOUND:?}",
    );

    assert_eq!(
        new_template.submit_old(),
        Some(false),
        "a tip change must tell miners to discard old work",
    );

    assert!(
        new_template.height() > initial_template.height(),
        "the long poll template must build on the new tip: got height {}, expected above {}",
        new_template.height(),
        initial_template.height(),
    );

    // The template handed back on invalidation must itself be usable, not just prompt.
    // Every advertised time source must yield a valid proposal: on Regtest `max_time`
    // interacts with the minimum-difficulty rule, so this is a consensus property,
    // and these are the only test callers of `valid_sources()` in the tree.
    for time_source in BlockTemplateTimeSource::valid_sources() {
        let proposal_block = proposal_block_from_template(&new_template, time_source, &network)?;
        let proposal_data = hex::encode(proposal_block.zcash_serialize_to_vec()?);

        let proposal_result: BlockProposalResponse = client
            .json_result_from_call(
                "getblocktemplate",
                format!(r#"[{{"mode":"proposal","data":"{proposal_data}"}}]"#),
            )
            .await
            .map_err(|err| eyre!(err))?;

        assert_eq!(
            proposal_result,
            BlockProposalResponse::Valid,
            "the long poll template must be a valid block proposal with time source {time_source:?}",
        );
    }

    zebrad.kill(false)?;
    let output = zebrad.wait_with_output()?;
    output.assert_failure()?.assert_was_killed()?;

    Ok(())
}

/// The longest that the block verifier can take to answer in the tests that call it directly.
const COMMIT_TIMEOUT: Duration = Duration::from_secs(60);

/// Extra coinbase data for the blocks that the same-hash forging helper edits.
const FORGED_BODY_EXTRA_COINBASE_DATA: &str = "zebra-chain-stall-poc";

/// Returns a copy of `block` whose authorizing data differs, but whose header hash does not.
///
/// From NU5 onward `hashMerkleRoot` commits only to txids, and under [ZIP-244][zip-244] the
/// authorizing data — including the coinbase scriptSig this edits — is excluded from the txid
/// and committed only via `hashBlockCommitments`, which is checked during contextual
/// validation. So flipping one authorizing-only byte yields a different body under the same
/// block hash: exactly what an unauthenticated peer can serve.
///
/// [zip-244]: https://zips.z.cash/zip-0244
fn forge_authorizing_data(block: &Block) -> Block {
    let mut forged = block.clone();
    let coinbase = Arc::make_mut(
        forged
            .transactions
            .first_mut()
            .expect("block templates contain a coinbase transaction"),
    );
    // The transaction's inputs are owned by `zcash_primitives`, so the coinbase input is edited
    // in a detached copy and the transaction rebuilt from it.
    let mut inputs = coinbase.inputs();
    let transparent::Input::Coinbase { data, .. } = inputs
        .first_mut()
        .expect("coinbase transactions contain a transparent input")
    else {
        panic!("the first coinbase transaction input must be a coinbase input");
    };
    *data
        .last_mut()
        .expect("the miner puts extra data in the coinbase transaction") ^= 1;
    *coinbase = coinbase.clone().with_transparent_inputs(inputs);

    assert_eq!(
        forged.hash(),
        block.hash(),
        "changing a NU5 coinbase scriptSig must not change the block header hash"
    );

    forged
}

/// Block templates must include the mempool's transactions in dependency order, and the
/// resulting block must be accepted.
///
/// The transactions carry real P2PKH signatures, checked by the mempool and block verifiers. The
/// second transaction spends an unmined output of the first, so the template's ordering is
/// asserted, not only inclusion.
#[tokio::test]
async fn block_template_includes_mempool_transactions_in_dependency_order() -> Result<()> {
    use zebra_chain::{
        amount::Amount,
        parameters::NetworkKind,
        transaction::{Transaction, TransparentSigningKey},
    };
    use zebra_rpc::{
        client::{
            BlockProposalResponse, BlockTemplateResponse, BlockTemplateTimeSource,
            SendRawTransactionResponse,
        },
        proposal_block_from_template,
    };

    /// Coinbase outputs can be spent once this many blocks are on top of them.
    const COINBASE_MATURITY: u32 = zebra_chain::transparent::MIN_TRANSPARENT_COINBASE_MATURITY;

    /// How long to wait for a sent transaction to show up in a block template.
    const TEMPLATE_TIMEOUT: Duration = Duration::from_secs(30);

    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu5: Some(1),
            ..Default::default()
        }
        .into(),
    );
    let key = TransparentSigningKey::random();
    let miner_address = key.address(NetworkKind::Regtest);

    let mut config = os_assigned_rpc_port_config(false, &network)?;
    config.mempool.debug_enable_at_height = Some(0);
    config.mining.miner_address = Some(miner_address.into());

    let mut zebrad = testdir()?
        .with_config(&mut config)?
        .spawn_child(args!["start"])?;

    let rpc_address = read_listen_addr_from_logs(&mut zebrad, OPENED_RPC_ENDPOINT_MSG)?;

    let client = RpcRequestClient::new(rpc_address);
    wait_for_mempool_activation(&client).await?;

    // Mine a coinbase to our key at height 1, then enough blocks for it to mature.
    client.generate(COINBASE_MATURITY + 1).await?;
    let next_height = Height(COINBASE_MATURITY + 2);

    let block_1 = client
        .get_block(1)
        .await
        .map_err(|err| eyre!(err))?
        .ok_or_else(|| eyre!("block 1 must exist after generate"))?;
    let coinbase = &block_1.transactions[0];
    let (index, coinbase_output) = coinbase
        .outputs()
        .into_iter()
        .enumerate()
        .find(|(_, output)| output.lock_script == miner_address.script())
        .ok_or_else(|| eyre!("the coinbase must pay the configured miner address"))?;
    let coinbase_outpoint = transparent::OutPoint {
        hash: coinbase.hash(),
        index: index as u32,
    };

    // Transaction A spends the mature coinbase; transaction B spends A's first output while A is
    // still unmined, so B can only be valid in a block that also contains A, before it.
    let send_amount = Amount::try_from(100_000_000)?;
    let tx_a = Transaction::signed_transparent(
        &network,
        next_height,
        &key,
        &[(coinbase_outpoint, coinbase_output)],
        &[(miner_address, send_amount)],
    )
    .map_err(|err| eyre!(err))?;
    let tx_a_outpoint = transparent::OutPoint {
        hash: tx_a.hash(),
        index: 0,
    };
    let tx_b = Transaction::signed_transparent(
        &network,
        next_height,
        &key,
        &[(tx_a_outpoint, tx_a.outputs()[0].clone())],
        &[(miner_address, Amount::try_from(50_000_000)?)],
    )
    .map_err(|err| eyre!(err))?;

    for tx in [&tx_a, &tx_b] {
        let raw_tx = hex::encode(tx.zcash_serialize_to_vec()?);
        let response: SendRawTransactionResponse = client
            .json_result_from_call("sendrawtransaction", format!(r#"["{raw_tx}"]"#))
            .await
            .map_err(|err| eyre!(err))?;
        assert_eq!(
            response.hash(),
            tx.hash(),
            "sendrawtransaction must accept the transaction"
        );
    }

    let expected_order = vec![tx_a.hash(), tx_b.hash()];
    let deadline = std::time::Instant::now() + TEMPLATE_TIMEOUT;
    let template: BlockTemplateResponse = loop {
        let template: BlockTemplateResponse = client
            .json_result_from_call("getblocktemplate", "[]")
            .await
            .map_err(|err| eyre!(err))?;
        if template.transactions().len() == expected_order.len() {
            break template;
        }
        if std::time::Instant::now() > deadline {
            return Err(eyre!(
                "the template must include both mempool transactions within {TEMPLATE_TIMEOUT:?}, got {:?}",
                template.transactions()
            ));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };

    let template_order: Vec<_> = template.transactions().iter().map(|tx| tx.hash()).collect();
    assert_eq!(
        template_order, expected_order,
        "the template must list a transaction after the transaction it spends from",
    );

    let proposal_block =
        proposal_block_from_template(&template, BlockTemplateTimeSource::default(), &network)?;
    let proposal_data = hex::encode(proposal_block.zcash_serialize_to_vec()?);
    let proposal_result: BlockProposalResponse = client
        .json_result_from_call(
            "getblocktemplate",
            format!(r#"[{{"mode":"proposal","data":"{proposal_data}"}}]"#),
        )
        .await
        .map_err(|err| eyre!(err))?;
    assert_eq!(
        proposal_result,
        BlockProposalResponse::Valid,
        "a template carrying the mempool transactions must be a valid block proposal",
    );

    client.submit_block(proposal_block).await?;

    let mined_block = client
        .get_block(next_height.0 as i32)
        .await
        .map_err(|err| eyre!(err))?
        .ok_or_else(|| eyre!("the submitted block must be readable at its height"))?;
    let mined_order: Vec<_> = mined_block
        .transactions
        .iter()
        .map(|tx| tx.hash())
        .collect();
    assert_eq!(
        mined_order[1..],
        expected_order,
        "the mined block must contain the template's transactions in order after the coinbase",
    );

    let mempool: Vec<String> = client
        .json_result_from_call("getrawmempool", "[]")
        .await
        .map_err(|err| eyre!(err))?;
    assert!(
        mempool.is_empty(),
        "mined transactions must leave the mempool, still queued: {mempool:?}",
    );

    zebrad.kill(false)?;
    let output = zebrad.wait_with_output()?;
    output.assert_failure()?.assert_was_killed()?;

    Ok(())
}

/// A rejected block body must not poison the children of a later valid block with the same header
/// hash.
///
/// This is a regression test for [GHSA-8gxx-hc65-vv82][ghsa-8gxx]. Under the transaction digest
/// scheme defined by [ZIP-244][zip-244], two different block bodies can share the same header hash.
/// `zebra-state` previously retained the contextual validation error from the poisoned body and
/// incorrectly propagated it to children of the later valid block, causing them to be incorrectly
/// rejected.
///
/// [ghsa-8gxx]: https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-8gxx-hc65-vv82
/// [zip-244]: https://zips.z.cash/zip-0244
#[tokio::test]
async fn rejected_block_does_not_reject_same_hash_block_children() -> Result<()> {
    const EXTRA_COINBASE_DATA: &str = FORGED_BODY_EXTRA_COINBASE_DATA;

    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu5: Some(1),
            ..Default::default()
        }
        .into(),
    );
    let mut config = os_assigned_rpc_port_config(false, &network)?;
    config.mempool.debug_enable_at_height = Some(0);
    config.mining.extra_coinbase_data =
        Some(ExtraCoinbaseData::try_from(EXTRA_COINBASE_DATA.to_owned())?);

    let mut block_builder = testdir()?
        .with_config(&mut config)?
        .spawn_child(args!["start"])?;
    let rpc_address = read_listen_addr_from_logs(&mut block_builder, OPENED_RPC_ENDPOINT_MSG)?;

    let client = RpcRequestClient::new(rpc_address);
    wait_for_mempool_activation(&client).await?;
    let mut blocks = Vec::new();
    for expected_height in 1..=4 {
        let (block, height) = client.block_from_template(&network).await?;
        assert_eq!(height.0, expected_height);
        client.submit_block(block.clone()).await?;
        blocks.push(block);
    }

    block_builder.kill(false)?;
    let output = block_builder.wait_with_output()?;
    output.assert_failure()?.assert_was_killed()?;

    let mut zebrad = testdir()?
        .with_config(&mut config)?
        .spawn_child(args!["start"])?;
    let rpc_address = read_listen_addr_from_logs(&mut zebrad, OPENED_RPC_ENDPOINT_MSG)?;

    let client = RpcRequestClient::new(rpc_address);
    wait_for_mempool_activation(&client).await?;
    client.submit_block(blocks[0].clone()).await?;
    client.submit_block(blocks[1].clone()).await?;

    let valid_block = blocks[2].clone();

    let poisoned_block = forge_authorizing_data(&valid_block);

    let poisoned_block_data = hex::encode(poisoned_block.zcash_serialize_to_vec()?);
    let poisoned_response: SubmitBlockResponse = client
        .json_result_from_call("submitblock", format!(r#"["{poisoned_block_data}"]"#))
        .await
        .map_err(|err| eyre!(err))?;
    assert!(
        matches!(
            poisoned_response,
            SubmitBlockResponse::ErrorResponse(SubmitBlockErrorResponse::Rejected)
        ),
        "the poisoned block body must be rejected"
    );

    let valid_block_data = hex::encode(valid_block.zcash_serialize_to_vec()?);
    let valid_block_response: SubmitBlockResponse = client
        .json_result_from_call("submitblock", format!(r#"["{valid_block_data}"]"#))
        .await
        .map_err(|err| eyre!(err))?;
    assert_eq!(
        valid_block_response,
        SubmitBlockResponse::Accepted,
        "KnownBlock must drain rejected hashes before checking sent hashes"
    );

    let valid_child = blocks[3].clone();
    let valid_child_data = hex::encode(valid_child.zcash_serialize_to_vec()?);
    let valid_child_response: SubmitBlockResponse = client
        .json_result_from_call("submitblock", format!(r#"["{valid_child_data}"]"#))
        .await
        .map_err(|err| eyre!(err))?;
    assert_eq!(
        valid_child_response,
        SubmitBlockResponse::Accepted,
        "the valid child must not inherit the rejected block body's contextual error"
    );
    assert_eq!(
        client.blockchain_info().await?.blocks(),
        Height(4),
        "the valid child must not inherit the rejected block body error"
    );

    zebrad.kill(false)?;
    let output = zebrad.wait_with_output()?;
    output.assert_failure()?.assert_was_killed()?;

    Ok(())
}

/// A real same-hash forged body must be attributed to the peer that served it, and must not
/// take the honest block down with it.
///
/// The other tests in this area exercise the forged body over the `submitblock` RPC, and the
/// unit tests in `zebra-consensus` and `zebrad` hand-build the error each wrapper is supposed
/// to produce. Neither checks that a *real* mismatched body actually produces the error the
/// syncer classifies on. This test drives the real block verifier router and state service
/// with a real forged body, and asserts on the error they return:
///
/// - the rejection is classified as an authorizing data commitment mismatch, so the syncer
///   re-requests the hash instead of cancelling the sync round,
/// - it carries the ban-threshold misbehaviour score, so the serving peer is banned,
/// - it is not classified as a duplicate request, which would make it benign,
/// - an honest child queued before the forged parent arrived is rejected with it, but isn't
///   scored or classified as a forgery, and
/// - the honest body for the same hash still commits afterwards, along with its child.
///
/// The last assertion is also the guard that this classification has no consensus-side
/// effect: a valid block, with the same header hash the forgery was rejected under, still
/// validates and commits unchanged.
// The in-process state service commits blocks with `block_in_place`, which requires a
// multi-threaded runtime.
#[tokio::test(flavor = "multi_thread")]
async fn forged_block_body_is_attributed_and_does_not_block_the_honest_body() -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu5: Some(1),
            ..Default::default()
        }
        .into(),
    );
    let mut config = os_assigned_rpc_port_config(false, &network)?;
    config.mempool.debug_enable_at_height = Some(0);
    config.mining.extra_coinbase_data = Some(ExtraCoinbaseData::try_from(
        FORGED_BODY_EXTRA_COINBASE_DATA.to_owned(),
    )?);

    // Mine a short chain with the configured extra coinbase data, so there is a byte to flip
    // that is authorizing data only.
    let mut block_builder = testdir()?
        .with_config(&mut config)?
        .spawn_child(args!["start"])?;
    let rpc_address = read_listen_addr_from_logs(&mut block_builder, OPENED_RPC_ENDPOINT_MSG)?;

    let client = RpcRequestClient::new(rpc_address);
    wait_for_mempool_activation(&client).await?;
    let mut blocks = Vec::new();
    for expected_height in 1..=4 {
        let (block, height) = client.block_from_template(&network).await?;
        assert_eq!(height.0, expected_height);
        client.submit_block(block.clone()).await?;
        blocks.push(Arc::new(block));
    }

    block_builder.kill(false)?;
    let output = block_builder.wait_with_output()?;
    output.assert_failure()?.assert_was_killed()?;

    // Replay the chain into a fresh in-process verifier and state, which is the stack the
    // syncer drives, so the error the syncer classifies on is the one asserted below.
    let state = zebra_state::init_test(&network);
    let state = state.await;
    let (block_verifier_router, _tx_verifier, _download_handles, _max_checkpoint_height) =
        zebra_consensus::router::init_test(
            zebra_consensus::Config::default(),
            &network,
            state.clone(),
        )
        .await;

    let commit = |block: Arc<Block>| {
        let router = block_verifier_router.clone();
        async move {
            router
                .oneshot(zebra_consensus::Request::Commit(block))
                .await
        }
    };

    commit(regtest_genesis_block())
        .await
        .expect("the Regtest genesis block must commit");
    for block in &blocks[..2] {
        commit(block.clone())
            .await
            .expect("a mined block must commit");
    }

    let valid_block = blocks[2].clone();
    let forged_block = Arc::new(forge_authorizing_data(&valid_block));

    // During sync, the lookahead means a child often arrives, from another peer, before its
    // parent does. Queue the honest child in the state first, so the state sends it to the
    // write task along with the forged parent.
    let child = blocks[3].clone();
    let queued_child_commit = tokio::spawn(commit(child.clone()));
    let child_queued_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let known_block = state
            .clone()
            .oneshot(zebra_state::Request::KnownBlock(child.hash()))
            .await
            .map_err(|err| eyre!(err))?;
        if matches!(
            known_block,
            zebra_state::Response::KnownBlock(Some(zebra_state::KnownBlock::Queue))
        ) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < child_queued_deadline,
            "the child must be queued in the state while it waits for its parent"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let error = commit(forged_block)
        .await
        .expect_err("a body that doesn't match its header commitment must be rejected");

    // The buffered router boxes its error, and the syncer's downloader downcasts it back into
    // `BlockDownloadVerifyError::Invalid`, so this test does the same downcast.
    let error = error
        .downcast::<zebra_consensus::RouterError>()
        .expect("the block verifier router's errors must stay downcastable to `RouterError`");

    assert!(
        error.is_auth_commitment_mismatch(),
        "a real forged body must be classified as an authorizing data commitment mismatch, \
         so the syncer re-requests the hash instead of cancelling the sync round: got {error:?}"
    );
    assert_eq!(
        error.misbehavior_score(),
        100,
        "a real forged body must score the serving peer at the ban threshold: got {error:?}"
    );
    assert!(
        !error.is_duplicate_request(),
        "a real forged body is not a duplicate request, so it must not be treated as benign"
    );

    // The state rejects the queued child along with its forged parent, but the peer that
    // served the child didn't forge anything, so it must not be scored or classified as the
    // forger. Otherwise one forged body would get every peer that served a queued descendant
    // banned too.
    let child_error = queued_child_commit
        .await?
        .expect_err("a child queued behind a rejected parent must be rejected with it")
        .downcast::<zebra_consensus::RouterError>()
        .expect("the block verifier router's errors must stay downcastable to `RouterError`");

    assert_eq!(
        child_error.misbehavior_score(),
        0,
        "the peer that served an honest child of a forged body must not be scored: \
         got {child_error:?}"
    );
    assert!(
        !child_error.is_auth_commitment_mismatch(),
        "an honest child of a forged body is not itself a forged body: got {child_error:?}"
    );
    assert!(
        child_error.is_descendant_of_auth_commitment_mismatch(),
        "an honest child of a forged body must be classified as such, so the syncer \
         re-requests it instead of cancelling the sync round: got {child_error:?}"
    );

    // The block hash was never invalid, only the body served under it, so the honest body and
    // its child must still commit.
    let valid_hash = commit(valid_block.clone())
        .await
        .expect("the honest body for the same hash must still commit");
    assert_eq!(
        valid_hash,
        valid_block.hash(),
        "the honest body must commit under the hash the forgery was rejected under"
    );
    commit(child)
        .await
        .expect("the honest body's child must not inherit the forgery's rejection");

    Ok(())
}

/// Above the last checkpoint, a second copy of a block is refused as a duplicate while the first
/// one waits in the state for its parent. The first one is not disturbed, and commits after its
/// parent.
#[tokio::test(flavor = "multi_thread")]
async fn second_copy_of_a_queued_block_is_refused_as_a_duplicate() -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu5: Some(1),
            ..Default::default()
        }
        .into(),
    );
    let miner = Miner::start(&network).await?;
    let chain = miner.mine(2).await?;
    miner.stop()?;

    let state = zebra_state::init_test(&network).await;
    let (verifier, _tx_verifier, _task_handles, _max_checkpoint_height) =
        zebra_consensus::router::init_test(
            zebra_consensus::Config::default(),
            &network,
            state.clone(),
        )
        .await;
    let commit = |block: &Arc<Block>| {
        tokio::spawn(tokio::time::timeout(
            COMMIT_TIMEOUT,
            verifier
                .clone()
                .oneshot(zebra_consensus::Request::Commit(block.clone())),
        ))
    };

    commit(&chain[0]).await??.map_err(|error| eyre!(error))?;

    let first_copy = commit(&chain[2]);
    let location = tokio::time::timeout(COMMIT_TIMEOUT, async {
        loop {
            let response = state
                .clone()
                .oneshot(zebra_state::Request::KnownBlock(chain[2].hash()))
                .await
                .map_err(|error| eyre!(error))?;
            if let zebra_state::Response::KnownBlock(Some(location)) = response {
                return Ok::<_, color_eyre::Report>(location);
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .map_err(|_| eyre!("the first copy must reach the state"))??;
    assert_eq!(
        location,
        zebra_state::KnownBlock::Queue,
        "the first copy must wait for its parent",
    );

    let error = commit(&chain[2])
        .await??
        .expect_err("the second copy must be refused")
        .downcast::<zebra_consensus::RouterError>()
        .expect("the block verifier router's errors must stay downcastable to `RouterError`");
    assert!(
        error.is_duplicate_request(),
        "the second copy must be refused as a duplicate: got {error:?}",
    );
    assert!(
        !first_copy.is_finished(),
        "the first copy must still wait for its parent",
    );

    commit(&chain[1]).await??.map_err(|error| eyre!(error))?;
    let hash = first_copy
        .await??
        .map_err(|error| eyre!("the first copy must commit after its parent: {error:?}"))?;
    assert_eq!(hash, chain[2].hash());

    Ok(())
}

/// A contextually rejected block must not remain known as sent.
///
/// Sync checks [`zebra_state::Request::KnownBlock`] before downloading a block body. If a rejected
/// block remains in the state's sent hashes, an honest block body with the same header hash is
/// incorrectly reported as a duplicate and never reaches contextual verification.
#[tokio::test]
async fn rejected_block_is_not_known_as_sent() -> Result<()> {
    const EXTRA_COINBASE_DATA: &str = FORGED_BODY_EXTRA_COINBASE_DATA;

    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu5: Some(1),
            ..Default::default()
        }
        .into(),
    );
    let mut config = os_assigned_rpc_port_config(false, &network)?;
    config.mempool.debug_enable_at_height = Some(0);
    config.mining.extra_coinbase_data =
        Some(ExtraCoinbaseData::try_from(EXTRA_COINBASE_DATA.to_owned())?);

    let mut block_builder = testdir()?
        .with_config(&mut config)?
        .spawn_child(args!["start"])?;
    let rpc_address = read_listen_addr_from_logs(&mut block_builder, OPENED_RPC_ENDPOINT_MSG)?;

    let client = RpcRequestClient::new(rpc_address);
    wait_for_mempool_activation(&client).await?;
    let mut blocks = Vec::new();
    for expected_height in 1..=3 {
        let (block, height) = client.block_from_template(&network).await?;
        assert_eq!(height.0, expected_height);
        client.submit_block(block.clone()).await?;
        blocks.push(block);
    }

    block_builder.kill(false)?;
    let output = block_builder.wait_with_output()?;
    output.assert_failure()?.assert_was_killed()?;

    let mut zebrad = testdir()?
        .with_config(&mut config)?
        .spawn_child(args!["start"])?;
    let rpc_address = read_listen_addr_from_logs(&mut zebrad, OPENED_RPC_ENDPOINT_MSG)?;

    let client = RpcRequestClient::new(rpc_address);
    wait_for_mempool_activation(&client).await?;
    client.submit_block(blocks[0].clone()).await?;
    client.submit_block(blocks[1].clone()).await?;

    let valid_block = blocks[2].clone();
    let poisoned_block = forge_authorizing_data(&valid_block);

    let poisoned_block_data = hex::encode(poisoned_block.zcash_serialize_to_vec()?);
    let poisoned_response: SubmitBlockResponse = client
        .json_result_from_call("submitblock", format!(r#"["{poisoned_block_data}"]"#))
        .await
        .map_err(|err| eyre!(err))?;
    assert_eq!(
        poisoned_response,
        SubmitBlockResponse::ErrorResponse(SubmitBlockErrorResponse::Rejected),
        "the poisoned block body must be rejected"
    );

    let valid_block_data = hex::encode(valid_block.zcash_serialize_to_vec()?);
    let valid_response: SubmitBlockResponse = client
        .json_result_from_call("submitblock", format!(r#"["{valid_block_data}"]"#))
        .await
        .map_err(|err| eyre!(err))?;
    assert_eq!(
        valid_response,
        SubmitBlockResponse::Accepted,
        "KnownBlock must drain rejected hashes before checking sent hashes"
    );

    zebrad.kill(false)?;
    let output = zebrad.wait_with_output()?;
    output.assert_failure()?.assert_was_killed()?;

    Ok(())
}

/// Regression test for <https://github.com/ZcashFoundation/zebra/issues/10470>.
///
/// `getrawtransaction` must count confirmations against the full best-chain tip
/// (including non-finalized blocks), not just the finalized-database tip.
#[tokio::test]
async fn getrawtransaction_confirmations_include_non_finalized_blocks() -> Result<()> {
    use serde_json::Value;
    use zebra_state::constants::MAX_BLOCK_REORG_HEIGHT;

    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu5: Some(100),
            ..Default::default()
        }
        .into(),
    );
    let mut config = os_assigned_rpc_port_config(false, &network)?;
    config.mempool.debug_enable_at_height = Some(0);

    let mut zebrad = testdir()?
        .with_config(&mut config)?
        .spawn_child(args!["start"])?;
    let rpc_address = read_listen_addr_from_logs(&mut zebrad, OPENED_RPC_ENDPOINT_MSG)?;

    // Use a longer timeout because generating MAX_BLOCK_REORG_HEIGHT + 10 blocks
    // in a single RPC call takes ~400s at ~400ms per block.
    let client =
        RpcRequestClient::new_with_timeout(rpc_address, std::time::Duration::from_secs(15 * 60));
    wait_for_mempool_activation(&client).await?;

    // Mine enough blocks to push the first few blocks into the finalized state.
    // Block at height 2 is finalized once tip > 2 + MAX_BLOCK_REORG_HEIGHT (= 1002).
    let blocks_to_mine = MAX_BLOCK_REORG_HEIGHT + 10;
    client.generate(blocks_to_mine).await?;

    // Get the coinbase txid from block 2 (it will be in the finalized DB).
    let block2 = client
        .get_block(2)
        .await
        .map_err(|err| eyre!(err))?
        .expect("block at height 2 should exist");
    let txid = block2.transactions[0].hash();

    // Confirm the tip height and compute expected confirmations.
    let info = client.blockchain_info().await?;
    let tip_height = info.blocks().0;
    let expected_confirmations = 1 + tip_height - 2;

    // getrawtransaction verbose=1 returns a JSON object that includes `confirmations`.
    let response: Value = client
        .json_result_from_call("getrawtransaction", format!(r#"["{txid}", 1]"#))
        .await
        .map_err(|err| eyre!(err))?;

    let confirmations: u32 = response["confirmations"]
        .as_u64()
        .expect("confirmations should be a positive integer")
        .try_into()
        .expect("confirmations should fit in u32 because regtest block heights fit in u32");

    assert_eq!(
        confirmations, expected_confirmations,
        "getrawtransaction must count confirmations against the full best-chain tip \
         (including non-finalized blocks), not just the finalized-DB tip"
    );

    zebrad.kill(false)?;
    let output = zebrad.wait_with_output()?;
    output.assert_failure()?.assert_was_killed()?;

    Ok(())
}

#[tokio::test]
async fn regtest_coinbase() -> Result<()> {
    crate::common::coinbase::regtest_coinbase().await
}

/// Test successful block template submission as a block proposal or submission on a custom Testnet.
///
/// This test can be run locally with:
/// `cargo test --package zebrad --test zebrad-tests -- nu6_funding_streams_and_coinbase_balance --exact --show-output`
#[tokio::test(flavor = "multi_thread")]
async fn nu6_funding_streams_and_coinbase_balance() -> Result<()> {
    use zebra_chain::{
        amount::Amount,
        chain_sync_status::MockSyncStatus,
        parameters::{
            subsidy::FundingStreamReceiver,
            testnet::{
                self, ConfiguredActivationHeights, ConfiguredFundingStreamRecipient,
                ConfiguredFundingStreams,
            },
        },
        work::difficulty::U256,
    };
    use zebra_network::address_book_peers::MockAddressBookPeers;
    use zebra_node_services::mempool;
    use zebra_rpc::client::HexData;
    use zebra_test::mock_service::MockService;

    use zebra_rpc::{
        client::{
            BlockTemplateResponse, DefaultRoots, GetBlockTemplateParameters,
            GetBlockTemplateRequestMode, GetBlockTemplateResponse, TransactionTemplate,
        },
        fetch_chain_info,
        methods::{RpcImpl, RpcServer},
        proposal_block_from_template, MinerParams, SubmitBlockChannel,
    };

    let _init_guard = zebra_test::init();

    tracing::info!("running nu6_funding_streams_and_coinbase_balance test");

    let base_network_params = testnet::Parameters::build()
        // Regtest genesis hash
        .with_genesis_hash("029f11d80ef9765602235e1bc9727e3eb6ba20839319f761fee920d63401e327")
        .expect("failed to set genesis hash")
        .with_checkpoints(false)
        .expect("failed to verify checkpoints")
        .with_target_difficulty_limit(U256::from_big_endian(&[0x0f; 32]))
        .expect("failed to set target difficulty limit")
        .with_disable_pow(true)
        .with_slow_start_interval(Height::MIN)
        .with_activation_heights(ConfiguredActivationHeights {
            nu6: Some(1),
            ..Default::default()
        })
        .expect("failed to set activation heights");

    let network = base_network_params
        .clone()
        .with_funding_streams(vec![ConfiguredFundingStreams {
            // Start checking funding streams from block height 1
            height_range: Some(Height(1)..Height(100)),
            // Use default post-NU6 recipients
            recipients: None,
        }])
        .to_network()
        .expect("failed to build configured network");

    tracing::info!("built configured Testnet, starting state service and block verifier");

    let default_test_config = default_test_config(&network);
    let mining_config = default_test_config.mining;
    let miner_params = MinerParams::new(&network, mining_config.clone())?;

    let (state, read_state, latest_chain_tip, _chain_tip_change) =
        zebra_state::init_test_services(&network).await;

    let (
        block_verifier_router,
        _transaction_verifier,
        _parameter_download_task_handle,
        _max_checkpoint_height,
    ) = zebra_consensus::router::init_test(
        zebra_consensus::Config::default(),
        &network,
        state.clone(),
    )
    .await;

    tracing::info!("started state service and block verifier, committing Regtest genesis block");

    let genesis_hash = block_verifier_router
        .clone()
        .oneshot(zebra_consensus::Request::Commit(regtest_genesis_block()))
        .await
        .expect("should validate Regtest genesis block");

    let mut mempool = MockService::build()
        .with_max_request_delay(Duration::from_secs(5))
        .for_unit_tests();
    let mut mock_sync_status = MockSyncStatus::default();
    mock_sync_status.set_is_close_to_tip(true);

    let submitblock_channel = SubmitBlockChannel::new();

    let (_tx, rx) = tokio::sync::watch::channel(None);

    let (rpc, _) = RpcImpl::new(
        network.clone(),
        mining_config,
        false,
        "0.0.1",
        "Zebra tests",
        mempool.clone(),
        state.clone(),
        read_state.clone(),
        block_verifier_router,
        mock_sync_status,
        latest_chain_tip,
        MockAddressBookPeers::default(),
        rx,
        Some(submitblock_channel.sender()),
    );

    let make_mock_mempool_request_handler = || async move {
        mempool
            .expect_request(mempool::Request::FullTransactions)
            .await
            .respond(mempool::Response::FullTransactions {
                transactions: vec![],
                transaction_dependencies: Default::default(),
                // tip hash needs to match chain info for long poll requests
                last_seen_tip_hash: genesis_hash,
            });
    };

    let block_template_fut = rpc.get_block_template(None);
    let mock_mempool_request_handler = make_mock_mempool_request_handler.clone()();
    let (block_template, _) = tokio::join!(block_template_fut, mock_mempool_request_handler);
    let GetBlockTemplateResponse::TemplateMode(block_template) =
        block_template.expect("unexpected error in getblocktemplate RPC call")
    else {
        panic!(
            "this getblocktemplate call without parameters should return the `TemplateMode` variant of the response"
        )
    };

    let proposal_block = proposal_block_from_template(&block_template, None, &network)?;
    let hex_proposal_block = HexData(proposal_block.zcash_serialize_to_vec()?);

    // Check that the block template is a valid block proposal
    let GetBlockTemplateResponse::ProposalMode(block_proposal_result) = rpc
        .get_block_template(Some(GetBlockTemplateParameters::new(
            GetBlockTemplateRequestMode::Proposal,
            Some(hex_proposal_block),
            Default::default(),
            Default::default(),
            Default::default(),
        )))
        .await?
    else {
        panic!(
            "this getblocktemplate call should return the `ProposalMode` variant of the response"
        )
    };

    assert!(
        block_proposal_result.is_valid(),
        "block proposal should succeed"
    );

    // Submit the same block
    let submit_block_response = rpc
        .submit_block(HexData(proposal_block.zcash_serialize_to_vec()?), None)
        .await?;

    assert_eq!(
        submit_block_response,
        SubmitBlockResponse::Accepted,
        "valid block should be accepted"
    );

    // Check that the submitblock channel received the submitted block
    let mut submit_block_receiver = submitblock_channel.receiver();
    let submit_block_channel_data = submit_block_receiver.recv().await.expect("channel is open");
    assert_eq!(
        submit_block_channel_data,
        (
            proposal_block.hash(),
            proposal_block.coinbase_height().unwrap()
        ),
        "submitblock channel should receive the submitted block"
    );

    // Use an invalid coinbase transaction (with an output value greater than the `block_subsidy + miner_fees - expected_lockbox_funding_stream`)

    let make_configured_recipients_with_lockbox_numerator = |numerator| {
        Some(vec![
            ConfiguredFundingStreamRecipient {
                receiver: FundingStreamReceiver::Deferred,
                numerator,
                addresses: None,
            },
            ConfiguredFundingStreamRecipient::new_for(FundingStreamReceiver::MajorGrants),
        ])
    };

    // Gets the next block template
    let block_template_fut = rpc.get_block_template(None);
    let mock_mempool_request_handler = make_mock_mempool_request_handler.clone()();
    let (block_template, _) = tokio::join!(block_template_fut, mock_mempool_request_handler);
    let GetBlockTemplateResponse::TemplateMode(block_template) =
        block_template.expect("unexpected error in getblocktemplate RPC call")
    else {
        panic!(
            "this getblocktemplate call without parameters should return the `TemplateMode` variant of the response"
        )
    };

    let valid_original_block_template = block_template.clone();

    let zebra_state::GetBlockTemplateChainInfo {
        chain_history_root, ..
    } = fetch_chain_info(read_state.clone()).await?;

    let net = base_network_params
        .clone()
        .with_funding_streams(vec![ConfiguredFundingStreams {
            height_range: Some(Height(1)..Height(100)),
            recipients: make_configured_recipients_with_lockbox_numerator(0),
        }])
        .to_network()
        .expect("failed to build configured network");

    let coinbase_txn = TransactionTemplate::new_coinbase(
        &net,
        Height(block_template.height()),
        &miner_params,
        Amount::zero(),
    )
    .expect("coinbase transaction should be valid under the given parameters");

    let default_roots = DefaultRoots::from_coinbase(
        &net,
        Height(block_template.height()),
        &coinbase_txn,
        chain_history_root,
        &[],
    );

    let block_template = BlockTemplateResponse::new(
        block_template.capabilities().clone(),
        block_template.version(),
        block_template.previous_block_hash(),
        default_roots.block_commitments_hash(),
        default_roots.block_commitments_hash(),
        default_roots.block_commitments_hash(),
        default_roots,
        block_template.transactions().clone(),
        coinbase_txn,
        block_template.long_poll_id(),
        block_template.target(),
        block_template.min_time(),
        block_template.mutable().clone(),
        block_template.nonce_range().clone(),
        block_template.sigop_limit(),
        block_template.size_limit(),
        block_template.cur_time(),
        block_template.bits(),
        block_template.height(),
        block_template.max_time(),
        block_template.submit_old(),
    );

    let proposal_block = proposal_block_from_template(&block_template, None, &net)?;

    // Submit the invalid block with an excessive coinbase output value
    let submit_block_response = rpc
        .submit_block(HexData(proposal_block.zcash_serialize_to_vec()?), None)
        .await?;

    tracing::info!(?submit_block_response, "submitted invalid block");

    assert_eq!(
        submit_block_response,
        SubmitBlockResponse::ErrorResponse(SubmitBlockErrorResponse::Rejected),
        "invalid block with excessive coinbase output value should be rejected"
    );

    // Use an invalid coinbase transaction (with an output value less than the `block_subsidy + miner_fees - expected_lockbox_funding_stream`)
    let net = base_network_params
        .clone()
        .with_funding_streams(vec![ConfiguredFundingStreams {
            height_range: Some(Height(1)..Height(100)),
            recipients: make_configured_recipients_with_lockbox_numerator(20),
        }])
        .to_network()
        .expect("failed to build configured network");

    let coinbase_txn = TransactionTemplate::new_coinbase(
        &net,
        Height(block_template.height()),
        &miner_params,
        Amount::zero(),
    )
    .expect("coinbase transaction should be valid under the given parameters");

    let default_roots = DefaultRoots::from_coinbase(
        &net,
        Height(block_template.height()),
        &coinbase_txn,
        chain_history_root,
        &[],
    );

    let block_template = BlockTemplateResponse::new(
        block_template.capabilities().clone(),
        block_template.version(),
        block_template.previous_block_hash(),
        default_roots.block_commitments_hash(),
        default_roots.block_commitments_hash(),
        default_roots.block_commitments_hash(),
        default_roots,
        block_template.transactions().clone(),
        coinbase_txn,
        block_template.long_poll_id(),
        block_template.target(),
        block_template.min_time(),
        block_template.mutable().clone(),
        block_template.nonce_range().clone(),
        block_template.sigop_limit(),
        block_template.size_limit(),
        block_template.cur_time(),
        block_template.bits(),
        block_template.height(),
        block_template.max_time(),
        block_template.submit_old(),
    );

    let proposal_block = proposal_block_from_template(&block_template, None, &net)?;

    // Submit the invalid block with an excessive coinbase input value
    let submit_block_response = rpc
        .submit_block(HexData(proposal_block.zcash_serialize_to_vec()?), None)
        .await?;

    tracing::info!(?submit_block_response, "submitted invalid block");

    assert_eq!(
        submit_block_response,
        SubmitBlockResponse::ErrorResponse(SubmitBlockErrorResponse::Rejected),
        "invalid block with insufficient coinbase output value should be rejected"
    );

    // Check that the original block template can be submitted successfully
    let proposal_block = proposal_block_from_template(&valid_original_block_template, None, &net)?;

    let submit_block_response = rpc
        .submit_block(HexData(proposal_block.zcash_serialize_to_vec()?), None)
        .await?;

    assert_eq!(
        submit_block_response,
        SubmitBlockResponse::Accepted,
        "valid block should be accepted"
    );

    Ok(())
}

/// Test successful block template submission as a block proposal.
///
/// This test can be run locally with:
/// `cargo test --package zebrad --test zebrad-tests -- nu6_3_block_template_proposal --exact --show-output`
#[tokio::test(flavor = "multi_thread")]
async fn nu6_3_block_template_proposal() -> Result<()> {
    use zebra_chain::{
        chain_sync_status::MockSyncStatus,
        parameters::testnet::{self, ConfiguredActivationHeights, ConfiguredFundingStreams},
        work::difficulty::U256,
    };
    use zebra_network::address_book_peers::MockAddressBookPeers;
    use zebra_node_services::mempool;
    use zebra_rpc::client::HexData;
    use zebra_test::mock_service::MockService;

    use zebra_rpc::{
        client::{
            GetBlockTemplateParameters, GetBlockTemplateRequestMode, GetBlockTemplateResponse,
        },
        methods::{RpcImpl, RpcServer},
        proposal_block_from_template, SubmitBlockChannel,
    };

    let _init_guard = zebra_test::init();

    tracing::info!("running nu6_3_block_template_proposal test");

    let base_network_params = testnet::Parameters::build()
        // Regtest genesis hash
        .with_genesis_hash("029f11d80ef9765602235e1bc9727e3eb6ba20839319f761fee920d63401e327")
        .unwrap()
        .with_checkpoints(false)
        .unwrap()
        .with_target_difficulty_limit(U256::from_big_endian(&[0x0f; 32]))
        .unwrap()
        .with_disable_pow(true)
        .with_slow_start_interval(Height::MIN)
        .with_lockbox_disbursements(vec![])
        .with_activation_heights(ConfiguredActivationHeights {
            nu6_3: Some(1),
            ..Default::default()
        });

    let network = base_network_params
        .clone()
        .unwrap()
        .with_funding_streams(vec![ConfiguredFundingStreams {
            // Start checking funding streams from block height 1
            height_range: Some(Height(1)..Height(100)),
            // Use default post-NU6 recipients
            recipients: None,
        }])
        .to_network()
        .unwrap();

    tracing::info!("built configured Testnet, starting state service and block verifier");

    let default_test_config = default_test_config(&network);
    let mining_config = default_test_config.mining;

    let (state, read_state, latest_chain_tip, _chain_tip_change) =
        zebra_state::init_test_services(&network).await;

    let (
        block_verifier_router,
        _transaction_verifier,
        _parameter_download_task_handle,
        _max_checkpoint_height,
    ) = zebra_consensus::router::init_test(
        zebra_consensus::Config::default(),
        &network,
        state.clone(),
    )
    .await;

    tracing::info!("started state service and block verifier, committing Regtest genesis block");

    let genesis_hash = block_verifier_router
        .clone()
        .oneshot(zebra_consensus::Request::Commit(regtest_genesis_block()))
        .await
        .expect("should validate Regtest genesis block");

    let mut mempool = MockService::build()
        .with_max_request_delay(Duration::from_secs(5))
        .for_unit_tests();
    let mut mock_sync_status = MockSyncStatus::default();
    mock_sync_status.set_is_close_to_tip(true);

    let submitblock_channel = SubmitBlockChannel::new();

    let (_tx, rx) = tokio::sync::watch::channel(None);

    let (rpc, _) = RpcImpl::new(
        network.clone(),
        mining_config,
        false,
        "0.0.1",
        "Zebra tests",
        mempool.clone(),
        state.clone(),
        read_state.clone(),
        block_verifier_router,
        mock_sync_status,
        latest_chain_tip,
        MockAddressBookPeers::default(),
        rx,
        Some(submitblock_channel.sender()),
    );

    let make_mock_mempool_request_handler = || async move {
        mempool
            .expect_request(mempool::Request::FullTransactions)
            .await
            .respond(mempool::Response::FullTransactions {
                transactions: vec![],
                transaction_dependencies: Default::default(),
                // tip hash needs to match chain info for long poll requests
                last_seen_tip_hash: genesis_hash,
            });
    };

    let block_template_fut = rpc.get_block_template(None);
    let mock_mempool_request_handler = make_mock_mempool_request_handler.clone()();
    let (block_template, _) = tokio::join!(block_template_fut, mock_mempool_request_handler);
    let GetBlockTemplateResponse::TemplateMode(block_template) =
        block_template.expect("unexpected error in getblocktemplate RPC call")
    else {
        panic!("this getblocktemplate call without parameters should return the `TemplateMode` variant of the response")
    };

    let proposal_block = proposal_block_from_template(&block_template, None, &network)?;
    let hex_proposal_block = HexData(proposal_block.zcash_serialize_to_vec()?);

    // Check that the block template is a valid block proposal
    let GetBlockTemplateResponse::ProposalMode(block_proposal_result) = rpc
        .get_block_template(Some(GetBlockTemplateParameters::new(
            GetBlockTemplateRequestMode::Proposal,
            Some(hex_proposal_block),
            Default::default(),
            Default::default(),
            Default::default(),
        )))
        .await?
    else {
        panic!(
            "this getblocktemplate call should return the `ProposalMode` variant of the response"
        )
    };

    assert!(
        block_proposal_result.is_valid(),
        "block proposal should succeed"
    );

    // Submit the same block
    let submit_block_response = rpc
        .submit_block(HexData(proposal_block.zcash_serialize_to_vec()?), None)
        .await?;

    assert_eq!(
        submit_block_response,
        SubmitBlockResponse::Accepted,
        "valid block should be accepted"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn invalidate_and_reconsider_block() -> Result<()> {
    use zebra_chain::block;

    let _init_guard = zebra_test::init();
    let net = Network::new_regtest(
        ConfiguredActivationHeights {
            nu7: Some(100),
            ..Default::default()
        }
        .into(),
    );
    let mut config = os_assigned_rpc_port_config(false, &net)?;
    config.state.ephemeral = false;

    let test_dir = testdir()?.with_config(&mut config)?;

    let mut child = test_dir.spawn_child(args!["start"])?;
    let rpc_address = read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?;

    tracing::info!("waiting for the genesis block and mempool");

    let rpc_client = RpcRequestClient::new(rpc_address);
    wait_for_mempool_activation(&rpc_client).await?;
    let mut blocks = Vec::new();
    for _ in 0..50 {
        let (block, _) = rpc_client.block_from_template(&net).await?;

        rpc_client.submit_block(block.clone()).await?;
        blocks.push(block);
    }

    tracing::info!("checking that read state has the new non-finalized best chain blocks");
    for expected_block in blocks.clone() {
        let height = expected_block.coinbase_height().unwrap();
        let zebra_block = rpc_client
            .get_block(height.0 as i32)
            .await
            .map_err(|err| eyre!(err))?
            .expect("Zebra test child should have the expected block");

        assert_eq!(
            zebra_block,
            Arc::new(expected_block),
            "Zebra should have the same block"
        );
    }

    // Reject removing the only non-finalized root through the real RPC path (#11536).
    // Only 50 blocks were mined, so no blocks above the checkpoints have finalized.
    let root_height = net.checkpoint_list().max_height().next().unwrap();
    let root = rpc_client
        .get_block(root_height.0.try_into()?)
        .await
        .map_err(|err| eyre!(err))?
        .expect("the first non-finalized block should exist");
    let tip_before: String = rpc_client
        .json_result_from_call("getbestblockhash", "[]")
        .await
        .map_err(|err| eyre!(err))?;
    let root_params = serde_json::to_string(&vec![root.hash().to_string()])?;
    let error = rpc_client
        .json_result_from_call::<()>("invalidateblock", &root_params)
        .await
        .expect_err("invalidating the only non-finalized root must return an RPC error");
    assert!(
        error
            .to_string()
            .contains("root of the only non-finalized chain"),
        "expected the root-invalidation error, got: {error}"
    );
    let tip_after: String = rpc_client
        .json_result_from_call("getbestblockhash", "[]")
        .await
        .map_err(|err| eyre!(err))?;
    assert_eq!(
        tip_after, tip_before,
        "rejected invalidation must preserve the tip"
    );

    tracing::info!("invalidating blocks");

    // Note: This is the block at height 7, it's the 6th generated block.
    let block_6_hash = blocks
        .get(5)
        .expect("should have 50 blocks")
        .hash()
        .to_string();
    let params = serde_json::to_string(&vec![block_6_hash]).expect("should serialize successfully");

    let _: () = rpc_client
        .json_result_from_call("invalidateblock", &params)
        .await
        .map_err(|err| eyre!(err))?;

    let expected_reconsidered_hashes = blocks
        .iter()
        .skip(5)
        .map(|block| block.hash())
        .collect::<Vec<_>>();

    tracing::info!("reconsidering blocks");

    let reconsidered_hashes: Vec<block::Hash> = rpc_client
        .json_result_from_call("reconsiderblock", &params)
        .await
        .map_err(|err| eyre!(err))?;

    assert_eq!(
        reconsidered_hashes, expected_reconsidered_hashes,
        "reconsidered hashes should match expected hashes"
    );

    child.kill(false)?;
    let output = child.wait_with_output()?;

    // Make sure the command was killed
    output.assert_was_killed()?;

    output.assert_failure()?;

    Ok(())
}

/// Checks that `getblockchaininfo` reports `initial_block_download_complete: true` and stops
/// extrapolating `estimatedheight` on Regtest from genesis and after mining blocks.
#[tokio::test]
async fn regtest_getblockchaininfo_initial_block_download_complete() -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(Default::default());
    let mut config = os_assigned_rpc_port_config(false, &network)?;
    config.mempool.debug_enable_at_height = Some(0);

    let mut zebrad = testdir()?
        .with_config(&mut config)?
        .spawn_child(args!["start"])?;
    let rpc_address = read_listen_addr_from_logs(&mut zebrad, OPENED_RPC_ENDPOINT_MSG)?;

    let client = RpcRequestClient::new(rpc_address);
    wait_for_mempool_activation(&client).await?;

    let genesis_info = client.blockchain_info().await?;
    assert_eq!(genesis_info.blocks(), Height(0));
    assert!(genesis_info.initial_block_download_complete());
    assert_eq!(genesis_info.estimated_height(), Height(0));
    assert_eq!(genesis_info.verification_progress(), 1.0);

    client.generate(2).await?;

    let mined_info = client.blockchain_info().await?;
    assert_eq!(mined_info.blocks(), Height(2));
    assert!(mined_info.initial_block_download_complete());
    assert_eq!(mined_info.estimated_height(), Height(2));
    assert_eq!(mined_info.verification_progress(), 1.0);

    zebrad.kill(false)?;
    let output = zebrad.wait_with_output()?;
    output.assert_failure()?.assert_was_killed()?;

    Ok(())
}

/// `preciousblock` accepts the best tip and a finalized block through the real RPC and state
/// path, and reports an unknown block with the "Block not found" error (code -5).
#[tokio::test(flavor = "multi_thread")]
async fn precious_block_rpc_finds_known_blocks_and_rejects_unknown_blocks() -> Result<()> {
    let _init_guard = zebra_test::init();
    let net = Network::new_regtest(Default::default());
    let mut config = os_assigned_rpc_port_config(false, &net)?;
    config.state.ephemeral = false;

    let test_dir = testdir()?.with_config(&mut config)?;

    let mut child = test_dir.spawn_child(args!["start"])?;
    let rpc_address = read_listen_addr_from_logs(&mut child, OPENED_RPC_ENDPOINT_MSG)?;

    let rpc_client = RpcRequestClient::new(rpc_address);
    wait_for_mempool_activation(&rpc_client).await?;
    rpc_client.generate(3).await?;

    let tip: String = rpc_client
        .json_result_from_call("getbestblockhash", "[]")
        .await
        .map_err(|err| eyre!(err))?;
    // The genesis block is the only checkpoint on Regtest, so it is finalized.
    let finalized: String = rpc_client
        .json_result_from_call("getblockhash", "[0]")
        .await
        .map_err(|err| eyre!(err))?;

    for known_hash in [&tip, &finalized] {
        let _: () = rpc_client
            .json_result_from_call("preciousblock", serde_json::to_string(&[known_hash])?)
            .await
            .map_err(|err| eyre!(err))?;
    }
    let tip_after: String = rpc_client
        .json_result_from_call("getbestblockhash", "[]")
        .await
        .map_err(|err| eyre!(err))?;
    assert_eq!(tip_after, tip, "these calls must keep the best tip");

    let unknown = serde_json::to_string(&["00".repeat(32)])?;
    let response: serde_json::Value = serde_json::from_str(
        &rpc_client
            .text_from_call("preciousblock", unknown)
            .await
            .map_err(|err| eyre!(err))?,
    )?;
    assert_eq!(response["error"]["code"], -5, "response: {response}");
    assert_eq!(response["error"]["message"], "Block not found");

    kill_and_assert_stopped(child)
}

/// The commitment read answers for the chain of the block's parent: the best chain's tip, a side
/// chain, or the finalized tip. It says when the parent is unknown, when the block is from
/// before NU5, and when the authorizing data is not the block's.
#[tokio::test(flavor = "multi_thread")]
async fn commitment_read_answers_for_the_parents_chain() -> Result<()> {
    const NU5: u32 = 3;
    const LAST_CHECKPOINT: u32 = 4;
    const FORK: u32 = 5;

    let _init_guard = zebra_test::init();

    let activation_heights = ConfiguredActivationHeights {
        canopy: Some(1),
        nu5: Some(NU5),
        ..Default::default()
    };
    let miner = Miner::start(&Network::new_regtest(activation_heights.into())).await?;
    let old = miner.mine(FORK + 2).await?;
    miner.rewind(FORK).await?;
    let new = miner.mine(3).await?;
    miner.stop()?;
    assert_ne!(old[FORK as usize + 1].hash(), new[FORK as usize + 1].hash());

    let network = Network::new_regtest(RegtestParameters {
        activation_heights,
        checkpoints: Some(ConfiguredCheckpoints::HeightsAndHashes(
            [0, LAST_CHECKPOINT]
                .map(|height| (Height(height), old[height as usize].hash()))
                .to_vec(),
        )),
        ..Default::default()
    });
    let (state, read_state, _chain_tip, _chain_tip_change) =
        zebra_state::init_test_services(&network).await;
    let (verifier, _tx_verifier, _task_handles, _max_checkpoint_height) =
        zebra_consensus::router::init_test(zebra_consensus::Config::default(), &network, state)
            .await;

    // The old branch up to 6 becomes a side chain; the new branch up to 7 is the best chain.
    // The block at 7 on the old branch, and at 8 on the new one, are not committed.
    let committed: Vec<_> = old[..=FORK as usize + 1]
        .iter()
        .chain(&new[FORK as usize + 1..=FORK as usize + 2])
        .cloned()
        .collect();
    // The checkpoint verifier answers once a whole checkpoint range has arrived, so that range
    // is sent at once. The blocks above it are sent in order, once it is on disk.
    let commit = |block: Arc<Block>| {
        let height = block.coinbase_height();
        let commit = tokio::spawn(tokio::time::timeout(
            COMMIT_TIMEOUT,
            verifier
                .clone()
                .oneshot(zebra_consensus::Request::Commit(block)),
        ));
        async move {
            commit
                .await?
                .map_err(|_| eyre!("the block at {height:?} must be answered"))?
                .map_err(|error| eyre!("the block at {height:?} must commit: {error}"))
        }
    };
    let (checkpointed, above) = committed.split_at(LAST_CHECKPOINT as usize + 1);
    let range: Vec<_> = checkpointed.iter().cloned().map(commit).collect();
    for block in range {
        block.await?;
    }
    for block in above {
        commit(block.clone()).await?;
    }

    let check = |block: &Arc<Block>, height: u32, auth_data_root| {
        let read_state = read_state.clone();
        let header = block.header.clone();
        async move {
            let request = zebra_state::ReadRequest::CheckParentBlockCommitments {
                header,
                height: Height(height),
                auth_data_root,
            };
            match read_state
                .oneshot(request)
                .await
                .map_err(|error| eyre!(error))?
            {
                zebra_state::ReadResponse::ParentBlockCommitments(answer) => Ok(answer),
                other => Err(eyre!("unexpected response {other:?}")),
            }
        }
    };
    use zebra_state::BlockCommitments::*;

    let tip_child = &new[FORK as usize + 3];
    assert_eq!(
        check(tip_child, FORK + 3, tip_child.auth_data_root()).await?,
        Valid,
        "parent is the best chain's tip"
    );
    let side_child = &old[FORK as usize + 2];
    assert_eq!(
        check(side_child, FORK + 2, side_child.auth_data_root()).await?,
        Valid,
        "parent is on a side chain"
    );
    let finalized_child = &old[LAST_CHECKPOINT as usize + 1];
    assert_eq!(
        check(
            finalized_child,
            LAST_CHECKPOINT + 1,
            finalized_child.auth_data_root()
        )
        .await?,
        Valid,
        "parent is the finalized tip"
    );

    let mut orphan = (**tip_child).clone();
    Arc::make_mut(&mut orphan.header).previous_block_hash = zebra_chain::block::Hash([0xaa; 32]);
    let orphan = Arc::new(orphan);
    assert_eq!(
        check(&orphan, FORK + 3, orphan.auth_data_root()).await?,
        ParentUnknown,
        "parent is unknown"
    );

    let before_nu5 = &old[NU5 as usize - 1];
    assert_eq!(
        check(before_nu5, NU5 - 1, before_nu5.auth_data_root()).await?,
        BeforeNu5,
        "the block is from before NU5"
    );

    // Each child, checked with the other branch's authorizing data, or with changed data.
    let changed = forge_authorizing_data(side_child);
    assert_eq!(
        check(side_child, FORK + 2, changed.auth_data_root()).await?,
        Mismatch,
        "the authorizing data is not the block's"
    );
    let changed = forge_authorizing_data(tip_child);
    assert_eq!(
        check(tip_child, FORK + 3, changed.auth_data_root()).await?,
        Mismatch,
        "the authorizing data is not the block's"
    );

    Ok(())
}
