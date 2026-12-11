//! A populated Regtest database for tests that run `zebrad` against existing chain data.
//!
//! Blocks are committed directly to an empty database without consensus verification.
//! The generated spends and shielded rows are synthetic, not a valid chain history.

use std::{collections::VecDeque, fs, path::PathBuf};

use zebra_chain::{
    amount::{Amount, NonNegative},
    block::{self, Height},
    orchard,
    parameters::{Network, NetworkKind, NetworkUpgrade},
    sapling,
    serialization::ZcashDeserialize,
    subtree::NoteCommitmentSubtree,
    transaction::{LockTime, Transaction},
    transparent,
};

use crate::{
    service::finalized_state::{FinalizedState, MAX_ON_DISK_HEIGHT},
    state_database_format_version_in_code, BoxError, Config, DiskWriteBatch,
};

mod blocks;
use blocks::{child, commit};

const COINBASE_MATURITY: u32 = 100;
const SPEND_INTERVAL: u32 = 7;
const COINBASE_VALUE: u64 = 1_000;
const SAPLING_SUBTREE_HEIGHT: u32 = 8;
const ORCHARD_SUBTREE_HEIGHT: u32 = 20;
const SHIELDED_TREE_HEIGHT: u32 = 30;

/// Builds a populated Regtest database and returns the finalized tip hash.
///
/// The chain has transparent spends, a Sapling and an Orchard subtree, and non-empty
/// Sapling and Orchard trees at the tip. The cache directory must not exist. Activate NU5 and NU6.3 from height 1
/// and open the result with the same Regtest parameters.
pub fn build(
    cache_dir: PathBuf,
    network: &Network,
    height: Height,
) -> Result<block::Hash, BoxError> {
    check_parameters(network, height)?;
    let mut state = open_state(cache_dir, network)?;

    let mut parent = block::genesis::regtest_genesis_block();
    commit(&mut state, parent.clone())?;
    let mut mature_candidates = VecDeque::new();

    for block_height in 1..=height.0 {
        let address = transparent::Address::from_pub_key_hash(
            NetworkKind::Regtest,
            [u8::try_from(block_height % 10 + 1)?; 20],
        );
        let block_height = Height(block_height);
        let coinbase = transparent::Output {
            value: zats(COINBASE_VALUE + u64::from(block_height.0))?,
            lock_script: address.script(),
        };
        let mut transactions = Vec::new();
        if block_height.0 % SPEND_INTERVAL == 0
            && mature_candidates
                .front()
                .is_some_and(|(created, _)| block_height.0 - created >= COINBASE_MATURITY)
        {
            let mature = mature_candidates
                .pop_front()
                .expect("the first coinbase is mature");
            transactions.push(spend(network, block_height, mature, &address)?);
        }
        if block_height == height {
            transactions.push(shielded(network, block_height));
        }
        let block = child(&state, &parent, vec![coinbase], transactions);
        mature_candidates.push_back((
            block_height.0,
            transparent::OutPoint {
                hash: block.transactions[0].hash(),
                index: 0,
            },
        ));
        commit(&mut state, block.clone())?;
        populate_shielded_rows(&state, block_height)?;
        parent = block;
    }

    Ok(parent.hash())
}

/// Rejects a network or height that the fixture cannot build or `zebrad` cannot open.
fn check_parameters(network: &Network, height: Height) -> Result<(), BoxError> {
    // `zebrad` refuses to open a database whose tip is above half the on-disk maximum.
    let max_height = Height(MAX_ON_DISK_HEIGHT.0 / 2);
    if !(Height(COINBASE_MATURITY + SPEND_INTERVAL)..=max_height).contains(&height) {
        return Err(format!(
            "mock height must be between {} and {}",
            COINBASE_MATURITY + SPEND_INTERVAL,
            max_height.0
        )
        .into());
    }
    if !network.is_regtest()
        || [NetworkUpgrade::Nu5, NetworkUpgrade::Nu6_3]
            .into_iter()
            .any(|upgrade| upgrade.activation_height(network) != Some(Height(1)))
    {
        return Err("mock state requires Regtest with NU5 and NU6.3 active at height 1".into());
    }
    Ok(())
}

/// Creates an empty database in the new directory `cache_dir`.
fn open_state(cache_dir: PathBuf, network: &Network) -> Result<FinalizedState, BoxError> {
    fs::create_dir(&cache_dir)?;
    let config = Config {
        cache_dir,
        ..Config::default()
    };
    let state = FinalizedState::new_with_debug(&config, network, true, false)?;
    // The builder skips background format upgrades and writes the current version itself.
    state
        .db
        .update_format_version_on_disk(&state_database_format_version_in_code())?;
    state.db.mark_finished_format_upgrades();
    Ok(state)
}

/// Spends a mature coinbase output, given as its creation height and outpoint, back to
/// `address`, burning one zatoshi.
fn spend(
    network: &Network,
    height: Height,
    (created, outpoint): (u32, transparent::OutPoint),
    address: &transparent::Address,
) -> Result<Transaction, BoxError> {
    Ok(Transaction::test_v5(
        NetworkUpgrade::current(network, height),
        vec![transparent::Input::PrevOut {
            outpoint,
            unlock_script: transparent::Script::new(&[]),
            sequence: u32::MAX,
        }],
        vec![
            transparent::Output {
                value: zats(COINBASE_VALUE + u64::from(created) - 1)?,
                lock_script: address.script(),
            },
            transparent::Output {
                value: zats(1)?,
                lock_script: transparent::Script::new(&[]),
            },
        ],
        LockTime::unlocked(),
        height,
    ))
}

/// Builds a transaction with an Orchard bundle.
///
/// The bundle has a dummy proof and exists only as local fixture data.
fn shielded(network: &Network, height: Height) -> Transaction {
    let tx = Transaction::test_v5(
        NetworkUpgrade::current(network, height),
        Vec::new(),
        Vec::new(),
        LockTime::unlocked(),
        height,
    );
    zebra_chain::transaction::arbitrary::shielded::insert_fake_orchard_shielded_data(tx)
}

fn zats(value: u64) -> Result<Amount<NonNegative>, BoxError> {
    Amount::try_from(value).map_err(Into::into)
}

/// Writes fixture note commitment trees, and a completed Sapling and Orchard subtree, without
/// committing the 2^16 notes a real subtree needs.
fn populate_shielded_rows(state: &FinalizedState, height: Height) -> Result<(), BoxError> {
    let db = &state.db;
    let mut batch = DiskWriteBatch::new();
    match height.0 {
        SAPLING_SUBTREE_HEIGHT => {
            let tree = sapling_tree_at((1 << 16) - 1);
            let (index, root) = tree
                .completed_subtree_index_and_root()
                .expect("the mock Sapling frontier completes the first subtree");
            batch.create_sapling_tree(db, &height, &tree);
            batch.insert_sapling_subtree(db, &NoteCommitmentSubtree::new(index, height, root));
        }
        ORCHARD_SUBTREE_HEIGHT => {
            let root = orchard::tree::Node::try_from([9; 32])?;
            batch.create_orchard_tree(db, &height, &orchard_tree(&[9]));
            batch.insert_orchard_subtree(db, &NoteCommitmentSubtree::new(0, height, root));
        }
        SHIELDED_TREE_HEIGHT => {
            batch.create_sapling_tree(db, &height, &sapling_tree_at((1 << 16) + 100));
            batch.create_orchard_tree(db, &height, &orchard_tree(&[1, 2]));
        }
        _ => return Ok(()),
    }
    db.write_batch(batch)?;
    Ok(())
}

/// Constructs a small Sapling frontier at a chosen position without filling the tree.
fn sapling_tree_at(position: u64) -> sapling::tree::NoteCommitmentTree {
    use sapling::tree::legacy::{
        LegacyFrontier, LegacyLeaf, LegacyNonEmptyFrontier, LegacyNoteCommitmentTree,
        LegacyPosition, Node,
    };

    let node = |seed: u8| {
        let mut bytes = [0; 32];
        bytes[0] = seed;
        Node(
            Option::from(sapling_crypto::Node::from_bytes(bytes))
                .expect("small fixture values are valid Sapling nodes"),
        )
    };
    // A right leaf holds the first ommer; the remaining set bits count the rest.
    let ommers = position.count_ones() - u32::from(position % 2 == 1);
    let leaf = if position % 2 == 1 {
        LegacyLeaf::Right(node(3), node(4))
    } else {
        LegacyLeaf::Left(node(3))
    };
    let mut legacy = LegacyNoteCommitmentTree::from(sapling::tree::NoteCommitmentTree::default());
    legacy.inner = LegacyFrontier {
        frontier: Some(LegacyNonEmptyFrontier {
            position: LegacyPosition(
                usize::try_from(position).expect("the mock tree position fits in usize"),
            ),
            leaf,
            ommers: (0..ommers)
                .map(|ommer| node(10 + u8::try_from(ommer).expect("there are at most 64 bits")))
                .collect(),
        }),
    };
    legacy.into()
}

fn orchard_tree(seeds: &[u8]) -> orchard::tree::NoteCommitmentTree {
    let mut tree = orchard::tree::NoteCommitmentTree::default();
    for &seed in seeds {
        let mut bytes = [0; 32];
        bytes[0] = seed;
        let update = orchard::tree::NoteCommitmentUpdate::zcash_deserialize(&bytes[..])
            .expect("small fixture values are canonical Orchard commitments");
        tree.append(update)
            .expect("the mock Orchard tree starts empty");
    }
    tree
}

#[cfg(test)]
mod tests {
    use zebra_chain::parameters::testnet::ConfiguredActivationHeights;

    use super::*;

    /// `zebrad` can't reopen a database above half the on-disk maximum, so the builder rejects
    /// those heights before it creates anything.
    #[test]
    fn rejects_heights_zebrad_cannot_reopen() {
        let _init_guard = zebra_test::init();

        let network = Network::new_regtest(
            ConfiguredActivationHeights {
                nu5: Some(1),
                nu6_3: Some(1),
                ..Default::default()
            }
            .into(),
        );
        let dir = tempfile::tempdir().expect("a temporary directory can be created");
        let cache_dir = dir.path().join("state");

        let result = build(
            cache_dir.clone(),
            &network,
            Height(MAX_ON_DISK_HEIGHT.0 / 2 + 1),
        );

        assert!(result.is_err());
        assert!(!cache_dir.exists());
    }
}
