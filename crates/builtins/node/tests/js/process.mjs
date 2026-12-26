// The `process` global and `node:process`.

import { execFileSync } from "node:child_process";
import { EventEmitter } from "node:events";
import { mkdtempSync, rmdirSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import processModule, { cwd, env } from "node:process";
import v8 from "node:v8";
import { deepEq, eq, once, throws, within } from "./harness.mjs";

eq(processModule, process, "the default export is the global");
eq(cwd, process.cwd, "named exports are process's properties");
eq(env, process.env, "env export");
eq(globalThis.global, globalThis, "global");

eq(typeof process.on, "function", "process is an EventEmitter");
eq(process.version.startsWith("v"), true, "version");
eq(typeof process.versions.node, "string", "versions.node");
eq(process.cwd().startsWith("/"), true, "cwd is absolute");
eq(Array.isArray(process.argv), true, "argv is an array");
eq(process.argv[1].endsWith("process.mjs"), true, "argv[1] is the entry module");
eq(typeof process.env.PATH, "string", "env holds the environment");
process.env.STARLING_TEST = "1";
eq(process.env.STARLING_TEST, "1", "env is writable");
eq(typeof process.pid, "number", "pid");
eq(process.exitCode, undefined, "exitCode");

const [seconds, nanos] = process.hrtime();
eq(Number.isInteger(seconds) && Number.isInteger(nanos), true, "hrtime");
eq(typeof process.hrtime.bigint(), "bigint", "hrtime.bigint");
eq(process.uptime() >= 0, true, "uptime");
eq(typeof process.memoryUsage().heapUsed, "number", "memoryUsage");
eq(typeof process.memoryUsage.rss(), "number", "memoryUsage.rss");
eq(process.stdout.write(""), true, "writing to stdout");
throws(() => process.chdir("/does/not/exist"), "ENOENT", "chdir to a missing directory");
throws(() => process.nextTick(42), "ERR_INVALID_ARG_TYPE", "nextTick validates the callback");

const ticks = [];
await new Promise((resolve) => {
  process.nextTick((a, b) => ticks.push(a + b), 1, 2);
  process.nextTick(resolve);
});
eq(ticks[0], 3, "nextTick passes its arguments");

let warned = null;
process.once("warning", (warning) => (warned = warning));
process.emitWarning("careful", "CustomWarning", "W001");
eq(warned, null, "emitWarning emits warning in a tick");
await new Promise((resolve) => process.nextTick(resolve));
eq(warned?.name, "CustomWarning", "emitWarning emits warning");
eq(warned?.code, "W001", "warning code");

// `process.env` converts values to strings, and `process` has the members Node.js has.
process.env.STARLING_NUMBER = 3000;
eq(process.env.STARLING_NUMBER, "3000", "env values are strings");
delete process.env.STARLING_NUMBER;
eq(process.env.STARLING_NUMBER, undefined, "env properties can be deleted");
eq(process.getBuiltinModule("node:path"), (await import("node:path")).default, "getBuiltinModule");
eq(process.getBuiltinModule("not-a-builtin"), undefined, "getBuiltinModule of a non-builtin");
eq(typeof process.dlopen, "function", "unimplemented members are stubs");
eq(process.domain, null, "domain is null without an active domain");

// `process.features` has Node.js's keys, and `stdout.write` names the chunk types Node.js does.
deepEq(Object.keys(process.features), ["inspector", "debug", "uv", "ipv6", "tls_alpn", "tls_sni", "tls_ocsp", "tls", "openssl_is_boringssl", "cached_builtins", "require_module", "quic", "typescript"], "process.features keys");
eq(process.features.require_module, true, "require loads ES modules");
eq(typeof process.ppid, "number", "process.ppid");

// The user and group IDs are the process's, as `id` reports them.
const id = (flag) => Number(execFileSync("id", [flag]).toString());
eq(process.getuid(), id("-ru"), "getuid");
eq(process.geteuid(), id("-u"), "geteuid");
eq(process.getgid(), id("-rg"), "getgid");
eq(process.getegid(), id("-g"), "getegid");
eq(throws(() => process.stdout.write(5), "ERR_INVALID_ARG_TYPE").message.startsWith('The "chunk" argument must be of type string or an instance of Buffer, TypedArray, or DataView.'), true, "stdout.write of a number");

// The global `process` is an accessor, as in Node.js.
const processProperty = Object.getOwnPropertyDescriptor(globalThis, "process");
eq(typeof processProperty.get === "function" && !processProperty.enumerable, true, "the global process accessor");

// Values that can't be converted throw instead of being treated as 0.
throws(() => process.hrtime([Symbol(), 0]), TypeError, "hrtime with a Symbol");
throws(() => process.exit(Symbol()), "ERR_INVALID_ARG_TYPE", "exit with a Symbol");
throws(() => process.exit(1.5), "ERR_OUT_OF_RANGE", "exit with a fraction");

// `argv0` is read-only and non-configurable, as in Node.js.
{
  const descriptor = Object.getOwnPropertyDescriptor(process, "argv0");
  deepEq([descriptor.writable, descriptor.enumerable, descriptor.configurable], [false, true, false], "argv0");
}

// `process` is recognizable as Node.js's by its tag and constructor.
eq(Object.prototype.toString.call(process), "[object process]", "the tag of process");
eq(process.constructor.name, "process", "the constructor of process");
eq(process instanceof process.constructor, true, "process is an instance of its constructor");
eq(process instanceof EventEmitter, true, "process inherits from EventEmitter");

// `Object.defineProperty` on `process.env` only accepts plain data properties.
{
  const attributes = { configurable: true, writable: true, enumerable: true };
  for (const descriptor of [{ value: "1" }, { ...attributes, writable: false, value: "1" }, attributes, { get() {} }]) {
    throws(
      () => Object.defineProperty(process.env, "STARLING_DEFINED", descriptor),
      "ERR_INVALID_OBJECT_DEFINE_PROPERTY",
      `defining ${Object.keys(descriptor)}`,
    );
  }
  eq("STARLING_DEFINED" in process.env, false, "a refused definition");
  Object.defineProperty(process.env, "STARLING_DEFINED", { ...attributes, value: 1 });
  eq(process.env.STARLING_DEFINED, "1", "a defined value is a string");
  eq(delete process.env.STARLING_DEFINED, true, "a defined variable can be deleted");
}

// `process.cwd()` fails in a directory that was removed.
{
  const previous = process.cwd();
  const removed = mkdtempSync(join(tmpdir(), "process-cwd-"));
  process.chdir(removed);
  rmdirSync(removed);
  const error = throws(() => process.cwd(), "ENOENT", "cwd of a removed directory");
  process.chdir(previous);
  eq(error.syscall, "uv_cwd", "the syscall of the cwd error");
  eq(process.cwd(), previous, "the restored directory");
}

// Listeners for signal events are called with the signal's name and number. `fork.mjs` tests
// signals that end the process by default without a listener.
{
  const listener = () => {};
  process.on("SIGUSR2", listener);
  const keepAlive = setInterval(() => {}, 1000);
  for (const round of ["first", "second"]) {
    const received = once(process, "SIGUSR2");
    process.kill(process.pid, "SIGUSR2");
    const [name, number] = await within(received, `the ${round} SIGUSR2`);
    eq(name, "SIGUSR2", "the signal's name");
    eq(typeof number, "number", "the signal's number");
  }
  clearInterval(keepAlive);
  process.off("SIGUSR2", listener);
  const error = throws(() => process.on("SIGKILL", listener), "EINVAL", "a SIGKILL listener");
  eq(error.syscall, "uv_signal_start", "the syscall of the SIGKILL error");
  eq(process.listenerCount("SIGKILL"), 0, "the refused SIGKILL listener");
  process.on("SIGFOO", listener);
  process.off("SIGFOO", listener);
}

// The global has the class string of Node.js's.
eq(Object.prototype.toString.call(globalThis), "[object global]", "the class string of the global");
deepEq(
  Object.getOwnPropertyDescriptor(globalThis, Symbol.toStringTag),
  { value: "global", writable: false, enumerable: false, configurable: true },
  "Symbol.toStringTag of the global",
);

// Memory figures
{
  const { heapTotal, heapUsed, rss } = process.memoryUsage();
  eq(heapUsed > 0 && heapUsed <= heapTotal, true, "memoryUsage");
  eq(typeof rss, "number", "memoryUsage().rss");
  eq(process.availableMemory() > 0, true, "availableMemory");
  eq(process.constrainedMemory() >= 0, true, "constrainedMemory");
  eq(process.resourceUsage().maxRSS >= 0, true, "resourceUsage");
  const kept = Array.from({ length: 100000 }, (_, i) => ({ i }));
  eq(process.memoryUsage().heapUsed > heapUsed, true, "the heap in use grows");
  eq(kept.length, 100000, "the objects are still in use");
  const heap = v8.getHeapStatistics();
  eq(heap.used_heap_size <= heap.total_heap_size && heap.total_heap_size <= heap.heap_size_limit, true, "getHeapStatistics");
  const spaces = v8.getHeapSpaceStatistics();
  eq(spaces.find((space) => space.space_name === "old_space").space_used_size > 0, true, "getHeapSpaceStatistics");
  eq(Boolean(v8.startupSnapshot.isBuildingSnapshot()), false, "isBuildingSnapshot");
  throws(() => v8.startupSnapshot.addSerializeCallback(() => {}), "ERR_NOT_BUILDING_SNAPSHOT", "addSerializeCallback");
}

// `process.loadEnvFile` keeps the variables that are set.
{
  const file = join(mkdtempSync(join(tmpdir(), "env-")), ".env");
  writeFileSync(file, "LOAD_ENV_NEW=1\nLOAD_ENV_SET=2\n");
  process.env.LOAD_ENV_SET = "0";
  process.loadEnvFile(file);
  deepEq([process.env.LOAD_ENV_NEW, process.env.LOAD_ENV_SET], ["1", "0"], "the variables");
  const error = throws(() => process.loadEnvFile("/missing/.env"), "ENOENT", "a missing file");
  eq(error.message, "ENOENT: no such file or directory, open '/missing/.env'", "the message for a missing file");
  throws(() => process.loadEnvFile(1), "ERR_INVALID_ARG_TYPE", "a path of the wrong type");
}

// `process.ref` and `process.unref` prefer the symbol-keyed methods.
{
  const calls = [];
  const refable = { ref: () => calls.push("ref"), unref: () => calls.push("unref") };
  process.ref(refable);
  process.unref({ ...refable, [Symbol.for("nodejs.unref")]: () => calls.push("symbol") });
  process.ref();
  process.unref({});
  deepEq(calls, ["ref", "symbol"], "ref and unref");
}

// `process.exit` calls `process.reallyExit`, which libraries replace.
{
  const { reallyExit } = process;
  const exitCodes = [];
  process.reallyExit = (code) => exitCodes.push(code);
  process.exit(3);
  process.reallyExit = reallyExit;
  process.exitCode = undefined;
  process._exiting = false;
  deepEq(exitCodes, [3], "the replaced reallyExit");
}

// `process.report.getReport()` has the header that packages read to choose native addons.
{
  const report = process.report.getReport(new Error('reason'));
  eq(report.header.nodejsVersion, process.version);
  eq(report.header.platform, process.platform);
  eq(typeof report.header.osRelease, 'string');
  eq(report.javascriptStack.message, 'Error: reason');
  throws(() => process.report.getReport(5), 'ERR_INVALID_ARG_TYPE');
  eq(process.report.getReport().javascriptHeap.usedMemory > 0, true);
  eq(Array.isArray(report.sharedObjects), true);
}

// Without `--init-location`, there is no `location`, as in Node.js.
eq("location" in globalThis, false);
eq("WorkerLocation" in globalThis, false);

// Setting and deleting `process.env.TZ` changes the time zone.
if (typeof Intl === "object") {
  const { TZ } = process.env;
  const hour = () => new Date(1.7e12).getHours();
  const zones = [];
  for (const zone of ["Asia/Tokyo", "America/New_York"]) {
    process.env.TZ = zone;
    zones.push([hour(), new Intl.DateTimeFormat("en").resolvedOptions().timeZone]);
  }
  deepEq(zones, [[7, "Asia/Tokyo"], [17, "America/New_York"]], "the time zones set");
  delete process.env.TZ;
  if (TZ !== undefined) process.env.TZ = TZ;
}

eq(
  process.config.variables.v8_enable_i18n_support,
  Number(typeof Intl === "object"),
  "process.config tells whether there is an Intl",
);

eq(process.allowedNodeEnvironmentFlags instanceof Set, true, "process.allowedNodeEnvironmentFlags");
