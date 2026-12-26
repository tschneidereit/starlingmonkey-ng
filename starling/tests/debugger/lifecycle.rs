// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! How sessions start and end: clients that go away, clients that stay silent, a second client,
//! clients that attach to code that doesn't return to the event loop, and failures before a
//! session starts.

use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::json;
use serve_test_support::bind_local;
use serve_test_support::dap::Dap;
use serve_test_support::debuggee::{
    get, listening, write_script, Lines, Spawned, LISTENING, TIMEOUT,
};

use super::{spawn, spawn_dap, spawn_dap_with_args, STARLINGMONKEY};

/// The time a client of a `listen` or `connect` session has for its first message, as the
/// debugger defines it, plus a margin.
const HANDSHAKE: Duration = Duration::from_secs(12);

/// Start `starlingmonkey --debug=<debug> <args> <script>` with stdout and stderr piped.
fn spawn_with(debug: &str, args: &[&str], script: &Path) -> Spawned {
    spawn(
        [format!("--debug={debug}")]
            .into_iter()
            .chain(args.iter().map(|arg| arg.to_string()))
            .chain([script.to_str().unwrap().to_string()]),
    )
}

/// Wait until `spawned` exits, and return its exit status. Panics if it runs for longer than
/// `within`.
fn exits_within(spawned: &mut Spawned, within: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + within;
    loop {
        if let Some(status) = spawned.try_wait() {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "the process still runs after {within:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn stdin_ending_terminates_a_script_that_does_not_end() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["setInterval(() => {}, 50);"]);
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.close_sending();
    let mut process = dap.take_process();
    assert!(exits_within(&mut process, TIMEOUT).success());
}

#[test]
fn stdin_ending_while_paused_terminates_the_script() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["debugger;", "setInterval(() => {}, 50);"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    dap.close_sending();
    assert_eq!(dap.event("exited")["exitCode"], 0);
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

#[test]
fn stdin_ending_after_a_detach_lets_the_script_finish() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["setTimeout(() => console.log('late'), 300);"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.request("disconnect", json!({}));
    dap.close_sending();
    let seen = dap.events_until("terminated");
    assert!(
        seen.iter()
            .any(|m| m["event"] == "output" && m["body"]["output"] == "late\n"),
        "{seen:?}"
    );
    assert!(dap.wait_for_exit().success());
}

/// A server whose handler on line 2 stops at a `debugger;` statement.
const STOPPING_HANDLER: &[&str] = &[
    "addEventListener('fetch', (event) => {",
    "  debugger;",
    "  event.respondWith(new Response('42'));",
    "});",
];

/// Start a server for `script` with `--debug=stdio`, and return the client and the server's port.
fn stdio_server(script: &Path) -> (Dap, u16) {
    // The port is free once the listener is dropped. The server binds it before the session
    // starts, so the line naming it doesn't reach the client.
    let port = bind_local().1;
    let mut command = Command::new(STARLINGMONKEY);
    command.arg(format!("--serve={port}"));
    let mut dap = Dap::spawn(command, &[script.to_str().unwrap()]);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    (dap, port)
}

#[test]
fn terminate_while_paused_in_a_stdio_server_ends_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", STOPPING_HANDLER);
    let (mut dap, port) = stdio_server(&script);
    let response = get(port);
    dap.event("stopped");
    dap.request("terminate", json!({}));
    dap.event("terminated");
    drop(response);
    let mut process = dap.take_process();
    assert!(exits_within(&mut process, TIMEOUT).success());
}

#[test]
fn detaching_from_a_stdio_server_ends_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", STOPPING_HANDLER);
    let (mut dap, _) = stdio_server(&script);
    dap.request("disconnect", json!({}));
    let mut process = dap.take_process();
    assert!(exits_within(&mut process, TIMEOUT).success());
}

#[test]
fn initializer_script_runs_after_the_session_is_configured() {
    let dir = tempfile::tempdir().unwrap();
    let init = write_script(
        dir.path(),
        "init.js",
        &["var fromInit = 1;", "console.log('init ran');"],
    );
    let script = write_script(dir.path(), "main.mjs", &["console.log('main ran');"]);
    let mut dap = spawn_dap_with_args(&["-i", init.to_str().unwrap(), script.to_str().unwrap()]);
    dap.start(json!({}));
    dap.set_breakpoints(&init, &[2]);
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    assert_eq!(dap.top_frame().1, 2);
    dap.request("continue", json!({ "threadId": 1 }));
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "init ran\nmain ran\n");
}

#[test]
fn a_client_attaches_to_code_that_does_not_return_to_the_event_loop() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &[
            "setTimeout(() => {",
            "  console.log('looping');",
            "  let n = 0;",
            "  while (true) n++;",
            "}, 0);",
        ],
    );
    let mut spawned = spawn_with("listen:0", &[], &script);
    let mut stdout = Lines::read(spawned.child().stdout.take().expect("piped stdout"));
    let (spawned, addr) = listening(spawned);
    stdout.after("looping");
    let mut dap = Dap::attach_tcp(spawned, addr);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.request("pause", json!({ "threadId": 1 }));
    assert_eq!(dap.event("stopped")["reason"], "pause");
    assert_eq!(dap.top_frame().1, 4);
    dap.request("terminate", json!({}));
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

#[test]
fn a_second_client_is_refused_while_one_is_attached() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["setInterval(() => {}, 50);"]);
    let (spawned, addr) = listening(spawn_with("listen:0", &[], &script));
    let mut first = Dap::attach_tcp(spawned, addr);
    first.start(json!({}));
    first.request("configurationDone", json!({}));
    let mut second = Dap::connect_tcp(addr);
    let refused = second.failure("initialize", json!({ "adapterID": "test" }));
    assert!(
        refused.contains("Another debug client is attached"),
        "{refused}"
    );
    second.wait_for_close();
    assert_eq!(first.evaluate("1 + 1")["result"], "2");
    first.request("terminate", json!({}));
    first.event("terminated");
    assert!(first.wait_for_exit().success());
}

#[test]
fn a_silent_client_doesnt_hold_a_listen_wait_session() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('ran');"]);
    let mut spawned = spawn_with("listen:0,wait", &[], &script);
    let mut stderr = Lines::read(spawned.child().stderr.take().expect("piped stderr"));
    let port = stderr.port_after(LISTENING);
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let silent = TcpStream::connect(addr).unwrap();
    silent.set_read_timeout(Some(HANDSHAKE)).unwrap();
    let mut rest = Vec::new();
    // The debugger closes the silent connection once its handshake time is over.
    assert_eq!((&silent).read_to_end(&mut rest).unwrap(), 0);
    assert!(stderr
        .after("debugger: the client sent no message within 10 s")
        .contains("closing the connection"));
    let mut dap = Dap::attach_tcp(spawned, addr);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "ran\n");
}

#[test]
fn a_silent_connect_peer_lets_the_script_run_undebugged() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('ran');"]);
    let (listener, port) = bind_local();
    let mut spawned = spawn_with(&format!("connect:127.0.0.1:{port}"), &[], &script);
    let (_peer, _) = listener.accept().unwrap();
    let status = exits_within(&mut spawned, HANDSHAKE + TIMEOUT);
    let (_, stdout, stderr) = spawned.wait_with_output();
    assert!(status.success(), "{stderr}");
    assert_eq!(stdout, "ran\n");
    assert!(
        stderr.contains("the client sent no message within 10 s"),
        "{stderr}"
    );
}

#[test]
fn output_stays_on_stdout_until_a_client_sends_initialize() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &[
            "let n = 0;",
            "setInterval(() => console.log(`tick ${++n}`), 50);",
        ],
    );
    let mut spawned = spawn_with("listen:0", &[], &script);
    let mut stdout = Lines::read(spawned.child().stdout.take().expect("piped stdout"));
    let (spawned, addr) = listening(spawned);
    stdout.after("tick 1");
    let silent = TcpStream::connect(addr).unwrap();
    // Ticks keep arriving on stdout while the connected client hasn't sent `initialize`.
    for _ in 0..3 {
        stdout.after("tick");
    }
    drop(silent);
    drop(spawned);
}

#[test]
fn a_failed_start_is_reported_to_a_stdio_client() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", STOPPING_HANDLER);
    let (_taken, port) = bind_local();
    let mut command = Command::new(STARLINGMONKEY);
    command.arg(format!("--serve={port}"));
    let mut dap = Dap::spawn(command, &[script.to_str().unwrap()]);
    let failure = dap.failure("initialize", json!({ "adapterID": "test" }));
    assert!(
        failure.contains(&format!("Failed to bind 127.0.0.1:{port}")),
        "{failure}"
    );
    assert!(!dap.wait_for_exit().success());
}

#[test]
fn a_source_map_that_is_a_fifo_is_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("main.mjs.map");
    let path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: `path` is a valid C string.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["console.log('ran');", "//# sourceMappingURL=main.mjs.map"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let finished = dap.run_to_end();
    assert!(
        finished.output.starts_with("Ignored the source map of ")
            && finished.output.ends_with("\nran\n"),
        "{}",
        finished.output
    );
}

#[test]
fn terminate_interrupts_an_evaluation_that_does_not_return() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["debugger;", "console.log('after');"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    dap.event("stopped");
    let frame = dap.frame_ids()[0].clone();
    let evaluation = dap.send_request(
        "evaluate",
        json!({ "expression": "while (true) {}", "context": "repl", "frameId": frame }),
    );
    // The evaluation has started once the debuggee runs it, so the request follows a moment later.
    std::thread::sleep(Duration::from_millis(200));
    let terminate = dap.send_request("terminate", json!({}));
    let failed = dap.response(evaluation);
    assert_eq!(failed["success"], false, "{failed}");
    assert_eq!(failed["message"], "Evaluation interrupted");
    assert_eq!(dap.response(terminate)["success"], true);
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

/// Terminating a `--node-compat` debuggee ends the process with 0 without running more of its code,
/// also if a `beforeExit` listener keeps starting timers, if work is left, or if the script's top
/// level is still running.
#[test]
fn terminate_while_paused_ends_a_node_compat_script() {
    for stopping in [
        "setInterval(() => { debugger; }, 10);",
        "setTimeout(() => { debugger; }, 1); await new Promise(() => {});",
        "debugger;",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let script = write_script(
            dir.path(),
            "main.mjs",
            &[
                "process.on('beforeExit', () => { console.log('ran'); setTimeout(() => {}, 1); });",
                "process.on('exit', () => { console.log('ran'); process.exitCode = 3; });",
                "process.on('uncaughtException', () => console.log('ran'));",
                stopping,
            ],
        );
        let mut dap = spawn_dap_with_args(&["--node-compat", script.to_str().unwrap()]);
        dap.start(json!({}));
        dap.request("configurationDone", json!({}));
        dap.event("stopped");
        let terminate = dap.send_request("terminate", json!({}));
        assert_eq!(dap.response(terminate)["success"], true, "{stopping}");
        let seen = dap.events_until("terminated");
        assert!(
            !seen.iter().any(|message| message["event"] == "output"),
            "{stopping}: {seen:?}"
        );
        let mut process = dap.take_process();
        assert!(exits_within(&mut process, TIMEOUT).success(), "{stopping}");
    }
}

#[test]
fn pause_interrupts_a_running_evaluation_and_then_pauses() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["let n = 0;", "setInterval(() => {", "  n++;", "}, 20);"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let evaluation = dap.send_request(
        "evaluate",
        json!({ "expression": "while (true) {}", "context": "repl" }),
    );
    std::thread::sleep(Duration::from_millis(200));
    dap.send_request("pause", json!({ "threadId": 1 }));
    let failed = dap.response(evaluation);
    assert_eq!(failed["message"], "Evaluation interrupted", "{failed}");
    assert_eq!(dap.event("stopped")["reason"], "pause");
    let (name, _) = dap.top_frame();
    assert!(!name.contains("eval"), "{name}");
    dap.request("terminate", json!({}));
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

#[test]
fn pause_during_a_looping_condition_stops_in_the_script() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.mjs",
        &["let n = 0;", "setInterval(() => {", "  n++;", "}, 20);"],
    );
    let mut dap = spawn_dap(&script);
    dap.start(json!({}));
    dap.request(
        "setBreakpoints",
        json!({
            "source": { "path": script },
            "breakpoints": [{ "line": 3, "condition": "(() => { while (true); })()" }],
        }),
    );
    dap.request("configurationDone", json!({}));
    std::thread::sleep(Duration::from_millis(300));
    dap.request("pause", json!({ "threadId": 1 }));
    assert_eq!(dap.event("stopped")["reason"], "pause");
    let (name, line) = dap.top_frame();
    assert!(!name.contains("eval"), "{name}:{line}");
    dap.request("terminate", json!({}));
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}
