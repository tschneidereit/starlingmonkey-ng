// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Sessions of `starlingmonkey --serve`, with HTTP requests to the server.

use std::ffi::OsStr;
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;
use serve_test_support::dap::{accept_within, Dap};
use serve_test_support::debuggee::{
    get, get_path, pausing_handler, refuse, refusing_port, stop_in_handler_and_continue,
    write_script, Lines, Spawned, HANDLER, LISTENING, PAUSING_RESPONSE, SERVING, TIMEOUT,
};
use serve_test_support::{
    bind_local, full_request_within, read_one_response, start_held_upstream, start_upstream,
    wasm_serve, PATIENCE,
};

/// Start `starlingmonkey --serve=0 --debug=<debug> <args> <script>`, and return the process and
/// the lines of its stderr.
fn spawn_server(args: &[&str], debug: &str, script: &Path) -> (Spawned, Lines) {
    spawn_server_on(0, args, debug, script)
}

/// Like [`spawn_server`], but serving on `port`.
fn spawn_server_on(port: u16, args: &[&str], debug: &str, script: &Path) -> (Spawned, Lines) {
    let mut spawned = super::spawn(
        [format!("--serve={port}"), format!("--debug={debug}")]
            .iter()
            .map(OsStr::new)
            .chain(args.iter().map(OsStr::new))
            .chain([script.as_os_str()]),
    );
    let stderr = Lines::read(spawned.child().stderr.take().expect("piped stderr"));
    (spawned, stderr)
}

/// Start a server for `script` with `--debug=listen:0,wait` and `args`, attach to it, set
/// breakpoints on `lines`, and configure the session. Returns the client, the server's port and the
/// lines of its stderr once the server listens.
fn attach_to_server(script: &Path, args: &[&str], lines: &[u32]) -> (Dap, u16, Lines) {
    attach_to_server_with(script, args, |dap| {
        dap.set_breakpoints(script, lines);
    })
}

/// Like [`attach_to_server`], but with `before_configuration` in place of setting breakpoints.
fn attach_to_server_with(
    script: &Path,
    args: &[&str],
    before_configuration: impl FnOnce(&mut Dap),
) -> (Dap, u16, Lines) {
    let (spawned, mut stderr) = spawn_server(args, "listen:0,wait", script);
    let debug_port = stderr.port_after(LISTENING);
    let mut dap = Dap::attach_tcp(spawned, SocketAddr::from((Ipv4Addr::LOCALHOST, debug_port)));
    dap.start(json!({}));
    before_configuration(&mut dap);
    dap.request("configurationDone", json!({}));
    let port = stderr.port_after(SERVING);
    (dap, port, stderr)
}

/// Returns a port on 127.0.0.1 that nothing listens on.
fn free_port() -> u16 {
    bind_local().1
}

/// Send `GET /` to the server on `port`, which binds its port before the session is configured,
/// and assert that no response arrives within 500 ms. Returns the thread of the request.
fn get_unanswered(port: u16) -> std::thread::JoinHandle<String> {
    let response = get(port);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !response.is_finished(),
        "the server answered before configurationDone"
    );
    response
}

fn terminate(mut dap: Dap) {
    dap.request("disconnect", json!({ "terminateDebuggee": true }));
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
}

/// The `connect` timeout in milliseconds of the tests that wait until a connection is attempted
/// again.
const RETRY_MS: u64 = 300;

/// The number of `lines` that report a failed `connect`.
fn connect_failures(lines: &[String]) -> usize {
    lines
        .iter()
        .filter(|line| line.contains("running without debugging"))
        .count()
}

#[test]
fn pauses_in_the_fetch_handler() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let (mut dap, port, _stderr) = attach_to_server(&script, &[], &[2]);
    stop_in_handler_and_continue(&mut dap, port);
    terminate(dap);
}

#[test]
fn isolated_breakpoints_stop_in_every_request() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let (mut dap, port, _stderr) = attach_to_server(&script, &["--serve-isolated"], &[2]);
    stop_in_handler_and_continue(&mut dap, port);
    stop_in_handler_and_continue(&mut dap, port);
    dap.set_breakpoints(&script, &[3]);
    let response = get(port);
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    assert_eq!(dap.top_frame().1, 3);
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(response.join().unwrap(), "42");
    terminate(dap);
}

#[test]
fn debugs_over_stdio() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let mut dap =
        super::spawn_dap_with_args(&["--serve=0", script.to_str().expect("UTF-8 script path")]);
    dap.start(json!({}));
    dap.set_breakpoints(&script, &[2]);
    dap.request("configurationDone", json!({}));
    // The session sends what the process writes to stderr as `output` events, which can split
    // a line.
    let mut output = String::new();
    let port = loop {
        output.push_str(dap.event("output")["output"].as_str().unwrap_or_default());
        let rest = output.split_once(SERVING).map(|(_, rest)| rest);
        if let Some((port, _)) = rest.and_then(|rest| rest.split_once('\n')) {
            break port.parse().expect("a port number");
        }
    };
    stop_in_handler_and_continue(&mut dap, port);
    terminate(dap);
}

#[test]
fn listen_wait_starts_the_server_after_configuration_done() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let port = free_port();
    let (spawned, mut stderr) = spawn_server_on(port, &[], "listen:0,wait", &script);
    let debug_port = stderr.port_after(LISTENING);
    let mut dap = Dap::attach_tcp(spawned, SocketAddr::from((Ipv4Addr::LOCALHOST, debug_port)));
    dap.start(json!({}));
    let response = get_unanswered(port);
    dap.request("configurationDone", json!({}));
    assert_eq!(stderr.port_after(SERVING), port);
    assert_eq!(response.join().unwrap(), "42");
    terminate(dap);
}

#[test]
fn stdio_starts_the_server_after_configuration_done() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let port = free_port();
    let mut dap = super::spawn_dap_with_args(&[
        &format!("--serve={port}"),
        script.to_str().expect("UTF-8 script path"),
    ]);
    dap.start(json!({}));
    let response = get_unanswered(port);
    dap.request("configurationDone", json!({}));
    assert_eq!(response.join().unwrap(), "42");
}

#[test]
fn listen_without_wait_serves_before_a_client_attaches() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let (spawned, mut stderr) = spawn_server(&[], "listen:0", &script);
    let debug_port = stderr.port_after(LISTENING);
    let port = stderr.port_after(SERVING);
    assert_eq!(get(port).join().unwrap(), "42");
    let mut dap = Dap::attach_tcp(spawned, SocketAddr::from((Ipv4Addr::LOCALHOST, debug_port)));
    dap.start(json!({}));
    let breakpoints = dap.set_breakpoints(&script, &[2]);
    assert_eq!(breakpoints[0]["verified"], true, "{breakpoints:?}");
    dap.request("configurationDone", json!({}));
    stop_in_handler_and_continue(&mut dap, port);
    terminate(dap);
}

#[test]
fn evaluate_while_idle_can_use_timers() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let (mut dap, _port, _stderr) = attach_to_server(&script, &[], &[2]);
    let evaluated = dap.evaluate("setTimeout(() => console.log('from eval'), 0); 1");
    assert_eq!(evaluated["result"], "1");
    dap.wait_for_output("from eval\n");
    terminate(dap);
}

#[test]
fn runs_a_timer_evaluated_before_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let (mut dap, _port, _stderr) = attach_to_server_with(&script, &[], |dap| {
        let evaluated = dap.evaluate("setTimeout(() => console.log('timer'), 0); 1");
        assert_eq!(evaluated["result"], "1");
    });
    dap.wait_for_output("timer\n");
    terminate(dap);
}

#[test]
fn runs_a_fetch_evaluated_before_configuration() {
    let upstream = start_upstream("fetched");
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let (mut dap, _port, _stderr) = attach_to_server_with(&script, &[], |dap| {
        let evaluated = dap.evaluate(&format!(
            "fetch('http://127.0.0.1:{upstream}/').then((r) => r.text()).then((t) => console.log(t)); 1"
        ));
        assert_eq!(evaluated["result"], "1");
    });
    dap.wait_for_output("fetched\n");
    terminate(dap);
}

#[test]
fn promise_reactions_queued_while_paused_in_a_handler_run_after_resume() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let (mut dap, port, _stderr) = attach_to_server(&script, &[], &[2]);
    let response = get(port);
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    dap.evaluate("Promise.resolve().then(() => console.log('job')); 1");
    assert!(
        !dap.queued_after(Duration::from_millis(300))
            .any(|m| m["event"] == "output" && m["body"]["output"] == "job\n"),
        "the reaction ran during the pause"
    );
    dap.request("continue", json!({ "threadId": 1 }));
    dap.wait_for_output("job\n");
    assert_eq!(response.join().unwrap(), "42");
    terminate(dap);
}

#[test]
fn isolated_runs_an_evaluated_timer_while_a_request_is_in_flight() {
    let held = start_held_upstream("held");
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.js",
        &[
            "addEventListener('fetch', (e) => {",
            &format!(
                "  e.respondWith(fetch('http://127.0.0.1:{}/'));",
                held.port()
            ),
            "});",
        ],
    );
    let (mut dap, port, _stderr) = attach_to_server(&script, &["--serve-isolated"], &[]);
    let response = get(port);
    assert!(held.await_arrival(TIMEOUT), "the handler made no request");
    let evaluated = dap.evaluate("setTimeout(() => console.log('from eval'), 0); 1");
    assert_eq!(evaluated["result"], "1");
    dap.wait_for_output("from eval\n");
    assert!(!response.is_finished(), "the request finished early");
    held.release();
    assert_eq!(response.join().unwrap(), "held");
    terminate(dap);
}

#[test]
fn isolated_evaluate_while_idle_runs_in_the_default_global() {
    let dir = tempfile::tempdir().unwrap();
    let mut lines = vec!["globalThis.requestGlobal = true;"];
    lines.extend_from_slice(HANDLER);
    let script = write_script(dir.path(), "main.js", &lines);
    let (mut dap, port, _stderr) = attach_to_server(&script, &["--serve-isolated"], &[]);
    for _ in 0..3 {
        assert_eq!(get(port).join().unwrap(), "42");
    }
    let evaluated = dap.evaluate("typeof requestGlobal");
    assert_eq!(evaluated["result"], "\"undefined\"");
    terminate(dap);
}

#[test]
fn pause_holds_a_request_in_flight_until_the_debuggee_resumes() {
    let held = start_held_upstream("slow");
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("main.js");
    std::fs::write(&script, pausing_handler(held.port())).unwrap();
    let (mut dap, port, _stderr) = attach_to_server(&script, &[], &[]);
    let slow = get_path(port, "/slow");
    assert!(held.await_arrival(TIMEOUT), "the handler made no request");
    let paused = get_path(port, "/pause");
    assert_eq!(dap.event("stopped")["reason"], "debugger statement");
    assert_eq!(dap.top_frame().1, 5);
    // The upstream responds to the slow request during the pause, and the response waits for the
    // resume.
    held.release();
    std::thread::sleep(Duration::from_millis(500));
    assert!(!slow.is_finished(), "a request was answered while paused");
    dap.request("continue", json!({ "threadId": 1 }));
    assert_eq!(slow.join().unwrap(), "slow");
    assert_eq!(paused.join().unwrap(), "/pause");
    assert_eq!(get(port).join().unwrap(), "/");
    terminate(dap);
}

#[test]
fn no_request_handler_starts_while_paused() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("main.js");
    std::fs::write(&script, pausing_handler(free_port())).unwrap();
    let (mut dap, port, _stderr) = attach_to_server(&script, &[], &[]);
    let paused = get_path(port, "/pause");
    assert_eq!(dap.event("stopped")["reason"], "debugger statement");
    let other = get_path(port, "/other");
    assert!(
        !dap.queued_after(Duration::from_millis(500))
            .any(|m| m["event"] == "output" && m["body"]["output"] == "/other\n"),
        "a handler ran while paused"
    );
    dap.request("continue", json!({ "threadId": 1 }));
    dap.wait_for_output("/other\n");
    assert_eq!(other.join().unwrap(), "/other");
    assert_eq!(paused.join().unwrap(), "/pause");
    terminate(dap);
}

#[test]
fn connect_reconnects_per_request() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let (listener, debug_port) = bind_local();
    let (spawned, mut stderr) =
        spawn_server(&[], &format!("connect:127.0.0.1:{debug_port}"), &script);

    // The first connection comes from the before-content hook at startup.
    let mut first = Dap::accept_tcp(spawned, &listener);
    first.start(json!({}));
    first.request("configurationDone", json!({}));
    let port = stderr.port_after(SERVING);
    first.request("disconnect", json!({}));
    first.wait_for_close();

    // The next request connects again, and waits until that client is configured.
    let response = get(port);
    let mut second = Dap::accept_tcp(first.take_process(), &listener);
    second.start(json!({}));
    second.set_breakpoints(&script, &[2]);
    second.request("configurationDone", json!({}));
    assert_eq!(second.event("stopped")["reason"], "breakpoint");
    assert_eq!(second.top_frame().1, 2);
    second.request("continue", json!({ "threadId": 1 }));
    assert_eq!(response.join().unwrap(), "42");

    // A DAP request sent while the debuggee runs is dispatched.
    second.request("disconnect", json!({}));
    second.wait_for_close();

    // With no client listening, requests are served, and only the first failed connection since
    // the last successful one is reported.
    let _refusing = refuse(listener);
    assert_eq!(get(port).join().unwrap(), "42");
    assert_eq!(get(port).join().unwrap(), "42");
    drop(second);
    assert_eq!(connect_failures(&stderr.until_end()), 1);
}

#[test]
fn connect_reports_the_first_failure_after_a_connection() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let refusing = refusing_port();
    let debug_port = refusing.port;
    let (spawned, mut stderr) = spawn_server(
        &[],
        &format!("connect:127.0.0.1:{debug_port},timeout={RETRY_MS}"),
        &script,
    );
    let port = stderr.port_after(SERVING);
    assert_eq!(get(port).join().unwrap(), "42");

    let listener = refusing.listen();
    // After the failed attempt, the next attempt is made once the timeout has elapsed.
    std::thread::sleep(Duration::from_millis(RETRY_MS));
    let response = get(port);
    let mut dap = Dap::accept_tcp(spawned, &listener);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    assert_eq!(response.join().unwrap(), "42");
    dap.request("disconnect", json!({}));
    dap.wait_for_close();
    let _refusing = refuse(listener);

    assert_eq!(get(port).join().unwrap(), "42");
    assert_eq!(get(port).join().unwrap(), "42");
    drop(dap);
    // The failures at startup and for the first request after the connection ended are reported.
    assert_eq!(connect_failures(&stderr.until_end()), 2);
}

#[test]
fn connect_to_a_client_that_closes_at_once_logs_to_stdout() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(
        dir.path(),
        "main.js",
        &[
            "addEventListener('fetch', (e) => {",
            "  console.log('handled');",
            "  e.respondWith(new Response('42'));",
            "});",
        ],
    );
    let (listener, debug_port) = bind_local();
    // The thread accepts and closes the connections made at startup and for two requests.
    let closer = std::thread::spawn(move || {
        for _ in 0..3 {
            drop(accept_within(&listener, TIMEOUT));
        }
    });
    let (mut spawned, mut stderr) =
        spawn_server(&[], &format!("connect:127.0.0.1:{debug_port}"), &script);
    let stdout = Lines::read(spawned.child().stdout.take().expect("piped stdout"));
    let port = stderr.port_after(SERVING);
    assert_eq!(get(port).join().unwrap(), "42");
    assert_eq!(get(port).join().unwrap(), "42");
    closer.join().unwrap();
    drop(spawned);
    assert_eq!(stdout.until_end(), ["handled", "handled"]);
    // Only the first connection that closed before configuring the session is reported.
    assert_eq!(connect_failures(&stderr.until_end()), 1);
}

#[test]
fn bind_failure_serves_without_debugging() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let (_occupied, debug_port) = bind_local();
    let (spawned, mut stderr) = spawn_server(&[], &format!("listen:{debug_port},wait"), &script);
    let port = stderr.port_after(SERVING);
    assert_eq!(get(port).join().unwrap(), "42");
    drop(spawned);
    let lines = stderr.until_end();
    let failure = format!("debugger: Binding the debug listener to 127.0.0.1:{debug_port} failed");
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with(&failure) && line.ends_with("Serving without debugging.")),
        "{lines:?}"
    );
}

#[test]
fn connect_makes_no_attempt_until_the_timeout_elapsed_after_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let refusing = refusing_port();
    let debug_port = refusing.port;
    let (_spawned, mut stderr) = spawn_server(
        &[],
        &format!("connect:127.0.0.1:{debug_port},timeout=10000"),
        &script,
    );
    let port = stderr.port_after(SERVING);
    let listener = refusing.listen();
    listener.set_nonblocking(true).unwrap();
    // The attempt at startup failed less than 10 s ago, so this request makes none.
    assert_eq!(get(port).join().unwrap(), "42");
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn connect_makes_no_attempt_for_1000_ms_after_a_failure_if_its_timeout_is_0() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let refusing = refusing_port();
    let debug_port = refusing.port;
    let (spawned, mut stderr) = spawn_server(
        &[],
        &format!("connect:127.0.0.1:{debug_port},timeout=0"),
        &script,
    );
    let port = stderr.port_after(SERVING);
    // The attempt at startup failed before the server started.
    let failed = Instant::now();
    let listener = refusing.listen();
    listener.set_nonblocking(true).unwrap();
    assert_eq!(get(port).join().unwrap(), "42");
    assert!(
        failed.elapsed() < Duration::from_millis(800),
        "the request was sent {:?} after the failed attempt, too late for this test",
        failed.elapsed()
    );
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    std::thread::sleep(Duration::from_millis(1000).saturating_sub(failed.elapsed()));
    let response = get(port);
    let mut dap = Dap::accept_tcp(spawned, &listener);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    assert_eq!(response.join().unwrap(), "42");
    terminate(dap);
}

#[test]
fn connect_runs_a_timer_evaluated_before_a_reconnected_client_configures() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let (listener, debug_port) = bind_local();
    let (mut spawned, mut stderr) =
        spawn_server(&[], &format!("connect:127.0.0.1:{debug_port}"), &script);
    let mut stdout = Lines::read(spawned.child().stdout.take().expect("piped stdout"));

    // The first client leaves a timer on the debugger's event loop, which runs out once the timer
    // fired after the client detached.
    let mut first = Dap::accept_tcp(spawned, &listener);
    first.start(json!({}));
    first.request("configurationDone", json!({}));
    let port = stderr.port_after(SERVING);
    first.evaluate("setTimeout(() => console.log('first'), 100); 1");
    first.request("disconnect", json!({}));
    first.wait_for_close();
    stdout.after("first");

    let response = get(port);
    let mut second = Dap::accept_tcp(first.take_process(), &listener);
    second.start(json!({}));
    second.evaluate("setTimeout(() => console.log('second'), 0); 1");
    second.request("configurationDone", json!({}));
    assert_eq!(response.join().unwrap(), "42");
    second.wait_for_output("second\n");
    terminate(second);
}

/// The time limit, in seconds, of the serve timeouts that the tests below pause for longer than.
const LIMIT: &str = "2";

/// How long the tests below stay paused: longer than [`LIMIT`].
const PAUSE: Duration = Duration::from_secs(3);

/// Serve `lines` with `<timeout> <LIMIT>`, and attach to the server.
fn attach_with_limit(lines: &[&str], timeout: &str) -> (Dap, u16, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", lines);
    let (dap, port, _stderr) = attach_to_server(&script, &[timeout, LIMIT], &[]);
    (dap, port, dir)
}

/// Wait for a stop at a `debugger;` statement, stay paused for [`PAUSE`], and continue.
fn stay_paused(dap: &mut Dap) {
    assert_eq!(dap.event("stopped")["reason"], "debugger statement");
    std::thread::sleep(PAUSE);
    dap.request("continue", json!({ "threadId": 1 }));
}

#[test]
fn dispatch_timeout_does_not_count_a_pause() {
    let (mut dap, port, _dir) = attach_with_limit(PAUSING_RESPONSE, "--dispatch-timeout");
    let response = get(port);
    stay_paused(&mut dap);
    assert_eq!(response.join().unwrap(), "resumed");
    terminate(dap);
}

#[test]
fn end_to_end_timeout_does_not_count_a_pause() {
    let (mut dap, port, _dir) = attach_with_limit(PAUSING_RESPONSE, "--end-to-end-timeout");
    let response = get(port);
    stay_paused(&mut dap);
    assert_eq!(response.join().unwrap(), "resumed");
    terminate(dap);
}

#[test]
fn response_body_timeout_does_not_count_a_pause() {
    let (mut dap, port, _dir) = attach_with_limit(
        &[
            "addEventListener('fetch', (e) => {",
            "  const encoder = new TextEncoder();",
            "  e.respondWith(new Response(new ReadableStream({",
            "    start(controller) {",
            "      controller.enqueue(encoder.encode('a'));",
            "    },",
            "    pull(controller) {",
            "      return new Promise((resolve) => setTimeout(() => {",
            "        debugger;",
            "        controller.enqueue(encoder.encode('b'));",
            "        controller.close();",
            "        resolve();",
            "      }, 0));",
            "    },",
            "  })));",
            "});",
        ],
        "--response-body-timeout",
    );
    let response = get(port);
    stay_paused(&mut dap);
    assert_eq!(response.join().unwrap(), "ab");
    terminate(dap);
}

#[test]
fn waituntil_timeout_does_not_count_a_pause() {
    let (mut dap, port, _dir) = attach_with_limit(
        &[
            "addEventListener('fetch', (e) => {",
            "  e.waitUntil(new Promise((resolve) => setTimeout(() => {",
            "    debugger;",
            "    setTimeout(() => {",
            "      console.log('waited');",
            "      resolve();",
            "    }, 0);",
            "  }, 0)));",
            "  e.respondWith(new Response('ok'));",
            "});",
        ],
        "--waituntil-timeout",
    );
    let response = get(port);
    stay_paused(&mut dap);
    assert_eq!(response.join().unwrap(), "ok");
    dap.wait_for_output("waited\n");
    terminate(dap);
}

#[test]
fn request_read_timeout_does_not_count_a_pause() {
    let (mut dap, port, _dir) = attach_with_limit(
        &[
            "addEventListener('fetch', (e) => {",
            "  setTimeout(() => {",
            "    debugger;",
            "  }, 0);",
            "  e.respondWith(e.request.text().then((body) => new Response(body)));",
            "});",
        ],
        "--request-read-timeout",
    );
    let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    client.set_read_timeout(Some(TIMEOUT)).unwrap();
    client
        .write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\nConnection: close\r\n\r\na")
        .unwrap();
    stay_paused(&mut dap);
    client.write_all(b"b").unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert_eq!(wasm_serve::message_body(&response), "ab", "{response}");
    terminate(dap);
}

#[test]
fn request_read_timeout_of_an_incomplete_request_head_counts_the_pause() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let (mut dap, port, _stderr) = attach_to_server(&script, &["--request-read-timeout", "2"], &[]);
    // A first request on the connection shows that the server accepted it.
    let mut idle = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    idle.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .unwrap();
    let first = read_one_response(&mut idle, &mut Vec::new(), TIMEOUT);
    assert!(first.is_some_and(|response| response.ends_with("42")));
    idle.write_all(b"GET / HTTP/1.1\r\nHo").unwrap();
    dap.set_breakpoints(&script, &[2]);
    let paused = get(port);
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    // The pause outlasts the timeout, and the connection is closed soon after the resume.
    std::thread::sleep(Duration::from_secs(3));
    dap.request("continue", json!({ "threadId": 1 }));
    let resumed = Instant::now();
    idle.set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut answer = Vec::new();
    if let Err(error) = idle.read_to_end(&mut answer) {
        assert!(
            !matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
            "the connection stayed open for 10 s after the resume"
        );
    }
    assert!(
        resumed.elapsed() < Duration::from_secs(1),
        "{:?}",
        resumed.elapsed()
    );
    assert_eq!(paused.join().unwrap(), "42");
    terminate(dap);
}

#[test]
fn closing_the_client_while_paused_lets_the_held_and_later_requests_finish() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let (mut dap, port, _stderr) = attach_to_server(&script, &[], &[2]);
    let response = get(port);
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    let _process = dap.take_process();
    dap.close_sending();
    drop(dap);
    assert_eq!(response.join().unwrap(), "42");
    assert_eq!(get(port).join().unwrap(), "42");
}

#[test]
fn terminate_while_paused_ends_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.js", HANDLER);
    let (mut dap, port, _stderr) = attach_to_server(&script, &[], &[2]);
    let response = std::thread::spawn(move || full_request_within(port, "GET", "/", "", PATIENCE));
    assert_eq!(dap.event("stopped")["reason"], "breakpoint");
    dap.request("terminate", json!({}));
    assert_eq!(dap.event("exited")["exitCode"], 0);
    dap.event("terminated");
    assert!(dap.wait_for_exit().success());
    let response = response.join().unwrap();
    assert_ne!(
        response.as_deref().map(wasm_serve::message_body).as_deref(),
        Some("42"),
        "{response:?}"
    );
}
