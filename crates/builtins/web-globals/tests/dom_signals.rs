// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Integration tests for the DOM Abort interfaces: AbortController, AbortSignal.
//!
//! Abort/reason/throwIfAborted/event semantics, `AbortSignal.any()`, and
//! `AbortSignal.timeout()` are thoroughly covered by the enabled, passing WPT
//! tests `dom/abort/event.any.js`, `dom/abort/AbortSignal.any.js`,
//! `dom/abort/abort-signal-any.any.js`, and `dom/abort/timeout.any.js` (see
//! `tests/wpt-harness/tests.json`), so that ground is not retread here. What
//! remains is coverage WPT does not give us in this harness:
//!
//! - `onabort` getter identity and the set-to-null path, which `event.any.js`
//!   does not assert.

// This file contains nothing platform-specific, so skip it on wasm32.
#![cfg(not(target_arch = "wasm32"))]

use core_runtime::test_util::eval_with_setup;
use js::conversion::FromJSVal;
use js::error::ExnThrown;
use js::function::{Callback, CallbackArgs};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use web_globals::signals::algorithms::{add_native_abort_algorithm, remove_native_abort_algorithm};
use web_globals::signals::AbortSignal;

fn setup() {
    core_runtime::runtime::register_global_initializer(|scope, global| {
        web_globals::add_to_global(scope, global);
        // Test-only hooks: `__addAbortAlgorithm(signal, fn)` registers a native abort algorithm
        // that calls `fn`, with the internal API builtins like fetch use, and
        // `__removeAbortAlgorithm(signal, fn)` removes it. They cover semantics without a public JS
        // surface, such as a throwing algorithm not keeping the remaining algorithms, the `abort`
        // event and dependent signals from running.
        for (name, callback) in [
            (c"__addAbortAlgorithm", add_native as Callback),
            (c"__removeAbortAlgorithm", remove_native),
        ] {
            let helper = js::Function::new_callback(scope, name, 2, callback, ()).unwrap();
            global.set_property(scope, name, helper).unwrap();
        }
    });
}

/// The callback of the algorithms `__addAbortAlgorithm` adds: calls its payload with the reason.
fn call_payload(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue<'_>,
) -> Result<Value, ExnThrown> {
    let payload = js::Function::from_jsval_throwing(scope, payload, ())?;
    js::Function::call(scope, HandleValue::undefined(), payload, &[args.get(0)])?;
    Ok(js::value::undefined())
}

/// `__addAbortAlgorithm(signal, fn)`: add a native abort algorithm with `fn` as its payload.
fn add_native(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue<'_>,
) -> Result<Value, ExnThrown> {
    let signal = AbortSignal::from_jsval_throwing(scope, args.get(0), ())?;
    let payload = js::Function::from_jsval_throwing(scope, args.get(1), ())?;
    add_native_abort_algorithm(scope, &signal, call_payload, payload)?;
    Ok(js::value::undefined())
}

/// `__removeAbortAlgorithm(signal, fn)`: remove the algorithm added for `fn`.
fn remove_native(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue<'_>,
) -> Result<Value, ExnThrown> {
    let signal = AbortSignal::from_jsval_throwing(scope, args.get(0), ())?;
    let payload = js::Function::from_jsval_throwing(scope, args.get(1), ())?;
    remove_native_abort_algorithm(&signal, call_payload, *payload);
    Ok(js::value::undefined())
}

fn eval(code: &str) -> String {
    eval_with_setup(setup, code)
}

// ── onabort event handler ──

#[test]
fn onabort_getter_returns_handler() {
    assert_eq!(
        eval(
            r#"
            var ac = new AbortController();
            var initial = ac.signal.onabort;
            var fn = function() {};
            ac.signal.onabort = fn;
            (initial === null) + "," + (ac.signal.onabort === fn)
            "#
        ),
        "true,true"
    );
}

#[test]
fn onabort_set_null_removes_handler() {
    assert_eq!(
        eval(
            r#"
            var ac = new AbortController();
            var called = false;
            ac.signal.onabort = function() { called = true; };
            ac.signal.onabort = null;
            ac.abort();
            called
            "#
        ),
        "false"
    );
}

/// `onabort` keeps any object, callable or not, and is null for any other value. A handler that
/// isn't callable does nothing when the event is dispatched.
#[test]
fn onabort_keeps_objects_and_nulls_other_values() {
    assert_eq!(
        eval(
            r#"
            var ac = new AbortController();
            var object = {};
            var results = [];
            ac.signal.onabort = object;
            results.push(ac.signal.onabort === object);
            ac.signal.onabort = 5;
            results.push(ac.signal.onabort);
            ac.signal.onabort = object;
            var called = false;
            ac.signal.addEventListener("abort", function() { called = true; });
            ac.abort();
            results.push(called);
            results.join()
            "#
        ),
        "true,,true"
    );
}

/// Replacing `onabort` keeps its listener's place among the event listeners, and the handler's
/// listener is separate from a listener of the same function added with `addEventListener`.
#[test]
fn onabort_listener_keeps_its_place_and_identity() {
    assert_eq!(
        eval(
            r#"
            var ac = new AbortController();
            var order = [];
            var shared = function() { order.push("shared"); };
            ac.signal.onabort = function() { order.push("a"); };
            ac.signal.addEventListener("abort", function() { order.push("b"); });
            ac.signal.onabort = function() { order.push("c"); };
            ac.signal.addEventListener("abort", shared);
            ac.signal.removeEventListener("abort", shared);
            ac.signal.addEventListener("abort", shared);
            ac.signal.onabort = shared;
            ac.signal.removeEventListener("abort", shared);
            ac.abort();
            order.join()
            "#
        ),
        "shared,b"
    );
}

// ── Abort algorithms

#[test]
fn throwing_abort_algorithm_does_not_short_circuit() {
    // A throwing algorithm is reported, and must not keep the remaining
    // algorithms or the `abort` event from running (run-the-abort-steps is
    // infallible in the spec).
    assert_eq!(
        eval(
            r#"
            var ac = new AbortController();
            var events = [];
            __addAbortAlgorithm(ac.signal, function() { throw new Error("algo-1 boom"); });
            __addAbortAlgorithm(ac.signal, function() { events.push("algo-2"); });
            ac.signal.addEventListener("abort", function() { events.push("event"); });
            ac.abort();
            events.join(",")
            "#
        ),
        "algo-2,event"
    );
}

/// Native algorithms run in order with the abort reason and their payload, which the signal keeps
/// alive. A removed algorithm doesn't run, and one that throws doesn't stop the others.
#[test]
fn native_abort_algorithms_get_the_reason_and_their_payload() {
    setup();
    let rt = core_runtime::runtime::Runtime::init(&core_runtime::config::RuntimeConfig::default())
        .expect("runtime init");
    let scope = rt.default_global();
    js::compile::evaluate(
        &scope,
        r#"
        const events = [];
        const controller = new AbortController();
        const removed = () => events.push("removed");
        __addAbortAlgorithm(controller.signal, reason => events.push("first " + reason));
        __addAbortAlgorithm(controller.signal, removed);
        __addAbortAlgorithm(controller.signal, () => { throw new Error("boom"); });
        __addAbortAlgorithm(controller.signal, reason => events.push("last " + reason));
        __removeAbortAlgorithm(controller.signal, removed);
        "#,
    )
    .expect("adding the algorithms");
    js::gc::prepare_for_full_gc(&scope);
    js::gc::non_incremental_gc(&scope, js::gc::GCOptions::Shrink, js::gc::GCReason::API);
    let value = js::compile::evaluate(
        &scope,
        r#"
        controller.abort("stop");
        __addAbortAlgorithm(controller.signal, () => events.push("late"));
        events.join()
        "#,
    )
    .expect("aborting");
    assert_eq!(
        String::from_jsval(&scope, value, ()).unwrap(),
        "first stop,last stop"
    );
}

#[test]
fn throwing_abort_algorithm_still_aborts_dependents() {
    // Signal-abort step 6: dependent signals' abort steps run even when one of
    // the parent's algorithms throws.
    assert_eq!(
        eval(
            r#"
            var ac = new AbortController();
            var dep = AbortSignal.any([ac.signal]);
            var events = [];
            __addAbortAlgorithm(ac.signal, function() { throw new Error("boom"); });
            dep.addEventListener("abort", function() { events.push("dep-event"); });
            ac.abort();
            events.push("dep-aborted=" + dep.aborted);
            events.join(",")
            "#
        ),
        "dep-event,dep-aborted=true"
    );
}

#[test]
fn any_with_huge_array_like_length_throws_not_crashes() {
    // A hostile `length` isn't used to pre-size an allocation. The first element isn't an
    // `AbortSignal`, so this throws a `TypeError`.
    assert_eq!(
        eval(
            "try { AbortSignal.any({ length: 1e20 }); 'no-throw' } \
             catch (e) { e instanceof TypeError }"
        ),
        "true"
    );
}

/// A time limit reached in an abort algorithm stops the script that aborted the signal, and the
/// remaining abort algorithms don't run.
#[test]
fn a_time_limit_reached_in_an_abort_algorithm_stops_the_script() {
    setup();
    let rt = core_runtime::runtime::Runtime::init(&core_runtime::config::RuntimeConfig::default())
        .expect("runtime init");
    let scope = rt.default_global();
    let (result, terminated) =
        js::watchdog::with_time_limit(&scope, std::time::Duration::from_millis(50), || {
            js::compile::evaluate(
                &scope,
                "const c = new AbortController();
                 __addAbortAlgorithm(c.signal, () => { for (;;) {} });
                 __addAbortAlgorithm(c.signal, () => { globalThis.second = true; });
                 try { c.abort(); } catch {}
                 globalThis.after = true;",
            )
            .is_ok()
        });
    assert_eq!((result, terminated), (false, true));
    let value = js::compile::evaluate(&scope, "[typeof second, typeof after].join()")
        .expect("reading the results");
    assert_eq!(
        String::from_jsval(&scope, value, ()).unwrap(),
        "undefined,undefined"
    );
}
