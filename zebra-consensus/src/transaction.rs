//! Asynchronous verification of transactions.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use chrono::{DateTime, Utc};
use futures::{
    stream::{FuturesUnordered, StreamExt},
    FutureExt,
};
use tokio::sync::oneshot;
use tower::{
    buffer::Buffer,
    timeout::{error::Elapsed, Timeout},
    util::BoxService,
    Service, ServiceExt,
};
use tracing::Instrument;

use zcash_protocol::value::ZatBalance;

use zebra_chain::{
    amount::{Amount, NonNegative},
    block,
    parameters::{Network, NetworkUpgrade, ShieldedPoolFreezes},
    serialization::DateTime32,
    transaction::{
        self, HashType, SigHash, Transaction, TxVersion, UnminedTx, UnminedTxId, VerifiedUnminedTx,
    },
    transparent,
};

use zebra_node_services::mempool;
use zebra_script::{CachedFfiTransaction, Sigops};
use zebra_state as zs;

use crate::{error::TransactionError, primitives, script, BoxError};

pub mod check;
mod epoch;
#[cfg(test)]
pub(crate) mod tests;

pub(crate) use epoch::VerificationRulesEpoch;

/// A timeout applied to UTXO lookup requests.
///
/// The exact value is non-essential, but this should be long enough to allow
/// out-of-order verification of blocks (UTXOs are not required to be ready
/// immediately) while being short enough to:
///   * prune blocks that are too far in the future to be worth keeping in the
///     queue,
///   * fail blocks that reference invalid UTXOs, and
///   * fail blocks that reference UTXOs from blocks that have temporarily failed
///     to download, because a peer sent Zebra a bad list of block hashes. (The
///     UTXO verification failure will restart the sync, and re-download the
///     chain in the correct order.)
const UTXO_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(6 * 60);

/// A timeout applied to output lookup requests sent to the mempool. This is shorter than the
/// timeout for the state UTXO lookups because a block is likely to be mined every 75 seconds
/// after Blossom is active, changing the best chain tip and requiring re-verification of transactions
/// in the mempool.
///
/// This is how long Zebra will wait for an output to be added to the mempool before verification
/// of the transaction that spends it will fail.
const MEMPOOL_OUTPUT_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// How long to wait after responding to a mempool request with a transaction that creates new
/// transparent outputs before polling the mempool service so that it will try adding the verified
/// transaction and responding to any potential `AwaitOutput` requests.
///
/// This should be long enough for the mempool service's `Downloads` to finish processing the
/// response from the transaction verifier.
const POLL_MEMPOOL_DELAY: std::time::Duration = Duration::from_millis(50);

/// Asynchronous verification of block transactions.
///
/// # Correctness
///
/// Transaction verification requests should be wrapped in a timeout, so that
/// out-of-order and invalid requests do not hang indefinitely. See the [`router`](`crate::router`)
/// module documentation for details.
pub struct BlockTxVerifier<ZS> {
    network: Network,
    shielded_pool_freezes: ShieldedPoolFreezes,
    state: Timeout<ZS>,
    script_verifier: script::Verifier,
}

impl<ZS> BlockTxVerifier<ZS>
where
    ZS: Service<zs::Request, Response = zs::Response, Error = BoxError> + Send + Clone + 'static,
    ZS::Future: Send + 'static,
{
    /// Creates a new block transaction verifier, which applies the shielded pool freeze heights
    /// built into this release for `network`.
    pub fn new(network: &Network, state: ZS) -> Self {
        Self {
            network: network.clone(),
            shielded_pool_freezes: ShieldedPoolFreezes::builtin(network),
            state: Timeout::new(state, UTXO_LOOKUP_TIMEOUT),
            script_verifier: script::Verifier,
        }
    }

    /// Returns this verifier, applying `shielded_pool_freezes` instead of the built-in freeze
    /// heights.
    pub fn with_shielded_pool_freezes(
        mut self,
        shielded_pool_freezes: ShieldedPoolFreezes,
    ) -> Self {
        self.shielded_pool_freezes = shielded_pool_freezes;
        self
    }
}

/// Asynchronous verification of mempool transactions.
///
/// # Correctness
///
/// Transaction verification requests should be wrapped in a timeout, so that
/// out-of-order and invalid requests do not hang indefinitely. See the [`router`](`crate::router`)
/// module documentation for details.
pub struct MempoolTxVerifier<ZS, Mempool> {
    network: Network,
    shielded_pool_freezes: ShieldedPoolFreezes,
    state: Timeout<ZS>,
    mempool: Option<Timeout<Mempool>>,
    script_verifier: script::Verifier,
    mempool_setup_rx: oneshot::Receiver<Mempool>,
}

impl<ZS, Mempool> MempoolTxVerifier<ZS, Mempool>
where
    ZS: Service<zs::Request, Response = zs::Response, Error = BoxError> + Send + Clone + 'static,
    ZS::Future: Send + 'static,
    Mempool: Service<mempool::Request, Response = mempool::Response, Error = BoxError>
        + Send
        + Clone
        + 'static,
    Mempool::Future: Send + 'static,
{
    /// Creates a new mempool transaction verifier, which applies the shielded pool freeze heights
    /// built into this release for `network`.
    pub fn new(network: &Network, state: ZS, mempool_setup_rx: oneshot::Receiver<Mempool>) -> Self {
        Self {
            network: network.clone(),
            shielded_pool_freezes: ShieldedPoolFreezes::builtin(network),
            state: Timeout::new(state, UTXO_LOOKUP_TIMEOUT),
            mempool: None,
            script_verifier: script::Verifier,
            mempool_setup_rx,
        }
    }

    /// Returns this verifier, applying `shielded_pool_freezes` instead of the built-in freeze
    /// heights.
    pub fn with_shielded_pool_freezes(
        mut self,
        shielded_pool_freezes: ShieldedPoolFreezes,
    ) -> Self {
        self.shielded_pool_freezes = shielded_pool_freezes;
        self
    }
}

impl<ZS>
    MempoolTxVerifier<
        ZS,
        Buffer<BoxService<mempool::Request, mempool::Response, BoxError>, mempool::Request>,
    >
where
    ZS: Service<zs::Request, Response = zs::Response, Error = BoxError> + Send + Clone + 'static,
    ZS::Future: Send + 'static,
{
    /// Creates a new mempool transaction verifier for tests using a closed
    /// mempool setup channel receiver.
    #[cfg(test)]
    pub fn new_for_tests(network: &Network, state: ZS) -> Self {
        Self {
            network: network.clone(),
            shielded_pool_freezes: ShieldedPoolFreezes::builtin(network),
            state: Timeout::new(state, UTXO_LOOKUP_TIMEOUT),
            mempool: None,
            script_verifier: script::Verifier,
            mempool_setup_rx: oneshot::channel().1,
        }
    }
}

/// A request to verify a transaction as part of a block.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlockRequest {
    /// The mined transaction ID of `transaction`.
    /// Used for efficiency: callers should already have this,
    /// so no need to recompute it in the verifier.
    pub transaction_hash: transaction::Hash,
    /// The transaction itself.
    pub transaction: Arc<Transaction>,
    /// Additional UTXOs which are known at the time of verification.
    pub known_utxos: Arc<HashMap<transparent::OutPoint, transparent::OrderedUtxo>>,
    /// The height of the block containing this transaction.
    pub height: block::Height,
    /// The time that the block was mined.
    pub time: DateTime<Utc>,
}

/// A request to verify a transaction as part of the mempool.
///
/// Mempool transactions do not have any additional UTXOs.
///
/// Note: coinbase transactions are invalid in the mempool.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MempoolRequest {
    /// The transaction itself.
    pub transaction: UnminedTx,
    /// The height of the next block.
    ///
    /// The next block is the first block that could possibly contain a
    /// mempool transaction.
    pub height: block::Height,
}

/// A response to a block transaction verification request.
#[derive(Clone, Debug, PartialEq)]
pub struct BlockResponse {
    /// The witnessed transaction ID for this transaction.
    ///
    /// [`BlockResponse`] responses can be uniquely identified by
    /// [`UnminedTxId::mined_id`], because the block's authorizing data root
    /// will be checked during contextual validation.
    pub tx_id: UnminedTxId,

    /// The miner fee for this transaction.
    ///
    /// `None` for coinbase transactions.
    ///
    /// # Consensus
    ///
    /// > The remaining value in the transparent transaction value pool
    /// > of a coinbase transaction is destroyed.
    ///
    /// <https://zips.z.cash/protocol/protocol.pdf#transactions>
    pub miner_fee: Option<Amount<NonNegative>>,

    /// The total number of transparent signature operations counted for block
    /// verification in this transaction: legacy sigops plus P2SH sigops, plus the
    /// signature checks of its post-quantum (PQ) inputs.
    ///
    /// This value is used to enforce the block-level `MAX_BLOCK_SIGOPS` limit.
    pub sigops: u32,
}

/// A response to a mempool transaction verification request.
#[derive(Clone, Debug, PartialEq)]
pub struct MempoolResponse {
    /// The full content of the verified mempool transaction.
    /// Also contains the transaction fee and other associated fields.
    ///
    /// Mempool transactions always have a transaction fee,
    /// because coinbase transactions are rejected from the mempool.
    ///
    /// [`MempoolResponse`] responses are uniquely identified by the
    /// [`UnminedTxId`] variant for their transaction version.
    pub transaction: VerifiedUnminedTx,

    /// A list of spent [`transparent::OutPoint`]s that were found in
    /// the mempool's list of `created_outputs`.
    ///
    /// Used by the mempool to determine dependencies between transactions
    /// in the mempool and to avoid adding transactions with missing spends
    /// to its verified set.
    pub spent_mempool_outpoints: Vec<transparent::OutPoint>,
}

#[cfg(any(test, feature = "proptest-impl"))]
impl From<VerifiedUnminedTx> for MempoolResponse {
    fn from(transaction: VerifiedUnminedTx) -> Self {
        MempoolResponse {
            transaction,
            spent_mempool_outpoints: Vec::new(),
        }
    }
}

impl<ZS> Service<BlockRequest> for BlockTxVerifier<ZS>
where
    ZS: Service<zs::Request, Response = zs::Response, Error = BoxError> + Send + Clone + 'static,
    ZS::Future: Send + 'static,
{
    type Response = BlockResponse;
    type Error = TransactionError;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // Block verification has no deferred startup dependencies: all required state is
        // provided at construction, and any missing UTXOs are handled during request
        // processing via state lookups.
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: BlockRequest) -> Self::Future {
        let script_verifier = self.script_verifier;
        let network = self.network.clone();
        let shielded_pool_freezes = self.shielded_pool_freezes;
        let state = self.state.clone();

        let tx = req.transaction.clone();
        let transaction_hash = req.transaction_hash;
        // Defer `unmined_id` onto Rayon when the transaction carries post-quantum inputs, so
        // hashing up to ~2 MB of PQ unlock scripts for `auth_digest` never blocks `Service::call`
        // on a Tokio worker thread.
        let precomputed_tx_id =
            (!has_pq_inputs(&tx, &[])).then(|| unmined_id(&tx, transaction_hash));
        let height = req.height;
        let time = req.time;
        let known_utxos = req.known_utxos.clone();
        let nu = NetworkUpgrade::current(&network, height);
        let span = tracing::debug_span!("tx", ?transaction_hash);

        async move {
            tracing::trace!(?transaction_hash, ?req, "got tx verify request");

            // Do quick checks first. The block verifier runs only these checks on a transaction
            // that it takes from the mempool, and skips the rest of this verifier for it, so a
            // rule that depends on the block's height or time must be checked in
            // `check_block_context_rules`.
            check_block_context_rules(
                tx.as_ref(),
                &BlockContext {
                    height,
                    time,
                    network_upgrade: nu,
                },
                &network,
                &shielded_pool_freezes,
            )?;

            tracing::trace!(?transaction_hash, "passed quick checks");

            // "The consensus rules applied to valueBalance, vShieldedOutput, and bindingSig
            // in non-coinbase transactions MUST also be applied to coinbase transactions."
            //
            // This rule is implicitly implemented during Sapling and Orchard verification,
            // because they do not distinguish between coinbase and non-coinbase transactions.
            //
            // Note: this rule originally applied to Sapling, but we assume it also applies to Orchard.
            //
            // https://zips.z.cash/zip-0213#specification

            // Load spent UTXOs from the block context and state.
            // The UTXOs are required for almost all the async checks.
            let (spent_utxos, spent_outputs, pq_spent_outputs) =
                Self::block_spent_utxos(tx.clone(), known_utxos, state.clone()).await?;

            check::transparent_delta_matches_spent_coins(tx.as_ref(), &spent_utxos)?;

            // Offload authorizing-data hashing and sighash/context-digest preparation onto Rayon
            // when the transaction carries post-quantum inputs, so large V7 PQ unlock scripts
            // never block a Tokio worker thread.
            let offload_pq = has_pq_inputs(tx.as_ref(), &pq_spent_outputs);
            let (tx_id, cached_ffi_transaction) = if offload_pq {
                let tx_for_prep = tx.clone();
                spawn_fifo_tx(move || {
                    let tx_id = precomputed_tx_id
                        .unwrap_or_else(|| unmined_id(&tx_for_prep, transaction_hash));
                    let version = tx_for_prep.version();
                    let cached = CachedFfiTransaction::new(
                        tx_for_prep,
                        Arc::new(spent_outputs),
                        Arc::new(pq_spent_outputs),
                        nu,
                    )
                    .map_err(|error| sighasher_error(error, version, nu))?;

                    Ok((tx_id, Arc::new(cached)))
                })
                .await?
            } else {
                let tx_id = precomputed_tx_id.unwrap_or_else(|| unmined_id(&tx, transaction_hash));
                let cached = CachedFfiTransaction::new(
                    tx.clone(),
                    Arc::new(spent_outputs),
                    Arc::new(pq_spent_outputs),
                    nu,
                )
                .map_err(|error| sighasher_error(error, tx.version(), nu))?;

                (tx_id, Arc::new(cached))
            };

            tracing::trace!(?tx_id, "got state UTXOs");

            // Select version-specific async verification pipeline
            let async_checks = dispatch_version_verification(
                tx.as_ref(),
                nu,
                script_verifier,
                cached_ffi_transaction.clone(),
                tx_id,
            )?;

            tracing::trace!(?tx_id, "awaiting async checks...");

            async_checks.check().await?;

            tracing::trace!(?tx_id, "finished async checks");

            let miner_fee = if tx.is_coinbase() {
                None
            } else {
                Some(miner_fee(tx.as_ref(), &spent_utxos)?)
            };

            // In block validation, the consensus sigop total must include P2SH
            // redeem-script sigops, matching zcashd's `ConnectBlock` which sums
            // `GetLegacySigOpCount` and `GetP2SHSigOpCount` per transaction before
            // comparing against `MAX_BLOCK_SIGOPS`. Coinbase inputs contribute zero P2SH
            // sigops. See
            // <https://github.com/ZcashFoundation/zebra/security/advisories/GHSA-jv4h-j224-23cc>.
            //
            // Offload post-quantum script scanning and BLAKE2b commitment hashing for block sigop
            // accounting onto Rayon when the transaction carries PQ inputs.
            let sigops = if offload_pq {
                spawn_fifo_tx(move || {
                    Ok(tx
                        .sigops()
                        .saturating_add(cached_ffi_transaction.p2sh_sigops()))
                })
                .await?
            } else {
                tx.sigops()
                    .saturating_add(cached_ffi_transaction.p2sh_sigops())
            };

            Ok(BlockResponse {
                tx_id,
                miner_fee,
                sigops,
            })
        }
        .inspect(move |result| {
            // Hide the transaction data to avoid filling the logs
            tracing::trace!(
                ?transaction_hash,
                result = ?result.as_ref().map(|_tx| ()),
                "got tx verify result"
            );
        })
        .instrument(span)
        .boxed()
    }
}

impl<ZS> BlockTxVerifier<ZS>
where
    ZS: Service<zs::Request, Response = zs::Response, Error = BoxError> + Send + Clone + 'static,
    ZS::Future: Send + 'static,
{
    /// Looks up UTXOs spent by `tx` from the best chain state, also checking
    /// `known_utxos` for UTXOs from earlier transactions in the same block.
    ///
    /// Returns an `OutPoint -> Utxo` map of the coins that the legacy and post-quantum (PQ)
    /// inputs spend, a vec of `Output`s in the same order as the matching legacy inputs in `tx`,
    /// and a vec of `PqOutput`s in the same order as the PQ inputs.
    ///
    /// # Consensus
    ///
    /// A legacy input spends only a legacy coin, and a PQ input spends only a PQ coin. The txid of
    /// the transaction that created a coin commits to its legacy output count and its PQ outputs,
    /// so the kind of the coin at an outpoint never changes.
    async fn block_spent_utxos(
        tx: Arc<Transaction>,
        known_utxos: Arc<HashMap<transparent::OutPoint, transparent::OrderedUtxo>>,
        state: Timeout<ZS>,
    ) -> Result<
        (
            HashMap<transparent::OutPoint, transparent::Utxo>,
            Vec<transparent::Output>,
            Vec<(transparent::OutPoint, transparent::PqOutput)>,
        ),
        TransactionError,
    > {
        let inputs = tx.inputs();
        let mut spent_utxos = HashMap::new();
        // Pre-allocate with None so we can fill each slot by input index, preserving input order.
        let mut spent_outputs: Vec<Option<transparent::Output>> = vec![None; inputs.len()];

        for (input_idx, input) in inputs.iter().enumerate() {
            if let transparent::Input::PrevOut { outpoint, .. } = input {
                let utxo = Self::block_spent_utxo(*outpoint, &known_utxos, state.clone()).await?;
                if utxo.is_pq() {
                    return Err(TransactionError::LegacyInputSpendsPqCoin {
                        input_index: input_idx,
                    });
                }
                spent_outputs[input_idx] = Some(utxo.output.clone());
                spent_utxos.insert(*outpoint, utxo);
            }
        }

        let spent_outputs: Vec<transparent::Output> = spent_outputs.into_iter().flatten().collect();

        // Pair each PQ coin with the outpoint it was loaded from, so the signature hasher can
        // refuse a coin loaded for another input.
        let mut pq_spent_outputs = Vec::new();
        for (pq_input_index, outpoint) in tx.pq_spent_outpoints().enumerate() {
            let utxo = Self::block_spent_utxo(outpoint, &known_utxos, state.clone()).await?;
            let pq_output = utxo
                .pq_output()
                .ok_or(TransactionError::PqInputSpendsLegacyCoin { pq_input_index })?;
            pq_spent_outputs.push((outpoint, pq_output));
            spent_utxos.insert(outpoint, utxo);
        }

        Ok((spent_utxos, spent_outputs, pq_spent_outputs))
    }

    /// Looks up the UTXO at `outpoint` in `known_utxos`, the outputs of earlier transactions in
    /// the same block, or waits for it in the state.
    async fn block_spent_utxo(
        outpoint: transparent::OutPoint,
        known_utxos: &HashMap<transparent::OutPoint, transparent::OrderedUtxo>,
        state: Timeout<ZS>,
    ) -> Result<transparent::Utxo, TransactionError> {
        tracing::trace!("awaiting outpoint lookup");

        let utxo = if let Some(output) = known_utxos.get(&outpoint) {
            tracing::trace!("UTXO in known_utxos, discarding query");
            output.utxo.clone()
        } else {
            let response = state
                .oneshot(zebra_state::Request::AwaitUtxo(outpoint))
                .await
                .map_err(|boxed_error| match boxed_error.downcast::<Elapsed>() {
                    Ok(_) => TransactionError::TransparentInputNotFound,
                    Err(boxed_error) => TransactionError::from(boxed_error),
                })?;

            if let zebra_state::Response::Utxo(utxo) = response {
                utxo
            } else {
                unreachable!("AwaitUtxo always responds with Utxo")
            }
        };
        tracing::trace!(?utxo, "got UTXO");

        Ok(utxo)
    }
}

impl<ZS, Mempool> Service<MempoolRequest> for MempoolTxVerifier<ZS, Mempool>
where
    ZS: Service<zs::Request, Response = zs::Response, Error = BoxError> + Send + Clone + 'static,
    ZS::Future: Send + 'static,
    Mempool: Service<mempool::Request, Response = mempool::Response, Error = BoxError>
        + Send
        + Clone
        + 'static,
    Mempool::Future: Send + 'static,
{
    type Response = MempoolResponse;
    type Error = TransactionError;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        // Opportunistically install the mempool service once startup wiring provides it.
        // The verifier remains ready even before that happens: requests that require
        // mempool-only outputs will fail during verification if the mempool handle is
        // still unavailable.
        if self.mempool.is_none() {
            if let Ok(mempool) = self.mempool_setup_rx.try_recv() {
                self.mempool = Some(Timeout::new(mempool, MEMPOOL_OUTPUT_LOOKUP_TIMEOUT));
            }
        }

        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: MempoolRequest) -> Self::Future {
        let script_verifier = self.script_verifier;
        let network = self.network.clone();
        let shielded_pool_freezes = self.shielded_pool_freezes;
        let state = self.state.clone();
        let mempool = self.mempool.clone();

        let tx = req.transaction.transaction.clone();
        let tx_id = req.transaction.id;
        let height = req.height;
        let unmined_tx = req.transaction.clone();
        let nu = NetworkUpgrade::current(&network, height);
        let span = tracing::debug_span!("tx", ?tx_id);

        async move {
            tracing::trace!(?tx_id, ?req, "got tx verify request");

            if tx.is_coinbase() {
                return Err(TransactionError::CoinbaseInMempool);
            }

            // A mempool transaction must fit in the next block's ZIP 218 shielded budget.
            // Reject it before state lookups or proof verification; block verification checks
            // the aggregate budget separately, including the coinbase.
            if nu >= NetworkUpgrade::Nu7 {
                if let Some((pool, count, limit)) =
                    crate::block::ShieldedActionCounts::from_transaction(tx.as_ref()).exceeded_limit()
                {
                    return Err(TransactionError::TooManyShieldedActions { pool, count, limit });
                }
            }

            // Do quick checks first
            check_common_consensus_rules(
                tx.as_ref(),
                height,
                nu,
                &network,
                &shielded_pool_freezes,
            )?;

            // Reject transactions above the ZIP 273 standard size limit after cheap structural
            // consensus checks (so consensus-invalid oversized transactions still penalize peers)
            // and before any state lookup, mempool output wait, or script/proof verification.
            if unmined_tx.size > check::MAX_STANDARD_TX_SIZE {
                return Err(TransactionError::NonStandardTransactionSize {
                    size: unmined_tx.size,
                });
            }

            tracing::trace!(?tx_id, "passed quick checks");

            // Mempool transactions are checked against the next median-time-past from state.
            Self::verify_mempool_lock_time(tx.as_ref(), height, state.clone()).await?;

            // "The consensus rules applied to valueBalance, vShieldedOutput, and bindingSig
            // in non-coinbase transactions MUST also be applied to coinbase transactions."
            //
            // This rule is implicitly implemented during Sapling and Orchard verification,
            // because they do not distinguish between coinbase and non-coinbase transactions.
            //
            // Note: this rule originally applied to Sapling, but we assume it also applies to Orchard.
            //
            // https://zips.z.cash/zip-0213#specification

            // Load spent UTXOs from state.
            // The UTXOs are required for almost all the async checks.
            let (spent_utxos, spent_outputs, pq_spent_outputs, spent_mempool_outpoints) =
                Self::mempool_spent_utxos(tx.clone(), height, state.clone(), mempool.clone()).await?;

            check::transparent_delta_matches_spent_coins(tx.as_ref(), &spent_utxos)?;

            // Mempool transactions have no block context, so there are no outputs from
            // earlier transactions in the same block to consider.
            check_maturity_height(tx.clone(), height, &network, &spent_utxos)?;

            // Offload post-quantum script scanning, BLAKE2b commitment hashing, sigop counting,
            // and sighash/context preparation onto Rayon when the transaction carries PQ inputs,
            // without copying input scripts or spent-output vectors, while keeping non-PQ
            // transactions inline with zero extra channel hops.
            let (miner_fee, sigops, p2sh_sigops, cached_ffi_transaction) =
                if has_pq_inputs(tx.as_ref(), &pq_spent_outputs) {
                    let unmined_tx_for_prep = unmined_tx.clone();
                    spawn_fifo_tx(move || {
                        prepare_mempool_transaction(
                            &unmined_tx_for_prep,
                            &spent_utxos,
                            spent_outputs,
                            pq_spent_outputs,
                            nu,
                        )
                    })
                    .await?
                } else {
                    prepare_mempool_transaction(
                        &unmined_tx,
                        &spent_utxos,
                        spent_outputs,
                        pq_spent_outputs,
                        nu,
                    )?
                };

            tracing::trace!(?tx_id, "got state UTXOs");

            // Select version-specific async verification pipeline
            let async_checks = dispatch_version_verification(
                tx.as_ref(),
                nu,
                script_verifier,
                cached_ffi_transaction.clone(),
                tx_id,
            )?;

            // The async checks are lazy: nothing reaches a verifier until they are polled. Check
            // nullifiers and anchors first, because returning early does not remove items that are
            // already queued in a batch verifier. Include service readiness in the state deadline.
            let response = tokio::time::timeout(
                UTXO_LOOKUP_TIMEOUT,
                state.clone().oneshot(zs::Request::CheckBestChainTipNullifiersAndAnchors(
                    unmined_tx.clone(),
                )),
            )
            .await
            .map_err(BoxError::from)??;
            assert!(
                response == zs::Response::ValidBestChainTipNullifiersAndAnchors,
                "unexpected response to CheckBestChainTipNullifiersAndAnchors request"
            );

            tracing::trace!(?tx_id, "awaiting async checks...");

            async_checks.check().await?;

            tracing::trace!(?tx_id, "finished async checks");

            // `mempool_spent_utxos()` fills the spent outputs in input order, including outputs
            // from the mempool, so each input is paired with its own spent output. Block
            // verification reuses this result, so that pairing is a consensus rule here.
            let spent_outputs = cached_ffi_transaction.all_previous_outputs().clone();

            let transaction = VerifiedUnminedTx::new(
                unmined_tx,
                miner_fee,
                sigops,
                p2sh_sigops,
                spent_outputs.into(),
            )?;

            if let Some(mut mempool) = mempool {
                tokio::spawn(async move {
                    // Best-effort poll of the mempool to provide a timely response to
                    // `sendrawtransaction` RPC calls or `AwaitOutput` mempool calls.
                    tokio::time::sleep(POLL_MEMPOOL_DELAY).await;
                    let _ = mempool
                        .ready()
                        .await
                        .expect("mempool poll_ready() method should not return an error")
                        .call(mempool::Request::CheckForVerifiedTransactions)
                        .await;
                });
            }

            Ok(MempoolResponse { transaction, spent_mempool_outpoints })
        }
            .inspect(move |result| {
                // Hide the transaction data to avoid filling the logs
                tracing::trace!(?tx_id, result = ?result.as_ref().map(|_tx| ()), "got tx verify result");
            })
            .instrument(span)
            .boxed()
    }
}

impl<ZS, Mempool> MempoolTxVerifier<ZS, Mempool>
where
    ZS: Service<zs::Request, Response = zs::Response, Error = BoxError> + Send + Clone + 'static,
    ZS::Future: Send + 'static,
    Mempool: Service<mempool::Request, Response = mempool::Response, Error = BoxError>
        + Send
        + Clone
        + 'static,
    Mempool::Future: Send + 'static,
{
    /// Validates mempool lock-time consensus rules.
    ///
    /// Queries state only for time-based lock times.
    async fn verify_mempool_lock_time(
        tx: &Transaction,
        height: block::Height,
        state: Timeout<ZS>,
    ) -> Result<(), TransactionError> {
        // Skip the state query if we don't need the time for this check.
        let next_median_time_past = if tx.lock_time_is_time() {
            // This state query is much faster than loading UTXOs from the database,
            // so it doesn't need to be executed in parallel
            Some(
                Self::mempool_best_chain_next_median_time_past(state)
                    .await?
                    .to_chrono(),
            )
        } else {
            None
        };

        // This consensus check makes sure Zebra produces valid block templates.
        check::lock_time_has_passed(tx, height, next_median_time_past)?;

        Ok(())
    }

    /// Fetches the median-time-past of the *next* block after the best state tip.
    ///
    /// This is used to verify that the lock times of mempool transactions
    /// can be included in any valid next block.
    async fn mempool_best_chain_next_median_time_past(
        state: Timeout<ZS>,
    ) -> Result<DateTime32, TransactionError> {
        let query = state
            .clone()
            .oneshot(zs::Request::BestChainNextMedianTimePast);

        if let zebra_state::Response::BestChainNextMedianTimePast(median_time_past) = query
            .await
            .map_err(|e| TransactionError::ValidateMempoolLockTimeError(e.to_string()))?
        {
            Ok(median_time_past)
        } else {
            unreachable!("Request::BestChainNextMedianTimePast always responds with BestChainNextMedianTimePast")
        }
    }

    /// Looks up UTXOs spent by a mempool `tx`, first querying the best chain state
    /// and then the mempool for legacy and post-quantum (PQ) inputs whose outputs are not present
    /// in the best chain.
    ///
    /// `height` is the next block height, used to construct `Utxo` values for
    /// outputs sourced from the mempool.
    ///
    /// Returns an `OutPoint -> Utxo` map of the coins that the legacy and PQ
    /// inputs spend, a vec of `Output`s in the same order as the matching legacy inputs in `tx`,
    /// a vec of `(OutPoint, PqOutput)` pairs in the same order as the PQ inputs, and a vec of
    /// `OutPoint`s that were sourced from the mempool rather than the best chain.
    ///
    /// # Consensus
    ///
    /// A legacy input spends only a legacy coin, and a PQ input spends only a PQ coin, as in
    /// [`BlockTxVerifier::block_spent_utxos`]. This isolation holds whether the coin comes from
    /// the best chain or from an unmined transaction in the mempool.
    async fn mempool_spent_utxos(
        tx: Arc<Transaction>,
        height: block::Height,
        state: Timeout<ZS>,
        mempool: Option<Timeout<Mempool>>,
    ) -> Result<
        (
            HashMap<transparent::OutPoint, transparent::Utxo>,
            Vec<transparent::Output>,
            Vec<(transparent::OutPoint, transparent::PqOutput)>,
            Vec<transparent::OutPoint>,
        ),
        TransactionError,
    > {
        let inputs = tx.inputs();
        let mut spent_utxos = HashMap::new();
        // Pre-allocate with None so we can fill each slot by input index, preserving input order
        // even when chain and mempool UTXOs are fetched in separate passes.
        let mut spent_outputs: Vec<Option<transparent::Output>> = vec![None; inputs.len()];
        // Stores (input_idx, outpoint) for legacy UTXOs not found in the best chain.
        let mut legacy_mempool_outpoints: Vec<(usize, transparent::OutPoint)> = Vec::new();

        for (input_idx, input) in inputs.iter().enumerate() {
            if let transparent::Input::PrevOut { outpoint, .. } = input {
                let Some(utxo) = Self::best_chain_utxo(*outpoint, state.clone()).await? else {
                    legacy_mempool_outpoints.push((input_idx, *outpoint));
                    continue;
                };

                if utxo.is_pq() {
                    return Err(TransactionError::LegacyInputSpendsPqCoin {
                        input_index: input_idx,
                    });
                }
                spent_outputs[input_idx] = Some(utxo.output.clone());
                spent_utxos.insert(*outpoint, utxo);
            }
        }

        // Pair each PQ coin with the outpoint it was loaded from, in exact PQ input order, so the
        // signature hasher can refuse a coin loaded for another input.
        let pq_outpoints: Vec<transparent::OutPoint> = tx.pq_spent_outpoints().collect();
        let mut pq_spent_outputs: Vec<Option<(transparent::OutPoint, transparent::PqOutput)>> =
            vec![None; pq_outpoints.len()];
        let mut pq_mempool_outpoints: Vec<(usize, transparent::OutPoint)> = Vec::new();

        for (pq_input_index, outpoint) in pq_outpoints.into_iter().enumerate() {
            let Some(utxo) = Self::best_chain_utxo(outpoint, state.clone()).await? else {
                pq_mempool_outpoints.push((pq_input_index, outpoint));
                continue;
            };

            let pq_output = utxo
                .pq_output()
                .ok_or(TransactionError::PqInputSpendsLegacyCoin { pq_input_index })?;
            pq_spent_outputs[pq_input_index] = Some((outpoint, pq_output));
            spent_utxos.insert(outpoint, utxo);
        }

        if let Some(mempool) = mempool {
            for &(input_idx, spent_mempool_outpoint) in &legacy_mempool_outpoints {
                let output =
                    match Self::await_mempool_output(mempool.clone(), spent_mempool_outpoint)
                        .await?
                    {
                        transparent::CreatedOutput::Legacy(output) => output,
                        transparent::CreatedOutput::Pq(_) => {
                            return Err(TransactionError::LegacyInputSpendsPqCoin {
                                input_index: input_idx,
                            });
                        }
                    };

                spent_outputs[input_idx] = Some(output.clone());
                spent_utxos.insert(
                    spent_mempool_outpoint,
                    // Assume the Utxo height will be next height after the best chain tip height
                    //
                    // # Correctness
                    //
                    // If the tip height changes while an unmined transaction is being verified,
                    // the transaction must be re-verified before being added to the mempool.
                    transparent::Utxo::new(output, height, false),
                );
            }

            for &(pq_input_index, spent_mempool_outpoint) in &pq_mempool_outpoints {
                let pq_output =
                    match Self::await_mempool_output(mempool.clone(), spent_mempool_outpoint)
                        .await?
                    {
                        transparent::CreatedOutput::Pq(output) => output,
                        transparent::CreatedOutput::Legacy(_) => {
                            return Err(TransactionError::PqInputSpendsLegacyCoin {
                                pq_input_index,
                            });
                        }
                    };

                pq_spent_outputs[pq_input_index] = Some((spent_mempool_outpoint, pq_output));
                spent_utxos.insert(
                    spent_mempool_outpoint,
                    transparent::Utxo::new_pq(pq_output, height, false),
                );
            }
        } else if !legacy_mempool_outpoints.is_empty() || !pq_mempool_outpoints.is_empty() {
            return Err(TransactionError::TransparentInputNotFound);
        }

        // Convert back to return types; slots are in input order.
        let spent_outputs: Vec<transparent::Output> = spent_outputs.into_iter().flatten().collect();
        let pq_spent_outputs: Vec<(transparent::OutPoint, transparent::PqOutput)> =
            pq_spent_outputs.into_iter().flatten().collect();
        let spent_mempool_outpoints: Vec<transparent::OutPoint> = legacy_mempool_outpoints
            .into_iter()
            .chain(pq_mempool_outpoints)
            .map(|(_, op)| op)
            .collect();

        Ok((
            spent_utxos,
            spent_outputs,
            pq_spent_outputs,
            spent_mempool_outpoints,
        ))
    }

    /// Waits for the mempool to report the output created at `outpoint`.
    async fn await_mempool_output(
        mempool: Timeout<Mempool>,
        outpoint: transparent::OutPoint,
    ) -> Result<transparent::CreatedOutput, TransactionError> {
        match mempool
            .oneshot(mempool::Request::AwaitOutput(outpoint))
            .await
        {
            Ok(mempool::Response::UnspentOutput(output)) => Ok(output),
            Ok(_) => unreachable!("AwaitOutput always responds with UnspentOutput"),
            Err(err) => match err.downcast::<Elapsed>() {
                Ok(_) => Err(TransactionError::TransparentInputNotFound),
                Err(err) => Err(err.into()),
            },
        }
    }

    /// Returns the unspent UTXO at `outpoint` in the best chain, or `None` if the best chain
    /// has no unspent UTXO there.
    async fn best_chain_utxo(
        outpoint: transparent::OutPoint,
        state: Timeout<ZS>,
    ) -> Result<Option<transparent::Utxo>, TransactionError> {
        tracing::trace!("awaiting outpoint lookup");

        let query = state.oneshot(zs::Request::UnspentBestChainUtxo(outpoint));

        let zebra_state::Response::UnspentBestChainUtxo(utxo) = query
            .await
            .map_err(|_| TransactionError::TransparentInputNotFound)?
        else {
            unreachable!("UnspentBestChainUtxo always responds with Option<Utxo>")
        };
        tracing::trace!(?utxo, "got UTXO");

        Ok(utxo)
    }
}

/// Returns `true` if `tx` or `pq_spent_outputs` carries post-quantum (PQ) transparent inputs,
/// whose unlock scripts can reach up to ~2 MB and must be scanned and hashed off the Tokio
/// runtime threads.
fn has_pq_inputs(
    tx: &Transaction,
    pq_spent_outputs: &[(transparent::OutPoint, transparent::PqOutput)],
) -> bool {
    !pq_spent_outputs.is_empty()
        || tx
            .transparent_bundle()
            .is_some_and(|bundle| !bundle.pq_inputs().is_empty())
}

/// Validates standardness, signature-operation limits, and ZIP-317 fee policy for a mempool
/// transaction, then prepares its [`CachedFfiTransaction`].
fn prepare_mempool_transaction(
    unmined_tx: &UnminedTx,
    spent_utxos: &HashMap<transparent::OutPoint, transparent::Utxo>,
    spent_outputs: Vec<transparent::Output>,
    pq_spent_outputs: Vec<(transparent::OutPoint, transparent::PqOutput)>,
    nu: NetworkUpgrade,
) -> Result<(Amount<NonNegative>, u32, u32, Arc<CachedFfiTransaction>), TransactionError> {
    let tx = &unmined_tx.transaction;

    // Reject non-standard input scripts (oversized or non-push-only
    // scriptSigs, and high-sigop P2SH redeem scripts) *before*
    // doing expensive script verification, to avoid DoS attacks on
    // the script interpreter.
    check::mempool_standard_input_scripts(tx.as_ref(), &spent_outputs)?;

    // Reject post-quantum (PQ) input scripts above the standard size limit, and fail
    // PQ inputs that don't reveal the body of their coin with a script error, also before
    // verifying any signature.
    let pq_sigops = check::mempool_standard_pq_inputs(tx.as_ref(), &pq_spent_outputs)?;

    // Reject transactions above the standard sigop limit before script verification
    // checks every one of their signatures, in the same order as zcashd:
    // https://github.com/zcash/zcash/blob/v6.11.0/src/main.cpp#L1901-L1905
    //
    // The P2SH count includes the signature checks of PQ inputs, as
    // `CachedFfiTransaction::p2sh_sigops` does for block verification. Blocks that reuse
    // this verification count `p2sh_sigops`, so the two counts must agree.
    let sigops = tx.sigops();
    let p2sh_sigops =
        zebra_script::p2sh_sigop_count(tx.as_ref(), &spent_outputs).saturating_add(pq_sigops);
    let total_sigops = sigops.saturating_add(p2sh_sigops);
    if total_sigops > check::MAX_STANDARD_TX_SIGOPS {
        return Err(TransactionError::NonStandardSigops {
            sigops: total_sigops,
        });
    }

    // Apply ZIP-317 policy before expensive cryptographic verification.
    let miner_fee = miner_fee(tx.as_ref(), spent_utxos)?;
    let unpaid_actions = transaction::zip317::unpaid_actions(unmined_tx, miner_fee);
    transaction::zip317::mempool_checks(unpaid_actions, miner_fee, unmined_tx.size)?;

    let cached_ffi_transaction = Arc::new(
        CachedFfiTransaction::new(
            tx.clone(),
            Arc::new(spent_outputs),
            Arc::new(pq_spent_outputs),
            nu,
        )
        .map_err(|error| sighasher_error(error, tx.version(), nu))?,
    );

    Ok((miner_fee, sigops, p2sh_sigops, cached_ffi_transaction))
}

/// Runs CPU-bound post-quantum transaction preparation or signature-operation counting on the
/// Rayon thread pool, so scanning and hashing large PQ unlock scripts never blocks a Tokio worker
/// thread.
async fn spawn_fifo_tx<T, F>(f: F) -> Result<T, TransactionError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, TransactionError> + Send + 'static,
{
    #[cfg(test)]
    let recorded_threads = tests::PQ_OFFLOAD_THREADS.try_with(Clone::clone).ok();

    primitives::spawn_fifo(move || {
        #[cfg(test)]
        if let Some(threads) = recorded_threads {
            // The test that records threads might have stopped listening.
            let _ = threads.send((std::thread::current().id(), rayon::current_thread_index()));
        }
        f()
    })
    .await
    .map_err(|_| {
        BoxError::from(
            "threadpool unexpectedly dropped response channel sender. Is Zebra shutting down?",
        )
    })?
}

/// Returns the verification error for an `error` from building the signature hasher of a
/// `version` transaction under `nu`.
///
/// Only a consensus branch ID error means that `nu` doesn't support the transaction. Other
/// errors, such as a V7 transaction with more inputs than a signature hash can encode, are
/// script verification errors.
fn sighasher_error(
    error: zebra_script::Error,
    version: u32,
    nu: NetworkUpgrade,
) -> TransactionError {
    match error {
        zebra_script::Error::TxInvalid(zebra_chain::Error::InvalidConsensusBranchId) => {
            TransactionError::UnsupportedByNetworkUpgrade(version, nu)
        }
        error => TransactionError::Script(error),
    }
}

/// Returns the unmined ID of `tx`, whose mined ID is `hash`.
pub(crate) fn unmined_id(tx: &Transaction, hash: transaction::Hash) -> UnminedTxId {
    // Reuse the caller's precomputed hash instead of calling `Transaction::unmined_id()`,
    // which would re-serialize and re-hash the whole transaction.
    // `Transaction::auth_digest()` returns `None` for exactly the versions that
    // `UnminedTxId::from(&Transaction)` maps to `Legacy` (v1-v4), and `Some` for those it
    // maps to `Witnessed` (v5 onward), so deriving the variant from it stays correct if a
    // later transaction version is added.
    match tx.auth_digest() {
        None => UnminedTxId::Legacy(hash),
        Some(auth_digest) => UnminedTxId::Witnessed(transaction::WtxId {
            id: hash,
            auth_digest,
        }),
    }
}

/// A block that a transaction is verified in.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BlockContext {
    /// The block's height.
    pub(crate) height: block::Height,
    /// The time in the block's header.
    pub(crate) time: DateTime<Utc>,
    /// The network upgrade at `height`, which callers have already looked up.
    pub(crate) network_upgrade: NetworkUpgrade,
}

/// Checks the rules for `tx` that depend on `block`, the block it is in, without its scripts,
/// proofs or signatures.
///
/// The block transaction verifier starts with these checks. The block verifier runs only these
/// checks on a transaction that it takes from the mempool, and skips the rest of the block
/// transaction verifier for it, because the mempool has verified that transaction in the same
/// [`VerificationRulesEpoch`].
///
/// # Correctness
///
/// A rule that depends on the block's height or time, other than through its verification rules
/// epoch, must be checked here, or the block verifier won't check it for transactions it takes
/// from the mempool. A rule that activates inside a network upgrade and changes how scripts,
/// proofs or signatures are verified must instead start an epoch in [`VerificationRulesEpoch`],
/// so that the block verifier doesn't reuse verifications from before it activated.
/// `block_verification_only_depends_on_the_height_through_the_block_context_rules` in
/// `tests::prop` checks the rest of the block transaction verifier for the transactions it
/// generates.
pub(crate) fn check_block_context_rules(
    tx: &Transaction,
    block: &BlockContext,
    network: &Network,
    shielded_pool_freezes: &ShieldedPoolFreezes,
) -> Result<(), TransactionError> {
    check_common_consensus_rules(
        tx,
        block.height,
        block.network_upgrade,
        network,
        shielded_pool_freezes,
    )?;
    // Block transactions are checked against the block's own time directly.
    check::lock_time_has_passed(tx, block.height, block.time)?;
    Ok(())
}

/// Checks that `network_upgrade` supports `tx`'s version.
fn verify_transaction_network_upgrade(
    tx: &Transaction,
    network_upgrade: NetworkUpgrade,
) -> Result<(), TransactionError> {
    match tx.tx_version() {
        TxVersion::V4 => verify_v4_transaction_network_upgrade(tx, network_upgrade),
        TxVersion::V5 => verify_v5_transaction_network_upgrade(tx, network_upgrade),
        TxVersion::V6 => verify_v6_transaction_network_upgrade(tx, network_upgrade),
        TxVersion::V7 => verify_v7_transaction_network_upgrade(tx, network_upgrade),
        _ => Err(TransactionError::WrongVersion),
    }
}

/// Applies every consensus rule that a transaction must satisfy in both block and mempool
/// context.
///
/// # Correctness
///
/// [`BlockTxVerifier`] and [`MempoolTxVerifier`] are separate services with no shared code
/// path, so a rule added to only one of them silently makes the two disagree. When the
/// mempool accepts a transaction that block verification would reject, that transaction
/// reaches block templates. The block verifier takes the mempool's verification of a
/// transaction in a block on the mempool's tip instead of running [`BlockTxVerifier`], so
/// Zebra would accept that block, while nodes that verify the transaction in full reject it.
/// The rules in this function still run for that transaction, in `check_block_context_rules`.
/// See <https://github.com/ZcashFoundation/zebra/issues/9301>.
///
/// Any new rule that applies to a transaction regardless of where it is being verified
/// belongs here, so that both verifiers pick it up. Rules that only apply to one context
/// (mempool policy such as ZIP-317 and input standardness, or whole-block context such as
/// the block's own time) stay in the respective service.
///
/// The `is_coinbase` branches are unreachable from mempool verification, which rejects
/// coinbase transactions before calling this.
fn check_common_consensus_rules(
    tx: &Transaction,
    height: block::Height,
    network_upgrade: NetworkUpgrade,
    network: &Network,
    shielded_pool_freezes: &ShieldedPoolFreezes,
) -> Result<(), TransactionError> {
    check_structure_and_network_rules(tx, height, network_upgrade, network)?;

    if tx.is_coinbase() {
        check::coinbase_tx_no_prevout_joinsplit_spend(tx)?;
    } else if !tx.is_valid_non_coinbase() {
        return Err(TransactionError::NonCoinbaseHasCoinbaseInput);
    }

    // Validate `nExpiryHeight` consensus rules
    if tx.is_coinbase() {
        check::coinbase_expiry_height(&height, tx, network)?;
    } else {
        check::non_coinbase_expiry_height(&height, tx)?;
    }

    // Transaction invariants that apply regardless of request type or transaction version.
    // These are pure consensus rules over the transaction structure and must always hold.
    check_transaction_invariants(tx, height, network)?;

    // Reject unsupported transaction versions before the mempool queries state UTXOs, waits on
    // `AwaitOutput`, or precomputes sighashes, and when the block verifier reuses a mempool
    // verification.
    verify_transaction_network_upgrade(tx, network_upgrade)?;

    // Soft fork: a frozen shielded pool can't be used, from its freeze height onward.
    //
    // The freeze persists across network upgrades, and applies to coinbase transactions too.
    // It comes after the other structural rules, so a transaction that also breaks one of them
    // gets that rule's error and misbehaviour score, and before the proofs and signatures are
    // verified, so a transaction in a frozen pool is rejected cheaply.
    if let Some((pool, freeze)) = shielded_pool_freezes.frozen_pool_used_by(tx, height) {
        return Err(TransactionError::FrozenShieldedPool {
            pool,
            freeze_height: freeze.height,
        });
    }

    // Soft fork: no Sapling outputs from the note creation closure height of the Sapling pool,
    // and no Orchard pool actions with outputs enabled from that of the Orchard pool. Like a
    // freeze, a closure applies to coinbase transactions.
    if let Some((pool, closure_height)) =
        shielded_pool_freezes.note_creation_closure_broken_by(tx, height)
    {
        return Err(TransactionError::NoteCreationClosed {
            pool,
            closure_height,
        });
    }

    Ok(())
}

/// Performs basic structural validation and the shielded pool rules of network upgrades.
fn check_structure_and_network_rules(
    tx: &Transaction,
    height: block::Height,
    network_upgrade: NetworkUpgrade,
    network: &Network,
) -> Result<(), TransactionError> {
    // Callers pass the network upgrade at `height`, which they already have, because
    // `NetworkUpgrade::current` rebuilds the activation height map on each call.
    debug_assert_eq!(
        network_upgrade,
        NetworkUpgrade::current(network, height),
        "callers pass the network upgrade at the transaction's verification height"
    );

    check::has_inputs_and_outputs(tx)?;
    check::has_enough_orchard_flags(tx)?;
    // NU6.3 / Ironwood flag rules (no-ops for pre-v6 transactions).
    check::has_enough_ironwood_flags(tx)?;
    check::orchard_cross_address_disabled(tx)?;
    check::consensus_branch_id(tx, height, network)?;
    // [NU6.3 onward] valueBalanceOrchard must be non-negative (Orchard pool frozen against new
    // inflows; see `orchard_value_balance_non_negative`), and coinbase transactions must have an
    // empty Orchard component (new shielded coinbase value is routed to the Ironwood pool instead).
    // Like the NU8 Sapling rules below, these run after the branch ID check so the mempool rejects
    // an NU6.2 transaction from a lagging peer with `WrongConsensusBranchId`, which is exempt from
    // misbehaviour scoring during the activation grace period.
    check::orchard_value_balance_non_negative(tx, network_upgrade)?;
    check::coinbase_orchard_component_empty(tx, network_upgrade)?;
    // [NU8 onward] The Sapling pool is closed to new value, and coinbase transactions can't create
    // Sapling notes (ZIP 219). These rules run after the branch ID check, so the mempool rejects a
    // transaction signed for NU7 by a peer that hasn't reached NU8 yet as `WrongConsensusBranchId`,
    // which it doesn't score during the activation grace period. A v4 transaction has no branch ID,
    // so the mempool's peer scoring exempts a v4 deposit instead.
    check::sapling_value_balance_non_negative(tx, network_upgrade)?;
    check::coinbase_sapling_outputs_empty(tx, network_upgrade)?;

    // The ZIP 248 and ZIP 233 rules that need no chain state, checked by `zcash_primitives`. This
    // call comes after the branch ID check, so a V7 transaction made for a later network upgrade
    // gets the branch ID error, which doesn't count against the peer that sent it. From NU8
    // onward, ZIP 233 is active and a positive NSM delta maps to `V7NsmAddsValue`.
    //
    // They count post-quantum (PQ) inputs and outputs as transparent inputs and outputs: a
    // coinbase transaction has no PQ inputs, no PQ input spends the null outpoint, the legacy
    // and PQ inputs spend distinct coins, every PQ output uses a defined format and scheme pair,
    // and the legacy and PQ outputs total at most `MAX_MONEY`.
    // `check::transparent_delta_matches_spent_coins` checks the transparent value pool delta
    // against the spent coins, which the library leaves to the caller.
    if tx.tx_version() == TxVersion::V7 {
        tx.check_v7_consensus_rules().map_err(|error| match error {
            zcash_primitives::transaction::V7ConsensusError::Zip233DeltaPositive { .. } => {
                TransactionError::V7NsmAddsValue
            }
            other => TransactionError::V7ConsensusRule(other.to_string()),
        })?;
    }

    // Soft fork: temporarily require transactions to not contain Orchard actions.
    //
    // This soft fork was added while NU 6.1 was the active epoch on the Zcash
    // chain, but we apply it uniformly even if NU 6.1 is not active in case it is
    // ported to other chains with a different sequence of NUs.
    //
    // This will be treated as "Rules that apply generally before the next NU"
    // when we add the NU that re-enables Orchard actions.
    if network.is_orchard_temporarily_disabled(height) && tx.has_orchard_shielded_data() {
        return Err(TransactionError::Other(
            "transaction has Orchard actions (temporarily disabled)".into(),
        ));
    }

    // From the network upgrade that re-enables Orchard actions (NU6.2), require
    // that any Orchard proof has the canonical length for its number of actions.
    // A proof that is present but not canonically sized can be padded with
    // arbitrary trailing data without affecting its validity, allowing excess
    // bandwidth and storage costs to be imposed while paying only fees sized to a
    // canonical proof (GHSA-jfw5-j458-pfv6).
    //
    // This is a constricting rule, so it is gated on that network upgrade:
    // Orchard actions mined before it, under earlier rules that did not enforce
    // the proof size, must remain valid so that nodes can sync and reindex the
    // chain before the soft fork that temporarily disabled Orchard. Orchard
    // bundles are deserialized leniently, so the size is checked here, where the
    // block height is available, rather than during parsing.
    //
    // The gate activates at the NU6.2 activation height committed in
    // MAINNET/TESTNET_ACTIVATION_HEIGHTS. See
    // `Network::orchard_canonical_proof_size_rule_active`.
    if network.orchard_canonical_proof_size_rule_active(height)
        && !tx.orchard_proof_size_is_canonical()
    {
        return Err(TransactionError::OrchardProofSize);
    }

    // The Ironwood bundle's Halo2 proof must also have a canonical size. Ironwood only exists
    // from NU6.3 onward (there is no legacy lenient period as there was for Orchard), so this is
    // enforced unconditionally whenever an Ironwood bundle is present. Like the Orchard bundle,
    // Ironwood bundles are deserialized leniently, so the size is checked here rather than during
    // parsing.
    if !tx.ironwood_proof_size_is_canonical() {
        return Err(TransactionError::IronwoodProofSize);
    }

    Ok(())
}

/// Validates transaction invariants.
fn check_transaction_invariants(
    tx: &Transaction,
    height: block::Height,
    network: &Network,
) -> Result<(), TransactionError> {
    // Consensus rule:
    //
    // > Either v_{pub}^{old} or v_{pub}^{new} MUST be zero.
    //
    // https://zips.z.cash/protocol/protocol.pdf#joinsplitdesc
    check::joinsplit_has_vpub_zero(tx)?;

    // [Canopy onward]: `vpub_old` MUST be zero.
    // https://zips.z.cash/protocol/protocol.pdf#joinsplitdesc
    check::disabled_add_to_sprout_pool(tx, height, network)?;

    check::spend_conflicts(tx)?;

    Ok(())
}

/// Checks that every transparent coinbase output spent by `tx` has matured
/// by `height`.
///
/// This check applies only to mempool transactions. Block transactions are
/// checked during contextual validation in the state (see #2336).
///
/// Calls [`check::tx_transparent_coinbase_spends_maturity`] with an empty
/// `block_new_outputs` map, since mempool transactions have no block context.
///
/// Returns `Ok(())` if every transparent coinbase output spent by the transaction is
/// mature and valid for the given height, or a [`TransactionError`] if the transaction
/// spends transparent coinbase outputs that are immature and invalid for the given height.
fn check_maturity_height(
    tx: Arc<Transaction>,
    height: block::Height,
    network: &Network,
    spent_utxos: &HashMap<transparent::OutPoint, transparent::Utxo>,
) -> Result<(), TransactionError> {
    check::tx_transparent_coinbase_spends_maturity(
        network,
        &tx,
        height,
        Arc::new(HashMap::new()),
        spent_utxos,
    )
}

/// Dispatches version-specific async verification checks for `tx`.
///
/// `nu` is the network upgrade active at the transaction's verification height,
/// pre-computed by the caller using [`NetworkUpgrade::current`].
///
/// The version-specific functions also check that `nu` supports the transaction's version as
/// defense in depth after `check_common_consensus_rules`.
///
/// `tx_id` must be the unmined ID of `tx`: the shielded verifiers key their caches on it, so an
/// ID that does not identify `tx` would let one transaction's bundle be answered from another's
/// verification. A v5, v6 or v7 transaction's witnessed ID is passed down to the Halo2 verifier,
/// which needs the transaction's authorizing-data digest; a legacy ID has none, so those bundles
/// are verified without consulting the Halo2 cache.
///
/// Returns [`TransactionError::WrongVersion`] for V1-V3 transactions, which
/// are not supported by any network upgrade Zebra verifies.
fn dispatch_version_verification(
    tx: &Transaction,
    nu: NetworkUpgrade,
    script_verifier: script::Verifier,
    cached_ffi_transaction: Arc<CachedFfiTransaction>,
    tx_id: UnminedTxId,
) -> Result<AsyncChecks, TransactionError> {
    // V5, V6 and V7 transactions always have a witnessed ID, so this is `Some` for the versions
    // that reach the Orchard verifiers below. It stays an `Option` rather than an assertion
    // because a missing ID only costs a cache miss, and consensus code must not panic on
    // transaction data.
    let wtx_id = match tx_id {
        UnminedTxId::Witnessed(wtx_id) => Some(wtx_id),
        UnminedTxId::Legacy(_) => None,
    };

    match tx.tx_version() {
        TxVersion::Sprout(_) | TxVersion::V3 => {
            tracing::debug!(?tx, "got transaction with wrong version");
            Err(TransactionError::WrongVersion)
        }
        TxVersion::V4 => {
            verify_v4_transaction(tx, nu, script_verifier, cached_ffi_transaction, tx_id)
        }
        TxVersion::V5 => verify_v5_transaction(
            tx,
            nu,
            script_verifier,
            cached_ffi_transaction,
            tx_id,
            wtx_id,
        ),
        TxVersion::V6 => verify_v6_transaction(
            tx,
            nu,
            script_verifier,
            cached_ffi_transaction,
            tx_id,
            wtx_id,
        ),
        // A V7 transaction must not reach `verify_v6_transaction`, which would panic on its
        // sighash.
        TxVersion::V7 => {
            // Only the witnessed ID commits to the anchors, proofs and signatures of V7 bundles.
            let wtx_id = wtx_id.ok_or(TransactionError::WrongVersion)?;
            verify_v7_transaction(tx, nu, script_verifier, cached_ffi_transaction, wtx_id)
        }
        #[allow(unreachable_patterns)]
        _ => {
            tracing::debug!(?tx, "got transaction with unsupported version");
            Err(TransactionError::WrongVersion)
        }
    }
}

/// Verify a V4 transaction.
///
/// Returns a set of asynchronous checks that must all succeed for the transaction to be
/// considered valid. These checks include:
///
/// - transparent transfers
/// - sprout shielded data
/// - sapling shielded data
///
/// The parameters of this method are:
///
/// - the `tx` transaction to verify
/// - the `nu` network upgrade active at the transaction's verification height
/// - the `script_verifier` to use for verifying the transparent transfers
/// - the prepared `cached_ffi_transaction` used by the script verifier
/// - the transaction's `tx_id`, used by the Sapling verification cache
#[allow(clippy::unwrap_in_result)]
fn verify_v4_transaction(
    tx: &Transaction,
    nu: NetworkUpgrade,
    script_verifier: script::Verifier,
    cached_ffi_transaction: Arc<CachedFfiTransaction>,
    tx_id: UnminedTxId,
) -> Result<AsyncChecks, TransactionError> {
    verify_v4_transaction_network_upgrade(tx, nu)?;

    let sapling_bundle = cached_ffi_transaction.sighasher().sapling_bundle();

    let sighash = cached_ffi_transaction
        .sighasher()
        .sighash(HashType::ALL, None);

    Ok(
        verify_transparent_inputs_and_outputs(tx, script_verifier, cached_ffi_transaction)?
            .and(verify_sprout_shielded_data(tx, &sighash)?)
            .and(verify_sapling_bundle(sapling_bundle, &sighash, tx_id)),
    )
}

/// Verifies if a V4 `transaction` is supported by `network_upgrade`.
fn verify_v4_transaction_network_upgrade(
    transaction: &Transaction,
    network_upgrade: NetworkUpgrade,
) -> Result<(), TransactionError> {
    match network_upgrade {
        // Supports V4 transactions
        //
        // # Consensus
        //
        // > [Sapling to Canopy inclusive, pre-NU5] The transaction version number MUST be 4,
        // > and the version group ID MUST be 0x892F2085.
        //
        // > [NU5 onward] The transaction version number MUST be 4 or 5.
        // > If the transaction version number is 4 then the version group ID MUST be 0x892F2085.
        // > If the transaction version number is 5 then the version group ID MUST be 0x26A7270A.
        //
        // https://zips.z.cash/protocol/protocol.pdf#txnconsensus
        //
        // Note: Here we verify the transaction version number of the above two rules, the group
        // id is checked in zebra-chain crate, in the transaction serialize.
        NetworkUpgrade::Sapling
        | NetworkUpgrade::Blossom
        | NetworkUpgrade::Heartwood
        | NetworkUpgrade::Canopy
        | NetworkUpgrade::Nu5
        | NetworkUpgrade::Nu6
        | NetworkUpgrade::Nu6_1
        | NetworkUpgrade::Nu6_2
        | NetworkUpgrade::Nu6_3 => Ok(()),

        // Does not support V4 transactions
        //
        // # Consensus
        //
        // > [NU7 onward] The transaction version number MUST be 5 or 6.
        //
        // <https://zips.z.cash/zip-2003>
        //
        // `ZFuture` follows NU7, so it inherits the V4 rejection.
        //
        // This rule is deliberately not gated behind `zcash_unstable = "nu7"`: it is a no-op
        // until NU7 has an activation height on a network, so gating it would only make the
        // gated and ungated builds diverge without changing behaviour on any live network.
        NetworkUpgrade::Genesis
        | NetworkUpgrade::BeforeOverwinter
        | NetworkUpgrade::Overwinter
        | NetworkUpgrade::Nu7
        | NetworkUpgrade::Nu8 => Err(TransactionError::UnsupportedByNetworkUpgrade(
            transaction.version(),
            network_upgrade,
        )),

        #[cfg(zcash_unstable = "zfuture")]
        NetworkUpgrade::ZFuture => Err(TransactionError::UnsupportedByNetworkUpgrade(
            transaction.version(),
            network_upgrade,
        )),
    }
}

/// Verify a V5 transaction.
///
/// Returns a set of asynchronous checks that must all succeed for the transaction to be
/// considered valid. These checks include:
///
/// - transaction support by the selected network upgrade, as checked by
///   [`verify_v5_transaction_network_upgrade`]
/// - transparent transfers
/// - sapling shielded data (TODO)
/// - orchard shielded data (TODO)
///
/// The parameters of this method are:
///
/// - the `tx` transaction to verify
/// - the `nu` network upgrade active at the transaction's verification height
/// - the `script_verifier` to use for verifying the transparent transfers
/// - the prepared `cached_ffi_transaction` used by the script verifier
/// - the transaction's `tx_id` and `wtx_id`, used by the shielded verification caches
#[allow(clippy::unwrap_in_result)]
fn verify_v5_transaction(
    tx: &Transaction,
    nu: NetworkUpgrade,
    script_verifier: script::Verifier,
    cached_ffi_transaction: Arc<CachedFfiTransaction>,
    tx_id: UnminedTxId,
    wtx_id: Option<transaction::WtxId>,
) -> Result<AsyncChecks, TransactionError> {
    verify_v5_transaction_network_upgrade(tx, nu)?;

    let sapling_bundle = cached_ffi_transaction.sighasher().sapling_bundle();
    let orchard_bundle = cached_ffi_transaction.sighasher().orchard_bundle();

    let sighash = cached_ffi_transaction
        .sighasher()
        .sighash(HashType::ALL, None);

    Ok(
        verify_transparent_inputs_and_outputs(tx, script_verifier, cached_ffi_transaction)?
            .and(verify_sapling_bundle(sapling_bundle, &sighash, tx_id))
            .and(verify_orchard_bundle(orchard_bundle, &sighash, nu, wtx_id)),
    )
}

/// Verifies if a V5 `transaction` is supported by `network_upgrade`.
fn verify_v5_transaction_network_upgrade(
    transaction: &Transaction,
    network_upgrade: NetworkUpgrade,
) -> Result<(), TransactionError> {
    match network_upgrade {
        // Supports V5 transactions
        //
        // # Consensus
        //
        // > [NU5 onward] The transaction version number MUST be 4 or 5.
        // > If the transaction version number is 4 then the version group ID MUST be 0x892F2085.
        // > If the transaction version number is 5 then the version group ID MUST be 0x26A7270A.
        //
        // https://zips.z.cash/protocol/protocol.pdf#txnconsensus
        //
        // Note: Here we verify the transaction version number of the above rule, the group
        // id is checked in zebra-chain crate, in the transaction serialize.
        NetworkUpgrade::Nu5
        | NetworkUpgrade::Nu6
        | NetworkUpgrade::Nu6_1
        | NetworkUpgrade::Nu6_2
        | NetworkUpgrade::Nu6_3
        | NetworkUpgrade::Nu7
        | NetworkUpgrade::Nu8 => Ok(()),

        #[cfg(zcash_unstable = "zfuture")]
        NetworkUpgrade::ZFuture => Ok(()),

        // Does not support V5 transactions
        NetworkUpgrade::Genesis
        | NetworkUpgrade::BeforeOverwinter
        | NetworkUpgrade::Overwinter
        | NetworkUpgrade::Sapling
        | NetworkUpgrade::Blossom
        | NetworkUpgrade::Heartwood
        | NetworkUpgrade::Canopy => Err(TransactionError::UnsupportedByNetworkUpgrade(
            transaction.version(),
            network_upgrade,
        )),
    }
}

/// Verifies a V6 (NU6.3 / Ironwood) transaction's shielded data.
///
/// Differs from [`verify_v5_transaction`] in the Orchard verifier: a v6 Orchard bundle
/// commits to the NU6.3 cross-address circuit, so it (and the Ironwood bundle) verify under the
/// NU6.3 key, not the v5 fixed key.
fn verify_v6_transaction(
    tx: &Transaction,
    nu: NetworkUpgrade,
    script_verifier: script::Verifier,
    cached_ffi_transaction: Arc<CachedFfiTransaction>,
    tx_id: UnminedTxId,
    wtx_id: Option<transaction::WtxId>,
) -> Result<AsyncChecks, TransactionError> {
    verify_v6_transaction_network_upgrade(tx, nu)?;

    let sapling_bundle = cached_ffi_transaction.sighasher().sapling_bundle();
    let orchard_bundle = cached_ffi_transaction.sighasher().orchard_bundle();
    let ironwood_bundle = cached_ffi_transaction.sighasher().ironwood_bundle();

    let sighash = cached_ffi_transaction
        .sighasher()
        .sighash(HashType::ALL, None);

    // The Ironwood bundle reuses the Orchard Action proof system and the NU6.3 circuit key, so
    // it is verified the same way as the v6 Orchard bundle (against the NU6.3 key).
    Ok(
        verify_transparent_inputs_and_outputs(tx, script_verifier, cached_ffi_transaction)?
            .and(verify_sapling_bundle(sapling_bundle, &sighash, tx_id))
            .and(verify_orchard_v6_bundle(orchard_bundle, &sighash, wtx_id))
            .and(verify_orchard_v6_bundle(ironwood_bundle, &sighash, wtx_id)),
    )
}

/// Verifies that a V6 `transaction` is supported by `network_upgrade`.
///
/// V6 transactions are only valid from NU6.3 onward.
fn verify_v6_transaction_network_upgrade(
    transaction: &Transaction,
    network_upgrade: NetworkUpgrade,
) -> Result<(), TransactionError> {
    match network_upgrade {
        NetworkUpgrade::Nu6_3 | NetworkUpgrade::Nu7 | NetworkUpgrade::Nu8 => Ok(()),

        #[cfg(zcash_unstable = "zfuture")]
        NetworkUpgrade::ZFuture => Ok(()),

        // V6 transactions are not valid before NU6.3.
        NetworkUpgrade::Genesis
        | NetworkUpgrade::BeforeOverwinter
        | NetworkUpgrade::Overwinter
        | NetworkUpgrade::Sapling
        | NetworkUpgrade::Blossom
        | NetworkUpgrade::Heartwood
        | NetworkUpgrade::Canopy
        | NetworkUpgrade::Nu5
        | NetworkUpgrade::Nu6
        | NetworkUpgrade::Nu6_1
        | NetworkUpgrade::Nu6_2 => Err(TransactionError::UnsupportedByNetworkUpgrade(
            transaction.version(),
            network_upgrade,
        )),
    }
}

/// Verifies the scripts, proofs and signatures of a V7 ([ZIP 248]) transaction.
///
/// It queues the same checks as [`verify_v6_transaction`], against different sighashes: each
/// signature of a V7 transaction has its own, and its Orchard and Ironwood bundles verify under
/// the NU6.3 key, like those of a V6 transaction. The shared sighash that the earlier versions
/// use does not exist for V7, and asking for it panics, so nothing here does.
///
/// [ZIP 248]: https://zips.z.cash/zip-0248#variant-0-signature-digest
fn verify_v7_transaction(
    tx: &Transaction,
    nu: NetworkUpgrade,
    script_verifier: script::Verifier,
    cached_ffi_transaction: Arc<CachedFfiTransaction>,
    wtx_id: transaction::WtxId,
) -> Result<AsyncChecks, TransactionError> {
    verify_v7_transaction_network_upgrade(tx, nu)?;

    // The bundles and their sighashes come from the same cached transaction, which the
    // verifiers' cache keys rely on.
    let sighasher = cached_ffi_transaction.sighasher();
    let sapling =
        v7_bundle_with_sighashes(sighasher.sapling_bundle(), sighasher.v7_sapling_sighashes())?;
    let orchard =
        v7_bundle_with_sighashes(sighasher.orchard_bundle(), sighasher.v7_orchard_sighashes())?;
    let ironwood = v7_bundle_with_sighashes(
        sighasher.ironwood_bundle(),
        sighasher.v7_ironwood_sighashes(),
    )?;

    // The script verifier uses the V7 sighash of each transparent input, and only accepts
    // `SIGHASH_ALL` signatures for it.
    Ok(
        verify_transparent_inputs_and_outputs(tx, script_verifier, cached_ffi_transaction)?
            .and(verify_v7_sapling_bundle(sapling, wtx_id))
            .and(verify_v7_orchard_bundle(orchard, wtx_id))
            .and(verify_v7_orchard_bundle(ironwood, wtx_id)),
    )
}

/// The sighash of each spend or action of a bundle of a V7 transaction, in order, and the
/// sighash of the bundle's binding signature.
type V7Sighashes = (Vec<SigHash>, SigHash);

/// Returns a bundle of a V7 transaction with the sighashes of its signatures, or `None` if the
/// transaction has no such bundle.
///
/// # Errors
///
/// Returns [`TransactionError::WrongVersion`] for a bundle without sighashes, so that a bundle
/// is never accepted without its signatures being checked. A bundle of a V7 transaction always
/// has them: the sighash methods only return `None` for another version or a missing bundle.
fn v7_bundle_with_sighashes<Bundle>(
    bundle: Option<Bundle>,
    sighashes: Option<V7Sighashes>,
) -> Result<Option<(Bundle, V7Sighashes)>, TransactionError> {
    match (bundle, sighashes) {
        (Some(bundle), Some(sighashes)) => Ok(Some((bundle, sighashes))),
        (Some(_), None) => Err(TransactionError::WrongVersion),
        (None, _) => Ok(None),
    }
}

/// Verifies that a V7 `transaction` is supported by `network_upgrade`.
///
/// V7 transactions ([ZIP 248](https://zips.z.cash/zip-0248)) are only valid from NU8 onward.
fn verify_v7_transaction_network_upgrade(
    transaction: &Transaction,
    network_upgrade: NetworkUpgrade,
) -> Result<(), TransactionError> {
    match network_upgrade {
        NetworkUpgrade::Nu8 => Ok(()),

        #[cfg(zcash_unstable = "zfuture")]
        NetworkUpgrade::ZFuture => Ok(()),

        // V7 transactions are not valid before NU8.
        NetworkUpgrade::Genesis
        | NetworkUpgrade::BeforeOverwinter
        | NetworkUpgrade::Overwinter
        | NetworkUpgrade::Sapling
        | NetworkUpgrade::Blossom
        | NetworkUpgrade::Heartwood
        | NetworkUpgrade::Canopy
        | NetworkUpgrade::Nu5
        | NetworkUpgrade::Nu6
        | NetworkUpgrade::Nu6_1
        | NetworkUpgrade::Nu6_2
        | NetworkUpgrade::Nu6_3
        | NetworkUpgrade::Nu7 => Err(TransactionError::UnsupportedByNetworkUpgrade(
            transaction.version(),
            network_upgrade,
        )),
    }
}

/// Verifies if a transaction's transparent inputs are valid using the provided
/// `script_verifier` and `cached_ffi_transaction`.
///
/// Returns the asynchronous script verification checks for the legacy and post-quantum (PQ)
/// transparent inputs in `tx`, one check per input.
fn verify_transparent_inputs_and_outputs(
    tx: &Transaction,
    script_verifier: script::Verifier,
    cached_ffi_transaction: Arc<CachedFfiTransaction>,
) -> Result<AsyncChecks, TransactionError> {
    if tx.is_coinbase() {
        // The script verifier only verifies PrevOut inputs and their corresponding UTXOs.
        // Coinbase transactions don't have any PrevOut inputs, and the ZIP 248 rules reject a
        // V7 coinbase transaction with PQ inputs.
        Ok(AsyncChecks::new())
    } else {
        // feed all of the inputs to the script verifier
        let (legacy_count, pq_count) = tx.transparent_bundle().map_or((0, 0), |bundle| {
            (bundle.vin().len(), bundle.pq_inputs().len())
        });

        let legacy_inputs =
            (0..legacy_count).map(|input_index| (script::InputKind::Legacy, input_index));
        let pq_inputs = (0..pq_count).map(|input_index| (script::InputKind::Pq, input_index));

        let script_checks = legacy_inputs
            .chain(pq_inputs)
            .map(move |(kind, input_index)| {
                let request = script::Request {
                    cached_ffi_transaction: cached_ffi_transaction.clone(),
                    kind,
                    input_index,
                };

                script_verifier.oneshot(request)
            })
            .collect();

        Ok(script_checks)
    }
}

/// Verifies a transaction's Sprout shielded join split data.
fn verify_sprout_shielded_data(
    tx: &Transaction,
    shielded_sighash: &SigHash,
) -> Result<AsyncChecks, TransactionError> {
    let mut checks = AsyncChecks::new();

    if let Some(sprout_bundle) = tx.sprout_bundle() {
        for joinsplit in &sprout_bundle.joinsplits {
            // # Consensus
            //
            // > The proof π_ZKJoinSplit MUST be valid given a
            // > primary input formed from the relevant other fields and h_{Sig}
            //
            // https://zips.z.cash/protocol/protocol.pdf#joinsplitdesc
            //
            // Queue the verification of the Groth16 spend proof
            // for each JoinSplit description while adding the
            // resulting future to our collection of async
            // checks that (at a minimum) must pass for the
            // transaction to verify.
            checks.push(primitives::groth16::JOINSPLIT_VERIFIER.oneshot(
                primitives::groth16::joinsplit_to_item(joinsplit, &sprout_bundle.joinsplit_pubkey)?,
            ));
        }

        // # Consensus
        //
        // > If effectiveVersion ≥ 2 and nJoinSplit > 0, then:
        // > - joinSplitPubKey MUST be a valid encoding of an Ed25519 validating key
        // > - joinSplitSig MUST represent a valid signature under
        //     joinSplitPubKey of dataToBeSigned, as defined in § 4.11
        //
        // https://zips.z.cash/protocol/protocol.pdf#txnconsensus
        //
        // The `if` part is indirectly enforced, since the `joinsplit_data`
        // is only parsed if those conditions apply in
        // [`Transaction::zcash_deserialize`].
        //
        // The valid encoding is defined in
        //
        // > A valid Ed25519 validating key is defined as a sequence of 32
        // > bytes encoding a point on the Ed25519 curve
        //
        // https://zips.z.cash/protocol/protocol.pdf#concreteed25519
        //
        // which is enforced during signature verification, in both batched
        // and single verification, when decompressing the encoded point.
        //
        // Queue the validation of the JoinSplit signature while
        // adding the resulting future to our collection of
        // async checks that (at a minimum) must pass for the
        // transaction to verify.
        //
        // https://zips.z.cash/protocol/protocol.pdf#sproutnonmalleability
        // https://zips.z.cash/protocol/protocol.pdf#txnencodingandconsensus
        let ed25519_verifier = primitives::ed25519::VERIFIER.clone();
        let pub_key = zebra_chain::primitives::ed25519::VerificationKeyBytes::from(
            sprout_bundle.joinsplit_pubkey,
        );
        let sig = zebra_chain::primitives::ed25519::Signature::from(sprout_bundle.joinsplit_sig);
        let ed25519_item = (pub_key, sig, shielded_sighash).into();

        checks.push(ed25519_verifier.oneshot(ed25519_item));
    }

    Ok(checks)
}

/// Verifies a transaction's Sapling shielded data.
///
/// `tx_id` must identify the transaction containing `bundle`; the verifier's cache adds it to the
/// key that lets a mempool verification be reused for the block that mines it.
fn verify_sapling_bundle(
    bundle: Option<sapling_crypto::Bundle<sapling_crypto::bundle::Authorized, ZatBalance>>,
    sighash: &SigHash,
    tx_id: UnminedTxId,
) -> AsyncChecks {
    let mut async_checks = AsyncChecks::new();

    // The Sapling batch verifier checks the following consensus rules:
    //
    // # Consensus
    //
    // > The proof π_ZKSpend MUST be valid given a primary input formed from the other fields
    // > except spendAuthSig.
    //
    // > The spend authorization signature MUST be a valid SpendAuthSig signature over SigHash
    // > using rk as the validating key.
    //
    // > [NU5 onward] As specified in § 5.4.7 ‘RedDSA, RedJubjub, and RedPallas’ on p. 88, the
    // > validation of the 𝑅 component of the signature changes to prohibit non-canonical
    // > encodings.
    //
    // https://zips.z.cash/protocol/protocol.pdf#spenddesc
    //
    // # Consensus
    //
    // > The proof π_ZKOutput MUST be valid given a primary input formed from the other fields
    // > except C^enc and C^out.
    //
    // https://zips.z.cash/protocol/protocol.pdf#outputdesc
    //
    // # Consensus
    //
    // > The Spend transfers and Action transfers of a transaction MUST be consistent with its
    // > vbalanceSapling value as specified in § 4.13 ‘Balance and Binding Signature (Sapling)’.
    //
    // https://zips.z.cash/protocol/protocol.pdf#spendsandoutputs
    //
    // # Consensus
    //
    // > [Sapling onward] If effectiveVersion ≥ 4 and nSpendsSapling + nOutputsSapling > 0,
    // > then:
    // >
    // > – let bvk^{Sapling} and SigHash be as defined in § 4.13;
    // > – bindingSigSapling MUST represent a valid signature under the transaction binding
    // >   validating key bvk Sapling of SigHash — i.e.
    // >   BindingSig^{Sapling}.Validate_{bvk^{Sapling}}(SigHash, bindingSigSapling ) = 1.
    //
    // Note that the `if` part is indirectly enforced, since the `sapling_shielded_data` is only
    // parsed if those conditions apply in [`Transaction::zcash_deserialize`].
    //
    // > [NU5 onward] As specified in § 5.4.7, the validation of the 𝑅 component of the
    // > signature changes to prohibit non-canonical encodings.
    //
    // https://zips.z.cash/protocol/protocol.pdf#txnconsensus
    if let Some(bundle) = bundle {
        let verifier = primitives::sapling::VERIFIER.clone();
        #[cfg(test)]
        let verifier = tests::SAPLING_CACHE_VERIFIER
            .try_with(Clone::clone)
            .unwrap_or(verifier);
        async_checks
            .push(verifier.oneshot(primitives::sapling::Item::new(bundle, *sighash, tx_id)));
    }

    async_checks
}

/// Verifies the Sapling bundle of a V7 transaction, with the sighash of each of its signatures.
///
/// The Sapling batch verifier checks the same consensus rules as for
/// [`verify_sapling_bundle`]. `wtx_id` must identify the transaction that contains the bundle,
/// and the sighashes must be that transaction's own, because the verifier's cache only keys on
/// the ID and the binding sighash.
fn verify_v7_sapling_bundle(
    bundle: Option<(
        sapling_crypto::Bundle<sapling_crypto::bundle::Authorized, ZatBalance>,
        V7Sighashes,
    )>,
    wtx_id: transaction::WtxId,
) -> AsyncChecks {
    let mut async_checks = AsyncChecks::new();

    if let Some((bundle, (spend_sighashes, binding_sighash))) = bundle {
        let verifier = primitives::sapling::VERIFIER.clone();
        #[cfg(test)]
        let verifier = tests::SAPLING_CACHE_VERIFIER
            .try_with(Clone::clone)
            .unwrap_or(verifier);
        async_checks.push(
            verifier.oneshot(primitives::sapling::Item::new_with_sighashes(
                bundle,
                &spend_sighashes,
                binding_sighash,
                wtx_id,
            )),
        );
    }

    async_checks
}

/// Verifies a **v5** transaction's Orchard bundle.
///
/// A v5 Orchard bundle commits to the Orchard Action circuit of the block's era, so the
/// verifying key is selected by `network_upgrade` via
/// [`primitives::halo2::orchard_v5_verifier_for`]: the historical insecure key before NU6.2, the
/// fixed key from NU6.2 until NU6.3, and the NU6.3 key from NU6.3 onward. The Orchard-pool
/// cross-address restriction applies to every Orchard Action from NU6.3 onward regardless of
/// transaction version (ZIP 229), so a v5 bundle at NU6.3 uses the NU6.3 circuit — the same key
/// as v6 Orchard and Ironwood bundles — not the fixed one.
fn verify_orchard_bundle(
    bundle: Option<::orchard::bundle::Bundle<::orchard::bundle::Authorized, ZatBalance>>,
    sighash: &SigHash,
    network_upgrade: NetworkUpgrade,
    wtx_id: Option<transaction::WtxId>,
) -> AsyncChecks {
    queue_orchard_bundle(
        || primitives::halo2::cached_orchard_v5_verifier_for(network_upgrade),
        bundle,
        sighash,
        wtx_id,
    )
}

/// Verifies a **v6** transaction's Orchard bundle.
///
/// A v6 Orchard bundle commits to the NU6.3 cross-address circuit, so it always verifies under
/// the NU6.3 key ([`primitives::halo2::orchard_v6_verifier`]), independent of the block's
/// network upgrade (v6 transactions only exist from NU6.3 onward). The Ironwood bundle reuses
/// the same verifier.
fn verify_orchard_v6_bundle(
    bundle: Option<::orchard::bundle::Bundle<::orchard::bundle::Authorized, ZatBalance>>,
    sighash: &SigHash,
    wtx_id: Option<transaction::WtxId>,
) -> AsyncChecks {
    queue_orchard_bundle(
        primitives::halo2::cached_orchard_v6_verifier,
        bundle,
        sighash,
        wtx_id,
    )
}

/// Verifies the Orchard or Ironwood bundle of a V7 transaction, with the sighash of each of its
/// signatures.
///
/// Like a V6 bundle, it always verifies under the NU6.3 key, see [`verify_orchard_v6_bundle`].
/// `wtx_id` must identify the transaction that contains the bundle, and the sighashes must be
/// that transaction's own for this bundle, because the verifier's cache only keys on the ID, the
/// binding sighash and the bundle's pool.
fn verify_v7_orchard_bundle(
    bundle: Option<(
        ::orchard::bundle::Bundle<::orchard::bundle::Authorized, ZatBalance>,
        V7Sighashes,
    )>,
    wtx_id: transaction::WtxId,
) -> AsyncChecks {
    let mut async_checks = AsyncChecks::new();

    if let Some((bundle, (action_sighashes, binding_sighash))) = bundle {
        let item = primitives::halo2::Item::new_with_sighashes(
            bundle,
            &action_sighashes,
            binding_sighash,
            Some(wtx_id),
        );

        let verifier = primitives::halo2::cached_orchard_v6_verifier().clone();
        #[cfg(test)]
        let verifier = tests::HALO2_CACHE_VERIFIER
            .try_with(Clone::clone)
            .unwrap_or(verifier);
        async_checks.push(verifier.oneshot(item));
    }

    async_checks
}

/// Queues an Orchard-shaped bundle's single aggregated Halo2 proof against a verifier.
///
/// # Consensus
///
/// > The proof 𝜋 MUST be valid given a primary input (cv, rt^{Orchard}, nf, rk, cm_x,
/// > enableSpends, enableOutputs)
///
/// <https://zips.z.cash/protocol/protocol.pdf#actiondesc>
///
/// Unlike Sapling, Orchard shielded transactions have a single aggregated Halo2 proof per
/// transaction, even with multiple Actions, so it is queued for verification only once instead
/// of once per Action description. The choice of verifying key is the caller's; see
/// [`verify_orchard_bundle`] and [`verify_orchard_v6_bundle`].
///
/// `select_verifier` is only invoked when a bundle is present, so a bundle-less transaction
/// never forces the (lazily initialized) verifier services.
///
/// `wtx_id` must identify the transaction containing `bundle`; the verifier's cache keys on it,
/// together with the sighash and the bundle's value pool, so that a bundle verified from the
/// mempool is not verified again in the block that mines it. Without one the item is verified
/// every time.
fn queue_orchard_bundle(
    select_verifier: impl FnOnce() -> &'static primitives::halo2::CachedVerifierService,
    bundle: Option<::orchard::bundle::Bundle<::orchard::bundle::Authorized, ZatBalance>>,
    sighash: &SigHash,
    wtx_id: Option<transaction::WtxId>,
) -> AsyncChecks {
    let mut async_checks = AsyncChecks::new();

    if let Some(bundle) = bundle {
        let item = match wtx_id {
            Some(wtx_id) => primitives::halo2::Item::new_with_wtx_id(bundle, *sighash, wtx_id),
            None => primitives::halo2::Item::new(bundle, *sighash),
        };

        let verifier = select_verifier().clone();
        #[cfg(test)]
        let verifier = tests::HALO2_CACHE_VERIFIER
            .try_with(Clone::clone)
            .unwrap_or(verifier);
        async_checks.push(verifier.oneshot(item));
    }

    async_checks
}

/// Calculates the miner fee from the transaction's value balance.
fn miner_fee(
    tx: &Transaction,
    spent_utxos: &HashMap<transparent::OutPoint, transparent::Utxo>,
) -> Result<Amount<NonNegative>, TransactionError> {
    match tx.value_balance(spent_utxos) {
        Ok(value_balance) => value_balance
            .remaining_transaction_value()
            .map_err(|_| TransactionError::IncorrectFee),
        Err(_) => Err(TransactionError::IncorrectFee),
    }
}

/// A set of unordered asynchronous checks that should succeed.
///
/// A wrapper around [`FuturesUnordered`] with some auxiliary methods.
struct AsyncChecks(FuturesUnordered<Pin<Box<dyn Future<Output = Result<(), BoxError>> + Send>>>);

impl AsyncChecks {
    /// Create an empty set of unordered asynchronous checks.
    pub fn new() -> Self {
        AsyncChecks(FuturesUnordered::new())
    }

    /// Push a check into the set.
    pub fn push(&mut self, check: impl Future<Output = Result<(), BoxError>> + Send + 'static) {
        self.0.push(check.boxed());
    }

    /// Push a set of checks into the set.
    ///
    /// This method can be daisy-chained.
    pub fn and(mut self, checks: AsyncChecks) -> Self {
        self.0.extend(checks.0);
        self
    }

    /// Wait until all checks in the set finish.
    ///
    /// If any of the checks fail, this method immediately returns the error and cancels all other
    /// checks by dropping them.
    async fn check(mut self) -> Result<(), BoxError> {
        // Wait for all asynchronous checks to complete
        // successfully, or fail verification if they error.
        while let Some(check) = self.0.next().await {
            tracing::trace!(?check, remaining = self.0.len());
            check?;
        }

        Ok(())
    }
}

impl<F> FromIterator<F> for AsyncChecks
where
    F: Future<Output = Result<(), BoxError>> + Send + 'static,
{
    fn from_iter<I>(iterator: I) -> Self
    where
        I: IntoIterator<Item = F>,
    {
        AsyncChecks(iterator.into_iter().map(FutureExt::boxed).collect())
    }
}
