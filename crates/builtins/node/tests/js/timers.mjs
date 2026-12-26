// Node's timer globals, `node:timers` and `node:timers/promises`.

import timers, { setTimeout as setTimeoutExport, setImmediate as setImmediateExport } from "node:timers";
import { setTimeout as sleep, setInterval as every, setImmediate as immediate, scheduler } from "node:timers/promises";
import { deepEq, eq, throws } from "./harness.mjs";

eq(setTimeoutExport, setTimeout, "node:timers' setTimeout is the global");
eq(setImmediateExport, setImmediate, "setImmediate export");
eq(timers.promises.setTimeout, sleep, "timers.promises");

const timeout = setTimeout(() => {
  throw new Error("cleared timeout ran");
}, 10);
eq(typeof timeout, "object", "setTimeout returns a Timeout");
eq(timeout.unref(), timeout, "unref returns the timeout");
eq(timeout.hasRef(), false, "hasRef after unref");
eq(timeout.ref().hasRef(), true, "hasRef after ref");
eq(typeof +timeout, "number", "Timeouts convert to their ID");
clearTimeout(timeout);
throws(() => setTimeout("not a function"), "ERR_INVALID_ARG_TYPE", "setTimeout validates");

const order = [];
await new Promise((resolve) => {
  setTimeout((a, b) => order.push(`timeout ${a}${b}`), 1, "x", "y");
  setImmediate((v) => order.push(`immediate ${v}`), "i");
  const interval = setInterval(() => {
    order.push("interval");
    if (order.filter((entry) => entry === "interval").length === 2) {
      clearInterval(interval);
      resolve();
    }
  }, 5);
});
eq(order.includes("timeout xy") && order.includes("immediate i"), true, "callbacks get their arguments");

// An interval's next run is due one interval after its previous run started, so after a first run
// that takes longer than the interval, the second run comes before a timeout the first run set
// for later than the interval.
const runs = [];
await new Promise((resolve) => {
  const slow = setInterval(() => {
    runs.push("interval");
    if (runs.length === 1) {
      setTimeout(() => {
        runs.push("timeout");
        clearInterval(slow);
        resolve();
      }, 50);
      const end = performance.now() + 60;
      while (performance.now() < end);
    }
  }, 40);
});
eq(runs.slice(0, 3).join(), "interval,interval,timeout", "an interval whose run takes longer than the interval");

let cleared = true;
const immediateHandle = setImmediate(() => (cleared = false));
clearImmediate(immediateHandle);
await new Promise((resolve) => setTimeout(resolve, 5));
eq(cleared, true, "clearImmediate");

let refreshed = 0;
const refreshable = setTimeout(() => refreshed++, 5);
eq(refreshable.refresh(), refreshable, "refresh returns the timeout");
await new Promise((resolve) => setTimeout(resolve, 20));
eq(refreshed, 1, "a refreshed timeout runs once");

eq(await sleep(1, "value"), "value", "timers/promises setTimeout");
eq(await immediate("now"), "now", "timers/promises setImmediate");
eq(await scheduler.wait(1), undefined, "scheduler.wait");
await scheduler.yield();
throws(() => new scheduler.constructor(), "ERR_ILLEGAL_CONSTRUCTOR", "the Scheduler constructor");
throws(() => scheduler.yield.call({}), "ERR_INVALID_THIS", "scheduler.yield on another object");
throws(() => scheduler.wait.call({}, 10), "ERR_INVALID_THIS", "scheduler.wait on another object");

let unreferencedRan = false;
setTimeout(() => (unreferencedRan = true), 1).unref();
await new Promise((resolve) => setTimeout(resolve, 20));
eq(unreferencedRan, true, "unreferenced timers run while other work keeps the loop running");

// Callbacks get the timer as `this`, `refresh()` keeps the ID, and cleared timers stay cleared.
await new Promise((resolve) => {
  const timer = setTimeout(function () {
    eq(this, timer, "timer callbacks get the timer as this");
    resolve();
  }, 1);
});
let clearedRan = false;
const clearedTimer = setTimeout(() => (clearedRan = true), 1);
clearTimeout(clearedTimer);
clearedTimer.refresh();
const closedTimer = setTimeout(() => (clearedRan = true), 1);
closedTimer.close().refresh();
const refreshedTimer = setTimeout(() => (clearedRan = true), 1);
const refreshedId = +refreshedTimer;
eq(+refreshedTimer.refresh(), refreshedId, "refresh keeps the ID");
clearTimeout(refreshedId);
{
  using disposed = setTimeout(() => (clearedRan = true), 1);
}
await new Promise((resolve) => setTimeout(resolve, 10));
eq(clearedRan, false, "refresh doesn't restart a cleared timer");
throws(() => setTimeout(() => {}, Symbol()), TypeError, "setTimeout converts the delay");

// `clearTimeout` and `clearInterval` clear by ID only the `Timeout`s that were converted to their
// IDs, and accept a string ID only in its canonical form.
{
  const ran = [];
  const idOf = (timer) =>
    timer[Object.getOwnPropertySymbols(timer).find((symbol) => String(symbol) === "Symbol(asyncId)")];
  const unconverted = setTimeout(() => ran.push("unconverted"), 1);
  clearTimeout(idOf(unconverted));
  const pending = setImmediate(() => ran.push("immediate"));
  clearInterval(idOf(pending));
  const leadingZero = setTimeout(() => ran.push("leading zero"), 1);
  clearTimeout(`0${+leadingZero}`);
  const byString = setTimeout(() => ran.push("by string"), 1);
  clearTimeout(String(+byString));
  const byNumber = setInterval(() => ran.push("by number"), 1);
  clearInterval(+byNumber);
  await new Promise((resolve) => setTimeout(resolve, 10));
  eq(ran.sort().join(), "immediate,leading zero,unconverted", "clearing timers by ID");
  eq(byNumber._destroyed, true, "clearing a timeout by its ID destroys it");
}
const abort = new AbortController();
const aborted = sleep(60_000, "v", { signal: abort.signal });
abort.abort("why");
eq(await aborted.catch((error) => `${error.name} ${error.cause}`), "AbortError why", "abort rejects");
eq(await sleep(1, "v", { signal: 1 }).catch((error) => error.code), "ERR_INVALID_ARG_TYPE", "signal validation");

// An abort rejects a wait even if an earlier listener stops the event's propagation.
{
  const controller = new AbortController();
  controller.signal.addEventListener("abort", (event) => event.stopImmediatePropagation());
  const waits = [sleep(50, "v", { signal: controller.signal }), immediate("v", { signal: controller.signal })];
  controller.abort();
  for (const wait of waits) {
    eq(await wait.catch((error) => error.name), "AbortError", "an abort whose propagation is stopped");
  }
}

// A signal that isn't an `AbortSignal` gets an event listener, which is removed after the wait.
{
  const calls = [];
  const signal = {
    aborted: false,
    addEventListener: (type) => calls.push(`add ${type}`),
    removeEventListener: (type) => calls.push(`remove ${type}`),
  };
  eq(await sleep(1, "v", { signal }), "v", "a wait with another signal object");
  await sleep(1);
  eq(calls.join(), "add abort,remove abort", "the listener of another signal object");
}

// A timeout refreshed by its own callback runs again until it is cleared.
for (const byId of [false, true]) {
  const what = byId ? "by ID" : "by object";
  let count = 0;
  const timer = setTimeout(() => {
    count++;
    timer.refresh();
  }, 1);
  const handle = byId ? +timer : timer;
  while (count < 2) await sleep(1);
  eq(timer._destroyed, false, `a timeout refreshed by its callback isn't destroyed, ${what}`);
  eq(timer._idleNext !== null, true, `a timeout refreshed by its callback is queued, ${what}`);
  clearTimeout(handle);
  const before = count;
  eq(timer._destroyed, true, `clearing destroys the refreshed timeout, ${what}`);
  await sleep(20);
  eq(count, before, `the refreshed timeout doesn't run after clearing it, ${what}`);
}

// A timer without a callback is destroyed when it is due.
{
  const emptied = setTimeout(() => {}, 1);
  emptied._onTimeout = null;
  const emptiedInterval = setInterval(() => {}, 1);
  emptiedInterval._onTimeout = null;
  const fired = setTimeout(() => {}, 1);
  await sleep(10);
  eq(emptied._destroyed, true, "a timeout without a callback");
  eq(emptiedInterval._destroyed, true, "an interval without a callback");
  clearTimeout(fired);
  fired.refresh();
  eq(fired._destroyed, false, "refreshing a timeout that was cleared after it fired");
  await sleep(10);
  eq(fired._destroyed, true, "a refreshed timeout without a callback");
}

// The script finishes with these pending: unreferenced timers don't keep the loop running.
setInterval(() => {}, 1).unref();
const refreshedUnref = setTimeout(() => {
  throw new Error("unreferenced timeout kept the loop running");
}, 60_000).unref();
eq(refreshedUnref.refresh().hasRef(), false, "refresh keeps a timer unreferenced");
setImmediate(() => {}).unref();

// A fired immediate is unreferenced and drops its callback, and refreshing a fired timeout gives it
// a new async ID.
{
  const fired = setImmediate(() => {});
  await new Promise((resolve) => setTimeout(resolve, 5));
  eq(fired.hasRef(), false, "a fired immediate is unreferenced");
  eq(fired._onImmediate, undefined, "a fired immediate drops its callback");
  const timeout = setTimeout(() => {}, 1);
  const asyncId = Object.getOwnPropertySymbols(timeout).find((symbol) => String(symbol) === "Symbol(asyncId)");
  const before = timeout[asyncId];
  await new Promise((resolve) => setTimeout(resolve, 5));
  timeout.refresh();
  eq(timeout[asyncId] !== before, true, "refreshing a fired timeout gives it a new async ID");
  clearTimeout(timeout);
}

// `setInterval` of `node:timers/promises` yields each time the timer runs, also for the runs while
// the loop's body ran, until the loop is left.
{
  let count = 0;
  for await (const value of every(1, "value")) {
    eq(value, "value", "the value of an interval");
    if (count === 1) await sleep(20);
    if (++count === 4) break;
  }
  eq(count, 4, "the runs of an interval");

  const controller = new AbortController();
  const iterator = every(1, 0, { signal: controller.signal });
  await iterator.next();
  const pending = iterator.next().then(() => iterator.next()).then(() => every(1000000, 0, { signal: controller.signal }).next());
  setTimeout(() => controller.abort("reason"), 10);
  const error = await pending.catch((error) => error);
  deepEq([error.name, error.code, error.cause], ["AbortError", "ABORT_ERR", "reason"], "an aborted interval");
  deepEq(await every(1).return("x"), { value: "x", done: true }, "return() before the first next()");
  for (const [args, code] of [
    [["1"], "ERR_INVALID_ARG_TYPE"],
    [[1, 0, null], "ERR_INVALID_ARG_TYPE"],
    [[1, 0, { ref: 1 }], "ERR_INVALID_ARG_TYPE"],
    [[1, 0, { signal: AbortSignal.abort() }], "ABORT_ERR"],
  ]) {
    eq(await every(...args).next().catch((error) => error.code), code, "invalid arguments of setInterval");
  }
}
