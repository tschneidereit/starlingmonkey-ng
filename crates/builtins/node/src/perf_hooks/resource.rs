// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `PerformanceResourceTiming` and `performance.markResourceTiming`, which HTTP clients such as
//! undici call. See <https://nodejs.org/api/perf_hooks.html#class-performanceresourcetiming>.
//!
//! The entries go to the observers of `resource` entries. They aren't added to the performance
//! entry buffer, so `performance.getEntries()` doesn't return them.

use std::ffi::CStr;

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::Heap;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};
use web_globals::performance::entry::{PerformanceEntry, PerformanceEntryImpl};

use crate::errors::{ErrorKind, NodeError};
use crate::support::is_str;

/// The entry of a fetched resource, with the arguments of `markResourceTiming` its accessors read.
#[core_runtime::jsclass(
    name = "PerformanceResourceTiming",
    hidden,
    extends = PerformanceEntry,
    invalid_this = "crate::errors::invalid_this"
)]
pub struct PerformanceResourceTiming {
    parent: PerformanceEntryImpl,
    /// The Fetch specification's timing info.
    timing: Heap<js::object::Object>,
    requested_url: Heap<Value>,
    initiator_type: Heap<Value>,
    delivery_type: Heap<Value>,
    response_status: Heap<Value>,
    #[no_trace]
    cached: bool,
}

#[core_runtime::jsmethods(node_args)]
impl PerformanceResourceTiming {
    /// Always throws `ERR_ILLEGAL_CONSTRUCTOR`, as only `performance.markResourceTiming` creates
    /// entries.
    #[constructor]
    pub fn create() -> Result<Self, NodeError> {
        Err(NodeError::illegal_constructor())
    }

    /// The entry's `name` and `entryType`, and its other accessors' values.
    #[allow(clippy::wrong_self_convention)]
    #[method(name = "toJSON")]
    pub fn to_json<'r>(&self, scope: &'r Scope<'_>) -> Result<Object<'r>, ExnThrown> {
        let json = Object::new_plain(scope)?;
        for name in JSON_KEYS {
            json.set_property(scope, name, self.as_object().get_property(scope, name)?)?;
        }
        Ok(json)
    }
}

/// The keys of the object `toJSON()` returns, in Node.js's order.
const JSON_KEYS: [&CStr; 23] = [
    c"name",
    c"entryType",
    c"startTime",
    c"duration",
    c"initiatorType",
    c"nextHopProtocol",
    c"workerStart",
    c"redirectStart",
    c"redirectEnd",
    c"fetchStart",
    c"domainLookupStart",
    c"domainLookupEnd",
    c"connectStart",
    c"connectEnd",
    c"secureConnectionStart",
    c"requestStart",
    c"responseStart",
    c"responseEnd",
    c"transferSize",
    c"encodedBodySize",
    c"decodedBodySize",
    c"deliveryType",
    c"responseStatus",
];

/// Where an accessor's value comes from.
#[derive(Clone, Copy)]
enum Source {
    /// The property of this name of the timing info.
    Timing(&'static CStr),
    /// The property of this name of the timing info's `finalConnectionTimingInfo`, or `undefined`
    /// without one.
    Connection(&'static CStr),
    RequestedUrl,
    InitiatorType,
    DeliveryType,
    ResponseStatus,
    /// `endTime - startTime` of the timing info.
    Duration,
    /// 0 for a cached resource, and otherwise the timing info's `encodedBodySize` plus 300.
    TransferSize,
}

/// The accessors: the name, the source of the value, and whether the accessor is enumerable.
const ACCESSORS: &[(&CStr, Source, bool)] = &[
    (c"name", Source::RequestedUrl, false),
    (c"startTime", Source::Timing(c"startTime"), false),
    (c"duration", Source::Duration, false),
    (c"initiatorType", Source::InitiatorType, true),
    (
        c"workerStart",
        Source::Timing(c"finalServiceWorkerStartTime"),
        true,
    ),
    (c"redirectStart", Source::Timing(c"redirectStartTime"), true),
    (c"redirectEnd", Source::Timing(c"redirectEndTime"), true),
    (
        c"fetchStart",
        Source::Timing(c"postRedirectStartTime"),
        true,
    ),
    (
        c"domainLookupStart",
        Source::Connection(c"domainLookupStartTime"),
        true,
    ),
    (
        c"domainLookupEnd",
        Source::Connection(c"domainLookupEndTime"),
        true,
    ),
    (
        c"connectStart",
        Source::Connection(c"connectionStartTime"),
        true,
    ),
    (
        c"connectEnd",
        Source::Connection(c"connectionEndTime"),
        true,
    ),
    (
        c"secureConnectionStart",
        Source::Connection(c"secureConnectionStartTime"),
        true,
    ),
    (
        c"nextHopProtocol",
        Source::Connection(c"ALPNNegotiatedProtocol"),
        true,
    ),
    (
        c"requestStart",
        Source::Timing(c"finalNetworkRequestStartTime"),
        true,
    ),
    (
        c"responseStart",
        Source::Timing(c"finalNetworkResponseStartTime"),
        true,
    ),
    (c"responseEnd", Source::Timing(c"endTime"), true),
    (c"encodedBodySize", Source::Timing(c"encodedBodySize"), true),
    (c"decodedBodySize", Source::Timing(c"decodedBodySize"), true),
    (c"transferSize", Source::TransferSize, true),
    (c"deliveryType", Source::DeliveryType, true),
    (c"responseStatus", Source::ResponseStatus, true),
];

/// `timing[name]` as a number.
fn timing_number(
    scope: &Scope<'_>,
    timing: Object<'_>,
    name: &'static CStr,
) -> Result<f64, ExnThrown> {
    f64::from_jsval_throwing(scope, timing.get_property(scope, name)?, ())
}

/// `timing.endTime - timing.startTime`.
fn timing_duration(scope: &Scope<'_>, timing: Object<'_>) -> Result<f64, ExnThrown> {
    Ok(timing_number(scope, timing, c"endTime")? - timing_number(scope, timing, c"startTime")?)
}

/// The getter of an accessor, whose payload is its index in [`ACCESSORS`].
fn get_value(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let entry = Object::from_raw_value(scope, args.this())
        .ok()
        .and_then(|this| this.cast::<PerformanceResourceTiming>().ok())
        .ok_or_else(|| crate::errors::invalid_this(scope, "PerformanceResourceTiming"))?;
    let timing = entry.data().timing.get(scope);
    let (_, source, _) = ACCESSORS[payload.to_int32() as usize];
    let value = match source {
        Source::Timing(name) => timing.get_property(scope, name)?,
        Source::Connection(name) => {
            let connection = timing.get_property(scope, c"finalConnectionTimingInfo")?;
            if connection.is_null_or_undefined() {
                return Ok(js::value::undefined());
            }
            Object::from_value_coerce(scope, connection)?.get_property(scope, name)?
        }
        Source::RequestedUrl => entry.data().requested_url.get(scope),
        Source::InitiatorType => entry.data().initiator_type.get(scope),
        Source::DeliveryType => entry.data().delivery_type.get(scope),
        Source::ResponseStatus => entry.data().response_status.get(scope),
        Source::Duration => return Ok(js::value::from_f64(timing_duration(scope, timing)?)),
        Source::TransferSize => {
            if entry.data().cached {
                return Ok(js::value::from_i32(0));
            }
            let size = timing_number(scope, timing, c"encodedBodySize")?;
            return Ok(js::value::from_f64(size + 300.0));
        }
    };
    Ok(value.get())
}

/// `performance.markResourceTiming(timingInfo, requestedUrl, initiatorType, global, cacheMode,
/// bodyInfo, responseStatus, deliveryType)`: queue and return an entry. `global` and `bodyInfo` are
/// ignored, as in Node.js.
fn mark_resource_timing(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let cache_mode = args.get(4);
    let cached = is_str(scope, cache_mode, c"local")?;
    if !cached && !is_str(scope, cache_mode, c"")? {
        return Err(NodeError::new(
            ErrorKind::Error,
            "ERR_INTERNAL_ASSERTION",
            "cache must be an empty string or 'local'",
        )
        .throw(scope));
    }
    let timing = Object::from_jsval_throwing(scope, args.get(0), ())?;
    let name = crate::errors::js_string(scope, args.get(1))?;
    let start = timing_number(scope, timing, c"startTime")?;
    let duration = timing_duration(scope, timing)?;
    let delivery_type = match args.get(7) {
        value if value.is_undefined() => "".to_jsval_throwing(scope)?,
        value => value,
    };
    let entry = js::class::create_instance_with::<PerformanceResourceTimingImpl>(scope, |_| {
        PerformanceResourceTimingImpl {
            parent: PerformanceEntryImpl::with_timing(name, "resource", start, duration),
            timing: Heap::from(timing),
            requested_url: Heap::from(args.get(1).get()),
            initiator_type: Heap::from(args.get(2).get()),
            delivery_type: Heap::from(delivery_type.get()),
            response_status: Heap::from(args.get(6).get()),
            cached,
        }
    })?;
    web_globals::performance::queue_entry(scope, *entry)?;
    entry.to_jsval_raw_throwing(scope)
}

/// `performance.clearResourceTimings()`: does nothing, as no `resource` entries are buffered.
fn clear_resource_timings(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    super::this_performance(scope, &args)?;
    Ok(js::value::undefined())
}

/// `performance.setResourceTimingBufferSize(maxSize)`: has no effect, as no `resource` entries are
/// buffered.
fn set_resource_timing_buffer_size(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    super::this_performance(scope, &args)?;
    if args.is_empty() {
        return Err(NodeError::new(
            ErrorKind::TypeError,
            "ERR_MISSING_ARGS",
            "The \"maxSize\" argument must be specified",
        )
        .throw(scope));
    }
    Ok(js::value::undefined())
}

/// Define the global `PerformanceResourceTiming` and the accessors of its prototype, and the
/// functions of `performance`, the `Performance` prototype.
pub(super) fn install(scope: &Scope<'_>, performance: Object<'_>) -> Result<(), ExnThrown> {
    let proto = js::class::get_prototype_object_for::<PerformanceResourceTimingImpl>(scope)
        .ok_or(ExnThrown)?;
    let enumerable = js::class_spec::JSPROP_ENUMERATE as u32;
    for (index, &(name, _, visible)) in ACCESSORS.iter().enumerate() {
        let getter = Function::new_callback(scope, name, 0, get_value, index as i32)?;
        let attrs = if visible { enumerable } else { 0 };
        proto.define_accessor(scope, name, Some(*getter), None, attrs)?;
    }
    let class = js::class::class_constructor::<PerformanceResourceTimingImpl>(scope)?;
    let global = scope.global();
    global.define_property(scope, c"PerformanceResourceTiming", class, 0)?;
    let tag = js::symbol::get_well_known_key(scope, js::native::SymbolCode::toStringTag);
    let read_only = js::class_spec::JSPROP_READONLY as u32;
    proto.define_value_by_id(
        scope,
        scope.root_id(tag),
        "PerformanceResourceTiming",
        read_only,
    )?;
    let to_json = proto.get_property(scope, c"toJSON")?;
    proto.define_property(scope, c"toJSON", to_json, enumerable)?;
    let mark: (&CStr, u32, js::function::Callback, u32) =
        (c"markResourceTiming", 7, mark_resource_timing, 0);
    for (name, nargs, body, attrs) in [
        mark,
        (
            c"clearResourceTimings",
            0,
            clear_resource_timings,
            enumerable,
        ),
        (
            c"setResourceTimingBufferSize",
            1,
            set_resource_timing_buffer_size,
            enumerable,
        ),
    ] {
        let function = Function::new_callback(scope, name, nargs, body, ())?;
        performance.define_property(scope, name, *function, attrs)?;
    }
    Ok(())
}
