// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The errors of `node:http2`.

use js::conversion::{FromJSVal, ToJSVal};
use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::constants::ERROR_NAMES;
use super::engine::nghttp2;
use crate::errors::{number_to_string, ErrorKind, NodeError};

fn error(code: &'static str, message: impl Into<String>) -> NodeError {
    NodeError::new(ErrorKind::Error, code, message)
}

pub(super) fn invalid_session() -> NodeError {
    error(
        "ERR_HTTP2_INVALID_SESSION",
        "The session has been destroyed",
    )
}

pub(super) fn goaway_session() -> NodeError {
    error(
        "ERR_HTTP2_GOAWAY_SESSION",
        "New streams cannot be created after receiving a GOAWAY",
    )
}

pub(super) fn invalid_stream() -> NodeError {
    error("ERR_HTTP2_INVALID_STREAM", "The stream has been destroyed")
}

pub(super) fn out_of_streams() -> NodeError {
    error(
        "ERR_HTTP2_OUT_OF_STREAMS",
        "No stream ID is available because maximum stream ID has been reached",
    )
}

pub(super) fn headers_sent() -> NodeError {
    error(
        "ERR_HTTP2_HEADERS_SENT",
        "Response has already been initiated.",
    )
}

pub(super) fn no_socket_manipulation() -> NodeError {
    error(
        "ERR_HTTP2_NO_SOCKET_MANIPULATION",
        "HTTP/2 sockets should not be directly manipulated (e.g. read and written)",
    )
}

pub(super) fn socket_unbound() -> NodeError {
    error(
        "ERR_HTTP2_SOCKET_UNBOUND",
        "The socket has been disconnected from the Http2Session",
    )
}

pub(super) fn session_error(code: f64) -> NodeError {
    error(
        "ERR_HTTP2_SESSION_ERROR",
        format!("Session closed with error code {}", number_to_string(code)),
    )
}

/// The error of a stream that closed with `code`.
pub(super) fn stream_error(code: u32) -> NodeError {
    let name = match ERROR_NAMES.get(code as usize) {
        Some(name) => (*name).to_string(),
        None => code.to_string(),
    };
    error(
        "ERR_HTTP2_STREAM_ERROR",
        format!("Stream closed with error code {name}"),
    )
}

pub(super) fn payload_forbidden(status: f64) -> NodeError {
    error(
        "ERR_HTTP2_PAYLOAD_FORBIDDEN",
        format!(
            "Responses with {} status must not have a payload",
            number_to_string(status)
        ),
    )
}

pub(super) fn status_invalid(status: f64) -> NodeError {
    NodeError::new(
        ErrorKind::RangeError,
        "ERR_HTTP2_STATUS_INVALID",
        format!("Invalid status code: {}", number_to_string(status)),
    )
}

/// The error of a stream that was waiting for the session to connect when the session was destroyed
/// with `cause`, which can be `undefined`.
pub(super) fn stream_cancel<'s>(
    scope: &'s Scope<'_>,
    cause: HandleValue<'_>,
) -> Result<HandleValue<'s>, ExnThrown> {
    let mut message = String::from("The pending stream has been canceled");
    let caused = js::conversion::to_boolean(cause);
    if caused {
        if let Ok(cause) = Object::from_value(scope, cause) {
            let text = cause.get_property(scope, c"message")?;
            if let Some(text) = crate::support::rust_string(scope, text) {
                message.push_str(&format!(" (caused by: {text})"));
            }
        }
    }
    let value = error("ERR_HTTP2_STREAM_CANCEL", message).to_value(scope)?;
    if caused {
        Object::from_jsval_throwing(scope, value, ())?.set_property(scope, c"cause", cause)?;
    }
    Ok(value)
}

/// The constructor of Node.js's `NghttpError`, whose instances are the errors that the protocol
/// implementation reports: an `Error` with the message of the error `integerCode`, the `code`
/// `ERR_HTTP2_ERROR`, and `integerCode` as `errno`.
#[core_runtime::jsfunction_class(name = "NghttpError", class_syntax)]
pub mod nghttp_error_class {
    use super::*;

    #[constructor(length = 2)]
    pub fn create<'s>(
        scope: &'s Scope<'_>,
        integer_code: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        let code = integer_code.map_or(0.0, |code| crate::support::number_or(code, 0.0));
        let error = super::nghttp_error(scope, code as i32, false)?;
        Object::from_jsval_throwing(scope, error, ())
    }

    /// Make instances errors, with a `kIsNodeError` getter and a `toString` that includes the
    /// `code`.
    #[setup]
    pub fn setup(scope: &Scope<'_>, ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        let key = js::class_spec::JSProtoKey::JSProto_Error;
        let base = crate::support::class_object(scope, key)?;
        ctor.set_prototype(scope, base.handle())?;
        proto.set_prototype(scope, js::class::get_class_prototype(scope, key)?)?;
        let marker = crate::errors::is_node_error_symbol(scope)?;
        let id = scope.root_id(js::id::value_to_id(scope, marker)?);
        proto.define_value_by_id(scope, id, true, 0)?;
        let to_string = Function::new_callback(scope, c"toString", 0, super::error_text, ())?;
        proto.define_property(scope, c"toString", *to_string, 0)
    }
}

/// `NghttpError.prototype.toString()`.
fn error_text(
    scope: &Scope<'_>,
    args: js::function::CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<js::native::Value, ExnThrown> {
    let error = crate::support::this_object(scope, &args)?;
    let mut parts = Vec::with_capacity(3);
    for name in [c"name", c"code", c"message"] {
        parts.push(crate::errors::js_string(
            scope,
            error.get_property(scope, name)?,
        )?);
    }
    let text = format!("{} [{}]: {}", parts[0], parts[1], parts[2]);
    text.as_str().to_jsval_raw_throwing(scope)
}

/// The error for the error `code` of the protocol implementation, or for too many invalid frames if
/// `flooded`, as a [`nghttp_error_class`].
pub(super) fn nghttp_error<'s>(
    scope: &'s Scope<'_>,
    code: i32,
    flooded: bool,
) -> Result<HandleValue<'s>, ExnThrown> {
    let (name, message) = if flooded {
        (
            "ERR_HTTP2_TOO_MANY_INVALID_FRAMES",
            "Too many invalid HTTP/2 frames",
        )
    } else {
        ("ERR_HTTP2_ERROR", nghttp2::message(code))
    };
    let value = js::error::new_error(scope, js::error::JSExnType::JSEXN_ERR, message)?;
    let object = Object::from_jsval_throwing(scope, value, ())?;
    let prototype = nghttp_error_class::prototype_object(scope)?;
    object.set_prototype(scope, prototype.handle())?;
    object.set_property(scope, c"code", name)?;
    object.set_property(scope, c"errno", code)?;
    Ok(value)
}
