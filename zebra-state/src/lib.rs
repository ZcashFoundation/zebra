//! State contextual verification and storage code for Zebra.
//!
//! # Correctness
//!
//! Await UTXO and block commit requests should be wrapped in a timeout, because:
//! - await UTXO requests wait for a block containing that UTXO, and
//! - contextual verification and state updates wait for all previous blocks.
//!
//! Otherwise, verification of out-of-order and invalid blocks can hang indefinitely.

#![doc(html_favicon_url = "https://zfnd.org/wp-content/uploads/2022/03/zebra-favicon-128.png")]
#![doc(html_logo_url = "https://zfnd.org/wp-content/uploads/2022/03/zebra-icon.png")]
#![doc(html_root_url = "https://docs.rs/zebra_state")]
// Remove if possible if MSRV is increased
#![allow(unknown_lints)]
#![allow(clippy::manual_is_multiple_of)]

#[macro_use]
extern crate tracing;

// TODO: only export the Config struct and a few other important methods
pub mod config;
// Most constants are exported by default
pub mod constants;
pub mod metrics;

// Allow use in external tests
#[cfg(any(test, feature = "proptest-impl"))]
pub mod arbitrary;

mod error;
#[cfg(any(test, feature = "proptest-impl"))]
pub mod mock;
mod request;
mod response;
mod service;

#[cfg(test)]
mod tests;

pub use config::{
    check_and_delete_old_databases, check_and_delete_old_state_databases,
    database_format_version_on_disk, state_database_format_version_on_disk, Config,
};
pub use constants::{
    state_database_format_version_in_code, MAX_BLOCK_REORG_HEIGHT, MAX_NON_FINALIZED_CHAIN_FORKS,
    MAX_NON_FINALIZED_CHAIN_FORKS_TEST_NETWORKS, MAX_NON_FINALIZED_INDEX_ENTRIES,
    MAX_NON_FINALIZED_INDEX_ENTRIES_TEST_NETWORKS, MAX_RAW_BLOCKS_BYTES, MAX_RAW_BLOCKS_RESULTS,
};
pub use error::{
    AwaitUtxoError, BlockReadError, BoxError, CloneError, CommitBlockError,
    CommitCheckpointVerifiedError, CommitSemanticallyVerifiedError, DuplicateNullifierError,
    PreciousError, StateInitError, ValidateContextError,
};
pub use request::{
    AwaitUtxoRequest, CheckpointVerifiedBlock, CommitSemanticallyVerifiedBlockRequest,
    HashOrHeight, MappedRequest, ReadRequest, Request, SemanticallyVerifiedBlock,
};

#[cfg(feature = "indexer")]
pub use request::Spend;

pub use response::{
    AnyTx, BlockCommitments, GetBlockTemplateChainInfo, KnownBlock, MinedTx,
    MiningCandidateChanges, MiningCandidateGuard, NonFinalizedBlocksListener, ReadResponse,
    Response,
};
pub use service::header_write::{
    CommitHeadersError, HeaderRejected, HeadersCommitted, RejectHeaderError, MAX_COMMIT_HEADERS,
    MAX_HEADER_LOOKAHEAD, MAX_QUEUED_HEADER_WRITES, MAX_REJECTED_HEADERS,
};
pub use service::{
    chain_tip::{ChainTipBlock, ChainTipChange, ChainTipSender, LatestChainTip, TipAction},
    check,
    finalized_state::FinalizedState,
    init, init_read_only,
    non_finalized_state::NonFinalizedState,
    read::{AddressUtxos, PqKeyUtxos},
    spawn_init_read_only,
    watch_receiver::WatchReceiver,
    OutputLocation, ReadState, State, TransactionIndex, TransactionLocation,
};

// Allow use in the scanner and external tests
#[cfg(any(test, feature = "proptest-impl"))]
pub use service::finalized_state::{ReadDisk, TypedColumnFamily, WriteTypedBatch};

// Allow external tests to write prepared blocks directly to a database
#[cfg(any(test, feature = "proptest-impl"))]
pub use request::{FinalizedBlock, Treestate};

pub use service::{
    finalized_state::{DiskWriteBatch, FromDisk, IntoDisk, WriteDisk, ZebraDb},
    shielded_pool_freeze::FrozenShieldedPoolBlockError,
    ReadStateService,
};

// Allow use in external tests
#[cfg(any(test, feature = "proptest-impl"))]
pub use service::{
    arbitrary::{populated_state, populated_state_with_debug, CHAIN_TIP_UPDATE_WAIT_LIMIT},
    finalized_state::{RawBytes, KV, MAX_ON_DISK_HEIGHT},
    init_test, init_test_services,
};

#[cfg(any(test, feature = "proptest-impl"))]
pub use config::hidden::{
    write_database_format_version_to_disk, write_state_database_format_version_to_disk,
};

// Allow use only inside the crate in production
#[cfg(not(any(test, feature = "proptest-impl")))]
#[allow(unused_imports)]
pub(crate) use config::hidden::{
    write_database_format_version_to_disk, write_state_database_format_version_to_disk,
};

pub use request::ContextuallyVerifiedBlock;
