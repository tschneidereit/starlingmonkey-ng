// `node:dgram` sockets on the loopback interface: sends and receives, the operations that wait for
// an implicit bind, argument errors, and `ref`/`unref`.

import dgram, { Socket } from "node:dgram";
import diagnosticsChannel from "node:diagnostics_channel";
import { EventEmitter } from "node:events";
import { eq, deepEq, once, throws, within } from "./harness.mjs";


const server = dgram.createSocket("udp4");
eq(server instanceof Socket && server instanceof EventEmitter, true, "sockets are EventEmitters");
eq(server.type, "udp4", "type");
throws(() => server.setBroadcast(true), "EBADF", "options before bind");
await within(new Promise((resolve) => server.bind(0, "127.0.0.1", resolve)), "binding");
const { address, family, port } = server.address();
deepEq([address, family, port > 0], ["127.0.0.1", "IPv4", true], "bound address");
throws(() => server.bind(0), "ERR_SOCKET_ALREADY_BOUND", "binding twice");

// A send binds the client, waits for the bind, and the server gets the datagram and its `rinfo`.
{
  const client = dgram.createSocket("udp4");
  const sent = new Promise((resolve) => client.send(Buffer.from("xxhelloyy"), 2, 5, port, "127.0.0.1", (...args) => resolve(args)));
  const [message, rinfo] = await within(once(server, "message"), "receiving");
  eq(message.toString(), "hello", "the sliced datagram");
  deepEq(Object.keys(rinfo), ["address", "family", "port", "size"], "rinfo");
  deepEq([rinfo.address, rinfo.family, rinfo.port, rinfo.size], ["127.0.0.1", "IPv4", client.address().port, 5], "rinfo values");
  deepEq(await sent, [null, 5], "the send callback");
  server.send(["a", Buffer.from("b"), new Uint8Array([99])], rinfo.port, rinfo.address);
  const [reply] = await within(once(client, "message"), "the reply");
  eq(reply.toString(), "abc", "a list of buffers");
  client.close();
  await once(client, "close");
  throws(() => client.send("x", port), "ERR_SOCKET_DGRAM_NOT_RUNNING", "send after close");
  throws(() => client.close(), "ERR_SOCKET_DGRAM_NOT_RUNNING", "closing twice");
}

// Argument errors.
{
  const socket = dgram.createSocket("udp4");
  throws(() => socket.send("x"), "ERR_SOCKET_BAD_PORT", "a send without a port");
  throws(() => socket.setRecvBufferSize(-1), "ERR_SOCKET_BAD_BUFFER_SIZE", "a negative buffer size");
  throws(() => socket.getRecvBufferSize(), "ERR_SOCKET_BUFFER_SIZE", "a buffer size before bind");
  socket.close();
}

// Closing during the implicit bind waits for it, and `close` is emitted once.
{
  const socket = dgram.createSocket("udp4");
  socket.send("x", port, "127.0.0.1");
  let closes = 0;
  socket.close(() => closes++);
  await within(once(socket, "close"), "closing after an implicit bind");
  eq(closes, 1, "close callback");
}

// A socket receives after a `message` listener threw.
{
  const socket = dgram.createSocket("udp4");
  const received = [];
  let done;
  const second = new Promise((resolve) => (done = resolve));
  socket.on("message", (message) => {
    received.push(message.toString());
    if (received.length === 1) throw new Error("from message");
    done();
  });
  await within(new Promise((resolve) => socket.bind(0, "127.0.0.1", resolve)), "binding");
  const uncaught = new Promise((resolve) => process.once("uncaughtException", resolve));
  const client = dgram.createSocket("udp4");
  client.send("one", socket.address().port, "127.0.0.1");
  eq((await within(uncaught, "the uncaught exception")).message, "from message", "a throwing message listener");
  client.send("two", socket.address().port, "127.0.0.1");
  await within(second, "receiving after a message listener threw");
  deepEq(received, ["one", "two"], "datagrams after a message listener threw");
  client.close();
  socket.close();
}

// A new socket is published on the `udp.socket` diagnostics channel.
{
  const published = [];
  const subscriber = (message) => published.push(message.socket);
  diagnosticsChannel.subscribe("udp.socket", subscriber);
  const socket = dgram.createSocket("udp4");
  diagnosticsChannel.unsubscribe("udp.socket", subscriber);
  eq(published.length === 1 && published[0] === socket, true, "the udp.socket message");
  socket.close();
}

// An unreferenced socket still receives while a timer keeps the event loop alive, and lets the
// event loop finish otherwise, which this script finishing shows.
{
  server.unref();
  const keepAlive = setTimeout(() => {}, 2000);
  const client = dgram.createSocket("udp4");
  client.send("unreferenced", port, "127.0.0.1", () => client.close());
  const [message] = await within(once(server, "message"), "an unreferenced receive");
  eq(message.toString(), "unreferenced", "the unreferenced receive");
  clearTimeout(keepAlive);
}
