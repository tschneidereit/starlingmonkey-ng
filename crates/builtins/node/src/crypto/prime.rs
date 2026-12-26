// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `generatePrime` and `checkPrime` and their synchronous versions, over
//! [`web_globals::crypto::prime`].

use js::conversion::ToJSVal;
use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use web_globals::crypto::prime::{check_prime, generate_prime, PrimeError, PrimeOptions};

use super::{byte_source, validate_int32, OpensslError, OperationError};
use crate::errors::{
    validate_boolean, validate_function, validate_plain_object, ErrorKind, NodeError, Thrown,
};

/// The types of a number, as `ERR_INVALID_ARG_TYPE` lists them.
const NUMBER_TYPES: &str =
    "of type bigint or an instance of ArrayBuffer, TypedArray, Buffer, or DataView";

/// The big-endian bytes of `value`, named `name`, which is a `BigInt` or a buffer.
fn number_bytes(scope: &Scope<'_>, value: HandleValue<'_>, name: &str) -> Result<Vec<u8>, Thrown> {
    if !value.is_bigint() {
        let bytes = if value.is_string() {
            None
        } else {
            byte_source(scope, value, None)?
        };
        return bytes
            .ok_or_else(|| NodeError::invalid_arg_type(scope, name, NUMBER_TYPES, value).into());
    }
    let number = js::bigint::to_bigint(scope, value)?;
    let digits = js::bigint::to_string(scope, number, 16)?;
    let digits = js::JSString::from_handle(digits).ok_or(ExnThrown)?;
    let digits = digits.to_utf8(scope)?;
    if let Some(magnitude) = digits.strip_prefix('-') {
        let mut received = js::JSString::from_value(scope, value)?.to_utf8(scope)?;
        // Node.js separates groups of digits for numbers above 2^32.
        if magnitude.len() > 8 && magnitude != "100000000" {
            received = crate::errors::add_numerical_separator(&received);
        }
        return Err(NodeError::out_of_range(name, ">= 0", &format!("{received}n")).into());
    }
    let mut bytes = Vec::with_capacity(digits.len().div_ceil(2));
    let (first, rest) = digits.as_bytes().split_at(digits.len() % 2);
    for pair in [first].into_iter().chain(rest.chunks(2)) {
        let byte = pair.iter().fold(0, |byte, digit| {
            byte << 4 | char::from(*digit).to_digit(16).unwrap_or(0) as u8
        });
        bytes.push(byte);
    }
    Ok(bytes)
}

/// The `BigInt` with the big-endian `bytes`.
fn bigint<'s>(scope: &'s Scope<'_>, bytes: &[u8]) -> Result<HandleValue<'s>, ExnThrown> {
    let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    let digits = format!("0x{digits}").as_str().to_jsval_throwing(scope)?;
    let number = js::bigint::to_bigint(scope, digits)?;
    Ok(scope.root_value(js::value::from_bigint(number)))
}

/// The failure of an operation because of `error`, which has the message of OpenSSL's error.
fn failed(error: PrimeError) -> OperationError {
    OperationError::Failed(match error {
        PrimeError::TooSmall => "error:01800076:bignum routines::bits too small",
        PrimeError::TooLarge => "error:01800072:bignum routines::bignum too long",
        PrimeError::DivisionByZero => "error:01800067:bignum routines::div by zero",
        PrimeError::Impossible => "Prime generation job failed",
    })
}

/// The arguments of `generatePrime` and `generatePrimeSync`, checked as Node.js's
/// `createRandomPrimeJob` checks them.
struct PrimeRequest {
    bits: u32,
    safe: bool,
    bigint: bool,
    add: Option<Vec<u8>>,
    rem: Option<Vec<u8>>,
}

impl PrimeRequest {
    fn new(scope: &Scope<'_>, bits: f64, options: HandleValue<'_>) -> Result<Self, Thrown> {
        let mut request = PrimeRequest {
            bits: bits as u32,
            safe: false,
            bigint: false,
            add: None,
            rem: None,
        };
        if options.is_undefined() {
            return Ok(request);
        }
        let options = validate_plain_object(scope, options, "options", false)?;
        let option = |name: &'static std::ffi::CStr| {
            let value = options.get_property(scope, name)?;
            Ok::<_, ExnThrown>((!value.is_undefined()).then_some(value))
        };
        let (safe, bigint) = (option(c"safe")?, option(c"bigint")?);
        let (add, rem) = (option(c"add")?, option(c"rem")?);
        if let Some(safe) = safe {
            request.safe = validate_boolean(scope, safe, "options.safe")?;
        }
        if let Some(bigint) = bigint {
            request.bigint = validate_boolean(scope, bigint, "options.bigint")?;
        }
        if let Some(add) = add {
            request.add = Some(number_bytes(scope, add, "options.add")?);
        }
        if let Some(rem) = rem {
            request.rem = Some(number_bytes(scope, rem, "options.rem")?);
        }
        if let Some(add) = &request.add {
            let out_of_range = |message| {
                NodeError::new(ErrorKind::RangeError, "ERR_OUT_OF_RANGE", message).native()
            };
            let add = web_globals::crypto::rsa::strip_zeros(add);
            let leading = add.first().map_or(0, |byte| byte.leading_zeros() as usize);
            if add.len() * 8 - leading > request.bits as usize {
                return Err(out_of_range("invalid options.add").into());
            }
            if let Some(rem) = &request.rem {
                let rem = web_globals::crypto::rsa::strip_zeros(rem);
                if (rem.len(), rem) >= (add.len(), add) {
                    return Err(out_of_range("invalid options.rem").into());
                }
            }
        }
        Ok(request)
    }

    fn generate(&self) -> Result<Box<[u8]>, OperationError> {
        let options = PrimeOptions {
            safe: self.safe,
            add: self.add.as_deref(),
            rem: self.rem.as_deref(),
        };
        generate_prime(self.bits, options).map_err(failed)
    }

    /// The prime `bytes` as a `BigInt` or as an `ArrayBuffer`.
    fn value<'s>(&self, scope: &'s Scope<'_>, bytes: &[u8]) -> Result<HandleValue<'s>, ExnThrown> {
        if self.bigint {
            return bigint(scope, bytes);
        }
        js::ArrayBuffer::with_data(scope, bytes)?.to_jsval_throwing(scope)
    }
}

/// The options and the callback in the arguments `options` and `callback`, the first of which can be
/// left out.
fn options_and_callback<'a>(
    options: HandleValue<'a>,
    callback: HandleValue<'a>,
) -> (HandleValue<'a>, HandleValue<'a>) {
    if js::function::is_callable(options) {
        (HandleValue::undefined(), options)
    } else {
        (options, callback)
    }
}

/// Call `callback` in a later turn of the event loop with the error, or with `undefined` and the
/// value that `convert` makes of the result.
fn finish<'s, T>(
    scope: &'s Scope<'_>,
    result: Result<T, OperationError>,
    callback: Object<'_>,
    convert: impl FnOnce(T) -> Result<HandleValue<'s>, ExnThrown>,
) -> Result<(), ExnThrown> {
    let callback = callback.to_jsval_throwing(scope)?;
    let undefined = HandleValue::undefined();
    match result {
        Ok(value) => {
            crate::timers::create_immediate(scope, callback, &[undefined, convert(value)?])?;
        }
        Err(error) => {
            let error = error.to_callback_value(scope);
            crate::timers::create_immediate(scope, callback, &[error])?;
        }
    }
    Ok(())
}

/// <https://nodejs.org/api/crypto.html#cryptogenerateprimesize-options-callback>
pub(super) fn generate(
    scope: &Scope<'_>,
    [size, options, callback]: [HandleValue<'_>; 3],
) -> Result<(), Thrown> {
    let bits = validate_int32(scope, size, "size", 1.0)?;
    let (options, callback) = options_and_callback(options, callback);
    let callback = validate_function(scope, callback, "callback")?;
    let request = PrimeRequest::new(scope, bits, options)?;
    let prime = request.generate();
    Ok(finish(scope, prime, callback, |prime| {
        request.value(scope, &prime)
    })?)
}

/// <https://nodejs.org/api/crypto.html#cryptogenerateprimesyncsize-options>
pub(super) fn generate_sync<'s>(
    scope: &'s Scope<'_>,
    size: HandleValue<'_>,
    options: HandleValue<'_>,
) -> Result<HandleValue<'s>, Thrown> {
    let bits = validate_int32(scope, size, "size", 1.0)?;
    let request = PrimeRequest::new(scope, bits, options)?;
    let prime = request.generate().map_err(|error| error.throw(scope))?;
    Ok(request.value(scope, &prime)?)
}

/// The `checks` option in `options`.
fn checks_option(scope: &Scope<'_>, options: HandleValue<'_>) -> Result<u32, Thrown> {
    if options.is_undefined() {
        return Ok(0);
    }
    let options = validate_plain_object(scope, options, "options", false)?;
    let checks = options.get_property(scope, c"checks")?;
    if checks.is_undefined() {
        return Ok(0);
    }
    Ok(validate_int32(scope, checks, "options.checks", 0.0)? as u32)
}

/// Whether `candidate` is prime. A candidate that is too large is an error that is thrown even if there
/// is a callback.
fn check_bytes(scope: &Scope<'_>, candidate: &[u8], checks: u32) -> Result<bool, Thrown> {
    check_prime(candidate, checks).map_err(|_| {
        let error = OpensslError {
            number: "01800072",
            library: "bignum routines",
            reason: "bignum too long",
            code: "ERR_OSSL_BN_BIGNUM_TOO_LONG",
        };
        error.throw(scope, false)
    })
}

/// <https://nodejs.org/api/crypto.html#cryptocheckprimecandidate-options-callback>
pub(super) fn check(
    scope: &Scope<'_>,
    [candidate, options, callback]: [HandleValue<'_>; 3],
) -> Result<(), Thrown> {
    let candidate = number_bytes(scope, candidate, "candidate")?;
    let (options, callback) = options_and_callback(options, callback);
    let callback = validate_function(scope, callback, "callback")?;
    let checks = checks_option(scope, options)?;
    let prime = check_bytes(scope, &candidate, checks)?;
    Ok(finish(scope, Ok(prime), callback, |prime| {
        prime.to_jsval_throwing(scope)
    })?)
}

/// <https://nodejs.org/api/crypto.html#cryptocheckprimesynccandidate-options>
pub(super) fn check_sync(
    scope: &Scope<'_>,
    candidate: HandleValue<'_>,
    options: HandleValue<'_>,
) -> Result<bool, Thrown> {
    let candidate = number_bytes(scope, candidate, "candidate")?;
    let checks = checks_option(scope, options)?;
    check_bytes(scope, &candidate, checks)
}
