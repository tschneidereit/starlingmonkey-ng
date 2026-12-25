// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Before-content hooks run once the default global exists, before the initializer script and the
//! content script, and shutdown hooks run while the runtime's context is still alive. A global
//! initializer that leaves an exception pending fails the creation of its global.

use std::cell::Cell;

use core_runtime::config::RuntimeConfig;
use core_runtime::runtime::{
    clear_global_initializers, clear_runtime_hooks, register_before_content_hook,
    register_global_initializer, register_shutdown_hook, Runtime,
};

/// Clears the registered hooks when dropped, so that a test's hooks don't run in later tests on the
/// same thread.
struct ClearHooks;

impl Drop for ClearHooks {
    fn drop(&mut self) {
        clear_runtime_hooks();
    }
}

fn define_marker(runtime: &Runtime, _: &RuntimeConfig) -> Result<(), String> {
    let scope = runtime.default_global();
    js::compile::evaluate(&scope, "globalThis.fromHook = 1")
        .map(|_| ())
        .map_err(|_| "defining the marker failed".to_string())
}

fn refuse(_: &Runtime, _: &RuntimeConfig) -> Result<(), String> {
    Err("refused by hook".to_string())
}

#[test]
fn before_content_hook_runs_before_the_content_script() {
    let _clear = ClearHooks;
    register_before_content_hook(define_marker);
    let config = RuntimeConfig::from_arg_string(
        "-e 'if (globalThis.fromHook !== 1) throw new Error(\"hook did not run first\")'",
    )
    .unwrap();
    core_runtime::run(config, |_, _, _| Ok(())).expect("the content script saw the marker");
}

/// Creates a temporary directory, which isn't supported on WASI.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn before_content_hook_runs_before_the_initializer_script() {
    let _clear = ClearHooks;
    register_before_content_hook(define_marker);
    let dir = tempfile::tempdir().unwrap();
    let init = dir.path().join("init.js");
    std::fs::write(
        &init,
        "if (globalThis.fromHook !== 1) throw new Error('hook did not run first')",
    )
    .unwrap();
    let config = RuntimeConfig::from_args([
        "starling".to_string(),
        "-i".to_string(),
        init.to_str().unwrap().to_string(),
        "-e".to_string(),
        "1".to_string(),
    ])
    .unwrap();
    core_runtime::run(config, |_, _, _| Ok(())).expect("the initializer saw the marker");
}

#[test]
fn before_content_hook_error_aborts_the_run() {
    let _clear = ClearHooks;
    register_before_content_hook(refuse);
    let config = RuntimeConfig::from_arg_string("-e 'globalThis.ran = true'").unwrap();
    let err = core_runtime::run(config, |_, _, _| Ok(())).unwrap_err();
    assert_eq!(err, "refused by hook");
}

thread_local! {
    static SHUTDOWN_SAW_GLOBAL: Cell<bool> = const { Cell::new(false) };
}

fn read_global_at_shutdown(runtime: &Runtime) {
    let scope = runtime.default_global();
    let ok = js::compile::evaluate(&scope, "typeof globalThis")
        .map(|value| !value.is_undefined())
        .unwrap_or(false);
    SHUTDOWN_SAW_GLOBAL.set(ok);
}

#[test]
fn shutdown_hook_runs_while_the_context_is_alive() {
    let _clear = ClearHooks;
    register_shutdown_hook(read_global_at_shutdown);
    let runtime = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    drop(runtime);
    assert!(SHUTDOWN_SAW_GLOBAL.get());
}

thread_local! {
    static FAIL_INITIALIZER: Cell<bool> = const { Cell::new(false) };
    static LATER_INITIALIZER_RUNS: Cell<u32> = const { Cell::new(0) };
}

/// The creation of a global fails with the exception that an initializer leaves pending, without
/// calling the initializers after it. `Runtime::init` returns that error for the default global.
#[test]
fn a_failed_global_initializer_fails_the_creation_of_the_global() {
    register_global_initializer(|scope, _| {
        if FAIL_INITIALIZER.get() {
            let _ = js::error::throw_type_error(scope, c"no such builtin");
        }
    });
    register_global_initializer(|_, _| {
        LATER_INITIALIZER_RUNS.set(LATER_INITIALIZER_RUNS.get() + 1);
    });
    FAIL_INITIALIZER.set(false);
    LATER_INITIALIZER_RUNS.set(0);

    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    assert_eq!(LATER_INITIALIZER_RUNS.get(), 1);
    FAIL_INITIALIZER.set(true);
    let error = rt.new_global().err().expect("the initializer failed");
    assert!(error.contains("no such builtin"), "got: {error}");
    assert!(!js::exception::is_pending(&rt.default_global()));
    FAIL_INITIALIZER.set(false);
    assert!(rt.new_global().is_ok());
    assert_eq!(LATER_INITIALIZER_RUNS.get(), 2);
    drop(rt);

    FAIL_INITIALIZER.set(true);
    let error = Runtime::init(&RuntimeConfig::default()).expect_err("the initializer failed");
    clear_global_initializers();
    assert!(error.contains("no such builtin"), "got: {error}");
    assert_eq!(LATER_INITIALIZER_RUNS.get(), 2);
}
