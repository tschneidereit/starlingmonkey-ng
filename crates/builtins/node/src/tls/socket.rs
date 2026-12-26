// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `tls.TLSSocket`, ported from Node.js's `lib/internal/tls/wrap.js`.
//!
//! A `TLSSocket` is a `net.Socket` whose connection is a TLS session over the connection below it:
//! its own TCP connection, the connection of another `net.Socket`, whose halves it takes, or a
//! `Duplex`. The handshake runs in one operation of the event loop, or in two for a server, which
//! chooses its certificate between them. Until the handshake completed and the peer was accepted,
//! the socket's writes wait in [`SocketState`](crate::net::socket::SocketState), so no data is sent
//! to a peer that is rejected.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use js::conversion::ToJSVal;
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};
use platform::tls::{
    ClientHello, ClientOptions, Context, NamedGroup, Resumable, ServerOptions, Session, TlsError,
    Verify, VerifyError,
};

use super::link::{handshake, Handshake, SharedSession, StreamPipe, TlsReader, TlsWriter};
use crate::errors::{validate_function, validate_string, ErrorKind, NodeError, Thrown};
use crate::net::socket::{
    socket_class, LinkReader, LinkWriter, ReadError, SocketState, SocketStateImpl, TakenLink,
};
use crate::support::{spawn_cancellable_with_ref, truthy, until_cancelled};

/// The result of a handshake that ended or waits for the server's [`Session::accept`]: the halves
/// of the connection below, and how it ended.
pub(crate) struct Outcome {
    reader: LinkReader,
    writer: LinkWriter,
    handshake: Handshake,
}

/// The state of a `TLSSocket`: the state of the socket, and the session's.
#[core_runtime::jsclass(hidden, extends = SocketState)]
pub(crate) struct TlsSocketState {
    parent: SocketStateImpl,
    #[no_trace]
    context: Option<Arc<Context>>,
    /// The session, once the handshake started.
    #[no_trace]
    session: Option<SharedSession>,
    #[no_trace]
    is_server: bool,
    /// Whether the handshake starts once the socket is connected.
    #[no_trace]
    starting: bool,
    #[no_trace]
    request_ocsp: bool,
    /// Whether a client's peer must have a valid certificate chain, and whether a server rejects
    /// clients without one.
    #[no_trace]
    reject_unauthorized: bool,
    /// Whether a server asks its clients for a certificate.
    #[no_trace]
    request_cert: bool,
    #[no_trace]
    alpn: Vec<Vec<u8>>,
    /// The name a client sends in the server name indication.
    #[no_trace]
    server_name: Option<String>,
    #[no_trace]
    resume: Option<Resumable>,
    /// The socket or stream below, if the socket didn't create its connection.
    below: Option<Heap<js::object::Object>>,
    /// The connection over the stream below, if that isn't a `net.Socket`.
    #[no_trace]
    pipe: Option<Rc<StreamPipe>>,
    #[no_trace]
    outcome: Option<Outcome>,
    /// The options of `tls.connect`, once it created the socket.
    pub(super) connect_options: Option<Heap<js::object::Object>>,
    /// Whether `checkServerIdentity` was an option of the request that the socket was created for.
    #[no_trace]
    pub(super) per_request_check: bool,
    /// Whether the handshake completed.
    #[no_trace]
    established: bool,
    /// Whether `tls.connect` accepted the server, or needn't check it, after which `session` events
    /// are emitted.
    #[no_trace]
    accepted: bool,
    /// Whether errors of the session are emitted as `error` events of the socket, which happens
    /// once the code that created the socket released it, as Node.js's `_releaseControl` does.
    #[no_trace]
    released: bool,
    /// Whether an error ended the session.
    #[no_trace]
    failed: bool,
    /// The sessions the server gave the client that weren't emitted yet, as `Buffer`s.
    sessions: Vec<Heap<js::object::Object>>,
    /// The latest of these.
    last_session: Option<Heap<js::object::Object>>,
    /// The `SNICallback` and `ALPNCallback` options of a server.
    sni_callback: Option<Heap<js::object::Object>>,
    alpn_callback: Option<Heap<js::object::Object>>,
    /// Whether the server that accepted the socket emitted `tlsClientError` for it.
    #[no_trace]
    error_emitted: bool,
}

#[core_runtime::jsmethods]
impl TlsSocketState {}

impl TlsSocketStateImpl {
    /// Whether an error was already reported to the server of the socket. Marks it as reported.
    pub(super) fn report_error_once(&mut self) -> bool {
        !std::mem::replace(&mut self.error_emitted, true)
    }

    pub(super) fn is_released(&self) -> bool {
        self.released
    }
}

/// The options of a socket, which its creator validated.
#[derive(Default)]
pub(super) struct SocketOptions<'s> {
    /// The context, or `None` to take it from the constructor's options.
    pub(super) context: Option<Arc<Context>>,
    pub(super) is_server: bool,
    pub(super) reject_unauthorized: bool,
    pub(super) request_cert: bool,
    pub(super) resume: Option<Resumable>,
    pub(super) sni_callback: Option<Object<'s>>,
}

/// Whether `socket` is a TLS socket created for a request with its own `checkServerIdentity`, which
/// no other request may use.
pub(crate) fn has_per_request_check(
    scope: &Scope<'_>,
    socket: Object<'_>,
) -> Result<bool, ExnThrown> {
    Ok(tls_socket_class::try_state_of(scope, socket)?
        .is_some_and(|state| state.data().per_request_check))
}

/// Mark `socket` as [`has_per_request_check`] describes.
pub(crate) fn mark_per_request_check(
    scope: &Scope<'_>,
    socket: Object<'_>,
) -> Result<(), ExnThrown> {
    tls_socket_class::state_of(scope, socket)?
        .data_mut()
        .per_request_check = true;
    Ok(())
}

/// The session of `socket`, if its handshake started and it wasn't destroyed.
fn session_of(scope: &Scope<'_>, socket: Object<'_>) -> Result<Option<SharedSession>, ExnThrown> {
    let state = tls_socket_class::state_of(scope, socket)?;
    let session = state.data().session.clone();
    Ok(session.filter(|_| !is_destroyed(scope, socket).unwrap_or(true)))
}

fn is_destroyed(scope: &Scope<'_>, socket: Object<'_>) -> Result<bool, ExnThrown> {
    Ok(socket_class::state_of(scope, socket)?.destroyed(scope))
}

/// Initialize `this` as the `TLSSocket` constructor does, over `below`, a socket or stream, or over
/// a connection that `connect` creates. `given` are the options of the constructor.
pub(super) fn init_socket(
    scope: &Scope<'_>,
    this: Object<'_>,
    below: Option<Object<'_>>,
    given: Object<'_>,
    options: SocketOptions<'_>,
) -> Result<(), Thrown> {
    let tls_options = Object::new_plain(scope)?;
    tls_options.assign(scope, given)?;
    let trace = tls_options.get_property(scope, c"enableTrace")?;
    if !trace.is_null_or_undefined() {
        crate::errors::validate_boolean(scope, trace, "options.enableTrace")?;
    }
    let protocols = tls_options.get_property(scope, c"ALPNProtocols")?;
    let alpn = if js::conversion::to_boolean(protocols) {
        super::connect::alpn_protocols(scope, protocols)?
    } else {
        None
    };
    if let Some(alpn) = &alpn {
        super::connect::set_alpn_buffer(scope, tls_options, alpn)?;
    }
    this.set_property(scope, c"_tlsOptions", tls_options)?;
    this.set_property(scope, c"_secureEstablished", false)?;
    this.set_property(scope, c"secureConnecting", true)?;
    this.set_property(scope, c"servername", HandleValue::null())?;
    this.set_property(scope, c"alpnProtocol", HandleValue::null())?;
    this.set_property(scope, c"authorized", false)?;
    this.set_property(scope, c"authorizationError", HandleValue::null())?;
    this.set_property(scope, c"encrypted", true)?;

    let net_options = Object::new_plain(scope)?;
    let half_open = below.unwrap_or(tls_options);
    let allow_half_open = half_open.get_property(scope, c"allowHalfOpen")?;
    net_options.set_property(scope, c"allowHalfOpen", allow_half_open)?;
    for name in [c"highWaterMark", c"signal", c"blockList"] {
        let value = tls_options.get_property(scope, name)?;
        if !value.is_null_or_undefined() {
            net_options.set_property(scope, name, value)?;
        }
    }
    if below.is_none() {
        net_options.set_property(
            scope,
            c"onread",
            tls_options.get_property(scope, c"onread")?,
        )?;
    }
    let mut given_context = tls_options.get_property(scope, c"secureContext")?;
    if !js::conversion::to_boolean(given_context) {
        given_context = tls_options.get_property(scope, c"credentials")?;
    }
    let context = match options.context {
        Some(context) => context,
        None if js::conversion::to_boolean(given_context) => {
            super::context::context_of(scope, given_context)?
        }
        None => super::context::context_for(scope, tls_options)?,
    };
    socket_class::init(scope, this, Some(net_options.to_jsval_throwing(scope)?))?;
    crate::net::socket::hold_writes(scope, this)?;
    let handle = js::class::create_instance_with::<TlsHandleImpl>(scope, |_| TlsHandleImpl {
        socket: Heap::from(this),
    })?;
    this.set_property(scope, c"_handle", handle.as_object())?;
    this.set_property(scope, c"ssl", handle.as_object())?;

    let SocketOptions {
        context: _,
        is_server,
        reject_unauthorized,
        request_cert,
        resume,
        sni_callback,
    } = options;
    let alpn_callback = if is_server {
        let callback = tls_options.get_property(scope, c"ALPNCallback")?;
        if js::conversion::to_boolean(callback) {
            Some(validate_function(scope, callback, "options.ALPNCallback")?)
        } else {
            None
        }
    } else {
        None
    };
    let request_ocsp = truthy(scope, tls_options, c"requestOCSP")?;
    let state = tls_socket_class::state_of(scope, this)?;
    {
        let mut data = state.data_mut();
        data.context = Some(context);
        data.is_server = is_server;
        data.request_ocsp = request_ocsp;
        data.reject_unauthorized = reject_unauthorized;
        data.request_cert = request_cert;
        data.alpn = alpn.unwrap_or_default();
        data.resume = resume;
        data.sni_callback = sni_callback.map(Heap::from);
        data.alpn_callback = alpn_callback.map(Heap::from);
        data.below = below.map(Heap::from);
    }
    this.set_property(
        scope,
        c"server",
        tls_options.get_property(scope, c"server")?,
    )?;
    this.set_property(scope, c"_requestCert", request_cert || !is_server)?;
    this.set_property(scope, c"_rejectUnauthorized", reject_unauthorized)?;
    let tls_error = this.get_property(scope, c"_tlsError")?;
    if let Ok(tls_error) = Object::from_raw_value(scope, *tls_error) {
        crate::events::listen(scope, this, c"on", c"error", tls_error)?;
    }
    let timeout = tls_options.get_property(scope, c"handshakeTimeout")?;
    if timeout.is_number() && timeout.to_number() > 0.0 {
        let on_timeout = this.get_property(scope, c"_handleTimeout")?;
        Function::call_by_name(scope, this.handle(), c"setTimeout", &[timeout, on_timeout])?;
    }
    match below {
        Some(below) => {
            attach_below(scope, this, below)?;
            if is_server {
                js::jobs::queue_native_tick(scope, start_tick, this, &[])?;
            }
        }
        None => this.set_property(scope, c"connecting", true)?,
    }
    if crate::support::truthy(scope, tls_options, c"pauseOnConnect")? {
        Function::call_by_name(scope, this.handle(), c"pause", js::function::EmptyArgs)?;
    }
    Ok(())
}

/// The value of a TLS socket's `_handle` and `ssl`.
#[core_runtime::jsclass(hidden)]
pub(crate) struct TlsHandle {
    socket: Heap<js::object::Object>,
}

#[core_runtime::jsmethods]
impl TlsHandle {
    /// The socket below. If the socket runs over another stream, it is a `JSStreamSocket` that
    /// isn't connected, whose constructor packages such as `http2-wrapper` use.
    #[getter(name = "_parentWrap")]
    fn parent_wrap<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        let socket = self.data().socket.get(scope);
        let state = tls_socket_class::state_of(scope, socket)?;
        let below = state.data().below.get(scope);
        let Some(below) = below else {
            return Ok(HandleValue::undefined());
        };
        if socket_class::try_state_of(scope, below)?.is_some() {
            return Ok(scope.root_value(below.as_value()));
        }
        let class = crate::net::js_stream::js_stream_socket_class::new_instance(scope)?;
        Ok(scope.root_value(class.as_value()))
    }

    /// Why the certificate chain of the peer isn't valid, or `undefined` if it is or if there is no
    /// session. Code that uses `new tls.TLSSocket()` instead of `tls.connect` checks the peer with
    /// this.
    #[method]
    fn verify_error<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        let socket = self.data().socket.get(scope);
        if session_of(scope, socket)?.is_none() {
            return Ok(HandleValue::undefined());
        }
        match peer_error(scope, socket)? {
            Some(error) => super::verify_error(scope, &error),
            None => Ok(HandleValue::undefined()),
        }
    }
}

/// Make `socket` follow the events of `below`, the socket or stream it runs over.
fn attach_below(scope: &Scope<'_>, socket: Object<'_>, below: Object<'_>) -> Result<(), ExnThrown> {
    let on_error = Function::new_callback(scope, c"", 1, below_failed, socket)?;
    let on_close = Function::new_callback(scope, c"", 0, below_closed, socket)?;
    crate::events::listen(scope, below, c"on", c"error", *on_error)?;
    crate::events::listen(scope, below, c"on", c"close", *on_close)?;
    if socket_class::try_state_of(scope, below)?.is_some() {
        socket.set_property(scope, c"_parent", below)?;
        let connecting = truthy(scope, below, c"connecting")?
            || !js::conversion::to_boolean(below.get_property(scope, c"_handle")?);
        socket.set_property(scope, c"connecting", connecting)?;
        let on_connect = Function::new_callback(scope, c"", 0, below_connected, socket)?;
        return crate::events::listen(scope, below, c"once", c"connect", *on_connect);
    }
    let referenced = socket_class::state_of(scope, socket)?
        .data()
        .referenced
        .clone();
    let pipe = StreamPipe::new(below, referenced);
    // The connection is made of the bytes the stream reads, not of strings or objects.
    for chunk in std::iter::from_fn(|| read_buffered(scope, below).transpose()) {
        pipe.push(Some(chunk?));
    }
    tls_socket_class::state_of(scope, socket)?.data_mut().pipe = Some(pipe);
    let on_data = Function::new_callback(scope, c"", 1, below_read, socket)?;
    let on_end = Function::new_callback(scope, c"", 0, below_ended, socket)?;
    crate::events::listen(scope, below, c"on", c"data", *on_data)?;
    crate::events::listen(scope, below, c"on", c"end", *on_end)
}

/// The bytes `stream` has in its buffer, which are removed, or `None` if it has none.
fn read_buffered(scope: &Scope<'_>, stream: Object<'_>) -> Result<Option<Vec<u8>>, ExnThrown> {
    let length = stream.get_property(scope, c"readableLength")?;
    if !(length.is_number() && length.to_number() > 0.0) {
        return Ok(None);
    }
    let chunk = Function::call_by_name(scope, stream.handle(), c"read", js::function::EmptyArgs)?;
    chunk_bytes(scope, chunk)
}

/// The bytes of `chunk`, a `Buffer` or a string that a stream read, or `None` for `null`.
fn chunk_bytes(scope: &Scope<'_>, chunk: HandleValue<'_>) -> Result<Option<Vec<u8>>, ExnThrown> {
    if chunk.is_null_or_undefined() {
        return Ok(None);
    }
    let latin1 = js::class::get_or_init_atom(scope, c"latin1")?;
    let bytes = crate::support::chunk_bytes(scope, chunk, Some(latin1))
        .map_err(|thrown| thrown.throw(scope))?;
    match bytes {
        Some((bytes, _)) => Ok(Some(bytes)),
        None => Err(
            js::error::TypeError("The stream of a TLS connection must read bytes".into())
                .throw(scope),
        ),
    }
}

/// The `error` listener of the socket or stream below, whose payload is the TLS socket.
fn below_failed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    Function::call_by_name(scope, socket.handle(), c"_emitTLSError", &[args.get(0)])?;
    Ok(js::value::undefined())
}

/// The `close` listener of the socket or stream below, whose payload is the TLS socket.
fn below_closed(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
    Ok(js::value::undefined())
}

/// The `connect` listener of the socket below, whose payload is the TLS socket.
fn below_connected(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    socket.set_property(scope, c"connecting", false)?;
    let starting = || -> Result<bool, ExnThrown> {
        Ok(tls_socket_class::state_of(scope, socket)?.data().starting)
    };
    let before = starting()?;
    if before {
        begin_handshake(scope, socket)?;
    }
    crate::events::emit(scope, socket, c"connect", &[])?;
    if !before && starting()? {
        begin_handshake(scope, socket)?;
    }
    Ok(js::value::undefined())
}

/// The `data` listener of the stream below, whose payload is the TLS socket.
fn below_read(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    let chunk = chunk_bytes(scope, args.get(0))?;
    let state = tls_socket_class::state_of(scope, socket)?;
    let pipe = state.data().pipe.clone();
    if let Some(pipe) = pipe {
        if pipe.push(Some(chunk.unwrap_or_default())) {
            let below = state.data().below.get(scope);
            if let Some(below) = below {
                Function::call_by_name(scope, below.handle(), c"pause", js::function::EmptyArgs)?;
            }
        }
    }
    Ok(js::value::undefined())
}

/// The `end` listener of the stream below, whose payload is the TLS socket.
fn below_ended(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    if let Some(pipe) = &tls_socket_class::state_of(scope, socket)?.data().pipe {
        pipe.push(None);
    }
    Ok(js::value::undefined())
}

/// The tick callback whose payload is a server's TLS socket over another socket or stream: start its
/// handshake, once the code that created the socket had a chance to add listeners.
fn start_tick(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    start(scope, socket)?;
    Ok(js::value::undefined())
}

/// Start the handshake of `socket` once it is connected, as Node.js's `_start` does. The handshake
/// of a client that `tls.connect` didn't create starts with its first write or shutdown.
pub(crate) fn start(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let started = {
        let state = tls_socket_class::state_of(scope, socket)?;
        let mut data = state.data_mut();
        std::mem::replace(&mut data.starting, true)
    };
    if started {
        return Ok(());
    }
    if truthy(scope, socket, c"connecting")? {
        // `connect` emits `connect` for the socket's own connection, and `below_connected` starts
        // the handshake over another socket.
        let own = tls_socket_class::state_of(scope, socket)?
            .data()
            .below
            .is_none();
        if own {
            let on_connect = crate::support::shared_function(scope, on_own_connect, 0)?;
            crate::events::listen(scope, socket, c"once", c"connect", on_connect)?;
        }
        return Ok(());
    }
    begin_handshake(scope, socket)
}

/// The `connect` listener of a TLS socket with its own connection, whose `this` is the socket.
fn on_own_connect(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    begin_handshake(scope, crate::support::this_object(scope, &args)?)?;
    Ok(js::value::undefined())
}

/// Try again to take the connection of the socket below `socket`, whose reads or write ended.
pub(crate) fn connection_available(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    begin_handshake(scope, socket)
}

/// The callback of the empty write to the socket below, whose payload is the TLS socket.
fn below_written(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    let error = args.get(0);
    if js::conversion::to_boolean(error) {
        Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
    } else {
        begin_handshake(scope, socket)?;
    }
    Ok(js::value::undefined())
}

/// Start the handshake of `socket` over its connection, unless it started already or the socket
/// was destroyed. If the socket below still writes or reads, the handshake starts once it is done.
fn begin_handshake(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let state = tls_socket_class::state_of(scope, socket)?;
    if state.data().session.is_some() || is_destroyed(scope, socket)? {
        return Ok(());
    }
    let (below, pipe) = {
        let data = state.data();
        (data.below.get(scope), data.pipe.clone())
    };
    let taken = match (below, pipe) {
        (Some(below), None) => {
            let waiting = below.get_property(scope, c"writableLength")?;
            if waiting.is_number() && waiting.to_number() > 0.0 {
                let written = Function::new_callback(scope, c"", 1, below_written, socket)?;
                let args = [
                    js::class::get_or_init_atom(scope, c"")?,
                    (*written).to_jsval_throwing(scope)?,
                ];
                Function::call_by_name(scope, below.handle(), c"write", &args)?;
                return Ok(());
            }
            crate::net::socket::take_link(scope, below, socket)?
        }
        (_, Some(pipe)) => {
            let (reader, writer) = pipe.halves();
            Some(TakenLink {
                reader,
                writer,
                addresses: (None, None),
            })
        }
        (None, None) => {
            if crate::net::socket::uses_host_client(scope, socket)? {
                return secured_by_host(scope, socket);
            }
            crate::net::socket::take_link(scope, socket, socket)?
        }
    };
    let Some(TakenLink {
        reader,
        writer,
        addresses,
    }) = taken
    else {
        return Ok(());
    };
    let mut received = Vec::new();
    if let Some(below) = below.filter(|_| state.data().pipe.is_none()) {
        while let Some(chunk) = read_buffered(scope, below)? {
            received.extend_from_slice(&chunk);
        }
    }
    let session = match new_session(scope, socket)? {
        Ok(session) => session,
        Err(error) => {
            let error = super::session_error(scope, &error)?;
            Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
            return Ok(());
        }
    };
    state.data_mut().session = Some(Rc::new(RefCell::new(session)));
    run_handshake(scope, socket, reader, writer, addresses, received)
}

/// Mark `socket` as secured by the host's HTTP client, which its requests go through because the
/// host doesn't grant connections. The host verifies the server's certificate.
fn secured_by_host(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    {
        let state = tls_socket_class::state_of(scope, socket)?;
        let mut data = state.data_mut();
        data.established = true;
        data.accepted = true;
    }
    socket.set_property(scope, c"_secureEstablished", true)?;
    socket.set_property(scope, c"secureConnecting", false)?;
    socket.set_property(scope, c"authorized", true)?;
    super::connect::remove_end_listener(scope, socket)?;
    crate::net::socket::secured(scope, socket)
}

/// Whether anything listens to `keylog` on `socket`.
fn logs_keys(scope: &Scope<'_>, socket: Object<'_>) -> Result<bool, ExnThrown> {
    let keylog = js::class::get_or_init_atom(scope, c"keylog")?;
    Ok(crate::events::listener_count(scope, socket, keylog)? > 0.0)
}

/// A session with the options of `socket`.
fn new_session(
    scope: &Scope<'_>,
    socket: Object<'_>,
) -> Result<Result<Session, TlsError>, ExnThrown> {
    let key_log = logs_keys(scope, socket)?;
    let state = tls_socket_class::state_of(scope, socket)?;
    let mut data = state.data_mut();
    if data.is_server {
        return Ok(Ok(Session::server()));
    }
    let options = ClientOptions {
        server_name: data.server_name.clone(),
        alpn: data.alpn.clone(),
        verify: if data.reject_unauthorized {
            Verify::Chain
        } else {
            Verify::Report
        },
        resume: data.resume.take(),
        key_log,
        ocsp: data.request_ocsp,
    };
    let context = data.context.clone().ok_or(ExnThrown)?;
    Ok(Session::client(&context, options))
}

/// Continue the handshake of `socket` over the halves of the connection below, starting with the
/// bytes `received`.
fn run_handshake(
    scope: &Scope<'_>,
    socket: Object<'_>,
    mut reader: LinkReader,
    mut writer: LinkWriter,
    addresses: crate::net::socket::Addresses,
    received: Vec<u8>,
) -> Result<(), ExnThrown> {
    let session = tls_socket_class::state_of(scope, socket)?
        .data()
        .session
        .clone()
        .ok_or(ExnThrown)?;
    let referenced = socket_class::state_of(scope, socket)?
        .data()
        .referenced
        .clone();
    let canceller = spawn_cancellable_with_ref(
        scope,
        socket,
        |cancelled| async move {
            let handshake = handshake(&mut reader, &mut writer, &session, received);
            let handshake = until_cancelled(cancelled, handshake).await?;
            Some(Outcome {
                reader,
                writer,
                handshake,
            })
        },
        |scope, socket, outcome| {
            let state = tls_socket_class::state_of(scope, socket)?;
            state.data_mut().outcome = Some(outcome);
            Ok(scope.root_value(js::value::from_bool(true)))
        },
        handshake_ended,
        referenced,
    )?;
    crate::net::socket::begin_securing(scope, socket, addresses, canceller)
}

/// The completion of [`run_handshake`], which left its [`Outcome`] in the socket's state.
fn handshake_ended(
    scope: &Scope<'_>,
    socket: Object<'_>,
    result: Result<HandleValue<'_>, HandleValue<'_>>,
) -> Result<(), ExnThrown> {
    if result.is_err() {
        return Ok(());
    }
    let outcome = tls_socket_class::state_of(scope, socket)?
        .data_mut()
        .outcome
        .take();
    let Some(Outcome {
        reader,
        writer,
        handshake,
    }) = outcome.filter(|_| !is_destroyed(scope, socket).unwrap_or(true))
    else {
        return Ok(());
    };
    match handshake {
        Handshake::Done(early, closed) => {
            let session = tls_socket_class::state_of(scope, socket)?
                .data()
                .session
                .clone()
                .ok_or(ExnThrown)?;
            let reader = TlsReader::new(reader, Rc::clone(&session), early, closed);
            let is_server = tls_socket_class::state_of(scope, socket)?.data().is_server;
            let writer = TlsWriter::new(writer, session, !is_server);
            crate::net::socket::attach_secured(
                scope,
                socket,
                LinkReader::Tls(Box::new(reader)),
                LinkWriter::Tls(Box::new(writer)),
            )?;
            handshake_done(scope, socket)
        }
        Handshake::ClientHello => {
            tls_socket_class::state_of(scope, socket)?
                .data_mut()
                .outcome = Some(Outcome {
                reader,
                writer,
                handshake: Handshake::ClientHello,
            });
            answer_client(scope, socket)
        }
        Handshake::End => {
            let end = [HandleValue::null()];
            Function::call_by_name(scope, socket.handle(), c"push", &end)?;
            let zero = scope.root_value(js::value::from_f64(0.0));
            Function::call_by_name(scope, socket.handle(), c"read", &[zero])?;
            // The `end` listener of `tls.connect` destroys the socket with an error before this.
            js::jobs::queue_native_tick(scope, destroy_tick, socket, &[])
        }
        Handshake::Failed(ReadError::Tls(error)) => handshake_failed(scope, socket, &error),
        Handshake::Failed(error) => {
            let _ = error.throw(scope);
            let error = js::exception::take_pending(scope).ok_or(ExnThrown)?;
            Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
            Ok(())
        }
    }
}

/// The tick callback whose payload is a socket: destroy it.
fn destroy_tick(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
    Ok(js::value::undefined())
}

/// Destroy `socket`, whose handshake failed with `error`. A server whose client has no valid
/// certificate destroys the socket without an error, as Node.js does.
fn handshake_failed(
    scope: &Scope<'_>,
    socket: Object<'_>,
    error: &TlsError,
) -> Result<(), ExnThrown> {
    emit_key_log(scope, socket)?;
    let is_server = {
        let state = tls_socket_class::state_of(scope, socket)?;
        let mut data = state.data_mut();
        data.failed = true;
        data.is_server
    };
    socket.set_property(scope, c"_hadError", true)?;
    socket.set_property(scope, c"_closeAfterHandlingError", true)?;
    if let TlsError::Verify(error) = error {
        socket.set_property(scope, c"authorizationError", error.code)?;
        if is_server {
            Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
            return Ok(());
        }
    }
    let error = super::session_error(scope, error)?;
    Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
    Ok(())
}

/// Report `error`, which ended the established session of `socket`, as Node.js's `onerror` does: emit
/// it, and end the socket's readable side.
pub(crate) fn session_failed(
    scope: &Scope<'_>,
    socket: Object<'_>,
    error: &TlsError,
) -> Result<(), ExnThrown> {
    let state = tls_socket_class::state_of(scope, socket)?;
    if !std::mem::replace(&mut state.data_mut().failed, true) {
        socket.set_property(scope, c"_hadError", true)?;
        let error = super::session_error(scope, error)?;
        Function::call_by_name(scope, socket.handle(), c"_emitTLSError", &[error])?;
    }
    if is_destroyed(scope, socket)? {
        return Ok(());
    }
    Function::call_by_name(scope, socket.handle(), c"push", &[HandleValue::null()])?;
    let zero = scope.root_value(js::value::from_f64(0.0));
    Function::call_by_name(scope, socket.handle(), c"read", &[zero])?;
    Ok(())
}

/// Emit the lines that the session of `socket` added to its key log as `keylog` events.
fn emit_key_log(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let session = tls_socket_class::state_of(scope, socket)?
        .data()
        .session
        .clone();
    let lines = match session {
        Some(session) => session.borrow_mut().take_key_log(),
        None => Vec::new(),
    };
    for line in lines {
        let line = crate::buffer::new_buffer(scope, line.as_bytes())?;
        crate::events::emit(scope, socket, c"keylog", &[line.to_jsval_throwing(scope)?])?;
    }
    Ok(())
}

/// Emit what the messages that the session of `socket` received changed: the key log, the OCSP
/// response, and the sessions that the client can resume, if anything listens to `session`. Until
/// `tls.connect` accepted the server, the sessions wait.
pub(crate) fn session_changed(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    emit_key_log(scope, socket)?;
    let state = tls_socket_class::state_of(scope, socket)?;
    let session = state.data().session.clone();
    let Some(session) = session else {
        return Ok(());
    };
    let options = state.data().connect_options.get(scope);
    loop {
        let Some(resumable) = session.borrow_mut().take_resumable() else {
            break;
        };
        let host = super::connect::server_identity(scope, options)?;
        let name = super::sessions::store(&host, resumable);
        let buffer = crate::buffer::buffer_from_vec(scope, name)?;
        let mut data = state.data_mut();
        data.sessions.push(Heap::from(buffer));
        data.last_session = Some(Heap::from(buffer));
    }
    if !state.data().accepted {
        return Ok(());
    }
    loop {
        let next = {
            let mut data = state.data_mut();
            if data.sessions.is_empty() {
                break;
            }
            let next = data.sessions[0].get(scope);
            data.sessions.remove(0);
            next
        };
        let session = js::class::get_or_init_atom(scope, c"session")?;
        if crate::events::listener_count(scope, socket, session)? == 0.0 {
            continue;
        }
        crate::events::emit(scope, socket, c"session", &[next.to_jsval_throwing(scope)?])?;
    }
    Ok(())
}

/// Emit `secure` on `socket`, whose handshake completed, as Node.js's `_finishInit` does, and start
/// its writes and reads unless a listener destroyed it, as that of `tls.connect` does if the server
/// isn't accepted.
fn handshake_done(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let state = tls_socket_class::state_of(scope, socket)?;
    let session = state.data().session.clone().ok_or(ExnThrown)?;
    let ocsp = session.borrow_mut().take_ocsp_response();
    if let Some(ocsp) = ocsp {
        let response = if ocsp.is_empty() {
            HandleValue::null()
        } else {
            crate::buffer::buffer_from_vec(scope, ocsp)?.to_jsval_throwing(scope)?
        };
        crate::events::emit(scope, socket, c"OCSPResponse", &[response])?;
        if is_destroyed(scope, socket)? {
            return Ok(());
        }
    }
    session_changed(scope, socket)?;
    let (protocol, server_name) = {
        let session = session.borrow();
        let data = state.data();
        let server_name = if data.is_server {
            session.received_server_name().map(str::to_string)
        } else {
            data.server_name.clone()
        };
        let protocol = session.alpn_protocol().map(<[u8]>::to_vec);
        (protocol, server_name)
    };
    match protocol {
        Some(protocol) => {
            let protocol = String::from_utf8_lossy(&protocol).into_owned();
            socket.set_property(scope, c"alpnProtocol", protocol.as_str())?;
        }
        None => socket.set_property(scope, c"alpnProtocol", false)?,
    }
    if socket.get_property(scope, c"servername")?.is_null() {
        match server_name.filter(|name| !name.is_empty()) {
            Some(name) => socket.set_property(scope, c"servername", name.as_str())?,
            None => socket.set_property(scope, c"servername", false)?,
        }
    }
    state.data_mut().established = true;
    socket.set_property(scope, c"_secureEstablished", true)?;
    if let Ok(options) = Object::from_raw_value(scope, *socket.get_property(scope, c"_tlsOptions")?)
    {
        let timeout = options.get_property(scope, c"handshakeTimeout")?;
        if timeout.is_number() && timeout.to_number() > 0.0 {
            let zero = scope.root_value(js::value::from_f64(0.0));
            let on_timeout = socket.get_property(scope, c"_handleTimeout")?;
            Function::call_by_name(scope, socket.handle(), c"setTimeout", &[zero, on_timeout])?;
        }
    }
    crate::events::emit(scope, socket, c"secure", &[])?;
    if is_destroyed(scope, socket)? {
        return Ok(());
    }
    session_changed(scope, socket)?;
    if is_destroyed(scope, socket)? {
        return Ok(());
    }
    crate::net::socket::secured(scope, socket)
}

/// Why the certificate chain of the peer of `socket` isn't valid, or `None` if it is.
pub(super) fn peer_error(
    scope: &Scope<'_>,
    socket: Object<'_>,
) -> Result<Option<VerifyError>, ExnThrown> {
    let state = tls_socket_class::state_of(scope, socket)?;
    let data = state.data();
    let (Some(session), Some(context)) = (&data.session, &data.context) else {
        return Err(ExnThrown);
    };
    if data.reject_unauthorized {
        // The handshake would have failed.
        return Ok(None);
    }
    let result = session.borrow().verify_peer(&context.trust());
    Ok(result.err())
}

/// Record that `tls.connect` or the server accepted the peer of `socket`.
pub(super) fn accept_peer(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    tls_socket_class::state_of(scope, socket)?
        .data_mut()
        .accepted = true;
    session_changed(scope, socket)
}

/// Choose the certificate and the protocol for the client of `socket`, a server's socket that got
/// the client's first message, through the `SNICallback` option if the client sent a server name.
fn answer_client(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let state = tls_socket_class::state_of(scope, socket)?;
    let session = state.data().session.clone().ok_or(ExnThrown)?;
    let hello = session.borrow().client_hello();
    let callback = state.data().sni_callback.get(scope);
    let name = hello.and_then(|hello| hello.server_name);
    let (Some(callback), Some(name)) = (callback, name) else {
        return accept_client(scope, socket, None);
    };
    socket.set_property(scope, c"servername", name.as_str())?;
    let done = Function::new_callback(scope, c"", 2, context_chosen, socket)?;
    let args = [
        name.as_str().to_jsval_throwing(scope)?,
        (*done).to_jsval_throwing(scope)?,
    ];
    if Function::call(scope, socket, callback, &args).is_err() {
        let error = js::exception::take_pending(scope).ok_or(ExnThrown)?;
        Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
    }
    Ok(())
}

/// The callback of `SNICallback`, whose payload is the socket and whose arguments are an error and
/// the context for the client, or nothing for the server's own.
fn context_chosen(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    let destroy = |error: HandleValue<'_>| -> Result<Value, ExnThrown> {
        Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
        Ok(js::value::undefined())
    };
    let (error, context) = (args.get(0), args.get(1));
    let waiting = tls_socket_class::state_of(scope, socket)?
        .data()
        .outcome
        .is_some();
    if !waiting {
        let error = NodeError::new(
            ErrorKind::Error,
            "ERR_MULTIPLE_CALLBACK",
            "Callback called multiple times",
        );
        return destroy(error.to_value(scope)?);
    }
    if js::conversion::to_boolean(error) {
        return destroy(error);
    }
    let context = if js::conversion::to_boolean(context) {
        match super::context::context_of(scope, context) {
            Ok(context) => Some(context),
            Err(_) => {
                js::exception::clear(scope);
                return destroy(js::error::new_error(
                    scope,
                    js::error::JSExnType::JSEXN_TYPEERR,
                    "Invalid SNI context",
                )?);
            }
        }
    } else {
        None
    };
    accept_client(scope, socket, context)?;
    Ok(js::value::undefined())
}

/// The protocol that the `ALPNCallback` option of `socket` picks for the client that sent `hello`,
/// or `None` if it picks none. An exception, or a protocol the client didn't offer, is the error.
fn picked_protocol(
    scope: &Scope<'_>,
    socket: Object<'_>,
    callback: Object<'_>,
    hello: &ClientHello,
) -> Result<Option<Vec<u8>>, ExnThrown> {
    let argument = Object::new_plain(scope)?;
    match &hello.server_name {
        Some(name) => argument.set_property(scope, c"servername", name.as_str())?,
        None => argument.set_property(scope, c"servername", false)?,
    }
    let offered: Vec<String> = hello
        .alpn
        .iter()
        .map(|protocol| String::from_utf8_lossy(protocol).into_owned())
        .collect();
    let list: Vec<&str> = offered.iter().map(String::as_str).collect();
    argument.set_property(
        scope,
        c"protocols",
        *js::Array::with_contents(scope, &list)?,
    )?;
    let picked = Function::call(
        scope,
        socket,
        callback,
        &[argument.to_jsval_throwing(scope)?],
    )?;
    if picked.is_undefined() {
        return Ok(None);
    }
    let name = crate::errors::js_string(scope, picked)?;
    match offered.iter().position(|protocol| *protocol == name) {
        Some(index) => Ok(Some(hello.alpn[index].clone())),
        None => Err(NodeError::new(
            ErrorKind::TypeError,
            "ERR_TLS_ALPN_CALLBACK_INVALID_RESULT",
            format!(
                "ALPN callback returned a value ({name}) that did not match any of the client's offered protocols ({})",
                offered.join(", ")
            ),
        )
        .throw(scope)),
    }
}

/// Answer the client of `socket`, a server's socket, with `context`, or with the server's own for
/// `None`, and continue the handshake.
fn accept_client(
    scope: &Scope<'_>,
    socket: Object<'_>,
    context: Option<Arc<Context>>,
) -> Result<(), ExnThrown> {
    let state = tls_socket_class::state_of(scope, socket)?;
    if is_destroyed(scope, socket)? {
        return Ok(());
    }
    let Some(outcome) = state.data_mut().outcome.take() else {
        return Ok(());
    };
    let session = state.data().session.clone().ok_or(ExnThrown)?;
    let mut alpn = state.data().alpn.clone();
    let callback = state.data().alpn_callback.get(scope);
    let hello = session.borrow().client_hello();
    let mut failure = None;
    if let (Some(callback), Some(hello)) = (callback, hello.filter(|hello| !hello.alpn.is_empty()))
    {
        match picked_protocol(scope, socket, callback, &hello) {
            Ok(Some(protocol)) => alpn = vec![protocol],
            // No client offers this protocol, so the handshake fails with OpenSSL's error.
            Ok(None) => alpn = vec![b"\0".to_vec()],
            Err(_) => failure = Some(js::exception::take_pending(scope).ok_or(ExnThrown)?),
        }
    }
    if let Some(error) = failure {
        Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
        return Ok(());
    }
    let key_log = logs_keys(scope, socket)?;
    let result = {
        let mut data = state.data_mut();
        let own = data.context.clone().ok_or(ExnThrown)?;
        let options = ServerOptions {
            alpn,
            client_certificate: data.request_cert.then_some(data.reject_unauthorized),
            key_log,
        };
        let context = context.unwrap_or(own);
        let result = session.borrow_mut().accept(&context, options);
        data.context = Some(context);
        result
    };
    let Outcome { reader, writer, .. } = outcome;
    if let Err(error) = result {
        // The alert is sent as far as that is possible without waiting.
        TlsWriter::new(writer, session, false).flush_now();
        return handshake_failed(scope, socket, &error);
    }
    let addresses = crate::net::socket::addresses(scope, socket)?;
    run_handshake(scope, socket, reader, writer, addresses, Vec::new())
}

/// The name, type and size of the key exchange of a session, as `getEphemeralKeyInfo` reports them.
fn key_exchange_info(group: NamedGroup) -> (&'static str, &'static str, Option<u32>) {
    match group {
        NamedGroup::X25519 => ("X25519", "ECDH", Some(253)),
        NamedGroup::secp256r1 => ("prime256v1", "ECDH", Some(256)),
        NamedGroup::secp384r1 => ("secp384r1", "ECDH", Some(384)),
        NamedGroup::X25519MLKEM768 => ("X25519MLKEM768", "TLSGroup", None),
        _ => ("unknown", "TLSGroup", None),
    }
}

#[core_runtime::jsfunction_class(
    name = "TLSSocket",
    extends = "crate::net::socket::socket_class",
    state = "TlsSocketState",
    invalid_this = "crate::errors::invalid_this",
    self_construct
)]
pub mod tls_socket_class {
    use super::*;

    /// <https://nodejs.org/api/tls.html#new-tlstlssocketsocket-options>: a socket that runs TLS over
    /// `socket`, a `net.Socket` or another `Duplex`, or over a connection that `connect` creates.
    /// As in Node.js, a client created this way rather than with `tls.connect` doesn't check the
    /// server's name. It rejects a server without a valid certificate chain if `rejectUnauthorized`
    /// is truthy, where Node.js never does.
    #[constructor(length = 2)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        socket: Option<HandleValue<'_>>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let below = socket.and_then(|socket| Object::from_raw_value(scope, *socket).ok());
        let given = match options.and_then(|options| Object::from_raw_value(scope, *options).ok()) {
            Some(options) => options,
            None => Object::new_plain(scope)?,
        };
        let is_server = truthy(scope, given, c"isServer")?;
        let sni_callback = given.get_property(scope, c"SNICallback")?;
        let sni_callback = if is_server && js::conversion::to_boolean(sni_callback) {
            Some(validate_function(
                scope,
                sni_callback,
                "options.SNICallback",
            )?)
        } else {
            None
        };
        if truthy(scope, given, c"pskCallback")? {
            return Err(super::super::context::unsupported_option("pskCallback").into());
        }
        let session = given.get_property(scope, c"session")?;
        let host = super::super::connect::server_identity(scope, Some(given))?;
        let options = SocketOptions {
            context: None,
            is_server,
            reject_unauthorized: truthy(scope, given, c"rejectUnauthorized")?,
            request_cert: is_server && truthy(scope, given, c"requestCert")?,
            resume: super::super::connect::saved_session(scope, session, &host)?,
            sni_callback,
        };
        init_socket(scope, this, below, given, options)
    }

    /// Destroy the socket below, and then this one.
    #[method(name = "_destroy")]
    pub fn destroy_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        error: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        let below = {
            let state = state_of(scope, this)?;
            let mut data = state.data_mut();
            data.outcome = None;
            data.pipe = None;
            data.below.get(scope)
        };
        // This sends the alert for an error of the session before the connection closes.
        crate::net::socket::flush_alert(scope, this)?;
        if let Some(below) = below {
            Function::call_by_name(scope, below.handle(), c"destroy", js::function::EmptyArgs)?;
        }
        this.set_property(scope, c"ssl", HandleValue::null())?;
        socket_class::destroy_impl(scope, this, error, callback)
    }

    /// Start the handshake once the socket is connected, as Node.js's `_start` does.
    #[method(name = "_start")]
    pub fn start_impl(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        super::start(scope, this)
    }

    /// Emit `error` through [`tls_error_impl`], as Node.js's `_emitTLSError` does.
    #[method(name = "_emitTLSError")]
    pub fn emit_tls_error_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        error: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        let error = Function::call_by_name(scope, this.handle(), c"_tlsError", &[error])?;
        if js::conversion::to_boolean(error) {
            crate::events::emit(scope, this, c"error", &[error])?;
        }
        Ok(())
    }

    /// Emit `_tlsError` with `error`, and return `error` if the socket was released to its user, as
    /// Node.js's `_tlsError` does.
    #[method(name = "_tlsError")]
    pub fn tls_error_impl<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        error: HandleValue<'_>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        crate::events::emit(scope, this, c"_tlsError", &[error])?;
        let released = state_of(scope, this)?.data().released;
        Ok(if released {
            scope.root_value(error.get())
        } else {
            HandleValue::null()
        })
    }

    /// Release the socket to its user, who gets its errors from now on. Returns `false` if it was
    /// released before.
    #[method(name = "_releaseControl")]
    pub fn release_control_impl(scope: &Scope<'_>, this: Object<'_>) -> Result<bool, ExnThrown> {
        if std::mem::replace(&mut state_of(scope, this)?.data_mut().released, true) {
            return Ok(false);
        }
        let tls_error = this.get_property(scope, c"_tlsError")?;
        if let Ok(tls_error) = Object::from_raw_value(scope, *tls_error) {
            crate::events::listen(scope, this, c"removeListener", c"error", tls_error)?;
        }
        Ok(true)
    }

    /// The `timeout` listener of a socket with the `handshakeTimeout` option.
    #[method(name = "_handleTimeout")]
    pub fn handle_timeout_impl(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let error = NodeError::new(
            ErrorKind::Error,
            "ERR_TLS_HANDSHAKE_TIMEOUT",
            "TLS handshake timeout",
        )
        .to_value(scope)?;
        Function::call_by_name(scope, this.handle(), c"_emitTLSError", &[error])?;
        Ok(())
    }

    /// <https://nodejs.org/api/tls.html#tlssocketdisablerenegotiation>: has no effect, since the
    /// runtime doesn't support renegotiation.
    pub fn disable_renegotiation() {}

    /// <https://nodejs.org/api/tls.html#tlssocketrenegotiateoptions-callback>: `callback` gets
    /// `ERR_TLS_RENEGOTIATION_UNSUPPORTED`.
    #[method(length = 2)]
    pub fn renegotiate<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        options: HandleValue<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        crate::errors::validate_object(scope, options, "options")?;
        let callback = callback.filter(|callback| !callback.is_undefined());
        if let Some(callback) = callback {
            validate_function(scope, callback, "callback")?;
        }
        if is_destroyed(scope, this)? {
            return Ok(HandleValue::undefined());
        }
        if let Some(callback) = callback {
            let error = NodeError::new(
                ErrorKind::Error,
                "ERR_TLS_RENEGOTIATION_UNSUPPORTED",
                "TLS session renegotiation is unsupported by this TLS implementation",
            )
            .to_value(scope)?;
            crate::support::next_tick_call(scope, callback, &[error])?;
        }
        Ok(scope.root_value(js::value::from_bool(false)))
    }

    /// <https://nodejs.org/api/tls.html#tlssocketexportkeyingmateriallength-label-context>
    #[method(length = 3)]
    pub fn export_keying_material<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        length: HandleValue<'_>,
        label: HandleValue<'_>,
        context: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let length = crate::errors::validate_integer(scope, length, "length", 1.0, 4294967295.0)?;
        let label = validate_string(scope, label, "label")?;
        let context = match context.filter(|context| !context.is_undefined()) {
            Some(context) => {
                let view = crate::errors::validate_buffer(scope, context, "context")?;
                Some(view.copy_bytes(scope)?)
            }
            None => None,
        };
        let session = session_of(scope, this)?
            .filter(|session| !session.borrow().is_handshaking())
            .ok_or_else(|| {
                NodeError::new(
                    ErrorKind::Error,
                    "ERR_TLS_INVALID_STATE",
                    "TLS socket connection must be securely established",
                )
            })?;
        let mut output = crate::support::try_filled_vec::<u8>(length as usize)
            .ok_or_else(|| js::error::OutOfMemory.throw(scope))?;
        session
            .borrow()
            .export_keying_material(&mut output, label.as_bytes(), context.as_deref())
            .map_err(|error| super::super::throw_session_error(scope, &error))?;
        Ok(crate::buffer::buffer_from_vec(scope, output)?)
    }

    /// <https://nodejs.org/api/tls.html#tlssocketsetmaxsendfragmentsize>: checks `size`, and
    /// returns whether it is in the range that Node.js accepts. It has no effect on the size of
    /// the fragments.
    pub fn set_max_send_fragment(scope: &Scope<'_>, size: HandleValue<'_>) -> Result<bool, Thrown> {
        let (min, max) = (f64::from(i32::MIN), f64::from(i32::MAX));
        let size = crate::errors::validate_integer(scope, size, "size", min, max)?;
        Ok((512.0..=16384.0).contains(&size))
    }

    /// <https://nodejs.org/api/tls.html#tlssocketsetservernamename>: has an effect before the
    /// handshake starts.
    #[method(name = "setServername")]
    pub fn set_servername(
        scope: &Scope<'_>,
        this: Object<'_>,
        name: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let name = validate_string(scope, name, "name")?;
        let state = state_of(scope, this)?;
        if state.data().is_server {
            return Err(NodeError::new(
                ErrorKind::Error,
                "ERR_TLS_SNI_FROM_SERVER",
                "Cannot issue SNI from a TLS server-side socket",
            )
            .into());
        }
        state.data_mut().server_name = Some(name);
        Ok(())
    }

    /// <https://nodejs.org/api/tls.html#tlssocketsetsessionsession>: has an effect before the
    /// handshake starts, for a session that this instance got from the same host.
    pub fn set_session(
        scope: &Scope<'_>,
        this: Object<'_>,
        session: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        let options = state.data().connect_options.get(scope);
        let host = super::super::connect::server_identity(scope, options)?;
        let session = super::super::connect::saved_session(scope, session, &host)?;
        if session.is_some() {
            state.data_mut().resume = session;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/tls.html#tlssocketgetsession>: the latest session the server gave
    /// the client. The `Buffer` is a name for the session that only this instance can use, and only
    /// once. If the server gave none yet, it names no session, and it is `undefined` before the
    /// handshake completed.
    pub fn get_session<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        if is_destroyed(scope, this)? {
            return Ok(HandleValue::null());
        }
        let last = state_of(scope, this)?.data().last_session.get(scope);
        match last {
            Some(session) => session.to_jsval_throwing(scope),
            None => {
                let established = state_of(scope, this)?.data().established;
                if !established {
                    return Ok(HandleValue::undefined());
                }
                let mut name = [0; 32];
                platform::random::fill(&mut name);
                crate::buffer::new_buffer(scope, &name)?.to_jsval_throwing(scope)
            }
        }
    }

    /// <https://nodejs.org/api/tls.html#tlssocketgetpeercertificatedetailed>: an empty object if
    /// the peer sent no certificate, and `null` for a destroyed socket.
    #[method(length = 1)]
    pub fn get_peer_certificate<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        detailed: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        if is_destroyed(scope, this)? {
            return Ok(HandleValue::null());
        }
        let detailed = detailed.is_some_and(|detailed| js::conversion::to_boolean(detailed));
        let (chain, trust) = {
            let state = state_of(scope, this)?;
            let data = state.data();
            let chain = match &data.session {
                Some(session) => session.borrow().peer_certificates().to_vec(),
                None => Vec::new(),
            };
            let trust = match &data.context {
                Some(context) if detailed => Some(context.trust()),
                _ => None,
            };
            (chain, trust)
        };
        match super::super::certificate::chain_object(scope, &chain, trust.as_ref())? {
            Some(object) => object.to_jsval_throwing(scope),
            None => Object::new_plain(scope)?.to_jsval_throwing(scope),
        }
    }

    /// <https://nodejs.org/api/tls.html#tlssocketgetcertificate>: the socket's own certificate, an
    /// empty object if it has none, and `null` for a destroyed socket.
    pub fn get_certificate<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        if is_destroyed(scope, this)? {
            return Ok(HandleValue::null());
        }
        let context = state_of(scope, this)?.data().context.clone();
        let identity = context
            .as_ref()
            .and_then(|context| context.identities().first());
        let chain = identity.map_or(&[][..], |identity| identity.chain());
        match super::super::certificate::chain_object(scope, chain, None)? {
            Some(object) => object.to_jsval_throwing(scope),
            None => Object::new_plain(scope)?.to_jsval_throwing(scope),
        }
    }

    /// <https://nodejs.org/api/tls.html#tlssocketgetpeerx509certificate>: each certificate that the
    /// peer sent has the next one as its `issuerCertificate`. The result is `undefined` for a
    /// destroyed socket and if the peer sent no certificate.
    #[method(name = "getPeerX509Certificate", length = 1)]
    pub fn get_peer_x509_certificate<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        if is_destroyed(scope, this)? {
            return Ok(HandleValue::undefined());
        }
        let session = session_of(scope, this)?;
        let chain = session.map(|session| session.borrow().peer_certificates().to_vec());
        match crate::crypto::x509::certificate_chain(scope, &chain.unwrap_or_default())? {
            Some(certificate) => certificate.to_jsval_throwing(scope),
            None => Ok(HandleValue::undefined()),
        }
    }

    /// <https://nodejs.org/api/tls.html#tlssocketgetx509certificate>: the socket's own certificate,
    /// or `undefined` for a destroyed socket and if it has none.
    #[method(name = "getX509Certificate")]
    pub fn get_x509_certificate<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        if is_destroyed(scope, this)? {
            return Ok(HandleValue::undefined());
        }
        let context = state_of(scope, this)?.data().context.clone();
        let identity = context
            .as_ref()
            .and_then(|context| context.identities().first());
        let chain = identity.map_or(&[][..], |identity| &identity.chain()[..1]);
        match crate::crypto::x509::certificate_chain(scope, chain)? {
            Some(certificate) => certificate.to_jsval_throwing(scope),
            None => Ok(HandleValue::undefined()),
        }
    }

    /// <https://nodejs.org/api/tls.html#tlssocketgetcipher>: `null` for a destroyed socket, and an
    /// empty object before the handshake completed.
    pub fn get_cipher<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        if is_destroyed(scope, this)? {
            return Ok(HandleValue::null());
        }
        let object = Object::new_plain(scope)?;
        let negotiated = session_of(scope, this)?.and_then(|session| session.borrow().negotiated());
        if let Some((negotiated, cipher)) =
            negotiated.and_then(|negotiated| Some((negotiated, negotiated.cipher?)))
        {
            object.set_property(scope, c"name", cipher.name)?;
            object.set_property(scope, c"standardName", cipher.standard_name)?;
            object.set_property(scope, c"version", negotiated.version)?;
        }
        object.to_jsval_throwing(scope)
    }

    /// <https://nodejs.org/api/tls.html#tlssocketgetprotocol>: `null` for a destroyed socket, and
    /// `unknown` before the handshake completed.
    pub fn get_protocol<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        if is_destroyed(scope, this)? {
            return Ok(HandleValue::null());
        }
        session_of(scope, this)?
            .and_then(|session| session.borrow().negotiated())
            .map_or("unknown", |negotiated| negotiated.version)
            .to_jsval_throwing(scope)
    }

    /// <https://nodejs.org/api/tls.html#tlssocketgetephemeralkeyinfo>: `null` for a server's
    /// socket and for a destroyed one.
    pub fn get_ephemeral_key_info<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        if is_destroyed(scope, this)? || state_of(scope, this)?.data().is_server {
            return Ok(HandleValue::null());
        }
        let object = Object::new_plain(scope)?;
        let group = session_of(scope, this)?
            .and_then(|session| session.borrow().negotiated())
            .and_then(|negotiated| negotiated.key_exchange);
        if let Some(group) = group {
            let (name, kind, size) = key_exchange_info(group);
            object.set_property(scope, c"type", kind)?;
            object.set_property(scope, c"name", name)?;
            match size {
                Some(size) => object.set_property(scope, c"size", f64::from(size))?,
                None => object.set_property(scope, c"size", HandleValue::undefined())?,
            }
        }
        object.to_jsval_throwing(scope)
    }

    /// <https://nodejs.org/api/tls.html#tlssocketissessionreused>
    pub fn is_session_reused(scope: &Scope<'_>, this: Object<'_>) -> Result<bool, ExnThrown> {
        Ok(session_of(scope, this)?
            .and_then(|session| session.borrow().negotiated())
            .is_some_and(|negotiated| negotiated.resumed))
    }

    /// <https://nodejs.org/api/tls.html#tlssocketgetsharedsigalgs>: an empty array.
    #[method(name = "getSharedSigalgs")]
    pub fn get_shared_sigalgs<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
        Ok(*js::Array::new(scope, 0)?)
    }

    /// <https://nodejs.org/api/tls.html#tlssocketgetfinished>: unknown, so `undefined`.
    pub fn get_finished() {}

    /// <https://nodejs.org/api/tls.html#tlssocketgetpeerfinished>: unknown, so `undefined`.
    pub fn get_peer_finished() {}

    /// <https://nodejs.org/api/tls.html#tlssocketgettlsticket>: unknown, so `undefined`.
    #[method(name = "getTLSTicket")]
    pub fn get_tls_ticket() {}

    /// <https://nodejs.org/api/tls.html#tlssocketenabletrace>: has no effect.
    pub fn enable_trace() {}
}
