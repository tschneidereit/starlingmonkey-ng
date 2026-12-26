// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! RSA for `crypto.subtle` and `node:crypto`: keys, signatures with the RSASSA-PKCS1-v1_5 and
//! RSASSA-PSS schemes, encryption with the RSAES-PKCS1-v1_5 and RSAES-OAEP schemes, and the
//! operations without padding.
//!
//! Every operation with a private key gets random numbers, with which the `rsa` crate blinds the
//! message, the exponents and the primes. Without them the crate computes the result unblinded, so
//! its functions without a parameter for random numbers aren't used here.

use pkcs1::der::{asn1::UintRef, Decode, Encode};
use rsa::hazmat::{rsa_decrypt_and_check, rsa_encrypt};
use rsa::traits::{PrivateKeyParts, PublicKeyParts, SignatureScheme};
use rsa::{BoxedUint, Oaep, Pkcs1v15Encrypt, Pkcs1v15Sign, Pss};

use super::asymmetric::PlatformRng;
use crate::with_digest;

/// The maximum size of a modulus in bits, which is OpenSSL's limit.
pub const MAX_MODULUS_BITS: usize = 16384;

/// The minimum size in bits of the modulus of a generated key, which is OpenSSL's limit.
pub const MIN_GENERATED_MODULUS_BITS: usize = 512;

/// The integer with the big-endian `bytes`.
pub(super) fn integer(bytes: &[u8]) -> Option<BoxedUint> {
    let bytes = strip_zeros(bytes);
    let bits = u32::try_from(bytes.len().max(1)).ok()?.checked_mul(8)?;
    BoxedUint::from_be_slice(bytes, bits).ok()
}

/// `bytes` without the zeros at its start.
pub fn strip_zeros(bytes: &[u8]) -> &[u8] {
    let zeros = bytes.iter().take_while(|byte| **byte == 0).count();
    &bytes[zeros..]
}

/// The last `size` of the big-endian bytes of `integer`, which are padded with zeros at the start.
/// `integer` must be less than 256^`size`.
pub(super) fn padded(integer: &BoxedUint, size: usize) -> Vec<u8> {
    let bytes = integer.to_be_bytes();
    let mut output = vec![0; size];
    let count = bytes.len().min(size);
    output[size - count..].copy_from_slice(&bytes[bytes.len() - count..]);
    output
}

/// The parameters to which a key with the `id-RSASSA-PSS` algorithm identifier is restricted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PssRestriction {
    /// The name of the digest, as [`super::digest::digest_name`] returns it.
    pub digest: &'static str,
    /// The name of the digest of MGF1.
    pub mgf1_digest: &'static str,
    /// The minimum length of the salt in bytes.
    pub salt_length: u8,
}

/// The algorithm identifier of an RSA key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RsaKind {
    /// `rsaEncryption`, for keys that can be used with every scheme.
    #[default]
    Unrestricted,
    /// `id-RSASSA-PSS`, for keys that are only used with RSASSA-PSS, with the parameters if it has
    /// any.
    Pss(Option<PssRestriction>),
}

/// The padding of a message that is encrypted.
#[derive(Clone, Copy)]
pub enum EncryptionPadding<'a> {
    /// RSAES-PKCS1-v1_5. Decrypting data with invalid padding returns a pseudorandom message, so
    /// that the outcome doesn't disclose whether the padding was valid.
    Pkcs1,
    /// RSAES-OAEP, where `digest` is the digest of the label and of MGF1.
    Oaep { digest: &'a str, label: &'a [u8] },
}

/// An RSA public key.
#[derive(Clone, PartialEq, Eq)]
pub struct RsaPublicKey {
    key: rsa::PublicKey,
    pub kind: RsaKind,
}

impl RsaPublicKey {
    /// The key with the modulus `n` and the public exponent `e`, or `None` if `n` is even or larger
    /// than [`MAX_MODULUS_BITS`], or if `e` is even, less than 3, more than 2^33 - 1 or not less than
    /// `n`.
    pub fn new(n: &[u8], e: &[u8]) -> Option<Self> {
        let limits = 1..=MAX_MODULUS_BITS;
        // The limit is checked before the integers are allocated.
        if strip_zeros(n).len() * 8 > MAX_MODULUS_BITS {
            return None;
        }
        let (n, e) = (integer(n)?, integer(e)?);
        let key = rsa::PublicKey::new_with_size_limits(n, e, limits).ok()?;
        Some(RsaPublicKey {
            key,
            kind: RsaKind::Unrestricted,
        })
    }

    /// The key of the `RSAPublicKey` structure `der`.
    pub fn from_pkcs1(der: &[u8]) -> Option<Self> {
        let key = pkcs1::RsaPublicKeyRef::from_der(der).ok()?;
        Self::new(key.modulus.as_bytes(), key.public_exponent.as_bytes())
    }

    /// The DER encoding of the key's `RSAPublicKey` structure.
    pub fn to_pkcs1(&self) -> Vec<u8> {
        let (n, e) = (self.modulus(), self.exponent());
        let key = pkcs1::RsaPublicKeyRef {
            modulus: UintRef::new(&n).expect("the size of the modulus is limited"),
            public_exponent: UintRef::new(&e).expect("the size of the exponent is limited"),
        };
        key.to_der().expect("the size of the key is limited")
    }

    /// The bytes of the modulus.
    pub fn modulus(&self) -> Box<[u8]> {
        self.key.n_bytes()
    }

    /// The bytes of the public exponent.
    pub fn exponent(&self) -> Box<[u8]> {
        self.key.e_bytes()
    }

    /// The size of the modulus in bits.
    pub fn modulus_bits(&self) -> u32 {
        self.key.n().bit_width()
    }

    /// The size of the modulus in bytes, which is the size of signatures and ciphertexts.
    pub fn size(&self) -> usize {
        self.key.size()
    }

    /// The maximum length in bytes of the salt of a RSASSA-PSS signature of a digest with
    /// `digest_size` bytes, or `None` if the key is too small for the digest.
    pub fn max_salt_length(&self, digest_size: usize) -> Option<usize> {
        let encoded_size = (self.modulus_bits() as usize - 1).div_ceil(8);
        encoded_size.checked_sub(digest_size + 2)
    }

    /// Whether `signature` is the RSASSA-PKCS1-v1_5 signature of `hash`, which was computed with the
    /// digest `digest`.
    pub fn verify_pkcs1(&self, digest: &str, hash: &[u8], signature: &[u8]) -> bool {
        self.key
            .verify(pkcs1_scheme(digest), hash, signature)
            .is_ok()
    }

    /// Whether `signature` is an RSASSA-PSS signature of `hash`, which was computed with the digest
    /// `digest`. The salt can have any length if `salt_length` is `None`.
    pub fn verify_pss(
        &self,
        digest: &str,
        salt_length: Option<usize>,
        hash: &[u8],
        signature: &[u8],
    ) -> bool {
        if signature.len() != self.size() {
            return false;
        }
        with_digest!(digest, |D| {
            let mut scheme = Pss::<D>::new();
            scheme.salt_len = salt_length;
            self.key.verify(scheme, hash, signature).is_ok()
        })
    }

    /// Encrypt `message`, or return `None` if it is too long for the key and the padding.
    pub fn encrypt(&self, padding: EncryptionPadding<'_>, message: &[u8]) -> Option<Vec<u8>> {
        let rng = &mut PlatformRng;
        match padding {
            EncryptionPadding::Pkcs1 => self.key.encrypt(rng, Pkcs1v15Encrypt, message),
            EncryptionPadding::Oaep { digest, label } => with_digest!(digest, |D| {
                self.key
                    .encrypt(rng, Oaep::<D>::new_with_label(label), message)
            }),
        }
        .ok()
    }

    /// The public operation on `input` without padding, or `None` if `input` isn't less than the
    /// modulus. The result has [`Self::size`] bytes.
    pub fn apply(&self, input: &[u8]) -> Option<Vec<u8>> {
        let input = self.representative(input)?;
        let output = rsa_encrypt(&self.key, &input).ok()?;
        Some(padded(&output, self.size()))
    }

    /// The integer with the big-endian bytes `input`, or `None` if it isn't less than the modulus.
    fn representative(&self, input: &[u8]) -> Option<BoxedUint> {
        let input = strip_zeros(input);
        let input = BoxedUint::from_be_slice(input, self.key.n_bits_precision()).ok()?;
        (input < *self.key.n().as_ref()).then_some(input)
    }
}

/// The RSASSA-PKCS1-v1_5 scheme for the digest `digest`.
fn pkcs1_scheme(digest: &str) -> Pkcs1v15Sign {
    with_digest!(digest, |D| Pkcs1v15Sign::new::<D>())
}

/// The big-endian integers of an RSA private key.
#[derive(Clone, Copy)]
pub struct RsaComponents<'a> {
    pub n: &'a [u8],
    pub e: &'a [u8],
    pub d: &'a [u8],
    pub p: &'a [u8],
    pub q: &'a [u8],
    pub dp: &'a [u8],
    pub dq: &'a [u8],
    pub qi: &'a [u8],
}

/// An RSA private key with two primes, and its public key.
#[derive(Clone)]
pub struct RsaPrivateKey {
    key: rsa::PrivateKey,
    public: RsaPublicKey,
}

impl PartialEq for RsaPrivateKey {
    fn eq(&self, other: &Self) -> bool {
        self.public == other.public
    }
}

impl RsaPrivateKey {
    /// The key with `components`, or `None` if the public key isn't valid, as [`RsaPublicKey::new`]
    /// describes it, or if the integers don't belong to one key.
    pub fn new(components: &RsaComponents<'_>) -> Option<Self> {
        let RsaComponents { n, e, d, p, q, .. } = *components;
        // This also limits the size of the modulus.
        RsaPublicKey::new(n, e)?;
        let limit = strip_zeros(n).len();
        if [d, p, q].iter().any(|part| strip_zeros(part).len() > limit) {
            return None;
        }
        let primes = vec![integer(p)?, integer(q)?];
        let key =
            rsa::PrivateKey::from_components(integer(n)?, integer(e)?, integer(d)?, primes).ok()?;
        let key = Self::from_key(key);
        let [dp, dq, qi] = key.crt_values();
        let given = [components.dp, components.dq, components.qi];
        let same = [dp, dq, qi]
            .iter()
            .zip(given)
            .all(|(computed, given)| strip_zeros(computed) == strip_zeros(given));
        same.then_some(key)
    }

    fn from_key(key: rsa::PrivateKey) -> Self {
        let public = RsaPublicKey {
            key: key.to_public_key(),
            kind: RsaKind::Unrestricted,
        };
        RsaPrivateKey { key, public }
    }

    /// The key of the `RSAPrivateKey` structure `der`, or `None` if it is invalid or has more than two
    /// primes.
    pub fn from_pkcs1(der: &[u8]) -> Option<Self> {
        let key = pkcs1::RsaPrivateKeyRef::from_der(der).ok()?;
        if key.version() != pkcs1::Version::TwoPrime {
            return None;
        }
        Self::new(&RsaComponents {
            n: key.modulus.as_bytes(),
            e: key.public_exponent.as_bytes(),
            d: key.private_exponent.as_bytes(),
            p: key.prime1.as_bytes(),
            q: key.prime2.as_bytes(),
            dp: key.exponent1.as_bytes(),
            dq: key.exponent2.as_bytes(),
            qi: key.coefficient.as_bytes(),
        })
    }

    /// The DER encoding of the key's `RSAPrivateKey` structure.
    pub fn to_pkcs1(&self) -> Vec<u8> {
        let [d, p, q, dp, dq, qi] = self.private_parts();
        let (n, e) = (self.public.modulus(), self.public.exponent());
        let uint = |bytes| UintRef::new(bytes).expect("the size of the integers is limited");
        let key = pkcs1::RsaPrivateKeyRef {
            modulus: uint(&n),
            public_exponent: uint(&e),
            private_exponent: uint(&d),
            prime1: uint(&p),
            prime2: uint(&q),
            exponent1: uint(&dp),
            exponent2: uint(&dq),
            coefficient: uint(&qi),
            other_prime_infos: None,
        };
        key.to_der().expect("the size of the key is limited")
    }

    /// Generate a key with a modulus of `modulus_bits` bits and the public exponent `exponent`.
    /// Returns `None` if the size of the modulus isn't between [`MIN_GENERATED_MODULUS_BITS`] and
    /// [`MAX_MODULUS_BITS`], or if the exponent is even or less than 3.
    pub fn generate(modulus_bits: usize, exponent: u32) -> Option<Self> {
        let sizes = MIN_GENERATED_MODULUS_BITS..=MAX_MODULUS_BITS;
        if !sizes.contains(&modulus_bits) || exponent < 3 || exponent.is_multiple_of(2) {
            return None;
        }
        let exponent = BoxedUint::from(u64::from(exponent));
        rsa::PrivateKey::new_with_exp_unchecked(&mut PlatformRng, modulus_bits, exponent)
            .ok()
            .map(Self::from_key)
    }

    pub fn public_key(&self) -> &RsaPublicKey {
        &self.public
    }

    /// Set the algorithm identifier of the key and its public key.
    pub fn set_kind(&mut self, kind: RsaKind) {
        self.public.kind = kind;
    }

    /// The bytes of `d`, `p`, `q`, `dp`, `dq` and `qi`, without zeros at the start.
    pub fn private_parts(&self) -> [Box<[u8]>; 6] {
        let trimmed = |integer: &BoxedUint| integer.to_be_bytes_trimmed_vartime();
        let primes = self.key.primes();
        let [dp, dq, qi] = self.crt_values();
        let d = trimmed(self.key.d());
        [d, trimmed(&primes[0]), trimmed(&primes[1]), dp, dq, qi]
    }

    /// The bytes of `dp`, `dq` and `qi`, without zeros at the start.
    fn crt_values(&self) -> [Box<[u8]>; 3] {
        let trimmed = |integer: Option<&BoxedUint>| {
            let integer = integer.expect("the values are computed when a key is created");
            integer.to_be_bytes_trimmed_vartime()
        };
        let coefficient = self.key.crt_coefficient();
        [
            trimmed(self.key.dp()),
            trimmed(self.key.dq()),
            trimmed(coefficient.as_ref()),
        ]
    }

    /// The RSASSA-PKCS1-v1_5 signature of `hash`, which was computed with the digest `digest`. If
    /// `digest` is `None`, `hash` is signed without an identifier of the digest, and can have any
    /// length that fits. Returns `None` if the key is too small.
    pub fn sign_pkcs1(&self, digest: Option<&str>, hash: &[u8]) -> Option<Vec<u8>> {
        let scheme = digest.map_or_else(Pkcs1v15Sign::new_unprefixed, pkcs1_scheme);
        self.sign(scheme, hash)
    }

    /// An RSASSA-PSS signature of `hash`, which was computed with the digest `digest`, with a salt of
    /// `salt_length` bytes. Returns `None` if the key is too small.
    pub fn sign_pss(&self, digest: &str, salt_length: usize, hash: &[u8]) -> Option<Vec<u8>> {
        self.public
            .max_salt_length(hash.len())
            .filter(|max| salt_length <= *max)?;
        with_digest!(digest, |D| self
            .sign(Pss::<D>::new_with_salt(salt_length), hash))
    }

    fn sign(&self, scheme: impl SignatureScheme, hash: &[u8]) -> Option<Vec<u8>> {
        self.key.sign_with_rng(&mut PlatformRng, scheme, hash).ok()
    }

    /// Decrypt `ciphertext`, or return `None` if it is invalid.
    pub fn decrypt(&self, padding: EncryptionPadding<'_>, ciphertext: &[u8]) -> Option<Vec<u8>> {
        let rng = &mut PlatformRng;
        match padding {
            EncryptionPadding::Pkcs1 => self.key.decrypt_blinded(rng, Pkcs1v15Encrypt, ciphertext),
            EncryptionPadding::Oaep { digest, label } => with_digest!(digest, |D| {
                let scheme = Oaep::<D>::new_with_label(label);
                self.key.decrypt_blinded(rng, scheme, ciphertext)
            }),
        }
        .ok()
    }

    /// The private operation on `input` without padding, or `None` if `input` isn't less than the
    /// modulus. The result has as many bytes as the modulus.
    pub fn apply(&self, input: &[u8]) -> Option<Vec<u8>> {
        let input = self.public.representative(input)?;
        let output = rsa_decrypt_and_check(&self.key, Some(&mut PlatformRng), &input).ok()?;
        Some(padded(&output, self.public.size()))
    }
}
