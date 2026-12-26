// `node:buffer` and the `Buffer` global, beyond what the passing `test-buffer-*.js` tests of
// Node.js check.

import { Blob as BlobExport, Buffer as BufferExport, File as FileExport, constants, kMaxLength, isUtf8, isAscii, atob, transcode } from "node:buffer";
import bufferModule from "buffer";
import { deepEq, eq, throws } from "./harness.mjs";

eq(BufferExport, Buffer, "the global is the module's Buffer");
eq(bufferModule.Buffer, Buffer, "the default export holds Buffer");
eq(Object.getPrototypeOf(Buffer.prototype), Uint8Array.prototype, "Buffer extends Uint8Array");
eq(constants.MAX_LENGTH, kMaxLength, "constants");
eq(atob, globalThis.atob, "atob is the global's");

// Creation and encodings.
const hello = Buffer.from("héllo wörld");
eq(hello instanceof Uint8Array && hello instanceof Buffer, true, "from(string) is a Buffer");
eq(Buffer.isBuffer(hello) && !Buffer.isBuffer(new Uint8Array(1)), true, "isBuffer");
eq(hello.length, 13, "UTF-8 length");
eq(hello.toString(), "héllo wörld", "UTF-8 round trip");
for (const [encoding, text, bytes] of [
  ["hex", "48656c6c6f", [72, 101, 108, 108, 111]],
  ["base64", "SGVsbG8=", [72, 101, 108, 108, 111]],
  ["base64url", "SGVsbG8", [72, 101, 108, 108, 111]],
  ["latin1", "éÿ", [0xe9, 0xff]],
  ["utf16le", "Hi", [72, 0, 105, 0]],
  ["ascii", "Hi", [72, 105]],
]) {
  const buffer = Buffer.from(text, encoding);
  deepEq([...buffer], bytes, `from(${encoding})`);
  eq(buffer.toString(encoding), text, `toString(${encoding})`);
}
deepEq([...Buffer.from("SGVs bG8\n", "base64")], [72, 101, 108, 108, 111], "base64 skips whitespace");
eq(Buffer.from([0xff, 0xfe]).toString("utf8"), "��", "invalid UTF-8 is replaced");
eq(Buffer.from("😀").length, 4, "astral characters");
deepEq([...Buffer.from([1, 2, 300, -1])], [1, 2, 44, 255], "from(array) wraps bytes");
deepEq([...Buffer.from({ length: 3, 0: 257, 1: "3" })], [1, 3, 0], "from(array-like) converts the elements");
const sparseList = [];
sparseList.length = 2 ** 32 - 1;
throws(() => Buffer.concat(sparseList), "ERR_INVALID_ARG_TYPE", "concat of a long sparse array");
eq(Buffer.alloc(5, "ab").toString(), "ababa", "alloc with a fill");
deepEq([...Buffer.from(Buffer.from([1, 2]).toJSON())], [1, 2], "from(toJSON())");
const arrayBuffer = new ArrayBuffer(8);
const shared = Buffer.from(arrayBuffer, 2, 4);
shared[0] = 9;
eq(new Uint8Array(arrayBuffer)[2], 9, "from(arrayBuffer) shares memory");
eq(Buffer.from(new String("str")).toString(), "str", "from(valueOf)");
throws(() => Buffer.from(42), "ERR_INVALID_ARG_TYPE", "from(number) throws");
throws(() => Buffer.from("x", "nope"), "ERR_UNKNOWN_ENCODING", "unknown encoding");
deepEq([...Buffer.alloc(3, 1)], [1, 1, 1], "alloc with a number fill");
eq(Buffer.allocUnsafe(2).length, 2, "allocUnsafe");
throws(() => Buffer.alloc(-1), "ERR_OUT_OF_RANGE", "negative size");
eq(kMaxLength, Number.MAX_SAFE_INTEGER, "kMaxLength is Node's");
eq(
  throws(() => Buffer.allocUnsafe(-1), "ERR_OUT_OF_RANGE", "allocUnsafe of a negative size").message,
  'The value of "size" is out of range. It must be >= 0 && <= 9007199254740991. Received -1',
  "size checks report Node's bound",
);
eq(
  throws(() => Buffer.concat([Buffer.alloc(1)], 2 ** 53), "ERR_OUT_OF_RANGE", "concat beyond kMaxLength").message,
  'The value of "length" is out of range. It must be >= 0 && <= 9007199254740991. Received 9_007_199_254_740_992',
  "concat reports Node's bound",
);
for (const [create, error] of [
  [() => Buffer.alloc(2 ** 32), "Array buffer allocation failed"],
  [() => Buffer(2 ** 32), "Array buffer allocation failed"],
  [() => Buffer.from({ length: 2 ** 32 }), "Array buffer allocation failed"],
  [() => Buffer.alloc(2 ** 32, 1), "ERR_MEMORY_ALLOCATION_FAILED"],
  [() => Buffer.allocUnsafe(2 ** 32), "ERR_MEMORY_ALLOCATION_FAILED"],
  [() => Buffer.allocUnsafeSlow(2 ** 32), "ERR_MEMORY_ALLOCATION_FAILED"],
  [() => Buffer.concat([Buffer.alloc(1)], 2 ** 32), "ERR_MEMORY_ALLOCATION_FAILED"],
]) {
  const thrown = throws(create, RangeError, `${create} beyond the allocation limit`);
  eq(thrown.code ?? thrown.message, error, `${create} fails as Node's allocation does`);
}
eq(Buffer(3).length, 3, "Buffer(size) without new");
eq(new Buffer("ab").toString(), "ab", "new Buffer(string)");

// Slicing and copying.
const source = Buffer.from("abcdef");
const view = source.subarray(1, -1);
eq(view.toString(), "bcde", "subarray with a negative end");
view[0] = 0x42;
eq(source.toString(), "aBcdef", "subarray shares memory");
eq(Buffer.isBuffer(view), true, "subarray is a Buffer");
const target = Buffer.alloc(4);
eq(Buffer.from("xyz").copy(target, 1), 3, "copy returns the bytes copied");
deepEq([...target], [0, 120, 121, 122], "copy");
eq(source.toString("utf8", 1, 3), "Bc", "toString with a range");

// Writing, filling and searching.
const written = Buffer.alloc(6);
eq(written.write("héllo", 1), 5, "write returns bytes written");
eq(written.write("é", 5), 0, "a character that doesn't fit isn't split");
eq(written.toString("utf8", 1), "héll", "write");
const ropeTarget = Buffer.alloc(16);
eq(ropeTarget.write("ab".repeat(3) + "ü"), 8, "write of a rope as UTF-8");
eq(ropeTarget.toString("utf8", 0, 8), "abababü", "the written rope");
eq(Buffer.alloc(5).fill("ab", 1).toString(), "\u0000abab", "fill");
const haystack = Buffer.from("this is a buffer");
eq(haystack.indexOf("is"), 2, "indexOf string");
eq(haystack.indexOf("is", 3), 5, "indexOf with offset");
eq(haystack.lastIndexOf("is"), 5, "lastIndexOf");
eq(haystack.indexOf(Buffer.from("a b")), 8, "indexOf buffer");
eq(haystack.indexOf(0x62), 10, "indexOf number");

// UTF-16LE matches start at even positions, including where they overlap a match at an odd one.
const utf16 = (text) => Buffer.from(text, "utf16le");
eq(utf16("file.txt\0").indexOf("\0", 0, "utf16le"), 16, "UTF-16LE indexOf of a NUL");
eq(utf16("file.txt\0").includes("\0", 0, "utf16le"), true, "UTF-16LE includes of a NUL");
eq(utf16("A\0").indexOf(utf16("\0"), 0, "utf16le"), 2, "UTF-16LE indexOf of a Buffer");
eq(utf16("\u4141\u4241").lastIndexOf("\u4141", undefined, "utf16le"), 0, "UTF-16LE lastIndexOf");
eq(utf16("\u6241".repeat(3)).indexOf("\u4162", 0, "utf16le"), -1, "UTF-16LE indexOf with matches at odd positions only");
{
  // Every text of up to five of these units, whose bytes overlap in all ways, is searched for every
  // shorter one.
  const units = ["\u4141", "\u4142", "\u4241"];
  const texts = [[""]];
  for (let length = 1; length <= 5; length++) {
    texts.push(texts[length - 1].flatMap((text) => units.map((unit) => text + unit)));
  }
  const needles = texts.slice(1, 4).flat();
  for (const text of texts[5]) {
    const buffer = utf16(text);
    for (const needle of needles) {
      const [first, last] = [text.indexOf(needle), text.lastIndexOf(needle)];
      if (buffer.indexOf(needle, 0, "utf16le") !== (first < 0 ? -1 : 2 * first)) throw new Error(`indexOf ${escape(needle)} in ${escape(text)}`);
      if (buffer.lastIndexOf(needle, undefined, "utf16le") !== (last < 0 ? -1 : 2 * last)) throw new Error(`lastIndexOf ${escape(needle)} in ${escape(text)}`);
    }
  }
}

// The `*Write` methods. UTF-8, Latin-1 and ASCII check the range of `offset` and `length` before
// truncating them, and the others clamp `length` and reject a negative index, as Node.js does.
const writeResult = (method, text, ...args) => {
  const target = Buffer.alloc(4);
  try {
    return [target[method](text, ...args), target.toString("hex")];
  } catch (error) {
    return [error.code, error.message];
  }
};
const outOfBounds = (name) => ["ERR_BUFFER_OUT_OF_BOUNDS", `"${name}" is outside of buffer bounds`];
deepEq(writeResult("utf8Write", "abc", 0, 100), outOfBounds("length"), "utf8Write rejects a long length");
deepEq(writeResult("utf8Write", "abc", NaN), [0, "00000000"], "utf8Write with a NaN offset writes nothing");
deepEq(writeResult("latin1Write", "abc", -0.5), outOfBounds("offset"), "latin1Write checks offsets before truncating");
deepEq(writeResult("asciiWrite", "abc", 1.7, 1.9), [1, "00610000"], "asciiWrite truncates");
deepEq(writeResult("base64Write", "YWJj", 0, 100), [3, "61626300"], "base64Write clamps the length");
deepEq(writeResult("hexWrite", "616263", 1, Infinity), [3, "00616263"], "hexWrite clamps an infinite length");
deepEq(writeResult("ucs2Write", "ab", 0, 100), [4, "61006200"], "ucs2Write clamps the length");
deepEq(writeResult("hexWrite", "6162", -1), ["ERR_OUT_OF_RANGE", "Index out of range"], "hexWrite rejects a negative offset");
deepEq(writeResult("base64urlWrite", "YWJj", 0, -1), ["ERR_OUT_OF_RANGE", "Index out of range"], "base64urlWrite rejects a negative length");
deepEq(writeResult("hexWrite", "6162", 5), outOfBounds("offset"), "hexWrite rejects an offset past the end");
deepEq(writeResult("utf8Write", 5, -1), outOfBounds("offset"), "utf8Write checks the range before the string");
deepEq(writeResult("hexWrite", 5, -1), ["ERR_INVALID_ARG_TYPE", "argument must be a string"], "hexWrite checks the string first");
deepEq(writeResult("write", 5), ["ERR_INVALID_ARG_TYPE", "argument must be a string"], "write of a number");

eq(throws(() => Buffer.alloc(8).writeBigInt64LE(1, 0), TypeError, "BigInt writes take a bigint").code, undefined, "BigInt writes throw a plain TypeError");

eq(isUtf8(new SharedArrayBuffer(1)) && isAscii(new SharedArrayBuffer(1)), true, "isUtf8 and isAscii of a SharedArrayBuffer");
throws(() => isUtf8(new DataView(new ArrayBuffer(1))), "ERR_INVALID_ARG_TYPE", "isUtf8 rejects a DataView");
eq(Buffer.byteLength(new SharedArrayBuffer(4)), 4, "byteLength of a SharedArrayBuffer");
eq(Buffer.poolSize, 65536, "poolSize");

// Node.js reads each element of the list twice, once to validate it and once to copy it.
{
  let reads = 0;
  const list = [Buffer.from("x")];
  Object.defineProperty(list, 1, { get: () => (reads++, Buffer.from("ab")) });
  eq(Buffer.concat(list).toString(), "xab", "concat of a getter element");
  eq(reads, 2, "concat reads each element twice");
  eq(Buffer.concat([Buffer.from("ab"), Buffer.from("cd")], 3).toString(), "abc", "concat truncates");
  eq(Buffer.concat([Buffer.from("ab")], 4).toString("hex"), "61620000", "concat zero-fills");
}

// `valueOf` and `toString` edge cases.
eq(throws(() => Buffer.from({ valueOf: 1, length: 2 }), TypeError, "a non-function valueOf").message, "value.valueOf is not a function", "a truthy non-function valueOf is called");
deepEq([...Buffer.from({ valueOf: 0, length: 1 })], [0], "a falsy valueOf is skipped");
eq(Buffer.prototype.toString.call(new Uint16Array([0x6261, 0x6463]), "latin1"), "ab", "toString of a Uint16Array reads this.length bytes");
eq(throws(() => Buffer.from("a").toString({}), "ERR_UNKNOWN_ENCODING", "an object encoding").message, "Unknown encoding: {}", "an unknown encoding is formatted with %s");
eq(throws(() => Buffer.from("a").toString([1, 2]), "ERR_UNKNOWN_ENCODING", "an array encoding").message, "Unknown encoding: [ 1, 2 ]", "an unknown array encoding is inspected");
throws(() => Buffer.from("hello").utf8Slice(100, 200), "ERR_OUT_OF_RANGE", "utf8Slice checks end after an out-of-range start");
eq(Buffer.from("hello").utf8Slice(100), "", "utf8Slice from past the end");
eq(Buffer.from("hello").latin1Slice(7, 6), "", "latin1Slice of an empty range past the end");
deepEq([...Buffer.alloc(7).fill("abc", 1, 6)], [0, 97, 98, 99, 97, 98, 0], "fill repeats a pattern in a range");
deepEq([Buffer.isEncoding("Utf-16LE"), Buffer.isEncoding("BASE64URL"), Buffer.isEncoding("utf8\u0100"), Buffer.isEncoding("base64url1")], [true, true, false, false], "isEncoding ignores case and rejects longer names");

// Node.js assigns Buffer's methods, so they are enumerable, which libraries such as safer-buffer
// copy with `for...in`.
const statics = Object.keys(Buffer);
for (const name of ["from", "alloc", "allocUnsafe", "isBuffer", "concat", "byteLength", "of"]) {
  eq(statics.includes(name), true, `Buffer.${name} is enumerable`);
}
eq(Object.keys(Buffer.prototype).includes("readUInt8"), true, "prototype methods are enumerable");
eq(Object.keys(Buffer.prototype).includes("constructor"), false, "constructor isn't");
deepEq([...Buffer.of(1, 2, 257)], [1, 2, 1], "Buffer.of");

// `Blob` and `File` are the globals, which Koa checks response bodies against.
eq(BlobExport, globalThis.Blob, "Blob is the global's");
eq(FileExport, globalThis.File, "File is the global's");
{
  const blob = new Blob(["ab", Buffer.from("cd"), new Blob(["e"])], { type: "Text/Plain" });
  eq(blob.size, 5, "Blob size");
  eq(blob.type, "text/plain", "Blob type");
  eq(await blob.text(), "abcde", "Blob text");
  eq(await blob.slice(1, -1).text(), "bcd", "Blob slice");
  eq(Buffer.from(await blob.arrayBuffer()).toString(), "abcde", "Blob arrayBuffer");
  const chunks = [];
  for await (const chunk of blob.stream()) chunks.push(Buffer.from(chunk));
  eq(Buffer.concat(chunks).toString(), "abcde", "Blob stream");
  const file = new File([blob], "name.txt", { lastModified: 42 });
  eq(file instanceof Blob, true, "File extends Blob");
  eq(`${file.name} ${file.size} ${file.lastModified}`, "name.txt 5 42", "File attributes");
  const response = new Response(blob);
  eq(response.headers.get("content-type"), "text/plain", "a Blob body's content type");
  eq(await response.text(), "abcde", "a Blob body");
}

// `ERR_INVALID_ARG_TYPE` describes objects as Node's `determineSpecificType` does.
eq(throws(() => Buffer.alloc(Object.create(null)), "ERR_INVALID_ARG_TYPE").message.endsWith("Received [Object: null prototype] {}"), true, "an object without a prototype");
eq(throws(() => Buffer.alloc({ constructor: { name: "" } }), "ERR_INVALID_ARG_TYPE").message.endsWith("Received an instance of "), true, "a constructor with an empty name");
eq(throws(() => Buffer.alloc({ constructor: {} }), "ERR_INVALID_ARG_TYPE").message.endsWith("Received [Object]"), true, "a constructor without a name");

// `Buffer.from` views a `SharedArrayBuffer` without copying it.
const sharedMemory = new SharedArrayBuffer(4);
const sharedView = Buffer.from(sharedMemory, 1, 2);
sharedView[0] = 7;
deepEq([...new Uint8Array(sharedMemory)], [0, 7, 0, 0], "Buffer.from(sharedArrayBuffer) shares its memory");
eq(sharedView.buffer, sharedMemory, "the Buffer's buffer is the SharedArrayBuffer");
eq(Buffer.from(new DataView(sharedMemory)).length, 0, "Buffer.from of a DataView of a SharedArrayBuffer");
const growable = new SharedArrayBuffer(4, { maxByteLength: 16 });
Buffer.from(growable, 1, 2)[0] = 7;
deepEq([...Buffer.from(growable)], [0, 7, 0, 0], "Buffer.from of a growable SharedArrayBuffer");
const sharedPart = Buffer.from(sharedMemory).subarray(1, 3);
sharedPart[1] = 8;
deepEq([...new Uint8Array(sharedMemory)], [0, 7, 8, 0], "subarray of a Buffer shares a SharedArrayBuffer's memory");

// `TextEncoder.encodeInto` writes into a view of a `SharedArrayBuffer`, and `TextDecoder.decode`
// reads one.
{
  const view = new Uint8Array(new SharedArrayBuffer(4), 1);
  deepEq(new TextEncoder().encodeInto("abcd", view), { read: 3, written: 3 }, "encodeInto a SharedArrayBuffer");
  deepEq([...new Uint8Array(view.buffer)], [0, 97, 98, 99], "the bytes encodeInto wrote");
  eq(new TextDecoder().decode(view) + new TextDecoder().decode(view.buffer), "abc\0abc", "decode a SharedArrayBuffer");
}

// Byte streams throw a `TypeError` for a view of a `SharedArrayBuffer`, whose memory they can't
// transfer.
{
  const view = new Uint8Array(new SharedArrayBuffer(8));
  const errors = [];
  const attempt = async (call) => errors.push(await call().then(() => "none", (error) => error.name));
  const byteStream = (source) => new ReadableStream({ type: "bytes", ...source });
  await attempt(async () => byteStream().getReader({ mode: "byob" }).read(view));
  await attempt(async () => byteStream({ start: (controller) => controller.enqueue(view) }));
  const pull = (controller) => controller.byobRequest.respondWithNewView(view);
  await attempt(async () => byteStream({ pull, autoAllocateChunkSize: 8 }).getReader().read());
  deepEq(errors, ["TypeError", "TypeError", "TypeError"], "byte streams and views of a SharedArrayBuffer");
}

// `Buffer.from` takes objects of type `object` only, and reads the properties of a `toJSON` object in
// Node.js's order.
throws(() => Buffer.from(function (a, b) {}), "ERR_INVALID_ARG_TYPE", "Buffer.from(function)");
const reads = [];
const recorded = (target) =>
  new Proxy(target, {
    get(target, key, receiver) {
      reads.push(String(key));
      return Reflect.get(target, key, receiver);
    },
  });
deepEq([...Buffer.from(recorded({ type: "Buffer", data: [1, 2] }))], [1, 2], "Buffer.from of toJSON's object");
deepEq(reads.filter((key) => key !== "valueOf"), ["length", "buffer", "type", "data"], "the properties Buffer.from reads");
reads.length = 0;
Buffer.from(recorded({ length: 1, 0: 1 }));
eq(reads.includes("buffer"), false, "an array-like's buffer isn't read");

// `Buffer.concat` and `toJSON`'s `data` accept proxies of arrays, as Node.js's `ArrayIsArray` does.
deepEq([...Buffer.concat(new Proxy([Buffer.from([7])], {}))], [7], "Buffer.concat of a proxy");
deepEq([...Buffer.from({ type: "Buffer", data: new Proxy([1, 2], {}) })], [1, 2], "Buffer.from of a proxy's data");

// `FastBuffer.prototype` is neither writable nor configurable, as a class's is.
{
  const { writable, configurable } = Object.getOwnPropertyDescriptor(Buffer[Symbol.species], "prototype");
  deepEq([writable, configurable], [false, false], "FastBuffer.prototype");
}

// `transcode` takes `undefined`, `null` and `""` as UTF-8.
for (const encoding of [undefined, null, ""]) {
  eq(transcode(Buffer.from("é"), encoding, "latin1").toString("hex"), "e9", `transcode from ${encoding}`);
  eq(transcode(Buffer.from("é", "latin1"), "latin1", encoding).toString("hex"), "c3a9", `transcode to ${encoding}`);
}
eq(throws(() => transcode(Buffer.from("a"), "hex", "latin1"), Error).code, "U_ILLEGAL_ARGUMENT_ERROR", "transcode from hex");

// The functions of `Buffer` are constructors, as the functions Node.js assigns to it are.
deepEq([new Buffer.alloc(2).length, new Buffer.from("abc").toString(), new Buffer.concat([]).length], [2, "abc", 0], "new");
