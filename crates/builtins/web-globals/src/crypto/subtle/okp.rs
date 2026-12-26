// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The operations of Ed25519 and X25519, whose keys have the `kty` `OKP` in JSON Web Keys, and the
//! derivation of bits with X25519 and ECDH. <https://w3c.github.io/webcrypto/#ed25519>,
//! <https://w3c.github.io/webcrypto/#x25519> and <https://w3c.github.io/webcrypto/#ecdh>.
//!
//! The operations on keys are the same for Ed25519 and X25519, except for the algorithm's name, the
//! usages, and the `alg` and `use` of JSON Web Keys. The steps quoted here are the ones of Ed25519.

use std::rc::Rc;

use core_runtime::webidl_dictionary;
use js::conversion::{FromJSVal, ToJSVal};
use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::Object;

use super::key_pair::{
    check_jwk, check_pair_usages, check_usages, create_imported, generate_pair, invalid_key_data,
    parse_pkcs8, parse_spki, private_key, public_key, unsupported_import, wrong_type,
};
use super::{
    check_jwk_alg, data_error, jwk_member, operation_error, throw, DeriveParams, ImportData,
};
use crate::crypto::asymmetric::{
    ed25519_sign, ed25519_verify, x25519_shared_secret, PrivateKey, PublicKey, CURVE25519_KEY_SIZE,
};
use crate::crypto::key::{CryptoKey, JsonWebKey, KeyAlgorithm, KeyFormat, KeyMaterial, KeyUsage};

/// <https://w3c.github.io/webcrypto/#dfn-EcdhKeyDeriveParams>
#[webidl_dictionary]
struct EcdhKeyDeriveParams<'s> {
    public: CryptoKey<'s>,
}

/// Convert `algorithm`, whose name is `name`, to the parameters of ECDH or X25519.
pub(super) fn normalize_agreement(
    scope: &Scope<'_>,
    name: &'static str,
    algorithm: Object<'_>,
) -> Result<DeriveParams, ExnThrown> {
    let value = algorithm.to_jsval_throwing(scope)?;
    let params = EcdhKeyDeriveParams::from_jsval_throwing(scope, value, ())?;
    let public_algorithm = params.public.data().key_algorithm;
    Ok(DeriveParams::Agreement {
        name,
        public_algorithm,
        public: params.public.public_key(),
    })
}

/// <https://w3c.github.io/webcrypto/#ed25519-operations-sign>
pub(super) fn sign(
    scope: &Scope<'_>,
    key: CryptoKey<'_>,
    message: &[u8],
) -> Result<Vec<u8>, ExnThrown> {
    // Step 1: If the [[type]] internal slot of key is not "private", then throw an
    // InvalidAccessError.
    match &*private_key(scope, key)? {
        // Step 2: Let result be the result of performing the Ed25519 signing process, as specified
        // in [RFC8032], Section 5.1.6, with message as M, using the Ed25519 private key associated
        // with key.
        // Step 3: Return result.
        PrivateKey::Ed25519(key) => Ok(ed25519_sign(key, message)),
        _ => Err(wrong_type(scope)),
    }
}

/// <https://w3c.github.io/webcrypto/#ed25519-operations-verify>
pub(super) fn verify(
    scope: &Scope<'_>,
    key: CryptoKey<'_>,
    message: &[u8],
    signature: &[u8],
) -> Result<bool, ExnThrown> {
    // Step 1: If the [[type]] internal slot of key is not "public", then throw an
    // InvalidAccessError.
    match &*public_key(scope, key)? {
        // Step 2: If the key data of key represents an invalid point or a small-order element on
        // the Elliptic Curve of Ed25519, return false.
        // Step 3: If the point R, encoded in the first half of signature, represents an invalid
        // point or a small-order element on the Elliptic Curve of Ed25519, return false.
        // Step 4: Perform the Ed25519 verification steps, as specified in [RFC8032], Section 5.1.7,
        // using the cofactorless (unbatched) equation, [S]B = R + [k]A', on the signature, with
        // message as M, using the Ed25519 public key associated with key.
        // Step 5: Let result be a boolean with the value true if the signature is valid and the
        // value false otherwise.
        // Step 6: Return result.
        PublicKey::Ed25519(key) => Ok(ed25519_verify(key, message, signature)),
        _ => Err(wrong_type(scope)),
    }
}

/// Derive bits from the private key `key` and the key `public`, whose algorithm is
/// `public_algorithm`. `public` is `None` if that key isn't a public key.
pub(super) fn derive_bits(
    scope: &Scope<'_>,
    public_algorithm: KeyAlgorithm,
    public: Option<&PublicKey>,
    key: CryptoKey<'_>,
    length: Option<u32>,
) -> Result<Vec<u8>, ExnThrown> {
    let algorithm = key.data().key_algorithm;
    let invalid_public = |message| throw(scope, "InvalidAccessError", message);
    let mut secret = match algorithm {
        // <https://w3c.github.io/webcrypto/#x25519-operations-derive-bits>
        KeyAlgorithm::X25519 => {
            // Step 1: Let publicKey be the public member of normalizedAlgorithm.
            // Step 2: If the [[type]] internal slot of publicKey is not "public", then throw an
            // InvalidAccessError.
            let public =
                public.ok_or_else(|| invalid_public("algorithm.public must be a public key"))?;
            // Step 3: If the name attribute of the [[algorithm]] internal slot of publicKey is not
            // equal to the name member of normalizedAlgorithm, then throw an InvalidAccessError.
            let PublicKey::X25519(public) = public else {
                return Err(invalid_public("Keys must be X25519 keys"));
            };
            // Step 4: If length is not null and is greater than 256, then throw an OperationError.
            check_length(scope, CURVE25519_KEY_SIZE, length)?;
            // Step 5: If the [[type]] internal slot of key is not "private", then throw an
            // InvalidAccessError.
            let key = private_key(scope, key)?;
            // Step 6: If the name attribute of the [[algorithm]] internal slot of publicKey is not
            // equal to the name property of the [[algorithm]] internal slot of key, then throw an
            // InvalidAccessError.
            // Step 7: Let secret be the result of performing the X25519 function specified in
            // [RFC7748] Section 5 with key as the X25519 private key k and the X25519 public key
            // represented by the [[handle]] internal slot of publicKey as the X25519 public key u.
            let PrivateKey::X25519 { private, .. } = &*key else {
                return Err(wrong_type(scope));
            };
            // Step 8: If secret is the all-zero value, then throw a OperationError. This check must
            // be performed in constant-time, as per [RFC7748] Section 6.1.
            x25519_shared_secret(private, public)
                .ok_or_else(|| operation_error(scope, "The shared secret is all zeros"))?
                .to_vec()
        }
        // <https://w3c.github.io/webcrypto/#ecdh-operations-derive-bits>
        _ => {
            // Step 1: Let publicKey be the public member of normalizedAlgorithm.
            // Step 2: If the [[type]] internal slot of publicKey is not "public", then throw an
            // InvalidAccessError.
            let public =
                public.ok_or_else(|| invalid_public("algorithm.public must be a public key"))?;
            // Step 3: If the name attribute of the [[algorithm]] internal slot of publicKey is not
            // equal to the name member of normalizedAlgorithm, then throw an InvalidAccessError.
            let PublicKey::Ec(public) = public else {
                return Err(invalid_public("Keys must be ECDH keys"));
            };
            if public_algorithm.name() != algorithm.name() {
                return Err(invalid_public("Keys must be ECDH keys"));
            }
            // Step 4: Let maximumLength be the length in bits of the output of the field element to
            // octet string conversion defined in Section 6.2 of [RFC6090] for the EC domain
            // parameters associated with publicKey.
            // Step 5: If length is not null and is greater than maximumLength, then throw an
            // OperationError.
            // The web platform tests expect the error of step 8 for keys on different curves, so the
            // length is checked after it.
            // Step 6: If the [[type]] internal slot of key is not "private", then throw an
            // InvalidAccessError.
            let key = private_key(scope, key)?;
            // Step 7: If the name attribute of the [[algorithm]] internal slot of publicKey is not
            // equal to the name property of the [[algorithm]] internal slot of key, then throw an
            // InvalidAccessError.
            let PrivateKey::Ec(key) = &*key else {
                return Err(wrong_type(scope));
            };
            // Step 8: If the namedCurve attribute of the [[algorithm]] internal slot of publicKey
            // is not equal to the namedCurve property of the [[algorithm]] internal slot of key,
            // then throw an InvalidAccessError.
            if key.public_key().curve() != public.curve() {
                return Err(invalid_public("Named curve mismatch"));
            }
            check_length(scope, public.curve().size(), length)?;
            // Step 9: If the namedCurve property of the [[algorithm]] internal slot of key is
            // "P-256", "P-384" or "P-521":
            // Step 9.1: Perform the ECDH primitive specified in [RFC6090] Section 4 with key as the
            // EC private key d and the EC public key represented by the [[handle]] internal slot of
            // publicKey as the EC public key.
            // Step 9.2: Let secret be a byte sequence containing the result of applying the field
            // element to octet string conversion defined in Section 6.2 of [RFC6090] to the output
            // of the ECDH primitive.
            // Step 9: If the namedCurve property of the [[algorithm]] internal slot of key is a
            // value specified in an applicable specification that specifies the use of that value
            // with ECDH: Perform the ECDH derivation steps specified in that specification, passing
            // in key and publicKey and resulting in secret.
            // Step 9: Otherwise: throw a NotSupportedError
            key.diffie_hellman(public)
                .ok_or_else(|| operation_error(scope, "Deriving bits failed"))?
            // Step 10: If performing the operation results in an error, then throw a
            // OperationError.
            // (The operation can't fail for keys on the same curve.)
        }
    };
    // Step 11: If length is null: Return secret.
    // Step 11: Otherwise:
    // Step 11: If the length in bits of secret is less than length: throw an OperationError.
    // Step 11: Otherwise: Return a byte sequence containing the first length bits of secret.
    // The unused bits of the last byte are 0.
    if let Some(length) = length {
        secret.truncate(length.div_ceil(8) as usize);
        if let Some(last) = secret.last_mut().filter(|_| !length.is_multiple_of(8)) {
            *last &= 0xffu8 << (8 - length % 8);
        }
    }
    Ok(secret)
}

/// Throw an `OperationError` if `length`, a number of bits, is more than `size` bytes.
fn check_length(scope: &Scope<'_>, size: usize, length: Option<u32>) -> Result<(), ExnThrown> {
    if length.is_some_and(|length| length as usize > size * 8) {
        return Err(operation_error(scope, "derived bit length is too small"));
    }
    Ok(())
}

/// <https://w3c.github.io/webcrypto/#ed25519-operations-generate-key>
pub(super) fn generate_key<'s>(
    scope: &'s Scope<'_>,
    algorithm: KeyAlgorithm,
    extractable: bool,
    usages: Vec<KeyUsage>,
) -> Result<Object<'s>, ExnThrown> {
    // Step 1: If usages contains an entry which is not one of "sign" or "verify", then throw a
    // SyntaxError.
    check_pair_usages(scope, algorithm, &usages)?;
    // Step 2: Generate an Ed25519 key pair, as defined in [RFC8032], section 5.1.5.
    // Step 3: Let algorithm be a new KeyAlgorithm object.
    // Step 4: Set the name attribute of algorithm to "Ed25519".
    // Step 5: Let publicKey be a new CryptoKey representing the public key of the generated key
    // pair.
    // Step 6: Set the [[type]] internal slot of publicKey to "public"
    // Step 7: Set the [[algorithm]] internal slot of publicKey to algorithm.
    // Step 8: Set the [[extractable]] internal slot of publicKey to true.
    // Step 9: Set the [[usages]] internal slot of publicKey to be the usage intersection of usages
    // and [ "verify" ].
    // Step 10: Let privateKey be a new CryptoKey representing the private key of the generated key
    // pair.
    // Step 11: Set the [[type]] internal slot of privateKey to "private"
    // Step 12: Set the [[algorithm]] internal slot of privateKey to algorithm.
    // Step 13: Set the [[extractable]] internal slot of privateKey to extractable.
    // Step 14: Set the [[usages]] internal slot of privateKey to be the usage intersection of
    // usages and [ "sign" ].
    // Step 15: Let result be a new CryptoKeyPair dictionary.
    // Step 16: Set the publicKey attribute of result to be publicKey.
    // Step 17: Set the privateKey attribute of result to be privateKey.
    // Step 18: Return result.
    generate_pair(scope, algorithm, extractable, &usages, None, || {
        Ok(match algorithm {
            KeyAlgorithm::X25519 => PrivateKey::generate_x25519(),
            _ => PrivateKey::generate_ed25519(),
        })
    })
}

/// The key of `jwk` for `algorithm`, which is a private key if it has a `d`.
fn parse_jwk(
    scope: &Scope<'_>,
    algorithm: KeyAlgorithm,
    jwk: &JsonWebKey,
) -> Result<KeyMaterial, ExnThrown> {
    let member = |value: &Option<String>, name| {
        let bytes = jwk_member(scope, value.as_deref(), name)?;
        <[u8; CURVE25519_KEY_SIZE]>::try_from(bytes).map_err(|_| invalid_key_data(scope))
    };
    let public = new_public_key(algorithm, member(&jwk.x, "x")?);
    if jwk.d.is_none() {
        return Ok(KeyMaterial::Public(Rc::new(public)));
    }
    let d = member(&jwk.d, "d")?;
    let private = match algorithm {
        KeyAlgorithm::X25519 => PrivateKey::x25519(d),
        _ => PrivateKey::ed25519(&d),
    };
    // A public key that belongs to another private key is an error.
    if private.public_key() != public {
        return Err(invalid_key_data(scope));
    }
    Ok(KeyMaterial::Private(Rc::new(private)))
}

/// The public key for `algorithm` with the bytes `key`.
fn new_public_key(algorithm: KeyAlgorithm, key: [u8; CURVE25519_KEY_SIZE]) -> PublicKey {
    match algorithm {
        KeyAlgorithm::X25519 => PublicKey::X25519(key),
        _ => PublicKey::Ed25519(key),
    }
}

/// <https://w3c.github.io/webcrypto/#ed25519-operations-import-key>
pub(super) fn import_key<'s>(
    scope: &'s Scope<'_>,
    algorithm: KeyAlgorithm,
    format: KeyFormat,
    key_data: ImportData,
    extractable: bool,
    usages: Vec<KeyUsage>,
) -> Result<CryptoKey<'s>, ExnThrown> {
    // Step 1: Let keyData be the key data to be imported.
    let material = match (format, key_data) {
        // Step 2: If format is "spki":
        // Step 2.1: If usages contains an entry which is not "verify" then throw a SyntaxError.
        (KeyFormat::Spki, ImportData::Bytes(bytes)) => {
            check_usages(scope, algorithm, false, &usages)?;
            // Step 2.2: Let spki be the result of running the parse a subjectPublicKeyInfo
            // algorithm over keyData.
            // Step 2.3: If an error occurred while parsing, then throw a DataError.
            // Step 2.4: If the algorithm object identifier field of the algorithm
            // AlgorithmIdentifier field of spki is not equal to the id-Ed25519 object identifier
            // defined in [RFC8410], then throw a DataError.
            // Step 2.5: If the parameters field of the algorithm AlgorithmIdentifier field of spki
            // is present, then throw a DataError.
            // Step 2.6: Let publicKey be the Ed25519 public key identified by the subjectPublicKey
            // field of spki.
            // Step 2.7: Let key be a new CryptoKey that represents publicKey.
            // Step 2.8: Set the [[type]] internal slot of key to "public"
            // Step 2.9: Let algorithm be a new KeyAlgorithm.
            // Step 2.10: Set the name attribute of algorithm to "Ed25519".
            // Step 2.11: Set the [[algorithm]] internal slot of key to algorithm.
            // The object identifier is checked in `create_imported`.
            parse_spki(scope, &bytes)?
        }
        // Step 2: If format is "pkcs8":
        // Step 2.1: If usages contains an entry which is not "sign" then throw a SyntaxError.
        (KeyFormat::Pkcs8, ImportData::Bytes(bytes)) => {
            check_usages(scope, algorithm, true, &usages)?;
            // Step 2.2: Let privateKeyInfo be the result of running the parse a privateKeyInfo
            // algorithm over keyData.
            // Step 2.3: If an error occurs while parsing, then throw a DataError.
            // Step 2.4: If the algorithm object identifier field of the privateKeyAlgorithm
            // PrivateKeyAlgorithm field of privateKeyInfo is not equal to the id-Ed25519 object
            // identifier defined in [RFC8410], then throw a DataError.
            // Step 2.5: If the parameters field of the privateKeyAlgorithm
            // PrivateKeyAlgorithmIdentifier field of privateKeyInfo is present, then throw a
            // DataError.
            // Step 2.6: Let curvePrivateKey be the result of performing the parse an ASN.1
            // structure algorithm, with data as the privateKey field of privateKeyInfo, structure
            // as the ASN.1 CurvePrivateKey structure specified in Section 7 of [RFC8410], and
            // exactData set to true.
            // Step 2.7: If an error occurred while parsing, then throw a DataError.
            // Step 2.8: Let key be a new CryptoKey that represents the Ed25519 private key
            // identified by curvePrivateKey.
            // Step 2.9: Set the [[type]] internal slot of key to "private"
            // Step 2.10: Let algorithm be a new KeyAlgorithm.
            // Step 2.11: Set the name attribute of algorithm to "Ed25519".
            // Step 2.12: Set the [[algorithm]] internal slot of key to algorithm.
            parse_pkcs8(scope, &bytes)?
        }
        // Step 2: If format is "jwk":
        // Step 2.1: If keyData is a JsonWebKey dictionary: Let jwk equal keyData.
        // Step 2.1: Otherwise: Throw a DataError.
        (KeyFormat::Jwk, ImportData::Jwk(jwk)) => {
            // Step 2.2: If the d field is present and usages contains a value which is not "sign",
            // or, if the d field is not present and usages contains a value which is not "verify"
            // then throw a SyntaxError.
            check_usages(scope, algorithm, jwk.d.is_some(), &usages)?;
            // Step 2.3: If the kty field of jwk is not "OKP", then throw a DataError.
            let key_use = match algorithm {
                KeyAlgorithm::X25519 => "enc",
                _ => "sig",
            };
            check_jwk(scope, &jwk, "OKP", key_use, extractable, &usages)?;
            // Step 2.4: If the crv field of jwk is not "Ed25519", then throw a DataError.
            let crv = jwk.crv.as_deref();
            if crv.ok_or_else(|| invalid_key_data(scope))? != algorithm.name() {
                let message = "JWK \"crv\" Parameter and algorithm name mismatch";
                return Err(data_error(scope, message));
            }
            // Step 2.5: If the alg field of jwk is present and is not "Ed25519" or "EdDSA", then
            // throw a DataError.
            // The steps of X25519 ignore the `alg`.
            if matches!(algorithm, KeyAlgorithm::Ed25519) && jwk.alg.as_deref() != Some("EdDSA") {
                check_jwk_alg(scope, &jwk, algorithm.name())?;
            }
            // Step 2.6: If usages is non-empty and the use field of jwk is present and is not
            // "sig", then throw a DataError.
            // Step 2.7: If the key_ops field of jwk is present, and is invalid according to the
            // requirements of JSON Web Key [JWK], or it does not contain all of the specified
            // usages values, then throw a DataError.
            // Step 2.8: If the ext field of jwk is present and has the value false and extractable
            // is true, then throw a DataError.
            // `check_jwk` checks these members too.
            // Step 2.9: If the d field is present:
            // Step 2.9.1: If jwk does not meet the requirements of the JWK private key format
            // described in Section 2 of [RFC8037], then throw a DataError.
            // Step 2.9.2: Let key be a new CryptoKey object that represents the Ed25519 private key
            // identified by interpreting jwk according to Section 2 of [RFC8037].
            // Step 2.9.3: Set the [[type]] internal slot of key to "private".
            // Step 2.9: Otherwise:
            // Step 2.9.1: If jwk does not meet the requirements of the JWK public key format
            // described in Section 2 of [RFC8037], then throw a DataError.
            // Step 2.9.2: Let key be a new CryptoKey object that represents the Ed25519 public key
            // identified by interpreting jwk according to Section 2 of [RFC8037].
            // Step 2.9.3: Set the [[type]] internal slot of key to "public".
            // Step 2.10: Let algorithm be a new instance of a KeyAlgorithm object.
            // Step 2.11: Set the name attribute of algorithm to "Ed25519".
            // Step 2.12: Set the [[algorithm]] internal slot of key to algorithm.
            parse_jwk(scope, algorithm, &jwk)?
        }
        // Step 2: If format is "raw":
        // Step 2.1: If usages contains an entry which is not "verify" then throw a SyntaxError.
        (KeyFormat::Raw, ImportData::Bytes(bytes)) => {
            check_usages(scope, algorithm, false, &usages)?;
            // Step 2.2: If the length in bits of keyData is not 256 then throw a DataError.
            let key = bytes.try_into().map_err(|_| invalid_key_data(scope))?;
            // Step 2.3: Let algorithm be a new KeyAlgorithm object.
            // Step 2.4: Set the name attribute of algorithm to "Ed25519".
            // Step 2.5: Let key be a new CryptoKey representing the key data provided in keyData.
            // Step 2.6: Set the [[type]] internal slot of key to "public"
            // Step 2.7: Set the [[algorithm]] internal slot of key to algorithm.
            KeyMaterial::Public(Rc::new(new_public_key(algorithm, key)))
        }
        // Step 2: Otherwise: throw a NotSupportedError.
        _ => return Err(unsupported_import(scope, algorithm, format)),
    };
    // Step 3: Return key.
    create_imported(scope, algorithm, material, extractable, usages)
}
