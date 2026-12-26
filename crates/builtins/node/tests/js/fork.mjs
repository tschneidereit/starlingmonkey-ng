// `fork` of `node:child_process`, which runs the runtime's binary with an IPC channel, and the
// behavior of `process` that is only visible from another process. Only `starling/tests/modules.rs`
// runs this script, under the binary, so `process.execPath` is the runtime.

import { fork, spawnSync } from "node:child_process";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { eq, deepEq, once, throws, within } from "./harness.mjs";


const dir = mkdtempSync(join(tmpdir(), "child-process-"));
const module = join(dir, "child.cjs");
writeFileSync(module, `
  process.on("message", (message) => {
    if (message === "bye") process.disconnect();
    else process.send({ echo: message, connected: process.connected });
  });
`);
const child = fork(module);
eq(child.connected, true, "connected");
throws(() => child.send(undefined), "ERR_MISSING_ARGS", "send without a message");
child.send(1);
const [reply] = await within(once(child, "message"), "message");
deepEq(reply, { echo: 1, connected: true }, "reply");
child.send("bye");
await within(once(child, "disconnect"), "disconnect");
deepEq(await within(once(child, "close"), "fork close"), [0, null], "fork close");

// The child's `message` listeners keep its channel referenced after `process.channel` is
// replaced.
const kept = join(dir, "kept.cjs");
writeFileSync(kept, `
  process.channel = null;
  process.on("message", () => {});
  process.send("ready");
`);
const keptChild = fork(kept);
let keptExited = false;
keptChild.on("exit", () => { keptExited = true; });
await within(once(keptChild, "message"), "ready");
await new Promise((resolve) => setTimeout(resolve, 300));
eq(keptExited, false, "a message listener keeps the child running");
keptChild.kill();
deepEq(await within(once(keptChild, "exit"), "kept exit"), [null, "SIGTERM"], "kept exit");

// `args` and `options.stdio` can be proxies of arrays.
const argv = join(dir, "argv.cjs");
writeFileSync(argv, `process.send(process.argv.slice(2));`);
const proxied = fork(argv, new Proxy(["a", "b"], {}), { stdio: new Proxy([0, 1, 2, "ipc"], {}) });
const [proxiedArgv] = await within(once(proxied, "message"), "proxied arguments");
deepEq(proxiedArgv, ["a", "b"], "proxies of arrays");
proxied.kill();
await within(once(proxied, "exit"), "proxied exit");

let scripts = 0;
/** The path of a new CommonJS script with the code `source`. */
function script(source) {
  const path = join(dir, `script-${scripts++}.cjs`);
  writeFileSync(path, source);
  return path;
}

/** The result of running a script with the code `source` and the arguments `args`. */
const run = (source, args = [], options = {}) =>
  spawnSync(process.execPath, [script(source), ...args], { encoding: "utf8", timeout: 10000, ...options });

// The runtime gets its options also if a script argument equals one of them.
eq(
  run("console.log(JSON.stringify(process.argv.slice(2)))", ["x", "--node-compat", "y"], { env: {} }).stdout,
  '["x","--node-compat","y"]\n',
  "script arguments that equal options",
);

// Names and values of environment variables are UTF-8.
eq(
  run("console.log(process.env['GR\u00d6SSE'])", [], { env: { ...process.env, "GR\u00d6SSE": "\u00fc" } }).stdout,
  "\u00fc\n",
  "an environment variable with a non-ASCII name",
);

// `process.env` and `process.argv` are inspected with their contents before anything else used
// them.
eq(
  run(
    `const { inspect } = require("node:util");
     console.log(inspect(process.argv).includes(".cjs"), inspect(process.env).includes("STARLING_SHOWN: 'yes'"));`,
    [],
    { env: { ...process.env, STARLING_SHOWN: "yes" } },
  ).stdout,
  "true true\n",
  "inspecting process.argv and process.env",
);

// `exit` and `beforeExit` listeners get the exit code as it was set, and the parent gets its low
// byte.
{
  const events = run(`
    process.exitCode = 256;
    for (const event of ["beforeExit", "exit"]) process.on(event, (code) => console.log(event, code));
  `);
  deepEq([events.stdout, events.status], ["beforeExit 256\nexit 256\n", 0], "exit code 256");
  const negative = run(`process.on("exit", (code) => console.log(code)); process.exit(-1);`);
  deepEq([negative.stdout, negative.status], ["-1\n", 255], "exit code -1");
}

// `process.stdout` is a `Writable`: it decodes strings, calls callbacks in a later tick, and can be
// the destination of a pipeline and be ended.
{
  const { stdout, stderr } = run(`
    const { Readable, Writable, pipeline } = require("node:stream");
    const { stdout, stderr } = process;
    stdout.write("68690a", "hex", () => stdout.write("callback\\n"));
    stdout.write("written\\n");
    process.nextTick(() => {
      pipeline(Readable.from(["piped\\n"]), stdout, (error) => {
        stderr.write(\`pipeline \${error} \${stdout instanceof Writable}\\n\`);
      });
    });
  `);
  eq(stdout, "hi\nwritten\ncallback\npiped\n", "the output of process.stdout");
  eq(stderr, "pipeline undefined true\n", "a pipeline into process.stdout");
  const ended = run(`process.stdout.end("last\\n", () => process.stderr.write("ended\\n"));`);
  deepEq([ended.stdout, ended.stderr], ["last\n", "ended\n"], "ending process.stdout");
}

// Closed standard streams: a warning is dropped, a write to `process.stdout` emits `error`, and an
// uncaught exception exits with code 1.
{
  const child = fork(
    script(`
      process.stdout.on("error", (error) => process.send(error.code));
      process.on("message", (message) => {
        if (message === "warn") {
          process.emitWarning("unseen");
          setImmediate(() => process.send("warned"));
        } else if (message === "write") {
          process.stdout.write("unseen");
        } else {
          throw new Error("unseen");
        }
      });
      process.send("ready");
    `),
    { silent: true },
  );
  await within(once(child, "message"), "the child with closed streams");
  for (const stream of [child.stdout, child.stderr]) {
    const closed = once(stream, "close");
    stream.destroy();
    await within(closed, "closing a stream");
  }
  for (const [message, expected] of [["warn", "warned"], ["write", "EPIPE"]]) {
    const reply = once(child, "message");
    child.send(message);
    deepEq(await within(reply, message), [expected, null], message);
  }
  const exited = once(child, "exit");
  child.send("throw");
  deepEq(await within(exited, "exit with closed streams"), [1, null], "exit with closed streams");
}

// Output to a standard output that doesn't block, as another process that shares it can make it, is
// written whole.
if (spawnSync("perl", ["-v"]).status === 0) {
  for (const [method, length] of [["process.stdout.write", 1 << 20], ["console.log", (1 << 20) + 1]]) {
    const file = script(`${method}("x".repeat(1 << 20));`);
    const { stdout } = spawnSync(
      "perl",
      ["-MFcntl", "-e", "fcntl(STDOUT, F_SETFL, O_NONBLOCK); exec @ARGV", process.execPath, "--node-compat", file],
      { encoding: "utf8", maxBuffer: Infinity, timeout: 10000 },
    );
    eq(stdout.length, length, `${method} to a non-blocking standard output`);
  }
}

// The channel of an unreferenced child keeps the parent running after a message was sent.
eq(
  run(`
    if (process.argv[2] === "child") {
      process.on("message", (message) => setTimeout(() => {
        process.send("reply to " + message);
        process.disconnect();
      }, 50));
    } else {
      const child = require("node:child_process").fork(__filename, ["child"], { stdio: ["ignore", "ignore", "ignore", "ipc"] });
      child.unref();
      child.on("message", (message) => console.log(message));
      child.send("hi");
    }
  `).stdout,
  "reply to hi\n",
  "a reply of an unreferenced child",
);

// Signals: a listener replaces the default action, which is restored once it is removed, and doesn't
// keep the process running.
{
  const graceful = fork(script(`
    const timer = setInterval(() => {}, 1000);
    process.on("SIGTERM", (name, number) => {
      process.exitCode = number + 1;
      clearInterval(timer);
    });
    process.send("ready");
  `));
  await within(once(graceful, "message"), "the child with a SIGTERM listener");
  graceful.kill();
  deepEq(await within(once(graceful, "exit"), "a graceful exit"), [16, null], "a graceful exit");

  const single = fork(script(`
    setInterval(() => {}, 1000);
    process.once("SIGTERM", () => process.send("received"));
    process.send("ready");
  `));
  await within(once(single, "message"), "the child with a single listener");
  const received = once(single, "message");
  single.kill();
  await within(received, "the first SIGTERM");
  single.kill();
  deepEq(await within(once(single, "exit"), "the second SIGTERM"), [null, "SIGTERM"], "the restored action");

  const idle = run(`process.on("SIGTERM", () => {});`);
  deepEq([idle.status, idle.signal], [0, null], "a process with nothing but a signal listener");
}

// `_forkChild` connects `process` over a duplicate of a descriptor that another channel owns, so
// disconnecting both closes each descriptor once.
{
  const { status, stdout, stderr } = run(`
    const cp = require("node:child_process");
    const child = cp.spawn("/bin/sh", ["-c", "read -r l <&3"], {
      stdio: ["ignore", "ignore", "ignore", "ipc"],
    });
    cp._forkChild(child.channel.fd);
    console.log(process.connected, process.channel.fd !== child.channel.fd);
    child.disconnect();
    setTimeout(() => process.disconnect(), 10);
  `);
  deepEq([status, stdout, stderr], [0, "true true\n", ""], "a channel over a foreign descriptor");
}
