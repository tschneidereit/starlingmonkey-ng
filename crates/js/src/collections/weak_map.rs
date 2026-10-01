// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! JavaScript `WeakMap` collection type.

use std::ptr::NonNull;

use crate::builtins::JSType;
use crate::gc::handle::Stack;
use crate::gc::scope::Scope;
use mozjs::jsval::UndefinedValue;
use mozjs::rust::wrappers2;
use mozjs::rust::HandleValue;

use crate::error::ExnThrown;
use crate::{Array, Object};

/// Marker type for JavaScript `WeakMap` objects.
///
/// Use the `js::WeakMap` alias for [`Stack<'s, WeakMap>`](crate::gc::handle::Stack) as the scope-rooted
/// handle type:
///
/// ```ignore
/// let wm = js::WeakMap::new(&scope)?;
/// wm.insert(&scope, key.handle(), val.handle())?;
/// ```
pub struct WeakMap;

impl JSType for WeakMap {
    type Rooted<'s> = Stack<'s, Self>;
    const JS_NAME: &'static str = "WeakMap";

    fn js_class() -> *const mozjs::jsapi::JSClass {
        crate::class::proto_key_to_class(mozjs::jsapi::JSProtoKey::JSProto_WeakMap)
    }
}

impl<'s> Stack<'s, WeakMap> {
    /// Create a new empty `WeakMap` object.
    pub fn new(scope: &'s Scope<'_>) -> Result<Self, ExnThrown> {
        let obj = unsafe { wrappers2::NewWeakMapObject(scope.cx_mut()) };
        NonNull::new(obj)
            .map(|nn| unsafe { Self::from_handle_unchecked(scope.root_object(nn)) })
            .ok_or(ExnThrown)
    }

    /// Look up a value by key.
    ///
    /// This is named `lookup` rather than `get` to avoid confusion with
    /// `Handle::get`.
    pub fn lookup<'r>(
        &self,
        scope: &'r Scope<'_>,
        key: HandleValue<'r>,
    ) -> Result<HandleValue<'r>, ExnThrown> {
        let mut rval = scope.root_value_mut(UndefinedValue());
        let ok =
            unsafe { wrappers2::GetWeakMapEntry(scope.cx(), self.handle(), key, rval.reborrow()) };
        ExnThrown::check(ok)?;
        Ok(rval.handle())
    }

    /// Insert a key-value pair.
    ///
    /// This is named `insert` rather than `set` to avoid confusion with
    /// `Handle::set`.
    pub fn insert(
        &self,
        scope: &Scope<'_>,
        key: HandleValue,
        val: HandleValue,
    ) -> Result<(), ExnThrown> {
        let ok = unsafe { wrappers2::SetWeakMapEntry(scope.cx_mut(), self.handle(), key, val) };
        ExnThrown::check(ok)
    }

    /// Check whether an object is a `WeakMap`.
    pub fn is_weak_map(_scope: &Scope<'_>, obj: Object) -> Result<bool, ExnThrown> {
        // SAFETY: IsWeakMapObject only inspects the object's class pointer.
        // It does not allocate, trigger GC, or use cx.
        let result = unsafe { mozjs::jsapi::JS::IsWeakMapObject(obj.as_raw()) };
        Ok(result)
    }

    /// Returns the keys of `obj`, which is a `WeakMap` or a wrapper of one, as an array in the
    /// current compartment. The order of the keys is unspecified. Returns `None` if `obj` isn't a
    /// `WeakMap` or a wrapper of one.
    pub fn nondeterministic_keys<'r>(
        scope: &'r Scope<'_>,
        obj: Object,
    ) -> Result<Option<Array<'r>>, ExnThrown> {
        let mut keys = scope.root_object_mut(std::ptr::null_mut());
        let ok = unsafe {
            wrappers2::JS_NondeterministicGetWeakMapKeys(
                scope.cx_mut(),
                obj.handle(),
                keys.reborrow(),
            )
        };
        ExnThrown::check(ok)?;
        let keys = keys.handle();
        // SAFETY: a non-null result is a new array.
        Ok(NonNull::new(keys.get()).map(|_| unsafe { Array::from_handle_unchecked(keys) }))
    }
}

crate::gc::handle::deref_to_object!(WeakMap);

crate::gc::handle::from_jsval_via_cast!(WeakMap, c"Value isn't a WeakMap");
