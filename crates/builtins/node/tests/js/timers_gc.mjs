// The realm holds the `Timeout`s that were converted to their IDs weakly, and the event loop keeps
// queued ones alive. Needs `--expose-gc`.

import { eq } from "./harness.mjs";

const tick = () => new Promise((resolve) => setTimeout(resolve, 10));
const { constructor: Timeout } = setTimeout(() => {}, 1);

// `new Timeout` doesn't queue the timer.
const convertUnqueued = () => {
  const timer = new Timeout(() => {}, 60_000, undefined, false, true);
  return { id: +timer, ref: new WeakRef(timer) };
};
const unqueued = Array.from({ length: 200 }, convertUnqueued);

let queuedRan = false;
const queuedId = +setTimeout(() => (queuedRan = true), 60_000);
const queuedDue = new Promise((resolve) => +setTimeout(resolve, 30));

await tick();
gc();
await tick();

eq(unqueued.filter(({ ref }) => ref.deref() !== undefined).length, 0, "converted timeouts that aren't queued are collected");
clearTimeout(unqueued[0].id);

// Converting more timeouts removes the entries of the collected ones and keeps the queued one's.
for (let i = 0; i < 200; i++) convertUnqueued();
await queuedDue;
// The script would run for a minute if this didn't clear the timeout.
clearTimeout(queuedId);
eq(queuedRan, false, "a queued timeout is cleared by its ID after a collection");
