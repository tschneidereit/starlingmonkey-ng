// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! A `net.Socket` whose connection is a JavaScript stream, as Node.js's `JSStreamSocket` is.

use js::conversion::{FromJSVal, ToJSVal};
use js::error::ExnThrown;
use js::function::CallbackArgs;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::socket::{attach_stream, consumer, socket_class, stream_pipe, SocketState};
use crate::errors::{ErrorKind, NodeError, Thrown};
use crate::support::truthy;

/// The key of the realm's `WeakMap` from streams to the sockets over them.
struct Sockets;

/// Register `JSStreamSocket`, and create the record of the sockets over streams.
pub(super) fn register(scope: &Scope<'_>) -> Result<(), ExnThrown> {
    js::class::register_realm_object::<Sockets>(scope, *js::WeakMap::new(scope)?);
    js_stream_socket_class::register(scope)?;
    Ok(())
}

fn sockets<'s>(scope: &'s Scope<'_>) -> Option<js::WeakMap<'s>> {
    js::class::realm_object::<Sockets>(scope)?
        .cast::<js::WeakMap>()
        .ok()
}

/// The last socket that [`socket_over`] created over `stream`.
pub(crate) fn existing_socket<'s>(
    scope: &'s Scope<'_>,
    stream: Object<'s>,
) -> Result<Option<Object<'s>>, ExnThrown> {
    let Some(sockets) = sockets(scope) else {
        return Ok(None);
    };
    let socket = sockets.lookup(scope, stream.to_jsval_throwing(scope)?)?;
    Ok(Object::from_value(scope, socket).ok())
}

/// A new `JSStreamSocket` over `stream`, a duplex stream of bytes.
pub(crate) fn socket_over<'s>(
    scope: &'s Scope<'_>,
    stream: Object<'_>,
) -> Result<Object<'s>, Thrown> {
    let socket = js_stream_socket_class::new_instance(scope)?;
    init(scope, socket, stream)?;
    Ok(socket)
}

#[core_runtime::jsfunction_class(
    name = "JSStreamSocket",
    extends = "super::super::socket::socket_class",
    state = "SocketState",
    invalid_this = "crate::errors::invalid_this",
    class_syntax
)]
pub mod js_stream_socket_class {
    use super::*;

    /// Node.js's internal `JSStreamSocket(stream)`: a socket that reads from and writes to `stream`.
    #[constructor(length = 1)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        stream: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::init(scope, this, Object::from_jsval_throwing(scope, stream, ())?)
    }

    /// Define `JSStreamSocket.StreamWrap`, the class itself.
    #[setup]
    pub fn setup(scope: &Scope<'_>, ctor: Object<'_>, _proto: Object<'_>) -> Result<(), ExnThrown> {
        ctor.define_property(scope, c"StreamWrap", ctor, 0)
    }
}

/// Make `stream` the connection of the new socket `socket`. The socket has the stream as `stream`,
/// emits its errors, closes with it and destroys it.
fn init(scope: &Scope<'_>, socket: Object<'_>, stream: Object<'_>) -> Result<(), Thrown> {
    socket_class::init(scope, socket, None)?;
    attach_stream(scope, socket, stream)?;
    if let Some(sockets) = sockets(scope) {
        sockets.insert(
            scope,
            stream.to_jsval_throwing(scope)?,
            socket.to_jsval_throwing(scope)?,
        )?;
    }
    socket.set_property(scope, c"stream", stream)?;
    let on_error = Function::new_callback(scope, c"", 1, stream_failed, socket)?;
    let on_data = Function::new_callback(scope, c"ondata", 1, stream_read, socket)?;
    let on_end = Function::new_callback(scope, c"", 0, stream_ended, socket)?;
    let on_close = Function::new_callback(scope, c"", 0, stream_closed, socket)?;
    let listeners = [(c"error", *on_error), (c"data", *on_data)];
    crate::events::listen_all(scope, stream, &listeners)?;
    crate::events::listen(scope, stream, c"once", c"end", *on_end)?;
    crate::events::listen(scope, stream, c"once", c"close", *on_close)?;
    let on_socket_close = Function::new_callback(scope, c"", 0, socket_closed, stream)?;
    crate::events::listen(scope, socket, c"once", c"close", *on_socket_close)?;
    let zero = scope.root_value(js::value::from_i32(0));
    Function::call_by_name(scope, socket.handle(), c"read", &[zero])?;
    Ok(())
}

/// Whether the connection of `socket` is a stream.
pub(crate) fn is_over_stream(scope: &Scope<'_>, socket: Object<'_>) -> Result<bool, ExnThrown> {
    Ok(stream_pipe(scope, socket)?.is_some())
}

/// Write `bytes` to the stream that is the connection of `socket`, and call `callback` in an
/// immediate after that. Returns `false` if the connection isn't a stream.
pub(crate) fn write(
    scope: &Scope<'_>,
    socket: Object<'_>,
    bytes: &mut Vec<u8>,
    callback: Object<'_>,
) -> Result<bool, ExnThrown> {
    let Some(pipe) = stream_pipe(scope, socket)? else {
        return Ok(false);
    };
    let stream = pipe.stream(scope);
    let written = Function::new_callback(scope, c"done", 1, stream_written, callback)?;
    let args = [
        crate::buffer::buffer_from_vec(scope, std::mem::take(bytes))?.to_jsval_throwing(scope)?,
        written.to_jsval_throwing(scope)?,
    ];
    Function::call_by_name(scope, stream.handle(), c"write", &args)?;
    Ok(true)
}

/// The callback of a write to a stream, whose payload is the function to call.
fn stream_written(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    crate::timers::create_immediate(scope, payload, &[])?;
    Ok(js::value::undefined())
}

/// The `error` listener of the stream, whose payload is the socket.
fn stream_failed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    crate::events::emit(scope, socket, c"error", &[args.get(0)])?;
    Ok(js::value::undefined())
}

/// The `data` listener of the stream, whose payload is the socket. A stream that reads strings or
/// objects fails the socket.
fn stream_read(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    let stream = crate::support::this_object(scope, &args)?;
    let pause =
        || Function::call_by_name(scope, stream.handle(), c"pause", js::function::EmptyArgs);
    let view = js::ArrayBufferView::from_value(scope, args.get(0));
    let object_mode = truthy(scope, stream, c"readableObjectMode")?;
    let Some(view) = view.filter(|_| !object_mode) else {
        pause()?;
        let error = NodeError::new(
            ErrorKind::Error,
            "ERR_STREAM_WRAP",
            "Stream has StringDecoder set or is in objectMode",
        )
        .to_value(scope)?;
        crate::events::emit(scope, socket, c"error", &[error])?;
        return Ok(js::value::undefined());
    };
    let bytes = view.copy_bytes(scope)?;
    if let Some(session) = consumer(scope, socket)? {
        if !crate::http2::received(scope, session, bytes, false)? {
            pause()?;
        }
        return Ok(js::value::undefined());
    }
    if let Some(pipe) = stream_pipe(scope, socket)? {
        if pipe.push(Some(bytes)) {
            pause()?;
        }
    }
    Ok(js::value::undefined())
}

/// The `end` listener of the stream, whose payload is the socket.
fn stream_ended(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    if let Some(pipe) = stream_pipe(scope, socket)? {
        pipe.push(None);
    }
    Ok(js::value::undefined())
}

/// The `close` listener of the stream, whose payload is the socket.
fn stream_closed(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    Function::call_by_name(scope, socket.handle(), c"destroy", js::function::EmptyArgs)?;
    Ok(js::value::undefined())
}

/// The `close` listener of the socket, whose payload is the stream.
fn socket_closed(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = js::function::cast_payload::<js::Object>(scope, payload);
    if crate::support::has_method(scope, stream, c"destroy")? {
        let args = [HandleValue::undefined().to_jsval_throwing(scope)?];
        Function::call_by_name(scope, stream.handle(), c"destroy", &args)?;
    }
    Ok(js::value::undefined())
}
