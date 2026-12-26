// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The keys of `node:crypto`: secret, public and private `KeyObject`s, the values from which the
//! functions of the module take keys, and the encodings in which keys are exported.
//!
//! The types of public and private keys are `rsa`, `rsa-pss`, `ec` with the curves P-256, P-384,
//! P-521 and secp256k1, `ed25519`, `x25519` and `dh`. Private keys can't be loaded from a `URL`.

use std::ffi::CStr;
use std::rc::Rc;

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use web_globals::crypto::asymmetric::{PrivateKey, PublicKey, CURVE25519_KEY_SIZE};
use web_globals::crypto::digest::constant_time_eq;
use web_globals::crypto::ec::{Curve, EcPrivateKey, EcPublicKey};
use web_globals::crypto::rsa::{RsaComponents, RsaKind, RsaPrivateKey, RsaPublicKey};
use web_globals::crypto::{import_key_material, CryptoKey, KeyMaterial};

use super::cipher::CipherType;
use super::key_encoding::{
    read_der, read_pem, read_private_der, read_private_pem, write_key, EncodedKey, KeyEncoding,
    KeyEncryption, ReadError, WriteError,
};
use super::{add_error_stack, byte_source, output, validate_int32, OpensslError, OperationError};
use crate::buffer::{decode_bytes, encode_string, Encoding};
use crate::errors::{validate_plain_object, validate_string, ErrorKind, NodeError, Thrown};

/// A public or private key.
#[derive(Clone)]
pub(super) enum AsymmetricKey {
    Public(Rc<PublicKey>),
    Private(Rc<PrivateKey>),
}

impl From<AsymmetricKey> for KeyMaterial {
    fn from(key: AsymmetricKey) -> Self {
        match key {
            AsymmetricKey::Public(key) => KeyMaterial::Public(key),
            AsymmetricKey::Private(key) => KeyMaterial::Private(key),
        }
    }
}

impl AsymmetricKey {
    /// The key material of `key`, or `None` if it is a secret key.
    fn of_crypto_key(key: CryptoKey<'_>) -> Option<Self> {
        let public = key.public_key().map(AsymmetricKey::Public);
        public.or_else(|| key.private_key().map(AsymmetricKey::Private))
    }

    fn kind(&self) -> KeyKind {
        match self {
            AsymmetricKey::Public(_) => KeyKind::Public,
            AsymmetricKey::Private(_) => KeyKind::Private,
        }
    }

    /// The public key, or the one that belongs to the private key.
    pub(super) fn public_key(&self) -> Rc<PublicKey> {
        match self {
            AsymmetricKey::Public(key) => key.clone(),
            AsymmetricKey::Private(key) => Rc::new(key.public_key()),
        }
    }

    /// The `asymmetricKeyType`.
    pub(super) fn type_name(&self) -> &'static str {
        match &*self.public_key() {
            PublicKey::Rsa(key) => match key.kind {
                RsaKind::Unrestricted => "rsa",
                RsaKind::Pss(_) => "rsa-pss",
            },
            PublicKey::Ec(_) => "ec",
            PublicKey::Ed25519(_) => "ed25519",
            PublicKey::X25519(_) => "x25519",
            PublicKey::Dh(_) => "dh",
        }
    }
}

/// OpenSSL's name of `curve`.
pub(super) fn curve_name(curve: Curve) -> &'static str {
    match curve {
        Curve::P256 => "prime256v1",
        Curve::P384 => "secp384r1",
        Curve::P521 => "secp521r1",
        Curve::Secp256k1 => "secp256k1",
    }
}

/// The curve with OpenSSL's or NIST's name `name`, or `ERR_CRYPTO_INVALID_CURVE`.
pub(super) fn curve_from_name(name: &str) -> Result<Curve, NodeError> {
    let mut curves = Curve::ALL.into_iter();
    curves
        .find(|curve| curve_name(*curve) == name || curve.name() == name)
        .ok_or_else(invalid_curve)
}

/// `ERR_CRYPTO_INVALID_CURVE`.
pub(super) fn invalid_curve() -> NodeError {
    NodeError::new(
        ErrorKind::TypeError,
        "ERR_CRYPTO_INVALID_CURVE",
        "Invalid EC curve name",
    )
    .native()
}

/// `ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE` for a key of `kind`.
fn invalid_key_object_type(kind: KeyKind, expected: &str) -> NodeError {
    NodeError::new(
        ErrorKind::TypeError,
        "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE",
        format!(
            "Invalid key object type {}, expected {expected}.",
            kind.name()
        ),
    )
}

/// `ERR_CRYPTO_INCOMPATIBLE_KEY_OPTIONS` for the encoding `encoding`.
fn incompatible_options(encoding: &str, reason: &str) -> NodeError {
    NodeError::new(
        ErrorKind::Error,
        "ERR_CRYPTO_INCOMPATIBLE_KEY_OPTIONS",
        format!("The selected key encoding {encoding} {reason}."),
    )
}

/// `ERR_CRYPTO_INCOMPATIBLE_KEY_OPTIONS` for a raw format that the type of the key doesn't have.
fn incompatible_key_type() -> NodeError {
    NodeError::new(
        ErrorKind::Error,
        "ERR_CRYPTO_INCOMPATIBLE_KEY_OPTIONS",
        "The selected key encoding is incompatible with the key type",
    )
}

/// Emit DEP0203 the first time.
fn warn_crypto_key(scope: &Scope<'_>) -> Result<(), ExnThrown> {
    let message = "Passing a CryptoKey to node:crypto functions is deprecated.";
    crate::process::deprecate_once(scope, message, "DEP0203")
}

/// The bytes of `key` as Node.js's `prepareSecretKey` takes them for an HMAC or a cipher: the
/// material of a secret `KeyObject` or `CryptoKey`, or the bytes of a string in `encoding` or of a
/// buffer. A `CryptoKey` emits DEP0203 the first time.
pub(super) fn secret_key_bytes(
    scope: &Scope<'_>,
    key: HandleValue<'_>,
    encoding: Option<&str>,
) -> Result<Vec<u8>, Thrown> {
    if let Some(key) = key_object(scope, key) {
        let data = key.data();
        let KeyMaterial::Secret(bytes) = &data.material else {
            return Err(invalid_key_object_type(data.kind(), "secret").into());
        };
        return Ok(js::typedarray::copy_slice_or_report(scope, bytes)?);
    }
    if let Some(key) = crypto_key(scope, key) {
        warn_crypto_key(scope)?;
        if let Some(key) = AsymmetricKey::of_crypto_key(key) {
            return Err(invalid_key_object_type(key.kind(), "secret").into());
        }
        return Ok(key.copy_secret_bytes(scope)?);
    }
    byte_source(scope, key, encoding)?.ok_or_else(|| {
        let expected = "of type string or an instance of ArrayBuffer, Buffer, TypedArray, \
                        DataView, KeyObject, or CryptoKey";
        NodeError::invalid_arg_type(scope, "key", expected, key).into()
    })
}

/// The type of a `KeyObject`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyKind {
    Secret,
    Public,
    Private,
}

impl KeyKind {
    /// The kind `name` names, as `KeyObject`'s `type` shows it.
    fn parse(name: &str) -> Option<Self> {
        match name {
            "secret" => Some(KeyKind::Secret),
            "public" => Some(KeyKind::Public),
            "private" => Some(KeyKind::Private),
            _ => None,
        }
    }

    /// The kind's name, as `KeyObject`'s `type` shows it.
    fn name(self) -> &'static str {
        match self {
            KeyKind::Secret => "secret",
            KeyKind::Public => "public",
            KeyKind::Private => "private",
        }
    }
}

/// A `KeyObject`: its type and its material. See <https://nodejs.org/api/crypto.html#class-keyobject>.
#[core_runtime::jsclass(
    name = "KeyObject",
    hidden,
    invalid_this = "crate::errors::invalid_this"
)]
pub struct KeyObject {
    #[no_trace]
    material: KeyMaterial,
}

impl KeyObjectImpl {
    fn kind(&self) -> KeyKind {
        match self.material {
            KeyMaterial::Secret(_) => KeyKind::Secret,
            KeyMaterial::Public(_) => KeyKind::Public,
            KeyMaterial::Private(_) => KeyKind::Private,
        }
    }

    /// The bytes of a secret key. They are empty for a public or private key.
    fn secret_bytes(&self) -> &[u8] {
        match &self.material {
            KeyMaterial::Secret(bytes) => bytes,
            KeyMaterial::Public(_) | KeyMaterial::Private(_) => &[],
        }
    }

    /// The public or private key, or `None` for a secret key.
    fn asymmetric(&self) -> Option<AsymmetricKey> {
        match &self.material {
            KeyMaterial::Secret(_) => None,
            KeyMaterial::Public(key) => Some(AsymmetricKey::Public(key.clone())),
            KeyMaterial::Private(key) => Some(AsymmetricKey::Private(key.clone())),
        }
    }
}

/// Node.js's `KeyObject` constructor checks: `ERR_INVALID_ARG_VALUE` for a `kind` other than
/// `secret`, `public` and `private`, and `ERR_INVALID_ARG_TYPE` for any `handle`, as only
/// Node.js's internal key handles are accepted.
fn check_key_object_args(
    scope: &Scope<'_>,
    kind: HandleValue<'_>,
    handle: HandleValue<'_>,
) -> Thrown {
    let parsed = crate::support::rust_string(scope, kind).and_then(|kind| KeyKind::parse(&kind));
    if parsed.is_none() {
        return NodeError::invalid_arg_value(scope, "type", kind, "is invalid").into();
    }
    NodeError::invalid_arg_type(scope, "handle", "of type object", handle).into()
}

impl KeyObject<'_> {
    /// The public or private key, or `None` for a secret key.
    pub(super) fn asymmetric_key(&self) -> Option<AsymmetricKey> {
        self.data().asymmetric()
    }

    /// Whether a public or private key is a private key, and its `asymmetricKeyType`.
    pub(super) fn asymmetric_type(&self) -> Option<(bool, &'static str)> {
        let key = self.data().asymmetric()?;
        Some((matches!(key, AsymmetricKey::Private(_)), key.type_name()))
    }
}

#[core_runtime::jsmethods(node_args)]
impl KeyObject {
    /// <https://nodejs.org/api/crypto.html#class-keyobject>: always throws, as only the functions of
    /// the module create keys.
    #[constructor]
    pub fn create(
        scope: &Scope<'_>,
        kind: HandleValue<'_>,
        handle: HandleValue<'_>,
    ) -> Result<Self, Thrown> {
        Err(check_key_object_args(scope, kind, handle))
    }

    /// <https://nodejs.org/api/crypto.html#static-method-keyobjectfromkey>: a `KeyObject` with the
    /// material of the `CryptoKey` `key`. A key that isn't extractable emits DEP0204 the first time.
    #[static_method(length = 1)]
    pub fn from<'r>(
        scope: &'r Scope<'_>,
        key: Option<HandleValue<'_>>,
    ) -> Result<Object<'r>, Thrown> {
        let key = key.unwrap_or(HandleValue::undefined());
        let Some(key) = crypto_key(scope, key) else {
            let expected = "an instance of CryptoKey";
            return Err(NodeError::invalid_arg_type(scope, "key", expected, key).into());
        };
        if !key.is_extractable() {
            let message = "Passing a non-extractable CryptoKey to KeyObject.from() is deprecated.";
            crate::process::deprecate_once(scope, message, "DEP0204")?;
        }
        match AsymmetricKey::of_crypto_key(key) {
            Some(key) => Ok(new_asymmetric_key(scope, key)?),
            None => Ok(new_secret_key(scope, key.copy_secret_bytes(scope)?)?),
        }
    }

    /// <https://nodejs.org/api/crypto.html#keyobjecttocryptokeyalgorithm-extractable-keyusages>
    #[method(length = 3)]
    pub fn to_crypto_key<'r>(
        &self,
        scope: &'r Scope<'_>,
        algorithm: Option<HandleValue<'_>>,
        extractable: Option<HandleValue<'_>>,
        key_usages: Option<HandleValue<'_>>,
    ) -> Result<Object<'r>, Thrown> {
        let undefined = HandleValue::undefined();
        let asymmetric = self.data().asymmetric();
        let material = match asymmetric {
            Some(key) => key.into(),
            None => {
                let bytes = self.data();
                let bytes = js::typedarray::copy_slice_or_report(scope, bytes.secret_bytes())?;
                KeyMaterial::Secret(bytes)
            }
        };
        let key = import_key_material(
            scope,
            material,
            algorithm.unwrap_or(undefined),
            extractable.is_some_and(js::conversion::to_boolean),
            key_usages.unwrap_or(undefined),
        )?;
        Ok(key.as_object())
    }

    /// <https://nodejs.org/api/crypto.html#keyobjecttype>
    #[getter(name = "type")]
    pub fn kind(&self) -> &'static str {
        self.data().kind().name()
    }

    /// <https://nodejs.org/api/crypto.html#keyobjectequalsotherkeyobject>: whether both keys
    /// have the same type and material.
    #[method(length = 1)]
    pub fn equals(
        &self,
        scope: &Scope<'_>,
        other: Option<HandleValue<'_>>,
    ) -> Result<bool, Thrown> {
        let other = other.unwrap_or(HandleValue::undefined());
        let Some(theirs) = key_object(scope, other) else {
            let expected = "an instance of KeyObject";
            return Err(
                NodeError::invalid_arg_type(scope, "otherKeyObject", expected, other).into(),
            );
        };
        let (mine, theirs) = (self.data(), theirs.data());
        Ok(match (&mine.material, &theirs.material) {
            (KeyMaterial::Secret(mine), KeyMaterial::Secret(theirs)) => {
                constant_time_eq(mine, theirs)
            }
            (KeyMaterial::Public(mine), KeyMaterial::Public(theirs)) => mine == theirs,
            (KeyMaterial::Private(mine), KeyMaterial::Private(theirs)) => mine == theirs,
            _ => false,
        })
    }
}

/// A secret `KeyObject`. See <https://nodejs.org/api/crypto.html#class-keyobject>.
#[core_runtime::jsclass(
    name = "SecretKeyObject",
    hidden,
    extends = KeyObject,
    invalid_this = "crate::errors::invalid_this"
)]
pub struct SecretKeyObject {
    parent: KeyObjectImpl,
}

#[core_runtime::jsmethods(node_args)]
impl SecretKeyObject {
    /// Always throws, as only the functions of the module create keys.
    #[constructor]
    pub fn create(scope: &Scope<'_>, handle: Option<HandleValue<'_>>) -> Result<Self, Thrown> {
        let secret = js::class::get_or_init_atom(scope, c"secret")?;
        let handle = handle.unwrap_or(HandleValue::undefined());
        Err(check_key_object_args(scope, secret, handle))
    }

    /// <https://nodejs.org/api/crypto.html#keyobjectsymmetrickeysize>
    #[getter]
    pub fn symmetric_key_size(&self) -> f64 {
        self.data().parent.secret_bytes().len() as f64
    }

    /// <https://nodejs.org/api/crypto.html#keyobjectexportoptions>: the key's bytes as a
    /// `Buffer`, or as a JSON Web Key if `options.format` is `jwk`.
    #[method]
    pub fn export<'r>(
        &self,
        scope: &'r Scope<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'r>, Thrown> {
        let mut jwk = false;
        if let Some(options) = options.filter(|options| !options.is_undefined()) {
            let options = crate::errors::validate_plain_object(scope, options, "options", false)?;
            let format = options.get_property(scope, c"format")?;
            match crate::support::rust_string(scope, format).as_deref() {
                _ if format.is_undefined() => {}
                Some("buffer") => {}
                Some("jwk") => jwk = true,
                _ => {
                    let reason = "must be one of: undefined, 'buffer', 'jwk'";
                    return Err(NodeError::invalid_arg_value(
                        scope,
                        "options.format",
                        format,
                        reason,
                    )
                    .into());
                }
            }
        }
        let bytes = js::typedarray::copy_slice_or_report(scope, self.data().parent.secret_bytes())?;
        if jwk {
            let jwk = Object::new_plain(scope)?;
            jwk.set_property(scope, c"kty", "oct")?;
            let k = decode_bytes(scope, &bytes, Encoding::Base64Url)?;
            jwk.set_property(scope, c"k", k)?;
            return Ok(jwk.to_jsval_throwing(scope)?);
        }
        Ok(crate::buffer::buffer_from_vec(scope, bytes)?.to_jsval_throwing(scope)?)
    }
}

/// A public or private `KeyObject`.
#[core_runtime::jsclass(
    name = "AsymmetricKeyObject",
    hidden,
    extends = KeyObject,
    invalid_this = "crate::errors::invalid_this"
)]
pub struct AsymmetricKeyObject {
    parent: KeyObjectImpl,
}

#[core_runtime::jsmethods(node_args)]
impl AsymmetricKeyObject {
    /// Always throws, as only the functions of the module create keys.
    #[constructor]
    pub fn create(
        scope: &Scope<'_>,
        kind: Option<HandleValue<'_>>,
        handle: Option<HandleValue<'_>>,
    ) -> Result<Self, Thrown> {
        let undefined = HandleValue::undefined();
        let (kind, handle) = (kind.unwrap_or(undefined), handle.unwrap_or(undefined));
        Err(check_key_object_args(scope, kind, handle))
    }

    /// <https://nodejs.org/api/crypto.html#keyobjectasymmetrickeytype>
    #[getter]
    pub fn asymmetric_key_type(&self) -> &'static str {
        self.key().type_name()
    }

    /// <https://nodejs.org/api/crypto.html#keyobjectasymmetrickeydetails>
    #[getter]
    pub fn asymmetric_key_details<'r>(&self, scope: &'r Scope<'_>) -> Result<Object<'r>, Thrown> {
        let details = Object::new_plain(scope)?;
        match &*self.key().public_key() {
            PublicKey::Rsa(key) => {
                details.set_property(scope, c"modulusLength", key.modulus_bits())?;
                let exponent = key.exponent();
                let bytes = exponent.iter();
                let exponent = bytes.fold(0u64, |value, byte| value << 8 | u64::from(*byte));
                let exponent = js::bigint::from_u64(scope, exponent)?;
                let exponent = scope.root_value(js::value::from_bigint(exponent));
                details.set_property(scope, c"publicExponent", exponent)?;
                if let RsaKind::Pss(Some(restriction)) = key.kind {
                    details.set_property(scope, c"hashAlgorithm", restriction.digest)?;
                    details.set_property(scope, c"mgf1HashAlgorithm", restriction.mgf1_digest)?;
                    let salt_length = u32::from(restriction.salt_length);
                    details.set_property(scope, c"saltLength", salt_length)?;
                }
            }
            PublicKey::Ec(key) => {
                details.set_property(scope, c"namedCurve", curve_name(key.curve()))?;
            }
            PublicKey::Ed25519(_) | PublicKey::X25519(_) | PublicKey::Dh(_) => {}
        }
        Ok(details)
    }
}

impl AsymmetricKeyObject<'_> {
    fn key(&self) -> AsymmetricKey {
        let key = self.data().parent.asymmetric();
        key.expect("the key is a public or private key")
    }
}

/// A public `KeyObject`. See <https://nodejs.org/api/crypto.html#class-keyobject>.
#[core_runtime::jsclass(
    name = "PublicKeyObject",
    hidden,
    extends = AsymmetricKeyObject,
    invalid_this = "crate::errors::invalid_this"
)]
pub struct PublicKeyObject {
    parent: AsymmetricKeyObjectImpl,
}

#[core_runtime::jsmethods(node_args)]
impl PublicKeyObject {
    /// Always throws, as only the functions of the module create keys.
    #[constructor]
    pub fn create(scope: &Scope<'_>, handle: Option<HandleValue<'_>>) -> Result<Self, Thrown> {
        let kind = js::class::get_or_init_atom(scope, c"public")?;
        let handle = handle.unwrap_or(HandleValue::undefined());
        Err(check_key_object_args(scope, kind, handle))
    }

    /// <https://nodejs.org/api/crypto.html#keyobjectexportoptions>
    #[method(length = 1)]
    pub fn export<'r>(
        &self,
        scope: &'r Scope<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'r>, Thrown> {
        let key = self.data().parent.parent.asymmetric();
        let key = key.expect("the key is a public key");
        let options = options.unwrap_or(HandleValue::undefined());
        let format = format_option(scope, options)?;
        if let (Some("raw-public"), PublicKey::Ec(key)) = (format.as_deref(), &*key.public_key()) {
            let options = Object::from_jsval_throwing(scope, options, ())?;
            let kind = options.get_property(scope, c"type")?;
            let compressed = match crate::support::rust_string(scope, kind).as_deref() {
                None if kind.is_undefined() => false,
                Some("uncompressed") => false,
                Some("compressed") => true,
                _ => {
                    let reason = "must be one of: 'compressed', 'uncompressed'";
                    return Err(
                        NodeError::invalid_arg_value(scope, "options.type", kind, reason).into(),
                    );
                }
            };
            return output(scope, &key.point(compressed), None);
        }
        let encoding = match format.as_deref() {
            Some("jwk") => OutputEncoding::Jwk,
            Some("raw-public") => OutputEncoding::Raw { compressed: false },
            _ => parse_output_encoding(scope, options, "options", false, key.type_name())?,
        };
        encode_key(scope, &key, &encoding)
    }
}

/// A private `KeyObject`. See <https://nodejs.org/api/crypto.html#class-keyobject>.
#[core_runtime::jsclass(
    name = "PrivateKeyObject",
    hidden,
    extends = AsymmetricKeyObject,
    invalid_this = "crate::errors::invalid_this"
)]
pub struct PrivateKeyObject {
    parent: AsymmetricKeyObjectImpl,
}

#[core_runtime::jsmethods(node_args)]
impl PrivateKeyObject {
    /// Always throws, as only the functions of the module create keys.
    #[constructor]
    pub fn create(scope: &Scope<'_>, handle: Option<HandleValue<'_>>) -> Result<Self, Thrown> {
        let kind = js::class::get_or_init_atom(scope, c"private")?;
        let handle = handle.unwrap_or(HandleValue::undefined());
        Err(check_key_object_args(scope, kind, handle))
    }

    /// <https://nodejs.org/api/crypto.html#keyobjectexportoptions>
    #[method(length = 1)]
    pub fn export<'r>(
        &self,
        scope: &'r Scope<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'r>, Thrown> {
        let key = self.data().parent.parent.asymmetric();
        let key = key.expect("the key is a private key");
        let options = options.unwrap_or(HandleValue::undefined());
        let format = format_option(scope, options)?;
        if let Ok(object) = Object::from_raw_value(scope, *options) {
            let encrypted = !object.get_property(scope, c"passphrase")?.is_undefined();
            if encrypted && !matches!(format.as_deref(), Some("pem" | "der")) {
                let value = object.get_property(scope, c"format")?;
                let name = crate::errors::js_string(scope, value)?;
                return Err(incompatible_options(&name, "does not support encryption").into());
            }
        }
        let encoding = match format.as_deref() {
            Some("jwk") => OutputEncoding::Jwk,
            Some("raw-private") => OutputEncoding::Raw { compressed: false },
            Some("raw-seed") => return Err(incompatible_key_type().into()),
            _ => parse_output_encoding(scope, options, "options", true, key.type_name())?,
        };
        encode_key(scope, &key, &encoding)
    }
}

/// `options.format` if it is a string, or `None`. `options` isn't an object if it is `undefined` or
/// `null` or another value without the property.
fn format_option(scope: &Scope<'_>, options: HandleValue<'_>) -> Result<Option<String>, ExnThrown> {
    let Ok(options) = Object::from_raw_value(scope, *options) else {
        return Ok(None);
    };
    let format = options.get_property(scope, c"format")?;
    Ok(crate::support::rust_string(scope, format))
}

/// `value` as a `KeyObject`, if it is one.
pub(crate) fn key_object<'s>(
    scope: &'s Scope<'_>,
    value: HandleValue<'_>,
) -> Option<KeyObject<'s>> {
    Object::from_raw_value(scope, *value)
        .ok()
        .and_then(|object| object.cast::<KeyObject>().ok())
}

/// `value` as a `CryptoKey`, if it is one.
pub(crate) fn crypto_key<'s>(
    scope: &'s Scope<'_>,
    value: HandleValue<'_>,
) -> Option<CryptoKey<'s>> {
    Object::from_raw_value(scope, *value)
        .ok()
        .and_then(|object| object.cast::<CryptoKey>().ok())
}

/// The random bytes of a new key for `generateKey` and `generateKeySync`, whose arguments `kind` and
/// `options` are checked as Node.js's `generateKeyJob` checks them. The `length` option is in bits.
/// It is 128, 192 or 256 for an AES key, and rounded down to whole bytes for an HMAC key.
pub(super) fn generate_key_bytes(
    scope: &Scope<'_>,
    kind: HandleValue<'_>,
    options: HandleValue<'_>,
) -> Result<Vec<u8>, Thrown> {
    let name = crate::errors::validate_string(scope, kind, "type")?;
    let options = crate::errors::validate_plain_object(scope, options, "options", false)?;
    let length = options.get_property(scope, c"length")?;
    let label = "options.length";
    let bits = match name.as_str() {
        "hmac" => validate_int32(scope, length, label, 8.0)?,
        "aes" => {
            let bits = length.is_number().then(|| length.to_number());
            let bits = bits.filter(|bits| [128.0, 192.0, 256.0].contains(bits));
            let reason = "must be one of: 128, 192, 256";
            bits.ok_or_else(|| NodeError::invalid_arg_value(scope, label, length, reason))?
        }
        _ => {
            let reason = "must be a supported key type";
            return Err(NodeError::invalid_arg_value(scope, "type", kind, reason).into());
        }
    };
    let mut bytes = js::typedarray::try_zeroed(bits as usize / 8)
        .ok_or_else(|| js::error::OutOfMemory.throw(scope))?;
    platform::random::fill(&mut bytes);
    Ok(bytes)
}

/// A new secret `KeyObject` of `bytes`.
pub(super) fn new_secret_key<'s>(
    scope: &'s Scope<'_>,
    bytes: Vec<u8>,
) -> Result<Object<'s>, ExnThrown> {
    let material = KeyMaterial::Secret(bytes);
    let key =
        js::class::create_instance_with::<SecretKeyObjectImpl>(scope, |_| SecretKeyObjectImpl {
            parent: KeyObjectImpl { material },
        })?;
    Ok(key.as_object())
}

/// A new public or private `KeyObject` of `key`.
pub(super) fn new_asymmetric_key<'s>(
    scope: &'s Scope<'_>,
    key: AsymmetricKey,
) -> Result<Object<'s>, ExnThrown> {
    let private = matches!(key, AsymmetricKey::Private(_));
    let material = key.into();
    if private {
        let key = js::class::create_instance_with::<PrivateKeyObjectImpl>(scope, |_| {
            PrivateKeyObjectImpl {
                parent: AsymmetricKeyObjectImpl {
                    parent: KeyObjectImpl { material },
                },
            }
        })?;
        return Ok(key.as_object());
    }
    let key =
        js::class::create_instance_with::<PublicKeyObjectImpl>(scope, |_| PublicKeyObjectImpl {
            parent: AsymmetricKeyObjectImpl {
                parent: KeyObjectImpl { material },
            },
        })?;
    Ok(key.as_object())
}

/// Register the classes of the keys, and define `Symbol.toStringTag` on `KeyObject.prototype`.
pub(super) fn register_classes(scope: &Scope<'_>, global: Object<'_>) -> Result<(), ExnThrown> {
    KeyObject::add_to_global(scope, global);
    SecretKeyObject::add_to_global(scope, global);
    AsymmetricKeyObject::add_to_global(scope, global);
    PublicKeyObject::add_to_global(scope, global);
    PrivateKeyObject::add_to_global(scope, global);
    let proto = js::class::get_prototype_object_for::<KeyObjectImpl>(scope)
        .expect("KeyObject was registered above");
    js::class::define_well_known_symbol_property(
        scope,
        proto,
        js::native::SymbolCode::toStringTag,
        "KeyObject",
    )
}

/// The key that a function takes from its argument.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyContext {
    /// The function needs a public key, and takes it from a private key too.
    ConsumePublic,
    ConsumePrivate,
    /// `createPublicKey`, which only takes private `KeyObject`s.
    CreatePublic,
    /// `createPrivateKey`, which doesn't take `KeyObject`s.
    CreatePrivate,
}

impl KeyContext {
    fn is_private(self) -> bool {
        matches!(self, KeyContext::ConsumePrivate | KeyContext::CreatePrivate)
    }

    /// The types of an argument, as `ERR_INVALID_ARG_TYPE` lists them.
    fn expected_types(self) -> &'static str {
        match self {
            KeyContext::ConsumePublic | KeyContext::CreatePublic => {
                "of type string or an instance of ArrayBuffer, Buffer, TypedArray, DataView, \
                 KeyObject, or CryptoKey"
            }
            KeyContext::ConsumePrivate => {
                "of type string or an instance of ArrayBuffer, Buffer, TypedArray, DataView, \
                 KeyObject, CryptoKey, or URL"
            }
            KeyContext::CreatePrivate => {
                "of type string or an instance of ArrayBuffer, Buffer, TypedArray, DataView, or URL"
            }
        }
    }
}

/// The argument for a key, whose types are checked and whose key isn't parsed yet.
pub(super) struct KeyInput<'s> {
    context: KeyContext,
    source: KeySource<'s>,
}

enum KeySource<'s> {
    Key(AsymmetricKey),
    Pem {
        data: Vec<u8>,
        passphrase: Option<Vec<u8>>,
    },
    Der {
        data: Vec<u8>,
        encoding: KeyEncoding,
        passphrase: Option<Vec<u8>>,
    },
    Jwk(Object<'s>),
    Raw {
        data: Vec<u8>,
        format: String,
        key_type: String,
        curve: String,
    },
}

/// Check the argument `value`, named `name`, as Node.js's `prepareAsymmetricKey` does.
pub(super) fn key_input<'s>(
    scope: &'s Scope<'_>,
    value: HandleValue<'_>,
    context: KeyContext,
    name: &str,
) -> Result<KeyInput<'s>, Thrown> {
    let source = key_source(scope, value, context, name)?;
    Ok(KeyInput { context, source })
}

/// The key of `value` if it is a `KeyObject` or a `CryptoKey`, which `context` must allow.
fn existing_key(
    scope: &Scope<'_>,
    value: HandleValue<'_>,
    context: KeyContext,
) -> Result<Option<AsymmetricKey>, Thrown> {
    let key = if let Some(key) = key_object(scope, value) {
        let key = key.data().asymmetric();
        key
    } else if let Some(key) = crypto_key(scope, value) {
        warn_crypto_key(scope)?;
        AsymmetricKey::of_crypto_key(key)
    } else {
        return Ok(None);
    };
    if context == KeyContext::CreatePrivate {
        let expected = context.expected_types();
        return Err(NodeError::invalid_arg_type(scope, "key", expected, value).into());
    }
    let kind = key.as_ref().map_or(KeyKind::Secret, AsymmetricKey::kind);
    if kind != KeyKind::Private && context != KeyContext::ConsumePublic {
        return Err(invalid_key_object_type(kind, "private").into());
    }
    match key {
        Some(key) => Ok(Some(key)),
        None => Err(invalid_key_object_type(kind, "private or public").into()),
    }
}

fn key_source<'s>(
    scope: &'s Scope<'_>,
    value: HandleValue<'_>,
    context: KeyContext,
    name: &str,
) -> Result<KeySource<'s>, Thrown> {
    if let Some(key) = existing_key(scope, value, context)? {
        return Ok(KeySource::Key(key));
    }
    if let Some(data) = byte_source(scope, value, None)? {
        return Ok(KeySource::Pem {
            data,
            passphrase: None,
        });
    }
    if value.is_null() {
        let message = "Cannot destructure property 'key' of 'key' as it is null.";
        return Err(js::error::TypeError(message.into()).throw(scope).into());
    }
    let options = Object::from_raw_value(scope, *value)
        .ok()
        .filter(|options| !options.is_callable())
        .ok_or_else(|| NodeError::invalid_arg_type(scope, name, context.expected_types(), value))?;
    let key = options.get_property(scope, c"key")?;
    let encoding = options.get_property(scope, c"encoding")?;
    let format_value = options.get_property(scope, c"format")?;
    if let Some(key) = existing_key(scope, key, context)? {
        return Ok(KeySource::Key(key));
    }
    let key_name = format!("{name}.key");
    let format = crate::support::rust_string(scope, format_value);
    match format.as_deref() {
        Some("jwk") => {
            return Ok(KeySource::Jwk(validate_plain_object(
                scope, key, &key_name, false,
            )?));
        }
        Some(format @ ("raw-public" | "raw-private" | "raw-seed")) => {
            if context.is_private() && format == "raw-public" {
                let label = format!("{name}.format");
                let error = NodeError::invalid_arg_value(scope, &label, format_value, "is invalid");
                return Err(error.into());
            }
            let data = Some(key).filter(|key| !key.is_string());
            let data = match data {
                Some(key) => byte_source(scope, key, None)?,
                None => None,
            };
            let data = data.ok_or_else(|| {
                let expected = "an instance of ArrayBuffer, Buffer, TypedArray, or DataView";
                NodeError::invalid_arg_type(scope, &key_name, expected, key)
            })?;
            let key_type = options.get_property(scope, c"asymmetricKeyType")?;
            let label = format!("{name}.asymmetricKeyType");
            let key_type = validate_string(scope, key_type, &label)?;
            let mut curve = String::new();
            if key_type == "ec" {
                let value = options.get_property(scope, c"namedCurve")?;
                curve = validate_string(scope, value, &format!("{name}.namedCurve"))?;
            }
            return Ok(KeySource::Raw {
                data,
                format: format.into(),
                key_type,
                curve,
            });
        }
        _ => {}
    }
    let text_encoding = crate::support::rust_string(scope, encoding);
    let data = byte_source(scope, key, text_encoding.as_deref())?.ok_or_else(|| {
        NodeError::invalid_arg_type(scope, &key_name, context.expected_types(), key)
    })?;
    let as_pem = match format.as_deref() {
        Some("pem") => true,
        Some("der") => false,
        _ if format_value.is_undefined() => true,
        _ => {
            let label = format!("{name}.format");
            let error = NodeError::invalid_arg_value(scope, &label, format_value, "is invalid");
            return Err(error.into());
        }
    };
    let kind = options.get_property(scope, c"type")?;
    let type_label = format!("{name}.type");
    let encoding = match crate::support::rust_string(scope, kind).as_deref() {
        _ if kind.is_undefined() && as_pem => None,
        Some("pkcs1") => Some(KeyEncoding::Pkcs1),
        Some("pkcs8") => Some(KeyEncoding::Pkcs8),
        Some("sec1") => Some(KeyEncoding::Sec1),
        Some("spki") if !context.is_private() => Some(KeyEncoding::Spki),
        _ => {
            let error = NodeError::invalid_arg_value(scope, &type_label, kind, "is invalid");
            return Err(error.into());
        }
    };
    let passphrase = options.get_property(scope, c"passphrase")?;
    let passphrase = if passphrase.is_undefined() {
        None
    } else {
        let bytes = byte_source(scope, passphrase, text_encoding.as_deref())?;
        Some(bytes.ok_or_else(|| {
            let label = format!("{name}.passphrase");
            NodeError::invalid_arg_value(scope, &label, passphrase, "is invalid")
        })?)
    };
    Ok(match encoding {
        Some(encoding) if !as_pem => KeySource::Der {
            data,
            encoding,
            passphrase,
        },
        _ => KeySource::Pem { data, passphrase },
    })
}

/// The error of a function that needs a private key for the public JSON Web Key `key`, which can't be a
/// Diffie-Hellman key.
fn missing_private_key(key: &AsymmetricKey) -> OperationError {
    let (number, library, reason, code) = match &*key.public_key() {
        PublicKey::Rsa(_) => {
            return OperationError::OpensslStack(OpensslError {
                number: "020000B3",
                library: "rsa routines",
                reason: "missing private key",
                code: "ERR_OSSL_RSA_MISSING_PRIVATE_KEY",
            });
        }
        PublicKey::Ec(_) => (
            "0800007D",
            "elliptic curve routines",
            "missing private key",
            "ERR_OSSL_EC_MISSING_PRIVATE_KEY",
        ),
        PublicKey::Ed25519(_) => (
            "1C8000DD",
            "Provider routines",
            "not a private key",
            "ERR_OSSL_NOT_A_PRIVATE_KEY",
        ),
        PublicKey::X25519(_) | PublicKey::Dh(_) => (
            "1C800080",
            "Provider routines",
            "missing key",
            "ERR_OSSL_MISSING_KEY",
        ),
    };
    OperationError::Openssl(OpensslError {
        number,
        library,
        reason,
        code,
    })
}

/// Throw the error of Node.js for `error`.
pub(super) fn throw_read_error(scope: &Scope<'_>, error: ReadError) -> Thrown {
    match error {
        ReadError::Openssl(error) => error.throw(scope, true),
        ReadError::Public => {
            super::plain_error(scope, "Failed to read asymmetric key");
            let message = "error:068000A8:asn1 encoding routines::wrong tag";
            add_error_stack(scope, message).into()
        }
        ReadError::Empty => super::plain_error(scope, "Failed to read private key"),
        ReadError::PassphraseRequired => NodeError::new(
            ErrorKind::TypeError,
            "ERR_MISSING_PASSPHRASE",
            "Passphrase required for encrypted key",
        )
        .native()
        .into(),
    }
}

impl KeyInput<'_> {
    /// Parse the key. It is a private key if the function needs one.
    pub(super) fn read(self, scope: &Scope<'_>) -> Result<AsymmetricKey, Thrown> {
        let private = self.context.is_private();
        self.read_as(scope, private)
    }

    /// Parse the key. An encoded public key is an error if `private` is true.
    pub(super) fn read_as(self, scope: &Scope<'_>, private: bool) -> Result<AsymmetricKey, Thrown> {
        let key = match self.source {
            KeySource::Key(key) => Ok(key),
            KeySource::Pem { data, passphrase } if private => {
                read_private_pem(&data, passphrase.as_deref())
            }
            KeySource::Pem { data, passphrase } => read_pem(&data, passphrase.as_deref()),
            KeySource::Der {
                data,
                encoding,
                passphrase,
            } if private => read_private_der(encoding, &data, passphrase.as_deref()),
            KeySource::Der {
                data,
                encoding,
                passphrase,
            } => read_der(encoding, &data, passphrase.as_deref()),
            KeySource::Jwk(jwk) => {
                let key = jwk_key(scope, jwk)?;
                if private && matches!(key, AsymmetricKey::Public(_)) {
                    return Err(if self.context == KeyContext::CreatePrivate {
                        invalid_jwk("JWK does not contain private key material").into()
                    } else {
                        missing_private_key(&key).throw(scope)
                    });
                }
                Ok(key)
            }
            KeySource::Raw {
                data,
                format,
                key_type,
                curve,
            } => Ok(raw_key(&data, &format, &key_type, &curve)?),
        };
        key.map_err(|error| throw_read_error(scope, error))
    }

    /// Parse the private key that the function needs.
    pub(super) fn read_private(self, scope: &Scope<'_>) -> Result<Rc<PrivateKey>, Thrown> {
        match self.read(scope)? {
            AsymmetricKey::Private(key) => Ok(key),
            AsymmetricKey::Public(_) => {
                Err(invalid_key_object_type(KeyKind::Public, "private").into())
            }
        }
    }
}

/// `ERR_CRYPTO_INVALID_JWK`.
fn invalid_jwk(message: impl Into<String>) -> NodeError {
    NodeError::new(ErrorKind::TypeError, "ERR_CRYPTO_INVALID_JWK", message).native()
}

/// The key of the JSON Web Key `jwk`. Unlike `importKey`, Node.js accepts members in base64 and
/// integers with other sizes than RFC 7518 defines.
fn jwk_key(scope: &Scope<'_>, jwk: Object<'_>) -> Result<AsymmetricKey, Thrown> {
    let member = |name: &'static CStr| jwk.get_property(scope, name);
    let decode = |value: HandleValue<'_>| {
        let text = js::JSString::from_value(scope, value)?;
        encode_string(scope, text, Encoding::Base64Url)
    };
    let kty = crate::support::rust_string(scope, member(c"kty")?);
    let kty = kty.ok_or_else(|| invalid_jwk("Invalid JWK format"))?;
    let (names, message): (&[&'static CStr], &str) = match kty.as_str() {
        "RSA" => (&[c"n", c"e"], "Invalid JWK RSA key"),
        "EC" => (&[c"crv", c"x", c"y"], "Invalid JWK EC key"),
        "OKP" => (&[c"crv", c"x"], "Invalid JWK OKP key"),
        _ => return Err(invalid_jwk(format!("{kty} is not a supported JWK key type")).into()),
    };
    let invalid = || invalid_jwk(message);
    let mut values = Vec::new();
    for name in names {
        let value = member(name)?;
        if !value.is_string() {
            return Err(invalid().into());
        }
        // An unknown curve is reported before the other members are read.
        if kty == "EC" && *name == c"crv" {
            curve_from_name(&String::from_jsval_throwing(scope, value, ())?)?;
        }
        values.push(value);
    }
    let d = member(c"d")?;
    if !d.is_undefined() && !d.is_string() {
        return Err(invalid().into());
    }
    let private = d.is_string();
    let d = if private { decode(d)? } else { Vec::new() };
    if kty == "RSA" {
        let (n, e) = (decode(values[0])?, decode(values[1])?);
        if !private {
            let key = RsaPublicKey::new(&n, &e).ok_or_else(invalid)?;
            return Ok(AsymmetricKey::Public(Rc::new(PublicKey::Rsa(key))));
        }
        let mut parts = Vec::new();
        for name in [c"p", c"q", c"dp", c"dq", c"qi"] {
            let value = member(name)?;
            if !value.is_string() {
                return Err(invalid().into());
            }
            parts.push(decode(value)?);
        }
        let key = RsaPrivateKey::new(&RsaComponents {
            n: &n,
            e: &e,
            d: &d,
            p: &parts[0],
            q: &parts[1],
            dp: &parts[2],
            dq: &parts[3],
            qi: &parts[4],
        });
        let key = PrivateKey::Rsa(Box::new(key.ok_or_else(invalid)?));
        return Ok(AsymmetricKey::Private(Rc::new(key)));
    }
    let curve = String::from_jsval_throwing(scope, values[0], ())?;
    let x = decode(values[1])?;
    if kty == "EC" {
        let curve = curve_from_name(&curve)?;
        let y = decode(values[2])?;
        let public = EcPublicKey::from_coordinates(curve, &x, &y).ok_or_else(invalid)?;
        if !private {
            return Ok(AsymmetricKey::Public(Rc::new(PublicKey::Ec(public))));
        }
        let key = EcPrivateKey::from_scalar(curve, &d)
            .filter(|key| key.public_key() == public)
            .ok_or_else(invalid)?;
        return Ok(AsymmetricKey::Private(Rc::new(PrivateKey::Ec(key))));
    }
    let curve = ["Ed25519", "X25519"]
        .into_iter()
        .find(|name| *name == curve);
    let curve = curve.ok_or_else(invalid)?.to_ascii_lowercase();
    let data = if private { &d } else { &x };
    Ok(curve25519_key(data, &curve, private).ok_or_else(invalid)?)
}

/// The key of the type `key_type`, `ed25519` or `x25519`, with the bytes `data`.
fn curve25519_key(data: &[u8], key_type: &str, private: bool) -> Option<AsymmetricKey> {
    let data = <[u8; CURVE25519_KEY_SIZE]>::try_from(data).ok()?;
    let public = |key| Some(AsymmetricKey::Public(Rc::new(key)));
    let private_key = |key| Some(AsymmetricKey::Private(Rc::new(key)));
    match (key_type, private) {
        ("ed25519", true) => private_key(PrivateKey::ed25519(&data)),
        ("ed25519", false) => public(PublicKey::Ed25519(data)),
        ("x25519", true) => private_key(PrivateKey::x25519(data)),
        ("x25519", false) => public(PublicKey::X25519(data)),
        _ => None,
    }
}

/// The key of the type `key_type` with the bytes `data` in `format`, which is `raw-public`,
/// `raw-private` or `raw-seed`. No supported type has seeds.
fn raw_key(
    data: &[u8],
    format: &str,
    key_type: &str,
    curve: &str,
) -> Result<AsymmetricKey, NodeError> {
    let invalid =
        |message: String| NodeError::new(ErrorKind::TypeError, "ERR_INVALID_ARG_VALUE", message);
    let private = format == "raw-private";
    match key_type {
        "ec" | "ed25519" | "x25519" if format == "raw-seed" => Err(incompatible_key_type()),
        "ec" => {
            let curve = curve_from_name(curve)?;
            let key = if private {
                Some(data)
                    .filter(|data| data.len() == curve.size())
                    .and_then(|data| EcPrivateKey::from_scalar(curve, data))
                    .map(|key| AsymmetricKey::Private(Rc::new(PrivateKey::Ec(key))))
            } else {
                EcPublicKey::from_point(curve, data)
                    .map(|key| AsymmetricKey::Public(Rc::new(PublicKey::Ec(key))))
            };
            key.ok_or_else(|| invalid("Invalid key data".into()))
        }
        "ed25519" | "x25519" => curve25519_key(data, key_type, private)
            .ok_or_else(|| invalid("Invalid key data".into())),
        "rsa" | "rsa-pss" | "dsa" | "dh" => Err(incompatible_key_type()),
        _ => Err(invalid(format!("Invalid asymmetricKeyType: {key_type}"))),
    }
}

/// The encoding in which a key is exported.
pub(super) enum OutputEncoding {
    Jwk,
    /// The bytes of a key on an elliptic curve. `compressed` is the format of the point of a public
    /// key of the type `ec`.
    Raw {
        compressed: bool,
    },
    Encoded {
        encoding: KeyEncoding,
        as_pem: bool,
        /// The cipher and the passphrase with which the key is encrypted.
        encryption: Option<(CipherType, Vec<u8>)>,
    },
}

/// The encoding that `value`, an object named `name`, describes for a key of the type `key_type`,
/// which is a private key if `private` is true. The options are checked as Node.js's `parseKeyEncoding` checks them.
pub(super) fn parse_output_encoding(
    scope: &Scope<'_>,
    value: HandleValue<'_>,
    name: &str,
    private: bool,
    key_type: &str,
) -> Result<OutputEncoding, Thrown> {
    let options = validate_plain_object(scope, value, "options", false)?;
    let invalid = |option: &str, value: HandleValue<'_>, reason: &str| {
        let label = format!("{name}.{option}");
        Thrown::from(NodeError::invalid_arg_value(scope, &label, value, reason))
    };
    let format = options.get_property(scope, c"format")?;
    let kind = options.get_property(scope, c"type")?;
    let kind_name = crate::support::rust_string(scope, kind);
    let format_name = crate::support::rust_string(scope, format);
    let mut raw = None;
    let mut encoding = None;
    match format_name.as_deref() {
        Some("raw-public") if !private => {
            raw = Some(match kind_name.as_deref() {
                None if kind.is_undefined() => false,
                Some("uncompressed") => false,
                Some("compressed") => true,
                _ => return Err(invalid("type", kind, "is invalid")),
            });
        }
        Some("raw-private" | "raw-seed") if private => {
            if !kind.is_undefined() {
                return Err(invalid("type", kind, "is invalid"));
            }
            raw = Some(false);
        }
        Some("jwk" | "pem" | "der") => {
            encoding = match kind_name.as_deref() {
                Some("pkcs1") if !key_type.starts_with("rsa") || key_type == "rsa-pss" => {
                    let reason = "can only be used for RSA keys";
                    return Err(incompatible_options("pkcs1", reason).into());
                }
                Some("pkcs1") => Some(KeyEncoding::Pkcs1),
                Some("spki") if !private => Some(KeyEncoding::Spki),
                Some("pkcs8") if private => Some(KeyEncoding::Pkcs8),
                Some("sec1") if private && key_type != "ec" => {
                    let reason = "can only be used for EC keys";
                    return Err(incompatible_options("sec1", reason).into());
                }
                Some("sec1") if private => Some(KeyEncoding::Sec1),
                _ if kind.is_undefined() && format_name.as_deref() == Some("jwk") => None,
                _ => return Err(invalid("type", kind, "is invalid")),
            };
        }
        _ => return Err(invalid("format", format, "is invalid")),
    }
    let mut encryption = None;
    if private {
        let cipher = options.get_property(scope, c"cipher")?;
        let passphrase = options.get_property(scope, c"passphrase")?;
        let text_encoding = options.get_property(scope, c"encoding")?;
        let encrypted = !cipher.is_undefined() && !cipher.is_null();
        if raw.is_some() {
            if encrypted || !passphrase.is_undefined() {
                return Err(
                    incompatible_options("raw format", "does not support encryption").into(),
                );
            }
        } else if encrypted {
            let Some(cipher_name) = crate::support::rust_string(scope, cipher) else {
                return Err(invalid("cipher", cipher, "is invalid"));
            };
            let name = match encoding {
                Some(KeyEncoding::Pkcs1) => Some("pkcs1"),
                Some(KeyEncoding::Sec1) => Some("sec1"),
                _ => None,
            };
            if let Some(name) = name.filter(|_| format_name.as_deref() == Some("der")) {
                return Err(incompatible_options(name, "does not support encryption").into());
            }
            let text_encoding = crate::support::rust_string(scope, text_encoding);
            let bytes = byte_source(scope, passphrase, text_encoding.as_deref())?;
            let bytes = bytes.ok_or_else(|| invalid("passphrase", passphrase, "is invalid"))?;
            let cipher = CipherType::from_name(&cipher_name).ok_or_else(|| {
                let message = "Unknown cipher";
                NodeError::new(ErrorKind::Error, "ERR_CRYPTO_UNKNOWN_CIPHER", message).native()
            })?;
            encryption = Some((cipher, bytes));
        } else if !passphrase.is_undefined() {
            let reason = "is required when a passphrase is specified";
            return Err(invalid("cipher", cipher, reason));
        }
    }
    Ok(match (raw, encoding) {
        (Some(compressed), _) => {
            if format_name.as_deref() == Some("raw-seed") {
                return Err(incompatible_key_type().into());
            }
            OutputEncoding::Raw { compressed }
        }
        (None, Some(encoding)) if format_name.as_deref() != Some("jwk") => {
            OutputEncoding::Encoded {
                encoding,
                as_pem: format_name.as_deref() == Some("pem"),
                encryption,
            }
        }
        _ => OutputEncoding::Jwk,
    })
}

/// `key` in `encoding`: a string for PEM, an object for a JSON Web Key, and a `Buffer` otherwise.
pub(super) fn encode_key<'s>(
    scope: &'s Scope<'_>,
    key: &AsymmetricKey,
    encoding: &OutputEncoding,
) -> Result<HandleValue<'s>, Thrown> {
    match encoding {
        OutputEncoding::Jwk => {
            if matches!(key.type_name(), "rsa-pss" | "dh") {
                return Err(NodeError::new(
                    ErrorKind::Error,
                    "ERR_CRYPTO_JWK_UNSUPPORTED_KEY_TYPE",
                    "Unsupported JWK Key Type.",
                )
                .into());
            }
            let members = match key {
                AsymmetricKey::Public(key) => key.jwk_members(),
                AsymmetricKey::Private(key) => key.jwk_members(),
            };
            let jwk = Object::new_plain(scope)?;
            for (name, value) in members {
                jwk.set_property(scope, name, value)?;
            }
            Ok(jwk.to_jsval_throwing(scope)?)
        }
        OutputEncoding::Raw { compressed } => {
            let bytes = match key {
                AsymmetricKey::Public(key) => match &**key {
                    PublicKey::Ec(key) => Some(key.point(*compressed)),
                    PublicKey::Ed25519(key) | PublicKey::X25519(key) => Some(key.to_vec()),
                    PublicKey::Rsa(_) | PublicKey::Dh(_) => None,
                },
                AsymmetricKey::Private(key) => match &**key {
                    PrivateKey::Ec(key) => Some(key.scalar()),
                    PrivateKey::Ed25519(key) => Some(key.to_bytes().to_vec()),
                    PrivateKey::X25519 { private, .. } => Some(private.to_vec()),
                    PrivateKey::Rsa(_) | PrivateKey::Dh(_) => None,
                },
            };
            output(scope, &bytes.ok_or_else(incompatible_key_type)?, None)
        }
        OutputEncoding::Encoded {
            encoding,
            as_pem,
            encryption,
        } => {
            let encryption = encryption
                .as_ref()
                .map(|(cipher, passphrase)| KeyEncryption {
                    cipher: *cipher,
                    passphrase,
                });
            match write_key(key, *encoding, *as_pem, encryption) {
                Ok(EncodedKey::Pem(text)) => Ok(text.to_jsval_throwing(scope)?),
                Ok(EncodedKey::Der(bytes)) => output(scope, &bytes, None),
                Err(WriteError::Cipher(error)) => Err(error.throw(scope, false)),
                Err(WriteError::OutOfMemory) => Err(js::error::OutOfMemory.throw(scope).into()),
            }
        }
    }
}
