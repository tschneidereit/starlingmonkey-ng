// Weak `EventTarget` listeners, which the `kWeakHandler` option of `internal/event_target` adds.
// Needs `--expose-gc` and `--expose-internals`.

import { getEventListeners } from "node:events";
import eventTarget from "internal/event_target";
import { eq, throws } from "./harness.mjs";

const { kWeakHandler } = eventTarget;

const tick = () => new Promise((resolve) => setTimeout(resolve, 10));
const collect = async () => {
  await tick();
  gc();
  await tick();
};

let calls = 0;
const addCounting = (target, retainer) =>
  target.addEventListener("foo", () => calls++, { [kWeakHandler]: retainer });

// A retainer keeps the callback of a weak listener alive.
const target = new EventTarget();
let retainer = {};
addCounting(target, retainer);
await collect();
target.dispatchEvent(new Event("foo"));
eq(calls, 1, "a retained weak listener is called");
eq(getEventListeners(target, "foo").length, 1, "a retained weak listener is listed");

// Without its retainer, the callback is collected and the listener removed.
retainer = null;
await collect();
target.dispatchEvent(new Event("foo"));
eq(calls, 1, "a collected weak listener isn't called");
eq(getEventListeners(target, "foo").length, 0, "a collected weak listener isn't listed");

// A weak listener is found by its callback, like any other listener.
const listener = () => calls++;
target.addEventListener("foo", listener, { [kWeakHandler]: target });
target.addEventListener("foo", listener);
eq(getEventListeners(target, "foo").length, 1, "a strong duplicate of a weak listener isn't added");
target.removeEventListener("foo", listener);
target.dispatchEvent(new Event("foo"));
eq(calls, 1, "a removed weak listener isn't called");

// The listener limit counts only weak listeners whose callback is alive.
const limited = new EventTarget();
const warnings = [];
process.on("warning", (warning) => warnings.push(warning));
(await import("node:events")).setMaxListeners(1, limited);
for (let i = 0; i < 3; i++) {
  limited.addEventListener("foo", () => {}, { [kWeakHandler]: {} });
  await collect();
}
await tick();
eq(warnings.length, 0, "collected weak listeners don't count towards the limit");

throws(
  () => target.addEventListener("foo", () => {}, { [kWeakHandler]: 1 }),
  TypeError,
  "a retainer that isn't an object",
);
eq(getEventListeners(target, "foo").length, 0, "a listener with an invalid retainer isn't added");
