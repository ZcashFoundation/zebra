//! Types and functions for the `getblocktemplate` RPC.

pub mod constants;
pub mod parameters;
pub(crate) mod precompute;
pub mod proposal;
pub mod zip317;

#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    fmt::{self},
    sync::{Arc, Mutex},
};

use derive_getters::Getters;
use derive_new::new;
use jsonrpsee::core::RpcResult;
use jsonrpsee_types::{ErrorCode, ErrorObject};
use rand::{rand_core::UnwrapErr, rngs::SysRng, Rng};
use tokio::sync::{
    mpsc::{self, error::TrySendError},
    OwnedSemaphorePermit, Semaphore, TryAcquireError,
};
use tower::{Service, ServiceExt};
use zcash_keys::address::Address;
use zcash_protocol::memo::MemoBytes;

use zcash_script::{opcode::PushValue, pv::push_value};
use zebra_chain::{
    amount::{self, Amount, NonNegative},
    block::{
        self, Block, ChainHistoryBlockTxAuthCommitmentHash, MAX_BLOCK_BYTES, ZCASH_BLOCK_VERSION,
    },
    chain_sync_status::ChainSyncStatus,
    chain_tip::ChainTip,
    parameters::{subsidy::subsidy_is_valid, Network, NetworkUpgrade, ShieldedPoolFreezes},
    serialization::DateTime32,
    transaction::VerifiedUnminedTx,
    transparent::{PqFormat, PqLock, PqScheme},
    work::difficulty::{CompactDifficulty, ExpandedDifficulty},
};
// Required for trait method `.bytes_in_display_order()` used indirectly in Debug impl
#[allow(unused_imports)]
use zebra_chain::serialization::BytesInDisplayOrder;

use zebra_consensus::{router::service_trait::BlockVerifierService, MAX_BLOCK_SIGOPS};
use zebra_node_services::mempool::{self, TransactionDependencies};
use zebra_state::GetBlockTemplateChainInfo;

use crate::{
    config::{
        self,
        mining::{ZEBRA_COINBASE_MARKER, ZEBRA_COINBASE_SEPARATOR},
    },
    methods::types::{
        default_roots::DefaultRoots, long_poll::LongPollId, transaction::TransactionTemplate,
    },
    server::error::{MapError, OkOrError},
    SubmitBlockChannel,
};

use constants::{
    CAPABILITIES_FIELD, MAX_TIME_SINCE_CHAIN_TIP, MUTABLE_FIELD, NONCE_RANGE_FIELD,
    NOT_SYNCED_ERROR_CODE,
};
pub use parameters::{
    GetBlockTemplateCapability, GetBlockTemplateParameters, GetBlockTemplateRequestMode,
};
pub use proposal::{BlockProposalResponse, BlockTemplateTimeSource};

/// An alias to indicate that a usize value represents the depth of in-block dependencies of a
/// transaction.
///
/// See the `dependencies_depth()` function in [`zip317`] for more details.
#[cfg(test)]
type InBlockTxDependenciesDepth = usize;

/// A serialized `getblocktemplate` RPC response in template mode.
///
/// This is the output of the `getblocktemplate` RPC in the default 'template' mode. See
/// [`BlockProposalResponse`] for the output in 'proposal' mode.
#[allow(clippy::too_many_arguments)]
#[derive(Clone, Eq, PartialEq, serde::Serialize, serde::Deserialize, Getters, new)]
pub struct BlockTemplateResponse {
    /// The getblocktemplate RPC capabilities supported by Zebra.
    ///
    /// At the moment, Zebra does not support any of the extra capabilities from the specification:
    /// - `proposal`: <https://en.bitcoin.it/wiki/BIP_0023#Block_Proposal>
    /// - `longpoll`: <https://en.bitcoin.it/wiki/BIP_0022#Optional:_Long_Polling>
    /// - `serverlist`: <https://en.bitcoin.it/wiki/BIP_0023#Logical_Services>
    ///
    /// By the above, Zebra will always return an empty vector here.
    pub(crate) capabilities: Vec<String>,

    /// The version of the block format.
    /// Always 4 for new Zcash blocks.
    pub(crate) version: u32,

    /// The hash of the previous block.
    #[serde(rename = "previousblockhash")]
    #[serde(with = "hex")]
    #[getter(copy)]
    pub(crate) previous_block_hash: block::Hash,

    /// The block commitment for the new block's header.
    ///
    /// Same as [`DefaultRoots::block_commitments_hash`], see that field for details.
    #[serde(rename = "blockcommitmentshash")]
    #[serde(with = "hex")]
    #[getter(copy)]
    pub(crate) block_commitments_hash: ChainHistoryBlockTxAuthCommitmentHash,

    /// Legacy backwards-compatibility header root field.
    ///
    /// Same as [`DefaultRoots::block_commitments_hash`], see that field for details.
    #[serde(rename = "lightclientroothash")]
    #[serde(with = "hex")]
    #[getter(copy)]
    pub(crate) light_client_root_hash: ChainHistoryBlockTxAuthCommitmentHash,

    /// Legacy backwards-compatibility header root field.
    ///
    /// Same as [`DefaultRoots::block_commitments_hash`], see that field for details.
    #[serde(rename = "finalsaplingroothash")]
    #[serde(with = "hex")]
    #[getter(copy)]
    pub(crate) final_sapling_root_hash: ChainHistoryBlockTxAuthCommitmentHash,

    /// The block header roots for the transactions in the block template.
    ///
    /// If the transactions in the block template are modified, these roots must be recalculated
    /// [according to the specification](https://zcash.github.io/rpc/getblocktemplate.html).
    #[serde(rename = "defaultroots")]
    pub(crate) default_roots: DefaultRoots,

    /// The non-coinbase transactions selected for this block template.
    pub(crate) transactions: Vec<TransactionTemplate<amount::NonNegative>>,

    /// The coinbase transaction generated from `transactions` and `height`.
    #[serde(rename = "coinbasetxn")]
    pub(crate) coinbase_txn: TransactionTemplate<amount::NegativeOrZero>,

    /// An ID that represents the chain tip and mempool contents for this template.
    #[serde(rename = "longpollid")]
    #[getter(copy)]
    pub(crate) long_poll_id: LongPollId,

    /// The expected difficulty for the new block displayed in expanded form.
    #[serde(with = "hex")]
    #[getter(copy)]
    pub(crate) target: ExpandedDifficulty,

    /// > For each block other than the genesis block, nTime MUST be strictly greater than
    /// > the median-time-past of that block.
    ///
    /// <https://zips.z.cash/protocol/protocol.pdf#blockheader>
    #[serde(rename = "mintime")]
    #[getter(copy)]
    pub(crate) min_time: DateTime32,

    /// Hardcoded list of block fields the miner is allowed to change.
    pub(crate) mutable: Vec<String>,

    /// A range of valid nonces that goes from `u32::MIN` to `u32::MAX`.
    #[serde(rename = "noncerange")]
    pub(crate) nonce_range: String,

    /// Max legacy signature operations in the block.
    #[serde(rename = "sigoplimit")]
    pub(crate) sigop_limit: u32,

    /// Max block size in bytes
    #[serde(rename = "sizelimit")]
    pub(crate) size_limit: u64,

    /// > the current time as seen by the server (recommended for block time).
    /// > note this is not necessarily the system clock, and must fall within the mintime/maxtime rules
    ///
    /// <https://en.bitcoin.it/wiki/BIP_0022#Block_Template_Request>
    #[serde(rename = "curtime")]
    #[getter(copy)]
    pub(crate) cur_time: DateTime32,

    /// The expected difficulty for the new block displayed in compact form.
    #[serde(with = "hex")]
    #[getter(copy)]
    pub(crate) bits: CompactDifficulty,

    /// The height of the next block in the best chain.
    // Optional TODO: use Height type, but check that deserialized heights are within Height::MAX
    pub(crate) height: u32,

    /// > the maximum time allowed
    ///
    /// <https://en.bitcoin.it/wiki/BIP_0023#Mutations>
    ///
    /// Zebra adjusts the minimum and current times for testnet minimum difficulty blocks,
    /// so we need to tell miners what the maximum valid time is.
    ///
    /// This field is not in `zcashd` or the Zcash RPC reference yet.
    ///
    /// Currently, some miners just use `min_time` or `cur_time`. Others calculate `max_time` from the
    /// fixed 90 minute consensus rule, or a smaller fixed interval (like 1000s).
    /// Some miners don't check the maximum time. This can cause invalid blocks after network downtime,
    /// a significant drop in the hash rate, or after the testnet minimum difficulty interval.
    #[serde(rename = "maxtime")]
    #[getter(copy)]
    pub(crate) max_time: DateTime32,

    /// > only relevant for long poll responses:
    /// > indicates if work received prior to this response remains potentially valid (default)
    /// > and should have its shares submitted;
    /// > if false, the miner may wish to discard its share queue
    ///
    /// <https://en.bitcoin.it/wiki/BIP_0022#Optional:_Long_Polling>
    ///
    /// This field is not in `zcashd` or the Zcash RPC reference yet.
    ///
    /// In Zebra, `submit_old` is `false` when the tip block changed or max time is reached,
    /// and `true` if only the mempool transactions have changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(default)]
    #[serde(rename = "submitold")]
    #[getter(copy)]
    pub(crate) submit_old: Option<bool>,
}

impl fmt::Debug for BlockTemplateResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A block with a lot of transactions can be extremely long in logs.
        let mut transactions_truncated = self.transactions.clone();
        if self.transactions.len() > 4 {
            // Remove transaction 3 onwards, but leave the last transaction
            let end = self.transactions.len() - 2;
            transactions_truncated.splice(3..=end, Vec::new());
        }

        f.debug_struct("GetBlockTemplate")
            .field("capabilities", &self.capabilities)
            .field("version", &self.version)
            .field("previous_block_hash", &self.previous_block_hash)
            .field("block_commitments_hash", &self.block_commitments_hash)
            .field("light_client_root_hash", &self.light_client_root_hash)
            .field("final_sapling_root_hash", &self.final_sapling_root_hash)
            .field("default_roots", &self.default_roots)
            .field("transaction_count", &self.transactions.len())
            .field("transactions", &transactions_truncated)
            .field("coinbase_txn", &self.coinbase_txn)
            .field("long_poll_id", &self.long_poll_id)
            .field("target", &self.target)
            .field("min_time", &self.min_time)
            .field("mutable", &self.mutable)
            .field("nonce_range", &self.nonce_range)
            .field("sigop_limit", &self.sigop_limit)
            .field("size_limit", &self.size_limit)
            .field("cur_time", &self.cur_time)
            .field("bits", &self.bits)
            .field("height", &self.height)
            .field("max_time", &self.max_time)
            .field("submit_old", &self.submit_old)
            .finish()
    }
}

impl BlockTemplateResponse {
    /// Returns a `Vec` of capabilities supported by the `getblocktemplate` RPC
    pub fn all_capabilities() -> Vec<String> {
        CAPABILITIES_FIELD.iter().map(ToString::to_string).collect()
    }

    /// Returns a new [`BlockTemplateResponse`] struct, based on the supplied arguments and defaults.
    ///
    /// The result of this method only depends on the supplied arguments and constants.
    #[allow(clippy::too_many_arguments, clippy::unwrap_in_result)]
    pub(crate) fn new_internal(
        net: &Network,
        coinbase_cache: &CoinbaseCache,
        miner_params: &MinerParams,
        chain_info: &GetBlockTemplateChainInfo,
        long_poll_id: LongPollId,
        #[cfg(not(test))] mempool_txs: Vec<VerifiedUnminedTx>,
        #[cfg(test)] mempool_txs: Vec<(InBlockTxDependenciesDepth, VerifiedUnminedTx)>,
        submit_old: Option<bool>,
    ) -> RpcResult<Self> {
        // Determine the next block height.
        let height = chain_info
            .tip_height
            .next()
            .expect("chain tip must be below Height::MAX");

        // Convert transactions into TransactionTemplates.
        #[cfg(not(test))]
        let (mut mempool_tx_templates, mempool_txs): (
            Vec<TransactionTemplate<NonNegative>>,
            Vec<_>,
        ) = mempool_txs.into_iter().map(|tx| ((&tx).into(), tx)).unzip();

        // Transaction selection returns transactions in an arbitrary order,
        // but Zebra's snapshot tests expect the same order every time.
        //
        // # Correctness
        //
        // Transactions that spend outputs created in the same block must appear
        // after the transactions that create those outputs.
        #[cfg(test)]
        let (mut mempool_tx_templates, mempool_txs): (Vec<_>, Vec<_>) = {
            let mut mempool_txs_with_templates: Vec<(
                InBlockTxDependenciesDepth,
                TransactionTemplate<amount::NonNegative>,
                VerifiedUnminedTx,
            )> = mempool_txs
                .into_iter()
                .map(|(min_tx_index, tx)| (min_tx_index, (&tx).into(), tx))
                .collect();

            // `zcashd` sorts in serialized data order, excluding the length byte.
            // It sometimes seems to do this, but other times the order is arbitrary.
            // Sort by hash, this is faster.
            mempool_txs_with_templates.sort_by_key(|(min_tx_index, tx_template, _tx)| {
                (*min_tx_index, tx_template.hash.bytes_in_display_order())
            });

            mempool_txs_with_templates
                .into_iter()
                .map(|(_, template, tx)| (template, tx))
                .unzip()
        };

        // BIP 22 dependencies refer to the final, 1-based template order, not mempool order.
        let mut transaction_indices = HashMap::with_capacity(mempool_txs.len());
        for (index, (template, tx)) in mempool_tx_templates
            .iter_mut()
            .zip(&mempool_txs)
            .enumerate()
        {
            template.depends = tx
                .transaction
                .transaction
                .transparent_bundle()
                .into_iter()
                .flat_map(|bundle| bundle.prevouts())
                .filter_map(|prevout| transaction_indices.get(prevout.hash()).copied())
                .collect();
            template.depends.sort_unstable();
            template.depends.dedup();
            transaction_indices.insert(
                template.hash.0,
                u16::try_from(index + 1)
                    .expect("a 2 MB block has fewer than 65536 valid transactions"),
            );
        }

        let txs_fee = mempool_txs
            .iter()
            .map(|tx| tx.miner_fee)
            .sum::<amount::Result<Amount<NonNegative>>>()
            .expect("mempool tx fees must be non-negative");

        let parent_nsm_value_balance = nsm_value_balance_for_next_block(net, chain_info);

        // Reuse the cached coinbase for this height and fee, and only build (and re-prove, for a
        // shielded address) as a last resort — caching the result so subsequent requests for the
        // same height and fees reuse it.
        let coinbase_txn = coinbase_cache
            .get(height, txs_fee, parent_nsm_value_balance)
            .map(RpcResult::Ok)
            .unwrap_or_else(|| {
                let coinbase_txn = TransactionTemplate::new_coinbase_with_parent_pools(
                    net,
                    height,
                    miner_params,
                    txs_fee,
                    parent_nsm_value_balance,
                )
                .map_misc_error()?;

                coinbase_cache.store(
                    height,
                    txs_fee,
                    parent_nsm_value_balance,
                    coinbase_txn.clone(),
                );

                Ok(coinbase_txn)
            })?;

        let default_roots = DefaultRoots::from_coinbase(
            net,
            height,
            &coinbase_txn,
            chain_info.chain_history_root,
            &mempool_txs,
        );

        // Convert difficulty
        let target = chain_info
            .expected_difficulty
            .to_expanded()
            .expect("state always returns a valid difficulty value");

        // Convert default values
        let capabilities: Vec<String> = Self::all_capabilities();
        let mutable: Vec<String> = MUTABLE_FIELD.iter().map(ToString::to_string).collect();

        tracing::debug!(
            selected_txs = ?mempool_txs
                .iter()
                .map(|tx| (tx.transaction.id.mined_id(), tx.unpaid_actions))
                .collect::<Vec<_>>(),
            "creating template ... "
        );

        Ok(BlockTemplateResponse {
            capabilities,

            version: ZCASH_BLOCK_VERSION,

            previous_block_hash: chain_info.tip_hash,
            block_commitments_hash: default_roots.block_commitments_hash,
            light_client_root_hash: default_roots.block_commitments_hash,
            final_sapling_root_hash: default_roots.block_commitments_hash,
            default_roots,

            transactions: mempool_tx_templates,

            coinbase_txn,

            long_poll_id,

            target,

            min_time: chain_info.min_time,

            mutable,

            nonce_range: NONCE_RANGE_FIELD.to_string(),

            sigop_limit: MAX_BLOCK_SIGOPS,

            size_limit: MAX_BLOCK_BYTES,

            cur_time: chain_info.cur_time,

            bits: chain_info.expected_difficulty,

            height: height.0,

            max_time: chain_info.max_time,

            submit_old,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
/// A `getblocktemplate` RPC response.
pub enum GetBlockTemplateResponse {
    /// `getblocktemplate` RPC request in template mode.
    TemplateMode(Box<BlockTemplateResponse>),

    /// `getblocktemplate` RPC request in proposal mode.
    ProposalMode(BlockProposalResponse),
}

impl GetBlockTemplateResponse {
    /// Returns the inner template, if the response is in template mode.
    pub fn try_into_template(self) -> Option<BlockTemplateResponse> {
        match self {
            Self::TemplateMode(template) => Some(*template),
            Self::ProposalMode(_) => None,
        }
    }

    /// Returns the inner proposal, if the response is in proposal mode.
    pub fn try_into_proposal(self) -> Option<BlockProposalResponse> {
        match self {
            Self::TemplateMode(_) => None,
            Self::ProposalMode(proposal) => Some(proposal),
        }
    }
}

/// Miner parameters.
#[derive(Clone, Debug)]
pub struct MinerParams {
    /// Address for receiving miner subsidy and tx fees.
    addr: Address,

    /// Optional data to include in the coinbase input script, or in a V7 coinbase bundle.
    data: Option<PushValue>,

    /// Optional shielded memo for the miner's coinbase transaction.
    ///
    /// Applies only if [`Self::addr`] contains a shielded component.
    memo: Option<MemoBytes>,

    /// The shielded pools that the coinbase transaction must not pay into.
    pub(crate) rejected_pools: Vec<ShieldedPool>,

    /// The shielded pool freezes. No block template has a component in a frozen pool.
    pub(crate) shielded_pool_freezes: ShieldedPoolFreezes,
}

pub use zebra_chain::shielded_pool::ShieldedPool;

/// Returns the pool that a coinbase transaction at `height` pays an Orchard receiver into, or
/// `None` before NU5, when it can't pay one.
pub(crate) fn orchard_receiver_pool(net: &Network, height: block::Height) -> Option<ShieldedPool> {
    match NetworkUpgrade::current(net, height) {
        upgrade if upgrade >= NetworkUpgrade::Nu6_3 => Some(ShieldedPool::Ironwood),
        upgrade if upgrade >= NetworkUpgrade::Nu5 => Some(ShieldedPool::Orchard),
        _ => None,
    }
}

/// Returns the pool that a coinbase transaction at `height` pays a Sapling receiver into, or
/// `None` from NU8, when it can't pay one.
///
/// ZIP 219 forbids Sapling outputs in coinbase transactions from NU8.
pub(crate) fn sapling_receiver_pool(net: &Network, height: block::Height) -> Option<ShieldedPool> {
    (NetworkUpgrade::current(net, height) < NetworkUpgrade::Nu8).then_some(ShieldedPool::Sapling)
}

/// Returns `true` if the coinbase transaction of a block at `height` is a V7 transaction
/// ([ZIP 248]).
///
/// From NU8, the coinbase is a V7 transaction, except at a height that has lockbox disbursements:
/// a V7 coinbase states the whole funding stream as its deposit, so no V7 coinbase is valid in such
/// a block, and an earlier version stays valid.
///
/// Only a V7 coinbase transaction can pay a post-quantum (PQ) P2SH receiver ([ZIP 273]), because
/// PQ outputs are part of the V7 transparent bundle.
///
/// [ZIP 248]: https://zips.z.cash/zip-0248
/// [ZIP 273]: https://zips.z.cash/zip-0273
pub(crate) fn coinbase_is_v7(net: &Network, height: block::Height) -> bool {
    NetworkUpgrade::current(net, height) >= NetworkUpgrade::Nu8
        && net.lockbox_disbursements(height).is_empty()
}

/// Builds the coinbase data for a block Zebra constructs: the [`ZEBRA_COINBASE_MARKER`],
/// followed by the [`ZEBRA_COINBASE_SEPARATOR`] and `extra` when `extra` is non-empty.
fn coinbase_data(extra: &[u8]) -> Vec<u8> {
    let mut bytes = ZEBRA_COINBASE_MARKER.as_bytes().to_vec();
    if !extra.is_empty() {
        bytes.extend_from_slice(ZEBRA_COINBASE_SEPARATOR.as_bytes());
        bytes.extend_from_slice(extra);
    }
    bytes
}

impl MinerParams {
    /// Creates a new instance of [`MinerParams`].
    // The `push_value` below `expect`s a type-guaranteed invariant (`extra_coinbase_data` is
    // length-validated), not a recoverable error.
    #[allow(clippy::unwrap_in_result)]
    pub fn new(net: &Network, conf: config::mining::Config) -> Result<Self, MinerParamsError> {
        let addr = conf
            .miner_address
            .map(|addr| Address::try_from_zcash_address(net, addr))
            .ok_or(MinerParamsError::MissingAddr)??;

        // Consensus rules reject an output that pays a scheme they don't define, so a block
        // template can't pay a PQ receiver with such a scheme. `zcash_address` accepts every
        // scheme byte, as a consumer of an address must.
        if let Some(lock) = pq_receiver_lock(&addr) {
            if !lock.is_defined() {
                return Err(MinerParamsError::InvalidAddr(
                    zcash_address::ConversionError::User(
                        "the post-quantum receiver has a signature scheme that consensus rules \
                         don't define",
                    ),
                ));
            }
        }

        // Always tag the coinbase with the Zebra marker, even without configured
        // `extra_coinbase_data`, so every block Zebra builds is identifiable. The type of
        // `extra_coinbase_data` bounds its length, so the marker, separator, and data always fit in
        // a single push.
        let user_data = conf.extra_coinbase_data.as_deref().unwrap_or_default();
        let data = Some(
            push_value(&coinbase_data(user_data.as_bytes()))
                .expect("coinbase data fits in a push: extra_coinbase_data is length-validated"),
        );

        let memo = conf
            .miner_memo
            .map(|memo| MemoBytes::from_bytes(memo.as_bytes()))
            .transpose()?;

        Ok(Self {
            addr,
            data,
            memo,
            rejected_pools: Vec::new(),
            shielded_pool_freezes: ShieldedPoolFreezes::builtin(net),
        })
    }

    /// Returns the miner address.
    pub fn addr(&self) -> &Address {
        &self.addr
    }

    /// Returns the miner data.
    pub fn data(&self) -> &Option<PushValue> {
        &self.data
    }

    /// Returns the miner memo.
    pub fn memo(&self) -> Option<&MemoBytes> {
        self.memo.as_ref()
    }

    /// Returns the post-quantum (PQ) P2SH receiver of the miner address ([ZIP 273]), as the lock
    /// of the PQ output that pays it, if the address has one.
    ///
    /// [ZIP 273]: https://zips.z.cash/zip-0273
    pub fn pq_receiver(&self) -> Option<PqLock> {
        pq_receiver_lock(&self.addr)
    }

    /// Returns `true` if a coinbase transaction on `net` can pay the miner address outside `pools`
    /// once every network upgrade that `net` schedules is active.
    ///
    /// An Orchard receiver is judged by the pool it is paid into from then on: the Ironwood pool,
    /// or the Orchard pool on a network that never activates NU6.3. It can't be paid on a network
    /// that never activates NU5. A Sapling receiver can't be paid on a network that activates NU8.
    /// A post-quantum (PQ) P2SH receiver can be paid only on a network that activates NU8.
    /// On a network that has not reached its NU5, NU6.3 or NU8 height yet, a coinbase transaction
    /// can still be left without a receiver.
    pub fn has_receiver_outside(&self, pools: &[ShieldedPool], net: &Network) -> bool {
        let is_scheduled = |upgrade: NetworkUpgrade| upgrade.activation_height(net).is_some();
        let orchard_pool = if is_scheduled(NetworkUpgrade::Nu6_3) {
            Some(ShieldedPool::Ironwood)
        } else if is_scheduled(NetworkUpgrade::Nu5) {
            Some(ShieldedPool::Orchard)
        } else {
            None
        };
        let sapling_pool = (!is_scheduled(NetworkUpgrade::Nu8)).then_some(ShieldedPool::Sapling);
        let pays_pq = is_scheduled(NetworkUpgrade::Nu8);

        self.can_be_paid_outside(pools, orchard_pool, sapling_pool, pays_pq)
    }

    /// Returns the lowest height from which `freezes`, alone or with the `rejected_pools`, leave a
    /// coinbase transaction on `net` without a receiver of the miner address to pay, or `None` if
    /// they never do.
    ///
    /// A coinbase transaction pays into neither the frozen pools nor the rejected pools. This only
    /// counts heights where the address has a receiver outside the rejected pools alone, so the
    /// freezes are always part of the reason. Along with the height, it returns the pools frozen
    /// there, and whether the `rejected_pools` are part of the reason too, because the frozen pools
    /// alone leave a receiver.
    pub fn first_height_frozen_pools_leave_without_receiver(
        &self,
        net: &Network,
        freezes: &ShieldedPoolFreezes,
        rejected_pools: &[ShieldedPool],
    ) -> Option<(block::Height, Vec<ShieldedPool>, bool)> {
        let first_freeze_height = freezes.heights().min()?;

        // The receivers that a coinbase transaction can pay change only at freeze heights and at
        // network upgrade activations.
        let activations = net
            .full_activation_list()
            .into_iter()
            .map(|(height, _)| height)
            .filter(|height| *height > first_freeze_height);
        let mut heights: Vec<block::Height> = freezes.heights().chain(activations).collect();
        heights.sort();

        heights.into_iter().find_map(|height| {
            let frozen_pools = freezes.frozen_pools(height);
            let excluded_pools: Vec<ShieldedPool> =
                frozen_pools.iter().chain(rejected_pools).copied().collect();
            let orchard_pool = orchard_receiver_pool(net, height);
            let sapling_pool = sapling_receiver_pool(net, height);
            let pays_pq = coinbase_is_v7(net, height);
            let is_payable = |pools: &[ShieldedPool]| {
                self.can_be_paid_outside(pools, orchard_pool, sapling_pool, pays_pq)
            };

            (is_payable(rejected_pools) && !is_payable(&excluded_pools)).then(|| {
                let is_rejection_needed = is_payable(&frozen_pools);
                (height, frozen_pools, is_rejection_needed)
            })
        })
    }

    /// Returns `true` if the miner address has a Sapling receiver, and a coinbase transaction on
    /// `net` can't pay the address from NU8 because it has no other receiver it can pay.
    ///
    /// ZIP 219 forbids Sapling outputs in coinbase transactions from NU8, and asks block template
    /// software to reject a Sapling-only miner address with a clear error. This is `false` on a
    /// network that doesn't schedule NU8.
    pub fn is_sapling_only(&self, net: &Network) -> bool {
        let has_sapling_receiver = match &self.addr {
            Address::Unified(addr) => addr.sapling().is_some(),
            Address::Sapling(_) => true,
            _ => false,
        };

        has_sapling_receiver
            && NetworkUpgrade::Nu8.activation_height(net).is_some()
            && !self.has_receiver_outside(&[], net)
    }

    /// Returns `true` if a coinbase transaction that pays an Orchard receiver into `orchard_pool`
    /// and a Sapling receiver into `sapling_pool`, or can't pay one when its pool is `None`, and
    /// that can pay a post-quantum (PQ) P2SH receiver if `pays_pq` is `true`, can pay the miner
    /// address outside `pools`.
    pub(crate) fn can_be_paid_outside(
        &self,
        pools: &[ShieldedPool],
        orchard_pool: Option<ShieldedPool>,
        sapling_pool: Option<ShieldedPool>,
        pays_pq: bool,
    ) -> bool {
        let is_open = |pool: Option<ShieldedPool>| pool.is_some_and(|pool| !pools.contains(&pool));

        match &self.addr {
            Address::Unified(addr) => {
                addr.transparent()
                    .and_then(zcash_keys::address::TransparentReceiver::legacy)
                    .is_some()
                    || (addr.pq_p2sh().is_some() && pays_pq)
                    || (addr.sapling().is_some() && is_open(sapling_pool))
                    || (addr.orchard().is_some() && is_open(orchard_pool))
            }
            Address::Sapling(_) => is_open(sapling_pool),
            // A transparent address, or an address that no coinbase transaction can pay.
            _ => true,
        }
    }

    /// Returns `true` if the coinbase transaction that pays these parameters can have a shielded
    /// output, which needs a proof that takes seconds to build.
    ///
    /// This follows the receiver that `TransactionTemplate::new_coinbase()` pays: a unified
    /// address falls back to its transparent receiver when it has no shielded receiver outside
    /// the rejected pools. An Orchard receiver counts unless both of the pools that it can be paid
    /// into are rejected, because the pool depends on the height.
    ///
    /// A Sapling receiver counts for the same reason, but from NU8 it isn't paid
    /// ([ZIP 219](https://zips.z.cash/zip-0219)), so this can be `true` for a coinbase transaction
    /// that pays a transparent receiver.
    pub fn has_shielded_component(&self) -> bool {
        use ShieldedPool::{Ironwood, Orchard, Sapling};
        let rejected = |pool| self.rejected_pools.contains(&pool);

        match &self.addr {
            Address::Unified(addr) => {
                (addr.orchard().is_some() && !(rejected(Orchard) && rejected(Ironwood)))
                    || (addr.sapling().is_some() && !rejected(Sapling))
            }
            Address::Sapling(_) => !rejected(Sapling),
            _ => false,
        }
    }

    /// Randomizes the memo.
    pub fn randomize_memo(&mut self) {
        let mut random = [0u8; 512];
        UnwrapErr(SysRng).fill_bytes(&mut random);
        self.memo = Some(MemoBytes::from_bytes(&random).unwrap());
    }

    /// Randomizes the miner data, keeping the `🦓` marker prefix and separator.
    pub fn randomize_data(&mut self) {
        let mut random = [0u8; 32];
        UnwrapErr(SysRng).fill_bytes(&mut random);
        self.data = push_value(&coinbase_data(&random));
    }
}

impl From<Address> for MinerParams {
    fn from(addr: Address) -> Self {
        Self {
            addr,
            data: None,
            memo: None,
            rejected_pools: Vec::new(),
            shielded_pool_freezes: ShieldedPoolFreezes::default(),
        }
    }
}

/// Returns the lock of the PQ output that pays the post-quantum (PQ) P2SH receiver of `addr`, if
/// it has one.
///
/// A PQ P2SH receiver selects PQ output format 0 ([ZIP 273]).
///
/// [ZIP 273]: https://zips.z.cash/zip-0273
fn pq_receiver_lock(addr: &Address) -> Option<PqLock> {
    let Address::Unified(addr) = addr else {
        return None;
    };
    let receiver = addr.pq_p2sh()?;

    Some(PqLock {
        format: PqFormat::ZERO,
        scheme: PqScheme::from_u8(receiver.scheme().to_u8()),
        commitment: *receiver.commitment(),
    })
}

/// Errors that can occur when creating [`MinerParams`].
#[derive(Debug, thiserror::Error)]
pub enum MinerParamsError {
    #[error("Missing miner address")]
    MissingAddr,
    #[error("Invalid miner address: {0}")]
    InvalidAddr(zcash_address::ConversionError<&'static str>),
    #[error(transparent)]
    InvalidMemo(#[from] zcash_protocol::memo::Error),
}

impl From<zcash_address::ConversionError<&'static str>> for MinerParamsError {
    fn from(err: zcash_address::ConversionError<&'static str>) -> Self {
        Self::InvalidAddr(err)
    }
}

/// Returns the parent NSM balance when the next block's subsidy depends on it.
///
/// Before deployment, a coinbase built ahead of time without the balance is cached under `None`.
pub(crate) fn nsm_value_balance_for_next_block(
    network: &Network,
    chain_info: &GetBlockTemplateChainInfo,
) -> Option<Amount<NonNegative>> {
    let height = chain_info.tip_height.next().ok()?;
    zebra_chain::parameters::subsidy::nsm_reissuance_is_active(height, network)
        .then(|| chain_info.chain_value_pools.nsm_amount())
}

/// Caches coinbases by height, parent NSM balance, and gross transaction fees.
///
/// Shielded coinbases require expensive proofs. Keep zero-fee sizing and real-fee coinbases for
/// the selected context, discarding old proof completions rather than evicting newer work.
/// Gross fees remain distinct even when they round to the same miner payout.
#[derive(Clone, Default)]
pub(crate) struct CoinbaseCache(Arc<Mutex<CachedCoinbases>>);

/// The context selected by the latest request and its bounded fee variants.
#[derive(Default)]
struct CachedCoinbases {
    context: Option<(block::Height, Option<Amount<NonNegative>>)>,
    transactions: HashMap<Amount<NonNegative>, TransactionTemplate<amount::NegativeOrZero>>,
}

impl CoinbaseCache {
    /// Selects the context before a template starts constructing either coinbase.
    fn select(&self, height: block::Height, parent_nsm_value_balance: Option<Amount<NonNegative>>) {
        let mut cache = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.context != Some((height, parent_nsm_value_balance)) {
            cache.context = Some((height, parent_nsm_value_balance));
            cache.transactions.clear();
        }
    }

    /// Returns a built fee variant without reviving a superseded template's context.
    fn get(
        &self,
        height: block::Height,
        fee: Amount<NonNegative>,
        parent_nsm_value_balance: Option<Amount<NonNegative>>,
    ) -> Option<TransactionTemplate<amount::NegativeOrZero>> {
        let cache = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cache.context != Some((height, parent_nsm_value_balance)) {
            return None;
        }
        cache.transactions.get(&fee).cloned()
    }

    /// Stores a completed build only if its height and parent balance are still selected.
    fn store(
        &self,
        height: block::Height,
        fee: Amount<NonNegative>,
        parent_nsm_value_balance: Option<Amount<NonNegative>>,
        coinbase: TransactionTemplate<amount::NegativeOrZero>,
    ) {
        let mut cache = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *cache
            .context
            .get_or_insert((height, parent_nsm_value_balance))
            != (height, parent_nsm_value_balance)
        {
            return;
        }
        let map = &mut cache.transactions;
        // Fee churn must not evict the zero-fee sizing coinbase or grow the cache without bound.
        if !map.contains_key(&fee) && map.len() >= 4 {
            let evict_key = map
                .keys()
                .copied()
                .find(|&f| f != Amount::<NonNegative>::zero());
            if let Some(key) = evict_key {
                map.remove(&key);
            }
        }
        map.insert(fee, coinbase);
    }
}

/// The number of permits held for each long poll ID.
type ParkedLongPollIds = Arc<Mutex<HashMap<LongPollId, usize>>>;

/// Bounds the number of concurrent parked `getblocktemplate` long-poll requests.
#[derive(Clone, Debug)]
pub(crate) struct LongPollLimiter {
    permits: Arc<Semaphore>,
    /// The long poll IDs that permit holders are waiting on, so a request can tell whether it
    /// would park on the same work before it reads the state.
    parked_ids: ParkedLongPollIds,
    #[cfg(test)]
    max_permits: usize,
}

impl Default for LongPollLimiter {
    fn default() -> Self {
        Self::new(config::rpc::DEFAULT_MAX_LONG_POLLS)
    }
}

impl LongPollLimiter {
    /// Creates a new limiter allowing up to `max_permits` concurrent parked long polls.
    pub(crate) fn new(max_permits: usize) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(max_permits)),
            parked_ids: ParkedLongPollIds::default(),
            #[cfg(test)]
            max_permits,
        }
    }

    /// Acquires a permit to park a `getblocktemplate` long poll on `long_poll_id`, or returns
    /// `ErrorCode::ServerIsBusy` (`-32009`) if the cap is reached.
    pub(crate) fn try_acquire(&self, long_poll_id: LongPollId) -> RpcResult<LongPollPermit> {
        match Arc::clone(&self.permits).try_acquire_owned() {
            Ok(permit) => {
                metrics::gauge!("rpc.getblocktemplate.active_long_polls").increment(1.0);
                *lock_parked_ids(&self.parked_ids)
                    .entry(long_poll_id)
                    .or_default() += 1;
                Ok(LongPollPermit {
                    _permit: permit,
                    long_poll_id,
                    parked_ids: Arc::clone(&self.parked_ids),
                })
            }
            Err(TryAcquireError::NoPermits) => Err(ErrorObject::owned(
                ErrorCode::ServerIsBusy.code(),
                "too many active getblocktemplate long polls, try again later",
                None::<()>,
            )),
            Err(TryAcquireError::Closed) => {
                unreachable!("the long-poll semaphore is never closed")
            }
        }
    }

    /// Returns `true` if all long-poll permits are held.
    pub(crate) fn is_full(&self) -> bool {
        self.permits.available_permits() == 0
    }

    /// Returns `true` if a permit holder is parked on `long_poll_id`.
    pub(crate) fn is_currently_parked(&self, long_poll_id: LongPollId) -> bool {
        lock_parked_ids(&self.parked_ids).contains_key(&long_poll_id)
    }

    /// Returns the number of currently active parked long-poll permits.
    #[cfg(test)]
    pub(crate) fn active(&self) -> usize {
        self.max_permits
            .saturating_sub(self.permits.available_permits())
    }
}

/// Locks `parked_ids`, recovering the map if a previous holder panicked.
///
/// Every update leaves the map consistent, so a poisoned lock holds valid counts.
fn lock_parked_ids(
    parked_ids: &ParkedLongPollIds,
) -> std::sync::MutexGuard<'_, HashMap<LongPollId, usize>> {
    parked_ids
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// RAII guard for a parked `getblocktemplate` long-poll slot.
#[derive(Debug)]
pub(crate) struct LongPollPermit {
    _permit: OwnedSemaphorePermit,
    long_poll_id: LongPollId,
    parked_ids: ParkedLongPollIds,
}

impl Drop for LongPollPermit {
    fn drop(&mut self) {
        metrics::gauge!("rpc.getblocktemplate.active_long_polls").decrement(1.0);
        let mut parked_ids = lock_parked_ids(&self.parked_ids);
        if let Some(count) = parked_ids.get_mut(&self.long_poll_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                parked_ids.remove(&self.long_poll_id);
            }
        }
    }
}

/// Handler for the `getblocktemplate` RPC.
#[derive(Clone)]
pub struct GetBlockTemplateHandler<BlockVerifierRouter, SyncStatus>
where
    BlockVerifierRouter: BlockVerifierService,
    SyncStatus: ChainSyncStatus + Clone + Send + Sync + 'static,
{
    /// Miner parameters, including the miner address, data, and memo.
    miner_params: Option<MinerParams>,

    /// The shielded pools that no coinbase transaction this handler builds pays into. Kept apart
    /// from the miner parameters, which can be missing and can be replaced.
    rejected_pools: Vec<ShieldedPool>,

    /// The shielded pool freezes, kept apart from the miner parameters like
    /// [`Self::rejected_pools`].
    shielded_pool_freezes: ShieldedPoolFreezes,

    /// The chain verifier, used for submitting blocks.
    block_verifier_router: BlockVerifierRouter,

    /// The chain sync status, used for checking if Zebra is likely close to the network chain tip.
    sync_status: SyncStatus,

    /// A channel to send successful block submissions to the block gossip task,
    /// so they can be advertised to peers.
    mined_block_sender: mpsc::Sender<(block::Hash, block::Height)>,

    /// Caches the most recently built coinbase transaction, so short-polling miners don't re-run
    /// the shielded-coinbase proof on every request within a block.
    coinbase_cache: CoinbaseCache,

    /// A block template for the current chain tip, kept up to date by the task spawned by
    /// `RpcImpl::spawn_block_template_updater()`, so `getblocktemplate` can answer without reading
    /// the state and the mempool.
    ///
    /// This is `None` on handlers whose miner parameters were overridden after cloning, because the
    /// precomputed template pays the configured miner address.
    template_cache: Option<precompute::TemplateCache>,

    /// The decoded transactions of the block proposals that Zebra has validated, so a solved
    /// proposal is submitted without decoding them again.
    proposal_transactions: proposal::ProposalTransactions,

    /// Semaphore limiting the number of concurrently parked long-polling requests.
    long_poll_limiter: LongPollLimiter,
}

impl<BlockVerifierRouter, SyncStatus> GetBlockTemplateHandler<BlockVerifierRouter, SyncStatus>
where
    BlockVerifierRouter: BlockVerifierService,
    SyncStatus: ChainSyncStatus + Clone + Send + Sync + 'static,
{
    /// Creates a new [`GetBlockTemplateHandler`].
    pub fn new(
        net: &Network,
        conf: config::mining::Config,
        block_verifier_router: BlockVerifierRouter,
        sync_status: SyncStatus,
        mined_block_sender: Option<mpsc::Sender<(block::Hash, block::Height)>>,
        rejected_pools: Vec<ShieldedPool>,
    ) -> Self {
        Self {
            miner_params: MinerParams::new(net, conf).ok().map(|mut miner_params| {
                miner_params.rejected_pools = rejected_pools.clone();
                miner_params
            }),
            rejected_pools,
            shielded_pool_freezes: ShieldedPoolFreezes::builtin(net),
            block_verifier_router,
            sync_status,
            mined_block_sender: mined_block_sender
                .unwrap_or(SubmitBlockChannel::default().sender()),
            coinbase_cache: CoinbaseCache::default(),
            template_cache: Some(precompute::TemplateCache::default()),
            proposal_transactions: proposal::ProposalTransactions::default(),
            long_poll_limiter: LongPollLimiter::default(),
        }
    }

    /// Sets the shielded pool freezes, which default to the built-in freeze heights of the
    /// network.
    ///
    /// Call this before the handler builds a template: it doesn't clear the coinbase transaction
    /// or template caches.
    pub fn with_shielded_pool_freezes(
        mut self,
        shielded_pool_freezes: ShieldedPoolFreezes,
    ) -> Self {
        self.shielded_pool_freezes = shielded_pool_freezes;
        if let Some(miner_params) = &mut self.miner_params {
            miner_params.shielded_pool_freezes = shielded_pool_freezes;
        }
        self
    }

    /// Replaces the long-poll limiter with a fresh semaphore sized to `max_long_polls`.
    pub(crate) fn set_max_long_polls(&mut self, max_long_polls: usize) {
        self.long_poll_limiter = LongPollLimiter::new(max_long_polls);
    }

    /// Attempts to acquire a permit to park a `getblocktemplate` long poll on `long_poll_id`.
    pub(crate) fn try_acquire_long_poll_permit(
        &self,
        long_poll_id: LongPollId,
    ) -> RpcResult<LongPollPermit> {
        self.long_poll_limiter.try_acquire(long_poll_id)
    }

    /// Returns the parked `getblocktemplate` long-poll limiter.
    pub(crate) fn long_poll_limiter(&self) -> &LongPollLimiter {
        &self.long_poll_limiter
    }

    /// Returns the number of currently parked `getblocktemplate` long polls.
    #[cfg(test)]
    pub(crate) fn active_long_polls(&self) -> usize {
        self.long_poll_limiter.active()
    }

    /// Returns the miner parameters, including the address, data, and memo.
    pub fn miner_params(&self) -> Option<&MinerParams> {
        self.miner_params.as_ref()
    }

    /// Overrides the miner parameters used to build coinbase transactions.
    ///
    /// Used by the regtest `generatetoaddress` RPC to mine to a caller-specified
    /// address on a cloned handler, without changing the configured default.
    pub fn set_miner_params(&mut self, mut miner_params: MinerParams) {
        miner_params.rejected_pools = self.rejected_pools.clone();
        miner_params.shielded_pool_freezes = self.shielded_pool_freezes;
        self.miner_params = Some(miner_params);
        // Cached coinbases pay the previous miner address, and this handler shares
        // its cache with the handler it was cloned from. Detach to a fresh cache so
        // neither handler can serve a coinbase built for the other's address.
        self.coinbase_cache = CoinbaseCache::default();
        // The precomputed template pays the previous miner address, and it's shared with the
        // handler this one was cloned from, so stop using it.
        self.template_cache = None;
    }

    /// Returns a handle to the coinbase transaction cache.
    pub(crate) fn coinbase_cache(&self) -> CoinbaseCache {
        self.coinbase_cache.clone()
    }

    /// Returns a handle to the precomputed block template, unless this handler's miner parameters
    /// were overridden after cloning.
    pub(crate) fn template_cache(&self) -> Option<&precompute::TemplateCache> {
        self.template_cache.as_ref()
    }

    /// Returns a handle to the transactions of validated block proposals.
    pub(crate) fn proposal_transactions(&self) -> &proposal::ProposalTransactions {
        &self.proposal_transactions
    }

    /// Returns the sync status.
    pub fn sync_status(&self) -> SyncStatus {
        self.sync_status.clone()
    }

    /// Returns the block verifier router.
    pub fn block_verifier_router(&self) -> BlockVerifierRouter {
        self.block_verifier_router.clone()
    }

    /// Advertises the mined block.
    pub fn advertise_mined_block(
        &self,
        block: block::Hash,
        height: block::Height,
    ) -> Result<(), TrySendError<(block::Hash, block::Height)>> {
        self.mined_block_sender.try_send((block, height))
    }

    /// Randomizes the coinbase data, if miner parameters are set.
    pub fn randomize_coinbase_data(&mut self) {
        if let Some(miner_params) = &mut self.miner_params {
            miner_params.randomize_data();
            miner_params.randomize_memo();
            // The cached coinbases were built with the previous data, and both caches are shared
            // with the handler this one was cloned from. Detach from them, so neither handler can
            // serve a coinbase built for the other's data.
            self.coinbase_cache = CoinbaseCache::default();
            self.template_cache = None;
        }
    }
}

impl<BlockVerifierRouter, SyncStatus> fmt::Debug
    for GetBlockTemplateHandler<BlockVerifierRouter, SyncStatus>
where
    BlockVerifierRouter: BlockVerifierService,
    SyncStatus: ChainSyncStatus + Clone + Send + Sync + 'static,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Skip fields without debug impls
        f.debug_struct("GetBlockTemplateHandler")
            .field("miner_params", &self.miner_params)
            .field("long_poll_limiter", &self.long_poll_limiter)
            .finish()
    }
}

// - Parameter checks

/// Checks that `data` is omitted in `Template` mode or provided in `Proposal` mode,
///
/// Returns an error if there's a mismatch between the mode and whether `data` is provided.
pub fn check_parameters(parameters: &Option<GetBlockTemplateParameters>) -> RpcResult<()> {
    let Some(parameters) = parameters else {
        return Ok(());
    };

    match parameters {
        GetBlockTemplateParameters {
            mode: GetBlockTemplateRequestMode::Template,
            data: None,
            ..
        }
        | GetBlockTemplateParameters {
            mode: GetBlockTemplateRequestMode::Proposal,
            data: Some(_),
            ..
        } => Ok(()),

        GetBlockTemplateParameters {
            mode: GetBlockTemplateRequestMode::Proposal,
            data: None,
            ..
        } => Err(ErrorObject::borrowed(
            ErrorCode::InvalidParams.code(),
            "\"data\" parameter must be \
                provided in \"proposal\" mode",
            None,
        )),

        GetBlockTemplateParameters {
            mode: GetBlockTemplateRequestMode::Template,
            data: Some(_),
            ..
        } => Err(ErrorObject::borrowed(
            ErrorCode::InvalidParams.code(),
            "\"data\" parameter must be \
                omitted in \"template\" mode",
            None,
        )),
    }
}

/// Attempts to validate block proposal against all of the server's
/// usual acceptance rules (except proof-of-work).
///
/// Returns a [`GetBlockTemplateResponse`], rejecting invalid proposals before verification
/// when their mandatory payouts do not match the current parent's contextual subsidy.
///
/// # Errors
///
/// Returns an RPC error if Zebra is not synced, the contextual state query fails or times out,
/// or the verifier cannot accept the request.
pub async fn validate_block_proposal<BlockVerifierRouter, ReadState, Tip, SyncStatus>(
    mut block_verifier_router: BlockVerifierRouter,
    read_state: ReadState,
    block_proposal_bytes: Vec<u8>,
    net: &Network,
    latest_chain_tip: Tip,
    sync_status: SyncStatus,
    proposal_transactions: &proposal::ProposalTransactions,
) -> RpcResult<GetBlockTemplateResponse>
where
    BlockVerifierRouter: Service<zebra_consensus::Request, Response = block::Hash, Error = zebra_consensus::BoxError>
        + Clone
        + Send
        + Sync
        + 'static,
    BlockVerifierRouter::Future: Send,
    ReadState: Service<
            zebra_state::ReadRequest,
            Response = zebra_state::ReadResponse,
            Error = zebra_state::BoxError,
        > + Clone
        + Send
        + Sync
        + 'static,
    ReadState::Future: Send,
    Tip: ChainTip + Clone + Send + Sync + 'static,
    SyncStatus: ChainSyncStatus + Clone + Send + Sync + 'static,
{
    check_synced_to_tip(net, latest_chain_tip, sync_status)?;

    // A proposal with the transaction bytes of a validated proposal takes its transactions, so
    // a block that solves either proposal has the transaction objects of both. Large blocks
    // decode their transactions on Rayon, so keep that off the async executor.
    let (block, block_proposal_bytes) =
        match proposal_transactions.block_with_validated_transactions(&block_proposal_bytes) {
            Some(block) => (Ok(block), block_proposal_bytes),
            None => tokio::task::spawn_blocking(move || {
                let mut block_proposal_bytes = block_proposal_bytes;
                let mut undecoded_bytes = block_proposal_bytes.as_slice();
                let block = Block::zcash_deserialize_parallel(&mut undecoded_bytes);

                // The decoder ignores the bytes after a block. Drop them, so the transactions
                // that are kept for this proposal are found by the block's bytes. Otherwise,
                // every proposal with other bytes after it would take a place of its own.
                let block_len = block_proposal_bytes.len() - undecoded_bytes.len();
                block_proposal_bytes.truncate(block_len);

                (block, block_proposal_bytes)
            })
            .await
            .map_misc_error()?,
        };
    let block: Block = match block {
        Ok(block) => block,
        Err(parse_error) => {
            tracing::info!(
                ?parse_error,
                "error response from block parser in CheckProposal request"
            );

            return Ok(BlockProposalResponse::rejected(
                "invalid proposal format",
                parse_error.into(),
            )
            .into());
        }
    };

    let height = block.coinbase_height();
    // A caller-controlled pre-reissuance height must not bypass the parent/height preflight.
    if net.nsm_reissuance_height().is_some() {
        let chain_info = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            fetch_chain_info(read_state),
        )
        .await
        .map_misc_error()??;

        // The reserve and scheduled subsidy both belong to this exact parent and next height.
        if block.header.previous_block_hash != chain_info.tip_hash
            || chain_info.tip_height.next().ok() != height
        {
            return Ok(BlockProposalResponse::rejected(
                "invalid proposal",
                "proposal does not extend the current chain tip".into(),
            )
            .into());
        }

        let subsidy = zebra_chain::parameters::subsidy::block_subsidy_with_parent_pools(
            chain_info.tip_height.next().map_misc_error()?,
            net,
            chain_info.chain_value_pools,
        )
        .map_misc_error()?;
        if let Err(error) = subsidy_is_valid(&block, net, subsidy) {
            return Ok(BlockProposalResponse::rejected("invalid proposal", error.into()).into());
        }
        // Contextual verification still checks payouts and total fees after transaction
        // verification, including when the chain reorganizes after this snapshot.
    }

    let block = Arc::new(block);
    let block_verifier_router_response = block_verifier_router
        .ready()
        .await
        .map_err(|error| ErrorObject::owned(0, error.to_string(), None::<()>))?
        .call(zebra_consensus::Request::CheckProposal(block.clone()))
        .await;

    // Keep the transactions of a valid proposal, for the submission of the solved proposal.
    if block_verifier_router_response.is_ok() {
        proposal_transactions.insert(block, &block_proposal_bytes);
    }

    Ok(block_verifier_router_response
        .map(|_hash| BlockProposalResponse::Valid)
        .unwrap_or_else(|verify_chain_error| {
            tracing::info!(
                ?verify_chain_error,
                "error response from block_verifier_router in CheckProposal request"
            );

            BlockProposalResponse::rejected("invalid proposal", verify_chain_error)
        })
        .into())
}

// - State and syncer checks

/// Returns an error if Zebra is not synced to the consensus chain tip.
/// Returns early with `Ok(())` if Proof-of-Work is disabled on the provided `network`.
/// Mainnet also requires a recent tip; this check can fail if the local clock is skewed.
/// PoW test networks still require synchronization, but may restart mining after a long stall.
pub fn check_synced_to_tip<Tip, SyncStatus>(
    network: &Network,
    latest_chain_tip: Tip,
    sync_status: SyncStatus,
) -> RpcResult<()>
where
    Tip: ChainTip + Clone + Send + Sync + 'static,
    SyncStatus: ChainSyncStatus + Clone + Send + Sync + 'static,
{
    if network.disable_pow() {
        return Ok(());
    }

    let (local_tip_height, local_tip_time) = latest_chain_tip
        .best_tip_height_and_block_time()
        .ok_or_misc_error("no chain tip available yet")?;
    let time_since_tip = chrono::Utc::now() - local_tip_time;

    if !sync_status.is_close_to_tip()
        || (matches!(network, Network::Mainnet) && time_since_tip > MAX_TIME_SINCE_CHAIN_TIP)
    {
        tracing::info!(
            ?time_since_tip,
            ?local_tip_height,
            "Zebra has not synced to the chain tip. \
             Hint: check your network connection, clock, and time zone settings."
        );

        return Err(ErrorObject::owned(
            NOT_SYNCED_ERROR_CODE.code(),
            format!(
                "Zebra has not synced to the chain tip, \
                 time since tip: {time_since_tip:?}, \
                 local tip: {local_tip_height:?}. \
                 Hint: check your network connection, clock, and time zone settings."
            ),
            None::<()>,
        ));
    }

    Ok(())
}

// - State and mempool data fetches

/// Returns the state data for the block template.
///
/// You should call `check_synced_to_tip()` before calling this function.
/// If the state does not have enough blocks, returns an error.
pub async fn fetch_chain_info<State>(state: State) -> RpcResult<GetBlockTemplateChainInfo>
where
    State: Service<
            zebra_state::ReadRequest,
            Response = zebra_state::ReadResponse,
            Error = zebra_state::BoxError,
        > + Clone
        + Send
        + Sync
        + 'static,
{
    let request = zebra_state::ReadRequest::ChainInfo;
    let response = state
        .oneshot(request.clone())
        .await
        .map_err(|error| ErrorObject::owned(0, error.to_string(), None::<()>))?;

    let chain_info = match response {
        zebra_state::ReadResponse::ChainInfo(chain_info) => chain_info,
        _ => unreachable!("incorrect response to {request:?}"),
    };

    Ok(chain_info)
}

/// Returns the transactions that are currently in `mempool`, or None if the
/// `last_seen_tip_hash` from the mempool response doesn't match the tip hash from the state.
///
/// You should call `check_synced_to_tip()` before calling this function.
/// If the mempool is inactive because Zebra is not synced to the tip, returns no transactions.
pub async fn fetch_mempool_transactions<Mempool>(
    mempool: Mempool,
    chain_tip_hash: block::Hash,
) -> RpcResult<Option<(Vec<VerifiedUnminedTx>, TransactionDependencies)>>
where
    Mempool: Service<
            mempool::Request,
            Response = mempool::Response,
            Error = zebra_node_services::BoxError,
        > + 'static,
    Mempool::Future: Send,
{
    let response = mempool
        .oneshot(mempool::Request::FullTransactions)
        .await
        .map_err(|error| ErrorObject::owned(0, error.to_string(), None::<()>))?;

    // TODO: Order transactions in block templates based on their dependencies

    let mempool::Response::FullTransactions {
        transactions,
        transaction_dependencies,
        last_seen_tip_hash,
    } = response
    else {
        unreachable!("unmatched response to a mempool::FullTransactions request")
    };

    // Check that the mempool and state were in sync when we made the requests
    Ok((last_seen_tip_hash == chain_tip_hash).then_some((transactions, transaction_dependencies)))
}
