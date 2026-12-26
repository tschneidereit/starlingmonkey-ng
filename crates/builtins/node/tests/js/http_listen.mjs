// `http.Server` accepting connections itself, as with `--node-http-listen`: requests from
// `http.request` and raw requests over `net` sockets, the response wire format, keep-alive and
// pipelining, `Expect: 100-continue`, `upgrade` and `clientError`.

import http, { IncomingMessage, Server, ServerResponse } from "node:http";
import net from "node:net";
import { pipeline, Readable, Transform } from "node:stream";
import { eq, deepEq, once, within } from "./harness.mjs";

const listen = async (server) => {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return server.address().port;
};
const read = (stream) =>
  new Promise((resolve, reject) => {
    const chunks = [];
    stream.on("data", (chunk) => chunks.push(chunk));
    stream.on("end", () => resolve(Buffer.concat(chunks).toString("latin1")));
    stream.on("error", reject);
  });
// The bytes a server sends back for the raw request `request`, until it closes the connection,
// with the `Date` header's value replaced by `-`.
const exchange = async (port, request) => {
  const socket = net.connect(port, "127.0.0.1");
  await once(socket, "connect");
  socket.write(request);
  const chunks = [];
  socket.on("data", (chunk) => chunks.push(chunk));
  await within(once(socket, "close"), "raw exchange");
  return Buffer.concat(chunks).toString("latin1").replace(/Date: [^\r]*\r\n/g, "Date: -\r\n");
};

eq(new Server() instanceof net.Server, true, "http.Server extends net.Server");

// A request from `http.request`, with a body, and a response with set and written headers.
{
  const server = http.createServer(async (req, res) => {
    const body = await read(req);
    res.setHeader("X-Set", ["a", "b"]);
    res.statusCode = 201;
    res.setHeader("X-Mixed-Case", "1");
    res.end(JSON.stringify({
      method: req.method,
      url: req.url,
      version: req.httpVersion,
      body,
      dup: req.headers["x-dup"],
      raw: req.rawHeaders.filter((_, index) => index % 2 === 0).map((name) => name.toLowerCase()).filter((name) => name.startsWith("x-")),
      complete: req.complete,
      incoming: req instanceof IncomingMessage && res instanceof ServerResponse,
    }));
  });
  const port = await listen(server);
  eq(typeof port === "number" && port > 0, true, "address() reports the port of listen(0)");
  const request = http.request({
    host: "127.0.0.1",
    port,
    method: "POST",
    path: "/submit?x=1",
    headers: { "X-Dup": ["1", "2"], "X-Case": "y" },
  });
  request.end("hello");
  const [response] = await within(once(request, "response"), "response");
  const echoed = JSON.parse(await read(response));
  deepEq(
    [echoed.method, echoed.url, echoed.version, echoed.body, echoed.dup, echoed.raw, echoed.complete, echoed.incoming],
    ["POST", "/submit?x=1", "1.1", "hello", "1, 2", ["x-dup", "x-dup", "x-case"], true, true],
    "the request the server parsed",
  );
  deepEq([response.statusCode, response.statusMessage], [201, "Created"], "status");
  deepEq(response.headers["x-set"], "a, b", "array header values are separate lines");
  eq(response.headers["x-mixed-case"], "1", "set headers");
  eq(response.headers["content-length"], String(Buffer.byteLength(JSON.stringify(echoed))), "end() with the whole body sets Content-Length");
  server.close();
  await within(once(server, "close"), "server close");
}

// The wire format of responses to raw requests: chunked bodies, HEAD, 204, HTTP/1.0, pipelining
// and trailers.
{
  const server = http.createServer((req, res) => {
    switch (req.url) {
      case "/chunked":
        res.write("one");
        res.addTrailers({ "X-Trailer": "t" });
        res.end("two");
        break;
      case "/raw":
        res.end(JSON.stringify([req.rawHeaders, req.headers]));
        break;
      case "/empty":
        res.writeHead(204, { "X-A": "1" });
        res.end("dropped");
        break;
      default:
        res.end(`${req.method} ${req.url} ${req.httpVersion}`);
    }
  });
  const port = await listen(server);
  eq(
    await exchange(port, "GET /chunked HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"),
    "HTTP/1.1 200 OK\r\nDate: -\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n3\r\none\r\n3\r\ntwo\r\n0\r\nX-Trailer: t\r\n\r\n",
    "chunked responses and trailers",
  );
  const raw = await exchange(port, "GET /raw HTTP/1.1\r\nHost: x\r\nX-Dup: 1\r\nx-DUP: 2\r\nCookie: a\r\ncookie: b\r\nAge: 1\r\nage: 2\r\nConnection: close\r\n\r\n");
  deepEq(
    JSON.parse(raw.slice(raw.indexOf("\r\n\r\n") + 4)),
    [
      ["Host", "x", "X-Dup", "1", "x-DUP", "2", "Cookie", "a", "cookie", "b", "Age", "1", "age", "2", "Connection", "close"],
      { host: "x", "x-dup": "1, 2", cookie: "a; b", age: "1", connection: "close" },
    ],
    "rawHeaders keep the names as sent, and headers join duplicates as Node.js does",
  );
  eq(
    await exchange(port, "HEAD /head HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"),
    "HTTP/1.1 200 OK\r\nDate: -\r\nConnection: close\r\n\r\n",
    "HEAD responses have no body",
  );
  eq(
    await exchange(port, "GET /empty HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n"),
    "HTTP/1.1 204 No Content\r\nX-A: 1\r\nDate: -\r\nConnection: close\r\n\r\n",
    "204 responses have no body",
  );
  eq(
    await exchange(port, "GET /old HTTP/1.0\r\n\r\n"),
    "HTTP/1.1 200 OK\r\nDate: -\r\nConnection: close\r\n\r\nGET /old 1.0",
    "HTTP/1.0 requests close the connection",
  );
  eq(
    await exchange(port, "GET /1 HTTP/1.1\r\nHost: x\r\n\r\nPOST /2 HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\nab\r\n0\r\n\r\n"),
    "HTTP/1.1 200 OK\r\nDate: -\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\nContent-Length: 10\r\n\r\nGET /1 1.1" +
      "HTTP/1.1 200 OK\r\nDate: -\r\nConnection: close\r\nContent-Length: 11\r\n\r\nPOST /2 1.1",
    "pipelined requests get their responses in order",
  );
  eq(
    await exchange(port, "GET / HTTP/1.1\r\n\r\n"),
    "HTTP/1.1 400 Bad Request\r\nConnection: close\r\nDate: -\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
    "HTTP/1.1 requests need a Host header",
  );
  server.close();
}

// A handler whose pipeline from the request fails can still respond.
{
  const server = http.createServer((req, res) => {
    const refuse = new Transform({ transform: (chunk, encoding, callback) => callback(new Error("limit")) });
    pipeline(req, refuse, (error) => {
      res.statusCode = 413;
      res.end(error.message);
    });
  });
  const port = await listen(server);
  const response = await exchange(
    port,
    "POST / HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: 3\r\n\r\nabc",
  );
  eq(response.startsWith("HTTP/1.1 413") && response.endsWith("limit"), true, `failed pipeline: ${response}`);
  server.close();
}

// `Expect: 100-continue`, `upgrade` and `clientError`.
{
  const server = http.createServer(async (req, res) => {
    res.end(await read(req));
  });
  const errors = [];
  server.on("clientError", (error, socket) => {
    errors.push([error.code, error.bytesParsed, String(error.rawPacket)]);
    socket.end("HTTP/1.1 400 Bad Request\r\n\r\n");
  });
  server.on("upgrade", (req, socket, head) => {
    socket.end(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: ${req.headers.upgrade}\r\n\r\n${head}`);
  });
  const port = await listen(server);
  eq(
    await exchange(port, "POST / HTTP/1.1\r\nHost: x\r\nExpect: 100-continue\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"),
    "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nDate: -\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok",
    "100 Continue before the response",
  );
  eq(
    await exchange(port, "GET / HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: test\r\n\r\nrest"),
    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: test\r\n\r\nrest",
    "upgrade gets the socket and the bytes after the head",
  );
  eq(await exchange(port, "FOO / HTTP/1.1\r\n\r\n"), "HTTP/1.1 400 Bad Request\r\n\r\n", "clientError");
  deepEq(errors, [["HPE_INVALID_METHOD", 1, "FOO / HTTP/1.1\r\n\r\n"]], "the parse error");
  server.close();
  await within(once(server, "close"), "server close");
}

// The parser rejects a line feed without a carriage return in a request head, in chunked trailers,
// and in a response head, with `llhttp`'s strict errors.
{
  // A parse error in the trailers aborts the request, whose body `read` then rejects.
  const server = http.createServer((req, res) => read(req).then(() => res.end(), () => {}));
  const errors = [];
  server.on("clientError", (error, socket) => {
    errors.push([error.code, error.bytesParsed]);
    socket.end("HTTP/1.1 400 Bad Request\r\n\r\n");
  });
  const port = await listen(server);
  const chunked = "POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nab\r\n0\r\n";
  for (const request of [
    "GET / HTTP/1.1\r\nHost: a\nX-A: b\r\n\r\n",
    "GET / HTTP/1.1\r\nHost: a\r\n\n",
    `${chunked}X-T: v\n\r\n`,
    `${chunked}\n`,
  ]) {
    eq(await exchange(port, request), "HTTP/1.1 400 Bad Request\r\n\r\n", `rejects ${JSON.stringify(request)}`);
  }
  deepEq(
    errors,
    [["HPE_CR_EXPECTED", 23], ["HPE_INVALID_HEADER_TOKEN", 26], ["HPE_CR_EXPECTED", 72], ["HPE_INVALID_HEADER_TOKEN", 67]],
    "the errors of line feeds without a carriage return",
  );
  server.close();
  await within(once(server, "close"), "server close");

  const responses = ["HTTP/1.1 200 OK\r\nX-A: b\nContent-Length: 0\r\n\r\n", "HTTP/1.1 200 OK\nContent-Length: 0\r\n\r\n"];
  const raw = net.createServer((socket) => socket.end(responses.shift()));
  const rawPort = await listen(raw);
  const responseErrors = [];
  for (let i = 0; i < 2; i++) {
    const request = http.get({ port: rawPort, host: "127.0.0.1", agent: false });
    const [error] = await within(once(request, "error"), "a response head with a bare line feed");
    responseErrors.push([error.code, error.reason, error.bytesParsed]);
  }
  deepEq(
    responseErrors,
    [
      ["HPE_CR_EXPECTED", "Missing expected CR after header value", 23],
      ["HPE_CR_EXPECTED", "Missing expected CR after response line", 16],
    ],
    "the responses' parse errors",
  );
  raw.close();
}

// Request targets, chunk extensions, framing headers and trailers are checked as `llhttp` checks
// them in its strict mode, with its error codes, reasons and positions.
{
  const server = http.createServer((req, res) => {
    req.resume();
    res.setHeader("Connection", "close");
    req.on("end", () => res.end(`${req.url} ${req.rawTrailers.length / 2}`));
  });
  server.on("clientError", (error, socket) => {
    socket.end(`HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n${error.code} ${error.reason} ${error.bytesParsed}`);
  });
  const port = await listen(server);
  const get = (target) => `GET ${target} HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n`;
  const chunked = (body) => `POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\n\r\n${body}`;
  const te = (value) => `POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: ${value}\r\n\r\n1\r\nx\r\n0\r\n\r\n`;
  const cases = [
    [get(" /"), "/ 0"],
    [get("/ "), "/ 0"],
    [get("http://a/b?c#d"), "http://a/b?c#d 0"],
    [get("foo"), "HPE_INVALID_URL Invalid characters in url 8"],
    [get("?x"), "HPE_INVALID_URL Unexpected start char in url 4"],
    [get("a:b"), "HPE_INVALID_URL Unexpected char in url schema 6"],
    [get("http://a#"), "HPE_INVALID_URL Unexpected char in url server 12"],
    [chunked('1;a="b\\"c";d\r\nx\r\n0\r\n\r\n'), "/ 0"],
    [chunked("1; a=b\r\nx\r\n0\r\n\r\n"), "HPE_STRICT Invalid character in chunk extensions 59"],
    [chunked("1;a=\x01\r\nx\r\n0\r\n\r\n"), "HPE_STRICT Invalid character in chunk extensions value 61"],
    [chunked('1;a="b"c\r\nx\r\n0\r\n\r\n'), "HPE_STRICT Invalid character in chunk extensions quote value 63"],
    [chunked("1\nx\r\n0\r\n\r\n"), "HPE_CR_EXPECTED Missing expected CR after chunk size 58"],
    [
      "POST / HTTP/1.1\r\nHost: a\r\nTransfer-Encoding: chunked\r\nContent-Length: 1\r\n\r\n",
      "HPE_INVALID_CONTENT_LENGTH Content-Length can't be present with Transfer-Encoding 69",
    ],
    [
      "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n",
      "HPE_INVALID_TRANSFER_ENCODING Transfer-Encoding can't be present with Content-Length 63",
    ],
    [chunked(`1\r\nx\r\n0\r\n${"A: b\r\n".repeat(1000)}\r\n`), "/ 1000"],
    [chunked(`1\r\nx\r\n0\r\n${"A: b\r\n".repeat(1001)}\r\n`), "HPE_HEADER_OVERFLOW Header overflow 6067"],
    [te("\xa0chunked"), "HPE_INVALID_TRANSFER_ENCODING Request has invalid `Transfer-Encoding` 58"],
    [te("chunked\t"), "HPE_INVALID_TRANSFER_ENCODING Request has invalid `Transfer-Encoding` 57"],
    [te("gzip , chunked "), "/ 0"],
    [te(""), "HPE_INVALID_TRANSFER_ENCODING Empty Transfer-Encoding 47"],
    [
      chunked("1\r\nx\r\n0\r\nContent-Length: 2\r\n\r\n"),
      "HPE_INVALID_CONTENT_LENGTH Content-Length can't be present with Transfer-Encoding 80",
    ],
    [
      chunked("1\r\nx\r\n0\r\nTransfer-Encoding: chunked\r\n\r\n"),
      "HPE_INVALID_TRANSFER_ENCODING Invalid `Transfer-Encoding` header value 85",
    ],
    [chunked("1;\r\nx\r\n0\r\n\r\n"), "HPE_STRICT Invalid character in chunk extensions 59"],
    [chunked("1;a;\r\nx\r\n0\r\n\r\n"), "HPE_STRICT Invalid character in chunk extensions 61"],
    [chunked("1;;a\r\nx\r\n0\r\n\r\n"), "/ 0"],
    [chunked(`1;a=${"b".repeat(16383)}\r\nx\r\n0\r\n\r\n`), "/ 0"],
    [chunked(`1;a=${"b".repeat(16384)}\r\nx\r\n0\r\n\r\n`), "HPE_CHUNK_EXTENSIONS_OVERFLOW Chunk extensions overflow 16445"],
  ];
  for (const [request, expected] of cases) {
    const response = await exchange(port, request);
    eq(response.slice(response.indexOf("\r\n\r\n") + 4), expected, `the reply to ${JSON.stringify(request.slice(0, 60))}`);
  }
  server.close();
  await within(once(server, "close"), "server close");
}

// A 204 response and a 1xx response have no body with any framing headers, and keep a keep-alive
// agent's connection open for the next response.
{
  const responses = [
    "HTTP/1.1 204 No Content\r\nContent-Length: 38\r\n\r\n",
    "HTTP/1.1 103 Early Hints\r\nTransfer-Encoding: gzip\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecond",
  ];
  const raw = net.createServer((socket) => {
    socket.on("data", () => {
      if (responses.length > 0) socket.write(responses.shift());
    });
  });
  const port = await listen(raw);
  const agent = new http.Agent({ keepAlive: true, maxSockets: 1 });
  const events = [];
  const get = (path) =>
    new Promise((resolve) => {
      const req = http.get({ host: "127.0.0.1", port, agent, path }, async (res) => {
        events.push([path, res.statusCode, await read(res)]);
        resolve();
      });
      req.on("information", (info) => events.push([path, info.statusCode]));
      req.on("error", (error) => resolve(events.push([path, error.code])));
    });
  await within(Promise.all([get("/1"), get("/2")]), "responses on one connection");
  deepEq(events, [["/1", 204, ""], ["/2", 103], ["/2", 200, "second"]], "the responses");
  agent.destroy();
  raw.close();
}

// A client request emits `socket` in a later tick, and a proxy that pipes the request body from
// its `socket` listener, as httpxy does, completes.
{
  const upstream = http.createServer(async (req, res) => res.end(`upstream got ${await read(req)}`));
  const upstreamPort = await listen(upstream);
  const proxy = http.createServer((req, res) => {
    const proxyReq = http.request({ port: upstreamPort, host: "127.0.0.1", method: req.method, path: req.url });
    proxyReq.on("socket", (socket) => {
      if (socket.pending) socket.on("connect", () => req.pipe(proxyReq));
      else req.pipe(proxyReq);
    });
    proxyReq.on("response", (proxyRes) => proxyRes.pipe(res));
  });
  const proxyPort = await listen(proxy);
  const events = [];
  const req = http.request({ port: proxyPort, host: "127.0.0.1", method: "POST" });
  eq(req.socket, null, "no socket before the socket event");
  req.on("socket", (socket) => {
    events.push(["socket", socket === req.socket, socket.setNoDelay(true) === socket]);
  });
  process.nextTick(() => events.push(["tick"]));
  req.end("hello");
  const [res] = await within(once(req, "response"), "proxied response");
  eq(res.socket, req.socket, "the response has the request's socket");
  eq(await read(res), "upstream got hello", "proxied body");
  deepEq(events, [["socket", true, true], ["tick"]], "socket event");
  proxy.close();
  upstream.close();
}

// A `keepAlive` agent reuses the socket of a finished response for the next request to the same
// host and port.
{
  const server = http.createServer((req, res) => res.end("ok"));
  const port = await listen(server);
  const agent = new http.Agent({ keepAlive: true });
  const get = () =>
    new Promise((resolve) =>
      http.get({ port, host: "127.0.0.1", agent }, (res) => {
        res.resume();
        res.on("end", () => process.nextTick(() => resolve([res.socket, res.req.reusedSocket])));
      }),
    );
  const [first, firstReused] = await within(get(), "first keep-alive request");
  const [second, secondReused] = await within(get(), "second keep-alive request");
  deepEq([first === second, firstReused, secondReused], [true, false, true], "socket reuse");
  server.close();
}

// A response that closes the connection leaves the pipelined responses after it queued, so they
// are destroyed when the socket closes.
{
  let second;
  const server = http.createServer((req, res) => {
    if (req.url === "/1") {
      res.setHeader("Connection", "close");
      res.end("one");
    } else {
      second = res;
    }
  });
  const port = await listen(server);
  await exchange(port, "GET /1 HTTP/1.1\r\nHost: a\r\n\r\nGET /2 HTTP/1.1\r\nHost: a\r\n\r\n");
  if (!second.destroyed) await within(once(second, "close"), "the queued response closing");
  eq(second.destroyed, true, "the queued response is destroyed");
  server.close();
}

// While the responses waiting for the socket queue its high water mark, the server pauses the
// socket, and pauses it again when it is resumed, as Node.js's `onSocketResume` does.
{
  let first;
  let paused;
  const server = http.createServer((req, res) => {
    if (req.url === "/1") {
      first = res;
    } else if (req.url === "/2") {
      res.end(Buffer.alloc(65536));
    } else {
      req.socket.resume();
      setImmediate(() => {
        paused = req.socket.isPaused();
        first.end("one");
        res.end("three");
      });
    }
  });
  const port = await listen(server);
  const pipelined = "GET /1 HTTP/1.1\r\nHost: a\r\n\r\nGET /2 HTTP/1.1\r\nHost: a\r\n\r\n";
  await exchange(port, `${pipelined}GET /3 HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n`);
  eq(paused, true, "a paused connection's socket stays paused when resumed");
  server.close();
}

// A request head that arrives a few bytes at a time is parsed as one that arrives at once.
{
  const server = http.createServer((req, res) => res.end(`${req.url} ${req.headers["x-long"].length}`));
  const port = await listen(server);
  const socket = net.connect(port, "127.0.0.1");
  await once(socket, "connect");
  const head = `GET /${"a".repeat(3000)} HTTP/1.1\r\nHost: a\r\nX-Long: ${"b".repeat(5000)}\r\nConnection: close\r\n\r\n`;
  const chunks = [];
  socket.on("data", (chunk) => chunks.push(chunk));
  for (let start = 0; start < head.length; start += 97) {
    socket.write(head.slice(start, start + 97));
    await new Promise((resolve) => setImmediate(resolve));
  }
  await within(once(socket, "close"), "a head sent in pieces");
  eq(Buffer.concat(chunks).toString("latin1").endsWith(`/${"a".repeat(3000)} 5000`), true, "the head sent in pieces");
  server.close();
}

// A request the server parses has the `_events` of a new `Readable`, as in Node.js.
{
  let keys;
  const server = http.createServer((req, res) => {
    keys = [Object.keys(req).slice(0, 3), Object.keys(req._events), Object.hasOwn(req, "_eventsCount")];
    res.end();
  });
  const port = await listen(server);
  await exchange(port, "GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n");
  deepEq(keys, [["_events", "_readableState", "_maxListeners"], ["close", "error", "data", "end", "readable"], false], "the request's emitter properties");
  server.close();
}

// A `Proxy` of an array is an array of header values, and of informational headers.
{
  const server = http.createServer({ uniqueHeaders: ["x-a"] }, (req, res) => {
    res.writeInformation(103, new Proxy(["Link", "</a.css>; rel=preload"], {}));
    res.setHeader("x-a", new Proxy(["1", "2"], {}));
    res.end();
  });
  const port = await listen(server);
  const response = await exchange(port, "GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n");
  eq(response.startsWith("HTTP/1.1 103 Early Hints\r\nLink: </a.css>; rel=preload\r\n\r\n"), true, "informational headers");
  eq(response.includes("\r\nx-a: 1; 2\r\n"), true, "a unique header's values");
  server.close();
}

// Header values are checked as they are sent, after arrays are read and the bytes of a
// `Content-Disposition` value are decoded as UTF-8.
{
  const decoded = Buffer.from("a\u010d\u010aX-Other: 1").toString("latin1");
  let changes = 0;
  const changing = { toString: () => (changes++ ? "a\r\nX-Other: 1" : "a") };
  const server = http.createServer((req, res) => {
    if (req.url === "/information") {
      res.writeInformation(103, { "X-A": changing });
      res.end();
      return;
    }
    if (req.url === "/decoded") {
      res.setHeader("Content-Disposition", decoded);
      res.end(Buffer.from("x"));
      return;
    }
    const codes = [];
    for (const name of ["X-List", "Content-Disposition", "Cookie"]) {
      const list = ["a", "b"];
      res.setHeader(name, list);
      list.push("c\r\nX-Other: 1");
      try {
        res.end("x");
      } catch (error) {
        codes.push(error.code);
      }
      res.removeHeader(name);
    }
    res.end(codes.join());
  });
  const port = await listen(server);
  const get = (path) => exchange(port, `GET ${path} HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n`);
  eq(
    await get("/lists"),
    "HTTP/1.1 200 OK\r\nDate: -\r\nConnection: close\r\nContent-Length: 50\r\n\r\nERR_INVALID_CHAR,ERR_INVALID_CHAR,ERR_INVALID_CHAR",
    "an array changed after setHeader",
  );
  eq(
    await get("/decoded"),
    "HTTP/1.1 200 OK\r\nContent-Disposition: a??X-Other: 1\r\nDate: -\r\nConnection: close\r\nContent-Length: 1\r\n\r\nx",
    "characters above U+00FF in a head sent as Latin-1",
  );
  eq(
    (await get("/information")).startsWith("HTTP/1.1 103 Early Hints\r\nX-A: a\r\n\r\nHTTP/1.1 200 OK\r\n"),
    true,
    "an informational header value is converted to a string once",
  );
  server.close();
}

// `writeHead` rejects a `Content-Disposition` value that decodes to characters above U+00FF, and
// informational headers are sent as Latin-1.
{
  const decoded = Buffer.from("a\u010d\u010aX-Other: 1").toString("latin1");
  const server = http.createServer((req, res) => {
    res.writeInformation(103, { "X-A": "\u00e9" });
    let code;
    try {
      res.writeHead(200, { "Content-Length": 16, "Content-Disposition": decoded });
    } catch (error) {
      code = error.code;
    }
    res.end(code);
  });
  const port = await listen(server);
  eq(
    await exchange(port, "GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n"),
    "HTTP/1.1 103 Early Hints\r\nX-A: \u00e9\r\n\r\n" +
      "HTTP/1.1 200 OK\r\nDate: -\r\nConnection: close\r\nContent-Length: 16\r\n\r\nERR_INVALID_CHAR",
    "writeHead and writeInformation",
  );
  server.close();
}

// A keep-alive timeout that isn't finite doesn't time connections out, and such a buffer counts as
// 1000 milliseconds.
for (const [timeout, buffer, expected] of [[Infinity, 1000, 0], [5000, Infinity, 6000]]) {
  const timeouts = [];
  const server = http.createServer((req, res) => {
    const { socket } = req;
    res.on("close", () => {
      timeouts.push(socket.timeout ?? 0);
      client.end();
    });
    res.end();
  });
  server.keepAliveTimeout = timeout;
  server.keepAliveTimeoutBuffer = buffer;
  const port = await listen(server);
  const client = net.connect(port, "127.0.0.1");
  client.resume();
  client.write("GET / HTTP/1.1\r\nHost: a\r\n\r\n");
  await within(once(client, "close"), "a request with a keep-alive timeout");
  deepEq(timeouts, [expected], `keepAliveTimeout ${timeout} with buffer ${buffer}`);
  server.close();
}

// Bytes written while the response is corked are sent once it is uncorked, before `end`.
{
  const server = http.createServer((req, res) => {
    res.writeHead(200, { "Content-Length": 10 });
    res.cork();
    res.write(Buffer.from("hello"));
    res.uncork();
    release = () => res.end("world");
  });
  let release;
  const port = await listen(server);
  const client = net.connect(port, "127.0.0.1");
  client.write("GET / HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\r\n");
  let received = "";
  await within(
    new Promise((resolve) => {
      client.on("data", (chunk) => {
        received += chunk;
        if (received.endsWith("hello")) resolve();
      });
    }),
    "the bytes written while corked",
  );
  release();
  await within(once(client, "close"), "the rest of the body");
  eq(received.endsWith("\r\n\r\nhelloworld"), true, "the whole body");
  server.close();
}

// A request's `signal` listens to its socket until the response finished, and aborts if the socket
// closes before that, even if the request was received completely.
{
  const signals = [];
  const listeners = [];
  const server = http.createServer(async (req, res) => {
    signals.push(req.signal);
    listeners.push(req.socket.listenerCount("close"));
    await read(req);
    if (req.url === "/last") client.destroy();
    else res.end();
  });
  server.on("request", (req, res) => res.on("close", () => finished?.()));
  let finished;
  const port = await listen(server);
  const client = net.connect(port, "127.0.0.1");
  client.resume();
  for (let i = 0; i < 2; i++) {
    const done = new Promise((resolve) => (finished = resolve));
    client.write("GET / HTTP/1.1\r\nHost: a\r\n\r\n");
    await within(done, "a keep-alive response");
  }
  const closed = new Promise((resolve) => (finished = resolve));
  client.write("GET /last HTTP/1.1\r\nHost: a\r\n\r\n");
  await within(closed, "the response of a closed connection");
  eq(new Set(listeners).size, 1, "the close listeners of each request's socket");
  deepEq(signals.map((signal) => signal.aborted), [false, false, true], "which signals aborted");
  server.close();
}

// `closeIdleConnections` keeps a connection that has not sent a request, and closes one whose
// request was responded to.
{
  const server = http.createServer((req, res) => res.end("ok"));
  const port = await listen(server);
  const client = net.connect(port, "127.0.0.1");
  await within(once(server, "connection"), "a connection");
  server.closeIdleConnections();
  let received = "";
  client.on("data", (chunk) => {
    received += chunk;
    if (received.endsWith("ok")) setImmediate(() => server.closeIdleConnections());
  });
  client.write("GET / HTTP/1.1\r\nHost: a\r\n\r\n");
  await within(once(client, "close"), "closing the idle connection");
  eq(received.endsWith("ok"), true, "the response on the kept connection");
  server.close();
}

// Chunks written while the socket buffers writes are sent in order, with their callbacks called in
// order, whether they have a callback, are strings or bytes, or are written to the socket itself.
// `chunked` is whether the request has chunked transfer coding.
for (const chunked of [true, false]) {
  let received = "";
  const server = net.createServer((socket) => {
    socket.on("data", (chunk) => {
      received += chunk.toString("latin1");
      if (received.endsWith(chunked ? "\r\n0\r\n\r\n" : "last"))
        socket.end("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    });
  });
  const port = await listen(server);
  const headers = chunked ? {} : { "Content-Length": 19 };
  const req = http.request({ port, host: "127.0.0.1", method: "POST", agent: false, headers });
  const response = once(req, "response");
  const calls = [];
  const called = (name) => () => calls.push(name);
  req.write("first", called("first"));
  const [socket] = await within(once(req, "socket"), "the socket");
  if (socket.connecting) await within(once(socket, "connect"), "the connection");
  await new Promise(setImmediate);
  const start = socket.bytesWritten;
  req.write("ab");
  req.write(Buffer.from("cd"));
  req.write("\xe9", "latin1", called("\xe9"));
  socket.write(chunked ? "2\r\nxy\r\n" : "xy", called("socket"));
  req.write(new Uint8Array([101]));
  req.write("fg", called("fg"));
  const framed = chunked ? 5 : 0;
  eq(socket.bytesWritten - start, 10 + 6 * framed, "the bytes written while buffered");
  eq(socket.writableLength, 10 + 6 * framed, "the bytes the socket buffers");
  req.end("last", called("end"));
  const [res] = await within(response, "the response");
  eq(await within(read(res), "the body"), "ok", "the response body");
  const chunk = (text) => (chunked ? `${text.length.toString(16)}\r\n${text}\r\n` : text);
  const chunks = ["first", "ab", "cd", "\xe9", "xy", "e", "fg", "last"].map(chunk).join("");
  eq(
    received.slice(received.indexOf("\r\n\r\n") + 4),
    chunked ? `${chunks}0\r\n\r\n` : chunks,
    "the body on the wire",
  );
  deepEq(calls, ["first", "\xe9", "socket", "fg", "end"], "the callbacks called");
  server.close();
}

// Replaced methods of the socket of a request get the bytes of the chunks written to the request.
for (const name of ["write", "_write", "_writev"]) {
  const server = http.createServer(async (req, res) => res.end(await read(req)));
  const port = await listen(server);
  const req = http.request({ port, host: "127.0.0.1", method: "POST", agent: false });
  const response = once(req, "response");
  req.flushHeaders();
  const [socket] = await within(once(req, "socket"), "the socket");
  if (socket.connecting) await within(once(socket, "connect"), "the connection");
  await new Promise(setImmediate);
  let seen = "";
  const method = socket[name];
  socket[name] = function (chunk, ...rest) {
    const chunks = name === "_writev" ? chunk.map((entry) => entry.chunk) : [chunk];
    for (const chunk of chunks) seen += Buffer.from(chunk, "latin1").toString("latin1");
    return method.call(this, chunk, ...rest);
  };
  if (name === "_write") socket._writev = null;
  for (const chunk of ["one", "two", "three"]) req.write(chunk);
  await new Promise(setImmediate);
  eq(seen, "3\r\none\r\n3\r\ntwo\r\n5\r\nthree\r\n", `the bytes ${name} gets`);
  req.end();
  const [res] = await within(response, "the response");
  eq(await within(read(res), "the body"), "onetwothree", `the body with a replaced ${name}`);
  server.close();
}

// Chunks the socket buffers when the request is destroyed aren't sent, and their callbacks get an
// error.
{
  const server = net.createServer((socket) => socket.on("error", () => {}));
  const port = await listen(server);
  const req = http.request({ port, host: "127.0.0.1", method: "POST", agent: false });
  req.on("error", () => {});
  req.flushHeaders();
  const [socket] = await within(once(req, "socket"), "the socket");
  if (socket.connecting) await within(once(socket, "connect"), "the connection");
  await new Promise(setImmediate);
  const errors = [];
  req.write("one");
  req.write("two", (error) => errors.push(error?.code));
  req.write("three", (error) => errors.push(error?.code));
  req.destroy();
  await within(once(req, "close"), "the close of the request");
  await new Promise(setImmediate);
  deepEq(errors, ["ERR_STREAM_DESTROYED", "ERR_STREAM_DESTROYED"], "the errors of the writes");
  server.close();
}

// A request whose body was read gets it back from the state of a buffered stream, as Next.js
// replays the body of a request that its proxy read.
{
  let replayed;
  const server = http.createServer(async (req, res) => {
    const buffered = new Readable({ read() {} });
    for await (const chunk of req) buffered.push(chunk);
    buffered.push(null);
    for (const key in buffered) {
      const value = buffered[key];
      req[key] = typeof value === "function" ? value.bind(req) : value;
    }
    const chunks = [];
    req.on("data", (chunk) => chunks.push(chunk));
    await once(req, "end");
    replayed = [Buffer.concat(chunks).toString(), req.complete, req.readableEnded];
    res.end("ok");
  });
  const port = await listen(server);
  const response = await exchange(port, "POST / HTTP/1.1\r\nHost: a\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello");
  eq(response.startsWith("HTTP/1.1 200 OK\r\n"), true, "the response to the replayed request");
  deepEq(replayed, ["hello", true, true], "the replayed body");
  server.close();
}

// The `statusText` of a `fetch` response is the reason phrase the server sent.
{
  const server = net.createServer((socket) => {
    socket.once("data", (request) => {
      const phrase = request.toString().split(" ")[1].slice(1);
      socket.end(`HTTP/1.1 404 ${decodeURI(phrase)}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n`);
    });
  });
  const port = await listen(server);
  for (const phrase of ["Not Found", "Totally Fine", ""]) {
    const response = await within(fetch(`http://127.0.0.1:${port}/${phrase}`), "fetch");
    eq(response.statusText, phrase, "statusText");
  }
  server.close();
}
