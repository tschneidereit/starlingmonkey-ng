// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The connections of a listening `http.Server`, ported from Node.js's `lib/_http_server.js`.
//!
//! The server's `connection` listener reads the socket's `data` events into a [`Parser`] held in
//! a `ParserHandle`, which is the socket's `parser`. Each request head becomes an
//! `IncomingMessage` with a `ServerResponse`, emitted as a `request` event. A connection's state
//! is a [`ConnectionState`], the payload of the socket listeners: the server, the parser, the
//! requests waiting for their responses, the responses waiting for the socket, and the bytes the
//! waiting responses queued.

use std::collections::VecDeque;
use std::time::Duration;

use js::conversion::{FromJSVal, ToJSVal};
use js::error::OutOfMemory;
use js::error::{ExnThrown, ThrowException};
use js::function::{cast_payload, CallbackArgs};
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::host_socket::HostSocket;
use super::incoming::{incoming_message_class, set_join_duplicates, set_lines, MessageHead};
use super::outgoing::{emit_close_tick, server_response_class, ConnectionFields, RequestLine};
use super::parser::{
    Event, Head, Kind, ParseError, Parser, DEFAULT_MAX_HEADERS, DEFAULT_MAX_HEADER_SIZE,
};
use super::server::{server_class, HttpServerState};
use super::wire::socket_destroyed;
use crate::buffer::{buffer_from_vec, new_buffer};
use crate::diagnostics_channel::{publish, Topic};
use crate::errors::{ErrorKind, NodeError};
use crate::support::{call_method, number_or, Props};

/// The parser of a connection's requests or of a client request's response, which is its
/// socket's `parser`.
#[core_runtime::jsclass(hidden)]
pub struct ParserHandle {
    #[no_trace]
    pub(super) parser: Parser,
    /// The message being parsed.
    pub(super) incoming: Option<Heap<js::object::Object>>,
    /// The socket of a client request's parser.
    pub(super) socket: Option<Heap<js::object::Object>>,
    /// Whether a client response joins duplicates of the single-valued headers.
    #[no_trace]
    pub(super) join_duplicates: bool,
    /// The most header lines a client response keeps, or `None` for all.
    #[no_trace]
    pub(super) max_headers: Option<usize>,
    /// The async context in which a client request got its socket. The parser's callbacks run in it,
    /// since the socket can have been created for an earlier request.
    pub(super) context: Option<Heap<js::object::Object>>,
}

#[core_runtime::jsmethods]
impl ParserHandle {
    /// The message being parsed, or `null`.
    #[getter]
    fn incoming<'r>(&self, scope: &'r Scope<'_>) -> HandleValue<'r> {
        match self.data().incoming.get(scope) {
            Some(incoming) => scope.root_value(incoming.as_value()),
            None => HandleValue::null(),
        }
    }

    #[setter]
    fn set_incoming(&self, scope: &Scope<'_>, value: HandleValue<'_>) {
        self.data_mut().incoming = Object::from_raw_value(scope, *value).ok().map(Heap::from);
    }
}

/// The state of a connection of a listening server.
#[core_runtime::jsclass(hidden)]
pub(crate) struct ConnectionState {
    server: Heap<js::object::Object>,
    socket: Heap<js::object::Object>,
    /// The parser, until the connection is upgraded or closed.
    parser: Option<Heap<ParserHandleImpl>>,
    /// The requests waiting for their responses.
    incoming: VecDeque<Heap<js::object::Object>>,
    /// The responses waiting for the socket.
    outgoing: VecDeque<Heap<js::object::Object>>,
    /// The response the socket writes: the socket's `_httpMessage`.
    pub(super) current: Option<Heap<js::object::Object>>,
    /// The socket listeners, which an upgrade removes: `data`, `end`, `close`, `drain`, `error`,
    /// `timeout` and `resume`.
    listeners: Vec<Heap<js::object::Object>>,
    /// The `_onPendingData` of the responses.
    pending_data: Option<Heap<js::object::Object>>,
    /// The bytes the waiting responses queued.
    #[no_trace]
    outgoing_data: f64,
    #[no_trace]
    requests_count: f64,
    #[no_trace]
    keep_alive_timeout_set: bool,
    /// Whether the server paused the socket, which its `_paused` mirrors.
    #[no_trace]
    paused: bool,
    /// Whether a request was received completely.
    #[no_trace]
    received_request: bool,
    /// The ID of the event loop that handles a served request.
    #[no_trace]
    pub(super) event_loop: Option<u64>,
}

#[core_runtime::jsmethods]
impl ConnectionState {}

/// The socket of the connection `state`.
pub(super) fn socket_of<'s>(scope: &'s Scope<'_>, state: ConnectionState<'_>) -> Object<'s> {
    state.data().socket.get(scope)
}

/// The server of the connection `state`.
pub(super) fn server_of<'s>(scope: &'s Scope<'_>, state: ConnectionState<'_>) -> Object<'s> {
    state.data().server.get(scope)
}

/// The connection of a served request to `server` with the host socket `socket`, which the active
/// event loop handles.
pub(super) fn new_served<'s>(
    scope: &'s Scope<'_>,
    server: Object<'_>,
    socket: Object<'_>,
) -> Result<ConnectionState<'s>, ExnThrown> {
    let event_loop = core_runtime::event_loop::with_active_event_loop(|el| el.id());
    let state =
        js::class::create_instance_with::<ConnectionStateImpl>(scope, |_| ConnectionStateImpl {
            server: Heap::from(server),
            socket: Heap::from(socket),
            event_loop,
            ..Default::default()
        })?;
    server_class::state_of(scope, server)?
        .data_mut()
        .connections
        .push(Heap::from(state.as_object()));
    Ok(state)
}

/// The host socket of the connection `state`, if it is the connection of a served request.
pub(super) fn host_socket_of<'s>(
    scope: &'s Scope<'_>,
    state: ConnectionState<'_>,
) -> Option<HostSocket<'s>> {
    socket_of(scope, state).cast::<HostSocket>().ok()
}

/// The milliseconds after which a connection of a closed server that is still between requests
/// is destroyed.
const CLOSING_IDLE_DELAY: u64 = 500;

/// The socket listeners of a connection, in the order of [`ConnectionState::listeners`].
const LISTENERS: [(&std::ffi::CStr, js::function::Callback, u32); 7] = [
    (c"data", socket_on_data, 1),
    (c"end", socket_on_end, 0),
    (c"close", socket_on_close, 0),
    (c"drain", socket_on_drain, 0),
    (c"error", socket_on_error, 1),
    (c"timeout", socket_on_timeout, 0),
    (c"resume", socket_on_resume, 0),
];

/// The `connection` listener of an `http.Server`, whose `this` is the server: handle the
/// requests of the socket, as Node.js's `connectionListenerInternal` does. The requests of a
/// [`HostSocket`] are handled by [`super::served`].
pub(crate) fn on_connection(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let server = crate::support::this_object(scope, &args)?;
    let socket = Object::from_jsval_throwing(scope, args.get(0), ())?;
    if socket.cast::<HostSocket>().is_ok() {
        return Ok(js::value::undefined());
    }
    socket.set_property(scope, c"server", server)?;
    let timeout = server.get_property(scope, c"timeout")?;
    if js::conversion::to_boolean(timeout)
        && crate::support::has_method(scope, socket, c"setTimeout")?
    {
        Function::call_by_name(scope, socket.handle(), c"setTimeout", &[timeout])?;
    }
    let max_header_size = server.num(scope, c"maxHeaderSize")?;
    let max_header_size = if max_header_size > 0.0 {
        max_header_size
    } else {
        DEFAULT_MAX_HEADER_SIZE as f64
    };
    let max_headers = server.get_property(scope, c"maxHeadersCount")?;
    let max_headers = if max_headers.is_number() {
        let pairs = crate::support::to_int32(max_headers.to_number()).wrapping_shl(1);
        (pairs > 0).then_some(pairs as usize / 2)
    } else {
        Some(DEFAULT_MAX_HEADERS)
    };
    let lenient = super::lenient_parser(
        scope,
        server.get_property(scope, c"httpValidation")?,
        server.get_property(scope, c"insecureHTTPParser")?,
    )?;
    let parser =
        js::class::create_instance_with::<ParserHandleImpl>(scope, |_| ParserHandleImpl {
            parser: Parser::new(
                Kind::Request,
                max_header_size as usize,
                max_headers,
                lenient,
            ),
            ..Default::default()
        })?;
    socket.set_property(scope, c"parser", parser)?;
    let state =
        js::class::create_instance_with::<ConnectionStateImpl>(scope, |_| ConnectionStateImpl {
            server: Heap::from(server),
            socket: Heap::from(socket),
            parser: Some(Heap::from(parser)),
            ..Default::default()
        })?;
    for (event, body, nargs) in LISTENERS {
        let listener = Function::new_callback(scope, c"", nargs, body, state)?;
        crate::events::listen(scope, socket, c"on", event, *listener)?;
        state.data_mut().listeners.push(Heap::from(*listener));
    }
    let pending_data =
        Function::new_callback(scope, c"updateOutgoingData", 1, on_pending_data, state)?;
    state.data_mut().pending_data = Some(Heap::from(*pending_data));
    let set_encoding = crate::support::shared_function(scope, socket_set_encoding, 0)?;
    socket.set_property(scope, c"setEncoding", set_encoding)?;
    socket.set_property(scope, c"_paused", false)?;
    server_class::state_of(scope, server)?
        .data_mut()
        .connections
        .push(Heap::from(state.as_object()));
    Ok(js::value::undefined())
}

/// The `setEncoding` of a socket a server reads requests from: throw
/// `ERR_HTTP_SOCKET_ENCODING`.
fn socket_set_encoding(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    Err(NodeError::new(
        ErrorKind::Error,
        "ERR_HTTP_SOCKET_ENCODING",
        "Changing the socket encoding is not allowed per RFC7230 Section 3.",
    )
    .throw(scope))
}

/// The `_onPendingData` of the responses of a connection, whose payload is the connection: add
/// the argument to the bytes the waiting responses queued.
fn on_pending_data(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<ConnectionState>(scope, payload);
    update_outgoing_data(scope, state, number_or(args.get(0), 0.0))?;
    Ok(js::value::undefined())
}

/// The error for the parse error `error` of the bytes `raw`, as Node.js's parser and
/// `prepareError` create it.
pub(super) fn parse_error_value<'s>(
    scope: &'s Scope<'_>,
    error: &ParseError,
    raw: HandleValue<'_>,
) -> Result<HandleValue<'s>, ExnThrown> {
    let message = format!("Parse Error: {}", error.reason);
    let value = js::error::new_error(scope, js::error::JSExnType::JSEXN_ERR, &message)?;
    let object = Object::from_jsval_throwing(scope, value, ())?;
    object.set_property(scope, c"bytesParsed", error.bytes_parsed as f64)?;
    object.set_property(scope, c"code", error.code)?;
    object.set_property(scope, c"reason", error.reason)?;
    object.set_property(scope, c"rawPacket", raw)?;
    Ok(value)
}

/// The `data` listener of a connection, whose payload is the connection: parse the chunk and
/// handle what it completes, as Node.js's `socketOnData` and the parser callbacks do. Parsing
/// stops once the socket is destroyed or upgraded.
fn socket_on_data(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<ConnectionState>(scope, payload);
    let Some(handle) = state.data().parser.get(scope) else {
        return Ok(js::value::undefined());
    };
    let socket = state.data().socket.get(scope);
    let chunk = args.get(0);
    let Some(view) = js::ArrayBufferView::from_value(scope, chunk) else {
        return Ok(js::value::undefined());
    };
    let fed = {
        let mut data = handle.data_mut();
        let parser = &mut data.parser;
        view.with_bytes(|bytes| parser.feed(bytes))
    };
    if fed.is_err() {
        return Err(OutOfMemory.throw(scope));
    }
    let tcp = crate::net::socket::is_tcp(scope, socket)?;
    loop {
        let same = state.data().parser.as_ref().is_some_and(|current| {
            current.get(scope).as_object().handle().get() == handle.as_object().handle().get()
        });
        if !same || socket_destroyed(scope, socket)? {
            break;
        }
        let event = handle.data_mut().parser.next();
        match event {
            Ok(None) => break,
            Ok(Some(Event::Head(head))) => {
                if on_head(scope, state, handle, socket, head)? {
                    break;
                }
            }
            Ok(Some(Event::Body(body))) => {
                on_body(scope, state, socket, body)?;
                if tcp {
                    js::jobs::run_jobs(scope);
                }
            }
            Ok(Some(Event::Complete(trailers))) => {
                if !trailers.is_empty() && tcp {
                    js::jobs::run_jobs(scope);
                }
                on_complete(scope, state, handle, trailers)?;
            }
            Err(error) => {
                let error = parse_error_value(scope, &error, chunk)?;
                socket_error(scope, state, error)?;
                break;
            }
        }
    }
    Ok(js::value::undefined())
}

/// Handle the request head `head`, as Node.js's `parserOnHeadersComplete` does. Returns whether
/// the connection was upgraded.
fn on_head(
    scope: &Scope<'_>,
    state: ConnectionState<'_>,
    handle: ParserHandle<'_>,
    socket: Object<'_>,
    head: Head,
) -> Result<bool, ExnThrown> {
    let server = state.data().server.get(scope);
    let (req, received) = create_request(scope, server, socket, head)?;
    super::incoming::set_wire_source(scope, req, Some(state))?;
    handle.data_mut().incoming = Some(Heap::from(req));
    if !on_incoming(scope, state, socket, req, &received)? {
        return Ok(false);
    }
    upgrade(scope, state, socket, server, req, &received.method)?;
    Ok(true)
}

/// What a server uses of the head of a request once it created the request.
pub(crate) struct ReceivedHead {
    pub(super) method: String,
    keep_alive: bool,
    /// The HTTP version and whether the head asks for an upgrade, for a request of the module's own
    /// class. The properties of a request of another class can differ, so they are read from it.
    own: Option<((u32, u32), bool)>,
}

/// The request to `server` with the head `head` from `socket`, of the class of the server's
/// `IncomingMessage` option, and what [`on_incoming`] uses of the head.
pub(super) fn create_request<'s>(
    scope: &'s Scope<'_>,
    server: Object<'_>,
    socket: Object<'s>,
    head: Head,
) -> Result<(Object<'s>, ReceivedHead), ExnThrown> {
    let class = server_class::state_of(scope, server)?
        .data()
        .incoming_class
        .get(scope);
    let socket_value = socket.to_jsval_throwing(scope)?;
    let mut head = head;
    let version = (u32::from(head.major), u32::from(head.minor));
    let own = class.is_none().then_some((version, head.upgrade));
    let req = match class {
        Some(class) => {
            let req = Function::construct(scope, class, &[socket_value])?;
            req.set_property(scope, c"httpVersionMajor", head.major)?;
            req.set_property(scope, c"httpVersionMinor", head.minor)?;
            let version = format!("{}.{}", head.major, head.minor);
            req.set_property(scope, c"httpVersion", version.as_str())?;
            let join =
                js::conversion::to_boolean(server.get_property(scope, c"joinDuplicateHeaders")?);
            set_join_duplicates(scope, req, join)?;
            req.set_property(scope, c"url", head.url.as_str())?;
            req.set_property(scope, c"upgrade", head.upgrade)?;
            set_lines(scope, req, std::mem::take(&mut head.headers), false)?;
            req.set_property(scope, c"method", head.method.as_str())?;
            req
        }
        None => {
            let join =
                js::conversion::to_boolean(server.get_property(scope, c"joinDuplicateHeaders")?);
            let fields = MessageHead {
                version: Some(version),
                method: Some(&head.method),
                url: Some(&head.url),
                upgrade: Some(head.upgrade),
                join_duplicates: Some(join),
                headers: Some(std::mem::take(&mut head.headers)),
                ..MessageHead::default()
            };
            super::incoming::new_message(scope, socket_value, fields)?
        }
    };
    let received = ReceivedHead {
        method: head.method,
        keep_alive: head.keep_alive,
        own,
    };
    Ok((req, received))
}

/// Give the upgraded or `CONNECT` connection of `req` to the server's `upgrade` or `connect`
/// listeners, with the bytes after the request head, or destroy it if the server has none.
fn upgrade(
    scope: &Scope<'_>,
    state: ConnectionState<'_>,
    socket: Object<'_>,
    server: Object<'_>,
    req: Object<'_>,
    method: &str,
) -> Result<(), ExnThrown> {
    let rest = match state.data().parser.get(scope) {
        Some(handle) => handle.data_mut().parser.take_rest(),
        None => Vec::new(),
    };
    let listeners: Vec<Object<'_>> = state
        .data()
        .listeners
        .iter()
        .map(|listener| listener.get(scope))
        .collect();
    for ((event, _, _), listener) in LISTENERS.iter().zip(listeners) {
        crate::events::listen(scope, socket, c"removeListener", event, listener)?;
    }
    free_parser(scope, state)?;
    let event = if method == "CONNECT" {
        c"connect"
    } else {
        c"upgrade"
    };
    if crate::events::listener_count(scope, server, js::class::get_or_init_atom(scope, event)?)?
        > 0.0
    {
        let head = buffer_from_vec(scope, rest)?.to_jsval_throwing(scope)?;
        socket.set_property(scope, c"readableFlowing", HandleValue::null())?;
        crate::events::emit(
            scope,
            server,
            event,
            &[
                req.to_jsval_throwing(scope)?,
                socket.to_jsval_throwing(scope)?,
                head,
            ],
        )?;
    } else {
        Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
    }
    Ok(())
}

/// Release the parser of the connection `state`, and stop tracking the connection.
fn free_parser(scope: &Scope<'_>, state: ConnectionState<'_>) -> Result<(), ExnThrown> {
    let (socket, server) = {
        let mut data = state.data_mut();
        data.parser = None;
        (data.socket.get(scope), data.server.get(scope))
    };
    if socket.cast::<HostSocket>().is_err() {
        socket.set_property(scope, c"parser", HandleValue::null())?;
    }
    if let Some(server) = server_class::try_state_of(scope, server)? {
        let state_object = state.as_object();
        server.data_mut().connections.retain(|connection| {
            connection.get(scope).handle().get() != state_object.handle().get()
        });
    }
    Ok(())
}

/// Push the body bytes `body` onto the request being parsed, unless it was dumped, and pause the
/// socket if the request's buffer is full, as Node.js's `parserOnBody` does.
fn on_body(
    scope: &Scope<'_>,
    state: ConnectionState<'_>,
    socket: Object<'_>,
    body: Vec<u8>,
) -> Result<(), ExnThrown> {
    let req = match state.data().parser.get(scope) {
        Some(handle) => handle.data().incoming.get(scope),
        None => None,
    };
    let Some(req) = req else {
        return Ok(());
    };
    if js::conversion::to_boolean(req.get_property(scope, c"_dumped")?) {
        return Ok(());
    }
    let chunk = buffer_from_vec(scope, body)?.to_jsval_throwing(scope)?;
    let more = Function::call_by_name(scope, req.handle(), c"push", &[chunk])?;
    if !js::conversion::to_boolean(more) {
        Function::call_by_name(scope, socket.handle(), c"pause", js::function::EmptyArgs)?;
    }
    Ok(())
}

/// End the request being parsed with the trailers `trailers`, and resume the socket, as Node.js's
/// `parserOnMessageComplete` does.
fn on_complete(
    scope: &Scope<'_>,
    state: ConnectionState<'_>,
    handle: ParserHandle<'_>,
    trailers: Vec<(String, String)>,
) -> Result<(), ExnThrown> {
    state.data_mut().received_request = true;
    let req = handle.data().incoming.get(scope);
    if let Some(req) = req {
        req.set_property(scope, c"complete", true)?;
        if !trailers.is_empty() {
            set_lines(scope, req, trailers, true)?;
        }
        Function::call_by_name(scope, req.handle(), c"push", &[HandleValue::null()])?;
    }
    read_start(scope, state)
}

/// Resume the socket of the connection `state` unless the server paused it or it isn't
/// readable, as Node.js's `readStart` does.
pub(super) fn read_start(scope: &Scope<'_>, state: ConnectionState<'_>) -> Result<(), ExnThrown> {
    let (paused, socket) = {
        let data = state.data();
        (data.paused, data.socket.get(scope))
    };
    if paused {
        return Ok(());
    }
    let readable = match crate::stream::state::ReadableSide::try_of(scope, socket)? {
        Some(side) => side.get().is_readable(),
        None => js::conversion::to_boolean(socket.get_property(scope, c"readable")?),
    };
    if readable {
        Function::call_by_name(scope, socket.handle(), c"resume", js::function::EmptyArgs)?;
    }
    Ok(())
}

/// Whether `server` upgrades the connection of `req`: through its `shouldUpgradeCallback`, which
/// by default checks for `upgrade` listeners.
fn should_upgrade(
    scope: &Scope<'_>,
    server: Object<'_>,
    req: Object<'_>,
) -> Result<bool, ExnThrown> {
    let callback = server.get_property(scope, c"shouldUpgradeCallback")?;
    if js::function::is_callable(callback) {
        let result = Function::call(
            scope,
            server.to_jsval_throwing(scope)?,
            callback,
            &[req.to_jsval_throwing(scope)?],
        )?;
        return Ok(js::conversion::to_boolean(result));
    }
    Ok(crate::events::listener_count(
        scope,
        server,
        js::class::get_or_init_atom(scope, c"upgrade")?,
    )? > 0.0)
}

/// The default `shouldUpgradeCallback` of a server, whose `this` is the server: whether it has
/// `upgrade` listeners.
pub(super) fn default_should_upgrade(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let server = crate::support::this_object(scope, &args)?;
    let count = crate::events::listener_count(
        scope,
        server,
        js::class::get_or_init_atom(scope, c"upgrade")?,
    )?;
    Ok(js::value::from_bool(count > 0.0))
}

/// Pause the socket of the connection `state` for the server, and record it in `_paused`.
fn pause(
    scope: &Scope<'_>,
    state: ConnectionState<'_>,
    socket: Object<'_>,
) -> Result<(), ExnThrown> {
    state.data_mut().paused = true;
    socket.set_property(scope, c"_paused", true)?;
    Function::call_by_name(scope, socket.handle(), c"pause", js::function::EmptyArgs)?;
    Ok(())
}

/// The `resume` listener of a connection, whose payload is the connection: pause the socket
/// again while the server paused it, as Node.js's `onSocketResume` does.
fn socket_on_resume(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<ConnectionState>(scope, payload);
    let (paused, socket) = {
        let data = state.data();
        (data.paused, data.socket.get(scope))
    };
    if paused {
        Function::call_by_name(scope, socket.handle(), c"pause", js::function::EmptyArgs)?;
    }
    Ok(js::value::undefined())
}

/// The high water mark of what is written to `socket`, and whether it emits `drain` once it wrote
/// everything.
fn write_limits(scope: &Scope<'_>, socket: Object<'_>) -> Result<(f64, bool), ExnThrown> {
    if let Ok(socket) = socket.cast::<HostSocket>() {
        let data = socket.data();
        return Ok((data.high_water_mark, data.need_drain && !data.destroyed));
    }
    let high_water_mark = match crate::stream::state::WritableSide::try_of(scope, socket)? {
        Some(side) => side.get().high_water_mark,
        None => socket.num(scope, c"writableHighWaterMark")?,
    };
    let need_drain = crate::stream::writable_need_drain(scope, socket)?;
    Ok((high_water_mark, need_drain))
}

/// Create the response to `req`, whose head was `received`, and emit the request, as Node.js's
/// `parserOnIncoming` does. Returns whether the connection is upgraded instead.
pub(super) fn on_incoming(
    scope: &Scope<'_>,
    state: ConnectionState<'_>,
    socket: Object<'_>,
    req: Object<'_>,
    received: &ReceivedHead,
) -> Result<bool, ExnThrown> {
    let ReceivedHead {
        method, keep_alive, ..
    } = received;
    let keep_alive = *keep_alive;
    let server = state.data().server.get(scope);
    reset_socket_timeout(scope, server, socket, state)?;
    let upgrade = match received.own {
        Some((_, upgrade)) => upgrade,
        None => js::conversion::to_boolean(req.get_property(scope, c"upgrade")?),
    };
    if upgrade {
        let upgrade = method == "CONNECT" || should_upgrade(scope, server, req)?;
        req.set_property(scope, c"upgrade", upgrade)?;
        if upgrade {
            return Ok(true);
        }
    }
    state.data_mut().incoming.push_back(Heap::from(req));
    let (high_water_mark, need_drain) = write_limits(scope, socket)?;
    let full = {
        let data = state.data();
        !data.paused && (need_drain || data.outgoing_data >= high_water_mark)
    };
    if full {
        pause(scope, state, socket)?;
    }

    let response_class = server_class::state_of(scope, server)?
        .data()
        .response_class
        .get(scope);
    let reject = server.get_property(scope, c"rejectNonStandardBodyWrites")?;
    let req_value = req.to_jsval_throwing(scope)?;
    let keep_alive_timeout = server.get_property(scope, c"keepAliveTimeout")?;
    let max_requests = server.get_property(scope, c"maxRequestsPerSocket")?;
    let res = match response_class {
        Some(response_class) => {
            let options = Object::new_plain(scope)?;
            options.set_property(scope, c"highWaterMark", high_water_mark)?;
            options.set_property(scope, c"rejectNonStandardBodyWrites", reject)?;
            let options = options.to_jsval_throwing(scope)?;
            let res = Function::construct(scope, response_class, &[req_value, options])?;
            let response_state = super::outgoing::state_of(scope, res)?;
            response_state.data_mut().connection = Some(Heap::from(state));
            res.set_property(scope, c"_keepAliveTimeout", keep_alive_timeout)?;
            res.set_property(scope, c"_maxRequestsPerSocket", max_requests)?;
            let pending_data = state.data().pending_data.get(scope);
            if let Some(pending_data) = pending_data {
                res.set_property(scope, c"_onPendingData", pending_data)?;
            }
            res.set_property(scope, c"shouldKeepAlive", keep_alive)?;
            res
        }
        None => {
            let fields = ConnectionFields {
                keep_alive,
                keep_alive_timeout,
                max_requests_per_socket: max_requests,
                on_pending_data: state.data().pending_data.get(scope),
            };
            let reject = js::conversion::to_boolean(reject);
            let res = super::outgoing::new_response(
                scope,
                req,
                received
                    .own
                    .map(|(version, _)| RequestLine { method, version }),
                Some(fields),
                high_water_mark,
                reject,
            )?;
            let response_state = super::outgoing::state_of(scope, res)?;
            response_state.data_mut().connection = Some(Heap::from(state));
            res
        }
    };
    let unique = server_class::state_of(scope, server)?
        .data()
        .unique_headers
        .clone();
    {
        let response_state = super::outgoing::state_of(scope, res)?;
        let mut data = response_state.data_mut();
        data.unique_headers = unique;
        data.served = socket.cast::<HostSocket>().is_ok();
    }
    publish(scope, Topic::HttpServerRequestStart, |message| {
        set_exchange(scope, message, req, res, socket, server)
    })?;
    let writing = state.data().current.is_some();
    if writing {
        state.data_mut().outgoing.push_back(Heap::from(res));
    } else {
        assign_socket(scope, res, socket)?;
    }
    let on_finish = crate::support::shared_function(scope, res_on_finish, 0)?;
    crate::events::listen(scope, res, c"on", c"finish", on_finish)?;

    let res_value = res.to_jsval_throwing(scope)?;
    let mut handled = false;
    let http_1_1 = match received.own {
        Some((version, _)) => version == (1, 1),
        None => {
            req.num(scope, c"httpVersionMajor")? == 1.0
                && req.num(scope, c"httpVersionMinor")? == 1.0
        }
    };
    if http_1_1 {
        if !super::incoming::has_header(scope, req, "host")?
            && js::conversion::to_boolean(server.get_property(scope, c"requireHostHeader")?)
        {
            let headers = js::Array::with_contents(
                scope,
                &[
                    js::class::get_or_init_atom(scope, c"Connection")?,
                    js::class::get_or_init_atom(scope, c"close")?,
                ],
            )?;
            let status = scope.root_value(js::value::from_f64(400.0));
            Function::call_by_name(
                scope,
                res.handle(),
                c"writeHead",
                &[status, headers.to_jsval_throwing(scope)?],
            )?;
            Function::call_by_name(scope, res.handle(), c"end", js::function::EmptyArgs)?;
            return Ok(false);
        }
        let max = number_or(max_requests, 0.0);
        let count = if max > 0.0 {
            let count = {
                let mut data = state.data_mut();
                data.requests_count += 1.0;
                data.requests_count
            };
            res.set_property(scope, c"maxRequestsOnConnectionReached", max <= count)?;
            count
        } else {
            0.0
        };
        let expect = super::incoming::header_text(scope, req, "expect")?;
        if max > 0.0 && max < count {
            handled = true;
            crate::events::emit(
                scope,
                server,
                c"dropRequest",
                &[req_value, socket.to_jsval_throwing(scope)?],
            )?;
            let status = scope.root_value(js::value::from_f64(503.0));
            Function::call_by_name(scope, res.handle(), c"writeHead", &[status])?;
            Function::call_by_name(scope, res.handle(), c"end", js::function::EmptyArgs)?;
        } else if let Some(expect) = expect {
            handled = true;
            if super::wire::has_word(&expect, "100-continue") {
                res.set_property(scope, c"_expect_continue", true)?;
                let listeners = crate::events::listener_count(
                    scope,
                    server,
                    js::class::get_or_init_atom(scope, c"checkContinue")?,
                )?;
                if listeners > 0.0 {
                    crate::events::emit(scope, server, c"checkContinue", &[req_value, res_value])?;
                } else {
                    Function::call_by_name(
                        scope,
                        res.handle(),
                        c"writeContinue",
                        js::function::EmptyArgs,
                    )?;
                    crate::events::emit(scope, server, c"request", &[req_value, res_value])?;
                }
            } else if crate::events::listener_count(
                scope,
                server,
                js::class::get_or_init_atom(scope, c"checkExpectation")?,
            )? > 0.0
            {
                crate::events::emit(scope, server, c"checkExpectation", &[req_value, res_value])?;
            } else {
                let status = scope.root_value(js::value::from_f64(417.0));
                Function::call_by_name(scope, res.handle(), c"writeHead", &[status])?;
                Function::call_by_name(scope, res.handle(), c"end", js::function::EmptyArgs)?;
            }
        }
    }
    if !handled {
        crate::events::emit(scope, server, c"request", &[req_value, res_value])?;
    }
    Ok(false)
}

/// Set the properties of `message`, which a server publishes on a diagnostics channel, for the
/// request `req` to `server` from `socket` and its response `res`.
fn set_exchange(
    scope: &Scope<'_>,
    message: Object<'_>,
    req: Object<'_>,
    res: Object<'_>,
    socket: Object<'_>,
    server: Object<'_>,
) -> Result<(), ExnThrown> {
    message.set_property(scope, c"request", req)?;
    message.set_property(scope, c"response", res)?;
    message.set_property(scope, c"socket", socket)?;
    message.set_property(scope, c"server", server)
}

/// Give the response `res` the socket `socket` through its `assignSocket`.
fn assign_socket(scope: &Scope<'_>, res: Object<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let socket = socket.to_jsval_throwing(scope)?;
    call_method(
        scope,
        res,
        c"assignSocket",
        server_response_class::natives::assign_socket,
        &[socket],
        |scope| server_response_class::assign_socket(scope, res, socket),
        |_| (),
    )
}

/// Restore the server's timeout on `socket` if the keep-alive timeout replaced it.
fn reset_socket_timeout(
    scope: &Scope<'_>,
    server: Object<'_>,
    socket: Object<'_>,
    state: ConnectionState<'_>,
) -> Result<(), ExnThrown> {
    if !std::mem::take(&mut state.data_mut().keep_alive_timeout_set) {
        return Ok(());
    }
    let timeout = server.get_property(scope, c"timeout")?;
    let timeout = if js::conversion::to_boolean(timeout) {
        timeout
    } else {
        scope.root_value(js::value::from_f64(0.0))
    };
    Function::call_by_name(scope, socket.handle(), c"setTimeout", &[timeout])?;
    Ok(())
}

/// Close `socket` once it wrote everything, through its `destroySoon` if it has one.
pub(super) fn destroy_soon(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let method = if crate::support::has_method(scope, socket, c"destroySoon")? {
        c"destroySoon"
    } else {
        c"end"
    };
    Function::call_by_name(scope, socket.handle(), method, js::function::EmptyArgs)?;
    Ok(())
}

/// The property `name` of `server` if it is a finite number of at least 0, and `default`
/// otherwise.
fn timeout_property(
    scope: &Scope<'_>,
    server: Object<'_>,
    name: &'static std::ffi::CStr,
    default: f64,
) -> Result<f64, ExnThrown> {
    let value = server.get_property(scope, name)?;
    if !value.is_number() {
        return Ok(default);
    }
    let value = value.to_number();
    Ok(if value.is_finite() && value >= 0.0 {
        value
    } else {
        default
    })
}

/// The `finish` listener of a response of a connection, whose `this` is the response: publish it on
/// the `http.server.response.finish` channel, read the rest of the request if nothing reads it,
/// detach the response and the request's `signal` from the socket, and close the connection if the
/// response was the last, or give the socket to the next response, as Node.js's `resOnFinish` does. Between requests, the socket times out after
/// the server's `keepAliveTimeout` plus `keepAliveTimeoutBuffer`, or doesn't time out if
/// `keepAliveTimeout` isn't a finite number above 0. After a response that finishes once `close`
/// was called on the server, the connection is destroyed if it is still between requests
/// [`CLOSING_IDLE_DELAY`] milliseconds later. The socket of a served request closes.
fn res_on_finish(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let res = crate::support::this_object(scope, &args)?;
    let response = super::outgoing::state_of(scope, res)?;
    let (req, state) = {
        let data = response.data();
        (data.request.get(scope), data.connection.get(scope))
    };
    let (Some(req), Some(state)) = (req, state) else {
        return Ok(js::value::undefined());
    };
    let (socket, server) = (socket_of(scope, state), server_of(scope, state));
    publish(scope, Topic::HttpServerResponseFinish, |message| {
        set_exchange(scope, message, req, res, socket, server)
    })?;
    state.data_mut().incoming.pop_front();
    super::incoming::detach_abort_signal(scope, req)?;
    let resume_scheduled = crate::stream::readable_resume_scheduled(scope, req)?;
    if !js::conversion::to_boolean(req.get_property(scope, c"_consuming")?) && !resume_scheduled {
        call_method(
            scope,
            req,
            c"_dump",
            incoming_message_class::natives::dump,
            &[],
            |scope| Ok(incoming_message_class::dump(scope, req)?),
            |_| (),
        )?;
    }
    let socket_value = socket.to_jsval_throwing(scope)?;
    call_method(
        scope,
        res,
        c"detachSocket",
        server_response_class::natives::detach_socket,
        &[socket_value],
        |scope| {
            Ok(server_response_class::detach_socket(
                scope,
                res,
                socket_value,
            )?)
        },
        |_| (),
    )?;
    clear_incoming(scope, state, req)?;
    js::jobs::queue_native_tick(scope, emit_close_tick, res, &[])?;
    if let Some(socket) = host_socket_of(scope, state) {
        super::served::close(scope, socket)?;
        return Ok(js::value::undefined());
    }
    let waiting = !state.data().outgoing.is_empty();
    if js::conversion::to_boolean(res.get_property(scope, c"_last")?) {
        destroy_soon(scope, socket)?;
    } else if !waiting {
        let closing = server_class::state_of(scope, server)?.data().closing;
        if closing {
            let check = crate::support::shared_function(scope, close_if_idle, 0)?;
            let check =
                js::Callable::from_jsval_throwing(scope, check.to_jsval_throwing(scope)?, ())?;
            if let Some(id) = core_runtime::event_loop::timer::start_timer(
                scope,
                check,
                state.as_object().to_jsval_throwing(scope)?,
                &[],
                Duration::from_millis(CLOSING_IDLE_DELAY),
                false,
                None,
            ) {
                core_runtime::event_loop::with_active_event_loop(|el| {
                    el.set_js_timer_ref(id, false)
                });
            }
            return Ok(js::value::undefined());
        }
        let timeout = timeout_property(scope, server, c"keepAliveTimeout", 0.0)?;
        let buffer = timeout_property(scope, server, c"keepAliveTimeoutBuffer", 1000.0)?;
        if timeout != 0.0 && crate::support::has_method(scope, socket, c"setTimeout")? {
            let delay = scope.root_value(js::value::from_f64(timeout + buffer));
            Function::call_by_name(scope, socket.handle(), c"setTimeout", &[delay])?;
            state.data_mut().keep_alive_timeout_set = true;
        }
    } else {
        let next = {
            let mut data = state.data_mut();
            let next = data.outgoing.front().map(|next| next.get(scope));
            drop(data.outgoing.pop_front());
            next
        };
        let Some(next) = next else {
            return Ok(js::value::undefined());
        };
        assign_socket(scope, next, socket)?;
    }
    Ok(js::value::undefined())
}

/// The timer callback for a connection of a closed server, whose `this` is the connection:
/// destroy the socket if it is between requests and has no response in progress.
fn close_if_idle(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = crate::support::this_object(scope, &args)?;
    let state = this
        .cast::<ConnectionState>()
        .map_err(|_| js::error::TypeError("not a connection".into()).throw(scope))?;
    let (socket, writing, active) = {
        let data = state.data();
        let active = match data.parser.get(scope) {
            Some(handle) => handle.data().parser.active(),
            None => true,
        };
        (data.socket.get(scope), data.current.is_some(), active)
    };
    if socket_destroyed(scope, socket)? || writing || active {
        return Ok(js::value::undefined());
    }
    Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
    Ok(js::value::undefined())
}

/// Clear the request the parser of the connection `state` parses if it is `req`, once `req`
/// ended, as Node.js's `clearIncoming` does.
fn clear_incoming(
    scope: &Scope<'_>,
    state: ConnectionState<'_>,
    req: Object<'_>,
) -> Result<(), ExnThrown> {
    let Some(handle) = state.data().parser.get(scope) else {
        return Ok(());
    };
    let parsing = handle
        .data()
        .incoming
        .get(scope)
        .is_some_and(|incoming| incoming.handle().get() == req.handle().get());
    if !parsing {
        return Ok(());
    }
    let ended = crate::stream::state::ReadableSide::try_of(scope, req)?
        .is_some_and(|side| side.has(crate::stream::state::R::END_EMITTED));
    if ended {
        handle.data_mut().incoming = None;
    } else {
        let listener = crate::support::shared_function(scope, clear_incoming_on_end, 0)?;
        crate::events::listen(scope, req, c"on", c"end", listener)?;
    }
    Ok(())
}

/// The `end` listener of a request whose parser waits for its end, whose `this` is the request.
/// It calls [`clear_incoming`] for the request's connection.
fn clear_incoming_on_end(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let req = crate::support::this_object(scope, &args)?;
    let connection = match super::incoming::try_state_of(scope, req)? {
        Some(state) => state.data().wire.get(scope),
        None => None,
    };
    if let Some(connection) = connection {
        clear_incoming(scope, connection, req)?;
    }
    Ok(js::value::undefined())
}

/// The `end` listener of a connection, whose payload is the connection: report a request the
/// peer cut off, end a request whose body lasts until the connection's end, and otherwise end the
/// socket, as Node.js's `socketOnEnd` does.
fn socket_on_end(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<ConnectionState>(scope, payload);
    let (socket, server) = {
        let data = state.data();
        (data.socket.get(scope), data.server.get(scope))
    };
    let handle = state.data().parser.get(scope);
    let result = match handle {
        Some(handle) => handle.data_mut().parser.finish(),
        None => Ok(None),
    };
    match result {
        Err(error) => {
            let raw = new_buffer(scope, &[])?.to_jsval_throwing(scope)?;
            let error = parse_error_value(scope, &error, raw)?;
            socket_error(scope, state, error)?;
            return Ok(js::value::undefined());
        }
        Ok(Some(Event::Complete(trailers))) => {
            if let Some(handle) = handle {
                on_complete(scope, state, handle, trailers)?;
            }
        }
        Ok(_) => {}
    }
    let (last, current) = {
        let data = state.data();
        (
            data.outgoing.back().map(|last| last.get(scope)),
            data.current.get(scope),
        )
    };
    if !js::conversion::to_boolean(server.get_property(scope, c"httpAllowHalfOpen")?) {
        Function::call_by_name(scope, socket.handle(), c"end", js::function::EmptyArgs)?;
    } else if let Some(last) = last {
        last.set_property(scope, c"_last", true)?;
    } else if let Some(message) = current {
        message.set_property(scope, c"_last", true)?;
    } else {
        Function::call_by_name(scope, socket.handle(), c"end", js::function::EmptyArgs)?;
    }
    Ok(js::value::undefined())
}

/// The `close` listener of a connection, whose payload is the connection: release the parser and
/// destroy the requests and responses still waiting with an `ECONNRESET` error, as Node.js's
/// `socketOnClose` does.
fn socket_on_close(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    close(scope, cast_payload::<ConnectionState>(scope, payload))?;
    Ok(js::value::undefined())
}

/// Release the connection `state`, whose socket closed, and destroy its waiting requests and
/// responses with an `ECONNRESET` error.
pub(super) fn close(scope: &Scope<'_>, state: ConnectionState<'_>) -> Result<(), ExnThrown> {
    free_parser(scope, state)?;
    let waiting: Vec<Object<'_>> = {
        let mut data = state.data_mut();
        let waiting = data
            .incoming
            .iter()
            .chain(&data.outgoing)
            .map(|message| message.get(scope))
            .collect();
        data.incoming.clear();
        data.outgoing.clear();
        waiting
    };
    for message in waiting {
        let error = NodeError::new(ErrorKind::Error, "ECONNRESET", "aborted").to_value(scope)?;
        Function::call_by_name(scope, message.handle(), c"destroy", &[error])?;
    }
    Ok(())
}

/// Resume the socket of the connection `state` once the responses waiting for it queue less than
/// its high water mark, and emit `drain` on its current response once that has nothing left to
/// write, as Node.js's `socketOnDrain` does.
pub(super) fn drain(scope: &Scope<'_>, state: ConnectionState<'_>) -> Result<(), ExnThrown> {
    let (socket, paused, outgoing_data, current) = {
        let data = state.data();
        (
            data.socket.get(scope),
            data.paused,
            data.outgoing_data,
            data.current.get(scope),
        )
    };
    let high_water_mark = match crate::stream::state::WritableSide::try_of(scope, socket)? {
        Some(side) => side.get().high_water_mark,
        None => socket.num(scope, c"writableHighWaterMark")?,
    };
    if paused && outgoing_data <= high_water_mark {
        state.data_mut().paused = false;
        socket.set_property(scope, c"_paused", false)?;
        Function::call_by_name(scope, socket.handle(), c"resume", js::function::EmptyArgs)?;
    }
    let Some(message) = current else {
        return Ok(());
    };
    let response = super::outgoing::state_of(scope, message)?;
    let (ended, need_drain, output) = {
        let data = response.data();
        (data.ended, data.need_drain, data.output_size)
    };
    let pending = output + super::outgoing::socket_writable_length(scope, socket)?;
    if !ended && need_drain && pending == 0.0 {
        response.data_mut().need_drain = false;
        crate::events::emit(scope, message, c"drain", &[])?;
    }
    Ok(())
}

/// The `drain` listener of a connection, whose payload is the connection.
fn socket_on_drain(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    drain(scope, cast_payload::<ConnectionState>(scope, payload))?;
    Ok(js::value::undefined())
}

/// Add `delta` to the bytes the responses of the connection `state` queued, and resume the
/// socket or emit `drain` as that allows.
pub(super) fn update_outgoing_data(
    scope: &Scope<'_>,
    state: ConnectionState<'_>,
    delta: f64,
) -> Result<(), ExnThrown> {
    state.data_mut().outgoing_data += delta;
    drain(scope, state)
}

/// The response a server writes to a connection whose request failed with the error code `code`.
fn error_response(code: &str) -> &'static [u8] {
    match code {
        "HPE_HEADER_OVERFLOW" => {
            b"HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\n\r\n"
        }
        "HPE_CHUNK_EXTENSIONS_OVERFLOW" => {
            b"HTTP/1.1 413 Payload Too Large\r\nConnection: close\r\n\r\n"
        }
        "ERR_HTTP_REQUEST_TIMEOUT" => b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n",
        _ => b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n",
    }
}

/// Report the error `error` of the connection `state` as Node.js's `socketOnError` does: emit
/// `clientError` on the server with the error and the socket, or, without listeners, write the
/// response for the error unless the current response sent its header, and destroy the socket.
fn socket_error(
    scope: &Scope<'_>,
    state: ConnectionState<'_>,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let (socket, server, error_listener, current) = {
        let data = state.data();
        (
            data.socket.get(scope),
            data.server.get(scope),
            data.listeners.get(4).map(|listener| listener.get(scope)),
            data.current.get(scope),
        )
    };
    if let Some(listener) = error_listener {
        crate::events::listen(scope, socket, c"removeListener", c"error", listener)?;
    }
    let error_event = js::class::get_or_init_atom(scope, c"error")?;
    let noop = crate::support::nop(scope)?;
    let noops = Function::call_by_name(
        scope,
        socket.handle(),
        c"listenerCount",
        &[error_event, noop.to_jsval_throwing(scope)?],
    )?;
    if !js::conversion::to_boolean(noops) {
        crate::events::listen(scope, socket, c"on", c"error", noop)?;
    }
    let handled = crate::events::emit(
        scope,
        server,
        c"clientError",
        &[error, socket.to_jsval_throwing(scope)?],
    )?;
    if handled {
        return Ok(());
    }
    let header_sent = match current {
        Some(message) => {
            let response = super::outgoing::state_of(scope, message)?;
            let data = response.data();
            data.header_stored && data.header.is_none()
        }
        None => false,
    };
    if super::wire::socket_writable(scope, socket)? && !header_sent {
        let code = match Object::from_raw_value(scope, *error) {
            Ok(error) => crate::support::rust_string(scope, error.get_property(scope, c"code")?),
            Err(_) => None,
        };
        let response = error_response(code.as_deref().unwrap_or_default());
        let response = new_buffer(scope, response)?.to_jsval_throwing(scope)?;
        Function::call_by_name(scope, socket.handle(), c"write", &[response])?;
    }
    Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
    Ok(())
}

/// The `error` listener of a connection, whose payload is the connection.
fn socket_on_error(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    socket_error(
        scope,
        cast_payload::<ConnectionState>(scope, payload),
        args.get(0),
    )?;
    Ok(js::value::undefined())
}

/// The `timeout` listener of a connection, whose payload is the connection.
fn socket_on_timeout(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    time_out(scope, cast_payload::<ConnectionState>(scope, payload))?;
    Ok(js::value::undefined())
}

/// Emit `timeout` with the socket of the connection `state` on the request being received, the
/// current response and the server, and destroy the socket if none of them has a listener, as
/// Node.js's `socketOnTimeout` does.
pub(super) fn time_out(scope: &Scope<'_>, state: ConnectionState<'_>) -> Result<(), ExnThrown> {
    let (socket, server, req, res) = {
        let data = state.data();
        let req = match data.parser.get(scope) {
            Some(handle) => handle.data().incoming.get(scope),
            None => data.incoming.front().map(|req| req.get(scope)),
        };
        (
            data.socket.get(scope),
            data.server.get(scope),
            req,
            data.current.get(scope),
        )
    };
    let socket_value = socket.to_jsval_throwing(scope)?;
    let mut handled = false;
    if let Some(req) = req {
        if !js::conversion::to_boolean(req.get_property(scope, c"complete")?) {
            handled |= crate::events::emit(scope, req, c"timeout", &[socket_value])?;
        }
    }
    if let Some(res) = res {
        handled |= crate::events::emit(scope, res, c"timeout", &[socket_value])?;
    }
    handled |= crate::events::emit(scope, server, c"timeout", &[socket_value])?;
    if !handled {
        Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
    }
    Ok(())
}

/// Destroy the open connections of `server`, or only those between requests and without a
/// response in progress if `idle_only`. As in Node.js, a connection that hasn't received a
/// complete request isn't between requests.
pub(super) fn close_connections(
    scope: &Scope<'_>,
    server: Object<'_>,
    idle_only: bool,
) -> Result<(), ExnThrown> {
    let connections: Vec<Object<'_>> = server_class::state_of(scope, server)?
        .data()
        .connections
        .iter()
        .map(|connection| connection.get(scope))
        .collect();
    for connection in connections {
        let Ok(state) = connection.cast::<ConnectionState>() else {
            continue;
        };
        let (socket, active, current) = {
            let data = state.data();
            let active = !data.received_request
                || data
                    .parser
                    .get(scope)
                    .is_some_and(|handle| handle.data().parser.active());
            (data.socket.get(scope), active, data.current.get(scope))
        };
        if idle_only {
            if active {
                continue;
            }
            if let Some(message) = current {
                if !super::outgoing::state_of(scope, message)?.data().ended {
                    continue;
                }
            }
        }
        Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
    }
    Ok(())
}

/// The callback of the timer that checks the connections of a listening server, whose `this` is
/// the server: fail the requests that exceeded the server's `headersTimeout` or `requestTimeout`
/// with `ERR_HTTP_REQUEST_TIMEOUT`, as Node.js's `checkConnections` does.
fn check_connections(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let server = crate::support::this_object(scope, &args)?;
    let headers_timeout = timeout_property(scope, server, c"headersTimeout", 0.0)?;
    let request_timeout = timeout_property(scope, server, c"requestTimeout", 0.0)?;
    if headers_timeout == 0.0 && request_timeout == 0.0 {
        return Ok(js::value::undefined());
    }
    let connections: Vec<Object<'_>> = server_class::state_of(scope, server)?
        .data()
        .connections
        .iter()
        .map(|connection| connection.get(scope))
        .collect();
    let now = crate::support::now_ms();
    for connection in connections {
        let Ok(state) = connection.cast::<ConnectionState>() else {
            continue;
        };
        let Some(handle) = state.data().parser.get(scope) else {
            continue;
        };
        let expired = {
            let mut data = handle.data_mut();
            let expired = data.parser.expired(now, headers_timeout, request_timeout);
            if expired {
                data.parser.forget_start();
            }
            expired
        };
        if expired {
            let error = NodeError::new(
                ErrorKind::Error,
                "ERR_HTTP_REQUEST_TIMEOUT",
                "Request timeout",
            )
            .to_value(scope)?;
            socket_error(scope, state, error)?;
        }
    }
    Ok(js::value::undefined())
}

/// The `listening` listener of an `http.Server`, whose `this` is the server: check its
/// connections for timed-out requests every `connectionsCheckingInterval` milliseconds, with a
/// timer that doesn't keep the event loop alive.
pub(crate) fn on_listening(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let server = crate::support::this_object(scope, &args)?;
    if !super::server::listens_itself() {
        return Ok(js::value::undefined());
    }
    stop_checking(scope, server)?;
    let interval = server.num(scope, c"connectionsCheckingInterval")?;
    let check = crate::support::shared_function(scope, check_connections, 0)?;
    let check = js::Callable::from_jsval_throwing(scope, check.to_jsval_throwing(scope)?, ())?;
    let delay = Duration::from_millis(interval.max(1.0) as u64);
    let id = core_runtime::event_loop::timer::start_timer(
        scope,
        check,
        server.to_jsval_throwing(scope)?,
        &[],
        delay,
        true,
        None,
    );
    if let Some(id) = id {
        core_runtime::event_loop::with_active_event_loop(|el| el.set_js_timer_ref(id, false));
    }
    server_class::state_of(scope, server)?
        .data_mut()
        .check_timer = id;
    Ok(js::value::undefined())
}

/// Stop checking the connections of `server` for timed-out requests.
pub(super) fn stop_checking(scope: &Scope<'_>, server: Object<'_>) -> Result<(), ExnThrown> {
    let state: HttpServerState<'_> = server_class::state_of(scope, server)?;
    if let Some(id) = state.data_mut().check_timer.take() {
        core_runtime::event_loop::with_active_event_loop(|el| el.clear_js_timer(id));
    }
    Ok(())
}
