// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Date object creation and queries.
//!
//! The [`Date`] marker type implements [`JSType`](crate::gc::handle::JSType),
//! enabling [`Stack<'s, Date>`](crate::gc::handle::Stack) as the scope-rooted
//! handle type. It provides methods for creating Date objects and extracting
//! their values.

use crate::builtins::JSType;
use crate::gc::handle::Stack;
use crate::gc::scope::Scope;
use mozjs::jsapi::ClippedTime;
use mozjs::rust::wrappers2;
use mozjs::rust::HandleObject;

use super::error::ExnThrown;

/// Marker type for JavaScript `Date` objects.
///
/// Use [`Stack<'s, Date>`](crate::gc::handle::Stack) as the scope-rooted
/// handle type:
///
/// ```ignore
/// let date = Stack::<Date>::new(&scope, 0.0)?;
/// let msec = date.msec_since_epoch(&scope)?;
/// ```
pub struct Date;

impl JSType for Date {
    type Rooted<'s> = Stack<'s, Self>;
    const JS_NAME: &'static str = "Date";

    fn js_class() -> *const mozjs::jsapi::JSClass {
        crate::class::proto_key_to_class(mozjs::jsapi::JSProtoKey::JSProto_Date)
    }
}

impl<'s> Stack<'s, Date> {
    /// Create a new `Date` object of `msec`, the milliseconds since the Unix epoch, which must be an
    /// integer from -8.64e15 to 8.64e15.
    pub fn new(scope: &'s Scope<'_>, msec: f64) -> Result<Self, ExnThrown> {
        debug_assert!(msec.fract() == 0.0 && msec.abs() <= 8.64e15);
        let time = ClippedTime { t: msec };
        let obj = unsafe { wrappers2::NewDateObject(scope.cx_mut(), time) };
        unsafe { Self::from_mozjs_rval(scope, obj) }
    }

    /// Create a new `Date` object from individual components.
    ///
    /// All values follow the `Date` constructor semantics (month is 0-based, etc).
    pub fn from_components(
        scope: &'s Scope<'_>,
        year: i32,
        month: i32,
        day: i32,
        hour: i32,
        minute: i32,
        second: i32,
    ) -> Result<Self, ExnThrown> {
        let obj = unsafe {
            wrappers2::NewDateObject1(scope.cx_mut(), year, month, day, hour, minute, second)
        };
        unsafe { Self::from_mozjs_rval(scope, obj) }
    }

    /// Check whether an object is a `Date`.
    pub fn is_date(scope: &Scope<'_>, obj: HandleObject) -> Result<bool, ExnThrown> {
        let mut result = false;
        // SAFETY: cx and obj are valid; ObjectIsDate writes to result.
        let ok = unsafe { wrappers2::ObjectIsDate(scope.cx_mut(), obj, &mut result) };
        ExnThrown::check(ok)?;
        Ok(result)
    }

    /// Check whether this date is valid (not NaN).
    pub fn is_valid(&self, scope: &Scope<'_>) -> Result<bool, ExnThrown> {
        let mut valid = false;
        // SAFETY: cx is valid; self is a rooted handle to a valid Date object.
        let ok = unsafe { wrappers2::DateIsValid(scope.cx_mut(), self.handle(), &mut valid) };
        ExnThrown::check(ok)?;
        Ok(valid)
    }

    /// Get the milliseconds since the Unix epoch for this `Date` object.
    ///
    /// Returns `NaN` if the date is invalid.
    pub fn msec_since_epoch(&self, scope: &Scope<'_>) -> Result<f64, ExnThrown> {
        let mut msec: f64 = 0.0;
        let ok =
            unsafe { wrappers2::DateGetMsecSinceEpoch(scope.cx_mut(), self.handle(), &mut msec) };
        ExnThrown::check(ok)?;
        Ok(msec)
    }
}

crate::gc::handle::deref_to_object!(Date);

crate::gc::handle::from_jsval_via_cast!(Date, c"Value isn't a Date");
