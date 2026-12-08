use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, LazyLock},
};

use futures::{future::BoxFuture, FutureExt};
use tower::{service_fn, util::ServiceFn, Service};
use tracing::Instrument;

use zebra_script::CachedFfiTransaction;

use crate::{
    primitives::{
        cache::{CacheKey, Cached, CachedItem, CACHE_CAPACITY},
        spawn_fifo_and_convert,
    },
    BoxError,
};

#[cfg(test)]
mod tests;

/// Asynchronous script verification.
///
/// The verifier asynchronously requests the UTXO a transaction attempts
/// to use as an input, and verifies the script as soon as it becomes
/// available.  This allows script verification to be performed
/// asynchronously, rather than requiring that the entire chain up to
/// the previous block is ready.
///
/// Successful verifications are remembered in a bounded cache shared by every `Verifier`, so an
/// input already verified with the same transaction, consensus branch and spent outputs, usually
/// when its transaction entered the mempool, is not verified again. Failures are never remembered.
///
/// The asynchronous script verification design is documented in [RFC4].
///
/// [RFC4]: https://zebra.zfnd.org/dev/rfcs/0004-asynchronous-script-verification.html
#[derive(Debug, Clone, Default, Copy, PartialEq, Eq)]
pub struct Verifier;

/// A script verification request.
#[derive(Debug)]
pub struct Request {
    /// A cached transaction, with the previous outputs and sighash context the script verifier
    /// needs.
    pub cached_ffi_transaction: Arc<CachedFfiTransaction>,
    /// The kind of the input that this request verifies.
    pub kind: InputKind,
    /// The index of the input among the inputs of its kind in `cached_ffi_transaction`.
    ///
    /// Coinbase inputs are rejected by the script verifier, because they do not spend a UTXO.
    pub input_index: usize,
}

/// The kind of a transparent input.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InputKind {
    /// A legacy input, which spends a legacy coin.
    Legacy,
    /// A post-quantum (PQ) input of a V7 transaction, which spends a PQ coin.
    Pq,
}

impl CachedItem for Request {
    /// Returns the input index under the digest of everything else the script verification reads.
    ///
    /// The digest of a PQ input's context commits to the input kind, so a PQ input never shares
    /// a key with the legacy input at the same index.
    fn cache_key(&self) -> Option<CacheKey> {
        match self.kind {
            InputKind::Legacy => self.cached_ffi_transaction.context_digest(),
            InputKind::Pq => self.cached_ffi_transaction.pq_context_digest(),
        }
        .map(|context| CacheKey::Transparent {
            context,
            input_index: self.input_index,
        })
    }
}

/// The uncached script verification function.
type VerifyFn = fn(Request) -> BoxFuture<'static, Result<(), BoxError>>;

/// The bounded cache of successful script verifications, shared by every [`Verifier`].
static VERIFIER: LazyLock<Cached<ServiceFn<VerifyFn>>> = LazyLock::new(|| {
    let uncached: VerifyFn = verify;
    Cached::new(service_fn(uncached), CACHE_CAPACITY, "transparent_script")
});

/// Verifies one input's script on the Rayon thread pool.
fn verify(req: Request) -> BoxFuture<'static, Result<(), BoxError>> {
    let Request {
        cached_ffi_transaction,
        kind,
        input_index,
    } = req;

    let span = tracing::trace_span!("script");
    async move {
        // Script verification is CPU-bound so run in Rayon thread
        spawn_fifo_and_convert(move || match kind {
            InputKind::Legacy => cached_ffi_transaction.is_valid(input_index),
            InputKind::Pq => cached_ffi_transaction.is_valid_pq(input_index),
        })
        .await?;
        tracing::trace!(?kind, input_index, "script verification succeeded");

        Ok(())
    }
    .instrument(span)
    .boxed()
}

impl Service<Request> for Verifier {
    type Response = ();
    type Error = BoxError;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Request) -> Self::Future {
        VERIFIER.clone().call(req)
    }
}
