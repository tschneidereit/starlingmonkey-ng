// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The cryptography of TLS sessions: aws-lc-rs natively and ring on wasm, and the names OpenSSL
//! gives the cipher suites both provide.

use std::sync::{Arc, OnceLock};

use rustls::crypto::CryptoProvider;
use rustls::{CipherSuite, NamedGroup};

/// A cipher suite with its names.
#[derive(Clone, Copy, Debug)]
pub struct Cipher {
    pub(super) suite: CipherSuite,
    /// The name OpenSSL gives the suite.
    pub name: &'static str,
    /// The name the TLS standards give the suite.
    pub standard_name: &'static str,
}

const fn cipher(suite: CipherSuite, name: &'static str, standard_name: &'static str) -> Cipher {
    Cipher {
        suite,
        name,
        standard_name,
    }
}

/// The cipher suites that sessions support, in the order OpenSSL prefers them.
pub const CIPHERS: [Cipher; 9] = [
    cipher(
        CipherSuite::TLS13_AES_256_GCM_SHA384,
        "TLS_AES_256_GCM_SHA384",
        "TLS_AES_256_GCM_SHA384",
    ),
    cipher(
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
        "TLS_CHACHA20_POLY1305_SHA256",
        "TLS_CHACHA20_POLY1305_SHA256",
    ),
    cipher(
        CipherSuite::TLS13_AES_128_GCM_SHA256,
        "TLS_AES_128_GCM_SHA256",
        "TLS_AES_128_GCM_SHA256",
    ),
    cipher(
        CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384,
        "ECDHE-ECDSA-AES256-GCM-SHA384",
        "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
    ),
    cipher(
        CipherSuite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384,
        "ECDHE-RSA-AES256-GCM-SHA384",
        "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
    ),
    cipher(
        CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256,
        "ECDHE-ECDSA-CHACHA20-POLY1305",
        "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
    ),
    cipher(
        CipherSuite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256,
        "ECDHE-RSA-CHACHA20-POLY1305",
        "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256",
    ),
    cipher(
        CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
        "ECDHE-ECDSA-AES128-GCM-SHA256",
        "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
    ),
    cipher(
        CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
        "ECDHE-RSA-AES128-GCM-SHA256",
        "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
    ),
];

impl Cipher {
    /// Whether the suite belongs to TLS 1.3.
    pub fn is_tls13(&self) -> bool {
        self.name.starts_with("TLS_")
    }

    pub(super) fn of(suite: CipherSuite) -> Option<&'static Cipher> {
        CIPHERS.iter().find(|cipher| cipher.suite == suite)
    }
}

/// The provider with every cipher suite and key exchange, in the order of preference.
#[cfg(not(target_arch = "wasm32"))]
fn all() -> CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

/// The provider with every cipher suite and key exchange, in the order of preference. Without AES
/// instructions, ChaCha20-Poly1305 is several times as fast as AES-GCM, so its suites come first.
/// X25519 is the fastest key exchange.
#[cfg(target_arch = "wasm32")]
fn all() -> CryptoProvider {
    use rustls::crypto::ring;
    // Later releases of rustls 0.23 deprecate the function because ring has no post-quantum key
    // exchange.
    #[allow(deprecated)]
    let mut provider = ring::default_provider();
    let is_aes = |suite: &rustls::SupportedCipherSuite| {
        Cipher::of(suite.suite()).is_some_and(|cipher| !cipher.name.contains("CHACHA20"))
    };
    provider.cipher_suites.sort_by_key(is_aes);
    provider.kx_groups = vec![
        ring::kx_group::X25519,
        ring::kx_group::SECP256R1,
        ring::kx_group::SECP384R1,
    ];
    provider
}

/// The provider of sessions that offer every cipher suite.
pub(super) fn default_provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    Arc::clone(PROVIDER.get_or_init(|| Arc::new(all())))
}

/// The provider of sessions that offer `ciphers` and `groups`, in this order, or all of them for
/// `None`.
pub(super) fn provider_with(
    ciphers: Option<&[Cipher]>,
    groups: Option<&[NamedGroup]>,
) -> Arc<CryptoProvider> {
    if ciphers.is_none() && groups.is_none() {
        return default_provider();
    }
    let mut provider = (*default_provider()).clone();
    if let Some(ciphers) = ciphers {
        let suites = std::mem::take(&mut provider.cipher_suites);
        provider.cipher_suites = ciphers
            .iter()
            .filter_map(|cipher| suites.iter().find(|suite| suite.suite() == cipher.suite))
            .copied()
            .collect();
    }
    if let Some(groups) = groups {
        let known = std::mem::take(&mut provider.kx_groups);
        provider.kx_groups = groups
            .iter()
            .filter_map(|group| known.iter().find(|known| known.name() == *group))
            .copied()
            .collect();
    }
    Arc::new(provider)
}

/// The key exchange group that OpenSSL or NIST name `name`, ignoring case, if sessions support it.
pub fn key_exchange_group(name: &str) -> Option<NamedGroup> {
    const NAMES: [(&str, NamedGroup); 7] = [
        ("x25519mlkem768", NamedGroup::X25519MLKEM768),
        ("x25519", NamedGroup::X25519),
        ("prime256v1", NamedGroup::secp256r1),
        ("p-256", NamedGroup::secp256r1),
        ("secp256r1", NamedGroup::secp256r1),
        ("secp384r1", NamedGroup::secp384r1),
        ("p-384", NamedGroup::secp384r1),
    ];
    let name = name.to_ascii_lowercase();
    let group = NAMES.iter().find(|(known, _)| *known == name)?.1;
    default_provider()
        .kx_groups
        .iter()
        .any(|known| known.name() == group)
        .then_some(group)
}
