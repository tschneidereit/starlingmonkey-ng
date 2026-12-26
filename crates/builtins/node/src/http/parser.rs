// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The HTTP/1.x parser of the listening `http.Server` and of client requests: request and
//! response heads through `httparse`, and bodies framed by `Content-Length`, decoded from chunked
//! transfer coding, or, for responses, read until the connection closes.
//!
//! [`Parser::feed`] appends received bytes, and each [`Parser::next`] returns the next event the
//! buffered bytes complete. Error codes and reasons are those of Node.js's `llhttp`. After an
//! error, each further chunk fed reports the error again. A lenient parser accepts what
//! `llhttp`'s lenient flags accept: header values with control characters, line feeds without a
//! carriage return, carriage returns without a line feed where `llhttp` ends a line at them,
//! `Transfer-Encoding` with `Content-Length`, and data after a message that closes the connection.
//! Both modes decode `Transfer-Encoding`, `Connection` and `Proxy-Connection` values with
//! `llhttp`'s token rules, in the head and in the trailer section.

use web_fetch::algorithms::is_http_token_byte;

/// The parsed head of a message.
pub(crate) struct Head {
    /// The method of a request, and empty for a response.
    pub method: String,
    /// The request target of a request, and empty for a response.
    pub url: String,
    /// The status code of a response, and 0 for a request.
    pub status: u16,
    /// The reason phrase of a response as received, decoded as Latin-1, and empty for a request.
    pub reason: String,
    /// The major and minor HTTP version: 0.9, 1.0, 1.1 or 2.0 for a request, and any digits for
    /// a response.
    pub major: u8,
    pub minor: u8,
    /// The header lines as received, with values decoded as Latin-1.
    pub headers: Vec<(String, String)>,
    /// Whether the request is a `CONNECT` request, or asks to upgrade the connection with an
    /// `Upgrade` header and an `upgrade` token in `Connection`. A response upgrades the
    /// connection with both headers and status 101.
    pub upgrade: bool,
    /// Whether the connection stays open after the message: HTTP/1.1 without `Connection: close`,
    /// or another version with `Connection: keep-alive`. A response whose body lasts until the
    /// connection closes doesn't keep it open, unless its status is 1xx, 204 or 304.
    pub keep_alive: bool,
}

/// What the buffered bytes complete.
pub(super) enum Event {
    /// A message head.
    Head(Head),
    /// Bytes of the body of the current message.
    Body(Vec<u8>),
    /// The end of the current message, with its trailer lines.
    Complete(Vec<(String, String)>),
}

/// The messages a parser parses.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Request,
    Response,
}

/// What follows a head, which [`Parser::after_head`] sets.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum HeadAction {
    /// The body the head frames.
    Body,
    /// No body: the message is complete.
    SkipBody,
    /// No body, and the rest of the connection's bytes belong to another protocol.
    Upgrade,
}

/// A parse error, with `llhttp`'s code and reason.
#[derive(Clone, Debug)]
pub(super) struct ParseError {
    pub code: &'static str,
    pub reason: &'static str,
    /// The number of bytes of the last chunk fed that were parsed before the error.
    pub bytes_parsed: usize,
}

/// A parse error before its position in the last chunk is known: the code, the reason, and the
/// position in the parser's buffer where `llhttp` reports it, or `None` for the end of the bytes
/// parsed.
struct Failure(&'static str, &'static str, Option<usize>);

/// How the body of the current message ends.
enum Body {
    /// After this many more bytes.
    Length(u64),
    /// Chunked transfer coding, at this point of a chunk.
    Chunked(Chunk),
    /// When the connection closes.
    UntilClose,
}

/// The position in a chunked body.
enum Chunk {
    /// In a chunk size line, after the bytes this records.
    Size(SizeLine),
    /// In a chunk's data, with this many bytes left.
    Data(u64),
    /// At the line break after a chunk's data.
    DataEnd,
    /// In the trailer section after the last chunk.
    Trailers,
}

/// The bytes that leave an incomplete head incomplete and without an error when appended to it,
/// at the point where the buffer ends.
#[derive(Clone, Copy, Default, PartialEq)]
enum Continue {
    /// None: the head is parsed again with the next bytes.
    #[default]
    Nothing,
    /// Letters, in the scheme of a request target.
    Letters,
    /// The characters of an authority, in the authority of a request target.
    Authority,
    /// Visible ASCII characters, in the path, query or fragment of a request target.
    Target,
    /// Bytes other than CR and LF, in the reason phrase of a status line.
    Reason,
    /// Token characters, in the name of a header line.
    Name,
    /// The characters of a header value, in the value of a header line.
    Value,
    /// Bytes other than CR and LF, in the value of a header line of a lenient parser.
    Line,
}

impl Continue {
    fn accepts(self, byte: u8) -> bool {
        match self {
            Continue::Nothing => false,
            Continue::Letters => byte.is_ascii_alphabetic(),
            Continue::Authority => is_authority_byte(byte),
            Continue::Target => (0x21..=0x7e).contains(&byte),
            Continue::Reason => byte != b'\r' && byte != b'\n',
            Continue::Name => is_http_token_byte(byte),
            Continue::Value => byte == b'\t' || (0x20..=0x7e).contains(&byte) || byte >= 0x80,
            Continue::Line => byte != b'\r' && byte != b'\n',
        }
    }
}

/// A part of a head, or, if the buffer ends before it does, the bytes that continue it.
enum Progress<T> {
    Done(T),
    Partial(Continue),
}

/// What [`Parser::parse_head`] found in the buffered bytes of an incomplete head, so that the next
/// bytes are parsed without parsing the bytes before them again.
#[derive(Default)]
struct HeadProgress {
    /// The number of buffered bytes found to be an incomplete head, or 0.
    scanned: usize,
    /// The bytes that continue the incomplete head.
    continues: Continue,
    /// The start line, once it is complete.
    line: Option<StartLine>,
    /// The position of the first header line not known to be complete and valid.
    checked: usize,
}

/// What the parser expects next.
enum State {
    /// A message head.
    Head,
    /// The body of the current message.
    Body(Body),
    /// The end of a message whose connection is upgraded, then [`State::Done`].
    Upgraded,
    /// Nothing: the connection was upgraded.
    Done,
    /// Nothing but line breaks, after a message that closes the connection.
    Closed,
    /// Nothing, after this error. `true` while the last chunk fed hasn't reported it.
    Failed(ParseError, bool),
    /// This error, after the head that [`Parser::next`] returned last.
    Rejected(ParseError),
}

/// The largest message head accepted by default, in bytes: `http.maxHeaderSize`.
pub(super) const DEFAULT_MAX_HEADER_SIZE: usize = 16384;

/// The most header lines of a message kept by default.
pub(super) const DEFAULT_MAX_HEADERS: usize = 1000;

/// The most bytes of chunk extension names and values a chunk size line may have: Node.js's
/// `kMaxChunkExtensionsSize`.
const MAX_CHUNK_EXTENSIONS: usize = 16 * 1024;

/// The flags `llhttp` sets from the framing header fields of a message's head and trailer section.
#[derive(Clone, Copy, Default)]
struct Framing {
    /// A `Connection` or `Proxy-Connection` token `close`.
    connection_close: bool,
    /// A `Connection` or `Proxy-Connection` token `keep-alive`.
    connection_keep_alive: bool,
    /// A `Connection` or `Proxy-Connection` token `upgrade`.
    connection_upgrade: bool,
    /// An `Upgrade` header with a value.
    upgrade: bool,
    /// A `Transfer-Encoding` header.
    transfer_encoding: bool,
    /// Whether the last `Transfer-Encoding` value ends with the coding `chunked`.
    chunked: bool,
    content_length: Option<u64>,
}

/// What `llhttp_should_keep_alive` reads of the current message.
#[derive(Default)]
struct Message {
    framing: Framing,
    major: u8,
    minor: u8,
    /// The status of a response, and 0 for a request.
    status: u16,
    /// Whether [`Parser::after_head`] skipped the body.
    skip_body: bool,
}

impl Message {
    /// Whether the message of `kind` keeps the connection open: HTTP/1.1 without a `close` token,
    /// or another version with a `keep-alive` token, and a body that doesn't last until the
    /// connection closes.
    fn keeps_alive(&self, kind: Kind) -> bool {
        let framing = &self.framing;
        let persistent = if self.major > 0 && self.minor > 0 {
            !framing.connection_close
        } else {
            framing.connection_keep_alive
        };
        persistent && !self.needs_eof(kind)
    }

    /// Whether the body of the message of `kind` lasts until the connection closes, as in
    /// `llhttp_message_needs_eof`: a response with status other than 1xx, 204 and 304
    /// whose body wasn't skipped, and that has a `Transfer-Encoding` that doesn't end with
    /// `chunked`, or neither `Transfer-Encoding` nor `Content-Length`.
    fn needs_eof(&self, kind: Kind) -> bool {
        if kind == Kind::Request
            || self.status / 100 == 1
            || matches!(self.status, 204 | 304)
            || self.skip_body
        {
            return false;
        }
        let framing = &self.framing;
        if framing.transfer_encoding && !framing.chunked {
            return true;
        }
        !framing.chunked && framing.content_length.is_none()
    }
}

/// The parser of one connection's requests or responses.
pub(super) struct Parser {
    kind: Kind,
    /// Whether the parser accepts what `llhttp`'s lenient flags accept.
    lenient: bool,
    /// The bytes received and not parsed yet.
    buffer: bytes::BytesMut,
    /// The position of the first byte of `buffer` in the connection's bytes, which can exceed
    /// `usize` on wasm32.
    position: u64,
    /// The position of the first byte of the last chunk fed in the connection's bytes.
    chunk_start: u64,
    state: State,
    /// The largest message head accepted, in bytes.
    max_header_size: usize,
    /// The most header lines a message may have, or `None` for no limit.
    max_headers: Option<usize>,
    /// When the current message began, in milliseconds of the monotonic clock, or `None` between
    /// messages. A connection's first message begins when the parser is created.
    started: Option<f64>,
    /// Whether a byte of the current message arrived.
    in_message: bool,
    /// The current message's version, status and framing flags.
    message: Message,
    /// Whether the head of the current message was parsed.
    headers_complete: bool,
    /// What the buffer holds of an incomplete head.
    head: HeadProgress,
    /// Whether the current message is received in parts, without parsing it.
    in_parts: bool,
}

impl Default for Parser {
    fn default() -> Self {
        Parser::new(Kind::Request, DEFAULT_MAX_HEADER_SIZE, None, false)
    }
}

/// `bytes` decoded as Latin-1.
fn latin1(bytes: &[u8]) -> String {
    if bytes.is_ascii() {
        // SAFETY: ASCII is valid UTF-8.
        return unsafe { String::from_utf8_unchecked(bytes.to_vec()) };
    }
    bytes.iter().map(|&byte| byte as char).collect()
}

/// Whether `bytes` has a byte other than a line break.
fn has_content(bytes: &[u8]) -> bool {
    bytes.iter().any(|&byte| byte != b'\r' && byte != b'\n')
}

/// The position of the first carriage return in `bytes` that a byte other than a line feed
/// follows.
fn bare_carriage_return(bytes: &[u8]) -> Option<usize> {
    memchr::memchr_iter(b'\r', bytes)
        .find(|&index| bytes.get(index + 1).is_some_and(|&next| next != b'\n'))
}

impl Parser {
    /// A parser of `kind` messages accepting heads of up to `max_header_size` bytes with up to
    /// `max_headers` header lines, leniently if `lenient`.
    pub fn new(
        kind: Kind,
        max_header_size: usize,
        max_headers: Option<usize>,
        lenient: bool,
    ) -> Self {
        Parser {
            kind,
            lenient,
            buffer: bytes::BytesMut::new(),
            position: 0,
            chunk_start: 0,
            state: State::Head,
            max_header_size,
            max_headers,
            started: Some(crate::support::now_ms()),
            in_message: false,
            message: Message::default(),
            headers_complete: false,
            head: HeadProgress::default(),
            in_parts: false,
        }
    }

    /// Whether a part of a message, with a head of `head` bytes if it starts one, can be handled
    /// without parsing it: the head is within the size limit and no other message is in progress,
    /// or the parts before were handled that way too.
    pub fn takes_part(&self, head: Option<usize>) -> bool {
        match head {
            Some(length) => {
                length <= self.max_header_size
                    && !self.in_parts
                    && matches!(self.state, State::Head)
                    && self.buffer.is_empty()
            }
            None => self.in_parts,
        }
    }

    /// Record that a part of a message is handled without parsing it. `last` is whether it ends
    /// the message.
    pub fn handle_part(&mut self, last: bool) {
        self.in_parts = !last;
    }

    /// Parse the bytes of the rest of the message whose parts were handled without parsing them
    /// so far, if there is one. `head` is a head that frames the rest.
    pub fn resume_parsing(&mut self, head: &[u8]) -> Result<(), std::collections::TryReserveError> {
        if std::mem::take(&mut self.in_parts) {
            self.feed(head)?;
            let _ = self.next();
            self.after_head(HeadAction::Body);
        }
        Ok(())
    }

    /// Append received bytes. Fails if allocating room for them fails.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), std::collections::TryReserveError> {
        self.chunk_start = self.position + self.buffer.len() as u64;
        match &mut self.state {
            State::Done => return Ok(()),
            State::Failed(_, report) => {
                *report = !bytes.is_empty();
                return Ok(());
            }
            State::Rejected(error) => {
                self.state = State::Failed(error.clone(), !bytes.is_empty());
                return Ok(());
            }
            _ => {}
        }
        if !self.in_message && has_content(bytes) {
            if self.started.is_none() {
                self.started = Some(crate::support::now_ms());
                self.headers_complete = false;
            }
            self.in_message = true;
        }
        // `BytesMut` has no fallible reserve, so a buffer without room for `bytes` is copied into
        // a `Vec` reserved fallibly.
        if !self.buffer.try_reclaim(bytes.len()) {
            let mut grown = Vec::new();
            grown.try_reserve(self.buffer.len() + bytes.len())?;
            grown.extend_from_slice(&self.buffer);
            self.buffer = bytes::BytesMut::from(bytes::Bytes::from(grown));
        }
        self.buffer.extend_from_slice(bytes);
        Ok(())
    }

    /// Whether the parser is in the body of a message.
    pub fn in_body(&self) -> bool {
        matches!(self.state, State::Body(_))
    }

    /// The bytes at the start of `bytes` that belong to the body and count as parsed, so that they
    /// don't have to be fed. Returns no bytes if the parser isn't in the data of a body, or didn't
    /// parse all bytes fed before.
    pub fn take_body<'b>(&mut self, bytes: &'b [u8]) -> &'b [u8] {
        if !self.buffer.is_empty() {
            return &[];
        }
        let (State::Body(Body::Length(remaining))
        | State::Body(Body::Chunked(Chunk::Data(remaining)))) = &mut self.state
        else {
            return &[];
        };
        let take = (*remaining).min(bytes.len() as u64) as usize;
        *remaining -= take as u64;
        self.position += take as u64;
        if let State::Body(Body::Chunked(chunk @ Chunk::Data(0))) = &mut self.state {
            *chunk = Chunk::DataEnd;
        }
        &bytes[..take]
    }

    /// Whether a message is in progress: its first byte arrived and it didn't complete.
    pub fn active(&self) -> bool {
        self.in_message
    }

    /// Whether the message in progress has been longer than `headers_timeout` milliseconds
    /// without a complete head, or longer than `request_timeout` milliseconds. A timeout of 0
    /// never expires.
    pub fn expired(&self, now: f64, headers_timeout: f64, request_timeout: f64) -> bool {
        let Some(started) = self.started else {
            return false;
        };
        let elapsed = now - started;
        (!self.headers_complete && headers_timeout > 0.0 && elapsed > headers_timeout)
            || (request_timeout > 0.0 && elapsed > request_timeout)
    }

    /// Stop timing the message in progress, so [`Parser::expired`] no longer reports it.
    pub fn forget_start(&mut self) {
        self.started = None;
    }

    /// Fail with `code` and `llhttp`'s reason for a callback error, which the next bytes fed
    /// report.
    pub fn fail_callback(&mut self, code: &'static str) {
        let error = ParseError {
            code,
            reason: "User callback error",
            bytes_parsed: 0,
        };
        self.state = State::Failed(error, false);
        self.in_parts = false;
    }

    /// Stop parsing, and return the bytes received and not parsed.
    pub fn take_rest(&mut self) -> Vec<u8> {
        self.state = State::Done;
        self.head = HeadProgress::default();
        self.position += self.buffer.len() as u64;
        std::mem::take(&mut self.buffer).into()
    }

    /// Set what follows the head [`Parser::next`] returned last, unless it upgraded the
    /// connection.
    pub fn after_head(&mut self, action: HeadAction) {
        if !matches!(self.state, State::Body(_)) {
            return;
        }
        match action {
            HeadAction::Body => {}
            HeadAction::SkipBody => {
                self.message.skip_body = true;
                self.state = State::Body(Body::Length(0));
            }
            HeadAction::Upgrade => self.state = State::Upgraded,
        }
    }

    /// Check that the peer may end the connection now: between messages, or in a message whose
    /// body lasts until the end, a response's or a lenient parser's request's. Returns the end of
    /// that message.
    pub fn finish(&mut self) -> Result<Option<Event>, ParseError> {
        match self.state {
            State::Head if !has_content(&self.buffer) => Ok(None),
            State::Done | State::Closed | State::Failed(..) => Ok(None),
            State::Rejected(ref error) => {
                let error = error.clone();
                self.state = State::Failed(error.clone(), false);
                Err(error)
            }
            State::Body(Body::UntilClose) => Ok(Some(self.complete(Vec::new(), true))),
            _ => {
                let error = ParseError {
                    code: "HPE_INVALID_EOF_STATE",
                    reason: "Invalid EOF state",
                    bytes_parsed: 0,
                };
                self.state = State::Failed(error.clone(), false);
                Err(error)
            }
        }
    }

    /// The next event the buffered bytes complete, or `None` if they complete none.
    pub fn next(&mut self) -> Result<Option<Event>, ParseError> {
        let result = match &mut self.state {
            State::Head => self.parse_head(),
            State::Body(Body::Length(_)) => Ok(self.length_body()),
            State::Body(Body::Chunked(_)) => self.chunked_body(),
            State::Body(Body::UntilClose) => {
                Ok((!self.buffer.is_empty()).then(|| Event::Body(self.consume(self.buffer.len()))))
            }
            State::Upgraded => {
                self.state = State::Done;
                self.in_message = false;
                self.started = None;
                Ok(Some(Event::Complete(Vec::new())))
            }
            State::Done => Ok(None),
            // `llhttp`'s lenient flags parse the messages after one that closes the connection,
            // such as the final response after an HTTP/1.0 informational one. Requests after one
            // that closes the connection are dropped.
            State::Closed
                if self.lenient && self.kind == Kind::Response && has_content(&self.buffer) =>
            {
                self.state = State::Head;
                self.in_message = true;
                self.parse_head()
            }
            State::Closed if self.lenient => {
                self.consume(self.buffer.len());
                Ok(None)
            }
            State::Closed => match self
                .buffer
                .iter()
                .position(|&byte| byte != b'\r' && byte != b'\n')
            {
                Some(index) => Err(Failure(
                    "HPE_CLOSED_CONNECTION",
                    "Data after `Connection: close`",
                    Some(index + 1),
                )),
                None => {
                    self.consume(self.buffer.len());
                    Ok(None)
                }
            },
            State::Rejected(error) => {
                let error = error.clone();
                self.state = State::Failed(error.clone(), false);
                return Err(error);
            }
            State::Failed(error, report) => {
                if !*report {
                    return Ok(None);
                }
                *report = false;
                let mut error = error.clone();
                error.bytes_parsed = 0;
                return Err(error);
            }
        };
        result.map_err(|failure| {
            let error = self.parse_error(failure);
            self.state = State::Failed(error.clone(), false);
            error
        })
    }

    /// The parse error for `failure`, at its position in the buffer.
    fn parse_error(&self, Failure(code, reason, at): Failure) -> ParseError {
        let at = self.position + at.unwrap_or(0) as u64;
        ParseError {
            code,
            reason,
            // The difference is at most the buffer's length, so it fits in `usize`.
            bytes_parsed: at.saturating_sub(self.chunk_start) as usize,
        }
    }

    /// Drop the first `count` buffered bytes.
    fn consume(&mut self, count: usize) -> Vec<u8> {
        self.position += count as u64;
        self.head = HeadProgress::default();
        self.buffer.split_to(count).to_vec()
    }

    /// Whether the current message keeps the connection open, as `llhttp_should_keep_alive`
    /// returns when the message ends.
    fn keeps_alive(&self) -> bool {
        self.message.keeps_alive(self.kind)
    }

    /// End the current message, and the connection's messages if `ended`, the connection closed,
    /// or if the message doesn't keep the connection open.
    fn complete(&mut self, trailers: Vec<(String, String)>, ended: bool) -> Event {
        let closing = ended || !self.keeps_alive();
        self.state = if closing { State::Closed } else { State::Head };
        self.in_message = !closing && has_content(&self.buffer);
        self.started = self.in_message.then(crate::support::now_ms);
        self.headers_complete = false;
        Event::Complete(trailers)
    }

    fn parse_head(&mut self) -> Result<Option<Event>, Failure> {
        // Line breaks before a start line are ignored.
        let leading = self
            .buffer
            .iter()
            .take_while(|&&byte| byte == b'\r' || byte == b'\n')
            .count();
        if leading > 0 {
            self.consume(leading);
        }
        if self.buffer.is_empty() {
            return Ok(None);
        }
        let overflow =
            |length: usize| Failure("HPE_HEADER_OVERFLOW", "Header overflow", Some(length));
        // The head stays incomplete if the bytes after those found to be an incomplete head all
        // continue it.
        let head = &self.head;
        if head.scanned > 0
            && self.buffer[head.scanned..]
                .iter()
                .all(|&byte| head.continues.accepts(byte))
        {
            return self.incomplete(head.continues);
        }
        if self.head.line.is_none() {
            let line = match self.kind {
                Kind::Request => request_line(&self.buffer, self.lenient)?,
                Kind::Response => status_line(&self.buffer, self.lenient)?,
            };
            match line {
                Progress::Done(line) => {
                    self.head.checked = line.end;
                    self.head.line = Some(line);
                }
                Progress::Partial(continues) => return self.incomplete(continues),
            }
        }
        let line = self.head.line.take().expect("the start line is complete");
        // The header lines before `checked` are complete and valid, so the head is incomplete if
        // the lines from there are.
        if self.fields_incomplete(self.head.checked, line.end) {
            let checked = self.head.checked;
            let lines = &self.buffer[checked..];
            self.head.checked =
                memchr::memrchr(b'\n', lines).map_or(checked, |index| checked + index + 1);
            // A lenient parser also ends a line at a CR followed by a byte other than LF.
            let last_line =
                memchr::memrchr2(b'\r', b'\n', lines).map_or(lines, |index| &lines[index + 1..]);
            let continues = if lines.last() == Some(&b'\r') {
                Continue::Nothing
            } else if !last_line.contains(&b':') {
                Continue::Name
            } else if self.lenient {
                Continue::Line
            } else {
                Continue::Value
            };
            self.head.line = Some(line);
            return self.incomplete(continues);
        }
        let fields = header_fields(&self.buffer, line.end, self.max_header_size, self.lenient)?;
        let Some((head_end, parsed)) = fields else {
            self.head.line = Some(line);
            return self.incomplete(Continue::Nothing);
        };
        if !self.lenient {
            if let Some(index) = bare_carriage_return(&self.buffer[..head_end]) {
                return Err(lf_expected(index));
            }
        }
        if head_end > self.max_header_size {
            return Err(overflow(self.max_header_size));
        }
        // The position in the buffer of the first byte of `bytes`, a slice of it.
        let offset = |bytes: &[u8]| bytes.as_ptr() as usize - self.buffer.as_ptr() as usize;
        if let Some(excess) = self.max_headers.and_then(|max| parsed.get(max)) {
            return Err(overflow(offset(excess.name) + excess.name.len() + 1));
        }

        let mut framing = Framing::default();
        let request = self.kind == Kind::Request;
        record_framing(&mut framing, &parsed, &self.buffer, request, self.lenient)?;
        let connect = request && line.method == "CONNECT";
        let upgrade = if request {
            connect || (framing.upgrade && framing.connection_upgrade)
        } else {
            framing.upgrade && framing.connection_upgrade && line.status == 101
        };
        let message = Message {
            framing,
            major: line.major,
            minor: line.minor,
            status: line.status,
            skip_body: false,
        };
        // Responses with these statuses have no body with any framing headers, and 101 upgrades
        // the connection.
        let bodiless = !request && matches!(line.status, 100 | 102 | 103 | 204 | 304);
        let mut rejected = None;
        let body = if bodiless {
            Body::Length(0)
        } else if framing.chunked {
            Body::Chunked(Chunk::Size(SizeLine::default()))
        } else if framing.transfer_encoding {
            if request && !self.lenient {
                // `llhttp` fails after it returns the head.
                rejected = Some(self.parse_error(Failure(
                    "HPE_INVALID_TRANSFER_ENCODING",
                    "Request has invalid `Transfer-Encoding`",
                    Some(head_end),
                )));
            }
            Body::UntilClose
        } else if let Some(length) = framing.content_length {
            Body::Length(length)
        } else if message.needs_eof(self.kind) {
            Body::UntilClose
        } else {
            Body::Length(0)
        };
        let headers: Vec<(String, String)> = parsed
            .iter()
            .map(|header| (latin1(header.name), latin1(&header.value)))
            .collect();
        let StartLine {
            method,
            url,
            status,
            reason,
            major,
            minor,
            ..
        } = line;
        let keep_alive = message.keeps_alive(self.kind);
        self.consume(head_end);
        self.headers_complete = true;
        self.message = message;
        self.state = if connect {
            State::Done
        } else if let Some(error) = rejected {
            State::Rejected(error)
        } else if !request && status == 101 {
            // A 101 response ends the connection's HTTP messages, as in `llhttp`.
            State::Upgraded
        } else {
            State::Body(body)
        };
        Ok(Some(Event::Head(Head {
            method,
            url,
            status,
            reason,
            major,
            minor,
            headers,
            upgrade,
            keep_alive,
        })))
    }

    /// Record that the buffered bytes are an incomplete head, which `continues` continue, or fail
    /// with `HPE_HEADER_OVERFLOW` if there are more than `max_header_size` of them.
    fn incomplete(&mut self, continues: Continue) -> Result<Option<Event>, Failure> {
        if self.buffer.len() > self.max_header_size {
            return Err(Failure(
                "HPE_HEADER_OVERFLOW",
                "Header overflow",
                Some(self.buffer.len()),
            ));
        }
        self.head.scanned = self.buffer.len();
        self.head.continues = continues;
        Ok(None)
    }

    /// Whether the header lines from `from`, the start of a line, end before the empty line that
    /// ends the head, without an error, as [`header_fields`] parses the header lines after
    /// the start line, which ends at `start`. The lines between `start` and `from` must be complete
    /// and valid.
    fn fields_incomplete(&self, from: usize, start: usize) -> bool {
        let fields = &self.buffer[from..];
        if self.lenient {
            return matches!(lenient_fields(fields, from, from > start), Ok(None));
        }
        // The slots cover the lines within the first `max_header_size` + 1 bytes after `start`,
        // as those of `header_fields` do.
        let max_header_size = self.max_header_size.saturating_sub(from - start);
        let Ok(mut slots) = header_slots(fields, max_header_size, from) else {
            return false;
        };
        line_break_error(fields, from).is_none()
            && matches!(
                httparse::parse_headers(fields, &mut slots),
                Ok(httparse::Status::Partial)
            )
    }

    fn length_body(&mut self) -> Option<Event> {
        let State::Body(Body::Length(remaining)) = &mut self.state else {
            return None;
        };
        if *remaining == 0 {
            return Some(self.complete(Vec::new(), false));
        }
        if self.buffer.is_empty() {
            return None;
        }
        let take = (*remaining).min(self.buffer.len() as u64) as usize;
        *remaining -= take as u64;
        Some(Event::Body(self.consume(take)))
    }

    fn chunked_body(&mut self) -> Result<Option<Event>, Failure> {
        loop {
            let State::Body(Body::Chunked(chunk)) = &mut self.state else {
                return Ok(None);
            };
            match chunk {
                Chunk::Size(line) => {
                    let mut line = *line;
                    let Some(end) = line.scan(&self.buffer, self.lenient)? else {
                        // The scan resumes after the bytes it parsed.
                        *chunk = Chunk::Size(line);
                        self.consume(self.buffer.len());
                        return Ok(None);
                    };
                    *chunk = if line.size == 0 {
                        Chunk::Trailers
                    } else {
                        Chunk::Data(line.size)
                    };
                    self.consume(end);
                }
                Chunk::Data(remaining) => {
                    if self.buffer.is_empty() {
                        return Ok(None);
                    }
                    let take = (*remaining).min(self.buffer.len() as u64) as usize;
                    *remaining -= take as u64;
                    if *remaining == 0 {
                        *chunk = Chunk::DataEnd;
                    }
                    return Ok(Some(Event::Body(self.consume(take))));
                }
                Chunk::DataEnd => {
                    let lenient = self.lenient;
                    let expected_lf =
                        |at| Failure("HPE_STRICT", "Expected LF after chunk data", Some(at));
                    // A lenient parser accepts a line break of LF or CR, or none.
                    let length = match (self.buffer.first(), self.buffer.get(1)) {
                        (None, _) | (Some(b'\r'), None) => return Ok(None),
                        (Some(b'\r'), Some(b'\n')) => 2,
                        (Some(b'\n'), _) if lenient => 1,
                        (Some(b'\n'), _) => {
                            return Err(Failure(
                                "HPE_CR_EXPECTED",
                                "Missing expected CR after chunk data",
                                Some(1),
                            ))
                        }
                        (Some(b'\r'), Some(_)) if lenient => 1,
                        (Some(b'\r'), Some(_)) => return Err(expected_lf(1)),
                        (Some(_), _) if lenient => 0,
                        (Some(_), _) => return Err(expected_lf(0)),
                    };
                    *chunk = Chunk::Size(SizeLine::default());
                    self.consume(length);
                }
                Chunk::Trailers => {
                    if self.buffer.starts_with(b"\r\n") {
                        self.consume(2);
                        return Ok(Some(self.complete(Vec::new(), false)));
                    }
                    let overflow = |at| Failure("HPE_HEADER_OVERFLOW", "Header overflow", Some(at));
                    let fields =
                        header_fields(&self.buffer, 0, self.max_header_size, self.lenient)?;
                    let Some((length, parsed)) = fields else {
                        if self.buffer.len() > self.max_header_size {
                            return Err(overflow(self.buffer.len()));
                        }
                        return Ok(None);
                    };
                    if length > self.max_header_size {
                        return Err(overflow(self.max_header_size));
                    }
                    if let Some(excess) = self.max_headers.and_then(|max| parsed.get(max)) {
                        let at = offset(&self.buffer, excess.name);
                        return Err(overflow(at + excess.name.len() + 1));
                    }
                    let request = self.kind == Kind::Request;
                    let mut framing = self.message.framing;
                    record_framing(&mut framing, &parsed, &self.buffer, request, self.lenient)?;
                    let trailers = parsed
                        .iter()
                        .map(|field| (latin1(field.name), latin1(&field.value)))
                        .collect();
                    self.message.framing = framing;
                    self.consume(length);
                    return Ok(Some(self.complete(trailers, false)));
                }
            }
        }
    }
}

/// What a chunk size line has before the bytes [`SizeLine::scan`] parses next.
#[derive(Clone, Copy, Default)]
struct SizeLine {
    state: LineState,
    /// The chunk size given by the digits so far.
    size: u64,
    /// The number of bytes of chunk extension names and values so far.
    extensions: usize,
}

/// The part of a chunk size line that the next byte is in.
#[derive(Clone, Copy, Default)]
enum LineState {
    /// The first digit of the size.
    #[default]
    Start,
    /// The size.
    Size,
    /// After the size.
    AfterSize,
    /// After a `;`.
    Extension,
    /// An extension name.
    Name,
    /// An extension value.
    Value,
    /// A quoted string in an extension value.
    Quoted,
    /// The escaped byte of a quoted pair.
    QuotedPair,
    /// After a quoted string.
    AfterQuoted,
    /// The line feed that ends the line.
    LineFeed,
}

impl SizeLine {
    /// Parse the bytes of `bytes`, which continue the chunk size line, as `llhttp` does with
    /// Node.js's limit on extension bytes: hexadecimal digits, then extensions, each `;` followed
    /// by a token name and an optional `=` with a token or a quoted string, then CRLF. A lenient
    /// parser also accepts spaces and tabs after the size, a line feed without a carriage return,
    /// and a carriage return without a line feed, after which the chunk data starts. Returns the
    /// position after the line, or `None` if `bytes` ends before it does.
    fn scan(&mut self, bytes: &[u8], lenient: bool) -> Result<Option<usize>, Failure> {
        use LineState::*;
        let strict = |reason, at| Failure("HPE_STRICT", reason, Some(at));
        let cr_expected = |reason, at| Failure("HPE_CR_EXPECTED", reason, Some(at));
        let invalid_size = |reason, at| Failure("HPE_INVALID_CHUNK_SIZE", reason, Some(at));
        let is_quoted_text =
            |byte: u8| matches!(byte, b'\t' | b' ' | 0x21 | 0x23..=0x5b | 0x5d..=0x7e | 0x80..);
        let hex = |byte: u8| char::from(byte).to_digit(16).map(u64::from);
        // The positions `llhttp` reports differ by state: some point at the byte, others after it.
        let mut index = 0;
        while let Some(&byte) = bytes.get(index) {
            match self.state {
                Start => match hex(byte) {
                    Some(digit) => {
                        self.size = digit;
                        self.state = Size;
                    }
                    None => return Err(invalid_size("Invalid character in chunk size", index)),
                },
                Size => match hex(byte) {
                    Some(digit) => {
                        self.size = self
                            .size
                            .checked_mul(16)
                            .and_then(|size| size.checked_add(digit))
                            .ok_or(invalid_size("Chunk size overflow", index + 1))?;
                    }
                    None => {
                        self.state = AfterSize;
                        continue;
                    }
                },
                AfterSize => match byte {
                    b' ' | b'\t' if lenient => {}
                    b' ' | b'\t' => {
                        return Err(invalid_size("Invalid character in chunk size", index + 1))
                    }
                    b'\r' => self.state = LineFeed,
                    b'\n' if lenient => self.state = LineFeed,
                    b'\n' => {
                        return Err(cr_expected(
                            "Missing expected CR after chunk size",
                            index + 1,
                        ))
                    }
                    b';' => self.state = Extension,
                    _ => return Err(invalid_size("Invalid character in chunk size", index)),
                },
                Extension => match byte {
                    b' ' | b'\r' => {
                        return Err(strict("Invalid character in chunk extensions", index + 1))
                    }
                    _ => {
                        self.state = Name;
                        continue;
                    }
                },
                Name if is_http_token_byte(byte) => self.extensions += 1,
                Name => {
                    self.end_extension(index + 1)?;
                    match byte {
                        b'=' => self.state = Value,
                        b';' => self.state = Extension,
                        b'\r' => self.state = LineFeed,
                        b'\n' if lenient => {
                            self.state = LineFeed;
                            continue;
                        }
                        b'\n' => {
                            return Err(cr_expected(
                                "Missing expected CR after chunk extension name",
                                index,
                            ))
                        }
                        _ => {
                            return Err(strict(
                                "Invalid character in chunk extensions name",
                                index + 1,
                            ))
                        }
                    }
                }
                Value if byte == b'"' => {
                    self.extensions += 1;
                    self.state = Quoted;
                }
                Value if is_http_token_byte(byte) => self.extensions += 1,
                Value => {
                    self.end_extension(index + 1)?;
                    match byte {
                        b';' => self.state = Extension,
                        b'\r' => self.state = LineFeed,
                        b'\n' if lenient => {
                            self.state = LineFeed;
                            continue;
                        }
                        b'\n' => {
                            return Err(cr_expected(
                                "Missing expected CR after chunk extension value",
                                index,
                            ))
                        }
                        _ => {
                            return Err(strict(
                                "Invalid character in chunk extensions value",
                                index + 1,
                            ))
                        }
                    }
                }
                Quoted => match byte {
                    b'"' => {
                        self.extensions += 1;
                        self.end_extension(index + 1)?;
                        self.state = AfterQuoted;
                    }
                    b'\\' => {
                        self.extensions += 1;
                        self.state = QuotedPair;
                    }
                    byte if is_quoted_text(byte) => self.extensions += 1,
                    _ => {
                        self.end_extension(index + 1)?;
                        return Err(strict(
                            "Invalid character in chunk extensions quoted value",
                            index + 1,
                        ));
                    }
                },
                QuotedPair => match byte {
                    b'\t' | b' ' | 0x21..=0x7e | 0x80.. => {
                        self.extensions += 1;
                        self.state = Quoted;
                    }
                    _ => {
                        self.end_extension(index + 1)?;
                        return Err(strict(
                            "Invalid quoted-pair in chunk extensions quoted value",
                            index + 1,
                        ));
                    }
                },
                AfterQuoted => match byte {
                    b';' => self.state = Extension,
                    b'\r' => self.state = LineFeed,
                    b'\n' if lenient => {
                        self.state = LineFeed;
                        continue;
                    }
                    b'\n' => {
                        return Err(cr_expected(
                            "Missing expected CR after chunk extension value",
                            index,
                        ))
                    }
                    _ => {
                        return Err(strict(
                            "Invalid character in chunk extensions quote value",
                            index,
                        ))
                    }
                },
                LineFeed => match byte {
                    b'\n' => return Ok(Some(index + 1)),
                    _ if lenient => return Ok(Some(index)),
                    _ => return Err(strict("Expected LF after chunk size", index)),
                },
            }
            index += 1;
        }
        // `llhttp` passes the part of an extension name or value that the bytes end in to
        // Node.js's callback, which checks the limit.
        if matches!(self.state, Name | Value | Quoted | QuotedPair) {
            self.end_extension(bytes.len())?;
        }
        Ok(None)
    }

    /// Fail with `HPE_CHUNK_EXTENSIONS_OVERFLOW` at the position `at` if the extension bytes so far
    /// exceed the limit. `llhttp` reports the error after the byte that ends a name or a value.
    fn end_extension(&self, at: usize) -> Result<(), Failure> {
        if self.extensions > MAX_CHUNK_EXTENSIONS {
            return Err(Failure(
                "HPE_CHUNK_EXTENSIONS_OVERFLOW",
                "Chunk extensions overflow",
                Some(at),
            ));
        }
        Ok(())
    }
}

/// The header fields that start at `start` in `buffer`, the parser's buffer, after a start line
/// or a last chunk, and the position after the empty line that ends them, or `None` if the buffer
/// ends before it. A strict parser parses the lines within the first `max_header_size` + 1 bytes,
/// as [`header_slots`] allocates them.
fn header_fields(
    buffer: &[u8],
    start: usize,
    max_header_size: usize,
    lenient: bool,
) -> Result<Option<(usize, Vec<Field<'_>>)>, Failure> {
    let fields = &buffer[start..];
    if lenient {
        return Ok(
            lenient_fields(fields, start, false)?.map(|(length, parsed)| (start + length, parsed))
        );
    }
    let mut slots = header_slots(fields, max_header_size, start)?;
    let line_break = line_break_error(fields, start);
    match httparse::parse_headers(fields, &mut slots) {
        Ok(httparse::Status::Complete((length, parsed))) => {
            if let Some(failure) = line_break {
                return Err(failure);
            }
            let parsed = parsed
                .iter()
                .map(|header| {
                    let name = header.name.as_bytes();
                    // `httparse` removes the spaces and tabs at the end of the value, which
                    // `raw` keeps.
                    let mut at = offset(buffer, name) + name.len() + 1;
                    while matches!(buffer[at], b' ' | b'\t') {
                        at += 1;
                    }
                    let length = memchr::memchr2(b'\r', b'\n', &buffer[at..])
                        .expect("a complete header line ends with a line break");
                    Field {
                        name,
                        value: std::borrow::Cow::Borrowed(header.value),
                        raw: &buffer[at..at + length],
                        folds: Vec::new(),
                        end: at + length + 2,
                    }
                })
                .collect();
            Ok(Some((start + length, parsed)))
        }
        Ok(httparse::Status::Partial) => match line_break {
            Some(failure) => Err(failure),
            None => Ok(None),
        },
        Err(httparse::Error::TooManyHeaders) => Err(Failure(
            "HPE_HEADER_OVERFLOW",
            "Header overflow",
            Some(max_header_size),
        )),
        Err(_) => Err(first_failure(header_error(fields, start), line_break)),
    }
}

/// The position in `buffer` of `part`, a slice of it.
fn offset(buffer: &[u8], part: &[u8]) -> usize {
    part.as_ptr() as usize - buffer.as_ptr() as usize
}

/// Whether `byte` is a space or a tab.
fn is_space(byte: &u8) -> bool {
    *byte == b' ' || *byte == b'\t'
}

/// Record the framing header fields among `fields`, slices of the parser's `buffer`, in `framing`,
/// as `llhttp` does for the lines of a head and of a trailer section of a request (`request`) or
/// a response, and fail where it does:
///
/// - `Content-Length`: digits. It fails if it is empty, follows another `Content-Length`, or, for
///   a strict parser, follows a `Transfer-Encoding`.
/// - `Transfer-Encoding`: comma-separated codings. The last one is `chunked` if it is `chunked`,
///   ignoring case, followed by nothing but spaces, on the field's first line. It fails if it is
///   empty or, for a strict parser, follows a `Content-Length`. In a strict parser's request, it
///   also fails if a coding follows `chunked`, in this field or in a later one.
/// - `Connection` and `Proxy-Connection`: comma-separated tokens, as [`connection_tokens`]
///   parses them.
/// - `Upgrade` with a value.
fn record_framing(
    framing: &mut Framing,
    fields: &[Field<'_>],
    buffer: &[u8],
    request: bool,
    lenient: bool,
) -> Result<(), Failure> {
    for field in fields {
        let name = field.name;
        let after_name = offset(buffer, name) + name.len() + 1;
        // The lines from the first one with a byte other than a space or a tab.
        let mut lines = field.lines().skip_while(|line| line.iter().all(is_space));
        if name.eq_ignore_ascii_case(b"content-length") {
            let invalid = |reason, at| Failure("HPE_INVALID_CONTENT_LENGTH", reason, Some(at));
            if framing.transfer_encoding && !lenient {
                return Err(invalid(
                    "Content-Length can't be present with Transfer-Encoding",
                    after_name,
                ));
            }
            let Some(value) = lines.next() else {
                return Err(invalid("Empty Content-Length", field.end));
            };
            let duplicate = |at| {
                Failure(
                    "HPE_UNEXPECTED_CONTENT_LENGTH",
                    "Duplicate Content-Length",
                    Some(at),
                )
            };
            if framing.content_length.is_some() {
                return Err(duplicate(offset(buffer, value)));
            }
            let start = value.iter().position(|byte| !is_space(byte)).unwrap_or(0);
            let end = value
                .iter()
                .rposition(|byte| !is_space(byte))
                .map_or(start, |index| index + 1);
            let at = offset(buffer, value) + start;
            let value = &value[start..end];
            if let Some(index) = value.iter().position(|byte| !byte.is_ascii_digit()) {
                return Err(invalid("Invalid character in Content-Length", at + index));
            }
            let length = latin1(value)
                .parse::<u64>()
                .map_err(|_| invalid("Content-Length overflow", at))?;
            // A folded line starts another `Content-Length` value.
            if let Some(line) = lines.next() {
                return Err(duplicate(offset(buffer, line)));
            }
            framing.content_length = Some(length);
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            let invalid = |reason, at| Failure("HPE_INVALID_TRANSFER_ENCODING", reason, Some(at));
            if framing.content_length.is_some() && !lenient {
                return Err(invalid(
                    "Transfer-Encoding can't be present with Content-Length",
                    after_name,
                ));
            }
            let Some(value) = lines.next() else {
                return Err(invalid("Empty Transfer-Encoding", field.end));
            };
            let start = value.iter().position(|byte| !is_space(byte)).unwrap_or(0);
            let at = offset(buffer, value) + start;
            let forbid_after_chunked = request && !lenient;
            let invalid_value = |at| invalid("Invalid `Transfer-Encoding` header value", at);
            if framing.chunked && forbid_after_chunked {
                return Err(invalid_value(at + 1));
            }
            framing.transfer_encoding = true;
            framing.chunked = ends_with_chunked(&value[start..], forbid_after_chunked)
                .map_err(|index| invalid_value(at + index + 1))?
                // A folded line ends the codings.
                && lines.next().is_none();
        } else if name.eq_ignore_ascii_case(b"connection")
            || name.eq_ignore_ascii_case(b"proxy-connection")
        {
            connection_tokens(framing, field.lines());
        } else if name.eq_ignore_ascii_case(b"upgrade") && lines.next().is_some() {
            framing.upgrade = true;
        }
    }
    Ok(())
}

/// Whether the last coding of the `Transfer-Encoding` value `value`, which starts after the
/// spaces and tabs before it, is `chunked`. Fails with the position of the comma after a
/// `chunked` coding if `forbid_after_chunked`.
fn ends_with_chunked(value: &[u8], forbid_after_chunked: bool) -> Result<bool, usize> {
    /// The part of a coding that a byte is in, as `llhttp` parses it.
    #[derive(Clone, Copy)]
    enum Coding {
        /// The coding, with this many bytes of `chunked` matched.
        Chunked(usize),
        /// After `chunked`.
        AfterChunked,
        /// Another coding.
        Other,
        /// The spaces and tabs after a comma.
        Space,
        /// The rest of the value, after a byte that isn't a token byte, a space, a tab or a comma.
        Rest,
    }
    /// The part of a coding after `byte`, in the part `coding`.
    fn step(coding: Coding, byte: u8) -> Coding {
        match coding {
            Coding::Chunked(matched) if byte.to_ascii_lowercase() == b"chunked"[matched] => {
                if matched + 1 == b"chunked".len() {
                    Coding::AfterChunked
                } else {
                    Coding::Chunked(matched + 1)
                }
            }
            Coding::Chunked(_) => step(Coding::Other, byte),
            Coding::AfterChunked if byte == b' ' => Coding::AfterChunked,
            Coding::AfterChunked if byte == b',' => Coding::Space,
            Coding::AfterChunked => step(Coding::Other, byte),
            Coding::Other if byte == b',' => Coding::Space,
            Coding::Other if is_connection_token_byte(byte) => Coding::Other,
            Coding::Other | Coding::Rest => Coding::Rest,
            Coding::Space if is_space(&byte) => Coding::Space,
            Coding::Space => step(Coding::Chunked(0), byte),
        }
    }
    let mut coding = Coding::Chunked(0);
    for (index, &byte) in value.iter().enumerate() {
        if forbid_after_chunked && byte == b',' && matches!(coding, Coding::AfterChunked) {
            return Err(index);
        }
        coding = step(coding, byte);
    }
    Ok(matches!(coding, Coding::AfterChunked))
}

/// Whether `byte` is a byte `llhttp` accepts in a `Connection` token or a transfer coding: a space,
/// a tab, a visible ASCII character other than a comma, or a byte from 0x80 on.
fn is_connection_token_byte(byte: u8) -> bool {
    matches!(byte, b'\t' | b' ' | 0x21..=0x2b | 0x2d..=0x7e | 0x80..)
}

/// Record the tokens of the `Connection` value with the lines `lines` in `framing`, as `llhttp`
/// parses them: comma-separated tokens, of which `close`, `keep-alive` and `upgrade` are
/// recognized, ignoring case, with spaces and tabs around them. A byte other than a token byte, a
/// space or a tab ends the tokens of a lenient parser's line. A folded line continues the tokens
/// if the line before it ends outside a recognized token, and no recognized token followed by
/// other bytes came after the last comma that ended a recognized token.
fn connection_tokens<'a>(framing: &mut Framing, lines: impl Iterator<Item = &'a [u8]>) {
    /// The recognized token a byte is in or after, or none.
    #[derive(Clone, Copy, PartialEq)]
    enum Token {
        None,
        Close,
        KeepAlive,
        Upgrade,
        /// A recognized token followed by other bytes, after which a folded line doesn't continue
        /// the tokens.
        Other,
    }
    /// The part of a token that a byte is in, as `llhttp` parses it.
    #[derive(Clone, Copy)]
    enum Part {
        /// The start of a token, after optional spaces and tabs.
        Start,
        /// A recognized token, with this many of its bytes matched.
        Word(&'static [u8], Token, usize),
        /// The spaces and tabs after a recognized token.
        After,
        /// The rest of a token that isn't recognized.
        Rest,
        /// The rest of the line, after a byte that isn't a token byte, a space, a tab or a comma.
        Skipped,
    }
    let record = |framing: &mut Framing, token: Token| match token {
        Token::Close => framing.connection_close = true,
        Token::KeepAlive => framing.connection_keep_alive = true,
        Token::Upgrade => framing.connection_upgrade = true,
        Token::None | Token::Other => {}
    };
    let mut token = Token::None;
    for (index, line) in lines.enumerate() {
        // A folded line continues the tokens only where no recognized token ended the line before.
        if index > 0 && token != Token::None {
            continue;
        }
        let mut part = Part::Start;
        for &byte in line {
            let lower = byte.to_ascii_lowercase();
            // Each byte is parsed in one or, after a mismatch, two parts.
            loop {
                part = match part {
                    Part::Start if is_space(&byte) => Part::Start,
                    Part::Start => match lower {
                        b'c' => Part::Word(b"close", Token::Close, 1),
                        b'k' => Part::Word(b"keep-alive", Token::KeepAlive, 1),
                        b'u' => Part::Word(b"upgrade", Token::Upgrade, 1),
                        _ => {
                            part = Part::Rest;
                            continue;
                        }
                    },
                    Part::Word(word, recognized, matched) if word[matched] == lower => {
                        if matched + 1 == word.len() {
                            token = recognized;
                            Part::After
                        } else {
                            Part::Word(word, recognized, matched + 1)
                        }
                    }
                    Part::Word(..) => {
                        part = Part::Rest;
                        continue;
                    }
                    Part::After if byte == b',' => {
                        record(framing, token);
                        token = Token::None;
                        Part::Start
                    }
                    Part::After if is_space(&byte) => Part::After,
                    Part::After => {
                        token = Token::Other;
                        part = Part::Rest;
                        continue;
                    }
                    Part::Rest if byte == b',' => Part::Start,
                    Part::Rest if is_connection_token_byte(byte) => Part::Rest,
                    Part::Rest | Part::Skipped => Part::Skipped,
                };
                break;
            }
        }
    }
    record(framing, token);
}

/// The position of the line break that ends the value of a lenient parser's header line at
/// `from` in `bytes`, and the position after it, or `None` if `bytes` ends before the line does.
/// A line ends at CRLF or LF. A CR followed by another byte ends it if `empty`, the field's value
/// has no byte other than a space or a tab before `from`, and the line none before the CR, and
/// fails with `HPE_LF_EXPECTED` at the position, counted from `base`, after the CR otherwise.
fn lenient_line_end(
    bytes: &[u8],
    from: usize,
    base: usize,
    empty: bool,
) -> Result<Option<(usize, usize)>, Failure> {
    let Some(index) = memchr::memchr2(b'\r', b'\n', &bytes[from..]).map(|index| from + index)
    else {
        return Ok(None);
    };
    if bytes[index] == b'\n' {
        return Ok(Some((index, index + 1)));
    }
    match bytes.get(index + 1) {
        None => Ok(None),
        Some(b'\n') => Ok(Some((index, index + 2))),
        Some(_) if empty && bytes[from..index].iter().all(is_space) => Ok(Some((index, index + 1))),
        Some(_) => Err(lf_expected(base + index)),
    }
}

/// The slots for `httparse` to parse the header lines at the start of `bytes` into: one for each
/// line within the first `max_header_size` + 1 bytes, since longer header lines fail. Fails with
/// `HPE_HEADER_OVERFLOW` at the position `at` if the slots can't be allocated.
fn header_slots<'h>(
    bytes: &[u8],
    max_header_size: usize,
    at: usize,
) -> Result<Vec<httparse::Header<'h>>, Failure> {
    let scanned = &bytes[..bytes.len().min(max_header_size.saturating_add(1))];
    let lines = memchr::memchr_iter(b'\n', scanned).count() + 1;
    let mut slots = Vec::new();
    if slots.try_reserve_exact(lines).is_err() {
        return Err(Failure("HPE_HEADER_OVERFLOW", "Header overflow", Some(at)));
    }
    slots.resize(lines, httparse::EMPTY_HEADER);
    Ok(slots)
}

/// The `llhttp` error in strict mode for the first malformed line break in the header lines
/// `bytes` before the empty line that ends them, at its position counted from `base`: a carriage
/// return without a line feed, a line feed without a carriage return that ends a header line, and
/// a line feed without a carriage return in place of the empty line.
fn line_break_error(bytes: &[u8], base: usize) -> Option<Failure> {
    let mut line_start = 0;
    let mut breaks = memchr::memchr2_iter(b'\r', b'\n', bytes);
    while let Some(index) = breaks.next() {
        if bytes[index] == b'\n' {
            return Some(if index == line_start {
                Failure(
                    "HPE_INVALID_HEADER_TOKEN",
                    "Invalid header field char",
                    Some(base + index + 1),
                )
            } else {
                Failure(
                    "HPE_CR_EXPECTED",
                    "Missing expected CR after header value",
                    Some(base + index),
                )
            });
        }
        match bytes.get(index + 1) {
            None => return None,
            Some(b'\n') if index == line_start => return None,
            Some(b'\n') => {
                breaks.next();
                line_start = index + 2;
            }
            Some(_) => return Some(lf_expected(base + index)),
        }
    }
    None
}

/// `error`, or `line_break` if it comes before `error`.
fn first_failure(error: Failure, line_break: Option<Failure>) -> Failure {
    match line_break {
        Some(line_break) if line_break.2 < error.2 => line_break,
        _ => error,
    }
}

/// `HPE_LF_EXPECTED` for the carriage return at `index` of the buffer.
fn lf_expected(index: usize) -> Failure {
    Failure(
        "HPE_LF_EXPECTED",
        "Missing expected LF after header value",
        Some(index + 1),
    )
}

/// The methods `llhttp` parses besides Node.js's: those of RTSP, and `PRI`. A request with one of
/// them is invalid, but `llhttp` reports the error at the first byte that matches no method.
const OTHER_METHODS: [&str; 12] = [
    "DESCRIBE",
    "ANNOUNCE",
    "SETUP",
    "PLAY",
    "PAUSE",
    "TEARDOWN",
    "GET_PARAMETER",
    "SET_PARAMETER",
    "REDIRECT",
    "RECORD",
    "FLUSH",
    "PRI",
];

/// A parsed request line or status line.
struct StartLine {
    /// The method of a request line, and empty for a status line.
    method: String,
    /// The request target of a request line, and empty for a status line.
    url: String,
    /// The status code of a status line, and 0 for a request line.
    status: u16,
    /// The reason phrase of a status line, and empty for a request line.
    reason: String,
    major: u8,
    minor: u8,
    /// The position after the line's line break.
    end: usize,
}

/// A header field of a head or a trailer section, with slices of the parser's buffer.
struct Field<'b> {
    name: &'b [u8],
    /// The value without the spaces and tabs around it, with each folded line joined by a space.
    value: std::borrow::Cow<'b, [u8]>,
    /// The bytes of the value on the field's first line, from the first byte other than a space
    /// or a tab to the line break.
    raw: &'b [u8],
    /// The lines that obsolete line folding continues the value with, from the space or tab that
    /// starts them to their line breaks.
    folds: Vec<&'b [u8]>,
    /// The position after the field's last line break.
    end: usize,
}

impl Field<'_> {
    /// The parts of the value as `llhttp` parses them: the first line's, then the folded lines'.
    fn lines(&self) -> impl Iterator<Item = &[u8]> {
        std::iter::once(self.raw).chain(self.folds.iter().copied())
    }
}

/// The request line at the start of `bytes`, or `None` if `bytes` ends before it does, as
/// `llhttp` parses it in its strict mode: a method of `METHODS`, a request target, and HTTP/0.9,
/// 1.0, 1.1 or 2.0, separated by spaces and ended by CRLF. The target starts with `/` or `*`, or
/// is an absolute URL with a scheme of letters followed by `://` and an authority. The target of
/// `CONNECT` starts with an authority. The rest of a target is visible ASCII characters. A
/// `lenient` request line has any version of two digits, and a CR or LF alone can end it.
fn request_line(bytes: &[u8], lenient: bool) -> Result<Progress<StartLine>, Failure> {
    let method_end = bytes.iter().position(|&byte| byte == b' ');
    let token = &bytes[..method_end.unwrap_or(bytes.len())];
    let matched = (0..=token.len())
        .rev()
        .find(|&length| {
            super::METHODS
                .iter()
                .chain(OTHER_METHODS.iter())
                .any(|method| method.as_bytes().starts_with(&token[..length]))
        })
        .unwrap_or(0);
    let Some(method_end) = method_end else {
        if matched < token.len() {
            return Err(invalid_method(matched));
        }
        return Ok(Progress::Partial(Continue::Nothing));
    };
    let method = latin1(token);
    if !super::METHODS.contains(&method.as_str()) {
        return Err(invalid_method(matched));
    }
    let mut url_start = method_end + 1;
    while bytes.get(url_start) == Some(&b' ') {
        url_start += 1;
    }
    let path_start = match url_authority(bytes, url_start, method == "CONNECT")? {
        Progress::Done(path_start) => path_start,
        Progress::Partial(continues) => return Ok(Progress::Partial(continues)),
    };
    let mut section = "Invalid char in url path";
    let mut url_end = None;
    for (index, &byte) in bytes.iter().enumerate().skip(path_start) {
        match byte {
            b' ' => {
                url_end = Some(index);
                break;
            }
            b'?' if section == "Invalid char in url path" => section = "Invalid char in url query",
            b'#' => section = "Invalid char in url fragment",
            0x21..=0x7e => {}
            b'\r' | b'\n' => {
                return Err(Failure(
                    "HPE_INVALID_CONSTANT",
                    "Expected HTTP/, RTSP/ or ICE/",
                    Some(index),
                ))
            }
            _ => return Err(Failure("HPE_INVALID_URL", section, Some(index))),
        }
    }
    let Some(url_end) = url_end else {
        return Ok(Progress::Partial(Continue::Target));
    };
    let url = latin1(&bytes[url_start..url_end]);
    let mut protocol = url_end + 1;
    while bytes.get(protocol) == Some(&b' ') {
        protocol += 1;
    }
    if let Some(b'\t' | b'\x0c') = bytes.get(protocol) {
        return Err(Failure(
            "HPE_INVALID_URL",
            "Invalid characters in url",
            Some(protocol + 1),
        ));
    }
    for (offset, &expected) in b"HTTP/".iter().enumerate() {
        match bytes.get(protocol + offset) {
            None => return Ok(Progress::Partial(Continue::Nothing)),
            Some(&byte) if byte == expected => {}
            Some(_) => {
                return Err(Failure(
                    "HPE_INVALID_CONSTANT",
                    "Expected HTTP/, RTSP/ or ICE/",
                    Some(protocol + offset),
                ))
            }
        }
    }
    let version = protocol + 5;
    let byte_at = |index: usize| bytes.get(index).copied();
    let Some((major, minor)) = http_version(bytes, version, lenient)? else {
        return Ok(Progress::Partial(Continue::Nothing));
    };
    // `llhttp` reports a line feed without a carriage return at the position after it, and any
    // other byte at its own position.
    match byte_at(version + 3) {
        None => return Ok(Progress::Partial(Continue::Nothing)),
        Some(b'\r') => {}
        Some(b'\n') if lenient => {}
        Some(byte) => {
            return Err(Failure(
                "HPE_INVALID_VERSION",
                "Expected CRLF after version",
                Some(version + 3 + usize::from(byte == b'\n')),
            ))
        }
    }
    // `llhttp` also skips a line feed after a line feed that ends the line.
    let end = match byte_at(version + 4) {
        None => return Ok(Progress::Partial(Continue::Nothing)),
        Some(b'\n') => version + 5,
        Some(_) if lenient => version + 4,
        Some(_) => {
            return Err(Failure(
                "HPE_STRICT",
                "Expected CRLF after version",
                Some(version + 4),
            ))
        }
    };
    Ok(Progress::Done(StartLine {
        method,
        url,
        status: 0,
        reason: String::new(),
        major,
        minor,
        end,
    }))
}

/// The position in `bytes` after the scheme and authority of the request target at `start`, as
/// `llhttp` checks them in its strict mode, or `None` if `bytes` ends before it. A target that
/// starts with `/` or `*` has neither, and a `CONNECT` target (`connect`) starts with the
/// authority. The authority ends at `/`, `?`, a space or a line break.
fn url_authority(bytes: &[u8], start: usize, connect: bool) -> Result<Progress<usize>, Failure> {
    let invalid_url = |reason, at| Failure("HPE_INVALID_URL", reason, Some(at));
    // `llhttp` reports a tab, a form feed, or a space that ends the target early at the position
    // after it.
    let invalid_characters = |at: usize| invalid_url("Invalid characters in url", at + 1);
    let mut index = start;
    if !connect {
        match bytes.get(index) {
            None => return Ok(Progress::Partial(Continue::Nothing)),
            Some(b'/' | b'*') => return Ok(Progress::Done(index)),
            Some(b'\t' | b'\x0c') => return Err(invalid_characters(index)),
            Some(byte) if !byte.is_ascii_alphabetic() => {
                return Err(invalid_url("Unexpected start char in url", index))
            }
            Some(_) => {}
        }
        while bytes.get(index).is_some_and(u8::is_ascii_alphabetic) {
            index += 1;
        }
        for (position, expected) in b"://".iter().copied().enumerate() {
            match bytes.get(index) {
                None if position == 0 => return Ok(Progress::Partial(Continue::Letters)),
                None => return Ok(Progress::Partial(Continue::Nothing)),
                Some(&byte) if byte == expected => index += 1,
                Some(b' ' | b'\t' | b'\x0c') if position < 2 => {
                    return Err(invalid_characters(index))
                }
                Some(_) => return Err(invalid_url("Unexpected char in url schema", index)),
            }
        }
    }
    loop {
        match bytes.get(index) {
            None => return Ok(Progress::Partial(Continue::Authority)),
            Some(b'/' | b'?' | b' ' | b'\r' | b'\n') => return Ok(Progress::Done(index)),
            Some(&byte) if is_authority_byte(byte) => index += 1,
            Some(b'\t' | b'\x0c') => return Err(invalid_characters(index)),
            Some(_) => return Err(invalid_url("Unexpected char in url server", index)),
        }
    }
}

/// The HTTP version at `at` in `bytes`, after `HTTP/`, or `None` if `bytes` ends before it does:
/// a digit, a dot and a digit, of 0.9, 1.0, 1.1 or 2.0 unless `lenient`.
fn http_version(bytes: &[u8], at: usize, lenient: bool) -> Result<Option<(u8, u8)>, Failure> {
    let reasons = [
        "Invalid major version",
        "Expected dot",
        "Invalid minor version",
    ];
    for (offset, reason) in reasons.into_iter().enumerate() {
        match bytes.get(at + offset).copied() {
            None => return Ok(None),
            Some(byte)
                if (offset == 1) == (byte == b'.') && (offset == 1 || byte.is_ascii_digit()) => {}
            Some(_) => return Err(Failure("HPE_INVALID_VERSION", reason, Some(at + offset))),
        }
    }
    let major = bytes[at] - b'0';
    let minor = bytes[at + 2] - b'0';
    if !lenient && !matches!((major, minor), (0, 9) | (1, 0) | (1, 1) | (2, 0)) {
        return Err(Failure(
            "HPE_INVALID_VERSION",
            "Invalid HTTP version",
            Some(at + 3),
        ));
    }
    Ok(Some((major, minor)))
}

/// The status line at the start of `bytes`, or `None` if `bytes` ends before it does, as `llhttp`
/// parses it in its strict mode: `HTTP/` with a version of 0.9, 1.0, 1.1 or 2.0, a space, a
/// status code of three digits, and a reason phrase after a space, which can be empty or left
/// out, ended by CRLF. A `lenient` status line has any version of two digits, and a CR or LF alone
/// can end it.
fn status_line(bytes: &[u8], lenient: bool) -> Result<Progress<StartLine>, Failure> {
    for (offset, &expected) in b"HTTP/".iter().enumerate() {
        match bytes.get(offset) {
            None => return Ok(Progress::Partial(Continue::Nothing)),
            Some(&byte) if byte == expected => {}
            Some(_) => {
                return Err(Failure(
                    "HPE_INVALID_CONSTANT",
                    "Expected HTTP/, RTSP/ or ICE/",
                    Some(offset),
                ))
            }
        }
    }
    let Some((major, minor)) = http_version(bytes, 5, lenient)? else {
        return Ok(Progress::Partial(Continue::Nothing));
    };
    match bytes.get(8) {
        None => return Ok(Progress::Partial(Continue::Nothing)),
        Some(b' ') => {}
        Some(_) => {
            return Err(Failure(
                "HPE_INVALID_VERSION",
                "Expected space after version",
                Some(8),
            ))
        }
    }
    let mut status = 0;
    for index in 9..12 {
        match bytes.get(index) {
            None => return Ok(Progress::Partial(Continue::Nothing)),
            Some(&byte) if byte.is_ascii_digit() => status = status * 10 + u16::from(byte - b'0'),
            Some(_) => {
                return Err(Failure(
                    "HPE_INVALID_STATUS",
                    "Invalid status code",
                    Some(index),
                ))
            }
        }
    }
    let reason_start = match bytes.get(12) {
        None => return Ok(Progress::Partial(Continue::Nothing)),
        Some(b' ') => 13,
        Some(b'\r') => 12,
        Some(b'\n') if lenient => 12,
        Some(&byte) => {
            // The reported position includes a line feed, as `llhttp`'s does.
            return Err(Failure(
                "HPE_INVALID_STATUS",
                "Invalid response status",
                Some(12 + usize::from(byte == b'\n')),
            ));
        }
    };
    let Some(index) = memchr::memchr2(b'\r', b'\n', &bytes[reason_start.min(bytes.len())..]) else {
        return Ok(Progress::Partial(Continue::Reason));
    };
    let line_break = reason_start + index;
    let end = match (bytes[line_break], bytes.get(line_break + 1)) {
        (b'\n', _) if lenient => line_break + 1,
        (b'\n', _) => {
            return Err(Failure(
                "HPE_CR_EXPECTED",
                "Missing expected CR after response line",
                Some(line_break + 1),
            ))
        }
        (_, None) => return Ok(Progress::Partial(Continue::Nothing)),
        (_, Some(b'\n')) => line_break + 2,
        (_, Some(_)) if lenient => line_break + 1,
        (_, Some(_)) => {
            return Err(Failure(
                "HPE_STRICT",
                "Expected LF after CR",
                Some(line_break + 1),
            ))
        }
    };
    Ok(Progress::Done(StartLine {
        method: String::new(),
        url: String::new(),
        status,
        reason: latin1(&bytes[reason_start..line_break]),
        major,
        minor,
        end,
    }))
}

/// The header fields at the start of `bytes`, up to the empty line that ends them, as `llhttp`
/// parses them with its lenient flags: names of token characters, values of any bytes but CR and
/// LF without the spaces and tabs around them, and lines ended as [`lenient_line_end`] ends them.
/// A line that starts with a space or a tab continues the value of the field before it, after a
/// space. The empty line is CRLF, LF, or a CR followed by another byte. `base` is the position of
/// `bytes` in the parser's buffer, and `folded` is whether a field precedes `bytes`, which a line
/// at its start that starts with a space or a tab continues. Returns the length of the fields with
/// the empty line, or `None` if `bytes` ends before the empty line.
fn lenient_fields(
    bytes: &[u8],
    base: usize,
    folded: bool,
) -> Result<Option<(usize, Vec<Field<'_>>)>, Failure> {
    let mut fields: Vec<Field<'_>> = Vec::new();
    let mut position = 0;
    loop {
        match bytes.get(position) {
            None => return Ok(None),
            Some(b'\n') => return Ok(Some((position + 1, fields))),
            Some(b'\r') => {
                return Ok(match bytes.get(position + 1) {
                    None => None,
                    Some(b'\n') => Some((position + 2, fields)),
                    Some(_) => Some((position + 1, fields)),
                })
            }
            Some(byte) if is_space(byte) && (folded || !fields.is_empty()) => {
                // The value of a field before `bytes` is taken to have bytes besides spaces and
                // tabs.
                let empty = fields
                    .last()
                    .is_some_and(|field| field.lines().all(|line| line.iter().all(is_space)));
                let Some((end, next)) = lenient_line_end(bytes, position, base, empty)? else {
                    return Ok(None);
                };
                if let Some(field) = fields.last_mut() {
                    let line = &bytes[position..end];
                    let start = line
                        .iter()
                        .position(|byte| !is_space(byte))
                        .unwrap_or(line.len());
                    let trimmed = line
                        .iter()
                        .rposition(|byte| !is_space(byte))
                        .map_or(start, |end| end + 1);
                    let value = field.value.to_mut();
                    value.push(b' ');
                    value.extend_from_slice(&line[start..trimmed]);
                    field.folds.push(line);
                    field.end = base + next;
                }
                position = next;
                continue;
            }
            Some(_) => {}
        }
        let name_end = bytes[position..]
            .iter()
            .position(|&byte| !is_http_token_byte(byte))
            .map_or(bytes.len(), |index| position + index);
        if name_end == bytes.len() {
            return Ok(None);
        }
        if name_end == position || bytes[name_end] != b':' {
            return Err(Failure(
                "HPE_INVALID_HEADER_TOKEN",
                "Invalid header token",
                Some(base + name_end),
            ));
        }
        let mut start = name_end + 1;
        while bytes.get(start).is_some_and(is_space) {
            start += 1;
        }
        let Some((end, next)) = lenient_line_end(bytes, start, base, true)? else {
            return Ok(None);
        };
        let raw = &bytes[start..end];
        let trimmed = raw
            .iter()
            .rposition(|byte| !is_space(byte))
            .map_or(0, |end| end + 1);
        fields.push(Field {
            name: &bytes[position..name_end],
            value: std::borrow::Cow::Borrowed(&raw[..trimmed]),
            raw,
            folds: Vec::new(),
            end: base + next,
        });
        position = next;
    }
}

/// `HPE_INVALID_METHOD` at the position `at`.
fn invalid_method(at: usize) -> Failure {
    Failure("HPE_INVALID_METHOD", "Invalid method encountered", Some(at))
}

/// Whether `byte` is a character of the authority of a request target, besides the `/`, `?`,
/// space or line break that ends it.
fn is_authority_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-_.!~*'()%;:&=+$,@[]".contains(&byte)
}

/// The `llhttp` error for the header lines `bytes`, which `httparse` rejected, at the position of
/// the byte it rejects, counted from `base`: a name with a byte other than a token character, a
/// value with a control character other than a tab, a carriage return without a line feed, or a
/// line feed without a carriage return.
fn header_error(bytes: &[u8], base: usize) -> Failure {
    let mut position = 0;
    while position < bytes.len() && !bytes[position..].starts_with(b"\r\n") {
        let name_end = bytes[position..]
            .iter()
            .position(|&byte| !is_http_token_byte(byte))
            .map_or(bytes.len(), |index| position + index);
        if name_end == position || bytes.get(name_end) != Some(&b':') {
            return Failure(
                "HPE_INVALID_HEADER_TOKEN",
                "Invalid header token",
                Some(base + name_end),
            );
        }
        let mut index = name_end + 1;
        while let Some(&byte) = bytes.get(index) {
            match byte {
                b'\r' if bytes.get(index + 1) == Some(&b'\n') => break,
                b'\r' => return lf_expected(base + index),
                b'\n' => {
                    return Failure(
                        "HPE_CR_EXPECTED",
                        "Missing expected CR after header value",
                        Some(base + index),
                    )
                }
                b'\t' => {}
                0x00..=0x1f | 0x7f => {
                    return Failure(
                        "HPE_INVALID_HEADER_TOKEN",
                        "Invalid header value char",
                        Some(base + index),
                    )
                }
                _ => {}
            }
            index += 1;
        }
        position = index + 2;
    }
    Failure(
        "HPE_INVALID_HEADER_TOKEN",
        "Invalid header token",
        Some(base),
    )
}

// Run by `tests/http_parser.rs`, which compiles this file as one of its modules.
#[cfg(test)]
mod tests {
    use super::*;

    /// The events `parser` returns for the bytes fed so far, up to the first error.
    fn drain(parser: &mut Parser) -> Result<Vec<Event>, ParseError> {
        let mut events = Vec::new();
        while let Some(event) = parser.next()? {
            events.push(event);
        }
        Ok(events)
    }

    /// The events `parser` returns for the bytes fed so far. Panics on a parse error.
    fn events(parser: &mut Parser) -> Vec<Event> {
        drain(parser).unwrap_or_else(|error| panic!("{error:?}"))
    }

    /// The events and the error, with its position counted from the first byte, that a parser of
    /// `kind` returns for `bytes` fed in chunks of `size` bytes, as text. Consecutive body events
    /// are one entry. Unless `incremental`, the parser forgets what it found in an incomplete head
    /// before each event, so that it parses the head again from its start.
    fn parse_in_chunks(
        kind: Kind,
        lenient: bool,
        bytes: &[u8],
        size: usize,
        incremental: bool,
    ) -> Vec<String> {
        let mut parser = Parser::new(kind, 256, Some(8), lenient);
        let mut received = Vec::new();
        let mut fed = 0;
        for chunk in bytes.chunks(size) {
            parser.feed(chunk).unwrap();
            loop {
                if !incremental {
                    parser.head = HeadProgress::default();
                }
                match parser.next() {
                    Ok(None) => break,
                    Ok(Some(Event::Head(head))) => received.push(format!(
                        "head {} {} {} {:?} {}.{} {:?} {} {}",
                        head.method,
                        head.url,
                        head.status,
                        head.reason,
                        head.major,
                        head.minor,
                        head.headers,
                        head.upgrade,
                        head.keep_alive
                    )),
                    Ok(Some(Event::Body(body))) => match received.last_mut() {
                        Some(last) if last.starts_with("body ") => {
                            last.push_str(&String::from_utf8_lossy(&body));
                        }
                        _ => received.push(format!("body {}", String::from_utf8_lossy(&body))),
                    },
                    Ok(Some(Event::Complete(trailers))) => {
                        received.push(format!("complete {trailers:?}"))
                    }
                    Err(error)
                        if error.bytes_parsed == 0
                            && received
                                .last()
                                .is_some_and(|last| last.starts_with("error")) =>
                    {
                        break
                    }
                    Err(error) => {
                        received.push(format!(
                            "error {} {} {}",
                            error.code,
                            error.reason,
                            fed + error.bytes_parsed
                        ));
                        break;
                    }
                }
            }
            fed += chunk.len();
            if received
                .last()
                .is_some_and(|last| last.starts_with("error"))
            {
                break;
            }
        }
        received
    }

    /// A head fed in chunks gives the events and errors it gives when it is parsed again from its
    /// start with each chunk, for valid and invalid request and status lines, header names and
    /// values, line breaks, line folding, and heads beyond the size and header line limits.
    #[test]
    fn heads_parse_the_same_in_chunks_of_any_size() {
        let requests: [&[u8]; 21] = [
            b"GET /a/b?c=d#e HTTP/1.1\r\nHost: a\r\nX-Y: z \t w\r\n\r\n",
            b"POST http://user@host:80/p HTTP/1.0\r\nContent-Length: 3\r\n\r\nabc",
            b"CONNECT host:443 HTTP/1.1\r\nHost: host\r\n\r\n",
            b"GET /\x01 HTTP/1.1\r\n\r\n",
            b"GXT / HTTP/1.1\r\n\r\n",
            b"GET ht!p://a/ HTTP/1.1\r\n\r\n",
            b"GET http://a\x7f/ HTTP/1.1\r\n\r\n",
            b"GET / HTTP/1.1\r\nBad Name: x\r\n\r\n",
            b"GET / HTTP/1.1\r\nName: a\x01b\r\n\r\n",
            b"GET / HTTP/1.1\r\nName: a\rb\r\n\r\n",
            b"GET / HTTP/1.1\r\nName: a\nB: c\r\n\r\n",
            b"GET / HTTP/1.1\r\nA: b\r\n folded\r\n\r\n",
            b"GET / HTTP/1.1\r\nA: b\r\nC: d\r\nE: f\r\nG: h\r\nI: j\r\nK: l\r\nM: n\r\nO: p\r\nQ: r\r\n\r\n",
            b"GET /aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa HTTP/1.1\r\n\r\n",
            b"GET / HTTP/1.1\r\nLong: bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\r\n\r\n",
            b"\r\nGET / HTTP/1.1\r\nA: b\r\n\r\nGET /2 HTTP/1.1\r\nC:d\r\n\r\n",
            b"GET / HTTP/1.1\r\nX: a\rTransfer-Encoding: chunked\r\n\r\n",
            b"GET / HTTP/1.1\r\nX:\rY: b\r\nZ:\r c\r\n\r\n",
            b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\rab",
            b"GET / HTTP/1.1\r\nX: \rKK[",
            b"GET / HTTP/1.1\r\nX:\rzz\xdd",
        ];
        let responses: [&[u8]; 5] = [
            b"HTTP/1.1 200 OK fine\r\nContent-Length: 2\r\n\r\nok",
            b"HTTP/1.1 404 Not\x01Found\r\nContent-Length: 0\r\n\r\n",
            b"HTTP/1.1 200 OK\nA: b\r\n\r\n",
            b"HTTP/1.1 2x0 OK\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nX: \rKK[",
        ];
        let cases = requests
            .iter()
            .map(|bytes| (Kind::Request, *bytes))
            .chain(responses.iter().map(|bytes| (Kind::Response, *bytes)));
        for (kind, bytes) in cases {
            for lenient in [false, true] {
                for size in [1, 2, 3, 7, bytes.len()] {
                    let chunked = parse_in_chunks(kind, lenient, bytes, size, true);
                    let reparsed = parse_in_chunks(kind, lenient, bytes, size, false);
                    assert_eq!(
                        chunked,
                        reparsed,
                        "{:?} in chunks of {size}, lenient: {lenient}",
                        String::from_utf8_lossy(bytes)
                    );
                }
            }
        }
    }

    /// Bytes that continue an incomplete head are parsed without parsing the head again: only the
    /// bytes that start or end a part of the head are parsed with the line before them.
    #[test]
    fn heads_fed_byte_by_byte_are_parsed_once() {
        let mut parser = Parser::new(Kind::Request, 16384, None, false);
        let head = format!(
            "GET /{} HTTP/1.1\r\nLong: {}\r\n\r\n",
            "a".repeat(8000),
            "b".repeat(8000)
        );
        let mut reparsed = 0;
        for byte in head.as_bytes() {
            if !parser.head.continues.accepts(*byte) {
                reparsed += 1;
            }
            parser.feed(&[*byte]).unwrap();
            parser.next().unwrap();
        }
        assert!(parser.headers_complete);
        assert!(
            reparsed < 32,
            "{reparsed} bytes were parsed with the bytes before them"
        );
    }

    #[test]
    fn line_breaks_after_a_closing_message_are_consumed() {
        let mut parser = Parser::new(Kind::Request, 16384, None, false);
        parser
            .feed(b"GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n")
            .unwrap();
        let received = events(&mut parser);
        assert!(matches!(received.last(), Some(Event::Complete(_))));
        for _ in 0..100 {
            parser.feed(&b"\r\n".repeat(512)).unwrap();
            assert!(events(&mut parser).is_empty());
            assert!(parser.buffer.is_empty());
        }
        parser.feed(b"\r\nX").unwrap();
        let error = drain(&mut parser)
            .err()
            .expect("data after the closing message");
        assert_eq!(error.code, "HPE_CLOSED_CONNECTION");
        assert_eq!(error.bytes_parsed, 3);
    }

    #[test]
    fn trailers_beyond_the_header_limit_overflow() {
        let mut parser = Parser::new(Kind::Request, 64, None, false);
        parser
            .feed(b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n")
            .unwrap();
        assert_eq!(events(&mut parser).len(), 1);
        parser.feed(&b"A: b\r\n".repeat(64)).unwrap();
        let error = drain(&mut parser).err().expect("too many trailer lines");
        assert_eq!(error.code, "HPE_HEADER_OVERFLOW");
    }

    #[test]
    fn trailers_within_the_header_limit_are_parsed() {
        let mut parser = Parser::new(Kind::Request, 64, None, false);
        parser
            .feed(b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n")
            .unwrap();
        parser.feed(b"1\r\nx\r\n0\r\nA: b\r\nC: d\r\n\r\n").unwrap();
        let received = events(&mut parser);
        let Some(Event::Complete(trailers)) = received.last() else {
            panic!("the message completes");
        };
        assert_eq!(
            trailers,
            &[("A".to_string(), "b".to_string()), ("C".into(), "d".into())]
        );
    }

    /// A lenient parser accepts the start lines that `llhttp` accepts with its lenient flags, fed
    /// whole and byte by byte: any version, and a CR or LF alone at the end of the line.
    #[test]
    fn lenient_start_lines_have_any_version_and_line_break() {
        let cases: [(Kind, &[u8], &str); 8] = [
            (
                Kind::Request,
                b"GET / HTTP/1.1\nHost: a\r\n\r\n",
                "GET / 0 \"\" 1.1",
            ),
            (
                Kind::Request,
                b"GET / HTTP/1.1\rHost: a\r\n\r\n",
                "GET / 0 \"\" 1.1",
            ),
            (
                Kind::Request,
                b"GET / HTTP/1.1\n\nHost: a\r\n\r\n",
                "GET / 0 \"\" 1.1",
            ),
            (
                Kind::Request,
                b"GET / HTTP/1.2\r\nHost: a\r\n\r\n",
                "GET / 0 \"\" 1.2",
            ),
            (
                Kind::Response,
                b"HTTP/1.1 200 OK\nHost: a\r\n\r\n",
                "  200 \"OK\" 1.1",
            ),
            (
                Kind::Response,
                b"HTTP/1.1 200\nHost: a\r\n\r\n",
                "  200 \"\" 1.1",
            ),
            (
                Kind::Response,
                b"HTTP/1.1 200 OK\rHost: a\r\n\r\n",
                "  200 \"OK\" 1.1",
            ),
            (
                Kind::Response,
                b"HTTP/3.7 200 OK\r\nHost: a\r\n\r\n",
                "  200 \"OK\" 3.7",
            ),
        ];
        for (kind, bytes, line) in cases {
            for size in [1, bytes.len()] {
                let received = parse_in_chunks(kind, true, bytes, size, true);
                let head = received.first().map(String::as_str).unwrap_or_default();
                assert!(
                    head.starts_with(&format!("head {line} [(\"Host\", \"a\")]")),
                    "{:?} in chunks of {size}: {received:?}",
                    String::from_utf8_lossy(bytes)
                );
            }
        }
    }

    /// A lenient parser returns the final response after an informational response that closes the
    /// connection. A strict one fails on it.
    #[test]
    fn lenient_responses_follow_a_closing_informational_one() {
        let bytes = b"HTTP/1.0 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        for size in [1, 30, bytes.len()] {
            let received = parse_in_chunks(Kind::Response, true, bytes, size, true);
            assert_eq!(received.len(), 5, "{received:?}");
            assert!(received[2].starts_with("head   200"), "{received:?}");
            assert_eq!(received[3], "body ok");
            let received = parse_in_chunks(Kind::Response, false, bytes, size, true);
            assert!(
                received
                    .last()
                    .is_some_and(|last| last.starts_with("error HPE_CLOSED_CONNECTION")),
                "{received:?}"
            );
        }
    }

    #[test]
    fn malformed_line_breaks_after_the_request_version() {
        let cases: [(&[u8], &str, usize); 4] = [
            (b"GET / HTTP/1.1X\r\n\r\n", "HPE_INVALID_VERSION", 14),
            (b"GET / HTTP/1.1 \r\n\r\n", "HPE_INVALID_VERSION", 14),
            (b"GET / HTTP/1.1\n\r\n", "HPE_INVALID_VERSION", 15),
            (b"GET / HTTP/1.1\rX\r\n\r\n", "HPE_STRICT", 15),
        ];
        for (request, code, bytes_parsed) in cases {
            let mut parser = Parser::new(Kind::Request, 16384, None, false);
            parser.feed(request).unwrap();
            let error = drain(&mut parser).err().expect("a malformed request line");
            assert_eq!(
                (error.code, error.reason, error.bytes_parsed),
                (code, "Expected CRLF after version", bytes_parsed)
            );
        }
    }

    /// What a parser of `kind` returns for `bytes` fed in one chunk, as text: `head <status>
    /// <keep_alive>`, `body <bytes>`, `complete <trailers>`, and `error <code>`.
    fn summary(kind: Kind, lenient: bool, bytes: &[u8]) -> Vec<String> {
        let mut parser = Parser::new(kind, 256, None, lenient);
        parser.feed(bytes).unwrap();
        let mut received = Vec::new();
        loop {
            match parser.next() {
                Ok(None) => return received,
                Ok(Some(Event::Head(head))) => {
                    received.push(format!("head {} {}", head.status, head.keep_alive))
                }
                Ok(Some(Event::Body(body))) => {
                    received.push(format!("body {}", String::from_utf8_lossy(&body)))
                }
                Ok(Some(Event::Complete(trailers))) => {
                    received.push(format!("complete {trailers:?}"))
                }
                Err(error) => {
                    received.push(format!("error {}", error.code));
                    return received;
                }
            }
        }
    }

    /// Body bytes taken with `take_body` are the ones parsing them returns, wherever the input is
    /// split.
    #[test]
    fn taken_body_bytes_match_parsed_ones() {
        let chunked = "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n\
                       5;a=b\r\nhe\r\n!\r\n1\r\nx\r\n0\r\nA: b\r\n\r\n";
        let sized = "POST / HTTP/1.1\r\nContent-Length: 6\r\n\r\nhe\r\n!xGET";
        for (input, trailers) in [(chunked, 1), (sized, 0)] {
            for split in 1..input.len() {
                let mut parser = Parser::new(Kind::Request, 256, None, true);
                let (mut body, mut received) = (Vec::new(), None);
                for part in [&input.as_bytes()[..split], &input.as_bytes()[split..]] {
                    let mut rest = part;
                    while received.is_none() {
                        let taken = parser.take_body(rest);
                        body.extend_from_slice(taken);
                        rest = &rest[taken.len()..];
                        match parser.next().unwrap() {
                            Some(Event::Head(_)) => {}
                            Some(Event::Body(bytes)) => body.extend_from_slice(&bytes),
                            Some(Event::Complete(trailers)) => received = Some(trailers.len()),
                            None if rest.is_empty() => break,
                            None => {
                                parser.feed(&rest[..1]).unwrap();
                                rest = &rest[1..];
                            }
                        }
                    }
                }
                assert_eq!(body, b"he\r\n!x", "split at {split}");
                assert_eq!(received, Some(trailers), "split at {split}");
            }
        }
    }

    /// `fuzz/findings/nodehttp/unicode-trim`: transfer codings and `Connection` tokens end at
    /// spaces, and other whitespace bytes are part of them.
    #[test]
    fn framing_tokens_are_compared_as_llhttp_compares_them() {
        let codings: [&[u8]; 4] = [b"\xa0chunked", b"chunked\t", b"chunked\x85", b"chunked \t"];
        for coding in codings {
            let request = [
                &b"POST / HTTP/1.1\r\nTransfer-Encoding: "[..],
                coding,
                b"\r\n\r\n0\r\n\r\n",
            ]
            .concat();
            // The head comes before the error, as in `llhttp`.
            assert_eq!(
                summary(Kind::Request, false, &request),
                ["head 0 true", "error HPE_INVALID_TRANSFER_ENCODING"],
                "{coding:?}"
            );
        }
        let request = b"POST / HTTP/1.1\r\nTransfer-Encoding: gzip , CHUNKED  \r\n\r\n0\r\n\r\n";
        assert_eq!(
            summary(Kind::Request, false, request),
            ["head 0 true", "complete []"]
        );
        let response = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\x85\r\n\r\n0\r\n\r\n";
        assert_eq!(
            summary(Kind::Response, false, response),
            ["head 200 false", "body 0\r\n\r\n"]
        );
        let cases: [(&[u8], bool); 5] = [
            (b"GET / HTTP/1.1\r\nConnection: \xa0close\r\n\r\n", true),
            (
                b"GET / HTTP/1.0\r\nConnection: keep-alive\x85\r\n\r\n",
                false,
            ),
            (
                b"GET / HTTP/1.0\r\nConnection: \t keep-alive \t, foo\r\n\r\n",
                true,
            ),
            (
                b"GET / HTTP/1.0\r\nConnection: closex, Keep-Alive\r\n\r\n",
                true,
            ),
            (b"GET / HTTP/1.1\r\nProxy-Connection: close\r\n\r\n", false),
        ];
        for (request, keep_alive) in cases {
            assert_eq!(
                summary(Kind::Request, false, request),
                [format!("head 0 {keep_alive}"), "complete []".to_string()],
                "{:?}",
                String::from_utf8_lossy(request)
            );
        }
    }

    /// `fuzz/findings/nodehttp/bodiless-response-framing`: responses with status 100, 102, 103,
    /// 204 and 304 have no body, and those with status 1xx, 204 and 304 keep the connection open
    /// with any framing headers.
    #[test]
    fn bodiless_responses_ignore_framing_headers() {
        for head in [
            "HTTP/1.1 204 No Content\r\nContent-Length: 5\r\n\r\n",
            "HTTP/1.1 204 No Content\r\nTransfer-Encoding: chunked\r\n\r\n",
            "HTTP/1.1 204 No Content\r\nTransfer-Encoding: gzip\r\n\r\n",
            "HTTP/1.1 103 Early Hints\r\nTransfer-Encoding: gzip\r\n\r\n",
            "HTTP/1.1 304 Not Modified\r\nContent-Length: 5\r\n\r\n",
        ] {
            let status: u16 = head[9..12].parse().unwrap();
            let bytes = format!("{head}HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            assert_eq!(
                summary(Kind::Response, false, bytes.as_bytes()),
                [
                    &format!("head {status} true"),
                    "complete []",
                    "head 200 true",
                    "body ok",
                    "complete []"
                ],
                "{head:?}"
            );
        }
        // Without a body skipped by `after_head`, a 1xx response other than 100 to 103 has the
        // body its framing headers give it.
        let response = b"HTTP/1.1 150 X\r\nTransfer-Encoding: gzip\r\n\r\nabc";
        assert_eq!(
            summary(Kind::Response, false, response),
            ["head 150 true", "body abc"]
        );
        let mut parser = Parser::new(Kind::Response, 16384, None, false);
        parser
            .feed(b"HTTP/1.1 150 X\r\nTransfer-Encoding: gzip\r\n\r\nHTTP/1.1 200 OK\r\n\r\n")
            .unwrap();
        assert!(matches!(parser.next(), Ok(Some(Event::Head(_)))));
        parser.after_head(HeadAction::SkipBody);
        assert!(matches!(parser.next(), Ok(Some(Event::Complete(_)))));
        assert!(matches!(parser.next(), Ok(Some(Event::Head(head))) if head.status == 200));
    }

    /// `fuzz/findings/nodehttp/trailer-size-limit`: the trailer section and the chunk extensions
    /// are limited whether they arrive in one chunk or in several.
    #[test]
    fn trailers_and_chunk_extensions_are_limited_in_any_chunks() {
        let trailers = format!(
            "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nX-Long: {}\r\n\r\n",
            "a".repeat(400)
        );
        for size in [1, 7, 100, trailers.len()] {
            let received = parse_in_chunks(Kind::Request, false, trailers.as_bytes(), size, true);
            assert!(
                received
                    .last()
                    .unwrap()
                    .starts_with("error HPE_HEADER_OVERFLOW"),
                "chunks of {size}: {received:?}"
            );
        }
        let extensions = |length: usize| {
            format!(
                "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5;a=\"{}\"\r\nhello\r\n0\r\n\r\n",
                "b".repeat(length)
            )
        };
        // The name, the value and its quotes count.
        for (length, accepted) in [(16381, true), (16382, false), (17000, false)] {
            let request = extensions(length);
            for size in [1000, request.len()] {
                let received =
                    parse_in_chunks(Kind::Request, false, request.as_bytes(), size, true);
                let last = received.last().unwrap();
                if accepted {
                    assert_eq!(last, "complete []", "{length} in chunks of {size}");
                } else {
                    assert!(
                        last.starts_with("error HPE_CHUNK_EXTENSIONS_OVERFLOW"),
                        "{length} in chunks of {size}: {last}"
                    );
                }
            }
        }
    }

    /// `fuzz/findings/nodehttp/trailer-framing-fields`: trailer lines follow the rules of header
    /// lines for framing fields, and `Connection` and `Transfer-Encoding` trailers decide whether
    /// the connection stays open.
    #[test]
    fn framing_trailers_follow_the_header_rules() {
        let chunked = "Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n";
        let request = |trailer: &str| format!("POST / HTTP/1.1\r\n{chunked}{trailer}\r\n");
        let response = |trailer: &str| {
            format!("HTTP/1.1 200 OK\r\n{chunked}{trailer}\r\nHTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
        };
        let cases = [
            (
                Kind::Request,
                false,
                request("Content-Length: 2\r\n"),
                "error HPE_INVALID_CONTENT_LENGTH",
            ),
            (
                Kind::Request,
                true,
                request("Content-Length: 2\r\n"),
                "complete [(\"Content-Length\", \"2\")]",
            ),
            (
                Kind::Request,
                true,
                request("Content-Length: x\r\n"),
                "error HPE_INVALID_CONTENT_LENGTH",
            ),
            (
                Kind::Request,
                false,
                request("Transfer-Encoding: chunked\r\n"),
                "error HPE_INVALID_TRANSFER_ENCODING",
            ),
            (
                Kind::Response,
                false,
                response("Transfer-Encoding: gzip\r\n"),
                "error HPE_CLOSED_CONNECTION",
            ),
            (
                Kind::Response,
                false,
                response("Connection: close\r\n"),
                "error HPE_CLOSED_CONNECTION",
            ),
            (
                Kind::Response,
                false,
                response("Transfer-Encoding: chunked\r\n"),
                "complete []",
            ),
        ];
        for (kind, lenient, bytes, last) in cases {
            let received = summary(kind, lenient, bytes.as_bytes());
            assert_eq!(
                received.last().unwrap(),
                last,
                "{bytes:?}, lenient: {lenient}"
            );
        }
    }

    /// `fuzz/findings/nodehttp/empty-transfer-encoding`.
    #[test]
    fn empty_transfer_encoding_fails() {
        // The folded line is lenient only.
        for (lenient, value) in [(false, ""), (false, " \t"), (true, ""), (true, " \t\r\n ")] {
            let response = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding:{value}\r\n\r\nbody");
            assert_eq!(
                summary(Kind::Response, lenient, response.as_bytes()),
                ["error HPE_INVALID_TRANSFER_ENCODING"],
                "{value:?}, lenient: {lenient}"
            );
        }
        let folded = b"HTTP/1.1 200 OK\r\nTransfer-Encoding:\r\n chunked\r\n\r\n0\r\n\r\n";
        assert_eq!(
            summary(Kind::Response, true, folded),
            ["head 200 true", "complete []"]
        );
    }

    /// `fuzz/findings/nodehttp/chunk-extension-empty`: a `;` is followed by an extension name.
    #[test]
    fn chunk_extensions_need_a_name() {
        let request = |line: &str| {
            format!(
                "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n{line}\r\nhello\r\n0\r\n\r\n"
            )
        };
        for (line, last) in [
            ("5;", "error HPE_STRICT"),
            ("5;a;", "error HPE_STRICT"),
            ("5; a", "error HPE_STRICT"),
            ("5;;a", "complete []"),
            ("5;a=", "complete []"),
            ("5;=b", "complete []"),
            ("5;a=\"b\\\"c\";d", "complete []"),
        ] {
            for lenient in [false, true] {
                let received = summary(Kind::Request, lenient, request(line).as_bytes());
                assert_eq!(
                    received.last().unwrap(),
                    last,
                    "{line:?}, lenient: {lenient}"
                );
            }
        }
    }

    /// `fuzz/findings/nodehttp/lenient-bare-cr`: a lenient parser ends a line at a CR without a
    /// LF where the value is empty, the head ends, or a chunk size line or chunk data ends, and
    /// fails after a value.
    #[test]
    fn lenient_parsers_end_lines_at_bare_carriage_returns() {
        let cases: [(Kind, &[u8], &[&str]); 5] = [
            (
                Kind::Request,
                b"GET / HTTP/1.1\r\nX: a\rTransfer-Encoding: chunked\r\nContent-Length: 3\r\n\r\nabc",
                &["error HPE_LF_EXPECTED"],
            ),
            (
                Kind::Request,
                b"GET / HTTP/1.1\r\nX:\rTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
                &["head 0 true", "body abc", "complete []"],
            ),
            (
                Kind::Request,
                b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\rab",
                &["head 0 true", "body ab", "complete []"],
            ),
            (
                Kind::Response,
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2;ext\r\x08\r\n\r\n0\r\n\r\n",
                &["head 200 true", "body \x08\r", "error HPE_INVALID_CHUNK_SIZE"],
            ),
            (
                Kind::Response,
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r0\r\n\r\n",
                &["head 200 true", "body ab", "complete []"],
            ),
        ];
        for (kind, bytes, expected) in cases {
            assert_eq!(
                summary(kind, true, bytes),
                expected,
                "{:?}",
                String::from_utf8_lossy(bytes)
            );
        }
    }

    /// `fuzz/findings/nodehttp/lenient-transfer-encoding`: a lenient request whose body lasts until
    /// the connection closes keeps the connection open by its version and `Connection`, and a
    /// folded line ends a `Transfer-Encoding` value's codings and continues `Connection` tokens.
    #[test]
    fn lenient_framing_follows_llhttp() {
        let request = b"POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: gzip\r\n\r\nabc";
        assert_eq!(
            summary(Kind::Request, true, request),
            ["head 0 true", "body abc"]
        );
        let response = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n x\r\n\r\n0\r\n\r\n";
        assert_eq!(
            summary(Kind::Response, true, response),
            ["head 200 false", "body 0\r\n\r\n"]
        );
        for (connection, keep_alive) in [
            ("close\r\n x", false),
            ("foo\r\n close", false),
            ("closex\r\n close", true),
            ("foo\x01, close", true),
        ] {
            let request = format!("GET / HTTP/1.1\r\nConnection: {connection}\r\n\r\n");
            assert_eq!(
                summary(Kind::Request, true, request.as_bytes()),
                [format!("head 0 {keep_alive}"), "complete []".to_string()],
                "{connection:?}"
            );
        }
    }
}
