// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! End-to-end tests of the p3 component under `wasmtime run --debug` and `wasmtime serve`, driven
//! by a DAP client over stdio or TCP.
//!
//! The tests are ignored unless `STARLING_WASM_COMPONENT` was set when they were built. A test that
//! runs fails unless the variable names the component to test and `wasmtime` is on PATH. `just
//! test-debugger-wasm` builds the component and runs the suite.

#![cfg(not(target_arch = "wasm32"))]

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use serve_test_support::dap::Dap;
use serve_test_support::debuggee::{
    get, get_path, listening, pausing_handler, refusing_port, source, spawn_fully_piped,
    spawn_piped, start_debuggee, stop_in_handler_and_continue, wasm_component, wasmtime_run,
    wasmtime_run_with, write_script, Debuggee, Lines, Spawned, HANDLER, LISTENING,
    PAUSING_RESPONSE, TIMEOUT,
};
use serve_test_support::scenarios::{self, stopped_at};
use serve_test_support::wasm_serve::{Ready, Serve, WasmServer};
use serve_test_support::{bind_local, start_held_upstream, start_upstream};

/// The path the tests' scripts have in the component, which sees the script directory as `/`.
const SCRIPT: &str = "/main.mjs";

/// The component under test.
fn wasm() -> Debuggee {
    Debuggee::Wasm(wasm_component())
}

/// The panic message if [`Serve::start`] finds no component.
const SKIPPED: &str = "STARLING_WASM_COMPONENT is not set";

/// Write `lines` to `main.mjs` in a new directory, and return the directory.
fn script_dir(lines: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    write_script(dir.path(), "main.mjs", lines);
    dir
}

/// Start `component` under `wasmtime run --debug=<debug> /main.mjs` with stdout and stderr
/// piped.
fn spawn(component: &Path, dir: &Path, debug: &str) -> Spawned {
    let mut command = wasmtime_run(component, dir);
    command.arg(format!("--debug={debug}")).arg(SCRIPT);
    spawn_piped(command)
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn breakpoint_stops_each_time_its_line_runs() {
    let wasm = wasm();
    scenarios::breakpoint_stops_each_time_its_line_runs(&wasm);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn next_steps_over_await() {
    let wasm = wasm();
    scenarios::next_steps_over_await(&wasm);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn microtasks_do_not_run_during_a_pause_and_jobs_queued_by_evaluate_run_after_resume() {
    let wasm = wasm();
    scenarios::microtasks_do_not_run_during_a_pause_and_jobs_queued_by_evaluate_run_after_resume(
        &wasm,
    );
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn jobs_queued_by_evaluate_while_paused_in_a_job_run_after_resume() {
    let wasm = wasm();
    scenarios::jobs_queued_by_evaluate_while_paused_in_a_job_run_after_resume(&wasm);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn breakpoint_binds_in_an_entry_script_given_by_a_relative_path() {
    let wasm = wasm();
    scenarios::breakpoint_binds_in_an_entry_script_given_by_a_relative_path(&wasm);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn remote_root_maps_client_paths() {
    let wasm = wasm();
    scenarios::remote_root_maps_client_paths(&wasm);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn pause_request_stops_the_next_callback() {
    let wasm = wasm();
    scenarios::pause_request_stops_the_next_callback(&wasm);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn terminate_request_ends_the_process() {
    let wasm = wasm();
    scenarios::terminate_request_ends_the_process(&wasm);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn listen_wait_attaches_before_the_script_runs() {
    let wasm = wasm();
    scenarios::listen_wait_attaches_before_the_script_runs(&wasm);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn connect_without_listener_runs_undebugged() {
    let wasm = wasm();
    scenarios::connect_without_listener_runs_undebugged(&wasm);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn content_code_does_not_run_after_terminate_while_paused() {
    let wasm = wasm();
    scenarios::content_code_does_not_run_after_terminate_while_paused(&wasm);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn uncaught_exceptions_include_rejections_without_handlers() {
    let wasm = wasm();
    scenarios::uncaught_exceptions_include_rejections_without_handlers(&wasm);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn breakpoints_bind_in_original_sources_of_inline_source_maps() {
    let wasm = wasm();
    scenarios::breakpoints_bind_in_original_sources_of_inline_source_maps(&wasm);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn with_source_maps_false_the_generated_script_is_debugged() {
    scenarios::with_source_maps_false_the_generated_script_is_debugged(&wasm());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn timers_and_fetches_evaluated_while_paused_complete_after_resume() {
    scenarios::timers_and_fetches_evaluated_while_paused_complete_after_resume(&wasm());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn timers_evaluated_before_configuration_do_not_run() {
    scenarios::timers_evaluated_before_configuration_do_not_run(&wasm());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn connect_attaches_to_a_listening_client() {
    scenarios::connect_attaches_to_a_listening_client(&wasm());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn connect_client_closing_while_paused_leaves_later_output_on_stdout() {
    scenarios::connect_client_closing_while_paused_leaves_later_output_on_stdout(&wasm());
}

/// Returns the current time in milliseconds since the Unix epoch, as `Date.now()` does.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// Returns the time that follows `prefix` in the `output` event that starts with it, among the
/// queued messages. Panics if none is queued.
fn queued_time(dap: &Dap, prefix: &str) -> u64 {
    dap.queued()
        .filter(|m| m["event"] == "output")
        .find_map(|m| m["body"]["output"].as_str()?.strip_prefix(prefix))
        .unwrap_or_else(|| panic!("no queued output starting with `{prefix}`"))
        .trim()
        .parse()
        .expect("a time")
}

/// Panics unless the debuggee's synchronous code ended at `yielded`, after the request sent at
/// `sent`, both in milliseconds since the Unix epoch.
fn assert_sent_during_synchronous_code(sent: u64, yielded: u64) {
    assert!(
        yielded > sent,
        "precondition failed: the synchronous code ended {} ms before the request was sent",
        sent - yielded
    );
}

/// A timer callback runs for 1500 ms without yielding and then logs `yielded <time>`, where `time`
/// is `Date.now()`. An interval callback runs lines 7 and 8 every 50 ms.
const BUSY_TIMER: &[&str] = &[
    "setTimeout(() => {",
    "  const end = Date.now() + 1500;",
    "  while (Date.now() < end);",
    "  console.log(`yielded ${Date.now()}`);",
    "}, 0);",
    "setInterval(() => {",
    "  let n = 0;",
    "  n++;",
    "}, 50);",
];

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn pause_during_synchronous_code_is_handled_once_it_yields() {
    let dir = script_dir(BUSY_TIMER);
    let mut dap = wasm().dap(dir.path(), &[SCRIPT]);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    std::thread::sleep(Duration::from_millis(500));
    let sent = now_ms();
    let seq = dap.send_request("pause", json!({ "threadId": 1 }));
    assert_eq!(dap.response(seq)["success"], true);
    // The output of the timer callback precedes the response.
    assert_sent_during_synchronous_code(sent, queued_time(&dap, "yielded "));
    assert_eq!(dap.event("stopped")["reason"], "pause");
    assert_eq!(dap.top_frame().1, 7);
    dap.request("disconnect", json!({ "terminateDebuggee": true }));
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn terminate_during_synchronous_code_ends_the_debuggee_once_it_yields() {
    let dir = script_dir(BUSY_TIMER);
    let mut dap = wasm().dap(dir.path(), &[SCRIPT]);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    std::thread::sleep(Duration::from_millis(500));
    let sent = now_ms();
    let seq = dap.send_request("terminate", json!({}));
    assert_eq!(dap.response(seq)["success"], true);
    assert_sent_during_synchronous_code(sent, queued_time(&dap, "yielded "));
    assert_eq!(dap.event("exited")["exitCode"], 0);
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

/// The script ends once the timer callback that runs while the request arrives returns.
#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn a_request_sent_during_the_last_synchronous_code_is_answered() {
    let dir = script_dir(&[
        "setTimeout(() => {",
        "  const end = Date.now() + 1500;",
        "  while (Date.now() < end);",
        "  console.log(`yielded ${Date.now()}`);",
        "}, 0);",
    ]);
    let mut dap = wasm().dap(dir.path(), &[SCRIPT]);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    std::thread::sleep(Duration::from_millis(500));
    let sent = now_ms();
    let seq = dap.send_request("threads", json!({}));
    assert_eq!(dap.response(seq)["success"], true);
    assert_sent_during_synchronous_code(sent, queued_time(&dap, "yielded "));
    dap.run_to_end();
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn a_listen_client_that_connects_during_synchronous_code_is_answered_once_it_yields() {
    let dir = script_dir(&[
        "setTimeout(() => {",
        "  const end = Date.now() + 2000;",
        "  while (Date.now() < end);",
        "  console.log(`yielded ${Date.now()}`);",
        "}, 500);",
        "setInterval(() => {}, 1000);",
    ]);
    let mut spawned = spawn(&wasm_component(), dir.path(), "listen:0");
    let mut stdout = Lines::read(spawned.child().stdout.take().expect("piped stdout"));
    let (spawned, addr) = listening(spawned);
    std::thread::sleep(Duration::from_millis(1000));
    let sent = now_ms();
    let mut dap = Dap::attach_tcp(spawned, addr);
    dap.start(json!({}));
    let yielded = stdout.after("yielded ").parse().expect("a time");
    assert_sent_during_synchronous_code(sent, yielded);
    dap.request("configurationDone", json!({}));
    dap.request("disconnect", json!({ "terminateDebuggee": true }));
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn evaluating_a_fetch_while_paused_returns() {
    let wasm = wasm();
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(&wasm, dir.path(), &["console.log('x');"], 1);
    let refusing = refusing_port();
    let port = refusing.port;
    let result = dap.evaluate(&format!(
        "fetch('http://127.0.0.1:{port}/').then(() => 0, () => 0), 1"
    ));
    assert_eq!(result["result"], "1");
    dap.request("continue", json!({ "threadId": 1 }));
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "x\n");
    assert_eq!(finished.exit_code, Some(0));
    assert!(finished.status.success(), "{}", finished.status);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn two_requests_in_one_write_while_paused_are_both_answered() {
    let wasm = wasm();
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(
        &wasm,
        dir.path(),
        &["const x = 1;", "setTimeout(() => console.log(x), 500);"],
        2,
    );
    let seqs = dap.send_requests(&[
        ("continue", json!({ "threadId": 1 })),
        ("threads", json!({})),
    ]);
    let continued = dap.response(seqs[0]);
    assert_eq!(continued["success"], true, "{continued}");
    let threads = dap.response(seqs[1]);
    assert_eq!(threads["success"], true, "{threads}");
    assert_eq!(threads["body"]["threads"][0]["id"], 1);
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "1\n");
    assert!(finished.status.success(), "{}", finished.status);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn a_debugger_statement_pauses_while_a_running_mode_read_is_in_flight() {
    let wasm = wasm();
    let dir = script_dir(&[
        "setTimeout(() => {",
        "  debugger;",
        "  setTimeout(() => console.log('done'), 1000);",
        "}, 5000);",
    ]);
    let mut dap = wasm.dap(dir.path(), &[SCRIPT]);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    // The running-mode future dispatches this request and starts the next read, which is still
    // in flight when the timer pauses.
    let threads = dap.request("threads", json!({}));
    assert_eq!(threads["threads"][0]["id"], 1);
    assert!(
        !dap.queued().any(|m| m["event"] == "stopped"),
        "the timer paused before the request was dispatched"
    );
    let stopped = dap.event("stopped");
    assert_eq!(stopped["reason"], "debugger statement");
    assert_eq!(dap.top_frame().1, 2);
    dap.request("continue", json!({ "threadId": 1 }));
    let threads = dap.request("threads", json!({}));
    assert_eq!(threads["threads"][0]["id"], 1);
    dap.request("disconnect", json!({ "terminateDebuggee": true }));
    let seen = dap.events_until("terminated");
    assert!(
        !seen.iter().any(|m| m["event"] == "stopped"),
        "the debuggee paused again: {seen:?}"
    );
    assert!(dap.wait_for_exit().success());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn large_output_while_running_and_paused_arrives_intact() {
    let wasm = wasm();
    let dir = tempfile::tempdir().unwrap();
    let mut dap = stopped_at(
        &wasm,
        dir.path(),
        &[
            "const big = 'x'.repeat(262144);",
            "console.log(big);",
            "setTimeout(() => console.log(big), 100);",
        ],
        3,
    );
    dap.request("continue", json!({ "threadId": 1 }));
    let finished = dap.run_to_end();
    let line = format!("{}\n", "x".repeat(262144));
    assert_eq!(finished.output.len(), 2 * line.len());
    assert!(finished.output == line.repeat(2), "the output differs");
    assert_eq!(finished.exit_code, Some(0));
    assert!(finished.status.success(), "{}", finished.status);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn listen_disconnect_with_terminate_debuggee_reports_exit_and_closes() {
    let component = wasm_component();
    let dir = script_dir(&["setTimeout(() => {}, 60000);"]);
    let (spawned, addr) = listening(spawn(&component, dir.path(), "listen:0,wait"));
    let mut dap = Dap::attach_tcp(spawned, addr);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.request("disconnect", json!({ "terminateDebuggee": true }));
    assert_eq!(dap.event("exited")["exitCode"], 0);
    dap.event("terminated");
    dap.wait_for_close();
    assert!(dap.wait_for_exit().success());
}

/// The instance exits soon after a client disconnects, well within the 10 s for which closing a
/// connection waits for the host at most.
#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn disconnect_closes_without_waiting_for_the_close_timeout() {
    let component = wasm_component();
    let dir = script_dir(&["setTimeout(() => {}, 1000);"]);
    let (spawned, addr) = listening(spawn(&component, dir.path(), "listen:0,wait"));
    let mut dap = Dap::attach_tcp(spawned, addr);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let disconnected = Instant::now();
    dap.request("disconnect", json!({}));
    dap.wait_for_close();
    assert!(dap.wait_for_exit().success());
    let elapsed = disconnected.elapsed();
    assert!(elapsed < Duration::from_secs(8), "{elapsed:?}");
}

/// Returns the frame of a request.
fn request_frame(seq: u32, command: &str, arguments: Value) -> Vec<u8> {
    let request = json!({
        "seq": seq,
        "type": "request",
        "command": command,
        "arguments": arguments,
    });
    let mut frame = Vec::new();
    dap_framing::write_message(&mut frame, &request.to_string()).unwrap();
    frame
}

/// Returns the frames of an `initialize`, an `attach` and a `configurationDone` request, whose
/// `seq`s are 1 to 3.
fn configuring_requests() -> Vec<u8> {
    [(1, "initialize"), (2, "attach"), (3, "configurationDone")]
        .into_iter()
        .flat_map(|(seq, command)| request_frame(seq, command, json!({ "adapterID": "starling" })))
        .collect()
}

/// Read messages up to and including the next `event` event, and return them.
fn read_until_event(reader: &mut impl BufRead, event: &str) -> Vec<Value> {
    let mut messages = Vec::new();
    loop {
        let message = dap_framing::read_message(reader)
            .unwrap()
            .unwrap_or_else(|| panic!("the connection ended before a `{event}` event"));
        let message: Value = serde_json::from_str(&message).unwrap();
        let found = message["event"] == event;
        messages.push(message);
        if found {
            return messages;
        }
    }
}

/// Assert that `stderr` reports that the connection ended because the client didn't read for 10 s.
fn assert_reports_stalled_client(stderr: Lines) {
    let lines = stderr.until_end();
    assert!(
        lines.iter().any(|line| {
            line.starts_with("debugger: closing the connection timed out after 10 s")
                || line.starts_with(
                    "debugger: ended the connection: a write accepted no bytes for 10 s",
                )
        }),
        "{lines:?}"
    );
}

/// A client that stops reading during a pause leaves a write in flight, which `block_on`
/// waits for.
#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn a_write_that_accepts_no_bytes_ends_the_session() {
    let component = wasm_component();
    let dir = script_dir(&[
        "const big = 'x'.repeat(1 << 20);",
        "for (let i = 0; i < 32; i++) console.log(big);",
        "debugger;",
        "console.log('resumed');",
    ]);
    let mut spawned = spawn(&component, dir.path(), "listen:0,wait");
    let mut stdout = Lines::read(spawned.child().stdout.take().expect("piped stdout"));
    let mut stderr = Lines::read(spawned.child().stderr.take().expect("piped stderr"));
    let port = stderr.port_after(LISTENING);
    let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    client.write_all(&configuring_requests()).unwrap();
    stderr.after("debugger: ended the connection: a write accepted no bytes for 10 s");
    stdout.after("resumed");
    assert!(spawned.wait().success());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn oversized_header_ends_the_connection() {
    let component = wasm_component();
    let dir = script_dir(&["console.log('ran');"]);
    let mut spawned = spawn(&component, dir.path(), "listen:0,wait");
    let mut stderr = Lines::read(spawned.child().stderr.take().expect("piped stderr"));
    let port = stderr.port_after(LISTENING);
    let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    client.set_read_timeout(Some(TIMEOUT)).unwrap();
    // Before the header ends, it exceeds 64 KiB. A valid `initialize` request follows.
    let initialize = json!({
        "seq": 1,
        "type": "request",
        "command": "initialize",
        "arguments": { "adapterID": "starling" },
    })
    .to_string();
    let mut bytes = vec![b'a'; 70 * 1024];
    bytes.extend_from_slice(
        format!(
            "\r\nContent-Length: {}\r\n\r\n{initialize}",
            initialize.len()
        )
        .as_bytes(),
    );
    client.write_all(&bytes).unwrap();
    // The connection ends without a response to `initialize`. It may be reset, since the request
    // stays unread.
    let mut reader = BufReader::new(&client);
    loop {
        match dap_framing::read_message(&mut reader) {
            Ok(Some(message)) => {
                let message: Value = serde_json::from_str(&message).unwrap();
                assert_ne!(message["command"], "initialize", "{message}");
            }
            Ok(None) => break,
            Err(error) => {
                assert!(
                    !matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ),
                    "the connection stayed open for {TIMEOUT:?}"
                );
                break;
            }
        }
    }
    stderr.after("debugger: ended the connection: DAP header exceeds 64 KiB");
    // The script still waits for a client that configures the session.
    let mut dap = Dap::attach_tcp(spawned, SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.run_to_end().output, "ran\n");
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn closing_the_connection_waits_at_most_10_s_for_a_client_that_stops_reading() {
    let component = wasm_component();
    let dir = script_dir(&[
        "const big = 'x'.repeat(1 << 20);",
        "for (let i = 0; i < 32; i++) console.log(big);",
    ]);
    let mut spawned = spawn(&component, dir.path(), "listen:0,wait");
    let _stdout = Lines::read(spawned.child().stdout.take().expect("piped stdout"));
    let mut stderr = Lines::read(spawned.child().stderr.take().expect("piped stderr"));
    let port = stderr.port_after(LISTENING);
    let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    client.write_all(&configuring_requests()).unwrap();
    // The client never reads, so the output events fill the connection's buffers. At exit, either
    // a write stalls for 10 s or closing the connection times out after 10 s, whichever the
    // debugger reaches first.
    assert!(spawned.wait().success());
    assert_reports_stalled_client(stderr);
}

/// A client that sends a request while a write to it is in flight doesn't have to read before the
/// request is handled. The process exits only if `continue` is handled.
#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn requests_are_handled_during_a_pause_while_the_client_does_not_read() {
    let component = wasm_component();
    let dir = script_dir(&["globalThis.big = 'x'.repeat(1 << 20);", "debugger;"]);
    let mut spawned = spawn(&component, dir.path(), "listen:0,wait");
    let _stdout = Lines::read(spawned.child().stdout.take().expect("piped stdout"));
    let mut stderr = Lines::read(spawned.child().stderr.take().expect("piped stderr"));
    let port = stderr.port_after(LISTENING);
    let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    client.set_read_timeout(Some(TIMEOUT)).unwrap();
    client.write_all(&configuring_requests()).unwrap();
    read_until_event(&mut BufReader::new(&client), "stopped");
    let log = json!({ "expression": "for (let i = 0; i < 12; i++) console.log(big)" });
    client
        .write_all(&request_frame(4, "evaluate", log))
        .unwrap();
    // The write of the output starts before `continue` arrives.
    std::thread::sleep(Duration::from_secs(1));
    let resume = request_frame(5, "continue", json!({ "threadId": 1 }));
    client.write_all(&resume).unwrap();
    assert!(spawned.wait().success());
    assert_reports_stalled_client(stderr);
}

/// Each request that arrives while a write is in flight cancels the write. The bytes it didn't
/// write must be written exactly once afterwards.
#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn output_whose_write_is_cancelled_by_requests_arrives_intact() {
    let component = wasm_component();
    let dir = script_dir(&["globalThis.big = 'x'.repeat(1 << 20);", "debugger;"]);
    let check = |mut writer: Box<dyn Write>, reader: Box<dyn Read>| {
        let mut reader = BufReader::new(reader);
        writer.write_all(&configuring_requests()).unwrap();
        read_until_event(&mut reader, "stopped");
        let log = json!({ "expression": "for (let i = 0; i < 12; i++) console.log(big + i)" });
        writer
            .write_all(&request_frame(4, "evaluate", log))
            .unwrap();
        for seq in 5..15 {
            std::thread::sleep(Duration::from_millis(100));
            let threads = request_frame(seq, "threads", json!({}));
            writer.write_all(&threads).unwrap();
        }
        let resume = request_frame(15, "continue", json!({ "threadId": 1 }));
        writer.write_all(&resume).unwrap();
        let messages = read_until_event(&mut reader, "terminated");
        let output: String = messages
            .iter()
            .filter(|message| message["event"] == "output")
            .map(|message| message["body"]["output"].as_str().unwrap())
            .collect();
        let big = "x".repeat(1 << 20);
        let expected: String = (0..12).map(|i| format!("{big}{i}\n")).collect();
        assert!(output == expected, "the output differs");
        let responses: Vec<_> = messages
            .iter()
            .filter(|message| message["type"] == "response")
            .map(|message| message["request_seq"].as_u64().unwrap())
            .collect();
        assert_eq!(responses, (4..=15).collect::<Vec<_>>());
    };

    let mut spawned = spawn(&component, dir.path(), "listen:0,wait");
    let mut stderr = Lines::read(spawned.child().stderr.take().expect("piped stderr"));
    let port = stderr.port_after(LISTENING);
    let client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    client.set_read_timeout(Some(TIMEOUT)).unwrap();
    check(Box::new(client.try_clone().unwrap()), Box::new(client));
    assert!(spawned.wait().success());

    let mut command = wasmtime_run(&component, dir.path());
    command.arg("--debug=stdio").arg(SCRIPT);
    let mut spawned = spawn_fully_piped(command);
    let stdin = spawned.child().stdin.take().expect("piped stdin");
    let stdout = spawned.child().stdout.take().expect("piped stdout");
    check(Box::new(stdin), Box::new(stdout));
    assert!(spawned.wait().success());
}

/// A reader that keeps a copy of every byte read through it.
struct Recorded<R> {
    inner: R,
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl<R: Read> Read for Recorded<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.bytes.lock().unwrap().extend_from_slice(&buf[..read]);
        Ok(read)
    }
}

/// Assert that `bytes` consists of DAP frames only, each a `Content-Length` header and a JSON
/// body.
fn assert_only_frames(mut bytes: &[u8]) {
    while !bytes.is_empty() {
        let context = || String::from_utf8_lossy(&bytes[..bytes.len().min(200)]).into_owned();
        let header_end = bytes
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap_or_else(|| panic!("no frame header in {:?}", context()));
        let length: usize = std::str::from_utf8(&bytes[..header_end])
            .ok()
            .and_then(|header| header.strip_prefix("Content-Length: "))
            .and_then(|length| length.parse().ok())
            .unwrap_or_else(|| panic!("not a frame header: {:?}", context()));
        let body_end = header_end + 4 + length;
        assert!(body_end <= bytes.len(), "truncated frame: {:?}", context());
        serde_json::from_slice::<Value>(&bytes[header_end + 4..body_end])
            .unwrap_or_else(|error| panic!("invalid JSON ({error}): {:?}", context()));
        bytes = &bytes[body_end..];
    }
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn stdout_holds_only_dap_frames() {
    let component = wasm_component();
    let dir = script_dir(&[
        "console.log('logged');",
        "console.warn('warned');",
        "setTimeout(() => { throw new Error('thrown'); }, 10);",
        "Promise.reject(new Error('rejected'));",
    ]);
    let mut process = start_debuggee(
        wasmtime_run(&component, dir.path()),
        &[SCRIPT],
        Stdio::piped(),
    );
    let child = process.child();
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = Lines::read(child.stderr.take().expect("piped stderr"));
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let reader = Recorded {
        inner: stdout,
        bytes: Arc::clone(&bytes),
    };
    let mut dap = Dap::from_streams(process, reader, stdin);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("terminated");
    let output: Vec<(&str, &str)> = seen
        .iter()
        .filter(|m| m["event"] == "output")
        .map(|m| {
            (
                m["body"]["category"].as_str().unwrap(),
                m["body"]["output"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(output.len(), 4, "{seen:?}");
    assert_eq!(output[0], ("stdout", "logged\n"), "{seen:?}");
    assert_eq!(output[1], ("stderr", "Warn: warned\n"), "{seen:?}");
    assert_eq!(output[2].0, "stderr", "{seen:?}");
    assert!(
        output[2]
            .1
            .starts_with("Uncaught (in promise) rejected\n@/main.mjs:4:"),
        "{seen:?}"
    );
    assert_eq!(output[3].0, "stderr", "{seen:?}");
    assert!(
        output[3].1.starts_with("Uncaught thrown\n@/main.mjs:3:"),
        "{seen:?}"
    );
    dap.close_sending();
    assert!(dap.wait_for_exit().success());
    dap.wait_for_close();
    let stderr = stderr.until_end();
    assert!(
        !stderr.iter().any(|line| line.starts_with("Uncaught")),
        "{stderr:?}"
    );
    assert_only_frames(&bytes.lock().unwrap());
}

/// The path `wasmtime serve` gives the served script in the component: the harness preopens the
/// server's work directory as `/cwd`.
const SERVED: &str = "/cwd/handler.js";

/// A server for `script` under `wasmtime serve` with `--debug=listen:0,wait`, the client of
/// its debug session, and the request whose handling started the session.
struct Served {
    server: WasmServer,
    dap: Dap,
    /// Yields the body of the response to the first request.
    first: JoinHandle<String>,
}

/// Wait until `server` logs that a debug listener listens, and return the listener's port. Panics
/// if none does within [`TIMEOUT`].
fn debug_port(server: &WasmServer) -> u16 {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let log = server.log();
        let line = log
            .split_once(LISTENING)
            .and_then(|(_, rest)| rest.split_once('\n'));
        if let Some((port, _)) = line {
            return port.trim().parse().expect("a port number");
        }
        assert!(Instant::now() < deadline, "no debug listener\n{log}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Serve `script` with `--debug=listen:0,wait`, send `GET /`, and attach to the debug listener
/// that request opens. The session is initialized with breakpoints on `breakpoints`, and
/// `configurationDone` is not sent yet.
fn serve_and_attach(script: &[&str], breakpoints: &[u32]) -> Served {
    serve_with_debugger(script, breakpoints, |serve, debug| {
        serve.flags([format!("--debug={debug}").as_str()])
    })
}

/// Like [`serve_and_attach`], but with the server configured by `configure`, which receives the
/// server and the `listen:0,wait` transport to debug over.
fn serve_with_debugger(
    script: &[&str],
    breakpoints: &[u32],
    configure: impl FnOnce(Serve, &str) -> Serve,
) -> Served {
    wasm_component();
    let server = configure(Serve::new(), "listen:0,wait")
        .script(&source(script))
        .ready(Ready::Listening)
        .start()
        .expect(SKIPPED);
    // The request blocks until the client has configured the session.
    let first = get(server.port());
    let debug_port = debug_port(&server);
    let mut dap = Dap::connect_tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, debug_port)));
    dap.start(json!({}));
    dap.set_breakpoints(Path::new(SERVED), breakpoints);
    Served { server, dap, first }
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_pauses_while_startup_loop_task_is_queued() {
    let mut script = vec!["setInterval(() => {}, 1000);"];
    script.extend_from_slice(HANDLER);
    let Served {
        server,
        mut dap,
        first,
    } = serve_and_attach(&script, &[3]);
    // The first request's `ensure_started` spawns the task that keeps the interval running, and
    // the handler pauses in the same poll.
    dap.request("configurationDone", json!({}));
    assert_eq!(
        dap.event("stopped")["reason"],
        "breakpoint",
        "{}",
        server.log()
    );
    assert_eq!(dap.top_frame().1, 3);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(first.join().unwrap(), "42", "{}", server.log());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_pause_suspends_other_requests_on_the_instance() {
    let held = start_held_upstream("slow");
    let server = Serve::new()
        .script(&pausing_handler(held.port()))
        .flags(["--debug=listen:0,wait"])
        .reusing_one_instance()
        .ready(Ready::Listening)
        .start()
        .expect(SKIPPED);
    let port = server.port();
    let first = get(port);
    let mut dap = Dap::connect_tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, debug_port(&server))));
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    assert_eq!(first.join().unwrap(), "/");
    let from = server.log_len();

    let slow = get_path(port, "/slow");
    assert!(held.await_arrival(TIMEOUT), "the handler made no request");
    let paused = get_path(port, "/pause");
    assert_eq!(
        dap.event("stopped")["reason"],
        "debugger statement",
        "{}",
        server.log()
    );
    let other = get_path(port, "/other");
    // The upstream responds to the slow request during the pause, and neither its response nor the
    // handler of the other request runs before the resume.
    held.release();
    assert!(
        !dap.queued_after(Duration::from_millis(500))
            .any(|m| m["event"] == "output" && m["body"]["output"] == "/other\n"),
        "a handler ran during the pause"
    );
    assert!(
        !slow.is_finished(),
        "the slow request finished during the pause"
    );

    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(paused.join().unwrap(), "/pause");
    assert_eq!(slow.join().unwrap(), "slow");
    assert_eq!(other.join().unwrap(), "/other");
    let (instances, _) = server.instances_since(from);
    assert_eq!(instances.len(), 3, "{}", server.log());
    assert!(
        instances.iter().all(|&id| id == instances[0]),
        "{}",
        server.log()
    );
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_pause_request_stops_the_next_interval_callback() {
    // The interval runs while the `waitUntil` work of the first request keeps the instance alive.
    let mut script = vec![
        "setInterval(() => {",
        "  console.log('tick');",
        "}, 50);",
        "addEventListener('fetch', (event) =>",
        "  event.waitUntil(new Promise((resolve) => (globalThis.finish = resolve))));",
    ];
    script.extend_from_slice(HANDLER);
    let Served {
        server,
        mut dap,
        first,
    } = serve_with_debugger(&script, &[], |serve, debug| {
        serve
            .flags([format!("--debug={debug}").as_str()])
            .reusing_one_instance()
    });
    dap.request("configurationDone", json!({}));
    assert_eq!(first.join().unwrap(), "42");
    dap.wait_for_output("tick\n");
    dap.request("pause", json!({ "threadId": 1 }));
    assert_eq!(dap.event("stopped")["reason"], "pause", "{}", server.log());
    assert_eq!(dap.top_frame().1, 2);
    dap.request("continue", json!({ "threadId": 1 }));
    dap.wait_for_output("tick\n");
    assert_eq!(server.get("/"), "42");
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_second_request_hits_the_breakpoint_again() {
    let Served {
        server,
        mut dap,
        first,
    } = serve_and_attach(HANDLER, &[2]);
    dap.request("configurationDone", json!({}));
    assert_eq!(
        dap.event("stopped")["reason"],
        "breakpoint",
        "{}",
        server.log()
    );
    let trace = dap.request("stackTrace", json!({ "threadId": 1 }));
    let frame = &trace["stackFrames"][0];
    assert_eq!(frame["line"], 2, "{frame}");
    assert_eq!(frame["source"]["path"], SERVED, "{frame}");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(first.join().unwrap(), "42");
    stop_in_handler_and_continue(&mut dap, server.port());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_closing_the_client_while_paused_lets_the_held_and_later_requests_finish() {
    let Served {
        server,
        mut dap,
        first,
    } = serve_and_attach(HANDLER, &[2]);
    dap.request("configurationDone", json!({}));
    assert_eq!(
        dap.event("stopped")["reason"],
        "breakpoint",
        "{}",
        server.log()
    );
    dap.close_sending();
    drop(dap);
    assert_eq!(first.join().unwrap(), "42", "{}", server.log());
    assert_eq!(server.get("/"), "42");
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_evaluate_while_idle_can_use_timers() {
    let Served {
        server: _server,
        mut dap,
        first,
    } = serve_and_attach(HANDLER, &[]);
    dap.request("configurationDone", json!({}));
    assert_eq!(first.join().unwrap(), "42");
    let evaluated = dap.evaluate("setTimeout(() => console.log('from eval'), 0); 1");
    assert_eq!(evaluated["result"], "1");
    dap.wait_for_output("from eval\n");
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_runs_a_timer_evaluated_before_configuration() {
    let Served {
        server: _server,
        mut dap,
        first,
    } = serve_and_attach(HANDLER, &[]);
    let evaluated = dap.evaluate("setTimeout(() => console.log('timer'), 0); 1");
    assert_eq!(evaluated["result"], "1");
    dap.request("configurationDone", json!({}));
    assert_eq!(first.join().unwrap(), "42");
    dap.wait_for_output("timer\n");
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_resumed_snapshot_starts_from_starling_debug() {
    let Served {
        server,
        mut dap,
        first,
    } = serve_with_debugger(HANDLER, &[2], |serve, debug| {
        serve
            .flags(["--debug=stdio"])
            .wizen()
            .env("STARLING_DEBUG", debug)
    });
    dap.request("configurationDone", json!({}));
    assert_eq!(
        dap.event("stopped")["reason"],
        "breakpoint",
        "{}",
        server.log()
    );
    assert_eq!(dap.top_frame().1, 2);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(first.join().unwrap(), "42");
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_snapshot_without_debug_ignores_starling_debug() {
    let server = Serve::new()
        .script(&source(HANDLER))
        .wizen()
        .env("STARLING_DEBUG", "listen:0,wait")
        .ready(Ready::Listening)
        .start()
        .expect(SKIPPED);
    assert_eq!(server.get("/"), "42");
    let log = server.log();
    assert!(!log.contains(LISTENING), "{log}");
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_second_server_on_the_debug_port_serves_without_debugging() {
    let first = Serve::new()
        .script(&source(HANDLER))
        .flags(["--debug=listen:0"])
        .ready(Ready::Listening)
        .start()
        .expect(SKIPPED);
    assert_eq!(first.get("/"), "42");
    let debug_port = debug_port(&first);
    let second = Serve::new()
        .script(&source(HANDLER))
        .flags([format!("--debug=listen:{debug_port},wait").as_str()])
        .ready(Ready::Listening)
        .start()
        .expect(SKIPPED);
    assert_eq!(second.get("/"), "42");
    assert_eq!(second.get("/"), "42");
    let log = second.log();
    let failure = format!("debugger: Binding the debug listener to 127.0.0.1:{debug_port} failed");
    assert_eq!(log.matches(&failure).count(), 1, "{log}");
    assert!(log.contains("Serving without debugging."), "{log}");
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_startup_failure_ends_the_session() {
    let Served {
        server,
        mut dap,
        first,
    } = serve_and_attach(&["throw new Error('broken');"], &[]);
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("terminated");
    let errors: String = seen
        .iter()
        .filter(|m| m["event"] == "output" && m["body"]["category"] == "stderr")
        .filter_map(|m| m["body"]["output"].as_str())
        .collect();
    assert!(errors.contains("broken"), "{seen:?}");
    let exited = seen.iter().find(|m| m["event"] == "exited");
    assert_eq!(
        exited.map(|m| &m["body"]["exitCode"]),
        Some(&json!(1)),
        "{seen:?}"
    );
    dap.wait_for_close();
    assert_eq!(first.join().unwrap(), "Internal Server Error");
    assert_eq!(server.get("/"), "Internal Server Error");
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_connect_reconnects_per_request() {
    let (listener, debug_port) = bind_local();
    let server = Serve::new()
        .script(&source(HANDLER))
        .flags([format!("--debug=connect:127.0.0.1:{debug_port}").as_str()])
        .ready(Ready::Listening)
        .start()
        .expect(SKIPPED);
    let port = server.port();

    // The first request connects in the before-content hook, and waits until the client is
    // configured.
    let response = get(port);
    let mut first = Dap::accept(&listener);
    first.start(json!({}));
    first.request("configurationDone", json!({}));
    assert_eq!(response.join().unwrap(), "42");
    first.request("disconnect", json!({}));
    first.wait_for_close();

    // The next request connects again.
    let response = get(port);
    let mut second = Dap::accept(&listener);
    second.start(json!({}));
    second.set_breakpoints(Path::new(SERVED), &[2]);
    second.request("configurationDone", json!({}));
    assert_eq!(
        second.event("stopped")["reason"],
        "breakpoint",
        "{}",
        server.log()
    );
    assert_eq!(second.top_frame().1, 2);
    second.request("continue", json!({ "threadId": 1 }));
    assert_eq!(response.join().unwrap(), "42");
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_listen_without_wait_attaches_while_serving() {
    let server = Serve::new()
        .script(&source(HANDLER))
        .flags(["--debug=listen:0"])
        .ready(Ready::Listening)
        .start()
        .expect(SKIPPED);
    // The server responds without waiting for a client.
    assert_eq!(server.get("/"), "42");
    let debug_port = debug_port(&server);
    let mut dap = Dap::connect_tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, debug_port)));
    dap.start(json!({}));
    let breakpoints = dap.set_breakpoints(Path::new(SERVED), &[2]);
    assert_eq!(breakpoints[0]["verified"], true, "{breakpoints:?}");
    dap.request("configurationDone", json!({}));
    stop_in_handler_and_continue(&mut dap, server.port());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn run_resumed_snapshot_debugs_its_run_export() {
    let component = wasm_component();
    let dir = script_dir(&[
        "export async function run() {",
        "  const n = 41 + 1;",
        "  await new Promise((resolve) => setTimeout(resolve, 1000));",
        "  console.log(n);",
        "}",
    ]);
    let snapshot = dir.path().join("snapshot.wasm");
    serve_test_support::wasm_serve::snapshot_with_wizer(
        dir.path(),
        &component,
        &snapshot,
        "--debug=stdio main.mjs",
        false,
    );
    let command = wasmtime_run_with(&snapshot, dir.path(), &["--env", "STARLING_DEBUG=stdio"]);
    let mut dap = Dap::spawn_raw(command);
    dap.start(json!({}));
    dap.set_breakpoints(Path::new("/cwd/main.mjs"), &[2]);
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    assert_eq!(dap.top_frame(), ("run".to_string(), 2));
    dap.request("continue", json!({ "threadId": 1 }));
    // The request is answered while `run` awaits the timer.
    let threads = dap.request("threads", json!({}));
    assert_eq!(threads["threads"][0]["id"], 1);
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "42\n");
    assert_eq!(finished.exit_code, Some(0));
    assert!(finished.status.success(), "{}", finished.status);
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn run_resumed_snapshot_ends_when_terminated() {
    let component = wasm_component();
    let dir = script_dir(&[
        "export async function run() {",
        "  console.log('ran');",
        "  await new Promise((resolve) => setTimeout(resolve, 600000));",
        "}",
    ]);
    let snapshot = dir.path().join("snapshot.wasm");
    serve_test_support::wasm_serve::snapshot_with_wizer(
        dir.path(),
        &component,
        &snapshot,
        "--debug=stdio main.mjs",
        false,
    );
    let start = || {
        let command = wasmtime_run_with(
            &snapshot,
            dir.path(),
            &["--env", "STARLING_DEBUG=listen:0,wait"],
        );
        let mut spawned = spawn_piped(command);
        let stdout = Lines::read(spawned.child().stdout.take().expect("piped stdout"));
        let (spawned, addr) = listening(spawned);
        (Dap::attach_tcp(spawned, addr), stdout)
    };

    // A client that terminates the debuggee while it attaches ends the run before `run` is called.
    let (mut dap, stdout) = start();
    dap.start(json!({}));
    dap.request("terminate", json!({}));
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
    assert_eq!(stdout.until_end(), Vec::<String>::new());

    // A client that terminates the debuggee while `run` awaits a timer ends the run at once.
    let (mut dap, _stdout) = start();
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.wait_for_output("ran\n");
    dap.request("terminate", json!({}));
    assert_eq!(dap.event("exited")["exitCode"], 0);
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_connect_makes_no_attempt_until_the_timeout_elapsed_after_a_failure() {
    let refusing = refusing_port();
    let debug_port = refusing.port;
    let server = Serve::new()
        .script(&source(HANDLER))
        .flags([format!("--debug=connect:127.0.0.1:{debug_port},timeout=10000").as_str()])
        .ready(Ready::Listening)
        .start()
        .expect(SKIPPED);
    assert_eq!(server.get("/"), "42");
    assert!(
        server.log().contains("debugger: no client at"),
        "{}",
        server.log()
    );
    let listener = refusing.listen();
    listener.set_nonblocking(true).unwrap();
    // The attempt of the first request failed less than 10 s ago, so this request makes no
    // attempt.
    assert_eq!(server.get("/"), "42");
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    let (instances, _) = server.instances_since(0);
    assert_eq!(instances.len(), 2, "{}", server.log());
    assert_eq!(instances[0], instances[1], "{}", server.log());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_terminate_while_paused_ends_the_session_without_a_trap() {
    let Served {
        server,
        mut dap,
        first,
    } = serve_and_attach(HANDLER, &[2]);
    dap.request("configurationDone", json!({}));
    assert_eq!(
        dap.event("stopped")["reason"],
        "breakpoint",
        "{}",
        server.log()
    );
    dap.request("terminate", json!({}));
    assert_eq!(dap.event("exited")["exitCode"], 0);
    dap.event("terminated");
    dap.wait_for_close();
    assert_ne!(first.join().unwrap(), "42", "{}", server.log());
    let log = server.log();
    assert!(!log.contains("panicked at"), "{log}");
    assert!(!log.contains("did not settle"), "{log}");
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_connect_waiting_for_configuration_suspends_other_requests_on_the_instance() {
    let held = start_held_upstream("slow");
    let (listener, debug_port) = bind_local();
    let server = Serve::new()
        .script(&pausing_handler(held.port()))
        .flags([format!("--debug=connect:127.0.0.1:{debug_port}").as_str()])
        .reusing_one_instance()
        .ready(Ready::Listening)
        .start()
        .expect(SKIPPED);
    let port = server.port();
    let response = get(port);
    let mut first = Dap::accept(&listener);
    first.start(json!({}));
    first.request("configurationDone", json!({}));
    assert_eq!(response.join().unwrap(), "/");
    let from = server.log_len();
    let slow = get_path(port, "/slow");
    assert!(held.await_arrival(TIMEOUT), "the handler made no request");
    first.request("disconnect", json!({}));
    first.wait_for_close();

    // The next request connects again, and the instance waits for the new client to configure the
    // session.
    let waiting = get(port);
    let mut second = Dap::accept(&listener);
    second.start(json!({}));
    held.release();
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !slow.is_finished(),
        "the slow request finished before configurationDone"
    );
    assert!(
        !waiting.is_finished(),
        "the request was answered before configurationDone"
    );
    second.request("configurationDone", json!({}));
    assert_eq!(waiting.join().unwrap(), "/");
    assert_eq!(slow.join().unwrap(), "slow");
    let (instances, _) = server.instances_since(from);
    assert_eq!(instances.len(), 2, "{}", server.log());
    assert_eq!(instances[0], instances[1], "{}", server.log());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_dispatch_timeout_does_not_count_a_pause() {
    let Served {
        server,
        mut dap,
        first,
    } = serve_with_debugger(PAUSING_RESPONSE, &[], |serve, debug| {
        serve.flags([
            format!("--debug={debug}").as_str(),
            "--dispatch-timeout",
            "2",
        ])
    });
    dap.request("configurationDone", json!({}));
    assert_eq!(
        dap.event("stopped")["reason"],
        "debugger statement",
        "{}",
        server.log()
    );
    std::thread::sleep(Duration::from_secs(3));
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(first.join().unwrap(), "resumed", "{}", server.log());
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_runs_a_fetch_evaluated_before_configuration() {
    let upstream = start_upstream("fetched");
    let Served {
        server: _server,
        mut dap,
        first,
    } = serve_and_attach(HANDLER, &[]);
    let evaluated = dap.evaluate(&format!(
        "fetch('http://127.0.0.1:{upstream}/').then((r) => r.text()).then((t) => console.log(t)); 1"
    ));
    assert_eq!(evaluated["result"], "1");
    dap.request("configurationDone", json!({}));
    assert_eq!(first.join().unwrap(), "42");
    dap.wait_for_output("fetched\n");
}

/// Serve a handler with `--debug=<debug>` that answers a request to `/busy` after 2 s, with at most
/// one request at a time per instance. Send `GET /`, then `GET /busy`, and while that is pending,
/// `GET /` again. Returns the server once each request was answered, after asserting that the last
/// request went to a second instance.
fn serve_on_two_instances(debug: &str) -> WasmServer {
    let server = Serve::new()
        .script(&source(&[
            "addEventListener('fetch', (e) => {",
            "  if (e.request.url.endsWith('/busy')) {",
            "    console.error('handling a busy request');",
            "    e.respondWith(new Promise((resolve) => {",
            "      setTimeout(() => resolve(new Response('42')), 2000);",
            "    }));",
            "    return;",
            "  }",
            "  e.respondWith(new Response('42'));",
            "});",
        ]))
        .flags([format!("--debug={debug}").as_str()])
        .reusing_one_instance()
        .wasmtime_flags(["--max-instance-concurrent-reuse-count", "1"])
        .ready(Ready::Listening)
        .start()
        .expect(SKIPPED);
    assert_eq!(server.get("/"), "42");
    let from = server.log_len();
    let busy = get_path(server.port(), "/busy");
    assert!(
        server.wait_for_marker("handling a busy request", TIMEOUT),
        "{}",
        server.log()
    );
    assert_eq!(server.get("/"), "42");
    assert_eq!(busy.join().unwrap(), "42");
    let (instances, _) = server.instances_since(from);
    assert_eq!(instances.len(), 2, "{}", server.log());
    assert_ne!(instances[0], instances[1], "{}", server.log());
    server
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_second_instance_in_one_host_serves_without_debugging() {
    let debug_port = bind_local().1;
    let server = serve_on_two_instances(&format!("listen:{debug_port}"));
    let log = server.log();
    let failure = format!("debugger: Binding the debug listener to 127.0.0.1:{debug_port} failed");
    assert_eq!(log.matches(&failure).count(), 1, "{log}");
    assert!(log.contains("Serving without debugging."), "{log}");
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_listen_on_port_0_listens_on_a_port_per_instance() {
    let server = serve_on_two_instances("listen:0");
    let log = server.log();
    let ports: Vec<&str> = log
        .split(LISTENING)
        .skip(1)
        .filter_map(|rest| rest.lines().next())
        .collect();
    assert_eq!(ports.len(), 2, "{log}");
    assert_ne!(ports[0], ports[1], "{log}");
}

#[test]
#[cfg_attr(
    not(wasm_component),
    ignore = "needs STARLING_WASM_COMPONENT: run `just test-debugger-wasm`"
)]
fn serve_retired_instance_keeps_its_session() {
    let server = Serve::new()
        .script(&source(HANDLER))
        .flags(["--debug=listen:0"])
        .wasmtime_flags(["--max-instance-reuse-count", "2"])
        .ready(Ready::Listening)
        .start()
        .expect(SKIPPED);
    assert_eq!(server.get("/"), "42");
    let mut dap = Dap::connect_tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, debug_port(&server))));
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    // The instance's second request is its last, and the third request goes to a new instance,
    // which binds a listener of its own.
    assert_eq!(server.get("/"), "42");
    assert_eq!(server.get("/"), "42");
    let log = server.log();
    assert_eq!(log.matches(LISTENING).count(), 2, "{log}");
    // The retired instance keeps the session.
    assert_eq!(dap.evaluate("1 + 1")["result"], "2");
    dap.request("disconnect", json!({}));
}
