// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `events.EventEmitterAsyncResource`, ported from Node.js's `lib/events.js`.

use js::conversion::ToJSVal;
use js::error::{ExnThrown, ThrowException};
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::{Function, Object};

use crate::async_hooks::{AsyncResource, AsyncResourceImpl};
use crate::errors::Thrown;

/// The state of an `EventEmitterAsyncResource`: its resource, from the constructor on.
#[core_runtime::jsclass(hidden)]
pub(crate) struct EmitterResourceState {
    resource: Option<Heap<AsyncResourceImpl>>,
}

#[core_runtime::jsmethods]
impl EmitterResourceState {}

/// The resource of the emitter `this`.
fn resource_of<'s>(scope: &'s Scope<'_>, this: Object<'_>) -> Result<AsyncResource<'s>, ExnThrown> {
    let state = event_emitter_async_resource::state_of(scope, this)?;
    let resource = state.data().resource.get(scope);
    resource.ok_or_else(|| crate::errors::invalid_this(scope, "EventEmitterAsyncResource"))
}

#[core_runtime::jsfunction_class(
    name = "EventEmitterAsyncResource",
    extends = "crate::events::event_emitter",
    class_syntax,
    state = "EmitterResourceState",
    invalid_this = "crate::errors::invalid_this"
)]
pub mod event_emitter_async_resource {
    use super::*;

    /// <https://nodejs.org/api/events.html#class-eventseventemitterasyncresource-extends-eventemitter>:
    /// `options` are the name of the resource, or an object with it as `name`, which a subclass can
    /// omit, and with the options of the `EventEmitter` and the `AsyncResource`.
    #[constructor]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let given = options.unwrap_or(HandleValue::undefined());
        let (name, options) = if given.is_string() {
            (given, HandleValue::undefined())
        } else {
            let name = if given.is_null_or_undefined() {
                HandleValue::undefined()
            } else {
                Object::from_value_coerce(scope, given)?.get_property(scope, c"name")?
            };
            let subclassed = this.get_prototype(scope)?.is_none_or(|proto| {
                prototype_object(scope).is_ok_and(|own| own.as_raw() != proto.as_raw())
            });
            if !subclassed {
                crate::errors::validate_string(scope, name, "options.name")?;
            }
            let name = if js::conversion::to_boolean(name) {
                name
            } else {
                let constructor = this.get_property(scope, c"constructor")?;
                Object::from_value_coerce(scope, constructor)?.get_property(scope, c"name")?
            };
            (name, given)
        };
        crate::events::event_emitter::init(scope, this, Some(options))?;
        let resource =
            AsyncResource::new(scope, name, Some(options)).map_err(|thrown| thrown.throw(scope))?;
        resource
            .as_object()
            .define_property(scope, c"eventEmitter", this, 0)?;
        let state = event_emitter_async_resource::state_of(scope, this)?;
        state.data_mut().resource = Some(Heap::from(resource));
        Ok(())
    }

    /// `EventEmitter`'s `emit`, in the async context of the resource.
    #[method(length = 1)]
    pub fn emit<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        name: HandleValue<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, ExnThrown> {
        let resource = resource_of(scope, this)?;
        let emit =
            crate::events::event_emitter::prototype_object(scope)?.get_property(scope, c"emit")?;
        let mut forwarded = vec![emit, this.to_jsval_throwing(scope)?, name];
        forwarded.extend(args.iter().copied());
        let result = Function::call_by_name(
            scope,
            resource.as_object().handle(),
            c"runInAsyncScope",
            &forwarded,
        )?;
        Ok(scope.root_value(result.get()))
    }

    /// <https://nodejs.org/api/events.html#eventemitterasyncresourceemitdestroy>
    pub fn emit_destroy(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        resource_of(scope, this)?;
        Ok(())
    }

    /// Define the getters `asyncId`, `triggerAsyncId` and `asyncResource`.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        let getters: [(_, js::function::Callback); 3] = [
            (c"asyncId", |scope, args, _| {
                let this = crate::support::this_object(scope, &args)?;
                Ok(js::value::from_f64(resource_of(scope, this)?.async_id()))
            }),
            (c"triggerAsyncId", |scope, args, _| {
                let this = crate::support::this_object(scope, &args)?;
                Ok(js::value::from_f64(
                    resource_of(scope, this)?.trigger_async_id(),
                ))
            }),
            (c"asyncResource", |scope, args, _| {
                let this = crate::support::this_object(scope, &args)?;
                Ok(resource_of(scope, this)?.as_object().as_value())
            }),
        ];
        for (name, body) in getters {
            let getter = Function::new_callback(scope, c"get", 0, body, ())?;
            proto.define_accessor(scope, name, Some(*getter), None, 0)?;
        }
        Ok(())
    }
}
