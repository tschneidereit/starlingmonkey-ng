// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Sessions over TCP, with `--debug=listen` and `--debug=connect`.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;

use serde_json::json;
use serve_test_support::bind_local;
use serve_test_support::dap::Dap;
use serve_test_support::debuggee::{listening, write_script, Lines, Spawned, LISTENING, TIMEOUT};
use serve_test_support::scenarios;

use super::native;

/// Start `starlingmonkey --debug=<debug> <script>` with stdout and stderr piped.
fn spawn(debug: &str, script: &Path) -> Spawned {
    super::spawn([format!("--debug={debug}").as_ref(), script.as_os_str()])
}

/// Line 2 logs and line 3 returns inside `tick`, which runs every 300 ms.
const TICKS: &[&str] = &[
    "function tick(n) {",
    "  console.log(`tick ${n}`);",
    "  return n;",
    "}",
    "let n = 0;",
    "setInterval(() => tick(++n), 300);",
];

#[test]
fn listen_wait_attaches_before_the_script_runs() {
    scenarios::listen_wait_attaches_before_the_script_runs(&native());
}

#[test]
fn listen_without_wait_runs_until_a_client_attaches() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &[
            "console.log('started');",
            "setInterval(() => {",
            "  console.log('tick');",
            "}, 100);",
        ],
    );
    let (mut spawned, addr) = listening(spawn("listen:0", &script));
    let stdout = spawned.child().stdout.take().expect("piped stdout");
    Lines::read(stdout).after("started");
    let mut dap = Dap::attach_tcp(spawned, addr);
    dap.start(json!({}));
    dap.set_breakpoints(&script, &[3]);
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    assert_eq!(dap.top_frame().1, 3);
    dap.request("continue", json!({ "threadId": 1 }));
    let seen = dap.events_until("stopped");
    assert!(
        seen.iter()
            .any(|m| m["event"] == "output" && m["body"]["output"] == "tick\n"),
        "no `tick` output before the next stop: {seen:?}"
    );
    dap.request("disconnect", json!({ "terminateDebuggee": true }));
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

#[test]
fn listen_disconnect_request_closes_the_connection_and_lets_the_next_client_attach() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", TICKS);
    let (spawned, addr) = listening(spawn("listen:0,wait", &script));

    let mut first = Dap::attach_tcp(spawned, addr);
    first.start(json!({}));
    first.request("configurationDone", json!({}));
    first.request("disconnect", json!({}));
    first.wait_for_close();
    second_client_stops_on_line_3(first.take_process(), addr, &script);
}

#[test]
fn listen_detach_while_paused_lets_the_next_client_attach() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", TICKS);
    let (spawned, addr) = listening(spawn("listen:0,wait", &script));

    let mut first = Dap::attach_tcp(spawned, addr);
    first.start(json!({}));
    first.set_breakpoints(&script, &[2]);
    first.request("configurationDone", json!({}));
    assert_eq!(first.event("stopped")["reason"], "breakpoint");
    first.request("disconnect", json!({}));
    // The first client keeps its connection open.
    second_client_stops_on_line_3(first.take_process(), addr, &script);
}

/// Attach a second client to `process`, which runs [`TICKS`] in `script` and listens on `addr`,
/// stop on line 3, and terminate the debuggee.
fn second_client_stops_on_line_3(process: Spawned, addr: SocketAddr, script: &Path) {
    let mut second = Dap::attach_tcp(process, addr);
    second.start(json!({}));
    second.set_breakpoints(script, &[3]);
    second.request("configurationDone", json!({}));
    assert_eq!(second.event("stopped")["reason"], "breakpoint");
    assert_eq!(second.top_frame().1, 3);
    second.request("continue", json!({ "threadId": 1 }));
    second.request("disconnect", json!({ "terminateDebuggee": true }));
    second.event("terminated");
    assert!(second.wait_for_exit().success());
}

#[test]
fn connect_attaches_to_a_listening_client() {
    scenarios::connect_attaches_to_a_listening_client(&native());
}

/// Start `starlingmonkey --debug=connect:127.0.0.1:<port> <script>` for a client listening on a
/// port of its own, and return the process and the listener.
fn spawn_connecting(script: &Path) -> (Spawned, TcpListener) {
    let (listener, port) = bind_local();
    (
        spawn(&format!("connect:127.0.0.1:{port}"), script),
        listener,
    )
}

#[test]
fn connect_client_closing_before_configuration_leaves_output_on_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('ran');"]);
    let (mut spawned, listener) = spawn_connecting(&script);
    drop(Dap::accept(&listener));
    let (status, stdout, stderr) = spawned.wait_with_output();
    assert!(status.success(), "{status}: {stderr}");
    assert_eq!(stdout, "ran\n", "{stderr}");
    assert!(
        stderr.contains("disconnected before configuring the session, running without debugging"),
        "{stderr}"
    );
}

#[test]
fn listen_wait_keeps_waiting_after_a_client_closes_before_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('ran');"]);
    let mut spawned = spawn("listen:0,wait", &script);
    let mut stderr = Lines::read(spawned.child().stderr.take().expect("piped stderr"));
    let addr = SocketAddr::from(([127, 0, 0, 1], stderr.port_after(LISTENING)));
    // A port check, a client that gives up before configuring the session, and a request that
    // isn't DAP.
    drop(TcpStream::connect(addr).unwrap());
    let mut started = Dap::connect_tcp(addr);
    started.request("initialize", json!({ "adapterID": "test" }));
    drop(started);
    let mut http = TcpStream::connect(addr).unwrap();
    http.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    drop(http);
    let mut dap = Dap::connect_tcp(addr);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let seen = dap.events_until("terminated");
    assert!(
        seen.iter()
            .any(|m| m["event"] == "output" && m["body"]["output"] == "ran\n"),
        "{seen:?}"
    );
    drop(dap);
    assert!(spawned.wait().success());
    stderr.after(
        "debugger: the client disconnected before configuring the session, waiting for another \
         client",
    );
}

#[test]
fn connect_client_closing_while_paused_leaves_later_output_on_stdout() {
    scenarios::connect_client_closing_while_paused_leaves_later_output_on_stdout(&native());
}

#[test]
fn connect_without_listener_runs_undebugged() {
    scenarios::connect_without_listener_runs_undebugged(&native());
}

#[test]
fn listen_rejects_a_port_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('ran');"]);
    let (_taken, port) = bind_local();
    let (status, stdout, stderr) = spawn(&format!("listen:{port}"), &script).wait_with_output();
    assert!(!status.success());
    assert!(
        stderr.contains(&format!(
            "Binding the debug listener to 127.0.0.1:{port} failed"
        )),
        "{stderr}"
    );
    assert_eq!(stdout, "");
}

/// Send `terminate`, and assert that the session ends and the process exits successfully.
fn terminate_and_exit(mut dap: Dap) {
    dap.request("terminate", json!({}));
    assert_eq!(dap.event("exited")["exitCode"], 0);
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

/// Line 2 runs on every iteration of the loop, which starts after `looping` is logged.
const BUSY: &[&str] = &[
    "function tick() {",
    "  return 1;",
    "}",
    "let n = 0;",
    "console.log('looping');",
    "while (true) n += tick();",
];

#[test]
fn listen_ends_a_connection_that_sends_an_http_request() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["setInterval(() => {}, 100);"]);
    let (spawned, addr) = listening(spawn("listen:0", &script));
    let body = json!({
        "seq": 1,
        "type": "request",
        "command": "evaluate",
        "arguments": { "expression": "globalThis.hit = true", "context": "repl" },
    })
    .to_string();
    let mut http = TcpStream::connect(addr).unwrap();
    http.set_read_timeout(Some(TIMEOUT)).unwrap();
    write!(
        http,
        "POST / HTTP/1.1\r\nHost: {addr}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answer = String::new();
    http.read_to_string(&mut answer)
        .expect("the connection was not closed");
    assert!(!answer.contains(r#""request_seq":1"#), "{answer}");

    let mut dap = Dap::attach_tcp(spawned, addr);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.evaluate("globalThis.hit")["result"], "undefined");
    terminate_and_exit(dap);
}

#[test]
fn listen_rejects_requests_before_initialize() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["setInterval(() => {}, 100);"]);
    let (spawned, addr) = listening(spawn("listen:0", &script));
    let mut dap = Dap::attach_tcp(spawned, addr);
    let seq = dap.send_request(
        "evaluate",
        json!({ "expression": "globalThis.hit = true", "context": "repl" }),
    );
    let response = dap.response(seq);
    assert_eq!(response["success"], false, "{response}");
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.evaluate("globalThis.hit")["result"], "undefined");
    terminate_and_exit(dap);
}

#[test]
fn pause_stops_a_busy_loop() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", BUSY);
    let (spawned, addr) = listening(spawn("listen:0,wait", &script));
    let mut dap = Dap::attach_tcp(spawned, addr);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.wait_for_output("looping\n");
    dap.request("pause", json!({ "threadId": 1 }));
    assert_eq!(dap.event("stopped")["reason"], "pause");
    // The pause stops at the next step of whichever frame runs when it arrives.
    let top = dap.top_frame();
    assert!(
        [("(module)".to_string(), 6), ("tick".to_string(), 2)].contains(&top),
        "{top:?}"
    );
    terminate_and_exit(dap);
}

#[test]
fn terminate_ends_a_busy_loop() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["let n = 0;", "while (true) n++;"]);
    let (spawned, addr) = listening(spawn("listen:0,wait", &script));
    let mut dap = Dap::attach_tcp(spawned, addr);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    terminate_and_exit(dap);
}

#[test]
fn content_code_does_not_run_after_terminate_while_paused() {
    scenarios::content_code_does_not_run_after_terminate_while_paused(&native());
}
