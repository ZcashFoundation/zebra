//! What the local test peer answers, asked over a real connection.
//!
//! The sync tests rely on the peer to serve its chain as a node would, and to change its answers
//! only as its faults say.

use std::{collections::HashSet, sync::Arc, time::Duration};

use color_eyre::eyre::{eyre, Result};
use tokio::runtime::Runtime;
use tower::{Service, ServiceExt};

use zebra_chain::{
    block::{self, merkle, Block, Header},
    parameters::{testnet::ConfiguredActivationHeights, Network},
    serialization::{ZcashDeserializeInto, MAX_HEADERS_PER_MESSAGE},
};
use zebra_network::{InventoryResponse, Request, Response};

use crate::common::{
    regtest::Miner,
    sync::{ChainPeer, PeerFault},
};

/// How long the tests wait for an answer that the peer does not send.
const NO_ANSWER_WAIT: Duration = Duration::from_secs(3);

/// The Mainnet blocks from the genesis block up that the test vectors hold, with real proof of
/// work.
fn mainnet_chain() -> Result<Vec<Arc<Block>>> {
    zebra_test::vectors::CONTINUOUS_MAINNET_BLOCKS
        .values()
        .map(|bytes| Ok(Arc::new(bytes.zcash_deserialize_into::<Block>()?)))
        .collect()
}

/// The Mainnet genesis block, and `len` made-up blocks above it. Only their hashes connect.
fn long_chain(len: u32) -> Result<Vec<Arc<Block>>> {
    let genesis = mainnet_chain()?.remove(0);
    let mut chain = vec![genesis.clone()];
    for height in 1..=len {
        let mut header = *genesis.header;
        header.previous_block_hash = chain.last().expect("the chain has a genesis block").hash();
        let mut nonce = [0; 32];
        nonce[..4].copy_from_slice(&height.to_le_bytes());
        header.nonce = nonce.into();
        chain.push(Arc::new(Block {
            header: Arc::new(header),
            transactions: genesis.transactions.clone(),
        }));
    }
    Ok(chain)
}

/// Sends `request` to `peer` on a connection of its own, and returns the answer, or `None` if
/// none came in [`NO_ANSWER_WAIT`].
///
/// The peer runs its own runtime, so the tests are not async: this runs the connection on a
/// runtime of its own.
fn ask(network: &Network, peer: &ChainPeer, request: Request) -> Result<Option<Response>> {
    Runtime::new()?.block_on(async {
        let mut client = zebra_network::connect_isolated_tcp_direct(
            network,
            peer.listen_addr(),
            "chain peer test".to_string(),
        )
        .await
        .map_err(|e| eyre!(e))?;
        let call = client.ready().await.map_err(|e| eyre!(e))?.call(request);
        match tokio::time::timeout(NO_ANSWER_WAIT, call).await {
            Ok(answer) => Ok(Some(answer.map_err(|e| eyre!(e))?)),
            Err(_elapsed) => Ok(None),
        }
    })
}

/// Asks `peer` for the headers after `known_blocks`, up to `stop`.
fn headers(
    network: &Network,
    peer: &ChainPeer,
    known_blocks: Vec<block::Hash>,
    stop: Option<block::Hash>,
) -> Result<Vec<Header>> {
    match ask(network, peer, Request::FindHeaders { known_blocks, stop })? {
        Some(Response::BlockHeaders(headers)) => {
            Ok(headers.into_iter().map(|h| *h.header).collect())
        }
        other => Err(eyre!("expected headers, got {other:?}")),
    }
}

/// Asks `peer` for the blocks with `hashes`. Returns the blocks it sent, in the order of
/// `hashes`, or `None` if it did not answer.
fn blocks(
    network: &Network,
    peer: &ChainPeer,
    hashes: Vec<block::Hash>,
) -> Result<Option<Vec<Arc<Block>>>> {
    let request = Request::BlocksByHash(hashes.iter().copied().collect());
    match ask(network, peer, request)? {
        None => Ok(None),
        Some(Response::Blocks(answers)) => {
            let mut sent: Vec<Arc<Block>> = answers
                .into_iter()
                .filter_map(|answer| match answer {
                    InventoryResponse::Available((block, _)) => Some(block),
                    InventoryResponse::Missing(_) => None,
                })
                .collect();
            sent.sort_by_key(|block| hashes.iter().position(|hash| *hash == block.hash()));
            Ok(Some(sent))
        }
        Some(other) => Err(eyre!("expected blocks, got {other:?}")),
    }
}

fn hashes_of(headers: &[Header]) -> Vec<block::Hash> {
    headers.iter().map(block::Hash::from).collect()
}

fn chain_hashes(chain: &[Arc<Block>]) -> Vec<block::Hash> {
    chain.iter().map(|block| block.hash()).collect()
}

/// The peer answers a header request from the first block of the locator that is on its chain,
/// up to the stop hash or its tip. Off its chain, it answers from the genesis block.
#[test]
fn answers_headers_after_the_locator() -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let chain = mainnet_chain()?;
    let tip = chain.len() - 1;
    assert!(tip >= 8, "the test needs a few blocks");
    let all = chain_hashes(&chain);
    let peer = ChainPeer::spawn(&network, chain.clone())?;

    // The locator lists blocks from the highest down: the answer starts after the first known one.
    let unknown = block::Hash([0xaa; 32]);
    let answer = headers(&network, &peer, vec![unknown, all[3], all[1]], None)?;
    assert_eq!(
        hashes_of(&answer),
        all[4..],
        "after the highest known block, up to the tip"
    );

    let answer = headers(&network, &peer, vec![all[3]], Some(all[6]))?;
    assert_eq!(
        hashes_of(&answer),
        all[4..=6],
        "up to the stop hash, which is included"
    );

    let answer = headers(&network, &peer, vec![unknown], None)?;
    assert_eq!(
        hashes_of(&answer),
        all,
        "off the chain, from the genesis block"
    );

    let answer = headers(&network, &peer, vec![all[tip]], None)?;
    assert!(answer.is_empty(), "nothing after the tip");

    for (header, block) in headers(&network, &peer, vec![all[0]], None)?
        .iter()
        .zip(&chain[1..])
    {
        assert_eq!(
            header, &*block.header,
            "an honest peer serves the real headers"
        );
    }

    Ok(())
}

/// The peer sends at most 160 headers in one answer, as a node does.
#[test]
fn answers_at_most_160_headers() -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let chain = long_chain(200)?;
    let all = chain_hashes(&chain);
    let peer = ChainPeer::spawn(&network, chain)?;

    let first = headers(&network, &peer, vec![all[0]], None)?;
    assert_eq!(first.len(), MAX_HEADERS_PER_MESSAGE);
    assert_eq!(hashes_of(&first), all[1..=MAX_HEADERS_PER_MESSAGE]);

    let rest = headers(&network, &peer, vec![all[MAX_HEADERS_PER_MESSAGE]], None)?;
    assert_eq!(hashes_of(&rest), all[MAX_HEADERS_PER_MESSAGE + 1..]);

    Ok(())
}

/// A peer whose headers do not connect changes the parent of one header, and the headers above
/// it connect to the changed one.
#[test]
fn serves_a_header_that_does_not_connect() -> Result<()> {
    const AT: usize = 5;

    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let chain = mainnet_chain()?;
    let all = chain_hashes(&chain);
    let peer = ChainPeer::spawn_with_faults(
        &network,
        chain.clone(),
        [PeerFault::HeadersDoNotConnect(block::Height(AT as u32))],
    )?;

    let answer = headers(&network, &peer, vec![all[0]], None)?;
    let served = hashes_of(&answer);
    // The answer starts at height 1.
    let at = AT - 1;
    assert_eq!(
        served[..at],
        all[1..AT],
        "the headers below it are the real ones"
    );
    assert_ne!(
        answer[at].previous_block_hash,
        all[AT - 1],
        "the header does not connect to the one before it"
    );
    for i in at + 1..answer.len() {
        assert_eq!(
            answer[i].previous_block_hash,
            served[i - 1],
            "the headers above it connect to the changed one"
        );
    }

    Ok(())
}

/// A peer with bad proof of work changes the nonce of one header, so its Equihash solution
/// fails. The headers above it connect to the changed one.
#[test]
fn serves_a_header_with_bad_proof_of_work() -> Result<()> {
    const AT: usize = 5;

    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let chain = mainnet_chain()?;
    let all = chain_hashes(&chain);
    let peer = ChainPeer::spawn_with_faults(
        &network,
        chain.clone(),
        [PeerFault::BadProofOfWork(block::Height(AT as u32))],
    )?;

    let answer = headers(&network, &peer, vec![all[0]], None)?;
    let served = hashes_of(&answer);
    let at = AT - 1;
    for header in &answer[..at] {
        header.solution.check(header)?;
    }
    assert_eq!(
        served[..at],
        all[1..AT],
        "the headers below it are the real ones"
    );
    assert_eq!(
        answer[at].previous_block_hash,
        all[AT - 1],
        "the changed header connects to the one before it"
    );
    assert!(
        answer[at].solution.check(&answer[at]).is_err(),
        "the changed header's proof of work fails"
    );
    for i in at + 1..answer.len() {
        assert_eq!(answer[i].previous_block_hash, served[i - 1]);
    }

    Ok(())
}

/// Each peer listens on an address of its own, so that banning one bans no other peer.
#[test]
fn peers_listen_on_addresses_of_their_own() -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let chain = mainnet_chain()?;
    let all = chain_hashes(&chain);
    let honest = ChainPeer::spawn(&network, chain.clone())?;
    let first =
        ChainPeer::spawn_with_faults(&network, chain.clone(), [PeerFault::NeverAnswersBodies])?;
    let second =
        ChainPeer::spawn_with_faults(&network, chain.clone(), [PeerFault::NeverAnswersBodies])?;

    let ips: HashSet<_> = [&honest, &first, &second]
        .iter()
        .map(|peer| peer.listen_addr().ip())
        .collect();
    assert_eq!(
        ips.len(),
        3,
        "each peer has an IP address of its own: {ips:?}"
    );
    assert!(
        ips.iter().all(|ip| ip.is_loopback()),
        "every peer is local: {ips:?}"
    );

    for peer in [&honest, &first, &second] {
        let answer = headers(&network, peer, vec![all[0]], None)?;
        assert_eq!(hashes_of(&answer), all[1..], "every peer can be reached");
    }

    Ok(())
}

/// A peer that never answers bodies sends nothing for a block request.
#[test]
fn never_answers_bodies() -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let chain = mainnet_chain()?;
    let all = chain_hashes(&chain);
    let honest = ChainPeer::spawn(&network, chain.clone())?;
    let silent = ChainPeer::spawn_with_faults(&network, chain, [PeerFault::NeverAnswersBodies])?;

    let answer = blocks(&network, &honest, vec![all[1]])?;
    assert_eq!(answer.map(|b| chain_hashes(&b)), Some(vec![all[1]]));
    let answer = blocks(&network, &silent, vec![all[1]])?;
    assert!(answer.is_none(), "no answer, got {answer:?}");

    Ok(())
}

/// A peer that answers short sends the first blocks it was asked for, and nothing for the rest.
#[test]
fn answers_bodies_short() -> Result<()> {
    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let chain = mainnet_chain()?;
    let all = chain_hashes(&chain);
    let peer = ChainPeer::spawn_with_faults(&network, chain, [PeerFault::AnswersShort(2)])?;

    let answer = blocks(&network, &peer, all[1..=2].to_vec())?;
    assert_eq!(answer.map(|b| chain_hashes(&b)), Some(all[1..=2].to_vec()));

    // A connection waits for every block it asked for, so it sees no answer at all.
    let answer = blocks(&network, &peer, all[1..=3].to_vec())?;
    assert!(answer.is_none(), "no complete answer, got {answer:?}");

    Ok(())
}

/// A peer that changes a transaction serves a body with the block's hash whose transactions
/// don't match its Merkle root.
#[test]
fn serves_a_body_with_a_changed_transaction() -> Result<()> {
    const AT: usize = 3;

    let _init_guard = zebra_test::init();

    let network = Network::Mainnet;
    let chain = mainnet_chain()?;
    let all = chain_hashes(&chain);
    let peer = ChainPeer::spawn_with_faults(
        &network,
        chain.clone(),
        [PeerFault::ChangesTransaction(block::Height(AT as u32))],
    )?;

    let answer = blocks(&network, &peer, all[AT - 1..=AT].to_vec())?
        .ok_or_else(|| eyre!("the peer answers"))?;
    assert_eq!(chain_hashes(&answer), all[AT - 1..=AT].to_vec());

    let root = |block: &Block| block.transactions.iter().collect::<merkle::Root>();
    assert_eq!(
        root(&answer[0]),
        answer[0].header.merkle_root,
        "other blocks are real"
    );
    assert_ne!(
        root(&answer[1]),
        answer[1].header.merkle_root,
        "the changed body does not match its Merkle root"
    );

    Ok(())
}

/// From NU5 on, a peer that changes authorizing data serves a body with the block's hash and
/// Merkle root, and another authorizing data root.
#[test]
fn serves_a_body_with_changed_authorizing_data() -> Result<()> {
    const AT: usize = 3;

    let _init_guard = zebra_test::init();

    let network = Network::new_regtest(
        ConfiguredActivationHeights {
            nu5: Some(1),
            ..Default::default()
        }
        .into(),
    );
    let chain = Runtime::new()?.block_on(async {
        let miner = Miner::start(&network).await?;
        let chain = miner.mine(AT as u32 + 1).await?;
        miner.stop()?;
        Ok::<_, color_eyre::Report>(chain)
    })?;
    let all = chain_hashes(&chain);
    let peer = ChainPeer::spawn_with_faults(
        &network,
        chain.clone(),
        [PeerFault::ChangesAuthorizingData(block::Height(AT as u32))],
    )?;

    let answer = blocks(&network, &peer, all[AT - 1..=AT].to_vec())?
        .ok_or_else(|| eyre!("the peer answers"))?;
    assert_eq!(chain_hashes(&answer), all[AT - 1..=AT].to_vec());

    let root = |block: &Block| block.transactions.iter().collect::<merkle::Root>();
    let auth_root = |block: &Block| block.transactions.iter().collect::<merkle::AuthDataRoot>();
    assert_eq!(answer[0], chain[AT - 1], "other blocks are real");
    assert_eq!(
        root(&answer[1]),
        answer[1].header.merkle_root,
        "the changed body still matches its Merkle root"
    );
    assert_ne!(
        auth_root(&answer[1]),
        auth_root(&chain[AT]),
        "the changed body has other authorizing data"
    );

    Ok(())
}
