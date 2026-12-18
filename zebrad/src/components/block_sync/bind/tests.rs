//! Tests of the match between a body and its header.

use zebra_chain::{
    block::{Block, Height},
    serialization::ZcashDeserializeInto,
};

use super::{bind, BindError};

fn block(bytes: &[u8]) -> Block {
    bytes
        .zcash_deserialize_into()
        .expect("test blocks deserialize")
}

#[test]
fn real_blocks_match_their_headers() {
    let _init_guard = zebra_test::init();

    for (height, bytes) in zebra_test::vectors::MAINNET_BLOCKS
        .iter()
        .chain(zebra_test::vectors::TESTNET_BLOCKS.iter())
    {
        let block = block(bytes);
        bind(&block, block.hash(), Height(*height))
            .unwrap_or_else(|error| panic!("block {height} matches its header: {error}"));
    }
}

#[test]
fn another_block_does_not_match() {
    let _init_guard = zebra_test::init();

    let first = block(&zebra_test::vectors::BLOCK_MAINNET_1_BYTES);
    let second = block(&zebra_test::vectors::BLOCK_MAINNET_2_BYTES);

    assert!(matches!(
        bind(&second, first.hash(), Height(1)),
        Err(BindError::Hash { .. })
    ));
}

#[test]
fn other_transactions_do_not_match() {
    let _init_guard = zebra_test::init();

    let real = block(&zebra_test::vectors::BLOCK_MAINNET_1_BYTES);
    let other = block(&zebra_test::vectors::BLOCK_MAINNET_2_BYTES);

    for transactions in [Vec::new(), other.transactions] {
        let forged = Block {
            header: real.header.clone(),
            transactions,
        };
        assert!(matches!(
            bind(&forged, real.hash(), Height(1)),
            Err(BindError::Body(_))
        ));
    }
}

/// A repeated last transaction can leave the Merkle root as it is (CVE-2012-2459).
#[test]
fn repeated_transactions_do_not_match() {
    let _init_guard = zebra_test::init();

    let (height, mut forged) = zebra_test::vectors::MAINNET_BLOCKS
        .iter()
        .map(|(height, bytes)| (*height, block(bytes)))
        .find(|(_, block)| block.transactions.len() > 1 && block.transactions.len() % 2 == 1)
        .expect("a test block has an odd number of transactions");
    let hash = forged.hash();
    let last = forged.transactions.last().expect("not empty").clone();
    forged.transactions.push(last);

    assert!(matches!(
        bind(&forged, hash, Height(height)),
        Err(BindError::RepeatedTransaction)
    ));
}

#[test]
fn a_header_at_another_height_does_not_match() {
    let _init_guard = zebra_test::init();

    let block = block(&zebra_test::vectors::BLOCK_MAINNET_1_BYTES);

    assert!(matches!(
        bind(&block, block.hash(), Height(2)),
        Err(BindError::Height {
            expected: Height(2),
            actual: Some(Height(1)),
        })
    ));
}
