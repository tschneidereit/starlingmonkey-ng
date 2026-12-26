// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `ServerHttp2Stream`: a request to a server and its response, or the response of a pushed stream.
//! It is ported from Node.js's `lib/internal/http2/core.js`.

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::connection;
use super::engine::nghttp2;
use super::errors;
use super::headers::{self, Pseudo};
use super::stream::{self, state_of, Http2StreamState, SentFile};
use crate::diagnostics_channel::{publish, Topic};
use crate::errors::{validate_function, ErrorKind, NodeError, Thrown};
use crate::support::{to_int32, truthy, Props};

/// The size of the parts in which files are sent.
const FILE_PART: f64 = 65536.0;

/// Create the stream `id` of `session` for the request `headers`.
pub(super) fn create<'s>(
    scope: &'s Scope<'_>,
    session: Object<'_>,
    id: u32,
    headers: Object<'_>,
) -> Result<Object<'s>, ExnThrown> {
    let stream = server_stream_class::new_instance(scope)?;
    stream::init(scope, stream, session).map_err(|thrown| thrown.throw(scope))?;
    stream::activate(scope, stream, session, id)?;
    let protocol = headers.get_property(scope, c":scheme")?;
    let authority = headers::authority(scope, headers)?;
    let state = state_of(scope, stream)?;
    let mut data = state.data_mut();
    data.protocol = Some(Heap::from(protocol.get()));
    data.authority = Some(Heap::from(authority.get()));
    drop(data);
    Ok(stream)
}

/// The headers of a response.
struct ResponseHeaders<'s> {
    headers: Object<'s>,
    status: i32,
}

/// Check the status of the response `headers`, and its sensitive headers.
fn validate_response(scope: &Scope<'_>, headers: Object<'_>, status: i32) -> Result<(), Thrown> {
    if !(200..=599).contains(&status) {
        return Err(errors::status_invalid(f64::from(status)).into());
    }
    let sensitive = headers.get_property_by_id(scope, headers::SENSITIVE_HEADERS.id(scope)?)?;
    let is_array = js::Array::as_array_or_array_proxy(scope, sensitive)?.is_some();
    if !sensitive.is_undefined() && !is_array {
        let name = "headers[http2.neverIndex]";
        return Err(NodeError::invalid_arg_value(scope, name, sensitive, "is invalid").into());
    }
    Ok(())
}

/// Whether the option `sendDate` of `options` doesn't turn the `date` header off.
fn sends_date(scope: &Scope<'_>, options: Option<Object<'_>>) -> Result<bool, ExnThrown> {
    let Some(options) = options else {
        return Ok(true);
    };
    let send = options.get_property(scope, c"sendDate")?;
    Ok(send.is_null_or_undefined() || js::conversion::to_boolean(send))
}

/// A copy of the response headers `given`, an object, with the status and the date.
fn response_headers<'s>(
    scope: &'s Scope<'_>,
    given: HandleValue<'_>,
    options: Option<Object<'_>>,
) -> Result<ResponseHeaders<'s>, Thrown> {
    let expected = "an instance of Object or Array";
    let given = if given.is_null() {
        None
    } else {
        headers::object_or_undefined(scope, given, "headers", expected)?
    };
    let headers = headers::copy_headers(scope, given)?;
    if let Some(given) = given {
        let sensitive = headers::SENSITIVE_HEADERS.id(scope)?;
        let names = given.get_property_by_id(scope, sensitive)?;
        headers.set_property_by_id(scope, sensitive, names)?;
    }
    let status = headers.get_property(scope, c":status")?;
    let status = to_int32(f64::from_jsval_throwing(scope, status, ())?);
    let status = if status == 0 { 200 } else { status };
    headers.set_property(scope, c":status", status)?;
    let date = headers.get_property(scope, c"date")?;
    if date.is_null_or_undefined() && sends_date(scope, options)? {
        let date = crate::http::wire::with_utc_date(|date| js::JSString::from_str(scope, date))?;
        headers.set_property(scope, c"date", date)?;
    }
    validate_response(scope, headers, status)?;
    Ok(ResponseHeaders { headers, status })
}

/// Add the status and the date to `headers`, an array of alternating names and values.
fn raw_response_headers<'s>(
    scope: &'s Scope<'_>,
    headers: Object<'s>,
    options: Option<Object<'_>>,
) -> Result<ResponseHeaders<'s>, Thrown> {
    let elements = crate::support::list_from_array_like(scope, headers.to_jsval_throwing(scope)?)?;
    let mut status = 0;
    let mut has_date = false;
    for pair in elements.chunks(2) {
        let name = crate::errors::js_string(scope, pair[0])?.to_lowercase();
        if name == ":status" {
            let value = pair.get(1).copied().unwrap_or(HandleValue::undefined());
            status = to_int32(f64::from_jsval_throwing(scope, value, ())?);
        } else if name == "date" {
            has_date = true;
        }
    }
    if status == 0 {
        status = 200;
        let args = [
            js::class::get_or_init_atom(scope, c":status")?,
            scope.root_value(js::value::from_i32(status)),
        ];
        Function::call_by_name(scope, headers.handle(), c"unshift", &args)?;
    }
    if !has_date && sends_date(scope, options)? {
        let date = crate::http::wire::with_utc_date(|date| js::JSString::from_str(scope, date))?;
        let args = [
            js::class::get_or_init_atom(scope, c"date")?,
            date.to_jsval_throwing(scope)?,
        ];
        Function::call_by_name(scope, headers.handle(), c"push", &args)?;
    }
    validate_response(scope, headers, status)?;
    Ok(ResponseHeaders { headers, status })
}

/// Whether a response with `status` has no body.
fn has_no_body(status: i32) -> bool {
    matches!(status, 204 | 205 | 304)
}

/// `ERR_HTTP2_HEADERS_SENT` if the response was started, or `ERR_HTTP2_INVALID_STREAM` if the
/// stream closed.
fn check_can_respond(scope: &Scope<'_>, state: &Http2StreamState<'_>) -> Result<(), NodeError> {
    stream::check_open(scope, state)?;
    if state.data().headers_sent {
        return Err(errors::headers_sent());
    }
    Ok(())
}

/// Queue the response headers of a stream in the engine. The response ends with them if
/// `end_stream`.
fn submit_response(
    scope: &Scope<'_>,
    state: &Http2StreamState<'_>,
    list: super::engine::HeaderList,
    end_stream: bool,
    has_trailers: bool,
) -> Result<(), ExnThrown> {
    let id = state.data().id.unwrap_or_default();
    if let Some((session, session_state)) = stream::session_of(scope, state)? {
        if let Some(engine) = session_state.data_mut().engine.as_mut() {
            engine.respond(id, list, end_stream, has_trailers);
        }
        connection::schedule_write(scope, session)?;
    }
    Ok(())
}

/// The options of `respondWithFD` and `respondWithFile`.
struct FileOptions<'s> {
    options: Object<'s>,
    /// The headers of the response, without `content-length`.
    headers: Object<'s>,
    has_trailers: bool,
}

/// Check the options of a response with a file, whose descriptor `check_descriptor` checks, and
/// make its headers.
fn file_options<'s>(
    scope: &'s Scope<'_>,
    state: &Http2StreamState<'_>,
    given: HandleValue<'_>,
    options: HandleValue<'_>,
    check_descriptor: impl FnOnce() -> Result<(), Thrown>,
) -> Result<FileOptions<'s>, Thrown> {
    check_can_respond(scope, state)?;
    let options = headers::object_or_undefined(scope, options, "options", "of type object")?;
    let copy = Object::new_plain(scope)?;
    if let Some(options) = options {
        copy.assign(scope, options)?;
    }
    for (name, label) in [(c"offset", "options.offset"), (c"length", "options.length")] {
        let value = copy.get_property(scope, name)?;
        if !value.is_undefined() && !value.is_number() {
            return Err(NodeError::invalid_arg_value(scope, label, value, "is invalid").into());
        }
    }
    let check = copy.get_property(scope, c"statCheck")?;
    if !check.is_undefined() && !js::function::is_callable(check) {
        let label = "options.statCheck";
        return Err(NodeError::invalid_arg_value(scope, label, check, "is invalid").into());
    }
    let has_trailers = truthy(scope, copy, c"waitForTrailers")?;
    if has_trailers {
        state.data_mut().has_trailers = true;
    }
    check_descriptor()?;
    stream::update_timer(scope, state)?;
    let ResponseHeaders { headers, status } = response_headers(scope, given, Some(copy))?;
    if has_no_body(status) || state.data().head_request {
        return Err(errors::payload_forbidden(f64::from(status)).into());
    }
    Ok(FileOptions {
        options: copy,
        headers,
        has_trailers,
    })
}

impl<'s> FileOptions<'s> {
    /// An array of the options that the callbacks of `node:fs` get as their payload, with the
    /// stream and the descriptor.
    fn payload(
        &self,
        scope: &'s Scope<'_>,
        stream: Object<'s>,
        fd: f64,
    ) -> Result<js::Array<'s>, ExnThrown> {
        let values = [
            stream.to_jsval_throwing(scope)?,
            self.options.to_jsval_throwing(scope)?,
            self.headers.to_jsval_throwing(scope)?,
            scope.root_value(js::value::from_bool(self.has_trailers)),
            scope.root_value(js::value::from_f64(fd)),
        ];
        js::Array::with_contents(scope, &values)
    }

    /// The options of [`FileOptions::payload`], the stream and the descriptor.
    fn from_payload(
        scope: &'s Scope<'_>,
        payload: HandleValue<'_>,
    ) -> Result<(Object<'s>, FileOptions<'s>, f64), ExnThrown> {
        let payload = js::function::cast_payload::<js::Object>(scope, payload);
        let object = |index| -> Result<Object<'s>, ExnThrown> {
            Object::from_jsval_throwing(scope, payload.get_element(scope, index)?, ())
        };
        let has_trailers = js::conversion::to_boolean(payload.get_element(scope, 3)?);
        let options = FileOptions {
            options: object(1)?,
            headers: object(2)?,
            has_trailers,
        };
        Ok((
            object(0)?,
            options,
            payload.get_element(scope, 4)?.to_number(),
        ))
    }
}

/// Call the function `name` of `node:fs` with `args`.
fn call_fs(
    scope: &Scope<'_>,
    name: &'static std::ffi::CStr,
    args: &[HandleValue<'_>],
) -> Result<(), ExnThrown> {
    let fs = crate::internal_modules::module_default(scope, "node:fs")?;
    Function::call_by_name(scope, fs.handle(), name, args)?;
    Ok(())
}

/// Close the descriptor `fd`.
fn close_file(scope: &Scope<'_>, fd: f64) -> Result<(), ExnThrown> {
    let fd = scope.root_value(js::value::from_f64(fd));
    let done = crate::support::nop(scope)?.to_jsval_throwing(scope)?;
    call_fs(scope, c"close", &[fd, done])
}

/// The number that `options[name]` is after the coercion with `| 0`, or `default` if it is
/// `undefined`.
fn int_option(
    scope: &Scope<'_>,
    options: Object<'_>,
    name: &'static std::ffi::CStr,
    default: f64,
) -> Result<f64, ExnThrown> {
    let value = options.get_property(scope, name)?;
    if value.is_undefined() {
        return Ok(default);
    }
    let number = f64::from_jsval_throwing(scope, value, ())?;
    Ok(f64::from(to_int32(number)))
}

/// The integer part of the number `options[name]`, `default` if it is `undefined`, or -1 if it is
/// another value.
fn number_option(
    scope: &Scope<'_>,
    options: Object<'_>,
    name: &'static std::ffi::CStr,
    default: f64,
) -> Result<f64, ExnThrown> {
    let value = options.get_property(scope, name)?;
    if value.is_undefined() {
        return Ok(default);
    }
    let number = crate::support::number_or(value, -1.0).trunc();
    Ok(if number.is_nan() { 0.0 } else { number })
}

/// Send the response of `stream` with the file `fd` as its body, from `offset`, or from the current
/// position if that is negative, and `length` bytes of it, or all if that is negative.
fn send_file(
    scope: &Scope<'_>,
    stream: Object<'_>,
    options: &FileOptions<'_>,
    fd: f64,
    offset: f64,
    length: f64,
    owned: bool,
) -> Result<(), ExnThrown> {
    let state = state_of(scope, stream)?;
    state.data_mut().headers_sent = true;
    let strict = stream::strict_single_values(scope, &state)?;
    let list = headers::header_list(scope, options.headers, false, Pseudo::Status, strict);
    let list = match list {
        Ok(list) => list,
        Err(thrown) => {
            thrown.throw(scope);
            let error = js::exception::take_pending(scope).ok_or(ExnThrown)?;
            if owned {
                close_file(scope, fd)?;
            }
            return stream::destroy(scope, stream, error);
        }
    };
    state.data_mut().sent_headers = Some(Heap::from(options.headers));
    // The writable side ends without ending the response.
    stream.set_property(scope, c"_final", HandleValue::null())?;
    Function::call_by_name(scope, stream.handle(), c"end", js::function::EmptyArgs)?;
    submit_response(scope, &state, list, false, options.has_trailers)?;
    state.data_mut().file = Some(SentFile {
        fd: fd as i32,
        owned,
        position: (offset >= 0.0).then_some(offset),
        remaining: (length >= 0.0).then_some(length),
    });
    send_file_part(scope, stream)
}

/// Read the next part of the file that `stream` sends. The file is closed at its end, and if the
/// stream was destroyed.
pub(super) fn send_file_part(scope: &Scope<'_>, stream: Object<'_>) -> Result<(), ExnThrown> {
    let state = state_of(scope, stream)?;
    let destroyed = stream::is_destroyed(scope, &state);
    let (fd, position, size) = {
        let data = state.data();
        let Some(file) = &data.file else {
            return Ok(());
        };
        let size = file.remaining.unwrap_or(FILE_PART).min(FILE_PART);
        (file.fd, file.position, size)
    };
    if destroyed || size <= 0.0 {
        return finish_file(scope, &state);
    }
    let buffer = crate::buffer::buffer_from_vec(scope, vec![0; size as usize])?;
    let read = Function::new_callback(scope, c"", 3, file_read, stream)?;
    let args = [
        scope.root_value(js::value::from_i32(fd)),
        buffer.to_jsval_throwing(scope)?,
        scope.root_value(js::value::from_i32(0)),
        scope.root_value(js::value::from_f64(size)),
        position.map_or(HandleValue::null(), |position| {
            scope.root_value(js::value::from_f64(position))
        }),
        read.to_jsval_throwing(scope)?,
    ];
    call_fs(scope, c"read", &args)
}

/// Stop sending the file of a stream, close it if the stream owns it, and end the response.
fn finish_file(scope: &Scope<'_>, state: &Http2StreamState<'_>) -> Result<(), ExnThrown> {
    let Some(file) = state.data_mut().file.take() else {
        return Ok(());
    };
    if file.owned {
        close_file(scope, f64::from(file.fd))?;
    }
    stream::end_data(scope, state)
}

/// The callback of the read of a part of a file, whose payload is the stream: send the part, or
/// reset the stream if reading failed.
fn file_read(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = js::function::cast_payload::<js::Object>(scope, payload);
    let state = state_of(scope, stream)?;
    let failed = js::conversion::to_boolean(args.get(0));
    if failed || stream::is_destroyed(scope, &state) {
        let file = state.data_mut().file.take();
        if let Some(file) = file.filter(|file| file.owned) {
            close_file(scope, f64::from(file.fd))?;
        }
        if failed {
            let code = super::engine::code::INTERNAL_ERROR;
            let code = scope.root_value(js::value::from_f64(f64::from(code)));
            Function::call_by_name(scope, stream.handle(), c"close", &[code])?;
        }
        return Ok(js::value::undefined());
    }
    // `fs.read` can be replaced by code.
    let length = f64::from_jsval_throwing(scope, args.get(1), ())?;
    if length.is_nan() || length <= 0.0 {
        finish_file(scope, &state)?;
        return Ok(js::value::undefined());
    }
    if let Some(file) = &mut state.data_mut().file {
        file.position = file.position.map(|position| position + length);
        file.remaining = file.remaining.map(|remaining| remaining - length);
    }
    let mut bytes = match js::ArrayBufferView::from_value(scope, args.get(2)) {
        Some(view) => view.copy_bytes(scope)?,
        None => Vec::new(),
    };
    bytes.truncate(length as usize);
    stream::send_data(scope, stream, vec![bytes::Bytes::from(bytes)])?;
    Ok(js::value::undefined())
}

/// Report `error` to the `onError` option, or destroy `stream` with it.
fn file_failed(
    scope: &Scope<'_>,
    stream: Object<'_>,
    options: Object<'_>,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let on_error = options.get_property(scope, c"onError")?;
    if js::conversion::to_boolean(on_error) {
        Function::call(scope, HandleValue::undefined(), on_error, &[error])?;
        return Ok(());
    }
    stream::destroy(scope, stream, error)
}

/// Call the `statCheck` option for `stream` with `args`. Returns whether the response is still to be
/// sent.
fn passes_stat_check(
    scope: &Scope<'_>,
    stream: Object<'_>,
    options: Object<'_>,
    args: &[HandleValue<'_>],
) -> Result<bool, ExnThrown> {
    let check = options.get_property(scope, c"statCheck")?;
    if js::function::is_callable(check) {
        let result = Function::call(scope, stream, check, args)?;
        if crate::support::is_false(result) {
            return Ok(false);
        }
    }
    let sent = state_of(scope, stream)?.data().headers_sent;
    Ok(!sent)
}

/// The object with the `offset` and `length` of `options` that `statCheck` can change.
fn stat_options<'s>(scope: &'s Scope<'_>, options: Object<'_>) -> Result<Object<'s>, ExnThrown> {
    let stat = Object::new_plain(scope)?;
    for (name, default) in [(c"offset", 0), (c"length", -1)] {
        let value = options.get_property(scope, name)?;
        if value.is_undefined() {
            stat.set_property(scope, name, default)?;
        } else {
            stat.set_property(scope, name, value)?;
        }
    }
    Ok(stat)
}

/// The `fstat` callback of `respondWithFD` with a `statCheck`, whose payload is
/// [`FileOptions::payload`].
fn descriptor_checked(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let (stream, options, fd) = FileOptions::from_payload(scope, payload)?;
    let error = args.get(0);
    if js::conversion::to_boolean(error) {
        stream::destroy(scope, stream, error)?;
        return Ok(js::value::undefined());
    }
    if stream::check_open(scope, &state_of(scope, stream)?).is_err() {
        let error = errors::invalid_stream().to_value(scope)?;
        stream::destroy(scope, stream, error)?;
        return Ok(js::value::undefined());
    }
    let stat = stat_options(scope, options.options)?;
    let check = [
        args.get(1),
        options.headers.to_jsval_throwing(scope)?,
        stat.to_jsval_throwing(scope)?,
    ];
    if passes_stat_check(scope, stream, options.options, &check)? {
        let offset = int_option(scope, stat, c"offset", 0.0)?;
        let length = int_option(scope, stat, c"length", 0.0)?;
        send_file(scope, stream, &options, fd, offset, length, false)?;
    }
    Ok(js::value::undefined())
}

/// The `open` callback of `respondWithFile`, whose payload is [`FileOptions::payload`] without a
/// descriptor.
fn file_opened(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let (stream, options, _) = FileOptions::from_payload(scope, payload)?;
    let error = args.get(0);
    if js::conversion::to_boolean(error) {
        file_failed(scope, stream, options.options, error)?;
        return Ok(js::value::undefined());
    }
    // `fs.open` can be replaced by code.
    let fd = f64::from_jsval_throwing(scope, args.get(1), ())?;
    if stream::check_open(scope, &state_of(scope, stream)?).is_err() {
        close_file(scope, fd)?;
        return Ok(js::value::undefined());
    }
    let payload = options.payload(scope, stream, fd)?;
    let callback = Function::new_callback(scope, c"", 2, file_checked, *payload)?;
    call_fs(
        scope,
        c"fstat",
        &[args.get(1), callback.to_jsval_throwing(scope)?],
    )?;
    Ok(js::value::undefined())
}

/// The `fstat` callback of `respondWithFile`, whose payload is [`FileOptions::payload`].
fn file_checked(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let (stream, options, fd) = FileOptions::from_payload(scope, payload)?;
    let error = args.get(0);
    if js::conversion::to_boolean(error) {
        close_file(scope, fd)?;
        file_failed(scope, stream, options.options, error)?;
        return Ok(js::value::undefined());
    }
    let stat = Object::from_jsval_throwing(scope, args.get(1), ())?;
    let is = |method| -> Result<bool, ExnThrown> {
        let none = js::function::EmptyArgs;
        let result = Function::call_by_name(scope, stat.handle(), method, none)?;
        Ok(js::conversion::to_boolean(result))
    };
    let is_file = is(c"isFile")?;
    if !is_file {
        let is_directory = is(c"isDirectory")?;
        let has_range = !options.options.val(scope, c"offset")?.is_undefined()
            || !options.options.val(scope, c"length")?.is_undefined();
        if is_directory || has_range {
            let (code, message) = if is_directory {
                ("ERR_HTTP2_SEND_FILE", "Directories cannot be sent")
            } else {
                (
                    "ERR_HTTP2_SEND_FILE_NOSEEK",
                    "Offset or length can only be specified for regular files",
                )
            };
            let error = NodeError::new(ErrorKind::Error, code, message).to_value(scope)?;
            close_file(scope, fd)?;
            file_failed(scope, stream, options.options, error)?;
            return Ok(js::value::undefined());
        }
        options.options.set_property(scope, c"offset", -1)?;
        options.options.set_property(scope, c"length", -1)?;
    }
    if stream::check_open(scope, &state_of(scope, stream)?).is_err() {
        close_file(scope, fd)?;
        let error = errors::invalid_stream().to_value(scope)?;
        stream::destroy(scope, stream, error)?;
        return Ok(js::value::undefined());
    }
    let range = stat_options(scope, options.options)?;
    let check = [args.get(1), options.headers.to_jsval_throwing(scope)?];
    if !passes_stat_check(scope, stream, options.options, &check)? {
        close_file(scope, fd)?;
        return Ok(js::value::undefined());
    }
    let mut length = range.num(scope, c"length")?;
    if is_file {
        let available = stat.num(scope, c"size")? - range.num(scope, c"offset")?;
        length = if length < 0.0 {
            available
        } else {
            length.min(available)
        };
        options
            .headers
            .set_property(scope, c"content-length", length)?;
    }
    let offset = int_option(scope, options.options, c"offset", 0.0)?;
    send_file(scope, stream, &options, fd, offset, length, true)?;
    Ok(js::value::undefined())
}

/// The tick of `pushStream`, whose payload is an array of the callback, the stream and its headers.
fn pushed(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let payload = js::function::cast_payload::<js::Object>(scope, payload);
    let callback = payload.get_element(scope, 0)?;
    let stream = payload.get_element(scope, 1)?;
    let headers = payload.get_element(scope, 2)?;
    stream::publish_headers(
        scope,
        Topic::Http2ServerStreamStart,
        Object::from_jsval_throwing(scope, stream, ())?,
        Object::from_jsval_throwing(scope, headers, ())?,
    )?;
    let flags = scope.root_value(js::value::from_i32(0));
    let args = [HandleValue::null(), stream, headers, flags];
    Function::call(scope, HandleValue::undefined(), callback, &args)?;
    Ok(js::value::undefined())
}

/// `serverStream.pushAllowed`.
fn push_allowed(scope: &Scope<'_>, state: &Http2StreamState<'_>) -> Result<bool, ExnThrown> {
    if stream::check_open(scope, state).is_err() {
        return Ok(false);
    }
    let Some((_, session)) = stream::session_of(scope, state)? else {
        return Ok(false);
    };
    let data = session.data();
    Ok(!data.closed
        && !data.destroyed
        && data
            .engine
            .as_ref()
            .is_some_and(|engine| engine.remote_settings().enable_push))
}

fn get_push_allowed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = state_of(scope, crate::support::this_object(scope, &args)?)?;
    Ok(js::value::from_bool(push_allowed(scope, &state)?))
}

#[core_runtime::jsfunction_class(
    name = "ServerHttp2Stream",
    extends = "super::super::stream::http2_stream_class",
    state = "Http2StreamState",
    invalid_this = "crate::errors::invalid_this",
    class_syntax
)]
pub mod server_stream_class {
    use super::*;

    /// <https://nodejs.org/api/http2.html#class-serverhttp2stream>: throws
    /// `ERR_ILLEGAL_CONSTRUCTOR`, since only the runtime creates streams.
    #[constructor(length = 5)]
    pub fn init(_this: Object<'_>) -> Result<(), Thrown> {
        Err(NodeError::illegal_constructor().into())
    }

    /// <https://nodejs.org/api/http2.html#http2streampushstreamheaders-options-callback>
    #[method(length = 3)]
    pub fn push_stream(
        scope: &Scope<'_>,
        this: Object<'_>,
        headers: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        if !super::push_allowed(scope, &state)? {
            return Err(NodeError::new(
                ErrorKind::Error,
                "ERR_HTTP2_PUSH_DISABLED",
                "HTTP/2 client has disabled push streams",
            )
            .into());
        }
        let id = state.data().id.unwrap_or_default();
        if id % 2 == 0 {
            return Err(NodeError::new(
                ErrorKind::Error,
                "ERR_HTTP2_NESTED_PUSH",
                "A push stream cannot initiate another push stream.",
            )
            .into());
        }
        stream::update_timer(scope, &state)?;
        let undefined = HandleValue::undefined();
        let mut options = options.unwrap_or(undefined);
        let mut callback = callback.unwrap_or(undefined);
        if js::function::is_callable(options) {
            callback = options;
            options = undefined;
        }
        let callback = validate_function(scope, callback, "callback")?;
        let options = headers::object_or_undefined(scope, options, "options", "of type object")?;
        let mut end_stream = match options {
            Some(options) => truthy(scope, options, c"endStream")?,
            None => false,
        };
        let headers = headers::object_or_undefined(scope, headers, "headers", "of type object")?;
        let headers = headers::copy_headers(scope, headers)?;
        let default = |name, value: HandleValue<'_>| -> Result<(), ExnThrown> {
            if headers.get_property(scope, name)?.is_undefined() {
                headers.set_property(scope, name, value)?;
            }
            Ok(())
        };
        default(c":method", js::class::get_or_init_atom(scope, c"GET")?)?;
        let (protocol, authority) = {
            let data = state.data();
            (
                data.protocol.as_ref().map(|protocol| protocol.get(scope)),
                data.authority
                    .as_ref()
                    .map(|authority| authority.get(scope)),
            )
        };
        if headers::authority(scope, headers)?.is_undefined() {
            headers.set_property(scope, c":authority", authority.unwrap_or(undefined))?;
        }
        default(c":scheme", protocol.unwrap_or(undefined))?;
        default(c":path", js::class::get_or_init_atom(scope, c"/")?)?;
        let method = headers.get_property(scope, c":method")?;
        let head_request = crate::support::is_str(scope, method, c"HEAD")?;
        end_stream |= head_request;
        let strict = stream::strict_single_values(scope, &state)?;
        let list = headers::header_list(scope, headers, false, Pseudo::Any, strict)?;
        let Some((session, session_state)) = stream::session_of(scope, &state)? else {
            return Ok(());
        };
        let promised = match session_state.data_mut().engine.as_mut() {
            Some(engine) => engine.push_promise(id, list, end_stream),
            None => return Ok(()),
        };
        let promised = match promised {
            Ok(promised) => promised,
            Err(code) => {
                let error = match code {
                    nghttp2::STREAM_ID_NOT_AVAILABLE => errors::out_of_streams().to_value(scope)?,
                    nghttp2::STREAM_CLOSED => errors::invalid_stream().to_value(scope)?,
                    code => errors::nghttp_error(scope, code, false)?,
                };
                js::jobs::queue_tick(scope, callback.to_jsval_throwing(scope)?, &[error])?;
                return Ok(());
            }
        };
        connection::schedule_write(scope, session)?;
        let stream = super::create(scope, session, promised, headers)?;
        let state = state_of(scope, stream)?;
        state.data_mut().sent_headers = Some(Heap::from(headers));
        Function::call_by_name(scope, stream.handle(), c"push", &[HandleValue::null()])?;
        if end_stream {
            Function::call_by_name(scope, stream.handle(), c"end", js::function::EmptyArgs)?;
        }
        state.data_mut().head_request = head_request;
        let payload = [
            callback.to_jsval_throwing(scope)?,
            stream.to_jsval_throwing(scope)?,
            headers.to_jsval_throwing(scope)?,
        ];
        let payload = js::Array::with_contents(scope, &payload)?;
        js::jobs::queue_native_tick(scope, super::pushed, *payload, &[])?;
        stream::publish_headers(scope, Topic::Http2ServerStreamCreated, stream, headers)?;
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#http2streamrespondheaders-options>
    #[method(length = 2)]
    pub fn respond(
        scope: &Scope<'_>,
        this: Object<'_>,
        headers: Option<HandleValue<'_>>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        super::check_can_respond(scope, &state)?;
        let undefined = HandleValue::undefined();
        let options = options.unwrap_or(undefined);
        let options = headers::object_or_undefined(scope, options, "options", "of type object")?;
        stream::update_timer(scope, &state)?;
        let (end_stream, has_trailers) = match options {
            Some(options) => (
                truthy(scope, options, c"endStream")?,
                truthy(scope, options, c"waitForTrailers")?,
            ),
            None => (false, false),
        };
        if has_trailers {
            state.data_mut().has_trailers = true;
        }
        let given = headers.unwrap_or(undefined);
        let raw = js::Array::as_array_or_array_proxy(scope, given)?.is_some();
        let response = if raw {
            let array = Object::from_value(scope, given)?;
            super::raw_response_headers(scope, array, options)?
        } else {
            super::response_headers(scope, given, options)?
        };
        {
            let mut data = state.data_mut();
            let sent = if raw {
                &mut data.raw_headers
            } else {
                &mut data.sent_headers
            };
            *sent = Some(Heap::from(response.headers));
        }
        let strict = stream::strict_single_values(scope, &state)?;
        let list = headers::header_list(scope, response.headers, raw, Pseudo::Status, strict)?;
        state.data_mut().headers_sent = true;
        if end_stream || super::has_no_body(response.status) || state.data().head_request {
            Function::call_by_name(scope, this.handle(), c"end", js::function::EmptyArgs)?;
        }
        super::submit_response(scope, &state, list, end_stream, has_trailers)?;
        let flags = state.data().flags();
        publish(scope, Topic::Http2ServerStreamFinish, |message| {
            message.set_property(scope, c"stream", this)?;
            message.set_property(scope, c"headers", response.headers)?;
            message.set_property(scope, c"flags", flags)
        })?;
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#http2streamrespondwithfdfd-headers-options>
    #[method(name = "respondWithFD", length = 3)]
    pub fn respond_with_fd(
        scope: &Scope<'_>,
        this: Object<'_>,
        fd: HandleValue<'_>,
        headers: Option<HandleValue<'_>>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        let undefined = HandleValue::undefined();
        let mut descriptor = 0.0;
        let options = super::file_options(
            scope,
            &state,
            headers.unwrap_or(undefined),
            options.unwrap_or(undefined),
            || {
                descriptor = match crate::fs::file_handle_fd(scope, fd)? {
                    Some(fd) => f64::from(fd),
                    None if fd.is_number() => fd.to_number(),
                    None => {
                        let expected = "of type number or an instance of FileHandle";
                        return Err(NodeError::invalid_arg_type(scope, "fd", expected, fd).into());
                    }
                };
                Ok(())
            },
        )?;
        let check = options.options.get_property(scope, c"statCheck")?;
        if check.is_undefined() {
            let offset = super::number_option(scope, options.options, c"offset", 0.0)?;
            let length = super::number_option(scope, options.options, c"length", -1.0)?;
            super::send_file(scope, this, &options, descriptor, offset, length, false)?;
            return Ok(());
        }
        let payload = options.payload(scope, this, descriptor)?;
        let callback = Function::new_callback(scope, c"", 2, super::descriptor_checked, *payload)?;
        let fd = scope.root_value(js::value::from_f64(descriptor));
        super::call_fs(scope, c"fstat", &[fd, callback.to_jsval_throwing(scope)?])?;
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#http2streamrespondwithfilepath-headers-options>
    #[method(length = 3)]
    pub fn respond_with_file(
        scope: &Scope<'_>,
        this: Object<'_>,
        path: HandleValue<'_>,
        headers: Option<HandleValue<'_>>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        let undefined = HandleValue::undefined();
        let options = super::file_options(
            scope,
            &state,
            headers.unwrap_or(undefined),
            options.unwrap_or(undefined),
            || Ok(()),
        )?;
        let payload = options.payload(scope, this, -1.0)?;
        let callback = Function::new_callback(scope, c"", 2, super::file_opened, *payload)?;
        let flags = js::class::get_or_init_atom(scope, c"r")?;
        let args = [path, flags, callback.to_jsval_throwing(scope)?];
        super::call_fs(scope, c"open", &args)?;
        Ok(())
    }

    /// <https://nodejs.org/api/http2.html#http2streamadditionalheadersheaders>
    pub fn additional_headers(
        scope: &Scope<'_>,
        this: Object<'_>,
        headers: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        stream::check_open(scope, &state)?;
        if state.data().headers_sent {
            return Err(NodeError::new(
                ErrorKind::Error,
                "ERR_HTTP2_HEADERS_AFTER_RESPOND",
                "Cannot specify additional headers after response initiated",
            )
            .into());
        }
        let headers = headers::object_or_undefined(scope, headers, "headers", "of type object")?;
        let headers = headers::copy_headers(scope, headers)?;
        let status = headers.get_property(scope, c":status")?;
        if !status.is_null_or_undefined() {
            let status = to_int32(f64::from_jsval_throwing(scope, status, ())?);
            headers.set_property(scope, c":status", status)?;
            if status == 101 {
                return Err(NodeError::new(
                    ErrorKind::Error,
                    "ERR_HTTP2_STATUS_101",
                    "HTTP status code 101 (Switching Protocols) is forbidden in HTTP/2",
                )
                .into());
            }
            if !(100..200).contains(&status) {
                return Err(NodeError::new(
                    ErrorKind::RangeError,
                    "ERR_HTTP2_INVALID_INFO_STATUS",
                    format!("Invalid informational status code: {status}"),
                )
                .into());
            }
        }
        stream::update_timer(scope, &state)?;
        let strict = stream::strict_single_values(scope, &state)?;
        let list = headers::header_list(scope, headers, false, Pseudo::Status, strict)?;
        let sent = state.data().info_headers.get(scope);
        match sent.and_then(|sent| sent.cast::<js::Array>().ok()) {
            Some(sent) => sent.push(scope, headers.to_jsval_throwing(scope)?)?,
            None => {
                let sent = js::Array::with_contents(scope, &[headers])?;
                state.data_mut().info_headers = Some(Heap::from(*sent));
            }
        }
        let id = state.data().id.unwrap_or_default();
        if let Some((session, session_state)) = stream::session_of(scope, &state)? {
            if let Some(engine) = session_state.data_mut().engine.as_mut() {
                engine.inform(id, list);
            }
            connection::schedule_write(scope, session)?;
        }
        Ok(())
    }

    /// Define `pushAllowed`.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        crate::stream::accessor(scope, proto, c"pushAllowed", super::get_push_allowed, None)
    }
}
