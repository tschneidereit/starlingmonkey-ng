// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Async HTTP transport.
//!
//! `send` returns once the response status and headers are available. The body
//! is an [`IncomingBody`] read lazily from the host: reqwest natively, and the
//! `wasi:http` incoming body stream on wasm. Callers either drain it with
//! [`IncomingBody::read_all`] or read it piece by piece with
//! [`IncomingBody::read_into`]. Natively, `IncomingBody::next_chunk` also returns
//! each chunk as it was received.
//!
//! This module holds the platform-agnostic parts. The backends are `http_native`, `http_p2` and
//! `http_p3`, and the two wasm backends share `http_wasm`. Their platform-specific items are
//! re-exported here.
//!
//! On wasm, `HostRequest`, `HostResponse` and `HostErrorCode` are the `wasi:http` types of the
//! runtime's HTTP handler export.

#[cfg(not(target_arch = "wasm32"))]
pub use crate::http_native::{incoming_body_channel, send, IncomingBody, IncomingBodySender};
#[cfg(target_env = "p2")]
pub use crate::http_p2::{
    build_outgoing_response, read_incoming_request, send, HostErrorCode, HostRequest, HostResponse,
    IncomingBody, HOST_HTTP_HANDLER, HOST_HTTP_TYPES, HOST_REQUEST_RESOURCE,
    HOST_RESPONSE_RESOURCE,
};
#[cfg(target_env = "p3")]
pub use crate::http_p3::{
    build_outgoing_response, read_incoming_request, send, HostErrorCode, HostRequest, HostResponse,
    IncomingBody, HOST_HTTP_HANDLER, HOST_HTTP_TYPES, HOST_REQUEST_RESOURCE,
    HOST_RESPONSE_RESOURCE,
};
#[cfg(target_arch = "wasm32")]
pub use crate::http_wasm::{AbandonBody, BodyDone, BodySendOutcome};

/// An outgoing HTTP request.
pub struct Request {
    /// The HTTP method (e.g. `GET`, `POST`).
    pub method: String,
    /// The absolute request URL.
    pub url: String,
    /// Header (name, value) pairs, in order. Values are `ByteString`s, which are
    /// [`isomorphic_encode`]d when sent.
    pub headers: Vec<(String, String)>,
    /// The request body.
    pub body: OutgoingBody,
    /// What happens to a header the host refuses.
    pub refused_headers: RefusedHeaders,
}

/// What [`send`] does with a request header the host refuses. Only wasm hosts refuse headers.
#[derive(Clone, Copy, Default, PartialEq)]
pub enum RefusedHeaders {
    /// Fail with an error that names the header.
    #[default]
    Fail,
    /// Send the request without the header.
    Omit,
}

/// A body chunk a [`Remaining`] budget can trim.
pub trait BodyChunk {
    /// The chunk's length in bytes.
    fn byte_len(&self) -> usize;
    /// Shorten the chunk to its first `len` bytes.
    fn truncate_to(&mut self, len: usize);
}

impl BodyChunk for bytes::Bytes {
    fn byte_len(&self) -> usize {
        self.len()
    }

    fn truncate_to(&mut self, len: usize) {
        self.truncate(len);
    }
}

impl BodyChunk for Vec<u8> {
    fn byte_len(&self) -> usize {
        self.len()
    }

    fn truncate_to(&mut self, len: usize) {
        self.truncate(len);
    }
}

/// The content a length-framed body may still send, held by whichever transport writes that body.
/// A response is framed by the `Content-Length` it declares, so content past that never goes on
/// the wire, and content short of it leaves the message unfinished.
///
/// `None` if no length was declared.
pub struct Remaining(Option<u64>);

impl Remaining {
    pub fn new(declared_length: Option<u64>) -> Self {
        Remaining(declared_length)
    }

    /// Trim `chunk` so that it doesn't cause the total body length to exceed the declared length.
    /// `None` once no bytes can be sent anymore at all.
    pub fn take<T: BodyChunk>(&mut self, mut chunk: T) -> Option<T> {
        let Some(remaining) = self.0.as_mut() else {
            return Some(chunk);
        };
        if *remaining == 0 {
            return None;
        }
        let taken = chunk
            .byte_len()
            .min(usize::try_from(*remaining).unwrap_or(usize::MAX));
        *remaining -= taken as u64;
        chunk.truncate_to(taken);
        Some(chunk)
    }

    /// Whether a length was declared.
    pub fn is_limited(&self) -> bool {
        self.0.is_some()
    }

    /// Whether the body sent so far is shorter than the declared length.
    pub fn is_unfilled(&self) -> bool {
        self.0.is_some_and(|remaining| remaining > 0)
    }
}

/// Trailer (name, value) pairs, in order, with values as in [`Request::headers`].
pub type Trailers = Vec<(String, String)>;

/// The trailers of a channel-backed body, which its write end sets at most once.
pub(crate) type SharedTrailers = std::sync::Arc<std::sync::OnceLock<Trailers>>;

/// The transport's end of a streamed outgoing body: the receiving half of [`body_channel`].
pub struct OutgoingBodyReceiver {
    chunks: futures_channel::mpsc::Receiver<Result<Vec<u8>, Error>>,
    trailers: SharedTrailers,
}

impl OutgoingBodyReceiver {
    /// The next queued chunk, or `Err` if none is queued or the body ended.
    fn try_recv(&mut self) -> Result<Result<Vec<u8>, Error>, futures_channel::mpsc::TryRecvError> {
        self.chunks.try_recv()
    }

    /// The body's trailers. They are known once the body ended.
    pub fn trailers(&self) -> Trailers {
        self.trailers.get().cloned().unwrap_or_default()
    }
}

impl futures_lite::Stream for OutgoingBodyReceiver {
    type Item = Result<Vec<u8>, Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        std::pin::Pin::new(&mut self.chunks).poll_next(cx)
    }
}

/// An outgoing request body: an in-memory byte sequence, a stream of chunks fed
/// from elsewhere (such as a JS `ReadableStream` pumped through a channel), or
/// a host response body handed straight through.
pub enum OutgoingBody {
    /// A complete byte sequence, empty for no body.
    Bytes(bytes::Bytes),
    /// Chunks delivered on a bounded channel. A final `Err` aborts the body, and
    /// closing the channel ends it. Created via [`body_channel`].
    Stream(OutgoingBodyReceiver),
    /// A host body sent unchanged, for an incoming body used directly as an outgoing one or
    /// piped through an identity `TransformStream`.
    Host(IncomingBody),
    /// No body to send, because none is left or none was ever produced: a stream
    /// body consumed by a previous send (a redirect cannot replay it), or one
    /// deliberately not produced because nobody would read it.
    Consumed,
}

/// How many chunks a body channel holds before the producer waits.
pub(crate) const BODY_CHANNEL_CAPACITY: usize = 8;

/// The size up to which [`coalesce_queued_chunks`] appends queued chunks.
const COALESCE_LIMIT: usize = 64 * 1024;

/// Append chunks already queued in `receiver` to `chunk` without waiting, so the transport can write
/// them in one call.
///
/// Appending stops at the first of:
/// - `chunk` reaching 64 KiB. The last appended chunk can take it past that.
/// - an empty queue or a closed channel. The caller's next read from `receiver` reports the close.
/// - a queued `Err`, which is returned. The body failed after the bytes now in `chunk`.
pub fn coalesce_queued_chunks(
    receiver: &mut OutgoingBodyReceiver,
    chunk: &mut Vec<u8>,
) -> Option<Error> {
    while chunk.len() < COALESCE_LIMIT {
        let next = match receiver.try_recv() {
            Ok(Ok(next)) => next,
            Ok(Err(error)) => return Some(error),
            Err(_) => break,
        };
        let len = chunk.len() + next.len();
        if len > chunk.capacity() {
            // Reserve up to the limit on the first reallocation, so later appends within the limit
            // don't copy `chunk` again.
            chunk.reserve_exact(len.max(COALESCE_LIMIT) - chunk.len());
        }
        chunk.extend_from_slice(&next);
    }
    None
}

/// Wait for channel capacity, then enqueue `item`. Returns `false` if the receiver was dropped.
pub(crate) async fn send_on<T>(sender: &mut futures_channel::mpsc::Sender<T>, item: T) -> bool {
    if futures_lite::future::poll_fn(|cx| sender.poll_ready(cx))
        .await
        .is_err()
    {
        return false;
    }
    sender.start_send(item).is_ok()
}

/// The write end of a streaming [`OutgoingBody`]: a producer (e.g. a JS
/// `ReadableStream`) sends body chunks here. The send awaits channel
/// capacity, so it paces the producer to the peer (backpressure). Dropping it
/// ends the body.
pub struct BodySender {
    chunks: futures_channel::mpsc::Sender<Result<Vec<u8>, Error>>,
    trailers: SharedTrailers,
}

/// Aborts a streaming [`OutgoingBody`] whose [`BodySender`] is waiting for capacity. The body
/// doesn't end while this exists.
pub struct BodyAborter(futures_channel::mpsc::Sender<Result<Vec<u8>, Error>>);

impl BodyAborter {
    /// Abort the body with an error, after the chunks already queued.
    pub fn abort(mut self, message: String) {
        // A new sender can queue one item even if the channel is full, so this only fails if the
        // receiver was dropped.
        let _ = self.0.try_send(Err(Error::new(message)));
    }
}

impl BodySender {
    /// Append a body chunk, awaiting channel capacity. Returns `false` if the
    /// receiver was dropped.
    pub async fn send_chunk(&mut self, chunk: Vec<u8>) -> bool {
        send_on(&mut self.chunks, Ok(chunk)).await
    }

    /// Append a body chunk if the channel has capacity for it right away. Returns the chunk if it
    /// has no capacity, or if the receiver was dropped.
    pub fn try_send_chunk(&mut self, chunk: Vec<u8>) -> Result<(), Vec<u8>> {
        self.chunks
            .try_send(Ok(chunk))
            .map_err(|error| error.into_inner().expect("the chunk sent above is `Ok`"))
    }

    /// Abort the body with an error (so the send fails), awaiting capacity.
    pub async fn send_error(&mut self, message: String) -> bool {
        send_on(&mut self.chunks, Err(Error::new(message))).await
    }

    /// Wait until the channel has capacity for a chunk. Returns `false` if the receiver was
    /// dropped.
    pub async fn ready(&mut self) -> bool {
        futures_lite::future::poll_fn(|cx| self.chunks.poll_ready(cx))
            .await
            .is_ok()
    }

    /// Whether [`try_send_chunk`](Self::try_send_chunk) doesn't return the chunk for lack of
    /// capacity. Also true if the receiver was dropped.
    pub fn has_room(&mut self) -> bool {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        self.chunks.poll_ready(&mut context).is_ready()
    }

    /// Whether the receiver was dropped.
    pub fn is_closed(&self) -> bool {
        self.chunks.is_closed()
    }

    /// Abort the body with an error, after the chunks already queued, without waiting for
    /// capacity.
    pub fn fail(self, message: String) {
        self.aborter().abort(message);
    }

    /// A handle that aborts the body.
    pub fn aborter(&self) -> BodyAborter {
        BodyAborter(self.chunks.clone())
    }

    /// Set the trailers sent after the body. Later calls have no effect.
    pub fn set_trailers(&self, trailers: Trailers) {
        let _ = self.trailers.set(trailers);
    }
}

/// Create a streaming request body and its write end. Send chunks through the
/// [`BodySender`] (which applies backpressure); drop it to end the body.
pub fn body_channel() -> (BodySender, OutgoingBody) {
    channel(BODY_CHANNEL_CAPACITY)
}

/// A streaming body whose channel has room for `capacity` chunks, and its write end.
fn channel(capacity: usize) -> (BodySender, OutgoingBody) {
    let (sender, receiver) = futures_channel::mpsc::channel(capacity);
    let trailers = SharedTrailers::default();
    (
        BodySender {
            chunks: sender,
            trailers: trailers.clone(),
        },
        OutgoingBody::Stream(OutgoingBodyReceiver {
            chunks: receiver,
            trailers,
        }),
    )
}

/// A body that fails as soon as the transport reads it, for a caller that is committed to
/// sending but cannot produce the bytes. An empty body instead would make the truncated request
/// look successful.
pub fn failed_body(message: String) -> OutgoingBody {
    let (sender, body) = channel(1);
    sender.fail(message);
    body
}

/// The standard reason phrase of `status`, or the empty string if it has none.
pub(crate) fn standard_reason(status: u16) -> String {
    let status = http::StatusCode::from_u16(status).ok();
    let reason = status.and_then(|status| status.canonical_reason());
    reason.unwrap_or_default().to_string()
}

/// An HTTP response: status and headers, and [`IncomingBody`] stream.
pub struct Response {
    /// The HTTP status code.
    pub status: u16,
    /// The reason phrase of the status line, with its wire bytes [`isomorphic_decode`]d. Empty for a
    /// response of HTTP/2 or later, which have none. `wasi:http` has no field for it, so on wasm it
    /// is the standard phrase of the status.
    pub reason: String,
    /// Response header (name, value) pairs, in order.
    ///
    /// The wire bytes [`isomorphic_decode`]d, so every code unit is ≤ 0xFF and
    /// stands for exactly one byte received.
    pub headers: Vec<(String, String)>,
    /// The response body stream.
    pub body: IncomingBody,
}

/// Whether a status is framed by the status alone: no `Content-Length`, no `Transfer-Encoding`, no
/// body (RFC 9110 §8.6, RFC 9112 §6.2). On a `304` a `Content-Length: 0` would contradict the
/// length of the response being revalidated.
pub fn status_forbids_content(status: u16) -> bool {
    matches!(status, 100..=199 | 204 | 304)
}

/// <https://infra.spec.whatwg.org/#isomorphic-encode>
///
/// Encode a header value to its wire bytes: one byte per code unit, not UTF-8.
///
/// A code unit above 0xFF cannot occur in a `ByteString` and is replaced by `?`
/// rather than truncated into an unrelated byte.
pub fn isomorphic_encode(value: &str) -> Vec<u8> {
    value
        .chars()
        .map(|c| u8::try_from(c as u32).unwrap_or(b'?'))
        .collect()
}

/// <https://infra.spec.whatwg.org/#isomorphic-decode>
///
/// Decode wire bytes to a header value: one code unit per byte. The inverse of
/// [`isomorphic_encode`].
pub fn isomorphic_decode(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| char::from(b)).collect()
}

/// A transport error (DNS, connection, TLS, protocol, …).
#[derive(Debug, Clone)]
pub struct Error {
    pub message: String,
    /// The cause, if the transport reported one that has a Node.js error code.
    pub cause: Option<Cause>,
}

/// The cause of a transport error.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cause {
    /// The operation that failed.
    pub operation: Operation,
    /// The Node.js error code: a POSIX error name such as `ECONNREFUSED`, `ENOTFOUND` or
    /// `EAI_AGAIN` for a failed lookup, or the code of a TLS or HTTP parser error.
    pub code: &'static str,
}

/// The operation of a request that failed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Operation {
    /// Looking up the host name.
    Lookup,
    /// Connecting to the server.
    Connect,
    /// The TLS handshake.
    Handshake,
    /// Sending the request or receiving the response.
    Transfer,
}

impl Error {
    /// An error without a known cause.
    pub fn new(message: impl Into<String>) -> Self {
        Error {
            message: message.into(),
            cause: None,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// A read-only, refcounted byte sequence from a body.
pub type BodyBytes = bytes::Bytes;
