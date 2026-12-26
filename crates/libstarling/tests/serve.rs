// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! End-to-end test of native serve mode: a script registers a `fetch` handler,
//! the runtime serves HTTP requests, and each is dispatched as a `fetch` event
//! whose `respondWith` reply is sent back.

#![cfg(not(target_arch = "wasm32"))]

mod common;

use common::{
    bind_local, dechunk, legacy_script, node_http_client, node_shared_socket, raw_request,
    raw_request_within, raw_response_within, read_one_response, read_until_eof, request,
    request_within, start_chunked_upstream, start_echo_upstream, start_endless_upstream,
    start_serve, start_serve_config, start_serve_on, start_serve_with, start_silent_upstream,
    start_upstream, ScriptDir, PATIENCE,
};
use libstarling::config::RuntimeConfig;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// Ask `path` until its response satisfies `settled`, and return the last one. See
/// [`common::eventually`].
fn eventually(port: u16, path: &str, settled: impl Fn(&str) -> bool) -> String {
    common::eventually(|| request(port, "GET", path, ""), settled)
}

#[test]
fn serve_dispatches_fetch_events() {
    // The handler echoes method + path + request body, responding via a promise (request.text()).
    // It reads the body off a clone and reports the signal state: `clone()` and `signal` must work
    // on an incoming request (both are backed by the signal `from_incoming` installs).
    let handler = r#"addEventListener('fetch', (event) => {
        const url = new URL(event.request.url);
        const clone = event.request.clone();
        event.respondWith(
            clone.text().then((body) =>
                new Response(event.request.method + ' ' + url.pathname + ' body=' + body
                    + ' aborted=' + event.request.signal.aborted)));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    // A GET (no body) and a POST (with a body) — exercises Request::from_incoming + request.text().
    assert_eq!(
        request(port, "GET", "/foo", ""),
        "GET /foo body= aborted=false"
    );
    assert_eq!(
        request(port, "POST", "/submit", "hello world"),
        "POST /submit body=hello world aborted=false"
    );

    // Two concurrent requests: each runs on its own event loop and must get exactly its own
    // response (no cross-request contamination).
    let a = std::thread::spawn(move || request(port, "GET", "/a", ""));
    let b = std::thread::spawn(move || request(port, "GET", "/b", ""));
    assert_eq!(a.join().unwrap(), "GET /a body= aborted=false");
    assert_eq!(b.join().unwrap(), "GET /b body= aborted=false");

    handle.stop();
}

/// An incoming body forwarded straight back out as an *outgoing request's* body, teed so the
/// handler reads it at the same time. Both halves have to see the whole upload: the bytes are
/// travelling from one connection to another while a second reader pulls on the same stream.
#[test]
fn serve_forwards_an_incoming_body_upstream_while_reading_it() {
    let upstream = start_echo_upstream();
    let handler = format!(
        r#"addEventListener('fetch', (event) => {{
            event.respondWith((async () => {{
                const [forward, inspect] = event.request.body.tee();
                const sent = fetch('http://127.0.0.1:{upstream}/', {{
                    method: 'POST',
                    body: forward,
                    duplex: 'half',
                }});
                let seen = '';
                const reader = inspect.getReader();
                const decoder = new TextDecoder();
                while (true) {{
                    const {{ done, value }} = await reader.read();
                    if (done) break;
                    seen += decoder.decode(value, {{ stream: true }});
                }}
                const echoed = await (await sent).text();
                return new Response('upstream=' + echoed + ' local=' + seen);
            }})());
        }})"#
    );
    let handle = start_serve(&handler);
    let port = handle.port();

    assert_eq!(
        request(port, "POST", "/", "payload bytes"),
        "upstream=payload bytes local=payload bytes"
    );

    handle.stop();
}

/// A handler may respond with a stream it goes on to fill once `respondWith` has been called. Every
/// incremental response takes that shape, where the work producing the body outlives the
/// call that promised it. The chunks written afterwards still have to reach the client.
#[test]
fn serve_streams_a_body_written_after_respond_with() {
    let handler = r#"addEventListener('fetch', async (event) => {
        const encoder = new TextEncoder();
        const body = new TransformStream({
            transform(chunk, controller) { controller.enqueue(encoder.encode(chunk)); }
        });
        const writer = body.writable.getWriter();
        // The response is committed here, with nothing in it yet.
        event.respondWith(new Response(body.readable));
        await writer.write('hello ');
        await writer.write('world');
        await writer.close();
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let body = request(port, "GET", "/", "");
    assert_eq!(dechunk(&body), "hello world", "got: {body}");

    handle.stop();
}

/// Several upstream bodies concatenated into one response: the handler holds more than one stream
/// open at a time and drains them in order, so a chunk of the second must not appear before the
/// first has ended.
#[test]
fn serve_concatenates_several_upstream_bodies() {
    let upstream = start_chunked_upstream(&["ab", "cd"]);
    let handler = format!(
        r#"addEventListener('fetch', (event) => {{
            event.respondWith((async () => {{
                const bodies = [];
                for (let i = 0; i < 3; i++) {{
                    bodies.push((await fetch('http://127.0.0.1:{upstream}/?n=' + i)).body);
                }}
                const out = new ReadableStream({{
                    async start(controller) {{
                        for (const body of bodies) {{
                            const reader = body.getReader();
                            while (true) {{
                                const {{ done, value }} = await reader.read();
                                if (done) break;
                                controller.enqueue(value);
                            }}
                        }}
                        controller.close();
                    }}
                }});
                return new Response(out);
            }})());
        }})"#
    );
    let handle = start_serve(&handler);
    let port = handle.port();

    let body = request(port, "GET", "/", "");
    assert_eq!(dechunk(&body), "abcdabcdabcd", "got: {body}");

    handle.stop();
}

#[test]
fn serve_proxies_via_fetch() {
    // The handler proxies each request to an upstream via `fetch` and replies with the result.
    // respondWith resolves from a `fetch` future, whose reaction must release the request loop's
    // interest on that loop. Two concurrent proxies must each get the upstream body, with no
    // cross-request contamination.
    let upstream = start_upstream("UPSTREAM-BODY");
    let handler = format!(
        "addEventListener('fetch', (e) => e.respondWith(fetch('http://127.0.0.1:{upstream}/')))"
    );
    let handle = start_serve(&handler);
    let port = handle.port();

    assert!(request(port, "GET", "/", "").contains("UPSTREAM-BODY"));

    let a = std::thread::spawn(move || request(port, "GET", "/a", ""));
    let b = std::thread::spawn(move || request(port, "GET", "/b", ""));
    assert!(a.join().unwrap().contains("UPSTREAM-BODY"));
    assert!(b.join().unwrap().contains("UPSTREAM-BODY"));

    handle.stop();
}

#[test]
fn serve_enforces_request_limits() {
    let handler = r#"addEventListener('fetch', (e) => e.respondWith(new Response('ok')))"#;
    let handle = start_serve(handler);
    let port = handle.port();

    // A Content-Length beyond the body cap is rejected up front, before anything is allocated
    // for it.
    let response = raw_request(
        port,
        b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 99999999999\r\nConnection: close\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 413"), "got: {response}");

    // An oversized request head (one huge header) is rejected, not buffered without bound. The
    // cap is approximate — a single read may overshoot it — so this is well past the default
    // 64 KiB rather than just over it.
    let mut huge = Vec::from(&b"GET / HTTP/1.1\r\nHost: x\r\nX-Big: "[..]);
    huge.extend(std::iter::repeat_n(b'a', 1024 * 1024));
    huge.extend_from_slice(b"\r\nConnection: close\r\n\r\n");
    let response = raw_request(port, &huge);
    assert!(response.starts_with("HTTP/1.1 431"), "got: {response}");

    // A malformed Content-Length is a 400, not silently treated as zero.
    let response = raw_request(
        port,
        b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: banana\r\nConnection: close\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 400"), "got: {response}");

    // The server survives all of the above and still serves.
    assert_eq!(request(port, "GET", "/", ""), "ok");

    handle.stop();
}

/// Request smuggling turns on two parties framing one message differently. Every way of stating a
/// body length ambiguously has to be refused outright rather than resolved to whichever
/// interpretation happens to be ours (RFC 9112 §6.3).
#[test]
fn serve_rejects_ambiguous_body_framing() {
    let handler = r#"addEventListener('fetch', (e) => e.respondWith(new Response('ok')))"#;
    let handle = start_serve(handler);
    let port = handle.port();

    // Two Content-Length headers: a front-end framing by the first and this server framing by the
    // second disagree about where the request ends, so the remainder is read as a second request.
    let response = raw_request(
        port,
        b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\nContent-Length: 41\r\n\
          Connection: close\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 400"), "got: {response}");

    // The same ambiguity inside one field.
    let response = raw_request(
        port,
        b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 0, 41\r\nConnection: close\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 400"), "got: {response}");

    // Transfer-Encoding with Content-Length: the classic pair, each party picking a different one.
    // The message is framed by the Transfer-Encoding and the connection is closed after the
    // response, so the request a Transfer-Encoding framing finds after the chunked body is never
    // served (RFC 9112 §6.3). A server that kept the connection open would answer it, or leave
    // `raw_request` waiting for an EOF that never comes.
    let response = raw_request(
        port,
        b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 40\r\nTransfer-Encoding: chunked\r\n\
          \r\n0\r\n\r\nGET /smuggled HTTP/1.1\r\nHost: x\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 200"), "got: {response}");
    assert_eq!(
        response.matches("HTTP/1.1 ").count(),
        1,
        "the smuggled request must not be served: {response}"
    );

    // A Transfer-Encoding whose final coding is not chunked doesn't delimit the body, so there is
    // no framing to fall back on.
    let response = raw_request(
        port,
        b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked, gzip\r\nConnection: close\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 400"), "got: {response}");

    // Repeated Transfer-Encoding fields are one list: `gzip` then `chunked` still ends in chunked,
    // so this one *is* framed and must be served rather than caught by the check above.
    let response = raw_request(
        port,
        b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: gzip\r\nTransfer-Encoding: chunked\r\n\
          Connection: close\r\n\r\n0\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 200"), "got: {response}");

    assert_eq!(request(port, "GET", "/", ""), "ok");

    handle.stop();
}

#[test]
fn serve_maps_invalid_status_to_500() {
    // A handler returning `Response.error()` — a network-error response with
    // status 0 — must not serialize the protocol-illegal status line
    // `HTTP/1.1 0`; the status is surfaced as a 500.
    let handler = r#"addEventListener('fetch', (e) => e.respondWith(Response.error()))"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let response = raw_request(
        port,
        b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 500"), "got: {response}");

    handle.stop();
}

#[test]
fn serve_decodes_a_chunked_request_body() {
    // A POST with Transfer-Encoding: chunked (no Content-Length) must have its
    // body decoded and delivered to the handler, not silently dropped.
    let handler = r#"addEventListener('fetch', (event) => {
        event.respondWith(event.request.text().then((body) => new Response('got:' + body)));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    // "hello world" as two chunks: "hello " (0x6) then "world" (0x5).
    let chunked = b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n6\r\nhello \r\n5\r\nworld\r\n0\r\n\r\n";
    let response = raw_request(port, chunked);
    assert!(response.contains("got:hello world"), "got: {response}");

    // Transfer-Encoding together with Content-Length is a smuggling vector: the message is framed
    // by the Transfer-Encoding, so the body is the empty chunked one and not the five bytes the
    // Content-Length claims. `serve_rejects_ambiguous_body_framing` covers what that leaves on the
    // connection.
    let smuggle = b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nContent-Length: 5\r\nConnection: close\r\n\r\n0\r\n\r\n";
    let response = raw_request(port, smuggle);
    assert!(response.contains("got:"), "got: {response}");
    assert!(!response.contains("got:hello"), "got: {response}");

    handle.stop();
}

/// A client that disconnects mid-body must not leave the streamed-body pump
/// running (or parked forever on the body channel): the pull counter settles,
/// the request's in-flight slot frees up, and the server keeps serving.
#[test]
fn client_disconnect_stops_a_streamed_body_pump() {
    let handler = r#"addEventListener('fetch', (event) => {
        const url = new URL(event.request.url);
        if (url.pathname === '/pulls') {
            event.respondWith(new Response(String(globalThis.pulls ?? 0)));
            return;
        }
        event.respondWith(new Response(new ReadableStream({
            pull(controller) {
                globalThis.pulls = (globalThis.pulls ?? 0) + 1;
                controller.enqueue(new Uint8Array(1024));
            }
        })));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    // Open the endless stream, read a little, and drop the connection.
    {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .write_all(b"GET /stream HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut buf = [0u8; 4096];
        let mut read = 0;
        while read < 16 * 1024 {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            read += n;
        }
        assert!(read > 0, "the stream should have produced body bytes");
    }

    // The pump must come to rest: the pull counter settles instead of growing
    // while nobody consumes the body. Wait for two equal readings in a row, then check that the
    // count stays put.
    let pulls = || -> u64 { request(port, "GET", "/pulls", "").parse().unwrap() };
    let deadline = std::time::Instant::now() + common::SETTLE_PATIENCE;
    let mut first = pulls();
    loop {
        std::thread::sleep(Duration::from_millis(50));
        let next = pulls();
        if next == first || std::time::Instant::now() >= deadline {
            break;
        }
        first = next;
    }
    std::thread::sleep(Duration::from_millis(250));
    let second = pulls();
    assert_eq!(
        first, second,
        "the body pump must stop after the client disconnects"
    );

    handle.stop();
}

/// Losing the client aborts the request's signal with an `AbortError` (`Create Fetch Event and
/// Dispatch` step 17.4.20, whose "terminated" here is the response write failing), and nothing
/// more. The abort tells a handler that the fetch it was serving is over, so it can drop work it
/// was doing for that client, such as an upstream fetch it passed the signal to. It must not touch
/// the event's lifetime work: `waitUntil` exists for exactly the things that outlive the response,
/// and telemetry a client never waited for is still telemetry that has to be sent.
///
/// The lifetime promise here deliberately ignores the signal, so the test would fail if the only
/// work that survived a disconnect were work waiting on the abort itself.
#[test]
fn a_client_disconnect_does_not_cancel_wait_until_work() {
    let handler = r#"globalThis.state = {};
    addEventListener('fetch', (event) => {
        if (new URL(event.request.url).pathname === '/check') {
            event.respondWith(new Response(JSON.stringify(globalThis.state)));
            return;
        }
        event.request.signal.addEventListener('abort', () => {
            globalThis.state.aborted = event.request.signal.reason.name;
        });
        // Stands in for telemetry: nothing to do with the client, and deliberately not wired to
        // the request's signal.
        event.waitUntil(new Promise((resolve) => setTimeout(() => {
            globalThis.state.telemetry = 'sent';
            resolve();
        }, 300)));
        // A body slow enough that the client can vanish part-way through it.
        const encoder = new TextEncoder();
        let n = 0;
        event.respondWith(new Response(new ReadableStream({
            async pull(controller) {
                await new Promise((r) => setTimeout(r, 50));
                controller.enqueue(encoder.encode('chunk' + (n++) + '\n'));
            }
        })));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    // Take the head and the first of the body, then vanish: the next write fails and the request's
    // signal is aborted.
    {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .write_all(b"GET /stream HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut buf = [0u8; 64];
        let read = stream.read(&mut buf).unwrap();
        assert!(read > 0, "the response should have started arriving");
    }

    // The 300ms lifetime promise settles after the disconnect, and the abort lands before it.
    let state = eventually(port, "/check", |state| {
        state.contains("\"telemetry\":\"sent\"")
    });
    assert!(
        state.contains("\"aborted\":\"AbortError\""),
        "losing the client must abort the request's signal: {state}"
    );
    assert!(
        state.contains("\"telemetry\":\"sent\""),
        "waitUntil work must still run after the client is gone: {state}"
    );

    handle.stop();
}

/// The response goes out as soon as the respondWith promise settles — per
/// Handle Fetch, waitUntil extends the event's lifetime, not the response —
/// and the waitUntil work still completes afterwards.
#[test]
fn wait_until_does_not_delay_the_response() {
    let handler = r#"addEventListener('fetch', (event) => {
        const url = new URL(event.request.url);
        if (url.pathname === '/check') {
            event.respondWith(new Response(String(globalThis.waitUntilDone ?? false)));
            return;
        }
        event.respondWith(new Response('hi'));
        event.waitUntil(new Promise((resolve) => setTimeout(() => {
            globalThis.waitUntilDone = true;
            resolve();
        }, 800)));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let started = std::time::Instant::now();
    assert_eq!(request(port, "GET", "/", ""), "hi");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_millis(700),
        "the response must not wait for waitUntil work (took {elapsed:?})"
    );

    // The waitUntil work still runs to completion after the response.
    assert_eq!(eventually(port, "/check", |seen| seen == "true"), "true");

    handle.stop();
}

/// The request body reaches the handler as it arrives, not once the whole
/// request has been received. The client sends the first chunk, waits for the
/// handler to echo it back, and only then sends the second — a server that
/// buffered the body before dispatching would deadlock here, since it would be
/// waiting for a chunk the client will not send until it sees a response.
#[test]
fn serve_streams_an_incoming_request_body() {
    let handler = r#"addEventListener('fetch', (event) => {
        const reader = event.request.body.getReader();
        event.respondWith(new Response(new ReadableStream({
            async pull(controller) {
                const { done, value } = await reader.read();
                if (done) {
                    controller.close();
                    return;
                }
                controller.enqueue(value);
            }
        })));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(
            b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
        )
        .unwrap();

    /// Read from `stream` until `body_so_far` contains `expected` past the response head.
    fn read_until(stream: &mut TcpStream, raw: &mut Vec<u8>, expected: &str) -> String {
        for _ in 0..200 {
            let body = String::from_utf8_lossy(raw)
                .split_once("\r\n\r\n")
                .map(|(_, body)| dechunk(body))
                .unwrap_or_default();
            if body.contains(expected) {
                return body;
            }
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).unwrap();
            assert_ne!(n, 0, "connection closed while waiting for {expected:?}");
            raw.extend_from_slice(&buf[..n]);
        }
        panic!("never received {expected:?}");
    }

    let mut raw = Vec::new();
    // First chunk: the echo must come back before the rest of the request is sent.
    stream.write_all(b"5\r\nfirst\r\n").unwrap();
    read_until(&mut stream, &mut raw, "first");

    // Only now send the second chunk and the terminator.
    stream.write_all(b"6\r\nsecond\r\n0\r\n\r\n").unwrap();
    let body = read_until(&mut stream, &mut raw, "second");
    assert_eq!(body, "firstsecond", "got: {body}");

    handle.stop();
}

/// A client that closes mid-body must not present the truncation to the handler
/// as a complete body: the request's stream errors, so `text()` rejects.
#[test]
fn serve_rejects_a_truncated_request_body() {
    let handler = r#"addEventListener('fetch', (event) => {
        event.respondWith(event.request.text().then(
            (body) => new Response('complete:' + body),
            () => new Response('truncated'),
        ));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    // Declare ten bytes, send four, then close the sending side.
    stream
        .write_all(
            b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 10\r\nConnection: close\r\n\r\nfour",
        )
        .unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.contains("truncated"), "got: {response}");

    handle.stop();
}

/// A trailer section longer than the head's own field-count budget ends the read with the
/// terminating empty line still unread, so what arrived is not the whole message. Reporting it as a
/// complete body would hand the handler a request that broke the server's limits — the head rejects
/// the same overrun outright.
#[test]
fn serve_rejects_an_over_budget_trailer_section() {
    let handler = r#"addEventListener('fetch', (event) => {
        event.respondWith(event.request.text().then(
            (body) => new Response('complete:' + body),
            () => new Response('rejected'),
        ));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let mut request = Vec::from(
        &b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
           5\r\nhello\r\n0\r\n"[..],
    );
    for i in 0..200 {
        request.extend_from_slice(format!("X-Trailer-{i}: v\r\n").as_bytes());
    }
    request.extend_from_slice(b"\r\n");
    let response = raw_request(port, &request);
    assert!(response.contains("rejected"), "got: {response}");

    // A trailer section within the budget still ends the body cleanly.
    let response = raw_request(
        port,
        b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
          5\r\nhello\r\n0\r\nX-Trailer: v\r\n\r\n",
    );
    assert!(response.contains("complete:hello"), "got: {response}");

    handle.stop();
}

/// `respondWith` step 10.2.1 copies the response when the promise settles, so the client gets the
/// response as the handler passed it, not whatever the handler edited it into afterwards. The
/// `handled` reaction is a window where author code runs after the settle and before the head
/// reaches the wire.
#[test]
fn a_response_edited_after_it_was_answered_with_goes_out_as_it_was() {
    let handler = r#"addEventListener('fetch', (e) => {
        const response = new Response('body', { headers: { 'x-answered': 'yes' } });
        e.handled.then(() => {
            response.headers.set('x-late', 'yes');
            response.headers.delete('x-answered');
        });
        e.respondWith(response);
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let response = raw_request(
        port,
        b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    let head = response.to_lowercase();
    assert!(head.contains("x-answered: yes"), "got: {response}");
    assert!(!head.contains("x-late"), "got: {response}");

    handle.stop();
}

/// RFC 9112 §3.2: more than one `Host` field is a 400. A front-end that routes by the first and a
/// server that reads the last disagree about who the request was addressed to — the routing twin of
/// the `Content-Length` ambiguity next door.
#[test]
fn serve_rejects_a_second_host_header() {
    let handler = r#"addEventListener('fetch', (e) => e.respondWith(new Response(new URL(e.request.url).host)))"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let response = raw_request(
        port,
        b"GET / HTTP/1.1\r\nHost: first.example\r\nHost: second.example\r\nConnection: close\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 400"), "got: {response}");

    // One Host still routes as before.
    let response = raw_request(
        port,
        b"GET / HTTP/1.1\r\nHost: only.example\r\nConnection: close\r\n\r\n",
    );
    assert!(response.contains("only.example"), "got: {response}");

    handle.stop();
}

/// An incoming request body used directly as the response body is handed to the
/// wire without being pumped through JS (the incoming→outgoing shortcut), which
/// applies because the incoming body is a host body rather than bytes.
#[test]
fn serve_pipes_an_incoming_request_body_to_the_response() {
    let handler = r#"addEventListener('fetch', (event) => {
        event.respondWith(new Response(event.request.body));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello world")
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| dechunk(body))
        .unwrap_or_default();
    assert_eq!(body, "hello world", "got: {response}");

    handle.stop();
}

/// A chunked body's length is not known until it ends, so the size cap can only
/// be applied as it grows: the body errors mid-stream (the handler's read
/// rejects) rather than being refused with a 413 before dispatch, as a declared
/// over-cap `Content-Length` still is.
#[test]
fn serve_caps_a_chunked_request_body_mid_stream() {
    let handler = r#"addEventListener('fetch', (event) => {
        event.respondWith(event.request.text().then(
            (body) => new Response('complete:' + body.length),
            () => new Response('too large'),
        ));
    })"#;
    const CAP: usize = 64 * 1024;
    let handle = serve_with_limits(handler, "--max-request-body-bytes 64KiB");
    let port = handle.port();

    // Whole, well-formed chunked bodies, terminating chunk included, so the upload never stalls
    // and only the cap can reject one. A stalled upload rejects the handler's read too, and would
    // pass an assertion on the rejection alone.
    let over = upload_chunked(port, CAP + 1);
    assert!(over.contains("too large"), "got: {over}");

    // One byte less is delivered whole, so the cap rejected the body above rather than its
    // framing.
    let under = upload_chunked(port, CAP);
    assert!(under.contains(&format!("complete:{CAP}")), "got: {under}");

    handle.stop();
}

/// `POST` a `size`-byte chunked body in a single chunk and return the whole response.
///
/// The server may reject the body and close mid-upload, so a write that fails is part of the
/// outcome rather than an error.
fn upload_chunked(port: u16, size: usize) -> String {
    let mut raw = Vec::from(
        &b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"[..],
    );
    raw.extend_from_slice(format!("{size:x}\r\n").as_bytes());
    raw.extend(std::iter::repeat_n(b'a', size));
    raw.extend_from_slice(b"\r\n0\r\n\r\n");

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let _ = stream.write_all(&raw);
    // Both outcomes response and close at once, so a wait anywhere near this long has already
    // failed. Shorter than `PATIENCE` so that reporting it does not cost the suite that long.
    let response = read_until_eof(&mut stream, Duration::from_secs(10)).unwrap_or_default();
    String::from_utf8_lossy(&response).into_owned()
}

/// A chunk-size line that never terminates must not make the server buffer it
/// without bound: it is cut off and the body errors, rather than growing a buffer
/// for as long as the client keeps sending.
#[test]
fn serve_caps_a_chunked_framing_line() {
    let handler = r#"addEventListener('fetch', (event) => {
        event.respondWith(event.request.text().then(
            (body) => new Response('complete:' + body.length),
            () => new Response('bad framing'),
        ));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(b"POST / HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n")
        .unwrap();
    // A chunk-size line of endless extensions, with no terminating newline.
    let mut line = Vec::from(&b"1;"[..]);
    line.extend(std::iter::repeat_n(b'a', 16 * 1024));
    stream.write_all(&line).unwrap();
    let mut response = String::new();
    let _ = stream.read_to_string(&mut response);
    assert!(response.contains("bad framing"), "got: {response}");

    handle.stop();
}

/// Cloning an incoming request materializes its host body into a stream and tees
/// it, so both halves read the same bytes — the path a handler takes to read an
/// upload twice.
#[test]
fn serve_clones_an_incoming_request_body() {
    let handler = r#"addEventListener('fetch', (event) => {
        const copy = event.request.clone();
        event.respondWith(Promise.all([event.request.text(), copy.text()])
            .then(([a, b]) => new Response(a + '|' + b)));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    assert_eq!(
        request(port, "POST", "/", "payload"),
        "payload|payload",
        "both halves of the tee must see the body"
    );

    handle.stop();
}

/// Under `--serve-isolated` the content script is re-evaluated per request, so waiting for it to
/// finish evaluating is per-request work too. Two requests, because the point is that every one of
/// them waits, not just the first.
#[test]
fn an_isolated_request_waits_for_the_scripts_top_level_await() {
    let dir = ScriptDir::new(&[(
        "entry.mjs",
        r#"await new Promise((resolve) => setTimeout(resolve, 50));
        addEventListener('fetch', (event) => {
            const url = new URL(event.request.url);
            event.respondWith(new Response('async-handler' + url.pathname));
        });
        "#,
    )]);

    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("entry.mjs"),
        serve_isolated: true,
        ..Default::default()
    });
    let port = handle.port();

    assert_eq!(request(port, "GET", "/a", ""), "async-handler/a");
    assert_eq!(request(port, "GET", "/b", ""), "async-handler/b");

    handle.stop();
}

/// `FetchEvent.handled` is one promise for the event's lifetime — a WebIDL promise attribute
/// returns the same object every time — and it reports how the request ended: resolved once a
/// `Response` is on its way, rejected when the handler failed to produce one.
#[test]
fn fetch_event_handled_reports_the_outcome() {
    let handler = r#"addEventListener('fetch', (event) => {
        const url = new URL(event.request.url);
        if (url.pathname === '/check') {
            // Taken rather than read, so each case below reads its own outcome instead of
            // whichever one the case before it left behind.
            event.respondWith(new Response(globalThis.state ?? 'never settled'));
            globalThis.state = undefined;
            return;
        }
        const identical = event.handled === event.handled;
        event.handled.then(
            () => { globalThis.state = 'resolved,same=' + identical; },
            (e) => { globalThis.state = 'rejected:' + e.name + ',same=' + identical; });
        if (url.pathname === '/responds') {
            event.respondWith(new Response('ok'));
        } else if (url.pathname === '/rejects') {
            event.respondWith(Promise.reject(new Error('no response for you')));
        } else if (url.pathname === '/invalid') {
            event.respondWith(Promise.resolve('a string is not a Response'));
        }
        // /silent falls through without calling respondWith at all.
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    // `handled` settles as the request's outcome becomes final, and its reactions run while the
    // loop is drained afterwards, so ask until they have recorded something.
    let recorded = || eventually(port, "/check", |state| state != "never settled");
    let settled = |path: &str| {
        request(port, "GET", path, "");
        recorded()
    };

    assert_eq!(request(port, "GET", "/responds", ""), "ok");
    assert_eq!(recorded(), "resolved,same=true");

    // A respondWith whose promise rejects is a network error, and `handled` reports it as one.
    assert_eq!(settled("/rejects"), "rejected:NetworkError,same=true");

    // A promise that settles with something that is not a `Response` is the same outcome, reached
    // through the `respond-with error flag` rather than a rejection.
    assert_eq!(settled("/invalid"), "rejected:NetworkError,same=true");

    // So is never responding at all. A browser resolves this one, having fallen back to the
    // network; there is no network here, and the client got a 500.
    assert_eq!(settled("/silent"), "rejected:NetworkError,same=true");

    handle.stop();
}

/// `waitUntil` may only extend an event that is still `active`: during dispatch, or while an
/// earlier lifetime promise is still pending. Once the event is over there is nothing left to
/// extend, since the request has been served, so it throws rather than silently doing nothing.
#[test]
fn wait_until_throws_once_the_event_is_over() {
    let handler = r#"addEventListener('fetch', (event) => {
        const url = new URL(event.request.url);
        if (url.pathname === '/check') {
            event.respondWith(new Response(globalThis.late ?? 'never ran'));
            return;
        }
        // During dispatch the event is active, so this is allowed.
        let during = 'allowed';
        try { event.waitUntil(Promise.resolve()); } catch (e) { during = e.name; }
        // A body left open for a moment keeps the loop running past the response without
        // extending the event — only waitUntil does that, and the one above has settled — which
        // is what gives the timer below something to run in.
        event.respondWith(new Response(new ReadableStream({
            start(c) {
                c.enqueue(new TextEncoder().encode('during=' + during));
                setTimeout(() => {
                    try {
                        event.waitUntil(Promise.resolve());
                        globalThis.late = 'allowed';
                    } catch (e) {
                        globalThis.late = e.name;
                    }
                    c.close();
                }, 20);
            }
        })));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    assert_eq!(dechunk(&request(port, "GET", "/", "")), "during=allowed");
    // The timer runs while the request's loop is drained after its response.
    assert_eq!(
        eventually(port, "/check", |late| late != "never ran"),
        "InvalidStateError"
    );

    handle.stop();
}

/// The other half of `active`: a pending lifetime promise keeps the event extendable even after
/// dispatch has finished, so `waitUntil` from a later task is allowed as long as an earlier one is
/// still outstanding. This is what distinguishes a real pending-promise count from one that is
/// never incremented — without the count, the case above would still throw for the wrong reason.
#[test]
fn wait_until_is_allowed_while_an_earlier_one_is_pending() {
    let handler = r#"addEventListener('fetch', (event) => {
        const url = new URL(event.request.url);
        if (url.pathname === '/check') {
            event.respondWith(new Response(globalThis.second ?? 'never ran'));
            return;
        }
        let releaseFirst;
        event.waitUntil(new Promise((resolve) => { releaseFirst = resolve; }));
        event.respondWith(new Response('ok'));
        setTimeout(() => {
            // Dispatch is long over, but the first waitUntil promise is still pending, so the
            // event is still active and this must be allowed.
            try {
                event.waitUntil(Promise.resolve());
                globalThis.second = 'allowed';
            } catch (e) {
                globalThis.second = e.name;
            }
            releaseFirst();
        }, 20);
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    assert_eq!(request(port, "GET", "/", ""), "ok");
    assert_eq!(
        eventually(port, "/check", |second| second != "never ran"),
        "allowed"
    );

    handle.stop();
}

/// A module's top-level `await` need not be settled by the time the server starts: a script may
/// leave one waiting on something only a request can provide. Startup has to stop waiting for it
/// (or the server would never accept, and the request that would settle it could never arrive), and
/// the rest of the module still has to run once it does settle.
#[test]
fn a_top_level_await_settled_by_a_request_resumes_the_script() {
    let dir = ScriptDir::new(&[(
        "entry.mjs",
        r#"let release;
        const gate = new Promise((resolve) => { release = resolve; });
        addEventListener('fetch', (event) => {
            if (new URL(event.request.url).pathname === '/check') {
                event.respondWith(new Response(globalThis.resumed ? 'resumed' : 'still waiting'));
                return;
            }
            release();
            event.respondWith(new Response('released'));
        });
        await gate;
        globalThis.resumed = true;
        "#,
    )]);

    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("entry.mjs"),
        ..Default::default()
    });
    let port = handle.port();

    // The server accepts even though the module's evaluation is still suspended.
    assert_eq!(request(port, "GET", "/", ""), "released");
    // And once the request settles it, the script picks up where it left off.
    assert_eq!(
        eventually(port, "/check", |state| state == "resumed"),
        "resumed"
    );

    handle.stop();
}

/// What the wire's headers look like from JS: a field that arrived in mixed case is found by any
/// casing, the incoming set is immutable (it describes what was received, which nothing can change
/// after the fact), and headers put on the response come back out with `set-cookie` kept as
/// separate fields while everything else combines.
#[test]
fn serve_exposes_incoming_headers_and_keeps_them_immutable() {
    let handler = r#"addEventListener('fetch', (event) => {
        const incoming = event.request.headers;
        let immutable = 'mutable';
        try {
            incoming.delete('user-agent');
        } catch (e) {
            immutable = e.constructor.name;
        }
        const response = new Response('ok', {
            headers: [
                ['x-seen', incoming.get('EXAMPLE-HEADER') ?? 'missing'],
                ['x-agent', incoming.get('User-Agent') ?? 'missing'],
                ['x-immutable', immutable],
            ],
        });
        response.headers.append('set-cookie', 'A');
        response.headers.append('set-cookie', 'B');
        response.headers.append('another', 'A');
        response.headers.append('another', 'B');
        event.respondWith(response);
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let response = raw_request(
        port,
        b"GET / HTTP/1.1\r\nHost: x\r\neXample-hEader: Header Value\r\nUser-Agent: test-agent\r\n\
          Connection: close\r\n\r\n",
    );

    // Read back through the response, so casing on the wire is asserted too.
    assert!(
        response.contains("x-seen: Header Value"),
        "a mixed-case field must be found by any casing: {response}"
    );
    assert!(response.contains("x-agent: test-agent"), "got: {response}");
    assert!(
        response.contains("x-immutable: TypeError"),
        "an incoming request's headers must not be mutable: {response}"
    );
    // `set-cookie` must stay one field per cookie: combining two cookies into one field changes
    // what they mean. Other repeats may go out either as separate fields or as one comma list —
    // RFC 9110 §5.2 makes those equivalent, and this server sends them separately — but both
    // values have to survive.
    assert_eq!(
        response.matches("set-cookie: ").count(),
        2,
        "each cookie needs a field of its own: {response}"
    );
    assert!(response.contains("set-cookie: A"), "got: {response}");
    assert!(response.contains("set-cookie: B"), "got: {response}");
    assert!(
        response.contains("another: A, B")
            || (response.contains("another: A") && response.contains("another: B")),
        "both values of a repeated header must reach the client: {response}"
    );

    handle.stop();
}

/// A handler that throws instead of responding gets a 500 rather than a hung
/// connection or an empty 200 — the exception is reported and the request ends.
#[test]
fn a_throwing_handler_is_answered_with_500() {
    let handler = r#"addEventListener('fetch', () => {
        throw new Error('handler blew up');
    });
    addEventListener('fetch', (event) => {
        // A later listener still runs, and its response is the one that counts.
        if (new URL(event.request.url).pathname === '/ok') {
            event.respondWith(new Response('recovered'));
        }
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let response = raw_request(
        port,
        b"GET /boom HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 500"), "got: {response}");

    // The throw does not take the dispatch down: a listener after it still gets the event.
    assert_eq!(request(port, "GET", "/ok", ""), "recovered");

    handle.stop();
}

/// A handler can hand back a `ReadableStream` it then never feeds or closes. Nothing can complete
/// that body — the stream's pending read is not work the event loop can run, so the loop finishes
/// with the body still open — and waiting on it would hang the connection for good and leak its
/// in-flight slot. The server has to end the request instead, and without the terminating chunk, so
/// the client sees a truncated response rather than a complete-looking empty one.
#[test]
fn an_abandoned_response_body_does_not_hang_the_connection() {
    let handler = r#"addEventListener('fetch', (event) => {
        const url = new URL(event.request.url);
        if (url.pathname === '/ok') {
            event.respondWith(new Response('still serving'));
            return;
        }
        event.respondWith(new Response(new ReadableStream({
            start(_c) { /* never enqueues, never closes */ }
        })));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    // The connection has to close on its own; `request` reads to EOF, so it would hang otherwise.
    let started = std::time::Instant::now();
    let response = raw_request(
        port,
        b"GET /abandoned HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "an abandoned body must not hold the connection open (took {elapsed:?})"
    );
    assert!(response.starts_with("HTTP/1.1 200"), "got: {response}");
    assert!(
        !response.ends_with("0\r\n\r\n"),
        "a body that never completed must not be terminated as if it had: {response:?}"
    );

    // And the slot is back: the server still serves.
    assert_eq!(request(port, "GET", "/ok", ""), "still serving");

    handle.stop();
}

/// The same, on a server that handles one request at a time — where a leaked slot does not merely
/// cost a connection, it wedges the server for good.
#[test]
fn an_abandoned_response_body_does_not_wedge_an_isolated_server() {
    let handler = r#"addEventListener('fetch', (event) => {
        const url = new URL(event.request.url);
        if (url.pathname === '/ok') {
            event.respondWith(new Response('still serving'));
            return;
        }
        event.respondWith(new Response(new ReadableStream({ start(_c) {} })));
    })"#;
    let handle = start_serve_with(handler, true);
    let port = handle.port();

    raw_request(
        port,
        b"GET /abandoned HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(request(port, "GET", "/ok", ""), "still serving");

    handle.stop();
}

/// A streamed response's head must reach the client when it is ready, not when the first chunk is.
/// A handler that streams may take a while to produce anything — an upstream that thinks first, an
/// event stream that is idle — and the status and headers are what the client acts on meanwhile.
#[test]
fn a_streamed_response_sends_its_head_before_the_first_chunk() {
    let handler = r#"addEventListener('fetch', (event) => {
        const stream = new ReadableStream({
            start(c) {
                setTimeout(() => {
                    c.enqueue(new TextEncoder().encode('late'));
                    c.close();
                }, 700);
            }
        });
        event.respondWith(new Response(stream, { headers: { 'x-marker': 'early' } }));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let started = std::time::Instant::now();

    // Read just enough to have seen the head, and time how long that took.
    let mut buf = [0u8; 256];
    let read = stream.read(&mut buf).unwrap();
    let elapsed = started.elapsed();
    let head = String::from_utf8_lossy(&buf[..read]).to_string();

    assert!(head.starts_with("HTTP/1.1 200"), "got: {head}");
    assert!(head.contains("x-marker: early"), "got: {head}");
    assert!(
        elapsed < Duration::from_millis(500),
        "the head must not wait for the first chunk (took {elapsed:?})"
    );

    handle.stop();
}

/// A `setInterval` in a shared-global script is background work that has to keep running, such as a
/// cache refresh or a metrics flush. The server has to reach the accept loop despite it, and keep
/// driving the script's loop between requests. Waiting for the startup loop to complete never
/// returns, so the server would bind and then serve nothing.
#[test]
fn a_repeating_timer_keeps_running_between_requests() {
    let handler = r#"globalThis.ticks = 0;
    setInterval(() => { globalThis.ticks += 1; }, 20);
    addEventListener('fetch', (event) => {
        event.respondWith(new Response('ticks=' + globalThis.ticks));
    });"#;
    let handle = start_serve(handler);
    let port = handle.port();

    // Nothing has driven the interval yet beyond startup.
    let first = ticks_at(port, "/");

    // Idle time with no requests at all: the interval has to fire on its own.
    std::thread::sleep(Duration::from_millis(500));
    let second = ticks_at(port, "/");

    assert!(
        second > first,
        "the interval must fire while the server idles (went {first} -> {second})"
    );

    handle.stop();
}

/// The number after `ticks=` in the response to a request for `path` on `port`.
fn ticks_at(port: u16, path: &str) -> u32 {
    request(port, "GET", path, "")
        .strip_prefix("ticks=")
        .and_then(|n| n.parse().ok())
        .expect("a tick count")
}

/// A request handler that clears a `setInterval` the script's top level started stops it, although
/// the interval runs on the script's event loop rather than the request's.
#[test]
fn a_request_clears_a_top_level_interval() {
    let handler = r#"globalThis.ticks = 0;
    const interval = setInterval(() => { globalThis.ticks += 1; }, 20);
    addEventListener('fetch', (event) => {
        if (event.request.url.endsWith('/clear')) clearInterval(interval);
        event.respondWith(new Response('ticks=' + globalThis.ticks));
    });"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let cleared = ticks_at(port, "/clear");
    std::thread::sleep(Duration::from_millis(300));
    let later = ticks_at(port, "/");
    assert_eq!(cleared, later, "the cleared interval kept firing");

    handle.stop();
}

/// A zero-delay `setInterval` is always ready to run again, so driving the script's loop to
/// completion would pin the thread and the server would never accept anything. It has to keep
/// serving regardless.
#[test]
fn a_zero_delay_repeating_timer_does_not_starve_the_server() {
    let handler = r#"globalThis.ticks = 0;
    setInterval(() => { globalThis.ticks += 1; }, 0);
    addEventListener('fetch', (event) => {
        event.respondWith(new Response('ticks=' + globalThis.ticks));
    });"#;
    let handle = start_serve(handler);
    let port = handle.port();

    // Three requests in a row: each has to be served while the timer keeps re-arming.
    for _ in 0..3 {
        let body = request(port, "GET", "/", "");
        assert!(body.starts_with("ticks="), "got: {body}");
    }

    handle.stop();
}

/// The same for an isolated server, where the script — and so its `setInterval` — is re-evaluated
/// per request: the timer must not hang each request's own startup either.
#[test]
fn a_repeating_timer_does_not_prevent_serving_isolated_requests() {
    let handler = r#"setInterval(() => {}, 20);
    addEventListener('fetch', (event) => {
        event.respondWith(new Response('served'));
    });"#;
    let handle = start_serve_with(handler, true);
    let port = handle.port();

    assert_eq!(request(port, "GET", "/", ""), "served");
    assert_eq!(request(port, "GET", "/", ""), "served");

    handle.stop();
}

/// A streamed response body must not be held open by `waitUntil` work either. The body's pump runs
/// on the request's loop, so the write has to drive that loop — but only for as long as the body
/// needs it, or the client is kept waiting on an open connection for lifetime work it has no
/// interest in (every response is `Connection: close`, so a client reading to EOF waits exactly
/// that long).
#[test]
fn wait_until_does_not_delay_a_streamed_response() {
    let handler = r#"addEventListener('fetch', (event) => {
        const stream = new ReadableStream({
            start(c) {
                c.enqueue(new TextEncoder().encode('streamed body'));
                c.close();
            }
        });
        event.respondWith(new Response(stream));
        event.waitUntil(new Promise((resolve) => setTimeout(resolve, 1500)));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let started = std::time::Instant::now();
    let body = request(port, "GET", "/", "");
    let elapsed = started.elapsed();
    assert_eq!(dechunk(&body), "streamed body", "got: {body}");
    assert!(
        elapsed < Duration::from_millis(1000),
        "a streamed response must not wait for waitUntil work (took {elapsed:?})"
    );

    handle.stop();
}

/// Isolation has to reach through `import`, not just the entry script. Module objects are cached
/// per path, and the cached one belongs to the global it was evaluated in — so without clearing
/// that cache the second request links against the first request's modules: their top-level code
/// never runs again in the new global (the `fetch` handler it registers is simply absent, responding
/// 500), and the state they hold outlives the request that made it.
#[test]
fn isolated_requests_re_evaluate_imported_modules() {
    let dir = ScriptDir::new(&[
        ("entry.mjs", "import './handler.mjs';\n"),
        (
            "handler.mjs",
            r#"let count = 0;
        addEventListener('fetch', (event) => {
            count += 1;
            event.respondWith(new Response('count=' + count));
        });
        "#,
        ),
    ]);

    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("entry.mjs"),
        serve_isolated: true,
        ..Default::default()
    });
    let port = handle.port();

    // `count=1` twice: the handler is registered afresh for the second request (a cached module
    // would leave it unregistered), and the module's own state starts over with it.
    assert_eq!(request(port, "GET", "/", ""), "count=1");
    assert_eq!(request(port, "GET", "/", ""), "count=1");

    handle.stop();
}

/// Each isolated request gets a global of its own: what one request leaves on `globalThis` is not
/// there for the next, and a top-level `const` does not collide with the one before it.
#[test]
fn isolated_requests_do_not_share_global_state() {
    let handler = r#"const perRequest = 'fresh';
    addEventListener('fetch', (event) => {
        const seen = globalThis.leaked === undefined ? 'none' : globalThis.leaked;
        globalThis.leaked = 'from-a-previous-request';
        event.respondWith(new Response(perRequest + ',' + seen));
    });"#;
    let handle = start_serve_with(handler, true);
    let port = handle.port();

    // A shared global would serve `fresh,from-a-previous-request` the second time, and would not
    // reach the second request at all, since re-evaluating `const perRequest` would throw.
    assert_eq!(request(port, "GET", "/", ""), "fresh,none");
    assert_eq!(request(port, "GET", "/", ""), "fresh,none");

    handle.stop();
}

/// Startup waits for the script's own completion, including a top-level `await` that is itself
/// waiting on a timer. Nothing is registered until that await resolves, so a server that
/// dispatched before it would answer the first request with a 500.
#[test]
fn startup_waits_for_a_top_level_await_on_a_timer() {
    let dir = ScriptDir::new(&[(
        "entry.mjs",
        r#"await new Promise((resolve) => setTimeout(resolve, 400));
        addEventListener('fetch', (event) => event.respondWith(new Response('after-await')));
        "#,
    )]);

    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("entry.mjs"),
        ..Default::default()
    });
    let port = handle.port();

    assert_eq!(request(port, "GET", "/", ""), "after-await");

    handle.stop();
}

/// Startup also waits for a listener added by an `async` function that the top level calls without
/// awaiting it. The interval doesn't keep startup waiting.
#[test]
fn startup_waits_for_a_listener_added_by_an_async_function() {
    let script = r#"
        async function main() {
            await new Promise((resolve) => setTimeout(resolve, 100));
            addEventListener('fetch', (event) => event.respondWith(new Response('late')));
        }
        setInterval(() => {}, 5);
        main();
    "#;
    for isolated in [false, true] {
        let handle = start_serve_with(script, isolated);
        assert_eq!(request(handle.port(), "GET", "/", ""), "late", "{isolated}");
        handle.stop();
    }
}

/// With `--node-compat`, an application that listens once an `async` function finished can still
/// load modules synchronously until then.
#[test]
fn startup_waits_for_a_node_server_that_listens_late() {
    let dir = ScriptDir::new(&[
        ("late.cjs", "module.exports = 'loaded late';"),
        (
            "entry.cjs",
            r#"
            const http = require('http');
            async function main() {
                await require('fs').promises.readFile(__filename);
                const body = require('./' + 'late.cjs');
                http.createServer((req, res) => res.end(body)).listen(0);
            }
            main();
            "#,
        ),
    ]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("entry.cjs"),
        node_compat: true,
        ..Default::default()
    });
    assert_eq!(request(handle.port(), "GET", "/", ""), "loaded late");
    handle.stop();
}

/// Only `waitUntil` extends a fetch event's lifetime. A timer the handler leaves behind is not
/// lifetime work, so the request ends without it and the callback never runs — the reason
/// `waitUntil` exists, and why a timer is no way to keep work alive past a response.
#[test]
fn a_bare_timer_does_not_extend_the_event_lifetime() {
    let handler = r#"addEventListener('fetch', (event) => {
        const url = new URL(event.request.url);
        if (url.pathname === '/check') {
            event.respondWith(new Response(globalThis.ran ?? 'never ran'));
            return;
        }
        setTimeout(() => { globalThis.ran = 'ran'; }, 100);
        event.respondWith(new Response('answered'));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    assert_eq!(request(port, "GET", "/", ""), "answered");
    // Well past the timer's delay: it went with the request's loop rather than firing.
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(request(port, "GET", "/check", ""), "never ran");

    handle.stop();
}

/// A request that ends before its `MessagePort` message is delivered doesn't keep the port from
/// delivering the messages of later requests.
#[test]
fn an_abandoned_port_message_does_not_delay_later_requests() {
    let handler = r#"const { port1, port2 } = new MessageChannel();
    const pending = new Map();
    port1.onmessage = ({ data }) => port1.postMessage(data);
    port2.onmessage = ({ data }) => pending.get(data)?.(new Response(data));
    addEventListener('fetch', (event) => {
        const { pathname } = new URL(event.request.url);
        const echoed = new Promise((resolve) => pending.set(pathname, resolve));
        port2.postMessage(pathname);
        event.respondWith(pathname === '/fire' ? new Response('fired') : echoed);
    });"#;
    let handle = start_serve(handler);
    let port = handle.port();

    for (path, expected) in [("/a", "/a"), ("/fire", "fired"), ("/b", "/b"), ("/c", "/c")] {
        assert_eq!(
            request_within(port, path, Duration::from_secs(5)).as_deref(),
            Some(expected)
        );
    }

    handle.stop();
}

/// The same for a `fetch` the handler starts and never awaits: in flight is not the same as
/// extending the event, so the request does not wait for it. Isolated mode serves one request at
/// a time, which is what makes the slot being held (or not) observable.
#[test]
fn an_unawaited_fetch_does_not_extend_the_event_lifetime() {
    let upstream = start_silent_upstream();
    let handler = format!(
        r#"addEventListener('fetch', (event) => {{
            fetch('http://127.0.0.1:{upstream}/');
            event.respondWith(new Response('answered'));
        }})"#
    );
    let handle = start_serve_with(&handler, true);
    let port = handle.port();

    assert_eq!(request(port, "GET", "/", ""), "answered");
    // The upstream never responds, so a request that waited for it would hold isolated mode's
    // single slot and leave this one queued behind it for good.
    assert_eq!(
        request_within(port, "/", Duration::from_secs(5)).as_deref(),
        Some("answered"),
        "the second request should not queue behind the first's abandoned fetch"
    );

    handle.stop();
}

/// An interval-fed stream — the shape of server-sent events, a ticker, any periodic push — runs
/// until the handler closes it, repeating timers and all, and arrives whole.
#[test]
fn an_interval_driven_stream_is_served_to_completion() {
    let handler = r#"addEventListener('fetch', (event) => {
        let ticks = 0;
        event.respondWith(new Response(new ReadableStream({
            start(c) {
                const id = setInterval(() => {
                    c.enqueue(new TextEncoder().encode('tick ' + ++ticks + ' '));
                    if (ticks === 5) {
                        clearInterval(id);
                        c.close();
                    }
                }, 50);
            },
        })));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let body = request(port, "GET", "/", "");
    assert_eq!(dechunk(&body), "tick 1 tick 2 tick 3 tick 4 tick 5 ");

    handle.stop();
}

/// `--response-body-timeout` truncates a body the handler never finishes: the connection closes
/// *without* the last-chunk terminator, so the client sees the truncation (RFC 9112 §7.1) instead
/// of waiting forever on a response that looks like it is still coming.
///
/// Truncating the body ends the request's fetch (step 17.4.20 again), which reaches the handler
/// through `request.signal` as a `TimeoutError`. The phases are independent windows: `waitUntil`
/// work gets its own full `--waituntil-timeout`, counted from the response being over, not
/// whatever the body left of it. Here the lifetime work runs for longer than the body's window and
/// still finishes.
#[test]
fn a_response_body_timeout_truncates_a_body_that_never_ends() {
    let handler = r#"let aborted = 'not-aborted';
    let lifetime = 'lifetime-work-did-not-finish';
    addEventListener('fetch', (event) => {
        const path = new URL(event.request.url).pathname;
        if (path === '/observed') {
            event.respondWith(new Response(aborted + ' ' + lifetime));
            return;
        }
        const signal = event.request.signal;
        signal.addEventListener('abort', () => { aborted = 'aborted:' + signal.reason.name; });
        event.waitUntil(new Promise((resolve) => setTimeout(() => {
            lifetime = 'lifetime-work-finished';
            resolve();
        }, 600)));
        event.respondWith(new Response(new ReadableStream({
            start(c) { setInterval(() => c.enqueue(new TextEncoder().encode('tick ')), 50); },
        })));
    });"#;
    let handle = start_serve_config(RuntimeConfig {
        response_body_timeout: Some(Duration::from_millis(300)),
        // The bound only has to clear the lifetime work, with room for a loaded machine.
        waituntil_timeout: Some(Duration::from_secs(20)),
        ..legacy_script(handler)
    });
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(b"GET /stream HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let response = read_until_eof(&mut stream, Duration::from_secs(8))
        .expect("the timeout should close the connection, not leave it streaming");
    let response = String::from_utf8_lossy(&response);
    assert!(
        response.contains("tick "),
        "the body should have started flowing before the cut, got: {response}"
    );
    assert!(
        !response.ends_with("0\r\n\r\n"),
        "a cut body must not carry the complete-body terminator, got: {response}"
    );

    assert_eq!(
        eventually(port, "/observed", |seen| {
            seen.starts_with("aborted:") && seen.ends_with("-finished")
        }),
        "aborted:TimeoutError lifetime-work-finished"
    );

    handle.stop();
}

/// A client too slow to accept the response is bounded the same way as a handler too slow to
/// produce it: `--response-body-timeout` is wall clock over the send, backpressure included, so a
/// peer that stops reading cannot hold the request's slot forever.
#[test]
fn a_response_body_timeout_truncates_a_response_the_client_will_not_read() {
    const BODY_BYTES: usize = 16 * 1024 * 1024;
    let handler = format!(
        "addEventListener('fetch', (event) => \
             event.respondWith(new Response(new Uint8Array({BODY_BYTES}))));"
    );
    let handle = start_serve_config(RuntimeConfig {
        response_body_timeout: Some(Duration::from_millis(250)),
        ..legacy_script(&handler)
    });
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    // Read nothing while the timeout runs out, so the socket buffers fill and the server's write
    // parks. Only then start reading: what was buffered arrives, and the connection then ends.
    std::thread::sleep(Duration::from_millis(1000));
    let response = read_until_eof(&mut stream, Duration::from_secs(8))
        .expect("the timeout should close the connection under an unread response");
    assert!(
        response.len() < BODY_BYTES,
        "the cut must land well short of the full body, got {} bytes",
        response.len()
    );

    handle.stop();
}

/// A proxied upstream body that never ends is bounded too. `respondWith(fetch(…))` hands the
/// upstream response straight through, so its body reaches the wire as a *host* body — a different
/// send path from a JS `ReadableStream`, and one where no JS runs per chunk at all.
#[test]
fn a_response_body_timeout_truncates_an_endless_proxied_body() {
    let upstream = start_endless_upstream(Duration::from_millis(50));
    let handler = format!(
        "addEventListener('fetch', (event) => \
             event.respondWith(fetch('http://127.0.0.1:{upstream}/')));"
    );
    let handle = start_serve_config(RuntimeConfig {
        response_body_timeout: Some(Duration::from_millis(300)),
        ..legacy_script(&handler)
    });
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let response = read_until_eof(&mut stream, Duration::from_secs(8))
        .expect("the timeout should close the connection on a proxied body that never ends");
    let response = String::from_utf8_lossy(&response);
    assert!(
        response.contains("tick "),
        "the proxied body should have started flowing, got: {response}"
    );
    assert!(
        !response.ends_with("0\r\n\r\n"),
        "a cut body must not carry the complete-body terminator, got: {response}"
    );

    handle.stop();
}

/// `--end-to-end-timeout` reaches the phases the per-phase flags were not set for. With no
/// `--response-body-timeout` at all, it truncates a body that never ends.
#[test]
fn an_end_to_end_timeout_truncates_a_streaming_body() {
    let handler = r#"addEventListener('fetch', (event) => {
        event.respondWith(new Response(new ReadableStream({
            start(c) { setInterval(() => c.enqueue(new TextEncoder().encode('tick ')), 50); },
        })));
    })"#;
    let handle = start_serve_config(RuntimeConfig {
        end_to_end_timeout: Some(Duration::from_millis(300)),
        ..legacy_script(handler)
    });
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let response = read_until_eof(&mut stream, Duration::from_secs(8))
        .expect("the deadline should close the connection, not leave it streaming");
    assert!(
        !String::from_utf8_lossy(&response).ends_with("0\r\n\r\n"),
        "a cut body must not carry the complete-body terminator"
    );

    handle.stop();
}

/// With no `--dispatch-timeout`, `--end-to-end-timeout` is the bound on a `respondWith` that never
/// settles: the deadline covers every phase, whether or not its own flag was given.
#[test]
fn an_end_to_end_timeout_answers_a_never_settling_dispatch() {
    let handler = "addEventListener('fetch', (e) => e.respondWith(new Promise(() => {})));";
    let handle = start_serve_config(RuntimeConfig {
        end_to_end_timeout: Some(Duration::from_millis(250)),
        ..legacy_script(handler)
    });
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let response = read_until_eof(&mut stream, Duration::from_secs(8))
        .expect("the deadline should answer the request, not hang it");
    assert!(
        String::from_utf8_lossy(&response).contains("500"),
        "an abandoned dispatch answers 500"
    );

    handle.stop();
}

/// The deadline also ends a request's leftover lifetime work: a never-settling `waitUntil`
/// keeps the request's loop alive, and whatever repeating timers it carries tick on — until
/// `--end-to-end-timeout` drops the loop, work and all.
#[test]
fn an_end_to_end_timeout_stops_leftover_lifetime_work() {
    let handler = r#"addEventListener('fetch', (event) => {
        const path = new URL(event.request.url).pathname;
        if (path === '/ticks') {
            event.respondWith(new Response(String(globalThis.ticks)));
            return;
        }
        globalThis.ticks = 0;
        setInterval(() => { globalThis.ticks += 1; }, 20);
        event.waitUntil(new Promise(() => {}));
        event.respondWith(new Response('started'));
    });"#;
    let handle = start_serve_config(RuntimeConfig {
        end_to_end_timeout: Some(Duration::from_millis(300)),
        ..legacy_script(handler)
    });
    let port = handle.port();

    assert_eq!(request(port, "GET", "/", ""), "started");
    // Well past the deadline, the interval must have stopped: two samples with a gap between
    // them read the same count.
    std::thread::sleep(Duration::from_millis(700));
    let first = request(port, "GET", "/ticks", "");
    std::thread::sleep(Duration::from_millis(300));
    let second = request(port, "GET", "/ticks", "");
    // A frozen counter only means the deadline stopped the work if the work was running in the
    // first place: an interval that never ticked at all would read the same twice too.
    assert!(
        first.parse::<u32>().is_ok_and(|ticks| ticks > 0),
        "the interval should have ticked before the deadline, read: {first}"
    );
    assert_eq!(
        first, second,
        "the request's loop should have been dropped at the deadline"
    );

    handle.stop();
}

/// In isolated mode the content script runs per request, so its startup is request work too:
/// `--end-to-end-timeout` bounds a startup that dawdles, sending a 500 rather than making every
/// request wait it out. The script awaits a timer before registering its listener, so the 500
/// cannot come from a script that finished without one.
#[test]
fn an_end_to_end_timeout_bounds_isolated_startup() {
    let handler = r#"await new Promise((resolve) => setTimeout(resolve, 5000));
    addEventListener('fetch', (e) => e.respondWith(new Response('late')));"#;
    let deadline = Duration::from_millis(250);
    let handle = start_serve_config(RuntimeConfig {
        eval_script: Some(handler.to_string()),
        serve_isolated: true,
        end_to_end_timeout: Some(deadline),
        ..Default::default()
    });
    let port = handle.port();

    let started = std::time::Instant::now();
    assert_eq!(request(port, "GET", "/", ""), "Internal Server Error");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= deadline && elapsed < Duration::from_secs(4),
        "the deadline should cut startup short, not wait for it (took {elapsed:?})"
    );

    handle.stop();
}

/// A script that registers no `fetch` listener can never serve anything, so the server reports
/// that and exits rather than binding a port that responds to every request with a 500. An interval
/// doesn't delay that.
#[test]
fn a_script_with_no_fetch_listener_refuses_to_serve() {
    libstarling::register_builtins();
    let config = legacy_script("setInterval(() => {}, 5);");
    let error = libstarling::serve_native::serve_with_shutdown(config, bind_local().0, async {})
        .unwrap_err();
    assert!(
        error.contains("fetch"),
        "the error should name what is missing, got: {error}"
    );
}

/// A top-level `await` that rejects after the script registered its listener fails startup with
/// the rejection, rather than serving from a script that did not finish.
#[test]
fn a_late_top_level_rejection_refuses_to_serve() {
    libstarling::register_builtins();
    let config = RuntimeConfig {
        eval_script: Some(
            "addEventListener('fetch', (event) => event.respondWith(new Response('served')));\n\
             await new Promise((resolve) => setTimeout(resolve, 10));\n\
             throw new Error('late configuration failure');"
                .to_string(),
        ),
        ..Default::default()
    };
    let error = libstarling::serve_native::serve_with_shutdown(config, bind_local().0, async {})
        .unwrap_err();
    assert!(error.contains("late configuration failure"), "got: {error}");
}

/// With `--serve-isolated`, a classic script loads the builtin modules of each request's own
/// global.
#[test]
fn isolated_classic_scripts_load_builtin_modules_per_request() {
    let handler = r#"const path = process.getBuiltinModule('node:path');
    addEventListener('fetch', (event) => {
        const { join } = process.getBuiltinModule('node:path');
        event.respondWith(new Response(join('a', 'b') + (join === path.join)));
    });"#;
    let handle = start_serve_config(RuntimeConfig {
        node_compat: true,
        serve_isolated: true,
        ..legacy_script(handler)
    });
    let port = handle.port();

    assert_eq!(request(port, "GET", "/", ""), "a/btrue");
    assert_eq!(request(port, "GET", "/", ""), "a/btrue");

    handle.stop();
}

/// An isolated server running `cleanup` as the callback of a `FinalizationRegistry` with a dead
/// target. Each request grows the GC heap by more than the 32 MiB at which the next request
/// starts with a full GC, and responds with `node:path`'s `join('a', 'b')` after a timer.
fn start_isolated_with_cleanup(cleanup: &str) -> common::ServeHandle {
    let handler = format!(
        r#"const path = process.getBuiltinModule('node:path');
        const registry = new FinalizationRegistry(() => {{ {cleanup} }});
        addEventListener('fetch', (event) => {{
            globalThis.retained = Array.from({{ length: 1000000 }}, () => ({{}}));
            (() => {{ registry.register({{}}, 0); }})();
            event.respondWith(new Promise((resolve) => setTimeout(() => {{
                resolve(new Response(path.join('a', 'b')));
            }}, 5)));
        }});"#
    );
    start_serve_config(RuntimeConfig {
        node_compat: true,
        serve_isolated: true,
        ..legacy_script(&handler)
    })
}

/// With `--serve-isolated`, the `FinalizationRegistry` cleanup that the full GC at the start of a
/// request queues for the previous request's registry does not run during the new request, so a
/// timer it sets is not queued on the new request's event loop.
#[test]
fn isolated_finalization_cleanups_stay_in_their_request() {
    let handle = start_isolated_with_cleanup("setTimeout(() => {}, 0);");
    let port = handle.port();

    for _ in 0..3 {
        assert_eq!(request(port, "GET", "/", ""), "a/b");
    }

    handle.stop();
}

/// If a client disconnects before the response, or while the response body has no chunk to send, the
/// request's signal is aborted.
#[test]
fn a_client_disconnect_aborts_the_request() {
    let handler = r#"const seen = [];
    addEventListener('fetch', (event) => {
        const { pathname } = new URL(event.request.url);
        if (pathname === '/seen') {
            event.respondWith(new Response(seen.sort().join()));
            return;
        }
        seen.push(`got ${pathname}`);
        event.request.signal.addEventListener('abort', () => seen.push(`abort ${pathname}`));
        setInterval(() => {}, 1000);
        event.respondWith(pathname === '/dispatch' ? new Promise(() => {}) : new Response(
            new ReadableStream({
                start(controller) { controller.enqueue(new Uint8Array(1)); },
            }),
        ));
    });"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .write_all(b"GET /dispatch HTTP/1.1\r\nHost: a.test\r\n\r\n")
        .unwrap();
    let dispatched = "got /dispatch";
    assert_eq!(
        eventually(port, "/seen", |seen| seen == dispatched),
        dispatched
    );
    drop(client);
    let mut client = TcpStream::connect(("127.0.0.1", port)).unwrap();
    client
        .write_all(b"GET /body HTTP/1.1\r\nHost: a.test\r\n\r\n")
        .unwrap();
    client.read_exact(&mut [0u8; 32]).unwrap();
    drop(client);

    let expected = "abort /body,abort /dispatch,got /body,got /dispatch";
    assert_eq!(eventually(port, "/seen", |seen| seen == expected), expected);

    handle.stop();
}

/// With `--serve-isolated`, the previous request's `FinalizationRegistry` cleanup does not load a
/// builtin module during the new request, whose global's module objects the module registry holds
/// then.
#[test]
fn isolated_finalization_cleanups_do_not_load_the_next_requests_modules() {
    let handle = start_isolated_with_cleanup("process.getBuiltinModule('node:path');");
    let port = handle.port();

    for _ in 0..3 {
        assert_eq!(request(port, "GET", "/", ""), "a/b");
    }

    handle.stop();
}

/// An isolated server whose requests each end with a job that fails without a pending exception,
/// followed by the queued job `leftover`. Responds with `served`.
fn start_isolated_with_leftover_job(leftover: &str) -> common::ServeHandle {
    let handler = format!(
        r#"addEventListener('fetch', (event) => {{
            event.respondWith(new Promise((resolve) => setTimeout(() => {{
                resolve(new Response('served'));
            }}, 5)));
            event.waitUntil(new Promise((resolve) => setTimeout(() => {{
                setTimeout(resolve, 0);
                setTimeout(() => {{
                    Promise.resolve().then(stop);
                    Promise.resolve().then(() => {{ {leftover} }});
                }}, 0);
                // Both timers have expired when the event loop takes its next step, which ends
                // the request.
                for (const end = Date.now() + 10; Date.now() < end;);
            }}, 10)));
        }});"#
    );
    let config = RuntimeConfig {
        node_compat: true,
        serve_isolated: true,
        ..legacy_script(&handler)
    };
    common::start_serve_registering(common::bind_local().0, config, || {
        libstarling::runtime::register_global_initializer(|scope, global| {
            let stop = js::Function::new_callback(
                scope,
                c"stop",
                0,
                |scope, _, _| {
                    Err(js::error::ThrowException::throw(
                        js::context::Terminate,
                        scope,
                    ))
                },
                (),
            )
            .expect("a function");
            global.set_property(scope, c"stop", stop).expect("stop");
        });
    })
}

/// With `--serve-isolated`, a job that a request leaves queued does not run during the next
/// request, so a timer it sets is not queued on that request's event loop.
#[test]
fn isolated_leftover_jobs_do_not_run_in_the_next_request() {
    let handle = start_isolated_with_leftover_job("setTimeout(() => {}, 0);");
    let port = handle.port();

    for _ in 0..3 {
        assert_eq!(request(port, "GET", "/", ""), "served");
    }

    handle.stop();
}

/// With `--serve-isolated`, a rejection by a job that a request leaves queued is not reported to
/// the next request's `process`.
#[test]
fn isolated_leftover_rejections_are_not_reported_in_the_next_request() {
    let handle =
        start_isolated_with_leftover_job("Promise.reject(new Error('left over from a request'));");
    let port = handle.port();

    for _ in 0..3 {
        assert_eq!(request(port, "GET", "/", ""), "served");
    }

    handle.stop();
}

/// With `--serve-isolated`, a request whose global can't be set up gets a 500, and the server
/// keeps serving.
#[test]
fn an_isolated_request_whose_global_fails_gets_a_500() {
    let config = RuntimeConfig {
        serve_isolated: true,
        ..legacy_script(
            "addEventListener('fetch', (event) => event.respondWith(new Response('served')));",
        )
    };
    // The first global is the default global, and the second one is the first request's.
    let handle = common::start_serve_registering(common::bind_local().0, config, || {
        libstarling::runtime::register_global_initializer(|scope, _| {
            static GLOBALS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if GLOBALS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                let _ = js::error::throw_type_error(scope, c"no such builtin");
            }
        });
    });
    let port = handle.port();

    assert_eq!(request(port, "GET", "/", ""), "Internal Server Error");
    assert_eq!(request(port, "GET", "/", ""), "served");

    handle.stop();
}

/// With `--serve-isolated`, a top-level `await` that rejects after the script registered its
/// listener fails the request whose evaluation it belongs to, which gets a 500.
#[test]
fn an_isolated_late_top_level_rejection_fails_the_request() {
    let handle = start_serve_config(RuntimeConfig {
        eval_script: Some(
            "addEventListener('fetch', (event) => event.respondWith(new Response('served')));\n\
                 await new Promise((resolve) => setTimeout(resolve, 10));\n\
                 throw new Error('late configuration failure');"
                .to_string(),
        ),
        serve_isolated: true,
        ..Default::default()
    });
    let port = handle.port();

    assert_eq!(request(port, "GET", "/", ""), "Internal Server Error");
    assert_eq!(request(port, "GET", "/", ""), "Internal Server Error");

    handle.stop();
}

/// The server refuses to start with a phase timeout longer than `--end-to-end-timeout`, rather
/// than quietly serving with a window that the deadline never lets a phase use.
#[test]
fn a_contradictory_timeout_config_refuses_to_serve() {
    libstarling::register_builtins();
    let config = RuntimeConfig {
        end_to_end_timeout: Some(Duration::from_secs(5)),
        waituntil_timeout: Some(Duration::from_secs(6)),
        ..legacy_script("addEventListener('fetch', () => {});")
    };
    let error = libstarling::serve_native::serve_with_shutdown(config, bind_local().0, async {})
        .unwrap_err();
    assert!(
        error.contains("--waituntil-timeout") && error.contains("--end-to-end-timeout"),
        "got: {error}"
    );
}

/// `--dispatch-timeout` bounds a `respondWith` that never settles, answering it with a 500. Without
/// one, which is the default, the request waits for as long as the handler takes.
///
/// Answering a timed-out request has to release its slot too, or one such request costs a slot for
/// the whole `--waituntil-timeout` window — and with none configured, which is the default, costs
/// it permanently. `--serve-isolated` gives the server a single slot, so the follow-up request only
/// gets served if the first one let go.
#[test]
fn a_dispatch_timeout_frees_the_slot_it_held() {
    let handler = r#"addEventListener('fetch', (e) => {
        if (new URL(e.request.url).pathname === '/ok') { e.respondWith(new Response('ok')); return; }
        e.respondWith(new Promise(() => {}));
    });"#;
    let handle = start_serve_config(RuntimeConfig {
        serve_isolated: true,
        dispatch_timeout: Some(Duration::from_millis(250)),
        ..legacy_script(handler)
    });
    let port = handle.port();

    assert_eq!(request(port, "GET", "/hang", ""), "Internal Server Error");
    assert_eq!(
        request_within(port, "/ok", Duration::from_secs(10)).as_deref(),
        Some("ok"),
        "the timed-out request never released the server's only in-flight slot"
    );

    handle.stop();
}

/// Every body source a `Response` can be built from, and the `Content-Type` each implies —
/// WPT `resources/fetch-event-respond-with-custom-response-worker.js`. `Blob` and `FormData` are
/// not implemented here, so the list is what this runtime actually has.
///
/// One server, one request per source: what is under test is the body-to-wire conversion, and a
/// source that silently produced an empty body would otherwise go unnoticed.
#[test]
fn serve_delivers_every_body_source() {
    let handler = r#"
        const sources = {
            '/string': () => new Response('plain text'),
            '/buffer': () => new Response(new TextEncoder().encode('from a view').buffer),
            '/view': () => new Response(new TextEncoder().encode('from a view')),
            '/search-params': () => new Response(new URLSearchParams({ a: '1', b: '2' })),
            '/null': () => new Response(null),
        };
        addEventListener('fetch', (event) => {
            const make = sources[new URL(event.request.url).pathname];
            event.respondWith(make ? make() : new Response('no such source', { status: 404 }));
        });
    "#;
    let handle = start_serve(handler);
    let port = handle.port();

    for (path, expected_body, expected_type) in [
        ("/string", "plain text", "text/plain;charset=UTF-8"),
        ("/buffer", "from a view", ""),
        ("/view", "from a view", ""),
        (
            "/search-params",
            "a=1&b=2",
            "application/x-www-form-urlencoded;charset=UTF-8",
        ),
        ("/null", "", ""),
    ] {
        let response = raw_request(
            port,
            format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes(),
        );
        let (head, body) = response
            .split_once("\r\n\r\n")
            .expect("a complete response");
        assert_eq!(body, expected_body, "body for {path}, full: {response}");
        if expected_type.is_empty() {
            assert!(
                !head.to_lowercase().contains("content-type:"),
                "a body with no type must not get one for {path}: {head}"
            );
        } else {
            assert!(
                head.to_lowercase()
                    .contains(&format!("content-type: {}", expected_type.to_lowercase())),
                "content-type for {path}: {head}"
            );
        }
    }

    handle.stop();
}

/// A `waitUntil` promise that rejects must not disturb the response: the two are separate
/// lifetimes, and the client has already been served. WPT covers the rejection path through the
/// install/activate events; here the response is what has to survive it.
#[test]
fn a_rejected_wait_until_does_not_break_the_response() {
    let handler = r#"addEventListener('fetch', (event) => {
        event.waitUntil(Promise.reject(new Error('waitUntil failed')));
        event.respondWith(new Response('answered anyway'));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    assert_eq!(request(port, "GET", "/", ""), "answered anyway");

    handle.stop();
}

/// A zero-length chunk in a response stream is not a terminator: it carries no bytes and the
/// chunks around it still have to arrive, in order. WPT
/// `resources/fetch-event-respond-with-readable-stream-chunk-worker.js` enqueues an empty chunk
/// first for exactly this reason.
#[test]
fn serve_streams_an_empty_chunk_without_ending_the_body() {
    let handler = r#"addEventListener('fetch', (event) => {
        const encoder = new TextEncoder();
        event.respondWith(new Response(new ReadableStream({
            start(c) {
                c.enqueue(new Uint8Array(0));
                c.enqueue(encoder.encode('chunk one '));
                c.enqueue(new Uint8Array(0));
                c.enqueue(encoder.encode('chunk two'));
                c.close();
            },
        })));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let body = request(port, "GET", "/", "");
    assert_eq!(
        dechunk(&body),
        "chunk one chunk two",
        "an empty chunk must neither truncate the body nor corrupt framing: {body}"
    );

    handle.stop();
}

/// A handler's own `Content-Length` does not decide the framing of content already in memory: the
/// server sends the length the body actually has. A streamed body has no length until it is
/// produced, so there the declaration does frame it — see
/// [`serve_frames_a_streamed_body_by_its_declared_content_length`].
///
/// This is a deliberate divergence from WPT `xhr-content-length.https.window.js`, which asserts a
/// browser hands the page whatever the service worker wrote — an over-long, bogus or duplicated
/// `Content-Length` included. There the response goes to a page; here it goes on the wire, where a
/// declared length that contradicts the body is a framing error: `Content-Length: 10000` on five
/// bytes leaves the client waiting for 9995 that never come.
#[test]
fn serve_frames_a_response_by_its_body_not_the_handlers_content_length() {
    let handler = r#"addEventListener('fetch', (event) => {
        event.respondWith(new Response('short', { headers: { 'content-length': '10000' } }));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let response = raw_request(
        port,
        b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    let (head, body) = response
        .split_once("\r\n\r\n")
        .expect("a complete response");
    assert_eq!(body, "short", "got: {response}");
    assert!(
        head.to_lowercase().contains("content-length: 5"),
        "the wire length must describe the body, not the handler's header: {head}"
    );
    assert!(
        !head.contains("10000"),
        "the handler's own length must not reach the wire: {head}"
    );

    handle.stop();
}

/// A streamed body's length is not knowable before it is produced, so a handler that declares one
/// frames its own response by it. The server then holds the body to that length: content past it
/// never goes out, and a body that ends under it leaves the response truncated and the connection
/// unusable, which is what a client needs to see rather than a short body that looks complete.
///
/// A declaration that is not a single `1*DIGIT` is refused, and the response falls back to chunked.
#[test]
fn serve_frames_a_streamed_body_by_its_declared_content_length() {
    let handler = r#"
        function stream(parts) {
            return new ReadableStream({
                start(c) {
                    for (const part of parts) c.enqueue(new TextEncoder().encode(part));
                    c.close();
                },
            });
        }
        const cases = {
            // More content than it declared: the excess never reaches the wire.
            '/longer': () => new Response(stream(['abcde', 'XXXXX']), {
                headers: { 'content-length': '5' },
            }),
            // Less: the response is truncated and the connection cannot carry another request.
            '/shorter': () => new Response(stream(['ab']), {
                headers: { 'content-length': '5' },
            }),
            // Not a single number, so nothing frames the response but chunked.
            '/bogus': () => new Response(stream(['abcde']), {
                headers: { 'content-length': 'test' },
            }),
        };
        addEventListener('fetch', (event) => {
            const make = cases[new URL(event.request.url).pathname];
            event.respondWith(make());
        });
    "#;
    let handle = start_serve(handler);
    let port = handle.port();

    let response = raw_request(
        port,
        b"GET /longer HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    let (head, sent) = response
        .split_once("\r\n\r\n")
        .expect("a complete response");
    assert!(
        head.to_lowercase().contains("content-length: 5"),
        "the declared length must frame the response: {head}"
    );
    assert!(
        !head.to_lowercase().contains("transfer-encoding"),
        "a declared length leaves nothing for chunked to frame: {head}"
    );
    assert_eq!(sent, "abcde", "got: {response}");

    // The head is framed by the declared length, and the body stops short of it, so the client
    // reads a truncated message rather than a complete-looking one.
    let response = raw_request(
        port,
        b"GET /shorter HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    let (head, sent) = response
        .split_once("\r\n\r\n")
        .expect("a complete response");
    assert!(
        head.to_lowercase().contains("content-length: 5"),
        "got: {head}"
    );
    assert!(
        sent.len() < 5,
        "the body must stop short of the length it declared: {response:?}"
    );

    let response = raw_request(
        port,
        b"GET /bogus HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    let (head, sent) = response
        .split_once("\r\n\r\n")
        .expect("a complete response");
    assert!(
        head.to_lowercase().contains("transfer-encoding: chunked"),
        "with no length to frame by, the response is chunked: {head}"
    );
    assert!(!head.contains("test"), "got: {head}");
    assert_eq!(dechunk(sent), "abcde", "got: {response}");

    handle.stop();
}

/// A response proxied straight from a `fetch` carries the upstream's `Content-Length` through,
/// rather than being re-framed as chunked: the upstream already measured the body being forwarded.
#[test]
fn serve_forwards_an_upstreams_content_length() {
    let upstream = start_echo_upstream();
    let handler = format!(
        r#"addEventListener('fetch', (event) => {{
            event.respondWith(fetch('http://127.0.0.1:{upstream}/', {{
                method: 'POST',
                body: 'payload',
            }}));
        }})"#
    );
    let handle = start_serve(&handler);
    let port = handle.port();

    let response = raw_request(
        port,
        b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    let (head, body) = response
        .split_once("\r\n\r\n")
        .expect("a complete response");
    assert!(
        head.to_lowercase().contains("content-length: 7"),
        "the upstream's length must frame the proxied response: {head}"
    );
    assert!(
        !head.to_lowercase().contains("transfer-encoding"),
        "got: {head}"
    );
    assert_eq!(body, "payload", "got: {response}");

    handle.stop();
}

/// A response body that errors after sending bytes: the client gets what was produced, and then the
/// connection ends *without* the terminating zero-length chunk, so a truncated body cannot be
/// mistaken for a complete one. WPT `resources/fetch-error-worker.js` asserts the read rejects
/// rather than hanging; on the wire the missing terminator is what carries that.
#[test]
fn a_response_stream_that_errors_mid_flight_leaves_the_body_unterminated() {
    // The second `pull()` errors the stream. It only runs once the first chunk has been read out of
    // the stream's queue, so the error cannot discard that chunk.
    let handler = r#"addEventListener('fetch', (event) => {
        const encoder = new TextEncoder();
        let pulls = 0;
        event.respondWith(new Response(new ReadableStream({
            pull(c) {
                if (++pulls === 1) c.enqueue(encoder.encode('first-chunk-'));
                else c.error(new Error('stream broke'));
            },
        })));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let response = raw_request(
        port,
        b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    let (_, body) = response.split_once("\r\n\r\n").expect("a complete head");
    assert!(
        body.contains("first-chunk-"),
        "the bytes produced before the error must still arrive: {response}"
    );
    assert!(
        !body.ends_with("0\r\n\r\n"),
        "an errored body must not be terminated as if it were complete: {response}"
    );

    handle.stop();
}

/// Chunks queued faster than the transport writes them are written together, in batches of up to
/// 64 KiB: 100 distinct 1 KiB chunks enqueued at once arrive intact and in order.
#[test]
fn serve_streams_many_queued_chunks_in_order() {
    let handler = r#"addEventListener('fetch', (event) => {
        event.respondWith(new Response(new ReadableStream({
            start(c) {
                for (let i = 0; i < 100; i++) {
                    c.enqueue(new TextEncoder().encode(String(i).padStart(3, '0').repeat(341) + '|'));
                }
                c.close();
            },
        })));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();
    let body = request(port, "GET", "/", "");
    let expected: String = (0..100)
        .map(|i| format!("{:03}", i).repeat(341) + "|")
        .collect();
    assert_eq!(dechunk(&body), expected);
    handle.stop();
}

/// Chunks queued ahead of a chunk that is not a `Uint8Array` are written before the body errors,
/// and the body then ends unterminated after a `200` head. WPT
/// `resources/fetch-event-respond-with-response-body-with-invalid-chunk-worker.js`.
#[test]
fn queued_chunks_before_an_invalid_chunk_are_written_before_the_error() {
    let handler = r#"addEventListener('fetch', (event) => {
        const encoder = new TextEncoder();
        event.respondWith(new Response(new ReadableStream({
            start(c) {
                c.enqueue(encoder.encode('first-'));
                c.enqueue(encoder.encode('second-'));
                c.enqueue('a string, not a Uint8Array');
                c.close();
            },
        })));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();
    let response = raw_request(
        port,
        b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    let (head, body) = response.split_once("\r\n\r\n").expect("a complete head");
    assert!(head.starts_with("HTTP/1.1 200 "), "got: {response}");
    assert!(body.contains("first-second-"), "got: {response}");
    assert!(!body.ends_with("0\r\n\r\n"), "got: {response}");
    handle.stop();
}

/// An unusual status reaches the client untouched, and the request behind it is dispatched exactly
/// once — nothing retries it. WPT `fetch-event.https.html` pins this with a 421 (`Misdirected
/// Request`), the status a client is most tempted to retry elsewhere, and asserts the origin saw
/// `'Request was sent 1 times.'`.
///
/// The count is read back on a second request, which is why this server keeps one global.
#[test]
fn serve_delivers_an_unusual_status_without_retrying_it() {
    let handler = r#"
        globalThis.dispatches = 0;
        addEventListener('fetch', (event) => {
            const path = new URL(event.request.url).pathname;
            if (path === '/count') {
                event.respondWith(new Response('dispatched ' + globalThis.dispatches + ' times'));
                return;
            }
            globalThis.dispatches++;
            event.respondWith(new Response('misdirected', { status: 421 }));
        });
    "#;
    let handle = start_serve(handler);
    let port = handle.port();

    let response = raw_request(
        port,
        b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(
        response.starts_with("HTTP/1.1 421 "),
        "a 421 must reach the client as a 421: {response}"
    );
    assert!(
        response.ends_with("misdirected"),
        "the body must survive too: {response}"
    );

    assert_eq!(
        request(port, "GET", "/count", ""),
        "dispatched 1 times",
        "a 421 must not be retried behind the handler's back"
    );

    handle.stop();
}

/// A urlencoded POST as a handler sees it: method, `Content-Type` and the body all have to arrive
/// intact. WPT `fetch-event.https.html` (`?form-post`) drives this from an HTML form; on the wire
/// it is just a POST, which is what makes it portable here.
#[test]
fn serve_exposes_a_urlencoded_post_to_the_handler() {
    let handler = r#"addEventListener('fetch', (event) => {
        event.respondWith(event.request.text().then((body) => new Response(
            event.request.method + ':' + event.request.headers.get('content-type') + ':' + body,
        )));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let body = "testName1=testValue1&testName2=testValue2";
    let raw = format!(
        "POST / HTTP/1.1\r\nHost: x\r\nContent-Type: application/x-www-form-urlencoded\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let response = raw_request(port, raw.as_bytes());
    let (_, got) = response
        .split_once("\r\n\r\n")
        .expect("a complete response");

    assert_eq!(
        got,
        format!("POST:application/x-www-form-urlencoded:{body}"),
        "full response: {response}"
    );

    handle.stop();
}

/// A handler may `fetch()` its own server: the second request is dispatched while the first is
/// still waiting on it, so a server that could only be inside one dispatch at a time would
/// deadlock here. The existing proxy tests all reach a *separate* upstream, which never exercises
/// that.
#[test]
fn a_handler_can_fetch_its_own_server() {
    // The handler addresses itself, so its port is bound before the handler is written.
    let (listener, port) = bind_local();
    let handler = format!(
        r#"addEventListener('fetch', (event) => {{
            const path = new URL(event.request.url).pathname;
            if (path === '/inner') {{
                event.respondWith(new Response('from the inner handler'));
                return;
            }}
            event.respondWith(
                fetch('http://127.0.0.1:{port}/inner')
                    .then((r) => r.text())
                    .then((text) => new Response('outer saw: ' + text)),
            );
        }})"#
    );
    let handle = start_serve_on(listener, legacy_script(&handler));

    assert_eq!(
        request_within(port, "/outer", Duration::from_secs(10)).as_deref(),
        Some("outer saw: from the inner handler"),
        "a handler fetching its own server must not deadlock"
    );

    handle.stop();
}

/// The shape of the `Request` a wire request turns into. None of this is asserted anywhere else, so
/// a change to any of it — deliberate or not — currently goes unnoticed.
///
/// These are the server-side responses, and several differ from what a browser would report for the
/// navigation this resembles: WPT `request-end-to-end.https.html` expects `mode:'navigate'`,
/// `credentials:'include'` and `redirect:'manual'` for a top-level document request. There is no
/// navigation here and no client, so the values are the plain `Request` defaults instead. The point
/// of pinning them is that the difference should be a decision, not a drift.
#[test]
fn serve_exposes_the_incoming_request_shape() {
    let handler = r#"addEventListener('fetch', (event) => {
        const request = event.request;
        event.respondWith(new Response([
            'method=' + request.method,
            'url=' + request.url,
            'destination=' + JSON.stringify(request.destination),
            'mode=' + request.mode,
            'credentials=' + request.credentials,
            'redirect=' + request.redirect,
            'referrer=' + request.referrer,
            'referrerPolicy=' + JSON.stringify(request.referrerPolicy),
            'cache=' + request.cache,
            'integrity=' + JSON.stringify(request.integrity),
            'keepalive=' + request.keepalive,
            'isReloadNavigation=' + request.isReloadNavigation,
            'isHistoryNavigation=' + request.isHistoryNavigation,
            'bodyUsed=' + request.bodyUsed,
            'hasSignal=' + (request.signal !== undefined && request.signal !== null),
            'clientId=' + JSON.stringify(event.clientId),
            'resultingClientId=' + JSON.stringify(event.resultingClientId),
            'isTrusted=' + event.isTrusted,
            'cancelable=' + event.cancelable,
            'type=' + event.type,
        ].join('\n')));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    // The URL is rebuilt from the request target and the `Host` header — this helper sends
    // `Host: localhost`, with no port, and that is exactly what comes back.
    assert_eq!(
        request(port, "GET", "/shape?q=1", ""),
        [
            "method=GET",
            "url=http://localhost/shape?q=1",
            "destination=\"\"",
            "mode=no-cors",
            "credentials=same-origin",
            "redirect=follow",
            "referrer=about:client",
            "referrerPolicy=\"\"",
            "cache=default",
            "integrity=\"\"",
            "keepalive=false",
            "isReloadNavigation=false",
            "isHistoryNavigation=false",
            "bodyUsed=false",
            "hasSignal=true",
            // No client originates a server-side request, so both ids stay empty.
            "clientId=\"\"",
            "resultingClientId=\"\"",
            "isTrusted=true",
            "cancelable=true",
            "type=fetch",
        ]
        .join("\n")
    );

    handle.stop();
}

/// A response to `HEAD` carries the headers but no body (RFC 9110 §9.3.2). On a connection the
/// client keeps open, leftover bytes are read as the start of the next response.
#[test]
fn serve_answers_a_head_request_without_a_body() {
    let handler =
        "addEventListener('fetch', (e) => e.respondWith(new Response('BODYBYTES', { status: 201 })));";
    let handle = start_serve(handler);
    let port = handle.port();

    let response = raw_request(
        port,
        b"HEAD / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    let (head, body) = response.split_once("\r\n\r\n").expect("a complete head");

    assert!(
        head.starts_with("HTTP/1.1 201 "),
        "the head is still the handler's: {response}"
    );
    assert_eq!(
        body, "",
        "a HEAD response must carry no body, but got: {response}"
    );

    handle.stop();
}

/// Answering a `HEAD` must not produce the content it then refuses to send: a streamed body's
/// `pull()` is the handler generating exactly that. It still declares the length of a body already
/// in memory, which costs nothing to measure.
#[test]
fn a_head_request_does_not_run_the_body_it_will_not_send() {
    let handler = r#"addEventListener('fetch', (event) => {
        const url = new URL(event.request.url);
        if (url.pathname === '/pulls') {
            event.respondWith(new Response(String(globalThis.pulls ?? 0)));
            return;
        }
        event.respondWith(new Response(new ReadableStream({
            pull(controller) {
                globalThis.pulls = (globalThis.pulls ?? 0) + 1;
                controller.enqueue(new TextEncoder().encode('chunk'));
            },
        })));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let response = raw_request(
        port,
        b"HEAD / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 200 "), "got: {response}");
    // A stream's length is not knowable without producing it, so none is declared.
    assert!(
        !response.to_lowercase().contains("content-length"),
        "got: {response}"
    );

    // The stream is constructed either way, which pulls once to fill its queue; what must not
    // happen is the send pump reading from it on top of that.
    assert_eq!(
        request(port, "GET", "/pulls", ""),
        "1",
        "the handler's pull() ran for a body the HEAD response never carried"
    );

    handle.stop();
}

/// A `204 No Content` is framed by its status: no `Content-Length`, no `Transfer-Encoding` (RFC
/// 9110 §8.6, RFC 9112 §6.2).
#[test]
fn a_bodiless_status_has_no_framing_headers() {
    let handler = r#"addEventListener('fetch', (event) => {
        event.respondWith(new Response(null, { status: 204 }));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let response = raw_request(
        port,
        b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    let head = response
        .split_once("\r\n\r\n")
        .map_or(&*response, |(h, _)| h)
        .to_lowercase();
    assert!(head.starts_with("http/1.1 204"), "got: {response}");
    assert!(
        !head.contains("content-length"),
        "a 204 must not be framed with Content-Length: {response}"
    );
    assert!(
        !head.contains("transfer-encoding"),
        "a 204 must not be framed with Transfer-Encoding: {response}"
    );

    handle.stop();
}

/// Sending a response hands its bytes to the transport rather than copying them, so the `Response`
/// is left holding none of the buffer. What content sees must not move with them: the body still
/// reads as one that was read — a consumed stream that cannot be read again — rather than as a body
/// that was never there. `respondWith` marks it used, so `bodyUsed` reads true, as WPT
/// `fetch-event.https.html` (`?used-check`) checks.
#[test]
fn a_sent_byte_body_reads_as_consumed_rather_than_absent() {
    let handler = r#"
        globalThis.stored = null;
        addEventListener('fetch', (event) => {
            if (new URL(event.request.url).pathname === '/check') {
                event.respondWith((async () => {
                    const used = globalThis.stored.bodyUsed;
                    const body = globalThis.stored.body;
                    let reread;
                    try {
                        await globalThis.stored.text();
                        reread = 'ok';
                    } catch (e) {
                        reread = e.name;
                    }
                    return new Response('bodyUsed=' + used
                        + ' body=' + (body === null ? 'null' : 'stream')
                        + ' locked=' + (body !== null && body.locked)
                        + ' reread=' + reread);
                })());
                return;
            }
            globalThis.stored = new Response('payload');
            event.respondWith(globalThis.stored);
        });
    "#;
    let handle = start_serve(handler);
    let port = handle.port();

    assert_eq!(request(port, "GET", "/", ""), "payload");
    assert_eq!(
        request(port, "GET", "/check", ""),
        "bodyUsed=true body=stream locked=true reread=TypeError"
    );

    handle.stop();
}

/// Responding with a `Response` whose body was already consumed is a network error — WPT
/// `resources/fetch-event-network-error-worker.js` (`?used-body`). It has to be refused before the
/// head goes out: once the status line is committed there is no way left to report the failure.
#[test]
fn responding_with_a_used_stream_backed_response_is_a_network_error() {
    let handler = r#"
        globalThis.stored = null;
        addEventListener('fetch', (event) => {
            if (new URL(event.request.url).pathname === '/reuse') {
                event.respondWith(globalThis.stored);
                return;
            }
            globalThis.stored = new Response(new ReadableStream({
                start(c) { c.enqueue(new TextEncoder().encode('payload')); c.close(); },
            }));
            event.respondWith(globalThis.stored);
        });
    "#;
    let handle = start_serve(handler);
    let port = handle.port();

    assert_eq!(dechunk(&request(port, "GET", "/", "")), "payload");

    let response = raw_request(
        port,
        b"GET /reuse HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(
        response.starts_with("HTTP/1.1 500 "),
        "a used body must be refused before the head is committed, but got: {response}"
    );

    handle.stop();
}

/// A header value is a byte sequence, and the `ByteString` a script supplies maps each code unit
/// onto one byte: `'ßÀ¿'` (U+00DF U+00C0 U+00BF) is the three bytes `DF C0 BF`. Sending the UTF-8
/// encoding instead would be a different header value — six bytes — which a peer matching on it
/// would not match, and which comes back as six code units if echoed.
///
/// WPT `resources/iso-latin1-header-worker.js` asserts the load succeeds; on the wire what matters
/// is the bytes, so this reads them directly rather than through a `String`.
#[test]
fn a_response_header_value_is_sent_as_bytes_not_utf8() {
    let handler =
        "addEventListener('fetch', (e) => e.respondWith(new Response('x', { headers: { 'x-test': '\u{df}\u{c0}\u{bf}' } })));";
    let handle = start_serve(handler);
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let raw = read_until_eof(&mut stream, Duration::from_secs(10)).expect("a complete response");

    let needle = b"x-test: \xdf\xc0\xbf\r\n";
    assert!(
        raw.windows(needle.len()).any(|window| window == needle),
        "the header must be the three bytes DF C0 BF, got: {:?}",
        String::from_utf8_lossy(&raw)
    );

    handle.stop();
}

/// The `respondWith` outcomes WPT `resources/fetch-event-network-error-worker.js` pins, each
/// against the control that must still succeed. All of them end as a network error here — a `500`,
/// since there is no network to fall back to.
///
/// `/used-body` is the shape that ties the two halves together: `await r.text()` resumes in a
/// microtask, so it only reaches `respondWith` at all because a microtask is still inside the
/// dispatch, and the body it then hands over has nothing left to send.
#[test]
fn respond_with_rejects_the_responses_it_cannot_send() {
    let handler = r#"addEventListener('fetch', (event) => {
        const path = new URL(event.request.url).pathname;
        switch (path) {
            // A promise that resolves to null is not a Response.
            case '/resolve-null':
                event.respondWith(Promise.resolve(null));
                return;
            // A rejection carrying no reason at all still has to be handled.
            case '/reject-bare':
                event.respondWith(Promise.reject());
                return;
            // The body was read before it was handed over.
            case '/used-body':
                event.respondWith((async () => {
                    const response = new Response('payload');
                    await response.text();
                    return response;
                })());
                return;
            // The control: same shape, body left alone.
            case '/unused-body':
                event.respondWith((async () => new Response('payload'))());
                return;
            default:
                event.respondWith(new Response('unknown'));
        }
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    for path in ["/resolve-null", "/reject-bare", "/used-body"] {
        let response = raw_request(
            port,
            format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes(),
        );
        assert!(
            response.starts_with("HTTP/1.1 500 "),
            "{path} must be a network error, got: {response}"
        );
    }

    assert_eq!(
        request(port, "GET", "/unused-body", ""),
        "payload",
        "an untouched body must still be sendable"
    );

    handle.stop();
}

/// `preventDefault()` and `respondWith()` are independent: cancelling the event without responding
/// is a network error, but a *later* listener may still respond — `respondWith` is what stops
/// propagation, and a listener that only cancels does not.
///
/// WPT `resources/fetch-event-network-error-worker.js`, cases `?prevent-default` and
/// `?prevent-default-and-respond-with`.
#[test]
fn prevent_default_does_not_stop_a_later_listener_responding() {
    let handler = r#"
        addEventListener('fetch', (event) => { event.preventDefault(); });
        addEventListener('fetch', (event) => {
            if (new URL(event.request.url).pathname === '/respond') {
                event.respondWith(new Response('answered by the second listener'));
            }
        });
    "#;
    let handle = start_serve(handler);
    let port = handle.port();

    assert_eq!(
        request(port, "GET", "/respond", ""),
        "answered by the second listener"
    );

    let cancelled = raw_request(
        port,
        b"GET /cancel-only HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(
        cancelled.starts_with("HTTP/1.1 500 "),
        "cancelling without responding is a network error, got: {cancelled}"
    );

    handle.stop();
}

/// A client that goes away cancels the response body's stream, so the underlying source's
/// `cancel()` runs and a handler can stop filling a body nobody is reading. WPT
/// `resources/fetch-event-respond-with-readable-stream-worker.js` (`observe-cancel`) reads the
/// outcome back on a later request, as this does.
///
/// Distinct from `client_disconnect_stops_a_streamed_body_pump`, which asserts the pump comes to
/// rest; this asserts JS is told why.
#[test]
fn a_client_disconnect_cancels_the_response_stream_in_the_handler() {
    let handler = r#"addEventListener('fetch', (event) => {
        if (new URL(event.request.url).pathname === '/query') {
            event.respondWith(new Response(globalThis.cancelled ?? 'not cancelled'));
            return;
        }
        event.respondWith(new Response(new ReadableStream({
            pull(controller) { controller.enqueue(new Uint8Array(1024)); },
            cancel(reason) { globalThis.cancelled = 'cancelled'; },
        })));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .write_all(b"GET /stream HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut buf = [0u8; 4096];
        let mut read = 0;
        while read < 8 * 1024 {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            read += n;
        }
        assert!(read > 0, "the stream should have produced body bytes");
    }

    // The cancel reaches JS while the abandoned request's loop drains.
    assert_eq!(
        eventually(port, "/query", |seen| seen == "cancelled"),
        "cancelled",
        "the handler's stream must be cancelled when the client stops reading"
    );

    handle.stop();
}

/// The boundary of `active` — pending promises count above zero *or* the dispatch flag set — as
/// WPT `resources/extendable-event-async-waituntil.js` maps it out.
///
/// `/immediate` settles its lifetime promise straight away, so the later `waitUntil` calls land in
/// the dispatch's own microtask checkpoint and are allowed however deep. `/task` settles it from a
/// timer, leaving only the pending count: `add lifetime promise` step 5 queues a *microtask* to
/// decrement it, so a reaction on the promise itself still counts as active and one microtask
/// later does not.
#[test]
fn wait_until_tracks_the_end_of_the_events_active_window() {
    let handler = r#"
        globalThis.log = [];
        const attempt = (event, label) => {
            try { event.waitUntil(Promise.resolve()); log.push(label + ':ok'); }
            catch (err) { log.push(label + ':' + err.name); }
        };
        addEventListener('fetch', (event) => {
            const path = new URL(event.request.url).pathname;
            if (path === '/log') {
                event.respondWith(new Response(log.join(',')));
                return;
            }
            const settled = path === '/immediate'
                ? Promise.resolve()
                : new Promise((resolve) => setTimeout(resolve, 1));
            event.waitUntil(settled);
            // Directly in the reaction on the lifetime promise...
            settled.then(() => attempt(event, path.slice(1) + '-sync'));
            // ...and one microtask further out.
            settled.then(() => Promise.resolve())
                .then(() => attempt(event, path.slice(1) + '-extra'));
            event.respondWith(new Response('answered'));
        });
    "#;
    let handle = start_serve(handler);
    let port = handle.port();

    assert_eq!(request(port, "GET", "/immediate", ""), "answered");
    assert_eq!(request(port, "GET", "/task", ""), "answered");
    // The lifetime work runs after each response. The log is complete once the last of it is in.
    const LOG: &str =
        "immediate-sync:ok,immediate-extra:ok,task-sync:ok,task-extra:InvalidStateError";
    assert_eq!(
        eventually(port, "/log", |log| log == LOG),
        LOG,
        "the dispatch flag covers the whole checkpoint; after it, the pending count expires one \
         microtask after the promise settles"
    );

    handle.stop();
}

/// A request that asks for `Connection: close` gets it: the response repeats the header, and EOF
/// follows.
#[test]
fn serve_honors_a_requests_connection_close() {
    let handler = r#"addEventListener('fetch', (event) => {
        event.respondWith(new Response('bye'));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let response = raw_request(
        port,
        b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(
        response.to_lowercase().contains("connection: close"),
        "got: {response}"
    );
    assert!(response.ends_with("bye"), "got: {response}");

    handle.stop();
}

/// A body the handler never reads is consumed off the wire before the next request's head is
/// parsed, for both framings — otherwise its bytes would be read as that head.
#[test]
fn serve_drains_an_unread_body_and_reuses_the_connection() {
    let handler = r#"globalThis.n = 0;
        addEventListener('fetch', (event) => {
            globalThis.n += 1;
            event.respondWith(new Response('ok #' + globalThis.n));
        })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut carry = Vec::new();
    stream
        .write_all(b"POST /a HTTP/1.1\r\nHost: x\r\nContent-Length: 11\r\n\r\nhello world")
        .unwrap();
    let first = read_one_response(&mut stream, &mut carry, PATIENCE).expect("a first response");
    assert!(first.contains("ok #1"), "got: {first}");

    stream
        .write_all(b"GET /b HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let second = read_one_response(&mut stream, &mut carry, PATIENCE)
        .expect("a response after the unread sized body was drained");
    assert!(second.contains("ok #2"), "got: {second}");

    stream
        .write_all(
            b"POST /c HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n\
              6\r\nchunky\r\n0\r\n\r\n",
        )
        .unwrap();
    let third = read_one_response(&mut stream, &mut carry, PATIENCE).expect("a third response");
    assert!(third.contains("ok #3"), "got: {third}");

    stream
        .write_all(b"GET /d HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let fourth = read_one_response(&mut stream, &mut carry, PATIENCE)
        .expect("a response after the unread chunked body was drained");
    assert!(fourth.contains("ok #4"), "got: {fourth}");

    handle.stop();
}

/// Chunked framing is HTTP/1.1: a 1.0 client gets a streamed body as raw bytes delimited by the
/// close. HTTP/1.0 does not persist by default, so the close needs no announcing.
#[test]
fn serve_answers_http_1_0_with_a_close_delimited_body() {
    let handler = r#"addEventListener('fetch', (event) => {
        const stream = new ReadableStream({
            start(controller) {
                controller.enqueue(new TextEncoder().encode('raw body'));
                controller.close();
            },
        });
        event.respondWith(new Response(stream));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let response = raw_request(port, b"GET / HTTP/1.0\r\nHost: x\r\n\r\n");
    let lower = response.to_lowercase();
    assert!(!lower.contains("connection: keep-alive"), "got: {response}");
    assert!(!lower.contains("transfer-encoding"), "got: {response}");
    assert!(response.ends_with("raw body"), "got: {response}");

    handle.stop();
}

/// Two requests written back to back before the first response: the second's bytes sit buffered
/// behind the first's head and must be served next, not discarded with the connection.
#[test]
fn serve_answers_pipelined_requests_in_order() {
    let handler = r#"globalThis.n = 0;
        addEventListener('fetch', (event) => {
            globalThis.n += 1;
            const url = new URL(event.request.url);
            event.respondWith(new Response(url.pathname + ' #' + globalThis.n));
        })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut carry = Vec::new();
    stream
        .write_all(b"GET /a HTTP/1.1\r\nHost: x\r\n\r\nGET /b HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let first = read_one_response(&mut stream, &mut carry, PATIENCE).expect("a first response");
    assert!(first.contains("/a #1"), "got: {first}");
    let second = read_one_response(&mut stream, &mut carry, PATIENCE)
        .expect("the pipelined second response");
    assert!(second.contains("/b #2"), "got: {second}");

    handle.stop();
}

/// waitUntil work belongs to the request that registered it, not to the connection: the next
/// request on the same connection is served while that work is still pending.
#[test]
fn serve_does_not_hold_the_next_request_behind_waituntil() {
    let handler = r#"addEventListener('fetch', (event) => {
        const url = new URL(event.request.url);
        if (url.pathname === '/lingering') {
            event.waitUntil(new Promise((resolve) => setTimeout(resolve, 3000)));
        }
        event.respondWith(new Response(url.pathname));
    })"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut carry = Vec::new();
    stream
        .write_all(b"GET /lingering HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    read_one_response(&mut stream, &mut carry, PATIENCE).expect("the lingering response");

    let asked = std::time::Instant::now();
    stream
        .write_all(b"GET /prompt HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let second = read_one_response(&mut stream, &mut carry, PATIENCE)
        .expect("a second response while waitUntil work is still pending");
    assert!(second.contains("/prompt"), "got: {second}");
    assert!(
        asked.elapsed() < Duration::from_secs(2),
        "the next request must not wait out the previous request's waitUntil work"
    );

    handle.stop();
}

/// A network-error 500 (here: a handler that never calls respondWith) leaves the connection's
/// framing intact, so it stays usable.
#[test]
fn serve_reuses_the_connection_after_a_network_error_response() {
    let handler = r#"addEventListener('fetch', () => {})"#;
    let handle = start_serve(handler);
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut carry = Vec::new();
    stream
        .write_all(b"GET /a HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let first = read_one_response(&mut stream, &mut carry, PATIENCE).expect("a first response");
    assert!(first.starts_with("HTTP/1.1 500"), "got: {first}");

    stream
        .write_all(b"GET /b HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let second = read_one_response(&mut stream, &mut carry, PATIENCE)
        .expect("a second response on the same connection after a 500");
    assert!(second.starts_with("HTTP/1.1 500"), "got: {second}");

    handle.stop();
}

/// Start a server whose limit flags come from `flags`, parsed by the CLI's own parser, so these
/// tests exercise the real flag surface rather than a struct literal beside it.
fn serve_with_limits(handler: &str, flags: &str) -> common::ServeHandle {
    let mut config = RuntimeConfig::from_arg_string(flags).expect("the limit flags parse");
    config.eval_script = Some(handler.to_string());
    config.legacy_script = true;
    start_serve_config(config)
}

/// The handler these limit tests use. None of them is about what it returns.
const OK_HANDLER: &str = r#"addEventListener('fetch', (e) => e.respondWith(new Response('ok')))"#;

#[test]
fn a_configured_head_limit_bounds_the_request_head() {
    let handle = serve_with_limits(OK_HANDLER, "--max-connection-buffer-size 8KiB");
    let port = handle.port();

    // Well under the default 64 KiB, so only the configured limit can reject this.
    let mut over = Vec::from(&b"GET / HTTP/1.1\r\nHost: x\r\nX-Big: "[..]);
    over.extend(std::iter::repeat_n(b'a', 32 * 1024));
    over.extend_from_slice(b"\r\nConnection: close\r\n\r\n");
    let response = raw_request(port, &over);
    assert!(response.starts_with("HTTP/1.1 431"), "got: {response}");

    // A head within the limit is still served.
    assert_eq!(request(port, "GET", "/", ""), "ok");

    handle.stop();
}

#[test]
fn a_configured_header_count_bounds_the_number_of_fields() {
    let handle = serve_with_limits(OK_HANDLER, "--max-request-headers 8");
    let port = handle.port();

    let mut over = Vec::from(&b"GET / HTTP/1.1\r\nHost: x\r\n"[..]);
    for n in 0..20 {
        over.extend_from_slice(format!("X-Field-{n}: v\r\n").as_bytes());
    }
    over.extend_from_slice(b"Connection: close\r\n\r\n");
    let response = raw_request(port, &over);
    assert!(response.starts_with("HTTP/1.1 431"), "got: {response}");

    assert_eq!(request(port, "GET", "/", ""), "ok");

    handle.stop();
}

#[test]
fn a_configured_body_limit_refuses_a_larger_declared_upload() {
    let handle = serve_with_limits(OK_HANDLER, "--max-request-body-bytes 64");
    let port = handle.port();

    let response = raw_request(
        port,
        b"POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n",
    );
    assert!(response.starts_with("HTTP/1.1 413"), "got: {response}");

    // An upload within the limit is still served.
    assert_eq!(request(port, "POST", "/", "small"), "ok");

    handle.stop();
}

/// The drain budget sets whether a connection whose request body went unread can be reused: the
/// same upload against the same handler is reused under a budget that covers it and closed under
/// one that does not. Past the budget the server closes the connection instead of reading
/// megabytes not requested by any reader. The close surfaces to the client as a failed body
/// write or as EOF where the next response would have been, never as a served next request.
///
/// The upload has to outgrow all passive buffering, or the whole body can be absorbed without
/// any of it reaching the drain, leaving the connection reusable under any budget: the
/// incoming-body channel buffers 9 chunks of up to 32 KiB, and the body pump and hyper's
/// read-ahead hold one chunk each of up to `--max-connection-buffer-size` (~408 KiB by default).
#[test]
fn the_drain_budget_sets_whether_an_unread_body_closes_the_connection() {
    // A short read timeout so the wait for the consumer that never reads gives up promptly.
    let generous = serve_with_limits(
        OK_HANDLER,
        "--max-body-drain-bytes 8MiB --request-read-timeout 0.25",
    );
    assert!(
        reuses_after_unread_upload(generous.port()),
        "a budget that covers the unread body must leave the connection usable"
    );
    generous.stop();

    let partial = serve_with_limits(
        OK_HANDLER,
        "--max-body-drain-bytes 64KiB --request-read-timeout 0.25",
    );
    assert!(
        !reuses_after_unread_upload(partial.port()),
        "a budget far below the unread body must close rather than read it"
    );
    partial.stop();
}

/// Send the head of a four-megabyte upload, read the response the handler sends without reading
/// the body, then upload the body and report whether the connection went on to serve another
/// request.
fn reuses_after_unread_upload(port: u16) -> bool {
    const UPLOAD: usize = 4 * 1024 * 1024;
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut carry = Vec::new();
    stream
        .write_all(
            format!("POST / HTTP/1.1\r\nHost: x\r\nContent-Length: {UPLOAD}\r\n\r\n").as_bytes(),
        )
        .unwrap();
    let first = read_one_response(&mut stream, &mut carry, PATIENCE)
        .expect("a response before the body is sent");
    assert!(first.starts_with("HTTP/1.1 200"), "got: {first}");
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    // The server may stop reading and close partway, which fails these writes. That is the
    // outcome under test, not an error.
    let chunk = [b'a'; 32 * 1024];
    for _ in 0..(UPLOAD / chunk.len()) {
        if stream.write_all(&chunk).is_err() {
            return false;
        }
    }
    if stream
        .write_all(b"GET /again HTTP/1.1\r\nHost: x\r\n\r\n")
        .is_err()
    {
        return false;
    }
    read_one_response(&mut stream, &mut carry, Duration::from_secs(10)).is_some()
}

#[test]
fn a_configured_keepalive_timeout_closes_an_idle_connection() {
    let handle = serve_with_limits(OK_HANDLER, "--keepalive-timeout 0.25");
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut carry = Vec::new();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    read_one_response(&mut stream, &mut carry, PATIENCE).expect("the first response");

    // Then say nothing. The connection must close on its own, and quietly: an idle client is
    // done with it, not late with a request.
    let closed = read_until_eof(&mut stream, Duration::from_secs(10)).expect("an idle close");
    assert!(
        closed.is_empty(),
        "an idle close sends nothing, not a status; got: {}",
        String::from_utf8_lossy(&closed)
    );

    handle.stop();
}

#[test]
fn a_configured_read_timeout_closes_a_stalled_head() {
    let handle = serve_with_limits(OK_HANDLER, "--request-read-timeout 0.25");
    let port = handle.port();

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    // A head that never terminates: the client has started a request and then stalled, so the
    // connection is closed rather than held open for a request that may never arrive.
    stream.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n").unwrap();
    let closed = read_until_eof(&mut stream, Duration::from_secs(10))
        .expect("the server to give up on the stalled head");
    assert!(
        closed.is_empty(),
        "a stalled head is closed on, not answered; got: {}",
        String::from_utf8_lossy(&closed)
    );

    handle.stop();
}

/// The connection cap bounds how many are served at once, not how many are accepted overall: a
/// second connection waits in the backlog and is served once the first is done.
#[test]
fn a_configured_connection_limit_serves_one_connection_at_a_time() {
    let handler = r#"globalThis.log = [];
        addEventListener('fetch', (event) => {
            const path = new URL(event.request.url).pathname;
            if (path === '/slow') {
                event.respondWith(new Promise((resolve) => setTimeout(() => {
                    log.push('slow-done');
                    resolve(new Response('slow'));
                }, 400)));
                return;
            }
            event.respondWith(new Response(log.join(',') || 'nothing'));
        })"#;
    let handle = serve_with_limits(handler, "--max-connections 1");
    let port = handle.port();

    let mut slow = TcpStream::connect(("127.0.0.1", port)).unwrap();
    slow.write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    // Let the slow request take the only slot before the second connection asks for one.
    std::thread::sleep(Duration::from_millis(100));

    let mut waiting = TcpStream::connect(("127.0.0.1", port)).unwrap();
    waiting
        .write_all(b"GET /observed HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();

    let slow_response = read_until_eof(&mut slow, PATIENCE).expect("the slow response");
    assert!(
        String::from_utf8_lossy(&slow_response).ends_with("slow"),
        "got: {}",
        String::from_utf8_lossy(&slow_response)
    );
    let observed = read_until_eof(&mut waiting, PATIENCE).expect("the waiting response");
    let observed = String::from_utf8_lossy(&observed);
    assert!(
        observed.ends_with("slow-done"),
        "the second connection must not be served until the only slot frees up; got: {observed}"
    );

    handle.stop();
}

/// The slot frees when the connection closes, not when its requests' work ends: `waitUntil` work
/// keeps running on the serve loop after the socket is gone, and with a single slot a new
/// connection is served while that work is still pending.
#[test]
fn wait_until_work_does_not_hold_a_connection_slot() {
    let handler = r#"addEventListener('fetch', (event) => {
        event.respondWith(new Response('ok'));
        event.waitUntil(new Promise((resolve) => setTimeout(resolve, 5000)));
    })"#;
    let handle = serve_with_limits(handler, "--max-connections 1");
    let port = handle.port();

    let mut first = TcpStream::connect(("127.0.0.1", port)).unwrap();
    let mut carry = Vec::new();
    first
        .write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    read_one_response(&mut first, &mut carry, PATIENCE).expect("the first response");
    drop(first);

    let started = std::time::Instant::now();
    assert_eq!(request(port, "GET", "/", ""), "ok");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "a new connection must not wait for the closed connection's waitUntil work (took {elapsed:?})"
    );

    handle.stop();
}

/// With `--node-compat`, an unreferenced `setInterval` at top level keeps firing for as long as
/// the server runs, as it does in Node.js while a server listens. Caches purge their entries this
/// way.
#[test]
fn an_unreferenced_repeating_timer_keeps_running_between_requests() {
    let handler = r#"globalThis.ticks = 0;
    setInterval(() => { globalThis.ticks += 1; }, 20).unref();
    addEventListener('fetch', (event) => {
        event.respondWith(new Response('ticks=' + globalThis.ticks));
    });"#;
    let handle = start_serve_config(RuntimeConfig {
        node_compat: true,
        ..legacy_script(handler)
    });
    let port = handle.port();
    let mut samples = vec![ticks_at(port, "/")];
    for _ in 0..2 {
        std::thread::sleep(Duration::from_millis(300));
        samples.push(ticks_at(port, "/"));
    }

    // Serving a request also steps the script's loop, which fires an expired timer once, so the
    // count has to grow by more than the requests account for.
    assert!(
        samples.windows(2).all(|pair| pair[1] >= pair[0] + 5),
        "the unreferenced interval must fire while the server idles (went {samples:?})"
    );

    handle.stop();
}

/// With `--node-compat`, a request handler that clears a top-level `setInterval` stops it, and a
/// `refresh()` restarts a top-level `setTimeout` on the script's event loop, so that it fires once,
/// a full delay after the last refresh.
#[test]
fn a_request_clears_and_refreshes_top_level_node_timers() {
    let handler = r#"globalThis.ticks = 0;
    globalThis.errors = 0;
    process.on('uncaughtException', () => { globalThis.errors += 1; });
    const interval = setInterval(() => { globalThis.ticks += 1; }, 20);
    globalThis.fired = 0;
    const timeout = setTimeout(() => { globalThis.fired += 1; }, 1000);
    addEventListener('fetch', (event) => {
        const path = new URL(event.request.url).pathname;
        if (path === '/clear') clearInterval(interval);
        if (path === '/refresh') timeout.refresh();
        const count = path === '/clear' || path === '/'
            ? globalThis.ticks + globalThis.errors
            : globalThis.fired;
        event.respondWith(new Response('ticks=' + count));
    });"#;
    let handle = start_serve_config(RuntimeConfig {
        node_compat: true,
        ..legacy_script(handler)
    });
    let port = handle.port();

    // A cleared interval that kept firing would call its cleared callback, which throws.
    let cleared = ticks_at(port, "/clear");
    // Refreshing every 250 ms for 1.5 s keeps the 1000 ms timeout from firing. Without the
    // refreshes it would fire during the loop.
    for _ in 0..6 {
        assert_eq!(
            ticks_at(port, "/refresh"),
            0,
            "the timeout fired while refreshed"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    assert_eq!(
        cleared,
        ticks_at(port, "/"),
        "the cleared interval kept firing"
    );

    let fired = eventually(port, "/fired", |answer| answer != "ticks=0");
    assert_eq!(fired, "ticks=1");
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(
        ticks_at(port, "/fired"),
        1,
        "the refreshed timeout fired more than once"
    );

    handle.stop();
}

/// With `--node-compat`, a served request can't block on host I/O, such as a `require` with a
/// computed specifier that reads a file, or `fs.readFileSync`, unless `--allow-blocking-host-io`
/// allows it. A `require` with a literal specifier loads the source read while the top level ran, and
/// a computed one that resolved then finds the loaded module again.
/// The content script's top level can block, and `fs.promises` doesn't block natively.
#[test]
fn served_requests_cannot_block_on_host_io_by_default() {
    let dir = ScriptDir::new(&[
        ("early.cjs", "module.exports = 'early';"),
        ("late.cjs", "module.exports = 'late';"),
        ("computed.cjs", "module.exports = 'computed';"),
        ("loaded.cjs", "module.exports = 'loaded';"),
        ("module.mjs", "export default 'module';"),
        (
            "entry.cjs",
            r#"const early = require('./early.cjs');
        const requireComputed = (name) => require('./' + name);
        requireComputed('loaded.cjs');
        requireComputed('module.mjs');
        const fs = require('fs');
        const attempt = (load) => {
            try {
                return load();
            } catch (error) {
                return error.code;
            }
        };
        addEventListener('fetch', (event) => {
            const late = attempt(() => require('./late.cjs'));
            const computed = attempt(() => requireComputed('computed.cjs'));
            const loaded = attempt(() => requireComputed('loaded.cjs'));
            const module = attempt(() => requireComputed('module.mjs').default);
            const sync = attempt(() => fs.readFileSync(__dirname + '/late.cjs', 'utf8').slice(17, 23));
            const chdir = attempt(() => process.chdir(process.cwd()) ?? 'changed');
            const output = attempt(() => fs.writeSync(2, '\n'));
            event.respondWith(
                fs.promises.readFile(__dirname + '/late.cjs', 'utf8').then(
                    (text) => new Response([early, late, computed, loaded, module, sync, chdir, output, text.slice(17, 23)].join(' ')),
                ),
            );
        });
        "#,
        ),
    ]);

    for (allow, expected) in [
        (
            false,
            "early late ERR_BLOCKING_NOT_ALLOWED loaded module ERR_BLOCKING_NOT_ALLOWED \
             ERR_BLOCKING_NOT_ALLOWED 1 'late'",
        ),
        (
            true,
            "early late computed loaded module 'late' changed 1 'late'",
        ),
    ] {
        let handle = start_serve_config(RuntimeConfig {
            script_path: dir.path("entry.cjs"),
            node_compat: true,
            allow_blocking_host_io: allow,
            ..Default::default()
        });
        let port = handle.port();
        assert_eq!(request(port, "GET", "/", ""), expected, "allow: {allow}");
        handle.stop();
    }
}

/// With `--node-compat`, a `require` with a string literal that first runs while serving a request
/// loads the module and JSON file it names, which were read while the top level ran, and a
/// `require` of a module nothing names that way is refused.
#[test]
fn node_requires_named_by_literals_load_while_serving() {
    let dir = ScriptDir::new(&[
        (
            "lib/lazy.js",
            "module.exports = () => require('./data.json').value + require('./nested');",
        ),
        ("lib/data.json", r#"{ "value": "json" }"#),
        ("lib/nested.js", "module.exports = '+nested';"),
        ("lib/unnamed.js", "module.exports = 'unnamed';"),
        (
            "server.cjs",
            r#"const http = require('http');
        http.createServer((req, res) => {
            if (req.url === '/lazy') {
                res.end(require('./lib/lazy')());
                return;
            }
            const name = './lib/' + 'unnamed';
            try {
                res.end(require(name));
            } catch (error) {
                res.end(error.code);
            }
        }).listen(0);
        "#,
        ),
    ]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();

    let lazy = raw_request(
        port,
        b"GET /lazy HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(lazy.starts_with("HTTP/1.1 200"), "{lazy}");
    assert!(lazy.ends_with("json+nested"), "{lazy}");

    let unnamed = raw_request(
        port,
        b"GET /unnamed HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(unnamed.ends_with("ERR_BLOCKING_NOT_ALLOWED"), "{unnamed}");

    handle.stop();
}

/// With `--node-compat`, an `import()` in a served request loads modules that weren't read before,
/// including CommonJS modules and what they `require` with string literals. A missing optional
/// dependency isn't reported as a refused call.
#[test]
fn node_imports_load_commonjs_modules_while_serving() {
    let dir = ScriptDir::new(&[
        ("node_modules/dep/package.json", r#"{ "main": "./lib" }"#),
        (
            "node_modules/dep/lib/index.js",
            "globalThis.runs = (globalThis.runs ?? 0) + 1;
            exports.optional = () => {
                try { return require('missing'); } catch (error) { return error.code; }
            };
            exports.lazy = () => require('./lazy') + require('esm').value;",
        ),
        ("node_modules/dep/lib/lazy.js", "module.exports = 'lazy';"),
        (
            "node_modules/esm/package.json",
            r#"{ "type": "module", "exports": "./index.js" }"#,
        ),
        (
            "node_modules/esm/index.js",
            "import inner from './inner.cjs'; export const value = inner.name;",
        ),
        ("node_modules/esm/inner.cjs", "exports.name = '+esm';"),
        (
            "graph.mjs",
            "import dep from 'dep'; import { value } from './nested.mjs';
            import data from './data.json' with { type: 'json' };
            import { createRequire } from 'node:module';
            const created = createRequire(import.meta.url)('./created.cjs');
            export default [dep.optional(), dep.lazy(), value, data.x, created].join();",
        ),
        (
            "nested.mjs",
            "export { default as value } from './ambiguous.js';",
        ),
        ("ambiguous.js", "export default 'ambiguous';"),
        ("data.json", r#"{ "x": "json" }"#),
        ("created.cjs", "module.exports = 'created';"),
        ("throws.cjs", "throw new Error('from the module');"),
        ("imports-missing.mjs", "import './missing.cjs';"),
        (
            "server.mjs",
            "import http from 'node:http';
            http.createServer(async (req, res) => {
                try {
                    const { default: value } = await import(`.${req.url}`);
                    res.end(`${value} ${globalThis.runs}`);
                } catch (error) {
                    res.end(`${error.code} ${error.message}`);
                }
            }).listen(0);",
        ),
    ]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.mjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();

    let expected = "MODULE_NOT_FOUND,lazy+esm,ambiguous,json,created 1";
    let concurrent: Vec<_> = (0..4)
        .map(|_| std::thread::spawn(move || request(port, "GET", "/graph.mjs", "")))
        .collect();
    for response in concurrent {
        assert_eq!(response.join().unwrap(), expected);
    }
    assert_eq!(request(port, "GET", "/graph.mjs", ""), expected);
    for _ in 0..2 {
        let response = request(port, "GET", "/throws.cjs", "");
        assert_eq!(response, "undefined from the module");
    }
    let missing = request(port, "GET", "/imports-missing.mjs", "");
    assert!(
        missing.starts_with("ERR_MODULE_NOT_FOUND Cannot find module './missing.cjs'"),
        "{missing}"
    );

    handle.stop();
}

/// With `--node-compat`, the modules that ES modules load through `createRequire`, and ES modules that
/// a CommonJS module `require`s, are read while the top level runs too, if string literals name them.
/// The specifiers of `require.resolve` calls are resolved.
#[test]
fn created_requires_and_required_es_modules_load_while_serving() {
    let dir = ScriptDir::new(&[
        (
            "first.cjs",
            "module.exports = 'first' + require('./nested.cjs');",
        ),
        ("nested.cjs", "module.exports = '+nested';"),
        ("second.cjs", "module.exports = 'second';"),
        (
            "lazy.cjs",
            "module.exports = () => {
                require.resolve('./unloaded.cjs');
                return require('./module.mjs').default;
            };",
        ),
        (
            "module.mjs",
            "import { value } from './value.mjs'; export default value;",
        ),
        (
            "value.mjs",
            "import dep from './dep.cjs'; export const value = dep;",
        ),
        ("dep.cjs", "module.exports = 'es module';"),
        ("unloaded.cjs", ""),
        (
            "server.mjs",
            "import http from 'node:http';
            import { createRequire } from 'node:module';
            import lazy from './lazy.cjs';
            const load = createRequire(import.meta.url);
            http.createServer((req, res) => {
                const loaded = [
                    createRequire(import.meta.url)('./first.cjs'), load('./second.cjs'), lazy(),
                ];
                res.end(loaded.join());
            }).listen(0);",
        ),
    ]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.mjs"),
        node_compat: true,
        ..Default::default()
    });
    assert_eq!(
        request(handle.port(), "GET", "/", ""),
        "first+nested,second,es module"
    );
    handle.stop();
}

/// With `--node-compat`, the work that the top level left when the server listens can block on host
/// I/O until it is finished, unless two requests are in flight. Request handlers can't.
#[test]
fn startup_work_can_block_while_one_request_is_served() {
    let handler = |start: &str| {
        format!(
            r#"import fs from 'node:fs';
            import http from 'node:http';
            const read = () => {{
                try {{ return fs.readFileSync('data.txt', 'utf8'); }} catch (error) {{ return error.code; }}
            }};
            const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
            const state = {{ requests: 0 }};
            const until = async (done) => {{ while (!done()) await sleep(5); }};
            http.createServer(async (req, res) => {{
                state.requests += 1;
                const handler = read();
                await until(() => state.started);
                await sleep(20);
                res.end(`${{handler}} ${{state.started}} ${{state.interval}}`);
            }}).listen(0, async () => {{
                await fs.promises.readFile('data.txt');
                {start}
                setInterval(() => {{ state.interval = read(); }}, 1);
            }});"#
        )
    };
    let refused = "ERR_BLOCKING_NOT_ALLOWED";
    for (requests, start, expected) in [
        (
            1,
            "await until(() => state.requests === 1); await sleep(5); state.started = read();",
            format!("{refused} data {refused}"),
        ),
        (
            2,
            "await until(() => state.requests === 2); state.started = read();",
            format!("{refused} {refused} {refused}"),
        ),
    ] {
        let source = handler(start).replace("'data.txt'", "new URL('data.txt', import.meta.url)");
        let dir = ScriptDir::new(&[("data.txt", "data"), ("server.mjs", &source)]);
        let handle = start_serve_config(RuntimeConfig {
            script_path: dir.path("server.mjs"),
            node_compat: true,
            ..Default::default()
        });
        let port = handle.port();
        let responses: Vec<_> = (0..requests)
            .map(|_| std::thread::spawn(move || request(port, "GET", "/", "")))
            .collect();
        for response in responses {
            assert_eq!(response.join().unwrap(), expected, "requests: {requests}");
        }
        handle.stop();
    }
}

/// With `--node-compat`, a served request with a body and without a `Content-Length` has the
/// `Transfer-Encoding` header, from which `body-parser` and others learn that there is a body.
#[test]
fn node_chunked_requests_have_a_transfer_encoding() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"require('http').createServer((req, res) => {
            let body = '';
            req.on('data', (chunk) => (body += chunk));
            req.on('end', () => res.end([req.headers['transfer-encoding'], body].join()));
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();

    let chunked = raw_request(
        port,
        b"POST / HTTP/1.1\r\nHost: x\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\
          Connection: close\r\n\r\n2\r\nab\r\n0\r\n\r\n",
    );
    assert!(chunked.contains("chunked,ab"), "{chunked}");
    let sized = raw_request(
        port,
        b"POST / HTTP/1.1\r\nHost: x\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\
          Connection: close\r\n\r\nab",
    );
    assert!(
        sized.ends_with(",ab") && !sized.contains("chunked,ab"),
        "{sized}"
    );

    handle.stop();
}

/// With `--node-compat`, a served request with an `Upgrade` header gets a 501 when the server has
/// `upgrade` listeners, which have no socket to take over, and goes to the `request` listener
/// otherwise.
#[test]
fn node_upgrade_requests_get_501_with_upgrade_listeners() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const http = require('http');
        const server = http.createServer((req, res) => res.end('request'));
        server.on('upgrade', () => { throw new Error('unreachable'); });
        server.listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();

    let upgrade = raw_request(
        port,
        b"GET /ws HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nConnection: close\r\n\r\n",
    );
    assert!(upgrade.starts_with("HTTP/1.1 501"), "{upgrade}");
    let plain = raw_request(
        port,
        b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(plain.ends_with("request"), "{plain}");

    handle.stop();
}

/// With `--node-compat`, the server starts if an `uncaughtException` listener handles a rejection of
/// the content script's top-level `await`, and the jobs the listener queued have run.
#[test]
fn a_handled_top_level_rejection_does_not_end_the_server() {
    let dir = ScriptDir::new(&[(
        "entry.mjs",
        r#"const seen = [];
        process.on('uncaughtException', (error) => {
            seen.push(error.message);
            process.nextTick(() => seen.push('tick'));
        });
        addEventListener('fetch', (event) => event.respondWith(new Response(seen.join(' '))));
        await new Promise((resolve) => setTimeout(resolve, 1));
        throw new Error('late');
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("entry.mjs"),
        node_compat: true,
        ..Default::default()
    });
    assert_eq!(request(handle.port(), "GET", "/", ""), "late tick");
    handle.stop();
}

/// With `--node-compat`, a served request is published on the `http.server.*` diagnostics channels,
/// and a store that a subscriber enters when it starts is current in the listener and in the
/// subscriber that adds a header to a `fetch` request, as tracing libraries rely on.
#[test]
fn node_diagnostics_channels_trace_served_requests() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const http = require('http');
        const { subscribe } = require('diagnostics_channel');
        const { AsyncLocalStorage } = require('async_hooks');
        const trace = new AsyncLocalStorage();
        const finished = [];
        subscribe('http.server.request.start', ({ request, response, socket, server: from }) => {
            const known = from === server && socket === request.socket && response.req === request;
            trace.enterWith(`${request.method} ${request.url} ${known}`);
        });
        subscribe('http.server.response.finish', ({ response }) => {
            finished.push(`${trace.getStore()} ${response.statusCode}`);
        });
        subscribe('undici:request:create', ({ request }) => request.addHeader('x-trace', trace.getStore()));
        const server = http.createServer(async (req, res) => {
            if (req.url === '/upstream') return res.end(req.headers['x-trace']);
            if (req.url === '/finished') return res.end(finished.join());
            const upstream = await fetch(`http://${req.headers.host}/upstream`);
            res.statusCode = 201;
            res.end(await upstream.text());
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();
    let get = |path: &str| {
        let head =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        raw_request(port, head.as_bytes())
    };

    let traced = get("/traced");
    assert!(traced.ends_with("GET /traced true"), "{traced}");
    let finished = get("/finished");
    assert!(
        finished.ends_with("GET /upstream true 200,GET /traced true 201"),
        "{finished}"
    );

    handle.stop();
}

/// With `--node-compat`, an `http.createServer` server responds to the served requests: the
/// request reads as an `IncomingMessage` with Node's header joining and the client's address on
/// its socket, and the `ServerResponse` sends its status, headers, and the body written whole or in
/// pieces.
#[test]
fn node_http_servers_respond_to_served_requests() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const http = require('http');
        const server = http.createServer((req, res) => {
            if (req.url.startsWith('/echo')) {
                let body = '';
                req.setEncoding('utf8');
                req.on('data', (chunk) => (body += chunk));
                req.on('end', () => {
                    res.setHeader('Content-Type', 'application/json');
                    res.end(JSON.stringify({
                        method: req.method,
                        url: req.url,
                        cookie: req.headers.cookie,
                        dup: req.headers['x-dup'],
                        body,
                        complete: req.complete,
                        remote: [req.socket.remoteAddress, req.socket.remoteFamily, typeof req.socket.remotePort],
                    }));
                });
            } else if (req.url === '/stream') {
                res.writeHead(201, { 'X-A': '1' });
                res.write('a');
                setTimeout(() => {
                    res.write('b');
                    res.end('c');
                }, 10);
            } else {
                res.statusCode = 404;
                res.setHeader('Set-Cookie', ['x=1', 'y=2']);
                res.end();
            }
        });
        server.listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();

    let echo = raw_request(
        port,
        b"POST /echo?q=1 HTTP/1.1\r\nHost: x\r\nCookie: a=1\r\nCookie: b=2\r\nX-Dup: 1\r\nX-Dup: 2\r\n\
          Content-Length: 2\r\nConnection: close\r\n\r\nhi",
    );
    assert!(echo.starts_with("HTTP/1.1 200"), "{echo}");
    assert!(
        echo.to_ascii_lowercase()
            .contains("content-type: application/json"),
        "{echo}"
    );
    assert!(
        echo.ends_with(r#"{"method":"POST","url":"/echo?q=1","cookie":"a=1; b=2","dup":"1, 2","body":"hi","complete":true,"remote":["127.0.0.1","IPv4","number"]}"#),
        "{echo}"
    );

    let stream = raw_request(
        port,
        b"GET /stream HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(stream.starts_with("HTTP/1.1 201"), "{stream}");
    assert!(stream.to_ascii_lowercase().contains("x-a: 1"), "{stream}");
    let body = &stream[stream.find("\r\n\r\n").unwrap() + 4..];
    assert_eq!(dechunk(body), "abc", "{stream}");

    let missing = raw_request(
        port,
        b"GET /missing HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    assert_eq!(
        missing.to_ascii_lowercase().matches("set-cookie:").count(),
        2,
        "{missing}"
    );

    handle.stop();
}

/// With `--node-compat` and `--web-security-restrictions`, a `ServerResponse` sends the
/// `Set-Cookie` headers a handler sets, which a web `Response`'s headers refuse.
#[test]
fn node_http_responses_send_set_cookie_under_web_security_restrictions() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"require('http').createServer((req, res) => {
            res.setHeader('Set-Cookie', ['x=1', 'y=2']);
            if (req.url === '/stream') {
                res.write('a');
                setTimeout(() => res.end('b'), 5);
            } else {
                res.end('done');
            }
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        web_security_restrictions: Some(true),
        ..Default::default()
    });
    let port = handle.port();

    for path in ["/whole", "/stream"] {
        let response = raw_request(
            port,
            format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes(),
        );
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let lower = response.to_ascii_lowercase();
        assert!(lower.contains("set-cookie: x=1"), "{response}");
        assert!(lower.contains("set-cookie: y=2"), "{response}");
    }

    handle.stop();
}

/// With `--node-compat`, a `ServerResponse` whose body another request's handler writes and ends,
/// as server-sent events fed by an `EventEmitter` are, is sent whole, and the `Content-Length` a
/// handler sets frames its streamed body and a `HEAD` response.
#[test]
fn node_http_responses_stay_open_for_other_requests() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const http = require('http');
        const { EventEmitter } = require('events');
        const bus = new EventEmitter();
        http.createServer((req, res) => {
            if (req.url === '/events') {
                res.writeHead(200, { 'Content-Type': 'text/event-stream' });
                res.write('data: open\n\n');
                bus.once('event', (text) => res.end(`data: ${text}\n\n`));
            } else if (req.url === '/emit') {
                res.end(String(bus.emit('event', 'from another request')));
            } else {
                res.setHeader('Content-Length', '5');
                res.write('he');
                setTimeout(() => res.end('llo'), 5);
            }
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();

    let mut events = TcpStream::connect(("127.0.0.1", port)).unwrap();
    events
        .write_all(b"GET /events HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut opened = Vec::new();
    let mut buf = [0u8; 1024];
    while !String::from_utf8_lossy(&opened).contains("data: open") {
        let n = events.read(&mut buf).unwrap();
        assert!(n > 0, "{}", String::from_utf8_lossy(&opened));
        opened.extend_from_slice(&buf[..n]);
    }
    // The events request's handler has no work queued until this request emits the event.
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(request(port, "GET", "/emit", ""), "true");
    let rest = read_until_eof(&mut events, PATIENCE).expect("the events response ends");
    let response = String::from_utf8_lossy(&opened).into_owned() + &String::from_utf8_lossy(&rest);
    let body = &response[response.find("\r\n\r\n").unwrap() + 4..];
    assert_eq!(
        dechunk(body),
        "data: open\n\ndata: from another request\n\n",
        "{response}"
    );

    let sized = raw_request(
        port,
        b"GET /sized HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(
        sized.to_ascii_lowercase().contains("content-length: 5"),
        "{sized}"
    );
    assert!(sized.ends_with("\r\n\r\nhello"), "{sized}");
    let head = raw_request(
        port,
        b"HEAD /sized HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(
        head.to_ascii_lowercase().contains("content-length: 5"),
        "{head}"
    );

    handle.stop();
}

/// With `--node-compat`, a child process spawned by a request that responded before the child
/// exited keeps the request's event loop running, so the child is reaped and emits `exit`.
#[cfg(unix)]
#[test]
fn node_child_processes_outlive_the_response() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const http = require('http');
        const { spawn } = require('child_process');
        const exits = [];
        http.createServer((req, res) => {
            if (req.url === '/spawn') {
                const child = spawn('sh', ['-c', 'sleep 0.2; exit 3']);
                child.on('exit', (code) => exits.push(code));
                res.end('spawned');
            } else {
                res.end(exits.join(','));
            }
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();

    assert_eq!(request(port, "GET", "/spawn", ""), "spawned");
    assert_eq!(eventually(port, "/exits", |exits| exits == "3"), "3");

    handle.stop();
}

/// With `--node-compat`, a pending `node:fs` operation keeps its request's event loop running, so a
/// `WriteStream` that requests write to after their responses keeps writing every chunk.
#[test]
fn node_fs_operations_outlive_the_response() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const http = require('http');
        const fs = require('fs');
        const path = require('path');
        const file = path.join(__dirname, 'log.txt');
        fs.writeFileSync(file, '');
        const log = fs.createWriteStream(file, { flags: 'a' });
        http.createServer(async (req, res) => {
            if (req.url === '/read') {
                res.end(await fs.promises.readFile(file, 'utf8'));
                return;
            }
            log.write(`${req.url} 1\n`);
            log.write(`${req.url} 2\n`);
            res.end('ok');
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();

    assert_eq!(request(port, "GET", "/a", ""), "ok");
    assert_eq!(request(port, "GET", "/b", ""), "ok");
    let expected = "/a 1\n/a 2\n/b 1\n/b 2\n";
    assert_eq!(eventually(port, "/read", |log| log == expected), expected);

    handle.stop();
}

/// With `--node-compat`, the writes of a served `ServerResponse` are checked as Node.js's `write_`
/// checks them, and its header values leniently under the server's `httpValidation`: `null` chunks,
/// bodies that a status or `HEAD` doesn't allow under `rejectNonStandardBodyWrites`, a
/// `strictContentLength` body that doesn't match its `Content-Length`, and writes after `destroy`.
#[test]
fn node_served_response_writes_are_checked() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const http = require('http');
        const results = [];
        const check = (name, f) => {
            try {
                results.push(`${name}: ${f()}`);
            } catch (e) {
                results.push(`${name}: ${e.code}`);
            }
        };
        http.createServer({ rejectNonStandardBodyWrites: true, httpValidation: 'relaxed' }, (req, res) => {
            if (req.url === '/lenient') {
                check('lenient', () => res.setHeader('X-A', 'a\x01b').getHeader('X-A') === 'a\x01b');
                res.end();
            } else if (req.url === '/204') {
                res.writeHead(204);
                check('204', () => res.write('x'));
                res.end();
            } else if (req.url === '/null') {
                check('null', () => res.write(null));
                res.end();
            } else if (req.url === '/strict') {
                res.strictContentLength = true;
                res.setHeader('Content-Length', 5);
                check('long', () => res.write('abcdef'));
                check('short', () => res.end('ab'));
                res.destroy();
            } else if (req.url === '/destroyed') {
                res.destroy();
                check('destroyed', () => res.write('x', (e) => results.push(`callback: ${e.code}`)));
            } else {
                res.end(results.join('\n'));
            }
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();

    for path in ["/lenient", "/204", "/null", "/strict", "/destroyed"] {
        let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        raw_request(port, request.as_bytes());
    }
    let head = raw_request(
        port,
        b"HEAD /204 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(head.starts_with("HTTP/1.1 204"), "{head}");
    let expected = "lenient: true\n204: ERR_HTTP_BODY_NOT_ALLOWED\nnull: ERR_STREAM_NULL_VALUES\n\
                    long: true\n\
                    short: ERR_HTTP_CONTENT_LENGTH_MISMATCH\ndestroyed: false\n\
                    callback: ERR_STREAM_DESTROYED\n204: ERR_HTTP_BODY_NOT_ALLOWED";
    assert_eq!(
        eventually(port, "/report", |report| report == expected),
        expected
    );

    handle.stop();
}

/// With `--node-compat`, a request whose handler destroys it or rejects gets a 500, a handler can
/// respond to a request with a malformed body, a header value that can't be sent throws, and a
/// `Trailer` header is sent.
#[test]
fn node_http_responses_of_failed_handlers() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const http = require('http');
        http.createServer(async (req, res) => {
            if (req.url === '/destroy') {
                req.on('error', () => {});
                req.destroy(new Error('gone'));
            } else if (req.url === '/reject') {
                await null;
                throw new Error('rejected');
            } else if (req.url === '/malformed') {
                try {
                    for await (const _ of req);
                } catch {
                    res.statusCode = 413;
                    res.end('malformed');
                }
            } else if (req.url === '/header') {
                const list = ['a'];
                res.setHeader('X-List', list);
                list.push('b\r\nX-Other: 1');
                try {
                    res.end();
                } catch (error) {
                    res.removeHeader('X-List');
                    res.end(error.code);
                }
            } else {
                res.setHeader('Trailer', 'X-T');
                res.write('a');
                res.end('b');
            }
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();
    let get = |path: &str| {
        let head = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        raw_request(port, head.as_bytes())
    };

    for path in ["/destroy", "/reject"] {
        let response = get(path);
        assert!(response.starts_with("HTTP/1.1 500"), "{path}: {response}");
    }
    let header = get("/header");
    assert!(header.ends_with("ERR_INVALID_CHAR"), "{header}");
    let malformed = raw_request(
        port,
        b"POST /malformed HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
    );
    assert!(malformed.starts_with("HTTP/1.1 413"), "{malformed}");
    let trailer = get("/trailer");
    assert!(trailer.starts_with("HTTP/1.1 200"), "{trailer}");
    assert!(
        trailer.to_ascii_lowercase().contains("trailer: x-t"),
        "{trailer}"
    );

    handle.stop();
}

/// With `--node-compat`, a signal listener added by the top level is called while the server runs,
/// without a timer or another task that keeps the script's event loop running.
#[cfg(unix)]
#[test]
fn a_top_level_signal_listener_is_called_while_serving() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"let calls = 0;
        process.on('SIGUSR2', () => calls++);
        require('http').createServer((req, res) => {
            if (req.url === '/signal') process.kill(process.pid, 'SIGUSR2');
            res.end(String(calls));
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();

    for expected in ["1", "2"] {
        request(port, "GET", "/signal", "");
        let calls = eventually(port, "/calls", |calls| calls == expected);
        assert_eq!(calls, expected);
    }

    handle.stop();
}

/// With `--node-compat`, a client that disconnects closes the socket, the response and the request,
/// with Node.js's order of events, before the response's head is sent, while the client uploads,
/// and while a started response is idle.
#[test]
fn node_http_requests_are_aborted_when_the_client_disconnects() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const http = require('http');
        const log = {};
        http.createServer((req, res) => {
            if (req.url.startsWith('/log')) {
                res.end((log[req.url.slice(4)] ?? []).join());
                return;
            }
            const events = (log[req.url] = ['start']);
            req.on('aborted', () => events.push('aborted'));
            req.on('error', (error) => events.push(`${error.code} ${error.message}`));
            req.on('close', () => events.push('req close'));
            req.signal.addEventListener('abort', () => events.push('signal'));
            res.on('close', () => events.push('res close'));
            req.socket.on('close', () => events.push('socket close'));
            if (req.url === '/idle') res.write('started');
            else req.resume();
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();

    for (path, request) in [
        ("/get", "GET /get HTTP/1.1\r\nHost: x\r\n\r\n"),
        (
            "/post",
            "POST /post HTTP/1.1\r\nHost: x\r\nContent-Length: 100\r\n\r\nab",
        ),
        ("/idle", "GET /idle HTTP/1.1\r\nHost: x\r\n\r\n"),
    ] {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let log = format!("/log{path}");
        let started = eventually(port, &log, |log| !log.is_empty());
        assert!(started.starts_with("start"), "{path}: {started}");
        if path == "/idle" {
            let mut received = [0; 1024];
            assert!(stream.read(&mut received).unwrap() > 0);
        }
        drop(stream);
        let expected = if path == "/get" {
            // The request was read completely before the client disconnected.
            "start,req close,res close,signal,socket close"
        } else {
            "start,aborted,signal,res close,socket close,ECONNRESET aborted,req close"
        };
        let events = eventually(port, &log, |log| log.len() >= expected.len());
        assert_eq!(events, expected, "{path}");
    }

    handle.stop();
}

/// With `--node-compat`, timers and other work of a request keep running after its response was
/// sent, and after its client disconnected.
#[test]
fn node_work_continues_after_the_response() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const http = require('http');
        const { setTimeout: delay } = require('timers/promises');
        const log = [];
        http.createServer(async (req, res) => {
            if (req.url === '/log') {
                res.end(log.join());
            } else if (req.url === '/end') {
                res.on('finish', () => setTimeout(() => log.push('finish'), 40));
                res.end('ended');
                await delay(20);
                log.push('end');
            } else {
                res.write('x');
                while (!res.destroyed) await delay(5);
                await delay(20);
                log.push('left');
            }
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();

    assert_eq!(request(port, "GET", "/end", ""), "ended");
    let expected = "end,finish";
    assert_eq!(eventually(port, "/log", |log| log == expected), expected);

    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .write_all(b"GET /loop HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let mut received = [0; 1024];
    assert!(stream.read(&mut received).unwrap() > 0);
    drop(stream);
    let expected = "end,finish,left";
    assert_eq!(eventually(port, "/log", |log| log == expected), expected);

    handle.stop();
}

/// With `--node-compat`, the options and events of an `http.Server` apply to served requests: the
/// message classes, `highWaterMark`, `connection` with the request's socket, `checkContinue`,
/// `checkExpectation`, `timeout`, `getConnections` and `listen` errors. `req.url` is the request
/// target as received, trailers are received and sent, and `node:https` and `node:http2` servers serve
/// requests too.
#[test]
fn node_http_server_features_apply_to_served_requests() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const http = require('http');
        const https = require('https');
        const http2 = require('http2');
        class Request extends http.IncomingMessage { get custom() { return 'request'; } }
        class Response extends http.ServerResponse { custom() { return 'response'; } }
        const results = [];
        let sockets = 0;
        const server = http.createServer({
            IncomingMessage: Request, ServerResponse: Response, highWaterMark: 10,
        }, (req, res) => {
            if (req.url === '/results') {
                res.end(results.join());
            } else if (req.url === '/classes') {
                res.end([req.custom, res.custom(), req.socket === res.socket, req.socket.server === server].join());
            } else if (req.url === '/drain') {
                const first = res.write('x'.repeat(20));
                res.once('drain', () => res.end(` ${first} ${res.writableNeedDrain}`));
            } else if (req.url === '/trailers') {
                req.resume().on('end', () => {
                    res.write('a');
                    res.addTrailers({ 'X-T': req.trailers['x-request'] });
                    res.end();
                });
            } else if (req.url === '/timeout') {
                res.setTimeout(20, (socket) => res.end(`timeout ${socket === res.socket}`));
            } else if (req.url === '/connections') {
                server.getConnections((error, count) => res.end(`${count} ${sockets}`));
            } else {
                res.end(req.url);
            }
        });
        server.on('connection', () => sockets++);
        server.on('checkContinue', (req, res) => {
            res.writeContinue(() => res.end('continue'));
        });
        server.on('checkExpectation', (req, res) => {
            res.statusCode = 417;
            res.end('expectation');
        });
        server.listen(0, () => {
            const { port } = server.address();
            results.push(port > 0);
            http.createServer().on('error', (error) => results.push(error.code)).listen(port);
            try {
                server.listen(0);
            } catch (error) {
                results.push(error.code);
            }
        });
        https.createServer((req, res) => res.end('https')).listen(8443);
        http2.createServer((req, res) => res.end('http2')).listen(8444);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();
    let send = |target: &str, headers: &str| {
        let head = format!("GET {target} HTTP/1.1\r\nConnection: close\r\n{headers}\r\n");
        raw_request(port, head.as_bytes())
    };

    let results = "true,ERR_SERVER_ALREADY_LISTEN,EADDRINUSE";
    assert_eq!(eventually(port, "/results", |log| log == results), results);
    assert_eq!(
        request(port, "GET", "/classes", ""),
        "request,response,true,true"
    );
    assert_eq!(
        dechunk(&request(port, "GET", "/drain", "")),
        format!("{} false false", "x".repeat(20))
    );
    assert_eq!(request(port, "GET", "/timeout", ""), "timeout true");
    let connections = request(port, "GET", "/connections", "");
    let (open, total) = connections.split_once(' ').unwrap();
    assert_eq!(open, "1");
    assert!(total.parse::<u32>().unwrap() > 4, "{connections}");

    for (target, headers, expected) in [
        (
            "/a/../b?x=%7Ey&z=a|b",
            "Host: x\r\n",
            "\r\n\r\n/a/../b?x=%7Ey&z=a|b",
        ),
        (
            "/",
            "Host: x\r\nExpect: 100-continue\r\n",
            "\r\n\r\ncontinue",
        ),
        ("/", "Host: x\r\nExpect: other\r\n", "\r\n\r\nexpectation"),
        ("/", "Host: x:8443\r\n", "\r\n\r\nhttps"),
        ("/", "Host: x:8444\r\n", "\r\n\r\nhttp2"),
    ] {
        let response = send(target, headers);
        assert!(
            response.ends_with(expected),
            "{target} {headers}: {response}"
        );
    }
    let trailers = raw_request(
        port,
        b"POST /trailers HTTP/1.1\r\nHost: x\r\nTE: trailers\r\nConnection: TE, close\r\n\
          Trailer: x-request\r\nTransfer-Encoding: chunked\r\n\r\n\
          1\r\na\r\n0\r\nx-request: v\r\n\r\n",
    );
    assert!(
        trailers
            .to_ascii_lowercase()
            .ends_with("0\r\nx-t: v\r\n\r\n"),
        "{trailers}"
    );

    handle.stop();
}

/// With `--node-compat`, each request served by a `node:http2` server is a stream of a separate
/// `ServerHttp2Session`, with its body and trailers. A stream closed without a response results in a
/// 500 response, and streams can't be pushed. The status of a gRPC response without a body is sent in
/// the trailers.
#[test]
fn node_http2_servers_serve_requests() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const http2 = require('http2');
        const server = http2.createServer();
        const sessions = new Set();
        server.on('session', (session) => sessions.add(session));
        server.on('stream', (stream, headers) => {
            stream.on('error', () => {});
            const path = headers[':path'];
            if (path === '/reset') {
                stream.close(http2.constants.NGHTTP2_INTERNAL_ERROR);
            } else if (path === '/echo') {
                stream.respond({ ':status': 201 });
                stream.pipe(stream);
            } else if (path === '/trailers') {
                stream.respond({ ':status': 200, trailer: 'x-t' }, { waitForTrailers: true });
                stream.on('wantTrailers', () => stream.sendTrailers({ 'x-t': 'v' }));
                stream.end('a');
            } else if (path === '/request-trailers') {
                stream.on('trailers', (trailers) => stream.end(trailers['x-t']));
                stream.respond();
                stream.resume();
            } else if (path === '/grpc') {
                const grpc = { 'content-type': 'application/grpc+proto', 'grpc-status': '5', 'x-t': 'v' };
                stream.respond({ ':status': 200, ...grpc }, { endStream: true });
            } else if (path === '/info') {
                stream.respond({ 'x-a': ['1', '2'], date: 'now' });
                stream.end([headers[':method'], headers[':authority'], headers['x-b'], stream.pushAllowed,
                    sessions.has(stream.session)].join());
            }
        });
        server.listen(8080);
        http2.createServer(async (req, res) => {
            let length = 0;
            for await (const chunk of req) length += chunk.length;
            res.writeHead(202, { 'x-version': req.httpVersion });
            res.write('a');
            res.end(`${req.method} ${req.url} ${length}`);
        }).listen(8081);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });
    let port = handle.port();
    let send = |head: &str, body: &str| {
        let length = body.len();
        let request = format!(
            "{head}Connection: close, TE\r\nTE: trailers\r\nContent-Length: {length}\r\n\r\n{body}"
        );
        raw_request(port, request.as_bytes())
    };

    let info = send("GET /info HTTP/1.1\r\nHost: a:8080\r\nX-B: b\r\n", "");
    assert!(info.starts_with("HTTP/1.1 200 OK\r\n"), "{info}");
    assert!(info.contains("GET,a:8080,b,false,true"), "{info}");
    assert!(
        info.to_ascii_lowercase().contains("x-a: 1\r\nx-a: 2\r\n"),
        "{info}"
    );
    let body = "0123456789".repeat(20_000);
    let echo = send("POST /echo HTTP/1.1\r\nHost: a:8080\r\n", &body);
    assert!(echo.starts_with("HTTP/1.1 201 Created\r\n"), "{echo}");
    let (_, chunks) = echo.split_once("\r\n\r\n").unwrap();
    assert_eq!(dechunk(chunks), body);
    let reset = send("GET /reset HTTP/1.1\r\nHost: a:8080\r\n", "");
    assert!(reset.starts_with("HTTP/1.1 500 "), "{reset}");
    let trailers = send("GET /trailers HTTP/1.1\r\nHost: a:8080\r\n", "");
    assert!(trailers.ends_with("0\r\nx-t: v\r\n\r\n"), "{trailers}");
    let received = raw_request(
        port,
        b"POST /request-trailers HTTP/1.1\r\nHost: a:8080\r\nConnection: close\r\nTrailer: x-t\r\n\
          Transfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\nx-t: sent\r\n\r\n",
    );
    assert!(received.contains("sent"), "{received}");
    let grpc = send("POST /grpc HTTP/1.1\r\nHost: a:8080\r\n", "");
    let expected = "0\r\ngrpc-status: 5\r\nx-t: v\r\n\r\n";
    assert!(grpc.ends_with(expected), "{grpc}");
    let compat = send("PUT /p?q HTTP/1.1\r\nHost: a:8081\r\n", "12345");
    assert!(compat.starts_with("HTTP/1.1 202 Accepted\r\n"), "{compat}");
    assert!(compat.contains("x-version: 2.0\r\n"), "{compat}");
    assert!(compat.contains("PUT /p?q 5"), "{compat}");

    handle.stop();
}

/// With `--node-compat`, a request to a `node:http2` server gets a complete response, a 500, or an
/// incomplete body, however its stream, its session or its body end. The session ends with it.
#[test]
fn node_http2_requests_end_with_their_streams_and_sessions() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const fs = require('fs');
        const http2 = require('http2');
        const sessions = new Set();
        const grpcStatus = { 'grpc-status': '5', 'x-t': 'v' };
        const handlers = {
            '/res-destroy': (stream, req, res) => res.destroy(),
            '/req-destroy': (stream, req, res) => (req.destroy(), setTimeout(() => res.end('whole'), 20)),
            '/close': (stream) => stream.close(),
            '/destroy': (stream) => stream.destroy(),
            '/session': (stream) => stream.session.destroy(),
            '/partial': (stream, req, res) => (res.write('part'), setTimeout(() => stream.destroy(), 20)),
            '/partial-session': (stream, req, res) =>
                (res.write('part'), setTimeout(() => stream.session.destroy(), 20)),
            '/too-short': (stream, req, res) => (res.writeHead(200, { 'content-length': 10 }), res.end('part')),
            '/ended': (stream, req, res) => (res.end('whole'), stream.session.close()),
            '/finished': (stream, req, res) => (res.end('whole'), res.on('finish', () => stream.session.destroy())),
            '/upload': (stream, req, res) => req.resume().on('end', () => res.end('whole')),
            '/paused': (stream, req, res) => {
                req.once('data', () => (req.pause(), res.writeHead(413), res.end('whole')));
            },
            '/slow-reader': async (stream, req, res) => {
                res.end('whole');
                // As in Node.js, the loop can end with an error once the stream closed.
                handlers.read = 0;
                for await (const chunk of req) {
                    handlers.read += chunk.length;
                    await new Promise((resolve) => setTimeout(resolve, 1));
                }
            },
            '/trailers': (stream, req, res) => (res.addTrailers({ 'x-t': 'v' }), res.write('a'), res.end('b')),
            '/grpc-web': (stream) =>
                stream.respond({ 'content-type': 'application/grpc-web', ...grpcStatus }, { endStream: true }),
            '/grpc-head': (stream) =>
                stream.respond({ 'content-type': 'application/grpc', ...grpcStatus }, { endStream: true }),
            '/fs': (stream) => {
                const { open } = fs;
                fs.open = (path, flags, callback) => ((fs.open = open), setImmediate(callback, null, undefined));
                stream.on('error', () => {});
                stream.respondWithFile(__filename);
                setTimeout(() => stream.destroy(), 20);
            },
            '/te': (stream, req, res) => res.end(`te=${req.headers.te} hop=${req.headers['x-hop']}`),
            '/state': (stream, req, res) =>
                server.getConnections((error, count) => res.end(`${sessions.size},${count},${handlers.read}`)),
        };
        const server = http2.createServer((req, res) => {
            req.on('error', () => {});
            res.on('error', () => {});
            handlers[req.url](req.stream, req, res);
        });
        server.on('session', (session) => {
            sessions.add(session);
            session.on('error', () => {});
            session.on('close', () => sessions.delete(session));
        });
        process.on('uncaughtException', () => {});
        server.listen(0);
        "#,
    )]);
    let limits = "--max-request-body-bytes 4MiB --request-read-timeout 0.5";
    let mut config = RuntimeConfig::from_arg_string(limits).expect("the limit flags parse");
    config.script_path = dir.path("server.cjs");
    config.node_compat = true;
    let handle = start_serve_config(config);
    let port = handle.port();
    let send = |method: &str, path: &str, headers: &str, body: &str| {
        let length = body.len();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\n{headers}Content-Length: {length}\r\n\r\n{body}"
        );
        raw_request_within(port, request.as_bytes(), Duration::from_secs(10))
            .unwrap_or_else(|| panic!("{path} didn't get a response"))
    };
    let close = "Connection: close\r\n";
    let get = |path: &str| send("GET", path, close, "");

    for path in [
        "/res-destroy",
        "/close",
        "/destroy",
        "/session",
        "/too-short",
    ] {
        let response = get(path);
        assert!(response.starts_with("HTTP/1.1 500 "), "{path}: {response}");
    }
    for path in ["/partial", "/partial-session"] {
        let response = get(path);
        assert!(response.starts_with("HTTP/1.1 200 "), "{path}: {response}");
        assert!(response.contains("part"), "{path}: {response}");
        assert!(!response.ends_with("0\r\n\r\n"), "{path}: {response}");
    }
    for path in ["/ended", "/finished", "/req-destroy"] {
        let response = get(path);
        assert!(response.contains("whole"), "{path}: {response}");
    }
    let large = "x".repeat(1 << 20);
    let paused = send("POST", "/paused", close, &large);
    assert!(paused.starts_with("HTTP/1.1 413 "), "{paused}");
    let slow = send("POST", "/slow-reader", close, &large);
    assert!(slow.contains("whole"), "{slow}");

    // Bodies that are too large, or stop arriving.
    let too_large = "x".repeat(5 << 20);
    let chunked = format!(
        "POST /upload HTTP/1.1\r\nHost: x\r\n{close}Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{too_large}\r\n0\r\n\r\n",
        too_large.len()
    );
    let stalled =
        format!("POST /upload HTTP/1.1\r\nHost: x\r\n{close}Content-Length: 9\r\n\r\npart");
    for request in [chunked, stalled] {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _ = stream.write_all(request.as_bytes());
        let response = read_until_eof(&mut stream, Duration::from_secs(10));
        assert!(response.is_some(), "the connection stayed open");
    }

    let trailers = send(
        "GET",
        "/trailers",
        "Connection: close, TE\r\nTE: trailers\r\n",
        "",
    );
    assert!(trailers.contains("trailer: x-t\r\n"), "{trailers}");
    assert!(trailers.ends_with("0\r\nx-t: v\r\n\r\n"), "{trailers}");
    for (method, path) in [("POST", "/grpc-web"), ("HEAD", "/grpc-head")] {
        let response = send(method, path, close, "");
        assert!(
            response.contains("grpc-status: 5\r\nx-t: v\r\n"),
            "{path}: {response}"
        );
    }
    let response = send(
        "GET",
        "/te",
        "TE: deflate, gzip;q=0.3\r\nX-Hop: 1\r\nConnection: x-hop, close\r\n",
        "",
    );
    assert!(
        response.contains("te=undefined hop=undefined"),
        "{response}"
    );
    let response = send(
        "GET",
        "/te",
        "TE: deflate, trailers\r\nConnection: close\r\n",
        "",
    );
    assert!(response.contains("te=trailers"), "{response}");
    let response = get("/fs");
    assert!(response.starts_with("HTTP/1.1 500 "), "{response}");
    let header = format!("{close}X-Large: {}\r\n", "x".repeat(70_000));
    let response = send("GET", "/te", &header, "");
    assert!(response.starts_with("HTTP/1.1 "), "{response}");

    // Only the session of this request is left, and the slow reader got most of the body.
    let is_settled = |state: &str| {
        let read = state
            .strip_prefix("1,1,")
            .and_then(|read| read.parse().ok());
        read.is_some_and(|read: usize| read > large.len() / 2)
    };
    let state = eventually(port, "/state", is_settled);
    assert!(is_settled(&state), "{state}");

    handle.stop();
}

/// With `--node-compat`, a response sent before a large request body was received reaches the
/// client, since the rest of the body is read and dropped.
#[test]
fn node_http_early_responses_to_large_uploads_arrive() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"require('http').createServer((req, res) => {
            res.statusCode = 413;
            res.end('too large');
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });

    let body = "x".repeat(2 << 20);
    let response = raw_request(
        handle.port(),
        format!(
            "POST / HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    );
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
    assert!(response.ends_with("too large"), "{response}");

    handle.stop();
}

/// With `--node-compat`, a handler whose `stream.pipeline` from the request failed can still respond,
/// since `pipeline` detaches the request from its socket.
#[test]
fn node_http_handlers_can_respond_after_a_failed_pipeline() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const { pipeline, Transform } = require('stream');
        require('http').createServer((req, res) => {
            const refuse = new Transform({ transform: (c, e, callback) => callback(new Error('limit')) });
            pipeline(req, refuse, (error) => {
                res.statusCode = 413;
                res.end(error.message);
            });
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });

    let response = raw_request(
        handle.port(),
        b"POST / HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 3\r\n\r\nabc",
    );
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
    assert!(response.ends_with("limit"), "{response}");

    handle.stop();
}

/// Send a request for `path` with the host `x` to `port`, and return the response.
fn close_request(port: u16, path: &str) -> String {
    let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    raw_request(port, request.as_bytes())
}

/// With `--node-compat`, handling a request calls the methods of the request, the response and the
/// socket that code replaced on the object, in a subclass or on a prototype. A method that is called
/// without looking for a replacement is missing from the recorded calls.
#[test]
fn node_http_calls_replaced_methods_of_served_requests() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"const http = require('http');
        const { EventEmitter } = require('events');
        let calls = [];
        const record = (object, names, label) => {
            for (const name of names) {
                const original = object[name];
                object[name] = function (...args) {
                    calls.push(`${label}.${name}` + (name === 'emit' ? ` ${args[0]}` : ''));
                    return original.apply(this, args);
                };
            }
        };
        class Response extends http.ServerResponse {
            assignSocket(socket) {
                this.assigned = true;
                return super.assignSocket(socket);
            }
            writeHead(...args) {
                this.setHeader('x-sub', String(this.assigned));
                return super.writeHead(...args);
            }
        }
        http.createServer({ ServerResponse: Response }, (req, res) => {
            const { url } = req;
            if (url === '/calls') {
                return res.end(calls.join());
            }
            calls = [];
            if (url === '/own') {
                record(res, ['writeHead', 'end', 'detachSocket', 'emit'], 'res');
                record(req, ['_dump', 'removeAllListeners', 'resume', 'destroy', '_destroy'], 'req');
                record(req.socket, ['emit'], 'socket');
            } else if (url === '/proto') {
                const { emit } = EventEmitter.prototype;
                const { writeHead } = http.ServerResponse.prototype;
                EventEmitter.prototype.emit = function (name, ...args) {
                    if (this === res) calls.push(`emit ${name}`);
                    return emit.call(this, name, ...args);
                };
                http.ServerResponse.prototype.writeHead = function (...args) {
                    calls.push('writeHead');
                    return writeHead.apply(this, args);
                };
                res.on('close', () => {
                    EventEmitter.prototype.emit = emit;
                    http.ServerResponse.prototype.writeHead = writeHead;
                });
            }
            res.end('body');
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });

    let own = "res.end,res.writeHead,res.emit prefinish,res.emit finish,req._dump,\
               req.removeAllListeners,req.resume,res.detachSocket,res.emit close,\
               socket.emit close,req.destroy,req._destroy";
    let proto = "writeHead,emit prefinish,emit finish,emit close";
    for (path, calls) in [("/own", own), ("/proto", proto), ("/none", "")] {
        let response = close_request(handle.port(), path);
        assert!(response.starts_with("HTTP/1.1 200"), "{path}: {response}");
        assert!(response.contains("x-sub: true"), "{path}: {response}");
        assert!(response.ends_with("body"), "{path}: {response}");
        let recorded = close_request(handle.port(), "/calls");
        let recorded = recorded.split_once("\r\n\r\n").expect("a header block").1;
        assert_eq!(recorded, calls, "{path}");
    }

    handle.stop();
}

/// With `--node-compat`, the socket of a served request is an emitter from the start, although it
/// only gets the own properties of an emitter when they are first used.
#[test]
fn node_http_sockets_of_served_requests_are_emitters() {
    let dir = ScriptDir::new(&[(
        "server.cjs",
        r#"let closed = [];
        require('http').createServer((req, res) => {
            const { socket } = req;
            if (req.url === '/closed') return res.end(closed.join());
            const seen = [socket.listenerCount('custom'), socket.emit('custom')];
            socket.setMaxListeners(3);
            if (req.url === '/events') {
                seen.push(Object.getPrototypeOf(socket._events), socket._eventsCount);
            }
            socket.on('custom', (value) => seen.push(value));
            socket.once('close', (hadError) => closed.push(`${req.url} ${hadError}`));
            seen.push(socket.emit('custom', 'heard'), socket.eventNames(), socket.getMaxListeners());
            socket.removeAllListeners('custom');
            seen.push(socket.emit('custom', 'unheard'), Object.hasOwn(socket, '_events'));
            res.end(JSON.stringify(seen));
        }).listen(0);
        "#,
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.cjs"),
        node_compat: true,
        ..Default::default()
    });

    let response = close_request(handle.port(), "/");
    let expected = r#"[0,false,"heard",true,["custom","close"],3,false,true]"#;
    assert!(response.ends_with(expected), "{response}");
    let response = close_request(handle.port(), "/events");
    let expected = r#"[0,false,null,0,"heard",true,["custom","close"],3,false,true]"#;
    assert!(response.ends_with(expected), "{response}");
    let response = close_request(handle.port(), "/closed");
    assert!(response.ends_with("/ false,/events false"), "{response}");

    handle.stop();
}

/// Successive requests get the URLs their own targets and hosts give, although the origin of the
/// last request is only parsed once.
#[test]
fn request_urls_are_parsed_for_each_request() {
    let dir = ScriptDir::new(&[(
        "server.js",
        "addEventListener('fetch', (e) => e.respondWith(new Response(e.request.url)));",
    )]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.js"),
        ..Default::default()
    });

    for (host, target, url) in [
        ("a.test", "/", "http://a.test/"),
        ("a.test", "/x/../y?q=/../z", "http://a.test/y?q=/../z"),
        ("a.test", "/y", "http://a.test/y"),
        ("a.test", "//b.test/y", "http://a.test//b.test/y"),
        ("a.test", "/%2e%2e/z", "http://a.test/z"),
        ("A.test:80", "/y", "http://a.test/y"),
        ("a.test:81", "/y?", "http://a.test:81/y?"),
        ("a.test", "/y", "http://a.test/y"),
    ] {
        let request = format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
        let response = raw_request(handle.port(), request.as_bytes());
        let body = response.split_once("\r\n\r\n").expect("a header block").1;
        assert_eq!(body, url, "{host} {target}");
    }

    handle.stop();
}

/// With `--allow-blocking-host-io`, `fs.watchFile` reports changes to every request that watches a
/// file, also if an earlier request left a watcher of the same file running.
#[test]
fn watch_file_reports_changes_in_each_served_request() {
    let dir = ScriptDir::new(&[
        ("watched.txt", ""),
        (
            "entry.mjs",
            r#"import fs from 'node:fs';
        const file = import.meta.dirname + '/watched.txt';
        let text = '';
        addEventListener('fetch', (event) => event.respondWith((async () => {
            let changes = 0;
            const changed = new Promise((resolve) => {
                fs.watchFile(file, { interval: 10 }, () => {
                    changes++;
                    resolve();
                });
            });
            // The first poll only records the stats, so the file grows until a change is reported.
            const writer = setInterval(() => fs.writeFileSync(file, (text += 'x')), 20);
            await Promise.race([changed, new Promise((resolve) => setTimeout(resolve, 5000))]);
            clearInterval(writer);
            return new Response(String(Math.min(changes, 1)));
        })()));
        "#,
        ),
    ]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("entry.mjs"),
        node_compat: true,
        allow_blocking_host_io: true,
        ..Default::default()
    });
    let port = handle.port();
    for _ in 0..2 {
        assert_eq!(request(port, "GET", "/", ""), "1");
    }
    handle.stop();
}

/// The `node:http` client scenarios, whose requests the runtime's HTTP client sends.
#[test]
fn node_http_client_requests() {
    let dir = ScriptDir::new(&[("server.mjs", node_http_client::SCRIPT)]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.mjs"),
        node_compat: true,
        ..Default::default()
    });
    node_http_client::check(handle.port(), false);
    handle.stop();
}

/// With `--node-compat`, requests share a socket that an earlier request opened, whose response was
/// sent or whose client disconnected before that.
#[test]
fn node_requests_share_sockets() {
    let dir = ScriptDir::new(&[("server.mjs", node_shared_socket::SCRIPT)]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.mjs"),
        node_compat: true,
        ..Default::default()
    });
    node_shared_socket::check(handle.port());

    let upstream = node_shared_socket::start_upstream();
    let mut stream = TcpStream::connect(("127.0.0.1", handle.port())).unwrap();
    stream
        .write_all(format!("GET /left/none?{upstream} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    drop(stream);
    std::thread::sleep(Duration::from_millis(100));
    let path = format!("/left/end?{upstream}");
    assert_eq!(request(handle.port(), "GET", &path, ""), "1:2");

    handle.stop();
}

/// With `--node-compat`, `--waituntil-timeout` ends the work of earlier requests once no request was
/// in progress for that long. A socket that such a request opened then fails with `ECONNRESET`
/// when it is written to.
#[test]
fn a_waituntil_timeout_ends_idle_node_work() {
    let dir = ScriptDir::new(&[("server.mjs", node_shared_socket::SCRIPT)]);
    let handle = start_serve_config(RuntimeConfig {
        script_path: dir.path("server.mjs"),
        node_compat: true,
        waituntil_timeout: Some(Duration::from_millis(500)),
        ..Default::default()
    });
    let upstream = node_shared_socket::start_upstream();
    let path = format!("/shared/end?{upstream}");
    let get = || request(handle.port(), "GET", &path, "");
    for count in 1..=4 {
        assert_eq!(get(), format!("1:{count}"));
        std::thread::sleep(Duration::from_millis(200));
    }
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(get(), "ECONNRESET");
    assert_eq!(get(), "2:1");
    handle.stop();
}

/// A proxied response with a content coding is sent as the upstream sent it. A clone of the response
/// shares its decoded bytes, so it is sent without the coding and the encoded length.
#[test]
fn serve_forwards_encoded_responses_and_decodes_their_clones() {
    // `hello ` twenty times.
    const GZIP: &[u8] = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\xcb\x48\xcd\xc9\xc9\x57\xc8\xa0\
        \x3b\x09\x00\x2f\xfa\xf8\x48\x78\x00\x00\x00";
    let (listener, upstream) = bind_local();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let _ = stream.read(&mut [0u8; 1024]);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                GZIP.len()
            );
            let _ = stream.write_all(&[head.as_bytes(), GZIP].concat());
        }
    });
    let handle = start_serve(&format!(
        "addEventListener('fetch', (e) => e.respondWith((async () => {{
            const response = await fetch('http://127.0.0.1:{upstream}/');
            return e.request.url.endsWith('/clone') ? response.clone() : response;
        }})()))"
    ));
    let response = |path| {
        let bytes = raw_response_within(handle.port(), "GET", path, "", PATIENCE).unwrap();
        let end = bytes.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
        (head, bytes[end..].to_vec())
    };

    let (head, body) = response("/");
    assert!(head.contains("content-encoding: gzip"), "{head}");
    assert_eq!(body, GZIP);

    let (head, body) = response("/clone");
    assert!(!head.contains("content-encoding"), "{head}");
    let body = String::from_utf8(body).unwrap();
    assert_eq!(dechunk(&body), "hello ".repeat(20));

    handle.stop();
}
