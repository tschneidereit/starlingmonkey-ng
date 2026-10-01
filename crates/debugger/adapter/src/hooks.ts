// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

/**
 * Returns `body` wrapped for use as a `Debugger` hook. While the wrapper runs, client messages that
 * arrive aren't passed to `handleMessage`, and a `pause`, `terminate` or `disconnect` request ends
 * debuggee code that the hook runs, such as a breakpoint condition, which then completes with
 * `null`. The messages are passed on once the outermost hook returns.
 */
export function hook<Args extends unknown[], Result>(
  body: (...args: Args) => Result,
): (...args: Args) => Result {
  return (...args) => {
    enterHook();
    try {
      return body(...args);
    } finally {
      leaveHook();
    }
  };
}
