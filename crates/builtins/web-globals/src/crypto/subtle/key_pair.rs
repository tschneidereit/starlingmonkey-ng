// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The parts of the operations on keys that are the same for every algorithm with public and private
//! keys.

use std::rc::Rc;

use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::Object;

use super::{
    check_jwk_members, data_error, empty_usages, not_supported, throw, ExportedJwk, ExportedKey,
};
use crate::crypto::asymmetric::{PrivateKey, PublicKey};
use crate::crypto::key::{CryptoKey, JsonWebKey, KeyAlgorithm, KeyFormat, KeyMaterial, KeyUsage};
use crate::crypto::rsa::RsaKind;

/// Throw a `SyntaxError` if `usages` contains a usage that isn't in `supported`, the usages of the
/// keys of `algorithm`.
fn check_supported(
    scope: &Scope<'_>,
    algorithm: KeyAlgorithm,
    supported: &[&[KeyUsage]],
    usages: &[KeyUsage],
) -> Result<(), ExnThrown> {
    let is_supported = |usage: &KeyUsage| supported.iter().any(|list| list.contains(usage));
    if usages.iter().all(is_supported) {
        return Ok(());
    }
    let message = format!("Unsupported key usage for {} key", algorithm.name());
    Err(throw(scope, "SyntaxError", &message))
}

/// Throw a `SyntaxError` for a usage that a key of `algorithm` doesn't have. The key is a private key
/// if `private` is true, and a public key otherwise.
pub(super) fn check_usages(
    scope: &Scope<'_>,
    algorithm: KeyAlgorithm,
    private: bool,
    usages: &[KeyUsage],
) -> Result<(), ExnThrown> {
    let (public_usages, private_usages) = algorithm.key_pair_usages();
    let supported = if private {
        private_usages
    } else {
        public_usages
    };
    check_supported(scope, algorithm, &[supported], usages)
}

/// Throw a `SyntaxError` for a usage that neither key of a key pair of `algorithm` has.
pub(super) fn check_pair_usages(
    scope: &Scope<'_>,
    algorithm: KeyAlgorithm,
    usages: &[KeyUsage],
) -> Result<(), ExnThrown> {
    let (public_usages, private_usages) = algorithm.key_pair_usages();
    check_supported(scope, algorithm, &[public_usages, private_usages], usages)
}

/// The key material of `key`, or an `InvalidAccessError` if it isn't a private key.
pub(super) fn private_key(
    scope: &Scope<'_>,
    key: CryptoKey<'_>,
) -> Result<Rc<PrivateKey>, ExnThrown> {
    key.private_key().ok_or_else(|| wrong_type(scope))
}

/// The key material of `key`, or an `InvalidAccessError` if it isn't a public key.
pub(super) fn public_key(
    scope: &Scope<'_>,
    key: CryptoKey<'_>,
) -> Result<Rc<PublicKey>, ExnThrown> {
    key.public_key().ok_or_else(|| wrong_type(scope))
}

/// Throw the `InvalidAccessError` for a key whose type doesn't support the operation.
pub(super) fn wrong_type(scope: &Scope<'_>) -> ExnThrown {
    let message = "The requested operation is not valid for the provided key";
    throw(scope, "InvalidAccessError", message)
}

/// Generate a key pair with `generate`, and return the `CryptoKeyPair` dictionary with its keys.
/// Each key gets those of `usages` that it supports, and the public key is always extractable. If
/// that leaves the private key without usages, a `SyntaxError` is thrown before the key pair is
/// generated. `exponent` is the `publicExponent` of an RSA key.
pub(super) fn generate_pair<'s>(
    scope: &'s Scope<'_>,
    algorithm: KeyAlgorithm,
    extractable: bool,
    usages: &[KeyUsage],
    exponent: Option<Rc<[u8]>>,
    generate: impl FnOnce() -> Result<PrivateKey, ExnThrown>,
) -> Result<Object<'s>, ExnThrown> {
    let intersection = |supported: &[KeyUsage]| -> Vec<KeyUsage> {
        let usages = usages.iter().copied();
        usages.filter(|usage| supported.contains(usage)).collect()
    };
    let (public_usages, private_usages) = algorithm.key_pair_usages();
    let private_usages = intersection(private_usages);
    if private_usages.is_empty() {
        return Err(empty_usages(scope, "creating a key"));
    }
    let private = generate()?;
    let public = KeyMaterial::Public(Rc::new(private.public_key()));
    let public_key = CryptoKey::create(
        scope,
        algorithm,
        public,
        true,
        intersection(public_usages),
        exponent.clone(),
    )?;
    let private_key = CryptoKey::create(
        scope,
        algorithm,
        KeyMaterial::Private(Rc::new(private)),
        extractable,
        private_usages,
        exponent,
    )?;
    let pair = Object::new_plain(scope)?;
    pair.set_property(scope, c"publicKey", public_key)?;
    pair.set_property(scope, c"privateKey", private_key)?;
    Ok(pair)
}

/// The key of the `SubjectPublicKeyInfo` structure `der`.
pub(super) fn parse_spki(scope: &Scope<'_>, der: &[u8]) -> Result<KeyMaterial, ExnThrown> {
    let key = PublicKey::from_spki(der).ok_or_else(|| invalid_key_data(scope))?;
    Ok(KeyMaterial::Public(Rc::new(key)))
}

/// The key of the `PrivateKeyInfo` structure `der`.
pub(super) fn parse_pkcs8(scope: &Scope<'_>, der: &[u8]) -> Result<KeyMaterial, ExnThrown> {
    let key = PrivateKey::from_pkcs8(der).ok_or_else(|| invalid_key_data(scope))?;
    Ok(KeyMaterial::Private(Rc::new(key)))
}

/// Throw a `DataError` if the `kty` of `jwk` isn't `kty`, or for the reasons for which
/// [`check_jwk_members`] throws it.
pub(super) fn check_jwk(
    scope: &Scope<'_>,
    jwk: &JsonWebKey,
    kty: &str,
    key_use: &str,
    extractable: bool,
    usages: &[KeyUsage],
) -> Result<(), ExnThrown> {
    if jwk.kty.as_deref() != Some(kty) {
        return Err(data_error(scope, "Invalid JWK \"kty\" Parameter"));
    }
    check_jwk_members(scope, jwk, key_use, extractable, usages)
}

/// Throw the `DataError` for malformed key data.
pub(super) fn invalid_key_data(scope: &Scope<'_>) -> ExnThrown {
    data_error(scope, "Invalid keyData")
}

/// The new `CryptoKey` of `material`, which is imported for `algorithm`. Throws a `DataError` if it
/// is a key of another algorithm or on another curve.
pub(super) fn create_imported<'s>(
    scope: &'s Scope<'_>,
    algorithm: KeyAlgorithm,
    material: KeyMaterial,
    extractable: bool,
    usages: Vec<KeyUsage>,
) -> Result<CryptoKey<'s>, ExnThrown> {
    let public = match &material {
        KeyMaterial::Public(key) => Some((**key).clone()),
        KeyMaterial::Private(key) => Some(key.public_key()),
        KeyMaterial::Secret(_) => None,
    };
    match (algorithm, public) {
        (KeyAlgorithm::Rsa { .. }, Some(PublicKey::Rsa(key)))
            if key.kind == RsaKind::Unrestricted => {}
        (KeyAlgorithm::Ec { curve, .. }, Some(PublicKey::Ec(key))) => {
            if key.curve() != curve {
                return Err(data_error(scope, "Named curve mismatch"));
            }
        }
        (KeyAlgorithm::Ed25519, Some(PublicKey::Ed25519(_)))
        | (KeyAlgorithm::X25519, Some(PublicKey::X25519(_))) => {}
        _ => return Err(data_error(scope, "Invalid key type")),
    }
    CryptoKey::create(scope, algorithm, material, extractable, usages, None)
}

/// Throw the `NotSupportedError` for importing a key of `algorithm` in `format`.
pub(super) fn unsupported_import(
    scope: &Scope<'_>,
    algorithm: KeyAlgorithm,
    format: KeyFormat,
) -> ExnThrown {
    let name = algorithm.name();
    not_supported(
        scope,
        &format!("Unable to import {name} using {format} format"),
    )
}

/// The `alg` of an exported key of `algorithm`. The keys on NIST's elliptic curves and of X25519
/// don't have one.
fn jwk_alg(algorithm: KeyAlgorithm) -> Option<String> {
    match algorithm {
        KeyAlgorithm::Rsa { scheme, hash } => Some(scheme.jwk_alg(hash)),
        KeyAlgorithm::Ed25519 => Some(algorithm.name().into()),
        _ => None,
    }
}

/// Export the public or private key `key`.
///
/// The steps quoted here are the ones of ECDSA. The steps of the other algorithms differ in the
/// structures and the members that the keys are encoded as, and RSA keys can't be exported as `raw`.
///
/// <https://w3c.github.io/webcrypto/#ecdsa-operations-export-key>
pub(super) fn export_key(
    scope: &Scope<'_>,
    algorithm: KeyAlgorithm,
    format: KeyFormat,
    key: CryptoKey<'_>,
) -> Result<ExportedKey, ExnThrown> {
    // Step 1: Let key be the CryptoKey to be exported.
    // Step 2: If the underlying cryptographic key material represented by the [[handle]] internal
    // slot of key cannot be accessed, then throw an OperationError.
    // (The key material is always accessible.)
    let result = match format {
        // Step 3: If format is "spki":
        // Step 3.1: If the [[type]] internal slot of key is not "public", then throw an
        // InvalidAccessError.
        // Step 3.2: Let data be an instance of the SubjectPublicKeyInfo ASN.1 structure defined in
        // [RFC5280] with the following properties:
        //   - Set the algorithm field to an AlgorithmIdentifier ASN.1 type with the following
        // properties: Set the algorithm field to the OID id-ecPublicKey defined in [RFC5480]. Set
        // the parameters field to an instance of the ECParameters ASN.1 type defined in [RFC5480]
        // as follows: If the namedCurve attribute of the [[algorithm]] internal slot of key is
        // "P-256", "P-384" or "P-521": Let keyData be the byte sequence that represents the
        // Elliptic Curve public key represented by the [[handle]] internal slot of key according to
        // the encoding rules specified in Section 2.2 of [RFC5480] and using the uncompressed form.
        // and keyData. If the namedCurve attribute of the [[algorithm]] internal slot of key is
        // "P-256": Set parameters to the namedCurve choice with value equal to the object
        // identifier secp256r1 defined in [RFC5480] If the namedCurve attribute of the
        // [[algorithm]] internal slot of key is "P-384": Set parameters to the namedCurve choice
        // with value equal to the object identifier secp384r1 defined in [RFC5480] If the
        // namedCurve attribute of the [[algorithm]] internal slot of key is "P-521": Set parameters
        // to the namedCurve choice with value equal to the object identifier secp521r1 defined in
        // [RFC5480] Otherwise: Perform any key export steps defined by other applicable
        // specifications, passing format and the namedCurve attribute of the [[algorithm]] internal
        // slot of key and obtaining namedCurveOid and keyData. Set parameters to the namedCurve
        // choice with value equal to the object identifier namedCurveOid.
        //   - Set the subjectPublicKey field to keyData.
        // Step 3.3: Let result be the result of DER-encoding data.
        KeyFormat::Spki => ExportedKey::Bytes(public_key(scope, key)?.to_spki()),
        // Step 3: If format is "pkcs8":
        // Step 3.1: If the [[type]] internal slot of key is not "private", then throw an
        // InvalidAccessError.
        // Step 3.2: Let data be an instance of the PrivateKeyInfo ASN.1 structure defined in
        // [RFC5208] with the following properties:
        //   - Set the version field to 0.
        //   - Set the privateKeyAlgorithm field to a PrivateKeyAlgorithmIdentifier ASN.1 type with
        // the following properties: Set the algorithm field to the OID id-ecPublicKey defined in
        // [RFC5480]. Set the parameters field to an instance of the ECParameters ASN.1 type defined
        // in [RFC5480] as follows: If the namedCurve attribute of the [[algorithm]] internal slot
        // of key is "P-256", "P-384" or "P-521": Let keyData be the result of DER-encoding an
        // instance of the ECPrivateKey structure defined in Section 3 of [RFC5915] for the Elliptic
        // Curve private key represented by the [[handle]] internal slot of key and that conforms to
        // the following: The parameters field is present, and is equivalent to the parameters field
        // of the privateKeyAlgorithm field of this PrivateKeyInfo ASN.1 structure. The publicKey
        // field is present and represents the Elliptic Curve public key associated with the
        // Elliptic Curve private key represented by the [[handle]] internal slot of key. If the
        // namedCurve attribute of the [[algorithm]] internal slot of key is "P-256": Set parameters
        // to the namedCurve choice with value equal to the object identifier secp256r1 defined in
        // [RFC5480] If the namedCurve attribute of the [[algorithm]] internal slot of key is
        // "P-384": Set parameters to the namedCurve choice with value equal to the object
        // identifier secp384r1 defined in [RFC5480] If the namedCurve attribute of the
        // [[algorithm]] internal slot of key is "P-521": Set parameters to the namedCurve choice
        // with value equal to the object identifier secp521r1 defined in [RFC5480] Otherwise:
        // Perform any key export steps defined by other applicable specifications, passing format
        // and the namedCurve attribute of the [[algorithm]] internal slot of key and obtaining
        // namedCurveOid and keyData. Set parameters to the namedCurve choice with value equal to
        // the object identifier namedCurveOid.
        //   - Set the privateKey field to keyData.
        // Step 3.3: Let result be the result of DER-encoding data.
        // The `ECPrivateKey` structure doesn't repeat the parameters of the algorithm identifier.
        KeyFormat::Pkcs8 => ExportedKey::Bytes(private_key(scope, key)?.to_pkcs8()),
        // Step 3: If format is "jwk":
        // Step 3.1: Let jwk be a new JsonWebKey dictionary.
        // Step 3.2: Set the kty attribute of jwk to "EC".
        // Step 3.3: If the namedCurve attribute of the [[algorithm]] internal slot of key is
        // "P-256", "P-384" or "P-521":
        // Step 3.3.1: If the namedCurve attribute of the [[algorithm]] internal slot of key is
        // "P-256": Set the crv attribute of jwk to "P-256"
        // Step 3.3.1: If the namedCurve attribute of the [[algorithm]] internal slot of key is
        // "P-384": Set the crv attribute of jwk to "P-384"
        // Step 3.3.1: If the namedCurve attribute of the [[algorithm]] internal slot of key is
        // "P-521": Set the crv attribute of jwk to "P-521"
        // Step 3.3.2: Set the x attribute of jwk according to the definition in Section 6.2.1.2 of
        // JSON Web Algorithms [JWA].
        // Step 3.3.3: Set the y attribute of jwk according to the definition in Section 6.2.1.3 of
        // JSON Web Algorithms [JWA].
        // Step 3.3.4: If the [[type]] internal slot of key is "private" Set the d attribute of jwk
        // according to the definition in Section 6.2.2.1 of JSON Web Algorithms [JWA].
        // Step 3.3: Otherwise:
        // Step 3.3.1: Perform any key export steps defined by other applicable specifications,
        // passing format and the namedCurve attribute of the [[algorithm]] internal slot of key and
        // obtaining namedCurve and a new value of jwk.
        // Step 3.3.2: Set the crv attribute of jwk to namedCurve.
        // Step 3.4: Set the key_ops attribute of jwk to the usages attribute of key.
        // Step 3.5: Set the ext attribute of jwk to the [[extractable]] internal slot of key.
        // Step 3.6: Let result be jwk.
        KeyFormat::Jwk => {
            let mut members = Vec::new();
            members.extend(jwk_alg(algorithm).map(|alg| (c"alg", alg)));
            members.extend(match (key.public_key(), key.private_key()) {
                (Some(key), _) => key.jwk_members(),
                (_, Some(key)) => key.jwk_members(),
                (None, None) => return Err(wrong_type(scope)),
            });
            ExportedKey::Jwk(ExportedJwk::new(key, members))
        }
        // Step 3: If format is "raw":
        // Step 3.1: If the [[type]] internal slot of key is not "public", then throw an
        // InvalidAccessError.
        // Step 3.2: If the namedCurve attribute of the [[algorithm]] internal slot of key is
        // "P-256", "P-384" or "P-521": Let data be a byte sequence representing the Elliptic Curve
        // point Q represented by the [[handle]] internal slot of key according to [SEC1] 2.3.3
        // using the uncompressed format.
        // Step 3.2: Otherwise: Perform any key export steps defined by other applicable
        // specifications, passing format and the namedCurve attribute of the [[algorithm]] internal
        // slot of key and obtaining namedCurve and data.
        // Step 3.3: Let result be data.
        KeyFormat::Raw => match &*public_key(scope, key)? {
            PublicKey::Ec(key) => ExportedKey::Bytes(key.point(false)),
            PublicKey::Ed25519(key) | PublicKey::X25519(key) => ExportedKey::Bytes(key.to_vec()),
            // Step 3: Otherwise: throw a NotSupportedError.
            PublicKey::Rsa(_) | PublicKey::Dh(_) => {
                let name = algorithm.name();
                let message = format!("Unable to export {name} public key using {format} format");
                return Err(not_supported(scope, &message));
            }
        },
    };
    // Step 4: Return result.
    Ok(result)
}
