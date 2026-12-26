// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The proxies that `http2session.socket`, and `socket` of the compatibility API's requests and
//! responses, return. They forward to the socket of the session, and don't let code read from it or
//! write to it.

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::{Callback, CallbackArgs};
use js::gc::handle::OptionHeapExt;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::errors;
use super::session;
use super::stream;

/// A `Proxy` of `target` with the traps `traps`, which are shared by all proxies with them.
fn proxy<'s>(
    scope: &'s Scope<'_>,
    target: Object<'s>,
    traps: &[(&'static std::ffi::CStr, Callback, u32)],
) -> Result<Object<'s>, ExnThrown> {
    let handler = Object::new_with_null_prototype(scope)?;
    for &(name, trap, nargs) in traps {
        let trap = crate::support::shared_named_function(scope, trap, name, nargs)?;
        handler.set_property(scope, name, trap)?;
    }
    let class = crate::support::class_object(scope, js::class_spec::JSProtoKey::JSProto_Proxy)?;
    let args = [
        target.to_jsval_throwing(scope)?,
        handler.to_jsval_throwing(scope)?,
    ];
    Function::construct(scope, class, &args)
}

/// The value of `session.socket`.
pub(super) fn session_socket<'s>(
    scope: &'s Scope<'_>,
    session: Object<'s>,
) -> Result<Object<'s>, ExnThrown> {
    let traps: [(&'static std::ffi::CStr, Callback, u32); 3] = [
        (c"get", session_get, 2),
        (c"getPrototypeOf", session_prototype, 1),
        (c"set", session_set, 3),
    ];
    proxy(scope, session, &traps)
}

/// The value of `request.socket` and `response.socket` for the stream `stream`.
pub(super) fn stream_socket<'s>(
    scope: &'s Scope<'_>,
    stream: Object<'s>,
) -> Result<Object<'s>, ExnThrown> {
    let traps: [(&'static std::ffi::CStr, Callback, u32); 4] = [
        (c"has", stream_has, 2),
        (c"get", stream_get, 2),
        (c"getPrototypeOf", stream_prototype, 1),
        (c"set", stream_set, 3),
    ];
    proxy(scope, stream, &traps)
}

/// The property `key` of `object`. A function is bound to `object`.
fn bound_property(
    scope: &Scope<'_>,
    object: Object<'_>,
    key: HandleValue<'_>,
) -> Result<Value, ExnThrown> {
    let id = scope.root_id(js::id::value_to_id(scope, key)?);
    let value = object.get_property_by_id(scope, id)?;
    if !js::function::is_callable(value) {
        return Ok(value.get());
    }
    let function = Object::from_jsval_throwing(scope, value, ())?;
    let bound = Function::call_by_name(scope, function.handle(), c"bind", &[object])?;
    Ok(bound.get())
}

fn set(
    scope: &Scope<'_>,
    object: Object<'_>,
    key: HandleValue<'_>,
    value: HandleValue<'_>,
) -> Result<Value, ExnThrown> {
    let id = scope.root_id(js::id::value_to_id(scope, key)?);
    object.set_property_by_id(scope, id, value)?;
    Ok(js::value::from_bool(true))
}

fn prototype(scope: &Scope<'_>, object: Object<'_>) -> Result<Value, ExnThrown> {
    match object.get_prototype(scope)? {
        Some(prototype) => prototype.to_jsval_raw_throwing(scope),
        None => Ok(js::value::null()),
    }
}

/// The target of a proxy, the first argument of its traps.
fn target<'s>(scope: &'s Scope<'_>, args: &CallbackArgs<'_>) -> Result<Object<'s>, ExnThrown> {
    Object::from_jsval_throwing(scope, args.get(0), ())
}

/// The socket of `session`, or `ERR_HTTP2_SOCKET_UNBOUND` once the session was detached from it.
fn socket_of<'s>(scope: &'s Scope<'_>, session: Object<'_>) -> Result<Object<'s>, ExnThrown> {
    let socket = session::state_of(scope, session)?.data().socket.get(scope);
    socket.ok_or_else(|| errors::socket_unbound().throw(scope))
}

/// Where a property of a proxy is read and written.
enum Place {
    /// On the target of the proxy.
    Target,
    /// On the socket.
    Socket,
    /// Nowhere: using it would interfere with the session.
    Forbidden,
}

/// Where a property of `session.socket` is.
fn session_place(scope: &Scope<'_>, key: HandleValue<'_>) -> Place {
    match crate::support::rust_string(scope, key).as_deref() {
        Some("setTimeout" | "ref" | "unref" | "destroy") => Place::Target,
        Some(
            "emit" | "end" | "pause" | "read" | "resume" | "write" | "setEncoding" | "setKeepAlive"
            | "setNoDelay",
        ) => Place::Forbidden,
        _ => Place::Socket,
    }
}

fn session_get(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = target(scope, &args)?;
    let object = match session_place(scope, args.get(1)) {
        Place::Target => session,
        Place::Socket => socket_of(scope, session)?,
        Place::Forbidden => return Err(errors::no_socket_manipulation().throw(scope)),
    };
    bound_property(scope, object, args.get(1))
}

fn session_set(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = target(scope, &args)?;
    let object = match session_place(scope, args.get(1)) {
        Place::Target => session,
        Place::Socket => socket_of(scope, session)?,
        Place::Forbidden => return Err(errors::no_socket_manipulation().throw(scope)),
    };
    set(scope, object, args.get(1), args.get(2))
}

fn session_prototype(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = target(scope, &args)?;
    prototype(scope, socket_of(scope, session)?)
}

/// The socket of the session of `stream`, or `stream` once it was destroyed.
fn stream_target<'s>(scope: &'s Scope<'_>, stream: Object<'s>) -> Result<Object<'s>, ExnThrown> {
    match session_of(scope, stream)? {
        Some(session) => socket_of(scope, session),
        None => Ok(stream),
    }
}

fn session_of<'s>(
    scope: &'s Scope<'_>,
    stream: Object<'_>,
) -> Result<Option<Object<'s>>, ExnThrown> {
    Ok(stream::state_of(scope, stream)?.data().session.get(scope))
}

fn stream_has(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = target(scope, &args)?;
    let socket = stream_target(scope, stream)?;
    let id = scope.root_id(js::id::value_to_id(scope, args.get(1))?);
    let has = stream.has_property_by_id(scope, id)? || socket.has_property_by_id(scope, id)?;
    Ok(js::value::from_bool(has))
}

fn stream_get(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = target(scope, &args)?;
    let key = args.get(1);
    let object = match crate::support::rust_string(scope, key).as_deref() {
        Some("on" | "once" | "end" | "emit" | "destroy" | "writable" | "destroyed") => stream,
        Some("readable") => {
            let state = stream::state_of(scope, stream)?;
            if stream::is_destroyed(scope, &state) {
                return Ok(js::value::from_bool(false));
            }
            let request = state.data().request.get(scope);
            request.unwrap_or(stream)
        }
        Some("setTimeout") => session_of(scope, stream)?.unwrap_or(stream),
        Some("write" | "read" | "pause" | "resume") => {
            return Err(errors::no_socket_manipulation().throw(scope));
        }
        _ => stream_target(scope, stream)?,
    };
    bound_property(scope, object, key)
}

fn stream_set(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = target(scope, &args)?;
    let key = args.get(1);
    let object = match crate::support::rust_string(scope, key).as_deref() {
        Some(
            "writable" | "readable" | "destroyed" | "on" | "once" | "end" | "emit" | "destroy",
        ) => stream,
        Some("setTimeout") => session_of(scope, stream)?.unwrap_or(stream),
        Some("write" | "read" | "pause" | "resume") => {
            return Err(errors::no_socket_manipulation().throw(scope));
        }
        _ => stream_target(scope, stream)?,
    };
    set(scope, object, key, args.get(2))
}

fn stream_prototype(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = target(scope, &args)?;
    prototype(scope, stream_target(scope, stream)?)
}
