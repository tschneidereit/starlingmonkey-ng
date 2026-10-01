// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Address forms of `--debug=listen` and `--debug=connect`, `connect` attempts that time out, and
//! asynchronous work started by `evaluate`.

use std::io::{ErrorKind, Write};
use std::net::{Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;
use serve_test_support::dap::Dap;
use serve_test_support::debuggee::{write_script, Lines, Spawned, LISTENING};
use serve_test_support::scenarios;

use super::native;

/// Start `starlingmonkey --debug=<debug> <script>` with stdout and stderr piped.
fn spawn(debug: &str, script: &Path) -> Spawned {
    super::spawn([format!("--debug={debug}").as_ref(), script.as_os_str()])
}

/// Bind a listener on `[::1]`. Panics if the host has no IPv6 loopback address.
fn bind_ipv6() -> TcpListener {
    TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).unwrap_or_else(|error| {
        panic!("this test needs IPv6 loopback: binding [::1] failed: {error}")
    })
}

/// Attach to the debuggee in `spawned`, which runs `console.log('ran')` and listens on `addr`,
/// configure the session, and assert that the script runs to its end.
fn attach_and_run(spawned: Spawned, addr: SocketAddr) {
    let mut dap = Dap::attach_tcp(spawned, addr);
    dap.start(json!({}));
    dap.request("configurationDone", json!({}));
    let finished = dap.run_to_end();
    assert_eq!(finished.output, "ran\n");
    assert!(finished.status.success(), "{}", finished.status);
}

#[test]
fn listen_binds_the_given_address_and_prints_ipv6_addresses_in_brackets() {
    let _ipv6 = bind_ipv6();
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('ran');"]);
    let cases = [
        (
            "listen:127.0.0.1:0,wait",
            LISTENING,
            SocketAddr::from(([127, 0, 0, 1], 0)),
        ),
        (
            "listen:[::1]:0,wait",
            "debugger listening on [::1]:",
            SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        ),
        (
            "listen:::1:0,wait",
            "debugger listening on [::1]:",
            SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
        ),
    ];
    for (debug, prefix, mut addr) in cases {
        let mut spawned = spawn(debug, &script);
        let mut stderr = Lines::read(spawned.child().stderr.take().expect("piped stderr"));
        addr.set_port(stderr.port_after(prefix));
        attach_and_run(spawned, addr);
    }
}

#[test]
fn connect_reaches_a_client_on_ipv6() {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('ran');"]);
    for form in ["[::1]", "::1"] {
        let listener = bind_ipv6();
        let port = listener.local_addr().unwrap().port();
        let mut spawned = spawn(&format!("connect:{form}:{port}"), &script);
        drop(Lines::read(
            spawned.child().stderr.take().expect("piped stderr"),
        ));
        let mut dap = Dap::accept_tcp(spawned, &listener);
        dap.start(json!({}));
        dap.request("configurationDone", json!({}));
        let finished = dap.run_to_end();
        assert_eq!(finished.output, "ran\n", "{form}");
        assert!(finished.status.success(), "{form}: {}", finished.status);
    }
}

/// An address at which a TCP connection attempt neither completes nor fails, or `None` if the
/// network here responds to one. The note about a missing address goes to stderr directly, since
/// `eprintln!` inside a test is shown only for a failure.
fn unanswered_address() -> Option<SocketAddr> {
    let addr = SocketAddr::from(([10, 255, 255, 1], 9));
    match TcpStream::connect_timeout(&addr, Duration::from_millis(1500)) {
        Err(error) if error.kind() == ErrorKind::TimedOut => Some(addr),
        other => {
            let _ = writeln!(
                std::io::stderr(),
                "SKIPPING a `connect` timeout test: connecting to {addr} didn't time out: {other:?}"
            );
            None
        }
    }
}

/// Run `console.log('ran')` with `--debug=connect:<addr><options>`, assert that the attempt
/// failed and the script ran, and return how long the process took.
fn connect_and_give_up(addr: SocketAddr, options: &str) -> Duration {
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('ran');"]);
    let started = Instant::now();
    let (status, stdout, stderr) =
        spawn(&format!("connect:{addr}{options}"), &script).wait_with_output();
    let elapsed = started.elapsed();
    assert!(status.success(), "{status}: {stderr}");
    assert_eq!(stdout, "ran\n", "{stderr}");
    assert!(
        stderr.contains(&format!("debugger: no client at {addr} (")),
        "{stderr}"
    );
    assert!(stderr.contains("running without debugging"), "{stderr}");
    elapsed
}

#[test]
fn connect_gives_up_after_1000_ms_or_the_given_timeout() {
    let Some(addr) = unanswered_address() else {
        return;
    };
    let default = connect_and_give_up(addr, "");
    let longer = connect_and_give_up(addr, ",timeout=3000");
    assert!(default >= Duration::from_millis(1000), "{default:?}");
    assert!(longer >= Duration::from_millis(3000), "{longer:?}");
    assert!(
        default < Duration::from_millis(3000),
        "with the default timeout, the process took {default:?}"
    );
}

#[test]
fn connect_with_timeout_0_keeps_waiting() {
    let Some(addr) = unanswered_address() else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let script = write_script(dir.path(), "main.mjs", &["console.log('ran');"]);
    let mut spawned = spawn(&format!("connect:{addr},timeout=0"), &script);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(spawned.try_wait(), None, "the process ended");
}

#[test]
fn timers_and_fetches_evaluated_while_paused_complete_after_resume() {
    scenarios::timers_and_fetches_evaluated_while_paused_complete_after_resume(&native());
}

#[test]
fn timers_evaluated_before_configuration_do_not_run() {
    scenarios::timers_evaluated_before_configuration_do_not_run(&native());
}
