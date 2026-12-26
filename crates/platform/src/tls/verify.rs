// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Verification of a peer's certificate chain, with OpenSSL's rules for which certificates are
//! trusted and OpenSSL's codes for the failures.
//!
//! webpki builds and verifies the paths. What it accepts is narrowed to what OpenSSL accepts: a
//! certificate the application trusts only ends a path if it is self-issued, unless partial chains
//! are allowed, and it must not have expired. There are two additions, for leaf certificates that
//! webpki has no notion of or rejects: one that is itself a trusted certificate, and one of X.509
//! version 1 that a trusted certificate issued directly. A failed verification is described
//! afterwards by [`describe`], which can't turn it into a success.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, TrustAnchor, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, SignatureScheme};
use webpki::{
    CertRevocationList, EndEntityCert, ExpirationPolicy, KeyUsage, OwnedCertRevocationList,
    RevocationCheckDepth, RevocationOptionsBuilder, UnknownStatusPolicy,
};

use super::certificate::{signed_parts, Certificate, SignedParts};
use super::provider::default_provider;

/// Why a peer's certificate chain isn't accepted: the name OpenSSL gives the failure, such as
/// `CERT_HAS_EXPIRED`, and a description.
#[derive(Clone, Debug)]
pub struct VerifyError {
    pub code: &'static str,
    pub message: String,
}

impl VerifyError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        VerifyError {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for VerifyError {}

/// The certificates and revocation lists that chains are verified against.
#[derive(Clone, Debug, Default)]
pub(super) struct TrustStore {
    /// The certificates that can end a path, as webpki uses them.
    anchors: Vec<TrustAnchor<'static>>,
    /// The certificate of each of `anchors`.
    anchor_certificates: Vec<CertificateDer<'static>>,
    /// Certificates the application trusts that can't end a path, which paths can go through.
    intermediates: Vec<CertificateDer<'static>>,
    crls: Vec<Crl>,
}

/// The role of the peer whose certificate is verified.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PeerRole {
    Server,
    Client,
}

impl TrustStore {
    /// Add `certificate`. If `allow_partial_chain` isn't set, only a self-issued certificate can
    /// end a path. A certificate that can't be parsed isn't trusted, and is returned as the error.
    fn add(
        &mut self,
        certificate: CertificateDer<'static>,
        allow_partial_chain: bool,
    ) -> Result<(), CertificateDer<'static>> {
        let Ok(anchor) = webpki::anchor_from_trusted_cert(&certificate) else {
            return Err(certificate);
        };
        let anchor = anchor.to_owned();
        let self_issued = Certificate::parse(&certificate).is_ok_and(|parsed| parsed.self_issued());
        if self_issued || allow_partial_chain {
            self.anchors.push(anchor);
            self.anchor_certificates.push(certificate);
        } else {
            self.intermediates.push(certificate);
        }
        Ok(())
    }

    /// Whether a certificate with the subject and the key of `anchor` is trusted and valid at `now`.
    fn anchor_is_current(&self, anchor: &TrustAnchor<'_>, now: UnixTime) -> bool {
        self.anchors
            .iter()
            .zip(&self.anchor_certificates)
            .filter(|(own, _)| {
                own.subject == anchor.subject
                    && own.subject_public_key_info == anchor.subject_public_key_info
            })
            .filter_map(|(_, certificate)| Certificate::parse(certificate).ok())
            .any(|parsed| parsed.validity_error(now).is_none())
    }

    /// Whether `leaf` is one of the trusted certificates, and valid at `now` for `role`. OpenSSL
    /// accepts such a certificate whatever its version and its basic constraints are. The key it
    /// names signed the handshake.
    fn trusts_leaf(&self, leaf: &CertificateDer<'_>, role: PeerRole, now: UnixTime) -> bool {
        // webpki checks the revocation lists, if there are any.
        self.crls.is_empty()
            && self.anchor_certificates.iter().any(|own| own == leaf)
            && Certificate::parse(leaf).is_ok_and(|parsed| {
                parsed.validity_error(now).is_none()
                    && parsed.allows_usage(role == PeerRole::Server)
                    && parsed.has_valid_alt_names()
            })
    }

    /// Whether `leaf` is a certificate of X.509 version 1, valid at `now`, that a trusted
    /// certificate signed. OpenSSL accepts such certificates, which `openssl x509 -req` made by
    /// default for a long time. They have no extensions, so only their dates and their signature
    /// can be checked.
    fn issued_version_1(&self, leaf: &CertificateDer<'_>, now: UnixTime) -> bool {
        let Some(parsed) = Certificate::parse(leaf).ok().filter(|parsed| {
            parsed.is_version_1()
                && parsed.signs_algorithm()
                && parsed.validity_error(now).is_none()
        }) else {
            return false;
        };
        let Ok(parts) = signed_parts(leaf) else {
            return false;
        };
        let issuer = parsed.issuer_der();
        // webpki checks the revocation lists, if there are any.
        self.crls.is_empty()
            && self.anchor_certificates.iter().any(|anchor| {
                Certificate::parse(anchor).is_ok_and(|anchor| {
                    anchor.subject_der() == issuer
                        && anchor.validity_error(now).is_none()
                        && anchor.issues_without_constraints()
                        && has_signed(&anchor, &parts)
                })
            })
    }

    /// Verify the chain of `leaf`, which the peer sent with `peer_certificates`.
    fn verify(
        &self,
        leaf: &CertificateDer<'_>,
        peer_certificates: &[CertificateDer<'_>],
        role: PeerRole,
        now: UnixTime,
    ) -> Result<(), VerifyError> {
        if self.trusts_leaf(leaf, role, now) || self.issued_version_1(leaf, now) {
            return Ok(());
        }
        self.verify_path(leaf, peer_certificates, role, now)
            .map_err(|error| describe(self, leaf, peer_certificates, error, now))?;
        // The name checks that follow read the names from this extension.
        if Certificate::parse(leaf).is_ok_and(|parsed| parsed.has_valid_alt_names()) {
            return Ok(());
        }
        Err(VerifyError::new(
            "CERT_REJECTED",
            "the certificate's subject alternative name can't be parsed",
        ))
    }

    fn verify_path(
        &self,
        leaf: &CertificateDer<'_>,
        peer_certificates: &[CertificateDer<'_>],
        role: PeerRole,
        now: UnixTime,
    ) -> Result<(), webpki::Error> {
        let certificate = EndEntityCert::try_from(leaf)?;
        let intermediates: Vec<CertificateDer<'_>> = peer_certificates
            .iter()
            .chain(&self.intermediates)
            .map(|certificate| CertificateDer::from(certificate.as_ref()))
            .collect();
        let usage = match role {
            PeerRole::Server => KeyUsage::server_auth(),
            PeerRole::Client => KeyUsage::client_auth(),
        };
        let crls: Vec<&CertRevocationList<'_>> = self.crls.iter().map(|crl| &*crl.0).collect();
        let revocation = RevocationOptionsBuilder::new(&crls).ok().map(|builder| {
            builder
                .with_depth(RevocationCheckDepth::Chain)
                .with_status_policy(UnknownStatusPolicy::Deny)
                .with_expiration_policy(ExpirationPolicy::Enforce)
                .build()
        });
        // webpki applies name constraints only to the alternative names and the whole subject, but
        // the name of a server without a DNS name can match the common name.
        let unconstrained_name = role == PeerRole::Server
            && Certificate::parse(leaf).is_ok_and(|parsed| parsed.common_name_is_host_name());
        let accept_path = |path: &webpki::VerifiedPath<'_>| {
            if !self.anchor_is_current(path.anchor(), now) {
                return Err(webpki::Error::UnknownIssuer);
            }
            let constrains = |certificate: &webpki::Cert<'_>| {
                Certificate::parse(&certificate.der())
                    .map_or(true, |parsed| parsed.constrains_names())
            };
            if unconstrained_name
                && (path.anchor().name_constraints.is_some()
                    || path.intermediate_certificates().any(constrains))
            {
                return Err(webpki::Error::NameConstraintViolation);
            }
            Ok(())
        };
        certificate.verify_for_usage(
            default_provider().signature_verification_algorithms.all,
            &self.anchors,
            &intermediates,
            now,
            usage,
            revocation,
            Some(&accept_path),
        )?;
        Ok(())
    }

    /// The trusted certificate with the subject `subject`, and whether it can end a path.
    fn by_subject(&self, subject: &[u8]) -> Option<(&CertificateDer<'static>, bool)> {
        let find = |certificates: &'_ [CertificateDer<'static>]| {
            certificates.iter().position(|certificate| {
                Certificate::parse(certificate).is_ok_and(|parsed| parsed.subject_der() == subject)
            })
        };
        if let Some(index) = find(&self.anchor_certificates) {
            return Some((&self.anchor_certificates[index], true));
        }
        find(&self.intermediates).map(|index| (&self.intermediates[index], false))
    }
}

/// Whether the key of `issuer` made the signature in `parts`.
fn has_signed(issuer: &Certificate, parts: &SignedParts<'_>) -> bool {
    let key = issuer.public_key_der().into();
    let Ok(key) = webpki::RawPublicKeyEntity::try_from(&key) else {
        return false;
    };
    default_provider()
        .signature_verification_algorithms
        .all
        .iter()
        .filter(|known| known.signature_alg_id().as_ref() == parts.algorithm)
        .any(|known| {
            key.verify_signature(*known, parts.signed, parts.signature)
                .is_ok()
        })
}

/// The maximum number of certificates of a chain that [`describe`] looks at.
const MAX_CHAIN: usize = 16;

/// The error OpenSSL reports for the chain of `leaf`, which webpki rejected with `error`. As in
/// OpenSSL, where each check that fails replaces the error of the previous ones, a problem with the
/// end of the chain is reported only if no certificate before it has expired or isn't valid yet.
fn describe(
    store: &TrustStore,
    leaf: &CertificateDer<'_>,
    peer_certificates: &[CertificateDer<'_>],
    error: webpki::Error,
    now: UnixTime,
) -> VerifyError {
    let Ok(first) = Certificate::parse(leaf) else {
        return VerifyError::new("CERT_REJECTED", "the certificate can't be parsed");
    };
    let mut chain = vec![first];
    let mut trusted = store.anchor_certificates.iter().any(|own| own == leaf);
    let mut from_store = false;
    while !trusted && chain.len() < MAX_CHAIN {
        let last = &chain[chain.len() - 1];
        if last.self_issued() {
            break;
        }
        let issuer = last.issuer_der();
        let (next, ends) = match store.by_subject(&issuer) {
            Some((certificate, ends)) => {
                from_store = true;
                (Certificate::parse(certificate).ok(), ends)
            }
            None => {
                let sent = peer_certificates
                    .iter()
                    .filter_map(|certificate| Certificate::parse(certificate).ok());
                (
                    sent.into_iter().find(|sent| sent.subject_der() == issuer),
                    false,
                )
            }
        };
        let Some(next) = next else {
            break;
        };
        chain.push(next);
        trusted = ends;
    }
    let mut described = None;
    if !trusted {
        let self_issued = chain.last().is_some_and(Certificate::self_issued);
        described = Some(match (self_issued, chain.len()) {
            (true, 1) => ("DEPTH_ZERO_SELF_SIGNED_CERT", "self-signed certificate"),
            (true, _) => (
                "SELF_SIGNED_CERT_IN_CHAIN",
                "self-signed certificate in certificate chain",
            ),
            (false, _) if from_store => (
                "UNABLE_TO_GET_ISSUER_CERT",
                "unable to get issuer certificate",
            ),
            (false, 1) => (
                "UNABLE_TO_VERIFY_LEAF_SIGNATURE",
                "unable to verify the first certificate",
            ),
            (false, _) => (
                "UNABLE_TO_GET_ISSUER_CERT_LOCALLY",
                "unable to get local issuer certificate",
            ),
        });
    }
    let badly_signed = match (&error, &chain[..]) {
        (webpki::Error::InvalidSignatureForPublicKey, _) => true,
        // webpki doesn't check the signatures of certificates of version 1.
        (webpki::Error::UnsupportedCertVersion, [_, issuer]) if trusted => {
            signed_parts(leaf).is_ok_and(|parts| !has_signed(issuer, &parts))
        }
        _ => false,
    };
    if badly_signed {
        described = Some(("CERT_SIGNATURE_FAILURE", "certificate signature failure"));
    }
    for certificate in chain.iter().rev() {
        described = certificate.validity_error(now).or(described);
    }
    match described {
        Some((code, message)) => VerifyError::new(code, message),
        None => describe_webpki(error),
    }
}

/// The error for the chain that webpki rejected with `error`, if its certificates lead to a trusted
/// one and are all valid at the current time.
fn describe_webpki(error: webpki::Error) -> VerifyError {
    use webpki::Error;
    match error {
        Error::CertRevoked => VerifyError::new("CERT_REVOKED", "certificate revoked"),
        Error::UnknownRevocationStatus => {
            VerifyError::new("UNABLE_TO_GET_CRL", "unable to get certificate CRL")
        }
        Error::CrlExpired { .. } => VerifyError::new("CRL_HAS_EXPIRED", "CRL has expired"),
        Error::InvalidCrlSignatureForPublicKey => {
            VerifyError::new("CRL_SIGNATURE_FAILURE", "CRL signature failure")
        }
        Error::EndEntityUsedAsCa => VerifyError::new("INVALID_CA", "invalid CA certificate"),
        Error::PathLenConstraintViolated => {
            VerifyError::new("PATH_LENGTH_EXCEEDED", "path length constraint exceeded")
        }
        Error::MaximumPathDepthExceeded => {
            VerifyError::new("CERT_CHAIN_TOO_LONG", "certificate chain too long")
        }
        Error::NameConstraintViolation => {
            VerifyError::new("PERMITTED_VIOLATION", "permitted subtree violation")
        }
        Error::RequiredEkuNotFoundContext(_) => {
            VerifyError::new("INVALID_PURPOSE", "unsuitable certificate purpose")
        }
        Error::UnsupportedCriticalExtension => VerifyError::new(
            "UNHANDLED_CRITICAL_EXTENSION",
            "unhandled critical extension",
        ),
        Error::UnsupportedCertVersion => VerifyError::new(
            "CERT_REJECTED",
            "the chain has an X.509 certificate of a version before 3",
        ),
        Error::CaUsedAsEndEntity => VerifyError::new(
            "CERT_REJECTED",
            "the peer's certificate is a CA certificate",
        ),
        error => VerifyError::new(
            "CERT_REJECTED",
            format!("the certificate chain isn't valid: {error}"),
        ),
    }
}

/// What a [`PeerVerifier`] does during the handshake.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verify {
    /// Fail the handshake unless the chain is valid. The caller checks the server's name.
    Chain,
    /// Fail the handshake unless the chain is valid and the certificate is for the server's name.
    ChainAndName,
    /// Accept any certificate. The caller asks [`super::Session::verify_peer`] whether the chain
    /// is valid.
    Report,
}

/// The OCSP response a server sent with its certificate, empty if it sent none, or `None` before
/// it sent its certificate.
pub(super) type OcspResponse = Arc<Mutex<Option<Vec<u8>>>>;

/// Verifies the certificate of a peer and its signature of the handshake.
#[derive(Debug)]
pub(super) struct PeerVerifier {
    store: Arc<TrustStore>,
    mode: Verify,
    /// The names of the trusted certificates, which a server sends to clients.
    hints: Vec<DistinguishedName>,
    /// Whether a client without a certificate is rejected.
    mandatory: bool,
    /// Where the server's OCSP response is stored. It isn't checked.
    ocsp: Option<OcspResponse>,
}

impl PeerVerifier {
    /// Verify the chain of a peer that sent `chain`, a leaf certificate and those that follow it.
    pub(super) fn verify_chain(
        &self,
        chain: &[CertificateDer<'_>],
        is_server: bool,
    ) -> Result<(), VerifyError> {
        let role = if is_server {
            PeerRole::Server
        } else {
            PeerRole::Client
        };
        match chain.split_first() {
            Some((leaf, rest)) => self.store.verify(leaf, rest, role, UnixTime::now()),
            None => Err(VerifyError::new(
                "UNABLE_TO_GET_ISSUER_CERT",
                "unable to get issuer certificate",
            )),
        }
    }

    /// Verify `dss`, the peer's signature of `message`, with the key of `certificate`. The key is
    /// used whatever the certificate's version and extensions are, which verifying its chain
    /// checks.
    fn verify_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
        tls13: bool,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let parsed = Certificate::parse(certificate)
            .map_err(|_| rustls::Error::InvalidCertificate(CertificateError::BadEncoding))?;
        let key = parsed.public_key_der().into();
        let algorithms = &default_provider().signature_verification_algorithms;
        if tls13 {
            return rustls::crypto::verify_tls13_signature_with_raw_key(
                message, &key, dss, algorithms,
            );
        }
        let bad_signature = rustls::Error::InvalidCertificate(CertificateError::BadSignature);
        let candidates = algorithms
            .mapping
            .iter()
            .find(|(scheme, _)| *scheme == dss.scheme)
            .map(|(_, candidates)| *candidates)
            .ok_or_else(|| bad_signature.clone())?;
        let key = webpki::RawPublicKeyEntity::try_from(&key).map_err(|_| bad_signature.clone())?;
        let valid = candidates.iter().any(|algorithm| {
            key.verify_signature(*algorithm, message, dss.signature())
                .is_ok()
        });
        if valid {
            Ok(HandshakeSignatureValid::assertion())
        } else {
            Err(bad_signature)
        }
    }

    fn schemes() -> Vec<SignatureScheme> {
        default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// `error` as the error of the handshake that it fails, from which
/// [`TlsError::from`](super::TlsError) gets it back.
fn handshake_error(error: VerifyError) -> rustls::Error {
    rustls::Error::InvalidCertificate(CertificateError::Other(rustls::OtherError(Arc::new(error))))
}

impl ServerCertVerifier for PeerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if let Some(ocsp) = &self.ocsp {
            *ocsp.lock().unwrap_or_else(PoisonError::into_inner) = Some(ocsp_response.to_vec());
        }
        if self.mode == Verify::Report {
            return Ok(ServerCertVerified::assertion());
        }
        self.store
            .verify(end_entity, intermediates, PeerRole::Server, now)
            .map_err(handshake_error)?;
        if self.mode == Verify::ChainAndName {
            EndEntityCert::try_from(end_entity)
                .and_then(|leaf| leaf.verify_is_valid_for_subject_name(server_name))
                .map_err(|_| {
                    handshake_error(VerifyError::new(
                        "HOSTNAME_MISMATCH",
                        format!(
                            "the server's certificate isn't valid for `{}`",
                            server_name.to_str()
                        ),
                    ))
                })?;
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.verify_signature(message, cert, dss, false)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.verify_signature(message, cert, dss, true)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        Self::schemes()
    }
}

impl ClientCertVerifier for PeerVerifier {
    fn client_auth_mandatory(&self) -> bool {
        self.mandatory
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &self.hints
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        if self.mode != Verify::Report {
            self.store
                .verify(end_entity, intermediates, PeerRole::Client, now)
                .map_err(handshake_error)?;
        }
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.verify_signature(message, cert, dss, false)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.verify_signature(message, cert, dss, true)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        Self::schemes()
    }
}

/// The certificates and revocation lists that the peers of sessions are verified against.
///
/// rustls resumes a session only with the verifier that verified it, so each mode has one verifier,
/// which every session that uses this value or a clone of it shares.
#[derive(Clone, Debug)]
pub struct Trust {
    store: Arc<TrustStore>,
    chain: Arc<PeerVerifier>,
    chain_and_name: Arc<PeerVerifier>,
    report: Arc<PeerVerifier>,
}

impl Trust {
    fn new(store: TrustStore) -> Self {
        let store = Arc::new(store);
        let verifier = |mode| {
            Arc::new(PeerVerifier {
                store: Arc::clone(&store),
                mode,
                hints: Vec::new(),
                mandatory: false,
                ocsp: None,
            })
        };
        Trust {
            chain: verifier(Verify::Chain),
            chain_and_name: verifier(Verify::ChainAndName),
            report: verifier(Verify::Report),
            store,
        }
    }

    /// Trust the certificates in the PEM files `pems`, and check the chains against the
    /// certificate revocation lists `crls` if there are any. If `allow_partial_chain` is set, a
    /// certificate ends a chain even if it isn't self-issued. As in Node.js, a file without
    /// certificates adds none, and the certificates after one that can't be read are ignored.
    pub fn from_pem(pems: &[&[u8]], crls: Vec<Crl>, allow_partial_chain: bool) -> Self {
        let mut store = TrustStore {
            crls,
            ..TrustStore::default()
        };
        for pem in pems {
            for certificate in CertificateDer::pem_slice_iter(pem).map_while(Result::ok) {
                // A certificate that can't be parsed isn't trusted.
                let _ = store.add(certificate, allow_partial_chain);
            }
        }
        Trust::new(store)
    }

    /// Trust the default certificates, which are [`bundled_certificates`] and
    /// [`extra_certificates`], and the certificates `added`. Check the chains against `crls` if
    /// there are any.
    fn default_with(
        added: &[CertificateDer<'static>],
        crls: &[Crl],
        allow_partial_chain: bool,
    ) -> Self {
        // The bundled certificates are self-issued, so `allow_partial_chain` doesn't matter.
        let mut store = bundled_store().clone();
        store.crls = crls.to_vec();
        for certificate in extra_certificates().iter().chain(added) {
            let _ = store.add(certificate.clone(), allow_partial_chain);
        }
        Trust::new(store)
    }

    /// Trust `added` as well as the certificates of `self`.
    fn with_added(&self, added: &[CertificateDer<'static>], allow_partial_chain: bool) -> Self {
        let mut store = TrustStore {
            crls: self.store.crls.clone(),
            ..TrustStore::default()
        };
        let own = [&self.store.anchor_certificates, &self.store.intermediates];
        for certificate in own.into_iter().flatten().chain(added) {
            let _ = store.add(certificate.clone(), allow_partial_chain);
        }
        Trust::new(store)
    }

    pub(super) fn verifier(&self, mode: Verify) -> Arc<PeerVerifier> {
        Arc::clone(match mode {
            Verify::Chain => &self.chain,
            Verify::ChainAndName => &self.chain_and_name,
            Verify::Report => &self.report,
        })
    }

    /// Like [`Trust::verifier`], but the verifier belongs to one session, whose OCSP response it
    /// stores in `ocsp`.
    pub(super) fn verifier_with_ocsp(&self, mode: Verify, ocsp: OcspResponse) -> Arc<PeerVerifier> {
        Arc::new(PeerVerifier {
            store: Arc::clone(&self.store),
            mode,
            hints: Vec::new(),
            mandatory: false,
            ocsp: Some(ocsp),
        })
    }

    /// The verifier of a server that asks its clients for a certificate. If `reject` is set, a
    /// client without a valid one is rejected during the handshake.
    pub(super) fn client_verifier(&self, reject: bool) -> Arc<PeerVerifier> {
        let hints = self
            .store
            .anchor_certificates
            .iter()
            .filter_map(|certificate| Certificate::parse(certificate).ok())
            .map(|parsed| DistinguishedName::from(parsed.subject_der()))
            .collect();
        Arc::new(PeerVerifier {
            store: Arc::clone(&self.store),
            mode: if reject {
                Verify::Chain
            } else {
                Verify::Report
            },
            hints,
            mandatory: reject,
            ocsp: None,
        })
    }

    /// Append the trusted certificates that issued the last certificate of `chain`, going by their
    /// names, up to a self-issued one.
    pub fn complete_chain(&self, chain: &mut Vec<CertificateDer<'static>>) {
        while chain.len() < MAX_CHAIN {
            let last = chain.last().and_then(|last| Certificate::parse(last).ok());
            let Some(last) = last.filter(|last| !last.self_issued()) else {
                return;
            };
            match self.issuer_of(&last) {
                Some(issuer) => chain.push(issuer),
                None => return,
            }
        }
    }

    /// The trusted certificate that issued `certificate`, going by its name.
    pub fn issuer_of(&self, certificate: &Certificate) -> Option<CertificateDer<'static>> {
        self.store
            .by_subject(&certificate.issuer_der())
            .map(|(issuer, _)| issuer.clone())
    }
}

/// A certificate revocation list.
#[derive(Clone, Debug)]
pub struct Crl(Arc<CertRevocationList<'static>>);

impl Crl {
    /// The revocation lists in the PEM file `pem`, or `None` if it has none or one can't be parsed.
    pub fn from_pem(pem: &[u8]) -> Option<Vec<Crl>> {
        let mut crls = Vec::new();
        for der in rustls::pki_types::CertificateRevocationListDer::pem_slice_iter(pem) {
            let owned = OwnedCertRevocationList::from_der(&der.ok()?).ok()?;
            crls.push(Crl(Arc::new(owned.into())));
        }
        (!crls.is_empty()).then_some(crls)
    }
}

/// The Mozilla root certificates.
pub fn bundled_certificates() -> &'static [CertificateDer<'static>] {
    webpki_root_certs::TLS_SERVER_ROOT_CERTS
}

/// A store of the [`bundled_certificates`], which the first call parses.
fn bundled_store() -> &'static TrustStore {
    static STORE: OnceLock<TrustStore> = OnceLock::new();
    STORE.get_or_init(|| {
        let mut store = TrustStore::default();
        for certificate in bundled_certificates() {
            let _ = store.add(certificate.clone(), false);
        }
        debug_assert!(store.intermediates.is_empty());
        store
    })
}

/// Parse the bundled certificates, which would otherwise delay the first session. Called before a
/// snapshot is taken.
pub fn prepare_default_certificates() {
    bundled_store();
}

/// What the first session reads of its environment.
struct Defaults {
    extra: Option<Arc<[CertificateDer<'static>]>>,
    trust: Option<Trust>,
}

static DEFAULTS: Mutex<Defaults> = Mutex::new(Defaults {
    extra: None,
    trust: None,
});

fn defaults() -> MutexGuard<'static, Defaults> {
    DEFAULTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Forget the certificates read from `NODE_EXTRA_CA_CERTS`, so that they are read again. An
/// instance resumed from a snapshot calls this, since its environment differs from the one the
/// snapshot was taken in. On wasm, they are read at once, because reading them later would block
/// the requests that the instance serves by then. The runtime calls this when it starts too.
pub fn reload_default_certificates() {
    *defaults() = Defaults {
        extra: None,
        trust: None,
    };
    if cfg!(target_arch = "wasm32") {
        extra_certificates();
    }
}

/// The path in the `NODE_EXTRA_CA_CERTS` environment variable.
fn extra_certificates_path() -> Option<std::ffi::OsString> {
    // libc's copy of the environment can be that of the instance a snapshot was taken of.
    #[cfg(target_arch = "wasm32")]
    let path = crate::process::env_vars()
        .into_iter()
        .find_map(|(name, value)| (name == "NODE_EXTRA_CA_CERTS").then(|| value.into()));
    #[cfg(not(target_arch = "wasm32"))]
    let path = std::env::var_os("NODE_EXTRA_CA_CERTS");
    path.filter(|path: &std::ffi::OsString| !path.is_empty())
}

/// The certificates of the PEM file that the `NODE_EXTRA_CA_CERTS` environment variable names,
/// which is read on the first call. If the file can't be read or a certificate in it can't be
/// parsed, a warning is printed to stderr, and the certificates before that one are returned.
pub fn extra_certificates() -> Arc<[CertificateDer<'static>]> {
    let read = || {
        let mut certificates = Vec::new();
        if let Some(path) = extra_certificates_path() {
            if let Err(error) = read_certificates(&path, &mut certificates) {
                eprintln!(
                    "Warning: Ignoring extra certs from `{}`, load failed: {error}",
                    path.to_string_lossy()
                );
            }
        }
        certificates.into()
    };
    Arc::clone(defaults().extra.get_or_insert_with(read))
}

/// Which certificates a context trusts.
#[derive(Debug)]
pub enum TrustSource {
    /// The default certificates, [`bundled_certificates`] and [`extra_certificates`], as they are
    /// when a session starts, and the certificates `added`.
    Default {
        added: Vec<CertificateDer<'static>>,
        crls: Vec<Crl>,
        allow_partial_chain: bool,
    },
    Custom(Trust),
}

impl TrustSource {
    /// The default certificates.
    pub fn default_certificates() -> Self {
        TrustSource::Default {
            added: Vec::new(),
            crls: Vec::new(),
            allow_partial_chain: false,
        }
    }

    /// Trust the certificates of the PEM file `pem` too, as [`Trust::from_pem`] reads it.
    pub fn with_certificates(&self, pem: &[u8]) -> Self {
        let more = CertificateDer::pem_slice_iter(pem).map_while(Result::ok);
        match self {
            TrustSource::Default {
                added,
                crls,
                allow_partial_chain,
            } => TrustSource::Default {
                added: added.iter().cloned().chain(more).collect(),
                crls: crls.clone(),
                allow_partial_chain: *allow_partial_chain,
            },
            TrustSource::Custom(trust) => {
                TrustSource::Custom(trust.with_added(&more.collect::<Vec<_>>(), false))
            }
        }
    }

    /// The certificates to verify the peer of a new session against.
    pub fn resolve(&self) -> Trust {
        match self {
            TrustSource::Custom(trust) => trust.clone(),
            TrustSource::Default {
                added,
                crls,
                allow_partial_chain,
            } if !added.is_empty() || !crls.is_empty() || *allow_partial_chain => {
                Trust::default_with(added, crls, *allow_partial_chain)
            }
            TrustSource::Default { .. } => {
                if let Some(trust) = &defaults().trust {
                    return trust.clone();
                }
                let trust = Trust::default_with(&[], &[], false);
                defaults().trust.get_or_insert(trust).clone()
            }
        }
    }
}

/// Append the certificates of the PEM file at `path` to `certificates`, up to the first one that
/// can't be read or parsed, whose error is returned.
fn read_certificates(
    path: &std::ffi::OsStr,
    certificates: &mut Vec<CertificateDer<'static>>,
) -> Result<(), String> {
    let pem = std::fs::read(path).map_err(|error| error.to_string())?;
    for certificate in CertificateDer::pem_slice_iter(&pem) {
        let certificate = certificate.map_err(|error| error.to_string())?;
        webpki::anchor_from_trusted_cert(&certificate).map_err(|error| error.to_string())?;
        certificates.push(certificate);
    }
    Ok(())
}
