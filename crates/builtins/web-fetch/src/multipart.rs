// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Parsing and serializing `multipart/form-data`.
//!
//! The parser follows <https://andreubotella.github.io/multipart-form-data/>, and ignores a
//! preamble and an epilogue as [RFC 2046] requires. Like undici, it also supports the extended
//! `filename*` parameter and base64 parts. The serializer implements the [HTML encoding
//! algorithm].
//!
//! [RFC 2046]: https://www.rfc-editor.org/rfc/rfc2046#section-5.1.1
//! [HTML encoding algorithm]: https://html.spec.whatwg.org/#multipart/form-data-encoding-algorithm

use std::borrow::Cow;
use std::collections::TryReserveError;

use bytes::Bytes;
use memchr::memmem;

use crate::algorithms::is_http_token_byte;

/// A part of a parsed `multipart/form-data` body.
pub(crate) struct Part {
    pub(crate) name: String,
    pub(crate) value: PartValue,
}

/// The value of a [`Part`].
pub(crate) enum PartValue {
    Text(String),
    /// A part with a file name. `content_type` is its `Content-Type` header, or `text/plain` if it
    /// has none. `bytes` share the memory of the parsed body unless the part was base64-encoded.
    File {
        filename: String,
        content_type: String,
        bytes: Bytes,
    },
}

/// The headers of a part that the parser uses.
#[derive(Default)]
struct PartHeaders {
    name: Option<String>,
    filename: Option<String>,
    content_type: Option<String>,
    base64: bool,
}

/// Parse `input`, whose parts are delimited by `boundary`. The error describes why it isn't a
/// valid `multipart/form-data` body.
pub(crate) fn parse(input: &Bytes, boundary: &str) -> Result<Vec<Part>, &'static str> {
    let delimiter = format!("\r\n--{boundary}");
    let finder = memmem::Finder::new(&delimiter);
    let first_delimiter = &delimiter.as_bytes()[2..];
    // The delimiter starts a line, but the first one doesn't follow a line break if there is no
    // preamble.
    let mut position = if input.starts_with(first_delimiter) {
        first_delimiter.len()
    } else {
        finder
            .find(input)
            .map(|index| index + delimiter.len())
            .ok_or("the body doesn't contain the boundary")?
    };
    let mut parts = Vec::new();
    loop {
        if input[position..].starts_with(b"--") {
            return Ok(parts);
        }
        if !input[position..].starts_with(b"\r\n") {
            return Err("a boundary isn't followed by a line break");
        }
        position += 2;
        let headers = parse_headers(input, &mut position)?;
        let name = headers.name.ok_or("a part has no name")?;
        // The line break before the delimiter of a part without content is the one that ended the
        // headers.
        let start = position - 2;
        let end = start
            + finder
                .find(&input[start..])
                .ok_or("a part isn't followed by the boundary")?;
        position = end + delimiter.len();
        let mut bytes = input.slice((start + 2).min(end)..end);
        if headers.base64 {
            let decoded = data_url::forgiving_base64::decode_to_vec(&bytes)
                .map_err(|_| "a part isn't valid base64")?;
            bytes = Bytes::from(decoded);
        }
        let value = match headers.filename {
            Some(filename) => PartValue::File {
                filename,
                content_type: headers
                    .content_type
                    .unwrap_or_else(|| "text/plain".to_string()),
                bytes,
            },
            None => PartValue::Text(String::from_utf8_lossy(&bytes).into_owned()),
        };
        parts.push(Part { name, value });
    }
}

/// Parse the headers of the part at `position`, and advance `position` past the empty line that
/// ends them.
fn parse_headers(input: &Bytes, position: &mut usize) -> Result<PartHeaders, &'static str> {
    let mut headers = PartHeaders::default();
    loop {
        let rest = &input[*position..];
        let end = memchr::memchr2(b'\r', b'\n', rest).ok_or("the headers of a part don't end")?;
        if !rest[end..].starts_with(b"\r\n") {
            return Err("a header line doesn't end with a line break");
        }
        *position += end + 2;
        let line = &rest[..end];
        if line.is_empty() {
            return Ok(headers);
        }
        let colon = memchr::memchr(b':', line).ok_or("a header has no colon")?;
        let name = trim_blanks(&line[..colon]);
        if name.is_empty() || !name.iter().copied().all(is_http_token_byte) {
            return Err("a header name is invalid");
        }
        let value = trim_blanks(&line[colon + 1..]);
        if name.eq_ignore_ascii_case(b"content-disposition") {
            parse_content_disposition(value, &mut headers)?;
        } else if name.eq_ignore_ascii_case(b"content-type") {
            headers.content_type = Some(value.iter().copied().map(char::from).collect());
        } else if name.eq_ignore_ascii_case(b"content-transfer-encoding") {
            headers.base64 = value.eq_ignore_ascii_case(b"base64");
        }
    }
}

/// `bytes` without leading and trailing spaces and tabs.
fn trim_blanks(mut bytes: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] | [rest @ .., b' ' | b'\t'] = bytes {
        bytes = rest;
    }
    bytes
}

/// Split `bytes` before the first byte that isn't a token byte. `*` ends the token too if
/// `extended` is set, since it marks an extended parameter.
fn split_token(bytes: &[u8], extended: bool) -> (&[u8], &[u8]) {
    let end = bytes
        .iter()
        .position(|&byte| !is_http_token_byte(byte) || (extended && byte == b'*'))
        .unwrap_or(bytes.len());
    bytes.split_at(end)
}

/// Parse the value of a `Content-Disposition` header into the name and the file name of `headers`.
fn parse_content_disposition(value: &[u8], headers: &mut PartHeaders) -> Result<(), &'static str> {
    const MALFORMED: &str = "a Content-Disposition header is malformed";
    let (disposition, mut rest) = split_token(value, false);
    if !disposition.eq_ignore_ascii_case(b"form-data") {
        return Err("a Content-Disposition header isn't form-data");
    }
    headers.name = None;
    headers.filename = None;
    let mut extended_filename = false;
    loop {
        rest = trim_blanks(rest);
        let Some(parameter) = rest.strip_prefix(b";") else {
            break;
        };
        let (name, after_name) = split_token(trim_blanks(parameter), true);
        if name.is_empty() {
            rest = after_name;
            break;
        }
        let extended = after_name.starts_with(b"*");
        let value = after_name[usize::from(extended)..]
            .strip_prefix(b"=")
            .ok_or(MALFORMED)?;
        let value = trim_blanks(value);
        let decoded;
        if extended {
            let end = memchr::memchr2(b';', b' ', value).unwrap_or(value.len());
            decoded = decode_extended_value(&value[..end])?;
            rest = &value[end..];
        } else if let Some(quoted) = value.strip_prefix(b"\"") {
            let end = memchr::memchr(b'"', quoted).ok_or("a quoted value doesn't end")?;
            decoded = unescape(&String::from_utf8_lossy(&quoted[..end]));
            rest = &quoted[end + 1..];
        } else {
            let (token, after_token) = split_token(value, false);
            decoded = String::from_utf8_lossy(token).into_owned();
            rest = after_token;
        }
        if name.eq_ignore_ascii_case(b"name") {
            headers.name = Some(decoded);
        } else if name.eq_ignore_ascii_case(b"filename") && (extended || !extended_filename) {
            // `filename*` supersedes `filename` in either order.
            headers.filename = Some(decoded);
            extended_filename = extended;
        }
    }
    if rest.is_empty() {
        Ok(())
    } else {
        Err(MALFORMED)
    }
}

/// Decode `value`, the UTF-8 value of an [extended parameter].
///
/// [extended parameter]: https://www.rfc-editor.org/rfc/rfc8187#section-3.2.1
fn decode_extended_value(value: &[u8]) -> Result<String, &'static str> {
    let mut fields = value.splitn(3, |&byte| byte == b'\'');
    let (Some(charset), Some(_language), Some(encoded)) =
        (fields.next(), fields.next(), fields.next())
    else {
        return Err("an extended parameter has no charset or language");
    };
    if !charset.eq_ignore_ascii_case(b"utf-8") {
        return Err("the charset of an extended parameter isn't UTF-8");
    }
    percent_encoding::percent_decode(encoded)
        .decode_utf8()
        .map(Cow::into_owned)
        .map_err(|_| "an extended parameter isn't valid UTF-8")
}

/// Undo the escaping of [`escape`].
fn unescape(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(index) = rest.find('%') {
        result.push_str(&rest[..index]);
        rest = &rest[index..];
        let unescaped = match rest.as_bytes().get(1..3) {
            Some(b"0A" | b"0a") => '\n',
            Some(b"0D" | b"0d") => '\r',
            Some(b"22") => '"',
            _ => {
                result.push('%');
                rest = &rest[1..];
                continue;
            }
        };
        result.push(unescaped);
        rest = &rest[3..];
    }
    result.push_str(rest);
    result
}

/// A `multipart/form-data` body under construction.
pub(crate) struct Serializer {
    boundary: String,
    body: Vec<u8>,
}

impl Serializer {
    /// An empty body with a new random boundary.
    pub(crate) fn new() -> Self {
        Self {
            boundary: format!("----formdata-{}", platform::random::uuid_v4()),
            body: Vec::new(),
        }
    }

    /// Append an entry whose value is the string `value`.
    pub(crate) fn append_text(&mut self, name: &str, value: &str) -> Result<(), TryReserveError> {
        let head = format!("{}\"\r\n\r\n", self.part_head(name));
        self.append(&[
            head.as_bytes(),
            normalize_newlines(value).as_bytes(),
            b"\r\n",
        ])
    }

    /// Append an entry whose value is a file.
    pub(crate) fn append_file(
        &mut self,
        name: &str,
        filename: &str,
        content_type: &str,
        bytes: &[u8],
    ) -> Result<(), TryReserveError> {
        let content_type = if content_type.is_empty() {
            "application/octet-stream"
        } else {
            content_type
        };
        let head = format!(
            "{}\"; filename=\"{}\"\r\nContent-Type: {content_type}\r\n\r\n",
            self.part_head(name),
            escape(filename)
        );
        self.append(&[head.as_bytes(), bytes, b"\r\n"])
    }

    /// End the body, and return it with its MIME type.
    pub(crate) fn finish(mut self) -> Result<(Vec<u8>, String), TryReserveError> {
        let end = format!("--{}--\r\n", self.boundary);
        self.append(&[end.as_bytes()])?;
        let content_type = format!("multipart/form-data; boundary={}", self.boundary);
        Ok((self.body, content_type))
    }

    /// The start of the part of an entry named `name`, up to the quote that ends the name.
    fn part_head(&self, name: &str) -> String {
        format!(
            "--{}\r\nContent-Disposition: form-data; name=\"{}",
            self.boundary,
            escape(&normalize_newlines(name))
        )
    }

    fn append(&mut self, pieces: &[&[u8]]) -> Result<(), TryReserveError> {
        self.body
            .try_reserve(pieces.iter().map(|piece| piece.len()).sum())?;
        for piece in pieces {
            self.body.extend_from_slice(piece);
        }
        Ok(())
    }
}

/// `value` with every CR that isn't followed by LF, and every LF that doesn't follow CR, replaced
/// with CRLF.
fn normalize_newlines(value: &str) -> Cow<'_, str> {
    if memchr::memchr2(b'\r', b'\n', value.as_bytes()).is_none() {
        return Cow::Borrowed(value);
    }
    let mut result = String::with_capacity(value.len() + 16);
    let mut chars = value.chars().peekable();
    while let Some(char) = chars.next() {
        match char {
            '\r' => {
                chars.next_if_eq(&'\n');
                result.push_str("\r\n");
            }
            '\n' => result.push_str("\r\n"),
            _ => result.push(char),
        }
    }
    Cow::Owned(result)
}

/// `value` with LF, CR and `"` percent-encoded, as names and file names are in a
/// `Content-Disposition` header.
fn escape(value: &str) -> Cow<'_, str> {
    if memchr::memchr3(b'\n', b'\r', b'"', value.as_bytes()).is_none() {
        return Cow::Borrowed(value);
    }
    let mut result = String::with_capacity(value.len() + 16);
    for char in value.chars() {
        match char {
            '\n' => result.push_str("%0A"),
            '\r' => result.push_str("%0D"),
            '"' => result.push_str("%22"),
            _ => result.push(char),
        }
    }
    Cow::Owned(result)
}
