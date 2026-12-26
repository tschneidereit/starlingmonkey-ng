// The shared error construction and argument validation, and `internal/errors` and
// `internal/assert/myers_diff`, which need `--expose-internals`.

import fs from "node:fs";
import net from "node:net";
import path from "node:path";
import util from "node:util";
import { AbortError } from "internal/errors";
import { myersDiff } from "internal/assert/myers_diff";
import { eq, throws } from "./harness.mjs";

// `code` is an own data property of the errors of Node's `ERR_` codes, defined without running a
// setter on the prototype chain.
Object.defineProperty(Error.prototype, "code", {
  set() {
    throw new Error("the setter ran");
  },
  configurable: true,
});
try {
  const error = throws(() => path.join(1), "ERR_INVALID_ARG_TYPE", "join(1)");
  eq(Object.hasOwn(error, "code"), true, "code is an own property");
  eq(Object.getOwnPropertyDescriptor(error, "code").enumerable, true, "code is enumerable");
} finally {
  delete Error.prototype.code;
}

// A string holding `'` is shown as `JSON.stringify` quotes it.
eq(
  throws(
    () => util.parseArgs({ options: { x: { type: "it's\n" } } }),
    "ERR_INVALID_ARG_TYPE",
    "parseArgs with an invalid type",
  ).message,
  `The "options.x.type" property must be ('string|boolean'). Received type string ("it's\\n")`,
  "message",
);

// A `Proxy` of an array is an array, as Node's `ArrayIsArray` checks it.
throws(() => path.format(new Proxy([], {})), "ERR_INVALID_ARG_TYPE", "format(proxy of array)");
const { proxy: revoked, revoke } = Proxy.revocable([], {});
revoke();
throws(() => path.format(revoked), TypeError, "format(revoked proxy)");
throws(() => util.parseArgs({ args: revoked }), TypeError, "parseArgs({ args: revoked proxy })");
eq(
  util.parseArgs({ args: new Proxy(["--x"], {}), strict: false }).values.x,
  true,
  "parseArgs with a proxy of an array",
);
const blocked = new net.BlockList();
blocked.addAddress("1.2.3.4");
const copy = new net.BlockList();
copy.fromJSON(new Proxy(blocked.toJSON(), {}));
eq(copy.check("1.2.3.4"), true, "BlockList.fromJSON(proxy of array)");

// `path.format` reads its properties as Node's does, with falsy ones skipped.
eq(path.format({ dir: 0, root: "/r/", base: "b" }), "/r/b", "format with a falsy dir");
eq(path.format({ name: "n", ext: 0 }), "n", "format with a falsy ext");
eq(path.format({ dir: "/r/", root: "/r/", base: "b" }), "/r/b", "format with dir === root");

// `path.parse` defines its result's properties.
Object.defineProperty(Object.prototype, "base", {
  set() {
    throw new Error("the setter ran");
  },
  configurable: true,
});
try {
  eq(path.parse("/a/b.c").base, "b.c", "parse");
} finally {
  delete Object.prototype.base;
}

// `util.parseArgs` builds its results without running `Array.prototype` setters.
Object.defineProperty(Array.prototype, 0, {
  set() {
    throw new Error("the setter ran");
  },
  configurable: true,
});
try {
  const parsed = util.parseArgs({
    args: ["a", "--m", "1"],
    options: { m: { type: "string", multiple: true } },
    allowPositionals: true,
    tokens: true,
  });
  eq(parsed.positionals[0], "a", "positionals");
  eq(parsed.values.m[0], "1", "multiple values");
  eq(parsed.tokens[0].kind, "positional", "tokens");
} finally {
  delete Array.prototype[0];
}

// `fs.F_OK`, `fs.R_OK`, `fs.W_OK` and `fs.X_OK` are deprecated getters without a setter.
for (const [name, value] of [["F_OK", 0], ["R_OK", 4], ["W_OK", 2], ["X_OK", 1]]) {
  const descriptor = Object.getOwnPropertyDescriptor(fs, name);
  eq(typeof descriptor.get, "function", `${name} getter`);
  eq(descriptor.set, undefined, `${name} setter`);
  eq(descriptor.enumerable, false, `${name} enumerable`);
  eq(descriptor.configurable, false, `${name} configurable`);
  eq(fs[name], value, name);
  throws(() => {
    fs[name] = 1;
  }, TypeError, `assigning ${name}`);
}

// `internal/errors`' `AbortError(message, options)`.
{
  const error = new AbortError();
  eq(error.message, "The operation was aborted", "default message");
  eq(error.code, "ABORT_ERR", "code");
  eq(error.name, "AbortError", "name");
  eq(error instanceof Error, true, "an Error");
  const cause = new Error("boom");
  const caused = new AbortError("bang", { cause });
  eq(caused.message, "bang", "message");
  eq(caused.cause, cause, "cause");
  throws(() => new AbortError("", false), "ERR_INVALID_ARG_TYPE", "options false");
  throws(() => new AbortError("", ""), "ERR_INVALID_ARG_TYPE", "options string");
  eq(new AbortError("", null).message, "", "options null");
}

// `internal/assert/myers_diff`'s `myersDiff` of two empty arrays is `undefined`.
eq(myersDiff([], []), undefined, "myersDiff of two empty arrays");
eq(myersDiff(["a"], []).length, 1, "myersDiff of one line");
