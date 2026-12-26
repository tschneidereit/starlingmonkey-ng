// `node:zlib`, with compressed fixtures and error shapes from Node.

import zlib, {
  codes,
  constants,
  crc32,
  createDeflate,
  createGunzip,
  createGzip,
  deflate,
  deflateRawSync,
  deflateSync,
  Gzip,
  gunzip,
  gunzipSync,
  gzipSync,
  inflateRawSync,
  inflateSync,
  unzipSync,
} from "node:zlib";
import { Transform } from "node:stream";
import { pipeline } from "node:stream/promises";
import { deepEq, eq, throws } from "./harness.mjs";

const text = "hello hello hello world";
const fixtures = {
  deflate: "eJzLSM3JyVfIQCLL84tyUgBofQjF",
  gzip: "H4sIAAAAAAAAE8tIzcnJV8hAIsvzi3JSACbmWoEXAAAA",
  raw: "y0jNyclXyEAiy/OLclIA",
  brotli: "GxYA+I2Ubt5EVYaWbCBvNUg8dUAJiSM=",
  zstd: "KLUv/SAXjQAAWGhlbGxvIHdvcmxkAQDhShE=",
};
const fixture = (name) => Buffer.from(fixtures[name], "base64");

eq(zlib.gzipSync, gzipSync, "default export");
eq(inflateSync(fixture("deflate")).toString(), text, "inflate Node's deflate output");
eq(gunzipSync(fixture("gzip")).toString(), text, "gunzip Node's gzip output");
eq(inflateRawSync(fixture("raw")).toString(), text, "inflate Node's raw deflate output");
eq(unzipSync(fixture("deflate")).toString() + unzipSync(fixture("gzip")).toString(), text + text, "unzip detects the format");
eq(inflateSync(deflateSync(text)).toString(), text, "deflate round trip");
eq(gunzipSync(gzipSync(new TextEncoder().encode(text))).toString(), text, "gzip round trip from a Uint8Array");
eq(inflateRawSync(deflateRawSync(new TextEncoder().encode(text).buffer)).toString(), text, "raw round trip from an ArrayBuffer");
eq(deflateSync(text).subarray(0, 2).toString("hex"), "789c", "zlib header");
eq(gzipSync(text).subarray(0, 2).toString("hex"), "1f8b", "gzip header");
eq(deflateSync(text, { level: 0 }).length, 34, "level 0 stores");
eq(deflateSync("x".repeat(1000), { level: 9 }).length < 20, true, "level 9 compresses");

const large = Buffer.alloc(40_000, "abcdefghij");
eq(inflateSync(deflateSync(large)).equals(large), true, "inputs larger than the output chunk");

eq(inflateSync(Buffer.concat([deflateSync("ab"), Buffer.from("junk")])).toString(), "ab", "bytes after a zlib stream are ignored");

const failure = (fn) => {
  try {
    fn();
  } catch (error) {
    return [error.constructor.name, error.code, error.errno, error.message].join(" ");
  }
};
eq(failure(() => inflateSync(Buffer.from("garbage"))), "Error Z_DATA_ERROR -3 incorrect header check", "bad header");
eq(failure(() => gunzipSync(fixture("gzip").subarray(0, 10))), "Error Z_BUF_ERROR -5 unexpected end of file", "truncated input");
eq(failure(() => inflateRawSync(Buffer.from([0xff, 0xff]))), "Error Z_DATA_ERROR -3 invalid block type", "bad block");
// `deflateSync("abcabcabc", { dictionary: Buffer.from("abc") })`.
const needsDictionary = Buffer.from([120, 187, 2, 77, 1, 39, 75, 132, 33, 0, 17, 61, 3, 115]);
eq(failure(() => inflateSync(needsDictionary)), "Error Z_NEED_DICT 2 Missing dictionary", "data that needs a dictionary");
eq(failure(() => gunzipSync(Buffer.concat([gzipSync("ab"), Buffer.from("junk")]))), "Error Z_DATA_ERROR -3 incorrect header check", "non-zero bytes after a member start another");
throws(() => deflateSync(5), "ERR_INVALID_ARG_TYPE", "input type");
throws(() => deflate("x"), "ERR_INVALID_ARG_TYPE", "callback functions need a callback");

// Brotli and zstd.
eq(zlib.brotliDecompressSync(fixture("brotli")).toString(), text, "decompress Node's Brotli output");
eq(zlib.zstdDecompressSync(fixture("zstd")).toString(), text, "decompress Node's zstd output");
eq(zlib.brotliDecompressSync(zlib.brotliCompressSync(large)).equals(large), true, "Brotli round trip");
eq(zlib.zstdDecompressSync(zlib.zstdCompressSync(large)).equals(large), true, "zstd round trip");
const quality = (q) => zlib.brotliCompressSync(large, { params: { [constants.BROTLI_PARAM_QUALITY]: q } }).length;
eq(quality(9) < quality(0), true, "BROTLI_PARAM_QUALITY selects the quality");
eq(zlib.zstdCompressSync("").subarray(0, 4).toString("hex"), "28b52ffd", "an empty input is one zstd frame");
eq(zlib.zstdDecompressSync(Buffer.concat([fixture("zstd"), fixture("zstd")])).toString(), text, "zstd decompresses the first frame");
eq(zlib.brotliDecompressSync(Buffer.concat([fixture("brotli"), Buffer.from("xx")])).toString(), text, "bytes after a Brotli stream are ignored");
eq(failure(() => zlib.brotliDecompressSync(Buffer.from("garbage data here"))).startsWith("Error ERR__ERROR_FORMAT_"), true, "Brotli errors");
eq(failure(() => zlib.zstdDecompressSync(Buffer.from("garbage data here"))), "Error ZSTD_error_prefix_unknown 10 Unknown frame descriptor", "zstd errors");
eq(failure(() => zlib.brotliDecompressSync(fixture("brotli").subarray(0, 10))), "Error Z_BUF_ERROR -5 unexpected end of file", "truncated Brotli input");
eq(failure(() => zlib.zstdDecompressSync(fixture("zstd").subarray(0, 10))), "Error Z_BUF_ERROR -5 unexpected end of file", "truncated zstd input");
{
  const { BROTLI_PARAM_MODE, BROTLI_MODE_FONT, BROTLI_PARAM_LARGE_WINDOW, BROTLI_OPERATION_FLUSH, ZSTD_e_flush } = constants;
  const fontParams = { [BROTLI_PARAM_MODE]: BROTLI_MODE_FONT, [BROTLI_PARAM_LARGE_WINDOW]: 1 };
  eq(zlib.brotliCompressSync(large, { params: fontParams }).length > 0, true, "Brotli font mode with a large window");
  const open = zlib.brotliCompressSync(large, { finishFlush: BROTLI_OPERATION_FLUSH });
  const decompressed = zlib.brotliDecompressSync(open, { finishFlush: BROTLI_OPERATION_FLUSH, chunkSize: 1024 });
  eq(decompressed.equals(large), true, "Brotli decompression with a flush produces all output");
  eq(zlib.zstdDecompressSync(zlib.zstdCompressSync(large), { finishFlush: ZSTD_e_flush }).equals(large), true, "zstd decompression that ends with a flush");
  eq(zlib.zstdCompressSync("abc", { finishFlush: ZSTD_e_flush }).toString("hex"), "28b52ffd0058180000616263", "zstd compression that ends with a flush");
  const deflater = createDeflate({ flush: constants.Z_FINISH });
  deflater.resume();
  deflater.write("a");
  const error = await new Promise((resolve) => {
    deflater.on("error", resolve);
    deflater.write("b");
  });
  eq([error.code, error.errno, error.message].join(" "), "Z_BUF_ERROR -5 buffer error", "input with Z_FINISH after the end of a zlib stream");
}
throws(() => zlib.createBrotliCompress({ params: { 99: 1 } }), "ERR_BROTLI_INVALID_PARAM", "Brotli parameter keys");
throws(() => zlib.createBrotliCompress({ params: { 1: "x" } }), "ERR_INVALID_ARG_TYPE", "Brotli parameter values");
throws(() => zlib.createZstdCompress({ params: { 999: 1 } }), "ERR_ZSTD_INVALID_PARAM", "zstd parameter keys");
throws(() => zlib.createZstdCompress({ params: { 99: 1 } }), "ERR_ZLIB_INITIALIZATION_FAILED", "unknown zstd parameters");
throws(() => zlib.createBrotliCompress({ flush: 4 }), "ERR_OUT_OF_RANGE", "Brotli flush range");
{
  const [error, result] = await new Promise((resolve) => zlib.brotliCompress(text, (...args) => resolve(args)));
  eq(error, null, "brotliCompress succeeds");
  eq(zlib.brotliDecompressSync(result).toString(), text, "brotliCompress output");
  const brotli = zlib.createBrotliCompress();
  eq(brotli instanceof zlib.BrotliCompress && brotli instanceof Transform, true, "Brotli streams are Transforms");
  const parts = [];
  brotli.on("data", (chunk) => parts.push(chunk));
  brotli.write("part one ");
  await new Promise((resolve) => brotli.flush(resolve));
  const flushed = zlib.brotliDecompressSync(Buffer.concat(parts), { finishFlush: constants.BROTLI_OPERATION_FLUSH });
  eq(flushed.toString(), "part one ", "a Brotli flush makes the input so far decompressible");
  brotli.end("part two");
  await new Promise((resolve) => brotli.on("end", resolve));
  eq(zlib.brotliDecompressSync(Buffer.concat(parts)).toString(), "part one part two", "Brotli stream output");
  const piped = zlib.createZstdCompress();
  const back = zlib.createZstdDecompress();
  const backChunks = [];
  back.on("data", (chunk) => backChunks.push(chunk));
  const done = new Promise((resolve) => back.on("end", resolve));
  piped.pipe(back);
  piped.write("zstd ");
  piped.end("stream");
  await done;
  eq(Buffer.concat(backChunks).toString(), "zstd stream", "zstd streams");
}

throws(() => crc32(new ArrayBuffer(2)), "ERR_INVALID_ARG_TYPE", "crc32 rejects an ArrayBuffer");
const viewed = Buffer.from("view");
const view = new DataView(viewed.buffer, viewed.byteOffset, viewed.length);
eq(inflateSync(deflateSync(view)).toString(), "view", "conversions of a DataView");
eq(codes.Z_DATA_ERROR, -3, "codes by name");
eq(codes["-3"], "Z_DATA_ERROR", "codes by number");
eq(constants.Z_BEST_COMPRESSION, 9, "constants");

// The callback functions.
{
  let sync = true;
  const [error, result] = await new Promise((resolve) => gunzip(fixture("gzip"), (...args) => resolve([...args, sync])));
  sync = false;
  eq(error, null, "callback without an error");
  eq(result.toString(), text, "callback result");
  const [failed, missing] = await new Promise((resolve) => zlib.inflate(Buffer.from("x"), {}, (...args) => resolve(args)));
  eq(failed.code, "Z_BUF_ERROR", "callback with an error and options");
  eq(missing, undefined, "no result after an error");
}

// The streams.
{
  const gzip = createGzip();
  eq(gzip instanceof Gzip && gzip instanceof Transform, true, "zlib streams are Transforms");
  eq(Object.getPrototypeOf(Gzip.prototype).constructor.name, "Zlib", "the base class");
  eq(gzip.bytesWritten, 0, "bytesWritten starts at 0");
  const chunks = [];
  const gunzipStream = createGunzip();
  gunzipStream.on("data", (chunk) => chunks.push(chunk));
  const ended = new Promise((resolve) => gunzipStream.on("end", resolve));
  gzip.pipe(gunzipStream);
  gzip.write("hello ");
  gzip.write(Buffer.from("stream"));
  gzip.end();
  await ended;
  eq(Buffer.concat(chunks).toString(), "hello stream", "gzip piped into gunzip");
  eq(gzip.bytesWritten, 12, "bytesWritten counts the input");

  const output = [];
  await pipeline(
    async function* () {
      yield fixture("deflate").subarray(0, 5);
      yield fixture("deflate").subarray(5);
    },
    zlib.createInflate(),
    async function* (source) {
      for await (const chunk of source) output.push(chunk);
    },
  );
  eq(Buffer.concat(output).toString(), text, "inflate input split across chunks");

  const broken = zlib.createInflate();
  const error = new Promise((resolve) => broken.on("error", resolve));
  broken.end(Buffer.from("garbage"));
  eq((await error).code, "Z_DATA_ERROR", "stream errors");

  // Microtasks queued at the write run before the error is reported.
  const late = zlib.createGunzip();
  late.end(Buffer.from("garbage"));
  for (let i = 0; i < 20; i++) await null;
  eq(late.destroyed, false, "the error isn't reported yet");
  const lateError = new Promise((resolve) => late.on("error", resolve));
  eq((await lateError).code, "Z_DATA_ERROR", "an error listener added in a microtask");

  const finished = createDeflate();
  const finishedError = new Promise((resolve) => finished.on("error", resolve));
  finished.write("a");
  finished.flush(zlib.constants.Z_FINISH, () => {
    finished.write("b");
    finished.end();
  });
  const { code, errno, message } = await finishedError;
  eq(`${code} ${errno} ${message}`, "Z_STREAM_ERROR -2 stream error", "a write after Z_FINISH");

  const truncated = createGunzip();
  const truncatedError = new Promise((resolve) => truncated.on("error", resolve));
  truncated.resume();
  truncated.end(fixture("gzip").subarray(0, 10));
  eq((await truncatedError).code, "Z_BUF_ERROR", "a stream that ends early fails");

  const flushing = createDeflate();
  const flushedChunks = [];
  flushing.on("data", (chunk) => flushedChunks.push(chunk));
  flushing.write("hello ");
  await new Promise((resolve) => flushing.flush(resolve));
  const flushed = Buffer.concat(flushedChunks);
  eq(flushed.subarray(-4).toString("hex"), "0000ffff", "flush ends the output with an empty stored block");
  const partial = zlib.createInflate();
  const partialChunks = [];
  partial.on("data", (chunk) => partialChunks.push(chunk));
  await new Promise((resolve) => partial.write(flushed, resolve));
  eq(Buffer.concat(partialChunks).toString(), "hello ", "flushed output decompresses on its own");
  flushing.end("world");
  await new Promise((resolve) => flushing.on("end", resolve));
  eq(inflateSync(Buffer.concat(flushedChunks)).toString(), "hello world", "the stream continues after a flush");

  const levels = createDeflate({ level: 0 });
  const stored = [];
  levels.on("data", (chunk) => stored.push(chunk));
  await new Promise((resolve) => levels.params(9, 0, resolve));
  levels.end("x".repeat(1000));
  await new Promise((resolve) => levels.on("end", resolve));
  eq(Buffer.concat(stored).length < 100, true, "params changes the level");
  deepEq([levels._level, levels._strategy], [9, 0], "params records the level and strategy");
  throws(() => createDeflate().params(99, 0, () => {}), "ERR_OUT_OF_RANGE", "params validates the level");
  throws(() => createDeflate().params(1, 9, () => {}), "ERR_OUT_OF_RANGE", "params validates the strategy");
  throws(() => createDeflate().params("x", 0, () => {}), "ERR_INVALID_ARG_TYPE", "params needs a number");
  throws(() => createDeflate().params(-1, 0), "ERR_INVALID_ARG_TYPE", "params without a change needs a callback");
  const unchanged = createDeflate();
  const order = [];
  unchanged.params(-1, 0, () => order.push("params"));
  queueMicrotask(() => order.push("microtask"));
  await new Promise((resolve) => setImmediate(resolve));
  deepEq(order, ["microtask", "params"], "params without a change calls back in a tick");

  const reused = zlib.createUnzip();
  const reusedChunks = [];
  reused.on("data", (chunk) => reusedChunks.push(chunk));
  await new Promise((resolve) => reused.write(gzipSync("first"), resolve));
  reused.reset();
  await new Promise((resolve) => reused.write(deflateSync("second"), resolve));
  eq(Buffer.concat(reusedChunks).toString(), "firstsecond", "reset makes Unzip detect the format again");

  const closed = createGzip();
  await new Promise((resolve) => closed.close(resolve));
  eq(closed.destroyed, true, "close destroys the stream");
}

// Output limits apply while the output is produced.
{
  const zeros = Buffer.alloc(1 << 17);
  const bombs = {
    gunzipSync: gzipSync(zeros, { level: 1 }),
    inflateSync: deflateSync(zeros, { level: 1 }),
    brotliDecompressSync: zlib.brotliCompressSync(zeros, { params: { [constants.BROTLI_PARAM_QUALITY]: 1 } }),
    zstdDecompressSync: zlib.zstdCompressSync(zeros, { params: { [constants.ZSTD_c_compressionLevel]: 1 } }),
  };
  for (const [name, bomb] of Object.entries(bombs)) {
    const error = throws(() => zlib[name](bomb, { maxOutputLength: 1024 }), "ERR_BUFFER_TOO_LARGE", `${name} with maxOutputLength`);
    eq(error.message, "Cannot create a Buffer larger than 1024 bytes", `${name}'s message`);
    eq(zlib[name](bomb, { maxOutputLength: 1 << 17 }).length, 1 << 17, `${name} at maxOutputLength`);
  }
  const truncated = bombs.gunzipSync.subarray(0, 500);
  throws(() => gunzipSync(truncated, { maxOutputLength: 1024 }), "ERR_BUFFER_TOO_LARGE", "the limit is reached before the end");

  for (const [create, bomb] of [
    [createGunzip, bombs.gunzipSync],
    [zlib.createBrotliDecompress, bombs.brotliDecompressSync],
    [zlib.createZstdDecompress, bombs.zstdDecompressSync],
  ]) {
    const sizes = new Set();
    const stream = create({ chunkSize: 4096 });
    stream.on("data", (chunk) => sizes.add(chunk.length));
    await new Promise((resolve) => stream.on("end", resolve).end(bomb));
    eq([...sizes].join(), "4096", `${create.name} pushes chunkSize buffers`);

    const paused = create();
    paused.write(bomb);
    await new Promise((resolve) => setTimeout(resolve, 10));
    eq(paused.readableLength <= 64 * 1024, true, `${create.name} waits while the readable side is full`);
    let total = 0;
    paused.on("data", (chunk) => { total += chunk.length; });
    await new Promise((resolve) => paused.on("end", resolve).end());
    eq(total, 1 << 17, `${create.name} continues once read`);
  }
}

// Argument checks and shapes that follow Node.js.
{
  eq(throws(() => deflateSync("a", { chunkSize: Infinity }), "ERR_OUT_OF_RANGE", "an infinite chunkSize").message.endsWith("Received Infinity"), true, "the received number is JS number text");
  eq(throws(() => deflateSync("a", { level: 2 ** 40 }), "ERR_OUT_OF_RANGE", "a large level").message.endsWith("Received 1_099_511_627_776"), true, "a large received integer has separators");
  throws(() => createDeflate().flush(99, () => {}), "ERR_OUT_OF_RANGE", "flush validates kind");
  throws(() => createDeflate().flush("x", () => {}), "ERR_INVALID_ARG_TYPE", "flush rejects a non-number kind");
  throws(() => zlib.createBrotliCompress().flush(4, () => {}), "ERR_OUT_OF_RANGE", "flush validates a Brotli kind");
  throws(() => deflate("a", { level: 99 }, "notfn"), "ERR_OUT_OF_RANGE", "options are validated before the callback");
  eq(throws(() => deflate(5, () => {}), "ERR_INVALID_ARG_TYPE", "invalid data").message.startsWith('The "chunk" argument'), true, "callback functions name the data chunk");
  eq(Object.isFrozen(codes), true, "codes is frozen");
  const proto = zlib.Deflate.prototype;
  deepEq([proto.flush.length, proto.params.length, proto.close.length], [2, 3, 1], "method lengths");
  const stream = createDeflate();
  eq(stream._closed, false, "_closed before destroy");
  stream.destroy();
  eq(stream._closed, true, "_closed after destroy");
  const flushed = createDeflate();
  flushed.on("data", () => {});
  flushed.write("a");
  await new Promise((resolve) => flushed.flush(constants.Z_FINISH, resolve));
  eq(flushed._outOffset, 9, "_outOffset counts the bytes pushed of the output buffer");
}

// A step stops once the output passes `maxOutputLength`, whatever `chunkSize` is.
{
  const bomb = deflateSync(Buffer.alloc(64 * 1024 * 1024), { level: 9 });
  const start = Date.now();
  throws(() => inflateSync(bomb, { chunkSize: 2 ** 30, maxOutputLength: 1024 }), "ERR_BUFFER_TOO_LARGE", "a large chunkSize with a small maxOutputLength");
  eq(Date.now() - start < 1000, true, "inflating stops at maxOutputLength");
  const tooLarge = throws(() => inflateSync(bomb, { chunkSize: 1e300 }), "ERR_OUT_OF_RANGE", "a chunkSize above kMaxLength");
  eq(tooLarge.message.startsWith('The value of "size" is out of range.'), true, "chunkSize is checked as Buffer.allocUnsafe's size");
  eq(throws(() => deflateSync("a", { chunkSize: -1e21 }), "ERR_OUT_OF_RANGE", "a negative chunkSize").message.endsWith("Received -1e_+21"), true, "a small chunkSize is received as Node formats it");
}

// `constants` has read-only properties and no prototype.
{
  eq(Object.getPrototypeOf(constants), null, "constants has no prototype");
  throws(() => { "use strict"; constants.Z_OK = 1; }, TypeError, "constants are read-only");
  eq(constants.Z_OK, 0, "Z_OK is unchanged");
}

// The streams ignore `encoding`, `objectMode` and `writableObjectMode`.
{
  const objects = createGzip({ objectMode: true, encoding: "utf8" });
  throws(() => objects.write({}), "ERR_INVALID_ARG_TYPE", "a zlib stream isn't in object mode");
  eq(objects.readableObjectMode, false, "readableObjectMode");
  eq(objects.readableEncoding, null, "readableEncoding");
}

// `rejectGarbageAfterEnd` fails on input after the end of the compressed stream.
{
  const twice = Buffer.concat([deflateSync("a"), deflateSync("a")]);
  eq(inflateSync(twice).toString(), "a", "trailing input is ignored by default");
  const junk = throws(() => inflateSync(twice, { rejectGarbageAfterEnd: true }), "ERR_TRAILING_JUNK_AFTER_STREAM_END", "rejectGarbageAfterEnd");
  eq(junk instanceof TypeError, true, "the trailing junk error is a TypeError");
  throws(() => gunzipSync(Buffer.concat([gzipSync("a"), gzipSync("a")]), { rejectGarbageAfterEnd: true }), "ERR_TRAILING_JUNK_AFTER_STREAM_END", "a second gzip member");
  throws(() => createGunzip({ rejectGarbageAfterEnd: 1 }), "ERR_INVALID_ARG_TYPE", "rejectGarbageAfterEnd is a boolean");
  const stream = zlib.createInflate({ rejectGarbageAfterEnd: true });
  eq(stream._rejectGarbageAfterEnd, true, "_rejectGarbageAfterEnd");
  stream.resume();
  const error = await new Promise((resolve) => {
    stream.on("error", resolve);
    stream.end(twice);
  });
  eq(error.code, "ERR_TRAILING_JUNK_AFTER_STREAM_END", "a stream rejects trailing input");
}

// Brotli parameter keys are converted with `Number`, as Node.js's `+key` converts them.
eq(zlib.brotliDecompressSync(zlib.brotliCompressSync("abc", { params: { "0x1": 5 } })).toString(), "abc", "a hex parameter key");

// A stream processes its input after `write` returns, one output buffer at a time, so a stream
// destroyed while its output is read pushes no further buffers.
{
  const gzip = createGzip();
  let pushed = 0;
  gzip.on("data", () => pushed++);
  gzip.end(Buffer.alloc(1024 * 1024 * 4));
  eq(pushed, 0, "end doesn't process the input synchronously");
  const source = createGzip();
  source.end(Buffer.alloc(1024 * 1024 * 20));
  const writes = await new Promise((resolve) => {
    let count = 0;
    source.on("data", () => {
      count++;
      source.destroy();
    });
    source.on("close", () => setTimeout(() => resolve(count), 10));
  });
  eq(writes, 1, "a destroyed stream pushes no further output");
}

// A Brotli stream with a window of more than 16 MiB needs `BROTLI_DECODER_PARAM_LARGE_WINDOW`.
{
  const { BROTLI_PARAM_LARGE_WINDOW, BROTLI_PARAM_LGWIN, BROTLI_DECODER_PARAM_LARGE_WINDOW } = constants;
  const input = Buffer.alloc(1000, "abc");
  const wide = zlib.brotliCompressSync(input, { params: { [BROTLI_PARAM_LARGE_WINDOW]: 1, [BROTLI_PARAM_LGWIN]: 26 } });
  const rejected = "Error ERR__ERROR_FORMAT_WINDOW_BITS -13 Decompression failed";
  eq(failure(() => zlib.brotliDecompressSync(wide)), rejected, "a large window by default");
  const decompress = (value) => zlib.brotliDecompressSync(wide, { params: { [BROTLI_DECODER_PARAM_LARGE_WINDOW]: value } });
  eq(failure(() => decompress(0)), rejected, "a large window with the parameter off");
  eq(decompress(1).equals(input), true, "a large window with the parameter on");
  const { readable, writable } = new DecompressionStream("brotli");
  const writer = writable.getWriter();
  writer.write(wide).catch(() => {});
  writer.closed.catch(() => {});
  const error = await readable.getReader().read().then(() => "no error", (error) => error);
  eq(error instanceof TypeError, true, "DecompressionStream rejects a large window");
}

// Number parameter values are converted to 32-bit integers with wrapping.
{
  const compress = (value) => zlib.brotliCompressSync(large, { params: { [constants.BROTLI_PARAM_QUALITY]: value } });
  eq(compress(2 ** 32 + 11).equals(compress(11)), true, "a parameter value above 32 bits");
}

// A stream pushes the output before the trailing input that `rejectGarbageAfterEnd` rejects.
{
  const stream = createGunzip({ rejectGarbageAfterEnd: true });
  const pushed = [];
  stream.on("data", (chunk) => pushed.push(chunk.toString()));
  const error = await new Promise((resolve) => {
    stream.on("error", resolve);
    stream.end(Buffer.concat([gzipSync("payload"), Buffer.from("junk")]));
  });
  deepEq([error.code, pushed], ["ERR_TRAILING_JUNK_AFTER_STREAM_END", ["payload"]], "output before trailing input");
}

// A write processes the bytes the chunk had when `write` was called.
{
  const stream = createDeflate();
  const parts = [];
  stream.on("data", (chunk) => parts.push(chunk));
  const chunk = new Uint8Array(100_000).fill(1);
  const ended = new Promise((resolve) => stream.on("end", resolve));
  stream.end(chunk);
  structuredClone(chunk.buffer, { transfer: [chunk.buffer] });
  await ended;
  eq(inflateSync(Buffer.concat(parts)).length, 100_000, "a chunk transferred after the write");
}

// `info` returns the stream of the conversion along with the output.
{
  const shape = ({ buffer, engine, ...rest }) =>
    [buffer.toString(), engine.constructor.name, engine.bytesWritten, engine._closed, engine._handle, Object.keys(rest)];
  const compressed = gzipSync("abc");
  const expected = ["abc", "Gunzip", compressed.length, true, null, []];
  deepEq(shape(gunzipSync(compressed, { info: true })), expected, "info of a synchronous conversion");
  deepEq(shape(await new Promise((resolve) => gunzip(compressed, { info: true }, (_, result) => resolve(result)))), expected, "info of a callback conversion");
  eq(Buffer.isBuffer(gunzipSync(compressed, { info: false })), true, "no info");
}

// The deprecated constants on the module itself
{
  const descriptor = Object.getOwnPropertyDescriptor(zlib, "Z_SYNC_FLUSH");
  deepEq(descriptor, { value: 2, writable: false, enumerable: false, configurable: false }, "zlib.Z_SYNC_FLUSH");
  deepEq([zlib.Z_BEST_COMPRESSION, zlib.GUNZIP, zlib.BROTLI_PARAM_QUALITY], [9, 4, undefined], "Brotli's constants aren't on the module");
}

// The internals of the streams with which `minizlib` and `pngjs` process data synchronously.
{
  const { Z_FINISH, Z_NO_FLUSH, Z_SYNC_FLUSH } = zlib.constants;
  const text = "synchronous ".repeat(5000);
  const stream = new zlib.Deflate();
  const compressed = stream._processChunk(Buffer.from(text), Z_FINISH);
  eq(zlib.inflateSync(compressed).toString(), text, "_processChunk");
  eq(stream._handle, null, "_processChunk closes the handle");
  throws(() => stream._processChunk(Buffer.from("more"), Z_FINISH), Error, "a closed handle");

  // `minizlib` keeps the codec by replacing the handle's `close`.
  const kept = new zlib.Gunzip();
  const parts = [];
  const source = zlib.gzipSync(text);
  for (const [chunk, flush] of [[source.subarray(0, 30), Z_NO_FLUSH], [source.subarray(30), Z_SYNC_FLUSH]]) {
    const handle = kept._handle;
    const { close } = handle;
    handle.close = () => {};
    parts.push(kept._processChunk(chunk, flush));
    kept._handle = handle;
    handle.close = close;
  }
  eq(Buffer.concat(parts).toString(), text, "input split between calls");
  kept.close();

  const inflate = new zlib.Inflate();
  const output = Buffer.alloc(100);
  inflate._handle.writeSync(Z_FINISH, compressed, 0, compressed.length, output, 10, 50);
  eq(output.toString("latin1", 10, 60), text.slice(0, 50), "writeSync");
  deepEq([output[9], output[60], inflate._writeState[0]], [0, 0, 0], "the output's range");
  eq(inflate._outBuffer.length, 16384, "_outBuffer");
  let failure;
  const broken = new zlib.Inflate();
  broken.on("error", (error) => (failure = error.code));
  broken._handle.writeSync(Z_FINISH, Buffer.from("garbage"), 0, 7, output, 0, 100);
  await new Promise((resolve) => setImmediate(resolve));
  eq(failure, "Z_DATA_ERROR", "an error of writeSync");
}
