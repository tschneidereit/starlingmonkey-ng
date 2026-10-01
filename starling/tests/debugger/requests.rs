// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Requests about values and the session: `setVariable`, `setExpression`, `completions`, hovers,
//! paths of Windows clients, and malformed and repeated requests.

use std::path::Path;

use serde_json::{json, Value};
use serve_test_support::dap::{values, Dap};
use serve_test_support::debuggee::{write_script, INSPECT};

use super::spawn_dap;
use super::stdio::{stopped_at, top_source, variable, variables_of};

/// Start a session on `lines`, and return it once it stopped at their `debugger` statement.
fn stopped_at_debugger(dir: &Path, lines: &[&str]) -> Dap {
    let script = write_script(dir, "main.mjs", lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "debugger statement");
    dap
}

/// The response to setting the variable `name` of `reference` to `value`.
fn set_variable(dap: &mut Dap, reference: &Value, name: &str, value: &str) -> Value {
    let seq = dap.send_request(
        "setVariable",
        json!({ "variablesReference": reference, "name": name, "value": value }),
    );
    dap.response(seq)
}

#[test]
fn set_variable_sets_only_properties_that_accept_the_value() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const sym = Symbol('s');",
        "class Counter { #count = 2; visible = 3; }",
        "const o = { a: 1, get readOnly() { return 2; }, [sym]: 'symbol value' };",
        "Object.defineProperty(o, 'fixed', { value: 4, writable: false, enumerable: true });",
        "const trapped = [];",
        "const proxy = new Proxy({}, { set(t, k, v) { trapped.push(k); t[k] = v; return true; } });",
        "const counter = new Counter();",
        "debugger;",
        "console.log(o.a, o[sym], o.fixed, trapped.length, Object.keys(o).join());",
    ];
    let mut dap = stopped_at_debugger(dir.path(), &lines);
    let o = dap.evaluate("o")["variablesReference"].clone();
    let names: Vec<String> = values(&variables_of(&mut dap, &o, json!({})))
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(
        names,
        ["a", "readOnly", "fixed", "Symbol(s)", "[[Prototype]]"]
    );
    assert_eq!(set_variable(&mut dap, &o, "a", "5")["body"]["value"], "5");
    let symbol = set_variable(&mut dap, &o, "Symbol(s)", "'changed'");
    assert_eq!(symbol["body"]["value"], "\"changed\"", "{symbol}");
    for (name, message) in [
        ("fixed", "The property 'fixed' cannot be set"),
        ("readOnly", "The property 'readOnly' cannot be set"),
        (
            "[[Prototype]]",
            "'[[Prototype]]' is not a property of the object",
        ),
    ] {
        let response = set_variable(&mut dap, &o, name, "0");
        assert_eq!(response["message"], message, "{response}");
    }
    let proxy = dap.evaluate("proxy")["variablesReference"].clone();
    let response = set_variable(&mut dap, &proxy, "[[Target]]", "0");
    assert_eq!(
        response["message"],
        "The properties of a proxy cannot be set"
    );
    let counter = dap.evaluate("counter")["variablesReference"].clone();
    let fields = variables_of(&mut dap, &counter, json!({}));
    assert_eq!(variable(&fields, "#count")["value"], "2", "{fields}");
    let response = set_variable(&mut dap, &counter, "#count", "0");
    assert_eq!(response["message"], "Private fields cannot be set");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "5 changed 4 0 a,readOnly,fixed\n");
}

#[test]
fn holes_of_sparse_arrays_are_left_out_and_page_starts_are_rounded() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const sparse = [];",
        "sparse[2] = 'two';",
        "sparse[5] = 'five';",
        "const dense = [10, 11, 12];",
        "debugger;",
    ];
    let mut dap = stopped_at_debugger(dir.path(), &lines);
    let sparse = dap.evaluate("sparse")["variablesReference"].clone();
    let page = variables_of(
        &mut dap,
        &sparse,
        json!({ "filter": "indexed", "count": 10 }),
    );
    assert_eq!(
        values(&page),
        [
            ("2".to_string(), "\"two\"".to_string()),
            ("5".to_string(), "\"five\"".to_string())
        ]
    );
    let dense = dap.evaluate("dense")["variablesReference"].clone();
    for (start, first) in [(-5.0, "0"), (1.5, "1")] {
        let page = variables_of(
            &mut dap,
            &dense,
            json!({ "filter": "indexed", "start": start, "count": 1 }),
        );
        let names: Vec<String> = values(&page).into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, [first], "{start}");
    }
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn hover_evaluation_calls_built_in_functions_without_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const map = new Map([[1, 2]]);",
        "const arr = [3, 1, 2];",
        "const text = 'abc';",
        "debugger;",
        "console.log(arr.length, map.size);",
    ];
    let mut dap = stopped_at_debugger(dir.path(), &lines);
    let hover = |dap: &mut Dap, expression: &str| {
        let seq = dap.send_request(
            "evaluate",
            json!({ "expression": expression, "context": "hover", "frameId": 1 }),
        );
        dap.response(seq)
    };
    for (expression, result) in [
        ("map.size", "1"),
        ("Math.max(arr[0], arr[1])", "3"),
        ("text.toUpperCase()", "\"ABC\""),
        ("arr instanceof Array", "true"),
        ("JSON.stringify(arr.map((x) => x * 2))", "\"[6,2,4]\""),
    ] {
        let response = hover(&mut dap, expression);
        assert_eq!(
            response["body"]["result"], result,
            "{expression}: {response}"
        );
    }
    for expression in ["arr.push(4)", "map.set(2, 3)"] {
        let response = hover(&mut dap, expression);
        assert_eq!(
            response["message"], "Evaluation stopped at a possible side effect",
            "{expression}: {response}"
        );
    }
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "3 1\n");
}

/// The labels of the `completions` targets for `text` with the cursor at `column`, and the
/// `start` and `length` of the first target.
fn completions(dap: &mut Dap, text: &str, column: usize) -> (Vec<String>, Value, Value) {
    let body = dap.request(
        "completions",
        json!({ "text": text, "column": column, "frameId": 1 }),
    );
    let targets = body["targets"].as_array().unwrap();
    let labels = targets
        .iter()
        .map(|target| target["label"].as_str().unwrap().to_string())
        .collect();
    let first = targets.first().cloned().unwrap_or(json!({}));
    (labels, first["start"].clone(), first["length"].clone())
}

#[test]
fn completions_list_the_variables_in_scope_and_the_properties_of_objects() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const point = { x: 1, y: 2 };",
        "function local() {",
        "  const inner = 5;",
        "  debugger;",
        "  return inner;",
        "}",
        "console.log(local());",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    let (global, _, _) = completions(&mut dap, "1 + Mat", 8);
    assert_eq!(global, ["Math"]);
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let (scope, start, length) = completions(&mut dap, "inn", 4);
    assert_eq!(scope, ["inner"]);
    assert_eq!((start, length), (json!(1), json!(3)));
    let (members, start, length) = completions(&mut dap, "point.", 7);
    assert!(
        members.contains(&"x".to_string()) && members.contains(&"y".to_string()),
        "{members:?}"
    );
    assert!(members.contains(&"toString".to_string()), "{members:?}");
    assert_eq!((start, length), (json!(7), json!(0)));
    let (members, _, _) = completions(&mut dap, "point.toS", 10);
    assert_eq!(members, ["toString"]);
    let (none, _, _) = completions(&mut dap, "local().", 9);
    assert!(none.is_empty(), "{none:?}");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "5\n");
}

#[test]
fn set_expression_assigns_the_value_to_the_expression() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), INSPECT, 3);
    let set = dap.request(
        "setExpression",
        json!({ "expression": "sum", "value": "sum + 1", "frameId": 1 }),
    );
    assert_eq!(set["value"], "43");
    let set = dap.request(
        "setExpression",
        json!({ "expression": "point.y[0]", "value": "a * 10", "frameId": 1 }),
    );
    assert_eq!(set["value"], "10");
    assert_eq!(dap.evaluate("point.y.join()")["result"], "\"10,3\"");
    let message = dap.failure(
        "setExpression",
        json!({ "expression": "a + b", "value": "1", "frameId": 1 }),
    );
    assert!(
        message.starts_with("'a + b' cannot be assigned to: "),
        "{message}"
    );
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "43\n");
}

#[test]
fn initialize_advertises_the_supported_requests() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["1;"]);
    let mut dap = spawn_dap(&script);
    let capabilities = dap.request("initialize", json!({ "adapterID": "starling" }));
    for capability in [
        "supportsFunctionBreakpoints",
        "supportsCompletionsRequest",
        "supportsSetExpression",
        "supportsDelayedStackTraceLoading",
        "supportsExceptionInfoRequest",
        "supportsLoadedSourcesRequest",
    ] {
        assert_eq!(
            capabilities[capability], true,
            "{capability}: {capabilities}"
        );
    }
    assert_eq!(capabilities["completionTriggerCharacters"], json!(["."]));
    dap.request("attach", json!({}));
    dap.event("initialized");
    dap.request("configurationDone", json!({}));
    dap.run_to_end();
}

#[test]
fn malformed_and_repeated_requests_fail_with_their_reason() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["debugger;", "console.log('ran');"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    assert_eq!(
        dap.failure("initialize", json!({ "adapterID": "starling" })),
        "The session is already initialized"
    );
    assert_eq!(
        dap.failure("attach", json!({})),
        "The session is already launched or attached"
    );
    assert_eq!(
        dap.failure("setBreakpoints", json!(null)),
        "'setBreakpoints' needs arguments"
    );
    let set = dap.request(
        "setBreakpoints",
        json!({ "source": { "path": 5 }, "breakpoints": [{ "line": 1 }] }),
    );
    assert_eq!(
        set["breakpoints"][0]["message"],
        "Breakpoints need a source path or a source reference"
    );
    let set = dap.request(
        "setBreakpoints",
        json!({ "source": { "path": script }, "breakpoints": [{ "line": "1" }] }),
    );
    assert_eq!(set["breakpoints"][0]["message"], "Not a valid line number");
    dap.send_raw("null");
    let output = dap.event("output");
    assert_eq!(output["category"], "important");
    assert_eq!(
        output["output"],
        "Debug adapter error: a client message isn't a JSON object\n"
    );
    dap.send_raw(r#"{"seq":1000,"type":"request"}"#);
    let response = dap.response(1000);
    assert_eq!(response["success"], false);
    assert_eq!(response["message"], "A request needs a 'command'");
    let seqs = dap.send_requests(&[
        ("configurationDone", json!({})),
        ("configurationDone", json!({})),
    ]);
    assert_eq!(dap.response(seqs[0])["success"], true);
    let second = dap.response(seqs[1]);
    assert_eq!(
        second["message"], "The session is already configured",
        "{second}"
    );
    dap.event("stopped");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "ran\n");
}

#[test]
fn requests_after_disconnect_fail_except_terminate() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const keepAlive = setInterval(() => {}, 1000);",
        "console.log('ready');",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.wait_for_output("ready\n");
    dap.request("disconnect", json!({}));
    for (command, arguments) in [
        ("evaluate", json!({ "expression": "1", "context": "repl" })),
        ("pause", json!({ "threadId": 1 })),
        (
            "setBreakpoints",
            json!({ "source": { "path": script }, "breakpoints": [] }),
        ),
    ] {
        assert_eq!(
            dap.failure(command, arguments),
            "The client disconnected",
            "{command}"
        );
    }
    dap.request("terminate", json!({}));
    assert_eq!(dap.event("exited")["exitCode"], 0);
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

#[test]
fn paths_of_windows_clients_keep_their_separators_and_match_without_case() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "dep.mjs",
        &["export function f() {", "  debugger;", "}"],
    );
    let main = write_script(
        dir.path(),
        "main.mjs",
        &["import { f } from './dep.mjs';", "f();"],
    );
    let remote_root = std::fs::canonicalize(dir.path()).unwrap();
    let mut dap = spawn_dap(&main);
    dap.start(json!({ "localRoot": "C:\\Proj\\", "remoteRoot": remote_root }));
    let client = Path::new("c:\\PROJ\\main.mjs");
    let set = dap.set_breakpoints(client, &[2]);
    assert_eq!(set[0]["verified"], false, "{set:?}");
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    assert_eq!(top_source(&mut dap)["path"], "c:\\PROJ\\main.mjs");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.event("stopped")["reason"], "debugger statement");
    assert_eq!(top_source(&mut dap)["path"], "C:\\Proj\\dep.mjs");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn console_group_collapsed_starts_a_collapsed_group() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "console.groupCollapsed('details');",
        "console.log('inside');",
        "console.groupEnd();",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("terminated");
    let outputs: Vec<(Value, Value)> = seen
        .iter()
        .filter(|m| m["event"] == "output")
        .map(|m| (m["body"]["output"].clone(), m["body"]["group"].clone()))
        .collect();
    assert_eq!(
        outputs,
        [
            (json!("details\n"), json!("startCollapsed")),
            (json!("inside\n"), Value::Null),
            (json!(""), json!("end")),
        ]
    );
}
