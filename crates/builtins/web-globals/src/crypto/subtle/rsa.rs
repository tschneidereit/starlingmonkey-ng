// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The operations of RSASSA-PKCS1-v1_5, RSA-PSS and RSA-OAEP.
//! <https://w3c.github.io/webcrypto/#rsassa-pkcs1>, <https://w3c.github.io/webcrypto/#rsa-pss> and
//! <https://w3c.github.io/webcrypto/#rsa-oaep>.
//!
//! The operations on keys are the same for the three algorithms, except for the algorithm's name, the
//! usages, and the `alg` and `use` of JSON Web Keys. The steps quoted here are the ones of
//! RSASSA-PKCS1-v1_5.

use std::rc::Rc;

use core_runtime::webidl_dictionary;
use js::conversion::{EnforceRange, FromJSVal, ToJSVal};
use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::{Object, Uint8Array};

use super::key_pair::{
    check_jwk, check_pair_usages, check_usages, create_imported, generate_pair, invalid_key_data,
    parse_pkcs8, parse_spki, private_key, public_key, unsupported_import, wrong_type,
};
use super::{
    check_jwk_alg, data_error, hash_message, jwk_member, normalize_hash, operation_error,
    AlgorithmIdentifier, BufferSource, CipherParams, ImportData, KeyParams, NormalizedAlgorithm,
    Operation, SignParams,
};
use crate::crypto::asymmetric::{PrivateKey, PublicKey};
use crate::crypto::key::{
    CryptoKey, Hash, JsonWebKey, KeyAlgorithm, KeyFormat, KeyMaterial, KeyUsage, RsaScheme,
};
use crate::crypto::rsa::{
    strip_zeros, EncryptionPadding, RsaComponents, RsaPrivateKey, RsaPublicKey, MAX_MODULUS_BITS,
    MIN_GENERATED_MODULUS_BITS,
};

/// The members of <https://w3c.github.io/webcrypto/#dfn-RsaHashedKeyGenParams> that
/// `RsaKeyGenParams` declares.
#[webidl_dictionary]
struct RsaKeyGenParams<'s> {
    #[webidl(name = "modulusLength")]
    modulus_length: EnforceRange<u32>,
    #[webidl(name = "publicExponent")]
    public_exponent: Uint8Array<'s>,
}

/// <https://w3c.github.io/webcrypto/#dfn-RsaHashedImportParams>, and the member that
/// `RsaHashedKeyGenParams` declares.
#[webidl_dictionary]
struct RsaHashedParams<'s> {
    hash: AlgorithmIdentifier<'s>,
}

/// <https://w3c.github.io/webcrypto/#dfn-RsaPssParams>
#[webidl_dictionary]
struct RsaPssParams {
    #[webidl(name = "saltLength")]
    salt_length: EnforceRange<u32>,
}

/// <https://w3c.github.io/webcrypto/#dfn-RsaOaepParams>
#[webidl_dictionary]
struct RsaOaepParams<'s> {
    label: Option<BufferSource<'s>>,
}

/// The size of the modulus in bits and the public exponent of a key pair that is generated.
pub(super) struct GenerationParams {
    modulus_length: u32,
    public_exponent: Vec<u8>,
}

/// Convert `algorithm`, whose name is the one of `scheme`, to the dictionary registered for
/// `operation`. Returns `None` if the algorithm isn't registered for the operation.
pub(super) fn normalize(
    scope: &Scope<'_>,
    operation: Operation,
    scheme: RsaScheme,
    algorithm: Object<'_>,
) -> Result<Option<NormalizedAlgorithm>, ExnThrown> {
    let value = algorithm.to_jsval_throwing(scope)?;
    let normalized = match (operation, scheme) {
        (Operation::GenerateKey | Operation::ImportKey, _) => {
            let generation = if operation == Operation::GenerateKey {
                let params = RsaKeyGenParams::from_jsval_throwing(scope, value, ())?;
                let exponent = BufferSource(*params.public_exponent);
                Some(GenerationParams {
                    modulus_length: params.modulus_length.0,
                    public_exponent: exponent.copy(scope)?,
                })
            } else {
                None
            };
            let params = RsaHashedParams::from_jsval_throwing(scope, value, ())?;
            NormalizedAlgorithm::Key(KeyParams::Rsa {
                scheme,
                hash: normalize_hash(scope, &params.hash)?,
                generation,
            })
        }
        (Operation::Sign | Operation::Verify, RsaScheme::Pkcs1) => {
            NormalizedAlgorithm::Sign(SignParams::RsaPkcs1)
        }
        (Operation::Sign | Operation::Verify, RsaScheme::Pss) => {
            let params = RsaPssParams::from_jsval_throwing(scope, value, ())?;
            NormalizedAlgorithm::Sign(SignParams::RsaPss {
                salt_length: params.salt_length.0,
            })
        }
        (Operation::Encrypt | Operation::Decrypt, RsaScheme::Oaep) => {
            let params = RsaOaepParams::from_jsval_throwing(scope, value, ())?;
            let label = match params.label {
                Some(label) => label.copy(scope)?,
                None => Vec::new(),
            };
            NormalizedAlgorithm::Cipher(CipherParams::RsaOaep { label })
        }
        _ => return Ok(None),
    };
    Ok(Some(normalized))
}

/// The hash of the algorithm of `key`, which is an RSA key.
fn key_hash(scope: &Scope<'_>, key: CryptoKey<'_>) -> Result<Hash, ExnThrown> {
    let algorithm = key.data().key_algorithm;
    match algorithm {
        KeyAlgorithm::Rsa { hash, .. } => Ok(hash),
        _ => Err(wrong_type(scope)),
    }
}

/// The key material of the RSA private key `key`.
fn rsa_private_key(scope: &Scope<'_>, key: CryptoKey<'_>) -> Result<RsaPrivateKey, ExnThrown> {
    match &*private_key(scope, key)? {
        PrivateKey::Rsa(key) => Ok((**key).clone()),
        _ => Err(wrong_type(scope)),
    }
}

/// The key material of the RSA public key `key`.
fn rsa_public_key(scope: &Scope<'_>, key: CryptoKey<'_>) -> Result<RsaPublicKey, ExnThrown> {
    match &*public_key(scope, key)? {
        PublicKey::Rsa(key) => Ok(key.clone()),
        _ => Err(wrong_type(scope)),
    }
}

/// Sign `message` with `key`, using RSASSA-PSS with a salt of `salt_length` bytes, or
/// RSASSA-PKCS1-v1_5 if it is `None`.
pub(super) fn sign(
    scope: &Scope<'_>,
    salt_length: Option<u32>,
    key: CryptoKey<'_>,
    message: &[u8],
) -> Result<Vec<u8>, ExnThrown> {
    let hash = key_hash(scope, key)?;
    let digest = hash.digest();
    let signature = match salt_length {
        // <https://w3c.github.io/webcrypto/#rsassa-pkcs1-operations-sign>
        None => {
            // Step 1: If the [[type]] internal slot of key is not "private", then throw an
            // InvalidAccessError.
            let key = rsa_private_key(scope, key)?;
            // Step 2: Perform the signature generation operation defined in Section 8.2 of
            // [RFC3447] with the key represented by the [[handle]] internal slot of key as the
            // signer's private key and message as M and using the hash function specified in the
            // hash attribute of the [[algorithm]] internal slot of key as the Hash option for the
            // EMSA-PKCS1-v1_5 encoding method.
            key.sign_pkcs1(Some(digest), &hash_message(hash, message))
        }
        // <https://w3c.github.io/webcrypto/#rsa-pss-operations-sign>
        Some(salt_length) => {
            // Step 1: If the [[type]] internal slot of key is not "private", then throw an
            // InvalidAccessError.
            let key = rsa_private_key(scope, key)?;
            // Step 2: Perform the signature generation operation defined in Section 8.1 of
            // [RFC3447] with the key represented by the [[handle]] internal slot of key as the
            // signer's private key, K, and message as the message to be signed, M, and using the
            // hash function specified by the hash attribute of the [[algorithm]] internal slot of
            // key as the Hash option, MGF1 (defined in Section B.2.1 of [RFC3447]) as the MGF
            // option and the saltLength member of normalizedAlgorithm as the salt length option for
            // the EMSA-PSS-ENCODE operation.
            key.sign_pss(digest, salt_length as usize, &hash_message(hash, message))
        }
    };
    // Step 3: If performing the operation results in an error, then throw an OperationError.
    // Step 4: Let signature be the signature, S, that results from performing the operation.
    // Step 5: Return signature.
    signature.ok_or_else(|| operation_error(scope, "The key is too small for the signature"))
}

/// Whether `signature` is a signature of `message` for `key`, using RSASSA-PSS with a salt of
/// `salt_length` bytes, or RSASSA-PKCS1-v1_5 if it is `None`.
pub(super) fn verify(
    scope: &Scope<'_>,
    salt_length: Option<u32>,
    key: CryptoKey<'_>,
    message: &[u8],
    signature: &[u8],
) -> Result<bool, ExnThrown> {
    let hash = key_hash(scope, key)?;
    let digest = hash.digest();
    Ok(match salt_length {
        // <https://w3c.github.io/webcrypto/#rsassa-pkcs1-operations-verify>
        None => {
            // Step 1: If the [[type]] internal slot of key is not "public", then throw an
            // InvalidAccessError.
            let key = rsa_public_key(scope, key)?;
            // Step 2: Perform the signature verification operation defined in Section 8.2 of
            // [RFC3447] with the key represented by the [[handle]] internal slot of key as the
            // signer's RSA public key and message as M and signature as S and using the hash
            // function specified in the hash attribute of the [[algorithm]] internal slot of key as
            // the Hash option for the EMSA-PKCS1-v1_5 encoding method.
            // Step 3: Let result be a boolean with value true if the result of the operation was
            // "valid signature" and the value false otherwise.
            // Step 4: Return result.
            key.verify_pkcs1(digest, &hash_message(hash, message), signature)
        }
        // <https://w3c.github.io/webcrypto/#rsa-pss-operations-verify>
        Some(salt_length) => {
            // Step 1: If the [[type]] internal slot of key is not "public", then throw an
            // InvalidAccessError.
            let key = rsa_public_key(scope, key)?;
            // Step 2: Perform the signature verification operation defined in Section 8.1 of
            // [RFC3447] with the key represented by the [[handle]] internal slot of key as the
            // signer's RSA public key and message as M and signature as S and using the hash
            // function specified by the hash attribute of the [[algorithm]] internal slot of key as
            // the Hash option, MGF1 (defined in Section B.2.1 of [RFC3447]) as the MGF option and
            // the saltLength member of normalizedAlgorithm as the salt length option for the
            // EMSA-PSS-VERIFY operation.
            // Step 3: Let result be a boolean with the value true if the result of the operation
            // was "valid signature" and the value false otherwise.
            let salt_length = Some(salt_length as usize);
            let hash = hash_message(hash, message);
            key.verify_pss(digest, salt_length, &hash, signature)
        }
    })
}

/// <https://w3c.github.io/webcrypto/#rsa-oaep-operations-encrypt>
pub(super) fn encrypt(
    scope: &Scope<'_>,
    label: &[u8],
    key: CryptoKey<'_>,
    plaintext: &[u8],
) -> Result<Vec<u8>, ExnThrown> {
    let digest = key_hash(scope, key)?.digest();
    // Step 1: If the [[type]] internal slot of key is not "public", then throw an
    // InvalidAccessError.
    let key = rsa_public_key(scope, key)?;
    // Step 2: Let label be the label member of normalizedAlgorithm or the empty byte sequence if
    // the label member of normalizedAlgorithm is not present.
    // Step 3: Perform the encryption operation defined in Section 7.1 of [RFC3447] with the key
    // represented by key as the recipient's RSA public key, plaintext as the message to be
    // encrypted, M and label as the label, L, and with the hash function specified by the hash
    // attribute of the [[algorithm]] internal slot of key as the Hash option and MGF1 (defined in
    // Section B.2.1 of [RFC3447]) as the MGF option.
    let ciphertext = key.encrypt(EncryptionPadding::Oaep { digest, label }, plaintext);
    // Step 4: If performing the operation results in an error, then throw an OperationError.
    // Step 5: Let ciphertext be the value C that results from performing the operation.
    // Step 6: Return ciphertext.
    ciphertext.ok_or_else(|| operation_error(scope, "The data is too long for the key"))
}

/// <https://w3c.github.io/webcrypto/#rsa-oaep-operations-decrypt>
pub(super) fn decrypt(
    scope: &Scope<'_>,
    label: &[u8],
    key: CryptoKey<'_>,
    ciphertext: &[u8],
) -> Result<Vec<u8>, ExnThrown> {
    let digest = key_hash(scope, key)?.digest();
    // Step 1: If the [[type]] internal slot of key is not "private", then throw an
    // InvalidAccessError.
    let key = rsa_private_key(scope, key)?;
    // Step 2: Let label be the label member of normalizedAlgorithm or the empty byte sequence if
    // the label member of normalizedAlgorithm is not present.
    // Step 3: Perform the decryption operation defined in Section 7.1 of [RFC3447] with the key
    // represented by key as the recipient's RSA private key, ciphertext as the ciphertext to be
    // decrypted, C, and label as the label, L, and with the hash function specified by the hash
    // attribute of the [[algorithm]] internal slot of key as the Hash option and MGF1 (defined in
    // Section B.2.1 of [RFC3447]) as the MGF option.
    let plaintext = key.decrypt(EncryptionPadding::Oaep { digest, label }, ciphertext);
    // Step 4: If performing the operation results in an error, then throw an OperationError.
    // Step 5: Let plaintext the value M that results from performing the operation.
    // Step 6: Return plaintext.
    plaintext.ok_or_else(|| operation_error(scope, "Cipher job failed"))
}

/// <https://w3c.github.io/webcrypto/#rsassa-pkcs1-operations-generate-key>
pub(super) fn generate_key<'s>(
    scope: &'s Scope<'_>,
    algorithm: KeyAlgorithm,
    params: GenerationParams,
    extractable: bool,
    usages: Vec<KeyUsage>,
) -> Result<Object<'s>, ExnThrown> {
    // Step 1: If usages contains an entry which is not "sign" or "verify", then throw a
    // SyntaxError.
    check_pair_usages(scope, algorithm, &usages)?;
    // Step 2: Perform the validate RSA key generation parameters algorithm with
    // normalizedAlgorithm.
    // `rsa` supports the odd exponents from 3 on that fit into 32 bits.
    let modulus_length = params.modulus_length as usize;
    if !(MIN_GENERATED_MODULUS_BITS..=MAX_MODULUS_BITS).contains(&modulus_length) {
        return Err(operation_error(scope, "Invalid modulusLength"));
    }
    let exponent = strip_zeros(&params.public_exponent);
    let exponent = (exponent.len() <= 4).then(|| {
        let bytes = exponent.iter();
        bytes.fold(0u32, |value, byte| value << 8 | u32::from(*byte))
    });
    let exponent = exponent
        .filter(|exponent| *exponent >= 3 && !exponent.is_multiple_of(2))
        .ok_or_else(|| operation_error(scope, "Invalid publicExponent"))?;
    // Step 3: Generate an RSA key pair, as defined in [RFC3447], with RSA modulus length equal to
    // the modulusLength attribute of normalizedAlgorithm and RSA public exponent equal to the
    // publicExponent attribute of normalizedAlgorithm.
    // Step 4: If generation of the key pair fails, then throw an OperationError.
    // Step 5: Let algorithm be a new RsaHashedKeyAlgorithm dictionary.
    // Step 6: Set the name attribute of algorithm to "RSASSA-PKCS1-v1_5".
    // Step 7: Set the modulusLength attribute of algorithm to equal the modulusLength attribute of
    // normalizedAlgorithm.
    // Step 8: Set the publicExponent attribute of algorithm to equal the publicExponent attribute
    // of normalizedAlgorithm.
    // Step 9: Set the hash attribute of algorithm to equal the hash member of normalizedAlgorithm.
    // Step 10: Let publicKey be a new CryptoKey representing the public key of the generated key
    // pair.
    // Step 11: Set the [[type]] internal slot of publicKey to "public"
    // Step 12: Set the [[algorithm]] internal slot of publicKey to algorithm.
    // Step 13: Set the [[extractable]] internal slot of publicKey to true.
    // Step 14: Set the [[usages]] internal slot of publicKey to be the usage intersection of usages
    // and [ "verify" ].
    // Step 15: Let privateKey be a new CryptoKey representing the private key of the generated key
    // pair.
    // Step 16: Set the [[type]] internal slot of privateKey to "private"
    // Step 17: Set the [[algorithm]] internal slot of privateKey to algorithm.
    // Step 18: Set the [[extractable]] internal slot of privateKey to extractable.
    // Step 19: Set the [[usages]] internal slot of privateKey to be the usage intersection of
    // usages and [ "sign" ].
    // Step 20: Let result be a new CryptoKeyPair dictionary.
    // Step 21: Set the publicKey attribute of result to be publicKey.
    // Step 22: Set the privateKey attribute of result to be privateKey.
    // Step 23: Return result.
    let given = Some(Rc::from(params.public_exponent));
    generate_pair(scope, algorithm, extractable, &usages, given, || {
        RsaPrivateKey::generate(modulus_length, exponent)
            .map(|key| PrivateKey::Rsa(Box::new(key)))
            .ok_or_else(|| operation_error(scope, "Generating the key failed"))
    })
}

/// The RSA key of `jwk`, which is a private key if it has a `d`.
fn parse_jwk(scope: &Scope<'_>, jwk: &JsonWebKey) -> Result<KeyMaterial, ExnThrown> {
    let n = jwk_member(scope, jwk.n.as_deref(), "n")?;
    let e = jwk_member(scope, jwk.e.as_deref(), "e")?;
    if jwk.d.is_none() {
        let key = RsaPublicKey::new(&n, &e).ok_or_else(|| invalid_key_data(scope))?;
        return Ok(KeyMaterial::Public(Rc::new(PublicKey::Rsa(key))));
    }
    if jwk.oth.is_some() {
        let message = "Keys with more than two primes are not supported";
        return Err(data_error(scope, message));
    }
    let key = RsaPrivateKey::new(&RsaComponents {
        n: &n,
        e: &e,
        d: &jwk_member(scope, jwk.d.as_deref(), "d")?,
        p: &jwk_member(scope, jwk.p.as_deref(), "p")?,
        q: &jwk_member(scope, jwk.q.as_deref(), "q")?,
        dp: &jwk_member(scope, jwk.dp.as_deref(), "dp")?,
        dq: &jwk_member(scope, jwk.dq.as_deref(), "dq")?,
        qi: &jwk_member(scope, jwk.qi.as_deref(), "qi")?,
    });
    let key = key.ok_or_else(|| invalid_key_data(scope))?;
    Ok(KeyMaterial::Private(Rc::new(PrivateKey::Rsa(Box::new(
        key,
    )))))
}

/// <https://w3c.github.io/webcrypto/#rsassa-pkcs1-operations-import-key>
pub(super) fn import_key<'s>(
    scope: &'s Scope<'_>,
    (scheme, hash): (RsaScheme, Hash),
    format: KeyFormat,
    key_data: ImportData,
    extractable: bool,
    usages: Vec<KeyUsage>,
) -> Result<CryptoKey<'s>, ExnThrown> {
    let algorithm = KeyAlgorithm::Rsa { scheme, hash };
    // Step 1: Let keyData be the key data to be imported.
    let material = match (format, key_data) {
        // Step 2: If format is "spki":
        // Step 2.1: If usages contains an entry which is not "verify", then throw a SyntaxError.
        (KeyFormat::Spki, ImportData::Bytes(bytes)) => {
            check_usages(scope, algorithm, false, &usages)?;
            // Step 2.2: Let spki be the result of running the parse a subjectPublicKeyInfo
            // algorithm over keyData.
            // Step 2.3: If an error occurred while parsing, then throw a DataError.
            // Step 2.4: If the algorithm object identifier field of the algorithm
            // AlgorithmIdentifier field of spki is not equal to the rsaEncryption object identifier
            // defined in [RFC3447], then throw a DataError.
            // Step 2.5: Let publicKey be the result of performing the parse an ASN.1 structure
            // algorithm, with data as the subjectPublicKeyInfo field of spki, structure as the
            // RSAPublicKey structure specified in Section A.1.1 of [RFC3447], and exactData set to
            // true.
            // Step 2.6: If an error occurred while parsing, or it can be determined that publicKey
            // is not a valid public key according to [RFC3447], then throw a DataError.
            // Step 2.7: Let key be a new CryptoKey that represents the RSA public key identified by
            // publicKey.
            // Step 2.8: Set the [[type]] internal slot of key to "public"
            // The object identifier is checked in `create_imported`.
            parse_spki(scope, &bytes)?
        }
        // Step 2: If format is "pkcs8":
        // Step 2.1: If usages contains an entry which is not "sign" then throw a SyntaxError.
        (KeyFormat::Pkcs8, ImportData::Bytes(bytes)) => {
            check_usages(scope, algorithm, true, &usages)?;
            // Step 2.2: Let privateKeyInfo be the result of running the parse a privateKeyInfo
            // algorithm over keyData.
            // Step 2.3: If an error occurred while parsing, then throw a DataError.
            // Step 2.4: If the algorithm object identifier field of the privateKeyAlgorithm
            // PrivateKeyAlgorithm field of privateKeyInfo is not equal to the rsaEncryption object
            // identifier defined in [RFC3447], then throw a DataError.
            // Step 2.5: Let rsaPrivateKey be the result of performing the parse an ASN.1 structure
            // algorithm, with data as the privateKey field of privateKeyInfo, structure as the
            // RSAPrivateKey structure specified in Section A.1.2 of [RFC3447], and exactData set to
            // true.
            // Step 2.6: If an error occurred while parsing, or if rsaPrivateKey is not a valid RSA
            // private key according to [RFC3447], then throw a DataError.
            // Step 2.7: Let key be a new CryptoKey that represents the RSA private key identified
            // by rsaPrivateKey.
            // Step 2.8: Set the [[type]] internal slot of key to "private"
            parse_pkcs8(scope, &bytes)?
        }
        // Step 2: If format is "jwk":
        // Step 2.1: If keyData is a JsonWebKey dictionary: Let jwk equal keyData.
        // Step 2.1: Otherwise: Throw a DataError.
        (KeyFormat::Jwk, ImportData::Jwk(jwk)) => {
            // Step 2.2: If the d field of jwk is present and usages contains an entry which is not
            // "sign", or, if the d field of jwk is not present and usages contains an entry which
            // is not "verify" then throw a SyntaxError.
            check_usages(scope, algorithm, jwk.d.is_some(), &usages)?;
            // Step 2.3: If the kty field of jwk is not a case-sensitive string match to "RSA", then
            // throw a DataError.
            // Step 2.4: If usages is non-empty and the use field of jwk is present and is not a
            // case-sensitive string match to "sig", then throw a DataError.
            // Step 2.5: If the key_ops field of jwk is present, and is invalid according to the
            // requirements of JSON Web Key [JWK] or does not contain all of the specified usages
            // values, then throw a DataError.
            // Step 2.6: If the ext field of jwk is present and has the value false and extractable
            // is true, then throw a DataError.
            let key_use = match scheme {
                RsaScheme::Oaep => "enc",
                RsaScheme::Pkcs1 | RsaScheme::Pss => "sig",
            };
            check_jwk(scope, &jwk, "RSA", key_use, extractable, &usages)?;
            // Step 2.7: Let hash be a be a string whose initial value is undefined.
            // Step 2.8: If the alg field of jwk is not present: Let hash be undefined.
            // Step 2.8: If the alg field is equal to the string "RS1": Let hash be the string
            // "SHA-1".
            // Step 2.8: If the alg field is equal to the string "RS256": Let hash be the string
            // "SHA-256".
            // Step 2.8: If the alg field is equal to the string "RS384": Let hash be the string
            // "SHA-384".
            // Step 2.8: If the alg field is equal to the string "RS512": Let hash be the string
            // "SHA-512".
            // Step 2.8: Otherwise:
            // Step 2.8.1: Perform any key import steps defined by other applicable specifications,
            // passing format, jwk and obtaining hash.
            // Step 2.8.2: If an error occurred or there are no applicable specifications, throw a
            // DataError.
            // Step 2.9: If hash is not undefined:
            // Step 2.9.1: Let normalizedHash be the result of normalize an algorithm with alg set
            // to hash and op set to digest.
            // Step 2.9.2: If normalizedHash is not equal to the hash member of normalizedAlgorithm,
            // throw a DataError.
            check_jwk_alg(scope, &jwk, &scheme.jwk_alg(hash))?;
            // Step 2.10: If the d field of jwk is present:
            // Step 2.10.1: If jwk does not meet the requirements of Section 6.3.2 of JSON Web
            // Algorithms [JWA], then throw a DataError.
            // Step 2.10.2: Let privateKey represents the RSA private key identified by interpreting
            // jwk according to Section 6.3.2 of JSON Web Algorithms [JWA].
            // Step 2.10.3: If privateKey is not a valid RSA private key according to [RFC3447],
            // then throw a DataError.
            // Step 2.10.4: Let key be a new CryptoKey object that represents privateKey.
            // Step 2.10.5: Set the [[type]] internal slot of key to "private"
            // Step 2.10: Otherwise:
            // Step 2.10.1: If jwk does not meet the requirements of Section 6.3.1 of JSON Web
            // Algorithms [JWA], then throw a DataError.
            // Step 2.10.2: Let publicKey represent the RSA public key identified by interpreting
            // jwk according to Section 6.3.1 of JSON Web Algorithms [JWA].
            // Step 2.10.3: If publicKey can be determined to not be a valid RSA public key
            // according to [RFC3447], then throw a DataError.
            // Step 2.10.4: Let key be a new CryptoKey representing publicKey.
            // Step 2.10.5: Set the [[type]] internal slot of key to "public"
            // A private key needs `p`, `q`, `dp`, `dq` and `qi`, which Node.js requires too.
            parse_jwk(scope, &jwk)?
        }
        // Step 2: Otherwise: throw a NotSupportedError.
        _ => return Err(unsupported_import(scope, algorithm, format)),
    };
    // Step 3: Let algorithm be a new RsaHashedKeyAlgorithm dictionary.
    // Step 4: Set the name attribute of algorithm to "RSASSA-PKCS1-v1_5"
    // Step 5: Set the modulusLength attribute of algorithm to the length, in bits, of the RSA
    // public modulus.
    // Step 6: Set the publicExponent attribute of algorithm to the BigInteger representation of the
    // RSA public exponent.
    // Step 7: Set the hash attribute of algorithm to the hash member of normalizedAlgorithm.
    // Step 8: Set the [[algorithm]] internal slot of key to algorithm.
    // Step 9: Return key.
    create_imported(scope, algorithm, material, extractable, usages)
}
