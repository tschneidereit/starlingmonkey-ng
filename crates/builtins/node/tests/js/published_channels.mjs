// The diagnostics channels on which `http`, `console` and `fetch` publish: the order and properties
// of the messages, the headers a subscriber adds to a `fetch` request, failed and aborted requests,
// and the async context of requests that share a connection.

import dc from "node:diagnostics_channel";
import http from "node:http";
import { AsyncLocalStorage } from "node:async_hooks";
import { eq, deepEq, once, throws, within } from "./harness.mjs";

const context = new AsyncLocalStorage();
const log = [];

/** Call `f` while `subscribers`, an object of functions by channel name, are subscribed. */
async function subscribed(subscribers, f) {
  for (const [name, subscriber] of Object.entries(subscribers)) dc.subscribe(name, subscriber);
  try {
    return await f();
  } finally {
    for (const [name, subscriber] of Object.entries(subscribers)) dc.unsubscribe(name, subscriber);
  }
}

/** Subscribers for the channels `names` that log the name, the message's keys and `details`. */
const logging = (names, details = () => []) =>
  Object.fromEntries(names.map((name) => [name, (message) => log.push([name, Object.keys(message).join(), ...details(message)])]));

/** The entries logged since the last call. */
const logged = () => log.splice(0);

const server = http.createServer(async (req, res) => {
  if (req.url === "/hang") return;
  if (req.url === "/redirect") return res.writeHead(302, { location: "/echo" }).end();
  if (req.url === "/cut") {
    res.writeHead(200, { "content-length": 10 }).write("cut");
    setTimeout(() => req.socket.destroy(), 20);
    return;
  }
  if (req.url === "/big") return res.end(Buffer.alloc(8 << 20));
  const chunks = await req.toArray();
  res.end(JSON.stringify({ headers: req.headers, body: Buffer.concat(chunks).toString() }));
});
server.listen(0, "127.0.0.1");
await once(server, "listening");
const { port } = server.address();
const base = `http://127.0.0.1:${port}`;

/** Request `path` with `http.request`, and return the body of the response. */
async function get(path, options = {}) {
  const request = http.request({ host: "127.0.0.1", port, path, agent: false, ...options });
  request.end();
  const response = await new Promise((resolve, reject) => {
    request.on("response", resolve);
    request.on("error", reject);
  });
  return Buffer.concat(await response.toArray()).toString();
}

// The `http.*` channels, for both sides of a request.
{
  const names = [
    "http.client.request.created",
    "http.client.request.start",
    "http.client.request.error",
    "http.client.response.finish",
    "http.server.request.start",
    "http.server.response.created",
    "http.server.response.finish",
  ];
  await subscribed(logging(names), async () => {
    await get("/echo");
    await new Promise((resolve) => setTimeout(resolve, 20));
  });
  deepEq(logged(), [
    ["http.client.request.created", "request"],
    ["http.client.request.start", "request"],
    ["http.server.response.created", "request,response"],
    ["http.server.request.start", "request,response,socket,server"],
    ["http.server.response.finish", "request,response,socket,server"],
    ["http.client.response.finish", "request,response"],
  ], "a successful request");

  await subscribed(logging(names, ({ error }) => [error?.code]), async () => {
    const abort = new AbortController();
    const request = get("/hang", { signal: abort.signal });
    setTimeout(() => abort.abort(), 50);
    await request.catch(() => {});
  });
  const last = logged().at(-1);
  deepEq(last, ["http.client.request.error", "request,error", "ABORT_ERR"], "an aborted request");
}

// The messages have the objects that the listeners get, and an exception a subscriber throws
// doesn't affect the request.
{
  const errors = [];
  const uncaught = (error) => errors.push(error.message);
  process.on("uncaughtException", uncaught);
  let message;
  const start = (value) => {
    message = value;
    throw new Error("from a subscriber");
  };
  const seen = once(server, "request");
  await subscribed({ "http.server.request.start": start }, () => get("/echo"));
  const [request, response] = await seen;
  eq(message.request, request, "request");
  eq(message.response, response, "response");
  eq(message.socket, request.socket, "socket");
  eq(message.server, server, "server");
  process.off("uncaughtException", uncaught);
  deepEq(errors, ["from a subscriber"], "the exception is uncaught");
}

// Requests that share a connection have the async context they were made in, also if the agent
// queued them.
{
  const agent = new http.Agent({ keepAlive: true, maxSockets: 1 });
  const stores = [];
  const note = (where) => stores.push(`${where} ${context.getStore()}`);
  const channels = {
    "http.client.request.start": () => note("start"),
    "http.client.response.finish": () => note("finish"),
  };
  await subscribed(channels, () => {
    const run = (name) =>
      context.run(name, async () => {
        await get("/echo", { agent });
        note("body");
      });
    return Promise.all([run("a"), run("b"), run("c")]);
  });
  agent.destroy();
  const each = (name) => [`start ${name}`, `finish ${name}`, `body ${name}`];
  deepEq(stores.sort(), [...each("a"), ...each("b"), ...each("c")].sort(), "async contexts");
}

const undici = [
  "undici:request:create",
  "undici:client:sendHeaders",
  "undici:request:bodySent",
  "undici:request:headers",
  "undici:request:trailers",
  "undici:request:error",
];
const describe = ({ request, response, error }) => [
  request.path,
  request.completed,
  ...(response ? [response.statusCode] : []),
  // Node.js reports a closed connection as undici's `SocketError`.
  ...(error ? [error.name.replace("SocketError", "Error")] : []),
];
/** The channel names after `undici:` of the entries logged, with the path and what follows. */
const steps = () => logged().map(([name, , ...rest]) => [name.slice(name.lastIndexOf(":") + 1), ...rest].join(" "));

// `fetch` requests, with the headers a subscriber adds.
{
  let request;
  let returned = false;
  const create = (message) => {
    request = message.request;
    eq(returned, false, "a request is created during the call");
    eq(request.addHeader("traceparent", "00-1"), request, "addHeader returns the request");
    request.addHeader("X-Two", ["a", "b"]);
    request.headers.push("pushed", "yes");
    request.headers[request.headers.indexOf("accept") + 1] = "changed/type";
  };
  const sent = [];
  const channels = {
    ...logging(undici, describe),
    "undici:client:sendHeaders": ({ headers, socket }) => sent.push(headers, socket.remoteAddress, socket.remotePort),
  };
  const response = await subscribed({ "undici:request:create": create }, () =>
    subscribed(channels, async () => {
      const promise = fetch(`${base}/echo?q=1`, { method: "POST", body: "body", headers: { "X-Own": "1" } });
      returned = true;
      return (await promise).json();
    }),
  );
  eq(response.body, "body", "the body is sent");
  eq(response.headers.traceparent, "00-1", "an added header is sent");
  eq(response.headers["x-two"], "a, b", "each value of an array is sent");
  eq(response.headers.pushed, "yes", "a pushed header is sent");
  eq(response.headers.accept, "changed/type", "a changed header is sent");
  eq(response.headers["x-own"], "1", "the request's own headers are sent");
  deepEq(
    [request.origin, request.path, request.method, request.contentLength, request.host, request.idempotent],
    [base, "/echo?q=1", "POST", 4, null, false],
    "the properties of the request",
  );
  deepEq(steps(), [
    "create /echo?q=1 false",
    "bodySent /echo?q=1 false",
    "headers /echo?q=1 false 200",
    "trailers /echo?q=1 true",
  ], "a successful request");
  eq(sent[0].startsWith(`POST /echo?q=1 HTTP/1.1\r\nhost: 127.0.0.1:${port}\r\nconnection: keep-alive\r\n`), true, sent[0]);
  eq(sent[0].includes("\r\ntraceparent: 00-1\r\nX-Two: a\r\nX-Two: b\r\n"), true, sent[0]);
  deepEq(sent.slice(1), ["127.0.0.1", port], "the address of the peer");

  const invalid = (name, value) => throws(() => request.addHeader(name, value), "UND_ERR_INVALID_ARG", name);
  eq(invalid("bad name", "x").message, "invalid header key", "an invalid name");
  eq(invalid("x", "a\r\nb: c").message, "invalid x header", "an invalid value");
  eq(invalid("x", {}).message, "invalid x header", "an object as value");
  eq(invalid("content-length", "1").message, "duplicate content-length header", "a second length");
  eq(invalid("transfer-encoding", "chunked").message, "invalid transfer-encoding header", "framing");
  throws(() => request.addHeader("expect", "100-continue"), "UND_ERR_NOT_SUPPORTED", "expect");
}

/** The steps of the `fetch` requests `f` makes. Its rejection is ignored. */
async function fetchSteps(f) {
  await subscribed(logging(undici, describe), async () => {
    await f().catch(() => {});
    await new Promise((resolve) => setTimeout(resolve, 20));
  });
  return steps();
}
const begin = (path) => [`create ${path} false`, `sendHeaders ${path} false`, `bodySent ${path} false`];

// The end of a response is published even if its body isn't read, unless the body doesn't fit in the
// buffers.
deepEq(await fetchSteps(() => fetch(`${base}/echo`)), [
  ...begin("/echo"),
  "headers /echo false 200",
  "trailers /echo true",
], "an unread body");
{
  let response;
  const unread = await fetchSteps(async () => (response = await fetch(`${base}/big`)));
  deepEq(unread, [...begin("/big"), "headers /big false 200"], "a large unread body");
  const read = subscribed(logging(undici, describe), async () => (await response.arrayBuffer()).byteLength);
  eq(await within(read, "reading the body"), 8 << 20, "the body is complete");
  deepEq(steps(), ["trailers /big true"], "a large body that is read later");
}

// A stream as the body, and a redirect, whose requests are separate.
const stream = () => new Blob(["streamed"]).stream();
deepEq(await fetchSteps(() => fetch(`${base}/echo`, { method: "POST", body: stream(), duplex: "half" })), [
  ...begin("/echo"),
  "headers /echo false 200",
  "trailers /echo true",
], "a streamed request body");
deepEq(await fetchSteps(() => fetch(`${base}/redirect`)), [
  ...begin("/redirect"),
  "headers /redirect false 302",
  "trailers /redirect true",
  ...begin("/echo"),
  "headers /echo false 200",
  "trailers /echo true",
], "a redirect");

// Requests that fail, are aborted, or have their response's body cancelled or cut off.
deepEq(await fetchSteps(async () => (await fetch(`${base}/cut`)).text()), [
  ...begin("/cut"),
  "headers /cut false 200",
  "error /cut false Error",
], "a response that is cut off");
deepEq(await fetchSteps(() => fetch(`${base}/hang`, { signal: AbortSignal.timeout(50) })), [
  ...begin("/hang"),
  "error /hang false TimeoutError",
], "an aborted request");
deepEq(await fetchSteps(async () => (await fetch(`${base}/big`)).body.cancel()), [
  ...begin("/big"),
  "headers /big false 200",
  "error /big false AbortError",
], "a cancelled body");
deepEq(await fetchSteps(() => fetch(`${base}/echo`, { signal: AbortSignal.abort() })), [], "no request");
{
  let published;
  const rejected = await subscribed({ "undici:request:error": ({ error }) => (published = error) }, () =>
    fetch("http://missing.invalid/").catch((error) => error),
  );
  eq(rejected.cause, published, "the error is the cause of the rejection");
}

// The console methods publish their arguments before formatting them.
{
  const written = [];
  const own = new console.Console({ stdout: { write: (text) => written.push(text), on() {}, removeListener() {}, once() {}, listenerCount: () => 0 } });
  const change = (args) => {
    log.push([...args]);
    args[0] = "changed %s";
  };
  await subscribed({ "console.log": change, "console.info": change }, async () => {
    own.log("log %s", 1);
    own.info("info %s", 2);
    own.debug("debug %s", 3);
  });
  deepEq(logged(), [["log %s", 1], ["info %s", 2]], "the arguments");
  deepEq(written, ["changed 1\n", "changed 2\n", "debug 3\n"], "the changed arguments are written");
}

server.closeAllConnections();
server.close();
