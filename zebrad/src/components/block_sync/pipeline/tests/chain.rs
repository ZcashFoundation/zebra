//! Made-up chains whose blocks have real, linked hashes.
//!
//! The pipeline never checks proof of work or transactions: binding happens
//! before it. So each block is the Mainnet genesis block with a changed parent
//! hash and nonce, which gives every block its own hash at no cost.

use std::sync::Arc;

use zebra_chain::{
    block::{self, Block, Height},
    serialization::ZcashDeserializeInto,
};

/// A chain from the genesis block up, with the hash of each block by height.
#[derive(Clone)]
pub(super) struct Chain {
    pub blocks: Vec<Arc<Block>>,
    pub hashes: Vec<block::Hash>,
}

thread_local! {
    /// One long chain, built once for each test thread.
    static LONG: Chain = Chain::new(400);
}

impl Chain {
    /// A chain of `len` blocks above the genesis block.
    pub fn new(len: u32) -> Chain {
        let genesis: Block = zebra_test::vectors::BLOCK_MAINNET_GENESIS_BYTES
            .zcash_deserialize_into()
            .expect("the genesis test vector is a valid block");
        let genesis = Arc::new(genesis);
        let mut chain = Chain {
            hashes: vec![genesis.hash()],
            blocks: vec![genesis],
        };
        chain.grow(len, 0);
        chain
    }

    /// The first `len` blocks above genesis of a chain shared by the tests of this thread.
    pub fn shared(len: u32) -> Chain {
        LONG.with(|long| {
            let keep = len as usize + 1;
            if keep <= long.blocks.len() {
                Chain {
                    blocks: long.blocks[..keep].to_vec(),
                    hashes: long.hashes[..keep].to_vec(),
                }
            } else {
                Chain::new(len)
            }
        })
    }

    /// The same chain below `at`, and a different branch of `len` blocks from `at` up.
    pub fn fork(&self, at: u32, len: u32, branch: u8) -> Chain {
        let mut chain = Chain {
            blocks: self.blocks[..at as usize].to_vec(),
            hashes: self.hashes[..at as usize].to_vec(),
        };
        chain.grow(len, branch);
        chain
    }

    /// Adds `len` blocks on top, marked with `branch` so that branches differ.
    fn grow(&mut self, len: u32, branch: u8) {
        let genesis = self.blocks[0].clone();
        for _ in 0..len {
            let height = self.blocks.len() as u32;
            let mut header = *genesis.header;
            header.previous_block_hash = *self.hashes.last().expect("a chain has a genesis block");
            let mut nonce = [0u8; 32];
            nonce[..4].copy_from_slice(&height.to_le_bytes());
            nonce[4] = branch;
            header.nonce = nonce.into();
            let block = Arc::new(Block {
                header: Arc::new(header),
                transactions: genesis.transactions.clone(),
            });
            self.hashes.push(block.hash());
            self.blocks.push(block);
        }
    }

    /// The hash at `height`.
    pub fn hash(&self, height: u32) -> block::Hash {
        self.hashes[height as usize]
    }

    /// The hashes from `first` to `last`, both included.
    pub fn hashes(&self, first: u32, last: u32) -> Vec<block::Hash> {
        if first > last {
            return Vec::new();
        }
        self.hashes[first as usize..=last as usize].to_vec()
    }

    /// The pairs of height and hash from `first` to `last`, as the state's best chain gives them.
    pub fn pairs(&self, first: u32, last: u32) -> Vec<(Height, block::Hash)> {
        (first..=last).map(|h| (Height(h), self.hash(h))).collect()
    }

    /// A new copy of the block at `height`, so that each delivery is its own body.
    pub fn body(&self, height: u32) -> Arc<Block> {
        Arc::new((*self.blocks[height as usize]).clone())
    }

    /// A body with the header, and so the hash, of the block at `height`, but other
    /// transactions: what a peer sends when it changes the authorizing data.
    pub fn tampered(&self, height: u32) -> Arc<Block> {
        Arc::new(Block {
            header: self.blocks[height as usize].header.clone(),
            transactions: Vec::new(),
        })
    }
}

/// Returns true if `block` is one that [`Chain::tampered`] made.
pub(super) fn is_tampered(block: &Block) -> bool {
    block.transactions.is_empty()
}
