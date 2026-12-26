// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The socket of a served request, whose connection the host manages.
//!
//! It is an `EventEmitter` with the accessors and methods of a connected `net.Socket` over the
//! addresses the host provides. It passes what its response writes to the host (see
//! [`super::served`]), and has an idle timeout. The connection options have no effect.
//! `_httpMessage` is the response that writes to it.

use std::time::Duration;

use js::conversion::ToJSVal;
use js::error::ExnThrown;
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::served::Served;
use crate::errors::{ErrorKind, NodeError, Thrown};
use crate::support::now_ms;

/// The addresses and TLS use of a connection the host manages.
pub(crate) struct HostConnection {
    /// The peer's address and port, if known.
    pub remote: Option<std::net::SocketAddr>,
    /// The local port, if known.
    pub local_port: Option<u16>,
    /// Whether the connection uses TLS.
    pub encrypted: bool,
}

/// The socket of a connection the host manages.
#[core_runtime::jsclass(hidden, name = "Socket")]
pub struct HostSocket {
    #[no_trace]
    remote: Option<std::net::SocketAddr>,
    #[no_trace]
    local_port: Option<u16>,
    #[no_trace]
    encrypted: bool,
    #[no_trace]
    pub(super) destroyed: bool,
    /// Whether `close` was emitted.
    #[no_trace]
    pub(super) closed: bool,
    /// The error the socket was destroyed with.
    pub(super) errored: Option<Heap<Value>>,
    /// The value of `_httpMessage`: the response that writes to the socket.
    pub(super) owner: Option<Heap<js::object::Object>>,
    /// The number of `cork` calls not undone.
    #[no_trace]
    pub(super) corked: f64,
    #[no_trace]
    pub(super) high_water_mark: f64,
    /// The bytes written that the host didn't take yet.
    #[no_trace]
    pub(super) length: f64,
    /// Whether `drain` is emitted once the host took everything.
    #[no_trace]
    pub(super) need_drain: bool,
    #[no_trace]
    pub(super) bytes_written: f64,
    #[no_trace]
    pub(super) bytes_read: f64,
    /// The idle timeout in milliseconds, or 0 for none, and the `timeout` property.
    #[no_trace]
    timeout: Option<f64>,
    /// The ID of the pending idle timer.
    #[no_trace]
    timer: Option<u64>,
    /// When the socket was last active.
    #[no_trace]
    active_at: f64,
    /// Whether the socket has the own properties of an `EventEmitter`, which it gets when
    /// `_events` is first read or set.
    #[no_trace]
    emitter: bool,
    /// The state of the socket of a served request.
    pub(super) served: Option<Served>,
}

/// `value` as a JavaScript value, or `undefined` for `None`.
fn or_undefined<'r>(
    scope: &'r Scope<'_>,
    value: Option<impl for<'v> ToJSVal<'v>>,
) -> Result<HandleValue<'r>, ExnThrown> {
    match value {
        Some(value) => value.to_jsval_throwing(scope),
        None => Ok(HandleValue::undefined()),
    }
}

#[core_runtime::jsmethods]
impl HostSocket {
    #[getter]
    fn connecting(&self) -> bool {
        false
    }

    #[getter]
    fn pending(&self) -> bool {
        false
    }

    #[getter]
    fn destroyed(&self) -> bool {
        self.data().destroyed
    }

    #[getter]
    fn closed(&self) -> bool {
        self.data().closed
    }

    /// The error the socket was destroyed with, or `null`.
    #[getter]
    fn errored<'r>(&self, scope: &'r Scope<'_>) -> HandleValue<'r> {
        errored(scope, *self)
    }

    #[getter]
    fn readable(&self) -> bool {
        !self.data().destroyed
    }

    #[getter]
    fn writable(&self) -> bool {
        !self.data().destroyed
    }

    #[getter]
    fn ready_state(&self) -> &'static str {
        if self.data().destroyed {
            "closed"
        } else {
            "open"
        }
    }

    /// `true` if the connection uses TLS, and otherwise `undefined`, as for a `net.Socket`.
    #[getter]
    fn encrypted<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        or_undefined(scope, self.data().encrypted.then_some(true))
    }

    /// The server of a served request.
    #[getter]
    fn server<'r>(&self, scope: &'r Scope<'_>) -> HandleValue<'r> {
        let connection = connection_of(scope, *self);
        match connection {
            Some(connection) => {
                scope.root_value(super::connection::server_of(scope, connection).as_value())
            }
            None => HandleValue::undefined(),
        }
    }

    /// The message the socket belongs to, or `null`.
    #[getter(name = "_httpMessage")]
    fn http_message<'r>(&self, scope: &'r Scope<'_>) -> HandleValue<'r> {
        match self.data().owner.get(scope) {
            Some(owner) => scope.root_value(owner.as_value()),
            None => HandleValue::null(),
        }
    }

    #[setter(name = "_httpMessage")]
    fn set_http_message(&self, scope: &Scope<'_>, value: HandleValue<'_>) {
        let owner = Object::from_raw_value(scope, *value).ok();
        self.data_mut().owner = owner.map(Heap::from);
    }

    /// The peer's address, or `undefined` if the host doesn't provide it.
    #[getter]
    fn remote_address<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        let remote = self.data().remote;
        or_undefined(scope, remote.map(|addr| addr.ip().to_string()))
    }

    /// The peer's port, or `undefined` if the host doesn't provide it.
    #[getter]
    fn remote_port<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        let remote = self.data().remote;
        or_undefined(scope, remote.map(|addr| f64::from(addr.port())))
    }

    /// The peer's address family, `IPv4` or `IPv6`, or `undefined` if the host doesn't provide the
    /// peer's address.
    #[getter]
    fn remote_family<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        let remote = self.data().remote;
        or_undefined(scope, remote.map(|addr| crate::net::socket::family(&addr)))
    }

    /// The local address, which hosts don't provide: `undefined`.
    #[getter]
    fn local_address(&self) -> HandleValue<'static> {
        HandleValue::undefined()
    }

    /// The local port, or `undefined` if the host doesn't provide it.
    #[getter]
    fn local_port<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        let port = self.data().local_port;
        or_undefined(scope, port.map(f64::from))
    }

    /// The local address family, which hosts don't provide: `undefined`.
    #[getter]
    fn local_family(&self) -> HandleValue<'static> {
        HandleValue::undefined()
    }

    /// The bytes read of the request's body.
    #[getter]
    fn bytes_read(&self) -> f64 {
        self.data().bytes_read
    }

    /// The bytes written of the response's body.
    #[getter]
    fn bytes_written(&self) -> f64 {
        self.data().bytes_written
    }

    #[getter]
    fn writable_length(&self) -> f64 {
        self.data().length
    }

    #[getter]
    fn writable_high_water_mark(&self) -> f64 {
        self.data().high_water_mark
    }

    #[getter]
    fn readable_high_water_mark(&self) -> f64 {
        self.data().high_water_mark
    }

    #[getter]
    fn writable_corked(&self) -> f64 {
        self.data().corked
    }

    #[getter]
    fn writable_need_drain(&self) -> bool {
        let data = self.data();
        data.need_drain && !data.destroyed
    }

    /// The timeout `setTimeout` was given, or `undefined`.
    #[getter]
    fn timeout<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        let timeout = self.data().timeout;
        or_undefined(scope, timeout)
    }

    /// <https://nodejs.org/api/net.html#socketsettimeouttimeout-callback>: the socket of a served
    /// request emits `timeout` once it is idle for `timeout` milliseconds, or never for 0.
    /// `callback` is added as a `timeout` listener, or removed for 0.
    #[method]
    fn set_timeout<'r>(
        &self,
        scope: &'r Scope<'_>,
        timeout: Option<HandleValue<'_>>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<Object<'r>, Thrown> {
        let this = self_object(scope, self);
        if self.data().destroyed {
            return Ok(this);
        }
        let timeout = timeout.unwrap_or(HandleValue::undefined());
        let msecs = crate::timers::get_timer_duration(scope, timeout, "msecs")?;
        let callback = callback.filter(|callback| !callback.is_undefined());
        if let Some(callback) = callback {
            crate::errors::validate_function(scope, callback, "callback")?;
        }
        clear_timer(*self);
        let served = {
            let mut data = self.data_mut();
            data.timeout = Some(msecs);
            data.active_at = now_ms();
            data.served.is_some()
        };
        if served && msecs > 0.0 {
            arm_timer(scope, *self, msecs.max(1.0))?;
        }
        if let Some(callback) = callback {
            let method = if msecs > 0.0 {
                c"once"
            } else {
                c"removeListener"
            };
            let event = js::class::get_or_init_atom(scope, c"timeout")?;
            Function::call_by_name(scope, this.handle(), method, &[event, callback])?;
        }
        Ok(this)
    }

    /// Throws `ERR_HTTP_SOCKET_ENCODING`, as the socket of a server's connection does.
    #[method]
    fn set_encoding(&self) -> Result<(), NodeError> {
        Err(NodeError::new(
            ErrorKind::Error,
            "ERR_HTTP_SOCKET_ENCODING",
            "Changing the socket encoding is not allowed per RFC7230 Section 3.",
        ))
    }

    /// <https://nodejs.org/api/net.html#socketsetnodelaynodelay>: has no effect.
    #[method]
    fn set_no_delay<'r>(&self, scope: &'r Scope<'_>) -> Object<'r> {
        self_object(scope, self)
    }

    /// <https://nodejs.org/api/net.html#socketsetkeepaliveenable-initialdelay>: has no effect.
    #[method]
    fn set_keep_alive<'r>(&self, scope: &'r Scope<'_>) -> Object<'r> {
        self_object(scope, self)
    }

    /// <https://nodejs.org/api/net.html#socketref>: has no effect.
    #[method(name = "ref")]
    fn ref_socket<'r>(&self, scope: &'r Scope<'_>) -> Object<'r> {
        self_object(scope, self)
    }

    /// <https://nodejs.org/api/net.html#socketunref>: has no effect.
    #[method]
    fn unref<'r>(&self, scope: &'r Scope<'_>) -> Object<'r> {
        self_object(scope, self)
    }

    /// <https://nodejs.org/api/net.html#socketpause>: has no effect.
    #[method]
    fn pause<'r>(&self, scope: &'r Scope<'_>) -> Object<'r> {
        self_object(scope, self)
    }

    /// <https://nodejs.org/api/net.html#socketresume>: has no effect.
    #[method]
    fn resume<'r>(&self, scope: &'r Scope<'_>) -> Object<'r> {
        self_object(scope, self)
    }

    /// <https://nodejs.org/api/net.html#socketaddress>: the local port, if the host provides it.
    #[method]
    fn address<'r>(&self, scope: &'r Scope<'_>) -> Result<Object<'r>, ExnThrown> {
        let address = Object::new_plain(scope)?;
        let port = self.data().local_port;
        if let Some(port) = port {
            address.set_property(scope, c"port", f64::from(port))?;
        }
        Ok(address)
    }

    /// Hold back what the response writes until `uncork` was called as often as `cork`.
    #[method]
    fn cork(&self) {
        cork(*self);
    }

    /// Undo a `cork` call.
    #[method]
    fn uncork(&self, scope: &Scope<'_>) -> Result<(), ExnThrown> {
        uncork(scope, *self)
    }

    /// Throws `ERR_METHOD_NOT_IMPLEMENTED`: the host only takes responses.
    #[method]
    fn write(&self) -> Result<bool, NodeError> {
        Err(NodeError::not_implemented(
            "write() on the socket of a request the host received",
        ))
    }

    /// <https://nodejs.org/api/net.html#socketdestroyerror>: marks the socket destroyed, destroys
    /// the message it belongs to, and emits `close` in the tick queue.
    #[method]
    fn destroy<'r>(
        &self,
        scope: &'r Scope<'_>,
        error: Option<HandleValue<'_>>,
    ) -> Result<Object<'r>, ExnThrown> {
        destroy(scope, self_object(scope, self), error)
    }

    /// <https://nodejs.org/api/net.html#socketdestroysoon>: like `end`.
    #[method]
    fn destroy_soon(&self, scope: &Scope<'_>) -> Result<(), ExnThrown> {
        end(scope, self)
    }

    /// <https://nodejs.org/api/net.html#socketenddata-encoding-callback>: destroys the socket,
    /// unless the response to a served request has ended. The socket closes once the host took
    /// that response.
    #[method]
    fn end<'r>(&self, scope: &'r Scope<'_>) -> Result<Object<'r>, ExnThrown> {
        end(scope, self)?;
        Ok(self_object(scope, self))
    }
}

/// The error `socket` was destroyed with, or `null`.
pub(super) fn errored<'r>(scope: &'r Scope<'_>, socket: HostSocket<'_>) -> HandleValue<'r> {
    match &socket.data().errored {
        Some(error) => error.get(scope),
        None => HandleValue::null(),
    }
}

/// The connection of the served request whose socket is `socket`.
pub(super) fn connection_of<'s>(
    scope: &'s Scope<'_>,
    socket: HostSocket<'_>,
) -> Option<super::connection::ConnectionState<'s>> {
    let data = socket.data();
    data.served.as_ref()?.connection.get(scope)
}

/// The object of `socket`, rooted in `scope`.
pub(super) fn self_object<'r>(scope: &'r Scope<'_>, socket: &HostSocket<'_>) -> Object<'r> {
    Object::from_raw_value(scope, socket.as_object().as_value()).expect("a socket is an object")
}

/// Hold back what is written to `socket` until [`uncork`] was called as often as this.
pub(crate) fn cork(socket: HostSocket<'_>) {
    socket.data_mut().corked += 1.0;
}

/// Undo a `cork` call on `socket`.
pub(crate) fn uncork(scope: &Scope<'_>, socket: HostSocket<'_>) -> Result<(), ExnThrown> {
    let flush = {
        let mut data = socket.data_mut();
        data.corked = (data.corked - 1.0).max(0.0);
        data.corked == 0.0 && data.served.is_some()
    };
    if flush {
        super::served::flush(scope, socket)?;
    }
    Ok(())
}

/// The body of `end`.
fn end(scope: &Scope<'_>, socket: &HostSocket<'_>) -> Result<(), ExnThrown> {
    let ended = {
        let data = socket.data();
        data.served.as_ref().is_some_and(|served| served.last)
    };
    if !ended {
        destroy(scope, self_object(scope, socket), None)?;
    }
    Ok(())
}

/// Start the idle timer of `socket`, which fires after `delay` milliseconds and doesn't keep the
/// event loop alive.
fn arm_timer(scope: &Scope<'_>, socket: HostSocket<'_>, delay: f64) -> Result<(), ExnThrown> {
    use js::conversion::FromJSVal;
    let callback = crate::support::shared_function(scope, on_idle_timer, 0)?;
    let callback =
        js::Callable::from_jsval_throwing(scope, callback.to_jsval_throwing(scope)?, ())?;
    let id = core_runtime::event_loop::timer::start_timer(
        scope,
        callback,
        socket.as_object().to_jsval_throwing(scope)?,
        &[],
        Duration::from_millis(delay.ceil() as u64),
        false,
        None,
    );
    if let Some(id) = id {
        core_runtime::event_loop::with_active_event_loop(|el| el.set_js_timer_ref(id, false));
    }
    socket.data_mut().timer = id;
    Ok(())
}

/// Cancel the idle timer of `socket`, if it is pending.
pub(super) fn clear_timer(socket: HostSocket<'_>) {
    if let Some(id) = socket.data_mut().timer.take() {
        core_runtime::event_loop::with_active_event_loop(|el| el.clear_js_timer(id));
    }
}

/// The idle timer callback, whose `this` is the socket: emit `timeout` if the socket was idle for
/// its timeout, and otherwise wait for the rest of it.
fn on_idle_timer(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = crate::support::this_object(scope, &args)?;
    let Ok(socket) = this.cast::<HostSocket>() else {
        return Ok(js::value::undefined());
    };
    let (timeout, active_at, destroyed) = {
        let mut data = socket.data_mut();
        data.timer = None;
        (data.timeout.unwrap_or(0.0), data.active_at, data.destroyed)
    };
    if timeout <= 0.0 || destroyed {
        return Ok(js::value::undefined());
    }
    let remaining = active_at + timeout - now_ms();
    if remaining >= 1.0 {
        arm_timer(scope, socket, remaining)?;
        return Ok(js::value::undefined());
    }
    if let Some(connection) = connection_of(scope, socket) {
        super::connection::time_out(scope, connection)?;
    }
    emit(scope, socket, c"timeout", &[])?;
    Ok(js::value::undefined())
}

/// Restart the idle timeout of `socket`, which sent or received something.
pub(super) fn touch(scope: &Scope<'_>, socket: HostSocket<'_>) -> Result<(), ExnThrown> {
    let arm = {
        let mut data = socket.data_mut();
        let timeout = data.timeout.unwrap_or(0.0);
        if timeout <= 0.0 || data.destroyed {
            return Ok(());
        }
        data.active_at = now_ms();
        data.timer.is_none().then_some(timeout)
    };
    match arm {
        Some(timeout) => arm_timer(scope, socket, timeout),
        None => Ok(()),
    }
}

/// Destroy the host socket `socket` with `error`.
fn destroy<'s>(
    scope: &Scope<'_>,
    socket: Object<'s>,
    error: Option<HandleValue<'_>>,
) -> Result<Object<'s>, ExnThrown> {
    let state = socket
        .cast::<HostSocket>()
        .map_err(|_| js::error::TypeError("not a socket".into()).throw(scope))?;
    let error = error.filter(|error| !error.is_null_or_undefined());
    super::served::destroy(scope, state, error)?;
    Ok(socket)
}

/// A new socket for `connection`.
pub(crate) fn new_host_socket<'s>(
    scope: &'s Scope<'_>,
    connection: HostConnection,
) -> Result<Object<'s>, ExnThrown> {
    let socket = js::class::create_instance_with::<HostSocketImpl>(scope, |_| HostSocketImpl {
        remote: connection.remote,
        local_port: connection.local_port,
        encrypted: connection.encrypted,
        high_water_mark: crate::stream::state::default_high_water_mark(false),
        ..Default::default()
    })?;
    if crate::domain::in_use() {
        crate::domain::init_emitter(scope, socket.as_object())?;
    }
    Ok(socket.as_object())
}

/// Emit `event`, which isn't `error`, with `args` on `socket`. A socket without the own properties
/// of an emitter has no listeners, so nothing is called unless code replaced `emit`.
pub(super) fn emit(
    scope: &Scope<'_>,
    socket: HostSocket<'_>,
    event: &'static std::ffi::CStr,
    args: &[HandleValue<'_>],
) -> Result<(), ExnThrown> {
    let object = self_object(scope, &socket);
    if !socket.data().emitter && !crate::events::emit_replaced(scope, object)? {
        return Ok(());
    }
    crate::events::emit(scope, object, event, args)?;
    Ok(())
}

/// The getter of `_events` on the class's prototype, which a socket has until it gets its own
/// `_events`: give the socket the own properties of an emitter without listeners. It is `undefined`
/// for other objects.
fn get_events(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = crate::support::this_object(scope, &args)?;
    let Ok(socket) = this.cast::<HostSocket>() else {
        return Ok(js::value::undefined());
    };
    if std::mem::replace(&mut socket.data_mut().emitter, true) {
        return Ok(js::value::undefined());
    }
    Ok(crate::events::init_without_listeners(scope, this)?.as_value())
}

/// The setter of `_events` on the class's prototype: define `_events` on `this`.
fn set_events(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = crate::support::this_object(scope, &args)?;
    if let Ok(socket) = this.cast::<HostSocket>() {
        socket.data_mut().emitter = true;
    }
    let enumerable = js::class_spec::JSPROP_ENUMERATE as u32;
    this.define_property(scope, c"_events", args.get(0), enumerable)?;
    Ok(js::value::undefined())
}

/// Register the socket class on `global`, with `EventEmitter.prototype` as its prototype's
/// prototype.
pub(super) fn register_class(scope: &Scope<'_>, global: Object<'_>) {
    HostSocket::add_to_global(scope, global);
    let chain = || -> Result<(), ExnThrown> {
        let proto = js::class::get_prototype_object_for::<HostSocketImpl>(scope)
            .expect("registering the class creates its prototype");
        let emitter = crate::events::event_emitter::prototype_object(scope)?;
        proto.set_prototype(scope, emitter.handle())?;
        let getter = Function::new_callback(scope, c"_events", 0, get_events, ())?;
        let setter = Function::new_callback(scope, c"_events", 1, set_events, ())?;
        proto.define_accessor(scope, c"_events", Some(*getter), Some(*setter), 0)
    };
    chain().expect("chaining the socket class can only fail due to OOM");
}
