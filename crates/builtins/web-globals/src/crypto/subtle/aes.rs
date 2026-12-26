// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The operations of AES-CTR, AES-CBC, AES-GCM and AES-KW.
//! <https://w3c.github.io/webcrypto/#aes-ctr>, <https://w3c.github.io/webcrypto/#aes-cbc>,
//! <https://w3c.github.io/webcrypto/#aes-gcm> and <https://w3c.github.io/webcrypto/#aes-kw>.
//!
//! The operations on keys are the same for the four algorithms, except for the algorithm's name and
//! the usages that AES-KW supports. The steps quoted here are the ones of AES-CTR.

use core_runtime::webidl_dictionary;
use js::conversion::{EnforceRange, FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::gc::scope::Scope;
use js::Object;

use super::{
    check_jwk_alg, check_jwk_members, data_error, export_jwk, jwk_octets, not_supported,
    operation_error, throw, BufferSource, CipherParams, ExportedKey, ImportData, KeyParams,
    NormalizedAlgorithm, Operation,
};
use crate::crypto::aes::{
    ctr_with_counter_length, unwrap, wrap, Aes, BlockStream, Direction, Gcm, BLOCK_SIZE, WRAP_IV,
};
use crate::crypto::key::{AesMode, CryptoKey, KeyAlgorithm, KeyFormat, KeyUsage};

/// <https://w3c.github.io/webcrypto/#dfn-AesCtrParams>
#[webidl_dictionary]
struct AesCtrParams<'s> {
    counter: BufferSource<'s>,
    length: EnforceRange<u8>,
}

/// <https://w3c.github.io/webcrypto/#dfn-AesCbcParams>
#[webidl_dictionary]
struct AesCbcParams<'s> {
    iv: BufferSource<'s>,
}

/// <https://w3c.github.io/webcrypto/#dfn-AesGcmParams>
#[webidl_dictionary]
struct AesGcmParams<'s> {
    iv: BufferSource<'s>,
    #[webidl(name = "additionalData")]
    additional_data: Option<BufferSource<'s>>,
    #[webidl(name = "tagLength")]
    tag_length: Option<EnforceRange<u8>>,
}

/// <https://w3c.github.io/webcrypto/#dfn-AesKeyGenParams>, and `AesDerivedKeyParams`, which has the
/// same members.
#[webidl_dictionary]
struct AesKeyLengthParams {
    length: EnforceRange<u16>,
}

/// The normalized algorithm for encrypting, decrypting, wrapping or unwrapping.
pub(super) enum Params {
    Ctr {
        counter: Vec<u8>,
        length: u8,
    },
    Cbc {
        iv: Vec<u8>,
    },
    Gcm {
        iv: Vec<u8>,
        additional_data: Vec<u8>,
        /// In bits.
        tag_length: Option<u8>,
    },
    Kw,
}

impl Params {
    pub(super) fn mode(&self) -> AesMode {
        match self {
            Params::Ctr { .. } => AesMode::Ctr,
            Params::Cbc { .. } => AesMode::Cbc,
            Params::Gcm { .. } => AesMode::Gcm,
            Params::Kw => AesMode::Kw,
        }
    }
}

/// Convert `algorithm`, whose name is the one of `mode`, to the dictionary registered for
/// `operation`. Returns `None` if the algorithm isn't registered for the operation.
pub(super) fn normalize(
    scope: &Scope<'_>,
    operation: Operation,
    mode: AesMode,
    algorithm: Object<'_>,
) -> Result<Option<NormalizedAlgorithm>, ExnThrown> {
    let value = algorithm.to_jsval_throwing(scope)?;
    let params = match (operation, mode) {
        (Operation::ImportKey, _) => {
            let params = KeyParams::Aes { mode, length: None };
            return Ok(Some(NormalizedAlgorithm::Key(params)));
        }
        (Operation::GenerateKey | Operation::GetKeyLength, _) => {
            let params = AesKeyLengthParams::from_jsval_throwing(scope, value, ())?;
            let length = Some(params.length.0);
            return Ok(Some(NormalizedAlgorithm::Key(KeyParams::Aes {
                mode,
                length,
            })));
        }
        (Operation::WrapKey | Operation::UnwrapKey, AesMode::Kw) => Params::Kw,
        (Operation::Encrypt | Operation::Decrypt, AesMode::Ctr) => {
            let params = AesCtrParams::from_jsval_throwing(scope, value, ())?;
            Params::Ctr {
                counter: params.counter.copy(scope)?,
                length: params.length.0,
            }
        }
        (Operation::Encrypt | Operation::Decrypt, AesMode::Cbc) => {
            let params = AesCbcParams::from_jsval_throwing(scope, value, ())?;
            Params::Cbc {
                iv: params.iv.copy(scope)?,
            }
        }
        (Operation::Encrypt | Operation::Decrypt, AesMode::Gcm) => {
            let params = AesGcmParams::from_jsval_throwing(scope, value, ())?;
            Params::Gcm {
                iv: params.iv.copy(scope)?,
                additional_data: match params.additional_data {
                    Some(data) => data.copy(scope)?,
                    None => Vec::new(),
                },
                tag_length: params.tag_length.map(|length| length.0),
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(NormalizedAlgorithm::Cipher(CipherParams::Aes(params))))
}

/// AES keyed with `key`.
fn cipher(scope: &Scope<'_>, key: CryptoKey<'_>) -> Result<Aes, ExnThrown> {
    let aes = Aes::new(&key.secret_bytes());
    aes.ok_or_else(|| operation_error(scope, "Invalid key length"))
}

/// The initialization vector or counter block `bytes`, or an `OperationError` naming the member
/// `name` if it doesn't have 16 bytes.
fn initial_block<'b>(
    scope: &Scope<'_>,
    bytes: &'b [u8],
    name: &str,
) -> Result<&'b [u8; BLOCK_SIZE], ExnThrown> {
    bytes.try_into().map_err(|_| {
        let message = format!("algorithm.{name} must contain exactly 16 bytes");
        operation_error(scope, &message)
    })
}

/// Check the parameters of an AES-CTR operation, whose first two steps are the same for encryption
/// and decryption, and apply the key stream to `data`.
fn apply_ctr(
    scope: &Scope<'_>,
    aes: Aes,
    counter: &[u8],
    length: u8,
    mut data: Vec<u8>,
) -> Result<Vec<u8>, ExnThrown> {
    // Step 1: If the counter member of normalizedAlgorithm does not have a length of 16 bytes, then
    // throw an OperationError.
    let counter = initial_block(scope, counter, "counter")?;
    // Step 2: If the length member of normalizedAlgorithm is zero or is greater than 128, then throw
    // an OperationError.
    if !(1..=128).contains(&length) {
        let message = "AES-CTR algorithm.length must be between 1 and 128";
        return Err(operation_error(scope, message));
    }
    // <https://w3c.github.io/webcrypto/#aes-ctr-operations-encrypt>
    // Step 3: Let ciphertext be the result of performing the CTR Encryption operation described in
    // Section 6.5 of [NIST-SP800-38A] using AES as the block cipher, the counter member of
    // normalizedAlgorithm as the initial value of the counter block, the length member of
    // normalizedAlgorithm as the input parameter m to the standard counter block incrementing
    // function defined in Appendix B.1 of [NIST-SP800-38A] and plaintext as the input plaintext.
    // <https://w3c.github.io/webcrypto/#aes-ctr-operations-decrypt>
    // Step 3: Let plaintext be the result of performing the CTR Decryption operation described in
    // Section 6.5 of [NIST-SP800-38A] using AES as the block cipher, the counter member of
    // normalizedAlgorithm as the initial value of the counter block, the length member of
    // normalizedAlgorithm as the input parameter m to the standard counter block incrementing
    // function defined in Appendix B.1 of [NIST-SP800-38A] and ciphertext as the input ciphertext.
    // The operation requires counter blocks to be unique, so a message with more blocks than the
    // counter has values is an error.
    ctr_with_counter_length(aes, counter, length, &mut data)
        .ok_or_else(|| operation_error(scope, "The data is too long for the counter length"))?;
    // Step 4: Return ciphertext or plaintext.
    Ok(data)
}

/// The size in bytes of the tag for the `tagLength` member `length`, or an `OperationError` if it is
/// invalid.
fn tag_size(scope: &Scope<'_>, length: Option<u8>) -> Result<usize, ExnThrown> {
    match length {
        None => Ok(BLOCK_SIZE),
        Some(length @ (32 | 64 | 96 | 104 | 112 | 120 | 128)) => Ok(usize::from(length) / 8),
        Some(length) => {
            let message = format!("{length} is not a valid AES-GCM tag length");
            Err(operation_error(scope, &message))
        }
    }
}

/// AES-GCM with the initialization vector `iv` and `additional_data`. NIST SP 800-38D requires an
/// initialization vector of at least one bit, so an empty `iv` is an `OperationError`.
fn gcm(
    scope: &Scope<'_>,
    aes: Aes,
    direction: Direction,
    iv: &[u8],
    additional_data: &[u8],
) -> Result<Gcm, ExnThrown> {
    if iv.is_empty() {
        return Err(operation_error(scope, "algorithm.iv must not be empty"));
    }
    let mut gcm = Gcm::new(aes, direction, iv);
    let added = gcm.add_additional_data(additional_data);
    added.ok_or_else(|| operation_error(scope, "Cipher job failed"))?;
    Ok(gcm)
}

/// The encrypt or wrap key operation of `params` on `plaintext` with `key`.
pub(super) fn encrypt(
    scope: &Scope<'_>,
    params: &Params,
    key: CryptoKey<'_>,
    mut plaintext: Vec<u8>,
) -> Result<Vec<u8>, ExnThrown> {
    let aes = cipher(scope, key)?;
    let out_of_memory = |_| js::error::OutOfMemory.throw(scope);
    match params {
        Params::Ctr { counter, length } => apply_ctr(scope, aes, counter, *length, plaintext),
        // <https://w3c.github.io/webcrypto/#aes-cbc-operations-encrypt>
        Params::Cbc { iv } => {
            // Step 1: If the iv member of normalizedAlgorithm does not have a length of 16 bytes,
            // then throw an OperationError.
            let iv = initial_block(scope, iv, "iv")?;
            // Step 2: Let paddedPlaintext be the result of adding padding octets to plaintext
            // according to the procedure defined in Section 10.3 of [RFC2315], step 2, with a value
            // of k of 16.
            // Step 3: Let ciphertext be the result of performing the CBC Encryption operation
            // described in Section 6.2 of [NIST-SP800-38A] using AES as the block cipher, the iv
            // member of normalizedAlgorithm as the IV input parameter and paddedPlaintext as the
            // input plaintext.
            let mut cbc = BlockStream::cbc(aes, Direction::Encrypt, iv);
            let mut ciphertext = cbc
                .update(&plaintext)
                .ok_or_else(|| js::error::OutOfMemory.throw(scope))?;
            let last = cbc
                .finish()
                .map_err(|_| operation_error(scope, "Cipher job failed"))?;
            js::typedarray::try_append(&mut ciphertext, &last).map_err(out_of_memory)?;
            // Step 4: Return ciphertext.
            Ok(ciphertext)
        }
        // <https://w3c.github.io/webcrypto/#aes-gcm-operations-encrypt>
        Params::Gcm {
            iv,
            additional_data,
            tag_length,
        } => {
            // Step 1: If the iv member of normalizedAlgorithm has a length greater than 2^64 - 1
            // bytes, then throw an OperationError.
            // Step 2: If the additionalData member of normalizedAlgorithm is present and has a
            // length greater than 2^64 - 1 bytes, then throw an OperationError.
            // (A buffer can't have more than 2^64 - 1 bytes.)
            // Step 3: If the tagLength member of normalizedAlgorithm is not present: Let tagLength
            // be 128. If the tagLength member of normalizedAlgorithm is one of 32, 64, 96, 104,
            // 112, 120 or 128: Let tagLength be equal to the tagLength member of
            // normalizedAlgorithm. Otherwise: throw an OperationError.
            let tag_size = tag_size(scope, *tag_length)?;
            // Step 5: Let additionalData be the additionalData member of normalizedAlgorithm if
            // present or an empty byte sequence otherwise.
            let mut gcm = gcm(scope, aes, Direction::Encrypt, iv, additional_data)?;
            // Step 4: If plaintext has a length greater than 2^39 - 256 bytes, then throw an
            // OperationError.
            // `Gcm::apply` fails above 2^39 - 256 bits, which is the limit of NIST SP 800-38D.
            // Step 6: Let C and T be the outputs that result from performing the Authenticated
            // Encryption Function described in Section 7.1 of [NIST-SP800-38D] using AES as the
            // block cipher, the iv member of normalizedAlgorithm as the IV input parameter,
            // additionalData as the A input parameter, tagLength as the t pre-requisite and
            // plaintext as the input plaintext.
            gcm.apply(&mut plaintext)
                .ok_or_else(|| operation_error(scope, "The data is too long"))?;
            // Step 7: Let ciphertext be equal to C | T, where '|' denotes concatenation.
            let mut ciphertext = plaintext;
            js::typedarray::try_append(&mut ciphertext, &gcm.tag()[..tag_size])
                .map_err(out_of_memory)?;
            // Step 8: Return ciphertext.
            Ok(ciphertext)
        }
        // <https://w3c.github.io/webcrypto/#aes-kw-operations-wrap-key>
        Params::Kw => {
            // Step 1: If plaintext is not a multiple of 64 bits in length, then throw an
            // OperationError.
            // `wrap` also fails for fewer than 128 bits, the minimum length of RFC 3394.
            // Step 2: Let ciphertext be the result of performing the Key Wrap operation described
            // in Section 2.2.1 of [RFC3394] with plaintext as the plaintext to be wrapped and using
            // the default Initial Value defined in Section 2.2.3.1 of the same document.
            // Step 3: Return ciphertext.
            wrap(&aes, &WRAP_IV, &plaintext)
                .ok_or_else(|| operation_error(scope, "Cipher job failed"))
        }
    }
}

/// The decrypt or unwrap key operation of `params` on `ciphertext` with `key`. The `OperationError`
/// for data that can't be decrypted is always the same.
pub(super) fn decrypt(
    scope: &Scope<'_>,
    params: &Params,
    key: CryptoKey<'_>,
    mut ciphertext: Vec<u8>,
) -> Result<Vec<u8>, ExnThrown> {
    let aes = cipher(scope, key)?;
    let failed = || operation_error(scope, "Cipher job failed");
    match params {
        Params::Ctr { counter, length } => apply_ctr(scope, aes, counter, *length, ciphertext),
        // <https://w3c.github.io/webcrypto/#aes-cbc-operations-decrypt>
        Params::Cbc { iv } => {
            // Step 1: If the iv member of normalizedAlgorithm does not have a length of 16 bytes,
            // then throw an OperationError.
            let iv = initial_block(scope, iv, "iv")?;
            // Step 2: If the length of ciphertext is zero or is not a multiple of 16 bytes, then
            // throw an OperationError.
            // Step 3: Let paddedPlaintext be the result of performing the CBC Decryption operation
            // described in Section 6.2 of [NIST-SP800-38A] using AES as the block cipher, the iv
            // member of normalizedAlgorithm as the IV input parameter and ciphertext as the input
            // ciphertext.
            // Step 4: Let p be the value of the last octet of paddedPlaintext.
            // Step 5: If p is zero or greater than 16, or if any of the last p octets of
            // paddedPlaintext have a value which is not p, then throw an OperationError.
            // Step 6: Let plaintext be the result of removing p octets from the end of
            // paddedPlaintext.
            // Steps 2, 5 and 6 are part of `BlockStream::finish`.
            let mut cbc = BlockStream::cbc(aes, Direction::Decrypt, iv);
            let mut plaintext = cbc
                .update(&ciphertext)
                .ok_or_else(|| js::error::OutOfMemory.throw(scope))?;
            let last = cbc.finish().map_err(|_| failed())?;
            js::typedarray::try_append(&mut plaintext, &last)
                .map_err(|_| js::error::OutOfMemory.throw(scope))?;
            // Step 7: Return plaintext.
            Ok(plaintext)
        }
        // <https://w3c.github.io/webcrypto/#aes-gcm-operations-decrypt>
        Params::Gcm {
            iv,
            additional_data,
            tag_length,
        } => {
            // Step 1: If the tagLength member of normalizedAlgorithm is not present: Let tagLength
            // be 128. If the tagLength member of normalizedAlgorithm is one of 32, 64, 96, 104,
            // 112, 120 or 128: Let tagLength be equal to the tagLength member of
            // normalizedAlgorithm. Otherwise: throw an OperationError.
            let tag_size = tag_size(scope, *tag_length)?;
            // Step 2: If the iv member of normalizedAlgorithm has a length greater than 2^64 - 1
            // bytes, then throw an OperationError.
            // Step 3: If the additionalData member of normalizedAlgorithm is present and has a
            // length greater than 2^64 - 1 bytes, then throw an OperationError.
            // (A buffer can't have more than 2^64 - 1 bytes.)
            // Step 4: If ciphertext has a length in bits less than tagLength, then throw an
            // OperationError.
            let size = ciphertext.len().checked_sub(tag_size).ok_or_else(failed)?;
            // Step 5: Let tag be the last tagLength bits of ciphertext.
            // Step 6: Let actualCiphertext be the result of removing the last tagLength bits from
            // ciphertext.
            let (actual_ciphertext, tag) = ciphertext.split_at_mut(size);
            // Step 7: Let additionalData be the additionalData member of normalizedAlgorithm if
            // present or an empty byte sequence otherwise.
            // Step 8: Perform the Authenticated Decryption Function described in Section 7.2 of
            // [NIST-SP800-38D] using AES as the block cipher, the iv member of normalizedAlgorithm
            // as the IV input parameter, additionalData as the A input parameter, tagLength as the
            // t pre-requisite, actualCiphertext as the input ciphertext, C and tag as the
            // authentication tag, T. If the result of the algorithm is the indication of
            // inauthenticity, "FAIL": throw an OperationError. Otherwise: Let plaintext be the
            // output P of the Authenticated Decryption Function.
            let mut gcm = gcm(scope, aes, Direction::Decrypt, iv, additional_data)?;
            gcm.apply(actual_ciphertext).ok_or_else(failed)?;
            if !gcm.verify(tag) {
                return Err(failed());
            }
            // Step 9: Return plaintext.
            ciphertext.truncate(size);
            Ok(ciphertext)
        }
        // <https://w3c.github.io/webcrypto/#aes-kw-operations-unwrap-key>
        Params::Kw => {
            // Step 1: Let plaintext be the result of performing the Key Unwrap operation described
            // in Section 2.2.2 of [RFC3394] with ciphertext as the input ciphertext and using the
            // default Initial Value defined in Section 2.2.3.1 of the same document.
            // Step 2: If the Key Unwrap operation returns an error, then throw an OperationError.
            // Step 3: Return plaintext.
            unwrap(&aes, &WRAP_IV, &ciphertext).ok_or_else(failed)
        }
    }
}

/// Throw a `SyntaxError` for a usage that a key of `mode` doesn't have.
fn check_usages(scope: &Scope<'_>, mode: AesMode, usages: &[KeyUsage]) -> Result<(), ExnThrown> {
    let supported = |usage: &KeyUsage| match usage {
        KeyUsage::Encrypt | KeyUsage::Decrypt => mode != AesMode::Kw,
        KeyUsage::WrapKey | KeyUsage::UnwrapKey => true,
        _ => false,
    };
    if usages.iter().all(supported) {
        return Ok(());
    }
    let message = format!("Unsupported key usage for {} key", mode.name());
    Err(throw(scope, "SyntaxError", &message))
}

/// `length` if it is the length of an AES key in bits.
fn valid_length(length: usize) -> Option<u16> {
    matches!(length, 128 | 192 | 256).then_some(length as u16)
}

/// <https://w3c.github.io/webcrypto/#aes-ctr-operations-generate-key>
pub(super) fn generate_key<'s>(
    scope: &'s Scope<'_>,
    mode: AesMode,
    length: Option<u16>,
    extractable: bool,
    usages: Vec<KeyUsage>,
) -> Result<CryptoKey<'s>, ExnThrown> {
    // Step 1: If usages contains an entry which is not one of "encrypt", "decrypt", "wrapKey" or
    // "unwrapKey", then throw a SyntaxError.
    check_usages(scope, mode, &usages)?;
    // Step 2: If the length member of normalizedAlgorithm is not equal to one of 128, 192 or 256,
    // then throw an OperationError.
    let length = key_length(scope, length)?;
    // Step 3: Generate an AES key of length equal to the length member of normalizedAlgorithm.
    // Step 4: If the key generation step fails, then throw an OperationError.
    let mut bytes = vec![0; usize::from(length) / 8];
    platform::random::fill(&mut bytes);
    // Step 5: Let key be a new CryptoKey object representing the generated AES key.
    // Step 6: Let algorithm be a new AesKeyAlgorithm.
    // Step 7: Set the name attribute of algorithm to "AES-CTR".
    // Step 8: Set the length attribute of algorithm to equal the length member of
    // normalizedAlgorithm.
    // Step 9: Set the [[type]] internal slot of key to "secret".
    // Step 10: Set the [[algorithm]] internal slot of key to algorithm.
    // Step 11: Set the [[extractable]] internal slot of key to be extractable.
    // Step 12: Set the [[usages]] internal slot of key to be the normalized value of usages.
    // Step 13: Return key.
    let algorithm = KeyAlgorithm::Aes { mode, length };
    CryptoKey::create_secret(scope, algorithm, bytes, extractable, usages)
}

/// <https://w3c.github.io/webcrypto/#aes-ctr-operations-import-key>
pub(super) fn import_key<'s>(
    scope: &'s Scope<'_>,
    mode: AesMode,
    format: KeyFormat,
    key_data: ImportData,
    extractable: bool,
    usages: Vec<KeyUsage>,
) -> Result<CryptoKey<'s>, ExnThrown> {
    // Step 1: If usages contains an entry which is not one of "encrypt", "decrypt", "wrapKey" or
    // "unwrapKey", then throw a SyntaxError.
    check_usages(scope, mode, &usages)?;
    let check_length = |data: &[u8]| {
        valid_length(data.len().saturating_mul(8))
            .ok_or_else(|| data_error(scope, "Invalid key length"))
    };
    let (data, length) = match (format, key_data) {
        // If format is "raw":
        (KeyFormat::Raw, ImportData::Bytes(data)) => {
            // Step 2.1: Let data be keyData.
            // Step 2.2: If the length in bits of data is not 128, 192 or 256 then throw a
            // DataError.
            let length = check_length(&data)?;
            (data, length)
        }
        // If format is "jwk":
        // Step 2.1: If keyData is a JsonWebKey dictionary: Let jwk equal keyData. Otherwise: Throw
        // a DataError.
        (KeyFormat::Jwk, ImportData::Jwk(jwk)) => {
            // Step 2.2: If the kty field of jwk is not "oct", then throw a DataError.
            // Step 2.3: If jwk does not meet the requirements of Section 6.4 of JSON Web Algorithms
            // [JWA], then throw a DataError.
            // Step 2.4: Let data be the byte sequence obtained by decoding the k field of jwk.
            let data = jwk_octets(scope, &jwk)?;
            // Step 2.5: If the length in bits of data is 128: If the alg field of jwk is present,
            // and is not "A128CTR", then throw a DataError. If the length in bits of data is 192:
            // If the alg field of jwk is present, and is not "A192CTR", then throw a DataError. If
            // the length in bits of data is 256: If the alg field of jwk is present, and is not
            // "A256CTR", then throw a DataError. Otherwise: throw a DataError.
            let length = check_length(&data)?;
            check_jwk_alg(scope, &jwk, &mode.jwk_alg(length))?;
            // Step 2.6: If usages is non-empty and the use field of jwk is present and is not
            // "enc", then throw a DataError.
            // Step 2.7: If the key_ops field of jwk is present, and is invalid according to the
            // requirements of JSON Web Key [JWK] or does not contain all of the specified usages
            // values, then throw a DataError.
            // Step 2.8: If the ext field of jwk is present and has the value false and extractable
            // is true, then throw a DataError.
            check_jwk_members(scope, &jwk, "enc", extractable, &usages)?;
            (data, length)
        }
        // Otherwise: throw a NotSupportedError.
        _ => {
            let message = format!("Unable to import {} using {format} format", mode.name());
            return Err(not_supported(scope, &message));
        }
    };
    // Step 3: Let key be a new CryptoKey object representing an AES key with value data.
    // Step 4: Set the [[type]] internal slot of key to "secret".
    // Step 5: Let algorithm be a new AesKeyAlgorithm.
    // Step 6: Set the name attribute of algorithm to "AES-CTR".
    // Step 7: Set the length attribute of algorithm to the length, in bits, of data.
    // Step 8: Set the [[algorithm]] internal slot of key to algorithm.
    // Step 9: Return key.
    let algorithm = KeyAlgorithm::Aes { mode, length };
    CryptoKey::create_secret(scope, algorithm, data, extractable, usages)
}

/// <https://w3c.github.io/webcrypto/#aes-ctr-operations-export-key>, for a key with `length` bits.
pub(super) fn export_key(
    scope: &Scope<'_>,
    mode: AesMode,
    length: u16,
    format: KeyFormat,
    key: CryptoKey<'_>,
) -> Result<ExportedKey, ExnThrown> {
    // Step 1: If the underlying cryptographic key material represented by the [[handle]] internal
    // slot of key cannot be accessed, then throw an OperationError.
    // (The key material is always accessible.)
    match format {
        // If format is "raw":
        // Step 2.1: Let data be a byte sequence containing the raw octets of the key represented by
        // the [[handle]] internal slot of key.
        // Step 2.2: Let result be data.
        KeyFormat::Raw => Ok(ExportedKey::Bytes(key.copy_secret_bytes(scope)?)),
        // If format is "jwk":
        // Step 2.1: Let jwk be a new JsonWebKey dictionary.
        // Step 2.2: Set the kty attribute of jwk to the string "oct".
        // Step 2.3: Set the k attribute of jwk to be a string containing the raw octets of the key
        // represented by the [[handle]] internal slot of key, encoded according to Section 6.4 of
        // JSON Web Algorithms [JWA].
        // Step 2.4: If the length attribute of key is 128: Set the alg attribute of jwk to the
        // string "A128CTR". If the length attribute of key is 192: Set the alg attribute of jwk to
        // the string "A192CTR". If the length attribute of key is 256: Set the alg attribute of jwk
        // to the string "A256CTR".
        // Step 2.5: Set the key_ops attribute of jwk to equal the [[usages]] internal slot of key.
        // Step 2.6: Set the ext attribute of jwk to equal the [[extractable]] internal slot of key.
        // Step 2.7: Let result be jwk.
        KeyFormat::Jwk => {
            let jwk = export_jwk(scope, key, mode.jwk_alg(length))?;
            Ok(ExportedKey::Jwk(jwk))
        }
        // Otherwise: throw a NotSupportedError.
        KeyFormat::Spki | KeyFormat::Pkcs8 => {
            let name = mode.name();
            let message = format!("Unable to export {name} secret key using {format} format");
            Err(not_supported(scope, &message))
        }
    }
    // Step 3: Return result.
}

/// <https://w3c.github.io/webcrypto/#aes-ctr-operations-get-key-length>
pub(super) fn key_length(scope: &Scope<'_>, length: Option<u16>) -> Result<u16, ExnThrown> {
    // Step 1: If the length member of normalizedDerivedKeyAlgorithm is not 128, 192 or 256, then
    // throw a OperationError.
    // Step 2: Return the length member of normalizedDerivedKeyAlgorithm.
    length
        .and_then(|length| valid_length(usize::from(length)))
        .ok_or_else(|| operation_error(scope, "Invalid key length"))
}
