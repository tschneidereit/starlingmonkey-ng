// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import assert from "node:assert/strict";
import { test } from "node:test";
import type { DebugProtocol } from "@vscode/debugprotocol";
import { MAX_MESSAGE_LENGTH, MessageReader, encode } from "../src/dap.ts";

test("messages split across and within chunks are read whole", () => {
  const read: DebugProtocol.ProtocolMessage[] = [];
  const reader = new MessageReader((message) => read.push(message));
  const first = encode({ seq: 1, type: "event", event: "a", body: { text: "é" } } as DebugProtocol.Event);
  const second = encode({ seq: 2, type: "event", event: "b" } as DebugProtocol.Event);
  const bytes = Buffer.concat([first, second]);
  for (let i = 0; i < bytes.length; i += 7) {
    reader.push(bytes.subarray(i, i + 7));
  }
  assert.deepEqual(
    read.map((message) => (message as DebugProtocol.Event).event),
    ["a", "b"],
  );
  assert.equal((read[0] as DebugProtocol.Event).body.text, "é");
});

test("headers other than a single Content-Length line are rejected", () => {
  const reader = () => new MessageReader(() => {});
  const body = '{"seq":1,"type":"request","command":"runInTerminal"}';
  for (const header of [
    "GET / HTTP/1.1",
    `POST / HTTP/1.1\r\nHost: 127.0.0.1:9230\r\nContent-Type: text/plain\r\nContent-Length: ${body.length}`,
    `Content-Length: ${body.length}\r\nContent-Type: application/json`,
    `Content-Type: application/json\r\nContent-Length: ${body.length}`,
    "Content-Length: -1",
  ]) {
    assert.throws(() => reader().push(Buffer.from(`${header}\r\n\r\n${body}`)), /isn't a single Content-Length line/, header);
  }
  const read: DebugProtocol.ProtocolMessage[] = [];
  new MessageReader((message) => read.push(message)).push(Buffer.from(`content-length:${body.length}\r\n\r\n${body}`));
  assert.equal(read.length, 1);
});

test("oversized headers and bodies, and bodies that aren't objects, are rejected", () => {
  const reader = () => new MessageReader(() => {});
  assert.throws(
    () => reader().push(Buffer.from(`Content-Length: ${MAX_MESSAGE_LENGTH + 1}\r\n\r\n`)),
    /longer than/,
  );
  assert.throws(() => reader().push(Buffer.alloc(2000, 0x41)), /longer than 1024 bytes/);
  assert.throws(() => reader().push(Buffer.from(`${"x".repeat(1100)}\r\n\r\n`)), /longer than 1024 bytes/);
  assert.throws(() => reader().push(Buffer.from("Content-Length: 2\r\n\r\n[]")), /isn't a JSON object/);
  assert.throws(() => reader().push(Buffer.from("Content-Length: 1\r\n\r\n{")), SyntaxError);
});
