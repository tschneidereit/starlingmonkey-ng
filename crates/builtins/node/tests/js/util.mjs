// `node:util` and `node:util/types`.

import util, { format, inspect, promisify, callbackify, inherits, types, isDeepStrictEqual } from "node:util";
import typesModule from "node:util/types";
import assert from "node:assert";
import { createSecretKey } from "node:crypto";
import vm from "node:vm";
import { deepEq, eq, throws } from "./harness.mjs";
import * as namespace from "./util_namespace.mjs";

eq(types, typesModule, "util.types is node:util/types");
eq(util.TextEncoder, TextEncoder, "TextEncoder");

// inspect
eq(inspect("a'b"), `"a'b"`, "string quoting");
eq(inspect("x"), "'x'", "single quotes");
eq(inspect(-0), "-0", "negative zero");
eq(inspect(10n), "10n", "bigint");
eq(inspect(Symbol("s")), "Symbol(s)", "symbol");
eq(inspect([1, "a", [2, [3, [4, [5]]]]]), "[ 1, 'a', [ 2, [ 3, [Array] ] ] ]", "nested arrays and depth");
eq(inspect({ a: 1, "b-c": { d: null } }), "{ a: 1, 'b-c': { d: null } }", "objects");
eq(inspect({}), "{}", "empty object");
eq(inspect([]), "[]", "empty array");
eq(inspect([1, , 3]), "[ 1, <1 empty item>, 3 ]", "holes");
eq(inspect(Object.create(null)), "[Object: null prototype] {}", "null prototype");
class Point { constructor() { this.x = 1; } }
eq(inspect(new Point()), "Point { x: 1 }", "class instance");
eq(inspect(Point), "[class Point]", "class");
eq(inspect(function named() {}), "[Function: named]", "function");
eq(inspect(() => {}), "[Function (anonymous)]", "anonymous function");
eq(inspect(async function af() {}), "[AsyncFunction: af]", "async function");
eq(inspect(new Map([["k", 1]])), "Map(1) { 'k' => 1 }", "Map");
eq(inspect(new Set([1, 2])), "Set(2) { 1, 2 }", "Set");
eq(inspect(new Date(0)), "1970-01-01T00:00:00.000Z", "Date");
eq(inspect(/a+/g), "/a+/g", "RegExp");
eq(inspect(new Number(3)), "[Number: 3]", "boxed number");
eq(inspect(Promise.resolve(4)), "Promise { 4 }", "resolved promise");
eq(inspect(new Promise(() => {})), "Promise { <pending> }", "pending promise");
eq(inspect(new Uint8Array([1, 2])), "Uint8Array(2) [ 1, 2 ]", "typed array");
eq(inspect(Buffer.from("hi")), "<Buffer 68 69>", "Buffer");
eq(inspect({ get g() { return 1; } }), "{ g: [Getter] }", "getter");
const circular = { name: "c" };
circular.self = circular;
eq(inspect(circular), "<ref *1> { name: 'c', self: [Circular *1] }", "circular");
eq(inspect({ a: { b: { c: { d: 1 } } } }, { depth: 0 }), "{ a: [Object] }", "depth option");
eq(inspect({ a: { b: { c: { d: 1 } } } }, { depth: null }), "{\n  a: { b: { c: { d: 1 } } }\n}", "unlimited depth");
eq(inspect({ [inspect.custom]: () => "custom!" }), "custom!", "inspect.custom");
eq(inspect.custom, Symbol.for("nodejs.util.inspect.custom"), "inspect.custom symbol");
const long = inspect({ alpha: "a".repeat(30), beta: "b".repeat(30), gamma: "c".repeat(30) });
eq(long, `{\n  alpha: '${"a".repeat(30)}',\n  beta: '${"b".repeat(30)}',\n  gamma: '${"c".repeat(30)}'\n}`, "line breaking");
function Es5Error(message) {
  this.message = message;
}
Es5Error.prototype = Object.create(Error.prototype);
Es5Error.prototype.constructor = Es5Error;
eq(inspect(new Es5Error("x")), "[Es5Error: x]", "an instanceof Error is formatted as an error");
eq(inspect(Object.create(Error.prototype, { cause: { get() { return 1; } } })), "[Error] { [cause]: [Getter] }", "Object.create(Error.prototype)");
{
  let error;
  try { util.styleText(1, "x"); } catch (e) { error = e; }
  eq(inspect(error).startsWith("TypeError [ERR_INVALID_ARG_VALUE]: "), true, "the stack header of an ERR_ error has its code");
  error = new assert.AssertionError({ actual: 1, expected: 2, operator: "strictEqual" });
  eq(inspect(error).startsWith("AssertionError [ERR_ASSERTION]: Expected"), true, "the stack header of an AssertionError has its code");
  eq(inspect(new TypeError("plain")).startsWith("TypeError: plain\n"), true, "an error without a code keeps the plain header");
}
// The errors of `ERR_` codes inherit `toString` and `kIsNodeError` from a prototype for their kind
// and code, as Node's `makeNodeErrorWithCode` classes do.
{
  const first = throws(() => Buffer.alloc("x"), "ERR_INVALID_ARG_TYPE");
  const second = throws(() => Buffer.alloc("y"), "ERR_INVALID_ARG_TYPE");
  const range = throws(() => Buffer.alloc(-1), "ERR_OUT_OF_RANGE");
  eq(Object.hasOwn(first, "toString"), false, "an ERR_ error has no own toString");
  eq(Object.getOwnPropertyNames(first).includes("code"), true, "an ERR_ error has an own code");
  eq(Object.getPrototypeOf(second), Object.getPrototypeOf(first), "errors of one code share a prototype");
  eq(Object.getPrototypeOf(range) === Object.getPrototypeOf(first), false, "errors of different codes have different prototypes");
  eq(first instanceof TypeError && range instanceof RangeError, true, "instanceof the kind");
  deepEq([first.constructor.name, range.constructor.name], ["TypeError", "RangeError"], "constructor is the kind's");
  first.code = "CHANGED";
  eq(String(first).startsWith("TypeError [ERR_INVALID_ARG_TYPE]: "), true, "toString uses the code the error was created with");
  eq(inspect(first).startsWith("TypeError [CHANGED]: "), true, "the stack header uses the current code");
  const decoder = throws(() => new TextDecoder("nope"), "ERR_ENCODING_NOT_SUPPORTED");
  const prototype = Object.getPrototypeOf(decoder);
  eq(Object.getPrototypeOf(prototype), RangeError.prototype, "the prototype inherits from the kind's prototype");
  deepEq(Reflect.ownKeys(prototype).map(String), ["constructor", "toString", "Symbol(kIsNodeError)"], "the prototype's own keys");
  eq(Object.getOwnPropertyDescriptor(prototype, "constructor").get.call(null), RangeError, "the constructor getter");
  eq(Object.hasOwn(decoder, "toString"), false, "an ERR_ error of a web class has no own toString");
  eq(String(decoder).startsWith("RangeError [ERR_ENCODING_NOT_SUPPORTED]: "), true, "an ERR_ error of a web class has the code in toString");
  const url = throws(() => new URL("x"), "ERR_INVALID_URL");
  eq(Object.getPrototypeOf(url), TypeError.prototype, "an error Node creates natively has its kind's prototype");
  eq(inspect(url).startsWith("TypeError: Invalid URL\n"), true, "an error Node creates natively has the plain header");
}

// format
eq(format("%s:%d:%i:%f", "a", 1.5, 2.9, "3.5"), "a:1.5:2:3.5", "format placeholders");
eq(format("%j", { a: [1] }), '{"a":[1]}', "format %j");
eq(format("%o", [1]).startsWith("[ 1"), true, "format %o");
eq(format("%O", { a: 1 }), "{ a: 1 }", "format %O");
eq(format("100%% %s", "done"), "100% done", "format %%");
eq(format("a", "b", 1, { c: 2 }), "a b 1 { c: 2 }", "format extra arguments");
eq(format(1, "x"), "1 x", "format without a template");
eq(format("%s", { a: { b: 1 } }), "{ a: [Object] }", "format %s with an object");
eq(format("%c%s", "color: red", "x"), "x", "format %c");

// promisify and callbackify
const delayed = (value, callback) => setTimeout(() => callback(null, value * 2), 0);
eq(await promisify(delayed)(21), 42, "promisify resolves");
const failing = (callback) => callback(new Error("nope"));
let rejected = null;
await promisify(failing)().catch((error) => (rejected = error.message));
eq(rejected, "nope", "promisify rejects");

// inherits, deprecate, debuglog, types
function Base() {}
Base.prototype.hello = () => "hello";
function Derived() {}
inherits(Derived, Base);
eq(new Derived().hello(), "hello", "inherits");
eq(Derived.super_, Base, "super_");
let warnings = 0;
process.on("warning", () => warnings++);
const old = util.deprecate(() => "old", "old is deprecated", "DEP0");
eq(old(), "old", "deprecate calls through");
old();
await new Promise((resolve) => setTimeout(resolve, 0));
eq(warnings, 1, "deprecate warns once");
eq(util.debuglog("starling-test").enabled, false, "debuglog disabled");
eq(types.isDate(new Date()) && !types.isDate({}), true, "isDate");
eq(types.isPromise(Promise.resolve()), true, "isPromise");
eq(types.isUint8Array(Buffer.alloc(1)) && types.isTypedArray(new Float32Array(1)), true, "typed array checks");
eq(types.isAsyncFunction(async () => {}), true, "isAsyncFunction");
eq(types.isNativeError(new TypeError()), true, "isNativeError");
eq(types.isBoxedPrimitive(new String("")), true, "isBoxedPrimitive");
eq(types.isMap(new Map()) && types.isSet(new Set()), true, "isMap/isSet");

// deep equality
eq(isDeepStrictEqual({ a: [1, { b: 2 }] }, { a: [1, { b: 2 }] }), true, "deep equal");
eq(isDeepStrictEqual({ a: 1 }, { a: "1" }), false, "strict types");
eq(isDeepStrictEqual(new Set([{ a: 1 }]), new Set([{ a: 1 }])), true, "sets of objects");
eq(isDeepStrictEqual(new Map([[1, "a"]]), new Map([[1, "b"]])), false, "map values");
eq(isDeepStrictEqual([1, 2], { 0: 1, 1: 2, length: 2 }), false, "arrays vs objects");
eq(isDeepStrictEqual(new Proxy([1], {}), [1]), true, "a proxied array equals an array");
eq(isDeepStrictEqual([], new Proxy([], {})), true, "an array equals a proxied array");
eq(util.isArray(new Proxy([], {})), true, "util.isArray sees through a proxy");
eq(isDeepStrictEqual(NaN, NaN), true, "NaN");
eq(isDeepStrictEqual(new Date(1), new Date(1)), true, "dates");
const a = { x: 1 };
a.self = a;
const b = { x: 1 };
b.self = b;
eq(isDeepStrictEqual(a, b), true, "cycles");

const unvalidated = { validateStream: false };
eq(util.styleText("red", "x", unvalidated), "\u001b[31mx\u001b[39m", "styleText");
eq(
  util.styleText(["bold", "red"], "x", unvalidated),
  "\u001b[1m\u001b[31mx\u001b[39m\u001b[22m",
  "styleText nesting",
);
eq(util.getSystemErrorName(-2), "ENOENT", "getSystemErrorName");
throws(() => inherits(1, Base), "ERR_INVALID_ARG_TYPE", "inherits validates");

// Node.js behaviors the port follows
eq(inspect(1e21), "1e+21", "exponent notation");
eq(inspect(2 ** 63), "9223372036854776000", "large integers");
eq(format("%d", 1e20), "100000000000000000000", "%d large");
eq(inspect({ [Symbol("k")]: 1 }), "{ Symbol(k): 1 }", "symbol keys");
eq(inspect({ $x: 1 }), "{ '$x': 1 }", "key quoting");
eq(inspect("\x85\ud800"), "'\\x85\\ud800'", "C1 and lone surrogate escapes");
eq(inspect("\u{1F389}\u{1F389}", { maxStringLength: 1 }), "'\\ud83c'... 3 more characters", "maxStringLength counts code units");
eq(inspect("abc", { maxStringLength: -1 }), "'ab'... 4 more characters", "a negative maxStringLength counts from the end");
eq(inspect("x".repeat(1e6)).length, 10028, "a long string is cut at maxStringLength");
eq(inspect(Buffer.from([0, 15, 16, 171, 255])), "<Buffer 00 0f 10 ab ff>", "Buffer hex digits");
{
  const array = [1];
  array["01"] = "a";
  array[4294967295] = "max";
  eq(inspect(array), "[ 1, '01': 'a', '4294967295': 'max' ]", "an array's keys that aren't indices");
  eq(inspect(Object.assign(new Uint8Array(3), { x: 1 })), "Uint8Array(3) [ 0, 0, 0, x: 1 ]", "a typed array's keys that aren't indices");
}
{
  class Foo {
    get x() { return 1; }
    method() {}
  }
  class Bar extends Foo {
    y = 2;
  }
  eq(inspect(new Foo(), { showHidden: true }), "Foo { [x]: [Getter] }", "showHidden shows the prototype's properties");
  eq(inspect(new Bar(), { showHidden: true }), "Bar { y: 2, [x]: [Getter] }", "showHidden shows the properties of the prototypes below");
  eq(format("%o", new Bar()), "Bar { y: 2, [x]: [Getter] }", "%o shows the prototype's properties");
  eq(inspect(new Bar(), { showHidden: true, getters: true }), "Bar { y: 2, [x]: [Getter: 1] }", "prototype getters are called on the object");
  eq(inspect(new Bar()), "Bar { y: 2 }", "without showHidden the prototype's properties are left out");
}
eq(inspect(new Array(1000)), "[ <1000 empty items> ]", "sparse arrays");
eq(inspect(new Error("boom", { cause: "c" })).endsWith("[cause]: 'c'\n}"), true, "error cause");
eq(inspect(new (class Foo extends Map {})([[1, 2]])), "Foo(1) [Map] { 1 => 2 }", "Map subclass");
eq(inspect(Map.prototype), "Object [Map] {}", "Map.prototype");
eq(inspect({ [Symbol.toStringTag]: "Map" }), "{ Symbol(Symbol.toStringTag): 'Map' }", "spoofed tag");
eq(inspect(new ArrayBuffer(2)), "ArrayBuffer { [Uint8Contents]: <00 00>, [byteLength]: 2 }", "ArrayBuffer");
eq(inspect([1, 2], { showHidden: true }), "[ 1, 2, [length]: 2 ]", "showHidden array length");
eq(inspect({ a: { b: { c: Buffer.from("hi") } } }), "{ a: { b: { c: <Buffer 68 69> } } }", "Buffer past the depth");
eq(inspect({ get a() { throw new Error("g"); } }, { getters: true }).includes("<Inspection threw (Error: g"), true, "throwing getter");
const e2 = new Error("x");
e2.stack = "Error: x\n    at foo (bar.js:1:1)";
eq(inspect(e2), "Error: x\n    at foo (bar.js:1:1)", "assigned V8 stack");
e2.stack = undefined;
eq(inspect(e2), "[Error: x]", "missing stack");
eq(inspect({ a: { [inspect.custom](d, o, i) { return i({ y: 2 }, o); } } }), "{ a: { y: 2 } }", "custom inspect arguments");
eq(inspect({ a: { [inspect.custom]() { return "l1\nl2"; } } }), "{\n  a: l1\n  l2\n}", "custom inspect indentation");
eq(format("%s", { toString() { return "custom"; } }), "custom", "%s with a toString");
eq(format("%s", function f() {}), "function f() {}", "%s with a function");
eq(format("%d:%i:%f", "0x10", "42.9abc", "1.5abc"), "16:42:1.5", "%d %i %f parsing");
throws(() => format("%j", { toJSON() { throw new Error("boom"); } }), undefined, "%j rethrows");
eq(format("%j", (() => { const c = {}; c.c = c; return c; })()), "[Circular]", "%j circular");
const old2 = inspect.defaultOptions.depth;
inspect.defaultOptions.depth = 0;
eq(inspect({ a: { b: 1 } }), "{ a: [Object] }", "defaultOptions");
inspect.defaultOptions = { depth: old2 };
eq(isDeepStrictEqual(() => 1, () => 1), false, "functions by identity");
eq(isDeepStrictEqual(new WeakMap(), new WeakMap()), false, "weak maps by identity");
eq(isDeepStrictEqual(new Error("a", { cause: 1 }), new Error("a", { cause: 2 })), false, "error causes");
eq(isDeepStrictEqual(new Error("m"), new Error("m")), true, "errors");
const u8 = new Uint8Array([1]);
u8.x = 1;
eq(isDeepStrictEqual(u8, new Uint8Array([1])), false, "typed array properties");
eq(isDeepStrictEqual({ [Symbol.toStringTag]: "Date" }, { [Symbol.toStringTag]: "Date" }), true, "spoofed tags compare as objects");
const many = (n, reverse) => { const s = new Set(); for (let i = 0; i < n; i++) s.add({ i: reverse ? n - 1 - i : i }); return s; };
eq(isDeepStrictEqual(many(2000, false), many(2000, true)), true, "large sets");
let fulfilled = await promisify((cb) => cb(0, "v"))();
eq(fulfilled, "v", "promisify resolves for a falsy error");
eq(Object.keys(promisify(function f(cb) {})).length, 0, "promisify.custom is not enumerable");
eq(promisify(function f(a, cb) {}).length, 2, "promisify copies length");
eq(callbackify(async function af(a) {}).name, "afCallbackified", "callbackify name");
eq(types.isDate({ [Symbol.toStringTag]: "Date" }), false, "isDate brand check");
eq(types.isMap(new (class extends Map { get [Symbol.toStringTag]() { return "X"; } })()), true, "isMap brand check");
eq(types.isNumberObject(new Number(1)) && !types.isNumberObject({ [Symbol.toStringTag]: "Number" }), true, "isNumberObject brand check");
eq(util.styleText("none", "x"), "x", "styleText none");
throws(() => util.styleText("red", 1), "ERR_INVALID_ARG_TYPE", "styleText text");
throws(() => util.styleText(1, "x"), "ERR_INVALID_ARG_VALUE", "styleText format");
throws(() => util.getSystemErrorName("x"), "ERR_INVALID_ARG_TYPE", "getSystemErrorName type");
throws(() => util.stripVTControlCharacters(1), "ERR_INVALID_ARG_TYPE", "stripVTControlCharacters type");
eq(util.stripVTControlCharacters("\u001b(B x"), " x", "stripVTControlCharacters charset");
eq(util.stripVTControlCharacters("\u00e9\u009b31m\u6f22\u001b]0;t\u0007y\u001b[1;2"), "\u00e9\u6f22y", "stripVTControlCharacters around non-ASCII text");
eq(util.stripVTControlCharacters(`\u001b[1${";".repeat(1e6)}m`), "", "stripVTControlCharacters of a million parameters");
eq(util.stripVTControlCharacters(`\u001b[1${";".repeat(1e6)}é`).length, 1e6 + 1, "a million parameters without a final character");
eq(util.stripVTControlCharacters("\u001b[12;34;x"), ";x", "parameters before a character that isn't final");
eq(util.stripVTControlCharacters("\u001b[12345m"), "m", "parameters of more than four digits");
let thrown;
try {
  inspect({ a: { [inspect.custom]() { throw 1; } } });
} catch (error) {
  thrown = error;
}
eq(thrown, 1, "inspect passes on a primitive thrown by a custom inspector");
const byteLength = Object.getOwnPropertyDescriptor(ArrayBuffer.prototype, "byteLength");
Object.defineProperty(ArrayBuffer.prototype, "byteLength", { get() { return {}; }, configurable: true });
const hidden = inspect(new Uint8Array(1), { showHidden: true });
Object.defineProperty(ArrayBuffer.prototype, "byteLength", byteLength);
eq(hidden.includes("[buffer]: ArrayBuffer { [byteLength]: [object Object] }"), true, "a byteLength getter returning an object");
throws(() => util.formatWithOptions(() => {}, "x"), "ERR_INVALID_ARG_TYPE", "formatWithOptions function");

// Values nested deeper than the native stack allows.
const nested = (make) => {
  let value = null;
  for (let i = 0; i < 20000; i++) value = make(value);
  return value;
};
const interrupted = "Inspection interrupted prematurely. Maximum call stack size exceeded.]";
const deepObjects = [nested((a) => ({ a })), nested((a) => ({ a }))];
const deepArrays = [nested((a) => [a]), nested((a) => [a])];
eq(inspect(deepObjects[0], { depth: null }).includes(`a: [Object: ${interrupted}`), true, "deep object");
eq(inspect(deepArrays[0], { depth: null }).includes(`[Array: ${interrupted}`), true, "deep array");
eq(inspect(nested((a) => ({ __proto__: null, a })), { depth: null }).includes(`[[Object: null prototype]: ${interrupted}`), true, "deep null-prototype object");
throws(() => inspect(nested((a) => new Proxy(a ?? {}, {})), { showProxy: true, depth: null }), RangeError, "deep proxy chain");
eq(throws(() => isDeepStrictEqual(...deepArrays), RangeError).message, "Maximum call stack size exceeded", "deep isDeepStrictEqual of arrays");
eq(throws(() => isDeepStrictEqual(...deepObjects), RangeError).message, "Maximum call stack size exceeded", "deep isDeepStrictEqual of objects");

// Depths of proxies and of values inspected without one.
eq(format("%o", new Proxy({}, {})), "Proxy [ {}, {} ]", "%o of a proxy");
eq(inspect({ a: { b: new Proxy({ c: {} }, {}) } }, { showProxy: true }), "{ a: { b: Proxy [ [Object], {} ] } }", "nested proxy");
eq(inspect(Object.defineProperty(function () {}, "name", { value: { x: 1 } })), "[Function: {\n  x: 1\n}]", "function named by an object");
eq(inspect(Object.assign(new Error("e"), { stack: { s: 1 } })), "[Error: e\n    {\n      s: 1\n    }]", "error with an object stack");

// Proxies, detached buffers and symbol names.
const traps = [];
const tracing = new Proxy({ a: 1 }, { get: (target, key) => (traps.push(key), target[key]) });
eq(format("%s", tracing), "{ a: 1 }", "%s of a proxy");
eq(traps.length, 0, "%s doesn't run proxy traps");
const revocable = Proxy.revocable({}, {});
revocable.revoke();
eq(format("%s", revocable.proxy), "<Revoked Proxy>", "%s of a revoked proxy");
const detached = new ArrayBuffer(4);
structuredClone(detached, { transfer: [detached] });
eq(inspect(detached), "ArrayBuffer { (detached), [byteLength]: 0 }", "detached ArrayBuffer");
class SymbolNamed {}
Object.defineProperty(SymbolNamed, "name", { value: Symbol("s") });
eq(inspect(new SymbolNamed()), "Symbol(s) {}", "class named by a symbol");

// `parseArgs` rejects `options` and option configurations that are arrays or functions.
throws(() => util.parseArgs({ args: [], options: [] }), "ERR_INVALID_ARG_TYPE", "parseArgs rejects array options");
throws(() => util.parseArgs({ args: [], options: { a: () => {} } }), "ERR_INVALID_ARG_TYPE", "parseArgs rejects a function option");

// A custom inspection method of a proxied object that returns the proxy falls back to the target.
{
  const proxy = new Proxy({ a: 1, [inspect.custom]() { return proxy; } }, {});
  eq(inspect(proxy, { breakLength: Infinity }), "{ a: 1, Symbol(nodejs.util.inspect.custom): [Function: [nodejs.util.inspect.custom]] }", "custom inspect returning the proxy");
}
// A `sorted` function is `Array.prototype.sort`'s comparator.
eq(inspect({ b: 1, a: 2, c: 0 }, { sorted: (x, y) => y.localeCompare(x) }), "{ c: 0, b: 1, a: 2 }", "sorted comparator");
throws(() => inspect({ b: 1, a: 2 }, { sorted() { throw new RangeError("x"); } }), RangeError, "sorted comparator exceptions propagate");
throws(() => inspect({ b: 1, a: 2 }, { sorted: "yes" }), TypeError, "sorted that isn't a function");
eq(inspect({ [inspect.custom](depth, options) { return typeof options.sorted; } }, { sorted: () => 0 }), "function", "custom inspection gets the comparator");
// A fractional `maxArrayLength` shows the entries below it and reports the fractional remainder.
eq(inspect([1, 2, 3], { maxArrayLength: 1.5 }), "[ 1, 2, ... 1.5 more items ]", "fractional maxArrayLength");
eq(inspect(new Set([1, 2, 3]), { maxArrayLength: 1.5 }), "Set(3) { 1, 2, ... 1.5 more items }", "fractional maxArrayLength of a set");
eq(inspect([1, , 3, 4], { maxArrayLength: 1.5 }), "[ 1, <1 empty item>, 3, <1 empty item> ]", "fractional maxArrayLength of a sparse array");
eq(inspect([1, 2, 3], { maxArrayLength: NaN }), "[  ]", "NaN maxArrayLength");
throws(() => inspect(new Uint8Array(3), { maxArrayLength: 1.5 }), RangeError, "fractional maxArrayLength of a typed array");
eq(inspect(new ArrayBuffer(3), { maxArrayLength: 1.5, breakLength: Infinity }), "ArrayBuffer { [Uint8Contents]: <00 ... 1.5 more bytes>, [byteLength]: 3 }", "fractional maxArrayLength of an ArrayBuffer");
eq(format("x"), "x", "format of one string");

// `inspect.defaultOptions` is sealed, and assigning an array or a function throws.
eq(Object.isSealed(inspect.defaultOptions), true, "defaultOptions is sealed");
throws(() => { inspect.defaultOptions = []; }, "ERR_INVALID_ARG_TYPE", "defaultOptions rejects arrays");
throws(() => { inspect.defaultOptions = () => {}; }, "ERR_INVALID_ARG_TYPE", "defaultOptions rejects functions");
throws(() => { inspect.defaultOptions = { bogus: 1 }; }, TypeError, "defaultOptions rejects unknown keys");

// `types.isGeneratorObject` is a brand check.
eq(types.isGeneratorObject(Object.create((function* () {}).prototype)), false, "an object inheriting from a generator");
eq(types.isGeneratorObject((function* () {})()), true, "a generator");
eq(types.isGeneratorObject((async function* () {})()), true, "an async generator");

// `deprecate`'s wrapper has a `prototype` of its own when the function has none.
{
  const wrapped = util.deprecate(() => {}, "m");
  eq("prototype" in wrapped, true, "deprecate wrapper has a prototype");
  eq(wrapped.prototype.constructor, wrapped, "deprecate wrapper prototype's constructor");
}

// `getCallSites` validates its arguments.
throws(() => util.getCallSites("1"), "ERR_INVALID_ARG_TYPE", "getCallSites frameCount type");
eq(throws(() => util.getCallSites(1.5), "ERR_OUT_OF_RANGE").message.includes("an integer"), true, "getCallSites frameCount integer");
throws(() => util.getCallSites({ sourceMap: 1 }), "ERR_INVALID_ARG_TYPE", "getCallSites options.sourceMap");
throws(() => util.getCallSites(2, { sourceMap: 1 }), "ERR_INVALID_ARG_TYPE", "getCallSites options.sourceMap after frameCount");
throws(() => util.getCallSites(null), "ERR_INVALID_ARG_TYPE", "getCallSites null options");
eq(util.getCallSites({}).length > 0, true, "getCallSites options only");

// `debuglog` calls its callback with the logging function on the first call.
{
  let got;
  const logger = util.debuglog("starling-test-disabled", (debug) => { got = debug; });
  eq(logger.name, "logger", "logger name");
  logger("x");
  eq(typeof got, "function", "debuglog callback");
  eq(got.enabled, false, "debuglog callback gets a disabled logger");
}

// `parseArgs` follows Node's `parseArgs` for its configuration and its stored values.
{
  const values = (result) => ({ ...result.values });
  deepEq(values(util.parseArgs({ args: ["--b=true"], options: { b: { type: "boolean" } }, strict: false })), { b: "true" }, "parseArgs keeps a boolean option's inline value");
  deepEq(Object.getOwnPropertyNames(util.parseArgs({ args: ["--__proto__", "x"], strict: false }).values), [], "parseArgs ignores __proto__");
  eq(throws(() => util.parseArgs({ args: ["--no-b=1"], options: { b: { type: "boolean", short: "b" } }, allowNegative: true }), "ERR_PARSE_ARGS_INVALID_OPTION_VALUE").message, "Option '-b, --b' does not take an argument", "parseArgs negated option with a value");
  eq(throws(() => util.parseArgs({ args: ["-f", "-x"], options: { f: { type: "string", short: "f" } } }), "ERR_PARSE_ARGS_INVALID_OPTION_VALUE").message.split("\n")[0], "Option '-f' argument is ambiguous.", "parseArgs ambiguous short option");
  deepEq(values(util.parseArgs(1)), {}, "parseArgs of a primitive config");
  throws(() => util.parseArgs(null), TypeError, "parseArgs of null");
  eq(Array.isArray(util.parseArgs({ args: null, strict: false }).positionals), true, "parseArgs args null");
  for (const name of ["strict", "allowPositionals", "allowNegative", "tokens"]) {
    throws(() => util.parseArgs({ args: [], [name]: 1 }), "ERR_INVALID_ARG_TYPE", `parseArgs validates ${name}`);
  }
  throws(() => util.parseArgs({ args: [], options: { x: { type: "string", multiple: 1 } } }), "ERR_INVALID_ARG_TYPE", "parseArgs validates multiple");
  throws(() => util.parseArgs({ args: [], options: { x: { type: "string", short: 1 } } }), "ERR_INVALID_ARG_TYPE", "parseArgs validates short");
  throws(() => util.parseArgs({ args: [], options: { x: { type: "string", short: "😀" } } }), "ERR_INVALID_ARG_VALUE", "parseArgs short is one UTF-16 unit");
  eq(throws(() => util.parseArgs({ args: [], options: { x: { type: "string", multiple: true, default: [1] } } }), "ERR_INVALID_ARG_TYPE").message.startsWith('The "options.x.default[0]" property must be of type string'), true, "parseArgs default element");
}

// Getters that the comparison runs can change the collections being compared, whose sizes are read
// where Node.js reads them.
{
  const x = new Map([[2, { get q() { x.clear(); return 1; } }]]);
  const y = new Map([[2, { q: 1 }]]);
  x.p = 1;
  Object.defineProperty(y, "p", { enumerable: true, get() { y.set({}, 1); return 1; } });
  eq(isDeepStrictEqual(x, y), true, "isDeepStrictEqual of a map emptied while comparing");
}

// Array lengths are compared without converting them.
{
  const proxy = new Proxy([], { get: (target, key) => (key === "length" ? Symbol() : Reflect.get(target, key)) });
  eq(isDeepStrictEqual(proxy, []), false, "isDeepStrictEqual of an array proxy with a symbol length");
}

// `getCallSites` doesn't convert a `stack` that isn't a string.
{
  const descriptor = Object.getOwnPropertyDescriptor(Error.prototype, "stack");
  Object.defineProperty(Error.prototype, "stack", {
    configurable: true,
    get() { return { toString() { throw new Error("toString"); } }; },
  });
  try {
    eq(Array.isArray(util.getCallSites()), true, "getCallSites with a stack getter returning an object");
  } finally {
    if (descriptor) Object.defineProperty(Error.prototype, "stack", descriptor);
    else delete Error.prototype.stack;
  }
}

eq(format("%s:%d%%%é%", "a", 1), "a:1%%é%", "format with a non-ASCII character after %");
eq(util.styleText(new Proxy(["red", "bold"], {}), "x"), "\u001b[31m\u001b[1mx\u001b[22m\u001b[39m", "styleText with a proxy for an array");
{
  const revocable = Proxy.revocable([], {});
  revocable.revoke();
  throws(() => util.styleText(revocable.proxy, "x"), TypeError, "styleText with a revoked proxy");
}

// `EventTarget`, `AbortSignal`, `AbortController` and `MessagePort` show themselves as in Node.js.
{
  const { port1 } = new MessageChannel();
  const controller = new AbortController();
  deepEq(
    [new EventTarget(), port1, controller.signal, controller].map((value) => [
      util.inspect(value, { depth: -1 }),
      util.inspect(value),
    ]),
    [
      ["EventTarget", "EventTarget {}"],
      ["[MessagePort [EventTarget]]", "MessagePort [EventTarget] { active: true, refed: false }"],
      ["[AbortSignal]", "AbortSignal { aborted: false }"],
      ["AbortController {}", "AbortController { signal: AbortSignal { aborted: false } }"],
    ],
    "inspecting EventTargets",
  );
  port1.close();
  eq(util.inspect(port1), "MessagePort [EventTarget] { active: false }", "a closed port");
}

// Option names can hold NUL characters.
eq(util.parseArgs({ options: { "a\0b": { type: "boolean" } }, args: ["--a\0b"] }).values["a\0b"], true, "an option name with a NUL");

// A module namespace shows its exports, and `<uninitialized>` for those without a value yet.
{
  const { early, ...rest } = namespace;
  eq(
    early,
    "[Module: null prototype] {\n  default: [Function: f],\n  early: <uninitialized>,\n  nested: <uninitialized>\n}",
    "a namespace with uninitialized exports",
  );
  eq(Object.keys(rest).join(), "default,nested", "the other exports");
  eq(types.isModuleNamespaceObject(namespace), true, "isModuleNamespaceObject");
  eq(types.isModuleNamespaceObject(new Proxy(namespace, {})), false, "isModuleNamespaceObject with a proxy");
  eq(types.isModuleNamespaceObject(Object.freeze(Object.create(null))), false, "isModuleNamespaceObject with an object");
  eq(types.isProxy(namespace), false, "isProxy with a namespace");
  const shown = inspect(namespace, { compact: true, breakLength: Infinity });
  eq(shown.endsWith("nested: { c: 1 } }"), true, `a namespace: ${shown}`);
  eq(inspect(new Proxy(namespace, {}), { compact: true, breakLength: Infinity }), shown, "a proxy of a namespace");
  eq(inspect(namespace, { depth: -1 }), "[Object: null prototype] [Module]", "a namespace below the depth");
  eq(inspect(namespace, { showHidden: true }).includes("[Symbol(Symbol.toStringTag)]: 'Module'"), true, "showHidden");
  eq(isDeepStrictEqual(namespace, namespace), true, "a namespace equals itself");
}

// The function checks are false for a `Proxy` and don't run its traps.
{
  const traps = new Proxy({}, { get: (_, name) => { throw new Error(`the trap ${String(name)} ran`); } });
  eq(types.isAsyncFunction(new Proxy(async () => {}, traps)), false, "isAsyncFunction with a proxy");
  eq(types.isGeneratorFunction(new Proxy(function* () {}, traps)), false, "isGeneratorFunction with a proxy");
}

eq(inspect(Object.setPrototypeOf(/a/g, null)), "[RegExp: null prototype] /a/g", "a RegExp without a prototype");
eq(
  inspect((function () { return Object.setPrototypeOf(arguments, null); })(1)),
  "[Arguments: null prototype] { '0': 1 }",
  "arguments without a prototype",
);

// A proxy of a proxy is shown through the inner one's traps, which can list the keys in any order.
{
  const inner = new Proxy([1, , 3], {
    ownKeys: () => ["5", "0", "length"],
    getOwnPropertyDescriptor: (target, key) =>
      key === "0" || key === "5"
        ? { value: key, enumerable: true, configurable: true }
        : Reflect.getOwnPropertyDescriptor(target, key),
  });
  eq(inspect(new Proxy(inner, {})), "[ '0', <-1 empty item>, '0', ... 2 more items ]", "keys out of order");
}

// Repeated frames of a stack with more than ten frames are collapsed.
{
  const shown = (frames) => {
    const error = new Error("m");
    error.stack = `Error: m\n${frames.map((name) => `    at ${name} (x.js:1:1)`).join("\n")}`;
    return inspect(error).split("\n").slice(1).map((line) => line.trim().replace(" (x.js:1:1)", ""));
  };
  deepEq(shown([..."abcabcabc"]), [..."abcabcabc"].map((name) => `at ${name}`), "a short stack");
  deepEq(
    shown([..."xabcabcabcabcy"]),
    ["at x", "at a", "at b", "at c", "... collapsed 9 duplicate lines matching above 3 lines 3 times...", "at y"],
    "a repeated block",
  );
  deepEq(
    shown([..."abcdefabcdefgh"]),
    [..."abcdef"].map((name) => `at ${name}`).concat("... collapsed 6 duplicate lines matching above lines ...", "at g", "at h"),
    "a block repeated once",
  );
  deepEq(
    shown([..."rrrrrrrrrrrrabababab"]),
    ["at r", "... collapsed 11 duplicate lines matching above 1 lines 11 times...", "at a", "at b", "... collapsed 6 duplicate lines matching above 2 lines 3 times..."],
    "two repeated blocks",
  );
}

// Keys are equal if their type and material are.
{
  const key = (text) => createSecretKey(Buffer.from(text));
  eq(isDeepStrictEqual(key("abc"), key("abc")), true, "equal keys");
  eq(isDeepStrictEqual(key("abc"), key("abd")), false, "different keys");
  eq(isDeepStrictEqual(key("abc"), {}), false, "a key and an object");
  throws(() => assert.deepEqual({ key: key("a") }, { key: key("b") }), "ERR_ASSERTION", "deepEqual with keys");
}

// The web classes show their properties.
{
  const deep = (value) => inspect({ a: { b: { c: value } } }, { breakLength: Infinity });
  const url = new URL("http://u:p@x.test:81/a?b=1#c");
  eq(
    inspect(url),
    `URL {
  href: 'http://u:p@x.test:81/a?b=1#c',
  origin: 'http://x.test:81',
  protocol: 'http:',
  username: 'u',
  password: 'p',
  host: 'x.test:81',
  hostname: 'x.test',
  port: '81',
  pathname: '/a',
  search: '?b=1',
  searchParams: URLSearchParams { 'b' => '1' },
  hash: '#c'
}`,
    "a URL",
  );
  eq(deep(url), "{ a: { b: { c: URL {} } } }", "a URL below the depth");
  eq(inspect(new (class Sub extends URL {})("a:b")).startsWith("Sub {\n  href: 'a:b',"), true, "a URL subclass");
  const params = new URLSearchParams([["a", "1"], ["b", "it's"]]);
  eq(inspect(params), "URLSearchParams { 'a' => '1', 'b' => \"it's\" }", "URLSearchParams");
  eq(inspect(params, { breakLength: 10 }), "URLSearchParams {\n  'a' => '1',\n  'b' => \"it's\" }", "long URLSearchParams");
  eq(inspect(new URLSearchParams()), "URLSearchParams {}", "empty URLSearchParams");
  eq(inspect(url, { depth: 0 }).includes("searchParams: [Object]"), true, "a URL with a depth of 0");
  eq(inspect(url, { depth: 1 }).includes("searchParams: URLSearchParams { 'b' => '1' }"), true, "a URL with a depth of 1");
  eq(inspect(new TextDecoder(), { depth: 0, breakLength: 10 }), "TextDecoder { encoding: 'utf-8', fatal: false, ignoreBOM: false }", "a TextDecoder ignores the options");
  eq(inspect(new Proxy(new Blob(["a"]), {})), "Blob { size: 1, type: '' }", "a Proxy of a Blob");
  eq(inspect([new Proxy(new Proxy(params, {}), {})]), "[ URLSearchParams { 'a' => '1', 'b' => \"it's\" } ]", "a nested Proxy of URLSearchParams");
  eq(deep(params), "{ a: { b: { c: [Object] } } }", "URLSearchParams below the depth");
  const headers = new Headers([["a", "1"], ["b", "2"], ["a", "3"]]);
  eq(inspect(headers), "Headers { a: '1, 3', b: '2' }", "Headers");
  eq(inspect(new Blob(["a"], { type: "x/y" })), "Blob { size: 1, type: 'x/y' }", "a Blob");
  eq(deep(new Blob([])), "{ a: { b: { c: [Blob] } } }", "a Blob below the depth");
  eq(inspect(new File(["a"], "n", { lastModified: 5 })), "File { size: 1, type: '', name: 'n', lastModified: 5 }", "a File");
  eq(inspect(new TextDecoder()), "TextDecoder { encoding: 'utf-8', fatal: false, ignoreBOM: false }", "a TextDecoder");
  eq(inspect(new TextEncoder()), "{ encoding: 'utf-8' }", "a TextEncoder");
  const request = inspect(new Request("http://x.test/a", { method: "POST", headers: { a: "b" } }));
  eq(request.startsWith("Request {\n  method: 'POST',\n  url: 'http://x.test/a',\n  headers: Headers { a: 'b' },\n"), true, `a Request: ${request}`);
  const response = inspect(new Response(null, { status: 201, statusText: "s" }));
  eq(
    response.startsWith("Response {\n  status: 201,\n  statusText: 's',\n  headers: Headers {},\n  body: null,\n  bodyUsed: false,\n  ok: true,\n"),
    true,
    `a Response: ${response}`,
  );
}

// `getCallSites` doesn't depend on `Error.stackTraceLimit`.
{
  const { stackTraceLimit } = Error;
  const recurse = (depth) => (depth ? recurse(depth - 1) : util.getCallSites(30).length);
  try {
    Error.stackTraceLimit = 0;
    eq(recurse(40), 30, "getCallSites with a stackTraceLimit of 0");
  } finally {
    Error.stackTraceLimit = stackTraceLimit;
  }
}

eq(util.stripVTControlCharacters("a\ud800"), "a\ud800", "stripVTControlCharacters with a lone surrogate");

// Formatting an object graph with many paths to the same objects runs in native code, which a
// `vm` timeout ends.
{
  let last = {};
  const graph = last;
  for (let i = 0; i < 1000; i++) {
    last.next = { circular: graph, last, obj: { a: 1, b: 2, c: true } };
    last = last.next;
    graph[i] = last;
  }
  throws(
    () => vm.runInNewContext("util.inspect(graph, { depth: Infinity })", { util, graph }, { timeout: 50 }),
    "ERR_SCRIPT_EXECUTION_TIMEOUT",
    "inspecting a large object graph",
  );
}

// MIMEType and MIMEParams
{
  const { MIMEType, MIMEParams } = util;
  const mime = new MIMEType(' Text/HTML ; Charset="utf-8\\"x" ; a=b c;d;a=e;=f;g="h" i=j;k="\\');
  deepEq([mime.type, mime.subtype, mime.essence], ["text", "html", "text/html"], "the parts of a MIME type");
  deepEq([...mime.params], [["charset", 'utf-8"x'], ["a", "b c"], ["g", "h"], ["i", "j"], ["k", "\\"]], "the parameters");
  eq(String(mime), 'text/html;charset="utf-8\\"x";a="b c";g=h;i=j;k="\\\\"', "toString");
  eq(JSON.stringify({ mime }), JSON.stringify({ mime: String(mime) }), "toJSON");
  mime.type = "APPLICATION";
  mime.subtype = "Json";
  mime.params.delete("CHARSET");
  mime.params.set("A", "");
  eq(`${mime}`, 'application/json;a="";g=h;i=j;k="\\\\"', "changing a MIME type");
  deepEq([mime.params.get("G"), mime.params.get("x"), mime.params.has("g")], ["h", null, true], "get and has");
  deepEq([[...mime.params.keys()], [...mime.params.values()]], [["a", "g", "i", "k"], ["", "h", "j", "\\"]], "keys and values");
  eq(MIMEParams.prototype[Symbol.iterator], MIMEParams.prototype.entries, "the iterator is entries");
  const messages = [
    [() => new MIMEType("a\u00e9/b"), 'The MIME syntax for a type in "a\u00e9/b" is invalid at 1'],
    [() => new MIMEType("text"), 'The MIME syntax for a type in "text" is invalid'],
    [() => new MIMEType("a/;b=c"), 'The MIME syntax for a subtype in "a/;b=c" is invalid'],
    [() => (mime.type = ""), 'The MIME syntax for a type in "" is invalid'],
    [() => mime.params.set("a b", "c"), 'The MIME syntax for a parameter name in "a b" is invalid at 1'],
    [() => mime.params.set("a", "\u{1f600}"), 'The MIME syntax for a parameter value in "\u{1f600}" is invalid at 0'],
  ];
  for (const [fn, message] of messages) {
    eq(throws(fn, "ERR_INVALID_MIME_SYNTAX", message).message, message, "the message of a MIME error");
  }
  eq(MIMEType.parse("x"), null, "MIMEType.parse of an invalid type");
  eq(MIMEType.parse("a/b;c=d").params.get("c"), "d", "MIMEType.parse");
}

// parseEnv
{
  const source = `
# comment
A=1
export B = two # comment
C='single # quoted' ignored
D="a\\nb"
E=\`multi
line\`
F="open
G=
novalue
=nokey
A=3\r
H = last`;
  deepEq(util.parseEnv(source), { A: "3", B: "two", C: "single # quoted", D: "a\nb", E: "multi\nline", F: '"open', G: "", H: "last" }, "parseEnv");
  throws(() => util.parseEnv(), "ERR_INVALID_ARG_TYPE", "parseEnv without a string");
}

// System errors
{
  const errors = util.getSystemErrorMap();
  const [errno] = [...errors].find(([, [name]]) => name === "ENOENT");
  deepEq(errors.get(errno), ["ENOENT", "no such file or directory"], "an entry of getSystemErrorMap");
  deepEq(errors.get(-4095), ["EOF", "end of file"], "an error of libuv's own");
  eq(util.getSystemErrorName(-4095), "EOF", "getSystemErrorName of an error of libuv's own");
  eq(util.getSystemErrorMessage(errno), "no such file or directory", "getSystemErrorMessage");
  eq(util.getSystemErrorMessage(-9999), "Unknown system error -9999", "the message of an unknown error");
  throws(() => util.getSystemErrorMessage(1), "ERR_OUT_OF_RANGE", "a positive errno");
  const error = util._exceptionWithHostPort(errno, "connect", "::1", 80, "1.2.3.4:5");
  eq(error.message, "connect ENOENT ::1:80 - Local (1.2.3.4:5)", "_exceptionWithHostPort");
  deepEq({ ...error }, { errno, code: "ENOENT", syscall: "connect", address: "::1", port: 80 }, "its properties");
  eq(util._errnoException(errno, "open", "x").message, "open ENOENT x", "_errnoException");
  eq(util.convertProcessSignalToExitCode("SIGTERM"), 143, "convertProcessSignalToExitCode");
  throws(() => util.convertProcessSignalToExitCode("x"), "ERR_INVALID_ARG_VALUE", "an unknown signal");
}

// aborted, and the signals that could be transferred
{
  const controller = util.transferableAbortController();
  const aborted = util.aborted(controller.signal, {});
  controller.abort();
  await aborted;
  await util.aborted(AbortSignal.abort(), {});
  eq(util.transferableAbortSignal(controller.signal), controller.signal, "transferableAbortSignal");
  throws(() => util.transferableAbortSignal({}), "ERR_INVALID_ARG_TYPE", "transferableAbortSignal without a signal");
  for (const args of [[], [controller.signal], [{}, {}]]) {
    const code = await util.aborted(...args).catch((error) => error.code);
    eq(code, "ERR_INVALID_ARG_TYPE", "invalid arguments of aborted");
  }
}

// `[util.inspect.custom]` can be assigned on the instances of the web classes, whose prototypes
// have such a method.
for (const instance of [new Headers(), new Request("http://a/"), new Response(), new URL("http://a/"), new AbortController(), new EventTarget(), new Blob([])]) {
  instance[inspect.custom] = () => "replaced";
  eq(inspect(instance), "replaced", `the inspection of a ${instance.constructor.name}`);
}
