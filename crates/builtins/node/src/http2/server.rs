// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `Http2Server` and `Http2SecureServer`, a `net.Server` and a `tls.Server` whose connections get
//! an `Http2Session`, ported from Node.js's `lib/internal/http2/core.js`.
//!
//! They listen like the servers of `node:http` (see [`crate::http::server`]): with
//! `--node-http-listen`, they accept connections, and otherwise they serve the requests that the
//! runtime's host received (see [`super::served`]).

use std::time::Duration;

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::headers::object_or_undefined;
use super::session;
use super::settings;
use crate::errors::{validate_function, validate_integer, Thrown};
use crate::http::server::{
    listens_itself, server_class as http_server, store_options, HttpServerState,
    HttpServerStateImpl,
};
use crate::support::{is_true, truthy};

/// The state of an HTTP/2 server.
#[core_runtime::jsclass(hidden, extends = HttpServerState)]
pub(crate) struct Http2ServerState {
    parent: HttpServerStateImpl,
    /// The options, a copy of those given with the defaults.
    options: Option<Heap<js::object::Object>>,
    sessions: Vec<Heap<js::object::Object>>,
}

#[core_runtime::jsmethods]
impl Http2ServerState {}

/// The state of `server`, or `None` if it isn't an HTTP/2 server.
pub(super) fn try_state_of<'s>(
    scope: &'s Scope<'_>,
    server: Object<'s>,
) -> Result<Option<Http2ServerState<'s>>, ExnThrown> {
    match http2_server_class::try_state_of(scope, server)? {
        Some(state) => Ok(Some(state)),
        None => http2_secure_server_class::try_state_of(scope, server),
    }
}

fn state_of<'s>(
    scope: &'s Scope<'_>,
    server: Object<'s>,
) -> Result<Http2ServerState<'s>, ExnThrown> {
    try_state_of(scope, server)?.ok_or_else(|| crate::errors::invalid_this(scope, "Http2Server"))
}

/// The options of `server`.
pub(super) fn options_of<'s>(
    scope: &'s Scope<'_>,
    server: Object<'_>,
) -> Result<Object<'s>, ExnThrown> {
    let options = state_of(scope, server)?.data().options.get(scope);
    match options {
        Some(options) => Ok(options),
        None => Object::new_plain(scope),
    }
}

/// Record that `session` is one of `server`.
pub(super) fn add_session(
    scope: &Scope<'_>,
    server: Object<'_>,
    session: Object<'_>,
) -> Result<(), ExnThrown> {
    state_of(scope, server)?
        .data_mut()
        .sessions
        .push(Heap::from(session));
    Ok(())
}

pub(super) fn remove_session(
    scope: &Scope<'_>,
    server: Object<'_>,
    session: Object<'_>,
) -> Result<(), ExnThrown> {
    state_of(scope, server)?
        .data_mut()
        .sessions
        .retain(|own| own.get(scope).handle().get() != session.handle().get());
    Ok(())
}

/// The classes of the requests and responses of `server`.
pub(super) fn compat_classes<'s>(
    scope: &'s Scope<'_>,
    server: Object<'_>,
) -> Result<(HandleValue<'s>, HandleValue<'s>), ExnThrown> {
    let options = options_of(scope, server)?;
    Ok((
        options.get_property(scope, c"Http2ServerRequest")?,
        options.get_property(scope, c"Http2ServerResponse")?,
    ))
}

/// `options[name]` as an integer between 0 and 2^32 - 1, or `None` if it is `undefined`.
fn uint32_option(
    scope: &Scope<'_>,
    options: Object<'_>,
    name: &'static std::ffi::CStr,
) -> Result<Option<f64>, Thrown> {
    let value = options.get_property(scope, name)?;
    if value.is_undefined() {
        return Ok(None);
    }
    let label = format!("options.{}", name.to_str().unwrap_or_default());
    Ok(Some(validate_integer(
        scope,
        value,
        &label,
        0.0,
        f64::from(u32::MAX),
    )?))
}

/// Check the option `strictSingleValueFields` of `options`, and set its default.
pub(super) fn strict_single_values(scope: &Scope<'_>, options: Object<'_>) -> Result<(), Thrown> {
    let strict = options.get_property(scope, c"strictSingleValueFields")?;
    if strict.is_undefined() {
        options.set_property(scope, c"strictSingleValueFields", true)?;
        return Ok(());
    }
    crate::errors::validate_boolean(scope, strict, "options.strictSingleValueFields")?;
    Ok(())
}

/// A copy of the options `given` of a server with the defaults, as Node.js's `initializeOptions`
/// makes it.
pub(super) fn initialize_options<'s>(
    scope: &'s Scope<'_>,
    given: HandleValue<'_>,
) -> Result<Object<'s>, Thrown> {
    let options = Object::new_plain(scope)?;
    if let Some(given) = object_or_undefined(scope, given, "options", "of type object")? {
        options.assign(scope, given)?;
    }
    let given = options.get_property(scope, c"settings")?;
    let given = object_or_undefined(scope, given, "options.settings", "of type object")?;
    let settings = Object::new_plain(scope)?;
    if let Some(given) = given {
        settings.assign(scope, given)?;
    }
    options.set_property(scope, c"settings", settings)?;
    settings::validate_remote_custom_settings(scope, options)?;
    uint32_option(scope, options, c"maxSessionInvalidFrames")?;
    uint32_option(scope, options, c"maxSessionRejectedStreams")?;
    if uint32_option(scope, options, c"unknownProtocolTimeout")?.is_none() {
        options.set_property(scope, c"unknownProtocolTimeout", 10_000)?;
    }
    strict_single_values(scope, options)?;
    let http1 = Object::new_plain(scope)?;
    if let Ok(given) = Object::from_value(scope, options.get_property(scope, c"http1Options")?) {
        http1.assign(scope, given)?;
    }
    options.set_property(scope, c"http1Options", http1)?;
    for (old, name) in [
        (c"Http1IncomingMessage", c"IncomingMessage"),
        (c"Http1ServerResponse", c"ServerResponse"),
    ] {
        let class = options.get_property(scope, old)?;
        if !class.is_undefined() && http1.get_property(scope, name)?.is_null_or_undefined() {
            http1.set_property(scope, name, class)?;
        }
    }
    if !truthy(scope, options, c"Http2ServerRequest")? {
        let class = super::compat::request_class::class_constructor(scope)?;
        options.set_property(scope, c"Http2ServerRequest", class)?;
    }
    if !truthy(scope, options, c"Http2ServerResponse")? {
        let class = super::compat::response_class::class_constructor(scope)?;
        options.set_property(scope, c"Http2ServerResponse", class)?;
    }
    Ok(options)
}

/// [`initialize_options`] with the options that TLS needs: the protocols, and `server_name` unless
/// the options have one.
pub(super) fn initialize_tls_options<'s>(
    scope: &'s Scope<'_>,
    given: HandleValue<'_>,
    server_name: Option<&str>,
) -> Result<Object<'s>, Thrown> {
    let options = initialize_options(scope, given)?;
    if !truthy(scope, options, c"ALPNCallback")? {
        let mut protocols = vec!["h2"];
        if is_true(options.get_property(scope, c"allowHTTP1")?) {
            protocols.push("http/1.1");
        }
        let protocols = js::Array::with_contents(scope, &protocols)?;
        options.set_property(scope, c"ALPNProtocols", *protocols)?;
    }
    if let Some(name) = server_name {
        if !truthy(scope, options, c"servername")? {
            options.set_property(scope, c"servername", name)?;
        }
    }
    Ok(options)
}

/// The response to a client that doesn't use HTTP/2.
const UNKNOWN_PROTOCOL_RESPONSE: &str = "HTTP/1.0 403 Forbidden\r\n\
    Content-Type: text/plain\r\n\r\n\
    Missing ALPN Protocol, expected `h2` to be available.\n\
    If this is a HTTP request: The server was not \
    configured with the `allowHTTP1` option or a \
    listener for the `unknownProtocol` event.\n";

/// The `connection` or `secureConnection` listener of servers: create a session on the socket. A
/// socket with another protocol is handled as HTTP/1.1 if the `allowHTTP1` option is set, or else
/// goes to the `unknownProtocol` listeners.
fn on_connection(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let server = crate::support::this_object(scope, &args)?;
    let socket = Object::from_jsval_throwing(scope, args.get(0), ())?;
    if socket
        .cast::<crate::http::host_socket::HostSocket>()
        .is_ok()
    {
        // The request of the socket is served without a connection.
        return Ok(js::value::undefined());
    }
    let options = options_of(scope, server)?;
    let protocol = socket.get_property(scope, c"alpnProtocol")?;
    if crate::support::is_false(protocol) || crate::support::is_str(scope, protocol, c"http/1.1")? {
        if is_true(options.get_property(scope, c"allowHTTP1")?) {
            return crate::http::connection::on_connection(scope, args, payload);
        }
        unknown_protocol(scope, server, socket, options)?;
        return Ok(js::value::undefined());
    }
    let session = session::create(scope, options, socket, false, Some(server))
        .map_err(|thrown| thrown.throw(scope))?;
    attach_session(scope, server, session)?;
    Ok(js::value::undefined())
}

/// Forward the events of the new `session` to `server`, and emit `session`.
pub(super) fn attach_session(
    scope: &Scope<'_>,
    server: Object<'_>,
    session: Object<'_>,
) -> Result<(), ExnThrown> {
    let on_stream =
        crate::support::shared_named_function(scope, session_stream, c"sessionOnStream", 4)?;
    let on_error =
        crate::support::shared_named_function(scope, session_error, c"sessionOnError", 1)?;
    let listeners = [(c"stream", on_stream), (c"error", on_error)];
    crate::events::listen_all(scope, session, &listeners)?;
    let timeout = server.get_property(scope, c"timeout")?;
    if js::conversion::to_boolean(timeout) {
        let on_timeout =
            crate::support::shared_named_function(scope, session_timeout, c"sessionOnTimeout", 0)?;
        let args = [timeout, on_timeout.to_jsval_throwing(scope)?];
        Function::call_by_name(scope, session.handle(), c"setTimeout", &args)?;
    }
    let args = [session.to_jsval_throwing(scope)?];
    crate::events::emit(scope, server, c"session", &args)?;
    Ok(())
}

/// Emit `unknownProtocol` for `socket`. If nothing listens to it, respond with an error, and
/// destroy the socket if it doesn't close in time.
fn unknown_protocol(
    scope: &Scope<'_>,
    server: Object<'_>,
    socket: Object<'_>,
    options: Object<'_>,
) -> Result<(), ExnThrown> {
    let args = [socket.to_jsval_throwing(scope)?];
    if crate::events::emit(scope, server, c"unknownProtocol", &args)? {
        return Ok(());
    }
    let timeout = crate::support::Props::num(&options, scope, c"unknownProtocolTimeout")?;
    let destroy = crate::support::shared_function(scope, destroy_unclosed, 0)?;
    let destroy = js::Callable::from_jsval_throwing(scope, destroy.to_jsval_throwing(scope)?, ())?;
    let timer = core_runtime::event_loop::timer::start_timer(
        scope,
        destroy,
        args[0],
        &[],
        Duration::from_millis(timeout.max(1.0) as u64),
        false,
        None,
    );
    if let Some(id) = timer {
        core_runtime::event_loop::with_active_event_loop(|event_loop| {
            event_loop.set_js_timer_ref(id, false)
        });
    }
    Function::call_by_name(scope, socket.handle(), c"end", &[UNKNOWN_PROTOCOL_RESPONSE])?;
    Ok(())
}

/// The timer of [`unknown_protocol`], whose `this` is the socket.
fn destroy_unclosed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = crate::support::this_object(scope, &args)?;
    if !truthy(scope, socket, c"destroyed")? {
        Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
    }
    Ok(js::value::undefined())
}

/// The server of the session that is the `this` of a listener.
fn server_of<'s>(
    scope: &'s Scope<'_>,
    args: &CallbackArgs<'_>,
) -> Result<Option<Object<'s>>, ExnThrown> {
    let session = crate::support::this_object(scope, args)?;
    let server = session::state_of(scope, session)?.data().server.get(scope);
    Ok(server)
}

/// The `stream` listener of sessions: emit it on the server.
fn session_stream(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Some(server) = server_of(scope, &args)? {
        let args = [args.get(0), args.get(1), args.get(2), args.get(3)];
        crate::events::emit(scope, server, c"stream", &args)?;
    }
    Ok(js::value::undefined())
}

/// The `error` listener of sessions: emit `sessionError` on the server.
fn session_error(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Some(server) = server_of(scope, &args)? {
        let args = [args.get(0), scope.root_value(args.this())];
        crate::events::emit(scope, server, c"sessionError", &args)?;
    }
    Ok(js::value::undefined())
}

/// The `timeout` listener of sessions: emit it on the server, or destroy the session if nothing
/// listens to it.
fn session_timeout(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = crate::support::this_object(scope, &args)?;
    let done = {
        let state = session::state_of(scope, session)?;
        let data = state.data();
        data.destroyed || data.closed
    };
    let Some(server) = server_of(scope, &args)?.filter(|_| !done) else {
        return Ok(js::value::undefined());
    };
    let args = [session.to_jsval_throwing(scope)?];
    if !crate::events::emit(scope, server, c"timeout", &args)? {
        Function::call_by_name(scope, session.handle(), c"destroy", js::function::EmptyArgs)?;
    }
    Ok(js::value::undefined())
}

/// The `newListener` listener of servers: the first `request` listener makes the server create
/// requests and responses of the compatibility API for its streams.
fn set_up_compat(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if !crate::support::is_str(scope, args.get(0), c"request")? {
        return Ok(js::value::undefined());
    }
    let server = crate::support::this_object(scope, &args)?;
    let own = crate::support::shared_named_function(scope, set_up_compat, c"setupCompat", 1)?;
    crate::events::listen(scope, server, c"removeListener", c"newListener", own)?;
    let on_stream = Function::new_callback(
        scope,
        c"onServerStream",
        4,
        super::compat::on_server_stream,
        server,
    )?;
    crate::events::listen(scope, server, c"on", c"stream", *on_stream)?;
    Ok(js::value::undefined())
}

/// Set up what both kinds of servers have in common after their constructor's own part.
fn init_server(
    scope: &Scope<'_>,
    server: Object<'_>,
    options: Object<'_>,
    listener: Option<HandleValue<'_>>,
) -> Result<(), ExnThrown> {
    let state = state_of(scope, server)?;
    state.data_mut().options = Some(Heap::from(options));
    server.set_property(scope, c"timeout", 0)?;
    let compat = crate::support::shared_named_function(scope, set_up_compat, c"setupCompat", 1)?;
    crate::events::listen(scope, server, c"on", c"newListener", compat)?;
    if let Some(listener) = listener.filter(|listener| js::function::is_callable(*listener)) {
        let listener = Object::from_jsval_throwing(scope, listener, ())?;
        crate::events::listen(scope, server, c"on", c"request", listener)?;
    }
    Ok(())
}

/// `server.setTimeout(msecs, callback)`.
fn set_server_timeout(
    scope: &Scope<'_>,
    server: Object<'_>,
    msecs: Option<HandleValue<'_>>,
    callback: Option<HandleValue<'_>>,
) -> Result<(), Thrown> {
    let msecs = msecs.unwrap_or(HandleValue::undefined());
    server.set_property(scope, c"timeout", msecs)?;
    if let Some(callback) = callback.filter(|callback| !callback.is_undefined()) {
        let callback = validate_function(scope, callback, "callback")?;
        crate::events::listen(scope, server, c"on", c"timeout", callback)?;
    }
    Ok(())
}

/// `server.updateSettings(settings)`: change the settings of new sessions.
fn update_server_settings(
    scope: &Scope<'_>,
    server: Object<'_>,
    given: HandleValue<'_>,
) -> Result<(), Thrown> {
    let given = object_or_undefined(scope, given, "settings", "of type object")?;
    if let Some(given) = given {
        settings::validate(scope, given)?;
        let options = options_of(scope, server)?;
        let updated = Object::new_plain(scope)?;
        if let Ok(own) = Object::from_value(scope, options.get_property(scope, c"settings")?) {
            updated.assign(scope, own)?;
        }
        updated.assign(scope, given)?;
        options.set_property(scope, c"settings", updated)?;
    }
    Ok(())
}

/// `server.close(callback)`: stop listening, and close the sessions once their streams closed.
fn close_server(
    scope: &Scope<'_>,
    server: Object<'_>,
    callback: Option<HandleValue<'_>>,
) -> Result<(), ExnThrown> {
    http_server::close(scope, server, callback)?;
    let sessions: Vec<Object<'_>> = state_of(scope, server)?
        .data()
        .sessions
        .iter()
        .map(|session| session.get(scope))
        .collect();
    for session in sessions {
        Function::call_by_name(scope, session.handle(), c"close", js::function::EmptyArgs)?;
    }
    Ok(())
}

/// The function `Http2Server.prototype[Symbol.for('nodejs.rejection')]`, whose arguments are the
/// rejection reason of a listener, the event and its arguments: respond with a 500 if a `stream`
/// listener was rejected before it responded, and destroy the stream otherwise. Other events are
/// handled as by an `http.Server`.
fn capture_rejection(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if !crate::support::is_str(scope, args.get(1), c"stream")? {
        return crate::http::server::capture_rejection(scope, args, payload);
    }
    let stream = Object::from_jsval_throwing(scope, args.get(2), ())?;
    if truthy(scope, stream, c"sentHeaders")? {
        super::stream::destroy(scope, stream, args.get(0))?;
    } else {
        let headers = Object::new_plain(scope)?;
        headers.set_property(scope, c":status", 500)?;
        Function::call_by_name(scope, stream.handle(), c"respond", &[headers])?;
        Function::call_by_name(scope, stream.handle(), c"end", js::function::EmptyArgs)?;
    }
    Ok(js::value::undefined())
}

#[core_runtime::jsfunction_class(
    name = "Http2Server",
    extends = "crate::net::server::server_class",
    state = "Http2ServerState",
    invalid_this = "crate::errors::invalid_this",
    class_syntax
)]
pub mod http2_server_class {
    use super::*;

    /// <https://nodejs.org/api/http2.html#class-http2server>: a server whose `request` events go
    /// to `listener`.
    #[constructor(length = 2)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
        listener: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let options = options.unwrap_or(HandleValue::undefined());
        let options = initialize_options(scope, options)?;
        let net_options = options.to_jsval_throwing(scope)?;
        crate::net::server::server_class::init(scope, this, Some(net_options), None)?;
        let on_connection = crate::support::shared_named_function(
            scope,
            super::on_connection,
            c"connectionListener",
            1,
        )?;
        crate::events::listen(scope, this, c"on", c"connection", on_connection)?;
        super::init_server(scope, this, options, listener)?;
        Ok(())
    }

    /// <https://nodejs.org/api/net.html#serverlisten>
    pub fn listen<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        http_server::listen(scope, this, args)
    }

    /// <https://nodejs.org/api/http2.html#serverclosecallback>
    #[method(length = 0)]
    pub fn close(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        super::close_server(scope, this, callback)
    }

    /// <https://nodejs.org/api/http2.html#serversettimeoutmsecs-callback>
    #[method(length = 2)]
    pub fn set_timeout<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        msecs: Option<HandleValue<'_>>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::set_server_timeout(scope, this, msecs, callback)?;
        Ok(this)
    }

    /// <https://nodejs.org/api/http2.html#serverupdatesettingssettings>
    pub fn update_settings(
        scope: &Scope<'_>,
        this: Object<'_>,
        settings: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::update_server_settings(scope, this, settings)
    }

    /// Define `Symbol.for('nodejs.rejection')`.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        let symbol = crate::events::REJECTION.value(scope)?;
        crate::stream::define_symbol_method(scope, proto, symbol, c"", super::capture_rejection)
    }
}

#[core_runtime::jsfunction_class(
    name = "Http2SecureServer",
    extends = "crate::tls::server::server_class",
    state = "Http2ServerState",
    invalid_this = "crate::errors::invalid_this",
    class_syntax
)]
pub mod http2_secure_server_class {
    use super::*;

    /// <https://nodejs.org/api/http2.html#class-http2secureserver>: a server whose `request` events
    /// go to `listener`. A server that accepts connections itself runs TLS over them. Otherwise the
    /// host terminates TLS, and the TLS options have no effect.
    #[constructor(length = 2)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
        listener: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let options = options.unwrap_or(HandleValue::undefined());
        let options = initialize_tls_options(scope, options, None)?;
        let options_value = options.to_jsval_throwing(scope)?;
        let event = if listens_itself() {
            crate::tls::server::server_class::init(scope, this, Some(options_value), None)?;
            c"secureConnection"
        } else {
            crate::net::server::server_class::init(scope, this, Some(options_value), None)?;
            c"connection"
        };
        let on_connection = crate::support::shared_named_function(
            scope,
            super::on_connection,
            c"connectionListener",
            1,
        )?;
        crate::events::listen(scope, this, c"on", event, on_connection)?;
        let allow_http1 = is_true(options.get_property(scope, c"allowHTTP1")?);
        super::init_server(scope, this, options, None)?;
        if allow_http1 {
            let http_options = Object::new_plain(scope)?;
            http_options.assign(scope, options)?;
            let http1 = options.get_property(scope, c"http1Options")?;
            if let Ok(http1) = Object::from_value(scope, http1) {
                http_options.assign(scope, http1)?;
            }
            store_options(scope, this, Some(http_options))?;
            let on_listening =
                crate::support::shared_function(scope, crate::http::connection::on_listening, 0)?;
            crate::events::listen(scope, this, c"on", c"listening", on_listening)?;
        }
        if let Some(listener) = listener.filter(|listener| js::function::is_callable(*listener)) {
            let listener = Object::from_value(scope, listener)?;
            crate::events::listen(scope, this, c"on", c"request", listener)?;
        }
        let on_error =
            crate::support::shared_function(scope, crate::http::server::on_tls_client_error, 2)?;
        crate::events::listen(scope, this, c"on", c"tlsClientError", on_error)?;
        Ok(())
    }

    /// <https://nodejs.org/api/net.html#serverlisten>
    pub fn listen<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        http_server::listen(scope, this, args)
    }

    /// <https://nodejs.org/api/http2.html#serverclosecallback_1>
    #[method(length = 0)]
    pub fn close(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        super::close_server(scope, this, callback)
    }

    /// Destroy the idle HTTP/1.1 connections.
    pub fn close_idle_connections(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        http_server::close_idle_connections(scope, this)
    }

    /// <https://nodejs.org/api/http2.html#serversettimeoutmsecs-callback_1>
    #[method(length = 2)]
    pub fn set_timeout<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        msecs: Option<HandleValue<'_>>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::set_server_timeout(scope, this, msecs, callback)?;
        Ok(this)
    }

    /// <https://nodejs.org/api/http2.html#serverupdatesettingssettings_1>
    pub fn update_settings(
        scope: &Scope<'_>,
        this: Object<'_>,
        settings: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::update_server_settings(scope, this, settings)
    }
}
