// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `Http2Stream`, a `Duplex` over a stream of a session, and its class for clients. It is ported
//! from Node.js's `lib/internal/http2/core.js`. [`super::server_stream`] has the class for servers.

use js::async_context::Snapshot;
use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::connection;
use super::engine::{code, flag, nghttp2, Category, HeaderList, StreamInfo};
use super::errors;
use super::headers::{self, Pseudo};
use super::session;
use super::timer::{self, IdleTimer};
use crate::diagnostics_channel::{publish, Topic};
use crate::errors::{validate_function, validate_integer, ErrorKind, NodeError, Thrown};
use crate::stream::state::{ReadableSide, StreamState, StreamStateImpl, WritableSide, R, W};
use crate::support::{chunk_bytes, truthy};

/// A request that waits for its session to connect.
struct PendingRequest {
    headers: HeaderList,
    end_stream: bool,
    has_trailers: bool,
}

/// A file that is sent as the data of a stream.
pub(super) struct SentFile {
    pub(super) fd: i32,
    /// Whether the descriptor is closed once the file was sent.
    pub(super) owned: bool,
    /// The position of the next read, or `None` for the current position of the descriptor.
    pub(super) position: Option<f64>,
    /// The number of bytes to send, or `None` for all up to the end of the file.
    pub(super) remaining: Option<f64>,
}

/// The state of an `Http2Stream`.
#[core_runtime::jsclass(hidden, extends = StreamState)]
pub(crate) struct Http2StreamState {
    parent: StreamStateImpl,
    /// The session, until the stream is destroyed.
    pub(super) session: Option<Heap<js::object::Object>>,
    #[no_trace]
    pub(super) id: Option<u32>,
    /// Whether the session's engine has the stream.
    #[no_trace]
    active: bool,
    /// Whether `_read` was called.
    #[no_trace]
    did_read: bool,
    #[no_trace]
    closed: bool,
    #[no_trace]
    pub(super) headers_sent: bool,
    #[no_trace]
    pub(super) head_request: bool,
    #[no_trace]
    aborted: bool,
    /// Whether trailers are sent after the data.
    #[no_trace]
    pub(super) has_trailers: bool,
    /// Whether the data was sent, so `sendTrailers` can be called.
    #[no_trace]
    trailers_ready: bool,
    #[no_trace]
    end_after_headers: bool,
    #[no_trace]
    rst_code: u32,
    /// The number of bytes written that weren't sent yet.
    #[no_trace]
    write_queue: f64,
    /// The size of the write that the engine or the socket has.
    #[no_trace]
    write_in_flight: Option<f64>,
    /// The callback of the `_write` in progress, the parts of it that didn't complete, and the
    /// errors of the write and of the end after it.
    write_callback: Option<Heap<Value>>,
    #[no_trace]
    write_pending: u8,
    write_error: Option<Heap<Value>>,
    #[no_trace]
    shut_down: bool,
    /// Whether received data is consumed at once, so that the peer sends more.
    #[no_trace]
    reading: bool,
    /// The number of bytes received while the stream was paused.
    #[no_trace]
    unconsumed: usize,
    #[no_trace]
    pub(super) timer: IdleTimer,
    pub(super) sent_headers: Option<Heap<js::object::Object>>,
    /// The headers sent, if they were given as an array.
    pub(super) raw_headers: Option<Heap<js::object::Object>>,
    sent_trailers: Option<Heap<js::object::Object>>,
    pub(super) info_headers: Option<Heap<js::object::Object>>,
    #[no_trace]
    origin: String,
    /// The async context in which the stream was created, in which the events of the protocol are
    /// handled.
    #[no_trace]
    context: Option<Snapshot>,
    #[no_trace]
    pending_request: Option<Box<PendingRequest>>,
    #[no_trace]
    trailers: Option<HeaderList>,
    /// The scheme and authority of the request, which streams pushed by a server get too.
    pub(super) protocol: Option<Heap<Value>>,
    pub(super) authority: Option<Heap<Value>>,
    #[no_trace]
    pub(super) file: Option<SentFile>,
    /// The request, response and socket of the compatibility API.
    pub(super) request: Option<Heap<js::object::Object>>,
    pub(super) response: Option<Heap<js::object::Object>>,
    pub(super) proxy: Option<Heap<js::object::Object>>,
}

#[core_runtime::jsmethods]
impl Http2StreamState {}

impl Http2StreamStateImpl {
    /// Whether the stream has no ID yet.
    pub(super) fn is_pending(&self) -> bool {
        self.id.is_none()
    }

    /// The flags of Node.js's `Http2Stream`, which messages on diagnostics channels have.
    pub(super) fn flags(&self) -> i32 {
        [
            (self.active, 0x1),
            (self.closed, 0x2),
            (self.headers_sent, 0x4),
            (self.head_request, 0x8),
            (self.aborted, 0x10),
            (self.has_trailers, 0x20),
        ]
        .into_iter()
        .filter(|(set, _)| *set)
        .map(|(_, flag)| flag)
        .sum()
    }
}

pub(super) fn state_of<'s>(
    scope: &'s Scope<'_>,
    stream: Object<'s>,
) -> Result<Http2StreamState<'s>, ExnThrown> {
    http2_stream_class::state_of(scope, stream)
}

impl Http2StreamState<'_> {
    /// The async context in which the stream was created.
    pub(super) fn context(&self) -> Option<Snapshot> {
        self.data().context.clone()
    }
}

/// Whether both sides of the stream are destroyed.
pub(super) fn is_destroyed(scope: &Scope<'_>, state: &Http2StreamState<'_>) -> bool {
    (**state).duplex_destroyed(scope)
}

/// Whether code called `pause` on the request that `stream` has, or on `stream` itself if it has none,
/// and no pipe will resume it.
pub(super) fn is_abandoned(scope: &Scope<'_>, stream: Object<'_>) -> Result<bool, ExnThrown> {
    let request = state_of(scope, stream)?.data().request.get(scope);
    let side = ReadableSide::of(scope, request.unwrap_or(stream))?;
    let readable = side.get();
    Ok(readable.paused == Some(true) && readable.pipes.is_empty())
}

/// `ERR_HTTP2_INVALID_STREAM` if the stream is destroyed or closed.
pub(super) fn check_open(scope: &Scope<'_>, state: &Http2StreamState<'_>) -> Result<(), NodeError> {
    if state.data().closed || is_destroyed(scope, state) {
        return Err(errors::invalid_stream());
    }
    Ok(())
}

/// The session of a stream and its state, unless the stream is destroyed.
pub(super) fn session_of<'s>(
    scope: &'s Scope<'_>,
    state: &Http2StreamState<'_>,
) -> Result<Option<(Object<'s>, session::SessionState<'s>)>, ExnThrown> {
    let session = state.data().session.get(scope);
    session
        .map(|session| Ok((session, session::state_of(scope, session)?)))
        .transpose()
}

/// Initialize the new `stream` of `session`, as the constructor of Node.js's `Http2Stream` does:
/// it is corked until [`activate`].
pub(super) fn init(
    scope: &Scope<'_>,
    stream: Object<'_>,
    session: Object<'_>,
) -> Result<(), Thrown> {
    crate::stream::init_duplex(scope, stream, None)?;
    let state = state_of(scope, stream)?;
    let readable = ReadableSide::of(scope, stream)?;
    readable.set(R::AUTO_DESTROY, false);
    // `_read` isn't called before something reads from the stream.
    readable.set(R::READING_MORE, true);
    let writable = WritableSide::of(scope, stream)?;
    writable.set(W::AUTO_DESTROY | W::DECODE_STRINGS, false);
    writable.get_mut().corked = 1.0;
    {
        let mut data = state.data_mut();
        data.session = Some(Heap::from(session));
        data.context = Some(Snapshot::capture());
    }
    session::add_pending_stream(&session::state_of(scope, session)?, stream);
    let on_pause = crate::support::shared_named_function(scope, on_pause, c"streamOnPause", 0)?;
    crate::events::listen(scope, stream, c"on", c"pause", on_pause)?;
    Ok(())
}

/// Give `stream` the ID `id` that the session's engine has for it, and emit `ready`.
pub(super) fn activate(
    scope: &Scope<'_>,
    stream: Object<'_>,
    session: Object<'_>,
    id: u32,
) -> Result<(), ExnThrown> {
    let state = state_of(scope, stream)?;
    session::add_stream(scope, &session::state_of(scope, session)?, id, stream);
    {
        let mut data = state.data_mut();
        data.id = Some(id);
        data.active = true;
    }
    Function::call_by_name(scope, stream.handle(), c"uncork", js::function::EmptyArgs)?;
    crate::events::emit(scope, stream, c"ready", &[])?;
    Ok(())
}

/// Restart the idle timers of `stream` and its session.
pub(super) fn update_timer(
    scope: &Scope<'_>,
    state: &Http2StreamState<'_>,
) -> Result<(), ExnThrown> {
    if is_destroyed(scope, state) {
        return Ok(());
    }
    state.data_mut().timer.refresh();
    if let Some((_, session)) = session_of(scope, state)? {
        session::update_timer(&session);
    }
    Ok(())
}

/// The `pause` listener of streams: received data isn't consumed anymore.
fn on_pause(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = crate::support::this_object(scope, &args)?;
    let state = state_of(scope, stream)?;
    if state.data().active {
        state.data_mut().reading = false;
    }
    Ok(js::value::undefined())
}

/// Consume the data that was received while the stream was paused, and the data that follows.
fn start_reading(scope: &Scope<'_>, state: &Http2StreamState<'_>) -> Result<(), ExnThrown> {
    let (active, id, unconsumed) = {
        let mut data = state.data_mut();
        data.reading |= data.active;
        let unconsumed = if data.active {
            std::mem::take(&mut data.unconsumed)
        } else {
            0
        };
        (data.active, data.id, unconsumed)
    };
    let (true, Some(id)) = (active, id) else {
        return Ok(());
    };
    if let Some((session, session_state)) = session_of(scope, state)? {
        if let Some(engine) = session_state.data_mut().engine.as_mut() {
            engine.consumed(id, unconsumed);
        }
        connection::schedule_write(scope, session)?;
    }
    Ok(())
}

/// Call `stream.push` with `chunk`, or `null` for `None`. Returns whether the stream buffers more.
fn push(
    scope: &Scope<'_>,
    stream: Object<'_>,
    chunk: Option<HandleValue<'_>>,
) -> Result<bool, ExnThrown> {
    let chunk = chunk.map_or(HandleValue::null(), |chunk| scope.root_value(chunk.get()));
    let more = Function::call_by_name(scope, stream.handle(), c"push", &[chunk])?;
    Ok(js::conversion::to_boolean(more))
}

fn call(
    scope: &Scope<'_>,
    stream: Object<'_>,
    method: &'static std::ffi::CStr,
) -> Result<(), ExnThrown> {
    Function::call_by_name(scope, stream.handle(), method, js::function::EmptyArgs)?;
    Ok(())
}

/// Call `stream.destroy` with `error`.
pub(super) fn destroy(
    scope: &Scope<'_>,
    stream: Object<'_>,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    Function::call_by_name(scope, stream.handle(), c"destroy", &[error])?;
    Ok(())
}

fn uint<'s>(scope: &'s Scope<'_>, number: u32) -> HandleValue<'s> {
    scope.root_value(js::value::from_f64(f64::from(number)))
}

/// The async context in which the events of the stream `id` of `session` are handled.
pub(super) fn context_of(
    scope: &Scope<'_>,
    session: &session::SessionState<'_>,
    id: u32,
) -> Result<Option<Snapshot>, ExnThrown> {
    let Some(stream) = session::find_stream(scope, session, id) else {
        return Ok(None);
    };
    Ok(state_of(scope, stream)?.data().context.clone())
}

/// Publish a message with `stream` and `headers` on the channel of `topic`.
pub(super) fn publish_headers(
    scope: &Scope<'_>,
    topic: Topic,
    stream: Object<'_>,
    headers: Object<'_>,
) -> Result<(), ExnThrown> {
    publish(scope, topic, |message| {
        message.set_property(scope, c"stream", stream)?;
        message.set_property(scope, c"headers", headers)
    })
}

/// The stream `id` got the header block `list`: create the stream if it is new, and emit the event
/// for the headers.
pub(super) fn headers_received(
    scope: &Scope<'_>,
    session: Object<'_>,
    id: u32,
    category: Category,
    flags: u8,
    list: &HeaderList,
) -> Result<(), ExnThrown> {
    let session_state = session::state_of(scope, session)?;
    let (client, closed) = {
        let data = session_state.data();
        if data.destroyed {
            return Ok(());
        }
        (data.client, data.closed)
    };
    session::update_timer(&session_state);
    let ends = flags & flag::END_STREAM != 0;
    let stream = session::find_stream(scope, &session_state, id);
    if stream.is_none() && closed {
        // The session doesn't accept streams anymore.
        connection::reset_stream(scope, session, id, code::REFUSED_STREAM)?;
        if let Some(engine) = session_state.data_mut().engine.as_mut() {
            engine.release(id);
        }
        return Ok(());
    }
    let received = headers::received_headers(scope, list)?;
    let object = received.object;
    let args = [
        object.to_jsval_throwing(scope)?,
        uint(scope, u32::from(flags)),
        received.raw.to_jsval_throwing(scope)?,
    ];
    let stream = match stream {
        Some(stream) => {
            existing_stream_headers(scope, session, stream, category, ends, object, &args)?;
            stream
        }
        None => {
            let stream = new_stream(scope, session, client, id, object, ends)?;
            let args = [stream.to_jsval_throwing(scope)?, args[0], args[1], args[2]];
            crate::support::emit_later(scope, session, c"stream", &args)?;
            stream
        }
    };
    if ends {
        push(scope, stream, None)?;
    }
    Ok(())
}

/// Create the stream `id` that the peer opened with `headers`: a request to a server, or the
/// request of a pushed stream to a client.
fn new_stream<'s>(
    scope: &'s Scope<'_>,
    session: Object<'_>,
    client: bool,
    id: u32,
    headers: Object<'_>,
    ends: bool,
) -> Result<Object<'s>, ExnThrown> {
    let (stream, created, start) = if client {
        let stream = client_stream_class::new_instance(scope)?;
        init_client(scope, stream, session).map_err(|thrown| thrown.throw(scope))?;
        activate(scope, stream, session, id)?;
        let created = Topic::Http2ClientStreamCreated;
        (stream, created, Topic::Http2ClientStreamStart)
    } else {
        let stream = super::server_stream::create(scope, session, id, headers)?;
        let created = Topic::Http2ServerStreamCreated;
        (stream, created, Topic::Http2ServerStreamStart)
    };
    publish_headers(scope, created, stream, headers)?;
    publish_headers(scope, start, stream, headers)?;
    if ends {
        push(scope, stream, None)?;
    }
    let state = state_of(scope, stream)?;
    if client {
        call(scope, stream, c"end")?;
    } else {
        let method = headers.get_property(scope, c":method")?;
        if crate::support::is_str(scope, method, c"HEAD")? {
            // The response to a `HEAD` request has no body.
            call(scope, stream, c"end")?;
            state.data_mut().head_request = true;
        }
    }
    state.data_mut().end_after_headers = ends;
    Ok(stream)
}

/// Emit the event for the headers `object` of `stream`, whose arguments are `args`.
fn existing_stream_headers(
    scope: &Scope<'_>,
    session: Object<'_>,
    stream: Object<'_>,
    category: Category,
    ends: bool,
    object: Object<'_>,
    args: &[HandleValue<'_>],
) -> Result<(), ExnThrown> {
    let status = object.get_property(scope, c":status")?;
    let status = status.is_number().then(|| status.to_number());
    let event = match category {
        Category::Response => match status {
            Some(status) if !ends && (100.0..200.0).contains(&status) => c"headers",
            _ => c"response",
        },
        Category::PushResponse => c"push",
        _ if status.is_some_and(|status| status >= 200.0) => c"response",
        _ if ends => c"trailers",
        _ => c"headers",
    };
    let state = state_of(scope, stream)?;
    if status == Some(421.0) {
        let origin = state.data().origin.clone();
        session::remove_origin(scope, &session::state_of(scope, session)?, &origin)?;
    }
    crate::support::emit_later(scope, stream, event, args)?;
    if event == c"response" || event == c"push" {
        publish(scope, Topic::Http2ClientStreamFinish, |message| {
            message.set_property(scope, c"stream", stream)?;
            message.set_property(scope, c"headers", object)?;
            message.set_property(scope, c"flags", args[1])
        })?;
    }
    Ok(())
}

/// The stream `id` got `bytes`.
pub(super) fn data_received(
    scope: &Scope<'_>,
    session: Object<'_>,
    id: u32,
    bytes: Vec<u8>,
) -> Result<(), ExnThrown> {
    let session_state = session::state_of(scope, session)?;
    let Some(stream) = session::find_stream(scope, &session_state, id) else {
        return Ok(());
    };
    let state = state_of(scope, stream)?;
    update_timer(scope, &state)?;
    let length = bytes.len();
    if is_destroyed(scope, &state) {
        return Ok(());
    }
    let chunk = crate::buffer::buffer_from_vec(scope, bytes)?.to_jsval_throwing(scope)?;
    let more = push(scope, stream, Some(chunk))?;
    let consumed = {
        let mut data = state.data_mut();
        if !more {
            data.reading = false;
        }
        if data.active && !data.reading {
            data.unconsumed += length;
        }
        data.active && data.reading
    };
    if consumed {
        if let Some(engine) = session_state.data_mut().engine.as_mut() {
            engine.consumed(id, length);
        }
    }
    Ok(())
}

/// The peer ended the stream `id`.
pub(super) fn ended(scope: &Scope<'_>, session: Object<'_>, id: u32) -> Result<(), ExnThrown> {
    let session_state = session::state_of(scope, session)?;
    let Some(stream) = session::find_stream(scope, &session_state, id) else {
        return Ok(());
    };
    let state = state_of(scope, stream)?;
    update_timer(scope, &state)?;
    if ReadableSide::of(scope, stream)?.has(R::END_EMITTED) {
        return maybe_destroy(scope, stream);
    }
    destroy_after(scope, stream, c"end")?;
    push(scope, stream, None)?;
    read_zero(scope, stream)
}

fn read_zero(scope: &Scope<'_>, stream: Object<'_>) -> Result<(), ExnThrown> {
    let zero = scope.root_value(js::value::from_i32(0));
    Function::call_by_name(scope, stream.handle(), c"read", &[zero])?;
    Ok(())
}

/// Call [`maybe_destroy`] once `stream` emits `event`.
fn destroy_after(
    scope: &Scope<'_>,
    stream: Object<'_>,
    event: &'static std::ffi::CStr,
) -> Result<(), ExnThrown> {
    let listener = crate::support::shared_function(scope, maybe_destroy_listener, 0)?;
    crate::events::listen(scope, stream, c"on", event, listener)
}

fn maybe_destroy_listener(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    maybe_destroy(scope, crate::support::this_object(scope, &args)?)?;
    Ok(js::value::undefined())
}

/// Destroy `stream` once it was closed, its writes were sent, and its data was read. Close it if it
/// is a server's stream that sent its response and whose request isn't read.
pub(super) fn maybe_destroy(scope: &Scope<'_>, stream: Object<'_>) -> Result<(), ExnThrown> {
    let state = state_of(scope, stream)?;
    if !WritableSide::of(scope, stream)?.has(W::FINISHED) {
        return Ok(());
    }
    let (readable, flowing) = {
        let side = ReadableSide::of(scope, stream)?;
        let part = side.get();
        (part.is_readable(), part.flowing)
    };
    if !readable && state.data().closed {
        return call(scope, stream, c"destroy");
    }
    let Some((_, session)) = session_of(scope, &state)? else {
        return Ok(());
    };
    let unread = {
        let data = state.data();
        data.headers_sent && !data.has_trailers && !data.did_read && flowing.is_none()
    };
    if unread && !session.data().client {
        // Streams pushed for the response can be opened before this.
        let close = crate::support::shared_function(scope, close_listener, 1)?;
        crate::timers::create_immediate(
            scope,
            close.to_jsval_throwing(scope)?,
            &[stream.to_jsval_throwing(scope)?],
        )?;
    }
    Ok(())
}

/// The immediate that closes the stream it gets.
fn close_listener(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Ok(stream) = Object::from_value(scope, args.get(0)) {
        call(scope, stream, c"close")?;
    }
    Ok(js::value::undefined())
}

/// The stream `id` closed with `code` in the protocol. A stream whose data wasn't read yet is
/// destroyed once it was.
pub(super) fn closed(
    scope: &Scope<'_>,
    session: Object<'_>,
    id: u32,
    code: u32,
) -> Result<(), ExnThrown> {
    let session_state = session::state_of(scope, session)?;
    let Some(stream) = session::find_stream(scope, &session_state, id) else {
        if let Some(engine) = session_state.data_mut().engine.as_mut() {
            engine.release(id);
        }
        return Ok(());
    };
    let state = state_of(scope, stream)?;
    if is_destroyed(scope, &state) {
        return Ok(());
    }
    if !state.data().closed {
        close_stream(scope, stream, code, Reset::None)?;
    }
    let (readable, flowing) = {
        let side = ReadableSide::of(scope, stream)?;
        let part = side.get();
        (part.is_readable(), part.flowing)
    };
    if !readable || code != code::NO_ERROR {
        return call(scope, stream, c"destroy");
    }
    destroy_after(scope, stream, c"end")?;
    push(scope, stream, None)?;
    if !session_state.data().client && !state.data().did_read && flowing.is_none() {
        return call(scope, stream, c"resume");
    }
    read_zero(scope, stream)
}

/// The data of the stream `id` was sent: emit `wantTrailers`, or end the stream if nothing listens
/// to it.
pub(super) fn wants_trailers(
    scope: &Scope<'_>,
    session: Object<'_>,
    id: u32,
) -> Result<(), ExnThrown> {
    let session_state = session::state_of(scope, session)?;
    let Some(stream) = session::find_stream(scope, &session_state, id) else {
        return Ok(());
    };
    let state = state_of(scope, stream)?;
    state.data_mut().trailers_ready = true;
    if check_open(scope, &state).is_err() {
        return Ok(());
    }
    if !crate::events::emit(scope, stream, c"wantTrailers", &[])? {
        let none = Object::new_plain(scope)?;
        Function::call_by_name(scope, stream.handle(), c"sendTrailers", &[none])?;
    }
    Ok(())
}

/// A frame of the type `frame` couldn't be sent for the stream `id`: emit `frameError`, and close
/// the stream and the session.
pub(super) fn frame_error(
    scope: &Scope<'_>,
    session: Object<'_>,
    id: u32,
    frame: u8,
    code: u32,
) -> Result<(), ExnThrown> {
    let session_state = session::state_of(scope, session)?;
    if session_state.data().destroyed {
        return Ok(());
    }
    let stream = session::find_stream(scope, &session_state, id);
    match stream {
        Some(stream) => update_timer(scope, &state_of(scope, stream)?)?,
        None => session::update_timer(&session_state),
    }
    let args = [
        uint(scope, u32::from(frame)),
        uint(scope, code),
        uint(scope, id),
    ];
    crate::events::emit(scope, stream.unwrap_or(session), c"frameError", &args)?;
    // The peer's `GOAWAY` frame has a chance to arrive before this.
    let close = crate::support::shared_function(scope, close_after_frame_error, 3)?;
    let stream = match stream {
        Some(stream) => stream.to_jsval_throwing(scope)?,
        None => HandleValue::undefined(),
    };
    let args = [session.to_jsval_throwing(scope)?, stream, args[1]];
    crate::timers::create_immediate(scope, close.to_jsval_throwing(scope)?, &args)?;
    Ok(())
}

/// The immediate of [`frame_error`], whose arguments are the session, the stream or `undefined`, and
/// the code to close the stream with.
fn close_after_frame_error(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Ok(stream) = Object::from_value(scope, args.get(1)) {
        Function::call_by_name(scope, stream.handle(), c"close", &[args.get(2)])?;
    }
    if let Ok(session) = Object::from_value(scope, args.get(0)) {
        call(scope, session, c"close")?;
    }
    Ok(js::value::undefined())
}

/// Queue `bytes` as the data of a write to `stream`. [`write_completed`] is called once it was
/// sent.
pub(super) fn send_data(
    scope: &Scope<'_>,
    stream: Object<'_>,
    parts: Vec<bytes::Bytes>,
) -> Result<(), ExnThrown> {
    let state = state_of(scope, stream)?;
    let id = state.data().id.unwrap_or_default();
    let length: usize = parts.iter().map(bytes::Bytes::len).sum();
    let Some((session, session_state)) = session_of(scope, &state)? else {
        return Ok(());
    };
    {
        let mut data = state.data_mut();
        data.write_in_flight = Some(length as f64);
        data.write_queue += length as f64;
    }
    let accepted = {
        let mut data = session_state.data_mut();
        data.write_queue += length as f64;
        data.io.data_written();
        data.engine
            .as_mut()
            .is_some_and(|engine| engine.write(id, parts))
    };
    if accepted {
        return connection::schedule_write(scope, session);
    }
    let error = crate::fs::UvError::net_code("EPIPE", "write").into_value(scope)?;
    state.data_mut().write_error = Some(Heap::from(error.get()));
    write_completed(scope, stream)
}

/// The write of `stream` in flight was sent: send the next part of a file, or complete the
/// `_write`.
pub(super) fn write_completed(scope: &Scope<'_>, stream: Object<'_>) -> Result<(), ExnThrown> {
    let state = state_of(scope, stream)?;
    let Some(length) = state.data_mut().write_in_flight.take() else {
        return Ok(());
    };
    if !is_destroyed(scope, &state) {
        update_timer(scope, &state)?;
        state.data_mut().write_queue -= length;
        if let Some((_, session)) = session_of(scope, &state)? {
            session.data_mut().write_queue -= length;
        }
    }
    if state.data().file.is_some() {
        return super::server_stream::send_file_part(scope, stream);
    }
    finish_write(scope, stream, &state)
}

/// Complete the write of the destroyed `stream` that wasn't sent with `ECANCELED`, in an immediate.
pub(super) fn cancel_write(scope: &Scope<'_>, stream: Object<'_>) -> Result<(), ExnThrown> {
    if state_of(scope, stream)?.data().write_in_flight.is_none() {
        return Ok(());
    }
    let complete = crate::support::shared_function(scope, complete_cancelled_write, 1)?;
    crate::timers::create_immediate(
        scope,
        complete.to_jsval_throwing(scope)?,
        &[stream.to_jsval_throwing(scope)?],
    )?;
    Ok(())
}

/// The immediate of [`cancel_write`], whose argument is the stream.
fn complete_cancelled_write(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Ok(stream) = Object::from_value(scope, args.get(0)) {
        let error = crate::fs::UvError::net_code("ECANCELED", "write").into_value(scope)?;
        let state = state_of(scope, stream)?;
        let fails = {
            let data = state.data();
            data.write_in_flight.is_some() && data.write_callback.is_some()
        };
        if fails {
            state.data_mut().write_error = Some(Heap::from(error.get()));
        }
        write_completed(scope, stream)?;
    }
    Ok(js::value::undefined())
}

/// Complete a part of the `_write` in progress: the write itself, or the check for the end of the
/// stream after it. The last part calls the callback.
fn finish_write(
    scope: &Scope<'_>,
    stream: Object<'_>,
    state: &Http2StreamState<'_>,
) -> Result<(), ExnThrown> {
    let (callback, error) = {
        let mut data = state.data_mut();
        data.write_pending = data.write_pending.saturating_sub(1);
        if data.write_pending != 0 {
            return Ok(());
        }
        (
            take_value(scope, &mut data.write_callback),
            take_value(scope, &mut data.write_error),
        )
    };
    if let Some(error) = error {
        destroy(scope, stream, error)?;
    }
    if let Some(callback) = callback {
        let error = error.unwrap_or(HandleValue::undefined());
        Function::call(scope, HandleValue::undefined(), callback, &[error])?;
    }
    Ok(())
}

/// The value in `field`, which is cleared.
fn take_value<'s>(
    scope: &'s Scope<'_>,
    field: &mut Option<Heap<Value>>,
) -> Option<HandleValue<'s>> {
    let value = field.as_ref().map(|value| value.get(scope));
    *field = None;
    value
}

/// The tick after a `_write`, whose payload is the stream: end the stream if it was the last one, so
/// that the last `DATA` frame ends the stream.
fn end_check(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = js::function::cast_payload::<js::Object>(scope, payload);
    let state = state_of(scope, stream)?;
    let last = {
        let writable = WritableSide::of(scope, stream)?;
        let data = state.data();
        writable.has(W::ENDING)
            && !writable.has_buffered()
            && data.write_error.is_none()
            && !data.has_trailers
    };
    if last {
        shut_down(scope, stream, &state)?;
    }
    finish_write(scope, stream, &state)?;
    Ok(js::value::undefined())
}

/// End the sending side of `stream` after its writes.
fn shut_down(
    scope: &Scope<'_>,
    stream: Object<'_>,
    state: &Http2StreamState<'_>,
) -> Result<(), ExnThrown> {
    {
        let mut data = state.data_mut();
        if !data.active || std::mem::replace(&mut data.shut_down, true) {
            return Ok(());
        }
    }
    end_data(scope, state)?;
    destroy_after(scope, stream, c"finish")
}

/// Tell the engine that no data follows the queued writes of a stream.
pub(super) fn end_data(scope: &Scope<'_>, state: &Http2StreamState<'_>) -> Result<(), ExnThrown> {
    let id = state.data().id.unwrap_or_default();
    if let Some((session, session_state)) = session_of(scope, state)? {
        if let Some(engine) = session_state.data_mut().engine.as_mut() {
            engine.end(id);
        }
        connection::schedule_write(scope, session)?;
    }
    Ok(())
}

/// Whether closing a stream sends a `RST_STREAM` frame.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reset {
    None,
    /// Once the writes were sent, if there is no error.
    AfterFinish,
    Now,
}

/// Close `stream` with `code`: emit `aborted` and end it if its writable side is open.
fn close_stream(
    scope: &Scope<'_>,
    stream: Object<'_>,
    code: u32,
    reset: Reset,
) -> Result<(), ExnThrown> {
    let state = state_of(scope, stream)?;
    {
        let mut data = state.data_mut();
        data.closed = true;
        data.rst_code = code;
    }
    let client = match session_of(scope, &state)? {
        Some((_, session)) => session.data().client,
        None => false,
    };
    timer::stop(scope, stream)?;
    stream.set_property(scope, c"timeout", 0)?;
    session::remove_listeners(scope, stream, c"timeout")?;
    let ending = WritableSide::of(scope, stream)?.has(W::ENDING);
    if !ending {
        if !std::mem::replace(&mut state.data_mut().aborted, true) {
            crate::events::emit(scope, stream, c"aborted", &[])?;
        }
        call(scope, stream, c"end")?;
    }
    if reset != Reset::None {
        let finished = WritableSide::of(scope, stream)?.has(W::FINISHED);
        if !ending || finished || code != code::NO_ERROR || reset == Reset::Now {
            finish_closing(scope, stream, code)?;
        } else {
            let listener = Function::new_callback(scope, c"", 0, on_finish, uint(scope, code))?;
            crate::events::listen(scope, stream, c"once", c"finish", *listener)?;
        }
    }
    let topic = if client {
        Topic::Http2ClientStreamClose
    } else {
        Topic::Http2ServerStreamClose
    };
    publish(scope, topic, |message| {
        message.set_property(scope, c"stream", stream)
    })
}

/// The `finish` listener that resets the stream with the code that is its payload.
fn on_finish(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = crate::support::this_object(scope, &args)?;
    finish_closing(scope, stream, payload.to_number() as u32)?;
    Ok(js::value::undefined())
}

/// Reset `stream` with `code`, once it has an ID.
fn finish_closing(scope: &Scope<'_>, stream: Object<'_>, code: u32) -> Result<(), ExnThrown> {
    let state = state_of(scope, stream)?;
    if state.data().is_pending() {
        push(scope, stream, None)?;
        let listener = Function::new_callback(scope, c"", 0, reset_on_ready, uint(scope, code))?;
        return crate::events::listen(scope, stream, c"once", c"ready", *listener);
    }
    submit_reset(scope, &state, code)
}

/// The `ready` listener that resets the stream with the code that is its payload.
fn reset_on_ready(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = crate::support::this_object(scope, &args)?;
    submit_reset(scope, &state_of(scope, stream)?, payload.to_number() as u32)?;
    Ok(js::value::undefined())
}

fn submit_reset(
    scope: &Scope<'_>,
    state: &Http2StreamState<'_>,
    code: u32,
) -> Result<(), ExnThrown> {
    let id = state.data().id;
    match (session_of(scope, state)?, id) {
        (Some((session, _)), Some(id)) => connection::reset_stream(scope, session, id, code),
        _ => Ok(()),
    }
}

/// The immediate of [`http2_stream_class::destroy_impl`], whose argument is the session.
fn session_maybe_destroy(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Ok(session) = Object::from_value(scope, args.get(0)) {
        session::maybe_destroy(scope, session)?;
    }
    Ok(js::value::undefined())
}

/// The immediate of `sendTrailers`, whose argument is the stream: queue the trailers.
fn send_trailers(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let Ok(stream) = Object::from_value(scope, args.get(0)) else {
        return Ok(js::value::undefined());
    };
    let state = state_of(scope, stream)?;
    let trailers = state.data_mut().trailers.take();
    let (Some(trailers), false) = (trailers, is_destroyed(scope, &state)) else {
        return Ok(js::value::undefined());
    };
    let id = {
        let mut data = state.data_mut();
        data.has_trailers = false;
        data.id.unwrap_or_default()
    };
    if let Some((session, session_state)) = session_of(scope, &state)? {
        let result = match session_state.data_mut().engine.as_mut() {
            Some(engine) => engine.trailers(id, trailers),
            None => Ok(()),
        };
        connection::schedule_write(scope, session)?;
        if let Err(code) = result {
            let error = errors::nghttp_error(scope, code, false)?;
            destroy(scope, stream, error)?;
            return Ok(js::value::undefined());
        }
    }
    maybe_destroy(scope, stream)?;
    Ok(js::value::undefined())
}

fn this_state<'s>(
    scope: &'s Scope<'_>,
    args: &CallbackArgs<'_>,
) -> Result<Http2StreamState<'s>, ExnThrown> {
    state_of(scope, crate::support::this_object(scope, args)?)
}

fn get_buffer_size(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = crate::support::this_object(scope, &args)?;
    let queued = state_of(scope, stream)?.data().write_queue;
    let buffered = WritableSide::of(scope, stream)?.length();
    Ok(js::value::from_f64(queued + buffered))
}

fn get_end_after_headers(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let end = this_state(scope, &args)?.data().end_after_headers;
    Ok(js::value::from_bool(end))
}

fn get_sent_headers(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = this_state(scope, &args)?;
    match sent_headers(scope, &state)? {
        Some(headers) => headers.to_jsval_raw_throwing(scope),
        None => Ok(js::value::undefined()),
    }
}

/// `stream.sentHeaders`, made of the raw headers if the headers were given as an array.
fn sent_headers<'s>(
    scope: &'s Scope<'_>,
    state: &Http2StreamState<'_>,
) -> Result<Option<Object<'s>>, ExnThrown> {
    let (sent, raw) = {
        let data = state.data();
        (data.sent_headers.get(scope), data.raw_headers.get(scope))
    };
    match (sent, raw) {
        (None, Some(raw)) => {
            let sent = headers::object_of_raw(scope, raw)?;
            state.data_mut().sent_headers = Some(Heap::from(sent));
            Ok(Some(sent))
        }
        (sent, _) => Ok(sent),
    }
}

/// `object`, or `undefined` for `None`.
fn object_value(scope: &Scope<'_>, object: Option<Object<'_>>) -> Result<Value, ExnThrown> {
    match object {
        Some(object) => object.to_jsval_raw_throwing(scope),
        None => Ok(js::value::undefined()),
    }
}

fn get_sent_trailers(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let trailers = this_state(scope, &args)?.data().sent_trailers.get(scope);
    object_value(scope, trailers)
}

fn get_sent_info_headers(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let headers = this_state(scope, &args)?.data().info_headers.get(scope);
    object_value(scope, headers)
}

fn get_pending(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let pending = this_state(scope, &args)?.data().is_pending();
    Ok(js::value::from_bool(pending))
}

fn get_id(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let id = this_state(scope, &args)?.data().id;
    Ok(id.map_or(js::value::undefined(), |id| {
        js::value::from_f64(f64::from(id))
    }))
}

fn get_session(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = this_state(scope, &args)?.data().session.get(scope);
    object_value(scope, session)
}

fn get_headers_sent(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let sent = this_state(scope, &args)?.data().headers_sent;
    Ok(js::value::from_bool(sent))
}

fn get_aborted(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let aborted = this_state(scope, &args)?.data().aborted;
    Ok(js::value::from_bool(aborted))
}

fn get_head_request(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let head = this_state(scope, &args)?.data().head_request;
    Ok(js::value::from_bool(head))
}

fn get_rst_code(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let code = this_state(scope, &args)?.data().rst_code;
    Ok(js::value::from_f64(f64::from(code)))
}

fn get_closed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let closed = this_state(scope, &args)?.data().closed;
    Ok(js::value::from_bool(closed))
}

fn get_state(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = this_state(scope, &args)?;
    let object = Object::new_plain(scope)?;
    let id = state.data().id;
    let (Some(id), Some((_, session))) = (id, session_of(scope, &state)?) else {
        return object.to_jsval_raw_throwing(scope);
    };
    let info = session
        .data()
        .engine
        .as_ref()
        .and_then(|engine| engine.stream_info(id));
    // Streams don't depend on each other, and have the default weight.
    let weight = if info.is_some() { 16.0 } else { 0.0 };
    let info = info.unwrap_or(StreamInfo {
        state: 1,
        ..StreamInfo::default()
    });
    for (name, value) in [
        (c"state", f64::from(info.state)),
        (c"weight", weight),
        (c"sumDependencyWeight", 0.0),
        (c"localClose", f64::from(u8::from(info.local_closed))),
        (c"remoteClose", f64::from(u8::from(info.remote_closed))),
        (c"localWindowSize", info.local_window_size as f64),
    ] {
        object.set_property(scope, name, value)?;
    }
    object.to_jsval_raw_throwing(scope)
}

/// The function `Http2Stream.prototype[util.inspect.custom]`.
fn inspect(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if crate::inspect::below_depth(args.get(0)) {
        return Ok(args.this());
    }
    let stream = crate::support::this_object(scope, &args)?;
    let shown = Object::new_plain(scope)?;
    for (name, property) in [
        (c"id", c"id"),
        (c"closed", c"closed"),
        (c"destroyed", c"destroyed"),
        (c"state", c"state"),
        (c"readableState", c"_readableState"),
        (c"writableState", c"_writableState"),
    ] {
        shown.set_property(scope, name, stream.get_property(scope, property)?)?;
    }
    if state_of(scope, stream)?.data().is_pending() {
        shown.set_property(scope, c"id", "<pending>")?;
    }
    crate::inspect::named_inspection(scope, "Http2Stream", shown, args.get(1))
}

/// `http2Stream.priority()`, which only emits a deprecation warning.
fn priority(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    crate::process::deprecate_once(
        scope,
        "http2Stream.priority is longer supported after priority signalling was deprecated in \
         RFC 9113",
        "DEP0194",
    )?;
    if is_destroyed(scope, &this_state(scope, &args)?) {
        return Err(errors::invalid_stream().throw(scope));
    }
    Ok(js::value::undefined())
}

/// The `ready` listener that calls `_write`, `_writev` or `_final` again with the arguments in the
/// array that is its payload, which starts with the method's name.
fn call_when_ready(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = crate::support::this_object(scope, &args)?;
    let mut call = crate::support::list_from_array_like(scope, payload)?;
    let name = call.remove(0);
    let id = scope.root_id(js::id::value_to_id(scope, name)?);
    let method = stream.get_property_by_id(scope, id)?;
    Function::call(scope, stream, method, &call)?;
    Ok(js::value::undefined())
}

/// Call the method `name` of `stream` with `args` once the stream has an ID.
fn call_later(
    scope: &Scope<'_>,
    stream: Object<'_>,
    name: &'static std::ffi::CStr,
    args: &[HandleValue<'_>],
) -> Result<(), ExnThrown> {
    let mut call = vec![js::class::get_or_init_atom(scope, name)?];
    call.extend_from_slice(args);
    let call = js::Array::with_contents(scope, &call)?;
    let listener = Function::new_callback(scope, c"", 0, call_when_ready, *call)?;
    crate::events::listen(scope, stream, c"once", c"ready", *listener)
}

/// Write `data` to `stream`: a chunk in `encoding`, or an array of buffered writes if `many`.
fn write_generic(
    scope: &Scope<'_>,
    stream: Object<'_>,
    many: bool,
    data: HandleValue<'_>,
    encoding: HandleValue<'_>,
    callback: HandleValue<'_>,
) -> Result<(), Thrown> {
    let state = state_of(scope, stream)?;
    if state.data().is_pending() {
        if many {
            return Ok(call_later(scope, stream, c"_writev", &[data, callback])?);
        }
        let args = [data, encoding, callback];
        return Ok(call_later(scope, stream, c"_write", &args)?);
    }
    if is_destroyed(scope, &state) {
        return Ok(());
    }
    update_timer(scope, &state)?;
    if !state.data().headers_sent {
        // Data starts a response with the default headers.
        call(scope, stream, c"respond")?;
    }
    let mut parts = Vec::new();
    if many {
        for entry in crate::support::list_from_array_like(scope, data)? {
            let Ok(entry) = Object::from_value(scope, entry) else {
                continue;
            };
            let chunk = entry.get_property(scope, c"chunk")?;
            let encoding = entry.get_property(scope, c"encoding")?;
            if let Some((bytes, _)) = chunk_bytes(scope, chunk, Some(encoding))? {
                parts.push(bytes::Bytes::from(bytes));
            }
        }
    } else if let Some((bytes, _)) = chunk_bytes(scope, data, Some(encoding))? {
        parts.push(bytes::Bytes::from(bytes));
    }
    if parts.is_empty() {
        parts.push(bytes::Bytes::new());
    }
    let check_end = {
        let mut data = state.data_mut();
        data.write_callback = Some(Heap::from(callback.get()));
        data.write_error = None;
        data.write_pending = if data.has_trailers { 1 } else { 2 };
        !data.has_trailers
    };
    if check_end {
        js::jobs::queue_native_tick(scope, end_check, stream, &[])?;
    }
    send_data(scope, stream, parts)?;
    publish_write(scope, stream, many, data, encoding)
}

/// Publish the write of `data` on the channel of the body chunks of clients. Buffered writes of
/// buffers are an array of these, and other buffered writes one of the writes.
fn publish_write(
    scope: &Scope<'_>,
    stream: Object<'_>,
    many: bool,
    data: HandleValue<'_>,
    encoding: HandleValue<'_>,
) -> Result<(), Thrown> {
    if !Topic::Http2ClientStreamBodyChunkSent.is_active() {
        return Ok(());
    }
    let mut data = scope.root_value(data.get());
    if many {
        let writes = Object::from_jsval_throwing(scope, data, ())?;
        if truthy(scope, writes, c"allBuffers")? {
            let mut chunks = Vec::new();
            for write in crate::support::list_from_array_like(scope, data)? {
                let write = Object::from_jsval_throwing(scope, write, ())?;
                chunks.push(write.get_property(scope, c"chunk")?);
            }
            data = js::Array::with_contents(scope, &chunks)?.to_jsval_throwing(scope)?;
        }
    }
    publish(scope, Topic::Http2ClientStreamBodyChunkSent, |message| {
        message.set_property(scope, c"stream", stream)?;
        message.set_property(scope, c"writev", many)?;
        message.set_property(scope, c"data", data)?;
        message.set_property(scope, c"encoding", encoding)
    })?;
    Ok(())
}

#[core_runtime::jsfunction_class(
    name = "Http2Stream",
    extends = "crate::stream::duplex_class",
    state = "Http2StreamState",
    invalid_this = "crate::errors::invalid_this",
    class_syntax
)]
pub mod http2_stream_class {
    use super::*;

    /// <https://nodejs.org/api/http2.html#class-http2stream>: throws `ERR_ILLEGAL_CONSTRUCTOR`,
    /// since only the runtime creates streams.
    #[constructor(length = 2)]
    pub fn init(_this: Object<'_>) -> Result<(), Thrown> {
        Err(NodeError::illegal_constructor().into())
    }

    /// <https://nodejs.org/api/http2.html#http2streamsettimeoutmsecs-callback>
    #[method(length = 2)]
    pub fn set_timeout<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        msecs: HandleValue<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        if !super::is_destroyed(scope, &state_of(scope, this)?) {
            timer::set_timeout(scope, this, msecs, callback)?;
        }
        Ok(this)
    }

    #[method(name = "_onTimeout")]
    pub fn on_timeout(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        let Some((_, session)) = super::session_of(scope, &state)? else {
            return Ok(());
        };
        let queued = state.data().write_queue;
        if session::on_timeout(scope, this, &session, queued)? {
            timer::restart(scope, this)?;
            session::update_timer(&session);
        }
        Ok(())
    }

    #[method(name = "_write")]
    pub fn write_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        data: HandleValue<'_>,
        encoding: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::write_generic(scope, this, false, data, encoding, callback)
    }

    #[method(name = "_writev")]
    pub fn writev_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        data: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let encoding = js::JSString::from_str(scope, "")?.to_jsval_throwing(scope)?;
        super::write_generic(scope, this, true, data, encoding, callback)
    }

    #[method(name = "_final")]
    pub fn final_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        if state.data().is_pending() {
            return super::call_later(scope, this, c"_final", &[callback]);
        }
        super::shut_down(scope, this, &state)?;
        let none = js::function::EmptyArgs;
        Function::call(scope, HandleValue::undefined(), callback, none)?;
        if let Some((_, session)) = super::session_of(scope, &state)? {
            if session.data().client {
                publish(scope, Topic::Http2ClientStreamBodySent, |message| {
                    message.set_property(scope, c"stream", this)
                })?;
            }
        }
        Ok(())
    }

    #[method(name = "_read", length = 1)]
    pub fn read_impl(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        if super::is_destroyed(scope, &state) {
            super::push(scope, this, None)?;
            return Ok(());
        }
        if !std::mem::replace(&mut state.data_mut().did_read, true) {
            ReadableSide::of(scope, this)?.set(R::READING_MORE, false);
        }
        if state.data().is_pending() {
            let listener = crate::support::shared_function(scope, super::on_ready_read, 0)?;
            return crate::events::listen(scope, this, c"once", c"ready", listener);
        }
        super::start_reading(scope, &state)
    }

    /// <https://nodejs.org/api/http2.html#http2streamsendtrailersheaders>
    pub fn send_trailers(
        scope: &Scope<'_>,
        this: Object<'_>,
        headers: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        super::check_open(scope, &state)?;
        let (sent, ready) = {
            let data = state.data();
            (data.sent_trailers.is_some(), data.trailers_ready)
        };
        if sent {
            return Err(NodeError::new(
                ErrorKind::Error,
                "ERR_HTTP2_TRAILERS_ALREADY_SENT",
                "Trailing headers have already been sent",
            )
            .into());
        }
        if !ready {
            return Err(NodeError::new(
                ErrorKind::Error,
                "ERR_HTTP2_TRAILERS_NOT_READY",
                "Trailing headers cannot be sent until after the wantTrailers event is emitted",
            )
            .into());
        }
        let headers = headers::object_or_undefined(scope, headers, "headers", "of type object")?;
        let headers = headers::copy_headers(scope, headers)?;
        super::update_timer(scope, &state)?;
        let strict = super::strict_single_values(scope, &state)?;
        let list = headers::header_list(scope, headers, false, Pseudo::None, strict)?;
        {
            let mut data = state.data_mut();
            data.sent_trailers = Some(Heap::from(headers));
            data.trailers = Some(list);
        }
        let send = crate::support::shared_function(scope, super::send_trailers, 1)?;
        crate::timers::create_immediate(
            scope,
            send.to_jsval_throwing(scope)?,
            &[this.to_jsval_throwing(scope)?],
        )?;
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#http2streamclosecode-callback>
    #[method(length = 0)]
    pub fn close(
        scope: &Scope<'_>,
        this: Object<'_>,
        code: Option<HandleValue<'_>>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        let code = match code.filter(|code| !code.is_undefined()) {
            Some(code) => validate_integer(scope, code, "code", 0.0, 4294967295.0)? as u32,
            None => code::NO_ERROR,
        };
        let callback = callback
            .filter(|callback| !callback.is_undefined())
            .map(|callback| validate_function(scope, callback, "callback"))
            .transpose()?;
        if state.data().closed {
            return Ok(());
        }
        if let Some(callback) = callback {
            crate::events::listen(scope, this, c"once", c"close", callback)?;
        }
        super::close_stream(scope, this, code, Reset::AfterFinish)?;
        Ok(())
    }

    /// Reset the stream if it isn't closed, detach it from its session, and call `callback` with
    /// `error`, or with an error for the code the stream was closed with.
    #[method(name = "_destroy")]
    pub fn destroy_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        error: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        let Some((session, session_state)) = super::session_of(scope, &state)? else {
            Function::call(scope, HandleValue::undefined(), callback, &[error])?;
            return Ok(());
        };
        let failed = !error.is_null_or_undefined();
        let session_code = session_state.data().failure_code();
        let (closed, active, id) = {
            let data = state.data();
            (data.closed, data.active, data.id)
        };
        let mut code = if closed {
            state.data().rst_code
        } else {
            session_code
        };
        if failed {
            code = if session_code != code::NO_ERROR {
                session_code
            } else if crate::errors::is_abort_error(scope, error)? {
                code::CANCEL
            } else {
                code::INTERNAL_ERROR
            };
        }
        if !closed {
            let reset = if active { Reset::Now } else { Reset::None };
            super::close_stream(scope, this, code, reset)?;
        }
        super::push(scope, this, None)?;
        match id.filter(|_| active) {
            Some(id) => {
                connection::destroy_stream(scope, session, this, id)?;
                session::remove_stream(&session_state, id);
            }
            None => session::remove_pending_stream(scope, &session_state, this),
        }
        {
            let mut data = state.data_mut();
            session_state.data_mut().write_queue -= std::mem::take(&mut data.write_queue);
            data.active = false;
            data.session = None;
            data.pending_request = None;
        }
        let mut error = scope.root_value(error.get());
        if !failed && !matches!(code, code::NO_ERROR | code::CANCEL) {
            error = errors::stream_error(code).to_value(scope)?;
        }
        // The session can end once its last stream is destroyed.
        let listener = crate::support::shared_function(scope, super::session_maybe_destroy, 1)?;
        crate::timers::create_immediate(
            scope,
            listener.to_jsval_throwing(scope)?,
            &[session.to_jsval_throwing(scope)?],
        )?;
        if js::conversion::to_boolean(error) {
            let topic = if session_state.data().client {
                Topic::Http2ClientStreamError
            } else {
                Topic::Http2ServerStreamError
            };
            publish(scope, topic, |message| {
                message.set_property(scope, c"stream", this)?;
                message.set_property(scope, c"error", error)
            })?;
        }
        Function::call(scope, HandleValue::undefined(), callback, &[error])?;
        Ok(())
    }

    /// Define the accessors, `priority` and `util.inspect.custom`.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        let accessors: [(&'static std::ffi::CStr, js::function::Callback); 14] = [
            (c"bufferSize", super::get_buffer_size),
            (c"endAfterHeaders", super::get_end_after_headers),
            (c"sentHeaders", super::get_sent_headers),
            (c"sentTrailers", super::get_sent_trailers),
            (c"sentInfoHeaders", super::get_sent_info_headers),
            (c"pending", super::get_pending),
            (c"id", super::get_id),
            (c"session", super::get_session),
            (c"headersSent", super::get_headers_sent),
            (c"aborted", super::get_aborted),
            (c"headRequest", super::get_head_request),
            (c"rstCode", super::get_rst_code),
            (c"state", super::get_state),
            (c"closed", super::get_closed),
        ];
        for (name, getter) in accessors {
            crate::stream::accessor(scope, proto, name, getter, None)?;
        }
        let priority = Function::new_callback(scope, c"priority", 1, super::priority, ())?;
        proto.set_property(scope, c"priority", *priority)?;
        crate::inspect::define_custom_inspect(scope, proto, super::inspect)
    }
}

/// The `ready` listener of a stream that something read from before that.
fn on_ready_read(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = this_state(scope, &args)?;
    if !is_destroyed(scope, &state) {
        start_reading(scope, &state)?;
    }
    Ok(js::value::undefined())
}

/// Whether the session of a stream allows a single value for the headers that only have one.
pub(super) fn strict_single_values(
    scope: &Scope<'_>,
    state: &Http2StreamState<'_>,
) -> Result<bool, ExnThrown> {
    let session = session_of(scope, state)?;
    Ok(session.is_none_or(|(_, session)| session.data().strict_single_values))
}

#[core_runtime::jsfunction_class(
    name = "ClientHttp2Stream",
    extends = "super::http2_stream_class",
    state = "Http2StreamState",
    invalid_this = "crate::errors::invalid_this",
    class_syntax
)]
pub mod client_stream_class {
    use super::*;

    /// <https://nodejs.org/api/http2.html#class-clienthttp2stream>: throws
    /// `ERR_ILLEGAL_CONSTRUCTOR`, since only the runtime creates streams.
    #[constructor(length = 4)]
    pub fn init(_this: Object<'_>) -> Result<(), Thrown> {
        Err(NodeError::illegal_constructor().into())
    }
}

/// Initialize the new client stream `stream` of `session`.
fn init_client(scope: &Scope<'_>, stream: Object<'_>, session: Object<'_>) -> Result<(), Thrown> {
    init(scope, stream, session)?;
    state_of(scope, stream)?.data_mut().headers_sent = true;
    let listener = crate::support::shared_named_function(
        scope,
        handle_header_continue,
        c"handleHeaderContinue",
        1,
    )?;
    crate::events::listen(scope, stream, c"on", c"headers", listener)?;
    Ok(())
}

/// The `headers` listener of client streams: emit `continue` for the status 100.
fn handle_header_continue(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let headers = Object::from_jsval_throwing(scope, args.get(0), ())?;
    let status = headers.get_property(scope, c":status")?;
    if status.is_number() && status.to_number() == 100.0 {
        let stream = crate::support::this_object(scope, &args)?;
        crate::events::emit(scope, stream, c"continue", &[])?;
    }
    Ok(js::value::undefined())
}

/// The headers of a request, with the defaults of the pseudo-headers that weren't given.
struct RequestHeaders<'s> {
    /// The headers as an object, or as an array of names and values if `raw`.
    headers: Object<'s>,
    raw: bool,
    list: HeaderList,
    scheme: HandleValue<'s>,
    authority: HandleValue<'s>,
    method: HandleValue<'s>,
}

/// Check the pseudo-headers of a `CONNECT` request without `:protocol`.
fn check_connect(authority: bool, scheme: bool, path: bool) -> Result<(), NodeError> {
    let error = |code, message| Err(NodeError::new(ErrorKind::Error, code, message));
    if !authority {
        return error(
            "ERR_HTTP2_CONNECT_AUTHORITY",
            ":authority header is required for CONNECT requests",
        );
    }
    if scheme {
        return error(
            "ERR_HTTP2_CONNECT_SCHEME",
            "The :scheme header is forbidden for CONNECT requests",
        );
    }
    if path {
        return error(
            "ERR_HTTP2_CONNECT_PATH",
            "The :path header is forbidden for CONNECT requests",
        );
    }
    Ok(())
}

/// The headers of the request `given`, an array of alternating names and values.
fn raw_request_headers<'s>(
    scope: &'s Scope<'_>,
    given: Object<'_>,
    origin: (&str, &str),
    strict: bool,
) -> Result<RequestHeaders<'s>, Thrown> {
    let elements = crate::support::list_from_array_like(scope, given.to_jsval_throwing(scope)?)?;
    let undefined = HandleValue::undefined();
    let [mut method, mut scheme, mut authority, mut path, mut protocol] = [undefined; 5];
    for pair in elements.chunks(2) {
        let name = crate::errors::js_string(scope, pair[0])?.to_lowercase();
        let value = pair.get(1).copied().unwrap_or(undefined);
        match name.as_str() {
            ":method" => method = value,
            ":scheme" => scheme = value,
            ":authority" => authority = value,
            ":path" => path = value,
            ":protocol" => protocol = value,
            _ => {}
        }
    }
    let mut added = Vec::new();
    let mut add = |name, value| -> Result<HandleValue<'s>, ExnThrown> {
        let value = js::JSString::from_str(scope, value)?.to_jsval_throwing(scope)?;
        added.push(js::class::get_or_init_atom(scope, name)?);
        added.push(value);
        Ok(value)
    };
    if method.is_undefined() {
        method = add(c":method", "GET")?;
    }
    let host = given.get_property(scope, c"host")?;
    if crate::support::is_str(scope, method, c"CONNECT")? && protocol.is_undefined() {
        check_connect(
            !authority.is_undefined(),
            !scheme.is_undefined(),
            !path.is_undefined(),
        )?;
    } else {
        if authority.is_undefined() && host.is_undefined() {
            authority = add(c":authority", origin.0)?;
        }
        if scheme.is_undefined() {
            scheme = add(c":scheme", origin.1)?;
        }
        if path.is_undefined() {
            add(c":path", "/")?;
        }
    }
    let headers = if added.is_empty() {
        scope.root_object(given.as_non_null().ok_or(ExnThrown)?)
    } else {
        added.extend(elements);
        js::Array::with_contents(scope, &added)?.handle()
    };
    let headers = Object::from_handle(headers).ok_or(ExnThrown)?;
    let sensitive = headers::SENSITIVE_HEADERS.id(scope)?;
    let names = given.get_property_by_id(scope, sensitive)?;
    if !names.is_undefined() {
        headers.set_property_by_id(scope, sensitive, names)?;
    }
    Ok(RequestHeaders {
        list: headers::header_list(scope, headers, true, Pseudo::Any, strict)?,
        headers,
        raw: true,
        scheme,
        authority: if authority.is_undefined() {
            host
        } else {
            authority
        },
        method,
    })
}

/// The headers of the request `given`, an object.
fn request_headers<'s>(
    scope: &'s Scope<'_>,
    given: Option<Object<'_>>,
    origin: (&str, &str),
    strict: bool,
) -> Result<RequestHeaders<'s>, Thrown> {
    let headers = headers::copy_headers(scope, given)?;
    let has = |name| -> Result<bool, ExnThrown> {
        Ok(!headers.get_property(scope, name)?.is_undefined())
    };
    if !has(c":method")? {
        headers.set_property(scope, c":method", "GET")?;
    }
    let method = headers.get_property(scope, c":method")?;
    if crate::support::is_str(scope, method, c"CONNECT")? && !has(c":protocol")? {
        check_connect(has(c":authority")?, has(c":scheme")?, has(c":path")?)?;
    } else {
        if headers::authority(scope, headers)?.is_undefined() {
            headers.set_property(scope, c":authority", origin.0)?;
        }
        if !has(c":scheme")? {
            headers.set_property(scope, c":scheme", origin.1)?;
        }
        if !has(c":path")? {
            headers.set_property(scope, c":path", "/")?;
        }
    }
    Ok(RequestHeaders {
        list: headers::header_list(scope, headers, false, Pseudo::Any, strict)?,
        headers,
        raw: false,
        scheme: headers.get_property(scope, c":scheme")?,
        authority: headers::authority(scope, headers)?,
        method,
    })
}

/// Emit the deprecation warning of the `weight` option if `options` has it.
fn deprecate_weight(scope: &Scope<'_>, options: Object<'_>) -> Result<(), ExnThrown> {
    if options.get_property(scope, c"weight")?.is_undefined() {
        return Ok(());
    }
    let message = "Priority signaling has been deprecated as of RFC 9113.";
    crate::process::deprecate_once(scope, message, "DEP0194")
}

/// The value of the option `name`, or `None` if it is `undefined`.
fn option<'s>(
    scope: &'s Scope<'_>,
    options: Option<Object<'_>>,
    name: &'static std::ffi::CStr,
) -> Result<Option<HandleValue<'s>>, ExnThrown> {
    let Some(options) = options else {
        return Ok(None);
    };
    let value = options.get_property(scope, name)?;
    Ok((!value.is_undefined()).then_some(value))
}

/// `clientSession.request(headers, options)`.
pub(super) fn request<'s>(
    scope: &'s Scope<'_>,
    session: Object<'_>,
    given: HandleValue<'_>,
    options: HandleValue<'_>,
) -> Result<Object<'s>, Thrown> {
    let session_state = session::state_of(scope, session)?;
    // The state of the session is reported by the stream, so that code that retries a request
    // doesn't fail before the session's events.
    let error = {
        let data = session_state.data();
        if data.destroyed {
            Some(errors::invalid_session())
        } else if data.closed {
            Some(errors::goaway_session())
        } else {
            None
        }
    };
    session::update_timer(&session_state);
    let (authority, protocol, strict) = {
        let data = session_state.data();
        (
            data.authority.clone(),
            data.protocol.clone(),
            data.strict_single_values,
        )
    };
    let scheme = protocol.strip_suffix(':').unwrap_or(&protocol);
    let origin = (authority.as_str(), scheme);
    let object = Object::from_value(scope, given)
        .ok()
        .filter(|object| !object.is_callable());
    let headers = match object {
        Some(headers) if js::Array::as_array_or_array_proxy(scope, given)?.is_some() => {
            raw_request_headers(scope, headers, origin, strict)?
        }
        Some(headers) => request_headers(scope, Some(headers), origin, strict)?,
        None if given.is_undefined() => request_headers(scope, None, origin, strict)?,
        None => {
            let expected = "an instance of Object or Array";
            return Err(NodeError::invalid_arg_type(scope, "headers", expected, given).into());
        }
    };
    let options = headers::object_or_undefined(scope, options, "options", "of type object")?;
    if let Some(options) = options {
        deprecate_weight(scope, options)?;
    }
    if let Some(parent) = option(scope, options, c"parent")? {
        crate::errors::validate_number(scope, parent, "options.parent", 0.0)?;
    }
    for (name, label) in [
        (c"exclusive", "options.exclusive"),
        (c"silent", "options.silent"),
    ] {
        if let Some(value) = option(scope, options, name)? {
            crate::errors::validate_boolean(scope, value, label)?;
        }
    }
    let end_stream = match option(scope, options, c"endStream")? {
        Some(end) => crate::errors::validate_boolean(scope, end, "options.endStream")?,
        // Requests with these methods usually have no body.
        None => {
            let method = crate::errors::js_string(scope, headers.method)?;
            matches!(method.as_str(), "GET" | "HEAD" | "DELETE")
        }
    };
    let has_trailers = match options {
        Some(options) => truthy(scope, options, c"waitForTrailers")?,
        None => false,
    };
    let stream = client_stream_class::new_instance(scope)?;
    init_client(scope, stream, session)?;
    let state = state_of(scope, stream)?;
    let origin = format!(
        "{}://{}",
        crate::errors::js_string(scope, headers.scheme)?,
        crate::errors::js_string(scope, headers.authority)?
    );
    {
        let mut data = state.data_mut();
        let sent = if headers.raw {
            &mut data.raw_headers
        } else {
            &mut data.sent_headers
        };
        *sent = Some(Heap::from(headers.headers));
        data.origin = origin;
    }
    if end_stream {
        call(scope, stream, c"end")?;
    }
    state.data_mut().has_trailers = has_trailers;
    let signal = option(scope, options, c"signal")?;
    if let Some(signal) = signal.filter(|signal| js::conversion::to_boolean(*signal)) {
        crate::errors::validate_abort_signal(scope, signal, "options.signal")?;
        abort_with(scope, stream, Object::from_value(scope, signal)?)?;
    }
    if let Some(error) = error {
        let error = error.to_value(scope)?;
        js::jobs::queue_native_tick(scope, request_failed, stream, &[error])?;
    } else {
        state.data_mut().pending_request = Some(Box::new(PendingRequest {
            headers: headers.list,
            end_stream,
            has_trailers,
        }));
        if session_state.data().connecting() {
            session::request_on_connect(scope, session, stream)?;
        } else {
            start_request(scope, stream)?;
        }
    }
    if Topic::Http2ClientStreamCreated.is_active() {
        if let Some(sent) = sent_headers(scope, &state)? {
            publish_headers(scope, Topic::Http2ClientStreamCreated, stream, sent)?;
        }
    }
    Ok(stream)
}

/// Destroy `stream` once `signal` aborts.
fn abort_with(scope: &Scope<'_>, stream: Object<'_>, signal: Object<'_>) -> Result<(), Thrown> {
    let payload = [
        stream.to_jsval_throwing(scope)?,
        signal.to_jsval_throwing(scope)?,
    ];
    let payload = js::Array::with_contents(scope, &payload)?;
    let abort = Function::new_callback(scope, c"aborter", 0, abort_request, *payload)?;
    if truthy(scope, signal, c"aborted")? {
        let none = js::function::EmptyArgs;
        Function::call(scope, HandleValue::undefined(), *abort, none)?;
        return Ok(());
    }
    let signal = signal.to_jsval_throwing(scope)?;
    let abort = abort.to_jsval_throwing(scope)?;
    let disposable = crate::events_async::add_abort_listener(scope, signal, abort)?;
    let dispose = js::symbol::get_well_known_key(scope, js::native::SymbolCode::dispose);
    let dispose = disposable.get_property_by_id(scope, scope.root_id(dispose))?;
    let dispose = Object::from_jsval_throwing(scope, dispose, ())?;
    crate::events::listen(scope, stream, c"once", c"close", dispose)?;
    Ok(())
}

/// The listener of [`abort_with`], whose payload is an array of the stream and the signal.
fn abort_request(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let payload = js::function::cast_payload::<js::Object>(scope, payload);
    let stream = Object::from_jsval_throwing(scope, payload.get_element(scope, 0)?, ())?;
    let signal = Object::from_jsval_throwing(scope, payload.get_element(scope, 1)?, ())?;
    let reason = signal.get_property(scope, c"reason")?;
    let error = crate::errors::abort_error(scope, Some(reason))?;
    destroy(scope, stream, error)?;
    Ok(js::value::undefined())
}

/// The tick that destroys the stream, its payload, with the error that is its argument.
fn request_failed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = js::function::cast_payload::<js::Object>(scope, payload);
    destroy(scope, stream, args.get(0))?;
    Ok(js::value::undefined())
}

/// Send the request of `stream`, whose session is connected, unless the stream was destroyed.
pub(super) fn start_request(scope: &Scope<'_>, stream: Object<'_>) -> Result<(), ExnThrown> {
    let state = state_of(scope, stream)?;
    let request = state.data_mut().pending_request.take();
    let (Some(request), Some((session, session_state))) = (request, session_of(scope, &state)?)
    else {
        return Ok(());
    };
    let closed = {
        let data = session_state.data();
        if data.destroyed {
            return Ok(());
        }
        data.closed
    };
    if closed {
        let error = errors::goaway_session().to_value(scope)?;
        return destroy(scope, stream, error);
    }
    let result = match session_state.data_mut().engine.as_mut() {
        Some(engine) => engine.request(request.headers, request.end_stream, request.has_trailers),
        None => return Ok(()),
    };
    match result {
        Ok(id) => {
            activate(scope, stream, session, id)?;
            connection::schedule_write(scope, session)?;
            if Topic::Http2ClientStreamStart.is_active() {
                if let Some(sent) = sent_headers(scope, &state)? {
                    publish_headers(scope, Topic::Http2ClientStreamStart, stream, sent)?;
                }
            }
            Ok(())
        }
        Err(nghttp2::STREAM_ID_NOT_AVAILABLE) => {
            let error = errors::out_of_streams().to_value(scope)?;
            destroy(scope, stream, error)
        }
        Err(code) => {
            let error = errors::nghttp_error(scope, code, false)?;
            session::destroy(scope, session, error, None)
        }
    }
}
