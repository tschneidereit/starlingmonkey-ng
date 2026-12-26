// Exceptions of `EventTarget` listeners, which Node.js rethrows in `process.nextTick`.

import { deepEq, eq } from "./harness.mjs";

const nextTurn = () => new Promise((resolve) => setImmediate(resolve));

// The exception reaches `uncaughtException` after the dispatch, whose other listeners still run.
// The assertions run without the `uncaughtException` listener, which would catch their errors.
{
  const log = [];
  const onUncaught = (error, origin) => log.push(`${origin} ${error.message}`);
  process.on("uncaughtException", onUncaught);
  const target = new EventTarget();
  target.addEventListener("x", () => {
    log.push("first");
    throw new Error("boom");
  });
  target.addEventListener("x", () => log.push("second"));
  const result = target.dispatchEvent(new Event("x"));
  log.push("dispatched");
  await nextTurn();
  process.off("uncaughtException", onUncaught);
  eq(result, true, "dispatchEvent with a throwing listener");
  deepEq(log, ["first", "second", "dispatched", "uncaughtException boom"], "dispatchEvent");
}

// The same applies to an event that the runtime dispatches.
{
  const messages = [];
  const onUncaught = (error) => messages.push(error.message);
  process.on("uncaughtException", onUncaught);
  const { port1, port2 } = new MessageChannel();
  port1.onmessage = () => {
    port1.close();
    throw new Error("from a message");
  };
  port2.postMessage(1);
  for (let i = 0; i < 100 && messages.length === 0; i++) await nextTurn();
  process.off("uncaughtException", onUncaught);
  deepEq(messages, ["from a message"], "the exception of a message listener");
}

// The methods of `EventTarget` and `AbortSignal` accept a `Proxy` as `this`. Those of `URL` don't.
{
  const target = new Proxy(new (class extends EventTarget {})(), {});
  let calls = 0;
  target.addEventListener("event", () => calls++);
  target.dispatchEvent(new Event("event"));
  eq(calls, 1, "an event dispatched to a proxy");
  const signal = new Proxy(new Proxy(AbortSignal.abort("reason"), {}), {});
  deepEq([signal.aborted, signal.reason], [true, "reason"], "a proxied proxy of a signal");
  for (const invalid of [new Proxy({}, {}), new Proxy(new URL("http://a/"), {})]) {
    let error;
    try {
      EventTarget.prototype.addEventListener.call(invalid, "event", () => {});
    } catch (e) {
      error = e;
    }
    eq(error?.code, "ERR_INVALID_THIS", "a proxy of another object");
  }
  let error;
  try {
    new Proxy(new URL("http://a/"), {}).href;
  } catch (e) {
    error = e;
  }
  eq(error instanceof TypeError, true, "a proxied URL");
}
