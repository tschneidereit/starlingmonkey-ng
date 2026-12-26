// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Scenarios for `node:http` client requests of a serving runtime, which its HTTP client sends. They
//! run against both the native runtime and the p3 component.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;

use crate::debuggee::refusing_port;
use crate::{bind_local, request};

/// The script to serve, with Node.js compatibility.
pub const SCRIPT: &str = include_str!("node_http_client.mjs");

/// Run every scenario on the server on `port`, which serves [`SCRIPT`]. `wasm` tells whether it is
/// the component.
pub fn check(port: u16, wasm: bool) {
    let upstream = start_upstream();
    let refused = refusing_port();
    let target = |scenario: &str| {
        let upstream = match scenario {
            "refused" => refused.port,
            _ => upstream,
        };
        format!("/{scenario}?{upstream}")
    };
    let trailers = if wasm { r#"{"x-t":"1"}"# } else { "{}" };
    for (scenario, expected) in [
        // A header the host refuses is left out.
        (
            "whole",
            if wasm {
                "POST length 5 x-a 2 proxy false"
            } else {
                "POST length 5 x-a 2 proxy true"
            },
        ),
        ("bodiless", "DELETE length 0 x-a 0 proxy false"),
        ("streamed", "POST chunked 5 x-a 0 proxy false"),
        (
            "backpressure",
            "POST chunked 10485760 x-a 0 proxy false drained true written 40",
        ),
        ("duplex", "abc"),
        ("early", "early response 200, response close true"),
        (
            "close",
            "socket, finish, error ECONNRESET|socket hang up, close",
        ),
        (
            "cut",
            "socket, finish, response 200, aborted, close, response error ECONNRESET|aborted, \
             response close false",
        ),
        (
            "refused",
            "socket, finish, error ECONNREFUSED|connect ECONNREFUSED 127.0.0.1:PORT|connect|\
             127.0.0.1|port, close",
        ),
        (
            "lookup",
            "socket, finish, error ENOTFOUND|getaddrinfo ENOTFOUND missing.invalid|getaddrinfo|\
             missing.invalid, close",
        ),
        ("blocked", "socket, error no blocked.example, close"),
        ("trailers", &format!("body {trailers}")),
        (
            "timeout",
            "socket, finish, timeout, error ECONNRESET|socket hang up, close",
        ),
        (
            "signal",
            "socket, finish, error ABORT_ERR|The operation was aborted, close",
        ),
        ("continue", "POST length 2 x-a 0 proxy false true"),
        ("agent", "[[2,1],[0,0,2],true]"),
        ("observed", "passed"),
        ("secure", "encrypted true, error"),
    ] {
        let result = request(port, "GET", &target(scenario), "");
        let result = result.replace(&format!(":{}|", refused.port), ":PORT|");
        assert_eq!(result, expected, "{scenario}");
    }
    // The timeout of a request that isn't sent yet keeps the event loop of its handler running, so
    // the request times out while the server is idle. The host can send the second request to another
    // instance, which doesn't know the first.
    let mut timed_out = (0..5).map(|_| {
        assert_eq!(request(port, "GET", &target("unsent"), ""), "open");
        std::thread::sleep(std::time::Duration::from_millis(500));
        request(port, "GET", &target("unsent-timeout"), "")
    });
    let known = timed_out.find(|result| result != "another instance");
    assert_eq!(known.as_deref(), Some("in time"));
    let concurrent: Vec<_> = (0..4)
        .map(|_| {
            let target = target("shared");
            std::thread::spawn(move || request(port, "GET", &target, ""))
        })
        .collect();
    for result in concurrent {
        assert_eq!(result.join().unwrap(), "GET length 0 x-a 0 proxy false");
    }
}

/// An upstream whose response depends on the path of the request.
fn start_upstream() -> u16 {
    let (listener, port) = bind_local();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || respond(stream));
        }
    });
    port
}

/// Respond to the requests of a connection until it closes or a response closes it.
fn respond(mut stream: TcpStream) -> Option<()> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok().filter(|read| *read > 0)?;
        let mut parts = line.split(' ');
        let (method, path) = (parts.next()?.to_string(), parts.next()?.to_string());
        let mut headers = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).ok()?;
            let Some((name, value)) = line.trim().split_once(": ") else {
                break;
            };
            headers.push((name.to_ascii_lowercase(), value.to_string()));
        }
        let header = |name: &'static str| headers.iter().filter(move |(header, _)| header == name);
        let chunked = header("transfer-encoding").count() > 0;
        match path.as_str() {
            "/describe" => {
                let read = if chunked {
                    std::iter::from_fn(|| read_chunk(&mut reader))
                        .map(|chunk| chunk.len())
                        .sum()
                } else {
                    let length = header("content-length").next();
                    let length = length.map_or(0, |(_, length)| length.parse().unwrap());
                    reader.read_exact(&mut vec![0; length]).ok()?;
                    length
                };
                // Repeated headers can arrive on one line.
                let repeated: usize = header("x-a")
                    .map(|(_, value)| value.split(',').count())
                    .sum();
                let text = format!(
                    "{method} {} {read} x-a {repeated} proxy {}",
                    if chunked { "chunked" } else { "length" },
                    header("proxy-authorization").count() > 0,
                );
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", text.len());
                stream.write_all((head + &text).as_bytes()).ok()?;
            }
            "/duplex" => {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                    .ok()?;
                while let Some(chunk) = read_chunk(&mut reader) {
                    let text = String::from_utf8(chunk).unwrap();
                    let framed = format!("{:x}\r\n{text}\r\n", text.len());
                    stream.write_all(framed.as_bytes()).ok()?;
                }
                stream.write_all(b"0\r\n\r\n").ok()?;
            }
            // Drain the request, and send the body in parts.
            "/parts/length" | "/parts/chunked" => {
                let length = header("content-length").next()?.1.parse().ok()?;
                reader.read_exact(&mut vec![0; length]).ok()?;
                let chunked = path.ends_with("chunked");
                let part = "ab".repeat(50_000);
                let framing = if chunked {
                    "Transfer-Encoding: chunked"
                } else {
                    "Content-Length: 300000"
                };
                let head = format!("HTTP/1.1 200 OK\r\n{framing}\r\n\r\n");
                stream.write_all(head.as_bytes()).ok()?;
                for _ in 0..3 {
                    let framed = if chunked {
                        format!("{:x}\r\n{part}\r\n", part.len())
                    } else {
                        part.clone()
                    };
                    stream.write_all(framed.as_bytes()).ok()?;
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                if chunked {
                    stream.write_all(b"0\r\n\r\n").ok()?;
                }
            }
            "/early" => {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nearly")
                    .ok()?;
                while read_chunk(&mut reader).is_some() {}
            }
            "/close" => return None,
            "/cut" => {
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc")
                    .ok()?;
                return None;
            }
            "/trailers" => stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nTrailer: X-T\r\n\r\n\
                      4\r\nbody\r\n0\r\nX-T: 1\r\n\r\n",
                )
                .ok()?,
            // `/silent`: read until the client closes the connection.
            _ => {
                let _ = reader.read(&mut [0]);
                return None;
            }
        }
    }
}

/// Read a chunk of a chunked body, or `None` at its end.
fn read_chunk(reader: &mut BufReader<TcpStream>) -> Option<Vec<u8>> {
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let size = usize::from_str_radix(line.trim(), 16).ok()?;
    let mut chunk = vec![0; size + 2];
    reader.read_exact(&mut chunk).ok()?;
    chunk.truncate(size);
    (size > 0).then_some(chunk)
}
