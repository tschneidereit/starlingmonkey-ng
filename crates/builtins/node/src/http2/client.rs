// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `http2.connect`, ported from Node.js's `lib/internal/http2/core.js`.

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::headers::object_or_undefined;
use super::server::{initialize_tls_options, strict_single_values};
use super::{session, settings};
use crate::errors::{js_string, validate_number, ErrorKind, NodeError, Thrown};

/// Call the function `connect` of the module `module`, which code can have replaced.
fn call_connect<'s>(
    scope: &'s Scope<'_>,
    module: &'static str,
    args: &[HandleValue<'_>],
) -> Result<Object<'s>, ExnThrown> {
    let module = crate::internal_modules::module_default(scope, module)?;
    let args: Vec<HandleValue<'_>> = args.iter().map(|arg| scope.root_value(arg.get())).collect();
    let socket = Function::call_by_name(scope, module.handle(), c"connect", &args)?;
    Object::from_jsval_throwing(scope, socket, ())
}

/// `http2.connect(authority, options, listener)`.
pub(super) fn connect<'s>(
    scope: &'s Scope<'_>,
    authority: HandleValue<'_>,
    options: HandleValue<'_>,
    listener: HandleValue<'_>,
) -> Result<Object<'s>, Thrown> {
    let undefined = HandleValue::undefined();
    let (options, listener) = if js::function::is_callable(options) {
        (undefined, scope.root_value(options.get()))
    } else {
        (
            scope.root_value(options.get()),
            scope.root_value(listener.get()),
        )
    };
    let given = object_or_undefined(scope, options, "options", "of type object")?;
    let options = Object::new_plain(scope)?;
    if let Some(given) = given {
        options.assign(scope, given)?;
    }
    let max_origins = options.get_property(scope, c"maxOriginSetSize")?;
    let max_origins = if max_origins.is_null_or_undefined() {
        128.0
    } else {
        validate_number(scope, max_origins, "options.maxOriginSetSize", 0.0)?
    };
    settings::validate_remote_custom_settings(scope, options)?;
    strict_single_values(scope, options)?;
    let authority = if authority.is_string() {
        let class = js::class::class_constructor::<web_url::url::URLImpl>(scope)?;
        Function::construct(scope, class, &[scope.root_value(authority.get())])?
    } else {
        let expected = "of type string or an instance of Object or URL";
        match object_or_undefined(scope, authority, "authority", expected)? {
            Some(authority) => authority,
            None => {
                let message = "Cannot read properties of undefined (reading 'protocol')";
                return Err(js::error::TypeError(message.into()).throw(scope).into());
            }
        }
    };
    let own_protocol = authority.get_property(scope, c"protocol")?;
    let mut protocol = own_protocol;
    if !js::conversion::to_boolean(protocol) {
        protocol = options.get_property(scope, c"protocol")?;
    }
    let protocol = if js::conversion::to_boolean(protocol) {
        js_string(scope, protocol)?
    } else {
        "https:".to_string()
    };
    let port = authority.get_property(scope, c"port")?;
    let port = if crate::support::is_str(scope, port, c"")? {
        if crate::support::is_str(scope, own_protocol, c"http:")? {
            "80".to_string()
        } else {
            "443".to_string()
        }
    } else {
        js_string(scope, port)?
    };
    let host_name = authority.get_property(scope, c"hostname")?;
    let own_host = authority.get_property(scope, c"host")?;
    let host = if js::conversion::to_boolean(host_name) {
        let host = js_string(scope, host_name)?;
        match host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
        {
            Some(address) => address.to_string(),
            None => host,
        }
    } else if js::conversion::to_boolean(own_host) {
        js_string(scope, own_host)?
    } else {
        "localhost".to_string()
    };
    let create = options.get_property(scope, c"createConnection")?;
    let socket = if js::function::is_callable(create) {
        let args = [authority, options];
        let options_object = options.handle();
        let socket = Function::call_by_name(scope, options_object, c"createConnection", &args)?;
        Object::from_jsval_throwing(scope, socket, ())?
    } else {
        match protocol.as_str() {
            "http:" => {
                let target = Object::new_plain(scope)?;
                target.set_property(scope, c"port", port.as_str())?;
                target.set_property(scope, c"host", host.as_str())?;
                target.assign(scope, options)?;
                call_connect(scope, "node:net", &[target.to_jsval_throwing(scope)?])?
            }
            "https:" => {
                let name = (!crate::net::is_ip(&host)).then_some(host.as_str());
                let given = options.to_jsval_throwing(scope)?;
                let tls_options = initialize_tls_options(scope, given, name)?;
                let args = [
                    port.as_str().to_jsval_throwing(scope)?,
                    host.as_str().to_jsval_throwing(scope)?,
                    tls_options.to_jsval_throwing(scope)?,
                ];
                call_connect(scope, "node:tls", &args)?
            }
            _ => {
                return Err(NodeError::new(
                    ErrorKind::Error,
                    "ERR_HTTP2_UNSUPPORTED_PROTOCOL",
                    format!("protocol \"{protocol}\" is unsupported."),
                )
                .into());
            }
        }
    };
    let session = session::create(scope, options, socket, true, None)?;
    let server_name = options.get_property(scope, c"servername")?;
    let name = if js::conversion::to_boolean(server_name) {
        js_string(scope, server_name)?
    } else {
        host
    };
    session::set_origin(
        scope,
        session,
        format!("{name}:{port}"),
        protocol,
        max_origins,
    )?;
    if js::function::is_callable(listener) {
        let listener = Object::from_value(scope, listener)?;
        crate::events::listen(scope, session, c"once", c"connect", listener)?;
    }
    Ok(session)
}

/// The function `connect[util.promisify.custom]`: a promise of the session once it connected.
pub(super) fn connect_promisified(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let promise = js::Promise::new_pending(scope)?;
    let undefined = HandleValue::undefined();
    let session = match connect(scope, args.get(0), args.get(1), undefined) {
        Ok(session) => session,
        Err(thrown) => {
            thrown.throw(scope);
            let error = js::exception::take_pending(scope).ok_or(ExnThrown)?;
            promise.reject(scope, error)?;
            return promise.to_jsval_raw_throwing(scope);
        }
    };
    let on_error = Function::new_callback(scope, c"", 1, connect_failed, promise)?;
    let payload = [
        promise.to_jsval_throwing(scope)?,
        on_error.to_jsval_throwing(scope)?,
    ];
    let payload = js::Array::with_contents(scope, &payload)?;
    let on_connect = Function::new_callback(scope, c"", 0, connected, *payload)?;
    crate::events::listen(scope, session, c"once", c"connect", *on_connect)?;
    crate::events::listen(scope, session, c"once", c"error", *on_error)?;
    promise.to_jsval_raw_throwing(scope)
}

/// The `error` listener of a session of [`connect_promisified`], whose payload is the promise.
fn connect_failed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let promise = js::function::cast_payload::<js::Promise>(scope, payload);
    promise.reject(scope, args.get(0))?;
    Ok(js::value::undefined())
}

/// The `connect` listener of a session of [`connect_promisified`], whose payload is an array of the
/// promise and the `error` listener.
fn connected(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = crate::support::this_object(scope, &args)?;
    let payload = js::function::cast_payload::<js::Object>(scope, payload);
    let on_error = Object::from_jsval_throwing(scope, payload.get_element(scope, 1)?, ())?;
    crate::events::listen(scope, session, c"removeListener", c"error", on_error)?;
    let promise = Object::from_jsval_throwing(scope, payload.get_element(scope, 0)?, ())?;
    let promise = promise.cast::<js::Promise>().map_err(|_| ExnThrown)?;
    promise.resolve(scope, session.to_jsval_throwing(scope)?)?;
    Ok(js::value::undefined())
}
