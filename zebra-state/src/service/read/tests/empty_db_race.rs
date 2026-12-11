//! Tests that UTXO and transaction ID reads retry when an initially empty finalized database
//! commits blocks mid-query (`(None, Some(_))` tip race).

use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashSet},
    ops::RangeInclusive,
    sync::Arc,
};

use zebra_chain::{
    amount::{self, Amount, NegativeAllowed, NonNegative},
    block::{Block, Height},
    parameters::Network::Mainnet,
    serialization::ZcashDeserializeInto,
    transaction::{self, LockTime, Transaction},
    transparent::{self, Input, OutPoint, Output, Script},
};

use crate::{
    service::{
        finalized_state::{FinalizedState, ZebraDb},
        non_finalized_state::Chain,
        read::address::{
            tx_id::best_chain_tx_ids,
            utxo::{best_chain_utxos, ADDRESS_HEIGHTS_FULL_RANGE},
            IndexKeys,
        },
    },
    tests::FakeChainHelper,
    BoxError, CheckpointVerifiedBlock, Config, OutputLocation, TransactionLocation,
};

fn addr_a() -> transparent::Address {
    transparent::Address::from_pub_key_hash(Mainnet.kind(), [0x11; 20])
}

fn addr_b() -> transparent::Address {
    transparent::Address::from_pub_key_hash(Mainnet.kind(), [0x22; 20])
}

/// Builds genesis and a height-1 block with two transactions: a coinbase creating two outputs to
/// [`addr_a`] (keeping output 0 unspent) and a second transaction spending coinbase output 1 to
/// pay [`addr_b`].
fn genesis_and_height_1() -> (Arc<Block>, Arc<Block>) {
    let genesis = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
        .zcash_deserialize_into::<Arc<Block>>()
        .expect("genesis block deserializes");

    let mut height1 = Block::clone(&genesis.make_fake_child());
    let coinbase = Transaction::clone(&height1.transactions[0]).with_transparent_outputs(vec![
        Output::new(
            Amount::try_from(10).expect("valid amount"),
            addr_a().script(),
        ),
        Output::new(
            Amount::try_from(7).expect("valid amount"),
            addr_a().script(),
        ),
    ]);
    let tx1 = Transaction::test_v1(
        vec![Input::PrevOut {
            outpoint: OutPoint {
                hash: coinbase.hash(),
                index: 1,
            },
            unlock_script: Script::new(&[]),
            sequence: 0xffff_ffff,
        }],
        vec![Output::new(
            Amount::try_from(7).expect("valid amount"),
            addr_b().script(),
        )],
        LockTime::unlocked(),
    );
    height1.transactions = vec![Arc::new(coinbase), Arc::new(tx1)];

    (genesis, Arc::new(height1))
}

/// An [`IndexKeys`] wrapper over two addresses that commits `pending_blocks` into the initially
/// empty `FinalizedState` partway through the first finalized query, reproducing the
/// `(None, Some(_))` finalized tip race deterministically.
struct EmptyToPopulatedRace {
    first: HashSet<transparent::Address>,
    second: HashSet<transparent::Address>,
    both: HashSet<transparent::Address>,
    pending_commit: RefCell<Option<(FinalizedState, Vec<Arc<Block>>)>>,
}

impl EmptyToPopulatedRace {
    fn new(state: FinalizedState, blocks: Vec<Arc<Block>>) -> Self {
        let a = addr_a();
        let b = addr_b();
        Self {
            first: HashSet::from([a]),
            second: HashSet::from([b]),
            both: HashSet::from([a, b]),
            pending_commit: RefCell::new(Some((state, blocks))),
        }
    }

    fn commit_pending_blocks(&self) -> bool {
        let Some((mut state, blocks)) = self.pending_commit.borrow_mut().take() else {
            return false;
        };
        for block in blocks {
            state
                .commit_finalized_direct(
                    CheckpointVerifiedBlock::from(block).into(),
                    None,
                    "empty_db_race",
                )
                .expect("block commits to finalized state");
        }
        true
    }

    fn scan_with_mid_query_commit<K, V, E>(
        &self,
        mut query: impl FnMut(&HashSet<transparent::Address>) -> Result<BTreeMap<K, V>, E>,
    ) -> Result<BTreeMap<K, V>, E>
    where
        K: Ord,
    {
        if self.pending_commit.borrow().is_none() {
            return query(&self.both);
        }

        // Scan `first` before committing, then commit `genesis` + `height1`, then scan `second`.
        let mut entries = query(&self.first)?;
        let committed = self.commit_pending_blocks();
        assert!(committed, "pending blocks were checked above");
        entries.extend(query(&self.second)?);
        Ok(entries)
    }
}

impl IndexKeys for EmptyToPopulatedRace {
    type Output = transparent::Output;

    fn key_count(&self) -> usize {
        self.both.key_count()
    }

    fn finalized_balance(&self, db: &ZebraDb) -> amount::Result<(Amount<NonNegative>, u64)> {
        self.both.finalized_balance(db)
    }

    fn chain_balance_change(
        &self,
        chain: &Chain,
        min_height: Height,
    ) -> (Amount<NegativeAllowed>, u64) {
        self.both.chain_balance_change(chain, min_height)
    }

    fn finalized_utxos(
        &self,
        db: &ZebraDb,
        query_height_range: RangeInclusive<Height>,
        limit: Option<usize>,
    ) -> BTreeMap<OutputLocation, Self::Output> {
        let Ok(utxos) = self.scan_with_mid_query_commit(|addrs| {
            Ok::<_, std::convert::Infallible>(addrs.finalized_utxos(
                db,
                query_height_range.clone(),
                limit,
            ))
        });
        utxos
    }

    fn chain_utxo_changes(
        &self,
        chain: &Chain,
        query_height_range: &RangeInclusive<Height>,
        max_entries: Option<usize>,
    ) -> (
        BTreeMap<OutputLocation, Self::Output>,
        BTreeSet<OutputLocation>,
    ) {
        self.both
            .chain_utxo_changes(chain, query_height_range, max_entries)
    }

    fn chain_spent_utxo_count(&self, chain: &Chain) -> usize {
        self.both.chain_spent_utxo_count(chain)
    }

    fn finalized_tx_ids(
        &self,
        db: &ZebraDb,
        query_height_range: RangeInclusive<Height>,
        limit: Option<usize>,
    ) -> Result<BTreeMap<TransactionLocation, transaction::Hash>, BoxError> {
        self.scan_with_mid_query_commit(|addrs| {
            addrs.finalized_tx_ids(db, query_height_range.clone(), limit)
        })
    }

    fn chain_tx_ids(
        &self,
        chain: &Chain,
        query_height_range: RangeInclusive<Height>,
        max_entries: Option<usize>,
    ) -> BTreeMap<TransactionLocation, transaction::Hash> {
        self.both
            .chain_tx_ids(chain, query_height_range, max_entries)
    }
}

/// Opens an empty ephemeral finalized database, runs `query` against [`EmptyToPopulatedRace`]
/// while committing genesis and height 1 mid-scan on the first attempt, asserts that `query`
/// retried once (`attempts == 2`), and returns `(height1, output)`.
fn run_with_empty_db_commit_race<T>(
    query: impl FnOnce(&ZebraDb, &EmptyToPopulatedRace, &dyn Fn() -> Option<Arc<Chain>>) -> T,
) -> (Arc<Block>, T) {
    let _init_guard = zebra_test::init();
    let (genesis, height1) = genesis_and_height_1();

    let state = FinalizedState::new_with_debug(&Config::ephemeral(), &Mainnet, true, false)
        .expect("ephemeral finalized state opens");
    let db = state.db.clone();
    assert_eq!(db.tip(), None);

    let keys = EmptyToPopulatedRace::new(state, vec![genesis, Arc::clone(&height1)]);
    let attempts = Cell::new(0);
    let latest_chain = || {
        attempts.set(attempts.get() + 1);
        None::<Arc<Chain>>
    };

    let output = query(&db, &keys, &latest_chain);
    assert_eq!(
        attempts.get(),
        2,
        "must retry after empty-to-non-empty tip race"
    );

    (height1, output)
}

/// If the finalized database starts empty (`start_finalized_tip == None`) and commits its initial
/// blocks mid-scan (`end_finalized_tip == Some(_)`), `best_chain_utxos` must retry instead of
/// treating the state as empty and returning torn UTXOs with `last_height_and_hash == None`.
#[test]
fn utxo_read_retries_when_empty_finalized_db_commits_mid_scan() {
    let (height1, (utxos, tx_ids, last_height_and_hash)) =
        run_with_empty_db_commit_race(|db, keys, latest_chain| {
            best_chain_utxos(latest_chain, db, keys, ADDRESS_HEIGHTS_FULL_RANGE, None)
                .expect("UTXO query retries and succeeds after initial blocks commit")
        });

    assert_eq!(
        utxos.len(),
        2,
        "retried UTXO read must include both addr_a and addr_b outputs rather than torn partial results",
    );
    assert_eq!(
        last_height_and_hash,
        Some((Height(1), height1.hash())),
        "retried UTXO read must report the committed finalized tip",
    );
    assert_eq!(tx_ids.len(), 2);
}

/// If the finalized database starts empty (`start_finalized_tip == None`) and commits its initial
/// blocks mid-scan (`end_finalized_tip == Some(_)`), `best_chain_tx_ids` must retry instead of
/// treating the state as empty and returning a torn subset of transaction IDs.
#[test]
fn tx_id_read_retries_when_empty_finalized_db_commits_mid_scan() {
    let (height1, tx_ids) = run_with_empty_db_commit_race(|db, keys, latest_chain| {
        best_chain_tx_ids(latest_chain, db, keys, ADDRESS_HEIGHTS_FULL_RANGE, None)
            .expect("tx ID query retries and succeeds after initial blocks commit")
    });
    let expected_tx_ids: Vec<_> = height1.transactions.iter().map(|tx| tx.hash()).collect();

    assert_eq!(
        tx_ids.into_values().collect::<Vec<_>>(),
        expected_tx_ids,
        "retried tx ID read must include both addr_a and addr_b transactions",
    );
}
