// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The `SubtleCrypto` interface. <https://w3c.github.io/webcrypto/#subtlecrypto-interface>
//!
//! `digest` supports SHA-1, SHA-256, SHA-384 and SHA-512, and the other algorithms use these hash
//! functions. AES-CBC, AES-CTR, AES-GCM and RSA-OAEP encrypt and decrypt data and wrapped keys, and
//! AES-KW only wrapped keys. HMAC, RSASSA-PKCS1-v1_5, RSA-PSS, ECDSA and Ed25519 sign and verify.
//! HKDF, PBKDF2, ECDH and X25519 derive bits and keys. AES and HMAC keys can be generated, derived,
//! and imported, exported and wrapped as `raw` and `jwk`, and the keys of HKDF and PBKDF2 are imported
//! as `raw`. Key pairs can be generated, and their keys imported, exported and wrapped as `spki` or
//! `pkcs8` and as `jwk`, and public keys other than RSA keys as `raw`. The curves of ECDSA and ECDH are
//! P-256, P-384 and P-521. Every other algorithm is rejected with a `NotSupportedError`. The operations
//! run on the JS thread, so the promises they return are already settled.

mod aes;
mod ec;
mod key_pair;
mod okp;
mod rsa;

use std::rc::Rc;

use core_runtime::{webidl_dictionary, webidl_interface, webidl_methods};
use js::conversion::{ConversionError, EnforceRange, FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException, TypeError};
use js::gc::scope::Scope;
use js::prelude::{HandleObject, HandleValue};
use js::{ArrayBuffer, Object, Promise};

use super::asymmetric::{JwkMembers, PublicKey};
use super::digest::{constant_time_eq, hasher, hkdf, hmac, pbkdf2};
use super::ec::Curve;
use super::key::{
    usages_array, AesMode, CryptoKey, EcScheme, Hash, JsonWebKey, KeyAlgorithm, KeyFormat,
    KeyMaterial, KeyUsage, RsaScheme, ED25519, HKDF, HMAC, PBKDF2, X25519,
};
use crate::dom_exception::DOMExceptionError;

/// The operations with which algorithms are registered.
///
/// <https://w3c.github.io/webcrypto/#algorithm-concepts-operations>
#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Encrypt,
    Decrypt,
    Digest,
    Sign,
    Verify,
    GenerateKey,
    ImportKey,
    DeriveBits,
    GetKeyLength,
    WrapKey,
    UnwrapKey,
}

/// <https://w3c.github.io/webcrypto/#dfn-AlgorithmIdentifier>
enum AlgorithmIdentifier<'s> {
    Object(Object<'s>),
    Name(String),
}

impl<'s, 'v> FromJSVal<'s, 'v> for AlgorithmIdentifier<'s> {
    type Config = ();

    fn from_jsval(
        scope: &'s Scope<'_>,
        value: HandleValue<'v>,
        _config: (),
    ) -> Result<Self, ConversionError> {
        match Object::from_raw_value(scope, *value) {
            Ok(object) => Ok(AlgorithmIdentifier::Object(object)),
            Err(_) => Ok(AlgorithmIdentifier::Name(String::from_jsval(
                scope,
                value,
                (),
            )?)),
        }
    }
}

/// <https://w3c.github.io/webcrypto/#dfn-Algorithm>
#[webidl_dictionary]
struct Algorithm {
    name: String,
}

/// <https://w3c.github.io/webcrypto/#dfn-HmacImportParams>, and `HmacKeyGenParams`, which has the
/// same members.
#[webidl_dictionary]
struct HmacKeyParams<'s> {
    hash: AlgorithmIdentifier<'s>,
    length: Option<EnforceRange<u32>>,
}

/// <https://w3c.github.io/webcrypto/#dfn-HkdfParams>
#[webidl_dictionary]
struct HkdfParams<'s> {
    hash: AlgorithmIdentifier<'s>,
    salt: BufferSource<'s>,
    info: BufferSource<'s>,
}

/// <https://w3c.github.io/webcrypto/#dfn-Pbkdf2Params>
#[webidl_dictionary]
struct Pbkdf2Params<'s> {
    salt: BufferSource<'s>,
    iterations: EnforceRange<u32>,
    hash: AlgorithmIdentifier<'s>,
}

/// The result of [`normalize_algorithm`].
enum NormalizedAlgorithm {
    /// An algorithm for encrypting, decrypting, wrapping or unwrapping.
    Cipher(CipherParams),
    Digest(Hash),
    /// An algorithm for signing and verifying.
    Sign(SignParams),
    /// An algorithm for generating a key, importing a key or getting a key's length.
    Key(KeyParams),
    /// An algorithm for deriving bits.
    Derive(DeriveParams),
}

/// The normalized algorithm of a key that is generated, imported or derived.
enum KeyParams {
    /// `length` is `None` if the key is imported.
    Aes {
        mode: AesMode,
        length: Option<u16>,
    },
    Hmac {
        hash: Hash,
        length: Option<u32>,
    },
    Hkdf,
    Pbkdf2,
    /// `generation` is `None` if the key is imported.
    Rsa {
        scheme: RsaScheme,
        hash: Hash,
        generation: Option<rsa::GenerationParams>,
    },
    /// `curve` is `None` if the `namedCurve` isn't supported.
    Ec {
        scheme: EcScheme,
        curve: Option<Curve>,
    },
    Ed25519,
    X25519,
}

/// The normalized algorithm of a signature.
enum SignParams {
    Hmac,
    RsaPkcs1,
    /// With the length of the salt in bytes.
    RsaPss {
        salt_length: u32,
    },
    Ecdsa {
        hash: Hash,
    },
    Ed25519,
}

impl SignParams {
    /// The recognized algorithm name.
    fn name(&self) -> &'static str {
        match self {
            SignParams::Hmac => HMAC,
            SignParams::RsaPkcs1 => RsaScheme::Pkcs1.name(),
            SignParams::RsaPss { .. } => RsaScheme::Pss.name(),
            SignParams::Ecdsa { .. } => EcScheme::Ecdsa.name(),
            SignParams::Ed25519 => ED25519,
        }
    }
}

/// The normalized algorithm of a cipher.
enum CipherParams {
    Aes(aes::Params),
    RsaOaep { label: Vec<u8> },
}

impl CipherParams {
    /// The recognized algorithm name.
    fn name(&self) -> &'static str {
        match self {
            CipherParams::Aes(params) => params.mode().name(),
            CipherParams::RsaOaep { .. } => RsaScheme::Oaep.name(),
        }
    }
}

/// The normalized algorithm of a key derivation.
enum DeriveParams {
    Hkdf {
        hash: Hash,
        salt: Vec<u8>,
        info: Vec<u8>,
    },
    Pbkdf2 {
        salt: Vec<u8>,
        iterations: u32,
        hash: Hash,
    },
    /// ECDH or X25519, which is `name`. `public` is `None` if the `public` member isn't a public key.
    Agreement {
        name: &'static str,
        public_algorithm: KeyAlgorithm,
        public: Option<Rc<PublicKey>>,
    },
}

impl DeriveParams {
    /// The recognized algorithm name.
    fn name(&self) -> &'static str {
        match self {
            DeriveParams::Hkdf { .. } => HKDF,
            DeriveParams::Pbkdf2 { .. } => PBKDF2,
            DeriveParams::Agreement { name, .. } => name,
        }
    }
}

/// <https://w3c.github.io/webcrypto/#dfn-normalize-an-algorithm>
fn normalize_algorithm(
    scope: &Scope<'_>,
    operation: Operation,
    algorithm: &AlgorithmIdentifier<'_>,
) -> Result<NormalizedAlgorithm, ExnThrown> {
    // If alg is an instance of a DOMString: Return the result of running the normalize an algorithm
    // algorithm, with the alg set to a new Algorithm dictionary whose name attribute is alg, and
    // with the op set to op.
    let object = match algorithm {
        AlgorithmIdentifier::Object(object) => *object,
        AlgorithmIdentifier::Name(name) => {
            let object = Object::new_plain(scope)?;
            object.set_property(scope, c"name", name.as_str())?;
            object
        }
    };
    // If alg is an object:
    // Step 1: Let registeredAlgorithms be the associative container stored at the op key of
    // supportedAlgorithms.
    // Step 2: Let initialAlg be the result of converting the ECMAScript object represented by alg
    // to the IDL dictionary type Algorithm, as defined by [WebIDL].
    // Step 3: If an error occurred, return the error and terminate this algorithm.
    let initial = Algorithm::from_jsval_throwing(scope, object.to_jsval_throwing(scope)?, ())?;
    // Step 4: Let algName be the value of the name attribute of initialAlg.
    let name = initial.name;
    // Step 5: If registeredAlgorithms contains a key that is a case-insensitive string match for
    // algName:
    // Step 5.1: Set algName to the value of the matching key.
    // Step 5.2: Let desiredType be the IDL dictionary type stored at algName in
    // registeredAlgorithms.
    // Step 6: Let normalizedAlgorithm be the result of converting the ECMAScript object represented
    // by alg to the IDL dictionary type desiredType, as defined by [WebIDL].
    // Step 7: Set the name attribute of normalizedAlgorithm to algName.
    // Step 8: If an error occurred, return the error and terminate this algorithm.
    // Step 9: Let dictionaries be a list consisting of the IDL dictionary type desiredType and all
    // of desiredType's inherited dictionaries, in order from least to most derived.
    // Step 10: For each dictionary dictionary in dictionaries: For each dictionary member member
    // declared on dictionary, in order: If member is of the type BufferSource and is present: Set
    // the dictionary member on normalizedAlgorithm with key name key to the result of getting a
    // copy of the bytes held by idlValue, replacing the current value. If member is of the type
    // HashAlgorithmIdentifier: Set the dictionary member on normalizedAlgorithm with key name key
    // to the result of normalizing an algorithm, with the alg set to idlValue and the op set to
    // "digest".
    // Step 11: Return normalizedAlgorithm.
    // We don't read the name a second time in step 6, so the structs for the dictionary types don't
    // extend `Algorithm`. The web platform tests need that: they have a `name` getter that throws
    // when it is called again.
    let aes = AesMode::ALL
        .into_iter()
        .find(|mode| mode.name().eq_ignore_ascii_case(&name));
    if let Some(mode) = aes {
        if let Some(normalized) = aes::normalize(scope, operation, mode, object)? {
            return Ok(normalized);
        }
    }
    let rsa = RsaScheme::ALL
        .into_iter()
        .find(|scheme| scheme.name().eq_ignore_ascii_case(&name));
    if let Some(scheme) = rsa {
        if let Some(normalized) = rsa::normalize(scope, operation, scheme, object)? {
            return Ok(normalized);
        }
    }
    let ec = EcScheme::ALL
        .into_iter()
        .find(|scheme| scheme.name().eq_ignore_ascii_case(&name));
    if let Some(scheme) = ec {
        if let Some(normalized) = ec::normalize(scope, operation, scheme, object)? {
            return Ok(normalized);
        }
    }
    let is_ed25519 = name.eq_ignore_ascii_case(ED25519);
    let is_x25519 = name.eq_ignore_ascii_case(X25519);
    let is_hmac = name.eq_ignore_ascii_case(HMAC);
    let is_hkdf = name.eq_ignore_ascii_case(HKDF);
    let is_pbkdf2 = name.eq_ignore_ascii_case(PBKDF2);
    match operation {
        Operation::Digest => {
            let hash = Hash::ALL
                .into_iter()
                .find(|hash| hash.name().eq_ignore_ascii_case(&name));
            if let Some(hash) = hash {
                return Ok(NormalizedAlgorithm::Digest(hash));
            }
        }
        Operation::Sign | Operation::Verify if is_hmac => {
            return Ok(NormalizedAlgorithm::Sign(SignParams::Hmac));
        }
        Operation::Sign | Operation::Verify if is_ed25519 => {
            return Ok(NormalizedAlgorithm::Sign(SignParams::Ed25519));
        }
        Operation::GenerateKey | Operation::ImportKey if is_ed25519 => {
            return Ok(NormalizedAlgorithm::Key(KeyParams::Ed25519));
        }
        Operation::GenerateKey | Operation::ImportKey if is_x25519 => {
            return Ok(NormalizedAlgorithm::Key(KeyParams::X25519));
        }
        Operation::DeriveBits if is_x25519 => {
            let params = okp::normalize_agreement(scope, X25519, object)?;
            return Ok(NormalizedAlgorithm::Derive(params));
        }
        Operation::GenerateKey | Operation::ImportKey | Operation::GetKeyLength if is_hmac => {
            let value = object.to_jsval_throwing(scope)?;
            let params = HmacKeyParams::from_jsval_throwing(scope, value, ())?;
            return Ok(NormalizedAlgorithm::Key(KeyParams::Hmac {
                hash: normalize_hash(scope, &params.hash)?,
                length: params.length.map(|length| length.0),
            }));
        }
        Operation::ImportKey | Operation::GetKeyLength if is_hkdf => {
            return Ok(NormalizedAlgorithm::Key(KeyParams::Hkdf));
        }
        Operation::ImportKey | Operation::GetKeyLength if is_pbkdf2 => {
            return Ok(NormalizedAlgorithm::Key(KeyParams::Pbkdf2));
        }
        Operation::DeriveBits if is_hkdf => {
            let value = object.to_jsval_throwing(scope)?;
            let params = HkdfParams::from_jsval_throwing(scope, value, ())?;
            return Ok(NormalizedAlgorithm::Derive(DeriveParams::Hkdf {
                hash: normalize_hash(scope, &params.hash)?,
                salt: params.salt.copy(scope)?,
                info: params.info.copy(scope)?,
            }));
        }
        Operation::DeriveBits if is_pbkdf2 => {
            let value = object.to_jsval_throwing(scope)?;
            let params = Pbkdf2Params::from_jsval_throwing(scope, value, ())?;
            return Ok(NormalizedAlgorithm::Derive(DeriveParams::Pbkdf2 {
                salt: params.salt.copy(scope)?,
                iterations: params.iterations.0,
                hash: normalize_hash(scope, &params.hash)?,
            }));
        }
        _ => {}
    }
    // Step 5 (otherwise): Return a new NotSupportedError and terminate this algorithm.
    Err(unrecognized(scope))
}

/// Normalize `algorithm` for the `digest` operation.
fn normalize_hash(
    scope: &Scope<'_>,
    algorithm: &AlgorithmIdentifier<'_>,
) -> Result<Hash, ExnThrown> {
    match normalize_algorithm(scope, Operation::Digest, algorithm)? {
        NormalizedAlgorithm::Digest(hash) => Ok(hash),
        _ => Err(unrecognized(scope)),
    }
}

/// Normalize `algorithm` for generating or importing a key, or for getting its length.
fn normalize_key_algorithm(
    scope: &Scope<'_>,
    operation: Operation,
    algorithm: &AlgorithmIdentifier<'_>,
) -> Result<KeyParams, ExnThrown> {
    match normalize_algorithm(scope, operation, algorithm)? {
        NormalizedAlgorithm::Key(params) => Ok(params),
        _ => Err(unrecognized(scope)),
    }
}

/// Normalize `algorithm` for `operation`, which encrypts, decrypts, wraps or unwraps.
fn normalize_cipher_algorithm(
    scope: &Scope<'_>,
    operation: Operation,
    algorithm: &AlgorithmIdentifier<'_>,
) -> Result<CipherParams, ExnThrown> {
    match normalize_algorithm(scope, operation, algorithm)? {
        NormalizedAlgorithm::Cipher(params) => Ok(params),
        _ => Err(unrecognized(scope)),
    }
}

/// Normalize `algorithm` for `operation`, which signs or verifies.
fn normalize_sign_algorithm(
    scope: &Scope<'_>,
    operation: Operation,
    algorithm: &AlgorithmIdentifier<'_>,
) -> Result<SignParams, ExnThrown> {
    match normalize_algorithm(scope, operation, algorithm)? {
        NormalizedAlgorithm::Sign(params) => Ok(params),
        _ => Err(unrecognized(scope)),
    }
}

/// Normalize `algorithm` for deriving bits.
fn normalize_derive_algorithm(
    scope: &Scope<'_>,
    algorithm: &AlgorithmIdentifier<'_>,
) -> Result<DeriveParams, ExnThrown> {
    match normalize_algorithm(scope, Operation::DeriveBits, algorithm)? {
        NormalizedAlgorithm::Derive(params) => Ok(params),
        _ => Err(unrecognized(scope)),
    }
}

/// Throw a `DOMException` named `name`.
fn throw(scope: &Scope<'_>, name: &'static str, message: &str) -> ExnThrown {
    DOMExceptionError::new(name, message).throw(scope)
}

fn not_supported(scope: &Scope<'_>, message: &str) -> ExnThrown {
    throw(scope, "NotSupportedError", message)
}

/// Throw the `NotSupportedError` for an algorithm that isn't registered for an operation.
fn unrecognized(scope: &Scope<'_>) -> ExnThrown {
    not_supported(scope, "Unrecognized algorithm name")
}

fn operation_error(scope: &Scope<'_>, message: &str) -> ExnThrown {
    throw(scope, "OperationError", message)
}

fn data_error(scope: &Scope<'_>, message: &str) -> ExnThrown {
    throw(scope, "DataError", message)
}

/// A `BufferSource` argument.
struct BufferSource<'s>(Object<'s>);

impl<'s, 'v> FromJSVal<'s, 'v> for BufferSource<'s> {
    type Config = ();

    fn from_jsval(
        scope: &'s Scope<'_>,
        value: HandleValue<'v>,
        _config: (),
    ) -> Result<Self, ConversionError> {
        Object::from_raw_value(scope, *value)
            .ok()
            .filter(|object| js::typedarray::is_buffer_source(*object))
            .map(BufferSource)
            .ok_or_else(|| {
                ConversionError::Failure(
                    c"The value must be an ArrayBuffer, TypedArray or DataView".into(),
                )
            })
    }
}

impl BufferSource<'_> {
    /// <https://webidl.spec.whatwg.org/#dfn-get-buffer-source-copy>. Reports out of memory if the
    /// copy can't be allocated.
    fn copy(&self, scope: &Scope<'_>) -> Result<Vec<u8>, ExnThrown> {
        let copy = js::typedarray::copy_buffer_source_bytes(scope, self.0)?;
        Ok(copy.expect("a `BufferSource` holds a buffer source"))
    }
}

/// The `keyData` argument of `importKey`.
enum KeyData<'s> {
    Bytes(BufferSource<'s>),
    Jwk(Box<JsonWebKey>),
}

impl<'s, 'v> FromJSVal<'s, 'v> for KeyData<'s> {
    type Config = ();

    fn from_jsval(
        scope: &'s Scope<'_>,
        value: HandleValue<'v>,
        _config: (),
    ) -> Result<Self, ConversionError> {
        if let Ok(bytes) = BufferSource::from_jsval(scope, value, ()) {
            return Ok(KeyData::Bytes(bytes));
        }
        let jwk = JsonWebKey::from_jsval(scope, value, ())?;
        Ok(KeyData::Jwk(Box::new(jwk)))
    }
}

/// The key data that an import key operation gets.
enum ImportData {
    /// The key data of each format except `jwk`.
    Bytes(Vec<u8>),
    Jwk(Box<JsonWebKey>),
}

/// A promise resolved with a new `ArrayBuffer` of `bytes`.
fn resolve_buffer<'s>(scope: &'s Scope<'_>, bytes: &[u8]) -> Result<Promise<'s>, ExnThrown> {
    let buffer = ArrayBuffer::with_data(scope, bytes)?;
    let value = scope.root_value(buffer.as_value());
    Promise::new_resolved_with_value(scope, value)
}

/// The authentication code of `message` with `key`.
///
/// <https://w3c.github.io/webcrypto/#hmac-operations-sign>
fn authentication_code(
    scope: &Scope<'_>,
    key: CryptoKey<'_>,
    message: &[u8],
) -> Result<Vec<u8>, ExnThrown> {
    // Step 1: Let mac be the result of performing the HMAC function described in Section 2 of
    // [NIST-SP800-224] using the key represented by the [[handle]] internal slot of key, the hash
    // function identified by the hash attribute of the [[algorithm]] internal slot of key and
    // message as the message M.
    // Step 2: Return mac.
    let key_algorithm = key.data().key_algorithm;
    let mac = match key_algorithm {
        KeyAlgorithm::Hmac { hash, .. } => hmac(hash.name(), &key.secret_bytes()),
        _ => None,
    };
    let mut mac = mac.ok_or_else(|| not_supported(scope, "Unsupported hash"))?;
    mac.update(message);
    Ok(mac.finalize())
}

/// The digest of `message` with `hash`.
fn hash_message(hash: Hash, message: &[u8]) -> Box<[u8]> {
    let mut hasher = hasher(hash.name()).expect("every `Hash` is supported");
    hasher.update(message);
    hasher.finalize()
}

/// The sign operation of `params` on `message` with `key`, whose algorithm is the one of `params`.
fn sign(
    scope: &Scope<'_>,
    params: &SignParams,
    key: CryptoKey<'_>,
    message: &[u8],
) -> Result<Vec<u8>, ExnThrown> {
    match params {
        SignParams::Hmac => authentication_code(scope, key, message),
        SignParams::RsaPkcs1 => rsa::sign(scope, None, key, message),
        SignParams::RsaPss { salt_length } => rsa::sign(scope, Some(*salt_length), key, message),
        SignParams::Ecdsa { hash } => ec::sign(scope, *hash, key, message),
        SignParams::Ed25519 => okp::sign(scope, key, message),
    }
}

/// The verify operation of `params` on `signature` and `message` with `key`, whose algorithm is the
/// one of `params`.
fn verify(
    scope: &Scope<'_>,
    params: &SignParams,
    key: CryptoKey<'_>,
    message: &[u8],
    signature: &[u8],
) -> Result<bool, ExnThrown> {
    match params {
        SignParams::Hmac => {
            let mac = authentication_code(scope, key, message)?;
            Ok(constant_time_eq(&mac, signature))
        }
        SignParams::RsaPkcs1 => rsa::verify(scope, None, key, message, signature),
        SignParams::RsaPss { salt_length } => {
            rsa::verify(scope, Some(*salt_length), key, message, signature)
        }
        SignParams::Ecdsa { hash } => ec::verify(scope, *hash, key, message, signature),
        SignParams::Ed25519 => okp::verify(scope, key, message, signature),
    }
}

/// Throw an `InvalidAccessError` unless `key` is a key of the algorithm `name` that can be used for
/// `usage`.
fn check_usage(
    scope: &Scope<'_>,
    key: CryptoKey<'_>,
    name: &str,
    usage: KeyUsage,
) -> Result<(), ExnThrown> {
    if key.data().key_algorithm.name() != name {
        return Err(throw(scope, "InvalidAccessError", "Key algorithm mismatch"));
    }
    if key.allows(usage) {
        return Ok(());
    }
    let message = format!("Unable to use this key to {usage}");
    Err(throw(scope, "InvalidAccessError", &message))
}

/// Throw a `SyntaxError` for a usage that an HMAC key doesn't have.
fn check_hmac_usages(scope: &Scope<'_>, usages: &[KeyUsage]) -> Result<(), ExnThrown> {
    let supported = |usage: &KeyUsage| matches!(usage, KeyUsage::Sign | KeyUsage::Verify);
    if usages.iter().all(supported) {
        return Ok(());
    }
    Err(throw(
        scope,
        "SyntaxError",
        "Unsupported key usage for an HMAC key",
    ))
}

/// <https://w3c.github.io/webcrypto/#hmac-operations-generate-key>
fn generate_hmac_key<'s>(
    scope: &'s Scope<'_>,
    hash: Hash,
    length: Option<u32>,
    extractable: bool,
    usages: Vec<KeyUsage>,
) -> Result<CryptoKey<'s>, ExnThrown> {
    // Step 1: If usages contains an entry which is not "sign" or "verify", then throw a
    // SyntaxError.
    check_hmac_usages(scope, &usages)?;
    // Step 2: If the length member of normalizedAlgorithm is not present: Let length be the block
    // size in bits of the hash function identified by the hash member of normalizedAlgorithm.
    // Otherwise, if the length member of normalizedAlgorithm is non-zero: Let length be equal to
    // the length member of normalizedAlgorithm. Otherwise: throw an OperationError.
    let length = length.unwrap_or(hash.block_bits());
    if length == 0 {
        return Err(operation_error(scope, "Zero-length key"));
    }
    // Step 3: Generate a key of length length bits.
    // Step 4: If the key generation step fails, then throw an OperationError.
    let size = length.div_ceil(8) as usize;
    let mut bytes = js::typedarray::try_zeroed(size)
        .ok_or_else(|| operation_error(scope, "The key is too large"))?;
    platform::random::fill(&mut bytes);
    // Step 5: Let key be a new CryptoKey object representing the generated key.
    // Step 6: Let algorithm be a new HmacKeyAlgorithm.
    // Step 7: Set the name attribute of algorithm to "HMAC".
    // Step 8: Set the length attribute of algorithm to length.
    // Step 9: Let hash be a new KeyAlgorithm.
    // Step 10: Set the name attribute of hash to equal the name member of the hash member of
    // normalizedAlgorithm.
    // Step 11: Set the hash attribute of algorithm to hash.
    // Step 12: Set the [[type]] internal slot of key to "secret".
    // Step 13: Set the [[algorithm]] internal slot of key to algorithm.
    // Step 14: Set the [[extractable]] internal slot of key to be extractable.
    // Step 15: Set the [[usages]] internal slot of key to be the normalized value of usages.
    // Step 16: Return key.
    let algorithm = KeyAlgorithm::Hmac { hash, length };
    CryptoKey::create_secret(scope, algorithm, bytes, extractable, usages)
}

/// The bytes of the secret key `jwk`. Throws a `DataError` if its `kty` isn't `oct` or its `k` is
/// missing or invalid.
fn jwk_octets(scope: &Scope<'_>, jwk: &JsonWebKey) -> Result<Vec<u8>, ExnThrown> {
    if jwk.kty.as_deref() != Some("oct") {
        return Err(data_error(scope, "Invalid JWK \"kty\" Parameter"));
    }
    jwk_member(scope, jwk.k.as_deref(), "k")
}

/// The bytes of `value`, the member `name` of a JSON Web Key. Throws a `DataError` if it is missing
/// or isn't base64url without padding.
fn jwk_member(scope: &Scope<'_>, value: Option<&str>, name: &str) -> Result<Vec<u8>, ExnThrown> {
    let value = value.ok_or_else(|| data_error(scope, "Invalid keyData"))?;
    decode_base64url(value).ok_or_else(|| {
        let message = format!("Invalid JWK \"{name}\" Parameter");
        data_error(scope, &message)
    })
}

/// Throw a `DataError` if `jwk` has an `alg` other than `alg`.
fn check_jwk_alg(scope: &Scope<'_>, jwk: &JsonWebKey, alg: &str) -> Result<(), ExnThrown> {
    if jwk.alg.as_deref().is_none_or(|given| given == alg) {
        return Ok(());
    }
    let message = "JWK \"alg\" does not match the requested algorithm";
    Err(data_error(scope, message))
}

/// Throw a `DataError` if `jwk` has a `use` other than `key_use` for a key with `usages`, if its
/// `key_ops` has duplicates or lacks one of `usages`, or if its `ext` is false for a key that is
/// `extractable`.
fn check_jwk_members(
    scope: &Scope<'_>,
    jwk: &JsonWebKey,
    key_use: &str,
    extractable: bool,
    usages: &[KeyUsage],
) -> Result<(), ExnThrown> {
    if !usages.is_empty() && jwk.key_use.as_deref().is_some_and(|given| given != key_use) {
        return Err(data_error(scope, "Invalid JWK \"use\" Parameter"));
    }
    if let Some(key_ops) = &jwk.key_ops {
        let mut unique: Vec<&String> = key_ops.iter().collect();
        unique.sort_unstable();
        unique.dedup();
        let allowed = |usage: &KeyUsage| key_ops.iter().any(|op| op == usage.as_str());
        if unique.len() != key_ops.len() || !usages.iter().all(allowed) {
            return Err(data_error(scope, "Invalid JWK \"key_ops\" Parameter"));
        }
    }
    if jwk.ext == Some(false) && extractable {
        let message = "JWK \"ext\" Parameter and extractable mismatch";
        return Err(data_error(scope, message));
    }
    Ok(())
}

/// The bytes of `text`, or `None` if it isn't base64url without padding.
fn decode_base64url(text: &str) -> Option<Vec<u8>> {
    let valid = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
    if !text.bytes().all(valid) {
        return None;
    }
    let standard = text.replace('-', "+").replace('_', "/");
    crate::base64::forgiving_base64_decode(&standard).ok()
}

/// <https://w3c.github.io/webcrypto/#hmac-operations-import-key>
fn import_hmac_key<'s>(
    scope: &'s Scope<'_>,
    (hash, requested_length): (Hash, Option<u32>),
    format: KeyFormat,
    key_data: ImportData,
    extractable: bool,
    usages: Vec<KeyUsage>,
) -> Result<CryptoKey<'s>, ExnThrown> {
    // Step 1: If the length member of normalizedAlgorithm is present and is zero, then throw a
    // DataError.
    if requested_length == Some(0) {
        return Err(data_error(scope, "HmacImportParams.length cannot be 0"));
    }
    // Step 2: Let keyData be the key data to be imported.
    // Step 3: If usages contains an entry which is not "sign" or "verify", then throw a
    // SyntaxError.
    check_hmac_usages(scope, &usages)?;
    // Step 4: Let hash be a new KeyAlgorithm.
    let data = match (format, key_data) {
        // Step 5: If format is "raw":
        // Step 5.1: Let data be keyData.
        // Step 5.2: Set hash to equal the hash member of normalizedAlgorithm.
        (KeyFormat::Raw, ImportData::Bytes(bytes)) => bytes,
        // If format is "jwk":
        // Step 5.1: If keyData is a JsonWebKey dictionary: Let jwk equal keyData. Otherwise: Throw
        // a DataError.
        (KeyFormat::Jwk, ImportData::Jwk(jwk)) => {
            // Step 5.2: If the kty field of jwk is not "oct", then throw a DataError.
            // Step 5.3: If jwk does not meet the requirements of Section 6.4 of JSON Web Algorithms
            // [JWA], then throw a DataError.
            // Step 5.4: Let data be the byte sequence obtained by decoding the k field of jwk.
            let data = jwk_octets(scope, &jwk)?;
            // Step 5.5: Set the hash to equal the hash member of normalizedAlgorithm.
            // Step 5.6: If the alg field of jwk is present and is not the one of hash, then throw a
            // DataError.
            check_jwk_alg(scope, &jwk, hash.jwk_alg())?;
            // Step 5.7: If usages is non-empty and the use field of jwk is present and is not
            // "sig", then throw a DataError.
            // Step 5.8: If the key_ops field of jwk is present, and is invalid according to the
            // requirements of JSON Web Key [JWK] or does not contain all of the specified usages
            // values, then throw a DataError.
            // Step 5.9: If the ext field of jwk is present and has the value false and extractable
            // is true, then throw a DataError.
            check_jwk_members(scope, &jwk, "sig", extractable, &usages)?;
            data
        }
        // Otherwise: throw a NotSupportedError.
        _ => {
            let message = format!("Unable to import HMAC using {format} format");
            return Err(not_supported(scope, &message));
        }
    };
    // Step 6: Let length be the length in bits of data.
    let Some(mut length) = data
        .len()
        .checked_mul(8)
        .and_then(|bits| u32::try_from(bits).ok())
    else {
        return Err(data_error(scope, "The key is too large"));
    };
    // Step 7: If length is zero then throw a DataError.
    if length == 0 {
        return Err(data_error(scope, "Zero-length key is not supported"));
    }
    // Step 8: If the length member of normalizedAlgorithm is present: If the length member of
    // normalizedAlgorithm is greater than length: throw a DataError. If the length member of
    // normalizedAlgorithm, is less than or equal to length minus eight: throw a DataError.
    // Otherwise: Set length equal to the length member of normalizedAlgorithm.
    if let Some(requested) = requested_length {
        if requested > length || requested <= length - 8 {
            return Err(data_error(scope, "Invalid key length"));
        }
        length = requested;
    }
    // Step 9: Let key be a new CryptoKey object representing an HMAC key with the first length bits
    // of data.
    // Step 10: Set the [[type]] internal slot of key to "secret".
    // Step 11: Let algorithm be a new HmacKeyAlgorithm.
    // Step 12: Set the name attribute of algorithm to "HMAC".
    // Step 13: Set the length attribute of algorithm to length.
    // Step 14: Set the hash attribute of algorithm to hash.
    // Step 15: Set the [[algorithm]] internal slot of key to algorithm.
    // Step 16: Return key.
    let algorithm = KeyAlgorithm::Hmac { hash, length };
    CryptoKey::create_secret(scope, algorithm, data, extractable, usages)
}

/// Import a key of HKDF or PBKDF2, which is `algorithm`.
///
/// <https://w3c.github.io/webcrypto/#pbkdf2-operations-import-key>. The operation of HKDF differs
/// only in the algorithm's name.
fn import_derivation_key<'s>(
    scope: &'s Scope<'_>,
    algorithm: KeyAlgorithm,
    format: KeyFormat,
    key_data: ImportData,
    extractable: bool,
    usages: Vec<KeyUsage>,
) -> Result<CryptoKey<'s>, ExnThrown> {
    let name = algorithm.name();
    // Step 1: If format is not "raw", throw a NotSupportedError
    let (KeyFormat::Raw, ImportData::Bytes(bytes)) = (format, key_data) else {
        let message = format!("Unable to import {name} using {format} format");
        return Err(not_supported(scope, &message));
    };
    // Step 2: If usages contains a value that is not "deriveKey" or "deriveBits", then throw a
    // SyntaxError.
    let supported = |usage: &KeyUsage| matches!(usage, KeyUsage::DeriveKey | KeyUsage::DeriveBits);
    if !usages.iter().all(supported) {
        let message = format!("Unsupported key usage for a {name} key");
        return Err(throw(scope, "SyntaxError", &message));
    }
    // Step 3: If extractable is not false, then throw a SyntaxError.
    if extractable {
        let message = format!("{name} keys are not extractable");
        return Err(throw(scope, "SyntaxError", &message));
    }
    // Step 4: Let key be a new CryptoKey representing keyData.
    // Step 5: Set the [[type]] internal slot of key to "secret".
    // Step 6: Let algorithm be a new KeyAlgorithm object.
    // Step 7: Set the name attribute of algorithm to "PBKDF2".
    // Step 8: Set the [[algorithm]] internal slot of key to algorithm.
    // Step 9: Return key.
    CryptoKey::create_secret(scope, algorithm, bytes, extractable, usages)
}

/// Perform the import key operation of `params`, and throw a `SyntaxError` if `usages` is empty and
/// the key is a secret or private key. These are the steps that `importKey`, `deriveKey` and
/// `unwrapKey` share.
fn import_key<'s>(
    scope: &'s Scope<'_>,
    params: KeyParams,
    format: KeyFormat,
    key_data: ImportData,
    extractable: bool,
    usages: Vec<KeyUsage>,
) -> Result<CryptoKey<'s>, ExnThrown> {
    let usages_empty = usages.is_empty();
    let key = match params {
        KeyParams::Aes { mode, .. } => {
            aes::import_key(scope, mode, format, key_data, extractable, usages)?
        }
        KeyParams::Hmac { hash, length } => {
            import_hmac_key(scope, (hash, length), format, key_data, extractable, usages)?
        }
        KeyParams::Hkdf => {
            let algorithm = KeyAlgorithm::Hkdf;
            import_derivation_key(scope, algorithm, format, key_data, extractable, usages)?
        }
        KeyParams::Pbkdf2 => {
            let algorithm = KeyAlgorithm::Pbkdf2;
            import_derivation_key(scope, algorithm, format, key_data, extractable, usages)?
        }
        KeyParams::Rsa { scheme, hash, .. } => {
            rsa::import_key(scope, (scheme, hash), format, key_data, extractable, usages)?
        }
        KeyParams::Ec { scheme, curve } => ec::import_key(
            scope,
            (scheme, curve),
            format,
            key_data,
            extractable,
            usages,
        )?,
        KeyParams::Ed25519 => {
            let algorithm = KeyAlgorithm::Ed25519;
            okp::import_key(scope, algorithm, format, key_data, extractable, usages)?
        }
        KeyParams::X25519 => {
            let algorithm = KeyAlgorithm::X25519;
            okp::import_key(scope, algorithm, format, key_data, extractable, usages)?
        }
    };
    if usages_empty && key.public_key().is_none() {
        return Err(empty_import_usages(scope, key.private_key().is_some()));
    }
    Ok(key)
}

/// The length in bits of a key that is derived for `params`, or `None` for null.
fn key_length(scope: &Scope<'_>, params: &KeyParams) -> Result<Option<u32>, ExnThrown> {
    match params {
        KeyParams::Aes { length, .. } => {
            aes::key_length(scope, *length).map(|length| Some(length.into()))
        }
        // <https://w3c.github.io/webcrypto/#hmac-operations-get-key-length>
        // Step 1: If the length member of normalizedDerivedKeyAlgorithm is not present: Let length
        // be the block size in bits of the hash function identified by the hash member of
        // normalizedDerivedKeyAlgorithm as specified by Table 2 of [NIST-SP800-224], or 512 for
        // SHA-1. Otherwise, if the length member of normalizedDerivedKeyAlgorithm is non-zero: Let
        // length be equal to the length member of normalizedDerivedKeyAlgorithm. Otherwise: throw a
        // TypeError.
        KeyParams::Hmac {
            length: Some(0), ..
        } => Err(TypeError("Zero-length key".into()).throw(scope)),
        // Step 2: Return length.
        KeyParams::Hmac { hash, length } => Ok(Some(length.unwrap_or(hash.block_bits()))),
        // <https://w3c.github.io/webcrypto/#hkdf-operations-get-key-length> and
        // <https://w3c.github.io/webcrypto/#pbkdf2-operations-get-key-length>
        // Step 1: Return null.
        KeyParams::Hkdf | KeyParams::Pbkdf2 => Ok(None),
        // `normalize_algorithm` rejects the algorithms that have no get key length operation.
        KeyParams::Rsa { .. } | KeyParams::Ec { .. } | KeyParams::Ed25519 | KeyParams::X25519 => {
            Err(unrecognized(scope))
        }
    }
}

/// The derive bits operation of `params`: `length` bits derived from `key`, whose algorithm is the
/// one of `params`. The derivation runs on the JS thread.
fn derive_bits(
    scope: &Scope<'_>,
    params: &DeriveParams,
    key: CryptoKey<'_>,
    length: Option<u32>,
) -> Result<Vec<u8>, ExnThrown> {
    if let DeriveParams::Agreement {
        public_algorithm,
        public,
        ..
    } = params
    {
        return okp::derive_bits(scope, *public_algorithm, public.as_deref(), key, length);
    }
    // Step 1: If length is null or is not a multiple of 8, then throw an OperationError.
    let length = length.ok_or_else(|| operation_error(scope, "length cannot be null"))?;
    if !length.is_multiple_of(8) {
        return Err(operation_error(scope, "length must be a multiple of 8"));
    }
    let output = || {
        js::typedarray::try_zeroed(length as usize / 8)
            .ok_or_else(|| operation_error(scope, "length is too large"))
    };
    match params {
        // <https://w3c.github.io/webcrypto/#hkdf-operations-derive-bits>
        DeriveParams::Hkdf { hash, salt, info } => {
            // Step 2: Let hashLength be the length in bits of the output of the hash function
            // identified by the hash member of normalizedAlgorithm.
            // Step 3: If length is greater than 255 * hashLength, then throw an OperationError.
            if length > 255 * hash.output_bits() {
                let message = "length exceeds the maximum derived bit length";
                return Err(operation_error(scope, message));
            }
            // Step 4: Let keyDerivationKey be the secret represented by the [[handle]] internal
            // slot of key.
            // Step 5: Let result be the result of performing the HKDF extract and then the HKDF
            // expand step described in Section 2 of [RFC5869] using: the hash member of
            // normalizedAlgorithm as Hash, keyDerivationKey as the input keying material, IKM, the
            // salt member of normalizedAlgorithm as salt, the info member of normalizedAlgorithm as
            // info, length divided by 8 as the value of L,
            let mut result = output()?;
            let derived = hkdf(hash.name(), &key.secret_bytes(), salt, info, &mut result);
            // Step 6: If the key derivation operation fails, then throw an OperationError.
            derived.ok_or_else(|| operation_error(scope, "Deriving bits failed"))?;
            // Step 7: Return result.
            Ok(result)
        }
        // <https://w3c.github.io/webcrypto/#pbkdf2-operations-derive-bits>
        DeriveParams::Pbkdf2 {
            salt,
            iterations,
            hash,
        } => {
            // Step 2: If the iterations member of normalizedAlgorithm is zero, then throw an
            // OperationError.
            if *iterations == 0 {
                return Err(operation_error(scope, "iterations cannot be zero"));
            }
            // Step 3: If length is zero, return an empty byte sequence.
            if length == 0 {
                return Ok(Vec::new());
            }
            // Step 4: Let prf be the HMAC function described in Section 2 of [NIST-SP800-224] using
            // the hash function described by the hash member of normalizedAlgorithm.
            // Step 5: Let result be the result of performing the PBKDF2 operation defined in
            // Section 5.2 of [RFC8018] using prf as the pseudo-random function, PRF, the password
            // represented by the [[handle]] internal slot of key as the password, P, the salt
            // attribute of normalizedAlgorithm as the salt, S, the value of the iterations
            // attribute of normalizedAlgorithm as the iteration count, c, and length divided by 8
            // as the intended key length, dkLen.
            let mut result = output()?;
            let derived = pbkdf2(
                hash.name(),
                &key.secret_bytes(),
                salt,
                *iterations,
                &mut result,
            );
            // Step 6: If the key derivation operation fails, then throw an OperationError.
            derived.ok_or_else(|| operation_error(scope, "Deriving bits failed"))?;
            // Step 7: Return result.
            Ok(result)
        }
        DeriveParams::Agreement { .. } => Err(unrecognized(scope)),
    }
}

/// The result of an export key operation.
enum ExportedKey {
    /// The exported key in each format except `jwk`.
    Bytes(Vec<u8>),
    Jwk(ExportedJwk),
}

/// The JSON Web Key of an exported key.
struct ExportedJwk {
    key_ops: Vec<KeyUsage>,
    ext: bool,
    /// The other members. The values only contain ASCII characters that JSON doesn't escape.
    members: JwkMembers,
}

impl ExportedJwk {
    /// The JSON Web Key of `key` with `members`, and with the `key_ops` and `ext` of `key`.
    fn new(key: CryptoKey<'_>, members: JwkMembers) -> Self {
        ExportedJwk {
            key_ops: key.data().usages.clone(),
            ext: key.is_extractable(),
            members,
        }
    }

    /// The dictionary as a new JS object.
    fn to_object<'s>(&self, scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
        let flags = js::class_spec::JSPROP_ENUMERATE as u32;
        let jwk = Object::new_plain(scope)?;
        jwk.define_property(
            scope,
            c"key_ops",
            usages_array(scope, &self.key_ops)?,
            flags,
        )?;
        jwk.define_property(scope, c"ext", self.ext, flags)?;
        for (name, value) in &self.members {
            jwk.define_property(scope, name, value.as_str(), flags)?;
        }
        Ok(jwk)
    }

    /// The dictionary as `JSON.stringify` serializes it in a global object that content code didn't
    /// change, or `None` if the text can't be allocated.
    fn to_json(&self) -> Option<Vec<u8>> {
        let key_ops: Vec<String> = self
            .key_ops
            .iter()
            .map(|usage| format!("\"{usage}\""))
            .collect();
        let start = format!("{{\"key_ops\":[{}],\"ext\":{}", key_ops.join(","), self.ext);
        let mut json = start.into_bytes();
        for (name, value) in &self.members {
            let name = name.to_bytes();
            json.try_reserve(name.len() + value.len() + 7).ok()?;
            for part in [b",\"", name, b"\":\"", value.as_bytes(), b"\""] {
                json.extend_from_slice(part);
            }
        }
        json.push(b'}');
        Some(json)
    }
}

/// Throw a `NotSupportedError` if the algorithm of `key` doesn't support the export key operation,
/// and an `InvalidAccessError` if `key` isn't extractable.
fn check_exportable(scope: &Scope<'_>, key: CryptoKey<'_>) -> Result<(), ExnThrown> {
    let algorithm = key.data().key_algorithm;
    if matches!(algorithm, KeyAlgorithm::Hkdf | KeyAlgorithm::Pbkdf2) {
        let message = format!("{} key export is not supported", algorithm.name());
        return Err(not_supported(scope, &message));
    }
    if !key.is_extractable() {
        return Err(throw(scope, "InvalidAccessError", "key is not extractable"));
    }
    Ok(())
}

/// The JSON Web Key of the secret key `key`, with `alg`.
fn export_jwk(
    scope: &Scope<'_>,
    key: CryptoKey<'_>,
    alg: String,
) -> Result<ExportedJwk, ExnThrown> {
    let k = crate::base64::encode(&key.secret_bytes(), true);
    let k = k.ok_or_else(|| js::error::OutOfMemory.throw(scope))?;
    let members = vec![(c"alg", alg), (c"kty", "oct".into()), (c"k", k)];
    Ok(ExportedJwk::new(key, members))
}

/// <https://w3c.github.io/webcrypto/#hmac-operations-export-key>, for a key with `hash`.
fn export_hmac_key(
    scope: &Scope<'_>,
    hash: Hash,
    format: KeyFormat,
    key: CryptoKey<'_>,
) -> Result<ExportedKey, ExnThrown> {
    // Step 1: If the underlying cryptographic key material represented by the [[handle]] internal
    // slot of key cannot be accessed, then throw an OperationError.
    // (The key material is always accessible.)
    // Step 2: Let bits be the raw bits of the key represented by the [[handle]] internal slot of
    // key.
    // Step 3: Let data be a byte sequence containing bits.
    match format {
        // Step 4: If format is "raw": Let result be data.
        KeyFormat::Raw => Ok(ExportedKey::Bytes(key.copy_secret_bytes(scope)?)),
        // If format is "jwk":
        // Step 4.1: Let jwk be a new JsonWebKey dictionary.
        // Step 4.2: Set the kty attribute of jwk to the string "oct".
        // Step 4.3: Set the k attribute of jwk to be a string containing data, encoded according to
        // Section 6.4 of JSON Web Algorithms [JWA].
        // Step 4.4: Let algorithm be the [[algorithm]] internal slot of key.
        // Step 4.5: Let hash be the hash attribute of algorithm.
        // Step 4.6: Set the alg attribute of jwk to the string for the name attribute of hash.
        // Step 4.7: Set the key_ops attribute of jwk to equal the usages attribute of key.
        // Step 4.8: Set the ext attribute of jwk to equal the [[extractable]] internal slot of key.
        // Step 4.9: Let result be jwk.
        KeyFormat::Jwk => {
            let jwk = export_jwk(scope, key, hash.jwk_alg().into())?;
            Ok(ExportedKey::Jwk(jwk))
        }
        // Otherwise: throw a NotSupportedError.
        KeyFormat::Spki | KeyFormat::Pkcs8 => {
            let message = format!("Unable to export HMAC secret key using {format} format");
            Err(not_supported(scope, &message))
        }
    }
    // Step 5: Return result.
}

/// Perform the export key operation of the algorithm of `key`.
fn export_key(
    scope: &Scope<'_>,
    format: KeyFormat,
    key: CryptoKey<'_>,
) -> Result<ExportedKey, ExnThrown> {
    let algorithm = key.data().key_algorithm;
    match algorithm {
        KeyAlgorithm::Aes { mode, length } => aes::export_key(scope, mode, length, format, key),
        KeyAlgorithm::Hmac { hash, .. } => export_hmac_key(scope, hash, format, key),
        KeyAlgorithm::Hkdf | KeyAlgorithm::Pbkdf2 => Err(unrecognized(scope)),
        KeyAlgorithm::Rsa { .. }
        | KeyAlgorithm::Ec { .. }
        | KeyAlgorithm::Ed25519
        | KeyAlgorithm::X25519 => key_pair::export_key(scope, algorithm, format, key),
    }
}

/// <https://w3c.github.io/webcrypto/#concept-parse-a-jwk>
fn parse_jwk(scope: &Scope<'_>, data: &[u8]) -> Result<JsonWebKey, ExnThrown> {
    // Step 1: Let data be the sequence of bytes to be parsed.
    // Step 2: Let json be the Unicode string that results from interpreting data according to
    // UTF-8.
    // Step 3: Convert json to UTF-16.
    // Step 4: Let result be the object literal that results from executing the JSON.parse internal
    // function in the context of a new global object, with text argument set to a JavaScript String
    // containing json.
    // Step 5: Let key be the result of converting result to the IDL dictionary type of JsonWebKey.
    // Step 6: If the kty field of key is not defined, then throw a DataError.
    // Step 7: Return key.
    // Instead of a new global object, we remove the prototype of the result, so that the conversion
    // doesn't read members that content code added to `Object.prototype`. Every failure is a
    // `DataError`.
    let parse = || {
        let result = js::json::parse(scope, std::str::from_utf8(data).ok()?).ok()?;
        let object = Object::from_raw_value(scope, *result).ok()?;
        object.set_prototype(scope, HandleObject::null()).ok()?;
        JsonWebKey::from_jsval_throwing(scope, result, ()).ok()
    };
    match parse() {
        Some(key) if key.kty.is_some() => Ok(key),
        _ => {
            js::exception::clear(scope);
            Err(data_error(scope, "Invalid wrapped JWK key"))
        }
    }
}

/// Encrypt or wrap `data` with `key`, whose algorithm is the one of `params`.
fn encrypt(
    scope: &Scope<'_>,
    params: &CipherParams,
    key: CryptoKey<'_>,
    data: Vec<u8>,
) -> Result<Vec<u8>, ExnThrown> {
    match params {
        CipherParams::Aes(params) => aes::encrypt(scope, params, key, data),
        CipherParams::RsaOaep { label } => rsa::encrypt(scope, label, key, &data),
    }
}

/// Decrypt or unwrap `data` with `key`, whose algorithm is the one of `params`.
fn decrypt(
    scope: &Scope<'_>,
    params: &CipherParams,
    key: CryptoKey<'_>,
    data: Vec<u8>,
) -> Result<Vec<u8>, ExnThrown> {
    match params {
        CipherParams::Aes(params) => aes::decrypt(scope, params, key, data),
        CipherParams::RsaOaep { label } => rsa::decrypt(scope, label, key, &data),
    }
}

/// Import the key `material` as `importKey` does, for the JS values of its other arguments, and return
/// the new `CryptoKey`. A secret key is imported in the format `raw`.
pub fn import_key_material<'s>(
    scope: &'s Scope<'_>,
    material: KeyMaterial,
    algorithm: HandleValue<'_>,
    extractable: bool,
    usages: HandleValue<'_>,
) -> Result<CryptoKey<'s>, ExnThrown> {
    let algorithm = AlgorithmIdentifier::from_jsval_throwing(scope, algorithm, ())?;
    let params = normalize_key_algorithm(scope, Operation::ImportKey, &algorithm)?;
    let usages = Vec::<KeyUsage>::from_jsval_throwing(scope, usages, Default::default())?;
    let algorithm = match &params {
        KeyParams::Rsa { scheme, hash, .. } => Some(KeyAlgorithm::Rsa {
            scheme: *scheme,
            hash: *hash,
        }),
        KeyParams::Ec { scheme, curve } => Some(KeyAlgorithm::Ec {
            scheme: *scheme,
            curve: curve.ok_or_else(|| ec::unrecognized_curve(scope))?,
        }),
        KeyParams::Ed25519 => Some(KeyAlgorithm::Ed25519),
        KeyParams::X25519 => Some(KeyAlgorithm::X25519),
        KeyParams::Aes { .. } | KeyParams::Hmac { .. } | KeyParams::Hkdf | KeyParams::Pbkdf2 => {
            None
        }
    };
    match (algorithm, material) {
        (None, KeyMaterial::Secret(bytes)) => {
            let key_data = ImportData::Bytes(bytes);
            import_key(scope, params, KeyFormat::Raw, key_data, extractable, usages)
        }
        (Some(algorithm), material @ (KeyMaterial::Public(_) | KeyMaterial::Private(_))) => {
            let private = matches!(material, KeyMaterial::Private(_));
            key_pair::check_usages(scope, algorithm, private, &usages)?;
            let usages_empty = usages.is_empty();
            let key = key_pair::create_imported(scope, algorithm, material, extractable, usages)?;
            if private && usages_empty {
                return Err(empty_import_usages(scope, true));
            }
            Ok(key)
        }
        _ => Err(unrecognized(scope)),
    }
}

#[webidl_interface]
pub struct SubtleCrypto {}

#[webidl_methods]
impl SubtleCrypto {
    /// <https://w3c.github.io/webcrypto/#SubtleCrypto-method-encrypt>
    #[method]
    fn encrypt<'r>(
        &self,
        scope: &'r Scope<'_>,
        algorithm: AlgorithmIdentifier<'_>,
        key: CryptoKey<'_>,
        data: BufferSource<'_>,
    ) -> Result<Promise<'r>, ExnThrown> {
        // Step 1: Let algorithm and key be the algorithm and key parameters passed to the
        // encrypt() method, respectively.
        // Step 2: Let normalizedAlgorithm be the result of normalizing an algorithm, with alg set
        // to algorithm and op set to "encrypt".
        // Step 3: If an error occurred, return a Promise rejected with normalizedAlgorithm.
        let params = normalize_cipher_algorithm(scope, Operation::Encrypt, &algorithm)?;
        // Step 4: Let data be the result of getting a copy of the bytes held by the data parameter
        // passed to the encrypt() method.
        let data = data.copy(scope)?;
        // Step 5: Let realm be the relevant realm of this.
        // Step 6: Let promise be a new Promise.
        // Step 7: Return promise and perform the remaining steps in parallel.
        // Step 8: If the following steps or referenced procedures say to throw an error, queue a
        // global task on the crypto task source, given realm's global object, to reject promise
        // with the returned error; and then terminate the algorithm.
        // Step 9: If the name member of normalizedAlgorithm is not equal to the name attribute of
        // the [[algorithm]] internal slot of key then throw an InvalidAccessError.
        // Step 10: If the [[usages]] internal slot of key does not contain an entry that is
        // "encrypt", then throw an InvalidAccessError.
        check_usage(scope, key, params.name(), KeyUsage::Encrypt)?;
        // Step 11: Let ciphertext be the result of performing the encrypt operation specified by
        // normalizedAlgorithm using algorithm and key and with data as plaintext.
        let ciphertext = encrypt(scope, &params, key, data)?;
        // Step 12: Queue a global task on the crypto task source, given realm's global object, to
        // perform the remaining steps.
        // Step 13: Let result be the result of creating an ArrayBuffer in realm, containing
        // ciphertext.
        // Step 14: Resolve promise with result.
        resolve_buffer(scope, &ciphertext)
    }

    /// <https://w3c.github.io/webcrypto/#SubtleCrypto-method-decrypt>
    #[method]
    fn decrypt<'r>(
        &self,
        scope: &'r Scope<'_>,
        algorithm: AlgorithmIdentifier<'_>,
        key: CryptoKey<'_>,
        data: BufferSource<'_>,
    ) -> Result<Promise<'r>, ExnThrown> {
        // Step 1: Let algorithm and key be the algorithm and key parameters passed to the
        // decrypt() method, respectively.
        // Step 2: Let normalizedAlgorithm be the result of normalizing an algorithm, with alg set
        // to algorithm and op set to "decrypt".
        // Step 3: If an error occurred, return a Promise rejected with normalizedAlgorithm.
        let params = normalize_cipher_algorithm(scope, Operation::Decrypt, &algorithm)?;
        // Step 4: Let data be the result of getting a copy of the bytes held by the data parameter
        // passed to the decrypt() method.
        let data = data.copy(scope)?;
        // Step 5: Let realm be the relevant realm of this.
        // Step 6: Let promise be a new Promise.
        // Step 7: Return promise and perform the remaining steps in parallel.
        // Step 8: If the following steps or referenced procedures say to throw an error, queue a
        // global task on the crypto task source, given realm's global object, to reject promise
        // with the returned error; and then terminate the algorithm.
        // Step 9: If the name member of normalizedAlgorithm is not equal to the name attribute of
        // the [[algorithm]] internal slot of key then throw an InvalidAccessError.
        // Step 10: If the [[usages]] internal slot of key does not contain an entry that is
        // "decrypt", then throw an InvalidAccessError.
        check_usage(scope, key, params.name(), KeyUsage::Decrypt)?;
        // Step 11: Let plaintext be the result of performing the decrypt operation specified by
        // normalizedAlgorithm using key and algorithm and with data as ciphertext.
        let plaintext = decrypt(scope, &params, key, data)?;
        // Step 12: Queue a global task on the crypto task source, given realm's global object, to
        // perform the remaining steps.
        // Step 13: Let result be the result of creating an ArrayBuffer in realm, containing
        // plaintext.
        // Step 14: Resolve promise with result.
        resolve_buffer(scope, &plaintext)
    }

    /// <https://w3c.github.io/webcrypto/#SubtleCrypto-method-sign>
    #[method]
    fn sign<'r>(
        &self,
        scope: &'r Scope<'_>,
        algorithm: AlgorithmIdentifier<'_>,
        key: CryptoKey<'_>,
        data: BufferSource<'_>,
    ) -> Result<Promise<'r>, ExnThrown> {
        // Step 1: Let algorithm and key be the algorithm and key parameters passed to the sign()
        // method, respectively.
        // Step 2: Let normalizedAlgorithm be the result of normalizing an algorithm, with alg set
        // to algorithm and op set to "sign".
        // Step 3: If an error occurred, return a Promise rejected with normalizedAlgorithm.
        let params = normalize_sign_algorithm(scope, Operation::Sign, &algorithm)?;
        // Step 4: Let data be the result of getting a copy of the bytes held by the data parameter
        // passed to the sign() method.
        let data = data.copy(scope)?;
        // Step 5: Let realm be the relevant realm of this.
        // Step 6: Let promise be a new Promise.
        // Step 7: Return promise and perform the remaining steps in parallel.
        // Step 8: If the following steps or referenced procedures say to throw an error, queue a
        // global task on the crypto task source, given realm's global object, to reject promise
        // with the returned error; and then terminate the algorithm.
        // Step 9: If the name member of normalizedAlgorithm is not equal to the name attribute of
        // the [[algorithm]] internal slot of key then throw an InvalidAccessError.
        // Step 10: If the [[usages]] internal slot of key does not contain an entry that is "sign",
        // then throw an InvalidAccessError.
        check_usage(scope, key, params.name(), KeyUsage::Sign)?;
        // Step 11: Let signature be the result of performing the sign operation specified by
        // normalizedAlgorithm using key and algorithm and with data as message.
        let signature = sign(scope, &params, key, &data)?;
        // Step 12: Queue a global task on the crypto task source, given realm's global object, to
        // perform the remaining steps.
        // Step 13: Let result be the result of creating an ArrayBuffer in realm, containing
        // signature.
        // Step 14: Resolve promise with result.
        resolve_buffer(scope, &signature)
    }

    /// <https://w3c.github.io/webcrypto/#SubtleCrypto-method-verify>
    #[method]
    fn verify<'r>(
        &self,
        scope: &'r Scope<'_>,
        algorithm: AlgorithmIdentifier<'_>,
        key: CryptoKey<'_>,
        signature: BufferSource<'_>,
        data: BufferSource<'_>,
    ) -> Result<Promise<'r>, ExnThrown> {
        // Step 1: Let algorithm and key be the algorithm and key parameters passed to the verify()
        // method, respectively.
        // Step 2: Let normalizedAlgorithm be the result of normalizing an algorithm, with alg set
        // to algorithm and op set to "verify".
        // Step 3: If an error occurred, return a Promise rejected with normalizedAlgorithm.
        let params = normalize_sign_algorithm(scope, Operation::Verify, &algorithm)?;
        // Step 4: Let signature be the result of getting a copy of the bytes held by the signature
        // parameter passed to the verify() method.
        let signature = signature.copy(scope)?;
        // Step 5: Let data be the result of getting a copy of the bytes held by the data parameter
        // passed to the verify() method.
        let data = data.copy(scope)?;
        // Step 6: Let realm be the relevant realm of this.
        // Step 7: Let promise be a new Promise.
        // Step 8: Return promise and perform the remaining steps in parallel.
        // Step 9: If the following steps or referenced procedures say to throw an error, queue a
        // global task on the crypto task source, given realm's global object, to reject promise
        // with the returned error; and then terminate the algorithm.
        // Step 10: If the name member of normalizedAlgorithm is not equal to the name attribute of
        // the [[algorithm]] internal slot of key then throw an InvalidAccessError.
        // Step 11: If the [[usages]] internal slot of key does not contain an entry that is
        // "verify", then throw an InvalidAccessError.
        check_usage(scope, key, params.name(), KeyUsage::Verify)?;
        // Step 12: Let result be the result of performing the verify operation specified by
        // normalizedAlgorithm using key, algorithm and signature and with data as message.
        let result = verify(scope, &params, key, &data, &signature)?;
        // Step 13: Queue a global task on the crypto task source, given realm's global object, to
        // perform the remaining steps.
        // Step 14: Resolve promise with result.
        Promise::new_resolved_with_value(scope, result.to_jsval_throwing(scope)?)
    }

    /// <https://w3c.github.io/webcrypto/#SubtleCrypto-method-digest>
    #[method]
    fn digest<'r>(
        &self,
        scope: &'r Scope<'_>,
        algorithm: AlgorithmIdentifier<'_>,
        data: BufferSource<'_>,
    ) -> Result<Promise<'r>, ExnThrown> {
        // Step 1: Let algorithm be the algorithm parameter passed to the digest() method.
        // Step 2: Let normalizedAlgorithm be the result of normalizing an algorithm, with alg set
        // to algorithm and op set to "digest".
        // Step 3: If an error occurred, return a Promise rejected with normalizedAlgorithm.
        let hash = normalize_hash(scope, &algorithm)?;
        let mut hasher =
            hasher(hash.name()).ok_or_else(|| not_supported(scope, "Unsupported hash"))?;
        // Step 4: Let data be the result of getting a copy of the bytes held by the data parameter
        // passed to the digest() method.
        // (The bytes are hashed at once, so they aren't copied.)
        // Step 5: Let realm be the relevant realm of this.
        // Step 6: Let promise be a new Promise.
        // Step 7: Return promise and perform the remaining steps in parallel.
        // Step 8: If the following steps or referenced procedures say to throw an error, queue a
        // global task on the crypto task source, given realm's global object, to reject promise
        // with the returned error; and then terminate the algorithm.
        // Step 9: Let digest be the result of performing the digest operation specified by
        // normalizedAlgorithm using algorithm, with data as message.
        js::typedarray::with_buffer_source_bytes(data.0, |bytes| hasher.update(bytes));
        let digest = hasher.finalize();
        // Step 10: Queue a global task on the crypto task source, given realm's global object, to
        // perform the remaining steps.
        // Step 11: Let result be the result of creating an ArrayBuffer in realm, containing digest.
        // Step 12: Resolve promise with result.
        resolve_buffer(scope, &digest)
    }

    /// <https://w3c.github.io/webcrypto/#SubtleCrypto-method-generateKey>
    #[method]
    fn generate_key<'r>(
        &self,
        scope: &'r Scope<'_>,
        algorithm: AlgorithmIdentifier<'_>,
        extractable: bool,
        key_usages: Vec<KeyUsage>,
    ) -> Result<Promise<'r>, ExnThrown> {
        // Step 1: Let algorithm, extractable and usages be the algorithm, extractable and keyUsages
        // parameters passed to the generateKey() method, respectively.
        // Step 2: Let normalizedAlgorithm be the result of normalizing an algorithm, with alg set
        // to algorithm and op set to "generateKey".
        // Step 3: If an error occurred, return a Promise rejected with normalizedAlgorithm.
        let params = normalize_key_algorithm(scope, Operation::GenerateKey, &algorithm)?;
        // Step 4: Let realm be the relevant realm of this.
        // Step 5: Let promise be a new Promise.
        // Step 6: Return promise and perform the remaining steps in parallel.
        // Step 7: If the following steps or referenced procedures say to throw an error, queue a
        // global task on the crypto task source, given realm's global object, to reject promise
        // with the returned error; and then terminate the algorithm.
        // Step 8: Let result be the result of performing the generate key operation specified by
        // normalizedAlgorithm using algorithm, extractable and usages.
        let usages_empty = key_usages.is_empty();
        let result = match params {
            KeyParams::Aes { mode, length } => {
                *aes::generate_key(scope, mode, length, extractable, key_usages)?
            }
            KeyParams::Hmac { hash, length } => {
                *generate_hmac_key(scope, hash, length, extractable, key_usages)?
            }
            KeyParams::Rsa {
                scheme,
                hash,
                generation: Some(params),
            } => {
                let algorithm = KeyAlgorithm::Rsa { scheme, hash };
                rsa::generate_key(scope, algorithm, params, extractable, key_usages)?
            }
            KeyParams::Ec { scheme, curve } => {
                ec::generate_key(scope, scheme, curve, extractable, key_usages)?
            }
            KeyParams::Ed25519 => {
                okp::generate_key(scope, KeyAlgorithm::Ed25519, extractable, key_usages)?
            }
            KeyParams::X25519 => {
                okp::generate_key(scope, KeyAlgorithm::X25519, extractable, key_usages)?
            }
            KeyParams::Hkdf | KeyParams::Pbkdf2 | KeyParams::Rsa { .. } => {
                return Err(unrecognized(scope));
            }
        };
        // Step 9: If result is a CryptoKey object: If the [[type]] internal slot of result is
        // "secret" or "private" and usages is empty, then throw a SyntaxError. If result is a
        // CryptoKeyPair object: If the [[usages]] internal slot of the privateKey attribute of
        // result is the empty sequence, then throw a SyntaxError.
        // `key_pair::generate_pair` checks the usages of the private key.
        if usages_empty {
            return Err(empty_usages(scope, "creating a key"));
        }
        // Step 10: Queue a global task on the crypto task source, given realm's global object, to
        // perform the remaining steps.
        // Step 11: Let result be the result of converting result to an ECMAScript Object in realm,
        // as defined by [WebIDL].
        // Step 12: Resolve promise with result.
        Promise::new_resolved_with_value(scope, result.to_jsval_throwing(scope)?)
    }

    /// <https://w3c.github.io/webcrypto/#SubtleCrypto-method-deriveKey>
    #[method]
    fn derive_key<'r>(
        &self,
        scope: &'r Scope<'_>,
        algorithm: AlgorithmIdentifier<'_>,
        base_key: CryptoKey<'_>,
        derived_key_type: AlgorithmIdentifier<'_>,
        extractable: bool,
        key_usages: Vec<KeyUsage>,
    ) -> Result<Promise<'r>, ExnThrown> {
        // Step 1: Let algorithm, baseKey, derivedKeyType, extractable and usages be the algorithm,
        // baseKey, derivedKeyType, extractable and keyUsages parameters passed to the deriveKey()
        // method, respectively.
        // Step 2: Let normalizedAlgorithm be the result of normalizing an algorithm, with alg set
        // to algorithm and op set to "deriveBits".
        // Step 3: If an error occurred, return a Promise rejected with normalizedAlgorithm.
        let params = normalize_derive_algorithm(scope, &algorithm)?;
        // Step 4: Let normalizedDerivedKeyAlgorithmImport be the result of normalizing an
        // algorithm, with alg set to derivedKeyType and op set to "importKey".
        // Step 5: If an error occurred, return a Promise rejected with
        // normalizedDerivedKeyAlgorithmImport.
        let import_params =
            normalize_key_algorithm(scope, Operation::ImportKey, &derived_key_type)?;
        // Step 6: Let normalizedDerivedKeyAlgorithmLength be the result of normalizing an
        // algorithm, with alg set to derivedKeyType and op set to "get key length".
        // Step 7: If an error occurred, return a Promise rejected with
        // normalizedDerivedKeyAlgorithmLength.
        let length_params =
            normalize_key_algorithm(scope, Operation::GetKeyLength, &derived_key_type)?;
        // Step 8: Let realm be the relevant realm of this.
        // Step 9: Let promise be a new Promise.
        // Step 10: Return promise and perform the remaining steps in parallel.
        // Step 11: If the following steps or referenced procedures say to throw an error, queue a
        // global task on the crypto task source, given realm's global object, to reject promise
        // with the returned error; and then terminate the algorithm.
        // Step 12: If the name member of normalizedAlgorithm is not equal to the name attribute of
        // the [[algorithm]] internal slot of baseKey then throw an InvalidAccessError.
        // Step 13: If the [[usages]] internal slot of baseKey does not contain an entry that is
        // "deriveKey", then throw an InvalidAccessError.
        check_usage(scope, base_key, params.name(), KeyUsage::DeriveKey)?;
        // Step 14: Let length be the result of performing the get key length algorithm specified by
        // normalizedDerivedKeyAlgorithmLength using derivedKeyType.
        let length = key_length(scope, &length_params)?;
        // Step 15: Let secret be the result of performing the derive bits operation specified by
        // normalizedAlgorithm using key, algorithm and length.
        let secret = ImportData::Bytes(derive_bits(scope, &params, base_key, length)?);
        // Step 16: Let result be the result of performing the import key operation specified by
        // normalizedDerivedKeyAlgorithmImport using "raw" as format, secret as keyData,
        // derivedKeyType as algorithm and using extractable and usages.
        // Step 17: If the [[type]] internal slot of result is "secret" or "private" and usages is
        // empty, then throw a SyntaxError.
        // Step 18: Set the [[extractable]] internal slot of result to extractable.
        // Step 19: Set the [[usages]] internal slot of result to the normalized value of usages.
        let format = KeyFormat::Raw;
        let key = import_key(
            scope,
            import_params,
            format,
            secret,
            extractable,
            key_usages,
        )?;
        // Step 20: Queue a global task on the crypto task source, given realm's global object, to
        // perform the remaining steps.
        // Step 21: Let result be the result of converting result to an ECMAScript Object in realm,
        // as defined by [WebIDL].
        // Step 22: Resolve promise with result.
        Promise::new_resolved_with_value(scope, key.to_jsval_throwing(scope)?)
    }

    /// <https://w3c.github.io/webcrypto/#SubtleCrypto-method-deriveBits>
    #[method]
    fn derive_bits<'r>(
        &self,
        scope: &'r Scope<'_>,
        algorithm: AlgorithmIdentifier<'_>,
        base_key: CryptoKey<'_>,
        length: Option<Option<EnforceRange<u32>>>,
    ) -> Result<Promise<'r>, ExnThrown> {
        // Step 1: Let algorithm, baseKey and length, be the algorithm, baseKey and length
        // parameters passed to the deriveBits() method, respectively.
        // Step 2: Let normalizedAlgorithm be the result of normalizing an algorithm, with alg set
        // to algorithm and op set to "deriveBits".
        // Step 3: If an error occurred, return a Promise rejected with normalizedAlgorithm.
        let params = normalize_derive_algorithm(scope, &algorithm)?;
        // Step 4: Let realm be the relevant realm of this.
        // Step 5: Let promise be a new Promise.
        // Step 6: Return promise and perform the remaining steps in parallel.
        // Step 7: If the following steps or referenced procedures say to throw an error, queue a
        // global task on the crypto task source, given realm's global object, to reject promise
        // with the returned error; and then terminate the algorithm.
        // Step 8: If the name member of normalizedAlgorithm is not equal to the name attribute of
        // the [[algorithm]] internal slot of baseKey then throw an InvalidAccessError.
        // Step 9: If the [[usages]] internal slot of baseKey does not contain an entry that is
        // "deriveBits", then throw an InvalidAccessError.
        check_usage(scope, base_key, params.name(), KeyUsage::DeriveBits)?;
        let length = length.flatten().map(|length| length.0);
        // Step 10: Let bits be the result of performing the derive bits operation specified by
        // normalizedAlgorithm using baseKey, algorithm and length.
        let bits = derive_bits(scope, &params, base_key, length)?;
        // Step 11: Queue a global task on the crypto task source, given realm's global object, to
        // perform the remaining steps.
        // Step 12: Let result be the result of creating an ArrayBuffer in realm, containing bits.
        // Step 13: Resolve promise with result.
        resolve_buffer(scope, &bits)
    }

    /// <https://w3c.github.io/webcrypto/#SubtleCrypto-method-importKey>
    #[method]
    fn import_key<'r>(
        &self,
        scope: &'r Scope<'_>,
        format: KeyFormat,
        key_data: KeyData<'_>,
        algorithm: AlgorithmIdentifier<'_>,
        extractable: bool,
        key_usages: Vec<KeyUsage>,
    ) -> Result<Promise<'r>, ExnThrown> {
        // Step 1: Let format, algorithm, extractable and usages, be the format, algorithm,
        // extractable and keyUsages parameters passed to the importKey() method, respectively.
        // Step 2: Let normalizedAlgorithm be the result of normalizing an algorithm, with alg set
        // to algorithm and op set to "importKey".
        // Step 3: If an error occurred, return a Promise rejected with normalizedAlgorithm.
        let params = normalize_key_algorithm(scope, Operation::ImportKey, &algorithm)?;
        // Step 4: If format is equal to the string "jwk": If the keyData parameter passed to the
        // importKey() method is not a JsonWebKey dictionary, throw a TypeError. Let keyData be the
        // keyData parameter passed to the importKey() method. Otherwise: If the keyData parameter
        // passed to the importKey() method is a JsonWebKey dictionary, throw a TypeError. Let
        // keyData be the result of getting a copy of the bytes held by the keyData parameter passed
        // to the importKey() method.
        let key_data = match (format, key_data) {
            (KeyFormat::Jwk, KeyData::Jwk(jwk)) => ImportData::Jwk(jwk),
            (KeyFormat::Jwk, KeyData::Bytes(_)) => {
                return Err(TypeError("The key data must be a JsonWebKey".into()).throw(scope));
            }
            (_, KeyData::Bytes(bytes)) => ImportData::Bytes(bytes.copy(scope)?),
            (_, KeyData::Jwk(_)) => {
                let message = "The key data must be an ArrayBuffer, TypedArray or DataView";
                return Err(TypeError(message.into()).throw(scope));
            }
        };
        // Step 5: Let realm be the relevant realm of this.
        // Step 6: Let promise be a new Promise.
        // Step 7: Return promise and perform the remaining steps in parallel.
        // Step 8: If the following steps or referenced procedures say to throw an error, queue a
        // global task on the crypto task source, given realm's global object, to reject promise
        // with the returned error; and then terminate the algorithm.
        // Step 9: Let result be the CryptoKey object that results from performing the import key
        // operation specified by normalizedAlgorithm using keyData, algorithm, format, extractable
        // and usages.
        // Step 10: If the [[type]] internal slot of result is "secret" or "private" and usages is
        // empty, then throw a SyntaxError.
        // Step 11: Set the [[extractable]] internal slot of result to extractable.
        // Step 12: Set the [[usages]] internal slot of result to the normalized value of usages.
        let key = import_key(scope, params, format, key_data, extractable, key_usages)?;
        // Step 13: Queue a global task on the crypto task source, given realm's global object, to
        // perform the remaining steps.
        // Step 14: Let result be the result of converting result to an ECMAScript Object in realm,
        // as defined by [WebIDL].
        // Step 15: Resolve promise with result.
        Promise::new_resolved_with_value(scope, key.to_jsval_throwing(scope)?)
    }

    /// <https://w3c.github.io/webcrypto/#SubtleCrypto-method-exportKey>
    #[method]
    fn export_key<'r>(
        &self,
        scope: &'r Scope<'_>,
        format: KeyFormat,
        key: CryptoKey<'_>,
    ) -> Result<Promise<'r>, ExnThrown> {
        // Step 1: Let format and key be the format and key parameters passed to the exportKey()
        // method, respectively.
        // Step 2: Let realm be the relevant realm of this.
        // Step 3: Let promise be a new Promise.
        // Step 4: Return promise and perform the remaining steps in parallel.
        // Step 5: If the following steps or referenced procedures say to throw an error, queue a
        // global task on the crypto task source, given realm's global object, to reject promise
        // with the returned error; and then terminate the algorithm.
        // Step 6: If the name member of the [[algorithm]] internal slot of key does not identify a
        // registered algorithm that supports the export key operation, then throw a
        // NotSupportedError.
        // Step 7: If the [[extractable]] internal slot of key is false, then throw an
        // InvalidAccessError.
        check_exportable(scope, key)?;
        // Step 8: Let result be the result of performing the export key operation specified by the
        // [[algorithm]] internal slot of key using key and format.
        let result = export_key(scope, format, key)?;
        // Step 9: Queue a global task on the crypto task source, given realm's global object, to
        // perform the remaining steps.
        // Step 10: If format is equal to the string "jwk": Let result be the result of converting
        // result to an ECMAScript Object in realm, as defined by [WebIDL]. Otherwise: Let result be
        // the result of creating an ArrayBuffer in realm, containing result.
        // Step 11: Resolve promise with result.
        match result {
            ExportedKey::Bytes(bytes) => resolve_buffer(scope, &bytes),
            ExportedKey::Jwk(jwk) => {
                let jwk = jwk.to_object(scope)?.to_jsval_throwing(scope)?;
                Promise::new_resolved_with_value(scope, jwk)
            }
        }
    }

    /// <https://w3c.github.io/webcrypto/#SubtleCrypto-method-wrapKey>
    #[method]
    fn wrap_key<'r>(
        &self,
        scope: &'r Scope<'_>,
        format: KeyFormat,
        key: CryptoKey<'_>,
        wrapping_key: CryptoKey<'_>,
        wrap_algorithm: AlgorithmIdentifier<'_>,
    ) -> Result<Promise<'r>, ExnThrown> {
        // Step 1: Let format, key, wrappingKey and algorithm be the format, key, wrappingKey and
        // wrapAlgorithm parameters passed to the wrapKey() method, respectively.
        // Step 2: Let normalizedAlgorithm be the result of normalizing an algorithm, with alg set
        // to algorithm and op set to "wrapKey".
        // Step 3: If an error occurred, let normalizedAlgorithm be the result of normalizing an
        // algorithm, with alg set to algorithm and op set to "encrypt".
        // Step 4: If an error occurred, return a Promise rejected with normalizedAlgorithm.
        let params = normalize_cipher_algorithm(scope, Operation::WrapKey, &wrap_algorithm)
            .or_else(|_| {
                js::exception::clear(scope);
                normalize_cipher_algorithm(scope, Operation::Encrypt, &wrap_algorithm)
            })?;
        // Step 5: Let realm be the relevant realm of this.
        // Step 6: Let promise be a new Promise.
        // Step 7: Return promise and perform the remaining steps in parallel.
        // Step 8: If the following steps or referenced procedures say to throw an error, queue a
        // global task on the crypto task source, given realm's global object, to reject promise
        // with the returned error; and then terminate the algorithm.
        // Step 9: If the name member of normalizedAlgorithm is not equal to the name attribute of
        // the [[algorithm]] internal slot of wrappingKey then throw an InvalidAccessError.
        // Step 10: If the [[usages]] internal slot of wrappingKey does not contain an entry that is
        // "wrapKey", then throw an InvalidAccessError.
        check_usage(scope, wrapping_key, params.name(), KeyUsage::WrapKey)?;
        // Step 11: If the algorithm identified by the [[algorithm]] internal slot of key does not
        // support the export key operation, then throw a NotSupportedError.
        // Step 12: If the [[extractable]] internal slot of key is false, then throw an
        // InvalidAccessError.
        check_exportable(scope, key)?;
        // Step 13: Let exportedKey be the result of performing the export key operation specified
        // by the [[algorithm]] internal slot of key using key and format.
        let bytes = match export_key(scope, format, key)? {
            // Step 14: If format is equal to the string "jwk":
            // Step 14.1: Let json be the result of representing exportedKey as a UTF-16 string
            // conforming to the JSON grammar; for example, by executing the JSON.stringify
            // algorithm specified in [ECMA-262] in the context of a new global object.
            // Step 14.2: Let bytes be the result of UTF-8 encoding json.
            // The specification allows padding the JSON to the length that the wrapping algorithm
            // needs. We append spaces for AES-KW, as Node.js does.
            ExportedKey::Jwk(jwk) => jwk
                .to_json()
                .and_then(|mut json| {
                    if let CipherParams::Aes(aes::Params::Kw) = params {
                        let padding = json.len().next_multiple_of(8) - json.len();
                        js::typedarray::try_append(&mut json, &b"       "[..padding]).ok()?;
                    }
                    Some(json)
                })
                .ok_or_else(|| js::error::OutOfMemory.throw(scope))?,
            // Otherwise: Let bytes be exportedKey.
            ExportedKey::Bytes(bytes) => bytes,
        };
        // Step 15: If normalizedAlgorithm supports the wrap key operation: Let result be the result
        // of performing the wrap key operation specified by normalizedAlgorithm using algorithm,
        // wrappingKey as key and bytes as plaintext. Otherwise, if normalizedAlgorithm supports the
        // encrypt operation: Let result be the result of performing the encrypt operation specified
        // by normalizedAlgorithm using algorithm, wrappingKey as key and bytes as plaintext.
        // Otherwise: throw a NotSupportedError.
        let result = encrypt(scope, &params, wrapping_key, bytes)?;
        // Step 16: Queue a global task on the crypto task source, given realm's global object, to
        // perform the remaining steps.
        // Step 17: Let result be the result of creating an ArrayBuffer in realm, containing result.
        // Step 18: Resolve promise with result.
        resolve_buffer(scope, &result)
    }

    /// <https://w3c.github.io/webcrypto/#SubtleCrypto-method-unwrapKey>
    #[method]
    #[allow(clippy::too_many_arguments)]
    fn unwrap_key<'r>(
        &self,
        scope: &'r Scope<'_>,
        format: KeyFormat,
        wrapped_key: BufferSource<'_>,
        unwrapping_key: CryptoKey<'_>,
        unwrap_algorithm: AlgorithmIdentifier<'_>,
        unwrapped_key_algorithm: AlgorithmIdentifier<'_>,
        extractable: bool,
        key_usages: Vec<KeyUsage>,
    ) -> Result<Promise<'r>, ExnThrown> {
        // Step 1: Let format, unwrappingKey, algorithm, unwrappedKeyAlgorithm, extractable and
        // usages, be the format, unwrappingKey, unwrapAlgorithm, unwrappedKeyAlgorithm, extractable
        // and keyUsages parameters passed to the unwrapKey() method, respectively.
        // Step 2: Let normalizedAlgorithm be the result of normalizing an algorithm, with alg set
        // to algorithm and op set to "unwrapKey".
        // Step 3: If an error occurred, let normalizedAlgorithm be the result of normalizing an
        // algorithm, with alg set to algorithm and op set to "decrypt".
        // Step 4: If an error occurred, return a Promise rejected with normalizedAlgorithm.
        let params = normalize_cipher_algorithm(scope, Operation::UnwrapKey, &unwrap_algorithm)
            .or_else(|_| {
                js::exception::clear(scope);
                normalize_cipher_algorithm(scope, Operation::Decrypt, &unwrap_algorithm)
            })?;
        // Step 5: Let normalizedKeyAlgorithm be the result of normalizing an algorithm, with alg
        // set to unwrappedKeyAlgorithm and op set to "importKey".
        // Step 6: If an error occurred, return a Promise rejected with normalizedKeyAlgorithm.
        let key_params =
            normalize_key_algorithm(scope, Operation::ImportKey, &unwrapped_key_algorithm)?;
        // Step 7: Let wrappedKey be the result of getting a copy of the bytes held by the
        // wrappedKey parameter passed to the unwrapKey() method.
        let wrapped_key = wrapped_key.copy(scope)?;
        // Step 8: Let realm be the relevant realm of this.
        // Step 9: Let promise be a new Promise.
        // Step 10: Return promise and perform the remaining steps in parallel.
        // Step 11: If the following steps or referenced procedures say to throw an error, queue a
        // global task on the crypto task source, given realm's global object, to reject promise
        // with the returned error; and then terminate the algorithm.
        // Step 12: If the name member of normalizedAlgorithm is not equal to the name attribute of
        // the [[algorithm]] internal slot of unwrappingKey then throw an InvalidAccessError.
        // Step 13: If the [[usages]] internal slot of unwrappingKey does not contain an entry that
        // is "unwrapKey", then throw an InvalidAccessError.
        check_usage(scope, unwrapping_key, params.name(), KeyUsage::UnwrapKey)?;
        // Step 14: If normalizedAlgorithm supports an unwrap key operation: Let bytes be the result
        // of performing the unwrap key operation specified by normalizedAlgorithm using algorithm,
        // unwrappingKey as key and wrappedKey as ciphertext. Otherwise, if normalizedAlgorithm
        // supports a decrypt operation: Let bytes be the result of performing the decrypt operation
        // specified by normalizedAlgorithm using algorithm, unwrappingKey as key and wrappedKey as
        // ciphertext. Otherwise: throw a NotSupportedError.
        let bytes = decrypt(scope, &params, unwrapping_key, wrapped_key)?;
        // Step 15: If format is equal to the string "jwk": Let key be the result of executing the
        // parse a JWK algorithm, with bytes as the data to be parsed. Otherwise: Let key be bytes.
        let key = match format {
            KeyFormat::Jwk => ImportData::Jwk(Box::new(parse_jwk(scope, &bytes)?)),
            _ => ImportData::Bytes(bytes),
        };
        // Step 16: Let result be the result of performing the import key operation specified by
        // normalizedKeyAlgorithm using unwrappedKeyAlgorithm as algorithm, format, usages and
        // extractable and with key as keyData.
        // Step 17: If the [[type]] internal slot of result is "secret" or "private" and usages is
        // empty, then throw a SyntaxError.
        // Step 18: Set the [[extractable]] internal slot of result to extractable.
        // Step 19: Set the [[usages]] internal slot of result to the normalized value of usages.
        let result = import_key(scope, key_params, format, key, extractable, key_usages)?;
        // Step 20: Queue a global task on the crypto task source, given realm's global object, to
        // perform the remaining steps.
        // Step 21: Let result be the result of converting result to an ECMAScript Object in realm,
        // as defined by [WebIDL].
        // Step 22: Resolve promise with result.
        Promise::new_resolved_with_value(scope, result.to_jsval_throwing(scope)?)
    }
}

/// Throw the `SyntaxError` for an imported secret key, or a private key if `private` is true, without
/// usages.
fn empty_import_usages(scope: &Scope<'_>, private: bool) -> ExnThrown {
    let operation = if private {
        "importing a private key"
    } else {
        "importing a secret key"
    };
    empty_usages(scope, operation)
}

/// Throw the `SyntaxError` for a new key without usages, whose message names `operation`.
fn empty_usages(scope: &Scope<'_>, operation: &str) -> ExnThrown {
    let message = format!("Usages cannot be empty when {operation}.");
    throw(scope, "SyntaxError", &message)
}
