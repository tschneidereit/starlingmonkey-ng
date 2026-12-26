// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! What sessions have in common: the protocol versions and cipher suites, the certificates they
//! trust, and their own certificate and key.

use std::sync::{Arc, OnceLock};

use rustls::client::ResolvesClientCert;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{
    ClientHello, ResolvesServerCert, ServerSessionMemoryCache, StoresServerSessions,
};
use rustls::sign::CertifiedKey;
use rustls::{NamedGroup, SignatureScheme, SupportedProtocolVersion};

use super::certificate::Certificate;
use super::provider::{default_provider, provider_with, Cipher};
use super::verify::{Trust, TrustSource};

/// Why a certificate or a key can't be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityError {
    /// The PEM file has no certificate.
    NoCertificate,
    /// A certificate can't be parsed.
    BadCertificate,
    /// The PEM file has no private key of a supported type and format.
    UnsupportedKey,
    /// The private key doesn't belong to the certificate.
    Mismatch,
}

/// The certificate chain in the PEM file `pem`.
pub fn certificate_chain(pem: &[u8]) -> Result<Vec<CertificateDer<'static>>, IdentityError> {
    let mut chain = Vec::new();
    for certificate in CertificateDer::pem_slice_iter(pem) {
        let certificate = certificate.map_err(|_| IdentityError::BadCertificate)?;
        Certificate::parse(&certificate).map_err(|_| IdentityError::BadCertificate)?;
        chain.push(certificate);
    }
    if chain.is_empty() {
        return Err(IdentityError::NoCertificate);
    }
    Ok(chain)
}

/// The private key in the PEM file `pem`, which isn't encrypted: PKCS #8, PKCS #1 or SEC 1.
pub fn private_key(pem: &[u8]) -> Result<PrivateKeyDer<'static>, IdentityError> {
    PrivateKeyDer::from_pem_slice(pem).map_err(|_| IdentityError::UnsupportedKey)
}

/// A certificate chain with the private key of its first certificate.
#[derive(Clone, Debug)]
pub struct Identity(Arc<CertifiedKey>);

impl Identity {
    /// Fails if the key isn't the one of the first certificate of `chain`, or is of an unsupported
    /// type.
    pub fn new(
        chain: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> Result<Self, IdentityError> {
        let key = default_provider()
            .key_provider
            .load_private_key(key)
            .map_err(|_| IdentityError::UnsupportedKey)?;
        let leaf = chain.first().ok_or(IdentityError::NoCertificate)?;
        let leaf = Certificate::parse(leaf).map_err(|_| IdentityError::BadCertificate)?;
        let same = key
            .public_key()
            .is_none_or(|public_key| public_key.as_ref() == leaf.public_key_der());
        if !same {
            return Err(IdentityError::Mismatch);
        }
        Ok(Identity(Arc::new(CertifiedKey::new(chain, key))))
    }

    /// The certificate chain.
    pub fn chain(&self) -> &[CertificateDer<'static>] {
        &self.0.cert
    }
}

/// Presents the first of its certificates whose key can sign for the peer, whichever issuers the
/// peer asks for, as OpenSSL does.
#[derive(Debug)]
pub(super) struct FixedCertificates(Vec<Arc<CertifiedKey>>);

impl FixedCertificates {
    fn resolve_for(&self, schemes: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        self.0
            .iter()
            .find(|certified| certified.key.choose_scheme(schemes).is_some())
            .cloned()
    }
}

impl ResolvesClientCert for FixedCertificates {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        schemes: &[SignatureScheme],
    ) -> Option<Arc<CertifiedKey>> {
        self.resolve_for(schemes)
    }

    fn has_certs(&self) -> bool {
        !self.0.is_empty()
    }
}

impl ResolvesServerCert for FixedCertificates {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.resolve_for(client_hello.signature_schemes())
    }
}

/// A protocol version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Version {
    /// TLS 1.0 or 1.1, which sessions don't support.
    Older,
    Tls12,
    Tls13,
}

/// What a [`Context`] is made of.
#[derive(Debug)]
pub struct ContextOptions {
    pub trust: TrustSource,
    /// The certificates of a server, or of a client that the server asks for one, of which the
    /// first is preferred.
    pub identities: Vec<Identity>,
    pub min_version: Version,
    pub max_version: Version,
    /// The cipher suites to offer or accept, in this order, or `None` for all of them.
    pub ciphers: Option<Vec<Cipher>>,
    /// The key exchange groups to offer or accept, in this order, or `None` for all of them.
    pub groups: Option<Vec<NamedGroup>>,
}

/// The configuration that sessions share.
#[derive(Debug)]
pub struct Context {
    pub(super) provider: Arc<CryptoProvider>,
    pub(super) versions: Vec<&'static SupportedProtocolVersion>,
    trust: TrustSource,
    identities: Vec<Identity>,
    pub(super) certificates: Arc<FixedCertificates>,
    /// The sessions that clients can resume with a server: those whose clients' certificates were
    /// verified during the handshake, and the others. They are kept apart, so that a client can't
    /// resume an unverified session where a verified one is required.
    server_sessions: [Arc<dyn StoresServerSessions>; 2],
}

impl Context {
    pub fn new(options: ContextOptions) -> Self {
        let ContextOptions {
            trust,
            identities,
            min_version,
            max_version,
            ciphers,
            groups,
        } = options;
        let range = min_version..=max_version;
        let mut versions = Vec::new();
        if range.contains(&Version::Tls13) {
            versions.push(&rustls::version::TLS13);
        }
        if range.contains(&Version::Tls12) {
            versions.push(&rustls::version::TLS12);
        }
        let certificates = if identities.is_empty() {
            no_certificates()
        } else {
            let certified = identities.iter().map(|identity| Arc::clone(&identity.0));
            Arc::new(FixedCertificates(certified.collect()))
        };
        Context {
            provider: provider_with(ciphers.as_deref(), groups.as_deref()),
            versions,
            trust,
            identities,
            certificates,
            server_sessions: new_server_sessions(),
        }
    }

    /// This context, which also trusts the certificates of the PEM file `pem`.
    pub fn with_certificates(&self, pem: &[u8]) -> Self {
        Context {
            provider: Arc::clone(&self.provider),
            versions: self.versions.clone(),
            trust: self.trust.with_certificates(pem),
            identities: self.identities.clone(),
            certificates: Arc::clone(&self.certificates),
            server_sessions: new_server_sessions(),
        }
    }

    /// The certificates to verify the peer of a new session against.
    pub fn trust(&self) -> Trust {
        self.trust.resolve()
    }

    /// The certificates that sessions present to their peers.
    pub fn identities(&self) -> &[Identity] {
        &self.identities
    }

    /// The store for the sessions of a server, which are `verified` or not.
    pub(super) fn server_sessions(&self, verified: bool) -> Arc<dyn StoresServerSessions> {
        Arc::clone(&self.server_sessions[usize::from(verified)])
    }
}

fn new_server_sessions() -> [Arc<dyn StoresServerSessions>; 2] {
    [(); 2].map(|()| {
        let sessions: Arc<dyn StoresServerSessions> = ServerSessionMemoryCache::new(256);
        sessions
    })
}

/// The resolver of clients without a certificate. rustls resumes a session only with the resolver
/// it was created with, so the contexts without a certificate share it.
fn no_certificates() -> Arc<FixedCertificates> {
    static NONE: OnceLock<Arc<FixedCertificates>> = OnceLock::new();
    Arc::clone(NONE.get_or_init(|| Arc::new(FixedCertificates(Vec::new()))))
}
