// `https.request`, `https.Agent` and `https.createServer` over `node:tls`, for the options that the
// host's HTTP client has no equivalent for.

import fs from "node:fs";
import https from "node:https";
import net from "node:net";
import tls from "node:tls";
import { deepEq, eq, once, within } from "./harness.mjs";

const fixture = (name) => fs.readFileSync(new URL(`../../../../platform/tests/fixtures/tls/${name}.pem`, import.meta.url));
const key = fixture("key");
const ca = fixture("root");

const server = https.createServer({ key, cert: fixture("leaf"), ca, requestCert: true, rejectUnauthorized: false }, (request, response) => {
  let length = 0;
  request.on("data", (chunk) => (length += chunk.length));
  request.on("end", () => {
    const { socket } = request;
    const subject = socket.authorized ? socket.getPeerCertificate().subject.CN : "nobody";
    response.end(JSON.stringify([request.method, request.url, length, subject, socket.servername, socket.encrypted]));
  });
});
eq(server instanceof tls.Server && server instanceof https.Server, true, "the class of the server");
server.on("tlsClientError", () => {});
server.listen(0, "127.0.0.1");
await within(once(server, "listening"), "listening");
const { port } = server.address();

/** The parsed body of the response to a request, or the code of its error. */
function request(options, body) {
  const result = new Promise((resolve) => {
    const sent = https.request({ host: "localhost", port, family: 4, ...options }, (response) => {
      let text = "";
      response.setEncoding("utf8").on("data", (chunk) => (text += chunk));
      response.on("end", () => resolve(Object.assign(JSON.parse(text), { socket: response.socket, sent })));
    });
    sent.on("error", (error) => resolve(error.code ?? error.message));
    sent.end(body);
  });
  return within(result, "a response");
}

// Verified requests, with a body and a client certificate.
deepEq(await request({ ca, path: "/a" }), ["GET", "/a", 0, "nobody", "localhost", true], "a request with `ca`");
deepEq(
  await request({ ca, key, cert: fixture("client"), method: "POST" }, "x".repeat(100_000)),
  ["POST", "/", 100_000, "client", "localhost", true],
  "a request with a client certificate",
);
deepEq(await request({ rejectUnauthorized: false }), ["GET", "/", 0, "nobody", "localhost", true], "an unverified request");

// Servers that aren't accepted.
eq(await request({}), "SELF_SIGNED_CERT_IN_CHAIN", "a server with an unknown issuer");
eq(await request({ ca: fixture("old-root") }), "SELF_SIGNED_CERT_IN_CHAIN", "a server with another issuer");
eq(await request({ ca, servername: "other.test" }), "ERR_TLS_CERT_ALTNAME_INVALID", "a server with another name");
eq(await request({ ca, checkServerIdentity: () => new Error("pinned") }), "pinned", "checkServerIdentity");

// Connections are only shared by requests with the same options.
{
  const agent = new https.Agent({ keepAlive: true, maxSockets: 1 });
  const reused = async (options) => {
    const { sent, socket } = await request({ agent, ...options });
    await new Promise((resolve) => setImmediate(resolve));
    return [sent.reusedSocket, socket];
  };
  const [, first] = await reused({ rejectUnauthorized: false });
  eq((await reused({ rejectUnauthorized: false }))[1], first, "the same options");
  eq((await reused({ ca }))[0], false, "a verified request after an unverified one");
  eq(await request({ agent }), "SELF_SIGNED_CERT_IN_CHAIN", "a request without options");
  let checks = 0;
  const checkServerIdentity = () => void checks++;
  await reused({ ca, checkServerIdentity });
  await reused({ ca, checkServerIdentity });
  eq(checks, 2, "checks of requests with their own checkServerIdentity");
  eq((await reused({ ca }))[0], true, "the connection without it");
  agent.destroy();
}

// The options of the agent, and an agent with its own connections.
{
  const agent = new https.Agent({ ca });
  deepEq((await request({ agent })).slice(0, 2), ["GET", "/"], "an agent with `ca`");
  agent.destroy();

  const tunnel = new https.Agent();
  tunnel.createConnection = (options, callback) => {
    const plain = net.connect(port, "127.0.0.1", () => callback(null, tls.connect({ socket: plain, ca, servername: "localhost" })));
  };
  deepEq((await request({ agent: tunnel, host: "unknown.invalid" })).slice(0, 2), ["GET", "/"], "an agent with createConnection");
  tunnel.destroy();
}

// The default agent, with `tls.setDefaultCACertificates`.
{
  const defaults = tls.getCACertificates("default");
  tls.setDefaultCACertificates([ca]);
  deepEq((await request({})).slice(0, 2), ["GET", "/"], "a default certificate");
  tls.setDefaultCACertificates(defaults);
}

server.closeAllConnections();
server.close();
await within(once(server, "close"), "closing");
