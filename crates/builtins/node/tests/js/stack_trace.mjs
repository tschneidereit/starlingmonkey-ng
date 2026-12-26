// The format of `stack`, and V8's stack trace API: `Error.prepareStackTrace` and `CallSite` objects.

import { deepEq, eq, throws } from "./harness.mjs";

/** The `CallSite`s `Error.captureStackTrace` gives a `prepareStackTrace` that returns them. */
function callSites() {
  const previous = Error.prepareStackTrace;
  Error.prepareStackTrace = (_, sites) => sites;
  const holder = {};
  Error.captureStackTrace(holder);
  const sites = holder.stack;
  Error.prepareStackTrace = previous;
  return sites;
}

function named() {
  return callSites();
}

const sites = named();
eq(Array.isArray(sites), true, "the hook receives an array");
const [first, second] = sites;
eq(first.getFunctionName(), "callSites", "the innermost frame comes first");
eq(second.getFunctionName(), "named", "the caller follows");
eq(first.getFileName().endsWith("stack_trace.mjs"), true, "getFileName");
eq(typeof first.getLineNumber(), "number", "getLineNumber");
eq(typeof first.getColumnNumber(), "number", "getColumnNumber");
eq(first.isEval(), false, "isEval");
eq(first.isNative(), false, "isNative");
eq(String(second).startsWith("named ("), true, "toString names the function");
eq(String(second).endsWith(`:${second.getLineNumber()}:${second.getColumnNumber()})`), true, "toString ends with the location");
eq(throws(() => new first.constructor(), Error, "CallSite can't be constructed").message, "Not supported", "the constructor's error");

// Without a hook, `stack` is the engine's string.
const plain = {};
Error.captureStackTrace(plain);
eq(typeof plain.stack, "string", "the default stack is a string");

// The hook's result is the stack of errors too, and is computed once.
let calls = 0;
Error.prepareStackTrace = (error, frames) => {
  calls++;
  // A `stack` read while the hook runs gets the engine's string.
  const inner = typeof new Error("inner").stack;
  return `${error.message}:${frames.length > 0}:${inner}`;
};
const error = new Error("outer");
eq(error.stack, "outer:true:string", "an error's stack");
eq(error.stack, "outer:true:string", "read again");
eq(calls, 1, "the hook ran once");
Error.prepareStackTrace = undefined;
eq(typeof new Error("x").stack, "string", "removing the hook restores the string");

// `captureStackTrace` skips the frames above and including `constructorOpt`.
function skipped() {
  const holder = {};
  Error.prepareStackTrace = (_, frames) => frames.map((frame) => frame.getFunctionName());
  Error.captureStackTrace(holder, skipped);
  const names = holder.stack;
  Error.prepareStackTrace = undefined;
  return names;
}
function caller() {
  return skipped();
}
deepEq(caller().slice(0, 1), ["caller"], "constructorOpt");

// A function name with an `@` stays whole, and the file name doesn't take part of it.
{
  const holder = {};
  holder["a@b"] = function () { return new Error("at sign"); };
  const prepare = Error.prepareStackTrace;
  Error.prepareStackTrace = (_, frames) => frames[0];
  const frame = holder["a@b"]().stack;
  Error.prepareStackTrace = prepare;
  eq(frame.getFunctionName().includes("a@b"), true, "the function name keeps its @");
  eq(frame.getFileName().endsWith("stack_trace.mjs"), true, "the file name");
}

// The hook runs for error objects only, and its result is stored in the error it was called for.
{
  Error.prepareStackTrace = (error, frames) => `${error.message}:${frames.length > 0}`;
  for (const prototype of [Error.prototype, TypeError.prototype]) {
    prototype.stack;
  }
  eq(new Error("one").stack, "one:true", "after a read of Error.prototype.stack");
  eq(new TypeError("two").stack, "two:true", "after a read of TypeError.prototype.stack");
  const base = new Error("base");
  eq(Object.create(base).stack, "base:true", "an object that inherits from an error");
  eq(Object.freeze(new Error("frozen")).stack, "frozen:true", "a frozen error");
  Error.prepareStackTrace = undefined;
  eq(base.stack, "base:true", "the inherited read stored the result in the error");
  eq(String(new Error("three").stack).includes(":true"), false, "a later error without a hook");
}

// `stack` starts with the name and the message the error has when it is first read.
{
  const header = (error) => error.stack.split('\n    at ')[0];
  class Named extends Error {
    constructor(message) {
      super(message);
      Error.captureStackTrace(this, Named);
      this.name = 'Named';
    }
  }
  const changed = new Error('before');
  changed.message = 'after';
  eq(header(changed), 'Error: after');
  changed.message = 'later';
  eq(header(changed), 'Error: after');
  eq(header(new Named('x')), 'Named: x');
  eq(header(new Error('two\nlines')), 'Error: two\nlines');
  eq(header(new Error()), 'Error');
  eq(header(Object.freeze(new TypeError('frozen'))), 'TypeError: frozen');
  eq(header(Object.create(new Error('inherited'))), 'Error: inherited');
  eq(header(new DOMException('aborted', 'AbortError')), 'AbortError: aborted');
  const captured = { name: 'Captured', message: 'plain' };
  Error.captureStackTrace(captured);
  captured.message = 'object';
  eq(header(captured), 'Captured: object');
  deepEq(Object.keys(captured), ['name', 'message']);

  function thrower() {
    throw new RangeError('frames');
  }
  let frames;
  try {
    thrower();
  } catch (error) {
    frames = error.stack.split('\n').slice(1);
  }
  eq(/^    at thrower \(.*stack_trace\.mjs:\d+:\d+\)$/.test(frames[0]), true);
  eq(/^    at .*stack_trace\.mjs:\d+:\d+$/.test(frames[1]), true);
  eq(/^    at eval \(eval at <anonymous> \(/.test(eval("new Error('eval')").stack.split('\n')[1]), true);

  // An error whose first line has an `@` and that has no frames.
  const limit = Error.stackTraceLimit;
  Error.stackTraceLimit = 0;
  eq(new Error('user@host').stack, 'Error: user@host');
  Error.stackTraceLimit = limit;

  // Assigning `stack` defines a non-enumerable property.
  const assigned = new Error('x');
  assigned.stack = 'mine';
  deepEq([assigned.stack, Object.keys(assigned)], ['mine', []]);
}
