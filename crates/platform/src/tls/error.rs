// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The errors of TLS sessions, and the errors OpenSSL has for them.

use std::fmt;

use rustls::{AlertDescription, InvalidMessage, PeerIncompatible};

use super::verify::VerifyError;

/// Why a TLS operation failed.
#[derive(Clone, Debug)]
pub enum TlsError {
    /// The peer's certificate chain isn't accepted.
    Verify(VerifyError),
    /// The session failed.
    Session(rustls::Error),
    /// Another failure.
    Other(String),
}

impl fmt::Display for TlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TlsError::Verify(error) => error.fmt(f),
            TlsError::Session(error) => error.fmt(f),
            TlsError::Other(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for TlsError {}

impl From<rustls::Error> for TlsError {
    fn from(error: rustls::Error) -> Self {
        if let rustls::Error::InvalidCertificate(rustls::CertificateError::Other(other)) = &error {
            if let Some(error) = other.0.downcast_ref::<VerifyError>() {
                return TlsError::Verify(error.clone());
            }
        }
        TlsError::Session(error)
    }
}

/// An error of OpenSSL's "SSL routines".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SslError {
    /// The error code, whose first byte is the library's.
    pub number: u32,
    /// The function that reports the error, or an empty string.
    pub function: &'static str,
    /// The reason, such as `wrong version number`.
    pub reason: String,
}

const SSL_LIBRARY: u32 = 0x0A00_0000;

/// The reasons OpenSSL has for the alerts a peer sends, by the alerts' codes.
const ALERT_REASONS: [(u8, &str); 30] = [
    (10, "ssl/tls alert unexpected message"),
    (20, "ssl/tls alert bad record mac"),
    (21, "tlsv1 alert decryption failed"),
    (22, "tlsv1 alert record overflow"),
    (30, "ssl/tls alert decompression failure"),
    (40, "ssl/tls alert handshake failure"),
    (41, "ssl/tls alert no certificate"),
    (42, "ssl/tls alert bad certificate"),
    (43, "ssl/tls alert unsupported certificate"),
    (44, "ssl/tls alert certificate revoked"),
    (45, "ssl/tls alert certificate expired"),
    (46, "ssl/tls alert certificate unknown"),
    (47, "ssl/tls alert illegal parameter"),
    (48, "tlsv1 alert unknown ca"),
    (49, "tlsv1 alert access denied"),
    (50, "tlsv1 alert decode error"),
    (51, "tlsv1 alert decrypt error"),
    (60, "tlsv1 alert export restriction"),
    (70, "tlsv1 alert protocol version"),
    (71, "tlsv1 alert insufficient security"),
    (80, "tlsv1 alert internal error"),
    (86, "tlsv1 alert inappropriate fallback"),
    (90, "tlsv1 alert user cancelled"),
    (100, "tlsv1 alert no renegotiation"),
    (109, "tlsv13 alert missing extension"),
    (110, "tlsv1 unsupported extension"),
    (112, "tlsv1 unrecognized name"),
    (115, "tlsv1 alert unknown psk identity"),
    (116, "tlsv13 alert certificate required"),
    (120, "tlsv1 alert no application protocol"),
];

fn ssl_error(reason_code: u32, function: &'static str, reason: impl Into<String>) -> SslError {
    SslError {
        number: SSL_LIBRARY | reason_code,
        function,
        reason: reason.into(),
    }
}

fn alert_error(alert: AlertDescription) -> SslError {
    let code = u8::from(alert);
    let known = ALERT_REASONS.iter().find(|(known, _)| *known == code);
    let reason = match known {
        Some((_, reason)) => (*reason).to_string(),
        None => format!("unknown alert type {code}"),
    };
    ssl_error(1000 + u32::from(code), "ssl3_read_bytes", reason)
}

impl TlsError {
    /// OpenSSL's error for this one, or `None` if the peer's certificate isn't accepted. A failure
    /// without an equivalent has the reason `tls protocol error` with rustls's description.
    pub fn to_ssl_error(&self) -> Option<SslError> {
        let error = match self {
            TlsError::Verify(_) => return None,
            TlsError::Session(error) => error,
            TlsError::Other(message) => return Some(ssl_error(0, "", message.as_str())),
        };
        let client_hello = "tls_early_post_process_client_hello";
        Some(match error {
            rustls::Error::AlertReceived(alert) => alert_error(*alert),
            rustls::Error::InvalidMessage(
                InvalidMessage::InvalidContentType | InvalidMessage::UnknownProtocolVersion,
            ) => ssl_error(0x10B, "tls_validate_record_header", "wrong version number"),
            rustls::Error::InvalidMessage(InvalidMessage::MessageTooLarge)
            | rustls::Error::PeerSentOversizedRecord => {
                ssl_error(0xC6, "tls_get_more_records", "packet length too long")
            }
            rustls::Error::DecryptError => ssl_error(
                0x119,
                "tls_get_more_records",
                "decryption failed or bad record mac",
            ),
            rustls::Error::InappropriateMessage { .. }
            | rustls::Error::InappropriateHandshakeMessage { .. } => {
                ssl_error(0xF4, "", "unexpected message")
            }
            rustls::Error::NoCertificatesPresented => ssl_error(
                0xC7,
                "tls_process_client_certificate",
                "peer did not return a certificate",
            ),
            rustls::Error::NoApplicationProtocol => {
                ssl_error(0xEB, "tls_handle_alpn", "no application protocol")
            }
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadSignature) => {
                ssl_error(0x7B, "tls_process_cert_verify", "bad signature")
            }
            // The resolver of the server's certificate found none for the client.
            rustls::Error::General(message)
                if message == "no server certificate chain resolved" =>
            {
                ssl_error(0x76, "tls_choose_sigalg", "no suitable signature algorithm")
            }
            rustls::Error::PeerIncompatible(incompatible) => match incompatible {
                PeerIncompatible::NoCipherSuitesInCommon => {
                    ssl_error(0xC1, "tls_post_process_client_hello", "no shared cipher")
                }
                PeerIncompatible::NoKxGroupsInCommon => {
                    ssl_error(0x65, "final_key_share", "no suitable key share")
                }
                PeerIncompatible::NoSignatureSchemesInCommon => {
                    ssl_error(0x76, "tls_choose_sigalg", "no suitable signature algorithm")
                }
                PeerIncompatible::Tls12NotOffered
                | PeerIncompatible::Tls12NotOfferedOrEnabled
                | PeerIncompatible::Tls13RequiredForQuic
                | PeerIncompatible::SupportedVersionsExtensionRequired => {
                    ssl_error(0x102, client_hello, "unsupported protocol")
                }
                PeerIncompatible::ServerDoesNotSupportTls12Or13
                | PeerIncompatible::ServerTlsVersionIsDisabledByOurConfig => {
                    ssl_error(0x102, "ssl_choose_client_version", "unsupported protocol")
                }
                _ => ssl_error(0, "", format!("tls protocol error: {error}")),
            },
            error => ssl_error(0, "", format!("tls protocol error: {error}")),
        })
    }
}

impl SslError {
    /// Node.js's `code` for the error, such as `ERR_SSL_WRONG_VERSION_NUMBER`.
    pub fn code(&self) -> String {
        if self.number == SSL_LIBRARY {
            return "ERR_SSL_PROTOCOL_ERROR".to_string();
        }
        format!(
            "ERR_SSL_{}",
            self.reason.replace(' ', "_").to_ascii_uppercase()
        )
    }
}

impl fmt::Display for SslError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "error:{:08X}:SSL routines:{}:{}",
            self.number, self.function, self.reason
        )
    }
}
