//! Tracks the response data that the indexer gRPC server still has to send on a connection.
//!
//! hyper only asks a response body for data once the client's HTTP/2 flow-control window has room
//! for some, and h2 keeps that data until it is written to the socket. So while a window is full,
//! the socket has nothing to write, and only the response bodies and their data show that the
//! connection is stalled.

use std::{
    pin::Pin,
    sync::{Arc, Mutex},
    task::{ready, Context, Poll},
};

use bytes::Bytes;
use hyper::body::{Body, Frame};
use tokio::time::Instant;

/// The most response data tracked as one piece: HTTP/2's default maximum frame size.
///
/// Sending a whole piece counts as progress, so smaller pieces let slower clients keep their
/// connections.
const CHUNK_SIZE: usize = 16 * 1024;

/// The unsent response data of one connection.
#[derive(Debug)]
pub(super) struct UnsentResponses(Mutex<State>);

#[derive(Debug)]
struct State {
    /// The number of [`Unsent`] guards.
    count: usize,
    /// When a guard was last dropped, or when the first one was created if that is later.
    last_progress: Instant,
}

impl UnsentResponses {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(State {
            count: 0,
            last_progress: Instant::now(),
        })))
    }

    /// Returns when the server last made progress on sending its response data, or `None` if it has
    /// nothing to send.
    pub(super) fn stalled_since(&self) -> Option<Instant> {
        let state = self.state();
        (state.count > 0).then_some(state.last_progress)
    }

    fn track(self: &Arc<Self>) -> Unsent {
        let mut state = self.state();
        if state.count == 0 {
            state.last_progress = Instant::now();
        }
        state.count += 1;
        Unsent(self.clone())
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .expect("the lock is never poisoned because its holders don't panic")
    }
}

/// Some response data that hasn't been sent yet. Dropping it records progress.
struct Unsent(Arc<UnsentResponses>);

impl Drop for Unsent {
    fn drop(&mut self) {
        let mut state = self.0.state();
        state.count -= 1;
        state.last_progress = Instant::now();
    }
}

/// A piece of response data, which h2 drops once it has written all of it to the socket.
struct Chunk {
    data: Bytes,
    _unsent: Unsent,
}

impl AsRef<[u8]> for Chunk {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// A response body that tracks its data in [`UnsentResponses`] until it is sent.
pub(super) struct TrackedBody<B> {
    body: B,
    /// Data from `body` that hyper hasn't asked for yet.
    rest: Bytes,
    /// Set while this body has data that hyper hasn't asked for. A new body might have some,
    /// because hyper doesn't poll it at all while the client's window is full.
    unsent: Option<Unsent>,
    responses: Arc<UnsentResponses>,
}

impl<B> TrackedBody<B> {
    pub(super) fn new(body: B, responses: Arc<UnsentResponses>) -> Self {
        Self {
            body,
            rest: Bytes::new(),
            unsent: Some(responses.track()),
            responses,
        }
    }
}

impl<B: Body<Data = Bytes> + Unpin> Body for TrackedBody<B> {
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, B::Error>>> {
        let this = self.get_mut();
        if this.rest.is_empty() {
            // The client has room for more data. If there is none, the server is the one waiting.
            this.unsent = None;
            match ready!(Pin::new(&mut this.body).poll_frame(cx)) {
                Some(Ok(frame)) => match frame.into_data() {
                    Ok(data) => this.rest = data,
                    Err(frame) => return Poll::Ready(Some(Ok(frame))),
                },
                end => return Poll::Ready(end),
            }
        }

        let chunk = Chunk {
            data: this.rest.split_to(CHUNK_SIZE.min(this.rest.len())),
            _unsent: this.responses.track(),
        };
        if this.rest.is_empty() {
            this.unsent = None;
        } else if this.unsent.is_none() {
            this.unsent = Some(this.responses.track());
        }
        Poll::Ready(Some(Ok(Frame::data(Bytes::from_owner(chunk)))))
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_empty() && self.body.is_end_stream()
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, convert::Infallible, time::Duration};

    use futures::FutureExt as _;
    use http_body_util::{BodyExt as _, StreamBody};
    use tokio::time::advance;

    use super::*;

    /// A body with `frames`, which then waits forever.
    fn body(
        frames: impl Into<VecDeque<Bytes>>,
    ) -> impl Body<Data = Bytes, Error = Infallible> + Unpin {
        let mut frames = frames.into();
        StreamBody::new(futures::stream::poll_fn(move |_| {
            match frames.pop_front() {
                Some(data) => Poll::Ready(Some(Ok(Frame::data(data)))),
                None => Poll::Pending,
            }
        }))
    }

    #[tokio::test(start_paused = true)]
    async fn data_is_unsent_until_it_is_dropped() {
        let responses = UnsentResponses::new();
        assert_eq!(responses.stalled_since(), None);

        advance(Duration::from_secs(1)).await;
        let created = Instant::now();
        let data: Bytes = (0..=CHUNK_SIZE).map(|i| i.to_le_bytes()[0]).collect();
        let mut tracked = TrackedBody::new(body([data.clone()]), responses.clone());
        assert_eq!(responses.stalled_since(), Some(created), "not polled yet");

        advance(Duration::from_secs(1)).await;
        let mut next = || {
            tracked.frame().now_or_never().map(|frame| {
                let frame = frame.expect("not ended").expect("infallible");
                frame.into_data().expect("only has data")
            })
        };
        let first = next().expect("has data");
        let second = next().expect("has more data");
        assert_eq!([&first[..], &second[..]].concat(), data);
        assert_eq!(first.len(), CHUNK_SIZE);
        assert!(next().is_none(), "waits for more data");

        // h2 can still hold data after hyper has finished with its body.
        drop(tracked);
        advance(Duration::from_secs(1)).await;
        let stalled_since = responses.stalled_since().expect("has two chunks");
        assert!(stalled_since < Instant::now());

        drop(first);
        assert_eq!(responses.stalled_since(), Some(Instant::now()), "progress");
        drop(second);
        assert_eq!(responses.stalled_since(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_waits_for_data_has_nothing_unsent() {
        let responses = UnsentResponses::new();
        let mut tracked = TrackedBody::new(body([]), responses.clone());
        assert!(tracked.frame().now_or_never().is_none());
        assert_eq!(responses.stalled_since(), None);
    }
}
