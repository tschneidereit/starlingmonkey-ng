// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! JavaScript `WeakSet` collection type.

use std::ptr::NonNull;

use crate::builtins::JSType;
use crate::error::ExnThrown;
use crate::gc::handle::Stack;
use crate::gc::scope::Scope;
use crate::{Array, Object};
use mozjs::rust::wrappers2;

/// Marker type for JavaScript `WeakSet` objects.
///
/// Use the `js::WeakSet` alias for [`Stack<'s, WeakSet>`](crate::gc::handle::Stack) as the
/// scope-rooted handle type.
pub struct WeakSet;

impl JSType for WeakSet {
    type Rooted<'s> = Stack<'s, Self>;
    const JS_NAME: &'static str = "WeakSet";

    fn js_class() -> *const mozjs::jsapi::JSClass {
        crate::class::proto_key_to_class(mozjs::jsapi::JSProtoKey::JSProto_WeakSet)
    }
}

impl<'s> Stack<'s, WeakSet> {
    /// Returns the keys of `obj`, which is a `WeakSet` or a wrapper of one, as an array in the
    /// current compartment. The order of the keys is unspecified. Returns `None` if `obj` isn't a
    /// `WeakSet` or a wrapper of one.
    pub fn nondeterministic_keys<'r>(
        scope: &'r Scope<'_>,
        obj: Object,
    ) -> Result<Option<Array<'r>>, ExnThrown> {
        let mut keys = scope.root_object_mut(std::ptr::null_mut());
        let ok = unsafe {
            wrappers2::JS_NondeterministicGetWeakSetKeys(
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

crate::gc::handle::deref_to_object!(WeakSet);

crate::gc::handle::from_jsval_via_cast!(WeakSet, c"Value isn't a WeakSet");
