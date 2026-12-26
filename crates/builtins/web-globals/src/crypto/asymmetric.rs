// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The public and private keys of `crypto.subtle` and `node:crypto`, and their encodings as
//! `SubjectPublicKeyInfo`, PKCS #8 and SEC 1 structures and as JSON Web Keys.

use std::convert::Infallible;
use std::ffi::CStr;

use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use pkcs8::der::asn1::{Any, AnyRef, BitStringRef, OctetStringRef, UintRef};
use pkcs8::der::{Decode, Encode, Reader, Tag};
use pkcs8::spki::{AlgorithmIdentifierRef, SubjectPublicKeyInfoRef};
use pkcs8::{ObjectIdentifier, PrivateKeyInfoRef};
use rsa::rand_core::{TryCryptoRng, TryRng};
use sec1::{EcParameters, EcPrivateKey as EcPrivateKeyInfo};
use x25519_dalek::{x25519, X25519_BASEPOINT_BYTES};

use super::dh::{DhParams, DhPrivateKey, DhPublicKey};
use super::digest::{constant_time_eq, digest_from_oid, digest_oid, hasher};
use super::ec::{signature_from_der, Curve, EcPrivateKey, EcPublicKey};
use super::rsa::{PssRestriction, RsaKind, RsaPrivateKey, RsaPublicKey};

/// The random numbers of [`platform::random`] for the crates that implement the algorithms. Every
/// request gets new random numbers from the platform. None are kept, because they would become part
/// of a snapshot of the instance.
pub(super) struct PlatformRng;

impl TryRng for PlatformRng {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        let mut bytes = [0; 4];
        platform::random::fill(&mut bytes);
        Ok(u32::from_le_bytes(bytes))
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        let mut bytes = [0; 8];
        platform::random::fill(&mut bytes);
        Ok(u64::from_le_bytes(bytes))
    }

    fn try_fill_bytes(&mut self, bytes: &mut [u8]) -> Result<(), Infallible> {
        platform::random::fill(bytes);
        Ok(())
    }
}

impl TryCryptoRng for PlatformRng {}

/// The object identifiers of the algorithms of keys, from RFC 8017, RFC 5480, RFC 8410 and PKCS #3.
const RSA_ENCRYPTION: ObjectIdentifier = pkcs1::ALGORITHM_OID;
const RSASSA_PSS: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.10");
const MGF1: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.8");
const EC_PUBLIC_KEY: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.2.1");
const X25519: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.101.110");
const ED25519: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.101.112");
const DH_KEY_AGREEMENT: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.3.1");

/// The object identifiers of the algorithms of signatures with RSASSA-PKCS1-v1_5 and ECDSA, with
/// their digests, from RFC 8017, RFC 5758 and NIST's registry.
const SIGNATURE_ALGORITHMS: [(ObjectIdentifier, &str, ObjectIdentifier); 22] = {
    const fn algorithm(
        id: &'static str,
        digest: &'static str,
        key: ObjectIdentifier,
    ) -> (ObjectIdentifier, &'static str, ObjectIdentifier) {
        (ObjectIdentifier::new_unwrap(id), digest, key)
    }
    [
        algorithm("1.2.840.113549.1.1.4", "md5", RSA_ENCRYPTION),
        algorithm("1.2.840.113549.1.1.5", "sha1", RSA_ENCRYPTION),
        algorithm("1.2.840.113549.1.1.11", "sha256", RSA_ENCRYPTION),
        algorithm("1.2.840.113549.1.1.12", "sha384", RSA_ENCRYPTION),
        algorithm("1.2.840.113549.1.1.13", "sha512", RSA_ENCRYPTION),
        algorithm("1.2.840.113549.1.1.14", "sha224", RSA_ENCRYPTION),
        algorithm("1.2.840.113549.1.1.15", "sha512-224", RSA_ENCRYPTION),
        algorithm("1.2.840.113549.1.1.16", "sha512-256", RSA_ENCRYPTION),
        algorithm("1.3.36.3.3.1.2", "ripemd160", RSA_ENCRYPTION),
        algorithm("2.16.840.1.101.3.4.3.13", "sha3-224", RSA_ENCRYPTION),
        algorithm("2.16.840.1.101.3.4.3.14", "sha3-256", RSA_ENCRYPTION),
        algorithm("2.16.840.1.101.3.4.3.15", "sha3-384", RSA_ENCRYPTION),
        algorithm("2.16.840.1.101.3.4.3.16", "sha3-512", RSA_ENCRYPTION),
        algorithm("1.2.840.10045.4.1", "sha1", EC_PUBLIC_KEY),
        algorithm("1.2.840.10045.4.3.1", "sha224", EC_PUBLIC_KEY),
        algorithm("1.2.840.10045.4.3.2", "sha256", EC_PUBLIC_KEY),
        algorithm("1.2.840.10045.4.3.3", "sha384", EC_PUBLIC_KEY),
        algorithm("1.2.840.10045.4.3.4", "sha512", EC_PUBLIC_KEY),
        algorithm("2.16.840.1.101.3.4.3.9", "sha3-224", EC_PUBLIC_KEY),
        algorithm("2.16.840.1.101.3.4.3.10", "sha3-256", EC_PUBLIC_KEY),
        algorithm("2.16.840.1.101.3.4.3.11", "sha3-384", EC_PUBLIC_KEY),
        algorithm("2.16.840.1.101.3.4.3.12", "sha3-512", EC_PUBLIC_KEY),
    ]
};

/// The size in bytes of the keys of Ed25519 and X25519.
pub const CURVE25519_KEY_SIZE: usize = 32;

/// The members of a JSON Web Key that contain the key's material, in Node.js's order. The values
/// only contain ASCII characters that JSON doesn't escape.
pub type JwkMembers = Vec<(&'static CStr, String)>;

/// `bytes` in base64url without padding.
fn base64url(bytes: &[u8]) -> String {
    crate::base64::encode(bytes, true).unwrap_or_default()
}

/// The curve in the parameters of `algorithm`, or `None` if they are missing or don't name a
/// supported curve.
fn named_curve(algorithm: &AlgorithmIdentifierRef<'_>) -> Option<Curve> {
    Curve::from_oid(algorithm.parameters_oid().ok()?)
}

/// The restriction in the parameters of the `id-RSASSA-PSS` algorithm identifier `algorithm`, or
/// `None` if they are malformed or not supported.
fn pss_kind(algorithm: &AlgorithmIdentifierRef<'_>) -> Option<RsaKind> {
    let Some(parameters) = &algorithm.parameters else {
        return Some(RsaKind::Pss(None));
    };
    let parameters = parameters
        .decode_as::<pkcs1::RsaPssParamsOwned>()
        .ok()
        .filter(|parameters| parameters.mask_gen.oid == MGF1)?;
    Some(RsaKind::Pss(Some(PssRestriction {
        digest: digest_from_oid(parameters.hash.oid)?,
        mgf1_digest: digest_from_oid(parameters.mask_gen.parameters.as_ref()?.oid)?,
        salt_length: parameters.salt_len,
    })))
}

/// The parameters of the algorithm identifier of RSA keys with `kind`. `digest_parameters` are the
/// parameters of the identifiers of the digests.
fn rsa_parameters(kind: RsaKind, digest_parameters: Option<AnyRef<'static>>) -> Option<Any> {
    let RsaKind::Pss(restriction) = kind else {
        return Some(Any::null());
    };
    let restriction = restriction?;
    let hash = |digest| AlgorithmIdentifierRef {
        oid: digest_oid(digest),
        parameters: digest_parameters,
    };
    let parameters = pkcs1::RsaPssParamsRef {
        hash: hash(restriction.digest),
        mask_gen: pkcs8::spki::AlgorithmIdentifier {
            oid: MGF1,
            parameters: Some(hash(restriction.mgf1_digest)),
        },
        salt_len: restriction.salt_length,
        trailer_field: Default::default(),
    };
    Some(Any::encode_from(&parameters).expect("the size of the parameters is limited"))
}

/// The DER encoding of the `INTEGER` with the big-endian bytes `integer`.
fn uint_der(integer: &[u8]) -> Vec<u8> {
    let integer = UintRef::new(integer).expect("the size of the integers is limited");
    integer
        .to_der()
        .expect("the size of the integers is limited")
}

/// The big-endian bytes of the integer `der`.
fn uint_bytes(der: &[u8]) -> Option<&[u8]> {
    UintRef::from_der(der)
        .ok()
        .map(|integer| integer.as_bytes())
}

/// The prime and the generator in the parameters of the PKCS #3 algorithm identifier `algorithm`, or
/// `None` if they are malformed or if the prime is too large for keys.
fn dh_params(algorithm: &AlgorithmIdentifierRef<'_>) -> Option<DhParams> {
    let parameters = algorithm.parameters?.sequence(|reader| {
        let prime = UintRef::decode(reader)?;
        let generator = UintRef::decode(reader)?;
        // The size of the private keys can follow.
        if !reader.is_finished() {
            u32::decode(reader)?;
        }
        Ok::<_, pkcs8::der::Error>(DhParams::new(prime.as_bytes(), generator.as_bytes()))
    });
    let limit = super::dh::MAX_PRIME_BITS;
    parameters
        .ok()?
        .filter(|params| params.prime_bits() <= limit)
}

/// The DER encoding of a `SubjectPublicKeyInfo` structure.
fn key_info(algorithm: AlgorithmIdentifierRef<'_>, key: &[u8]) -> Vec<u8> {
    let info = SubjectPublicKeyInfoRef {
        algorithm,
        subject_public_key: BitStringRef::from_bytes(key).expect("the key is short"),
    };
    info.to_der().expect("the size of the key is limited")
}

/// The `SubjectPublicKeyInfo` structure that OpenSSL's `i2d_RSA_PUBKEY` writes for `key`. A key for
/// RSASSA-PSS has the algorithm identifier of other RSA keys, with its own parameters.
pub fn rsa_pubkey(key: &RsaPublicKey) -> Vec<u8> {
    let parameters = rsa_parameters(key.kind, None);
    let algorithm = AlgorithmIdentifierRef {
        oid: RSA_ENCRYPTION,
        parameters: parameters.as_ref().map(AnyRef::from),
    };
    key_info(algorithm, &key.to_pkcs1())
}

/// Call `encode` with the algorithm identifier of the keys of `public`.
fn with_algorithm<R>(
    public: &PublicKey,
    encode: impl FnOnce(AlgorithmIdentifierRef<'_>) -> R,
) -> R {
    let (oid, parameters) = match public {
        PublicKey::Rsa(key) => {
            let oid = match key.kind {
                RsaKind::Unrestricted => RSA_ENCRYPTION,
                RsaKind::Pss(_) => RSASSA_PSS,
            };
            (oid, rsa_parameters(key.kind, Some(AnyRef::NULL)))
        }
        PublicKey::Ec(key) => {
            let curve = key.curve().oid();
            let curve = Any::encode_from(&curve).expect("an identifier is short");
            (EC_PUBLIC_KEY, Some(curve))
        }
        PublicKey::Ed25519(_) => (ED25519, None),
        PublicKey::X25519(_) => (X25519, None),
        PublicKey::Dh(key) => {
            let params = [
                uint_der(key.params.prime()),
                uint_der(key.params.generator()),
            ];
            let params = Any::new(Tag::Sequence, params.concat());
            (
                DH_KEY_AGREEMENT,
                Some(params.expect("the size of the prime is limited")),
            )
        }
    };
    encode(AlgorithmIdentifierRef {
        oid,
        parameters: parameters.as_ref().map(AnyRef::from),
    })
}

/// A public key.
#[derive(Clone, PartialEq, Eq)]
pub enum PublicKey {
    Rsa(RsaPublicKey),
    Ec(EcPublicKey),
    /// The bytes don't have to encode a point on the curve. If they don't, no signature is valid.
    Ed25519([u8; CURVE25519_KEY_SIZE]),
    X25519([u8; CURVE25519_KEY_SIZE]),
    /// Only `node:crypto` has these keys.
    Dh(Box<DhPublicKey>),
}

impl PublicKey {
    /// The key of the `SubjectPublicKeyInfo` structure `der`, or `None` if it is invalid or if the
    /// algorithm isn't supported.
    pub fn from_spki(der: &[u8]) -> Option<Self> {
        Self::from_key_info(SubjectPublicKeyInfoRef::from_der(der).ok()?)
    }

    fn from_key_info(info: SubjectPublicKeyInfoRef<'_>) -> Option<Self> {
        let algorithm = &info.algorithm;
        let key = info.subject_public_key.as_bytes()?;
        let rsa = |kind| {
            let mut key = RsaPublicKey::from_pkcs1(key)?;
            key.kind = kind;
            Some(PublicKey::Rsa(key))
        };
        match algorithm.oid {
            RSA_ENCRYPTION => rsa(RsaKind::Unrestricted),
            RSASSA_PSS => rsa(pss_kind(algorithm)?),
            EC_PUBLIC_KEY => {
                EcPublicKey::from_point(named_curve(algorithm)?, key).map(PublicKey::Ec)
            }
            ED25519 if algorithm.parameters.is_none() => key.try_into().ok().map(Self::Ed25519),
            X25519 if algorithm.parameters.is_none() => key.try_into().ok().map(Self::X25519),
            DH_KEY_AGREEMENT => {
                let params = dh_params(algorithm)?;
                let public = super::rsa::strip_zeros(uint_bytes(key)?).into();
                Some(Self::Dh(Box::new(DhPublicKey { params, public })))
            }
            _ => None,
        }
    }

    /// Whether `signature` is the signature of `message` with this key and the algorithm of the
    /// `AlgorithmIdentifier` with the contents `algorithm`, as in certificates. It isn't if the
    /// algorithm isn't supported or needs another type of key.
    pub fn verify_with_algorithm(
        &self,
        algorithm: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> bool {
        let algorithm = Any::new(Tag::Sequence, algorithm);
        let algorithm = algorithm.as_ref().ok();
        let algorithm =
            algorithm.and_then(|any| any.decode_as::<AlgorithmIdentifierRef<'_>>().ok());
        let Some(algorithm) = algorithm else {
            return false;
        };
        let hash = |digest: &str| {
            let mut hasher = hasher(digest).expect("the digest is supported");
            hasher.update(message);
            hasher.finalize()
        };
        if algorithm.oid == RSASSA_PSS {
            let (PublicKey::Rsa(key), Some(RsaKind::Pss(Some(restriction)))) =
                (self, pss_kind(&algorithm))
            else {
                return false;
            };
            let salt_length = Some(usize::from(restriction.salt_length));
            // The `rsa` crate uses the digest of the message for MGF1 too.
            return restriction.digest == restriction.mgf1_digest
                && key.verify_pss(
                    restriction.digest,
                    salt_length,
                    &hash(restriction.digest),
                    signature,
                );
        }
        let known = SIGNATURE_ALGORITHMS
            .iter()
            .find(|(id, ..)| *id == algorithm.oid);
        match (self, known) {
            (PublicKey::Rsa(key), Some((_, digest, RSA_ENCRYPTION))) => {
                key.kind == RsaKind::Unrestricted
                    && key.verify_pkcs1(digest, &hash(digest), signature)
            }
            (PublicKey::Ec(key), Some((_, digest, EC_PUBLIC_KEY))) => {
                let signature = signature_from_der(key.curve(), signature);
                signature.is_some_and(|signature| key.verify(&hash(digest), &signature))
            }
            (PublicKey::Ed25519(key), None) if algorithm.oid == ED25519 => {
                ed25519_verify(key, message, signature)
            }
            _ => false,
        }
    }

    /// The DER encoding of the key's `SubjectPublicKeyInfo` structure, with the uncompressed point of
    /// an elliptic curve key.
    pub fn to_spki(&self) -> Vec<u8> {
        let key = match self {
            PublicKey::Rsa(key) => key.to_pkcs1(),
            PublicKey::Ec(key) => key.point(false),
            PublicKey::Ed25519(key) | PublicKey::X25519(key) => key.to_vec(),
            PublicKey::Dh(key) => uint_der(&key.public),
        };
        with_algorithm(self, |algorithm| key_info(algorithm, &key))
    }

    /// The members of the JSON Web Key. A Diffie-Hellman key has none, because the format doesn't
    /// support it.
    pub fn jwk_members(&self) -> JwkMembers {
        match self {
            PublicKey::Dh(_) => Vec::new(),
            PublicKey::Rsa(key) => vec![
                (c"kty", "RSA".into()),
                (c"n", base64url(&key.modulus())),
                (c"e", base64url(&key.exponent())),
            ],
            PublicKey::Ec(key) => {
                let point = key.point(false);
                let (x, y) = point[1..].split_at(key.curve().size());
                vec![
                    (c"kty", "EC".into()),
                    (c"x", base64url(x)),
                    (c"y", base64url(y)),
                    (c"crv", key.curve().name().into()),
                ]
            }
            PublicKey::Ed25519(key) | PublicKey::X25519(key) => {
                let name = match self {
                    PublicKey::Ed25519(_) => "Ed25519",
                    _ => "X25519",
                };
                vec![
                    (c"crv", name.into()),
                    (c"x", base64url(key)),
                    (c"kty", "OKP".into()),
                ]
            }
        }
    }
}

/// Whether `signature` is an Ed25519 signature of `message` for `public`. Signatures and keys with
/// points of small order are invalid.
pub fn ed25519_verify(
    public: &[u8; CURVE25519_KEY_SIZE],
    message: &[u8],
    signature: &[u8],
) -> bool {
    let key = VerifyingKey::from_bytes(public).ok();
    let signature = ed25519_dalek::Signature::from_slice(signature).ok();
    key.zip(signature)
        .is_some_and(|(key, signature)| key.verify_strict(message, &signature).is_ok())
}

/// The shared secret of X25519 for the private key `private` and the public key `public`, or `None`
/// if it is all zeros, which a public key of small order causes.
pub fn x25519_shared_secret(
    private: &[u8; CURVE25519_KEY_SIZE],
    public: &[u8; CURVE25519_KEY_SIZE],
) -> Option<[u8; CURVE25519_KEY_SIZE]> {
    let secret = x25519(*private, *public);
    (!constant_time_eq(&secret, &[0; CURVE25519_KEY_SIZE])).then_some(secret)
}

/// A private key.
#[derive(Clone)]
pub enum PrivateKey {
    Rsa(Box<RsaPrivateKey>),
    Ec(EcPrivateKey),
    Ed25519(Box<SigningKey>),
    X25519 {
        private: [u8; CURVE25519_KEY_SIZE],
        public: [u8; CURVE25519_KEY_SIZE],
    },
    /// Only `node:crypto` has these keys.
    Dh(Box<DhPrivateKey>),
}

/// Keys are equal if their public keys are, because each public key belongs to one private key.
impl PartialEq for PrivateKey {
    fn eq(&self, other: &Self) -> bool {
        self.public_key() == other.public_key()
    }
}

impl PrivateKey {
    /// The Ed25519 key with the secret `seed`.
    pub fn ed25519(seed: &[u8; CURVE25519_KEY_SIZE]) -> Self {
        PrivateKey::Ed25519(Box::new(SigningKey::from_bytes(seed)))
    }

    /// The X25519 key with the secret bytes `private`.
    pub fn x25519(private: [u8; CURVE25519_KEY_SIZE]) -> Self {
        let public = x25519(private, X25519_BASEPOINT_BYTES);
        PrivateKey::X25519 { private, public }
    }

    /// Generate an Ed25519 key.
    pub fn generate_ed25519() -> Self {
        Self::ed25519(&random_curve25519_key())
    }

    /// Generate an X25519 key.
    pub fn generate_x25519() -> Self {
        Self::x25519(random_curve25519_key())
    }

    pub fn public_key(&self) -> PublicKey {
        match self {
            PrivateKey::Rsa(key) => PublicKey::Rsa(key.public_key().clone()),
            PrivateKey::Ec(key) => PublicKey::Ec(key.public_key()),
            PrivateKey::Ed25519(key) => PublicKey::Ed25519(key.verifying_key().to_bytes()),
            PrivateKey::X25519 { public, .. } => PublicKey::X25519(*public),
            PrivateKey::Dh(key) => PublicKey::Dh(Box::new(key.public.clone())),
        }
    }

    /// The key of the PKCS #8 `PrivateKeyInfo` structure `der`, or `None` if it is invalid or if the
    /// algorithm isn't supported.
    pub fn from_pkcs8(der: &[u8]) -> Option<Self> {
        let info = PrivateKeyInfoRef::from_der(der).ok()?;
        let algorithm = &info.algorithm;
        let key = info.private_key.as_bytes();
        let rsa = |kind| {
            let mut key = RsaPrivateKey::from_pkcs1(key)?;
            key.set_kind(kind);
            Some(PrivateKey::Rsa(Box::new(key)))
        };
        let curve25519_key = || -> Option<[u8; CURVE25519_KEY_SIZE]> {
            let key = <&OctetStringRef>::from_der(key).ok()?;
            let key = key.as_bytes().try_into().ok()?;
            algorithm.parameters.is_none().then_some(key)
        };
        match algorithm.oid {
            RSA_ENCRYPTION => rsa(RsaKind::Unrestricted),
            RSASSA_PSS => rsa(pss_kind(algorithm)?),
            EC_PUBLIC_KEY => Self::from_ec_key_info(key, Some(named_curve(algorithm)?)),
            ED25519 => curve25519_key().map(|seed| Self::ed25519(&seed)),
            X25519 => curve25519_key().map(Self::x25519),
            DH_KEY_AGREEMENT => {
                let key = DhPrivateKey::new(dh_params(algorithm)?, uint_bytes(key)?)?;
                Some(PrivateKey::Dh(Box::new(key)))
            }
            _ => None,
        }
    }

    /// The DER encoding of the key's PKCS #8 `PrivateKeyInfo` structure.
    pub fn to_pkcs8(&self) -> Vec<u8> {
        let curve25519_key = |key: &[u8]| {
            let key = OctetStringRef::new(key).expect("the key is short");
            key.to_der().expect("the key is short")
        };
        let key = match self {
            PrivateKey::Rsa(key) => key.to_pkcs1(),
            // The curve is in the algorithm identifier of the structure that contains the key, and
            // isn't repeated.
            PrivateKey::Ec(key) => ec_key_info(key, false),
            PrivateKey::Ed25519(key) => curve25519_key(key.as_bytes()),
            PrivateKey::X25519 { private, .. } => curve25519_key(private),
            PrivateKey::Dh(key) => uint_der(&key.private),
        };
        with_algorithm(&self.public_key(), |algorithm| {
            let key = OctetStringRef::new(&key).expect("the size of the key is limited");
            let info = PrivateKeyInfoRef::new(algorithm, key);
            info.to_der().expect("the size of the key is limited")
        })
    }

    /// The key of the SEC 1 `ECPrivateKey` structure `der`, or `None` if it is invalid or doesn't
    /// name a supported curve.
    pub fn from_sec1(der: &[u8]) -> Option<Self> {
        Self::from_ec_key_info(der, None)
    }

    /// Like [`Self::from_sec1`], but the structure doesn't have to name the curve if `curve` does. It
    /// must not name another curve.
    fn from_ec_key_info(der: &[u8], curve: Option<Curve>) -> Option<Self> {
        let info = EcPrivateKeyInfo::from_der(der).ok()?;
        let curve = match info.parameters {
            Some(parameters) => {
                let named = Curve::from_oid(parameters.named_curve()?)?;
                Some(named).filter(|named| curve.is_none_or(|curve| curve == *named))
            }
            None => curve,
        }?;
        let key = EcPrivateKey::from_scalar(curve, info.private_key)?;
        // A public key that belongs to another private key is an error.
        if let Some(point) = info.public_key {
            let public = EcPublicKey::from_point(curve, point)?;
            if public != key.public_key() {
                return None;
            }
        }
        Some(PrivateKey::Ec(key))
    }

    /// The members of the JSON Web Key.
    pub fn jwk_members(&self) -> JwkMembers {
        let mut members = self.public_key().jwk_members();
        match self {
            PrivateKey::Rsa(key) => {
                let names = [c"d", c"p", c"q", c"dp", c"dq", c"qi"];
                let values = key.private_parts();
                members.extend(names.into_iter().zip(values.iter().map(|v| base64url(v))));
            }
            PrivateKey::Ec(key) => members.push((c"d", base64url(&key.scalar()))),
            PrivateKey::Ed25519(key) => members.insert(1, (c"d", base64url(key.as_bytes()))),
            PrivateKey::X25519 { private, .. } => members.insert(1, (c"d", base64url(private))),
            PrivateKey::Dh(_) => {}
        }
        members
    }
}

/// The DER encoding of the SEC 1 `ECPrivateKey` structure of `key`, which names the curve if
/// `with_curve` is true.
pub fn ec_key_info(key: &EcPrivateKey, with_curve: bool) -> Vec<u8> {
    let public = key.public_key();
    let info = EcPrivateKeyInfo {
        private_key: &key.scalar(),
        parameters: with_curve.then(|| EcParameters::NamedCurve(public.curve().oid())),
        public_key: Some(&public.point(false)),
    };
    info.to_der().expect("the size of the key is limited")
}

/// The Ed25519 signature of `message`.
pub fn ed25519_sign(key: &SigningKey, message: &[u8]) -> Vec<u8> {
    key.sign(message).to_bytes().to_vec()
}

/// Random bytes for a private key of Ed25519 or X25519.
fn random_curve25519_key() -> [u8; CURVE25519_KEY_SIZE] {
    let mut key = [0; CURVE25519_KEY_SIZE];
    platform::random::fill(&mut key);
    key
}
