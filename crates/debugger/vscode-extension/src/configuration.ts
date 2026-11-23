// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import { statSync } from "node:fs";
import * as path from "node:path";
import { HOST_TEMPLATES, hostTemplate, type HostLaunch, type HostTemplate, type WasmHost } from "./hosts.ts";

/** The debug type the extension contributes. */
export const DEBUG_TYPE = "starling";

/** The attributes of a `starling` launch or attach configuration. */
export interface StarlingConfiguration {
  type: string;
  request: string;
  name: string;
  program?: string;
  runtimeExecutable?: string;
  runtimeArgs?: string[];
  cwd?: string;
  env?: Record<string, string>;
  wasmHost?: WasmHost;
  component?: string;
  hostCommand?: string;
  hostArgs?: string[];
  hostEnvFlag?: string;
  httpAddress?: string;
  debugPort?: number;
  port?: number;
  address?: string;
  listen?: number;
  stopOnEntry?: boolean;
  sourceMaps?: boolean;
  localRoot?: string;
  remoteRoot?: string;
  trace?: boolean;
  noDebug?: boolean;
  /** Set on the session of a debuggee that connected to a supervisor session. */
  __starlingConnection?: string;
}

/** How a session reaches its debuggees. */
export type SessionKind =
  /** A debuggee that connected to a supervisor session. */
  | "debuggee"
  /** `starlingmonkey --debug=stdio` as the adapter. */
  | "native"
  /** A connection to a debuggee started with `--debug=listen`. */
  | "connect"
  /** A supervisor session that runs a process or waits for debuggees, or both. */
  | "supervisor";

export function sessionKind(config: StarlingConfiguration): SessionKind {
  if (config.__starlingConnection !== undefined) {
    return "debuggee";
  }
  if (config.request === "attach") {
    return config.port !== undefined ? "connect" : "supervisor";
  }
  return isHostLaunch(config) || config.noDebug ? "supervisor" : "native";
}

/** Whether `config` runs a WebAssembly host or another host command. */
export function isHostLaunch(config: StarlingConfiguration): boolean {
  return config.wasmHost !== undefined || config.hostCommand !== undefined;
}

const RUNTIME = process.platform === "win32" ? "starlingmonkey.exe" : "starlingmonkey";

/**
 * Returns the `starlingmonkey` binary for `config`, which is the first of these:
 *
 * - `runtimeExecutable`.
 * - The environment variable `STARLINGMONKEY` of the extension host, if it isn't empty.
 * - `starlingmonkey`.
 *
 * A path is resolved against the working directory, and a bare name is looked up on `PATH`. A bare
 * name that isn't on `PATH` is returned unchanged.
 */
export function runtimePath(config: StarlingConfiguration, folder: string | undefined): string {
  const executable = configuredRuntime(config)?.name ?? RUNTIME;
  if (isBareName(executable)) {
    return findOnPath(executable) ?? executable;
  }
  return path.resolve(workingDirectory(config, folder), executable);
}

/**
 * Returns the runtime set in `runtimeExecutable` or in `STARLINGMONKEY`, with the description of
 * where it is set, or `undefined` if neither is set.
 */
function configuredRuntime(config: StarlingConfiguration): { name: string; source: string } | undefined {
  if (config.runtimeExecutable !== undefined) {
    return { name: config.runtimeExecutable, source: "`runtimeExecutable`" };
  }
  const variable = process.env.STARLINGMONKEY;
  return variable ? { name: variable, source: "the environment variable `STARLINGMONKEY`" } : undefined;
}

/**
 * Returns the component that `config`'s host runs, with the description of where it is set, or
 * `undefined` if there is none. It is the first of these:
 *
 * - `component`.
 * - If `program` is set, the runtime component named by the environment variable
 *   `STARLING_RUNTIME` of the extension host, if it isn't empty.
 */
function configuredComponent(config: StarlingConfiguration): { name: string; source: string } | undefined {
  if (config.component !== undefined) {
    return { name: config.component, source: "`component`" };
  }
  const variable = process.env.STARLING_RUNTIME;
  return config.program !== undefined && variable
    ? { name: variable, source: "the environment variable `STARLING_RUNTIME`" }
    : undefined;
}

/**
 * Returns the path of the component that `config`'s host runs, resolved against the working
 * directory, or `undefined` if there is none.
 */
export function componentPath(config: StarlingConfiguration, folder: string | undefined): string | undefined {
  const component = configuredComponent(config);
  return component === undefined ? undefined : path.resolve(workingDirectory(config, folder), component.name);
}

/**
 * Returns the file that runs for the command `name` according to `PATH`, or `undefined` if there is
 * none. On Windows, the extensions in `PATHEXT` are tried too.
 */
export function findOnPath(name: string, env: NodeJS.ProcessEnv = process.env): string | undefined {
  const extensions = process.platform === "win32" ? ["", ...(env.PATHEXT ?? ".EXE;.CMD;.BAT").split(";")] : [""];
  for (const directory of (env.PATH ?? "").split(path.delimiter)) {
    for (const extension of extensions) {
      const candidate = path.resolve(directory, name + extension);
      if (directory !== "" && isFile(candidate)) {
        return candidate;
      }
    }
  }
  return undefined;
}

/** Returns why `config` can't start a session, or `undefined` if it can. */
export function problem(config: StarlingConfiguration, folder: string | undefined): string | undefined {
  if (config.__starlingConnection !== undefined) {
    return undefined;
  }
  if (config.request === "attach") {
    if ((config.port === undefined) === (config.listen === undefined)) {
      return "An attach configuration needs either `port` or `listen`.";
    }
    return undefined;
  }
  if (config.request !== "launch") {
    return `Unknown request '${config.request}'.`;
  }
  const cwd = workingDirectory(config, folder);
  if (!isDirectory(cwd)) {
    return `The working directory '${cwd}' doesn't exist.`;
  }
  if (!isHostLaunch(config)) {
    if (config.component !== undefined || config.httpAddress !== undefined) {
      return "`component` and `httpAddress` need `wasmHost`, or `hostCommand` with `hostArgs`.";
    }
    if (config.program === undefined) {
      return "A launch configuration needs `program`, or `wasmHost` with `component`.";
    }
    return runtimeProblem(config, folder);
  }
  const template = hostTemplate(config.wasmHost);
  if (config.wasmHost !== undefined && template === undefined) {
    return `Unknown \`wasmHost\` '${config.wasmHost}'. Use ${Object.keys(HOST_TEMPLATES).join(", ")}, or \`hostCommand\` with \`hostArgs\`.`;
  }
  if (template === undefined && config.hostArgs === undefined) {
    return "`hostCommand` needs `hostArgs`.";
  }
  const component = configuredComponent(config);
  if (template !== undefined && config.hostArgs === undefined) {
    if (component === undefined) {
      return config.program === undefined
        ? `\`wasmHost\` '${config.wasmHost}' needs \`component\`, or \`program\` to run a script in \`starling.wasm\`.`
        : "There is no runtime component to run `program` in. Build `starling.wasm` with `just build-runtime` in a StarlingMonkey checkout, and set `component` or the environment variable `STARLING_RUNTIME` to it.";
    }
    if (config.httpAddress !== undefined && template.httpAddress === undefined) {
      return "`httpAddress` needs `wasmHost` 'wasmtime-serve'.";
    }
  }
  const file = componentPath(config, folder);
  if (component !== undefined && !isFile(file!)) {
    return `The component '${file}' set in ${component.source} doesn't exist.`;
  }
  return unmountedProgramProblem(config, folder);
}

/**
 * Returns why the guest can't read `program`, if `program` is a file on the client outside the
 * working directory and the built-in arguments of `wasmHost` mount the working directory. Returns
 * `undefined` otherwise.
 */
function unmountedProgramProblem(config: StarlingConfiguration, folder: string | undefined): string | undefined {
  const program = config.program;
  if (templateWithArgs(config)?.workingDirectoryGuestPath === undefined || program === undefined) {
    return undefined;
  }
  if (!path.isAbsolute(program) || insideWorkingDirectory(config, folder, program) !== undefined || !isFile(program)) {
    return undefined;
  }
  return `The program '${program}' is outside the working directory '${workingDirectory(config, folder)}', which is the only directory that the guest can read. Set \`cwd\` to a directory that contains the program.`;
}

function runtimeProblem(config: StarlingConfiguration, folder: string | undefined): string | undefined {
  const runtime = runtimePath(config, folder);
  if (path.isAbsolute(runtime) && isFile(runtime)) {
    return undefined;
  }
  const configured = configuredRuntime(config);
  if (configured !== undefined) {
    return isBareName(configured.name)
      ? `The runtime '${configured.name}' set in ${configured.source} isn't on \`PATH\`.`
      : `The runtime '${runtime}' set in ${configured.source} doesn't exist.`;
  }
  return "There is no `starlingmonkey` on `PATH`. Build it with `just build` in a StarlingMonkey checkout, and set `runtimeExecutable` or the environment variable `STARLINGMONKEY` to the binary, or add its directory to `PATH`.";
}

/** Returns the working directory of `config`'s runtime or host: `cwd` resolved against `folder`. */
export function workingDirectory(config: StarlingConfiguration, folder: string | undefined): string {
  return path.resolve(folder ?? process.cwd(), config.cwd ?? "");
}

/** Returns `file` relative to the working directory, or `undefined` if `file` is outside of it. */
function insideWorkingDirectory(config: StarlingConfiguration, folder: string | undefined, file: string): string | undefined {
  const relative = path.relative(workingDirectory(config, folder), file);
  return relative.startsWith("..") || path.isAbsolute(relative) ? undefined : relative;
}

/** Returns the built-in template whose arguments `config` uses, or `undefined` if there is none. */
function templateWithArgs(config: StarlingConfiguration): HostTemplate | undefined {
  return config.hostArgs === undefined ? hostTemplate(config.wasmHost) : undefined;
}

/**
 * Returns `program` as the guest sees it. If the built-in arguments of `wasmHost` mount the
 * working directory, an absolute `program` inside the working directory is translated to its path
 * in the guest. Any other `program` is returned unchanged.
 */
export function guestProgram(config: StarlingConfiguration, folder: string | undefined): string | undefined {
  const mount = templateWithArgs(config)?.workingDirectoryGuestPath;
  const program = config.program;
  if (program === undefined || mount === undefined || !path.isAbsolute(program)) {
    return program;
  }
  const relative = insideWorkingDirectory(config, folder, program);
  return relative === undefined ? program : path.posix.join(mount, ...relative.split(path.sep));
}

/**
 * Returns the `localRoot` and `remoteRoot` of the sessions of `config`'s debuggees. These are the
 * configured ones if either is set. Otherwise, if `program` is set and the built-in arguments of
 * `wasmHost` mount the working directory, they are the working directory and its guest path.
 * Components get no default, since the componentizer names their scripts relative to its base
 * directory, which can differ from the working directory.
 */
export function debuggeeRoots(
  config: StarlingConfiguration,
  folder: string | undefined,
): { localRoot?: string; remoteRoot?: string } {
  const mount = templateWithArgs(config)?.workingDirectoryGuestPath;
  const configured = config.localRoot !== undefined || config.remoteRoot !== undefined;
  if (configured || mount === undefined || config.program === undefined) {
    return { localRoot: config.localRoot, remoteRoot: config.remoteRoot };
  }
  return { localRoot: workingDirectory(config, folder), remoteRoot: mount };
}

/**
 * Returns the address on which `config`'s host accepts HTTP requests, if its arguments contain
 * `${httpAddress}`: `httpAddress`, or the default of `wasmHost`.
 */
export function httpAddress(config: StarlingConfiguration): string | undefined {
  const template = hostTemplate(config.wasmHost);
  const args = config.hostArgs ?? template?.args ?? [];
  return args.some((arg) => arg.includes("${httpAddress}")) ? (config.httpAddress ?? template?.httpAddress) : undefined;
}

/**
 * Returns the host that `config` launches. `port` is the debug port, or `undefined` without
 * debugging.
 */
export function hostLaunch(
  config: StarlingConfiguration,
  folder: string | undefined,
  port: number | undefined,
): HostLaunch {
  const template = hostTemplate(config.wasmHost);
  const cwd = workingDirectory(config, folder);
  return {
    command: config.hostCommand ?? template!.command,
    args: config.hostArgs ?? template!.args,
    envFlag: config.hostEnvFlag ?? template?.envFlag,
    httpAddress: config.httpAddress ?? template?.httpAddress,
    cwd,
    component: componentPath(config, folder),
    program: guestProgram(config, folder),
    runtimeArgs: config.runtimeArgs ?? [],
    transport: port === undefined ? undefined : `connect:127.0.0.1:${port}`,
    port,
  };
}

/** Whether `name` names a command without a directory, which is looked up on `PATH`. */
function isBareName(name: string): boolean {
  return !name.includes("/") && !(process.platform === "win32" && name.includes("\\"));
}

function isFile(file: string): boolean {
  try {
    return statSync(file).isFile();
  } catch {
    return false;
  }
}

function isDirectory(directory: string): boolean {
  try {
    return statSync(directory).isDirectory();
  } catch {
    return false;
  }
}
