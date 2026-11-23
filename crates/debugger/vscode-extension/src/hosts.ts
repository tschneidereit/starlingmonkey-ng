// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

/** The WebAssembly hosts with built-in command templates. */
export type WasmHost = "wasmtime" | "wasmtime-serve";

/** How to start a host: the executable, its arguments, and its option for guest variables. */
export interface HostTemplate {
  command: string;
  args: string[];
  envFlag?: string;
  /** The address on which the host accepts HTTP requests, if it serves HTTP. */
  httpAddress?: string;
  /** The guest path at which `args` mount the working directory, if they mount it. */
  workingDirectoryGuestPath?: string;
}

/** The command templates of the built-in hosts. */
export const HOST_TEMPLATES: Record<WasmHost, HostTemplate> = {
  wasmtime: {
    command: "wasmtime",
    args: [
      "run",
      "-Shttp=y,inherit-network=y,allow-ip-name-lookup=y",
      "--dir",
      "${workingDirectory}::/",
      "${debugEnvArgs}",
      "${component}",
      "${programArgs}",
    ],
    envFlag: "--env",
    workingDirectoryGuestPath: "/",
  },
  "wasmtime-serve": {
    command: "wasmtime",
    args: [
      "serve",
      "-Scli=y,inherit-network=y,allow-ip-name-lookup=y",
      "--addr",
      "${httpAddress}",
      "--max-instance-reuse-count",
      "100000",
      "--dir",
      "${workingDirectory}::/",
      "${debugEnvArgs}",
      "${component}",
    ],
    envFlag: "--env",
    httpAddress: "127.0.0.1:8080",
    workingDirectoryGuestPath: "/",
  },
};

/** Returns the built-in template named `name`, or `undefined` if there is none. */
export function hostTemplate(name: string | undefined): HostTemplate | undefined {
  return name !== undefined && Object.hasOwn(HOST_TEMPLATES, name)
    ? HOST_TEMPLATES[name as WasmHost]
    : undefined;
}

/** What a host runs, and how its debuggee reaches the debugger. */
export interface HostLaunch extends HostTemplate {
  /** The working directory, which replaces `${workingDirectory}`. */
  cwd: string;
  component?: string;
  /** The script that `starling.wasm` runs, as a path inside the guest. */
  program?: string;
  /** StarlingMonkey options passed before `program`. */
  runtimeArgs: string[];
  /** The `--debug` transport of the debuggee, or `undefined` to run without debugging. */
  transport?: string;
  /** The port on which the debugger listens for debuggees. */
  port?: number;
}

/** A command line, and the variables to add to the environment of its process. */
export interface Command {
  command: string;
  args: string[];
  env: Record<string, string>;
}

/**
 * Returns the command that starts `launch`'s host. The guest receives the debug transport in
 * these variables:
 *
 * - `STARLING_DEBUG`, which components built with `starling-componentize --debug` and snapshots
 *   taken with `--debug` read.
 * - `STARLINGMONKEY_CONFIG`, if `program` is set, which `starling.wasm` reads when it serves
 *   HTTP. It holds the `--debug` option, `runtimeArgs` and `program`.
 *
 * Without a transport, only `STARLINGMONKEY_CONFIG` is set, without the `--debug` option.
 *
 * In `args`, an argument that is exactly `${debugEnvArgs}` is replaced by `envFlag` and
 * `NAME=VALUE` for each variable, and one that is exactly `${programArgs}` by the `--debug`
 * option, `runtimeArgs` and `program`. If `args` has no `${debugEnvArgs}` argument or there is no
 * `envFlag`, the variables are added to the host's environment instead. `${component}`,
 * `${program}`, `${workingDirectory}`, `${httpAddress}`, `${debugTransport}` and `${debugPort}` are
 * replaced anywhere in an argument. Throws an `Error` if an argument names one of
 * these that has no value.
 */
export function hostCommand(launch: HostLaunch): Command {
  const variables: Record<string, string> = {};
  if (launch.transport !== undefined) {
    variables.STARLING_DEBUG = launch.transport;
  }
  const programArgs =
    launch.program === undefined
      ? []
      : [
          ...(launch.transport === undefined ? [] : [`--debug=${launch.transport}`]),
          ...launch.runtimeArgs,
          launch.program,
        ];
  if (launch.program !== undefined) {
    variables.STARLINGMONKEY_CONFIG = programArgs.map(shellQuote).join(" ");
  }
  const passesVariables =
    launch.envFlag !== undefined && launch.args.includes("${debugEnvArgs}");
  const values: Record<string, string | undefined> = {
    component: launch.component,
    program: launch.program,
    workingDirectory: launch.cwd,
    httpAddress: launch.httpAddress,
    debugTransport: launch.transport,
    debugPort: launch.port?.toString(),
  };
  const args = launch.args.flatMap((arg) => {
    if (arg === "${debugEnvArgs}") {
      return passesVariables
        ? Object.entries(variables).flatMap(([name, value]) => [launch.envFlag!, `${name}=${value}`])
        : [];
    }
    if (arg === "${programArgs}") {
      return programArgs;
    }
    return [
      arg.replace(/\$\{(\w+)\}/g, (token, name: string) => {
        if (!Object.hasOwn(values, name)) {
          return token;
        }
        const value = values[name];
        if (value === undefined) {
          throw new Error(`The host argument '${arg}' uses \${${name}}, which isn't set`);
        }
        return value;
      }),
    ];
  });
  return { command: launch.command, args, env: passesVariables ? {} : variables };
}

/** Returns `arg` quoted for POSIX shell word splitting, as `STARLINGMONKEY_CONFIG` is split. */
export function shellQuote(arg: string): string {
  return /^[\w@%+=:,./-]+$/.test(arg) ? arg : `'${arg.replaceAll("'", "'\\''")}'`;
}
