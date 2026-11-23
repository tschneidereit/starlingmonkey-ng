// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import assert from "node:assert/strict";
import { test } from "node:test";
import { HOST_TEMPLATES, hostCommand, shellQuote, type HostLaunch } from "../src/hosts.ts";

function launch(overrides: Partial<HostLaunch>): HostLaunch {
  return {
    ...HOST_TEMPLATES.wasmtime,
    cwd: "/work",
    runtimeArgs: [],
    transport: "connect:127.0.0.1:4000",
    port: 4000,
    ...overrides,
  };
}

test("a componentized component reads the transport from STARLING_DEBUG", () => {
  const command = hostCommand(launch({ ...HOST_TEMPLATES["wasmtime-serve"], component: "/work/app.wasm" }));
  assert.equal(command.command, "wasmtime");
  assert.deepEqual(command.args.slice(command.args.indexOf("--env")), [
    "--env",
    "STARLING_DEBUG=connect:127.0.0.1:4000",
    "/work/app.wasm",
  ]);
  assert.ok(command.args.includes("/work::/"));
  assert.ok(command.args.includes("127.0.0.1:8080"));
  assert.deepEqual(command.env, {});
});

test("a script in starling.wasm gets --debug in its arguments and in STARLINGMONKEY_CONFIG", () => {
  const command = hostCommand(
    launch({ component: "/work/starling.wasm", program: "/my app.js", runtimeArgs: ["--legacy-script"] }),
  );
  const programIndex = command.args.indexOf("/work/starling.wasm");
  assert.deepEqual(command.args.slice(programIndex + 1), [
    "--debug=connect:127.0.0.1:4000",
    "--legacy-script",
    "/my app.js",
  ]);
  assert.ok(
    command.args.includes("STARLINGMONKEY_CONFIG=--debug=connect:127.0.0.1:4000 --legacy-script '/my app.js'"),
    command.args.join(" "),
  );
});

test("without a debug transport, only the program options are passed", () => {
  const command = hostCommand(launch({ component: "/w/starling.wasm", program: "/a.js", transport: undefined, port: undefined }));
  assert.ok(command.args.includes("STARLINGMONKEY_CONFIG=/a.js"));
  assert.ok(!command.args.some((arg) => arg.includes("STARLING_DEBUG")));
  assert.deepEqual(command.args.slice(-2), ["/w/starling.wasm", "/a.js"]);
});

test("without an env flag, the variables go into the host's environment", () => {
  const command = hostCommand(
    launch({ command: "jco", args: ["serve", "${component}"], envFlag: undefined, component: "/w/app.wasm" }),
  );
  assert.deepEqual(command.args, ["serve", "/w/app.wasm"]);
  assert.deepEqual(command.env, { STARLING_DEBUG: "connect:127.0.0.1:4000" });
});

test("tokens are replaced inside arguments, and unset ones are reported", () => {
  const command = hostCommand(
    launch({
      args: ["--port=${debugPort}", "${debugTransport}", "${workingDirectory}", "${httpAddress}", "${unknown}", "${toString}"],
      httpAddress: "0.0.0.0:9000",
    }),
  );
  assert.deepEqual(command.args, ["--port=4000", "connect:127.0.0.1:4000", "/work", "0.0.0.0:9000", "${unknown}", "${toString}"]);
  assert.throws(() => hostCommand(launch({ args: ["${component}"] })), /uses \$\{component\}, which isn't set/);
});

test("shell quoting keeps plain words and quotes the rest", () => {
  assert.equal(shellQuote("/a/b.js"), "/a/b.js");
  assert.equal(shellQuote("it's here"), "'it'\\''s here'");
});
