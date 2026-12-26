// `node:string_decoder`, beyond what Node.js's `test-string-decoder-end.js` checks.

import { StringDecoder } from "node:string_decoder";
import { eq, throws } from "./harness.mjs";

const utf8 = new StringDecoder("utf8");
eq(utf8.encoding, "utf8", "encoding");
eq(utf8.write("text"), "text", "strings pass through");

throws(() => new StringDecoder("nope"), "ERR_UNKNOWN_ENCODING", "unknown encoding");
throws(() => new StringDecoder({ toString() { return "hex"; } }), "ERR_UNKNOWN_ENCODING", "a non-string encoding");
eq(throws(() => new StringDecoder({}), "ERR_UNKNOWN_ENCODING", "an object encoding").message, "Unknown encoding: {}", "an unknown encoding is formatted with %s");

// Constructors that call `StringDecoder` on themselves, as iconv-lite's do.
function Wrapper(encoding) {
  StringDecoder.call(this, encoding);
}
Wrapper.prototype = StringDecoder.prototype;
const wrapped = new Wrapper("utf8");
eq(wrapped.encoding, "utf8", "encoding of a decoder initialized by call");
const euro = Buffer.from("€");
eq(wrapped.write(euro.subarray(0, 2)) + wrapped.end(euro.subarray(2)), "€", "a called decoder decodes");
throws(() => StringDecoder.prototype.write.call({}, Buffer.from("a")), "ERR_INVALID_THIS", "methods need a decoder");
eq(Object.keys(new StringDecoder()).includes("encoding"), true, "encoding is an own property");

// Small typed arrays keep their bytes inline, where a GC can move them.
const inline = new StringDecoder("utf8");
for (let i = 0; i < 50; i++) {
  eq(inline.write(new Uint8Array([0x68, 0xc3, 0xa9, 0x6c])), "hél", "decoding a small typed array");
}

// `write` checks its argument before `this`, as Node.js's does.
throws(() => StringDecoder.prototype.write.call({}, 1), "ERR_INVALID_ARG_TYPE", "write checks the chunk first");

// The legacy `text` slices strings too.
eq(new StringDecoder("utf8").text("abc", 1), "bc", "text slices a string");

// `end` returns what an overridden `write` returns.
class Numbers extends StringDecoder {
  write() {
    return 42;
  }
}
eq(new Numbers().end(Buffer.from("a")), 42, "end returns the result of write");
const partial = new Numbers();
StringDecoder.prototype.write.call(partial, Buffer.from([0xe2]));
eq(partial.end(Buffer.from("a")), "42�", "end appends the buffered bytes to a converted result");
