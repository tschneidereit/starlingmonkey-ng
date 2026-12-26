// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The HTTP/1.1 wire format of an `OutgoingMessage` that writes to a socket, a `ServerResponse` or
//! a `ClientRequest`, ported from Node.js's `lib/_http_outgoing.js`.
//!
//! `writeHead` or `_implicitHeader` stores the serialized header block in the message's state,
//! and sets `_header` to it. The first write sends it before its own bytes. A message writes to
//! its `socket` while it owns the socket, and queues its bytes otherwise, until `assignSocket` or
//! `onSocket` gives it the socket. The body is framed by `Content-Length` when `end` gives the
//! whole body before the header is stored, and with chunked transfer coding otherwise. `finish`
//! is emitted once the socket wrote the last bytes.
//!
//! The message's own data properties that Node.js reads to frame the message, such as
//! `chunkedEncoding`, `shouldKeepAlive` and `_hasBody`, are read once per operation, since code
//! can change them.
//!
//! The response to a served request is written the same way, except that its [`HostSocket`] gets the
//! status, headers and trailers separately from the body bytes, without chunk framing.

use std::cell::RefCell;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use js::conversion::{FromJSVal, ToJSVal};
use js::error::ExnThrown;
use js::error::{OutOfMemory, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::object::{PropertyTemplate, TemplateKey};
use js::prelude::HandleValue;
use js::{Function, Object};

use fetch_event::fetch_event::ResponseHeaders;

use super::host_socket::HostSocket;
use super::outgoing::{
    header_entries, implicit_header, on_error, socket_writable_length, write_after_end,
    OutgoingState, Queued,
};
use super::status_text;
use crate::buffer::buffer_from_vec;
use crate::diagnostics_channel::{publish, Topic};
use crate::errors::{number_to_string, ErrorKind, NodeError, Thrown};
use crate::support::{chunk_bytes, next_tick_call, Props};

js::instance_local! {
    /// The HTTP date of the current second, and the second it is of.
    static DATE: RefCell<Option<(u64, String)>> = const { RefCell::new(None) };
}

/// Call `use_date` with the current time as an HTTP date, such as
/// `Sun, 06 Nov 1994 08:49:37 GMT`, which is formatted once a second.
pub(crate) fn with_utc_date<R>(use_date: impl FnOnce(&str) -> R) -> R {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    DATE.with_borrow_mut(|cached| {
        let (second, date) = cached.get_or_insert_with(Default::default);
        if *second != now || date.is_empty() {
            *second = now;
            *date = httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(now));
        }
        use_date(date)
    })
}

/// Whether `value` has `word` with no word character before or after it, ignoring case, as
/// `/(?:^|\W)word(?:$|\W)/i` matches.
pub(super) fn has_word(value: &str, word: &str) -> bool {
    let (value, word) = (value.as_bytes(), word.as_bytes());
    if word.is_empty() || word.len() > value.len() {
        return false;
    }
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    (0..=value.len() - word.len()).any(|start| {
        let end = start + word.len();
        value[start..end].eq_ignore_ascii_case(word)
            && (start == 0 || !is_word(value[start - 1]))
            && (end == value.len() || !is_word(value[end]))
    })
}

/// The headers of the header block being built that its framing depends on.
#[derive(Default)]
struct HeaderState {
    connection: bool,
    content_length: bool,
    transfer_encoding: bool,
    date: bool,
    expect: bool,
    trailer: bool,
}

/// The own data properties of a message that frame it, read once to store its header block.
#[derive(Clone, Copy, PartialEq)]
struct Framing {
    last: bool,
    keep_alive: bool,
    chunked: bool,
    removed_connection: bool,
    removed_content_length: bool,
    removed_transfer_encoding: bool,
    default_keep_alive: bool,
    /// `_contentLength`, if it is a number.
    content_length: Option<f64>,
}

/// The properties [`Framing`] reads, in the order of its boolean fields.
const FRAMING_FLAGS: [&std::ffi::CStr; 7] = [
    c"_last",
    c"shouldKeepAlive",
    c"chunkedEncoding",
    c"_removedConnection",
    c"_removedContLen",
    c"_removedTE",
    c"_defaultKeepAlive",
];

impl Framing {
    /// The framing properties of `message`.
    fn read(scope: &Scope<'_>, message: Object<'_>) -> Result<Self, ExnThrown> {
        let mut flags = [false; 7];
        for (flag, name) in flags.iter_mut().zip(FRAMING_FLAGS) {
            *flag = js::conversion::to_boolean(message.get_property(scope, name)?);
        }
        let content_length = message.get_property(scope, c"_contentLength")?;
        let [last, keep_alive, chunked, removed_connection, removed_content_length, removed_transfer_encoding, default_keep_alive] =
            flags;
        Ok(Framing {
            last,
            keep_alive,
            chunked,
            removed_connection,
            removed_content_length,
            removed_transfer_encoding,
            default_keep_alive,
            content_length: content_length
                .is_number()
                .then(|| content_length.to_number()),
        })
    }

    /// The boolean fields, in the order of [`FRAMING_FLAGS`].
    fn flags(&self) -> [bool; 7] {
        [
            self.last,
            self.keep_alive,
            self.chunked,
            self.removed_connection,
            self.removed_content_length,
            self.removed_transfer_encoding,
            self.default_keep_alive,
        ]
    }

    /// Set the properties of `message` that differ from `read`, the framing they were read as.
    fn write(
        &self,
        scope: &Scope<'_>,
        message: Object<'_>,
        read: &Framing,
    ) -> Result<(), ExnThrown> {
        for ((now, before), name) in self.flags().iter().zip(read.flags()).zip(FRAMING_FLAGS) {
            if *now != before {
                message.set_property(scope, name, *now)?;
            }
        }
        if self.content_length != read.content_length {
            if let Some(length) = self.content_length {
                message.set_property(scope, c"_contentLength", length)?;
            }
        }
        Ok(())
    }
}

/// The number the `Content-Length` header value `value` gives, as `+value` converts it.
pub(super) fn content_length_number(scope: &Scope<'_>, value: &str) -> Result<f64, ExnThrown> {
    let value = js::JSString::from_str(scope, value)?.to_jsval_throwing(scope)?;
    f64::from_jsval_throwing(scope, value, ())
}

/// Append the header line `name: value` to `header`, and record what it means for the framing
/// in `framing`, as Node.js's `matchHeader` does.
fn add_line(
    scope: &Scope<'_>,
    framing: &mut Framing,
    state: &mut HeaderState,
    header: &mut String,
    name: &str,
    value: &str,
) -> Result<(), ExnThrown> {
    header.push_str(name);
    header.push_str(": ");
    header.push_str(value);
    header.push_str("\r\n");
    match_header(scope, framing, state, name, value)
}

/// Record what the header `name` with `value` means for the framing in `framing`, as Node.js's
/// `matchHeader` does.
fn match_header(
    scope: &Scope<'_>,
    framing: &mut Framing,
    state: &mut HeaderState,
    name: &str,
    value: &str,
) -> Result<(), ExnThrown> {
    let is = |header: &str| name.eq_ignore_ascii_case(header);
    if is("connection") {
        state.connection = true;
        framing.removed_connection = false;
        if has_word(value, "close") {
            framing.last = true;
        } else {
            framing.keep_alive = true;
        }
    } else if is("transfer-encoding") {
        state.transfer_encoding = true;
        framing.removed_transfer_encoding = false;
        if has_word(value, "chunked") {
            framing.chunked = true;
        }
    } else if is("content-length") {
        state.content_length = true;
        framing.content_length = Some(content_length_number(scope, value)?);
        framing.removed_content_length = false;
    } else if is("date") {
        state.date = true;
    } else if is("expect") {
        state.expect = true;
    } else if is("trailer") {
        state.trailer = true;
    } else if is("keep-alive") {
        framing.default_keep_alive = false;
    }
    Ok(())
}

/// Store the header block of `message`, starting with `first_line`, as Node.js's `_storeHeader`
/// builds it: the headers set, in the order they were set, then `Date` if `sendDate` is set,
/// `Connection` unless set, and `Content-Length` or `Transfer-Encoding: chunked` unless either
/// is set. An array value is a line per element, except for `Cookie` and the headers of
/// `uniqueHeaders`, whose values are joined with `; `. The block becomes `_header`. A value with
/// a character that can't be sent throws `ERR_INVALID_CHAR`, since an array or object can change
/// after `setHeader` checked it. A served request's response also stores the status and the headers
/// set as its head.
pub(super) fn store_header(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    first_line: &str,
) -> Result<(), Thrown> {
    let mut header = String::with_capacity(first_line.len() + 256);
    header.push_str(first_line);
    let mut lines = HeaderState::default();
    let read = Framing::read(scope, message)?;
    let mut framing = read;
    let from_write_head = !state.data().head_headers.is_empty();
    let mut fields = state.data().served.then(ResponseHeaders::default);
    for (name, value) in header_entries(scope, state) {
        let elements = crate::support::array_elements(scope, value)?;
        let is_array = elements.is_some();
        let values: smallvec::SmallVec<[HandleValue<'_>; 1]> = match elements {
            Some(elements) => elements.into(),
            None => smallvec::smallvec![value],
        };
        // As in Node.js, the `Content-Disposition` values of a message with a `Content-Length` are
        // decoded as UTF-8 from their Latin-1 bytes.
        let decode = name.eq_ignore_ascii_case("content-disposition")
            && framing
                .content_length
                .is_some_and(|length| length != 0.0 && !length.is_nan());
        let join = (values.len() >= 2 && name.eq_ignore_ascii_case("cookie"))
            || (is_array && super::outgoing::is_unique(state, &name));
        if !decode && !join {
            for value in values {
                let value = js::JSString::from_value(scope, value)?;
                header.push_str(&name);
                header.push_str(": ");
                let start = header.len();
                value.push_utf8(scope, &mut header)?;
                if super::has_invalid_header_char_with(&header[start..], true) {
                    return Err(super::invalid_header_char(&name).into());
                }
                match_header(scope, &mut framing, &mut lines, &name, &header[start..])?;
                if let Some(fields) = &mut fields {
                    fields.append(&name, &header[start..]);
                }
                header.push_str("\r\n");
            }
            continue;
        }
        let mut texts = values
            .into_iter()
            .map(|value| String::from_jsval_throwing(scope, value, ()))
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(fields) = &mut fields {
            if join {
                fields.append(&name, &texts.join("; "));
            } else {
                for text in &texts {
                    fields.append(&name, text);
                }
            }
        }
        if decode {
            for value in &mut texts {
                let bytes: Vec<u8> = value.chars().map(|c| c as u32 as u8).collect();
                *value = String::from_utf8_lossy(&bytes).into_owned();
            }
        }
        // Decoding can produce characters above U+00FF. They are rejected in the headers of
        // `writeHead`, and `header_bytes` encodes them in headers set before.
        let invalid = |value: &String| {
            if decode && !from_write_head {
                value.contains(['\0', '\r', '\n'])
            } else {
                super::has_invalid_header_char_with(value, true)
            }
        };
        if texts.iter().any(invalid) {
            return Err(super::invalid_header_char(&name).into());
        }
        if join {
            let joined = texts.join("; ");
            add_line(scope, &mut framing, &mut lines, &mut header, &name, &joined)?;
        } else {
            for value in &texts {
                add_line(scope, &mut framing, &mut lines, &mut header, &name, value)?;
            }
        }
    }
    if js::conversion::to_boolean(message.get_property(scope, c"sendDate")?) && !lines.date {
        header.push_str("Date: ");
        with_utc_date(|date| header.push_str(date));
        header.push_str("\r\n");
    }
    let status = message.num(scope, c"statusCode")?;
    if framing.chunked && (status == 204.0 || status == 304.0) {
        framing.chunked = false;
        framing.keep_alive = false;
    }
    let use_chunked_default =
        js::conversion::to_boolean(message.get_property(scope, c"useChunkedEncodingByDefault")?);
    if framing.removed_connection {
        framing.last = !framing.keep_alive;
    } else if !lines.connection {
        let send_keep_alive = framing.keep_alive
            && (lines.content_length
                || use_chunked_default
                || js::conversion::to_boolean(message.get_property(scope, c"agent")?));
        let max_reached = js::conversion::to_boolean(
            message.get_property(scope, c"maxRequestsOnConnectionReached")?,
        );
        if send_keep_alive && max_reached {
            header.push_str("Connection: close\r\n");
        } else if send_keep_alive {
            header.push_str("Connection: keep-alive\r\n");
            let timeout = message.num(scope, c"_keepAliveTimeout")?;
            if timeout != 0.0 && framing.default_keep_alive {
                let max = message.get_property(scope, c"_maxRequestsPerSocket")?;
                let max = if max.is_number() {
                    crate::support::to_int32(max.to_number())
                } else {
                    0
                };
                header.push_str("Keep-Alive: timeout=");
                header.push_str(&number_to_string((timeout / 1000.0).floor()));
                if max > 0 {
                    header.push_str(", max=");
                    header.push_str(&max.to_string());
                }
                header.push_str("\r\n");
            }
        } else {
            framing.last = true;
            header.push_str("Connection: close\r\n");
        }
    }
    if !lines.content_length && !lines.transfer_encoding {
        let has_body = js::conversion::to_boolean(message.get_property(scope, c"_hasBody")?);
        if !has_body {
            framing.chunked = false;
        } else if !use_chunked_default {
            framing.last = true;
        } else if !lines.trailer
            && !framing.removed_content_length
            && framing.content_length.is_some()
        {
            header.push_str("Content-Length: ");
            header.push_str(&number_to_string(
                framing.content_length.unwrap_or_default(),
            ));
            header.push_str("\r\n");
        } else if !framing.removed_transfer_encoding {
            header.push_str("Transfer-Encoding: chunked\r\n");
            framing.chunked = true;
        } else {
            framing.last = true;
        }
    }
    framing.write(scope, message, &read)?;
    if !framing.chunked && lines.trailer {
        return Err(NodeError::new(
            ErrorKind::Error,
            "ERR_HTTP_TRAILER_INVALID",
            "Trailers are invalid with this transfer encoding",
        )
        .into());
    }
    header.push_str("\r\n");
    message.set_property(scope, c"_header", header.as_str())?;
    {
        let mut data = state.data_mut();
        data.header = Some(header);
        data.header_stored = true;
        data.head = fields.map(|fields| (status as u16, fields));
    }
    if lines.expect {
        send(scope, message, state, Vec::new(), None, HeaderJoin::Utf8)?;
    }
    Ok(())
}

/// The status line of a response with `status` and `message`.
pub(super) fn status_line(status: i32, message: &str) -> String {
    ["HTTP/1.1 ", &status.to_string(), " ", message, "\r\n"].concat()
}

/// The bytes of `header`, as UTF-8 if `utf8`, and as Latin-1 otherwise. A character above U+00FF
/// is encoded in Latin-1 as its low byte, or as `?` if that byte is a control character.
fn header_bytes(header: String, utf8: bool) -> Vec<u8> {
    if utf8 {
        return header.into_bytes();
    }
    header
        .chars()
        .map(|c| match c as u32 as u8 {
            byte if c > '\u{ff}' && byte.is_ascii_control() => b'?',
            byte => byte,
        })
        .collect()
}

/// How [`send`] sends a header block that wasn't sent with the data, as Node.js's `_send` does.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum HeaderJoin {
    /// Before the data, encoded as UTF-8: the data is a string without an encoding or in `utf8`,
    /// or the empty string `flushHeaders` sends.
    Utf8,
    /// Before the data, encoded as Latin-1: the data is a string in `latin1`.
    Latin1,
    /// Encoded as Latin-1, first in the queued output: the data is bytes, or a string in another
    /// encoding.
    Front,
}

/// Send `data`, after the stored header block if it wasn't sent, joined according to `join`, and
/// call `callback` once the socket wrote it. Returns whether more can be written without waiting
/// for `drain`.
pub(super) fn send(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    data: Vec<u8>,
    callback: Option<HandleValue<'_>>,
    join: HeaderJoin,
) -> Result<bool, ExnThrown> {
    let header = state.data_mut().header.take();
    let Some(header) = header else {
        return write_raw(scope, message, state, data, callback);
    };
    message.set_property(scope, c"_headerSent", true)?;
    if let Some(socket) = served_socket(scope, state) {
        let head = state.data_mut().head.take();
        if let Some(head) = head {
            super::served::set_head(socket, head);
        }
        return write_raw(scope, message, state, data, callback);
    }
    let mut bytes = header_bytes(header, join == HeaderJoin::Utf8);
    if join == HeaderJoin::Front {
        queue_output(scope, message, state, bytes, None, true)?;
        return write_raw(scope, message, state, data, callback);
    }
    if bytes.try_reserve_exact(data.len()).is_err() {
        return Err(OutOfMemory.throw(scope));
    }
    bytes.extend_from_slice(&data);
    write_raw(scope, message, state, bytes, callback)
}

/// How a string or bytes chunk `chunk` in `encoding` joins the header block when sent unframed.
fn header_join(
    scope: &Scope<'_>,
    chunk: HandleValue<'_>,
    encoding: Option<HandleValue<'_>>,
) -> HeaderJoin {
    if !chunk.is_string() {
        return HeaderJoin::Front;
    }
    let encoding = encoding.filter(|encoding| js::conversion::to_boolean(*encoding));
    match encoding.and_then(|encoding| crate::support::rust_string(scope, encoding)) {
        None if encoding.is_none() => HeaderJoin::Utf8,
        Some(name) if name == "utf8" => HeaderJoin::Utf8,
        Some(name) if name == "latin1" => HeaderJoin::Latin1,
        _ => HeaderJoin::Front,
    }
}

/// The socket of the message of `state`, if the message responds to a served request.
fn served_socket<'s>(scope: &'s Scope<'_>, state: &OutgoingState<'_>) -> Option<HostSocket<'s>> {
    let socket = {
        let data = state.data();
        data.socket.get(scope).filter(|_| data.served)
    };
    socket?.cast::<HostSocket>().ok()
}

/// Whether `socket` was destroyed.
pub(super) fn socket_destroyed(scope: &Scope<'_>, socket: Object<'_>) -> Result<bool, ExnThrown> {
    if let Ok(socket) = socket.cast::<HostSocket>() {
        return Ok(socket.data().destroyed);
    }
    if let Some(state) = crate::net::socket::socket_class::try_state_of(scope, socket)? {
        return Ok(state.destroyed(scope));
    }
    Ok(js::conversion::to_boolean(
        socket.get_property(scope, c"destroyed")?,
    ))
}

/// Whether `socket` can be written to.
pub(super) fn socket_writable(scope: &Scope<'_>, socket: Object<'_>) -> Result<bool, ExnThrown> {
    if let Ok(socket) = socket.cast::<HostSocket>() {
        return Ok(!socket.data().destroyed);
    }
    if let Some(side) = crate::stream::state::WritableSide::try_of(scope, socket)? {
        return Ok(side.get().is_writable());
    }
    Ok(js::conversion::to_boolean(
        socket.get_property(scope, c"writable")?,
    ))
}

/// Whether `socket` writes `message`: whether `message` is its `_httpMessage`.
fn writes(scope: &Scope<'_>, socket: Object<'_>, message: Object<'_>) -> Result<bool, ExnThrown> {
    if let Ok(socket) = socket.cast::<HostSocket>() {
        let owner = socket.data().owner.get(scope);
        return Ok(owner.is_some_and(|owner| owner.handle().get() == message.handle().get()));
    }
    let current = socket.get_property(scope, c"_httpMessage")?;
    Ok(current.is_object() && current.get().to_object() == message.handle().get())
}

/// The socket of the message of `state` if the socket writes `message` and is writable.
fn owned_socket<'s>(
    scope: &'s Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
) -> Result<Option<Object<'s>>, ExnThrown> {
    let socket = state.data().socket.get(scope);
    match socket {
        Some(socket) if writes(scope, socket, message)? && socket_writable(scope, socket)? => {
            Ok(Some(socket))
        }
        _ => Ok(None),
    }
}

/// Write `data` to the socket of `message` if it owns the socket, and queue it otherwise, as
/// Node.js's `_writeRaw` does. Nothing is written to a destroyed socket.
pub(super) fn write_raw(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    data: Vec<u8>,
    callback: Option<HandleValue<'_>>,
) -> Result<bool, ExnThrown> {
    if let Some(served) = served_socket(scope, state) {
        let socket = served.as_object();
        if socket_destroyed(scope, socket)? {
            return Ok(false);
        }
        if owned_socket(scope, message, state)?.is_some() {
            if !state.data().output.is_empty() {
                flush_output(scope, message, state, socket)?;
            }
            return super::served::write(scope, served, data, callback);
        }
    }
    let length = data.len() as f64;
    let buffer = buffer_from_vec(scope, data)?;
    write_view(scope, message, state, buffer, length, callback)
}

/// Like [`write_raw`], but writes `view`, a `Uint8Array` with `length` bytes. The message doesn't
/// respond to a served request.
fn write_view(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    view: Object<'_>,
    length: f64,
    callback: Option<HandleValue<'_>>,
) -> Result<bool, ExnThrown> {
    let socket = state.data().socket.get(scope);
    if let Some(socket) = socket {
        if socket_destroyed(scope, socket)? {
            return Ok(false);
        }
    }
    if let Some(socket) = owned_socket(scope, message, state)? {
        if !state.data().output.is_empty() {
            flush_output(scope, message, state, socket)?;
        }
        let buffer = view.to_jsval_throwing(scope)?;
        let callback = callback.unwrap_or(HandleValue::undefined());
        let result = Function::call_by_name(scope, socket.handle(), c"write", &[buffer, callback])?;
        return Ok(js::conversion::to_boolean(result));
    }
    let size = queue_view(scope, message, state, view, length, callback, false)?;
    Ok(size < state.data().high_water_mark)
}

/// Queue `data` with `callback` in the output of the message of `state`, first if `front`, and
/// return the bytes queued. The `outputData` array of `message` gets the entry
/// `{ data, encoding, callback }` with `data` as a `Buffer`, at its start with `unshift` if
/// `front` and at its end with `push` otherwise, as Node.js's `_send` and `_writeRaw` add it.
/// Its `encoding` is `'latin1'` if `front` and `null` otherwise. Its `callback` is `callback`, or
/// without one `null` if `front` and `undefined` otherwise.
fn queue_output(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    data: Vec<u8>,
    callback: Option<HandleValue<'_>>,
    front: bool,
) -> Result<f64, ExnThrown> {
    let length = data.len() as f64;
    let buffer = buffer_from_vec(scope, data)?;
    queue_view(scope, message, state, buffer, length, callback, front)
}

/// The properties of an entry of `outputData`.
pub(crate) static OUTPUT_PROPERTIES: PropertyTemplate = PropertyTemplate::new(&[
    TemplateKey::Name(c"data"),
    TemplateKey::Name(c"encoding"),
    TemplateKey::Name(c"callback"),
]);

/// Like [`queue_output`], but queues `buffer`, a `Uint8Array` with `length` bytes.
fn queue_view(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    buffer: Object<'_>,
    length: f64,
    callback: Option<HandleValue<'_>>,
    front: bool,
) -> Result<f64, ExnThrown> {
    let (encoding, no_callback) = if front {
        let latin1 = js::class::get_or_init_atom(scope, c"latin1")?;
        (latin1, HandleValue::null())
    } else {
        (HandleValue::null(), HandleValue::undefined())
    };
    let entry = [
        buffer.to_jsval_throwing(scope)?,
        encoding,
        callback.unwrap_or(no_callback),
    ];
    let entry = Object::new_plain_with_template(scope, &OUTPUT_PROPERTIES, &entry)?;
    let output_data = message.get_property(scope, c"outputData")?;
    match crate::support::as_array(scope, output_data) {
        Some(array) if front => array.unshift(scope, entry.to_jsval_throwing(scope)?)?,
        Some(array) => array.push(scope, entry)?,
        None => {
            let output_data = Object::from_value_coerce(scope, output_data)?;
            let add = if front { c"unshift" } else { c"push" };
            Function::call_by_name(scope, output_data.handle(), add, &[entry])?;
        }
    }
    let (size, connection) = {
        let mut data_mut = state.data_mut();
        let push = if front {
            std::collections::VecDeque::push_front
        } else {
            std::collections::VecDeque::push_back
        };
        push(
            &mut data_mut.output,
            Queued {
                data: Heap::from(buffer),
                callback: callback.map(|callback| Heap::from(callback.get())),
            },
        );
        data_mut.output_size += length;
        (data_mut.output_size, data_mut.connection.get(scope))
    };
    message.set_property(scope, c"outputSize", size)?;
    if let Some(connection) = connection {
        super::connection::update_outgoing_data(scope, connection, length)?;
    }
    Ok(size)
}

/// Write the queued output of `message` to `socket`, corked, as Node.js's `_flushOutput` does, and
/// give `message` a new empty `outputData` array. Returns the result of the last write, or `None`
/// if nothing was queued.
pub(super) fn flush_output(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    socket: Object<'_>,
) -> Result<Option<bool>, ExnThrown> {
    let (queued, size, connection) = {
        let mut data = state.data_mut();
        let queued: Vec<(Object<'_>, HandleValue<'_>)> = data
            .output
            .drain(..)
            .map(|queued| {
                let callback = queued.callback.as_ref().map(|callback| callback.get(scope));
                (
                    queued.data.get(scope),
                    callback.unwrap_or(HandleValue::undefined()),
                )
            })
            .collect();
        let size = std::mem::take(&mut data.output_size);
        (queued, size, data.connection.get(scope))
    };
    if queued.is_empty() {
        return Ok(None);
    }
    let mut result = true;
    if !state.data().ended || !crate::net::socket::write_request(scope, socket, &queued)? {
        Function::call_by_name(scope, socket.handle(), c"cork", js::function::EmptyArgs)?;
        for (buffer, callback) in queued {
            let buffer = buffer.to_jsval_throwing(scope)?;
            let written =
                Function::call_by_name(scope, socket.handle(), c"write", &[buffer, callback])?;
            result = js::conversion::to_boolean(written);
        }
        Function::call_by_name(scope, socket.handle(), c"uncork", js::function::EmptyArgs)?;
    }
    message.set_property(scope, c"outputData", *js::Array::new(scope, 0)?)?;
    message.set_property(scope, c"outputSize", 0)?;
    if let Some(connection) = connection {
        super::connection::update_outgoing_data(scope, connection, -size)?;
    }
    Ok(Some(result))
}

/// Emit `prefinish` on `message`, whose data was all handed to the socket. If `is_client`, then
/// publish it on the `http.client.request.start` channel.
pub(super) fn prefinish(
    scope: &Scope<'_>,
    message: Object<'_>,
    is_client: bool,
) -> Result<(), ExnThrown> {
    crate::events::emit(scope, message, c"prefinish", &[])?;
    if is_client {
        publish(scope, Topic::HttpClientRequestStart, |fields| {
            fields.set_property(scope, c"request", message)
        })?;
    }
    Ok(())
}

/// Write what `message` queued to its socket, and emit `prefinish` if it ended, or `drain` if it
/// waits for one and the socket took everything, as Node.js's `_flush` does.
pub(super) fn flush(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
) -> Result<(), ExnThrown> {
    let Some(socket) = state.data().socket.get(scope) else {
        return Ok(());
    };
    if !socket_writable(scope, socket)? {
        return Ok(());
    }
    let result = flush_output(scope, message, state, socket)?;
    let (ended, need_drain) = {
        let data = state.data();
        (data.ended, data.need_drain)
    };
    if ended {
        let is_client = state.data().client.is_some();
        prefinish(scope, message, is_client)?;
    } else if need_drain && result == Some(true) {
        state.data_mut().need_drain = false;
        crate::events::emit(scope, message, c"drain", &[])?;
    }
    Ok(())
}

/// The bytes the message of `state` has not handed to the operating system yet.
pub(super) fn writable_length(
    scope: &Scope<'_>,
    state: &OutgoingState<'_>,
) -> Result<f64, ExnThrown> {
    let (output, socket) = {
        let data = state.data();
        (data.output_size, data.socket.get(scope))
    };
    Ok(match socket {
        Some(socket) => output + socket_writable_length(scope, socket)?,
        None => output,
    })
}

/// `ERR_HTTP_CONTENT_LENGTH_MISMATCH` for a body of `actual` bytes where `expected` were declared.
pub(super) fn length_mismatch(actual: f64, expected: f64) -> NodeError {
    NodeError::new(
        ErrorKind::Error,
        "ERR_HTTP_CONTENT_LENGTH_MISMATCH",
        format!(
            "Response body's content-length of {} byte(s) does not match the content-length of {} byte(s) set in header",
            number_to_string(actual),
            number_to_string(expected)
        ),
    )
}

/// The declared `Content-Length` of `message` if it checks its body against it, as Node.js's
/// `strictContentLength` checks.
pub(super) fn strict_content_length(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
) -> Result<Option<f64>, Thrown> {
    if !js::conversion::to_boolean(message.get_property(scope, c"strictContentLength")?) {
        return Ok(None);
    }
    let length = message.get_property(scope, c"_contentLength")?;
    if !length.is_number()
        || !js::conversion::to_boolean(message.get_property(scope, c"_hasBody")?)
        || js::conversion::to_boolean(message.get_property(scope, c"_removedContLen")?)
        || js::conversion::to_boolean(message.get_property(scope, c"chunkedEncoding")?)
        || super::outgoing::header_value(scope, state, "transfer-encoding").is_some()
    {
        return Ok(None);
    }
    Ok(Some(length.to_number()))
}

/// A chunk written to a message.
pub(super) enum Written<'s> {
    /// The bytes of a string, or of a view that isn't a `Uint8Array`.
    Bytes(Vec<u8>),
    /// A `Uint8Array`, which is queued itself, as in Node.js.
    View(Object<'s>, js::ArrayBufferView<'s>),
}

impl Written<'_> {
    /// The number of the chunk's bytes.
    fn byte_length(&self) -> usize {
        match self {
            Written::Bytes(chunk) => chunk.len(),
            Written::View(_, view) => view.byte_length(),
        }
    }

    /// Append the chunk's bytes to `bytes`. Fails if there is no memory for them.
    fn append_to(&self, bytes: &mut Vec<u8>) -> Result<(), std::collections::TryReserveError> {
        let mut append = |chunk: &[u8]| js::typedarray::try_append(bytes, chunk);
        match self {
            Written::Bytes(chunk) => append(chunk),
            Written::View(_, view) => view.with_bytes(append),
        }
    }

    /// The chunk's bytes.
    fn into_bytes(self, scope: &Scope<'_>) -> Result<Vec<u8>, ExnThrown> {
        if let Written::Bytes(bytes) = self {
            return Ok(bytes);
        }
        let mut bytes = Vec::new();
        self.append_to(&mut bytes)
            .map_err(|_| OutOfMemory.throw(scope))?;
        Ok(bytes)
    }
}

/// `chunk` in `encoding` and its length, or `ERR_STREAM_NULL_VALUES` for `null` and
/// `ERR_INVALID_ARG_TYPE` for a chunk that is neither a string nor an `ArrayBufferView`.
pub(super) fn written_chunk<'s>(
    scope: &'s Scope<'_>,
    chunk: HandleValue<'_>,
    encoding: Option<HandleValue<'_>>,
) -> Result<(Written<'s>, f64), Thrown> {
    if chunk.is_null() {
        return Err(NodeError::new(
            ErrorKind::TypeError,
            "ERR_STREAM_NULL_VALUES",
            "May not write null values to stream",
        )
        .into());
    }
    if let Ok(object) = Object::from_raw_value(scope, *chunk) {
        let bytes = object.cast::<js::Uint8Array>().is_ok();
        if let Some(view) = js::ArrayBufferView::from_object(object).filter(|_| bytes) {
            let length = view.byte_length() as f64;
            return Ok((Written::View(object, view), length));
        }
    }
    let (bytes, length) = chunk_bytes(scope, chunk, encoding)?.ok_or_else(|| {
        NodeError::invalid_arg_type(
            scope,
            "chunk",
            "of type string or an instance of Buffer or Uint8Array",
            chunk,
        )
    })?;
    Ok((Written::Bytes(bytes), length))
}

/// The steps of Node.js's `write_` before a chunk of `length` bytes is sent. They store the header
/// block if it wasn't stored, and return the result of the write if the chunk isn't sent: `false`
/// for an ended or destroyed message, after reporting the error to `callback`, and `true` for a
/// message without a body, after calling `callback` in the tick queue. A message without a body
/// that rejects body writes throws `ERR_HTTP_BODY_NOT_ALLOWED` instead. With
/// `strictContentLength`, a chunk that makes the body longer than its `Content-Length` throws
/// `ERR_HTTP_CONTENT_LENGTH_MISMATCH`, as does a chunk from `end` (`from_end`) that makes it
/// shorter. `from_end` also makes `length` the `Content-Length` of a header block stored now.
pub(super) fn check_write(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    length: f64,
    callback: Option<HandleValue<'_>>,
    from_end: bool,
) -> Result<Option<bool>, Thrown> {
    let (ended, destroyed) = {
        let data = state.data();
        (data.ended, data.destroyed)
    };
    let failure = if ended {
        Some(write_after_end())
    } else if destroyed {
        Some(NodeError::new(
            ErrorKind::Error,
            "ERR_STREAM_DESTROYED",
            "Cannot call write after a stream was destroyed",
        ))
    } else {
        None
    };
    if let Some(error) = failure {
        on_error(scope, message, state, error, callback)?;
        return Ok(Some(false));
    }
    if js::conversion::to_boolean(message.get_property(scope, c"strictContentLength")?) {
        let written = state.data().bytes_written + length;
        if let Some(expected) = strict_content_length(scope, message, state)? {
            let mismatch = if from_end {
                written != expected
            } else {
                written > expected
            };
            if mismatch {
                return Err(length_mismatch(written, expected).into());
            }
        }
        state.data_mut().bytes_written = written;
    }
    if !state.data().header_stored {
        if from_end {
            message.set_property(scope, c"_contentLength", length)?;
        }
        implicit_header(scope, message, state)?;
    }
    if !js::conversion::to_boolean(message.get_property(scope, c"_hasBody")?) {
        if state.data().reject_body_writes {
            return Err(NodeError::new(
                ErrorKind::Error,
                "ERR_HTTP_BODY_NOT_ALLOWED",
                "Adding content for this request method or response status is not allowed.",
            )
            .into());
        }
        if let Some(callback) = callback {
            next_tick_call(scope, callback, &[])?;
        }
        return Ok(Some(true));
    }
    Ok(None)
}

/// Write `chunk` in `encoding` to `message`, as Node.js's `write_` does: the header block is
/// stored first if it wasn't, a message without a body drops the chunk, and a chunked message
/// frames it. `encoded` is the result of [`written_chunk`], if it was called before. `from_end`
/// marks the chunk `end` was given, whose length becomes the `Content-Length` of a header block
/// stored now. Returns whether more can be written without waiting for `drain`.
pub(super) fn write(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    chunk: HandleValue<'_>,
    encoding: Option<HandleValue<'_>>,
    callback: Option<HandleValue<'_>>,
    from_end: bool,
    encoded: Option<(Written<'_>, f64)>,
) -> Result<bool, Thrown> {
    let (written, length) = match encoded {
        Some(encoded) => encoded,
        None => written_chunk(scope, chunk, encoding)?,
    };
    if let Some(result) = check_write(scope, message, state, length, callback, from_end)? {
        return Ok(result);
    }
    if !from_end {
        cork_until_next_tick(scope, state)?;
    }
    // As in Node.js, a chunk is framed when its length as a string, or as bytes, isn't 0, and its
    // chunk size is the length `Buffer.byteLength` computes, whatever the encoded bytes are.
    let nonempty = if chunk.is_string() {
        !js::JSString::from_value(scope, chunk)?.is_empty()
    } else {
        length > 0.0
    };
    if nonempty
        && !state.data().served
        && js::conversion::to_boolean(message.get_property(scope, c"chunkedEncoding")?)
    {
        let size = format!("{:x}\r\n", length as u64);
        let framed = size.len() + written.byte_length() + 2;
        let append = |data: &mut Vec<u8>| {
            data.try_reserve(framed)?;
            data.extend_from_slice(size.as_bytes());
            written.append_to(data)?;
            data.extend_from_slice(b"\r\n");
            Ok(())
        };
        if let Some(room) = join_socket_writes(scope, message, state, framed, callback, append)? {
            return Ok(room);
        }
        let mut data = Vec::new();
        append(&mut data).map_err(|_| OutOfMemory.throw(scope))?;
        return Ok(send(
            scope,
            message,
            state,
            data,
            callback,
            HeaderJoin::Latin1,
        )?);
    }
    if let Written::View(view, _) = written {
        if !state.data().served {
            // A longer chunk is referenced until the socket copies it.
            if (1.0..JOINED_LENGTH).contains(&length) {
                let append = |data: &mut Vec<u8>| written.append_to(data);
                let length = length as usize;
                let room = join_socket_writes(scope, message, state, length, callback, append)?;
                if let Some(room) = room {
                    return Ok(room);
                }
            }
            return Ok(send_view(scope, message, state, view, length, callback)?);
        }
    }
    let join = header_join(scope, chunk, encoding);
    let bytes = written.into_bytes(scope)?;
    Ok(send(scope, message, state, bytes, callback, join)?)
}

/// The length from which a `Uint8Array` that isn't framed doesn't join the writes its socket buffers.
const JOINED_LENGTH: f64 = 16.0 * 1024.0;

/// Join `length` bytes of `message`, which `append` appends to a `Vec`, to the writes its socket
/// buffers. Returns whether more can be written without waiting for `drain`, or `None` without
/// calling `append` if the bytes have to be sent another way: the header block or other output of
/// the message comes before them, or [`buffer_bytes`](crate::stream::buffer_bytes) refuses them.
fn join_socket_writes(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    length: usize,
    callback: Option<HandleValue<'_>>,
    append: impl FnOnce(&mut Vec<u8>) -> Result<(), std::collections::TryReserveError>,
) -> Result<Option<bool>, ExnThrown> {
    {
        let data = state.data();
        if data.header.is_some() || !data.output.is_empty() {
            return Ok(None);
        }
    }
    match owned_socket(scope, message, state)? {
        Some(socket) => crate::stream::buffer_bytes(scope, socket, length, callback, append),
        None => Ok(None),
    }
}

/// Like [`send`], but sends `view`, a `Uint8Array` with `length` bytes, after the header block.
fn send_view(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    view: Object<'_>,
    length: f64,
    callback: Option<HandleValue<'_>>,
) -> Result<bool, ExnThrown> {
    let header = state.data_mut().header.take();
    if let Some(header) = header {
        message.set_property(scope, c"_headerSent", true)?;
        let header = header_bytes(header, false);
        queue_output(scope, message, state, header, None, true)?;
    }
    write_view(scope, message, state, view, length, callback)
}

/// Cork `socket`, if it has a `cork` method.
fn cork(scope: &Scope<'_>, socket: Object<'_>) -> Result<bool, ExnThrown> {
    if let Ok(socket) = socket.cast::<HostSocket>() {
        super::host_socket::cork(socket);
        return Ok(true);
    }
    if !crate::support::has_method(scope, socket, c"cork")? {
        return Ok(false);
    }
    Function::call_by_name(scope, socket.handle(), c"cork", js::function::EmptyArgs)?;
    Ok(true)
}

/// The tick callback that uncorks a socket, whose payload is the socket.
fn uncork_socket(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let socket = js::function::cast_payload::<js::Object>(scope, payload);
    if let Ok(socket) = socket.cast::<HostSocket>() {
        super::host_socket::uncork(scope, socket)?;
        return Ok(js::value::undefined());
    }
    Function::call_by_name(scope, socket.handle(), c"uncork", js::function::EmptyArgs)?;
    Ok(js::value::undefined())
}

/// Whether `socket` is corked.
fn socket_corked(scope: &Scope<'_>, socket: Object<'_>) -> Result<bool, ExnThrown> {
    if let Ok(socket) = socket.cast::<HostSocket>() {
        return Ok(socket.data().corked > 0.0);
    }
    if let Some(side) = crate::stream::state::WritableSide::try_of(scope, socket)? {
        return Ok(side.corked());
    }
    Ok(js::conversion::to_boolean(
        socket.get_property(scope, c"writableCorked")?,
    ))
}

/// Cork the socket of the message of `state` until the tick queue runs, unless it is corked, so
/// the writes of this tick go out together, as Node.js's `write_` does.
fn cork_until_next_tick(scope: &Scope<'_>, state: &OutgoingState<'_>) -> Result<(), ExnThrown> {
    let Some(socket) = state.data().socket.get(scope) else {
        return Ok(());
    };
    if socket_corked(scope, socket)? || !cork(scope, socket)? {
        return Ok(());
    }
    js::jobs::queue_native_tick(scope, uncork_socket, socket, &[])
}

/// Cork the socket of the message of `state`, if it has one.
fn cork_socket(scope: &Scope<'_>, state: &OutgoingState<'_>) -> Result<(), ExnThrown> {
    let socket = state.data().socket.get(scope);
    if let Some(socket) = socket {
        cork(scope, socket)?;
    }
    Ok(())
}

/// Uncork the socket of the message of `state` fully, if it has one, as `end` does.
fn uncork_fully(scope: &Scope<'_>, state: &OutgoingState<'_>) -> Result<(), ExnThrown> {
    state.data_mut().corked = 0.0;
    if let Some(socket) = served_socket(scope, state) {
        socket.data_mut().corked = 1.0;
        return super::host_socket::uncork(scope, socket);
    }
    let Some(socket) = state.data().socket.get(scope) else {
        return Ok(());
    };
    if !crate::support::has_method(scope, socket, c"uncork")? {
        return Ok(());
    }
    crate::stream::set_writable_corked(scope, socket, 1.0)?;
    Function::call_by_name(scope, socket.handle(), c"uncork", js::function::EmptyArgs)?;
    Ok(())
}

/// The callback of the last write of a message, whose payload is the message and whose argument is
/// the error of the write.
pub(super) fn on_finish(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let message = js::function::cast_payload::<js::Object>(scope, payload);
    finish(scope, message, args.get(0))?;
    Ok(js::value::undefined())
}

/// Finish `message` after its last write, as Node.js's `onFinish`: if the write failed with
/// `error`, or the message or its socket has an error, call the end callbacks with `error`, the
/// message's error, the socket's `errored`, or `ERR_STREAM_DESTROYED`, in that order of preference.
/// Otherwise call them with `null` and emit `finish`, unless the message emitted it.
pub(super) fn finish(
    scope: &Scope<'_>,
    message: Object<'_>,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let state = super::outgoing::state_of(scope, message)?;
    let (errored, socket) = {
        let data = state.data();
        (
            data.errored.as_ref().map(|errored| errored.get(scope)),
            data.socket.get(scope),
        )
    };
    let (socket_errored, socket_had_error) = match socket {
        Some(socket) => match socket.cast::<HostSocket>() {
            Ok(socket) => (super::host_socket::errored(scope, socket), false),
            Err(_) => (
                socket.get_property(scope, c"errored")?,
                js::conversion::to_boolean(socket.get_property(scope, c"_hadError")?),
            ),
        },
        None => (HandleValue::undefined(), false),
    };
    if js::conversion::to_boolean(error)
        || errored.is_some_and(js::conversion::to_boolean)
        || js::conversion::to_boolean(socket_errored)
        || socket_had_error
    {
        let error = if !error.is_null_or_undefined() {
            error
        } else if let Some(errored) = errored.filter(|errored| !errored.is_null_or_undefined()) {
            errored
        } else if !socket_errored.is_null_or_undefined() {
            socket_errored
        } else {
            NodeError::new(
                ErrorKind::Error,
                "ERR_STREAM_DESTROYED",
                "Cannot call end after a stream was destroyed",
            )
            .to_value(scope)?
        };
        state.data_mut().flush_error = Some(Heap::from(error.get()));
        return flush_end_callbacks(scope, &state, error);
    }
    let emitted = std::mem::replace(&mut state.data_mut().finish_emitted, true);
    flush_end_callbacks(scope, &state, HandleValue::null())?;
    if !emitted {
        crate::events::emit(scope, message, c"finish", &[])?;
    }
    Ok(())
}

/// Call the end callbacks of the message of `state` with `error`, and clear the list.
pub(super) fn flush_end_callbacks(
    scope: &Scope<'_>,
    state: &OutgoingState<'_>,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let callbacks: Vec<HandleValue<'_>> = {
        let mut data = state.data_mut();
        let callbacks = data
            .end_callbacks
            .iter()
            .map(|callback| callback.get(scope))
            .collect();
        data.end_callbacks.clear();
        callbacks
    };
    for callback in callbacks {
        Function::call(scope, HandleValue::undefined(), callback, &[error])?;
    }
    Ok(())
}

/// The callback of the last write of `message`, which emits `finish` on it once the write succeeds.
/// It is a new function, or `message` itself if it writes to the socket of a served request, for
/// which [`super::served`] calls [`finish`].
fn finish_callback<'s>(
    scope: &'s Scope<'_>,
    message: Object<'s>,
    state: &OutgoingState<'_>,
) -> Result<HandleValue<'s>, ExnThrown> {
    if state.data().served && owned_socket(scope, message, state)?.is_some() {
        return message.to_jsval_throwing(scope);
    }
    let finish = Function::new_callback(scope, c"onFinish", 1, on_finish, message)?;
    (*finish).to_jsval_throwing(scope)
}

/// Add `callback` to the end callbacks of the message of `state`, as Node.js's `queueEndCallback`:
/// call it with `ERR_STREAM_ALREADY_FINISHED` if the message finished, and with the error of the
/// failed last write in the tick queue if there was one.
pub(super) fn queue_end_callback(
    scope: &Scope<'_>,
    state: &OutgoingState<'_>,
    callback: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    if state.data().finish_emitted {
        let error = NodeError::new(
            ErrorKind::Error,
            "ERR_STREAM_ALREADY_FINISHED",
            "Cannot call end after a stream was finished",
        )
        .to_value(scope)?;
        Function::call(scope, HandleValue::undefined(), callback, &[error])?;
        return Ok(());
    }
    let flush_error = state
        .data()
        .flush_error
        .as_ref()
        .map(|error| error.get(scope));
    if let Some(error) = flush_error {
        return crate::support::next_tick_call(scope, callback, &[error]);
    }
    state
        .data_mut()
        .end_callbacks
        .push(Heap::from(callback.get()));
    Ok(())
}

/// End `message` with `chunk`, as Node.js's `OutgoingMessage.prototype.end` does: a message that
/// stored no header block yet gets one with the length of `chunk` as its `Content-Length`, a
/// chunked message sends the last chunk and the trailers, and `finish` follows once the socket
/// wrote the last bytes. `callback` is called on `finish`.
pub(super) fn end(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    chunk: Option<HandleValue<'_>>,
    encoding: Option<HandleValue<'_>>,
    callback: Option<HandleValue<'_>>,
) -> Result<(), Thrown> {
    let mut callback = callback;
    let mut finish = None;
    if let Some(chunk) = chunk {
        if state.data().ended {
            on_error(scope, message, state, write_after_end(), callback)?;
            return Ok(());
        }
        cork_socket(scope, state)?;
        let final_chunk = (chunk.is_string()
            || Object::from_raw_value(scope, *chunk)
                .is_ok_and(|object| js::ArrayBufferView::from_object(object).is_some()))
            && !state.data().destroyed
            && !js::conversion::to_boolean(message.get_property(scope, c"strictContentLength")?);
        let mut encoded = None;
        let final_chunk = final_chunk && {
            if !state.data().header_stored {
                let (written, length) = written_chunk(scope, chunk, encoding)?;
                encoded = Some((written, length));
                message.set_property(scope, c"_contentLength", length)?;
                implicit_header(scope, message, state)?;
            }
            state.data().header_stored
                && js::conversion::to_boolean(message.get_property(scope, c"_hasBody")?)
                && !js::conversion::to_boolean(message.get_property(scope, c"chunkedEncoding")?)
        };
        if final_chunk {
            if let Some(callback) = callback.take() {
                queue_end_callback(scope, state, callback)?;
            }
            finish = Some(finish_callback(scope, message, state)?);
            if let Some(socket) = served_socket(scope, state) {
                super::served::set_last(socket, Vec::new());
            }
        }
        write(
            scope, message, state, chunk, encoding, finish, true, encoded,
        )?;
    } else if state.data().ended {
        if let Some(callback) = callback {
            queue_end_callback(scope, state, callback)?;
        }
        return Ok(());
    } else if !state.data().header_stored {
        cork_socket(scope, state)?;
        message.set_property(scope, c"_contentLength", 0)?;
        implicit_header(scope, message, state)?;
    }
    if let Some(callback) = callback {
        queue_end_callback(scope, state, callback)?;
    }
    if let Some(expected) = strict_content_length(scope, message, state)? {
        let written = state.data().bytes_written;
        if written != expected {
            return Err(length_mismatch(written, expected).into());
        }
    }
    if finish.is_none() {
        let finish = finish_callback(scope, message, state)?;
        let has_body = js::conversion::to_boolean(message.get_property(scope, c"_hasBody")?);
        let chunked = has_body
            && js::conversion::to_boolean(message.get_property(scope, c"chunkedEncoding")?);
        let trailer = if chunked {
            let trailer = message.get_property(scope, c"_trailer")?;
            crate::support::rust_string(scope, trailer).unwrap_or_default()
        } else {
            String::new()
        };
        if let Some(socket) = served_socket(scope, state) {
            super::served::set_last(socket, super::served::parse_trailers(&trailer));
            send(
                scope,
                message,
                state,
                Vec::new(),
                Some(finish),
                HeaderJoin::Latin1,
            )?;
        } else if chunked {
            let data = format!("0\r\n{trailer}\r\n");
            send(
                scope,
                message,
                state,
                header_bytes(data, false),
                Some(finish),
                HeaderJoin::Latin1,
            )?;
        } else if state.data().header.is_some()
            || writable_length(scope, state)? > 0.0
            || chunk.is_some()
        {
            send(
                scope,
                message,
                state,
                Vec::new(),
                Some(finish),
                HeaderJoin::Latin1,
            )?;
        } else {
            next_tick_call(scope, finish, &[])?;
        }
    }
    uncork_fully(scope, state)?;
    state.data_mut().ended = true;
    message.set_property(scope, c"finished", true)?;
    let (queued, socket) = {
        let data = state.data();
        (data.output.len(), data.socket.get(scope))
    };
    let writing = match socket {
        Some(socket) => writes(scope, socket, message)?,
        None => false,
    };
    if queued == 0 && writing {
        let is_client = state.data().client.is_some();
        prefinish(scope, message, is_client)?;
    }
    Ok(())
}

/// Send the stored header block of `message` now, storing it first if needed, as Node.js's
/// `flushHeaders` does.
pub(super) fn flush_headers(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
) -> Result<(), ExnThrown> {
    implicit_header(scope, message, state)?;
    send(scope, message, state, Vec::new(), None, HeaderJoin::Utf8)?;
    Ok(())
}

/// The header line `name: value` of an informational response of `message`, after checking `name`
/// and `value` as `setHeader` does. `value` is converted to a string once, and the string is
/// checked.
fn information_line(
    scope: &Scope<'_>,
    message: Object<'_>,
    name: HandleValue<'_>,
    value: HandleValue<'_>,
) -> Result<String, Thrown> {
    let name = super::validate_name(scope, name)?;
    let value = if value.is_undefined() {
        value
    } else {
        js::JSString::from_value(scope, value)?.to_jsval_throwing(scope)?
    };
    super::check_header_value(scope, message, &name, value)?;
    let value = String::from_jsval(scope, value, ())?;
    Ok(format!("{name}: {value}\r\n"))
}

/// Write an informational response with `status`, from 100 to 199 but not 101, and `headers`, an
/// object, a flat array of names and values, or an array of pairs, as Node.js's
/// `writeInformation` does.
pub(super) fn write_information(
    scope: &Scope<'_>,
    message: Object<'_>,
    state: &OutgoingState<'_>,
    status: HandleValue<'_>,
    headers: Option<HandleValue<'_>>,
    callback: Option<HandleValue<'_>>,
) -> Result<(), Thrown> {
    if state.data().header_stored {
        return Err(super::outgoing::headers_sent("write").into());
    }
    let code = crate::errors::validate_integer(scope, status, "statusCode", 100.0, 199.0)?;
    if code == 101.0 {
        return Err(NodeError::new(
            ErrorKind::RangeError,
            "ERR_HTTP_INVALID_STATUS_CODE",
            "Invalid status code: 101",
        )
        .into());
    }
    let reason = status_text(code as u16).unwrap_or("unknown");
    let mut head = status_line(code as i32, reason);
    if let Some(headers) = headers.filter(|headers| !headers.is_null_or_undefined()) {
        crate::errors::validate_plain_object(scope, headers, "headers", true)?;
        let pairs = super::outgoing::header_args(scope, headers, false)?;
        for (name, value) in pairs {
            head.push_str(&information_line(scope, message, name, value)?);
        }
    }
    head.push_str("\r\n");
    let callback = callback.filter(|callback| js::function::is_callable(*callback));
    if state.data().served {
        // The host sends informational responses itself.
        if let Some(callback) = callback {
            next_tick_call(scope, callback, &[])?;
        }
        return Ok(());
    }
    write_raw(scope, message, state, header_bytes(head, false), callback)?;
    Ok(())
}

/// Whether `value` is a link header value of the form `</styles.css>; rel=preload; as=style`, as
/// Node.js's `validateLinkHeaderFormat` checks it.
fn valid_link(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('<') else {
        return false;
    };
    let Some(close) = rest.find('>') else {
        return false;
    };
    let mut rest = &rest[close + 1..];
    let is_param_char = |c: char| c != ';' && c != '"' && !c.is_whitespace();
    loop {
        if rest.is_empty() {
            return true;
        }
        rest = rest.trim_start();
        let Some(after) = rest.strip_prefix(';') else {
            return false;
        };
        rest = after.trim_start();
        let token_end = rest.find(|c: char| !is_param_char(c)).unwrap_or(rest.len());
        if token_end == 0 {
            return false;
        }
        let token = &rest[..token_end];
        rest = &rest[token_end..];
        if let Some(quoted) = rest.strip_prefix('"') {
            if !token.ends_with('=') || token.len() < 2 {
                return false;
            }
            let value_end = quoted
                .find(|c: char| !is_param_char(c))
                .unwrap_or(quoted.len());
            let Some(after) = quoted[value_end..].strip_prefix('"') else {
                return false;
            };
            rest = after;
        }
    }
}

/// The `Link` header value of the early hints `link`: a string, or an array of strings joined
/// with `, `, each of the form `</styles.css>; rel=preload`, as Node.js's
/// `validateLinkHeaderValue` checks it.
pub(crate) fn link_header_value(
    scope: &Scope<'_>,
    link: HandleValue<'_>,
) -> Result<String, Thrown> {
    let invalid = |value: HandleValue<'_>| {
        NodeError::invalid_arg_value(
            scope,
            "hints",
            value,
            "must be an array or string of format \"</styles.css>; rel=preload; as=style\"",
        )
    };
    if link.is_string() {
        let text = String::from_jsval(scope, link, ())?;
        if !valid_link(&text) {
            return Err(invalid(link).into());
        }
        return Ok(text);
    }
    if let Some(items) = crate::support::array_elements(scope, link)? {
        let mut links = Vec::new();
        for item in items {
            let text = if item.is_string() {
                String::from_jsval(scope, item, ())?
            } else {
                return Err(invalid(item).into());
            };
            if !valid_link(&text) {
                return Err(invalid(item).into());
            }
            links.push(text);
        }
        return Ok(links.join(", "));
    }
    Err(invalid(link).into())
}
