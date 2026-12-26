// `node:events`, with cases from Node's `test/parallel/test-event-emitter-*.js`.

import EventEmitter, { errorMonitor, getEventListeners, listenerCount, on, once } from "node:events";
import { AsyncLocalStorage } from "node:async_hooks";
import events from "events";
import { eq, deepEq, throws } from "./harness.mjs";

eq(events, EventEmitter, "the default export is EventEmitter");
eq(EventEmitter.EventEmitter, EventEmitter, "EventEmitter.EventEmitter");
eq(errorMonitor, EventEmitter.errorMonitor, "errorMonitor is mirrored");
eq(typeof errorMonitor, "symbol", "errorMonitor is a symbol");
eq(EventEmitter.defaultMaxListeners, 10, "defaultMaxListeners");
eq(once, EventEmitter.once, "named exports are properties of EventEmitter");

// Listeners run in order, with `this` the emitter, and `emit` reports whether any ran.
const e = new EventEmitter();
const calls = [];
e.on("a", function (x, y) {
  calls.push(["first", this === e, x, y]);
});
e.prependListener("a", () => calls.push(["prepended"]));
eq(e.emit("a", 1, 2), true, "emit with listeners");
eq(e.emit("b"), false, "emit without listeners");
deepEq(calls, [["prepended"], ["first", true, 1, 2]], "listener order and arguments");
eq(e.listenerCount("a"), 2, "listenerCount");
deepEq(e.eventNames(), ["a"], "eventNames");

// `once` listeners run once, and `listeners` unwraps them while `rawListeners` doesn't.
let onceCount = 0;
const onceListener = () => onceCount++;
e.once("o", onceListener);
eq(e.listeners("o")[0], onceListener, "listeners unwraps once");
eq(e.rawListeners("o")[0].listener, onceListener, "rawListeners keeps the wrapper");
e.emit("o");
e.emit("o");
eq(onceCount, 1, "once runs once");
eq(e.listenerCount("o"), 0, "once removes itself");

// `removeListener` removes by identity, also a `once` listener before it ran.
const removable = () => {
  throw new Error("removed listener ran");
};
e.on("r", removable);
e.once("r", removable);
e.off("r", removable);
e.removeListener("r", removable);
e.emit("r");
eq(e.listenerCount("r"), 0, "removeListener");

// `newListener` and `removeListener` events.
const seen = [];
const watched = new EventEmitter();
watched.on("newListener", (name) => seen.push(`new:${String(name)}`));
watched.on("removeListener", (name) => seen.push(`remove:${String(name)}`));
const listener = () => {};
watched.on("x", listener);
watched.removeListener("x", listener);
watched.removeAllListeners();
deepEq(seen, ["new:removeListener", "new:x", "remove:x", "remove:newListener"], "meta events");

// An `error` event without listeners throws, after `errorMonitor` listeners saw it.
const failing = new EventEmitter();
let monitored = null;
failing.on(errorMonitor, (error) => (monitored = error));
const boom = new Error("boom");
eq(throws(() => failing.emit("error", boom)), boom, "error events throw their error");
eq(monitored, boom, "errorMonitor listeners see the error");
throws(() => failing.emit("error", "text"), "ERR_UNHANDLED_ERROR", "non-errors are wrapped");
throws(() => failing.on("x", 42), "ERR_INVALID_ARG_TYPE", "listeners must be functions");

// ES5-style subclasses, and copying the prototype's methods onto another object (as Express does
// with its application function).
function Legacy() {
  EventEmitter.call(this);
  this.legacy = true;
}
Object.setPrototypeOf(Legacy.prototype, EventEmitter.prototype);
const legacy = new Legacy();
let legacyHeard = false;
legacy.on("ping", () => (legacyHeard = true));
legacy.emit("ping");
eq(legacyHeard, true, "EventEmitter.call(this) initializes a subclass instance");

class Modern extends EventEmitter {}
const modern = new Modern();
eq(modern instanceof EventEmitter, true, "class extends EventEmitter");
eq(modern.emit("x"), false, "a subclass instance emits");

const app = function () {};
for (const key of Object.getOwnPropertyNames(EventEmitter.prototype)) {
  if (key !== "constructor") app[key] = EventEmitter.prototype[key];
}
let appHeard = false;
app.on("mount", () => (appHeard = true));
app.emit("mount");
eq(appHeard, true, "the prototype's methods work on any object");

// Module-level functions.
eq(listenerCount(e, "a"), 2, "events.listenerCount");
eq(getEventListeners(e, "a").length, 2, "getEventListeners");
eq(e.setMaxListeners(1), e, "setMaxListeners returns the emitter");
eq(e.getMaxListeners(), 1, "getMaxListeners");

// `once` resolves with the event's arguments, rejects on `error`, and removes its listeners.
const waited = new EventEmitter();
const firing = once(waited, "ready");
waited.emit("ready", 1, 2);
deepEq(await firing, [1, 2], "once resolves with the arguments");
eq(waited.listenerCount("ready") + waited.listenerCount("error"), 0, "once removes its listeners");
const failingOnce = once(waited, "ready");
waited.emit("error", new Error("boom"));
eq(await failingOnce.catch((error) => error.message), "boom", "once rejects on error");
eq(waited.listenerCount("ready"), 0, "a rejected once removes its listener");
const target = new EventTarget();
const fromTarget = once(target, "ping");
target.dispatchEvent(new Event("ping"));
eq((await fromTarget)[0].type, "ping", "once works on an EventTarget");
const aborter = new AbortController();
const aborted = once(waited, "never", { signal: aborter.signal });
aborter.abort("why");
const abortError = await aborted.catch((error) => error);
eq(abortError.name, "AbortError", "an aborted once rejects with an AbortError");
eq(abortError.code, "ABORT_ERR", "AbortError code");
eq(abortError.cause, "why", "the abort reason is the cause");
eq((await once(waited, "x", "bad options").catch((error) => error)).code, "ERR_INVALID_ARG_TYPE", "once rejects on invalid options");

// `on` iterates the events' arguments, including ones emitted before `next()` is called.
const stream = new EventEmitter();
const iterator = on(stream, "data", { close: ["end"] });
stream.emit("data", "a");
stream.emit("data", "b", "c");
setTimeout(() => {
  stream.emit("data", "d");
  stream.emit("end");
}, 1);
const collected = [];
for await (const args of iterator) collected.push(args);
deepEq(collected, [["a"], ["b", "c"], ["d"]], "on yields each event's arguments until a close event");
eq(stream.listenerCount("data") + stream.listenerCount("end") + stream.listenerCount("error"), 0, "on removes its listeners");
eq(iterator[Symbol.asyncIterator](), iterator, "on returns an async iterator");

const failing2 = new EventEmitter();
const failingIterator = on(failing2, "data");
const nextFailure = failingIterator.next();
failing2.emit("error", new Error("iteration failure"));
eq(await nextFailure.catch((error) => error.message), "iteration failure", "an error rejects the pending next()");
deepEq(await failingIterator.next(), { value: undefined, done: true }, "the iterator is done after an error");

const returned = on(new EventEmitter(), "data");
const pendingNext = returned.next();
deepEq(await returned.return(), { value: undefined, done: true }, "return() is done");
deepEq(await pendingNext, { value: undefined, done: true }, "return() finishes pending next() calls");
throws(() => on(new EventEmitter(), "data").throw("not an error"), "ERR_INVALID_ARG_TYPE", "throw() takes an Error");

// `once` and `on` take symbol names, validate the water marks, and stop pausing after closing.
const symbolName = Symbol("s");
const symbolEmitter = new EventEmitter();
const symbolOnce = once(symbolEmitter, symbolName);
symbolEmitter.emit(symbolName, 1, 2);
deepEq(await symbolOnce, [1, 2], "once with a symbol name");
throws(() => on(new EventEmitter(), "d", { highWaterMark: "x" }), "ERR_INVALID_ARG_TYPE", "highWaterMark type");
throws(() => on(new EventEmitter(), "d", { highWaterMark: 0 }), "ERR_OUT_OF_RANGE", "highWaterMark range");
const flow = [];
const paused = new EventEmitter();
paused.pause = () => flow.push("paused");
paused.resume = () => flow.push("resumed");
const pausedIterator = on(paused, "d", { close: ["end"], highWaterMark: 2, lowWaterMark: 1 });
paused.emit("d", 1);
paused.emit("d", 2);
paused.emit("d", 3);
paused.emit("end");
for await (const value of pausedIterator) flow.push(value[0]);
deepEq(flow, ["paused", 1, 2, 3], "a closed iterator doesn't resume the emitter");

// Values from user code that aren't numbers.
eq(listenerCount({ listenerCount() { return "x"; } }, "a"), "x", "listenerCount returns the method's result");
const descriptor = Object.getOwnPropertyDescriptor(EventEmitter, "defaultMaxListeners");
eq(typeof descriptor.get + typeof descriptor.set + descriptor.enumerable + descriptor.configurable, "functionfunctiontruefalse", "defaultMaxListeners is an accessor");
throws(() => { EventEmitter.defaultMaxListeners = "x"; }, "ERR_INVALID_ARG_TYPE", "defaultMaxListeners takes numbers");
throws(() => { EventEmitter.defaultMaxListeners = NaN; }, "ERR_OUT_OF_RANGE", "defaultMaxListeners rejects NaN");
eq(events.getMaxListeners(new EventTarget()), 10, "the default limit of an EventTarget");
events.setMaxListeners(4);
eq(EventEmitter.defaultMaxListeners, 4, "setMaxListeners sets the default");
EventEmitter.defaultMaxListeners = 10;
const stringLimit = new EventEmitter();
stringLimit._maxListeners = "abc";
eq(stringLimit.getMaxListeners(), "abc", "getMaxListeners returns _maxListeners as it is");
stringLimit.on("a", () => {});
stringLimit.on("a", () => {});
eq(stringLimit.listenerCount("a"), 2, "a limit that isn't a number");

// `getEventListeners` and `listenerCount` read an `EventTarget`'s listeners, and reject objects
// that are neither an emitter nor a target.
const listedTarget = new EventTarget();
const targetListener = () => {};
listedTarget.addEventListener("t", targetListener);
listedTarget.addEventListener("t", () => {}, { once: true });
deepEq(getEventListeners(listedTarget, "t").length, 2, "getEventListeners of an EventTarget");
eq(getEventListeners(listedTarget, "t")[0], targetListener, "getEventListeners returns the listeners");
deepEq(getEventListeners(listedTarget, "none"), [], "getEventListeners of an event without listeners");
eq(listenerCount(listedTarget, "t"), 2, "listenerCount of an EventTarget");
throws(() => listenerCount({}, "x"), "ERR_INVALID_ARG_TYPE", "listenerCount of a plain object");
throws(() => listenerCount([], "x"), "ERR_INVALID_ARG_TYPE", "listenerCount of an array");
throws(() => on(new EventEmitter(), "x", []), "ERR_INVALID_ARG_TYPE", "on rejects array options");
for (const options of [[], () => {}]) {
  const rejection = await once(new EventEmitter(), "x", options).then(() => "resolved", (error) => error.code);
  eq(rejection, "ERR_INVALID_ARG_TYPE", "once rejects options that aren't plain objects");
}

// The `once` wrapper is named `wrapper`, and `emit` has one declared parameter.
const wrapped = new EventEmitter();
wrapped.once("w", () => {});
eq(wrapped.rawListeners("w")[0].name, "wrapper", "the name of a once wrapper");
eq(EventEmitter.prototype.emit.length, 1, "emit.length");

// `eventNames` skips the `undefined` entries `removeListener` leaves on an emitter in shape mode.
const shaped = Object.create(EventEmitter.prototype);
shaped._events = { __proto__: null };
EventEmitter.call(shaped);
const shapedListener = () => {};
shaped.on("a", shapedListener);
shaped.on("b", shapedListener);
shaped.removeListener("a", shapedListener);
deepEq(shaped.eventNames(), ["b"], "eventNames in shape mode");

// `once` and `on` reject an emitter that is neither an `EventEmitter` nor an `EventTarget`.
for (const emitter of [5, {}]) {
  const message = await once(emitter, "x").then(() => "resolved", (error) => error.message);
  eq(message.startsWith('The "emitter" argument must be an instance of EventEmitter.'), true, "once with a non-emitter");
  let thrown = "returned";
  try {
    on(emitter, "x");
  } catch (error) {
    thrown = error.message;
  }
  eq(thrown.startsWith('The "emitter" argument must be an instance of EventEmitter.'), true, "on with a non-emitter");
}

// `listenerCount(name, listener)` treats `null` as no listener, and matches `once` wrappers by
// themselves as well as by the listener they wrap.
{
  const counted = new EventEmitter();
  const listener = () => {};
  counted.on("x", listener);
  eq(counted.listenerCount("x", null), 1, "listenerCount with a null listener");
  counted.once("x", listener);
  eq(counted.listenerCount("x", null), 2, "listenerCount with a null listener and two listeners");
  eq(counted.listenerCount("x", listener), 2, "listenerCount matches once wrappers");
  const wrapper = counted.rawListeners("x")[1];
  eq(counted.listenerCount("x", wrapper), 1, "listenerCount matches a wrapper itself");
}

// A `listener` property that is `null` isn't reported in place of the listener.
{
  const emitter = new EventEmitter();
  const listener = () => {};
  listener.listener = null;
  let reported;
  emitter.on("newListener", (name, added) => (reported = added));
  emitter.on("y", listener);
  eq(reported, listener, "newListener reports a listener whose listener property is null");
}

// An `AbortSignal` starts with a listener limit of 0.
eq(EventEmitter.getMaxListeners(new AbortController().signal), 0, "getMaxListeners of an AbortSignal");

// With `captureRejections` and no `error` listener, a rejected async listener's reason is thrown by
// the `error` emit and reaches `uncaughtException`.
{
  const emitter = new EventEmitter({ captureRejections: true });
  emitter.on("x", async () => {
    throw new Error("boom");
  });
  const caught = new Promise((resolve) => process.once("uncaughtException", resolve));
  emitter.emit("x");
  eq((await caught).message, "boom", "captureRejections without an error listener");
}

// An `EventTarget` warns once when it gets more listeners for a type than its limit, which it takes
// from `defaultMaxListeners` when it is created.
{
  const warnings = [];
  const onWarning = (warning) => warnings.push(warning);
  process.on("warning", onWarning);
  const before = new EventTarget();
  events.setMaxListeners(2);
  const target = new EventTarget();
  for (let i = 0; i < 4; i++) target.addEventListener("foo", () => {});
  for (let i = 0; i < 3; i++) before.addEventListener("foo", () => {});
  const { port1 } = new MessageChannel();
  events.setMaxListeners(1, port1);
  port1.addEventListener("foo", () => {});
  port1.addEventListener("foo", () => {});
  port1.close();
  const signal = new AbortController().signal;
  for (let i = 0; i < 3; i++) signal.addEventListener("foo", () => {});
  events.setMaxListeners(1, signal);
  eq(events.getMaxListeners(signal), 1, "getMaxListeners after setMaxListeners on a signal");
  signal.addEventListener("foo", () => {});
  EventEmitter.defaultMaxListeners = 10;
  await new Promise((resolve) => setImmediate(resolve));
  process.off("warning", onWarning);
  deepEq(
    warnings.map((warning) => [warning.name, warning.message, warning.type, warning.count]),
    [
      ["MaxListenersExceededWarning", "Possible EventTarget memory leak detected. 3 foo listeners added to EventTarget. MaxListeners is 2. Use events.setMaxListeners() to increase limit", "foo", 3],
      ["MaxListenersExceededWarning", "Possible EventTarget memory leak detected. 2 foo listeners added to [MessagePort [EventTarget]]. MaxListeners is 1. Use events.setMaxListeners() to increase limit", "foo", 2],
      ["MaxListenersExceededWarning", "Possible EventTarget memory leak detected. 4 foo listeners added to [AbortSignal]. MaxListeners is 1. Use events.setMaxListeners() to increase limit", "foo", 4],
    ],
    "EventTarget listener warnings",
  );
  eq(warnings[0].target, target, "the warning's target");
}

// `eventNames` reads the events unless the count is 0. Removing a listener that the emitter was
// created with, but never counted, makes the count negative.
{
  const uncounted = Object.create(EventEmitter.prototype);
  uncounted._events = { __proto__: null, a() {}, b() {} };
  EventEmitter.call(uncounted);
  uncounted.removeListener("a", uncounted._events.a);
  eq(uncounted._eventsCount, -1, "the count of an uncounted listener");
  deepEq(uncounted.eventNames(), ["b"], "eventNames with a negative count");
}

// A `once` listener runs once if `removeListener` emits the event again.
{
  class Reentrant extends EventEmitter {
    depth = 0;
    removeListener(name, listener) {
      if (++this.depth < 4) this.emit("x");
      return super.removeListener(name, listener);
    }
  }
  const reentrant = new Reentrant();
  let count = 0;
  reentrant.once("x", () => count++);
  reentrant.emit("x");
  eq(count, 1, "once with a removeListener that emits");
}

// `on` pauses the emitter once if `pause` emits further events.
{
  const buffering = new EventEmitter();
  let pauses = 0;
  buffering.pause = () => {
    if (++pauses < 10) buffering.emit("x", "buffered");
  };
  buffering.resume = () => {};
  const iterator = on(buffering, "x", { highWaterMark: 1 });
  buffering.emit("x", 1);
  buffering.emit("x", 2);
  eq(pauses, 1, "pause calls");
  await iterator.return();
}

// A proxy whose prototype chain is endless isn't an `EventTarget`.
{
  const endless = new Proxy({}, { getPrototypeOf: () => endless });
  throws(() => getEventListeners(endless, "x"), "ERR_INVALID_ARG_TYPE", "getEventListeners of an endless chain");
  deepEq(getEventListeners(new Proxy(new EventTarget(), {}), "x"), [], "getEventListeners of a proxied EventTarget");
}

// The `MaxListenersExceededWarning` of an emitter describes the emitter as `util.inspect` does.
{
  const warnings = [];
  const onWarning = (warning) => warnings.push(warning.message);
  process.on("warning", onWarning);
  class Leaky extends EventEmitter {}
  const symbolNamed = new EventEmitter();
  symbolNamed.constructor = { name: Symbol("s") };
  function app() {}
  Object.setPrototypeOf(app, EventEmitter.prototype);
  for (const emitter of [new Leaky(), symbolNamed, app]) {
    emitter.setMaxListeners(1);
    emitter.on("x", () => {}).on("x", () => {});
  }
  await new Promise((resolve) => setImmediate(resolve));
  process.off("warning", onWarning);
  deepEq(
    warnings,
    ["[Leaky]", "[EventEmitter]", "[EventEmitter]"].map(
      (shown) => `Possible EventEmitter memory leak detected. 2 x listeners added to ${shown}. MaxListeners is 1. Use emitter.setMaxListeners() to increase limit`,
    ),
    "EventEmitter listener warnings",
  );
}

// `on` removes its listeners in reverse order, and its iterator has the water mark data.
{
  const emitter = new EventEmitter();
  const removed = [];
  const iterator = on(emitter, "x", { close: ["c1", "c2"], highWaterMark: 2, lowWaterMark: 1 });
  emitter.on("removeListener", (name) => removed.push(name));
  emitter.pause = emitter.resume = () => {};
  const data = iterator[Symbol.for("nodejs.watermarkData")];
  deepEq(data, { size: 0, low: 1, high: 2, isPaused: false }, "water mark data");
  for (let i = 0; i < 3; i++) emitter.emit("x", i);
  deepEq(data, { size: 3, low: 1, high: 2, isPaused: true }, "water mark data of a paused emitter");
  await iterator.return();
  deepEq(removed, ["c2", "c1", "error", "x"], "removal order");
}

// `emit` throws at the first element of a listener array that isn't callable, whatever the array's
// length.
{
  const emitter = new EventEmitter();
  let calls = 0;
  emitter.on("x", () => calls++);
  emitter.on("x", () => calls++);
  emitter._events.x.length = 2 ** 32 - 1;
  throws(() => emitter.emit("x"), TypeError, "a sparse listener array");
  eq(calls, 2, "the listeners before the hole run");
}

// `once` and `on` end when their signal aborts, and `once` resolves with the event of an
// `EventTarget`, if an earlier listener calls `stopImmediatePropagation`. Other listeners don't
// run.
{
  const controller = new AbortController();
  const { signal } = controller;
  signal.addEventListener("abort", (event) => event.stopImmediatePropagation());
  let later = 0;
  signal.addEventListener("abort", () => later++);
  const waiting = once(new EventEmitter(), "x", { signal });
  const next = on(new EventEmitter(), "x", { signal }).next();
  controller.abort();
  eq((await waiting.catch((error) => error)).name, "AbortError", "once with a stopped abort event");
  eq((await next.catch((error) => error)).name, "AbortError", "on with a stopped abort event");
  eq(later, 0, "other abort listeners");
  const target = new EventTarget();
  target.addEventListener("x", (event) => event.stopImmediatePropagation());
  const stopped = once(target, "x");
  target.dispatchEvent(new Event("x"));
  eq((await stopped)[0].type, "x", "once with a stopped event of an EventTarget");
}

// `addAbortListener` runs its listener despite `stopImmediatePropagation`, and removes it when
// disposed.
{
  const { addAbortListener } = await import("node:events");
  const controller = new AbortController();
  const calls = [];
  controller.signal.addEventListener("abort", (event) => event.stopImmediatePropagation());
  addAbortListener(controller.signal, (event) => calls.push(event.type));
  addAbortListener(controller.signal, () => calls.push("disposed"))[Symbol.dispose]();
  controller.abort();
  deepEq(calls, ["abort"], "addAbortListener");
  addAbortListener(controller.signal, (...args) => calls.push(args.length))[Symbol.dispose]();
  deepEq(calls, ["abort"], "a listener of an aborted signal runs later");
  await null;
  await null;
  deepEq(calls, ["abort", 0], "a listener of an aborted signal");
  throws(() => addAbortListener(undefined, () => {}), "ERR_INVALID_ARG_TYPE", "addAbortListener without a signal");
  throws(() => addAbortListener(controller.signal), "ERR_INVALID_ARG_TYPE", "addAbortListener without a listener");
}

// An `EventEmitterAsyncResource` calls its listeners in the async context it was created in.
{
  const { EventEmitterAsyncResource } = events;
  const storage = new AsyncLocalStorage();
  const emitter = storage.run("created", () => new EventEmitterAsyncResource({ name: "Test" }));
  const calls = [];
  emitter.on("event", function (...args) {
    calls.push(storage.getStore(), this === emitter, ...args);
    return storage.getStore();
  });
  eq(storage.run("emitted", () => emitter.emit("event", 1, 2)), true, "emit returns whether there are listeners");
  deepEq(calls, ["created", true, 1, 2], "the listener's store, `this` and arguments");
  eq(emitter.emit("other"), false, "emit without listeners");
  eq(emitter.asyncResource.eventEmitter, emitter, "asyncResource.eventEmitter");
  deepEq([typeof emitter.asyncId, typeof emitter.triggerAsyncId, emitter.emitDestroy()], ["number", "number", undefined]);
  throws(() => new EventEmitterAsyncResource(), "ERR_INVALID_ARG_TYPE", "a missing name");
  class Named extends EventEmitterAsyncResource {}
  eq(new Named() instanceof EventEmitter, true, "a subclass needs no name");
  throws(() => Reflect.get(EventEmitterAsyncResource.prototype, "asyncId", {}), TypeError, "another receiver");
}

// `EventEmitter.captureRejections` is the default of the option.
{
  throws(() => (EventEmitter.captureRejections = 1), "ERR_INVALID_ARG_TYPE", "a number as captureRejections");
  const rejected = (options) =>
    new Promise((resolve) => {
      const emitter = new EventEmitter(options).on("error", (error) => resolve(error.message));
      emitter.on("event", async () => {
        throw new Error("rejected");
      });
      emitter.emit("event");
    });
  EventEmitter.captureRejections = true;
  eq(EventEmitter.captureRejections, true, "captureRejections");
  eq(await rejected(), "rejected", "the default of captureRejections");
  EventEmitter.captureRejections = false;
  eq(await rejected({ captureRejections: true }), "rejected", "the option captureRejections");
}
