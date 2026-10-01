// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

use std::io;

use super::*;

#[test]
fn written_messages_read_back() {
    let mut wire = Vec::new();
    write_message(&mut wire, r#"{"a":1}"#).unwrap();
    write_message(&mut wire, r#"{"b":"ü"}"#).unwrap();
    let mut reader = io::BufReader::new(&wire[..]);
    assert_eq!(
        read_message(&mut reader).unwrap().as_deref(),
        Some(r#"{"a":1}"#)
    );
    assert_eq!(
        read_message(&mut reader).unwrap().as_deref(),
        Some(r#"{"b":"ü"}"#)
    );
    assert_eq!(read_message(&mut reader).unwrap(), None);
}

#[test]
fn read_message_consumes_only_its_message() {
    let mut wire = Vec::new();
    write_message(&mut wire, r#"{"a":1}"#).unwrap();
    write_message(&mut wire, r#"{"b":2}"#).unwrap();
    let mut input = &wire[..];
    assert_eq!(
        read_message(&mut input).unwrap().as_deref(),
        Some(r#"{"a":1}"#)
    );
    let mut second = Vec::new();
    write_message(&mut second, r#"{"b":2}"#).unwrap();
    assert_eq!(input, &second[..]);
}

/// The result of `read_message` and of `Framer::next_message` for `wire`.
fn read_both(
    wire: &[u8],
) -> (
    io::Result<Option<String>>,
    Result<Option<String>, FrameError>,
) {
    let mut framer = Framer::default();
    framer.push(wire);
    (
        read_message(&mut io::BufReader::new(wire)),
        framer.next_message(),
    )
}

/// Assert that `read_message` and `Framer::next_message` both reject `wire` with `expected`, and
/// that the framer then ignores a well-formed message.
fn assert_both_reject_and_end(wire: &[u8], expected: FrameError) {
    assert!(expected.ends_input());
    let (read, _) = read_both(wire);
    let read = read.unwrap_err();
    assert_eq!(read.kind(), io::ErrorKind::InvalidData);
    assert_eq!(
        read.get_ref().and_then(|error| error.downcast_ref()),
        Some(&expected)
    );
    let mut framer = Framer::default();
    framer.push(wire);
    assert_eq!(framer.next_message(), Err(expected));
    framer.push(b"Content-Length: 2\r\n\r\n{}");
    assert_eq!(framer.next_message(), Ok(None));
    assert_eq!(framer.buffer.capacity(), 0);
}

#[test]
fn a_header_without_content_length_ends_the_input() {
    assert_both_reject_and_end(
        b"Content-Type: application/json\r\n\r\n{}",
        FrameError::MissingContentLength,
    );
}

#[test]
fn an_invalid_content_length_ends_the_input() {
    assert_both_reject_and_end(
        b"Content-Length: abc\r\n\r\n{}",
        FrameError::InvalidContentLength,
    );
}

#[test]
fn a_content_length_with_a_sign_ends_the_input() {
    assert_both_reject_and_end(
        b"Content-Length: +2\r\n\r\n{}",
        FrameError::InvalidContentLength,
    );
}

#[test]
fn the_content_length_name_is_matched_case_insensitively() {
    let (read, framed) = read_both(b"content-length: 2\r\n\r\n{}");
    assert_eq!(read.unwrap().as_deref(), Some("{}"));
    assert_eq!(framed.unwrap().as_deref(), Some("{}"));
}

#[test]
fn a_declared_length_over_the_maximum_ends_the_input() {
    let wire = format!("Content-Length: {}\r\n\r\n{{}}", MAX_CONTENT_LENGTH + 1);
    assert_both_reject_and_end(wire.as_bytes(), FrameError::ContentTooLong);
}

#[test]
fn an_http_request_ends_the_input() {
    let body = r#"{"seq":1,"type":"request","command":"evaluate"}"#;
    let wire = format!(
        "POST / HTTP/1.1\r\nHost: 127.0.0.1:9229\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    assert_both_reject_and_end(wire.as_bytes(), FrameError::MalformedHeader);
}

#[test]
fn a_header_line_without_a_field_name_ends_the_input() {
    assert_both_reject_and_end(
        b"Content-Length: 2\r\n: x\r\n\r\n{}",
        FrameError::MalformedHeader,
    );
    assert_both_reject_and_end(
        b"Content-Length: 2\r\nX Y: 1\r\n\r\n{}",
        FrameError::MalformedHeader,
    );
}

#[test]
fn a_header_that_is_not_utf8_ends_the_input() {
    assert_both_reject_and_end(
        b"Content-Length: 2\r\nX: \xff\r\n\r\n{}",
        FrameError::MalformedHeader,
    );
}

#[test]
fn the_largest_declared_length_with_a_short_body_fails_with_unexpected_eof() {
    let wire = format!("Content-Length: {MAX_CONTENT_LENGTH}\r\n\r\n{{}}");
    let mut reader = io::BufReader::new(wire.as_bytes());
    assert_eq!(
        read_message(&mut reader).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
}

#[test]
fn a_header_over_the_maximum_length_ends_the_input() {
    let line = format!("X: {}\r\n", "x".repeat(1000));
    let wire = line.repeat(MAX_HEADER_LENGTH / line.len() + 1);
    assert_both_reject_and_end(wire.as_bytes(), FrameError::HeaderTooLong);
}

#[test]
fn a_header_of_the_maximum_length_is_read() {
    let prefix = "Content-Length: 2\r\nX: ";
    let padding = "x".repeat(MAX_HEADER_LENGTH - prefix.len() - "\r\n\r\n".len());
    let wire = format!("{prefix}{padding}\r\n\r\n{{}}");
    let (read, framed) = read_both(wire.as_bytes());
    assert_eq!(read.unwrap().as_deref(), Some("{}"));
    assert_eq!(framed.unwrap().as_deref(), Some("{}"));
}

#[test]
fn framer_rejects_a_header_over_the_maximum_length_once_it_is_complete() {
    let mut framer = Framer::default();
    let line = b"X: 1\r\n";
    framer.push(&line.repeat(MAX_HEADER_LENGTH / line.len()));
    assert_eq!(framer.next_message(), Ok(None));
    framer.push(line);
    assert_eq!(framer.next_message(), Err(FrameError::HeaderTooLong));
}

#[test]
fn framer_skips_leading_blank_lines_and_accepts_bare_newlines() {
    let mut framer = Framer::default();
    framer.push(b"\r\n\nContent-Length: 2\n\n{}");
    assert_eq!(framer.next_message().unwrap().as_deref(), Some("{}"));
}

#[test]
fn a_body_that_is_not_utf8_is_discarded_and_the_next_message_is_read() {
    let wire = b"Content-Length: 1\r\n\r\n\xffContent-Length: 2\r\n\r\n{}";
    let mut framer = Framer::default();
    framer.push(wire);
    assert_eq!(framer.next_message(), Err(FrameError::NotUtf8));
    assert_eq!(framer.next_message().unwrap().as_deref(), Some("{}"));

    let mut reader = &wire[..];
    let error = read_message(&mut reader).unwrap_err();
    assert_eq!(
        error.get_ref().and_then(|error| error.downcast_ref()),
        Some(&FrameError::NotUtf8)
    );
    assert_eq!(read_message(&mut reader).unwrap().as_deref(), Some("{}"));
}

#[test]
fn framer_does_not_reserve_the_declared_length() {
    let mut framer = Framer::default();
    framer.push(format!("Content-Length: {MAX_CONTENT_LENGTH}\r\n\r\n{{}}").as_bytes());
    assert_eq!(framer.next_message().unwrap(), None);
    assert!(framer.buffer.capacity() < 1024);
}

#[test]
fn framer_keeps_a_body_made_of_line_breaks() {
    let body = "\r\n\r\n{}";
    let mut wire = Vec::new();
    write_message(&mut wire, body).unwrap();
    write_message(&mut wire, "{}").unwrap();
    for chunk_size in 1..=5 {
        let mut framer = Framer::default();
        let mut messages = Vec::new();
        for chunk in wire.chunks(chunk_size) {
            framer.push(chunk);
            while let Some(message) = framer.next_message().unwrap() {
                messages.push(message);
            }
        }
        assert_eq!(messages, [body, "{}"], "chunk size {chunk_size}");
    }
}

#[test]
fn framer_and_read_message_agree_on_header_terminators_and_ignore_other_headers() {
    for terminator in ["\n\n", "\r\n\n", "\n\r\n", "\r\n\r\n"] {
        let wire = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\n\
             Content-Length: 7{terminator}{{\"a\":1}}Content-Length: 2{terminator}{{}}"
        );
        let mut reader = io::BufReader::new(wire.as_bytes());
        let mut from_reader = Vec::new();
        while let Some(message) = read_message(&mut reader).unwrap() {
            from_reader.push(message);
        }
        let mut framer = Framer::default();
        framer.push(wire.as_bytes());
        let mut from_framer = Vec::new();
        while let Some(message) = framer.next_message().unwrap() {
            from_framer.push(message);
        }
        assert_eq!(from_reader, [r#"{"a":1}"#, "{}"], "{terminator:?}");
        assert_eq!(from_framer, from_reader, "{terminator:?}");
    }
}

#[test]
fn input_ending_inside_a_header_fails_with_unexpected_eof() {
    let wire = b"Content-Length: 2\r\n";
    let mut reader = io::BufReader::new(&wire[..]);
    assert_eq!(
        read_message(&mut reader).unwrap_err().kind(),
        io::ErrorKind::UnexpectedEof
    );
}
