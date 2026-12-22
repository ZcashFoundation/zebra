//! Zebra supported RPC methods.
//!
//! Based on the [`zcashd` RPC methods](https://zcash.github.io/rpc/)
//! as used by `lightwalletd.`
//!
//! Some parts of the `zcashd` RPC documentation are outdated.
//! So this implementation follows the `zcashd` server and `lightwalletd` client implementations.
//!
//! # Developing this module
//!
//! If RPCs are added or changed, ensure the following:
//!
//! - Request types can be instantiated from dependent crates, and
//!   response types are fully-readable (up to each leaf component), meaning
//!   every field on response types can be read, and any types used in response
//!   types has an appropriate API for either directly accessing their fields, or
//!   has an appropriate API for accessing any relevant data.
//!
//!   This should be achieved, wherever possible, by:
//!   - Using `derive(Getters, new)` to keep new code succinct and consistent.
//!     Ensure that fields on response types that implement `Copy` are tagged
//!     with `#[getter(copy)]` field attributes to avoid unnecessary references.
//!     This should be easily noticeable in the `serialization_tests` test crate, where
//!     any fields implementing `Copy` but not tagged with `#[getter(Copy)]` will
//!     be returned by reference, and will require dereferencing with the dereference
//!     operator, `*`. If a value returned by a getter method requires dereferencing,
//!     the associated field in the response type should likely be tagged with `#[getter(Copy)]`.
//!   - If a field is added, use `#[new(...)]` so that it's not added to the
//!     constructor. If that is unavoidable, then it will require a major
//!     version bump.
//!
//! - A test has been added to the `serialization_tests` test crate to ensure the above.

use std::{
    cmp,
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    ops::RangeInclusive,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use chrono::Utc;
use derive_getters::Getters;
use derive_new::new;
use futures::{stream::FuturesOrdered, StreamExt, TryFutureExt};
use hex::{FromHex, ToHex};
use indexmap::IndexMap;
use jsonrpsee::core::{async_trait, RpcResult as Result};
use jsonrpsee_proc_macros::rpc;
use jsonrpsee_types::{ErrorCode, ErrorObject, ErrorObjectOwned};
use schemars::JsonSchema;
use tokio::{
    sync::{broadcast, mpsc, watch},
    task::JoinHandle,
};
use tower::ServiceExt;
use tracing::Instrument;

use zcash_address::{unified::Encoding, TryFromAddress};
use zcash_protocol::consensus::{self, Parameters};
use zebra_chain::{
    amount::{Amount, NegativeAllowed, NonNegative},
    block::{self, Block, Commitment, Height, SerializedBlock, TryIntoHeight},
    chain_sync_status::ChainSyncStatus,
    chain_tip::{ChainTip, NetworkChainTipHeightEstimator},
    parameters::{
        subsidy::{
            block_subsidy, founders_reward, funding_stream_address, funding_stream_values,
            lockbox_id, miner_subsidy, nsm_value_balance_before,
        },
        ConsensusBranchId, Network, NetworkKind, NetworkUpgrade, ShieldedPoolFreeze,
        ShieldedPoolFreezes, GENESIS_PREVIOUS_BLOCK_HASH,
    },
    serialization::{
        BytesInDisplayOrder, DateTime32, Duration32, SerializationError, ZcashDeserialize,
        ZcashSerialize,
    },
    subtree::NoteCommitmentSubtreeIndex,
    transaction::{self, SerializedTransaction, Transaction, UnminedTx},
    transparent::{self, pq_address, Address, OutputIndex},
    value_balance::ValueBalance,
    work::{
        difficulty::{CompactDifficulty, ExpandedDifficulty, ParameterDifficulty, U256},
        equihash::Solution,
    },
};
use zebra_consensus::{router::service_trait::BlockVerifierService, RouterError};
use zebra_network::{address_book_peers::AddressBookPeers, types::PeerServices, PeerSocketAddr};
use zebra_node_services::mempool::{self, CreatedOrSpent, MempoolService, MempoolTxSubscriber};
use zebra_state::{
    AnyTx, HashOrHeight, OutputLocation, ReadRequest, ReadResponse, ReadState as ReadStateService,
    State as StateService,
};

use crate::{
    client::Treestate,
    config,
    methods::types::zec::Zec,
    queue::Queue,
    server::{
        self,
        error::{MapError, OkOrError},
    },
};

pub(crate) mod hex_data;
pub(crate) mod trees;
pub(crate) mod types;

use hex_data::HexData;
use trees::{GetSubtreesByIndexResponse, GetTreestateResponse, SubtreeRpcData};
use types::{
    get_block_template::{
        constants::{
            DEFAULT_SOLUTION_RATE_WINDOW_SIZE, MEMPOOL_LONG_POLL_INTERVAL,
            ZCASHD_FUNDING_STREAM_ORDER,
        },
        precompute,
        proposal::proposal_block_from_template,
        BlockTemplateResponse, BlockTemplateTimeSource, GetBlockTemplateHandler,
        GetBlockTemplateParameters, GetBlockTemplateResponse, MinerParams, ShieldedPool,
    },
    get_blockchain_info::GetBlockchainInfoBalance,
    get_mempool_info::GetMempoolInfoResponse,
    get_mining_info::GetMiningInfoResponse,
    get_raw_mempool::{self, GetRawMempoolResponse},
    get_standard_fee::{standard_fee, GetStandardFeeResponse},
    long_poll::{LongPollId, LongPollInput},
    network_info::{GetNetworkInfoResponse, NetworkInfo},
    peer_info::PeerInfo,
    submit_block::{
        SubmitBlockErrorResponse, SubmitBlockParameters, SubmitBlockResponse, SUBMIT_BLOCK_TIMEOUT,
        SUBMIT_BLOCK_VERIFY_TIMEOUT,
    },
    subsidy::GetBlockSubsidyResponse,
    transaction::TransactionObject,
    unified_address::ZListUnifiedReceiversResponse,
    validate_address::ValidateAddressResponse,
    z_validate_address::ZValidateAddressResponse,
};

pub use types::{
    validate_address::{parse_zcash_address, validate_address, MAX_NON_UNIFIED_ADDRESS_STRING_LEN},
    z_validate_address::z_validate_address,
};

include!(concat!(env!("OUT_DIR"), "/rpc_openrpc.rs"));

// TODO: Review the parameter descriptions below, and update them as needed:
// https://github.com/ZcashFoundation/zebra/issues/10320
pub(super) const PARAM_VERBOSE_DESC: &str =
    "Boolean flag to indicate verbosity, true for a json object, false for hex encoded data.";
pub(super) const PARAM_POOL_DESC: &str =
    "The pool from which subtrees should be returned. Either \"sapling\" or \"orchard\".";
pub(super) const PARAM_START_INDEX_DESC: &str =
    "The index of the first 2^16-leaf subtree to return.";
pub(super) const PARAM_LIMIT_DESC: &str = "The maximum number of subtrees to return.";
pub(super) const PARAM_REQUEST_DESC: &str = "The request object containing the parameters.";
pub(super) const PARAM_INDEX_DESC: &str = "The index of the subtree to return.";
pub(super) const PARAM_RAW_TRANSACTION_HEX_DESC: &str = "The hex-encoded raw transaction bytes.";
#[allow(non_upper_case_globals)]
pub(super) const PARAM__ALLOW_HIGH_FEES_DESC: &str = "Whether to allow high fees.";
pub(super) const PARAM_NUM_BLOCKS_DESC: &str = "The number of blocks to return.";
pub(super) const PARAM_HEIGHT_DESC: &str = "The height of the block to return.";
pub(super) const PARAM_COMMAND_DESC: &str = "The command to execute.";
#[allow(non_upper_case_globals)]
pub(super) const PARAM__PARAMETERS_DESC: &str = "The parameters for the command.";
pub(super) const PARAM_BLOCK_HASH_DESC: &str = "The hash of the block to return.";
pub(super) const PARAM_ADDRESS_DESC: &str = "The address to return.";
pub(super) const PARAM_ADDRESS_STRINGS_DESC: &str = "The addresses to return.";
pub(super) const PARAM_ADDR_DESC: &str = "The address to return.";
pub(super) const PARAM_HEX_DATA_DESC: &str = "The hex-encoded data to return.";
pub(super) const PARAM_TXID_DESC: &str = "The transaction ID to return.";
pub(super) const PARAM_HASH_OR_HEIGHT_DESC: &str = "The block hash or height to return.";
pub(super) const PARAM_PARAMETERS_DESC: &str = "The parameters for the command.";
pub(super) const PARAM_VERBOSITY_DESC: &str = "Whether to include verbose output.";
pub(super) const PARAM_N_DESC: &str = "The output index in the transaction.";
pub(super) const PARAM_INCLUDE_MEMPOOL_DESC: &str =
    "Whether to include mempool transactions in the response.";

/// The `z_gettreestate` error for a block that isn't in the main chain, or that left it while the
/// request was answered.
const BLOCK_NOT_IN_MAIN_CHAIN: &str = "the requested block is not in the main chain";

#[cfg(test)]
mod tests;

#[rpc(server)]
/// RPC method signatures.
pub trait Rpc {
    /// Returns software information from the RPC server, as a [`GetInfo`] JSON struct.
    ///
    /// zcashd reference: [`getinfo`](https://zcash.github.io/rpc/getinfo.html)
    /// method: post
    /// tags: control
    ///
    /// # Notes
    ///
    /// [The zcashd reference](https://zcash.github.io/rpc/getinfo.html) might not show some fields
    /// in Zebra's [`GetInfo`]. Zebra uses the field names and formats from the
    /// [zcashd code](https://github.com/zcash/zcash/blob/v4.6.0-1/src/rpc/misc.cpp#L86-L87).
    ///
    /// Some fields from the zcashd reference are missing from Zebra's [`GetInfo`]. It only contains the fields
    /// [required for lightwalletd support.](https://github.com/zcash/lightwalletd/blob/v0.4.9/common/common.go#L91-L95)
    #[method(name = "getinfo")]
    async fn get_info(&self) -> Result<GetInfoResponse>;

    /// Returns end of support information for this node release, as a
    /// [`GetDeprecationInfoResponse`] JSON struct.
    ///
    /// zcashd reference: [`getdeprecationinfo`](https://zcash.github.io/rpc/getdeprecationinfo.html)
    /// method: post
    /// tags: network
    ///
    /// # Notes
    ///
    /// As in zcashd, the `end_of_service` object is only present on Mainnet, where end of
    /// support is enforced. Zebra reports the estimated last height this release supports in
    /// `end_of_service.block_height`; the node halts when the tip goes past it.
    ///
    /// Some fields from the zcashd reference are missing from Zebra's response: `version` and
    /// `subversion` are available from `getinfo`, `deprecationheight` is deprecated in zcashd,
    /// and Zebra does not have zcashd's feature deprecation framework.
    ///
    /// The estimate assumes the node is synced to the network tip; during initial sync it is
    /// significantly overestimated.
    #[method(name = "getdeprecationinfo")]
    async fn get_deprecation_info(&self) -> Result<GetDeprecationInfoResponse>;

    /// Returns blockchain state information, as a [`GetBlockchainInfoResponse`] JSON struct.
    ///
    /// zcashd reference: [`getblockchaininfo`](https://zcash.github.io/rpc/getblockchaininfo.html)
    /// method: post
    /// tags: blockchain
    ///
    /// # Notes
    ///
    /// The `valuePools` entry with ID `fdldf` reports the accumulated Future Dev and Legal Defense
    /// Fund Lockbox balance in ZEC and zatoshis. It contributes to `chainSupply`.
    ///
    /// Differences from the `zcashd` reference in Zebra's [`GetBlockchainInfoResponse`]:
    /// - `softforks` and `pruneheight` are omitted.
    /// - `chainwork` and `commitments` are `0` placeholders.
    /// - `nsmValueBalance` is added.
    #[method(name = "getblockchaininfo")]
    async fn get_blockchain_info(&self) -> Result<GetBlockchainInfoResponse>;

    /// Returns the total balance of the provided `addresses` in a [`GetAddressBalanceResponse`] instance.
    ///
    /// zcashd reference: [`getaddressbalance`](https://zcash.github.io/rpc/getaddressbalance.html)
    /// method: post
    /// tags: address
    ///
    /// # Parameters
    ///
    /// - `address_strings`: (object or string, example={"addresses": ["tmYXBYJj1K7vhejSec5osXK2QsGa5MTisUQ"]}) A JSON object or single address string
    ///     - `addresses`: (array of strings) A list of base-58 encoded transparent addresses or post-quantum lookup strings.
    ///     - `chainInfo`: (boolean, optional, default=false) Include chain tip `hash` and `height`
    ///       from the same state snapshot in the response.
    ///
    /// # Notes
    ///
    /// The addresses can include post-quantum (PQ) lookup strings. A lookup string is a ZIP 316
    /// Revision 2 `tu` Unified Address whose only receiver is one PQ receiver. The balance and
    /// the received total then include the PQ coins locked to the key that the string names. A
    /// key whose scheme consensus rules do not define holds no coins, so it adds zero. At most
    /// 10,000 addresses of both kinds are accepted.
    ///
    /// Like zcashd, Zebra accepts either an object with an `addresses` array or a single
    /// transparent address string, and returns both `balance` and `received` as integer Zatoshis.
    ///
    /// `chainInfo` is a Zebra extension that zcashd doesn't document. It defaults to `false`, so
    /// zcashd-style requests keep their response shape. When it is `true`, Zebra also includes the
    /// chain tip `hash` and `height` from the same state snapshot as the balance. With PQ lookup
    /// strings, Zebra reads the transparent and PQ balances at that tip. If the state has no
    /// blocks yet, the request fails with a `No blocks in state` error instead of returning a
    /// balance without chain info.
    ///
    /// The RPC documentation says that the returned object has a string `balance` field, but
    /// zcashd actually [returns an
    /// integer](https://github.com/zcash/lightwalletd/blob/bdaac63f3ee0dbef62bde04f6817a9f90d483b00/common/common.go#L128-L130).
    #[method(name = "getaddressbalance")]
    async fn get_address_balance(
        &self,
        address_strings: GetAddressBalanceRequest,
    ) -> Result<GetAddressBalanceResponse>;

    /// Sends the raw bytes of a signed transaction to the local node's mempool, if the transaction is valid.
    /// Returns the [`SentTransactionHash`] for the transaction, as a JSON string.
    ///
    /// zcashd reference: [`sendrawtransaction`](https://zcash.github.io/rpc/sendrawtransaction.html)
    /// method: post
    /// tags: transaction
    ///
    /// # Parameters
    ///
    /// - `raw_transaction_hex`: (string, required, example="signedhex") The hex-encoded raw transaction bytes.
    /// - `allow_high_fees`: (bool, optional) A legacy parameter accepted by zcashd but ignored by Zebra.
    ///
    /// # Notes
    ///
    /// zcashd accepts an optional `allowhighfees` parameter. Zebra doesn't support this parameter,
    /// because lightwalletd doesn't use it.
    #[method(name = "sendrawtransaction")]
    async fn send_raw_transaction(
        &self,
        raw_transaction_hex: String,
        _allow_high_fees: Option<bool>,
    ) -> Result<SendRawTransactionResponse>;

    /// Returns the requested block by hash or height, as a [`GetBlock`] JSON string.
    /// If the block is not in Zebra's state, returns
    /// [error code `-8`.](https://github.com/zcash/zcash/issues/5758) if a height was
    /// passed or -5 if a hash was passed.
    ///
    /// zcashd reference: [`getblock`](https://zcash.github.io/rpc/getblock.html)
    /// method: post
    /// tags: blockchain
    ///
    /// # Parameters
    ///
    /// - `hash_or_height`: (string, required, example="1") The hash or height for the block to be returned.
    /// - `verbosity`: (number, optional, default=1, example=1) 0 for hex encoded data, 1 for a json object, 2 for a json object with transaction data, and 3 for a json object with transaction data including prevout information for inputs.
    ///
    /// # Notes
    ///
    /// The `size` field is only returned with verbosity>=2.
    ///
    /// Verbose responses include the `fdldf` balance in `valuePools` when block balances are
    /// available. The entry includes `valueDelta` and `valueDeltaZat` when the block's change
    /// is known.
    ///
    /// Verbosity 3 adds a `prevout` object to each transparent input and a `fee` field to each
    /// non-coinbase transaction, matching Bitcoin Core's `getblock` verbosity 3.
    ///
    /// Verbosity 3 resolves each spent output by reading its parent transaction, so it is more
    /// expensive than lower verbosities.
    ///
    /// V7 transactions have the same extra fields as in `getrawtransaction`.
    ///
    /// The undocumented `chainwork` field is not returned.
    ///
    /// With verbosity>=2, v7 transaction objects include `pqvin` and `pqvout` only when the
    /// transaction has post-quantum inputs or outputs. Each `pqvout[].n` continues the output
    /// numbering after the legacy outputs.
    #[method(name = "getblock")]
    async fn get_block(
        &self,
        hash_or_height: String,
        verbosity: Option<u8>,
    ) -> Result<GetBlockResponse>;

    /// Returns the requested block header by hash or height, as a [`GetBlockHeader`] JSON string.
    /// If the block is not in Zebra's state,
    /// returns [error code `-8`.](https://github.com/zcash/zcash/issues/5758)
    /// if a height was passed or -5 if a hash was passed.
    ///
    /// zcashd reference: [`getblockheader`](https://zcash.github.io/rpc/getblockheader.html)
    /// method: post
    /// tags: blockchain
    ///
    /// # Parameters
    ///
    /// - `hash_or_height`: (string, required, example="1") The hash or height for the block to be returned.
    /// - `verbose`: (bool, optional, default=false, example=true) false for hex encoded data, true for a json object
    ///
    /// # Notes
    ///
    /// The undocumented `chainwork` field is not returned.
    #[method(name = "getblockheader")]
    async fn get_block_header(
        &self,
        hash_or_height: String,
        verbose: Option<bool>,
    ) -> Result<GetBlockHeaderResponse>;

    /// Returns the hash of the current best blockchain tip block, as a [`GetBlockHash`] JSON string.
    ///
    /// zcashd reference: [`getbestblockhash`](https://zcash.github.io/rpc/getbestblockhash.html)
    /// method: post
    /// tags: blockchain
    #[method(name = "getbestblockhash")]
    fn get_best_block_hash(&self) -> Result<GetBlockHashResponse>;

    /// Returns the height and hash of the current best blockchain tip block, as a [`GetBlockHeightAndHashResponse`] JSON struct.
    ///
    /// zcashd reference: none
    /// method: post
    /// tags: blockchain
    #[method(name = "getbestblockheightandhash")]
    fn get_best_block_height_and_hash(&self) -> Result<GetBlockHeightAndHashResponse>;

    /// Returns details on the active state of the TX memory pool.
    ///
    /// zcash reference: [`getmempoolinfo`](https://zcash.github.io/rpc/getmempoolinfo.html)
    #[method(name = "getmempoolinfo")]
    async fn get_mempool_info(&self) -> Result<GetMempoolInfoResponse>;

    /// Returns all transaction ids in the memory pool, as a JSON array.
    ///
    /// # Parameters
    ///
    /// - `verbose`: (boolean, optional, default=false) true for a json object, false for array of transaction ids.
    ///
    /// zcashd reference: [`getrawmempool`](https://zcash.github.io/rpc/getrawmempool.html)
    /// method: post
    /// tags: blockchain
    #[method(name = "getrawmempool")]
    async fn get_raw_mempool(&self, verbose: Option<bool>) -> Result<GetRawMempoolResponse>;

    /// Returns information about the given block's Sapling & Orchard tree state.
    ///
    /// zcashd reference: [`z_gettreestate`](https://zcash.github.io/rpc/z_gettreestate.html)
    /// method: post
    /// tags: blockchain
    ///
    /// # Parameters
    ///
    /// - `hash | height`: (string, required, example="00000000febc373a1da2bd9f887b105ad79ddc26ac26c2b28652d64e5207c5b5") The block hash or height.
    ///
    /// # Notes
    ///
    /// The zcashd doc reference above says that the parameter "`height` can be
    /// negative where -1 is the last known valid block". On the other hand,
    /// `lightwalletd` only uses positive heights, so Zebra does not support
    /// negative heights.
    #[method(name = "z_gettreestate")]
    async fn z_get_treestate(&self, hash_or_height: String) -> Result<GetTreestateResponse>;

    /// Returns information about a range of Sapling or Orchard subtrees.
    ///
    /// zcashd reference: [`z_getsubtreesbyindex`](https://zcash.github.io/rpc/z_getsubtreesbyindex.html) - TODO: fix link
    /// method: post
    /// tags: blockchain
    ///
    /// # Parameters
    ///
    /// - `pool`: (string, required) The pool from which subtrees should be returned. Either "sapling" or "orchard".
    /// - `start_index`: (number, required) The index of the first 2^16-leaf subtree to return.
    /// - `limit`: (number, optional) The maximum number of subtree values to return.
    ///
    /// # Notes
    ///
    /// While Zebra is doing its initial subtree index rebuild, subtrees will become available
    /// starting at the chain tip. This RPC will return an empty list if the `start_index` subtree
    /// exists, but has not been rebuilt yet. This matches `zcashd`'s behaviour when subtrees aren't
    /// available yet. (But `zcashd` does its rebuild before syncing any blocks.)
    #[method(name = "z_getsubtreesbyindex")]
    async fn z_get_subtrees_by_index(
        &self,
        pool: String,
        start_index: NoteCommitmentSubtreeIndex,
        limit: Option<NoteCommitmentSubtreeIndex>,
    ) -> Result<GetSubtreesByIndexResponse>;

    /// Returns the raw transaction data, as a [`GetRawTransaction`] JSON string or structure.
    ///
    /// zcashd reference: [`getrawtransaction`](https://zcash.github.io/rpc/getrawtransaction.html)
    /// method: post
    /// tags: transaction
    ///
    /// # Parameters
    ///
    /// - `txid`: (string, required, example="mytxid") The transaction ID of the transaction to be returned.
    /// - `verbose`: (number, optional, default=0, example=1) If 0, return a string of hex-encoded data, otherwise return a JSON object.
    /// - `blockhash` (string, optional) The block in which to look for the transaction
    ///
    /// # Notes
    ///
    /// The JSON object of a V7 transaction has `valuePoolDeltas`. A V7 coinbase transaction has an
    /// empty `vin`, and a `coinbase` object with its block height and miner data.
    /// Verbose v7 transaction output includes `pqvin` and `pqvout` only when the
    /// transaction has post-quantum inputs or outputs. Each `pqvout[].n` continues the
    /// output numbering after the legacy outputs.
    #[method(name = "getrawtransaction")]
    async fn get_raw_transaction(
        &self,
        txid: String,
        verbose: Option<u8>,
        block_hash: Option<String>,
    ) -> Result<GetRawTransactionResponse>;

    /// Returns the transaction ids made by the provided transparent addresses.
    ///
    /// zcashd reference: [`getaddresstxids`](https://zcash.github.io/rpc/getaddresstxids.html)
    /// method: post
    /// tags: address
    ///
    /// # Parameters
    ///
    /// - `request`: (required) Either:
    ///     - A single address string (e.g., `"tmYXBYJj1K7vhejSec5osXK2QsGa5MTisUQ"`), or
    ///     - An object with the following named fields:
    ///         - `addresses`: (array of strings, required) The addresses to get transactions from.
    ///         - `start`: (numeric, optional) The lower height to start looking for transactions (inclusive).
    ///         - `end`: (numeric, optional) The upper height to stop looking for transactions (inclusive).
    ///         - `chainInfo`: (boolean, optional, default=false) Include chain info (`hash` and `height`) with results.
    ///
    /// Example of the object form:
    /// ```json
    /// {
    ///   "addresses": ["tmYXBYJj1K7vhejSec5osXK2QsGa5MTisUQ"],
    ///   "start": 1000,
    ///   "end": 2000,
    ///   "chainInfo": true
    /// }
    /// ```
    ///
    /// # Notes
    ///
    /// - When `chainInfo` is `false` or omitted, returns an array of transaction ID strings.
    ///   When `chainInfo` is `true`, returns `{ "txids": [...], "hash": "<tip hash>", "height": <height> }`
    ///   captured from the same chain snapshot as the index read.
    /// - It is recommended that users call the method with start/end heights such that the response can't be too large.
    /// - At most 10,000 addresses are accepted, and a query matching more than 100,000
    ///   transactions is rejected; narrow the height range instead.
    /// - The addresses can include post-quantum (PQ) lookup strings, as in `getaddressbalance`.
    ///   The response lists each transaction once, in chain order, even when it touches
    ///   addresses of both kinds. The address limit and the transaction limit count both kinds
    ///   together. Zebra reads both kinds at one best chain tip, and with `chainInfo`, the
    ///   `hash` and `height` are that tip.
    #[method(name = "getaddresstxids")]
    async fn get_address_tx_ids(
        &self,
        request: GetAddressTxIdsRequest,
    ) -> Result<GetAddressTxIdsResponse>;

    /// Returns all unspent outputs for a list of addresses.
    ///
    /// zcashd reference: [`getaddressutxos`](https://zcash.github.io/rpc/getaddressutxos.html)
    /// method: post
    /// tags: address
    ///
    /// # Parameters
    ///
    /// - `request`: (required) Either:
    ///     - A single address string (e.g., `"tmYXBYJj1K7vhejSec5osXK2QsGa5MTisUQ"`), or
    ///     - An object with the following named fields:
    ///         - `addresses`: (array, required, example=[\"tmYXBYJj1K7vhejSec5osXK2QsGa5MTisUQ\"]) The addresses to get outputs from.
    ///         - `chaininfo`: (boolean, optional, default=false) Include chain info with results
    ///         - `startHeight`: (numeric, optional, default=0) Only return outputs at or above this height
    ///         - `maxEntries`: (numeric, optional, default=0) Return at most this many outputs, zero for up to 100,000
    ///
    /// # Notes
    ///
    /// `startHeight` and `maxEntries` bound the index scan, not just the response, so a client
    /// that pages through a large address does not make the node read the whole UTXO set each
    /// time. Callers must set both or neither: `maxEntries` alone would truncate the outputs
    /// before the height filter ran.
    ///
    /// At most 10,000 addresses are accepted. Without `maxEntries`, a query matching more than
    /// 100,000 outputs is rejected, and so is a larger `maxEntries`.
    ///
    /// The addresses can include post-quantum (PQ) lookup strings, as in `getaddressbalance`.
    /// The response lists the outputs of both kinds in chain order. A PQ output's `address` is
    /// the canonical lookup string of its key, its `script` is empty, and its `outputIndex`
    /// counts the transaction's legacy outputs first. The address limit, `maxEntries` and the
    /// output limit count both kinds together. Zebra reads both kinds at one best chain tip, and
    /// with `chainInfo`, the `hash` and `height` are that tip.
    ///
    /// lightwalletd always uses the multi-address request, without chaininfo:
    /// <https://github.com/zcash/lightwalletd/blob/master/frontend/service.go#L402>
    #[method(name = "getaddressutxos")]
    async fn get_address_utxos(
        &self,
        request: GetAddressUtxosRequest,
    ) -> Result<GetAddressUtxosResponse>;

    /// Stop the running zebrad process.
    ///
    /// # Notes
    ///
    /// - Works for non windows targets only.
    /// - Works only if the network of the running zebrad process is `Regtest`.
    ///
    /// zcashd reference: [`stop`](https://zcash.github.io/rpc/stop.html)
    /// method: post
    /// tags: control
    #[method(name = "stop")]
    fn stop(&self) -> Result<String>;

    /// Returns the height of the most recent block in the best valid block chain (equivalently,
    /// the number of blocks in this chain excluding the genesis block).
    ///
    /// zcashd reference: [`getblockcount`](https://zcash.github.io/rpc/getblockcount.html)
    /// method: post
    /// tags: blockchain
    #[method(name = "getblockcount")]
    fn get_block_count(&self) -> Result<u32>;

    /// Returns the hash of the block of a given height iff the index argument correspond
    /// to a block in the best chain.
    ///
    /// zcashd reference: [`getblockhash`](https://zcash-rpc.github.io/getblockhash.html)
    /// method: post
    /// tags: blockchain
    ///
    /// # Parameters
    ///
    /// - `index`: (numeric, required, example=1) The block index.
    ///
    /// # Notes
    ///
    /// - If `index` is positive then index = block height.
    /// - If `index` is negative then -1 is the last known valid block.
    #[method(name = "getblockhash")]
    async fn get_block_hash(&self, index: i32) -> Result<GetBlockHashResponse>;

    /// Returns a block template for mining new Zcash blocks.
    ///
    /// # Parameters
    ///
    /// - `jsonrequestobject`: (string, optional) A JSON object containing arguments.
    ///
    /// zcashd reference: [`getblocktemplate`](https://zcash-rpc.github.io/getblocktemplate.html)
    /// method: post
    /// tags: mining
    ///
    /// # Notes
    ///
    /// Arguments to this RPC are currently ignored.
    /// Long polling, block proposals, server lists, and work IDs are not supported.
    ///
    /// Miners can make arbitrary changes to blocks, as long as:
    /// - the data sent to `submitblock` is a valid Zcash block, and
    /// - the parent block is a valid block that Zebra already has, or will receive soon.
    ///
    /// Zebra verifies blocks in parallel, and keeps recent chains in parallel,
    /// so moving between chains and forking chains is very cheap.
    #[method(name = "getblocktemplate")]
    async fn get_block_template(
        &self,
        parameters: Option<GetBlockTemplateParameters>,
    ) -> Result<GetBlockTemplateResponse>;

    /// Submits block to the node to be validated and committed.
    /// Returns the [`SubmitBlockResponse`] for the operation, as a JSON string.
    ///
    /// zcashd reference: [`submitblock`](https://zcash.github.io/rpc/submitblock.html)
    /// method: post
    /// tags: mining
    ///
    /// # Parameters
    ///
    /// - `hexdata`: (string, required)
    /// - `jsonparametersobject`: (string, optional) - currently ignored
    ///
    /// # Notes
    ///
    ///  - `jsonparametersobject` holds a single field, workid, that must be included in submissions if provided by the server.
    ///  - Returns `inconclusive` if the block isn't verified and committed within 30 seconds, for
    ///    example because its parent block is still being verified, or never arrives. Zebra keeps
    ///    verifying the block, and commits and announces it if it is valid.
    #[method(name = "submitblock")]
    async fn submit_block(
        &self,
        hex_data: HexData,
        _parameters: Option<SubmitBlockParameters>,
    ) -> Result<SubmitBlockResponse>;

    /// Returns mining-related information.
    ///
    /// zcashd reference: [`getmininginfo`](https://zcash.github.io/rpc/getmininginfo.html)
    /// method: post
    /// tags: mining
    #[method(name = "getmininginfo")]
    async fn get_mining_info(&self) -> Result<GetMiningInfoResponse>;

    /// Returns the estimated network solutions per second based on the last `num_blocks` before
    /// `height`.
    ///
    /// If `num_blocks` is not supplied, uses 120 blocks. If it is 0 or -1, uses the difficulty
    /// averaging window.
    /// If `height` is not supplied or is -1, uses the tip height.
    ///
    /// zcashd reference: [`getnetworksolps`](https://zcash.github.io/rpc/getnetworksolps.html)
    /// method: post
    /// tags: mining
    #[method(name = "getnetworksolps")]
    async fn get_network_sol_ps(&self, num_blocks: Option<i32>, height: Option<i32>)
        -> Result<u64>;

    /// Returns the estimated network solutions per second based on the last `num_blocks` before
    /// `height`.
    ///
    /// This method name is deprecated, use [`getnetworksolps`](Self::get_network_sol_ps) instead.
    /// See that method for details.
    ///
    /// zcashd reference: [`getnetworkhashps`](https://zcash.github.io/rpc/getnetworkhashps.html)
    /// method: post
    /// tags: mining
    #[method(name = "getnetworkhashps")]
    async fn get_network_hash_ps(
        &self,
        num_blocks: Option<i32>,
        height: Option<i32>,
    ) -> Result<u64> {
        self.get_network_sol_ps(num_blocks, height).await
    }

    /// Returns an object containing various state info regarding P2P networking.
    ///
    /// zcashd reference: [`getnetworkinfo`](https://zcash.github.io/rpc/getnetworkinfo.html)
    /// method: post
    /// tags: network
    #[method(name = "getnetworkinfo")]
    async fn get_network_info(&self) -> Result<GetNetworkInfoResponse>;

    /// Returns data about each connected network node.
    ///
    /// zcashd reference: [`getpeerinfo`](https://zcash.github.io/rpc/getpeerinfo.html)
    /// method: post
    /// tags: network
    #[method(name = "getpeerinfo")]
    async fn get_peer_info(&self) -> Result<Vec<PeerInfo>>;

    /// Requests that a ping be sent to all other nodes, to measure ping time.
    ///
    /// Results provided in getpeerinfo, pingtime and pingwait fields are decimal seconds.
    /// Ping command is handled in queue with all other commands, so it measures processing backlog, not just network ping.
    ///
    /// zcashd reference: [`ping`](https://zcash.github.io/rpc/ping.html)
    /// method: post
    /// tags: network
    #[method(name = "ping")]
    async fn ping(&self) -> Result<()>;

    /// Checks if a zcash transparent address of type P2PKH, P2SH or TEX is valid.
    /// Returns information about the given address if valid.
    ///
    /// zcashd reference: [`validateaddress`](https://zcash.github.io/rpc/validateaddress.html)
    /// method: post
    /// tags: util
    ///
    /// # Parameters
    ///
    /// - `address`: (string, required) The zcash address to validate.
    #[method(name = "validateaddress")]
    async fn validate_address(&self, address: String) -> Result<ValidateAddressResponse>;

    /// Checks if a zcash address of type P2PKH, P2SH, TEX, SAPLING or UNIFIED is valid.
    /// Returns information about the given address if valid.
    ///
    /// zcashd reference: [`z_validateaddress`](https://zcash.github.io/rpc/z_validateaddress.html)
    /// method: post
    /// tags: util
    ///
    /// # Parameters
    ///
    /// - `address`: (string, required) The zcash address to validate.
    ///
    /// # Notes
    ///
    /// - No notes
    #[method(name = "z_validateaddress")]
    async fn z_validate_address(&self, address: String) -> Result<ZValidateAddressResponse>;

    /// Converts a transparent P2PKH address to a ZIP 320 TEX address.
    ///
    /// zcashd reference: [`z_converttex`](https://zcash.github.io/rpc/z_converttex.html)
    /// method: post
    /// tags: util
    ///
    /// # Parameters
    ///
    /// - `address`: (string, required) The transparent P2PKH address to convert.
    ///
    /// # Notes
    ///
    /// - Addresses that don't decode, or are for another network, return error `-5`; addresses
    ///   that decode but aren't transparent P2PKH return error `-8`. This follows zcashd for the
    ///   common cases, but not exactly: zcashd returns `-8` for Sprout addresses and for unified
    ///   addresses with unknown receivers, where Zebra returns `-5`, because Zebra's
    ///   `primitives::Address` can't represent them at all. Zallet differs from both.
    #[method(name = "z_converttex")]
    async fn z_convert_tex(&self, address: String) -> Result<String>;

    /// Returns the recommended standard fee per logical action, in zatoshis.
    ///
    /// Currently returns a fixed fee for the next block, with `version` 0:
    /// 5000 zatoshis before Mainnet height 3,590,000, and 1000 zatoshis from that height
    /// and on test networks. This will be replaced by a dynamic estimate without changing
    /// the parameters or result shape.
    ///
    /// method: post
    /// tags: wallet
    #[method(name = "getstandardfee")]
    async fn get_standard_fee(&self) -> Result<GetStandardFeeResponse>;

    /// Returns the block subsidy reward of the block at `height`, taking into account the mining slow start.
    /// Returns an error if `height` is less than the height of the first halving for the current network.
    /// Once NSM reissuance starts, the preceding block must exist: future reserves cannot be forecast.
    ///
    /// zcashd reference: [`getblocksubsidy`](https://zcash.github.io/rpc/getblocksubsidy.html)
    /// method: post
    /// tags: mining
    ///
    /// # Parameters
    ///
    /// - `height`: (numeric, optional, example=1) A valid height; future heights are supported only
    ///   when their subsidy does not depend on an unknown parent reserve.
    ///
    /// # Notes
    ///
    /// If `height` is not supplied, uses the tip height.
    /// `fundingstreams` is always an array, empty when no stream pays an address.
    /// An active FDLDF stream follows Deferred in `lockboxstreams` when both are present.
    /// Each has a per-block value in ZEC and zatoshis, contributes to `lockboxtotal`, and omits
    /// `address`. When no lockbox streams are active, `lockboxstreams` is an empty array.
    #[method(name = "getblocksubsidy")]
    async fn get_block_subsidy(&self, height: Option<u32>) -> Result<GetBlockSubsidyResponse>;

    /// Returns the proof-of-work difficulty as a multiple of the minimum difficulty.
    ///
    /// zcashd reference: [`getdifficulty`](https://zcash.github.io/rpc/getdifficulty.html)
    /// method: post
    /// tags: blockchain
    #[method(name = "getdifficulty")]
    async fn get_difficulty(&self) -> Result<f64>;

    /// Returns the list of individual payment addresses given a unified address.
    ///
    /// zcashd reference: [`z_listunifiedreceivers`](https://zcash.github.io/rpc/z_listunifiedreceivers.html)
    /// method: post
    /// tags: wallet
    ///
    /// # Parameters
    ///
    /// - `address`: (string, required) The zcash unified address to get the list from.
    ///
    /// # Notes
    ///
    /// - The response omits a post-quantum (PQ) receiver. The response has no field for one,
    ///   and a PQ commitment is not a transparent address.
    #[method(name = "z_listunifiedreceivers")]
    async fn z_list_unified_receivers(
        &self,
        address: String,
    ) -> Result<ZListUnifiedReceiversResponse>;

    /// Invalidates a block if it is not yet finalized, removing it from the non-finalized
    /// state if it is present and rejecting it during contextual validation if it is submitted.
    ///
    /// # Parameters
    ///
    /// - `block_hash`: (hex-encoded block hash, required) The block hash to invalidate.
    // TODO: Invalidate block hashes even if they're not present in the non-finalized state (#9553).
    #[method(name = "invalidateblock")]
    async fn invalidate_block(&self, block_hash: String) -> Result<()>;

    // Portions copyright (c) 2026 Zakura Contributors, licensed under the MIT license or the
    // Apache License, Version 2.0, at your option.
    // Adapted from zakura-core/zakura#1117 (https://github.com/zakura-core/zakura/pull/1117).
    /// Prefers a non-finalized chain tip over competing tips with equal cumulative work.
    ///
    /// Higher-work chains always take precedence. The last call for competing equal-work tips
    /// wins, and the preference is lost on restart. A call on the best tip keeps it ahead of
    /// equal-work tips that are committed later. Finalized blocks and known non-tip blocks succeed
    /// without changing the preference.
    ///
    /// Returns null on success, or the "Block not found" error (code -5) if the block hash is
    /// unknown.
    ///
    /// # Parameters
    ///
    /// - `block_hash`: (hex-encoded block hash, required) The block hash to prefer.
    #[method(name = "preciousblock")]
    async fn precious_block(&self, block_hash: String) -> Result<()>;

    /// Reconsiders a previously invalidated block if it exists in the cache of previously invalidated blocks.
    ///
    /// # Parameters
    ///
    /// - `block_hash`: (hex-encoded block hash, required) The block hash to reconsider.
    #[method(name = "reconsiderblock")]
    async fn reconsider_block(&self, block_hash: String) -> Result<Vec<block::Hash>>;

    #[method(name = "generate")]
    /// Mine blocks immediately. Returns the block hashes of the generated blocks.
    ///
    /// # Parameters
    ///
    /// - `num_blocks`: (numeric, required, example=1) Number of blocks to be generated.
    ///
    /// # Notes
    ///
    /// Only works if the network of the running zebrad process is `Regtest`.
    ///
    /// zcashd reference: [`generate`](https://zcash.github.io/rpc/generate.html)
    /// method: post
    /// tags: generating
    async fn generate(&self, num_blocks: u32) -> Result<Vec<GetBlockHashResponse>>;

    #[method(name = "generatetoaddress")]
    /// Mine blocks immediately, paying the coinbase to `address`. Returns the
    /// block hashes of the generated blocks.
    ///
    /// # Parameters
    ///
    /// - `num_blocks`: (numeric, required, example=1) Number of blocks to generate.
    /// - `address`: (string, required) The transparent or shielded address to
    ///   pay the coinbase subsidy and fees to.
    ///
    /// # Notes
    ///
    /// Only works if the network of the running zebrad process is `Regtest`.
    /// Unlike [`Self::generate`], the coinbase is paid to `address` instead of
    /// the configured `mining.miner_address`, which lets a test harness fund
    /// several wallets from one node.
    ///
    /// zcashd reference: [`generatetoaddress`](https://zcash.github.io/rpc/generatetoaddress.html)
    /// method: post
    /// tags: generating
    async fn generate_to_address(
        &self,
        num_blocks: u32,
        address: String,
    ) -> Result<Vec<GetBlockHashResponse>> {
        let _ = (num_blocks, address);
        Err(ErrorObject::borrowed(
            ErrorCode::MethodNotFound.code(),
            "generatetoaddress is not implemented",
            None,
        ))
    }

    #[method(name = "addnode")]
    /// Add or remove a node from the address book.
    ///
    /// # Parameters
    ///
    /// - `addr`: (string, required) The address of the node to add or remove.
    /// - `command`: (string, required) The command to execute, either "add", "onetry", or "remove".
    ///
    /// # Notes
    ///
    /// Only the "add" command is currently supported.
    ///
    /// zcashd reference: [`addnode`](https://zcash.github.io/rpc/addnode.html)
    /// method: post
    /// tags: network
    async fn add_node(&self, addr: PeerSocketAddr, command: AddNodeCommand) -> Result<()>;

    /// Returns an OpenRPC schema as a description of this service.
    #[method(name = "rpc.discover")]
    fn openrpc(&self) -> openrpsee::openrpc::Response;
    /// Returns details about an unspent transaction output.
    ///
    /// zcashd reference: [`gettxout`](https://zcash.github.io/rpc/gettxout.html)
    /// method: post
    /// tags: transaction
    ///
    /// # Parameters
    ///
    /// - `txid`: (string, required, example="mytxid") The transaction ID that contains the output.
    /// - `n`: (number, required) The output index number.
    /// - `include_mempool` (bool, optional, default=true) Whether to include the mempool in the search.
    ///
    /// # Notes
    ///
    /// - The response is null for a post-quantum (PQ) output. The response has no field that
    ///   can carry a PQ lock, and a PQ commitment is not a transparent address. Use
    ///   `getaddressutxos` with the lookup string of the output's key instead.
    #[method(name = "gettxout")]
    async fn get_tx_out(
        &self,
        txid: String,
        n: u32,
        include_mempool: Option<bool>,
    ) -> Result<GetTxOutResponse>;
}

/// RPC method implementations.
#[derive(Clone)]
pub struct RpcImpl<Mempool, State, ReadState, Tip, AddressBook, BlockVerifierRouter, SyncStatus>
where
    Mempool: MempoolService,
    State: StateService,
    ReadState: ReadStateService,
    Tip: ChainTip + Clone + Send + Sync + 'static,
    AddressBook: AddressBookPeers + Clone + Send + Sync + 'static,
    BlockVerifierRouter: BlockVerifierService,
    SyncStatus: ChainSyncStatus + Clone + Send + Sync + 'static,
{
    // Configuration
    //
    /// Zebra's application version, with build metadata.
    build_version: String,

    /// Zebra's RPC user agent.
    user_agent: String,

    /// The configured network for this RPC service.
    network: Network,

    /// Test-only option that makes Zebra say it is at the chain tip,
    /// no matter what the estimated height or local clock is.
    debug_force_finished_sync: bool,

    /// The estimated last height this node release supports before its end of support halt,
    /// if end of support is enforced on `network`. Reported by the `getdeprecationinfo` RPC.
    end_of_support_height: Option<Height>,

    /// The shielded pool freezes, reported by the `getblockchaininfo` RPC.
    shielded_pool_freezes: ShieldedPoolFreezes,

    /// The maximum number of results the address RPCs return before rejecting the query.
    max_address_query_results: usize,

    // Services
    //
    /// A handle to the mempool service.
    mempool: Mempool,

    /// A handle to the state service.
    state: State,

    /// A handle to the state service.
    read_state: ReadState,

    /// Allows efficient access to the best tip of the blockchain.
    latest_chain_tip: Tip,

    // Tasks
    //
    /// A sender component of a channel used to send transactions to the mempool queue.
    queue_sender: broadcast::Sender<UnminedTx>,

    /// Peer address book.
    address_book: AddressBook,

    /// The last warning or error event logged by the server.
    last_warn_error_log_rx: LoggedLastEvent,

    /// Handler for the `getblocktemplate` RPC.
    gbt: GetBlockTemplateHandler<BlockVerifierRouter, SyncStatus>,

    /// The last best tip publication a template was served for, shared by all RPC clones.
    first_template_tip: FirstTemplateTip,

    /// Monotonic latch tracking whether initial block download has completed, shared by all RPC clones.
    initial_block_download_complete: InitialBlockDownloadLatch,

    /// Per-instance wall clock for deterministic mining deadline and rollback tests.
    #[cfg(test)]
    template_clock: Option<Arc<std::sync::atomic::AtomicU32>>,
}

/// How often the IBD observer re-checks [`ChainSyncStatus::is_close_to_tip`] while waiting
/// for a new tip notification. Once IBD latches to `true`, the observer task exits.
const IBD_OBSERVER_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// Maximum age of the chain tip for initial block download completion on PoW networks.
///
/// Matches `zcashd`'s `DEFAULT_MAX_TIP_AGE` (`24 * 60 * 60` seconds in `src/main.h`).
const MAX_IBD_TIP_AGE: chrono::Duration = chrono::Duration::hours(24);

/// Drop guard that aborts a spawned background task when the last owning handle is dropped.
#[derive(Debug)]
struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Monotonic latch tracking whether initial block download has completed,
/// shared across all [`RpcImpl`] clones.
///
/// Matches `zcashd`'s `IBDLatchToFalse` in `src/main.cpp`: once `true`, it stays `true`
/// for the lifetime of the node.
#[derive(Clone, Debug, Default)]
struct InitialBlockDownloadLatch {
    complete: Arc<AtomicBool>,
    _observer: Option<Arc<AbortOnDrop>>,
}

impl InitialBlockDownloadLatch {
    /// Creates a latch and spawns a lightweight background observer that latches to `true`
    /// as soon as ongoing chain tip and sync status updates satisfy IBD completion, even if
    /// `getblockchaininfo` is never called while synced.
    ///
    /// The observer exits immediately once IBD latches, when the tip channel closes, or when
    /// the last [`RpcImpl`] clone is dropped.
    fn spawn_observer<Tip, SyncStatus>(
        network: Network,
        debug_force_finished_sync: bool,
        sync_status: SyncStatus,
        mut latest_chain_tip: Tip,
    ) -> Self
    where
        Tip: ChainTip + Send + 'static,
        SyncStatus: ChainSyncStatus + Send + 'static,
    {
        let complete = Arc::new(AtomicBool::new(false));
        let weak_complete = Arc::downgrade(&complete);

        let handle = tokio::spawn(
            async move {
                while let Some(flag) = weak_complete.upgrade() {
                    let is_complete = Self::latch_flag(&flag, || {
                        is_initial_block_download_complete(
                            latest_chain_tip.best_tip_height_and_block_time(),
                            &network,
                            debug_force_finished_sync,
                            &sync_status,
                            Utc::now(),
                        )
                    });
                    drop(flag);

                    if is_complete || !Self::wait_for_next_ibd_check(&mut latest_chain_tip).await {
                        break;
                    }
                }
            }
            .in_current_span(),
        );

        Self {
            complete,
            _observer: Some(Arc::new(AbortOnDrop(handle))),
        }
    }

    /// Waits for either a chain tip update or the poll interval, returning `false` if the tip
    /// channel has closed.
    async fn wait_for_next_ibd_check<Tip: ChainTip>(latest_chain_tip: &mut Tip) -> bool {
        tokio::select! {
            changed = latest_chain_tip.best_tip_changed() => changed.is_ok(),
            _ = tokio::time::sleep(IBD_OBSERVER_POLL_INTERVAL) => true,
        }
    }

    /// Returns `true` if `flag` is already set, or evaluates `is_complete` and latches `flag`
    /// to `true` when it succeeds.
    fn latch_flag(flag: &AtomicBool, is_complete: impl FnOnce() -> bool) -> bool {
        if flag.load(Ordering::Acquire) {
            return true;
        }
        if !is_complete() {
            return false;
        }
        if !flag.swap(true, Ordering::AcqRel) {
            tracing::info!("initial block download complete");
        }
        true
    }

    /// Returns `true` if initial block download has already completed, or evaluates
    /// `is_complete` and latches to `true` when it succeeds.
    fn is_complete_or_latch(&self, is_complete: impl FnOnce() -> bool) -> bool {
        Self::latch_flag(&self.complete, is_complete)
    }

    /// Returns whether the latch has already transitioned to `true`.
    #[cfg(test)]
    fn is_complete(&self) -> bool {
        self.complete.load(Ordering::Acquire)
    }
}

/// Evaluates whether the node's current tip and sync status satisfy initial block download
/// completion criteria.
fn is_initial_block_download_complete(
    latest_tip: Option<(Height, chrono::DateTime<Utc>)>,
    network: &Network,
    debug_force_finished_sync: bool,
    sync_status: &impl ChainSyncStatus,
    now: chrono::DateTime<Utc>,
) -> bool {
    let Some((chain_tip_height, tip_block_time)) = latest_tip else {
        return false;
    };
    if debug_force_finished_sync {
        return true;
    }
    if chain_tip_height < network.checkpoint_list().max_height() {
        return false;
    }
    if network.disable_pow() {
        return true;
    }
    sync_status.is_close_to_tip() && now - tip_block_time <= MAX_IBD_TIP_AGE
}

/// Computes `(estimated_height, verification_progress)` for `getblockchaininfo`.
///
/// `verification_progress` always compares `latest_tip` with the wall-clock network height
/// estimate, so it drops below `1.0` again if the node falls behind after initial block
/// download completes. It is `0.0` when `tip_pool_values_found` is `false`, because the
/// response then reports the genesis fallback as `blocks`.
fn estimated_height_and_progress(
    initial_block_download_complete: bool,
    debug_force_finished_sync: bool,
    tip_pool_values_found: bool,
    tip_height: Height,
    latest_tip: Option<(Height, chrono::DateTime<Utc>)>,
    network: &Network,
    now: chrono::DateTime<Utc>,
) -> (Height, f64) {
    let (network_height, tip_progress) = latest_tip
        .map(|(chain_tip_height, tip_block_time)| {
            let height =
                NetworkChainTipHeightEstimator::new(tip_block_time, chain_tip_height, network)
                    .estimate_height_at(now);

            // Use the tip if the estimate is below it, its block time is later than the local
            // clock, or the node is told it has finished syncing.
            let height =
                if tip_block_time > now || height < chain_tip_height || debug_force_finished_sync {
                    chain_tip_height
                } else {
                    height
                };

            // Guard against `0.0 / 0.0 = NaN` at genesis (`Height(0)`) when no time has
            // elapsed or the block timestamp is ahead of the local clock.
            let progress = if height.0 == 0 {
                0.0
            } else {
                (f64::from(chain_tip_height.0) / f64::from(height.0)).min(1.0)
            };

            (height, progress)
        })
        // TODO: Add a `genesis_block_time()` method on `Network` to use here.
        .unwrap_or((Height::MIN, 0.0));

    // Match `zcashd` (`src/rpc/blockchain.cpp`): stop wall-clock extrapolation once initial
    // block download completes, and report this response's `blocks` height.
    let estimated_height = if initial_block_download_complete && tip_pool_values_found {
        tip_height
    } else {
        network_height
    };

    let verification_progress = if network.is_regtest() {
        1.0
    } else if tip_pool_values_found {
        tip_progress
    } else {
        0.0
    };

    (estimated_height, verification_progress)
}

/// The last best tip publication that a block template was served for, shared by all RPC clones.
#[derive(Clone, Debug, Default)]
struct FirstTemplateTip(Arc<Mutex<Option<(block::Hash, Instant)>>>);

impl FirstTemplateTip {
    /// Records the time from the publication of the best tip `hash` to now, if `hash` is still
    /// the best tip and no template was recorded for this publication yet, including a return
    /// to an earlier tip.
    ///
    /// Returns whether it recorded a sample.
    fn record(&self, chain_tip: &impl ChainTip, hash: block::Hash) -> bool {
        // Reading the publication while holding the lock stops a clone that read an older
        // publication from replacing a newer one that another clone recorded.
        let mut recorded = self
            .0
            .lock()
            .expect("the lock is only held to compare and replace a value, which can't panic");
        let Some(changed_at) = chain_tip.best_tip_changed_at(hash) else {
            return false;
        };
        if *recorded == Some((hash, changed_at)) {
            return false;
        }

        metrics::histogram!("rpc.getblocktemplate.first_template.duration_seconds")
            .record(changed_at.elapsed().as_secs_f64());
        *recorded = Some((hash, changed_at));
        true
    }
}

/// A type alias for the last event logged by the server.
pub type LoggedLastEvent = watch::Receiver<Option<(String, tracing::Level, chrono::DateTime<Utc>)>>;

impl<Mempool, State, ReadState, Tip, AddressBook, BlockVerifierRouter, SyncStatus> fmt::Debug
    for RpcImpl<Mempool, State, ReadState, Tip, AddressBook, BlockVerifierRouter, SyncStatus>
where
    Mempool: MempoolService,
    State: StateService,
    ReadState: ReadStateService,
    Tip: ChainTip + Clone + Send + Sync + 'static,
    AddressBook: AddressBookPeers + Clone + Send + Sync + 'static,
    BlockVerifierRouter: BlockVerifierService,
    SyncStatus: ChainSyncStatus + Clone + Send + Sync + 'static,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Skip fields without Debug impls, and skip channels
        f.debug_struct("RpcImpl")
            .field("build_version", &self.build_version)
            .field("user_agent", &self.user_agent)
            .field("network", &self.network)
            .field("debug_force_finished_sync", &self.debug_force_finished_sync)
            .field("getblocktemplate", &self.gbt)
            .finish()
    }
}

impl<Mempool, State, ReadState, Tip, AddressBook, BlockVerifierRouter, SyncStatus>
    RpcImpl<Mempool, State, ReadState, Tip, AddressBook, BlockVerifierRouter, SyncStatus>
where
    Mempool: MempoolService,
    State: StateService,
    ReadState: ReadStateService,
    Tip: ChainTip + Clone + Send + Sync + 'static,
    AddressBook: AddressBookPeers + Clone + Send + Sync + 'static,
    BlockVerifierRouter: BlockVerifierService,
    SyncStatus: ChainSyncStatus + Clone + Send + Sync + 'static,
{
    /// Create a new instance of the RPC handler.
    //
    // TODO:
    // - put some of the configs or services in their own struct?
    #[allow(clippy::too_many_arguments)]
    pub fn new<VersionString, UserAgentString>(
        network: Network,
        mining_config: config::mining::Config,
        debug_force_finished_sync: bool,
        build_version: VersionString,
        user_agent: UserAgentString,
        mempool: Mempool,
        state: State,
        read_state: ReadState,
        block_verifier_router: BlockVerifierRouter,
        sync_status: SyncStatus,
        latest_chain_tip: Tip,
        address_book: AddressBook,
        last_warn_error_log_rx: LoggedLastEvent,
        mined_block_sender: Option<mpsc::Sender<(block::Hash, block::Height)>>,
    ) -> (Self, JoinHandle<()>)
    where
        VersionString: ToString + Clone + Send + 'static,
        UserAgentString: ToString + Clone + Send + 'static,
    {
        Self::new_with_options(
            network,
            mining_config,
            debug_force_finished_sync,
            build_version,
            user_agent,
            mempool,
            state,
            read_state,
            block_verifier_router,
            sync_status,
            latest_chain_tip,
            address_book,
            last_warn_error_log_rx,
            mined_block_sender,
            Vec::new(),
        )
    }

    /// Creates an RPC handler that builds no coinbase output in `rejected_shielded_pools`.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_options<VersionString, UserAgentString>(
        network: Network,
        mining_config: config::mining::Config,
        debug_force_finished_sync: bool,
        build_version: VersionString,
        user_agent: UserAgentString,
        mempool: Mempool,
        state: State,
        read_state: ReadState,
        block_verifier_router: BlockVerifierRouter,
        sync_status: SyncStatus,
        latest_chain_tip: Tip,
        address_book: AddressBook,
        last_warn_error_log_rx: LoggedLastEvent,
        mined_block_sender: Option<mpsc::Sender<(block::Hash, block::Height)>>,
        rejected_shielded_pools: Vec<ShieldedPool>,
    ) -> (Self, JoinHandle<()>)
    where
        VersionString: ToString + Clone + Send + 'static,
        UserAgentString: ToString + Clone + Send + 'static,
    {
        let (runner, queue_sender) = Queue::start();

        let mut build_version = build_version.to_string();
        let user_agent = user_agent.to_string();

        // Match zcashd's version format, if the version string has anything in it
        if !build_version.is_empty() && !build_version.starts_with('v') {
            build_version.insert(0, 'v');
        }

        let initial_block_download_complete = InitialBlockDownloadLatch::spawn_observer(
            network.clone(),
            debug_force_finished_sync,
            sync_status.clone(),
            latest_chain_tip.clone(),
        );

        let gbt = GetBlockTemplateHandler::new(
            &network,
            mining_config.clone(),
            block_verifier_router,
            sync_status,
            mined_block_sender,
            rejected_shielded_pools,
        );

        let rpc_impl = RpcImpl {
            build_version,
            user_agent,
            network: network.clone(),
            debug_force_finished_sync,
            end_of_support_height: None,
            shielded_pool_freezes: ShieldedPoolFreezes::builtin(&network),
            max_address_query_results: MAX_ADDRESS_QUERY_RESULTS,
            mempool: mempool.clone(),
            state: state.clone(),
            read_state: read_state.clone(),
            latest_chain_tip: latest_chain_tip.clone(),
            queue_sender,
            address_book,
            last_warn_error_log_rx,
            gbt,
            first_template_tip: Default::default(),
            initial_block_download_complete,
            #[cfg(test)]
            template_clock: None,
        };

        // run the process queue
        let rpc_tx_queue_task_handle = tokio::spawn(
            runner
                .run(mempool, read_state, latest_chain_tip, network)
                .in_current_span(),
        );

        (rpc_impl, rpc_tx_queue_task_handle)
    }

    /// Records the first template served on the current best tip publication, then converts
    /// `template` into the RPC response.
    fn served_block_template(&self, template: BlockTemplateResponse) -> GetBlockTemplateResponse {
        self.first_template_tip
            .record(&self.latest_chain_tip, template.previous_block_hash);
        template.into()
    }

    /// Evaluates or reads the monotonic initial block download completion latch.
    fn evaluate_initial_block_download_complete(
        &self,
        tip_pool_values_found: bool,
        latest_tip: Option<(Height, chrono::DateTime<Utc>)>,
        now: chrono::DateTime<Utc>,
    ) -> bool {
        self.initial_block_download_complete
            .is_complete_or_latch(|| {
                tip_pool_values_found
                    && is_initial_block_download_complete(
                        latest_tip,
                        &self.network,
                        self.debug_force_finished_sync,
                        &self.gbt.sync_status(),
                        now,
                    )
            })
    }

    /// Returns whether the initial block download latch has already transitioned to `true`.
    #[cfg(test)]
    pub(crate) fn is_ibd_latched(&self) -> bool {
        self.initial_block_download_complete.is_complete()
    }

    /// Reads wall time for template deadlines and serve-time timestamp validation.
    fn template_clock_now(&self) -> DateTime32 {
        #[cfg(test)]
        if let Some(clock) = &self.template_clock {
            return clock.load(std::sync::atomic::Ordering::SeqCst).into();
        }

        DateTime32::now()
    }

    /// Spawns a task that keeps a block template for the current chain tip precomputed, so
    /// `getblocktemplate` calls only validate the tip against the state instead of reading the
    /// mempool, selecting transactions, and building a coinbase transaction.
    ///
    /// The task also rebuilds the template when `mempool_changes` reports a newly verified
    /// transaction, and validates each template as a block proposal, so a solved template is
    /// not validated again when it is submitted.
    ///
    /// Returns `None` if mining isn't configured.
    pub fn spawn_block_template_updater(
        &self,
        mempool_changes: &MempoolTxSubscriber,
    ) -> Option<JoinHandle<()>> {
        let miner_params = self.gbt.miner_params()?.clone();
        let template_cache = self.gbt.template_cache()?.clone();

        // Subscribe before the updater starts, so its first template is validated too.
        let validate_templates = precompute::validate_templates(
            template_cache.subscribe(),
            self.network.clone(),
            self.gbt.block_verifier_router(),
            self.gbt.proposal_transactions().clone(),
            self.latest_chain_tip.clone(),
        );
        let update_templates = precompute::run(
            self.network.clone(),
            miner_params,
            self.gbt.coinbase_cache(),
            template_cache,
            self.mempool.clone(),
            mempool_changes.subscribe(),
            self.read_state.clone(),
            self.latest_chain_tip.clone(),
            self.gbt.sync_status(),
        );

        Some(tokio::spawn(
            async move {
                // The validation only ends with the task, so the task ends with the updater.
                tokio::select! {
                    () = update_templates => {}
                    () = validate_templates => {}
                }
            }
            .in_current_span(),
        ))
    }

    /// Returns the block template that [`Self::spawn_block_template_updater()`] keeps precomputed,
    /// if it extends the current chain tip, and if it isn't the template the client already has.
    ///
    /// The precomputed template's mempool transactions can be a few seconds old, which only costs
    /// the miner the fees of the transactions that arrived in the meantime, and the next call picks
    /// them up. But it always extends the current tip, so miners never work on a chain that Zebra
    /// has already seen a block for.
    ///
    /// A long polling client waits here until the updater publishes a template it doesn't have
    /// yet, the chain tip changes, or its timestamp range expires during this request.
    ///
    /// # Correctness
    ///
    /// Long polling must not fall through to the synchronous path below while this cache is
    /// serving. That path derives its own long poll ID from a fresh state and mempool read, so
    /// with two independent ID sources neither side ever matches the other: the client alternates
    /// between a cached template and a freshly built one, each call returning immediately, and it
    /// never waits. Its work is cancelled on every response, so it mines nothing.
    ///
    /// Returns `None` if there is no updater task, if it hasn't caught up with a recent chain tip
    /// change, or if the chain tip channel closed.
    async fn precomputed_block_template(
        &self,
        client_long_poll_id: Option<LongPollId>,
        long_poll_started: DateTime32,
    ) -> Option<BlockTemplateResponse> {
        let cache = self.gbt.template_cache()?;

        // Skip the tip read when there's nothing to serve: without an updater task, every request
        // builds its own template anyway.
        if cache.is_empty() {
            return None;
        }

        // Subscribe before the first read below. A template published between reading the cache
        // and waiting on it would otherwise be marked seen and skipped, and the only other wakes
        // are a chain tip change and `max_time`, neither of which fires when the mempool alone
        // changes: the caller would wait out the updater's backstop on a template it has already
        // been told about.
        let mut template_changes = cache.subscribe();

        // Clone the chain tip once, and mark the current tip seen: a receiver created fresh on
        // every iteration reports the tip it was created with as a change, so waiting on it would
        // return immediately and spin this loop instead of parking it.
        let mut tip_change = self.latest_chain_tip.clone();
        tip_change.mark_best_tip_seen();

        loop {
            let template = self.precomputed_template_for_state_tip(cache).await?;

            let is_client_template = Some(template.long_poll_id) == client_long_poll_id;
            let now = self.template_clock_now();
            let max_time_reached =
                long_poll_started <= template.max_time && now > template.max_time;

            if !is_client_template || max_time_reached {
                let mut template = (*template).clone();
                template.submit_old = client_long_poll_id.as_ref().map(|old_long_poll_id| {
                    now <= template.max_time && template.long_poll_id.submit_old(old_long_poll_id)
                });

                return Some(template);
            }

            // The client is long polling on exactly this template, so wait for a reason to send
            // another one.
            let max_time = template.max_time;

            // `max_time` is inclusive. Wait until the clock passes it, not for the template's
            // original time range again: cached `cur_time` may already be several seconds old.
            // If it was already expired when polling began, wait for changed work instead of
            // repeatedly notifying the miner (or waking this loop every second).
            let duration_until_max_time = max_time.saturating_duration_since(now);
            let wait_for_max_time =
                tokio::time::sleep(duration_until_max_time.to_std() + Duration::from_secs(1));

            tokio::select! {
                biased;

                tip_changed = tip_change.best_tip_changed() => {
                    // A closed chain tip channel means Zebra is shutting down.
                    tip_changed.ok()?;
                }

                () = template_changes.changed() => {}

                // Recheck wall time after waking: the monotonic timer cannot detect clock changes.
                () = wait_for_max_time, if long_poll_started <= max_time => {}
            }
        }
    }

    /// Returns the precomputed template, if it extends the tip the state has committed.
    ///
    /// Waits up to [`precompute::new_tip_timeout()`] for the updater task to catch up with a recent
    /// tip change, re-reading the tip every time it publishes.
    async fn precomputed_template_for_state_tip(
        &self,
        cache: &precompute::TemplateCache,
    ) -> Option<Arc<BlockTemplateResponse>> {
        // Subscribe before the first read below, so a template published while this call is
        // deciding what to do with the previous one still wakes it.
        let mut template_changes = cache.subscribe();

        // Falling back to an on-demand build costs a shielded coinbase proof per request, so a
        // shielded miner address waits longer for the updater than a transparent one.
        let timeout = precompute::new_tip_timeout(self.gbt.miner_params()?);

        tokio::time::timeout(timeout, async move {
            loop {
                // The state publishes committed blocks before updating `latest_chain_tip`.
                // Read its tip on every cache publication, including after a wait, so neither
                // a lagging tip channel nor a tip snapshot from before the wait admits stale work.
                let ReadResponse::Tip(Some((_, tip_hash))) = self
                    .read_state
                    .clone()
                    .oneshot(ReadRequest::Tip)
                    .await
                    .ok()?
                else {
                    return None;
                };

                if let Some(template) =
                    cache.template_for_tip(tip_hash, &self.network, self.template_clock_now())
                {
                    return Some(template);
                }

                template_changes.changed().await;
            }
        })
        .await
        .ok()
        .flatten()
    }

    /// Returns a reference to the configured network.
    pub fn network(&self) -> &Network {
        &self.network
    }

    /// Sets the estimated end of support height reported by the `getdeprecationinfo` RPC.
    ///
    /// When unset, or set to `None`, `getdeprecationinfo` omits the `end_of_service` object.
    pub fn with_end_of_support_height(mut self, end_of_support_height: Option<Height>) -> Self {
        self.end_of_support_height = end_of_support_height;
        self
    }

    /// Sets the shielded pool freezes, which default to the built-in freeze heights of the
    /// network.
    ///
    /// `getblockchaininfo` reports them, and block templates have no component in a frozen pool.
    /// Call this before spawning the block template updater.
    pub fn with_shielded_pool_freezes(
        mut self,
        shielded_pool_freezes: ShieldedPoolFreezes,
    ) -> Self {
        self.shielded_pool_freezes = shielded_pool_freezes;
        self.gbt = self.gbt.with_shielded_pool_freezes(shielded_pool_freezes);
        self
    }

    /// Sets the maximum number of results the `getaddresstxids` and `getaddressutxos` RPCs return.
    #[cfg(test)]
    pub(crate) fn with_max_address_query_results(
        mut self,
        max_address_query_results: usize,
    ) -> Self {
        self.max_address_query_results = max_address_query_results;
        self
    }

    async fn get_raw_transaction_bytes(
        &self,
        txid: transaction::Hash,
    ) -> Result<GetRawTransactionResponse> {
        match self
            .read_state
            .clone()
            .oneshot(zebra_state::ReadRequest::AnyChainRawTransaction(txid))
            .await
            .map_misc_error()?
        {
            zebra_state::ReadResponse::RawTransaction(Some(hex)) => {
                Ok(GetRawTransactionResponse::Raw(hex))
            }
            zebra_state::ReadResponse::RawTransaction(None) => {
                Err("Transaction not found in mempool or best chain")
                    .map_error(server::error::LegacyCode::InvalidAddressOrKey)
            }
            _ => unreachable!("unmatched response to an `AnyChainRawTransaction` request"),
        }
    }

    async fn fetch_treestate_header(
        &self,
        hash_or_height: HashOrHeight,
    ) -> Result<(Arc<block::Header>, block::Hash, Height)> {
        let header_response = match self
            .read_state
            .clone()
            .ready()
            .and_then(|service| service.call(zebra_state::ReadRequest::BlockHeader(hash_or_height)))
            .await
        {
            Ok(response) => response,
            // `ReadStateService` signals an unknown header with this message rather than an
            // `Option`; preserve operational and corruption errors as `LegacyCode::Misc` (-1).
            Err(error) if error.to_string() == "block hash or height not found" => {
                // Reference for the legacy error code:
                // <https://github.com/zcash/zcash/blob/99ad6fdc3a549ab510422820eea5e5ce9f60a5fd/src/rpc/blockchain.cpp#L629>
                return Err(BLOCK_NOT_IN_MAIN_CHAIN)
                    .map_error(server::error::LegacyCode::InvalidParameter);
            }
            Err(error) => return Err(error).map_misc_error(),
        };
        let zebra_state::ReadResponse::BlockHeader {
            header,
            hash,
            height,
            ..
        } = header_response
        else {
            unreachable!("unmatched response to a BlockHeader request");
        };

        Ok((header, hash, height))
    }

    async fn fetch_active_pool_treestate(
        &self,
        upgrade: consensus::NetworkUpgrade,
        height: Height,
        request: zebra_state::ReadRequest,
        extract: fn(zebra_state::ReadResponse) -> Option<(Vec<u8>, Vec<u8>)>,
    ) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        if !self.network.is_nu_active(upgrade, height.into()) {
            return Ok(None);
        }

        let response = self
            .read_state
            .clone()
            .ready()
            .and_then(|service| service.call(request))
            .await
            .map_misc_error()?;

        let Some(treestate) = extract(response) else {
            return Err(BLOCK_NOT_IN_MAIN_CHAIN)
                .map_error(server::error::LegacyCode::InvalidParameter);
        };

        Ok(Some(treestate))
    }
}

#[async_trait]
impl<Mempool, State, ReadState, Tip, AddressBook, BlockVerifierRouter, SyncStatus> RpcServer
    for RpcImpl<Mempool, State, ReadState, Tip, AddressBook, BlockVerifierRouter, SyncStatus>
where
    Mempool: MempoolService,
    State: StateService,
    ReadState: ReadStateService,
    Tip: ChainTip + Clone + Send + Sync + 'static,
    AddressBook: AddressBookPeers + Clone + Send + Sync + 'static,
    BlockVerifierRouter: BlockVerifierService,
    SyncStatus: ChainSyncStatus + Clone + Send + Sync + 'static,
{
    async fn get_info(&self) -> Result<GetInfoResponse> {
        let version = GetInfoResponse::version_from_string(&self.build_version)
            .expect("invalid version string");

        let connections = read_address_book(&self.address_book, |book| {
            book.recently_live_peers(Utc::now()).len()
        })
        .await?;

        let last_error_recorded = self.last_warn_error_log_rx.borrow().clone();
        let (last_error_log, _level, last_error_log_time) = last_error_recorded.unwrap_or((
            GetInfoResponse::default().errors,
            tracing::Level::INFO,
            Utc::now(),
        ));

        let tip_height = self
            .latest_chain_tip
            .best_tip_height()
            .unwrap_or(Height::MIN);
        let testnet = self.network.is_a_test_network();

        // This field is behind the `ENABLE_WALLET` feature flag in zcashd:
        // https://github.com/zcash/zcash/blob/v6.1.0/src/rpc/misc.cpp#L113
        // However it is not documented as optional:
        // https://github.com/zcash/zcash/blob/v6.1.0/src/rpc/misc.cpp#L70
        // For compatibility, we keep the field in the response, but always return 0.
        let pay_tx_fee = 0.0;

        let relay_fee = zebra_chain::transaction::zip317::MIN_MEMPOOL_TX_FEE_RATE as f64
            / (zebra_chain::amount::COIN as f64);
        let difficulty =
            chain_tip_difficulty(self.network.clone(), self.read_state.clone(), true).await?;

        let response = GetInfoResponse {
            version,
            build: self.build_version.clone(),
            subversion: self.user_agent.clone(),
            protocol_version: zebra_network::constants::CURRENT_NETWORK_PROTOCOL_VERSION.0,
            blocks: tip_height.0,
            connections,
            proxy: None,
            difficulty,
            testnet,
            pay_tx_fee,
            relay_fee,
            errors: last_error_log,
            errors_timestamp: last_error_log_time.timestamp(),
        };

        Ok(response)
    }

    async fn get_deprecation_info(&self) -> Result<GetDeprecationInfoResponse> {
        let end_of_service = self
            .end_of_support_height
            // End of support is only enforced on Mainnet, and the zcashd-compatible response
            // omits `end_of_service` on other networks, even if a height was configured.
            .filter(|_| self.network == Network::Mainnet)
            .map(|end_of_support_height| {
                // Estimate the halt time from the current tip and target block spacing. If the
                // tip is not available yet, fall back to the highest compiled-in checkpoint,
                // which is close to the network tip at release time.
                let tip_height = self
                    .latest_chain_tip
                    .best_tip_height()
                    .unwrap_or_else(|| self.network.checkpoint_list().max_height());
                let estimated_time = Utc::now()
                    .timestamp()
                    .saturating_add(
                        NetworkUpgrade::duration_between_heights(
                            &self.network,
                            tip_height,
                            end_of_support_height,
                        )
                        .num_seconds(),
                    )
                    .saturating_sub(END_OF_SERVICE_ESTIMATE_SAFETY_MARGIN)
                    .max(0);

                EndOfService {
                    block_height: end_of_support_height.0,
                    estimated_time,
                }
            });

        Ok(GetDeprecationInfoResponse { end_of_service })
    }

    #[allow(clippy::unwrap_in_result)]
    async fn get_blockchain_info(&self) -> Result<GetBlockchainInfoResponse> {
        let network = &self.network;

        let (usage_info_rsp, tip_pool_values_rsp, chain_tip_difficulty) = {
            use zebra_state::ReadRequest::*;
            let state_call = |request| self.read_state.clone().oneshot(request);
            tokio::join!(
                state_call(UsageInfo),
                state_call(TipPoolValues),
                chain_tip_difficulty(network.clone(), self.read_state.clone(), true)
            )
        };

        // The fallback tip below has no balances, so it has no NSM value balance either.
        let tip_pool_values_found = tip_pool_values_rsp.is_ok();
        let (size_on_disk, (tip_height, tip_hash), value_balance, difficulty) = {
            use zebra_state::ReadResponse::*;

            let UsageInfo(size_on_disk) = usage_info_rsp.map_misc_error()? else {
                unreachable!("unmatched response to a UsageInfo request")
            };

            let (tip, value_balance) = match tip_pool_values_rsp {
                Ok(TipPoolValues {
                    tip_height,
                    tip_hash,
                    value_balance,
                }) => ((tip_height, tip_hash), value_balance),
                Ok(_) => unreachable!("unmatched response to a TipPoolValues request"),
                Err(_) => ((Height::MIN, network.genesis_hash()), Default::default()),
            };

            let difficulty = chain_tip_difficulty?;

            (size_on_disk, tip, value_balance, difficulty)
        };

        let now = Utc::now();
        let latest_tip = self.latest_chain_tip.best_tip_height_and_block_time();
        let initial_block_download_complete =
            self.evaluate_initial_block_download_complete(tip_pool_values_found, latest_tip, now);
        let (estimated_height, verification_progress) = estimated_height_and_progress(
            initial_block_download_complete,
            self.debug_force_finished_sync,
            tip_pool_values_found,
            tip_height,
            latest_tip,
            network,
            now,
        );

        // `upgrades` object
        //
        // Get the network upgrades in height order, like `zcashd`.
        let mut upgrades = IndexMap::new();
        for (activation_height, network_upgrade) in network.full_activation_list() {
            // Zebra defines network upgrades based on incompatible consensus rule changes,
            // but zcashd defines them based on ZIPs.
            //
            // All the network upgrades with a consensus branch ID are the same in Zebra and zcashd.
            if let Some(branch_id) = network_upgrade.branch_id() {
                // zcashd's RPC seems to ignore Disabled network upgrades, so Zebra does too.
                let status = if tip_height >= activation_height {
                    NetworkUpgradeStatus::Active
                } else {
                    NetworkUpgradeStatus::Pending
                };

                let upgrade = NetworkUpgradeInfo {
                    name: network_upgrade,
                    activation_height,
                    status,
                };
                upgrades.insert(ConsensusBranchIdHex(branch_id), upgrade);
            }
        }

        // `consensus` object
        let next_block_height =
            (tip_height + 1).expect("valid chain tips are a lot less than Height::MAX");
        let consensus = TipConsensusBranch {
            chain_tip: ConsensusBranchIdHex(
                NetworkUpgrade::current(network, tip_height)
                    .branch_id()
                    .unwrap_or(ConsensusBranchId::RPC_MISSING_ID),
            ),
            next_block: ConsensusBranchIdHex(
                NetworkUpgrade::current(network, next_block_height)
                    .branch_id()
                    .unwrap_or(ConsensusBranchId::RPC_MISSING_ID),
            ),
        };

        let response = GetBlockchainInfoResponse {
            chain: network.bip70_network_name(),
            blocks: tip_height,
            initial_block_download_complete,
            best_block_hash: tip_hash,
            estimated_height,
            chain_supply: GetBlockchainInfoBalance::chain_supply(value_balance),
            value_pools: GetBlockchainInfoBalance::value_pools(value_balance, None),
            nsm_value_balance: tip_pool_values_found.then(|| {
                nsm_value_balance_entry(network, tip_height, value_balance.nsm_amount(), None)
            }),
            upgrades,
            consensus,
            headers: tip_height,
            difficulty,
            verification_progress,
            // TODO: store work in the finalized state for each height (#7109)
            chain_work: 0,
            pruned: false,
            size_on_disk,
            // TODO: Investigate whether this needs to be implemented (it's sprout-only in zcashd)
            commitments: 0,
            shielded_pool_freezes: self.shielded_pool_freezes.iter().collect(),
        };

        Ok(response)
    }

    async fn get_address_balance(
        &self,
        address_strings: GetAddressBalanceRequest,
    ) -> Result<GetAddressBalanceResponse> {
        let ValidAddresses { transparent, pq } =
            address_strings.valid_addresses(self.network.kind())?;
        let chain_info = address_strings.chain_info();

        let mut requests = Vec::new();
        if reads_transparent_index(&address_strings, &transparent, &pq, chain_info) {
            requests.push(ReadRequest::AddressBalance(transparent));
        }
        if !pq.is_empty() {
            requests.push(ReadRequest::PqKeyBalance(pq));
        }

        // Any state error fails the call, so a wallet never reads a zero balance as "no funds".
        let mut total = GetAddressBalanceResponse::default();
        let (responses, tip) = read_at_one_tip(&self.read_state, requests).await?;
        for response in responses {
            match response {
                ReadResponse::AddressBalance {
                    balance, received, ..
                }
                | ReadResponse::PqKeyBalance {
                    balance, received, ..
                } => {
                    // Each balance is at most the money supply, so the sum of two balances
                    // fits in a `u64`.
                    total.balance += u64::from(balance);
                    total.received = total.received.saturating_add(received);
                }
                _ => unreachable!("Unexpected response from state service: {response:?}"),
            }
        }

        if !chain_info {
            return Ok(total);
        }

        let (height, hash) = tip.ok_or_misc_error("No blocks in state")?;
        Ok(total.with_chain_info(hash, height))
    }

    // TODO: use HexData or GetRawTransaction::Bytes to handle the transaction data argument
    async fn send_raw_transaction(
        &self,
        raw_transaction_hex: String,
        _allow_high_fees: Option<bool>,
    ) -> Result<SendRawTransactionResponse> {
        let mempool = self.mempool.clone();
        let queue_sender = self.queue_sender.clone();

        // Reference for the legacy error code:
        // <https://github.com/zcash/zcash/blob/99ad6fdc3a549ab510422820eea5e5ce9f60a5fd/src/rpc/rawtransaction.cpp#L1259-L1260>
        let raw_transaction_bytes = Vec::from_hex(raw_transaction_hex)
            .map_error(server::error::LegacyCode::Deserialization)?;
        let mut undecoded_bytes = raw_transaction_bytes.as_slice();
        let raw_transaction = Transaction::zcash_deserialize(&mut undecoded_bytes)
            .map_error(server::error::LegacyCode::Deserialization)?;
        if !undecoded_bytes.is_empty() {
            return Err(SerializationError::Parse(
                "trailing bytes after transaction",
            ))
            .map_error(server::error::LegacyCode::Deserialization);
        }

        let transaction_hash = raw_transaction.hash();

        // send transaction to the rpc queue, ignore any error.
        let raw_transaction = Arc::new(raw_transaction);
        let unmined_transaction = UnminedTx::from(raw_transaction.clone());
        let _ = queue_sender.send(unmined_transaction);

        let transaction_parameter = mempool::Gossip::Tx(raw_transaction.into());
        let request = mempool::Request::Queue(vec![transaction_parameter]);

        let response = mempool.oneshot(request).await.map_misc_error()?;

        let mut queue_results = match response {
            mempool::Response::Queued(results) => results,
            _ => unreachable!("incorrect response variant from mempool service"),
        };

        assert_eq!(
            queue_results.len(),
            1,
            "mempool service returned more results than expected"
        );

        let queue_result = queue_results
            .pop()
            .expect("there should be exactly one item in Vec")
            .inspect_err(|err| tracing::debug!("sent transaction to mempool: {:?}", &err))
            .map_misc_error()?
            .await
            .map_misc_error()?;

        tracing::debug!("sent transaction to mempool: {:?}", &queue_result);

        queue_result
            .map(|_| SendRawTransactionResponse(transaction_hash))
            // Reference for the legacy error code:
            // <https://github.com/zcash/zcash/blob/99ad6fdc3a549ab510422820eea5e5ce9f60a5fd/src/rpc/rawtransaction.cpp#L1290-L1301>
            // Note that this error code might not exactly match the one returned by zcashd
            // since zcashd's error code selection logic is more granular. We'd need to
            // propagate the error coming from the verifier to be able to return more specific
            // error codes.
            .map_error(server::error::LegacyCode::Verify)
    }

    // # Performance
    //
    // `lightwalletd` calls this RPC with verosity 1 for its initial sync of 2 million blocks, the
    // performance of this RPC with verbosity 1 significantly affects `lightwalletd`s sync time.
    async fn get_block(
        &self,
        hash_or_height: String,
        verbosity: Option<u8>,
    ) -> Result<GetBlockResponse> {
        let verbosity = verbosity.unwrap_or(1);
        let network = self.network.clone();

        let hash_or_height =
            HashOrHeight::new(&hash_or_height, self.latest_chain_tip.best_tip_height())
                // Reference for the legacy error code:
                // <https://github.com/zcash/zcash/blob/99ad6fdc3a549ab510422820eea5e5ce9f60a5fd/src/rpc/blockchain.cpp#L629>
                .map_error(server::error::LegacyCode::InvalidParameter)?;

        if verbosity == 0 {
            let request = zebra_state::ReadRequest::RawBlock(hash_or_height);
            let response = self
                .read_state
                .clone()
                .oneshot(request)
                .await
                .map_misc_error()?;

            match response {
                zebra_state::ReadResponse::RawBlock(Some(block)) => {
                    Ok(GetBlockResponse::Raw(block))
                }
                zebra_state::ReadResponse::RawBlock(None) => {
                    Err("Block not found").map_error(server::error::LegacyCode::InvalidParameter)
                }
                _ => unreachable!("unmatched response to a block request"),
            }
        } else if matches!(verbosity, 1..=3) {
            // Reuse the already-resolved `hash_or_height` (rather than the
            // caller-supplied string) so `get_block_header` resolves to the same
            // block this call resolved above, even for tip-relative inputs like a
            // negative height. Resolving the caller string a second time here would
            // re-sample the best chain at a different instant and could pick a
            // different block after a reorg or tip advance. See issue #10550.
            let get_block_header_result: Result<GetBlockHeaderResponse> = self
                .get_block_header(hash_or_height.to_string(), Some(true))
                .await;

            let GetBlockHeaderResponse::Object(block_header) = get_block_header_result? else {
                panic!("must return Object")
            };

            let BlockHeaderObject {
                hash,
                confirmations,
                height,
                version,
                merkle_root,
                block_commitments,
                final_sapling_root,
                sapling_tree_size,
                time,
                nonce,
                solution,
                bits,
                difficulty,
                previous_block_hash,
                next_block_hash,
            } = *block_header;

            // # Concurrency
            //
            // We look up by block hash so the hash, transaction IDs, and confirmations
            // are consistent. Bind every follow-up read to the resolved block hash
            // rather than the caller-supplied hash-or-height, so a reorg between the
            // header lookup and these reads cannot mix block A's header with block B's
            // contents. See issue #10550.
            let hash_or_height = hash.into();
            let transactions_request = match verbosity {
                1 => zebra_state::ReadRequest::TransactionIdsForBlock(hash_or_height),
                2 | 3 => zebra_state::ReadRequest::BlockAndSize(hash_or_height),
                _other => panic!("get_block_header_fut should be none"),
            };

            // Confirmations is `-1` when the resolved header is no longer on the
            // best chain. Avoid panicking on `try_into()` in the verbosity-2 path,
            // and label such transactions as not in the active chain.
            let in_active_chain = confirmations >= 0;

            // Verbosity 3 adds each input's prevout and the transaction fee, resolved from the
            // outputs spent by this block in the best chain. Fetch them before the `futs` batch
            // below: issuing this read while those requests are in flight would contend with them
            // for a bounded `read_state` buffer's slot and deadlock, because `futs` is not polled
            // while this future is awaited. A spent output not found in the best chain is absent
            // from the map, so its input gets no `prevout` and its transaction gets no `fee`.
            let spent_outputs = if verbosity == 3 {
                let response = self
                    .read_state
                    .clone()
                    .oneshot(zebra_state::ReadRequest::SpentOutputs(hash_or_height))
                    .await
                    .map_misc_error()?;
                let zebra_state::ReadResponse::SpentOutputs(spent_outputs) = response else {
                    unreachable!("unmatched response to a SpentOutputs request");
                };
                spent_outputs.unwrap_or_default()
            } else {
                HashMap::new()
            };

            let requests = vec![
                // Get transaction IDs from the transaction index by block hash
                //
                // # Concurrency
                //
                // A block's transaction IDs are never modified, so all possible responses are
                // valid. Clients that query block heights must be able to handle chain forks,
                // including getting transaction IDs from any chain fork.
                transactions_request,
                // Orchard trees
                zebra_state::ReadRequest::OrchardTree(hash_or_height),
                // Ironwood trees
                zebra_state::ReadRequest::IronwoodTree(hash_or_height),
                // Block info
                zebra_state::ReadRequest::BlockInfo(previous_block_hash.into()),
                zebra_state::ReadRequest::BlockInfo(hash_or_height),
            ];

            let mut futs = FuturesOrdered::new();

            for request in requests {
                futs.push_back(self.read_state.clone().oneshot(request));
            }

            let tx_ids_response = futs.next().await.expect("`futs` should not be empty");
            let (tx, size): (Vec<_>, Option<usize>) = match tx_ids_response.map_misc_error()? {
                zebra_state::ReadResponse::TransactionIdsForBlock(tx_ids) => (
                    tx_ids
                        .ok_or_misc_error("block not found")?
                        .iter()
                        .map(|tx_id| GetBlockTransaction::Hash(*tx_id))
                        .collect(),
                    None,
                ),
                zebra_state::ReadResponse::BlockAndSize(block_and_size) => {
                    let (block, size) = block_and_size.ok_or_misc_error("Block not found")?;
                    let block_time = block.header.time;

                    let mut transactions = Vec::with_capacity(block.transactions.len());
                    for tx in block.transactions.iter() {
                        let mut object = TransactionObject::from_transaction(
                            tx.clone(),
                            Some(height),
                            Some(confirmations),
                            &network,
                            Some(block_time),
                            Some(hash),
                            Some(in_active_chain),
                            tx.hash(),
                        );

                        if verbosity == 3 {
                            object.add_prevouts(tx, &spent_outputs, &network);
                        }

                        transactions.push(GetBlockTransaction::Object(Box::new(object)));
                    }
                    (transactions, Some(size))
                }
                _ => unreachable!("unmatched response to a transaction_ids_for_block request"),
            };

            let orchard_tree_response = futs.next().await.expect("`futs` should not be empty");
            let zebra_state::ReadResponse::OrchardTree(orchard_tree) =
                orchard_tree_response.map_misc_error()?
            else {
                unreachable!("unmatched response to a OrchardTree request");
            };

            let nu5_activation = NetworkUpgrade::Nu5.activation_height(&network);

            // This could be `None` if there's a chain reorg between state queries.
            let orchard_tree = orchard_tree.ok_or_misc_error("missing Orchard tree")?;

            let final_orchard_root = match nu5_activation {
                Some(activation_height) if height >= activation_height => {
                    Some(orchard_tree.root().into())
                }
                _other => None,
            };

            let sapling = SaplingTrees {
                size: sapling_tree_size,
            };

            let orchard_tree_size = orchard_tree.count();
            let orchard = OrchardTrees {
                size: orchard_tree_size,
            };

            let ironwood_tree_response = futs.next().await.expect("`futs` should not be empty");
            let zebra_state::ReadResponse::IronwoodTree(ironwood_tree) =
                ironwood_tree_response.map_misc_error()?
            else {
                unreachable!("unmatched response to an IronwoodTree request");
            };

            // This could be `None` if there's a chain reorg between state queries. Before NU6.3 the
            // Ironwood tree is empty (size 0).
            let ironwood_tree = ironwood_tree.ok_or_misc_error("missing Ironwood tree")?;
            let ironwood = IronwoodTrees {
                size: ironwood_tree.count(),
            };

            let trees = GetBlockTrees {
                sapling,
                orchard,
                ironwood,
            };

            let block_info_response = futs.next().await.expect("`futs` should not be empty");
            let zebra_state::ReadResponse::BlockInfo(prev_block_info) =
                block_info_response.map_misc_error()?
            else {
                unreachable!("unmatched response to a BlockInfo request");
            };
            let block_info_response = futs.next().await.expect("`futs` should not be empty");
            let zebra_state::ReadResponse::BlockInfo(block_info) =
                block_info_response.map_misc_error()?
            else {
                unreachable!("unmatched response to a BlockInfo request");
            };

            // The balances before the genesis block are zero. For other blocks, the parent's
            // balances can be missing if a reorg occurs between the two reads. In that case, the
            // change is not known, so the response does not include it.
            let delta = block_info.as_ref().and_then(|d| {
                let value_pools = d.value_pools().constrain::<NegativeAllowed>().ok()?;
                let prev_value_pools = match prev_block_info {
                    Some(prev) => prev.value_pools().constrain::<NegativeAllowed>().ok()?,
                    None if previous_block_hash == GENESIS_PREVIOUS_BLOCK_HASH => {
                        ValueBalance::<NegativeAllowed>::zero()
                    }
                    None => return None,
                };
                (value_pools - prev_value_pools).ok()
            });
            let size = size.or(block_info.as_ref().map(|d| d.size() as usize));

            Ok(GetBlockResponse::Object(Box::new(BlockObject {
                hash,
                confirmations,
                height: Some(height),
                version: Some(version),
                merkle_root: Some(merkle_root),
                time: Some(time),
                nonce: Some(nonce),
                solution: Some(solution),
                bits: Some(bits),
                difficulty: Some(difficulty),
                n_tx: tx.len(),
                tx,
                trees,
                chain_supply: block_info
                    .as_ref()
                    .map(|d| GetBlockchainInfoBalance::chain_supply(*d.value_pools())),
                nsm_value_balance: block_info.as_ref().map(|d| {
                    nsm_value_balance_entry(
                        &network,
                        height,
                        d.value_pools().nsm_amount(),
                        delta.map(|delta| delta.nsm_amount()),
                    )
                }),
                value_pools: block_info
                    .map(|d| GetBlockchainInfoBalance::value_pools(*d.value_pools(), delta)),
                size: size.map(|size| size as i64),
                block_commitments: Some(block_commitments),
                final_sapling_root: Some(final_sapling_root),
                final_orchard_root,
                previous_block_hash: Some(previous_block_hash),
                next_block_hash,
            })))
        } else {
            Err("invalid verbosity value").map_error(server::error::LegacyCode::InvalidParameter)
        }
    }

    async fn get_block_header(
        &self,
        hash_or_height: String,
        verbose: Option<bool>,
    ) -> Result<GetBlockHeaderResponse> {
        let verbose = verbose.unwrap_or(true);
        let network = self.network.clone();

        let hash_or_height =
            HashOrHeight::new(&hash_or_height, self.latest_chain_tip.best_tip_height())
                // Reference for the legacy error code:
                // <https://github.com/zcash/zcash/blob/99ad6fdc3a549ab510422820eea5e5ce9f60a5fd/src/rpc/blockchain.cpp#L629>
                .map_error(server::error::LegacyCode::InvalidParameter)?;
        let zebra_state::ReadResponse::BlockHeader {
            header,
            hash,
            height,
            next_block_hash,
        } = self
            .read_state
            .clone()
            .oneshot(zebra_state::ReadRequest::BlockHeader(hash_or_height))
            .await
            .map_err(|_| "block height not in best chain")
            .map_error(
                // ## Compatibility with `zcashd`.
                //
                // Since this function is reused by getblock(), we return the errors
                // expected by it (they differ whether a hash or a height was passed).
                if hash_or_height.hash().is_some() {
                    server::error::LegacyCode::InvalidAddressOrKey
                } else {
                    server::error::LegacyCode::InvalidParameter
                },
            )?
        else {
            panic!("unexpected response to BlockHeader request")
        };

        let response = if !verbose {
            GetBlockHeaderResponse::Raw(HexData(header.zcash_serialize_to_vec().map_misc_error()?))
        } else {
            // Bind follow-up reads to the resolved block hash so the SaplingTree
            // and Depth lookups are taken from the same chain view as the header.
            // Using the caller-supplied `hash_or_height` here would re-sample the
            // best chain and could mix a header from block A with a Sapling tree
            // from block B at the same height. See issue #10550.
            let zebra_state::ReadResponse::SaplingTree(sapling_tree) = self
                .read_state
                .clone()
                .oneshot(zebra_state::ReadRequest::SaplingTree(hash.into()))
                .await
                .map_misc_error()?
            else {
                panic!("unexpected response to SaplingTree request")
            };

            // This could be `None` if there's a chain reorg between state queries.
            let sapling_tree = sapling_tree.ok_or_misc_error("missing Sapling tree")?;

            let zebra_state::ReadResponse::Depth(depth) = self
                .read_state
                .clone()
                .oneshot(zebra_state::ReadRequest::Depth(hash))
                .await
                .map_misc_error()?
            else {
                panic!("unexpected response to SaplingTree request")
            };

            // From <https://zcash.github.io/rpc/getblock.html>
            // TODO: Deduplicate const definition, consider refactoring this to avoid duplicate logic
            const NOT_IN_BEST_CHAIN_CONFIRMATIONS: i64 = -1;

            // Confirmations are one more than the depth.
            // Depth is limited by height, so it will never overflow an i64.
            let confirmations = depth
                .map(|depth| i64::from(depth) + 1)
                .unwrap_or(NOT_IN_BEST_CHAIN_CONFIRMATIONS);

            let mut nonce = *header.nonce;
            nonce.reverse();

            let sapling_activation = NetworkUpgrade::Sapling.activation_height(&network);
            let sapling_tree_size = sapling_tree.count();
            let final_sapling_root: [u8; 32] =
                if sapling_activation.is_some() && height >= sapling_activation.unwrap() {
                    let mut root: [u8; 32] = sapling_tree.root().into();
                    root.reverse();
                    root
                } else {
                    [0; 32]
                };

            let difficulty = header.difficulty_threshold.relative_to_network(&network);

            let block_commitments = match header.commitment(&network, height).expect(
                "Unexpected failure while parsing the blockcommitments field in get_block_header",
            ) {
                Commitment::PreSaplingReserved(bytes) => bytes,
                Commitment::FinalSaplingRoot(_) => final_sapling_root,
                Commitment::ChainHistoryActivationReserved => [0; 32],
                Commitment::ChainHistoryRoot(root) => root.bytes_in_display_order(),
                Commitment::ChainHistoryBlockTxAuthCommitment(hash) => {
                    hash.bytes_in_display_order()
                }
            };

            let block_header = BlockHeaderObject {
                hash,
                confirmations,
                height,
                version: header.version,
                merkle_root: header.merkle_root,
                block_commitments,
                final_sapling_root,
                sapling_tree_size,
                time: header.time.timestamp(),
                nonce,
                solution: header.solution,
                bits: header.difficulty_threshold,
                difficulty,
                previous_block_hash: header.previous_block_hash,
                next_block_hash,
            };

            GetBlockHeaderResponse::Object(Box::new(block_header))
        };

        Ok(response)
    }

    fn get_best_block_hash(&self) -> Result<GetBlockHashResponse> {
        self.latest_chain_tip
            .best_tip_hash()
            .map(GetBlockHashResponse)
            .ok_or_misc_error("No blocks in state")
    }

    fn get_best_block_height_and_hash(&self) -> Result<GetBlockHeightAndHashResponse> {
        self.latest_chain_tip
            .best_tip_height_and_hash()
            .map(|(height, hash)| GetBlockHeightAndHashResponse { height, hash })
            .ok_or_misc_error("No blocks in state")
    }

    async fn get_mempool_info(&self) -> Result<GetMempoolInfoResponse> {
        let mut mempool = self.mempool.clone();

        let response = mempool
            .ready()
            .and_then(|service| service.call(mempool::Request::QueueStats))
            .await
            .map_misc_error()?;

        if let mempool::Response::QueueStats {
            size,
            bytes,
            usage,
            fully_notified,
        } = response
        {
            Ok(GetMempoolInfoResponse {
                size,
                bytes,
                usage,
                fully_notified,
            })
        } else {
            unreachable!("unexpected response to QueueStats request")
        }
    }

    async fn get_raw_mempool(&self, verbose: Option<bool>) -> Result<GetRawMempoolResponse> {
        #[allow(unused)]
        let verbose = verbose.unwrap_or(false);

        use zebra_chain::block::MAX_BLOCK_BYTES;

        let mut mempool = self.mempool.clone();

        let request = if verbose {
            mempool::Request::FullTransactions
        } else {
            mempool::Request::TransactionIds
        };

        // `zcashd` doesn't check if it is synced to the tip here, so we don't either.
        let response = mempool
            .ready()
            .and_then(|service| service.call(request))
            .await
            .map_misc_error()?;

        match response {
            mempool::Response::FullTransactions {
                mut transactions,
                transaction_dependencies,
                last_seen_tip_hash: _,
            } => {
                if verbose {
                    let transactions_by_id = transactions
                        .iter()
                        .map(|unmined_tx| (unmined_tx.transaction.id.mined_id(), unmined_tx))
                        .collect::<HashMap<_, _>>();
                    let map = transactions
                        .iter()
                        .map(|unmined_tx| {
                            (
                                unmined_tx.transaction.id.mined_id().encode_hex(),
                                get_raw_mempool::MempoolObject::from_verified_unmined_tx(
                                    unmined_tx,
                                    &transactions_by_id,
                                    &transaction_dependencies,
                                ),
                            )
                        })
                        .collect::<HashMap<_, _>>();
                    Ok(GetRawMempoolResponse::Verbose(map))
                } else {
                    // Sort transactions in descending order by fee/size, using
                    // hash in serialized byte order as a tie-breaker. Note that
                    // this is only done in not verbose because in verbose mode
                    // a dictionary is returned, where order does not matter.
                    transactions.sort_by_cached_key(|tx| {
                        // zcashd uses modified fee here but Zebra doesn't currently
                        // support prioritizing transactions
                        cmp::Reverse((
                            i64::from(tx.miner_fee) as u128 * MAX_BLOCK_BYTES as u128
                                / tx.transaction.size as u128,
                            // transaction hashes are compared in their serialized byte-order.
                            tx.transaction.id.mined_id(),
                        ))
                    });
                    let tx_ids: Vec<String> = transactions
                        .iter()
                        .map(|unmined_tx| unmined_tx.transaction.id.mined_id().encode_hex())
                        .collect();

                    Ok(GetRawMempoolResponse::TxIds(tx_ids))
                }
            }

            mempool::Response::TransactionIds(unmined_transaction_ids) => {
                let mut tx_ids: Vec<String> = unmined_transaction_ids
                    .iter()
                    .map(|id| id.mined_id().encode_hex())
                    .collect();

                // Sort returned transaction IDs in numeric/string order.
                tx_ids.sort();

                Ok(GetRawMempoolResponse::TxIds(tx_ids))
            }

            _ => unreachable!("unmatched response to a transactionids request"),
        }
    }

    async fn get_raw_transaction(
        &self,
        txid: String,
        verbose: Option<u8>,
        block_hash: Option<String>,
    ) -> Result<GetRawTransactionResponse> {
        let mut mempool = self.mempool.clone();
        let verbose = verbose.unwrap_or(0) != 0;

        // Reference for the legacy error code:
        // <https://github.com/zcash/zcash/blob/99ad6fdc3a549ab510422820eea5e5ce9f60a5fd/src/rpc/rawtransaction.cpp#L544>
        let txid = transaction::Hash::from_hex(txid)
            .map_error(server::error::LegacyCode::InvalidAddressOrKey)?;

        // Check the mempool first.
        if block_hash.is_none() {
            match mempool
                .ready()
                .and_then(|service| {
                    service.call(mempool::Request::TransactionsByMinedId([txid].into()))
                })
                .await
                .map_misc_error()?
            {
                mempool::Response::Transactions(txns) => {
                    if let Some(tx) = txns.first() {
                        return Ok(if verbose {
                            GetRawTransactionResponse::Object(Box::new(
                                TransactionObject::from_transaction(
                                    tx.transaction.clone(),
                                    None,
                                    None,
                                    &self.network,
                                    None,
                                    None,
                                    Some(false),
                                    txid,
                                ),
                            ))
                        } else {
                            let hex = tx.transaction.clone().into();
                            GetRawTransactionResponse::Raw(hex)
                        });
                    }
                }

                _ => unreachable!("unmatched response to a `TransactionsByMinedId` request"),
            };
        }

        let caller_block_context = if let Some(block_hash) = block_hash {
            let block_hash = block::Hash::from_hex(block_hash)
                .map_error(server::error::LegacyCode::InvalidAddressOrKey)?;
            match self
                .read_state
                .clone()
                .oneshot(zebra_state::ReadRequest::AnyChainTransactionIdsForBlock(
                    block_hash.into(),
                ))
                .await
                .map_misc_error()?
            {
                zebra_state::ReadResponse::AnyChainTransactionIdsForBlock(tx_ids) => {
                    let (ids, in_best_chain) = tx_ids.ok_or_error(
                        server::error::LegacyCode::InvalidAddressOrKey,
                        "block not found",
                    )?;

                    ids.iter().find(|id| **id == txid).ok_or_error(
                        server::error::LegacyCode::InvalidAddressOrKey,
                        "txid not found",
                    )?;

                    Some((block_hash, in_best_chain))
                }
                _ => {
                    unreachable!("unmatched response to a `AnyChainTransactionIdsForBlock` request")
                }
            }
        } else {
            None
        };

        // Serve raw transactions from the state's stored bytes, without deserializing them.
        if !verbose {
            return self.get_raw_transaction_bytes(txid).await;
        }

        // If the tx wasn't in the mempool, check the state.
        match self
            .read_state
            .clone()
            .oneshot(zebra_state::ReadRequest::AnyChainTransaction(txid))
            .await
            .map_misc_error()?
        {
            zebra_state::ReadResponse::AnyChainTransaction(Some(tx)) => Ok(
                if let Some((caller_block_hash, in_best_chain)) = caller_block_context {
                    // Use the caller-provided block context to avoid TOCTOU races
                    // between the validation query and the transaction fetch.
                    let (raw_tx, height, confirmations, block_time) = match &tx {
                        AnyTx::Mined(mined) if in_best_chain => (
                            mined.tx.clone(),
                            Some(mined.height),
                            Some(mined.confirmations.into()),
                            Some(mined.block_time),
                        ),
                        _ => {
                            let raw_tx: Arc<Transaction> = tx.into();
                            (raw_tx, None, None, None)
                        }
                    };

                    GetRawTransactionResponse::Object(Box::new(
                        TransactionObject::from_transaction(
                            raw_tx,
                            height,
                            confirmations,
                            &self.network,
                            block_time,
                            Some(caller_block_hash),
                            Some(in_best_chain),
                            txid,
                        ),
                    ))
                } else {
                    match tx {
                        AnyTx::Mined(tx) => {
                            let block_hash = match self
                                .read_state
                                .clone()
                                .oneshot(zebra_state::ReadRequest::BestChainBlockHash(tx.height))
                                .await
                                .map_misc_error()?
                            {
                                zebra_state::ReadResponse::BlockHash(block_hash) => block_hash,
                                _ => {
                                    unreachable!(
                                        "unmatched response to a `BestChainBlockHash` request"
                                    )
                                }
                            };

                            GetRawTransactionResponse::Object(Box::new(
                                TransactionObject::from_transaction(
                                    tx.tx.clone(),
                                    Some(tx.height),
                                    Some(tx.confirmations.into()),
                                    &self.network,
                                    // TODO: Performance gain:
                                    // https://github.com/ZcashFoundation/zebra/pull/9458#discussion_r2059352752
                                    Some(tx.block_time),
                                    block_hash,
                                    Some(true),
                                    txid,
                                ),
                            ))
                        }
                        AnyTx::Side((tx, block_hash)) => GetRawTransactionResponse::Object(
                            Box::new(TransactionObject::from_transaction(
                                tx.clone(),
                                None,
                                None,
                                &self.network,
                                None,
                                Some(block_hash),
                                Some(false),
                                txid,
                            )),
                        ),
                    }
                },
            ),

            zebra_state::ReadResponse::AnyChainTransaction(None) => {
                Err("Transaction not found in mempool or best chain")
                    .map_error(server::error::LegacyCode::InvalidAddressOrKey)
            }

            _ => unreachable!("unmatched response to a `Transaction` read request"),
        }
    }

    async fn z_get_treestate(&self, hash_or_height: String) -> Result<GetTreestateResponse> {
        let hash_or_height =
            HashOrHeight::new(&hash_or_height, self.latest_chain_tip.best_tip_height())
                // Reference for the legacy error code:
                // <https://github.com/zcash/zcash/blob/99ad6fdc3a549ab510422820eea5e5ce9f60a5fd/src/rpc/blockchain.cpp#L629>
                .map_error(server::error::LegacyCode::InvalidParameter)?;

        // Fetch the block header referenced by [`hash_or_height`] from the state.
        //
        // # Concurrency
        //
        // For consistency, this lookup must be performed first, then all the other lookups must
        // be based on the hash. The tree lookups check every chain, so a reorg that moves the
        // block onto a side chain after this lookup can't make its treestate disappear. If the
        // block is invalidated, or reorged away and pruned, before the tree lookups, they find
        // nothing, and the request fails as if the block were missing.
        //
        let (header, hash, height) = self.fetch_treestate_header(hash_or_height).await?;

        let time = u32::try_from(header.time.timestamp())
            .expect("timestamps of valid blocks always fit into u32");

        let sapling = self
            .fetch_active_pool_treestate(
                consensus::NetworkUpgrade::Sapling,
                height,
                zebra_state::ReadRequest::AnyChainSaplingTree(hash),
                |response| match response {
                    zebra_state::ReadResponse::SaplingTree(tree) => {
                        tree.map(|t| (t.to_rpc_bytes(), t.root().bytes_in_display_order().to_vec()))
                    }
                    _ => unreachable!("unmatched response to a Sapling tree request"),
                },
            )
            .await?;
        let (sapling_tree, sapling_root) =
            sapling.map_or((None, None), |(tree, root)| (Some(tree), Some(root)));

        let orchard = self
            .fetch_active_pool_treestate(
                consensus::NetworkUpgrade::Nu5,
                height,
                zebra_state::ReadRequest::AnyChainOrchardTree(hash),
                |response| match response {
                    zebra_state::ReadResponse::OrchardTree(tree) => {
                        tree.map(|t| (t.to_rpc_bytes(), t.root().bytes_in_display_order().to_vec()))
                    }
                    _ => unreachable!("unmatched response to an Orchard tree request"),
                },
            )
            .await?;
        let (orchard_tree, orchard_root) =
            orchard.map_or((None, None), |(tree, root)| (Some(tree), Some(root)));

        let ironwood = self
            .fetch_active_pool_treestate(
                consensus::NetworkUpgrade::Nu6_3,
                height,
                zebra_state::ReadRequest::AnyChainIronwoodTree(hash),
                |response| match response {
                    zebra_state::ReadResponse::IronwoodTree(tree) => {
                        tree.map(|t| (t.to_rpc_bytes(), t.root().bytes_in_display_order().to_vec()))
                    }
                    _ => unreachable!("unmatched response to an Ironwood tree request"),
                },
            )
            .await?;
        // Only present from NU6.3, so pre-NU6.3 responses keep the sprout/sapling/orchard shape.
        let ironwood = ironwood
            .map(|(tree, root)| Treestate::new(trees::Commitments::new(Some(root), Some(tree))));

        Ok(GetTreestateResponse::new(
            hash,
            height,
            time,
            // We can't currently return Sprout data because we don't store it for
            // old heights.
            None,
            Treestate::new(trees::Commitments::new(sapling_root, sapling_tree)),
            Treestate::new(trees::Commitments::new(orchard_root, orchard_tree)),
            ironwood,
        ))
    }

    async fn z_get_subtrees_by_index(
        &self,
        pool: String,
        start_index: NoteCommitmentSubtreeIndex,
        limit: Option<NoteCommitmentSubtreeIndex>,
    ) -> Result<GetSubtreesByIndexResponse> {
        let mut read_state = self.read_state.clone();

        const POOL_LIST: &[&str] = &["sapling", "orchard", "ironwood"];

        if pool == "sapling" {
            let request = zebra_state::ReadRequest::SaplingSubtrees { start_index, limit };
            let response = read_state
                .ready()
                .and_then(|service| service.call(request))
                .await
                .map_misc_error()?;

            let subtrees = match response {
                zebra_state::ReadResponse::SaplingSubtrees(subtrees) => subtrees,
                _ => unreachable!("unmatched response to a subtrees request"),
            };

            let subtrees = subtrees
                .values()
                .map(|subtree| SubtreeRpcData {
                    root: subtree.root.to_bytes().encode_hex(),
                    end_height: subtree.end_height,
                })
                .collect();

            Ok(GetSubtreesByIndexResponse {
                pool,
                start_index,
                subtrees,
            })
        } else if pool == "orchard" {
            let request = zebra_state::ReadRequest::OrchardSubtrees { start_index, limit };
            let response = read_state
                .ready()
                .and_then(|service| service.call(request))
                .await
                .map_misc_error()?;

            let subtrees = match response {
                zebra_state::ReadResponse::OrchardSubtrees(subtrees) => subtrees,
                _ => unreachable!("unmatched response to a subtrees request"),
            };

            let subtrees = subtrees
                .values()
                .map(|subtree| SubtreeRpcData {
                    root: subtree.root.encode_hex(),
                    end_height: subtree.end_height,
                })
                .collect();

            Ok(GetSubtreesByIndexResponse {
                pool,
                start_index,
                subtrees,
            })
        } else if pool == "ironwood" {
            let request = zebra_state::ReadRequest::IronwoodSubtrees { start_index, limit };
            let response = read_state
                .ready()
                .and_then(|service| service.call(request))
                .await
                .map_misc_error()?;

            let subtrees = match response {
                zebra_state::ReadResponse::IronwoodSubtrees(subtrees) => subtrees,
                _ => unreachable!("unmatched response to a subtrees request"),
            };

            // Ironwood reuses the Orchard note type, so the subtree root is encoded like Orchard's.
            let subtrees = subtrees
                .values()
                .map(|subtree| SubtreeRpcData {
                    root: subtree.root.encode_hex(),
                    end_height: subtree.end_height,
                })
                .collect();

            Ok(GetSubtreesByIndexResponse {
                pool,
                start_index,
                subtrees,
            })
        } else {
            Err(ErrorObject::owned(
                server::error::LegacyCode::Misc.into(),
                format!("invalid pool name, must be one of: {POOL_LIST:?}").as_str(),
                None::<()>,
            ))
        }
    }

    async fn get_address_tx_ids(
        &self,
        request: GetAddressTxIdsRequest,
    ) -> Result<GetAddressTxIdsResponse> {
        const MAX_ADDRESS_TX_IDS_TIP_RETRIES: usize = 3;

        let latest_chain_tip = self.latest_chain_tip.clone();

        let ValidAddresses { transparent, pq } = request.valid_addresses(self.network.kind())?;
        let transparent = reads_transparent_index(&request, &transparent, &pq, request.chain_info)
            .then_some(&transparent);
        let mut tip_height = best_chain_tip_height(&latest_chain_tip)?;

        // Ask each index for one more than the cap, so an oversized result can be detected.
        let cap = self.max_address_query_results;
        let max_entries = Some(cap.saturating_add(1));

        let mut snapshot = None;
        for _ in 0..=MAX_ADDRESS_TX_IDS_TIP_RETRIES {
            let query_range =
                build_address_tx_ids_query_range(request.start, request.end, tip_height)?;
            let (tx_ids, tip) = read_address_tx_ids(
                &self.read_state,
                transparent,
                &pq,
                query_range.clone(),
                max_entries,
            )
            .await?;

            // Re-check clamping against the exact snapshot tip before checking the result cap,
            // so a stale clamp from a moving tip isn't rejected for hitting too many results.
            if let Some(snapshot_height) =
                stale_address_tx_ids_tip_height(request.start, request.end, &query_range, tip)?
            {
                tip_height = snapshot_height;
                continue;
            }

            snapshot = Some((tx_ids, tip));
            break;
        }

        let (tx_ids, tip) = snapshot
            .ok_or_misc_error("state tip changed repeatedly during getaddresstxids query")?;

        // Each answer holds the first matches in chain order, so the merged map holds more
        // than `cap` transactions exactly when more than `cap` transactions match.
        if tx_ids.len() > cap {
            return Err(format!(
                "more than {cap} transactions match; narrow the height range"
            ))
            .map_error(server::error::LegacyCode::InvalidParameter);
        }

        let txids = tx_ids.values().map(ToString::to_string).collect();

        if !request.chain_info {
            return Ok(GetAddressTxIdsResponse::TxIds(txids));
        }

        let (height, hash) = tip.ok_or_misc_error("No blocks in state")?;

        Ok(GetAddressTxIdsResponse::TxIdsAndChainInfo(
            GetAddressTxIdsResponseObject {
                txids,
                hash,
                height,
            },
        ))
    }

    async fn get_address_utxos(
        &self,
        utxos_request: GetAddressUtxosRequest,
    ) -> Result<GetAddressUtxosResponse> {
        let ValidAddresses { transparent, pq } =
            utxos_request.valid_addresses(self.network.kind())?;

        // Clamp rather than error: a start height above the chain selects nothing, which is
        // already what the request means.
        let start_height = Height(
            u32::try_from(utxos_request.start_height)
                .unwrap_or(u32::MAX)
                .min(Height::MAX.0),
        );
        let height_range = start_height..=Height::MAX;
        // Cast is safe: `usize` is at least 32 bits on all supported platforms.
        let requested_entries = utxos_request.max_entries as usize;
        let cap = self.max_address_query_results;
        if requested_entries > cap {
            return Err(format!("maxEntries must be at most {cap}"))
                .map_error(server::error::LegacyCode::InvalidParameter);
        }

        // Without `maxEntries`, ask for one more than the cap, so an oversized result can be detected.
        let max_entries = if requested_entries > 0 {
            requested_entries
        } else {
            cap.saturating_add(1)
        };

        let mut requests = Vec::new();
        if reads_transparent_index(&utxos_request, &transparent, &pq, utxos_request.chain_info) {
            requests.push(ReadRequest::UtxosByAddresses {
                addresses: transparent,
                height_range: height_range.clone(),
                max_entries: Some(max_entries),
            });
        }
        if !pq.is_empty() {
            requests.push(ReadRequest::UtxosByPqKeys {
                keys: pq,
                height_range,
                max_entries: Some(max_entries),
            });
        }

        let mut utxos = None;
        let mut pq_utxos = None;
        let (responses, tip) = read_at_one_tip(&self.read_state, requests).await?;
        for response in responses {
            match response {
                ReadResponse::AddressUtxos(answer) => utxos = Some(answer),
                ReadResponse::PqKeyUtxos(answer) => pq_utxos = Some(answer),
                _ => unreachable!("unmatched response to a UTXOs request"),
            }
        }

        let mut response_utxos = vec![];
        let mut last_output_location = OutputLocation::from_usize(Height(0), 0, 0);

        for utxo_data in utxos.iter().flat_map(|utxos| utxos.utxos()) {
            let address = utxo_data.0;
            let txid = *utxo_data.1;
            let height = utxo_data.2.height();
            let output_index = utxo_data.2.output_index();
            let script = utxo_data.3.lock_script.clone();
            let satoshis = u64::from(utxo_data.3.value);

            let output_location = *utxo_data.2;
            // Check that the returned UTXOs are in chain order.
            assert!(
                output_location > last_output_location,
                "UTXOs were not in chain order:\n\
                     {output_location:?} {address:?} {txid:?} was after:\n\
                     {last_output_location:?}",
            );

            let entry = Utxo {
                address: address.into(),
                txid,
                output_index,
                script,
                satoshis,
                height,
            };
            response_utxos.push((output_location, entry));

            last_output_location = output_location;
        }

        let network = self.network.kind();
        for (output, txid, location) in pq_utxos.iter().flat_map(|utxos| utxos.utxos()) {
            let address = pq_address::encode_lock(network, &output.lock).expect(
                "the state returns coins locked to the requested keys, \
                 and every key that a lookup string names has format 0",
            );
            let entry = Utxo {
                address: UtxoAddress::Pq(address),
                txid: *txid,
                output_index: location.output_index(),
                // A PQ coin has no script.
                script: transparent::Script::new(&[]),
                satoshis: u64::from(output.value()),
                height: location.height(),
            };
            response_utxos.push((*location, entry));
        }

        // Both answers are in chain order, and a legacy output never shares a location with a
        // PQ output, so sorting by location merges them in chain order. Each answer holds the
        // first `max_entries` matches, so the first `max_entries` merged outputs are the first
        // `max_entries` matches of both kinds.
        response_utxos.sort_by_key(|(location, _)| *location);
        response_utxos.truncate(max_entries);

        if response_utxos.len() > cap {
            return Err(format!(
                "more than {cap} unspent outputs match; page with startHeight and maxEntries"
            ))
            .map_error(server::error::LegacyCode::InvalidParameter);
        }

        let response_utxos = response_utxos.into_iter().map(|(_, entry)| entry).collect();

        if !utxos_request.chain_info {
            Ok(GetAddressUtxosResponse::Utxos(response_utxos))
        } else {
            let (height, hash) = tip.ok_or_misc_error("No blocks in state")?;

            Ok(GetAddressUtxosResponse::UtxosAndChainInfo(
                GetAddressUtxosResponseObject {
                    utxos: response_utxos,
                    hash,
                    height,
                },
            ))
        }
    }

    fn stop(&self) -> Result<String> {
        #[cfg(not(target_os = "windows"))]
        if self.network.is_regtest() {
            match nix::sys::signal::raise(nix::sys::signal::SIGINT) {
                Ok(_) => Ok("Zebra server stopping".to_string()),
                Err(error) => Err(ErrorObject::owned(
                    ErrorCode::InternalError.code(),
                    format!("Failed to shut down: {error}").as_str(),
                    None::<()>,
                )),
            }
        } else {
            Err(ErrorObject::borrowed(
                ErrorCode::MethodNotFound.code(),
                "stop is only available on regtest networks",
                None,
            ))
        }
        #[cfg(target_os = "windows")]
        Err(ErrorObject::borrowed(
            ErrorCode::MethodNotFound.code(),
            "stop is not available in windows targets",
            None,
        ))
    }

    fn get_block_count(&self) -> Result<u32> {
        best_chain_tip_height(&self.latest_chain_tip).map(|height| height.0)
    }

    async fn get_block_hash(&self, index: i32) -> Result<GetBlockHashResponse> {
        let mut read_state = self.read_state.clone();
        let latest_chain_tip = self.latest_chain_tip.clone();

        // TODO: look up this height as part of the state request?
        let tip_height = best_chain_tip_height(&latest_chain_tip)?;

        let height = height_from_signed_int(index, tip_height)?;

        let request = zebra_state::ReadRequest::BestChainBlockHash(height);
        let response = read_state
            .ready()
            .and_then(|service| service.call(request))
            .await
            .map_error(server::error::LegacyCode::default())?;

        match response {
            zebra_state::ReadResponse::BlockHash(Some(hash)) => Ok(GetBlockHashResponse(hash)),
            zebra_state::ReadResponse::BlockHash(None) => Err(ErrorObject::borrowed(
                server::error::LegacyCode::InvalidParameter.into(),
                "Block not found",
                None,
            )),
            _ => unreachable!("unmatched response to a block request"),
        }
    }

    async fn get_block_template(
        &self,
        parameters: Option<GetBlockTemplateParameters>,
    ) -> Result<GetBlockTemplateResponse> {
        let long_poll_started = self.template_clock_now();

        use types::get_block_template::{
            check_parameters, check_synced_to_tip, fetch_chain_info, fetch_mempool_transactions,
            nsm_value_balance_for_next_block, validate_block_proposal,
            zip317::select_mempool_transactions,
        };

        // Clone Services
        let mempool = self.mempool.clone();
        let mut latest_chain_tip = self.latest_chain_tip.clone();
        let sync_status = self.gbt.sync_status();
        let read_state = self.read_state.clone();

        if let Some(HexData(block_proposal_bytes)) = parameters
            .as_ref()
            .and_then(GetBlockTemplateParameters::block_proposal_data)
        {
            return validate_block_proposal(
                self.gbt.block_verifier_router(),
                read_state,
                block_proposal_bytes,
                &self.network,
                latest_chain_tip,
                sync_status,
                self.gbt.proposal_transactions(),
            )
            .await;
        }

        // To implement long polling correctly, we split this RPC into multiple phases.
        check_parameters(&parameters)?;

        let client_long_poll_id = parameters.as_ref().and_then(|params| params.long_poll_id);

        let miner_params = self
            .gbt
            .miner_params()
            .ok_or_error(0, "miner parameters are required for get_block_template")?;

        // - Precomputed template
        //
        // Serve the template that the block template updater task keeps ready, as long as it
        // extends the current chain tip.
        check_synced_to_tip(&self.network, latest_chain_tip.clone(), sync_status.clone())?;

        if let Some(template) = self
            .precomputed_block_template(client_long_poll_id, long_poll_started)
            .await
        {
            return Ok(self.served_block_template(template));
        }

        // - Checks and fetches that can change during long polling
        //
        // The loop returns the server long poll ID, which should be different to the client one.
        let (server_long_poll_id, chain_info, mempool_txs, mempool_tx_deps, submit_old) = loop {
            // Check if we are synced to the tip.
            // The result of this check can change during long polling.
            //
            // Optional TODO:
            // - add `async changed()` method to ChainSyncStatus (like `ChainTip`)
            check_synced_to_tip(&self.network, latest_chain_tip.clone(), sync_status.clone())?;
            // TODO: return an error if we have no peers, like `zcashd` does,
            //       and add a developer config that mines regardless of how many peers we have.
            // https://github.com/zcash/zcash/blob/6fdd9f1b81d3b228326c9826fa10696fc516444b/src/miner.cpp#L865-L880

            // We're just about to fetch state data, then maybe wait for any changes.
            // Mark all the changes before the fetch as seen.
            // Changes are also ignored in any clones made after the mark.
            latest_chain_tip.mark_best_tip_seen();

            // Fetch the state data and local time for the block template:
            // - if the tip block hash changes, we must return from long polling,
            // - if the local clock changes on testnet, we might return from long polling
            //
            // A timestamp range expiring during this request also ends the long poll, even if
            // the tip and mempool have not changed. Already-expired work must wait for a change.
            let chain_info @ zebra_state::GetBlockTemplateChainInfo {
                tip_hash,
                tip_height,
                max_time,
                cur_time,
                ..
            } = fetch_chain_info(read_state.clone()).await?;

            // Fetch the mempool data for the block template:
            // - if the mempool transactions change, we might return from long polling.
            //
            // If the chain fork has just changed, miners want to get the new block as fast
            // as possible, rather than wait for transactions to re-verify. This increases
            // miner profits (and any delays can cause chain forks). So we don't wait between
            // the chain tip changing and getting mempool transactions.
            //
            // Optional TODO:
            // - add a `MempoolChange` type with an `async changed()` method (like `ChainTip`)
            let Some((mempool_txs, mempool_tx_deps)) =
                fetch_mempool_transactions(mempool.clone(), tip_hash)
                    .await?
                    // If the mempool and state responses are out of sync:
                    // - if we are not long polling, omit mempool transactions from the template,
                    // - if we are long polling, continue to the next iteration of the loop to make fresh state and mempool requests.
                    .or_else(|| client_long_poll_id.is_none().then(Default::default))
            else {
                continue;
            };

            // - Long poll ID calculation
            let server_long_poll_id = LongPollInput::new(
                tip_height,
                tip_hash,
                max_time,
                mempool_txs.iter().map(|tx| tx.transaction.id),
            )
            .generate_id();

            // Recheck after the reads: a forward clock correction can expire a live range.
            // Only notify if it was still valid when this request started, otherwise miners
            // repeatedly receive the same expired long poll ID and immediately poll again.
            let now = self.template_clock_now();
            let max_time_reached =
                client_long_poll_id.is_some() && long_poll_started <= max_time && now > max_time;

            // The loop finishes if:
            // - the client didn't pass a long poll ID,
            // - the server long poll ID is different to the client long poll ID, or
            // - the timestamp range expired during this request.
            if Some(&server_long_poll_id) != client_long_poll_id.as_ref() || max_time_reached {
                // Expired work cannot be retained, even when only the mempool changed the ID.
                let submit_old = client_long_poll_id.as_ref().map(|old_long_poll_id| {
                    now <= max_time && server_long_poll_id.submit_old(old_long_poll_id)
                });

                break (
                    server_long_poll_id,
                    chain_info,
                    mempool_txs,
                    mempool_tx_deps,
                    submit_old,
                );
            }

            // - Polling wait conditions
            //
            // TODO: when we're happy with this code, split it into a function.
            //
            // Periodically check the mempool for changes.
            //
            // Optional TODO:
            // Remove this polling wait if we switch to using futures to detect sync status
            // and mempool changes.
            let wait_for_mempool_request =
                tokio::time::sleep(Duration::from_secs(MEMPOOL_LONG_POLL_INTERVAL));

            // Return immediately if the chain tip has changed.
            // The clone preserves the seen status of the chain tip.
            let mut wait_for_new_tip = latest_chain_tip.clone();
            let wait_for_new_tip = wait_for_new_tip.best_tip_changed();

            // `max_time` is inclusive. Use wall time, not the captured and clamped cur_time,
            // so time spent building or a clock adjustment cannot extend the long poll.
            let duration_until_max_time = max_time.saturating_duration_since(now);
            let wait_for_max_time =
                tokio::time::sleep(duration_until_max_time.to_std() + Duration::from_secs(1));

            // Optional TODO:
            // `zcashd` generates the next coinbase transaction while waiting for changes.
            // The coinbase value depends on the selected transactions, so this needs
            // further analysis to check if it actually saves us any time.

            tokio::select! {
                // Poll the futures in the listed order, for efficiency.
                // We put the most frequent conditions first.
                biased;

                // This timer elapses every few seconds
                _elapsed = wait_for_mempool_request => {
                    tracing::debug!(
                        ?max_time,
                        ?cur_time,
                        ?server_long_poll_id,
                        ?client_long_poll_id,
                        MEMPOOL_LONG_POLL_INTERVAL,
                        "checking for a new mempool change after waiting a few seconds"
                    );
                }

                _ = wait_for_new_tip => {
                    // Serve the template that the updater task precomputed for the new tip, so the
                    // miner doesn't waste any effort extending the shorter chain. Otherwise, loop
                    // around to build a template for the new tip from the state and the mempool.
                    if let Some(template) = self
                        .precomputed_block_template(client_long_poll_id, long_poll_started)
                        .await
                    {
                        return Ok(self.served_block_template(template));
                    }
                }

                // The max time does not elapse during normal operation on mainnet,
                // and it rarely elapses on testnet.
                () = wait_for_max_time, if long_poll_started <= max_time => {
                    // This log is very rare so it's ok to be info.
                    tracing::info!(
                        ?max_time,
                        ?cur_time,
                        ?server_long_poll_id,
                        ?client_long_poll_id,
                        "rechecking long poll after the max time deadline"
                    );

                    // Recheck wall time in the next iteration in case the clock moved backwards.
                }
            }
        };

        // - Processing fetched data to create a transaction template
        //
        // Apart from random weighted transaction selection,
        // the template only depends on the previously fetched data.

        tracing::debug!(
            mempool_tx_hashes = ?mempool_txs
                .iter()
                .map(|tx| tx.transaction.id.mined_id())
                .collect::<Vec<_>>(),
            "selecting transactions for the template from the mempool"
        );

        let height = chain_info.tip_height.next().map_misc_error()?;
        let build_started = std::time::Instant::now();

        // Randomly select some mempool transactions.
        let coinbase_cache = self.gbt.coinbase_cache();
        let parent_nsm_value_balance = nsm_value_balance_for_next_block(&self.network, &chain_info);

        let mempool_txs = select_mempool_transactions(
            &self.network,
            height,
            miner_params,
            mempool_txs,
            mempool_tx_deps,
            Some(&coinbase_cache),
            parent_nsm_value_balance,
        )
        .map_misc_error()?;

        tracing::debug!(
            selected_mempool_tx_hashes = ?mempool_txs
                .iter()
                .map(|#[cfg(not(test))] tx, #[cfg(test)] (_, tx)| tx.transaction.id.mined_id())
                .collect::<Vec<_>>(),
            "selected transactions for the template from the mempool"
        );

        // Build from the fetched snapshot, then recheck the local-clock bound before serving.

        let template = BlockTemplateResponse::new_internal(
            &self.network,
            &coinbase_cache,
            miner_params,
            &chain_info,
            server_long_poll_id,
            mempool_txs,
            submit_old,
        )?;
        metrics::histogram!("rpc.getblocktemplate.build.duration_seconds")
            .record(build_started.elapsed().as_secs_f64());

        // Coinbase construction can take seconds. Recheck the whole advertised range after it,
        // just as the cache does, rather than returning timestamps invalidated by clock rollback.
        (template.max_time
            <= self
                .template_clock_now()
                .saturating_add(Duration32::from_hours(2)))
        .then(|| self.served_block_template(template))
        .ok_or_misc_error("local clock moved backwards while building the block template")
    }

    async fn submit_block(
        &self,
        HexData(block_bytes): HexData,
        _parameters: Option<SubmitBlockParameters>,
    ) -> Result<SubmitBlockResponse> {
        let mut block_verifier_router = self.gbt.block_verifier_router();

        // A solved block template has the transaction bytes of a block proposal that Zebra has
        // validated, so its transactions are already decoded. Large blocks decode their
        // transactions on Rayon, so keep that off the async executor.
        let block = match self
            .gbt
            .proposal_transactions()
            .block_with_validated_transactions(&block_bytes)
        {
            Some(block) => Ok(block),
            None => tokio::task::spawn_blocking(move || {
                Block::zcash_deserialize_parallel(&mut block_bytes.as_slice())
            })
            .await
            .map_misc_error()?,
        };
        let block: Block = match block {
            Ok(block) => block,
            Err(error) => {
                tracing::info!(
                    ?error,
                    "submit block failed: block bytes could not be deserialized into a structurally valid block"
                );

                return Ok(
                    SubmitBlockResponse::from(SubmitBlockErrorResponse::Rejected).with_metrics(),
                );
            }
        };

        let height = block
            .coinbase_height()
            .ok_or_error(0, "coinbase height not found")?;
        let block_hash = block.hash();

        // The request is boxed, so it can move to another task if it outlasts this call.
        let mut commit = Box::pin(async move {
            let response = block_verifier_router
                .ready()
                .await
                .map_err(|error| ErrorObject::owned(0, error.to_string(), None::<()>))?
                .call(zebra_consensus::Request::Commit(Arc::new(block)))
                .await;

            Ok::<_, ErrorObjectOwned>(response)
        });

        // The verifier doesn't answer for a block while its parent is being verified, or if its
        // parent never arrives.
        let Ok(block_verifier_router_response) =
            tokio::time::timeout(SUBMIT_BLOCK_TIMEOUT, &mut commit).await
        else {
            tracing::info!(
                ?block_hash,
                ?height,
                "submit block is still being verified, answering before it is committed"
            );

            // Dropping the request would stop the verification of a block that hasn't reached
            // the state yet. So it carries on in the background, and the block is announced
            // like any other mined block if it is committed.
            let gbt = self.gbt.clone();
            tokio::spawn(async move {
                if let Ok(Ok(Ok(hash))) =
                    tokio::time::timeout(SUBMIT_BLOCK_VERIFY_TIMEOUT, commit).await
                {
                    tracing::info!(?hash, ?height, "submit block accepted after its answer");

                    // The gossip task announces the block as a new chain tip if this fails.
                    let _ = gbt.advertise_mined_block(hash, height);
                }
            });

            return Ok(
                SubmitBlockResponse::from(SubmitBlockErrorResponse::Inconclusive).with_metrics(),
            );
        };

        let chain_error = match block_verifier_router_response? {
            // Currently, this match arm returns `null` (Accepted) for blocks committed
            // to any chain, but Accepted is only for blocks in the best chain.
            //
            // TODO (#5487):
            // - Inconclusive: check if the block is on a side-chain
            // The difference is important to miners, because they want to mine on the best chain.
            Ok(hash) => {
                tracing::info!(?hash, ?height, "submit block accepted");

                self.gbt
                    .advertise_mined_block(hash, height)
                    .map_error_with_prefix(0, "failed to send mined block to gossip task")?;

                return Ok(SubmitBlockResponse::Accepted.with_metrics());
            }

            // Turns BoxError into Result<VerifyChainError, BoxError>,
            // by downcasting from Any to VerifyChainError.
            Err(box_error) => {
                let error = box_error
                    .downcast::<RouterError>()
                    .map(|boxed_chain_error| *boxed_chain_error);

                tracing::info!(
                    ?error,
                    ?block_hash,
                    ?height,
                    "submit block failed verification"
                );

                error
            }
        };

        let response = match chain_error {
            Ok(source) if source.is_duplicate_request() => SubmitBlockErrorResponse::Duplicate,

            // Currently, these match arms return Reject for the older duplicate in a queue,
            // but queued duplicates should be DuplicateInconclusive.
            //
            // Optional TODO (#5487):
            // - DuplicateInconclusive: turn these non-finalized state duplicate block errors
            //   into BlockError enum variants, and handle them as DuplicateInconclusive:
            //   - "block already sent to be committed to the state"
            //   - "replaced by newer request"
            // - keep the older request in the queue,
            //   and return a duplicate error for the newer request immediately.
            //   This improves the speed of the RPC response.
            //
            // Checking the download queues and BlockVerifierRouter buffer for duplicates
            // might require architectural changes to Zebra, so we should only do it
            // if mining pools really need it.
            Ok(_verify_chain_error) => SubmitBlockErrorResponse::Rejected,

            // This match arm is currently unreachable, but if future changes add extra error types,
            // we want to turn them into `Rejected`.
            Err(_unknown_error_type) => SubmitBlockErrorResponse::Rejected,
        };

        Ok(SubmitBlockResponse::from(response).with_metrics())
    }

    async fn get_mining_info(&self) -> Result<GetMiningInfoResponse> {
        let network = self.network.clone();
        let mut read_state = self.read_state.clone();

        let chain_tip = self.latest_chain_tip.clone();
        let tip_height = chain_tip.best_tip_height().unwrap_or(Height(0)).0;

        let mut current_block_tx = None;
        if tip_height > 0 {
            let mined_tx_ids = chain_tip.best_tip_mined_transaction_ids();
            current_block_tx =
                (!mined_tx_ids.is_empty()).then(|| mined_tx_ids.len().saturating_sub(1));
        }

        let solution_rate_fut = self.get_network_sol_ps(None, None);
        // Get the current block size.
        let mut current_block_size = None;
        if tip_height > 0 {
            let request = zebra_state::ReadRequest::TipBlockSize;
            let response: zebra_state::ReadResponse = read_state
                .ready()
                .and_then(|service| service.call(request))
                .await
                .map_error(server::error::LegacyCode::default())?;
            current_block_size = match response {
                zebra_state::ReadResponse::TipBlockSize(Some(block_size)) => Some(block_size),
                _ => None,
            };
        }

        Ok(GetMiningInfoResponse::new_internal(
            tip_height,
            current_block_size,
            current_block_tx,
            network,
            solution_rate_fut.await?,
        ))
    }

    async fn get_network_sol_ps(
        &self,
        num_blocks: Option<i32>,
        height: Option<i32>,
    ) -> Result<u64> {
        // Default number of blocks is 120 if not supplied.
        let num_blocks = num_blocks.unwrap_or(DEFAULT_SOLUTION_RATE_WINDOW_SIZE);
        // State chooses a nonpositive count's averaging window after resolving the effective
        // height in the same chain snapshot, including future-height clamping and reorgs.
        let num_blocks = (num_blocks > 0)
            .then(|| usize::try_from(num_blocks).expect("positive i32 fits in usize"));
        let height = height.and_then(|height| height.try_into_height().ok());

        let mut read_state = self.read_state.clone();

        let request = ReadRequest::SolutionRate { num_blocks, height };

        let response = read_state
            .ready()
            .and_then(|service| service.call(request))
            .await
            .map_err(|error| ErrorObject::owned(0, error.to_string(), None::<()>))?;

        let solution_rate = match response {
            // zcashd returns a 0 rate when the calculation is invalid
            ReadResponse::SolutionRate(solution_rate) => solution_rate.unwrap_or(0),

            _ => unreachable!("unmatched response to a solution rate request"),
        };

        solution_rate.try_into().map_misc_error()
    }

    async fn get_network_info(&self) -> Result<GetNetworkInfoResponse> {
        let version = GetInfoResponse::version_from_string(&self.build_version)
            .expect("invalid version string");

        let subversion = self.user_agent.clone();

        let protocol_version = zebra_network::constants::CURRENT_NETWORK_PROTOCOL_VERSION.0;

        // TODO: return actual supported local services when Zebra exposes them
        let local_services = format!("{:016x}", PeerServices::NODE_NETWORK);

        // Deprecated: zcashd always returns 0.
        let timeoffset = 0;

        let connections = read_address_book(&self.address_book, |book| {
            book.recently_live_peers(Utc::now()).len()
        })
        .await?;

        // TODO: make `limited`, `reachable`, and `proxy` dynamic if Zebra supports network filtering
        let networks = vec![
            NetworkInfo::new("ipv4".to_string(), false, true, "".to_string(), false),
            NetworkInfo::new("ipv6".to_string(), false, true, "".to_string(), false),
            NetworkInfo::new("onion".to_string(), false, false, "".to_string(), false),
        ];

        let relay_fee = zebra_chain::transaction::zip317::MIN_MEMPOOL_TX_FEE_RATE as f64
            / (zebra_chain::amount::COIN as f64);

        // TODO: populate local addresses when Zebra supports exposing bound or advertised addresses
        let local_addresses = vec![];

        // TODO: return network-level warnings, if Zebra supports them in the future
        let warnings = "".to_string();

        let response = GetNetworkInfoResponse {
            version,
            subversion,
            protocol_version,
            local_services,
            timeoffset,
            connections,
            networks,
            relay_fee,
            local_addresses,
            warnings,
        };

        Ok(response)
    }

    async fn get_peer_info(&self) -> Result<Vec<PeerInfo>> {
        read_address_book(&self.address_book, |address_book| {
            address_book
                .recently_live_peers(chrono::Utc::now())
                .into_iter()
                .map(|meta_addr| {
                    let banscore = address_book.misbehavior_score(meta_addr.addr());
                    PeerInfo::from_meta_addr(meta_addr, banscore)
                })
                .collect()
        })
        .await
    }

    async fn ping(&self) -> Result<()> {
        tracing::debug!("Receiving ping request via RPC");

        // TODO: Send Message::Ping(nonce) to all connected peers,
        // and track response round-trip time for getpeerinfo's pingtime/pingwait fields.

        Ok(())
    }

    async fn validate_address(&self, raw_address: String) -> Result<ValidateAddressResponse> {
        let network = self.network.clone();

        validate_address(network, raw_address)
    }

    async fn z_validate_address(&self, raw_address: String) -> Result<ZValidateAddressResponse> {
        let network = self.network.clone();

        z_validate_address(network, raw_address)
    }

    async fn z_convert_tex(&self, address: String) -> Result<String> {
        use zcash_address::{ToAddress, ZcashAddress};
        use zebra_chain::{parameters::NetworkKind, primitives};

        let address = parse_zcash_address(&address)
            .ok()
            .and_then(|address| address.convert::<primitives::Address>().ok())
            // zcashd decodes against the active chain params, so a wrong-network address is
            // just "invalid". Testnet and Regtest share an encoding; only Mainnet differs.
            .filter(|address| {
                (address.network() == NetworkKind::Mainnet)
                    == (self.network.kind() == NetworkKind::Mainnet)
            })
            .ok_or("Invalid address")
            .map_error(server::error::LegacyCode::InvalidAddressOrKey)?;

        let primitives::Address::Transparent(Address::PayToPublicKeyHash { pub_key_hash, .. }) =
            address
        else {
            return Err("Address is not a transparent p2pkh address")
                .map_error(server::error::LegacyCode::InvalidParameter);
        };

        // Encode for the configured network, not the parsed address's network: Testnet and
        // Regtest share transparent address prefixes, so a `tm...` input always decodes as
        // Testnet, but their TEX HRPs differ (`textest` vs `texregtest`).
        //
        // Encode via `zcash_address`: `transparent::Address`'s `Display` impl Base58Check-encodes
        // the `Tex` variant with the P2PKH version bytes, which would yield a `t1...` string.
        Ok(ZcashAddress::from_tex(self.network.kind().into(), pub_key_hash).encode())
    }

    async fn get_standard_fee(&self) -> Result<GetStandardFeeResponse> {
        const VERSION: u32 = 0;

        // Wallets build transactions for the next block, which is the genesis block if the
        // state is empty.
        let next_block_height = match self.latest_chain_tip.best_tip_height() {
            Some(tip_height) => tip_height.next().map_misc_error()?,
            None => Height::MIN,
        };

        Ok(GetStandardFeeResponse::new(
            standard_fee(&self.network, next_block_height),
            VERSION,
        ))
    }

    async fn get_block_subsidy(&self, height: Option<u32>) -> Result<GetBlockSubsidyResponse> {
        let net = self.network.clone();

        let height = match height {
            Some(h) => {
                Height::try_from(h).map_error(server::error::LegacyCode::InvalidParameter)?
            }
            None => best_chain_tip_height(&self.latest_chain_tip)?,
        };

        // From the NSM reissuance height, the block subsidy depends on the NSM
        // value balance after the parent block, so it is only known up to the block after the
        // best chain tip.
        let subsidy = if zebra_chain::parameters::subsidy::nsm_reissuance_is_active(height, &net) {
            let parent_height = (height - 1).ok_or_misc_error("height 0 has no parent block")?;

            let zebra_state::ReadResponse::BlockInfo(parent_block_info) = self
                .read_state
                .clone()
                .oneshot(zebra_state::ReadRequest::BlockInfo(parent_height.into()))
                .await
                .map_misc_error()?
            else {
                unreachable!("unmatched response to a BlockInfo request")
            };

            let parent_chain_value_pools = *parent_block_info
                .ok_or_misc_error(
                    "the block subsidy is only known up to the block after the best chain tip \
                     from the NSM reissuance height",
                )?
                .value_pools();

            zebra_chain::parameters::subsidy::block_subsidy_with_parent_pools(
                height,
                &net,
                parent_chain_value_pools,
            )
            .map_misc_error()?
        } else {
            block_subsidy(height, &net).map_misc_error()?
        };

        let (mut lockbox_streams, mut funding_streams): (Vec<_>, Vec<_>) =
            funding_stream_values(height, &net, subsidy)
                .map_misc_error()?
                .into_iter()
                .partition(|(receiver, _)| lockbox_id(*receiver).is_some());

        lockbox_streams.sort_unstable_by_key(|(receiver, _)| lockbox_id(*receiver));

        let [lockbox_total, funding_streams_total] =
            [&lockbox_streams, &funding_streams].map(|streams| {
                streams
                    .iter()
                    .map(|&(_, amount)| amount)
                    .sum::<std::result::Result<Amount<_>, _>>()
                    .map(Zec::from)
                    .map_misc_error()
            });

        // Use the same funding stream order as zcashd
        funding_streams.sort_by_key(|(receiver, _funding_stream)| {
            ZCASHD_FUNDING_STREAM_ORDER
                .iter()
                .position(|zcashd_receiver| zcashd_receiver == receiver)
        });

        // NU6.1 and later minor upgrades keep the NU6 funding stream structure (ZIP 1015).
        let is_post_nu6 = NetworkUpgrade::current(&net, height) >= NetworkUpgrade::Nu6;

        // Format the funding streams and lockbox streams
        let [funding_streams, lockbox_streams] =
            [funding_streams, lockbox_streams].map(|streams| {
                streams
                    .into_iter()
                    .map(|(receiver, value)| {
                        let address = funding_stream_address(height, &net, receiver);
                        types::subsidy::FundingStream::new_internal(
                            is_post_nu6,
                            receiver,
                            value,
                            address,
                        )
                    })
                    .collect()
            });

        Ok(GetBlockSubsidyResponse {
            miner: miner_subsidy(height, &net, subsidy)
                .map_misc_error()?
                .into(),
            founders: founders_reward(&net, height).into(),
            funding_streams,
            lockbox_streams,
            funding_streams_total: funding_streams_total?,
            lockbox_total: lockbox_total?,
            total_block_subsidy: subsidy.into(),
        })
    }

    async fn get_difficulty(&self) -> Result<f64> {
        chain_tip_difficulty(self.network.clone(), self.read_state.clone(), false).await
    }

    async fn z_list_unified_receivers(
        &self,
        address: String,
    ) -> Result<ZListUnifiedReceiversResponse> {
        use zcash_address::unified::Container;

        let (network, .., unified_address) = zcash_address::unified::Address::decode(&address)
            .map_err(|error| ErrorObject::owned(0, error.to_string(), None::<()>))?;

        let mut p2pkh = None;
        let mut p2sh = None;
        let mut orchard = None;
        let mut sapling = None;

        for item in unified_address.items() {
            match item {
                zcash_address::unified::Receiver::Orchard(data) => {
                    Option::<orchard::Address>::from(orchard::Address::from_raw_address_bytes(
                        &data,
                    ))
                    .ok_or("Unified Address contains an invalid Orchard receiver")
                    .map_error(server::error::LegacyCode::InvalidParameter)?;

                    // `zcash_keys` encodes unified addresses as ZIP 316 Revision 2, but
                    // zcashd returns the Revision 0 (`u`-prefixed) encoding.
                    let addr = zcash_address::unified::Address::try_from_items(
                        zcash_address::unified::Revision::R0,
                        vec![zcash_address::unified::Uitem::Data(
                            zcash_address::unified::Receiver::Orchard(data),
                        )],
                    )
                    .expect("a single Orchard receiver is a valid Revision 0 unified address");
                    orchard = Some(addr.encode(&network));
                }
                zcash_address::unified::Receiver::Sapling(data) => {
                    let addr = zebra_chain::primitives::Address::try_from_sapling(network, data)
                        .map_error(server::error::LegacyCode::InvalidParameter)?;
                    sapling = Some(addr.payment_address().unwrap_or_default());
                }
                zcash_address::unified::Receiver::P2pkh(data) => {
                    let addr =
                        zebra_chain::primitives::Address::try_from_transparent_p2pkh(network, data)
                            .expect("using data already decoded as valid");
                    p2pkh = Some(addr.payment_address().unwrap_or_default());
                }
                zcash_address::unified::Receiver::P2sh(data) => {
                    let addr =
                        zebra_chain::primitives::Address::try_from_transparent_p2sh(network, data)
                            .expect("using data already decoded as valid");
                    p2sh = Some(addr.payment_address().unwrap_or_default());
                }
                // The response has no field for a post-quantum (PQ) P2SH receiver or an unknown
                // receiver. A PQ receiver names a PQ key, not a transparent address
                // (see `transparent::pq_address`).
                zcash_address::unified::Receiver::PqP2sh(_)
                | zcash_address::unified::Receiver::Unknown { .. } => (),
            }
        }

        Ok(ZListUnifiedReceiversResponse::new(
            orchard, sapling, p2pkh, p2sh,
        ))
    }

    async fn invalidate_block(&self, block_hash: String) -> Result<()> {
        let block_hash = block_hash
            .parse()
            .map_error(server::error::LegacyCode::InvalidParameter)?;

        self.state
            .clone()
            .oneshot(zebra_state::Request::InvalidateBlock(block_hash))
            .await
            .map(|rsp| assert_eq!(rsp, zebra_state::Response::Invalidated(block_hash)))
            .map_misc_error()
    }

    // Adapted from zakura-core/zakura#1117 (https://github.com/zakura-core/zakura/pull/1117).
    async fn precious_block(&self, block_hash: String) -> Result<()> {
        let block_hash = block_hash
            .parse()
            .map_error(server::error::LegacyCode::InvalidParameter)?;

        let response = self
            .state
            .clone()
            .oneshot(zebra_state::Request::PreciousBlock(block_hash))
            .await;

        // Like `bitcoind`'s `preciousblock` and Zebra's `getblock`, an unknown block is an
        // invalid address or key.
        let code = if response.as_ref().is_err_and(|error| {
            matches!(
                error.downcast_ref(),
                Some(zebra_state::PreciousError::MissingBlock(_))
            )
        }) {
            server::error::LegacyCode::InvalidAddressOrKey
        } else {
            server::error::LegacyCode::Misc
        };

        response
            .map(|rsp| assert_eq!(rsp, zebra_state::Response::Precious(block_hash)))
            .map_error(code)
    }

    async fn reconsider_block(&self, block_hash: String) -> Result<Vec<block::Hash>> {
        let block_hash = block_hash
            .parse()
            .map_error(server::error::LegacyCode::InvalidParameter)?;

        self.state
            .clone()
            .oneshot(zebra_state::Request::ReconsiderBlock(block_hash))
            .await
            .map(|rsp| match rsp {
                zebra_state::Response::Reconsidered(block_hashes) => block_hashes,
                _ => unreachable!("unmatched response to a reconsider block request"),
            })
            .map_misc_error()
    }

    async fn generate(&self, num_blocks: u32) -> Result<Vec<Hash>> {
        let mut rpc = self.clone();
        let network = self.network.clone();

        if !network.disable_pow() {
            return Err(ErrorObject::borrowed(
                0,
                "generate is only supported on networks where PoW is disabled",
                None,
            ));
        }

        let mut block_hashes = Vec::new();
        for _ in 0..num_blocks {
            // Use random coinbase data in order to ensure the coinbase transaction is unique. This
            // is useful for tests that exercise forks, since otherwise the coinbase txs of blocks
            // with the same height across different forks would be identical.
            rpc.gbt.randomize_coinbase_data();

            let block_template = rpc.get_block_template(None).await?;

            let GetBlockTemplateResponse::TemplateMode(block_template) = block_template else {
                return Err(ErrorObject::borrowed(
                    0,
                    "error generating block template",
                    None,
                ));
            };

            let proposal_block = proposal_block_from_template(
                &block_template,
                BlockTemplateTimeSource::CurTime,
                &network,
            )
            .map_error(server::error::LegacyCode::default())?;

            let hex_proposal_block = HexData(
                proposal_block
                    .zcash_serialize_to_vec()
                    .map_error(server::error::LegacyCode::default())?,
            );

            let r = rpc.submit_block(hex_proposal_block, None).await?;
            match r {
                SubmitBlockResponse::Accepted => { /* pass */ }
                SubmitBlockResponse::ErrorResponse(response) => {
                    return Err(ErrorObject::owned(
                        server::error::LegacyCode::Misc.into(),
                        format!("block was rejected: {response:?}"),
                        None::<()>,
                    ));
                }
            }

            block_hashes.push(GetBlockHashResponse(proposal_block.hash()));
        }

        Ok(block_hashes)
    }

    async fn generate_to_address(
        &self,
        num_blocks: u32,
        address: String,
    ) -> Result<Vec<GetBlockHashResponse>> {
        if !self.network.disable_pow() {
            return Err(ErrorObject::borrowed(
                0,
                "generatetoaddress is only supported on networks where PoW is disabled",
                None,
            ));
        }

        // Build miner parameters that pay the coinbase to the requested address,
        // reusing the same coinbase-data and marker handling as configured mining.
        let miner_address =
            parse_zcash_address(&address).map_error(server::error::LegacyCode::default())?;
        let miner_params = MinerParams::new(
            &self.network,
            crate::config::mining::Config {
                miner_address: Some(miner_address),
                ..Default::default()
            },
        )
        .map_error(server::error::LegacyCode::default())?;

        // Override the miner params on a clone, then reuse the whole `generate`
        // path — it mines through its own `self.clone()`, which preserves the
        // override, so the configured `mining.miner_address` is untouched.
        let mut rpc = self.clone();
        rpc.gbt.set_miner_params(miner_params);
        rpc.generate(num_blocks).await
    }

    async fn add_node(
        &self,
        addr: zebra_network::PeerSocketAddr,
        command: AddNodeCommand,
    ) -> Result<()> {
        if self.network.is_regtest() {
            match command {
                AddNodeCommand::Add => {
                    tracing::info!(?addr, "adding peer address to the address book");
                    if self.address_book.clone().add_peer(addr) {
                        Ok(())
                    } else {
                        return Err(ErrorObject::owned(
                            server::error::LegacyCode::ClientNodeAlreadyAdded.into(),
                            format!("peer address was already present in the address book: {addr}"),
                            None::<()>,
                        ));
                    }
                }
            }
        } else {
            return Err(ErrorObject::owned(
                ErrorCode::InvalidParams.code(),
                "addnode command is only supported on regtest",
                None::<()>,
            ));
        }
    }

    fn openrpc(&self) -> openrpsee::openrpc::Response {
        let mut generator = openrpsee::openrpc::Generator::new();

        let methods = METHODS
            .into_iter()
            .map(|(name, method)| method.generate(&mut generator, name))
            .collect();

        Ok(openrpsee::openrpc::OpenRpc {
            openrpc: "1.3.2",
            info: openrpsee::openrpc::Info {
                title: env!("CARGO_PKG_NAME"),
                description: env!("CARGO_PKG_DESCRIPTION"),
                version: env!("CARGO_PKG_VERSION"),
            },
            methods,
            components: generator.into_components(),
        })
    }
    async fn get_tx_out(
        &self,
        txid: String,
        n: u32,
        include_mempool: Option<bool>,
    ) -> Result<GetTxOutResponse> {
        let txid = transaction::Hash::from_hex(txid)
            .map_error(server::error::LegacyCode::InvalidParameter)?;

        let outpoint = transparent::OutPoint {
            hash: txid,
            index: n,
        };

        // Optional mempool path
        if include_mempool.unwrap_or(true) {
            let rsp = self
                .mempool
                .clone()
                .oneshot(mempool::Request::UnspentOutput(outpoint))
                .await
                .map_misc_error()?;

            match rsp {
                // Return the output found in the mempool
                mempool::Response::TransparentOutput(Some(CreatedOrSpent::Created {
                    output,
                    tx_version,
                    last_seen_hash,
                })) => {
                    return Ok(GetTxOutResponse(Some(
                        types::transaction::OutputObject::from_output(
                            &output,
                            last_seen_hash.to_string(),
                            0,
                            tx_version,
                            false,
                            self.network(),
                        ),
                    )))
                }
                mempool::Response::TransparentOutput(Some(CreatedOrSpent::Spent)) => {
                    return Ok(GetTxOutResponse(None))
                }
                mempool::Response::TransparentOutput(None) => {}
                _ => unreachable!("unmatched response to an `UnspentOutput` request"),
            };
        }

        // Issue the Transaction query first and reuse the best-chain tip hash
        // captured in that same chain snapshot, instead of doing a separate Tip
        // query that re-samples the chain. The follow-up IsTransparentOutputSpent
        // query may still observe a later tip, but the response's `bestblock`
        // field is now anchored to the same view used to compute confirmations.
        // See issue #10550.
        let rsp = self
            .read_state
            .clone()
            .oneshot(zebra_state::ReadRequest::Transaction(txid))
            .await
            .map_misc_error()?;

        match rsp {
            zebra_state::ReadResponse::Transaction(Some(tx)) => {
                let best_block_hash = tx.best_chain_tip_hash;
                let outputs = tx.tx.outputs();
                let index: usize = n.try_into().expect("u32 always fits in usize");
                let output = match outputs.get(index) {
                    Some(output) => output,
                    // Return null if the output is not found. `outputs()` holds only legacy
                    // outputs, so this also returns null for a post-quantum output.
                    None => return Ok(GetTxOutResponse(None)),
                };

                // Prune state outputs that are spent
                let is_spent = {
                    let rsp = self
                        .read_state
                        .clone()
                        .oneshot(zebra_state::ReadRequest::IsTransparentOutputSpent(outpoint))
                        .await
                        .map_misc_error()?;

                    match rsp {
                        zebra_state::ReadResponse::IsTransparentOutputSpent(spent) => spent,
                        _ => unreachable!(
                            "unmatched response to an `IsTransparentOutputSpent` request"
                        ),
                    }
                };

                if is_spent {
                    return Ok(GetTxOutResponse(None));
                }

                Ok(GetTxOutResponse(Some(
                    types::transaction::OutputObject::from_output(
                        output,
                        best_block_hash.to_string(),
                        tx.confirmations,
                        tx.tx.version(),
                        tx.tx.is_coinbase(),
                        self.network(),
                    ),
                )))
            }
            zebra_state::ReadResponse::Transaction(None) => Ok(GetTxOutResponse(None)),
            _ => unreachable!("unmatched response to a `Transaction` request"),
        }
    }
}

// TODO: Move the code below to separate modules.

/// Returns the best chain tip height of `latest_chain_tip`,
/// or an RPC error if there are no blocks in the state.
pub fn best_chain_tip_height<Tip>(latest_chain_tip: &Tip) -> Result<Height>
where
    Tip: ChainTip + Clone + Send + Sync + 'static,
{
    latest_chain_tip
        .best_tip_height()
        .ok_or_misc_error("No blocks in state")
}

/// The attempts that [`read_at_one_tip`] makes before it gives up.
const ONE_TIP_ATTEMPTS: usize = 4;

/// Sends the address index `requests` to `read_state`, and returns the responses in request
/// order with the tip of the chain snapshot that every response was read at. The tip is `None`
/// if the state has no blocks, or if there are no requests.
///
/// An address RPC reads transparent addresses and post-quantum (PQ) keys with separate
/// requests, and each request reads its own snapshot of the best chain. A block committed
/// between the two requests could count a coin that moves from one kind to the other twice, or
/// not at all. This function therefore accepts the responses only when they report the same
/// snapshot tip, and otherwise sends all the requests again. A block hash commits to the whole
/// chain below it, so responses with the same tip height and hash describe the same chain.
///
/// # Errors
///
/// Returns the first state error, or a [`server::error::LegacyCode::Misc`] error if the
/// responses report different snapshot tips in every attempt.
async fn read_at_one_tip<ReadState>(
    read_state: &ReadState,
    requests: Vec<ReadRequest>,
) -> Result<(Vec<ReadResponse>, Option<(Height, block::Hash)>)>
where
    ReadState: ReadStateService,
{
    if requests.len() <= 1 {
        let responses = read_in_order(read_state, requests).await?;
        let tip = responses.first().and_then(address_index_snapshot_tip);

        return Ok((responses, tip));
    }

    for _ in 0..ONE_TIP_ATTEMPTS {
        let responses = read_in_order(read_state, requests.clone()).await?;

        let mut tips = responses.iter().map(address_index_snapshot_tip);
        let tip = tips
            .next()
            .expect("there are at least two requests, so there are at least two responses");
        if tips.all(|other_tip| other_tip == tip) {
            return Ok((responses, tip));
        }
    }

    Err(ErrorObject::owned(
        server::error::LegacyCode::Misc.into(),
        "the best chain tip changed during every attempt to read the address indexes; retry",
        None::<()>,
    ))
}

/// Sends `requests` to `read_state` one after another, and returns the responses in request
/// order.
async fn read_in_order<ReadState>(
    read_state: &ReadState,
    requests: Vec<ReadRequest>,
) -> Result<Vec<ReadResponse>>
where
    ReadState: ReadStateService,
{
    let mut responses = Vec::with_capacity(requests.len());
    for request in requests {
        responses.push(read_state.clone().oneshot(request).await.map_misc_error()?);
    }

    Ok(responses)
}

/// Returns the height and hash of the tip of the chain snapshot that an address index
/// `response` was read at, or `None` if the state had no blocks.
fn address_index_snapshot_tip(response: &ReadResponse) -> Option<(Height, block::Hash)> {
    match response {
        ReadResponse::AddressBalance { tip, .. }
        | ReadResponse::PqKeyBalance { tip, .. }
        | ReadResponse::AddressesTransactionIds { tip, .. }
        | ReadResponse::PqKeysTransactionIds { tip, .. } => *tip,
        ReadResponse::AddressUtxos(utxos) => *utxos.last_height_and_hash(),
        ReadResponse::PqKeyUtxos(utxos) => *utxos.last_height_and_hash(),
        _ => unreachable!("address RPCs only read the address indexes: {response:?}"),
    }
}

/// Response to a `getinfo` RPC request.
///
/// See the notes for the [`Rpc::get_info` method].
#[allow(clippy::too_many_arguments)]
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, Getters, new)]
pub struct GetInfoResponse {
    /// The node version
    #[getter(rename = "raw_version")]
    version: u64,

    /// The node version build number
    build: String,

    /// The server sub-version identifier, used as the network protocol user-agent
    subversion: String,

    /// The protocol version
    #[serde(rename = "protocolversion")]
    protocol_version: u32,

    /// The current number of blocks processed in the server
    blocks: u32,

    /// The total (inbound and outbound) number of connections the node has
    connections: usize,

    /// The proxy (if any) used by the server. Currently always `None` in Zebra.
    #[serde(skip_serializing_if = "Option::is_none")]
    proxy: Option<String>,

    /// The current network difficulty
    difficulty: f64,

    /// True if the server is running in testnet mode, false otherwise
    testnet: bool,

    /// The minimum transaction fee in ZEC/kB
    #[serde(rename = "paytxfee")]
    pay_tx_fee: f64,

    /// The minimum relay fee for non-free transactions in ZEC/kB
    #[serde(rename = "relayfee")]
    relay_fee: f64,

    /// The last error or warning message, or "no errors" if there are no errors
    errors: String,

    /// The time of the last error or warning message, or "no errors timestamp" if there are no errors
    #[serde(rename = "errorstimestamp")]
    errors_timestamp: i64,
}

#[deprecated(note = "Use `GetInfoResponse` instead")]
pub use self::GetInfoResponse as GetInfo;

impl Default for GetInfoResponse {
    fn default() -> Self {
        GetInfoResponse {
            version: 0,
            build: "some build version".to_string(),
            subversion: "some subversion".to_string(),
            protocol_version: 0,
            blocks: 0,
            connections: 0,
            proxy: None,
            difficulty: 0.0,
            testnet: false,
            pay_tx_fee: 0.0,
            relay_fee: 0.0,
            errors: "no errors".to_string(),
            errors_timestamp: Utc::now().timestamp(),
        }
    }
}

impl GetInfoResponse {
    /// Constructs [`GetInfo`] from its constituent parts.
    #[allow(clippy::too_many_arguments)]
    #[deprecated(note = "Use `GetInfoResponse::new` instead")]
    pub fn from_parts(
        version: u64,
        build: String,
        subversion: String,
        protocol_version: u32,
        blocks: u32,
        connections: usize,
        proxy: Option<String>,
        difficulty: f64,
        testnet: bool,
        pay_tx_fee: f64,
        relay_fee: f64,
        errors: String,
        errors_timestamp: i64,
    ) -> Self {
        Self {
            version,
            build,
            subversion,
            protocol_version,
            blocks,
            connections,
            proxy,
            difficulty,
            testnet,
            pay_tx_fee,
            relay_fee,
            errors,
            errors_timestamp,
        }
    }

    /// Returns the contents of ['GetInfo'].
    pub fn into_parts(
        self,
    ) -> (
        u64,
        String,
        String,
        u32,
        u32,
        usize,
        Option<String>,
        f64,
        bool,
        f64,
        f64,
        String,
        i64,
    ) {
        (
            self.version,
            self.build,
            self.subversion,
            self.protocol_version,
            self.blocks,
            self.connections,
            self.proxy,
            self.difficulty,
            self.testnet,
            self.pay_tx_fee,
            self.relay_fee,
            self.errors,
            self.errors_timestamp,
        )
    }

    /// Create the node version number.
    fn version_from_string(build_string: &str) -> Option<u64> {
        let semver_version = semver::Version::parse(build_string.strip_prefix('v')?).ok()?;
        let build_number = semver_version
            .build
            .as_str()
            .split('.')
            .next()
            .and_then(|num_str| num_str.parse::<u64>().ok())
            .unwrap_or_default();

        // https://github.com/zcash/zcash/blob/v6.1.0/src/clientversion.h#L55-L59
        let version_number = 1_000_000 * semver_version.major
            + 10_000 * semver_version.minor
            + 100 * semver_version.patch
            + build_number;

        Some(version_number)
    }
}

/// The number of seconds subtracted from the `end_of_service.estimated_time` reported by
/// `getdeprecationinfo`.
///
/// Block times vary, so the halt can happen earlier than a spacing-based estimate. Reporting the
/// estimate a day early gives consumers time to act before the actual halt.
const END_OF_SERVICE_ESTIMATE_SAFETY_MARGIN: i64 = 24 * 60 * 60;

/// Response to a `getdeprecationinfo` RPC request.
///
/// See the notes for the [`Rpc::get_deprecation_info` method].
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, Getters, new)]
pub struct GetDeprecationInfoResponse {
    /// End of service information for this node release. Only present on Mainnet, where end of
    /// support is enforced.
    #[serde(skip_serializing_if = "Option::is_none")]
    end_of_service: Option<EndOfService>,
}

/// The `end_of_service` object in a [`GetDeprecationInfoResponse`].
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, Getters, new)]
pub struct EndOfService {
    /// The estimated last height this server version supports, matching zcashd's threshold
    /// semantics. The node halts when the chain tip goes past this height.
    #[getter(copy)]
    block_height: u32,

    /// The approximate time of the end of support halt, in seconds since epoch, estimated from
    /// the current chain tip height and the target block spacing.
    ///
    /// Reported 24 hours earlier than the spacing-based estimate, so consumers are warned early
    /// rather than late when block times vary.
    #[getter(copy)]
    estimated_time: i64,
}

/// Issued pool entries in RPC wire order.
pub type BlockchainValuePoolBalances = [GetBlockchainInfoBalance; 7];

/// Response to a `getblockchaininfo` RPC request.
///
/// See the notes for the [`Rpc::get_blockchain_info` method].
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, Getters)]
pub struct GetBlockchainInfoResponse {
    /// Current network name as defined in BIP70 (main, test, regtest)
    chain: String,

    /// The current number of blocks processed in the server, numeric
    #[getter(copy)]
    blocks: Height,

    /// Whether the initial block download is complete.
    ///
    /// Latches to `true` once Zebra has synced to the chain tip and remains `true` for the
    /// lifetime of the node. Responses from older `zebrad` releases that omit this field
    /// deserialize as `false`.
    #[serde(default)]
    initial_block_download_complete: bool,

    /// The current number of headers we have validated in the best chain, that is,
    /// the height of the best chain.
    #[getter(copy)]
    headers: Height,

    /// The estimated network solution rate in Sol/s.
    difficulty: f64,

    /// The verification progress relative to the estimated network chain tip.
    #[serde(rename = "verificationprogress")]
    verification_progress: f64,

    /// The total amount of work in the best chain, hex-encoded.
    #[serde(rename = "chainwork")]
    chain_work: u64,

    /// Whether this node is pruned, currently always false in Zebra.
    pruned: bool,

    /// The estimated size of the state database's files on disk, in bytes.
    ///
    /// Zebra reports a cached estimate. A primary node refreshes it about every 30 seconds,
    /// and a read-only secondary refreshes it each time it catches up with the primary.
    size_on_disk: u64,

    /// The current number of note commitments in the commitment tree
    commitments: u64,

    /// The hash of the currently best block, in big-endian order, hex-encoded
    #[serde(rename = "bestblockhash", with = "hex")]
    #[getter(copy)]
    best_block_hash: block::Hash,

    /// If syncing, the estimated height of the chain, else the current best height, numeric.
    #[serde(rename = "estimatedheight")]
    #[getter(copy)]
    estimated_height: Height,

    /// Chain supply balance
    #[serde(rename = "chainSupply")]
    chain_supply: GetBlockchainInfoBalance,

    /// Value pool balances
    #[serde(rename = "valuePools")]
    value_pools: BlockchainValuePoolBalances,

    /// The Network Sustainability Mechanism (NSM) value balance (NU7). It is not part of the
    /// chain supply, so it is not in `valuePools`. It is `monitored` from the block before NU7
    /// activation. It is absent in responses from nodes that don't report it.
    #[serde(
        rename = "nsmValueBalance",
        skip_serializing_if = "Option::is_none",
        default
    )]
    nsm_value_balance: Option<GetBlockchainInfoBalance>,

    /// Status of network upgrades
    upgrades: IndexMap<ConsensusBranchIdHex, NetworkUpgradeInfo>,

    /// Branch IDs of the current and upcoming consensus rules
    #[getter(copy)]
    consensus: TipConsensusBranch,

    /// The height that each frozen shielded pool is frozen from, and whether the height is built
    /// into this release or configured. Omitted when no pool has a freeze height.
    #[serde(
        rename = "shieldedPoolFreezes",
        skip_serializing_if = "BTreeMap::is_empty",
        default
    )]
    shielded_pool_freezes: BTreeMap<ShieldedPool, ShieldedPoolFreeze>,
}

impl Default for GetBlockchainInfoResponse {
    fn default() -> Self {
        Self {
            chain: "main".to_string(),
            blocks: Height(1),
            initial_block_download_complete: false,
            best_block_hash: block::Hash([0; 32]),
            estimated_height: Height(1),
            chain_supply: GetBlockchainInfoBalance::chain_supply(Default::default()),
            value_pools: GetBlockchainInfoBalance::zero_pools(),
            nsm_value_balance: Some(GetBlockchainInfoBalance::nsm(
                &Network::Mainnet,
                Height(1),
                Amount::zero(),
                None,
            )),
            upgrades: IndexMap::new(),
            consensus: TipConsensusBranch {
                chain_tip: ConsensusBranchIdHex(ConsensusBranchId::default()),
                next_block: ConsensusBranchIdHex(ConsensusBranchId::default()),
            },
            headers: Height(1),
            difficulty: 0.0,
            verification_progress: 0.0,
            chain_work: 0,
            pruned: false,
            size_on_disk: 0,
            commitments: 0,
            shielded_pool_freezes: BTreeMap::new(),
        }
    }
}

impl GetBlockchainInfoResponse {
    /// Creates a new [`GetBlockchainInfoResponse`] instance.
    // We don't use derive(new) because the method already existed but the arguments
    // have a different order. No reason to unnecessarily break existing code.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        chain: String,
        blocks: Height,
        initial_block_download_complete: bool,
        best_block_hash: block::Hash,
        estimated_height: Height,
        chain_supply: GetBlockchainInfoBalance,
        value_pools: BlockchainValuePoolBalances,
        nsm_value_balance: Option<GetBlockchainInfoBalance>,
        upgrades: IndexMap<ConsensusBranchIdHex, NetworkUpgradeInfo>,
        consensus: TipConsensusBranch,
        headers: Height,
        difficulty: f64,
        verification_progress: f64,
        chain_work: u64,
        pruned: bool,
        size_on_disk: u64,
        commitments: u64,
    ) -> Self {
        Self {
            chain,
            blocks,
            initial_block_download_complete,
            best_block_hash,
            estimated_height,
            chain_supply,
            value_pools,
            nsm_value_balance,
            upgrades,
            consensus,
            headers,
            difficulty,
            verification_progress,
            chain_work,
            pruned,
            size_on_disk,
            commitments,
            shielded_pool_freezes: BTreeMap::new(),
        }
    }

    /// Sets the shielded pool freezes in the response.
    pub fn with_shielded_pool_freezes(
        mut self,
        shielded_pool_freezes: BTreeMap<ShieldedPool, ShieldedPoolFreeze>,
    ) -> Self {
        self.shielded_pool_freezes = shielded_pool_freezes;
        self
    }
}

/// A request for [`RpcServer::get_address_balance`].
#[derive(Clone, Debug, Eq, PartialEq, Hash, serde::Deserialize, serde::Serialize, JsonSchema)]
#[serde(from = "DGetAddressBalanceRequest")]
pub struct GetAddressBalanceRequest {
    /// A list of transparent address strings.
    addresses: Vec<String>,
    /// Whether to return chain info (`hash` and `height`) along with the balance.
    #[serde(
        default,
        rename = "chainInfo",
        skip_serializing_if = "std::ops::Not::not"
    )]
    chain_info: bool,
}

impl From<DGetAddressBalanceRequest> for GetAddressBalanceRequest {
    fn from(address_strings: DGetAddressBalanceRequest) -> Self {
        match address_strings {
            DGetAddressBalanceRequest::Addresses {
                addresses,
                chain_info,
            } => GetAddressBalanceRequest {
                addresses,
                chain_info,
            },
            DGetAddressBalanceRequest::Address(address) => GetAddressBalanceRequest {
                addresses: vec![address],
                chain_info: false,
            },
        }
    }
}

/// An intermediate type used to deserialize [`AddressStrings`].
#[derive(Clone, Debug, Eq, PartialEq, Hash, serde::Deserialize, JsonSchema)]
#[serde(untagged)]
enum DGetAddressBalanceRequest {
    /// A list of address strings, with an optional `chainInfo` flag.
    Addresses {
        addresses: Vec<String>,
        #[serde(default, rename = "chainInfo")]
        chain_info: bool,
    },
    /// A single address string.
    Address(String),
}

/// A request to get the transparent balance of a set of addresses.
#[deprecated(note = "Use `GetAddressBalanceRequest` instead.")]
pub type AddressStrings = GetAddressBalanceRequest;

/// The maximum number of addresses a client can send in one request.
pub(crate) const MAX_REQUEST_ADDRESSES: usize = 10_000;

/// The maximum number of results `getaddresstxids` and `getaddressutxos` return before
/// rejecting the query; clients narrow the height range or page instead.
pub(crate) const MAX_ADDRESS_QUERY_RESULTS: usize = 100_000;

/// The addresses of an address RPC request, by kind.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ValidAddresses {
    /// The transparent addresses.
    pub transparent: HashSet<Address>,

    /// The post-quantum (PQ) locks that the lookup strings name.
    ///
    /// The set leaves out the lock of a lookup string whose scheme consensus rules do not
    /// define, because no coin has that lock.
    pub pq: HashSet<transparent::PqLock>,
}

/// A collection of validatable addresses
pub trait ValidateAddresses {
    /// Parses the addresses of the request: transparent addresses, and lookup strings for
    /// `network`.
    ///
    /// A lookup string is a ZIP 316 Revision 2 `tu` Unified Address whose only receiver is a
    /// post-quantum (PQ) receiver. [`transparent::pq_address`] defines it.
    ///
    /// # Errors
    ///
    /// - [`server::error::LegacyCode::InvalidParameter`] if the request has more than
    ///   [`MAX_REQUEST_ADDRESSES`] addresses of both kinds together.
    /// - [`server::error::LegacyCode::InvalidAddressOrKey`] if an address is invalid, is a TEX
    ///   address, or is a lookup string for another network.
    fn valid_addresses(&self, network: NetworkKind) -> Result<ValidAddresses> {
        check_request_address_count(self.addresses())?;

        let mut valid = ValidAddresses::default();
        for address in self.addresses() {
            if pq_address::has_lookup_prefix(address) {
                // A lock that consensus rules do not define holds no coins, so the request
                // skips it.
                valid.pq.extend(lookup_string_lock(address, network)?);
            } else {
                valid
                    .transparent
                    .insert(index_transparent_address(address)?);
            }
        }

        Ok(valid)
    }

    /// Returns string-encoded Zcash addresses in the type implementing this trait.
    fn addresses(&self) -> &[String];
}

/// Returns `true` if an address RPC reads the transparent address index for `request`: when
/// the request names a transparent address, names no address, or asks for `chain_info` without
/// a post-quantum (PQ) key to read. Chain info is the tip of an index snapshot, so it needs at
/// least one index read.
///
/// An empty request then reads the state as it did before lookup strings existed. A request
/// that names only lookup strings whose schemes consensus rules do not define reads nothing,
/// because no coin has those locks, unless it needs a snapshot tip for `chain_info`.
fn reads_transparent_index(
    request: &impl ValidateAddresses,
    transparent: &HashSet<Address>,
    pq: &HashSet<transparent::PqLock>,
    chain_info: bool,
) -> bool {
    !transparent.is_empty() || request.addresses().is_empty() || (chain_info && pq.is_empty())
}

/// Returns an error if a request has more than [`MAX_REQUEST_ADDRESSES`] addresses.
fn check_request_address_count(addresses: &[String]) -> Result<()> {
    if addresses.len() > MAX_REQUEST_ADDRESSES {
        return Err(format!(
            "too many addresses: the limit is {MAX_REQUEST_ADDRESSES}"
        ))
        .map_error(server::error::LegacyCode::InvalidParameter);
    }

    Ok(())
}

/// Parses `address` as a transparent address that the address index can match.
///
/// # Errors
///
/// Returns [`server::error::LegacyCode::InvalidAddressOrKey`] if `address` is not a
/// transparent address, or is a TEX address.
fn index_transparent_address(address: &str) -> Result<Address> {
    // Reference for the legacy error code:
    // <https://github.com/zcash/zcash/blob/99ad6fdc3a549ab510422820eea5e5ce9f60a5fd/src/rpc/misc.cpp#L783-L784>
    let address: Address = address
        .parse()
        .map_error(server::error::LegacyCode::InvalidAddressOrKey)?;

    // Reject TEX addresses, which parse but can never match an index entry.
    //
    // Transparent outputs are only ever classified as P2PKH or P2SH by
    // `Output::address()`, since the output script has no TEX discriminator, and the
    // index keys on the `Address` variant as well as the hash. So a TEX address would
    // silently return an empty result rather than the balance of the P2PKH address it
    // was derived from. zcashd's address index never sees TEX addresses at all, so an
    // error is also the compatible behaviour here.
    if matches!(address, Address::Tex { .. }) {
        return Err("TEX addresses are not supported by the address index, \
             use the transparent P2PKH address they were derived from")
        .map_error(server::error::LegacyCode::InvalidAddressOrKey);
    }

    Ok(address)
}

/// Returns the post-quantum (PQ) lock that the lookup string `address` names on `network`, or
/// `None` if consensus rules do not define its scheme.
///
/// # Errors
///
/// Returns [`server::error::LegacyCode::InvalidAddressOrKey`] if `address` is not a lookup
/// string for `network`.
fn lookup_string_lock(address: &str, network: NetworkKind) -> Result<Option<transparent::PqLock>> {
    pq_address::parse(address, network)
        .map(|lookup| lookup.lock())
        .map_err(|error| format!("invalid lookup string: {error}"))
        .map_error(server::error::LegacyCode::InvalidAddressOrKey)
}

impl ValidateAddresses for GetAddressBalanceRequest {
    fn addresses(&self) -> &[String] {
        &self.addresses
    }
}

impl GetAddressBalanceRequest {
    /// Creates a new `AddressStrings` given a vector.
    pub fn new(addresses: Vec<String>) -> GetAddressBalanceRequest {
        GetAddressBalanceRequest {
            addresses,
            chain_info: false,
        }
    }

    /// Creates a new [`GetAddressBalanceRequest`] with an explicit `chain_info` flag.
    pub fn new_with_chain_info(
        addresses: Vec<String>,
        chain_info: bool,
    ) -> GetAddressBalanceRequest {
        GetAddressBalanceRequest {
            addresses,
            chain_info,
        }
    }

    /// Sets whether to include chain info (`hash` and `height`) in the response.
    pub fn with_chain_info(mut self, chain_info: bool) -> Self {
        self.chain_info = chain_info;
        self
    }

    /// Returns whether chain info (`hash` and `height`) was requested.
    pub fn chain_info(&self) -> bool {
        self.chain_info
    }

    /// Creates a new [`AddressStrings`] from a given vector, returns an error if any addresses are incorrect.
    #[deprecated(
        note = "Use `AddressStrings::new` instead. Validity will be checked by the server."
    )]
    pub fn new_valid(addresses: Vec<String>) -> Result<GetAddressBalanceRequest> {
        // This constructor has no network to parse lookup strings for, so it accepts only
        // transparent addresses.
        check_request_address_count(&addresses)?;
        for address in &addresses {
            index_transparent_address(address)?;
        }

        Ok(Self::new(addresses))
    }
}

/// The transparent balance of a set of addresses.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Eq,
    PartialEq,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    Getters,
    new,
)]
#[serde(try_from = "DGetAddressBalanceResponse")]
pub struct GetAddressBalanceResponse {
    /// The total transparent balance.
    balance: u64,
    /// The total received balance, including change.
    pub received: u64,
    /// The hash of the best chain tip block used for the query, in RPC byte order.
    #[new(default)]
    #[serde(default, skip_serializing_if = "Option::is_none", with = "opthex")]
    #[getter(skip)]
    hash: Option<block::Hash>,
    /// The height of the best chain tip block used for the query.
    #[new(default)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[getter(skip)]
    height: Option<block::Height>,
}

impl GetAddressBalanceResponse {
    /// Returns the hash of the chain tip used for the query, if `chainInfo` was requested.
    ///
    /// Named `tip_hash` so it doesn't shadow [`std::hash::Hash::hash`].
    pub fn tip_hash(&self) -> Option<block::Hash> {
        self.hash
    }

    /// Returns the height of the chain tip used for the query, if `chainInfo` was requested.
    pub fn tip_height(&self) -> Option<block::Height> {
        self.height
    }

    /// Sets the chain tip `hash` and `height` on this balance response.
    pub fn with_chain_info(mut self, hash: block::Hash, height: block::Height) -> Self {
        self.hash = Some(hash);
        self.height = Some(height);
        self
    }
}

/// An intermediate type used to deserialize [`GetAddressBalanceResponse`].
#[derive(serde::Deserialize)]
struct DGetAddressBalanceResponse {
    balance: u64,
    received: u64,
    #[serde(default, with = "opthex")]
    hash: Option<block::Hash>,
    #[serde(default)]
    height: Option<block::Height>,
}

impl TryFrom<DGetAddressBalanceResponse> for GetAddressBalanceResponse {
    type Error = &'static str;

    fn try_from(response: DGetAddressBalanceResponse) -> std::result::Result<Self, Self::Error> {
        let DGetAddressBalanceResponse {
            balance,
            received,
            hash,
            height,
        } = response;

        let response = Self::new(balance, received);
        match (hash, height) {
            (None, None) => Ok(response),
            (Some(hash), Some(height)) => Ok(response.with_chain_info(hash, height)),
            _ => Err("chain info must include both `hash` and `height`"),
        }
    }
}

#[deprecated(note = "Use `GetAddressBalanceResponse` instead.")]
pub use self::GetAddressBalanceResponse as AddressBalance;

/// Parameters of [`RpcServer::get_address_utxos`] RPC method.
#[derive(
    Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize, Getters, JsonSchema,
)]
#[serde(from = "DGetAddressUtxosRequest")]
pub struct GetAddressUtxosRequest {
    /// A list of addresses to get unspent outputs from.
    addresses: Vec<String>,
    /// Whether to return chain info along with the unspent outputs.
    #[serde(default)]
    #[serde(rename = "chainInfo")]
    chain_info: bool,
    /// The height to start looking for unspent outputs, or zero for the whole chain.
    #[serde(default)]
    #[serde(rename = "startHeight")]
    start_height: u64,
    /// The maximum number of unspent outputs to return, or zero for up to 100,000.
    #[serde(default)]
    #[serde(rename = "maxEntries")]
    max_entries: u32,
}

impl GetAddressUtxosRequest {
    /// Creates a new request for every unspent output held by `addresses`.
    pub fn new(addresses: Vec<String>, chain_info: bool) -> GetAddressUtxosRequest {
        GetAddressUtxosRequest {
            addresses,
            chain_info,
            start_height: 0,
            max_entries: 0,
        }
    }

    /// Limits this request to the unspent outputs at or above `start_height`, and to at most
    /// `max_entries` of them. Zero means "from the genesis block" and "up to 100,000".
    ///
    /// Both limits are taken together, because applying `max_entries` on its own would
    /// truncate the outputs before the height filter ran.
    pub fn with_limits(self, start_height: u64, max_entries: u32) -> GetAddressUtxosRequest {
        GetAddressUtxosRequest {
            start_height,
            max_entries,
            ..self
        }
    }
}

impl From<DGetAddressUtxosRequest> for GetAddressUtxosRequest {
    fn from(request: DGetAddressUtxosRequest) -> Self {
        match request {
            DGetAddressUtxosRequest::Single(addr) => GetAddressUtxosRequest::new(vec![addr], false),
            DGetAddressUtxosRequest::Object {
                addresses,
                chain_info,
                start_height,
                max_entries,
            } => GetAddressUtxosRequest::new(addresses, chain_info)
                .with_limits(start_height, max_entries),
        }
    }
}

/// An intermediate type used to deserialize [`GetAddressUtxosRequest`].
#[derive(Debug, serde::Deserialize, JsonSchema)]
#[serde(untagged)]
enum DGetAddressUtxosRequest {
    /// A single address string.
    Single(String),
    /// A full request object with an address list, a chainInfo flag, and optional limits.
    Object {
        /// A list of addresses to get unspent outputs from.
        addresses: Vec<String>,
        /// Whether to return chain info along with the unspent outputs.
        #[serde(default)]
        #[serde(rename = "chainInfo")]
        chain_info: bool,
        /// The height to start looking for unspent outputs, or zero for the whole chain.
        #[serde(default)]
        #[serde(rename = "startHeight")]
        start_height: u64,
        /// The maximum number of unspent outputs to return, or zero for no limit.
        #[serde(default)]
        #[serde(rename = "maxEntries")]
        max_entries: u32,
    },
}

impl ValidateAddresses for GetAddressUtxosRequest {
    fn addresses(&self) -> &[String] {
        &self.addresses
    }
}

/// A hex-encoded [`ConsensusBranchId`] string.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ConsensusBranchIdHex(#[serde(with = "hex")] ConsensusBranchId);

impl ConsensusBranchIdHex {
    /// Returns a new instance of ['ConsensusBranchIdHex'].
    pub fn new(consensus_branch_id: u32) -> Self {
        ConsensusBranchIdHex(consensus_branch_id.into())
    }

    /// Returns the value of the ['ConsensusBranchId'].
    pub fn inner(&self) -> u32 {
        self.0.into()
    }
}

/// Information about [`NetworkUpgrade`] activation.
#[derive(Copy, Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NetworkUpgradeInfo {
    /// Name of upgrade, string.
    ///
    /// Ignored by lightwalletd, but useful for debugging.
    name: NetworkUpgrade,

    /// Block height of activation, numeric.
    #[serde(rename = "activationheight")]
    activation_height: Height,

    /// Status of upgrade, string.
    status: NetworkUpgradeStatus,
}

impl NetworkUpgradeInfo {
    /// Constructs [`NetworkUpgradeInfo`] from its constituent parts.
    pub fn from_parts(
        name: NetworkUpgrade,
        activation_height: Height,
        status: NetworkUpgradeStatus,
    ) -> Self {
        Self {
            name,
            activation_height,
            status,
        }
    }

    /// Returns the contents of ['NetworkUpgradeInfo'].
    pub fn into_parts(self) -> (NetworkUpgrade, Height, NetworkUpgradeStatus) {
        (self.name, self.activation_height, self.status)
    }
}

/// The activation status of a [`NetworkUpgrade`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum NetworkUpgradeStatus {
    /// The network upgrade is currently active.
    ///
    /// Includes all network upgrades that have previously activated,
    /// even if they are not the most recent network upgrade.
    #[serde(rename = "active")]
    Active,

    /// The network upgrade does not have an activation height.
    #[serde(rename = "disabled")]
    Disabled,

    /// The network upgrade has an activation height, but we haven't reached it yet.
    #[serde(rename = "pending")]
    Pending,
}

/// The [`ConsensusBranchId`]s for the tip and the next block.
///
/// These branch IDs are different when the next block is a network upgrade activation block.
#[derive(Copy, Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TipConsensusBranch {
    /// Branch ID used to validate the current chain tip, big-endian, hex-encoded.
    #[serde(rename = "chaintip")]
    chain_tip: ConsensusBranchIdHex,

    /// Branch ID used to validate the next block, big-endian, hex-encoded.
    #[serde(rename = "nextblock")]
    next_block: ConsensusBranchIdHex,
}

impl TipConsensusBranch {
    /// Constructs [`TipConsensusBranch`] from its constituent parts.
    pub fn from_parts(chain_tip: u32, next_block: u32) -> Self {
        Self {
            chain_tip: ConsensusBranchIdHex::new(chain_tip),
            next_block: ConsensusBranchIdHex::new(next_block),
        }
    }

    /// Returns the contents of ['TipConsensusBranch'].
    pub fn into_parts(self) -> (u32, u32) {
        (self.chain_tip.inner(), self.next_block.inner())
    }
}

/// Response to a `sendrawtransaction` RPC request.
///
/// Contains the hex-encoded hash of the sent transaction.
///
/// See the notes for the [`Rpc::send_raw_transaction` method].
#[derive(Copy, Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SendRawTransactionResponse(#[serde(with = "hex")] transaction::Hash);

#[deprecated(note = "Use `SendRawTransactionResponse` instead")]
pub use self::SendRawTransactionResponse as SentTransactionHash;

impl Default for SendRawTransactionResponse {
    fn default() -> Self {
        Self(transaction::Hash::from([0; 32]))
    }
}

impl SendRawTransactionResponse {
    /// Constructs a new [`SentTransactionHash`].
    pub fn new(hash: transaction::Hash) -> Self {
        SendRawTransactionResponse(hash)
    }

    /// Returns the contents of ['SentTransactionHash'].
    #[deprecated(note = "Use `SentTransactionHash::hash` instead")]
    pub fn inner(&self) -> transaction::Hash {
        self.hash()
    }

    /// Returns the contents of ['SentTransactionHash'].
    pub fn hash(&self) -> transaction::Hash {
        self.0
    }
}

/// Response to a `getblock` RPC request.
///
/// See the notes for the [`RpcServer::get_block`] method.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum GetBlockResponse {
    /// The request block, hex-encoded.
    Raw(#[serde(with = "hex_data")] SerializedBlock),
    /// The block object.
    Object(Box<BlockObject>),
}

#[deprecated(note = "Use `GetBlockResponse` instead")]
pub use self::GetBlockResponse as GetBlock;

impl Default for GetBlockResponse {
    fn default() -> Self {
        GetBlockResponse::Object(Box::new(BlockObject {
            hash: block::Hash([0; 32]),
            confirmations: 0,
            height: None,
            time: None,
            n_tx: 0,
            tx: Vec::new(),
            trees: GetBlockTrees::default(),
            size: None,
            version: None,
            merkle_root: None,
            block_commitments: None,
            final_sapling_root: None,
            final_orchard_root: None,
            nonce: None,
            bits: None,
            difficulty: None,
            chain_supply: None,
            value_pools: None,
            nsm_value_balance: None,
            previous_block_hash: None,
            next_block_hash: None,
            solution: None,
        }))
    }
}

/// A Block object returned by the `getblock` RPC request.
#[allow(clippy::too_many_arguments)]
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, Getters, new)]
pub struct BlockObject {
    /// The hash of the requested block.
    #[getter(copy)]
    #[serde(with = "hex")]
    hash: block::Hash,

    /// The number of confirmations of this block in the best chain,
    /// or -1 if it is not in the best chain.
    confirmations: i64,

    /// The block size. TODO: fill it
    #[serde(skip_serializing_if = "Option::is_none")]
    #[getter(copy)]
    size: Option<i64>,

    /// The height of the requested block.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[getter(copy)]
    height: Option<Height>,

    /// The version field of the requested block.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[getter(copy)]
    version: Option<u32>,

    /// The merkle root of the requested block.
    #[serde(with = "opthex", rename = "merkleroot")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[getter(copy)]
    merkle_root: Option<block::merkle::Root>,

    /// The blockcommitments field of the requested block. Its interpretation changes
    /// depending on the network and height.
    #[serde(with = "opthex", rename = "blockcommitments")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[getter(copy)]
    block_commitments: Option<[u8; 32]>,

    // `authdataroot` would be here. Undocumented. TODO: decide if we want to support it
    //
    /// The root of the Sapling commitment tree after applying this block.
    #[serde(with = "opthex", rename = "finalsaplingroot")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[getter(copy)]
    final_sapling_root: Option<[u8; 32]>,

    /// The root of the Orchard commitment tree after applying this block.
    #[serde(with = "opthex", rename = "finalorchardroot")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[getter(copy)]
    final_orchard_root: Option<[u8; 32]>,

    // `chainhistoryroot` would be here. Undocumented. TODO: decide if we want to support it
    //
    /// The number of transactions in this block.
    #[serde(rename = "nTx")]
    n_tx: usize,

    /// List of transactions in block order, hex-encoded if verbosity=1 or
    /// as objects if verbosity=2.
    tx: Vec<GetBlockTransaction>,

    /// The height of the requested block.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[getter(copy)]
    time: Option<i64>,

    /// The nonce of the requested block header.
    #[serde(with = "opthex")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[getter(copy)]
    nonce: Option<[u8; 32]>,

    /// The Equihash solution in the requested block header.
    /// Note: presence of this field in getblock is not documented in zcashd.
    #[serde(with = "opthex")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[getter(copy)]
    solution: Option<Solution>,

    /// The difficulty threshold of the requested block header displayed in compact form.
    #[serde(with = "opthex")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[getter(copy)]
    bits: Option<CompactDifficulty>,

    /// Floating point number that represents the difficulty limit for this block as a multiple
    /// of the minimum difficulty for the network.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[getter(copy)]
    difficulty: Option<f64>,

    // `chainwork` would be here, but we don't plan on supporting it
    // `anchor` would be here. Not planned to be supported.
    //
    /// Chain supply balance
    #[serde(rename = "chainSupply")]
    #[serde(skip_serializing_if = "Option::is_none")]
    chain_supply: Option<GetBlockchainInfoBalance>,

    /// Value pool balances
    #[serde(rename = "valuePools")]
    #[serde(skip_serializing_if = "Option::is_none")]
    value_pools: Option<BlockchainValuePoolBalances>,

    /// The Network Sustainability Mechanism (NSM) value balance (NU7) after this block, and the
    /// block's change to it. It is not part of the chain supply, so it is not in `valuePools`.
    /// It is `monitored` from the block before NU7 activation.
    ///
    /// At the block before NU7 activation, the balance and change are `INITIAL_NSM_VALUE_BALANCE`
    /// as [ZIP 237] defines it, not fees burned in that block.
    ///
    /// [ZIP 237]: https://zips.z.cash/zip-0237
    #[serde(
        rename = "nsmValueBalance",
        skip_serializing_if = "Option::is_none",
        default
    )]
    nsm_value_balance: Option<GetBlockchainInfoBalance>,

    /// Information about the note commitment trees.
    #[getter(copy)]
    trees: GetBlockTrees,

    /// The previous block hash of the requested block header.
    #[serde(rename = "previousblockhash", skip_serializing_if = "Option::is_none")]
    #[serde(with = "opthex")]
    #[getter(copy)]
    previous_block_hash: Option<block::Hash>,

    /// The next block hash after the requested block header.
    #[serde(rename = "nextblockhash", skip_serializing_if = "Option::is_none")]
    #[serde(with = "opthex")]
    #[getter(copy)]
    next_block_hash: Option<block::Hash>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
/// The transaction list in a `getblock` call. Can be a list of transaction
/// IDs or the full transaction details depending on verbosity.
pub enum GetBlockTransaction {
    /// The transaction hash, hex-encoded.
    Hash(#[serde(with = "hex")] transaction::Hash),
    /// The block object.
    Object(Box<TransactionObject>),
}

/// Response to a `getblockheader` RPC request.
///
/// See the notes for the [`RpcServer::get_block_header`] method.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum GetBlockHeaderResponse {
    /// The request block header, hex-encoded.
    Raw(hex_data::HexData),

    /// The block header object.
    Object(Box<BlockHeaderObject>),
}

#[deprecated(note = "Use `GetBlockHeaderResponse` instead")]
pub use self::GetBlockHeaderResponse as GetBlockHeader;

#[allow(clippy::too_many_arguments)]
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, Getters, new)]
/// Verbose response to a `getblockheader` RPC request.
///
/// See the notes for the [`RpcServer::get_block_header`] method.
pub struct BlockHeaderObject {
    /// The hash of the requested block.
    #[serde(with = "hex")]
    #[getter(copy)]
    hash: block::Hash,

    /// The number of confirmations of this block in the best chain,
    /// or -1 if it is not in the best chain.
    confirmations: i64,

    /// The height of the requested block.
    #[getter(copy)]
    height: Height,

    /// The version field of the requested block.
    version: u32,

    /// The merkle root of the requesteed block.
    #[serde(with = "hex", rename = "merkleroot")]
    #[getter(copy)]
    merkle_root: block::merkle::Root,

    /// The blockcommitments field of the requested block. Its interpretation changes
    /// depending on the network and height.
    #[serde(with = "hex", rename = "blockcommitments")]
    #[getter(copy)]
    block_commitments: [u8; 32],

    /// The root of the Sapling commitment tree after applying this block.
    #[serde(with = "hex", rename = "finalsaplingroot")]
    #[getter(copy)]
    final_sapling_root: [u8; 32],

    /// The number of Sapling notes in the Sapling note commitment tree
    /// after applying this block. Used by the `getblock` RPC method.
    #[serde(skip)]
    sapling_tree_size: u64,

    /// The block time of the requested block header in non-leap seconds since Jan 1 1970 GMT.
    time: i64,

    /// The nonce of the requested block header.
    #[serde(with = "hex")]
    #[getter(copy)]
    nonce: [u8; 32],

    /// The Equihash solution in the requested block header.
    #[serde(with = "hex")]
    #[getter(copy)]
    solution: Solution,

    /// The difficulty threshold of the requested block header displayed in compact form.
    #[serde(with = "hex")]
    #[getter(copy)]
    bits: CompactDifficulty,

    /// Floating point number that represents the difficulty limit for this block as a multiple
    /// of the minimum difficulty for the network.
    difficulty: f64,

    /// The previous block hash of the requested block header.
    #[serde(rename = "previousblockhash")]
    #[serde(with = "hex")]
    #[getter(copy)]
    previous_block_hash: block::Hash,

    /// The next block hash after the requested block header.
    #[serde(rename = "nextblockhash", skip_serializing_if = "Option::is_none")]
    #[getter(copy)]
    #[serde(with = "opthex")]
    next_block_hash: Option<block::Hash>,
}

#[deprecated(note = "Use `BlockHeaderObject` instead")]
pub use BlockHeaderObject as GetBlockHeaderObject;

impl Default for GetBlockHeaderResponse {
    fn default() -> Self {
        GetBlockHeaderResponse::Object(Box::default())
    }
}

impl Default for BlockHeaderObject {
    fn default() -> Self {
        let difficulty: ExpandedDifficulty = zebra_chain::work::difficulty::U256::one().into();

        BlockHeaderObject {
            hash: block::Hash([0; 32]),
            confirmations: 0,
            height: Height::MIN,
            version: 4,
            merkle_root: block::merkle::Root([0; 32]),
            block_commitments: Default::default(),
            final_sapling_root: Default::default(),
            sapling_tree_size: Default::default(),
            time: 0,
            nonce: [0; 32],
            solution: Solution::for_proposal(),
            bits: difficulty.to_compact(),
            difficulty: 1.0,
            previous_block_hash: block::Hash([0; 32]),
            next_block_hash: Some(block::Hash([0; 32])),
        }
    }
}

/// Response to a `getbestblockhash` and `getblockhash` RPC request.
///
/// Contains the hex-encoded hash of the requested block.
///
/// Also see the notes for the [`RpcServer::get_best_block_hash`] and `get_block_hash` methods.
#[derive(Copy, Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(transparent)]
pub struct GetBlockHashResponse(#[serde(with = "hex")] pub(crate) block::Hash);

impl GetBlockHashResponse {
    /// Constructs a new [`GetBlockHashResponse`] from a block hash.
    pub fn new(hash: block::Hash) -> Self {
        GetBlockHashResponse(hash)
    }

    /// Returns the contents of [`GetBlockHashResponse`].
    pub fn hash(&self) -> block::Hash {
        self.0
    }
}

#[deprecated(note = "Use `GetBlockHashResponse` instead")]
pub use self::GetBlockHashResponse as GetBlockHash;

/// A block hash used by this crate that encodes as hex by default.
pub type Hash = GetBlockHashResponse;

/// Response to a `getbestblockheightandhash` RPC request.
#[derive(Copy, Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize, Getters, new)]
pub struct GetBlockHeightAndHashResponse {
    /// The best chain tip block height
    #[getter(copy)]
    height: block::Height,
    /// The best chain tip block hash
    #[getter(copy)]
    hash: block::Hash,
}

#[deprecated(note = "Use `GetBlockHeightAndHashResponse` instead.")]
pub use GetBlockHeightAndHashResponse as GetBestBlockHeightAndHash;

impl Default for GetBlockHeightAndHashResponse {
    fn default() -> Self {
        Self {
            height: block::Height::MIN,
            hash: block::Hash([0; 32]),
        }
    }
}

impl Default for GetBlockHashResponse {
    fn default() -> Self {
        GetBlockHashResponse(block::Hash([0; 32]))
    }
}

/// Response to a `getrawtransaction` RPC request.
///
/// See the notes for the [`Rpc::get_raw_transaction` method].
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum GetRawTransactionResponse {
    /// The raw transaction, encoded as hex bytes.
    Raw(#[serde(with = "hex_data")] SerializedTransaction),
    /// The transaction object.
    Object(Box<TransactionObject>),
}

#[deprecated(note = "Use `GetRawTransactionResponse` instead")]
pub use self::GetRawTransactionResponse as GetRawTransaction;

impl Default for GetRawTransactionResponse {
    fn default() -> Self {
        Self::Object(Box::default())
    }
}

/// Response to a `getaddressutxos` RPC request.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum GetAddressUtxosResponse {
    /// Response when `chainInfo` is false or not provided.
    Utxos(Vec<Utxo>),
    /// Response when `chainInfo` is true.
    UtxosAndChainInfo(GetAddressUtxosResponseObject),
}

/// Response to a `getaddressutxos` RPC request, when `chainInfo` is true.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, Getters, new)]
pub struct GetAddressUtxosResponseObject {
    utxos: Vec<Utxo>,
    #[serde(with = "hex")]
    #[getter(copy)]
    hash: block::Hash,
    #[getter(copy)]
    height: block::Height,
}

/// The address of a UTXO returned by the `getaddressutxos` RPC request.
///
/// It serializes as a string, so the `address` field of a UTXO keeps its JSON type.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum UtxoAddress {
    /// The transparent address of a legacy output, base58check encoded.
    Transparent(transparent::Address),

    /// The canonical lookup string of the lock of a post-quantum (PQ) output.
    ///
    /// [`transparent::pq_address`] defines lookup strings.
    Pq(String),
}

impl From<transparent::Address> for UtxoAddress {
    fn from(address: transparent::Address) -> Self {
        Self::Transparent(address)
    }
}

impl fmt::Display for UtxoAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transparent(address) => fmt::Display::fmt(address, f),
            Self::Pq(lookup_string) => f.write_str(lookup_string),
        }
    }
}

/// A UTXO returned by the `getaddressutxos` RPC request.
///
/// See the notes for the [`Rpc::get_address_utxos` method].
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, Getters, new)]
pub struct Utxo {
    /// The transparent address, base58check encoded, or the canonical lookup string of a
    /// post-quantum (PQ) output's lock
    address: UtxoAddress,

    /// The output txid, in big-endian order, hex-encoded
    #[serde(with = "hex")]
    #[getter(copy)]
    txid: transaction::Hash,

    /// The transparent output index, numeric
    #[serde(rename = "outputIndex")]
    #[getter(copy)]
    output_index: OutputIndex,

    /// The transparent output script, hex encoded. A post-quantum (PQ) output has no script,
    /// so its script is empty.
    #[serde(with = "hex")]
    script: transparent::Script,

    /// The amount of zatoshis in the transparent output
    satoshis: u64,

    /// The block height, numeric.
    ///
    /// We put this field last, to match the zcashd order.
    #[getter(copy)]
    height: Height,
}

#[deprecated(note = "Use `Utxo` instead")]
pub use self::Utxo as GetAddressUtxos;

impl Default for Utxo {
    fn default() -> Self {
        Self {
            address: transparent::Address::from_pub_key_hash(NetworkKind::default(), [0u8; 20])
                .into(),
            txid: transaction::Hash::from([0; 32]),
            output_index: OutputIndex::from_u64(0),
            script: transparent::Script::new(&[0u8; 10]),
            satoshis: u64::default(),
            height: Height(0),
        }
    }
}

impl Utxo {
    /// Constructs a new instance of [`GetAddressUtxos`].
    #[deprecated(note = "Use `Utxo::new` instead")]
    pub fn from_parts(
        address: transparent::Address,
        txid: transaction::Hash,
        output_index: OutputIndex,
        script: transparent::Script,
        satoshis: u64,
        height: Height,
    ) -> Self {
        Utxo {
            address: address.into(),
            txid,
            output_index,
            script,
            satoshis,
            height,
        }
    }

    /// Returns the contents of [`GetAddressUtxos`].
    pub fn into_parts(
        &self,
    ) -> (
        UtxoAddress,
        transaction::Hash,
        OutputIndex,
        transparent::Script,
        u64,
        Height,
    ) {
        (
            self.address.clone(),
            self.txid,
            self.output_index,
            self.script.clone(),
            self.satoshis,
            self.height,
        )
    }
}

/// Parameters of [`RpcServer::get_address_tx_ids`] RPC method.
///
/// See [`RpcServer::get_address_tx_ids`] for more details.
#[derive(
    Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize, Getters, new, JsonSchema,
)]
#[serde(from = "DGetAddressTxIdsRequest")]
pub struct GetAddressTxIdsRequest {
    /// A list of addresses. The RPC method will get transactions IDs that sent or received
    /// funds to or from these addresses.
    addresses: Vec<String>,
    /// The height to start looking for transactions.
    start: Option<u32>,
    /// The height to end looking for transactions.
    end: Option<u32>,
    /// Whether to return chain info along with the transaction IDs.
    #[new(default)]
    #[getter(copy)]
    #[serde(
        default,
        rename = "chainInfo",
        skip_serializing_if = "std::ops::Not::not"
    )]
    chain_info: bool,
}

impl GetAddressTxIdsRequest {
    /// Constructs [`GetAddressTxIdsRequest`] from its constituent parts.
    #[deprecated(note = "Use `GetAddressTxIdsRequest::new` instead.")]
    pub fn from_parts(addresses: Vec<String>, start: u32, end: u32) -> Self {
        GetAddressTxIdsRequest {
            addresses,
            start: Some(start),
            end: Some(end),
            chain_info: false,
        }
    }

    /// Sets whether to include chain info (`hash` and `height`) in the response.
    pub fn with_chain_info(mut self, chain_info: bool) -> Self {
        self.chain_info = chain_info;
        self
    }

    /// Returns the contents of [`GetAddressTxIdsRequest`].
    pub fn into_parts(&self) -> (Vec<String>, u32, u32) {
        (
            self.addresses.clone(),
            self.start.unwrap_or(0),
            self.end.unwrap_or(0),
        )
    }
}

impl From<DGetAddressTxIdsRequest> for GetAddressTxIdsRequest {
    fn from(request: DGetAddressTxIdsRequest) -> Self {
        match request {
            DGetAddressTxIdsRequest::Single(addr) => GetAddressTxIdsRequest {
                addresses: vec![addr],
                start: None,
                end: None,
                chain_info: false,
            },
            DGetAddressTxIdsRequest::Object {
                addresses,
                start,
                end,
                chain_info,
            } => GetAddressTxIdsRequest {
                addresses,
                start,
                end,
                chain_info,
            },
        }
    }
}

/// An intermediate type used to deserialize [`GetAddressTxIdsRequest`].
#[derive(Debug, serde::Deserialize, JsonSchema)]
#[serde(untagged)]
enum DGetAddressTxIdsRequest {
    /// A single address string.
    Single(String),
    /// A full request object with address list, optional height range, and optional chainInfo flag.
    Object {
        /// A list of addresses to get transactions from.
        addresses: Vec<String>,
        /// The height to start looking for transactions.
        start: Option<u32>,
        /// The height to end looking for transactions.
        end: Option<u32>,
        /// Whether to return chain info along with the transaction IDs.
        #[serde(default, rename = "chainInfo")]
        chain_info: bool,
    },
}

impl ValidateAddresses for GetAddressTxIdsRequest {
    fn addresses(&self) -> &[String] {
        &self.addresses
    }
}

/// Response to a `getaddresstxids` RPC request.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum GetAddressTxIdsResponse {
    /// Response when `chainInfo` is false or not provided.
    TxIds(Vec<String>),
    /// Response when `chainInfo` is true.
    TxIdsAndChainInfo(GetAddressTxIdsResponseObject),
}

/// Response to a `getaddresstxids` RPC request, when `chainInfo` is true.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize, Getters, new)]
pub struct GetAddressTxIdsResponseObject {
    /// The transaction IDs in chain order.
    txids: Vec<String>,
    /// The hash of the best chain tip block used for the query, in RPC byte order.
    #[serde(with = "hex")]
    #[getter(copy)]
    hash: block::Hash,
    /// The height of the best chain tip block used for the query.
    #[getter(copy)]
    height: block::Height,
}

/// Information about the sapling and orchard note commitment trees if any.
#[derive(Copy, Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct GetBlockTrees {
    #[serde(skip_serializing_if = "SaplingTrees::is_empty")]
    sapling: SaplingTrees,
    #[serde(skip_serializing_if = "OrchardTrees::is_empty")]
    orchard: OrchardTrees,
    // `default` so responses and fixtures from before Ironwood (which have no `ironwood` field)
    // still deserialize, as the empty tree.
    #[serde(default, skip_serializing_if = "IronwoodTrees::is_empty")]
    ironwood: IronwoodTrees,
}

impl Default for GetBlockTrees {
    fn default() -> Self {
        GetBlockTrees {
            sapling: SaplingTrees { size: 0 },
            orchard: OrchardTrees { size: 0 },
            ironwood: IronwoodTrees { size: 0 },
        }
    }
}

impl GetBlockTrees {
    /// Constructs a new instance of ['GetBlockTrees'].
    pub fn new(sapling: u64, orchard: u64, ironwood: u64) -> Self {
        GetBlockTrees {
            sapling: SaplingTrees { size: sapling },
            orchard: OrchardTrees { size: orchard },
            ironwood: IronwoodTrees { size: ironwood },
        }
    }

    /// Returns sapling data held by ['GetBlockTrees'].
    pub fn sapling(self) -> u64 {
        self.sapling.size
    }

    /// Returns orchard data held by ['GetBlockTrees'].
    pub fn orchard(self) -> u64 {
        self.orchard.size
    }

    /// Returns ironwood data held by ['GetBlockTrees'].
    pub fn ironwood(self) -> u64 {
        self.ironwood.size
    }
}

/// Sapling note commitment tree information.
#[derive(Copy, Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct SaplingTrees {
    size: u64,
}

impl SaplingTrees {
    fn is_empty(&self) -> bool {
        self.size == 0
    }
}

/// Orchard note commitment tree information.
#[derive(Copy, Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct OrchardTrees {
    size: u64,
}

impl OrchardTrees {
    fn is_empty(&self) -> bool {
        self.size == 0
    }
}

/// Ironwood note commitment tree information. Ironwood reuses the Orchard tree type.
#[derive(Copy, Clone, Default, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct IronwoodTrees {
    size: u64,
}

impl IronwoodTrees {
    fn is_empty(&self) -> bool {
        self.size == 0
    }
}

/// Returns the `nsmValueBalance` entry for the block at `height`, converting the state's stored
/// balance and change to [ZIP 237]'s. They differ only at NU7 - 1 and NU7: ZIP 237 sets the balance
/// at NU7 - 1, but the state credits it in the NU7 block ([`nsm_value_balance_before`]).
///
/// [ZIP 237]: https://zips.z.cash/zip-0237
//
// TODO: credit the seed at NU7 - 1 in the state and remove this conversion (#12556)
pub(crate) fn nsm_value_balance_entry(
    network: &Network,
    height: Height,
    stored_balance: Amount<NonNegative>,
    stored_change: Option<Amount<NegativeAllowed>>,
) -> GetBlockchainInfoBalance {
    // The part of `NSMValueBalance(height)` that the state credits in the next block instead.
    let unstored_seed = |height: Height| match height.next() {
        Ok(next) => nsm_value_balance_before(next, network, Amount::zero()),
        Err(_) => Amount::zero(),
    };

    let balance = (stored_balance + unstored_seed(height))
        .expect("the state stores a zero NSM value balance before NU7 activation");
    // The balance before the genesis block is zero.
    let parent_unstored_seed = height
        .previous()
        .map_or_else(|_| Amount::zero(), unstored_seed);

    // A reorg between the state reads can put the change out of range; omit it then.
    let change = stored_change.and_then(|stored_change| {
        let change = (stored_change + unstored_seed(height).constrain().ok()?).ok()?;
        (change - parent_unstored_seed.constrain().ok()?).ok()
    });

    GetBlockchainInfoBalance::nsm(network, height, balance, change)
}

/// Runs `read` against the address book on a blocking thread, so waiting on its
/// mutex doesn't park an async runtime worker (#11618).
async fn read_address_book<AddressBook, T>(
    address_book: &AddressBook,
    read: impl FnOnce(AddressBook) -> T + Send + 'static,
) -> Result<T>
where
    AddressBook: AddressBookPeers + Clone + Send + Sync + 'static,
    T: Send + 'static,
{
    let address_book = address_book.clone();
    tokio::task::spawn_blocking(move || read(address_book))
        .await
        .map_misc_error()
}

/// Build a valid height range from the given optional start and end numbers.
///
/// # Parameters
///
/// - `start`: Optional starting height. If not provided, defaults to 0.
/// - `end`: Optional ending height. A value of 0 or absence of a value indicates to use `chain_height`.
/// - `chain_height`: The maximum permissible height.
///
/// # Returns
///
/// A `RangeInclusive<Height>` from the clamped start to the clamped end.
///
/// # Errors
///
/// Returns an error if the computed start is greater than the computed end.
fn build_height_range(
    start: Option<u32>,
    end: Option<u32>,
    chain_height: Height,
) -> Result<RangeInclusive<Height>> {
    // Convert optional values to Height, using 0 (as Height(0)) when missing.
    // Clamp raw u32 values before constructing `Height` so values above `Height::MAX`
    // don't exceed `Height`'s invariant.
    let start = Height(start.unwrap_or(0).min(chain_height.0));

    // For `end`, treat a zero value or missing value as `chain_height`:
    let end = match end {
        Some(0) | None => chain_height,
        Some(val) => Height(val.min(chain_height.0)),
    };

    if start > end {
        return Err(ErrorObject::owned(
            ErrorCode::InvalidParams.code(),
            format!("start {start:?} must be less than or equal to end {end:?}"),
            None::<()>,
        ));
    }

    Ok(start..=end)
}

/// Builds the state query height range for `getaddresstxids`.
///
/// Validates `start`/`end` against `tip_height` using `zcashd`-compatible clamping,
/// and leaves `end` unclamped to `tip_height` when `start <= tip_height` so advancing
/// tips can be served in a single state read.
fn build_address_tx_ids_query_range(
    start: Option<u32>,
    end: Option<u32>,
    tip_height: Height,
) -> Result<RangeInclusive<Height>> {
    let clamped_range = build_height_range(start, end, tip_height)?;

    let raw_start = start.unwrap_or(0);
    if raw_start <= tip_height.0 {
        let query_end = match end {
            Some(0) | None => Height::MAX,
            Some(val) => Height(val.min(Height::MAX.0)),
        };
        Ok(Height(raw_start)..=query_end)
    } else {
        Ok(clamped_range)
    }
}

/// Returns `Ok(Some(snapshot_height))` when `query_range` no longer matches `zcashd`
/// clamping at the snapshot tip returned by state, signaling that the caller should retry.
fn stale_address_tx_ids_tip_height(
    start: Option<u32>,
    end: Option<u32>,
    query_range: &RangeInclusive<Height>,
    tip: Option<(Height, block::Hash)>,
) -> Result<Option<Height>> {
    let Some((snapshot_height, _snapshot_hash)) = tip else {
        return Ok(None);
    };

    let expected_range = build_height_range(start, end, snapshot_height)?;
    let range_matches_snapshot = *query_range.start() == *expected_range.start()
        && (*query_range.end()).min(snapshot_height) == *expected_range.end();

    if range_matches_snapshot {
        Ok(None)
    } else {
        Ok(Some(snapshot_height))
    }
}

/// Reads the transaction IDs in `height_range` at one best chain tip, from the transparent
/// index when `transparent` is `Some`, and from the post-quantum (PQ) index when `pq` is not
/// empty. Each index returns at most `max_entries` transaction IDs.
///
/// Returns the transaction IDs in chain order, and the tip of the chain snapshot that every
/// index was read at. The tip is `None` if the state has no blocks, or if no index was read.
async fn read_address_tx_ids<ReadState>(
    read_state: &ReadState,
    transparent: Option<&HashSet<Address>>,
    pq: &HashSet<transparent::PqLock>,
    height_range: RangeInclusive<Height>,
    max_entries: Option<usize>,
) -> Result<(
    BTreeMap<zebra_state::TransactionLocation, transaction::Hash>,
    Option<(Height, block::Hash)>,
)>
where
    ReadState: ReadStateService,
{
    let mut requests = Vec::new();
    if let Some(addresses) = transparent {
        requests.push(ReadRequest::TransactionIdsByAddresses {
            addresses: addresses.clone(),
            height_range: height_range.clone(),
            max_entries,
        });
    }
    if !pq.is_empty() {
        requests.push(ReadRequest::TransactionIdsByPqKeys {
            keys: pq.clone(),
            height_range,
            max_entries,
        });
    }

    // A transaction that spends a legacy coin into a PQ coin is in both answers, at the same
    // location, so the map keeps it once. The map is in location order, which is chain order.
    let mut tx_ids = BTreeMap::new();
    let (responses, tip) = read_at_one_tip(read_state, requests).await?;
    for response in responses {
        match response {
            ReadResponse::AddressesTransactionIds { tx_ids: answer, .. }
            | ReadResponse::PqKeysTransactionIds { tx_ids: answer, .. } => tx_ids.extend(answer),
            _ => unreachable!("unmatched response to a transaction IDs request"),
        }
    }

    Ok((tx_ids, tip))
}

/// Given a potentially negative index, find the corresponding `Height`.
///
/// This function is used to parse the integer index argument of `get_block_hash`.
/// This is based on zcashd's implementation:
/// <https://github.com/zcash/zcash/blob/c267c3ee26510a974554f227d40a89e3ceb5bb4d/src/rpc/blockchain.cpp#L589-L618>
//
// TODO: also use this function in `get_block` and `z_get_treestate`
pub fn height_from_signed_int(index: i32, tip_height: Height) -> Result<Height> {
    if index >= 0 {
        let height = index.try_into().map_err(|_| {
            ErrorObject::borrowed(
                ErrorCode::InvalidParams.code(),
                "Index conversion failed",
                None,
            )
        })?;
        if height > tip_height.0 {
            return Err(ErrorObject::borrowed(
                ErrorCode::InvalidParams.code(),
                "Provided index is greater than the current tip",
                None,
            ));
        }
        Ok(Height(height))
    } else {
        // `index + 1` can't overflow, because `index` is always negative here.
        let height = i32::try_from(tip_height.0)
            .map_err(|_| {
                ErrorObject::borrowed(
                    ErrorCode::InvalidParams.code(),
                    "Tip height conversion failed",
                    None,
                )
            })?
            .checked_add(index + 1);

        let sanitized_height = match height {
            None => {
                return Err(ErrorObject::borrowed(
                    ErrorCode::InvalidParams.code(),
                    "Provided index is not valid",
                    None,
                ));
            }
            Some(h) => {
                if h < 0 {
                    return Err(ErrorObject::borrowed(
                        ErrorCode::InvalidParams.code(),
                        "Provided negative index ends up with a negative height",
                        None,
                    ));
                }
                let h: u32 = h.try_into().map_err(|_| {
                    ErrorObject::borrowed(
                        ErrorCode::InvalidParams.code(),
                        "Height conversion failed",
                        None,
                    )
                })?;
                if h > tip_height.0 {
                    return Err(ErrorObject::borrowed(
                        ErrorCode::InvalidParams.code(),
                        "Provided index is greater than the current tip",
                        None,
                    ));
                }

                h
            }
        };

        Ok(Height(sanitized_height))
    }
}

/// A helper module to serialize and deserialize `Option<T: ToHex>` as a hex string.
pub mod opthex {
    use hex::{FromHex, ToHex};
    use serde::{de, Deserialize, Deserializer, Serializer};

    #[allow(missing_docs)]
    pub fn serialize<S, T>(data: &Option<T>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: ToHex,
    {
        match data {
            Some(data) => {
                let s = data.encode_hex::<String>();
                serializer.serialize_str(&s)
            }
            None => serializer.serialize_none(),
        }
    }

    #[allow(missing_docs)]
    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: FromHex,
    {
        let opt = Option::<String>::deserialize(deserializer)?;
        match opt {
            Some(s) => T::from_hex(&s)
                .map(Some)
                .map_err(|_e| de::Error::custom("failed to convert hex string")),
            None => Ok(None),
        }
    }
}

/// A helper module to serialize and deserialize `[u8; N]` as a hex string.
pub mod arrayhex {
    use serde::{Deserializer, Serializer};
    use std::fmt;

    #[allow(missing_docs)]
    pub fn serialize<S, const N: usize>(data: &[u8; N], serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&super::hex_data::encode(data))
    }

    #[allow(missing_docs)]
    pub fn deserialize<'de, D, const N: usize>(deserializer: D) -> Result<[u8; N], D::Error>
    where
        D: Deserializer<'de>,
    {
        struct HexArrayVisitor<const N: usize>;

        impl<const N: usize> serde::de::Visitor<'_> for HexArrayVisitor<N> {
            type Value = [u8; N];

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                write!(formatter, "a hex string representing exactly {N} bytes")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                let vec = hex::decode(v).map_err(E::custom)?;
                vec.clone().try_into().map_err(|_| {
                    E::invalid_length(vec.len(), &format!("expected {N} bytes").as_str())
                })
            }
        }

        deserializer.deserialize_str(HexArrayVisitor::<N>)
    }
}

/// Returns the proof-of-work difficulty as a multiple of the minimum difficulty.
pub async fn chain_tip_difficulty<State>(
    network: Network,
    mut state: State,
    should_use_default: bool,
) -> Result<f64>
where
    State: ReadStateService,
{
    let request = ReadRequest::BestChainNextDifficulty;

    let response = state
        .ready()
        .and_then(|service| service.call(request))
        .await
        .map_err(|error| ErrorObject::owned(0, error.to_string(), None::<()>))?;

    let difficulty_threshold = match response {
        ReadResponse::BestChainNextDifficulty(Some(difficulty)) => difficulty,
        ReadResponse::BestChainNextDifficulty(None) if should_use_default => return Ok(1.0),
        ReadResponse::BestChainNextDifficulty(None) => {
            return Err(ErrorObject::owned(
                0,
                "not enough blocks in the state".to_string(),
                None::<()>,
            ));
        }
        _ => unreachable!("unmatched response to a BestChainNextDifficulty request"),
    };

    // This RPC is typically used for display purposes, so it is not consensus-critical.
    // But it uses the difficulty consensus rules for its calculations.
    //
    // Consensus:
    // https://zips.z.cash/protocol/protocol.pdf#nbits
    //
    // The zcashd implementation performs to_expanded() on f64,
    // and then does an inverse division:
    // https://github.com/zcash/zcash/blob/d6e2fada844373a8554ee085418e68de4b593a6c/src/rpc/blockchain.cpp#L46-L73
    //
    // But in Zebra we divide the high 128 bits of each expanded difficulty. This gives
    // a similar result, because the lower 128 bits are insignificant after conversion
    // to `f64` with a 53-bit mantissa.
    //
    // `pow_limit >> 128 / difficulty >> 128` is the same as the work calculation
    // `(2^256 / pow_limit) / (2^256 / difficulty)`, but it's a bit more accurate.
    //
    // To simplify the calculation, we don't scale for leading zeroes. (Bitcoin's
    // difficulty currently uses 68 bits, so even it would still have full precision
    // using this calculation.)

    // Get expanded difficulties (256 bits), these are the inverse of the work
    let pow_limit: U256 = network.target_difficulty_limit().into();
    let Some(difficulty) = difficulty_threshold.to_expanded() else {
        return Ok(0.0);
    };

    // Shift out the lower 128 bits (256 bits, but the top 128 are all zeroes)
    let pow_limit = pow_limit >> 128;
    let difficulty = U256::from(difficulty) >> 128;

    // Convert to u128 then f64.
    // We could also convert U256 to String, then parse as f64, but that's slower.
    let pow_limit = pow_limit.as_u128() as f64;
    let difficulty = difficulty.as_u128() as f64;

    // Invert the division to give approximately: `work(difficulty) / work(pow_limit)`
    Ok(pow_limit / difficulty)
}

/// Commands for the `addnode` RPC method.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize, JsonSchema)]
pub enum AddNodeCommand {
    /// Add a node to the address book.
    #[serde(rename = "add")]
    Add,
}

/// Response to a `gettxout` RPC request.
///
/// See the notes for the [`Rpc::get_tx_out` method].
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct GetTxOutResponse(Option<types::transaction::OutputObject>);
