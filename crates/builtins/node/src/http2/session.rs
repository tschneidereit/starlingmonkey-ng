// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `Http2Session` and its classes for servers and clients, ported from Node.js's
//! `lib/internal/http2/core.js`.
//!
//! A session's state is a [`SessionState`]: its [`Engine`], once its socket is connected, its
//! streams, and what Node.js's `Http2Session` keeps in JavaScript. [`super::connection`] moves
//! bytes between the engine and the socket, and handles the engine's events.

use std::collections::VecDeque;
use std::rc::Rc;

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
use super::engine::{code, Config, Engine, Padding, MAX_ALTSVC};
use super::errors;
use super::headers::object_or_undefined;
use super::served::ServedRequest;
use super::stream;
use super::timer::{self, IdleTimer};
use crate::errors::{
    validate_buffer, validate_function, validate_integer, validate_number, ErrorKind, NodeError,
    Thrown,
};
use crate::support::{emit_later, now_ms, truthy, Props};

/// The key of an accessor of sessions that returns the socket itself, as Node.js's internal
/// `kSocket` property is.
pub(crate) static K_SOCKET: js::symbol::CachedSymbol = js::symbol::CachedSymbol::new(c"socket");

/// A stream of a session.
#[js::must_root]
#[derive(core_runtime::Traceable)]
pub(super) struct OpenStream {
    #[no_trace]
    id: u32,
    stream: Heap<js::object::Object>,
}

/// A `PING` or `SETTINGS` frame that the peer didn't acknowledge yet.
#[js::must_root]
#[derive(core_runtime::Traceable)]
pub(super) struct Unacknowledged {
    callback: Option<Heap<js::object::Object>>,
    /// When the frame was queued, in milliseconds of the monotonic clock.
    #[no_trace]
    since: f64,
    /// The async context in which the callback is called.
    #[no_trace]
    context: Snapshot,
}

/// The state of an `Http2Session`.
#[core_runtime::jsclass(hidden)]
pub(crate) struct SessionState {
    /// Whether the session is a client's.
    #[no_trace]
    pub(super) client: bool,
    /// The protocol, from when the socket is connected until the session closed.
    #[no_trace]
    pub(super) engine: Option<Box<Engine>>,
    /// The request that the session serves, if the runtime's host received it.
    #[no_trace]
    pub(super) served: Option<Rc<ServedRequest>>,
    #[no_trace]
    pub(super) io: connection::Io,
    /// The async context in which the session was set up, in which its events are handled.
    #[no_trace]
    pub(super) context: Option<Snapshot>,
    /// Whether the session was set up on its socket.
    #[no_trace]
    ready: bool,
    #[no_trace]
    pub(super) closed: bool,
    #[no_trace]
    pub(super) destroyed: bool,
    #[no_trace]
    pub(super) destroy_code: u32,
    /// The error code and the last stream ID of the `GOAWAY` frame received last.
    #[no_trace]
    pub(super) goaway: Option<(u32, u32)>,
    /// The streams with an ID, in the order of their IDs.
    streams: Vec<OpenStream>,
    /// The streams that wait for the socket to connect, in the order of their creation.
    pending_streams: VecDeque<Heap<js::object::Object>>,
    /// The streams whose requests are sent once the socket is connected.
    waiting_requests: Vec<Heap<js::object::Object>>,
    /// The number of `SETTINGS` frames that weren't acknowledged, including those that wait for the
    /// socket to connect.
    #[no_trace]
    pending_acks: u32,
    pub(super) unacknowledged_settings: VecDeque<Unacknowledged>,
    pub(super) unacknowledged_pings: VecDeque<Unacknowledged>,
    /// The limits of these.
    #[no_trace]
    max_pings: usize,
    #[no_trace]
    max_settings: usize,
    /// The number of bytes written to the streams and not sent yet.
    #[no_trace]
    pub(super) write_queue: f64,
    #[no_trace]
    origin_set: Option<Vec<String>>,
    #[no_trace]
    max_origin_set_size: f64,
    #[no_trace]
    encrypted: Option<bool>,
    alpn_protocol: Option<Heap<Value>>,
    pub(super) socket: Option<Heap<js::object::Object>>,
    /// The socket that the session was detached from.
    pub(super) former_socket: Option<Heap<js::object::Object>>,
    /// The value of `socket`, once it was read.
    proxy: Option<Heap<js::object::Object>>,
    /// Whether the session was detached from its socket.
    #[no_trace]
    pub(super) detached: bool,
    pub(super) server: Option<Heap<js::object::Object>>,
    /// The values of `localSettings` and `remoteSettings`, until they change.
    pub(super) local_settings: Option<Heap<js::object::Object>>,
    pub(super) remote_settings: Option<Heap<js::object::Object>>,
    #[no_trace]
    pub(super) timer: IdleTimer,
    /// The host and port, and the protocol, such as `https:`, of a client's URL.
    #[no_trace]
    pub(super) authority: String,
    #[no_trace]
    pub(super) protocol: String,
    #[no_trace]
    pub(super) strict_single_values: bool,
    /// The options, until the session is set up.
    options: Option<Heap<js::object::Object>>,
    /// The error the session was destroyed with.
    close_error: Option<Heap<Value>>,
    /// The streams whose writes the write in progress completes, one entry for each write.
    pub(super) completing: Vec<Heap<js::object::Object>>,
    /// The function the socket calls once a write completed.
    pub(super) on_written: Option<Heap<js::object::Object>>,
}

#[core_runtime::jsmethods]
impl SessionState {}

impl SessionStateImpl {
    /// The code that the streams of a failed session close with.
    pub(super) fn failure_code(&self) -> u32 {
        match self.goaway {
            Some((code, _)) if code != code::NO_ERROR => code,
            _ => self.destroy_code,
        }
    }

    /// Whether the session is still connecting.
    pub(super) fn connecting(&self) -> bool {
        !self.ready
    }
}

/// The state of `session`.
pub(super) fn state_of<'s>(
    scope: &'s Scope<'_>,
    session: Object<'s>,
) -> Result<SessionState<'s>, ExnThrown> {
    http2_session_class::state_of(scope, session)
}

/// The stream `id` of `session`.
pub(super) fn find_stream<'s>(
    scope: &'s Scope<'_>,
    state: &SessionState<'_>,
    id: u32,
) -> Option<Object<'s>> {
    let data = state.data();
    let index = data
        .streams
        .binary_search_by_key(&id, |stream| stream.id)
        .ok()?;
    Some(data.streams[index].stream.get(scope))
}

/// Add `stream`, which waits for `session` to connect.
pub(super) fn add_pending_stream(state: &SessionState<'_>, stream: Object<'_>) {
    state
        .data_mut()
        .pending_streams
        .push_back(Heap::from(stream));
}

pub(super) fn remove_pending_stream(
    scope: &Scope<'_>,
    state: &SessionState<'_>,
    stream: Object<'_>,
) {
    let scope = &*scope.inner_scope();
    let mut data = state.data_mut();
    let index = data
        .pending_streams
        .iter()
        .position(|pending| pending.get(scope).handle().get() == stream.handle().get());
    if let Some(index) = index {
        data.pending_streams.remove(index);
    }
}

/// Give `stream` of `session` its ID.
pub(super) fn add_stream(scope: &Scope<'_>, state: &SessionState<'_>, id: u32, stream: Object<'_>) {
    remove_pending_stream(scope, state, stream);
    let mut data = state.data_mut();
    if let Err(index) = data.streams.binary_search_by_key(&id, |stream| stream.id) {
        data.streams.insert(
            index,
            OpenStream {
                id,
                stream: Heap::from(stream),
            },
        );
    }
}

pub(super) fn remove_stream(state: &SessionState<'_>, id: u32) {
    let mut data = state.data_mut();
    if let Ok(index) = data.streams.binary_search_by_key(&id, |stream| stream.id) {
        data.streams.remove(index);
    }
}

/// The streams with an ID, and those that wait for the session to connect.
fn all_streams<'s>(
    scope: &'s Scope<'_>,
    state: &SessionState<'_>,
) -> (Vec<Object<'s>>, Vec<Object<'s>>) {
    let data = state.data();
    let open = data
        .streams
        .iter()
        .map(|open| open.stream.get(scope))
        .collect();
    let pending = data
        .pending_streams
        .iter()
        .map(|stream| stream.get(scope))
        .collect();
    (open, pending)
}

/// Restart the idle timer of `session`.
pub(super) fn update_timer(state: &SessionState<'_>) {
    let mut data = state.data_mut();
    if !data.destroyed {
        data.timer.refresh();
    }
}

/// The options that configure the protocol of a session, as Node.js's `updateOptionsBuffer` reads
/// them.
fn engine_config(
    scope: &Scope<'_>,
    options: Object<'_>,
    client: bool,
) -> Result<(Config, usize, usize), Thrown> {
    let mut config = Config::new(!client);
    let number = |name| -> Result<Option<f64>, ExnThrown> {
        let value = options.get_property(scope, name)?;
        Ok(value.is_number().then(|| value.to_number()))
    };
    // Node.js stores the options in a `Uint32Array`.
    let uint = |name| -> Result<Option<u32>, ExnThrown> {
        Ok(number(name)?.map(|value| crate::support::to_int32(value) as u32))
    };
    let at_least_one = |name| -> Result<Option<u32>, ExnThrown> {
        Ok(number(name)?.map(|value| crate::support::to_int32(value.max(1.0)) as u32))
    };
    if let Some(size) = uint(c"maxDeflateDynamicTableSize")? {
        config.max_deflate_table = size as usize;
    }
    if let Some(streams) = uint(c"maxReservedRemoteStreams")? {
        config.max_reserved_streams = streams as usize;
    }
    if let Some(length) = uint(c"maxSendHeaderBlockLength")? {
        config.max_send_header_block = length as usize;
    }
    if let Some(streams) = uint(c"peerMaxConcurrentStreams")? {
        config.peer_max_concurrent_streams = streams;
    }
    config.padding = match uint(c"paddingStrategy")? {
        Some(1) => Padding::Aligned,
        Some(2) => Padding::Max,
        _ => Padding::None,
    };
    let pairs = uint(c"maxHeaderListPairs")?.unwrap_or(128) as usize;
    config.max_header_pairs = pairs.max(if client { 1 } else { 4 });
    let max_pings = uint(c"maxOutstandingPings")?.unwrap_or(10) as usize;
    let max_settings = at_least_one(c"maxOutstandingSettings")?.unwrap_or(10) as usize;
    if let Some(megabytes) = at_least_one(c"maxSessionMemory")? {
        config.max_session_memory = (megabytes as usize).saturating_mul(1_000_000);
    }
    if let Some(entries) = at_least_one(c"maxSettings")? {
        config.max_settings = entries as usize;
    }
    let rate = at_least_one(c"streamResetRate")?;
    let burst = at_least_one(c"streamResetBurst")?;
    if let (Some(rate), Some(burst)) = (rate, burst) {
        config.stream_resets = (u64::from(burst), u64::from(rate));
    }
    let strict = options.get_property(scope, c"strictFieldWhitespaceValidation")?;
    config.strict_whitespace = !crate::support::is_false(strict);
    let limit = |name| -> Result<Option<u32>, ExnThrown> {
        let value = number(name)?
            .filter(|value| value.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(value));
        Ok(value.map(|value| value as u32))
    };
    if let Some(frames) = limit(c"maxSessionInvalidFrames")? {
        config.max_invalid_frames = frames;
    }
    if let Some(streams) = limit(c"maxSessionRejectedStreams")? {
        config.max_rejected_streams = streams;
    }
    config.remote_custom_settings = super::settings::remote_custom_settings(
        scope,
        options.get_property(scope, c"remoteCustomSettings")?,
    )?;
    Ok((config, max_pings, max_settings))
}

/// `ERR_HTTP2_SOCKET_BOUND`.
fn socket_bound() -> NodeError {
    NodeError::new(
        ErrorKind::Error,
        "ERR_HTTP2_SOCKET_BOUND",
        "The socket is already bound to an Http2Session",
    )
}

/// Create a session with `options` on `socket`, a `net.Socket` or another duplex stream: a client's
/// session, or one of a server, which is `server` unless `performServerHandshake` creates the
/// session.
pub(super) fn create<'s>(
    scope: &'s Scope<'_>,
    options: Object<'_>,
    socket: Object<'_>,
    client: bool,
    server: Option<Object<'_>>,
) -> Result<Object<'s>, Thrown> {
    let existing = crate::net::js_stream::existing_socket(scope, socket)?;
    if crate::net::socket::consumer(scope, existing.unwrap_or(socket))?.is_some() {
        return Err(socket_bound().into());
    }
    let socket = if crate::net::socket::has_connection(scope, socket)? {
        scope.root_object(socket.as_non_null().ok_or(ExnThrown)?)
    } else {
        crate::net::js_stream::socket_over(scope, socket)?.handle()
    };
    let socket = Object::from_handle(socket).ok_or(ExnThrown)?;
    let session = new_session(scope, options, client, server)?;
    let state = state_of(scope, session)?;
    state.data_mut().socket = Some(Heap::from(socket));
    crate::net::socket::set_consumer(scope, socket, session)?;
    let on_error = Function::new_callback(scope, c"socketOnError", 1, socket_error, session)?;
    let on_close = Function::new_callback(scope, c"socketOnClose", 0, socket_closed, session)?;
    let listeners = [(c"error", *on_error), (c"close", *on_close)];
    crate::events::listen_all(scope, socket, &listeners)?;
    for name in [c"setNoDelay", c"disableRenegotiation"] {
        if crate::support::has_method(scope, socket, name)? {
            Function::call_by_name(scope, socket.handle(), name, js::function::EmptyArgs)?;
        }
    }
    let secure_connecting = truthy(scope, socket, c"secureConnecting")?;
    if truthy(scope, socket, c"connecting")? || secure_connecting {
        let event = if crate::tls::socket::tls_socket_class::try_state_of(scope, socket)?.is_some()
        {
            c"secureConnect"
        } else {
            c"connect"
        };
        let on_connect = Function::new_callback(scope, c"", 0, socket_connected, session)?;
        crate::events::listen(scope, socket, c"once", event, *on_connect)?;
    } else {
        set_up(scope, session, socket)?;
    }
    js::jobs::queue_native_tick(scope, read_buffered_tick, session, &[])?;
    Ok(session)
}

/// Create a session with the options `options` of `server` for `request`, which `socket` belongs to.
pub(super) fn create_served<'s>(
    scope: &'s Scope<'_>,
    options: Object<'_>,
    socket: Object<'_>,
    server: Object<'_>,
    request: Rc<ServedRequest>,
) -> Result<Object<'s>, Thrown> {
    let session = new_session(scope, options, false, Some(server))?;
    let state = state_of(scope, session)?;
    {
        let mut data = state.data_mut();
        data.socket = Some(Heap::from(socket));
        data.served = Some(request);
    }
    let on_close = Function::new_callback(scope, c"socketOnClose", 0, socket_closed, session)?;
    crate::events::listen(scope, socket, c"on", c"close", *on_close)?;
    set_up(scope, session, socket)?;
    Ok(session)
}

/// A new session with `options` that has no socket yet.
pub(super) fn new_session<'s>(
    scope: &'s Scope<'_>,
    options: Object<'_>,
    client: bool,
    server: Option<Object<'_>>,
) -> Result<Object<'s>, Thrown> {
    let session = if client {
        client_session_class::new_instance(scope)?
    } else {
        server_session_class::new_instance(scope)?
    };
    crate::events::event_emitter::init(scope, session, None)?;
    let strict = truthy(scope, options, c"strictSingleValueFields")?;
    let state = state_of(scope, session)?;
    let mut data = state.data_mut();
    data.client = client;
    data.options = Some(Heap::from(options));
    data.strict_single_values = strict;
    data.server = server.map(Heap::from);
    data.max_origin_set_size = 128.0;
    drop(data);
    if let Some(server) = server {
        super::server::add_session(scope, server, session)?;
    }
    Ok(session)
}

/// Send the request of `stream` once `session` is connected.
pub(super) fn request_on_connect(
    scope: &Scope<'_>,
    session: Object<'_>,
    stream: Object<'_>,
) -> Result<(), ExnThrown> {
    let state = state_of(scope, session)?;
    let first = {
        let mut data = state.data_mut();
        data.waiting_requests.push(Heap::from(stream));
        data.waiting_requests.len() == 1
    };
    if first {
        let start = crate::support::shared_function(scope, start_requests, 0)?;
        crate::events::listen(scope, session, c"once", c"connect", start)?;
    }
    Ok(())
}

/// The `connect` listener that sends the requests that waited for it.
fn start_requests(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = this_state(scope, &args)?;
    let streams: Vec<Object<'_>> = {
        let mut data = state.data_mut();
        let streams = data
            .waiting_requests
            .iter()
            .map(|stream| stream.get(scope))
            .collect();
        data.waiting_requests.clear();
        streams
    };
    for stream in streams {
        let scope = &*scope.inner_scope();
        match stream::state_of(scope, stream)?.context() {
            Some(context) => context.run(|| stream::start_request(scope, stream))?,
            None => stream::start_request(scope, stream)?,
        }
    }
    Ok(js::value::undefined())
}

/// Set a client's origin, which [`create`] doesn't know.
pub(super) fn set_origin(
    scope: &Scope<'_>,
    session: Object<'_>,
    authority: String,
    protocol: String,
    max_origin_set_size: f64,
) -> Result<(), ExnThrown> {
    let state = state_of(scope, session)?;
    let mut data = state.data_mut();
    data.authority = authority;
    data.protocol = protocol;
    data.max_origin_set_size = max_origin_set_size;
    Ok(())
}

/// The `connect` or `secureConnect` listener of the socket, whose payload is the session: set the
/// session up. The socket is destroyed with an exception thrown by that.
fn socket_connected(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = js::function::cast_payload::<js::Object>(scope, payload);
    let socket = crate::support::this_object(scope, &args)?;
    if let Err(thrown) = set_up(scope, session, socket) {
        thrown.throw(scope);
        let error = js::exception::take_pending(scope).ok_or(ExnThrown)?;
        Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
    }
    Ok(js::value::undefined())
}

/// Start the protocol of `session` on `socket`, which is connected, and send the settings of its
/// options, as Node.js's `setupHandle` does.
fn set_up(scope: &Scope<'_>, session: Object<'_>, socket: Object<'_>) -> Result<(), Thrown> {
    let state = state_of(scope, session)?;
    let connected = [
        session.to_jsval_throwing(scope)?,
        socket.to_jsval_throwing(scope)?,
    ];
    if state.data().destroyed {
        emit_later(scope, session, c"connect", &connected)?;
        return Ok(());
    }
    let (client, options) = {
        let mut data = state.data_mut();
        data.ready = true;
        data.context = Some(Snapshot::capture());
        (data.client, data.options.take_rooted(scope))
    };
    let options = match options {
        Some(options) => options,
        None => Object::new_plain(scope)?,
    };
    let (config, max_pings, max_settings) = engine_config(scope, options, client)?;
    let encrypted = truthy(scope, socket, c"encrypted")?;
    let served = state.data().served.is_some();
    let protocol = if encrypted && served {
        js::class::get_or_init_atom(scope, c"h2")?
    } else if encrypted {
        socket.get_property(scope, c"alpnProtocol")?
    } else {
        js::class::get_or_init_atom(scope, c"h2c")?
    };
    {
        let mut data = state.data_mut();
        data.engine = Some(Box::new(Engine::new(config)));
        data.max_pings = max_pings;
        data.max_settings = max_settings;
        data.encrypted = Some(encrypted);
        data.alpn_protocol = Some(Heap::from(protocol.get()));
    }
    let settings = options.get_property(scope, c"settings")?;
    let settings = match Object::from_value(scope, settings) {
        Ok(settings) if !settings.is_callable() => settings,
        _ => Object::new_plain(scope)?,
    };
    http2_session_class::settings(
        scope,
        session,
        Some(settings.to_jsval_throwing(scope)?),
        None,
    )?;
    if !client {
        let origins = options.get_property(scope, c"origins")?;
        if let Some(origins) = crate::support::array_elements(scope, origins)? {
            submit_origins(scope, session, &origins)?;
        }
    }
    emit_later(scope, session, c"connect", &connected)?;
    Ok(())
}

/// The tick callback of a new session, which is its payload: process what its socket read before
/// the session was created. A tick later, code had the chance to add listeners.
fn read_buffered_tick(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = js::function::cast_payload::<js::Object>(scope, payload);
    let state = state_of(scope, session)?;
    let socket = state.data().socket.get(scope);
    let Some(socket) = socket else {
        return Ok(js::value::undefined());
    };
    while socket.num(scope, c"readableLength")? > 0.0 {
        let none = js::function::EmptyArgs;
        let chunk = Function::call_by_name(scope, socket.handle(), c"read", none)?;
        let Some(view) = js::ArrayBufferView::from_value(scope, chunk) else {
            break;
        };
        let bytes = view.copy_bytes(scope)?;
        connection::received(scope, session, bytes, false)?;
    }
    connection::resume_reading(scope, session)?;
    Ok(js::value::undefined())
}

/// The `error` listener of the socket, whose payload is the session: destroy the session with the
/// error, or without one for a connection that the peer reset after a `GOAWAY` frame.
fn socket_error(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = js::function::cast_payload::<js::Object>(scope, payload);
    let (detached, goaway) = {
        let state = state_of(scope, session)?;
        let data = state.data();
        (data.detached, data.goaway.is_some())
    };
    if detached {
        return Ok(js::value::undefined());
    }
    let error = args.get(0);
    if goaway {
        if let Ok(object) = Object::from_value(scope, error) {
            let code = object.get_property(scope, c"code")?;
            if crate::support::is_str(scope, code, c"ECONNRESET")? {
                destroy(scope, session, HandleValue::undefined(), None)?;
                return Ok(js::value::undefined());
            }
        }
    }
    destroy(scope, session, error, None)?;
    Ok(js::value::undefined())
}

/// The `close` listener of the socket, whose payload is the session: close the streams and the
/// session.
fn socket_closed(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = js::function::cast_payload::<js::Object>(scope, payload);
    let state = state_of(scope, session)?;
    if state.data().detached {
        return Ok(js::value::undefined());
    }
    // A write in progress was cancelled with the socket.
    connection::write_cancelled(scope, session)?;
    let error = if state.data().connecting() {
        NodeError::new(ErrorKind::Error, "ERR_SOCKET_CLOSED", "Socket is closed").to_value(scope)?
    } else {
        HandleValue::undefined()
    };
    let (open, pending) = all_streams(scope, &state);
    for stream in open.into_iter().chain(pending) {
        let cancel = scope.root_value(js::value::from_f64(f64::from(code::CANCEL)));
        Function::call_by_name(scope, stream.handle(), c"close", &[cancel])?;
    }
    Function::call_by_name(scope, session.handle(), c"close", js::function::EmptyArgs)?;
    close_session(scope, session, code::NO_ERROR, error)?;
    Ok(js::value::undefined())
}

/// Destroy `session` with `error`, which can be `undefined`, and `code`, as its `destroy` does.
pub(super) fn destroy(
    scope: &Scope<'_>,
    session: Object<'_>,
    error: HandleValue<'_>,
    code: Option<u32>,
) -> Result<(), ExnThrown> {
    let mut args = vec![scope.root_value(error.get())];
    if let Some(code) = code {
        args.push(scope.root_value(js::value::from_f64(f64::from(code))));
    }
    Function::call_by_name(scope, session.handle(), c"destroy", &args)?;
    Ok(())
}

/// Destroy the streams of `session`, and end its connection with `code`. The session emits `error`,
/// if `error` isn't `undefined`, and `close` once the socket closed.
fn close_session(
    scope: &Scope<'_>,
    session: Object<'_>,
    code: u32,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let state = state_of(scope, session)?;
    {
        let mut data = state.data_mut();
        if data.destroyed && data.close_error.is_some() {
            return Ok(());
        }
        data.destroyed = true;
        data.destroy_code = code;
        data.close_error = Some(Heap::from(error.get()));
    }
    timer::stop(scope, session)?;
    session.set_property(scope, c"timeout", 0)?;
    remove_listeners(scope, session, c"timeout")?;
    let (open, pending) = all_streams(scope, &state);
    if !(open.is_empty() && pending.is_empty()) {
        let cancel = errors::stream_cancel(scope, error)?;
        for stream in pending {
            Function::call_by_name(scope, stream.handle(), c"destroy", &[cancel])?;
        }
        for stream in open {
            Function::call_by_name(scope, stream.handle(), c"destroy", &[error])?;
        }
    }
    let socket = state.data().socket.get(scope);
    let has_engine = state.data().engine.is_some();
    match socket.filter(|_| has_engine) {
        Some(socket) => {
            let socket_closed = truthy(scope, socket, c"destroyed")?;
            connection::close(scope, session, code, socket_closed)
        }
        None => finish_close(scope, session),
    }
}

/// Remove the listeners of `event` from `emitter`.
pub(super) fn remove_listeners(
    scope: &Scope<'_>,
    emitter: Object<'_>,
    event: &'static std::ffi::CStr,
) -> Result<(), ExnThrown> {
    let event = js::class::get_or_init_atom(scope, event)?;
    Function::call_by_name(scope, emitter.handle(), c"removeAllListeners", &[event])?;
    Ok(())
}

/// Detach `session` from its socket, whose connection ended, and end the socket. The session emits
/// `close` once the socket closed.
pub(super) fn finish_close(scope: &Scope<'_>, session: Object<'_>) -> Result<(), ExnThrown> {
    let state = state_of(scope, session)?;
    let (socket, server, closed) = {
        let mut data = state.data_mut();
        if std::mem::replace(&mut data.detached, true) {
            return Ok(());
        }
        data.engine = None;
        data.proxy = None;
        (
            data.socket.take_rooted(scope),
            data.server.get(scope),
            data.closed,
        )
    };
    state.data_mut().former_socket = socket.map(Heap::from);
    if let Some(server) = server {
        super::server::remove_session(scope, server, session)?;
    }
    let served = state.data_mut().served.take();
    if let Some(served) = &served {
        super::served::detached(scope, session, served)?;
    }
    let open = match socket {
        // The host manages the connection of a served request.
        Some(socket) if served.is_none() && !truthy(scope, socket, c"destroyed")? => socket,
        _ => return js::jobs::queue_native_tick(scope, emit_close, session, &[]),
    };
    let on_close = Function::new_callback(scope, c"", 0, emit_close, session)?;
    crate::events::listen(scope, open, c"on", c"close", *on_close)?;
    if closed {
        // Reading detects that the peer closes the connection.
        Function::call_by_name(scope, open.handle(), c"resume", js::function::EmptyArgs)?;
    }
    let on_end = Function::new_callback(scope, c"", 0, socket_ended, session)?;
    Function::call_by_name(scope, open.handle(), c"end", &[*on_end])?;
    Ok(())
}

/// The callback of the socket's `end`, whose payload is the session: destroy the socket of a
/// session that was destroyed.
fn socket_ended(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = js::function::cast_payload::<js::Object>(scope, payload);
    if state_of(scope, session)?.data().closed {
        return Ok(js::value::undefined());
    }
    let destroy = crate::support::shared_function(scope, destroy_socket, 1)?;
    let args = [session.to_jsval_throwing(scope)?];
    crate::timers::create_immediate(scope, destroy.to_jsval_throwing(scope)?, &args)?;
    Ok(js::value::undefined())
}

/// The immediate that destroys the socket that the session, its argument, was detached from, with the
/// error of the session.
fn destroy_socket(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = Object::from_jsval_throwing(scope, args.get(0), ())?;
    let error = close_error(scope, session)?;
    let socket = state_of(scope, session)?.data().former_socket.get(scope);
    if let Some(socket) = socket {
        let error = error.unwrap_or(HandleValue::undefined());
        Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
    }
    Ok(js::value::undefined())
}

/// The tick callback and `close` listener whose payload is a session that was destroyed: emit
/// `error` if it has one, and `close`.
fn emit_close(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = js::function::cast_payload::<js::Object>(scope, payload);
    let error = close_error(scope, session)?;
    if let Some(error) = error.filter(|error| js::conversion::to_boolean(*error)) {
        crate::events::emit(scope, session, c"error", &[error])?;
    }
    crate::events::emit(scope, session, c"close", &[])?;
    Ok(js::value::undefined())
}

/// The error that `session` was destroyed with.
fn close_error<'s>(
    scope: &'s Scope<'_>,
    session: Object<'_>,
) -> Result<Option<HandleValue<'s>>, ExnThrown> {
    let state = state_of(scope, session)?;
    let data = state.data();
    Ok(data.close_error.as_ref().map(|error| error.get(scope)))
}

/// Destroy `session` once it was closed and has no streams and nothing to send anymore.
pub(super) fn maybe_destroy(scope: &Scope<'_>, session: Object<'_>) -> Result<(), ExnThrown> {
    let finished = {
        let state = state_of(scope, session)?;
        let mut data = state.data_mut();
        let idle = data.closed
            && !data.destroyed
            && data.streams.is_empty()
            && data.pending_streams.is_empty();
        idle && !data
            .engine
            .as_mut()
            .is_some_and(|engine| engine.wants_read() || engine.wants_write())
    };
    if finished {
        destroy(scope, session, HandleValue::undefined(), None)?;
    }
    Ok(())
}

/// The origins the session's server is authoritative for, starting with the one of the socket.
pub(super) fn origin_set(
    scope: &Scope<'_>,
    state: &SessionState<'_>,
) -> Result<Vec<String>, ExnThrown> {
    if let Some(origins) = &state.data().origin_set {
        return Ok(origins.clone());
    }
    let mut origins = Vec::new();
    let socket = state.data().socket.get(scope);
    if let Some(socket) = socket {
        let name = socket.get_property(scope, c"servername")?;
        let host = if name.is_null() || crate::support::is_false(name) {
            let address =
                crate::errors::js_string(scope, socket.get_property(scope, c"remoteAddress")?)?;
            if crate::net::is_ipv6(&address) {
                format!("[{address}]")
            } else {
                address
            }
        } else {
            crate::errors::js_string(scope, name)?
        };
        let port = socket.get_property(scope, c"remotePort")?;
        let port = if port.is_null_or_undefined() {
            String::new()
        } else {
            format!(":{}", crate::errors::js_string(scope, port)?)
        };
        origins.push(url_origin(&format!("https://{host}{port}")).unwrap_or_default());
    }
    state.data_mut().origin_set = Some(origins.clone());
    Ok(origins)
}

/// The serialized origin of `url`, `null` for one without an origin, or `None` for an invalid URL.
fn url_origin(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    Some(url.origin().ascii_serialization())
}

/// Add `origins`, which an `ORIGIN` frame contained, to the origins of a client's `session`, and
/// emit `origin`.
pub(super) fn add_origins(
    scope: &Scope<'_>,
    session: Object<'_>,
    origins: Vec<Vec<u8>>,
) -> Result<(), ExnThrown> {
    let state = state_of(scope, session)?;
    if state.data().encrypted != Some(true) || state.data().destroyed {
        return Ok(());
    }
    let mut set = origin_set(scope, &state)?;
    let limit = state.data().max_origin_set_size;
    let mut names = Vec::with_capacity(origins.len());
    for origin in origins {
        if set.len() as f64 >= limit {
            let error = NodeError::new(
                ErrorKind::Error,
                "ERR_HTTP2_TOO_MANY_ORIGINS",
                format!(
                    "The server sent more ORIGIN frames than the allowed number of {}",
                    crate::errors::number_to_string(limit)
                ),
            )
            .to_value(scope)?;
            return destroy(scope, session, error, None);
        }
        let origin: String = origin.iter().map(|&byte| char::from(byte)).collect();
        if !set.contains(&origin) {
            set.push(origin.clone());
        }
        names.push(origin);
    }
    state.data_mut().origin_set = Some(set);
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let names = js::Array::with_contents(scope, &names)?.to_jsval_throwing(scope)?;
    crate::events::emit(scope, session, c"origin", &[names])?;
    Ok(())
}

/// Remove `origin` from the origins of a client's session, whose server isn't authoritative for
/// it.
pub(super) fn remove_origin(
    scope: &Scope<'_>,
    state: &SessionState<'_>,
    origin: &str,
) -> Result<(), ExnThrown> {
    let mut origins = origin_set(scope, state)?;
    origins.retain(|known| known != origin);
    state.data_mut().origin_set = Some(origins);
    Ok(())
}

/// Send the settings `args[0]` of the session `payload`, which counted them already, and call
/// `args[1]` once the peer acknowledged them.
fn submit_settings(
    scope: &Scope<'_>,
    session: Object<'_>,
    settings: Object<'_>,
    callback: Option<Object<'_>>,
) -> Result<(), Thrown> {
    let state = state_of(scope, session)?;
    if state.data().destroyed {
        return Ok(());
    }
    update_timer(&state);
    let entries = super::settings::entries(scope, settings)?;
    let full = {
        let data = state.data();
        data.unacknowledged_settings.len() >= data.max_settings
    };
    if full {
        {
            let mut data = state.data_mut();
            data.pending_acks -= 1;
            data.local_settings = None;
        }
        if let Some(callback) = callback {
            let error = NodeError::new(
                ErrorKind::Error,
                "ERR_HTTP2_SETTINGS_CANCEL",
                "HTTP2 session settings canceled",
            )
            .to_value(scope)?;
            Function::call(scope, HandleValue::undefined(), callback, &[error])?;
        }
        let error = NodeError::new(
            ErrorKind::Error,
            "ERR_HTTP2_MAX_PENDING_SETTINGS_ACK",
            "Maximum number of pending settings acknowledgements",
        )
        .to_value(scope)?;
        destroy(scope, session, error, None)?;
        return Ok(());
    }
    {
        let mut data = state.data_mut();
        data.unacknowledged_settings.push_back(Unacknowledged {
            callback: callback.map(Heap::from),
            since: now_ms(),
            context: Snapshot::capture(),
        });
        if let Some(engine) = data.engine.as_mut() {
            engine.settings(entries);
        }
    }
    connection::schedule_write(scope, session)?;
    Ok(())
}

/// The `connect` listener that sends settings, whose payload is an array of the settings and the
/// callback.
fn deferred_settings(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = crate::support::this_object(scope, &args)?;
    let payload = js::function::cast_payload::<js::Object>(scope, payload);
    let settings = Object::from_jsval_throwing(scope, payload.get_element(scope, 0)?, ())?;
    let callback = Object::from_value(scope, payload.get_element(scope, 1)?).ok();
    submit_settings(scope, session, settings, callback).map_err(|thrown| thrown.throw(scope))?;
    Ok(js::value::undefined())
}

/// Restart the idle timer of `session` because of a frame of the peer. Returns `false` if the
/// session was destroyed, so the frame is ignored.
fn is_active(state: &SessionState<'_>) -> bool {
    update_timer(state);
    !state.data().destroyed
}

/// The settings of the peer of `session` changed: emit `remoteSettings`.
pub(super) fn settings_received(scope: &Scope<'_>, session: Object<'_>) -> Result<(), ExnThrown> {
    let state = state_of(scope, session)?;
    if !is_active(&state) {
        return Ok(());
    }
    state.data_mut().remote_settings = None;
    if has_listeners(scope, session, c"remoteSettings")? {
        let settings = remote_settings(scope, &state)?.to_jsval_throwing(scope)?;
        crate::events::emit(scope, session, c"remoteSettings", &[settings])?;
    }
    Ok(())
}

fn has_listeners(
    scope: &Scope<'_>,
    session: Object<'_>,
    event: &'static std::ffi::CStr,
) -> Result<bool, ExnThrown> {
    let event = js::class::get_or_init_atom(scope, event)?;
    Ok(crate::events::listener_count(scope, session, event)? > 0.0)
}

/// The peer sent a `PING` frame with `payload`: emit `ping`.
pub(super) fn ping_received(
    scope: &Scope<'_>,
    session: Object<'_>,
    payload: [u8; 8],
) -> Result<(), ExnThrown> {
    if !has_listeners(scope, session, c"ping")? || !is_active(&state_of(scope, session)?) {
        return Ok(());
    }
    let payload = crate::buffer::buffer_from_vec(scope, payload.to_vec())?;
    let payload = payload.to_jsval_throwing(scope)?;
    crate::events::emit(scope, session, c"ping", &[payload])?;
    Ok(())
}

/// The peer sent an `ALTSVC` frame: emit `altsvc`.
pub(super) fn altsvc_received(
    scope: &Scope<'_>,
    session: Object<'_>,
    id: u32,
    origin: &[u8],
    value: &[u8],
) -> Result<(), ExnThrown> {
    if !has_listeners(scope, session, c"altsvc")? || !is_active(&state_of(scope, session)?) {
        return Ok(());
    }
    let args = [
        js::JSString::from_latin1(scope, value)?.to_jsval_throwing(scope)?,
        js::JSString::from_latin1(scope, origin)?.to_jsval_throwing(scope)?,
        scope.root_value(js::value::from_f64(f64::from(id))),
    ];
    crate::events::emit(scope, session, c"altsvc", &args)?;
    Ok(())
}

/// The peer sent a `GOAWAY` frame: emit `goaway`, and close the session, or destroy it for an error
/// code.
pub(super) fn goaway_received(
    scope: &Scope<'_>,
    session: Object<'_>,
    code: u32,
    last_stream: u32,
    data: Vec<u8>,
) -> Result<(), ExnThrown> {
    let state = state_of(scope, session)?;
    if state.data().destroyed {
        return Ok(());
    }
    state.data_mut().goaway = Some((code, last_stream));
    let data = if data.is_empty() {
        HandleValue::undefined()
    } else {
        crate::buffer::buffer_from_vec(scope, data)?.to_jsval_throwing(scope)?
    };
    let args = [
        scope.root_value(js::value::from_f64(f64::from(code))),
        scope.root_value(js::value::from_f64(f64::from(last_stream))),
        data,
    ];
    crate::events::emit(scope, session, c"goaway", &args)?;
    if code == code::NO_ERROR {
        Function::call_by_name(scope, session.handle(), c"close", js::function::EmptyArgs)?;
        return Ok(());
    }
    let error = errors::session_error(f64::from(code)).to_value(scope)?;
    destroy(scope, session, error, Some(code::NO_ERROR))
}

/// Call the callbacks of the `PING` frames that weren't acknowledged with an error, in immediates.
pub(super) fn cancel_pings(scope: &Scope<'_>, session: Object<'_>) -> Result<(), ExnThrown> {
    let state = state_of(scope, session)?;
    while let Some(ping) = take_ping(scope, &state) {
        let error = ping_cancel(scope)?;
        let callback = ping.callback.to_jsval_throwing(scope)?;
        let context = ping.context;
        context.run(|| crate::timers::create_immediate(scope, callback, &[error]))?;
    }
    Ok(())
}

/// The peer acknowledged the oldest settings of `session`: call their callback, and emit
/// `localSettings`.
pub(super) fn settings_acknowledged(
    scope: &Scope<'_>,
    session: Object<'_>,
) -> Result<(), ExnThrown> {
    let state = state_of(scope, session)?;
    let (callback, since, context) = {
        let mut data = state.data_mut();
        data.pending_acks = data.pending_acks.saturating_sub(1);
        data.local_settings = None;
        let Some(settings) = data.unacknowledged_settings.front_mut() else {
            return Ok(());
        };
        let context = settings.context.clone();
        let taken = (
            settings.callback.take_rooted(scope),
            settings.since,
            context,
        );
        data.unacknowledged_settings.pop_front();
        taken
    };
    let settings = local_settings(scope, &state)?.to_jsval_throwing(scope)?;
    if let Some(callback) = callback {
        let duration = scope.root_value(js::value::from_f64(now_ms() - since));
        let args = [HandleValue::null(), settings, duration];
        context.run(|| Function::call(scope, HandleValue::undefined(), callback, &args))?;
    }
    crate::events::emit(scope, session, c"localSettings", &[settings])?;
    Ok(())
}

/// Call `callback`, the callback of a `PING` frame sent at `since`, with the payload of its
/// acknowledgement, or `ERR_HTTP2_PING_CANCEL` for `None`.
pub(super) fn ping_done(
    scope: &Scope<'_>,
    callback: Object<'_>,
    since: f64,
    payload: Option<[u8; 8]>,
) -> Result<(), ExnThrown> {
    let undefined = HandleValue::undefined();
    match payload {
        Some(payload) => {
            let duration = scope.root_value(js::value::from_f64(now_ms() - since));
            let payload = crate::buffer::buffer_from_vec(scope, payload.to_vec())?;
            let args = [
                HandleValue::null(),
                duration,
                payload.to_jsval_throwing(scope)?,
            ];
            Function::call(scope, undefined, callback, &args)?;
        }
        None => {
            Function::call(scope, undefined, callback, &[ping_cancel(scope)?])?;
        }
    }
    Ok(())
}

fn ping_cancel<'s>(scope: &'s Scope<'_>) -> Result<HandleValue<'s>, ExnThrown> {
    NodeError::new(
        ErrorKind::Error,
        "ERR_HTTP2_PING_CANCEL",
        "HTTP2 ping cancelled",
    )
    .to_value(scope)
}

/// A `PING` frame that was acknowledged or cancelled.
pub(super) struct Ping<'s> {
    pub(super) callback: Object<'s>,
    /// When the frame was queued, in milliseconds of the monotonic clock.
    pub(super) since: f64,
    /// The async context in which `callback` is called.
    pub(super) context: Snapshot,
}

/// Take the oldest `PING` frame of `session` that wasn't acknowledged.
pub(super) fn take_ping<'s>(scope: &'s Scope<'_>, state: &SessionState<'_>) -> Option<Ping<'s>> {
    let mut data = state.data_mut();
    let ping = data.unacknowledged_pings.front_mut()?;
    let callback = ping.callback.take_rooted(scope);
    let (since, context) = (ping.since, ping.context.clone());
    data.unacknowledged_pings.pop_front();
    Some(Ping {
        callback: callback?,
        since,
        context,
    })
}

/// `session.localSettings`.
fn local_settings<'s>(
    scope: &'s Scope<'_>,
    state: &SessionState<'_>,
) -> Result<Object<'s>, ExnThrown> {
    let cached = state.data().local_settings.get(scope);
    if let Some(settings) = cached {
        return Ok(settings);
    }
    let settings = state
        .data_mut()
        .engine
        .as_mut()
        .map(|engine| engine.local_settings().clone());
    let Some(settings) = settings else {
        return Object::new_plain(scope);
    };
    let settings = super::settings::to_object(scope, &settings, false)?;
    state.data_mut().local_settings = Some(Heap::from(settings));
    Ok(settings)
}

/// `session.remoteSettings`.
pub(super) fn remote_settings<'s>(
    scope: &'s Scope<'_>,
    state: &SessionState<'_>,
) -> Result<Object<'s>, ExnThrown> {
    let cached = state.data().remote_settings.get(scope);
    if let Some(settings) = cached {
        return Ok(settings);
    }
    let settings = state
        .data_mut()
        .engine
        .as_mut()
        .map(|engine| engine.remote_settings().clone());
    let Some(settings) = settings else {
        return Object::new_plain(scope);
    };
    let settings = super::settings::to_object(scope, &settings, false)?;
    state.data_mut().remote_settings = Some(Heap::from(settings));
    Ok(settings)
}

/// Send a `GOAWAY` frame with `opaque_data`.
fn submit_goaway(
    scope: &Scope<'_>,
    session: Object<'_>,
    code: f64,
    last_stream: f64,
    data: Vec<u8>,
) -> Result<(), ExnThrown> {
    let state = state_of(scope, session)?;
    if state.data().destroyed {
        return Ok(());
    }
    update_timer(&state);
    {
        let mut session_data = state.data_mut();
        session_data.io.goaway_submitted();
        let code = crate::support::to_int32(code) as u32;
        let last_stream = crate::support::to_int32(last_stream).max(0) as u32;
        if let Some(engine) = session_data.engine.as_mut() {
            engine.goaway(code, last_stream, data);
        }
    }
    connection::schedule_write(scope, session)
}

/// The `connect` listener that sends a `GOAWAY` frame, whose payload is an array of its error code,
/// last stream ID and data.
fn deferred_goaway(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = crate::support::this_object(scope, &args)?;
    let payload = js::function::cast_payload::<js::Object>(scope, payload);
    let code = payload.get_element(scope, 0)?.to_number();
    let last_stream = payload.get_element(scope, 1)?.to_number();
    let data = match js::ArrayBufferView::from_value(scope, payload.get_element(scope, 2)?) {
        Some(view) => view.copy_bytes(scope)?,
        None => Vec::new(),
    };
    submit_goaway(scope, session, code, last_stream, data)?;
    Ok(js::value::undefined())
}

/// Send an `ORIGIN` frame with `origins`, URLs or objects with an `origin`.
fn submit_origins(
    scope: &Scope<'_>,
    session: Object<'_>,
    origins: &[HandleValue<'_>],
) -> Result<(), Thrown> {
    let state = state_of(scope, session)?;
    if state.data().destroyed {
        return Err(errors::invalid_session().into());
    }
    if origins.is_empty() {
        return Ok(());
    }
    let mut names = Vec::with_capacity(origins.len());
    let mut length = 0;
    for &origin in origins {
        let name = if origin.is_string() {
            let url = String::from_jsval(scope, origin, ())?;
            parse_origin(scope, &url)?
        } else {
            let origin = match Object::from_value(scope, origin) {
                Ok(object) if !object.is_callable() => object.get_property(scope, c"origin")?,
                _ => scope.root_value(origin.get()),
            };
            crate::errors::validate_string(scope, origin, "origin")?
        };
        if name == "null" {
            return Err(NodeError::new(
                ErrorKind::TypeError,
                "ERR_HTTP2_INVALID_ORIGIN",
                "HTTP/2 ORIGIN frames require a valid origin",
            )
            .into());
        }
        length += name.len();
        names.push(name.into_bytes());
    }
    if length > MAX_ALTSVC {
        return Err(NodeError::new(
            ErrorKind::TypeError,
            "ERR_HTTP2_ORIGIN_LENGTH",
            "HTTP/2 ORIGIN frames are limited to 16382 bytes",
        )
        .into());
    }
    if let Some(engine) = state.data_mut().engine.as_mut() {
        engine.origins(names);
    }
    connection::schedule_write(scope, session)?;
    Ok(())
}

/// The origin of the URL `url`, or `ERR_INVALID_URL`.
fn parse_origin(scope: &Scope<'_>, url: &str) -> Result<String, Thrown> {
    match url_origin(url) {
        Some(origin) => Ok(origin),
        None => {
            let class = js::class::class_constructor::<web_url::url::URLImpl>(scope)?;
            // The constructor throws the error that Node.js throws.
            Function::construct(scope, class, &[url.to_jsval_throwing(scope)?])?;
            Ok("null".into())
        }
    }
}

/// `session._onTimeout()` and `stream._onTimeout()` for the state of the session and the bytes that
/// `target`, the session or a stream, has queued: emit `timeout`, unless writes are in progress.
pub(super) fn on_timeout(
    scope: &Scope<'_>,
    target: Object<'_>,
    state: &SessionState<'_>,
    queued: f64,
) -> Result<bool, ExnThrown> {
    let writing = queued > 0.0 && state.data_mut().io.sent_since_last_timeout();
    if writing {
        return Ok(true);
    }
    crate::events::emit(scope, target, c"timeout", &[])?;
    Ok(false)
}

/// The `this` of an accessor as a session's state.
fn this_state<'s>(
    scope: &'s Scope<'_>,
    args: &CallbackArgs<'_>,
) -> Result<SessionState<'s>, ExnThrown> {
    state_of(scope, crate::support::this_object(scope, args)?)
}

fn get_encrypted(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let encrypted = this_state(scope, &args)?.data().encrypted;
    Ok(encrypted.map_or(js::value::undefined(), js::value::from_bool))
}

fn get_alpn_protocol(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let protocol = this_state(scope, &args)?
        .data()
        .alpn_protocol
        .as_ref()
        .map(|protocol| protocol.get(scope));
    Ok(protocol.map_or(js::value::undefined(), |protocol| protocol.get()))
}

fn get_origin_set(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = this_state(scope, &args)?;
    if state.data().encrypted != Some(true) || state.data().destroyed {
        return Ok(js::value::undefined());
    }
    let origins = origin_set(scope, &state)?;
    let origins: Vec<&str> = origins.iter().map(String::as_str).collect();
    js::Array::with_contents(scope, &origins)?.to_jsval_raw_throwing(scope)
}

fn get_connecting(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let connecting = this_state(scope, &args)?.data().connecting();
    Ok(js::value::from_bool(connecting))
}

fn get_closed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let closed = this_state(scope, &args)?.data().closed;
    Ok(js::value::from_bool(closed))
}

fn get_destroyed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let destroyed = this_state(scope, &args)?.data().destroyed;
    Ok(js::value::from_bool(destroyed))
}

fn get_type(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let client = this_state(scope, &args)?.data().client;
    Ok(js::value::from_i32(i32::from(client)))
}

fn get_goaway_code(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let goaway = this_state(scope, &args)?.data().goaway;
    Ok(js::value::from_f64(f64::from(
        goaway.map_or(0, |(code, _)| code),
    )))
}

fn get_goaway_last_stream_id(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let goaway = this_state(scope, &args)?.data().goaway;
    Ok(js::value::from_f64(f64::from(
        goaway.map_or(0, |(_, id)| id),
    )))
}

fn get_pending_settings_ack(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let pending = this_state(scope, &args)?.data().pending_acks > 0;
    Ok(js::value::from_bool(pending))
}

fn get_state(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let info = {
        let state = this_state(scope, &args)?;
        let mut data = state.data_mut();
        let destroyed = data.destroyed;
        data.engine
            .as_mut()
            .filter(|_| !destroyed)
            .map(|engine| engine.info())
    };
    let object = Object::new_plain(scope)?;
    if let Some(info) = info {
        for (name, value) in [
            (
                c"effectiveLocalWindowSize",
                info.effective_local_window_size as f64,
            ),
            (
                c"effectiveRecvDataLength",
                info.effective_received_length as f64,
            ),
            (c"nextStreamID", f64::from(info.next_stream_id)),
            (c"localWindowSize", info.local_window_size as f64),
            (c"lastProcStreamID", f64::from(info.last_processed_stream)),
            (c"remoteWindowSize", info.remote_window_size as f64),
            (c"outboundQueueSize", info.outbound_queue_size as f64),
            (c"deflateDynamicTableSize", info.deflate_table_size as f64),
            (c"inflateDynamicTableSize", info.inflate_table_size as f64),
        ] {
            object.set_property(scope, name, value)?;
        }
    }
    object.to_jsval_raw_throwing(scope)
}

fn get_local_settings(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    local_settings(scope, &this_state(scope, &args)?)?.to_jsval_raw_throwing(scope)
}

fn get_remote_settings(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    remote_settings(scope, &this_state(scope, &args)?)?.to_jsval_raw_throwing(scope)
}

/// `session.socket`: a `Proxy` of the session that forwards to the socket.
fn get_socket(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = crate::support::this_object(scope, &args)?;
    let state = state_of(scope, session)?;
    let proxy = state.data().proxy.get(scope);
    if let Some(proxy) = proxy {
        return proxy.to_jsval_raw_throwing(scope);
    }
    if state.data().detached {
        return Ok(js::value::undefined());
    }
    let proxy = super::proxy::session_socket(scope, session)?;
    state.data_mut().proxy = Some(Heap::from(proxy));
    proxy.to_jsval_raw_throwing(scope)
}

/// `session[kSocket]`.
fn get_own_socket(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = this_state(scope, &args)?.data().socket.get(scope);
    match socket {
        Some(socket) => socket.to_jsval_raw_throwing(scope),
        None => Ok(js::value::undefined()),
    }
}

fn get_server(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let server = this_state(scope, &args)?.data().server.get(scope);
    match server {
        Some(server) => server.to_jsval_raw_throwing(scope),
        None => Ok(js::value::undefined()),
    }
}

/// The function `Http2Session.prototype[Symbol.for('nodejs.rejection')]`: destroy the stream of a
/// `stream` event, or the session for another event, with the rejection reason of the listener.
fn capture_rejection(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let target = if crate::support::is_str(scope, args.get(1), c"stream")? {
        Object::from_jsval_throwing(scope, args.get(2), ())?
    } else {
        crate::support::this_object(scope, &args)?
    };
    Function::call_by_name(scope, target.handle(), c"destroy", &[args.get(0)])?;
    Ok(js::value::undefined())
}

/// The function `Http2Session.prototype[util.inspect.custom]`.
fn inspect(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if crate::inspect::below_depth(args.get(0)) {
        return Ok(args.this());
    }
    let session = crate::support::this_object(scope, &args)?;
    let shown = Object::new_plain(scope)?;
    for name in [
        c"type",
        c"closed",
        c"destroyed",
        c"state",
        c"localSettings",
        c"remoteSettings",
    ] {
        shown.set_property(scope, name, session.get_property(scope, name)?)?;
    }
    crate::inspect::named_inspection(scope, "Http2Session", shown, args.get(1))
}

#[core_runtime::jsfunction_class(
    name = "Http2Session",
    extends = "crate::events::event_emitter",
    state = "SessionState",
    invalid_this = "crate::errors::invalid_this",
    class_syntax
)]
pub mod http2_session_class {
    use super::*;

    /// <https://nodejs.org/api/http2.html#class-http2session>: throws
    /// `ERR_ILLEGAL_CONSTRUCTOR`, since only the runtime creates sessions.
    #[constructor(length = 3)]
    pub fn init(_this: Object<'_>) -> Result<(), Thrown> {
        Err(NodeError::illegal_constructor().into())
    }

    /// <https://nodejs.org/api/http2.html#http2sessionsettimeoutmsecs-callback>
    #[method(length = 2)]
    pub fn set_timeout<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        msecs: HandleValue<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        if !state_of(scope, this)?.data().destroyed {
            timer::set_timeout(scope, this, msecs, callback)?;
        }
        Ok(this)
    }

    /// Set the ID of the next stream this session opens.
    #[method(name = "setNextStreamID")]
    pub fn set_next_stream_id(
        scope: &Scope<'_>,
        this: Object<'_>,
        id: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        if state.data().destroyed {
            return Err(errors::invalid_session().into());
        }
        let id = validate_number(scope, id, "id", f64::NEG_INFINITY)?;
        if !(id > 0.0 && id <= 4294967295.0) {
            let received = crate::errors::out_of_range_received(id);
            return Err(NodeError::out_of_range("id", "> 0 and <= 4294967295", &received).into());
        }
        if let Some(engine) = state.data_mut().engine.as_mut() {
            engine.set_next_stream_id(crate::support::to_int32(id) as u32);
        }
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#http2sessionsetlocalwindowsizewindowsize>
    pub fn set_local_window_size(
        scope: &Scope<'_>,
        this: Object<'_>,
        window_size: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        if state.data().destroyed {
            return Err(errors::invalid_session().into());
        }
        let size = validate_integer(scope, window_size, "windowSize", 0.0, 2147483647.0)?;
        if let Some(engine) = state.data_mut().engine.as_mut() {
            engine.set_window_size(size as u32);
        }
        connection::schedule_write(scope, this)?;
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#http2sessionpingpayload-callback>
    #[method(length = 2)]
    pub fn ping<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        payload: Option<HandleValue<'_>>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let state = state_of(scope, this)?;
        if state.data().destroyed {
            return Err(errors::invalid_session().into());
        }
        let undefined = HandleValue::undefined();
        let mut payload = payload.unwrap_or(undefined);
        let mut callback = callback.unwrap_or(undefined);
        if js::function::is_callable(payload) {
            callback = payload;
            payload = undefined;
        }
        let bytes = if js::conversion::to_boolean(payload) {
            let view = validate_buffer(scope, payload, "payload")?;
            let bytes = view.with_bytes(|bytes| <[u8; 8]>::try_from(bytes).ok());
            Some(bytes.ok_or_else(|| {
                NodeError::new(
                    ErrorKind::RangeError,
                    "ERR_HTTP2_PING_LENGTH",
                    "HTTP2 ping payload must be 8 bytes",
                )
            })?)
        } else {
            None
        };
        let callback = validate_function(scope, callback, "callback")?;
        let (unusable, full) = {
            let data = state.data();
            (
                data.connecting() || data.closed,
                data.unacknowledged_pings.len() >= data.max_pings,
            )
        };
        if unusable {
            let error = super::ping_cancel(scope)?;
            js::jobs::queue_tick(scope, callback.to_jsval_throwing(scope)?, &[error])?;
            return Ok(HandleValue::undefined());
        }
        if full {
            super::ping_done(scope, callback, 0.0, None)?;
            return Ok(scope.root_value(js::value::from_bool(false)));
        }
        {
            let mut data = state.data_mut();
            data.unacknowledged_pings.push_back(Unacknowledged {
                callback: Some(Heap::from(callback)),
                since: now_ms(),
                context: Snapshot::capture(),
            });
            let payload = bytes.unwrap_or_else(|| platform::clock::monotonic_ns().to_ne_bytes());
            if let Some(engine) = data.engine.as_mut() {
                engine.ping(payload);
            }
        }
        connection::schedule_write(scope, this)?;
        Ok(scope.root_value(js::value::from_bool(true)))
    }

    /// <https://nodejs.org/api/http2.html#http2sessionsettingssettings-callback>
    #[method(length = 2)]
    pub fn settings(
        scope: &Scope<'_>,
        this: Object<'_>,
        settings: Option<HandleValue<'_>>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        if state.data().destroyed {
            return Err(errors::invalid_session().into());
        }
        let undefined = HandleValue::undefined();
        let settings = settings.unwrap_or(undefined);
        let settings = object_or_undefined(scope, settings, "settings", "of type object")?;
        if let Some(settings) = settings {
            super::super::settings::validate(scope, settings)?;
        }
        let callback = callback.filter(|callback| js::conversion::to_boolean(*callback));
        let callback = callback
            .map(|callback| validate_function(scope, callback, "callback"))
            .transpose()?;
        let connecting = {
            let mut data = state.data_mut();
            data.pending_acks += 1;
            data.connecting()
        };
        let copy = Object::new_plain(scope)?;
        if let Some(settings) = settings {
            copy.assign(scope, settings)?;
        }
        if !connecting {
            return super::submit_settings(scope, this, copy, callback);
        }
        let callback = match callback {
            Some(callback) => callback.to_jsval_throwing(scope)?,
            None => undefined,
        };
        let payload = [copy.to_jsval_throwing(scope)?, callback];
        let payload = js::Array::with_contents(scope, &payload)?;
        let listener = Function::new_callback(scope, c"", 0, super::deferred_settings, *payload)?;
        crate::events::listen(scope, this, c"once", c"connect", *listener)?;
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#http2sessiongoawaycode-laststreamid-opaquedata>
    #[method(length = 0)]
    pub fn goaway(
        scope: &Scope<'_>,
        this: Object<'_>,
        code: Option<HandleValue<'_>>,
        last_stream_id: Option<HandleValue<'_>>,
        opaque_data: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        if state.data().destroyed {
            return Err(errors::invalid_session().into());
        }
        let opaque_data = opaque_data.filter(|data| !data.is_undefined());
        let data = match opaque_data {
            Some(data) => validate_buffer(scope, data, "opaqueData")?.copy_bytes(scope)?,
            None => Vec::new(),
        };
        let number = |value: Option<HandleValue<'_>>, name| match value {
            Some(value) if !value.is_undefined() => {
                validate_number(scope, value, name, f64::NEG_INFINITY)
            }
            _ => Ok(0.0),
        };
        let code = number(code, "code")?;
        let last_stream = number(last_stream_id, "lastStreamID")?;
        if !state.data().connecting() {
            return Ok(super::submit_goaway(scope, this, code, last_stream, data)?);
        }
        let payload = [
            scope.root_value(js::value::from_f64(code)),
            scope.root_value(js::value::from_f64(last_stream)),
            crate::buffer::buffer_from_vec(scope, data)?.to_jsval_throwing(scope)?,
        ];
        let payload = js::Array::with_contents(scope, &payload)?;
        let listener = Function::new_callback(scope, c"", 0, super::deferred_goaway, *payload)?;
        crate::events::listen(scope, this, c"once", c"connect", *listener)?;
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#http2sessiondestroyerror-code>
    #[method(length = 0)]
    pub fn destroy(
        scope: &Scope<'_>,
        this: Object<'_>,
        error: Option<HandleValue<'_>>,
        code: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        if state_of(scope, this)?.data().destroyed {
            return Ok(());
        }
        let mut error = error.map_or(HandleValue::undefined(), |error| {
            scope.root_value(error.get())
        });
        if error.is_undefined() {
            error = scope.root_value(js::value::from_f64(0.0));
        }
        let mut code = code
            .filter(|code| code.is_number())
            .map(|code| code.to_number());
        if error.is_number() {
            let number = error.to_number();
            code = Some(number);
            error = if number == 0.0 {
                HandleValue::undefined()
            } else {
                errors::session_error(number).to_value(scope)?
            };
        }
        let code = code.unwrap_or(if error.is_null_or_undefined() {
            f64::from(code::NO_ERROR)
        } else {
            f64::from(code::INTERNAL_ERROR)
        });
        super::close_session(scope, this, crate::support::to_int32(code) as u32, error)
    }

    /// <https://nodejs.org/api/http2.html#http2sessionclosecallback>
    #[method(length = 1)]
    pub fn close(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        {
            let mut data = state.data_mut();
            if data.closed || data.destroyed {
                return Ok(());
            }
            data.closed = true;
        }
        if let Some(callback) = callback.filter(|callback| js::function::is_callable(*callback)) {
            let callback = Object::from_jsval_throwing(scope, callback, ())?;
            crate::events::listen(scope, this, c"once", c"close", callback)?;
        }
        Function::call_by_name(scope, this.handle(), c"goaway", js::function::EmptyArgs)?;
        {
            let mut data = state.data_mut();
            if data.engine.is_some() {
                data.io.close_gracefully();
            }
        }
        super::maybe_destroy(scope, this)
    }

    #[method(name = "_onTimeout")]
    pub fn on_timeout(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        if state.data().destroyed {
            return Ok(());
        }
        let queued = state.data().write_queue;
        if super::on_timeout(scope, this, &state, queued)? {
            timer::restart(scope, this)?;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#http2sessionref>
    #[method(name = "ref")]
    pub fn ref_method(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        call_socket(scope, this, c"ref")
    }

    /// <https://nodejs.org/api/http2.html#http2sessionunref>
    pub fn unref(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        call_socket(scope, this, c"unref")
    }

    fn call_socket(
        scope: &Scope<'_>,
        session: Object<'_>,
        method: &'static std::ffi::CStr,
    ) -> Result<(), ExnThrown> {
        let socket = state_of(scope, session)?.data().socket.get(scope);
        if let Some(socket) = socket {
            Function::call_by_name(scope, socket.handle(), method, js::function::EmptyArgs)?;
        }
        Ok(())
    }

    /// Define the accessors, `Symbol.for('nodejs.rejection')` and `util.inspect.custom`.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        let accessors: [(&'static std::ffi::CStr, js::function::Callback); 14] = [
            (c"encrypted", super::get_encrypted),
            (c"alpnProtocol", super::get_alpn_protocol),
            (c"originSet", super::get_origin_set),
            (c"connecting", super::get_connecting),
            (c"closed", super::get_closed),
            (c"destroyed", super::get_destroyed),
            (c"socket", super::get_socket),
            (c"type", super::get_type),
            (c"goawayCode", super::get_goaway_code),
            (c"goawayLastStreamID", super::get_goaway_last_stream_id),
            (c"pendingSettingsAck", super::get_pending_settings_ack),
            (c"state", super::get_state),
            (c"localSettings", super::get_local_settings),
            (c"remoteSettings", super::get_remote_settings),
        ];
        for (name, getter) in accessors {
            crate::stream::accessor(scope, proto, name, getter, None)?;
        }
        let socket = Function::new_callback(scope, c"", 0, super::get_own_socket, ())?;
        proto.define_accessor_by_id(scope, K_SOCKET.id(scope)?, Some(*socket), None, 0)?;
        let rejection = crate::events::REJECTION.value(scope)?;
        let define = crate::stream::define_symbol_method;
        define(scope, proto, rejection, c"", super::capture_rejection)?;
        crate::inspect::define_custom_inspect(scope, proto, super::inspect)
    }
}

#[core_runtime::jsfunction_class(
    name = "ServerHttp2Session",
    extends = "super::http2_session_class",
    state = "SessionState",
    invalid_this = "crate::errors::invalid_this",
    class_syntax
)]
pub mod server_session_class {
    use super::*;

    /// <https://nodejs.org/api/http2.html#class-serverhttp2session>: throws
    /// `ERR_ILLEGAL_CONSTRUCTOR`, since only the runtime creates sessions.
    #[constructor(length = 3)]
    pub fn init(_this: Object<'_>) -> Result<(), Thrown> {
        Err(NodeError::illegal_constructor().into())
    }

    /// <https://nodejs.org/api/http2.html#serverhttp2sessionaltsvcalt-originorstream>
    #[method(length = 2)]
    pub fn altsvc(
        scope: &Scope<'_>,
        this: Object<'_>,
        alt: HandleValue<'_>,
        origin_or_stream: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        if state.data().destroyed {
            return Err(errors::invalid_session().into());
        }
        let target = origin_or_stream.unwrap_or(HandleValue::undefined());
        let invalid_origin = || {
            NodeError::new(
                ErrorKind::TypeError,
                "ERR_HTTP2_ALTSVC_INVALID_ORIGIN",
                "HTTP/2 ALTSVC frames require a valid origin",
            )
        };
        let mut stream = 0;
        let mut origin = String::new();
        if target.is_string() {
            let url = String::from_jsval(scope, target, ())?;
            origin = super::parse_origin(scope, &url)?;
            if origin == "null" {
                return Err(invalid_origin().into());
            }
        } else if target.is_number() {
            let number = target.to_number();
            if number.fract() != 0.0 || !(1.0..=4294967295.0).contains(&number) {
                let received = crate::errors::out_of_range_received(number);
                let range = "> 0 && < 4294967296";
                return Err(NodeError::out_of_range("originOrStream", range, &received).into());
            }
            stream = number as u32;
        } else if !target.is_undefined() {
            let given = match Object::from_value(scope, target) {
                Ok(object) if !object.is_callable() => object.get_property(scope, c"origin")?,
                _ => HandleValue::undefined(),
            };
            if !given.is_string() {
                let expected = "of type string or number or an instance of URL or Object";
                return Err(
                    NodeError::invalid_arg_type(scope, "originOrStream", expected, target).into(),
                );
            }
            origin = String::from_jsval(scope, given, ())?;
            if origin == "null" || origin.is_empty() {
                return Err(invalid_origin().into());
            }
        }
        let alt = crate::errors::validate_string(scope, alt, "alt")?;
        let valid = |c: char| matches!(c, '\t' | ' '..='[' | ']'..='~' | '\u{80}'..='\u{ff}');
        if !alt.chars().all(valid) {
            return Err(NodeError::new(
                ErrorKind::TypeError,
                "ERR_INVALID_CHAR",
                "Invalid character in alt",
            )
            .into());
        }
        if alt.chars().count() + origin.chars().count() > MAX_ALTSVC {
            return Err(NodeError::new(
                ErrorKind::TypeError,
                "ERR_HTTP2_ALTSVC_LENGTH",
                "HTTP/2 ALTSVC frames are limited to 16382 bytes",
            )
            .into());
        }
        let latin1 = |text: String| text.chars().map(|c| c as u8).collect();
        if let Some(engine) = state.data_mut().engine.as_mut() {
            engine.altsvc(stream, latin1(origin), latin1(alt));
        }
        connection::schedule_write(scope, this)?;
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#serverhttp2sessionoriginorigins>
    #[method(length = 0)]
    pub fn origin(
        scope: &Scope<'_>,
        this: Object<'_>,
        origins: RestArgs<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        super::submit_origins(scope, this, &origins)
    }

    /// Define `server`.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        crate::stream::accessor(scope, proto, c"server", super::get_server, None)
    }
}

#[core_runtime::jsfunction_class(
    name = "ClientHttp2Session",
    extends = "super::http2_session_class",
    state = "SessionState",
    invalid_this = "crate::errors::invalid_this",
    class_syntax
)]
pub mod client_session_class {
    use super::*;

    /// <https://nodejs.org/api/http2.html#class-clienthttp2session>: throws
    /// `ERR_ILLEGAL_CONSTRUCTOR`, since only the runtime creates sessions.
    #[constructor(length = 2)]
    pub fn init(_this: Object<'_>) -> Result<(), Thrown> {
        Err(NodeError::illegal_constructor().into())
    }

    /// <https://nodejs.org/api/http2.html#clienthttp2sessionrequestheaders-options>
    #[method(length = 2)]
    pub fn request<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        headers: Option<HandleValue<'_>>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let undefined = HandleValue::undefined();
        stream::request(
            scope,
            this,
            headers.unwrap_or(undefined),
            options.unwrap_or(undefined),
        )
    }
}
