// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import type { DebugProtocol } from "@vscode/debugprotocol";
import { callWithTimeLimit } from "./side-effects";

/** The maximum number of elements that one `variables` response lists. */
const PAGE_SIZE = 1000;

/** The maximum number of characters of a string that a description shows. */
const MAX_STRING_LENGTH = 10000;

/**
 * What a variables reference names: the environments of a scope, an object's properties, the value
 * an accessor property's getter returns, the entries of a `Map`, `Set`, `WeakMap` or `WeakSet`, or
 * the key and value of a `Map` or `WeakMap` entry. For a `WeakMap` or `WeakSet`, `keys` holds the
 * keys it had when the reference was created. For a `Map` or `Set`, `keys` is `undefined`.
 */
export type Container =
  | { kind: "scope"; envs: Debugger.Environment[]; frame: Debugger.Frame; thisValue: unknown }
  | { kind: "object"; object: Debugger.Object }
  | { kind: "getter"; name: string; getter: Debugger.Object; receiver: Debugger.Object }
  | { kind: "entries"; collection: Debugger.Object; keys: unknown[] | undefined }
  | { kind: "entry"; key: unknown; value: unknown };

/**
 * Variables references. A reference is valid until the next `clear`. References are not reused, so
 * a reference from before a `clear` is unknown afterwards.
 */
export class References {
  private readonly containers = new Map<number, Container>();
  private readonly objectReferences = new Map<Debugger.Object, number>();
  private next = 1;

  clear(): void {
    this.containers.clear();
    this.objectReferences.clear();
  }

  scope(envs: Debugger.Environment[], frame: Debugger.Frame, thisValue?: unknown): number {
    return this.add({ kind: "scope", envs, frame, thisValue });
  }

  object(object: Debugger.Object): number {
    let reference = this.objectReferences.get(object);
    if (reference === undefined) {
      reference = this.add({ kind: "object", object });
      this.objectReferences.set(object, reference);
    }
    return reference;
  }

  getter(name: string, getter: Debugger.Object, receiver: Debugger.Object): number {
    return this.add({ kind: "getter", name, getter, receiver });
  }

  entries(collection: Debugger.Object, keys: unknown[] | undefined): number {
    return this.add({ kind: "entries", collection, keys });
  }

  entry(key: unknown, value: unknown): number {
    return this.add({ kind: "entry", key, value });
  }

  get(reference: number): Container | undefined {
    return this.containers.get(reference);
  }

  private add(container: Container): number {
    const reference = this.next++;
    this.containers.set(reference, container);
    return reference;
  }
}

export interface Described {
  value: string;
  type: string;
  variablesReference: number;
  /** The number of array elements, for arrays and typed arrays, or the number of entries. */
  indexedVariables?: number;
  /**
   * The number of the `length` child of an array and the `[[Prototype]]` child, for arrays and
   * typed arrays. Other named properties are not counted.
   */
  namedVariables?: number;
}

/**
 * Returns the DAP description of `value`, which is a debuggee value or a marker object returned by
 * `getVariable`. Strings longer than `MAX_STRING_LENGTH` are shortened unless `full` is set.
 * Describing a value doesn't run debuggee code.
 */
export function describe(value: unknown, refs: References, full = false): Described {
  if (value instanceof Debugger.Object) {
    const described: Described = {
      value: preview(value),
      type: value.isProxy ? "Proxy" : value.callable ? "function" : value.class,
      variablesReference: refs.object(value),
    };
    const length = indexedLength(value);
    if (length !== undefined) {
      described.indexedVariables = length;
      described.namedVariables = (value.class === "Array" ? 1 : 0) + (value.proto !== null ? 1 : 0);
    }
    return described;
  }
  if (value !== null && typeof value === "object") {
    // `Debugger.Environment.getVariable` returns these for bindings it cannot read.
    if ("optimizedOut" in value) {
      return plain("<optimized out>", "unavailable");
    }
    if ("uninitialized" in value) {
      return plain("<uninitialized>", "uninitialized");
    }
    if ("missingArguments" in value) {
      return plain("<unavailable>", "unavailable");
    }
  }
  switch (typeof value) {
    case "string":
      return plain(JSON.stringify(full ? value : shorten(value)), "string");
    case "bigint":
      return plain(`${value}n`, "bigint");
    case "symbol":
      return plain(value.toString(), "symbol");
    case "undefined":
      return plain("undefined", "undefined");
    default:
      return plain(String(value), value === null ? "null" : typeof value);
  }
}

/**
 * The scopes of `frame`, innermost first. A scope covers consecutive environments up to and
 * including a function environment, a module environment, or the environment whose parent is the
 * global object. "Local" is the first scope. The other scopes also end at a `with` environment,
 * and are named after their last environment. The global object is last.
 */
export function scopesOf(frame: Debugger.Frame, refs: References): DebugProtocol.Scope[] {
  const scopes: DebugProtocol.Scope[] = [];
  let env = frame.environment;
  do {
    const local = scopes.length === 0;
    const envs: Debugger.Environment[] = [];
    while (env !== null && !isGlobalObject(env)) {
      envs.push(env);
      const ends =
        env.calleeScript !== null ||
        env.scopeKind === "module" ||
        (!local && env.type === "with") ||
        (env.parent !== null && isGlobalObject(env.parent));
      env = env.parent;
      if (ends) {
        break;
      }
    }
    scopes.push(
      local
        ? {
            name: "Local",
            presentationHint: "locals",
            variablesReference: refs.scope(envs, frame, frame["this"]),
            expensive: false,
          }
        : {
            name: scopeName(envs[envs.length - 1]),
            variablesReference: refs.scope(envs, frame),
            expensive: false,
          },
    );
  } while (env !== null && !isGlobalObject(env));
  if (env !== null && env.object !== undefined) {
    scopes.push({ name: "Global", variablesReference: refs.object(env.object), expensive: true });
  }
  return scopes;
}

/**
 * The variables a reference names, as the `variables` request `args` selects them. Only an
 * accessor property's getter container runs debuggee code: it calls the getter, which is
 * terminated after a time limit.
 *
 * For an array or typed array, `filter: "indexed"` selects the elements `start` through
 * `start + count - 1`, and at most `PAGE_SIZE` of them. A `start` that is negative or not an
 * integer is rounded towards zero, and below zero to zero. A missing or zero `count` selects
 * `PAGE_SIZE` elements. The holes of a sparse array are left out. `filter: "named"` selects its
 * other properties. Without a filter, the first `PAGE_SIZE` elements and the other properties are
 * listed. For other objects, every property is listed. Properties are named by their string key,
 * the text of their symbol key, such as `Symbol(s)`, or the name of their private field, such as
 * `#count`. A proxy lists its target and handler, and no properties. A promise also
 * lists its state and its result. A `Map`, `Set`, `WeakMap` or `WeakSet` also lists its
 * `[[Entries]]`, which are selected like the elements of an array and have no other properties.
 */
export function variablesOf(
  dbg: Debugger,
  container: Container,
  refs: References,
  args: DebugProtocol.VariablesArguments,
): DebugProtocol.Variable[] {
  switch (container.kind) {
    case "object":
      return objectVariables(container.object, refs, args);
    case "getter":
      return [{ name: container.name, ...getterValue(dbg, container, refs) }];
    case "entries":
      return entryVariables(container, refs, args);
    case "entry":
      return [
        { name: "key", ...describe(container.key, refs) },
        { name: "value", ...describe(container.value, refs) },
      ];
    case "scope":
      break;
  }
  const variables: DebugProtocol.Variable[] = [];
  if (container.thisValue !== undefined) {
    variables.push({ name: "this", ...describe(container.thisValue, refs) });
  }
  const seen = new Set<string>();
  for (const env of container.envs) {
    if (env.optimizedOut) {
      continue;
    }
    if (env.type !== "declarative") {
      // `names` and `getVariable` of an object environment run proxy traps and getters.
      if (env.object !== undefined && !env.object.isProxy) {
        for (const variable of env.object
          .getOwnPropertyNames()
          .map((name) => property(env.object!, name, refs))) {
          if (!seen.has(variable.name)) {
            seen.add(variable.name);
            variables.push(variable);
          }
        }
      }
      continue;
    }
    for (const name of env.names()) {
      if (!seen.has(name)) {
        seen.add(name);
        variables.push({ name, ...describe(env.getVariable(name), refs) });
      }
    }
  }
  return variables;
}

function objectVariables(
  object: Debugger.Object,
  refs: References,
  args: DebugProtocol.VariablesArguments,
): DebugProtocol.Variable[] {
  if (object.isProxy) {
    return [
      { name: "[[Target]]", ...describe(object.proxyTarget ?? null, refs) },
      { name: "[[Handler]]", ...describe(object.proxyHandler ?? null, refs) },
    ];
  }
  const length = indexedLength(object);
  if (length === undefined) {
    const variables = ownProperties(object, refs);
    if (object.isPromise) {
      variables.push(...promiseState(object, refs));
    }
    const entries = entriesVariable(object, refs);
    if (entries !== undefined) {
      variables.push(entries);
    }
    if (object.proto !== null) {
      variables.push({ name: "[[Prototype]]", ...describe(object.proto, refs) });
    }
    return variables;
  }
  const variables: DebugProtocol.Variable[] = [];
  if (args.filter !== "named") {
    const { start, end } = page(args, length);
    for (let index = start; index < end; index++) {
      if (object.getOwnPropertyDescriptor(String(index)) !== undefined) {
        variables.push(property(object, String(index), refs));
      }
    }
    if (args.filter === "indexed") {
      return variables;
    }
  }
  variables.push(...namedProperties(object, length, refs));
  if (object.proto !== null) {
    variables.push({ name: "[[Prototype]]", ...describe(object.proto, refs) });
  }
  return variables;
}

/**
 * Returns the range of indices that `args` selects among `length` elements or entries. The range
 * starts at `start` and ends before `end`.
 */
function page(
  args: DebugProtocol.VariablesArguments,
  length: number,
): { start: number; end: number } {
  const requested = args.filter === "indexed" ? Math.trunc(Number(args.start ?? 0)) || 0 : 0;
  const start = Math.min(Math.max(requested, 0), length);
  const count = args.filter === "indexed" && args.count ? args.count : PAGE_SIZE;
  return { start, end: Math.min(start + Math.min(count, PAGE_SIZE), length) };
}

/**
 * Returns the `[[Entries]]` variable of a `Map`, `Set`, `WeakMap` or `WeakSet`, or `undefined` for
 * other objects.
 */
function entriesVariable(
  object: Debugger.Object,
  refs: References,
): DebugProtocol.Variable | undefined {
  let keys: unknown[] | undefined;
  let count = collectionSize(object);
  if (count === undefined) {
    if (object.class !== "WeakMap" && object.class !== "WeakSet") {
      return undefined;
    }
    keys = weakCollectionKeys(object.unsafeDereference()) ?? [];
    count = keys.length;
  }
  return {
    name: "[[Entries]]",
    value: `Array(${count})`,
    type: "Array",
    variablesReference: refs.entries(object, keys),
    indexedVariables: count,
    namedVariables: 0,
  };
}

/**
 * The entries of a `Map`, `Set`, `WeakMap` or `WeakSet` that `args` selects, named by their index.
 * A `Map` or `WeakMap` entry shows `key => value` and expands to its key and value. A `Set` or
 * `WeakSet` entry shows its value.
 */
function entryVariables(
  container: Extract<Container, { kind: "entries" }>,
  refs: References,
  args: DebugProtocol.VariablesArguments,
): DebugProtocol.Variable[] {
  const { collection, keys } = container;
  if (args.filter === "named") {
    return [];
  }
  const { start, end } = page(args, keys?.length ?? collectionSize(collection) ?? 0);
  const entries =
    keys === undefined
      ? iterate(collection, start, end)
      : weakEntries(collection, keys, start, end);
  return entries.map(({ key, value }, offset) => {
    const name = String(start + offset);
    if (collection.class === "Set" || collection.class === "WeakSet") {
      return { name, ...describe(value, refs) };
    }
    return {
      name,
      value: `${describe(key, refs).value} => ${describe(value, refs).value}`,
      type: "entry",
      variablesReference: refs.entry(key, value),
    };
  });
}

/**
 * Returns the entries `start` through `end - 1` of a `Map` or `Set`, in insertion order. The key of
 * a `Set` entry is `undefined`. Fewer entries are returned if the iteration ends before `end`.
 */
function iterate(
  collection: Debugger.Object,
  start: number,
  end: number,
): { key: unknown; value: unknown }[] {
  const isMap = collection.class === "Map";
  const iterator = collection.makeDebuggeeValue(
    (isMap ? mapEntries : setValues).call(collection.unsafeDereference()),
  );
  const next = collection.makeDebuggeeValue(
    isMap ? mapIteratorNext : setIteratorNext,
  ) as Debugger.Object;
  for (let index = 0; index < start; index++) {
    next.call(iterator);
  }
  const entries: { key: unknown; value: unknown }[] = [];
  for (let index = start; index < end; index++) {
    const result = returned(next.call(iterator));
    if (!(result instanceof Debugger.Object) || returned(result.getProperty("done")) !== false) {
      break;
    }
    const item = returned(result.getProperty("value"));
    if (!isMap) {
      entries.push({ key: undefined, value: item });
    } else if (item instanceof Debugger.Object) {
      entries.push({
        key: returned(item.getProperty("0")),
        value: returned(item.getProperty("1")),
      });
    }
  }
  return entries;
}

/**
 * Returns the entries of a `WeakMap` or `WeakSet` with the keys `keys[start]` through
 * `keys[end - 1]`. The value of a `WeakSet` entry is its key.
 */
function weakEntries(
  collection: Debugger.Object,
  keys: unknown[],
  start: number,
  end: number,
): { key: unknown; value: unknown }[] {
  const isMap = collection.class === "WeakMap";
  const raw = collection.unsafeDereference();
  return keys.slice(start, end).map((key) => {
    const value = isMap ? weakMapGet.call(raw, key as object) : key;
    return { key: collection.makeDebuggeeValue(key), value: collection.makeDebuggeeValue(value) };
  });
}

/** Returns the value of a `return` completion, or `undefined` for other completions. */
function returned(completion: CompletionValue): unknown {
  return completion !== null && "return" in completion ? completion.return : undefined;
}

/**
 * Returns the first environment of `envs` with a binding named `name`. An object environment has
 * the binding if its object is not a proxy and has an own property named `name`. Finding the
 * environment doesn't run proxy traps or getters.
 */
export function environmentWith(
  envs: Debugger.Environment[],
  name: string,
): Debugger.Environment | undefined {
  return envs.find((env) => {
    if (env.optimizedOut) {
      return false;
    }
    if (env.type === "declarative") {
      return env.names().includes(name);
    }
    return (
      env.object !== undefined &&
      !env.object.isProxy &&
      env.object.getOwnPropertyDescriptor(name) !== undefined
    );
  });
}

/** The own properties of `object`, or none for a proxy. */
function ownProperties(object: Debugger.Object, refs: References): DebugProtocol.Variable[] {
  if (object.isProxy) {
    return [];
  }
  return [
    ...object.getOwnPropertyNames().map((name) => property(object, name, refs)),
    ...symbolProperties(object, refs),
  ];
}

/** The own properties of `object` with symbol keys, and its private fields. */
function symbolProperties(object: Debugger.Object, refs: References): DebugProtocol.Variable[] {
  return [
    ...object.getOwnPropertySymbols().map((key) => property(object, key, refs)),
    ...object.getOwnPrivateProperties().map((key) => property(object, key, refs, true)),
  ];
}

/**
 * Returns the key of the own property of `object` that a variable named `name` shows: the string
 * `name` if `object` has an own property with that key, and else the symbol key or private name
 * whose variable has that name. Returns `undefined` if there is none.
 */
export function propertyKey(
  object: Debugger.Object,
  name: string,
): { key: string | symbol; isPrivate: boolean } | undefined {
  if (object.getOwnPropertyDescriptor(name) !== undefined) {
    return { key: name, isPrivate: false };
  }
  const symbol = object.getOwnPropertySymbols().find((key) => keyName(key, false) === name);
  if (symbol !== undefined) {
    return { key: symbol, isPrivate: false };
  }
  const privateName = object.getOwnPrivateProperties().find((key) => keyName(key, true) === name);
  return privateName === undefined ? undefined : { key: privateName, isPrivate: true };
}

/**
 * The name of the variable for the property with `key`. The symbol of a private name has the
 * name, such as `#count`, as its description.
 */
function keyName(key: string | symbol, isPrivate: boolean): string {
  if (typeof key === "string") {
    return key;
  }
  return isPrivate ? (key.description ?? "") : key.toString();
}

/**
 * The own properties of `object`, an array or typed array with `length` elements, that are not
 * elements. We call `getOwnPropertyNames` only if `object` has own properties besides its elements
 * and an array's `length`. Counting the own properties enumerates every element, so for an object
 * with more than `PAGE_SIZE` elements we skip the count and list only an array's `length`.
 */
function namedProperties(
  object: Debugger.Object,
  length: number,
  refs: References,
): DebugProtocol.Variable[] {
  const isArray = object.class === "Array";
  const symbols = symbolProperties(object, refs);
  if (length > PAGE_SIZE || object.getOwnPropertyNamesLength() === length + (isArray ? 1 : 0)) {
    return [...(isArray ? [property(object, "length", refs)] : []), ...symbols];
  }
  return [
    ...object
      .getOwnPropertyNames()
      .filter((name) => !isIndex(name, length))
      .map((name) => property(object, name, refs)),
    ...symbols,
  ];
}

function isIndex(name: string, length: number): boolean {
  return /^(0|[1-9][0-9]*)$/.test(name) && Number(name) < length;
}

const TYPED_ARRAY_CLASSES = new Set([
  "Int8Array",
  "Uint8Array",
  "Uint8ClampedArray",
  "Int16Array",
  "Uint16Array",
  "Int32Array",
  "Uint32Array",
  "Float16Array",
  "Float32Array",
  "Float64Array",
  "BigInt64Array",
  "BigUint64Array",
]);

/** Returns the getter of the accessor property `name` of `prototype`. */
function getterOf(prototype: object, name: string): ((this: object) => unknown) | undefined {
  return Object.getOwnPropertyDescriptor(prototype, name)?.get;
}

// The getters and methods below are natives of the debugger's realm. Calling them on a debuggee
// object runs no debuggee code.

const typedArrayLength = getterOf(Object.getPrototypeOf(Int8Array.prototype) as object, "length")!;
const regExpSource = getterOf(RegExp.prototype, "source")!;
const mapSize = getterOf(Map.prototype, "size")!;
const setSize = getterOf(Set.prototype, "size")!;
const mapEntries = Map.prototype.entries;
const setValues = Set.prototype.values;
const weakMapGet = WeakMap.prototype.get;

// The `next` methods of the `Map` and `Set` iterators of the debugger's realm. On a debuggee
// iterator they run self-hosted code in the debuggee's realm, which throws `DebuggeeWouldRun` while
// the debuggee is paused unless the call is made through `Debugger.Object.call`.
const mapIteratorNext = (Object.getPrototypeOf(new Map().entries()) as { next: unknown }).next;
const setIteratorNext = (Object.getPrototypeOf(new Set().values()) as { next: unknown }).next;

/** The getters of the RegExp flags, with each flag's letter, in the order of `flags`. */
const REGEXP_FLAGS = (
  [
    ["hasIndices", "d"],
    ["global", "g"],
    ["ignoreCase", "i"],
    ["multiline", "m"],
    ["dotAll", "s"],
    ["unicode", "u"],
    ["unicodeSets", "v"],
    ["sticky", "y"],
  ] as const
).flatMap(([name, letter]) => {
  const get = getterOf(RegExp.prototype, name);
  return get === undefined ? [] : [{ get, letter }];
});

/** The number of entries of a `Map` or `Set`, or `undefined` for other objects. */
function collectionSize(object: Debugger.Object): number | undefined {
  switch (object.class) {
    case "Map":
      return mapSize.call(object.unsafeDereference()) as number;
    case "Set":
      return setSize.call(object.unsafeDereference()) as number;
    default:
      return undefined;
  }
}

/** The number of elements of an array or typed array, or `undefined` for other objects. */
function indexedLength(object: Debugger.Object): number | undefined {
  if (object.isProxy) {
    return undefined;
  }
  if (object.class === "Array") {
    const length = object.getOwnPropertyDescriptor("length")?.value;
    return typeof length === "number" ? length : undefined;
  }
  if (TYPED_ARRAY_CLASSES.has(object.class)) {
    return typedArrayLength.call(object.unsafeDereference()) as number;
  }
  return undefined;
}

/**
 * Returns the description of the value returned by the container's getter, of the exception it
 * throws, or of its termination.
 */
function getterValue(
  dbg: Debugger,
  container: Extract<Container, { kind: "getter" }>,
  refs: References,
): Described {
  const { completion, ended } = callWithTimeLimit(dbg, container.getter, container.receiver);
  if (completion === null) {
    return plain(ended === undefined ? "<interrupted>" : "<terminated>", "unavailable");
  }
  if ("throw" in completion) {
    return plain(`Uncaught ${describe(completion.throw, refs).value}`, "exception");
  }
  return describe(completion.return, refs);
}

/**
 * Returns the `[[PromiseState]]` and `[[PromiseResult]]` variables of a promise. A pending promise
 * has no result.
 */
function promiseState(promise: Debugger.Object, refs: References): DebugProtocol.Variable[] {
  const state = promise.promiseState;
  const variables: DebugProtocol.Variable[] = [
    { name: "[[PromiseState]]", ...plain(JSON.stringify(state), "string") },
  ];
  if (state !== "pending") {
    const result = state === "fulfilled" ? promise.promiseValue : promise.promiseReason;
    variables.push({ name: "[[PromiseResult]]", ...describe(result, refs) });
  }
  return variables;
}

function plain(value: string, type: string): Described {
  return { value, type, variablesReference: 0 };
}

/** Returns the first `MAX_STRING_LENGTH` characters of `text`, and "…" if `text` is longer. */
function shorten(text: string): string {
  return text.length <= MAX_STRING_LENGTH ? text : `${text.slice(0, MAX_STRING_LENGTH)}…`;
}

function preview(object: Debugger.Object): string {
  if (object.isProxy) {
    return "Proxy";
  }
  if (object.callable) {
    return `ƒ ${object.name ?? object.displayName ?? ""}()`;
  }
  switch (object.class) {
    case "Array":
      return `Array(${String(object.getOwnPropertyDescriptor("length")?.value)})`;
    case "Object":
      return "{…}";
    case "Map":
    case "Set":
      return `${object.class}(${String(collectionSize(object))})`;
    case "Date": {
      const date = object.unsafeDereference();
      return Number.isNaN(Date.prototype.getTime.call(date))
        ? "Invalid Date"
        : Date.prototype.toISOString.call(date);
    }
    case "RegExp": {
      const regExp = object.unsafeDereference();
      const flags = REGEXP_FLAGS.filter(({ get }) => get.call(regExp)).map(({ letter }) => letter);
      return `/${shorten(regExpSource.call(regExp) as string)}/${flags.join("")}`;
    }
    default: {
      if (TYPED_ARRAY_CLASSES.has(object.class)) {
        return `${object.class}(${String(indexedLength(object))})`;
      }
      if (!object.class.endsWith("Error")) {
        return object.class;
      }
      const message = object.getOwnPropertyDescriptor("message")?.value;
      if (message === undefined) {
        return object.class;
      }
      return `${object.class}: ${typeof message === "string" ? shorten(message) : String(message)}`;
    }
  }
}

/**
 * The variable for the own property `key` of `object`, or for its private field `key` if
 * `isPrivate` is set. An accessor property with a getter is lazy: its value is the result of a
 * `variables` request for its reference, which calls the getter.
 */
export function property(
  object: Debugger.Object,
  key: string | symbol,
  refs: References,
  isPrivate = false,
): DebugProtocol.Variable {
  const name = keyName(key, isPrivate);
  const descriptor = object.getOwnPropertyDescriptor(key);
  if (descriptor !== undefined && !("value" in descriptor)) {
    if (descriptor.get === undefined) {
      return { name, value: "(set)", type: "accessor", variablesReference: 0 };
    }
    return {
      name,
      value: descriptor.set === undefined ? "(get)" : "(get/set)",
      type: "accessor",
      presentationHint: { lazy: true },
      variablesReference: refs.getter(name, descriptor.get, object),
    };
  }
  return { name, ...describe(descriptor?.value, refs) };
}

function isGlobalObject(env: Debugger.Environment): boolean {
  return env.type === "object" && env.parent === null;
}

function scopeName(env: Debugger.Environment): string {
  if (env.type === "with") {
    return "With Block";
  }
  if (env.calleeScript !== null) {
    return `Closure (${env.calleeScript.displayName ?? "anonymous"})`;
  }
  if (env.scopeKind === "module") {
    return "Module";
  }
  if (env.parent !== null && isGlobalObject(env.parent)) {
    return "Script";
  }
  return "Block";
}
