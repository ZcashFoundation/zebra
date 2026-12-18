//! Tracks the response data that the indexer gRPC server still has to send on a connection.
//!
//! hyper only asks a response body for data once the client's HTTP/2 flow-control window has room
//! for some, and h2 keeps that data until it is written to the socket. So while a window is full,
//! the socket has nothing to write, and only the response bodies and their data show that the
//! connection is stalled.
//!
//! hyper doesn't poll a body at all while the window is full, so a body can't tell whether its stream
//! has messages waiting. Streams therefore track their messages from when they are queued, see
//! [`TracksQueue`].
//!
//! The data can also be dropped because its call was cancelled, so only the DATA frames written to
//! the socket show that the client is taking its responses.

use std::{
    pin::Pin,
    sync::{Arc, Mutex},
    task::{ready, Context, Poll},
};

use bytes::Bytes;
use hyper::{
    body::{Body, Frame},
    http::Response,
};
use tokio::time::Instant;

/// The unsent response data of one connection.
#[derive(Debug)]
pub(super) struct UnsentResponses(Mutex<State>);

#[derive(Debug)]
struct State {
    /// The number of [`Unsent`] guards.
    count: usize,
    /// When response data was last written to the socket, or when the first guard was created if that
    /// is later.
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

    /// Records that some response data was written to the socket.
    pub(super) fn record_progress(&self) {
        self.state().last_progress = Instant::now();
    }

    /// Tracks some response data until the returned guard is dropped.
    pub(super) fn track(self: &Arc<Self>) -> Unsent {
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

/// Some response data that hasn't been sent yet. It is dropped once the data is sent, or its call is
/// cancelled, so dropping it isn't progress.
pub(super) struct Unsent(Arc<UnsentResponses>);

impl Drop for Unsent {
    fn drop(&mut self) {
        self.0.state().count -= 1;
    }
}

/// Response data, which h2 drops once it has written all of it to the socket.
struct Chunk {
    data: Bytes,
    _unsent: Unsent,
}

impl AsRef<[u8]> for Chunk {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// A response extension for streams that track their own messages while they are queued.
///
/// Without it, a response counts as unsent until hyper first polls it, which is wrong for a stream
/// that has no messages yet.
#[derive(Clone, Copy, Debug)]
pub(super) struct TracksQueue;

/// A response body that tracks its data in [`UnsentResponses`] until it is sent.
pub(super) struct TrackedBody<B> {
    body: B,
    /// Set until this body is first polled, unless it is empty or [`TracksQueue`]. hyper doesn't poll
    /// it at all while the client's window is full.
    unpolled: Option<Unsent>,
    responses: Arc<UnsentResponses>,
}

impl<B: Body> TrackedBody<B> {
    /// Wraps the body of `response`.
    pub(super) fn wrap(response: Response<B>, responses: Arc<UnsentResponses>) -> Response<Self> {
        let tracks_queue = response.extensions().get::<TracksQueue>().is_some();
        response.map(|body| Self {
            unpolled: (!tracks_queue && !body.is_end_stream()).then(|| responses.track()),
            body,
            responses,
        })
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
        // The client has room for data. If there is none, the server is the one waiting. Messages that
        // are queued after this have their own guards.
        this.unpolled = None;
        let frame = ready!(Pin::new(&mut this.body).poll_frame(cx));
        Poll::Ready(frame.map(|result| {
            result.map(|frame| {
                frame.map_data(|data| {
                    Bytes::from_owner(Chunk {
                        data,
                        _unsent: this.responses.track(),
                    })
                })
            })
        }))
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }
}

/// The length of an HTTP/2 frame header.
const FRAME_HEADER_LEN: usize = 9;

/// The type of an HTTP/2 DATA frame.
const DATA_FRAME: u8 = 0;

/// Follows the HTTP/2 frames that the server writes to a connection, to find the response data.
#[derive(Debug, Default)]
pub(super) struct WrittenFrames {
    /// The header of the current frame, of which `header_len` bytes have been written.
    header: [u8; FRAME_HEADER_LEN],
    header_len: usize,
    /// The number of bytes of the current frame's payload that haven't been written.
    payload_left: usize,
}

impl WrittenFrames {
    /// Follows the next `written` bytes. Returns whether they contain any response data, which
    /// excludes empty DATA frames.
    pub(super) fn advance(&mut self, mut written: &[u8]) -> bool {
        let mut has_data = false;
        while !written.is_empty() {
            if self.payload_left > 0 {
                let len = self.payload_left.min(written.len());
                has_data |= self.header[3] == DATA_FRAME;
                self.payload_left -= len;
                written = &written[len..];
                continue;
            }

            let len = (FRAME_HEADER_LEN - self.header_len).min(written.len());
            self.header[self.header_len..][..len].copy_from_slice(&written[..len]);
            self.header_len += len;
            written = &written[len..];
            if self.header_len == FRAME_HEADER_LEN {
                let [high, middle, low, ..] = self.header.map(usize::from);
                self.payload_left = (high << 16) | (middle << 8) | low;
                self.header_len = 0;
            }
        }
        has_data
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

    fn track<B: Body>(body: B, responses: &Arc<UnsentResponses>) -> TrackedBody<B> {
        TrackedBody::wrap(Response::new(body), responses.clone()).into_body()
    }

    #[tokio::test(start_paused = true)]
    async fn data_is_unsent_until_it_is_dropped() {
        let responses = UnsentResponses::new();
        assert_eq!(responses.stalled_since(), None);

        advance(Duration::from_secs(1)).await;
        let created = Instant::now();
        let data = [Bytes::from_static(b"first"), Bytes::from_static(b"second")];
        let mut tracked = track(body(data.clone()), &responses);
        assert_eq!(responses.stalled_since(), Some(created), "not polled yet");

        let mut next = || {
            tracked.frame().now_or_never().map(|frame| {
                let frame = frame.expect("not ended").expect("infallible");
                frame.into_data().expect("only has data")
            })
        };
        let first = next().expect("has data");
        let second = next().expect("has more data");
        assert_eq!([&first, &second], [&data[0], &data[1]]);
        assert!(next().is_none(), "waits for more data");

        // h2 can still hold data after hyper has finished with its body.
        drop(tracked);
        advance(Duration::from_secs(1)).await;
        responses.record_progress();
        let progress = Instant::now();
        advance(Duration::from_secs(1)).await;

        // Cancelled calls drop their data too.
        drop(first);
        assert_eq!(responses.stalled_since(), Some(progress), "not progress");
        drop(second);
        assert_eq!(responses.stalled_since(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_that_waits_for_data_has_nothing_unsent() {
        let responses = UnsentResponses::new();
        let mut tracked = track(body([]), &responses);
        assert!(tracked.frame().now_or_never().is_none());
        assert_eq!(responses.stalled_since(), None);
    }

    #[tokio::test]
    async fn a_stream_that_tracks_its_queue_has_nothing_unsent_until_it_has_data() {
        let responses = UnsentResponses::new();
        let mut response = Response::new(body([Bytes::from_static(b"data")]));
        response.extensions_mut().insert(TracksQueue);
        let mut tracked = TrackedBody::wrap(response, responses.clone()).into_body();
        assert_eq!(responses.stalled_since(), None, "not polled yet");

        let _data = tracked.frame().now_or_never().expect("has data");
        assert!(responses.stalled_since().is_some());
    }

    #[tokio::test]
    async fn a_response_without_a_body_has_nothing_unsent() {
        let responses = UnsentResponses::new();
        let _tracked = track(tonic::body::Body::empty(), &responses);
        assert_eq!(responses.stalled_since(), None);
    }

    #[test]
    fn only_the_payload_of_data_frames_is_response_data() {
        fn frame(kind: u8, len: u16) -> Vec<u8> {
            let [high, low] = len.to_be_bytes();
            let mut frame = vec![0, high, low, kind, 0, 0, 0, 0, 1];
            // Zeros would look like more DATA frame headers if a payload was misread.
            frame.resize(FRAME_HEADER_LEN + usize::from(len), 0);
            frame
        }
        const HEADERS: u8 = 1;
        const PING: u8 = 6;

        let frames = [
            (frame(HEADERS, 300), false),
            (frame(DATA_FRAME, 0), false),
            (frame(PING, 8), false),
            (frame(DATA_FRAME, 700), true),
            (frame(PING, 8), false),
        ];
        // Writes can end anywhere in a frame.
        for write_len in [1, 2, 9, 10, 100, 1000] {
            let mut written = WrittenFrames::default();
            for (frame, is_data) in &frames {
                let (header, payload) = frame.split_at(FRAME_HEADER_LEN);
                for bytes in header.chunks(write_len) {
                    assert!(!written.advance(bytes), "a header isn't data");
                }
                for bytes in payload.chunks(write_len) {
                    assert_eq!(written.advance(bytes), *is_data);
                }
            }
            // Writes can also contain several frames.
            assert!(written.advance(&frames.clone().map(|(frame, _)| frame).concat()));
        }
    }
}
