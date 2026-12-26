// `node:stream`'s `pipeline` with iterables and function stages, and streams whose callbacks write
// again, run concurrently or fail.

import { EventEmitter, getEventListeners } from "node:events";
import { Readable, Stream, Transform, Writable, pipeline } from "node:stream";
import { pipeline as pipelinePromise } from "node:stream/promises";
import { eq, deepEq, once, within } from "./harness.mjs";

const rejection = (promise, what) =>
  within(promise.then(() => new Error(`${what} fulfilled`), (error) => error), what);
const discard = (options) => new Writable({ write(chunk, encoding, callback) { callback(); }, ...options });

/** An endless generator, and whether its `finally` block ran. */
function endless() {
  const state = { closed: false };
  state.values = (async function* () {
    try {
      while (true) yield "row";
    } finally {
      state.closed = true;
    }
  })();
  return state;
}

// A pipeline from a generator settles and closes the generator when the destination fails.
{
  const source = endless();
  const failing = new Writable({ write(chunk, encoding, callback) { callback(new Error("disk full")); } });
  const error = await rejection(pipelinePromise(source.values, failing), "a failing destination");
  eq(error.message, "disk full", "the destination's error");
  eq(source.closed, true, "a failing destination closes the generator");
}
{
  const source = endless();
  let writes = 0;
  const closing = new Writable({
    write(chunk, encoding, callback) {
      if (++writes === 3) this.destroy();
      callback();
    },
  });
  const error = await rejection(pipelinePromise(source.values, closing), "a closed destination");
  eq(error.code, "ERR_STREAM_PREMATURE_CLOSE", "a destination that closes early");
  eq(source.closed, true, "a closed destination closes the generator");
}
{
  const source = endless();
  const stuck = new Writable({ highWaterMark: 1, write() {} });
  setImmediate(() => stuck.destroy(new Error("gone")));
  const error = await rejection(pipelinePromise(source.values, stuck), "a destination that never drains");
  eq(error.message, "gone", "the error while the pipeline waits for drain");
  eq(source.closed, true, "a failure during the wait for drain closes the generator");
}

// A function stage in front of a failing destination.
{
  const source = Readable.from(["a", "b", "c", "d"]);
  let closed = false;
  let writes = 0;
  const failing = new Writable({
    write(chunk, encoding, callback) {
      callback(++writes === 2 ? new Error("boom") : null);
    },
  });
  const stage = async function* (chunks) {
    try {
      for await (const chunk of chunks) yield chunk;
    } finally {
      closed = true;
    }
  };
  const error = await within(
    new Promise((resolve) => pipeline(source, stage, failing, resolve)),
    "a failing stage",
  );
  eq(error.message, "boom", "the callback gets the destination's error");
  eq(source.destroyed, true, "the source is destroyed");
  eq(closed, true, "the stage's generator is closed");
}

// An abort closes the generator.
{
  const controller = new AbortController();
  const source = endless();
  const slow = new Writable({
    highWaterMark: 1,
    write(chunk, encoding, callback) {
      setImmediate(callback);
    },
  });
  const pipelined = pipelinePromise(source.values, slow, { signal: controller.signal });
  setImmediate(() => controller.abort());
  const error = await rejection(pipelined, "an aborted pipeline");
  eq(error.name, "AbortError", "an aborted pipeline rejects with an AbortError");
  for (let turn = 0; turn < 100 && !source.closed; turn++) {
    await new Promise((resolve) => setImmediate(resolve));
  }
  eq(source.closed, true, "an abort closes the generator");
}

// A generator that throws, and a final stage that yields.
{
  const destination = discard();
  const thrower = async function* () {
    yield "a";
    throw new Error("source failed");
  };
  const error = await rejection(pipelinePromise(thrower, destination), "a throwing source");
  eq(error.message, "source failed", "the generator's error");
  eq(destination.destroyed, true, "the generator's error destroys the destination");

  const chunks = [];
  const last = pipeline(
    ["a", "b"],
    async function* (values) {
      for await (const value of values) yield value.toUpperCase();
    },
    () => {},
  );
  for await (const chunk of last) chunks.push(chunk);
  deepEq(chunks, ["A", "B"], "the values of a final generator stage");
}

// Backpressure, and the elements of strings and Buffers.
{
  const received = [];
  let writing = 0;
  const slow = new Writable({
    objectMode: true,
    highWaterMark: 1,
    write(chunk, encoding, callback) {
      eq(++writing, 1, "one write at a time");
      setImmediate(() => {
        writing--;
        received.push(chunk);
        callback();
      });
    },
  });
  await within(pipelinePromise([1, 2, 3], slow), "a slow destination");
  deepEq(received, [1, 2, 3], "every value is written in order");
  eq(slow.writableFinished, true, "the pipeline ends the destination");

  const characters = [];
  const collect = new Writable({
    objectMode: true,
    write(chunk, encoding, callback) {
      characters.push(chunk);
      callback();
    },
  });
  await within(pipelinePromise("hi", collect), "a string source");
  deepEq(characters, ["h", "i"], "a string source is written by character");
  const error = await rejection(pipelinePromise(Buffer.from("xy"), discard()), "a Buffer source");
  eq(error.code, "ERR_INVALID_ARG_TYPE", "a Buffer source is written by byte");
}

// The listeners a pipeline leaves on its destination.
{
  const destination = discard();
  for (let i = 0; i < 3; i++) {
    await within(pipelinePromise(["a"], destination, { end: false }), "a pipeline without end");
  }
  eq(destination.writableEnded, false, "end: false keeps the destination open");
  deepEq(
    ["close", "drain", "end", "error", "finish"].map((event) => destination.listenerCount(event)),
    [0, 0, 0, 3, 0],
    "only the error listeners are kept",
  );
}

// Each `_write` of a Transform completes with its own callback.
{
  class Upper extends Transform {
    _transform(chunk, encoding, callback) {
      setImmediate(callback, null, chunk.toString().toUpperCase());
    }
    _writev(chunks, callback) {
      const writes = chunks.map(
        ({ chunk, encoding }) =>
          new Promise((resolve, reject) =>
            this._write(chunk, encoding, (error) => (error ? reject(error) : resolve())),
          ),
      );
      Promise.all(writes).then(() => callback(), callback);
    }
  }
  const upper = new Upper();
  const chunks = [];
  upper.on("data", (chunk) => chunks.push(String(chunk)));
  const ended = once(upper, "end");
  upper.cork();
  for (const chunk of ["a", "b", "c"]) upper.write(chunk);
  upper.uncork();
  upper.end();
  await within(ended, "a Transform with concurrent writes");
  deepEq(chunks, ["A", "B", "C"], "the transformed chunks");
}

// `Readable.toWeb` and a chunk that inherits from `Buffer.prototype` without being a view.
{
  const readable = new Readable({ read() {} });
  Readable.toWeb(readable);
  let thrown;
  try {
    readable.emit("data", new Proxy(Buffer.from("ab"), {}));
  } catch (error) {
    thrown = error;
  }
  eq(thrown instanceof TypeError, true, "a Proxy of a Buffer throws a TypeError");
}

// Writes made from the callback of a failed write, and during `_writev`.
{
  const calls = [];
  const failing = new Writable({
    write(chunk, encoding, callback) {
      setImmediate(callback, new Error("first"));
    },
  });
  failing.on("error", () => {});
  const closed = once(failing, "close");
  failing.write("a", (error) => calls.push(["a", error?.message]));
  failing.write("b", (error) => {
    calls.push(["b", error?.message]);
    failing.write("c", (error) => calls.push(["c", error?.message]));
  });
  await within(closed, "a failing Writable");
  deepEq(calls, [["a", "first"], ["b", "first"], ["c", "first"]], "every write callback gets the error");

  const late = await within(
    new Promise((resolve) => {
      const batching = new Writable({
        writev(chunks, callback) {
          if (chunks.length === 2) batching.write("late", (error) => resolve(error));
          setImmediate(callback);
        },
      });
      batching.cork();
      batching.write("a", () => {});
      batching.write("b");
      batching.uncork();
    }),
    "a write during _writev",
  );
  eq(late ?? null, null, "the callback of a write during _writev is called");
}

// The operators read any object with an `aborted` property as a signal.
{
  const signal = new EventTarget();
  signal.aborted = false;
  signal.reason = undefined;
  const values = async function* () {
    for (let i = 0; i < 4; i++) {
      if (i === 2) {
        signal.aborted = true;
        signal.reason = new Error("user");
      }
      yield i;
    }
  };
  const error = await rejection(Readable.from(values()).toArray({ signal }), "toArray");
  eq(error.name, "AbortError", "toArray rejects once the signal aborted");
  eq(error.cause?.message, "user", "the AbortError's cause is the signal's reason");

  const { signal: native } = new AbortController();
  eq(await Readable.from([1, 2]).reduce((a, b) => a + b, 0, { signal: native }), 3, "reduce with a signal");
  eq(getEventListeners(native, "abort").length, 0, "reduce removes its abort listener");
}

// The error handler of the legacy `pipe`.
{
  const makePipe = () => {
    const source = new Stream();
    const destination = Object.assign(new Stream(), { write() {}, end() {} });
    source.pipe(destination);
    return source;
  };
  const without = makePipe();
  Object.defineProperty(without, "listenerCount", { value: undefined });
  without.emit("error", new Error("ignored"));
  let thrown;
  try {
    makePipe().emit("error", new Error("unhandled"));
  } catch (error) {
    thrown = error;
  }
  eq(thrown?.message, "unhandled", "an error without other listeners is emitted again");
}
