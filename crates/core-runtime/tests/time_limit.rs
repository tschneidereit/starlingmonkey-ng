// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `js::watchdog::with_time_limit` reports a limit only when reaching it terminated JavaScript, and
//! the termination unwinds through native code without running further JavaScript. The jobs that a
//! terminated job leaves queued are dropped with `js::jobs::forget`.

// Wasm has no threads, so no limit is ever reached there.
#![cfg(not(target_arch = "wasm32"))]

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use core_runtime::config::RuntimeConfig;
use core_runtime::runtime::Runtime;
use js::error::ExnThrown;
use js::function::{CallbackArgs, EmptyArgs};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;

#[test]
fn a_limit_reached_while_javascript_runs_terminates_it() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    let (result, reached) =
        js::watchdog::with_time_limit(&scope, Duration::from_millis(10), || {
            js::compile::evaluate(&scope, "for (;;) {}").is_ok()
        });
    assert_eq!((result, reached), (false, true));
}

#[test]
fn a_limit_reached_while_no_javascript_runs_is_not_reported() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    let (_, reached) = js::watchdog::with_time_limit(&scope, Duration::from_millis(10), || {
        std::thread::sleep(Duration::from_millis(25));
    });
    assert!(!reached);
}

/// Define the global function `name` as `callback`.
fn define(scope: &Scope<'_>, name: &'static std::ffi::CStr, callback: js::function::Callback) {
    let function = js::Function::new_callback(scope, name, 1, callback, ()).expect("callback");
    scope
        .global()
        .set_property(scope, name, function)
        .expect("define the callback");
}

/// Call the first argument, and return its result.
fn call_argument(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    Ok(js::Function::call(scope, HandleValue::undefined(), args.get(0), EmptyArgs)?.get())
}

/// Whether the interrupt check of [`call_ignoring_failure`] failed.
static INTERRUPTED_AGAIN: AtomicBool = AtomicBool::new(false);

/// Call the first argument and ignore how the call ends. Records whether an interrupt check
/// after the call fails in [`INTERRUPTED_AGAIN`].
fn call_ignoring_failure(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let _ = js::Function::call(scope, HandleValue::undefined(), args.get(0), EmptyArgs);
    let interrupted = js::context::check_for_interrupt(scope).is_err();
    INTERRUPTED_AGAIN.store(interrupted, Ordering::SeqCst);
    Ok(js::value::undefined())
}

#[test]
fn a_termination_unwinds_through_a_native_callback_uncaught() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    define(&scope, c"callArgument", call_argument);
    let (result, reached) =
        js::watchdog::with_time_limit(&scope, Duration::from_millis(10), || {
            let source = "try { callArgument(() => { for (;;) {} }); } catch (e) {} 'caught'";
            js::compile::evaluate(&scope, source).is_ok()
        });
    assert_eq!((result, reached), (false, true));
    assert!(!js::exception::is_pending(&scope));
}

#[test]
fn javascript_run_after_an_ignored_termination_is_terminated_again() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    define(&scope, c"callIgnoringFailure", call_ignoring_failure);
    let (_, reached) = js::watchdog::with_time_limit(&scope, Duration::from_millis(10), || {
        js::compile::evaluate(&scope, "callIgnoringFailure(() => { for (;;) {} })").is_ok()
    });
    assert!(reached);
    assert!(INTERRUPTED_AGAIN.load(Ordering::SeqCst));
}

#[test]
fn an_enclosing_limit_reached_during_the_same_native_call_stays_terminated() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    let ((inner, terminated), outer) =
        js::watchdog::with_time_limit(&scope, Duration::from_millis(20), || {
            let inner = js::watchdog::with_time_limit(&scope, Duration::from_millis(10), || {
                std::thread::sleep(Duration::from_millis(50));
                js::compile::evaluate(&scope, "for (;;) {}").is_ok()
            });
            (inner, js::watchdog::terminated())
        });
    assert_eq!((inner, terminated, outer), ((false, true), true, true));
    assert!(!js::watchdog::terminated());
}

/// Queue each function of [`QUEUED`] with `queue`.
fn queue_each(scope: &Scope<'_>, queue: fn(&Scope<'_>, HandleValue<'_>)) {
    for source in QUEUED {
        queue(
            scope,
            js::compile::evaluate(scope, source).expect("a function"),
        );
    }
}

/// The value of `globalThis.ran`, which the queued functions count up.
fn ran(scope: &Scope<'_>) -> i32 {
    js::compile::evaluate(scope, "globalThis.ran")
        .expect("ran")
        .to_int32()
}

/// A function that loops forever, followed by two that count `globalThis.ran` up.
const QUEUED: [&str; 3] = [
    "() => { for (;;) {} }",
    "() => { globalThis.ran++; }",
    "() => { globalThis.ran++; }",
];

#[test]
fn a_terminated_tick_leaves_the_ticks_after_it_queued() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    js::jobs::install_tick_queue(&scope, scope.global(), js::exception::clear).expect("ticks");
    js::compile::evaluate(&scope, "globalThis.ran = 0").expect("ran");
    queue_each(&scope, |scope, function| {
        js::jobs::queue_tick(scope, function, &[]).expect("queue a tick");
    });
    let (drained, reached) =
        js::watchdog::with_time_limit(&scope, Duration::from_millis(10), || {
            js::jobs::run_jobs(&scope)
        });
    assert_eq!((drained, reached), (false, true));
    assert!(js::jobs::drain_stopped());
    assert_eq!(ran(&scope), 0);
    assert!(js::jobs::has_pending_jobs(&scope));
    assert!(js::jobs::run_jobs(&scope));
    assert_eq!(ran(&scope), 2);
}

#[test]
fn a_terminated_microtask_leaves_the_microtasks_after_it_queued() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    js::async_context::install_job_queue(&scope).expect("job queue");
    js::compile::evaluate(&scope, "globalThis.ran = 0").expect("ran");
    queue_each(&scope, |scope, function| {
        let function = js::Object::from_value(scope, function)
            .expect("an object")
            .cast::<js::Function>()
            .expect("a function");
        js::jobs::queue_microtask(scope, &function).expect("queue a microtask");
    });
    let (drained, reached) =
        js::watchdog::with_time_limit(&scope, Duration::from_millis(10), || {
            js::jobs::run_jobs(&scope)
        });
    assert_eq!((drained, reached), (false, true));
    assert!(js::jobs::drain_stopped());
    assert_eq!(ran(&scope), 0);
    assert!(js::jobs::has_pending_jobs(&scope));
    assert!(js::jobs::run_jobs(&scope));
    assert_eq!(ran(&scope), 2);
}

/// `js::jobs::forget` drops the jobs that a terminated job left queued in the compartment of its
/// scope, and keeps those of other compartments in their order.
#[test]
fn forgotten_jobs_do_not_run() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    js::async_context::install_job_queue(&scope).expect("job queue");
    let global = scope.global().as_non_null().expect("a global");
    let ended = rt.new_global().expect("a new global");
    let queue = |realm: &Scope<'_>, source: &str| {
        let source = format!("Promise.resolve().then(() => {{ {source} }}); 0");
        js::compile::evaluate(realm, &source).expect("queue a job");
    };
    js::compile::evaluate(&ended, "globalThis.ran = 0").expect("ran");
    queue(&ended, "for (;;) {}");
    {
        let realm = js::gc::scope::RootScope::new_with_realm(ended.cx_mut(), global);
        js::compile::evaluate(&realm, "globalThis.order = ''").expect("order");
        queue(&realm, "order += 'a'");
        queue(&ended, "ran++");
        queue(&realm, "order += 'b'");
    }
    queue(&ended, "ran++");
    let (drained, reached) =
        js::watchdog::with_time_limit(&ended, Duration::from_millis(10), || {
            js::jobs::run_jobs(&ended)
        });
    assert_eq!((drained, reached), (false, true));

    js::jobs::forget(&ended);
    assert!(js::jobs::has_pending_jobs(&ended));
    assert!(js::jobs::run_jobs(&ended));
    assert_eq!(ran(&ended), 0);
    drop(ended);
    let order = js::compile::evaluate(&scope, "order === 'ab'").expect("order");
    assert!(order.to_boolean());
}

/// `stop()`, which fails without a pending exception.
fn stop(scope: &Scope<'_>, _: CallbackArgs<'_>, _: HandleValue) -> Result<Value, ExnThrown> {
    Err(js::error::ThrowException::throw(
        js::context::Terminate,
        scope,
    ))
}

/// `ScriptEvaluation::run_to_completion` drops the jobs left queued by a job that failed without a
/// pending exception in the last drain. The script queues more such jobs than there are drains.
#[test]
fn a_script_run_drops_the_jobs_after_a_stopped_drain() {
    let config = RuntimeConfig {
        eval_script: Some(
            "globalThis.ran = 0;
             setTimeout(() => {
                 for (let i = 0; i < 3; i++) Promise.resolve().then(stop);
                 Promise.resolve().then(() => { ran++; });
             }, 0);"
                .to_string(),
        ),
        legacy_script: true,
        ..Default::default()
    };
    core_runtime::runtime::register_global_initializer(|scope, _| {
        js::async_context::install_job_queue(scope).expect("job queue");
        define(scope, c"stop", stop);
    });
    let result = core_runtime::run(config, |rt, invocation, evaluation| {
        // SAFETY: `invocation` stays at this address until the guard is dropped.
        let _guard = unsafe { core_runtime::invocation::InvocationGuard::new(&rt, &invocation) };
        let scope = rt.default_global();
        let tokio_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        // SAFETY: `scope` keeps the context valid and the default realm entered.
        tokio_rt.block_on(unsafe {
            evaluation.run_to_completion(
                scope.raw_cx_no_gc(),
                invocation.event_loop(),
                tokio::time::sleep,
            )
        });
        assert!(js::jobs::drain_stopped());
        assert!(!js::jobs::has_pending_jobs(&scope));
        assert_eq!(ran(&scope), 0);
        Ok(())
    });
    core_runtime::runtime::clear_global_initializers();
    assert_eq!(result, Ok(()));
}
