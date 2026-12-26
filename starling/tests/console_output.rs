// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! End-to-end checks of what the `starling` binary writes to stdout and stderr.

#![cfg(not(target_arch = "wasm32"))]

use std::process::{Command, Output};

/// Run `source` as the module `main.mjs` with `flags` before its path, and return the process
/// output.
fn run_module(flags: &[&str], source: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.mjs");
    std::fs::write(&main, source).unwrap();
    Command::new(env!("CARGO_BIN_EXE_starlingmonkey"))
        .args(flags)
        .arg(&main)
        .output()
        .expect("failed to run starling")
}

/// `log`, `info` and `debug` print the bare message on stdout. `warn` and
/// `error` print it on stderr, prefixed with the level. `log` returns
/// `undefined`.
#[test]
fn console_levels_write_to_their_streams() {
    let out = run_module(
        &[],
        "console.log('a', 1); console.info('b'); console.debug('c');\n\
         console.warn('d'); console.error('e');\n\
         console.log(String(console.log('f')));",
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "a 1\nb\nc\nf\nundefined\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stderr), "Warn: d\nError: e\n");
}

/// `group` and `groupCollapsed` print their label on stdout, and `groupEnd` doesn't print anything.
#[test]
fn console_groups_print_their_labels() {
    let out = run_module(
        &[],
        "console.group('a'); console.log('b'); console.groupCollapsed('c');\n\
         console.groupEnd(); console.groupEnd(); console.log('d');",
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "a\nb\nc\nd\n");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "");
}

/// Messages are written whole, including NUL characters in them.
#[test]
fn console_messages_keep_nul_characters() {
    let out = run_module(&[], "console.log('a\\0b', 'c'); console.error('d\\0e');");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(out.stdout, b"a\0b c\n");
    assert_eq!(out.stderr, b"Error: d\0e\n");
}

/// With `--node-compat`, the console formats its arguments with `util.format`, so `%` placeholders
/// are replaced and objects show as `util.inspect` shows them, and `warn` and `error` print without
/// a level prefix. `console.assert` calls `warn` with Node's message.
#[test]
fn node_compat_console_formats_as_node_does() {
    let out = run_module(
        &["--node-compat"],
        "console.log('%s=%d', 'n', 42, { a: 'x', b: [1, { c: new Map([[1, 2]]) }] });\n\
         console.error('err %o', { x: 1 });\n\
         console.dir({ deep: { deeper: 1 } }, { depth: 0 });\n\
         console.assert(false, 'msg %d', 5);\n\
         console.log('100%');",
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "n=42 { a: 'x', b: [ 1, { c: [Map] } ] }\n{ deep: [Object] }\n100%\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "err { x: 1 }\nAssertion failed: msg 5\n"
    );
}

/// `fs.writeSync` to descriptor 1 writes its data before it returns, so output without a line
/// break appears before what the console prints next.
#[test]
fn node_compat_fs_write_sync_to_stdout_is_unbuffered() {
    let out = run_module(
        &["--node-compat"],
        "import fs from 'node:fs';\n\
         fs.writeSync(1, 'A'); console.log('B'); fs.writeSync(1, 'C\\n');",
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "AB\nC\n");
}

/// `console.assert` doesn't print anything when its condition holds, and otherwise prints
/// "Assertion failed" and its data on stderr.
#[test]
fn console_assert_reports_failed_assertions() {
    let out = run_module(
        &[],
        "console.assert(true, 'not printed');\n\
         console.assert(1, 'not printed either');\n\
         console.assert(false, 'failed', 1);\n\
         console.assert(0);\n\
         console.assert('', 2);",
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "Error: Assertion failed: failed 1\nError: Assertion failed\nError: Assertion failed 2\n"
    );
}

/// A promise rejected with no handler attached by the end of the microtask
/// drain is reported on stderr with its reason and location, and one that gets
/// a handler in the same turn is not. Neither changes the exit status.
#[test]
fn unhandled_rejections_are_reported() {
    let out = run_module(
        &[],
        "Promise.reject(new Error('never handled'));\n\
         Promise.reject(new Error('handled')).catch(() => {});\n\
         setTimeout(async () => { throw new Error('from a timer'); }, 0);",
    );
    assert_eq!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Uncaught (in promise) never handled\n") && stderr.contains("main.mjs:1:"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Uncaught (in promise) from a timer\n") && stderr.contains("main.mjs:3:"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("Uncaught (in promise) handled"),
        "{stderr}"
    );
}

/// A rejection that settles from host I/O, with nothing else left to run, is
/// reported too.
#[test]
fn unhandled_host_io_rejection_is_reported() {
    let out = run_module(&[], "fetch('http://127.0.0.1:1/');");
    assert_eq!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Uncaught (in promise) "), "{stderr}");
}

/// A top-level `await` that rejects fails the script once, as an evaluation
/// failure, and is not also reported as an unhandled rejection.
#[test]
fn top_level_rejection_is_reported_once() {
    let out = run_module(&[], "await Promise.reject(new Error('top level'));");
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("top level"), "{stderr}");
    assert!(!stderr.contains("Uncaught (in promise)"), "{stderr}");
}

/// `--serve 0` listens on a port the system picks and prints its address on
/// stderr, where a client can read it and connect.
#[test]
fn serve_on_port_zero_prints_the_bound_address() {
    use std::io::{BufRead, Read, Write};

    let mut child = Command::new(env!("CARGO_BIN_EXE_starlingmonkey"))
        .args([
            "--serve",
            "0",
            "--legacy-script",
            "-e",
            "addEventListener('fetch', (e) => e.respondWith(new Response('served')))",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to run starling");
    let stderr = std::io::BufReader::new(child.stderr.take().unwrap());
    let address = stderr
        .lines()
        .map_while(Result::ok)
        .find_map(|line| Some(line.strip_prefix("serving on http://")?.to_string()))
        .expect("the server printed its address before closing stderr");

    let mut stream = std::net::TcpStream::connect(&address).unwrap();
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut response = String::new();
    let read = stream.read_to_string(&mut response);
    let _ = child.kill();
    let _ = child.wait();
    read.unwrap();
    assert!(
        response.starts_with("HTTP/1.1 200") && response.ends_with("served"),
        "{response}"
    );
}

/// With `--node-compat`, a blocking call that is refused while serving requests is reported on
/// stderr with its call stack, once per call site, even if the script catches the error.
#[test]
fn refused_blocking_calls_are_reported_once_per_call_site() {
    use std::io::{BufRead, Read, Write};

    let mut child = Command::new(env!("CARGO_BIN_EXE_starlingmonkey"))
        .args([
            "--serve",
            "0",
            "--node-compat",
            "-e",
            "import fs from 'node:fs';\n\
             import http from 'node:http';\n\
             const attempt = (f) => { try { return f(); } catch (error) { return error.code; } };\n\
             const findView = () => attempt(() => fs.statSync('view.ejs'));\n\
             http.createServer((req, res) => {\n\
               attempt(() => fs.readFileSync('config.json'));\n\
               res.end(`${findView()}`);\n\
             }).listen(0);",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to run starling");
    let mut stderr = std::io::BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("serving on http://") {
        line.clear();
        assert_ne!(stderr.read_line(&mut line).unwrap(), 0, "no address line");
    }
    let address = line.trim().rsplit("http://").next().unwrap().to_string();
    for _ in 0..3 {
        let mut stream = std::net::TcpStream::connect(&address).unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.ends_with("ERR_BLOCKING_NOT_ALLOWED"), "{response}");
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let mut log = String::new();
    stderr.read_to_string(&mut log).unwrap();
    for function in ["fs.statSync", "fs.readFileSync"] {
        let report = format!("Refused a blocking call: {function} would block");
        assert_eq!(log.matches(&report).count(), 1, "{log}");
    }
    assert!(log.contains("--allow-blocking-host-io"), "{log}");
    assert!(log.contains("findView"), "{log}");
}
