// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The encryption with RSA keys: `publicEncrypt`, `privateDecrypt`, `privateEncrypt` and
//! `publicDecrypt`.

use js::conversion::FromJSVal;
use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use web_globals::crypto::asymmetric::{PrivateKey, PublicKey};
use web_globals::crypto::digest::digest_name;
use web_globals::crypto::rsa::{EncryptionPadding, RsaKind, RsaPrivateKey, RsaPublicKey};

use super::keys::{key_input, AsymmetricKey, KeyContext};
use super::sign::{NO_PADDING, OAEP_PADDING, PKCS1_PADDING, UNSUPPORTED_PADDING};
use super::{byte_source, output, OpensslError, OperationError, BUFFER_SOURCE_TYPES};
use crate::errors::{validate_string, NodeError, Thrown};
use crate::support::to_int32;

/// The functions for encryption with RSA keys.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RsaFunction {
    PublicEncrypt,
    PrivateDecrypt,
    /// Signs data without hashing it.
    PrivateEncrypt,
    /// Verifies a signature of [`RsaFunction::PrivateEncrypt`], and returns the data.
    PublicDecrypt,
}

impl RsaFunction {
    fn is_private(self) -> bool {
        matches!(
            self,
            RsaFunction::PrivateDecrypt | RsaFunction::PrivateEncrypt
        )
    }

    fn default_padding(self) -> i32 {
        match self {
            RsaFunction::PublicEncrypt | RsaFunction::PrivateDecrypt => OAEP_PADDING,
            RsaFunction::PrivateEncrypt | RsaFunction::PublicDecrypt => PKCS1_PADDING,
        }
    }

    /// The error of OpenSSL's RSA functions. Node.js only adds an `opensslErrorStack` for functions
    /// that OpenSSL implements as signatures.
    fn rsa_error(
        self,
        number: &'static str,
        reason: &'static str,
        code: &'static str,
    ) -> OperationError {
        let error = OpensslError {
            number,
            library: "rsa routines",
            reason,
            code,
        };
        match self {
            RsaFunction::PublicEncrypt | RsaFunction::PrivateDecrypt => {
                OperationError::Openssl(error)
            }
            RsaFunction::PrivateEncrypt | RsaFunction::PublicDecrypt => {
                OperationError::OpensslStack(error)
            }
        }
    }

    fn too_large(self) -> OperationError {
        self.rsa_error(
            "0200006E",
            "data too large for key size",
            "ERR_OSSL_RSA_DATA_TOO_LARGE_FOR_KEY_SIZE",
        )
    }

    /// `input`, whose size must be the one of the modulus if there is no padding.
    fn unpadded(self, input: &[u8], size: usize) -> Result<&[u8], OperationError> {
        if input.len() > size {
            return Err(self.too_large());
        }
        if input.len() < size {
            return Err(self.rsa_error(
                "0200007A",
                "data too small for key size",
                "ERR_OSSL_RSA_DATA_TOO_SMALL_FOR_KEY_SIZE",
            ));
        }
        Ok(input)
    }

    /// The error for a number that isn't less than the modulus.
    fn exceeds_modulus(self) -> OperationError {
        self.rsa_error(
            "02000084",
            "data too large for modulus",
            "ERR_OSSL_RSA_DATA_TOO_LARGE_FOR_MODULUS",
        )
    }

    /// `input` with zeros at the start, so that it has `size` bytes.
    fn padded(self, input: &[u8], size: usize) -> Result<Vec<u8>, OperationError> {
        let zeros = size.checked_sub(input.len()).ok_or_else(|| {
            self.rsa_error(
                "0200006C",
                "data greater than mod len",
                "ERR_OSSL_RSA_DATA_GREATER_THAN_MOD_LEN",
            )
        })?;
        let mut padded = vec![0; zeros];
        padded.extend_from_slice(input);
        Ok(padded)
    }
}

/// The options of an operation that the argument for the key contains.
struct Options {
    padding: i32,
    digest: &'static str,
    label: Vec<u8>,
}

impl Options {
    fn oaep(&self) -> EncryptionPadding<'_> {
        EncryptionPadding::Oaep {
            digest: self.digest,
            label: &self.label,
        }
    }
}

const UNKNOWN_PADDING: OperationError = OperationError::Openssl(OpensslError {
    number: "02000076",
    library: "rsa routines",
    reason: "unknown padding type",
    code: "ERR_OSSL_RSA_UNKNOWN_PADDING_TYPE",
});
const PSS_KEY: OperationError = OperationError::Openssl(OpensslError {
    number: "1C8000B2",
    library: "Provider routines",
    reason: "operation not supported for this keytype",
    code: "ERR_OSSL_OPERATION_NOT_SUPPORTED_FOR_THIS_KEYTYPE",
});

fn public_encrypt(
    key: &RsaPublicKey,
    options: &Options,
    data: &[u8],
) -> Result<Vec<u8>, OperationError> {
    let function = RsaFunction::PublicEncrypt;
    let padding = match options.padding {
        PKCS1_PADDING => EncryptionPadding::Pkcs1,
        OAEP_PADDING => options.oaep(),
        NO_PADDING => {
            let data = function.unpadded(data, key.size())?;
            return key.apply(data).ok_or_else(|| function.exceeds_modulus());
        }
        _ => return Err(UNKNOWN_PADDING),
    };
    key.encrypt(padding, data)
        .ok_or_else(|| function.too_large())
}

/// Decrypt `data`. Invalid PKCS #1 v1.5 padding isn't an error, but results in a pseudorandom
/// message.
fn private_decrypt(
    key: &RsaPrivateKey,
    options: &Options,
    data: &[u8],
) -> Result<Vec<u8>, OperationError> {
    let function = RsaFunction::PrivateDecrypt;
    let with_stack = |error| match error {
        // OpenSSL adds another error for data that it can't decrypt with OAEP.
        OperationError::Openssl(error) if options.padding == OAEP_PADDING => {
            OperationError::OpensslStack(error)
        }
        error => error,
    };
    if data.is_empty() {
        return Err(with_stack(function.rsa_error(
            "0200006F",
            "data too small",
            "ERR_OSSL_RSA_DATA_TOO_SMALL",
        )));
    }
    let data = function
        .padded(data, key.public_key().size())
        .map_err(with_stack)?;
    if *data >= *key.public_key().modulus() {
        return Err(with_stack(function.exceeds_modulus()));
    }
    match options.padding {
        PKCS1_PADDING => {
            let message = key.decrypt(EncryptionPadding::Pkcs1, &data);
            message.ok_or(OperationError::Failed("Decryption failed"))
        }
        OAEP_PADDING => key.decrypt(options.oaep(), &data).ok_or_else(|| {
            function.rsa_error(
                "02000079",
                "oaep decoding error",
                "ERR_OSSL_RSA_OAEP_DECODING_ERROR",
            )
        }),
        NO_PADDING => {
            let message = key.apply(&data);
            message.ok_or(OperationError::Failed("Decryption failed"))
        }
        _ => Err(UNKNOWN_PADDING),
    }
}

fn private_encrypt(
    key: &RsaPrivateKey,
    options: &Options,
    data: &[u8],
) -> Result<Vec<u8>, OperationError> {
    let function = RsaFunction::PrivateEncrypt;
    match options.padding {
        PKCS1_PADDING => key
            .sign_pkcs1(None, data)
            .ok_or_else(|| function.too_large()),
        NO_PADDING => {
            let data = function.unpadded(data, key.public_key().size())?;
            key.apply(data).ok_or_else(|| function.exceeds_modulus())
        }
        _ => Err(UNSUPPORTED_PADDING),
    }
}

fn public_decrypt(
    key: &RsaPublicKey,
    options: &Options,
    data: &[u8],
) -> Result<Vec<u8>, OperationError> {
    let function = RsaFunction::PublicDecrypt;
    if !matches!(options.padding, PKCS1_PADDING | NO_PADDING) {
        return Err(UNSUPPORTED_PADDING);
    }
    let data = function.padded(data, key.size())?;
    let block = key.apply(&data);
    let block = block.ok_or_else(|| function.exceeds_modulus())?;
    if options.padding == NO_PADDING {
        return Ok(block);
    }
    // EMSA-PKCS1-v1_5 without the identifier of a digest: 0, 1, at least 8 times 255, 0, the data.
    let invalid_padding = || {
        function.rsa_error(
            "0200008A",
            "invalid padding",
            "ERR_OSSL_RSA_INVALID_PADDING",
        )
    };
    let rest = match block.as_slice() {
        [0, 1, rest @ ..] => rest,
        [0, ..] => {
            return Err(function.rsa_error(
                "0200006A",
                "block type is not 01",
                "ERR_OSSL_RSA_BLOCK_TYPE_IS_NOT_01",
            ));
        }
        _ => return Err(invalid_padding()),
    };
    let padding = rest.iter().take_while(|byte| **byte == 0xff).count();
    match rest[padding..].split_first() {
        Some((0, data)) if padding >= 8 => Ok(data.to_vec()),
        _ => Err(invalid_padding()),
    }
}

/// The error for a key that isn't an RSA key.
fn not_rsa(function: RsaFunction) -> OperationError {
    let (number, reason, code) = match function {
        RsaFunction::PrivateEncrypt => {
            return OperationError::Failed("error:00000000:lib(0)::reason(0)");
        }
        RsaFunction::PublicDecrypt => (
            "030000ED",
            "provider signature not supported",
            "ERR_OSSL_EVP_PROVIDER_SIGNATURE_NOT_SUPPORTED",
        ),
        RsaFunction::PublicEncrypt | RsaFunction::PrivateDecrypt => (
            "03000096",
            "operation not supported for this keytype",
            "ERR_OSSL_EVP_OPERATION_NOT_SUPPORTED_FOR_THIS_KEYTYPE",
        ),
    };
    OperationError::Openssl(OpensslError {
        number,
        library: "digital envelope routines",
        reason,
        code,
    })
}

/// Perform `function` with the arguments `key` and `buffer`.
pub(super) fn call<'s>(
    scope: &'s Scope<'_>,
    function: RsaFunction,
    key: HandleValue<'_>,
    buffer: HandleValue<'_>,
) -> Result<HandleValue<'s>, Thrown> {
    let input = if function.is_private() {
        key_input(scope, key, KeyContext::ConsumePrivate, "privateKey")?
    } else {
        key_input(scope, key, KeyContext::ConsumePublic, "key")?
    };
    let mut options = Options {
        padding: function.default_padding(),
        digest: "sha1",
        label: Vec::new(),
    };
    let mut digest = None;
    let mut encoding = None;
    if let Ok(object) = Object::from_raw_value(scope, *key) {
        let padding = object.get_property(scope, c"padding")?;
        if js::conversion::to_boolean(padding) {
            options.padding = to_int32(f64::from_jsval_throwing(scope, padding, ())?);
        }
        let hash = object.get_property(scope, c"oaepHash")?;
        let encoding_value = object.get_property(scope, c"encoding")?;
        encoding = crate::support::rust_string(scope, encoding_value);
        let label = object.get_property(scope, c"oaepLabel")?;
        if !hash.is_undefined() {
            digest = Some(validate_string(scope, hash, "key.oaepHash")?);
        }
        if !label.is_undefined() {
            options.label = bytes(scope, label, "key.oaepLabel", encoding.as_deref())?;
        }
    }
    let data = bytes(scope, buffer, "buffer", encoding.as_deref())?;
    // Node.js only rejects an encoded public key for a private operation when it performs it.
    let key = input.read_as(scope, false)?;
    if let Some(name) = digest {
        options.digest = digest_name(&name).ok_or_else(|| invalid_oaep_hash(scope))?;
    }
    let result = run(function, &key, &options, &data);
    output(scope, &result.map_err(|error| error.throw(scope))?, None)
}

fn run(
    function: RsaFunction,
    key: &AsymmetricKey,
    options: &Options,
    data: &[u8],
) -> Result<Vec<u8>, OperationError> {
    let public = key.public_key();
    let PublicKey::Rsa(public) = &*public else {
        return Err(not_rsa(function));
    };
    if public.kind != RsaKind::Unrestricted {
        return Err(match function {
            RsaFunction::PrivateEncrypt => UNSUPPORTED_PADDING,
            _ => PSS_KEY,
        });
    }
    match (function, key) {
        (RsaFunction::PublicEncrypt, _) => public_encrypt(public, options, data),
        (RsaFunction::PublicDecrypt, _) => public_decrypt(public, options, data),
        (RsaFunction::PrivateDecrypt, AsymmetricKey::Private(key)) => match &**key {
            PrivateKey::Rsa(key) => private_decrypt(key, options, data),
            _ => Err(not_rsa(function)),
        },
        (RsaFunction::PrivateEncrypt, AsymmetricKey::Private(key)) => match &**key {
            PrivateKey::Rsa(key) => private_encrypt(key, options, data),
            _ => Err(not_rsa(function)),
        },
        (_, AsymmetricKey::Public(_)) => Err(function.rsa_error(
            "020000B3",
            "missing private key",
            "ERR_OSSL_RSA_MISSING_PRIVATE_KEY",
        )),
    }
}

/// The bytes of the argument `value`, named `name`, a string in `encoding` or a buffer.
fn bytes(
    scope: &Scope<'_>,
    value: HandleValue<'_>,
    name: &str,
    encoding: Option<&str>,
) -> Result<Vec<u8>, Thrown> {
    byte_source(scope, value, encoding)?
        .ok_or_else(|| NodeError::invalid_arg_type(scope, name, BUFFER_SOURCE_TYPES, value).into())
}

/// `ERR_OSSL_EVP_INVALID_DIGEST`, for an `oaepHash` that isn't supported.
fn invalid_oaep_hash(scope: &Scope<'_>) -> Thrown {
    let throw = || -> Result<ExnThrown, ExnThrown> {
        let message = "Invalid digest used";
        let error = js::error::new_error(scope, js::error::JSExnType::JSEXN_ERR, message)?;
        let object = Object::from_jsval_throwing(scope, error, ())?;
        object.set_property(scope, c"code", "ERR_OSSL_EVP_INVALID_DIGEST")?;
        Ok(js::exception::throw_value(scope, error))
    };
    throw().unwrap_or_else(|error| error).into()
}
