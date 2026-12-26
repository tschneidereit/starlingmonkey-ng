// `node:stream`'s functions with web streams, where Node.js's `test-webstreams-*` tests don't check
// them.

import { AsyncLocalStorage } from "node:async_hooks";
import { addAbortSignal, finished, isDestroyed, isDisturbed, isErrored, isReadable, isWritable, pipeline, Readable, Writable } from "node:stream";
import promises from "node:stream/promises";
import { ReadableStream as WebReadable, ReadableStreamTee } from "node:stream/web";
import { deepEq, eq, throws, within } from "./harness.mjs";

const turn = () => new Promise((resolve) => setImmediate(resolve));
const upperCase = () =>
  new TransformStream({
    transform(chunk, controller) {
      controller.enqueue(String(chunk).toUpperCase());
    },
  });
/** A `WritableStream` that logs its chunks and how it ended. */
const logging = (log, sink = {}) =>
  new WritableStream({
    write(chunk) {
      log.push(chunk);
    },
    close() {
      log.push("close");
    },
    abort(reason) {
      log.push(`abort: ${reason?.message}`);
    },
    ...sink,
  });
/** The error `run` rejects with. */
const rejection = (run, what) =>
  within(run, what).then(
    () => {
      throw new Error(`${what} didn't reject`);
    },
    (error) => error,
  );

// `finished` calls back in a tick, in its caller's async context, with the stream as `this`. Its
// cleanup function has no effect on a web stream.
{
  const storage = new AsyncLocalStorage();
  const log = [];
  let controller;
  const stream = new ReadableStream({ start: (c) => (controller = c) });
  const cleanup = storage.run("caller", () =>
    finished(stream, function (...args) {
      log.push("finished", this === stream, args.length, args[0] === undefined, storage.getStore());
    }),
  );
  cleanup();
  eq(stream.locked, false, "finished doesn't lock the stream");
  controller.close();
  queueMicrotask(() => log.push("microtask"));
  process.nextTick(() => log.push("tick"));
  await turn();
  deepEq(log, ["microtask", "tick", "finished", true, 1, true, "caller"], "the order and arguments");
  throws(() => finished(new TransformStream(), () => {}), "ERR_INVALID_ARG_TYPE", "finished of a TransformStream");
}

// An aborted signal wins over the state of the stream, and a later abort is ignored.
{
  const results = [];
  const callback = (error) => results.push(error?.name);
  finished(ReadableStream.from([]), { signal: AbortSignal.abort() }, callback);
  const controller = new AbortController();
  const writable = new WritableStream();
  finished(writable, { signal: controller.signal }, callback);
  await writable.close();
  await turn();
  controller.abort();
  await turn();
  deepEq(results, ["AbortError", undefined], "finished with a signal");
}

// The body of a `Response` and of a `Request` finishes once it is consumed.
for (const message of [new Response("text"), new Request("http://localhost/", { method: "POST", body: "text" })]) {
  const { body } = message;
  deepEq([isReadable(body), isDisturbed(body), isErrored(body)], [true, false, false], "an unread body");
  const done = promises.finished(body);
  eq(await message.text(), "text", "the text");
  await within(done, "finished of a consumed body");
  deepEq([isReadable(body), isDisturbed(body), isErrored(body)], [false, true, false], "a consumed body");
  deepEq([isReadable(message), isDisturbed(message)], [null, false], "the message isn't a stream");
}

// The predicates return `null` for the side a web stream doesn't have.
{
  const { readable, writable } = new TransformStream();
  deepEq([isReadable(readable), isWritable(readable), isDestroyed(readable)], [true, null, null], "a readable");
  deepEq([isReadable(writable), isWritable(writable), isDestroyed(writable)], [null, true, null], "a writable");
  await writable.abort("reason");
  deepEq([isWritable(writable), isErrored(writable)], [false, true], "an aborted writable");
  deepEq([isReadable(readable), isErrored(readable)], [false, true], "the readable of an aborted transform");
}

// `addAbortSignal` errors the stream, except a readable byte stream, and removes its listener once
// the stream closed.
{
  const controller = new AbortController();
  const readable = new ReadableStream();
  const bytes = new ReadableStream({ type: "bytes" });
  const writable = new WritableStream();
  const closed = new WritableStream();
  for (const stream of [readable, bytes, writable, closed]) {
    eq(addAbortSignal(controller.signal, stream), stream, "addAbortSignal returns the stream");
  }
  await closed.close();
  await turn();
  controller.abort(new Error("cause"));
  await turn();
  deepEq([readable, bytes, writable, closed].map(isErrored), [true, false, true, false], "the errored streams");
  const error = await rejection(readable.getReader().read(), "reading the aborted stream");
  deepEq([error.name, error.cause.message], ["AbortError", "cause"], "the error");
}

// `pipeline` with web streams between and next to Node.js streams, iterables and functions.
{
  const log = [];
  const last = logging(log);
  await within(
    promises.pipeline(["a", "b"], upperCase(), async function* (source) {
      for await (const chunk of source) yield `${chunk}1`;
    }, upperCase(), last),
    "a mixed pipeline",
  );
  deepEq(log, ["A1", "B1", "close"], "the chunks");

  const bytes = [];
  await within(
    promises.pipeline(
      Readable.from([Buffer.from("compressed")]),
      new CompressionStream("gzip"),
      new DecompressionStream("gzip"),
      new Writable({
        write(chunk, _encoding, callback) {
          bytes.push(chunk);
          callback();
        },
      }),
    ),
    "a pipeline with compression streams",
  );
  eq(Buffer.concat(bytes).toString(), "compressed", "the decompressed bytes");
}

// Another implementation's `WritableStream` is written to through its public methods.
{
  const log = [];
  const foreign = {
    abort() {},
    getWriter: () => ({
      ready: Promise.resolve(),
      write: async (chunk) => log.push(chunk),
      close: async () => log.push("close"),
    }),
  };
  await within(promises.pipeline(["a"], foreign), "a pipeline into a foreign stream");
  deepEq(log, ["a", "close"], "the foreign stream's calls");
}

// An error of the sink closes the source, and an error of the source aborts the sink. If aborting
// fails, the pipeline fails with that error.
{
  let returned = false;
  const source = async function* () {
    try {
      while (true) yield "chunk";
    } finally {
      returned = true;
    }
  };
  const failing = logging([], {
    write() {
      throw new Error("write");
    },
  });
  eq((await rejection(promises.pipeline(source, failing), "a failing sink")).message, "write", "the sink's error");
  eq(returned, true, "the source is closed");

  const log = [];
  const throwing = async function* () {
    yield "chunk";
    throw new Error("source");
  };
  eq((await rejection(promises.pipeline(throwing, logging(log)), "a failing source")).message, "source", "the source's error");
  deepEq(log, ["chunk", "abort: source"], "the sink is aborted");

  const abort = () => {
    throw new Error("abort");
  };
  eq((await rejection(promises.pipeline(throwing, logging([], { abort })), "a failing abort")).message, "abort", "the abort's error");
}

// `end: false` leaves the sink open.
{
  const log = [];
  await within(promises.pipeline(["a"], logging(log), { end: false }), "a pipeline that doesn't end its sink");
  deepEq(log, ["a"], "the sink isn't closed");
}

// An aborted pipeline settles once its streams closed, also if the signal was aborted before.
for (const early of [true, false]) {
  const log = [];
  const controller = new AbortController();
  if (early) controller.abort();
  const destroy = (name, delay) => (error, callback) =>
    setTimeout(() => {
      log.push(name);
      callback(error);
    }, delay);
  const running = promises.pipeline(
    new Readable({ read() {}, destroy: destroy("readable", 1) }),
    new Writable({ write() {}, destroy: destroy("writable", 5) }),
    { signal: controller.signal },
  );
  if (!early) setImmediate(() => controller.abort());
  eq((await rejection(running, "an aborted pipeline")).name, "AbortError", "the pipeline aborts");
  deepEq(log, ["readable", "writable"], "both streams closed first");
}

// If no writer can be acquired, the pipeline never calls back, and the error is an unhandled
// rejection.
{
  const locked = new WritableStream();
  locked.getWriter();
  const unhandled = new Promise((resolve) => process.once("unhandledRejection", resolve));
  let called = false;
  pipeline(["a"], locked, () => (called = true));
  eq((await within(unhandled, "the unhandled rejection")).code, "ERR_INVALID_STATE", "the rejection");
  await turn();
  eq(called, false, "the callback isn't called");
}

// `return()` and `throw()` of a readable's iterator wait for an earlier `next()`.
for (const [method, expected] of [
  ["return", ['next {"value":"chunk","done":false}', 'return {"value":"argument","done":true}']],
  ["throw", ['next {"value":"chunk","done":false}', "throw argument"]],
]) {
  const readable = new Readable({ objectMode: true, read() {} });
  const iterator = readable[Symbol.asyncIterator]();
  const log = [];
  const logged = (name, promise) =>
    promise.then(
      (value) => log.push(`${name} ${JSON.stringify(value)}`),
      (reason) => log.push(`${name} ${reason}`),
    );
  const requests = [logged("next", iterator.next()), logged(method, iterator[method]("argument"))];
  await turn();
  eq(readable.destroyed, false, `${method}() doesn't destroy the readable while next() waits`);
  requests.push(logged("late", iterator.next()));
  readable.push("chunk");
  await within(Promise.all(requests), `next(), ${method}() and next()`);
  deepEq(log, [...expected, 'late {"done":true}'], `the results of next(), ${method}() and next()`);
  eq(readable.destroyed, true, `${method}() destroys the readable`);
}

// The members of web streams under registered symbols, which the `readable-stream` package uses.
{
  const member = (stream, name) => stream[Symbol.for(name)];
  let controller;
  const readable = new ReadableStream({ start: (c) => (controller = c) });
  eq(member(readable, "nodejs.stream.readable"), true, "an open stream is readable");
  eq(member(readable, "nodejs.stream.errored"), false, "an open stream isn't errored");
  eq(member(readable, "nodejs.stream.disturbed"), false, "a new stream isn't disturbed");
  const closed = member(readable, "nodejs.webstream.isClosedPromise").promise;
  controller.close();
  await within(closed, "the closed promise");
  eq(member(readable, "nodejs.stream.readable"), false, "a closed stream isn't readable");

  const writable = new WritableStream();
  eq(member(writable, "nodejs.stream.writable"), true, "an open stream is writable");
  const failed = member(writable, "nodejs.webstream.isClosedPromise").promise;
  writable[Symbol.for("nodejs.webstream.controllerErrorFunction")](new Error("failed"));
  eq((await rejection(failed, "the closed promise of an errored stream")).message, "failed", "the error");
  eq(member(writable, "nodejs.stream.errored"), true, "the stream is errored");
}

// `ReadableStreamTee` gives the second branch clones of the chunks on request.
{
  eq(WebReadable, ReadableStream, "the module's classes are the globals");
  for (const clone of [undefined, false, true]) {
    const chunk = { value: 1 };
    const stream = new ReadableStream({ start: (c) => (c.enqueue(chunk), c.close()) });
    const branches = ReadableStreamTee(stream, clone);
    const [first, second] = await Promise.all(branches.map(async (b) => (await b.getReader().read()).value));
    eq(first, chunk, `the first branch's chunk for ${clone}`);
    eq(second === chunk, !clone, `the second branch's chunk for ${clone}`);
    deepEq(second, chunk, `the second branch's value for ${clone}`);
  }
  throws(() => ReadableStreamTee({}), "ERR_INVALID_ARG_TYPE", "a stream is needed");
  throws(() => ReadableStreamTee(new ReadableStream(), 1), "ERR_INVALID_ARG_TYPE", "a boolean is needed");
}
