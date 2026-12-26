// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The HTTP/2 protocol of one connection, without I/O.
//! See <https://www.rfc-editor.org/rfc/rfc9113>.
//!
//! An [`Engine`] gets the bytes a connection receives with [`Engine::feed`], and
//! [`Engine::receive`] returns what they contain, one [`Event`] at a time. The methods named after
//! frames queue frames. [`Engine::send`] serializes them into the bytes that
//! [`Engine::take_output`] returns, and returns events too, one at a time. Between two events, a
//! caller can call any method.
//!
//! The behavior is that of nghttp2 with the options and callbacks of Node.js's
//! `src/node_http2.cc`: the same checks, limits, error codes and order of frames. Unlike in
//! nghttp2, streams with data to send take turns after each `DATA` frame.
//!
//! What a peer can make this hold or compute is limited: a frame by `SETTINGS_MAX_FRAME_SIZE`, a
//! header block by [`MAX_CONTINUATIONS`], its headers by [`Config::max_header_pairs`] and
//! `SETTINGS_MAX_HEADER_LIST_SIZE`, the streams by `SETTINGS_MAX_CONCURRENT_STREAMS` and
//! [`Config::max_session_memory`], the received data by the flow-control windows, the
//! acknowledgements waiting to be sent by [`MAX_QUEUED_ACKS`], and the streams it resets and the
//! frames that have no use by a [`RateLimit`] each.

mod receive;
mod send;

use std::collections::{BTreeMap, VecDeque};

use bytes::Bytes;

use super::hpack::{Decoder, Encoder, DEFAULT_TABLE_SIZE};
use super::messaging::{BlockKind, Message, Verdict};

/// The size of a frame header.
const FRAME_HEADER: usize = 9;

/// The bytes a client sends first.
const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// The largest payload of the frames sent, which every peer accepts.
const MAX_PAYLOAD: usize = 16384;

/// The largest `SETTINGS_MAX_FRAME_SIZE`.
const MAX_FRAME_SIZE_LIMIT: usize = (1 << 24) - 1;

/// The largest size of a flow-control window.
const MAX_WINDOW: i64 = (1 << 31) - 1;

/// The largest stream ID.
const MAX_STREAM_ID: u32 = (1 << 31) - 1;

/// The number of `CONTINUATION` frames a header block can have.
const MAX_CONTINUATIONS: usize = 8;

/// The largest payload of an `ALTSVC` or `ORIGIN` frame, without the lengths in it.
pub const MAX_ALTSVC: usize = MAX_PAYLOAD - 2;

/// The number of acknowledgements of `PING` and `SETTINGS` frames that can wait to be sent.
const MAX_QUEUED_ACKS: usize = 1000;

/// The estimated memory of a stream, which counts toward [`Config::max_session_memory`].
const STREAM_MEMORY: usize = 1024;

/// The memory of a header beyond its name and value, as `SETTINGS_MAX_HEADER_LIST_SIZE` counts it.
const HEADER_OVERHEAD: usize = 32;

mod frame_type {
    pub(super) const DATA: u8 = 0;
    pub(super) const HEADERS: u8 = 1;
    pub(super) const PRIORITY: u8 = 2;
    pub(super) const RST_STREAM: u8 = 3;
    pub(super) const SETTINGS: u8 = 4;
    pub(super) const PUSH_PROMISE: u8 = 5;
    pub(super) const PING: u8 = 6;
    pub(super) const GOAWAY: u8 = 7;
    pub(super) const WINDOW_UPDATE: u8 = 8;
    pub(super) const CONTINUATION: u8 = 9;
    pub(super) const ALTSVC: u8 = 10;
    pub(super) const ORIGIN: u8 = 12;
}

/// The flags of frames.
pub mod flag {
    pub const END_STREAM: u8 = 0x1;
    pub(super) const ACK: u8 = 0x1;
    pub(super) const END_HEADERS: u8 = 0x4;
    pub(super) const PADDED: u8 = 0x8;
    pub(super) const PRIORITY: u8 = 0x20;
}

/// The error codes of HTTP/2.
pub mod code {
    pub const NO_ERROR: u32 = 0;
    pub const PROTOCOL_ERROR: u32 = 1;
    pub const INTERNAL_ERROR: u32 = 2;
    pub const FLOW_CONTROL_ERROR: u32 = 3;
    pub const STREAM_CLOSED: u32 = 5;
    pub const FRAME_SIZE_ERROR: u32 = 6;
    pub const REFUSED_STREAM: u32 = 7;
    pub const CANCEL: u32 = 8;
    pub const COMPRESSION_ERROR: u32 = 9;
    pub const ENHANCE_YOUR_CALM: u32 = 11;
}

/// The error codes of nghttp2, which Node.js's errors have as `errno`.
pub mod nghttp2 {
    pub const INVALID_ARGUMENT: i32 = -501;
    pub const PROTO: i32 = -505;
    pub const STREAM_ID_NOT_AVAILABLE: i32 = -509;
    pub const STREAM_CLOSED: i32 = -510;
    pub const FRAME_SIZE_ERROR: i32 = -522;
    pub const HEADER_COMP: i32 = -523;
    pub const FLOW_CONTROL: i32 = -524;
    pub const DATA_EXIST: i32 = -529;
    pub const HTTP_HEADER: i32 = -531;
    pub const HTTP_MESSAGING: i32 = -532;
    pub const REFUSED_STREAM: i32 = -533;
    pub const NOMEM: i32 = -901;
    pub const CALLBACK_FAILURE: i32 = -902;
    pub const BAD_CLIENT_MAGIC: i32 = -903;
    pub const FLOODED: i32 = -904;
    pub const TOO_MANY_CONTINUATIONS: i32 = -906;

    /// The message of the error `code`.
    pub fn message(code: i32) -> &'static str {
        match code {
            0 => "Success",
            -501 => "Invalid argument",
            -502 => "Out of buffer space",
            -503 => "Unsupported SPDY version",
            -504 => "Operation would block",
            -505 => "Protocol error",
            -506 => "Invalid frame octets",
            -507 => "EOF",
            -508 => "Data transfer deferred",
            -509 => "No more Stream ID available",
            -510 => "Stream was already closed or invalid",
            -511 => "Stream is closing",
            -512 => "The transmission is not allowed for this stream",
            -513 => "Stream ID is invalid",
            -514 => "Invalid stream state",
            -515 => "Another DATA frame has already been deferred",
            -516 => "request HEADERS is not allowed",
            -517 => "GOAWAY has already been sent",
            -518 => "Invalid header block",
            -519 => "Invalid state",
            -521 => "The user callback function failed due to the temporal error",
            -522 => "The length of the frame is invalid",
            -523 => "Header compression/decompression error",
            -524 => "Flow control error",
            -525 => "Insufficient buffer size given to function",
            -526 => "Callback was paused by the application",
            -527 => "Too many inflight SETTINGS",
            -528 => "Server push is disabled by peer",
            -529 => "DATA or HEADERS frame has already been submitted for the stream",
            -530 => "The current session is closing",
            -531 => "Invalid HTTP header field was received",
            -532 => "Violation in HTTP messaging rule",
            -533 => "Stream was refused",
            -534 => "Internal error",
            -535 => "Cancel",
            -536 => {
                "When a local endpoint expects to receive SETTINGS frame, it receives an other type \
                 of frame"
            }
            -901 => "Out of memory",
            -902 => "The user callback function failed",
            -903 => "Received bad client magic byte string",
            -904 => {
                "Flooding was detected in this HTTP/2 session, and it must be closed"
            }
            -905 => "SETTINGS frame contained more than the maximum allowed entries",
            -906 => "Too many CONTINUATION frames following a HEADER frame",
            _ => "Unknown error code",
        }
    }
}

/// How much padding the `HEADERS`, `PUSH_PROMISE` and `DATA` frames sent get.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Padding {
    #[default]
    None,
    /// Padding that makes the size of the frame a multiple of 8 bytes.
    Aligned,
    /// The most padding a frame can have.
    Max,
}

/// The options of an [`Engine`]. The defaults are those of Node.js.
#[derive(Clone, Debug)]
pub struct Config {
    pub server: bool,
    /// The size limit of the dynamic table that compresses the headers sent.
    pub max_deflate_table: usize,
    /// The number of pushed streams a client accepts before their responses start.
    pub max_reserved_streams: usize,
    /// The size limit of a header block sent.
    pub max_send_header_block: usize,
    /// The number of streams to open before the peer's settings arrive.
    pub peer_max_concurrent_streams: u32,
    /// Whether header values that start or end with a space or tab are dropped.
    pub strict_whitespace: bool,
    pub padding: Padding,
    /// The number of headers a header block received can have.
    pub max_header_pairs: usize,
    /// The number of entries a `SETTINGS` frame received can have.
    pub max_settings: usize,
    /// The number of streams the peer can reset at once, and per second after that.
    pub stream_resets: (u64, u64),
    /// The memory the session can use before new streams are rejected.
    pub max_session_memory: usize,
    /// The number of invalid frames after which the session fails.
    pub max_invalid_frames: u32,
    /// The number of rejected streams in a row after which the session fails.
    pub max_rejected_streams: u32,
    /// The IDs of the settings unknown to this module that the remote settings include.
    pub remote_custom_settings: Vec<u16>,
}

impl Config {
    pub fn new(server: bool) -> Self {
        Config {
            server,
            max_deflate_table: DEFAULT_TABLE_SIZE,
            max_reserved_streams: 200,
            max_send_header_block: 65536,
            peer_max_concurrent_streams: 100,
            strict_whitespace: true,
            padding: Padding::None,
            max_header_pairs: 128,
            max_settings: 32,
            stream_resets: (1000, 33),
            max_session_memory: 10_000_000,
            max_invalid_frames: 1000,
            max_rejected_streams: 100,
            remote_custom_settings: Vec::new(),
        }
    }
}

/// The IDs of the settings.
pub mod setting {
    pub const HEADER_TABLE_SIZE: u16 = 1;
    pub const ENABLE_PUSH: u16 = 2;
    pub const MAX_CONCURRENT_STREAMS: u16 = 3;
    pub const INITIAL_WINDOW_SIZE: u16 = 4;
    pub const MAX_FRAME_SIZE: u16 = 5;
    pub const MAX_HEADER_LIST_SIZE: u16 = 6;
    pub const ENABLE_CONNECT_PROTOCOL: u16 = 8;
}

/// The settings of one side of a connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub header_table_size: u32,
    pub enable_push: bool,
    pub max_concurrent_streams: u32,
    pub initial_window_size: u32,
    pub max_frame_size: u32,
    pub max_header_list_size: u32,
    pub enable_connect_protocol: bool,
    /// The settings with other IDs.
    pub custom: Vec<(u16, u32)>,
}

impl Default for Settings {
    /// The settings a connection starts with.
    fn default() -> Self {
        Settings {
            header_table_size: DEFAULT_TABLE_SIZE as u32,
            enable_push: true,
            max_concurrent_streams: u32::MAX,
            initial_window_size: 65535,
            max_frame_size: MAX_PAYLOAD as u32,
            max_header_list_size: u32::MAX,
            enable_connect_protocol: false,
            custom: Vec::new(),
        }
    }
}

impl Settings {
    /// Set the setting `id`, unless it isn't known.
    fn set(&mut self, id: u16, value: u32) {
        match id {
            setting::HEADER_TABLE_SIZE => self.header_table_size = value,
            setting::ENABLE_PUSH => self.enable_push = value != 0,
            setting::MAX_CONCURRENT_STREAMS => self.max_concurrent_streams = value,
            setting::INITIAL_WINDOW_SIZE => self.initial_window_size = value,
            setting::MAX_FRAME_SIZE => self.max_frame_size = value,
            setting::MAX_HEADER_LIST_SIZE => self.max_header_list_size = value,
            setting::ENABLE_CONNECT_PROTOCOL => self.enable_connect_protocol = value != 0,
            _ => {}
        }
    }

    /// Set the value of the setting `id` in `custom`.
    fn set_custom(&mut self, id: u16, value: u32) {
        match self.custom.iter_mut().find(|(known, _)| *known == id) {
            Some(entry) => entry.1 = value,
            None => self.custom.push((id, value)),
        }
    }
}

/// Whether `id` is a setting that [`Settings`] has a field for.
fn is_known_setting(id: u16) -> bool {
    matches!(id, 1..=6 | setting::ENABLE_CONNECT_PROTOCOL)
}

/// The headers of a header block, in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeaderList {
    /// The names and values.
    bytes: Vec<u8>,
    fields: Vec<Field>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Field {
    /// The end of the name and of the value in the bytes of the list. The name starts where the
    /// previous value ends.
    name_end: usize,
    value_end: usize,
    sensitive: bool,
}

/// A header of a [`HeaderList`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header<'a> {
    pub name: &'a [u8],
    pub value: &'a [u8],
    /// Whether the header must never be added to a compression table.
    pub sensitive: bool,
}

impl HeaderList {
    /// Append a header. Fails if allocating room for it does.
    pub fn push(
        &mut self,
        name: &[u8],
        value: &[u8],
        sensitive: bool,
    ) -> Result<(), std::collections::TryReserveError> {
        self.fields.try_reserve(1)?;
        self.bytes.try_reserve(name.len() + value.len())?;
        self.bytes.extend_from_slice(name);
        let name_end = self.bytes.len();
        self.bytes.extend_from_slice(value);
        self.fields.push(Field {
            name_end,
            value_end: self.bytes.len(),
            sensitive,
        });
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.fields.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = Header<'_>> {
        let mut start = 0;
        self.fields.iter().map(move |field| {
            let name = &self.bytes[start..field.name_end];
            start = field.value_end;
            Header {
                name,
                value: &self.bytes[field.name_end..field.value_end],
                sensitive: field.sensitive,
            }
        })
    }

    /// The value of the first header named `name`.
    pub fn get(&self, name: &[u8]) -> Option<&[u8]> {
        self.iter()
            .find(|header| header.name == name)
            .map(|header| header.value)
    }

    /// The memory the list counts for.
    fn memory(&self) -> usize {
        self.bytes.len() + self.fields.len() * HEADER_OVERHEAD
    }
}

/// What a header block received belongs to, with the values of nghttp2's `nghttp2_headers_category`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Request = 0,
    Response = 1,
    PushResponse = 2,
    /// Informational headers, a response after them, or trailers.
    Headers = 3,
}

/// What an [`Engine`] reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A header block arrived. For a category of [`Category::Request`], the stream is new, and a
    /// client gets it for a pushed request. [`Engine::release`] has to be called for the stream
    /// once it isn't used anymore.
    Headers {
        id: u32,
        category: Category,
        flags: u8,
        headers: HeaderList,
    },
    /// Data of a stream arrived. [`Engine::consumed`] has to be called for it, so that the peer can
    /// send more.
    Data {
        id: u32,
        bytes: Vec<u8>,
    },
    /// The peer ended a stream after the data before this.
    End {
        id: u32,
    },
    /// A stream closed: both sides ended it, or one reset it with `code`.
    Closed {
        id: u32,
        code: u32,
    },
    /// The peer's settings changed.
    Settings,
    /// The peer applied the oldest settings that it didn't acknowledge yet.
    SettingsAck,
    Ping([u8; 8]),
    PingAck([u8; 8]),
    Goaway {
        code: u32,
        last_stream: u32,
        data: Vec<u8>,
    },
    Altsvc {
        id: u32,
        origin: Vec<u8>,
        value: Vec<u8>,
    },
    Origins(Vec<Vec<u8>>),
    /// The stream sent its data, and [`Engine::trailers`] is to be called.
    WantTrailers {
        id: u32,
    },
    /// A write without data was reached.
    Written {
        id: u32,
    },
    /// A queued frame of the type `frame` can't be sent, because of the error `code`.
    FrameError {
        id: u32,
        frame: u8,
        code: u32,
    },
    /// The session failed with an error of [`nghttp2`]. `flooded` is set if there were too many
    /// invalid frames.
    Error {
        code: i32,
        flooded: bool,
    },
}

/// Whether a stream has data to send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sending {
    /// The stream doesn't send data yet or anymore.
    No,
    /// The stream is in the queue of streams that send data.
    Queued,
    /// The stream waits for a write or its end.
    WaitsForData,
    /// The stream waits for the peer to open its window.
    WaitsForWindow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// The first header block was sent by a client or received by a server.
    Opening,
    /// The response started.
    Open,
    /// The stream is reserved for a pushed response.
    Reserved,
    /// A `RST_STREAM` frame is queued.
    Closing,
}

/// A stream that isn't closed.
#[derive(Debug)]
struct Stream {
    state: State,
    /// Whether the peer's side is closed.
    read_closed: bool,
    /// Whether this side is closed.
    write_closed: bool,
    /// Whether the stream is reserved for a pushed response, and doesn't count toward the limit of
    /// concurrent streams.
    pushed: bool,
    sending: Sending,
    /// The number of bytes the peer accepts.
    send_window: i64,
    receive_window: ReceiveWindow,
    message: Message,
}

/// The flow control of received data: how much the peer can send.
#[derive(Debug)]
struct ReceiveWindow {
    /// The size of the window.
    size: i64,
    /// The bytes received since the last `WINDOW_UPDATE` frame.
    received: i64,
    /// The bytes of those that were consumed.
    consumed: i64,
    /// By how much the window was reduced without the peer knowing.
    reduction: i64,
    /// Whether a `WINDOW_UPDATE` frame is queued.
    update_queued: bool,
}

impl ReceiveWindow {
    fn new(size: i64) -> Self {
        ReceiveWindow {
            size,
            received: 0,
            consumed: 0,
            reduction: 0,
            update_queued: false,
        }
    }

    /// Count `length` received bytes. Returns `false` if the peer wasn't allowed to send them.
    fn receive(&mut self, length: usize) -> bool {
        let received = self.received + length as i64;
        if received > self.size {
            return false;
        }
        self.received = received;
        true
    }

    /// Count `length` consumed bytes, and return by how much the peer's window is to be opened, if
    /// half of it is used up.
    fn consume(&mut self, length: usize) -> Option<u32> {
        self.consumed = (self.consumed + length as i64).min(MAX_WINDOW);
        if self.update_queued {
            return None;
        }
        let increment = self.consumed.min(self.received);
        if increment <= 0 || increment < self.size / 2 {
            return None;
        }
        self.received -= increment;
        self.consumed -= increment;
        Some(increment as u32)
    }

    /// Change the size of the window to `size`, and return by how much the peer's window is to be
    /// opened. A smaller window takes effect as the peer uses its current one up.
    fn resize(&mut self, size: i64) -> Option<u32> {
        let mut delta = size - self.size;
        if delta <= 0 {
            self.size += delta;
            self.received += delta;
            self.reduction -= delta;
            return None;
        }
        self.size = size;
        let restored = self.reduction.min(delta);
        self.reduction -= restored;
        self.received += restored;
        delta -= restored;
        (delta > 0).then_some(delta as u32)
    }
}

/// The part of a stream that the caller uses, until [`Engine::release`].
#[derive(Debug, Default)]
struct Handle {
    /// The writes that weren't sent yet.
    writes: VecDeque<Write>,
    /// The number of bytes in `writes` that no frame was made for.
    available: usize,
    /// Whether no more writes follow.
    ended: bool,
    /// Whether trailers follow the data.
    has_trailers: bool,
    /// The memory of the headers received.
    headers_memory: usize,
    /// The `SETTINGS_MAX_HEADER_LIST_SIZE` from when the handle was added, which limits the header
    /// blocks of the stream.
    max_header_list_size: u32,
    /// Whether the caller doesn't use the stream anymore, although frames are still sent for it.
    detached: bool,
}

/// A part of a write to a stream.
#[derive(Debug)]
struct Write {
    bytes: Bytes,
    /// Whether this is the last part of the write.
    last: bool,
}

/// A frame waiting to be sent.
#[derive(Debug)]
enum Frame {
    Settings(Vec<(u16, u32)>),
    SettingsAck,
    Ping([u8; 8]),
    PingAck([u8; 8]),
    Headers {
        id: u32,
        headers: HeaderList,
        end_stream: bool,
        /// Whether data follows the headers.
        data: bool,
    },
    PushPromise {
        id: u32,
        promised: u32,
        headers: HeaderList,
    },
    RstStream {
        id: u32,
        code: u32,
        /// Whether the frame is also sent if the stream isn't open.
        always: bool,
    },
    WindowUpdate {
        id: u32,
        increment: u32,
    },
    Goaway {
        last_stream: u32,
        code: u32,
        data: Vec<u8>,
        /// Whether the session ends with the frame.
        terminate: bool,
    },
    Altsvc {
        id: u32,
        origin: Vec<u8>,
        value: Vec<u8>,
    },
    Origins(Vec<Vec<u8>>),
}

/// Headers that open a stream, which wait until the peer allows another stream.
#[derive(Debug)]
struct Opening {
    id: u32,
    headers: HeaderList,
    end_stream: bool,
    /// Whether the headers are the response of a pushed stream.
    pushed: bool,
    /// The code the stream was reset with before the headers were sent.
    canceled: Option<u32>,
}

/// A limit of how often something can happen: `burst` times at once, and `rate` times per second
/// after that.
#[derive(Debug)]
struct RateLimit {
    burst: u64,
    rate: u64,
    available: u64,
    /// The time of the last update, in seconds.
    updated: u64,
}

impl RateLimit {
    fn new((burst, rate): (u64, u64)) -> Self {
        RateLimit {
            burst,
            rate,
            available: burst,
            updated: 0,
        }
    }

    /// Count an occurrence at the time `now`, in seconds. Returns `false` if the limit is exceeded.
    fn allows(&mut self, now: u64) -> bool {
        let gained = now.saturating_sub(self.updated).saturating_mul(self.rate);
        self.available = self.available.saturating_add(gained).min(self.burst);
        self.updated = now;
        match self.available.checked_sub(1) {
            Some(available) => {
                self.available = available;
                true
            }
            None => false,
        }
    }
}

/// What a stream's `state` shows: the values of nghttp2's getters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamInfo {
    /// The value of nghttp2's `nghttp2_stream_proto_state`.
    pub state: u32,
    pub local_closed: bool,
    pub remote_closed: bool,
    pub local_window_size: i64,
}

/// What a session's `state` shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionInfo {
    pub effective_local_window_size: i64,
    pub effective_received_length: i64,
    pub next_stream_id: u32,
    pub local_window_size: i64,
    pub last_processed_stream: u32,
    pub remote_window_size: i64,
    pub outbound_queue_size: usize,
    pub deflate_table_size: usize,
    pub inflate_table_size: usize,
}

/// The HTTP/2 protocol of one connection.
pub struct Engine {
    config: Config,
    receiver: receive::Receiver,
    /// What [`Engine::receive`] and [`Engine::send`] return next.
    events: VecDeque<Event>,
    streams: BTreeMap<u32, Stream>,
    handles: BTreeMap<u32, Handle>,
    next_stream_id: u32,
    /// The largest stream ID the peer used, and the largest one of a stream that was processed.
    last_received_id: u32,
    last_processed_id: u32,
    /// The last stream IDs of the latest `GOAWAY` frames sent and received.
    local_last_id: u32,
    remote_last_id: u32,
    goaway_submitted: bool,
    goaway_sent: bool,
    goaway_received: bool,
    /// Whether a `GOAWAY` frame that ends the session is queued, and whether it was sent.
    terminating: bool,
    terminated: bool,
    local: Settings,
    remote: Settings,
    /// Whether the peer's settings arrived.
    remote_received: bool,
    /// The settings sent that the peer didn't acknowledge yet.
    unacknowledged: VecDeque<Vec<(u16, u32)>>,
    /// The settings sent last, which take effect before the peer acknowledges them.
    pending_max_streams: u32,
    pending_push: bool,
    pending_connect_protocol: bool,
    send_window: i64,
    receive_window: ReceiveWindow,
    /// The number of open streams that this side and the peer opened.
    outgoing_streams: u32,
    incoming_streams: u32,
    /// The number of pushed streams whose responses didn't start.
    reserved_streams: usize,
    urgent: VecDeque<Frame>,
    regular: VecDeque<Frame>,
    openings: VecDeque<Opening>,
    /// The streams that have data to send, in the order of their turns.
    sending: VecDeque<u32>,
    encoder: Encoder,
    decoder: Decoder,
    queued_acks: usize,
    output: Vec<u8>,
    /// The streams whose writes `output` completes, one entry for each write.
    written: Vec<u32>,
    memory: usize,
    invalid_frames: u32,
    rejected_streams: u32,
    resets: RateLimit,
    glitches: RateLimit,
    /// The current time in seconds.
    now: u64,
}

impl Engine {
    pub fn new(config: Config) -> Self {
        let server = config.server;
        Engine {
            receiver: receive::Receiver::new(server),
            events: VecDeque::new(),
            streams: BTreeMap::new(),
            handles: BTreeMap::new(),
            next_stream_id: if server { 2 } else { 1 },
            last_received_id: 0,
            last_processed_id: 0,
            local_last_id: MAX_STREAM_ID,
            remote_last_id: MAX_STREAM_ID,
            goaway_submitted: false,
            goaway_sent: false,
            goaway_received: false,
            terminating: false,
            terminated: false,
            local: Settings::default(),
            remote: Settings {
                max_concurrent_streams: config.peer_max_concurrent_streams,
                ..Settings::default()
            },
            remote_received: false,
            unacknowledged: VecDeque::new(),
            pending_max_streams: u32::MAX,
            pending_push: true,
            pending_connect_protocol: false,
            send_window: 65535,
            receive_window: ReceiveWindow::new(65535),
            outgoing_streams: 0,
            incoming_streams: 0,
            reserved_streams: 0,
            urgent: VecDeque::new(),
            regular: VecDeque::new(),
            openings: VecDeque::new(),
            sending: VecDeque::new(),
            encoder: Encoder::new(config.max_deflate_table),
            decoder: Decoder::default(),
            queued_acks: 0,
            // A client sends the preface before its settings.
            output: if server { Vec::new() } else { PREFACE.to_vec() },
            written: Vec::new(),
            memory: 0,
            invalid_frames: 0,
            rejected_streams: 0,
            resets: RateLimit::new(config.stream_resets),
            glitches: RateLimit::new((1000, 33)),
            now: 0,
            config,
        }
    }

    /// Set the current time in seconds, for the rate limits.
    pub fn set_time(&mut self, now: u64) {
        self.now = now;
    }

    /// Whether this side opens the stream `id`.
    fn is_local(&self, id: u32) -> bool {
        id != 0 && (id % 2 == 0) == self.config.server
    }

    /// Whether no frame of the stream `id` was sent or received.
    fn is_idle(&self, id: u32) -> bool {
        if self.is_local(id) {
            id >= self.next_stream_id
        } else {
            id > self.last_received_id
        }
    }

    /// Whether the peer's frames are of use: the session didn't end.
    pub fn wants_read(&self) -> bool {
        !self.terminated
            && (!self.streams.is_empty() || !(self.goaway_sent || self.goaway_received))
    }

    /// Whether the `GOAWAY` frame that ends the session was sent.
    pub fn is_terminated(&self) -> bool {
        self.terminated
    }

    /// Whether [`Engine::send`] has something to send.
    pub fn wants_write(&self) -> bool {
        !self.terminated
            && (!self.urgent.is_empty()
                || !self.regular.is_empty()
                || (!self.sending.is_empty() && self.send_window > 0)
                || (!self.openings.is_empty() && !self.at_stream_limit()))
    }

    /// Whether the peer allows no further stream.
    fn at_stream_limit(&self) -> bool {
        self.outgoing_streams >= self.remote.max_concurrent_streams
    }

    /// Whether the session ends, so only the frames that end it are sent.
    fn is_closing(&self) -> bool {
        self.terminating || (!self.wants_read() && !self.wants_write())
    }

    /// Whether the memory of the session allows `amount` more bytes.
    fn has_memory(&self, amount: usize) -> bool {
        self.memory.saturating_add(amount) <= self.config.max_session_memory
    }

    pub fn local_settings(&self) -> &Settings {
        &self.local
    }

    pub fn remote_settings(&self) -> &Settings {
        &self.remote
    }

    /// Open the stream `id`.
    fn open_stream(&mut self, id: u32, state: State) {
        let local = self.is_local(id);
        let pushed = state == State::Reserved;
        match (pushed, local) {
            (false, true) => self.outgoing_streams += 1,
            (false, false) => self.incoming_streams += 1,
            (true, true) => {}
            (true, false) => self.reserved_streams += 1,
        }
        self.streams.insert(
            id,
            Stream {
                state,
                read_closed: pushed && local,
                write_closed: pushed && !local,
                pushed,
                sending: Sending::No,
                send_window: i64::from(self.remote.initial_window_size),
                receive_window: ReceiveWindow::new(i64::from(self.local.initial_window_size)),
                message: Message::default(),
            },
        );
    }

    /// Close the stream `id` with `code`.
    fn close_stream(&mut self, id: u32, code: u32) {
        let Some(stream) = self.streams.remove(&id) else {
            return;
        };
        if stream.sending == Sending::Queued {
            self.sending.retain(|queued| *queued != id);
        }
        match (stream.pushed, self.is_local(id)) {
            (false, true) => self.outgoing_streams -= 1,
            (false, false) => self.incoming_streams -= 1,
            (true, true) => {}
            (true, false) => self.reserved_streams -= 1,
        }
        if self.is_attached(id) {
            self.events.push_back(Event::Closed { id, code });
        }
    }

    /// Whether events of the stream `id` are reported.
    fn is_attached(&self, id: u32) -> bool {
        self.handles.get(&id).is_some_and(|handle| !handle.detached)
    }

    /// Close the stream `id` if both sides ended it.
    fn close_if_ended(&mut self, id: u32) {
        let ended = self
            .streams
            .get(&id)
            .is_some_and(|stream| stream.read_closed && stream.write_closed);
        if ended {
            self.close_stream(id, code::NO_ERROR);
        }
    }

    /// Close the streams with IDs above `last` that this side opened if `local`, or the peer
    /// opened otherwise, as refused.
    fn close_after_goaway(&mut self, last: u32, local: bool) {
        let refused: Vec<u32> = self
            .streams
            .range(last + 1..)
            .map(|(&id, _)| id)
            .filter(|&id| self.is_local(id) == local)
            .collect();
        for id in refused {
            self.close_stream(id, code::REFUSED_STREAM);
        }
    }

    /// Give the stream `id` a handle.
    fn add_handle(&mut self, id: u32, mut handle: Handle) {
        handle.max_header_list_size = self.local.max_header_list_size;
        self.memory += STREAM_MEMORY + handle.headers_memory;
        self.handles.insert(id, handle);
    }

    /// Queue a request with `headers`, which is the whole request if `end_stream`, and has trailers
    /// if `has_trailers`. Returns the ID of the new stream, or an error of [`nghttp2`].
    pub fn request(
        &mut self,
        headers: HeaderList,
        end_stream: bool,
        has_trailers: bool,
    ) -> Result<u32, i32> {
        if self.config.server {
            return Err(nghttp2::PROTO);
        }
        let id = self.next_id()?;
        self.openings.push_back(Opening {
            id,
            headers,
            end_stream,
            pushed: false,
            canceled: None,
        });
        self.add_handle(
            id,
            Handle {
                ended: end_stream,
                has_trailers,
                ..Handle::default()
            },
        );
        Ok(id)
    }

    /// Take the ID of the next stream this side opens.
    fn next_id(&mut self) -> Result<u32, i32> {
        let id = self.next_stream_id;
        if id > MAX_STREAM_ID {
            return Err(nghttp2::STREAM_ID_NOT_AVAILABLE);
        }
        self.next_stream_id += 2;
        Ok(id)
    }

    /// Queue the response of the stream `id`. The stream ends with the headers if `end_stream` or
    /// if [`Engine::end`] was called for it.
    pub fn respond(&mut self, id: u32, headers: HeaderList, end_stream: bool, has_trailers: bool) {
        let mut end_stream = end_stream;
        if let Some(handle) = self.handles.get_mut(&id) {
            handle.has_trailers |= has_trailers;
            end_stream |= handle.ended;
        }
        let pushed = self
            .streams
            .get(&id)
            .is_some_and(|stream| stream.state == State::Reserved);
        if pushed {
            self.openings.push_back(Opening {
                id,
                headers,
                end_stream,
                pushed,
                canceled: None,
            });
        } else {
            self.regular.push_back(Frame::Headers {
                id,
                headers,
                end_stream,
                data: !end_stream,
            });
        }
    }

    /// Queue informational headers for the stream `id`.
    pub fn inform(&mut self, id: u32, headers: HeaderList) {
        self.regular.push_back(Frame::Headers {
            id,
            headers,
            end_stream: false,
            data: false,
        });
    }

    /// Queue the trailers of the stream `id`, which end it. An empty list ends the stream with an
    /// empty `DATA` frame. Returns an error of [`nghttp2`] if the stream closed, or still sends
    /// data.
    pub fn trailers(&mut self, id: u32, headers: HeaderList) -> Result<(), i32> {
        if !headers.is_empty() {
            self.regular.push_back(Frame::Headers {
                id,
                headers,
                end_stream: true,
                data: false,
            });
            return Ok(());
        }
        match self.streams.get(&id) {
            None => Err(nghttp2::STREAM_CLOSED),
            Some(stream) if stream.sending != Sending::No => Err(nghttp2::DATA_EXIST),
            Some(_) => {
                self.queue_data(id);
                Ok(())
            }
        }
    }

    /// Queue a pushed request with `headers` on the stream `id`. Returns the ID of the new stream,
    /// or an error of [`nghttp2`].
    pub fn push_promise(
        &mut self,
        id: u32,
        headers: HeaderList,
        end_stream: bool,
    ) -> Result<u32, i32> {
        if !self.config.server || self.is_local(id) {
            return Err(nghttp2::INVALID_ARGUMENT);
        }
        if !self.streams.contains_key(&id) {
            return Err(nghttp2::STREAM_CLOSED);
        }
        let promised = self.next_id()?;
        self.open_stream(promised, State::Reserved);
        self.regular.push_back(Frame::PushPromise {
            id,
            promised,
            headers,
        });
        self.add_handle(
            promised,
            Handle {
                ended: end_stream,
                ..Handle::default()
            },
        );
        Ok(promised)
    }

    /// Queue a `RST_STREAM` frame for the stream `id`. Headers that would open the stream aren't
    /// sent then. Does nothing if the stream isn't open, or was reset already.
    pub fn reset(&mut self, id: u32, code: u32) {
        self.queue_reset(id, code, false);
    }

    /// Like [`Engine::reset`], but if `always`, the frame is also queued for a stream that isn't
    /// open, unless it is idle.
    fn queue_reset(&mut self, id: u32, code: u32, always: bool) {
        let state = self.streams.get(&id).map(|stream| stream.state);
        if state == Some(State::Closing) || self.is_idle(id) {
            return;
        }
        let opening = self.openings.iter_mut().find(|opening| opening.id == id);
        if let Some(opening) = opening.filter(|opening| !opening.pushed) {
            opening.canceled.get_or_insert(code);
            return;
        }
        match self.streams.get_mut(&id) {
            Some(stream) => stream.state = State::Closing,
            None if !always => return,
            None => {}
        }
        self.regular
            .push_back(Frame::RstStream { id, code, always });
    }

    /// Queue `parts` as a write to the stream `id`. [`Event::Written`] or
    /// [`Engine::take_output`] report the write as done. Returns `false` if the stream was ended or
    /// released.
    pub fn write(&mut self, id: u32, parts: Vec<Bytes>) -> bool {
        let Some(handle) = self.handles.get_mut(&id).filter(|handle| !handle.ended) else {
            return false;
        };
        let count = parts.len();
        for (index, bytes) in parts.into_iter().enumerate() {
            handle.available += bytes.len();
            self.memory += bytes.len();
            handle.writes.push_back(Write {
                bytes,
                last: index + 1 == count,
            });
        }
        self.resume_data(id);
        true
    }

    /// End the stream `id` after the queued writes.
    pub fn end(&mut self, id: u32) {
        if let Some(handle) = self.handles.get_mut(&id) {
            handle.ended = true;
        }
        self.resume_data(id);
    }

    /// Let the stream `id` send data once it's its turn.
    fn queue_data(&mut self, id: u32) {
        if let Some(stream) = self.streams.get_mut(&id) {
            if stream.sending != Sending::Queued {
                stream.sending = Sending::Queued;
                self.sending.push_back(id);
            }
        }
    }

    /// Queue the stream `id`, if it waited for data.
    fn resume_data(&mut self, id: u32) {
        let waits = self
            .streams
            .get(&id)
            .is_some_and(|stream| stream.sending == Sending::WaitsForData);
        if waits {
            self.queue_data(id);
        }
    }

    /// Whether the stream `id` has writes that weren't sent.
    pub fn has_writes(&self, id: u32) -> bool {
        self.handles
            .get(&id)
            .is_some_and(|handle| !handle.writes.is_empty())
    }

    /// Stop reporting events of the stream `id`. What was queued for it is still sent.
    pub fn detach(&mut self, id: u32) {
        if let Some(handle) = self.handles.get_mut(&id) {
            handle.detached = true;
        }
    }

    /// Forget the caller's side of the stream `id`, and drop its writes.
    pub fn release(&mut self, id: u32) {
        if let Some(handle) = self.handles.remove(&id) {
            self.memory -= STREAM_MEMORY + handle.headers_memory + handle.available;
        }
    }

    /// Count `length` bytes of the stream `id` as consumed, so that the peer can send more.
    pub fn consumed(&mut self, id: u32, length: usize) {
        let Some(stream) = self.streams.get_mut(&id) else {
            return;
        };
        if let Some(increment) = stream.receive_window.consume(length) {
            stream.receive_window.update_queued = true;
            self.regular
                .push_back(Frame::WindowUpdate { id, increment });
        }
    }

    /// Count `length` bytes of the connection as consumed.
    fn connection_consumed(&mut self, length: usize) {
        if let Some(increment) = self.receive_window.consume(length) {
            self.receive_window.update_queued = true;
            self.regular
                .push_back(Frame::WindowUpdate { id: 0, increment });
        }
    }

    /// Set the size of the connection's window.
    pub fn set_window_size(&mut self, size: u32) {
        if let Some(increment) = self.receive_window.resize(i64::from(size)) {
            self.receive_window.update_queued = true;
            self.regular
                .push_back(Frame::WindowUpdate { id: 0, increment });
        } else if !self.receive_window.update_queued {
            self.connection_consumed(0);
        }
    }

    /// Queue a `SETTINGS` frame. The settings take effect once the peer acknowledges them.
    pub fn settings(&mut self, entries: Vec<(u16, u32)>) {
        for &(id, value) in &entries {
            match id {
                setting::MAX_CONCURRENT_STREAMS => self.pending_max_streams = value,
                setting::ENABLE_PUSH => self.pending_push = value != 0,
                setting::ENABLE_CONNECT_PROTOCOL => self.pending_connect_protocol = value != 0,
                id if !is_known_setting(id) => self.local.set_custom(id, value),
                _ => {}
            }
        }
        self.unacknowledged.push_back(entries.clone());
        self.urgent.push_back(Frame::Settings(entries));
    }

    pub fn ping(&mut self, payload: [u8; 8]) {
        self.urgent.push_back(Frame::Ping(payload));
    }

    /// Queue a `GOAWAY` frame. A `last_stream` of 0 stands for the last stream that was processed.
    /// Does nothing if this side opens `last_stream`, or if `data` doesn't fit into a frame.
    pub fn goaway(&mut self, code: u32, last_stream: u32, data: Vec<u8>) {
        let last_stream = if last_stream == 0 {
            self.last_processed_id
        } else {
            last_stream
        };
        self.queue_goaway(code, last_stream, data, false);
    }

    fn queue_goaway(&mut self, code: u32, last_stream: u32, data: Vec<u8>, terminate: bool) {
        if self.is_local(last_stream) || data.len() + 8 > MAX_PAYLOAD {
            return;
        }
        self.regular.push_back(Frame::Goaway {
            last_stream: last_stream.min(self.local_last_id),
            code,
            data,
            terminate,
        });
        self.goaway_submitted = true;
    }

    /// End the session with a `GOAWAY` frame. Received bytes are ignored from now on, and only the
    /// frames that are queued already are sent.
    pub fn terminate(&mut self, code: u32) {
        self.terminate_with_reason(code, "");
    }

    fn terminate_with_reason(&mut self, code: u32, reason: &str) {
        self.receiver.ignore();
        if self.terminating {
            return;
        }
        let last_stream = self.last_processed_id;
        self.queue_goaway(code, last_stream, reason.as_bytes().to_vec(), true);
        self.terminating = true;
    }

    /// Ignore the received bytes from now on.
    pub fn stop_receiving(&mut self) {
        self.receiver.ignore();
        self.events.clear();
    }

    pub fn altsvc(&mut self, id: u32, origin: Vec<u8>, value: Vec<u8>) {
        self.regular.push_back(Frame::Altsvc { id, origin, value });
    }

    pub fn origins(&mut self, origins: Vec<Vec<u8>>) {
        self.regular.push_back(Frame::Origins(origins));
    }

    /// Set the ID of the next stream this side opens. Returns `false` if it isn't one that this
    /// side can open next.
    pub fn set_next_stream_id(&mut self, id: u32) -> bool {
        let valid = self.is_local(id) && id <= MAX_STREAM_ID && id >= self.next_stream_id;
        if valid {
            self.next_stream_id = id;
        }
        valid
    }

    pub fn info(&self) -> SessionInfo {
        let window = &self.receive_window;
        SessionInfo {
            effective_local_window_size: window.size,
            effective_received_length: window.received.max(0),
            next_stream_id: self.next_stream_id,
            local_window_size: window.size - window.received,
            last_processed_stream: self.last_processed_id,
            remote_window_size: self.send_window,
            outbound_queue_size: self.urgent.len() + self.regular.len() + self.openings.len(),
            deflate_table_size: self.encoder.table_size(),
            inflate_table_size: self.decoder.table_size(),
        }
    }

    /// The state of the stream `id`, or `None` if it didn't open yet or is closed.
    pub fn stream_info(&self, id: u32) -> Option<StreamInfo> {
        let stream = self.streams.get(&id)?;
        let state = match (stream.pushed, stream.read_closed, stream.write_closed) {
            (true, true, _) => 3,
            (true, false, _) => 4,
            (false, false, true) => 5,
            (false, true, _) => 6,
            (false, false, false) => 2,
        };
        let window = &stream.receive_window;
        Some(StreamInfo {
            state,
            local_closed: stream.write_closed,
            remote_closed: stream.read_closed,
            local_window_size: window.size - window.received,
        })
    }

    /// Whether the session's memory is used up, so that new streams are rejected.
    pub fn is_out_of_memory(&self) -> bool {
        !self.has_memory(0)
    }
}
