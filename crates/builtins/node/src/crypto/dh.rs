// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `DiffieHellman` and `DiffieHellmanGroup`, over [`web_globals::crypto::dh`].

use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use web_globals::crypto::dh::{DhParams, PublicKeyError};
use web_globals::crypto::rsa::strip_zeros;

use super::ecdh::key_bytes;
use super::operation_failed;
use super::{byte_source, encode_output, validate_int32, OpensslError};
use crate::buffer::Encoding;
use crate::errors::{ErrorKind, NodeError, Thrown};

/// The state of a `DiffieHellman` or a `DiffieHellmanGroup`.
#[core_runtime::jsclass(hidden)]
pub(crate) struct NativeDh {
    #[no_trace]
    params: DhParams,
    /// The big-endian bytes of the private key.
    #[no_trace]
    private: Option<Vec<u8>>,
    /// The big-endian bytes of the public key, which doesn't belong to `private` if `setPublicKey` or
    /// `setPrivateKey` was called after `generateKeys`.
    #[no_trace]
    public: Option<Vec<u8>>,
}

#[core_runtime::jsmethods]
impl NativeDh {}

const MODULUS_TOO_SMALL: OpensslError = OpensslError {
    number: "0280007E",
    library: "Diffie-Hellman routines",
    reason: "modulus too small",
    code: "ERR_OSSL_DH_MODULUS_TOO_SMALL",
};
const BAD_GENERATOR: OpensslError = OpensslError {
    number: "02800065",
    library: "Diffie-Hellman routines",
    reason: "bad generator",
    code: "ERR_OSSL_DH_BAD_GENERATOR",
};

/// `ERR_CRYPTO_INVALID_STATE`.
fn invalid_state(message: &str) -> NodeError {
    NodeError::new(ErrorKind::Error, "ERR_CRYPTO_INVALID_STATE", message).native()
}

/// The types of the arguments for the prime and the generator, as `ERR_INVALID_ARG_TYPE` lists them.
const NUMBER_TYPES: &str = "one of type number or string or an instance of ArrayBuffer, Buffer, \
                            TypedArray, or DataView";

/// Whether `value` is a string that names an encoding.
fn is_encoding(scope: &Scope<'_>, value: HandleValue<'_>) -> bool {
    crate::support::rust_string(scope, value)
        .is_some_and(|name| name == "buffer" || Encoding::parse(&name).is_some())
}

/// The bytes of `value`, a string in the encoding `encoding`, which is UTF-8 for a falsy value, or a
/// buffer.
fn number_bytes(
    scope: &Scope<'_>,
    value: HandleValue<'_>,
    encoding: HandleValue<'_>,
    name: &str,
) -> Result<Vec<u8>, Thrown> {
    let encoding = crate::support::rust_string(scope, encoding);
    byte_source(scope, value, encoding.as_deref())?
        .ok_or_else(|| NodeError::invalid_arg_type(scope, name, NUMBER_TYPES, value).into())
}

/// The parameters of the arguments of `DiffieHellman`, checked in the order in which Node.js checks
/// them.
fn dh_params(scope: &Scope<'_>, args: [HandleValue<'_>; 4]) -> Result<DhParams, Thrown> {
    let [size_or_key, mut key_encoding, mut generator, mut generator_encoding] = args;
    if !size_or_key.is_number() && byte_source(scope, size_or_key, None)?.is_none() {
        let error = NodeError::invalid_arg_type(scope, "sizeOrKey", NUMBER_TYPES, size_or_key);
        return Err(error.into());
    }
    let size = if size_or_key.is_number() {
        Some(validate_int32(
            scope,
            size_or_key,
            "sizeOrKey",
            f64::from(i32::MIN),
        )?)
    } else {
        None
    };
    if js::conversion::to_boolean(key_encoding) && !is_encoding(scope, key_encoding) {
        generator_encoding = generator;
        generator = key_encoding;
        key_encoding = HandleValue::undefined();
    }
    let prime = match size {
        Some(_) => Vec::new(),
        None => number_bytes(scope, size_or_key, key_encoding, "sizeOrKey")?,
    };
    let mut generator_number = None;
    let generator = if !js::conversion::to_boolean(generator) {
        generator_number = Some(2.0);
        Vec::new()
    } else if generator.is_number() {
        let min = f64::from(i32::MIN);
        generator_number = Some(validate_int32(scope, generator, "generator", min)?);
        Vec::new()
    } else {
        number_bytes(scope, generator, generator_encoding, "generator")?
    };
    let bad_generator = || BAD_GENERATOR.throw(scope, false);
    if let Some(size) = size {
        if size < 2.0 {
            return Err(MODULUS_TOO_SMALL.throw(scope, false));
        }
        let generator = generator_number.ok_or_else(|| {
            let message = "Second argument must be an int32";
            NodeError::new(ErrorKind::TypeError, "ERR_INVALID_ARG_TYPE", message)
        })?;
        if generator < 2.0 {
            return Err(bad_generator());
        }
        let params = DhParams::generate(size as usize, generator as u32);
        return Ok(params.ok_or_else(|| {
            let message = "Invalid DH parameters";
            NodeError::new(ErrorKind::TypeError, "ERR_INVALID_ARG_VALUE", message)
        })?);
    }
    let generator = match generator_number {
        Some(number) if number < 2.0 => return Err(bad_generator()),
        Some(number) => (number as u32).to_be_bytes().to_vec(),
        None => generator,
    };
    let significant = strip_zeros(&generator);
    if significant.is_empty() || *significant == [1] {
        return Err(bad_generator());
    }
    let params = DhParams::new(&prime, &generator);
    let params = params.ok_or_else(|| operation_failed("Checking DH parameters failed"))?;
    let (prime, generator) = (params.prime(), params.generator());
    if params.prime_bits() >= 512 && (generator.len(), generator) >= (prime.len(), prime) {
        return Err(bad_generator());
    }
    Ok(params)
}

/// Make `this`, whose state is `state`, an object with `params`, and define its `verifyError`.
fn init_dh(
    scope: &Scope<'_>,
    this: Object<'_>,
    state: NativeDh<'_>,
    params: DhParams,
) -> Result<(), Thrown> {
    let verify_error = params.check();
    {
        let mut data = state.data_mut();
        data.params = params;
        data.private = None;
        data.public = None;
    }
    let flags = js::class_spec::JSPROP_ENUMERATE
        | js::class_spec::JSPROP_READONLY
        | js::class_spec::JSPROP_PERMANENT;
    Ok(this.define_property(scope, c"verifyError", verify_error, flags as u32)?)
}

/// `bytes` in `encoding`, or `error` if there are none, which stands for 0 too.
fn number_output<'s>(
    scope: &'s Scope<'_>,
    bytes: &[u8],
    encoding: Option<HandleValue<'_>>,
    error: &str,
) -> Result<HandleValue<'s>, Thrown> {
    if bytes.is_empty() {
        return Err(invalid_state(error).into());
    }
    encode_output(scope, bytes, encoding)
}

#[core_runtime::jsfunction_class(
    name = "DiffieHellman",
    self_construct,
    state = "NativeDh",
    invalid_this = "crate::errors::invalid_this"
)]
pub mod dh_class {
    use super::*;

    /// <https://nodejs.org/api/crypto.html#class-diffiehellman>
    #[constructor(length = 4)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        size_or_key: HandleValue<'_>,
        key_encoding: HandleValue<'_>,
        generator: HandleValue<'_>,
        generator_encoding: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let args = [size_or_key, key_encoding, generator, generator_encoding];
        let params = dh_params(scope, args)?;
        init_dh(scope, this, state_of(scope, this)?, params)
    }

    /// <https://nodejs.org/api/crypto.html#diffiehellmangeneratekeysencoding>: only generates a private
    /// key if there is none yet.
    #[method(length = 1)]
    pub fn generate_keys<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let public = {
            let state = state_of(scope, this)?;
            let mut data = state.data_mut();
            if data.private.is_none() {
                data.private = data.params.generate_private_key();
            }
            let private = data.private.as_ref();
            let public = private.and_then(|private| data.params.public_key(private));
            let public = public.ok_or_else(|| operation_failed("Key generation failed"))?;
            data.public = Some(public.to_vec());
            public
        };
        encode_output(scope, &public, encoding)
    }

    /// <https://nodejs.org/api/crypto.html#diffiehellmancomputesecretotherpublickey-inputencoding-outputencoding>
    #[method(length = 3)]
    pub fn compute_secret<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        key: HandleValue<'_>,
        input_encoding: Option<HandleValue<'_>>,
        output_encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let key = key_bytes(scope, key, input_encoding)?;
        let secret = {
            let state = state_of(scope, this)?;
            let data = state.data();
            data.params.check_public_key(&key).map_err(|error| {
                let message = match error {
                    PublicKeyError::TooSmall => "Supplied key is too small",
                    PublicKeyError::TooLarge => "Supplied key is too large",
                };
                NodeError::new(ErrorKind::RangeError, "ERR_CRYPTO_INVALID_KEYLEN", message).native()
            })?;
            let private = data.private.as_ref();
            private.and_then(|private| data.params.shared_secret(private, &key))
        };
        let secret = secret.ok_or_else(|| operation_failed("Failed to compute shared secret"))?;
        encode_output(scope, &secret, output_encoding)
    }

    /// <https://nodejs.org/api/crypto.html#diffiehellmangetprimeencoding>
    #[method(length = 1)]
    pub fn get_prime<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let params = state_of(scope, this)?.data().params.clone();
        number_output(scope, params.prime(), encoding, "p is null")
    }

    /// <https://nodejs.org/api/crypto.html#diffiehellmangetgeneratorencoding>
    #[method(length = 1)]
    pub fn get_generator<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let params = state_of(scope, this)?.data().params.clone();
        number_output(scope, params.generator(), encoding, "g is null")
    }

    /// <https://nodejs.org/api/crypto.html#diffiehellmangetpublickeyencoding>
    #[method(length = 1)]
    pub fn get_public_key<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let key = state_of(scope, this)?.data().public.clone();
        let error = "No public key - did you forget to generate one?";
        number_output(scope, &key.unwrap_or_default(), encoding, error)
    }

    /// <https://nodejs.org/api/crypto.html#diffiehellmangetprivatekeyencoding>
    #[method(length = 1)]
    pub fn get_private_key<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let key = state_of(scope, this)?.data().private.clone();
        let error = "No private key - did you forget to generate one?";
        let key = key.unwrap_or_default();
        number_output(scope, strip_zeros(&key), encoding, error)
    }

    /// <https://nodejs.org/api/crypto.html#diffiehellmansetpublickeypublickey-encoding>
    #[method(length = 2)]
    pub fn set_public_key<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        key: HandleValue<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let key = strip_zeros(&key_bytes(scope, key, encoding)?).to_vec();
        state_of(scope, this)?.data_mut().public = Some(key);
        Ok(this)
    }

    /// <https://nodejs.org/api/crypto.html#diffiehellmansetprivatekeyprivatekey-encoding>: the public
    /// key doesn't change until `generateKeys` is called.
    #[method(length = 2)]
    pub fn set_private_key<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        key: HandleValue<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let key = strip_zeros(&key_bytes(scope, key, encoding)?).to_vec();
        state_of(scope, this)?.data_mut().private = Some(key);
        Ok(this)
    }
}

/// Its prototype has those methods of `DiffieHellman` that don't change the keys.
#[core_runtime::jsfunction_class(
    name = "DiffieHellmanGroup",
    self_construct,
    state = "NativeDh",
    invalid_this = "crate::errors::invalid_this"
)]
pub mod dh_group_class {
    use super::*;

    /// <https://nodejs.org/api/crypto.html#class-diffiehellmangroup>
    #[constructor(length = 1)]
    pub fn init(scope: &Scope<'_>, this: Object<'_>, name: HandleValue<'_>) -> Result<(), Thrown> {
        let name = crate::support::rust_string(scope, name).ok_or_else(|| {
            let message = "Group name must be a string";
            NodeError::new(ErrorKind::TypeError, "ERR_INVALID_ARG_TYPE", message)
        })?;
        init_dh(scope, this, state_of(scope, this)?, group_params(&name)?)
    }
}

/// The parameters of the group `name`, or `ERR_CRYPTO_UNKNOWN_DH_GROUP`.
pub(super) fn group_params(name: &str) -> Result<DhParams, NodeError> {
    let code = "ERR_CRYPTO_UNKNOWN_DH_GROUP";
    DhParams::group(name)
        .ok_or_else(|| NodeError::new(ErrorKind::Error, code, "Unknown DH group").native())
}

/// Register the classes, and copy the methods that both have.
pub(super) fn register_classes(scope: &Scope<'_>, global: Object<'_>) -> Result<(), ExnThrown> {
    NativeDh::add_to_global(scope, global);
    dh_class::register(scope)?;
    dh_group_class::register(scope)?;
    let dh = dh_class::prototype_object(scope)?;
    let group = dh_group_class::prototype_object(scope)?;
    let flags = js::class_spec::JSPROP_ENUMERATE as u32;
    for name in [
        c"generateKeys",
        c"computeSecret",
        c"getPrime",
        c"getGenerator",
        c"getPublicKey",
        c"getPrivateKey",
    ] {
        group.define_property(scope, name, dh.get_property(scope, name)?, flags)?;
    }
    Ok(())
}
