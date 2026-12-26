// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `tls.connect`, ported from Node.js's `lib/internal/tls/wrap.js`.

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};
use platform::tls::Resumable;

use super::socket::{init_socket, tls_socket_class, SocketOptions};
use crate::errors::{validate_function, ErrorKind, NodeError, Thrown};

/// The application protocols of the `ALPNProtocols` option `protocols`: an array of strings, or a
/// `Uint8Array` or another view in the format of the protocol, where the length of each protocol
/// precedes it. `None` for a value of another type.
pub(super) fn alpn_protocols(
    scope: &Scope<'_>,
    protocols: HandleValue<'_>,
) -> Result<Option<Vec<Vec<u8>>>, Thrown> {
    if let Some(list) = crate::support::array_elements(scope, protocols)? {
        let mut parsed = Vec::with_capacity(list.len());
        for (index, protocol) in list.into_iter().enumerate() {
            let bytes = match js::ArrayBufferView::from_value(scope, protocol) {
                Some(view) => view.copy_bytes(scope)?,
                None if protocol.is_string() => {
                    String::from_jsval_throwing(scope, protocol, ())?.into_bytes()
                }
                None => {
                    return Err(NodeError::invalid_arg_type(
                        scope,
                        "string",
                        "of type string or an instance of Buffer or ArrayBuffer",
                        protocol,
                    )
                    .into())
                }
            };
            if bytes.is_empty() {
                return Err(NodeError::invalid_arg_value(
                    scope,
                    &format!("protocols[{index}]"),
                    protocol,
                    "must be a non-empty string",
                )
                .into());
            }
            if bytes.len() > 255 {
                return Err(NodeError::new(
                    ErrorKind::RangeError,
                    "ERR_OUT_OF_RANGE",
                    format!(
                        "The byte length of the protocol at index {index} exceeds the maximum length. It must be <= 255. Received {}",
                        bytes.len()
                    ),
                )
                .into());
            }
            parsed.push(bytes);
        }
        return Ok(Some(parsed));
    }
    let Some(view) = js::ArrayBufferView::from_value(scope, protocols) else {
        return Ok(None);
    };
    let bytes = view.copy_bytes(scope)?;
    let invalid = |reason: &str| -> Thrown {
        NodeError::invalid_arg_value(scope, "ALPNProtocols", protocols, reason).into()
    };
    let mut parsed = Vec::new();
    let mut rest = &bytes[..];
    while let Some((&length, after)) = rest.split_first() {
        if length == 0 {
            return Err(invalid("must not contain zero-length protocol"));
        }
        let Some((protocol, after)) = after.split_at_checked(usize::from(length)) else {
            return Err(invalid("contains truncated protocol"));
        };
        parsed.push(protocol.to_vec());
        rest = after;
    }
    Ok(Some(parsed))
}

/// Set `target.ALPNProtocols` to a `Buffer` of `protocols` in the format of the protocol.
pub(super) fn set_alpn_buffer(
    scope: &Scope<'_>,
    target: Object<'_>,
    protocols: &[Vec<u8>],
) -> Result<(), ExnThrown> {
    let mut bytes = Vec::new();
    for protocol in protocols {
        bytes.push(protocol.len() as u8);
        bytes.extend_from_slice(protocol);
    }
    let buffer = crate::buffer::buffer_from_vec(scope, bytes)?;
    target.set_property(scope, c"ALPNProtocols", buffer)
}

/// The host whose identity the server with the options `options` is to have: its `servername`,
/// `host`, or the host its `socket` connected to, or `localhost`.
pub(super) fn server_identity(
    scope: &Scope<'_>,
    options: Option<Object<'_>>,
) -> Result<String, ExnThrown> {
    let Some(options) = options else {
        return Ok("localhost".to_string());
    };
    for name in [c"servername", c"host"] {
        let value = options.get_property(scope, name)?;
        if js::conversion::to_boolean(value) {
            return String::from_jsval_throwing(scope, value, ());
        }
    }
    if let Ok(socket) = Object::from_raw_value(scope, *options.get_property(scope, c"socket")?) {
        let host = socket.get_property(scope, c"_host")?;
        if js::conversion::to_boolean(host) {
            return String::from_jsval_throwing(scope, host, ());
        }
    }
    Ok("localhost".to_string())
}

/// The session that `session`, a value of a `session` event, names, if it was made for `host`. It is
/// removed, so it can be resumed once.
pub(super) fn saved_session(
    scope: &Scope<'_>,
    session: HandleValue<'_>,
    host: &str,
) -> Result<Option<Resumable>, ExnThrown> {
    let Some(view) = js::ArrayBufferView::from_value(scope, session) else {
        return Ok(None);
    };
    Ok(super::sessions::take(&view.copy_bytes(scope)?, host))
}

/// The options and the callback of the arguments `args` of `tls.connect`:
/// `([port][, host][, options][, callback])`.
fn normalize_args<'s>(
    scope: &'s Scope<'_>,
    args: &[HandleValue<'_>],
) -> Result<(Object<'s>, HandleValue<'s>), Thrown> {
    let list = js::Array::with_contents(scope, args)?;
    let normalized = crate::net::module::normalize_args(scope, (*list).to_jsval_throwing(scope)?)?;
    let options = Object::from_raw_value(scope, *normalized.get_element(scope, 0)?)?;
    let callback = normalized.get_element(scope, 1)?;
    let more = match args.get(1) {
        Some(second) if second.is_object() && !js::function::is_callable(*second) => Some(*second),
        _ => args.get(2).copied(),
    };
    if let Some(more) = more.and_then(|more| Object::from_raw_value(scope, *more).ok()) {
        options.assign(scope, more)?;
    }
    Ok((options, callback))
}

/// <https://nodejs.org/api/tls.html#tlsconnectoptions-callback>: the server's certificate chain is
/// verified during the handshake, and its names by the `checkServerIdentity` option afterwards. A
/// server that isn't accepted fails the connection unless `rejectUnauthorized` is `false`.
/// `pskCallback` isn't supported, and throws. `minDHSize` is checked and has no effect, as no cipher
/// suite uses Diffie-Hellman groups of variable size.
pub(crate) fn connect<'s>(
    scope: &'s Scope<'_>,
    args: &[HandleValue<'_>],
) -> Result<Object<'s>, Thrown> {
    let (given, callback) = normalize_args(scope, args)?;
    let options = Object::new_plain(scope)?;
    let reject = !super::allows_unauthorized(scope)?;
    options.set_property(scope, c"rejectUnauthorized", reject)?;
    let ciphers = super::current_export(scope, c"DEFAULT_CIPHERS")?;
    options.set_property(scope, c"ciphers", ciphers)?;
    let mut check = super::current_export(scope, c"checkServerIdentity")?;
    if check.is_undefined() {
        let check_function =
            crate::support::shared_named_function(scope, default_check, c"checkServerIdentity", 2)?;
        check = check_function.to_jsval_throwing(scope)?;
    }
    options.set_property(scope, c"checkServerIdentity", check)?;
    options.set_property(scope, c"minDHSize", 1024)?;
    options.assign(scope, given)?;

    let check = options.get_property(scope, c"checkServerIdentity")?;
    validate_function(scope, check, "options.checkServerIdentity")?;
    let min_dh_size = options.get_property(scope, c"minDHSize")?;
    crate::errors::validate_number(scope, min_dh_size, "options.minDHSize", 1.0)?;
    let context = options.get_property(scope, c"secureContext")?;
    let context = if js::conversion::to_boolean(context) {
        super::context::context_of(scope, context)?
    } else {
        super::context::context_for(scope, options)?
    };
    let reject = options.get_property(scope, c"rejectUnauthorized")?;
    let reject = !crate::support::is_false(reject);
    if crate::support::truthy(scope, options, c"pskCallback")? {
        return Err(super::context::unsupported_option("pskCallback").into());
    }
    let host = server_identity(scope, Some(options))?;
    let resume = saved_session(scope, options.get_property(scope, c"session")?, &host)?;

    let below = options.get_property(scope, c"socket")?;
    let below = if js::conversion::to_boolean(below) {
        Some(Object::from_jsval_throwing(scope, below, ())?)
    } else {
        None
    };
    let socket_options = Object::new_plain(scope)?;
    for name in [
        c"allowHalfOpen",
        c"ALPNProtocols",
        c"enableTrace",
        c"highWaterMark",
        c"onread",
        c"signal",
        c"blockList",
        c"requestOCSP",
    ] {
        socket_options.set_property(scope, name, options.get_property(scope, name)?)?;
    }
    socket_options.set_property(scope, c"isServer", false)?;
    socket_options.set_property(scope, c"requestCert", true)?;
    socket_options.set_property(scope, c"rejectUnauthorized", reject)?;
    let socket = tls_socket_class::new_instance(scope)?;
    let init = SocketOptions {
        context: Some(context),
        reject_unauthorized: reject,
        resume,
        ..SocketOptions::default()
    };
    init_socket(scope, socket, below, socket_options, init)?;
    options.set_property(scope, c"rejectUnauthorized", reject)?;
    tls_socket_class::state_of(scope, socket)?
        .data_mut()
        .connect_options = Some(Heap::from(options));

    if js::function::is_callable(callback) {
        let args = [
            js::class::get_or_init_atom(scope, c"secureConnect")?,
            callback,
        ];
        Function::call_by_name(scope, socket.handle(), c"once", &args)?;
    }
    if below.is_none() {
        let timeout = options.get_property(scope, c"timeout")?;
        if js::conversion::to_boolean(timeout) {
            Function::call_by_name(scope, socket.handle(), c"setTimeout", &[timeout])?;
        }
        let options = options.to_jsval_throwing(scope)?;
        Function::call_by_name(scope, socket.handle(), c"connect", &[options])?;
    }
    tls_socket_class::release_control_impl(scope, socket)?;
    let server_name = options.get_property(scope, c"servername")?;
    if js::conversion::to_boolean(server_name) {
        let name = crate::errors::validate_string(scope, server_name, "name")?;
        if crate::net::is_ipv4(&name) || crate::net::is_ipv6(&name) {
            crate::process::deprecate_once(
                scope,
                "Setting the TLS ServerName to an IP address is not permitted by RFC 6066. This will be ignored in a future version.",
                "DEP0123",
            )?;
        }
        tls_socket_class::set_servername(scope, socket, server_name)?;
    }
    let on_secure =
        crate::support::shared_named_function(scope, on_connect_secure, c"onConnectSecure", 0)?;
    crate::events::listen(scope, socket, c"on", c"secure", on_secure)?;
    let on_end = crate::support::shared_named_function(scope, on_connect_end, c"onConnectEnd", 0)?;
    crate::events::listen(scope, socket, c"prependListener", c"end", on_end)?;
    super::socket::start(scope, socket)?;
    Ok(socket)
}

/// `tls.checkServerIdentity`, for a connection made while `node:tls` isn't loaded.
fn default_check(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let result = super::identity::check_server_identity(scope, args.get(0), args.get(1))
        .map_err(|thrown| thrown.throw(scope))?;
    Ok(result.get())
}

/// The `end` listener of a socket of `tls.connect`, whose `this` is the socket, until the server is
/// accepted: destroy the socket with `ECONNRESET`.
fn on_connect_end(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = crate::support::this_object(scope, &args)?;
    if crate::support::truthy(scope, socket, c"_hadError")? {
        return Ok(js::value::undefined());
    }
    socket.set_property(scope, c"_hadError", true)?;
    let error = NodeError::new(
        ErrorKind::Error,
        "ECONNRESET",
        "Client network socket disconnected before secure TLS connection was established",
    )
    .to_value(scope)?;
    let object = Object::from_jsval_throwing(scope, error, ())?;
    let options = tls_socket_class::state_of(scope, socket)?
        .data()
        .connect_options
        .get(scope);
    if let Some(options) = options {
        for name in [c"path", c"host", c"port", c"localAddress"] {
            object.set_property(scope, name, options.get_property(scope, name)?)?;
        }
    }
    Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
    Ok(js::value::undefined())
}

/// Remove [`on_connect_end`] from `socket`, whose server was accepted.
pub(super) fn remove_end_listener(scope: &Scope<'_>, socket: Object<'_>) -> Result<(), ExnThrown> {
    let on_end = crate::support::shared_named_function(scope, on_connect_end, c"onConnectEnd", 0)?;
    crate::events::listen(scope, socket, c"removeListener", c"end", on_end)
}

/// The `secure` listener of a socket of `tls.connect`, whose `this` is the socket: check the names
/// of the server's certificate, and emit `secureConnect` if the server is accepted or
/// `rejectUnauthorized` is `false`, or destroy the socket with the error.
///
/// Node.js doesn't check the names if the server resumed a session. They are checked for every
/// connection here.
fn on_connect_secure(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = crate::support::this_object(scope, &args)?;
    let options = tls_socket_class::state_of(scope, socket)?
        .data()
        .connect_options
        .get(scope)
        .ok_or(ExnThrown)?;
    let mut error = match super::socket::peer_error(scope, socket)? {
        Some(error) => super::verify_error(scope, &error)?,
        None => HandleValue::undefined(),
    };
    if error.is_undefined() {
        let detailed = scope.root_value(js::value::from_bool(true));
        let certificate =
            Function::call_by_name(scope, socket.handle(), c"getPeerCertificate", &[detailed])?;
        let host = server_identity(scope, Some(options))?;
        let args = [host.as_str().to_jsval_throwing(scope)?, certificate];
        error = Function::call_by_name(scope, options.handle(), c"checkServerIdentity", &args)?;
    }
    if js::conversion::to_boolean(error) {
        socket.set_property(scope, c"authorized", false)?;
        let reason = match Object::from_value_coerce(scope, error) {
            Ok(object) => match object.get_property(scope, c"code")? {
                code if js::conversion::to_boolean(code) => code,
                _ => object.get_property(scope, c"message")?,
            },
            Err(_) => HandleValue::undefined(),
        };
        socket.set_property(scope, c"authorizationError", reason)?;
        let reject = options.get_property(scope, c"rejectUnauthorized")?;
        if !crate::support::is_false(reject) {
            Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
            return Ok(js::value::undefined());
        }
    } else {
        socket.set_property(scope, c"authorized", true)?;
    }
    socket.set_property(scope, c"secureConnecting", false)?;
    crate::events::emit(scope, socket, c"secureConnect", &[])?;
    super::socket::accept_peer(scope, socket)?;
    remove_end_listener(scope, socket)?;
    Ok(js::value::undefined())
}
