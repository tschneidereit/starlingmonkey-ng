// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import assert from "node:assert/strict";
import { mkdtempSync, realpathSync, writeFileSync } from "node:fs";
import { connect, createServer, type AddressInfo, type Socket } from "node:net";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import type { DebugProtocol } from "@vscode/debugprotocol";
import { ProcessAdapter, SocketAdapter } from "../src/adapters.ts";
import { encode } from "../src/dap.ts";
import { Client, STARLINGMONKEY } from "./client.ts";

/**
 * Listens on a free loopback port, wraps the first accepted connection in a `SocketAdapter`, and
 * returns the adapter and the peer's socket.
 */
async function connected(): Promise<{ adapter: SocketAdapter; peer: Socket }> {
  const server = createServer();
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const accepted = new Promise<SocketAdapter>((resolve) =>
    server.once("connection", (socket) => {
      server.close();
      resolve(new SocketAdapter(socket));
    }),
  );
  const peer = connect((server.address() as AddressInfo).port, "127.0.0.1");
  await new Promise((resolve) => peer.once("connect", resolve));
  return { adapter: await accepted, peer };
}

/** Returns the next DAP message that `peer` receives. */
function received(peer: Socket): Promise<DebugProtocol.ProtocolMessage> {
  return new Promise((resolve) =>
    peer.once("data", (data: Buffer) => {
      const text = data.toString("utf8");
      resolve(JSON.parse(text.slice(text.indexOf("\r\n\r\n") + 4)));
    }),
  );
}

test("requests from a debuggee are dropped, and its events and responses are passed on", async () => {
  const { adapter, peer } = await connected();
  const client = new Client(adapter);
  const initialize = client.send("initialize", {});
  const request = (await received(peer)) as DebugProtocol.Request;
  assert.equal(request.command, "initialize");
  peer.write(encode({ seq: 1, type: "request", command: "runInTerminal", arguments: { args: ["sh"] } } as DebugProtocol.Request));
  peer.write(encode({ seq: 2, type: "event", event: "initialized" } as DebugProtocol.Event));
  peer.write(encode({ seq: 3, type: "response", request_seq: request.seq, command: "initialize", success: true } as DebugProtocol.Response));
  assert.equal((await initialize).success, true);
  await client.event("initialized");
  assert.equal(client.takeOutput("console"), "Ignored a 'runInTerminal' request message from the debuggee.\n");
  peer.destroy();
  await client.event("terminated");
});

test("an HTTP request to the listener ends the debuggee's session and isn't passed on", async () => {
  const { adapter, peer } = await connected();
  const messages: DebugProtocol.ProtocolMessage[] = [];
  adapter.onDidSendMessage((message) => messages.push(message));
  const body = JSON.stringify({ seq: 1, type: "request", command: "runInTerminal", arguments: { args: ["sh"] } });
  peer.write(`POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: text/plain\r\nContent-Length: ${body.length}\r\n\r\n${body}`);
  const closed = new Promise((resolve) => peer.once("close", resolve));
  peer.resume();
  await closed;
  adapter.handleMessage({ seq: 1, type: "request", command: "initialize", arguments: {} } as DebugProtocol.Request);
  assert.deepEqual(
    messages.map((message) => (message as DebugProtocol.Event).event ?? (message as DebugProtocol.Response).command),
    ["output", "terminated", "initialize"],
  );
  assert.match((messages[0] as DebugProtocol.OutputEvent).body.output, /isn't a single Content-Length line/);
  assert.equal((messages[2] as DebugProtocol.Response).success, false);
});

for (const how of ["end", "reset"] as const) {
  test(`a debuggee whose connection is closed (${how}) before its session starts ends the session`, async () => {
    const { adapter, peer } = await connected();
    const closed = new Promise((resolve) => adapter.onDidSendMessage(resolve));
    if (how === "end") {
      peer.end();
    } else {
      peer.resetAndDestroy();
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
    const client = new Client(adapter);
    const response = await client.send("initialize", {});
    assert.equal(response.success, false);
    assert.equal(response.message, "The connection to the debuggee is closed.");
    await client.event("terminated");
    assert.equal((await client.send("disconnect", {})).success, true);
    await closed;
  });
}

test("requests the debuggee didn't answer are answered when its connection closes", async () => {
  const { adapter, peer } = await connected();
  const client = new Client(adapter);
  const arrived = new Promise((resolve) => peer.once("data", resolve));
  const threads = client.send("threads");
  const disconnect = client.send("disconnect");
  await arrived;
  peer.destroy();
  assert.equal((await threads).success, false);
  assert.equal((await disconnect).success, true);
  await client.event("terminated");
});

test("the stderr and exit status of a runtime that exits before the session starts appear in the session", { skip: !STARLINGMONKEY }, async () => {
  const client = new Client(new ProcessAdapter(STARLINGMONKEY!, ["--no-such-flag", "--debug=stdio", "/nonexistent.js"], tmpdir(), {}));
  const response = await client.send("initialize", { adapterID: "starling" });
  assert.equal(response.success, false);
  assert.match(response.message ?? "", /exited with code 2/);
  assert.deepEqual(await client.event("exited"), { exitCode: 2 });
  await client.event("terminated");
  assert.match(client.takeOutput("stderr"), /--no-such-flag/);
});

test("each line of a runtime's output over stdio appears once", { skip: !STARLINGMONKEY }, async () => {
  const dir = realpathSync(mkdtempSync(path.join(tmpdir(), "starling-debug-stdio-")));
  const file = path.join(dir, "main.js");
  writeFileSync(file, "console.error('to stderr');\nconsole.log('to stdout');\n");
  const client = new Client(new ProcessAdapter(STARLINGMONKEY!, ["--debug=stdio", file], dir, {}));
  await client.request("initialize", { adapterID: "starling" });
  await client.request("launch", {});
  await client.event("initialized");
  await client.request("configurationDone");
  await client.event("terminated");
  const output = client.takeOutput();
  assert.equal(output.split("to stderr").length, 2, output);
  assert.equal(output.split("to stdout").length, 2, output);
});

test("a runtime that can't start fails the session", async () => {
  const client = new Client(new ProcessAdapter("starling-debug-no-such-command", [], tmpdir(), {}));
  const response = await client.send("initialize", {});
  assert.equal(response.success, false);
  assert.match(response.message ?? "", /Starting 'starling-debug-no-such-command' failed/);
  await client.event("terminated");
});
