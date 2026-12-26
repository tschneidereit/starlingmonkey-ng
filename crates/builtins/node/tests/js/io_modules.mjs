// The parts of `node:http`, `node:net`, `node:tty` and `console` that do no I/O.

import httpCommon from "node:_http_common";
import http, { METHODS, STATUS_CODES, validateHeaderName, validateHeaderValue } from "node:http";
import { isIP, isIPv6 } from "node:net";
import tty, { isatty } from "node:tty";
import { eq, throws } from "./harness.mjs";

eq(http.METHODS, METHODS, "default export");
eq(STATUS_CODES[404], "Not Found", "STATUS_CODES");
eq(STATUS_CODES[418], "I'm a Teapot", "STATUS_CODES 418");
validateHeaderName("x-custom");
throws(() => validateHeaderName("bad name"), "ERR_INVALID_HTTP_TOKEN", "header names are tokens");
throws(() => validateHeaderName(""), "ERR_INVALID_HTTP_TOKEN", "header names aren't empty");
validateHeaderValue("x-custom", "value\twith tab");
throws(() => validateHeaderValue("x-custom", undefined), "ERR_HTTP_INVALID_HEADER_VALUE", "header values are defined");
throws(() => validateHeaderValue("x-custom", "line\nbreak"), "ERR_INVALID_CHAR", "header values have no control characters");

eq(isIP("127.000.000.001"), 0, "leading zeros");
eq(isIPv6("fe80::1%"), false, "an empty zone ID");

eq(isatty(99), false, "file descriptors other than the standard streams aren't terminals");
eq(typeof isatty(1), "boolean", "isatty");
eq(isatty(Symbol()), false, "isatty of a symbol is false without converting it");
eq(isatty({ valueOf() { throw new Error("converted"); } }), false, "isatty doesn't convert objects");
for (const fd of [undefined, -1, 1.5, "0", 2 ** 31]) {
  throws(() => new tty.ReadStream(fd), "ERR_INVALID_FD", `ReadStream(${String(fd)})`);
}

// `_http_common`'s checks convert their argument to a string, which can throw.
throws(() => httpCommon._checkIsHttpToken(Symbol()), TypeError, "_checkIsHttpToken(symbol)");
eq(httpCommon._checkIsHttpToken("x-token"), true, "_checkIsHttpToken");

// `console.assert` prefixes a string first argument, and puts `Assertion failed` before others.
{
  const lines = [];
  const stream = { write: (text) => lines.push(text) };
  const logger = new console.Console(stream);
  logger.assert(false, { a: 1 });
  logger.assert(false, "message %s", "x");
  logger.assert(false, Symbol("s"));
  logger.assert(false);
  logger.assert(true, "not shown");
  eq(
    lines.join(""),
    "Assertion failed { a: 1 }\nAssertion failed: message x\nAssertion failed Symbol(s)\nAssertion failed\n",
    "console.assert",
  );
}
