// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! DAP message framing. Each message is a header of `Name: value` lines, a blank line, and `N`
//! bytes of JSON, where the header has a `Content-Length: N` line. Other header lines are
//! ignored.

use std::fmt;
use std::io::{self, BufRead, Write};

/// The largest accepted `Content-Length`.
pub const MAX_CONTENT_LENGTH: usize = 16 * 1024 * 1024;

/// The largest accepted header, in bytes up to and including the blank line that ends it.
pub const MAX_HEADER_LENGTH: usize = 64 * 1024;

/// Why a message could not be framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// The header has no `Content-Length` line.
    MissingContentLength,
    /// The `Content-Length` value is not a non-negative integer.
    InvalidContentLength,
    /// The `Content-Length` value exceeds [`MAX_CONTENT_LENGTH`].
    ContentTooLong,
    /// The header exceeds [`MAX_HEADER_LENGTH`] without ending.
    HeaderTooLong,
    /// The header is not UTF-8, or has a line that is not a `Name: value` line, such as an HTTP
    /// request line.
    MalformedHeader,
    /// The body is not UTF-8.
    NotUtf8,
    /// Memory for the received bytes could not be allocated.
    OutOfMemory,
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            FrameError::MissingContentLength => "DAP header without Content-Length",
            FrameError::InvalidContentLength => "invalid Content-Length",
            FrameError::ContentTooLong => "Content-Length exceeds 16 MiB",
            FrameError::HeaderTooLong => "DAP header exceeds 64 KiB",
            FrameError::MalformedHeader => "malformed DAP header",
            FrameError::NotUtf8 => "DAP message is not UTF-8",
            FrameError::OutOfMemory => "out of memory for a DAP message",
        })
    }
}

impl std::error::Error for FrameError {}

impl FrameError {
    /// Whether the input cannot continue after this error. Every error except
    /// [`FrameError::NotUtf8`] ends the input, since the end of the offending message is unknown,
    /// or the input is not DAP.
    pub fn ends_input(self) -> bool {
        self != FrameError::NotUtf8
    }
}

impl From<FrameError> for io::Error {
    fn from(error: FrameError) -> Self {
        io::Error::new(io::ErrorKind::InvalidData, error)
    }
}

/// Returns the declared body length in `header`, which includes the blank line that ends it.
/// Fails with [`FrameError::MalformedHeader`] if `header` is not UTF-8 or has a line that is not
/// a `Name: value` line. Header names are matched case-insensitively, and the `Content-Length`
/// value must consist of ASCII digits. If `Content-Length` occurs more than once, the last
/// occurrence is used.
fn content_length(header: &[u8]) -> Result<usize, FrameError> {
    let header = std::str::from_utf8(header).map_err(|_| FrameError::MalformedHeader)?;
    let mut content_length = None;
    for line in header.lines().filter(|line| !line.is_empty()) {
        let (name, value) = line
            .split_once(':')
            .filter(|(name, _)| is_token(name))
            .ok_or(FrameError::MalformedHeader)?;
        if name.eq_ignore_ascii_case("Content-Length") {
            let value = value.trim();
            if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(FrameError::InvalidContentLength);
            }
            content_length = Some(
                value
                    .parse::<usize>()
                    .map_err(|_| FrameError::InvalidContentLength)?,
            );
        }
    }
    match content_length {
        None => Err(FrameError::MissingContentLength),
        Some(length) if length > MAX_CONTENT_LENGTH => Err(FrameError::ContentTooLong),
        Some(length) => Ok(length),
    }
}

/// Whether `name` is a header field name: one or more of the token characters of RFC 9110.
fn is_token(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
}

/// Read one message body from `reader`, which consumes the bytes of that message and no more.
/// Returns `Ok(None)` if the input ends before a message starts.
///
/// A malformed message fails with an `InvalidData` error that wraps the [`FrameError`]. Input that
/// ends inside a message fails with `UnexpectedEof`.
pub fn read_message(reader: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut framer = Framer::default();
    loop {
        if let Some(message) = framer.next_message()? {
            return Ok(Some(message));
        }
        let available = match reader.fill_buf() {
            Ok(available) => available,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if available.is_empty() {
            return match (framer.buffer.is_empty(), framer.framing) {
                (true, None) => Ok(None),
                (false, None) => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "input ended inside a DAP header",
                )),
                (_, Some(_)) => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "input ended inside a DAP message body",
                )),
            };
        }
        // The header is passed on line by line, and the body up to its declared length, so no
        // byte of the next message is consumed.
        let length = match framer.missing_body_bytes() {
            Some(missing) => available.len().min(missing),
            None => available
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(available.len(), |newline| newline + 1),
        };
        framer.push(&available[..length]);
        reader.consume(length);
    }
}

/// Assembles messages from byte chunks of arbitrary size. Feed input with `push` and take
/// complete messages with `next_message`.
#[derive(Default)]
pub struct Framer {
    buffer: Vec<u8>,
    /// The header length and the total length of the message at the start of `buffer`, once its
    /// header is parsed.
    framing: Option<(usize, usize)>,
    /// Set once an error ended the input.
    ended: bool,
    /// Set when `push` could not allocate.
    out_of_memory: bool,
}

impl Framer {
    /// Append received bytes. Bytes received after an error that ended the input are ignored.
    pub fn push(&mut self, bytes: &[u8]) {
        if self.ended || self.out_of_memory {
            return;
        }
        if self.buffer.try_reserve(bytes.len()).is_err() {
            self.out_of_memory = true;
            return;
        }
        self.buffer.extend_from_slice(bytes);
    }

    /// Remove and return the next complete message body, or `Ok(None)` if more bytes are
    /// needed.
    ///
    /// After an error for which [`FrameError::ends_input`] is `false`, the offending message was
    /// discarded, and the next call continues with the following message. After an error that ends
    /// the input, the buffer is released, and every later call returns `Ok(None)`.
    pub fn next_message(&mut self) -> Result<Option<String>, FrameError> {
        if self.ended {
            return Ok(None);
        }
        if self.out_of_memory {
            return Err(self.end(FrameError::OutOfMemory));
        }
        let (header_end, message_end) = match self.framing {
            Some(framing) => framing,
            None => {
                let blank = self
                    .buffer
                    .iter()
                    .take_while(|&&byte| byte == b'\r' || byte == b'\n')
                    .count();
                self.buffer.drain(..blank);
                let searched = &self.buffer[..self.buffer.len().min(MAX_HEADER_LENGTH)];
                let Some(header_end) = header_end(searched) else {
                    if self.buffer.len() >= MAX_HEADER_LENGTH {
                        return Err(self.end(FrameError::HeaderTooLong));
                    }
                    return Ok(None);
                };
                let length = match content_length(&self.buffer[..header_end]) {
                    Ok(length) => length,
                    Err(error) => return Err(self.end(error)),
                };
                let framing = (header_end, header_end + length);
                self.framing = Some(framing);
                framing
            }
        };
        if self.buffer.len() < message_end {
            return Ok(None);
        }
        self.framing = None;
        // The body keeps the buffer's allocation, and the bytes after it move to a new buffer.
        let mut rest = Vec::new();
        if rest
            .try_reserve_exact(self.buffer.len() - message_end)
            .is_err()
        {
            return Err(self.end(FrameError::OutOfMemory));
        }
        rest.extend_from_slice(&self.buffer[message_end..]);
        self.buffer.truncate(message_end);
        self.buffer.drain(..header_end);
        let body = std::mem::replace(&mut self.buffer, rest);
        String::from_utf8(body)
            .map(Some)
            .map_err(|_| FrameError::NotUtf8)
    }

    /// The number of bytes of the current message's body that have not been received yet, or
    /// `None` if its header is incomplete. Valid after a call to `next_message` that returned
    /// `Ok(None)`.
    fn missing_body_bytes(&self) -> Option<usize> {
        self.framing
            .map(|(_, message_end)| message_end.saturating_sub(self.buffer.len()))
    }

    /// End the input after `error`, and return `error`.
    fn end(&mut self, error: FrameError) -> FrameError {
        self.buffer = Vec::new();
        self.framing = None;
        self.ended = true;
        error
    }
}

/// The offset just past the blank line that ends the header in `buffer`. The blank line is
/// `\r\n\r\n` or `\n\n`.
fn header_end(buffer: &[u8]) -> Option<usize> {
    (0..buffer.len()).find_map(|i| {
        if buffer[i] != b'\n' {
            return None;
        }
        match buffer.get(i + 1..i + 3) {
            Some([b'\r', b'\n']) => Some(i + 3),
            Some([b'\n', _]) => Some(i + 2),
            Some(_) => None,
            None => (buffer.get(i + 1) == Some(&b'\n')).then_some(i + 2),
        }
    })
}

/// Write one message and flush.
pub fn write_message(writer: &mut impl Write, body: &str) -> io::Result<()> {
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(body.as_bytes())?;
    writer.flush()
}

#[cfg(test)]
mod tests;
