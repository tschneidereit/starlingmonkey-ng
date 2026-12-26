// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The rules that HTTP/2 has for the headers and the body of a message, as nghttp2 checks them.
//! See <https://www.rfc-editor.org/rfc/rfc9113#name-http-message-framing>.

use bitflags::bitflags;
use web_fetch::algorithms::is_http_token_byte;

bitflags! {
    /// What a stream's headers contained so far.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct Seen: u16 {
        const AUTHORITY = 1 << 0;
        const METHOD = 1 << 1;
        const PATH = 1 << 2;
        const SCHEME = 1 << 3;
        const PROTOCOL = 1 << 4;
        const HOST = 1 << 5;
        const STATUS = 1 << 6;
        /// A header that isn't a pseudo-header, which no pseudo-header can follow.
        const REGULAR = 1 << 7;
        const HEAD = 1 << 8;
        const CONNECT = 1 << 9;
        const OPTIONS = 1 << 10;
        /// A path that starts with `/`.
        const PATH_ABSOLUTE = 1 << 11;
        const PATH_ASTERISK = 1 << 12;
        /// The scheme `http` or `https`.
        const HTTP_SCHEME = 1 << 13;
        /// A response that isn't final, so another one has to follow.
        const INFORMATIONAL = 1 << 14;
    }
}

/// What a header block is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BlockKind {
    Request {
        /// Whether the block is that of a pushed request.
        pushed: bool,
        /// Whether the `:protocol` pseudo-header is allowed.
        protocol: bool,
    },
    Response,
    /// The trailers of a request or a response.
    Trailers,
}

/// What to do with a header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verdict {
    Keep,
    /// The header is dropped.
    Drop,
    /// The message is malformed.
    Malformed,
}

/// The state of the message a stream receives.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Message {
    seen: Seen,
    status: u16,
    content_length: Option<u64>,
    received: u64,
}

/// Whether `name` is a valid lowercase header name, with a `:` in front for a pseudo-header.
fn is_valid_name(name: &[u8]) -> bool {
    let name = name.strip_prefix(b":").unwrap_or(name);
    !name.is_empty()
        && name
            .iter()
            .all(|&byte| is_http_token_byte(byte) && !byte.is_ascii_uppercase())
}

/// Whether `value` has only bytes that a header value can have, and, if `strict`, neither starts
/// nor ends with a space or tab.
fn is_valid_value(value: &[u8], strict: bool) -> bool {
    let blank = |byte: Option<&u8>| matches!(byte, Some(b' ' | b'\t'));
    if strict && (blank(value.first()) || blank(value.last())) {
        return false;
    }
    value
        .iter()
        .all(|&byte| byte == b'\t' || (byte >= b' ' && byte != 0x7f))
}

fn is_valid_authority(value: &[u8]) -> bool {
    value
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || b"!$%&'()*+,-.:;=[]_~".contains(byte))
}

fn is_valid_scheme(value: &[u8]) -> bool {
    value.first().is_some_and(u8::is_ascii_alphabetic)
        && value
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+-.".contains(byte))
}

/// The number that `value`, only digits, stands for.
fn parse_length(value: &[u8]) -> Option<u64> {
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let length: u64 = std::str::from_utf8(value).ok()?.parse().ok()?;
    (length <= i64::MAX as u64).then_some(length)
}

impl Message {
    /// The state for the response to a request with the method `method`.
    pub(super) fn for_response(method: &[u8]) -> Self {
        Message {
            seen: match method {
                b"HEAD" => Seen::HEAD,
                b"CONNECT" => Seen::CONNECT,
                _ => Seen::empty(),
            },
            ..Message::default()
        }
    }

    /// Record a pseudo-header, or `host`. Returns whether it is the first one and not empty.
    fn record(&mut self, flag: Seen, value: &[u8]) -> bool {
        if self.seen.contains(flag) || value.is_empty() {
            return false;
        }
        self.seen |= flag;
        true
    }

    /// Check a header of a block of `kind`. `strict` rejects values that start or end with a space
    /// or tab.
    pub(super) fn header(
        &mut self,
        kind: BlockKind,
        name: &[u8],
        value: &[u8],
        strict: bool,
    ) -> Verdict {
        let pseudo = name.first() == Some(&b':');
        let response = kind == BlockKind::Response;
        if !is_valid_name(name) {
            if pseudo || name.iter().any(u8::is_ascii_uppercase) {
                return Verdict::Malformed;
            }
            self.seen |= Seen::REGULAR;
            return Verdict::Drop;
        }
        let valid = match name {
            b":method" => !value.is_empty() && value.iter().all(|&byte| is_http_token_byte(byte)),
            b":path" => value.iter().all(|&byte| byte > b' ' && byte != 0x7f),
            b":authority" | b"host" if !response => is_valid_authority(value),
            b":scheme" => is_valid_scheme(value),
            _ => is_valid_value(value, strict),
        };
        if !valid {
            if pseudo {
                return Verdict::Malformed;
            }
            self.seen |= Seen::REGULAR;
            return Verdict::Drop;
        }
        if pseudo && (kind == BlockKind::Trailers || self.seen.contains(Seen::REGULAR)) {
            return Verdict::Malformed;
        }
        let verdict = if response {
            self.response_header(name, value)
        } else {
            self.request_header(kind, name, value)
        };
        if !pseudo && verdict != Verdict::Malformed {
            self.seen |= Seen::REGULAR;
        }
        verdict
    }

    fn request_header(&mut self, kind: BlockKind, name: &[u8], value: &[u8]) -> Verdict {
        let (pushed, protocol) = match kind {
            BlockKind::Request { pushed, protocol } => (pushed, protocol),
            _ => (false, false),
        };
        let valid = match name {
            b":authority" => self.record(Seen::AUTHORITY, value),
            b":method" => {
                match value {
                    b"HEAD" => self.seen |= Seen::HEAD,
                    b"CONNECT" if pushed => return Verdict::Malformed,
                    b"CONNECT" => self.seen |= Seen::CONNECT,
                    b"OPTIONS" => self.seen |= Seen::OPTIONS,
                    _ => {}
                }
                self.record(Seen::METHOD, value)
            }
            b":path" => {
                if value.first() == Some(&b'/') {
                    self.seen |= Seen::PATH_ABSOLUTE;
                } else if value == b"*" {
                    self.seen |= Seen::PATH_ASTERISK;
                }
                self.record(Seen::PATH, value)
            }
            b":scheme" => {
                if value.eq_ignore_ascii_case(b"http") || value.eq_ignore_ascii_case(b"https") {
                    self.seen |= Seen::HTTP_SCHEME;
                }
                self.record(Seen::SCHEME, value)
            }
            b":protocol" => protocol && self.record(Seen::PROTOCOL, value),
            b"host" => self.record(Seen::HOST, value),
            b"content-length" => self.set_content_length(value),
            _ => is_allowed(name, value),
        };
        if valid {
            Verdict::Keep
        } else {
            Verdict::Malformed
        }
    }

    fn response_header(&mut self, name: &[u8], value: &[u8]) -> Verdict {
        let valid = match name {
            b":status" => {
                let status = parse_length(value).filter(|_| value.len() == 3);
                self.status = status.unwrap_or_default() as u16;
                status.is_some_and(|status| status >= 100 && status != 101)
                    && self.record(Seen::STATUS, value)
            }
            b"content-length" => match self.status {
                // Some servers send this header with a 204, although it isn't allowed.
                204 if self.content_length.is_none() && value == b"0" => {
                    self.content_length = Some(0);
                    return Verdict::Drop;
                }
                100..=199 | 204 => false,
                200..=299 if self.seen.contains(Seen::CONNECT) => return Verdict::Drop,
                _ => self.set_content_length(value),
            },
            _ => is_allowed(name, value),
        };
        if valid {
            Verdict::Keep
        } else {
            Verdict::Malformed
        }
    }

    /// Record the `content-length` header. Returns whether it is the first one and valid.
    fn set_content_length(&mut self, value: &[u8]) -> bool {
        let first = self.content_length.is_none();
        self.content_length = parse_length(value);
        first && self.content_length.is_some()
    }

    /// The kind of the next header block of the response this receives, after the first one.
    pub(super) fn next_response_kind(&self) -> BlockKind {
        if self.seen.contains(Seen::INFORMATIONAL) {
            BlockKind::Response
        } else {
            BlockKind::Trailers
        }
    }

    /// Check the message at the end of a header block of `kind`, which ends the stream if
    /// `end_stream`. Returns whether it is valid.
    pub(super) fn end_block(&mut self, kind: BlockKind, end_stream: bool) -> bool {
        let valid = match kind {
            BlockKind::Request { pushed, .. } => self.end_request(pushed),
            BlockKind::Response => self.end_response(),
            BlockKind::Trailers => end_stream,
        };
        valid && (!end_stream || self.end_stream())
    }

    fn end_request(&mut self, pushed: bool) -> bool {
        let seen = self.seen;
        if seen.contains(Seen::CONNECT) && !seen.contains(Seen::PROTOCOL) {
            if seen.intersects(Seen::SCHEME | Seen::PATH) || !seen.contains(Seen::AUTHORITY) {
                return false;
            }
            self.content_length = None;
        } else {
            let path = !seen.contains(Seen::HTTP_SCHEME)
                || seen.contains(Seen::PATH_ABSOLUTE)
                || seen.contains(Seen::OPTIONS | Seen::PATH_ASTERISK);
            if !seen.contains(Seen::METHOD | Seen::PATH | Seen::SCHEME)
                || !seen.intersects(Seen::AUTHORITY | Seen::HOST)
                || (seen.contains(Seen::PROTOCOL)
                    && !seen.contains(Seen::CONNECT | Seen::AUTHORITY))
                || !path
            {
                return false;
            }
        }
        if pushed {
            // The stream receives the response next.
            self.seen &= Seen::HEAD | Seen::CONNECT;
            self.content_length = None;
        }
        true
    }

    fn end_response(&mut self) -> bool {
        if !self.seen.contains(Seen::STATUS) {
            return false;
        }
        if (100..200).contains(&self.status) {
            self.seen = (self.seen & (Seen::HEAD | Seen::CONNECT)) | Seen::INFORMATIONAL;
            self.content_length = None;
            self.status = 0;
            return true;
        }
        self.seen &= !Seen::INFORMATIONAL;
        if self.seen.contains(Seen::HEAD) || matches!(self.status, 204 | 304) {
            self.content_length = Some(0);
        } else if self.seen.contains(Seen::CONNECT) {
            self.content_length = None;
        }
        true
    }

    /// Count `length` bytes of the body. Returns whether the message can have them.
    pub(super) fn data(&mut self, length: usize) -> bool {
        self.received += length as u64;
        !self.seen.contains(Seen::INFORMATIONAL)
            && self
                .content_length
                .is_none_or(|expected| self.received <= expected)
    }

    /// Whether the message is complete if the stream ends now.
    pub(super) fn end_stream(&self) -> bool {
        !self.seen.contains(Seen::INFORMATIONAL)
            && self
                .content_length
                .is_none_or(|expected| self.received == expected)
    }
}

/// Whether the header `name` can have `value` in HTTP/2, which has no headers about the connection
/// and only the pseudo-headers handled elsewhere.
fn is_allowed(name: &[u8], value: &[u8]) -> bool {
    match name {
        b"connection" | b"keep-alive" | b"proxy-connection" | b"transfer-encoding" | b"upgrade" => {
            false
        }
        b"te" => value.eq_ignore_ascii_case(b"trailers"),
        _ => name.first() != Some(&b':'),
    }
}
