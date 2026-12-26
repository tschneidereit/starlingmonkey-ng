// `MessagePort` and `BroadcastChannel` as Node.js's `node:worker_threads` has them: when a port
// keeps the event loop alive, and which messages a closed port delivers.

import { deepEq, eq, throws } from "./harness.mjs";

const immediate = () => new Promise((resolve) => setImmediate(resolve));

// A `once` listener is removed before it is called, after which the port no longer keeps the
// event loop alive.
{
  const { port1, port2 } = new MessageChannel();
  const refs = [];
  const received = new Promise((resolve) => {
    const listener = () => {
      refs.push(port1.hasRef());
      resolve();
    };
    port1.addEventListener("message", listener, { once: true });
  });
  refs.push(port1.hasRef());
  port2.postMessage(1);
  await received;
  refs.push(port1.hasRef());
  deepEq(refs, [true, false, false], "hasRef before, during and after a once listener");
}

// An `AbortSignal` that removes the last `message` listener releases the port.
{
  const { port1 } = new MessageChannel();
  const controller = new AbortController();
  port1.addEventListener("message", () => {}, { signal: controller.signal });
  const before = port1.hasRef();
  controller.abort();
  deepEq([before, port1.hasRef()], [true, false], "hasRef before and after the abort");
}

// Removing one of two `message` listeners doesn't release the port.
{
  const { port1 } = new MessageChannel();
  const listener = () => {};
  port1.addEventListener("message", listener);
  port1.addEventListener("message", () => {});
  port1.removeEventListener("message", listener);
  eq(port1.hasRef(), true, "hasRef with a listener left");
  port1.close();
}

// Closing a port drops its queued messages, unless a listener closes it while they are delivered.
{
  const { port1, port2 } = new MessageChannel();
  const closed = new MessageChannel();
  const received = [];
  closed.port1.onmessage = (event) => received.push(`closed ${event.data}`);
  closed.port2.postMessage(0);
  closed.port1.close();
  port1.onmessage = (event) => {
    received.push(event.data);
    port1.close();
  };
  for (const message of [1, 2, 3]) port2.postMessage(message);
  for (let i = 0; i < 100 && received.length < 3; i++) await immediate();
  deepEq(received, [1, 2, 3], "messages delivered around close()");
}

// The methods that the web platform's interfaces don't have.
{
  const { port1 } = new MessageChannel();
  port1.onmessage = () => {};
  port1.unref();
  eq(port1.hasRef(), false, "hasRef after unref");
  port1.ref();
  eq(port1.hasRef(), true, "hasRef after ref");
  port1.close();
  const channel = new BroadcastChannel("messaging.mjs");
  channel.unref();
  channel.ref();
  channel.close();
}

// `markAsUncloneable` makes cloning an object fail, but not an array or a buffer.
{
  const { markAsUncloneable } = await import("node:worker_threads");
  const object = {};
  markAsUncloneable(object);
  throws(() => structuredClone(object), DOMException, "an uncloneable object");
  markAsUncloneable(5);
  const array = [1];
  markAsUncloneable(array);
  eq(structuredClone(array)[0], 1, "arrays can still be cloned");
}
