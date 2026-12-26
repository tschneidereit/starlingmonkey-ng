// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! JavaScript `WeakRef` type.

use crate::builtins::JSType;
use crate::error::{throw_type_error, ExnThrown};
use crate::function::EmptyArgs;
use crate::gc::handle::Stack;
use crate::gc::scope::Scope;
use crate::{Function, Object};
use mozjs::jsapi::JSProtoKey;

/// Marker type for JavaScript `WeakRef` objects.
///
/// Use the `js::WeakRef` alias for [`Stack<'s, WeakRef>`](crate::gc::handle::Stack) as the
/// scope-rooted handle type. [`target`](Stack::target) needs [`register_realm`] to have been
/// called in the current realm.
pub struct WeakRef;

impl JSType for WeakRef {
    type Rooted<'s> = Stack<'s, Self>;
    const JS_NAME: &'static str = "WeakRef";

    fn js_class() -> *const mozjs::jsapi::JSClass {
        crate::class::proto_key_to_class(JSProtoKey::JSProto_WeakRef)
    }
}

/// The marker type of the realm's `WeakRef.prototype.deref`, which [`register_realm`] registers.
struct Deref;

/// Register the current realm's `WeakRef.prototype.deref` for [`target`](Stack::target) to call.
/// Call this while setting up a global, before content code can replace the method. Later calls
/// do nothing.
pub fn register_realm(scope: &Scope<'_>) -> Result<(), ExnThrown> {
    if crate::class::realm_object::<Deref>(scope).is_some() {
        return Ok(());
    }
    let prototype = crate::class::get_class_prototype(scope, JSProtoKey::JSProto_WeakRef)?;
    let prototype = Object::from_handle(prototype).ok_or(ExnThrown)?;
    let deref = prototype.get_property(scope, c"deref")?;
    let deref = Object::from_value(scope, deref)
        .map_err(|_| throw_type_error(scope, c"WeakRef.prototype.deref is not a function"))?;
    crate::class::register_realm_object::<Deref>(scope, deref);
    Ok(())
}

impl<'s> Stack<'s, WeakRef> {
    /// Create a `WeakRef` to `target` with the realm's `WeakRef` constructor.
    pub fn new(scope: &'s Scope<'_>, target: Object<'s>) -> Result<Self, ExnThrown> {
        let constructor = crate::class::get_class_object(scope, JSProtoKey::JSProto_WeakRef)?;
        let constructor = Object::from_handle(constructor).ok_or(ExnThrown)?;
        let weak_ref = Function::construct(scope, constructor, &[target])?;
        // SAFETY: the `WeakRef` constructor returns a `WeakRef`.
        Ok(unsafe { Self::from_handle_unchecked(weak_ref.handle()) })
    }

    /// The target of this `WeakRef`, as `deref()` returns it, or `None` once it was collected.
    /// Throws a `TypeError` if [`register_realm`] wasn't called in the current realm.
    pub fn target(&self, scope: &'s Scope<'_>) -> Result<Option<Object<'s>>, ExnThrown> {
        let Some(deref) = crate::class::realm_object::<Deref>(scope) else {
            return Err(throw_type_error(
                scope,
                c"WeakRef.prototype.deref is not registered",
            ));
        };
        let target = Function::call(scope, **self, deref, EmptyArgs)?;
        Ok(Object::from_value(scope, target).ok())
    }
}

crate::gc::handle::deref_to_object!(WeakRef);
