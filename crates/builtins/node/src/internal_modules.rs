// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Node.js's legacy internal modules that packages still import: `_stream_duplex`,
//! `_stream_passthrough`, `_stream_readable`, `_stream_transform` and `_stream_writable`, which are
//! the `stream` classes, and `_http_agent`, `_http_client`, `_http_common`, `_http_incoming`,
//! `_http_outgoing` and `_http_server`, which hold `http` classes and helpers. Their other exports
//! are stubs, as are the other internal modules' exports.

use crate::support::Props;
use js::conversion::{FromJSVal, ToJSVal};
use js::error::ExnThrown;
use js::function::CallbackArgs;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

/// The internal modules with implemented exports, and the module and export each one's value
/// comes from, or `None` for the modules whose value is an object of `http` members.
const ALIASES: &[(&str, Option<(&str, &std::ffi::CStr)>)] = &[
    ("node:_http_agent", None),
    ("node:_http_client", None),
    ("node:_http_common", None),
    ("node:_http_incoming", None),
    ("node:_http_outgoing", None),
    ("node:_http_server", None),
    ("node:_stream_duplex", Some(("node:stream", c"Duplex"))),
    (
        "node:_stream_passthrough",
        Some(("node:stream", c"PassThrough")),
    ),
    ("node:_stream_readable", Some(("node:stream", c"Readable"))),
    (
        "node:_stream_transform",
        Some(("node:stream", c"Transform")),
    ),
    ("node:_stream_writable", Some(("node:stream", c"Writable"))),
];

/// The `http` members each `_http_*` module holds, under their names in `http`.
const HTTP_MEMBERS: &[(&str, &[&std::ffi::CStr])] = &[
    ("node:_http_agent", &[c"Agent", c"globalAgent"]),
    ("node:_http_client", &[c"ClientRequest"]),
    ("node:_http_incoming", &[c"IncomingMessage"]),
    (
        "node:_http_outgoing",
        &[
            c"OutgoingMessage",
            c"validateHeaderName",
            c"validateHeaderValue",
        ],
    ),
    (
        "node:_http_server",
        &[c"STATUS_CODES", c"Server", c"ServerResponse"],
    ),
];

/// Whether `name` is an internal module with implemented exports.
pub(crate) fn is_implemented(name: &str) -> bool {
    ALIASES.iter().any(|(alias, _)| *alias == name)
}

/// The `default` export of builtin module `name`.
pub(crate) fn module_default<'s>(
    scope: &'s Scope<'_>,
    name: &str,
) -> Result<Object<'s>, ExnThrown> {
    let namespace = core_runtime::module::builtin_namespace(scope, name)?.ok_or_else(|| {
        js::error::TypeError(format!("{name} is not a builtin module")).throw(scope)
    })?;
    namespace
        .obj(scope, c"default")?
        .ok_or_else(|| js::error::TypeError(format!("{name} has no default export")).throw(scope))
}

/// `_http_common._checkIsHttpToken(value)`: whether `value`, converted to a string, is a non-empty
/// HTTP token.
fn check_is_http_token(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _: HandleValue,
) -> Result<Value, ExnThrown> {
    let value = String::from_jsval_throwing(scope, args.get(0), ())?;
    Ok(js::value::from_bool(web_fetch::algorithms::is_header_name(
        &value,
    )))
}

/// `_http_common._checkInvalidHeaderChar(value, lenient)`: whether `value` has a character a
/// header value can't, checked leniently if `lenient` is truthy.
fn check_invalid_header_char(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _: HandleValue,
) -> Result<Value, ExnThrown> {
    let value = String::from_jsval_throwing(scope, args.get(0), ())?;
    let lenient = js::conversion::to_boolean(args.get(1));
    Ok(js::value::from_bool(
        crate::http::has_invalid_header_char_with(&value, lenient),
    ))
}

/// The value of internal module `name`: a `stream` class, or an object of `http` members.
fn module_value<'s>(scope: &'s Scope<'_>, name: &str) -> Result<Object<'s>, ExnThrown> {
    if let Some((_, Some((module, export)))) = ALIASES.iter().find(|(alias, _)| *alias == name) {
        return module_default(scope, module)?
            .obj(scope, export)?
            .ok_or_else(|| js::error::TypeError(format!("{name} is missing")).throw(scope));
    }
    let http = module_default(scope, "node:http")?;
    let value = Object::new_plain(scope)?;
    let members = HTTP_MEMBERS
        .iter()
        .find(|(module, _)| *module == name)
        .map_or(&[][..], |(_, members)| members);
    for name in members {
        value.set_property(scope, name, http.val(scope, name)?)?;
    }
    if name == "node:_http_common" {
        let methods = crate::support::as_array(scope, http.val(scope, c"METHODS")?)
            .ok_or_else(|| js::error::TypeError("http.METHODS is missing".into()).throw(scope))?;
        let methods = js::Array::with_contents(scope, &methods.to_vec(scope)?)?;
        value.set_property(scope, c"methods", methods)?;
        value.set_property(scope, c"CRLF", "\r\n")?;
        let ignore_case = js::regexp::flags_from_str("i");
        let chunk = js::RegExp::new(scope, c"(?:^|\\W)chunked(?:$|\\W)", ignore_case)?;
        value.set_property(scope, c"chunkExpression", chunk)?;
        let expect = js::RegExp::new(scope, c"(?:^|\\W)100-continue(?:$|\\W)", ignore_case)?;
        value.set_property(scope, c"continueExpression", expect)?;
        let token = Function::new_callback(scope, c"checkIsHttpToken", 1, check_is_http_token, ())?;
        value.set_property(scope, c"_checkIsHttpToken", *token)?;
        let invalid = Function::new_callback(
            scope,
            c"checkInvalidHeaderChar",
            1,
            check_invalid_header_char,
            (),
        )?;
        value.set_property(scope, c"_checkInvalidHeaderChar", *invalid)?;
    }
    if name == "node:_http_outgoing" {
        let high_water_mark = crate::http::K_HIGH_WATER_MARK.value(scope)?;
        value.set_property(scope, c"kHighWaterMark", high_water_mark)?;
    }
    Ok(value)
}

/// Register internal module `name`, whose value is the `default` export. Its named exports are the
/// value's properties of the names Node.js exports, and stubs for the names the value lacks.
pub(crate) fn register(scope: &Scope<'_>, name: &'static str) -> bool {
    let register = || -> Result<(), ExnThrown> {
        let value = module_value(scope, name)?;
        let mut exports = Vec::new();
        for &(export, kind) in crate::stub::exports_of(name).unwrap_or_default() {
            let id = crate::support::property_key(scope, export)?;
            let member = value.get_property_by_id(scope, id)?;
            let member = if member.is_undefined() {
                crate::stub::stub_value(scope, name, export, kind)?
            } else {
                member
            };
            exports.push((export, member));
        }
        exports.push(("default", value.to_jsval_throwing(scope)?));
        core_runtime::module::register_synthetic_module(scope, name, &exports)
    };
    register().is_ok()
}
