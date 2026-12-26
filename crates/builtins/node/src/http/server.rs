// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `http.Server`, a `net.Server` that serves the runtime's incoming requests, or HTTP/1.1
//! connections it accepts itself, and `https.Server`, a `tls.Server` that does the same.
//!
//! When the runtime runs a script as a command with `--node-http-listen`, `listen()` listens
//! through `net.Server`, and the server's `connection` listener handles the HTTP/1.1 requests of
//! each connection (see [`super::connection`]).
//!
//! Otherwise `listen()` adds a `fetch` event listener, and records the server with its port. Each
//! `fetch` event goes to the listening server whose port is the request URL's, or else to the
//! server that listened first, which handles it like a request it parsed from a connection (see
//! [`super::served`]). The status, headers and body the `ServerResponse` writes are the response to
//! the event. When the runtime runs a script as a command without `--node-http-listen`, nothing
//! serves requests, so `listen()` emits an `ERR_SERVE_MODE_REQUIRED` error. In a component without
//! a `wasi:http/handler` export, `listen()` throws that error.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use fetch_event::fetch_event::FetchEvent;
use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::Heap;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::Object;

use super::connection::{ConnectionState, ConnectionStateImpl};
use crate::errors::{
    validate_integer, validate_plain_object, ErrorKind, NodeError, Thrown, MAX_SAFE_INTEGER,
};
use crate::fs::UvError;
use crate::net::server::Bound;
use crate::support::emit_later;
use crate::tls::server::{TlsServerState, TlsServerStateImpl};

/// The state of an `http.Server` or `https.Server`: the state of a `tls.Server`, which an
/// `http.Server` doesn't use beyond that of the `net.Server` in it, and the connections, timer and
/// options of the server.
#[core_runtime::jsclass(hidden, extends = TlsServerState)]
pub(crate) struct HttpServerState {
    parent: TlsServerStateImpl,
    /// The connections, as `ConnectionState`s.
    pub(super) connections: Vec<Heap<js::object::Object>>,
    /// The ID of the timer that checks the connections for timed-out requests.
    #[no_trace]
    pub(super) check_timer: Option<u64>,
    /// Whether `close` was called on a server that accepts connections itself.
    #[no_trace]
    pub(super) closing: bool,
    /// The class of the requests, from the `IncomingMessage` option.
    pub(super) incoming_class: Option<Heap<js::object::Object>>,
    /// The class of the responses, from the `ServerResponse` option.
    pub(super) response_class: Option<Heap<js::object::Object>>,
    /// The lowercase names of the `uniqueHeaders` option, which the responses get.
    #[no_trace]
    pub(super) unique_headers: Option<Vec<String>>,
}

#[core_runtime::jsmethods]
impl HttpServerState {}

/// The servers that serve the runtime's requests, in the order they started listening.
#[core_runtime::jsclass(hidden)]
pub(crate) struct ListeningServers {
    servers: Vec<Heap<js::object::Object>>,
    /// The connections of the requests being served.
    serving: Vec<Heap<ConnectionStateImpl>>,
}

#[core_runtime::jsmethods]
impl ListeningServers {}

/// The key of the global's listening servers.
static SERVERS_KEY: u8 = 0;

/// Whether `listen()` accepts connections through `net.Server`: when the runtime runs a script as
/// a command with `--node-http-listen`.
pub(crate) fn listens_itself() -> bool {
    core_runtime::event_loop::running_as_command() && crate::runtime_flags::get().http_listen
}

/// The listening servers of the current global.
fn servers<'s>(scope: &'s Scope<'_>) -> Result<ListeningServers<'s>, ExnThrown> {
    let servers =
        js::class::get_or_init_shared_object(scope, &SERVERS_KEY as *const u8 as usize, |scope| {
            let servers = js::class::create_instance_with::<ListeningServersImpl>(scope, |_| {
                ListeningServersImpl::default()
            })?;
            Ok(servers.as_object())
        })?;
    servers
        .cast::<ListeningServers>()
        .map_err(|_| js::error::TypeError("unexpected object".into()).throw(scope))
}

/// The listening server that serves a request to `port`.
fn server_for<'s>(
    scope: &'s Scope<'_>,
    port: Option<u16>,
) -> Result<Option<Object<'s>>, ExnThrown> {
    let servers = servers(scope)?;
    let servers = servers.data();
    let mut first = None;
    for server in &servers.servers {
        let server = server.get(scope);
        if first.is_none() {
            first = Some(server);
        }
        if port.is_some() && listening_port(scope, server)? == port {
            return Ok(Some(server));
        }
    }
    Ok(first)
}

/// The port `server` listens on, or `None` if it isn't listening.
fn listening_port(scope: &Scope<'_>, server: Object<'_>) -> Result<Option<u16>, ExnThrown> {
    let state = crate::net::server::server_class::state_of(scope, server)?;
    let data = state.data();
    Ok(data
        .local_addr
        .filter(|_| data.listening)
        .map(|addr| addr.port()))
}

/// Record that a served request is handled on `connection`.
pub(super) fn add_serving(
    scope: &Scope<'_>,
    connection: ConnectionState<'_>,
) -> Result<(), ExnThrown> {
    let servers = servers(scope)?;
    servers.data_mut().serving.push(Heap::from(connection));
    Ok(())
}

/// Forget `connection`, which closed.
pub(super) fn remove_serving(
    scope: &Scope<'_>,
    connection: ConnectionState<'_>,
) -> Result<(), ExnThrown> {
    let connection = connection.as_object();
    servers(scope)?.data_mut().serving.retain(|serving| {
        serving.get(scope).as_object().handle().get() != connection.handle().get()
    });
    Ok(())
}

/// Destroy the connection of the served request that the active event loop handles, after an
/// exception or rejection that nothing handled. A response whose head wasn't sent becomes a 500.
///
/// The code of a request can run on another event loop, such as that of an earlier request which
/// opened the socket the code waits for. If the active event loop isn't handling a request and only one
/// request is being served, its connection is destroyed.
pub(crate) fn fail_active_request(scope: &Scope<'_>) -> Result<(), ExnThrown> {
    let active = core_runtime::event_loop::with_active_event_loop(|el| el.id());
    let connection = {
        let servers = servers(scope)?;
        let servers = servers.data();
        let mut serving = servers
            .serving
            .iter()
            .map(|connection| connection.get(scope));
        let own = serving.find(|own| active.is_some() && own.data().event_loop == active);
        own.or_else(|| match &servers.serving[..] {
            [only] => Some(only.get(scope)),
            _ => None,
        })
    };
    let socket =
        connection.and_then(|connection| super::connection::host_socket_of(scope, connection));
    match socket {
        Some(socket) => super::served::destroy(scope, socket, None),
        None => Ok(()),
    }
}

/// The `fetch` event listener: serve the event's request with the listening server for its port.
fn on_fetch(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let event = Object::from_jsval_throwing(scope, args.get(0), ())?;
    let event = event
        .cast::<FetchEvent>()
        .map_err(|_| js::error::TypeError("not a FetchEvent".into()).throw(scope))?;
    let url = event.request(scope).current_url();
    if let Some(server) = server_for(scope, url.port_or_known_default())? {
        if crate::http2::is_server(scope, server)? {
            crate::http2::serve(scope, server, event, &url)?;
        } else {
            super::served::serve(scope, server, event, &url)?;
        }
    }
    Ok(js::value::undefined())
}

/// The first port a server that listens on port 0 gets.
const FIRST_FREE_PORT: u16 = 49152;

/// The address a server that serves the runtime's requests reports for `listen` with `port` and
/// `host`, or `EADDRINUSE` if another server listens on `port`. The host chooses the actual address.
/// Port 0 gives a port that no other server listens on. A `host` that is neither an IP address nor
/// `localhost` gives the unspecified address, as no host does.
fn bind_served(
    scope: &Scope<'_>,
    port: u16,
    host: Option<&str>,
) -> Result<Result<Bound, UvError>, ExnThrown> {
    let listening: Vec<Object<'_>> = servers(scope)?
        .data()
        .servers
        .iter()
        .map(|server| server.get(scope))
        .collect();
    let mut used = Vec::with_capacity(listening.len());
    for server in listening {
        used.extend(listening_port(scope, server)?);
    }
    let ip = match host {
        None => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        Some("localhost") => IpAddr::V4(Ipv4Addr::LOCALHOST),
        Some(host) => host.parse().unwrap_or(IpAddr::V6(Ipv6Addr::UNSPECIFIED)),
    };
    let port = match port {
        0 => (FIRST_FREE_PORT..=u16::MAX)
            .find(|port| !used.contains(port))
            .unwrap_or(FIRST_FREE_PORT),
        port => port,
    };
    let addr = SocketAddr::new(ip, port);
    if used.contains(&port) {
        return Ok(Err(UvError::net_code("EADDRINUSE", "listen")
            .suffix(format!(": address already in use {ip}:{port}"))
            .addr(addr)));
    }
    Ok(Ok((addr, None)))
}

/// The function `Server.prototype[Symbol.for('nodejs.rejection')]`, whose `this` is the server and
/// whose arguments are the rejection reason of a listener, the event and its arguments: respond
/// with a 500 if a `request` listener was rejected before the response's headers were sent, and
/// destroy the response otherwise. The rejection of another event's listener is emitted as `error`,
/// or destroys the connection of a `connection` event.
pub(crate) fn capture_rejection(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let server = crate::support::this_object(scope, &args)?;
    let (error, event) = (args.get(0), args.get(1));
    if !crate::support::is_str(scope, event, c"request")? {
        if crate::support::is_str(scope, event, c"connection")? {
            let socket = Object::from_jsval_throwing(scope, args.get(2), ())?;
            js::Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
        } else {
            crate::events::emit(scope, server, c"error", &[error])?;
        }
        return Ok(js::value::undefined());
    }
    let res = Object::from_jsval_throwing(scope, args.get(3), ())?;
    if crate::support::truthy(scope, res, c"headersSent")?
        || crate::support::truthy(scope, res, c"writableEnded")?
    {
        js::Function::call_by_name(scope, res.handle(), c"destroy", js::function::EmptyArgs)?;
        return Ok(js::value::undefined());
    }
    let names = js::Function::call_by_name(
        scope,
        res.handle(),
        c"getHeaderNames",
        js::function::EmptyArgs,
    )?;
    for name in crate::support::array_elements(scope, names)?.unwrap_or_default() {
        js::Function::call_by_name(scope, res.handle(), c"removeHeader", &[name])?;
    }
    res.set_property(scope, c"statusCode", 500)?;
    let text = js::class::get_or_init_atom(scope, c"Internal Server Error")?;
    js::Function::call_by_name(scope, res.handle(), c"end", &[text])?;
    Ok(js::value::undefined())
}

/// The integer option `name` of `options`, at least 0, or `default` if it is `undefined`.
fn integer_option(
    scope: &Scope<'_>,
    options: Option<Object<'_>>,
    name: &'static std::ffi::CStr,
    default: f64,
) -> Result<f64, Thrown> {
    let value = option(scope, options, name)?;
    if value.is_undefined() {
        return Ok(default);
    }
    let label = name.to_str().unwrap_or_default();
    validate_integer(scope, value, label, 0.0, MAX_SAFE_INTEGER)
}

/// The option `name` of `options`, or `undefined` without options.
fn option<'s>(
    scope: &'s Scope<'_>,
    options: Option<Object<'_>>,
    name: &'static std::ffi::CStr,
) -> Result<HandleValue<'s>, ExnThrown> {
    match options {
        Some(options) => options.get_property(scope, name),
        None => Ok(HandleValue::undefined()),
    }
}

/// Validate the HTTP options `options` and store them on `server`, as Node.js's
/// `storeHTTPOptions` does. The `IncomingMessage` and `ServerResponse` classes are kept in the
/// server's state.
pub(crate) fn store_options(
    scope: &Scope<'_>,
    server: Object<'_>,
    options: Option<Object<'_>>,
) -> Result<(), Thrown> {
    let classes = [c"IncomingMessage", c"ServerResponse"].map(|name| {
        option(scope, options, name).map(|class| {
            Object::from_raw_value(scope, *class)
                .ok()
                .filter(|_| js::conversion::to_boolean(class))
        })
    });
    let [incoming_class, response_class] = classes;
    let (incoming_class, response_class) = (incoming_class?, response_class?);
    let unique = option(scope, options, c"uniqueHeaders")?;
    let unique = super::outgoing::parse_unique_headers(scope, unique)?;
    {
        let state = server_class::state_of(scope, server)?;
        let mut data = state.data_mut();
        data.incoming_class = incoming_class.map(Heap::from);
        data.response_class = response_class.map(Heap::from);
        data.unique_headers = unique;
    }
    let max_header_size = option(scope, options, c"maxHeaderSize")?;
    if !max_header_size.is_undefined() {
        validate_integer(
            scope,
            max_header_size,
            "maxHeaderSize",
            0.0,
            MAX_SAFE_INTEGER,
        )?;
    }
    server.set_property(scope, c"maxHeaderSize", max_header_size)?;
    let optimize = option(scope, options, c"optimizeEmptyRequests")?;
    if !optimize.is_undefined() {
        crate::errors::validate_boolean(scope, optimize, "options.optimizeEmptyRequests")?;
    }
    let insecure = option(scope, options, c"insecureHTTPParser")?;
    let validation = option(scope, options, c"httpValidation")?;
    super::validate_parser_options(scope, insecure, validation)?;
    server.set_property(scope, c"insecureHTTPParser", insecure)?;
    server.set_property(scope, c"httpValidation", validation)?;
    let request_timeout = integer_option(scope, options, c"requestTimeout", 300_000.0)?;
    server.set_property(scope, c"requestTimeout", request_timeout)?;
    let given_headers_timeout = option(scope, options, c"headersTimeout")?;
    let headers_timeout = integer_option(
        scope,
        options,
        c"headersTimeout",
        request_timeout.min(60_000.0),
    )?;
    server.set_property(scope, c"headersTimeout", headers_timeout)?;
    if request_timeout > 0.0 && headers_timeout > 0.0 && headers_timeout > request_timeout {
        let received = if given_headers_timeout.is_number() {
            crate::errors::out_of_range_received(given_headers_timeout.to_number())
        } else {
            crate::errors::describe_value(scope, given_headers_timeout)
        };
        return Err(
            NodeError::out_of_range("headersTimeout", "<= requestTimeout", &received).into(),
        );
    }
    for (name, default) in [
        (c"keepAliveTimeout", 5_000.0),
        (c"keepAliveTimeoutBuffer", 1_000.0),
        (c"connectionsCheckingInterval", 30_000.0),
    ] {
        let value = integer_option(scope, options, name, default)?;
        server.set_property(scope, name, value)?;
    }
    for (name, label, default) in [
        (
            c"requireHostHeader",
            "options.requireHostHeader",
            Some(true),
        ),
        (
            c"joinDuplicateHeaders",
            "options.joinDuplicateHeaders",
            None,
        ),
        (
            c"rejectNonStandardBodyWrites",
            "options.rejectNonStandardBodyWrites",
            Some(false),
        ),
    ] {
        let value = option(scope, options, name)?;
        if !value.is_undefined() {
            crate::errors::validate_boolean(scope, value, label)?;
            server.set_property(scope, name, value)?;
        } else {
            match default {
                Some(default) => server.set_property(scope, name, default)?,
                None => server.set_property(scope, name, HandleValue::undefined())?,
            }
        }
    }
    let callback = option(scope, options, c"shouldUpgradeCallback")?;
    if !callback.is_undefined() {
        crate::errors::validate_function(scope, callback, "options.shouldUpgradeCallback")?;
        server.set_property(scope, c"shouldUpgradeCallback", callback)?;
    } else {
        let default =
            crate::support::shared_function(scope, super::connection::default_should_upgrade, 1)?;
        server.set_property(scope, c"shouldUpgradeCallback", default)?;
    }
    Ok(())
}

/// The options and the `request` listener of the arguments `options` and `listener` of a server's
/// constructor.
#[allow(clippy::type_complexity)]
fn server_args<'s>(
    scope: &'s Scope<'_>,
    options: Option<HandleValue<'s>>,
    listener: Option<HandleValue<'s>>,
) -> Result<(Option<Object<'s>>, Option<HandleValue<'s>>), Thrown> {
    Ok(match options {
        Some(options) if js::function::is_callable(options) => (None, Some(options)),
        Some(options) if options.is_null_or_undefined() => (None, listener),
        Some(options) => (
            Some(validate_plain_object(scope, options, "options", false)?),
            listener,
        ),
        None => (None, listener),
    })
}

/// Add the listeners that `server` handles its connections with, those of the event `connection`,
/// and its `request` listener `listener`, and define its remaining properties.
fn handle_connections(
    scope: &Scope<'_>,
    server: Object<'_>,
    listener: Option<HandleValue<'_>>,
    connection: &'static std::ffi::CStr,
) -> Result<(), ExnThrown> {
    if let Some(listener) = listener.filter(|listener| js::function::is_callable(*listener)) {
        let listener = Object::from_jsval_throwing(scope, listener, ())?;
        crate::events::listen(scope, server, c"on", c"request", listener)?;
    }
    server.set_property(scope, c"httpAllowHalfOpen", false)?;
    let on_connection =
        crate::support::shared_function(scope, super::connection::on_connection, 1)?;
    crate::events::listen(scope, server, c"on", connection, on_connection)?;
    let on_listening = crate::support::shared_function(scope, super::connection::on_listening, 0)?;
    crate::events::listen(scope, server, c"on", c"listening", on_listening)?;
    server.set_property(scope, c"timeout", 0)?;
    server.set_property(scope, c"maxHeadersCount", HandleValue::null())?;
    server.set_property(scope, c"maxRequestsPerSocket", 0)
}

/// The `tlsClientError` listener of an `https.Server`, whose `this` is the server: emit
/// `clientError`, or destroy the socket if nothing listens to it.
pub(crate) fn on_tls_client_error(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let server = crate::support::this_object(scope, &args)?;
    let (error, socket) = (args.get(0), args.get(1));
    if !crate::events::emit(scope, server, c"clientError", &[error, socket])? {
        let socket = Object::from_jsval_throwing(scope, socket, ())?;
        js::Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
    }
    Ok(js::value::undefined())
}

#[core_runtime::jsfunction_class(
    name = "Server",
    extends = "crate::net::server::server_class",
    state = "HttpServerState",
    invalid_this = "crate::errors::invalid_this",
    self_construct
)]
pub mod server_class {
    use super::*;

    /// <https://nodejs.org/api/http.html#class-httpserver>: a server whose `request` events go to
    /// `listener`. The options are validated and stored as Node.js stores them.
    /// `maxHeaderSize`, `requestTimeout`, `headersTimeout`, `keepAliveTimeout`,
    /// `keepAliveTimeoutBuffer`, `connectionsCheckingInterval`, `insecureHTTPParser` and
    /// `httpValidation` only apply to the connections a server accepts itself, and
    /// `optimizeEmptyRequests` has no effect.
    #[constructor(length = 2)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
        listener: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let (options, listener) = super::server_args(scope, options, listener)?;
        store_options(scope, this, options)?;
        let net_options = Object::new_plain(scope)?;
        net_options.set_property(scope, c"allowHalfOpen", true)?;
        let no_delay = option(scope, options, c"noDelay")?;
        if no_delay.is_null_or_undefined() {
            net_options.set_property(scope, c"noDelay", true)?;
        } else {
            net_options.set_property(scope, c"noDelay", no_delay)?;
        }
        for name in [c"keepAlive", c"keepAliveInitialDelay", c"highWaterMark"] {
            net_options.set_property(scope, name, option(scope, options, name)?)?;
        }
        crate::net::server::server_class::init(
            scope,
            this,
            Some(net_options.to_jsval_throwing(scope)?),
            None,
        )?;
        super::handle_connections(scope, this, listener, c"connection")?;
        Ok(())
    }

    /// <https://nodejs.org/api/net.html#serverlisten>: serve requests to `port`, or to any port.
    /// When the runtime runs a script as a command with `--node-http-listen`, this is
    /// `net.Server`'s `listen`.
    pub fn listen<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        state_of(scope, this)?.data_mut().closing = false;
        if super::listens_itself() {
            return crate::net::server::server_class::listen(scope, this, args);
        }
        let args: Vec<HandleValue<'_>> = args.iter().copied().collect();
        crate::net::server::listen_args(scope, &args)?;
        if core_runtime::event_loop::without_request_handler() {
            return Err(NodeError::new(
                ErrorKind::Error,
                "ERR_SERVE_MODE_REQUIRED",
                "http.Server.listen() can't serve requests in a component without a wasi:http/handler export: componentize it with --export-http",
            )
            .into());
        }
        if core_runtime::event_loop::running_as_command() {
            let error = NodeError::new(
                    ErrorKind::Error,
                    "ERR_SERVE_MODE_REQUIRED",
                    "Serving HTTP requests needs serve mode: run the script with --serve <port>, or serve the component with a wasi:http host, or pass --node-http-listen",
                ).to_value(scope)?;
            emit_later(scope, this, c"error", &[error])?;
            return Ok(this);
        }
        crate::net::server::listen_with(scope, this, &args, |port, host| {
            Ok(super::bind_served(scope, port, host)?)
        })?;
        if super::listening_port(scope, this)?.is_none() {
            return Ok(this);
        }
        servers(scope)?.data_mut().servers.push(Heap::from(this));
        let listener = crate::support::shared_function(scope, on_fetch, 1)?;
        scope
            .global()
            .cast::<web_globals::events::EventTarget>()
            .expect("the global is an event target")
            .add_event_listener(
                scope,
                "fetch".to_string(),
                listener.to_jsval_throwing(scope)?,
                None,
            )?;
        Ok(this)
    }

    /// <https://nodejs.org/api/net.html#serverclosecallback>: stop serving requests, destroy the
    /// idle connections, close the others once their response is finished, and emit `close` once
    /// they are closed. `callback` is called on `close`, with `ERR_SERVER_NOT_RUNNING` if the
    /// server was not listening.
    pub fn close<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        super::super::connection::close_connections(scope, this, true)?;
        super::super::connection::stop_checking(scope, this)?;
        state_of(scope, this)?.data_mut().closing = true;
        servers(scope)?
            .data_mut()
            .servers
            .retain(|server| server.get(scope).handle().get() != this.handle().get());
        crate::net::server::server_class::close(scope, this, callback)
    }

    /// <https://nodejs.org/api/http.html#serversettimeoutmsecs-callback>: the idle timeout of
    /// the connections the server accepts from now on. `callback` becomes a `timeout` listener.
    #[method(length = 2)]
    pub fn set_timeout<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        msecs: Option<HandleValue<'_>>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        let msecs = msecs.unwrap_or(HandleValue::undefined());
        this.set_property(scope, c"timeout", msecs)?;
        if let Some(callback) = callback.filter(|callback| js::conversion::to_boolean(*callback)) {
            let callback = Object::from_jsval_throwing(scope, callback, ())?;
            crate::events::listen(scope, this, c"on", c"timeout", callback)?;
        }
        Ok(this)
    }

    /// <https://nodejs.org/api/http.html#servercloseallconnections>: destroy the connections.
    pub fn close_all_connections(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        super::super::connection::close_connections(scope, this, false)
    }

    /// <https://nodejs.org/api/http.html#servercloseidleconnections>: destroy the connections
    /// that are between requests and have no response in progress.
    pub fn close_idle_connections(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        super::super::connection::close_connections(scope, this, true)
    }

    /// Define `Symbol.for('nodejs.rejection')`.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        let symbol = crate::events::REJECTION.value(scope)?;
        crate::stream::define_symbol_method(scope, proto, symbol, c"", super::capture_rejection)
    }
}

#[core_runtime::jsfunction_class(
    name = "Server",
    extends = "crate::tls::server::server_class",
    state = "HttpServerState",
    invalid_this = "crate::errors::invalid_this",
    self_construct
)]
pub mod https_server_class {
    use super::*;

    /// <https://nodejs.org/api/https.html#class-httpsserver>: a server whose `request` events go to
    /// `listener`. A server that accepts connections itself runs TLS over them with the options of
    /// `tls.createServer`. Otherwise the host terminates TLS, and the TLS options are only checked.
    #[constructor(length = 2)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
        listener: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        if !super::listens_itself() {
            return super::server_class::init(scope, this, options, listener);
        }
        let (options, listener) = super::server_args(scope, options, listener)?;
        store_options(scope, this, options)?;
        let tls_options = Object::new_plain(scope)?;
        tls_options.set_property(scope, c"noDelay", true)?;
        if let Some(options) = options {
            tls_options.assign(scope, options)?;
        }
        let has_protocols = crate::support::truthy(scope, tls_options, c"ALPNProtocols")?
            || crate::support::truthy(scope, tls_options, c"ALPNCallback")?;
        if !has_protocols {
            let protocols = js::Array::with_contents(scope, &["http/1.1"])?;
            tls_options.set_property(scope, c"ALPNProtocols", *protocols)?;
        }
        let tls_options = tls_options.to_jsval_throwing(scope)?;
        crate::tls::server::server_class::init(scope, this, Some(tls_options), None)?;
        super::handle_connections(scope, this, listener, c"secureConnection")?;
        let on_error = crate::support::shared_function(scope, on_tls_client_error, 2)?;
        crate::events::listen(scope, this, c"on", c"tlsClientError", on_error)?;
        Ok(())
    }

    /// `http.Server`'s `listen`.
    pub fn listen<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::server_class::listen(scope, this, args)
    }

    /// `http.Server`'s `close`.
    pub fn close<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        super::server_class::close(scope, this, callback)
    }

    /// `http.Server`'s `setTimeout`.
    #[method(length = 2)]
    pub fn set_timeout<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        msecs: Option<HandleValue<'_>>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        super::server_class::set_timeout(scope, this, msecs, callback)
    }

    /// `http.Server`'s `closeAllConnections`.
    pub fn close_all_connections(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        super::server_class::close_all_connections(scope, this)
    }

    /// `http.Server`'s `closeIdleConnections`.
    pub fn close_idle_connections(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        super::server_class::close_idle_connections(scope, this)
    }

    /// Define `Symbol.for('nodejs.rejection')`.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        let symbol = crate::events::REJECTION.value(scope)?;
        crate::stream::define_symbol_method(scope, proto, symbol, c"", super::capture_rejection)
    }
}
