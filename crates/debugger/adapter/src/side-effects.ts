// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

/** How long a limited evaluation or call may run, in milliseconds. */
export const TIME_LIMIT = 100;

/** How many steps run between two checks of the time limit. */
const STEPS_PER_CHECK = 256;

/**
 * The completion of a limited evaluation or call, and the reason it was terminated, if it was: a
 * possible side effect, or its time limit. A `null` completion without a reason means it was
 * interrupted.
 */
export interface Limited {
  completion: CompletionValue;
  ended: "side effect" | "time limit" | undefined;
}

/**
 * The built-in functions and getters that evaluations without side effects may call, by the path
 * of the object that holds them in a global. A name in brackets is the description of a
 * well-known symbol. A name starting with `get ` names a getter.
 */
const NATIVES_WITHOUT_SIDE_EFFECTS: Record<string, string[]> = {
  "": [
    "Object",
    "isNaN",
    "isFinite",
    "parseInt",
    "parseFloat",
    "String",
    "Number",
    "Boolean",
    "BigInt",
    "encodeURI",
    "encodeURIComponent",
    "decodeURI",
    "decodeURIComponent",
  ],
  Math: [
    "abs", "acos", "acosh", "asin", "asinh", "atan", "atan2", "atanh", "cbrt", "ceil", "clz32",
    "cos", "cosh", "exp", "expm1", "floor", "fround", "hypot", "imul", "log", "log10", "log1p",
    "log2", "max", "min", "pow", "round", "sign", "sin", "sinh", "sqrt", "tan", "tanh", "trunc",
  ],
  Object: [
    "keys", "values", "entries", "getOwnPropertyNames", "getOwnPropertySymbols",
    "getOwnPropertyDescriptor", "getOwnPropertyDescriptors", "getPrototypeOf", "is",
    "isExtensible", "isFrozen", "isSealed", "hasOwn", "fromEntries",
  ],
  "Object.prototype": [
    "hasOwnProperty", "isPrototypeOf", "propertyIsEnumerable", "toString", "valueOf",
  ],
  "Function.prototype": ["toString", "[Symbol.hasInstance]"],
  Array: ["isArray", "of", "from"],
  "Array.prototype": [
    "at", "concat", "entries", "every", "filter", "find", "findIndex", "findLast",
    "findLastIndex", "flat", "flatMap", "forEach", "includes", "indexOf", "join", "keys",
    "lastIndexOf", "map", "reduce", "reduceRight", "slice", "some", "toReversed", "toSorted",
    "toSpliced", "toString", "values", "with",
  ],
  String: ["fromCharCode", "fromCodePoint", "raw"],
  "String.prototype": [
    "at", "charAt", "charCodeAt", "codePointAt", "concat", "endsWith", "includes", "indexOf",
    "isWellFormed", "lastIndexOf", "normalize", "padEnd", "padStart", "repeat", "slice",
    "startsWith", "substring", "substr", "toLowerCase", "toUpperCase", "toString",
    "toWellFormed", "trim", "trimEnd", "trimStart", "valueOf",
  ],
  Number: ["isFinite", "isInteger", "isNaN", "isSafeInteger", "parseFloat", "parseInt"],
  "Number.prototype": ["toExponential", "toFixed", "toPrecision", "toString", "valueOf"],
  "Boolean.prototype": ["toString", "valueOf"],
  "BigInt.prototype": ["toString", "valueOf"],
  "Symbol.prototype": ["toString", "valueOf", "get description"],
  JSON: ["parse", "stringify"],
  "Map.prototype": ["get", "has", "get size"],
  "Set.prototype": ["has", "get size"],
  "WeakMap.prototype": ["get", "has"],
  "WeakSet.prototype": ["has"],
  "Date.prototype": [
    "getDate", "getDay", "getFullYear", "getHours", "getMilliseconds", "getMinutes", "getMonth",
    "getSeconds", "getTime", "getTimezoneOffset", "getUTCDate", "getUTCDay", "getUTCFullYear",
    "getUTCHours", "getUTCMilliseconds", "getUTCMinutes", "getUTCMonth", "getUTCSeconds",
    "toISOString", "toJSON", "valueOf",
  ],
  "RegExp.prototype": [
    "get source", "get flags", "get global", "get ignoreCase", "get multiline", "get dotAll",
    "get unicode", "get unicodeSets", "get sticky", "get hasIndices",
  ],
};

/** For each global, the functions of `NATIVES_WITHOUT_SIDE_EFFECTS` in it. */
const nativesByGlobal = new WeakMap<object, Set<object>>();

/**
 * Returns the functions of `NATIVES_WITHOUT_SIDE_EFFECTS` in `global`. A function is left out if
 * its own `name` doesn't match its entry, as happens when a script replaces a built-in with
 * another function. Looking them up reads only data properties, so no debuggee code runs.
 */
function nativesWithoutSideEffects(global: object): Set<object> {
  let natives = nativesByGlobal.get(global);
  if (natives !== undefined) {
    return natives;
  }
  natives = new Set();
  for (const [path, names] of Object.entries(NATIVES_WITHOUT_SIDE_EFFECTS)) {
    let holder: unknown = global;
    for (const part of path === "" ? [] : path.split(".")) {
      holder = dataProperty(holder, part);
    }
    for (const entry of names) {
      const getter = entry.startsWith("get ");
      const name = getter ? entry.slice("get ".length) : entry;
      const symbol = /^\[Symbol\.(\w+)\]$/.exec(name)?.[1];
      const key = symbol === undefined ? name : (Symbol as unknown as Record<string, symbol>)[symbol];
      const descriptor = descriptorOf(holder, key);
      const fn = getter ? descriptor?.get : descriptor?.value;
      if (typeof fn === "function" && dataProperty(fn, "name") === (getter ? entry : name)) {
        natives.add(fn);
      }
    }
  }
  nativesByGlobal.set(global, natives);
  return natives;
}

function descriptorOf(object: unknown, key: string | symbol): PropertyDescriptor | undefined {
  return (typeof object === "object" || typeof object === "function") && object !== null
    ? Object.getOwnPropertyDescriptor(object, key)
    : undefined;
}

function dataProperty(object: unknown, key: string): unknown {
  return descriptorOf(object, key)?.value;
}

/** The handler of the breakpoints at effectful bytecodes, which terminates the evaluation. */
function terminateAt(ended: (reason: "side effect") => void): Debugger.BreakpointHandler {
  return {
    hit: () => {
      ended("side effect");
      return null;
    },
  };
}

/**
 * Evaluate `expression` in `frame`, or in `global` without a frame, and terminate the evaluation
 * when it reaches a bytecode that can have a side effect outside its frame, when it calls a native
 * function other than those of `NATIVES_WITHOUT_SIDE_EFFECTS`, or once it has run for
 * `TIME_LIMIT` milliseconds. The completion's value belongs to `owner`.
 */
export function evaluateWithoutSideEffects(
  owner: Debugger,
  expression: string,
  frame: Debugger.Frame | undefined,
  global: object,
): Limited {
  return runLimited(owner, true, (dbg) =>
    frame !== undefined
      ? dbg.adoptFrame(frame).eval(expression)
      : dbg.addDebuggee(global).executeInGlobal(expression),
  );
}

/**
 * Call `callee` with `thisValue` as its `this` value, and terminate the call once it has run for
 * `TIME_LIMIT` milliseconds. The completion's value belongs to `owner`.
 */
export function callWithTimeLimit(
  owner: Debugger,
  callee: Debugger.Object,
  thisValue: Debugger.Object,
): Limited {
  return runLimited(owner, false, (dbg) =>
    (dbg.adoptDebuggeeValue(callee) as Debugger.Object).call(dbg.adoptDebuggeeValue(thisValue)),
  );
}

/**
 * Run `run` with a new `Debugger` that has every global as a debuggee. The debuggee code that
 * `run` starts is terminated once it has run for `TIME_LIMIT` milliseconds. If
 * `withoutSideEffects` is set, it is also terminated when it reaches a bytecode that can have a
 * side effect outside its frame, or when it calls a native function other than those of
 * `NATIVES_WITHOUT_SIDE_EFFECTS`. Returns the completion of `run` with its value adopted by
 * `owner`.
 *
 * The hooks of other debuggers are not called while the debuggee code runs.
 */
function runLimited(
  owner: Debugger,
  withoutSideEffects: boolean,
  run: (dbg: Debugger) => CompletionValue,
): Limited {
  const dbg = new Debugger();
  dbg.exclusiveDebuggerOnEval = true;
  dbg.shouldAvoidSideEffects = withoutSideEffects;
  const checked = new Set<Debugger.Script>();
  let ended: Limited["ended"];
  const end = (reason: NonNullable<Limited["ended"]>) => {
    ended ??= reason;
  };
  const terminate = terminateAt(end);
  // An exception thrown by one of the hooks below ends the evaluation.
  dbg.uncaughtExceptionHook = () => {
    end("side effect");
    return null;
  };
  try {
    dbg.addAllGlobalsAsDebuggees();
    const deadline = Date.now() + TIME_LIMIT;
    let steps = 0;
    const outOfTime = () => {
      if (++steps % STEPS_PER_CHECK !== 0 || Date.now() <= deadline) {
        return false;
      }
      end("time limit");
      return true;
    };
    dbg.onEnterFrame = (entered) => {
      if (outOfTime()) {
        return null;
      }
      const script = entered.script;
      if (withoutSideEffects && script !== null && !checked.has(script)) {
        checked.add(script);
        for (const offset of script.getEffectfulOffsets()) {
          script.setBreakpoint(offset, terminate);
        }
      }
      entered.onStep = () => (outOfTime() ? null : undefined);
      return undefined;
    };
    if (withoutSideEffects) {
      let allowed: Set<object>[] | undefined;
      dbg.onNativeCall = (callee) => {
        allowed ??= dbg
          .getDebuggees()
          .map((global) => nativesWithoutSideEffects(global.unsafeDereference()));
        const raw = callee.unsafeDereference();
        if (allowed.some((natives) => natives.has(raw))) {
          return undefined;
        }
        end("side effect");
        return null;
      };
    }
    const completion = adopt(owner, run(dbg));
    return { completion, ended: completion === null ? ended : undefined };
  } finally {
    dbg.onEnterFrame = undefined;
    dbg.onNativeCall = undefined;
    for (const script of checked) {
      script.clearBreakpoint(terminate);
    }
    dbg.removeAllDebuggees();
  }
}

function adopt(owner: Debugger, completion: CompletionValue): CompletionValue {
  if (completion === null) {
    return null;
  }
  if ("throw" in completion) {
    return { throw: owner.adoptDebuggeeValue(completion.throw) };
  }
  return { return: owner.adoptDebuggeeValue(completion.return) };
}
