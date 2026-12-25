// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Integration tests for the `js` API.

use core_runtime::config::RuntimeConfig;
use core_runtime::runtime::Runtime;

use js::builtins::IsPrimitive;
use js::builtins::{Boolean, Double, Int32, Null, StringPrimitive, SymbolPrimitive, Undefined};
use js::conversion::{ConversionBehavior, FromJSVal, ToJSVal};
use js::error::{CapturedError, ExnThrown};
use js::prelude::HandleValue;
use js::value;
use js::Array;
use js::Date;
use js::Map;
use js::Object;
use js::Promise;
use js::Set;

// --- Pure tests (no engine needed) ---

#[test]
fn test_value_constructors() {
    let v = value::undefined();
    assert!(v.is_undefined());

    let v = value::null();
    assert!(v.is_null());

    let v = value::from_bool(true);
    assert!(v.is_boolean());
    assert!(v.to_boolean());

    let v = value::from_i32(42);
    assert!(v.is_int32());
    assert_eq!(v.to_int32(), 42);

    let v = value::from_u32(100);
    assert!(v.is_int32() || v.is_double());

    let v = value::from_f64(2.5);
    assert!(v.is_double());
    assert!((v.to_double() - 2.5).abs() < f64::EPSILON);
}

#[test]
fn test_jserror_check() {
    assert!(ExnThrown::check(true).is_ok());
    assert!(ExnThrown::check(false).is_err());
    match ExnThrown::check(false) {
        Err(ExnThrown) => {}
        other => panic!("expected ExnThrown, got {other:?}"),
    }
}

#[test]
fn test_jserror_display() {
    let e = ExnThrown;
    assert_eq!(format!("{e}"), "JavaScript exception pending");

    let e = CapturedError {
        message: Some("bad thing".into()),
        filename: Some("test.js".into()),
        lineno: 10,
        column: 5,
        stack: None,
    };
    assert_eq!(format!("{e}"), "bad thing at test.js:10:5");
}

// --- Engine-dependent tests (single test function) ---

#[test]
fn test_js_api_with_runtime() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();

    // --- String operations ---
    let s = js::JSString::from_str(&scope, "hello world").unwrap();
    let result = s.to_utf8(&scope).unwrap();
    assert_eq!(result, "hello world");

    // --- Object creation ---
    let obj = Object::new(&scope, None).unwrap();
    assert!(!obj.as_raw().is_null());

    // --- Array creation ---
    let arr = Array::new(&scope, 5).unwrap();
    let len = arr.length(&scope).unwrap();
    assert_eq!(len, 5);

    // --- Evaluate and extract ---
    let rval = js::compile::evaluate(&scope, "2 + 3").unwrap();
    let result = i32::from_jsval(&scope, rval, ConversionBehavior::Default).unwrap();
    assert_eq!(result, 5);

    // --- GC operations ---
    js::gc::maybe_gc(&scope);
    js::gc::prepare_for_full_gc(&scope);

    // --- ToJSVal ---
    assert!(Option::<i32>::None.to_jsval(&scope).unwrap().is_null());
    assert_eq!(Some(42i32).to_jsval(&scope).unwrap().to_int32(), 42);
    assert_eq!(7i8.to_jsval(&scope).unwrap().to_int32(), 7);
    assert_eq!(300u16.to_jsval(&scope).unwrap().to_int32(), 300);
    assert!((1.5f32.to_jsval(&scope).unwrap().to_double() - 1.5).abs() < 0.001);

    // --- FromJSVal for bool ---
    {
        let v = scope.root_value(value::from_bool(false));
        assert!(!bool::from_jsval(&scope, v, ()).unwrap());
    }

    // --- FromJSVal for i32 ---
    {
        let v = scope.root_value(value::from_i32(-7));
        assert_eq!(
            i32::from_jsval(&scope, v, ConversionBehavior::Default).unwrap(),
            -7
        );
    }

    // --- FromJSVal for f64 ---
    {
        let v = scope.root_value(value::from_f64(1.5));
        assert!((f64::from_jsval(&scope, v, ()).unwrap() - 1.5).abs() < f64::EPSILON);
    }

    // --- FromJSVal for u32 ---
    {
        let v = scope.root_value(value::from_u32(100));
        assert_eq!(
            u32::from_jsval(&scope, v, ConversionBehavior::Default).unwrap(),
            100
        );
    }

    // --- Finite<f32>/Finite<f64> (restricted WebIDL float/double) ---
    {
        use js::Finite;

        let v = scope.root_value(value::from_f64(1.5));
        assert_eq!(Finite::<f64>::from_jsval(&scope, v, ()).unwrap().get(), 1.5);
        assert_eq!(*Finite::<f32>::from_jsval(&scope, v, ()).unwrap(), 1.5f32);

        // NaN and infinities are rejected with a TypeError.
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let v = scope.root_value(value::from_f64(bad));
            assert!(Finite::<f64>::from_jsval(&scope, v, ()).is_err());
            js::exception::clear(&scope);
            assert!(Finite::<f32>::from_jsval(&scope, v, ()).is_err());
            js::exception::clear(&scope);
        }

        // A finite double that overflows single precision is rejected too.
        let v = scope.root_value(value::from_f64(1e300));
        assert!(Finite::<f32>::from_jsval(&scope, v, ()).is_err());
        js::exception::clear(&scope);

        // Finite values round-trip through ToJSVal.
        let f = Finite::<f64>::new(2.5).unwrap();
        assert_eq!(f.to_jsval(&scope).unwrap().to_double(), 2.5);
        assert!(Finite::<f64>::new(f64::NAN).is_none());
    }

    // --- Vec / Record with scope-tied element types ---
    {
        use js::conversion::Record;
        use js::prelude::HandleValue;

        // `for_of` hands the conversion a single reused slot; the `Vec` impl
        // must re-root each element into its own slot. Identical elements
        // here would mean every handle still aliases that one slot.
        let rval = js::compile::evaluate(&scope, "[1, 2, 3]").unwrap();
        let vals = Vec::<HandleValue>::from_jsval(&scope, rval, ()).unwrap();
        let ints: Vec<i32> = vals.iter().map(|v| v.to_int32()).collect();
        assert_eq!(ints, [1, 2, 3]);

        let rval = js::compile::evaluate(&scope, "({a: 1, b: 2})").unwrap();
        let rec = Record::<String, HandleValue>::from_jsval(&scope, rval, ()).unwrap();
        let pairs: Vec<(String, i32)> = rec.into_iter().map(|(k, v)| (k, v.to_int32())).collect();
        assert_eq!(pairs, [("a".to_string(), 1), ("b".to_string(), 2)]);

        // Stack newtypes work as element types too.
        let rval = js::compile::evaluate(&scope, "[{x: 1}, {x: 2}]").unwrap();
        let objs = Vec::<Object>::from_jsval(&scope, rval, ()).unwrap();
        assert_eq!(objs.len(), 2);
    }

    // --- Comparison operations ---
    {
        let v1 = 42.to_jsval(&scope).unwrap();
        let v2 = 42.to_jsval(&scope).unwrap();
        let v3 = 42.0.to_jsval(&scope).unwrap();

        // Strict equality: 42 === 42
        let eq = js::comparison::strictly_equal(&scope, v1, v2).unwrap();
        assert!(eq, "42 === 42 should be true");

        // Loose equality: 42 == 42.0
        let eq = js::comparison::loosely_equal(&scope, v1, v3).unwrap();
        assert!(eq, "42 == 42.0 should be true");

        // SameValue: Object.is(42, 42)
        let eq = js::comparison::same_value(&scope, v1, v2).unwrap();
        assert!(eq, "Object.is(42, 42) should be true");
    }

    // --- Map operations ---
    {
        let map = Map::new(&scope).unwrap();

        assert_eq!(map.size(&scope), 0);

        let key = 1.to_jsval(&scope).unwrap();
        let val = 100.to_jsval(&scope).unwrap();
        map.insert(&scope, key, val).unwrap();
        assert_eq!(map.size(&scope), 1);

        assert!(map.has(&scope, key).unwrap());

        let result_val = map.lookup(&scope, key).unwrap();
        assert_eq!(result_val.to_int32(), 100);

        assert!(map.delete(&scope, key).unwrap());
        assert_eq!(map.size(&scope), 0);
    }

    // --- Set operations ---
    {
        let set = Set::new(&scope).unwrap();

        assert_eq!(set.size(&scope), 0);

        let key = 42.to_jsval(&scope).unwrap();
        set.add(&scope, key).unwrap();
        assert_eq!(set.size(&scope), 1);
        assert!(set.has(&scope, key).unwrap());

        assert!(set.delete(&scope, key).unwrap());
        assert_eq!(set.size(&scope), 0);
    }

    // --- Date builtins ---
    {
        let rval = js::compile::evaluate(&scope, "new Date(2024, 0, 15)").unwrap();
        let date_obj = Object::from_raw_value(&scope, rval.get()).unwrap();
        assert!(Date::is_date(&scope, date_obj.handle()).unwrap());
        let js_date = date_obj.cast::<Date>().unwrap();
        assert!(js_date.is_valid(&scope).unwrap());
    }

    // --- Promise builtins ---
    {
        let rval = js::compile::evaluate(&scope, "new Promise(function(resolve) { resolve(42) })")
            .unwrap();
        let promise_obj = Object::from_raw_value(&scope, rval.get()).unwrap();
        assert!(Promise::is_promise(promise_obj.handle()));
        let js_promise = promise_obj.cast::<Promise>().unwrap();
        let _id = js_promise.id();
        // A settled promise reports its result.
        assert_eq!(js_promise.result(&scope).unwrap().to_int32(), 42);

        // A pending promise has no result yet (the engine asserts on the
        // access in debug builds).
        let rval = js::compile::evaluate(&scope, "new Promise(function() {})").unwrap();
        let pending = Object::from_raw_value(&scope, rval.get()).unwrap();
        let pending = pending.cast::<Promise>().unwrap();
        assert!(pending.is_pending());
        assert!(pending.result(&scope).is_none());
    }

    // --- Primitive type checks ---
    {
        assert!(Undefined::is_value(value::undefined()));
        assert!(!Undefined::is_value(value::null()));

        assert!(Null::is_value(value::null()));
        assert!(!Null::is_value(value::undefined()));

        assert!(Boolean::is_value(value::from_bool(true)));
        assert!(!Boolean::is_value(value::from_i32(1)));

        assert!(Int32::is_value(value::from_i32(42)));
        assert!(!Int32::is_value(value::from_f64(42.0)));

        assert!(Double::is_value(value::from_f64(2.5)));

        // Non-canonical NaNs (e.g. raw Float64Array bits) canonicalize
        // instead of aborting on DoubleValue's bit-pattern assertion.
        {
            use js::conversion::ToJSVal;
            let sneaky = f64::from_bits(0xFFFF_FFFF_FFFF_FFFF);
            assert!(sneaky.is_nan());
            let v = value::from_f64(sneaky);
            assert!(Double::is_value(v) && v.to_double().is_nan());
            let h = sneaky.to_jsval(&scope).unwrap();
            assert!(h.get().is_double() && h.get().to_double().is_nan());
            let h = (f32::from_bits(0xFFFF_FFFF)).to_jsval(&scope).unwrap();
            assert!(h.get().is_double() && h.get().to_double().is_nan());
        }

        assert!(!StringPrimitive::is_value(value::from_i32(0)));
        assert!(!SymbolPrimitive::is_value(value::from_i32(0)));
    }

    // --- JSON operations ---
    {
        let rval = js::json::parse(&scope, r#"{"a": 1}"#).unwrap();
        assert!(rval.is_object());
    }

    // --- Compile operations ---
    {
        assert!(js::compile::is_compilable_unit(&scope, "2 + 3"));
        // Incomplete source — missing closing brace
        assert!(!js::compile::is_compilable_unit(&scope, "function f() {"));
        // Interior NUL: a raw U+0000 is a legal SourceCharacter inside a
        // string literal, so the parser must see the full buffer — a
        // truncated C-string view would stop at the NUL and misjudge the
        // incomplete tail below.
        assert!(js::compile::is_compilable_unit(&scope, "'a\0b' + 'c'"));
        assert!(!js::compile::is_compilable_unit(
            &scope,
            "'a\0b' + function f() {"
        ));
    }

    // --- String char_at ---
    {
        let s = js::JSString::from_str(&scope, "ABC").unwrap();
        let ch = s.char_at(&scope, 0).unwrap();
        assert_eq!(ch, b'A' as u16);
        let ch = s.char_at(&scope, 2).unwrap();
        assert_eq!(ch, b'C' as u16);
    }

    // --- String to_utf8 with interior NUL ---
    {
        // U+0000 is a legal JS string code unit; extraction must not stop
        // at it.
        let s = js::JSString::from_str(&scope, "a\0b").unwrap();
        assert_eq!(s.len(), 3);
        assert_eq!(s.to_utf8(&scope).unwrap(), "a\0b");
    }

    // --- Prototype chain ---
    {
        let obj = Object::new_plain(&scope).unwrap();
        let proto = obj.get_prototype(&scope).unwrap();
        assert!(proto.is_some(), "plain object has Object.prototype");
        // A null [[Prototype]] is a legitimate result, not an error.
        let end = proto.unwrap().get_prototype(&scope).unwrap();
        assert!(end.is_none(), "Object.prototype's prototype is null");
        assert!(!js::exception::is_pending(&scope));
    }

    // --- Atomization ---
    {
        // Non-ASCII text must round-trip (a Latin-1 read of the UTF-8 bytes
        // would mojibake it) and intern to a single atom.
        let atom = js::JSString::atomize(&scope, "héllo🦊").unwrap();
        assert_eq!(atom.to_utf8(&scope).unwrap(), "héllo🦊");
        let atom2 = js::JSString::atomize(&scope, "héllo🦊").unwrap();
        assert_eq!(atom.as_raw(), atom2.as_raw());

        // Pinning supports the Latin-1 range...
        let pinned = js::JSString::atomize_and_pin(&scope, "café").unwrap();
        assert_eq!(pinned.to_utf8(&scope).unwrap(), "café");
        assert!(pinned.has_been_pinned(&scope));
        // ...and throws for wider text instead of corrupting it.
        assert!(js::JSString::atomize_and_pin(&scope, "🦊").is_err());
        assert!(js::exception::is_pending(&scope));
        js::exception::clear(&scope);
    }

    // --- Exception capture for non-Error throws ---
    {
        use js::error::ExnThrown;

        // Primitive throws stringify instead of a generic placeholder.
        js::compile::evaluate(&scope, "throw 'boom'").unwrap_err();
        assert_eq!(ExnThrown::capture(&scope).message.as_deref(), Some("boom"));
        js::compile::evaluate(&scope, "throw 42").unwrap_err();
        assert_eq!(ExnThrown::capture(&scope).message.as_deref(), Some("42"));
        js::compile::evaluate(&scope, "throw {a: 1}").unwrap_err();
        assert_eq!(
            ExnThrown::capture(&scope).message.as_deref(),
            Some("[object Object]")
        );

        // A thrown symbol can't stringify; the fallback must not leave the
        // secondary ToString exception pending.
        js::compile::evaluate(&scope, "throw Symbol('s')").unwrap_err();
        assert_eq!(
            ExnThrown::capture(&scope).message.as_deref(),
            Some("(non-Error exception)")
        );
        assert!(!js::exception::is_pending(&scope));
    }

    // --- TryCatch operations ---
    {
        use js::try_catch::TryCatch;

        // TryCatch with no exception
        {
            let tc = TryCatch::new(&scope);
            let result = js::compile::evaluate(tc.scope(), "2 + 3");
            assert!(result.is_ok());
            assert!(!tc.has_caught(), "no exception should be pending");
        }

        // TryCatch catches a thrown exception
        {
            let tc = TryCatch::new(&scope);
            let result = js::compile::evaluate(tc.scope(), "throw new Error('test error')");
            assert!(result.is_err());
            assert!(tc.has_caught(), "exception should have been caught");

            // Inspect the exception value without clearing
            let exc = tc.exception();
            assert!(exc.is_some(), "should have an exception value");
            assert!(exc.unwrap().is_object(), "Error is an object");

            // Capture clears the exception
            let captured = tc.capture();
            assert!(
                captured.message.as_deref().unwrap().contains("test error"),
                "captured message should contain 'test error', got: {:?}",
                captured.message,
            );
            assert!(!tc.has_caught(), "capture should clear the exception");
        }

        // TryCatch reset clears exception
        {
            let tc = TryCatch::new(&scope);
            let _ = js::compile::evaluate(tc.scope(), "throw 'reset me'");
            assert!(tc.has_caught());
            tc.reset();
            assert!(!tc.has_caught(), "reset should clear exception");
        }

        // TryCatch rethrow re-sets exception
        {
            let tc = TryCatch::new(&scope);
            let _ = js::compile::evaluate(tc.scope(), "throw 42");
            assert!(tc.has_caught());
            let exc = tc.exception().unwrap();
            tc.reset();
            assert!(!tc.has_caught());
            tc.rethrow(exc);
            assert!(tc.has_caught(), "rethrow should re-set exception");

            // Clean up for subsequent tests
            tc.reset();
        }

        // TryCatch with syntax error
        {
            let tc = TryCatch::new(&scope);
            let result = js::compile::evaluate(tc.scope(), "function(");
            assert!(result.is_err());
            // Syntax errors are also caught
            let captured = tc.capture();
            assert!(captured.message.is_some());
        }
    }

    // --- Script .run() ---
    {
        let scope = scope.inner_scope();

        let script = js::compile::compile(&scope, "1 + 2").expect("compile should succeed");
        let result = js::compile::execute_script(&scope, script).expect("run should succeed");
        assert!(result.is_int32());
        assert_eq!(result.to_int32(), 3);
    }

    // --- Callbacks ---
    {
        use js::try_catch::TryCatch;

        let scope = scope.inner_scope();

        // Simple callback returning a constant
        {
            let fun = js::Function::new_callback(
                &scope,
                c"forty_two",
                0,
                |_scope, _args, _| Ok(value::from_i32(42)),
                (),
            )
            .expect("new_callback should succeed");

            scope
                .global()
                .set_property(&scope, c"fortyTwo", fun)
                .expect("set_property");

            let result =
                js::compile::evaluate(&scope, "fortyTwo()").expect("evaluate should succeed");
            assert!(result.is_int32());
            assert_eq!(result.to_int32(), 42);
        }

        // Callback that reads arguments
        {
            let fun = js::Function::new_callback(
                &scope,
                c"add",
                2,
                |_scope, args, _| {
                    let a = args.get_i32(0).unwrap_or(0);
                    let b = args.get_i32(1).unwrap_or(0);
                    Ok(value::from_i32(a + b))
                },
                (),
            )
            .expect("new_callback should succeed");

            scope
                .global()
                .set_property(&scope, c"add", fun)
                .expect("set_property");

            let result =
                js::compile::evaluate(&scope, "add(10, 32)").expect("evaluate should succeed");
            assert!(result.is_int32());
            assert_eq!(result.to_int32(), 42);
        }

        // Callback that throws
        {
            let fun = js::Function::new_callback(
                &scope,
                c"fail",
                0,
                |scope, _args, _| Err(js::error::throw_type_error(scope, c"fail")),
                (),
            )
            .expect("new_callback should succeed");

            scope
                .global()
                .set_property(&scope, c"fail", fun)
                .expect("set_property");

            let tc = TryCatch::new(&scope);
            let result = js::compile::evaluate(tc.scope(), "fail()");
            assert!(result.is_err(), "calling fail() should throw");
            assert!(tc.has_caught());
            tc.reset();
        }

        // Callback with CallbackArgs metadata
        {
            let fun = js::Function::new_callback(
                &scope,
                c"argInfo",
                0,
                |_scope, args, _| Ok(value::from_i32(args.len() as i32)),
                (),
            )
            .expect("new_callback should succeed");

            scope
                .global()
                .set_property(&scope, c"argInfo", fun)
                .expect("set_property");

            let result = js::compile::evaluate(&scope, "argInfo(1, 2, 3)").expect("evaluate");
            assert_eq!(result.to_int32(), 3);
        }
    }
}

/// `js::jobs::queue_microtask` runs a Rust callback as a microtask.
///
/// The job is enqueued as a promise reaction, so it is called with the source
/// promise's `undefined` result, and a job that throws must not stop the jobs
/// queued behind it.
#[test]
fn test_queue_microtask() {
    use std::cell::Cell;

    thread_local! {
        static RAN: Cell<u32> = const { Cell::new(0) };
        static FIRST_ARG_WAS_UNDEFINED: Cell<bool> = const { Cell::new(false) };
    }

    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();

    let record = js::Function::new_callback(
        &scope,
        c"record",
        0,
        |_scope, args, _| {
            RAN.with(|n| n.set(n.get() + 1));
            FIRST_ARG_WAS_UNDEFINED.with(|f| f.set(args.get(0).is_undefined()));
            Ok(value::undefined())
        },
        (),
    )
    .unwrap();

    let thrower = js::Function::new_callback(
        &scope,
        c"thrower",
        0,
        |scope, _args, _| Err(js::error::throw_type_error(scope, c"thrower")),
        (),
    )
    .unwrap();

    // Nothing runs until the queue is drained.
    js::jobs::queue_microtask(&scope, &record).unwrap();
    assert_eq!(RAN.with(Cell::get), 0);
    assert!(js::jobs::has_pending_jobs(&scope));

    js::jobs::run_jobs(&scope);
    assert_eq!(RAN.with(Cell::get), 1);
    assert!(FIRST_ARG_WAS_UNDEFINED.with(Cell::get));

    // A job that throws leaves no pending exception behind and does not stop
    // the jobs queued after it.
    js::jobs::queue_microtask(&scope, &thrower).unwrap();
    js::jobs::queue_microtask(&scope, &record).unwrap();
    js::jobs::run_jobs(&scope);
    assert_eq!(RAN.with(Cell::get), 2);
    assert!(!js::exception::is_pending(&scope));

    // Jobs run in the order they were queued.
    let order = js::compile::evaluate(&scope, "globalThis.__order = []; 0").unwrap();
    assert_eq!(order.to_int32(), 0);
    for tag in ['a', 'b', 'c'] {
        let src = format!("() => globalThis.__order.push('{tag}')");
        let f = js::compile::evaluate(&scope, &src).unwrap();
        let f = Object::from_value(&scope, f).unwrap();
        let f = f.cast::<js::Function>().unwrap();
        js::jobs::queue_microtask(&scope, &f).unwrap();
    }
    js::jobs::run_jobs(&scope);
    let joined = js::compile::evaluate(&scope, "globalThis.__order.join('')").unwrap();
    let joined = String::from_jsval(&scope, joined, ()).unwrap();
    assert_eq!(joined, "abc");
}

/// Jobs queued while `hold_jobs_queued_during` runs its closure are held until a `run_jobs` after
/// it, which runs them behind the jobs queued since.
#[test]
fn held_jobs_run_on_the_next_drain_after_the_hold() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    let order = |tag: char| {
        let src = format!("() => globalThis.__order.push('{tag}')");
        let f = js::compile::evaluate(&scope, &src).unwrap();
        js::Function::from_jsval(&scope, f, ()).unwrap()
    };
    js::compile::evaluate(&scope, "globalThis.__order = []; 0").unwrap();
    let held = order('h');
    let later = order('l');

    js::jobs::hold_jobs_queued_during(&scope, || {
        js::jobs::queue_microtask(&scope, &held).unwrap();
    });
    assert!(js::jobs::has_pending_jobs(&scope));

    // A drain while a hold is in effect leaves held jobs held.
    js::jobs::hold_jobs_queued_during(&scope, || {
        assert!(!js::jobs::has_pending_jobs(&scope));
        js::jobs::run_jobs(&scope);
    });

    js::jobs::queue_microtask(&scope, &later).unwrap();
    js::jobs::run_jobs(&scope);
    assert!(!js::jobs::has_pending_jobs(&scope));
    let joined = js::compile::evaluate(&scope, "globalThis.__order.join('')").unwrap();
    let joined = String::from_jsval(&scope, joined, ()).unwrap();
    assert_eq!(joined, "lh");
}

/// Promises that get a handler before `take_unhandled_rejections` is called aren't returned by it,
/// in whichever order they get one.
#[test]
fn handled_rejections_are_not_reported() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    js::compile::evaluate(
        &scope,
        "globalThis.rejected = Array.from({ length: 6 }, (_, i) => Promise.reject(i)); \
         for (const i of [0, 1, 3, 5, 4]) rejected[i].catch(() => {}); 0",
    )
    .unwrap();
    let unhandled = js::jobs::take_unhandled_rejections(&scope);
    let rejected = js::compile::evaluate(&scope, "rejected[2]").unwrap();
    assert_eq!(unhandled.len(), 1);
    assert!(unhandled[0].as_value() == rejected.get());
}

/// Rejected promises are only returned to a scope of their own compartment, and
/// `js::jobs::forget` drops those of its scope's compartment.
#[test]
fn rejections_are_taken_and_forgotten_per_compartment() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    let source = "globalThis.rejected = [Promise.reject(1), Promise.reject(2)]; 0";
    js::compile::evaluate(&scope, source).unwrap();
    {
        let other = rt.new_global().expect("a new global");
        js::compile::evaluate(&other, source).unwrap();
        assert_eq!(js::jobs::take_unhandled_rejections(&other).len(), 2);
        js::compile::evaluate(&other, source).unwrap();
        js::jobs::forget(&other);
        assert!(js::jobs::take_unhandled_rejections(&other).is_empty());
    }
    assert_eq!(js::jobs::take_unhandled_rejections(&scope).len(), 2);
}

/// A growable `SharedArrayBuffer` casts to `js::SharedArrayBuffer`, whose bytes have the buffer's
/// current length.
#[test]
fn growable_shared_array_buffers_are_shared_array_buffers() {
    let config = RuntimeConfig {
        shared_memory: true,
        ..Default::default()
    };
    let rt = Runtime::init(&config).expect("runtime init");
    let scope = rt.default_global();
    let buffer = js::compile::evaluate(
        &scope,
        "const growable = new SharedArrayBuffer(2, { maxByteLength: 8 }); \
         growable.grow(4); new Uint8Array(growable)[3] = 7; growable",
    )
    .unwrap();
    let buffer = Object::from_value(&scope, buffer).unwrap();
    let buffer = buffer.cast::<js::SharedArrayBuffer>().unwrap();
    assert!(buffer.with_bytes(|bytes| bytes == [0, 0, 0, 7]));
}

/// Serializing with a detached `ArrayBuffer` in the transfer list fails before the objects ahead of
/// it are transferred.
#[test]
fn detached_buffers_fail_a_write_before_anything_is_transferred() {
    use js::structured_clone::{CloneError, HostTransfer, Serialized};

    struct CountingTransfer {
        transferred: u64,
    }

    impl HostTransfer for CountingTransfer {
        fn can_transfer(&mut self, _scope: &js::gc::scope::Scope<'_>, _object: Object<'_>) -> bool {
            true
        }

        fn transfer(
            &mut self,
            _scope: &js::gc::scope::Scope<'_>,
            _object: Object<'_>,
        ) -> Result<u64, ExnThrown> {
            self.transferred += 1;
            Ok(self.transferred)
        }

        fn receive<'s>(
            &mut self,
            _scope: &'s js::gc::scope::Scope<'_>,
            _index: u64,
        ) -> Result<Object<'s>, ExnThrown> {
            Err(ExnThrown)
        }
    }

    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    let object = Object::new_plain(&scope).unwrap();
    let detached = js::compile::evaluate(
        &scope,
        "const detached = new ArrayBuffer(4); detached.transfer(); detached",
    )
    .unwrap();
    let detached = Object::from_value(&scope, detached).unwrap();
    let mut host = CountingTransfer { transferred: 0 };
    let value = HandleValue::undefined();
    let result = Serialized::write(&scope, value, &[object, detached], &mut host);
    assert!(matches!(result, Err(CloneError::DataClone(_))));
    assert_eq!(host.transferred, 0);
    assert!(Serialized::write(&scope, value, &[object], &mut host).is_ok());
    assert_eq!(host.transferred, 1);
}

/// Jobs held while `run_jobs` drains the queue, as by a breakpoint in a microtask, run in the same
/// `run_jobs` call.
#[test]
fn held_jobs_run_in_the_drain_that_held_them() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    js::compile::evaluate(&scope, "globalThis.__ran = false; 0").unwrap();
    let held = js::compile::evaluate(&scope, "() => { globalThis.__ran = true; }").unwrap();
    let held = js::Function::from_jsval(&scope, held, ()).unwrap();
    let pause = js::Function::new_callback(
        &scope,
        c"pause",
        0,
        |scope, _args, payload| {
            let held = js::function::cast_payload::<js::Function>(scope, payload);
            js::jobs::hold_jobs_queued_during(scope, || {
                js::jobs::queue_microtask(scope, &held).unwrap();
            });
            Ok(value::undefined())
        },
        held,
    )
    .unwrap();

    js::jobs::queue_microtask(&scope, &pause).unwrap();
    js::jobs::run_jobs(&scope);
    assert!(!js::jobs::has_pending_jobs(&scope));
    let ran = js::compile::evaluate(&scope, "globalThis.__ran").unwrap();
    assert!(ran.to_boolean());
}

/// `report_and_clear` passes the report to the sink installed with `set_report_sink`.
#[test]
fn reported_exceptions_go_to_the_report_sink() {
    thread_local! {
        static REPORTS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    fn record(message: &str) {
        REPORTS.with(|reports| reports.borrow_mut().push(message.to_string()));
    }

    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    js::exception::set_report_sink(Some(record));
    let thrown = js::compile::evaluate(&scope, "throw new Error('boom')");
    js::exception::report_and_clear(&scope, "test");
    js::exception::set_report_sink(None);
    assert!(thrown.is_err());
    let reports = REPORTS.with(std::cell::RefCell::take);
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(
        reports[0].starts_with("[test] Uncaught exception: boom"),
        "{reports:?}"
    );
}

/// `ArrayBuffer::transfer` moves the contents into a new buffer and detaches the original, for
/// empty buffers too.
#[test]
fn array_buffer_transfer_moves_the_contents() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();

    let value = js::compile::evaluate(&scope, "new Uint8Array([1, 2, 3, 4]).buffer").unwrap();
    let source = js::ArrayBuffer::from_jsval(&scope, value, ()).unwrap();
    let moved = source.transfer(&scope).unwrap();
    assert!(source.is_detached());
    assert_eq!(moved.byte_length(), 4);
    assert_eq!(moved.with_bytes(<[u8]>::to_vec), [1, 2, 3, 4]);

    let empty = js::ArrayBuffer::new(&scope, 0).unwrap();
    let moved_empty = empty.transfer(&scope).unwrap();
    assert!(empty.is_detached());
    assert_eq!(moved_empty.byte_length(), 0);
}

/// A `FinalizationRegistry` cleanup stays queued while a global in another compartment drains the
/// queue, and runs when its registry's compartment drains it.
#[test]
fn finalization_cleanups_run_in_their_registrys_compartment() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    js::compile::evaluate(
        &scope,
        "globalThis.registry = new FinalizationRegistry((held) => { globalThis.cleaned = held; });\n\
         registry.register({}, 'held');",
    )
    .unwrap();
    js::gc::gc(&scope, js::gc::GCReason::API);
    assert!(core_runtime::finalization::has_pending());
    {
        let other = rt.new_global().expect("a new global");
        core_runtime::finalization::run_pending(&other);
        assert!(core_runtime::finalization::has_pending());
    }
    core_runtime::finalization::run_pending(&scope);
    assert!(!core_runtime::finalization::has_pending());
    let cleaned = js::compile::evaluate(&scope, "globalThis.cleaned").unwrap();
    assert_eq!(String::from_jsval(&scope, cleaned, ()).unwrap(), "held");
}

/// `finalization::forget` drops the queued `FinalizationRegistry` cleanups of its scope's
/// compartment, and only those.
#[test]
fn forgotten_finalization_cleanups_do_not_run() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    js::compile::evaluate(
        &scope,
        "globalThis.registry = new FinalizationRegistry((held) => { globalThis.cleaned = held; });\n\
         registry.register({}, 'held');",
    )
    .unwrap();
    js::gc::gc(&scope, js::gc::GCReason::API);
    {
        let other = rt.new_global().expect("a new global");
        core_runtime::finalization::forget(&other);
        assert!(core_runtime::finalization::has_pending());
    }
    core_runtime::finalization::forget(&scope);
    assert!(!core_runtime::finalization::has_pending());
    core_runtime::finalization::run_pending(&scope);
    let cleaned = js::compile::evaluate(&scope, "globalThis.cleaned").unwrap();
    assert!(cleaned.is_undefined());
}

/// Byte access to a cross-compartment wrapper of an `ArrayBuffer` or a typed array reads the
/// wrapped object's bytes.
#[test]
fn byte_access_reads_through_cross_compartment_wrappers() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    let value = js::compile::evaluate(&scope, "new Uint8Array([1, 2, 3, 4])").unwrap();
    let array = Object::from_value(&scope, value).unwrap();
    let value = js::compile::evaluate(&scope, "new Uint8Array([5, 6]).buffer").unwrap();
    let buffer = Object::from_value(&scope, value).unwrap();

    let other = rt.new_global().expect("a new global");
    let wrapped_array = array.wrap_object(&other).unwrap();
    let wrapped_buffer = buffer.wrap_object(&other).unwrap();
    assert_ne!(wrapped_array.as_raw(), array.as_raw());
    assert_ne!(wrapped_buffer.as_raw(), buffer.as_raw());
    let array = wrapped_array.cast::<js::Uint8Array>().unwrap();
    assert_eq!(array.len(), 4);
    assert_eq!(array.with_slice(<[u8]>::to_vec), [1, 2, 3, 4]);
    let buffer = wrapped_buffer.cast::<js::ArrayBuffer>().unwrap();
    assert_eq!(buffer.with_bytes(<[u8]>::to_vec), [5, 6]);
    assert_eq!(buffer.copy_bytes(&other).unwrap(), [5, 6]);
}

/// The keys of a `WeakMap` or a `WeakSet` are read from the collection itself and through a
/// cross-compartment wrapper of it. Other objects yield `None`.
#[test]
fn weak_collection_keys_read_through_cross_compartment_wrappers() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    let object = |source| {
        let value = js::compile::evaluate(&scope, source).unwrap();
        Object::from_value(&scope, value).unwrap()
    };
    let key = object("globalThis.key = {}; key");
    let map = object("new WeakMap([[key, 1]])");
    let set = object("new WeakSet([key])");
    let plain = object("({})");

    map.cast::<js::WeakMap>().unwrap();
    set.cast::<js::WeakSet>().unwrap();
    assert!(set.cast::<js::WeakMap>().is_err());
    assert!(map.cast::<js::WeakSet>().is_err());

    let map_keys = js::WeakMap::nondeterministic_keys(&scope, map)
        .unwrap()
        .unwrap();
    assert_eq!(map_keys.length(&scope).unwrap(), 1);
    assert_eq!(
        map_keys.get_element(&scope, 0).unwrap().to_object(),
        key.as_raw()
    );
    let set_keys = js::WeakSet::nondeterministic_keys(&scope, set)
        .unwrap()
        .unwrap();
    assert_eq!(set_keys.length(&scope).unwrap(), 1);
    assert_eq!(
        set_keys.get_element(&scope, 0).unwrap().to_object(),
        key.as_raw()
    );
    assert!(js::WeakMap::nondeterministic_keys(&scope, set)
        .unwrap()
        .is_none());
    assert!(js::WeakSet::nondeterministic_keys(&scope, map)
        .unwrap()
        .is_none());
    assert!(js::WeakMap::nondeterministic_keys(&scope, plain)
        .unwrap()
        .is_none());
    assert!(js::WeakSet::nondeterministic_keys(&scope, plain)
        .unwrap()
        .is_none());

    let other = rt.new_global().expect("a new global");
    let wrapped_key = key.wrap_object(&other).unwrap();
    let wrapped_map = map.wrap_object(&other).unwrap();
    let wrapped_set = set.wrap_object(&other).unwrap();
    assert!(wrapped_map.cast::<js::WeakMap>().is_err());
    let map_keys = js::WeakMap::nondeterministic_keys(&other, wrapped_map)
        .unwrap()
        .unwrap();
    assert_eq!(map_keys.length(&other).unwrap(), 1);
    let map_key = map_keys.get_element(&other, 0).unwrap().to_object();
    assert_eq!(map_key, wrapped_key.as_raw());
    let set_keys = js::WeakSet::nondeterministic_keys(&other, wrapped_set)
        .unwrap()
        .unwrap();
    assert_eq!(set_keys.length(&other).unwrap(), 1);
    let set_key = set_keys.get_element(&other, 0).unwrap().to_object();
    assert_eq!(set_key, wrapped_key.as_raw());
    assert!(js::WeakMap::nondeterministic_keys(&other, wrapped_set)
        .unwrap()
        .is_none());
    assert!(js::WeakSet::nondeterministic_keys(&other, wrapped_map)
        .unwrap()
        .is_none());
}

/// Strings created from Rust text hold the same UTF-16 code units as the text, whether it is
/// ASCII, Latin-1, other BMP characters, or characters outside the BMP, and whether the
/// non-ASCII part starts at the beginning or after an ASCII prefix longer than the conversion
/// buffers' inline capacity.
#[test]
fn strings_from_rust_text_hold_its_utf16_code_units() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();

    let long_prefix = "a".repeat(300);
    let samples = [
        String::new(),
        "plain ascii".to_string(),
        "héllo wörld ÿ".to_string(),
        "é".to_string(),
        "日本語 ✓".to_string(),
        "emoji 🦀 and ☃".to_string(),
        format!("{long_prefix}é"),
        format!("{long_prefix}日"),
        format!("{long_prefix}🦀"),
    ];
    for text in &samples {
        let expected: Vec<u16> = text.encode_utf16().collect();
        let from_str = js::string::Str::from_str(&scope, text).unwrap();
        let converted = js::string::Str::from_value(&scope, text.as_str()).unwrap();
        for s in [from_str, converted] {
            assert_eq!(s.len(), expected.len(), "{text:?}");
            let units: Vec<u16> = (0..s.len())
                .map(|i| s.char_at(&scope, i).unwrap())
                .collect();
            assert_eq!(units, expected, "{text:?}");
            assert_eq!(s.to_utf8(&scope).unwrap(), *text);
        }
    }
}

/// Converting a JS string to UTF-8 flattens ropes, encodes Latin-1 characters after any ASCII
/// prefix as two bytes each, and replaces unpaired surrogates with U+FFFD.
#[test]
fn strings_convert_to_utf8_from_either_representation() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();

    let long_prefix = "a".repeat(300);
    let cases = [
        ("''", String::new()),
        ("'ÿé'", "ÿé".to_string()),
        ("'abc ÿé'", "abc ÿé".to_string()),
        ("'\\uD800x\\uDC00'", "\u{FFFD}x\u{FFFD}".to_string()),
        ("'\\uD83E\\uDD80'", "🦀".to_string()),
        (
            "let a = 'a'.repeat(300); a + String.fromCharCode(0xe9)",
            format!("{long_prefix}é"),
        ),
        (
            "let b = 'a'.repeat(300); b + String.fromCharCode(0x65e5)",
            format!("{long_prefix}日"),
        ),
    ];
    for (source, expected) in &cases {
        let value = js::compile::evaluate(&scope, source).unwrap();
        let s = js::string::Str::from_value(&scope, value).unwrap();
        assert_eq!(s.to_utf8(&scope).unwrap(), *expected, "{source}");
        let array = js::Uint8Array::from_utf8_of(&scope, s).unwrap();
        let equal = array.with_slice(|bytes| bytes == expected.as_bytes());
        assert!(equal, "{source}");
    }
}

/// `try_zeroed` returns `None` if the allocation fails, and `try_append` appends the bytes.
#[test]
fn fallible_byte_allocations() {
    use js::typedarray::{try_append, try_zeroed};

    assert_eq!(try_zeroed(0), Some(Vec::new()));
    assert_eq!(try_zeroed(3), Some(vec![0; 3]));
    assert_eq!(try_zeroed(usize::MAX), None);

    let mut bytes = b"ab".to_vec();
    try_append(&mut bytes, b"cd").unwrap();
    assert_eq!(bytes, b"abcd");
}

/// `Promise::react` and `Promise::react_ignoring_unhandled_rejection` call the callback for the
/// promise's outcome with the value or reason and the payload.
#[test]
fn promise_reactions_get_the_outcome_and_the_payload() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();

    fn log(
        scope: &js::gc::scope::Scope<'_>,
        log: HandleValue<'_>,
        outcome: &str,
        value: HandleValue<'_>,
    ) -> Result<js::native::Value, ExnThrown> {
        let log = Object::from_value(scope, log).unwrap();
        let entry = format!(
            "{outcome} {}",
            String::from_jsval(scope, value, ()).unwrap()
        );
        js::Function::call_by_name(scope, log.handle(), c"push", &[entry.as_str()])?;
        Ok(value::undefined())
    }
    fn fulfilled(
        scope: &js::gc::scope::Scope<'_>,
        args: js::function::CallbackArgs<'_>,
        payload: HandleValue<'_>,
    ) -> Result<js::native::Value, ExnThrown> {
        log(scope, payload, "fulfilled", args.get(0))
    }
    fn rejected(
        scope: &js::gc::scope::Scope<'_>,
        args: js::function::CallbackArgs<'_>,
        payload: HandleValue<'_>,
    ) -> Result<js::native::Value, ExnThrown> {
        log(scope, payload, "rejected", args.get(0))
    }

    let payload = js::compile::evaluate(&scope, "globalThis.log = []").unwrap();
    for source in ["Promise.resolve('value')", "Promise.reject('reason')"] {
        let promise = js::compile::evaluate(&scope, source).unwrap();
        let promise = Promise::from_jsval(&scope, promise, ()).unwrap();
        promise
            .react(&scope, payload, Some(fulfilled), Some(rejected))
            .unwrap();
        promise
            .react_ignoring_unhandled_rejection(&scope, payload, Some(fulfilled), None)
            .unwrap();
    }
    js::jobs::run_jobs(&scope);
    let entries = js::compile::evaluate(&scope, "log.join()").unwrap();
    assert_eq!(
        String::from_jsval(&scope, entries, ()).unwrap(),
        "fulfilled value,fulfilled value,rejected reason"
    );
}

/// Strings created from UTF-8 bytes with `from_utf8_lossy` hold valid text as is and one U+FFFD
/// for each maximal invalid subsequence.
#[test]
fn strings_from_lossy_utf8_replace_each_invalid_subsequence() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();

    let cases: [(&[u8], &str); 5] = [
        (b"", ""),
        ("héllo 🦀".as_bytes(), "héllo 🦀"),
        (b"a\xffb", "a\u{FFFD}b"),
        (b"\xf0\x9f\xa6", "\u{FFFD}"),
        (b"\xe6\x97x\x80\x80", "\u{FFFD}x\u{FFFD}\u{FFFD}"),
    ];
    for (bytes, expected) in cases {
        let s = js::string::Str::from_utf8_lossy(&scope, bytes).unwrap();
        assert_eq!(s.to_utf8(&scope).unwrap(), expected, "{bytes:?}");
    }
}

/// Calling a value that isn't callable from native code throws a `TypeError` naming the method or
/// the value's source.
#[test]
fn native_calls_of_values_that_are_not_functions_name_them() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    let message = |scope: &js::gc::scope::Scope<'_>| {
        let error = js::exception::take_pending(scope).expect("a pending exception");
        let error = Object::from_value(scope, error).expect("an error object");
        let message = error.get_property(scope, c"message").unwrap();
        String::from_jsval(scope, message, ()).unwrap()
    };

    let object = Object::new_plain(&scope).unwrap();
    let result =
        js::Function::call_by_name(&scope, object.handle(), c"nope", js::function::EmptyArgs);
    assert!(result.is_err());
    assert_eq!(message(&scope), "nope is not a function");

    let five = scope.root_value(value::from_i32(5));
    let result = js::Function::call(&scope, five, five, js::function::EmptyArgs);
    assert!(result.is_err());
    assert_eq!(message(&scope), "5 is not a function");

    let undefined = scope.root_value(value::undefined());
    let result = js::Function::call(&scope, undefined, undefined, js::function::EmptyArgs);
    assert!(result.is_err());
    assert_eq!(message(&scope), "undefined is not a function");

    let value = js::compile::evaluate(&scope, "({ a: [1, 'b'] })").unwrap();
    let result = js::Function::call_value(&scope, object.handle(), value, js::function::EmptyArgs);
    assert!(result.is_err());
    assert_eq!(message(&scope), r#"({a:[1, "b"]}) is not a function"#);
}

/// Setting and defining a property under a name that isn't interned yet stores the given value
/// when the GC that interning the name runs moves it.
#[cfg(feature = "debugmozjs")]
#[test]
fn named_property_writes_store_a_value_that_interning_the_name_moves() {
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    let target = Object::new_plain(&scope).unwrap();
    let value = Object::new_plain(&scope).unwrap();

    // Zeal mode 14 runs a compacting GC on every allocation, which moves `value`.
    unsafe { js::gc::SetGCZeal(scope.raw_cx_no_gc(), 14, 1) };
    let set = target.set_property(&scope, c"setPropertyFreshName", value);
    let defined = target.define_property(
        &scope,
        c"definePropertyFreshName",
        value,
        js::class_spec::JSPROP_ENUMERATE as u32,
    );
    unsafe { js::gc::SetGCZeal(scope.raw_cx_no_gc(), 0, 0) };
    set.unwrap();
    defined.unwrap();

    for name in [c"setPropertyFreshName", c"definePropertyFreshName"] {
        let stored = target.get_property(&scope, name).unwrap();
        assert_eq!(stored.to_object(), value.as_raw(), "{name:?}");
    }
}

/// `RootedHeap`s keep their referents alive and current across a compacting GC
/// when other `RootedHeap`s were dropped oldest first or in no particular order
/// before it, and when new ones took the slots of dropped ones.
#[test]
fn rooted_heaps_survive_a_compacting_gc_after_drops_in_any_order() {
    use js::gc::handle::RootedHeap;
    use js::gc::{GCOptions, GCReason};
    use js::native::Value;

    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();

    let mut objects: Vec<Option<RootedHeap<js::object::Object>>> = Vec::new();
    let mut strings: Vec<Option<RootedHeap<Value>>> = Vec::new();
    let new_roots = |index: i32| {
        let inner = scope.inner_scope();
        let object = Object::new(&inner, None).unwrap();
        let marker = inner.root_value(value::from_i32(index));
        object.set_property(&inner, c"marker", marker).unwrap();
        let string = js::JSString::from_str(&inner, &format!("value {index}")).unwrap();
        (RootedHeap::new(object), RootedHeap::from(string.as_value()))
    };
    for index in 0..32 {
        let (object, string) = new_roots(index);
        objects.push(Some(object));
        strings.push(Some(string));
    }
    let dropped: Vec<usize> = (0..8).chain((8..32).step_by(3)).collect();
    for &index in &dropped {
        objects[index] = None;
        strings[index] = None;
    }
    for index in 32..40 {
        let (object, string) = new_roots(index);
        objects.push(Some(object));
        strings.push(Some(string));
    }

    js::gc::prepare_for_full_gc(&scope);
    js::gc::non_incremental_gc(&scope, GCOptions::Shrink, GCReason::API);

    for (index, object) in objects.iter().enumerate() {
        let Some(object) = object else {
            assert!(dropped.contains(&index));
            continue;
        };
        let marker = object.get(&scope).get_property(&scope, c"marker").unwrap();
        assert_eq!(marker.to_int32(), index as i32);
    }
    for (index, string) in strings.iter().enumerate() {
        let Some(string) = string else {
            continue;
        };
        let string = String::from_jsval(&scope, string.get(&scope), ()).unwrap();
        assert_eq!(string, format!("value {index}"));
    }
}

/// External `ArrayBuffer`s that are garbage are collected although their contents aren't part of
/// the GC heap, and those that are reachable are kept.
#[test]
fn external_buffers_trigger_collections() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static LIVE: AtomicUsize = AtomicUsize::new(0);
    struct Counted(Vec<u8>);
    impl Drop for Counted {
        fn drop(&mut self) {
            LIVE.fetch_sub(1, Ordering::Relaxed);
        }
    }
    // SAFETY: the `Vec` exclusively owns its heap allocation.
    unsafe impl js::typedarray::ExternalBytes for Counted {
        fn as_mut_slice(&mut self) -> &mut [u8] {
            &mut self.0
        }
    }

    const LENGTH: usize = 1024 * 1024;
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    let new_buffer = |scope: &js::gc::scope::Scope<'_>, first: u8| {
        LIVE.fetch_add(1, Ordering::Relaxed);
        let mut contents = vec![0; LENGTH];
        contents[0] = first;
        js::ArrayBuffer::from_external(scope, Counted(contents))
            .map(js::gc::handle::RootedHeap::new)
            .unwrap()
    };
    let kept: Vec<_> = (0..8).map(|n| new_buffer(&scope, n)).collect();
    let mut highest = 0;
    for _ in 0..1000 {
        let inner = scope.inner_scope();
        drop(new_buffer(&inner, 0));
        highest = highest.max(LIVE.load(Ordering::Relaxed));
    }
    // The threshold is 64 MiB. Natively, a helper thread frees the contents after a collection.
    assert!(highest < 300, "{highest} MiB were live");
    for (index, buffer) in kept.iter().enumerate() {
        let first = buffer.get(&scope).with_bytes(|bytes| bytes[0]);
        assert_eq!(first as usize, index);
    }
}
