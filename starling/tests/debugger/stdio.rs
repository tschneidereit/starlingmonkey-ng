// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Sessions over stdio.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use serve_test_support::dap::{values, Dap};
use serve_test_support::debuggee::{write_script, INSPECT, LOOP};
use serve_test_support::scenarios;

use super::{native, spawn_dap, spawn_dap_with_args};

#[test]
fn session_runs_the_script_after_configuration_and_reports_its_exit() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["console.log('hello');", "console.warn('careful');"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("terminated");
    let category = |output: &str| {
        seen.iter()
            .find(|m| m["event"] == "output" && m["body"]["output"] == output)
            .map(|m| m["body"]["category"].clone())
    };
    assert_eq!(category("hello\n"), Some(json!("stdout")), "{seen:?}");
    assert_eq!(
        category("Warn: careful\n"),
        Some(json!("stderr")),
        "{seen:?}"
    );
    let exited = seen.iter().find(|m| m["event"] == "exited");
    assert_eq!(
        exited.map(|m| m["body"]["exitCode"].clone()),
        Some(json!(0))
    );
    dap.close_sending();
    assert!(dap.wait_for_exit().success());
}

#[test]
fn threads_lists_one_javascript_thread() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["1;"]);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    let threads = dap.request("threads", json!({}));
    assert_eq!(
        threads["threads"],
        json!([{ "id": 1, "name": "JavaScript" }])
    );
    dap.request("configurationDone", json!({}));
    dap.run_to_end();
}

#[test]
fn launch_starts_a_session_like_attach() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('launched');"]);
    let mut dap = spawn_dap(&script);
    dap.request("initialize", json!({ "adapterID": "starling" }));
    dap.request("launch", json!({}));
    dap.event("initialized");
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.run_to_end().output, "launched\n");
}

#[test]
fn initialized_follows_the_attach_response() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["1;"]);
    let mut dap = spawn_dap(&script);
    dap.request("initialize", json!({ "adapterID": "starling" }));
    let attach = dap.send_request("attach", json!({}));
    let seen = dap.events_until("initialized");
    assert!(
        seen.iter()
            .any(|m| m["type"] == "response" && m["request_seq"] == attach),
        "`initialized` preceded the `attach` response: {seen:?}"
    );
    dap.request("configurationDone", json!({}));
    dap.run_to_end();
}

#[test]
fn unhandled_rejections_are_reported_as_output() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["Promise.reject(new Error('rejected-late'));"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let finished = dap.run_to_end();
    assert_eq!(
        finished.output.matches("rejected-late").count(),
        1,
        "{}",
        finished.output
    );
}

#[test]
fn exceptions_in_event_listeners_are_reported_as_output_once() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &[
            "const t = new EventTarget();",
            "t.addEventListener('x', () => { throw new Error('boom'); });",
            "t.dispatchEvent(new Event('x'));",
        ],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("terminated");
    let reports: Vec<_> = seen
        .iter()
        .filter(|m| m["event"] == "output")
        .filter(|m| {
            m["body"]["output"]
                .as_str()
                .is_some_and(|output| output.contains("boom"))
        })
        .collect();
    assert_eq!(reports.len(), 1, "{seen:?}");
    assert_eq!(reports[0]["body"]["category"], "stderr", "{seen:?}");
    assert!(
        reports[0]["body"]["output"]
            .as_str()
            .unwrap()
            .contains("[event listener] Uncaught exception: boom"),
        "{seen:?}"
    );
}

#[test]
fn top_level_throw_is_reported_before_exit() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["throw new Error('boom');"]);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let finished = dap.run_to_end();
    assert!(finished.output.contains("boom"), "{}", finished.output);
    assert_eq!(finished.exit_code, Some(1));
    assert_eq!(finished.status.code(), Some(1));
}

#[test]
fn breakpoint_stops_each_time_its_line_runs() {
    scenarios::breakpoint_stops_each_time_its_line_runs(&native());
}

#[test]
fn breakpoint_on_a_line_without_code_moves_to_the_next_line_with_code() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["// comment", "", "console.log('a');"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.set_breakpoints(&script, &[1]);
    dap.request("configurationDone", json!({}));
    let bound = dap.event("breakpoint");
    assert_eq!(bound["breakpoint"]["line"], 3);
    dap.event("stopped");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "a\n");
}

#[test]
fn breakpoint_in_a_dynamically_imported_module_binds_when_it_loads() {
    let dir = tempfile::tempdir().unwrap();
    let dep = write_script(
        dir.path(),
        "dep.mjs",
        &["export function f() {", "  return 42;", "}"],
    );
    let main = write_script(
        dir.path(),
        "main.mjs",
        &[
            "const { f } = await import('./dep.mjs');",
            "console.log(f());",
        ],
    );
    let mut dap = spawn_dap(&main);
    dap.start(json!({}));
    dap.set_breakpoints(&dep, &[2]);
    dap.request("configurationDone", json!({}));
    let bound = dap.event("breakpoint");
    assert_eq!(bound["breakpoint"]["verified"], true);
    assert_eq!(bound["breakpoint"]["line"], 2);
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    loop {
        let event = dap.event("loadedSource");
        if event["source"]["name"] == "dep.mjs" {
            assert_eq!(event["reason"], "new");
            break;
        }
    }
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "42\n");
}

#[test]
fn console_output_before_a_breakpoint_arrives_before_the_stop() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["console.log('before');", "console.log('after');"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.set_breakpoints(&script, &[2]);
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("stopped");
    let before = seen
        .iter()
        .position(|m| m["event"] == "output" && m["body"]["output"] == "before\n");
    assert!(
        before.is_some(),
        "`before` did not precede the stop: {seen:?}"
    );
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn closing_both_pipes_while_paused_exits_with_code_0() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &[
            "debugger;",
            "setTimeout(() => { console.log('a'); Promise.reject(new Error('r1')); }, 100);",
            "setTimeout(() => Promise.reject(new Error('r2')), 200);",
            "setTimeout(() => Promise.reject(new Error('r3')), 300);",
            "setTimeout(() => Promise.reject(new Error('r4')), 400);",
        ],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    dap.stop_reading();
    dap.close_sending();
    assert_eq!(dap.wait_for_exit().code(), Some(0));
}

#[test]
fn terminate_request_ends_the_process() {
    scenarios::terminate_request_ends_the_process(&native());
}

#[test]
fn breakpoint_set_while_running_applies_to_a_later_callback() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["setInterval(() => {", "  console.log('fired');", "}, 50);"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let breakpoints = dap.set_breakpoints(&script, &[2]);
    assert_eq!(breakpoints[0]["verified"], true);
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    assert_eq!(dap.top_frame().1, 2);
    dap.request("continue", json!({ "threadId": 1 }));
    dap.wait_for_output("fired\n");
    dap.request("disconnect", json!({ "terminateDebuggee": true }));
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

#[test]
fn disconnect_before_configuration_lets_the_script_run() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('ran');"]);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("disconnect", json!({}));
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "ran\n");
    assert!(finished.status.success());
}

#[test]
fn closing_the_connection_after_disconnect_does_not_send_another_response() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["setTimeout(() => console.log('late'), 1000);"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.request("disconnect", json!({}));
    dap.request("disconnect", json!({}));
    dap.close_sending();
    let seen = dap.events_until("terminated");
    assert!(
        !seen.iter().any(|m| m["type"] == "response"),
        "unexpected response: {seen:?}"
    );
    assert!(dap.wait_for_exit().success());
}

#[test]
fn stack_trace_names_frames_and_positions() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), INSPECT, 3);
    let trace = dap.request("stackTrace", json!({ "threadId": 1 }));
    let frames = trace["stackFrames"].as_array().unwrap();
    assert_eq!(frames[0]["name"], "add");
    assert_eq!(frames[0]["line"], 3);
    assert!(frames[0]["source"]["path"]
        .as_str()
        .unwrap()
        .ends_with("main.mjs"));
    assert_eq!(frames[1]["line"], 6);
    assert_eq!(trace["totalFrames"], frames.len());
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn stack_trace_of_a_deep_stop_lists_every_frame_quickly() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "function r(n) {",
        "  if (n === 0) {",
        "    debugger;",
        "    return;",
        "  }",
        "  r(n - 1);",
        "}",
        "r(4000);",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let started = Instant::now();
    let trace = dap.request("stackTrace", json!({ "threadId": 1, "levels": 1 }));
    let elapsed = started.elapsed();
    // 4001 calls of `r` and the module's frame.
    assert_eq!(trace["totalFrames"], 4002);
    assert_eq!(trace["stackFrames"][0]["line"], 3);
    assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn local_scope_lists_parameters_and_locals() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), INSPECT, 3);
    let frames = dap.frame_ids();
    let scopes = dap.request("scopes", json!({ "frameId": frames[0] }));
    assert_eq!(scopes["scopes"][0]["name"], "Local");
    let reference = scopes["scopes"][0]["variablesReference"].clone();
    let locals = values(&dap.request("variables", json!({ "variablesReference": reference })));
    for expected in [("a", "1"), ("b", "41"), ("sum", "42")] {
        assert!(
            locals.contains(&(expected.0.to_string(), expected.1.to_string())),
            "{locals:?}"
        );
    }
    let last = scopes["scopes"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last["name"], "Global");
    assert_eq!(last["expensive"], true);

    // The caller is the module, whose first scope contains `point`.
    let caller = dap.request("scopes", json!({ "frameId": frames[1] }));
    let reference = caller["scopes"][0]["variablesReference"].clone();
    let module = values(&dap.request("variables", json!({ "variablesReference": reference })));
    assert!(
        module.iter().any(|(name, _)| name == "point"),
        "{caller} {module:?}"
    );
    let x = dap.request(
        "evaluate",
        json!({ "expression": "point.x", "context": "watch", "frameId": frames[1] }),
    );
    assert_eq!(x["result"], "1");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "42\n");
}

#[test]
fn objects_expand_into_their_properties() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), INSPECT, 3);
    let point = dap.request(
        "evaluate",
        json!({ "expression": "point", "context": "watch" }),
    );
    assert_eq!(point["result"], "{…}");
    let properties = dap.request(
        "variables",
        json!({ "variablesReference": point["variablesReference"] }),
    );
    let entries = values(&properties);
    assert!(entries.contains(&("x".into(), "1".into())), "{entries:?}");
    assert!(
        entries.contains(&("y".into(), "Array(2)".into())),
        "{entries:?}"
    );
    let y = properties["variables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "y")
        .unwrap()["variablesReference"]
        .clone();
    let elements = values(&dap.request("variables", json!({ "variablesReference": y })));
    assert!(elements.contains(&("0".into(), "2".into())), "{elements:?}");
    assert!(
        elements.contains(&("length".into(), "2".into())),
        "{elements:?}"
    );
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn set_variable_changes_what_the_script_sees() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), INSPECT, 3);
    let trace = dap.request("stackTrace", json!({ "threadId": 1 }));
    let scopes = dap.request(
        "scopes",
        json!({ "frameId": trace["stackFrames"][0]["id"] }),
    );
    let local = scopes["scopes"][0]["variablesReference"].clone();
    let set = dap.request(
        "setVariable",
        json!({ "variablesReference": local, "name": "sum", "value": "100" }),
    );
    assert_eq!(set["value"], "100");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "100\n");
}

#[test]
fn evaluate_reports_thrown_exceptions() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), INSPECT, 3);
    let seq = dap.send_request(
        "evaluate",
        json!({ "expression": "nope.x", "context": "repl" }),
    );
    let failed = dap.response(seq);
    assert_eq!(failed["success"], false);
    assert!(
        failed["message"].as_str().unwrap().contains("not defined"),
        "{failed}"
    );
    assert_eq!(dap.evaluate("sum")["result"], "42");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn evaluate_while_running_can_use_timers() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["setTimeout(() => console.log('late'), 2000);"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let result = dap.evaluate("setTimeout(() => console.log('from eval'), 0); 1 + 1");
    assert_eq!(result["result"], "2");
    let output = dap.run_to_end().output;
    assert!(
        output.contains("from eval\n") && output.contains("late\n"),
        "{output}"
    );
}

#[test]
fn set_variable_on_a_const_reports_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "function f() {",
        "  const fixed = 1;",
        "  return fixed;",
        "}",
        "console.log(f());",
    ];
    let mut dap = stopped_at(dir.path(), &lines, 3);
    let trace = dap.request("stackTrace", json!({ "threadId": 1 }));
    let scopes = dap.request(
        "scopes",
        json!({ "frameId": trace["stackFrames"][0]["id"] }),
    );
    let local = scopes["scopes"][0]["variablesReference"].clone();
    let seq = dap.send_request(
        "setVariable",
        json!({ "variablesReference": local, "name": "fixed", "value": "2" }),
    );
    let failed = dap.response(seq);
    assert_eq!(failed["success"], false);
    assert!(
        failed["message"].as_str().unwrap().contains("const"),
        "{failed}"
    );
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "1\n");
}

/// `outer` calls `inner` on line 5.
const STEPS: &[&str] = &[
    "function inner() {",
    "  return 1;",
    "}",
    "function outer() {",
    "  const v = inner();",
    "  return v + 1;",
    "}",
    "console.log(outer());",
];

/// Start a session on `lines`, stopped at a breakpoint on `line`.
pub(super) fn stopped_at(dir: &Path, lines: &[&str], line: u32) -> Dap {
    scenarios::stopped_at(&native(), dir, lines, line)
}

/// Send `command` and return the `stopped` event it leads to.
pub(super) fn step(dap: &mut Dap, command: &str) -> Value {
    dap.request(command, json!({ "threadId": 1 }));
    dap.event("stopped")
}

#[test]
fn next_moves_to_the_next_line() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), STEPS, 5);
    assert_eq!(step(&mut dap, "next")["reason"], "step");
    assert_eq!(dap.top_frame(), ("outer".to_string(), 6));
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "2\n");
}

#[test]
fn step_in_enters_the_called_function() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), STEPS, 5);
    step(&mut dap, "stepIn");
    assert_eq!(dap.top_frame().0, "inner");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn next_steps_over_await() {
    scenarios::next_steps_over_await(&native());
}

#[test]
fn pause_request_stops_the_next_callback() {
    scenarios::pause_request_stops_the_next_callback(&native());
}

#[test]
fn continue_while_running_does_not_end_the_next_stop() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &[
            "const keepAlive = setTimeout(() => {}, 600000);",
            "globalThis.go = () => {",
            "  clearTimeout(keepAlive);",
            "  debugger;",
            "  console.log('after');",
            "};",
            "console.log('ready');",
        ],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.wait_for_output("ready\n");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.evaluate("setTimeout(go, 0)");
    assert_eq!(dap.event("stopped")["reason"], "debugger statement");
    assert_eq!(dap.top_frame().1, 4);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "after\n");
}

#[test]
fn pause_request_stops_a_loop_that_calls_no_function() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["let n = 0;", "console.log('looping');", "while (true) n++;"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.wait_for_output("looping\n");
    dap.request("pause", json!({ "threadId": 1 }));
    assert_eq!(dap.event("stopped")["reason"], "pause");
    assert_eq!(dap.top_frame().1, 3);
    dap.request("terminate", json!({}));
    assert_eq!(dap.event("exited")["exitCode"], 0);
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

#[test]
fn evaluate_before_configuration_runs_with_an_event_loop_and_drains_microtasks() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('content');"]);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    let evaluated = dap
        .evaluate("setTimeout(() => {}, 10); Promise.resolve().then(() => console.log('job')); 1");
    assert_eq!(evaluated["result"], "1");
    dap.wait_for_output("job\n");
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.run_to_end().output, "content\n");
}

#[test]
fn microtasks_do_not_run_during_a_pause_and_jobs_queued_by_evaluate_run_after_resume() {
    scenarios::microtasks_do_not_run_during_a_pause_and_jobs_queued_by_evaluate_run_after_resume(
        &native(),
    );
}

#[test]
fn jobs_queued_by_evaluate_while_paused_in_a_job_run_after_resume() {
    scenarios::jobs_queued_by_evaluate_while_paused_in_a_job_run_after_resume(&native());
}

#[test]
fn stop_on_entry_stops_before_the_first_line() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('first');"]);
    let mut dap = spawn_dap(&script);
    dap.start(json!({ "stopOnEntry": true }));
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "entry");
    assert_eq!(dap.top_frame().1, 1);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "first\n");
}

#[test]
fn source_request_returns_text_for_sources_without_a_path() {
    let mut dap = spawn_dap_with_args(&["-e", "debugger;"]);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let trace = dap.request("stackTrace", json!({ "threadId": 1 }));
    let source = trace["stackFrames"][0]["source"].clone();
    assert!(source.get("path").is_none(), "{source}");
    let reference = source["sourceReference"].as_i64().unwrap();
    assert!(reference > 0);
    let text = dap.request("source", json!({ "sourceReference": reference }));
    assert_eq!(text["content"], "debugger;");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn loaded_sources_lists_imported_modules_and_not_evaluated_code() {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "dep.mjs", &["export const v = 7;"]);
    let main = write_script(
        dir.path(),
        "main.mjs",
        &["import { v } from './dep.mjs';", "console.log(v);"],
    );
    let mut dap = spawn_dap(&main);
    dap.start(json!({}));
    dap.set_breakpoints(&main, &[2]);
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    dap.evaluate("v + 1");
    let loaded = dap.request("loadedSources", json!({}));
    let names: Vec<&str> = loaded["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"main.mjs") && names.contains(&"dep.mjs"),
        "{names:?}"
    );
    // `Debugger.Frame.eval` names the code it compiles "debugger eval code".
    assert!(!names.contains(&"debugger eval code"), "{names:?}");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn breakpoint_binds_in_an_entry_script_given_by_a_relative_path() {
    scenarios::breakpoint_binds_in_an_entry_script_given_by_a_relative_path(&native());
}

#[test]
fn remote_root_maps_client_paths() {
    scenarios::remote_root_maps_client_paths(&native());
}

#[test]
fn process_exit_ends_the_session_with_its_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.js",
        &["console.log('done');", "process.exit(3);"],
    );
    let mut dap = spawn_dap_with_args(&["--node-compat", script.to_str().unwrap()]);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "done\n");
    assert_eq!(finished.exit_code, Some(3));
    assert_eq!(finished.status.code(), Some(3));
}

/// With `--node-compat`, `console.warn` and `console.error` messages have no level prefix, as on
/// stderr.
#[test]
fn node_compat_console_output_has_no_level_prefixes() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.js",
        &["console.warn('careful');", "console.error('failed');"],
    );
    let mut dap = spawn_dap_with_args(&["--node-compat", script.to_str().unwrap()]);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.run_to_end().output, "careful\nfailed\n");
}

#[test]
fn exited_reports_process_exit_code() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", &["process.exitCode = 4;"]);
    let mut dap = spawn_dap_with_args(&["--node-compat", script.to_str().unwrap()]);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let finished = dap.run_to_end();
    assert_eq!(finished.exit_code, Some(4));
    assert_eq!(finished.status.code(), Some(4));
}

#[test]
fn a_child_process_holding_the_captured_stdio_does_not_delay_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.js",
        &[
            "const { spawn } = require('node:child_process');",
            "spawn('sh', ['-c', 'sleep 60'], { stdio: 'inherit', detached: true }).unref();",
            "console.log('spawned');",
        ],
    );
    let mut dap = spawn_dap_with_args(&["--node-compat", script.to_str().unwrap()]);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let start = std::time::Instant::now();
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "spawned\n");
    assert!(
        start.elapsed() < std::time::Duration::from_secs(30),
        "{:?}",
        start.elapsed()
    );
}

/// The variable named `name` in the body of a `variables` response.
pub(super) fn variable<'a>(variables: &'a Value, name: &str) -> &'a Value {
    variables["variables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == name)
        .unwrap_or_else(|| panic!("no variable `{name}` in {variables}"))
}

/// The `variables` of `reference`, with `arguments` added to the request.
pub(super) fn variables_of(dap: &mut Dap, reference: &Value, arguments: Value) -> Value {
    let mut request = json!({ "variablesReference": reference });
    request
        .as_object_mut()
        .unwrap()
        .extend(arguments.as_object().unwrap().clone());
    dap.request("variables", request)
}

#[test]
fn next_at_the_end_of_a_timer_callback_stops_in_the_next_callback() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "setTimeout(() => {",
        "  console.log('a');",
        "}, 0);",
        "setTimeout(() => {",
        "  console.log('b');",
        "}, 0);",
    ];
    let mut dap = stopped_at(dir.path(), &lines, 2);
    let mut line = 2;
    for _ in 0..4 {
        step(&mut dap, "next");
        line = dap.top_frame().1;
        if line >= 4 {
            break;
        }
    }
    assert!((4..=5).contains(&line), "stopped on line {line}");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "a\nb\n");
}

#[test]
fn hover_evaluation_stops_before_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), INSPECT, 3);
    let frame = dap.frame_ids()[0].clone();
    let hover = |dap: &mut Dap, expression: &str| {
        let seq = dap.send_request(
            "evaluate",
            json!({ "expression": expression, "context": "hover", "frameId": frame }),
        );
        dap.response(seq)
    };
    assert_eq!(hover(&mut dap, "sum")["body"]["result"], "42");
    assert_eq!(hover(&mut dap, "point.x")["body"]["result"], "1");
    for expression in [
        "sum++",
        "point.x = 5",
        "point.y.push(4)",
        "console.log('hovered')",
    ] {
        let response = hover(&mut dap, expression);
        assert_eq!(response["success"], false, "{expression}: {response}");
    }
    assert_eq!(dap.evaluate("sum")["result"], "42");
    assert_eq!(dap.evaluate("point.x + point.y.length")["result"], "3");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "42\n");
}

#[test]
fn expanding_variables_calls_only_the_getter_that_is_expanded() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "let calls = 0;",
        "const obj = { get g() { calls++; return 7; } };",
        "const handler = { ownKeys() { calls++; return []; } };",
        "const proxy = new Proxy({ a: 1 }, handler);",
        "new Function('obj', 'proxy', 'with (obj) { debugger; }')(obj, proxy);",
        "console.log(calls);",
    ];
    let script = write_script(dir.path(), "main.js", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let frame = dap.frame_ids()[0].clone();
    let scopes = dap.request("scopes", json!({ "frameId": frame }));
    assert_eq!(scopes["scopes"][0]["name"], "Local");
    let local = variables_of(
        &mut dap,
        &scopes["scopes"][0]["variablesReference"],
        json!({}),
    );
    assert_eq!(
        variable(&local, "g")["presentationHint"]["lazy"],
        true,
        "{local}"
    );
    let proxy = variables_of(
        &mut dap,
        &variable(&local, "proxy")["variablesReference"],
        json!({}),
    );
    assert_eq!(variable(&proxy, "[[Target]]")["value"], "{…}");
    assert_eq!(variable(&proxy, "[[Handler]]")["value"], "{…}");
    let obj = variables_of(
        &mut dap,
        &variable(&local, "obj")["variablesReference"],
        json!({}),
    );
    let getter = variable(&obj, "g").clone();
    assert_eq!(getter["presentationHint"]["lazy"], true, "{getter}");
    let global = scopes["scopes"].as_array().unwrap().last().unwrap().clone();
    variables_of(&mut dap, &global["variablesReference"], json!({}));
    let value = variables_of(&mut dap, &getter["variablesReference"], json!({}));
    assert_eq!(values(&value), [("g".to_string(), "7".to_string())]);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "1\n");
}

#[test]
fn arrays_and_typed_arrays_are_paged() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const bytes = new Uint8Array(100000);",
        "bytes[12] = 7;",
        "const list = [1, 2, 3];",
        "debugger;",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let bytes = dap.evaluate("bytes");
    assert_eq!(bytes["indexedVariables"], 100000, "{bytes}");
    let page = variables_of(
        &mut dap,
        &bytes["variablesReference"],
        json!({ "filter": "indexed", "start": 10, "count": 5 }),
    );
    assert_eq!(
        values(&page),
        [
            ("10", "0"),
            ("11", "0"),
            ("12", "7"),
            ("13", "0"),
            ("14", "0")
        ]
        .map(|(name, value)| (name.to_string(), value.to_string()))
    );
    let named = variables_of(
        &mut dap,
        &bytes["variablesReference"],
        json!({ "filter": "named" }),
    );
    let names: Vec<_> = values(&named).into_iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["[[Prototype]]"]);
    assert_eq!(bytes["namedVariables"], 1, "{bytes}");
    let list = dap.evaluate("list");
    assert_eq!(list["indexedVariables"], 3, "{list}");
    assert_eq!(list["namedVariables"], 2, "{list}");
    let named = variables_of(
        &mut dap,
        &list["variablesReference"],
        json!({ "filter": "named" }),
    );
    let names: Vec<_> = values(&named).into_iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["length", "[[Prototype]]"]);
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn zero_based_lines_and_columns_are_converted() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["const a = 1;", "console.log(a);"]);
    let mut dap = spawn_dap(&script);
    dap.request(
        "initialize",
        json!({ "adapterID": "starling", "linesStartAt1": false, "columnsStartAt1": false }),
    );
    dap.request("attach", json!({}));
    dap.event("initialized");
    let breakpoints = dap.set_breakpoints(&script, &[1]);
    dap.request("configurationDone", json!({}));
    let bound = dap.event("breakpoint");
    assert_eq!(bound["breakpoint"]["line"], 1, "{bound} {breakpoints:?}");
    assert_eq!(bound["breakpoint"]["column"], 0, "{bound}");
    dap.event("stopped");
    let trace = dap.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(trace["stackFrames"][0]["line"], 1);
    assert_eq!(trace["stackFrames"][0]["column"], 0);
    let locations = dap.request(
        "breakpointLocations",
        json!({ "source": { "path": script }, "line": 1 }),
    );
    let locations = locations["breakpoints"].as_array().unwrap();
    assert!(!locations.is_empty(), "{locations:?}");
    assert!(locations.iter().all(|l| l["line"] == 1), "{locations:?}");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "1\n");
}

/// The variables reference of the "Local" scope of the frame with id `frame_id`.
pub(super) fn local_scope(dap: &mut Dap, frame_id: &Value) -> Value {
    let scopes = dap.request("scopes", json!({ "frameId": frame_id }));
    assert_eq!(scopes["scopes"][0]["name"], "Local", "{scopes}");
    scopes["scopes"][0]["variablesReference"].clone()
}

/// The source of the innermost frame.
pub(super) fn top_source(dap: &mut Dap) -> Value {
    let trace = dap.request("stackTrace", json!({ "threadId": 1, "levels": 1 }));
    trace["stackFrames"][0]["source"].clone()
}

/// `g` yields on lines 2 and 3, and line 6 starts it.
const GENERATOR: &[&str] = &[
    "function* g() {",
    "  yield 1;",
    "  yield 2;",
    "}",
    "const it = g();",
    "it.next();",
    "console.log('a');",
    "console.log('b');",
];

#[test]
fn next_over_a_yield_stops_in_the_caller() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), GENERATOR, 2);
    step(&mut dap, "next");
    assert_eq!(dap.top_frame().1, 7);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "a\nb\n");
}

#[test]
fn stepping_through_a_generator_call_returns_to_the_caller() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), GENERATOR, 5);
    step(&mut dap, "stepIn");
    if dap.top_frame().0 == "g" {
        step(&mut dap, "next");
    }
    assert_eq!(dap.top_frame().1, 6);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "a\nb\n");
}

#[test]
fn breakpoints_moved_to_the_same_line_stop_once() {
    let dir = tempfile::tempdir().unwrap();
    let lines = ["const a = 1;", "const b = 2;", "", "console.log(a + b);"];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    let breakpoints = dap.set_breakpoints(&script, &[3, 4]);
    dap.request("configurationDone", json!({}));
    let stopped = dap.event("stopped");
    assert_eq!(dap.top_frame().1, 4);
    let mut hit: Vec<_> = stopped["hitBreakpointIds"].as_array().unwrap().clone();
    hit.sort_by_key(|id| id.as_i64());
    assert_eq!(
        hit,
        [breakpoints[0]["id"].clone(), breakpoints[1]["id"].clone()]
    );
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "3\n");
}

#[test]
fn a_step_onto_a_breakpoint_or_debugger_statement_stops_once() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "let a = 1;",
        "let b = 2;",
        "debugger;",
        "debugger;",
        "console.log(a + b);",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.set_breakpoints(&script, &[1, 2, 4]);
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    assert_eq!(dap.top_frame().1, 1);
    step(&mut dap, "next");
    assert_eq!(dap.top_frame().1, 2);
    step(&mut dap, "next");
    assert_eq!(dap.top_frame().1, 3);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    assert_eq!(dap.top_frame().1, 4);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "3\n");
}

#[test]
fn a_step_onto_a_breakpoint_in_a_loop_still_stops_in_later_iterations() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), LOOP, 3);
    for _ in 0..3 {
        step(&mut dap, "next");
        if dap.top_frame().1 == 3 {
            break;
        }
    }
    assert_eq!(dap.top_frame().1, 3);
    assert_eq!(dap.evaluate("i")["result"], "1");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    assert_eq!(dap.evaluate("i")["result"], "2");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "total 3\n");
}

#[test]
fn objects_from_a_hover_can_be_changed() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), INSPECT, 3);
    let frame = dap.frame_ids()[0].clone();
    let point = dap.request(
        "evaluate",
        json!({ "expression": "point", "context": "hover", "frameId": frame }),
    );
    let set = dap.request(
        "setVariable",
        json!({ "variablesReference": point["variablesReference"], "name": "x", "value": "({})" }),
    );
    assert_eq!(set["value"], "{…}", "{set}");
    assert_eq!(dap.evaluate("typeof point.x")["result"], "\"object\"");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn eval_and_function_frames_have_a_source_reference() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "for (const code of ['debugger; 1;', 'debugger; 2;']) eval(code);",
        "new Function('debugger; 3;')();",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    for expected in ["debugger; 1;", "debugger; 2;", "debugger; 3;"] {
        dap.event("stopped");
        let source = top_source(&mut dap);
        assert!(source.get("path").is_none(), "{source}");
        let reference = source["sourceReference"].as_i64().unwrap();
        assert!(reference > 0, "{source}");
        let text = dap.request("source", json!({ "sourceReference": reference }));
        assert!(
            text["content"].as_str().unwrap().contains(expected),
            "{text}"
        );
        dap.request("continue", json!({ "threadId": 1 }));
    }
    dap.run_to_end();
}

#[test]
fn variables_of_a_large_typed_array_are_limited_to_one_page() {
    let dir = tempfile::tempdir().unwrap();
    let lines = ["const big = new Uint8Array(20000000);", "debugger;"];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let big = dap.evaluate("big");
    assert_eq!(big["indexedVariables"], 20000000, "{big}");
    let reference = &big["variablesReference"];
    for arguments in [
        json!({ "filter": "indexed" }),
        json!({ "filter": "indexed", "count": 0 }),
        json!({ "filter": "indexed", "start": 5, "count": 10000000 }),
        json!({}),
    ] {
        let page = variables_of(&mut dap, reference, arguments.clone());
        let names: Vec<_> = values(&page).into_iter().map(|(name, _)| name).collect();
        // Without a filter, the page also lists `[[Prototype]]`.
        let elements = names
            .iter()
            .filter(|name| name.parse::<u32>().is_ok())
            .count();
        assert_eq!(elements, 1000, "{arguments}: {names:?}");
        let expected = if arguments.get("filter").is_some() {
            1000
        } else {
            1001
        };
        assert_eq!(names.len(), expected, "{arguments}: {names:?}");
    }
    let named = variables_of(&mut dap, reference, json!({ "filter": "named" }));
    let names: Vec<_> = values(&named).into_iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["[[Prototype]]"]);
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

/// The `[[Entries]]` variable of the object that `expression` evaluates to.
fn entries_of(dap: &mut Dap, expression: &str) -> Value {
    let object = dap.evaluate(expression);
    let properties = variables_of(dap, &object["variablesReference"], json!({}));
    variable(&properties, "[[Entries]]").clone()
}

/// The variables of the `[[Entries]]` of the object that `expression` evaluates to.
fn entry_variables(dap: &mut Dap, expression: &str) -> Value {
    let entries = entries_of(dap, expression);
    variables_of(dap, &entries["variablesReference"], json!({}))
}

/// The `name` → `value` pairs of `pairs` as owned strings.
fn owned(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

#[test]
fn maps_and_sets_list_their_entries() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const key = { id: 1 };",
        "const map = new Map([['a', 1], [key, 'object']]);",
        "const set = new Set([2, key]);",
        "const weakMap = new WeakMap([[key, 'weak']]);",
        "const weakSet = new WeakSet([key]);",
        "debugger;",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    for (expression, preview) in [
        ("map", "Map(2)"),
        ("set", "Set(2)"),
        ("weakMap", "WeakMap"),
        ("weakSet", "WeakSet"),
    ] {
        assert_eq!(dap.evaluate(expression)["result"], preview);
    }
    let entries = entries_of(&mut dap, "map");
    assert_eq!(entries["indexedVariables"], 2, "{entries}");
    let map = variables_of(&mut dap, &entries["variablesReference"], json!({}));
    assert_eq!(
        values(&map),
        owned(&[("0", "\"a\" => 1"), ("1", "{…} => \"object\"")])
    );
    let error = dap.failure(
        "setVariable",
        json!({ "variablesReference": entries["variablesReference"], "name": "0", "value": "1" }),
    );
    assert!(error.contains("Entries cannot be set"), "{error}");
    let entry = variables_of(
        &mut dap,
        &variable(&map, "1")["variablesReference"],
        json!({}),
    );
    assert_eq!(
        values(&entry),
        owned(&[("key", "{…}"), ("value", "\"object\"")])
    );
    let key = variables_of(
        &mut dap,
        &variable(&entry, "key")["variablesReference"],
        json!({}),
    );
    assert_eq!(variable(&key, "id")["value"], "1", "{key}");
    let set = entry_variables(&mut dap, "set");
    assert_eq!(values(&set), owned(&[("0", "2"), ("1", "{…}")]));
    let weak_map = entry_variables(&mut dap, "weakMap");
    assert_eq!(values(&weak_map), owned(&[("0", "{…} => \"weak\"")]));
    let weak_set = entry_variables(&mut dap, "weakSet");
    assert_eq!(values(&weak_set), owned(&[("0", "{…}")]));
    let key = variables_of(
        &mut dap,
        &variable(&weak_set, "0")["variablesReference"],
        json!({}),
    );
    assert_eq!(variable(&key, "id")["value"], "1", "{key}");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn listing_entries_does_not_call_overridden_builtins() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const key = {};",
        "const map = new Map([[1, 'one']]);",
        "const set = new Set(['s']);",
        "const weakMap = new WeakMap([[key, 2]]);",
        "const log = (name) => function () { console.log(name); };",
        "Object.getPrototypeOf(map.entries()).next = log('MapIterator next');",
        "Object.getPrototypeOf(set.values()).next = log('SetIterator next');",
        "Map.prototype.entries = log('entries');",
        "Set.prototype.values = log('values');",
        "WeakMap.prototype.get = log('get');",
        "Object.defineProperty(Map.prototype, 'size', { get: log('Map size') });",
        "Object.defineProperty(Set.prototype, 'size', { get: log('Set size') });",
        "debugger;",
        "console.log('done');",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    assert_eq!(dap.evaluate("map")["result"], "Map(1)");
    assert_eq!(dap.evaluate("set")["result"], "Set(1)");
    let map = entry_variables(&mut dap, "map");
    assert_eq!(values(&map), owned(&[("0", "1 => \"one\"")]));
    let set = entry_variables(&mut dap, "set");
    assert_eq!(values(&set), owned(&[("0", "\"s\"")]));
    let weak_map = entry_variables(&mut dap, "weakMap");
    assert_eq!(values(&weak_map), owned(&[("0", "{…} => 2")]));
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "done\n");
}

#[test]
fn map_entries_are_paged() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const big = new Map();",
        "for (let i = 0; i < 100000; i++) big.set(i, -i);",
        "debugger;",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let entries = entries_of(&mut dap, "big");
    assert_eq!(entries["indexedVariables"], 100000, "{entries}");
    let reference = &entries["variablesReference"];
    let page = variables_of(
        &mut dap,
        reference,
        json!({ "filter": "indexed", "start": 99997, "count": 5 }),
    );
    assert_eq!(
        values(&page),
        owned(&[
            ("99997", "99997 => -99997"),
            ("99998", "99998 => -99998"),
            ("99999", "99999 => -99999")
        ])
    );
    let first = variables_of(&mut dap, reference, json!({}));
    assert_eq!(first["variables"].as_array().unwrap().len(), 1000);
    let named = variables_of(&mut dap, reference, json!({ "filter": "named" }));
    assert_eq!(values(&named), owned(&[]));
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn set_variable_evaluates_the_value_in_the_frame_of_the_scope() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "function add(a, b) { return a + b; }",
        "function outer() { const x = 5; let y = 0; y = add(1, 2); return y; }",
        "console.log(outer());",
    ];
    let mut dap = stopped_at(dir.path(), &lines, 1);
    let caller = dap.frame_ids()[1].clone();
    let local = local_scope(&mut dap, &caller);
    let set = dap.request(
        "setVariable",
        json!({ "variablesReference": local, "name": "y", "value": "x * 2" }),
    );
    assert_eq!(set["value"], "10");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "3\n");
}

#[test]
fn set_variable_does_not_run_proxy_traps() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "let calls = 0;",
        "const handler = { ownKeys() { calls++; return []; }, has() { calls++; return false; } };",
        "const proxy = new Proxy({}, handler);",
        "new Function('proxy', 'let z = 0; with (proxy) { debugger; } return z;')(proxy);",
        "console.log(calls);",
    ];
    let script = write_script(dir.path(), "main.js", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let frame = dap.frame_ids()[0].clone();
    let local = local_scope(&mut dap, &frame);
    let set = dap.request(
        "setVariable",
        json!({ "variablesReference": local, "name": "z", "value": "1" }),
    );
    assert_eq!(set["value"], "1");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "0\n");
}

#[test]
fn a_getter_that_does_not_return_is_terminated() {
    let dir = tempfile::tempdir().unwrap();
    let lines = ["const o = { get g() { for (;;); } };", "debugger;"];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let o = dap.evaluate("o");
    let properties = variables_of(&mut dap, &o["variablesReference"], json!({}));
    let getter = variable(&properties, "g")["variablesReference"].clone();
    let started = std::time::Instant::now();
    let value = variables_of(&mut dap, &getter, json!({}));
    assert_eq!(variable(&value, "g")["value"], "<terminated>", "{value}");
    // The getter runs until its time limit of 100 ms ends it.
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(100),
        "{:?}",
        started.elapsed()
    );
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn references_from_an_earlier_stop_are_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), LOOP, 3);
    let frame = dap.frame_ids()[0].clone();
    let stale = local_scope(&mut dap, &frame);
    dap.request("continue", json!({ "threadId": 1 }));
    dap.event("stopped");
    let frame = dap.frame_ids()[0].clone();
    local_scope(&mut dap, &frame);
    let message = dap.failure("variables", json!({ "variablesReference": stale }));
    assert!(message.contains("Unknown variables reference"), "{message}");
    dap.request(
        "setBreakpoints",
        json!({ "source": { "path": dir.path().join("main.mjs") }, "breakpoints": [] }),
    );
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn an_invalid_breakpoint_line_leaves_the_other_breakpoints_working() {
    let dir = tempfile::tempdir().unwrap();
    let lines = ["const a = 1;", "", "console.log(a);"];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    let set = dap.request(
        "setBreakpoints",
        json!({ "source": { "path": script }, "breakpoints": [{ "line": -1 }, { "line": 1.5 }, { "line": 3 }] }),
    );
    assert_eq!(set["breakpoints"][0]["verified"], false, "{set}");
    assert_eq!(set["breakpoints"][1]["verified"], false, "{set}");
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    assert_eq!(dap.top_frame().1, 3);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "1\n");
}

#[test]
fn step_out_stops_in_the_caller_on_the_line_of_the_call() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), STEPS, 2);
    step(&mut dap, "stepOut");
    assert_eq!(dap.top_frame().0, "outer");
    step(&mut dap, "stepOut");
    assert_eq!(dap.top_frame().1, 8);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "2\n");
}

#[test]
fn step_in_stops_at_the_first_statement_of_the_function() {
    let dir = tempfile::tempdir().unwrap();
    let lines = ["async function f(a = 1) {", "  return a;", "}", "f();"];
    let mut dap = stopped_at(dir.path(), &lines, 4);
    step(&mut dap, "stepIn");
    assert_eq!(dap.top_frame(), ("f".to_string(), 2));
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn a_pending_pause_does_not_stop_in_an_evaluation() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &[
            "const keepAlive = setTimeout(() => {}, 600000);",
            "globalThis.late = () => {",
            "  clearTimeout(keepAlive);",
            "  console.log('late');",
            "};",
            "globalThis.add = (a, b) => a + b;",
            "console.log('ready');",
        ],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.wait_for_output("ready\n");
    // Give the script time to finish. A pause would stop at its end otherwise.
    std::thread::sleep(std::time::Duration::from_millis(100));
    dap.request("pause", json!({ "threadId": 1 }));
    assert_eq!(dap.evaluate("add(1, 1)")["result"], "2");
    dap.evaluate("setTimeout(late, 0)");
    assert_eq!(dap.event("stopped")["reason"], "pause");
    assert_eq!(dap.top_frame().1, 3);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "late\n");
}

#[test]
fn breakpoints_bind_to_the_client_path_with_the_longest_match() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["const a = 1;", "console.log(a);"]);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.set_breakpoints(Path::new("/main.mjs"), &[1]);
    dap.set_breakpoints(&script, &[2]);
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    assert_eq!(dap.top_frame().1, 2);
    assert_eq!(top_source(&mut dap)["path"], script.to_str().unwrap());
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "1\n");
}

#[test]
fn breakpoints_bind_in_client_paths_with_backslashes() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('ran');"]);
    let canonical = std::fs::canonicalize(&script).unwrap();
    let client = format!("C:{}", canonical.to_str().unwrap().replace('/', "\\"));
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.set_breakpoints(Path::new(&client), &[1]);
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    assert_eq!(top_source(&mut dap)["path"], client);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "ran\n");
}

#[test]
fn long_strings_are_shortened_except_for_the_clipboard() {
    let dir = tempfile::tempdir().unwrap();
    let lines = ["const s = 'x'.repeat(100000);", "debugger;"];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let shown = dap.evaluate("s")["result"].as_str().unwrap().to_string();
    assert_eq!(shown, format!("\"{}…\"", "x".repeat(10000)));
    let frame = dap.frame_ids()[0].clone();
    let copied = dap.request(
        "evaluate",
        json!({ "expression": "s", "context": "clipboard", "frameId": frame }),
    );
    assert_eq!(copied["result"].as_str().unwrap().len(), 100002);
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn removed_and_replaced_breakpoints_no_longer_stop() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "let n = 0;",
        "const timer = setInterval(() => {",
        "  n++;",
        "  console.log(`tick ${n}`);",
        "  if (n === 4) clearInterval(timer);",
        "}, 20);",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.set_breakpoints(&script, &[3]);
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    assert_eq!(dap.top_frame().1, 3);
    dap.set_breakpoints(&script, &[4]);
    dap.request("continue", json!({ "threadId": 1 }));
    dap.event("stopped");
    assert_eq!(dap.top_frame().1, 4);
    assert_eq!(dap.evaluate("n")["result"], "1");
    dap.set_breakpoints(&script, &[]);
    dap.request("continue", json!({ "threadId": 1 }));
    let seen = dap.events_until("terminated");
    assert!(!seen.iter().any(|m| m["event"] == "stopped"), "{seen:?}");
    dap.close_sending();
    assert!(dap.wait_for_exit().success());
}

#[test]
fn column_breakpoints_stop_at_their_column() {
    let dir = tempfile::tempdir().unwrap();
    let lines = ["const a = 1; const b = 2; console.log(a + b);"];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request(
        "setBreakpoints",
        json!({ "source": { "path": script }, "breakpoints": [{ "line": 1, "column": 27 }] }),
    );
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("breakpoint")["breakpoint"]["column"], 27);
    dap.event("stopped");
    let trace = dap.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(trace["stackFrames"][0]["column"], 27);
    assert_eq!(dap.evaluate("b")["result"], "2");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "3\n");
}

#[test]
fn breakpoints_move_at_most_20_lines() {
    let dir = tempfile::tempdir().unwrap();
    let mut lines = vec!["// comment"; 21];
    lines.push("console.log('ran');");
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    let breakpoints = dap.set_breakpoints(&script, &[1, 2]);
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("stopped");
    let bound: Vec<_> = seen
        .iter()
        .filter(|m| m["event"] == "breakpoint")
        .map(|m| {
            (
                m["body"]["breakpoint"]["id"].clone(),
                m["body"]["breakpoint"]["line"].clone(),
            )
        })
        .collect();
    assert_eq!(
        bound,
        [(breakpoints[1]["id"].clone(), json!(22))],
        "{seen:?}"
    );
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "ran\n");
}

#[test]
fn breakpoints_in_an_unknown_source_reference_are_unverified() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["1;"]);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    let set = dap.request(
        "setBreakpoints",
        json!({ "source": { "sourceReference": 1 }, "breakpoints": [{ "line": 1 }] }),
    );
    assert_eq!(set["breakpoints"][0]["verified"], false, "{set}");
    assert_eq!(
        set["breakpoints"][0]["message"], "Unknown source reference 1",
        "{set}"
    );
    dap.request("configurationDone", json!({}));
    dap.run_to_end();
}

#[test]
fn malformed_requests_fail_without_ending_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), INSPECT, 3);
    for (command, arguments) in [
        ("stackTrace", json!(null)),
        ("scopes", json!(null)),
        ("variables", json!({ "variablesReference": 9999 })),
        ("scopes", json!({ "frameId": 99 })),
        ("evaluate", json!({ "expression": "1", "frameId": 99 })),
        (
            "setVariable",
            json!({ "variablesReference": 9999, "name": "a", "value": "1" }),
        ),
        ("source", json!({ "sourceReference": 9999 })),
        ("setBreakpoints", json!(null)),
    ] {
        dap.failure(command, arguments);
    }
    let message = dap.failure("stepBack", json!({ "threadId": 1 }));
    assert!(
        message.contains("Unsupported request 'stepBack'"),
        "{message}"
    );
    dap.send_raw("{");
    dap.send_raw(r#"{"seq":1000,"type":"event","event":"stopped"}"#);
    let past_the_end = dap.set_breakpoints(&dir.path().join("main.mjs"), &[100]);
    assert_eq!(past_the_end[0]["verified"], false, "{past_the_end:?}");
    dap.request("continue", json!({ "threadId": 1 }));
    let seen = dap.events_until("terminated");
    assert!(!seen.iter().any(|m| m["event"] == "stopped"), "{seen:?}");
    let errors: Vec<&str> = seen
        .iter()
        .filter(|m| m["event"] == "output" && m["body"]["category"] == "important")
        .filter_map(|m| m["body"]["output"].as_str())
        .collect();
    assert!(
        matches!(errors[..], [error] if error.starts_with("Debug adapter error: a client message isn't JSON: ") && !error.contains('@')),
        "{errors:?}"
    );
    let output: String = seen
        .iter()
        .filter(|m| m["event"] == "output" && m["body"]["category"] == "stdout")
        .filter_map(|m| m["body"]["output"].as_str())
        .collect();
    assert_eq!(output, "42\n", "{seen:?}");
}

#[test]
fn set_variable_changes_object_properties_and_rejects_getter_values() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const o = { a: 1, get g() { return 2; } };",
        "debugger;",
        "console.log(o.a);",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let o = dap.evaluate("o")["variablesReference"].clone();
    let set = dap.request(
        "setVariable",
        json!({ "variablesReference": o, "name": "a", "value": "5" }),
    );
    assert_eq!(set["value"], "5");
    let properties = variables_of(&mut dap, &o, json!({}));
    let getter = variable(&properties, "g")["variablesReference"].clone();
    dap.failure(
        "setVariable",
        json!({ "variablesReference": getter, "name": "g", "value": "3" }),
    );
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "5\n");
}

#[test]
fn evaluate_and_stack_trace_select_frames() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), INSPECT, 3);
    let frames = dap.frame_ids();
    let typeof_sum = |dap: &mut Dap, frame_id: &Value| {
        dap.request(
            "evaluate",
            json!({ "expression": "typeof sum", "context": "watch", "frameId": frame_id }),
        )["result"]
            .clone()
    };
    assert_eq!(typeof_sum(&mut dap, &frames[0]), "\"number\"");
    assert_eq!(typeof_sum(&mut dap, &frames[1]), "\"undefined\"");
    let trace = dap.request("stackTrace", json!({ "threadId": 1, "startFrame": 1 }));
    assert_eq!(trace["stackFrames"][0]["id"], frames[1]);
    assert_eq!(trace["stackFrames"][0]["line"], 6);
    assert_eq!(trace["totalFrames"], 2);
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn hover_while_running_evaluates_in_the_global() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &[
            "globalThis.n = 41;",
            "console.log('set');",
            "setTimeout(() => {}, 1000);",
        ],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.wait_for_output("set\n");
    let hover = dap.request(
        "evaluate",
        json!({ "expression": "n + 1", "context": "hover" }),
    );
    assert_eq!(hover["result"], "42");
    dap.run_to_end();
}

#[test]
fn hover_evaluation_stops_after_its_time_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(dir.path(), INSPECT, 3);
    let frame = dap.frame_ids()[0].clone();
    let started = std::time::Instant::now();
    let message = dap.failure(
        "evaluate",
        json!({ "expression": "(() => { let i = 0; for (;;) i++; })()", "context": "hover", "frameId": frame }),
    );
    assert_eq!(message, "Evaluation stopped at its time limit of 100 ms");
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(100),
        "{:?}",
        started.elapsed()
    );
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "42\n");
}

#[test]
fn scopes_are_named_by_kind() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "function outer() {",
        "  const captured = 1;",
        "  return function inner() {",
        "    {",
        "      let block = 2;",
        "      debugger;",
        "      let later = 3;",
        "      return captured + block + later;",
        "    }",
        "  };",
        "}",
        "console.log(outer()());",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let frame = dap.frame_ids()[0].clone();
    let scopes = dap.request("scopes", json!({ "frameId": frame }));
    let names: Vec<_> = scopes["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        names,
        ["Local", "Closure (outer)", "Module", "Script", "Global"]
    );
    let closure = variables_of(
        &mut dap,
        &scopes["scopes"][1]["variablesReference"],
        json!({}),
    );
    assert_eq!(variable(&closure, "captured")["value"], "1");
    let local = variables_of(
        &mut dap,
        &scopes["scopes"][0]["variablesReference"],
        json!({}),
    );
    assert_eq!(variable(&local, "block")["value"], "2");
    assert_eq!(variable(&local, "later")["value"], "<uninitialized>");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "6\n");
}

#[test]
fn with_and_named_function_scopes_are_named_by_kind() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "new Function('o', 'with (o) { (function inner() { let local = 1; debugger; })(); }')({ prop: 2 });",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let frame = dap.frame_ids()[0].clone();
    let scopes = dap.request("scopes", json!({ "frameId": frame }));
    let names: Vec<_> = scopes["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        names,
        [
            "Local",
            "With Block",
            "Closure (anonymous)",
            "Script",
            "Global"
        ]
    );
    let with_block = variables_of(
        &mut dap,
        &scopes["scopes"][1]["variablesReference"],
        json!({}),
    );
    assert_eq!(variable(&with_block, "prop")["value"], "2");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn errors_throwing_getters_and_revoked_proxies_are_described() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const error = new TypeError('bad');",
        "const o = { get bad() { throw new Error('nope'); } };",
        "const revocable = Proxy.revocable({}, {});",
        "revocable.revoke();",
        "debugger;",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    assert_eq!(dap.evaluate("error")["result"], "TypeError: bad");
    let o = dap.evaluate("o")["variablesReference"].clone();
    let properties = variables_of(&mut dap, &o, json!({}));
    let getter = variable(&properties, "bad")["variablesReference"].clone();
    let value = variables_of(&mut dap, &getter, json!({}));
    assert_eq!(variable(&value, "bad")["value"], "Uncaught Error: nope");
    let revoked = dap.evaluate("revocable.proxy");
    assert_eq!(revoked["result"], "Proxy");
    let parts = variables_of(&mut dap, &revoked["variablesReference"], json!({}));
    assert_eq!(variable(&parts, "[[Target]]")["value"], "null");
    assert_eq!(variable(&parts, "[[Handler]]")["value"], "null");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn next_over_a_yield_in_an_async_generator_stops_in_the_consumer() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "async function* g() {",
        "  yield 1;",
        "  yield 2;",
        "}",
        "const it = g();",
        "await it.next();",
        "console.log('a');",
    ];
    let mut dap = stopped_at(dir.path(), &lines, 2);
    step(&mut dap, "next");
    assert_eq!(dap.top_frame(), ("(module)".to_string(), 7));
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "a\n");
}

#[test]
fn promises_dates_and_regexps_are_described_with_their_state() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "const fulfilled = Promise.resolve(7);",
        "const pending = new Promise(() => {});",
        "const date = new Date(0);",
        "const regexp = /a+b/gi;",
        "debugger;",
    ];
    let script = write_script(dir.path(), "main.mjs", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let fulfilled = dap.evaluate("fulfilled")["variablesReference"].clone();
    let state = variables_of(&mut dap, &fulfilled, json!({}));
    assert_eq!(
        variable(&state, "[[PromiseState]]")["value"],
        "\"fulfilled\""
    );
    assert_eq!(variable(&state, "[[PromiseResult]]")["value"], "7");
    let pending = dap.evaluate("pending")["variablesReference"].clone();
    let state = variables_of(&mut dap, &pending, json!({}));
    assert_eq!(variable(&state, "[[PromiseState]]")["value"], "\"pending\"");
    assert_eq!(dap.evaluate("date")["result"], "1970-01-01T00:00:00.000Z");
    assert_eq!(dap.evaluate("regexp")["result"], "/a+b/gi");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn next_over_a_throw_stops_in_the_catching_caller() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "function thrower() {",
        "  throw new Error('x');",
        "}",
        "try {",
        "  thrower();",
        "} catch {",
        "  console.log('caught');",
        "}",
    ];
    let mut dap = stopped_at(dir.path(), &lines, 2);
    step(&mut dap, "next");
    assert_eq!(dap.top_frame(), ("(module)".to_string(), 7));
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "caught\n");
}

/// Start a session for `lines` with the exception filters `filters`, and configure it.
pub(super) fn with_exception_filters(dir: &Path, lines: &[&str], filters: &[&str]) -> Dap {
    let script = write_script(dir, "main.mjs", lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("setExceptionBreakpoints", json!({ "filters": filters }));
    dap.request("configurationDone", json!({}));
    dap
}

#[test]
fn uncaught_exceptions_stop_where_they_are_thrown() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "function thrower() {",
        "  throw new TypeError('boom');",
        "}",
        "try { thrower(); } catch {}",
        "thrower();",
    ];
    let mut dap = with_exception_filters(dir.path(), &lines, &["uncaught"]);
    let stopped = dap.event("stopped");
    assert_eq!(stopped["reason"], "exception");
    assert_eq!(stopped["text"], "TypeError: boom");
    assert_eq!(dap.top_frame(), ("thrower".to_string(), 2));
    let frames = dap.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(frames["stackFrames"][1]["line"], 5);
    let info = dap.request("exceptionInfo", json!({ "threadId": 1 }));
    assert_eq!(info["exceptionId"], "TypeError");
    assert_eq!(info["description"], "TypeError: boom");
    assert_eq!(info["breakMode"], "unhandled");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().exit_code, Some(1));
}

#[test]
fn uncaught_exceptions_include_rejections_without_handlers() {
    scenarios::uncaught_exceptions_include_rejections_without_handlers(&native());
}

#[test]
fn all_exceptions_stop_once_where_they_are_thrown() {
    let dir = tempfile::tempdir().unwrap();
    let lines = [
        "function thrower() {",
        "  throw new Error('inner');",
        "}",
        "function middle() {",
        "  try {",
        "    thrower();",
        "  } finally {",
        "    console.log('finally');",
        "  }",
        "}",
        "try {",
        "  middle();",
        "} catch (e) {",
        "  console.log('caught', e.message);",
        "}",
    ];
    let mut dap = with_exception_filters(dir.path(), &lines, &["all"]);
    let stopped = dap.event("stopped");
    assert_eq!(stopped["reason"], "exception");
    assert_eq!(dap.top_frame(), ("thrower".to_string(), 2));
    let info = dap.request("exceptionInfo", json!({ "threadId": 1 }));
    assert_eq!(info["breakMode"], "always");
    dap.request("continue", json!({ "threadId": 1 }));
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "finally\ncaught inner\n");
}

#[test]
fn exceptions_in_evaluations_and_conditions_do_not_stop() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &[
            "function thrower() { throw new Error('x'); }",
            "for (let i = 0; i < 2; i++) {",
            "  console.log(i);",
            "}",
        ],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("setExceptionBreakpoints", json!({ "filters": ["all"] }));
    dap.request(
        "setBreakpoints",
        json!({
            "source": { "path": script },
            "breakpoints": [{ "line": 3, "condition": "i === 1 || thrower()" }],
        }),
    );
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("stopped");
    let stopped = seen.last().unwrap();
    assert_eq!(stopped["body"]["reason"], "breakpoint");
    let failure = seen
        .iter()
        .find(|m| m["event"] == "output" && m["body"]["category"] == "console")
        .expect("the condition's error");
    assert_eq!(
        failure["body"]["output"],
        "Breakpoint condition 'i === 1 || thrower()' threw Error: x\n"
    );
    assert_eq!(dap.evaluate("i")["result"], "1");
    let thrown = dap.failure(
        "evaluate",
        json!({ "expression": "thrower()", "context": "repl" }),
    );
    assert_eq!(thrown, "Uncaught Error: x");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

/// Set breakpoints with the properties in `breakpoints` in `script`, and return the response's
/// `breakpoints`.
pub(super) fn set_breakpoint_objects(dap: &mut Dap, script: &Path, breakpoints: Value) -> Value {
    dap.request(
        "setBreakpoints",
        json!({ "source": { "path": script }, "breakpoints": breakpoints }),
    )["breakpoints"]
        .clone()
}

/// Continue from `expected.len()` stops, and assert that `i` has the values in `expected` at them.
/// [`Dap::run_to_end`] times out if the script stops again.
pub(super) fn assert_values_of_i_at_stops(mut dap: Dap, expected: &[&str]) {
    let mut values = Vec::new();
    for _ in expected {
        dap.event("stopped");
        values.push(dap.evaluate("i")["result"].as_str().unwrap().to_string());
        dap.request("continue", json!({ "threadId": 1 }));
    }
    assert_eq!(values, expected);
    dap.run_to_end();
}

pub(super) const COUNTING_LOOP: [&str; 3] =
    ["for (let i = 0; i < 6; i++) {", "  console.log(i);", "}"];

#[test]
fn conditional_breakpoints_stop_when_the_condition_is_truthy() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &COUNTING_LOOP);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    set_breakpoint_objects(
        &mut dap,
        &script,
        json!([{ "line": 2, "condition": "i % 4 === 1 && 'yes'" }]),
    );
    dap.request("configurationDone", json!({}));
    assert_values_of_i_at_stops(dap, &["1", "5"]);
}

#[test]
fn hit_conditions_select_hits_by_count() {
    for (condition, expected) in [
        ("%2", &["1", "3", "5"][..]),
        ("3", &["2", "3", "4", "5"][..]),
        ("== 3", &["2"][..]),
        ("> 4", &["4", "5"][..]),
        ("<2", &["0"][..]),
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
fn hit_conditions_count_only_hits_whose_condition_is_truthy() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &COUNTING_LOOP);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    set_breakpoint_objects(
        &mut dap,
        &script,
        json!([{ "line": 2, "condition": "i % 2 === 0", "hitCondition": "2" }]),
    );
    dap.request("configurationDone", json!({}));
    assert_values_of_i_at_stops(dap, &["2", "4"]);
}

#[test]
fn invalid_hit_conditions_leave_the_breakpoint_unverified() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &COUNTING_LOOP);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    let breakpoints = set_breakpoint_objects(
        &mut dap,
        &script,
        json!([{ "line": 2, "hitCondition": "often" }, { "line": 2, "hitCondition": "%0" }]),
    );
    for breakpoint in breakpoints.as_array().unwrap() {
        assert_eq!(breakpoint["verified"], false, "{breakpoint}");
    }
    assert_eq!(breakpoints[0]["message"], "Invalid hit condition 'often'");
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.run_to_end().output, "0\n1\n2\n3\n4\n5\n");
}

#[test]
fn logpoints_log_their_message_at_their_position_without_stopping() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &[
            "const items = [{ name: 'a' }, { name: 'b' }];",
            "for (const item of items) {",
            "  void item;",
            "}",
        ],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    set_breakpoint_objects(
        &mut dap,
        &script,
        json!([{
            "line": 3,
            "logMessage": "{item.name} of {items.length}: {item} {{literal}} {missing}",
        }]),
    );
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("terminated");
    assert!(!seen.iter().any(|m| m["event"] == "stopped"), "{seen:?}");
    let logged: Vec<&Value> = seen
        .iter()
        .filter(|m| m["event"] == "output" && m["body"]["category"] == "console")
        .map(|m| &m["body"])
        .collect();
    assert_eq!(logged.len(), 2, "{seen:?}");
    assert_eq!(
        logged[0]["output"],
        "a of 2: {…} {literal} <ReferenceError: missing is not defined>\n"
    );
    assert_eq!(
        logged[1]["output"].as_str().unwrap().split(' ').next(),
        Some("b")
    );
    assert_eq!(logged[0]["line"], 3);
    assert_eq!(logged[0]["source"]["name"], "main.mjs");
}

#[test]
fn console_output_is_located_at_its_call_and_grouped() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &[
            "function report() {",
            "  console.warn('careful');",
            "}",
            "console.group('outer');",
            "report();",
            "console.groupEnd();",
        ],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("terminated");
    let outputs: Vec<&Value> = seen
        .iter()
        .filter(|m| m["event"] == "output")
        .map(|m| &m["body"])
        .collect();
    assert_eq!(outputs.len(), 3, "{outputs:?}");
    assert_eq!(outputs[0]["group"], "start");
    assert_eq!(outputs[0]["output"], "outer\n");
    assert_eq!(outputs[0]["line"], 4);
    assert_eq!(outputs[1]["output"], "Warn: careful\n");
    assert_eq!(outputs[1]["category"], "stderr");
    assert_eq!(outputs[1]["line"], 2);
    assert_eq!(outputs[1]["source"]["name"], "main.mjs");
    assert_eq!(outputs[2]["group"], "end");
    assert_eq!(outputs[2]["output"], "");
}

#[test]
fn breakpoints_bind_in_original_sources_of_inline_source_maps() {
    scenarios::breakpoints_bind_in_original_sources_of_inline_source_maps(&native());
}

#[test]
fn with_source_maps_false_the_generated_script_is_debugged() {
    scenarios::with_source_maps_false_the_generated_script_is_debugged(&native());
}

/// `MATH_MAPPINGS` maps each generated line with one segment, so every breakpoint position on
/// generated line 8 maps to the start of original line 6.
#[test]
fn a_breakpoint_in_an_original_source_stops_once_per_execution_of_its_line() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    let original = write_script(dir.path(), "src/math.ts", scenarios::MATH_TS);
    let comment = format!(
        "//# sourceMappingURL=data:application/json;base64,{}",
        scenarios::MATH_MAP_BASE64
    );
    let mut lines = scenarios::MATH_JS.to_vec();
    lines.push(&comment);
    let script = write_script(dir.path(), "main.js", &lines);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.set_breakpoints(&original, &[6]);
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    assert_eq!(dap.top_frame(), ("(module)".to_string(), 6));
    dap.request("continue", json!({ "threadId": 1 }));
    let seen = dap.events_until("terminated");
    assert!(!seen.iter().any(|m| m["event"] == "stopped"), "{seen:?}");
}

#[test]
fn external_source_maps_map_stops_steps_and_output_to_the_original_source() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::create_dir_all(dir.path().join("dist")).unwrap();
    let original = write_script(dir.path(), "src/math.ts", scenarios::MATH_TS);
    let mut lines = scenarios::MATH_JS.to_vec();
    lines.push("//# sourceMappingURL=main.js.map");
    let script = write_script(dir.path(), "dist/main.js", &lines);
    let map = json!({
        "version": 3,
        "sources": ["../src/math.ts"],
        "names": [],
        "mappings": scenarios::MATH_MAPPINGS,
    });
    std::fs::write(dir.path().join("dist/main.js.map"), map.to_string()).unwrap();
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    let locations = dap.request(
        "breakpointLocations",
        json!({ "source": { "path": original }, "line": 2 }),
    );
    assert_eq!(locations["breakpoints"], json!([]), "nothing is loaded yet");
    dap.set_breakpoints(&original, &[1]);
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("breakpoint")["breakpoint"]["line"], 2);
    dap.event("stopped");
    let trace = dap.request("stackTrace", json!({ "threadId": 1 }));
    let path = trace["stackFrames"][0]["source"]["path"].as_str().unwrap();
    assert!(path.ends_with("/src/math.ts"), "{path}");
    let locations = dap.request(
        "breakpointLocations",
        json!({ "source": { "path": original }, "line": 2 }),
    );
    assert_eq!(locations["breakpoints"][0]["line"], 2);
    let loaded = dap.request("loadedSources", json!({}));
    let names: Vec<&str> = loaded["sources"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|source| source["name"].as_str())
        .collect();
    assert!(
        names.contains(&"math.ts") && names.contains(&"main.js"),
        "{names:?}"
    );
    dap.request("stepOut", json!({ "threadId": 1 }));
    dap.event("stopped");
    assert_eq!(dap.top_frame(), ("(module)".to_string(), 7));
    dap.request("continue", json!({ "threadId": 1 }));
    let seen = dap.events_until("terminated");
    let output = seen
        .iter()
        .find(|m| m["event"] == "output" && m["body"]["output"] == "total 3\n")
        .expect("the console output");
    assert_eq!(output["body"]["line"], 7);
    assert_eq!(output["body"]["source"]["name"], "math.ts");
}

#[test]
fn original_sources_without_a_path_are_served_from_the_source_map() {
    let dir = tempfile::tempdir().unwrap();
    // The base64 encoding of a source map of these lines to `webpack:///math.ts`, which it embeds:
    // `function add(a: number, b: number): number {`, `  debugger;`, `  return a + b;`, `}`, ``,
    // `console.log(add(1, 2));`.
    let map = "eyJ2ZXJzaW9uIjozLCJzb3VyY2VzIjpbIndlYnBhY2s6Ly8vbWF0aC50cyJdLCJzb3VyY2VzQ29udGVudCI6WyJmdW5jdGlvbiBhZGQoYTogbnVtYmVyLCBiOiBudW1iZXIpOiBudW1iZXIge1xuICBkZWJ1Z2dlcjtcbiAgcmV0dXJuIGEgKyBiO1xufVxuXG5jb25zb2xlLmxvZyhhZGQoMSwgMikpO1xuIl0sIm5hbWVzIjpbXSwibWFwcGluZ3MiOiI7O0FBQUE7QUFDQTtBQUNBO0FBQ0E7QUFDQTtBQUNBIn0=";
    let comment = format!("//# sourceMappingURL=data:application/json;base64,{map}");
    let script = write_script(
        dir.path(),
        "main.js",
        &[
            "'use strict';",
            "// Compiled.",
            "function add(a, b) {",
            "  debugger;",
            "  return a + b;",
            "}",
            "",
            "console.log(add(1, 2));",
            &comment,
        ],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "debugger statement");
    let trace = dap.request("stackTrace", json!({ "threadId": 1 }));
    let top = &trace["stackFrames"][0];
    assert_eq!(top["line"], 2);
    assert_eq!(top["source"]["name"], "math.ts");
    assert!(top["source"].get("path").is_none(), "{top}");
    let content = dap.request(
        "source",
        json!({ "source": top["source"], "sourceReference": top["source"]["sourceReference"] }),
    );
    assert!(
        content["content"]
            .as_str()
            .unwrap()
            .starts_with("function add(a: number, b: number): number {\n  debugger;"),
        "{content}"
    );
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

#[test]
fn pause_and_terminate_stop_a_loop_that_logs() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["let n = 0;", "while (true) {", "  console.log(n++);", "}"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.wait_for_output("100\n");
    dap.request("pause", json!({ "threadId": 1 }));
    assert_eq!(dap.event("stopped")["reason"], "pause");
    let n: u64 = dap.evaluate("n")["result"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(n > 100, "{n}");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.wait_for_output(&format!("{}\n", n + 100));
    dap.request("terminate", json!({}));
    assert_eq!(dap.event("exited")["exitCode"], 0);
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}
