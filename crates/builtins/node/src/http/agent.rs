// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `Agent` and `https.Agent`, ported from Node.js's `lib/_http_agent.js`.
//!
//! An agent keeps the sockets its requests use in `sockets`, the sockets it can reuse in
//! `freeSockets`, and the requests waiting for a socket in `requests`, each under the name
//! `getName` gives the connection, and counts its sockets in `totalSocketCount`. These are the
//! own data properties Node.js defines, which the agent reads and changes as Node.js's does,
//! since libraries such as `agent-base` change them too. The agent's methods call each other by
//! name, so subclasses can replace them. The listeners an agent adds to a socket are native
//! functions whose payload is an [`AgentSocket`].
//!
//! The sockets of an agent that serves requests can be used by one served request after another.
//! [`agent_class::add_request`] drops the sockets whose event loop ended while they were in use.

use js::async_context::Snapshot;
use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::client::with_client;
use super::outgoing::outgoing_message_class;
use crate::errors::{NodeError, Thrown};
use crate::net::socket::socket_class;
use crate::support::Props;

/// The TLS options that the host's HTTP client has no equivalent for. A request with one of them
/// uses `node:tls`, also if the host doesn't grant connections, so that no option is ignored.
const TLS_ONLY_OPTIONS: [&std::ffi::CStr; 17] = [
    c"ca",
    c"cert",
    c"key",
    c"pfx",
    c"crl",
    c"ciphers",
    c"minVersion",
    c"maxVersion",
    c"secureProtocol",
    c"secureOptions",
    c"secureContext",
    c"sigalgs",
    c"ecdhCurve",
    c"ALPNProtocols",
    c"checkServerIdentity",
    c"socket",
    c"session",
];

/// How a socket for `https:` requests connects.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SecureRoute {
    /// Through the host's HTTP client.
    Host,
    /// Through `node:tls`, or through the host's HTTP client if the host doesn't grant connections.
    /// The client verifies the server's certificate for the host of the request, whatever the
    /// options are.
    TlsOrHost,
    Tls,
}

/// How a socket with the options `options` for `https:` requests connects: through the host's HTTP
/// client unless an option needs a connection of the runtime's own.
fn secure_route(scope: &Scope<'_>, options: Object<'_>) -> Result<SecureRoute, ExnThrown> {
    for name in TLS_ONLY_OPTIONS {
        if !options.get_property(scope, name)?.is_null_or_undefined() {
            return Ok(SecureRoute::Tls);
        }
    }
    let reject = options.get_property(scope, c"rejectUnauthorized")?;
    let unauthorized = if reject.is_undefined() {
        crate::tls::allows_unauthorized(scope)?
    } else {
        crate::support::is_false(reject)
    };
    let family = options.get_property(scope, c"family")?;
    let family = family.is_number() && matches!(family.to_number(), 4.0 | 6.0);
    let server_name = options.get_property(scope, c"servername")?;
    let host = options.get_property(scope, c"host")?;
    let other_name = js::conversion::to_boolean(server_name)
        && !js::comparison::strictly_equal(scope, server_name, host)?;
    let local = crate::support::truthy(scope, options, c"localAddress")?;
    Ok(if unauthorized || family || other_name || local {
        SecureRoute::TlsOrHost
    } else {
        SecureRoute::Host
    })
}

/// A new socket for requests, connected with the `net.connect` arguments `args`: with a TCP
/// connection for `http:` in a script the runtime runs as a command, with a connection of
/// `node:tls` for `https:` if [`secure_route`] finds an option that needs it, and with a connection
/// of the host's HTTP client otherwise, which uses TLS if `secure`.
pub(super) fn connect<'s>(
    scope: &'s Scope<'_>,
    args: &[HandleValue<'_>],
    secure: bool,
) -> Result<Object<'s>, ExnThrown> {
    if secure {
        let options = args
            .iter()
            .take(3)
            .find_map(|options| Object::from_raw_value(scope, **options).ok());
        let route = match options {
            Some(options) => secure_route(scope, options)?,
            None => SecureRoute::Host,
        };
        if route != SecureRoute::Host {
            let socket = crate::tls::connect(scope, args).map_err(|thrown| thrown.throw(scope))?;
            if route == SecureRoute::TlsOrHost {
                crate::net::socket::allow_host_fallback(scope, socket)?;
            }
            if let Some(options) = options {
                let check = options.get_property_by_id(scope, PER_REQUEST_CHECK.id(scope)?)?;
                if js::conversion::to_boolean(check) {
                    crate::tls::socket::mark_per_request_check(scope, socket)?;
                }
            }
            return Ok(socket);
        }
    }
    if secure || !core_runtime::event_loop::running_as_command() {
        return crate::net::connect_through_host(scope, args, secure);
    }
    crate::net::connect(scope, args)
}

/// Emit `agentRemove` on the sockets that `agent` holds under `key` in `sockets` and that can't be
/// used anymore because the event loop of the served request that used them ended.
fn remove_abandoned(
    scope: &Scope<'_>,
    agent: Object<'_>,
    key: PoolKey<'_>,
) -> Result<(), ExnThrown> {
    let Some(sockets) = pool_array(scope, agent, c"sockets", key)? else {
        return Ok(());
    };
    for socket in sockets.to_vec(scope)? {
        let Ok(socket) = Object::from_raw_value(scope, *socket) else {
            continue;
        };
        if crate::net::socket::is_abandoned(scope, socket)? {
            crate::events::emit(scope, socket, c"agentRemove", &[])?;
        }
    }
    Ok(())
}

/// The listeners an agent added to one of its sockets, and what they need.
#[core_runtime::jsclass(hidden)]
pub(crate) struct AgentSocket {
    agent: Heap<js::object::Object>,
    socket: Heap<js::object::Object>,
    /// The options the socket was created with.
    options: Heap<js::object::Object>,
    /// The `free`, `close`, `timeout` and `agentRemove` listeners, in the order of
    /// [`SOCKET_EVENTS`].
    listeners: Vec<Heap<js::object::Object>>,
}

#[core_runtime::jsmethods]
impl AgentSocket {}

/// A socket the agent creates for a request, with the callback it reports the socket to.
#[core_runtime::jsclass(hidden)]
pub(crate) struct SocketRequest {
    agent: Heap<js::object::Object>,
    /// The options of `createSocket`.
    options: Heap<js::object::Object>,
    /// The connection's name.
    #[no_trace]
    name: String,
    /// The callback of `createSocket`.
    callback: Heap<Value>,
    /// Whether the socket was reported to the callback.
    #[no_trace]
    created: bool,
}

#[core_runtime::jsmethods]
impl SocketRequest {}

/// The events the agent listens to on its sockets, with the listener bodies.
const SOCKET_EVENTS: [(&std::ffi::CStr, js::function::Callback); 4] = [
    (c"free", socket_on_free),
    (c"close", socket_on_close),
    (c"timeout", socket_on_timeout),
    (c"agentRemove", socket_on_remove),
];

/// `object[name]` if it is an object.
fn object_property<'s>(
    scope: &'s Scope<'_>,
    object: Object<'_>,
    name: &'static std::ffi::CStr,
) -> Result<Option<Object<'s>>, ExnThrown> {
    Ok(Object::from_raw_value(scope, *object.get_property(scope, name)?).ok())
}

/// A copy of `options`, without a prototype, with the agent's options assigned over it, and
/// `path` set to `socketPath` if it is given, as `addRequest` and `createSocket` make it.
fn merged_options<'s>(
    scope: &'s Scope<'_>,
    agent: Object<'_>,
    options: HandleValue<'_>,
) -> Result<Object<'s>, ExnThrown> {
    let merged = Object::new_with_null_prototype(scope)?;
    if let Ok(options) = Object::from_raw_value(scope, *options) {
        merged.assign(scope, options)?;
    }
    if let Some(own) = object_property(scope, agent, c"options")? {
        merged.assign(scope, own)?;
    }
    let socket_path = merged.get_property(scope, c"socketPath")?;
    if js::conversion::to_boolean(socket_path) {
        merged.set_property(scope, c"path", socket_path)?;
    }
    Ok(merged)
}

/// Set `options.servername` from the request's `Host` header or `options.host`, unless it is
/// set, as Node.js's `normalizeServerName` does. An IP address gives an empty name.
fn normalize_server_name(
    scope: &Scope<'_>,
    options: Object<'_>,
    request: Object<'_>,
) -> Result<(), Thrown> {
    let given = options.get_property(scope, c"servername")?;
    if js::conversion::to_boolean(given) || crate::support::is_str(scope, given, c"")? {
        return Ok(());
    }
    let mut name = options.get_property(scope, c"host")?;
    let header = js::class::get_or_init_atom(scope, c"host")?;
    let native = outgoing_message_class::natives::get_header;
    let replaced = Function::replaced_method(scope, request.handle(), c"getHeader", native)?;
    let host = match replaced {
        None => outgoing_message_class::get_header(scope, request, header)?,
        Some(method) => {
            Function::call_method_value(scope, request.handle(), c"getHeader", method, &[header])?
        }
    };
    if js::conversion::to_boolean(host) {
        let host = crate::errors::validate_string(scope, host, "options.headers.host")?;
        let server = match host.strip_prefix('[') {
            Some(rest) => match rest.find(']') {
                Some(end) => rest[..end].to_string(),
                None => host.clone(),
            },
            None => host.split(':').next().unwrap_or_default().to_string(),
        };
        name = server.as_str().to_jsval_throwing(scope)?;
    }
    if let Some(text) = crate::support::rust_string(scope, name) {
        if crate::net::is_ipv4(&text) || crate::net::is_ipv6(&text) {
            name = js::class::get_or_init_atom(scope, c"")?;
        }
    }
    options.set_property(scope, c"servername", name)?;
    Ok(())
}

/// The name of a connection, as the key of an agent's pools.
#[derive(Clone, Copy)]
struct PoolKey<'s>(js::native::HandleId<'s>);

impl<'s> PoolKey<'s> {
    fn new(scope: &'s Scope<'_>, name: HandleValue<'_>) -> Result<Self, ExnThrown> {
        Ok(PoolKey(scope.root_id(js::id::value_to_id(scope, name)?)))
    }
}

/// The name of the connection with `options`, through the agent's `getName`.
fn name_of(scope: &Scope<'_>, agent: Object<'_>, options: Object<'_>) -> Result<String, ExnThrown> {
    let args = [options.to_jsval_throwing(scope)?];
    let name = c"getName";
    let own = agent_class::natives::get_name;
    if Function::replaced_method(scope, agent.handle(), name, own)?.is_none() {
        return agent_class::get_name(scope, Some(args[0]));
    }
    let own = https_agent_class::natives::get_name;
    match Function::replaced_method(scope, agent.handle(), name, own)? {
        None => https_agent_class::get_name(scope, Some(args[0])),
        Some(method) => {
            let name = Function::call_method_value(scope, agent.handle(), name, method, &args)?;
            String::from_jsval_throwing(scope, name, ())
        }
    }
}

/// The key of the connection with `options` in the pools of `agent`.
fn key_of<'s>(
    scope: &'s Scope<'_>,
    agent: Object<'_>,
    options: Object<'_>,
) -> Result<PoolKey<'s>, ExnThrown> {
    let name = name_of(scope, agent, options)?;
    PoolKey::new(scope, name.as_str().to_jsval_throwing(scope)?)
}

/// The array the pool `pool` of `agent`, such as `sockets`, holds under `key`.
fn pool_array<'s>(
    scope: &'s Scope<'_>,
    agent: Object<'_>,
    pool: &'static std::ffi::CStr,
    key: PoolKey<'_>,
) -> Result<Option<js::Array<'s>>, ExnThrown> {
    let Some(pool) = object_property(scope, agent, pool)? else {
        return Ok(None);
    };
    let value = pool.get_property_by_id(scope, key.0)?;
    Ok(crate::support::as_array(scope, value))
}

/// The array the pool `pool` of `agent` holds under `key`, created if it has none, as
/// `pool[key] ||= []` does.
fn pool_array_or_new<'s>(
    scope: &'s Scope<'_>,
    agent: Object<'_>,
    pool: &'static std::ffi::CStr,
    key: PoolKey<'_>,
) -> Result<js::Array<'s>, ExnThrown> {
    let pool = object_property(scope, agent, pool)?
        .ok_or_else(|| js::error::TypeError("the agent has no socket pool".into()).throw(scope))?;
    let value = pool.get_property_by_id(scope, key.0)?;
    if let Some(array) = crate::support::as_array(scope, value) {
        return Ok(array);
    }
    let array = js::Array::new(scope, 0)?;
    pool.set_property_by_id(scope, key.0, array.to_jsval_throwing(scope)?)?;
    Ok(array)
}

/// Delete `key` from the pool `pool` of `agent`.
fn delete_pool_entry(
    scope: &Scope<'_>,
    agent: Object<'_>,
    pool: &'static std::ffi::CStr,
    key: PoolKey<'_>,
) -> Result<(), ExnThrown> {
    if let Some(pool) = object_property(scope, agent, pool)? {
        pool.delete_property_by_id(scope, key.0)?;
    }
    Ok(())
}

/// `agent[name]` converted to a number, as a comparison with a number converts it.
fn to_number(
    scope: &Scope<'_>,
    agent: Object<'_>,
    name: &'static std::ffi::CStr,
) -> Result<f64, ExnThrown> {
    f64::from_jsval_throwing(scope, agent.get_property(scope, name)?, ())
}

/// Add `delta` to the `totalSocketCount` of `agent`.
fn count_sockets(scope: &Scope<'_>, agent: Object<'_>, delta: f64) -> Result<(), ExnThrown> {
    let count = to_number(scope, agent, c"totalSocketCount")?;
    agent.set_property(scope, c"totalSocketCount", count + delta)
}

/// `options[name]` if it is truthy, and `default` otherwise, as `options[name] || default`.
fn option_or<'s>(
    scope: &'s Scope<'_>,
    options: Object<'_>,
    name: &'static std::ffi::CStr,
    default: HandleValue<'s>,
) -> Result<HandleValue<'s>, ExnThrown> {
    let value = options.get_property(scope, name)?;
    Ok(if js::conversion::to_boolean(value) {
        value
    } else {
        default
    })
}

/// Initialize the agent `this` with `options`, `default_port` and `protocol`, as Node.js's `Agent`
/// constructor does.
fn init_agent(
    scope: &Scope<'_>,
    this: Object<'_>,
    options: Option<HandleValue<'_>>,
    default_port: f64,
    protocol: &str,
) -> Result<(), Thrown> {
    crate::events::event_emitter::init(scope, this, None)?;
    let own = Object::new_with_null_prototype(scope)?;
    if let Some(options) = options.and_then(|options| Object::from_raw_value(scope, *options).ok())
    {
        own.assign(scope, options)?;
    }
    this.set_property(scope, c"options", own)?;
    let port = scope.root_value(js::value::from_f64(default_port));
    this.set_property(
        scope,
        c"defaultPort",
        option_or(scope, own, c"defaultPort", port)?,
    )?;
    let protocol = protocol.to_jsval_throwing(scope)?;
    this.set_property(
        scope,
        c"protocol",
        option_or(scope, own, c"protocol", protocol)?,
    )?;
    if own.get_property(scope, c"noDelay")?.is_undefined() {
        own.set_property(scope, c"noDelay", true)?;
    }
    own.set_property(scope, c"path", HandleValue::null())?;
    for name in [c"requests", c"sockets", c"freeSockets"] {
        this.set_property(scope, name, Object::new_with_null_prototype(scope)?)?;
    }
    let keep_alive_msecs = scope.root_value(js::value::from_f64(1000.0));
    this.set_property(
        scope,
        c"keepAliveMsecs",
        option_or(scope, own, c"keepAliveMsecs", keep_alive_msecs)?,
    )?;
    let no = scope.root_value(js::value::from_bool(false));
    this.set_property(
        scope,
        c"keepAlive",
        option_or(scope, own, c"keepAlive", no)?,
    )?;
    let max_sockets =
        agent_class::class_constructor(scope)?.get_property(scope, c"defaultMaxSockets")?;
    this.set_property(
        scope,
        c"maxSockets",
        option_or(scope, own, c"maxSockets", max_sockets)?,
    )?;
    let max_free = scope.root_value(js::value::from_f64(256.0));
    this.set_property(
        scope,
        c"maxFreeSockets",
        option_or(scope, own, c"maxFreeSockets", max_free)?,
    )?;
    let lifo = js::class::get_or_init_atom(scope, c"lifo")?;
    let scheduling = option_or(scope, own, c"scheduling", lifo)?;
    this.set_property(scope, c"scheduling", scheduling)?;
    let max_total = own.get_property(scope, c"maxTotalSockets")?;
    this.set_property(scope, c"maxTotalSockets", max_total)?;
    this.set_property(scope, c"totalSocketCount", 0)?;
    let buffer = own.get_property(scope, c"agentKeepAliveTimeoutBuffer")?;
    let buffer =
        if buffer.is_number() && buffer.to_number() >= 0.0 && buffer.to_number().is_finite() {
            buffer.to_number()
        } else {
            1000.0
        };
    this.set_property(scope, c"agentKeepAliveTimeoutBuffer", buffer)?;
    let valid = matches!(
        crate::support::rust_string(scope, scheduling).as_deref(),
        Some("fifo" | "lifo")
    ) && scheduling.is_string();
    if !valid {
        return Err(NodeError::invalid_arg_value(
            scope,
            "scheduling",
            scheduling,
            "must be one of: 'fifo', 'lifo'",
        )
        .into());
    }
    if max_total.is_undefined() {
        this.set_property(scope, c"maxTotalSockets", f64::INFINITY)?;
    } else {
        crate::errors::validate_number(scope, max_total, "maxTotalSockets", 1.0)?;
    }
    let on_free = Function::new_callback(scope, c"", 2, agent_on_free, this)?;
    crate::events::listen(scope, this, c"on", c"free", *on_free)?;
    let on_listener =
        crate::support::shared_named_function(scope, maybe_enable_keylog, c"maybeEnableKeylog", 1)?;
    crate::events::listen(scope, this, c"on", c"newListener", on_listener)?;
    Ok(())
}

/// The `newListener` listener of an agent, whose `this` is the agent: remove itself once a
/// `keylog` listener is added. The sockets of an agent don't pass their `keylog` events on to it.
fn maybe_enable_keylog(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if crate::support::is_str(scope, args.get(0), c"keylog")? {
        let agent = crate::support::this_object(scope, &args)?;
        let function = crate::support::shared_named_function(
            scope,
            maybe_enable_keylog,
            c"maybeEnableKeylog",
            1,
        )?;
        crate::events::listen(scope, agent, c"removeListener", c"newListener", function)?;
    }
    Ok(js::value::undefined())
}

/// The `free` listener of an agent, whose payload is the agent and whose arguments are a socket
/// and its options: give the socket to the next request waiting for the connection, or keep it in
/// `freeSockets` if the request kept the connection alive and the limits allow, and destroy it
/// otherwise.
fn agent_on_free(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let agent = js::function::cast_payload::<js::Object>(scope, payload);
    let socket = Object::from_jsval_throwing(scope, args.get(0), ())?;
    let options = Object::from_jsval_throwing(scope, args.get(1), ())?;
    let key = key_of(scope, agent, options)?;
    if !super::wire::socket_writable(scope, socket)? {
        Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
        return Ok(js::value::undefined());
    }
    if let Some(requests) = pool_array(scope, agent, c"requests", key)? {
        if requests.length(scope)? > 0 {
            // `Array.prototype.shift` doesn't copy the remaining elements one by one.
            let request = Function::call_by_name(
                scope,
                requests.handle(),
                c"shift",
                js::function::EmptyArgs,
            )?;
            let request = Object::from_jsval_throwing(scope, request, ())?;
            let context = match super::outgoing::try_state_of(scope, request)? {
                Some(state) => {
                    with_client(&state, |client| client.queued_context.take_rooted(scope)).flatten()
                }
                None => None,
            };
            Snapshot::of(context).run(|| set_request_socket(scope, agent, request, socket))?;
            if requests.length(scope)? == 0 {
                delete_pool_entry(scope, agent, c"requests", key)?;
            }
            return Ok(js::value::undefined());
        }
    }
    let request = Object::from_raw_value(scope, *socket.get_property(scope, c"_httpMessage")?).ok();
    let reusable = match request {
        Some(request) => {
            crate::support::truthy(scope, request, c"shouldKeepAlive")?
                && crate::support::truthy(scope, agent, c"keepAlive")?
        }
        None => false,
    };
    if !reusable {
        Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
        return Ok(js::value::undefined());
    }
    let free = pool_array(scope, agent, c"freeSockets", key)?;
    let free_count = match free {
        Some(free) => free.length(scope)?,
        None => 0,
    };
    let mut count = f64::from(free_count);
    if let Some(sockets) = pool_array(scope, agent, c"sockets", key)? {
        count += f64::from(sockets.length(scope)?);
    }
    let over = to_number(scope, agent, c"totalSocketCount")?
        > to_number(scope, agent, c"maxTotalSockets")?
        || count > to_number(scope, agent, c"maxSockets")?
        || f64::from(free_count) >= to_number(scope, agent, c"maxFreeSockets")?;
    let socket_value = socket.to_jsval_throwing(scope)?;
    let keep = !over
        && crate::support::call_method(
            scope,
            agent,
            c"keepSocketAlive",
            agent_class::natives::keep_socket_alive,
            &[socket_value],
            |scope| agent_class::keep_socket_alive(scope, agent, socket_value),
            js::conversion::to_boolean,
        )?;
    if !keep {
        Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
        return Ok(js::value::undefined());
    }
    let free = pool_array_or_new(scope, agent, c"freeSockets", key)?;
    socket.set_property(scope, c"_httpMessage", HandleValue::null())?;
    crate::support::call_method(
        scope,
        agent,
        c"removeSocket",
        agent_class::natives::remove_socket,
        &[socket_value, options.to_jsval_throwing(scope)?],
        |scope| Ok(remove_socket(scope, agent, socket, options, key)?),
        |_| (),
    )?;
    let on_error = crate::support::shared_named_function(
        scope,
        free_socket_error_listener,
        c"freeSocketErrorListener",
        1,
    )?;
    crate::events::listen(scope, socket, c"once", c"error", on_error)?;
    install_data_guard(scope, socket)?;
    free.push(scope, socket)?;
    Ok(js::value::undefined())
}

/// `removeSocket` of `agent` for a socket of the connection `key`: remove `socket` from the pools,
/// and create a socket with `options` for a waiting request.
fn remove_socket(
    scope: &Scope<'_>,
    agent: Object<'_>,
    socket: Object<'_>,
    options: Object<'_>,
    key: PoolKey<'_>,
) -> Result<(), ExnThrown> {
    let mut pools = vec![c"sockets"];
    if !super::wire::socket_writable(scope, socket)? {
        pools.push(c"freeSockets");
    }
    for pool in pools {
        if let Some(sockets) = pool_array(scope, agent, pool, key)? {
            let entries = sockets.to_vec(scope)?;
            let index = entries.iter().position(|entry| {
                entry.is_object() && entry.get().to_object() == socket.handle().get()
            });
            if let Some(index) = index {
                sockets.remove(scope, index as u32, 1)?;
                if sockets.length(scope)? == 0 {
                    delete_pool_entry(scope, agent, pool, key)?;
                }
            }
        }
    }
    let mut waiting = None;
    let mut options = Some(options);
    if let Some(requests) = pool_array(scope, agent, c"requests", key)? {
        if requests.length(scope)? > 0 {
            waiting = Object::from_raw_value(scope, *requests.get_element(scope, 0)?).ok();
        }
    }
    if waiting.is_none() {
        if let Some(requests) = object_property(scope, agent, c"requests")? {
            if let Some(name) = requests.own_enumerable_keys(scope)?.first() {
                let key = PoolKey::new(scope, *name)?;
                let busy = match pool_array(scope, agent, c"sockets", key)? {
                    Some(sockets) => sockets.length(scope)? > 0,
                    None => false,
                };
                if !busy {
                    if let Some(queue) =
                        crate::support::as_array(scope, requests.get_property_by_id(scope, key.0)?)
                    {
                        waiting = Object::from_raw_value(scope, *queue.get_element(scope, 0)?).ok();
                        options = match waiting {
                            Some(request) => match super::outgoing::try_state_of(scope, request)? {
                                Some(state) => with_client(&state, |client| {
                                    client
                                        .agent_options
                                        .as_ref()
                                        .map(|options| options.get(scope))
                                })
                                .flatten(),
                                None => None,
                            },
                            None => None,
                        };
                    }
                }
            }
        }
    }
    if let (Some(request), Some(options)) = (waiting, options) {
        if let Some(state) = super::outgoing::try_state_of(scope, request)? {
            with_client(&state, |client| client.agent_options = None);
        }
        create_socket_for(scope, agent, request, options, replaced_socket)?;
    }
    Ok(())
}

/// The `error` listener of a free socket, whose `this` is the socket: destroy the socket and
/// remove it from its agent.
fn free_socket_error_listener(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = crate::support::this_object(scope, &args)?;
    Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
    crate::events::emit(scope, socket, c"agentRemove", &[])?;
    Ok(js::value::undefined())
}

/// Destroy the free socket `socket` if it buffers data, and otherwise destroy it once it reads
/// data or the end of the connection, as Node.js's `installFreeSocketDataGuard` does. A
/// connecting socket gets the guard once it connected. Only `net.Socket`s get the guard.
fn install_data_guard(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let buffered = socket.get_property(scope, c"readableLength")?;
    if buffered.is_number() && buffered.to_number() > 0.0 {
        Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
        return Ok(());
    }
    if crate::support::truthy(scope, socket, c"connecting")? {
        let on_connect =
            crate::support::shared_named_function(scope, guard_on_connect, c"onConnect", 0)?;
        return crate::events::listen(scope, socket, c"once", c"connect", on_connect);
    }
    crate::net::socket::guard_reads(scope, socket, true)
}

/// The `connect` listener of a free socket that was connecting, whose `this` is the socket.
fn guard_on_connect(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    install_data_guard(scope, crate::support::this_object(scope, &args)?)?;
    Ok(js::value::undefined())
}

/// Remove the guard [`install_data_guard`] gave `socket`.
fn remove_data_guard(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let on_connect =
        crate::support::shared_named_function(scope, guard_on_connect, c"onConnect", 0)?;
    crate::events::listen(scope, socket, c"removeListener", c"connect", on_connect)?;
    crate::net::socket::guard_reads(scope, socket, false)
}

/// Give `request` `socket`, as Node.js's `setRequestSocket` does: through the request's
/// `onSocket`, with the request's own timeout on the socket if it differs from the agent's.
fn set_request_socket(
    scope: &Scope<'_>,
    agent: Object<'_>,
    request: Object<'_>,
    socket: Object<'_>,
) -> Result<(), ExnThrown> {
    let socket_value = socket.to_jsval_throwing(scope)?;
    crate::support::call_method(
        scope,
        request,
        c"onSocket",
        super::client::client_request_class::natives::on_socket,
        &[socket_value],
        |scope| {
            let error = HandleValue::undefined();
            Ok(super::client_socket::on_socket(
                scope,
                request,
                socket_value,
                error,
            )?)
        },
        |_| (),
    )?;
    let agent_timeout = match object_property(scope, agent, c"options")? {
        Some(options) => {
            let timeout = options.get_property(scope, c"timeout")?;
            if js::conversion::to_boolean(timeout) {
                timeout
            } else {
                scope.root_value(js::value::from_f64(0.0))
            }
        }
        None => scope.root_value(js::value::from_f64(0.0)),
    };
    let timeout = request.get_property(scope, c"timeout")?;
    if timeout.is_undefined() || js::comparison::same_value(scope, timeout, agent_timeout)? {
        return Ok(());
    }
    Function::call_by_name(scope, socket.handle(), c"setTimeout", &[timeout])?;
    Ok(())
}

/// Listen to `free`, `close`, `timeout` and `agentRemove` on the socket `socket` the agent created
/// with `options`, as Node.js's `installListeners` does.
fn install_listeners(
    scope: &Scope<'_>,
    agent: Object<'_>,
    socket: Object<'_>,
    options: Object<'_>,
) -> Result<(), ExnThrown> {
    let state = js::class::create_instance_with::<AgentSocketImpl>(scope, |_| AgentSocketImpl {
        agent: Heap::from(agent),
        socket: Heap::from(socket),
        options: Heap::from(options),
        listeners: Vec::new(),
    })?;
    for (event, body) in SOCKET_EVENTS {
        let listener = Function::new_callback(scope, c"", 0, body, state)?;
        crate::events::listen(scope, socket, c"on", event, *listener)?;
        state.data_mut().listeners.push(Heap::from(*listener));
    }
    Ok(())
}

/// The agent, socket and options of the payload `payload` of a socket listener.
fn agent_socket<'s>(
    scope: &'s Scope<'_>,
    payload: HandleValue<'_>,
) -> (AgentSocket<'s>, Object<'s>, Object<'s>, Object<'s>) {
    let state = js::function::cast_payload::<AgentSocket>(scope, payload);
    let data = state.data();
    let (agent, socket, options) = (
        data.agent.get(scope),
        data.socket.get(scope),
        data.options.get(scope),
    );
    drop(data);
    (state, agent, socket, options)
}

/// The `free` listener of a socket of an agent: emit `free` on the agent with the socket and its
/// options.
fn socket_on_free(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let (_, agent, socket, options) = agent_socket(scope, payload);
    crate::events::emit(
        scope,
        agent,
        c"free",
        &[
            socket.to_jsval_throwing(scope)?,
            options.to_jsval_throwing(scope)?,
        ],
    )?;
    Ok(js::value::undefined())
}

/// The `close` listener of a socket of an agent: count one socket less and remove it.
fn socket_on_close(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let (_, agent, socket, options) = agent_socket(scope, payload);
    count_sockets(scope, agent, -1.0)?;
    Function::call_by_name(
        scope,
        agent.handle(),
        c"removeSocket",
        &[
            socket.to_jsval_throwing(scope)?,
            options.to_jsval_throwing(scope)?,
        ],
    )?;
    Ok(js::value::undefined())
}

/// The `timeout` listener of a socket of an agent: destroy the socket if it is free.
fn socket_on_timeout(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let (_, agent, socket, _) = agent_socket(scope, payload);
    let Some(pool) = object_property(scope, agent, c"freeSockets")? else {
        return Ok(js::value::undefined());
    };
    for key in pool.own_enumerable_keys(scope)? {
        let sockets = crate::http::get_by_key(scope, pool, key)?;
        let Some(sockets) = crate::support::as_array(scope, sockets) else {
            continue;
        };
        for entry in sockets.to_vec(scope)? {
            if entry.is_object() && entry.get().to_object() == socket.handle().get() {
                Function::call_by_name(
                    scope,
                    socket.handle(),
                    c"destroy",
                    js::function::EmptyArgs,
                )?;
                return Ok(js::value::undefined());
            }
        }
    }
    Ok(js::value::undefined())
}

/// The `agentRemove` listener of a socket of an agent: count one socket less, remove it, and
/// remove the agent's listeners from it.
fn socket_on_remove(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let (state, agent, socket, options) = agent_socket(scope, payload);
    count_sockets(scope, agent, -1.0)?;
    Function::call_by_name(
        scope,
        agent.handle(),
        c"removeSocket",
        &[
            socket.to_jsval_throwing(scope)?,
            options.to_jsval_throwing(scope)?,
        ],
    )?;
    let listeners: Vec<Object<'_>> = state
        .data()
        .listeners
        .iter()
        .map(|listener| listener.get(scope))
        .collect();
    // Node.js removes `close` first.
    for index in [1, 0, 2, 3] {
        if let Some(listener) = listeners.get(index) {
            let event = SOCKET_EVENTS[index].0;
            crate::events::listen(scope, socket, c"removeListener", event, *listener)?;
        }
    }
    Ok(js::value::undefined())
}

/// Create a socket for `request` with `options` through the agent's `createSocket`, which calls
/// `done` with an array of the agent and `request` as its payload and `(error, socket)`.
fn create_socket_for(
    scope: &Scope<'_>,
    agent: Object<'_>,
    request: Object<'_>,
    options: Object<'_>,
    done: js::function::Callback,
) -> Result<(), ExnThrown> {
    let payload = [
        agent.to_jsval_throwing(scope)?,
        request.to_jsval_throwing(scope)?,
    ];
    let payload = js::Array::with_contents(scope, &payload)?;
    let callback = Function::new_callback(scope, c"", 2, done, *payload)?;
    Function::call_by_name(
        scope,
        agent.handle(),
        c"createSocket",
        &[
            request.to_jsval_throwing(scope)?,
            options.to_jsval_throwing(scope)?,
            (*callback).to_jsval_throwing(scope)?,
        ],
    )?;
    Ok(())
}

/// The agent and the request of the payload `payload` of a [`create_socket_for`] callback.
fn agent_and_request<'s>(
    scope: &'s Scope<'_>,
    payload: HandleValue<'_>,
) -> Result<(Object<'s>, Object<'s>), ExnThrown> {
    let payload = js::function::cast_payload::<js::Object>(scope, payload);
    let agent = Object::from_jsval_throwing(scope, payload.get_element(scope, 0)?, ())?;
    let request = Object::from_jsval_throwing(scope, payload.get_element(scope, 1)?, ())?;
    Ok((agent, request))
}

/// The callback of the `createSocket` of `addRequest`, whose payload is the agent and the request:
/// fail the request with the error, or give it the socket.
fn added_socket(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let (agent, request) = agent_and_request(scope, payload)?;
    let (error, socket) = (args.get(0), args.get(1));
    if js::conversion::to_boolean(error) {
        Function::call_by_name(scope, request.handle(), c"onSocket", &[socket, error])?;
        return Ok(js::value::undefined());
    }
    let socket = Object::from_jsval_throwing(scope, socket, ())?;
    set_request_socket(scope, agent, request, socket)?;
    Ok(js::value::undefined())
}

/// The callback of the `createSocket` of `removeSocket`, whose payload is the agent and the
/// request: fail the request with the error, or emit `free` on the socket, which gives it to the
/// next waiting request.
fn replaced_socket(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let (_, request) = agent_and_request(scope, payload)?;
    let (error, socket) = (args.get(0), args.get(1));
    if js::conversion::to_boolean(error) {
        Function::call_by_name(
            scope,
            request.handle(),
            c"onSocket",
            &[HandleValue::null(), error],
        )?;
        return Ok(js::value::undefined());
    }
    let socket = Object::from_jsval_throwing(scope, socket, ())?;
    crate::events::emit(scope, socket, c"free", &[])?;
    Ok(js::value::undefined())
}

/// The callback `createSocket` passes to `createConnection`, whose payload is the
/// [`SocketRequest`]: the first call adds the socket to the agent's `sockets`, listens to it and
/// reports it to the callback of `createSocket`, or reports the error.
fn socket_created(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let creation = js::function::cast_payload::<SocketRequest>(scope, payload);
    socket_created_with(scope, creation, args.get(0), args.get(1))?;
    Ok(js::value::undefined())
}

/// The body of [`socket_created`].
fn socket_created_with(
    scope: &Scope<'_>,
    creation: SocketRequest<'_>,
    error: HandleValue<'_>,
    socket: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let (agent, options, name, callback) = {
        let mut data = creation.data_mut();
        if std::mem::replace(&mut data.created, true) {
            return Ok(());
        }
        (
            data.agent.get(scope),
            data.options.get(scope),
            data.name.clone(),
            data.callback.get(scope),
        )
    };
    if js::conversion::to_boolean(error) {
        Function::call(scope, HandleValue::undefined(), callback, &[error])?;
        return Ok(());
    }
    let socket_object = Object::from_jsval_throwing(scope, socket, ())?;
    let key = PoolKey::new(scope, name.as_str().to_jsval_throwing(scope)?)?;
    pool_array_or_new(scope, agent, c"sockets", key)?.push(scope, socket_object)?;
    count_sockets(scope, agent, 1.0)?;
    install_listeners(scope, agent, socket_object, options)?;
    Function::call(
        scope,
        HandleValue::undefined(),
        callback,
        &[HandleValue::null(), socket],
    )?;
    Ok(())
}

#[core_runtime::jsfunction_class(
    name = "Agent",
    extends = "crate::events::event_emitter",
    self_construct
)]
pub mod agent_class {
    use super::*;

    /// <https://nodejs.org/api/http.html#class-httpagent>: an agent with `options`, which keeps
    /// connections alive with `keepAlive` and limits them with `maxSockets`, `maxFreeSockets`
    /// and `maxTotalSockets`. `proxyEnv` has no effect.
    #[constructor(length = 1)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        super::init_agent(scope, this, options, 80.0, "http:")
    }

    /// <https://nodejs.org/api/http.html#agentcreateconnectionoptions-callback>: a new
    /// `net.Socket` connected with `args`, as [`super::connect`] connects it.
    #[method(length = 0)]
    pub fn create_connection<'s>(
        scope: &'s Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        super::connect(scope, &args, false)
    }

    /// <https://nodejs.org/api/http.html#agentgetnameoptions>: the host, port and local address
    /// of `options`, and the address family and socket path if they are given, separated by
    /// `:`.
    #[method(length = 0)]
    pub fn get_name(
        scope: &Scope<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<String, ExnThrown> {
        let Some(options) = options
            .filter(|options| !options.is_undefined())
            .and_then(|options| Object::from_raw_value(scope, *options).ok())
        else {
            return Ok("localhost::".into());
        };
        let text = |name: &'static std::ffi::CStr| -> Result<Option<String>, ExnThrown> {
            let value = options.get_property(scope, name)?;
            if !js::conversion::to_boolean(value) {
                return Ok(None);
            }
            Ok(Some(String::from_jsval_throwing(scope, value, ())?))
        };
        let mut name = text(c"host")?.unwrap_or_else(|| "localhost".into());
        name.push(':');
        if let Some(port) = text(c"port")? {
            name.push_str(&port);
        }
        name.push(':');
        if let Some(address) = text(c"localAddress")? {
            name.push_str(&address);
        }
        let family = options.get_property(scope, c"family")?;
        if family.is_number() && matches!(family.to_number(), 4.0 | 6.0) {
            name.push_str(&format!(":{}", family.to_number()));
        }
        if let Some(path) = text(c"socketPath")? {
            name.push(':');
            name.push_str(&path);
        }
        Ok(name)
    }

    /// <https://nodejs.org/api/http.html#agentaddrequestreq-options>: give `request` a free
    /// socket for its connection, or a new one while the agent has fewer than `maxSockets` for
    /// the connection and fewer than `maxTotalSockets` in all, and queue it in `requests`
    /// otherwise. `options` can be a host followed by the port and the local address.
    #[method(length = 4)]
    pub fn add_request(
        scope: &Scope<'_>,
        this: Object<'_>,
        request: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
        port: Option<HandleValue<'_>>,
        local_address: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let request = Object::from_raw_value(scope, *request)?;
        let options = options.unwrap_or(HandleValue::undefined());
        let options = if options.is_string() {
            let legacy = Object::new_with_null_prototype(scope)?;
            legacy.set_property(scope, c"host", options)?;
            legacy.set_property(scope, c"port", port.unwrap_or(HandleValue::undefined()))?;
            legacy.set_property(
                scope,
                c"localAddress",
                local_address.unwrap_or(HandleValue::undefined()),
            )?;
            legacy.to_jsval_throwing(scope)?
        } else {
            options
        };
        let options = merged_options(scope, this, options)?;
        normalize_server_name(scope, options, request)?;
        let key = key_of(scope, this, options)?;
        let serving = !core_runtime::event_loop::running_as_command();
        if serving {
            remove_abandoned(scope, this, key)?;
        }
        let sockets = pool_array_or_new(scope, this, c"sockets", key)?;
        let free = pool_array(scope, this, c"freeSockets", key)?;
        let mut socket = None;
        if let Some(free) = free {
            while free.length(scope)? > 0 {
                let first = Object::from_raw_value(scope, *free.get_element(scope, 0)?)?;
                if !super::super::wire::socket_destroyed(scope, first)? {
                    break;
                }
                free.shift(scope)?;
            }
            let fifo =
                crate::support::is_str(scope, this.get_property(scope, c"scheduling")?, c"fifo")?;
            let taken = if fifo {
                free.shift(scope)?
            } else {
                free.pop(scope)?
            };
            socket = Object::from_raw_value(scope, *taken).ok();
            if free.length(scope)? == 0 {
                delete_pool_entry(scope, this, c"freeSockets", key)?;
            }
        }
        let free_count = match free {
            Some(free) => f64::from(free.length(scope)?),
            None => 0.0,
        };
        let count = free_count + f64::from(sockets.length(scope)?);
        let high_water_mark = options.get_property(scope, c"highWaterMark")?;
        if let Some(socket) = socket {
            if !high_water_mark.is_null_or_undefined() {
                let current = socket.get_property(scope, c"writableHighWaterMark")?;
                if !js::comparison::same_value(scope, current, high_water_mark)? {
                    if let Ok(state) = Object::from_raw_value(
                        scope,
                        *socket.get_property(scope, c"_writableState")?,
                    ) {
                        state.set_property(scope, c"highWaterMark", high_water_mark)?;
                    }
                }
            }
            let args = [
                socket.to_jsval_throwing(scope)?,
                request.to_jsval_throwing(scope)?,
            ];
            crate::support::call_method(
                scope,
                this,
                c"reuseSocket",
                natives::reuse_socket,
                &args,
                |scope| reuse_socket(scope, args[0], args[1]),
                |_| (),
            )?;
            set_request_socket(scope, this, request, socket)?;
            sockets.push(scope, socket)?;
        } else if count < to_number(scope, this, c"maxSockets")?
            && to_number(scope, this, c"totalSocketCount")?
                < to_number(scope, this, c"maxTotalSockets")?
        {
            create_socket_for(scope, this, request, options, added_socket)?;
        } else {
            if let Some(state) = super::super::outgoing::try_state_of(scope, request)? {
                with_client(&state, |client| {
                    client.agent_options = Some(Heap::from(options));
                    client.queued_context = js::async_context::current(scope).map(Heap::from);
                });
                if serving {
                    super::super::client_socket::wait_for_socket(scope, request)?;
                }
            }
            pool_array_or_new(scope, this, c"requests", key)?.push(scope, request)?;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/http.html#agentcreatesocketreq-options-callback>: a new socket
    /// for `request` from `createConnection`, with the request's timeout or the agent's, which
    /// the agent adds to `sockets` and listens to before it calls `callback` with it.
    #[method(length = 3)]
    pub fn create_socket(
        scope: &Scope<'_>,
        this: Object<'_>,
        request: HandleValue<'_>,
        options: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let request = Object::from_raw_value(scope, *request)?;
        let options = merged_options(scope, this, options)?;
        normalize_server_name(scope, options, request)?;
        let timeout = request.get_property(scope, c"timeout")?;
        let timeout = if js::conversion::to_boolean(timeout) {
            timeout
        } else {
            match object_property(scope, this, c"options")? {
                Some(own) => own.get_property(scope, c"timeout")?,
                None => HandleValue::undefined(),
            }
        };
        if js::conversion::to_boolean(timeout) {
            options.set_property(scope, c"timeout", timeout)?;
        }
        let name = name_of(scope, this, options)?;
        options.set_property(scope, c"_agentKey", name.as_str())?;
        options.set_property(scope, c"encoding", HandleValue::null())?;
        let creation =
            js::class::create_instance_with::<SocketRequestImpl>(scope, |_| SocketRequestImpl {
                agent: Heap::from(this),
                options: Heap::from(options),
                name,
                callback: Heap::from(callback.get()),
                created: false,
            })?;
        let created = Function::new_callback(scope, c"", 2, socket_created, creation)?;
        if crate::support::truthy(scope, this, c"keepAlive")? {
            options.set_property(scope, c"keepAlive", this.get_property(scope, c"keepAlive")?)?;
            options.set_property(
                scope,
                c"keepAliveInitialDelay",
                this.get_property(scope, c"keepAliveMsecs")?,
            )?;
        }
        let socket = Function::call_by_name(
            scope,
            this.handle(),
            c"createConnection",
            &[
                options.to_jsval_throwing(scope)?,
                (*created).to_jsval_throwing(scope)?,
            ],
        )?;
        if js::conversion::to_boolean(socket) {
            socket_created_with(scope, creation, HandleValue::null(), socket)?;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/http.html#agentremovesocketsocket-options>: remove `socket` from
    /// `sockets`, and from `freeSockets` if it isn't writable, then create a socket for the first
    /// request waiting for the connection, or for another connection without sockets.
    #[method(length = 2)]
    pub fn remove_socket(
        scope: &Scope<'_>,
        this: Object<'_>,
        socket: HandleValue<'_>,
        options: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let socket = Object::from_raw_value(scope, *socket)?;
        let options = Object::from_raw_value(scope, *options)?;
        let key = key_of(scope, this, options)?;
        Ok(super::remove_socket(scope, this, socket, options, key)?)
    }

    /// <https://nodejs.org/api/http.html#agentkeepsocketalivesocket>: keep `socket` alive for
    /// the next request, without keeping the event loop alive, with the agent's timeout, or a
    /// second less than the `Keep-Alive` timeout of the response if that is shorter. Returns
    /// `false` if that leaves no time.
    #[method(length = 1)]
    pub fn keep_socket_alive(
        scope: &Scope<'_>,
        this: Object<'_>,
        socket: HandleValue<'_>,
    ) -> Result<bool, Thrown> {
        let socket = Object::from_raw_value(scope, *socket)?;
        let delay = this.get_property(scope, c"keepAliveMsecs")?;
        crate::support::call_method(
            scope,
            socket,
            c"setKeepAlive",
            socket_class::natives::set_keep_alive,
            &[scope.root_value(js::value::from_bool(true)), delay],
            |_| Ok(()),
            |_| (),
        )?;
        crate::support::call_method(
            scope,
            socket,
            c"unref",
            socket_class::natives::unref,
            &[],
            |scope| Ok(socket_class::unref(scope, socket).map(|_| ())?),
            |_| (),
        )?;
        let zero = scope.root_value(js::value::from_f64(0.0));
        let mut timeout = match object_property(scope, this, c"options")? {
            Some(own) => {
                let timeout = own.get_property(scope, c"timeout")?;
                if js::conversion::to_boolean(timeout) {
                    timeout
                } else {
                    zero
                }
            }
            None => zero,
        };
        let mut keep = true;
        let hint =
            match Object::from_raw_value(scope, *socket.get_property(scope, c"_httpMessage")?) {
                Ok(request) => match object_property(scope, request, c"res")? {
                    Some(response) => {
                        crate::http::incoming::header_text(scope, response, "keep-alive")?
                    }
                    None => None,
                },
                Err(_) => None,
            };
        if let Some(hint) = hint.filter(|hint| !hint.is_empty()) {
            let digits: String = hint
                .strip_prefix("timeout=")
                .unwrap_or_default()
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            if let Ok(seconds) = digits.parse::<f64>() {
                let buffer = this.num_or(scope, c"agentKeepAliveTimeoutBuffer", 1000.0)?;
                let server = (seconds * 1000.0 - buffer).max(0.0);
                if server == 0.0 {
                    keep = false;
                } else if server < f64::from_jsval_throwing(scope, timeout, ())? {
                    timeout = scope.root_value(js::value::from_f64(server));
                }
            }
        }
        let current = socket.get_property(scope, c"timeout")?;
        if !js::comparison::strictly_equal(scope, current, timeout)? {
            crate::support::call_method(
                scope,
                socket,
                c"setTimeout",
                socket_class::natives::set_timeout,
                &[timeout],
                |scope| socket_class::set_timeout(scope, socket, timeout, None).map(|_| ()),
                |_| (),
            )?;
        }
        Ok(keep)
    }

    /// <https://nodejs.org/api/http.html#agentreusesocketsocket-request>: take `socket` out of
    /// the free state for `request`, which gets `reusedSocket`, and keep the event loop alive
    /// for it again.
    #[method(length = 2)]
    pub fn reuse_socket(
        scope: &Scope<'_>,
        socket: HandleValue<'_>,
        request: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let socket = Object::from_raw_value(scope, *socket)?;
        let request = Object::from_raw_value(scope, *request)?;
        let on_error = crate::support::shared_named_function(
            scope,
            free_socket_error_listener,
            c"freeSocketErrorListener",
            1,
        )?;
        crate::events::listen(scope, socket, c"removeListener", c"error", on_error)?;
        remove_data_guard(scope, socket)?;
        request.set_property(scope, c"reusedSocket", true)?;
        crate::support::call_method(
            scope,
            socket,
            c"ref",
            socket_class::natives::ref_impl,
            &[],
            |scope| Ok(socket_class::ref_impl(scope, socket).map(|_| ())?),
            |_| (),
        )?;
        Ok(())
    }

    /// <https://nodejs.org/api/http.html#agentdestroy>: destroy the free sockets and the sockets
    /// in use.
    pub fn destroy(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        for pool in [c"freeSockets", c"sockets"] {
            let Some(pool) = object_property(scope, this, pool)? else {
                continue;
            };
            for key in pool.own_enumerable_keys(scope)? {
                let sockets = crate::http::get_by_key(scope, pool, key)?;
                let Some(sockets) = crate::support::as_array(scope, sockets) else {
                    continue;
                };
                let mut index = 0;
                while index < sockets.length(scope)? {
                    let socket = sockets.get_element(scope, index)?;
                    if let Ok(socket) = Object::from_raw_value(scope, *socket) {
                        Function::call_by_name(
                            scope,
                            socket.handle(),
                            c"destroy",
                            js::function::EmptyArgs,
                        )?;
                    }
                    index += 1;
                }
            }
        }
        Ok(())
    }

    /// Define `Agent.defaultMaxSockets`.
    #[setup]
    pub fn setup(scope: &Scope<'_>, ctor: Object<'_>, _proto: Object<'_>) -> Result<(), ExnThrown> {
        ctor.set_property(scope, c"defaultMaxSockets", f64::INFINITY)
    }
}

/// The symbol of the property that `https.request` sets on the options of a request with its own
/// `checkServerIdentity`, to a number that no other request gets. It keeps such a request from
/// using a connection whose server another check accepted, and others from using its connection.
static PER_REQUEST_CHECK: js::symbol::CachedSymbol =
    js::symbol::CachedSymbol::new(c"per-request checkServerIdentity");

js::instance_local! {
    static PER_REQUEST_CHECKS: std::cell::Cell<f64> = const { std::cell::Cell::new(0.0) };
}

/// Mark `options`, those of an `https:` request, if they have their own `checkServerIdentity`, and
/// not the default one or that of the request's agent.
pub(super) fn mark_per_request_check(
    scope: &Scope<'_>,
    options: Object<'_>,
) -> Result<(), ExnThrown> {
    let check = options.get_property(scope, c"checkServerIdentity")?;
    if check.is_undefined() || crate::tls::is_default_check(scope, check)? {
        return Ok(());
    }
    let agent = options.get_property(scope, c"agent")?;
    let agent = if agent.is_null_or_undefined() {
        let create = options.get_property(scope, c"createConnection")?;
        if js::function::is_callable(create) {
            None
        } else {
            Some(crate::http::current_global_agent(scope, true)?)
        }
    } else {
        Object::from_raw_value(scope, *agent).ok()
    };
    if let Some(agent) = agent {
        if let Some(own) = object_property(scope, agent, c"options")? {
            if !own
                .get_property(scope, c"checkServerIdentity")?
                .is_undefined()
            {
                return Ok(());
            }
        }
    }
    let index = PER_REQUEST_CHECKS.get() + 1.0;
    PER_REQUEST_CHECKS.set(index);
    options.set_property_by_id(scope, PER_REQUEST_CHECK.id(scope)?, index)
}

/// `agent._sessionCache.map` and `agent._sessionCache.list`.
fn session_cache<'s>(
    scope: &'s Scope<'_>,
    agent: Object<'_>,
) -> Result<Option<(Object<'s>, js::Array<'s>)>, ExnThrown> {
    let Some(cache) = object_property(scope, agent, c"_sessionCache")? else {
        return Ok(None);
    };
    let list = crate::support::as_array(scope, cache.get_property(scope, c"list")?);
    Ok(object_property(scope, cache, c"map")?.zip(list))
}

/// The `session` listener of a socket of an `https.Agent`, whose payload is an array of the agent
/// and the connection's name: keep the session for the next connection.
fn cache_session(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let payload = js::function::cast_payload::<js::Object>(scope, payload);
    let agent = Object::from_jsval_throwing(scope, payload.get_element(scope, 0)?, ())?;
    let args = [payload.get_element(scope, 1)?, args.get(0)];
    Function::call_by_name(scope, agent.handle(), c"_cacheSession", &args)?;
    Ok(js::value::undefined())
}

/// The `close` listener of a socket of an `https.Agent`, whose payload is that of
/// [`cache_session`]: forget the session of the connection if an error closed it.
fn evict_session(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if js::conversion::to_boolean(args.get(0)) {
        let payload = js::function::cast_payload::<js::Object>(scope, payload);
        let agent = Object::from_jsval_throwing(scope, payload.get_element(scope, 0)?, ())?;
        let args = [payload.get_element(scope, 1)?];
        Function::call_by_name(scope, agent.handle(), c"_evictSession", &args)?;
    }
    Ok(js::value::undefined())
}

/// Append the `pfx` option `pfx` of `options` to the connection name `name`: each element of an
/// array with its passphrase or that of `options`, as Node.js's `getPfxAgentKey` does.
fn push_pfx_key(
    scope: &Scope<'_>,
    name: &mut String,
    pfx: HandleValue<'_>,
    options: Object<'_>,
) -> Result<(), ExnThrown> {
    let Some(entries) = crate::support::array_elements(scope, pfx)? else {
        name.push_str(&String::from_jsval_throwing(scope, pfx, ())?);
        return Ok(());
    };
    let shared = options.get_property(scope, c"passphrase")?;
    for entry in entries {
        let (raw, passphrase) = match Object::from_raw_value(scope, *entry) {
            Ok(object) => (
                option_or(scope, object, c"buf", entry)?,
                option_or(scope, object, c"passphrase", shared)?,
            ),
            Err(_) => (entry, shared),
        };
        for part in [raw, passphrase] {
            name.push(':');
            name.push_str(&String::from_jsval_throwing(scope, part, ())?);
        }
    }
    Ok(())
}

/// When a TLS option isn't part of the name of a connection.
#[derive(Clone, Copy)]
enum Unless {
    Falsy,
    Undefined,
    /// If it is falsy or equal to the `host` option.
    Host,
}

/// The TLS options in the name of a connection, in Node.js's order.
const TLS_OPTIONS: [(&std::ffi::CStr, Unless); 20] = [
    (c"ca", Unless::Falsy),
    (c"cert", Unless::Falsy),
    (c"clientCertEngine", Unless::Falsy),
    (c"ciphers", Unless::Falsy),
    (c"key", Unless::Falsy),
    (c"pfx", Unless::Falsy),
    (c"rejectUnauthorized", Unless::Undefined),
    (c"servername", Unless::Host),
    (c"minVersion", Unless::Falsy),
    (c"maxVersion", Unless::Falsy),
    (c"secureProtocol", Unless::Falsy),
    (c"crl", Unless::Falsy),
    (c"honorCipherOrder", Unless::Undefined),
    (c"ecdhCurve", Unless::Falsy),
    (c"dhparam", Unless::Falsy),
    (c"secureOptions", Unless::Undefined),
    (c"sessionIdContext", Unless::Falsy),
    (c"sigalgs", Unless::Falsy),
    (c"privateKeyIdentifier", Unless::Falsy),
    (c"privateKeyEngine", Unless::Falsy),
];

#[core_runtime::jsfunction_class(name = "Agent", extends = "super::agent_class", self_construct)]
pub mod https_agent_class {
    use super::*;

    /// <https://nodejs.org/api/https.html#class-httpsagent>: an `http.Agent` for `https:`,
    /// with port 443 unless `options` give another `defaultPort` or `protocol`.
    /// `maxCachedSessions` limits the sessions of the connections that use `node:tls`.
    #[constructor(length = 1)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let given = Object::new_with_null_prototype(scope)?;
        if let Some(options) =
            options.and_then(|options| Object::from_raw_value(scope, *options).ok())
        {
            given.assign(scope, options)?;
        }
        if given
            .get_property(scope, c"defaultPort")?
            .is_null_or_undefined()
        {
            given.set_property(scope, c"defaultPort", 443)?;
        }
        if given
            .get_property(scope, c"protocol")?
            .is_null_or_undefined()
        {
            given.set_property(scope, c"protocol", "https:")?;
        }
        let given = given.to_jsval_throwing(scope)?;
        super::init_agent(scope, this, Some(given), 80.0, "http:")?;
        let own = object_property(scope, this, c"options")?;
        let cached = match own {
            Some(own) => own.get_property(scope, c"maxCachedSessions")?,
            None => HandleValue::undefined(),
        };
        if cached.is_undefined() {
            this.set_property(scope, c"maxCachedSessions", 100)?;
        } else {
            this.set_property(scope, c"maxCachedSessions", cached)?;
        }
        let cache = Object::new_plain(scope)?;
        cache.set_property(scope, c"map", Object::new_plain(scope)?)?;
        cache.set_property(scope, c"list", *js::Array::new(scope, 0)?)?;
        this.set_property(scope, c"_sessionCache", cache)?;
        Ok(())
    }

    /// <https://nodejs.org/api/https.html#class-httpsagent>: the name `http.Agent` gives the
    /// connection, and the TLS options of `options`, separated by `:`.
    #[method(length = 0)]
    pub fn get_name(
        scope: &Scope<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<String, ExnThrown> {
        let mut name = super::agent_class::get_name(scope, options)?;
        let options = options.and_then(|options| Object::from_raw_value(scope, *options).ok());
        for (option, unless) in TLS_OPTIONS {
            name.push(':');
            let Some(options) = options else {
                continue;
            };
            let value = options.get_property(scope, option)?;
            let given = match unless {
                Unless::Undefined => !value.is_undefined(),
                Unless::Falsy => js::conversion::to_boolean(value),
                Unless::Host => {
                    let host = options.get_property(scope, c"host")?;
                    js::conversion::to_boolean(value)
                        && !js::comparison::strictly_equal(scope, value, host)?
                }
            };
            if !given {
                continue;
            }
            if option == c"pfx" {
                push_pfx_key(scope, &mut name, value, options)?;
            } else if option == c"sigalgs" {
                let json = js::json::stringify(scope, value, None, None)?;
                name.push_str(json.as_deref().unwrap_or("undefined"));
            } else {
                name.push_str(&String::from_jsval_throwing(scope, value, ())?);
            }
        }
        if let Some(options) = options {
            let check = options.get_property_by_id(scope, PER_REQUEST_CHECK.id(scope)?)?;
            if js::conversion::to_boolean(check) {
                name.push(':');
                name.push_str(&String::from_jsval_throwing(scope, check, ())?);
            }
        }
        Ok(name)
    }

    /// A new socket for `https:` requests connected with `args`, as [`super::connect`] connects it.
    /// A connection of `node:tls` resumes the session of an earlier one with the same name.
    #[method(length = 0)]
    pub fn create_connection<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        let options = args
            .first()
            .and_then(|options| Object::from_raw_value(scope, **options).ok());
        let Some(options) = options else {
            return super::connect(scope, &args, true);
        };
        let key = options.get_property(scope, c"_agentKey")?;
        let check = options.get_property_by_id(scope, PER_REQUEST_CHECK.id(scope)?)?;
        if !js::conversion::to_boolean(key)
            || js::conversion::to_boolean(check)
            || secure_route(scope, options)? == SecureRoute::Host
        {
            return super::connect(scope, &args, true);
        }
        let session = Function::call_by_name(scope, this.handle(), c"_getSession", &[key])?;
        let resuming = Object::new_with_null_prototype(scope)?;
        if js::conversion::to_boolean(session) {
            resuming.set_property(scope, c"session", session)?;
        }
        resuming.assign(scope, options)?;
        let socket = super::connect(scope, &[resuming.to_jsval_throwing(scope)?], true)?;
        let payload = js::Array::with_contents(scope, &[this.to_jsval_throwing(scope)?, key])?;
        let on_session = Function::new_callback(scope, c"", 1, cache_session, *payload)?;
        crate::events::listen(scope, socket, c"on", c"session", *on_session)?;
        let on_close = Function::new_callback(scope, c"", 1, evict_session, *payload)?;
        crate::events::listen(scope, socket, c"once", c"close", *on_close)?;
        Ok(socket)
    }

    /// Like `http.Agent`'s, but the socket of a request with its own `checkServerIdentity` isn't
    /// kept alive.
    #[method(length = 1)]
    pub fn keep_socket_alive(
        scope: &Scope<'_>,
        this: Object<'_>,
        socket: HandleValue<'_>,
    ) -> Result<bool, Thrown> {
        let object = Object::from_raw_value(scope, *socket)?;
        if crate::tls::socket::has_per_request_check(scope, object)? {
            return Ok(false);
        }
        super::agent_class::keep_socket_alive(scope, this, socket)
    }

    /// The cached session of the connection named `key`.
    #[method(name = "_getSession")]
    pub fn get_session_impl<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        key: HandleValue<'_>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        match session_cache(scope, this)? {
            Some((map, _)) => map.get_property_by_id(scope, PoolKey::new(scope, key)?.0),
            None => Ok(HandleValue::undefined()),
        }
    }

    /// Cache `session` for the connection named `key`, in place of the oldest session if
    /// `maxCachedSessions` are cached.
    #[method(name = "_cacheSession")]
    pub fn cache_session_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        key: HandleValue<'_>,
        session: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        let max = to_number(scope, this, c"maxCachedSessions")?;
        let Some((map, list)) = session_cache(scope, this)?.filter(|_| max != 0.0) else {
            return Ok(());
        };
        let id = PoolKey::new(scope, key)?.0;
        if !js::conversion::to_boolean(map.get_property_by_id(scope, id)?) {
            if f64::from(list.length(scope)?) >= max {
                let oldest = list.shift(scope)?;
                map.delete_property_by_id(scope, PoolKey::new(scope, oldest)?.0)?;
            }
            list.push(scope, key)?;
        }
        map.set_property_by_id(scope, id, session)
    }

    /// Forget the cached session of the connection named `key`.
    #[method(name = "_evictSession")]
    pub fn evict_session_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        key: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        let Some((map, list)) = session_cache(scope, this)? else {
            return Ok(());
        };
        for (index, entry) in list.to_vec(scope)?.into_iter().enumerate() {
            if js::comparison::strictly_equal(scope, entry, key)? {
                list.remove(scope, index as u32, 1)?;
                map.delete_property_by_id(scope, PoolKey::new(scope, key)?.0)?;
                break;
            }
        }
        Ok(())
    }
}
