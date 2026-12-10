//! Sapling note commitment tree tests.

use zebra_test::vectors::{MAINNET_BLOCKS, SAPLING_TREESTATE_MAINNET_419201_STRING};

use crate::{block::Block, sapling::tree::NoteCommitmentTree, serialization::ZcashDeserializeInto};

/// The tree after the first two Sapling blocks serializes to the `finalState` that zcashd's
/// `z_gettreestate` returns, which `lightwalletd` serves to wallets.
#[test]
fn rpc_bytes_match_zcashd_treestate() {
    let _init_guard = zebra_test::init();

    let mut tree = NoteCommitmentTree::default();
    for height in [419_200, 419_201] {
        let block: Block = MAINNET_BLOCKS[&height]
            .zcash_deserialize_into()
            .expect("test vector is a valid block");
        for commitment in block.sapling_note_commitments() {
            tree.append(commitment)
                .expect("two blocks of commitments fit in the tree");
        }
    }

    assert_eq!(
        hex::encode(tree.to_rpc_bytes()),
        SAPLING_TREESTATE_MAINNET_419201_STRING.trim(),
    );
}
