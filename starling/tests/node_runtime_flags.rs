// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! End-to-end checks of the Node.js runtime flags `--allow-node-runtime-flags` accepts.

#![cfg(not(target_arch = "wasm32"))]

use std::process::{Command, Output};

/// Run `source` as the CommonJS module `main.js` with `--node-compat` and `args` before its path,
/// and return the process output.
fn run(args: &[&str], source: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.js");
    std::fs::write(&main, source).unwrap();
    Command::new(env!("CARGO_BIN_EXE_starlingmonkey"))
        .arg("--node-compat")
        .args(args)
        .arg(&main)
        .output()
        .expect("failed to run starling")
}

/// The flags appear in `process.execArgv` as given, and `--expose-gc` installs `gc`.
#[test]
fn flags_appear_in_exec_argv() {
    let source = "console.log(JSON.stringify(process.execArgv), typeof gc, process.title);";
    let out = run(
        &[
            "--allow-node-runtime-flags",
            "--expose_gc",
            "--title=flagged",
        ],
        source,
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "[\"--expose_gc\",\"--title=flagged\"] function flagged\n"
    );

    let out = run(&[], source);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "[] undefined starlingmonkey\n"
    );
}

/// A `--node-compat` process sets `STARLINGMONKEY_NODE_OPTIONS` in its environment, which a child
/// gets unless it is given an environment without it, so the runtime started by a shell in a child
/// has Node.js compatibility.
#[test]
fn options_variable_is_inherited() {
    let source = r#"
        const { execSync, spawnSync } = require("child_process");
        const options = (env) =>
            spawnSync("/bin/sh", ["-c", 'echo "[$STARLINGMONKEY_NODE_OPTIONS]"'], { env }).stdout.toString().trim();
        console.log(process.env.STARLINGMONKEY_NODE_OPTIONS);
        console.log(options(undefined), options({ ...process.env }), options({}));
        console.log(execSync(`"${process.execPath}" -e "console.log(typeof require)"`).toString().trim());
    "#;
    let out = run(&[], source);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let options = "--node-compat --allow-node-runtime-flags";
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{options}\n[{options}] [{options}] []\nfunction\n")
    );
}

/// Arguments after the script path that look like options of the runtime are the script's, and
/// don't keep `STARLINGMONKEY_NODE_OPTIONS` or a child process of the runtime from adding the
/// options they name.
#[test]
fn script_arguments_that_look_like_options_are_the_scripts() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.js");
    std::fs::write(
        &main,
        "const { execFileSync } = require('child_process');\n\
         const args = process.argv.slice(2);\n\
         console.log(JSON.stringify(args));\n\
         if (args[0] !== 'child') {\n\
         const argv = [__filename, 'child', ...args];\n\
         for (const env of [process.env, {}]) {\n\
         process.stdout.write(execFileSync(process.execPath, argv, { env }));\n\
         }\n\
         }\n",
    )
    .unwrap();
    for script_args in [
        &["-p", "8080"][..],
        &["--eval=console.log(1)"],
        &["--node-compat", "--allow-node-runtime-flags"],
        &["--", "-v"],
    ] {
        let list = |args: &[&str]| {
            let quoted: Vec<String> = args.iter().map(|arg| format!("{arg:?}")).collect();
            format!("[{}]\n", quoted.join(","))
        };
        let child = list(&[&["child"][..], script_args].concat());
        let expected = format!("{}{child}{child}", list(script_args));

        let given = Command::new(env!("CARGO_BIN_EXE_starlingmonkey"))
            .arg("--node-compat")
            .arg(&main)
            .args(script_args)
            .output()
            .expect("failed to run starling");
        let from_variable = Command::new(env!("CARGO_BIN_EXE_starlingmonkey"))
            .arg(&main)
            .args(script_args)
            .env("STARLINGMONKEY_NODE_OPTIONS", "--node-compat")
            .output()
            .expect("failed to run starling");
        for out in [given, from_variable] {
            assert_eq!(out.status.code(), Some(0), "{script_args:?}: {out:?}");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                expected,
                "{script_args:?}"
            );
        }
    }
}

/// `STARLINGMONKEY_NODE_OPTIONS` refuses options that run code, start a debugger or change what
/// runs, and arguments that aren't options, with exit status 9 and an error naming the option.
#[test]
fn options_variable_refuses_options_that_change_what_runs() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main.js");
    std::fs::write(&main, "console.log('ran');").unwrap();
    let run_with = |options: &str| {
        Command::new(env!("CARGO_BIN_EXE_starlingmonkey"))
            .arg(&main)
            .env("STARLINGMONKEY_NODE_OPTIONS", options)
            .output()
            .expect("failed to run starling")
    };

    let out = run_with(" --node-compat  --allow-node-runtime-flags --no-warnings ");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ran\n");

    for refused in [
        "-e",
        "--eval=1",
        "-ve",
        "--debug=listen:0",
        "--serve=8080",
        "app.js",
    ] {
        let out = run_with(&format!("--node-compat {refused}"));
        assert_eq!(out.status.code(), Some(9), "{refused}: {out:?}");
        assert!(out.stdout.is_empty(), "{refused}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!(
                "{refused} is not allowed in STARLINGMONKEY_NODE_OPTIONS"
            )),
            "{stderr}"
        );
    }
}

/// Without `--allow-node-runtime-flags`, a Node.js flag is an unknown option.
#[test]
fn flags_need_the_option() {
    let out = run(&["--expose-gc"], "");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
}

/// A rejected flag ends the process with an error naming it, before the script runs.
#[test]
fn rejected_flags_are_errors() {
    let out = run(
        &["--allow-node-runtime-flags", "--allow-natives-syntax"],
        "console.log('ran');",
    );
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Unsupported Node.js runtime flag `--allow-natives-syntax`"),
        "{stderr}"
    );

    let out = run(&["--allow-node-runtime-flags", "--no-such-flag"], "");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("Unknown Node.js runtime flag"));
}

/// `--no-warnings` keeps warnings from being printed, and still emits them on `process`.
#[test]
fn no_warnings_suppresses_printing() {
    let source = "process.on('warning', (w) => console.log('warning', w.message));\n\
                  process.emitWarning('careful');";
    let out = run(&["--allow-node-runtime-flags", "--no-warnings"], source);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "warning careful\n");
    assert!(out.stderr.is_empty(), "{out:?}");

    let out = run(&[], source);
    assert!(String::from_utf8_lossy(&out.stderr).contains("Warning: careful"));
}

/// `--expose-internals` makes `internal/` modules loadable.
#[test]
fn expose_internals_resolves_internal_modules() {
    let source = "const { internalBinding } = require('internal/test/binding');\n\
                  const { UV_ENOENT } = internalBinding('uv');\n\
                  const { stringToFlags } = require('internal/fs/utils');\n\
                  console.log(UV_ENOENT < 0, stringToFlags('r') === require('fs').constants.O_RDONLY);";
    let out = run(
        &[
            "--allow-node-runtime-flags",
            "--expose-internals",
            "--no-warnings",
        ],
        source,
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "true true\n");

    let out = run(&[], source);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
}

/// `internal/errors.kIsNodeError` is the symbol of the property that the errors of Node's `ERR_`
/// codes have.
#[test]
fn internal_errors_exports_the_is_node_error_symbol() {
    let source = "const { kIsNodeError } = require('internal/errors');\n\
                  let error;\n\
                  try { Buffer.alloc(-1); } catch (e) { error = e; }\n\
                  console.log(error[kIsNodeError], new Error('x')[kIsNodeError]);";
    let out = run(
        &[
            "--allow-node-runtime-flags",
            "--expose-internals",
            "--no-warnings",
        ],
        source,
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "true undefined\n");
}

/// `--abort-on-uncaught-exception` aborts the process on an uncaught exception, without calling
/// the `uncaughtException` listeners.
#[cfg(unix)]
#[test]
fn abort_on_uncaught_exception_aborts() {
    use std::os::unix::process::ExitStatusExt;

    let out = run(
        &[
            "--allow-node-runtime-flags",
            "--abort-on-uncaught-exception",
        ],
        "process.on('uncaughtException', () => console.log('listener'));\n\
         throw new Error('boom');",
    );
    assert_eq!(out.status.signal(), Some(6), "{out:?}");
    assert!(out.stdout.is_empty(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).starts_with("Uncaught Error: boom\n\nFROM\n"));
}

/// The frames `--abort-on-uncaught-exception` prints for functions in a scoped package have the
/// whole path of their file, which contains an `@`.
#[cfg(unix)]
#[test]
fn aborting_prints_the_frames_of_scoped_packages() {
    let dir = tempfile::tempdir().unwrap();
    let package = dir.path().join("@scope").join("package");
    std::fs::create_dir_all(&package).unwrap();
    let main = package.join("main.js");
    std::fs::write(
        &main,
        "function fail() { throw new Error('boom'); }\nfail();",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_starlingmonkey"))
        .args([
            "--node-compat",
            "--allow-node-runtime-flags",
            "--abort-on-uncaught-exception",
        ])
        .arg(&main)
        .output()
        .expect("failed to run starling");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("fail (/") && line.contains("/@scope/package/main.js:1:")),
        "{stderr}"
    );
}

/// `--dns-result-order` sets the initial `dns.getDefaultResultOrder()`, and an invalid value ends
/// the process with Node.js's message before the script runs.
#[test]
fn dns_result_order_sets_the_default_order() {
    let source = "console.log(require('node:dns').getDefaultResultOrder());";
    let out = run(
        &["--allow-node-runtime-flags", "--dns-result-order=ipv6first"],
        source,
    );
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ipv6first\n");
    let out = run(
        &["--allow-node-runtime-flags", "--dns-result-order=first"],
        source,
    );
    assert_ne!(out.status.code(), Some(0), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("must be one of: 'verbatim'"),
        "{out:?}"
    );
}
