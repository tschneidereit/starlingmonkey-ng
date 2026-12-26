// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The `undici:*` diagnostics channels, on which Node.js's `fetch` publishes the progress of its
//! requests. See <https://undici.nodejs.org/#/docs/api/DiagnosticsChannel.md>.
//!
//! The messages have an [`UndiciRequest`] with the properties of undici's internal `Request`. A
//! subscriber can add and change headers until the request is sent, which is after the `fetch` call
//! returned. The host manages the connections, so a request is published on
//! `undici:client:sendHeaders` before the host connects, with a socket that only has the peer's
//! address if the URL has an IP address.

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, JSExnType, ThrowException};
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use platform::http::isomorphic_encode;
use web_fetch::behavior::{RequestEvent, RequestHead};

use crate::buffer::buffer_from_vec;
use crate::diagnostics_channel::{publish, Topic};
use crate::errors::Thrown;
use crate::support::{array_elements, rust_string};

/// The channels on which this module publishes.
const TOPICS: [Topic; 6] = [
    Topic::UndiciRequestCreate,
    Topic::UndiciSendHeaders,
    Topic::UndiciBodySent,
    Topic::UndiciHeaders,
    Topic::UndiciTrailers,
    Topic::UndiciError,
];

/// The request that the messages of the `undici:*` channels describe.
///
/// Its own properties are those of undici's class, which instrumentations read and change directly,
/// so `headers` and `host` are read from them when the request is sent.
#[core_runtime::jsclass(hidden, name = "Request")]
pub(crate) struct UndiciRequest {
    /// The request line, without the line break.
    #[no_trace]
    line: String,
    /// The host and port of the URL.
    #[no_trace]
    authority: String,
    /// The address of the peer, if the URL has one.
    #[no_trace]
    peer: Option<std::net::SocketAddr>,
    #[no_trace]
    encrypted: bool,
    /// The `Content-Length` header, which isn't in `headers`.
    #[no_trace]
    content_length: Option<(String, String)>,
    /// Whether the request was published on `undici:client:sendHeaders`.
    #[no_trace]
    sent: bool,
    /// Whether the body was read before that.
    #[no_trace]
    body_read: bool,
    /// Whether the request ended.
    #[no_trace]
    ended: bool,
}

#[core_runtime::jsmethods(node_args)]
impl UndiciRequest {
    /// Add the header `key` with the value `value`, or with each element of the array `value`, as
    /// undici's `processHeader` does. `host`, `content-length` and `connection` set other
    /// properties instead of being added to `headers`, and an undefined value is ignored.
    #[method(length = 2)]
    fn add_header<'r>(
        &self,
        scope: &'r Scope<'_>,
        key: HandleValue<'_>,
        value: Option<HandleValue<'_>>,
    ) -> Result<Object<'r>, Thrown> {
        let this = self.as_object();
        add_header(scope, this, key, value.unwrap_or(HandleValue::undefined()))?;
        Ok(Object::from_raw_value(scope, this.as_value())?)
    }
}

/// Throw undici's error class `name` with the code `code`.
fn undici_error(scope: &Scope<'_>, name: &str, code: &str, message: &str) -> ExnThrown {
    let error = js::error::new_error(scope, JSExnType::JSEXN_ERR, message).and_then(|error| {
        let object = Object::from_jsval_throwing(scope, error, ())?;
        object.set_property(scope, c"name", name)?;
        object.set_property(scope, c"code", code)?;
        Ok(error)
    });
    match error {
        Ok(error) => js::exception::throw_value(scope, error),
        Err(thrown) => thrown,
    }
}

/// Throw undici's `InvalidArgumentError`.
fn invalid_argument(scope: &Scope<'_>, message: &str) -> ExnThrown {
    undici_error(
        scope,
        "InvalidArgumentError",
        "UND_ERR_INVALID_ARG",
        message,
    )
}

/// `value` converted to a string, if that is a valid header value.
fn header_value(scope: &Scope<'_>, key: &str, value: HandleValue<'_>) -> Result<String, ExnThrown> {
    let value = String::from_jsval_throwing(scope, value, ())?;
    let valid = |c: char| matches!(c, '\t' | ' '..='~' | '\u{80}'..='\u{ff}');
    if value.chars().all(valid) {
        Ok(value)
    } else {
        Err(invalid_argument(scope, &format!("invalid {key} header")))
    }
}

/// The body of [`UndiciRequest::add_header`].
fn add_header(
    scope: &Scope<'_>,
    request: Object<'_>,
    key: HandleValue<'_>,
    value: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let name = rust_string(scope, key);
    let shown = name.as_deref().unwrap_or("undefined");
    let invalid = || invalid_argument(scope, &format!("invalid {shown} header"));
    let elements = array_elements(scope, value)?;
    let is_object = value.is_object() && !js::function::is_callable(value);
    if is_object && elements.is_none() {
        return Err(invalid());
    }
    if value.is_undefined() {
        return Ok(());
    }
    let Some(name) = &name else {
        let message = "key.toLowerCase is not a function";
        return Err(js::error::TypeError(message.into()).throw(scope));
    };
    if !web_fetch::algorithms::is_header_name(name) {
        return Err(invalid_argument(scope, "invalid header key"));
    }
    let single = elements.is_none();
    let value = match elements {
        Some(elements) => {
            let mut values = Vec::with_capacity(elements.len());
            for element in elements {
                values.push(if element.is_null() {
                    js::class::get_or_init_atom(scope, c"")?
                } else if element.is_object() && !js::function::is_callable(element) {
                    return Err(invalid());
                } else {
                    header_value(scope, name, element)?.to_jsval_throwing(scope)?
                });
            }
            js::Array::with_contents(scope, &values)?.to_jsval_throwing(scope)?
        }
        None if value.is_null() => js::class::get_or_init_atom(scope, c"")?,
        None => header_value(scope, name, value)?.to_jsval_throwing(scope)?,
    };
    let text = rust_string(scope, value).unwrap_or_default();
    match name.to_ascii_lowercase().as_str() {
        "host" => {
            if !request.get_property(scope, c"host")?.is_null() {
                return Err(invalid_argument(scope, "duplicate host header"));
            }
            if !single {
                return Err(invalid_argument(scope, "invalid host header"));
            }
            return request.set_property(scope, c"host", value);
        }
        "content-length" => {
            if !request.get_property(scope, c"contentLength")?.is_null() {
                return Err(invalid_argument(scope, "duplicate content-length header"));
            }
            if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid_argument(scope, "invalid content-length header"));
            }
            let length: f64 = text.parse().unwrap_or(f64::INFINITY);
            return request.set_property(scope, c"contentLength", length);
        }
        lower @ ("transfer-encoding" | "keep-alive" | "upgrade") => {
            return Err(invalid_argument(scope, &format!("invalid {lower} header")));
        }
        "connection" => {
            for token in text.split(',') {
                let token = token.trim();
                if !single || !web_fetch::algorithms::is_header_name(token) {
                    return Err(invalid_argument(scope, "invalid connection header"));
                }
                if token.eq_ignore_ascii_case("close") {
                    request.set_property(scope, c"reset", true)?;
                }
            }
            return Ok(());
        }
        "expect" => {
            let message = "expect header not supported";
            return Err(undici_error(
                scope,
                "NotSupportedError",
                "UND_ERR_NOT_SUPPORTED",
                message,
            ));
        }
        "content-type" if request.get_property(scope, c"contentType")?.is_null() => {
            request.set_property(scope, c"contentType", value)?;
        }
        _ => {}
    }
    let headers = request.get_property(scope, c"headers")?;
    let headers = Object::from_jsval_throwing(scope, headers, ())?;
    js::Function::call_by_name(scope, headers.handle(), c"push", &[key, value])?;
    Ok(())
}

/// The path and query of `url`.
fn target(url: &url::Url) -> &str {
    &url[url::Position::BeforePath..url::Position::AfterQuery]
}

/// The hook that creates the observer of a `fetch` request: a [`UndiciRequest`], after it was
/// published on `undici:request:create`, if one of the module's channels has subscribers.
pub(crate) fn observe_request<'s>(
    scope: &'s Scope<'_>,
    head: RequestHead<'_>,
) -> Result<Option<Object<'s>>, ExnThrown> {
    if !TOPICS.into_iter().any(Topic::is_active) {
        return Ok(None);
    }
    let RequestHead {
        url,
        method,
        headers,
        has_body,
    } = head;
    let header = |wanted: &str| {
        let mut headers = headers.iter();
        headers.find(|(name, _)| name.eq_ignore_ascii_case(wanted))
    };
    let content_length = header("content-length");
    let authority = &url[url::Position::BeforeHost..url::Position::AfterPort];
    let request =
        js::class::create_instance_with::<UndiciRequestImpl>(scope, |_| UndiciRequestImpl {
            line: format!("{method} {} HTTP/1.1", target(url)),
            authority: authority.to_string(),
            peer: peer_address(url),
            encrypted: url.scheme() == "https",
            content_length: content_length.cloned(),
            ..Default::default()
        })?;
    let request = request.as_object();

    let mut pairs = Vec::with_capacity(headers.len() * 2);
    for (name, value) in headers {
        let separate = ["host", "content-length"];
        if !separate
            .iter()
            .any(|other| name.eq_ignore_ascii_case(other))
        {
            pairs.push(name.to_jsval_throwing(scope)?);
            pairs.push(value.to_jsval_throwing(scope)?);
        }
    }
    let null = HandleValue::null();
    let undefined = HandleValue::undefined();
    let text_or_null = |text: Option<&(String, String)>| match text {
        Some((_, value)) => value.to_jsval_throwing(scope),
        None => Ok(null),
    };
    let idempotent = matches!(method, "GET" | "HEAD");
    let body = if has_body {
        Object::new_with_null_prototype(scope)?.to_jsval_throwing(scope)?
    } else {
        null
    };
    let length = content_length.and_then(|(_, length)| length.parse::<f64>().ok());
    request.set_property(scope, c"headersTimeout", undefined)?;
    request.set_property(scope, c"bodyTimeout", undefined)?;
    request.set_property(scope, c"method", method)?;
    request.set_property(scope, c"typeOfService", 0)?;
    request.set_property(scope, c"abort", null)?;
    request.set_property(scope, c"body", body)?;
    request.set_property(scope, c"completed", false)?;
    request.set_property(scope, c"aborted", false)?;
    request.set_property(scope, c"upgrade", null)?;
    request.set_property(scope, c"path", target(url))?;
    request.set_property(
        scope,
        c"origin",
        url.origin().ascii_serialization().as_str(),
    )?;
    request.set_property(scope, c"protocol", format!("{}:", url.scheme()).as_str())?;
    request.set_property(scope, c"idempotent", idempotent)?;
    request.set_property(scope, c"blocking", method != "HEAD")?;
    request.set_property(scope, c"reset", null)?;
    request.set_property(scope, c"host", text_or_null(header("host"))?)?;
    match length {
        Some(length) => request.set_property(scope, c"contentLength", length)?,
        None => request.set_property(scope, c"contentLength", null)?,
    }
    request.set_property(scope, c"contentType", text_or_null(header("content-type"))?)?;
    request.set_property(scope, c"headers", js::Array::with_contents(scope, &pairs)?)?;
    request.set_property(scope, c"expectContinue", false)?;
    request.set_property(scope, c"servername", null)?;

    publish_request(scope, Topic::UndiciRequestCreate, request, |_| Ok(()))?;
    Ok(Some(request))
}

/// The address and port of `url`, if its host is an IP address.
fn peer_address(url: &url::Url) -> Option<std::net::SocketAddr> {
    let address: std::net::IpAddr = match url.host()? {
        url::Host::Ipv4(address) => address.into(),
        url::Host::Ipv6(address) => address.into(),
        url::Host::Domain(_) => return None,
    };
    Some((address, url.port_or_known_default()?).into())
}

/// Publish a message with `request` and the properties that `fill` sets on the channel of `topic`.
fn publish_request(
    scope: &Scope<'_>,
    topic: Topic,
    request: Object<'_>,
    fill: impl FnOnce(Object<'_>) -> Result<(), ExnThrown>,
) -> Result<(), ExnThrown> {
    publish(scope, topic, |message| {
        message.set_property(scope, c"request", request)?;
        fill(message)
    })
}

/// The names and values of `headers` as an array of `Buffer`s.
fn raw_headers<'s>(
    scope: &'s Scope<'_>,
    headers: &[(String, String)],
) -> Result<js::Array<'s>, ExnThrown> {
    let mut raw = Vec::with_capacity(headers.len() * 2);
    for part in headers.iter().flat_map(|(name, value)| [name, value]) {
        raw.push(buffer_from_vec(scope, isomorphic_encode(part))?.to_jsval_throwing(scope)?);
    }
    js::Array::with_contents(scope, &raw)
}

/// The hook that reports the progress of a request to its observer, `request`.
pub(crate) fn request_event(
    scope: &Scope<'_>,
    request: Object<'_>,
    event: RequestEvent<'_>,
) -> Result<(), ExnThrown> {
    let Ok(state) = request.cast::<UndiciRequest>() else {
        return Ok(());
    };
    match event {
        RequestEvent::Sending { headers } => {
            *headers = current_headers(scope, request, state)?;
            publish_request(scope, Topic::UndiciSendHeaders, request, |message| {
                let text = header_text(scope, request, state, headers)?;
                message.set_property(scope, c"headers", text.as_str())?;
                let connection = {
                    let data = state.data();
                    crate::http::host_socket::HostConnection {
                        remote: data.peer,
                        local_port: None,
                        encrypted: data.encrypted,
                    }
                };
                let socket = crate::http::host_socket::new_host_socket(scope, connection)?;
                message.set_property(scope, c"socket", socket)
            })?;
            state.data_mut().sent = true;
            let body_read = state.data().body_read;
            if body_read {
                publish_request(scope, Topic::UndiciBodySent, request, |_| Ok(()))?;
            }
            Ok(())
        }
        RequestEvent::BodySent => {
            let sent = state.data().sent;
            if !sent {
                state.data_mut().body_read = true;
                return Ok(());
            }
            publish_request(scope, Topic::UndiciBodySent, request, |_| Ok(()))
        }
        RequestEvent::Response {
            status,
            reason,
            headers,
        } => publish_request(scope, Topic::UndiciHeaders, request, |message| {
            let response = Object::new_plain(scope)?;
            response.set_property(scope, c"statusCode", status)?;
            response.set_property(scope, c"headers", raw_headers(scope, headers)?)?;
            response.set_property(scope, c"statusText", reason)?;
            message.set_property(scope, c"response", response)
        }),
        RequestEvent::Completed(trailers) => {
            if std::mem::replace(&mut state.data_mut().ended, true) {
                return Ok(());
            }
            request.set_property(scope, c"completed", true)?;
            publish_request(scope, Topic::UndiciTrailers, request, |message| {
                message.set_property(scope, c"trailers", raw_headers(scope, trailers)?)
            })
        }
        // The channel gets the error that is the cause of the one `fetch` rejects with.
        RequestEvent::Failed(error) => {
            let cause = Object::from_jsval_throwing(scope, error, ())?;
            publish_error(scope, request, state, cause.get_property(scope, c"cause")?)
        }
        RequestEvent::Aborted(reason) => publish_error(scope, request, state, reason),
    }
}

/// Publish `error` on `undici:request:error`, unless the request ended.
fn publish_error(
    scope: &Scope<'_>,
    request: Object<'_>,
    state: UndiciRequest<'_>,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    if std::mem::replace(&mut state.data_mut().ended, true) {
        return Ok(());
    }
    publish_request(scope, Topic::UndiciError, request, |message| {
        message.set_property(scope, c"error", error)
    })?;
    request.set_property(scope, c"aborted", true)
}

/// The headers to send for `request`: its `host`, the pairs in its `headers`, with one header for
/// each value of an array, and its `Content-Length`.
fn current_headers(
    scope: &Scope<'_>,
    request: Object<'_>,
    state: UndiciRequest<'_>,
) -> Result<Vec<(String, String)>, ExnThrown> {
    let mut headers = Vec::new();
    let host = request.get_property(scope, c"host")?;
    if let Some(host) = rust_string(scope, host) {
        headers.push(("host".to_string(), host));
    }
    let pairs = request.get_property(scope, c"headers")?;
    let pairs = array_elements(scope, pairs)?.unwrap_or_default();
    for pair in pairs.as_chunks::<2>().0 {
        let name = String::from_jsval_throwing(scope, pair[0], ())?;
        match array_elements(scope, pair[1])? {
            Some(values) => {
                for value in values {
                    let value = String::from_jsval_throwing(scope, value, ())?;
                    headers.push((name.clone(), value));
                }
            }
            None => headers.push((name, String::from_jsval_throwing(scope, pair[1], ())?)),
        }
    }
    headers.extend(state.data().content_length.clone());
    Ok(headers)
}

/// The header block that undici would send for `request` with the headers `headers`, without the final
/// empty line. Undici adds `Content-Length` after it.
fn header_text(
    scope: &Scope<'_>,
    request: Object<'_>,
    state: UndiciRequest<'_>,
    headers: &[(String, String)],
) -> Result<String, ExnThrown> {
    let reset = crate::support::truthy(scope, request, c"reset")?;
    let data = state.data();
    let is_host = |name: &str| name.eq_ignore_ascii_case("host");
    let host = headers.iter().find(|(name, _)| is_host(name));
    let host = host.map_or(&data.authority, |(_, host)| host);
    let closes = reset || data.line.starts_with("HEAD ");
    let connection = if closes { "close" } else { "keep-alive" };
    let mut text = format!(
        "{}\r\nhost: {host}\r\nconnection: {connection}\r\n",
        data.line
    );
    for (name, value) in headers {
        if !is_host(name) && !name.eq_ignore_ascii_case("content-length") {
            text.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    Ok(text)
}
