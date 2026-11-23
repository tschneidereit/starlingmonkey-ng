// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import type { StarlingConfiguration } from "../src/configuration.ts";
import {
  CURRENT_FILE_CONFIGURATIONS,
  DYNAMIC_CONFIGURATIONS,
  NATIVE,
  PendingDebuggees,
  WASM_CLI,
  WASM_SERVER,
  currentFileConfiguration,
  debuggeeConfiguration,
  supervisorOptions,
} from "../src/launch.ts";
import type { SocketAdapter } from "../src/adapters.ts";

function folder(files: Record<string, string> = {}): string {
  const dir = realpathSync(mkdtempSync(path.join(tmpdir(), "starling-debug-launch-")));
  for (const [name, text] of Object.entries(files)) {
    writeFileSync(path.join(dir, name), text);
  }
  return dir;
}

function launch(attributes: Partial<StarlingConfiguration>): StarlingConfiguration {
  return { type: "starling", request: "launch", name: "test", ...attributes };
}

test("pending debuggees are taken once, and discarded ones are closed", () => {
  const disposed: string[] = [];
  const adapter = (name: string) => ({ dispose: () => disposed.push(name) }) as unknown as SocketAdapter;
  const pending = new PendingDebuggees();
  const first = pending.add(adapter("first"));
  const second = pending.add(adapter("second"));
  const third = pending.add(adapter("third"));
  assert.notEqual(first, second);
  assert.ok(pending.take(first) !== undefined);
  assert.equal(pending.take(first), undefined);
  pending.discard(second);
  pending.discard(second);
  assert.deepEqual(disposed, ["second"]);
  pending.dispose();
  assert.deepEqual(disposed, ["second", "third"]);
  assert.equal(pending.take(third), undefined);
});

test("a debuggee's configuration has the attach attributes and the default roots", () => {
  const config = launch({ wasmHost: "wasmtime-serve", component: "s.wasm", program: "/main.js", stopOnEntry: true, sourceMaps: false, trace: true });
  assert.deepEqual(debuggeeConfiguration(config, "/w", "test (debuggee 1)", "7"), {
    type: "starling",
    request: "attach",
    name: "test (debuggee 1)",
    stopOnEntry: true,
    sourceMaps: false,
    localRoot: "/w",
    remoteRoot: "/",
    trace: true,
    __starlingConnection: "7",
  });
});

test("the supervisor listens on loopback for launches, on the attach address for attach, and not without debugging", () => {
  assert.deepEqual(supervisorOptions(launch({ hostCommand: "h", hostArgs: [] }), "/w", () => {}).listen, {
    address: "127.0.0.1",
    port: 0,
  });
  assert.deepEqual(supervisorOptions(launch({ hostCommand: "h", hostArgs: [], debugPort: 42010 }), "/w", () => {}).listen, {
    address: "127.0.0.1",
    port: 42010,
  });
  assert.equal(supervisorOptions(launch({ program: "a.js", noDebug: true }), "/w", () => {}).listen, undefined);
  const attach: StarlingConfiguration = { type: "starling", request: "attach", name: "a", listen: 42011, address: "0.0.0.0", noDebug: true };
  const options = supervisorOptions(attach, "/w", () => {});
  assert.deepEqual(options.listen, { address: "0.0.0.0", port: 42011 });
  assert.equal(options.prepare(42011), undefined);
  assert.match(options.waitingNotice!.text(42011), /`--debug=connect:127\.0\.0\.1:42011`/);
});

test("wasmtime serve runs on httpAddress, and a notice names the URL for the first request", () => {
  const dir = folder();
  const options = supervisorOptions(
    launch({ wasmHost: "wasmtime-serve", component: "app.wasm", httpAddress: "127.0.0.1:42012", env: { A: "1" } }),
    dir,
    () => {},
  );
  const command = options.prepare(4000)!;
  assert.equal(command.command, "wasmtime");
  assert.equal(command.args[command.args.indexOf("--addr") + 1], "127.0.0.1:42012");
  assert.ok(command.args.includes(`${dir}::/`));
  assert.ok(command.args.includes("STARLING_DEBUG=connect:127.0.0.1:4000"));
  assert.deepEqual(command.env, { A: "1" });
  assert.equal(command.cwd, dir);
  assert.match(options.notices!.join("\n"), /Send one to http:\/\/127\.0\.0\.1:42012\//);
  const waiting = options.waitingNotice!.text(4000);
  assert.match(waiting, /first request to http:\/\/127\.0\.0\.1:42012\//);
  assert.match(waiting, /built with `starling-componentize --debug`/);
});

test("a native run without debugging runs the runtime with the program", () => {
  const dir = folder();
  const options = supervisorOptions(
    launch({ program: "main.js", runtimeExecutable: "/sm", runtimeArgs: ["--serve", "8080"], noDebug: true }),
    dir,
    () => {},
  );
  assert.deepEqual(options.prepare(undefined), { command: "/sm", args: ["--serve", "8080", "main.js"], env: {}, cwd: dir });
  assert.deepEqual(options.notices, []);
});

test("a custom host's waiting notice names what the host has to provide", () => {
  const options = supervisorOptions(launch({ hostCommand: "h", hostArgs: ["${component}"], component: "a.wasm" }), "/w", () => {});
  assert.match(options.waitingNotice!.text(4000), /let it connect to 127\.0\.0\.1:4000/);
});

test("a Spin host gets the debug variables with -e, and its environment from env", () => {
  const dir = folder();
  const spin = launch({
    hostCommand: "spin",
    hostArgs: ["up", "--build", "--profile", "debug", "--listen", "${httpAddress}", "${debugEnvArgs}"],
    hostEnvFlag: "-e",
    httpAddress: "127.0.0.1:3000",
    env: { SPIN_VARIABLE_STARLING_DEBUG_HOST: "tcp://127.0.0.1:*" },
  });
  const options = supervisorOptions(spin, dir, () => {});
  assert.deepEqual(options.prepare(4000), {
    command: "spin",
    args: ["up", "--build", "--profile", "debug", "--listen", "127.0.0.1:3000", "-e", "STARLING_DEBUG=connect:127.0.0.1:4000"],
    env: { SPIN_VARIABLE_STARLING_DEBUG_HOST: "tcp://127.0.0.1:*" },
    cwd: dir,
  });
  assert.deepEqual(options.notices, ["Instances start, and connect to the debugger, when the host receives requests. Send one to http://127.0.0.1:3000/"]);
  const noDebug = supervisorOptions({ ...spin, noDebug: true }, dir, () => {});
  assert.deepEqual(noDebug.prepare(undefined)!.args, ["up", "--build", "--profile", "debug", "--listen", "127.0.0.1:3000"]);
});

test("a debuggee gets an adapter and its number", () => {
  const seen: number[] = [];
  const options = supervisorOptions(launch({ hostCommand: "h", hostArgs: [] }), "/w", (_adapter, index) => seen.push(index));
  const socket = { on: () => socket, destroyed: false } as never;
  options.onDebuggee(socket);
  options.onDebuggee(socket);
  assert.deepEqual(seen, [1, 2]);
});

test("the configurations offered without launch.json match package.json", () => {
  const manifest = JSON.parse(readFileSync(path.join(import.meta.dirname, "../package.json"), "utf8"));
  const debuggerContribution = manifest.contributes.debuggers[0];
  assert.deepEqual(debuggerContribution.initialConfigurations, [WASM_CLI, WASM_SERVER]);
  assert.deepEqual(
    CURRENT_FILE_CONFIGURATIONS.map(({ configuration }) => configuration),
    [WASM_CLI, WASM_SERVER, NATIVE],
  );
  assert.deepEqual(DYNAMIC_CONFIGURATIONS.slice(0, 3), [WASM_CLI, WASM_SERVER, NATIVE]);
  const snippets = new Map<string, string>(
    debuggerContribution.configurationSnippets.map((snippet: { body: { name: string }; description: string }) => [
      snippet.body.name,
      snippet.description,
    ]),
  );
  for (const { configuration, detail } of CURRENT_FILE_CONFIGURATIONS) {
    assert.equal(snippets.get(configuration.name), detail);
  }
});

test("without a workspace folder, a current-file configuration runs in the file's directory", () => {
  assert.deepEqual(currentFileConfiguration(WASM_CLI, true), WASM_CLI);
  assert.notEqual(currentFileConfiguration(WASM_CLI, true), WASM_CLI);
  assert.deepEqual(currentFileConfiguration(WASM_SERVER, false), { ...WASM_SERVER, cwd: "${fileDirname}" });
});
