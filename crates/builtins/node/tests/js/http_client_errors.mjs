// `node:http` client requests with failing responses and unusual options, against local servers.

import http from "node:http";
import https from "node:https";
import net from "node:net";
import { eq, deepEq, throws, once, within } from "./harness.mjs";

// Neither the servers nor their connections keep the script running. This timer fails a script
// that keeps running anyway.
setTimeout(() => {
  console.error("the script didn't end within 20 seconds");
  process.exit(1);
}, 20_000).unref();

/** Start a server that calls `respond(connection, requestLine)` for each request. Returns its port. */
async function serve(respond) {
  const server = net.createServer((connection) => {
    connection.unref();
    connection.on("error", () => {});
    connection.on("data", (data) => respond(connection, data.toString().split("\r\n")[0]));
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  server.unref();
  return server.address().port;
}

const ok = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
const requestOptions = (port, agent) => ({ host: "127.0.0.1", port, agent });
/** Resolves after the timers and ticks that are due. */
const settled = () => new Promise((resolve) => setTimeout(resolve, 20));

/** Count the `close` events of `request`. */
function countCloses(request) {
  const counts = { closes: 0 };
  request.on("close", () => counts.closes++);
  return counts;
}

// A response cut off by the server.
{
  const port = await serve((connection) =>
    connection.end("HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc"),
  );
  const request = http.get(requestOptions(port, new http.Agent()));
  const counts = countCloses(request);
  const closed = once(request, "close");
  const [response] = await within(once(request, "response"), "the cut off response");
  const failed = once(response, "error");
  response.resume();
  eq((await within(failed, "the response's error"))[0].code, "ECONNRESET", "cut off body");
  await within(closed, "close after a cut off body");
  await settled();
  deepEq([counts.closes, request.destroyed], [1, true], "a cut off body closes the request once");
}

// A response destroyed before its end, before its body is read and while it is.
for (const reading of [false, true]) {
  let connection;
  const port = await serve((accepted) => {
    connection = accepted;
    accepted.write("HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabc");
  });
  const request = http.get(requestOptions(port, new http.Agent()));
  const counts = countCloses(request);
  const closed = once(request, "close");
  const [response] = await within(once(request, "response"), "the partial response");
  response.on("error", () => {});
  if (reading) await within(once(response, "data"), "the partial body");
  // The script keeps running until the connection closes.
  connection.ref();
  const disconnected = once(connection, "close");
  response.destroy();
  await within(closed, "close after response.destroy()");
  await settled();
  deepEq([counts.closes, request.destroyed], [1, true], "response.destroy() closes the request once");
  await within(disconnected, "closing the connection after response.destroy()");
}

// A request destroyed after its response ended.
{
  const port = await serve((connection) => connection.write(ok));
  const complete = http.get(requestOptions(port, new http.Agent()));
  const completeCounts = countCloses(complete);
  const [completeResponse] = await within(once(complete, "response"), "the complete response");
  const ended = once(completeResponse, "end");
  completeResponse.on("end", () => complete.destroy());
  completeResponse.resume();
  await within(ended, "the response's end");
  await settled();
  deepEq(
    [completeCounts.closes, complete.destroyed],
    [1, true],
    "destroying a finished request doesn't emit close again",
  );
}

// `path` is read when the request is sent.
{
  const paths = [];
  const port = await serve((connection, line) => {
    paths.push(line);
    connection.write(ok);
  });
  const request = http.request({ ...requestOptions(port, new http.Agent()), path: "/first?a" });
  request.path = "/second?b";
  request.end();
  const [response] = await within(once(request, "response"), "the response to a changed path");
  response.resume();
  deepEq(paths, ["GET /second?b HTTP/1.1"], "a path set before end()");
}

// A destroyed free socket isn't reused.
{
  const port = await serve((connection) => connection.write(ok));
  const agent = new http.Agent({ keepAlive: true });
  const fetchOnce = async () => {
    const request = http.get(requestOptions(port, agent));
    const [response] = await within(once(request, "response"), "a response");
    const ended = once(response, "end");
    response.resume();
    await ended;
    await settled();
    return request;
  };
  await fetchOnce();
  eq((await fetchOnce()).reusedSocket, true, "a free socket is reused");
  agent.destroy();
  const request = await fetchOnce();
  deepEq([request.reusedSocket, request.socket.destroyed], [false, false], "a destroyed socket isn't");
  agent.destroy();
}

// Agent limits given as strings.
{
  const port = await serve((connection) => connection.write(ok));
  const agent = new http.Agent({ keepAlive: true, maxSockets: "2", maxFreeSockets: "1" });
  const order = [];
  const requests = [0, 1, 2, 3].map((index) => {
    const request = http.get({ host: "127.0.0.1", port, agent }, (response) => {
      order.push(index);
      response.resume();
    });
    return once(request, "close");
  });
  const lengths = (pool) => Object.values(pool).map((entries) => entries.length);
  deepEq([lengths(agent.sockets), lengths(agent.requests)], [[2], [2]], 'maxSockets: "2"');
  await within(Promise.all(requests), "the queued requests");
  await settled();
  deepEq(order.slice().sort(), [0, 1, 2, 3], "every queued request gets a response");
  deepEq(order.filter((index) => index > 1), [2, 3], "queued requests are sent in order");
  deepEq(lengths(agent.freeSockets), [1], 'maxFreeSockets: "1"');
  agent.destroy();
}

// The agent whose `addRequest` runs gives the request its socket.
{
  const port = await serve(() => {});
  const agent = new http.Agent();
  const socket = await within(
    new Promise((resolve, reject) => {
      const request = {
        getHeader() {},
        onSocket(socket, error) {
          if (error) reject(error);
          else resolve(socket);
        },
      };
      agent.addRequest(request, { host: "127.0.0.1", port });
    }),
    "onSocket",
  );
  eq(socket instanceof net.Socket, true, "addRequest for a request without an agent");
  agent.destroy();
}

// `https.Agent` options.
{
  const given = new https.Agent({ defaultPort: 8443, protocol: "x:" });
  deepEq([given.defaultPort, given.protocol], [8443, "x:"], "given https.Agent options");
  const missing = new https.Agent({ defaultPort: undefined });
  deepEq([missing.defaultPort, missing.protocol], [443, "https:"], "default https.Agent options");
}

// Request options.
{
  const request = http.request({
    host: "127.0.0.1",
    port: 1,
    headers: { Host: "", authorization: "" },
    auth: "u:p",
  });
  request.on("error", () => {});
  deepEq(
    [request.getHeader("host"), request.getHeader("authorization")],
    ["127.0.0.1:1", "Basic dTpw"],
    "empty Host and authorization headers",
  );
  request.destroy();
  throws(
    () => http.request({ host: "127.0.0.1", port: 1 }, {}),
    "ERR_INVALID_ARG_TYPE",
    "a callback that isn't a function",
  );
  throws(
    () => http.request("http://127.0.0.1:1", {}, "callback"),
    "ERR_INVALID_ARG_TYPE",
    "a string callback",
  );
  const error = throws(() => http.get("nope"), "ERR_INVALID_URL", "an invalid URL");
  eq(error.input, "nope", "the input of ERR_INVALID_URL");
}

// The response start lines `insecureHTTPParser` accepts.
for (const start of [
  "HTTP/1.1 200 OK\n",
  "HTTP/1.2 200 OK\r\n",
  "HTTP/1.0 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\n",
]) {
  const port = await serve((connection) => connection.write(`${start}Content-Length: 2\r\n\r\nok`));
  const request = http.get({ host: "127.0.0.1", port, agent: false, insecureHTTPParser: true });
  const [response] = await within(once(request, "response"), JSON.stringify(start));
  deepEq([response.statusCode, response.statusMessage], [200, "OK"], JSON.stringify(start));
  response.resume();
  await within(once(response, "end"), `the end after ${JSON.stringify(start)}`);
  request.destroy();
}

// The errors and the default headers of `fetch`.
{
  const closed = net.createServer().listen(0, "127.0.0.1");
  await once(closed, "listening");
  const closedPort = closed.address().port;
  closed.close();
  await once(closed, "close");
  const error = await within(
    fetch(`http://127.0.0.1:${closedPort}/`).catch((error) => error),
    "a refused fetch",
  );
  deepEq([error.constructor, error.message], [TypeError, "fetch failed"], "a refused fetch");
  const { code, syscall, address, port, message } = error.cause;
  deepEq(
    [code, syscall, address, port, message],
    ["ECONNREFUSED", "connect", "127.0.0.1", closedPort, `connect ECONNREFUSED 127.0.0.1:${closedPort}`],
    "the cause of a refused fetch",
  );
  const unknown = await fetch("x:y").catch((error) => error);
  deepEq([unknown.message, unknown.cause instanceof Error], ["fetch failed", true], "fetch of x:");

  const sentHeaders = async (init) => {
    let received = "";
    const server = net.createServer((connection) => {
      connection.on("data", (chunk) => {
        received += chunk;
        if (received.includes("\r\n\r\n")) connection.end(ok);
      });
    });
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    await within(fetch(`http://127.0.0.1:${server.address().port}/`, init), "a fetch");
    server.close();
    const value = (name) => new RegExp(`^${name}: (.*)\r$`, "im").exec(received)?.[1];
    return ["accept", "accept-language", "sec-fetch-mode", "user-agent"].map(value);
  };
  deepEq(await sentHeaders({}), ["*/*", "*", "cors", "node"], "the default headers");
  const headers = { Accept: "a/b", "Accept-Language": "de", "Sec-Fetch-Mode": "x", "User-Agent": "own" };
  deepEq(await sentHeaders({ headers, mode: "no-cors" }), ["a/b", "de", "no-cors", "own"], "given headers");
}

// A `fetch` whose connection the server closes, or whose body can't be decoded.
{
  const chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\npart\r\n";
  const responses = {
    "/none": "",
    "/length": "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\npart",
    "/chunked": chunked,
    "/gzip": "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 4\r\n\r\npart",
  };
  const port = await serve((connection, line) => connection.end(responses[line.split(" ")[1]]));
  const failure = async (path, read) => {
    const reading = fetch(`http://127.0.0.1:${port}${path}`).then(read);
    const error = await within(reading.catch((error) => error), `the failure of ${path}`);
    const { cause } = error;
    return [error.constructor, error.message, cause.name, cause.code, cause.message];
  };
  const text = (response) => response.text();
  const iterate = async (response) => {
    for await (const _ of response.body);
  };
  const closed = ["SocketError", "UND_ERR_SOCKET", "other side closed"];
  deepEq(await failure("/none", text), [TypeError, "fetch failed", ...closed], "no response");
  for (const read of [text, iterate]) {
    for (const path of ["/length", "/chunked"]) {
      deepEq(await failure(path, read), [TypeError, "terminated", ...closed], `an incomplete body of ${path}`);
    }
    const undecodable = ["Error", "Z_DATA_ERROR", "incorrect header check"];
    deepEq(await failure("/gzip", read), [TypeError, "terminated", ...undecodable], "a body that isn't gzip");
  }
}
