// `node:tls` over loopback connections and streams, with the certificates of
// `crates/platform/tests/fixtures/tls`.

import { X509Certificate, createPrivateKey } from "node:crypto";
import fs from "node:fs";
import net from "node:net";
import tls from "node:tls";
import { Duplex, duplexPair } from "node:stream";
import { deepEq, eq, once, throws, within } from "./harness.mjs";

const fixture = (name) => fs.readFileSync(new URL(`../../../../platform/tests/fixtures/tls/${name}.pem`, import.meta.url));
const key = fixture("key");
const ca = fixture("root");
const leaf = { key, cert: fixture("leaf") };

/** A TLS server with `options`, which sends back what it receives, on a port of its own. */
async function serve(options = {}, listener = (socket) => socket.on("error", () => {}).pipe(socket)) {
  const server = tls.createServer({ ...leaf, ...options }, listener);
  server.on("tlsClientError", () => {});
  server.listen(0, "127.0.0.1");
  await within(once(server, "listening"), "listening");
  return server;
}

/**
 * Connect to `server` with `options`, and return the socket's events until it is closed, after
 * exchanging `ping` if the server is accepted.
 */
async function attempt(server, options = {}) {
  const socket = tls.connect({ port: server.address().port, host: "127.0.0.1", ...options });
  const result = { socket, events: [], error: undefined, received: "" };
  for (const event of ["connect", "secure", "secureConnect", "end", "close"]) {
    socket.on(event, () => result.events.push(event));
  }
  socket.on("error", (error) => {
    result.events.push("error");
    result.error = error;
  });
  socket.on("data", (chunk) => {
    result.received += chunk;
    socket.end();
  });
  socket.on("secureConnect", () => {
    result.authorized = socket.authorized;
    result.protocol = socket.getProtocol();
    socket.write("ping");
  });
  await within(once(socket, "close"), "the connection's close");
  return result;
}

const servers = {};
for (const name of ["leaf", "expired", "future", "self", "chain", "client"]) {
  servers[name] = await serve({ cert: fixture(name) });
}

// A verified connection.
{
  const { socket, events, received, authorized, protocol } = await attempt(servers.leaf, { ca });
  deepEq(events, ["connect", "secureConnect", "secure", "end", "close"], "the events of a connection");
  deepEq([received, authorized, protocol], ["ping", true, "TLSv1.3"], "a verified connection");
  eq(socket instanceof tls.TLSSocket && socket instanceof net.Socket, true, "the socket's class");
  deepEq([socket.encrypted, socket.authorizationError], [true, null], "the socket's properties");
}

// Certificates that aren't accepted.
for (const [name, options, code] of [
  ["leaf", {}, "UNABLE_TO_VERIFY_LEAF_SIGNATURE"],
  ["leaf", { ca: fixture("old-root") }, "UNABLE_TO_VERIFY_LEAF_SIGNATURE"],
  ["leaf", { ca, servername: "other.test" }, "ERR_TLS_CERT_ALTNAME_INVALID"],
  ["leaf", { ca, rejectUnauthorized: undefined }, "ok"],
  ["leaf", { ca: [], rejectUnauthorized: null }, "UNABLE_TO_VERIFY_LEAF_SIGNATURE"],
  ["expired", { ca }, "CERT_HAS_EXPIRED"],
  ["future", { ca }, "CERT_NOT_YET_VALID"],
  ["self", { ca }, "DEPTH_ZERO_SELF_SIGNED_CERT"],
  ["self", { ca: fixture("self") }, "ok"],
  ["chain", { ca }, "ok"],
  ["client", { ca }, "INVALID_PURPOSE"],
]) {
  const { error, events, received, socket, authorized } = await attempt(servers[name], options);
  const what = `${name} with ${JSON.stringify(Object.keys(options))}`;
  eq(error?.code ?? "ok", code, what);
  if (code === "ok") {
    deepEq([authorized, received], [true, "ping"], what);
    continue;
  }
  deepEq([events.includes("secureConnect"), received, socket.authorized], [false, "", false], what);
  // The same certificate if the program asks for unauthorized connections.
  const unauthorized = await attempt(servers[name], { ...options, rejectUnauthorized: false });
  deepEq([unauthorized.error, unauthorized.received, unauthorized.authorized], [undefined, "ping", false], `unauthorized: ${what}`);
  eq(unauthorized.socket.authorizationError, code, `authorizationError: ${what}`);
}

// A rejected server gets no data, and none of the client's certificate.
{
  const got = [];
  const options = { ca, requestCert: true, rejectUnauthorized: false };
  const server = await serve(options, (socket) => {
    got.push("connection");
    socket.on("data", (chunk) => got.push(String(chunk))).on("error", () => {});
  });
  const client = { key, cert: fixture("client"), port: server.address().port, host: "127.0.0.1" };
  for (const reject of [{}, { ca, checkServerIdentity: () => new Error("no") }]) {
    const socket = tls.connect({ ...client, ...reject });
    socket.write("secret");
    socket.on("error", () => {});
    await within(once(socket, "close"), "a rejected server");
  }
  await new Promise((resolve) => setTimeout(resolve, 20));
  deepEq(got, [], "what a rejected server got");
  server.close();
}

// `checkServerIdentity` gets the name and the certificate, and replaces the default check.
{
  const calls = [];
  const check = (host, certificate) => void calls.push([host, certificate.subject.CN, certificate.issuerCertificate.subject.CN]);
  const { error } = await attempt(servers.leaf, { ca, servername: "other.test", checkServerIdentity: check });
  deepEq([error, calls], [undefined, [["other.test", "localhost", "test root"]]], "checkServerIdentity");
  const rejected = await attempt(servers.leaf, { ca, checkServerIdentity: () => new Error("pinned") });
  eq(rejected.error.message, "pinned", "an error of checkServerIdentity");
  const untrusted = [];
  await attempt(servers.self, { checkServerIdentity: () => untrusted.push(1) });
  deepEq(untrusted, [], "checkServerIdentity for an untrusted server");
}

// `tls.checkServerIdentity`.
{
  const check = (host, subjectaltname, CN = "cn.test") => tls.checkServerIdentity(host, { subject: { CN }, subjectaltname });
  eq(check("a.test", "DNS:a.test"), undefined, "a DNS name");
  eq(check("A.test.", "DNS:a.test"), undefined, "a DNS name in another case with a dot");
  eq(check("b.a.test", "DNS:*.a.test"), undefined, "a wildcard");
  for (const [host, names] of [
    ["c.b.a.test", "DNS:*.a.test"],
    ["a.test", "DNS:*.a.test"],
    ["127.0.0.1", "DNS:127.0.0.1"],
    ["127.0.0.2", "IP Address:127.0.0.1"],
    ["cn.test", "DNS:a.test"],
    ["localhost", 'DNS:"a.test\\u002c DNS:localhost"'],
  ]) {
    eq(check(host, names).code, "ERR_TLS_CERT_ALTNAME_INVALID", `${host} for ${names}`);
  }
  eq(check("cn.test", undefined), undefined, "the common name without other names");
}

// An upgrade of a connected socket, as database drivers do it.
{
  const server = net.createServer((plain) => {
    plain.once("data", (request) => {
      eq(String(request), "SSL?", "the request to upgrade");
      plain.write("S");
      const secure = new tls.TLSSocket(plain, { isServer: true, ...leaf });
      secure.on("data", (chunk) => secure.end(`got ${chunk}`));
    });
  });
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const plain = net.connect(server.address().port, "127.0.0.1");
  plain.write("SSL?");
  const [answer] = await within(once(plain, "data"), "the answer to the upgrade");
  eq(String(answer), "S", "the answer to the upgrade");
  plain.removeAllListeners("data");
  const secure = tls.connect({ socket: plain, ca, servername: "localhost" });
  secure.write("query");
  const [data] = await within(once(secure, "data"), "data after the upgrade");
  eq(String(data), "got query", "data after the upgrade");
  const closed = Promise.all([once(plain, "close"), once(secure, "close")]);
  secure.end();
  await within(closed, "the close of both sockets");
  server.close();
}

// TLS over streams, with writes larger than their buffers.
{
  const [clientSide, serverSide] = duplexPair();
  const server = new tls.TLSSocket(serverSide, { isServer: true, ...leaf });
  const client = tls.connect({ socket: clientSide, ca, servername: "localhost" });
  let length = 0;
  server.on("data", (chunk) => (length += chunk.length));
  const ended = once(server, "end");
  client.end(Buffer.alloc(300_000, "x"));
  await within(ended, "the end of the stream");
  eq(length, 300_000, "bytes over a stream");
  eq(clientSide instanceof Duplex, true, "the carrier");
}

// SNI, ALPN and the certificate of a server name.
{
  const server = await serve({ ALPNProtocols: ["h2", "http/1.1"] }, (socket) => socket.end(`${socket.servername} ${socket.alpnProtocol}`));
  server.addContext("*.test", { key, cert: fixture("self") });
  const options = { ALPNProtocols: ["http/1.1"], rejectUnauthorized: false };
  const named = await attempt(server, { ...options, servername: "a.test" });
  eq(named.received, "a.test http/1.1", "the negotiated names");
  eq(named.socket.alpnProtocol, "http/1.1", "alpnProtocol");
  eq(named.socket.authorizationError, "DEPTH_ZERO_SELF_SIGNED_CERT", "the certificate of addContext");
  const none = await attempt(server, { ...options, ALPNProtocols: ["x"], servername: "a.test" });
  eq(none.error.code, "ERR_SSL_TLSV1_ALERT_NO_APPLICATION_PROTOCOL", "no common protocol");
  server.close();
}

// Client certificates.
for (const [reject, given, expected] of [
  [true, true, "true null"],
  [false, false, "false UNABLE_TO_GET_ISSUER_CERT"],
  [true, false, undefined],
]) {
  const server = await serve({ ca, requestCert: true, rejectUnauthorized: reject }, (socket) => {
    socket.end(`${socket.authorized} ${socket.authorizationError}`);
  });
  const errors = [];
  server.on("tlsClientError", (error) => errors.push(error.code));
  const identity = given ? { key, cert: fixture("client") } : {};
  const { received, error } = await attempt(server, { ca, ...identity });
  if (expected === undefined) {
    deepEq([received, errors], ["", ["ERR_SSL_PEER_DID_NOT_RETURN_A_CERTIFICATE"]], "a missing client certificate");
    // The server closes the connection right after its alert, which resets it if `ping` arrives.
    eq(["ERR_SSL_TLSV13_ALERT_CERTIFICATE_REQUIRED", "ECONNRESET", "EPIPE"].includes(error?.code), true, `the client's error, ${error?.code}`);
  } else {
    eq(received, expected, "a client certificate");
  }
  server.close();
}

// Versions.
{
  const server = await serve({ maxVersion: "TLSv1.2" });
  const old = await attempt(server, { ca });
  deepEq([old.protocol, old.received], ["TLSv1.2", "ping"], "TLS 1.2");
  const failed = await attempt(server, { ca, minVersion: "TLSv1.3" });
  eq(failed.error.code, "ERR_SSL_TLSV1_ALERT_PROTOCOL_VERSION", "no common version");
  server.close();
}

// Sessions resume with the same context, and only for the same host.
{
  const secureContext = tls.createSecureContext({ ca });
  const connect = async (options, event) => {
    const socket = tls.connect({ port: servers.leaf.address().port, host: "127.0.0.1", secureContext, ...options });
    const awaited = within(once(socket, event), event);
    socket.write("x");
    const [value] = await awaited;
    const reused = socket.isSessionReused();
    socket.destroy();
    return [value, reused];
  };
  const [ticket, reused] = await connect({ servername: "localhost" }, "session");
  eq(reused, false, "the first connection");
  const resumed = await connect({ servername: "localhost", session: ticket }, "data");
  eq(resumed[1], true, "a resumed session");
  const [other] = await connect({ servername: "localhost" }, "session");
  const elsewhere = tls.connect({
    port: servers.leaf.address().port,
    host: "127.0.0.1",
    ca,
    servername: "other.test",
    session: other,
    checkServerIdentity: () => undefined,
  });
  await within(once(elsewhere, "secureConnect"), "a session of another host");
  eq(elsewhere.isSessionReused(), false, "a session of another host");
  elsewhere.destroy();
}

// A peer that doesn't use TLS, and one that closes during the handshake.
for (const [listener, code] of [
  [(socket) => socket.end("HTTP/1.1 400 Bad Request\r\n\r\n"), "ERR_SSL_WRONG_VERSION_NUMBER"],
  [(socket) => socket.end(), "ECONNRESET"],
]) {
  const server = net.createServer(listener);
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  eq((await attempt(server, { ca })).error.code, code, "a failed handshake");
  server.close();
}

// The rejection of a `secureConnection` listener destroys the socket.
{
  const reason = new Error("listener");
  let failed;
  const server = await serve({}, (socket) => {
    failed = once(socket, "error");
    server[Symbol.for("nodejs.rejection")](reason, "secureConnection", socket);
  });
  await attempt(server, { ca });
  eq((await within(failed, "the captured rejection"))[0], reason, "a captured rejection");
  server.close();
}

// The certificates of a connection as `X509Certificate`.
{
  const server = await serve({ cert: fixture("chain"), ca, requestCert: true });
  const accepted = within(once(server, "secureConnection"), "a connection");
  const socket = tls.connect({ port: server.address().port, host: "127.0.0.1", ca, key, cert: fixture("client") });
  await within(once(socket, "secureConnect"), "secureConnect");
  const peer = socket.getPeerX509Certificate();
  eq(peer instanceof X509Certificate, true, "getPeerX509Certificate");
  eq(peer.toString(), new X509Certificate(fixture("chain")).toString(), "the certificate of the server");
  eq(peer.issuerCertificate.subject, "CN=test intermediate", "the issuer that the server sent");
  eq(socket.getX509Certificate().subject, "CN=client", "getX509Certificate of a client");
  const [serverSocket] = await accepted;
  eq(serverSocket.getPeerX509Certificate().subject, "CN=client", "the certificate of the client");
  eq(serverSocket.getX509Certificate().subject, "CN=localhost", "getX509Certificate of a server");
  socket.destroy();
  eq(socket.getPeerX509Certificate(), undefined, "getPeerX509Certificate of a destroyed socket");
  eq(socket.getX509Certificate(), undefined, "getX509Certificate of a destroyed socket");
  server.close();
}

// Contexts and their errors.
{
  throws(() => tls.createSecureContext({ minVersion: "TLSv1.4" }), "ERR_TLS_INVALID_PROTOCOL_VERSION", "minVersion");
  throws(() => tls.createSecureContext({ key, cert: ca }), "ERR_OSSL_X509_KEY_VALUES_MISMATCH", "a key of another certificate");
  throws(() => tls.createSecureContext({ cert: "x" }), "ERR_OSSL_PEM_NO_START_LINE", "a malformed certificate");
  throws(() => tls.createSecureContext({ ciphers: "NONE" }), "ERR_SSL_NO_CIPHER_MATCH", "unknown ciphers");
  throws(() => tls.createSecureContext({ pfx: Buffer.alloc(1) }), "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", "pfx");
  throws(() => tls.connect({ port: 1, pskCallback() {} }), "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", "pskCallback");
  tls.createSecureContext({ key: fixture("encrypted-key"), passphrase: "secret", cert: fixture("leaf") });
  // A key in PEM with a `DEK-Info` header.
  const legacy = createPrivateKey(key).export({ type: "sec1", format: "pem", cipher: "aes-128-cbc", passphrase: "secret" });
  tls.createSecureContext({ key: legacy, passphrase: "secret", cert: fixture("leaf") });
  tls.createSecureContext({ key: [{ pem: legacy, passphrase: "secret" }], cert: fixture("leaf") });
  for (const passphrase of ["wrong", undefined]) {
    throws(() => tls.createSecureContext({ key: legacy, passphrase, cert: fixture("leaf") }), "ERR_OSSL_BAD_DECRYPT", "a wrong passphrase");
  }
  eq(tls.DEFAULT_MIN_VERSION, "TLSv1.2", "DEFAULT_MIN_VERSION");
  eq(tls.getCiphers().includes("tls_aes_128_gcm_sha256"), true, "getCiphers");
  eq(tls.rootCertificates.length > 100 && Object.isFrozen(tls.rootCertificates), true, "rootCertificates");
}

// Default certificates.
{
  const before = tls.getCACertificates("default");
  tls.setDefaultCACertificates([ca]);
  eq((await attempt(servers.leaf)).error, undefined, "a default certificate");
  tls.setDefaultCACertificates([]);
  eq((await attempt(servers.leaf)).error.code, "UNABLE_TO_VERIFY_LEAF_SIGNATURE", "no default certificates");
  throws(() => tls.setDefaultCACertificates(["x"]), "ERR_CRYPTO_OPERATION_FAILED", "an invalid default certificate");
  tls.setDefaultCACertificates(before);
}

for (const server of Object.values(servers)) server.close();
