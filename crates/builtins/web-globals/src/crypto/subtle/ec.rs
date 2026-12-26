// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The operations of ECDSA and ECDH. <https://w3c.github.io/webcrypto/#ecdsa> and
//! <https://w3c.github.io/webcrypto/#ecdh>.
//!
//! The operations on keys are the same for the two algorithms, except for the algorithm's name, the
//! usages, and the `alg` and `use` of JSON Web Keys. The steps quoted here are the ones of ECDSA. The
//! curves are P-256, P-384 and P-521.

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
    data_error, hash_message, jwk_member, normalize_hash, not_supported, okp, operation_error,
    AlgorithmIdentifier, ImportData, KeyParams, NormalizedAlgorithm, Operation, SignParams,
};
use crate::crypto::asymmetric::{PrivateKey, PublicKey};
use crate::crypto::ec::{Curve, EcPrivateKey, EcPublicKey};
use crate::crypto::key::{
    CryptoKey, EcScheme, Hash, JsonWebKey, KeyAlgorithm, KeyFormat, KeyMaterial, KeyUsage,
};

/// <https://w3c.github.io/webcrypto/#dfn-EcdsaParams>
#[webidl_dictionary]
struct EcdsaParams<'s> {
    hash: AlgorithmIdentifier<'s>,
}

/// <https://w3c.github.io/webcrypto/#dfn-EcKeyGenParams>, and `EcKeyImportParams`, which has the
/// same members.
#[webidl_dictionary]
struct EcKeyParams {
    #[webidl(name = "namedCurve")]
    named_curve: String,
}

/// The curves that the Web Cryptography API defines.
const CURVES: [Curve; 3] = [Curve::P256, Curve::P384, Curve::P521];

/// Convert `algorithm`, whose name is the one of `scheme`, to the dictionary registered for
/// `operation`. Returns `None` if the algorithm isn't registered for the operation.
pub(super) fn normalize(
    scope: &Scope<'_>,
    operation: Operation,
    scheme: EcScheme,
    algorithm: Object<'_>,
) -> Result<Option<NormalizedAlgorithm>, ExnThrown> {
    let value = algorithm.to_jsval_throwing(scope)?;
    let normalized = match (operation, scheme) {
        (Operation::GenerateKey | Operation::ImportKey, _) => {
            let params = EcKeyParams::from_jsval_throwing(scope, value, ())?;
            let curve = CURVES
                .into_iter()
                .find(|curve| curve.name() == params.named_curve);
            NormalizedAlgorithm::Key(KeyParams::Ec { scheme, curve })
        }
        (Operation::Sign | Operation::Verify, EcScheme::Ecdsa) => {
            let params = EcdsaParams::from_jsval_throwing(scope, value, ())?;
            NormalizedAlgorithm::Sign(SignParams::Ecdsa {
                hash: normalize_hash(scope, &params.hash)?,
            })
        }
        (Operation::DeriveBits, EcScheme::Ecdh) => {
            NormalizedAlgorithm::Derive(okp::normalize_agreement(scope, scheme.name(), algorithm)?)
        }
        _ => return Ok(None),
    };
    Ok(Some(normalized))
}

/// Throw the `NotSupportedError` for an unknown `namedCurve`.
pub(super) fn unrecognized_curve(scope: &Scope<'_>) -> ExnThrown {
    not_supported(scope, "Unrecognized namedCurve")
}

/// <https://w3c.github.io/webcrypto/#ecdsa-operations-sign>
pub(super) fn sign(
    scope: &Scope<'_>,
    hash: Hash,
    key: CryptoKey<'_>,
    message: &[u8],
) -> Result<Vec<u8>, ExnThrown> {
    // Step 1: If the [[type]] internal slot of key is not "private", then throw an
    // InvalidAccessError.
    let key = private_key(scope, key)?;
    // Step 2: Let hashAlgorithm be the hash member of normalizedAlgorithm.
    // Step 3: Let M be the result of performing the digest operation specified by hashAlgorithm
    // using message.
    let hash = hash_message(hash, message);
    // Step 4: Let d be the ECDSA private key associated with key.
    // Step 5: Let params be the EC domain parameters associated with key.
    let PrivateKey::Ec(key) = &*key else {
        return Err(wrong_type(scope));
    };
    // Step 6: If the namedCurve attribute of the [[algorithm]] internal slot of key is "P-256",
    // "P-384" or "P-521":
    // Step 6.1: Perform the ECDSA signing process, as specified in [RFC6090], Section 5.4.2, with M
    // as the message, using params as the EC domain parameters, and with d as the private key.
    // Step 6.2: Let r and s be the pair of integers resulting from performing the ECDSA signing
    // process.
    // Step 6.3: Let result be an empty byte sequence.
    // Step 6.4: Let n be the smallest integer such that n * 8 is greater than the logarithm to base
    // 2 of the order of the base point of the elliptic curve identified by params.
    // Step 6.5: Convert r to a byte sequence of length n and append it to result.
    // Step 6.6: Convert s to a byte sequence of length n and append it to result.
    // Step 6: Otherwise, the namedCurve attribute of the [[algorithm]] internal slot of key is a
    // value specified in an applicable specification: Perform the ECDSA signature steps specified
    // in that specification, passing in M, params and d and resulting in result.
    // Step 7: Return result.
    key.sign(&hash)
        .ok_or_else(|| operation_error(scope, "Signing failed"))
}

/// <https://w3c.github.io/webcrypto/#ecdsa-operations-verify>
pub(super) fn verify(
    scope: &Scope<'_>,
    hash: Hash,
    key: CryptoKey<'_>,
    message: &[u8],
    signature: &[u8],
) -> Result<bool, ExnThrown> {
    // Step 1: If the [[type]] internal slot of key is not "public", then throw an
    // InvalidAccessError.
    let key = public_key(scope, key)?;
    // Step 2: Let hashAlgorithm be the hash member of normalizedAlgorithm.
    // Step 3: Let M be the result of performing the digest operation specified by hashAlgorithm
    // using message.
    let hash = hash_message(hash, message);
    // Step 4: Let Q be the ECDSA public key associated with key.
    // Step 5: Let params be the EC domain parameters associated with key.
    let PublicKey::Ec(key) = &*key else {
        return Err(wrong_type(scope));
    };
    // Step 6: If the namedCurve attribute of the [[algorithm]] internal slot of key is "P-256",
    // "P-384" or "P-521":
    // Step 6.1: Let n be the smallest integer such that n * 8 is greater than the logarithm to base
    // 2 of the order of the base point of the elliptic curve identified by params.
    // Step 6.2: If signature does not have a length of n * 2 bytes, then return false.
    // Step 6.3: Let r be the result of converting the first n bytes of signature to an integer.
    // Step 6.4: Let s be the result of converting the last n bytes of signature to an integer.
    // Step 6.5: Perform the ECDSA verifying process, as specified in [RFC6090], Section 5.4.3, with
    // M as the received message, (r, s) as the signature and using params as the EC domain
    // parameters, and Q as the public key.
    // Step 6: Otherwise, the namedCurve attribute of the [[algorithm]] internal slot of key is a
    // value specified in an applicable specification: Perform the ECDSA verification steps
    // specified in that specification passing in M, signature, params and Q and resulting in an
    // indication of whether or not the purported signature is valid.
    // Step 7: Let result be a boolean with the value true if the signature is valid and the value
    // false otherwise.
    // Step 8: Return result.
    Ok(key.verify(&hash, signature))
}

/// <https://w3c.github.io/webcrypto/#ecdsa-operations-generate-key>
pub(super) fn generate_key<'s>(
    scope: &'s Scope<'_>,
    scheme: EcScheme,
    curve: Option<Curve>,
    extractable: bool,
    usages: Vec<KeyUsage>,
) -> Result<Object<'s>, ExnThrown> {
    // Step 1: If usages contains an entry which is not one of "sign" or "verify", then throw a
    // SyntaxError.
    let algorithm = KeyAlgorithm::Ec {
        scheme,
        curve: curve.unwrap_or_default(),
    };
    check_pair_usages(scope, algorithm, &usages)?;
    // Step 2: If the namedCurve member of normalizedAlgorithm is "P-256", "P-384" or "P-521":
    // Generate an Elliptic Curve key pair, as defined in [RFC6090] with domain parameters for the
    // curve identified by the namedCurve member of normalizedAlgorithm.
    // Step 2: If the namedCurve member of normalizedAlgorithm is a value specified in an applicable
    // specification: Perform the ECDSA generation steps specified in that specification, passing in
    // normalizedAlgorithm and resulting in an elliptic curve key pair.
    // Step 2: Otherwise: throw a NotSupportedError
    let curve = curve.ok_or_else(|| unrecognized_curve(scope))?;
    // Step 3: If performing the key generation operation results in an error, then throw an
    // OperationError.
    // Step 4: Let algorithm be a new EcKeyAlgorithm object.
    // Step 5: Set the name attribute of algorithm to "ECDSA".
    // Step 6: Set the namedCurve attribute of algorithm to equal the namedCurve member of
    // normalizedAlgorithm.
    // Step 7: Let publicKey be a new CryptoKey representing the public key of the generated key
    // pair.
    // Step 8: Set the [[type]] internal slot of publicKey to "public"
    // Step 9: Set the [[algorithm]] internal slot of publicKey to algorithm.
    // Step 10: Set the [[extractable]] internal slot of publicKey to true.
    // Step 11: Set the [[usages]] internal slot of publicKey to be the usage intersection of usages
    // and [ "verify" ].
    // Step 12: Let privateKey be a new CryptoKey representing the private key of the generated key
    // pair.
    // Step 13: Set the [[type]] internal slot of privateKey to "private"
    // Step 14: Set the [[algorithm]] internal slot of privateKey to algorithm.
    // Step 15: Set the [[extractable]] internal slot of privateKey to extractable.
    // Step 16: Set the [[usages]] internal slot of privateKey to be the usage intersection of
    // usages and [ "sign" ].
    // Step 17: Let result be a new CryptoKeyPair dictionary.
    // Step 18: Set the publicKey attribute of result to be publicKey.
    // Step 19: Set the privateKey attribute of result to be privateKey.
    // Step 20: Return result.
    generate_pair(scope, algorithm, extractable, &usages, None, || {
        Ok(PrivateKey::Ec(EcPrivateKey::generate(curve)))
    })
}

/// The elliptic curve key on `curve` of `jwk`, which is a private key if it has a `d`. Sections 6.2.1
/// and 6.2.2 of RFC 7518 define the exact sizes of the members.
fn parse_jwk(scope: &Scope<'_>, curve: Curve, jwk: &JsonWebKey) -> Result<KeyMaterial, ExnThrown> {
    let member = |value: &Option<String>, name| {
        let bytes = jwk_member(scope, value.as_deref(), name)?;
        if bytes.len() == curve.size() {
            Ok(bytes)
        } else {
            Err(invalid_key_data(scope))
        }
    };
    let (x, y) = (member(&jwk.x, "x")?, member(&jwk.y, "y")?);
    let public =
        EcPublicKey::from_coordinates(curve, &x, &y).ok_or_else(|| invalid_key_data(scope))?;
    if jwk.d.is_none() {
        return Ok(KeyMaterial::Public(Rc::new(PublicKey::Ec(public))));
    }
    // A public key that belongs to another private key is an error.
    let private = EcPrivateKey::from_scalar(curve, &member(&jwk.d, "d")?)
        .filter(|private| private.public_key() == public)
        .ok_or_else(|| invalid_key_data(scope))?;
    Ok(KeyMaterial::Private(Rc::new(PrivateKey::Ec(private))))
}

/// <https://w3c.github.io/webcrypto/#ecdsa-operations-import-key>
pub(super) fn import_key<'s>(
    scope: &'s Scope<'_>,
    (scheme, curve): (EcScheme, Option<Curve>),
    format: KeyFormat,
    key_data: ImportData,
    extractable: bool,
    usages: Vec<KeyUsage>,
) -> Result<CryptoKey<'s>, ExnThrown> {
    // Step 1: If the namedCurve member of normalizedAlgorithm is not one of "P-256", "P-384" or
    // "P-521", and is not a value specified in an applicable specification that specifies the use
    // of that value with ECDSA, then throw a NotSupportedError.
    let curve = curve.ok_or_else(|| unrecognized_curve(scope))?;
    let algorithm = KeyAlgorithm::Ec { scheme, curve };
    // Step 2: Let keyData be the key data to be imported.
    let material = match (format, key_data) {
        // Step 3: If format is "spki":
        // Step 3.1: If usages contains an entry which is not "verify" then throw a SyntaxError.
        (KeyFormat::Spki, ImportData::Bytes(bytes)) => {
            check_usages(scope, algorithm, false, &usages)?;
            // Step 3.2: Let spki be the result of running the parse a subjectPublicKeyInfo
            // algorithm over keyData
            // Step 3.3: If an error occurred while parsing, then throw a DataError.
            // Step 3.4: If the algorithm object identifier field of the algorithm
            // AlgorithmIdentifier field of spki is not equal to the id-ecPublicKey object
            // identifier defined in [RFC5480], then throw a DataError.
            // Step 3.5: If the parameters field of the algorithm AlgorithmIdentifier field of spki
            // is absent, then throw a DataError.
            // Step 3.6: Let params be the parameters field of the algorithm AlgorithmIdentifier
            // field of spki.
            // Step 3.7: If params is not an instance of the ECParameters ASN.1 type defined in
            // [RFC5480] that specifies a namedCurve, then throw a DataError.
            // Step 3.8: Let namedCurve be a string whose initial value is undefined.
            // Step 3.9: If params is equivalent to the secp256r1 object identifier defined in
            // [RFC5480]: Set namedCurve "P-256".
            // Step 3.9: If params is equivalent to the secp384r1 object identifier defined in
            // [RFC5480]: Set namedCurve "P-384".
            // Step 3.9: If params is equivalent to the secp521r1 object identifier defined in
            // [RFC5480]: Set namedCurve "P-521".
            // Step 3.10: If namedCurve is not undefined:
            // Step 3.10.1: Let publicKey be the Elliptic Curve public key identified by performing
            // the conversion steps defined in Section 2.3.4 of [SEC1] using the subjectPublicKey
            // field of spki. The uncompressed point format MUST be supported.
            // Step 3.10.2: If the implementation does not support the compressed point format and a
            // compressed point is provided, throw a DataError.
            // Step 3.10.3: If a decode error occurs or an identity point is found, throw a
            // DataError.
            // Step 3.10.4: Let key be a new CryptoKey that represents publicKey.
            // Step 3.10: Otherwise:
            // Step 3.10.1: Perform any key import steps defined by other applicable specifications,
            // passing format, spki and obtaining namedCurve and key.
            // Step 3.10.2: If an error occurred or there are no applicable specifications, throw a
            // DataError.
            // The compressed format of a point is supported.
            parse_spki(scope, &bytes)?
            // Step 3.11: If namedCurve is defined, and not equal to the namedCurve member of
            // normalizedAlgorithm, throw a DataError.
            // Step 3.12: If the public key value is not a valid point on the Elliptic Curve
            // identified by the namedCurve member of normalizedAlgorithm throw a DataError.
            // Step 3.13: Set the [[type]] internal slot of key to "public"
            // Step 3.14: Let algorithm be a new EcKeyAlgorithm.
            // Step 3.15: Set the name attribute of algorithm to "ECDSA".
            // Step 3.16: Set the namedCurve attribute of algorithm to namedCurve.
            // Step 3.17: Set the [[algorithm]] internal slot of key to algorithm.
            // `create_imported` compares the curves.
        }
        // Step 3: If format is "pkcs8":
        // Step 3.1: If usages contains an entry which is not "sign" then throw a SyntaxError.
        (KeyFormat::Pkcs8, ImportData::Bytes(bytes)) => {
            check_usages(scope, algorithm, true, &usages)?;
            // Step 3.2: Let privateKeyInfo be the result of running the parse a privateKeyInfo
            // algorithm over keyData.
            // Step 3.3: If an error occurs while parsing, then throw a DataError.
            // Step 3.4: If the algorithm object identifier field of the privateKeyAlgorithm
            // PrivateKeyAlgorithm field of privateKeyInfo is not equal to the id-ecPublicKey object
            // identifier defined in [RFC5480], then throw a DataError.
            // Step 3.5: If the parameters field of the privateKeyAlgorithm
            // PrivateKeyAlgorithmIdentifier field of privateKeyInfo is not present, then throw a
            // DataError.
            // Step 3.6: Let params be the parameters field of the privateKeyAlgorithm
            // PrivateKeyAlgorithmIdentifier field of privateKeyInfo.
            // Step 3.7: If params is not an instance of the ECParameters ASN.1 type defined in
            // [RFC5480] that specifies a namedCurve, then throw a DataError.
            // Step 3.8: Let namedCurve be a string whose initial value is undefined.
            // Step 3.9: If params is equivalent to the secp256r1 object identifier defined in
            // [RFC5480]: Set namedCurve "P-256".
            // Step 3.9: If params is equivalent to the secp384r1 object identifier defined in
            // [RFC5480]: Set namedCurve "P-384".
            // Step 3.9: If params is equivalent to the secp521r1 object identifier defined in
            // [RFC5480]: Set namedCurve "P-521".
            // Step 3.10: If namedCurve is not undefined:
            // Step 3.10.1: Let ecPrivateKey be the result of performing the parse an ASN.1
            // structure algorithm, with data as the privateKey field of privateKeyInfo, structure
            // as the ASN.1 ECPrivateKey structure specified in Section 3 of [RFC5915], and
            // exactData set to true.
            // Step 3.10.2: If an error occurred while parsing, then throw a DataError.
            // Step 3.10.3: If the parameters field of ecPrivateKey is present, and is not an
            // instance of the namedCurve ASN.1 type defined in [RFC5480], or does not contain the
            // same object identifier as the parameters field of the privateKeyAlgorithm
            // PrivateKeyAlgorithmIdentifier field of privateKeyInfo, then throw a DataError.
            // Step 3.10.4: Let key be a new CryptoKey that represents the Elliptic Curve private
            // key identified by performing the conversion steps defined in Section 3 of [RFC5915]
            // using ecPrivateKey.
            // Step 3.10: Otherwise:
            // Step 3.10.1: Perform any key import steps defined by other applicable specifications,
            // passing format, privateKeyInfo and obtaining namedCurve and key.
            // Step 3.10.2: If an error occurred or there are no applicable specifications, throw a
            // DataError.
            parse_pkcs8(scope, &bytes)?
            // Step 3.11: If namedCurve is defined, and not equal to the namedCurve member of
            // normalizedAlgorithm, throw a DataError.
            // Step 3.12: If the private key value is not a valid point on the Elliptic Curve
            // identified by the namedCurve member of normalizedAlgorithm throw a DataError.
            // Step 3.13: Set the [[type]] internal slot of key to "private"
            // Step 3.14: Let algorithm be a new EcKeyAlgorithm.
            // Step 3.15: Set the name attribute of algorithm to "ECDSA".
            // Step 3.16: Set the namedCurve attribute of algorithm to namedCurve.
            // Step 3.17: Set the [[algorithm]] internal slot of key to algorithm.
        }
        // Step 3: If format is "jwk":
        // Step 3.1: If keyData is a JsonWebKey dictionary: Let jwk equal keyData.
        // Step 3.1: Otherwise: Throw a DataError.
        (KeyFormat::Jwk, ImportData::Jwk(jwk)) => {
            // Step 3.2: If the d field is present and usages contains a value which is not "sign",
            // or, if the d field is not present and usages contains a value which is not "verify"
            // then throw a SyntaxError.
            check_usages(scope, algorithm, jwk.d.is_some(), &usages)?;
            // Step 3.3: If the kty field of jwk is not "EC", then throw a DataError.
            // Step 3.4: If usages is non-empty and the use field of jwk is present and is not
            // "sig", then throw a DataError.
            // Step 3.5: If the key_ops field of jwk is present, and is invalid according to the
            // requirements of JSON Web Key [JWK], or it does not contain all of the specified
            // usages values, then throw a DataError.
            // Step 3.6: If the ext field of jwk is present and has the value false and extractable
            // is true, then throw a DataError.
            let key_use = match scheme {
                EcScheme::Ecdsa => "sig",
                EcScheme::Ecdh => "enc",
            };
            check_jwk(scope, &jwk, "EC", key_use, extractable, &usages)?;
            // Step 3.7: Let namedCurve be a string whose value is equal to the crv field of jwk.
            // Step 3.8: If namedCurve is not equal to the namedCurve member of normalizedAlgorithm,
            // throw a DataError.
            let crv = jwk.crv.as_deref();
            if crv.ok_or_else(|| invalid_key_data(scope))? != curve.name() {
                let message = "JWK \"crv\" does not match the requested algorithm";
                return Err(data_error(scope, message));
            }
            // Step 3.9: If namedCurve is equal to "P-256", "P-384" or "P-521":
            // Step 3.9.1: Let algNamedCurve be a string whose initial value is undefined.
            // Step 3.9.2: If the alg field is not present: Let algNamedCurve be undefined.
            // Step 3.9.2: If the alg field is equal to the string "ES256": Let algNamedCurve be the
            // string "P-256".
            // Step 3.9.2: If the alg field is equal to the string "ES384": Let algNamedCurve be the
            // string "P-384".
            // Step 3.9.2: If the alg field is equal to the string "ES512": Let algNamedCurve be the
            // string "P-521".
            // Step 3.9.2: otherwise: throw a DataError.
            // Step 3.9.3: If algNamedCurve is defined, and is not equal to namedCurve, throw a
            // DataError.
            // The steps of ECDH ignore the `alg`.
            let alg = match curve {
                Curve::P384 => "ES384",
                Curve::P521 => "ES512",
                Curve::P256 | Curve::Secp256k1 => "ES256",
            };
            if scheme == EcScheme::Ecdsa {
                super::check_jwk_alg(scope, &jwk, alg)?;
            }
            // Step 3.9.4: If the d field is present:
            // Step 3.9.4.1: If jwk does not meet the requirements of Section 6.2.2 of JSON Web
            // Algorithms [JWA], then throw a DataError.
            // Step 3.9.4.2: Let key be a new CryptoKey object that represents the Elliptic Curve
            // private key identified by interpreting jwk according to Section 6.2.2 of JSON Web
            // Algorithms [JWA].
            // Step 3.9.4.3: Set the [[type]] internal slot of key to "private".
            // Step 3.9.4: Otherwise:
            // Step 3.9.4.1: If jwk does not meet the requirements of Section 6.2.1 of JSON Web
            // Algorithms [JWA], then throw a DataError.
            // Step 3.9.4.2: Let key be a new CryptoKey object that represents the Elliptic Curve
            // public key identified by interpreting jwk according to Section 6.2.1 of JSON Web
            // Algorithms [JWA].
            // Step 3.9.4.3: Set the [[type]] internal slot of key to "public".
            // Step 3.9: Otherwise:
            // Step 3.9.1: Perform any key import steps defined by other applicable specifications,
            // passing format, jwk and obtaining key.
            // Step 3.9.2: If an error occurred or there are no applicable specifications, throw a
            // DataError.
            // Step 3.10: If the key value is not a valid point on the Elliptic Curve identified by
            // the namedCurve member of normalizedAlgorithm throw a DataError.
            parse_jwk(scope, curve, &jwk)?
            // Step 3.11: Let algorithm be a new instance of an EcKeyAlgorithm object.
            // Step 3.12: Set the name attribute of algorithm to "ECDSA".
            // Step 3.13: Set the namedCurve attribute of algorithm to namedCurve.
            // Step 3.14: Set the [[algorithm]] internal slot of key to algorithm.
        }
        // Step 3: If format is "raw":
        // Step 3.1: If the namedCurve member of normalizedAlgorithm is not a named curve, then
        // throw a DataError.
        (KeyFormat::Raw, ImportData::Bytes(bytes)) => {
            // Step 3.2: If usages contains an entry which is not "verify" then throw a SyntaxError.
            check_usages(scope, algorithm, false, &usages)?;
            // Step 3.3: If namedCurve is "P-256", "P-384" or "P-521":
            // Step 3.3.1: Let Q be the elliptic curve point on the curve identified by the
            // namedCurve member of normalizedAlgorithm identified by performing the conversion
            // steps defined in Section 2.3.4 of [SEC1] on keyData. The uncompressed point format
            // MUST be supported.
            // Step 3.3.2: If the implementation does not support the compressed point format and a
            // compressed point is provided, throw a DataError.
            // Step 3.3.3: If a decode error occurs or an identity point is found, throw a
            // DataError.
            // Step 3.3.4: Let key be a new CryptoKey that represents Q.
            // Step 3.3: Otherwise:
            // Step 3.3.1: Perform any key import steps defined by other applicable specifications,
            // passing format, keyData and obtaining key.
            // Step 3.3.2: If an error occurred or there are no applicable specifications, throw a
            // DataError.
            let key = EcPublicKey::from_point(curve, &bytes);
            let key = key.ok_or_else(|| invalid_key_data(scope))?;
            KeyMaterial::Public(Rc::new(PublicKey::Ec(key)))
            // Step 3.4: Let algorithm be a new EcKeyAlgorithm object.
            // Step 3.5: Set the name attribute of algorithm to "ECDSA".
            // Step 3.6: Set the namedCurve attribute of algorithm to equal the namedCurve member of
            // normalizedAlgorithm.
            // Step 3.7: Set the [[type]] internal slot of key to "public"
            // Step 3.8: Set the [[algorithm]] internal slot of key to algorithm.
        }
        // Step 3: Otherwise: throw a NotSupportedError.
        _ => return Err(unsupported_import(scope, algorithm, format)),
    };
    // Step 4: Return key.
    create_imported(scope, algorithm, material, extractable, usages)
}
