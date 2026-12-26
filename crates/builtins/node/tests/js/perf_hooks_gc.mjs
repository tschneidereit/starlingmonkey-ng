// The `gc` entries of `node:perf_hooks`, with `--expose-gc`, beyond what Node.js's
// `test-performance-gc.js` checks.

import { constants, PerformanceObserver } from "node:perf_hooks";
import { eq } from "./harness.mjs";

const kinds = [
  constants.NODE_PERFORMANCE_GC_MAJOR,
  constants.NODE_PERFORMANCE_GC_MINOR,
  constants.NODE_PERFORMANCE_GC_INCREMENTAL,
];
const entries = await new Promise((resolve) => {
  const observer = new PerformanceObserver((list) => {
    observer.disconnect();
    resolve(list.getEntries());
  });
  observer.observe({ entryTypes: ["gc"] });
  globalThis.gc();
  // The entries are delivered by an unreferenced timer, which needs the loop to keep running.
  setTimeout(() => {}, 100);
});
const major = entries.find((entry) => entry.detail.kind === constants.NODE_PERFORMANCE_GC_MAJOR);
eq(major !== undefined, true, "gc() is a major collection");
eq(entries.every((entry) => kinds.includes(entry.kind)), true, "the kinds");
