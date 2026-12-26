// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `node:crypto`: hashes, HMACs, ciphers, `KeyObject`s, signatures, encryption with RSA keys, key
//! agreement, certificates, the key derivation functions PBKDF2, scrypt, HKDF and Argon2, prime
//! numbers and random values. See <https://nodejs.org/api/crypto.html>.
//!
//! The digests are MD5, RIPEMD-160, SHA-1, the SHA-2 family including SHA-512/224 and SHA-512/256,
//! and SHA3-224, SHA3-256, SHA3-384 and SHA3-512.
//! All operations run on the JS thread, and their callback forms call back in a later turn of the
//! event loop, except that of `randomInt`, which calls back in a tick.

mod argon2;
mod cipher;
mod dh;
mod ecdh;
mod key_encoding;
mod keygen;
mod keys;
mod prime;
mod rsa;
mod sign;
pub(crate) mod x509;

use std::ffi::CStr;

use digest::ExtendableOutput;
use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::{ArrayBufferView, Object};
use platform::tls::PrivateKeyDer;
use sha3::{Shake128, Shake256};
use web_globals::crypto::digest::{
    constant_time_eq, digest_name, hasher, hkdf, hmac, pbkdf2, DynMac, SendDigest,
};

pub(crate) use self::keys::{crypto_key, key_object};
use self::keys::{
    generate_key_bytes, key_input, new_asymmetric_key, new_secret_key, secret_key_bytes,
    AsymmetricKey, KeyContext,
};
use self::rsa::RsaFunction;
use crate::buffer::{decode_bytes, encode_string, new_buffer, Encoding};
use crate::errors::{out_of_range_received, validate_function, ErrorKind, NodeError, Thrown};
use crate::stream::lazy_transform_class;
use crate::stream::state::{StreamState, StreamStateImpl};

/// The supported digest names, as `getHashes` lists them, in byte order as Node.js sorts them.
const HASHES: &[&str] = &[
    "RSA-MD5",
    "RSA-RIPEMD160",
    "RSA-SHA1",
    "RSA-SHA224",
    "RSA-SHA256",
    "RSA-SHA3-224",
    "RSA-SHA3-256",
    "RSA-SHA3-384",
    "RSA-SHA3-512",
    "RSA-SHA384",
    "RSA-SHA512",
    "RSA-SHA512/224",
    "RSA-SHA512/256",
    "md5",
    "ripemd",
    "ripemd160",
    "rmd160",
    "sha1",
    "sha224",
    "sha256",
    "sha3-224",
    "sha3-256",
    "sha3-384",
    "sha3-512",
    "sha384",
    "sha512",
    "sha512-224",
    "sha512-256",
    "shake128",
    "shake256",
];

/// The numbers of `crypto.constants` that come before `defaultCoreCipherList`, in Node.js's order.
const CONSTANTS: &[(&CStr, f64)] = &[
    (c"OPENSSL_VERSION_NUMBER", 810549376.0),
    (c"SSL_OP_ALL", 2147485776.0),
    (c"SSL_OP_ALLOW_NO_DHE_KEX", 1024.0),
    (c"SSL_OP_ALLOW_UNSAFE_LEGACY_RENEGOTIATION", 262144.0),
    (c"SSL_OP_CIPHER_SERVER_PREFERENCE", 4194304.0),
    (c"SSL_OP_CISCO_ANYCONNECT", 32768.0),
    (c"SSL_OP_COOKIE_EXCHANGE", 8192.0),
    (c"SSL_OP_CRYPTOPRO_TLSEXT_BUG", 2147483648.0),
    (c"SSL_OP_DONT_INSERT_EMPTY_FRAGMENTS", 2048.0),
    (c"SSL_OP_LEGACY_SERVER_CONNECT", 4.0),
    (c"SSL_OP_NO_COMPRESSION", 131072.0),
    (c"SSL_OP_NO_ENCRYPT_THEN_MAC", 524288.0),
    (c"SSL_OP_NO_QUERY_MTU", 4096.0),
    (c"SSL_OP_NO_RENEGOTIATION", 1073741824.0),
    (c"SSL_OP_NO_SESSION_RESUMPTION_ON_RENEGOTIATION", 65536.0),
    (c"SSL_OP_NO_SSLv2", 0.0),
    (c"SSL_OP_NO_SSLv3", 33554432.0),
    (c"SSL_OP_NO_TICKET", 16384.0),
    (c"SSL_OP_NO_TLSv1", 67108864.0),
    (c"SSL_OP_NO_TLSv1_1", 268435456.0),
    (c"SSL_OP_NO_TLSv1_2", 134217728.0),
    (c"SSL_OP_NO_TLSv1_3", 536870912.0),
    (c"SSL_OP_PRIORITIZE_CHACHA", 2097152.0),
    (c"SSL_OP_TLS_ROLLBACK_BUG", 8388608.0),
    (c"ENGINE_METHOD_RSA", 1.0),
    (c"ENGINE_METHOD_DSA", 2.0),
    (c"ENGINE_METHOD_DH", 4.0),
    (c"ENGINE_METHOD_RAND", 8.0),
    (c"ENGINE_METHOD_EC", 2048.0),
    (c"ENGINE_METHOD_CIPHERS", 64.0),
    (c"ENGINE_METHOD_DIGESTS", 128.0),
    (c"ENGINE_METHOD_PKEY_METHS", 512.0),
    (c"ENGINE_METHOD_PKEY_ASN1_METHS", 1024.0),
    (c"ENGINE_METHOD_ALL", 65535.0),
    (c"ENGINE_METHOD_NONE", 0.0),
    (c"DH_CHECK_P_NOT_SAFE_PRIME", 2.0),
    (c"DH_CHECK_P_NOT_PRIME", 1.0),
    (c"DH_UNABLE_TO_CHECK_GENERATOR", 4.0),
    (c"DH_NOT_SUITABLE_GENERATOR", 8.0),
    (c"RSA_PKCS1_PADDING", 1.0),
    (c"RSA_SSLV23_PADDING", 2.0),
    (c"RSA_NO_PADDING", 3.0),
    (c"RSA_PKCS1_OAEP_PADDING", 4.0),
    (c"RSA_X931_PADDING", 5.0),
    (c"RSA_PKCS1_PSS_PADDING", 6.0),
    (c"RSA_PSS_SALTLEN_DIGEST", -1.0),
    (c"RSA_PSS_SALTLEN_MAX_SIGN", -2.0),
    (c"RSA_PSS_SALTLEN_AUTO", -2.0),
];

/// The numbers of `crypto.constants` between `defaultCoreCipherList` and `defaultCipherList`.
const VERSION_CONSTANTS: &[(&CStr, f64)] = &[
    (c"TLS1_VERSION", 769.0),
    (c"TLS1_1_VERSION", 770.0),
    (c"TLS1_2_VERSION", 771.0),
    (c"TLS1_3_VERSION", 772.0),
    (c"POINT_CONVERSION_COMPRESSED", 2.0),
    (c"POINT_CONVERSION_UNCOMPRESSED", 4.0),
    (c"POINT_CONVERSION_HYBRID", 6.0),
];

/// `crypto.constants.defaultCoreCipherList` and `crypto.constants.defaultCipherList`.
const DEFAULT_CIPHERS: &str =
    "TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:TLS_AES_128_GCM_SHA256:\
     ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384:\
     ECDHE-ECDSA-AES256-GCM-SHA384:DHE-RSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-SHA256:\
     DHE-RSA-AES128-SHA256:ECDHE-RSA-AES256-SHA384:DHE-RSA-AES256-SHA384:\
     ECDHE-RSA-AES256-SHA256:DHE-RSA-AES256-SHA256:HIGH:!aNULL:!eNULL:!EXPORT:!DES:!RC4:!MD5:\
     !PSK:!SRP:!CAMELLIA";

/// A new `crypto.constants`, with read-only properties and `null` as its prototype.
pub(crate) fn constants<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
    let flags = js::class_spec::JSPROP_ENUMERATE
        | js::class_spec::JSPROP_READONLY
        | js::class_spec::JSPROP_PERMANENT;
    let flags = flags as u32;
    let constants = Object::new_with_null_prototype(scope)?;
    for (name, value) in CONSTANTS {
        constants.define_property(scope, name, *value, flags)?;
    }
    constants.define_property(scope, c"defaultCoreCipherList", DEFAULT_CIPHERS, flags)?;
    for (name, value) in VERSION_CONSTANTS {
        constants.define_property(scope, name, *value, flags)?;
    }
    constants.define_property(scope, c"defaultCipherList", DEFAULT_CIPHERS, flags)?;
    Ok(constants)
}

/// The plain `Error` with `message` that Node.js throws for a failure that has no error code.
fn plain_error(scope: &Scope<'_>, message: &str) -> Thrown {
    let message = std::ffi::CString::new(message).unwrap_or_default();
    js::error::throw_plain_error(scope, &message);
    Thrown::Pending
}

/// `ERR_CRYPTO_OPERATION_FAILED`.
pub(crate) fn operation_failed(message: &str) -> NodeError {
    NodeError::new(ErrorKind::Error, "ERR_CRYPTO_OPERATION_FAILED", message).native()
}

/// `ERR_CRYPTO_INVALID_DIGEST`, the error `createHmac` throws for a digest that isn't supported.
fn invalid_digest(name: &str) -> NodeError {
    NodeError::new(
        ErrorKind::TypeError,
        "ERR_CRYPTO_INVALID_DIGEST",
        format!("Invalid digest: {name}"),
    )
    .native()
}

/// A hasher of a digest that `createHash` and `hash` support. These are the digests of
/// [`web_globals::crypto::digest`], and SHAKE128 and SHAKE256, which HMACs and key derivations don't
/// support. The output length of SHAKE128 and SHAKE256, in bytes, can be chosen.
enum Hasher {
    Fixed(Box<dyn SendDigest>),
    Shake128(Box<Shake128>, usize),
    Shake256(Box<Shake256>, usize),
}

/// The default output length of SHAKE128 in bytes.
const SHAKE128_LENGTH: usize = 16;
/// The default output length of SHAKE256 in bytes.
const SHAKE256_LENGTH: usize = 32;

impl Hasher {
    /// A new hasher of the digest `name`, or `None` for a digest that isn't supported.
    fn new(name: &str) -> Option<Hasher> {
        match name.to_ascii_lowercase().as_str() {
            "shake128" | "shake-128" => Some(Hasher::Shake128(Box::default(), SHAKE128_LENGTH)),
            "shake256" | "shake-256" => Some(Hasher::Shake256(Box::default(), SHAKE256_LENGTH)),
            _ => hasher(name).map(Hasher::Fixed),
        }
    }

    /// Set the output length to `length` bytes, or to the default output length if it is `None`.
    /// Returns whether the digest supports that length.
    fn set_output_length(&mut self, length: Option<f64>) -> bool {
        match self {
            Hasher::Fixed(hasher) => {
                length.is_none_or(|length| length == hasher.output_size() as f64)
            }
            Hasher::Shake128(_, output) => {
                *output = length.map_or(SHAKE128_LENGTH, |length| length as usize);
                true
            }
            Hasher::Shake256(_, output) => {
                *output = length.map_or(SHAKE256_LENGTH, |length| length as usize);
                true
            }
        }
    }

    /// Emit DEP0198 with `--pending-deprecation` if the digest is SHAKE128 or SHAKE256 and `length`,
    /// the output length that was given, is `None`.
    fn warn_without_length(&self, scope: &Scope<'_>, length: Option<f64>) -> Result<(), ExnThrown> {
        if length.is_some()
            || matches!(self, Hasher::Fixed(_))
            || !crate::runtime_flags::get().pending_deprecation
        {
            return Ok(());
        }
        let message = "Creating SHAKE128/256 digests without an explicit options.outputLength is \
                       deprecated.";
        crate::process::deprecate_once(scope, message, "DEP0198")
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            Hasher::Fixed(hasher) => hasher.update(data),
            Hasher::Shake128(hasher, _) => digest::Update::update(&mut **hasher, data),
            Hasher::Shake256(hasher, _) => digest::Update::update(&mut **hasher, data),
        }
    }

    /// The digest of the data, or `None` if it can't be allocated.
    fn finalize(self) -> Option<Vec<u8>> {
        fn extendable(hasher: impl ExtendableOutput, length: usize) -> Option<Vec<u8>> {
            let mut output = js::typedarray::try_zeroed(length)?;
            hasher.finalize_xof_into(&mut output);
            Some(output)
        }
        match self {
            Hasher::Fixed(hasher) => Some(hasher.finalize().into_vec()),
            Hasher::Shake128(hasher, length) => extendable(*hasher, length),
            Hasher::Shake256(hasher, length) => extendable(*hasher, length),
        }
    }
}

impl Clone for Hasher {
    fn clone(&self) -> Self {
        match self {
            Hasher::Fixed(hasher) => Hasher::Fixed(hasher.clone_boxed()),
            Hasher::Shake128(hasher, length) => Hasher::Shake128(hasher.clone(), *length),
            Hasher::Shake256(hasher, length) => Hasher::Shake256(hasher.clone(), *length),
        }
    }
}

/// The `outputLength` of the `options` of a `Hash`, checked as Node.js's `Hash` constructor
/// checks it: `None` if `options` isn't an object or the option is `undefined`, and otherwise a
/// uint32 or `ERR_INVALID_ARG_TYPE`/`ERR_OUT_OF_RANGE`.
fn output_length_option(
    scope: &Scope<'_>,
    options: HandleValue<'_>,
) -> Result<Option<f64>, Thrown> {
    let Ok(options) = Object::from_raw_value(scope, *options) else {
        return Ok(None);
    };
    if options.is_callable() {
        return Ok(None);
    }
    let length = options.get_property(scope, c"outputLength")?;
    if length.is_undefined() {
        return Ok(None);
    }
    let name = "options.outputLength";
    Ok(Some(crate::errors::validate_integer(
        scope,
        length,
        name,
        0.0,
        4294967295.0,
    )?))
}

/// A hasher of the digest `algorithm` for `createHash` and the `Hash` constructor, checked against
/// the `outputLength` of `options` as Node.js's `Hash` constructor checks it.
fn checked_hasher(
    scope: &Scope<'_>,
    algorithm: HandleValue<'_>,
    options: HandleValue<'_>,
) -> Result<Hasher, Thrown> {
    let name = crate::errors::validate_string(scope, algorithm, "algorithm")?;
    let output_length = output_length_option(scope, options)?;
    let Some(mut hasher) = Hasher::new(&name) else {
        return Err(plain_error(scope, "Digest method not supported"));
    };
    set_output_length(scope, &mut hasher, output_length)?;
    hasher.warn_without_length(scope, output_length)?;
    Ok(hasher)
}

/// An error of OpenSSL.
pub(crate) struct OpensslError {
    number: &'static str,
    library: &'static str,
    reason: &'static str,
    code: &'static str,
}

impl OpensslError {
    fn message(&self) -> String {
        let OpensslError {
            number,
            library,
            reason,
            ..
        } = self;
        format!("error:{number}:{library}::{reason}")
    }

    /// Throw the error as [`openssl_error`] does.
    fn throw(&self, scope: &Scope<'_>, with_stack: bool) -> Thrown {
        openssl_error(
            scope,
            self.number,
            self.library,
            self.reason,
            self.code,
            with_stack,
        )
    }
}

/// The failure of an operation with a key.
enum OperationError {
    Openssl(OpensslError),
    /// An error that has an `opensslErrorStack` if it is thrown.
    OpensslStack(OpensslError),
    /// A failure without an error of OpenSSL, for which Node.js throws a plain `Error`.
    Failed(&'static str),
}

impl OperationError {
    fn throw(&self, scope: &Scope<'_>) -> Thrown {
        match self {
            OperationError::Openssl(error) => error.throw(scope, false),
            OperationError::OpensslStack(error) => error.throw(scope, true),
            OperationError::Failed(message) => plain_error(scope, message),
        }
    }

    /// The error that a callback gets, a plain `Error` with only the message, and with the
    /// `opensslErrorStack` if there is one.
    fn to_callback_value<'s>(&self, scope: &'s Scope<'_>) -> HandleValue<'s> {
        match self {
            OperationError::Openssl(error) => {
                plain_error(scope, &error.message());
            }
            OperationError::OpensslStack(error) => {
                plain_error(scope, &error.message());
                add_error_stack(scope, &error.message());
            }
            OperationError::Failed(message) => {
                plain_error(scope, message);
            }
        }
        js::exception::take_pending_or_undefined(scope)
    }
}

/// Add an `opensslErrorStack` with the error `message` to the pending error, which stays pending.
fn add_error_stack(scope: &Scope<'_>, message: &str) -> ExnThrown {
    let error = js::exception::take_pending_or_undefined(scope);
    let add = || -> Result<(), ExnThrown> {
        let object = Object::from_jsval_throwing(scope, error, ())?;
        object.set_property(
            scope,
            c"opensslErrorStack",
            string_array(scope, &[message])?,
        )
    };
    match add() {
        Ok(()) => js::exception::throw_value(scope, error),
        Err(error) => error,
    }
}

/// Return the `result` of an operation, converted with `convert`, or throw its error. If there is a
/// `callback`, return `undefined`, and call it with the result or the error in a later turn of the
/// event loop.
fn finish_operation<'s, T>(
    scope: &'s Scope<'_>,
    result: Result<T, OperationError>,
    callback: Option<Object<'_>>,
    convert: impl FnOnce(T) -> Result<HandleValue<'s>, Thrown>,
) -> Result<HandleValue<'s>, Thrown> {
    let Some(callback) = callback else {
        return convert(result.map_err(|error| error.throw(scope))?);
    };
    match result {
        Ok(value) => defer(scope, callback, convert(value)?)?,
        Err(error) => {
            let error = error.to_callback_value(scope);
            let callback = callback.to_jsval_throwing(scope)?;
            crate::timers::create_immediate(scope, callback, &[error])?;
        }
    }
    Ok(HandleValue::undefined())
}

/// The `Error` that Node.js throws for OpenSSL's error `number`, with `library`, `reason` and
/// `code` as properties. If `with_stack` is set, it also has `opensslErrorStack`, an array of the
/// errors in OpenSSL's queue, which is only this error.
fn openssl_error(
    scope: &Scope<'_>,
    number: &str,
    library: &str,
    reason: &str,
    code: &str,
    with_stack: bool,
) -> Thrown {
    let error = || -> Result<Thrown, ExnThrown> {
        let message = format!("error:{number}:{library}::{reason}");
        let error = js::error::new_error(scope, js::error::JSExnType::JSEXN_ERR, &message)?;
        let object = Object::from_jsval_throwing(scope, error, ())?;
        if with_stack {
            let stack = string_array(scope, &[&message])?;
            object.set_property(scope, c"opensslErrorStack", stack)?;
        }
        object.set_property(scope, c"library", library)?;
        object.set_property(scope, c"reason", reason)?;
        object.set_property(scope, c"code", code)?;
        Ok(js::exception::throw_value(scope, error).into())
    };
    error().unwrap_or_else(Thrown::from)
}

/// A new array of `strings`.
fn string_array<'s>(scope: &'s Scope<'_>, strings: &[&str]) -> Result<js::Array<'s>, ExnThrown> {
    let strings: Vec<HandleValue<'_>> = strings
        .iter()
        .map(|string| js::JSString::from_str(scope, string)?.to_jsval_throwing(scope))
        .collect::<Result<_, _>>()?;
    js::Array::with_contents(scope, &strings)
}

/// Set the output length of `hasher` to the `outputLength` option `length`, or to the default if
/// there is none. A length that the digest doesn't support throws OpenSSL's
/// `ERR_OSSL_EVP_NOT_XOF_OR_INVALID_LENGTH` error, an `Error` with `library`, `reason` and `code`.
fn set_output_length(
    scope: &Scope<'_>,
    hasher: &mut Hasher,
    length: Option<f64>,
) -> Result<(), Thrown> {
    if hasher.set_output_length(length) {
        return Ok(());
    }
    Err(openssl_error(
        scope,
        "030000B2",
        "digital envelope routines",
        "not XOF or invalid length",
        "ERR_OSSL_EVP_NOT_XOF_OR_INVALID_LENGTH",
        false,
    ))
}

/// `ERR_CRYPTO_HASH_FINALIZED`.
fn finalized() -> NodeError {
    NodeError::new(
        ErrorKind::Error,
        "ERR_CRYPTO_HASH_FINALIZED",
        "Digest already called",
    )
}

/// The bytes of a string or of a view, as [`data_bytes`] gives them.
enum DataBytes<'s> {
    Encoded(Vec<u8>),
    View(ArrayBufferView<'s>),
}

impl DataBytes<'_> {
    /// Call `f` with the bytes.
    fn with<R>(&self, f: impl FnOnce(&[u8]) -> R + Send) -> R {
        match self {
            DataBytes::Encoded(bytes) => f(bytes),
            DataBytes::View(view) => view.with_bytes(f),
        }
    }
}

/// The bytes of `data`, a string in `encoding` or a `Buffer`, `TypedArray` or `DataView`. A
/// string in an unknown encoding is UTF-8, and one in hex must have an even length.
fn data_bytes<'s>(
    scope: &'s Scope<'_>,
    data: HandleValue<'_>,
    encoding: Option<HandleValue<'_>>,
    name: &str,
) -> Result<DataBytes<'s>, Thrown> {
    if data.is_string() {
        let encoding_value = encoding.filter(|encoding| encoding.is_string());
        let encoding = match encoding_value {
            Some(encoding) => {
                let name = js::JSString::from_value(scope, encoding)?;
                Encoding::from_js(scope, name)?.unwrap_or_default()
            }
            None => Encoding::Utf8,
        };
        let string = js::JSString::from_value(scope, data)?;
        if encoding == Encoding::Hex && string.len() % 2 != 0 {
            let reason = format!("is invalid for data of length {}", string.len());
            let encoding_value = encoding_value.expect("hex is named");
            return Err(
                NodeError::invalid_arg_value(scope, "encoding", encoding_value, &reason).into(),
            );
        }
        return Ok(DataBytes::Encoded(encode_string(scope, string, encoding)?));
    }
    match ArrayBufferView::from_value(scope, data) {
        Some(view) => Ok(DataBytes::View(view)),
        None => Err(NodeError::invalid_arg_type(
            scope,
            name,
            "of type string or an instance of Buffer, TypedArray, or DataView",
            data,
        )
        .into()),
    }
}

/// The encoding a `digest` method's `outputEncoding` argument names: a truthy value is converted
/// to a string, as Node.js's `digest` converts it. `None` means a `Buffer`, which a falsy value,
/// `buffer` and an unknown encoding select.
fn output_encoding(
    scope: &Scope<'_>,
    encoding: Option<HandleValue<'_>>,
) -> Result<Option<Encoding>, ExnThrown> {
    match encoding.filter(|encoding| js::conversion::to_boolean(*encoding)) {
        Some(encoding) => Encoding::from_js(scope, js::JSString::from_value(scope, encoding)?),
        None => Ok(None),
    }
}

/// `bytes` as a `Buffer`, or as a string in `encoding`.
fn output<'s>(
    scope: &'s Scope<'_>,
    bytes: &[u8],
    encoding: Option<Encoding>,
) -> Result<HandleValue<'s>, Thrown> {
    match encoding {
        Some(encoding) => Ok(decode_bytes(scope, bytes, encoding)?.to_jsval_throwing(scope)?),
        None => Ok(new_buffer(scope, bytes)?.to_jsval_throwing(scope)?),
    }
}

/// `bytes` as a `Buffer`, or as a string if `encoding` is truthy and not `buffer`. An unknown
/// encoding is `ERR_UNKNOWN_ENCODING`.
fn encode_output<'s>(
    scope: &'s Scope<'_>,
    bytes: &[u8],
    encoding: Option<HandleValue<'_>>,
) -> Result<HandleValue<'s>, Thrown> {
    let encoding = match encoding.filter(|encoding| js::conversion::to_boolean(*encoding)) {
        Some(value) => {
            let name = js::JSString::from_value(scope, value)?;
            match Encoding::from_js(scope, name)? {
                Some(encoding) => Some(encoding),
                None if crate::support::is_str(scope, value, c"buffer")? => None,
                None => return Err(crate::buffer::unknown_encoding(scope, value)),
            }
        }
        None => None,
    };
    output(scope, bytes, encoding)
}

/// The hasher of a `Hash` or the HMAC of an `Hmac`.
enum Digester {
    Hash(Hasher),
    Mac(Box<dyn DynMac>),
}

impl Digester {
    fn update(&mut self, data: &[u8]) {
        match self {
            Digester::Hash(hasher) => hasher.update(data),
            Digester::Mac(mac) => mac.update(data),
        }
    }
}

/// The state of a `Hash` or an `Hmac`.
#[core_runtime::jsclass(hidden, extends = StreamState)]
pub(crate) struct NativeHash {
    parent: StreamStateImpl,
    /// The hasher or HMAC, or `None` once `digest` or `_flush` finalized it.
    #[no_trace]
    digester: Option<Digester>,
    /// The digest of a finalized `Hash`, which `digest` returns after `_flush`, and the other way
    /// around. It is empty for an `Hmac`.
    #[no_trace]
    digest: Vec<u8>,
    /// Whether `digest` was called.
    #[no_trace]
    finalized: bool,
}

#[core_runtime::jsmethods]
impl NativeHash {}

impl NativeHashImpl {
    /// The digest of the data. A second call returns the same digest for a `Hash`, and an empty one
    /// for an `Hmac`. Returns `None` if the digest can't be allocated.
    fn finalize(&mut self) -> Option<Vec<u8>> {
        match self.digester.take() {
            Some(Digester::Mac(mac)) => return Some(mac.finalize()),
            Some(Digester::Hash(hasher)) => self.digest = hasher.finalize()?,
            None => {}
        }
        js::typedarray::try_copy(&self.digest)
    }
}

/// Make `this`, whose state is `state`, a `Hash` or `Hmac` with `digester` and `options` as its own
/// `_options`.
fn init_digester(
    scope: &Scope<'_>,
    this: Object<'_>,
    state: NativeHash<'_>,
    digester: Digester,
    options: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    {
        let mut data = state.data_mut();
        data.digester = Some(digester);
        data.digest = Vec::new();
        data.finalized = false;
    }
    lazy_transform_class::init(scope, this, Some(options))
}

/// Make `this` a `Hash` with `hasher` as its state and `options` as its own `_options`.
fn init_hash(
    scope: &Scope<'_>,
    this: Object<'_>,
    hasher: Hasher,
    options: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let state = hash_class::state_of(scope, this)?;
    init_digester(scope, this, state, Digester::Hash(hasher), options)
}

/// A new `Hash` with `hasher` as its state and `options` as its own `_options`.
fn new_hash<'s>(
    scope: &'s Scope<'_>,
    hasher: Hasher,
    options: HandleValue<'_>,
) -> Result<Object<'s>, ExnThrown> {
    let object = hash_class::new_instance(scope)?;
    init_hash(scope, object, hasher, options)?;
    Ok(object)
}

/// Make `this` an `Hmac` of the digest `algorithm` keyed with `key`, with `options` as its own
/// `_options`.
fn init_hmac(
    scope: &Scope<'_>,
    this: Object<'_>,
    algorithm: HandleValue<'_>,
    key: HandleValue<'_>,
    options: Option<HandleValue<'_>>,
) -> Result<(), Thrown> {
    let name = crate::errors::validate_string(scope, algorithm, "hmac")?;
    let encoding = string_option(scope, options, c"encoding", "options.encoding")?;
    let key = secret_key_bytes(scope, key, encoding.as_deref())?;
    let mac = hmac(&name, &key).ok_or_else(|| invalid_digest(&name))?;
    let options = options.unwrap_or(HandleValue::undefined());
    let state = hmac_class::state_of(scope, this)?;
    Ok(init_digester(
        scope,
        this,
        state,
        Digester::Mac(mac),
        options,
    )?)
}

/// Add `data`, a string in `encoding` or a view, to the digester of `state`. Fails with
/// `ERR_CRYPTO_HASH_UPDATE_FAILED` if it was finalized. `name` is the argument that error messages
/// name.
fn update_digester(
    scope: &Scope<'_>,
    state: NativeHash<'_>,
    data: HandleValue<'_>,
    encoding: Option<HandleValue<'_>>,
    name: &str,
) -> Result<(), Thrown> {
    let input = data_bytes(scope, data, encoding, name)?;
    let mut data = state.data_mut();
    let digester = data.digester.as_mut().ok_or_else(|| {
        NodeError::new(
            ErrorKind::Error,
            "ERR_CRYPTO_HASH_UPDATE_FAILED",
            "Hash update failed",
        )
    })?;
    input.with(|bytes| digester.update(bytes));
    Ok(())
}

/// The `update` of `Hash` and `Hmac`: add `data` to `this`, whose state is `state`, and return
/// `this`.
fn update_hash<'s>(
    scope: &Scope<'_>,
    this: Object<'s>,
    state: NativeHash<'_>,
    data: HandleValue<'_>,
    encoding: Option<HandleValue<'_>>,
) -> Result<Object<'s>, Thrown> {
    if state.data().finalized {
        return Err(finalized().into());
    }
    update_digester(scope, state, data, encoding, "data")?;
    Ok(this)
}

/// The `_transform` of `Hash` and `Hmac`: add `chunk` to `state`, and call `callback`, with the
/// error if the hash was finalized.
fn transform_hash(
    scope: &Scope<'_>,
    state: NativeHash<'_>,
    chunk: HandleValue<'_>,
    encoding: HandleValue<'_>,
    callback: HandleValue<'_>,
) -> Result<(), Thrown> {
    let undefined = HandleValue::undefined();
    match update_digester(scope, state, chunk, Some(encoding), "chunk") {
        Ok(()) => js::Function::call(scope, undefined, callback, js::function::EmptyArgs)?,
        Err(Thrown::Node(error)) if error.code == "ERR_CRYPTO_HASH_UPDATE_FAILED" => {
            let error = error.to_value(scope)?;
            js::Function::call(scope, undefined, callback, &[error])?
        }
        Err(error) => return Err(error),
    };
    Ok(())
}

/// The `_flush` of `Hash` and `Hmac`: push the digest of `state` to `this`, and call `callback`.
fn flush_hash(
    scope: &Scope<'_>,
    this: Object<'_>,
    state: NativeHash<'_>,
    callback: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let digest = state.data_mut().finalize();
    let digest = digest.ok_or_else(|| js::error::OutOfMemory.throw(scope))?;
    let digest = new_buffer(scope, &digest)?.to_jsval_throwing(scope)?;
    js::Function::call_by_name(scope, this.handle(), c"push", &[digest])?;
    js::Function::call(
        scope,
        HandleValue::undefined(),
        callback,
        js::function::EmptyArgs,
    )?;
    Ok(())
}

#[core_runtime::jsfunction_class(
    name = "Hash",
    extends = "crate::stream::lazy_transform_class",
    self_construct,
    state = "NativeHash",
    invalid_this = "crate::errors::invalid_this"
)]
pub mod hash_class {
    use super::*;

    /// <https://nodejs.org/api/crypto.html#class-hash>: a hash of the digest `algorithm`.
    /// Emits DEP0179 the first time.
    #[constructor(length = 2)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        algorithm: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        crate::process::deprecate_once(scope, "crypto.Hash constructor is deprecated.", "DEP0179")?;
        let options = options.unwrap_or(HandleValue::undefined());
        let hasher = checked_hasher(scope, algorithm, options)?;
        Ok(init_hash(scope, this, hasher, options)?)
    }

    /// <https://nodejs.org/api/crypto.html#hashcopyoptions>
    #[method(length = 1)]
    pub fn copy<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let mut hasher = {
            let state = state_of(scope, this)?;
            let data = state.data();
            match &data.digester {
                Some(Digester::Hash(hasher)) => hasher.clone(),
                _ => return Err(finalized().into()),
            }
        };
        let options = options.unwrap_or(HandleValue::undefined());
        set_output_length(scope, &mut hasher, output_length_option(scope, options)?)?;
        Ok(new_hash(scope, hasher, options)?)
    }

    #[method(name = "_transform")]
    pub fn transform_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        chunk: HandleValue<'_>,
        encoding: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::transform_hash(scope, state_of(scope, this)?, chunk, encoding, callback)
    }

    #[method(name = "_flush")]
    pub fn flush_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        super::flush_hash(scope, this, state_of(scope, this)?, callback)
    }

    /// <https://nodejs.org/api/crypto.html#hashupdatedata-inputencoding>
    #[method(length = 2)]
    pub fn update<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        data: HandleValue<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::update_hash(scope, this, state_of(scope, this)?, data, encoding)
    }

    /// <https://nodejs.org/api/crypto.html#hashdigestencoding>
    #[method(length = 1)]
    pub fn digest<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let state = state_of(scope, this)?;
        if state.data().finalized {
            return Err(finalized().into());
        }
        let encoding = output_encoding(scope, encoding)?;
        let digest = {
            let mut data = state.data_mut();
            data.finalized = true;
            data.finalize()
        };
        let digest = digest.ok_or_else(|| js::error::OutOfMemory.throw(scope))?;
        output(scope, &digest, encoding)
    }
}

#[core_runtime::jsfunction_class(
    name = "Hmac",
    extends = "crate::stream::lazy_transform_class",
    self_construct,
    state = "NativeHash",
    invalid_this = "crate::errors::invalid_this"
)]
pub mod hmac_class {
    use super::*;

    /// <https://nodejs.org/api/crypto.html#class-hmac>: an HMAC of the digest `algorithm` keyed
    /// with `key`, a secret `KeyObject` or the bytes of a string in `options.encoding`, a
    /// `Buffer`, a `TypedArray`, a `DataView` or an `ArrayBuffer`. Emits DEP0181 the first time.
    #[constructor(length = 3)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        algorithm: HandleValue<'_>,
        key: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        crate::process::deprecate_once(scope, "crypto.Hmac constructor is deprecated.", "DEP0181")?;
        init_hmac(scope, this, algorithm, key, options)
    }

    /// <https://nodejs.org/api/crypto.html#hmacupdatedata-inputencoding>
    #[method(length = 2)]
    pub fn update<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        data: HandleValue<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::update_hash(scope, this, state_of(scope, this)?, data, encoding)
    }

    /// <https://nodejs.org/api/crypto.html#hmacdigestencoding>: after the first call, returns an
    /// empty string if `encoding` is truthy and not the string `buffer`, and an empty `Buffer`
    /// otherwise, as Node.js does.
    #[method(length = 1)]
    pub fn digest<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let state = state_of(scope, this)?;
        if state.data().digester.is_none() {
            state.data_mut().finalized = true;
            let text = match encoding.filter(|encoding| js::conversion::to_boolean(*encoding)) {
                Some(encoding) => !crate::support::is_str(scope, encoding, c"buffer")?,
                None => false,
            };
            if text {
                return Ok(js::JSString::empty(scope).to_jsval_throwing(scope)?);
            }
            return Ok(new_buffer(scope, &[])?.to_jsval_throwing(scope)?);
        }
        let encoding = output_encoding(scope, encoding)?;
        let digest = {
            let mut data = state.data_mut();
            data.finalized = true;
            data.finalize()
        };
        let digest = digest.ok_or_else(|| js::error::OutOfMemory.throw(scope))?;
        output(scope, &digest, encoding)
    }

    #[method(name = "_flush")]
    pub fn flush_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        super::flush_hash(scope, this, state_of(scope, this)?, callback)
    }

    #[method(name = "_transform")]
    pub fn transform_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        chunk: HandleValue<'_>,
        encoding: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::transform_hash(scope, state_of(scope, this)?, chunk, encoding, callback)
    }
}

/// `options[name]` as a string, or `None` if `options` is `undefined` or `null` or the option is
/// `undefined` or `null`, as Node.js's `getStringOption` reads it. A value that isn't a string is
/// `ERR_INVALID_ARG_TYPE` naming `label`.
fn string_option(
    scope: &Scope<'_>,
    options: Option<HandleValue<'_>>,
    name: &'static std::ffi::CStr,
    label: &str,
) -> Result<Option<String>, Thrown> {
    let Some(options) = options.and_then(|options| Object::from_raw_value(scope, *options).ok())
    else {
        return Ok(None);
    };
    let value = options.get_property(scope, name)?;
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    Ok(Some(crate::errors::validate_string(scope, value, label)?))
}

/// The bytes of `value`, a string in `encoding`, an `ArrayBuffer`, `SharedArrayBuffer` or
/// `ArrayBufferView`, or `None` for other values. A string is UTF-8 if `encoding` is `None`, empty
/// or `buffer`, and an unknown encoding is `ERR_UNKNOWN_ENCODING`, as `Buffer.from` throws it.
fn byte_source(
    scope: &Scope<'_>,
    value: HandleValue<'_>,
    encoding: Option<&str>,
) -> Result<Option<Vec<u8>>, Thrown> {
    if value.is_string() {
        let encoding = match encoding {
            None | Some("" | "buffer") => Encoding::Utf8,
            Some(name) => match Encoding::parse(name) {
                Some(encoding) => encoding,
                None => {
                    let name = name.to_jsval_throwing(scope)?;
                    return Err(crate::buffer::unknown_encoding(scope, name));
                }
            },
        };
        let string = js::JSString::from_value(scope, value)?;
        return Ok(Some(encode_string(scope, string, encoding)?));
    }
    match Object::from_raw_value(scope, *value) {
        Ok(object) => Ok(js::typedarray::copy_buffer_source_bytes(scope, object)?),
        Err(_) => Ok(None),
    }
}

/// Register the classes of `node:crypto`.
pub(crate) fn register_classes(scope: &Scope<'_>, global: Object<'_>) -> Result<(), ExnThrown> {
    NativeHash::add_to_global(scope, global);
    hash_class::register(scope)?;
    hmac_class::register(scope)?;
    cipher::register_classes(scope, global)?;
    keys::register_classes(scope, global)?;
    sign::register_classes(scope, global)?;
    ecdh::register_classes(scope, global)?;
    dh::register_classes(scope, global)?;
    x509::register_classes(scope, global)
}

/// The private key in the PEM file `pem`, which can be encrypted with `passphrase`, for a TLS session,
/// or the error that Node.js throws for the `key` option. An encrypted key without a passphrase is
/// decrypted with the empty passphrase.
pub(crate) fn tls_private_key(
    scope: &Scope<'_>,
    pem: &[u8],
    passphrase: Option<&str>,
) -> Result<PrivateKeyDer<'static>, Thrown> {
    let passphrase = passphrase.unwrap_or_default().as_bytes();
    let key = key_encoding::read_private_pem(pem, Some(passphrase));
    match key.map_err(|error| keys::throw_read_error(scope, error))? {
        AsymmetricKey::Private(key) => Ok(PrivateKeyDer::Pkcs8(key.to_pkcs8().into())),
        AsymmetricKey::Public(_) => unreachable!("only private keys are read"),
    }
}

/// Node.js's `assertSize`: `value`, a number of elements of `element_size` bytes, as a byte count
/// from 0 to 2^31 - 1, not yet rounded down.
fn validate_size(
    scope: &Scope<'_>,
    value: HandleValue<'_>,
    name: &str,
    element_size: usize,
) -> Result<f64, Thrown> {
    if !value.is_number() {
        return Err(NodeError::invalid_arg_type(scope, name, "of type number", value).into());
    }
    let number = value.to_number() * element_size as f64;
    if !(0.0..=2147483647.0).contains(&number) {
        return Err(NodeError::out_of_range(
            name,
            ">= 0 && <= 2147483647",
            &out_of_range_received(number),
        )
        .into());
    }
    Ok(number)
}

/// Check the `options` of `randomUUID` and `randomUUIDv7`. `disableEntropyCache` has no effect, as
/// random bytes aren't cached.
fn check_uuid_options(scope: &Scope<'_>, options: Option<HandleValue<'_>>) -> Result<(), Thrown> {
    let Some(options) = options.filter(|options| !options.is_undefined()) else {
        return Ok(());
    };
    let options = crate::errors::validate_plain_object(scope, options, "options", false)?;
    let disable = options.get_property(scope, c"disableEntropyCache")?;
    if !disable.is_undefined() {
        crate::errors::validate_boolean(scope, disable, "options.disableEntropyCache")?;
    }
    Ok(())
}

/// Call `callback` with `null` and `value` in a later turn of the event loop, as `setImmediate`
/// does.
fn defer(scope: &Scope<'_>, callback: Object<'_>, value: HandleValue<'_>) -> Result<(), ExnThrown> {
    let callback = callback.to_jsval_throwing(scope)?;
    crate::timers::create_immediate(scope, callback, &[HandleValue::null(), value])?;
    Ok(())
}

/// The failure of a key derivation.
enum DeriveError {
    /// An error Node.js throws before it starts the derivation, even for the callback forms.
    Invalid(NodeError),
    /// OpenSSL's failure to derive the key, which Node.js reports as a plain `Error` with the
    /// message "Deriving bits failed", thrown by the synchronous forms and passed to the callback
    /// by the others.
    Failed,
    /// A failed allocation of the derivation's memory, which is reported as `Failed` is, with
    /// OpenSSL's message for a failed allocation.
    OutOfMemory,
}

impl DeriveError {
    /// The message of the plain `Error` of `Failed` and `OutOfMemory`.
    fn message(&self) -> &'static CStr {
        match self {
            DeriveError::OutOfMemory => c"error:078C0100:common libcrypto routines::malloc failure",
            _ => c"Deriving bits failed",
        }
    }
}

impl From<NodeError> for DeriveError {
    fn from(error: NodeError) -> Self {
        DeriveError::Invalid(error)
    }
}

/// PBKDF2 as RFC 8018 defines it, with HMAC of the digest `name` as the pseudorandom function.
fn pbkdf2_bytes(
    name: &str,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    length: usize,
) -> Result<Vec<u8>, DeriveError> {
    let digest = digest_name(name).ok_or_else(|| invalid_digest(name))?;
    if length == 0 {
        return Err(DeriveError::Failed);
    }
    let mut output = js::typedarray::try_zeroed(length).ok_or(DeriveError::OutOfMemory)?;
    pbkdf2(digest, password, salt, iterations, &mut output).ok_or(DeriveError::Failed)?;
    Ok(output)
}

/// HKDF as RFC 5869 defines it, with HMAC of the digest `name`. A length above 255 times the
/// digest's size is `ERR_CRYPTO_INVALID_KEYLEN`.
fn hkdf_bytes(
    name: &str,
    key: &[u8],
    salt: &[u8],
    info: &[u8],
    length: usize,
) -> Result<Vec<u8>, DeriveError> {
    let digest = digest_name(name).ok_or_else(|| invalid_digest(name))?;
    let size = web_globals::with_digest!(digest, |D| <D as digest::Digest>::output_size());
    if length > 255 * size {
        return Err(NodeError::new(
            ErrorKind::RangeError,
            "ERR_CRYPTO_INVALID_KEYLEN",
            "Invalid key length",
        )
        .native()
        .into());
    }
    if length == 0 {
        return Err(DeriveError::Failed);
    }
    let mut output = js::typedarray::try_zeroed(length).ok_or(DeriveError::OutOfMemory)?;
    hkdf(digest, key, salt, info, &mut output).ok_or(DeriveError::Failed)?;
    Ok(output)
}

/// The parameters of scrypt, as Node.js's `scrypt` options give them.
#[derive(Clone, Copy)]
struct ScryptParams {
    cost: u64,
    block_size: u64,
    parallelization: u64,
    max_memory: f64,
}

impl Default for ScryptParams {
    fn default() -> Self {
        ScryptParams {
            cost: 16384,
            block_size: 8,
            parallelization: 1,
            max_memory: (32 << 20) as f64,
        }
    }
}

/// `ERR_CRYPTO_INVALID_SCRYPT_PARAMS`, with OpenSSL's reason if it has one.
fn invalid_scrypt_params(memory: bool) -> NodeError {
    let message = if memory {
        "Invalid scrypt params: error:030000AC:digital envelope routines::memory limit exceeded"
    } else {
        "Invalid scrypt params"
    };
    NodeError::new(
        ErrorKind::RangeError,
        "ERR_CRYPTO_INVALID_SCRYPT_PARAMS",
        message,
    )
    .native()
}

/// Check `params` as OpenSSL's `EVP_PBE_scrypt_ex` does: `N` must be a power of two of at least
/// 2, `r` and `p` must not be 0, `p * r` must be below 2^30, `N` below 2^(16 * r), the `p` blocks
/// of `128 * r` bytes at most `i32::MAX` bytes, and those blocks with the `32 * r * (N + 2)` words
/// of the mixing vectors at most `maxmem` bytes, or the address space if that is smaller.
fn check_scrypt_params(params: &ScryptParams) -> Result<(), NodeError> {
    let ScryptParams {
        cost: n,
        block_size: r,
        parallelization: p,
        max_memory,
    } = *params;
    if r == 0 || p == 0 || n < 2 || n & (n - 1) != 0 {
        return Err(invalid_scrypt_params(false));
    }
    const PR_MAX: u64 = (1 << 30) - 1;
    if p > PR_MAX / r || (16 * r <= 63 && n >= 1 << (16 * r)) {
        return Err(invalid_scrypt_params(true));
    }
    let blocks = p * 128 * r;
    if blocks > i32::MAX as u64 || n + 2 > u64::MAX / 128 / r {
        return Err(invalid_scrypt_params(true));
    }
    let vectors = 32 * r * (n + 2) * 4;
    let max_memory = (max_memory as u64).min(usize::MAX as u64);
    match blocks.checked_add(vectors) {
        Some(total) if total <= max_memory => Ok(()),
        _ => Err(invalid_scrypt_params(true)),
    }
}

/// The Salsa20/8 core of RFC 7914 applied to `block` in place.
fn salsa20_8(block: &mut [u32; 16]) {
    use salsa20::cipher::StreamCipherCore;
    let mut output =
        salsa20::cipher::Block::<salsa20::SalsaCore<salsa20::cipher::consts::U4>>::default();
    salsa20::SalsaCore::<salsa20::cipher::consts::U4>::from_raw_state(*block)
        .write_keystream_block(&mut output);
    for (word, bytes) in block.iter_mut().zip(output.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*bytes);
    }
}

/// scryptBlockMix of RFC 7914 on the `2 * r` blocks of 16 words in `input`, written to `output`.
fn block_mix(input: &[u32], output: &mut [u32], r: usize) {
    let mut x: [u32; 16] = input[(2 * r - 1) * 16..].try_into().expect("16 words");
    for i in 0..2 * r {
        for (word, other) in x.iter_mut().zip(&input[i * 16..(i + 1) * 16]) {
            *word ^= other;
        }
        salsa20_8(&mut x);
        let target = if i % 2 == 0 { i / 2 } else { r + i / 2 };
        output[target * 16..(target + 1) * 16].copy_from_slice(&x);
    }
}

/// scryptROMix of RFC 7914 on `block`, `128 * r` bytes, with the cost `n`. Fails if allocating
/// the `32 * r * (n + 2)` words it uses fails.
fn ro_mix(block: &mut [u8], r: usize, n: usize) -> Result<(), DeriveError> {
    let words = 32 * r;
    let zeroed = |length: Option<usize>| {
        length
            .and_then(crate::support::try_filled_vec::<u32>)
            .ok_or(DeriveError::OutOfMemory)
    };
    let mut x = zeroed(Some(words))?;
    for (word, chunk) in x.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*chunk);
    }
    let mut v = zeroed(words.checked_mul(n))?;
    let mut y = zeroed(Some(words))?;
    for i in 0..n {
        v[i * words..(i + 1) * words].copy_from_slice(&x);
        block_mix(&x, &mut y, r);
        std::mem::swap(&mut x, &mut y);
    }
    for _ in 0..n {
        let last = (2 * r - 1) * 16;
        let j = (u64::from(x[last]) | (u64::from(x[last + 1]) << 32)) as usize & (n - 1);
        for (word, other) in x.iter_mut().zip(&v[j * words..(j + 1) * words]) {
            *word ^= other;
        }
        block_mix(&x, &mut y, r);
        std::mem::swap(&mut x, &mut y);
    }
    for (chunk, word) in block.as_chunks_mut::<4>().0.iter_mut().zip(x) {
        *chunk = word.to_le_bytes();
    }
    Ok(())
}

/// scrypt as RFC 7914 defines it, with parameters [`check_scrypt_params`] accepted.
fn scrypt_bytes(
    password: &[u8],
    salt: &[u8],
    params: &ScryptParams,
    length: usize,
) -> Result<Vec<u8>, DeriveError> {
    check_scrypt_params(params)?;
    if length == 0 {
        return Ok(Vec::new());
    }
    let r = params.block_size as usize;
    let p = params.parallelization as usize;
    let mut blocks = pbkdf2_bytes("sha256", password, salt, 1, p * 128 * r)?;
    for block in blocks.chunks_exact_mut(128 * r) {
        ro_mix(block, r, params.cost as usize)?;
    }
    pbkdf2_bytes("sha256", password, &blocks, 1, length)
}

/// The types [`array_buffer_or_view`] takes, as the `pbkdf2` and `scrypt` errors list them.
const BUFFER_SOURCE_TYPES: &str =
    "of type string or an instance of ArrayBuffer, Buffer, TypedArray, or DataView";

/// The bytes of the argument `value`, named `name`, as Node.js's `getArrayBufferOrView` takes
/// them: a string in UTF-8 or a buffer. Other values are `ERR_INVALID_ARG_TYPE` with `expected` as
/// the expected types.
fn array_buffer_or_view(
    scope: &Scope<'_>,
    value: HandleValue<'_>,
    name: &str,
    expected: &str,
) -> Result<Vec<u8>, Thrown> {
    byte_source(scope, value, None)?
        .ok_or_else(|| NodeError::invalid_arg_type(scope, name, expected, value).into())
}

/// Node.js's `validateInt32` of the argument `value`, named `name`, with the minimum `min`.
fn validate_int32(
    scope: &Scope<'_>,
    value: HandleValue<'_>,
    name: &str,
    min: f64,
) -> Result<f64, Thrown> {
    crate::errors::validate_integer(scope, value, name, min, 2147483647.0)
}

/// Node.js's `validateUint32` of the argument `value`, named `name`.
fn validate_uint32(scope: &Scope<'_>, value: HandleValue<'_>, name: &str) -> Result<u64, Thrown> {
    Ok(crate::errors::validate_integer(scope, value, name, 0.0, 4294967295.0)? as u64)
}

/// The scrypt parameters `options` gives, checked as Node.js's `scrypt` checks them.
fn scrypt_options(scope: &Scope<'_>, options: HandleValue<'_>) -> Result<ScryptParams, Thrown> {
    let mut params = ScryptParams::default();
    let Ok(options) = Object::from_raw_value(scope, *options) else {
        return Ok(params);
    };
    let pairs: [(&std::ffi::CStr, &str, &std::ffi::CStr, &str); 3] = [
        (c"N", "N", c"cost", "cost"),
        (c"r", "r", c"blockSize", "blockSize"),
        (c"p", "p", c"parallelization", "parallelization"),
    ];
    for (index, (short, short_name, long, long_name)) in pairs.into_iter().enumerate() {
        let mut value = None;
        let given = options.get_property(scope, short)?;
        if !given.is_undefined() {
            value = Some(validate_uint32(scope, given, short_name)?);
        }
        let given_long = options.get_property(scope, long)?;
        if !given_long.is_undefined() {
            if value.is_some() {
                return Err(NodeError::new(
                    ErrorKind::TypeError,
                    "ERR_INCOMPATIBLE_OPTION_PAIR",
                    format!(
                        "Option \"{short_name}\" cannot be used in combination with option \
                         \"{long_name}\""
                    ),
                )
                .into());
            }
            value = Some(validate_uint32(scope, given_long, long_name)?);
        }
        if let Some(value) = value.filter(|value| *value != 0) {
            match index {
                0 => params.cost = value,
                1 => params.block_size = value,
                _ => params.parallelization = value,
            }
        }
    }
    let max_memory = options.get_property(scope, c"maxmem")?;
    if !max_memory.is_undefined() {
        let max_memory = crate::errors::validate_integer(
            scope,
            max_memory,
            "maxmem",
            0.0,
            crate::errors::MAX_SAFE_INTEGER,
        )?;
        if max_memory != 0.0 {
            params.max_memory = max_memory;
        }
    }
    Ok(params)
}

/// The derived key `bytes` as a `Buffer`, or as an `ArrayBuffer` if `array_buffer`.
fn derived_key<'s>(
    scope: &'s Scope<'_>,
    bytes: &[u8],
    array_buffer: bool,
) -> Result<HandleValue<'s>, ExnThrown> {
    if array_buffer {
        js::ArrayBuffer::with_data(scope, bytes)?.to_jsval_throwing(scope)
    } else {
        new_buffer(scope, bytes)?.to_jsval_throwing(scope)
    }
}

/// Return the result of a synchronous key derivation as [`derived_key`] converts it.
fn derived_sync<'s>(
    scope: &'s Scope<'_>,
    result: Result<Vec<u8>, DeriveError>,
    array_buffer: bool,
) -> Result<HandleValue<'s>, Thrown> {
    match result {
        Ok(bytes) => Ok(derived_key(scope, &bytes, array_buffer)?),
        Err(DeriveError::Invalid(error)) => Err(error.into()),
        Err(error) => {
            js::error::throw_plain_error(scope, error.message());
            Err(Thrown::Pending)
        }
    }
}

/// Pass the result of a key derivation to `callback` in a later turn of the event loop: `null`
/// and the key as [`derived_key`] converts it, or the error of a failed derivation. An
/// [`DeriveError::Invalid`] error is thrown instead.
fn derived_async(
    scope: &Scope<'_>,
    result: Result<Vec<u8>, DeriveError>,
    callback: Object<'_>,
    array_buffer: bool,
) -> Result<(), Thrown> {
    let value = match result {
        Ok(bytes) => derived_key(scope, &bytes, array_buffer)?,
        Err(DeriveError::Invalid(error)) => return Err(error.into()),
        Err(error) => {
            js::error::throw_plain_error(scope, error.message());
            let error = js::exception::take_pending_or_undefined(scope);
            let callback = callback.to_jsval_throwing(scope)?;
            crate::timers::create_immediate(scope, callback, &[error])?;
            return Ok(());
        }
    };
    Ok(defer(scope, callback, value)?)
}

/// The arguments `password`, `salt`, `iterations` and `keylen` in `args` and `digest` of `pbkdf2`
/// and `pbkdf2Sync`, checked as Node.js's `check` in `lib/internal/crypto/pbkdf2.js` checks them,
/// and a function that derives the key.
fn pbkdf2_args(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    digest: HandleValue<'_>,
) -> Result<impl FnOnce() -> Result<Vec<u8>, DeriveError>, Thrown> {
    let digest = crate::errors::validate_string(scope, digest, "digest")?;
    let password = array_buffer_or_view(scope, arg(args, 0), "password", BUFFER_SOURCE_TYPES)?;
    let salt = array_buffer_or_view(scope, arg(args, 1), "salt", BUFFER_SOURCE_TYPES)?;
    let iterations = validate_int32(scope, arg(args, 2), "iterations", 1.0)?;
    let keylen = validate_int32(scope, arg(args, 3), "keylen", 0.0)?;
    Ok(move || {
        pbkdf2_bytes(
            &digest,
            &password,
            &salt,
            iterations as u32,
            keylen as usize,
        )
    })
}

/// The arguments `password`, `salt` and `keylen` in `args` and `options` of `scrypt` and
/// `scryptSync`, checked as Node.js's `check` in `lib/internal/crypto/scrypt.js` checks them, and
/// a function that derives the key.
fn scrypt_args(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
    options: HandleValue<'_>,
) -> Result<impl FnOnce() -> Result<Vec<u8>, DeriveError>, Thrown> {
    let password = array_buffer_or_view(scope, arg(args, 0), "password", BUFFER_SOURCE_TYPES)?;
    let salt = array_buffer_or_view(scope, arg(args, 1), "salt", BUFFER_SOURCE_TYPES)?;
    let keylen = validate_int32(scope, arg(args, 2), "keylen", 0.0)?;
    let params = scrypt_options(scope, options)?;
    Ok(move || scrypt_bytes(&password, &salt, &params, keylen as usize))
}

/// The arguments `digest`, `ikm`, `salt`, `info` and `keylen` in `args` of `hkdf` and `hkdfSync`,
/// checked as Node.js's `validateParameters` in `lib/internal/crypto/hkdf.js` checks them, and a
/// function that derives the key.
fn hkdf_args(
    scope: &Scope<'_>,
    args: &[HandleValue<'_>],
) -> Result<impl FnOnce() -> Result<Vec<u8>, DeriveError>, Thrown> {
    let [digest, key, salt, info, length] = [0, 1, 2, 3, 4].map(|index| arg(args, index));
    let digest = crate::errors::validate_string(scope, digest, "digest")?;
    let key = match key_object(scope, key) {
        Some(_) => secret_key_bytes(scope, key, None)?,
        None => {
            let expected = "of type string or an instance of SecretKeyObject, ArrayBuffer, \
                            TypedArray, DataView, or Buffer";
            array_buffer_or_view(scope, key, "ikm", expected)?
        }
    };
    let expected = "of type string or an instance of ArrayBuffer, TypedArray, DataView, or Buffer";
    let salt = array_buffer_or_view(scope, salt, "salt", expected)?;
    let info = array_buffer_or_view(scope, info, "info", expected)?;
    let length = crate::errors::validate_integer(scope, length, "length", 0.0, 2147483647.0)?;
    if info.len() > 1024 {
        return Err(NodeError::out_of_range(
            "info",
            "must not contain more than 1024 bytes",
            &out_of_range_received(info.len() as f64),
        )
        .into());
    }
    Ok(move || hkdf_bytes(&digest, &key, &salt, &info, length as usize))
}

/// A view of the bytes `randomFill` and `randomFillSync` fill in `buffer`, and the size of its
/// elements: `buffer` itself if it is an `ArrayBufferView`, and a `Uint8Array` over it if it is an
/// `ArrayBuffer` or a `SharedArrayBuffer`. Other values are `ERR_INVALID_ARG_TYPE`.
fn fill_target<'s>(
    scope: &'s Scope<'_>,
    buffer: HandleValue<'_>,
) -> Result<(ArrayBufferView<'s>, usize), Thrown> {
    if let Ok(object) = Object::from_raw_value(scope, *buffer) {
        if let Some(view) = ArrayBufferView::from_object(object) {
            return Ok((view, view.view_kind().element_size()));
        }
        let whole = if let Ok(array_buffer) = object.cast::<js::ArrayBuffer>() {
            Some(js::Uint8Array::with_buffer_to_end(scope, array_buffer, 0)?)
        } else if let Ok(shared) = object.cast::<js::SharedArrayBuffer>() {
            Some(js::Uint8Array::with_buffer_to_end(scope, shared, 0)?)
        } else {
            None
        };
        if let Some(whole) = whole {
            return Ok((whole.as_array_buffer_view(), 1));
        }
    }
    let expected = "an instance of ArrayBuffer or ArrayBufferView";
    Err(NodeError::invalid_arg_type(scope, "buf", expected, buffer).into())
}

/// Argument `index` of `args`, or `undefined` if there are fewer arguments.
fn arg<'a>(args: &[HandleValue<'a>], index: usize) -> HandleValue<'a> {
    args.get(index).copied().unwrap_or(HandleValue::undefined())
}

/// A random integer from `0` up to, but excluding, `range`, without bias.
fn random_below(range: u64) -> u64 {
    let limit = u64::MAX - u64::MAX % range;
    loop {
        let mut bytes = [0u8; 8];
        platform::random::fill(&mut bytes);
        let value = u64::from_le_bytes(bytes);
        if value < limit {
            return value % range;
        }
    }
}

#[core_runtime::jsmodule(node_args, name = "node:crypto", default_namespace)]
pub mod module {
    use super::*;

    pub use super::cipher::cipheriv_class as Cipheriv;
    pub use super::cipher::decipheriv_class as Decipheriv;
    pub use super::dh::dh_class as DiffieHellman;
    pub use super::dh::dh_group_class as DiffieHellmanGroup;
    pub use super::ecdh::ecdh_class as ECDH;
    pub use super::hash_class as Hash;
    pub use super::hmac_class as Hmac;
    pub use super::keys::KeyObject;
    pub use super::sign::sign_class as Sign;
    pub use super::sign::verify_class as Verify;
    pub use super::x509::X509Certificate;

    /// <https://nodejs.org/api/crypto.html#cryptocreatesecretkeykey-encoding>
    #[function(length = 2)]
    pub fn create_secret_key<'s>(
        scope: &'s Scope<'_>,
        key: HandleValue<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let encoding = match encoding.filter(|encoding| encoding.is_string()) {
            Some(encoding) => Some(String::from_jsval(scope, encoding, ())?),
            None => None,
        };
        let bytes = byte_source(scope, key, encoding.as_deref())?.ok_or_else(|| {
            let expected = "an instance of ArrayBuffer, Buffer, TypedArray, or DataView";
            NodeError::invalid_arg_type(scope, "key", expected, key)
        })?;
        Ok(new_secret_key(scope, bytes)?)
    }

    /// <https://nodejs.org/api/crypto.html#cryptocreatepublickeykey>
    #[function(length = 1)]
    pub fn create_public_key<'s>(
        scope: &'s Scope<'_>,
        key: HandleValue<'_>,
    ) -> Result<Object<'s>, Thrown> {
        let key = key_input(scope, key, KeyContext::CreatePublic, "key")?.read(scope)?;
        let key = AsymmetricKey::Public(key.public_key());
        Ok(new_asymmetric_key(scope, key)?)
    }

    /// <https://nodejs.org/api/crypto.html#cryptocreateprivatekeykey>
    #[function(length = 1)]
    pub fn create_private_key<'s>(
        scope: &'s Scope<'_>,
        key: HandleValue<'_>,
    ) -> Result<Object<'s>, Thrown> {
        let key = key_input(scope, key, KeyContext::CreatePrivate, "key")?.read(scope)?;
        Ok(new_asymmetric_key(scope, key)?)
    }

    /// <https://nodejs.org/api/crypto.html#cryptogeneratekeytype-options-callback>: generates the key
    /// synchronously, and calls `callback` in a later turn of the event loop.
    #[function(length = 3)]
    pub fn generate_key(scope: &Scope<'_>, args: RestArgs<HandleValue<'_>>) -> Result<(), Thrown> {
        let (mut options, mut callback) = (arg(&args, 1), arg(&args, 2));
        if js::function::is_callable(options) {
            callback = options;
            options = HandleValue::undefined();
        }
        let callback = validate_function(scope, callback, "callback")?;
        let bytes = generate_key_bytes(scope, arg(&args, 0), options)?;
        let key = new_secret_key(scope, bytes)?.to_jsval_throwing(scope)?;
        Ok(defer(scope, callback, key)?)
    }

    /// <https://nodejs.org/api/crypto.html#cryptogeneratekeysynctype-options>
    #[function(length = 2)]
    pub fn generate_key_sync<'s>(
        scope: &'s Scope<'_>,
        kind: HandleValue<'_>,
        options: HandleValue<'_>,
    ) -> Result<Object<'s>, Thrown> {
        let bytes = generate_key_bytes(scope, kind, options)?;
        Ok(new_secret_key(scope, bytes)?)
    }

    /// <https://nodejs.org/api/crypto.html#cryptocreatecipherivalgorithm-key-iv-options>
    #[function(length = 4)]
    pub fn create_cipheriv<'s>(
        scope: &'s Scope<'_>,
        cipher: HandleValue<'_>,
        key: HandleValue<'_>,
        iv: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let args = cipher::CipherArgs {
            cipher,
            key,
            iv,
            options,
        };
        cipher::new_cipheriv(scope, args)
    }

    /// <https://nodejs.org/api/crypto.html#cryptocreatedecipherivalgorithm-key-iv-options>
    #[function(length = 4)]
    pub fn create_decipheriv<'s>(
        scope: &'s Scope<'_>,
        cipher: HandleValue<'_>,
        key: HandleValue<'_>,
        iv: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let args = cipher::CipherArgs {
            cipher,
            key,
            iv,
            options,
        };
        cipher::new_decipheriv(scope, args)
    }

    /// <https://nodejs.org/api/crypto.html#cryptogetciphers>
    pub fn get_ciphers<'s>(scope: &'s Scope<'_>) -> Result<js::Array<'s>, ExnThrown> {
        cipher::cipher_names(scope)
    }

    /// <https://nodejs.org/api/crypto.html#cryptogetcipherinfonameornid-options>
    #[function(length = 2)]
    pub fn get_cipher_info<'s>(
        scope: &'s Scope<'_>,
        name_or_nid: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        cipher::cipher_info(scope, name_or_nid, options)
    }

    /// <https://nodejs.org/api/crypto.html#cryptopbkdf2password-salt-iterations-keylen-digest-callback>:
    /// derives the key synchronously, and calls `callback` in a later turn of the event loop.
    #[function(length = 6)]
    pub fn pbkdf2(scope: &Scope<'_>, args: RestArgs<HandleValue<'_>>) -> Result<(), Thrown> {
        let (mut digest, mut callback) = (arg(&args, 4), arg(&args, 5));
        if js::function::is_callable(digest) {
            callback = digest;
            digest = HandleValue::undefined();
        }
        let derive = pbkdf2_args(scope, &args, digest)?;
        let callback = validate_function(scope, callback, "callback")?;
        derived_async(scope, derive(), callback, false)
    }

    /// <https://nodejs.org/api/crypto.html#cryptopbkdf2syncpassword-salt-iterations-keylen-digest>
    #[function(length = 5)]
    pub fn pbkdf2_sync<'s>(
        scope: &'s Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let derive = pbkdf2_args(scope, &args, arg(&args, 4))?;
        derived_sync(scope, derive(), false)
    }

    /// <https://nodejs.org/api/crypto.html#cryptoscryptpassword-salt-keylen-options-callback>:
    /// derives the key synchronously, and calls `callback` in a later turn of the event loop.
    #[function(length = 4)]
    pub fn scrypt(scope: &Scope<'_>, args: RestArgs<HandleValue<'_>>) -> Result<(), Thrown> {
        let (options, callback) = if args.len() <= 4 {
            (HandleValue::undefined(), arg(&args, 3))
        } else {
            (arg(&args, 3), arg(&args, 4))
        };
        let derive = scrypt_args(scope, &args, options)?;
        let callback = validate_function(scope, callback, "callback")?;
        derived_async(scope, derive(), callback, false)
    }

    /// <https://nodejs.org/api/crypto.html#cryptoscryptsyncpassword-salt-keylen-options>
    #[function(length = 3)]
    pub fn scrypt_sync<'s>(
        scope: &'s Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let derive = scrypt_args(scope, &args, arg(&args, 3))?;
        derived_sync(scope, derive(), false)
    }

    /// <https://nodejs.org/api/crypto.html#cryptohkdfdigest-ikm-salt-info-keylen-callback>:
    /// derives the key synchronously, and calls `callback` with an `ArrayBuffer` in a later turn
    /// of the event loop.
    #[function(length = 6)]
    pub fn hkdf(scope: &Scope<'_>, args: RestArgs<HandleValue<'_>>) -> Result<(), Thrown> {
        let derive = hkdf_args(scope, &args)?;
        let callback = validate_function(scope, arg(&args, 5), "callback")?;
        derived_async(scope, derive(), callback, true)
    }

    /// <https://nodejs.org/api/crypto.html#cryptohkdfsyncdigest-ikm-salt-info-keylen>: the key as
    /// an `ArrayBuffer`.
    #[function(length = 5)]
    pub fn hkdf_sync<'s>(
        scope: &'s Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let derive = hkdf_args(scope, &args)?;
        derived_sync(scope, derive(), true)
    }

    /// <https://nodejs.org/api/crypto.html#cryptocreatehashalgorithm-options>
    #[function(length = 2)]
    pub fn create_hash<'s>(
        scope: &'s Scope<'_>,
        algorithm: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let options = options.unwrap_or(HandleValue::undefined());
        let hasher = checked_hasher(scope, algorithm, options)?;
        Ok(new_hash(scope, hasher, options)?)
    }

    /// <https://nodejs.org/api/crypto.html#cryptocreatehmacalgorithm-key-options>
    #[function(length = 3)]
    pub fn create_hmac<'s>(
        scope: &'s Scope<'_>,
        algorithm: HandleValue<'s>,
        key: HandleValue<'s>,
        options: Option<HandleValue<'s>>,
    ) -> Result<Object<'s>, Thrown> {
        let hmac = hmac_class::new_instance(scope)?;
        init_hmac(scope, hmac, algorithm, key, options)?;
        Ok(hmac)
    }

    /// <https://nodejs.org/api/crypto.html#cryptohashalgorithm-data-outputencoding>: the digest of
    /// `data` in one call, as hex unless `options`, or its `outputEncoding`, names another encoding
    /// or `buffer`. For a digest other than SHAKE128 and SHAKE256, an `outputLength` other than the
    /// digest's length is an error.
    #[function(length = 3)]
    pub fn hash<'s>(
        scope: &'s Scope<'_>,
        algorithm: HandleValue<'_>,
        data: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let name = crate::errors::validate_string(scope, algorithm, "algorithm")?;
        if !data.is_string() && ArrayBufferView::from_value(scope, data).is_none() {
            return Err(NodeError::invalid_arg_type(
                scope,
                "input",
                "of type string or an instance of Buffer, TypedArray, or DataView",
                data,
            )
            .into());
        }
        let mut output_length = None;
        let encoding = match options.filter(|options| !options.is_undefined()) {
            Some(options) if options.is_string() => Some(options),
            Some(options) => {
                let options =
                    crate::errors::validate_plain_object(scope, options, "options", false)?;
                output_length = Some(options.get_property(scope, c"outputLength")?)
                    .filter(|length| !length.is_undefined());
                Some(options.get_property(scope, c"outputEncoding")?)
                    .filter(|encoding| !encoding.is_undefined() && !encoding.is_null())
            }
            None => None,
        };
        // `None` stands for a `Buffer`.
        let encoding = match encoding {
            None => Some(Encoding::Hex),
            Some(encoding) => {
                let name = crate::errors::validate_string(scope, encoding, "outputEncoding")?;
                match Encoding::parse(&name) {
                    Some(encoding) => Some(encoding),
                    None if name.is_empty() => Some(Encoding::Utf8),
                    None if name.eq_ignore_ascii_case("buffer") => None,
                    None => {
                        let reason = "is invalid";
                        return Err(NodeError::invalid_arg_value(
                            scope,
                            "outputEncoding",
                            encoding,
                            reason,
                        )
                        .into());
                    }
                }
            }
        };
        // Adding 0 turns -0 into 0.
        let output_length = match output_length {
            Some(length) => {
                let name = "outputLength";
                Some(crate::errors::validate_integer(scope, length, name, 0.0, 4294967295.0)? + 0.0)
            }
            None => None,
        };
        let Some(mut hasher) = Hasher::new(&name) else {
            return Err(plain_error(
                scope,
                &format!("Digest method {name} is not supported"),
            ));
        };
        if !hasher.set_output_length(output_length) {
            let length = output_length.unwrap_or_default();
            let message =
                format!("Output length {length} is invalid for {name}, which does not support XOF");
            return Err(plain_error(scope, &message));
        }
        hasher.warn_without_length(scope, output_length)?;
        data_bytes(scope, data, None, "data")?.with(|bytes| hasher.update(bytes));
        let digest = hasher
            .finalize()
            .ok_or_else(|| js::error::OutOfMemory.throw(scope))?;
        match encoding {
            Some(encoding) => Ok(decode_bytes(scope, &digest, encoding)?.to_jsval_throwing(scope)?),
            None => Ok(new_buffer(scope, &digest)?.to_jsval_throwing(scope)?),
        }
    }

    /// <https://nodejs.org/api/crypto.html#cryptocreatesignalgorithm-options>
    #[function(length = 2)]
    pub fn create_sign<'s>(
        scope: &'s Scope<'_>,
        algorithm: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let sign = super::sign::sign_class::new_instance(scope)?;
        super::sign::sign_class::init(scope, sign, algorithm, options)?;
        Ok(sign)
    }

    /// <https://nodejs.org/api/crypto.html#cryptocreateverifyalgorithm-options>
    #[function(length = 2)]
    pub fn create_verify<'s>(
        scope: &'s Scope<'_>,
        algorithm: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let verify = super::sign::verify_class::new_instance(scope)?;
        super::sign::verify_class::init(scope, verify, algorithm, options)?;
        Ok(verify)
    }

    /// <https://nodejs.org/api/crypto.html#cryptosignalgorithm-data-key-callback>: signs on the JS
    /// thread, and calls `callback` in a later turn of the event loop.
    #[function(length = 4)]
    pub fn sign<'s>(
        scope: &'s Scope<'_>,
        algorithm: HandleValue<'_>,
        data: HandleValue<'_>,
        key: HandleValue<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        super::sign::sign_one_shot(scope, [algorithm, data, key], callback)
    }

    /// <https://nodejs.org/api/crypto.html#cryptoverifyalgorithm-data-key-signature-callback>:
    /// verifies on the JS thread, and calls `callback` in a later turn of the event loop.
    #[function(length = 5)]
    pub fn verify<'s>(
        scope: &'s Scope<'_>,
        algorithm: HandleValue<'_>,
        data: HandleValue<'_>,
        key: HandleValue<'_>,
        signature: HandleValue<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        super::sign::verify_one_shot(scope, [algorithm, data, key], signature, callback)
    }

    /// <https://nodejs.org/api/crypto.html#cryptopublicencryptkey-buffer>
    #[function(length = 2)]
    pub fn public_encrypt<'s>(
        scope: &'s Scope<'_>,
        key: HandleValue<'_>,
        buffer: HandleValue<'_>,
    ) -> Result<HandleValue<'s>, Thrown> {
        rsa::call(scope, RsaFunction::PublicEncrypt, key, buffer)
    }

    /// <https://nodejs.org/api/crypto.html#cryptopublicdecryptkey-buffer>
    #[function(length = 2)]
    pub fn public_decrypt<'s>(
        scope: &'s Scope<'_>,
        key: HandleValue<'_>,
        buffer: HandleValue<'_>,
    ) -> Result<HandleValue<'s>, Thrown> {
        rsa::call(scope, RsaFunction::PublicDecrypt, key, buffer)
    }

    /// <https://nodejs.org/api/crypto.html#cryptoprivateencryptprivatekey-buffer>
    #[function(length = 2)]
    pub fn private_encrypt<'s>(
        scope: &'s Scope<'_>,
        key: HandleValue<'_>,
        buffer: HandleValue<'_>,
    ) -> Result<HandleValue<'s>, Thrown> {
        rsa::call(scope, RsaFunction::PrivateEncrypt, key, buffer)
    }

    /// <https://nodejs.org/api/crypto.html#cryptoprivatedecryptprivatekey-buffer>
    #[function(length = 2)]
    pub fn private_decrypt<'s>(
        scope: &'s Scope<'_>,
        key: HandleValue<'_>,
        buffer: HandleValue<'_>,
    ) -> Result<HandleValue<'s>, Thrown> {
        rsa::call(scope, RsaFunction::PrivateDecrypt, key, buffer)
    }

    /// <https://nodejs.org/api/crypto.html#cryptogeneratekeypairtype-options-callback>: generates the
    /// key pair synchronously, and calls `callback` in a later turn of the event loop.
    #[function(length = 3)]
    pub fn generate_key_pair(
        scope: &Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let (mut options, mut callback) = (arg(&args, 1), arg(&args, 2));
        if js::function::is_callable(options) {
            callback = options;
            options = HandleValue::undefined();
        }
        let callback = validate_function(scope, callback, "callback")?;
        let request = keygen::key_pair_request(scope, arg(&args, 0), options)?;
        let error = match keygen::generate(&request) {
            Ok(key) => match keygen::key_pair_values(scope, &request, key) {
                Ok([public, private]) => {
                    let callback = callback.to_jsval_throwing(scope)?;
                    let args = [HandleValue::null(), public, private];
                    crate::timers::create_immediate(scope, callback, &args)?;
                    return Ok(());
                }
                Err(error) => {
                    error.throw(scope);
                    js::exception::take_pending_or_undefined(scope)
                }
            },
            Err(error) => error.to_callback_value(scope),
        };
        let callback = callback.to_jsval_throwing(scope)?;
        crate::timers::create_immediate(scope, callback, &[error])?;
        Ok(())
    }

    /// <https://nodejs.org/api/crypto.html#cryptogeneratekeypairsynctype-options>
    #[function(length = 2)]
    pub fn generate_key_pair_sync<'s>(
        scope: &'s Scope<'_>,
        kind: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let options = options.unwrap_or(HandleValue::undefined());
        let request = keygen::key_pair_request(scope, kind, options)?;
        let key = keygen::generate(&request).map_err(|error| error.throw(scope))?;
        let [public, private] = keygen::key_pair_values(scope, &request, key)?;
        let pair = Object::new_plain(scope)?;
        pair.set_property(scope, c"publicKey", public)?;
        pair.set_property(scope, c"privateKey", private)?;
        Ok(pair)
    }

    /// <https://nodejs.org/api/crypto.html#cryptodiffiehellmanoptions-callback>: computes the secret
    /// on the JS thread, and calls `callback` in a later turn of the event loop.
    #[function(length = 2)]
    pub fn diffie_hellman<'s>(
        scope: &'s Scope<'_>,
        options: HandleValue<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        ecdh::diffie_hellman(scope, options, callback)
    }

    /// <https://nodejs.org/api/crypto.html#cryptocreateecdhcurvename>
    #[function(name = "createECDH", length = 1)]
    pub fn create_ecdh<'s>(
        scope: &'s Scope<'_>,
        curve: HandleValue<'_>,
    ) -> Result<Object<'s>, Thrown> {
        let object = ecdh::ecdh_class::new_instance(scope)?;
        ecdh::ecdh_class::init(scope, object, curve)?;
        Ok(object)
    }

    /// <https://nodejs.org/api/crypto.html#cryptocreatediffiehellmanprime-primeencoding-generator-generatorencoding>
    /// and <https://nodejs.org/api/crypto.html#cryptocreatediffiehellmanprimelength-generator>, which
    /// generates a safe prime on the JS thread.
    #[function(length = 4)]
    pub fn create_diffie_hellman<'s>(
        scope: &'s Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let object = dh::dh_class::new_instance(scope)?;
        let [prime, prime_encoding, generator, encoding] = [0, 1, 2, 3].map(|n| arg(&args, n));
        dh::dh_class::init(scope, object, prime, prime_encoding, generator, encoding)?;
        Ok(object)
    }

    /// <https://nodejs.org/api/crypto.html#cryptogenerateprimesize-options-callback>: generates the
    /// prime on the JS thread, and calls `callback` in a later turn of the event loop.
    #[function(length = 3)]
    pub fn generate_prime(
        scope: &Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        prime::generate(scope, [0, 1, 2].map(|index| arg(&args, index)))
    }

    /// <https://nodejs.org/api/crypto.html#cryptogenerateprimesyncsize-options>
    #[function(length = 1)]
    pub fn generate_prime_sync<'s>(
        scope: &'s Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        prime::generate_sync(scope, arg(&args, 0), arg(&args, 1))
    }

    /// <https://nodejs.org/api/crypto.html#cryptocheckprimecandidate-options-callback>: checks the
    /// candidate on the JS thread, and calls `callback` in a later turn of the event loop.
    #[function(length = 1)]
    pub fn check_prime(scope: &Scope<'_>, args: RestArgs<HandleValue<'_>>) -> Result<(), Thrown> {
        prime::check(scope, [0, 1, 2].map(|index| arg(&args, index)))
    }

    /// <https://nodejs.org/api/crypto.html#cryptocheckprimesynccandidate-options>
    #[function(length = 1)]
    pub fn check_prime_sync(
        scope: &Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<bool, Thrown> {
        prime::check_sync(scope, arg(&args, 0), arg(&args, 1))
    }

    /// <https://nodejs.org/api/crypto.html#cryptoargon2algorithm-parameters-callback>: derives the key
    /// synchronously, and calls `callback` in a later turn of the event loop.
    #[function(length = 3)]
    pub fn argon2(
        scope: &Scope<'_>,
        algorithm: HandleValue<'_>,
        parameters: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let derive = argon2::argon2_args(scope, algorithm, parameters)?;
        let callback = validate_function(scope, callback, "callback")?;
        derived_async(scope, derive(), callback, false)
    }

    /// <https://nodejs.org/api/crypto.html#cryptoargon2syncalgorithm-parameters>
    #[function(length = 2)]
    pub fn argon2_sync<'s>(
        scope: &'s Scope<'_>,
        algorithm: HandleValue<'_>,
        parameters: HandleValue<'_>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let derive = argon2::argon2_args(scope, algorithm, parameters)?;
        derived_sync(scope, derive(), false)
    }

    /// <https://nodejs.org/api/crypto.html#cryptogetcurves>
    pub fn get_curves<'s>(scope: &'s Scope<'_>) -> Result<js::Array<'s>, ExnThrown> {
        string_array(scope, ecdh::CURVES)
    }

    /// <https://nodejs.org/api/crypto.html#cryptogethashes>
    pub fn get_hashes<'s>(scope: &'s Scope<'_>) -> Result<js::Array<'s>, ExnThrown> {
        string_array(scope, HASHES)
    }

    /// <https://nodejs.org/api/crypto.html#cryptorandombytessize-callback>
    #[function(length = 2)]
    pub fn random_bytes<'s>(
        scope: &'s Scope<'_>,
        size: HandleValue<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let size = validate_size(scope, size, "size", 1)? as usize;
        let callback = match callback.filter(|callback| !callback.is_undefined()) {
            Some(callback) => Some(validate_function(scope, callback, "callback")?),
            None => None,
        };
        let buffer = crate::buffer::new_buffer_with(scope, size, platform::random::fill)?;
        let buffer = buffer.to_jsval_throwing(scope)?;
        if let Some(callback) = callback {
            defer(scope, callback, buffer)?;
            return Ok(HandleValue::undefined());
        }
        Ok(buffer)
    }

    /// <https://nodejs.org/api/crypto.html#cryptorandomfillsyncbuffer-offset-size>: `offset` and
    /// `size` count elements of a typed array, and bytes otherwise.
    pub fn random_fill_sync<'s>(
        scope: &'s Scope<'_>,
        buffer: HandleValue<'s>,
        offset: Option<HandleValue<'_>>,
        size: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let (view, element_size) = fill_target(scope, buffer)?;
        let length = view.byte_length();
        let offset = match offset.filter(|offset| !offset.is_undefined()) {
            Some(offset) => {
                if !offset.is_number() {
                    let error =
                        NodeError::invalid_arg_type(scope, "offset", "of type number", offset);
                    return Err(error.into());
                }
                let bytes = offset.to_number() * element_size as f64;
                if !(0.0..=length.min(2147483647) as f64).contains(&bytes) {
                    let range = format!(">= 0 && <= {}", length.min(2147483647));
                    return Err(NodeError::out_of_range(
                        "offset",
                        &range,
                        &out_of_range_received(bytes),
                    )
                    .into());
                }
                bytes as usize
            }
            None => 0,
        };
        let size = match size.filter(|size| !size.is_undefined()) {
            Some(size) => {
                let size = validate_size(scope, size, "size", element_size)?;
                if offset as f64 + size > length as f64 {
                    return Err(NodeError::out_of_range(
                        "size + offset",
                        &format!("<= {length}"),
                        &out_of_range_received(offset as f64 + size),
                    )
                    .into());
                }
                size as usize
            }
            None => length - offset,
        };
        view.with_bytes_mut(|bytes| platform::random::fill(&mut bytes[offset..offset + size]));
        Ok(buffer)
    }

    /// <https://nodejs.org/api/crypto.html#cryptorandomfillbuffer-offset-size-callback>
    #[function(length = 4)]
    pub fn random_fill(
        scope: &Scope<'_>,
        buffer: HandleValue<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        fill_target(scope, buffer)?;
        let Some((callback, sizes)) = args.split_last() else {
            return Err(NodeError::invalid_arg_type(
                scope,
                "callback",
                "of type function",
                HandleValue::undefined(),
            )
            .into());
        };
        let callback = validate_function(scope, *callback, "callback")?;
        let buffer = scope.root_value(buffer.get());
        let filled =
            random_fill_sync(scope, buffer, sizes.first().copied(), sizes.get(1).copied())?;
        defer(scope, callback, filled)?;
        Ok(())
    }

    /// <https://nodejs.org/api/crypto.html#cryptorandomuuidoptions>
    #[function(name = "randomUUID", length = 1)]
    pub fn random_uuid(
        scope: &Scope<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<String, Thrown> {
        check_uuid_options(scope, options)?;
        Ok(web_globals::crypto::random_uuid())
    }

    /// <https://nodejs.org/api/crypto.html#cryptorandomuuidv7options>
    #[function(name = "randomUUIDv7", length = 1)]
    pub fn random_uuid_v7(
        scope: &Scope<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<String, Thrown> {
        check_uuid_options(scope, options)?;
        Ok(platform::random::uuid_v7())
    }

    /// <https://nodejs.org/api/crypto.html#cryptogetfips>: 0, as there is no FIPS mode.
    pub fn get_fips() -> i32 {
        0
    }

    /// <https://nodejs.org/api/crypto.html#cryptosetfipsbool>: enabling the FIPS mode throws
    /// `ERR_CRYPTO_FIPS_UNAVAILABLE`.
    pub fn set_fips(value: HandleValue<'_>) -> Result<(), Thrown> {
        if js::conversion::to_boolean(value) {
            return Err(NodeError::new(
                ErrorKind::Error,
                "ERR_CRYPTO_FIPS_UNAVAILABLE",
                "Cannot set FIPS mode in a non-FIPS build.",
            )
            .into());
        }
        Ok(())
    }

    /// <https://nodejs.org/api/crypto.html#cryptosecureheapused>: the values of a Node.js process
    /// without a secure heap.
    pub fn secure_heap_used<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
        let usage = Object::new_plain(scope)?;
        for (name, value) in [
            (c"total", 0.0),
            (c"used", 0.0),
            (c"utilization", f64::NAN),
            (c"min", 2.0),
        ] {
            usage.set_property(scope, name, value)?;
        }
        Ok(usage)
    }

    /// <https://nodejs.org/api/crypto.html#cryptorandomintmin-max-callback>: `min` may be left
    /// out. The callback gets `undefined` and the integer.
    #[function(length = 3)]
    pub fn random_int<'s>(
        scope: &'s Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let undefined = HandleValue::undefined();
        let (mut min, mut max, mut callback) = (arg(&args, 0), arg(&args, 1), arg(&args, 2));
        let min_left_out = max.is_undefined() || js::function::is_callable(max);
        if min_left_out {
            callback = max;
            max = min;
            min = scope.root_value(js::value::from_f64(0.0));
        }
        let callback = if callback.is_undefined() {
            None
        } else {
            Some(validate_function(scope, callback, "callback")?)
        };
        let safe_integer = |value: HandleValue<'_>, name: &str| -> Result<f64, Thrown> {
            let number = value.is_number().then(|| value.to_number());
            match number.filter(|n| n.fract() == 0.0 && n.abs() <= crate::errors::MAX_SAFE_INTEGER)
            {
                Some(number) => Ok(number),
                None => {
                    Err(NodeError::invalid_arg_type(scope, name, "a safe integer", value).into())
                }
            }
        };
        let min = safe_integer(min, "min")?;
        let max = safe_integer(max, "max")?;
        if max <= min {
            return Err(NodeError::out_of_range(
                "max",
                &format!("greater than the value of \"min\" ({min})"),
                &out_of_range_received(max),
            )
            .into());
        }
        let range = max - min;
        if range > 281474976710655.0 {
            let name = if min_left_out { "max" } else { "max - min" };
            return Err(NodeError::out_of_range(
                name,
                "<= 281474976710655",
                &out_of_range_received(range),
            )
            .into());
        }
        let value = min + random_below(range as u64) as f64;
        let value = scope.root_value(js::value::from_f64(value));
        if let Some(callback) = callback {
            let callback = callback.to_jsval_throwing(scope)?;
            js::jobs::queue_tick(scope, callback, &[undefined, value])?;
            return Ok(undefined);
        }
        Ok(value)
    }

    /// <https://nodejs.org/api/crypto.html#cryptotimingsafeequala-b>: compares every byte,
    /// whatever the result. An argument of the wrong type gets the message of Node.js's C++
    /// check, which doesn't describe the value.
    #[function(length = 0)]
    pub fn timing_safe_equal(
        scope: &Scope<'_>,
        a: HandleValue<'_>,
        b: HandleValue<'_>,
    ) -> Result<bool, Thrown> {
        let source = |value: HandleValue<'_>, name: &str| -> Result<Object<'_>, Thrown> {
            Object::from_raw_value(scope, *value)
                .ok()
                .filter(|object| js::typedarray::is_buffer_source(*object))
                .ok_or_else(|| {
                    let message = format!(
                        "The \"{name}\" argument must be an instance of ArrayBuffer, Buffer, \
                         TypedArray, or DataView."
                    );
                    NodeError::new(ErrorKind::TypeError, "ERR_INVALID_ARG_TYPE", message).into()
                })
        };
        let a = source(a, "buf1")?;
        let b = source(b, "buf2")?;
        let equal = js::typedarray::with_buffer_source_bytes_pair(a, b, |a, b| {
            (a.len() == b.len()).then(|| constant_time_eq(a, b))
        });
        equal.flatten().ok_or_else(|| {
            NodeError::new(
                ErrorKind::RangeError,
                "ERR_CRYPTO_TIMING_SAFE_EQUAL_LENGTH",
                "Input buffers must have the same byte length",
            )
            .into()
        })
    }

    /// <https://nodejs.org/api/crypto.html#cryptogetrandomvaluestypedarray>: the global
    /// `crypto.getRandomValues`.
    pub fn get_random_values<'s>(
        scope: &'s Scope<'_>,
        array: HandleValue<'s>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        let Some(view) = ArrayBufferView::from_value(scope, array) else {
            return Err(web_globals::dom_exception::throw_dom_exception(
                scope,
                "TypeMismatchError",
                web_globals::crypto::TYPE_MISMATCH_MESSAGE,
            ));
        };
        web_globals::crypto::get_random_values(view)
            .map_err(|error| js::error::ThrowException::throw(error, scope))?;
        Ok(array)
    }
}

/// <https://nodejs.org/api/crypto.html#cryptocreatediffiehellmangroupname>
fn create_diffie_hellman_group(
    scope: &Scope<'_>,
    args: js::function::CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<js::native::Value, ExnThrown> {
    let object = dh::dh_group_class::new_instance(scope)?;
    dh::dh_group_class::init(scope, object, args.get(0)).map_err(|error| error.throw(scope))?;
    object.to_jsval_raw_throwing(scope)
}

/// Register `node:crypto`, whose `webcrypto` is the global `crypto`.
pub(crate) fn register_module(scope: &Scope<'_>, name: &'static str) -> bool {
    let overrides = || -> Result<Vec<(&'static str, HandleValue<'_>)>, ExnThrown> {
        let crypto = match web_globals::crypto::crypto_object(scope) {
            Some(crypto) => crypto.to_jsval_throwing(scope)?,
            None => HandleValue::undefined(),
        };
        let constants = constants(scope)?.to_jsval_throwing(scope)?;
        // Both names are the same function in Node.js.
        let group = js::Function::new_callback(
            scope,
            c"createDiffieHellmanGroup",
            1,
            create_diffie_hellman_group,
            (),
        )?;
        let group = group.to_jsval_throwing(scope)?;
        let mut overrides = vec![
            ("webcrypto", crypto),
            ("constants", constants),
            ("createDiffieHellmanGroup", group),
            ("getDiffieHellman", group),
        ];
        if let Some(subtle) = web_globals::crypto::subtle_object(scope) {
            overrides.push(("subtle", subtle.to_jsval_throwing(scope)?));
        }
        Ok(overrides)
    };
    let Ok(overrides) = overrides() else {
        return false;
    };
    if !crate::stub::register_implemented_with::<module::js_module>(scope, name, &overrides) {
        return false;
    }
    define_promisify_args(scope, name).is_ok() && define_random_bytes_aliases(scope, name).is_ok()
}

/// Make the promisified `generateKeyPair` fulfill with an object of the two keys.
fn define_promisify_args(scope: &Scope<'_>, name: &str) -> Result<(), ExnThrown> {
    let Some(namespace) = core_runtime::module::builtin_namespace(scope, name)? else {
        return Ok(());
    };
    let function = namespace.get_property(scope, c"generateKeyPair")?;
    match Object::from_raw_value(scope, *function) {
        Ok(function) => {
            crate::util::define_promisify_args(scope, function, &["publicKey", "privateKey"])
        }
        Err(_) => Ok(()),
    }
}

/// Define the deprecated aliases of `randomBytes`, `pseudoRandomBytes`, `prng` and `rng`, as
/// non-enumerable properties of the module's `default` export, as Node.js does. They aren't
/// named exports. With `--pending-deprecation`, calling one emits DEP0115.
fn define_random_bytes_aliases(scope: &Scope<'_>, name: &str) -> Result<(), ExnThrown> {
    let Some(namespace) = core_runtime::module::builtin_namespace(scope, name)? else {
        return Ok(());
    };
    let Ok(crypto) = Object::from_raw_value(scope, *namespace.get_property(scope, c"default")?)
    else {
        return Ok(());
    };
    let random_bytes = crypto.get_property(scope, c"randomBytes")?;
    for (alias, message) in [
        (
            c"pseudoRandomBytes",
            "crypto.pseudoRandomBytes is deprecated.",
        ),
        (c"prng", "crypto.prng is deprecated."),
        (c"rng", "crypto.rng is deprecated."),
    ] {
        if !crate::runtime_flags::get().pending_deprecation {
            crypto.define_property(scope, alias, random_bytes, 0)?;
            continue;
        }
        let message = message.to_jsval_throwing(scope)?;
        let code = "DEP0115".to_jsval_throwing(scope)?;
        let deprecated =
            crate::util::module::deprecate(scope, random_bytes, Some(message), Some(code), None)
                .map_err(|error| error.throw(scope))?;
        crypto.define_property(scope, alias, deprecated, 0)?;
    }
    Ok(())
}
