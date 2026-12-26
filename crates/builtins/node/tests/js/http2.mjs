// `node:http2` clients and servers over loopback connections, TLS and streams.

import { AsyncLocalStorage } from "node:async_hooks";
import fs from "node:fs";
import http2, { constants } from "node:http2";
import https from "node:https";
import net from "node:net";
import tls from "node:tls";
import { Duplex, duplexPair } from "node:stream";
import { fileURLToPath } from "node:url";
import { deepEq, eq, once, throws, within } from "./harness.mjs";

const fixture = (name) => fs.readFileSync(new URL(`../../../../platform/tests/fixtures/tls/${name}.pem`, import.meta.url));
const secure = { key: fixture("key"), cert: fixture("leaf") };
const ca = fixture("root");
const file = fileURLToPath(new URL("harness.mjs", import.meta.url));

/** Let `server` listen on a free port, and return the port. */
async function listen(server) {
  server.listen(0, "127.0.0.1");
  await within(once(server, "listening"), "listening");
  return server.address().port;
}

/** The status, the body, the trailers and the reset code of `stream`, a request. */
async function response(stream) {
  const result = { status: undefined, headers: undefined, body: "", trailers: undefined, error: undefined };
  stream.setEncoding("utf8");
  stream.on("response", (headers) => {
    result.headers = headers;
    result.status = headers[":status"];
  });
  stream.on("trailers", (trailers) => (result.trailers = trailers));
  stream.on("data", (chunk) => (result.body += chunk));
  stream.on("error", (error) => (result.error = error.code));
  await within(once(stream, "close"), `the end of ${stream.sentHeaders?.[":path"]}`);
  result.code = stream.rstCode;
  return result;
}

// Settings.
{
  const defaults = http2.getDefaultSettings();
  deepEq(
    [defaults.headerTableSize, defaults.enablePush, defaults.initialWindowSize, defaults.maxFrameSize],
    [4096, true, 65535, 16384],
    "getDefaultSettings",
  );
  const packed = http2.getPackedSettings({ enablePush: false, maxFrameSize: 20000, customSettings: { 4000: 5 } });
  eq(packed.toString("hex"), "00020000000000050000" + "4e20" + "0fa000000005", "getPackedSettings");
  const unpacked = http2.getUnpackedSettings(packed);
  deepEq([unpacked.enablePush, unpacked.maxFrameSize, unpacked.customSettings], [false, 20000, { 4000: 5 }], "getUnpackedSettings");
  throws(() => http2.getPackedSettings({ maxFrameSize: 1 }), "ERR_HTTP2_INVALID_SETTING_VALUE", "an invalid setting");
  throws(() => http2.getUnpackedSettings(Buffer.alloc(5)), "ERR_HTTP2_INVALID_PACKED_SETTINGS_LENGTH", "packed settings of 5 bytes");
  eq(typeof http2.sensitiveHeaders, "symbol", "sensitiveHeaders");
}

// Streams of a plaintext session.
const server = http2.createServer({ settings: { maxConcurrentStreams: 1000 } });
const serverSessions = [];
server.on("session", (session) => serverSessions.push(session));
server.on("stream", (stream, headers, flags, rawHeaders) => {
  stream.on("error", () => {});
  const path = headers[":path"];
  if (path === "/echo") {
    stream.respond({ ":status": 200 });
    stream.pipe(stream);
  } else if (path === "/headers") {
    stream.additionalHeaders({ ":status": 103, link: "</a>" });
    stream.respond({ ":status": 201, "set-cookie": ["a=1", "b=2"], "x-one": 1 });
    stream.end(JSON.stringify([rawHeaders.slice(8), headers["x-secret"], headers[http2.sensitiveHeaders]]));
  } else if (path === "/trailers") {
    let received;
    stream.on("trailers", (trailers) => (received = trailers["x-sent"]));
    stream.respond({ ":status": 200 }, { waitForTrailers: true });
    stream.on("wantTrailers", () => stream.sendTrailers({ "x-received": received }));
    stream.resume().on("end", () => stream.end("body"));
  } else if (path === "/file") {
    stream.respondWithFile(file, { "content-type": "text/plain" }, { offset: 3, length: 10 });
  } else if (path === "/missing") {
    stream.respondWithFile(`${file}.missing`, {}, { onError: (error) => stream.respond({ ":status": 404, "x-code": error.code }, { endStream: true }) });
  } else if (path === "/push") {
    stream.pushStream({ ":path": "/pushed" }, (error, pushed) => {
      pushed.respond({ ":status": 200 });
      pushed.end("pushed");
    });
    stream.respond({ ":status": 200 });
    stream.end("pusher");
  } else if (path === "/reset") {
    stream.close(constants.NGHTTP2_ENHANCE_YOUR_CALM);
  } else if (path === "/destroy") {
    stream.destroy(new Error("destroyed"));
  } else if (path === "/large") {
    stream.respond({ ":status": 200 });
    stream.end(Buffer.alloc(3_000_000, "x"));
  }
  // Other requests get no response.
});
const port = await listen(server);
const client = http2.connect(`http://127.0.0.1:${port}`);
{
  const [session, socket] = await within(once(client, "connect"), "connecting");
  eq(session, client, "the session of `connect`");
  eq(socket instanceof net.Socket, true, "the socket of `connect`");
  deepEq([client.encrypted, client.alpnProtocol, client.originSet, client.type], [false, "h2c", undefined, constants.NGHTTP2_SESSION_CLIENT], "properties of a session");
  throws(() => client.socket.write(""), "ERR_HTTP2_NO_SOCKET_MANIPULATION", "writing to the session's socket");
  await within(once(client, "remoteSettings"), "settings");
  eq(client.remoteSettings.maxConcurrentStreams, 1000, "remoteSettings");
}
{
  const stream = client.request({ ":path": "/echo", ":method": "POST" });
  eq(stream instanceof Duplex, true, "a stream is a Duplex");
  const body = "0123456789".repeat(50_000);
  const result = response(stream);
  stream.write(body.slice(0, 100));
  stream.cork();
  stream.write(body.slice(100, 200));
  stream.write(body.slice(200, 300), "latin1");
  stream.uncork();
  stream.end(body.slice(300));
  const { status, body: echoed, code } = await result;
  deepEq([status, echoed === body, code], [200, true, 0], "an echo larger than the windows");
}
{
  const stream = client.request({
    ":path": "/headers",
    "X-Mixed": "a",
    "x-secret": "s",
    cookie: ["c=1", "d=2"],
    [http2.sensitiveHeaders]: ["x-secret"],
  });
  let hints;
  stream.on("headers", (headers) => (hints = headers.link));
  const { status, headers, body } = await response(stream);
  deepEq([status, headers["set-cookie"], headers["x-one"], hints], [201, ["a=1", "b=2"], "1", "</a>"], "response headers");
  deepEq(JSON.parse(body), [["x-mixed", "a", "x-secret", "s", "cookie", "c=1", "cookie", "d=2"], "s", ["x-secret", "cookie", "cookie"]], "request headers, of which short cookies are sensitive");
  throws(() => client.request({ "a b": "1" }), "ERR_INVALID_HTTP_TOKEN", "an invalid name");
  throws(() => client.request({ connection: "close" }), "ERR_HTTP2_INVALID_CONNECTION_HEADERS", "a connection header");
  throws(() => client.request({ ":other": 1 }), "ERR_HTTP2_INVALID_PSEUDOHEADER", "an unknown pseudo-header");
}
{
  const stream = client.request({ ":path": "/trailers", ":method": "POST" }, { waitForTrailers: true });
  stream.on("wantTrailers", () => stream.sendTrailers({ "x-sent": "1" }));
  stream.end("request");
  const { body, trailers } = await response(stream);
  deepEq([body, trailers["x-received"]], ["body", "1"], "trailers");
}
{
  const { headers, body } = await response(client.request({ ":path": "/file" }));
  deepEq([headers["content-type"], body], ["text/plain", fs.readFileSync(file, "utf8").slice(3, 13)], "respondWithFile");
  const missing = await response(client.request({ ":path": "/missing" }));
  deepEq([missing.status, missing.headers["x-code"]], [404, "ENOENT"], "respondWithFile without a file");
}
{
  const pushed = once(client, "stream");
  const { body } = await response(client.request({ ":path": "/push" }));
  const [stream, headers] = await within(pushed, "a pushed stream");
  deepEq([body, headers[":path"], (await response(stream)).body], ["pusher", "/pushed", "pushed"], "pushStream");
}
{
  const reset = await response(client.request({ ":path": "/reset" }));
  deepEq([reset.code, reset.error], [constants.NGHTTP2_ENHANCE_YOUR_CALM, "ERR_HTTP2_STREAM_ERROR"], "a reset stream");
  const destroyed = await response(client.request({ ":path": "/destroy" }));
  deepEq([destroyed.code, destroyed.error], [constants.NGHTTP2_INTERNAL_ERROR, "ERR_HTTP2_STREAM_ERROR"], "a destroyed stream");
  const controller = new AbortController();
  const stream = client.request({ ":path": "/none" }, { signal: controller.signal });
  setTimeout(() => controller.abort(), 10);
  const aborted = await response(stream);
  deepEq([aborted.code, aborted.error], [constants.NGHTTP2_CANCEL, "ABORT_ERR"], "an aborted stream");
  const idle = client.request({ ":path": "/none" });
  idle.setTimeout(20, () => idle.close(constants.NGHTTP2_CANCEL));
  eq((await response(idle)).code, constants.NGHTTP2_CANCEL, "a stream that timed out");
}
// Many streams at once, one of which isn't read.
{
  const stalled = client.request({ ":path": "/large" });
  await within(once(stalled, "response"), "a response");
  const results = await Promise.all(Array.from({ length: 100 }, (_, index) => {
    const stream = client.request({ ":path": "/echo", ":method": "POST" });
    stream.end(String(index));
    return response(stream);
  }));
  eq(results.every(({ body }, index) => body === String(index)), true, "parallel streams");
  eq((await response(stalled)).body.length, 3_000_000, "a stream that was read late");
}
// Each stream's events run in the async context it was created in.
{
  const storage = new AsyncLocalStorage();
  const seen = await Promise.all([1, 2].map((value) => storage.run(value, () => new Promise((resolve) => {
    const stream = client.request({ ":path": "/echo", ":method": "POST" });
    stream.resume().on("end", () => resolve(storage.getStore()));
    stream.end("x");
  }))));
  deepEq(seen, [1, 2], "async contexts");
}
// Pings, settings and the end of a session.
{
  const [error, duration, payload] = await within(new Promise((resolve) => client.ping(Buffer.from("12345678"), (...args) => resolve(args))), "a ping");
  deepEq([error, duration >= 0, payload.toString()], [null, true, "12345678"], "ping");
  throws(() => client.ping(Buffer.alloc(3), () => {}), "ERR_HTTP2_PING_LENGTH", "a ping of 3 bytes");
  const changed = once(serverSessions[0], "remoteSettings");
  await within(new Promise((resolve) => client.settings({ initialWindowSize: 100_000 }, resolve)), "the acknowledged settings");
  eq((await changed)[0].initialWindowSize, 100_000, "settings");
  const closed = once(client, "close");
  const goaway = once(client, "goaway");
  serverSessions[0].goaway(constants.NGHTTP2_NO_ERROR, 0, Buffer.from("bye"));
  const [code, , data] = await within(goaway, "goaway");
  deepEq([code, data.toString(), client.closed], [0, "bye", true], "goaway");
  serverSessions[0].close();
  await within(closed, "the session's close");
  deepEq([client.closed, client.destroyed, client.socket], [true, true, undefined], "a closed session");
  eq((await response(client.request())).error, "ERR_HTTP2_INVALID_SESSION", "a request of a closed session");
}
// A server that isn't there, and one that goes away.
{
  const unused = net.createServer();
  const free = await listen(unused);
  unused.close();
  await within(once(unused, "close"), "closing");
  const refused = http2.connect(`http://127.0.0.1:${free}`);
  const stream = refused.request();
  const errors = [];
  stream.on("error", (error) => errors.push(error.code));
  const [error] = await within(once(refused, "error"), "a refused connection");
  eq(error.code, "ECONNREFUSED", "a refused connection");
  if (!stream.closed) await within(once(stream, "close"), "the stream's close");
  eq(errors.length, 1, "the error of the stream");
}
{
  const other = http2.connect(`http://127.0.0.1:${port}`);
  const stream = other.request({ ":path": "/none" });
  const result = response(stream);
  await within(once(server, "stream"), "the request");
  serverSessions.at(-1).destroy();
  const { body, code } = await result;
  deepEq([body, code], ["", constants.NGHTTP2_CANCEL], "a stream whose session was destroyed");
  if (!other.destroyed) await within(once(other, "close"), "the close of a session whose peer was destroyed");
}
// Bytes that aren't HTTP/2 end only their own connection.
{
  const failed = once(server, "sessionError");
  const socket = net.connect(port, "127.0.0.1");
  socket.on("error", () => {});
  socket.resume().write("GET / HTTP/1.1\r\nHost: a\r\n\r\n");
  const [error] = await within(failed, "a session error");
  eq(error.code, "ERR_HTTP2_ERROR", "an invalid preface");
  if (!socket.destroyed) await within(once(socket, "close"), "the connection's close");
}
server.close();
await within(once(server, "close"), "the server's close");

// The compatibility API, over TLS, for HTTP/2 and HTTP/1.1 clients.
{
  const compat = http2.createSecureServer({ ...secure, allowHTTP1: true }, async (request, response) => {
    let length = 0;
    for await (const chunk of request) length += chunk.length;
    response.setHeader("X-Length", length);
    response.appendHeader?.("x-list", "a");
    response.writeHead(202, { "x-version": request.httpVersion });
    response.write("a");
    response.end(JSON.stringify([request.method, request.url, request.headers.host ?? request.authority]));
  });
  const port = await listen(compat);
  const session = http2.connect(`https://localhost:${port}`, { ca, family: 4 });
  const stream = session.request({ ":method": "PUT", ":path": "/p?q" });
  stream.end("12345");
  const { status, headers, body } = await response(stream);
  deepEq(
    [status, headers["x-length"], headers["x-version"], headers["x-list"], body],
    [202, "5", "2.0", "a", `a["PUT","/p?q","localhost:${port}"]`],
    "a request event for HTTP/2",
  );
  deepEq([session.encrypted, session.alpnProtocol, session.originSet], [true, "h2", [`https://localhost:${port}`]], "a TLS session");
  session.close();
  const text = await within(new Promise((resolve, reject) => {
    https.get({ host: "localhost", port, ca, family: 4, path: "/h1", agent: false }, (response) => {
      let text = `${response.statusCode} ${response.headers["x-version"]} `;
      response.on("data", (chunk) => (text += chunk)).on("end", () => resolve(text));
    }).on("error", reject);
  }), "an HTTP/1.1 response");
  eq(text, `202 1.1 a["GET","/h1","localhost:${port}"]`, "a request event for HTTP/1.1");
  compat.close();
}

// A session over any stream, and `performServerHandshake`.
{
  const [clientSide, serverSide] = duplexPair();
  const session = http2.performServerHandshake(serverSide);
  session.on("stream", (stream) => {
    stream.respond({ ":status": 200 });
    stream.end("over a stream");
  });
  const other = http2.connect("http://localhost", { createConnection: () => clientSide });
  eq((await response(other.request())).body, "over a stream", "a session over a Duplex");
  other.destroy();
}

// A TLS socket made by the caller.
{
  const plain = http2.createSecureServer(secure, (request, response) => response.end("tls"));
  const port = await listen(plain);
  const socket = tls.connect({ host: "localhost", port, ca, family: 4, ALPNProtocols: ["h2"] });
  await within(once(socket, "secureConnect"), "a TLS connection");
  const session = http2.connect("https://localhost", { createConnection: () => socket });
  eq((await response(session.request())).body, "tls", "a session over a connected socket");
  session.close();
  await within(once(session, "close"), "the close of a session over a connected socket");
  plain.close();
}

// Writes that the end of a stream cancels, idle timeouts, and the async contexts of callbacks.
{
  const store = new AsyncLocalStorage();
  const idle = http2.createServer();
  idle.on("stream", (stream) => stream.on("error", () => {}).respond());
  const port = await listen(idle);

  const early = http2.connect(`http://127.0.0.1:${port}`);
  const contexts = [];
  const note = (name) => () => contexts.push(`${name} ${store.getStore()}`);
  const upload = store.run("request", () => {
    const upload = early.request({ ":method": "POST" }).on("error", () => {});
    return upload.on("ready", note("ready"));
  });
  // More than the window, so that the end of the write isn't sent.
  const cancelled = ["first", "second"].map(
    (name) => new Promise((resolve) => upload.write(Buffer.alloc(300_000), (error) => resolve([name, error?.code]))),
  );
  await within(once(upload, "response"), "the response to an upload");
  await within(store.run("ping", () => new Promise((resolve) => early.ping(() => resolve(note("ping")())))), "a ping");
  await within(
    store.run("settings", () => new Promise((resolve) => early.settings({}, () => resolve(note("settings")())))),
    "settings",
  );
  deepEq(contexts, ["ready request", "ping ping", "settings settings"], "async contexts");
  upload.destroy();
  deepEq(
    await within(Promise.all(cancelled), "the cancelled writes"),
    [["first", "ECANCELED"], ["second", "ECANCELED"]],
    "cancelled writes",
  );

  let timeouts = 0;
  let waiting;
  early.setTimeout(30, () => {}).on("timeout", () => (timeouts++, waiting()));
  for (let round = 1; round <= 3; round++) {
    const timeout = new Promise((resolve) => (waiting = resolve));
    early.request().on("error", () => {}).close();
    await within(timeout, `timeout ${round}`);
  }
  eq(timeouts, 3, "a timeout after each activity");
  early.destroy();
  idle.close();
}

// The offset and the length of `respondWithFD` aren't converted to 32-bit integers.
{
  const files = http2.createServer();
  const fd = fs.openSync(file, "r");
  files.on("stream", (stream, headers) => {
    const [offset, length] = headers[":path"].slice(1).split(",").map(Number);
    stream.on("error", () => {}).respondWithFD(fd, {}, { offset, length });
  });
  const port = await listen(files);
  const session = http2.connect(`http://127.0.0.1:${port}`);
  const content = fs.readFileSync(file, "utf8");
  eq((await response(session.request({ ":path": "/3,5" }))).body, content.slice(3, 8), "a part of a file");
  eq((await response(session.request({ ":path": `/0,${2 ** 32 + 5}` }))).body, content, "a length beyond 32 bits");
  eq((await response(session.request({ ":path": `/${2 ** 32 + 5},5` }))).body, "", "an offset beyond the end");
  session.destroy();
  files.close(() => fs.closeSync(fd));
}
