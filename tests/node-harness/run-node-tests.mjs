#!/usr/bin/env node
// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception
//
// Runs Node.js's own tests from test/parallel against StarlingMonkey's `--node-compat` mode, and
// compares the results with tests/node-harness/expectations.json. Tests run with
// `--node-http-listen`, so their HTTP servers accept connections.
//
// The tests come from a sparse clone of Node.js at the tag scripts/clone-node-tests.sh pins. Each
// test runs as its own process with Node's unmodified test/common, and passes if it exits with
// status 0 within the timeout. A test that calls `common.skip()` counts as skipped.
//
// Usage:
//   node tests/node-harness/run-node-tests.mjs [options] [pattern...]
//
// Options:
//   --node-root=PATH        The Node.js clone (default: deps/node)
//   --target=TARGET         Execution target: native, wasm, wasi-http, or deno or bun for comparison
//                           runs (default: native)
//   --runtime=PATH          The starlingmonkey binary, starling.wasm for --target=wasm and
//                           --target=wasi-http, or the deno or bun binary (default: debug/starlingmonkey or
//                           wasm32-wasip3/release/starling.wasm in CARGO_TARGET_DIR or target/,
//                           deps/deno-bin/deno or deps/bun-bin/bun)
//   --timeout=MS            Per-test timeout (default: 30000)
//   -j N                    Tests run at once (default: the number of CPUs)
//   --update-expectations   Record the current results as the expectations
//   --mark-flaky            Record the selected tests as FLAKY on the target, without running them
//   --json=FILE             Write each test's status, skip reason, failure signature and output
//                           excerpt to FILE, for tests/node-harness/report.mjs
//   -v                      Print the output of failing tests
//
// tests.txt lists the tests to run, as file name globs, and the tests to leave out, as globs with a
// leading `!`. Tests whose source shows that they need something the runtime can't provide are
// skipped without running, with the reason recorded: runtime flags the runtime doesn't accept,
// workers, `cluster` or `inspector`, and on wasm, which can't spawn processes, child processes. The
// runtime gets the other flags of a test's `// Flags:` line with `--allow-node-runtime-flags`.
//
// `--target=wasi-http` serves each test with `wasmtime serve` instead of running it as a command:
// the test's HTTP servers get their requests through the component's `wasi:http/handler` export, and
// its clients send theirs through the host's `wasi:http` client. wasi-http-driver.cjs, the content
// script, runs the test at its top level. The harness forwards a few ports to the host's, for the
// tests' servers to listen on, and ends the test once the top level's event loop has no work left.
//
// `--target=deno` and `--target=bun` run the tests under Deno or Bun, as
// scripts/fetch-other-runtimes.sh downloads them, without the tests' runtime flags. These runs are
// not compared with expectations.json and can't update it. Their `--json` output gives
// tests/node-harness/report.mjs the tests those runtimes pass.
//
// expectations.json maps each test to `{ "status": "PASS" | "FAIL" | "SKIP" | "FLAKY" }`, with
// `wasm_status` if the wasm target's result differs, and `wasi_http_status` if the wasi-http
// target's result differs from the wasm target's. `FLAKY` marks a test whose result varies between
// runs: its result is neither compared nor recorded. An update changes only the expectations of the
// target that ran. The run exits with status 1 if a test's status changes to anything but `PASS`, or if
// a test without an expectation fails, and with status 2 if no test was selected.

import { spawn, execFileSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, readdirSync, realpathSync, rmSync, statSync, writeFileSync } from "node:fs";
import { cpus } from "node:os";
import net from "node:net";
import path from "node:path";

const HARNESS_DIR = path.dirname(new URL(import.meta.url).pathname);
const REPO_ROOT = path.resolve(HARNESS_DIR, "../..");
// The directory Cargo builds into: `CARGO_TARGET_DIR`, or the repository's `target`.
const TARGET_DIR = process.env.CARGO_TARGET_DIR
  ? path.resolve(process.env.CARGO_TARGET_DIR)
  : path.join(REPO_ROOT, "target");
const TESTS_FILE = path.join(HARNESS_DIR, "tests.txt");
const EXPECTATIONS_FILE = path.join(HARNESS_DIR, "expectations.json");
// The directory for each test's temporary directory. The wasm target preopens it under the same
// name. macOS's per-user temporary directory doesn't work there, since it is reached through the
// `/var` symlink, outside the preopen.
const TEMP_ROOT = "/tmp";

/** The reasons to skip a test without running it, by a pattern its source matches. */
const SKIP_PATTERNS = [
  [/require\(['"](node:)?cluster['"]\)/, "uses cluster"],
  [/new Worker\(|require\(['"](node:)?worker_threads['"]\)/, "uses worker threads"],
  [/require\(['"](node:)?inspector(\/promises)?['"]\)/, "uses the inspector"],
];

/** The reasons to skip a test on wasm, where processes can't be spawned, by a pattern its source matches. */
const WASM_SKIP_PATTERNS = [
  [/require\(['"](node:)?child_process['"]\)/, "spawns child processes"],
  [/common\.spawnPromisified|common\.childShouldThrowAndAbort|spawnSyncAndExit/, "spawns child processes"],
];

/**
 * The Node.js runtime flags the runtime accepts, by name with dashes. A test whose `// Flags:` line
 * has another flag is skipped, since the runtime would exit before running it. The runtime gets
 * the flags with `--allow-node-runtime-flags`. The list has the flags that `apply` and `IGNORED`
 * in `crates/builtins/node/src/runtime_flags.rs` accept. `crates/builtins/node/tests/runtime_flags.rs`
 * checks that the runtime accepts every flag of the list.
 */
const SUPPORTED_FLAGS = [
  "abort-on-uncaught-exception",
  "deprecation",
  "dns-result-order",
  "experimental-stream-iter",
  "experimental-vm-modules",
  "experimental-websocket",
  "expose-gc",
  "expose-internals",
  "insecure-http-parser",
  "max-old-space-size",
  "max-semi-space-size",
  "network-family-autoselection",
  "network-family-autoselection-attempt-timeout",
  "no-concurrent-array-buffer-sweeping",
  "no-deprecation",
  "no-experimental-websocket",
  "no-network-family-autoselection",
  "no-warnings",
  "pending-deprecation",
  "test-udp-no-try-send",
  "throw-deprecation",
  "title",
  "trace-deprecation",
  "trace-warnings",
  "unhandled-rejections",
  "warnings",
  "zero-fill-buffers",
];

/** The flags of the `// Flags:` line in `source`, as test/common reads them. */
function testFlags(source) {
  const match = /\/\/ Flags:\s+(--.*)$/m.exec(source);
  return match ? match[1].split(/\s+/).filter(Boolean) : [];
}

/** Whether `config` runs the wasm runtime. */
function isWasm(config) {
  return config.target === "wasm" || config.target === "wasi-http";
}

/** The name of runtime flag `flag`, without leading dashes or a value, and with dashes. */
function flagName(flag) {
  return flag.replace(/^-+/, "").split("=")[0].replaceAll("_", "-");
}

/** The runtime arguments that pass the `// Flags:` of `file` to the runtime. */
function flagArgs(config, file) {
  const flags = testFlags(readFileSync(path.join(config.nodeRoot, "test/parallel", file), "utf8"));
  return flags.length > 0 ? ["--allow-node-runtime-flags", ...flags] : [];
}

/** The comparison targets: each runtime's default binary and its arguments before the test. */
const OTHER_RUNTIMES = {
  deno: {
    runtime: "deps/deno-bin/deno",
    args: [
      "run",
      "-A",
      "--quiet",
      "--unstable-detect-cjs",
      "--unstable-bare-node-builtins",
      "--unstable-node-globals",
      "--unstable-unsafe-proto",
    ],
  },
  bun: { runtime: "deps/bun-bin/bun", args: [] },
};

function parseArgs(argv) {
  const config = {
    nodeRoot: path.join(REPO_ROOT, "deps/node"),
    target: "native",
    runtime: null,
    timeout: 30000,
    jobs: cpus().length,
    update: false,
    markFlaky: false,
    json: null,
    verbose: false,
    patterns: [],
  };
  for (let index = 0; index < argv.length; index++) {
    const arg = argv[index];
    const value = (name) => arg.slice(name.length + 1);
    if (arg.startsWith("--node-root=")) config.nodeRoot = path.resolve(value("--node-root"));
    else if (arg.startsWith("--target=")) config.target = value("--target");
    else if (arg.startsWith("--runtime=")) config.runtime = path.resolve(value("--runtime"));
    else if (arg.startsWith("--timeout=")) config.timeout = Number(value("--timeout"));
    else if (arg === "-j") config.jobs = Number(argv[++index]);
    else if (arg === "--update-expectations") config.update = true;
    else if (arg === "--mark-flaky") config.markFlaky = true;
    else if (arg.startsWith("--json=")) config.json = path.resolve(value("--json"));
    else if (arg === "-v") config.verbose = true;
    else if (arg === "--help") {
      const lines = readFileSync(new URL(import.meta.url), "utf8").split("\n").slice(1);
      console.log(lines.slice(0, lines.findIndex((line) => !line.startsWith("//"))).join("\n"));
      process.exit(0);
    } else if (arg.startsWith("-")) {
      console.error(`Unknown option ${arg}`);
      process.exit(2);
    } else config.patterns.push(arg);
  }
  if (!["native", "wasm", "wasi-http", ...Object.keys(OTHER_RUNTIMES)].includes(config.target)) {
    console.error(`Unknown target ${config.target}`);
    process.exit(2);
  }
  config.runtime ??= OTHER_RUNTIMES[config.target]
    ? path.join(REPO_ROOT, OTHER_RUNTIMES[config.target].runtime)
    : path.join(TARGET_DIR, isWasm(config) ? "wasm32-wasip3/release/starling.wasm" : "debug/starlingmonkey");
  if ((config.update || config.markFlaky) && OTHER_RUNTIMES[config.target]) {
    console.error(`--update-expectations and --mark-flaky can't be used with --target=${config.target}`);
    process.exit(2);
  }
  if (config.markFlaky && (config.update || config.patterns.length === 0)) {
    console.error("--mark-flaky needs test patterns and can't be combined with --update-expectations");
    process.exit(2);
  }
  return config;
}

/** A regular expression for the file name glob `glob`, where `*` matches any characters. */
function globToRegExp(glob) {
  return new RegExp(`^${glob.replace(/[.+^${}()|[\]\\]/g, "\\$&").replace(/\*/g, ".*")}$`);
}

/**
 * The tests tests.txt selects that match one of `patterns`, or all of them without patterns. A
 * test is selected if it matches a glob line and no `!` glob line.
 */
function selectTests(config) {
  const lines = readFileSync(TESTS_FILE, "utf8")
    .split("\n")
    .map((line) => line.replace(/#.*/, "").trim())
    .filter(Boolean);
  const included = lines.filter((line) => !line.startsWith("!")).map(globToRegExp);
  const excluded = lines.filter((line) => line.startsWith("!")).map((line) => globToRegExp(line.slice(1)));
  const files = readdirSync(path.join(config.nodeRoot, "test/parallel")).filter(
    (file) =>
      /\.(js|mjs|cjs)$/.test(file) &&
      included.some((glob) => glob.test(file)) &&
      !excluded.some((glob) => glob.test(file)),
  );
  return files
    .filter((file) => config.patterns.length === 0 || config.patterns.some((pattern) => file.includes(pattern)))
    .sort();
}

/** The reason to skip `file` without running it, or `null`. */
function skipReason(config, file) {
  const source = readFileSync(path.join(config.nodeRoot, "test/parallel", file), "utf8");
  const unsupported = testFlags(source).find((flag) => !SUPPORTED_FLAGS.includes(flagName(flag)));
  if (unsupported) return `needs the unsupported runtime flag ${unsupported}`;
  const patterns = isWasm(config) ? [...SKIP_PATTERNS, ...WASM_SKIP_PATTERNS] : SKIP_PATTERNS;
  for (const [pattern, reason] of patterns) {
    if (pattern.test(source)) return reason;
  }
  return null;
}

/**
 * The Node.js clone's path in the guest. The guest's root is the repository, and a clone outside
 * the repository is mapped to `/node`.
 */
function guestNodeRoot(config) {
  return config.nodeRoot.startsWith(REPO_ROOT + path.sep)
    ? "/" + path.relative(REPO_ROOT, config.nodeRoot)
    : "/node";
}

/** The guest's path of `host`, a path in the Node.js clone. */
function guestPath(config, host) {
  return path.posix.join(guestNodeRoot(config), path.relative(config.nodeRoot, host));
}

/**
 * The wasmtime options that map the repository, the Node.js clone and the temporary directory into
 * the guest. The clone is mapped separately, since WASI doesn't follow a symbolic link out of a
 * preopened directory.
 */
function guestDirs(config) {
  return [
    `--dir=${REPO_ROOT}::/`,
    `--dir=${realpathSync(config.nodeRoot)}::${guestNodeRoot(config)}`,
    `--dir=${TEMP_ROOT}`,
  ];
}

/** The command and arguments that run `file` on the configured target, with `env`. */
function command(config, file, env) {
  const testPath = path.join(config.nodeRoot, "test/parallel", file);
  const other = OTHER_RUNTIMES[config.target];
  if (other) {
    return { command: config.runtime, args: [...other.args, testPath], env: { ...process.env, ...env } };
  }
  if (!isWasm(config)) {
    return {
      command: config.runtime,
      args: ["--node-compat", "--node-http-listen", ...flagArgs(config, file), testPath],
      env: { ...process.env, ...env },
    };
  }
  if (config.target === "wasi-http") {
    const runtimeConfig = [
      "--node-compat",
      "--allow-blocking-host-io",
      ...flagArgs(config, file),
      "/tests/node-harness/wasi-http-driver.cjs",
    ].join(" ");
    const guestEnv = {
      ...env,
      NODE_TEST_FILE: guestPath(config, testPath),
      STARLINGMONKEY_CONFIG: runtimeConfig,
      STARLING_TRACE_IDLE: "1",
    };
    return {
      command: "wasmtime",
      args: [
        "serve",
        "--addr=127.0.0.1:0",
        "--no-logging-prefix",
        "--max-instance-reuse-count=1000000",
        "--max-instance-concurrent-reuse-count=1000000",
        "--idle-instance-timeout=3600s",
        ...guestDirs(config),
        "-Scli=y,inherit-network=y,tcp=y,udp=y,allow-ip-name-lookup=y,http=y,p3=y",
        "-Wcomponent-model-async=y",
        ...Object.entries(guestEnv).map(([name, value]) => `--env=${name}=${value}`),
        config.runtime,
      ],
      // With several threads, the host starts another instance for a request that arrives while
      // this one runs guest code. CONNECTION_INTERVAL covers requests that arrive together.
      env: { ...process.env, TOKIO_WORKER_THREADS: "1" },
    };
  }
  return {
    command: "wasmtime",
    args: [
      "run",
      ...guestDirs(config),
      "-Sinherit-network=y,tcp=y,udp=y,http=y,p3=y",
      "-Wcomponent-model-async=y",
      ...Object.entries(env).map(([name, value]) => `--env=${name}=${value}`),
      config.runtime,
      "--node-compat",
      "--node-http-listen",
      ...flagArgs(config, file),
      guestPath(config, testPath),
    ],
    env: process.env,
  };
}

/** The process groups of the tests running, which SIGINT and SIGTERM end with the harness. */
const runningGroups = new Set();
for (const [signal, code] of [["SIGINT", 130], ["SIGTERM", 143]]) {
  process.on(signal, () => {
    for (const pid of runningGroups) {
      try {
        process.kill(-pid, "SIGKILL");
      } catch {}
    }
    process.exit(code);
  });
}

/** The number of ports a served test's servers can listen on. */
const FORWARDED_PORTS = 16;

/** How long a served test's requests get to finish once its top level's event loop has. */
const FINISH_DELAY = 100;

/**
 * The milliseconds between two connections forwarded to the host. The host starts another instance
 * for a request that arrives before the instance has started waiting for I/O with the previous one.
 */
const CONNECTION_INTERVAL = 20;

/** How often a served test is run again when the host started a second instance for a request. */
const SECOND_INSTANCE_RETRIES = 4;

/** Listen on a free port on both loopback addresses. Each connection goes to `onConnection`. */
async function listenOnLoopback(onConnection) {
  const listen = (port, host) =>
    new Promise((resolve, reject) => {
      const server = net.createServer({ allowHalfOpen: true }, onConnection);
      server.on("error", reject);
      server.listen(port, host, () => resolve(server));
    });
  for (;;) {
    const v4 = await listen(0, "127.0.0.1");
    try {
      return [v4, await listen(v4.address().port, "::1")];
    } catch (error) {
      if (error.code !== "EADDRINUSE") return [v4];
      v4.close();
    }
  }
}

/**
 * Serve `file` with `wasmtime serve`, and resolve with its status and output. The test ends with
 * the exit code the driver prints, or when the host exits or the timeout expires.
 */
async function runServed(config, file, retries = SECOND_INSTANCE_RETRIES) {
  const testDir = mkdtempSync(path.join(TEMP_ROOT, "starling-node-test-"));
  let hostPort;
  const connections = new Set();
  let nextConnection = 0;
  const forward = async (client) => {
    const delay = nextConnection - performance.now();
    nextConnection = Math.max(nextConnection, performance.now()) + CONNECTION_INTERVAL;
    connections.add(client);
    client.on("error", () => client.destroy());
    if (delay > 0) await new Promise((resolve) => setTimeout(resolve, delay));
    if (client.destroyed) return void connections.delete(client);
    // A client of another test can connect to a port it used before.
    if (hostPort === undefined) return void client.destroy();
    const host = net.connect({ port: hostPort, host: "127.0.0.1", allowHalfOpen: true });
    for (const [from, to] of [
      [client, host],
      [host, client],
    ]) {
      connections.add(from);
      from.on("error", () => to.destroy());
      from.on("close", () => {
        connections.delete(from);
        if (from.readableEnded) to.end();
        else to.destroy();
      });
      from.pipe(to);
    }
  };
  const forwarders = [];
  for (let index = 0; index <= FORWARDED_PORTS; index++) forwarders.push(await listenOnLoopback(forward));
  const [commonPort, ...ports] = forwarders.map(([server]) => server.address().port);
  const env = {
    NODE_TEST_DIR: testDir,
    NODE_TEST_KNOWN_GLOBALS: "0",
    NODE_SKIP_FLAG_CHECK: "1",
    NODE_COMMON_PORT: commonPort,
    NODE_TEST_PORTS: ports.join(","),
  };
  const { command: program, args, env: processEnv } = command(config, file, env);
  const child = spawn(program, args, { cwd: config.nodeRoot, env: processEnv, detached: true });
  runningGroups.add(child.pid);
  let output = "";
  const control = (name) =>
    fetch(`http://127.0.0.1:${hostPort}/__harness/${name}`)
      .then((response) => response.arrayBuffer())
      .catch(() => {});
  const result = await new Promise((resolve) => {
    const timer = setTimeout(() => {
      output += `\n[timed out after ${config.timeout} ms]`;
      resolve({ status: "FAIL" });
    }, config.timeout);
    let finishing = false;
    const onData = (data) => {
      output += data;
      if (hostPort === undefined) {
        hostPort = /Serving HTTP on http:\/\/[^/]*:(\d+)\//.exec(output)?.[1];
        if (hostPort !== undefined) control("start");
      }
      const exited = /__harness_exit__ (\d+)$/m.exec(output);
      if (exited) {
        clearTimeout(timer);
        const skipped = exited[1] === "0" && /^1\.\.0 # Skipped:/m.test(output);
        resolve({ status: skipped ? "SKIP" : exited[1] === "0" ? "PASS" : "FAIL" });
      } else if (!finishing && /starling: startup event loop finished$/m.test(output)) {
        finishing = true;
        setTimeout(() => control("finish"), FINISH_DELAY);
      }
    };
    child.stdout.on("data", onData);
    child.stderr.on("data", onData);
    child.on("close", (code, signal) => {
      clearTimeout(timer);
      if (signal) output += `\n[killed by ${signal}]`;
      resolve({ status: "FAIL" });
    });
  });
  try {
    process.kill(-child.pid, "SIGKILL");
  } catch {}
  runningGroups.delete(child.pid);
  for (const server of forwarders.flat()) server.close();
  for (const connection of connections) connection.destroy();
  rmSync(testDir, { recursive: true, force: true });
  if (output.includes("__harness_second_instance__")) {
    if (retries > 0) return runServed(config, file, retries - 1);
    output = `[the host started a second instance in every try]\n${output}`;
  }
  output = output
    .split("\n")
    .filter((line) => !/^starling: |^__harness_exit__ |^Serving HTTP on /.test(line))
    .join("\n");
  return { ...result, output };
}

/** Run `file`, and resolve with its status and output. */
function runTest(config, file) {
  if (config.target === "wasi-http") return runServed(config, file);
  const testDir = mkdtempSync(path.join(TEMP_ROOT, "starling-node-test-"));
  const env = {
    NODE_TEST_DIR: testDir,
    NODE_TEST_KNOWN_GLOBALS: "0",
    NODE_SKIP_FLAG_CHECK: "1",
  };
  const { command: program, args, env: processEnv } = command(config, file, env);
  return new Promise((resolve) => {
    // The test leads a process group, so the processes it spawned and left running, which keep its
    // output pipes open, end with it.
    const child = spawn(program, args, { cwd: config.nodeRoot, env: processEnv, detached: true });
    runningGroups.add(child.pid);
    const killGroup = () => {
      try {
        process.kill(-child.pid, "SIGKILL");
      } catch {}
    };
    let output = "";
    child.stdout.on("data", (data) => (output += data));
    child.stderr.on("data", (data) => (output += data));
    child.on("exit", killGroup);
    const timer = setTimeout(() => {
      killGroup();
      output += `\n[timed out after ${config.timeout} ms]`;
    }, config.timeout);
    child.on("close", (code, signal) => {
      clearTimeout(timer);
      runningGroups.delete(child.pid);
      if (signal && !output.includes("[timed out after")) output += `\n[killed by ${signal}]`;
      rmSync(testDir, { recursive: true, force: true });
      // A test that skips exits with status 0 after printing the skip line.
      const skipped = code === 0 && /^1\.\.0 # Skipped:/m.test(output);
      const status = skipped ? "SKIP" : code === 0 ? "PASS" : "FAIL";
      resolve({ status, output });
    });
  });
}

/**
 * The signature of a failing test's `output`, which groups failures with the same cause: the
 * unimplemented API, `http-command-mode` for a server that needs serve mode, `timeout`, `crash`,
 * `assertion`, `not-a-function:<expression>`, or the first error's name and code.
 */
function failureSignature(output) {
  if (output.includes("[timed out after")) return "timeout";
  const unimplemented = /The (\S+) method is not implemented/.exec(output);
  if (unimplemented) return `unimplemented:${unimplemented[1]}`;
  if (output.includes("ERR_SERVE_MODE_REQUIRED")) return "http-command-mode";
  if (/panicked at|Segmentation fault|SIGSEGV|SIGABRT|Assertion failure:|\[killed by SIG/.test(output)) return "crash";
  const notFunction = /(\S+) is not a function/.exec(output);
  if (notFunction) return `not-a-function:${notFunction[1]}`;
  if (/AssertionError|ERR_ASSERTION|Expected values to be|Mismatched .* function calls/.test(output)) return "assertion";
  const code = /code: '([A-Z_0-9]+)'|code="?([A-Z_0-9]+)"?/.exec(output);
  const name = /\b([A-Z][A-Za-z]*Error)\b/.exec(output);
  if (name || code) return `error:${name?.[1] ?? "Error"}${code ? `[${code[1] ?? code[2]}]` : ""}`;
  return "other";
}

/** The skip message `common.skip()` printed in `output`, if any. */
function skipMessage(output) {
  return /^1\.\.0 # Skipped: (.*)$/m.exec(output)?.[1];
}

/** Warn if `runtime` is older than the repository's last commit, for a binary built before it. */
function warnIfStale(runtime) {
  if (!existsSync(runtime) || !runtime.startsWith(REPO_ROOT)) return;
  let committed;
  try {
    committed = Number(execFileSync("git", ["-C", REPO_ROOT, "log", "-1", "--format=%ct"], { encoding: "utf8" }));
  } catch {
    return;
  }
  if (statSync(runtime).mtimeMs / 1000 < committed) {
    console.warn(`Warning: ${path.relative(REPO_ROOT, runtime)} is older than the last commit.`);
  }
}

/** Write `expectations` to expectations.json, sorted by test name. */
function writeExpectations(expectations) {
  const sorted = Object.fromEntries(Object.entries(expectations).sort(([a], [b]) => a.localeCompare(b, 'en')));
  writeFileSync(EXPECTATIONS_FILE, JSON.stringify(sorted, null, 2) + "\n");
  console.log(`Updated ${EXPECTATIONS_FILE}`);
}

/** The status of each target in an expectations.json entry. A target without one has the previous one's. */
const STATUS_FIELDS = { native: "status", wasm: "wasm_status", "wasi-http": "wasi_http_status" };

/** The expected status of `file` on `target`, or `undefined` without one. */
function expectedStatus({ target }, expectations, file) {
  let status;
  for (const [name, field] of Object.entries(STATUS_FIELDS)) {
    status = expectations[file]?.[field] ?? status;
    if (name === target) break;
  }
  return status;
}

/** Record `status` for `file` on the configured target, and keep the other targets' statuses. */
function recordStatus(config, expectations, file, status) {
  const entry = { ...(expectations[file] ?? {}) };
  const statuses = Object.keys(STATUS_FIELDS).map((target) =>
    target === config.target ? status : expectedStatus({ target }, expectations, file) ?? status,
  );
  Object.values(STATUS_FIELDS).forEach((field, index) => {
    if (index > 0 && statuses[index] === statuses[index - 1]) delete entry[field];
    else entry[field] = statuses[index];
  });
  expectations[file] = entry;
  return entry;
}

async function main() {
  const config = parseArgs(process.argv.slice(2));
  if (!existsSync(path.join(config.nodeRoot, "test/parallel"))) {
    console.error(`No Node.js tests at ${config.nodeRoot}; run scripts/clone-node-tests.sh.`);
    process.exit(2);
  }
  if (isWasm(config)) execFileSync("wasmtime", ["--version"]);
  warnIfStale(config.runtime);
  const compared = !OTHER_RUNTIMES[config.target];
  const expectations = compared && existsSync(EXPECTATIONS_FILE) ? JSON.parse(readFileSync(EXPECTATIONS_FILE, "utf8")) : {};
  const tests = selectTests(config);
  if (config.markFlaky) {
    if (tests.length === 0) {
      console.error("No tests selected.");
      process.exit(2);
    }
    for (const file of tests) {
      recordStatus(config, expectations, file, "FLAKY");
      console.log(`FLAKY ${file}`);
    }
    writeExpectations(expectations);
    return;
  }
  const results = new Map();
  const queue = [...tests];
  const started = Date.now();

  async function worker() {
    while (queue.length > 0) {
      const file = queue.shift();
      const reason = skipReason(config, file);
      const result = reason ? { status: "SKIP", output: reason, reason } : await runTest(config, file);
      results.set(file, result);
      const expected = expectedStatus(config, expectations, file);
      const marker =
        expected === undefined
          ? "?"
          : expected === result.status || expected === "FLAKY"
            ? " "
            : result.status === "PASS"
              ? "+"
              : "-";
      if ((compared && marker !== " ") || config.verbose) {
        console.log(`${marker} ${result.status.padEnd(4)} ${file}${result.reason ? ` (${result.reason})` : ""}`);
      }
      if (config.verbose && result.status === "FAIL") {
        console.log(result.output.split("\n").slice(0, 12).map((line) => `      ${line}`).join("\n"));
      }
    }
  }
  await Promise.all(Array.from({ length: Math.max(1, config.jobs) }, worker));

  if (tests.length === 0) {
    console.error("No tests selected.");
    process.exit(2);
  }
  const counts = { PASS: 0, FAIL: 0, SKIP: 0 };
  const regressions = [];
  const improvements = [];
  const unexpected = [];
  for (const file of tests) {
    const { status } = results.get(file);
    counts[status]++;
    const expected = expectedStatus(config, expectations, file);
    if (expected === "FLAKY") continue;
    if (expected === undefined) unexpected.push(`${file} (${status}, no expectation)`);
    else if (expected !== "PASS" && status === "PASS") improvements.push(file);
    else if (expected !== status) regressions.push(`${file} (${status}, expected ${expected})`);
  }

  if (config.update) {
    for (const file of tests) {
      if (expectedStatus(config, expectations, file) === "FLAKY") continue;
      const { status, reason } = results.get(file);
      const entry = recordStatus(config, expectations, file, status);
      const skipped = Object.values(STATUS_FIELDS).some((field) => entry[field] === "SKIP");
      if (reason) entry.reason = reason;
      else if (!skipped) delete entry.reason;
    }
    writeExpectations(expectations);
  }

  if (config.json) {
    const report = {
      target: config.target,
      runtime: path.relative(REPO_ROOT, config.runtime),
      date: new Date().toISOString(),
      tests: Object.fromEntries(
        tests.map((file) => {
          const { status, output, reason } = results.get(file);
          const entry = { status };
          if (status === "SKIP") entry.reason = reason ?? skipMessage(output) ?? "skipped";
          if (status === "FAIL") {
            entry.signature = failureSignature(output);
            entry.excerpt = output.split("\n").filter((line) => line.trim()).slice(0, 6).join("\n").slice(0, 600);
          }
          return [file, entry];
        }),
      ),
    };
    writeFileSync(config.json, JSON.stringify(report, null, 2) + "\n");
    console.log(`Wrote ${config.json}`);
  }

  const seconds = ((Date.now() - started) / 1000).toFixed(1);
  console.log(
    `\n${counts.PASS} passed, ${counts.FAIL} failed, ${counts.SKIP} skipped of ${tests.length} tests ` +
      `(${config.target}, ${seconds}s): ${improvements.length} newly passing, ${regressions.length} regressed`,
  );
  if (compared && unexpected.length > 0 && !config.update) {
    console.log(`Without expectations:\n${unexpected.map((file) => `  ${file}`).join("\n")}`);
  }
  if (regressions.length > 0) {
    console.log(`Regressions:\n${regressions.map((file) => `  ${file}`).join("\n")}`);
  }
  const newFailure = compared && tests.some((file) => !expectations[file] && results.get(file).status === "FAIL");
  if (!config.update && (regressions.length > 0 || newFailure)) process.exit(1);
}

main();
