// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The compatibility API: the requests and responses that servers emit `request` with, which have
//! the interface of those of `node:http`. It is ported from Node.js's
//! `lib/internal/http2/compat.js`.

use std::cell::Cell;

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::{Callback, CallbackArgs};
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::errors;
use super::headers;
use super::stream;
use crate::errors::{validate_function, validate_string, ErrorKind, NodeError, Thrown};
use crate::stream::state::{ReadableSide, StreamState, StreamStateImpl, R};
use crate::support::{this_object, to_int32};

js::instance_local! {
    /// Whether the warnings about status messages and `connection` headers were emitted.
    static STATUS_MESSAGE_WARNED: Cell<bool> = const { Cell::new(false) };
    static CONNECTION_HEADER_WARNED: Cell<bool> = const { Cell::new(false) };
}

/// The state of an `Http2ServerRequest`.
#[core_runtime::jsclass(hidden, extends = StreamState)]
pub(crate) struct RequestState {
    parent: StreamStateImpl,
    stream: Option<Heap<js::object::Object>>,
    headers: Heap<Value>,
    raw_headers: Heap<Value>,
    trailers: Option<Heap<js::object::Object>>,
    raw_trailers: Option<Heap<js::object::Object>>,
    #[no_trace]
    closed: bool,
    #[no_trace]
    did_read: bool,
    #[no_trace]
    aborted: bool,
}

#[core_runtime::jsmethods]
impl RequestState {}

/// The state of an `Http2ServerResponse`.
#[core_runtime::jsclass(hidden)]
pub(crate) struct ResponseState {
    stream: Option<Heap<js::object::Object>>,
    headers: Option<Heap<js::object::Object>>,
    trailers: Option<Heap<js::object::Object>>,
    #[no_trace]
    closed: bool,
    #[no_trace]
    ending: bool,
    #[no_trace]
    destroyed: bool,
    #[no_trace]
    head_request: bool,
    #[no_trace]
    omit_date: bool,
    /// The value of `statusCode`, which `writeHead` sets to its argument.
    status_code: Heap<Value>,
}

#[core_runtime::jsmethods]
impl ResponseState {}

/// The object in a field that the constructor sets, or a `TypeError` if a subclass didn't call it.
fn set_field<'s>(object: Option<Object<'s>>, scope: &Scope<'_>) -> Result<Object<'s>, ExnThrown> {
    object.ok_or_else(|| {
        js::error::TypeError("the constructor of the super class wasn't called".into()).throw(scope)
    })
}

/// `body` of the constructor of a class with the `this` that listeners get, a stream.
type Listener = (
    &'static std::ffi::CStr,
    &'static std::ffi::CStr,
    Callback,
    u32,
);

/// Add `listeners`, given as events, function names, bodies and numbers of arguments, to `emitter`.
fn add_listeners(
    scope: &Scope<'_>,
    emitter: Object<'_>,
    listeners: &[Listener],
) -> Result<(), ExnThrown> {
    for &(event, name, body, nargs) in listeners {
        let listener = crate::support::shared_named_function(scope, body, name, nargs)?;
        crate::events::listen(scope, emitter, c"on", event, listener)?;
    }
    Ok(())
}

fn call<'s>(
    scope: &'s Scope<'_>,
    object: Object<'_>,
    method: &'static std::ffi::CStr,
) -> Result<HandleValue<'s>, ExnThrown> {
    Function::call_by_name(scope, object.handle(), method, js::function::EmptyArgs)
}

/// The request of the stream that is the `this` of a listener, until it closed.
fn request_of<'s>(
    scope: &'s Scope<'_>,
    args: &CallbackArgs<'_>,
) -> Result<Option<Object<'s>>, ExnThrown> {
    let stream = this_object(scope, args)?;
    let request = stream::state_of(scope, stream)?.data().request.get(scope);
    Ok(request)
}

/// The response of the stream that is the `this` of a listener, until it closed.
fn response_of<'s>(
    scope: &'s Scope<'_>,
    args: &CallbackArgs<'_>,
) -> Result<Option<Object<'s>>, ExnThrown> {
    let stream = this_object(scope, args)?;
    let response = stream::state_of(scope, stream)?.data().response.get(scope);
    Ok(response)
}

fn on_stream_data(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Some(request) = request_of(scope, &args)? {
        let more = Function::call_by_name(scope, request.handle(), c"push", &[args.get(0)])?;
        if !js::conversion::to_boolean(more) {
            call(scope, this_object(scope, &args)?, c"pause")?;
        }
    }
    Ok(js::value::undefined())
}

fn on_stream_trailers(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let Some(request) = request_of(scope, &args)? else {
        return Ok(js::value::undefined());
    };
    let state = request_class::state_of(scope, request)?;
    let (trailers, raw) = {
        let data = state.data();
        (data.trailers.get(scope), data.raw_trailers.get(scope))
    };
    let (trailers, raw) = (set_field(trailers, scope)?, set_field(raw, scope)?);
    trailers.assign(scope, Object::from_jsval_throwing(scope, args.get(0), ())?)?;
    let raw = raw.cast::<js::Array>().map_err(|_| ExnThrown)?;
    for item in crate::support::list_from_array_like(scope, args.get(2))? {
        raw.push(scope, item)?;
    }
    Ok(js::value::undefined())
}

fn on_stream_end(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Some(request) = request_of(scope, &args)? {
        Function::call_by_name(scope, request.handle(), c"push", &[HandleValue::null()])?;
    }
    Ok(js::value::undefined())
}

/// The `error` listener of streams, which ignores errors, since requests and responses don't emit
/// those of their streams, and the `aborted` listener of the streams of responses.
fn ignore(
    _scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    Ok(js::value::undefined())
}

fn on_stream_aborted(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Some(request) = request_of(scope, &args)? {
        let state = request_class::state_of(scope, request)?;
        if !state.data().closed {
            state.data_mut().aborted = true;
            crate::events::emit(scope, request, c"aborted", &[])?;
        }
    }
    Ok(js::value::undefined())
}

fn on_stream_close_request(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let Some(request) = request_of(scope, &args)? else {
        return Ok(js::value::undefined());
    };
    let did_read = {
        let state = request_class::state_of(scope, request)?;
        let mut data = state.data_mut();
        data.closed = true;
        data.did_read
    };
    Function::call_by_name(scope, request.handle(), c"push", &[HandleValue::null()])?;
    // Data that nothing reads is dropped, as in HTTP/1.
    if !did_read && !ReadableSide::of(scope, request)?.has(R::RESUME_SCHEDULED) {
        call(scope, request, c"resume")?;
    }
    {
        let state = stream::state_of(scope, this_object(scope, &args)?)?;
        let mut data = state.data_mut();
        data.proxy = None;
        data.request = None;
    }
    crate::events::emit(scope, request, c"close", &[])?;
    Ok(js::value::undefined())
}

fn on_stream_timeout_request(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Some(request) = request_of(scope, &args)? {
        crate::events::emit(scope, request, c"timeout", &[])?;
    }
    Ok(js::value::undefined())
}

fn on_stream_timeout_response(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Some(response) = response_of(scope, &args)? {
        crate::events::emit(scope, response, c"timeout", &[])?;
    }
    Ok(js::value::undefined())
}

/// The stream of the request that is the `this` of a listener or an accessor.
fn stream_of_request<'s>(
    scope: &'s Scope<'_>,
    args: &CallbackArgs<'_>,
) -> Result<Object<'s>, ExnThrown> {
    let request = this_object(scope, args)?;
    let stream = request_class::state_of(scope, request)?
        .data()
        .stream
        .get(scope);
    set_field(stream, scope)
}

fn on_request_pause(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    call(scope, stream_of_request(scope, &args)?, c"pause")?;
    Ok(js::value::undefined())
}

fn on_request_resume(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    call(scope, stream_of_request(scope, &args)?, c"resume")?;
    Ok(js::value::undefined())
}

/// The tick that resumes the stream that is its payload.
fn resume_stream(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = js::function::cast_payload::<js::Object>(scope, payload);
    call(scope, stream, c"resume")?;
    Ok(js::value::undefined())
}

/// The value of `socket` for a request or response of `stream`.
fn socket_proxy(scope: &Scope<'_>, stream: Object<'_>) -> Result<Value, ExnThrown> {
    let state = stream::state_of(scope, stream)?;
    let proxy = state.data().proxy.get(scope);
    let proxy = match proxy {
        Some(proxy) => proxy,
        None => {
            let proxy = super::proxy::stream_socket(scope, stream)?;
            state.data_mut().proxy = Some(Heap::from(proxy));
            proxy
        }
    };
    proxy.to_jsval_raw_throwing(scope)
}

fn request_state<'s>(
    scope: &'s Scope<'_>,
    args: &CallbackArgs<'_>,
) -> Result<RequestState<'s>, ExnThrown> {
    request_class::state_of(scope, this_object(scope, args)?)
}

fn get_request_aborted(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let aborted = request_state(scope, &args)?.data().aborted;
    Ok(js::value::from_bool(aborted))
}

fn get_complete(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let request = this_object(scope, &args)?;
    let done = {
        let state = request_class::state_of(scope, request)?;
        let data = state.data();
        data.aborted || data.closed
    };
    let complete = done
        || ReadableSide::of(scope, request)?.has(R::END_EMITTED)
        || stream::is_destroyed(
            scope,
            &stream::state_of(scope, stream_of_request(scope, &args)?)?,
        );
    Ok(js::value::from_bool(complete))
}

fn get_request_stream(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    stream_of_request(scope, &args)?.to_jsval_raw_throwing(scope)
}

fn get_headers(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let headers = request_state(scope, &args)?.data().headers.get(scope);
    Ok(headers.get())
}

fn get_raw_headers(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let headers = request_state(scope, &args)?.data().raw_headers.get(scope);
    Ok(headers.get())
}

fn get_trailers(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let trailers = request_state(scope, &args)?.data().trailers.get(scope);
    set_field(trailers, scope)?.to_jsval_raw_throwing(scope)
}

fn get_raw_trailers(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let trailers = request_state(scope, &args)?.data().raw_trailers.get(scope);
    set_field(trailers, scope)?.to_jsval_raw_throwing(scope)
}

fn get_http_version_major(
    _scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    Ok(js::value::from_i32(2))
}

fn get_http_version_minor(
    _scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    Ok(js::value::from_i32(0))
}

fn get_http_version(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    Ok(js::class::get_or_init_atom(scope, c"2.0")?.get())
}

fn get_request_socket(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    socket_proxy(scope, stream_of_request(scope, &args)?)
}

/// `connection` of requests and responses: their `socket`.
fn get_connection(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = this_object(scope, &args)?.get_property(scope, c"socket")?;
    Ok(socket.get())
}

/// The headers of the request that is the `this` of an accessor.
fn request_headers<'s>(
    scope: &'s Scope<'_>,
    args: &CallbackArgs<'_>,
) -> Result<Object<'s>, ExnThrown> {
    let headers = request_state(scope, args)?.data().headers.get(scope);
    Object::from_jsval_throwing(scope, headers, ())
}

fn get_method(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let headers = request_headers(scope, &args)?;
    Ok(headers.get_property(scope, c":method")?.get())
}

fn set_method(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let method = args.get(0);
    let text = validate_string(scope, method, "method").map_err(|error| error.throw(scope))?;
    if text.trim().is_empty() {
        let error = NodeError::invalid_arg_value(scope, "method", method, "is invalid");
        return Err(error.throw(scope));
    }
    request_headers(scope, &args)?.set_property(scope, c":method", method)?;
    Ok(js::value::undefined())
}

fn get_authority(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let headers = request_headers(scope, &args)?;
    Ok(headers::authority(scope, headers)?.get())
}

fn get_scheme(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let headers = request_headers(scope, &args)?;
    Ok(headers.get_property(scope, c":scheme")?.get())
}

fn get_url(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let headers = request_headers(scope, &args)?;
    Ok(headers.get_property(scope, c":path")?.get())
}

fn set_url(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    request_headers(scope, &args)?.set_property(scope, c":path", args.get(0))?;
    Ok(js::value::undefined())
}

#[core_runtime::jsfunction_class(
    name = "Http2ServerRequest",
    extends = "crate::stream::readable_class",
    state = "RequestState",
    invalid_this = "crate::errors::invalid_this",
    class_syntax
)]
pub mod request_class {
    use super::*;

    /// <https://nodejs.org/api/http2.html#class-http2http2serverrequest>: the request of `stream`
    /// with `headers`.
    #[constructor(length = 4)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        stream: HandleValue<'_>,
        headers: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
        raw_headers: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let stream = Object::from_jsval_throwing(scope, stream, ())?;
        let stream_options = Object::new_plain(scope)?;
        stream_options.set_property(scope, c"autoDestroy", false)?;
        if let Some(options) = options.and_then(|options| Object::from_value(scope, options).ok()) {
            stream_options.assign(scope, options)?;
        }
        let stream_options = stream_options.to_jsval_throwing(scope)?;
        crate::stream::readable_class::init(scope, this, Some(stream_options))?;
        let trailers = Object::new_plain(scope)?;
        let raw_trailers = js::Array::new(scope, 0)?;
        {
            let state = state_of(scope, this)?;
            let mut data = state.data_mut();
            data.stream = Some(Heap::from(stream));
            data.headers = Heap::from(headers.get());
            let raw_headers = raw_headers.unwrap_or(HandleValue::undefined());
            data.raw_headers = Heap::from(raw_headers.get());
            data.trailers = Some(Heap::from(trailers));
            data.raw_trailers = Some(Heap::from(*raw_trailers));
        }
        {
            let state = stream::state_of(scope, stream)?;
            let mut data = state.data_mut();
            data.proxy = None;
            data.request = Some(Heap::from(this));
        }
        let on_aborted = super::on_stream_aborted as Callback;
        super::add_listeners(
            scope,
            stream,
            &[
                (
                    c"trailers",
                    c"onStreamTrailers",
                    super::on_stream_trailers,
                    3,
                ),
                (c"end", c"onStreamEnd", super::on_stream_end, 0),
                (c"error", c"onStreamError", super::ignore, 1),
                (c"aborted", c"onStreamAbortedRequest", on_aborted, 0),
                (
                    c"close",
                    c"onStreamCloseRequest",
                    super::on_stream_close_request,
                    0,
                ),
                (
                    c"timeout",
                    c"onStreamTimeoutRequest",
                    super::on_stream_timeout_request,
                    0,
                ),
            ],
        )?;
        super::add_listeners(
            scope,
            this,
            &[
                (c"pause", c"onRequestPause", super::on_request_pause, 0),
                (c"resume", c"onRequestResume", super::on_request_resume, 0),
            ],
        )?;
        Ok(())
    }

    #[method(name = "_read", length = 1)]
    pub fn read_impl(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        let stream = state.data().stream.get(scope);
        let stream = super::set_field(stream, scope)?;
        let did_read = std::mem::replace(&mut state.data_mut().did_read, true);
        if did_read {
            return js::jobs::queue_native_tick(scope, super::resume_stream, stream, &[]);
        }
        let listener = (
            c"data",
            c"onStreamData",
            super::on_stream_data as Callback,
            1,
        );
        super::add_listeners(scope, stream, &[listener])
    }

    /// <https://nodejs.org/api/http2.html#requestsettimeoutmsecs-callback>
    #[method(length = 2)]
    pub fn set_timeout<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        msecs: HandleValue<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        let (closed, stream) = {
            let state = state_of(scope, this)?;
            let data = state.data();
            (data.closed, data.stream.get(scope))
        };
        if !closed {
            let stream = super::set_field(stream, scope)?;
            let args = [msecs, callback.unwrap_or(HandleValue::undefined())];
            Function::call_by_name(scope, stream.handle(), c"setTimeout", &args)?;
        }
        Ok(this)
    }

    /// Define the accessors.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        let accessors: [(&'static std::ffi::CStr, Callback, Option<Callback>); 16] = [
            (c"aborted", super::get_request_aborted, None),
            (c"complete", super::get_complete, None),
            (c"stream", super::get_request_stream, None),
            (c"headers", super::get_headers, None),
            (c"rawHeaders", super::get_raw_headers, None),
            (c"trailers", super::get_trailers, None),
            (c"rawTrailers", super::get_raw_trailers, None),
            (c"httpVersionMajor", super::get_http_version_major, None),
            (c"httpVersionMinor", super::get_http_version_minor, None),
            (c"httpVersion", super::get_http_version, None),
            (c"socket", super::get_request_socket, None),
            (c"connection", super::get_connection, None),
            (c"method", super::get_method, Some(super::set_method)),
            (c"authority", super::get_authority, None),
            (c"scheme", super::get_scheme, None),
            (c"url", super::get_url, Some(super::set_url)),
        ];
        for (name, getter, setter) in accessors {
            crate::stream::accessor(scope, proto, name, getter, setter)?;
        }
        Ok(())
    }
}

/// Emit the warning that HTTP/2 has no status messages, once.
fn warn_status_message(scope: &Scope<'_>) -> Result<(), ExnThrown> {
    if STATUS_MESSAGE_WARNED.with(|warned| warned.replace(true)) {
        return Ok(());
    }
    let message = "Status message is not supported by HTTP/2 (RFC7540 8.1.2.4)";
    crate::process::emit_warning(scope, message, "UnsupportedWarning")
}

/// The lowercase name of the header `name`, without the spaces around it.
fn header_name(scope: &Scope<'_>, name: HandleValue<'_>) -> Result<String, Thrown> {
    Ok(validate_string(scope, name, "name")?.trim().to_lowercase())
}

/// `ERR_INVALID_HTTP_TOKEN` for the header name `name`.
fn invalid_name(name: &str) -> NodeError {
    super::headers::invalid_token(name)
}

/// Check that the header `name` can be set to `value`. Returns `false` for a `connection` header,
/// which is left out, after a warning.
fn check_header(scope: &Scope<'_>, name: &str, value: HandleValue<'_>) -> Result<bool, Thrown> {
    if name.is_empty() || name.contains(' ') {
        return Err(invalid_name(name).into());
    }
    if matches!(
        name,
        ":status" | ":method" | ":path" | ":authority" | ":scheme"
    ) {
        return Err(NodeError::new(
            ErrorKind::TypeError,
            "ERR_HTTP2_PSEUDOHEADER_NOT_ALLOWED",
            "Cannot set HTTP/2 pseudo-headers",
        )
        .into());
    }
    if value.is_null_or_undefined() {
        let value = if value.is_null() { "null" } else { "undefined" };
        return Err(NodeError::new(
            ErrorKind::TypeError,
            "ERR_HTTP2_INVALID_HEADER_VALUE",
            format!("Invalid value \"{value}\" for header \"{name}\""),
        )
        .into());
    }
    if name != "connection" || crate::support::is_str(scope, value, c"trailers")? {
        return Ok(true);
    }
    if !CONNECTION_HEADER_WARNED.with(|warned| warned.replace(true)) {
        crate::process::emit_warning(
            scope,
            "The provided connection header is not valid, the value will be dropped from the \
             header and will never be in use.",
            "UnsupportedWarning",
        )?;
    }
    Ok(false)
}

/// Check the name of a header that [`check_header`] accepted. A response is destroyed because of
/// an invalid name.
fn check_token(scope: &Scope<'_>, response: Object<'_>, name: &str) -> Result<(), Thrown> {
    if name.starts_with(':') {
        headers::validate_pseudo_header(name, headers::Pseudo::Any)?;
    } else if !web_fetch::algorithms::is_header_name(name) {
        let error = invalid_name(name).to_value(scope)?;
        Function::call_by_name(scope, response.handle(), c"destroy", &[error])?;
    }
    Ok(())
}

/// The stream and the headers of `response`.
fn response_parts<'s>(
    scope: &'s Scope<'_>,
    response: Object<'s>,
) -> Result<(ResponseState<'s>, Object<'s>, Object<'s>), ExnThrown> {
    let state = response_class::state_of(scope, response)?;
    let (stream, headers) = {
        let data = state.data();
        (data.stream.get(scope), data.headers.get(scope))
    };
    Ok((state, set_field(stream, scope)?, set_field(headers, scope)?))
}

/// The stream and the headers of `response`, or `ERR_HTTP2_HEADERS_SENT` if the headers were sent.
fn unsent_parts<'s>(
    scope: &'s Scope<'_>,
    response: Object<'s>,
) -> Result<(ResponseState<'s>, Object<'s>), Thrown> {
    let (state, stream, headers) = response_parts(scope, response)?;
    if stream::state_of(scope, stream)?.data().headers_sent {
        return Err(errors::headers_sent().into());
    }
    Ok((state, headers))
}

/// Set the header `name` of `response` to `value`.
fn set_header(
    scope: &Scope<'_>,
    response: Object<'_>,
    name: &str,
    value: HandleValue<'_>,
) -> Result<(), Thrown> {
    let name = name.trim().to_lowercase();
    if check_header(scope, &name, value)? {
        check_token(scope, response, &name)?;
        let (_, _, headers) = response_parts(scope, response)?;
        let id = crate::support::property_key(scope, &name)?;
        headers.set_property_by_id(scope, id, value)?;
    }
    Ok(())
}

/// Add `value`, or its elements if it is an array, to the values of the header `name` of
/// `response`.
fn append_header(
    scope: &Scope<'_>,
    response: Object<'_>,
    name: &str,
    value: HandleValue<'_>,
) -> Result<(), Thrown> {
    let name = name.trim().to_lowercase();
    if !check_header(scope, &name, value)? {
        return Ok(());
    }
    check_token(scope, response, &name)?;
    let (_, _, headers) = response_parts(scope, response)?;
    let id = crate::support::property_key(scope, &name)?;
    let existing = headers.get_property_by_id(scope, id)?;
    if !js::conversion::to_boolean(existing) {
        headers.set_property_by_id(scope, id, value)?;
        return Ok(());
    }
    let mut values = match crate::support::array_elements(scope, existing)? {
        Some(values) => values,
        None => vec![existing],
    };
    match crate::support::array_elements(scope, value)? {
        Some(added) => values.extend(added),
        None => values.push(scope.root_value(value.get())),
    }
    let values = js::Array::with_contents(scope, &values)?;
    headers.set_property_by_id(scope, id, *values)?;
    Ok(())
}

/// The names and values of `headers`, an array of alternating names and values, or of pairs of
/// them. `None` if a value is missing.
#[allow(clippy::type_complexity)]
fn header_pairs<'s>(
    scope: &'s Scope<'_>,
    headers: Vec<HandleValue<'s>>,
) -> Result<Option<Vec<(HandleValue<'s>, HandleValue<'s>)>>, ExnThrown> {
    let undefined = HandleValue::undefined();
    let nested = match headers.first() {
        Some(first) => js::Array::as_array_or_array_proxy(scope, *first)?.is_some(),
        None => false,
    };
    if !nested {
        return Ok((headers.len() % 2 == 0).then(|| {
            headers
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| (pair[0], pair[1]))
                .collect()
        }));
    }
    let mut pairs = Vec::with_capacity(headers.len());
    for pair in headers {
        let pair = crate::support::list_from_array_like(scope, pair)?;
        pairs.push((
            pair.first().copied().unwrap_or(undefined),
            pair.get(1).copied().unwrap_or(undefined),
        ));
    }
    Ok(Some(pairs))
}

fn on_stream_drain(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Some(response) = response_of(scope, &args)? {
        crate::events::emit(scope, response, c"drain", &[])?;
    }
    Ok(js::value::undefined())
}

/// The names of the trailers set so far on the response of `stream`, if it has one.
pub(super) fn trailer_names(
    scope: &Scope<'_>,
    stream: Object<'_>,
) -> Result<Vec<String>, ExnThrown> {
    let Some(response) = stream::state_of(scope, stream)?.data().response.get(scope) else {
        return Ok(Vec::new());
    };
    let trailers = response_class::state_of(scope, response)?
        .data()
        .trailers
        .get(scope);
    set_field(trailers, scope)?
        .own_enumerable_keys(scope)?
        .into_iter()
        .map(|name| String::from_jsval_throwing(scope, name, ()))
        .collect()
}

fn on_stream_wants_trailers(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Some(response) = response_of(scope, &args)? {
        let state = response_class::state_of(scope, response)?;
        let trailers = state.data().trailers.get(scope);
        let trailers = set_field(trailers, scope)?;
        let stream = this_object(scope, &args)?;
        Function::call_by_name(scope, stream.handle(), c"sendTrailers", &[trailers])?;
    }
    Ok(js::value::undefined())
}

fn on_stream_close_response(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    response_closed(scope, this_object(scope, &args)?)?;
    Ok(js::value::undefined())
}

/// `stream` closed: emit `finish` and `close` on its response.
fn response_closed(scope: &Scope<'_>, stream: Object<'_>) -> Result<(), ExnThrown> {
    let stream_state = stream::state_of(scope, stream)?;
    let (response, head_request) = {
        let data = stream_state.data();
        (data.response.get(scope), data.head_request)
    };
    let Some(response) = response else {
        return Ok(());
    };
    {
        let state = response_class::state_of(scope, response)?;
        let mut data = state.data_mut();
        if data.head_request != head_request {
            return Ok(());
        }
        data.closed = true;
    }
    stream_state.data_mut().proxy = None;
    let listener = crate::support::shared_named_function(
        scope,
        on_stream_wants_trailers,
        c"onStreamTrailersReady",
        0,
    )?;
    crate::events::listen(scope, stream, c"removeListener", c"wantTrailers", listener)?;
    stream_state.data_mut().response = None;
    crate::events::emit(scope, response, c"finish", &[])?;
    crate::events::emit(scope, response, c"close", &[])?;
    Ok(())
}

fn response_state<'s>(
    scope: &'s Scope<'_>,
    args: &CallbackArgs<'_>,
) -> Result<ResponseState<'s>, ExnThrown> {
    response_class::state_of(scope, this_object(scope, args)?)
}

fn get_ending(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let ending = response_state(scope, &args)?.data().ending;
    Ok(js::value::from_bool(ending))
}

fn get_response_socket(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let (state, stream, _) = response_parts(scope, this_object(scope, &args)?)?;
    if state.data().closed {
        return Ok(js::value::undefined());
    }
    socket_proxy(scope, stream)
}

fn get_response_stream(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let (_, stream, _) = response_parts(scope, this_object(scope, &args)?)?;
    stream.to_jsval_raw_throwing(scope)
}

/// The property `name` of the stream of the response that is the `this` of an accessor.
fn stream_property(
    scope: &Scope<'_>,
    args: &CallbackArgs<'_>,
    name: &'static std::ffi::CStr,
) -> Result<Value, ExnThrown> {
    let (_, stream, _) = response_parts(scope, this_object(scope, args)?)?;
    Ok(stream.get_property(scope, name)?.get())
}

/// Define accessors that read the property of the same name of a response's stream.
macro_rules! stream_accessors {
    ($($function:ident: $name:literal,)*) => {
        $(
            fn $function(
                scope: &Scope<'_>,
                args: CallbackArgs<'_>,
                _payload: HandleValue,
            ) -> Result<Value, ExnThrown> {
                stream_property(scope, &args, $name)
            }
        )*
    };
}

stream_accessors! {
    get_headers_sent: c"headersSent",
    get_writable_corked: c"writableCorked",
    get_writable_high_water_mark: c"writableHighWaterMark",
    get_writable_object_mode: c"writableObjectMode",
    get_writable_finished: c"writableFinished",
    get_writable_length: c"writableLength",
    get_writable_need_drain: c"writableNeedDrain",
}

fn get_send_date(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let omit = response_state(scope, &args)?.data().omit_date;
    Ok(js::value::from_bool(!omit))
}

fn set_send_date(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let send = js::conversion::to_boolean(args.get(0));
    response_state(scope, &args)?.data_mut().omit_date = !send;
    Ok(js::value::undefined())
}

fn get_status_code(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let status = response_state(scope, &args)?.data().status_code.get(scope);
    Ok(status.get())
}

fn set_status_code(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let status = to_int32(f64::from_jsval_throwing(scope, args.get(0), ())?);
    if (100..200).contains(&status) {
        return Err(NodeError::new(
            ErrorKind::RangeError,
            "ERR_HTTP2_INFO_STATUS_NOT_ALLOWED",
            "Informational status codes cannot be used",
        )
        .throw(scope));
    }
    if !(100..=599).contains(&status) {
        return Err(errors::status_invalid(f64::from(status)).throw(scope));
    }
    let state = response_state(scope, &args)?;
    state.data_mut().status_code = Heap::from(js::value::from_i32(status));
    Ok(js::value::undefined())
}

fn get_status_message(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    warn_status_message(scope)?;
    "".to_jsval_raw_throwing(scope)
}

fn set_status_message(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    warn_status_message(scope)?;
    Ok(js::value::undefined())
}

/// Start the response with its status and headers.
fn begin_send(scope: &Scope<'_>, response: Object<'_>) -> Result<(), ExnThrown> {
    let (state, stream, headers) = response_parts(scope, response)?;
    let (status, ending, omit_date) = {
        let data = state.data();
        (data.status_code.get(scope), data.ending, data.omit_date)
    };
    headers.set_property(scope, c":status", status)?;
    let options = Object::new_plain(scope)?;
    options.set_property(scope, c"endStream", ending)?;
    options.set_property(scope, c"waitForTrailers", true)?;
    options.set_property(scope, c"sendDate", !omit_date)?;
    Function::call_by_name(scope, stream.handle(), c"respond", &[headers, options])?;
    Ok(())
}

/// Call `response.writeHead` with the response's status.
fn write_default_head(scope: &Scope<'_>, response: Object<'_>) -> Result<(), ExnThrown> {
    let status = response_class::state_of(scope, response)?
        .data()
        .status_code
        .get(scope);
    Function::call_by_name(scope, response.handle(), c"writeHead", &[status])?;
    Ok(())
}

/// The callback of `createPushResponse` for `pushStream`, whose payload is the given callback.
fn pushed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let undefined = HandleValue::undefined();
    if js::conversion::to_boolean(args.get(0)) {
        Function::call(scope, undefined, payload, &[args.get(0)])?;
        return Ok(js::value::undefined());
    }
    let class = response_class::class_constructor(scope)?;
    let response = Function::construct(scope, class, &[args.get(1)])?;
    let args = [HandleValue::null(), response.to_jsval_throwing(scope)?];
    Function::call(scope, undefined, payload, &args)?;
    Ok(js::value::undefined())
}

#[core_runtime::jsfunction_class(
    name = "Http2ServerResponse",
    extends = "crate::stream::stream_class",
    state = "ResponseState",
    invalid_this = "crate::errors::invalid_this",
    class_syntax
)]
pub mod response_class {
    use super::*;

    /// <https://nodejs.org/api/http2.html#class-http2http2serverresponse>: the response of
    /// `stream`.
    #[constructor(length = 2)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        stream: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let stream = Object::from_jsval_throwing(scope, stream, ())?;
        crate::stream::stream_class::init(scope, this, options)?;
        let headers = Object::new_with_null_prototype(scope)?;
        let trailers = Object::new_with_null_prototype(scope)?;
        {
            let state = state_of(scope, this)?;
            let mut data = state.data_mut();
            data.stream = Some(Heap::from(stream));
            data.headers = Some(Heap::from(headers));
            data.trailers = Some(Heap::from(trailers));
            data.status_code = Heap::from(js::value::from_i32(200));
        }
        let request = {
            let state = stream::state_of(scope, stream)?;
            let mut data = state.data_mut();
            data.proxy = None;
            data.response = Some(Heap::from(this));
            data.request.get(scope)
        };
        this.set_property(scope, c"writable", true)?;
        match request {
            Some(request) => this.set_property(scope, c"req", request)?,
            None => this.set_property(scope, c"req", HandleValue::null())?,
        }
        let on_close = super::on_stream_close_response as Callback;
        super::add_listeners(
            scope,
            stream,
            &[
                (c"drain", c"onStreamDrain", super::on_stream_drain, 0),
                (c"aborted", c"onStreamAbortedResponse", super::ignore, 0),
                (c"close", c"onStreamCloseResponse", on_close, 0),
                (
                    c"wantTrailers",
                    c"onStreamTrailersReady",
                    super::on_stream_wants_trailers,
                    0,
                ),
                (
                    c"timeout",
                    c"onStreamTimeoutResponse",
                    super::on_stream_timeout_response,
                    0,
                ),
            ],
        )?;
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#responsesettrailername-value>
    pub fn set_trailer(
        scope: &Scope<'_>,
        this: Object<'_>,
        name: HandleValue<'_>,
        value: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let name = super::header_name(scope, name)?;
        super::check_header(scope, &name, value)?;
        let trailers = state_of(scope, this)?.data().trailers.get(scope);
        let id = crate::support::property_key(scope, &name)?;
        super::set_field(trailers, scope)?.set_property_by_id(scope, id, value)?;
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#responseaddtrailersheaders>
    pub fn add_trailers(
        scope: &Scope<'_>,
        this: Object<'_>,
        headers: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        let headers = Object::from_jsval_throwing(scope, headers, ())?;
        for key in headers.own_enumerable_keys(scope)? {
            let id = scope.root_id(js::id::value_to_id(scope, key)?);
            let value = headers.get_property_by_id(scope, id)?;
            Function::call_by_name(scope, this.handle(), c"setTrailer", &[key, value])?;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#responsegetheadername>
    pub fn get_header<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        name: HandleValue<'_>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let name = super::header_name(scope, name)?;
        let (_, _, headers) = super::response_parts(scope, this)?;
        let id = crate::support::property_key(scope, &name)?;
        Ok(headers.get_property_by_id(scope, id)?)
    }

    /// <https://nodejs.org/api/http2.html#responsegetheadernames>
    pub fn get_header_names<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
    ) -> Result<js::Array<'s>, ExnThrown> {
        let (_, _, headers) = super::response_parts(scope, this)?;
        let names = headers.own_enumerable_keys(scope)?;
        js::Array::with_contents(scope, &names)
    }

    /// <https://nodejs.org/api/http2.html#responsegetheaders>
    pub fn get_headers<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
    ) -> Result<Object<'s>, ExnThrown> {
        let (_, _, headers) = super::response_parts(scope, this)?;
        headers::copy_headers(scope, Some(headers))
    }

    /// <https://nodejs.org/api/http2.html#responsehasheadername>
    pub fn has_header(
        scope: &Scope<'_>,
        this: Object<'_>,
        name: HandleValue<'_>,
    ) -> Result<bool, Thrown> {
        let name = super::header_name(scope, name)?;
        let (_, _, headers) = super::response_parts(scope, this)?;
        let id = crate::support::property_key(scope, &name)?;
        Ok(headers.has_own_property_by_id(scope, id)?)
    }

    /// <https://nodejs.org/api/http2.html#responseremoveheadername>
    pub fn remove_header(
        scope: &Scope<'_>,
        this: Object<'_>,
        name: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let name = super::header_name(scope, name)?;
        let (state, headers) = super::unsent_parts(scope, this)?;
        if name == "date" {
            state.data_mut().omit_date = true;
            return Ok(());
        }
        let id = crate::support::property_key(scope, &name)?;
        headers.delete_property_by_id(scope, id)?;
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#responsesetheadername-value>
    pub fn set_header(
        scope: &Scope<'_>,
        this: Object<'_>,
        name: HandleValue<'_>,
        value: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let name = validate_string(scope, name, "name")?;
        super::unsent_parts(scope, this)?;
        super::set_header(scope, this, &name, value)
    }

    /// <https://nodejs.org/api/http2.html#responseappendheadername-value>
    pub fn append_header(
        scope: &Scope<'_>,
        this: Object<'_>,
        name: HandleValue<'_>,
        value: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let name = validate_string(scope, name, "name")?;
        super::unsent_parts(scope, this)?;
        super::append_header(scope, this, &name, value)
    }

    pub fn flush_headers(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let (state, stream, _) = super::response_parts(scope, this)?;
        let sent = stream::state_of(scope, stream)?.data().headers_sent;
        if !state.data().closed && !sent {
            super::write_default_head(scope, this)?;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#responsewriteheadstatuscode-statusmessage-headers>
    #[method(length = 3)]
    pub fn write_head<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        status_code: HandleValue<'_>,
        status_message: Option<HandleValue<'_>>,
        headers: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let (state, stream, _) = super::response_parts(scope, this)?;
        let stream_state = stream::state_of(scope, stream)?;
        if state.data().closed || stream::check_open(scope, &stream_state).is_err() {
            return Ok(this);
        }
        if stream_state.data().headers_sent {
            return Err(errors::headers_sent().into());
        }
        let undefined = HandleValue::undefined();
        let status_message = status_message.unwrap_or(undefined);
        let mut headers = headers.unwrap_or(undefined);
        if status_message.is_string() {
            super::warn_status_message(scope)?;
        }
        let is_object =
            |value: HandleValue<'_>| value.is_object() && !js::function::is_callable(value);
        if headers.is_undefined() && is_object(status_message) {
            headers = status_message;
        }
        if let Some(elements) = crate::support::array_elements(scope, headers)? {
            let Some(pairs) = super::header_pairs(scope, elements)? else {
                let error = NodeError::invalid_arg_value(scope, "headers", headers, "is invalid");
                return Err(error.into());
            };
            // These headers replace those set before, but the same name can occur more than once.
            for (name, _) in &pairs {
                Function::call_by_name(scope, this.handle(), c"removeHeader", &[*name])?;
            }
            for (name, value) in pairs {
                let name = crate::errors::js_string(scope, name)?;
                super::append_header(scope, this, &name, value)?;
            }
        } else if is_object(headers) {
            let headers = Object::from_value(scope, headers)?;
            for key in headers.own_enumerable_keys(scope)? {
                let id = scope.root_id(js::id::value_to_id(scope, key)?);
                let value = headers.get_property_by_id(scope, id)?;
                let name = crate::errors::js_string(scope, key)?;
                super::set_header(scope, this, &name, value)?;
            }
        }
        state.data_mut().status_code = Heap::from(status_code.get());
        super::begin_send(scope, this)?;
        Ok(this)
    }

    pub fn cork(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let (_, stream, _) = super::response_parts(scope, this)?;
        super::call(scope, stream, c"cork")?;
        Ok(())
    }

    pub fn uncork(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let (_, stream, _) = super::response_parts(scope, this)?;
        super::call(scope, stream, c"uncork")?;
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#responsewritechunk-encoding-callback>
    #[method(length = 3)]
    pub fn write<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        chunk: Option<HandleValue<'s>>,
        encoding: Option<HandleValue<'s>>,
        callback: Option<HandleValue<'s>>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        let undefined = HandleValue::undefined();
        let mut encoding = encoding.unwrap_or(undefined);
        let mut callback = callback.unwrap_or(undefined);
        if js::function::is_callable(encoding) {
            callback = encoding;
            encoding = js::class::get_or_init_atom(scope, c"utf8")?;
        }
        let (state, stream, _) = super::response_parts(scope, this)?;
        let (ending, closed, destroyed) = {
            let data = state.data();
            (data.ending, data.closed, data.destroyed)
        };
        let error = if ending {
            Some(crate::http::write_after_end())
        } else if closed {
            Some(errors::invalid_stream())
        } else {
            None
        };
        let refused = || scope.root_value(js::value::from_bool(false));
        if let Some(error) = error {
            let error = error.to_value(scope)?;
            if js::function::is_callable(callback) {
                js::jobs::queue_tick(scope, callback, &[error])?;
            }
            Function::call_by_name(scope, this.handle(), c"destroy", &[error])?;
            return Ok(refused());
        }
        if destroyed {
            return Ok(refused());
        }
        if !stream::state_of(scope, stream)?.data().headers_sent {
            super::write_default_head(scope, this)?;
        }
        let args = [chunk.unwrap_or(undefined), encoding, callback];
        Function::call_by_name(scope, stream.handle(), c"write", &args)
    }

    /// <https://nodejs.org/api/http2.html#responseenddata-encoding-callback>
    #[method(length = 3)]
    pub fn end<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        chunk: Option<HandleValue<'_>>,
        encoding: Option<HandleValue<'_>>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        let undefined = HandleValue::undefined();
        let mut chunk = chunk.unwrap_or(undefined);
        let mut encoding = encoding.unwrap_or(undefined);
        let mut callback = callback.unwrap_or(undefined);
        if js::function::is_callable(chunk) {
            callback = chunk;
            chunk = undefined;
        } else if js::function::is_callable(encoding) {
            callback = encoding;
            encoding = js::class::get_or_init_atom(scope, c"utf8")?;
        }
        let callback = Object::from_value(scope, callback)
            .ok()
            .filter(|callback| callback.is_callable());
        let (state, stream, _) = super::response_parts(scope, this)?;
        let stream_state = stream::state_of(scope, stream)?;
        let head_request = stream_state.data().head_request;
        let ended = {
            let data = state.data();
            (data.closed || data.ending) && data.head_request == head_request
        };
        if ended {
            if let Some(callback) = callback {
                js::jobs::queue_tick(scope, callback.to_jsval_throwing(scope)?, &[])?;
            }
            return Ok(this);
        }
        if !chunk.is_null_or_undefined() {
            Function::call_by_name(scope, this.handle(), c"write", &[chunk, encoding])?;
        }
        {
            let mut data = state.data_mut();
            data.head_request = stream_state.data().head_request;
            data.ending = true;
        }
        if let Some(callback) = callback {
            let ended = crate::support::truthy(scope, stream, c"writableEnded")?;
            let emitter = if ended { this } else { stream };
            crate::events::listen(scope, emitter, c"once", c"finish", callback)?;
        }
        if !stream_state.data().headers_sent {
            super::write_default_head(scope, this)?;
        }
        if state.data().closed || stream::is_destroyed(scope, &stream_state) {
            super::response_closed(scope, stream)?;
        } else {
            super::call(scope, stream, c"end")?;
        }
        Ok(this)
    }

    #[method(length = 1)]
    pub fn destroy(
        scope: &Scope<'_>,
        this: Object<'_>,
        error: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        let (state, stream, _) = super::response_parts(scope, this)?;
        if std::mem::replace(&mut state.data_mut().destroyed, true) {
            return Ok(());
        }
        stream::destroy(scope, stream, error.unwrap_or(HandleValue::undefined()))
    }

    /// <https://nodejs.org/api/http2.html#responsesettimeoutmsecs-callback>
    #[method(length = 2)]
    pub fn set_timeout(
        scope: &Scope<'_>,
        this: Object<'_>,
        msecs: HandleValue<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        let (state, stream, _) = super::response_parts(scope, this)?;
        if !state.data().closed {
            let args = [msecs, callback.unwrap_or(HandleValue::undefined())];
            Function::call_by_name(scope, stream.handle(), c"setTimeout", &args)?;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#responsecreatepushresponseheaders-callback>
    pub fn create_push_response(
        scope: &Scope<'_>,
        this: Object<'_>,
        headers: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        validate_function(scope, callback, "callback")?;
        let (state, stream, _) = super::response_parts(scope, this)?;
        if state.data().closed {
            let error = errors::invalid_stream().to_value(scope)?;
            js::jobs::queue_tick(scope, callback, &[error])?;
            return Ok(());
        }
        let options = Object::new_plain(scope)?.to_jsval_throwing(scope)?;
        let pushed = Function::new_callback(scope, c"", 4, super::pushed, callback)?;
        let args = [headers, options, pushed.to_jsval_throwing(scope)?];
        Function::call_by_name(scope, stream.handle(), c"pushStream", &args)?;
        Ok(())
    }

    /// Send informational headers with the status `status_code`. Returns `false` if the response
    /// was started already.
    #[method(length = 2)]
    pub fn write_information(
        scope: &Scope<'_>,
        this: Object<'_>,
        status_code: HandleValue<'_>,
        headers: Option<HandleValue<'_>>,
    ) -> Result<bool, Thrown> {
        let status = status_code.is_number().then(|| status_code.to_number());
        if !status.is_some_and(|status| (100.0..=199.0).contains(&status) && status != 101.0) {
            let received = crate::errors::js_string(scope, status_code)?;
            return Err(NodeError::new(
                ErrorKind::RangeError,
                "ERR_HTTP2_STATUS_INVALID",
                format!("Invalid status code: {received}"),
            )
            .into());
        }
        let (state, stream, _) = super::response_parts(scope, this)?;
        let sent = stream::state_of(scope, stream)?.data().headers_sent;
        if sent || state.data().closed {
            return Ok(false);
        }
        let given = match headers.filter(|headers| !headers.is_null_or_undefined()) {
            Some(headers) => Some(crate::errors::validate_object(scope, headers, "headers")?),
            None => None,
        };
        let headers = headers::copy_headers(scope, given)?;
        headers.set_property(scope, c":status", status_code)?;
        Function::call_by_name(scope, stream.handle(), c"additionalHeaders", &[headers])?;
        Ok(true)
    }

    /// <https://nodejs.org/api/http2.html#responsewritecontinue>
    pub fn write_continue<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        Function::call_by_name(scope, this.handle(), c"writeInformation", &[100])
    }

    /// <https://nodejs.org/api/http2.html#responsewriteearlyhintshints>
    pub fn write_early_hints<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        hints: HandleValue<'_>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let hints = crate::errors::validate_object(scope, hints, "hints")?;
        let headers = Object::new_with_null_prototype(scope)?;
        let link = hints.get_property(scope, c"link")?;
        let link = crate::http::link_header_value(scope, link)?;
        for key in hints.own_enumerable_keys(scope)? {
            let name = crate::errors::js_string(scope, key)?;
            if name == "link" {
                continue;
            }
            let id = scope.root_id(js::id::value_to_id(scope, key)?);
            let value = hints.get_property_by_id(scope, id)?;
            let name = name.trim().to_lowercase();
            super::check_header(scope, &name, value)?;
            if !web_fetch::algorithms::is_header_name(&name) {
                return Err(super::invalid_name(&name).into());
            }
            let id = crate::support::property_key(scope, &name)?;
            headers.set_property_by_id(scope, id, value)?;
        }
        if link.is_empty() {
            return Ok(scope.root_value(js::value::from_bool(false)));
        }
        headers.set_property(scope, c"Link", link.as_str())?;
        let args = [
            scope.root_value(js::value::from_i32(103)),
            headers.to_jsval_throwing(scope)?,
        ];
        Ok(Function::call_by_name(
            scope,
            this.handle(),
            c"writeInformation",
            &args,
        )?)
    }

    /// Define the accessors.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        let status = Some(super::set_status_code as Callback);
        let message = Some(super::set_status_message as Callback);
        let accessors: [(&'static std::ffi::CStr, Callback, Option<Callback>); 16] = [
            (c"_header", super::get_headers_sent, None),
            (c"writableEnded", super::get_ending, None),
            (c"finished", super::get_ending, None),
            (c"socket", super::get_response_socket, None),
            (c"connection", super::get_connection, None),
            (c"stream", super::get_response_stream, None),
            (c"headersSent", super::get_headers_sent, None),
            (
                c"sendDate",
                super::get_send_date,
                Some(super::set_send_date),
            ),
            (c"statusCode", super::get_status_code, status),
            (c"writableCorked", super::get_writable_corked, None),
            (
                c"writableHighWaterMark",
                super::get_writable_high_water_mark,
                None,
            ),
            (c"writableObjectMode", super::get_writable_object_mode, None),
            (c"writableFinished", super::get_writable_finished, None),
            (c"writableLength", super::get_writable_length, None),
            (c"writableNeedDrain", super::get_writable_need_drain, None),
            (c"statusMessage", super::get_status_message, message),
        ];
        for (name, getter, setter) in accessors {
            crate::stream::accessor(scope, proto, name, getter, setter)?;
        }
        Ok(())
    }
}

/// The `stream` listener of servers with a `request` listener, whose payload is the server: emit
/// `request`, `connect`, `checkContinue` or `checkExpectation` with a request and a response of the
/// classes that the server's options name.
pub(super) fn on_server_stream(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let server = js::function::cast_payload::<js::Object>(scope, payload);
    let (request_class, response_class) = super::server::compat_classes(scope, server)?;
    let undefined = HandleValue::undefined();
    let (stream, headers) = (args.get(0), args.get(1));
    let request = Function::construct(
        scope,
        request_class,
        &[stream, headers, undefined, args.get(3)],
    )?;
    let response = Function::construct(scope, response_class, &[stream])?;
    let pair = [
        request.to_jsval_throwing(scope)?,
        response.to_jsval_throwing(scope)?,
    ];
    let refuse = |status: i32| -> Result<Value, ExnThrown> {
        response.set_property(scope, c"statusCode", status)?;
        call(scope, response, c"end")?;
        Ok(js::value::undefined())
    };
    let emit = |event| crate::events::emit(scope, server, event, &pair);
    let headers = Object::from_jsval_throwing(scope, headers, ())?;
    let method = headers.get_property(scope, c":method")?;
    if crate::support::is_str(scope, method, c"CONNECT")? {
        if !emit(c"connect")? {
            return refuse(405);
        }
        return Ok(js::value::undefined());
    }
    let expect = headers.get_property(scope, c"expect")?;
    if expect.is_undefined() {
        emit(c"request")?;
    } else if crate::support::is_str(scope, expect, c"100-continue")? {
        if !emit(c"checkContinue")? {
            call(scope, response, c"writeContinue")?;
            emit(c"request")?;
        }
    } else if !emit(c"checkExpectation")? {
        return refuse(417);
    }
    Ok(js::value::undefined())
}
