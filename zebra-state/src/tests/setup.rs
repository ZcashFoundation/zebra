//! Initialization and arbitrary data generation functions for zebra-state.

use std::sync::Arc;

use proptest::prelude::*;

use zebra_chain::{
    block::{Block, Height},
    parameters::{
        Network::{self, *},
        NetworkUpgrade,
    },
    serialization::ZcashDeserializeInto,
    transaction::{LockTime, Transaction},
    transparent,
};

use crate::{
    service::{
        check, finalized_state::FinalizedState, non_finalized_state::NonFinalizedState, read,
    },
    CheckpointVerifiedBlock, Config,
};

/// Generate a chain that allows us to make tests for the legacy chain rules.
///
/// Arguments:
/// - `transaction_version_override`: See `LedgerState::height_strategy` for details.
/// - `transaction_has_valid_network_upgrade`: See `LedgerState::height_strategy` for details.
///   Note: `false` allows zero or more invalid network upgrades.
/// - `blocks_after_nu_activation`: The number of blocks the strategy will generate
///   after the provided `network_upgrade`.
/// - `network_upgrade` - The network upgrade that we are using to simulate from where the
///   legacy chain checks should start to apply.
///
/// Returns:
/// A generated arbitrary strategy for the provided arguments.
pub(crate) fn partial_nu5_chain_strategy(
    transaction_version_override: u32,
    transaction_has_valid_network_upgrade: bool,
    blocks_after_nu_activation: u32,
    // TODO: This argument can be removed and just use Nu5 after we have an activation height #1841
    network_upgrade: NetworkUpgrade,
) -> impl Strategy<
    Value = (
        Network,
        Height,
        zebra_chain::fmt::SummaryDebug<Vec<Arc<Block>>>,
    ),
> {
    (
        any::<Network>(),
        NetworkUpgrade::reduced_branch_id_strategy(),
    )
        .prop_flat_map(move |(network, random_nu)| {
            // TODO: update this to Nu5 after we have a height #1841
            let mut nu = network_upgrade;
            let nu_activation = nu.activation_height(&network).unwrap();
            let height = Height(nu_activation.0 + blocks_after_nu_activation);

            // The `network_upgrade_override` will not be enough as when it is `None`,
            // current network upgrade will be used (`NetworkUpgrade::Canopy`) which will be valid.
            if !transaction_has_valid_network_upgrade {
                nu = random_nu;
            }

            zebra_chain::block::LedgerState::height_strategy(
                height,
                Some(nu),
                Some(transaction_version_override),
                transaction_has_valid_network_upgrade,
            )
            .prop_flat_map(move |init| {
                Block::partial_chain_strategy(
                    init,
                    blocks_after_nu_activation as usize,
                    check::utxo::transparent_coinbase_spend,
                    false,
                )
            })
            .prop_map(move |partial_chain| {
                let network_clone = network.clone();
                (network_clone, nu_activation, partial_chain)
            })
        })
}

/// Return a new `StateService` containing the mainnet genesis block.
/// Also returns the finalized genesis block itself.
pub(crate) fn new_state_with_mainnet_genesis(
) -> (FinalizedState, NonFinalizedState, CheckpointVerifiedBlock) {
    let genesis = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
        .zcash_deserialize_into::<Arc<Block>>()
        .expect("block should deserialize");

    let config = Config::ephemeral();
    let network = Mainnet;

    let mut finalized_state = FinalizedState::new_with_debug(
        &config, &network,
        // The tests that use this setup function also commit invalid blocks to the state.
        true, false,
    )
    .expect("opening an ephemeral database should succeed");
    let non_finalized_state = NonFinalizedState::new(&network);

    assert_eq!(
        None,
        read::best_tip(&non_finalized_state, &finalized_state.db)
    );

    let genesis = CheckpointVerifiedBlock::from(genesis);
    finalized_state
        .commit_finalized_direct(genesis.clone().into(), None, "test")
        .expect("unexpected invalid genesis block test vector");

    assert_eq!(
        Some((Height(0), genesis.hash)),
        read::best_tip(&non_finalized_state, &finalized_state.db)
    );

    (finalized_state, non_finalized_state, genesis)
}

/// Return a `Transaction::V4` with the coinbase data from `coinbase`.
///
/// Used to convert a coinbase transaction to a version that the non-finalized state will accept.
pub(crate) fn transaction_v4_from_coinbase(coinbase: &Transaction) -> Transaction {
    assert!(
        !coinbase.has_sapling_shielded_data(),
        "conversion assumes sapling shielded data is None"
    );

    Transaction::test_v4(
        coinbase.inputs().to_vec(),
        coinbase.outputs().to_vec(),
        coinbase.lock_time().unwrap_or_else(LockTime::unlocked),
        // `Height(0)` means that the expiry height is ignored
        coinbase.expiry_height().unwrap_or(Height(0)),
    )
}

/// Returns a post-quantum (PQ) lock with format 0, the Bonsai scheme, and every commitment byte
/// set to `byte`.
pub(crate) fn pq_lock(byte: u8) -> transparent::PqLock {
    let mut lookup_key = [byte; transparent::PQ_LOOKUP_KEY_BYTES];
    lookup_key[..2].copy_from_slice(&[0, 1]);

    transparent::PqLock::from_lookup_key(&lookup_key).expect("format 0 with Bonsai is defined")
}

/// Returns a PQ output of `zatoshis` with the lock [`pq_lock`] makes from `byte`.
pub(crate) fn pq_output(zatoshis: i64, byte: u8) -> transparent::PqOutput {
    transparent::PqOutput::new(
        zatoshis.try_into().expect("test amounts are valid"),
        pq_lock(byte),
    )
}

/// Returns a PQ input that spends `outpoint`.
///
/// The state does not check input scripts, so the script is a placeholder.
pub(crate) fn pq_input(outpoint: transparent::OutPoint) -> transparent::PqInput {
    transparent::PqInput {
        outpoint,
        sequence: u32::MAX,
        unlock_script: transparent::Script::new(&[0x01]),
    }
}

/// Returns a legacy input that spends `outpoint`, with an empty script.
pub(crate) fn legacy_input(outpoint: transparent::OutPoint) -> transparent::Input {
    transparent::Input::PrevOut {
        outpoint,
        unlock_script: transparent::Script::new(&[]),
        sequence: u32::MAX,
    }
}

/// Returns a V7 transaction with legacy and PQ inputs and outputs, and no expiry height.
pub(crate) fn v7_transaction(
    inputs: Vec<transparent::Input>,
    outputs: Vec<transparent::Output>,
    pq_inputs: Vec<transparent::PqInput>,
    pq_outputs: Vec<transparent::PqOutput>,
) -> Transaction {
    Transaction::test_v7(
        inputs,
        outputs,
        pq_inputs,
        pq_outputs,
        LockTime::unlocked(),
        Height(0),
    )
}

/// Returns `block` with a Sapling output in its coinbase transaction, which becomes a V4
/// transaction.
///
/// The header of the block is unchanged, so the returned block has the hash of `block`, and the
/// blocks on top of `block` are also on top of it. Its header doesn't commit to its transactions,
/// which the state doesn't check.
pub(crate) fn with_sapling_coinbase_output(block: &Arc<Block>) -> Arc<Block> {
    use zebra_chain::{
        amount::{Amount, NegativeAllowed},
        transaction::arbitrary::v5_transactions,
    };

    // A Sapling output needs no anchor, and the state doesn't verify its proof.
    let fixture = v5_transactions(Mainnet.block_iter())
        .find(|tx| tx.sapling_outputs().next().is_some())
        .expect("the Mainnet test vectors have a V5 Sapling output");
    let fixture_bundle = fixture
        .sapling_bundle()
        .expect("the fixture has a Sapling bundle");
    let sapling_bundle = sapling_crypto::Bundle::from_parts(
        Vec::new(),
        fixture_bundle.shielded_outputs()[..1].to_vec(),
        Amount::<NegativeAllowed>::zero()
            .try_into()
            .expect("zero is a valid balance"),
        *fixture_bundle.authorization(),
    );

    let mut block = Block::clone(block);
    let coinbase = &block.transactions[0];
    let coinbase = Transaction::test_v4(
        coinbase.inputs(),
        coinbase.outputs(),
        LockTime::unlocked(),
        Height(0),
    )
    .with_sapling_bundle(sapling_bundle);
    block.transactions[0] = Arc::new(coinbase);

    Arc::new(block)
}
