// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The digests of `crypto.subtle` by name, SHA-1, SHA-256, SHA-384 and SHA-512, and HMACs and key
//! derivations that use them.

use digest::const_oid::{AssociatedOid, ObjectIdentifier};
pub use digest::DynDigest;
use digest::Mac;

/// The types of the digests.
pub mod algorithms {
    pub use sha1::Sha1;
    pub use sha2::{Sha256, Sha384, Sha512};
}

/// The canonical name of the digest `name`, or `None` for a digest that isn't supported. Names
/// are case-insensitive, and may have a hyphen after `SHA`.
pub fn digest_name(name: &str) -> Option<&'static str> {
    Some(match &*name.to_ascii_lowercase() {
        "sha1" | "sha-1" => "sha1",
        "sha256" | "sha-256" => "sha256",
        "sha384" | "sha-384" => "sha384",
        "sha512" | "sha-512" => "sha512",
        _ => return None,
    })
}

/// Evaluate `$body` with the type `$D` bound to the digest of the canonical digest name `$name`,
/// as [`digest_name`](crate::crypto::digest::digest_name) returns it.
#[macro_export]
macro_rules! with_digest {
    ($name:expr, |$D:ident| $body:expr) => {
        match $name {
            "sha1" => {
                type $D = $crate::crypto::digest::algorithms::Sha1;
                $body
            }
            "sha256" => {
                type $D = $crate::crypto::digest::algorithms::Sha256;
                $body
            }
            "sha384" => {
                type $D = $crate::crypto::digest::algorithms::Sha384;
                $body
            }
            _ => {
                type $D = $crate::crypto::digest::algorithms::Sha512;
                $body
            }
        }
    };
}

/// The names of the digests, as [`digest_name`] returns them.
const DIGESTS: [&str; 4] = ["sha256", "sha384", "sha512", "sha1"];

/// The object identifier of the digest with the canonical name `name`.
pub fn digest_oid(name: &str) -> ObjectIdentifier {
    with_digest!(name, |D| <D as AssociatedOid>::OID)
}

/// The canonical name of the digest with the object identifier `oid`, or `None` for a digest that
/// isn't supported.
pub fn digest_from_oid(oid: ObjectIdentifier) -> Option<&'static str> {
    DIGESTS.into_iter().find(|name| digest_oid(name) == oid)
}

/// A hasher of one of the supported digests, which can be cloned without its type.
pub trait SendDigest: DynDigest + Send {
    /// A copy of the hasher with the data added to it so far.
    fn clone_boxed(&self) -> Box<dyn SendDigest>;
}

impl<D: DynDigest + Clone + Send + 'static> SendDigest for D {
    fn clone_boxed(&self) -> Box<dyn SendDigest> {
        Box::new(self.clone())
    }
}

/// A new hasher for the digest `name`, or `None` for a digest that isn't supported.
pub fn hasher(name: &str) -> Option<Box<dyn SendDigest>> {
    let name = digest_name(name)?;
    Some(with_digest!(name, |D| Box::new(D::default())))
}

/// An HMAC of one of the supported digests, which `update` and `finalize` reach without its type.
pub trait DynMac: Send {
    /// Add `data` to the message.
    fn update(&mut self, data: &[u8]);

    /// The authentication code of the message.
    fn finalize(self: Box<Self>) -> Vec<u8>;
}

impl<M: Mac + Send + 'static> DynMac for M {
    fn update(&mut self, data: &[u8]) {
        Mac::update(self, data);
    }

    fn finalize(self: Box<Self>) -> Vec<u8> {
        Mac::finalize(*self).into_bytes().to_vec()
    }
}

/// A new HMAC of the digest `name` keyed with `key`, or `None` for a digest that isn't supported.
pub fn hmac(name: &str, key: &[u8]) -> Option<Box<dyn DynMac>> {
    let name = digest_name(name)?;
    Some(with_digest!(name, |D| Box::new(
        <hmac::Hmac<D> as hmac::KeyInit>::new_from_slice(key)
            .expect("HMAC takes keys of any length")
    )))
}

/// Fill `output` with the key that PBKDF2, as RFC 8018 defines it, derives from `password` with
/// HMAC of the digest `name` as the pseudorandom function. Returns `None` for a digest that isn't
/// supported.
pub fn pbkdf2(
    name: &str,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    output: &mut [u8],
) -> Option<()> {
    let name = digest_name(name)?;
    with_digest!(name, |D| pbkdf2::pbkdf2_hmac::<D>(
        password, salt, iterations, output
    ));
    Some(())
}

/// Fill `output` with the key that HKDF, as RFC 5869 defines it, derives from `key` with HMAC of
/// the digest `name`. Returns `None` for a digest that isn't supported, and for an `output` of more
/// than 255 times the digest's size.
pub fn hkdf(name: &str, key: &[u8], salt: &[u8], info: &[u8], output: &mut [u8]) -> Option<()> {
    let name = digest_name(name)?;
    with_digest!(name, |D| hkdf::Hkdf::<D>::new(Some(salt), key)
        .expand(info, output)
        .ok())
}

/// Whether `a` and `b` are equal. The time it takes depends only on their lengths.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .fold(0u8, |difference, (x, y)| difference | (x ^ y))
            == 0
}
