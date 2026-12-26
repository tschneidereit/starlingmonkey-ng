// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Node's `LazyTransform`, the base class of `Hash` and `Hmac`: a `Transform` whose constructor
//! only stores its options. The stream is initialized with them the first time its state is used.

use std::ffi::CStr;

use js::conversion::ToJSVal;
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::Object;

use super::state::{WritableSide, W};
use crate::support::{shared_named_function, this_object};

#[core_runtime::jsfunction_class(name = "LazyTransform", extends = "super::super::transform")]
pub mod lazy_transform {
    use super::*;

    #[constructor]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        let options = options.unwrap_or(HandleValue::undefined());
        this.set_property(scope, c"_options", options)
    }

    /// Define the `_readableState` and `_writableState` accessors, which initialize the stream and
    /// then get or set its own property of that name.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        let attrs = js::class_spec::JSPROP_ENUMERATE as u32;
        let get = shared_named_function(scope, super::get_readable_state, c"", 0)?;
        let set = shared_named_function(scope, super::set_readable_state, c"", 1)?;
        proto.define_accessor_by_name(scope, c"_readableState", Some(get), Some(set), attrs)?;
        let get = shared_named_function(scope, super::get_writable_state, c"", 0)?;
        let set = shared_named_function(scope, super::set_writable_state, c"", 1)?;
        proto.define_accessor_by_name(scope, c"_writableState", Some(get), Some(set), attrs)
    }
}

/// Initialize `stream` as a `Transform` with its `_options` if it is a `LazyTransform`. Its state
/// must not have a readable or writable part yet.
pub(super) fn init_stream(scope: &Scope<'_>, stream: Object<'_>) -> Result<(), ExnThrown> {
    if !lazy_transform::is_instance(scope, stream.to_jsval_throwing(scope)?)? {
        return Ok(());
    }
    let options = stream.get_property(scope, c"_options")?;
    super::init_transform(scope, stream, Some(options)).map_err(|error| error.throw(scope))?;
    WritableSide::of(scope, stream)?.set(W::DECODE_STRINGS, false);
    Ok(())
}

/// The own property `name` of `args`' `this` after initializing the stream, unless it is
/// initialized. `undefined` if there is no such property.
fn state_property(
    scope: &Scope<'_>,
    args: &CallbackArgs<'_>,
    name: &'static CStr,
) -> Result<Value, ExnThrown> {
    let this = this_object(scope, args)?;
    super::transform::__ensure_state(scope, this)?;
    super::state::try_state(scope, this)?;
    if !this.has_own_property(scope, name)? {
        return Ok(js::value::undefined());
    }
    Ok(this.get_property(scope, name)?.get())
}

/// Set the own property `name` of `args`' `this` to the assigned value after initializing the
/// stream, unless it is initialized. Defines a data property if there is no such property.
fn set_state_property(
    scope: &Scope<'_>,
    args: &CallbackArgs<'_>,
    name: &'static CStr,
) -> Result<Value, ExnThrown> {
    let this = this_object(scope, args)?;
    super::transform::__ensure_state(scope, this)?;
    super::state::try_state(scope, this)?;
    if this.has_own_property(scope, name)? {
        this.set_property(scope, name, args.get(0))?;
        return Ok(js::value::undefined());
    }
    let attrs = js::class_spec::JSPROP_ENUMERATE as u32;
    this.define_property(scope, name, args.get(0), attrs)?;
    Ok(js::value::undefined())
}

fn get_readable_state(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    state_property(scope, &args, c"_readableState")
}

fn set_readable_state(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    set_state_property(scope, &args, c"_readableState")
}

fn get_writable_state(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    state_property(scope, &args, c"_writableState")
}

fn set_writable_state(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    set_state_property(scope, &args, c"_writableState")
}
