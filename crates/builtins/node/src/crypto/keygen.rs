// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The generation of key pairs with `generateKeyPair` and `generateKeyPairSync`.

use std::rc::Rc;

use js::conversion::ToJSVal;
use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use web_globals::crypto::asymmetric::PrivateKey;
use web_globals::crypto::dh::{self, DhParams, DhPrivateKey};
use web_globals::crypto::digest::digest_name;
use web_globals::crypto::ec::{Curve, EcPrivateKey};
use web_globals::crypto::rsa::{
    PssRestriction, RsaKind, RsaPrivateKey, MAX_MODULUS_BITS, MIN_GENERATED_MODULUS_BITS,
};

use super::keys::{
    curve_from_name, encode_key, new_asymmetric_key, parse_output_encoding, AsymmetricKey,
    OutputEncoding,
};
use super::{invalid_digest, validate_int32, validate_uint32, OperationError};
use crate::errors::{validate_plain_object, validate_string, ErrorKind, NodeError, Thrown};

/// The type of a key pair with the parameters of its generation.
enum KeyPairType {
    Rsa {
        modulus_bits: u64,
        exponent: u32,
        kind: RsaKind,
    },
    Ec(Curve),
    Ed25519,
    X25519,
    Dh(DhParams),
    /// A Diffie-Hellman key pair for a new prime with `prime_bits` bits.
    DhPrime {
        prime_bits: usize,
        generator: u32,
    },
}

/// A checked request for a key pair. A key without an encoding is returned as a `KeyObject`.
pub(super) struct KeyPairRequest {
    key_type: KeyPairType,
    public_encoding: Option<OutputEncoding>,
    private_encoding: Option<OutputEncoding>,
}

/// The encoding in the option `name` of `options`.
fn encoding_option(
    scope: &Scope<'_>,
    options: Object<'_>,
    name: &'static std::ffi::CStr,
    private: bool,
    key_type: &str,
) -> Result<Option<OutputEncoding>, Thrown> {
    let value = options.get_property(scope, name)?;
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    let label = format!("options.{}", name.to_string_lossy());
    let is_object = Object::from_raw_value(scope, *value).is_ok_and(|object| !object.is_callable());
    if !is_object {
        return Err(NodeError::invalid_arg_value(scope, &label, value, "is invalid").into());
    }
    parse_output_encoding(scope, value, &label, private, key_type).map(Some)
}

/// Check the arguments of `generateKeyPair` as Node.js's `createJob` does.
pub(super) fn key_pair_request(
    scope: &Scope<'_>,
    key_type: HandleValue<'_>,
    options: HandleValue<'_>,
) -> Result<KeyPairRequest, Thrown> {
    let name = validate_string(scope, key_type, "type")?;
    let (mut public_encoding, mut private_encoding) = (None, None);
    if !options.is_undefined() {
        let options = validate_plain_object(scope, options, "options", false)?;
        public_encoding = encoding_option(scope, options, c"publicKeyEncoding", false, &name)?;
        private_encoding = encoding_option(scope, options, c"privateKeyEncoding", true, &name)?;
    }
    let required_options = || validate_plain_object(scope, options, "options", false);
    let key_type = match name.as_str() {
        "rsa" | "rsa-pss" => {
            let options = required_options()?;
            let modulus_bits = options.get_property(scope, c"modulusLength")?;
            let modulus_bits = validate_uint32(scope, modulus_bits, "options.modulusLength")?;
            let exponent = options.get_property(scope, c"publicExponent")?;
            let exponent = if exponent.is_undefined() || exponent.is_null() {
                65537
            } else {
                validate_uint32(scope, exponent, "options.publicExponent")? as u32
            };
            let kind = if name == "rsa" {
                RsaKind::Unrestricted
            } else {
                RsaKind::Pss(pss_restriction(scope, options)?)
            };
            KeyPairType::Rsa {
                modulus_bits,
                exponent,
                kind,
            }
        }
        "ec" => {
            let options = required_options()?;
            let curve = options.get_property(scope, c"namedCurve")?;
            let curve = validate_string(scope, curve, "options.namedCurve")?;
            let encoding = options.get_property(scope, c"paramEncoding")?;
            let encoding_name = crate::support::rust_string(scope, encoding);
            match encoding_name.as_deref() {
                _ if encoding.is_undefined() || encoding.is_null() => {}
                Some("named") => {}
                Some("explicit") => {
                    let what = "Keys with explicit curve parameters are not supported";
                    return Err(super::plain_error(scope, what));
                }
                _ => {
                    let label = "options.paramEncoding";
                    let reason = "is invalid";
                    return Err(NodeError::invalid_arg_value(scope, label, encoding, reason).into());
                }
            }
            KeyPairType::Ec(curve_from_name(&curve)?)
        }
        "dh" => dh_key_pair_type(scope, required_options()?)?,
        "ed25519" => KeyPairType::Ed25519,
        "x25519" => KeyPairType::X25519,
        _ => {
            let reason = "must be a supported key type";
            return Err(NodeError::invalid_arg_value(scope, "type", key_type, reason).into());
        }
    };
    Ok(KeyPairRequest {
        key_type,
        public_encoding,
        private_encoding,
    })
}

/// `ERR_INCOMPATIBLE_OPTION_PAIR` for the options `first` and `second`.
fn incompatible_options(first: &str, second: &str) -> NodeError {
    NodeError::new(
        ErrorKind::TypeError,
        "ERR_INCOMPATIBLE_OPTION_PAIR",
        format!("Option \"{first}\" cannot be used in combination with option \"{second}\""),
    )
}

/// The parameters of a Diffie-Hellman key pair in `options`: a `group`, or a `prime` or a
/// `primeLength` with a `generator`.
fn dh_key_pair_type(scope: &Scope<'_>, options: Object<'_>) -> Result<KeyPairType, Thrown> {
    let option = |name: &'static std::ffi::CStr| {
        let value = options.get_property(scope, name)?;
        Ok::<_, ExnThrown>((!value.is_null_or_undefined()).then_some(value))
    };
    let (group, prime) = (option(c"group")?, option(c"prime")?);
    let (prime_length, generator) = (option(c"primeLength")?, option(c"generator")?);
    if let Some(group) = group {
        for (value, name) in [
            (prime, "prime"),
            (prime_length, "primeLength"),
            (generator, "generator"),
        ] {
            if value.is_some() {
                return Err(incompatible_options("group", name).into());
            }
        }
        let group = validate_string(scope, group, "options.group")?;
        return Ok(KeyPairType::Dh(super::dh::group_params(&group)?));
    }
    let mut prime_bits = 0;
    let prime = match (prime, prime_length) {
        (Some(_), Some(_)) => return Err(incompatible_options("prime", "primeLength").into()),
        (Some(prime), None) => {
            let view = crate::errors::validate_buffer(scope, prime, "options.prime")?;
            Some(view.copy_bytes(scope)?)
        }
        (None, Some(length)) => {
            prime_bits = validate_int32(scope, length, "options.primeLength", 0.0)? as usize;
            None
        }
        (None, None) => {
            return Err(NodeError::new(
                ErrorKind::TypeError,
                "ERR_MISSING_OPTION",
                "At least one of the group, prime, or primeLength options is required",
            )
            .into());
        }
    };
    let generator = match generator {
        Some(generator) => validate_int32(scope, generator, "options.generator", 0.0)? as u32,
        None => 2,
    };
    Ok(match prime {
        Some(prime) => {
            let params = DhParams::new(&prime, &generator.to_be_bytes());
            let message = "error:02800067:Diffie-Hellman routines::modulus too large";
            KeyPairType::Dh(params.ok_or_else(|| super::plain_error(scope, message))?)
        }
        None => KeyPairType::DhPrime {
            prime_bits,
            generator,
        },
    })
}

/// The restriction of a key of the type `rsa-pss` in `options`, or `None` if there is none.
fn pss_restriction(
    scope: &Scope<'_>,
    options: Object<'_>,
) -> Result<Option<PssRestriction>, Thrown> {
    let option = |name: &'static std::ffi::CStr| options.get_property(scope, name);
    let hash = option(c"hash")?;
    let mgf1_hash = option(c"mgf1Hash")?;
    let hash_algorithm = option(c"hashAlgorithm")?;
    let mgf1_hash_algorithm = option(c"mgf1HashAlgorithm")?;
    let salt_length = option(c"saltLength")?;
    let salt_length = if salt_length.is_undefined() {
        None
    } else {
        Some(validate_int32(
            scope,
            salt_length,
            "options.saltLength",
            0.0,
        )?)
    };
    let string = |value: HandleValue<'_>, label: &str| {
        if value.is_undefined() {
            return Ok(None);
        }
        validate_string(scope, value, label).map(Some)
    };
    let mut digest = string(hash_algorithm, "options.hashAlgorithm")?;
    let mut mgf1_digest = string(mgf1_hash_algorithm, "options.mgf1HashAlgorithm")?;
    for (value, name, replacement, current) in [
        (hash, "hash", "hashAlgorithm", &mut digest),
        (mgf1_hash, "mgf1Hash", "mgf1HashAlgorithm", &mut mgf1_digest),
    ] {
        if value.is_undefined() {
            continue;
        }
        let message =
            format!("\"options.{name}\" is deprecated, use \"options.{replacement}\" instead.");
        crate::process::deprecation_warning(scope, &message, "DEP0154")?;
        let label = format!("options.{name}");
        let given = validate_string(scope, value, &label)?;
        match current {
            Some(current) if !current.is_empty() => {
                if *current != given {
                    let error = NodeError::invalid_arg_value(scope, &label, value, "is invalid");
                    return Err(error.into());
                }
            }
            _ => *current = Some(given),
        }
    }
    if digest.is_none() && mgf1_digest.is_none() && salt_length.is_none() {
        return Ok(None);
    }
    let digest = match digest {
        Some(name) => digest_name(&name).ok_or_else(|| invalid_digest(&name))?,
        None => "sha1",
    };
    let mgf1_digest = match mgf1_digest {
        Some(name) => digest_name(&name).ok_or_else(|| {
            NodeError::new(
                ErrorKind::TypeError,
                "ERR_CRYPTO_INVALID_DIGEST",
                format!("Invalid MGF1 digest: {name}"),
            )
            .native()
        })?,
        None => digest,
    };
    let salt_length = match salt_length {
        Some(length) if length > 255.0 => {
            let message = "A saltLength of more than 255 bytes is not supported";
            return Err(super::plain_error(scope, message));
        }
        Some(length) => length as u8,
        None => {
            web_globals::with_digest!(digest, |D| <D as digest::Digest>::output_size() as u8)
        }
    };
    Ok(Some(PssRestriction {
        digest,
        mgf1_digest,
        salt_length,
    }))
}

/// Generate the key pair of `request`.
pub(super) fn generate(request: &KeyPairRequest) -> Result<PrivateKey, OperationError> {
    match request.key_type {
        KeyPairType::Rsa {
            modulus_bits,
            exponent,
            kind,
        } => {
            let failed = OperationError::Failed;
            if modulus_bits < MIN_GENERATED_MODULUS_BITS as u64 {
                let message = "error:1C8000AB:Provider routines::key size too small";
                return Err(failed(message));
            }
            if modulus_bits > MAX_MODULUS_BITS as u64 || exponent == 0 {
                return Err(failed("Key generation job failed"));
            }
            if exponent < 3 || exponent.is_multiple_of(2) {
                let message = "error:020000B2:rsa routines::pub exponent out of range";
                return Err(failed(message));
            }
            let mut key = RsaPrivateKey::generate(modulus_bits as usize, exponent)
                .ok_or(failed("Key generation job failed"))?;
            key.set_kind(kind);
            Ok(PrivateKey::Rsa(Box::new(key)))
        }
        KeyPairType::Ec(curve) => Ok(PrivateKey::Ec(EcPrivateKey::generate(curve))),
        KeyPairType::Ed25519 => Ok(PrivateKey::generate_ed25519()),
        KeyPairType::X25519 => Ok(PrivateKey::generate_x25519()),
        KeyPairType::Dh(ref params) => generate_dh(params.clone()),
        KeyPairType::DhPrime {
            prime_bits,
            generator,
        } => {
            check_dh_prime_size(prime_bits)?;
            let params = DhParams::generate(prime_bits, generator);
            generate_dh(params.ok_or(OperationError::Failed("Key generation job failed"))?)
        }
    }
}

/// The error for a prime of `bits` bits that is too small or too large for Diffie-Hellman keys.
fn check_dh_prime_size(bits: usize) -> Result<(), OperationError> {
    if bits < dh::MIN_PRIME_BITS {
        let message = "error:0280007E:Diffie-Hellman routines::modulus too small";
        return Err(OperationError::Failed(message));
    }
    if bits > dh::MAX_PRIME_BITS {
        let message = "error:02800067:Diffie-Hellman routines::modulus too large";
        return Err(OperationError::Failed(message));
    }
    Ok(())
}

/// Generate a Diffie-Hellman key pair for `params`.
fn generate_dh(params: DhParams) -> Result<PrivateKey, OperationError> {
    check_dh_prime_size(params.prime_bits())?;
    let key = DhPrivateKey::generate(params);
    let key = key.ok_or(OperationError::Failed("Key generation job failed"))?;
    Ok(PrivateKey::Dh(Box::new(key)))
}

/// The public and the private key of `private` as JS values, in the encodings of `request`.
pub(super) fn key_pair_values<'s>(
    scope: &'s Scope<'_>,
    request: &KeyPairRequest,
    private: PrivateKey,
) -> Result<[HandleValue<'s>; 2], Thrown> {
    let public = AsymmetricKey::Public(Rc::new(private.public_key()));
    let private = AsymmetricKey::Private(Rc::new(private));
    let convert = |key: AsymmetricKey, encoding: &Option<OutputEncoding>| match encoding {
        Some(encoding) => encode_key(scope, &key, encoding),
        None => {
            let key: Result<_, ExnThrown> = new_asymmetric_key(scope, key);
            Ok(key?.to_jsval_throwing(scope)?)
        }
    };
    Ok([
        convert(public, &request.public_encoding)?,
        convert(private, &request.private_encoding)?,
    ])
}
