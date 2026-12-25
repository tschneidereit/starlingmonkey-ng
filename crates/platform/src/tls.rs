// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! TLS client sessions over rustls, which the caller drives with the bytes it reads from and
//! writes to a connection, such as a [`Connection`](crate::net::Connection).
//!
//! A session verifies the server's certificate chain against the Mozilla root certificates of
//! `webpki-roots`.
//!
//! Sessions are only supported natively, where aws-lc-rs provides the cryptography. On wasm,
//! creating a session fails: the pure-Rust rustls providers generate keys with `getrandom` 0.2,
//! whose WASI backend makes the component import WASIp2 interfaces.

#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, OnceLock};

#[cfg(not(target_arch = "wasm32"))]
use rustls::pki_types::ServerName;

/// Why a TLS operation failed.
#[derive(Debug)]
pub struct TlsError(String);

impl std::fmt::Display for TlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TlsError {}

#[cfg(not(target_arch = "wasm32"))]
impl From<rustls::Error> for TlsError {
    fn from(error: rustls::Error) -> Self {
        TlsError(error.to_string())
    }
}

/// The configuration every session uses, created with the first session.
#[cfg(not(target_arch = "wasm32"))]
fn config() -> Result<Arc<rustls::ClientConfig>, TlsError> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            client_config(roots).map(Arc::new)
        })
        .clone()
        .map_err(TlsError)
}

/// A configuration for sessions that trusts the certificates in `roots`.
#[cfg(not(target_arch = "wasm32"))]
fn client_config(roots: rustls::RootCertStore) -> Result<rustls::ClientConfig, String> {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    Ok(
        rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .map_err(|error| error.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
}

/// A TLS client session.
pub struct TlsClient {
    #[cfg(not(target_arch = "wasm32"))]
    connection: rustls::ClientConnection,
}

#[cfg(target_arch = "wasm32")]
impl TlsClient {
    /// Fail: sessions aren't supported on wasm.
    pub fn new(_server_name: &str) -> Result<Self, TlsError> {
        Err(TlsError("TLS isn't supported on WebAssembly".to_string()))
    }

    /// Nothing: no session exists on wasm.
    pub fn receive(
        &mut self,
        _ciphertext: &[u8],
        _plaintext: &mut Vec<u8>,
    ) -> Result<bool, TlsError> {
        Ok(false)
    }

    /// Nothing: no session exists on wasm.
    pub fn send(&mut self, _plaintext: &[u8]) -> Result<(), TlsError> {
        Ok(())
    }

    /// Nothing: no session exists on wasm.
    pub fn close(&mut self) {}

    /// Nothing: no session exists on wasm.
    pub fn take_outgoing(&mut self) -> Vec<u8> {
        Vec::new()
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl TlsClient {
    /// A session with the server `server_name`, a DNS name or an IP address, which starts with the
    /// client's handshake message in [`TlsClient::take_outgoing`].
    pub fn new(server_name: &str) -> Result<Self, TlsError> {
        Self::with_config(server_name, config()?)
    }

    fn with_config(server_name: &str, config: Arc<rustls::ClientConfig>) -> Result<Self, TlsError> {
        let name = ServerName::try_from(server_name.to_string())
            .map_err(|error| TlsError(format!("invalid server name `{server_name}`: {error}")))?;
        let mut connection = rustls::ClientConnection::new(config, name)?;
        connection.set_buffer_limit(None);
        Ok(TlsClient { connection })
    }

    /// Process `ciphertext`, the next bytes received from the server, and append the application
    /// data they decrypt to `plaintext`. Returns whether the server closed the session with a
    /// `close_notify` alert. Bytes after the alert are discarded. After an error,
    /// [`TlsClient::take_outgoing`] holds the alert for the error.
    pub fn receive(
        &mut self,
        mut ciphertext: &[u8],
        plaintext: &mut Vec<u8>,
    ) -> Result<bool, TlsError> {
        let mut closed = false;
        while !ciphertext.is_empty() {
            let read = self
                .connection
                .read_tls(&mut ciphertext)
                .map_err(|error| TlsError(error.to_string()))?;
            // `read_tls` doesn't read any more once the session received a `close_notify` alert.
            if read == 0 {
                break;
            }
            let state = self.connection.process_new_packets()?;
            let available = state.plaintext_bytes_to_read();
            plaintext
                .try_reserve(available)
                .map_err(|_| TlsError("out of memory".to_string()))?;
            let start = plaintext.len();
            plaintext.resize(start + available, 0);
            let mut filled = start;
            while filled < plaintext.len() {
                match std::io::Read::read(&mut self.connection.reader(), &mut plaintext[filled..]) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => filled += count,
                }
            }
            plaintext.truncate(filled);
            closed |= state.peer_has_closed();
        }
        Ok(closed)
    }

    /// Encrypt `plaintext` for the server. Before the handshake completes, it is kept until then.
    pub fn send(&mut self, plaintext: &[u8]) -> Result<(), TlsError> {
        std::io::Write::write_all(&mut self.connection.writer(), plaintext)
            .map_err(|error| TlsError(error.to_string()))
    }

    /// Queue the `close_notify` alert that ends the session.
    pub fn close(&mut self) {
        self.connection.send_close_notify();
    }

    /// The bytes to send to the server, which are removed from the session.
    pub fn take_outgoing(&mut self) -> Vec<u8> {
        let mut outgoing = Vec::new();
        while self.connection.wants_write() {
            if self.connection.write_tls(&mut outgoing).is_err() {
                break;
            }
        }
        outgoing
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use std::io::Write;
    use std::sync::mpsc;
    use std::time::Duration;

    const CA: &[u8] = include_bytes!("../tests/fixtures/tls/ca.pem");
    const SERVER_CERTIFICATE: &[u8] = include_bytes!("../tests/fixtures/tls/server.pem");
    const SERVER_KEY: &[u8] = include_bytes!("../tests/fixtures/tls/server.key");

    /// A session with `localhost` that trusts the certificates issued by [`CA`].
    fn client() -> TlsClient {
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(CA).unwrap())
            .unwrap();
        let config = client_config(roots).unwrap();
        TlsClient::with_config("localhost", Arc::new(config)).unwrap()
    }

    fn server() -> rustls::ServerConnection {
        let chain = vec![CertificateDer::from_pem_slice(SERVER_CERTIFICATE).unwrap()];
        let key = PrivateKeyDer::from_pem_slice(SERVER_KEY).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
        rustls::ServerConnection::new(Arc::new(config)).unwrap()
    }

    /// The bytes `server` has queued for the client.
    fn queued(server: &mut rustls::ServerConnection) -> Vec<u8> {
        let mut bytes = Vec::new();
        while server.wants_write() {
            server.write_tls(&mut bytes).unwrap();
        }
        bytes
    }

    /// Pass the messages of the handshake between `client` and `server` until it completes or the
    /// client fails.
    fn handshake(
        client: &mut TlsClient,
        server: &mut rustls::ServerConnection,
    ) -> Result<(), TlsError> {
        let mut plaintext = Vec::new();
        for _ in 0..10 {
            let outgoing = client.take_outgoing();
            server.read_tls(&mut outgoing.as_slice()).unwrap();
            server.process_new_packets().unwrap();
            let incoming = queued(server);
            client.receive(&incoming, &mut plaintext)?;
            if !server.is_handshaking() && outgoing.is_empty() && incoming.is_empty() {
                return Ok(());
            }
        }
        panic!("the handshake didn't complete");
    }

    #[test]
    fn a_certificate_of_an_unknown_issuer_is_rejected() {
        let mut client = TlsClient::new("localhost").unwrap();
        let error = handshake(&mut client, &mut server()).unwrap_err();
        assert!(error.to_string().contains("UnknownIssuer"), "{error}");
    }

    #[test]
    fn bytes_after_close_notify_are_discarded() {
        let mut client = client();
        let mut server = server();
        handshake(&mut client, &mut server).unwrap();

        server.writer().write_all(b"hello").unwrap();
        server.send_close_notify();
        let mut incoming = queued(&mut server);
        // `read_tls` reads at most 4096 bytes at a time, so these are left over after the alert.
        incoming.resize(incoming.len() + 8192, 0);

        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut plaintext = Vec::new();
            let closed = client.receive(&incoming, &mut plaintext).unwrap();
            let again = client.receive(&[0; 16], &mut plaintext).unwrap();
            let _ = sender.send((closed, again, plaintext));
        });
        let (closed, again, plaintext) = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("`receive` returned");
        assert!(closed);
        assert!(!again);
        assert_eq!(plaintext, b"hello");
    }
}
