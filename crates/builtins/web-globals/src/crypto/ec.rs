// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Elliptic curve keys, ECDSA and ECDH for `crypto.subtle` and `node:crypto`, with the curves P-256,
//! P-384, P-521 and secp256k1. `crypto.subtle` doesn't support secp256k1.

use k256::elliptic_curve::Generate;
use p256::ecdsa::signature::hazmat::{PrehashVerifier, RandomizedPrehashSigner};
use pkcs8::der::asn1::{AnyRef, UintRef};
use pkcs8::der::{Decode, Encode, Reader};
use pkcs8::ObjectIdentifier;

use super::asymmetric::PlatformRng;
use super::rsa::strip_zeros;

/// A named curve.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Curve {
    #[default]
    P256,
    P384,
    P521,
    Secp256k1,
}

impl Curve {
    pub const ALL: [Curve; 4] = [Curve::P256, Curve::P384, Curve::P521, Curve::Secp256k1];

    /// The name in JSON Web Keys, which `crypto.subtle` uses too.
    pub fn name(self) -> &'static str {
        match self {
            Curve::P256 => "P-256",
            Curve::P384 => "P-384",
            Curve::P521 => "P-521",
            Curve::Secp256k1 => "secp256k1",
        }
    }

    /// The object identifier in encoded keys.
    pub fn oid(self) -> ObjectIdentifier {
        ObjectIdentifier::new_unwrap(match self {
            Curve::P256 => "1.2.840.10045.3.1.7",
            Curve::P384 => "1.3.132.0.34",
            Curve::P521 => "1.3.132.0.35",
            Curve::Secp256k1 => "1.3.132.0.10",
        })
    }

    /// The curve with the object identifier `oid`.
    pub fn from_oid(oid: ObjectIdentifier) -> Option<Curve> {
        Curve::ALL.into_iter().find(|curve| curve.oid() == oid)
    }

    /// The size in bytes of a coordinate, a private key and each integer of a signature.
    pub fn size(self) -> usize {
        match self {
            Curve::P256 | Curve::Secp256k1 => 32,
            Curve::P384 => 48,
            Curve::P521 => 66,
        }
    }

    /// The bytes of the integer `bytes` with [`Self::size`] bytes, or `None` if it is larger.
    fn pad(self, bytes: &[u8]) -> Option<Vec<u8>> {
        let bytes = strip_zeros(bytes);
        let mut padded = vec![0; self.size().checked_sub(bytes.len())?];
        padded.extend_from_slice(bytes);
        Some(padded)
    }
}

/// A public key: a point on the curve other than the point at infinity.
#[derive(Clone, PartialEq, Eq)]
pub enum EcPublicKey {
    P256(p256::ecdsa::VerifyingKey),
    P384(p384::ecdsa::VerifyingKey),
    P521(p521::ecdsa::VerifyingKey),
    Secp256k1(k256::ecdsa::VerifyingKey),
}

/// The secret scalar of a private key, with its public key.
#[derive(Clone)]
pub enum EcPrivateKey {
    P256(p256::ecdsa::SigningKey),
    P384(p384::ecdsa::SigningKey),
    P521(p521::ecdsa::SigningKey),
    Secp256k1(k256::ecdsa::SigningKey),
}

/// Evaluate `$body` with `$curve` bound to the crate of the curve `$value`, and wrap the result, an
/// `Option`, in the variant of `$key` for the curve.
macro_rules! new_key {
    ($key:ident, $value:expr, |$curve:ident| $body:expr) => {
        match $value {
            Curve::P256 => {
                use p256 as $curve;
                $body.map($key::P256)
            }
            Curve::P384 => {
                use p384 as $curve;
                $body.map($key::P384)
            }
            Curve::P521 => {
                use p521 as $curve;
                $body.map($key::P521)
            }
            Curve::Secp256k1 => {
                use k256 as $curve;
                $body.map($key::Secp256k1)
            }
        }
    };
}

/// Evaluate `$body` with `$inner` bound to the key in `$value` and `$curve` to the crate of its curve.
macro_rules! with_key {
    ($key:ident, $value:expr, |$inner:ident, $curve:ident| $body:expr) => {
        match $value {
            $key::P256($inner) => {
                #[allow(unused_imports)]
                use p256 as $curve;
                $body
            }
            $key::P384($inner) => {
                #[allow(unused_imports)]
                use p384 as $curve;
                $body
            }
            $key::P521($inner) => {
                #[allow(unused_imports)]
                use p521 as $curve;
                $body
            }
            $key::Secp256k1($inner) => {
                #[allow(unused_imports)]
                use k256 as $curve;
                $body
            }
        }
    };
}

impl EcPublicKey {
    /// The key whose point is `point` in the compressed or uncompressed format of SEC 1, or `None` if
    /// it isn't a point on `curve` or if it is the point at infinity.
    pub fn from_point(curve: Curve, point: &[u8]) -> Option<Self> {
        // The crates also support the compact format, which SEC 1 doesn't define.
        if !matches!(point.first(), Some(2..=4)) {
            return None;
        }
        new_key!(EcPublicKey, curve, |lib| {
            lib::ecdsa::VerifyingKey::from_sec1_bytes(point).ok()
        })
    }

    /// The key with the coordinates `x` and `y`, which can have any number of zeros at the start.
    pub fn from_coordinates(curve: Curve, x: &[u8], y: &[u8]) -> Option<Self> {
        let mut point = vec![4];
        point.extend_from_slice(&curve.pad(x)?);
        point.extend_from_slice(&curve.pad(y)?);
        Self::from_point(curve, &point)
    }

    pub fn curve(&self) -> Curve {
        match self {
            EcPublicKey::P256(_) => Curve::P256,
            EcPublicKey::P384(_) => Curve::P384,
            EcPublicKey::P521(_) => Curve::P521,
            EcPublicKey::Secp256k1(_) => Curve::Secp256k1,
        }
    }

    /// The point in the compressed or the uncompressed format.
    pub fn point(&self, compressed: bool) -> Vec<u8> {
        with_key!(EcPublicKey, self, |key, lib| key
            .to_sec1_point(compressed)
            .as_bytes()
            .to_vec())
    }

    /// Whether `signature`, the integers `r` and `s` with [`Curve::size`] bytes each, is an ECDSA
    /// signature of `hash`.
    pub fn verify(&self, hash: &[u8], signature: &[u8]) -> bool {
        if let EcPublicKey::Secp256k1(key) = self {
            // The crate only accepts the lower one of the two values for `s` that are valid.
            return k256::ecdsa::Signature::from_slice(signature)
                .is_ok_and(|signature| key.verify_prehash(hash, &signature.normalize_s()).is_ok());
        }
        with_key!(EcPublicKey, self, |key, lib| {
            lib::ecdsa::Signature::from_slice(signature)
                .is_ok_and(|signature| key.verify_prehash(hash, &signature).is_ok())
        })
    }
}

impl PartialEq for EcPrivateKey {
    fn eq(&self, other: &Self) -> bool {
        self.public_key() == other.public_key()
    }
}

impl EcPrivateKey {
    /// The key with the secret scalar `scalar`, which can have any number of zeros at the start, or
    /// `None` if it is 0 or not less than the order of `curve`.
    pub fn from_scalar(curve: Curve, scalar: &[u8]) -> Option<Self> {
        let scalar = curve.pad(scalar)?;
        new_key!(EcPrivateKey, curve, |lib| {
            lib::ecdsa::SigningKey::from_slice(&scalar).ok()
        })
    }

    /// Generate a key.
    pub fn generate(curve: Curve) -> Self {
        let rng = &mut PlatformRng;
        let key = new_key!(EcPrivateKey, curve, |lib| {
            Some(lib::ecdsa::SigningKey::generate_from_rng(rng))
        });
        key.expect("generating a key can't fail")
    }

    pub fn public_key(&self) -> EcPublicKey {
        match self {
            EcPrivateKey::P256(key) => EcPublicKey::P256(*key.verifying_key()),
            EcPrivateKey::P384(key) => EcPublicKey::P384(*key.verifying_key()),
            EcPrivateKey::P521(key) => EcPublicKey::P521(*key.verifying_key()),
            EcPrivateKey::Secp256k1(key) => EcPublicKey::Secp256k1(*key.verifying_key()),
        }
    }

    /// The secret scalar with [`Curve::size`] bytes.
    pub fn scalar(&self) -> Vec<u8> {
        with_key!(EcPrivateKey, self, |key, lib| key.to_bytes().to_vec())
    }

    /// An ECDSA signature of `hash`: the integers `r` and `s` with [`Curve::size`] bytes each. The
    /// secret number of the signature is derived from the key, the hash and random bytes, as section
    /// 3.6 of RFC 6979 describes it. Returns `None` if signing fails.
    pub fn sign(&self, hash: &[u8]) -> Option<Vec<u8>> {
        let rng = &mut PlatformRng;
        with_key!(EcPrivateKey, self, |key, lib| {
            let signature: lib::ecdsa::Signature = key.sign_prehash_with_rng(rng, hash).ok()?;
            Some(signature.to_bytes().to_vec())
        })
    }

    /// The ECDH shared secret of this key and `public`, or `None` if the curves differ.
    pub fn diffie_hellman(&self, public: &EcPublicKey) -> Option<Vec<u8>> {
        macro_rules! derive {
            ($lib:ident, $key:expr, $public:expr) => {
                $lib::ecdh::diffie_hellman($key.as_nonzero_scalar(), $public.as_affine())
                    .raw_secret_bytes()
                    .to_vec()
            };
        }
        Some(match (self, public) {
            (EcPrivateKey::P256(key), EcPublicKey::P256(public)) => derive!(p256, key, public),
            (EcPrivateKey::P384(key), EcPublicKey::P384(public)) => derive!(p384, key, public),
            (EcPrivateKey::P521(key), EcPublicKey::P521(public)) => derive!(p521, key, public),
            (EcPrivateKey::Secp256k1(key), EcPublicKey::Secp256k1(public)) => {
                derive!(k256, key, public)
            }
            _ => return None,
        })
    }
}

/// The DER encoding of `signature`, the integers `r` and `s` with the same number of bytes, as the
/// `ECDSA-Sig-Value` structure of RFC 3279.
pub fn signature_to_der(signature: &[u8]) -> Option<Vec<u8>> {
    let (r, s) = signature.split_at(signature.len() / 2);
    let value = [UintRef::new(r).ok()?, UintRef::new(s).ok()?];
    value.to_der().ok()
}

/// The integers `r` and `s`, with [`Curve::size`] bytes each, of the signature with the DER encoding
/// `der`, or `None` if it is malformed or if an integer is too large for `curve`.
pub fn signature_from_der(curve: Curve, der: &[u8]) -> Option<Vec<u8>> {
    let value = AnyRef::from_der(der).ok()?;
    let (r, s): (UintRef<'_>, UintRef<'_>) = value
        .sequence(|reader| -> pkcs8::der::Result<_> { Ok((reader.decode()?, reader.decode()?)) })
        .ok()?;
    let mut signature = curve.pad(r.as_bytes())?;
    signature.extend_from_slice(&curve.pad(s.as_bytes())?);
    Some(signature)
}
