// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! End-to-end exit-status checks for the `starling` binary.

#![cfg(not(target_arch = "wasm32"))]

use std::ffi::OsStr;
use std::process::{Command, Output};

/// Run `starlingmonkey <args>`, and return the process output.
fn run(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Output {
    Command::new(env!("CARGO_BIN_EXE_starlingmonkey"))
        .args(args)
        .output()
        .expect("failed to run starling")
}

/// Run `source` as the CommonJS entry script `main.js` with `--node-compat`.
fn run_node_script(source: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.js");
    std::fs::write(&main, source).unwrap();
    run([OsStr::new("--node-compat"), main.as_os_str()])
}

/// Run `source` as the ES module entry script `main.mjs` with `--node-compat`.
fn run_node_module(source: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.mjs");
    std::fs::write(&main, source).unwrap();
    run([OsStr::new("--node-compat"), main.as_os_str()])
}

/// The report of an uncaught syntax error starts with its location, for the entry script and for a
/// module it loads. A `SyntaxError` that `JSON.parse` throws has no source line.
#[test]
fn an_uncaught_syntax_error_is_reported_with_its_location() {
    let typo = "const a = 1;\n\tconst b = = 2;\n";
    let located = |out: &Output, file: &str| {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        let expected = format!("{file}:2\n\tconst b = = 2;\n\t          ^\n\n");
        assert!(stderr.contains(&expected), "{stderr}");
    };
    located(&run_node_script(typo), "main.js");
    located(&run_node_module(typo), "main.mjs");

    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("typo.js"), typo).unwrap();
    let main = dir.path().join("main.js");
    std::fs::write(&main, "require('./typo.js')").unwrap();
    located(
        &run([OsStr::new("--node-compat"), main.as_os_str()]),
        "typo.js",
    );

    let json = run_node_script("JSON.parse('{')");
    let stderr = String::from_utf8_lossy(&json.stderr);
    assert!(stderr.starts_with("SyntaxError: JSON.parse"), "{stderr}");
}

/// An error before the event loop runs, here an unreadable `-i` initializer
/// script, exits with code 1 rather than aborting.
#[test]
fn initializer_error_exits_with_code_one() {
    let out = run(["-i", "/nonexistent/init.js", "/nonexistent/app.js"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "expected a clean exit(1), got {:?} (stderr: {})",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Scheduling APIs work during initializer evaluation. The initializer's
/// microtasks drain before the content script runs. Async work left behind by
/// the initializer has nothing to drive it, so the run fails.
#[test]
fn initializer_event_loop_semantics() {
    let dir = tempfile::tempdir().unwrap();

    // Microtasks queued by the initializer are visible to the content script.
    let init = dir.path().join("init.js");
    std::fs::write(
        &init,
        "Promise.resolve().then(() => { globalThis._fromInit = 'ready'; });",
    )
    .unwrap();
    let main = dir.path().join("main.mjs");
    std::fs::write(
        &main,
        "if (globalThis._fromInit !== 'ready') { throw new Error('initializer microtask not drained'); }",
    )
    .unwrap();
    let out = run([OsStr::new("-i"), init.as_os_str(), main.as_os_str()]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "initializer microtasks must drain before content (stderr: {})",
        String::from_utf8_lossy(&out.stderr)
    );

    // A timer left pending when the initializer ends fails the run.
    let init_timer = dir.path().join("init_timer.js");
    std::fs::write(&init_timer, "setTimeout(() => {}, 1000);").unwrap();
    let out = run([OsStr::new("-i"), init_timer.as_os_str(), main.as_os_str()]);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("left asynchronous work"),
        "expected the leftover-async-work error, got: {stderr}"
    );

    // A timer scheduled and cleared synchronously is fine.
    let init_cleared = dir.path().join("init_cleared.js");
    std::fs::write(
        &init_cleared,
        "globalThis._fromInit = 'ready'; var t = setTimeout(() => {}, 1000); clearTimeout(t);",
    )
    .unwrap();
    let out = run([OsStr::new("-i"), init_cleared.as_os_str(), main.as_os_str()]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "a synchronously cleared timer must not fail init (stderr: {})",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A top-level throw in a module file reports the error and where it was thrown on stderr, and
/// exits with 1.
#[test]
fn top_level_throw_exits_with_code_one_and_reports_its_location() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.mjs");
    std::fs::write(&main, "const x = 1;\nthrow new Error('located');").unwrap();
    let out = run([&main]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(stderr.contains("located"), "stderr: {stderr}");
    assert!(stderr.contains("main.mjs:2:"), "stderr: {stderr}");
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("located"),
        "the error must not go to stdout"
    );
}

/// A top level that rejects once a timer has fired, after evaluation handed off to the event
/// loop, reports the error and exits with 1. The module file case has no other work. The `-e`
/// case also checks that the exit does not wait for an interval that keeps the event loop busy.
#[test]
fn late_top_level_rejection_exits_with_code_one() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.mjs");
    std::fs::write(
        &main,
        "await new Promise((resolve) => setTimeout(resolve, 10));\n\
         throw new Error('late failure');",
    )
    .unwrap();
    let from_file = run([&main]);
    let from_eval = run([
        "-e",
        "setInterval(() => {}, 5);\n\
         await new Promise((resolve) => setTimeout(resolve, 10));\n\
         throw new Error('late failure');",
    ]);
    for (case, out) in [("module file", from_file), ("-e", from_eval)] {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{case}: stderr: {stderr}");
        assert!(stderr.contains("late failure"), "{case}: stderr: {stderr}");
    }
}

/// A top-level `await` on a promise that never settles exits with 1, whether or not the event
/// loop had other work first.
#[test]
fn unsettled_top_level_await_exits_with_code_one() {
    for source in [
        "await new Promise(() => {});",
        "setTimeout(() => {}, 10);\nawait new Promise(() => {});",
    ] {
        let out = run(["-e", source]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{source}: stderr: {stderr}");
        assert!(
            stderr.contains("never settled"),
            "{source}: stderr: {stderr}"
        );
    }
}

/// `--help` exits with 0 and an unknown flag with clap's usage-error status 2.
#[test]
fn argument_errors_use_clap_exit_statuses() {
    assert_eq!(run(["--help"]).status.code(), Some(0));
    assert_eq!(run(["--no-such-flag"]).status.code(), Some(2));
}

/// A syntax error in an imported file module is reported with its own message
/// and location, not replaced by a generic load failure.
#[test]
fn imported_module_syntax_error_keeps_its_location() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.mjs");
    std::fs::write(&main, "import './bad.mjs';").unwrap();
    std::fs::write(dir.path().join("bad.mjs"), "export const x = ;").unwrap();
    let out = run([&main]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");
    assert!(stderr.contains("expected expression"), "stderr: {stderr}");
    assert!(stderr.contains("bad.mjs:1:"), "stderr: {stderr}");
}

/// When an `uncaughtException` listener handles a throw from the entry script's top level, the
/// ticks and promise reactions it queued run, in Node.js's order, and the process exits with 0.
#[test]
fn jobs_an_uncaught_exception_listener_queues_run() {
    let out = run_node_script(
        "process.on('uncaughtException', (e) => {\n\
         console.log('caught', e.message);\n\
         process.nextTick(() => console.log('tick'));\n\
         Promise.resolve().then(() => console.log('reaction'));\n\
         });\n\
         throw new Error('top');\n",
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "caught top\ntick\nreaction\n"
    );
}

/// When an `uncaughtException` listener handles a rejection of the entry module's top-level
/// `await`, or a throw from the module's top level, the origin is `unhandledRejection`, and the
/// promise reactions the listener queued run before its ticks, and its ticks before its timers, as
/// in Node.js.
#[test]
fn jobs_a_listener_queues_for_a_top_level_rejection_run() {
    for failure in [
        "await Promise.reject(new Error('top'));",
        "await new Promise((resolve) => setTimeout(resolve, 1)); throw new Error('top');",
        "throw new Error('top');",
    ] {
        let out = run_node_module(&format!(
            "process.on('uncaughtException', (e, origin) => {{\n\
             console.log('caught', e.message, origin);\n\
             setTimeout(() => console.log('timer'));\n\
             process.nextTick(() => console.log('tick'));\n\
             Promise.resolve().then(() => console.log('reaction'));\n\
             }});\n\
             {failure}\n"
        ));
        assert_eq!(out.status.code(), Some(0), "{failure}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "caught top unhandledRejection\nreaction\ntick\ntimer\n",
            "{failure}"
        );
    }
}

/// A top-level `await` that never settles ends a `--node-compat` run with `exit` events and the
/// exit code 13, as in Node.js, unless `process.exitCode` is set to another code. An `exit`
/// listener can change the code.
#[test]
fn unsettled_top_level_await_exits_with_code_13_with_node_compat() {
    let run_with = |setup: &str| {
        run_node_module(&format!(
            "process.on('beforeExit', (code) => console.log('beforeExit', code));\n\
             process.on('exit', (code) => console.log('exit', code, process.exitCode));\n\
             {setup}\n\
             await new Promise(() => {{}});\n"
        ))
    };
    for (setup, stdout, warns, code) in [
        ("", "beforeExit 0\nexit 13 13\n", true, 13),
        (
            "setTimeout(() => {}, 1);",
            "beforeExit 0\nexit 13 13\n",
            true,
            13,
        ),
        (
            "process.exitCode = 4;",
            "beforeExit 4\nexit 4 4\n",
            false,
            4,
        ),
        (
            "process.on('exit', () => { process.exitCode = 0; });",
            "beforeExit 0\nexit 13 13\n",
            true,
            0,
        ),
    ] {
        let out = run_with(setup);
        assert_eq!(out.status.code(), Some(code), "{setup}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), stdout, "{setup}");
        assert_eq!(
            String::from_utf8_lossy(&out.stderr)
                .contains("Warning: Detected unsettled top-level await"),
            warns,
            "{setup}: {out:?}"
        );
    }
}

/// A promise that an `unhandledRejection` listener rejects is reported as well, also at the end of
/// the run.
#[test]
fn rejections_by_an_unhandled_rejection_listener_are_reported() {
    let out = run_node_script(
        "process.on('unhandledRejection', (reason) => {\n\
         console.log(reason);\n\
         if (reason < 3) Promise.reject(reason + 1);\n\
         });\n\
         Promise.reject(1);\n",
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1\n2\n3\n");
}

/// The promise reactions an `exit` listener queues run at the end of the run, and can set the exit
/// code. They don't run if `process.exit()` ends the process.
#[test]
fn reactions_an_exit_listener_queues_run() {
    let source = "process.on('exit', () => {\n\
         Promise.resolve().then(() => { console.log('reaction'); process.exitCode = 5; });\n\
         process.nextTick(() => console.log('tick'));\n\
         });\n";
    let out = run_node_script(source);
    assert_eq!(out.status.code(), Some(5), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "reaction\n");

    let out = run_node_script(&format!("{source}process.exit();\n"));
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
}

/// `-p` runs its code as `-e` does, and logs the completion value when the process exits, after
/// the timers the code started.
#[test]
fn print_logs_the_completion_value_at_exit() {
    let out = run([
        "--node-compat",
        "-p",
        "setTimeout(() => console.log('timer')); require('path').join('a', 'b')",
    ]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "timer\na/b\n");
}

/// `-p` refuses code that only compiles as an ES module with `ERR_EVAL_ESM_CANNOT_PRINT`.
#[test]
fn print_refuses_es_module_input() {
    let out = run(["--node-compat", "-p", "await 3"]);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("ERR_EVAL_ESM_CANNOT_PRINT"),
        "{out:?}"
    );
}

/// `--trace-warnings` prints a warning with its stack frames and without the hint about the
/// tracing flags.
#[test]
fn trace_warnings_prints_the_stack() {
    let out = run([
        "--node-compat",
        "--allow-node-runtime-flags",
        "--trace-warnings",
        "-e",
        "process.emitWarning('w')",
    ]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(") Warning: w\n    at "), "{stderr}");
    assert!(!stderr.contains("--trace-warnings ..."), "{stderr}");
}

/// `uncaughtExceptionMonitor` listeners get an uncaught exception or rejection and its origin
/// before the `uncaughtException` listeners, and also when nothing else listens.
#[test]
fn uncaught_exception_monitor_runs_first() {
    let out = run_node_script(
        "process.on('uncaughtExceptionMonitor', (e, o) => console.log('monitor', e.message, o));\n\
         process.on('uncaughtException', (e, o) => console.log('handler', e.message, o));\n\
         setTimeout(() => Promise.reject(new Error('rejected')), 1);\n\
         throw new Error('thrown');\n",
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "monitor thrown uncaughtException\nhandler thrown uncaughtException\n\
         monitor rejected unhandledRejection\nhandler rejected unhandledRejection\n"
    );
    let out = run_node_script(
        "process.on('uncaughtExceptionMonitor', (e, o) => console.log('monitor', e.message, o));\n\
         throw new Error('thrown');\n",
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "monitor thrown uncaughtException\n"
    );
}

/// An exception an `unhandledRejection` listener throws is an uncaught exception of origin
/// `uncaughtException`, which exits with code 1 if nothing handles it.
#[test]
fn unhandled_rejection_listener_exceptions_are_uncaught() {
    let out = run_node_script(
        "process.on('unhandledRejection', () => { throw new Error('boom'); });\n\
         process.on('uncaughtException', (e, o) => console.log('caught', e.message, o));\n\
         Promise.reject(1);\n",
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "caught boom uncaughtException\n"
    );
    let out = run_node_script(
        "process.on('unhandledRejection', () => { throw new Error('boom'); });\n\
         Promise.reject(1);\n",
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("Error: boom"));
}

/// With `process.throwDeprecation`, `emitWarning` returns and throws a deprecation warning in a
/// tick, as an uncaught exception.
#[test]
fn thrown_deprecations_are_uncaught_exceptions() {
    let out = run_node_script(
        "process.throwDeprecation = true;\n\
         process.on('uncaughtException', (e) => console.log('uncaught', e.name, e.message));\n\
         try {\n\
         process.emitWarning('x', 'DeprecationWarning');\n\
         console.log('returned');\n\
         } catch {\n\
         console.log('caught');\n\
         }\n",
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "returned\nuncaught DeprecationWarning x\n"
    );
}

/// A `debuglog` logger ignores that stderr is a closed pipe.
#[test]
fn debuglog_ignores_a_closed_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.mjs");
    std::fs::write(
        &main,
        "import { debuglog } from 'node:util';\n\
         const log = debuglog('foo');\n\
         process.stdin.on('end', () => {\n\
         log('a');\n\
         log('b');\n\
         console.log('done');\n\
         }).resume();\n",
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_starlingmonkey"))
        .arg("--node-compat")
        .arg(&main)
        .env("NODE_DEBUG", "foo")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to run starling");
    // Close the read end of stderr before the script logs, which it does once stdin ends.
    drop(child.stderr.take());
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "done\n");
}

/// `process.exit(undefined)` resets `process.exitCode`, and `process.exit()` keeps it.
#[test]
fn exit_with_undefined_resets_the_exit_code() {
    for (call, status) in [("process.exit(undefined)", 0), ("process.exit()", 3)] {
        let out = run_node_script(&format!("process.exitCode = 3; {call};"));
        assert_eq!(out.status.code(), Some(status), "{call}: {out:?}");
    }
}

/// An exception that the `process.version` getter throws while an uncaught error is printed is
/// ignored.
#[test]
fn a_throwing_version_getter_does_not_hide_an_uncaught_error() {
    let out = run_node_script(
        "Object.defineProperty(process, 'version', { get() { throw new Error('getter'); } }); \
         throw new Error('uncaught');",
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("Error: uncaught"),
        "{out:?}"
    );
}
