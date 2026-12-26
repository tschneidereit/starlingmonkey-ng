// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `process.report`. See <https://nodejs.org/api/report.html>.
//!
//! `getReport` returns the header of the report, the JavaScript stack and the heap's figures. The
//! sections about the native process are empty, and so are the environment variables. Packages read
//! `header.glibcVersionRuntime` to choose a native addon. It is missing, as on systems without glibc.
//! No report is ever written to a file.

use std::time::{SystemTime, UNIX_EPOCH};

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Array, Function, Object};

use crate::errors::{validate_plain_object, ErrorKind, NodeError};
use crate::os::module as os;

/// Define `process.report`.
pub(crate) fn install(scope: &Scope<'_>, process: Object<'_>) -> Result<(), ExnThrown> {
    let report = Object::new_plain(scope)?;
    let write = {
        let kind = crate::stub::ExportKind::Function(2);
        crate::stub::stub_value(scope, "process.report", "writeReport", kind)?
    };
    report.set_property(scope, c"writeReport", write)?;
    let get = Function::new_callback(scope, c"getReport", 1, get_report, ())?;
    report.set_property(scope, c"getReport", *get)?;
    report.set_property(scope, c"directory", "")?;
    report.set_property(scope, c"filename", "")?;
    report.set_property(scope, c"compact", false)?;
    report.set_property(scope, c"excludeNetwork", false)?;
    report.set_property(scope, c"signal", "SIGUSR2")?;
    report.set_property(scope, c"reportOnFatalError", false)?;
    report.set_property(scope, c"reportOnSignal", false)?;
    report.set_property(scope, c"reportOnUncaughtException", false)?;
    report.set_property(scope, c"excludeEnv", false)?;
    process.set_property(scope, c"report", report)
}

/// <https://nodejs.org/api/process.html#processreportgetreporterr>
fn get_report(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let report = Object::new_plain(scope)?;
    report.set_property(scope, c"header", header(scope)?)?;
    report.set_property(scope, c"javascriptStack", stack(scope, args.get(0))?)?;
    report.set_property(scope, c"javascriptHeap", heap(scope)?)?;
    report.set_property(scope, c"nativeStack", Array::new(scope, 0)?)?;
    let usage = Object::new_plain(scope)?;
    usage.set_property(scope, c"rss", crate::memory::resident_set_size())?;
    report.set_property(scope, c"resourceUsage", usage)?;
    report.set_property(scope, c"libuv", Array::new(scope, 0)?)?;
    report.set_property(scope, c"workers", Array::new(scope, 0)?)?;
    report.set_property(scope, c"environmentVariables", Object::new_plain(scope)?)?;
    report.set_property(scope, c"userLimits", Object::new_plain(scope)?)?;
    report.set_property(scope, c"sharedObjects", Array::new(scope, 0)?)?;
    Ok(report.as_value())
}

/// The `header` section, with the values of `process` and `node:os`.
fn header<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
    let process = crate::process::global_process(scope)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let now = now.unwrap_or_default().as_millis() as f64;
    let header = Object::new_plain(scope)?;
    header.set_property(scope, c"reportVersion", 5)?;
    header.set_property(scope, c"event", "JavaScript API")?;
    header.set_property(scope, c"trigger", "GetReport")?;
    header.set_property(scope, c"filename", HandleValue::null())?;
    header.set_property(
        scope,
        c"dumpEventTime",
        crate::inspect::iso_string(now).as_str(),
    )?;
    header.set_property(scope, c"dumpEventTimeStamp", format!("{now}").as_str())?;
    header.set_property(scope, c"processId", process.get_property(scope, c"pid")?)?;
    header.set_property(scope, c"threadId", 0)?;
    let cwd = std::env::current_dir().unwrap_or_default();
    header.set_property(scope, c"cwd", cwd.to_string_lossy().as_ref())?;
    header.set_property(scope, c"commandLine", process.get_property(scope, c"argv")?)?;
    header.set_property(
        scope,
        c"nodejsVersion",
        process.get_property(scope, c"version")?,
    )?;
    header.set_property(scope, c"wordSize", usize::BITS)?;
    header.set_property(scope, c"arch", process.get_property(scope, c"arch")?)?;
    header.set_property(
        scope,
        c"platform",
        process.get_property(scope, c"platform")?,
    )?;
    header.set_property(
        scope,
        c"componentVersions",
        process.get_property(scope, c"versions")?,
    )?;
    header.set_property(scope, c"release", process.get_property(scope, c"release")?)?;
    header.set_property(scope, c"osName", os::r#type().as_str())?;
    header.set_property(scope, c"osRelease", os::release().as_str())?;
    header.set_property(scope, c"osVersion", os::version().as_str())?;
    header.set_property(scope, c"osMachine", os::machine().as_str())?;
    header.set_property(scope, c"cpus", Array::new(scope, 0)?)?;
    header.set_property(scope, c"networkInterfaces", Array::new(scope, 0)?)?;
    header.set_property(scope, c"host", os::hostname(scope)?.as_str())?;
    Ok(header)
}

/// The `javascriptStack` section: the first line and the other lines of the `stack` of `error`, or of
/// the caller's if it is `undefined`.
fn stack<'s>(scope: &'s Scope<'_>, error: HandleValue<'_>) -> Result<Object<'s>, ExnThrown> {
    let error = if error.is_undefined() {
        NodeError::new(ErrorKind::Error, "ERR_SYNTHETIC", "JavaScript Callstack").to_value(scope)?
    } else {
        validate_plain_object(scope, error, "err", false)
            .map_err(|thrown| thrown.throw(scope))?
            .to_jsval_throwing(scope)?
    };
    let error = Object::from_jsval_throwing(scope, error, ())?;
    let text = error.get_property(scope, c"stack")?;
    let text = match text.is_string() {
        true => String::from_jsval_throwing(scope, text, ())?,
        false => String::new(),
    };
    let mut lines = text.lines().map(str::trim_start);
    let section = Object::new_plain(scope)?;
    section.set_property(scope, c"message", lines.next().unwrap_or_default())?;
    let frames = lines
        .map(|line| line.to_jsval_throwing(scope))
        .collect::<Result<Vec<_>, _>>()?;
    section.set_property(scope, c"stack", Array::with_contents(scope, &frames)?)?;
    section.set_property(scope, c"errorProperties", Object::new_plain(scope)?)?;
    Ok(section)
}

/// The `javascriptHeap` section, with the figures the engine has.
fn heap<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
    let figures = crate::memory::HeapFigures::current(scope);
    let heap = Object::new_plain(scope)?;
    heap.set_property(scope, c"totalMemory", figures.total())?;
    heap.set_property(scope, c"totalCommittedMemory", figures.total())?;
    heap.set_property(scope, c"availableMemory", figures.available())?;
    heap.set_property(scope, c"usedMemory", figures.used())?;
    heap.set_property(scope, c"heapSpaces", Object::new_plain(scope)?)?;
    Ok(heap)
}
