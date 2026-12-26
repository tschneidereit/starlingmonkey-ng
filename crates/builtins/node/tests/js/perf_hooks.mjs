// `node:perf_hooks`: the performance timeline shared with the global `performance`, observers,
// histograms, `eventLoopUtilization` and `monitorEventLoopDelay`. The expected histogram
// statistics are Node.js v24's. Node.js's passing `test-perf-hooks-timerify-*.js` tests cover
// `timerify`.

import perfHooks, {
  createHistogram,
  monitorEventLoopDelay,
  performance,
  PerformanceEntry,
  PerformanceMark,
  PerformanceObserver,
} from "node:perf_hooks";
import { inspect } from "node:util";
import { deepEq, eq, throws } from "./harness.mjs";

eq(performance, globalThis.performance, "one performance object");
eq(PerformanceObserver, globalThis.PerformanceObserver, "the observer class is the global");
eq(perfHooks.eventLoopUtilization, performance.eventLoopUtilization, "shared eventLoopUtilization");
eq(perfHooks.constants.NODE_PERFORMANCE_GC_MAJOR, 4, "constants");
deepEq(
  PerformanceObserver.supportedEntryTypes,
  ["dns", "function", "gc", "http", "http2", "mark", "measure", "net", "quic", "resource"],
  "Node.js's entry types",
);

// Before the event loop's first step, the utilization is all zeros, and loopStart is -1.
deepEq(performance.eventLoopUtilization(), { idle: 0, active: 0, utilization: 0 }, "elu before the loop");
eq(performance.nodeTiming.loopStart, -1, "loopStart before the loop");
const timing = performance.nodeTiming;
for (const name of ["name", "entryType", "startTime"]) {
  const descriptor = Object.getOwnPropertyDescriptor(timing, name);
  deepEq([descriptor.writable, descriptor.enumerable, descriptor.configurable], [false, true, true], `nodeTiming.${name} is read-only`);
}
eq(timing.nodeStart <= timing.environment && timing.environment <= timing.bootstrapComplete, true, "milestone order");
deepEq(Object.keys(performance.toJSON()), ["nodeTiming", "timeOrigin", "eventLoopUtilization"], "toJSON");

// Marks and measures, delivered to observers in one batch after the current task.
const delivered = [];
const observer = new PerformanceObserver((list, self) => {
  delivered.push(...list.getEntries().map((entry) => `${entry.entryType}:${entry.name}`));
  eq(self, observer, "the observer is the callback's second argument");
  self.disconnect();
});
observer.observe({ entryTypes: ["mark", "measure"] });
const mark = performance.mark("a", { startTime: 1, detail: { x: 1 } });
eq(mark instanceof PerformanceMark && mark instanceof PerformanceEntry, true, "marks are entries");
deepEq(mark.toJSON(), { name: "a", entryType: "mark", startTime: 1, duration: 0, detail: { x: 1 } }, "mark");
performance.mark("b", { startTime: 1e7 });
const measure = performance.measure("a to b", "a", "b");
deepEq([measure.startTime, measure.duration], [1, 1e7 - 1], "measure between marks");
eq(performance.measure("detail only", { detail: 1 }).startTime, 0, "measure options without start or end");
eq(performance.measure("from start", "nodeStart").startTime, timing.nodeStart, "milestone names");
throws(() => performance.measure("x", "missing"), DOMException, "an unknown mark");
eq(delivered.length, 0, "delivery waits for a task");
deepEq(performance.getEntriesByType("mark").map((entry) => entry.name), ["a", "b"], "the timeline");
performance.clearMarks("a");
deepEq(performance.getEntriesByType("mark").map((entry) => entry.name), ["b"], "clearMarks");
await new Promise((resolve) => setImmediate(resolve));
// `nodeStart` can fall before mark `a`'s start time of 1 when the runtime starts within 1 ms.
const sorted = timing.nodeStart < 1
  ? ["measure:detail only", "measure:from start", "mark:a", "measure:a to b", "mark:b"]
  : ["measure:detail only", "mark:a", "measure:a to b", "measure:from start", "mark:b"];
deepEq(delivered, sorted, "entries sorted by start time");
eq(inspect(measure).startsWith("PerformanceMeasure {"), true, "entries inspect as Node.js's");
performance.clearMarks();
performance.clearMeasures();

// A mark name stands for the most recent mark with it, until `clearMarks` removes the marks.
performance.mark("repeated", { startTime: 20 });
performance.mark("repeated", { startTime: 10 });
eq(performance.measure("m", "repeated").startTime, 10, "the most recent mark");
performance.clearMarks("other");
eq(performance.measure("m", "repeated").startTime, 10, "clearMarks with another name");
performance.clearMarks("repeated");
throws(() => performance.measure("m", "repeated"), DOMException, "a mark cleared by name");
performance.mark("repeated", { startTime: 30 });
performance.clearMarks();
throws(() => performance.measure("m", "repeated"), DOMException, "a mark cleared with all marks");
performance.clearMeasures();
throws(() => performance.clearMarks("nodeStart"), "ERR_INVALID_ARG_VALUE", "clearMarks with a milestone name");
throws(() => new PerformanceObserver(() => {}).observe({ entryTypes: ["mark"], type: "mark" }),
  "ERR_INVALID_ARG_VALUE", "observe with both entryTypes and type");
for (const [options, end, message] of [
  [{ start: 1, end: 2, duration: 3 }, undefined,
    "Must not have options.start, options.end, and options.duration specified"],
  [{ start: 1 }, "a", "endMark must not be specified"],
]) {
  const error = throws(() => performance.measure("m", options, end),
    "ERR_PERFORMANCE_MEASURE_INVALID_OPTIONS", "invalid measure options");
  eq(error.message, message, "the message for invalid measure options");
}

// Histograms.
const empty = createHistogram();
eq(empty.min, 9223372036854776000, "an empty histogram's min");
eq(empty.minBigInt, 9223372036854775807n, "minBigInt");
eq(Number.isNaN(empty.mean) && Number.isNaN(empty.stddev), true, "an empty histogram's mean");
deepEq([...empty.percentiles], [[100, 0]], "an empty histogram's percentiles");
throws(() => new empty.constructor(), "ERR_ILLEGAL_CONSTRUCTOR", "histograms can't be constructed");
throws(() => empty.record(0), "ERR_OUT_OF_RANGE", "record validates");
throws(() => empty.record("1"), "ERR_INVALID_ARG_TYPE", "record validates its type");
throws(() => createHistogram({ figures: 6 }), "ERR_OUT_OF_RANGE", "createHistogram validates");

const one = createHistogram();
one.record(1);
deepEq([...one.percentiles], [[0, 1], [100, 1]], "one value");
const skewed = createHistogram();
skewed.record(1);
for (let i = 0; i < 56; i++) skewed.add(skewed);
skewed.record(1000);
deepEq([skewed.percentiles.size, skewed.percentiles.get(100)], [54, 1000],
  "percentiles of a count too small to change the percentage");

let seed = 42;
const random = () => {
  seed = (seed * 1103515245 + 12345) % 2147483648;
  return seed / 2147483648;
};
const h = createHistogram();
for (let i = 0; i < 5000; i++) h.record(Math.ceil(random() * random() * 5e6) + 1);
deepEq([h.count, h.min, h.max, h.mean], [5000, 42, 4890623, 1226304.1836], "statistics");
deepEq([h.percentile(1), h.percentile(50), h.percentile(99.9), h.percentile(100)],
  [7583, 888319, 4694015, 4890623], "percentiles round as HdrHistogram_c does");
eq(h.percentileBigInt(50), 888319n, "percentileBigInt");
deepEq([...h.percentiles].slice(0, 4), [[0, 42], [50, 887808], [75, 1876992], [87.5, 2713600]],
  "the percentiles map holds the lowest value of each bucket");
deepEq([...h.percentilesAt([99, 50, 1])], [[1, 7583], [50, 888319], [99, 4313087]], "percentilesAt");
deepEq([...h.percentilesAt(new Proxy([50], {}))], [[50, 888319]], "percentilesAt of a proxy of an array");
deepEq([h.cdf(1e6), h.countAt(1e6)], [0.5404, 0], "cdf and countAt");
deepEq([...h.linearBuckets(1000000)].slice(0, 2), [[999936, 2702], [1999872, 1157]], "linearBuckets");
deepEq(h.percentileCI(90), { value: 2928639, lower: 2850815, upper: 3002367 }, "percentileCI");
const sum = createHistogram();
sum.add(h);
sum.add(h);
eq(sum.count, 10000, "add");
sum.subtract(h);
deepEq([sum.count, sum.max], [5000, 4890623], "subtract");
const small = createHistogram({ lowest: 1, highest: 100, figures: 1 });
small.record(1000);
small.record(10n);
deepEq([small.count, small.exceeds], [1, 1], "values out of range count as exceeding");
const ewma = createHistogram({ halfLife: 2, threshold: 5 });
for (const value of [1, 10, 1, 10]) ewma.record(value);
eq(ewma.ewmaErrorRate > 0 && ewma.ewmaErrorRate < 1, true, "the moving error rate");
deepEq(Object.keys(h.toJSON()),
  ["count", "min", "max", "mean", "exceeds", "stddev", "skewness", "kurtosis", "ewmaMean",
    "ewmaStddev", "ewmaErrorRate", "percentiles"], "toJSON");
eq(inspect(one).startsWith("Histogram {"), true, "histograms inspect as Node.js's");

// The event loop's utilization and delay.
const delay = monitorEventLoopDelay({ resolution: 5 });
eq(delay.enable(), true, "enable");
eq(delay.enable(), false, "enable again");
const before = performance.eventLoopUtilization();
await new Promise((resolve) => setTimeout(resolve, 60));
const busyUntil = Date.now() + 30;
while (Date.now() < busyUntil);
await new Promise((resolve) => setTimeout(resolve, 30));
eq(delay.count > 0 && delay.min > 0, true, "the delay is sampled");
eq(delay.disable(), true, "disable");
eq(delay.disable(), false, "disable again");
const elu = performance.eventLoopUtilization(before);
eq(elu.idle > 0 && elu.active > 0 && elu.utilization > 0 && elu.utilization < 1, true, "utilization");
eq(performance.nodeTiming.loopStart > 0 && performance.nodeTiming.idleTime > 0, true, "loop timing");

// `linearBuckets` reports each bucket once, so its work is bounded by the number of buckets. A
// bucket that more than one step ends in has the count 0, as in Node.js.
{
  const wide = createHistogram();
  wide.record(1);
  wide.record(2 ** 25);
  const linear = [...wide.linearBuckets(1)];
  eq(linear.length, 16384, "linearBuckets(1) has one entry per bucket");
  deepEq(linear.slice(0, 3), [[1, 1], [2, 0], [3, 0]], "the first linear buckets");
  deepEq(linear.slice(-2), [[33538048, 0], [33554432, 0]], "the last linear buckets");
  eq(wide.linearBuckets(1000).size, 6169, "linearBuckets(1000)");
  eq(wide.logBuckets(1, 2).size, 26, "logBuckets(1, 2)");
  const widest = createHistogram();
  widest.record(1);
  widest.record(2 ** 40);
  eq(widest.linearBuckets(1).size < 100000, true, "linearBuckets(1) up to 2^40");
}

// `recordCorrected` records the omitted values of one bucket at once.
{
  const corrected = createHistogram();
  corrected.recordCorrected(1000, 7);
  deepEq(
    [corrected.count, corrected.min, corrected.max, corrected.mean, corrected.percentile(50)],
    [142, 13, 1000, 506.5, 503],
    "recordCorrected statistics",
  );
  deepEq(
    [...corrected.percentiles],
    [[0, 13], [50, 503], [75, 755], [87.5, 881], [93.75, 944], [96.875, 972], [98.4375, 986],
      [99.21875, 993], [99.609375, 1000], [100, 1000]],
    "recordCorrected percentiles",
  );
  const far = createHistogram();
  far.recordCorrected(2 ** 40, 1);
  eq(far.count, 2 ** 40, "recordCorrected records 2^40 values");
}

// The exceeding count wraps around as Node.js's 64-bit count does.
{
  const doubled = createHistogram({ lowest: 1, highest: 100 });
  doubled.record(5);
  doubled.record(1000);
  for (let i = 0; i < 70; i++) doubled.add(doubled);
  eq(doubled.exceeds, 0, "the exceeding count wraps");
  eq(doubled.exceedsBigInt, 0n, "the exceeding count wraps as a BigInt");
}

// `performance.markResourceTiming`, which undici's `fetch` calls
{
  const observed = new Promise((resolve) => {
    const observer = new PerformanceObserver((list) => {
      observer.disconnect();
      resolve(list.getEntries());
    });
    observer.observe({ type: "resource" });
  });
  const timing = {
    startTime: 1,
    endTime: 3,
    encodedBodySize: 5,
    postRedirectStartTime: 2,
    finalConnectionTimingInfo: { ALPNNegotiatedProtocol: "h2" },
  };
  const entry = performance.markResourceTiming(timing, "http://a/", "fetch", globalThis, "", {}, 200);
  eq(entry instanceof PerformanceResourceTiming, true, "the class of the entry");
  deepEq([entry.name, entry.entryType, entry.startTime, entry.duration], ["http://a/", "resource", 1, 2], "the entry");
  deepEq([entry.fetchStart, entry.nextHopProtocol, entry.transferSize, entry.responseStatus, entry.deliveryType], [2, "h2", 305, 200, ""], "its details");
  eq(entry.toJSON().initiatorType, "fetch", "toJSON");
  eq((await observed)[0], entry, "observers get the entry");
  const cached = performance.markResourceTiming(timing, "http://a/", "fetch", globalThis, "local", {}, 200, "cache");
  deepEq([cached.transferSize, cached.deliveryType], [0, "cache"], "a cached resource");
  throws(() => performance.markResourceTiming(timing, "", "", globalThis, "x"), "ERR_INTERNAL_ASSERTION", "an invalid cache mode");
  throws(() => new PerformanceResourceTiming(), "ERR_ILLEGAL_CONSTRUCTOR", "the constructor");
  performance.clearResourceTimings();
}
