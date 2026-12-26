// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `node:v8`. See <https://nodejs.org/api/v8.html>.
//!
//! The heap statistics are those of SpiderMonkey's heap. The figures it has no counterpart for are
//! 0. Functions that configure V8 check their arguments and have no other effect.

use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::scope::Scope;
use js::native::Value;
use js::object::{PropertyTemplate, TemplateKey};
use js::prelude::HandleValue;
use js::{Function, Object};

use crate::errors::{validate_integer, validate_string, ErrorKind, NodeError, Thrown};
use crate::memory::HeapFigures;

/// The names of V8's heap spaces, in Node.js's order. `new_space` reports the nursery, `old_space`
/// reports the tenured heap, and the others report 0.
const HEAP_SPACES: [&str; 13] = [
    "read_only_space",
    "new_space",
    "old_space",
    "code_space",
    "shared_space",
    "trusted_space",
    "shared_trusted_space",
    "new_large_object_space",
    "large_object_space",
    "code_large_object_space",
    "shared_large_object_space",
    "shared_trusted_large_object_space",
    "trusted_large_object_space",
];

/// The keys of the objects in `v8.getHeapSpaceStatistics()`'s result.
static SPACE_PROPERTIES: PropertyTemplate = PropertyTemplate::new(&[
    TemplateKey::Name(c"space_name"),
    TemplateKey::Name(c"space_size"),
    TemplateKey::Name(c"space_used_size"),
    TemplateKey::Name(c"space_available_size"),
    TemplateKey::Name(c"physical_space_size"),
]);

/// Intern the keys of the property templates.
pub(crate) fn register_templates(scope: &Scope<'_>) -> Result<(), ExnThrown> {
    SPACE_PROPERTIES.register(scope)
}

/// `v8.startupSnapshot.isBuildingSnapshot()`: 0, as Node.js returns outside of a snapshot build.
fn is_building_snapshot(
    _scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    Ok(js::value::from_i32(0))
}

/// The functions of `v8.startupSnapshot` that Node.js only allows while it builds a snapshot: throw
/// `ERR_NOT_BUILDING_SNAPSHOT`.
fn not_building_snapshot(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    Err(NodeError::new(
        ErrorKind::Error,
        "ERR_NOT_BUILDING_SNAPSHOT",
        "Operation cannot be invoked when not building startup snapshot",
    )
    .throw(scope))
}

/// <https://nodejs.org/api/v8.html#startup-snapshot-api>
fn startup_snapshot<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
    let snapshot = Object::new_plain(scope)?;
    for (name, nargs) in [
        (c"addDeserializeCallback", 2),
        (c"addSerializeCallback", 2),
        (c"setDeserializeMainFunction", 2),
    ] {
        let function = Function::new_callback(scope, name, nargs, not_building_snapshot, ())?;
        snapshot.set_property(scope, name, *function)?;
    }
    let name = c"isBuildingSnapshot";
    let function = Function::new_callback(scope, name, 0, is_building_snapshot, ())?;
    snapshot.set_property(scope, name, *function)?;
    Ok(snapshot)
}

/// Register `node:v8` as builtin module `name`.
pub(crate) fn register_module(scope: &Scope<'_>, name: &'static str) -> bool {
    use js::conversion::ToJSVal;
    let Ok(snapshot) =
        startup_snapshot(scope).and_then(|snapshot| snapshot.to_jsval_throwing(scope))
    else {
        return false;
    };
    crate::stub::register_implemented_with::<module::js_module>(
        scope,
        name,
        &[("startupSnapshot", snapshot)],
    )
}

#[core_runtime::jsmodule(node_args, name = "node:v8", default_namespace)]
pub mod module {
    use super::*;
    use js::conversion::ToJSVal;

    /// <https://nodejs.org/api/v8.html#v8getheapstatistics>
    pub fn get_heap_statistics<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
        let heap = HeapFigures::current(scope);
        let statistics = Object::new_plain(scope)?;
        for (name, value) in [
            (c"total_heap_size", heap.total()),
            (c"total_heap_size_executable", 0.0),
            (c"total_physical_size", heap.total()),
            (c"total_available_size", heap.available()),
            (c"used_heap_size", heap.used()),
            (c"heap_size_limit", heap.limit),
            (c"malloced_memory", 0.0),
            (c"peak_malloced_memory", 0.0),
            (c"does_zap_garbage", 0.0),
            (c"number_of_native_contexts", 1.0),
            (c"number_of_detached_contexts", 0.0),
            (c"total_global_handles_size", 0.0),
            (c"used_global_handles_size", 0.0),
            (c"external_memory", 0.0),
        ] {
            statistics.set_property(scope, name, value)?;
        }
        Ok(statistics)
    }

    /// <https://nodejs.org/api/v8.html#v8getheapspacestatistics>
    pub fn get_heap_space_statistics<'s>(scope: &'s Scope<'_>) -> Result<js::Array<'s>, ExnThrown> {
        let heap = HeapFigures::current(scope);
        let spaces = HEAP_SPACES
            .iter()
            .map(|&name| {
                let (size, used, available) = match name {
                    "new_space" => (heap.nursery, heap.nursery, 0.0),
                    "old_space" => (heap.tenured, heap.tenured_used, heap.available()),
                    _ => (0.0, 0.0, 0.0),
                };
                let number = |value| scope.root_value(js::value::from_f64(value));
                let values = [
                    name.to_jsval_throwing(scope)?,
                    number(size),
                    number(used),
                    number(available),
                    number(size),
                ];
                Object::new_plain_with_template(scope, &SPACE_PROPERTIES, &values)
            })
            .collect::<Result<Vec<_>, _>>()?;
        js::Array::with_contents(scope, &spaces)
    }

    /// <https://nodejs.org/api/v8.html#v8getheapcodestatistics>: all figures are 0.
    pub fn get_heap_code_statistics<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
        let statistics = Object::new_plain(scope)?;
        for name in [
            c"code_and_metadata_size",
            c"bytecode_and_metadata_size",
            c"external_script_source_size",
            c"cpu_profiler_metadata_size",
        ] {
            statistics.set_property(scope, name, 0)?;
        }
        Ok(statistics)
    }

    /// <https://nodejs.org/api/v8.html#v8cacheddataversiontag>: a number that depends on the
    /// runtime's version.
    pub fn cached_data_version_tag() -> u32 {
        crc32fast::hash(env!("CARGO_PKG_VERSION").as_bytes())
    }

    /// <https://nodejs.org/api/v8.html#v8setflagsfromstringflags>: V8's flags have no effect.
    pub fn set_flags_from_string(scope: &Scope<'_>, flags: HandleValue<'_>) -> Result<(), Thrown> {
        validate_string(scope, flags, "flags")?;
        Ok(())
    }

    /// <https://nodejs.org/api/v8.html#v8isstringonebyterepresentationcontent>: whether every
    /// character of `content` is a Latin-1 character.
    pub fn is_string_one_byte_representation(
        scope: &Scope<'_>,
        content: HandleValue<'_>,
    ) -> Result<bool, Thrown> {
        let content = validate_string(scope, content, "content")?;
        Ok(content.chars().all(|c| u32::from(c) <= 0xff))
    }

    /// <https://nodejs.org/api/v8.html#v8setheapsnapshotnearheaplimitlimit>: no heap snapshots
    /// are written.
    pub fn set_heap_snapshot_near_heap_limit(
        scope: &Scope<'_>,
        limit: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        validate_integer(scope, limit, "limit", 1.0, f64::from(u32::MAX))?;
        Ok(())
    }

    /// <https://nodejs.org/api/v8.html#v8takecoverage>: coverage isn't recorded, so this does
    /// nothing.
    pub fn take_coverage() {}

    /// <https://nodejs.org/api/v8.html#v8stopcoverage>: coverage isn't recorded, so this does
    /// nothing.
    pub fn stop_coverage() {}
}
