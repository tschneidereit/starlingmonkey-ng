// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The members of `ReadableStream.prototype` and `WritableStream.prototype` under registered
//! symbols, which versions of Node.js's stream functions published as packages use to handle web
//! streams.

use js::class::get_prototype_object_for;
use js::conversion::ToJSVal;
use js::error::ExnThrown;
use js::function::CallbackArgs;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::symbol::CachedSymbol;
use js::{Function, Object};
use web_streams::readable::readable_stream::ReadableStreamImpl;
use web_streams::writable::writable_stream::WritableStreamImpl;

use super::eos::web_closed_promise;
use super::util::{
    is_readable, is_writable, STREAM_DISTURBED, STREAM_ERRORED, STREAM_READABLE, STREAM_WRITABLE,
};
use super::{error_web_stream, module};

/// The key of the object whose `promise` settles once a web stream closes or errors.
static IS_CLOSED_PROMISE: CachedSymbol =
    CachedSymbol::registered(c"nodejs.webstream.isClosedPromise");

/// The key of the method that errors a web stream.
static CONTROLLER_ERROR_FUNCTION: CachedSymbol =
    CachedSymbol::registered(c"nodejs.webstream.controllerErrorFunction");

fn disturbed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = scope.root_value(args.this());
    Ok(js::value::from_bool(module::is_disturbed(scope, this)?))
}

fn errored(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = scope.root_value(args.this());
    Ok(js::value::from_bool(module::is_errored(scope, this)?))
}

fn readable(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = scope.root_value(args.this());
    is_readable(scope, this)?.to_jsval_raw_throwing(scope)
}

fn writable(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = scope.root_value(args.this());
    is_writable(scope, this)?.to_jsval_raw_throwing(scope)
}

/// Returns an object with the closed promise of the web stream `this` as its `promise`, or
/// `undefined` if `this` isn't a web stream.
fn is_closed_promise(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let Ok(this) = Object::from_raw_value(scope, args.this()) else {
        return Ok(js::value::undefined());
    };
    let Some(promise) = web_closed_promise(scope, this)? else {
        return Ok(js::value::undefined());
    };
    let deferred = Object::new_plain(scope)?;
    deferred.set_property(scope, c"promise", promise)?;
    Ok(deferred.as_value())
}

/// Error the web stream `this` with the first argument.
fn controller_error_function(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Ok(this) = Object::from_raw_value(scope, args.this()) {
        error_web_stream(scope, this, args.get(0))?;
    }
    Ok(js::value::undefined())
}

/// Define the members for `scope`'s global.
pub(crate) fn install(scope: &Scope<'_>) -> Result<(), ExnThrown> {
    type Getter = (&'static CachedSymbol, js::function::Callback);
    let readable_getters: &[Getter] = &[
        (&STREAM_DISTURBED, disturbed),
        (&STREAM_ERRORED, errored),
        (&STREAM_READABLE, readable),
        (&IS_CLOSED_PROMISE, is_closed_promise),
    ];
    let writable_getters: &[Getter] = &[
        (&STREAM_ERRORED, errored),
        (&STREAM_WRITABLE, writable),
        (&IS_CLOSED_PROMISE, is_closed_promise),
    ];
    let prototypes = [
        (
            get_prototype_object_for::<ReadableStreamImpl>(scope),
            readable_getters,
        ),
        (
            get_prototype_object_for::<WritableStreamImpl>(scope),
            writable_getters,
        ),
    ];
    for (prototype, getters) in prototypes {
        let Some(prototype) = prototype else {
            continue;
        };
        for &(symbol, body) in getters {
            let getter = Function::new_callback(scope, c"get", 0, body, ())?;
            prototype.define_accessor_by_id(scope, symbol.id(scope)?, Some(*getter), None, 0)?;
        }
        let name = c"[nodejs.webstream.controllerErrorFunction]";
        let method = Function::new_callback(scope, name, 1, controller_error_function, ())?;
        let key = CONTROLLER_ERROR_FUNCTION.id(scope)?;
        prototype.define_value_by_id(scope, key, *method, 0)?;
    }
    Ok(())
}
