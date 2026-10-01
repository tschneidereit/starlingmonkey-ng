// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import type { DebugProtocol } from "@vscode/debugprotocol";
import { hook } from "./hooks";

/** The exception filters that `setExceptionBreakpoints` accepts. */
export const EXCEPTION_FILTERS: DebugProtocol.ExceptionBreakpointsFilter[] = [
  {
    filter: "all",
    label: "All Exceptions",
    description: "Stop where any exception is thrown.",
    default: false,
  },
  {
    filter: "uncaught",
    label: "Uncaught Exceptions",
    description:
      "Stop where an exception is thrown that no try block or rejection handler is expected to catch.",
    default: false,
  },
];

/** The maximum number of promise reactions searched for a handler of one exception. */
const MAX_HANDLER_SEARCH = 1000;

/** An exception the debuggee stopped at. */
export interface Thrown {
  value: unknown;
  /** Whether no handler was found for the exception when it stopped. */
  uncaught: boolean;
}

/** An exception that unwound to `frame`, and whether it stopped. */
interface Unwinding {
  value: unknown;
  frame: Debugger.Frame;
  caller: Debugger.Frame | null;
  /** The offset of `frame` at which the exception was first seen in `frame`. */
  origin: number;
  stopped: boolean;
}

/**
 * Stops at thrown exceptions, as selected by the filters of `setExceptionBreakpoints`.
 *
 * With the `all` filter, an exception stops in the frame that throws it. With the `uncaught`
 * filter, it stops in the first frame it unwinds to from which no handler is found (see
 * `isCaught`). An exception stops at most once while it propagates: from a frame to its caller,
 * through a `finally` block, and from an async function to the frames that await its promise. A
 * value thrown again at the same position of a frame stops again.
 *
 * Exceptions in code that `isEvaluating` reports, and in code compiled by `Debugger.Frame.eval`
 * and `executeInGlobal`, don't stop. SpiderMonkey doesn't report exceptions for running out of
 * stack ("too much recursion") or memory, so these don't stop either.
 */
export class ExceptionBreakpoints {
  private all = false;
  private uncaught = false;
  private unwinding: Unwinding | undefined;
  /** The frames that await a promise that an exception rejects, with that exception. */
  private awaiting = new WeakMap<Debugger.Frame, Unwinding>();

  constructor(
    private readonly dbg: Debugger,
    private readonly isEvaluating: () => boolean,
    private readonly onThrow: (frame: Debugger.Frame, thrown: Thrown) => void,
  ) {}

  /** Replace the filters. Unknown filters are ignored. */
  setFilters(filters: string[]): void {
    this.all = filters.includes("all");
    this.uncaught = filters.includes("uncaught");
    this.unwinding = undefined;
    this.awaiting = new WeakMap();
    this.dbg.onExceptionUnwind =
      this.all || this.uncaught ? hook((frame, value) => this.unwound(frame, value)) : undefined;
  }

  clear(): void {
    this.setFilters([]);
  }

  private unwound(frame: Debugger.Frame, value: unknown): ResumptionValue {
    if (this.isEvaluating() || frame.script?.source.introductionType === "debugger eval") {
      return undefined;
    }
    const previous = this.unwinding;
    const awaited = this.awaiting.get(frame);
    this.awaiting.delete(frame);
    let continuing: Unwinding | undefined;
    if (
      previous !== undefined &&
      previous.value === value &&
      (frame === previous.caller || (frame === previous.frame && frame.offset !== previous.origin))
    ) {
      continuing = previous;
    } else if (awaited?.value === value) {
      continuing = awaited;
    }
    const unwinding: Unwinding = {
      value,
      frame,
      caller: frame.older,
      origin: continuing?.frame === frame ? continuing.origin : frame.offset,
      stopped: continuing?.stopped ?? false,
    };
    this.unwinding = unwinding;
    if (unwinding.stopped) {
      return undefined;
    }
    const { caught, awaiting } = isCaught(frame);
    for (const awaitingFrame of awaiting) {
      this.awaiting.set(awaitingFrame, unwinding);
    }
    if ((this.all && continuing === undefined) || (this.uncaught && !caught)) {
      unwinding.stopped = true;
      this.onThrow(frame, { value, uncaught: !caught });
    }
    return undefined;
  }
}

/**
 * Whether a handler is expected to catch an exception that unwinds to `frame`, and the frames
 * that await a promise the exception rejects, as far as the search went.
 *
 * A frame handles the exception if its position is inside a `try` block with a `catch` clause
 * (see `inCatchScope`). Otherwise it propagates to the caller. An async function or async
 * generator turns the exception into a rejection of its promise, which propagates through the
 * promise's reactions:
 *
 * - An `await` resumes its frame with the exception, which is searched like `frame`.
 * - A rejection handler that is debuggee code handles it, and so does a built-in one, such as the
 *   element functions of `Promise.allSettled`, except in the cases below.
 * - A reaction without a rejection handler, such as `then(f)`, passes it to the promise `then`
 *   returned, and so do `finally` and a promise that was resolved to the rejected one.
 * - A promise's `reject` function as the rejection handler, as `Promise.all` and `Promise.race`
 *   attach, passes it to the promise `then` returned if that promise has reactions, and handles
 *   it otherwise. This makes `then(resolve, reject)` with the functions of another promise
 *   handle it.
 * - A built-in rejection handler without a promise to pass it to doesn't handle it. SpiderMonkey
 *   attaches such handlers for the top-level `await`s of modules and to the promises of modules
 *   with top-level `await`.
 *
 * A promise without reactions passes it to the code that called the async function (see
 * `callSite`): calls chained to the call can handle it, and it is unhandled if the call is an
 * expression statement. Otherwise the caller's frame is searched. A function without a caller,
 * such as a `then` callback, handles it if it is written as an argument of a `then`, `catch` or
 * `finally` call whose chained calls handle it (see `callbackHandled`).
 *
 * The search gives up after `MAX_HANDLER_SEARCH` promise reactions, and reports the exception as
 * caught.
 */
function isCaught(frame: Debugger.Frame): { caught: boolean; awaiting: Debugger.Frame[] } {
  const awaiting: Debugger.Frame[] = [];
  const pending: Array<Debugger.Frame | Debugger.Object> = [frame];
  const seen = new Set<Debugger.Frame | Debugger.Object>();
  let budget = MAX_HANDLER_SEARCH;
  while (pending.length > 0) {
    const next = pending.pop()!;
    if (seen.has(next)) {
      continue;
    }
    seen.add(next);
    if (next instanceof Debugger.Frame) {
      if (frameHandles(next, pending)) {
        return { caught: true, awaiting };
      }
      continue;
    }
    for (const reaction of next.getPromiseReactions()) {
      if (--budget < 0) {
        return { caught: true, awaiting };
      }
      if (reaction instanceof Debugger.Frame) {
        awaiting.push(reaction);
        pending.push(reaction);
      } else if (reaction instanceof Debugger.Object) {
        pending.push(reaction);
      } else {
        const outcome = reactionOutcome(reaction);
        if (outcome === "handled") {
          return { caught: true, awaiting };
        }
        if (outcome !== undefined) {
          pending.push(outcome);
        }
      }
    }
  }
  return { caught: false, awaiting };
}

/**
 * Searches `frame` and its callers for a handler, as `isCaught` describes. Returns `true` if one
 * handles the exception, and `false` after adding a promise with reactions to `pending`, at a call
 * that discards the promise of an async function, or at the oldest frame.
 */
function frameHandles(
  frame: Debugger.Frame,
  pending: Array<Debugger.Frame | Debugger.Object>,
): boolean {
  for (let current: Debugger.Frame | null = frame; current !== null; current = current.older) {
    if (inCatchScope(current)) {
      return true;
    }
    const promise = current.asyncPromise;
    if (promise && promise.getPromiseReactions().length > 0) {
      pending.push(promise);
      return false;
    }
    const caller = current.older;
    if (caller === null) {
      return callbackHandled(current);
    }
    if (promise) {
      const outcome = callSite(caller);
      if (outcome !== "unknown") {
        return outcome === "handled";
      }
    }
  }
  return false;
}

/**
 * Returns `"handled"` if the rejection handler of `reaction` handles a rejection, the promise to
 * which it passes the rejection, or `undefined` if it does neither.
 */
function reactionOutcome(reaction: Debugger.PromiseReaction): "handled" | Debugger.Object | undefined {
  const { reject, result } = reaction;
  if (reject === undefined) {
    return result;
  }
  if (reject.script !== undefined) {
    return "handled";
  }
  if (result === undefined) {
    return undefined;
  }
  // SpiderMonkey's `finally` passes the rejection on with a self-hosted function of this name.
  if (reject.displayName === "Promise_finally/catchFinally") {
    return result;
  }
  // SpiderMonkey names the resolving functions of a promise "", and leaves the element functions
  // of `Promise.allSettled` and `Promise.any` unnamed.
  if (reject.name === "") {
    return result.getPromiseReactions().length > 0 ? result : "handled";
  }
  return "handled";
}

/** The syntax node types of functions. */
const FUNCTION_TYPES = new Set(["FunctionDeclaration", "FunctionExpression", "ArrowFunctionExpression"]);

/** The syntax trees of parsed sources, and `null` for sources that don't parse. */
const syntaxTrees = new WeakMap<Debugger.Source, SyntaxNode | null>();

/**
 * Whether the position of `frame` is inside a `try` block with a `catch` clause. SpiderMonkey
 * compiles the body of an async function and of a module with top-level `await` into a `try`
 * block as well, so for those frames, the source is parsed to find the `try` blocks written in the
 * frame's function. If the source doesn't parse, the position counts as caught.
 */
function inCatchScope(frame: Debugger.Frame): boolean {
  const script = frame.script;
  if (script === null || !script.isInCatchScope(frame.offset)) {
    return false;
  }
  if (frame.asyncPromise === undefined && frame.type !== "module") {
    return true;
  }
  const path = pathAt(frame);
  return path === undefined || hasCatchingTry(path);
}

/**
 * The syntax nodes that contain the position of `frame`, outermost first, or `undefined` if the
 * frame's source doesn't parse.
 */
function pathAt(frame: Debugger.Frame): SyntaxNode[] | undefined {
  const script = frame.script!;
  const tree = syntaxTree(script.source);
  if (tree === null) {
    return undefined;
  }
  const { lineNumber: line, columnNumber: column } = script.getOffsetMetadata(frame.offset);
  return nodesAt(tree, { line, column });
}

function syntaxTree(source: Debugger.Source): SyntaxNode | null {
  let tree = syntaxTrees.get(source);
  if (tree === undefined) {
    tree = parseEither(source.text);
    syntaxTrees.set(source, tree);
  }
  return tree;
}

/** Parses `text` as a module, or else as a script. Returns `null` if it parses as neither. */
function parseEither(text: string): SyntaxNode | null {
  for (const target of ["module", "script"] as const) {
    try {
      return Reflect.parse(text, { target });
    } catch {
      // The other target is tried next.
    }
  }
  return null;
}

/** Returns the nodes of `tree` that contain `at`, outermost first. */
function nodesAt(tree: SyntaxNode, at: SourcePosition): SyntaxNode[] {
  const path: SyntaxNode[] = [];
  let node: SyntaxNode | undefined = tree;
  while (node !== undefined) {
    path.push(node);
    node = childAt(node, at);
  }
  return path;
}

/** Returns the child node of `node` that contains `at`, if there is one. */
function childAt(node: SyntaxNode, at: SourcePosition): SyntaxNode | undefined {
  for (const key of Object.keys(node)) {
    if (key === "loc") {
      continue;
    }
    for (const value of [node[key]].flat()) {
      if (isNode(value) && value.loc && contains(value.loc, at)) {
        return value;
      }
    }
  }
  return undefined;
}

function isNode(value: unknown): value is SyntaxNode {
  return typeof value === "object" && value !== null && typeof (value as SyntaxNode).type === "string";
}

/**
 * Whether the last node of `path` is inside the block of a `try` statement with a `catch` clause,
 * within the innermost function of `path`, or at the top level if no function contains it.
 */
function hasCatchingTry(path: SyntaxNode[]): boolean {
  for (let index = path.length - 2; index >= 0; index--) {
    const node = path[index];
    if (FUNCTION_TYPES.has(node.type)) {
      return false;
    }
    if (node.type === "TryStatement" && node.handler && path[index + 1] === node.block) {
      return true;
    }
  }
  return false;
}

/**
 * How the code around the call at the position of `caller` treats the promise that the call
 * returns (see `chainOutcome`). Returns `"unknown"` if the caller's source doesn't parse.
 */
function callSite(caller: Debugger.Frame): ChainOutcome {
  if (caller.script === null) {
    return "unknown";
  }
  const path = pathAt(caller);
  if (path === undefined) {
    return "unknown";
  }
  for (let index = path.length - 1; index >= 0; index--) {
    if (path[index].type === "CallExpression") {
      return chainOutcome(path, index);
    }
  }
  return "unknown";
}

/**
 * Whether the function of `frame`, which has no caller, is written as an argument of a `then`,
 * `catch` or `finally` call, and the promise that call returns is handled by the calls chained to
 * it (see `chainOutcome`).
 */
function callbackHandled(frame: Debugger.Frame): boolean {
  const script = frame.script;
  if (script === null || frame.callee === null) {
    return false;
  }
  const tree = syntaxTree(script.source);
  if (tree === null) {
    return false;
  }
  const path = nodesAt(tree, { line: script.startLine, column: script.startColumn });
  for (let index = path.length - 1; index >= 1; index--) {
    if (!FUNCTION_TYPES.has(path[index].type)) {
      continue;
    }
    const call = path[index - 1];
    const method = call.type === "CallExpression" ? methodName(call.callee) : undefined;
    const isArgument = (call.arguments as unknown[] | undefined)?.includes(path[index]);
    return (
      isArgument === true &&
      (method === "then" || method === "catch" || method === "finally") &&
      chainOutcome(path, index - 1) === "handled"
    );
  }
  return false;
}

/**
 * How the code around a call treats the promise that the call returns: `"handled"` if a `catch`
 * call, or a `then` call with two arguments, is chained to it after any `then` calls with one
 * argument and `finally` calls, or if the chain is awaited inside a `try` block with a `catch`
 * clause. `"discarded"` if the chain is an expression statement, and `"unknown"` otherwise.
 */
type ChainOutcome = "handled" | "discarded" | "unknown";

/** The `ChainOutcome` of the call `path[index]`. */
function chainOutcome(path: SyntaxNode[], index: number): ChainOutcome {
  let call = index;
  while (call >= 2) {
    const member = path[call - 1];
    const outer = path[call - 2];
    if (member.object !== path[call] || outer.type !== "CallExpression" || outer.callee !== member) {
      break;
    }
    const method = methodName(member);
    const argumentCount = (outer.arguments as unknown[]).length;
    if (method === "catch" || (method === "then" && argumentCount >= 2)) {
      return "handled";
    }
    if (method !== "then" && method !== "finally") {
      return "unknown";
    }
    call -= 2;
  }
  const parent = path[call - 1];
  // `Reflect.parse` represents `await` as a unary operator.
  if (parent?.type === "UnaryExpression" && parent.operator === "await") {
    return hasCatchingTry(path.slice(0, call)) ? "handled" : "unknown";
  }
  return parent?.type === "ExpressionStatement" ? "discarded" : "unknown";
}

/** The property name of the member expression `node`, if it is one with a name. */
function methodName(node: unknown): string | undefined {
  if (!isNode(node) || node.type !== "MemberExpression" || node.computed) {
    return undefined;
  }
  const property = node.property as SyntaxNode;
  return typeof property.name === "string" ? property.name : undefined;
}

function contains(range: { start: SourcePosition; end: SourcePosition }, at: SourcePosition): boolean {
  return compare(range.start, at) <= 0 && compare(at, range.end) < 0;
}

function compare(a: SourcePosition, b: SourcePosition): number {
  return a.line - b.line || a.column - b.column;
}
