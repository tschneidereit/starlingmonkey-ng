// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, realpathSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import {
  componentPath,
  debuggeeRoots,
  findOnPath,
  guestProgram,
  hostLaunch,
  httpAddress,
  problem,
  runtimePath,
  sessionKind,
  workingDirectory,
  type StarlingConfiguration,
} from "../src/configuration.ts";

/** Creates a workspace folder with `files`, and returns its path. */
function workspace(files: string[] = []): string {
  const folder = realpathSync(mkdtempSync(path.join(tmpdir(), "starling-debug-config-")));
  for (const file of files) {
    mkdirSync(path.dirname(path.join(folder, file)), { recursive: true });
    writeFileSync(path.join(folder, file), "");
  }
  return folder;
}

function launch(attributes: Partial<StarlingConfiguration>): StarlingConfiguration {
  return { type: "starling", request: "launch", name: "test", ...attributes };
}

/**
 * Runs `body` with `PATH` set to `directories`, and `STARLINGMONKEY` set to `starlingmonkey`, or
 * removed if it is `undefined`.
 */
function withPath<T>(directories: string[], body: () => T, starlingmonkey?: string): T {
  const saved = { PATH: process.env.PATH, STARLINGMONKEY: process.env.STARLINGMONKEY };
  const set = (name: keyof typeof saved, value: string | undefined): void => {
    if (value === undefined) {
      delete process.env[name];
    } else {
      process.env[name] = value;
    }
  };
  set("PATH", directories.join(path.delimiter));
  set("STARLINGMONKEY", starlingmonkey);
  try {
    return body();
  } finally {
    set("PATH", saved.PATH);
    set("STARLINGMONKEY", saved.STARLINGMONKEY);
  }
}

/** Runs `body` with `STARLING_RUNTIME` set to `component`, or removed if it is `undefined`. */
function withRuntimeComponent<T>(component: string | undefined, body: () => T): T {
  const saved = process.env.STARLING_RUNTIME;
  const set = (value: string | undefined): void => {
    if (value === undefined) {
      delete process.env.STARLING_RUNTIME;
    } else {
      process.env.STARLING_RUNTIME = value;
    }
  };
  set(component);
  try {
    return body();
  } finally {
    set(saved);
  }
}

test("session kinds follow the request and the attributes", () => {
  assert.equal(sessionKind(launch({ program: "a.js" })), "native");
  assert.equal(sessionKind(launch({ program: "a.js", noDebug: true })), "supervisor");
  assert.equal(sessionKind(launch({ wasmHost: "wasmtime", component: "a.wasm" })), "supervisor");
  assert.equal(sessionKind(launch({ wasmHost: "wasmtime", program: "a.js" })), "supervisor");
  assert.equal(sessionKind(launch({ hostCommand: "h", hostArgs: [] })), "supervisor");
  assert.equal(sessionKind({ type: "starling", request: "attach", name: "a", port: 9229 }), "connect");
  assert.equal(sessionKind({ type: "starling", request: "attach", name: "a", listen: 9230 }), "supervisor");
  assert.equal(sessionKind({ type: "starling", request: "attach", name: "a", __starlingConnection: "1" }), "debuggee");
});

test("the runtime is runtimeExecutable, else STARLINGMONKEY, else starlingmonkey from PATH", () => {
  const folder = workspace(["target/debug/starlingmonkey"]);
  const bin = workspace(["starlingmonkey", "sm"]);
  assert.equal(withPath([bin], () => runtimePath(launch({}), folder)), path.join(bin, "starlingmonkey"));
  assert.equal(withPath([], () => runtimePath(launch({}), folder)), "starlingmonkey");
  assert.equal(withPath([bin], () => runtimePath(launch({}), folder), ""), path.join(bin, "starlingmonkey"));
  assert.equal(withPath([bin], () => runtimePath(launch({}), folder), "/opt/sm"), "/opt/sm");
  assert.equal(withPath([bin], () => runtimePath(launch({}), folder), "sm"), path.join(bin, "sm"));
  assert.equal(withPath([bin], () => runtimePath(launch({ cwd: "sub" }), folder), "bin/sm"), path.join(folder, "sub/bin/sm"));
  assert.equal(
    withPath([bin], () => runtimePath(launch({ runtimeExecutable: "bin/sm", cwd: "sub" }), folder), "/opt/sm"),
    path.join(folder, "sub/bin/sm"),
  );
  assert.equal(withPath([bin], () => runtimePath(launch({ runtimeExecutable: "sm" }), folder), "/opt/sm"), path.join(bin, "sm"));
});

test("a runtime that can't be found is reported before the launch", () => {
  const empty = workspace();
  withPath([], () => {
    assert.match(problem(launch({ program: "a.js" }), empty)!, /^There is no `starlingmonkey` on `PATH`/);
    assert.match(problem(launch({ program: "a.js" }), workspace(["target/debug/starlingmonkey"]))!, /^There is no `starlingmonkey` on `PATH`/);
    assert.match(problem(launch({ program: "a.js", noDebug: true }), empty)!, /There is no `starlingmonkey`/);
    assert.equal(
      problem(launch({ program: "a.js", runtimeExecutable: "/nonexistent/starlingmonkey" }), empty),
      "The runtime '/nonexistent/starlingmonkey' set in `runtimeExecutable` doesn't exist.",
    );
    assert.equal(
      problem(launch({ program: "a.js", runtimeExecutable: "sm" }), empty),
      "The runtime 'sm' set in `runtimeExecutable` isn't on `PATH`.",
    );
  });
  withPath([], () => {
    assert.equal(
      problem(launch({ program: "a.js" }), empty),
      "The runtime '/nonexistent/starlingmonkey' set in the environment variable `STARLINGMONKEY` doesn't exist.",
    );
  }, "/nonexistent/starlingmonkey");
  const bin = workspace(["starlingmonkey"]);
  assert.equal(withPath([], () => problem(launch({ program: "a.js" }), empty), path.join(bin, "starlingmonkey")), undefined);
  assert.equal(withPath([bin], () => problem(launch({ program: "a.js" }), empty)), undefined);
});

test("findOnPath skips directories without the file", () => {
  const first = workspace();
  const second = workspace(["tool"]);
  assert.equal(findOnPath("tool", { PATH: [first, "", second].join(path.delimiter) }), path.join(second, "tool"));
  assert.equal(findOnPath("tool", { PATH: first }), undefined);
  assert.equal(findOnPath("tool", {}), undefined);
});

test("a relative cwd is resolved against the workspace folder, and must exist", () => {
  const folder = workspace(["sub/app.wasm"]);
  assert.equal(workingDirectory(launch({ cwd: "sub" }), folder), path.join(folder, "sub"));
  assert.equal(workingDirectory(launch({}), folder), folder);
  assert.equal(problem(launch({ wasmHost: "wasmtime", component: "app.wasm", cwd: "sub" }), folder), undefined);
  assert.equal(
    problem(launch({ wasmHost: "wasmtime", component: "app.wasm", cwd: "missing" }), folder),
    `The working directory '${path.join(folder, "missing")}' doesn't exist.`,
  );
  assert.equal(
    problem(launch({ wasmHost: "wasmtime", component: "app.wasm" }), folder),
    `The component '${path.join(folder, "app.wasm")}' set in \`component\` doesn't exist.`,
  );
});

test("the component is component, else STARLING_RUNTIME if program is set", () => {
  const folder = workspace(["sub/starling.wasm", "main.js"]);
  const runtime = path.join(folder, "sub/starling.wasm");
  const script = launch({ wasmHost: "wasmtime", program: path.join(folder, "main.js") });
  withRuntimeComponent(runtime, () => {
    assert.equal(componentPath(script, folder), runtime);
    assert.equal(componentPath({ ...script, component: "app.wasm" }, folder), path.join(folder, "app.wasm"));
    assert.equal(componentPath(launch({ wasmHost: "wasmtime" }), folder), undefined);
    assert.equal(problem(script, folder), undefined);
    assert.equal(hostLaunch(script, folder, 4000).component, runtime);
    assert.match(problem(launch({ wasmHost: "wasmtime" }), folder)!, /^`wasmHost` 'wasmtime' needs `component`, or `program`/);
  });
  withRuntimeComponent("starling.wasm", () => {
    assert.equal(componentPath({ ...script, cwd: "sub" }, folder), runtime);
  });
  withRuntimeComponent(path.join(folder, "missing.wasm"), () => {
    assert.equal(
      problem(script, folder),
      `The component '${path.join(folder, "missing.wasm")}' set in the environment variable \`STARLING_RUNTIME\` doesn't exist.`,
    );
  });
  for (const unset of [undefined, ""]) {
    withRuntimeComponent(unset, () => {
      assert.equal(componentPath(script, folder), undefined);
      assert.match(problem(script, folder)!, /^There is no runtime component to run `program` in\. Build `starling\.wasm` with `just build-runtime`/);
    });
  }
});

test("a program on the client outside the mounted working directory is reported", () => {
  const folder = workspace(["app/starling.wasm", "app/main.js", "other/main.js"]);
  const cwd = path.join(folder, "app");
  const outside = path.join(folder, "other/main.js");
  const serve = { wasmHost: "wasmtime-serve" as const, component: "starling.wasm" };
  assert.equal(problem(launch({ ...serve, program: path.join(cwd, "main.js") }), cwd), undefined);
  assert.equal(problem(launch({ ...serve, program: "/main.js" }), cwd), undefined);
  assert.equal(problem(launch({ ...serve, program: outside, cwd: folder, component: "app/starling.wasm" }), cwd), undefined);
  assert.equal(problem(launch({ ...serve, program: outside, hostArgs: ["serve", "${component}"] }), cwd), undefined);
  assert.equal(
    problem(launch({ ...serve, program: outside }), cwd),
    `The program '${outside}' is outside the working directory '${cwd}', which is the only directory that the guest can read. Set \`cwd\` to a directory that contains the program.`,
  );
});

test("host launches are checked for attributes that would be ignored or missing", () => {
  const folder = workspace(["app.wasm"]);
  const cases: Array<[Partial<StarlingConfiguration>, string | undefined]> = [
    [{ wasmHost: "wasmtime-serve", component: "app.wasm" }, undefined],
    [{ wasmHost: "wasmtime-serve", component: "app.wasm", httpAddress: "127.0.0.1:9000" }, undefined],
    [{ hostCommand: "h", hostArgs: ["--listen", "${httpAddress}"], httpAddress: "127.0.0.1:3000" }, undefined],
    [{ wasmHost: "wasmtime-serve", hostArgs: ["serve", "x.wasm"] }, undefined],
    [{ wasmHost: "toString" as never, component: "app.wasm" }, "Unknown `wasmHost` 'toString'."],
    [{ wasmHost: "jco" as never, component: "app.wasm" }, "Unknown `wasmHost` 'jco'."],
    [{ hostCommand: "jco" }, "`hostCommand` needs `hostArgs`."],
    [{ wasmHost: "wasmtime-serve" }, "`wasmHost` 'wasmtime-serve' needs `component`, or `program`"],
    [{ wasmHost: "wasmtime", component: "app.wasm", httpAddress: "127.0.0.1:9000" }, "`httpAddress` needs `wasmHost` 'wasmtime-serve'."],
    [{ component: "app.wasm", program: "/main.js" }, "`component` and `httpAddress` need `wasmHost`, or `hostCommand` with `hostArgs`."],
    [{ httpAddress: "127.0.0.1:9000", program: "/main.js" }, "`component` and `httpAddress` need `wasmHost`, or `hostCommand` with `hostArgs`."],
    [{}, "A launch configuration needs `program`, or `wasmHost` with `component`."],
    [{ request: "lauch", program: "a.js" }, "Unknown request 'lauch'."],
  ];
  for (const [attributes, expected] of cases) {
    const reason = problem(launch(attributes), folder);
    if (expected === undefined) {
      assert.equal(reason, undefined, JSON.stringify(attributes));
    } else {
      assert.ok(reason?.startsWith(expected), `${JSON.stringify(attributes)}: ${reason}`);
    }
  }
});

test("attach configurations need either port or listen", () => {
  const attach = (attributes: Partial<StarlingConfiguration>) =>
    problem({ type: "starling", request: "attach", name: "a", ...attributes }, undefined);
  assert.equal(attach({ port: 9229 }), undefined);
  assert.equal(attach({ listen: 9230 }), undefined);
  assert.match(attach({})!, /either `port` or `listen`/);
  assert.match(attach({ port: 1, listen: 2 })!, /either `port` or `listen`/);
});

test("under the built-in wasmtime arguments, a program in cwd becomes a guest path", () => {
  const folder = "/w/app";
  const serve = { wasmHost: "wasmtime-serve" as const, component: "starling.wasm" };
  assert.equal(guestProgram(launch({ ...serve, program: "/w/app/src/main.js" }), folder), "/src/main.js");
  assert.equal(guestProgram(launch({ ...serve, program: "/main.js" }), folder), "/main.js");
  assert.equal(guestProgram(launch({ ...serve, program: "/w/other/main.js" }), folder), "/w/other/main.js");
  assert.equal(guestProgram(launch({ ...serve, program: "/w/app/sub/main.js", cwd: "sub" }), folder), "/main.js");
  assert.equal(guestProgram(launch({ ...serve, program: "/w/app/main.js", hostArgs: [] }), folder), "/w/app/main.js");
  assert.equal(guestProgram(launch({ program: "/w/app/main.js" }), folder), "/w/app/main.js");
});

test("debuggees of a program under the built-in wasmtime arguments map the working directory to the guest's root", () => {
  const folder = "/w/app";
  const script = { component: "starling.wasm", program: "/main.js" };
  assert.deepEqual(debuggeeRoots(launch({ wasmHost: "wasmtime", ...script }), folder), {
    localRoot: "/w/app",
    remoteRoot: "/",
  });
  assert.deepEqual(debuggeeRoots(launch({ wasmHost: "wasmtime-serve", ...script, cwd: "sub" }), folder), {
    localRoot: "/w/app/sub",
    remoteRoot: "/",
  });
  assert.deepEqual(debuggeeRoots(launch({ wasmHost: "wasmtime-serve", ...script, remoteRoot: "/app" }), folder), {
    localRoot: undefined,
    remoteRoot: "/app",
  });
  for (const config of [
    launch({ wasmHost: "wasmtime-serve", component: "a.wasm" }),
    launch({ wasmHost: "wasmtime", ...script, hostArgs: ["run", "${component}"] }),
    launch({ hostCommand: "h", hostArgs: [], program: "/main.js" }),
    { type: "starling", request: "attach", name: "a", listen: 9230 },
  ]) {
    assert.deepEqual(debuggeeRoots(config, folder), { localRoot: undefined, remoteRoot: undefined });
  }
});

test("the HTTP address is the attribute or the template's default, if the arguments use it", () => {
  assert.equal(httpAddress(launch({ wasmHost: "wasmtime-serve" })), "127.0.0.1:8080");
  assert.equal(httpAddress(launch({ wasmHost: "wasmtime-serve", httpAddress: "127.0.0.1:42001" })), "127.0.0.1:42001");
  assert.equal(httpAddress(launch({ wasmHost: "wasmtime" })), undefined);
  assert.equal(httpAddress(launch({ wasmHost: "wasmtime-serve", hostArgs: ["serve"] })), undefined);
  assert.equal(
    httpAddress(launch({ hostCommand: "h", hostArgs: ["--addr=${httpAddress}"], httpAddress: "0.0.0.0:1" })),
    "0.0.0.0:1",
  );
});

test("hostLaunch combines the template with the configuration", () => {
  const launched = hostLaunch(
    launch({
      wasmHost: "wasmtime-serve",
      component: "app.wasm",
      program: "/w/main.js",
      runtimeArgs: ["--legacy-script"],
      httpAddress: "127.0.0.1:42002",
    }),
    "/w",
    4000,
  );
  assert.equal(launched.command, "wasmtime");
  assert.equal(launched.cwd, "/w");
  assert.equal(launched.component, "/w/app.wasm");
  assert.equal(launched.program, "/main.js");
  assert.equal(launched.httpAddress, "127.0.0.1:42002");
  assert.equal(launched.transport, "connect:127.0.0.1:4000");
  assert.deepEqual(launched.runtimeArgs, ["--legacy-script"]);
  const custom = hostLaunch(launch({ hostCommand: "h", hostArgs: ["x"], hostEnvFlag: "-e" }), "/w", undefined);
  assert.deepEqual([custom.command, custom.args, custom.envFlag, custom.httpAddress, custom.transport], ["h", ["x"], "-e", undefined, undefined]);
});
