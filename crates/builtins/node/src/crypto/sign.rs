// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The signatures of `node:crypto`: `Sign`, `Verify`, and `sign` and `verify`. RSA keys sign with
//! RSASSA-PKCS1-v1_5 and RSASSA-PSS, keys of the type `ec` with ECDSA, and `ed25519` keys with
//! Ed25519.

use js::error::{ExnThrown, ThrowException};
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use web_globals::crypto::asymmetric::{ed25519_sign, ed25519_verify, PrivateKey, PublicKey};
use web_globals::crypto::digest::{digest_name, hasher, SendDigest};
use web_globals::crypto::ec::{signature_from_der, signature_to_der};
use web_globals::crypto::rsa::{RsaKind, RsaPublicKey};

use super::keys::{key_input, AsymmetricKey, KeyContext};
use super::{
    array_buffer_or_view, byte_source, data_bytes, encode_output, invalid_digest, output,
    OpensslError, OperationError, BUFFER_SOURCE_TYPES,
};
use crate::errors::{validate_string, ErrorKind, NodeError, Thrown};
use crate::stream::state::{StreamState, StreamStateImpl};
use crate::stream::writable_class;

/// `RSA_PKCS1_PADDING`.
pub(super) const PKCS1_PADDING: i32 = 1;
/// `RSA_NO_PADDING`.
pub(super) const NO_PADDING: i32 = 3;
/// `RSA_PKCS1_OAEP_PADDING`.
pub(super) const OAEP_PADDING: i32 = 4;
/// `RSA_PKCS1_PSS_PADDING`.
const PSS_PADDING: i32 = 6;

/// `RSA_PSS_SALTLEN_DIGEST`.
const SALT_DIGEST: i32 = -1;
/// `RSA_PSS_SALTLEN_MAX_SIGN` when signing, and `RSA_PSS_SALTLEN_AUTO` when verifying.
const SALT_AUTO: i32 = -2;
/// The maximum length of a salt, for which `crypto.constants` has no name.
const SALT_MAX: i32 = -3;
/// The length of the digest or the maximum length, whichever is smaller, for which
/// `crypto.constants` has no name.
const SALT_AUTO_DIGEST_MAX: i32 = -4;

const fn provider_error(
    number: &'static str,
    reason: &'static str,
    code: &'static str,
) -> OperationError {
    OperationError::Openssl(OpensslError {
        number,
        library: "Provider routines",
        reason,
        code,
    })
}

const INVALID_PADDING: OperationError = provider_error(
    "1C8000A8",
    "invalid padding mode",
    "ERR_OSSL_INVALID_PADDING_MODE",
);
pub(super) const UNSUPPORTED_PADDING: OperationError = provider_error(
    "1C8000A5",
    "illegal or unsupported padding mode",
    "ERR_OSSL_ILLEGAL_OR_UNSUPPORTED_PADDING_MODE",
);
const INVALID_SALT_LENGTH: OperationError = provider_error(
    "1C800070",
    "invalid salt length",
    "ERR_OSSL_INVALID_SALT_LENGTH",
);
const SALT_TOO_SMALL: OperationError = provider_error(
    "1C8000AC",
    "pss saltlen too small",
    "ERR_OSSL_PSS_SALTLEN_TOO_SMALL",
);
const DIGEST_NOT_ALLOWED: OperationError = provider_error(
    "1C8000AE",
    "digest not allowed",
    "ERR_OSSL_DIGEST_NOT_ALLOWED",
);
const INVALID_DIGEST: OperationError =
    provider_error("1C80007A", "invalid digest", "ERR_OSSL_INVALID_DIGEST");
const KEY_TOO_SMALL: OperationError = OperationError::OpensslStack(OpensslError {
    number: "0200006E",
    library: "rsa routines",
    reason: "data too large for key size",
    code: "ERR_OSSL_RSA_DATA_TOO_LARGE_FOR_KEY_SIZE",
});
const DIGEST_TOO_BIG: OperationError = OperationError::OpensslStack(OpensslError {
    number: "02000070",
    library: "rsa routines",
    reason: "digest too big for rsa key",
    code: "ERR_OSSL_RSA_DIGEST_TOO_BIG_FOR_RSA_KEY",
});
pub(super) const NOT_SUPPORTED_FOR_KEY: OperationError = OperationError::Openssl(OpensslError {
    number: "03000096",
    library: "digital envelope routines",
    reason: "operation not supported for this keytype",
    code: "ERR_OSSL_EVP_OPERATION_NOT_SUPPORTED_FOR_THIS_KEYTYPE",
});

/// The options of a signature that the argument for the key contains.
#[derive(Clone, Copy)]
struct SignatureOptions {
    padding: Option<i32>,
    salt_length: Option<i32>,
    /// Whether an ECDSA signature consists of the integers `r` and `s`, and not of their DER
    /// encoding.
    ieee_p1363: bool,
}

/// `options[name]` as Node.js's `getIntOption` reads it: a 32-bit integer or `undefined`.
fn int_option(
    scope: &Scope<'_>,
    options: Object<'_>,
    name: &'static std::ffi::CStr,
) -> Result<Option<i32>, Thrown> {
    let value = options.get_property(scope, name)?;
    if value.is_undefined() {
        return Ok(None);
    }
    let number = value.is_number().then(|| value.to_number());
    let integer = number.filter(|number| *number == f64::from(*number as i32));
    match integer {
        Some(number) => Ok(Some(number as i32)),
        None => {
            let label = format!("options.{}", name.to_string_lossy());
            Err(NodeError::invalid_arg_value(scope, &label, value, "is invalid").into())
        }
    }
}

/// The options in `key`, the argument for the key. A string or another primitive has none, and
/// `undefined` and `null` are a `TypeError`.
fn signature_options(scope: &Scope<'_>, key: HandleValue<'_>) -> Result<SignatureOptions, Thrown> {
    let Ok(options) = Object::from_raw_value(scope, *key) else {
        if key.is_undefined() || key.is_null() {
            let value = if key.is_null() { "null" } else { "undefined" };
            let message = format!("Cannot read properties of {value} (reading 'padding')");
            return Err(js::error::TypeError(message).throw(scope).into());
        }
        return Ok(SignatureOptions {
            padding: None,
            salt_length: None,
            ieee_p1363: false,
        });
    };
    let padding = int_option(scope, options, c"padding")?;
    let mut salt_length = int_option(scope, options, c"saltLength")?;
    if padding == Some(PSS_PADDING) && salt_length.is_none() {
        salt_length = Some(SALT_AUTO);
    }
    let mut ieee_p1363 = false;
    if !options.is_callable() {
        let value = options.get_property(scope, c"dsaEncoding")?;
        ieee_p1363 = match crate::support::rust_string(scope, value).as_deref() {
            _ if value.is_undefined() => false,
            Some("der") => false,
            Some("ieee-p1363") => true,
            _ => {
                let label = "options.dsaEncoding";
                return Err(NodeError::invalid_arg_value(scope, label, value, "is invalid").into());
            }
        };
    }
    Ok(SignatureOptions {
        padding,
        salt_length,
        ieee_p1363,
    })
}

/// The scheme of an RSA signature.
enum RsaScheme {
    Pkcs1,
    /// `None` is any length, which only a signature that is verified can have.
    Pss(Option<usize>),
}

/// A hash that is signed.
struct Hash<'a> {
    digest: &'a str,
    bytes: Box<[u8]>,
    /// Whether the data is hashed by `sign` or `verify`, which report a digest to which the key isn't
    /// restricted before the other errors.
    one_shot: bool,
}

/// The scheme for a signature of `hash` with `key`.
fn rsa_scheme(
    key: &RsaPublicKey,
    hash: &Hash<'_>,
    options: SignatureOptions,
    signing: bool,
) -> Result<RsaScheme, OperationError> {
    let restriction = match key.kind {
        RsaKind::Pss(restriction) => restriction,
        RsaKind::Unrestricted => None,
    };
    let digest_allowed = restriction.is_none_or(|restriction| restriction.digest == hash.digest);
    if hash.one_shot && !digest_allowed {
        return Err(DIGEST_NOT_ALLOWED);
    }
    let default_padding = match key.kind {
        RsaKind::Unrestricted => PKCS1_PADDING,
        RsaKind::Pss(_) => PSS_PADDING,
    };
    match options.padding.unwrap_or(default_padding) {
        PKCS1_PADDING if key.kind == RsaKind::Unrestricted => return Ok(RsaScheme::Pkcs1),
        PSS_PADDING => {}
        NO_PADDING if key.kind == RsaKind::Unrestricted => return Err(INVALID_PADDING),
        _ => return Err(UNSUPPORTED_PADDING),
    }
    let hash_size = hash.bytes.len();
    let max = key.max_salt_length(hash_size);
    let min = restriction.map(|restriction| usize::from(restriction.salt_length));
    let default_salt = match (options.salt_length, restriction) {
        (Some(length), _) => length,
        (None, Some(restriction)) => restriction.salt_length.into(),
        (None, None) if signing => SALT_DIGEST,
        (None, None) => SALT_AUTO,
    };
    let salt_length = match default_salt {
        SALT_DIGEST => Some(hash_size),
        SALT_AUTO | SALT_AUTO_DIGEST_MAX if min.is_some() && signing => {
            return Err(INVALID_SALT_LENGTH);
        }
        SALT_AUTO | SALT_AUTO_DIGEST_MAX if !signing => None,
        SALT_AUTO | SALT_MAX => Some(max.ok_or(KEY_TOO_SMALL)?),
        SALT_AUTO_DIGEST_MAX => Some(max.ok_or(KEY_TOO_SMALL)?.min(hash_size)),
        length if length >= 0 => Some(length as usize),
        _ => return Err(INVALID_SALT_LENGTH),
    };
    if min
        .zip(salt_length)
        .is_some_and(|(min, length)| length < min)
    {
        return Err(SALT_TOO_SMALL);
    }
    if !digest_allowed {
        return Err(DIGEST_NOT_ALLOWED);
    }
    if restriction.is_some_and(|restriction| restriction.digest != restriction.mgf1_digest) {
        // The `rsa` crate uses the digest of the message for MGF1 too.
        let message = "RSA-PSS keys with another digest for MGF1 are not supported";
        return Err(OperationError::Failed(message));
    }
    Ok(RsaScheme::Pss(salt_length))
}

/// The signature of `hash`.
fn sign_hash(
    key: &PrivateKey,
    hash: &Hash<'_>,
    options: SignatureOptions,
) -> Result<Vec<u8>, OperationError> {
    let (digest, bytes) = (hash.digest, &hash.bytes);
    match key {
        PrivateKey::Rsa(key) => {
            let scheme = rsa_scheme(key.public_key(), hash, options, true)?;
            match scheme {
                RsaScheme::Pkcs1 => key.sign_pkcs1(Some(digest), bytes).ok_or(DIGEST_TOO_BIG),
                RsaScheme::Pss(salt_length) => key
                    .sign_pss(digest, salt_length.unwrap_or(bytes.len()), bytes)
                    .ok_or(KEY_TOO_SMALL),
            }
        }
        PrivateKey::Ec(key) => {
            let mut signature = key.sign(bytes);
            if !options.ieee_p1363 {
                signature = signature.and_then(|signature| signature_to_der(&signature));
            }
            signature.ok_or(OperationError::Failed("Signing failed"))
        }
        PrivateKey::Ed25519(_) | PrivateKey::X25519 { .. } | PrivateKey::Dh(_) => {
            Err(NOT_SUPPORTED_FOR_KEY)
        }
    }
}

/// Whether `signature` is a signature of `hash`.
fn verify_hash(
    key: &PublicKey,
    hash: &Hash<'_>,
    signature: &[u8],
    options: SignatureOptions,
) -> Result<bool, OperationError> {
    let (digest, bytes) = (hash.digest, &hash.bytes);
    match key {
        PublicKey::Rsa(key) => Ok(match rsa_scheme(key, hash, options, false)? {
            RsaScheme::Pkcs1 => key.verify_pkcs1(digest, bytes, signature),
            RsaScheme::Pss(salt_length) => key.verify_pss(digest, salt_length, bytes, signature),
        }),
        PublicKey::Ec(key) if options.ieee_p1363 => Ok(key.verify(bytes, signature)),
        PublicKey::Ec(key) => {
            let signature = signature_from_der(key.curve(), signature);
            Ok(signature.is_some_and(|signature| key.verify(bytes, &signature)))
        }
        PublicKey::Ed25519(_) | PublicKey::X25519(_) | PublicKey::Dh(_) => {
            Err(NOT_SUPPORTED_FOR_KEY)
        }
    }
}

/// The digest of `sign` and `verify` for `key` if they get none: the one to which the key is
/// restricted, or SHA-256.
fn default_digest(key: &PublicKey) -> &'static str {
    match key {
        PublicKey::Rsa(key) => match key.kind {
            RsaKind::Pss(Some(restriction)) => restriction.digest,
            _ => "sha256",
        },
        _ => "sha256",
    }
}

/// The hash of `data` for `sign` and `verify`. `digest` is the canonical name of a digest.
fn hash_data<'a>(digest: &'a str, data: &[u8]) -> Hash<'a> {
    let mut hasher = hasher(digest).expect("the digest is supported");
    hasher.update(data);
    Hash {
        digest,
        bytes: hasher.finalize(),
        one_shot: true,
    }
}

/// The arguments of `sign` and `verify` that they have in common.
struct OneShot {
    digest: Option<&'static str>,
    data: Vec<u8>,
    options: SignatureOptions,
    key: AsymmetricKey,
}

/// `ERR_CRYPTO_SIGN_KEY_REQUIRED`.
fn key_required() -> NodeError {
    NodeError::new(
        ErrorKind::Error,
        "ERR_CRYPTO_SIGN_KEY_REQUIRED",
        "No key provided to sign",
    )
}

/// The arguments of `sign`, or of `verify` if `signature` isn't `None`, checked in the order in which
/// Node.js checks them. Returns them with the signature and the callback.
fn one_shot<'s>(
    scope: &'s Scope<'_>,
    [algorithm, data, key]: [HandleValue<'_>; 3],
    signature: Option<HandleValue<'_>>,
    callback: Option<HandleValue<'_>>,
) -> Result<(OneShot, Vec<u8>, Option<Object<'s>>), Thrown> {
    let algorithm = if algorithm.is_undefined() || algorithm.is_null() {
        None
    } else {
        Some(validate_string(scope, algorithm, "algorithm")?)
    };
    let callback = match callback.filter(|callback| !callback.is_undefined()) {
        Some(callback) => Some(crate::errors::validate_function(
            scope, callback, "callback",
        )?),
        None => None,
    };
    let data = array_buffer_or_view(scope, data, "data", BUFFER_SOURCE_TYPES)?;
    if signature.is_none() && !js::conversion::to_boolean(key) {
        return Err(key_required().into());
    }
    let options = signature_options(scope, key)?;
    // An empty context is the same as no context.
    let mut has_context = false;
    if let Ok(object) = Object::from_raw_value(scope, *key) {
        let context = object.get_property(scope, c"context")?;
        if !context.is_undefined() {
            let view = crate::errors::validate_buffer(scope, context, "options.context")?;
            has_context = view.byte_length() != 0;
        }
    }
    let context = match signature {
        Some(_) => KeyContext::ConsumePublic,
        None => KeyContext::ConsumePrivate,
    };
    let signature = match signature {
        Some(signature) => {
            array_buffer_or_view(scope, signature, "signature", BUFFER_SOURCE_TYPES)?
        }
        None => Vec::new(),
    };
    let key = key_input(scope, key, context, "key")?.read(scope)?;
    let digest = match &algorithm {
        Some(name) => Some(digest_name(name).ok_or_else(|| invalid_digest(name))?),
        None => None,
    };
    if has_context {
        let message = "Context parameter is unsupported";
        return Err(
            NodeError::new(ErrorKind::Error, "ERR_CRYPTO_OPERATION_FAILED", message)
                .native()
                .into(),
        );
    }
    let arguments = OneShot {
        digest,
        data,
        options,
        key,
    };
    Ok((arguments, signature, callback))
}

/// <https://nodejs.org/api/crypto.html#cryptosignalgorithm-data-key-callback>
pub(super) fn sign_one_shot<'s>(
    scope: &'s Scope<'_>,
    arguments: [HandleValue<'_>; 3],
    callback: Option<HandleValue<'_>>,
) -> Result<HandleValue<'s>, Thrown> {
    let (arguments, _, callback) = one_shot(scope, arguments, None, callback)?;
    let AsymmetricKey::Private(key) = &arguments.key else {
        return Err(key_required().into());
    };
    let data = &arguments.data;
    let result = match (&**key, arguments.digest) {
        (PrivateKey::Ed25519(_), Some(_)) => Err(INVALID_DIGEST),
        (PrivateKey::Ed25519(key), None) => Ok(ed25519_sign(key, data)),
        (PrivateKey::X25519 { .. }, _) => Err(NOT_SUPPORTED_FOR_KEY),
        (key, digest) => {
            let digest = digest.unwrap_or_else(|| default_digest(&arguments.key.public_key()));
            sign_hash(key, &hash_data(digest, data), arguments.options)
        }
    };
    super::finish_operation(scope, result, callback, |signature| {
        output(scope, &signature, None)
    })
}

/// <https://nodejs.org/api/crypto.html#cryptoverifyalgorithm-data-key-signature-callback>
pub(super) fn verify_one_shot<'s>(
    scope: &'s Scope<'_>,
    arguments: [HandleValue<'_>; 3],
    signature: HandleValue<'_>,
    callback: Option<HandleValue<'_>>,
) -> Result<HandleValue<'s>, Thrown> {
    let (arguments, signature, callback) = one_shot(scope, arguments, Some(signature), callback)?;
    let key = arguments.key.public_key();
    let data = &arguments.data;
    let result = match (&*key, arguments.digest) {
        (PublicKey::Ed25519(_), Some(_)) => Err(INVALID_DIGEST),
        (PublicKey::Ed25519(key), None) => Ok(ed25519_verify(key, data, &signature)),
        (PublicKey::X25519(_), _) => Err(NOT_SUPPORTED_FOR_KEY),
        (key, digest) => {
            let digest = digest.unwrap_or_else(|| default_digest(key));
            verify_hash(key, &hash_data(digest, data), &signature, arguments.options)
        }
    };
    super::finish_operation(scope, result, callback, |valid| {
        Ok(js::conversion::ToJSVal::to_jsval_throwing(&valid, scope)?)
    })
}

/// The state of a `Sign` or a `Verify`.
#[core_runtime::jsclass(hidden, extends = StreamState)]
pub(crate) struct NativeSigner {
    parent: StreamStateImpl,
    /// The name of the digest and its hasher, or `None` once `sign` or `verify` finished it.
    #[no_trace]
    hasher: Option<(&'static str, Box<dyn SendDigest>)>,
}

#[core_runtime::jsmethods]
impl NativeSigner {}

/// Make `this`, whose state is `state`, a `Sign` or `Verify` of the digest `algorithm`.
fn init_signer(
    scope: &Scope<'_>,
    this: Object<'_>,
    state: NativeSigner<'_>,
    algorithm: HandleValue<'_>,
    options: Option<HandleValue<'_>>,
) -> Result<(), Thrown> {
    let name = validate_string(scope, algorithm, "algorithm")?;
    let hasher = digest_name(&name).and_then(|name| Some((name, hasher(name)?)));
    let hasher = hasher.ok_or_else(|| {
        NodeError::new(
            ErrorKind::TypeError,
            "ERR_CRYPTO_INVALID_DIGEST",
            "Invalid digest",
        )
        .native()
    })?;
    state.data_mut().hasher = Some(hasher);
    writable_class::init(scope, this, options)
}

/// `ERR_CRYPTO_INVALID_STATE`, for a `Sign` or `Verify` that finished.
fn not_initialized() -> NodeError {
    NodeError::new(
        ErrorKind::Error,
        "ERR_CRYPTO_INVALID_STATE",
        "Not initialised",
    )
    .native()
}

/// `ERR_CRYPTO_UNSUPPORTED_OPERATION`, for a key that can only sign a whole message.
fn unsupported_operation() -> NodeError {
    NodeError::new(
        ErrorKind::Error,
        "ERR_CRYPTO_UNSUPPORTED_OPERATION",
        "Unsupported crypto operation",
    )
}

/// The hash of the data of `state`, which can't be used again.
fn finish_hash(state: NativeSigner<'_>) -> Result<Hash<'static>, NodeError> {
    let (digest, hasher) = state.data_mut().hasher.take().ok_or_else(not_initialized)?;
    Ok(Hash {
        digest,
        bytes: hasher.finalize(),
        one_shot: false,
    })
}

#[core_runtime::jsfunction_class(
    name = "Sign",
    extends = "crate::stream::writable_class",
    self_construct,
    state = "NativeSigner",
    invalid_this = "crate::errors::invalid_this"
)]
pub mod sign_class {
    use super::*;

    /// <https://nodejs.org/api/crypto.html#class-sign>
    #[constructor(length = 2)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        algorithm: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        init_signer(scope, this, state_of(scope, this)?, algorithm, options)
    }

    #[method(name = "_write")]
    pub fn write_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        chunk: HandleValue<'_>,
        encoding: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        js::Function::call_by_name(scope, this.handle(), c"update", &[chunk, encoding])?;
        let undefined = HandleValue::undefined();
        js::Function::call(scope, undefined, callback, js::function::EmptyArgs)?;
        Ok(())
    }

    /// <https://nodejs.org/api/crypto.html#signupdatedata-inputencoding>, and the `update` of
    /// `Verify`.
    #[method(length = 2)]
    pub fn update<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        data: HandleValue<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let input = data_bytes(scope, data, encoding, "data")?;
        let state = state_of(scope, this)?;
        let mut data = state.data_mut();
        let (_, hasher) = data.hasher.as_mut().ok_or_else(not_initialized)?;
        input.with(|bytes| hasher.update(bytes));
        Ok(this)
    }

    /// <https://nodejs.org/api/crypto.html#signsignprivatekey-outputencoding>
    #[method(length = 2)]
    pub fn sign<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        private_key: HandleValue<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        if !js::conversion::to_boolean(private_key) {
            return Err(key_required().into());
        }
        let context = KeyContext::ConsumePrivate;
        let input = key_input(scope, private_key, context, "privateKey")?;
        let options = signature_options(scope, private_key)?;
        let key = input.read_private(scope)?;
        if matches!(*key, PrivateKey::Ed25519(_)) {
            return Err(unsupported_operation().into());
        }
        let hash = finish_hash(state_of(scope, this)?)?;
        let signature = sign_hash(&key, &hash, options);
        let signature = signature.map_err(|error| error.throw(scope))?;
        encode_output(scope, &signature, encoding)
    }
}

#[core_runtime::jsfunction_class(
    name = "Verify",
    extends = "crate::stream::writable_class",
    self_construct,
    state = "NativeSigner",
    invalid_this = "crate::errors::invalid_this"
)]
pub mod verify_class {
    use super::*;

    /// <https://nodejs.org/api/crypto.html#class-verify>
    #[constructor(length = 2)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        algorithm: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        init_signer(scope, this, state_of(scope, this)?, algorithm, options)
    }

    /// <https://nodejs.org/api/crypto.html#verifyverifyobject-signature-signatureencoding>
    #[method(length = 3)]
    pub fn verify(
        scope: &Scope<'_>,
        this: Object<'_>,
        key: HandleValue<'_>,
        signature: HandleValue<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<bool, Thrown> {
        let input = key_input(scope, key, KeyContext::ConsumePublic, "key")?;
        let options = signature_options(scope, key)?;
        let encoding = encoding.and_then(|value| crate::support::rust_string(scope, value));
        let signature = byte_source(scope, signature, encoding.as_deref())?.ok_or_else(|| {
            NodeError::invalid_arg_type(scope, "signature", BUFFER_SOURCE_TYPES, signature)
        })?;
        let key = input.read(scope)?.public_key();
        if matches!(*key, PublicKey::Ed25519(_)) {
            return Err(unsupported_operation().into());
        }
        let hash = finish_hash(state_of(scope, this)?)?;
        if let PublicKey::Ec(key) = &*key {
            if options.ieee_p1363 && signature.len() != 2 * key.curve().size() {
                return Err(NodeError::new(
                    ErrorKind::Error,
                    "ERR_CRYPTO_OPERATION_FAILED",
                    "Malformed signature",
                )
                .native()
                .into());
            }
        }
        verify_hash(&key, &hash, &signature, options).map_err(|error| error.throw(scope))
    }
}

/// Register the classes. `Verify.prototype` has the `update` and `_write` of `Sign.prototype`.
pub(super) fn register_classes(scope: &Scope<'_>, global: Object<'_>) -> Result<(), ExnThrown> {
    NativeSigner::add_to_global(scope, global);
    sign_class::register(scope)?;
    verify_class::register(scope)?;
    let sign = sign_class::prototype_object(scope)?;
    let verify = verify_class::prototype_object(scope)?;
    let flags = js::class_spec::JSPROP_ENUMERATE as u32;
    for name in [c"_write", c"update"] {
        verify.define_property(scope, name, sign.get_property(scope, name)?, flags)?;
    }
    Ok(())
}
