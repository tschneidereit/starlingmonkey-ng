// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Debugger scenarios that run against both the native binary and the p3 component, given as a
//! [`Debuggee`].

use std::path::{Path, PathBuf};

use serde_json::json;

use crate::dap::Dap;
use crate::debuggee::{listening, refusing_port, write_script, Debuggee, Lines, AWAIT, LOOP};
use crate::{bind_local, start_upstream};

/// Start a session on `lines` in `dir/main.mjs`, stopped at a breakpoint on `line`.
pub fn stopped_at(debuggee: &Debuggee, dir: &Path, lines: &[&str], line: u32) -> Dap {
    let (mut dap, script) = session(debuggee, dir, lines);
    dap.set_breakpoints(&script, &[line]);
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    dap
}

/// Write `lines` to `dir/main.mjs`, start a session on it, and return the client and the path of
/// the script in the debuggee.
fn session(debuggee: &Debuggee, dir: &Path, lines: &[&str]) -> (Dap, PathBuf) {
    write_script(dir, "main.mjs", lines);
    let script = debuggee.path(dir, "main.mjs");
    let mut dap = debuggee.dap(dir, &[script.to_str().unwrap()]);
    dap.start(json!({}));
    (dap, script)
}

pub fn breakpoint_stops_each_time_its_line_runs(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    let (mut dap, script) = session(debuggee, dir.path(), LOOP);
    let breakpoints = dap.set_breakpoints(&script, &[3]);
    assert_eq!(
        breakpoints[0]["verified"], false,
        "the module is not loaded yet"
    );
    dap.request("configurationDone", json!({}));
    let bound = dap.event("breakpoint");
    assert_eq!(bound["breakpoint"]["verified"], true);
    assert_eq!(bound["breakpoint"]["line"], 3);
    for _ in 0..3 {
        let stopped = dap.event("stopped");
        assert_eq!(stopped["reason"], "breakpoint");
        assert_eq!(stopped["threadId"], 1);
        assert_eq!(stopped["hitBreakpointIds"], json!([breakpoints[0]["id"]]));
        dap.request("continue", json!({ "threadId": 1 }));
    }
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "total 3\n");
    assert_eq!(finished.exit_code, Some(0));
    assert!(finished.status.success(), "{}", finished.status);
}

pub fn next_steps_over_await(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(debuggee, dir.path(), AWAIT, 2);
    dap.request("next", json!({ "threadId": 1 }));
    dap.event("stopped");
    assert_eq!(dap.top_frame(), ("work".to_string(), 3));
    dap.request("next", json!({ "threadId": 1 }));
    dap.event("stopped");
    assert_eq!(dap.top_frame(), ("work".to_string(), 4));
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "3\n");
}

pub fn microtasks_do_not_run_during_a_pause_and_jobs_queued_by_evaluate_run_after_resume(
    debuggee: &Debuggee,
) {
    let dir = tempfile::tempdir().unwrap();
    let (mut dap, _) = session(
        debuggee,
        dir.path(),
        &[
            "Promise.resolve().then(() => console.log('content job'));",
            "debugger;",
            "console.log('after');",
        ],
    );
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "debugger statement");
    assert_eq!(dap.top_frame().1, 2);
    dap.evaluate("Promise.resolve().then(() => console.log('evaluated job'))");
    dap.request("continue", json!({ "threadId": 1 }));
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "after\ncontent job\nevaluated job\n");
}

pub fn jobs_queued_by_evaluate_while_paused_in_a_job_run_after_resume(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    let (mut dap, _) = session(
        debuggee,
        dir.path(),
        &[
            "Promise.resolve().then(() => { debugger; });",
            "setTimeout(() => console.log('timer'), 0);",
        ],
    );
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "debugger statement");
    dap.evaluate("Promise.resolve().then(() => console.log('job'))");
    dap.request("continue", json!({ "threadId": 1 }));
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "job\ntimer\n");
    assert_eq!(finished.exit_code, Some(0));
}

pub fn breakpoint_binds_in_an_entry_script_given_by_a_relative_path(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "main.mjs", &["const a = 1;", "console.log(a);"]);
    let script = debuggee.path(dir.path(), "main.mjs");
    let mut dap = debuggee.dap(dir.path(), &["main.mjs"]);
    dap.start(json!({}));
    dap.set_breakpoints(&script, &[2]);
    dap.request("configurationDone", json!({}));
    let bound = dap.event("breakpoint");
    assert_eq!(bound["breakpoint"]["verified"], true);
    dap.event("stopped");
    let trace = dap.request("stackTrace", json!({ "threadId": 1 }));
    let source = &trace["stackFrames"][0]["source"];
    assert_eq!(source["path"], script.to_str().unwrap(), "{source}");
    assert!(source.get("sourceReference").is_none(), "{source}");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "1\n");
}

pub fn remote_root_maps_client_paths(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "main.mjs", &["console.log('mapped');"]);
    let script = debuggee.path(dir.path(), "main.mjs");
    let mut dap = debuggee.dap(dir.path(), &[script.to_str().unwrap()]);
    let remote_root = debuggee.remote_root(dir.path());
    dap.start(json!({ "localRoot": "/client/project", "remoteRoot": remote_root }));
    let breakpoints = dap.set_breakpoints(Path::new("/client/project/main.mjs"), &[1]);
    dap.request("configurationDone", json!({}));
    let stopped = dap.event("stopped");
    assert_eq!(stopped["hitBreakpointIds"], json!([breakpoints[0]["id"]]));
    let trace = dap.request("stackTrace", json!({ "threadId": 1 }));
    assert_eq!(
        trace["stackFrames"][0]["source"]["path"],
        "/client/project/main.mjs"
    );
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "mapped\n");
}

pub fn pause_request_stops_the_next_callback(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    let (mut dap, _) = session(
        debuggee,
        dir.path(),
        &["setInterval(() => {", "  console.log('tick');", "}, 50);"],
    );
    dap.request("configurationDone", json!({}));
    dap.wait_for_output("tick\n");
    dap.request("pause", json!({ "threadId": 1 }));
    assert_eq!(dap.event("stopped")["reason"], "pause");
    // The request can also arrive while a callback runs, after it wrote the output.
    let line = dap.top_frame().1;
    assert!([2, 3].contains(&line), "{line}");
    dap.request("continue", json!({ "threadId": 1 }));
    dap.wait_for_output("tick\n");
    dap.request("disconnect", json!({ "terminateDebuggee": true }));
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

pub fn terminate_request_ends_the_process(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    let (mut dap, _) = session(debuggee, dir.path(), &["setTimeout(() => {}, 60000);"]);
    dap.request("configurationDone", json!({}));
    dap.request("terminate", json!({}));
    assert_eq!(dap.event("exited")["exitCode"], 0);
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

pub fn listen_wait_attaches_before_the_script_runs(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "main.mjs", &["console.log('x');"]);
    let (spawned, addr) = listening(debuggee.spawn(dir.path(), "listen:0,wait", "main.mjs"));
    let mut dap = Dap::attach_tcp(spawned, addr);
    dap.start(json!({}));
    dap.set_breakpoints(&debuggee.path(dir.path(), "main.mjs"), &[1]);
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    dap.request("continue", json!({ "threadId": 1 }));
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "x\n");
    assert!(finished.status.success(), "{}", finished.status);
}

pub fn connect_without_listener_runs_undebugged(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "main.mjs", &["console.log('ran');"]);
    let refusing = refusing_port();
    let port = refusing.port;
    let mut spawned = debuggee.spawn(dir.path(), &format!("connect:127.0.0.1:{port}"), "main.mjs");
    let (status, stdout, stderr) = spawned.wait_with_output();
    assert!(status.success(), "{status}: {stderr}");
    assert_eq!(stdout, "ran\n", "{stderr}");
    assert!(stderr.contains("running without debugging"), "{stderr}");
}

pub fn content_code_does_not_run_after_terminate_while_paused(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "main.mjs",
        &[
            "setTimeout(() => {",
            "  Promise.resolve().then(() => console.log('job'));",
            "  debugger;",
            "  console.log('after the pause');",
            "}, 0);",
            "setTimeout(() => console.log('same batch'), 0);",
        ],
    );
    let (mut spawned, addr) = listening(debuggee.spawn(dir.path(), "listen:0,wait", "main.mjs"));
    let stdout = spawned.child().stdout.take().expect("piped stdout");
    let stdout = Lines::read(stdout);
    let mut dap = Dap::attach_tcp(spawned, addr);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "debugger statement");
    let seq = dap.send_request("terminate", json!({}));
    dap.response(seq);
    let seen = dap.events_until("terminated");
    assert!(
        !seen.iter().any(|m| m["event"] == "output"),
        "content code ran after `terminate`: {seen:?}"
    );
    assert!(dap.wait_for_exit().success());
    assert_eq!(stdout.until_end(), Vec::<String>::new());
}

pub fn timers_and_fetches_evaluated_while_paused_complete_after_resume(debuggee: &Debuggee) {
    let upstream = start_upstream("fetched");
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(debuggee, dir.path(), &["console.log('resumed');"], 1);
    let evaluated = dap.evaluate(&format!(
        "setTimeout(() => console.log('timer'), 10); \
         fetch('http://127.0.0.1:{upstream}/').then((r) => r.text()).then((t) => console.log(t)); \
         1"
    ));
    assert_eq!(evaluated["result"], "1");
    dap.request("continue", json!({ "threadId": 1 }));
    let finished = dap.run_to_end();
    let mut lines: Vec<&str> = finished.output.lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        ["fetched", "resumed", "timer"],
        "{}",
        finished.output
    );
    assert_eq!(finished.exit_code, Some(0));
}

pub fn timers_evaluated_before_configuration_do_not_run(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    let (mut dap, _) = session(
        debuggee,
        dir.path(),
        &["setTimeout(() => console.log('script'), 100);"],
    );
    let evaluated = dap.evaluate("setTimeout(() => console.log('evaluated'), 0); 1");
    assert_eq!(evaluated["result"], "1");
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.run_to_end().output, "script\n");
}

pub fn connect_attaches_to_a_listening_client(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "main.mjs",
        &["const x = 1;", "console.log(`x ${x}`);"],
    );
    let (listener, port) = bind_local();
    let mut spawned = debuggee.spawn(dir.path(), &format!("connect:127.0.0.1:{port}"), "main.mjs");
    drop(Lines::read(
        spawned.child().stderr.take().expect("piped stderr"),
    ));
    let mut dap = Dap::accept_tcp(spawned, &listener);
    dap.start(json!({}));
    dap.set_breakpoints(&debuggee.path(dir.path(), "main.mjs"), &[2]);
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    assert_eq!(dap.top_frame().1, 2);
    dap.request("continue", json!({ "threadId": 1 }));
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "x 1\n");
    assert_eq!(finished.exit_code, Some(0));
    assert!(finished.status.success(), "{}", finished.status);
}

pub fn connect_client_closing_while_paused_leaves_later_output_on_stdout(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    write_script(
        dir.path(),
        "main.mjs",
        &["const x = 1;", "console.log(`x ${x}`);"],
    );
    let (listener, port) = bind_local();
    let mut spawned = debuggee.spawn(dir.path(), &format!("connect:127.0.0.1:{port}"), "main.mjs");
    let mut dap = Dap::accept(&listener);
    dap.start(json!({}));
    dap.set_breakpoints(&debuggee.path(dir.path(), "main.mjs"), &[2]);
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    dap.close_sending();
    let (status, stdout, stderr) = spawned.wait_with_output();
    assert!(status.success(), "{status}: {stderr}");
    assert_eq!(stdout, "x 1\n", "{stderr}");
}

pub fn uncaught_exceptions_include_rejections_without_handlers(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    let (mut dap, _) = session(
        debuggee,
        dir.path(),
        &[
            "async function fails(message) {",
            "  await null;",
            "  throw new Error(message);",
            "}",
            "try { await fails('awaited'); } catch {}",
            "fails('handled').catch(() => {});",
            "fails('chained').then(() => {}).catch(() => {});",
            "await fails('in a caller').catch(() => {});",
            "async function caller() {",
            "  try { await fails('nested'); } catch {}",
            "  await null;",
            "  try { throw new Error('local'); } catch {}",
            "}",
            "await caller();",
            "fails('unhandled');",
        ],
    );
    dap.request(
        "setExceptionBreakpoints",
        json!({ "filters": ["uncaught"] }),
    );
    dap.request("configurationDone", json!({}));
    let stopped = dap.event("stopped");
    assert_eq!(stopped["reason"], "exception");
    assert_eq!(stopped["text"], "Error: unhandled");
    assert_eq!(dap.top_frame(), ("fails".to_string(), 3));
    dap.request("continue", json!({ "threadId": 1 }));
    dap.run_to_end();
}

/// The original source of the source map scenarios.
pub const MATH_TS: &[&str] = &[
    "function add(a: number, b: number): number {",
    "  const sum = a + b;",
    "  return sum;",
    "}",
    "",
    "const total: number = add(1, 2);",
    "console.log('total', total);",
];

/// The code compiled from [`MATH_TS`]: two header lines, then its lines without type annotations.
pub const MATH_JS: &[&str] = &[
    "'use strict';",
    "// Compiled from src/math.ts.",
    "function add(a, b) {",
    "  const sum = a + b;",
    "  return sum;",
    "}",
    "",
    "const total = add(1, 2);",
    "console.log('total', total);",
];

/// The mappings of a source map that maps line `n + 2` of [`MATH_JS`] to line `n` of [`MATH_TS`].
pub const MATH_MAPPINGS: &str = ";;AAAA;AACA;AACA;AACA;AACA;AACA;AACA";

/// The base64 encoding of a source map with [`MATH_MAPPINGS`] for `main.js`, whose source is
/// `src/math.ts`:
/// `{"version":3,"file":"main.js","sources":["src/math.ts"],"names":[],"mappings":"…"}`.
pub const MATH_MAP_BASE64: &str = "eyJ2ZXJzaW9uIjozLCJmaWxlIjoibWFpbi5qcyIsInNvdXJjZXMiOlsic3JjL21hdGgudHMiXSwibmFtZXMiOltdLCJtYXBwaW5ncyI6Ijs7QUFBQTtBQUNBO0FBQ0E7QUFDQTtBQUNBO0FBQ0E7QUFDQSJ9";

pub fn breakpoints_bind_in_original_sources_of_inline_source_maps(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    write_script(dir.path(), "src/math.ts", MATH_TS);
    let comment = format!("//# sourceMappingURL=data:application/json;base64,{MATH_MAP_BASE64}");
    let mut lines = MATH_JS.to_vec();
    lines.push(&comment);
    write_script(dir.path(), "main.js", &lines);
    let script = debuggee.path(dir.path(), "main.js");
    let original = debuggee.path(dir.path(), "src/math.ts");
    let mut dap = debuggee.dap(dir.path(), &[script.to_str().unwrap()]);
    dap.start(json!({}));
    dap.set_breakpoints(&original, &[2]);
    dap.request("configurationDone", json!({}));
    let bound = dap.event("breakpoint");
    assert_eq!(bound["breakpoint"]["verified"], true);
    assert_eq!(bound["breakpoint"]["line"], 2);
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    let trace = dap.request("stackTrace", json!({ "threadId": 1 }));
    let top = &trace["stackFrames"][0];
    assert_eq!(top["name"], "add");
    assert_eq!(top["line"], 2);
    assert_eq!(top["source"]["name"], "math.ts");
    assert_eq!(trace["stackFrames"][1]["line"], 6);
    dap.request("next", json!({ "threadId": 1 }));
    dap.event("stopped");
    assert_eq!(dap.top_frame(), ("add".to_string(), 3));
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(dap.run_to_end().output, "total 3\n");
}

pub fn with_source_maps_false_the_generated_script_is_debugged(debuggee: &Debuggee) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("src")).unwrap();
    write_script(dir.path(), "src/math.ts", MATH_TS);
    let comment = format!("//# sourceMappingURL=data:application/json;base64,{MATH_MAP_BASE64}");
    let mut lines = MATH_JS.to_vec();
    lines.push(&comment);
    write_script(dir.path(), "main.js", &lines);
    let script = debuggee.path(dir.path(), "main.js");
    let original = debuggee.path(dir.path(), "src/math.ts");
    let mut dap = debuggee.dap(dir.path(), &[script.to_str().unwrap()]);
    dap.start(json!({ "sourceMaps": false }));
    // Line 2 of the original source maps to line 4 of the script, which runs after line 8.
    dap.set_breakpoints(&original, &[2]);
    dap.set_breakpoints(&script, &[8]);
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("stopped");
    assert!(
        !seen
            .iter()
            .any(|m| m["event"] == "breakpoint" && m["body"]["breakpoint"]["line"] == 2),
        "{seen:?}"
    );
    let trace = dap.request("stackTrace", json!({ "threadId": 1, "levels": 1 }));
    let frame = &trace["stackFrames"][0];
    assert_eq!(frame["line"], 8, "{trace}");
    assert_eq!(frame["source"]["name"], "main.js", "{trace}");
    let loaded = dap.request("loadedSources", json!({}));
    assert!(!loaded.to_string().contains("math.ts"), "{loaded}");
    dap.request("continue", json!({ "threadId": 1 }));
    let rest = dap.events_until("terminated");
    assert!(!rest.iter().any(|m| m["event"] == "stopped"), "{rest:?}");
}
