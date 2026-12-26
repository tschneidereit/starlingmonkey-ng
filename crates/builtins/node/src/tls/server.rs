// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `tls.Server`, ported from Node.js's `lib/internal/tls/wrap.js`: a `net.Server` that runs TLS
//! over each connection it accepts.

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::context::{context_of, create_secure_context};
use super::socket::{accept_peer, init_socket, peer_error, tls_socket_class, SocketOptions};
use crate::errors::{validate_function, ErrorKind, NodeError, Thrown};
use crate::net::server::{ServerState, ServerStateImpl};

/// The state of a `tls.Server`: the state of the `net.Server`, and the contexts of the server names.
#[core_runtime::jsclass(hidden, extends = ServerState)]
pub(crate) struct TlsServerState {
    parent: ServerStateImpl,
    /// The contexts of `addContext`, with the lowercase server names, which can have `*` for a part
    /// of a label.
    contexts: Vec<ServerNameContext>,
    /// The `SNICallback` option.
    sni_callback: Option<Heap<js::object::Object>>,
    #[no_trace]
    handshake_timeout: f64,
}

#[core_runtime::jsmethods]
impl TlsServerState {}

/// A context for the clients that ask for a server name.
#[js::must_root]
#[derive(core_runtime::Traceable)]
pub(crate) struct ServerNameContext {
    #[no_trace]
    pattern: String,
    context: Heap<js::object::Object>,
}

/// Whether `name` matches `pattern`, both in lowercase, where a `*` stands for any characters but
/// dots.
fn matches(pattern: &str, name: &str) -> bool {
    let (mut pattern_labels, mut labels) = (pattern.split('.'), name.split('.'));
    loop {
        match (pattern_labels.next(), labels.next()) {
            (None, None) => return true,
            (Some(pattern), Some(label)) if matches_label(pattern, label) => {}
            _ => return false,
        }
    }
}

/// Whether `label` consists of the parts of `pattern` between its `*`s, in order.
fn matches_label(pattern: &str, label: &str) -> bool {
    let Some((prefix, rest)) = pattern.split_once('*') else {
        return pattern == label;
    };
    let Some(mut label) = label.strip_prefix(prefix) else {
        return false;
    };
    let mut parts: Vec<&str> = rest.split('*').collect();
    let suffix = parts.pop().unwrap_or_default();
    for part in parts {
        match label.find(part) {
            Some(index) => label = &label[index + part.len()..],
            None => return false,
        }
    }
    label.ends_with(suffix)
}

/// The options of `setSecureContext` that the server has properties for.
const CONTEXT_OPTIONS: [&std::ffi::CStr; 13] = [
    c"pfx",
    c"key",
    c"passphrase",
    c"cert",
    c"clientCertEngine",
    c"ca",
    c"minVersion",
    c"maxVersion",
    c"secureProtocol",
    c"crl",
    c"ciphers",
    c"dhparam",
    c"secureOptions",
];

/// The options of a new context that the server's properties of the same names don't cover.
const OTHER_CONTEXT_OPTIONS: [&std::ffi::CStr; 10] = [
    c"sigalgs",
    c"ecdhCurve",
    c"sessionIdContext",
    c"ticketKeys",
    c"sessionTimeout",
    c"privateKeyIdentifier",
    c"privateKeyEngine",
    c"certificateCompression",
    c"allowPartialTrustChain",
    c"honorCipherOrder",
];

/// The `SNICallback` of a server without that option, whose payload is the server: call the
/// callback with the last context that `addContext` added for the server name, or without one.
fn default_sni_callback(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let server = js::function::cast_payload::<js::Object>(scope, payload);
    let name = String::from_jsval_throwing(scope, args.get(0), ())?.to_ascii_lowercase();
    let context = {
        let state = server_class::state_of(scope, server)?;
        let data = state.data();
        let found = data
            .contexts
            .iter()
            .rev()
            .find(|entry| matches(&entry.pattern, &name));
        found.map(|entry| entry.context.get(scope))
    };
    let context = match context {
        Some(context) => context.to_jsval_throwing(scope)?,
        None => HandleValue::undefined(),
    };
    let args = [args.get(1), HandleValue::null(), context];
    Function::call(scope, HandleValue::undefined(), args[0], &args[1..])?;
    Ok(js::value::undefined())
}

/// The `connection` listener of a server, whose `this` is the server: run TLS over the socket. The
/// server emits `secureConnection` once the handshake completed, and `tlsClientError` if it fails.
fn on_connection(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let server = crate::support::this_object(scope, &args)?;
    let raw = Object::from_jsval_throwing(scope, args.get(0), ())?;
    let context = context_of(scope, server.get_property(scope, c"_sharedCreds")?)
        .map_err(|thrown| thrown.throw(scope))?;
    let options = Object::new_plain(scope)?;
    options.set_property(scope, c"isServer", true)?;
    options.set_property(scope, c"server", server)?;
    for name in [
        c"requestCert",
        c"rejectUnauthorized",
        c"ALPNProtocols",
        c"ALPNCallback",
        c"pauseOnConnect",
    ] {
        options.set_property(scope, name, server.get_property(scope, name)?)?;
    }
    let (sni_callback, has_contexts, timeout) = {
        let state = server_class::state_of(scope, server)?;
        let data = state.data();
        (
            data.sni_callback.get(scope),
            !data.contexts.is_empty(),
            data.handshake_timeout,
        )
    };
    let sni_callback = match sni_callback {
        Some(callback) => Some(callback),
        None if has_contexts => {
            let callback =
                Function::new_callback(scope, c"SNICallback", 2, default_sni_callback, server)?;
            Some(*callback)
        }
        None => None,
    };
    options.set_property(scope, c"handshakeTimeout", timeout)?;
    let socket = tls_socket_class::new_instance(scope)?;
    let socket_options = SocketOptions {
        context: Some(context),
        is_server: true,
        reject_unauthorized: crate::support::truthy(scope, server, c"rejectUnauthorized")?,
        request_cert: crate::support::truthy(scope, server, c"requestCert")?,
        sni_callback,
        ..SocketOptions::default()
    };
    init_socket(scope, socket, Some(raw), options, socket_options)
        .map_err(|thrown| thrown.throw(scope))?;
    let listeners: [(&'static std::ffi::CStr, js::function::Callback); 4] = [
        (c"secure", on_socket_secure),
        (c"close", on_socket_close),
        (c"_tlsError", on_socket_error),
        (c"error", on_socket_error),
    ];
    for (event, body) in listeners {
        let listener = Function::new_callback(scope, c"", 1, body, server)?;
        crate::events::listen(scope, socket, c"on", event, *listener)?;
    }
    let keylog = js::class::get_or_init_atom(scope, c"keylog")?;
    if crate::events::listener_count(scope, server, keylog)? > 0.0 {
        let listener = Function::new_callback(scope, c"", 1, on_socket_keylog, server)?;
        crate::events::listen(scope, socket, c"on", c"keylog", *listener)?;
    }
    Ok(js::value::undefined())
}

/// The `keylog` listener of an accepted socket, whose payload is the server.
fn on_socket_keylog(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let server = js::function::cast_payload::<js::Object>(scope, payload);
    let socket = scope.root_value(args.this());
    crate::events::emit(scope, server, c"keylog", &[args.get(0), socket])?;
    Ok(js::value::undefined())
}

/// The `secure` listener of an accepted socket, whose payload is the server: check the client's
/// certificate if the server asked for one, and emit `secureConnection`.
fn on_socket_secure(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let server = js::function::cast_payload::<js::Object>(scope, payload);
    let socket = crate::support::this_object(scope, &args)?;
    if crate::support::truthy(scope, server, c"requestCert")? {
        match peer_error(scope, socket)? {
            Some(error) => {
                socket.set_property(scope, c"authorizationError", error.code)?;
                if crate::support::truthy(scope, server, c"rejectUnauthorized")? {
                    let none = js::function::EmptyArgs;
                    Function::call_by_name(scope, socket.handle(), c"destroy", none)?;
                }
            }
            None => socket.set_property(scope, c"authorized", true)?,
        }
    }
    if js::conversion::to_boolean(socket.get_property(scope, c"destroyed")?) {
        return Ok(js::value::undefined());
    }
    accept_peer(scope, socket)?;
    if tls_socket_class::release_control_impl(scope, socket)? {
        socket.set_property(scope, c"secureConnecting", false)?;
        let args = [socket.to_jsval_throwing(scope)?];
        crate::events::emit(scope, server, c"secureConnection", &args)?;
    }
    Ok(js::value::undefined())
}

/// Emit `tlsClientError` on `server` with `error` and `socket`, unless the server got the socket or
/// emitted the event for it already.
fn emit_client_error(
    scope: &Scope<'_>,
    server: Object<'_>,
    socket: Object<'_>,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let report = {
        let state = tls_socket_class::state_of(scope, socket)?;
        let mut data = state.data_mut();
        !data.is_released() && data.report_error_once()
    };
    if report {
        let args = [error, socket.to_jsval_throwing(scope)?];
        crate::events::emit(scope, server, c"tlsClientError", &args)?;
    }
    Ok(())
}

/// The `_tlsError` and `error` listener of an accepted socket, whose payload is the server.
fn on_socket_error(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let server = js::function::cast_payload::<js::Object>(scope, payload);
    let socket = crate::support::this_object(scope, &args)?;
    emit_client_error(scope, server, socket, args.get(0))?;
    Ok(js::value::undefined())
}

/// The `close` listener of an accepted socket, whose payload is the server: a socket that closed
/// without an error before its handshake completed is reported as reset.
fn on_socket_close(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if js::conversion::to_boolean(args.get(0)) {
        return Ok(js::value::undefined());
    }
    let server = js::function::cast_payload::<js::Object>(scope, payload);
    let socket = crate::support::this_object(scope, &args)?;
    let reset = NodeError::new(ErrorKind::Error, "ECONNRESET", "socket hang up");
    emit_client_error(scope, server, socket, reset.to_value(scope)?)?;
    Ok(js::value::undefined())
}

/// The function `Server.prototype[Symbol.for('nodejs.rejection')]`, whose `this` is the server and
/// whose arguments are the rejection reason of a listener, the event and its first argument: destroy
/// the socket of a `secureConnection` or `connection` event, and emit `error` for another event.
fn capture_rejection(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let (error, event) = (args.get(0), args.get(1));
    if crate::support::is_str(scope, event, c"secureConnection")?
        || crate::support::is_str(scope, event, c"connection")?
    {
        let socket = Object::from_jsval_throwing(scope, args.get(2), ())?;
        Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
    } else {
        let server = crate::support::this_object(scope, &args)?;
        crate::events::emit(scope, server, c"error", &[error])?;
    }
    Ok(js::value::undefined())
}

#[core_runtime::jsfunction_class(
    name = "Server",
    extends = "crate::net::server::server_class",
    state = "TlsServerState",
    invalid_this = "crate::errors::invalid_this",
    self_construct
)]
pub mod server_class {
    use super::*;

    /// <https://nodejs.org/api/tls.html#class-tlsserver>: a server whose `secureConnection` events
    /// go to `listener`. `pskCallback` isn't supported, and throws. `sessionTimeout`, `ticketKeys`
    /// and `enableTrace` have no effect, and the events `newSession`, `resumeSession` and
    /// `OCSPRequest` aren't emitted.
    #[constructor(length = 2)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
        listener: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let (options, listener) = match options {
            Some(options) if js::function::is_callable(options) => (None, Some(options)),
            Some(options) if options.is_null_or_undefined() => (None, listener),
            Some(options) => (
                Some(crate::errors::validate_object(scope, options, "options")?),
                listener,
            ),
            None => (None, listener),
        };
        let options = match options {
            Some(options) => options,
            None => Object::new_plain(scope)?,
        };
        let request_cert = crate::support::is_true(options.get_property(scope, c"requestCert")?);
        this.set_property(scope, c"requestCert", request_cert)?;
        let reject = options.get_property(scope, c"rejectUnauthorized")?;
        let reject = !crate::support::is_false(reject);
        this.set_property(scope, c"rejectUnauthorized", reject)?;
        let alpn_callback = options.get_property(scope, c"ALPNCallback")?;
        this.set_property(scope, c"ALPNCallback", alpn_callback)?;
        let protocols = options.get_property(scope, c"ALPNProtocols")?;
        if js::conversion::to_boolean(protocols) {
            if js::conversion::to_boolean(alpn_callback) {
                return Err(NodeError::new(
                    ErrorKind::TypeError,
                    "ERR_TLS_ALPN_CALLBACK_WITH_PROTOCOLS",
                    "The ALPNCallback and ALPNProtocols TLS options are mutually exclusive",
                )
                .into());
            }
            if let Some(protocols) = super::super::connect::alpn_protocols(scope, protocols)? {
                super::super::connect::set_alpn_buffer(scope, this, &protocols)?;
            }
        }
        if crate::support::truthy(scope, options, c"pskCallback")? {
            return Err(super::super::context::unsupported_option("pskCallback").into());
        }
        let options_value = options.to_jsval_throwing(scope)?;
        set_secure_context(scope, this, options_value)?;
        let timeout = options.get_property(scope, c"handshakeTimeout")?;
        let timeout = if js::conversion::to_boolean(timeout) {
            let name = "options.handshakeTimeout";
            crate::errors::validate_number(scope, timeout, name, f64::NEG_INFINITY)?
        } else {
            120_000.0
        };
        let sni_callback = options.get_property(scope, c"SNICallback")?;
        let sni_callback = if js::conversion::to_boolean(sni_callback) {
            Some(validate_function(
                scope,
                sni_callback,
                "options.SNICallback",
            )?)
        } else {
            None
        };
        crate::net::server::server_class::init(scope, this, Some(options_value), None)?;
        let on_connection = crate::support::shared_named_function(
            scope,
            super::on_connection,
            c"tlsConnectionListener",
            1,
        )?;
        crate::events::listen(scope, this, c"on", c"connection", on_connection)?;
        {
            let state = state_of(scope, this)?;
            let mut data = state.data_mut();
            data.handshake_timeout = timeout;
            data.sni_callback = sni_callback.map(Heap::from);
        }
        if let Some(listener) = listener.filter(|listener| js::conversion::to_boolean(*listener)) {
            let listener = Object::from_jsval_throwing(scope, listener, ())?;
            crate::events::listen(scope, this, c"on", c"secureConnection", listener)?;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/tls.html#serversetsecurecontextoptions>
    pub fn set_secure_context(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let options = crate::errors::validate_object(scope, options, "options")?;
        let context_options = Object::new_plain(scope)?;
        for name in super::CONTEXT_OPTIONS {
            let value = options.get_property(scope, name)?;
            let value = if js::conversion::to_boolean(value) {
                value
            } else {
                HandleValue::undefined()
            };
            this.set_property(scope, name, value)?;
            context_options.set_property(scope, name, value)?;
        }
        for name in super::OTHER_CONTEXT_OPTIONS {
            context_options.set_property(scope, name, options.get_property(scope, name)?)?;
        }
        let context_options = context_options.to_jsval_throwing(scope)?;
        let context = create_secure_context(scope, Some(context_options))?;
        this.set_property(scope, c"_sharedCreds", context)?;
        Ok(())
    }

    /// <https://nodejs.org/api/tls.html#serveraddcontexthostname-context>
    pub fn add_context(
        scope: &Scope<'_>,
        this: Object<'_>,
        servername: HandleValue<'_>,
        context: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        if !js::conversion::to_boolean(servername) {
            return Err(NodeError::new(
                ErrorKind::Error,
                "ERR_TLS_REQUIRED_SERVER_NAME",
                "\"servername\" is required parameter for Server.addContext",
            )
            .into());
        }
        let pattern = String::from_jsval_throwing(scope, servername, ())?.to_ascii_lowercase();
        let context = match context_of(scope, context) {
            Ok(_) => Object::from_jsval_throwing(scope, context, ())?,
            Err(_) => create_secure_context(scope, Some(context))?,
        };
        let state = state_of(scope, this)?;
        state.data_mut().contexts.push(ServerNameContext {
            pattern,
            context: Heap::from(context),
        });
        Ok(())
    }

    /// <https://nodejs.org/api/tls.html#servergetticketkeys>: throws
    /// `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`, since sessions are resumed without ticket keys.
    pub fn get_ticket_keys() -> Result<(), Thrown> {
        Err(super::super::context::unsupported_option("ticketKeys").into())
    }

    /// <https://nodejs.org/api/tls.html#serversetticketkeyskeys>: throws
    /// `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`, since sessions are resumed without ticket keys.
    pub fn set_ticket_keys(_keys: HandleValue<'_>) -> Result<(), Thrown> {
        Err(super::super::context::unsupported_option("ticketKeys").into())
    }

    /// Define `Symbol.for('nodejs.rejection')`.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        let symbol = crate::events::REJECTION.value(scope)?;
        crate::stream::define_symbol_method(scope, proto, symbol, c"", super::capture_rejection)
    }
}
