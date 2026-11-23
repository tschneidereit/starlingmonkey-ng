// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import { existsSync } from "node:fs";
import * as path from "node:path";
import type { DebugProtocol } from "@vscode/debugprotocol";

const REPOSITORY = path.resolve(import.meta.dirname, "../../../..");

/** The native runtime: `STARLINGMONKEY`, or the workspace's debug build if it exists. */
export const STARLINGMONKEY = existing(
  process.env.STARLINGMONKEY ?? path.join(REPOSITORY, "target/debug/starlingmonkey"),
);

/** The p3 runtime component: `STARLING_RUNTIME`, or the workspace's release build if it exists. */
export const STARLING_WASM = existing(
  process.env.STARLING_RUNTIME ?? path.join(REPOSITORY, "target/wasm32-wasip3/release/starling.wasm"),
);

function existing(file: string): string | undefined {
  return existsSync(file) ? file : undefined;
}

/** The shape of `vscode.DebugAdapter` that the extension's inline adapters have. */
export interface InlineAdapter {
  onDidSendMessage(listener: (message: DebugProtocol.ProtocolMessage) => void): { dispose(): void };
  handleMessage(message: DebugProtocol.ProtocolMessage): void;
  dispose(): void;
}

/** How long a test waits for a message. */
const TIMEOUT_MS = 20000;

/** A DAP client of an inline adapter. Messages that no one waits for yet are queued. */
export class Client {
  private readonly adapter: InlineAdapter;
  private readonly queued: DebugProtocol.ProtocolMessage[] = [];
  private readonly waiters: Array<{
    matches: (message: DebugProtocol.ProtocolMessage) => boolean;
    resolve: (message: DebugProtocol.ProtocolMessage) => void;
  }> = [];
  private seq = 1;

  constructor(adapter: InlineAdapter) {
    this.adapter = adapter;
    adapter.onDidSendMessage((message) => {
      const index = this.waiters.findIndex((waiter) => waiter.matches(message));
      if (index >= 0) {
        this.waiters.splice(index, 1)[0].resolve(message);
      } else {
        this.queued.push(message);
      }
    });
  }

  /** Sends a request and returns its response. */
  async send(command: string, args: unknown = {}): Promise<DebugProtocol.Response> {
    const seq = this.seq++;
    const response = this.next(
      (message) => message.type === "response" && (message as DebugProtocol.Response).request_seq === seq,
      `the response to ${command}`,
    );
    this.adapter.handleMessage({ seq, type: "request", command, arguments: args } as DebugProtocol.Request);
    return (await response) as DebugProtocol.Response;
  }

  /** Sends a request, asserts that it succeeded, and returns the response body. */
  async request(command: string, args: unknown = {}): Promise<Record<string, unknown>> {
    const response = await this.send(command, args);
    if (!response.success) {
      throw new Error(`${command} failed: ${response.message}`);
    }
    return (response.body ?? {}) as Record<string, unknown>;
  }

  /** Returns the body of the oldest `name` event, waiting for one if none is queued. */
  async event(name: string): Promise<Record<string, unknown>> {
    const event = await this.next(
      (message) => message.type === "event" && (message as DebugProtocol.Event).event === name,
      `a ${name} event`,
    );
    return ((event as DebugProtocol.Event).body ?? {}) as Record<string, unknown>;
  }

  /** The `output` events received so far, joined. Taking them removes them from the queue. */
  takeOutput(category?: string): string {
    let text = "";
    for (let i = 0; i < this.queued.length; ) {
      const message = this.queued[i] as DebugProtocol.OutputEvent;
      if (message.type === "event" && message.event === "output" && (category === undefined || message.body.category === category)) {
        text += message.body.output;
        this.queued.splice(i, 1);
      } else {
        i++;
      }
    }
    return text;
  }

  private next(
    matches: (message: DebugProtocol.ProtocolMessage) => boolean,
    what: string,
  ): Promise<DebugProtocol.ProtocolMessage> {
    const index = this.queued.findIndex(matches);
    if (index >= 0) {
      return Promise.resolve(this.queued.splice(index, 1)[0]);
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error(`No ${what} within ${TIMEOUT_MS} ms`)), TIMEOUT_MS);
      this.waiters.push({
        matches,
        resolve: (message) => {
          clearTimeout(timer);
          resolve(message);
        },
      });
    });
  }
}
