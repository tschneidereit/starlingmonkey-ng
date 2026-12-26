// Every builtin module can be imported, and the ones not implemented throw when used.

import { createRequire } from "node:module";
import { serialize, Serializer } from "node:v8";
import v8 from "v8";
import { test } from "node:test";
import { eq, throws } from "./harness.mjs";

eq(typeof serialize, "function", "stub functions are functions");
eq(v8.serialize, serialize, "the default export holds the named exports");
throws(() => serialize({}), "ERR_METHOD_NOT_IMPLEMENTED", "stub functions throw");
throws(() => new Serializer(), "ERR_METHOD_NOT_IMPLEMENTED", "stub classes throw");
class Sub extends Serializer {}
eq(Sub.prototype instanceof Serializer, true, "stub classes can be extended");
eq(typeof test, "function", "node:-only modules import");
eq(typeof createRequire, "function", "module exports");
const cluster = await import("node:cluster");
eq(cluster.SCHED_RR, 2, "primitive constants are exported as is");
let failed = false;
try {
  await import("test");
} catch {
  failed = true;
}
eq(failed, true, "node:-only modules have no bare specifier");

// A stub's export takes a global's value only in the modules whose exports are globals.
globalThis.start = 42;
const repl = await import("node:repl");
eq(typeof repl.start, "function", "a user-defined global doesn't replace a stub export");
delete globalThis.start;

// Symbol exports are symbols, registered ones from the global registry.
eq(typeof repl.REPL_MODE_SLOPPY, "symbol", "an unregistered symbol export");
const workerThreads = await import("node:worker_threads");
eq(workerThreads.SHARE_ENV, Symbol.for("nodejs.worker_threads.SHARE_ENV"), "a registered symbol export");

// Exports Node.js defines read-only keep that shape.
const zlib = await import("node:zlib");
const codes = Object.getOwnPropertyDescriptor(zlib.default, "codes");
eq(codes.writable || codes.configurable, false, "zlib.codes is read-only and non-configurable");

// `_http_common.methods` is a copy of `http.METHODS` made without `Array.prototype.slice`.
const slice = Array.prototype.slice;
Array.prototype.slice = () => "replaced";
let httpCommon;
try {
  httpCommon = await import("_http_common");
} finally {
  Array.prototype.slice = slice;
}
const { METHODS } = await import("node:http");
eq(httpCommon.methods.join(), METHODS.join(), "_http_common.methods");

// No inspector is active, so `url` returns `undefined` and `close` does nothing.
for (const name of ["node:inspector", "node:inspector/promises"]) {
  const inspector = await import(name);
  eq(inspector.url(), undefined, `url of ${name}`);
  eq(inspector.default.url, inspector.url, `the default export of ${name}`);
  eq(inspector.close(), undefined, `close of ${name}`);
  throws(() => inspector.waitForDebugger(), "ERR_INSPECTOR_NOT_ACTIVE", `waitForDebugger of ${name}`);
  throws(() => inspector.open(), "ERR_METHOD_NOT_IMPLEMENTED", `open of ${name}`);
}

// `cluster` is an emitter without workers.
{
  const { default: cluster } = await import("node:cluster");
  let calls = 0;
  cluster.on("event", () => calls++);
  cluster.emit("event");
  eq(calls, 1, "an event of cluster");
  eq(cluster.isPrimary, true, "cluster.isPrimary");
  throws(() => cluster.fork(), "ERR_METHOD_NOT_IMPLEMENTED", "cluster.fork");
}
