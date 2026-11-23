// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import type { ChildProcess } from "node:child_process";
import type { Socket } from "node:net";
import type { Readable, Writable } from "node:stream";
import type { DebugProtocol } from "@vscode/debugprotocol";
import { Emitter, MessageReader, encode } from "./dap.ts";
import { start, stop } from "./processes.ts";

/**
 * A debug adapter with the shape of `vscode.DebugAdapter` that passes DAP messages to and from a
 * debuggee over a pair of streams.
 *
 * - Only events and responses from the debuggee are passed on. Other messages, such as reverse
 *   requests, are dropped with a notice in the debug console.
 * - Messages from the debuggee are held until the first call of `handleMessage`, so a listener
 *   registered after the debuggee connected receives all of them.
 * - Once `end` is called, every request that the debuggee hasn't answered is answered: `disconnect`
 *   and `terminate` with success, and every other request with an error. Requests that arrive
 *   afterwards are answered the same way. A `terminated` event is sent unless the debuggee sent
 *   one.
 * - A message from the debuggee that isn't valid DAP ends the session.
 */
export class StreamAdapter {
  private readonly messages = new Emitter<DebugProtocol.ProtocolMessage>();
  readonly onDidSendMessage = this.messages.event;
  private readonly output: Writable;
  private readonly destroy: () => void;
  private held: DebugProtocol.ProtocolMessage[] | undefined = [];
  /** The commands of the requests that the debuggee hasn't answered, by sequence number. */
  private readonly unanswered = new Map<number, string>();
  /** Why the session ended, once it has. */
  private ended: string | undefined;
  private terminated = false;

  /** `destroy` closes both streams. */
  constructor(input: Readable, output: Writable, destroy: () => void) {
    this.output = output;
    this.destroy = destroy;
    const reader = new MessageReader((message) => this.receive(message));
    input.on("data", (chunk: Buffer) => {
      if (this.ended !== undefined) {
        return;
      }
      try {
        reader.push(chunk);
      } catch (error) {
        const reason = `The debuggee sent an invalid message: ${(error as Error).message}`;
        this.console(`${reason}\n`);
        this.destroy();
        this.end(reason);
      }
    });
    output.on("error", () => {
      // A write error is followed by the close of the connection or of the process, which ends
      // the session.
    });
  }

  handleMessage(message: DebugProtocol.ProtocolMessage): void {
    this.release();
    if (message.type !== "request") {
      return;
    }
    const request = message as DebugProtocol.Request;
    if (this.ended !== undefined) {
      this.answer(request.seq, request.command, this.ended);
      return;
    }
    this.unanswered.set(request.seq, request.command);
    this.output.write(encode(message));
  }

  dispose(): void {
    this.destroy();
  }

  /** Sends `text` to the debug console. */
  console(text: string): void {
    this.send({ seq: 0, type: "event", event: "output", body: { category: "console", output: text } } as DebugProtocol.OutputEvent);
  }

  /** Sends `message` to the client, or holds it until the first `handleMessage`. */
  send(message: DebugProtocol.ProtocolMessage): void {
    if (this.held !== undefined) {
      this.held.push(message);
    } else {
      this.messages.fire(message);
    }
  }

  /**
   * Ends the session, once the debuggee can no longer send messages. `reason` is the error message
   * of the requests that are answered on the debuggee's behalf.
   */
  end(reason: string): void {
    if (this.ended !== undefined) {
      return;
    }
    this.ended = reason;
    for (const [seq, command] of this.unanswered) {
      this.answer(seq, command, reason);
    }
    this.unanswered.clear();
    if (!this.terminated) {
      this.terminated = true;
      this.send({ seq: 0, type: "event", event: "terminated" } as DebugProtocol.Event);
    }
  }

  /** Whether a `terminated` event was sent, by the debuggee or by `end`. */
  protected get terminatedSent(): boolean {
    return this.terminated;
  }

  private receive(message: DebugProtocol.ProtocolMessage): void {
    if (message.type === "response") {
      this.unanswered.delete((message as DebugProtocol.Response).request_seq);
    } else if (message.type === "event") {
      if ((message as DebugProtocol.Event).event === "terminated") {
        this.terminated = true;
      }
    } else {
      const command = message.type === "request" ? ` '${(message as DebugProtocol.Request).command}'` : "";
      this.console(`Ignored a${command} ${String(message.type)} message from the debuggee.\n`);
      return;
    }
    this.send(message);
  }

  private answer(seq: number, command: string, reason: string): void {
    const ends = command === "disconnect" || command === "terminate";
    this.send({
      seq: 0,
      type: "response",
      request_seq: seq,
      command,
      success: ends,
      message: ends ? undefined : reason,
    } as DebugProtocol.Response);
  }

  private release(): void {
    const held = this.held;
    if (held !== undefined) {
      this.held = undefined;
      for (const message of held) {
        this.messages.fire(message);
      }
    }
  }
}

/** A `StreamAdapter` for a debuggee connected over `socket`. The session ends when it closes. */
export class SocketAdapter extends StreamAdapter {
  constructor(socket: Socket) {
    super(socket, socket, () => socket.destroy());
    socket.on("error", (error) => this.console(`The connection to the debuggee failed: ${error.message}\n`));
    socket.on("close", () => this.end("The connection to the debuggee is closed."));
    if (socket.destroyed) {
      this.end("The connection to the debuggee is closed.");
    }
  }
}

/**
 * A `StreamAdapter` for a process that is a debug adapter on its stdin and stdout, such as
 * `starlingmonkey --debug=stdio`. The process's stderr appears as `output` events. If the process
 * exits without sending `terminated`, its exit status appears in the debug console and an
 * `exited` event is sent. `dispose` stops the process with `stop` from `processes.ts`.
 */
export class ProcessAdapter extends StreamAdapter {
  constructor(command: string, args: string[], cwd: string, env: Record<string, string>) {
    const child: ChildProcess = start(command, args, {
      cwd,
      env: { ...process.env, ...env },
      stdio: ["pipe", "pipe", "pipe"],
    });
    super(child.stdout!, child.stdin!, () => void stop(child));
    child.stderr!.setEncoding("utf8").on("data", (text: string) =>
      this.send({ seq: 0, type: "event", event: "output", body: { category: "stderr", output: text } } as DebugProtocol.OutputEvent),
    );
    child.once("error", (error) => {
      const reason = `Starting '${command}' failed: ${error.message}`;
      this.console(`${reason}\n`);
      this.end(reason);
    });
    child.once("close", (code, signal) => {
      const reason = `'${command}' exited with ${signal === null ? `code ${code}` : `signal ${signal}`}.`;
      if (!this.terminatedSent) {
        this.console(`${reason}\n`);
        this.send({ seq: 0, type: "event", event: "exited", body: { exitCode: code ?? 1 } } as DebugProtocol.ExitedEvent);
      }
      this.end(reason);
    });
  }
}
