// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `process.stdin` reading standard input piped into the `starling` binary.

#![cfg(not(target_arch = "wasm32"))]

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Run `crates/builtins/node/tests/js/stdin.mjs` with `input` on standard input, which is closed
/// afterwards if `close`, and return its stdout. Panics if the process doesn't exit within ten
/// seconds.
fn run_with_stdin(input: &str, close: bool) -> String {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../crates/builtins/node/tests/js/stdin.mjs"
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_starlingmonkey"))
        .args(["--node-compat", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("failed to run starling");
    let mut stdin = child.stdin.take().expect("a piped stdin");
    stdin.write_all(input.as_bytes()).unwrap();
    let held = if close {
        drop(stdin);
        None
    } else {
        Some(stdin)
    };
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > Duration::from_secs(10) {
            child.kill().unwrap();
            panic!("starling didn't exit");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    drop(held);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// Closing a `readline` interface over `process.stdin` lets the process exit while standard
/// input stays open. Lines that arrived in the same chunk as the closing line are still emitted,
/// as in Node.js.
#[test]
fn closing_readline_on_stdin_lets_the_process_exit() {
    assert_eq!(
        run_with_stdin("a\nb\nstop\nignored\n", false),
        "{\"lines\":[\"a\",\"b\",\"stop\",\"ignored\"]}\n"
    );
}

/// The end of standard input closes a `readline` interface over `process.stdin`.
#[test]
fn the_end_of_stdin_closes_readline() {
    assert_eq!(run_with_stdin("x\ny", true), "{\"lines\":[\"x\",\"y\"]}\n");
}

/// Reads of descriptor 0 honor the position, and don't move the position of later reads, if
/// standard input is a file.
#[cfg(unix)]
#[test]
fn reads_of_a_stdin_file_honor_the_position() {
    let path = std::env::temp_dir().join(format!("starling-stdin-{}", std::process::id()));
    std::fs::write(&path, "abcdef").unwrap();
    let input = std::fs::File::open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../crates/builtins/node/tests/js/stdin-position.mjs"
    );
    let output = Command::new(env!("CARGO_BIN_EXE_starlingmonkey"))
        .args(["--node-compat", script])
        .stdin(input)
        .output()
        .expect("failed to run starling");
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "de ab ab cd\n");
}

/// Start `crates/builtins/node/tests/js/stdin_events.mjs` in `mode`, with a piped standard input
/// and output.
fn spawn_stdin_events(mode: &str) -> std::process::Child {
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../crates/builtins/node/tests/js/stdin_events.mjs"
    );
    Command::new(env!("CARGO_BIN_EXE_starlingmonkey"))
        .args(["--node-compat", script, mode])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("failed to run starling")
}

/// `process.stdin` delivers the input that arrives after a `data` listener threw, and counts it in
/// `bytesRead`.
#[test]
fn stdin_is_read_after_a_data_listener_threw() {
    let mut child = spawn_stdin_events("throw");
    let mut stdin = child.stdin.take().expect("a piped stdin");
    let mut lines = BufReader::new(child.stdout.take().expect("a piped stdout")).lines();
    stdin.write_all(b"one\n").unwrap();
    assert_eq!(lines.next().unwrap().unwrap(), "data one");
    assert_eq!(lines.next().unwrap().unwrap(), "uncaught listener");
    stdin.write_all(b"two\n").unwrap();
    drop(stdin);
    let rest: Vec<String> = lines.map(Result::unwrap).collect();
    assert_eq!(rest, ["data two", "end 8"]);
    assert!(child.wait().unwrap().success());
}

/// An unreferenced `process.stdin` is read while a timer keeps the event loop alive, and lets the
/// process exit while standard input stays open.
#[test]
fn unreferenced_stdin_is_read_and_lets_the_process_exit() {
    let mut child = spawn_stdin_events("unref");
    let mut stdin = child.stdin.take().expect("a piped stdin");
    let lines = BufReader::new(child.stdout.take().expect("a piped stdout")).lines();
    stdin.write_all(b"one\n").unwrap();
    // The output ends when the process exits.
    let output: Vec<String> = lines.map(Result::unwrap).collect();
    assert_eq!(output, ["data one"]);
    assert!(child.wait().unwrap().success());
    drop(stdin);
}
