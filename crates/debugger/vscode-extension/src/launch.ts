// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import { SocketAdapter } from "./adapters.ts";
import {
  DEBUG_TYPE,
  debuggeeRoots,
  hostLaunch,
  httpAddress,
  runtimePath,
  workingDirectory,
  type StarlingConfiguration,
} from "./configuration.ts";
import { hostCommand } from "./hosts.ts";
import type { SupervisorOptions } from "./supervisor.ts";

/** The configuration that runs the active file in `starling.wasm` under `wasmtime run`. */
export const WASM_CLI: StarlingConfiguration = {
  type: DEBUG_TYPE,
  request: "launch",
  name: "StarlingMonkey: Wasm CLI",
  wasmHost: "wasmtime",
  program: "${file}",
};

/** The configuration that serves the active file in `starling.wasm` under `wasmtime serve`. */
export const WASM_SERVER: StarlingConfiguration = {
  type: DEBUG_TYPE,
  request: "launch",
  name: "StarlingMonkey: Wasm server",
  wasmHost: "wasmtime-serve",
  program: "${file}",
};

/** The configuration that runs the active file in the native runtime. */
export const NATIVE: StarlingConfiguration = {
  type: DEBUG_TYPE,
  request: "launch",
  name: "StarlingMonkey: native runtime",
  program: "${file}",
};

/** The configurations that run the active file, each with the description of what it runs. */
export const CURRENT_FILE_CONFIGURATIONS: Array<{ configuration: StarlingConfiguration; detail: string }> = [
  { configuration: WASM_CLI, detail: "Run the current file in starling.wasm under wasmtime run." },
  { configuration: WASM_SERVER, detail: "Serve the current file in starling.wasm under wasmtime serve." },
  { configuration: NATIVE, detail: "Run the current file in the native runtime." },
];

/** The configurations that VS Code offers without a `launch.json`. */
export const DYNAMIC_CONFIGURATIONS: StarlingConfiguration[] = [
  ...CURRENT_FILE_CONFIGURATIONS.map(({ configuration }) => configuration),
  { type: DEBUG_TYPE, request: "attach", name: "StarlingMonkey: wait for debuggees on 9230", listen: 9230 },
];

/**
 * Returns a copy of `configuration` to start without a `launch.json`. Outside a workspace folder,
 * the working directory is the directory of the active file.
 */
export function currentFileConfiguration(configuration: StarlingConfiguration, inFolder: boolean): StarlingConfiguration {
  return inFolder ? { ...configuration } : { ...configuration, cwd: "${fileDirname}" };
}

/** How long a supervisor session waits for a debuggee before it shows a notice. */
export const WAITING_NOTICE_MS = 5000;

/** The adapters of debuggees whose sessions haven't started yet, by connection id. */
export class PendingDebuggees {
  private readonly adapters = new Map<string, SocketAdapter>();
  private next = 1;

  /** Adds `adapter`, and returns its connection id. */
  add(adapter: SocketAdapter): string {
    const id = String(this.next++);
    this.adapters.set(id, adapter);
    return id;
  }

  /** Removes the adapter with connection id `id`, and returns it. */
  take(id: string): SocketAdapter | undefined {
    const adapter = this.adapters.get(id);
    this.adapters.delete(id);
    return adapter;
  }

  /** Removes the adapter with connection id `id`, and closes its connection. */
  discard(id: string): void {
    this.take(id)?.dispose();
  }

  /** Closes the connections of all adapters, and removes them. */
  dispose(): void {
    for (const adapter of this.adapters.values()) {
      adapter.dispose();
    }
    this.adapters.clear();
  }
}

/**
 * Returns the configuration of a debuggee's session under the supervisor session of `config`.
 * `connection` is the debuggee's connection id in `PendingDebuggees`.
 */
export function debuggeeConfiguration(
  config: StarlingConfiguration,
  folder: string | undefined,
  name: string,
  connection: string,
): StarlingConfiguration {
  return {
    type: DEBUG_TYPE,
    request: "attach",
    name,
    stopOnEntry: config.stopOnEntry,
    sourceMaps: config.sourceMaps,
    ...debuggeeRoots(config, folder),
    trace: config.trace,
    __starlingConnection: connection,
  };
}

/**
 * Returns the options of the supervisor session of `config`. `onDebuggee` is called with an
 * adapter for each debuggee that connects, and the debuggee's number, starting at 1.
 */
export function supervisorOptions(
  config: StarlingConfiguration,
  folder: string | undefined,
  onDebuggee: (adapter: SocketAdapter, index: number) => void,
): SupervisorOptions {
  const cwd = workingDirectory(config, folder);
  let debuggees = 0;
  const notices: string[] = [];
  const address = httpAddress(config);
  const url = address === undefined ? undefined : `http://${address}/`;
  return {
    listen:
      config.request === "attach"
        ? { address: config.address ?? "127.0.0.1", port: config.listen! }
        : config.noDebug
          ? undefined
          : { address: "127.0.0.1", port: config.debugPort ?? 0 },
    notices,
    waitingNotice: {
      afterMs: WAITING_NOTICE_MS,
      text: (port) => waitingNotice(config, url, port),
    },
    prepare: (port) => {
      if (config.request === "attach") {
        return undefined;
      }
      if (url !== undefined && port !== undefined) {
        notices.push(`Instances start, and connect to the debugger, when the host receives requests. Send one to ${url}`);
      }
      if (config.wasmHost === undefined && config.hostCommand === undefined) {
        return {
          command: runtimePath(config, folder),
          args: [...(config.runtimeArgs ?? []), config.program!],
          env: config.env ?? {},
          cwd,
        };
      }
      const command = hostCommand(hostLaunch(config, folder, port));
      return { ...command, env: { ...config.env, ...command.env }, cwd };
    },
    onDebuggee: (socket) => onDebuggee(new SocketAdapter(socket), ++debuggees),
  };
}

/** Returns the notice shown when no debuggee of `config` has connected to `port` for a while. */
function waitingNotice(config: StarlingConfiguration, url: string | undefined, port: number): string {
  if (config.request === "attach") {
    const address = config.address === undefined || /^(0\.0\.0\.0|::)$/.test(config.address) ? "127.0.0.1" : config.address;
    const transport = `connect:${address.includes(":") ? `[${address}]` : address}:${port}`;
    return `No debuggee has connected yet. Start a script with \`--debug=${transport}\`, or a component built with \`starling-componentize --debug\` with \`STARLING_DEBUG=${transport}\` in its environment.`;
  }
  const lines = ["No debuggee has connected yet."];
  if (url !== undefined) {
    lines.push(`Instances start with the first request to ${url}`);
  }
  if (config.program === undefined) {
    lines.push("A component connects only if it was built with `starling-componentize --debug`, or snapshotted with `--debug`.");
  }
  if (config.hostArgs !== undefined) {
    lines.push(
      `The host has to pass \`STARLING_DEBUG\` or \`STARLINGMONKEY_CONFIG\` to the guest, and let it connect to 127.0.0.1:${port}, as wasmtime's \`-Sinherit-network=y\` does.`,
    );
  }
  return lines.join(" ");
}
