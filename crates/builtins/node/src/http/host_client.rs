// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! An HTTP/1.1 connection to an origin whose requests are sent with `platform::http`, the host's
//! HTTP client, which handles the actual connections and TLS.
//!
//! A `net.Socket` uses it in place of a TCP connection (see [`crate::net::connect_through_host`]).
//! The [`HostWriter`] parses the requests written to the socket. Each request becomes an
//! [`Exchange`], which sends it and returns the response in parts, which the socket passes on as
//! the bytes of an HTTP/1.1 message if something reads its bytes.
//! The connection holds no host resources between two requests.

use std::cell::{Cell, OnceCell, RefCell};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use js::conversion::FromJSVal;
use js::error::{ExnThrown, JSExnType, ThrowException};
use js::gc::scope::Scope;
use js::Object;
use platform::http::{
    BodySender, Cause, Error, IncomingBody, Operation, OutgoingBody, RefusedHeaders, Request,
    Response, Trailers,
};
use platform::net::Received;
use web_fetch::behavior::{BodyError, NetworkError};

use super::parser::{Event, Head, Kind, Parser};
use crate::errors::{ErrorKind, NodeError};
use crate::fs::UvError;
use crate::zlib::ZlibErrorExt;

/// The maximum number of written bytes parsed at once. The body bytes among them are one chunk of
/// the host's request body.
const PIECE: usize = 128 * 1024;

/// The size up to which a request body with a `Content-Length` is collected. A body that is
/// complete by then is sent as one byte sequence, and a longer one is streamed.
const COLLECT_LIMIT: usize = 256 * 1024;

/// The maximum number of response body bytes read at once.
const READ_BYTES: usize = 64 * 1024;

/// The message of the error of a request whose bytes couldn't be allocated.
const NO_MEMORY: &str = "there is no memory for the request";

/// The headers that manage the connection or frame its messages. The host sets its own.
const CONNECTION_HEADERS: [&str; 5] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "upgrade",
];

/// The server a connection's requests are sent to.
#[derive(Clone)]
pub(crate) struct Origin {
    /// Whether requests use TLS.
    pub secure: bool,
    pub host: String,
    pub port: u16,
}

impl Origin {
    fn error(&self, error: Error) -> RequestError {
        RequestError {
            host: self.host.clone(),
            port: self.port,
            error,
        }
    }

    /// The authority of the origin's URLs. Fails with `ENOTFOUND` for a host name that can't be in
    /// a URL.
    fn authority(&self) -> Result<String, RequestError> {
        let bracketed = self.host.contains(':') && !self.host.starts_with('[');
        let host = if bracketed {
            url::Host::parse(&format!("[{}]", self.host))
        } else {
            url::Host::parse(&self.host)
        };
        let Ok(host) = host else {
            return Err(self.error(Error {
                message: format!("`{}` is not a valid host name", self.host),
                cause: Some(Cause {
                    operation: Operation::Lookup,
                    code: "ENOTFOUND",
                }),
            }));
        };
        let default_port = if self.secure { 443 } else { 80 };
        Ok(if self.port == default_port {
            host.to_string()
        } else {
            format!("{host}:{}", self.port)
        })
    }

    /// The URL of a request with the method `method` for `target` to the origin with the authority
    /// `authority`. A target without a leading slash gets one, and a target that is a URL of this
    /// origin is replaced with its path and query. Fails for `CONNECT`, and for a target the host
    /// can't send.
    fn url(&self, authority: &str, method: &str, target: &str) -> Result<String, RequestError> {
        let scheme = if self.secure { "https" } else { "http" };
        let unsupported = |message: String| {
            self.error(Error {
                message,
                cause: Some(Cause {
                    operation: Operation::Transfer,
                    code: "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM",
                }),
            })
        };
        if method == "CONNECT" {
            return Err(unsupported(
                "the host's HTTP client can't open a tunnel with CONNECT".to_string(),
            ));
        }
        if target.starts_with('/') {
            return Ok(format!("{scheme}://{authority}{}", encode_target(target)));
        }
        let origin = format!("{scheme}://{authority}");
        let absolute = url::Url::parse(target).ok().filter(url::Url::has_host);
        let path = match absolute {
            Some(url) => {
                let own = url::Url::parse(&origin).is_ok_and(|own| own.origin() == url.origin());
                if !own {
                    return Err(unsupported(format!(
                        "the host's HTTP client can't send a request for {} to {origin}",
                        url.origin().ascii_serialization()
                    )));
                }
                url[url::Position::BeforePath..url::Position::AfterQuery].to_string()
            }
            None if target == "*" => {
                return Err(unsupported(
                    "the host's HTTP client can't send the request target `*`".to_string(),
                ));
            }
            None => encode_target(target),
        };
        Ok(format!("{origin}{path}"))
    }
}

/// `target` with a leading slash, and with the characters a `wasi:http` host doesn't accept in a
/// path percent-encoded.
fn encode_target(target: &str) -> String {
    let sent = |c: char| c.is_ascii_graphic() && !matches!(c, '#' | '<' | '>' | '`');
    if target.starts_with('/') && target.chars().all(sent) {
        return target.to_string();
    }
    let mut path = String::with_capacity(target.len() + 1);
    if !target.starts_with('/') {
        path.push('/');
    }
    for c in target.chars() {
        if sent(c) {
            path.push(c);
        } else {
            for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                path.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    path
}

/// Throw an error with the message of `error`, and the `code` of its cause if it has one.
pub(super) fn throw_error(scope: &Scope<'_>, error: Error) -> ExnThrown {
    if let Some(cause) = error.cause {
        return NodeError::new(ErrorKind::Error, cause.code, error.message).throw(scope);
    }
    let message = error.message.replace('\0', "\\0");
    let message = std::ffi::CString::new(message).expect("NULs were replaced");
    js::error::throw_plain_error(scope, &message)
}

/// Why a request failed before its response.
#[derive(Debug)]
pub(crate) struct RequestError {
    host: String,
    port: u16,
    error: Error,
}

impl RequestError {
    /// Throw the error Node.js reports for the failure: a failed `getaddrinfo`, `connect` or
    /// `read` if the host reported such a cause, and an error with the host's message otherwise.
    pub(crate) fn throw(self, scope: &Scope<'_>) -> ExnThrown {
        let RequestError { host, port, error } = self;
        let Some(Cause { operation, code }) = error.cause else {
            return throw_error(scope, error);
        };
        match (operation, code) {
            (Operation::Lookup, _) => UvError::net_code(code, "getaddrinfo")
                .suffix(format!(" {host}"))
                .hostname(&host)
                .throw(scope),
            (Operation::Connect, _) => UvError::net_code(code, "connect")
                .host_port(Some(&host), port)
                .throw(scope),
            (Operation::Transfer, "ETIMEDOUT") => UvError::net_code(code, "read").throw(scope),
            (Operation::Handshake | Operation::Transfer, _) => throw_error(scope, error),
        }
    }
}

/// Throw the error with which Node.js's `fetch` rejects its promise: a `TypeError` whose `cause` is
/// the error of the failed request.
pub(crate) fn throw_fetch_error(scope: &Scope<'_>, failure: NetworkError) -> ExnThrown {
    let NetworkError { url, error } = failure;
    let host = url.host_str().unwrap_or_default();
    let thrown = if is_closed_connection(&error) {
        throw_socket_error(scope, "other side closed")
    } else {
        let request_error = RequestError {
            host: host.trim_matches(['[', ']']).to_string(),
            port: url.port_or_known_default().unwrap_or_default(),
            error,
        };
        request_error.throw(scope)
    };
    throw_with_cause(scope, "fetch failed", thrown)
}

/// Throw the error with which Node.js rejects the promise of a body that couldn't be read: a
/// `TypeError` whose `cause` is the reason.
pub(crate) fn throw_body_error(scope: &Scope<'_>, error: BodyError) -> ExnThrown {
    let thrown = match error {
        BodyError::Host(error) if is_closed_connection(&error) => {
            throw_socket_error(scope, "other side closed")
        }
        BodyError::Host(Error {
            message,
            cause: None,
        }) => throw_socket_error(scope, &message),
        BodyError::Host(Error {
            cause: Some(Cause { code, .. }),
            ..
        }) if code == "ETIMEDOUT" => UvError::net_code(code, "read").throw(scope),
        BodyError::Host(error) => throw_error(scope, error),
        BodyError::Encoding(error) => error.throw(scope),
        BodyError::NoMemory => throw_error(scope, Error::new(error.to_string())),
    };
    throw_with_cause(scope, "terminated", thrown)
}

/// Whether the server closed the connection during a request.
fn is_closed_connection(error: &Error) -> bool {
    let closed = Cause {
        operation: Operation::Transfer,
        code: "ECONNRESET",
    };
    error.cause == Some(closed)
}

/// Throw undici's `SocketError` with `message`, without its `socket`, which the host doesn't
/// provide.
fn throw_socket_error(scope: &Scope<'_>, message: &str) -> ExnThrown {
    let error = js::error::new_error(scope, JSExnType::JSEXN_ERR, message).and_then(|error| {
        let object = Object::from_jsval_throwing(scope, error, ())?;
        object.set_property(scope, c"name", "SocketError")?;
        object.set_property(scope, c"code", "UND_ERR_SOCKET")?;
        Ok(error)
    });
    match error {
        Ok(error) => js::exception::throw_value(scope, error),
        Err(thrown) => thrown,
    }
}

/// Throw a `TypeError` with `message`, whose `cause` is the exception that was thrown with `thrown`.
fn throw_with_cause(scope: &Scope<'_>, message: &str, thrown: ExnThrown) -> ExnThrown {
    let Some(cause) = js::exception::take_pending(scope) else {
        // The script was terminated.
        return thrown;
    };
    let error = js::error::new_error(scope, JSExnType::JSEXN_TYPEERR, message);
    let error = error.and_then(|error| {
        Object::from_jsval_throwing(scope, error, ())?
            .define_property(scope, c"cause", cause, 0)?;
        Ok(error)
    });
    match error {
        Ok(error) => js::exception::set_pending(
            scope,
            error,
            js::native::ExceptionStackBehavior::DoNotCapture,
        ),
        Err(thrown) => thrown,
    }
}

/// The state the writer and the exchanges of a connection share.
#[derive(Default)]
struct Shared {
    /// The exchange created last, until [`HostWriter::take_exchange`] returns it.
    next: RefCell<Option<Exchange>>,
    /// Whether the response to the last request is incomplete.
    busy: Cell<bool>,
    /// Whether the sending side was shut down.
    ended: Cell<bool>,
}

/// The write end of a request body the host reads. Dropping it before [`BodySink::finish`] aborts
/// the request.
struct BodySink {
    /// The body's channel, or `None` once the body ended or the host stopped reading it.
    sender: Option<BodySender>,
}

impl BodySink {
    /// End the body, and send `trailers` after it.
    fn finish(mut self, trailers: Trailers) {
        if let Some(sender) = self.sender.take() {
            sender.set_trailers(trailers);
        }
    }

    /// Whether the body has no room for a chunk.
    fn is_blocked(&mut self) -> bool {
        self.sender
            .as_mut()
            .is_some_and(|sender| !sender.has_room())
    }

    /// Append `chunk`, for which the body has room. It is dropped if the host stopped reading, so
    /// that the response can still be received.
    fn push(&mut self, chunk: Vec<u8>) {
        if let Some(sender) = &mut self.sender {
            if sender.try_send_chunk(chunk).is_err() {
                self.sender = None;
            }
        }
    }
}

impl Drop for BodySink {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            sender.fail("the request was aborted before the end of its body".to_string());
        }
    }
}

/// A request whose head was parsed and that isn't sent yet.
struct Unsent {
    /// The request without its body, or why it can't be sent.
    request: Result<Request, RequestError>,
    /// The body so far.
    body: Vec<u8>,
    /// Whether the body has chunked transfer coding.
    chunked: bool,
    /// Whether the response has no body because the method is `HEAD`.
    head: bool,
    /// Whether the connection ends after the response.
    close: bool,
    /// Whether the client waits for a `100 Continue` response.
    continues: bool,
}

/// What a [`HostWriter`] does with the body of the request it parses.
enum BodyState {
    /// Collect it.
    Unsent(Box<Unsent>),
    /// Pass it to the host.
    Streaming(BodySink),
}

/// The sending half of a connection.
pub(crate) struct HostWriter {
    origin: Origin,
    /// The authority of `origin`, once a request was sent.
    authority: OnceCell<String>,
    shared: Rc<Shared>,
    /// The bytes of an incomplete request line.
    line: Vec<u8>,
    /// The method and the target of the request being parsed, and the parser of what follows its
    /// request line.
    message: Option<(String, String, Parser)>,
    /// The body of the request being parsed, once its head is complete.
    body: Option<BodyState>,
}

impl HostWriter {
    pub(crate) fn new(origin: Origin) -> Self {
        HostWriter {
            origin,
            authority: OnceCell::new(),
            shared: Rc::default(),
            line: Vec::new(),
            message: None,
            body: None,
        }
    }

    /// The exchange of the last request written, or an exchange that only returns the end of the
    /// connection if [`HostWriter::shutdown`] was called between requests. A second call returns
    /// `None`.
    pub(crate) fn take_exchange(&self) -> Option<Exchange> {
        self.shared.next.borrow_mut().take()
    }

    /// Whether the connection is between two requests.
    pub(crate) fn is_idle(&self) -> bool {
        self.line.is_empty()
            && self.message.is_none()
            && self.body.is_none()
            && !self.shared.busy.get()
            && !self.shared.ended.get()
    }

    /// The exchange that sends the request with the head `head` and the body `body`. The connection
    /// has to be idle.
    pub(crate) fn send_request(&mut self, head: RequestHead, body: Vec<u8>) -> Option<Exchange> {
        let unsent = self.unsent(head.method, &head.target, head.headers);
        self.send(unsent, OutgoingBody::Bytes(body.into()));
        self.take_exchange()
    }

    /// Parse the bytes of `data` for which there is room without waiting, and return their number.
    /// A request is sent once its head is complete.
    pub(crate) fn accept(&mut self, data: &[u8]) -> usize {
        let mut accepted = 0;
        for piece in data.chunks(PIECE) {
            if let Some(BodyState::Streaming(sink)) = &mut self.body {
                if sink.is_blocked() {
                    return accepted;
                }
            }
            self.parse(piece);
            accepted += piece.len();
        }
        self.stream_unsent();
        accepted
    }

    /// Parse all of `data`, waiting for room as needed.
    pub(crate) async fn write(&mut self, data: &[u8]) {
        let mut rest = data;
        loop {
            let accepted = self.accept(rest);
            rest = &rest[accepted..];
            if rest.is_empty() {
                return;
            }
            if let Some(BodyState::Streaming(sink)) = &mut self.body {
                if let Some(sender) = &mut sink.sender {
                    sender.ready().await;
                }
            }
        }
    }

    /// End the sending side: abort a request whose body is incomplete, and end the receiving side
    /// after the response in progress.
    pub(crate) fn shutdown(&mut self) {
        self.message = None;
        self.body = None;
        self.shared.ended.set(true);
        if !self.shared.busy.get() {
            let ended = Exchange::new(&self.shared, Stage::Ended);
            *self.shared.next.borrow_mut() = Some(ended);
        }
    }

    /// Parse `piece`. The bytes after a request are dropped until its response is complete, since
    /// a client doesn't send another request before then.
    fn parse(&mut self, piece: &[u8]) {
        let mut rest = piece;
        while self.message.is_none() {
            if self.shared.busy.get() || rest.is_empty() {
                return;
            }
            let end = memchr::memchr(b'\n', rest).map_or(rest.len(), |index| index + 1);
            self.line.extend_from_slice(&rest[..end]);
            rest = &rest[end..];
            if self.line.ends_with(b"\n") {
                let line = std::mem::take(&mut self.line);
                self.message = parse_request_line(line.trim_ascii());
            }
        }
        let mut chunk = Vec::new();
        let mut trailers = None;
        while let Some((method, target, parser)) = &mut self.message {
            let body = parser.take_body(rest);
            if !body.is_empty() {
                if chunk.try_reserve(rest.len()).is_err() {
                    return self.fail(NO_MEMORY.to_string());
                }
                chunk.extend_from_slice(body);
                rest = &rest[body.len()..];
            }
            match parser.next() {
                Ok(None) if rest.is_empty() => break,
                Ok(None) => {
                    // Between the data of two chunks, only the next line is fed, so that the data
                    // after it isn't copied into the parser.
                    let end = match memchr::memchr(b'\n', rest) {
                        Some(index) if parser.in_body() => index + 1,
                        _ => rest.len(),
                    };
                    if parser.feed(&rest[..end]).is_err() {
                        return self.fail(NO_MEMORY.to_string());
                    }
                    rest = &rest[end..];
                }
                Ok(Some(Event::Head(head))) => {
                    let (method, target) = (std::mem::take(method), std::mem::take(target));
                    let unsent = self.unsent(method, &target, head.headers);
                    self.body = Some(BodyState::Unsent(Box::new(unsent)));
                }
                Ok(Some(Event::Body(bytes))) => {
                    if chunk.is_empty() {
                        chunk = bytes;
                    } else if js::typedarray::try_append(&mut chunk, &bytes).is_err() {
                        return self.fail(NO_MEMORY.to_string());
                    }
                }
                Ok(Some(Event::Complete(received))) => {
                    self.message = None;
                    trailers = Some(received);
                }
                Err(error) => {
                    return self.fail(format!("the request is malformed: {}", error.reason));
                }
            }
        }
        if !chunk.is_empty() {
            self.push(chunk);
        }
        if let Some(trailers) = trailers {
            self.complete(trailers);
        }
    }

    /// Append `chunk` to the body of the request being parsed.
    fn push(&mut self, chunk: Vec<u8>) {
        match &mut self.body {
            Some(BodyState::Unsent(unsent)) => {
                if unsent.body.is_empty() {
                    unsent.body = chunk;
                } else if js::typedarray::try_append(&mut unsent.body, &chunk).is_err() {
                    return self.fail(NO_MEMORY.to_string());
                }
                if unsent.body.len() > COLLECT_LIMIT {
                    self.stream_unsent();
                }
            }
            Some(BodyState::Streaming(sink)) => sink.push(chunk),
            None => {}
        }
    }

    /// The end of the request being parsed: send it if it wasn't sent yet, and otherwise end its
    /// body.
    fn complete(&mut self, trailers: Trailers) {
        if matches!(&self.body, Some(BodyState::Unsent(unsent)) if unsent.chunked) {
            self.stream_unsent();
        }
        match self.body.take() {
            Some(BodyState::Unsent(mut unsent)) => {
                let body = std::mem::take(&mut unsent.body);
                self.send(*unsent, OutgoingBody::Bytes(body.into()));
            }
            Some(BodyState::Streaming(sink)) => sink.finish(trailers),
            None => {}
        }
    }

    /// Send the request being parsed, if it wasn't sent yet, with a body that takes the rest of
    /// its bytes as they are written.
    fn stream_unsent(&mut self) {
        let mut unsent = match self.body.take() {
            Some(BodyState::Unsent(unsent)) => unsent,
            body => {
                self.body = body;
                return;
            }
        };
        let (sender, body) = platform::http::body_channel();
        let mut sink = BodySink {
            sender: Some(sender),
        };
        let start = std::mem::take(&mut unsent.body);
        if !start.is_empty() {
            sink.push(start);
        }
        self.send(*unsent, body);
        self.body = Some(BodyState::Streaming(sink));
    }

    /// Create the exchange that sends `unsent` with `body`.
    fn send(&self, unsent: Unsent, body: OutgoingBody) {
        let stage = match unsent.request {
            Ok(request) => {
                Stage::Sending(Box::pin(platform::http::send(Request { body, ..request })))
            }
            Err(error) => Stage::Failed(error),
        };
        self.start_exchange(Exchange {
            head: unsent.head,
            close: unsent.close,
            continues: unsent.continues,
            origin: Some(self.origin.clone()),
            ..Exchange::new(&self.shared, stage)
        });
    }

    /// Make `exchange` the exchange [`HostWriter::take_exchange`] returns.
    fn start_exchange(&self, exchange: Exchange) {
        self.shared.busy.set(true);
        *self.shared.next.borrow_mut() = Some(exchange);
    }

    /// Abort the request being parsed. A request that wasn't sent yet fails with an error with
    /// `message`.
    fn fail(&mut self, message: String) {
        self.message = None;
        if !matches!(self.body.take(), Some(BodyState::Streaming(_))) {
            let stage = Stage::Failed(self.origin.error(Error::new(message)));
            self.start_exchange(Exchange::new(&self.shared, stage));
        }
    }

    /// The request with the method `method`, the target `target` and the header lines `headers`.
    fn unsent(&self, method: String, target: &str, mut headers: Vec<(String, String)>) -> Unsent {
        let head = method == "HEAD";
        let (mut chunked, mut close, mut continues) = (false, false, false);
        for (name, value) in &headers {
            if name.eq_ignore_ascii_case("connection") {
                close |= has_token(value, "close");
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                chunked |= has_token(value, "chunked");
            } else if name.eq_ignore_ascii_case("expect") {
                continues |= value.eq_ignore_ascii_case("100-continue");
            }
        }
        let url = match self.authority.get() {
            Some(authority) => self.origin.url(authority, &method, target),
            None => self.origin.authority().and_then(|authority| {
                let authority = self.authority.get_or_init(|| authority);
                self.origin.url(authority, &method, target)
            }),
        };
        let request = url.map(|url| {
            headers.retain(|(name, value)| {
                if name.eq_ignore_ascii_case("host") {
                    // A `wasi:http` host sets `Host` to the URL's authority.
                    return cfg!(not(target_arch = "wasm32"))
                        && Some(value) != self.authority.get();
                }
                if name.eq_ignore_ascii_case("content-length") {
                    return !chunked;
                }
                !CONNECTION_HEADERS
                    .iter()
                    .any(|header| header.eq_ignore_ascii_case(name))
            });
            Request {
                method,
                url,
                headers,
                body: OutgoingBody::Consumed,
                refused_headers: RefusedHeaders::Omit,
            }
        });
        Unsent {
            request,
            body: Vec::new(),
            chunked,
            head,
            close,
            continues,
        }
    }
}

/// The head of a request that is written as a whole, as `ClientRequest` formats it.
pub(crate) struct RequestHead {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    /// The number of bytes of the head.
    length: usize,
}

impl RequestHead {
    /// The head at the start of `bytes`, the first bytes of the `total` bytes written. Returns
    /// `None` if `bytes` doesn't contain the whole head, if the head has a line that isn't `name:
    /// value` or a line break other than CR LF, or if the rest of the bytes isn't a body with the
    /// length the head declares. [`Parser`] handles those.
    pub(crate) fn parse(bytes: &[u8], total: usize) -> Option<Self> {
        let end = memchr::memmem::find(bytes, b"\r\n\r\n")?;
        let length = end + 4;
        let decode = |bytes: &[u8]| match std::str::from_utf8(bytes) {
            Ok(text) if text.is_ascii() => text.to_string(),
            _ => platform::http::isomorphic_decode(bytes),
        };
        let mut rest = &bytes[..end + 2];
        let mut line = || {
            let end = memchr::memchr2(b'\r', b'\n', rest)?;
            let line = &rest[..end];
            rest = rest[end..].strip_prefix(b"\r\n")?;
            Some((line, rest.is_empty()))
        };
        let (start, mut last) = line()?;
        let start = start.strip_suffix(b" HTTP/1.1")?;
        let space = memchr::memchr(b' ', start)?;
        let (method, target) = (decode(&start[..space]), decode(&start[space + 1..]));
        if method.is_empty() || target.is_empty() {
            return None;
        }
        let mut headers = Vec::with_capacity(8);
        let mut content_length = None;
        while !last {
            let (field, is_last) = line()?;
            last = is_last;
            let colon = memchr::memchr(b':', field)?;
            let (name, value) = (&field[..colon], field[colon + 1..].trim_ascii());
            if name.is_empty() || !name.iter().all(u8::is_ascii_graphic) {
                return None;
            }
            if name.eq_ignore_ascii_case(b"transfer-encoding") {
                return None;
            }
            let value = decode(value);
            if name.eq_ignore_ascii_case(b"content-length") {
                let digits = !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
                if !digits || content_length.is_some() {
                    return None;
                }
                content_length = Some(value.parse::<usize>().ok()?);
            }
            headers.push((decode(name), value));
        }
        (length.checked_add(content_length.unwrap_or(0))? == total).then_some(RequestHead {
            method,
            target,
            headers,
            length,
        })
    }

    /// The number of bytes of the head.
    pub(crate) fn length(&self) -> usize {
        self.length
    }
}

/// The method and the target of the request line `line`, and a parser of the lines after it, or
/// `None` for an empty line.
///
/// The parser only accepts the methods `llhttp` supports, and a client can send any. It gets
/// another request line, since the framing of a request doesn't depend on its request line.
fn parse_request_line(line: &[u8]) -> Option<(String, String, Parser)> {
    if line.is_empty() {
        return None;
    }
    let line = platform::http::isomorphic_decode(line);
    let (method, target) = line.split_once(' ').unwrap_or((&line, "/"));
    let target = target.rsplit_once(' ').map_or(target, |(target, _)| target);
    let mut parser = Parser::new(Kind::Request, usize::MAX, None, true);
    parser.feed(b"POST / HTTP/1.1\r\n").ok()?;
    Some((method.to_string(), target.to_string(), parser))
}

/// Whether the comma-separated header value `value` has the token `token`, ignoring case.
fn has_token(value: &str, token: &str) -> bool {
    value
        .split(',')
        .any(|part| part.trim().eq_ignore_ascii_case(token))
}

/// A request in progress, whose [`Exchange::receive`] returns its response.
pub(crate) struct Exchange {
    shared: Rc<Shared>,
    stage: Stage,
    /// The origin the request is sent to, for its errors.
    origin: Option<Origin>,
    /// Whether the request's method is `HEAD`.
    head: bool,
    /// Whether the connection ends after the response.
    close: bool,
    /// Whether a `100 Continue` response comes before the response.
    continues: bool,
}

/// The progress of an [`Exchange`].
enum Stage {
    /// The request failed before it was sent.
    Failed(RequestError),
    /// Waiting for the head of the response.
    Sending(Pin<Box<dyn Future<Output = Result<Response, Error>>>>),
    /// Reading the body of the response.
    Body(BodyRead, Framing),
    /// The response is complete, and the connection stays open.
    Done,
    /// The connection ended.
    Ended,
}

/// A read from the body of a response.
type BodyRead = Pin<Box<dyn Future<Output = (IncomingBody, BodyChunk)>>>;

/// The bytes read from the body of a response, or `None` at its end.
type BodyChunk = Result<Option<Vec<u8>>, Error>;

/// How the body of a response is framed.
#[derive(Clone, Copy)]
enum Framing {
    /// By its `Content-Length`, with this many bytes left.
    Length(u64),
    /// With chunked transfer coding.
    Chunked,
}

/// Read the next bytes of `body`, whose rest has the framing `framing`.
fn read_body(mut body: IncomingBody, framing: Framing) -> BodyRead {
    let size = match framing {
        Framing::Length(remaining) => remaining.min(READ_BYTES as u64) as usize,
        Framing::Chunked => READ_BYTES,
    };
    Box::pin(async move {
        let chunk = body.read_into(Vec::with_capacity(size)).await;
        (body, chunk)
    })
}

/// What an [`Exchange`] received.
pub(crate) enum Incoming {
    /// Bytes, or the end of the connection.
    Bytes(Received),
    /// A part of the response.
    Response(ResponsePart),
}

/// A part of a response: its head, a chunk of its body and its end, if they are in this part.
pub(crate) struct ResponsePart {
    pub(super) head: Option<Head>,
    /// The framing of the rest of the body, starting with `body`.
    framing: Framing,
    /// Empty without a chunk.
    pub(super) body: Vec<u8>,
    /// The trailers, if the response ends after `body`.
    pub(super) end: Option<Trailers>,
}

impl ResponsePart {
    /// The number of bytes of the head, if this part has one.
    pub(super) fn head_length(&self) -> Option<usize> {
        self.head.as_ref().map(|head| {
            let fields = head.headers.iter().map(field_length).sum::<usize>();
            "HTTP/1.1 200 \r\n\r\n".len() + head.reason.len() + fields
        })
    }

    /// The number of bytes [`ResponsePart::into_bytes`] returns.
    pub(crate) fn wire_length(&self) -> usize {
        let framing = match self.framing {
            Framing::Length(_) => 0,
            Framing::Chunked => {
                let size = match self.body.len() {
                    0 => 0,
                    length => (length.ilog2() / 4 + 1) as usize + 4,
                };
                let end = self.end.as_ref().map_or(0, |trailers| {
                    5 + trailers.iter().map(field_length).sum::<usize>()
                });
                size + end
            }
        };
        self.head_length().unwrap_or_default() + framing + self.body.len()
    }

    /// The bytes of the HTTP/1.1 message this is a part of.
    pub(crate) fn into_bytes(self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.wire_length());
        if let Some(head) = &self.head {
            let line = format!("HTTP/1.1 {} {}\r\n", head.status, head.reason);
            bytes.extend_from_slice(line.as_bytes());
            for (name, value) in &head.headers {
                push_field(&mut bytes, name, value);
            }
            bytes.extend_from_slice(b"\r\n");
        }
        if matches!(self.framing, Framing::Length(_)) {
            bytes.extend_from_slice(&self.body);
            return bytes;
        }
        if !self.body.is_empty() {
            bytes.extend_from_slice(format!("{:x}\r\n", self.body.len()).as_bytes());
            bytes.extend_from_slice(&self.body);
            bytes.extend_from_slice(b"\r\n");
        }
        if let Some(trailers) = &self.end {
            bytes.extend_from_slice(b"0\r\n");
            for (name, value) in trailers {
                push_field(&mut bytes, name, value);
            }
            bytes.extend_from_slice(b"\r\n");
        }
        bytes
    }

    /// A response head after which a parser parses the bytes of this part, which has no head.
    pub(super) fn resumed_head(&self) -> Vec<u8> {
        let framing = match self.framing {
            Framing::Length(remaining) => format!("Content-Length: {remaining}"),
            Framing::Chunked => "Transfer-Encoding: chunked".to_string(),
        };
        format!("HTTP/1.1 200 OK\r\n{framing}\r\n\r\n").into_bytes()
    }
}

impl Exchange {
    fn new(shared: &Rc<Shared>, stage: Stage) -> Self {
        Exchange {
            shared: Rc::clone(shared),
            stage,
            origin: None,
            head: false,
            close: false,
            continues: false,
        }
    }

    /// Whether [`Exchange::receive`] has nothing left to return, because the response is complete
    /// and the connection stays open.
    pub(crate) fn is_done(&self) -> bool {
        matches!(self.stage, Stage::Done)
    }

    /// The next part of the response, the end of the connection, or why the request failed. The
    /// connection ends early if the server closed it before the end of its response.
    pub(crate) async fn receive(&mut self) -> Result<Incoming, RequestError> {
        let result = match &mut self.stage {
            Stage::Ended => return Ok(Incoming::Bytes(Received::End)),
            Stage::Done => return std::future::pending().await,
            Stage::Failed(_) => {
                self.shared.busy.set(false);
                let failed = std::mem::replace(&mut self.stage, Stage::Ended);
                let Stage::Failed(error) = failed else {
                    return Ok(Incoming::Bytes(Received::End));
                };
                return Err(error);
            }
            Stage::Body(..) => return Ok(self.receive_body(None).await),
            Stage::Sending(response) if std::mem::take(&mut self.continues) => {
                // Hosts don't report informational responses. A client that sent
                // `Expect: 100-continue` doesn't write its body before it gets one, so it gets one
                // unless the response is there already.
                match futures_lite::future::poll_once(response).await {
                    Some(result) => result,
                    None => {
                        let response = b"HTTP/1.1 100 Continue\r\n\r\n";
                        return Ok(Incoming::Bytes(Received::Bytes(response.to_vec())));
                    }
                }
            }
            Stage::Sending(response) => response.await,
        };
        match result {
            Ok(response) => Ok(self.receive_head(response).await),
            Err(error) => {
                self.end();
                let closed = Cause {
                    operation: Operation::Transfer,
                    code: "ECONNRESET",
                };
                match &self.origin {
                    Some(origin) if error.cause != Some(closed) => Err(origin.error(error)),
                    _ => Ok(Incoming::Bytes(Received::End)),
                }
            }
        }
    }

    /// The head of `response`, with the first chunk of its body if that is there already.
    async fn receive_head(&mut self, response: Response) -> Incoming {
        let Response {
            status,
            mut headers,
            body,
            reason,
        } = response;
        let bodyless = self.head || platform::http::status_forbids_content(status);
        let mut lengths = headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("content-length"));
        let length = match (lengths.next(), lengths.next()) {
            (Some((_, length)), None) => length.parse::<u64>().ok(),
            _ => None,
        };
        let mut has_connection = false;
        for (name, value) in &headers {
            if name.eq_ignore_ascii_case("connection") {
                has_connection = true;
                self.close |= has_token(value, "close");
            }
        }
        headers.retain(|(name, _)| {
            !name.eq_ignore_ascii_case("transfer-encoding")
                && (bodyless || length.is_some() || !name.eq_ignore_ascii_case("content-length"))
        });
        if self.close && !has_connection {
            headers.push(("Connection".to_string(), "close".to_string()));
        }
        if !bodyless && length.is_none() {
            headers.push(("Transfer-Encoding".to_string(), "chunked".to_string()));
        }
        let head = Head {
            method: String::new(),
            url: String::new(),
            status,
            // The host doesn't always tell the reason phrase.
            reason: if reason.is_empty() {
                super::status_text(status).unwrap_or_default().to_string()
            } else {
                reason
            },
            major: 1,
            minor: 1,
            headers,
            upgrade: false,
            keep_alive: !self.close,
        };
        let framing = match length {
            _ if bodyless => Framing::Length(0),
            Some(length) => Framing::Length(length),
            None => Framing::Chunked,
        };
        if matches!(framing, Framing::Length(0)) {
            self.complete();
            return Incoming::Response(ResponsePart {
                head: Some(head),
                framing,
                body: Vec::new(),
                end: Some(Vec::new()),
            });
        }
        self.stage = Stage::Body(read_body(body, framing), framing);
        self.receive_body(Some(head)).await
    }

    /// The next chunk of the body, after `head` if it is given, with the end of the response if
    /// that is known already. With `head`, this doesn't wait for the chunk.
    async fn receive_body(&mut self, head: Option<Head>) -> Incoming {
        let Stage::Body(read, framing) = &mut self.stage else {
            return Incoming::Bytes(Received::End);
        };
        let mut part = ResponsePart {
            framing: *framing,
            body: Vec::new(),
            end: None,
            head,
        };
        let next = if part.head.is_none() {
            Some(read.as_mut().await)
        } else {
            futures_lite::future::poll_once(read.as_mut()).await
        };
        let Some((mut body, chunk)) = next else {
            return Incoming::Response(part);
        };
        match (chunk, &mut *framing) {
            (Ok(Some(mut chunk)), Framing::Length(remaining)) => {
                chunk.truncate(usize::try_from(*remaining).unwrap_or(usize::MAX));
                *remaining -= chunk.len() as u64;
                part.body = chunk;
                if *remaining == 0 {
                    part.end = Some(Vec::new());
                    self.complete();
                } else {
                    *read = read_body(body, *framing);
                }
            }
            (Ok(Some(chunk)), Framing::Chunked) => {
                part.body = chunk;
                // The end usually follows the last chunk at once.
                *read = read_body(body, *framing);
                match futures_lite::future::poll_once(read.as_mut()).await {
                    Some((mut body, Ok(None))) => {
                        part.end = Some(body.take_trailers());
                        self.complete();
                    }
                    Some(result) => *read = Box::pin(std::future::ready(result)),
                    None => {}
                }
            }
            (Ok(None), Framing::Chunked) => {
                part.end = Some(body.take_trailers());
                self.complete();
            }
            (Ok(None), Framing::Length(_)) | (Err(_), _) => {
                self.end();
                if part.head.is_none() {
                    return Incoming::Bytes(Received::End);
                }
            }
        }
        Incoming::Response(part)
    }

    /// The response is complete.
    fn complete(&mut self) {
        self.shared.busy.set(false);
        self.stage = if self.close || self.shared.ended.get() {
            Stage::Ended
        } else {
            Stage::Done
        };
    }

    /// The connection ended before the end of the response.
    fn end(&mut self) {
        self.shared.busy.set(false);
        self.stage = Stage::Ended;
    }
}

/// The number of bytes of a header line, whose value has a character for each of its bytes.
fn field_length((name, value): &(String, String)) -> usize {
    let value = if value.is_ascii() {
        value.len()
    } else {
        value.chars().count()
    };
    name.len() + value + 4
}

/// Append the header line of the header `name` with the value `value` to `bytes`.
fn push_field(bytes: &mut Vec<u8>, name: &str, value: &str) {
    bytes.extend_from_slice(name.as_bytes());
    bytes.extend_from_slice(b": ");
    bytes.extend_from_slice(&platform::http::isomorphic_encode(value));
    bytes.extend_from_slice(b"\r\n");
}
