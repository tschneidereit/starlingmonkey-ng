// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `OutgoingMessage` and its subclass `ServerResponse`, which writes HTTP/1.1 to a socket (see
//! [`super::wire`]), or passes the response to a served request to the host (see
//! [`super::served`]).
//!
//! A message's state is an [`OutgoingState`]: its headers, the header block it stored, its
//! socket, and the writes it queues until it has one.
//! The headers keep the values they were given, so `getHeader` returns the same values.

use std::collections::VecDeque;

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::object::{PropertyInit, PropertyTemplate, PropertyWriter, TemplateKey};
use js::prelude::HandleValue;
use js::{Function, Object};

use super::connection::ConnectionStateImpl;
use super::host_socket::HostSocket;
use super::{
    has_invalid_header_char, has_invalid_header_char_with, status_text, validate_name,
    validate_value,
};
use crate::diagnostics_channel::{publish, Topic};
use crate::errors::{validate_string, ErrorKind, NodeError, Thrown};
use crate::events::EMITTER_PROPERTIES;
use crate::support::{array_elements, call_method, next_tick_call, number_or, Canceller, Props};

/// A header of an outgoing message: its name as set, a token, and its value as given.
#[js::must_root]
#[derive(core_runtime::Traceable)]
pub(super) struct Header {
    #[no_trace]
    pub(super) name: std::rc::Rc<str>,
    pub(super) value: Heap<Value>,
}

/// A `Buffer` a message queues until it has a socket it owns, and its callback: an entry of Node's
/// `outputData`.
#[js::must_root]
#[derive(core_runtime::Traceable)]
pub(super) struct Queued {
    pub(super) data: Heap<js::object::Object>,
    pub(super) callback: Option<Heap<Value>>,
}

/// The state of a client request.
#[js::must_root]
#[derive(core_runtime::Traceable, Default)]
pub(crate) struct ClientPart {
    pub(super) agent: Option<Heap<js::object::Object>>,
    /// The value of `path`.
    pub(super) path: Option<Heap<Value>>,
    /// The error `destroy` was given: Node's `kError`.
    pub(super) error: Option<Heap<Value>>,
    /// The error `onSocket` was given with a socket, while the socket is destroyed.
    pub(super) socket_error: Option<Heap<Value>>,
    /// The options of the request an agent queued until it has a socket: Node's
    /// `kRequestOptions`.
    pub(super) agent_options: Option<Heap<js::object::Object>>,
    /// The async context in which an agent queued the request, in which it gets a socket another
    /// request frees.
    pub(super) queued_context: Option<Heap<js::object::Object>>,
    /// The socket `onSocket` destroyed, until it finished.
    pub(super) destroyed_socket: Option<Heap<js::object::Object>>,
    /// Whether the `createConnection` option created a socket or failed.
    #[no_trace]
    pub(super) created: bool,
    /// While the request waits in its agent's queue: the ID of its event loop, which waits for this
    /// signal that `assigned` is set, and stops waiting if the signal is dropped.
    #[no_trace]
    pub(super) waiting: Option<(u64, Canceller)>,
    /// The socket and the error the queued request was given.
    pub(super) assigned: Option<(Heap<Value>, Heap<Value>)>,
}

/// The state of an `OutgoingMessage`.
#[core_runtime::jsclass(hidden)]
pub(crate) struct OutgoingState {
    /// The headers set, in the order they were first set: Node's `kOutHeaders`, `None` until a
    /// header is set.
    pub(super) headers: Option<Vec<Header>>,
    /// The headers `writeHead` was given without a header set before, which it sends without
    /// setting.
    pub(super) head_headers: Vec<Header>,
    /// The stored header block, until it is sent.
    #[no_trace]
    pub(super) header: Option<String>,
    /// Whether the header block was stored, which `headersSent` returns.
    #[no_trace]
    pub(super) header_stored: bool,
    /// The number of `cork` calls not undone.
    #[no_trace]
    pub(super) corked: f64,
    /// The error the message was destroyed with.
    pub(super) errored: Option<Heap<Value>>,
    /// The body bytes written, which `strictContentLength` checks.
    #[no_trace]
    pub(super) bytes_written: f64,
    #[no_trace]
    pub(super) high_water_mark: f64,
    /// Whether writing a body the status or method doesn't allow throws.
    #[no_trace]
    pub(super) reject_body_writes: bool,
    /// Whether `drain` is emitted once the message can be written to again.
    #[no_trace]
    pub(super) need_drain: bool,
    /// Whether `end` was called, which `finished` and `writableEnded` return.
    #[no_trace]
    pub(super) ended: bool,
    /// Whether `finish` was emitted.
    #[no_trace]
    pub(super) finish_emitted: bool,
    /// The callbacks of `end` calls, waiting for `finish` or for the last write to fail.
    pub(super) end_callbacks: Vec<Heap<Value>>,
    /// The error the end callbacks got when the last write failed, which the callbacks of later
    /// `end` calls get in the tick queue.
    pub(super) flush_error: Option<Heap<Value>>,
    /// Whether `close` was emitted, which `_closed` and `closed` return.
    #[no_trace]
    pub(super) closed: bool,
    /// Whether the message was destroyed, which `destroyed` returns.
    #[no_trace]
    pub(super) destroyed: bool,
    /// The socket, which `socket` and `connection` return.
    pub(super) socket: Option<Heap<js::object::Object>>,
    /// The bytes waiting for the socket.
    pub(super) output: VecDeque<Queued>,
    #[no_trace]
    pub(super) output_size: f64,
    /// The request a response responds to.
    pub(super) request: Option<Heap<js::object::Object>>,
    /// The connection of a response a listening server writes.
    pub(super) connection: Option<Heap<ConnectionStateImpl>>,
    /// Whether the message responds to a served request.
    #[no_trace]
    pub(super) served: bool,
    /// The head of a served request's response, from when the header block is stored until it is
    /// sent.
    #[no_trace]
    pub(super) head: Option<super::served::ResponseHead>,
    /// The state of a client request.
    pub(super) client: Option<ClientPart>,
    /// The lowercase names of the headers whose values are sent on one line: Node's
    /// `kUniqueHeaders`, from the `uniqueHeaders` option.
    #[no_trace]
    pub(super) unique_headers: Option<Vec<String>>,
}

#[core_runtime::jsmethods]
impl OutgoingState {}

/// The state of `message`, or `ERR_INVALID_THIS`.
pub(super) fn state_of<'s>(
    scope: &'s Scope<'_>,
    message: Object<'s>,
) -> Result<OutgoingState<'s>, ExnThrown> {
    outgoing_message_class::state_of(scope, message)
}

/// The state of `message`, if it is an `OutgoingMessage`.
pub(super) fn try_state_of<'s>(
    scope: &'s Scope<'_>,
    message: Object<'s>,
) -> Result<Option<OutgoingState<'s>>, ExnThrown> {
    outgoing_message_class::try_state_of(scope, message)
}

/// `ERR_HTTP_HEADERS_SENT` for `action`, such as "set".
pub(super) fn headers_sent(action: &str) -> NodeError {
    NodeError::new(
        ErrorKind::Error,
        "ERR_HTTP_HEADERS_SENT",
        format!("Cannot {action} headers after they are sent to the client"),
    )
}

/// The values of the header value `value`: its elements if it is an array, and itself otherwise.
pub(super) fn values<'s>(
    scope: &'s Scope<'_>,
    value: HandleValue<'s>,
) -> Result<Vec<HandleValue<'s>>, ExnThrown> {
    Ok(array_elements(scope, value)?.unwrap_or_else(|| vec![value]))
}

/// The pairs of a headers argument: the `[name, value]` pairs of an array of pairs, the names and
/// values of a flat array of names and values, or the enumerable own properties of an object.
/// `flat_only` reads an array as a flat array even if its first element is an array.
pub(super) fn header_args<'s>(
    scope: &'s Scope<'_>,
    headers: HandleValue<'s>,
    flat_only: bool,
) -> Result<Vec<(HandleValue<'s>, HandleValue<'s>)>, Thrown> {
    if let Some(items) = array_elements(scope, headers)? {
        let pairs_given = !flat_only
            && match items.first() {
                Some(first) => js::Array::as_array_or_array_proxy(scope, *first)?.is_some(),
                None => false,
            };
        if pairs_given {
            let mut pairs = Vec::with_capacity(items.len());
            for item in &items {
                let pair = Object::from_value_coerce(scope, *item)?;
                pairs.push((pair.get_element(scope, 0)?, pair.get_element(scope, 1)?));
            }
            return Ok(pairs);
        }
        if items.len() % 2 != 0 {
            return Err(
                NodeError::invalid_arg_value(scope, "headers", headers, "is invalid").into(),
            );
        }
        return Ok(items.chunks(2).map(|pair| (pair[0], pair[1])).collect());
    }
    let Ok(object) = Object::from_raw_value(scope, *headers) else {
        return Ok(Vec::new());
    };
    let mut pairs = Vec::new();
    for key in object.own_enumerable_keys(scope)? {
        pairs.push((key, crate::http::get_by_key(scope, object, key)?));
    }
    Ok(pairs)
}

/// The headers of the message of `state` as (name, value) pairs, where a value can be an array:
/// the headers set in the order they were set, then the headers `writeHead` was given without any
/// header set before.
pub(super) fn header_entries<'s>(
    scope: &'s Scope<'_>,
    state: &OutgoingState<'_>,
) -> Vec<(std::rc::Rc<str>, HandleValue<'s>)> {
    let data = state.data();
    data.headers
        .iter()
        .flatten()
        .chain(data.head_headers.iter())
        .map(|header| (header.name.clone(), header.value.get(scope)))
        .collect()
}

/// The lowercase names of the `uniqueHeaders` option `value`, or `None` if it isn't an array, as
/// Node.js's `parseUniqueHeadersOption` makes them.
pub(super) fn parse_unique_headers(
    scope: &Scope<'_>,
    value: HandleValue<'_>,
) -> Result<Option<Vec<String>>, ExnThrown> {
    let Some(names) = array_elements(scope, value)? else {
        return Ok(None);
    };
    let mut unique = Vec::with_capacity(names.len());
    for name in names {
        unique.push(String::from_jsval_throwing(scope, name, ())?.to_lowercase());
    }
    Ok(Some(unique))
}

/// Whether the header `name` is one of the `uniqueHeaders` of the message of `state`.
pub(super) fn is_unique(state: &OutgoingState<'_>, name: &str) -> bool {
    state.data().unique_headers.as_ref().is_some_and(|unique| {
        unique
            .iter()
            .any(|unique| unique.eq_ignore_ascii_case(name))
    })
}

/// The index of the header `name`, in any case, in `headers`.
fn find(headers: &[Header], name: &str) -> Option<usize> {
    headers
        .iter()
        .position(|header| header.name.eq_ignore_ascii_case(name))
}

/// Whether the characters `chars` are the ASCII string `ascii`, ignoring ASCII case.
fn chars_eq_ignore_case(chars: &js::string::StrChars<'_>, ascii: &str) -> bool {
    match chars {
        js::string::StrChars::Latin1(chars) => ascii.as_bytes().eq_ignore_ascii_case(chars),
        js::string::StrChars::TwoByte(units) => {
            ascii.len() == units.len()
                && ascii.bytes().zip(units.iter()).all(|(byte, &unit)| {
                    u8::try_from(unit).is_ok_and(|unit| unit.eq_ignore_ascii_case(&byte))
                })
        }
    }
}

/// The index of the header named by the string `name`, in any case, among the headers of the
/// message of `state`, and the result of `check` on the name's characters. The name is compared
/// in place, without converting it.
fn find_string<T>(
    scope: &Scope<'_>,
    state: &OutgoingState<'_>,
    name: HandleValue<'_>,
    check: impl FnOnce(&js::string::StrChars<'_>) -> T,
) -> Result<(Option<usize>, T), ExnThrown> {
    let name = js::JSString::from_value(scope, name)?;
    let data = state.data();
    // SAFETY: the closure makes no call into SpiderMonkey.
    unsafe {
        name.with_chars(scope, |chars| {
            let index = data.headers.as_ref().and_then(|headers| {
                headers
                    .iter()
                    .position(|header| chars_eq_ignore_case(&chars, &header.name))
            });
            (index, check(&chars))
        })
    }
}

/// The value of the header named by the string `name`, in any case, of the message of `state`, if
/// it is set.
fn header_value_of_string<'s>(
    scope: &'s Scope<'_>,
    state: &OutgoingState<'_>,
    name: HandleValue<'_>,
) -> Result<Option<HandleValue<'s>>, ExnThrown> {
    let (index, ()) = find_string(scope, state, name, |_| ())?;
    let data = state.data();
    Ok(index.and_then(|index| Some(data.headers.as_ref()?[index].value.get(scope))))
}

/// The value of the header `name` of the message of `state`, if it is set.
pub(super) fn header_value<'s>(
    scope: &'s Scope<'_>,
    state: &OutgoingState<'_>,
    name: &str,
) -> Option<HandleValue<'s>> {
    let data = state.data();
    let headers = data.headers.as_ref()?;
    find(headers, name).map(|index| headers[index].value.get(scope))
}

/// Set the header `name`, a valid token, to `value` on the message of `state`.
fn store_header_value(state: &OutgoingState<'_>, name: std::rc::Rc<str>, value: HandleValue<'_>) {
    let mut data = state.data_mut();
    let headers = data.headers.get_or_insert_with(Vec::new);
    match find(headers, &name) {
        Some(index) => {
            headers[index].name = name;
            headers[index].value.set(value.get());
        }
        None => headers.push(Header {
            name,
            value: Heap::from(value.get()),
        }),
    }
}

/// Remove the header named by the string `name` from the message `message`. Removing
/// `Connection`, `Content-Length` or `Transfer-Encoding` keeps the header block from adding it,
/// and removing `Date` clears `sendDate`.
fn remove_named(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    name: HandleValue<'_>,
) -> Result<(), Thrown> {
    if state.data().header_stored {
        return Err(headers_sent("remove").into());
    }
    const FLAGS: [(&str, &std::ffi::CStr); 4] = [
        ("connection", c"_removedConnection"),
        ("content-length", c"_removedContLen"),
        ("transfer-encoding", c"_removedTE"),
        ("date", c"sendDate"),
    ];
    let (_, flag) = find_string(scope, state, name, |chars| {
        FLAGS
            .into_iter()
            .find(|(header, _)| chars_eq_ignore_case(chars, header))
    })?;
    if let Some((header, flag)) = flag {
        message.set_property(scope, flag, header != "date")?;
    }
    // The index is found after the flag is set, since setting it can run a setter.
    let (index, ()) = find_string(scope, state, name, |_| ())?;
    if let Some(index) = index {
        if let Some(headers) = state.data_mut().headers.as_mut() {
            headers.remove(index);
        }
    }
    Ok(())
}

/// Set the headers of `message` from `headers`, as `writeHead` does once a header was set: from
/// an object, a flat array of names and values, or an array of `[name, value]` pairs. A flat
/// array replaces the headers it names, and keeps its own duplicates. The headers are set through
/// the methods of `message`, which code can replace.
fn apply_headers(
    scope: &Scope<'_>,
    message: Object<'_>,
    headers: HandleValue<'_>,
) -> Result<(), Thrown> {
    if js::Array::as_array_or_array_proxy(scope, headers)?.is_some() {
        let pairs = header_args(scope, headers, true)?;
        for (name, _) in &pairs {
            Function::call_by_name(scope, message.handle(), c"removeHeader", &[*name])?;
        }
        for (name, value) in pairs {
            if js::conversion::to_boolean(name) {
                Function::call_by_name(scope, message.handle(), c"appendHeader", &[name, value])?;
            }
        }
        return Ok(());
    }
    for (name, value) in header_args(scope, headers, true)? {
        if js::conversion::to_boolean(name) {
            Function::call_by_name(scope, message.handle(), c"setHeader", &[name, value])?;
        }
    }
    Ok(())
}

/// Store `headers` as the headers `writeHead` was given without any header set before, after
/// checking each name and value as `setHeader` does: from an object, a flat array of names and
/// values, or an array of pairs.
pub(super) fn store_head_headers(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    headers: HandleValue<'_>,
) -> Result<(), Thrown> {
    let mut entries = Vec::new();
    for (name, value) in header_args(scope, headers, false)? {
        let name = validate_name(scope, name)?;
        validate_value(scope, message, &name, value)?;
        entries.push((name, value));
    }
    state.data_mut().head_headers = entries
        .into_iter()
        .map(|(name, value)| Header {
            name,
            value: Heap::from(value.get()),
        })
        .collect();
    Ok(())
}

/// Store the header block of `message` through its `_implicitHeader`, unless it was stored.
pub(super) fn implicit_header(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
) -> Result<(), ExnThrown> {
    if state.data().header_stored {
        return Ok(());
    }
    call_method(
        scope,
        message,
        c"_implicitHeader",
        server_response_class::natives::implicit_header,
        &[],
        |scope| server_response_class::implicit_header(scope, message),
        |_| (),
    )
}

/// The tick callback that reports a failed write, whose payload is the message: call the
/// callback with the error, and emit it as `error` unless the message was destroyed.
fn report_write_error(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let message = js::function::cast_payload::<js::Object>(scope, payload);
    let error = args.get(0);
    let callback = args.get(1);
    if js::function::is_callable(callback) {
        Function::call(scope, HandleValue::undefined(), callback, &[error])?;
    }
    let destroyed = state_of(scope, message)?.data().destroyed;
    if !destroyed {
        crate::events::emit(scope, message, c"error", &[error])?;
    }
    Ok(js::value::undefined())
}

/// Report `error` to `callback` in the tick queue, and as an `error` event of `message` unless it
/// was destroyed, as Node.js's `onError` does.
pub(super) fn on_error(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    error: NodeError,
    callback: Option<HandleValue<'_>>,
) -> Result<(), ExnThrown> {
    let error = error.to_value(scope)?;
    let callback = callback.unwrap_or(HandleValue::undefined());
    if state.data().destroyed {
        return next_tick_call(scope, callback, &[error]);
    }
    js::jobs::queue_native_tick(scope, report_write_error, message, &[error, callback])
}

/// `ERR_STREAM_WRITE_AFTER_END`.
pub(crate) fn write_after_end() -> NodeError {
    NodeError::new(
        ErrorKind::Error,
        "ERR_STREAM_WRITE_AFTER_END",
        "write after end",
    )
}

/// The tick callback whose payload is a message: mark it destroyed and emit `close` on it, unless
/// it already emitted `close`.
pub(super) fn emit_close_tick(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    emit_close(
        scope,
        js::function::cast_payload::<js::Object>(scope, payload),
    )?;
    Ok(js::value::undefined())
}

/// Mark `message` destroyed and emit `close` on it, unless it already emitted `close`.
pub(super) fn emit_close(scope: &Scope<'_>, message: Object<'_>) -> Result<(), ExnThrown> {
    let state = state_of(scope, message)?;
    {
        let mut data = state.data_mut();
        if data.closed {
            return Ok(());
        }
        data.closed = true;
        data.destroyed = true;
    }
    message.set_property(scope, c"_closed", true)?;
    message.set_property(scope, c"destroyed", true)?;
    crate::events::emit(scope, message, c"close", &[])?;
    Ok(())
}

/// The own properties the `OutgoingMessage` constructor creates after those of `EventEmitter`, in
/// Node's order.
pub(crate) static OUTGOING_PROPERTIES: PropertyTemplate = PropertyTemplate::new(&[
    TemplateKey::Name(c"outputData"),
    TemplateKey::Name(c"outputSize"),
    TemplateKey::Name(c"writable"),
    TemplateKey::Name(c"destroyed"),
    TemplateKey::Name(c"_last"),
    TemplateKey::Name(c"chunkedEncoding"),
    TemplateKey::Name(c"shouldKeepAlive"),
    TemplateKey::Name(c"maxRequestsOnConnectionReached"),
    TemplateKey::Name(c"_defaultKeepAlive"),
    TemplateKey::Name(c"useChunkedEncodingByDefault"),
    TemplateKey::Name(c"sendDate"),
    TemplateKey::Name(c"_removedConnection"),
    TemplateKey::Name(c"_removedContLen"),
    TemplateKey::Name(c"_removedTE"),
    TemplateKey::Name(c"strictContentLength"),
    TemplateKey::Name(c"_contentLength"),
    TemplateKey::Name(c"_hasBody"),
    TemplateKey::Name(c"_trailer"),
    TemplateKey::Name(c"finished"),
    TemplateKey::Name(c"_headerSent"),
    TemplateKey::Name(c"_closed"),
    TemplateKey::Name(c"_header"),
    TemplateKey::Name(c"_keepAliveTimeout"),
    TemplateKey::Name(c"_onPendingData"),
]);

/// The values of the properties of an `OutgoingMessage` that differ between the kinds of
/// messages. The default holds the values `new OutgoingMessage()` gives them.
pub(super) struct OutgoingFields<'a> {
    /// `_last`.
    pub last: bool,
    pub should_keep_alive: bool,
    pub use_chunked_encoding_by_default: bool,
    pub send_date: bool,
    /// `_removedConnection`, `_removedContLen` and `_removedTE`.
    pub removed: bool,
    pub has_body: bool,
    /// `_keepAliveTimeout`, or `0` for `None`.
    pub keep_alive_timeout: Option<HandleValue<'a>>,
    /// `_onPendingData`, or a function that does nothing for `None`.
    pub on_pending_data: Option<Object<'a>>,
}

impl Default for OutgoingFields<'_> {
    fn default() -> Self {
        OutgoingFields {
            last: false,
            should_keep_alive: true,
            use_chunked_encoding_by_default: true,
            send_date: false,
            removed: false,
            has_body: true,
            keep_alive_timeout: None,
            on_pending_data: None,
        }
    }
}

/// Initialize `message` as an emitter, and create the own properties of an `OutgoingMessage` with
/// `fields` with `properties`, which writes to `message` as `init` creates properties. With
/// [`PropertyInit::Define`], `message` is an instance this crate created without `_events`.
pub(super) fn init_outgoing<'w>(
    scope: &'w Scope<'_>,
    message: Object<'w>,
    properties: &mut PropertyWriter<'w>,
    fields: &OutgoingFields<'w>,
    init: PropertyInit,
) -> Result<(), Thrown> {
    match init {
        PropertyInit::Define => crate::events::init_new_emitter(scope, message, properties)?,
        PropertyInit::Assign => crate::stream::stream_class::init(scope, message, None)?,
    }
    properties.continue_with(scope, &OUTGOING_PROPERTIES)?;
    properties.write(scope, c"outputData", *js::Array::new(scope, 0)?)?;
    properties.write(scope, c"outputSize", 0)?;
    properties.write(scope, c"writable", true)?;
    properties.write(scope, c"destroyed", false)?;
    properties.write(scope, c"_last", fields.last)?;
    properties.write(scope, c"chunkedEncoding", false)?;
    properties.write(scope, c"shouldKeepAlive", fields.should_keep_alive)?;
    properties.write(scope, c"maxRequestsOnConnectionReached", false)?;
    properties.write(scope, c"_defaultKeepAlive", true)?;
    properties.write(
        scope,
        c"useChunkedEncodingByDefault",
        fields.use_chunked_encoding_by_default,
    )?;
    properties.write(scope, c"sendDate", fields.send_date)?;
    properties.write(scope, c"_removedConnection", fields.removed)?;
    properties.write(scope, c"_removedContLen", fields.removed)?;
    properties.write(scope, c"_removedTE", fields.removed)?;
    properties.write(scope, c"strictContentLength", false)?;
    properties.write(scope, c"_contentLength", HandleValue::null())?;
    properties.write(scope, c"_hasBody", fields.has_body)?;
    properties.write(scope, c"_trailer", js::class::get_or_init_atom(scope, c"")?)?;
    properties.write(scope, c"finished", false)?;
    properties.write(scope, c"_headerSent", false)?;
    properties.write(scope, c"_closed", false)?;
    properties.write(scope, c"_header", HandleValue::null())?;
    match fields.keep_alive_timeout {
        Some(timeout) => properties.write(scope, c"_keepAliveTimeout", timeout)?,
        None => properties.write(scope, c"_keepAliveTimeout", 0)?,
    }
    match fields.on_pending_data {
        Some(function) => properties.write(scope, c"_onPendingData", function)?,
        None => properties.write(scope, c"_onPendingData", crate::support::nop(scope)?)?,
    }
    Ok(())
}

/// Store `options.highWaterMark`, the high water mark without a socket, and
/// `options.rejectNonStandardBodyWrites` in the state of `message`. A `highWaterMark` that isn't
/// a number gives the default high water mark.
fn store_options(
    scope: &Scope<'_>,
    message: Object<'_>,
    options: Option<HandleValue<'_>>,
) -> Result<(), Thrown> {
    let options = options.and_then(|options| Object::from_raw_value(scope, *options).ok());
    let option = |name| -> Result<HandleValue<'_>, ExnThrown> {
        match options {
            Some(options) => options.get_property(scope, name),
            None => Ok(HandleValue::undefined()),
        }
    };
    let high_water_mark = option(c"highWaterMark")?;
    let high_water_mark = number_or(
        high_water_mark,
        crate::stream::state::default_high_water_mark(false),
    );
    let reject = js::conversion::to_boolean(option(c"rejectNonStandardBodyWrites")?);
    let state = state_of(scope, message)?;
    let mut data = state.data_mut();
    data.high_water_mark = high_water_mark;
    data.reject_body_writes = reject;
    Ok(())
}

#[core_runtime::jsfunction_class(
    name = "OutgoingMessage",
    extends = "crate::stream::stream_class",
    state = "OutgoingState",
    invalid_this = "crate::errors::invalid_this"
)]
pub mod outgoing_message_class {
    use super::*;

    /// <https://nodejs.org/api/http.html#class-httpoutgoingmessage>: `options.highWaterMark` is the
    /// high water mark without a socket, and `options.rejectNonStandardBodyWrites` makes writing
    /// a body the method or status doesn't allow throw.
    #[constructor(length = 1)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        // SAFETY: `Assign` has no requirements.
        let mut properties =
            unsafe { this.property_writer(scope, &OUTGOING_PROPERTIES, PropertyInit::Assign) }?;
        init_outgoing(
            scope,
            this,
            &mut properties,
            &OutgoingFields::default(),
            PropertyInit::Assign,
        )?;
        properties.finish(scope)?;
        store_options(scope, this, options)
    }

    /// <https://nodejs.org/api/http.html#outgoingmessagesetheadername-value>
    pub fn set_header<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        name: HandleValue<'_>,
        value: HandleValue<'_>,
    ) -> Result<Object<'s>, Thrown> {
        let state = state_of(scope, this)?;
        if state.data().header_stored {
            return Err(headers_sent("set").into());
        }
        let name = validate_name(scope, name)?;
        validate_value(scope, this, &name, value)?;
        store_header_value(&state, name, value);
        Ok(this)
    }

    /// <https://nodejs.org/api/http.html#outgoingmessagesetheadersheaders>: set each header of
    /// `headers`, a `Headers` or a `Map`, with `setHeader`. The `set-cookie` values are set
    /// together.
    pub fn set_headers<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        headers: HandleValue<'_>,
    ) -> Result<Object<'s>, Thrown> {
        if state_of(scope, this)?.data().header_stored {
            return Err(headers_sent("set").into());
        }
        let map_like = match Object::from_raw_value(scope, *headers) {
            Ok(object) if !js::Array::is_array_or_array_proxy(scope, object.handle())? => {
                js::function::is_callable(object.get_property(scope, c"keys")?)
                    && js::function::is_callable(object.get_property(scope, c"get")?)
            }
            _ => false,
        };
        if !map_like {
            return Err(NodeError::invalid_arg_type(
                scope,
                "headers",
                "an instance of Headers or Map",
                headers,
            )
            .into());
        }
        let mut cookies = Vec::new();
        let items: Vec<HandleValue<'_>> = Vec::from_jsval(scope, headers, ())?;
        let mut entries = Vec::with_capacity(items.len());
        for item in items {
            let entry = Object::from_raw_value(scope, *item)?;
            entries.push((entry.get_element(scope, 0)?, entry.get_element(scope, 1)?));
        }
        for (name, value) in entries {
            if name.is_string() && String::from_jsval(scope, name, ())? == "set-cookie" {
                cookies.extend(values(scope, value)?);
                continue;
            }
            Function::call_by_name(scope, this.handle(), c"setHeader", &[name, value])?;
        }
        if !cookies.is_empty() {
            let cookies = js::Array::with_contents(scope, &cookies)?;
            Function::call_by_name(
                scope,
                this.handle(),
                c"setHeader",
                &[
                    js::class::get_or_init_atom(scope, c"set-cookie")?,
                    cookies.to_jsval_throwing(scope)?,
                ],
            )?;
        }
        Ok(this)
    }

    /// <https://nodejs.org/api/http.html#outgoingmessageappendheadername-value>
    pub fn append_header<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        name: HandleValue<'_>,
        value: HandleValue<'_>,
    ) -> Result<Object<'s>, Thrown> {
        let state = state_of(scope, this)?;
        if state.data().header_stored {
            return Err(headers_sent("append").into());
        }
        let text = validate_name(scope, name)?;
        validate_value(scope, this, &text, value)?;
        let Some(previous) = header_value(scope, &state, &text) else {
            store_header_value(&state, text, value);
            return Ok(this);
        };
        let existing = if let Some(array) = js::Array::as_array_or_array_proxy(scope, previous)? {
            array
        } else {
            let array = js::Array::with_contents(scope, &[previous])?;
            let list = array.to_jsval_throwing(scope)?;
            let mut data = state.data_mut();
            if let Some(headers) = data.headers.as_mut() {
                if let Some(index) = find(headers, &text) {
                    headers[index].value.set(list.get());
                }
            }
            *array
        };
        for item in values(scope, value)? {
            Function::call_by_name(scope, existing.handle(), c"push", &[item])?;
        }
        Ok(this)
    }

    /// <https://nodejs.org/api/http.html#outgoingmessagegetheadername>
    pub fn get_header<'s>(
        scope: &'s Scope<'_>,
        this: Object<'s>,
        name: HandleValue<'_>,
    ) -> Result<HandleValue<'s>, Thrown> {
        if !name.is_string() {
            validate_string(scope, name, "name")?;
        }
        let state = state_of(scope, this)?;
        Ok(header_value_of_string(scope, &state, name)?.unwrap_or(HandleValue::undefined()))
    }

    /// <https://nodejs.org/api/http.html#outgoingmessagegetheaders>
    pub fn get_headers<'s>(
        scope: &'s Scope<'_>,
        this: Object<'s>,
    ) -> Result<Object<'s>, ExnThrown> {
        let result = Object::new_with_null_prototype(scope)?;
        let state = state_of(scope, this)?;
        let entries: Vec<(String, HandleValue<'_>)> = {
            let data = state.data();
            data.headers
                .iter()
                .flatten()
                .map(|header| (header.name.to_ascii_lowercase(), header.value.get(scope)))
                .collect()
        };
        for (lower, value) in entries {
            let key = lower.as_str().to_jsval_throwing(scope)?;
            crate::http::set_by_key(scope, result, key, value)?;
        }
        Ok(result)
    }

    /// <https://nodejs.org/api/http.html#outgoingmessagegetheadernames>
    pub fn get_header_names<'s>(
        scope: &'s Scope<'_>,
        this: Object<'s>,
    ) -> Result<js::Array<'s>, ExnThrown> {
        let names: Vec<String> = {
            let state = state_of(scope, this)?;
            let data = state.data();
            data.headers
                .iter()
                .flatten()
                .map(|header| header.name.to_ascii_lowercase())
                .collect()
        };
        let names = names
            .iter()
            .map(|name| name.as_str().to_jsval_throwing(scope))
            .collect::<Result<Vec<_>, _>>()?;
        js::Array::with_contents(scope, &names)
    }

    /// <https://nodejs.org/api/http.html#outgoingmessagegetrawheadernames>
    pub fn get_raw_header_names<'s>(
        scope: &'s Scope<'_>,
        this: Object<'s>,
    ) -> Result<js::Array<'s>, ExnThrown> {
        let names: Vec<String> = {
            let state = state_of(scope, this)?;
            let data = state.data();
            data.headers
                .iter()
                .flatten()
                .map(|header| header.name.to_string())
                .collect()
        };
        let names = names
            .iter()
            .map(|name| name.as_str().to_jsval_throwing(scope))
            .collect::<Result<Vec<_>, _>>()?;
        js::Array::with_contents(scope, &names)
    }

    /// <https://nodejs.org/api/http.html#outgoingmessagehasheadername>
    pub fn has_header(
        scope: &Scope<'_>,
        this: Object<'_>,
        name: HandleValue<'_>,
    ) -> Result<bool, Thrown> {
        if !name.is_string() {
            validate_string(scope, name, "name")?;
        }
        let state = state_of(scope, this)?;
        Ok(header_value_of_string(scope, &state, name)?.is_some())
    }

    /// <https://nodejs.org/api/http.html#outgoingmessageremoveheadername>
    pub fn remove_header(
        scope: &Scope<'_>,
        this: Object<'_>,
        name: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        if !name.is_string() {
            validate_string(scope, name, "name")?;
        }
        let state = state_of(scope, this)?;
        remove_named(scope, this, &state, name)
    }

    /// <https://nodejs.org/api/http.html#outgoingmessageflushheaders>
    pub fn flush_headers(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        super::super::wire::flush_headers(scope, this, &state)
    }

    /// <https://nodejs.org/api/http.html#outgoingmessagewritechunk-encoding-callback>: `false`
    /// once the socket queues its high water mark or more, and `drain` follows once it wrote
    /// everything.
    #[method(length = 3)]
    pub fn write(
        scope: &Scope<'_>,
        this: Object<'_>,
        chunk: HandleValue<'_>,
        encoding: Option<HandleValue<'_>>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<bool, Thrown> {
        let (encoding, callback) = match encoding {
            Some(encoding) if js::function::is_callable(encoding) => (None, Some(encoding)),
            _ => (encoding, callback),
        };
        let callback = callback.filter(|callback| js::function::is_callable(*callback));
        let state = state_of(scope, this)?;
        let room =
            super::super::wire::write(scope, this, &state, chunk, encoding, callback, false, None)?;
        if !room {
            state.data_mut().need_drain = true;
        }
        Ok(room)
    }

    /// <https://nodejs.org/api/http.html#outgoingmessageendchunk-encoding-callback>
    #[method(length = 3)]
    pub fn end<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        chunk: Option<HandleValue<'_>>,
        encoding: Option<HandleValue<'_>>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let (chunk, encoding, callback) = match (chunk, encoding) {
            (Some(chunk), _) if js::function::is_callable(chunk) => (None, None, Some(chunk)),
            (chunk, Some(encoding)) if js::function::is_callable(encoding) => {
                (chunk, None, Some(encoding))
            }
            (chunk, encoding) => (chunk, encoding, callback),
        };
        let callback = callback.filter(|callback| js::function::is_callable(*callback));
        let chunk = chunk.filter(|chunk| js::conversion::to_boolean(*chunk));
        let state = state_of(scope, this)?;
        super::super::wire::end(scope, this, &state, chunk, encoding, callback)?;
        Ok(this)
    }

    /// <https://nodejs.org/api/http.html#outgoingmessagesettimeoutmsecs-callback>: sets the
    /// timeout of the socket, once the message has one. `callback` becomes a `timeout` listener.
    #[method(length = 2)]
    pub fn set_timeout<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        msecs: Option<HandleValue<'_>>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        let msecs = msecs.unwrap_or(HandleValue::undefined());
        if let Some(callback) = callback.filter(|callback| js::conversion::to_boolean(*callback)) {
            let timeout = js::class::get_or_init_atom(scope, c"timeout")?;
            Function::call_by_name(scope, this.handle(), c"on", &[timeout, callback])?;
        }
        let state = state_of(scope, this)?;
        let socket = state.data().socket.get(scope);
        match socket {
            Some(socket) => {
                Function::call_by_name(scope, socket.handle(), c"setTimeout", &[msecs])?;
            }
            None => {
                let set = Function::new_callback(scope, c"", 1, set_socket_timeout, msecs)?;
                crate::events::listen(scope, this, c"once", c"socket", *set)?;
            }
        }
        Ok(this)
    }

    /// <https://nodejs.org/api/http.html#outgoingmessageaddtrailersheaders>: the trailers a
    /// chunked message sends after its last chunk, from an object or an array of pairs. An
    /// array value is a line per element.
    pub fn add_trailers(
        scope: &Scope<'_>,
        this: Object<'_>,
        headers: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        this.set_property(scope, c"_trailer", "")?;
        let headers = Object::from_value_coerce(scope, headers)?;
        let keys = headers.own_enumerable_keys(scope)?;
        let is_array = js::Array::is_array_or_array_proxy(scope, headers.handle())?;
        let state = state_of(scope, this)?;
        let mut trailer = String::new();
        for key in keys {
            let (field, value) = if is_array {
                let entry = crate::http::get_by_key(scope, headers, key)?;
                let entry = Object::from_value_coerce(scope, entry)?;
                (entry.get_element(scope, 0)?, entry.get_element(scope, 1)?)
            } else {
                (key, crate::http::get_by_key(scope, headers, key)?)
            };
            super::super::module::validate_header_name(scope, field, Some("Trailer name".into()))?;
            let field = String::from_jsval(scope, field, ())?;
            let array = js::Array::as_array_or_array_proxy(scope, value)?;
            let items = match array {
                Some(_) => Some(crate::support::list_from_array_like(scope, value)?),
                None => None,
            };
            let lines = match (array, items) {
                (_, Some(items)) if items.len() > 1 && !is_unique(&state, &field) => items,
                (Some(array), _) => {
                    let separator = js::class::get_or_init_atom(scope, c"; ")?;
                    vec![Function::call_by_name(
                        scope,
                        array.handle(),
                        c"join",
                        &[separator],
                    )?]
                }
                _ => vec![value],
            };
            for value in lines {
                let value = js::JSString::from_value(scope, value)?;
                trailer.push_str(&field);
                trailer.push_str(": ");
                let start = trailer.len();
                value.push_utf8(scope, &mut trailer)?;
                let value = &trailer[start..];
                if has_invalid_header_char(value)
                    && (!super::super::lenient_headers(scope, this)?
                        || has_invalid_header_char_with(value, true))
                {
                    return Err(NodeError::new(
                        ErrorKind::TypeError,
                        "ERR_INVALID_CHAR",
                        format!("Invalid character in trailer content [\"{field}\"]"),
                    )
                    .into());
                }
                trailer.push_str("\r\n");
                // Each line is appended to `_trailer` before the next is checked, as in Node.js.
                this.set_property(scope, c"_trailer", trailer.as_str())?;
            }
        }
        Ok(())
    }

    /// <https://nodejs.org/api/http.html#outgoingmessagedestroyerror>: destroys the socket with
    /// `error`, or emits `close` in the tick queue without a socket.
    #[method(length = 1)]
    pub fn destroy<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        error: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        let state = state_of(scope, this)?;
        let error = error.unwrap_or(HandleValue::undefined());
        {
            let mut data = state.data_mut();
            if data.destroyed {
                return Ok(this);
            }
            data.destroyed = true;
            data.errored = Some(Heap::from(error.get()));
        }
        this.set_property(scope, c"destroyed", true)?;
        let socket = state.data().socket.get(scope);
        match socket {
            Some(socket) => {
                Function::call_by_name(scope, socket.handle(), c"destroy", &[error])?;
            }
            None => js::jobs::queue_native_tick(scope, emit_close_tick, this, &[])?,
        }
        Ok(this)
    }

    /// <https://nodejs.org/api/http.html#outgoingmessagecork>: count the call in
    /// `writableCorked`, and cork the socket, if the message has one.
    pub fn cork(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        let socket = {
            let mut data = state.data_mut();
            data.corked += 1.0;
            data.socket.get(scope)
        };
        if let Some(socket) = socket {
            if crate::support::has_method(scope, socket, c"cork")? {
                Function::call_by_name(scope, socket.handle(), c"cork", js::function::EmptyArgs)?;
            }
        }
        Ok(())
    }

    /// <https://nodejs.org/api/http.html#outgoingmessageuncork>: undo a `cork` call, and uncork
    /// the socket, if the message has one.
    pub fn uncork(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        let socket = {
            let mut data = state.data_mut();
            data.corked -= 1.0;
            data.socket.get(scope)
        };
        if let Some(socket) = socket {
            if crate::support::has_method(scope, socket, c"uncork")? {
                Function::call_by_name(scope, socket.handle(), c"uncork", js::function::EmptyArgs)?;
            }
        }
        Ok(())
    }

    /// Write what the message queued to its socket, as Node.js's `_flush` does.
    #[method(name = "_flush")]
    pub fn flush_impl(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        super::super::wire::flush(scope, this, &state)
    }

    /// Emit `error` with `ERR_STREAM_CANNOT_PIPE`, since a message can only be written to.
    pub fn pipe(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let error = NodeError::new(
            ErrorKind::Error,
            "ERR_STREAM_CANNOT_PIPE",
            "Cannot pipe, not readable",
        )
        .to_value(scope)?;
        crate::events::emit(scope, this, c"error", &[error])?;
        Ok(())
    }

    /// Emit `prefinish`, as Node.js's `_finish` does once all data was handed to the socket.
    #[method(name = "_finish")]
    pub fn finish_impl(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        crate::events::emit(scope, this, c"prefinish", &[])?;
        Ok(())
    }

    /// Store the header block before the first write, which a subclass implements. This one
    /// throws `ERR_METHOD_NOT_IMPLEMENTED`, as Node.js's does.
    #[method(name = "_implicitHeader")]
    pub fn implicit_header_impl() -> Result<(), NodeError> {
        Err(NodeError::not_implemented("_implicitHeader()"))
    }

    /// Define the accessors over the message's state.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        for name in [c"socket", c"connection"] {
            let getter = Function::new_callback(scope, name, 0, get_socket, ())?;
            let setter = Function::new_callback(scope, name, 1, set_socket, ())?;
            proto.define_accessor(scope, name, Some(*getter), Some(*setter), 0)?;
        }
        let name = c"kHighWaterMark";
        let getter = Function::new_callback(scope, name, 0, get_high_water_mark, ())?;
        let setter = Function::new_callback(scope, name, 1, set_high_water_mark, ())?;
        let id = K_HIGH_WATER_MARK.id(scope)?;
        proto.define_accessor_by_id(scope, id, Some(*getter), Some(*setter), 0)?;
        for (index, name) in OUTGOING_GETTERS.iter().enumerate() {
            let flags = if *name == c"headersSent" {
                js::class_spec::JSPROP_ENUMERATE as u32
            } else {
                0
            };
            let getter = Function::new_callback(scope, name, 0, outgoing_getter, index as f64)?;
            proto.define_accessor(scope, name, Some(*getter), None, flags)?;
        }
        Ok(())
    }
}

/// Node's `kHighWaterMark`, the key of the accessor over the high water mark a message has without
/// a socket.
pub(crate) static K_HIGH_WATER_MARK: js::symbol::CachedSymbol =
    js::symbol::CachedSymbol::new(c"kHighWaterMark");

/// The getter of `kHighWaterMark`: the high water mark of the message without a socket, or
/// `undefined` for an object that isn't an `OutgoingMessage`.
fn get_high_water_mark(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = Object::from_raw_value(scope, args.this()).map_err(|e| e.throw(scope))?;
    Ok(match try_state_of(scope, this)? {
        Some(state) => js::value::from_f64(state.data().high_water_mark),
        None => js::value::undefined(),
    })
}

/// The setter of `kHighWaterMark`: set the high water mark of the message without a socket to
/// the value converted to a number. It has no effect on an object that isn't an
/// `OutgoingMessage`.
fn set_high_water_mark(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = Object::from_raw_value(scope, args.this()).map_err(|e| e.throw(scope))?;
    if let Some(state) = try_state_of(scope, this)? {
        let mark = f64::from_jsval_throwing(scope, args.get(0), ())?;
        state.data_mut().high_water_mark = mark;
    }
    Ok(js::value::undefined())
}

/// The names of the getters [`outgoing_getter`] implements, in the order of their payloads.
const OUTGOING_GETTERS: [&std::ffi::CStr; 10] = [
    c"headersSent",
    c"writableEnded",
    c"writableFinished",
    c"writableNeedDrain",
    c"closed",
    c"errored",
    c"writableLength",
    c"writableHighWaterMark",
    c"writableCorked",
    c"writableObjectMode",
];

/// The `writableLength` of `socket`.
pub(super) fn socket_writable_length(
    scope: &Scope<'_>,
    socket: Object<'_>,
) -> Result<f64, ExnThrown> {
    if let Some(side) = crate::stream::state::WritableSide::try_of(scope, socket)? {
        return Ok(side.length());
    }
    socket.num(scope, c"writableLength")
}

/// The getter of the `OutgoingMessage` property whose index in [`OUTGOING_GETTERS`] is the
/// payload: whether the header block was stored, whether `end` was called, whether the message
/// finished and its socket wrote everything, whether `drain` is due, whether the message emitted
/// `close`, the error it was destroyed with, the bytes it and its socket haven't written, the
/// high water mark of its socket or its own, the number of `cork` calls not undone, and `false`.
/// For an object that isn't an `OutgoingMessage`, such as the prototype, they are what Node.js's
/// getters compute from its missing properties: `false`, `NaN` and `undefined`.
fn outgoing_getter(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = Object::from_raw_value(scope, args.this()).map_err(|e| e.throw(scope))?;
    let index = payload.to_number() as usize;
    let Some(state) = try_state_of(scope, this)? else {
        return Ok(match index {
            0 | 9 => js::value::from_bool(false),
            6 => js::value::from_f64(f64::NAN),
            _ => js::value::undefined(),
        });
    };
    let socket = state.data().socket.get(scope);
    let socket_length = |scope: &Scope<'_>| -> Result<f64, ExnThrown> {
        match socket {
            Some(socket) => socket_writable_length(scope, socket),
            None => Ok(0.0),
        }
    };
    Ok(match index {
        0 => js::value::from_bool(state.data().header_stored),
        1 => js::value::from_bool(state.data().ended),
        2 => {
            let (ended, output) = {
                let data = state.data();
                (data.ended, data.output_size)
            };
            js::value::from_bool(ended && output == 0.0 && socket_length(scope)? == 0.0)
        }
        3 => js::value::from_bool(state.data().need_drain),
        4 => js::value::from_bool(state.data().closed),
        5 => match state.data().errored.as_ref() {
            Some(error) => error.get(scope).get(),
            None => js::value::null(),
        },
        6 => js::value::from_f64(super::wire::writable_length(scope, &state)?),
        7 => match socket {
            Some(socket) => {
                let mark = socket.get_property(scope, c"writableHighWaterMark")?;
                if mark.is_number() {
                    mark.get()
                } else {
                    js::value::from_f64(state.data().high_water_mark)
                }
            }
            None => js::value::from_f64(state.data().high_water_mark),
        },
        8 => js::value::from_f64(state.data().corked),
        _ => js::value::from_bool(false),
    })
}

/// The getter of `socket` and `connection`.
fn get_socket(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = Object::from_raw_value(scope, args.this()).map_err(|e| e.throw(scope))?;
    let socket = match try_state_of(scope, this)? {
        Some(state) => state.data().socket.get(scope),
        None => None,
    };
    Ok(socket.map_or(js::value::null(), |socket| socket.as_value()))
}

/// Make `socket` the socket of the message of `state`, or leave the message without one for
/// `None`. The new socket is corked and the old one uncorked as many times as the message is
/// corked, as Node.js's `socket` setter does.
fn store_socket(
    scope: &Scope<'_>,
    state: &OutgoingState<'_>,
    socket: Option<Object<'_>>,
) -> Result<(), ExnThrown> {
    let (old, corked) = {
        let data = state.data();
        (data.socket.get(scope), data.corked)
    };
    for _ in 0..corked as u32 {
        if let Some(socket) = socket {
            Function::call_by_name(scope, socket.handle(), c"cork", js::function::EmptyArgs)?;
        }
        if let Some(old) = old {
            Function::call_by_name(scope, old.handle(), c"uncork", js::function::EmptyArgs)?;
        }
    }
    state.data_mut().socket = socket.map(Heap::from);
    Ok(())
}

/// The setter of `socket` and `connection`.
fn set_socket(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = Object::from_raw_value(scope, args.this()).map_err(|e| e.throw(scope))?;
    let Some(state) = try_state_of(scope, this)? else {
        return Ok(js::value::undefined());
    };
    let socket = Object::from_value(scope, args.get(0)).ok();
    store_socket(scope, &state, socket)?;
    Ok(js::value::undefined())
}

/// The `socket` listener of `setTimeout`, whose payload is the timeout: set the timeout of the
/// socket.
fn set_socket_timeout(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = Object::from_jsval_throwing(scope, args.get(0), ())?;
    Function::call_by_name(scope, socket.handle(), c"setTimeout", &[payload])?;
    Ok(js::value::undefined())
}

/// The `close` listener a response adds to the socket it is assigned, whose `this` is the socket:
/// emit `close` on the socket's `_httpMessage`, as Node.js's `onServerResponseClose` does.
fn on_server_response_close(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = crate::support::this_object(scope, &args)?;
    let message = socket.get_property(scope, c"_httpMessage")?;
    if let Ok(message) = Object::from_raw_value(scope, *message) {
        if try_state_of(scope, message)?.is_some() {
            emit_close(scope, message)?;
        }
    }
    Ok(js::value::undefined())
}

/// The shared [`on_server_response_close`] function.
fn server_response_close_listener<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
    crate::support::shared_named_function(
        scope,
        on_server_response_close,
        c"onServerResponseClose",
        0,
    )
}

/// Make `socket` the socket of the response `response`, which writes to it, as Node.js's
/// `assignSocket` does: `socket._httpMessage` becomes the response, and `close` on the socket
/// emits `close` on the response, which a [`HostSocket`] does without a listener.
pub(super) fn assign_socket(
    scope: &Scope<'_>,
    response: Object<'_>,
    socket: Object<'_>,
) -> Result<(), ExnThrown> {
    let state = state_of(scope, response)?;
    if let Ok(socket) = socket.cast::<HostSocket>() {
        socket.data_mut().owner = Some(Heap::from(response));
    } else {
        socket.set_property(scope, c"_httpMessage", response)?;
        let listener = server_response_close_listener(scope)?;
        crate::events::listen(scope, socket, c"on", c"close", listener)?;
    }
    store_socket(scope, &state, Some(socket))?;
    let connection = state.data().connection.get(scope);
    if let Some(connection) = connection {
        connection.data_mut().current = Some(Heap::from(response));
    }
    crate::events::emit(
        scope,
        response,
        c"socket",
        &[socket.to_jsval_throwing(scope)?],
    )?;
    super::wire::flush(scope, response, &state)
}

/// The own properties the `ServerResponse` constructor creates after those of `OutgoingMessage`,
/// and `_maxRequestsPerSocket`, which a listening server's responses get, in Node's order.
pub(crate) static RESPONSE_PROPERTIES: PropertyTemplate = PropertyTemplate::new(&[
    TemplateKey::Name(c"req"),
    TemplateKey::Name(c"_sent100"),
    TemplateKey::Name(c"_expect_continue"),
    TemplateKey::Name(c"_maxRequestsPerSocket"),
]);

/// The values a listening server gives the properties of a response to a request it parsed.
pub(super) struct ConnectionFields<'a> {
    pub keep_alive: bool,
    pub keep_alive_timeout: HandleValue<'a>,
    pub max_requests_per_socket: HandleValue<'a>,
    pub on_pending_data: Option<Object<'a>>,
}

/// The method and HTTP version of the request a response responds to.
pub(super) struct RequestLine<'a> {
    pub method: &'a str,
    pub version: (u32, u32),
}

/// A new `ServerResponse` to `req`, as `new ServerResponse(req, options)` creates it with the
/// module's own constructor, and the assignments of a listening server's `connection` fields that
/// follow it. `line` is the method and version of `req`, which are read from `req` without it.
/// `high_water_mark` and `reject_body_writes` are the options' `highWaterMark` and
/// `rejectNonStandardBodyWrites`.
pub(super) fn new_response<'s>(
    scope: &'s Scope<'_>,
    req: Object<'_>,
    line: Option<RequestLine<'_>>,
    connection: Option<ConnectionFields<'_>>,
    high_water_mark: f64,
    reject_body_writes: bool,
) -> Result<Object<'s>, ExnThrown> {
    let response = server_response_class::new_instance(scope)?;
    // SAFETY: `response` was just created, and nothing else references it.
    unsafe {
        init_response(
            scope,
            response,
            Some((req, line)),
            connection,
            PropertyInit::Define,
        )
    }
    .map_err(|thrown| thrown.throw(scope))?;
    let state = state_of(scope, response)?;
    let mut data = state.data_mut();
    data.high_water_mark = high_water_mark;
    data.reject_body_writes = reject_body_writes;
    drop(data);
    publish_created(scope, req.to_jsval_throwing(scope)?, response)?;
    Ok(response)
}

/// Publish the new response `response` to `request` on the `http.server.response.created`
/// channel.
fn publish_created(
    scope: &Scope<'_>,
    request: HandleValue<'_>,
    response: Object<'_>,
) -> Result<(), ExnThrown> {
    publish(scope, Topic::HttpServerResponseCreated, |message| {
        message.set_property(scope, c"request", request)?;
        message.set_property(scope, c"response", response)
    })
}

/// Initialize `response` as the `ServerResponse` constructor does for `req`, with the fields of
/// `connection`, creating its properties as `init` creates them. The method and version of `req`
/// are read from it unless they are given. The response to a `HEAD` request has no body, and the
/// response to an HTTP/1.0 request closes the connection, unless `connection` keeps it alive, and
/// uses chunked encoding only if the request's `TE` header names it.
///
/// # Safety
///
/// With [`PropertyInit::Define`], `response` is an instance [`new_response`] created that nothing
/// else references.
unsafe fn init_response<'w>(
    scope: &'w Scope<'_>,
    response: Object<'w>,
    req: Option<(Object<'_>, Option<RequestLine<'_>>)>,
    connection: Option<ConnectionFields<'_>>,
    init: PropertyInit,
) -> Result<(), Thrown> {
    let mut fields = OutgoingFields {
        send_date: true,
        ..OutgoingFields::default()
    };
    if let Some((req, line)) = &req {
        let (head, before_1_1) = match line {
            Some(line) => (
                line.method == "HEAD",
                line.version.0 < 1 || line.version.1 < 1,
            ),
            None => {
                let method = req.get_property(scope, c"method")?;
                let head = crate::support::is_str(scope, method, c"HEAD")?;
                let major = req.get_property(scope, c"httpVersionMajor")?;
                let minor = req.get_property(scope, c"httpVersionMinor")?;
                let before_1_1 = (major.is_number() && major.to_number() < 1.0)
                    || (minor.is_number() && minor.to_number() < 1.0);
                (head, before_1_1)
            }
        };
        if head {
            fields.has_body = false;
        }
        if before_1_1 {
            let te = super::incoming::header_text(scope, *req, "te")?.unwrap_or_default();
            fields.use_chunked_encoding_by_default = super::wire::has_word(&te, "chunked");
            fields.should_keep_alive = false;
        }
    }
    if let Some(connection) = &connection {
        fields.should_keep_alive = connection.keep_alive;
        fields.keep_alive_timeout = Some(connection.keep_alive_timeout);
        fields.on_pending_data = connection.on_pending_data;
    }
    // SAFETY: the caller guarantees the requirements of `Define`. Only the writer's own reads run
    // JavaScript that can reach `response`, until it is flushed.
    let mut properties = unsafe { response.property_writer(scope, &EMITTER_PROPERTIES, init) }?;
    init_outgoing(scope, response, &mut properties, &fields, init)?;
    properties.continue_with(scope, &RESPONSE_PROPERTIES)?;
    match req {
        Some((req, _)) => {
            let state = state_of(scope, response)?;
            state.data_mut().request = Some(Heap::from(req));
            properties.write(scope, c"req", req)?;
        }
        None => properties.write(scope, c"req", HandleValue::undefined())?,
    }
    properties.write(scope, c"_sent100", false)?;
    properties.write(scope, c"_expect_continue", false)?;
    if let Some(connection) = connection {
        properties.write(
            scope,
            c"_maxRequestsPerSocket",
            connection.max_requests_per_socket,
        )?;
    }
    Ok(properties.finish(scope)?)
}

#[core_runtime::jsfunction_class(
    name = "ServerResponse",
    extends = "super::outgoing_message_class",
    templates = "EMITTER_PROPERTIES, OUTGOING_PROPERTIES, RESPONSE_PROPERTIES"
)]
pub mod server_response_class {
    use super::*;

    /// <https://nodejs.org/api/http.html#class-httpserverresponse>: the response to `req`. It
    /// writes to the socket `assignSocket` gives it. The response to a `HEAD` request has no body, and the response to an HTTP/1.0
    /// request closes the connection and uses chunked encoding only if the request's `TE` header
    /// names it.
    #[constructor(length = 2)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        req: Option<HandleValue<'_>>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let request = req.unwrap_or(HandleValue::undefined());
        let req = Object::from_raw_value(scope, *request).ok();
        let req = req.map(|req| (req, None));
        // SAFETY: `Assign` has no requirements.
        unsafe { init_response(scope, this, req, None, PropertyInit::Assign) }?;
        store_options(scope, this, options)?;
        Ok(publish_created(scope, request, this)?)
    }

    /// Make `socket` the socket the response writes to, emit `socket`, and write what the response
    /// queued. Throws `ERR_HTTP_SOCKET_ASSIGNED` if the socket has a response.
    pub fn assign_socket(
        scope: &Scope<'_>,
        this: Object<'_>,
        socket: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let socket =
            Object::from_raw_value(scope, *socket).map_err(|e| Thrown::from(e.throw(scope)))?;
        let assigned = match socket.cast::<HostSocket>() {
            Ok(socket) => socket.data().owner.is_some(),
            Err(_) => js::conversion::to_boolean(socket.get_property(scope, c"_httpMessage")?),
        };
        if assigned {
            return Err(NodeError::new(
                ErrorKind::Error,
                "ERR_HTTP_SOCKET_ASSIGNED",
                "ServerResponse has an already assigned socket",
            )
            .into());
        }
        Ok(super::assign_socket(scope, this, socket)?)
    }

    /// Stop writing to `socket`.
    pub fn detach_socket(
        scope: &Scope<'_>,
        this: Object<'_>,
        socket: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        let state = state_of(scope, this)?;
        super::store_socket(scope, &state, None)?;
        let connection = state.data().connection.get(scope);
        if let Some(connection) = connection {
            let mut data = connection.data_mut();
            if data
                .current
                .get(scope)
                .is_some_and(|current| current.handle().get() == this.handle().get())
            {
                data.current = None;
            }
        }
        if let Ok(socket) = Object::from_raw_value(scope, *socket) {
            if let Ok(socket) = socket.cast::<HostSocket>() {
                socket.data_mut().owner = None;
                return Ok(());
            }
            let listener = super::server_response_close_listener(scope)?;
            crate::events::listen(scope, socket, c"removeListener", c"close", listener)?;
            socket.set_property(scope, c"_httpMessage", HandleValue::null())?;
        }
        Ok(())
    }

    /// Emit `prefinish`, as Node.js's `_finish` does once all data was handed to the socket.
    #[method(name = "_finish")]
    pub fn finish_impl(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        crate::events::emit(scope, this, c"prefinish", &[])?;
        Ok(())
    }

    /// Write an informational response with `statusCode` and `headers` before the response. For a
    /// served request's response, it has no effect besides checking its arguments and calling
    /// `callback`.
    #[method(length = 3)]
    pub fn write_information(
        scope: &Scope<'_>,
        this: Object<'_>,
        status: HandleValue<'_>,
        headers: Option<HandleValue<'_>>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        super::super::wire::write_information(scope, this, &state, status, headers, callback)
    }

    /// <https://nodejs.org/api/http.html#responsewriteheadstatuscode-statusmessage-headers>:
    /// `statusCode` is truncated to an integer, as with `statusCode | 0`.
    #[method(length = 3)]
    pub fn write_head<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        status: HandleValue<'_>,
        message: Option<HandleValue<'_>>,
        headers: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let state = state_of(scope, this)?;
        if state.data().header_stored {
            return Err(headers_sent("write").into());
        }
        let code = crate::support::to_int32(f64::from_jsval(scope, status, ())?);
        if !(100..=999).contains(&code) {
            let options = crate::inspect::InspectOptions::current(scope)?;
            let shown = crate::inspect::format(
                scope,
                &[js::class::get_or_init_atom(scope, c"%s")?, status],
                &options,
            )?;
            return Err(NodeError::new(
                ErrorKind::RangeError,
                "ERR_HTTP_INVALID_STATUS_CODE",
                format!("Invalid status code: {shown}"),
            )
            .into());
        }
        let headers = match message {
            Some(message) if message.is_string() => {
                this.set_property(scope, c"statusMessage", message)?;
                headers
            }
            message => {
                if !js::conversion::to_boolean(this.get_property(scope, c"statusMessage")?) {
                    let text = status_text(code as u16).unwrap_or("unknown");
                    this.set_property(scope, c"statusMessage", text)?;
                }
                headers
                    .filter(|headers| !headers.is_null_or_undefined())
                    .or(message)
            }
        };
        this.set_property(scope, c"statusCode", code)?;
        // Headers given with headers set before are set too. Without, they are only sent.
        let progressive = state.data().headers.is_some();
        if let Some(headers) = headers.filter(|_| progressive) {
            super::apply_headers(scope, this, headers)?;
        }
        let status_message = this.get_property(scope, c"statusMessage")?;
        let status_message = String::from_jsval(scope, status_message, ())?;
        if has_invalid_header_char(&status_message) {
            return Err(NodeError::new(
                ErrorKind::TypeError,
                "ERR_INVALID_CHAR",
                "Invalid character in statusMessage",
            )
            .into());
        }
        if platform::http::status_forbids_content(code as u16) {
            this.set_property(scope, c"_hasBody", false)?;
        }
        if js::conversion::to_boolean(this.get_property(scope, c"_expect_continue")?)
            && !js::conversion::to_boolean(this.get_property(scope, c"_sent100")?)
        {
            this.set_property(scope, c"shouldKeepAlive", false)?;
        }
        if let Some(headers) =
            headers.filter(|headers| !progressive && js::conversion::to_boolean(*headers))
        {
            super::store_head_headers(scope, this, &state, headers)?;
        }
        let line = super::super::wire::status_line(code, &status_message);
        let stored = super::super::wire::store_header(scope, this, &state, &line);
        if let Err(thrown) = stored {
            state.data_mut().head_headers.clear();
            return Err(thrown);
        }
        Ok(this)
    }

    /// Call `this.writeHead(this.statusCode)`, as the first `write` or `end` does.
    #[method(name = "_implicitHeader")]
    pub fn implicit_header(scope: &Scope<'_>, this: Object<'_>) -> Result<(), Thrown> {
        let status = this.get_property(scope, c"statusCode")?;
        Ok(call_method(
            scope,
            this,
            c"writeHead",
            natives::write_head,
            &[status],
            |scope| write_head(scope, this, status, None, None).map(|_| ()),
            |_| (),
        )?)
    }

    /// Define `writeHeader`, the same function as `writeHead`, and `statusCode` and
    /// `statusMessage` with their defaults.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        let enumerable = js::class_spec::JSPROP_ENUMERATE as u32;
        let write_head = proto.get_property(scope, c"writeHead")?;
        proto.define_property(scope, c"writeHeader", write_head, enumerable)?;
        proto.define_property(scope, c"statusCode", 200, enumerable)?;
        proto.define_property(
            scope,
            c"statusMessage",
            HandleValue::undefined(),
            enumerable,
        )
    }

    /// <https://nodejs.org/api/http.html#responsewritecontinue>: write a `100 Continue` response.
    #[method(length = 1)]
    pub fn write_continue(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        let status = scope.root_value(js::value::from_f64(100.0));
        super::super::wire::write_information(scope, this, &state, status, None, callback)?;
        this.set_property(scope, c"_sent100", true)?;
        Ok(())
    }

    /// <https://nodejs.org/api/http.html#responsewriteprocessing>: write a `102 Processing`
    /// response.
    #[method(length = 1)]
    pub fn write_processing(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        let status = scope.root_value(js::value::from_f64(102.0));
        super::super::wire::write_information(scope, this, &state, status, None, callback)
    }

    /// <https://nodejs.org/api/http.html#responsewriteearlyhintshints-callback>: write a `103
    /// Early Hints` response with the `Link` header of `hints.link` and the other hints as
    /// headers. Nothing is written without links.
    #[method(length = 2)]
    pub fn write_early_hints(
        scope: &Scope<'_>,
        this: Object<'_>,
        hints: HandleValue<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let state = state_of(scope, this)?;
        let hints = crate::errors::validate_plain_object(scope, hints, "hints", false)?;
        let link = hints.get_property(scope, c"link")?;
        if link.is_null_or_undefined() {
            return Ok(());
        }
        let link = super::super::wire::link_header_value(scope, link)?;
        if link.is_empty() {
            return Ok(());
        }
        if has_invalid_header_char(&link) {
            return Err(crate::http::invalid_header_char("Link").into());
        }
        let headers = Object::new_with_null_prototype(scope)?;
        headers.set_property(scope, c"Link", link.as_str())?;
        for key in hints.own_enumerable_keys(scope)? {
            if !crate::support::is_str(scope, key, c"link")? {
                let value = crate::http::get_by_key(scope, hints, key)?;
                crate::http::set_by_key(scope, headers, key, value)?;
            }
        }
        let status = scope.root_value(js::value::from_f64(103.0));
        let headers = headers.to_jsval_throwing(scope)?;
        super::super::wire::write_information(scope, this, &state, status, Some(headers), callback)
    }
}
