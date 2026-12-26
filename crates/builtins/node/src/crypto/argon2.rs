// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `argon2` and `argon2Sync`, with the `argon2` crate.

use argon2::{Algorithm, Argon2, AssociatedData, ParamsBuilder, Version};
use js::gc::scope::Scope;
use js::prelude::HandleValue;

use super::{array_buffer_or_view, DeriveError, BUFFER_SOURCE_TYPES};
use crate::errors::{validate_integer, validate_plain_object, validate_string, NodeError, Thrown};

/// The arguments of `argon2` and `argon2Sync`, checked as Node.js's `check` in
/// `lib/internal/crypto/argon2.js` checks them, and a function that derives the key.
pub(super) fn argon2_args(
    scope: &Scope<'_>,
    algorithm: HandleValue<'_>,
    parameters: HandleValue<'_>,
) -> Result<impl FnOnce() -> Result<Vec<u8>, DeriveError>, Thrown> {
    const UINT32_MAX: f64 = 4294967295.0;
    let name = validate_string(scope, algorithm, "algorithm")?;
    let algorithm = match name.as_str() {
        "argon2d" => Algorithm::Argon2d,
        "argon2i" => Algorithm::Argon2i,
        "argon2id" => Algorithm::Argon2id,
        _ => {
            let reason = "must be one of: 'argon2d', 'argon2i', 'argon2id'";
            let error = NodeError::invalid_arg_value(scope, "algorithm", algorithm, reason);
            return Err(error.into());
        }
    };
    let parameters = validate_plain_object(scope, parameters, "parameters", false)?;
    let [parallelism, tag_length, memory, passes] =
        [c"parallelism", c"tagLength", c"memory", c"passes"]
            .map(|name| parameters.get_property(scope, name));
    let (parallelism, tag_length) = (parallelism?, tag_length?);
    let (memory, passes) = (memory?, passes?);
    let bytes = |name: &'static std::ffi::CStr| -> Result<Vec<u8>, Thrown> {
        let value = parameters.get_property(scope, name)?;
        let label = format!("parameters.{}", name.to_string_lossy());
        array_buffer_or_view(scope, value, &label, BUFFER_SOURCE_TYPES)
    };
    let message = bytes(c"message")?;
    let nonce = bytes(c"nonce")?;
    if nonce.len() < 8 {
        return Err(NodeError::out_of_range(
            "parameters.nonce.byteLength",
            ">= 8 && <= 4294967295",
            &nonce.len().to_string(),
        )
        .into());
    }
    let integer = |value, name: &str, min: f64, max: f64| {
        validate_integer(scope, value, &format!("parameters.{name}"), min, max)
    };
    let parallelism = integer(parallelism, "parallelism", 1.0, 16777215.0)?;
    let tag_length = integer(tag_length, "tagLength", 4.0, UINT32_MAX)? as usize;
    let memory = integer(memory, "memory", 8.0 * parallelism, UINT32_MAX)? as u32;
    let passes = integer(passes, "passes", 1.0, UINT32_MAX)? as u32;
    let optional = |name: &'static std::ffi::CStr| {
        if parameters.get_property(scope, name)?.is_undefined() {
            return Ok(Vec::new());
        }
        bytes(name)
    };
    let secret = optional(c"secret")?;
    let associated_data = optional(c"associatedData")?;
    let mut builder = ParamsBuilder::new();
    builder
        .m_cost(memory)
        .t_cost(passes)
        .p_cost(parallelism as u32);
    Ok(move || {
        let data = AssociatedData::new(&associated_data);
        builder.data(data.map_err(|_| DeriveError::Failed)?);
        let params = builder.build().map_err(|_| DeriveError::Failed)?;
        let argon2 = Argon2::new_with_secret(&secret, algorithm, Version::V0x13, params);
        let argon2 = argon2.map_err(|_| DeriveError::Failed)?;
        let mut output = js::typedarray::try_zeroed(tag_length).ok_or(DeriveError::OutOfMemory)?;
        argon2
            .hash_password_into(&message, &nonce, &mut output)
            .map_err(|error| match error {
                argon2::Error::OutOfMemory => DeriveError::OutOfMemory,
                _ => DeriveError::Failed,
            })?;
        Ok(output)
    })
}
