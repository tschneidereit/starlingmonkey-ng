// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

// Native functions the debug session defines on the debugger global, and the parts of
// SpiderMonkey's `Debugger` API the adapter uses.

/** Queue an outgoing DAP message. The connection assigns its `seq`. */
declare function send(json: string): void;
/** Record that the client sent `configurationDone`, which lets the content script start. */
declare function configured(): void;
/**
 * Record that the client detached with a `disconnect` request. A `listen` or `connect` session
 * then closes the connection.
 */
declare function detached(): void;
/**
 * Block, passing incoming messages to `handleMessage`, until `resume` is called or the client
 * disconnects. Returns without blocking when `mayPause` would return `false`.
 */
declare function pause(): void;
/** End the current pause once the current `handleMessage` call returns. */
declare function resume(): void;
/** Whether `pause` would block. */
declare function mayPause(): boolean;
/**
 * Record that a `Debugger` hook starts. Until the matching `leaveHook`, client messages that
 * arrive aren't passed to `handleMessage`, and a `pause`, `terminate` or `disconnect` request ends
 * debuggee code that the hook runs, which then completes with `null`.
 */
declare function enterHook(): void;
/** Record that a hook started with `enterHook` ended. */
declare function leaveHook(): void;
/**
 * Send `exited` and `terminated`, close the connection, and end the run with exit code 0. A
 * blocked `pause` call then fails uncatchably, which ends the paused content code, and the event
 * loops stop.
 */
declare function terminate(): void;

/**
 * Returns the keys of `collection`, which is a `WeakMap`, a `WeakSet` or a wrapper of one, in an
 * unspecified order. Returns `null` for other objects.
 */
declare function weakCollectionKeys(collection: object): unknown[] | null;

/**
 * Returns the text of the source map at `location`, which is a `data:` URL or the path of a
 * regular file. Returns `null` if it can't be read or decoded as UTF-8, or is longer than 64 MiB.
 */
declare function loadSourceMap(location: string): string | null;

declare namespace Reflect {
  /**
   * Parses `source` and returns its syntax tree. Each node has a `type` and a `loc` with 1-based
   * lines and columns. Throws a `SyntaxError` if `source` doesn't parse with `options.target`.
   */
  function parse(source: string, options?: { target?: "script" | "module" }): SyntaxNode;
}

/** A node of the syntax tree that `Reflect.parse` returns. */
interface SyntaxNode {
  type: string;
  loc?: { start: SourcePosition; end: SourcePosition } | null;
  [property: string]: unknown;
}

interface SourcePosition {
  line: number;
  column: number;
}

/** The default content global. `evaluate` and `setVariable` run in it while nothing is paused. */
declare const contentGlobal: object;

/** Set by the adapter. The session passes each incoming message to it as JSON. */
declare function handleMessage(json: string): void;
/**
 * Set by the adapter. The session passes each console message to it, with its `output` event's
 * category and text, and `group` set to `start`, `startCollapsed`, `end` or the empty string.
 */
declare function handleConsole(category: string, output: string, group: string): void;

type CompletionValue =
  | { return: unknown; yield?: boolean; await?: boolean }
  | { throw: unknown; stack?: unknown }
  | null;

type ResumptionValue = CompletionValue | undefined;

declare class Debugger {
  constructor();
  addAllGlobalsAsDebuggees(): void;
  addDebuggee(global: unknown): Debugger.Object;
  removeAllDebuggees(): void;
  /** The globals of the debuggees. */
  getDebuggees(): Debugger.Object[];
  /**
   * The scripts of the debuggees that match `query`, including the scripts of nested functions.
   * Without a query, every script.
   */
  findScripts(query?: {
    url?: string;
    line?: number;
    global?: Debugger.Object;
    source?: Debugger.Source;
  }): Debugger.Script[];
  /** The sources of the scripts in the debuggees. */
  findSources(): Debugger.Source[];
  /**
   * Returns the `Debugger.Object` of this debugger for the referent of `value`, which is a
   * `Debugger.Object` of any debugger. A primitive `value` is returned unchanged.
   */
  adoptDebuggeeValue(value: unknown): unknown;
  /** The frame of this debugger that refers to the same stack frame as `frame`. */
  adoptFrame(frame: Debugger.Frame): Debugger.Frame;
  /** The newest debuggee frame on the stack, or `null` if there is none. */
  getNewestFrame(): Debugger.Frame | null;
  onNewScript: ((script: Debugger.Script) => void) | undefined;
  onEnterFrame: ((frame: Debugger.Frame) => ResumptionValue) | undefined;
  onDebuggerStatement: ((frame: Debugger.Frame) => ResumptionValue) | undefined;
  onNewGlobalObject: ((global: Debugger.Object) => void) | undefined;
  /**
   * Called when the exception `value` unwinds to `frame`: once in the frame that throws it, again
   * in each caller it propagates to, and again in the same frame after a `finally` block that
   * doesn't end the propagation.
   */
  onExceptionUnwind: ((frame: Debugger.Frame, value: unknown) => ResumptionValue) | undefined;
  /**
   * Called before a native function runs inside an evaluation this debugger performs. `reason` is
   * `"get"`, `"set"`, `"call"` or another call reason.
   */
  onNativeCall: ((callee: Debugger.Object, reason: string) => ResumptionValue) | undefined;
  uncaughtExceptionHook: ((error: unknown) => ResumptionValue) | undefined;
  /** Whether the hooks of other debuggers are not called during this debugger's evaluations. */
  exclusiveDebuggerOnEval: boolean;
  /** Whether natives that check it avoid side effects. */
  shouldAvoidSideEffects: boolean;
}

declare namespace Debugger {
  interface BreakpointPosition {
    offset: number;
    lineNumber: number;
    columnNumber: number;
  }

  interface OffsetMetadata {
    lineNumber: number;
    columnNumber: number;
    isBreakpoint: boolean;
  }

  interface BreakpointHandler {
    hit(frame: Frame): ResumptionValue;
  }

  class Script {
    readonly url: string;
    /** The line and 1-based column at which the script's code starts in its source. */
    readonly startLine: number;
    readonly startColumn: number;
    /** The name of the script's function, or `undefined` for anonymous functions and other code. */
    readonly displayName: string | undefined;
    readonly source: Source;
    getPossibleBreakpoints(query: {
      line?: number;
      minLine?: number;
      maxLine?: number;
    }): BreakpointPosition[];
    getOffsetMetadata(offset: number): OffsetMetadata;
    setBreakpoint(offset: number, handler: BreakpointHandler): void;
    /** The handlers of this debugger's breakpoints at `offset`. */
    getBreakpoints(offset: number): BreakpointHandler[];
    clearBreakpoint(handler: BreakpointHandler): void;
    /** The offsets of the bytecodes that can have side effects outside the running frame. */
    getEffectfulOffsets(): number[];
    /** Whether `offset` is inside a `try` block. */
    isInCatchScope(offset: number): boolean;
    /** The scripts of the functions defined directly in this script. */
    getChildScripts(): Script[];
    readonly global: Object;
  }

  class Source {
    readonly url: string;
    readonly text: string;
    /** The URL of the source's source map, from its `sourceMappingURL` comment, or `null`. */
    readonly sourceMapURL: string | null;
    readonly introductionType: string | undefined;
  }

  class Frame {
    readonly type: string;
    readonly callee: Object | null;
    readonly script: Script | null;
    readonly offset: number;
    readonly older: Frame | null;
    readonly environment: Environment | null;
    readonly "this": unknown;
    readonly terminated: boolean;
    /**
     * The promise of an async function or async generator call, `null` during its
     * `onEnterFrame`, and `undefined` for other frames.
     */
    readonly asyncPromise: Object | null | undefined;
    onStep: ((this: Frame) => ResumptionValue) | undefined;
    onPop: ((this: Frame, completion: CompletionValue) => ResumptionValue) | undefined;
    eval(code: string): CompletionValue;
    /** Like `eval`, with the properties of `bindings` as variables around `code`. */
    evalWithBindings(code: string, bindings: Record<string, unknown>): CompletionValue;
  }

  class Environment {
    readonly type: "declarative" | "object" | "with";
    readonly parent: Environment | null;
    readonly object: Object | undefined;
    /** The script of the function call whose variables this environment holds, or `null`. */
    readonly calleeScript: Script | null;
    readonly optimizedOut: boolean;
    readonly scopeKind: string | undefined;
    names(): string[];
    getVariable(name: string): unknown;
    setVariable(name: string, value: unknown): void;
  }

  class Object {
    readonly class: string;
    readonly callable: boolean;
    readonly name: string | undefined;
    readonly displayName: string | undefined;
    readonly proto: Object | null;
    readonly isProxy: boolean;
    readonly isPromise: boolean;
    /** Whether the referent is an `Error` object. */
    readonly isError: boolean;
    /** The script of a function that is debuggee code, and `undefined` for other objects. */
    readonly script: Script | undefined;
    /** The state of a promise. */
    readonly promiseState: "pending" | "fulfilled" | "rejected";
    /** The value of a fulfilled promise. */
    readonly promiseValue: unknown;
    /** The reason of a rejected promise. */
    readonly promiseReason: unknown;
    /** The target of a scripted proxy: `null` once it is revoked, `undefined` for other objects. */
    readonly proxyTarget: Object | null | undefined;
    /** The handler of a scripted proxy, like `proxyTarget`. */
    readonly proxyHandler: Object | null | undefined;
    /**
     * The reaction records of a promise: the frame of a suspended call that awaits it, a promise
     * that was resolved to it, or the handlers and result promise of a `then` or `catch` call.
     */
    getPromiseReactions(): Array<Frame | Object | PromiseReaction>;
    getOwnPropertyNames(): string[];
    getOwnPropertySymbols(): symbol[];
    /** The private names of the referent's private fields and methods, as symbols. */
    getOwnPrivateProperties(): symbol[];
    getOwnPropertyNamesLength(): number;
    getOwnPropertyDescriptor(name: string | symbol): PropertyDescriptor | undefined;
    /** Returns the completion of getting the property `name`. A getter is called. */
    getProperty(name: string | symbol): CompletionValue;
    /** Returns the completion of setting the property `name`, whose value is whether it was set. */
    setProperty(name: string | symbol, value: unknown): CompletionValue;
    call(thisValue: unknown, ...args: unknown[]): CompletionValue;
    executeInGlobal(code: string): CompletionValue;
    /** Like `executeInGlobal`, with the properties of `bindings` as variables around `code`. */
    executeInGlobalWithBindings(code: string, bindings: Record<string, unknown>): CompletionValue;
    /** The environment of the global lexical scope of a global object. */
    asEnvironment(): Environment;
    /**
     * Returns `value`, a value of the debugger's realm, as a debuggee value of this object's
     * debugger, wrapped for the referent's compartment. A primitive `value` is returned unchanged.
     */
    makeDebuggeeValue(value: unknown): unknown;
    /** The referent itself, wrapped for the debugger's realm. */
    unsafeDereference(): object;
  }

  interface PromiseReaction {
    resolve?: Object;
    reject?: Object;
    result?: Object;
  }

  interface PropertyDescriptor {
    value?: unknown;
    writable?: boolean;
    get?: Object;
    set?: Object;
  }
}
