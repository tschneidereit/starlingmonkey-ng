// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, realpathSync, writeFileSync } from "node:fs";
import { connect, createServer, type Socket } from "node:net";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import { HOST_TEMPLATES, hostCommand, type HostLaunch } from "../src/hosts.ts";
import { WASM_SERVER, debuggeeConfiguration, supervisorOptions } from "../src/launch.ts";
import { stopAll } from "../src/processes.ts";
import { SocketAdapter } from "../src/adapters.ts";
import { Supervisor, type SupervisorOptions } from "../src/supervisor.ts";
import { Client, STARLINGMONKEY, STARLING_WASM } from "./client.ts";

/** Writes `lines` to `main.js` in a new directory, and returns the directory and the script. */
function script(lines: string[]): { dir: string; file: string } {
  const dir = realpathSync(mkdtempSync(path.join(tmpdir(), "starling-debug-test-")));
  const file = path.join(dir, "main.js");
  writeFileSync(file, `${lines.join("\n")}\n`);
  return { dir, file };
}

const COUNTER = ["let total = 0;", "for (let i = 0; i < 2; i++) {", "  total += i;", "}", "console.log('total', total);"];

/**
 * Starts a supervisor session for `options`, and returns its client and a promise of the first
 * debuggee's connection.
 */
async function supervise(
  options: Omit<SupervisorOptions, "onDebuggee">,
): Promise<{ client: Client; debuggee: Promise<Socket> }> {
  let connected: (socket: Socket) => void = () => {};
  const debuggee = new Promise<Socket>((resolve) => (connected = resolve));
  const client = new Client(new Supervisor({ ...options, onDebuggee: (socket) => connected(socket) }));
  await client.request("initialize", { adapterID: "starling" });
  await client.request("launch", {});
  await client.event("initialized");
  await client.request("configurationDone");
  return { client, debuggee };
}

/** Debugs the connected `COUNTER` script: stops at line 3 twice, and checks `i` at each stop. */
async function debugCounter(socket: Socket, file: string): Promise<void> {
  const debuggee = new Client(new SocketAdapter(socket));
  await debuggee.request("initialize", { adapterID: "starling", linesStartAt1: true, columnsStartAt1: true });
  await debuggee.request("attach", {});
  await debuggee.event("initialized");
  await debuggee.request("setBreakpoints", { source: { path: file }, breakpoints: [{ line: 3 }] });
  await debuggee.request("configurationDone");
  for (const expected of ["0", "1"]) {
    assert.equal((await debuggee.event("stopped")).reason, "breakpoint");
    assert.equal((await debuggee.request("evaluate", { expression: "i", context: "repl" })).result, expected);
    await debuggee.request("continue", { threadId: 1 });
  }
  await debuggee.event("terminated");
  assert.match(debuggee.takeOutput(), /total 1/);
}

test("a host command's debuggee connects, and the host's exit ends the session", { skip: !STARLINGMONKEY }, async () => {
  const { dir, file } = script(COUNTER);
  const launch = (port: number | undefined): HostLaunch => ({
    command: STARLINGMONKEY!,
    args: ["--debug=${debugTransport}", "${program}"],
    cwd: dir,
    program: file,
    runtimeArgs: [],
    transport: `connect:127.0.0.1:${port}`,
    port,
  });
  const { client, debuggee } = await supervise({
    listen: { address: "127.0.0.1", port: 0 },
    prepare: (port) => ({ ...hostCommand(launch(port)), cwd: dir }),
  });
  await debugCounter(await debuggee, file);
  assert.deepEqual(await client.event("exited"), { exitCode: 0 });
  await client.event("terminated");
  assert.match(client.takeOutput("console"), /Waiting for debuggees on 127\.0\.0\.1:\d+/);
});

test("without debugging, the process's output appears in the session", { skip: !STARLINGMONKEY }, async () => {
  const { dir, file } = script(["console.log('plain run');"]);
  const { client } = await supervise({
    prepare: (port) => {
      assert.equal(port, undefined);
      return { command: STARLINGMONKEY!, args: [file], env: {}, cwd: dir };
    },
  });
  assert.deepEqual(await client.event("exited"), { exitCode: 0 });
  await client.event("terminated");
  assert.equal(client.takeOutput("stdout"), "plain run\n");
});

test("disconnect ends a process that keeps running", { skip: !STARLINGMONKEY }, async () => {
  const { dir, file } = script(["setInterval(() => {}, 1000);"]);
  const { client } = await supervise({
    prepare: () => ({ command: STARLINGMONKEY!, args: [file], env: {}, cwd: dir }),
  });
  await client.request("disconnect", { terminateDebuggee: true });
  await client.event("terminated");
  assert.match(client.takeOutput("console"), /Stopped /);
});

test("a command that can't start fails the launch", async () => {
  const client = new Client(
    new Supervisor({
      prepare: () => ({ command: "starling-debug-no-such-command", args: [], env: {}, cwd: tmpdir() }),
      onDebuggee: () => {},
    }),
  );
  await client.request("initialize", {});
  const response = await client.send("launch", {});
  assert.equal(response.success, false);
  assert.match(response.message ?? "", /Starting 'starling-debug-no-such-command' failed/);
  await client.event("terminated");
});

test("a listener port in use fails the launch", async () => {
  const first = new Client(new Supervisor({ listen: { address: "127.0.0.1", port: 0 }, prepare: () => undefined, onDebuggee: () => {} }));
  await first.request("initialize", {});
  await first.request("attach", {});
  const port = Number(/:(\d+)\n/.exec(first.takeOutput("console"))![1]);
  const second = new Client(new Supervisor({ listen: { address: "127.0.0.1", port }, prepare: () => undefined, onDebuggee: () => {} }));
  await second.request("initialize", {});
  const response = await second.send("attach", {});
  assert.equal(response.success, false);
  assert.match(response.message ?? "", /EADDRINUSE/);
  await first.request("disconnect", {});
});

function hasWasmtime(): boolean {
  try {
    execFileSync("wasmtime", ["--version"]);
    return true;
  } catch {
    return false;
  }
}

test("wasmtime runs starling.wasm with a debugged script", { skip: !STARLING_WASM || !hasWasmtime() }, async () => {
  const { dir, file } = script(COUNTER);
  const { client, debuggee } = await supervise({
    listen: { address: "127.0.0.1", port: 0 },
    prepare: (port) => ({
      ...hostCommand({
        ...HOST_TEMPLATES.wasmtime,
        cwd: dir,
        component: STARLING_WASM,
        program: "/main.js",
        runtimeArgs: [],
        transport: `connect:127.0.0.1:${port}`,
        port,
      }),
      cwd: dir,
    }),
  });
  await debugCounter(await debuggee, file);
  assert.deepEqual(await client.event("exited"), { exitCode: 0 });
  await client.event("terminated");
});

/** Returns a loopback port that was free when this returned. */
function freePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = createServer();
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const { port } = server.address() as { port: number };
      server.close(() => resolve(port));
    });
  });
}

/** Returns the body of the response to a GET of `url`, retrying while the connection is refused. */
async function fetchWhenServing(url: string): Promise<string> {
  for (let attempt = 0; ; attempt++) {
    try {
      return await (await fetch(url)).text();
    } catch (error) {
      if (attempt === 200) {
        throw error;
      }
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
  }
}

test("the Wasm server configuration serves the current file in the runtime component", { skip: !STARLING_WASM || !hasWasmtime() }, async () => {
  const { dir, file } = script([
    "addEventListener('fetch', (event) => {",
    "  const pathname = new URL(event.request.url).pathname;",
    "  event.respondWith(new Response(`hello from ${pathname}`));",
    "});",
  ]);
  const address = `127.0.0.1:${await freePort()}`;
  const config = { ...WASM_SERVER, program: file, httpAddress: address };
  const saved = process.env.STARLING_RUNTIME;
  process.env.STARLING_RUNTIME = STARLING_WASM;
  try {
    const { client, debuggee } = await supervise(supervisorOptions(config, dir, () => {}));
    // The host serves until the session ends, so a failed assertion must still end the session.
    try {
      assert.match(client.takeOutput("console"), new RegExp(`Send one to http://${address}/`));
      const reply = fetchWhenServing(`http://${address}/greet`);
      const session = new Client(new SocketAdapter(await debuggee));
      await session.request("initialize", { adapterID: "starling", linesStartAt1: true, columnsStartAt1: true });
      await session.request("attach", debuggeeConfiguration(config, dir, "debuggee", "1"));
      await session.event("initialized");
      await session.request("setBreakpoints", { source: { path: file }, breakpoints: [{ line: 3 }] });
      await session.request("configurationDone");
      assert.equal((await session.event("stopped")).reason, "breakpoint");
      assert.equal((await session.request("evaluate", { expression: "pathname", context: "repl" })).result, '"/greet"');
      await session.request("continue", { threadId: 1 });
      assert.equal(await reply, "hello from /greet");
    } finally {
      await client.request("disconnect", { terminateDebuggee: true });
      await client.event("terminated");
    }
  } finally {
    if (saved === undefined) {
      delete process.env.STARLING_RUNTIME;
    } else {
      process.env.STARLING_RUNTIME = saved;
    }
  }
});

/** Whether a process with `pid` exists. */
function alive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

/** Starts a supervisor that runs `sh -c script`, and returns its client after the launch. */
async function shell(script: string): Promise<Client> {
  const client = new Client(
    new Supervisor({ prepare: () => ({ command: "sh", args: ["-c", script], env: {}, cwd: tmpdir() }), onDebuggee: () => {} }),
  );
  await client.request("initialize", {});
  await client.request("launch", {});
  return client;
}

/** Returns the first line that `client`'s process writes to stdout, as a number. */
async function firstNumber(client: Client): Promise<number> {
  for (;;) {
    const output = client.takeOutput("stdout");
    if (output !== "") {
      return Number(output.trim());
    }
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

const POSIX = process.platform !== "win32";

test("disconnect stops the processes that the host started, and is answered once the host exited", { skip: !POSIX }, async () => {
  const client = await shell("sleep 48 & echo $!; wait");
  const grandchild = await firstNumber(client);
  const order: string[] = [];
  const terminated = client.event("terminated").then(() => order.push("terminated"));
  await client.request("disconnect", { terminateDebuggee: true });
  order.push("disconnect");
  await terminated;
  assert.deepEqual(order, ["terminated", "disconnect"]);
  assert.equal(alive(grandchild), false);
  const console = client.takeOutput("console");
  assert.match(console, /Stopped sh/);
  assert.doesNotMatch(console, /exited with/);
});

test("a host that ignores SIGTERM is killed with its processes", { skip: !POSIX }, async () => {
  const client = await shell("trap '' TERM; sleep 47 & echo $!; wait");
  const grandchild = await firstNumber(client);
  const started = Date.now();
  await client.request("terminate", {});
  assert.ok(Date.now() - started >= 2900);
  await new Promise((resolve) => setTimeout(resolve, 100));
  assert.equal(alive(grandchild), false);
});

test("a process that owns supervisors stops their hosts when it exits", { skip: !POSIX }, async () => {
  const supervisor = path.join(import.meta.dirname, "../src/supervisor.ts");
  const script = [
    `import { Supervisor } from ${JSON.stringify(supervisor)};`,
    `const s = new Supervisor({ prepare: () => ({ command: "sh", args: ["-c", "sleep 49 & echo $!; wait"], env: {}, cwd: "/" }), onDebuggee: () => {} });`,
    `s.onDidSendMessage((m) => { if (m.event === "output" && m.body.category === "stdout") { process.stdout.write(m.body.output); process.exit(0); } });`,
    `s.handleMessage({ seq: 1, type: "request", command: "launch", arguments: {} });`,
  ].join("\n");
  const output = execFileSync(process.execPath, ["--disable-warning=MODULE_TYPELESS_PACKAGE_JSON", "--input-type=module", "-e", script], {
    timeout: 10000,
  });
  const grandchild = Number(output.toString().trim());
  await new Promise((resolve) => setTimeout(resolve, 200));
  assert.equal(alive(grandchild), false);
});

test("stopAll stops every running host", { skip: !POSIX }, async () => {
  const clients = [await shell("echo $$; sleep 46"), await shell("echo $$; sleep 46")];
  const pids = await Promise.all(clients.map(firstNumber));
  await stopAll();
  assert.deepEqual(pids.map(alive), [false, false]);
  for (const client of clients) {
    await client.event("terminated");
  }
});

test("the echoed command line is quoted for a shell", { skip: !POSIX }, async () => {
  const client = await shell("exit 0");
  await client.event("terminated");
  assert.match(client.takeOutput("console"), /^sh -c 'exit 0'$/m);
});

test("the end of the session closes the debuggees' connections", async () => {
  let accepted: Socket | undefined;
  const client = new Client(
    new Supervisor({ listen: { address: "127.0.0.1", port: 0 }, prepare: () => undefined, onDebuggee: (socket) => (accepted = socket) }),
  );
  await client.request("initialize", {});
  await client.request("attach", {});
  const port = Number(/:(\d+)\n/.exec(client.takeOutput("console"))![1]);
  const peer = connect(port, "127.0.0.1");
  const closed = new Promise((resolve) => peer.once("close", resolve));
  peer.resume();
  await new Promise((resolve) => peer.once("connect", resolve));
  while (accepted === undefined) {
    await new Promise((resolve) => setTimeout(resolve, 10));
  }
  await client.request("disconnect", {});
  await closed;
  assert.equal(accepted.destroyed, true);
});

test("the waiting notice appears once in a session without debuggees, and not in a session with one", async () => {
  const start = async (connectPeer: boolean): Promise<string> => {
    const client = new Client(
      new Supervisor({
        listen: { address: "127.0.0.1", port: 0 },
        prepare: () => undefined,
        onDebuggee: (socket) => socket.destroy(),
        waitingNotice: { afterMs: 200, text: (port) => `nothing on ${port}` },
      }),
    );
    await client.request("initialize", {});
    await client.request("attach", {});
    const port = Number(/:(\d+)\n/.exec(client.takeOutput("console"))![1]);
    if (connectPeer) {
      connect(port, "127.0.0.1").on("error", () => {});
    }
    await new Promise((resolve) => setTimeout(resolve, 400));
    await client.request("disconnect", {});
    return client.takeOutput("console").replace(String(port), "<port>");
  };
  assert.equal(await start(false), "nothing on <port>\n");
  assert.equal(await start(true), "");
});
