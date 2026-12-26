// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The requests that the runtime's host received for an HTTP/2 server.
//!
//! The host manages the connections, so there is none that a session could use. Each request gets
//! its own session, which is connected to a client [`Engine`] in memory. The engine sends the
//! request of the `fetch` event, and passes the response on to the host. So servers handle the
//! request like one from the network: they emit `session` and `stream`, and `request` if they
//! have a listener for it. Pushed streams are disabled, and informational headers are dropped.
//!
//! If the stream or the session ends before the response, the response is aborted, so that the client
//! doesn't wait for the rest of it.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use fetch_event::fetch_event::{FetchEvent, ResponseHeaders};
use js::conversion::ToJSVal;
use js::error::{ExnThrown, OutOfMemory, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{OptionHeapExt, RootedHeap};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::value::undefined;
use js::{Function, Object};

use super::connection;
use super::engine::{code, flag, setting, Category, Config, Engine, Event, HeaderList};
use super::{compat, session, stream};
use crate::http::host_socket::{self, HostSocket};
use crate::http::served;

/// The size of the window for the response's data: how much of it the host can still have to take
/// before the server's stream waits.
const WINDOW: u32 = 256 * 1024;

/// The client side of the session of a served request.
pub(super) struct ServedRequest {
    client: RefCell<Engine>,
    /// The message that reads the body of the request.
    body: RootedHeap<js::object::Object>,
    id: u32,
    /// Whether the method is `HEAD`.
    head: bool,
    /// Whether `body` is paused because the server's stream doesn't take more data.
    paused: Cell<bool>,
    /// The number of response bytes that the host didn't take yet.
    unconsumed: Cell<usize>,
    /// The trailers of the request, once its body ended.
    trailers: RefCell<HeaderList>,
    body_ended: Cell<bool>,
    /// Whether the end of the response was passed on, or the response was aborted.
    finished: Cell<bool>,
    /// Whether the host took the end of the response, and the socket isn't being closed yet.
    written: Cell<bool>,
    /// Whether the stream closed. A server can still read the request's body after it responded.
    closed: Cell<bool>,
}

/// The bytes that the characters of `text` stand for, as [`latin1`] decodes them.
fn latin1_bytes(text: &str) -> Vec<u8> {
    text.chars().map(|c| c as u8).collect()
}

/// The headers of the request `head`, without those that only apply to an HTTP/1 connection. Of `TE`,
/// HTTP/2 only allows the value `trailers`.
fn request_headers(
    head: &crate::http::parser::Head,
    encrypted: bool,
) -> Result<HeaderList, std::collections::TryReserveError> {
    let mut list = HeaderList::default();
    let host = head
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("host"));
    list.push(b":method", head.method.as_bytes(), false)?;
    let scheme: &[u8] = if encrypted { b"https" } else { b"http" };
    list.push(b":scheme", scheme, false)?;
    if let Some((_, host)) = host {
        list.push(b":authority", &latin1_bytes(host), false)?;
    }
    list.push(b":path", &latin1_bytes(&head.url), false)?;
    let has_token = |list: &str, token: &str| {
        list.split(',')
            .any(|entry| entry.trim().eq_ignore_ascii_case(token))
    };
    let named_by_connection = |name: &str| {
        let mut headers = head.headers.iter();
        headers.any(|(other, value)| {
            other.eq_ignore_ascii_case("connection") && has_token(value, name)
        })
    };
    for (name, value) in &head.headers {
        let name = name.to_ascii_lowercase();
        if name == "te" {
            if has_token(value, "trailers") {
                list.push(b"te", b"trailers", false)?;
            }
            continue;
        }
        let connection = matches!(
            name.as_str(),
            "host"
                | "connection"
                | "keep-alive"
                | "proxy-connection"
                | "transfer-encoding"
                | "upgrade"
                | "http2-settings"
        );
        if !connection && !named_by_connection(&name) {
            list.push(name.as_bytes(), &latin1_bytes(value), false)?;
        }
    }
    Ok(list)
}

/// Serve the request of `event`, whose URL is `url`, with `server`.
pub(super) fn serve(
    scope: &Scope<'_>,
    server: Object<'_>,
    event: FetchEvent<'_>,
    url: &url::Url,
) -> Result<(), ExnThrown> {
    let accepted = served::accept(scope, server, event, url)?;
    let socket = accepted.socket;
    let head = &accepted.head;
    let has_body = !matches!(head.method.as_str(), "GET" | "HEAD")
        || head.headers.iter().any(|(name, _)| {
            name.eq_ignore_ascii_case("content-length")
                || name.eq_ignore_ascii_case("transfer-encoding")
        });
    let is_head = head.method == "HEAD";
    let headers = match request_headers(head, url.scheme() == "https") {
        Ok(headers) => headers,
        Err(_) => return Err(OutOfMemory.throw(scope)),
    };
    let (body, _) = served::receive(scope, server, event, accepted)?;
    let mut client = Engine::new(Config {
        max_send_header_block: usize::MAX,
        max_header_pairs: usize::MAX,
        ..Config::new(false)
    });
    client.settings(vec![
        (setting::ENABLE_PUSH, 0),
        (setting::INITIAL_WINDOW_SIZE, WINDOW),
    ]);
    client.set_window_size(WINDOW);
    let Ok(id) = client.request(headers, !has_body, has_body) else {
        return Ok(());
    };
    let request = Rc::new(ServedRequest {
        client: RefCell::new(client),
        body: RootedHeap::new(body),
        id,
        head: is_head,
        paused: Cell::new(false),
        unconsumed: Cell::new(0),
        trailers: RefCell::default(),
        body_ended: Cell::new(!has_body),
        finished: Cell::new(false),
        written: Cell::new(false),
        closed: Cell::new(false),
    });
    let options = super::server::options_of(scope, server)?;
    let session = session::create_served(scope, options, socket, server, Rc::clone(&request))
        .map_err(|thrown| thrown.throw(scope))?;
    super::server::attach_session(scope, server, session)?;
    if has_body {
        let on_data = Function::new_callback(scope, c"", 1, body_data, session)?;
        let on_end = Function::new_callback(scope, c"", 0, body_ended, session)?;
        // An error is followed by `close`.
        let on_error = crate::support::shared_function(scope, |_, _, _| Ok(undefined()), 1)?;
        let on_close = Function::new_callback(scope, c"", 0, body_closed, session)?;
        let listeners = [
            (c"data", *on_data),
            (c"end", *on_end),
            (c"error", on_error),
            (c"close", *on_close),
        ];
        crate::events::listen_all(scope, body, &listeners)?;
    }
    let on_drain = Function::new_callback(scope, c"", 0, socket_drained, session)?;
    crate::events::listen(scope, socket, c"on", c"drain", *on_drain)?;
    send(scope, session, &request)
}

/// The served request of `session`, until the session closed.
fn request_of(
    scope: &Scope<'_>,
    session: Object<'_>,
) -> Result<Option<Rc<ServedRequest>>, ExnThrown> {
    Ok(session::state_of(scope, session)?.data().served.clone())
}

/// Pass the frames that the client has to send to `session`.
fn send(scope: &Scope<'_>, session: Object<'_>, request: &ServedRequest) -> Result<(), ExnThrown> {
    let output = {
        let mut client = request.client.borrow_mut();
        // The server's side reports the same as the other events of sending.
        while let Some(event) = client.send() {
            match event {
                Event::WantTrailers { id } => {
                    // This only fails for a stream that closed.
                    let _ = client.trailers(id, request.trailers.take());
                }
                Event::Closed { .. } => request.closed.set(true),
                _ => {}
            }
        }
        client.take_output().0
    };
    if !output.is_empty() {
        connection::received(scope, session, output, false)?;
    }
    // The client resets the stream for an invalid response, and ends the session for an invalid
    // frame.
    if request.closed.get() || request.client.borrow().is_terminated() {
        abort_response(scope, session, request)?;
    }
    close_if_done(scope, session, request)?;
    let waiting = request.client.borrow().has_writes(request.id);
    if !waiting && request.paused.replace(false) {
        let body = request.body.get(scope);
        Function::call_by_name(scope, body.handle(), c"resume", js::function::EmptyArgs)?;
    }
    Ok(())
}

/// The `data` listener of the request's body, whose payload is the session.
fn body_data(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = js::function::cast_payload::<js::Object>(scope, payload);
    let (Some(request), Some(view)) = (
        request_of(scope, session)?,
        js::ArrayBufferView::from_value(scope, args.get(0)),
    ) else {
        return Ok(undefined());
    };
    let bytes = view.copy_bytes(scope)?;
    request
        .client
        .borrow_mut()
        .write(request.id, vec![bytes::Bytes::from(bytes)]);
    send(scope, session, &request)?;
    if request.client.borrow().has_writes(request.id) && !request.paused.replace(true) {
        let body = request.body.get(scope);
        Function::call_by_name(scope, body.handle(), c"pause", js::function::EmptyArgs)?;
    }
    Ok(undefined())
}

/// The trailers of `body`, a message that ended.
fn request_trailers(scope: &Scope<'_>, body: Object<'_>) -> Result<HeaderList, ExnThrown> {
    let mut list = HeaderList::default();
    for (name, value) in crate::http::incoming::trailer_lines(scope, body)?.iter() {
        let name = name.to_ascii_lowercase();
        list.push(name.as_bytes(), &latin1_bytes(value), false)
            .map_err(|_| OutOfMemory.throw(scope))?;
    }
    Ok(list)
}

/// The `end` listener of the request's body, whose payload is the session.
fn body_ended(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = js::function::cast_payload::<js::Object>(scope, payload);
    if let Some(request) = request_of(scope, session)? {
        let trailers = request_trailers(scope, request.body.get(scope))?;
        request.trailers.replace(trailers);
        request.body_ended.set(true);
        request.client.borrow_mut().end(request.id);
        send(scope, session, &request)?;
    }
    Ok(undefined())
}

/// The `close` listener of the request's body, whose payload is the session: reset the stream if the
/// body didn't end, since the host failed to deliver it.
fn body_closed(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = js::function::cast_payload::<js::Object>(scope, payload);
    if let Some(request) = request_of(scope, session)? {
        if !request.body_ended.get() {
            let mut client = request.client.borrow_mut();
            client.reset(request.id, code::CANCEL);
            drop(client);
            send(scope, session, &request)?;
        }
    }
    Ok(undefined())
}

/// The `drain` listener of the socket, whose payload is the session: the host took what was
/// written, so the server's stream can send more.
fn socket_drained(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = js::function::cast_payload::<js::Object>(scope, payload);
    if let Some(request) = request_of(scope, session)? {
        let length = request.unconsumed.take();
        request.client.borrow_mut().consumed(request.id, length);
        send(scope, session, &request)?;
    }
    Ok(undefined())
}

/// What the frames of a session contain for the host.
#[derive(Default)]
struct Response {
    head: Option<served::ResponseHead>,
    body: Vec<u8>,
    trailers: platform::http::Trailers,
    ended: bool,
    /// Whether the stream was reset before the response ended.
    failed: bool,
}

/// The string whose characters stand for `bytes`.
fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&byte| char::from(byte)).collect()
}

/// The status and headers of the response headers `list`, or `None` for an informational response.
fn response_head(list: &HeaderList) -> Option<served::ResponseHead> {
    let status = list.get(b":status").and_then(|status| {
        let status = std::str::from_utf8(status).ok()?;
        status.parse::<u16>().ok()
    })?;
    if status < 200 {
        return None;
    }
    let mut headers = ResponseHeaders::default();
    for header in list.iter().filter(|header| !header.name.starts_with(b":")) {
        headers.append(&latin1(header.name), &latin1(header.value));
    }
    Some((status, headers))
}

/// The name of `header` and its value, as trailers have them.
fn trailer(header: super::engine::Header<'_>) -> (String, String) {
    (latin1(header.name), latin1(header.value))
}

/// The headers and the trailers of the response of a gRPC server that `list` consists of, or
/// `None` for other responses. Such a response ends with its headers. gRPC clients only accept its
/// status there if the frame with the headers ends the stream, and in the trailers otherwise.
/// `wasi:http` hosts end the stream in a later frame, so the status has to be in the trailers.
fn grpc_status_response(list: &HeaderList) -> Option<(HeaderList, platform::http::Trailers)> {
    list.get(b"grpc-status")?;
    // The types that start with `application/grpc-web` are for browsers, which read the status from
    // the headers.
    let content_type = list.get(b"content-type")?;
    let suffix = content_type.strip_prefix(b"application/grpc")?;
    if !matches!(suffix.first(), None | Some(b'+' | b';')) {
        return None;
    }
    let mut headers = HeaderList::default();
    let mut trailers = Vec::new();
    for header in list.iter() {
        if matches!(header.name, b":status" | b"content-type" | b"date") {
            headers.push(header.name, header.value, false).ok()?;
        } else if header.name != b"content-length" {
            trailers.push(trailer(header));
        }
    }
    Some((headers, trailers))
}

/// Process `output`, frames that `session` sent, and pass the parts of the response in them to the
/// host.
pub(super) fn receive_response(
    scope: &Scope<'_>,
    session: Object<'_>,
    request: &ServedRequest,
    output: Vec<u8>,
) -> Result<(), ExnThrown> {
    let mut response = Response::default();
    {
        let mut client = request.client.borrow_mut();
        if client.feed(output).is_err() {
            response.failed = true;
        }
        while let Some(event) = client.receive() {
            match event {
                Event::Headers {
                    category,
                    flags,
                    headers,
                    ..
                } => {
                    let ends = flags & flag::END_STREAM != 0;
                    let mut headers = headers;
                    if ends && category != Category::Headers && !request.head {
                        if let Some((rest, trailers)) = grpc_status_response(&headers) {
                            headers = rest;
                            response.trailers = trailers;
                        }
                    }
                    match response_head(&headers) {
                        Some(head) => response.head = Some(head),
                        None if category == Category::Headers && ends => {
                            response.trailers = headers.iter().map(trailer).collect();
                        }
                        None => {}
                    }
                    response.ended |= ends;
                }
                Event::Data { bytes, .. } => {
                    if response.body.is_empty() {
                        response.body = bytes;
                    } else if js::typedarray::try_append(&mut response.body, &bytes).is_err() {
                        response.failed = true;
                    }
                }
                Event::End { .. } => response.ended = true,
                Event::Closed { .. } => {
                    request.closed.set(true);
                    response.failed |= !response.ended;
                }
                Event::Error { .. } => response.failed = true,
                _ => {}
            }
        }
    }
    pass_on(scope, session, request, response)?;
    if session::state_of(scope, session)?.data().detached {
        return Ok(());
    }
    send(scope, session, request)
}

/// Pass `response` to the host.
fn pass_on(
    scope: &Scope<'_>,
    session: Object<'_>,
    request: &ServedRequest,
    response: Response,
) -> Result<(), ExnThrown> {
    let state = session::state_of(scope, session)?;
    let socket = state.data().socket.get(scope);
    let Some(socket) = socket.and_then(|socket| socket.cast::<HostSocket>().ok()) else {
        return Ok(());
    };
    if request.finished.get() {
        return Ok(());
    }
    if response.failed && !response.ended {
        return abort_response(scope, session, request);
    }
    if response.head.is_none() && response.body.is_empty() && !response.ended {
        return Ok(());
    }
    if let Some((status, mut headers)) = response.head {
        if !response.ended && !headers.contains("trailer") {
            // HTTP/1 hosts only send trailers that the headers announce.
            let names = match session::find_stream(scope, &state, request.id) {
                Some(stream) => compat::trailer_names(scope, stream)?,
                None => Vec::new(),
            };
            if !names.is_empty() {
                headers.append("trailer", &names.join(", "));
            }
        }
        served::set_head(socket, (status, headers));
        // The socket is corked for an immediate, so that a body that ends before that is sent with a
        // fixed length.
        if !response.ended {
            host_socket::cork(socket);
            js::jobs::queue_native_tick(scope, send_queued, session, &[])?;
        }
    }
    let length = response.body.len();
    let mut callback = None;
    if response.ended {
        request.finished.set(true);
        served::set_last(socket, response.trailers);
        let written = Function::new_callback(scope, c"", 1, response_written, session)?;
        callback = Some(written.to_jsval_throwing(scope)?);
    }
    if served::write(scope, socket, response.body, callback)? {
        let mut client = request.client.borrow_mut();
        client.consumed(request.id, length + request.unconsumed.take());
    } else {
        request.unconsumed.set(request.unconsumed.get() + length);
    }
    Ok(())
}

/// Abort the response unless it ended. The host responds with a 500 if the response didn't start, and
/// reports the body as incomplete otherwise.
fn abort_response(
    scope: &Scope<'_>,
    session: Object<'_>,
    request: &ServedRequest,
) -> Result<(), ExnThrown> {
    if request.finished.replace(true) {
        return Ok(());
    }
    match host_socket_of(scope, session)? {
        Some(socket) => served::destroy(scope, socket, None),
        None => Ok(()),
    }
}

/// `session`, which served `request`, was detached from its socket: abort the response if it didn't
/// end, and close the socket if the host took the end of the response already.
pub(super) fn detached(
    scope: &Scope<'_>,
    session: Object<'_>,
    request: &ServedRequest,
) -> Result<(), ExnThrown> {
    abort_response(scope, session, request)?;
    if request.written.replace(false) {
        schedule_close(scope, session)?;
    }
    Ok(())
}

/// The tick callback that sends the frames queued since the response's headers, whose payload is
/// the session. The trailers, for which the end of the body waits, follow in an immediate.
fn send_queued(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = js::function::cast_payload::<js::Object>(scope, payload);
    connection::send_pending(scope, session, false)?;
    let release = crate::support::shared_function(scope, release_head, 1)?;
    crate::timers::create_immediate(
        scope,
        release.to_jsval_throwing(scope)?,
        &[session.to_jsval_throwing(scope)?],
    )?;
    Ok(undefined())
}

/// The immediate of [`send_queued`], whose argument is the session: pass the response's headers and
/// the frames sent since then to the host.
fn release_head(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Ok(session) = Object::from_value(scope, args.get(0)) {
        connection::send_pending(scope, session, true)?;
        if let Some(socket) = host_socket_of(scope, session)? {
            host_socket::uncork(scope, socket)?;
        }
    }
    Ok(undefined())
}

/// The socket that `session` has or had.
fn host_socket_of<'r>(
    scope: &'r Scope<'_>,
    session: Object<'_>,
) -> Result<Option<HostSocket<'r>>, ExnThrown> {
    let state = session::state_of(scope, session)?;
    let data = state.data();
    let socket = data
        .socket
        .get(scope)
        .or_else(|| data.former_socket.get(scope));
    Ok(socket.and_then(|socket| socket.cast::<HostSocket>().ok()))
}

/// The callback of the write of the end of the response, whose payload is the session.
fn response_written(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = js::function::cast_payload::<js::Object>(scope, payload);
    let Some(request) = request_of(scope, session)? else {
        // The session was detached already.
        schedule_close(scope, session)?;
        return Ok(undefined());
    };
    request.written.set(true);
    if !request.closed.get() {
        // Nothing resumes a body that code paused and doesn't use anymore, and the client can't end
        // the connection as it does without a host.
        let stream = session::find_stream(scope, &session::state_of(scope, session)?, request.id);
        if let Some(stream) = stream {
            if stream::is_abandoned(scope, stream)? {
                Function::call_by_name(scope, stream.handle(), c"close", js::function::EmptyArgs)?;
            }
        }
    }
    close_if_done(scope, session, &request)?;
    Ok(undefined())
}

/// Close the socket if the response was written and the stream closed, once the immediates in which
/// the server's stream closes ran.
fn close_if_done(
    scope: &Scope<'_>,
    session: Object<'_>,
    request: &ServedRequest,
) -> Result<(), ExnThrown> {
    if request.closed.get() && request.written.replace(false) {
        schedule_close(scope, session)?;
    }
    Ok(())
}

/// Close the socket of `session` in an immediate.
fn schedule_close(scope: &Scope<'_>, session: Object<'_>) -> Result<(), ExnThrown> {
    let close = crate::support::shared_function(scope, close_socket, 1)?;
    crate::timers::create_immediate(
        scope,
        close.to_jsval_throwing(scope)?,
        &[session.to_jsval_throwing(scope)?],
    )?;
    Ok(())
}

/// The immediate of [`schedule_close`], whose argument is the session.
fn close_socket(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let Ok(session) = Object::from_value(scope, args.get(0)) else {
        return Ok(undefined());
    };
    if let Some(socket) = host_socket_of(scope, session)? {
        served::close(scope, socket)?;
    }
    Ok(undefined())
}
