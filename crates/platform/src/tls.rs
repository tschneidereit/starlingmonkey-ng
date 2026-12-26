// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! TLS 1.2 and 1.3 sessions over rustls, which the caller drives with the bytes it reads from and
//! writes to a connection, such as a [`Connection`](crate::net::Connection).
//!
//! A [`Context`] holds what sessions share: the certificates they trust, and their own certificate
//! and key. A [`Session`] is one end of a connection.
//!
//! The cryptography is that of aws-lc-rs natively, and that of ring on WASIp3. ring gets random
//! bytes through the replacement of `getrandom` 0.2 in `crates/getrandom-0_2`, which calls
//! [`crate::random::fill`]. Neither rustls nor ring keeps random bytes for later, so a snapshot
//! holds none.

mod certificate;
mod context;
mod error;
mod names;
mod provider;
mod verify;

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rustls::client::{
    ClientSessionStore, Resumption, Tls12ClientSessionValue, Tls13ClientSessionValue,
};
use rustls::pki_types::ServerName;
use rustls::server::{Accepted, Acceptor};
use rustls::{
    ClientConfig, ClientConnection, HandshakeKind, KeyLog, ProtocolVersion, ServerConfig,
};

pub use certificate::{
    hex_upper, signed_parts, Certificate, Date, Malformed, PublicKey, SignedParts,
};
pub use context::{
    certificate_chain, private_key, Context, ContextOptions, Identity, IdentityError, Version,
};
pub use error::{SslError, TlsError};
pub use names::{GeneralNameKind, GeneralNameRef, HostFlags};
pub use provider::{key_exchange_group, Cipher, CIPHERS};
pub use rustls::pki_types::{CertificateDer, PrivateKeyDer};
pub use rustls::NamedGroup;
pub use verify::{
    bundled_certificates, extra_certificates, prepare_default_certificates,
    reload_default_certificates, Crl, Trust, TrustSource, Verify, VerifyError,
};

/// The version of a session, as Node.js names it.
fn version_name(version: ProtocolVersion) -> &'static str {
    match version {
        ProtocolVersion::TLSv1_3 => "TLSv1.3",
        ProtocolVersion::TLSv1_2 => "TLSv1.2",
        _ => "unknown",
    }
}

/// A session that a client can resume, once.
#[derive(Debug)]
pub struct Resumable(ResumableValue);

#[derive(Debug)]
enum ResumableValue {
    Tls12(Box<Tls12ClientSessionValue>),
    Tls13(Box<Tls13ClientSessionValue>),
}

/// The sessions of one client connection: the one it can resume, and those the server gave it.
#[derive(Debug, Default)]
struct ClientSessions {
    state: Mutex<ClientSessionsState>,
}

#[derive(Debug, Default)]
struct ClientSessionsState {
    resume: Option<Resumable>,
    received: VecDeque<Resumable>,
}

/// The maximum number of sessions kept for a connection that the caller didn't take yet.
const MAX_RECEIVED_SESSIONS: usize = 8;

impl ClientSessions {
    fn state(&self) -> MutexGuard<'_, ClientSessionsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn receive(&self, value: ResumableValue) {
        let mut state = self.state();
        if state.received.len() == MAX_RECEIVED_SESSIONS {
            state.received.pop_front();
        }
        state.received.push_back(Resumable(value));
    }
}

impl ClientSessionStore for ClientSessions {
    fn set_kx_hint(&self, _server_name: ServerName<'static>, _group: NamedGroup) {}

    fn kx_hint(&self, _server_name: &ServerName<'_>) -> Option<NamedGroup> {
        None
    }

    fn set_tls12_session(&self, _server_name: ServerName<'static>, value: Tls12ClientSessionValue) {
        self.receive(ResumableValue::Tls12(Box::new(value)));
    }

    fn tls12_session(&self, _server_name: &ServerName<'_>) -> Option<Tls12ClientSessionValue> {
        match &self.state().resume {
            Some(Resumable(ResumableValue::Tls12(value))) => Some((**value).clone()),
            _ => None,
        }
    }

    fn remove_tls12_session(&self, _server_name: &ServerName<'static>) {
        self.state().resume = None;
    }

    fn insert_tls13_ticket(
        &self,
        _server_name: ServerName<'static>,
        value: Tls13ClientSessionValue,
    ) {
        self.receive(ResumableValue::Tls13(Box::new(value)));
    }

    fn take_tls13_ticket(
        &self,
        _server_name: &ServerName<'static>,
    ) -> Option<Tls13ClientSessionValue> {
        let mut state = self.state();
        match state.resume.take() {
            Some(Resumable(ResumableValue::Tls13(value))) => Some(*value),
            other => {
                state.resume = other;
                None
            }
        }
    }
}

/// Collects the lines of a session's key log, in the NSS key log format.
#[derive(Debug, Default)]
struct KeyLines(Mutex<Vec<String>>);

impl KeyLog for KeyLines {
    fn log(&self, label: &str, client_random: &[u8], secret: &[u8]) {
        let line = format!(
            "{label} {} {}\n",
            hex_upper(client_random).to_ascii_lowercase(),
            hex_upper(secret).to_ascii_lowercase()
        );
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(line);
    }
}

/// The options of a client session.
#[derive(Debug)]
pub struct ClientOptions {
    /// The name to send in the server name indication. An IP address or a name that isn't a valid
    /// DNS name isn't sent.
    pub server_name: Option<String>,
    /// The application protocols to offer.
    pub alpn: Vec<Vec<u8>>,
    pub verify: Verify,
    /// The session to resume. The server can decline.
    pub resume: Option<Resumable>,
    /// Whether [`Session::take_key_log`] returns the session's secrets.
    pub key_log: bool,
    /// Whether [`Session::take_ocsp_response`] returns the server's OCSP response. Such a session
    /// isn't resumed.
    pub ocsp: bool,
}

/// The options of a server session.
#[derive(Debug)]
pub struct ServerOptions {
    /// The application protocols to accept, in the order of preference. If there are any and the
    /// client offers only others, the handshake fails.
    pub alpn: Vec<Vec<u8>>,
    /// Whether to ask the client for a certificate, and if so, whether to fail the handshake unless
    /// it sends a valid one.
    pub client_certificate: Option<bool>,
    /// Whether [`Session::take_key_log`] returns the session's secrets.
    pub key_log: bool,
}

/// What the client of a server session asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientHello {
    pub server_name: Option<String>,
    pub alpn: Vec<Vec<u8>>,
}

enum State {
    /// A server session that waits for the client's first message.
    Accepting(Box<Acceptor>),
    /// A server session that waits for [`Session::accept`].
    Hello(Box<Accepted>),
    Connected(Box<rustls::Connection>),
    /// A session that failed before it was connected.
    Failed,
}

/// Whether `error` is that of a record header that isn't one of TLS.
fn is_not_tls(error: &rustls::Error) -> bool {
    use rustls::InvalidMessage::{InvalidContentType, UnknownProtocolVersion};
    matches!(
        error,
        rustls::Error::InvalidMessage(InvalidContentType | UnknownProtocolVersion)
    )
}

/// One end of a TLS connection.
pub struct Session {
    state: State,
    /// Bytes to send that `state` doesn't hold.
    outgoing: Vec<u8>,
    sessions: Option<Arc<ClientSessions>>,
    key_log: Option<Arc<KeyLines>>,
    ocsp: Option<verify::OcspResponse>,
}

/// The details of a session whose handshake completed.
#[derive(Clone, Copy, Debug)]
pub struct Negotiated {
    /// The protocol version, such as `TLSv1.3`.
    pub version: &'static str,
    pub cipher: Option<&'static Cipher>,
    pub key_exchange: Option<NamedGroup>,
    pub resumed: bool,
}

impl Session {
    /// A client session that fails unless the certificate of `server_name`, a DNS name or an IP
    /// address, is valid for it and leads to one of the default certificates.
    pub fn connect_to(server_name: &str) -> Result<Self, TlsError> {
        let context = Context::new(ContextOptions {
            trust: TrustSource::default_certificates(),
            identities: Vec::new(),
            min_version: Version::Tls12,
            max_version: Version::Tls13,
            ciphers: None,
            groups: None,
        });
        let name = ServerName::try_from(server_name.to_string()).map_err(|error| {
            TlsError::Other(format!("invalid server name `{server_name}`: {error}"))
        })?;
        let options = ClientOptions {
            server_name: Some(server_name.to_string()),
            alpn: Vec::new(),
            verify: Verify::ChainAndName,
            resume: None,
            key_log: false,
            ocsp: false,
        };
        Self::connect(&context, options, name)
    }

    /// A client session with `context`, which starts with the client's handshake message in
    /// [`Session::take_outgoing`].
    pub fn client(context: &Context, options: ClientOptions) -> Result<Self, TlsError> {
        debug_assert_ne!(options.verify, Verify::ChainAndName);
        // rustls needs a name even if it isn't sent.
        let unnamed = || ServerName::from(std::net::IpAddr::from([0, 0, 0, 0]));
        let name = options
            .server_name
            .as_ref()
            .and_then(|name| ServerName::try_from(name.clone()).ok())
            .unwrap_or_else(unnamed);
        Self::connect(context, options, name)
    }

    fn connect(
        context: &Context,
        options: ClientOptions,
        name: ServerName<'static>,
    ) -> Result<Self, TlsError> {
        let sessions = Arc::new(ClientSessions::default());
        sessions.state().resume = options.resume;
        let ocsp = options.ocsp.then(verify::OcspResponse::default);
        let verifier = match &ocsp {
            Some(ocsp) => context
                .trust()
                .verifier_with_ocsp(options.verify, Arc::clone(ocsp)),
            None => context.trust().verifier(options.verify),
        };
        let mut config = ClientConfig::builder_with_provider(Arc::clone(&context.provider))
            .with_protocol_versions(&context.versions)?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_cert_resolver(context.certificates.clone());
        config.alpn_protocols = options.alpn;
        config.enable_sni = matches!(name, ServerName::DnsName(_));
        config.resumption = Resumption::store(sessions.clone());
        let key_log = options.key_log.then(Arc::<KeyLines>::default);
        if let Some(key_log) = &key_log {
            config.key_log = key_log.clone();
        }
        let mut connection = ClientConnection::new(Arc::new(config), name)?;
        connection.set_buffer_limit(None);
        Ok(Session {
            state: State::Connected(Box::new(connection.into())),
            outgoing: Vec::new(),
            sessions: Some(sessions),
            key_log,
            ocsp,
        })
    }

    /// A server session, which waits for the client's first message. Once
    /// [`Session::client_hello`] returns it, the session waits for [`Session::accept`].
    pub fn server() -> Self {
        Session {
            state: State::Accepting(Box::default()),
            outgoing: Vec::new(),
            sessions: None,
            key_log: None,
            ocsp: None,
        }
    }

    /// What the client asks for, while the session waits for [`Session::accept`].
    pub fn client_hello(&self) -> Option<ClientHello> {
        let State::Hello(accepted) = &self.state else {
            return None;
        };
        let hello = accepted.client_hello();
        Some(ClientHello {
            server_name: hello.server_name().map(str::to_string),
            alpn: hello
                .alpn()
                .into_iter()
                .flatten()
                .map(<[u8]>::to_vec)
                .collect(),
        })
    }

    /// Answer the client's first message with `context`. After an error,
    /// [`Session::take_outgoing`] holds the alert for it.
    pub fn accept(&mut self, context: &Context, options: ServerOptions) -> Result<(), TlsError> {
        let State::Hello(accepted) = std::mem::replace(&mut self.state, State::Failed) else {
            return Err(TlsError::Other("no client is waiting".to_string()));
        };
        let builder = ServerConfig::builder_with_provider(Arc::clone(&context.provider))
            .with_protocol_versions(&context.versions)?;
        let builder = match options.client_certificate {
            Some(reject) => {
                builder.with_client_cert_verifier(context.trust().client_verifier(reject))
            }
            None => builder.with_no_client_auth(),
        };
        let mut config = builder.with_cert_resolver(context.certificates.clone());
        config.alpn_protocols = options.alpn;
        config.session_storage = context.server_sessions(options.client_certificate == Some(true));
        if options.key_log {
            let key_log = Arc::<KeyLines>::default();
            config.key_log = key_log.clone();
            self.key_log = Some(key_log);
        }
        match accepted.into_connection(Arc::new(config)) {
            Ok(mut connection) => {
                connection.set_buffer_limit(None);
                self.state = State::Connected(Box::new(connection.into()));
                Ok(())
            }
            Err((error, mut alert)) => {
                let _ = alert.write_all(&mut self.outgoing);
                Err(error.into())
            }
        }
    }

    /// Process `ciphertext`, the next bytes received from the peer, and append the application
    /// data they decrypt to `plaintext`. Returns whether the peer closed the session with a
    /// `close_notify` alert. Bytes after the alert are discarded. After an error,
    /// [`Session::take_outgoing`] holds the alert for the error. As in OpenSSL, a peer whose first
    /// bytes aren't TLS gets no alert.
    pub fn receive(
        &mut self,
        mut ciphertext: &[u8],
        plaintext: &mut Vec<u8>,
    ) -> Result<bool, TlsError> {
        let mut closed = false;
        while !ciphertext.is_empty() {
            match &mut self.state {
                State::Accepting(acceptor) => {
                    acceptor
                        .read_tls(&mut ciphertext)
                        .map_err(|error| TlsError::Other(error.to_string()))?;
                    match acceptor.accept() {
                        Ok(None) => {}
                        Ok(Some(accepted)) => self.state = State::Hello(Box::new(accepted)),
                        Err((error, mut alert)) => {
                            if !is_not_tls(&error) {
                                let _ = alert.write_all(&mut self.outgoing);
                            }
                            self.state = State::Failed;
                            return Err(error.into());
                        }
                    }
                }
                State::Connected(connection) => {
                    let read = connection
                        .read_tls(&mut ciphertext)
                        .map_err(|error| TlsError::Other(error.to_string()))?;
                    // `read_tls` doesn't read any more once the session received a `close_notify`
                    // alert.
                    if read == 0 {
                        break;
                    }
                    match process(connection, plaintext) {
                        Ok(ended) => closed |= ended,
                        Err(TlsError::Session(error))
                            if is_not_tls(&error) && connection.protocol_version().is_none() =>
                        {
                            self.state = State::Failed;
                            return Err(error.into());
                        }
                        Err(error) => return Err(error),
                    }
                }
                // A client only sends more after the server responded to its first message.
                State::Hello(_) | State::Failed => break,
            }
        }
        Ok(closed)
    }

    /// Encrypt `plaintext` for the peer. Before the handshake completes, it is kept until then.
    pub fn send(&mut self, plaintext: &[u8]) -> Result<(), TlsError> {
        match &mut self.state {
            State::Connected(connection) => connection
                .writer()
                .write_all(plaintext)
                .map_err(|error| TlsError::Other(error.to_string())),
            _ => Err(TlsError::Other("the session isn't connected".to_string())),
        }
    }

    /// Queue the `close_notify` alert that ends the session.
    pub fn close(&mut self) {
        if let State::Connected(connection) = &mut self.state {
            connection.send_close_notify();
        }
    }

    /// The bytes to send to the peer, which are removed from the session.
    pub fn take_outgoing(&mut self) -> Vec<u8> {
        let mut outgoing = std::mem::take(&mut self.outgoing);
        if let State::Connected(connection) = &mut self.state {
            while connection.wants_write() {
                if connection.write_tls(&mut outgoing).is_err() {
                    break;
                }
            }
        }
        outgoing
    }

    /// The connection, once the session has one.
    fn connection(&self) -> Option<&rustls::Connection> {
        match &self.state {
            State::Connected(connection) => Some(connection),
            _ => None,
        }
    }

    /// Whether the handshake is still in progress.
    pub fn is_handshaking(&self) -> bool {
        self.connection()
            .is_none_or(|connection| connection.is_handshaking())
    }

    /// The details of the session, once its handshake completed.
    pub fn negotiated(&self) -> Option<Negotiated> {
        let connection = self
            .connection()
            .filter(|connection| !connection.is_handshaking())?;
        Some(Negotiated {
            version: version_name(connection.protocol_version()?),
            cipher: connection
                .negotiated_cipher_suite()
                .and_then(|suite| Cipher::of(suite.suite())),
            key_exchange: connection
                .negotiated_key_exchange_group()
                .map(|group| group.name()),
            resumed: connection.handshake_kind() == Some(HandshakeKind::Resumed),
        })
    }

    /// The application protocol that was negotiated.
    pub fn alpn_protocol(&self) -> Option<&[u8]> {
        self.connection()?.alpn_protocol()
    }

    /// The name the client of a server session sent in the server name indication.
    pub fn received_server_name(&self) -> Option<&str> {
        match self.connection()? {
            rustls::Connection::Server(connection) => connection.server_name(),
            rustls::Connection::Client(_) => None,
        }
    }

    /// The certificates the peer sent, starting with its own.
    pub fn peer_certificates(&self) -> &[CertificateDer<'static>] {
        self.connection()
            .and_then(|connection| connection.peer_certificates())
            .unwrap_or_default()
    }

    /// Verify the certificate chain the peer sent against `trust`.
    pub fn verify_peer(&self, trust: &Trust) -> Result<(), VerifyError> {
        let is_server = !matches!(self.connection(), Some(rustls::Connection::Server(_)));
        trust
            .verifier(Verify::Report)
            .verify_chain(self.peer_certificates(), is_server)
    }

    /// The next session the server gave this client to resume later, which is removed.
    pub fn take_resumable(&mut self) -> Option<Resumable> {
        self.sessions.as_ref()?.state().received.pop_front()
    }

    /// The OCSP response the server sent, which is empty if it sent none, once: `None` before it
    /// sent its certificate and after the first call that returned the response.
    pub fn take_ocsp_response(&mut self) -> Option<Vec<u8>> {
        let ocsp = self.ocsp.as_ref()?;
        ocsp.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    /// The lines of the key log since the last call.
    pub fn take_key_log(&mut self) -> Vec<String> {
        match &self.key_log {
            Some(lines) => {
                std::mem::take(&mut *lines.0.lock().unwrap_or_else(PoisonError::into_inner))
            }
            None => Vec::new(),
        }
    }

    /// Fill `output` with keying material for `label` and `context`, as RFC 5705 defines it.
    pub fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &[u8],
        context: Option<&[u8]>,
    ) -> Result<(), TlsError> {
        let connection = self
            .connection()
            .ok_or_else(|| TlsError::Other("the session isn't connected".to_string()))?;
        connection.export_keying_material(output, label, context)?;
        Ok(())
    }
}

/// Process the bytes `connection` read, and append the application data to `plaintext`. Returns
/// whether the peer closed the session.
fn process(connection: &mut rustls::Connection, plaintext: &mut Vec<u8>) -> Result<bool, TlsError> {
    let state = connection.process_new_packets()?;
    let available = state.plaintext_bytes_to_read();
    plaintext
        .try_reserve(available)
        .map_err(|_| TlsError::Other("out of memory".to_string()))?;
    let start = plaintext.len();
    plaintext.resize(start + available, 0);
    let mut filled = start;
    while filled < plaintext.len() {
        match connection.reader().read(&mut plaintext[filled..]) {
            Ok(0) | Err(_) => break,
            Ok(count) => filled += count,
        }
    }
    plaintext.truncate(filled);
    Ok(state.peer_has_closed())
}
