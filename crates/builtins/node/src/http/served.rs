// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The requests a server gets from the runtime's `fetch` event.
//!
//! Each request has a [`HostSocket`] and a [`ConnectionState`] without a parser, so
//! [`super::connection`] handles it like a request a server parsed, and its response is written as
//! in [`super::wire`]. Instead of the header block and the chunk framing, the socket gets the
//! status, the headers, the body bytes and the trailers, in its [`Served`] state. [`flush`] passes
//! them to the host: the first flush responds to the event, with the whole body if the response
//! ended, and otherwise with a body channel for the later flushes.
//!
//! The socket closes once the response finished.

use fetch_event::fetch_event::{FetchEvent, FetchEventImpl, NativeResponse, ResponseHeaders};
use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, OutOfMemory, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};
use platform::http::{BodyAborter, BodySender, OutgoingBody, Trailers};

use super::connection::{ConnectionState, ConnectionStateImpl, ReceivedHead};
use super::host_socket::{connection_of, new_host_socket, HostConnection, HostSocket};
use super::parser::Head;
use crate::diagnostics_channel::{publish, Topic};
use crate::errors::{ErrorKind, NodeError};
use crate::support::{next_tick_call, spawn_cancellable, until_cancelled, Canceller};

/// The status and the headers of a response.
pub(crate) type ResponseHead = (u16, ResponseHeaders);

/// The state of the socket of a served request.
#[js::must_root]
#[derive(core_runtime::Traceable, Default)]
pub(super) struct Served {
    /// The connection of the socket, until it closed.
    pub(super) connection: Option<Heap<ConnectionStateImpl>>,
    /// The event of the request, until it was responded to.
    event: Option<Heap<FetchEventImpl>>,
    /// Whether the request is a `HEAD` request.
    #[no_trace]
    head_request: bool,
    /// The head of the response, from the write that sends it until the next flush.
    #[no_trace]
    head: Option<ResponseHead>,
    /// The bytes written since the last flush.
    #[no_trace]
    batch: Vec<u8>,
    /// The callbacks of the writes since the last flush: functions, or the response for
    /// [`super::wire::finish`].
    callbacks: Vec<Heap<Value>>,
    /// The callbacks of the chunk in `sending`.
    sending_callbacks: Vec<Heap<Value>>,
    /// Whether the last bytes of the response were written.
    #[no_trace]
    pub(super) last: bool,
    #[no_trace]
    trailers: Trailers,
    /// The write end of a streamed body, which `sending` takes.
    #[no_trace]
    sender: Option<BodySender>,
    /// Aborts the streamed body.
    #[no_trace]
    aborter: Option<BodyAborter>,
    /// The cancellation of a chunk that waits for the host.
    #[no_trace]
    sending: Option<Canceller>,
    /// The interest a streamed body holds in the event loop of its request.
    #[no_trace]
    interest: Option<core_runtime::event_loop::InterestHandle>,
}

impl Served {
    /// Release the streamed body, which ends it unless it was aborted.
    fn release_body(&mut self) {
        self.sending = None;
        self.sender = None;
        self.aborter = None;
        self.interest = None;
    }
}

/// The authority of `url`: its host, followed by its port if it has one.
fn authority(url: &url::Url) -> Option<String> {
    url.host_str()?;
    Some(url[url::Position::BeforeHost..url::Position::AfterPort].to_string())
}

/// The path and query of `received`, the URL a request was received with, as the client sent
/// them, or those of the parsed `url` if `received` isn't an absolute URL.
fn request_target(received: &str, url: &url::Url) -> String {
    let Some((_, rest)) = received.split_once("://") else {
        return url[url::Position::BeforePath..url::Position::AfterQuery].to_string();
    };
    match rest.find(['/', '?']) {
        Some(start) if rest[start..].starts_with('?') => format!("/{}", &rest[start..]),
        Some(start) => rest[start..].to_string(),
        None => "/".to_string(),
    }
}

/// Serve the request of `event`, whose URL is `url`, with `server`. An exception a listener of the
/// server throws is left to the caller.
pub(super) fn serve(
    scope: &Scope<'_>,
    server: Object<'_>,
    event: FetchEvent<'_>,
    url: &url::Url,
) -> Result<(), ExnThrown> {
    let accepted = accept(scope, server, event, url)?;
    let (connection, socket) = (accepted.connection, accepted.socket);
    let (req, received) = receive(scope, server, event, accepted)?;
    if super::connection::on_incoming(scope, connection, socket, req, &received)? {
        refuse_upgrade(scope, socket, &received.method)?;
    }
    Ok(())
}

/// A served request whose connection was announced to its server.
pub(crate) struct Accepted<'s> {
    connection: ConnectionState<'s>,
    pub(crate) socket: Object<'s>,
    pub(crate) head: Head,
}

/// Create the connection of the request of `event`, whose URL is `url`, to `server`, and emit
/// `connection`. Responding to the event is left to the connection's socket.
pub(crate) fn accept<'s>(
    scope: &'s Scope<'_>,
    server: Object<'_>,
    event: FetchEvent<'_>,
    url: &url::Url,
) -> Result<Accepted<'s>, ExnThrown> {
    event.defer_response(scope)?;
    let connection = match connect(scope, server, event, url) {
        Ok(connection) => connection,
        Err(ExnThrown) => {
            event.respond_native(NativeResponse::Error);
            return Err(ExnThrown);
        }
    };
    let socket = super::connection::socket_of(scope, connection);
    let timeout = server.get_property(scope, c"timeout")?;
    if js::conversion::to_boolean(timeout) {
        Function::call_by_name(scope, socket.handle(), c"setTimeout", &[timeout])?;
    }
    // The server has a `connection` listener itself.
    let connection_event = js::class::get_or_init_atom(scope, c"connection")?;
    if crate::events::listener_count(scope, server, connection_event)? > 1.0 {
        let socket = socket.to_jsval_throwing(scope)?;
        crate::events::emit(scope, server, c"connection", &[socket])?;
    }
    publish(scope, Topic::NetServerSocket, |message| {
        message.set_property(scope, c"socket", socket)
    })?;

    let request = event.request(scope);
    let method = request.method().to_string();
    let mut headers = request.headers(scope).list();
    // A `wasi:http` host passes the host as the request's authority rather than as a header.
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"))
    {
        if let Some(authority) = authority(url) {
            headers.insert(0, ("host".to_string(), authority));
        }
    }
    // Hosts remove the `Transfer-Encoding` header, from which packages such as `body-parser` learn
    // that a request without a `Content-Length` has a body. A request with a content type has one.
    let has_header = |wanted: &str| {
        headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(wanted))
    };
    if !matches!(&*method, "GET" | "HEAD")
        && has_header("content-type")
        && !has_header("content-length")
        && !has_header("transfer-encoding")
    {
        headers.push(("transfer-encoding".to_string(), "chunked".to_string()));
    }
    // Hosts remove the `Connection` header.
    let upgrade = method == "CONNECT"
        || headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("upgrade"));
    let target = request_target(&event.received_url(), url);
    let head = Head {
        method,
        url: target,
        status: 0,
        reason: String::new(),
        major: 1,
        minor: 1,
        headers,
        upgrade,
        keep_alive: true,
    };
    Ok(Accepted {
        connection,
        socket,
        head,
    })
}

/// Create the request message of `accepted`, which reads the body of the request of `event`.
pub(crate) fn receive<'s>(
    scope: &'s Scope<'_>,
    server: Object<'_>,
    event: FetchEvent<'_>,
    accepted: Accepted<'s>,
) -> Result<(Object<'s>, ReceivedHead), ExnThrown> {
    let Accepted {
        connection,
        socket,
        head,
    } = accepted;
    let request = event.request(scope);
    let (req, received) = super::connection::create_request(scope, server, socket, head)?;
    super::incoming::set_served(scope, req, connection)?;
    if let Some(body) = request.take_incoming_body() {
        super::incoming::set_host_source(scope, req, body)?;
    } else if let Some(stream) = request.body(scope)? {
        super::incoming::set_web_source(scope, req, stream)?;
    }
    Ok((req, received))
}

/// Create the socket and the connection of the request of `event` for `url` to `server`, and count
/// the connection. The connection closes once the signal of the event's request aborts.
fn connect<'s>(
    scope: &'s Scope<'_>,
    server: Object<'_>,
    event: FetchEvent<'_>,
    url: &url::Url,
) -> Result<ConnectionState<'s>, ExnThrown> {
    let request = event.request(scope);
    let details = HostConnection {
        remote: event.client_address(),
        local_port: url.port_or_known_default(),
        encrypted: url.scheme() == "https",
    };
    let head_request = &*request.method() == "HEAD";
    let high_water_mark = crate::support::Props::num(&server, scope, c"highWaterMark")?;
    let object = new_host_socket(scope, details)?;
    let connection = super::connection::new_served(scope, server, object)?;
    if let Ok(socket) = object.cast::<HostSocket>() {
        let mut data = socket.data_mut();
        data.high_water_mark = high_water_mark;
        data.served = Some(Served {
            connection: Some(Heap::from(connection)),
            event: Some(Heap::from(event)),
            head_request,
            ..Default::default()
        });
    }
    web_globals::signals::algorithms::add_native_abort_algorithm(
        scope,
        &request.signal(scope),
        on_abort,
        object,
    )?;
    super::server::add_serving(scope, connection)?;
    crate::net::server::connection_opened(scope, server)?;
    Ok(connection)
}

/// Respond with a 501 to a request with `method` whose connection the server would upgrade, since
/// the host manages the connection, and close `socket`.
fn refuse_upgrade(scope: &Scope<'_>, socket: Object<'_>, method: &str) -> Result<(), ExnThrown> {
    let event = if method == "CONNECT" {
        "connect"
    } else {
        "upgrade"
    };
    let body = format!("Served requests have no socket for a '{event}' listener");
    let Ok(socket) = socket.cast::<HostSocket>() else {
        return Ok(());
    };
    let mut headers = ResponseHeaders::default();
    headers.append("content-type", "text/plain;charset=UTF-8");
    {
        let mut data = socket.data_mut();
        if let Some(served) = &mut data.served {
            served.head = Some((501, headers));
            served.batch = body.into_bytes();
            served.last = true;
        }
    }
    flush(scope, socket)?;
    close(scope, socket)
}

/// The abort algorithm of the signal of a served request's web `Request`, whose payload is the
/// socket: the client disconnected, or the runtime stopped waiting for the response.
fn on_abort(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    if let Ok(socket) = socket.cast::<HostSocket>() {
        destroy(scope, socket, None)?;
    }
    Ok(js::value::undefined())
}

/// Send `head` with the next write to `socket`.
pub(crate) fn set_head(socket: HostSocket<'_>, head: ResponseHead) {
    if let Some(served) = &mut socket.data_mut().served {
        served.head = Some(head);
    }
}

/// Make the next write to `socket` the last of its response, followed by `trailers`.
pub(crate) fn set_last(socket: HostSocket<'_>, trailers: Trailers) {
    if let Some(served) = &mut socket.data_mut().served {
        served.last = true;
        served.trailers = trailers;
    }
}

/// The trailers in `block`, the lines of a trailer section.
pub(super) fn parse_trailers(block: &str) -> Trailers {
    block
        .split("\r\n")
        .filter_map(|line| line.split_once(": "))
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

/// Write `bytes` of a response's body to `socket`, and call `callback` once the host took them.
/// Returns whether more can be written without waiting for `drain`.
pub(crate) fn write(
    scope: &Scope<'_>,
    socket: HostSocket<'_>,
    bytes: Vec<u8>,
    callback: Option<HandleValue<'_>>,
) -> Result<bool, ExnThrown> {
    let length = bytes.len();
    let room = {
        let mut data = socket.data_mut();
        let Some(served) = &mut data.served else {
            return Ok(false);
        };
        if served.batch.is_empty() {
            served.batch = bytes;
        } else if js::typedarray::try_append(&mut served.batch, &bytes).is_err() {
            drop(data);
            return Err(OutOfMemory.throw(scope));
        }
        if let Some(callback) = callback {
            served.callbacks.push(Heap::from(callback.get()));
        }
        data.bytes_written += length as f64;
        data.length += length as f64;
        let room = data.length < data.high_water_mark;
        data.need_drain |= !room;
        room
    };
    super::host_socket::touch(scope, socket)?;
    flush(scope, socket)?;
    Ok(room)
}

/// Pass what was written to `socket` to the host, unless the socket is corked or destroyed, or a
/// chunk waits for the host already.
pub(super) fn flush(scope: &Scope<'_>, socket: HostSocket<'_>) -> Result<(), ExnThrown> {
    let (head, batch, callbacks, last) = {
        let mut data = socket.data_mut();
        if data.corked > 0.0 || data.destroyed {
            return Ok(());
        }
        let Some(served) = &mut data.served else {
            return Ok(());
        };
        if served.sending.is_some() {
            return Ok(());
        }
        let callbacks: Vec<HandleValue<'_>> = served
            .callbacks
            .iter()
            .map(|callback| callback.get(scope))
            .collect();
        served.callbacks.clear();
        (
            served.head.take(),
            std::mem::take(&mut served.batch),
            callbacks,
            served.last,
        )
    };
    let length = batch.len() as f64;
    if let Some(head) = head {
        respond(scope, socket, head, batch, last);
    } else if !batch.is_empty() {
        let sender = match &mut socket.data_mut().served {
            Some(served) => served.sender.take(),
            None => None,
        };
        // A response without a body has no sender, and drops what is written.
        if let Some(mut sender) = sender {
            match sender.try_send_chunk(batch) {
                Ok(()) => {
                    if let Some(served) = &mut socket.data_mut().served {
                        served.sender = Some(sender);
                    }
                }
                Err(batch) => return send_later(scope, socket, sender, batch, &callbacks),
            }
        }
    }
    taken(scope, socket, length, &callbacks)
}

/// Respond to the event of `socket` with `head` and a body that starts with `batch`, and ends with
/// it if `last`.
fn respond(
    scope: &Scope<'_>,
    socket: HostSocket<'_>,
    head: ResponseHead,
    batch: Vec<u8>,
    last: bool,
) {
    let (status, mut headers) = head;
    let (event, head_request, trailers) = {
        let mut data = socket.data_mut();
        let Some(served) = &mut data.served else {
            return;
        };
        (
            served.event.take_rooted(scope),
            served.head_request,
            served.trailers.clone(),
        )
    };
    let Some(event) = event else {
        return;
    };
    let mut stream = None;
    let body = if head_request || platform::http::status_forbids_content(status) {
        OutgoingBody::Consumed
    } else if last && trailers.is_empty() {
        OutgoingBody::Bytes(batch.into())
    } else {
        let (mut sender, body) = platform::http::body_channel();
        if !batch.is_empty() {
            // The new channel has room.
            let _ = sender.try_send_chunk(batch);
        }
        stream = Some(sender);
        body
    };
    if !trailers.is_empty() && !headers.contains("trailer") {
        let names: Vec<&str> = trailers.iter().map(|(name, _)| name.as_str()).collect();
        headers.append("trailer", &names.join(", "));
    }
    let interest = event.respond_native(NativeResponse::Response {
        status,
        headers,
        body,
    });
    if let Some(sender) = stream {
        let mut data = socket.data_mut();
        if let Some(served) = &mut data.served {
            served.aborter = Some(sender.aborter());
            served.sender = Some(sender);
            served.interest = interest;
        }
    }
}

/// Send `batch` through `sender` once the body channel of `socket` has room, and flush what was
/// written since. The connection closes if the host stopped reading the body.
fn send_later(
    scope: &Scope<'_>,
    socket: HostSocket<'_>,
    mut sender: BodySender,
    batch: Vec<u8>,
    callbacks: &[HandleValue<'_>],
) -> Result<(), ExnThrown> {
    let length = batch.len() as f64;
    let interest = {
        let mut data = socket.data_mut();
        let Some(served) = &mut data.served else {
            return Ok(());
        };
        served.sending_callbacks = callbacks
            .iter()
            .map(|callback| Heap::from(callback.get()))
            .collect();
        served.interest.take()
    };
    let spawn = || {
        spawn_cancellable(
            scope,
            super::host_socket::self_object(scope, &socket),
            |cancelled| {
                until_cancelled(cancelled, async move {
                    let sent = sender.send_chunk(batch).await;
                    (sender, sent)
                })
            },
            move |scope, target, (sender, sent)| {
                let Ok(socket) = target.cast::<HostSocket>() else {
                    return Ok(HandleValue::undefined());
                };
                if !sent {
                    destroy(scope, socket, None)?;
                    return Ok(HandleValue::undefined());
                }
                let callbacks: Vec<HandleValue<'_>> = {
                    let mut data = socket.data_mut();
                    let Some(served) = &mut data.served else {
                        return Ok(HandleValue::undefined());
                    };
                    served.sender = Some(sender);
                    served.sending = None;
                    let callbacks = served
                        .sending_callbacks
                        .iter()
                        .map(|callback| callback.get(scope))
                        .collect();
                    served.sending_callbacks.clear();
                    callbacks
                };
                super::host_socket::touch(scope, socket)?;
                taken(scope, socket, length, &callbacks)?;
                flush(scope, socket)?;
                Ok(HandleValue::undefined())
            },
            |scope, _, result| match result {
                Ok(_) => Ok(()),
                Err(error) => Err(js::exception::throw_value(scope, error)),
            },
        )
    };
    let sending = match &interest {
        Some(interest) => interest.spawn_in_loop(spawn),
        None => spawn(),
    }?;
    if let Some(served) = &mut socket.data_mut().served {
        served.sending = Some(sending);
        served.interest = interest;
    }
    Ok(())
}

/// Record that the host took `length` bytes, whose writes had `callbacks`, and end the body if
/// they were the last. `drain` and the callbacks follow in the tick queue.
fn taken(
    scope: &Scope<'_>,
    socket: HostSocket<'_>,
    length: f64,
    callbacks: &[HandleValue<'_>],
) -> Result<(), ExnThrown> {
    let drained = {
        let mut data = socket.data_mut();
        data.length -= length;
        let drained = data.length == 0.0 && data.need_drain;
        if let Some(served) = &mut data.served {
            if served.last && served.batch.is_empty() && served.callbacks.is_empty() {
                if let Some(sender) = &served.sender {
                    sender.set_trailers(std::mem::take(&mut served.trailers));
                }
                served.release_body();
            }
        }
        drained
    };
    if !drained && callbacks.is_empty() {
        return Ok(());
    }
    let object = super::host_socket::self_object(scope, &socket);
    js::jobs::queue_native_tick(scope, after_write_tick, object, callbacks)
}

/// Call `callback`, the callback of a write, with `error` in the tick queue.
fn call_later(
    scope: &Scope<'_>,
    callback: HandleValue<'_>,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    if js::function::is_callable(callback) {
        return next_tick_call(scope, callback, &[error]);
    }
    let response = Object::from_jsval_throwing(scope, callback, ())?;
    js::jobs::queue_native_tick(scope, super::wire::on_finish, response, &[error])
}

/// The tick callback after the host took what was written to a socket, whose payload is the socket
/// and whose arguments are the callbacks of the writes: emit `drain` if it is due, and call the
/// callbacks.
fn after_write_tick(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let object = js::function::cast_payload::<js::Object>(scope, payload);
    let Ok(socket) = object.cast::<HostSocket>() else {
        return Ok(js::value::undefined());
    };
    let drain = {
        let mut data = socket.data_mut();
        let drain = data.need_drain && data.length == 0.0 && !data.destroyed;
        data.need_drain &= !drain;
        drain
    };
    // Each callback runs in a separate tick if there are several or `drain` is emitted, so an
    // exception doesn't keep the others from running.
    let separate = drain || args.len() > 1;
    if separate {
        for index in 0..args.len() {
            call_later(scope, args.get(index), HandleValue::null())?;
        }
    }
    if drain {
        if let Some(connection) = connection_of(scope, socket) {
            super::connection::drain(scope, connection)?;
        }
        super::host_socket::emit(scope, socket, c"drain", &[])?;
    }
    if !separate && !args.is_empty() {
        let (callback, null) = (args.get(0), HandleValue::null());
        if js::function::is_callable(callback) {
            Function::call(scope, HandleValue::undefined(), callback, &[null])?;
        } else {
            let response = Object::from_jsval_throwing(scope, callback, ())?;
            super::wire::finish(scope, response, null)?;
        }
    }
    Ok(js::value::undefined())
}

/// Mark `socket` destroyed, abort its response, and close the connection in the tick queue. A
/// response whose head wasn't sent becomes a 500, and a streamed body ends as incomplete. The
/// callbacks of the writes the host didn't take are called with `error`, or
/// `ERR_STREAM_DESTROYED`.
pub(crate) fn destroy(
    scope: &Scope<'_>,
    socket: HostSocket<'_>,
    error: Option<HandleValue<'_>>,
) -> Result<(), ExnThrown> {
    let (event, callbacks) = {
        let mut data = socket.data_mut();
        if data.destroyed {
            return Ok(());
        }
        data.destroyed = true;
        data.length = 0.0;
        data.errored = error.map(|error| Heap::from(error.get()));
        let Some(served) = &mut data.served else {
            return Ok(());
        };
        let callbacks: Vec<HandleValue<'_>> = served
            .sending_callbacks
            .iter()
            .chain(&served.callbacks)
            .map(|callback| callback.get(scope))
            .collect();
        served.sending_callbacks.clear();
        served.callbacks.clear();
        served.batch = Vec::new();
        if let Some(aborter) = served.aborter.take() {
            aborter.abort("the response was destroyed".to_string());
        }
        served.release_body();
        (served.event.take_rooted(scope), callbacks)
    };
    super::host_socket::clear_timer(socket);
    if let Some(event) = event {
        event.respond_native(NativeResponse::Error);
    }
    if !callbacks.is_empty() {
        let reason = match error {
            Some(error) => error,
            None => NodeError::new(
                ErrorKind::Error,
                "ERR_STREAM_DESTROYED",
                "Cannot call write after a stream was destroyed",
            )
            .to_value(scope)?,
        };
        for callback in callbacks {
            call_later(scope, callback, reason)?;
        }
    }
    let object = super::host_socket::self_object(scope, &socket);
    js::jobs::queue_native_tick(scope, close_tick, object, &[])
}

/// Close `socket` in the tick queue, after its response finished.
pub(crate) fn close(scope: &Scope<'_>, socket: HostSocket<'_>) -> Result<(), ExnThrown> {
    if std::mem::replace(&mut socket.data_mut().destroyed, true) {
        return Ok(());
    }
    super::host_socket::clear_timer(socket);
    let object = super::host_socket::self_object(scope, &socket);
    js::jobs::queue_native_tick(scope, close_tick, object, &[])
}

/// The tick callback that closes a destroyed socket, whose payload is the socket: emit
/// `clientError` on the server and `error` on the socket if it has an error and they have
/// listeners, close the connection, emit `close` on the response in progress and on the socket,
/// and stop counting the connection.
fn close_tick(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let object = js::function::cast_payload::<js::Object>(scope, payload);
    let Ok(socket) = object.cast::<HostSocket>() else {
        return Ok(js::value::undefined());
    };
    let (connection, error) = {
        let mut data = socket.data_mut();
        data.closed = true;
        let connection = match &mut data.served {
            Some(served) => served.connection.take_rooted(scope),
            None => None,
        };
        (
            connection,
            data.errored.as_ref().map(|error| error.get(scope)),
        )
    };
    let Some(connection) = connection else {
        return Ok(js::value::undefined());
    };
    let server = super::connection::server_of(scope, connection);
    // The connection stops counting even if a listener throws.
    super::server::remove_serving(scope, connection)?;
    crate::net::server::connection_closed(scope, server)?;
    if let Some(error) = error {
        let socket_value = object.to_jsval_throwing(scope)?;
        crate::events::emit(scope, server, c"clientError", &[error, socket_value])?;
        let error_event = js::class::get_or_init_atom(scope, c"error")?;
        if crate::events::listener_count(scope, object, error_event)? > 0.0 {
            crate::events::emit(scope, object, c"error", &[error])?;
        }
    }
    let current = connection.data().current.get(scope);
    super::connection::close(scope, connection)?;
    if let Some(response) = current {
        super::outgoing::emit_close(scope, response)?;
    }
    let had_error = scope.root_value(js::value::from_bool(error.is_some()));
    super::host_socket::emit(scope, socket, c"close", &[had_error])?;
    Ok(js::value::undefined())
}
