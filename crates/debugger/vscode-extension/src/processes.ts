// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import { spawn, type ChildProcess, type SpawnOptions } from "node:child_process";

/** How long a process group may take to exit after `SIGTERM` before it is killed. */
export const KILL_DELAY_MS = 3000;

const GROUPS = process.platform !== "win32";

/** The processes started by `start` that haven't exited, with their pending stops. */
const running = new Map<ChildProcess, Promise<void> | undefined>();

let exitHookInstalled = false;

/**
 * Starts `command`. On POSIX systems, the process leads a new process group, so `stop` reaches the
 * processes it starts as well. Until it exits, the process is stopped by `stopAll`, and is sent
 * `SIGTERM` if the current process exits first.
 */
export function start(command: string, args: string[], options: SpawnOptions): ChildProcess {
  const child = spawn(command, args, { ...options, detached: GROUPS });
  running.set(child, undefined);
  child.once("exit", () => running.delete(child));
  child.once("error", () => running.delete(child));
  installExitHook();
  return child;
}

/**
 * Sends `SIGTERM` to `child`'s process group, and `SIGKILL` if the group still exists after
 * `KILL_DELAY_MS`. Returns a promise that is resolved when `child` has exited, which is at once if
 * it isn't running. Repeated calls return the same promise.
 */
export function stop(child: ChildProcess): Promise<void> {
  if (!running.has(child)) {
    return Promise.resolve();
  }
  const pending = running.get(child);
  if (pending !== undefined) {
    return pending;
  }
  const exited = new Promise<void>((resolve) => child.once("exit", () => resolve()));
  signal(child, "SIGTERM");
  // The timer isn't `unref`'d, so it fires even if nothing else keeps the current process alive.
  const timer = setTimeout(() => signal(child, "SIGKILL"), KILL_DELAY_MS);
  // The group can outlive `child`, so the timer is cleared only once the whole group is gone.
  const groupGone = (): void => {
    if (!groupExists(child)) {
      clearTimeout(timer);
    }
  };
  child.once("exit", groupGone);
  running.set(child, exited);
  return exited;
}

/** Stops every process started by `start` that is still running, and waits until they exited. */
export async function stopAll(): Promise<void> {
  await Promise.all([...running.keys()].map(stop));
}

function installExitHook(): void {
  if (exitHookInstalled) {
    return;
  }
  exitHookInstalled = true;
  process.on("exit", () => {
    for (const child of running.keys()) {
      signal(child, "SIGTERM");
    }
  });
}

function signal(child: ChildProcess, name: NodeJS.Signals): void {
  try {
    if (GROUPS && child.pid !== undefined) {
      process.kill(-child.pid, name);
    } else {
      child.kill(name);
    }
  } catch {
    // The group has already exited.
  }
}

function groupExists(child: ChildProcess): boolean {
  if (!GROUPS || child.pid === undefined) {
    return false;
  }
  try {
    process.kill(-child.pid, 0);
    return true;
  } catch {
    return false;
  }
}
