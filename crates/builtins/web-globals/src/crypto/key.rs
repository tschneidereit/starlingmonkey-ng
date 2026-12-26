// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The `CryptoKey` interface. <https://w3c.github.io/webcrypto/#cryptokey-interface>

use std::rc::Rc;

use core_runtime::{webidl_dictionary, webidl_interface, webidl_methods};
use js::class::Ref;
use js::conversion::ToJSVal;
use js::error::ExnThrown;
use js::gc::handle::Heap;
use js::gc::scope::Scope;
use js::{Array, Object, Uint8Array};

use super::asymmetric::{PrivateKey, PublicKey};
use super::ec::Curve;

js::webidl_enum! {
    /// <https://w3c.github.io/webcrypto/#dfn-KeyFormat>
    pub(super) enum KeyFormat {
        Raw => "raw",
        Spki => "spki",
        Pkcs8 => "pkcs8",
        Jwk => "jwk",
    }
}

js::webidl_enum! {
    /// <https://w3c.github.io/webcrypto/#dfn-KeyUsage>
    #[derive(PartialOrd, Ord)]
    pub(super) enum KeyUsage {
        Encrypt => "encrypt",
        Decrypt => "decrypt",
        Sign => "sign",
        Verify => "verify",
        DeriveKey => "deriveKey",
        DeriveBits => "deriveBits",
        WrapKey => "wrapKey",
        UnwrapKey => "unwrapKey",
    }
}

/// The normalized value of `usages`: without duplicates, in the order in which the specification
/// lists the recognized values.
///
/// <https://w3c.github.io/webcrypto/#concept-usages-normalized>
pub(super) fn normalize_usages(mut usages: Vec<KeyUsage>) -> Vec<KeyUsage> {
    usages.sort_unstable();
    usages.dedup();
    usages
}

/// The hash functions that `crypto.subtle` supports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Hash {
    #[default]
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Hash {
    pub(super) const ALL: [Hash; 4] = [Hash::Sha1, Hash::Sha256, Hash::Sha384, Hash::Sha512];

    /// The recognized algorithm name, which [`super::digest`] also accepts.
    pub(super) fn name(self) -> &'static str {
        match self {
            Hash::Sha1 => "SHA-1",
            Hash::Sha256 => "SHA-256",
            Hash::Sha384 => "SHA-384",
            Hash::Sha512 => "SHA-512",
        }
    }

    /// The name of the digest, as [`super::digest::digest_name`] returns it.
    pub(super) fn digest(self) -> &'static str {
        match self {
            Hash::Sha1 => "sha1",
            Hash::Sha256 => "sha256",
            Hash::Sha384 => "sha384",
            Hash::Sha512 => "sha512",
        }
    }

    /// The `alg` of an HMAC key with this hash in a JSON Web Key.
    pub(super) fn jwk_alg(self) -> &'static str {
        match self {
            Hash::Sha1 => "HS1",
            Hash::Sha256 => "HS256",
            Hash::Sha384 => "HS384",
            Hash::Sha512 => "HS512",
        }
    }

    /// The size of the hash function's input blocks in bits.
    pub(super) fn block_bits(self) -> u32 {
        match self {
            Hash::Sha1 | Hash::Sha256 => 512,
            Hash::Sha384 | Hash::Sha512 => 1024,
        }
    }

    /// The size of the hash function's output in bits.
    pub(super) fn output_bits(self) -> u32 {
        match self {
            Hash::Sha1 => 160,
            Hash::Sha256 => 256,
            Hash::Sha384 => 384,
            Hash::Sha512 => 512,
        }
    }
}

/// The recognized algorithm name of HMAC.
pub(super) const HMAC: &str = "HMAC";
/// The recognized algorithm name of HKDF.
pub(super) const HKDF: &str = "HKDF";
/// The recognized algorithm name of PBKDF2.
pub(super) const PBKDF2: &str = "PBKDF2";
/// The recognized algorithm name of Ed25519.
pub(super) const ED25519: &str = "Ed25519";
/// The recognized algorithm name of X25519.
pub(super) const X25519: &str = "X25519";

/// The mode of an AES algorithm of the Web Cryptography API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AesMode {
    Cbc,
    Ctr,
    Gcm,
    Kw,
}

impl AesMode {
    pub(super) const ALL: [AesMode; 4] = [AesMode::Cbc, AesMode::Ctr, AesMode::Gcm, AesMode::Kw];

    /// The recognized algorithm name.
    pub(super) fn name(self) -> &'static str {
        match self {
            AesMode::Cbc => "AES-CBC",
            AesMode::Ctr => "AES-CTR",
            AesMode::Gcm => "AES-GCM",
            AesMode::Kw => "AES-KW",
        }
    }

    /// The `alg` of a key with `length` bits in a JSON Web Key, such as `A128GCM`.
    pub(super) fn jwk_alg(self, length: u16) -> String {
        format!("A{length}{}", &self.name()["AES-".len()..])
    }
}

/// The scheme of an RSA algorithm of the Web Cryptography API.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RsaScheme {
    Pkcs1,
    Pss,
    Oaep,
}

impl RsaScheme {
    pub(super) const ALL: [RsaScheme; 3] = [RsaScheme::Pkcs1, RsaScheme::Pss, RsaScheme::Oaep];

    /// The recognized algorithm name.
    pub(super) fn name(self) -> &'static str {
        match self {
            RsaScheme::Pkcs1 => "RSASSA-PKCS1-v1_5",
            RsaScheme::Pss => "RSA-PSS",
            RsaScheme::Oaep => "RSA-OAEP",
        }
    }

    /// The `alg` of a key with `hash` in a JSON Web Key.
    pub(super) fn jwk_alg(self, hash: Hash) -> String {
        let size = &hash.name()["SHA-".len()..];
        match (self, hash) {
            (RsaScheme::Pkcs1, _) => format!("RS{size}"),
            (RsaScheme::Pss, _) => format!("PS{size}"),
            (RsaScheme::Oaep, Hash::Sha1) => "RSA-OAEP".into(),
            (RsaScheme::Oaep, _) => format!("RSA-OAEP-{size}"),
        }
    }
}

/// An algorithm of the Web Cryptography API for keys on NIST's elliptic curves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EcScheme {
    Ecdsa,
    Ecdh,
}

impl EcScheme {
    pub(super) const ALL: [EcScheme; 2] = [EcScheme::Ecdsa, EcScheme::Ecdh];

    /// The recognized algorithm name.
    pub(super) fn name(self) -> &'static str {
        match self {
            EcScheme::Ecdsa => "ECDSA",
            EcScheme::Ecdh => "ECDH",
        }
    }
}

/// The algorithm of a key, with the members of its `KeyAlgorithm` dictionary. The modulus length
/// and the public exponent of an RSA key aren't included.
#[derive(Clone, Copy)]
pub(super) enum KeyAlgorithm {
    /// <https://w3c.github.io/webcrypto/#AesKeyAlgorithm-dictionary>, with the length in bits.
    Aes {
        mode: AesMode,
        length: u16,
    },
    /// <https://w3c.github.io/webcrypto/#HmacKeyAlgorithm-dictionary>, with the length in bits.
    Hmac {
        hash: Hash,
        length: u32,
    },
    Hkdf,
    Pbkdf2,
    /// <https://w3c.github.io/webcrypto/#RsaHashedKeyAlgorithm-dictionary>
    Rsa {
        scheme: RsaScheme,
        hash: Hash,
    },
    /// <https://w3c.github.io/webcrypto/#EcKeyAlgorithm-dictionary>
    Ec {
        scheme: EcScheme,
        curve: Curve,
    },
    Ed25519,
    X25519,
}

impl Default for KeyAlgorithm {
    fn default() -> Self {
        KeyAlgorithm::Hmac {
            hash: Hash::default(),
            length: 0,
        }
    }
}

impl KeyAlgorithm {
    /// The recognized algorithm name.
    pub(super) fn name(self) -> &'static str {
        match self {
            KeyAlgorithm::Aes { mode, .. } => mode.name(),
            KeyAlgorithm::Hmac { .. } => HMAC,
            KeyAlgorithm::Hkdf => HKDF,
            KeyAlgorithm::Pbkdf2 => PBKDF2,
            KeyAlgorithm::Rsa { scheme, .. } => scheme.name(),
            KeyAlgorithm::Ec { scheme, .. } => scheme.name(),
            KeyAlgorithm::Ed25519 => ED25519,
            KeyAlgorithm::X25519 => X25519,
        }
    }

    /// The usages of the public key and of the private key of a key pair. They are empty for the
    /// algorithms of secret keys.
    pub(super) fn key_pair_usages(self) -> (&'static [KeyUsage], &'static [KeyUsage]) {
        use KeyUsage::*;
        match self {
            KeyAlgorithm::Rsa {
                scheme: RsaScheme::Oaep,
                ..
            } => (&[Encrypt, WrapKey], &[Decrypt, UnwrapKey]),
            KeyAlgorithm::Rsa { .. }
            | KeyAlgorithm::Ec {
                scheme: EcScheme::Ecdsa,
                ..
            }
            | KeyAlgorithm::Ed25519 => (&[Verify], &[Sign]),
            KeyAlgorithm::Ec {
                scheme: EcScheme::Ecdh,
                ..
            }
            | KeyAlgorithm::X25519 => (&[], &[DeriveKey, DeriveBits]),
            KeyAlgorithm::Aes { .. }
            | KeyAlgorithm::Hmac { .. }
            | KeyAlgorithm::Hkdf
            | KeyAlgorithm::Pbkdf2 => (&[], &[]),
        }
    }
}

/// The key material that the `[[handle]]` internal slot of a [`CryptoKey`] represents. The type of
/// the material determines the `[[type]]` internal slot.
pub enum KeyMaterial {
    /// The bytes of a secret key. The bits of an HMAC key after its first `length` bits are 0.
    Secret(Vec<u8>),
    Public(Rc<PublicKey>),
    Private(Rc<PrivateKey>),
}

impl Default for KeyMaterial {
    fn default() -> Self {
        KeyMaterial::Secret(Vec::new())
    }
}

/// <https://w3c.github.io/webcrypto/#JsonWebKey-dictionary>
#[webidl_dictionary]
pub(super) struct JsonWebKey {
    pub(super) alg: Option<String>,
    pub(super) crv: Option<String>,
    pub(super) d: Option<String>,
    pub(super) dp: Option<String>,
    pub(super) dq: Option<String>,
    pub(super) e: Option<String>,
    pub(super) ext: Option<bool>,
    pub(super) k: Option<String>,
    #[webidl(name = "key_ops")]
    pub(super) key_ops: Option<Vec<String>>,
    pub(super) kty: Option<String>,
    pub(super) n: Option<String>,
    pub(super) oth: Option<Vec<RsaOtherPrimesInfo>>,
    pub(super) p: Option<String>,
    pub(super) q: Option<String>,
    pub(super) qi: Option<String>,
    #[webidl(name = "use")]
    pub(super) key_use: Option<String>,
    pub(super) x: Option<String>,
    pub(super) y: Option<String>,
}

/// <https://w3c.github.io/webcrypto/#dfn-RsaOtherPrimesInfo>. Keys with more than two primes aren't
/// supported, so the members are only converted.
#[webidl_dictionary]
#[allow(dead_code)]
pub(super) struct RsaOtherPrimesInfo {
    d: Option<String>,
    r: Option<String>,
    t: Option<String>,
}

/// <https://w3c.github.io/webcrypto/#cryptokey-interface>
#[webidl_interface]
pub struct CryptoKey {
    /// The `[[algorithm]]` internal slot.
    #[no_trace]
    pub(super) key_algorithm: KeyAlgorithm,
    #[no_trace]
    pub(super) extractable: bool,
    #[no_trace]
    pub(super) usages: Vec<KeyUsage>,
    /// The `[[handle]]` internal slot.
    #[no_trace]
    material: KeyMaterial,
    /// The `publicExponent` with which an RSA key was generated. It can have zeros at the start.
    #[no_trace]
    generated_exponent: Option<Rc<[u8]>>,
    /// The `[[algorithm_cached]]` internal slot, or `None` until it is read.
    algorithm_cached: Option<Heap<js::object::Object>>,
    /// The `[[usages_cached]]` internal slot, or `None` until it is read.
    usages_cached: Option<Heap<js::object::Object>>,
}

#[webidl_methods]
impl CryptoKey {
    /// <https://w3c.github.io/webcrypto/#dom-cryptokey-type>
    #[getter(name = "type")]
    fn key_type(&self) -> &'static str {
        match self.data().material {
            KeyMaterial::Secret(_) => "secret",
            KeyMaterial::Public(_) => "public",
            KeyMaterial::Private(_) => "private",
        }
    }

    /// <https://w3c.github.io/webcrypto/#dom-cryptokey-extractable>
    #[getter]
    fn extractable(&self) -> bool {
        self.data().extractable
    }

    /// <https://w3c.github.io/webcrypto/#dom-cryptokey-algorithm>
    #[getter]
    fn algorithm<'r>(&self, scope: &'r Scope<'_>) -> Result<Object<'r>, ExnThrown> {
        let cached = self.data().algorithm_cached.as_ref().map(|o| o.get(scope));
        if let Some(cached) = cached {
            return Ok(cached);
        }
        let key_algorithm = self.data().key_algorithm;
        let algorithm = Object::new_plain(scope)?;
        algorithm.set_property(scope, c"name", key_algorithm.name())?;
        match key_algorithm {
            KeyAlgorithm::Aes { length, .. } => {
                algorithm.set_property(scope, c"length", length)?;
            }
            KeyAlgorithm::Hmac { hash, length } => {
                algorithm.set_property(scope, c"length", length)?;
                algorithm.set_property(scope, c"hash", hash_object(scope, hash)?)?;
            }
            KeyAlgorithm::Rsa { hash, .. } => {
                if let Some((bits, exponent)) = self.rsa_parameters() {
                    algorithm.set_property(scope, c"modulusLength", bits)?;
                    let exponent = Uint8Array::with_data(scope, &exponent)?;
                    algorithm.set_property(scope, c"publicExponent", exponent)?;
                }
                algorithm.set_property(scope, c"hash", hash_object(scope, hash)?)?;
            }
            KeyAlgorithm::Ec { curve, .. } => {
                algorithm.set_property(scope, c"namedCurve", curve.name())?;
            }
            KeyAlgorithm::Hkdf
            | KeyAlgorithm::Pbkdf2
            | KeyAlgorithm::Ed25519
            | KeyAlgorithm::X25519 => {}
        }
        self.data_mut().algorithm_cached = Some(Heap::from(algorithm));
        Ok(algorithm)
    }

    /// <https://w3c.github.io/webcrypto/#dom-cryptokey-usages>
    #[getter]
    fn usages<'r>(&self, scope: &'r Scope<'_>) -> Result<Object<'r>, ExnThrown> {
        let cached = self.data().usages_cached.as_ref().map(|o| o.get(scope));
        if let Some(cached) = cached {
            return Ok(cached);
        }
        let usages = *usages_array(scope, &self.data().usages.clone())?;
        self.data_mut().usages_cached = Some(Heap::from(usages));
        Ok(usages)
    }
}

impl<'s> CryptoKey<'s> {
    /// A new secret key of `bytes` for `key_algorithm`. An HMAC key has only the first `length`
    /// bits of `bytes`, whose size is `length` rounded up to a whole byte.
    pub(super) fn create_secret(
        scope: &'s Scope<'_>,
        key_algorithm: KeyAlgorithm,
        mut bytes: Vec<u8>,
        extractable: bool,
        usages: Vec<KeyUsage>,
    ) -> Result<Self, ExnThrown> {
        if let KeyAlgorithm::Hmac { length, .. } = key_algorithm {
            let used_bits = length % 8;
            if let Some(last) = bytes.last_mut().filter(|_| used_bits != 0) {
                *last &= 0xffu8 << (8 - used_bits);
            }
        }
        let material = KeyMaterial::Secret(bytes);
        Self::create(scope, key_algorithm, material, extractable, usages, None)
    }

    /// A new key of `material` for `key_algorithm`. `generated_exponent` is the `publicExponent` with
    /// which an RSA key was generated, or `None` for every other key.
    pub(super) fn create(
        scope: &'s Scope<'_>,
        key_algorithm: KeyAlgorithm,
        material: KeyMaterial,
        extractable: bool,
        usages: Vec<KeyUsage>,
        generated_exponent: Option<Rc<[u8]>>,
    ) -> Result<Self, ExnThrown> {
        js::class::create_instance_with::<CryptoKeyImpl>(scope, |_| CryptoKeyImpl {
            key_algorithm,
            extractable,
            usages: normalize_usages(usages),
            material,
            generated_exponent,
            algorithm_cached: None,
            usages_cached: None,
        })
    }

    /// The bytes of a secret key. They are empty for a public or private key.
    pub fn secret_bytes(&self) -> Ref<'_, [u8]> {
        Ref::map(self.data(), |data| match &data.material {
            KeyMaterial::Secret(bytes) => bytes.as_slice(),
            KeyMaterial::Public(_) | KeyMaterial::Private(_) => &[],
        })
    }

    /// The key material of a public key.
    pub fn public_key(&self) -> Option<Rc<PublicKey>> {
        match &self.data().material {
            KeyMaterial::Public(key) => Some(key.clone()),
            _ => None,
        }
    }

    /// The key material of a private key.
    pub fn private_key(&self) -> Option<Rc<PrivateKey>> {
        match &self.data().material {
            KeyMaterial::Private(key) => Some(key.clone()),
            _ => None,
        }
    }

    /// The size of the modulus in bits and the public exponent of an RSA key.
    fn rsa_parameters(&self) -> Option<(u32, Rc<[u8]>)> {
        let data = self.data();
        let public = match &data.material {
            KeyMaterial::Public(key) => match &**key {
                PublicKey::Rsa(key) => key,
                _ => return None,
            },
            KeyMaterial::Private(key) => match &**key {
                PrivateKey::Rsa(key) => key.public_key(),
                _ => return None,
            },
            KeyMaterial::Secret(_) => return None,
        };
        let exponent = data.generated_exponent.clone();
        let exponent = exponent.unwrap_or_else(|| public.exponent().into());
        Some((public.modulus_bits(), exponent))
    }

    /// A copy of the bytes of a secret key. Failing to allocate it reports out of memory.
    pub fn copy_secret_bytes(&self, scope: &Scope<'_>) -> Result<Vec<u8>, ExnThrown> {
        js::typedarray::copy_slice_or_report(scope, &self.secret_bytes())
    }

    /// The value of the `[[extractable]]` internal slot.
    pub fn is_extractable(&self) -> bool {
        self.data().extractable
    }

    /// Whether the key can be used for `usage`.
    pub(super) fn allows(&self, usage: KeyUsage) -> bool {
        self.data().usages.contains(&usage)
    }
}

/// The `KeyAlgorithm` dictionary of `hash`.
fn hash_object<'s>(scope: &'s Scope<'_>, hash: Hash) -> Result<Object<'s>, ExnThrown> {
    let object = Object::new_plain(scope)?;
    object.set_property(scope, c"name", hash.name())?;
    Ok(object)
}

/// A new array of the names of `usages`.
pub(super) fn usages_array<'s>(
    scope: &'s Scope<'_>,
    usages: &[KeyUsage],
) -> Result<Array<'s>, ExnThrown> {
    let names: Vec<&str> = usages.iter().map(KeyUsage::as_str).collect();
    let names = names.to_jsval_throwing(scope)?;
    Object::from_raw_value(scope, *names)
        .ok()
        .and_then(|names| names.cast::<Array>().ok())
        .ok_or(ExnThrown)
}
