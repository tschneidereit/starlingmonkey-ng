// `node:net` sockets and servers on the loopback interface, socket addresses and block lists, and
// `node:dns` lookups that need no name server.

import net, { Server, Socket } from "node:net";
import dns from "node:dns";
import dnsPromises from "node:dns/promises";
import diagnosticsChannel from "node:diagnostics_channel";
import { Duplex } from "node:stream";
import { getEventListeners } from "node:events";
import { eq, deepEq, once, throws, within } from "./harness.mjs";

// `wasi:sockets` can't reset a connection.
const wasm = process.arch === "wasm32";

const closed = (socket) => (socket.destroyed ? Promise.resolve() : once(socket, "close"));

// A server that upper-cases what it receives, and ends with "!" once the client ends.
const accepted = [];
const server = net.createServer((socket) => {
  accepted.push(socket);
  socket.on("data", (data) => socket.write(data.toString().toUpperCase()));
  socket.on("end", () => socket.end("!"));
});
eq(server instanceof Server, true, "createServer");
eq(server.address(), null, "address before listen");
await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
const { address, family, port } = server.address();
deepEq([address, family, port > 0], ["127.0.0.1", "IPv4", true], "server address");
throws(() => server.listen(0), "ERR_SERVER_ALREADY_LISTEN", "listening twice");

// Connecting, writing before the connection is up, half-closing.
{
  const client = net.connect(port, "127.0.0.1");
  eq(client instanceof Socket && client instanceof Duplex, true, "sockets are Duplexes");
  deepEq([client.connecting, client.pending, client.readyState], [true, true, "opening"], "connecting");
  client.write("hello");
  const received = [];
  client.on("data", (data) => received.push(data.toString()));
  await once(client, "connect");
  deepEq([client.remoteAddress, client.remotePort, client.readyState, client.pending], ["127.0.0.1", port, "open", false], "connected");
  eq(client.address().address, "127.0.0.1", "socket address");
  if (accepted.length === 0) await within(once(server, "connection"), "accepting");
  const [, connections] = await new Promise((resolve) => server.getConnections((...args) => resolve(args)));
  eq(connections, 1, "getConnections");
  client.end();
  const [hadError] = await once(client, "close");
  eq(hadError, false, "close after end has no error");
  eq(received.join(""), "HELLO!", "the server's replies, after the client ended");
  deepEq([client.bytesWritten, client.bytesRead], [5, 6], "byte counts");
  deepEq([client.remoteAddress, client.localPort, client.pending], ["127.0.0.1", undefined, true], "addresses after close");
  await within(closed(accepted[0]), "the server's socket closing");
  const [, open] = await new Promise((resolve) => server.getConnections((...args) => resolve(args)));
  eq(open, 0, "getConnections counts open connections");
}

// Idle timeouts and destroy.
{
  const client = net.createConnection({ port, host: "127.0.0.1" });
  await once(client, "connect");
  let timedOut = false;
  client.setTimeout(20, () => {
    timedOut = true;
    client.destroy();
  });
  await once(client, "close");
  eq(timedOut && client.destroyed, true, "setTimeout");
}

// Strings are written with `decodeStrings: false`.
{
  const client = net.connect({ port, host: "127.0.0.1", decodeStrings: false });
  const received = [];
  client.on("data", (data) => received.push(data.toString()));
  client.end("abc");
  await within(once(client, "close"), "a string write");
  eq(received.join(""), "ABC!", "decodeStrings: false");
}

// The end of the connection arrives without a consumer.
{
  const ended = [];
  const quiet = net.createServer({ allowHalfOpen: true }, (socket) => {
    socket.on("end", () => {
      ended.push(socket.allowHalfOpen);
      setTimeout(() => socket.end("late"), 10);
    });
  });
  await new Promise((resolve) => quiet.listen(0, "127.0.0.1", resolve));
  const client = net.connect({ port: quiet.address().port, host: "127.0.0.1" });
  const received = [];
  client.on("data", (data) => received.push(data.toString()));
  client.end();
  await within(once(client, "close"), "a half-open exchange");
  deepEq([ended, received.join("")], [[true], "late"], "allowHalfOpen servers");
  const closing = new Promise((resolve) => quiet.close(resolve));
  await within(closing, "closing a drained server");
}

// A write followed by `destroy` reaches the peer, from the `connection` listener and after a read.
{
  const destroying = net.createServer((socket) => {
    socket.write("accepted ");
    socket.destroy();
  });
  const replying = net.createServer((socket) => {
    socket.once("data", (data) => {
      socket.write(`read ${data}`);
      socket.destroy();
    });
  });
  for (const server of [destroying, replying]) {
    await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  }
  const received = [];
  for (const server of [destroying, replying]) {
    const client = net.connect(server.address().port, "127.0.0.1");
    client.on("data", (data) => received.push(data.toString()));
    client.on("error", () => {});
    if (server === replying) client.write("request");
    await within(once(client, "close"), "a destroyed peer's connection closing");
    await within(new Promise((resolve) => server.close(resolve)), "closing a destroying server");
  }
  eq(received.join(""), "accepted read request", "writes before destroy");
}

// Errors.
{
  const inUse = net.createServer();
  const [listenError] = await new Promise((resolve) => {
    inUse.on("error", (...args) => resolve(args));
    inUse.listen(port, "127.0.0.1");
  });
  deepEq([listenError.code, listenError.syscall, listenError.port], ["EADDRINUSE", "listen", port], "listening on a used port");
  await within(new Promise((resolve) => server.close(resolve)), "closing the server");
  eq(server.listening, false, "close");
  const [notRunning] = await new Promise((resolve) => net.createServer().close((...args) => resolve(args)));
  eq(notRunning.code, "ERR_SERVER_NOT_RUNNING", "closing a server that isn't listening");
  const refused = net.connect(port, "127.0.0.1");
  const [error] = await once(refused, "error");
  deepEq([error.code, error.syscall, error.address, error.port], ["ECONNREFUSED", "connect", "127.0.0.1", port], "connection errors");
  eq(error.message, `connect ECONNREFUSED 127.0.0.1:${port}`, "connection error message");
  eq((await once(refused, "close"))[0], true, "close after an error");
  throws(() => net.connect({ port: 42, hints: 3370 }), "ERR_INVALID_ARG_VALUE", "connect hints");
  throws(() => net.connect({ port: 1, host: "localhost", family: 5 }), "ERR_INVALID_ARG_VALUE", "connect families");
  net.connect({ port: 1, host: "127.0.0.1", family: 5 }).on("error", () => {}).destroy();
  throws(() => net.setDefaultAutoSelectFamily("x"), "ERR_INVALID_ARG_TYPE", "setDefaultAutoSelectFamily");
  throws(() => net.setDefaultAutoSelectFamilyAttemptTimeout(1.5), "ERR_OUT_OF_RANGE", "setDefaultAutoSelectFamilyAttemptTimeout integers");
  throws(() => net.setDefaultAutoSelectFamilyAttemptTimeout(-5), "ERR_OUT_OF_RANGE", "setDefaultAutoSelectFamilyAttemptTimeout range");
  const timeout = net.getDefaultAutoSelectFamilyAttemptTimeout();
  net.setDefaultAutoSelectFamilyAttemptTimeout(5);
  eq(net.getDefaultAutoSelectFamilyAttemptTimeout(), 10, "attempt timeouts below 10 become 10");
  net.setDefaultAutoSelectFamilyAttemptTimeout(timeout);
  const listener = () => {};
  deepEq(net._normalizeArgs({}), [{}, null], "_normalizeArgs of an object without a length");
  deepEq(net._normalizeArgs({ length: "x" }), [{}, null], "_normalizeArgs of a non-numeric length");
  deepEq(net._normalizeArgs({ length: -1, 0: { a: 1 } }), [{ a: 1 }, null], "_normalizeArgs ignores a negative length");
  deepEq(net._normalizeArgs([80, "h"]), [{ port: 80, host: "h" }, null], "_normalizeArgs of a port and a host");
  eq(net._normalizeArgs({ length: "2", 0: 80, 1: listener })[1], listener, "_normalizeArgs of a string length");
  throws(() => net._normalizeArgs({ length: 2n }), TypeError, "_normalizeArgs of a BigInt length");
  throws(() => net.createServer().listen({ path: "/tmp/socket" }), "ERR_METHOD_NOT_IMPLEMENTED", "IPC paths");
  throws(() => net.createServer().getConnections(1), "ERR_INVALID_ARG_TYPE", "getConnections needs a callback");
}

// Lookups.
{
  const [lookupError, lookedUp, lookedUpFamily] = await new Promise((resolve) => dns.lookup("localhost", (...args) => resolve(args)));
  eq(lookupError, null, "lookup");
  eq(net.isIP(lookedUp), lookedUpFamily, "lookup gives an address and its family");
  deepEq(await dnsPromises.lookup("127.0.0.1", { all: true }), [{ address: "127.0.0.1", family: 4 }], "literal addresses");
  eq(dns.promises.lookup, dnsPromises.lookup, "dns.promises");
  deepEq(await dnsPromises.lookup("::1", 4), { address: "::1", family: 6 }, "literal addresses keep their family");
  const warned = new Promise((resolve) => process.once("warning", resolve));
  deepEq(await new Promise((resolve) => dns.lookup("", (...args) => resolve(args))), [null, null, 4], "empty host names");
  const warning = await within(warned, "the empty host name warning");
  deepEq(
    [warning.name, warning.code, warning.message],
    ["DeprecationWarning", "DEP0118", 'The provided hostname "" is not a valid hostname, and is supported in the dns module solely for compatibility.'],
    "empty host name warning",
  );
  Object.defineProperty(Object.prototype, "address", { set() { throw new Error("setter called"); }, configurable: true });
  try {
    deepEq(await dnsPromises.lookup("127.0.0.1"), { address: "127.0.0.1", family: 4 }, "results don't call setters");
  } finally {
    delete Object.prototype.address;
  }
  throws(() => dns.lookup("localhost", { family: "4" }, () => {}), "ERR_INVALID_ARG_VALUE", "family values");
  throws(() => dns.lookup("localhost", { all: 1 }, () => {}), "ERR_INVALID_ARG_TYPE", "all is a boolean");
  const mapped = await dnsPromises.lookup("localhost", { family: 6, hints: dns.V4MAPPED | dns.ALL, all: true });
  eq(mapped.every((entry) => entry.family === 6), true, "V4MAPPED gives IPv6 addresses");
  eq(mapped.at(-1).address, "::ffff:127.0.0.1", "V4MAPPED with ALL adds the mapped IPv4 addresses");
  const v6 = await dnsPromises.lookup("localhost", { family: 6, hints: dns.V4MAPPED, all: true });
  eq(v6.length > 0 && v6.every((entry) => entry.family === 6), true, "V4MAPPED alone gives IPv6 addresses");
  eq(dns.getDefaultResultOrder(), "verbatim", "getDefaultResultOrder");
  dns.setDefaultResultOrder("ipv4first");
  eq(dnsPromises.getDefaultResultOrder(), "ipv4first", "setDefaultResultOrder");
  dns.setDefaultResultOrder("verbatim");
  throws(() => dns.setDefaultResultOrder("bogus"), "ERR_INVALID_ARG_VALUE", "result orders");
}

// Socket addresses and block lists.
{
  const { BlockList, SocketAddress } = net;
  deepEq(new SocketAddress().toJSON(), { address: "127.0.0.1", port: 0, family: "ipv4", flowlabel: 0 }, "SocketAddress defaults");
  const mapped = new SocketAddress({ address: "0::ffff:102:304", family: "IPv6", port: "80", flowlabel: 5 });
  deepEq([mapped.address, mapped.port, mapped.family, mapped.flowlabel], ["::ffff:1.2.3.4", 80, "ipv6", 5], "IPv6 addresses");
  deepEq(["::0.0.0.1", "1::1.2.3.4", "::1.2.3.4", "1:2:3:4:5:6:7::", "fe80::1%eth0"].map((address) => new SocketAddress({ address, family: "ipv6" }).address),
    ["::1", "1::102:304", "::1.2.3.4", "1:2:3:4:5:6:7:0", "fe80::1"], "IPv6 formatting");
  throws(() => new SocketAddress({ address: "01.2.3.4" }), "ERR_INVALID_ADDRESS", "IPv4 parsing");
  throws(() => new SocketAddress({ family: "IPV4" }), "ERR_INVALID_ADDRESS", "the default address follows the family as given");
  throws(() => new SocketAddress({ family: "foo" }), "ERR_INVALID_ARG_VALUE", "families");
  throws(() => new SocketAddress([]), "ERR_INVALID_ARG_TYPE", "options");
  throws(() => new SocketAddress({ port: -1 }), "ERR_SOCKET_BAD_PORT", "SocketAddress ports");
  throws(() => new SocketAddress({ flowlabel: -1 }), "ERR_OUT_OF_RANGE", "flow labels");
  let called;
  try { SocketAddress(); } catch (error) { called = error.message; }
  eq(called, "Class constructor SocketAddress cannot be invoked without 'new'", "class constructors need new");
  const parsed = [["1.2.3.4", "1.2.3.4", 0], ["192.168.257:1", "192.168.1.1", 1], ["0xffffffff", "255.255.255.255", 0], ["[1::8]:123", "1::8", 123], ["1.2.3.4:80", "1.2.3.4", 0]];
  for (const [input, address, port] of parsed) deepEq([SocketAddress.parse(input)?.address, SocketAddress.parse(input)?.port], [address, port], `parse(${input})`);
  deepEq(["not an ip", "abc.123", "259.1.1.1", "12:12:12"].map((input) => SocketAddress.parse(input)), [undefined, undefined, undefined, undefined], "parse failures");
  eq(SocketAddress.isSocketAddress(mapped) && !SocketAddress.isSocketAddress({}), true, "isSocketAddress");

  const list = new BlockList();
  list.addAddress("1.1.1.1");
  list.addAddress("::ffff:1.1.1.2", "ipv6");
  list.addRange("10.0.0.1", "10.0.0.10");
  list.addSubnet("8592:757c:efae:4e45::", 64, "IpV6");
  list.addCIDR("192.168.0.0/16");
  deepEq(list.rules, ["Address: IPv4 1.1.1.1", "Address: IPv6 ::ffff:1.1.1.2", "Subnet: IPv4 192.168.0.0/16", "Subnet: IPv6 8592:757c:efae:4e45::/64", "Range: IPv4 10.0.0.1-10.0.0.10"], "rules");
  eq(list.size, 5, "size");
  deepEq([list.check("1.1.1.1"), list.check("::ffff:1.1.1.1", "IPV6"), list.check("1.1.1.2"), list.check("::ffff:10.0.0.5", "ipv6"), list.check("8592:757c:efae:4e45::f", "ipv6"), list.check("192.168.3.4"), list.check("1.1.1.1", "ipv6"), list.check("not an ip")],
    [true, true, true, true, true, true, false, false], "check");
  throws(() => list.addRange("1.1.1.2", "1.1.1.1"), "ERR_INVALID_ARG_VALUE", "ranges are ordered");
  throws(() => list.addCIDR("10.0.0.0/08"), "ERR_INVALID_ARG_VALUE", "CIDR prefixes");
  throws(() => list.addCIDRs(["10.0.0.0/8", "bad"]), "ERR_INVALID_ARG_VALUE", "addCIDRs validates first");
  eq(list.size, 5, "a failed addCIDRs adds nothing");
  const copy = new BlockList();
  copy.fromJSON(JSON.stringify(list));
  // As in Node.js, `fromJSON` reads `::ffff:1.1.1.2` as `::ffff:1`, and adds the subnets in the
  // order given, so they are listed in reverse.
  deepEq(copy.rules, ["Address: IPv4 1.1.1.1", "Address: IPv6 ::255.255.0.1", "Subnet: IPv6 8592:757c:efae:4e45::/64", "Subnet: IPv4 192.168.0.0/16", "Range: IPv4 10.0.0.1-10.0.0.10"], "toJSON and fromJSON");
  list.removeCIDR("192.168.0.0/16");
  list.removeAddress("1.1.1.2");
  eq(list.check("::ffff:1.1.1.2", "ipv6") || list.check("192.168.3.4"), false, "removing rules");
  eq(Object.isFrozen(BlockList.PRIVATE_RANGES) && BlockList.isBlockList(list), true, "PRIVATE_RANGES and isBlockList");

  // A socket's block list refuses addresses, and a server's closes connections.
  const blocked = new BlockList();
  blocked.addAddress("127.0.0.1");
  const guarded = net.createServer({ blockList: blocked });
  guarded.on("connection", () => { throw new Error("a blocked peer connected"); });
  await new Promise((resolve) => guarded.listen(0, "127.0.0.1", resolve));
  const client = net.connect(guarded.address().port, "127.0.0.1");
  await within(once(client, "close"), "a blocked peer's connection closing");
  const refused = net.connect({ port: guarded.address().port, host: "127.0.0.1", blockList: blocked });
  const [error] = await once(refused, "error");
  deepEq([error.code, error.message], ["ERR_IP_BLOCKED", "IP(127.0.0.1) is blocked by net.BlockList"], "blocked connects");
  throws(() => net.createServer({ blockList: {} }), "ERR_INVALID_ARG_TYPE", "blockList options");
  await within(new Promise((resolve) => guarded.close(resolve)), "closing the guarded server");
}

// A socket connects again from its `close` listener, as Node's `test-net-reconnect.js` does.
{
  const server = net.createServer((socket) => socket.end());
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const client = new Socket();
  const ports = [];
  let connects = 0;
  client.on("connect", () => {
    connects++;
    ports.push(client.localPort);
  });
  client.resume();
  const reconnected = new Promise((resolve) =>
    client.on("close", () => {
      if (connects < 2) client.connect(server.address().port, "127.0.0.1");
      else resolve();
    }),
  );
  client.connect(server.address().port, "127.0.0.1");
  await within(reconnected, "reconnecting a closed socket");
  eq(connects, 2, "a closed socket connects again");
  eq(ports[0] !== ports[1], true, "the second connection has a new local port");
  eq(client.connecting, false, "connecting after the reconnect");
  await within(new Promise((resolve) => server.close(resolve)), "closing the reconnect server");
}

// `localPort` without `localAddress` binds the unspecified address with that port.
{
  const server = net.createServer((socket) => socket.end());
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const probe = net.createServer();
  await new Promise((resolve) => probe.listen(0, "127.0.0.1", resolve));
  const localPort = probe.address().port;
  await new Promise((resolve) => probe.close(resolve));
  const client = net.connect({ port: server.address().port, host: "127.0.0.1", localPort });
  await within(once(client, "connect"), "connecting from a local port");
  eq(client.localPort, localPort, "the local port of a connect with localPort only");
  client.destroy();
  await within(new Promise((resolve) => server.close(resolve)), "closing the localPort server");
}

// An aborted `signal` closes the server before `listening` is emitted, and a truthy `host` must be
// a string.
{
  throws(() => net.createServer().listen({ port: 0, host: 123 }), "ERR_INVALID_ARG_TYPE", "listen hosts");
  const aborted = AbortSignal.abort();
  const events = [];
  const early = net.createServer();
  early.on("listening", () => events.push("listening"));
  early.on("close", () => events.push("close"));
  early.listen({ port: 0, host: "127.0.0.1", signal: aborted });
  eq(early.listening, true, "listening until the tick queue runs");
  await within(once(early, "close"), "closing on an aborted signal");
  deepEq(events, ["close"], "an aborted signal closes the server before listening is emitted");
}

// Constructor options Node.js validates, `listen`'s callback, `_connecting` and `resetAndDestroy`.
{
  throws(() => net.createServer({ keepAliveInitialDelay: "x" }), "ERR_INVALID_ARG_TYPE", "keepAliveInitialDelay type");
  throws(() => net.createServer({ highWaterMark: "x" }), "ERR_INVALID_ARG_TYPE", "highWaterMark type");
  const options = net.createServer({ keepAliveInitialDelay: 3500, highWaterMark: -1 });
  deepEq([options.keepAliveInitialDelay, options.highWaterMark], [3, 65536], "server number options");
  const objectMode = throws(() => new Socket({ objectMode: true }), "ERR_INVALID_ARG_VALUE", "objectMode");
  eq(objectMode.message, "The property 'options.objectMode' is not supported. Received true", "objectMode message");
  throws(() => new Socket({ writableObjectMode: 1 }), "ERR_INVALID_ARG_VALUE", "writableObjectMode");
  eq(new Socket()._writableState.decodeStrings, false, "sockets don't decode strings");
  const connecting = Object.getOwnPropertyDescriptor(Socket.prototype, "_connecting");
  deepEq([typeof connecting.get, connecting.enumerable, connecting.configurable], ["function", false, false], "_connecting");

  const server = net.createServer((socket) => socket.on("error", () => {}).destroy());
  const events = [];
  server.on("listening", () => events.push("listening"));
  throws(() => server.listen(99999, () => events.push("callback")), "ERR_SOCKET_BAD_PORT", "listen port range");
  await within(new Promise((resolve) => server.listen(0, "127.0.0.1", resolve)), "listening after a bad port");
  deepEq(events, ["listening", "callback"], "the callback of a listen that threw");
  const { port } = server.address();

  const unconnected = new Socket();
  const resetEvents = [];
  unconnected.on("error", (error) => resetEvents.push(error.code));
  unconnected.on("close", () => resetEvents.push("close"));
  unconnected.resetAndDestroy();
  await within(once(unconnected, "close"), "resetAndDestroy");
  deepEq(resetEvents, ["ERR_SOCKET_CLOSED", "close"], "resetAndDestroy without a connection");

  // A write waiting for the connect gets its error from a `close` listener added by the write.
  const order = [];
  const client = net.connect(port, "127.0.0.1");
  client.on("close", () => order.push("close"));
  eq(client._connecting, true, "_connecting while connecting");
  client.write("x", (error) => order.push(error.code));
  client.on("error", (error) => order.push(error.message));
  client.destroy(new Error("destroyed"));
  await within(once(client, "close"), "destroying a connecting socket");
  deepEq(order, ["destroyed", "close", "ERR_SOCKET_CLOSED_BEFORE_CONNECTION"], "destroy before the connect");
  const connected = net.connect(port, "127.0.0.1").on("error", () => {});
  connected.write("y");
  await within(once(connected, "connect"), "connecting");
  eq(connected.listenerCount("close"), 0, "the connect removes the write's close listener");
  connected.destroy();
  await within(new Promise((resolve) => server.close(resolve)), "closing the option server");
}

// `connect` on a connected socket fails with `EISCONN` for an IP address, without a second
// connection. A reconnect restores the `write` replaced once the peer ended the connection.
// A `signal` gets one `abort` listener. A `lookup` callback without addresses throws.
{
  let connections = 0;
  const server = net.createServer((socket) => {
    socket.on("error", () => {});
    // The first connection stays open.
    if (connections++ > 0) socket.end();
  });
  await within(new Promise((resolve) => server.listen(0, "127.0.0.1", resolve)), "listening");
  const { port } = server.address();

  const client = net.connect(port, "127.0.0.1");
  await within(once(client, "connect"), "connecting");
  const events = [];
  client.on("error", (error) => events.push(error.code, error.syscall, error.address, error.port));
  client.connect(port, "127.0.0.1");
  eq(client.connecting, true, "connecting while the connect fails");
  await within(once(client, "close"), "closing after EISCONN");
  deepEq(events, ["EISCONN", "connect", "127.0.0.1", port], "connect on a connected socket");
  eq(client.connecting, false, "connecting after EISCONN");
  eq(connections, 1, "no second connection");

  // `connect` on a connecting socket fails with `EALREADY`. For a host name, it fails once the
  // lookup completed.
  const connecting = net.connect(port, "127.0.0.1");
  const already = [];
  connecting.on("error", (error) => already.push(error.code, error.syscall, error.address));
  connecting.connect(port, "127.0.0.1");
  await within(once(connecting, "close"), "closing after EALREADY");
  deepEq(already, ["EALREADY", "connect", "127.0.0.1"], "connect on a connecting socket");
  const open = net.createServer();
  await within(new Promise((resolve) => open.listen(0, "127.0.0.1", resolve)), "listening");
  const named = net.connect(open.address().port, "127.0.0.1");
  await within(once(named, "connect"), "connecting before a connect to a host name");
  named.on("error", (error) => already.push(error.code));
  named.connect(open.address().port, "localhost");
  eq(named.connecting, true, "connecting during the lookup");
  await within(once(named, "close"), "closing after the lookup");
  eq(already.at(-1), "EISCONN", "connect to a host name on a connected socket");
  open.close();

  const ended = net.connect(port, "127.0.0.1");
  ended.resume();
  await within(once(ended, "end"), "the peer ending");
  eq(ended.write === Socket.prototype.write, false, "write after the peer ended");
  await within(closed(ended), "closing the ended socket");
  ended.connect(port, "127.0.0.1");
  eq(ended.write, Socket.prototype.write, "write after a reconnect");
  await within(once(ended, "connect"), "reconnecting");
  ended.destroy();

  const controller = new AbortController();
  const signalled = net.connect({ port, host: "127.0.0.1", signal: controller.signal });
  signalled.on("error", (error) => events.push(error.name));
  eq(getEventListeners(controller.signal, "abort").length, 1, "the abort listeners of a signal");
  controller.abort();
  await within(once(signalled, "close"), "aborting");
  eq(events.at(-1), "AbortError", "an aborted signal destroys the socket");

  const looked = new Socket();
  let thrown;
  looked.on("error", () => {});
  looked.connect({
    port,
    host: "example.invalid",
    lookup: (host, options, callback) => {
      try {
        callback(null, []);
      } catch (error) {
        thrown = error;
      }
    },
  });
  eq(thrown instanceof TypeError, true, "a lookup callback without addresses");
  looked.destroy();
  await within(new Promise((resolve) => server.close(resolve)), "closing the EISCONN server");
}

// `resetAndDestroy` resets the connection, once it is connected for a connecting socket, and
// works on accepted sockets. Each case has a server of its own, which is closed after the case.
// A connection reset before the server accepts it is never accepted.
{
  const serve = async (onConnection) => {
    const server = net.createServer(onConnection);
    await within(new Promise((resolve) => server.listen(0, "127.0.0.1", resolve)), "listening");
    return server;
  };
  const close = (server) => within(new Promise((resolve) => server.close(resolve)), "closing a reset server");

  const first = await serve((socket) => socket.on("error", () => {}));
  const client = net.connect(first.address().port, "127.0.0.1");
  const events = [];
  client.resetAndDestroy();
  client.on("connect", () => events.push("connect"));
  client.on("close", (hadError) => events.push("close", hadError));
  await within(once(client, "close"), "resetting a connecting socket");
  deepEq(events, ["connect", "close", false], "resetAndDestroy while connecting");
  await close(first);

  let accept;
  const accepted = new Promise((resolve) => (accept = resolve));
  const peerCodes = [];
  const second = await serve((socket) => {
    socket.on("error", (error) => peerCodes.push(error.code));
    accept(socket);
  });
  const connected = net.connect(second.address().port, "127.0.0.1");
  await within(once(connected, "connect"), "connecting");
  const peer = await within(accepted, "accepting");
  connected.resetAndDestroy();
  await within(once(peer, "close"), "the peer closing");
  if (!wasm) deepEq(peerCodes, ["ECONNRESET"], "the peer of a reset");
  await close(second);

  const third = await serve((socket) => socket.resetAndDestroy());
  const other = net.connect(third.address().port, "127.0.0.1");
  const codes = [];
  other.on("error", (error) => codes.push(error.code, error.message));
  await within(once(other, "close"), "closing after a reset by the peer");
  if (!wasm) deepEq(codes, ["ECONNRESET", "read ECONNRESET"], "a reset by the peer");
  await close(third);
}

// An exception thrown by a `data` listener is uncaught.
{
  const server = net.createServer((socket) => socket.end("x"));
  await within(new Promise((resolve) => server.listen(0, "127.0.0.1", resolve)), "listening");
  const uncaught = new Promise((resolve) => process.once("uncaughtException", resolve));
  const client = net.connect(server.address().port, "127.0.0.1");
  client.on("data", () => {
    throw new Error("from data");
  });
  eq((await within(uncaught, "the uncaught exception")).message, "from data", "a throwing data listener");
  client.destroy();
  await within(new Promise((resolve) => server.close(resolve)), "closing the throwing server");
}

// A write sends a view's bytes from their offset, and the part the connection doesn't take at
// once later.
{
  const chunks = [];
  const server = net.createServer((socket) => {
    socket.on("data", (data) => chunks.push(data));
    socket.on("end", () => socket.end());
  });
  await within(new Promise((resolve) => server.listen(0, "127.0.0.1", resolve)), "listening");
  const client = net.connect(server.address().port, "127.0.0.1");
  await within(once(client, "connect"), "connecting");
  const big = Buffer.alloc(16 * 1024 * 1024 + 2);
  for (let i = 0; i < big.length; i++) big[i] = i % 251;
  const view = big.subarray(1, big.length - 1);
  let written = false;
  client.write(view, () => (written = true));
  client.end();
  await within(once(client, "close"), "closing the big writer");
  eq(written, true, "the callback of a big write");
  eq(Buffer.concat(chunks).equals(view), true, "the bytes of a big write");
  await within(new Promise((resolve) => server.close(resolve)), "closing the big server");
}

// `_writev` writes buffers and strings in their encodings in order.
{
  const received = [];
  const server = net.createServer((socket) => {
    socket.on("data", (data) => received.push(data));
    socket.on("end", () => socket.end());
  });
  await within(new Promise((resolve) => server.listen(0, "127.0.0.1", resolve)), "listening");
  const client = net.connect(server.address().port, "127.0.0.1");
  await within(once(client, "connect"), "connecting");
  client.cork();
  client.write(Buffer.from("ab"));
  client.write("héllo", "latin1");
  client.write(new Uint8Array([0x63, 0x64]));
  client.write("6566", "hex");
  client.uncork();
  client.end();
  await within(once(client, "close"), "closing the writev client");
  deepEq([...Buffer.concat(received)], [...Buffer.from("ab"), ...Buffer.from("héllo", "latin1"), 0x63, 0x64, 0x65, 0x66], "writev");
  eq(client.bytesWritten, 11, "writev bytesWritten");
  await within(new Promise((resolve) => server.close(resolve)), "closing the writev server");
}

// Listen with a server for `onConnection`, created with `options`, on a free port.
async function listening(onConnection, options = {}) {
  const server = net.createServer(options, onConnection);
  await within(new Promise((resolve) => server.listen(0, "127.0.0.1", resolve)), "listening");
  return server;
}

const closeServer = (server) => within(new Promise((resolve) => server.close(resolve)), "closing a server");

const uncaughtException = () => new Promise((resolve) => process.once("uncaughtException", resolve));

// A server accepts connections after a `connection` listener threw.
{
  let connections = 0;
  const server = await listening((socket) => {
    socket.on("error", () => {});
    socket.end();
    if (++connections === 1) throw new Error("from connection");
  });
  for (let index = 0; index < 2; index++) {
    const uncaught = index === 0 ? uncaughtException() : undefined;
    const client = net.connect(server.address().port, "127.0.0.1").resume();
    await within(once(client, "close"), "closing a client of the throwing server");
    if (uncaught) eq((await within(uncaught, "the uncaught exception")).message, "from connection", "a throwing connection listener");
  }
  eq(connections, 2, "connections after a connection listener threw");
  await closeServer(server);
}

// A socket reads on after a `data` listener threw.
{
  const received = [];
  const server = await listening((socket) => {
    socket.on("data", (data) => {
      received.push(data.toString());
      if (received.length === 1) throw new Error("from data");
      socket.end();
    });
  });
  const uncaught = uncaughtException();
  const client = net.connect(server.address().port, "127.0.0.1").resume();
  client.write("one");
  await within(uncaught, "the uncaught exception");
  client.write("two");
  await within(once(client, "close"), "reading after a data listener threw");
  deepEq(received, ["one", "two"], "chunks after a data listener threw");
  await closeServer(server);
}

// The port of a closed server is free in the callback of `close`.
{
  const first = await listening(() => {});
  const { port } = first.address();
  await closeServer(first);
  const second = net.createServer();
  const outcome = new Promise((resolve) => {
    second.on("error", (error) => resolve(error.code));
    second.listen(port, "127.0.0.1", () => resolve("listening"));
  });
  eq(await within(outcome, "listening again"), "listening", "listening on the port of a closed server");
  await closeServer(second);
}

// A socket destroyed and connected again in the same turn sends no data to the first address, even
// if the first connect completed meanwhile. As in Node.js, the first connection's end can fail the
// second connect.
{
  const receivedByFirst = [];
  const first = await listening((socket) => {
    socket.on("error", () => {});
    socket.on("data", (data) => receivedByFirst.push(data.toString()));
    socket.on("end", () => socket.end());
  });
  let settle;
  const outcome = new Promise((resolve) => (settle = resolve));
  const second = await listening((socket) => {
    socket.on("error", () => {});
    socket.on("data", (data) => settle(data.toString()));
    socket.on("end", () => socket.end());
  });
  const trigger = net.connect(first.address().port, "127.0.0.1");
  const client = net.connect(first.address().port, "127.0.0.1");
  client.on("error", () => settle("failed"));
  trigger.on("connect", () => {
    client.destroy();
    client.connect(second.address().port, "127.0.0.1");
    client.write("for the second");
  });
  // The connects have time to complete before the event loop runs again.
  const start = Date.now();
  while (Date.now() - start < 50);
  const result = await within(outcome, "the reconnected socket's outcome");
  eq(["for the second", "failed"].includes(result), true, `outcome of a reconnect: ${result}`);
  deepEq(receivedByFirst, [], "data for the first address");
  trigger.destroy();
  client.destroy();
  await closeServer(first);
  await closeServer(second);
}

// The idle timeout doesn't fire while the peer slowly reads a large write.
{
  const size = 24 * 1024 * 1024;
  const events = [];
  const server = await listening((socket) => {
    socket.on("error", (error) => events.push(error.code));
    socket.setTimeout(400, () => {
      events.push("timeout");
      socket.destroy();
    });
    socket.write(Buffer.alloc(size), () => {
      events.push("written");
      socket.setTimeout(0);
      socket.end();
    });
  });
  const client = net.connect(server.address().port, "127.0.0.1");
  let received = 0;
  let paused = 0;
  client.on("data", (data) => {
    received += data.length;
    if (received - paused < 1024 * 1024) return;
    paused = received;
    client.pause();
    setTimeout(() => client.resume(), 40);
  });
  await new Promise((resolve) => client.on("close", resolve));
  deepEq([events, received], [["written"], size], "a slow transfer longer than the idle timeout");
  await closeServer(server);
}

// A connect gives up on an address that doesn't respond after the attempt timeout. Some systems
// refuse the connection to `127.0.0.2` instead.
{
  const server = await listening((socket) => socket.end());
  const { port } = server.address();
  const client = net.connect({
    port,
    host: "several.test",
    autoSelectFamilyAttemptTimeout: 50,
    lookup: (host, options, callback) =>
      callback(null, [{ address: "127.0.0.2", family: 4 }, { address: "127.0.0.1", family: 4 }]),
  });
  await within(once(client, "connect"), "connecting to the second address");
  eq(client.remoteAddress, "127.0.0.1", "the address that responds");
  deepEq(client.autoSelectFamilyAttemptedAddresses, [`127.0.0.2:${port}`, `127.0.0.1:${port}`], "autoSelectFamilyAttemptedAddresses");
  client.destroy();
  await closeServer(server);
}

// A connect that fails for several addresses has an `AggregateError` of their errors.
{
  const server = await listening(() => {});
  const { port } = server.address();
  await closeServer(server);
  const client = net.connect({
    port,
    host: "several.test",
    lookup: (host, options, callback) =>
      callback(null, [{ address: "127.0.0.1", family: 4 }, { address: "::1", family: 6 }]),
  });
  const [error] = await within(once(client, "error"), "failing for each address");
  deepEq([error.name, error instanceof AggregateError, error.code], ["AggregateError", true, "ECONNREFUSED"], "the error of several addresses");
  deepEq(error.errors.map((error) => error.address), ["127.0.0.1", "::1"], "the addresses that failed");
  eq(error.errors[1].message.endsWith(` ::1:${port}`), true, "the message for an IPv6 address");
}

// The callback of `onread` gets the bytes received in the buffer, or in those that the `buffer`
// function returns, in place of `data` listeners.
{
  const server = await listening((socket) => socket.end("hello world"));
  const connect = (onread) => {
    const client = net.connect({ port: server.address().port, host: "127.0.0.1", onread });
    client.on("data", () => {
      throw new Error("data emitted with onread");
    });
    return client;
  };

  const buffer = Buffer.alloc(4);
  const chunks = [];
  const fixed = connect({
    buffer,
    callback(count, given) {
      eq(this === fixed && given === buffer && count <= 4, true, "the onread callback's arguments");
      chunks.push(given.toString("latin1", 0, count));
      if (chunks.length === 1) {
        this.pause();
        setTimeout(() => this.resume(), 10);
      }
    },
  });
  await within(once(fixed, "close"), "reading into a buffer");
  deepEq([chunks.join(""), fixed.bytesRead], ["hello world", 11], "onread with a buffer");

  let buffers = 0;
  let stoppedAfter;
  const pieces = [];
  const changing = connect({
    buffer: () => {
      buffers++;
      return new Uint8Array(4);
    },
    callback(count, given) {
      pieces.push(Buffer.from(given.subarray(0, count)).toString());
      if (pieces.length > 1) return true;
      setTimeout(() => {
        stoppedAfter = pieces.length;
        this.resume();
      }, 20);
      return false;
    },
  });
  await within(once(changing, "close"), "reading into changing buffers");
  deepEq([pieces.join(""), stoppedAfter], ["hello world", 1], "onread with a callback that stops the reads");
  eq(buffers, pieces.length + 1, "the calls of the buffer function");

  const events = [];
  const stopping = connect({
    buffer: Buffer.alloc(4),
    callback(count) {
      events.push(count);
      setTimeout(() => {
        events.push("resume");
        this.resume();
      }, 10);
      return false;
    },
  });
  await within(once(stopping, "close"), "reading a piece per resume");
  eq(events.join(" "), "4 resume 4 resume 3 resume", "each resume reads until the callback stops the reads");
  await closeServer(server);
}

// A connect with `lookup` on a connected socket fails with `EISCONN`, and a reconnect resets the
// byte counts.
{
  const server = await listening((socket) => {
    socket.on("error", () => {});
    socket.on("data", () => socket.end("hello"));
  });
  const { port } = server.address();
  const connected = net.connect(port, "127.0.0.1");
  await within(once(connected, "connect"), "connecting");
  const failed = once(connected, "error");
  connected.connect({
    port,
    host: "single.test",
    lookup: (host, options, callback) => callback(null, [{ address: "127.0.0.1", family: 4 }]),
  });
  eq((await within(failed, "failing with EISCONN"))[0].code, "EISCONN", "connect with lookup on a connected socket");
  eq(connected.destroyed, true, "the socket after EISCONN");

  const client = net.connect(port, "127.0.0.1").resume();
  client.write("abc");
  await within(once(client, "close"), "closing the first connection");
  deepEq([client.bytesRead, client.bytesWritten], [5, 3], "byte counts of the first connection");
  client.connect(port, "127.0.0.1");
  await within(once(client, "connect"), "reconnecting");
  deepEq([client.bytesRead, client.bytesWritten], [0, 0], "byte counts after a reconnect");
  client.destroy();
  await closeServer(server);
}

// A server's `highWaterMark` applies to the sockets it accepts.
{
  let marks;
  const server = await listening((socket) => {
    marks = [socket.readableHighWaterMark, socket.writableHighWaterMark];
    socket.end();
  }, { highWaterMark: 1000 });
  await within(once(net.connect(server.address().port, "127.0.0.1").resume(), "close"), "closing");
  deepEq(marks, [1000, 1000], "the high water marks of an accepted socket");
  await closeServer(server);
}

// A block list lists addresses in the order they were first added. An address added again as an
// IPv4-mapped address keeps its place, and one added after its removal is the last.
{
  const list = new net.BlockList();
  list.addAddresses(["3.3.3.3", "1.1.1.1", "2.2.2.2"]);
  list.addAddress("::ffff:3.3.3.3", "ipv6");
  list.removeAddress("1.1.1.1");
  eq(list.check("1.1.1.1"), false, "a removed address");
  list.addAddress("1.1.1.1");
  deepEq(list.rules, ["Address: IPv6 ::ffff:3.3.3.3", "Address: IPv4 2.2.2.2", "Address: IPv4 1.1.1.1"], "the order of address rules");
  eq(list.size, 3, "the size after adding an address again");
}

// Argument errors of `connect`.
{
  const invalid = throws(() => net.connect({ port: 1, localAddress: "x" }), "ERR_INVALID_IP_ADDRESS", "localAddress");
  eq(invalid.message, "Invalid IP address: x", "the message for an invalid localAddress");
  const cyclic = net._normalizeArgs([1]);
  cyclic[0] = cyclic;
  throws(() => new Socket().connect(cyclic), "ERR_MISSING_ARGS", "normalized arguments that contain themselves");
}

// The `net` diagnostics channels.
{
  const published = [];
  const names = [
    "net.client.socket",
    "net.server.socket",
    "tracing:net.server.listen:asyncStart",
    "tracing:net.server.listen:asyncEnd",
    "tracing:net.server.listen:error",
  ];
  const subscriber = (message, name) => published.push([name, message]);
  for (const name of names) diagnosticsChannel.subscribe(name, subscriber);
  let peer;
  const server = await listening((socket) => {
    peer = socket;
    socket.end();
  });
  const client = net.connect(server.address().port, "127.0.0.1").resume();
  await within(once(client, "close"), "closing");
  const inUse = net.createServer();
  const failed = once(inUse, "error");
  inUse.listen(server.address().port, "127.0.0.1");
  const [error] = await within(failed, "listening on a used port");
  for (const name of names) diagnosticsChannel.unsubscribe(name, subscriber);
  deepEq(published.map(([name]) => name), [names[2], names[3], names[0], names[1], names[2], names[4]], "the channels published on");
  const messages = published.map(([, message]) => message);
  eq(messages[0].server === server && messages[1].server === server, true, "the listen messages");
  deepEq(messages[0].options, { port: 0, host: "127.0.0.1" }, "the options of the listen message");
  eq(messages[2].socket === client && messages[3].socket === peer, true, "the socket messages");
  eq(messages[5].server === inUse && messages[5].error === error, true, "the listen error message");
  await closeServer(server);
}

// `Symbol.asyncDispose` closes a server, and fulfills its promise if the server isn't listening.
{
  const server = await listening(() => {});
  let closes = 0;
  server.on("close", () => closes++);
  await within(server[Symbol.asyncDispose](), "disposing a server");
  deepEq([server.listening, closes], [false, 1], "a disposed server");
  await within(server[Symbol.asyncDispose](), "disposing a closed server");
  eq(closes, 1, "close events after disposing twice");
}
