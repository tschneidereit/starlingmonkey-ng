// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The exception filters: which exceptions stop, how often, and `exceptionInfo`.

use serde_json::{json, Value};
use serve_test_support::dap::Dap;

use super::stdio::with_exception_filters;

/// Continue from `count` exception stops, and return the `text` of each stop's exception, sorted,
/// with the `exceptionInfo` response and the top frame's name and line of each. Then run the
/// script to its end, which times out if it stops again.
fn stops(mut dap: Dap, count: usize) -> Vec<(String, Value, String, u64)> {
    let mut stops = Vec::new();
    for _ in 0..count {
        let stopped = dap.event("stopped");
        assert_eq!(stopped["reason"], "exception", "{stopped}");
        let info = dap.request("exceptionInfo", json!({ "threadId": 1 }));
        let (name, line) = dap.top_frame();
        stops.push((
            stopped["text"].as_str().unwrap().to_string(),
            info,
            name,
            line,
        ));
        dap.request("continue", json!({ "threadId": 1 }));
    }
    dap.run_to_end();
    stops.sort_by(|a, b| a.0.cmp(&b.0));
    stops
}

/// `late(message)` rejects with `Error(message)` after a timer.
const LATE: &str = "async function late(message) { await new Promise((r) => setTimeout(r, 1)); throw new Error(message); }";

#[test]
fn uncaught_exceptions_stop_once_where_nothing_handles_the_rejection() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        LATE,
        "(async () => { throw new Error('thrown in an async function'); })();",
        "(async () => { await late('awaited without a try'); })();",
        "Promise.resolve().then(() => { throw new Error('then callback without catch'); });",
        "late('finally without catch').finally(() => {});",
        "(async () => { await Promise.all([late('awaited Promise.all')]); })();",
        "try { (async () => { throw new Error('discarded call in a try'); })(); } catch {}",
        // None of these stops.
        "Promise.resolve().then(() => { throw new Error('h1'); }).catch(() => {});",
        "Promise.resolve().then(async () => { throw new Error('h2'); }).then(null, () => {});",
        "(async () => { throw new Error('h3'); })().catch(() => {});",
        "(async () => { try { await Promise.all([late('h4')]); } catch {} })();",
        "(async () => { await Promise.allSettled([late('h5')]); })();",
        "(async () => { try { await new Promise((res, rej) => late('h6').then(res, rej)); } catch {} })();",
        "late('h7').finally(() => {}).catch(() => {});",
        "(async () => { try { await Promise.resolve().then(() => { throw new Error('h8'); }); } catch {} })();",
    ];
    let dap = with_exception_filters(dir.path(), &lines, &["uncaught"]);
    let stops = stops(dap, 6);
    let texts: Vec<&str> = stops.iter().map(|stop| stop.0.as_str()).collect();
    assert_eq!(
        texts,
        [
            "Error: awaited Promise.all",
            "Error: awaited without a try",
            "Error: discarded call in a try",
            "Error: finally without catch",
            "Error: then callback without catch",
            "Error: thrown in an async function",
        ]
    );
    for (text, info, _, _) in &stops {
        assert_eq!(info["breakMode"], "unhandled", "{text}: {info}");
    }
    // A rejection that `late` throws stops where it is thrown.
    for (_, _, name, line) in &stops[..2] {
        assert_eq!((name.as_str(), *line), ("late", 1));
    }
}

#[test]
fn uncaught_exceptions_stop_in_modules_with_top_level_await() {
    for (lines, line) in [
        (&["await null;", "throw new Error('after await');"][..], 2),
        (
            &[
                "function g() { throw new Error('before the first await'); }",
                "g();",
                "await null;",
            ][..],
            1,
        ),
        (
            &[
                "async function main() { await null; throw new Error('awaited'); }",
                "await main();",
            ][..],
            1,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut dap = with_exception_filters(dir.path(), lines, &["uncaught"]);
        assert_eq!(dap.event("stopped")["reason"], "exception", "{lines:?}");
        assert_eq!(dap.top_frame().1, line, "{lines:?}");
        dap.request("continue", json!({ "threadId": 1 }));
        assert_eq!(dap.run_to_end().exit_code, Some(1), "{lines:?}");
    }
}

#[test]
fn caught_exceptions_in_modules_with_top_level_await_do_not_stop() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "try { await Promise.reject(new Error('rejected')); } catch {}",
        "try { throw new Error('thrown'); } catch {}",
        "await null;",
        "console.log('ran');",
    ];
    let dap = with_exception_filters(dir.path(), &lines, &["uncaught"]);
    assert_eq!(dap.run_to_end().output, "ran\n");
}

#[test]
fn all_exceptions_stop_once_per_throw() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const shared = new Error('shared');",
        "for (let i = 0; i < 3; i++) { try { throw shared; } catch {} }",
        "for (let i = 0; i < 2; i++) { try { throw 'primitive'; } catch {} }",
        "async function inner() { await null; throw new Error('awaited by two callers'); }",
        "async function middle() { await inner(); }",
        "(async () => { try { await middle(); } catch {} })();",
    ];
    let dap = with_exception_filters(dir.path(), &lines, &["all"]);
    let stops = stops(dap, 6);
    let texts: Vec<&str> = stops.iter().map(|stop| stop.0.as_str()).collect();
    assert_eq!(
        texts,
        [
            "\"primitive\"",
            "\"primitive\"",
            "Error: awaited by two callers",
            "Error: shared",
            "Error: shared",
            "Error: shared",
        ]
    );
    for (text, info, _, _) in &stops {
        assert_eq!(info["breakMode"], "always", "{text}: {info}");
    }
}

#[test]
fn exception_info_has_the_message_and_the_stack_of_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "function thrower() {",
        "  throw new RangeError('out of range');",
        "}",
        "try { thrower(); } catch {}",
        "try { throw 42; } catch {}",
    ];
    let mut dap = with_exception_filters(dir.path(), &lines, &["all"]);
    dap.event("stopped");
    let info = dap.request("exceptionInfo", json!({ "threadId": 1 }));
    assert_eq!(info["exceptionId"], "RangeError", "{info}");
    assert_eq!(info["details"]["typeName"], "RangeError", "{info}");
    assert_eq!(info["details"]["message"], "out of range", "{info}");
    let stack = info["details"]["stackTrace"].as_str().unwrap();
    assert!(stack.starts_with("thrower@"), "{stack}");
    assert!(stack.contains("main.mjs:2:"), "{stack}");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.event("stopped");
    let info = dap.request("exceptionInfo", json!({ "threadId": 1 }));
    assert_eq!(info["exceptionId"], "number", "{info}");
    assert_eq!(info["details"]["message"], "42", "{info}");
    assert!(info["details"].get("stackTrace").is_none(), "{info}");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn uncaught_exceptions_deeper_than_1000_frames_stop() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "function down(n) {",
        "  if (n === 0) throw new Error('deep');",
        "  return down(n - 1) + 1;",
        "}",
        "setTimeout(() => down(1500), 0);",
    ];
    let dap = with_exception_filters(dir.path(), &lines, &["uncaught"]);
    let stops = stops(dap, 1);
    assert_eq!((stops[0].0.as_str(), stops[0].3), ("Error: deep", 2));
}
