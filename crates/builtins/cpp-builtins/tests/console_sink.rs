// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The console sink of `cpp_builtins::set_console_sink`, and failures while the console formats
//! its arguments.

// This file contains nothing platform-specific, so skip it on wasm32.
#![cfg(not(target_arch = "wasm32"))]

use cpp_builtins::ConsoleLevel;

fn eval(code: &str) -> bool {
    libstarling::register_builtins();
    let rt = libstarling::runtime::Runtime::init(&libstarling::config::RuntimeConfig::default())
        .expect("runtime init");
    let scope = rt.default_global();
    let rval =
        js::compile::evaluate_with_filename(&scope, code, "test.js", 1).expect("eval failed");
    rval.is_undefined() || rval.to_boolean()
}

thread_local! {
    static SUNK: std::cell::RefCell<Vec<(ConsoleLevel, String)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn record(_cx: *mut js::native::RawJSContext, level: ConsoleLevel, message: &str) {
    SUNK.with(|sunk| sunk.borrow_mut().push((level, message.to_string())));
}

#[test]
fn console_sink_receives_messages_instead_of_the_streams() {
    cpp_builtins::set_console_sink(Some(record));
    let evaluated = eval("console.log('a', 1); console.error('b\\0c'); true");
    cpp_builtins::set_console_sink(None);
    assert!(evaluated);
    SUNK.with(|sunk| {
        assert_eq!(
            *sunk.borrow(),
            [
                (ConsoleLevel::Log, "a 1".to_string()),
                (ConsoleLevel::Error, "b\0c".to_string())
            ]
        )
    });
}

/// Evaluate `code` and return its completion value as a string.
fn eval_to_string(code: &str) -> String {
    use js::conversion::FromJSVal;
    libstarling::register_builtins();
    let rt = libstarling::runtime::Runtime::init(&libstarling::config::RuntimeConfig::default())
        .expect("runtime init");
    let scope = rt.default_global();
    let result = js::compile::evaluate_with_filename(&scope, code, "test.js", 1);
    let value = result.unwrap_or_else(|_| {
        panic!(
            "evaluation threw: {:?}",
            js::error::ExnThrown::capture(&scope)
        )
    });
    String::from_jsval(&scope, value, ()).unwrap()
}

/// A value nested deeper than the native stack allows throws "too much recursion".
#[test]
fn logging_a_deeply_nested_value_throws() {
    assert_eq!(
        eval_to_string(
            "let value = [];
             for (let i = 0; i < 100000; i++) value = [value];
             let result = 'logged';
             try { console.log(value); } catch (e) { result = String(e); }
             result"
        ),
        "InternalError: too much recursion"
    );
}

/// An exception thrown while the console reads a property of a logged value propagates out of the
/// console call, for each property the console reads.
#[test]
fn exceptions_while_formatting_propagate() {
    assert_eq!(
        eval_to_string(
            "const thrower = { get() { throw new Error('get'); } };
             const values = [
               new Proxy({}, { get() { throw new Error('constructor'); } }),
               new Map([[new Proxy({}, { get() { throw new Error('map key'); } }), 1]]),
               new Proxy({ a: 1 }, {
                 calls: 0,
                 getOwnPropertyDescriptor(target, key) {
                   if (this.calls++) throw new Error('descriptor');
                   return Reflect.getOwnPropertyDescriptor(target, key);
                 },
               }),
               Object.defineProperty([1], 0, thrower),
               Object.defineProperty(new Error('e'), 'name', thrower),
               Object.defineProperty(/a/, 'source', thrower),
             ];
             values.map((value) => {
               try { console.log(value); return 'logged'; } catch (e) { return e.message; }
             }).join()"
        ),
        "constructor,map key,descriptor,get,get,get"
    );
}

/// JavaScript run by the console that fails without a pending exception, as terminated JavaScript
/// does, stops the script.
#[test]
fn an_uncatchable_failure_while_formatting_stops_the_script() {
    use js::conversion::FromJSVal;
    libstarling::register_builtins();
    let rt = libstarling::runtime::Runtime::init(&libstarling::config::RuntimeConfig::default())
        .expect("runtime init");
    let scope = rt.default_global();
    let fail = js::Function::new_callback(
        &scope,
        c"failUncatchably",
        0,
        |scope, _args, _payload| {
            js::exception::report_uncatchable(scope);
            Err(js::error::ExnThrown)
        },
        (),
    )
    .expect("creating the function");
    scope
        .global()
        .set_property(&scope, c"failUncatchably", fail)
        .expect("installing the function");
    let result = js::compile::evaluate(
        &scope,
        "const p = new Proxy({}, { get() { failUncatchably(); } });
         try { console.log(p); } catch {}
         globalThis.after = true;",
    );
    assert!(result.is_err());
    assert!(!js::exception::is_pending(&scope));
    let after = js::compile::evaluate(&scope, "typeof after").expect("reading `after`");
    assert_eq!(String::from_jsval(&scope, after, ()).unwrap(), "undefined");
}
