// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! End-to-end tests of the `starling-dap-relay` component under `wasmtime run`, bridging a native
//! `starlingmonkey --debug=connect` debuggee to a DAP client over stdio or TCP.
//!
//! Ignored unless `STARLING_DAP_RELAY` names the relay component, which needs `wasmtime` on PATH.
//! `just test-dap-relay` builds the relay and runs the suite.

#![cfg(not(target_arch = "wasm32"))]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use serve_test_support::dap::Dap;
use serve_test_support::debuggee::{
    dap_relay, get, spawn_fully_piped, spawn_piped, write_script, Lines, Spawned, HANDLER, SERVING,
    TIMEOUT,
};

/// Line 2 logs `x 1`.
const LOG_X: &[&str] = &["const x = 1;", "console.log(`x ${x}`);"];

/// The usage line the relay prints for `--help` and after an invalid argument.
const USAGE: &str = "usage: starling-dap-relay [--instance <addr>:<port>] [--client <port>]";

/// Prefix of the line the relay prints once it listens for instances.
const INSTANCES: &str = "relay listening for instances on 127.0.0.1:";

/// Prefix of the line the relay prints once it listens for the DAP client.
const CLIENT: &str = "relay listening for the client on 127.0.0.1:";

/// Start `relay` under `wasmtime run -Sinherit-network=y` with `args`, and return it with the
/// lines of its stderr. Its stdin, stdout and stderr are piped.
fn spawn_relay(relay: &Path, args: &[&str]) -> (Spawned, Lines) {
    let mut command = Command::new("wasmtime");
    command
        .arg("run")
        .arg("-Sinherit-network=y")
        .arg(relay)
        .args(args);
    let mut spawned = spawn_fully_piped(command);
    let stderr = Lines::read(spawned.child().stderr.take().expect("piped stderr"));
    (spawned, stderr)
}

/// Start `relay` with `--instance 127.0.0.1:0`, and return a DAP client on its stdio, the port it
/// listens on for instances, and the lines of its stderr.
fn relay_on_stdio(relay: &Path) -> (Dap, u16, Lines) {
    let (mut spawned, mut stderr) = spawn_relay(relay, &["--instance", "127.0.0.1:0"]);
    let port = stderr.port_after(INSTANCES);
    let child = spawned.child();
    let stdout = child.stdout.take().expect("piped stdout");
    let stdin = child.stdin.take().expect("piped stdin");
    (Dap::from_streams(spawned, stdout, stdin), port, stderr)
}

/// Start `starlingmonkey --debug=connect:127.0.0.1:<port> <script>`.
fn spawn_debuggee(port: u16, script: &Path) -> Spawned {
    let mut command = Command::new(env!("CARGO_BIN_EXE_starlingmonkey"));
    command
        .arg(format!("--debug=connect:127.0.0.1:{port}"))
        .arg(script);
    spawn_piped(command)
}

/// Connect to the relay's instance listener on `port`, as a debuggee does. Reads from the stream
/// fail after [`TIMEOUT`].
fn connect_instance(port: u16) -> TcpStream {
    let instance = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    instance.set_read_timeout(Some(TIMEOUT)).unwrap();
    instance
}

/// Read the next message the relay sends to the instance from `reader`, a reader of a stream
/// [`connect_instance`] returned, or `None` once the relay closed the connection. Panics if
/// neither happens within [`TIMEOUT`].
fn read_from_relay(reader: &mut impl BufRead) -> Option<String> {
    dap_framing::read_message(reader)
        .unwrap_or_else(|error| panic!("reading from the relay failed: {error}"))
}

/// Wait for `spawned` to exit, assert that it succeeded, and return its stdout and stderr.
fn succeeded(spawned: &mut Spawned) -> (String, String) {
    let (status, stdout, stderr) = spawned.wait_with_output();
    assert!(status.success(), "{status}: {stderr}");
    (stdout, stderr)
}

/// The `terminated` event the relay sends when the instance disconnects.
fn relay_terminated() -> Value {
    json!({ "seq": 1, "type": "event", "event": "terminated" })
}

/// Set a breakpoint on line 2 of `script`, which runs [`LOG_X`], stop there, and continue.
fn stop_on_line_2_and_continue(dap: &mut Dap, script: &Path) {
    dap.start(json!({}));
    dap.set_breakpoints(script, &[2]);
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    assert_eq!(dap.top_frame().1, 2);
    dap.request("continue", json!({ "threadId": 1 }));
}

/// Collect the text of `output` events until the debuggee's `terminated` event. Then assert that
/// the relay's `terminated` event follows and that the relay exits with status 0.
fn finish(dap: &mut Dap) -> String {
    let output = dap
        .events_until("terminated")
        .iter()
        .filter(|message| message["event"] == "output")
        .map(|message| message["body"]["output"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(dap.events_until("terminated"), [relay_terminated()]);
    assert!(dap.wait_for_exit().success());
    output
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn relays_a_breakpoint_session_over_stdio() {
    let Some(relay) = dap_relay() else { return };
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", LOG_X);
    let (mut dap, port, _stderr) = relay_on_stdio(&relay);
    let mut debuggee = spawn_debuggee(port, &script);
    stop_on_line_2_and_continue(&mut dap, &script);
    assert_eq!(finish(&mut dap), "x 1\n");
    succeeded(&mut debuggee);
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn relays_a_breakpoint_session_to_a_client_port() {
    let Some(relay) = dap_relay() else { return };
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", LOG_X);
    let (mut spawned, mut stderr) =
        spawn_relay(&relay, &["--instance", "127.0.0.1:0", "--client", "0"]);
    let instance_port = stderr.port_after(INSTANCES);
    let client_port = stderr.port_after(CLIENT);
    // The relay doesn't read stdin in this mode, so closing it has no effect.
    drop(spawned.child().stdin.take());
    let mut dap = Dap::attach_tcp(
        spawned,
        SocketAddr::from((Ipv4Addr::LOCALHOST, client_port)),
    );
    let mut debuggee = spawn_debuggee(instance_port, &script);
    stop_on_line_2_and_continue(&mut dap, &script);
    assert_eq!(finish(&mut dap), "x 1\n");
    succeeded(&mut debuggee);
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn closes_a_second_instance_which_runs_undebugged() {
    let Some(relay) = dap_relay() else { return };
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", LOG_X);
    let second_script = write_script(dir.path(), "second.mjs", &["console.log('second');"]);
    let (mut dap, port, mut relay_stderr) = relay_on_stdio(&relay);
    let mut debuggee = spawn_debuggee(port, &script);
    dap.start(json!({}));
    dap.set_breakpoints(&script, &[2]);
    dap.request("configurationDone", json!({}));
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");

    let (stdout, stderr) = succeeded(&mut spawn_debuggee(port, &second_script));
    relay_stderr.after("relay: closed the connection of another instance from 127.0.0.1:");
    assert_eq!(stdout, "second\n", "{stderr}");
    assert!(
        stderr.contains(&format!(
            "the client at 127.0.0.1:{port} disconnected before configuring the session, \
             running without debugging"
        )),
        "{stderr}"
    );

    assert_eq!(dap.top_frame().1, 2);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(finish(&mut dap), "x 1\n");
    succeeded(&mut debuggee);
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn instance_disconnect_sends_terminated_and_exits() {
    let Some(relay) = dap_relay() else { return };
    let (mut dap, port, _stderr) = relay_on_stdio(&relay);
    let mut instance = connect_instance(port);

    let event =
        json!({ "seq": 1, "type": "event", "event": "output", "body": { "output": "hi\n" } });
    dap_framing::write_message(&mut instance, &event.to_string()).unwrap();
    assert_eq!(dap.event("output")["output"], "hi\n");

    let seq = dap.send_request("threads", json!({}));
    let request = read_from_relay(&mut BufReader::new(&instance)).expect("a request");
    let request: Value = serde_json::from_str(&request).unwrap();
    assert_eq!(request["seq"], seq);
    assert_eq!(request["command"], "threads");

    drop(instance);
    assert_eq!(dap.events_until("terminated"), [relay_terminated()]);
    assert!(dap.wait_for_exit().success());
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn instance_disconnect_inside_a_message_drops_the_partial_message() {
    let Some(relay) = dap_relay() else { return };
    let (mut dap, port, mut stderr) = relay_on_stdio(&relay);
    let mut instance = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    stderr.after("relay: an instance connected from 127.0.0.1:");
    instance
        .write_all(b"Content-Length: 100\r\n\r\n{\"seq\":1,")
        .unwrap();
    drop(instance);
    assert_eq!(dap.events_until("terminated"), [relay_terminated()]);
    assert!(dap.wait_for_exit().success());
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn instance_messages_sent_after_the_client_input_ended_are_forwarded() {
    let Some(relay) = dap_relay() else { return };
    let (mut dap, port, _stderr) = relay_on_stdio(&relay);
    let mut instance = connect_instance(port);
    let seq = dap.send_request("disconnect", json!({}));
    dap.close_sending();
    let mut reader = BufReader::new(&instance);
    assert!(read_from_relay(&mut reader).is_some());
    assert_eq!(read_from_relay(&mut reader), None);
    let response = json!({
        "seq": 1,
        "type": "response",
        "request_seq": seq,
        "command": "disconnect",
        "success": true,
    });
    dap_framing::write_message(&mut instance, &response.to_string()).unwrap();
    drop(instance);
    assert_eq!(dap.response(seq)["success"], true);
    assert_eq!(dap.events_until("terminated"), [relay_terminated()]);
    assert!(dap.wait_for_exit().success());
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn client_output_failure_exits_with_an_error() {
    let Some(relay) = dap_relay() else { return };
    let (mut dap, port, mut stderr) = relay_on_stdio(&relay);
    let mut instance = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    dap.stop_reading();
    let event =
        json!({ "seq": 1, "type": "event", "event": "output", "body": { "output": "hi\n" } });
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        // Errors are expected once the relay exited and closed the connection.
        let _ = dap_framing::write_message(&mut instance, &event.to_string());
        if let Some(status) = dap.try_exit_status() {
            break status;
        }
        assert!(Instant::now() < deadline, "the relay did not exit");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    stderr.after("relay: writing to stdout failed: ");
}

/// The instance keeps its sending side open, so the relay exits once it gave up forwarding the
/// instance's messages, which it does at most 2 s after it closed the instance's input.
#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn client_eof_closes_the_instance_connection_and_exits_within_2_s() {
    let Some(relay) = dap_relay() else { return };
    let (mut dap, port, _stderr) = relay_on_stdio(&relay);
    let instance = connect_instance(port);
    dap.close_sending();
    assert_eq!(read_from_relay(&mut BufReader::new(&instance)), None);
    let closed = Instant::now();
    assert!(dap.wait_for_exit().success());
    let elapsed = closed.elapsed();
    assert!(
        elapsed < Duration::from_secs(4),
        "the relay exited {elapsed:?} after it closed the instance's input"
    );
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn client_port_eof_closes_the_instance_connection_and_exits() {
    let Some(relay) = dap_relay() else { return };
    let (spawned, mut stderr) =
        spawn_relay(&relay, &["--instance", "127.0.0.1:0", "--client", "0"]);
    let instance_port = stderr.port_after(INSTANCES);
    let client_port = stderr.port_after(CLIENT);
    let mut dap = Dap::attach_tcp(
        spawned,
        SocketAddr::from((Ipv4Addr::LOCALHOST, client_port)),
    );
    let instance = connect_instance(instance_port);
    dap.close_sending();
    assert_eq!(read_from_relay(&mut BufReader::new(&instance)), None);
    assert!(dap.wait_for_exit().success());
}

/// Fails if another process holds port 9230.
#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn listens_for_instances_on_127_0_0_1_9230_by_default() {
    let Some(relay) = dap_relay() else { return };
    let (_spawned, mut stderr) = spawn_relay(&relay, &[]);
    let line = stderr.after("relay");
    assert_eq!(
        line, " listening for instances on 127.0.0.1:9230",
        "the relay could not listen on port 9230, which this test needs"
    );
    TcpStream::connect((Ipv4Addr::LOCALHOST, 9230)).unwrap();
    stderr.after("relay: an instance connected from 127.0.0.1:");
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn rejects_invalid_arguments() {
    let Some(relay) = dap_relay() else { return };
    let cases: &[(&[&str], &str)] = &[
        (&["--bogus"], "unknown argument `--bogus`"),
        (&["--client"], "`--client` needs a value"),
        (&["--client", "70000"], "`--client 70000` is not a port"),
        (
            &["--client", "0", "--client", "0"],
            "`--client` is given twice",
        ),
        (
            &["--instance", "localhost:9230"],
            "`--instance localhost:9230` is not <ip>:<port> with an IP address, such as \
             127.0.0.1:9230 or [::1]:9230",
        ),
    ];
    for (args, error) in cases {
        let (mut spawned, stderr) = spawn_relay(&relay, args);
        assert_eq!(
            stderr.until_end(),
            [format!("relay: {error}"), USAGE.to_string()],
            "{args:?}"
        );
        assert!(!spawned.wait().success());
    }
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn help_prints_the_usage() {
    let Some(relay) = dap_relay() else { return };
    for flag in ["--help", "-h"] {
        let (mut spawned, stderr) = spawn_relay(&relay, &[flag]);
        let stdout = Lines::read(spawned.child().stdout.take().expect("piped stdout"));
        assert_eq!(stdout.until_end(), [USAGE]);
        assert_eq!(stderr.until_end(), Vec::<String>::new());
        assert!(spawned.wait().success());
    }
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn help_with_a_closed_stdout_fails_without_a_trap() {
    let Some(relay) = dap_relay() else { return };
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = Command::new("wasmtime")
        .args(["run", "-Sinherit-network=y"])
        .arg(&relay)
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(writer)
        .output()
        .unwrap();
    assert!(!output.status.success());
    // A trap prints wasmtime's error and the backtrace to stderr.
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn relays_after_its_stderr_closed() {
    let Some(relay) = dap_relay() else { return };
    let mut command = Command::new("wasmtime");
    command
        .args(["run", "-Sinherit-network=y"])
        .arg(&relay)
        .args(["--instance", "127.0.0.1:0"]);
    let mut spawned = spawn_fully_piped(command);
    let child = spawned.child();
    let mut stderr = BufReader::new(child.stderr.take().expect("piped stderr"));
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    let port = line
        .trim_end()
        .strip_prefix(INSTANCES)
        .and_then(|port| port.parse().ok())
        .unwrap_or_else(|| panic!("not the listening line: {line:?}"));
    // The relay reports the instance's connection to the closed stderr.
    drop(stderr);
    let stdout = child.stdout.take().expect("piped stdout");
    let stdin = child.stdin.take().expect("piped stdin");
    let mut dap = Dap::from_streams(spawned, stdout, stdin);
    let mut instance = connect_instance(port);

    let event =
        json!({ "seq": 1, "type": "event", "event": "output", "body": { "output": "hi\n" } });
    dap_framing::write_message(&mut instance, &event.to_string()).unwrap();
    assert_eq!(dap.event("output")["output"], "hi\n");
    drop(instance);
    assert_eq!(dap.events_until("terminated"), [relay_terminated()]);
    assert!(dap.wait_for_exit().success());
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn listens_for_instances_on_ipv6() {
    let Some(relay) = dap_relay() else { return };
    TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap_or_else(|error| {
        panic!("this test needs IPv6 loopback, and binding [::1] failed: {error}")
    });
    let (_spawned, mut stderr) = spawn_relay(&relay, &["--instance", "[::1]:0"]);
    let port = stderr.port_after("relay listening for instances on [::1]:");
    TcpStream::connect((Ipv6Addr::LOCALHOST, port)).unwrap();
    stderr.after("relay: an instance connected from [::1]:");
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn an_instance_message_longer_than_16_mib_ends_the_session() {
    let Some(relay) = dap_relay() else { return };
    let (mut dap, port, mut stderr) = relay_on_stdio(&relay);
    let mut instance = connect_instance(port);
    stderr.after("relay: an instance connected from 127.0.0.1:");
    instance
        .write_all(b"Content-Length: 16777217\r\n\r\n{")
        .unwrap();
    assert_eq!(dap.events_until("terminated"), [relay_terminated()]);
    assert!(dap.wait_for_exit().success());
    stderr.after("relay: ended the instance connection: ");
    let mut rest = Vec::new();
    // The relay closed the connection, which a read reports as its end or as a reset.
    let _ = instance.read_to_end(&mut rest);
}

/// A debuggee started with `--serve` and `connect` is bridged for the connection it makes at
/// startup. Once the session ends, the relay exits, and the next request finds no listener and is
/// served without debugging.
#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn relays_the_startup_session_of_a_server_which_then_serves_undebugged() {
    let Some(relay) = dap_relay() else { return };
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let (mut dap, port, _relay_stderr) = relay_on_stdio(&relay);
    let mut command = Command::new(env!("CARGO_BIN_EXE_starlingmonkey"));
    command
        .arg("--serve=0")
        .arg(format!("--debug=connect:127.0.0.1:{port}"))
        .arg(&script);
    let mut server = spawn_piped(command);
    let mut server_stderr = Lines::read(server.child().stderr.take().expect("piped stderr"));

    dap.start(json!({}));
    dap.set_breakpoints(&script, &[2]);
    dap.request("configurationDone", json!({}));
    let server_port = server_stderr.port_after(SERVING);
    let response = get(server_port);
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    assert_eq!(dap.top_frame().1, 2);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(response.join().unwrap(), "42");

    dap.request("disconnect", json!({}));
    let seen = dap.events_until("terminated");
    assert_eq!(seen.last(), Some(&relay_terminated()), "{seen:?}");
    assert!(dap.wait_for_exit().success());

    assert_eq!(get(server_port).join().unwrap(), "42");
    server_stderr.after(&format!("debugger: no client at 127.0.0.1:{port}"));
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn client_eof_before_an_instance_connects_exits() {
    let relay = dap_relay().expect("STARLING_DAP_RELAY is set");
    let (mut dap, _port, mut stderr) = relay_on_stdio(&relay);
    dap.close_sending();
    assert!(dap.wait_for_exit().success());
    stderr.after("relay: the client's input ended before an instance connected");
}

#[test]
#[cfg_attr(
    not(dap_relay),
    ignore = "needs STARLING_DAP_RELAY: run `just test-dap-relay`"
)]
fn requests_sent_before_an_instance_connects_reach_it() {
    let relay = dap_relay().expect("STARLING_DAP_RELAY is set");
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('ran');"]);
    let (mut dap, port, _stderr) = relay_on_stdio(&relay);
    let initialize = dap.send_request("initialize", json!({ "adapterID": "test" }));
    let _debuggee = spawn_debuggee(port, &script);
    assert_eq!(dap.response(initialize)["success"], true);
    dap.request("launch", json!({}));
    dap.request("configurationDone", json!({}));
    assert_eq!(finish(&mut dap), "ran\n");
}
