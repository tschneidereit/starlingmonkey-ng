// `node:stream`'s `pipeline`, `Readable.from`, the iterator helpers and the web stream adapters.

import { Readable, Writable, PassThrough, pipeline } from "node:stream";
import consumers from "node:stream/consumers";
import { deepEq, eq, throws, within } from "./harness.mjs";

const collect = async (readable) => {
  const chunks = [];
  for await (const chunk of readable) chunks.push(chunk);
  return chunks;
};

// `pipeline` describes an invalid return value as Node.js's `determineSpecificType` does.
{
  const error = throws(() => pipeline(() => 5, new PassThrough(), () => {}), "ERR_INVALID_RETURN_VALUE", "a source returning a number");
  eq(error.message, 'Expected Iterable, AsyncIterable or Stream to be returned from the "source" function but got type number (5).', "the message describes the value");
}

// `Readable.from` over sync iterables with promise values, and over async iterables.
{
  deepEq(await within(collect(Readable.from([1, Promise.resolve(2), 3])), "from a sync iterable"), [1, 2, 3], "promise values are awaited");
  async function* generate() {
    yield "a";
    yield "b";
  }
  deepEq(await within(collect(Readable.from(generate())), "from an async iterable"), ["a", "b"], "an async iterable");
}

// The iterator helpers use `options.signal` even with an indexed setter on `Array.prototype`.
{
  Object.defineProperty(Array.prototype, 0, { set() {}, configurable: true });
  try {
    const controller = new AbortController();
    const mapped = Readable.from([1, 2, 3]).map((x) => x, { signal: controller.signal });
    controller.abort();
    const error = await within(mapped.toArray().then(() => null, (e) => e), "map with an aborted signal");
    eq(error?.name, "AbortError", "map aborts with its signal");
  } finally {
    delete Array.prototype[0];
  }
}

// `Readable.toWeb` enqueues copies of `Buffer` chunks as `Uint8Array`s.
{
  const source = new Readable({ read() {} });
  const buffer = Buffer.from("abc");
  source.push(buffer);
  source.push(null);
  const reader = Readable.toWeb(source).getReader();
  const { value } = await within(reader.read(), "toWeb read");
  buffer.fill(0);
  eq(Object.getPrototypeOf(value), Uint8Array.prototype, "the chunk is a Uint8Array");
  eq(Buffer.from(value).toString(), "abc", "the chunk is a copy");
  eq((await within(reader.read(), "toWeb end")).done, true, "the stream ends");
}

// `Readable.fromWeb` pushes each chunk the web stream produces, and ends with it.
{
  const web = new ReadableStream({
    start(controller) {
      for (const chunk of ["x", "y", "z"]) controller.enqueue(chunk);
      controller.close();
    },
  });
  deepEq(await within(collect(Readable.fromWeb(web, { objectMode: true })), "fromWeb"), ["x", "y", "z"], "fromWeb chunks");
}

// `Writable.toWeb` writes to the Node.js stream.
{
  const written = [];
  const sink = new Writable({
    write(chunk, encoding, callback) {
      written.push(chunk.toString());
      callback();
    },
  });
  const writer = Writable.toWeb(sink).getWriter();
  await within(writer.write(new TextEncoder().encode("hi")), "toWeb write");
  await within(writer.close(), "toWeb close");
  deepEq(written, ["hi"], "toWeb writes");
}

// `node:stream/consumers` reads a `Readable`, a web stream or another async iterable to its end.
{
  const bytes = [Buffer.from([0x68, 0xc3]), Buffer.from([0xa9])];
  const sources = {
    readable: () => Readable.from(bytes),
    "web stream": () => Readable.toWeb(Readable.from(bytes, { objectMode: false })),
    "async iterable": () => (async function* () { yield* bytes; })(),
  };
  for (const [name, source] of Object.entries(sources)) {
    eq(await within(consumers.text(source()), name), "h\u00e9", `text of a ${name}`);
    const buffer = await consumers.buffer(source());
    eq(Buffer.isBuffer(buffer) && buffer.toString("hex"), "68c3a9", `buffer of a ${name}`);
    const array = await consumers.bytes(source());
    eq(Object.getPrototypeOf(array), Uint8Array.prototype, `bytes of a ${name}`);
    eq((await consumers.arrayBuffer(source())).byteLength, 3, `arrayBuffer of a ${name}`);
    const blob = await consumers.blob(source());
    eq(blob instanceof Blob && (await blob.text()), "h\u00e9", `blob of a ${name}`);
  }
  deepEq(await consumers.json(Readable.from(['{"a":', "1}"])), { a: 1 }, "json");
  eq(await consumers.text(Readable.from(["a", Buffer.from([0xe2, 0x82])])), "a\ufffd", "an incomplete character at the end");
  const reason = async (promise) => {
    try {
      await promise;
    } catch (error) {
      return error;
    }
  };
  eq((await reason(consumers.json(Readable.from(["{"])))) instanceof SyntaxError, true, "invalid JSON");
  eq((await reason(consumers.text(Readable.from([1])))).code, "ERR_INVALID_ARG_TYPE", "a chunk that can't be decoded");
  eq((await reason(consumers.text())) instanceof TypeError, true, "a missing stream");
  const failed = new Readable({ read() { this.destroy(new Error("broken")); } });
  eq((await reason(consumers.buffer(failed))).message, "broken", "a stream that fails");
}
