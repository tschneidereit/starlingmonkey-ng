// `Console`, and the global `console` as an instance of it.

import { Console } from "node:console";
import { Writable } from "node:stream";
import { deepEq, eq, throws } from "./harness.mjs";

/** A stream without listeners to report to, and the text written to it. */
function sink() {
  const lines = [];
  const stream = {
    write: (text) => lines.push(text),
    once() {},
    removeListener() {},
    listenerCount: () => 1,
  };
  return { stream, take: () => lines.splice(0).join("") };
}

const { stream, take } = sink();
const logger = new Console(stream);
const methods =
  "log,info,debug,warn,error,dir,time,timeEnd,timeLog,trace,assert,clear,count,countReset,group,groupEnd,table,dirxml,groupCollapsed";

// The class
eq(console.Console, Console, "console.Console");
eq(Object.keys(logger).join(), methods, "the own methods");
eq(Object.keys(Console.prototype).join(), methods, "the prototype's methods");
eq(Console.length, 1, "Console.length");
eq(logger.dirxml.name, "dirxml", "the name of a bound method");
eq(logger[Symbol.toStringTag], "console", "Symbol.toStringTag");
eq(logger._stdout, stream, "_stdout");
eq(logger._stderr, stream, "stderr defaults to stdout");
eq(logger instanceof Console, true, "an instance");
eq(console instanceof Console, true, "the global console is an instance");
eq({} instanceof Console, false, "an object isn't an instance");
eq(Console(stream) instanceof Console, true, "a call without new");

// Subclasses
{
  const target = sink();
  class Prefixed extends Console {
    constructor() {
      super({ stdout: target.stream });
      this.prefix = "> ";
    }
    log(...args) {
      super.log(this.prefix, ...args);
    }
    twice(text) {
      this.log(text);
      this.log(text);
    }
  }
  const prefixed = new Prefixed();
  prefixed.twice("a");
  eq(target.take(), ">  a\n>  a\n", "an overridden method");
  const { log } = prefixed;
  log("b");
  eq(target.take(), ">  b\n", "a detached overridden method");
  prefixed.count();
  eq(target.take(), ">  default: 1\n", "count uses the overridden log");
  eq(prefixed instanceof Prefixed && prefixed instanceof Console, true, "a subclass instance");
}

// The constructor's options
for (const [args, code] of [
  [[], "ERR_CONSOLE_WRITABLE_STREAM"],
  [[{}], "ERR_CONSOLE_WRITABLE_STREAM"],
  [[stream, {}], "ERR_CONSOLE_WRITABLE_STREAM"],
  [[{ stdout: stream, colorMode: "x" }], "ERR_INVALID_ARG_VALUE"],
  [[{ stdout: stream, groupIndentation: 1001 }], "ERR_OUT_OF_RANGE"],
  [[{ stdout: stream, groupIndentation: "1" }], "ERR_INVALID_ARG_TYPE"],
  [[{ stdout: stream, inspectOptions: 1 }], "ERR_INVALID_ARG_TYPE"],
  [[{ stdout: stream, colorMode: false, inspectOptions: { colors: false } }], "ERR_INCOMPATIBLE_OPTION_PAIR"],
]) {
  throws(() => new Console(...args), code, `new Console(${JSON.stringify(args)})`);
}
{
  const out = sink();
  const err = sink();
  const separate = new Console({ stdout: out.stream, stderr: err.stream, groupIndentation: 4, inspectOptions: { depth: 0 } });
  const value = { a: { b: 1 } };
  separate.group("g");
  separate.log(value);
  separate.warn(value);
  separate.dir(value);
  separate.dir(value, { depth: 1 });
  eq(out.take(), "g\n    { a: [Object] }\n    { a: [Object] }\n    { a: { b: 1 } }\n", "options on stdout");
  eq(err.take(), "    { a: [Object] }\n", "options on stderr");
  const perStream = new Console({
    stdout: out.stream,
    stderr: err.stream,
    inspectOptions: new Map([[err.stream, { depth: 0 }]]),
  });
  perStream.log(value);
  perStream.error(value);
  eq(out.take(), "{ a: { b: 1 } }\n", "no options for stdout");
  eq(err.take(), "{ a: [Object] }\n", "options for stderr");
}

// Errors from writing
{
  const failing = new Writable({
    write(chunk, encoding, callback) {
      callback(new Error("failed"));
    },
  });
  new Console(failing).log("x");
  eq(failing.listenerCount("error") <= 1, true, "at most one listener is added");
  const throwing = { ...stream, write() { throw new Error("failed"); } };
  new Console(throwing).log("x");
  throws(() => new Console({ stdout: throwing, ignoreErrors: false }).log("x"), Error, "ignoreErrors: false");
}

// Groups
logger.group("g");
logger.log("a\nb");
logger.groupCollapsed();
logger.warn("w");
logger.groupEnd();
logger.groupEnd();
logger.groupEnd();
logger.log("out");
eq(take(), "g\n  a\n  b\n    w\nout\n", "groups");

// Counters and timers
logger.count();
logger.count();
logger.count("x");
logger.countReset();
logger.count(undefined);
eq(take(), "default: 1\ndefault: 2\nx: 1\ndefault: 1\n", "count");
throws(() => logger.count(Symbol()), TypeError, "count with a symbol");
logger.time("t");
logger.timeLog("t", 1, "a");
logger.timeEnd("t");
eq(/^t: [\d.]+m?s 1 a\nt: [\d.]+m?s\n$/.test(take()), true, "timers");
{
  const warnings = [];
  const listener = (warning) => warnings.push(warning.message);
  process.on("warning", listener);
  logger.time("t");
  logger.time("t");
  logger.timeEnd("u");
  logger.countReset("v");
  await new Promise((resolve) => setImmediate(resolve));
  process.off("warning", listener);
  deepEq(
    warnings,
    ["Label 't' already exists for console.time()", "No such label 'u' for console.timeEnd()", "Count for 'v' does not exist"],
    "warnings",
  );
  eq(take(), "", "nothing is logged for an unknown label");
}

// Assertions and traces
{
  const { assert } = logger;
  assert(true, "not shown");
  assert(false, "a %s", "b");
  assert(false, { c: 1 });
  eq(take(), "Assertion failed: a b\nAssertion failed { c: 1 }\n", "assert");
  (function traced() {
    logger.trace("m %d", 5);
  })();
  const lines = take().split("\n");
  eq(lines[0], "Trace: m 5", "the message of trace");
  eq(lines[1].startsWith("    at traced ("), true, `the first frame of trace: ${lines[1]}`);
  logger.trace();
  eq(take().startsWith("Trace\n    at "), true, "trace without a message");
}

// Tables
const table = (...args) => {
  logger.table(...args);
  return take();
};
eq(
  table([{ a: 1, b: "x" }, { a: 2, c: { d: [1] } }]),
  `┌─────────┬───┬─────┬────────────────┐
│ (index) │ a │ b   │ c              │
├─────────┼───┼─────┼────────────────┤
│ 0       │ 1 │ 'x' │                │
│ 1       │ 2 │     │ { d: [Array] } │
└─────────┴───┴─────┴────────────────┘
`,
  "a table of objects",
);
eq(
  table([1, "two", { x: 1, 0: 2 }]),
  `┌─────────┬───┬───┬────────┐
│ (index) │ 0 │ x │ Values │
├─────────┼───┼───┼────────┤
│ 0       │   │   │ 1      │
│ 1       │   │   │ 'two'  │
│ 2       │ 2 │ 1 │        │
└─────────┴───┴───┴────────┘
`,
  "a table with primitives",
);
eq(
  table(new Map([["k", 1], ["l", { a: 1 }]])),
  `┌───────────────────┬─────┬──────────┐
│ (iteration index) │ Key │ Values   │
├───────────────────┼─────┼──────────┤
│ 0                 │ 'k' │ 1        │
│ 1                 │ 'l' │ { a: 1 } │
└───────────────────┴─────┴──────────┘
`,
  "a table of a Map",
);
eq(
  table(new Set(["日本"])),
  `┌───────────────────┬────────┐
│ (iteration index) │ Values │
├───────────────────┼────────┤
│ 0                 │ '日本' │
└───────────────────┴────────┘
`,
  "a table of a Set",
);
eq(
  table({ x: { a: 1, b: 2 }, y: null }, ["b"]),
  `┌─────────┬───┐
│ (index) │ b │
├─────────┼───┤
│ x       │ 2 │
│ y       │   │
└─────────┴───┘
`,
  "a table with chosen columns",
);
eq(
  table([]),
  `┌─────────┐
│ (index) │
├─────────┤
└─────────┘
`,
  "an empty table",
);
eq(table(5), "5\n", "a table of a primitive");
throws(() => logger.table([], 5), "ERR_INVALID_ARG_TYPE", "table with invalid properties");

// The global console
{
  const { write } = process.stdout;
  const errorWrite = process.stderr.write;
  const out = [];
  const err = [];
  process.stdout.write = (text) => out.push(text);
  process.stderr.write = (text) => err.push(text);
  try {
    console.group("g");
    console.log({ a: 1 });
    console.table([[1]]);
    console.groupEnd();
    console.error("e");
    const { log } = console;
    log("detached");
  } finally {
    process.stdout.write = write;
    process.stderr.write = errorWrite;
  }
  eq(
    out.join(""),
    `g
  { a: 1 }
  ┌─────────┬───┐
  │ (index) │ 0 │
  ├─────────┼───┤
  │ 0       │ 1 │
  └─────────┴───┘
detached
`,
    "the global console writes to process.stdout",
  );
  eq(err.join(""), "e\n", "the global console writes to process.stderr");
  eq(console._stdout, process.stdout, "_stdout of the global console");
  const { log } = console;
  const logged = [];
  console.log = (...args) => logged.push(args);
  try {
    console.count("replaced");
  } finally {
    console.log = log;
  }
  deepEq(logged, [["replaced: 1"]], "count calls a replaced console.log");
}

// The methods of V8's console. React calls `createTask` and `timeStamp` if they exist.
{
  for (const name of ["profile", "profileEnd", "timeStamp"]) eq(console[name]("x"), undefined, `console.${name}`);
  eq(console.createTask("task").run(() => 42), 42, "createTask");
  eq(throws(() => console.createTask(), Error).message, "First argument must be a non-empty string.", "createTask without a name");
  eq(throws(() => console.createTask("task").run(), Error).message, "First argument must be a function.", "run without a function");
  eq(console.context("x").log("nothing is printed"), undefined, "context");
}
