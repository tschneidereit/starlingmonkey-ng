// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import type { ChildProcess } from "node:child_process";
import { createServer, type AddressInfo, type Server, type Socket } from "node:net";
import type { DebugProtocol } from "@vscode/debugprotocol";
import { Emitter } from "./dap.ts";
import { shellQuote, type Command } from "./hosts.ts";
import { start, stop } from "./processes.ts";

/** What a supervisor session runs and where it waits for debuggees. */
export interface SupervisorOptions {
  /** The address and port on which debuggees connect. Without it, nothing is debugged. */
  listen?: { address: string; port: number };
  /**
   * Returns the process to run, given the port on which the supervisor listens, or `undefined`
   * to only wait for debuggees. Throws an `Error` that explains why the process can't run.
   */
  prepare(port: number | undefined): (Command & { cwd: string }) | undefined;
  /** Called with each debuggee that connects. */
  onDebuggee(socket: Socket): void;
  /** Lines shown in the debug console after `prepare` returns. */
  notices?: string[];
  /**
   * A notice shown in the debug console if no debuggee has connected `afterMs` milliseconds after
   * the launch or attach succeeded. `text` is given the port on which the supervisor listens.
   */
  waitingNotice?: { afterMs: number; text(port: number): string };
}

/**
 * A debug adapter with the shape of `vscode.DebugAdapter` for a session that runs a process,
 * such as a WebAssembly host, and waits for its debuggees to connect.
 *
 * `launch` and `attach` start the listener and the process, and then send `initialized`. The
 * process's stdout and stderr appear as `output` events. When the process exits, the session
 * sends `exited` and `terminated`. Without a process, the session ends with a `disconnect` or
 * `terminate` request. `disconnect`, `terminate` and `dispose` stop the process with `stop` from
 * `processes.ts`, and `disconnect` and `terminate` are answered once it has exited. When the
 * session ends, the listener and every debuggee's connection are closed. The session has no
 * threads, and its breakpoints are unverified: each debuggee is debugged in a session of its own.
 */
export class Supervisor {
  private readonly messages = new Emitter<DebugProtocol.ProtocolMessage>();
  readonly onDidSendMessage = this.messages.event;
  private readonly options: SupervisorOptions;
  private server: Server | undefined;
  private readonly debuggees = new Set<Socket>();
  private connected = false;
  private process: ChildProcess | undefined;
  private waitingTimer: NodeJS.Timeout | undefined;
  private stopping = false;
  private ended = false;
  private seq = 1;

  constructor(options: SupervisorOptions) {
    this.options = options;
  }

  handleMessage(message: DebugProtocol.ProtocolMessage): void {
    if (message.type !== "request") {
      return;
    }
    const request = message as DebugProtocol.Request;
    switch (request.command) {
      case "initialize":
        this.respond(request, {
          supportsConfigurationDoneRequest: true,
          supportsTerminateRequest: true,
        });
        return;
      case "launch":
      case "attach":
        this.start().then(
          (port) => {
            this.respond(request);
            this.event("initialized");
            this.scheduleWaitingNotice(port);
          },
          (error: Error) => {
            this.respondError(request, error.message);
            this.end();
          },
        );
        return;
      case "setBreakpoints": {
        const args = (request as DebugProtocol.SetBreakpointsRequest).arguments;
        this.respond(request, {
          breakpoints: (args.breakpoints ?? []).map(() => ({
            verified: false,
            message: "Set in each debuggee's session",
          })),
        });
        return;
      }
      case "threads":
        this.respond(request, { threads: [] });
        return;
      case "terminate":
      case "disconnect":
        void this.stop().then(() => this.respond(request));
        return;
      case "configurationDone":
      case "setExceptionBreakpoints":
      case "setFunctionBreakpoints":
      case "setDataBreakpoints":
      case "setInstructionBreakpoints":
        this.respond(request);
        return;
      default:
        this.respondError(request, `'${request.command}' needs a debuggee's session`);
    }
  }

  dispose(): void {
    void this.stop();
  }

  /** Starts the listener and the process. Returns the port on which debuggees connect. */
  private async start(): Promise<number | undefined> {
    let port: number | undefined;
    if (this.options.listen !== undefined) {
      port = await this.listen(this.options.listen.address, this.options.listen.port);
      this.output("console", `Waiting for debuggees on ${this.options.listen.address}:${port}\n`);
    }
    const command = this.options.prepare(port);
    for (const notice of this.options.notices ?? []) {
      this.output("console", `${notice}\n`);
    }
    if (command !== undefined) {
      await this.run(command);
    }
    return port;
  }

  private listen(address: string, port: number): Promise<number> {
    return new Promise((resolve, reject) => {
      const server = createServer((socket) => {
        if (this.ended) {
          socket.destroy();
          return;
        }
        this.connected = true;
        this.debuggees.add(socket);
        socket.once("close", () => this.debuggees.delete(socket));
        this.options.onDebuggee(socket);
      });
      server.once("error", reject);
      server.listen(port, address, () => {
        server.off("error", reject);
        resolve((server.address() as AddressInfo).port);
      });
      this.server = server;
    });
  }

  private run(command: Command & { cwd: string }): Promise<void> {
    const shown = [command.command, ...command.args].map(shellQuote).join(" ");
    this.output("console", `${shown}\n`);
    const child = start(command.command, command.args, {
      cwd: command.cwd,
      env: { ...process.env, ...command.env },
      stdio: ["ignore", "pipe", "pipe"],
    });
    this.process = child;
    child.stdout!.setEncoding("utf8").on("data", (text: string) => this.output("stdout", text));
    child.stderr!.setEncoding("utf8").on("data", (text: string) => this.output("stderr", text));
    child.on("exit", (code, signal) => {
      this.process = undefined;
      if (this.stopping) {
        this.output("console", `Stopped ${command.command}\n`);
      } else {
        const status = signal === null ? `code ${code}` : `signal ${signal}`;
        this.output("console", `${command.command} exited with ${status}\n`);
        this.event("exited", { exitCode: code ?? 1 });
      }
      this.end();
    });
    return new Promise((resolve, reject) => {
      child.once("spawn", () => {
        if (this.stopping) {
          void stop(child);
        }
        resolve();
      });
      child.once("error", (error) => {
        this.process = undefined;
        reject(new Error(`Starting '${command.command}' failed: ${error.message}`));
      });
    });
  }

  /** Stops the process, or ends the session if there is none. Returns once the session ended. */
  private async stop(): Promise<void> {
    this.stopping = true;
    if (this.process !== undefined) {
      await stop(this.process);
    } else {
      this.end();
    }
  }

  private scheduleWaitingNotice(port: number | undefined): void {
    const notice = this.options.waitingNotice;
    if (notice === undefined || port === undefined || this.ended) {
      return;
    }
    this.waitingTimer = setTimeout(() => {
      if (!this.connected && !this.ended) {
        this.output("console", `${notice.text(port)}\n`);
      }
    }, notice.afterMs);
    this.waitingTimer.unref();
  }

  private end(): void {
    if (this.ended) {
      return;
    }
    this.ended = true;
    clearTimeout(this.waitingTimer);
    this.server?.close();
    this.server = undefined;
    for (const socket of this.debuggees) {
      socket.destroy();
    }
    this.event("terminated");
  }

  private output(category: string, output: string): void {
    this.event("output", { category, output });
  }

  private event(event: string, body?: unknown): void {
    this.messages.fire({ seq: this.seq++, type: "event", event, body } as DebugProtocol.Event);
  }

  private respond(request: DebugProtocol.Request, body?: unknown): void {
    this.messages.fire({
      seq: this.seq++,
      type: "response",
      request_seq: request.seq,
      command: request.command,
      success: true,
      body,
    } as DebugProtocol.Response);
  }

  private respondError(request: DebugProtocol.Request, message: string): void {
    this.messages.fire({
      seq: this.seq++,
      type: "response",
      request_seq: request.seq,
      command: request.command,
      success: false,
      message,
    } as DebugProtocol.Response);
  }
}
