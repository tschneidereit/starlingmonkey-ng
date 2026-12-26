// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Conversions between the header objects of JavaScript and [`HeaderList`]s, ported from Node.js's
//! `lib/internal/http2/util.js`.

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, OutOfMemory, ThrowException};
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use web_fetch::algorithms::is_header_name;

use super::engine::{Header, HeaderList};
use crate::errors::{ErrorKind, NodeError, Thrown};

/// `http2.sensitiveHeaders`.
pub(super) static SENSITIVE_HEADERS: js::symbol::CachedSymbol =
    js::symbol::CachedSymbol::new(c"sensitiveHeaders");

/// The headers, in alphabetical order, that a message can only have once.
const SINGLE_VALUE_FIELDS: [&str; 40] = [
    ":authority",
    ":method",
    ":path",
    ":protocol",
    ":scheme",
    ":status",
    "access-control-allow-credentials",
    "access-control-max-age",
    "access-control-request-method",
    "age",
    "authorization",
    "content-encoding",
    "content-language",
    "content-length",
    "content-location",
    "content-md5",
    "content-range",
    "content-type",
    "date",
    "dnt",
    "etag",
    "expires",
    "from",
    "host",
    "if-match",
    "if-modified-since",
    "if-none-match",
    "if-range",
    "if-unmodified-since",
    "last-modified",
    "location",
    "max-forwards",
    "proxy-authorization",
    "range",
    "referer",
    "retry-after",
    "tk",
    "upgrade-insecure-requests",
    "user-agent",
    "x-content-type-options",
];

fn is_single_value_field(name: &[u8]) -> bool {
    SINGLE_VALUE_FIELDS
        .binary_search_by(|field| field.as_bytes().cmp(name))
        .is_ok()
}

/// The pseudo-headers that a header block can have.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Pseudo {
    /// Those of a request or a response.
    Any,
    /// `:status`.
    Status,
    None,
}

/// `ERR_HTTP2_INVALID_PSEUDOHEADER` for the pseudo-header `name`.
fn invalid_pseudo_header(name: &str) -> NodeError {
    NodeError::new(
        ErrorKind::TypeError,
        "ERR_HTTP2_INVALID_PSEUDOHEADER",
        format!("\"{name}\" is an invalid pseudoheader or is used incorrectly"),
    )
}

/// Check that a header block that can have the pseudo-headers `allowed` can have `name`.
pub(super) fn validate_pseudo_header(name: &str, allowed: Pseudo) -> Result<(), NodeError> {
    let valid = match allowed {
        Pseudo::Any => matches!(
            name,
            ":status" | ":method" | ":authority" | ":scheme" | ":path" | ":protocol"
        ),
        Pseudo::Status => name == ":status",
        Pseudo::None => false,
    };
    if valid {
        Ok(())
    } else {
        Err(invalid_pseudo_header(name))
    }
}

/// `ERR_INVALID_HTTP_TOKEN` for the header name `name`.
pub(super) fn invalid_token(name: &str) -> NodeError {
    NodeError::new(
        ErrorKind::TypeError,
        "ERR_INVALID_HTTP_TOKEN",
        format!("Header name must be a valid HTTP token [\"{name}\"]"),
    )
}

/// Whether HTTP/2 forbids the header `name` with `value`, since it is about the connection.
fn is_connection_header(name: &str, value: &[u8]) -> bool {
    match name {
        "connection" | "upgrade" | "http2-settings" | "keep-alive" | "proxy-connection"
        | "transfer-encoding" => true,
        "te" => value != b"trailers",
        _ => false,
    }
}

/// The string `value` as Latin-1 bytes. Of the other characters, only the low bytes are kept, as in
/// Node.js.
fn latin1_bytes(scope: &Scope<'_>, value: HandleValue<'_>) -> Result<Vec<u8>, ExnThrown> {
    let string = js::JSString::from_value(scope, value)?;
    crate::buffer::encode_string(scope, string, crate::buffer::Encoding::Latin1)
}

/// A [`HeaderList`] being made of the headers of a message, with the pseudo-headers first.
struct Builder {
    pseudo: HeaderList,
    regular: HeaderList,
    allowed: Pseudo,
    /// Whether [`SINGLE_VALUE_FIELDS`] can only be given once.
    strict: bool,
    /// The lowercase names of the sensitive headers.
    sensitive: Vec<String>,
    /// The single-value fields that were added.
    singles: Vec<String>,
}

impl Builder {
    /// Add the header `name` with `value`, or with each element of it if it is an array.
    fn add(&mut self, scope: &Scope<'_>, name: &str, value: HandleValue<'_>) -> Result<(), Thrown> {
        let name = name.to_lowercase();
        let single = is_single_value_field(name.as_bytes());
        let elements = crate::support::array_elements(scope, value)?;
        let single_value = || {
            NodeError::new(
                ErrorKind::TypeError,
                "ERR_HTTP2_HEADER_SINGLE_VALUE",
                format!("Header field \"{name}\" must only have a single value"),
            )
        };
        let values = match elements {
            Some(elements) if elements.is_empty() => return Ok(()),
            Some(elements) if elements.len() > 1 && single && self.strict => {
                return Err(single_value().into());
            }
            Some(elements) => elements,
            None => vec![scope.root_value(value.get())],
        };
        let values = values
            .into_iter()
            .map(|value| latin1_bytes(scope, value))
            .collect::<Result<Vec<_>, _>>()?;
        if single && self.strict {
            if self.singles.contains(&name) {
                return Err(single_value().into());
            }
            self.singles.push(name.clone());
        }
        let sensitive = self.sensitive.contains(&name);
        let pseudo = name.starts_with(':');
        if pseudo {
            validate_pseudo_header(&name, self.allowed)?;
        } else if !single {
            if !is_header_name(&name) {
                return Err(invalid_token(&name).into());
            }
            if values.len() == 1 && is_connection_header(&name, &values[0])
                || values.len() > 1 && is_connection_header(&name, b"")
            {
                return Err(NodeError::new(
                    ErrorKind::TypeError,
                    "ERR_HTTP2_INVALID_CONNECTION_HEADERS",
                    format!("HTTP/1 Connection specific headers are forbidden: \"{name}\""),
                )
                .into());
            }
        }
        let list = if pseudo {
            &mut self.pseudo
        } else {
            &mut self.regular
        };
        for value in values {
            if list.push(name.as_bytes(), &value, sensitive).is_err() {
                return Err(OutOfMemory.throw(scope).into());
            }
        }
        Ok(())
    }
}

/// The lowercase names of `headers[http2.sensitiveHeaders]`.
fn sensitive_names(scope: &Scope<'_>, headers: Object<'_>) -> Result<Vec<String>, ExnThrown> {
    let names = headers.get_property_by_id(scope, SENSITIVE_HEADERS.id(scope)?)?;
    let names = crate::support::array_elements(scope, names)?.unwrap_or_default();
    names
        .into_iter()
        .map(|name| Ok(String::from_jsval_throwing(scope, name, ())?.to_lowercase()))
        .collect()
}

/// The headers of `headers`, an object, or an array of alternating names and values if `array`,
/// as Node.js's `buildNgHeaderString` checks them. Headers whose value is `undefined` are left
/// out.
pub(super) fn header_list(
    scope: &Scope<'_>,
    headers: Object<'_>,
    array: bool,
    allowed: Pseudo,
    strict: bool,
) -> Result<HeaderList, Thrown> {
    let mut builder = Builder {
        pseudo: HeaderList::default(),
        regular: HeaderList::default(),
        allowed,
        strict,
        sensitive: sensitive_names(scope, headers)?,
        singles: Vec::new(),
    };
    if array {
        let value = headers.to_jsval_throwing(scope)?;
        let elements = crate::support::list_from_array_like(scope, value)?;
        for pair in elements.chunks(2) {
            let value = pair.get(1).copied().unwrap_or(HandleValue::undefined());
            let name = crate::errors::js_string(scope, pair[0])?;
            if !value.is_undefined() && !name.is_empty() {
                builder.add(scope, &name, value)?;
            }
        }
    } else {
        for key in headers.own_enumerable_keys(scope)? {
            let id = scope.root_id(js::id::value_to_id(scope, key)?);
            let value = headers.get_property_by_id(scope, id)?;
            let name = crate::errors::js_string(scope, key)?;
            if !value.is_undefined() && !name.is_empty() {
                builder.add(scope, &name, value)?;
            }
        }
    }
    let mut list = builder.pseudo;
    if list.append(&builder.regular).is_err() {
        return Err(OutOfMemory.throw(scope).into());
    }
    Ok(list)
}

/// The JavaScript values of a header block that was received.
pub(super) struct ReceivedHeaders<'s> {
    /// The headers as an object.
    pub(super) object: Object<'s>,
    /// The names and values, alternating.
    pub(super) raw: js::Array<'s>,
}

/// Convert `list`, a header block that was received, as Node.js's `toHeaderObject` does: headers
/// that occur more than once are joined, except for `set-cookie`, which becomes an array, and for
/// [`SINGLE_VALUE_FIELDS`], of which the first is used. `:status` is a number.
pub(super) fn received_headers<'s>(
    scope: &'s Scope<'_>,
    list: &HeaderList,
) -> Result<ReceivedHeaders<'s>, ExnThrown> {
    /// The headers with one name.
    struct Group<'a> {
        name: &'a [u8],
        first: usize,
        /// The values joined, if there are several.
        joined: Option<Vec<u8>>,
    }
    let mut raw = Vec::with_capacity(list.len() * 2);
    let mut sensitive = Vec::new();
    let mut groups: Vec<Group<'_>> = Vec::with_capacity(list.len());
    let mut cookies = Vec::new();
    for (index, header) in list.iter().enumerate() {
        let Header {
            name,
            value,
            sensitive: is_sensitive,
        } = header;
        raw.push(js::JSString::from_latin1(scope, name)?.to_jsval_throwing(scope)?);
        raw.push(js::JSString::from_latin1(scope, value)?.to_jsval_throwing(scope)?);
        if is_sensitive {
            sensitive.push(raw[index * 2]);
        }
        if name == b"set-cookie" {
            cookies.push(raw[index * 2 + 1]);
        }
        let Some(group) = groups.iter_mut().find(|group| group.name == name) else {
            groups.push(Group {
                name,
                first: index,
                joined: None,
            });
            continue;
        };
        if is_single_value_field(name) || name == b"set-cookie" {
            continue;
        }
        let joined = match &mut group.joined {
            Some(joined) => joined,
            None => {
                let first = list.iter().nth(group.first).map(|header| header.value);
                group.joined.insert(first.unwrap_or_default().to_vec())
            }
        };
        let separator: &[u8] = if name == b"cookie" { b"; " } else { b", " };
        joined.extend_from_slice(separator);
        joined.extend_from_slice(value);
    }
    let object = Object::new_with_null_prototype(scope)?;
    for group in groups {
        let id = scope.root_id(js::id::value_to_id(scope, raw[group.first * 2])?);
        let value = match group.joined {
            Some(joined) => js::JSString::from_latin1(scope, &joined)?.to_jsval_throwing(scope)?,
            None if group.name == b":status" => {
                let status = list.get(b":status").and_then(|status| {
                    let status = std::str::from_utf8(status).ok()?;
                    status.parse::<f64>().ok()
                });
                scope.root_value(js::value::from_f64(status.unwrap_or_default()))
            }
            None if group.name == b"set-cookie" => {
                js::Array::with_contents(scope, &cookies)?.to_jsval_throwing(scope)?
            }
            None => raw[group.first * 2 + 1],
        };
        object.set_property_by_id(scope, id, value)?;
    }
    let sensitive = js::Array::with_contents(scope, &sensitive)?;
    object.set_property_by_id(scope, SENSITIVE_HEADERS.id(scope)?, *sensitive)?;
    Ok(ReceivedHeaders {
        object,
        raw: js::Array::with_contents(scope, &raw)?,
    })
}

/// The `:authority` or `host` of `headers`.
pub(super) fn authority<'s>(
    scope: &'s Scope<'_>,
    headers: Object<'_>,
) -> Result<HandleValue<'s>, ExnThrown> {
    let authority = headers.get_property(scope, c":authority")?;
    if !authority.is_undefined() {
        return Ok(authority);
    }
    headers.get_property(scope, c"host")
}

/// The JavaScript array `raw` of alternating names and values as an object, in which names that
/// occur more than once have an array of their values, as `http2Stream.sentHeaders` shows it.
pub(super) fn object_of_raw<'s>(
    scope: &'s Scope<'_>,
    raw: Object<'_>,
) -> Result<Object<'s>, ExnThrown> {
    let object = Object::new_with_null_prototype(scope)?;
    let elements = crate::support::list_from_array_like(scope, raw.to_jsval_throwing(scope)?)?;
    for pair in elements.as_chunks::<2>().0 {
        let id = scope.root_id(js::id::value_to_id(scope, pair[0])?);
        let existing = object.get_property_by_id(scope, id)?;
        if existing.is_undefined() {
            object.set_property_by_id(scope, id, pair[1])?;
        } else if let Some(values) = crate::support::as_array(scope, existing) {
            values.push(scope, pair[1])?;
        } else {
            let values = js::Array::with_contents(scope, &[existing, pair[1]])?;
            object.set_property_by_id(scope, id, *values)?;
        }
    }
    let sensitive = SENSITIVE_HEADERS.id(scope)?;
    let names = raw.get_property_by_id(scope, sensitive)?;
    if !names.is_undefined() {
        object.set_property_by_id(scope, sensitive, names)?;
    }
    Ok(object)
}

/// A copy of the own enumerable properties of `headers` without a prototype.
pub(super) fn copy_headers<'s>(
    scope: &'s Scope<'_>,
    headers: Option<Object<'_>>,
) -> Result<Object<'s>, ExnThrown> {
    let copy = Object::new_with_null_prototype(scope)?;
    if let Some(headers) = headers {
        copy.assign(scope, headers)?;
    }
    Ok(copy)
}

/// `value` as an object that isn't an array, or `None` for `undefined`, as Node.js's
/// `assertIsObject` checks it. `expected` describes the type in the error.
pub(super) fn object_or_undefined<'s>(
    scope: &'s Scope<'_>,
    value: HandleValue<'s>,
    name: &str,
    expected: &str,
) -> Result<Option<Object<'s>>, Thrown> {
    if value.is_undefined() {
        return Ok(None);
    }
    let object = Object::from_value(scope, value)
        .ok()
        .filter(|object| !object.is_callable());
    match object {
        Some(object) if js::Array::as_array_or_array_proxy(scope, value)?.is_none() => {
            Ok(Some(object))
        }
        _ => Err(NodeError::invalid_arg_type(scope, name, expected, value).into()),
    }
}

impl HeaderList {
    /// Append the headers of `other`.
    fn append(&mut self, other: &HeaderList) -> Result<(), std::collections::TryReserveError> {
        for header in other.iter() {
            self.push(header.name, header.value, header.sensitive)?;
        }
        Ok(())
    }
}
