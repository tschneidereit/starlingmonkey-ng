// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Native `WebSocket` tests for `wss:` URLs, against in-process loopback servers. The certificates
//! are those of the TLS tests of the `platform` crate, whose root the runtime trusts through
//! `NODE_EXTRA_CA_CERTS`.

#![cfg(not(target_arch = "wasm32"))]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Once;

use core_runtime::event_loop::{run_to_completion, with_event_loop, EventLoop};
use core_runtime::runtime::{clear_global_initializers, Runtime};
use js::conversion::FromJSVal;
use platform::tls::{
    certificate_chain, private_key, Context, ContextOptions, Identity, ServerOptions, Session,
    TrustSource, Version,
};

/// The path of a certificate of the TLS tests.
fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../platform/tests/fixtures/tls")
        .join(name)
}

/// The server's end of a TLS connection.
struct ServerStream {
    stream: TcpStream,
    session: Session,
    context: Context,
    received: Vec<u8>,
}

impl ServerStream {
    fn send_outgoing(&mut self) -> std::io::Result<()> {
        self.stream.write_all(&self.session.take_outgoing())
    }
}

impl Read for ServerStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        while self.received.is_empty() {
            let mut chunk = [0; 4096];
            let length = self.stream.read(&mut chunk)?;
            if length == 0 {
                return Ok(0);
            }
            let result = self.session.receive(&chunk[..length], &mut self.received);
            if self.session.client_hello().is_some() {
                let options = ServerOptions {
                    alpn: Vec::new(),
                    client_certificate: None,
                    key_log: false,
                };
                self.session
                    .accept(&self.context, options)
                    .map_err(std::io::Error::other)?;
            }
            self.send_outgoing()?;
            result.map_err(std::io::Error::other)?;
        }
        let length = buffer.len().min(self.received.len());
        buffer[..length].copy_from_slice(&self.received[..length]);
        self.received.drain(..length);
        Ok(length)
    }
}

impl Write for ServerStream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.session.send(buffer).map_err(std::io::Error::other)?;
        self.send_outgoing()?;
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

/// Start a server with the certificate `certificate` that echoes the messages of one connection,
/// and return its port.
fn start_echo_server(certificate: &str) -> u16 {
    let chain = std::fs::read(fixture(certificate)).unwrap();
    let key = std::fs::read(fixture("key.pem")).unwrap();
    let identity = Identity::new(
        certificate_chain(&chain).unwrap(),
        private_key(&key).unwrap(),
    )
    .unwrap();
    let context = Context::new(ContextOptions {
        trust: TrustSource::default_certificates(),
        identities: vec![identity],
        min_version: Version::Tls12,
        max_version: Version::Tls13,
        ciphers: None,
        groups: None,
    });
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .ok();
        let stream = ServerStream {
            stream,
            session: Session::server(),
            context,
            received: Vec::new(),
        };
        if let Ok(mut socket) = tungstenite::accept(stream) {
            while let Ok(message) = socket.read() {
                if message.is_text() || message.is_binary() {
                    let _ = socket.send(message);
                }
            }
        }
    });
    port
}

/// Connect to `url`, send a message once the connection is open, and return the events up to
/// `close`.
fn exchange(url: &str) -> String {
    static TRUST: Once = Once::new();
    TRUST.call_once(|| std::env::set_var("NODE_EXTRA_CA_CERTS", fixture("root.pem")));
    clear_global_initializers();
    libstarling::register_builtins();
    let rt = Runtime::init(&core_runtime::config::RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    let rawcx = unsafe { scope.cx_mut().raw_cx() };
    let el = EventLoop::new();
    let code = format!(
        r#"
        const log = [];
        const ws = new WebSocket("{url}");
        ws.onopen = () => {{ log.push("open"); ws.send("hello"); }};
        ws.onmessage = (event) => {{ log.push(event.data); ws.close(1000); }};
        ws.onerror = () => log.push("error");
        ws.onclose = (event) => {{ globalThis.__out = [...log, event.code].join(); }};
        "#
    );
    with_event_loop(&el, |_| {
        js::compile::evaluate_with_filename(&scope, &code, "<test>", 1).expect("eval failed");
    });
    js::jobs::run_jobs(&scope);
    let tokio_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio_rt.block_on(async { unsafe { run_to_completion(rawcx, &el, tokio::time::sleep).await } });
    let out =
        js::compile::evaluate_with_filename(&scope, "globalThis.__out", "<check>", 1).unwrap();
    String::from_jsval(&scope, out, ()).unwrap()
}

#[test]
fn messages_are_exchanged_with_a_trusted_server() {
    let port = start_echo_server("leaf.pem");
    let events = exchange(&format!("wss://127.0.0.1:{port}/"));
    assert_eq!(events, "open,hello,1000");
}

#[test]
fn servers_without_a_valid_certificate_are_rejected() {
    // Self-signed, expired, for clients only, and without the server's name.
    for certificate in ["self.pem", "expired.pem", "client.pem", "v1.pem"] {
        let port = start_echo_server(certificate);
        let events = exchange(&format!("wss://127.0.0.1:{port}/"));
        assert_eq!(events, "error,1006", "{certificate}");
    }
}
