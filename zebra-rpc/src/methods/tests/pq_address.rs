//! Tests for post-quantum (PQ) lookup strings in the address RPCs, and for the RPCs that omit
//! PQ coins and receivers.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use chrono::Utc;
use hex::ToHex;
use tower::buffer::Buffer;
use zebra_chain::transparent::{PqFormat, PqScheme};

use zebra_chain::{
    amount::Amount,
    block::{self, Height},
    chain_sync_status::MockSyncStatus,
    chain_tip::{mock::MockChainTip, ChainTip, NoChainTip},
    parameters::{Network, NetworkKind},
    transaction::{self, LockTime, Transaction},
    transparent::{self, pq_address, OutputIndex},
};
use zebra_network::address_book_peers::MockAddressBookPeers;
use zebra_node_services::BoxError;
use zebra_state::{
    AddressUtxos, MinedTx, OutputLocation, PqKeyUtxos, ReadRequest, ReadResponse,
    TransactionLocation,
};
use zebra_test::mock_service::{MockService, PanicAssertion};

use crate::{
    methods::{
        GetAddressBalanceRequest, GetAddressBalanceResponse, GetAddressTxIdsRequest,
        GetAddressTxIdsResponse, GetAddressTxIdsResponseObject, GetAddressUtxosRequest,
        GetAddressUtxosResponse, GetAddressUtxosResponseObject, RpcImpl, RpcServer, Utxo,
        UtxoAddress, ValidateAddresses, ZListUnifiedReceiversResponse, MAX_ADDRESS_QUERY_RESULTS,
        MAX_REQUEST_ADDRESSES,
    },
    server::error::LegacyCode,
};

type MockReadState = MockService<ReadRequest, ReadResponse, PanicAssertion, BoxError>;

/// A Mainnet spelling of the key of [`vector_commitment`] with an Address Expiry Height item.
/// It is the `pq_expiry_height` case of the shared lookup string vectors in librustzcash.
const VECTOR_KEY_WITH_EXPIRY: &str = "tu1hqlp6sxr2sqh6xv5v77f6hgn6gysr4ag9psen325xfr26fs7a0tcdq7gf677vnh5d6sctj5lmc25f5k5xrp6lms3dpwqm6lwdy";

/// A valid Mainnet payment address with an Orchard receiver and a PQ receiver. It is the
/// `orchard_and_pq` case of the shared lookup string vectors, and it is not a lookup string.
const ORCHARD_AND_PQ: &str = "tu1dzxx3k83tgyatunps4l7ws0865phznk4yjs0hvsd4m5fkuclwsen2njhd0prsrxzd2w8hjns4em7yg2lyxneq2xn6t3jtaagj3jc9st2qlq";

/// The commitment of the shared lookup string vectors: the bytes 0x20 to 0x3f.
fn vector_commitment() -> [u8; 32] {
    std::array::from_fn(|i| 0x20 + u8::try_from(i).expect("the index is below 32"))
}

/// Returns a Bonsai lock with `commitment`.
fn lock(commitment: [u8; 32]) -> transparent::PqLock {
    transparent::PqLock {
        format: PqFormat::ZERO,
        scheme: PqScheme::BONSAI,
        commitment,
    }
}

/// Returns the canonical lookup string of `lock` on `network`.
fn lookup_string_on(network: NetworkKind, lock: &transparent::PqLock) -> String {
    pq_address::encode_lock(network, lock).expect("test locks have format 0")
}

/// Returns the canonical Mainnet lookup string of `lock`.
fn lookup_string(lock: &transparent::PqLock) -> String {
    lookup_string_on(NetworkKind::Mainnet, lock)
}

fn t_address() -> transparent::Address {
    transparent::Address::from_pub_key_hash(NetworkKind::Mainnet, [7; 20])
}

fn txid(seed: u8) -> transaction::Hash {
    transaction::Hash([seed; 32])
}

fn tip() -> Option<(Height, block::Hash)> {
    Some((Height(10), block::Hash([0x10; 32])))
}

fn pq_coin(lock: transparent::PqLock, zatoshis: u64) -> transparent::PqOutput {
    transparent::PqOutput::new(Amount::try_from(zatoshis).unwrap(), lock)
}

fn t_output(zatoshis: u64) -> transparent::Output {
    transparent::Output::new(Amount::try_from(zatoshis).unwrap(), t_address().script())
}

fn balance(zatoshis: u64) -> ReadResponse {
    ReadResponse::AddressBalance {
        balance: Amount::try_from(zatoshis).unwrap(),
        received: zatoshis,
        tip: tip(),
    }
}

fn pq_balance(zatoshis: u64) -> ReadResponse {
    ReadResponse::PqKeyBalance {
        balance: Amount::try_from(zatoshis).unwrap(),
        received: zatoshis,
        tip: tip(),
    }
}

/// Returns `response` as read from a chain snapshot with tip `tip`.
fn at_tip(response: ReadResponse, tip: Option<(Height, block::Hash)>) -> ReadResponse {
    match response {
        ReadResponse::AddressBalance {
            balance, received, ..
        } => ReadResponse::AddressBalance {
            balance,
            received,
            tip,
        },
        ReadResponse::PqKeyBalance {
            balance, received, ..
        } => ReadResponse::PqKeyBalance {
            balance,
            received,
            tip,
        },
        ReadResponse::AddressesTransactionIds { tx_ids, .. } => {
            ReadResponse::AddressesTransactionIds { tx_ids, tip }
        }
        ReadResponse::PqKeysTransactionIds { tx_ids, .. } => {
            ReadResponse::PqKeysTransactionIds { tx_ids, tip }
        }
        _ => unreachable!("the tests only answer address index reads"),
    }
}

/// Returns a Mainnet RPC that reads from `read_state`, with the result cap `cap` for
/// `getaddresstxids` and `getaddressutxos`.
fn rpc_with_cap<Tip>(
    read_state: &MockReadState,
    chain_tip: Tip,
    cap: usize,
) -> impl RpcServer + Clone
where
    Tip: ChainTip + Clone + Send + Sync + 'static,
{
    let (_tx, rx) = tokio::sync::watch::channel(None);
    let (rpc, _) = RpcImpl::new(
        Network::Mainnet,
        Default::default(),
        Default::default(),
        "0.0.1",
        "RPC test",
        Buffer::new(MockService::build().for_unit_tests::<_, _, BoxError>(), 1),
        Buffer::new(MockService::build().for_unit_tests::<_, _, BoxError>(), 1),
        Buffer::new(read_state.clone(), 1),
        MockService::build().for_unit_tests(),
        MockSyncStatus::default(),
        chain_tip,
        MockAddressBookPeers::default(),
        rx,
        None,
    );

    rpc.with_max_address_query_results(cap)
}

/// Returns a Mainnet RPC that reads from `read_state`.
fn rpc<Tip>(read_state: &MockReadState, chain_tip: Tip) -> impl RpcServer + Clone
where
    Tip: ChainTip + Clone + Send + Sync + 'static,
{
    rpc_with_cap(read_state, chain_tip, MAX_ADDRESS_QUERY_RESULTS)
}

/// Returns a chain tip at height 10, which `getaddresstxids` reads for its height range.
fn chain_tip_at_10() -> MockChainTip {
    let (chain_tip, tip_sender) = MockChainTip::new();
    tip_sender.send_best_tip_height(Height(10));
    chain_tip
}

/// Answers the read state's next request, which must be `request`, with `response`.
async fn answer(read_state: &mut MockReadState, request: ReadRequest, response: ReadResponse) {
    read_state.expect_request(request).await.respond(response);
}

/// The `max_entries` of each index read, when the request has no `maxEntries`.
fn one_over_the_cap() -> Option<usize> {
    Some(MAX_ADDRESS_QUERY_RESULTS + 1)
}

/// A mixed request returns the transparent outputs and the PQ coins in chain order. A PQ coin
/// has the canonical lookup string of its key, an empty script, and output index `n + j`.
#[tokio::test(flavor = "multi_thread")]
async fn getaddressutxos_merges_pq_coins_in_chain_order() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, NoChainTip);

    let key_a = lock(vector_commitment());
    let key_b = lock([0xb; 32]);

    let address_utxos = AddressUtxos::new(
        &Network::Mainnet,
        BTreeMap::from([(OutputLocation::from_usize(Height(7), 1, 0), t_output(5_000))]),
        BTreeMap::from([(TransactionLocation::from_usize(Height(7), 1), txid(2))]),
        tip(),
    );
    // The second PQ coin is PQ output 0 of a transaction with two legacy outputs.
    let pq_utxos = PqKeyUtxos::new(
        BTreeMap::from([
            (
                OutputLocation::from_usize(Height(5), 1, 0),
                pq_coin(key_a, 7_000),
            ),
            (
                OutputLocation::from_usize(Height(9), 3, 2),
                pq_coin(key_b, 11_000),
            ),
        ]),
        BTreeMap::from([
            (TransactionLocation::from_usize(Height(5), 1), txid(1)),
            (TransactionLocation::from_usize(Height(9), 3), txid(3)),
        ]),
        tip(),
    );

    // The addresses spell key A three ways: bare, in upper case, and with an expiry item.
    // The reply names each of its coins once, by the canonical string.
    assert_ne!(VECTOR_KEY_WITH_EXPIRY, lookup_string(&key_a));
    assert_eq!(
        pq_address::parse(VECTOR_KEY_WITH_EXPIRY, NetworkKind::Mainnet)
            .expect("the vector is a valid lookup string")
            .canonical(),
        lookup_string(&key_a),
    );
    let request = GetAddressUtxosRequest::new(
        vec![
            lookup_string(&key_b),
            t_address().to_string(),
            lookup_string(&key_a),
            lookup_string(&key_a).to_uppercase(),
            VECTOR_KEY_WITH_EXPIRY.to_string(),
        ],
        true,
    );
    let response = tokio::spawn(async move { rpc.get_address_utxos(request).await });
    answer(
        &mut read_state,
        ReadRequest::UtxosByAddresses {
            addresses: HashSet::from([t_address()]),
            height_range: Height(0)..=Height::MAX,
            max_entries: one_over_the_cap(),
        },
        ReadResponse::AddressUtxos(address_utxos),
    )
    .await;
    answer(
        &mut read_state,
        ReadRequest::UtxosByPqKeys {
            keys: HashSet::from([key_a, key_b]),
            height_range: Height(0)..=Height::MAX,
            max_entries: one_over_the_cap(),
        },
        ReadResponse::PqKeyUtxos(pq_utxos),
    )
    .await;

    let response = response.await.unwrap().expect("the addresses are valid");
    let empty_script = transparent::Script::new(&[]);
    assert_eq!(
        response,
        GetAddressUtxosResponse::UtxosAndChainInfo(GetAddressUtxosResponseObject::new(
            vec![
                Utxo::new(
                    UtxoAddress::Pq(lookup_string(&key_a)),
                    txid(1),
                    OutputIndex::from_index(0),
                    empty_script.clone(),
                    7_000,
                    Height(5),
                ),
                Utxo::new(
                    t_address().into(),
                    txid(2),
                    OutputIndex::from_index(0),
                    t_address().script(),
                    5_000,
                    Height(7),
                ),
                Utxo::new(
                    UtxoAddress::Pq(lookup_string(&key_b)),
                    txid(3),
                    OutputIndex::from_index(2),
                    empty_script,
                    11_000,
                    Height(9),
                ),
            ],
            tip().unwrap().1,
            Height(10),
        )),
    );
    insta::assert_json_snapshot!("get_address_utxos_with_pq_coins", response);
    read_state.expect_no_requests().await;
}

/// A `chainInfo` UTXO request with only lookup strings reads only the PQ index, and returns the
/// tip of its snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn getaddressutxos_chain_info_with_only_pq_keys_returns_the_pq_tip() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, NoChainTip);
    let key_a = lock([0xa; 32]);
    let (height, hash) = (Height(12), block::Hash([0x12; 32]));
    let pq_tip = Some((height, hash));

    let request = GetAddressUtxosRequest::new(vec![lookup_string(&key_a)], true);
    let response = tokio::spawn(async move { rpc.get_address_utxos(request).await });
    answer(
        &mut read_state,
        ReadRequest::UtxosByPqKeys {
            keys: HashSet::from([key_a]),
            height_range: Height(0)..=Height::MAX,
            max_entries: one_over_the_cap(),
        },
        ReadResponse::PqKeyUtxos(PqKeyUtxos::new(
            BTreeMap::from([(
                OutputLocation::from_usize(Height(5), 1, 0),
                pq_coin(key_a, 7_000),
            )]),
            BTreeMap::from([(TransactionLocation::from_usize(Height(5), 1), txid(1))]),
            pq_tip,
        )),
    )
    .await;

    assert_eq!(
        response.await.unwrap().expect("the lookup string is valid"),
        GetAddressUtxosResponse::UtxosAndChainInfo(GetAddressUtxosResponseObject::new(
            vec![Utxo::new(
                UtxoAddress::Pq(lookup_string(&key_a)),
                txid(1),
                OutputIndex::from_index(0),
                transparent::Script::new(&[]),
                7_000,
                Height(5),
            )],
            hash,
            height,
        )),
    );
    read_state.expect_no_requests().await;
}

/// A mixed request returns each transaction once, in chain order, within the height range.
#[tokio::test(flavor = "multi_thread")]
async fn getaddresstxids_merges_and_deduplicates_pq_transactions() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, chain_tip_at_10());
    let key_a = lock([0xa; 32]);

    let request = GetAddressTxIdsRequest::new(
        vec![t_address().to_string(), lookup_string(&key_a)],
        Some(2),
        Some(4),
    );
    let response = tokio::spawn(async move { rpc.get_address_tx_ids(request).await });
    // Transaction 2 spends a transparent coin into a PQ coin, so both answers hold it.
    answer(
        &mut read_state,
        ReadRequest::TransactionIdsByAddresses {
            addresses: HashSet::from([t_address()]),
            height_range: Height(2)..=Height(4),
            max_entries: one_over_the_cap(),
        },
        ReadResponse::AddressesTransactionIds {
            tx_ids: BTreeMap::from([
                (TransactionLocation::from_usize(Height(2), 1), txid(1)),
                (TransactionLocation::from_usize(Height(3), 1), txid(2)),
            ]),
            tip: tip(),
        },
    )
    .await;
    answer(
        &mut read_state,
        ReadRequest::TransactionIdsByPqKeys {
            keys: HashSet::from([key_a]),
            height_range: Height(2)..=Height(4),
            max_entries: one_over_the_cap(),
        },
        ReadResponse::PqKeysTransactionIds {
            tx_ids: BTreeMap::from([
                (TransactionLocation::from_usize(Height(2), 0), txid(0)),
                (TransactionLocation::from_usize(Height(3), 1), txid(2)),
                (TransactionLocation::from_usize(Height(4), 2), txid(3)),
            ]),
            tip: tip(),
        },
    )
    .await;

    let response = response.await.unwrap().expect("the addresses are valid");
    assert_eq!(
        response,
        GetAddressTxIdsResponse::TxIds(
            [txid(0), txid(1), txid(2), txid(3)]
                .map(|txid| txid.to_string())
                .to_vec()
        ),
    );
}

/// A `chainInfo` request with only lookup strings reads only the PQ index, and returns the tip
/// of its snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn getaddresstxids_chain_info_with_only_pq_keys_returns_the_pq_tip() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, chain_tip_at_10());
    let key_a = lock([0xa; 32]);

    let request =
        GetAddressTxIdsRequest::new(vec![lookup_string(&key_a)], None, None).with_chain_info(true);
    let response = tokio::spawn(async move { rpc.get_address_tx_ids(request).await });
    answer(
        &mut read_state,
        ReadRequest::TransactionIdsByPqKeys {
            keys: HashSet::from([key_a]),
            height_range: Height(0)..=Height::MAX,
            max_entries: one_over_the_cap(),
        },
        ReadResponse::PqKeysTransactionIds {
            tx_ids: BTreeMap::from([(TransactionLocation::from_usize(Height(4), 1), txid(4))]),
            tip: tip(),
        },
    )
    .await;

    let (height, hash) = tip().unwrap();
    assert_eq!(
        response.await.unwrap().expect("the lookup string is valid"),
        GetAddressTxIdsResponse::TxIdsAndChainInfo(GetAddressTxIdsResponseObject::new(
            vec![txid(4).to_string()],
            hash,
            height,
        )),
    );
    read_state.expect_no_requests().await;
}

/// A request with only lookup strings rechecks its height clamp against the tip of the PQ
/// snapshot. The chain tip was 10 when the request clamped its start of 11, and the snapshot
/// tip is 11, so the request reads again from height 11.
#[tokio::test(flavor = "multi_thread")]
async fn getaddresstxids_with_only_pq_keys_rechecks_the_clamp_at_the_snapshot_tip() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, chain_tip_at_10());
    let key_a = lock([0xa; 32]);
    let next_tip = Some((Height(11), block::Hash([0x11; 32])));
    let pq_request = |height_range| ReadRequest::TransactionIdsByPqKeys {
        keys: HashSet::from([key_a]),
        height_range,
        max_entries: one_over_the_cap(),
    };

    let request = GetAddressTxIdsRequest::new(vec![lookup_string(&key_a)], Some(11), Some(11));
    let response = tokio::spawn(async move { rpc.get_address_tx_ids(request).await });
    answer(
        &mut read_state,
        pq_request(Height(10)..=Height(10)),
        ReadResponse::PqKeysTransactionIds {
            tx_ids: BTreeMap::from([(TransactionLocation::from_usize(Height(10), 1), txid(10))]),
            tip: next_tip,
        },
    )
    .await;
    answer(
        &mut read_state,
        pq_request(Height(11)..=Height(11)),
        ReadResponse::PqKeysTransactionIds {
            tx_ids: BTreeMap::from([(TransactionLocation::from_usize(Height(11), 1), txid(11))]),
            tip: next_tip,
        },
    )
    .await;

    assert_eq!(
        response
            .await
            .unwrap()
            .expect("the read at the snapshot tip succeeds"),
        GetAddressTxIdsResponse::TxIds(vec![txid(11).to_string()]),
    );
    read_state.expect_no_requests().await;
}

/// A `chainInfo` request with both kinds returns the merged transaction IDs and the snapshot tip
/// that both answers agree on.
#[tokio::test(flavor = "multi_thread")]
async fn getaddresstxids_chain_info_with_both_kinds_returns_the_agreed_tip() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, chain_tip_at_10());
    let key_a = lock([0xa; 32]);
    let (height, hash) = (Height(11), block::Hash([0x11; 32]));
    let next_tip = Some((height, hash));
    let t_request = ReadRequest::TransactionIdsByAddresses {
        addresses: HashSet::from([t_address()]),
        height_range: Height(0)..=Height::MAX,
        max_entries: one_over_the_cap(),
    };
    let pq_request = ReadRequest::TransactionIdsByPqKeys {
        keys: HashSet::from([key_a]),
        height_range: Height(0)..=Height::MAX,
        max_entries: one_over_the_cap(),
    };

    let request = GetAddressTxIdsRequest::new(
        vec![t_address().to_string(), lookup_string(&key_a)],
        None,
        None,
    )
    .with_chain_info(true);
    let response = tokio::spawn(async move { rpc.get_address_tx_ids(request).await });

    // Block 11 is committed between the reads of the first attempt, so its answers have
    // different snapshot tips and are discarded.
    answer(
        &mut read_state,
        t_request.clone(),
        ReadResponse::AddressesTransactionIds {
            tx_ids: BTreeMap::from([(TransactionLocation::from_usize(Height(3), 1), txid(3))]),
            tip: tip(),
        },
    )
    .await;
    // Block 11 has a transaction that spends the transparent coin into a PQ coin.
    let shared = (TransactionLocation::from_usize(Height(11), 1), txid(11));
    let pq_answer = ReadResponse::PqKeysTransactionIds {
        tx_ids: BTreeMap::from([
            (TransactionLocation::from_usize(Height(4), 1), txid(4)),
            shared,
        ]),
        tip: next_tip,
    };
    answer(&mut read_state, pq_request.clone(), pq_answer.clone()).await;

    answer(
        &mut read_state,
        t_request,
        ReadResponse::AddressesTransactionIds {
            tx_ids: BTreeMap::from([
                (TransactionLocation::from_usize(Height(3), 1), txid(3)),
                shared,
            ]),
            tip: next_tip,
        },
    )
    .await;
    answer(&mut read_state, pq_request, pq_answer).await;

    assert_eq!(
        response
            .await
            .unwrap()
            .expect("the second attempt reads one chain"),
        GetAddressTxIdsResponse::TxIdsAndChainInfo(GetAddressTxIdsResponseObject::new(
            vec![
                txid(3).to_string(),
                txid(4).to_string(),
                txid(11).to_string()
            ],
            hash,
            height,
        )),
    );
    read_state.expect_no_requests().await;
}

/// A `chainInfo` balance request with only lookup strings reads only the PQ index, and returns
/// the tip of its snapshot.
#[tokio::test(flavor = "multi_thread")]
async fn getaddressbalance_chain_info_with_only_pq_keys_returns_the_pq_tip() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, NoChainTip);
    let key_a = lock([0xa; 32]);

    let request = GetAddressBalanceRequest::new_with_chain_info(vec![lookup_string(&key_a)], true);
    let response = tokio::spawn(async move { rpc.get_address_balance(request).await });
    answer(
        &mut read_state,
        ReadRequest::PqKeyBalance(HashSet::from([key_a])),
        pq_balance(2_000),
    )
    .await;

    let (height, hash) = tip().unwrap();
    assert_eq!(
        response.await.unwrap().expect("the lookup string is valid"),
        GetAddressBalanceResponse::new(2_000, 2_000).with_chain_info(hash, height),
    );
    read_state.expect_no_requests().await;
}

/// A `chainInfo` balance request with both kinds sums both balances and returns the snapshot
/// tip that both answers agree on.
#[tokio::test(flavor = "multi_thread")]
async fn getaddressbalance_chain_info_with_both_kinds_returns_the_agreed_tip() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, NoChainTip);
    let key_a = lock([0xa; 32]);
    let (height, hash) = (Height(11), block::Hash([0x11; 32]));
    let next_tip = Some((height, hash));
    let t_request = ReadRequest::AddressBalance(HashSet::from([t_address()]));
    let pq_request = ReadRequest::PqKeyBalance(HashSet::from([key_a]));

    let request = GetAddressBalanceRequest::new_with_chain_info(
        vec![t_address().to_string(), lookup_string(&key_a)],
        true,
    );
    let response = tokio::spawn(async move { rpc.get_address_balance(request).await });

    // Block 11 moves 1,000 from the transparent address to the PQ key between the reads of the
    // first attempt, so the first attempt counts it twice and is discarded.
    answer(&mut read_state, t_request.clone(), balance(1_000)).await;
    answer(
        &mut read_state,
        pq_request.clone(),
        at_tip(pq_balance(3_000), next_tip),
    )
    .await;

    answer(
        &mut read_state,
        t_request,
        ReadResponse::AddressBalance {
            balance: Amount::zero(),
            received: 1_000,
            tip: next_tip,
        },
    )
    .await;
    answer(
        &mut read_state,
        pq_request,
        at_tip(pq_balance(3_000), next_tip),
    )
    .await;

    assert_eq!(
        response
            .await
            .unwrap()
            .expect("the second attempt reads one chain"),
        GetAddressBalanceResponse::new(3_000, 4_000).with_chain_info(hash, height),
    );
    read_state.expect_no_requests().await;
}

/// A mixed request sums the balances and the received totals of both kinds.
#[tokio::test(flavor = "multi_thread")]
async fn getaddressbalance_sums_transparent_and_pq_balances() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, NoChainTip);
    let key_a = lock([0xa; 32]);

    let request =
        GetAddressBalanceRequest::new(vec![t_address().to_string(), lookup_string(&key_a)]);
    let response = tokio::spawn(async move { rpc.get_address_balance(request).await });
    answer(
        &mut read_state,
        ReadRequest::AddressBalance(HashSet::from([t_address()])),
        ReadResponse::AddressBalance {
            balance: Amount::try_from(1_000).unwrap(),
            received: 5_000,
            tip: tip(),
        },
    )
    .await;
    answer(
        &mut read_state,
        ReadRequest::PqKeyBalance(HashSet::from([key_a])),
        ReadResponse::PqKeyBalance {
            balance: Amount::try_from(2_000).unwrap(),
            received: 3_000,
            tip: tip(),
        },
    )
    .await;

    let response = response.await.unwrap().expect("the addresses are valid");
    assert_eq!(response, GetAddressBalanceResponse::new(3_000, 8_000));
}

/// A lookup string with a scheme that consensus rules do not define names a key that holds no
/// coins. The methods accept it, and a request that names only such strings gets zero or
/// nothing without a state read, unless it asks for `chainInfo`, which reads the transparent
/// index for the snapshot tip. Other addresses in the same request keep their answers. A
/// request that names no address still reads the transparent index, as before lookup strings
/// existed.
#[tokio::test(flavor = "multi_thread")]
async fn getaddressbalance_accepts_an_unknown_pq_scheme() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, chain_tip_at_10());
    let unknown = pq_address::encode(NetworkKind::Mainnet, 7, &[0xa; 32]);

    let response = rpc
        .get_address_balance(GetAddressBalanceRequest::new(vec![unknown.clone()]))
        .await
        .expect("an unknown scheme is a valid lookup string");
    assert_eq!(response, GetAddressBalanceResponse::new(0, 0));

    let response = rpc
        .get_address_tx_ids(GetAddressTxIdsRequest::new(
            vec![unknown.clone()],
            None,
            None,
        ))
        .await
        .expect("an unknown scheme is a valid lookup string");
    assert_eq!(response, GetAddressTxIdsResponse::TxIds(Vec::new()));

    let response = rpc
        .get_address_utxos(GetAddressUtxosRequest::new(vec![unknown.clone()], false))
        .await
        .expect("an unknown scheme is a valid lookup string");
    assert_eq!(response, GetAddressUtxosResponse::Utxos(Vec::new()));

    read_state.expect_no_requests().await;

    let (height, hash) = tip().unwrap();
    let (response, ()) = tokio::join!(
        rpc.get_address_balance(GetAddressBalanceRequest::new_with_chain_info(
            vec![unknown.clone()],
            true,
        )),
        answer(
            &mut read_state,
            ReadRequest::AddressBalance(HashSet::new()),
            balance(0),
        )
    );
    assert_eq!(
        response.expect("an unknown scheme is a valid lookup string"),
        GetAddressBalanceResponse::new(0, 0).with_chain_info(hash, height)
    );

    let (response, ()) = tokio::join!(
        rpc.get_address_tx_ids(
            GetAddressTxIdsRequest::new(vec![unknown.clone()], None, None).with_chain_info(true)
        ),
        answer(
            &mut read_state,
            ReadRequest::TransactionIdsByAddresses {
                addresses: HashSet::new(),
                height_range: Height(0)..=Height::MAX,
                max_entries: one_over_the_cap(),
            },
            ReadResponse::AddressesTransactionIds {
                tx_ids: BTreeMap::new(),
                tip: tip(),
            },
        )
    );
    assert_eq!(
        response.expect("an unknown scheme is a valid lookup string"),
        GetAddressTxIdsResponse::TxIdsAndChainInfo(GetAddressTxIdsResponseObject::new(
            Vec::new(),
            hash,
            height,
        ))
    );

    let (response, ()) = tokio::join!(
        rpc.get_address_utxos(GetAddressUtxosRequest::new(vec![unknown.clone()], true)),
        answer(
            &mut read_state,
            ReadRequest::UtxosByAddresses {
                addresses: HashSet::new(),
                height_range: Height(0)..=Height::MAX,
                max_entries: one_over_the_cap(),
            },
            ReadResponse::AddressUtxos(AddressUtxos::new(
                &Network::Mainnet,
                BTreeMap::new(),
                BTreeMap::new(),
                tip(),
            )),
        )
    );
    assert_eq!(
        response.expect("an unknown scheme is a valid lookup string"),
        GetAddressUtxosResponse::UtxosAndChainInfo(GetAddressUtxosResponseObject::new(
            Vec::new(),
            hash,
            height,
        ))
    );

    let request = GetAddressBalanceRequest::new(vec![unknown, t_address().to_string()]);
    let (response, ()) = tokio::join!(
        rpc.get_address_balance(request),
        answer(
            &mut read_state,
            ReadRequest::AddressBalance(HashSet::from([t_address()])),
            balance(1_000),
        )
    );
    assert_eq!(
        response.expect("the addresses are valid"),
        GetAddressBalanceResponse::new(1_000, 1_000)
    );

    let (response, ()) = tokio::join!(
        rpc.get_address_balance(GetAddressBalanceRequest::new(Vec::new())),
        answer(
            &mut read_state,
            ReadRequest::AddressBalance(HashSet::new()),
            balance(0),
        )
    );
    assert_eq!(
        response.expect("an empty request is valid"),
        GetAddressBalanceResponse::new(0, 0)
    );
}

/// A block committed between the transparent and the PQ read gives the answers different
/// snapshot tips, so the method reads both again, and the answer comes from one best chain.
#[tokio::test(flavor = "multi_thread")]
async fn address_methods_reread_when_the_best_chain_changes() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, NoChainTip);
    let key_a = lock([0xa; 32]);
    let next_tip = Some((Height(11), block::Hash([0x11; 32])));
    let t_request = ReadRequest::AddressBalance(HashSet::from([t_address()]));
    let pq_request = ReadRequest::PqKeyBalance(HashSet::from([key_a]));
    let addresses = vec![t_address().to_string(), lookup_string(&key_a)];

    let response = {
        let rpc = rpc.clone();
        let request = GetAddressBalanceRequest::new(addresses.clone());
        tokio::spawn(async move { rpc.get_address_balance(request).await })
    };

    // A block moves 1,000 from the transparent address to the PQ key between the reads of the
    // first attempt, so the first attempt counts it twice.
    answer(&mut read_state, t_request.clone(), balance(1_000)).await;
    answer(
        &mut read_state,
        pq_request.clone(),
        at_tip(pq_balance(3_000), next_tip),
    )
    .await;

    answer(
        &mut read_state,
        t_request.clone(),
        at_tip(balance(0), next_tip),
    )
    .await;
    answer(
        &mut read_state,
        pq_request.clone(),
        at_tip(pq_balance(3_000), next_tip),
    )
    .await;

    let response = response
        .await
        .unwrap()
        .expect("the second attempt reads one chain");
    assert_eq!(response, GetAddressBalanceResponse::new(3_000, 3_000));

    // A chain that changes during every attempt fails the call.
    let request = GetAddressBalanceRequest::new(addresses);
    let response = tokio::spawn(async move { rpc.get_address_balance(request).await });
    for height in 0..4 {
        let before = Some((Height(20 + height), block::Hash([0x20; 32])));
        let after = Some((Height(21 + height), block::Hash([0x21; 32])));
        answer(
            &mut read_state,
            t_request.clone(),
            at_tip(balance(0), before),
        )
        .await;
        answer(
            &mut read_state,
            pq_request.clone(),
            at_tip(pq_balance(0), after),
        )
        .await;
    }
    let error = response
        .await
        .unwrap()
        .expect_err("the best chain changed during every attempt");
    assert_eq!(error.code(), i32::from(LegacyCode::Misc));
    assert!(error.message().contains("best chain tip changed"));
    read_state.expect_no_requests().await;
}

/// Answers whose snapshot tips have the same height but different hashes come from different
/// chains, so each method reads both indexes again. This happens when the best chain switches
/// to a fork of the same height between the reads, or when a standalone `zebra-rpc` catches up
/// with a secondary copy of the state between them.
#[tokio::test(flavor = "multi_thread")]
async fn address_methods_reread_when_snapshot_tips_differ_at_the_same_height() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, chain_tip_at_10());
    let key_a = lock([0xa; 32]);
    let addresses = vec![t_address().to_string(), lookup_string(&key_a)];
    let (height, hash) = (Height(10), block::Hash([0xf0; 32]));
    let fork_tip = Some((height, hash));
    assert_eq!(height, tip().unwrap().0, "the tips have the same height");

    // getaddressbalance
    let response = {
        let rpc = rpc.clone();
        let request = GetAddressBalanceRequest::new_with_chain_info(addresses.clone(), true);
        tokio::spawn(async move { rpc.get_address_balance(request).await })
    };
    let t_request = ReadRequest::AddressBalance(HashSet::from([t_address()]));
    let pq_request = ReadRequest::PqKeyBalance(HashSet::from([key_a]));
    answer(&mut read_state, t_request.clone(), balance(1_000)).await;
    answer(
        &mut read_state,
        pq_request.clone(),
        at_tip(pq_balance(3_000), fork_tip),
    )
    .await;
    answer(&mut read_state, t_request, at_tip(balance(2_000), fork_tip)).await;
    answer(
        &mut read_state,
        pq_request,
        at_tip(pq_balance(3_000), fork_tip),
    )
    .await;
    assert_eq!(
        response
            .await
            .unwrap()
            .expect("the second attempt reads one chain"),
        GetAddressBalanceResponse::new(5_000, 5_000).with_chain_info(hash, height),
    );

    // getaddresstxids
    let response = {
        let rpc = rpc.clone();
        let request =
            GetAddressTxIdsRequest::new(addresses.clone(), None, None).with_chain_info(true);
        tokio::spawn(async move { rpc.get_address_tx_ids(request).await })
    };
    let t_request = ReadRequest::TransactionIdsByAddresses {
        addresses: HashSet::from([t_address()]),
        height_range: Height(0)..=Height::MAX,
        max_entries: one_over_the_cap(),
    };
    let pq_request = ReadRequest::TransactionIdsByPqKeys {
        keys: HashSet::from([key_a]),
        height_range: Height(0)..=Height::MAX,
        max_entries: one_over_the_cap(),
    };
    let t_tx_ids = |tx_id| ReadResponse::AddressesTransactionIds {
        tx_ids: BTreeMap::from([(TransactionLocation::from_usize(Height(10), 1), tx_id)]),
        tip: tip(),
    };
    let pq_tx_ids = ReadResponse::PqKeysTransactionIds {
        tx_ids: BTreeMap::from([(TransactionLocation::from_usize(Height(4), 1), txid(4))]),
        tip: fork_tip,
    };
    answer(&mut read_state, t_request.clone(), t_tx_ids(txid(10))).await;
    answer(&mut read_state, pq_request.clone(), pq_tx_ids.clone()).await;
    answer(
        &mut read_state,
        t_request,
        at_tip(t_tx_ids(txid(0xf)), fork_tip),
    )
    .await;
    answer(&mut read_state, pq_request, pq_tx_ids).await;
    assert_eq!(
        response
            .await
            .unwrap()
            .expect("the second attempt reads one chain"),
        GetAddressTxIdsResponse::TxIdsAndChainInfo(GetAddressTxIdsResponseObject::new(
            vec![txid(4).to_string(), txid(0xf).to_string()],
            hash,
            height,
        )),
    );

    // getaddressutxos
    let response = {
        let request = GetAddressUtxosRequest::new(addresses, true);
        tokio::spawn(async move { rpc.get_address_utxos(request).await })
    };
    let t_request = ReadRequest::UtxosByAddresses {
        addresses: HashSet::from([t_address()]),
        height_range: Height(0)..=Height::MAX,
        max_entries: one_over_the_cap(),
    };
    let pq_request = ReadRequest::UtxosByPqKeys {
        keys: HashSet::from([key_a]),
        height_range: Height(0)..=Height::MAX,
        max_entries: one_over_the_cap(),
    };
    let t_utxos = |snapshot_tip| {
        ReadResponse::AddressUtxos(AddressUtxos::new(
            &Network::Mainnet,
            BTreeMap::from([(
                OutputLocation::from_usize(Height(10), 1, 0),
                t_output(5_000),
            )]),
            BTreeMap::from([(TransactionLocation::from_usize(Height(10), 1), txid(0xf))]),
            snapshot_tip,
        ))
    };
    let pq_utxos =
        ReadResponse::PqKeyUtxos(PqKeyUtxos::new(BTreeMap::new(), BTreeMap::new(), fork_tip));
    answer(&mut read_state, t_request.clone(), t_utxos(tip())).await;
    answer(&mut read_state, pq_request.clone(), pq_utxos.clone()).await;
    answer(&mut read_state, t_request, t_utxos(fork_tip)).await;
    answer(&mut read_state, pq_request, pq_utxos).await;
    assert_eq!(
        response
            .await
            .unwrap()
            .expect("the second attempt reads one chain"),
        GetAddressUtxosResponse::UtxosAndChainInfo(GetAddressUtxosResponseObject::new(
            vec![Utxo::new(
                t_address().into(),
                txid(0xf),
                OutputIndex::from_index(0),
                t_address().script(),
                5_000,
                Height(10),
            )],
            hash,
            height,
        )),
    );

    read_state.expect_no_requests().await;
}

/// A `tu` string that is not a lookup string for the node's network makes every method fail
/// with `InvalidAddressOrKey`, before it asks the state.
#[tokio::test(flavor = "multi_thread")]
async fn address_methods_refuse_invalid_pq_addresses() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, chain_tip_at_10());
    let key_a = lock([0xa; 32]);

    let mainnet = lookup_string(&key_a);
    let mut changed = mainnet.clone();
    changed.replace_range(
        mainnet.len() - 1..,
        if mainnet.ends_with('q') { "p" } else { "q" },
    );
    let bad_addresses = [
        lookup_string_on(NetworkKind::Testnet, &key_a),
        lookup_string_on(NetworkKind::Regtest, &key_a),
        changed,
        mainnet[..mainnet.len() - 10].to_string(),
        // A valid payment address with two receivers: one lookup string names one key.
        ORCHARD_AND_PQ.to_string(),
    ];

    for bad_address in bad_addresses {
        let addresses = vec![t_address().to_string(), bad_address.clone()];

        let errors = [
            rpc.get_address_balance(GetAddressBalanceRequest::new(addresses.clone()))
                .await
                .expect_err("the lookup string is invalid"),
            rpc.get_address_utxos(GetAddressUtxosRequest::new(addresses.clone(), false))
                .await
                .expect_err("the lookup string is invalid"),
            rpc.get_address_tx_ids(GetAddressTxIdsRequest::new(addresses, None, None))
                .await
                .expect_err("the lookup string is invalid"),
        ];
        for error in errors {
            assert_eq!(
                error.code(),
                i32::from(LegacyCode::InvalidAddressOrKey),
                "{bad_address}",
            );
            assert!(
                error.message().contains("invalid lookup string"),
                "{bad_address}: {error:?}"
            );
        }
    }

    read_state.expect_no_requests().await;
}

/// The methods return an error, never an empty list or a zero balance, when the state can't
/// answer.
#[tokio::test(flavor = "multi_thread")]
async fn address_methods_fail_closed_for_pq_addresses() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, chain_tip_at_10());
    let keys = HashSet::from([lock([0xa; 32])]);
    let addresses = vec![lookup_string(&lock([0xa; 32]))];
    const UNAVAILABLE: &str = "the PQ key index is unavailable";
    let assert_unavailable = |error: jsonrpsee_types::ErrorObjectOwned| {
        assert_eq!(error.code(), i32::from(LegacyCode::Misc));
        assert!(error.message().contains(UNAVAILABLE), "{error:?}");
    };

    // A balance or transaction ID request with only lookup strings reads only the PQ index.
    let balance = {
        let rpc = rpc.clone();
        let request = GetAddressBalanceRequest::new(addresses.clone());
        tokio::spawn(async move { rpc.get_address_balance(request).await })
    };
    read_state
        .expect_request(ReadRequest::PqKeyBalance(keys.clone()))
        .await
        .respond_error(UNAVAILABLE.into());
    assert_unavailable(
        balance
            .await
            .unwrap()
            .expect_err("the index is unavailable"),
    );

    let tx_ids = {
        let rpc = rpc.clone();
        let request = GetAddressTxIdsRequest::new(addresses.clone(), None, None);
        tokio::spawn(async move { rpc.get_address_tx_ids(request).await })
    };
    read_state
        .expect_request(ReadRequest::TransactionIdsByPqKeys {
            keys: keys.clone(),
            height_range: Height(0)..=Height::MAX,
            max_entries: one_over_the_cap(),
        })
        .await
        .respond_error(UNAVAILABLE.into());
    assert_unavailable(tx_ids.await.unwrap().expect_err("the index is unavailable"));

    // A UTXO request for chain info with only lookup strings also reads only the PQ index,
    // which returns the chain tip.
    let utxos = tokio::spawn(async move {
        rpc.get_address_utxos(GetAddressUtxosRequest::new(addresses, true))
            .await
    });
    read_state
        .expect_request(ReadRequest::UtxosByPqKeys {
            keys,
            height_range: Height(0)..=Height::MAX,
            max_entries: one_over_the_cap(),
        })
        .await
        .respond_error(UNAVAILABLE.into());
    assert_unavailable(utxos.await.unwrap().expect_err("the index is unavailable"));

    read_state.expect_no_requests().await;
}

/// The 10,000 address limit counts transparent addresses and lookup strings together, and
/// applies before any address is parsed.
#[test]
fn the_address_limit_counts_both_kinds() {
    let _init_guard = zebra_test::init();

    let lookup = lookup_string(&lock([0xa; 32]));
    let mixed = |count: usize| {
        let addresses = (0..count)
            .map(|i| {
                if i % 2 == 0 {
                    t_address().to_string()
                } else {
                    lookup.clone()
                }
            })
            .collect();
        GetAddressBalanceRequest::new(addresses).valid_addresses(NetworkKind::Mainnet)
    };

    let valid = mixed(MAX_REQUEST_ADDRESSES).expect("the request is at the limit");
    assert_eq!(valid.transparent, HashSet::from([t_address()]));
    assert_eq!(valid.pq, HashSet::from([lock([0xa; 32])]));

    let error = mixed(MAX_REQUEST_ADDRESSES + 1).expect_err("the request is over the limit");
    assert_eq!(error.code(), i32::from(LegacyCode::InvalidParameter));

    // An invalid lookup string over the limit gets the limit error, not a parse error.
    let invalid = vec![lookup[..lookup.len() - 1].to_string(); MAX_REQUEST_ADDRESSES + 1];
    let error = GetAddressBalanceRequest::new(invalid)
        .valid_addresses(NetworkKind::Mainnet)
        .expect_err("the request is over the limit");
    assert_eq!(error.code(), i32::from(LegacyCode::InvalidParameter));
}

/// `maxEntries` and the result cap count the outputs and transactions of both kinds together.
#[tokio::test(flavor = "multi_thread")]
async fn result_limits_count_both_kinds() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let cap = 3;
    let rpc = rpc_with_cap(&read_state, chain_tip_at_10(), cap);
    let key_a = lock([0xa; 32]);
    let addresses = vec![t_address().to_string(), lookup_string(&key_a)];
    let invalid_parameter = i32::from(LegacyCode::InvalidParameter);

    let t_utxos = || {
        ReadResponse::AddressUtxos(AddressUtxos::new(
            &Network::Mainnet,
            BTreeMap::from([
                (OutputLocation::from_usize(Height(3), 1, 0), t_output(1)),
                (OutputLocation::from_usize(Height(8), 1, 0), t_output(2)),
            ]),
            BTreeMap::from([
                (TransactionLocation::from_usize(Height(3), 1), txid(3)),
                (TransactionLocation::from_usize(Height(8), 1), txid(8)),
            ]),
            tip(),
        ))
    };
    let pq_utxos = || {
        ReadResponse::PqKeyUtxos(PqKeyUtxos::new(
            BTreeMap::from([
                (
                    OutputLocation::from_usize(Height(5), 1, 1),
                    pq_coin(key_a, 3),
                ),
                (
                    OutputLocation::from_usize(Height(9), 1, 0),
                    pq_coin(key_a, 4),
                ),
            ]),
            BTreeMap::from([
                (TransactionLocation::from_usize(Height(5), 1), txid(5)),
                (TransactionLocation::from_usize(Height(9), 1), txid(9)),
            ]),
            tip(),
        ))
    };
    let utxo_requests = |height_range: std::ops::RangeInclusive<Height>, max_entries| {
        [
            ReadRequest::UtxosByAddresses {
                addresses: HashSet::from([t_address()]),
                height_range: height_range.clone(),
                max_entries: Some(max_entries),
            },
            ReadRequest::UtxosByPqKeys {
                keys: HashSet::from([key_a]),
                height_range,
                max_entries: Some(max_entries),
            },
        ]
    };

    // `maxEntries` keeps the first outputs of both kinds in chain order.
    let response = {
        let rpc = rpc.clone();
        let request = GetAddressUtxosRequest::new(addresses.clone(), false).with_limits(2, 2);
        tokio::spawn(async move { rpc.get_address_utxos(request).await })
    };
    let [t_request, pq_request] = utxo_requests(Height(2)..=Height::MAX, 2);
    answer(&mut read_state, t_request, t_utxos()).await;
    answer(&mut read_state, pq_request, pq_utxos()).await;
    let GetAddressUtxosResponse::Utxos(utxos) = response.await.unwrap().expect("within the cap")
    else {
        panic!("the request has no chain info");
    };
    assert_eq!(
        utxos.iter().map(|utxo| utxo.height()).collect::<Vec<_>>(),
        [Height(3), Height(5)]
    );

    // Without `maxEntries`, two outputs of each kind are over the cap of 3.
    let response = {
        let rpc = rpc.clone();
        let request = GetAddressUtxosRequest::new(addresses.clone(), false);
        tokio::spawn(async move { rpc.get_address_utxos(request).await })
    };
    let [t_request, pq_request] = utxo_requests(Height(0)..=Height::MAX, cap + 1);
    answer(&mut read_state, t_request, t_utxos()).await;
    answer(&mut read_state, pq_request, pq_utxos()).await;
    assert_eq!(
        response.await.unwrap().unwrap_err().code(),
        invalid_parameter
    );

    // Two transactions of each kind are within the cap of 3 when one of them is in both
    // answers, and over it otherwise.
    for (shared, expected) in [(txid(2), Ok(3)), (txid(4), Err(invalid_parameter))] {
        let response = {
            let rpc = rpc.clone();
            let request = GetAddressTxIdsRequest::new(addresses.clone(), None, None);
            tokio::spawn(async move { rpc.get_address_tx_ids(request).await })
        };
        let shared_location = TransactionLocation::from_usize(Height(4), 1);
        answer(
            &mut read_state,
            ReadRequest::TransactionIdsByAddresses {
                addresses: HashSet::from([t_address()]),
                height_range: Height(0)..=Height::MAX,
                max_entries: Some(cap + 1),
            },
            ReadResponse::AddressesTransactionIds {
                tx_ids: BTreeMap::from([
                    (TransactionLocation::from_usize(Height(2), 1), txid(1)),
                    (shared_location, txid(2)),
                ]),
                tip: tip(),
            },
        )
        .await;
        let pq_location = if shared == txid(2) {
            shared_location
        } else {
            TransactionLocation::from_usize(Height(4), 2)
        };
        answer(
            &mut read_state,
            ReadRequest::TransactionIdsByPqKeys {
                keys: HashSet::from([key_a]),
                height_range: Height(0)..=Height::MAX,
                max_entries: Some(cap + 1),
            },
            ReadResponse::PqKeysTransactionIds {
                tx_ids: BTreeMap::from([
                    (pq_location, shared),
                    (TransactionLocation::from_usize(Height(6), 1), txid(6)),
                ]),
                tip: tip(),
            },
        )
        .await;

        let response = response.await.unwrap();
        assert_eq!(
            response
                .map(|response| match response {
                    GetAddressTxIdsResponse::TxIds(tx_ids) => tx_ids.len(),
                    GetAddressTxIdsResponse::TxIdsAndChainInfo(_) => {
                        unreachable!("the request doesn't ask for chain info")
                    }
                })
                .map_err(|error| error.code()),
            expected
        );
    }

    read_state.expect_no_requests().await;
}

/// `gettxout` returns null for a PQ output, because the response has no field for a PQ lock.
#[tokio::test(flavor = "multi_thread")]
async fn gettxout_returns_null_for_a_pq_output() {
    let _init_guard = zebra_test::init();

    let mut read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, NoChainTip);

    // Output 0 is legacy, and output 1 is PQ output 0.
    let tx = Arc::new(Transaction::test_v7(
        vec![],
        vec![t_output(5_000)],
        vec![],
        vec![pq_coin(lock([0xa; 32]), 7_000)],
        LockTime::unlocked(),
        Height(0),
    ));
    let txid = tx.hash();
    let mined_tx = || {
        ReadResponse::Transaction(Some(MinedTx::new(
            tx.clone(),
            Height(5),
            6,
            Utc::now(),
            block::Hash([0x10; 32]),
        )))
    };

    let pq_output = {
        let rpc = rpc.clone();
        tokio::spawn(async move { rpc.get_tx_out(txid.encode_hex(), 1, Some(false)).await })
    };
    answer(&mut read_state, ReadRequest::Transaction(txid), mined_tx()).await;
    assert_eq!(
        pq_output.await.unwrap().expect("the request is valid").0,
        None
    );
    read_state.expect_no_requests().await;

    // The legacy output of the same transaction is unspent.
    let legacy_output =
        tokio::spawn(async move { rpc.get_tx_out(txid.encode_hex(), 0, Some(false)).await });
    answer(&mut read_state, ReadRequest::Transaction(txid), mined_tx()).await;
    answer(
        &mut read_state,
        ReadRequest::IsTransparentOutputSpent(transparent::OutPoint {
            hash: txid,
            index: 0,
        }),
        ReadResponse::IsTransparentOutputSpent(false),
    )
    .await;
    assert!(legacy_output
        .await
        .unwrap()
        .expect("the request is valid")
        .0
        .is_some());
}

/// `z_listunifiedreceivers` omits a PQ receiver, because a PQ commitment is not a transparent
/// address.
#[tokio::test(flavor = "multi_thread")]
async fn z_listunifiedreceivers_omits_pq_receivers() {
    let _init_guard = zebra_test::init();

    let read_state: MockReadState = MockService::build().for_unit_tests();
    let rpc = rpc(&read_state, NoChainTip);

    let response = rpc
        .z_list_unified_receivers(lookup_string(&lock([0xa; 32])))
        .await
        .expect("a lookup string is a valid Unified Address");
    assert_eq!(
        response,
        ZListUnifiedReceiversResponse::new(None, None, None, None)
    );
}
