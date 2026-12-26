// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The key agreements of `node:crypto`: `ECDH`, and `diffieHellman` with keys of the types `ec`,
//! `x25519` and `dh`.

use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use web_globals::crypto::asymmetric::{x25519_shared_secret, PrivateKey, PublicKey};
use web_globals::crypto::ec::{Curve, EcPrivateKey, EcPublicKey};
use web_globals::crypto::rsa::strip_zeros;

use super::keys::{curve_from_name, curve_name, invalid_curve, key_input, key_object, KeyContext};
use super::{
    byte_source, encode_output, finish_operation, operation_failed, output, OpensslError,
    OperationError, BUFFER_SOURCE_TYPES,
};
use crate::errors::{validate_plain_object, validate_string, ErrorKind, NodeError, Thrown};

/// OpenSSL's names of the supported curves, as `getCurves` lists them.
pub(super) const CURVES: &[&str] = &["prime256v1", "secp256k1", "secp384r1", "secp521r1"];

/// The state of an `ECDH`.
#[core_runtime::jsclass(hidden)]
pub(crate) struct NativeEcdh {
    #[no_trace]
    curve: Curve,
    #[no_trace]
    private: Option<EcPrivateKey>,
    /// The public key, which doesn't belong to `private` if `setPublicKey` set another one.
    #[no_trace]
    public: Option<EcPublicKey>,
}

#[core_runtime::jsmethods]
impl NativeEcdh {}

/// The curve with OpenSSL's name in the argument `curve`. NIST's names aren't supported.
fn curve_argument(scope: &Scope<'_>, curve: HandleValue<'_>) -> Result<Curve, Thrown> {
    let name = validate_string(scope, curve, "curve")?;
    let curve = curve_from_name(&name).ok();
    let curve = curve.filter(|curve| curve_name(*curve) == name);
    Ok(curve.ok_or_else(invalid_curve)?)
}

/// The bytes of the argument `key`, a string in `encoding` or a buffer.
pub(super) fn key_bytes(
    scope: &Scope<'_>,
    key: HandleValue<'_>,
    encoding: Option<HandleValue<'_>>,
) -> Result<Vec<u8>, Thrown> {
    let encoding = encoding.and_then(|encoding| crate::support::rust_string(scope, encoding));
    byte_source(scope, key, encoding.as_deref())?
        .ok_or_else(|| NodeError::invalid_arg_type(scope, "key", BUFFER_SOURCE_TYPES, key).into())
}

/// The format of a point.
#[derive(Clone, Copy)]
enum PointFormat {
    Compressed,
    Uncompressed,
    /// The uncompressed format with the sign of the compressed format.
    Hybrid,
}

impl PointFormat {
    /// The format that the argument `format` names, which is uncompressed for a falsy value.
    fn from_argument(scope: &Scope<'_>, format: Option<HandleValue<'_>>) -> Result<Self, Thrown> {
        let Some(format) = format.filter(|format| js::conversion::to_boolean(*format)) else {
            return Ok(PointFormat::Uncompressed);
        };
        match crate::support::rust_string(scope, format).as_deref() {
            Some("compressed") => Ok(PointFormat::Compressed),
            Some("hybrid") => Ok(PointFormat::Hybrid),
            Some("uncompressed") => Ok(PointFormat::Uncompressed),
            _ => {
                let format = crate::errors::js_string(scope, format)?;
                Err(NodeError::new(
                    ErrorKind::TypeError,
                    "ERR_CRYPTO_ECDH_INVALID_FORMAT",
                    format!("Invalid ECDH format: {format}"),
                )
                .into())
            }
        }
    }

    fn encode(self, key: &EcPublicKey) -> Vec<u8> {
        match self {
            PointFormat::Compressed => key.point(true),
            PointFormat::Uncompressed => key.point(false),
            PointFormat::Hybrid => {
                let mut point = key.point(false);
                point[0] = 6 | (point[point.len() - 1] & 1);
                point
            }
        }
    }
}

/// The public key with the point `bytes` in one of the three formats.
fn decode_point(curve: Curve, bytes: &[u8]) -> Option<EcPublicKey> {
    let (first @ (6 | 7), Some(last)) = (*bytes.first()?, bytes.last()) else {
        return EcPublicKey::from_point(curve, bytes);
    };
    if first & 1 != last & 1 {
        return None;
    }
    let mut point = bytes.to_vec();
    point[0] = 4;
    EcPublicKey::from_point(curve, &point)
}

/// The error for a public key that can't be parsed.
fn invalid_point() -> NodeError {
    operation_failed("Failed to convert Buffer to EC_POINT")
}

#[core_runtime::jsfunction_class(
    name = "ECDH",
    self_construct,
    state = "NativeEcdh",
    invalid_this = "crate::errors::invalid_this"
)]
pub mod ecdh_class {
    use super::*;

    /// <https://nodejs.org/api/crypto.html#class-ecdh>
    #[constructor(length = 1)]
    pub fn init(scope: &Scope<'_>, this: Object<'_>, curve: HandleValue<'_>) -> Result<(), Thrown> {
        let curve = curve_argument(scope, curve)?;
        let state = state_of(scope, this)?;
        let mut data = state.data_mut();
        data.curve = curve;
        data.private = None;
        data.public = None;
        Ok(())
    }

    /// <https://nodejs.org/api/crypto.html#ecdhcomputesecretotherpublickey-inputencoding-outputencoding>
    #[method(length = 3)]
    pub fn compute_secret<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        key: HandleValue<'_>,
        input_encoding: Option<HandleValue<'_>>,
        output_encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let bytes = key_bytes(scope, key, input_encoding)?;
        let secret = {
            let state = state_of(scope, this)?;
            let data = state.data();
            if let (Some(private), Some(public)) = (&data.private, &data.public) {
                if private.public_key() != *public {
                    return Err(NodeError::new(
                        ErrorKind::RangeError,
                        "ERR_CRYPTO_INVALID_KEYPAIR",
                        "Invalid key pair",
                    )
                    .native()
                    .into());
                }
            }
            let other = decode_point(data.curve, &bytes).ok_or_else(|| {
                NodeError::new(
                    ErrorKind::Error,
                    "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY",
                    "Public key is not valid for specified curve",
                )
            })?;
            let private = data.private.as_ref();
            private.and_then(|private| private.diffie_hellman(&other))
        };
        let secret = secret.ok_or_else(|| operation_failed("Failed to compute ECDH key"))?;
        encode_output(scope, &secret, output_encoding)
    }

    /// <https://nodejs.org/api/crypto.html#ecdhsetprivatekeyprivatekey-encoding>
    #[method(length = 2)]
    pub fn set_private_key<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        key: HandleValue<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let bytes = key_bytes(scope, key, encoding)?;
        let state = state_of(scope, this)?;
        let curve = state.data().curve;
        let private = EcPrivateKey::from_scalar(curve, &bytes).ok_or_else(|| {
            NodeError::new(
                ErrorKind::RangeError,
                "ERR_CRYPTO_INVALID_KEYTYPE",
                "Private key is not valid for specified curve.",
            )
            .native()
        })?;
        let mut data = state.data_mut();
        data.public = Some(private.public_key());
        data.private = Some(private);
        Ok(this)
    }

    /// <https://nodejs.org/api/crypto.html#ecdhsetpublickeypublickey-encoding>. Emits DEP0031 the
    /// first time.
    #[method(length = 2)]
    pub fn set_public_key<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        key: HandleValue<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        crate::process::deprecate_once(scope, "ecdh.setPublicKey() is deprecated.", "DEP0031")?;
        let bytes = key_bytes(scope, key, encoding)?;
        let state = state_of(scope, this)?;
        let curve = state.data().curve;
        let public = decode_point(curve, &bytes).ok_or_else(invalid_point)?;
        state.data_mut().public = Some(public);
        Ok(this)
    }

    /// <https://nodejs.org/api/crypto.html#ecdhgetprivatekeyencoding>: the private key without zeros
    /// at the start.
    #[method(length = 1)]
    pub fn get_private_key<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let private = state_of(scope, this)?.data().private.clone();
        let private = private.ok_or_else(|| operation_failed("Failed to get ECDH private key"))?;
        encode_output(scope, strip_zeros(&private.scalar()), encoding)
    }

    /// <https://nodejs.org/api/crypto.html#ecdhgeneratekeysencoding-format>
    #[method(length = 2)]
    pub fn generate_keys<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        encoding: Option<HandleValue<'s>>,
        format: Option<HandleValue<'s>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        {
            let state = state_of(scope, this)?;
            let private = EcPrivateKey::generate(state.data().curve);
            let mut data = state.data_mut();
            data.public = Some(private.public_key());
            data.private = Some(private);
        }
        let undefined = HandleValue::undefined();
        let args = [encoding.unwrap_or(undefined), format.unwrap_or(undefined)];
        Ok(js::Function::call_by_name(
            scope,
            this.handle(),
            c"getPublicKey",
            &args,
        )?)
    }

    /// <https://nodejs.org/api/crypto.html#ecdhgetpublickeyencoding-format>
    #[method(length = 2)]
    pub fn get_public_key<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        encoding: Option<HandleValue<'_>>,
        format: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let format = PointFormat::from_argument(scope, format)?;
        let public = state_of(scope, this)?.data().public.clone();
        let public = public.ok_or_else(|| operation_failed("Failed to get ECDH public key"))?;
        encode_output(scope, &format.encode(&public), encoding)
    }

    /// <https://nodejs.org/api/crypto.html#static-method-ecdhconvertkeykey-curve-inputencoding-outputencoding-format>
    #[static_method(length = 5)]
    pub fn convert_key<'s>(
        scope: &'s Scope<'_>,
        args: js::function::RestArgs<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let [key, curve, input_encoding, output_encoding, format] =
            [0, 1, 2, 3, 4].map(|index| super::super::arg(&args, index));
        validate_string(scope, curve, "curve")?;
        let bytes = key_bytes(scope, key, Some(input_encoding))?;
        let format = PointFormat::from_argument(scope, Some(format))?;
        if bytes.is_empty() {
            return Ok(js::conversion::ToJSVal::to_jsval_throwing(&"", scope)?);
        }
        let curve = curve_argument(scope, curve)?;
        let key = decode_point(curve, &bytes).ok_or_else(invalid_point)?;
        encode_output(scope, &format.encode(&key), Some(output_encoding))
    }
}

/// `ERR_CRYPTO_INCOMPATIBLE_KEY` if `private` and `public` are `KeyObject`s whose types don't fit
/// each other.
fn check_key_objects(
    scope: &Scope<'_>,
    private: HandleValue<'_>,
    public: HandleValue<'_>,
) -> Result<(), NodeError> {
    let info = |value| key_object(scope, value)?.asymmetric_type();
    let (Some((true, private)), Some((_, public))) = (info(private), info(public)) else {
        return Ok(());
    };
    if private == public && matches!(private, "ec" | "x25519" | "dh") {
        return Ok(());
    }
    Err(NodeError::new(
        ErrorKind::Error,
        "ERR_CRYPTO_INCOMPATIBLE_KEY",
        format!("Incompatible key types for Diffie-Hellman: {private} and {public}"),
    ))
}

const MISMATCHING_PARAMETERS: OperationError = OperationError::Openssl(OpensslError {
    number: "1C8000CB",
    library: "Provider routines",
    reason: "mismatching domain parameters",
    code: "ERR_OSSL_MISMATCHING_DOMAIN_PARAMETERS",
});

fn shared_secret(private: &PrivateKey, public: &PublicKey) -> Result<Vec<u8>, OperationError> {
    match (private, public) {
        (PrivateKey::Dh(private), PublicKey::Dh(public)) => {
            let params = &private.public.params;
            if *params != public.params {
                return Err(MISMATCHING_PARAMETERS);
            }
            let secret = params.shared_secret(&private.private, &public.public);
            secret.ok_or(OperationError::Failed("Deriving bits failed"))
        }
        (PrivateKey::Ec(private), PublicKey::Ec(public)) => {
            private.diffie_hellman(public).ok_or(MISMATCHING_PARAMETERS)
        }
        (PrivateKey::X25519 { private, .. }, PublicKey::X25519(public)) => {
            let secret = x25519_shared_secret(private, public).map(Vec::from);
            secret.ok_or(OperationError::Openssl(OpensslError {
                number: "1C8000A4",
                library: "Provider routines",
                reason: "failed during derivation",
                code: "ERR_OSSL_FAILED_DURING_DERIVATION",
            }))
        }
        _ => Err(super::sign::NOT_SUPPORTED_FOR_KEY),
    }
}

/// <https://nodejs.org/api/crypto.html#cryptodiffiehellmanoptions-callback>
pub(super) fn diffie_hellman<'s>(
    scope: &'s Scope<'_>,
    options: HandleValue<'_>,
    callback: Option<HandleValue<'_>>,
) -> Result<HandleValue<'s>, Thrown> {
    let options = validate_plain_object(scope, options, "options", false)?;
    let callback = match callback.filter(|callback| !callback.is_undefined()) {
        Some(callback) => Some(crate::errors::validate_function(
            scope, callback, "callback",
        )?),
        None => None,
    };
    let private = options.get_property(scope, c"privateKey")?;
    let public = options.get_property(scope, c"publicKey")?;
    for (value, name) in [
        (private, "options.privateKey"),
        (public, "options.publicKey"),
    ] {
        if value.is_undefined() {
            return Err(NodeError::invalid_arg_value(scope, name, value, "is invalid").into());
        }
    }
    check_key_objects(scope, private, public)?;
    let public = key_input(
        scope,
        public,
        KeyContext::ConsumePublic,
        "options.publicKey",
    )?;
    let private = key_input(
        scope,
        private,
        KeyContext::ConsumePrivate,
        "options.privateKey",
    )?;
    let public = public.read(scope)?.public_key();
    let private = private.read_private(scope)?;
    let secret = shared_secret(&private, &public);
    finish_operation(scope, secret, callback, |secret| {
        output(scope, &secret, None)
    })
}

pub(super) fn register_classes(scope: &Scope<'_>, global: Object<'_>) -> Result<(), ExnThrown> {
    NativeEcdh::add_to_global(scope, global);
    ecdh_class::register(scope)?;
    Ok(())
}
