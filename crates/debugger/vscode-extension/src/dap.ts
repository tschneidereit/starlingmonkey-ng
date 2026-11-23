// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import type { DebugProtocol } from "@vscode/debugprotocol";

/** The largest message body a reader accepts. */
export const MAX_MESSAGE_LENGTH = 16 * 1024 * 1024;

const HEADER_END = Buffer.from("\r\n\r\n");

/** A listener registry with the shape of `vscode.Event`. */
export class Emitter<T> {
  private readonly listeners = new Set<(value: T) => void>();

  readonly event = (listener: (value: T) => void): { dispose(): void } => {
    this.listeners.add(listener);
    return { dispose: () => this.listeners.delete(listener) };
  };

  fire(value: T): void {
    for (const listener of [...this.listeners]) {
      listener(value);
    }
  }
}

/**
 * Splits a byte stream into DAP messages framed by `Content-Length` headers. A header consists of
 * exactly one `Content-Length: <bytes>` line. `push` throws an `Error` for any other header, for a
 * header longer than 1024 bytes, for a body longer than `MAX_MESSAGE_LENGTH`, and for a body that
 * isn't a JSON object. The reader can't be used after it threw.
 */
export class MessageReader {
  private buffer: Buffer = Buffer.alloc(0);
  private readonly onMessage: (message: DebugProtocol.ProtocolMessage) => void;

  constructor(onMessage: (message: DebugProtocol.ProtocolMessage) => void) {
    this.onMessage = onMessage;
  }

  push(chunk: Buffer): void {
    this.buffer = this.buffer.length === 0 ? chunk : Buffer.concat([this.buffer, chunk]);
    for (;;) {
      const headerEnd = this.buffer.indexOf(HEADER_END);
      if ((headerEnd < 0 ? this.buffer.length : headerEnd) > 1024) {
        throw new Error("A DAP message header is longer than 1024 bytes");
      }
      if (headerEnd < 0) {
        return;
      }
      const length = contentLength(this.buffer.subarray(0, headerEnd).toString("latin1"));
      const bodyStart = headerEnd + HEADER_END.length;
      if (this.buffer.length < bodyStart + length) {
        return;
      }
      const body = this.buffer.subarray(bodyStart, bodyStart + length).toString("utf8");
      this.buffer = this.buffer.subarray(bodyStart + length);
      const message: unknown = JSON.parse(body);
      if (typeof message !== "object" || message === null || Array.isArray(message)) {
        throw new Error("A DAP message isn't a JSON object");
      }
      this.onMessage(message as DebugProtocol.ProtocolMessage);
    }
  }
}

function contentLength(header: string): number {
  const match = /^content-length: *(\d+) *$/i.exec(header);
  if (match === null) {
    throw new Error("A DAP message header isn't a single Content-Length line");
  }
  const length = Number(match[1]);
  if (length > MAX_MESSAGE_LENGTH) {
    throw new Error(`A DAP message of ${length} bytes is longer than ${MAX_MESSAGE_LENGTH}`);
  }
  return length;
}

/** Returns `message` framed with a `Content-Length` header. */
export function encode(message: DebugProtocol.ProtocolMessage): Buffer {
  const body = Buffer.from(JSON.stringify(message), "utf8");
  return Buffer.concat([Buffer.from(`Content-Length: ${body.length}\r\n\r\n`, "latin1"), body]);
}
