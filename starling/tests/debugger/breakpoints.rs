// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Line breakpoints in files and in sources without a path, function breakpoints, conditions,
//! hit conditions and logpoints.

use serde_json::{json, Value};
use serve_test_support::debuggee::write_script;

use super::spawn_dap;
use super::stdio::{assert_values_of_i_at_stops, set_breakpoint_objects, step, COUNTING_LOOP};

/// The `console` output events in `messages`, as `(output, line)`.
fn console_output(messages: &[Value]) -> Vec<(String, Value)> {
    messages
        .iter()
        .filter(|m| m["event"] == "output" && m["body"]["category"] == "console")
        .map(|m| {
            (
                m["body"]["output"].as_str().unwrap().to_string(),
                m["body"]["line"].clone(),
            )
        })
        .collect()
}

#[test]
fn a_step_onto_a_breakpoint_that_does_not_stop_stops_there_as_a_step() {
    for breakpoint in [
        json!({ "line": 3, "logMessage": "a is {a}" }),
        json!({ "line": 3, "condition": "false" }),
        json!({ "line": 3, "hitCondition": "5" }),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let lines = ["let a = 1;", "a++;", "a++;", "console.log(a);"];
        let script = write_script(dir.path(), "main.mjs", &lines);
        let mut dap = spawn_dap(&script);
        dap.start(json!({}));
        set_breakpoint_objects(&mut dap, &script, json!([{ "line": 2 }, breakpoint]));
        dap.request("configurationDone", json!({}));
        assert_eq!(dap.event("stopped")["reason"], "breakpoint");
        dap.request("next", json!({ "threadId": 1 }));
        let seen = dap.events_until("stopped");
        assert_eq!(
            seen.last().unwrap()["body"]["reason"],
            "step",
            "{breakpoint}"
        );
        assert_eq!(dap.top_frame().1, 3, "{breakpoint}");
        let logged = console_output(&seen);
        if breakpoint.get("logMessage").is_some() {
            assert_eq!(logged, [("a is 2\n".to_string(), json!(3))]);
        } else {
            assert!(logged.is_empty(), "{logged:?}");
        }
        dap.request("continue", json!({ "threadId": 1 }));
        let finished = dap.run_to_end();
        assert_eq!(finished.output, "3\n", "{breakpoint}");
    }
}

#[test]
fn breakpoints_of_a_file_are_not_set_in_code_compiled_from_strings_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const x = 1;",
        "const y = 2;",
        "eval('var a = 1;\\nvar b = 2;\\nglobalThis.r = a + b;');",
        "const f = new Function('const c = 3;\\nconst d = 4;\\nreturn c + d;');",
        "console.log(x + y + r + f());",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.set_breakpoints(&script, &[1, 2]);
    dap.request("configurationDone", json!({}));
    for line in [1, 2] {
        dap.event("stopped");
        assert_eq!(dap.top_frame(), ("(module)".to_string(), line));
        dap.request("continue", json!({ "threadId": 1 }));
    }
    assert_eq!(dap.run_to_end().output, "13\n");
}

#[test]
fn breakpoints_set_by_source_reference_stop_in_code_compiled_from_a_string() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const f = new Function('x', 'const y = x + 1;\\nreturn y * 2;');",
        "debugger;",
        "console.log(f(1));",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let loaded = dap.request("loadedSources", json!({}));
    let source = loaded["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|source| source["name"].as_str().unwrap().ends_with("> Function"))
        .unwrap_or_else(|| panic!("no `Function` source in {loaded}"))
        .clone();
    let reference = source["sourceReference"].clone();
    let text = dap.request("source", json!({ "sourceReference": reference }))["content"]
        .as_str()
        .unwrap()
        .to_string();
    let line = text
        .lines()
        .position(|line| line == "return y * 2;")
        .unwrap()
        + 1;
    let set = dap.request(
        "setBreakpoints",
        json!({ "source": { "sourceReference": reference }, "breakpoints": [{ "line": line }] }),
    );
    assert_eq!(set["breakpoints"][0]["verified"], true, "{set}");
    assert_eq!(set["breakpoints"][0]["line"], line, "{set}");
    dap.request("continue", json!({ "threadId": 1 }));
    let stopped = dap.event("stopped");
    assert_eq!(
        stopped["hitBreakpointIds"],
        json!([set["breakpoints"][0]["id"]])
    );
    let trace = dap.request("stackTrace", json!({ "threadId": 1, "levels": 1 }));
    assert_eq!(trace["stackFrames"][0]["line"], line);
    assert_eq!(
        trace["stackFrames"][0]["source"]["sourceReference"],
        reference
    );
    assert_eq!(dap.evaluate("y")["result"], "2");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "4\n");
}

#[test]
fn hit_counts_and_ids_are_kept_when_the_same_breakpoints_are_set_again() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &COUNTING_LOOP);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    let breakpoints = json!([{ "line": 2, "hitCondition": "3" }]);
    let first = set_breakpoint_objects(&mut dap, &script, breakpoints.clone());
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    assert_eq!(dap.evaluate("i")["result"], "2");
    let again = set_breakpoint_objects(&mut dap, &script, breakpoints);
    assert_eq!(again[0]["id"], first[0]["id"], "{again}");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.event("stopped");
    assert_eq!(dap.evaluate("i")["result"], "3");
    set_breakpoint_objects(&mut dap, &script, json!([]));
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn breakpoints_reached_by_an_evaluation_do_not_stop_count_hits_or_log() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "function double(n) {",
        "  return n * 2;",
        "}",
        "debugger;",
        "console.log(double(1));",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    set_breakpoint_objects(
        &mut dap,
        &script,
        json!([
            { "line": 2, "hitCondition": "== 1" },
            { "line": 2, "logMessage": "doubling {n}" },
        ]),
    );
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "debugger statement");
    assert_eq!(dap.evaluate("double(21)")["result"], "42");
    dap.request("continue", json!({ "threadId": 1 }));
    let seen = dap.events_until("stopped");
    assert_eq!(seen.last().unwrap()["body"]["reason"], "breakpoint");
    assert_eq!(dap.evaluate("n")["result"], "1");
    assert_eq!(
        console_output(&seen),
        [("doubling 1\n".to_string(), json!(2))]
    );
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "2\n");
}

#[test]
fn breakpoints_reached_while_a_condition_or_a_logpoint_runs_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "function helper() {",
        "  return true;",
        "}",
        "for (let i = 0; i < 2; i++) {",
        "  console.log(i);",
        "}",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    set_breakpoint_objects(
        &mut dap,
        &script,
        json!([
            { "line": 2 },
            { "line": 5, "condition": "helper() && i === 1" },
            { "line": 5, "logMessage": "helper returned {helper()}" },
        ]),
    );
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("stopped");
    assert_eq!(dap.top_frame().1, 5);
    assert_eq!(dap.evaluate("i")["result"], "1");
    let logged: Vec<String> = console_output(&seen)
        .into_iter()
        .map(|(output, _)| output)
        .collect();
    assert_eq!(logged, ["helper returned true\n", "helper returned true\n"]);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "1\n");
}

#[test]
fn exceptions_thrown_by_logpoint_expressions_do_not_stop() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["let a = 1;", "console.log(a);"]);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("setExceptionBreakpoints", json!({ "filters": ["all"] }));
    set_breakpoint_objects(
        &mut dap,
        &script,
        json!([{ "line": 2, "logMessage": "{missing}" }]),
    );
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("terminated");
    assert!(!seen.iter().any(|m| m["event"] == "stopped"), "{seen:?}");
    assert_eq!(
        console_output(&seen),
        [(
            "<ReferenceError: missing is not defined>\n".to_string(),
            json!(2)
        )]
    );
}

#[test]
fn logpoint_expressions_end_at_the_brace_that_balances_their_opening_brace() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["const v = 1;", "console.log(v);"]);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    set_breakpoint_objects(
        &mut dap,
        &script,
        json!([{ "line": 2, "logMessage": "{JSON.stringify({ v })} {'}'} {`${v}}`} {} {{v}}" }]),
    );
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("terminated");
    assert_eq!(
        console_output(&seen),
        [("{\"v\":1} } 1} {} {v}\n".to_string(), json!(2))]
    );
}

#[test]
fn a_condition_can_read_the_private_fields_of_this() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "class Counter {",
        "  #count = 0;",
        "  tick() {",
        "    this.#count++;",
        "  }",
        "}",
        "const counter = new Counter();",
        "for (let i = 0; i < 4; i++) counter.tick();",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    set_breakpoint_objects(
        &mut dap,
        &script,
        json!([{ "line": 4, "condition": "this.#count === 2" }]),
    );
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    assert_eq!(dap.evaluate("this.#count")["result"], "2");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn hit_condition_operators_compare_the_hit_count() {
    for (condition, expected) in [
        (">= 5", &["4", "5"][..]),
        ("<= 2", &["0", "1"][..]),
        ("= 2", &["1"][..]),
        ("=== 4", &["3"][..]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(dir.path(), "main.mjs", &COUNTING_LOOP);
        let mut dap = spawn_dap(&script);
        dap.start(json!({}));
        set_breakpoint_objects(
            &mut dap,
            &script,
            json!([{ "line": 2, "hitCondition": condition }]),
        );
        dap.request("configurationDone", json!({}));
        assert_values_of_i_at_stops(dap, expected);
    }
}

#[test]
fn a_condition_that_throws_counts_no_hit() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &COUNTING_LOOP);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    set_breakpoint_objects(
        &mut dap,
        &script,
        json!([{ "line": 2, "condition": "i < 2 ? missing : true", "hitCondition": "== 1" }]),
    );
    dap.request("configurationDone", json!({}));
    assert_values_of_i_at_stops(dap, &["2"]);
}

#[test]
fn function_breakpoints_stop_at_the_start_of_functions_with_their_name() {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "dep.mjs",
        &["export function later(n) {", "  return n + 1;", "}"],
    );
    let lines = [
        "function add(a, b) {",
        "  return a + b;",
        "}",
        "add(1, 2);",
        "add(2, 3);",
        "const { later } = await import('./dep.mjs');",
        "console.log(later(4));",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    let set = dap.request(
        "setFunctionBreakpoints",
        json!({ "breakpoints": [
            { "name": "add", "condition": "a > 1" },
            { "name": "later" },
            { "name": "missing" },
        ] }),
    );
    let breakpoints = set["breakpoints"].as_array().unwrap();
    assert_eq!(breakpoints.len(), 3, "{set}");
    assert_eq!(
        breakpoints[2]["message"], "No loaded function is named 'missing'",
        "{set}"
    );
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("stopped");
    let stopped = &seen.last().unwrap()["body"];
    assert_eq!(stopped["reason"], "function breakpoint", "{stopped}");
    assert_eq!(stopped["hitBreakpointIds"], json!([breakpoints[0]["id"]]));
    assert_eq!(dap.top_frame(), ("add".to_string(), 2));
    assert_eq!(dap.evaluate("a")["result"], "2");
    let bound = seen
        .iter()
        .find(|m| {
            m["event"] == "breakpoint" && m["body"]["breakpoint"]["id"] == breakpoints[0]["id"]
        })
        .expect("a `breakpoint` event for `add`");
    assert_eq!(bound["body"]["breakpoint"]["verified"], true);
    assert_eq!(bound["body"]["breakpoint"]["line"], 2);
    assert_eq!(bound["body"]["breakpoint"]["source"]["name"], "main.mjs");
    dap.request("continue", json!({ "threadId": 1 }));
    let stopped = dap.event("stopped");
    assert_eq!(stopped["hitBreakpointIds"], json!([breakpoints[1]["id"]]));
    assert_eq!(dap.top_frame(), ("later".to_string(), 2));
    dap.request("setFunctionBreakpoints", json!({ "breakpoints": [] }));
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "5\n");
}

#[test]
fn a_step_in_from_a_function_breakpoint_stops_in_the_called_function() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "function inner() {",
        "  return 1;",
        "}",
        "function outer() {",
        "  return inner();",
        "}",
        "console.log(outer());",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request(
        "setFunctionBreakpoints",
        json!({ "breakpoints": [{ "name": "outer" }] }),
    );
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    assert_eq!(dap.top_frame(), ("outer".to_string(), 5));
    step(&mut dap, "stepIn");
    assert_eq!(dap.top_frame(), ("inner".to_string(), 2));
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "1\n");
}

#[test]
fn debugger_statements_reached_by_an_evaluation_while_running_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const keepAlive = setTimeout(() => {}, 600000);",
        "globalThis.f = () => {",
        "  debugger;",
        "  return 1;",
        "};",
        "globalThis.stop = () => clearTimeout(keepAlive);",
        "console.log('ready');",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.wait_for_output("ready\n");
    assert_eq!(dap.evaluate("f()")["result"], "1");
    dap.evaluate("setTimeout(stop, 0)");
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "");
}
