// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Terminations by `js::watchdog::with_time_limit` in the Node.js runtime's own dispatch code.

// Wasm has no threads, so no time limit is ever reached there.
#![cfg(not(target_arch = "wasm32"))]

use std::time::Duration;

use libstarling::config::RuntimeConfig;

#[test]
fn a_terminated_uncaught_exception_listener_does_not_end_the_process() {
    let args = ["starling", "--node-compat", "-e", ""].map(String::from);
    let config = RuntimeConfig::from_args(args).expect("valid arguments");
    libstarling::register_builtins();
    libstarling::apply_pre_init_config(&config).expect("pre-init config");
    let runtime = core_runtime::runtime::Runtime::init(&config).expect("runtime init");
    let scope = runtime.default_global();
    js::compile::evaluate(
        &scope,
        "process.on('uncaughtException', () => { for (;;) {} })",
    )
    .expect("add the listener");
    let (_, reached) = js::watchdog::with_time_limit(&scope, Duration::from_millis(20), || {
        js::error::throw_type_error(&scope, c"uncaught");
        core_runtime::event_loop::handle_and_clear_exception(&scope);
    });
    assert!(reached);
    assert!(!js::exception::is_pending(&scope));
}
