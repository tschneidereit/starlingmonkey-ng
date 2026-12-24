// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import type { DebugProtocol } from "@vscode/debugprotocol";
import { Breakpoints, type Location } from "./breakpoints";
import { CAPABILITIES } from "./capabilities";
import { completionContext, memberNames, scopeNames, targets } from "./completions";
import { INTERRUPTED, completionValue } from "./evaluation";
import { ExceptionBreakpoints, type Thrown } from "./exceptions";
import { SourceMaps } from "./source-maps";
import { Sources } from "./sources";
import { TIME_LIMIT, evaluateWithoutSideEffects, type Limited } from "./side-effects";
import { Stepper, type StepKind } from "./stepping";
import {
  References,
  describe,
  environmentWith,
  property,
  propertyKey,
  scopesOf,
  variablesOf,
} from "./values";
import { hook } from "./hooks";

/** Returned by a request handler that sent its own response. */
const RESPONDED = Symbol("responded");

/** The one thread the adapter reports. All content JavaScript runs on it. */
const THREAD_ID = 1;

/** The variable that holds the new value while `setExpression` assigns it. */
const ASSIGNED_VALUE = "__starlingDebuggerAssignedValue";

/** The requests that a client can still send after it detached with `disconnect`. */
const AFTER_DETACH = new Set(["disconnect", "terminate"]);

type Handler = (request: DebugProtocol.Request) => unknown;

/** The `launch` and `attach` arguments the adapter reads. */
interface LaunchArguments {
  stopOnEntry?: boolean;
  localRoot?: string;
  remoteRoot?: string;
  sourceMaps?: boolean;
}

function describeError(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

/** Returns the `arguments` of `request`. Throws if they are missing or not an object. */
function argumentsOf<T>(request: DebugProtocol.Request): T {
  const args: unknown = request.arguments;
  if (typeof args !== "object" || args === null) {
    throw new Error(`'${request.command}' needs arguments`);
  }
  return args as T;
}

/** Returns `value` if it is a string. Throws an error naming the argument `name` otherwise. */
function stringArgument(value: unknown, name: string): string {
  if (typeof value !== "string") {
    throw new Error(`'${name}' must be a string`);
  }
  return value;
}

/** Returns `value` if it is an integer. Throws an error naming the argument `name` otherwise. */
function integerArgument(value: unknown, name: string): number {
  if (!Number.isInteger(value)) {
    throw new Error(`'${name}' must be an integer`);
  }
  return value as number;
}

/** Returns `value` if it is an array, an empty array if it is missing, and throws otherwise. */
function arrayArgument<T>(value: unknown, name: string): T[] {
  if (value === undefined) {
    return [];
  }
  if (!Array.isArray(value)) {
    throw new Error(`'${name}' must be an array`);
  }
  return value as T[];
}

export class Adapter {
  private readonly handlers = new Map<string, Handler>();
  private readonly afterResponseActions: Array<() => void> = [];
  private initialized = false;
  private attached = false;
  private configured = false;
  private detached = false;
  readonly sources = new Sources();
  private readonly sourceMaps = new SourceMaps((message) => this.output("console", message));
  /** The DAP sources, as JSON, of the original sources that `loadedSource` events reported. */
  private readonly loadedOriginals = new Set<string>();
  private readonly breakpoints: Breakpoints;
  private readonly refs = new References();
  private readonly stepper: Stepper;
  private readonly exceptions: ExceptionBreakpoints;
  /** The frame the debuggee is paused in, while a pause is active. */
  pausedFrame: Debugger.Frame | undefined;
  /** The exception the debuggee is paused at, while an exception stop is active. */
  private pausedException: Thrown | undefined;
  /**
   * The number of request handlers and breakpoint conditions that are running. Content code they
   * call is evaluated for the client: its exceptions, breakpoints and `debugger` statements don't
   * stop.
   */
  private evaluating = 0;
  launchArguments: LaunchArguments = {};
  /** The global in which `evaluate` and `setVariable` run while nothing is paused. */
  private readonly contentGlobal: Debugger.Object;
  /**
   * The amounts by which the client's line and column numbers are below the adapter's line and
   * column numbers, which start at 1. `initialize` sets them.
   */
  private lineOffset = 0;
  private columnOffset = 0;
  /**
   * The frame and offset of the last stop that was not at a `debugger` statement. If a `debugger`
   * statement is at that position, it runs right after the stop ends and doesn't stop again.
   */
  private lastStop: { frame: Debugger.Frame; offset: number } | undefined;

  constructor(
    readonly dbg: Debugger,
    private readonly rawContentGlobal: object,
  ) {
    dbg.addAllGlobalsAsDebuggees();
    this.contentGlobal = dbg.addDebuggee(rawContentGlobal);
    dbg.onNewGlobalObject = (global) => {
      dbg.addDebuggee(global);
    };
    dbg.uncaughtExceptionHook = (error) => {
      this.output("important", `Debug adapter error: ${describeError(error)}\n`);
      return undefined;
    };

    this.on("initialize", (request) => {
      if (this.initialized) {
        throw new Error("The session is already initialized");
      }
      const args = argumentsOf<DebugProtocol.InitializeRequestArguments>(request);
      this.initialized = true;
      this.lineOffset = args.linesStartAt1 === false ? 1 : 0;
      this.columnOffset = args.columnsStartAt1 === false ? 1 : 0;
      return CAPABILITIES;
    });
    this.on("launch", (request) => this.attach(request));
    this.on("attach", (request) => this.attach(request));
    this.on("configurationDone", () => {
      if (this.configured) {
        throw new Error("The session is already configured");
      }
      this.configured = true;
      if (this.launchArguments.stopOnEntry) {
        this.stepper.stopInNextFrame("entry");
      }
      configured();
      return undefined;
    });
    this.on("threads", () => ({ threads: [{ id: THREAD_ID, name: "JavaScript" }] }));
    this.on("disconnect", (request) =>
      this.disconnect(request as DebugProtocol.DisconnectRequest),
    );
    this.on("terminate", () => {
      this.afterResponse(() => terminate());
      return undefined;
    });

    this.breakpoints = new Breakpoints(dbg, this.sources, this.sourceMaps, {
      stop: (frame, ids, reason) => this.stop(frame, reason, { hitBreakpointIds: ids }),
      passed: (frame) => this.stepper.stopIfPending(frame),
      isEvaluating: () => this.evaluating > 0,
      evaluate: (frame, code) => {
        this.evaluating++;
        try {
          return frame.eval(code);
        } finally {
          this.evaluating--;
        }
      },
      log: (frame, message) => this.outputAt(frame, "console", `${message}\n`),
      format: (value) =>
        typeof value === "string" ? value : describe(value, new References()).value,
    });
    for (const source of dbg.findSources()) {
      this.sources.add(source);
    }
    dbg.onNewScript = hook((script) => this.scriptLoaded(script));

    this.on("setBreakpoints", (request) => {
      const args = argumentsOf<DebugProtocol.SetBreakpointsArguments>(request);
      const requested = arrayArgument<DebugProtocol.SourceBreakpoint>(args.breakpoints, "breakpoints");
      const location = this.locationOf(args.source);
      if (typeof location === "string") {
        return { breakpoints: requested.map(() => ({ verified: false, message: location })) };
      }
      const breakpoints = this.breakpoints.set(
        location,
        requested.map((breakpoint) => ({
          ...breakpoint,
          line: this.lineFromClient(breakpoint?.line),
          column: this.columnFromClient(breakpoint?.column),
        })),
      );
      return { breakpoints: breakpoints.map((breakpoint) => this.breakpointToClient(breakpoint)) };
    });
    this.on("setFunctionBreakpoints", (request) => {
      const args = argumentsOf<DebugProtocol.SetFunctionBreakpointsArguments>(request);
      const requested = arrayArgument<DebugProtocol.FunctionBreakpoint>(args.breakpoints, "breakpoints");
      const breakpoints = this.breakpoints.setFunctions(
        requested.map((breakpoint) => (typeof breakpoint === "object" && breakpoint !== null ? breakpoint : { name: "" })),
      );
      return { breakpoints: breakpoints.map((breakpoint) => this.breakpointToClient(breakpoint)) };
    });
    this.on("breakpointLocations", (request) => {
      const args = argumentsOf<DebugProtocol.BreakpointLocationsArguments>(request);
      const location = this.locationOf(args.source);
      if (typeof location === "string") {
        return { breakpoints: [] };
      }
      const locations = this.breakpoints.locations(
        location,
        this.lineFromClient(args.line),
        args.endLine === undefined ? undefined : this.lineFromClient(args.endLine),
      );
      return {
        breakpoints: locations.map((found) => ({
          line: found.line - this.lineOffset,
          column: found.column === undefined ? undefined : found.column - this.columnOffset,
        })),
      };
    });
    this.on("continue", () => {
      if (this.pausedFrame !== undefined) {
        resume();
      }
      return { allThreadsContinued: true };
    });

    this.stepper = new Stepper(
      dbg,
      (frame, reason) => this.stop(frame, reason),
      (frame) => this.lineKey(frame),
      () => this.evaluating > 0,
    );
    this.exceptions = new ExceptionBreakpoints(
      dbg,
      () => this.evaluating > 0,
      (frame, thrown) => this.stopAtException(frame, thrown),
    );
    this.on("setExceptionBreakpoints", (request) => {
      const args = argumentsOf<DebugProtocol.SetExceptionBreakpointsArguments>(request);
      const filters = arrayArgument<unknown>(args.filters, "filters");
      this.exceptions.setFilters(filters.filter((filter): filter is string => typeof filter === "string"));
      return undefined;
    });
    this.on("exceptionInfo", () => this.exceptionInfo());
    dbg.onDebuggerStatement = hook((frame) => {
      if (this.pausedFrame !== undefined || this.evaluating > 0) {
        return undefined;
      }
      const last = this.lastStop;
      this.lastStop = undefined;
      if (last?.frame !== frame || last.offset !== frame.offset) {
        this.stop(frame, "debugger statement");
      }
      return undefined;
    });

    for (const kind of ["next", "stepIn", "stepOut"] as const) {
      this.on(kind, () => this.step(kind));
    }
    this.on("pause", () => {
      if (this.pausedFrame === undefined) {
        this.stepper.pause();
      }
      return undefined;
    });

    this.on("stackTrace", (request) => {
      const args = argumentsOf<DebugProtocol.StackTraceArguments>(request);
      const frames = this.frames();
      const start = Math.max(0, Math.trunc(Number(args.startFrame ?? 0)) || 0);
      const end = args.levels ? start + Math.max(0, Math.trunc(Number(args.levels)) || 0) : frames.length;
      return {
        stackFrames: frames.slice(start, end).map((frame, i) => this.dapFrame(frame, start + i)),
        totalFrames: frames.length,
      };
    });
    this.on("scopes", (request) => {
      const args = argumentsOf<DebugProtocol.ScopesArguments>(request);
      return { scopes: scopesOf(this.frame(integerArgument(args.frameId, "frameId")), this.refs) };
    });
    this.on("variables", (request) => {
      const args = argumentsOf<DebugProtocol.VariablesArguments>(request);
      const container = this.refs.get(args.variablesReference);
      if (container === undefined) {
        throw new Error("Unknown variables reference");
      }
      return { variables: variablesOf(this.dbg, container, this.refs, args) };
    });
    this.on("setVariable", (request) =>
      this.setVariable(argumentsOf<DebugProtocol.SetVariableArguments>(request)),
    );
    this.on("setExpression", (request) =>
      this.setExpression(argumentsOf<DebugProtocol.SetExpressionArguments>(request)),
    );
    this.on("evaluate", (request) => {
      const args = argumentsOf<DebugProtocol.EvaluateArguments>(request);
      const expression = stringArgument(args.expression, "expression");
      const frame = this.pausedFrame !== undefined ? this.frame(args.frameId) : undefined;
      const completion =
        args.context === "hover"
          ? this.limitedValue(
              evaluateWithoutSideEffects(this.dbg, expression, frame, this.rawContentGlobal),
            )
          : this.evaluateIn(frame, expression);
      const { value, type, variablesReference, indexedVariables, namedVariables } = describe(
        this.completionValue(completion),
        this.refs,
        args.context === "clipboard",
      );
      return { result: value, type, variablesReference, indexedVariables, namedVariables };
    });
    this.on("completions", (request) =>
      this.completions(argumentsOf<DebugProtocol.CompletionsArguments>(request)),
    );
    this.on("source", (request) => {
      const args = argumentsOf<DebugProtocol.SourceArguments>(request);
      const reference = args.source?.sourceReference ?? args.sourceReference;
      const referenced = this.sources.lookup(reference);
      if (referenced === undefined) {
        throw new Error(`Unknown source reference ${reference}`);
      }
      if ("source" in referenced) {
        return { content: referenced.source.text, mimeType: "text/javascript" };
      }
      const content = referenced.text();
      if (content === undefined) {
        throw new Error(
          `The source map of ${referenced.generated.url} doesn't contain the text of ${referenced.original}`,
        );
      }
      return { content, mimeType: "text/javascript" };
    });
    this.on("loadedSources", () => ({
      sources: this.sources
        .loaded()
        .flatMap((source) => [this.sources.dapSource(source), ...this.originalDapSources(source)]),
    }));
  }

  on(command: string, handler: Handler): void {
    this.handlers.set(command, handler);
  }

  /** Run `action` after the current request's response is sent. */
  afterResponse(action: () => void): void {
    this.afterResponseActions.push(action);
  }

  /**
   * Handle a client message. Messages other than requests are ignored. After the client detached
   * with `disconnect`, only `disconnect` and `terminate` requests succeed.
   */
  handle(message: unknown): void {
    if (typeof message !== "object" || message === null) {
      this.output("important", "Debug adapter error: a client message isn't a JSON object\n");
      return;
    }
    if ((message as DebugProtocol.ProtocolMessage).type !== "request") {
      return;
    }
    const request = message as DebugProtocol.Request;
    if (typeof request.command !== "string") {
      this.respondError(request, "A request needs a 'command'");
      return;
    }
    if (this.detached && !AFTER_DETACH.has(request.command)) {
      this.respondError(request, "The client disconnected");
      return;
    }
    const handler = this.handlers.get(request.command);
    if (handler === undefined) {
      this.respondError(request, `Unsupported request '${request.command}'`);
      return;
    }
    let body: unknown;
    this.evaluating++;
    try {
      body = handler(request);
    } catch (error) {
      this.afterResponseActions.length = 0;
      this.respondError(request, describeError(error));
      return;
    } finally {
      this.evaluating--;
    }
    if (body !== RESPONDED) {
      this.respond(request, body);
    }
    for (const action of this.afterResponseActions.splice(0)) {
      action();
    }
  }

  respond(request: DebugProtocol.Request, body?: unknown): void {
    send(
      JSON.stringify({
        type: "response",
        request_seq: request.seq,
        command: request.command,
        success: true,
        body,
      }),
    );
  }

  respondError(request: DebugProtocol.Request, message: string): void {
    send(
      JSON.stringify({
        type: "response",
        request_seq: request.seq,
        command: request.command,
        success: false,
        message,
      }),
    );
  }

  sendEvent(event: string, body?: unknown): void {
    send(JSON.stringify({ type: "event", event, body }));
  }

  output(category: string, output: string): void {
    this.sendEvent("output", { category, output });
  }

  /**
   * Send a console message as an `output` event, located at the position of the newest debuggee
   * frame if there is one. A non-empty `group` starts or ends a group of events.
   */
  consoleOutput(category: string, output: string, group: string): void {
    const frame = this.dbg.getNewestFrame();
    this.sendEvent("output", {
      category,
      output,
      group: group === "" ? undefined : group,
      ...(frame === null ? undefined : this.location(frame)),
    });
  }

  /** Send an `output` event located at the position of `frame`. */
  outputAt(frame: Debugger.Frame, category: string, output: string): void {
    this.sendEvent("output", { category, output, ...this.location(frame) });
  }

  /**
   * Pause in `frame` until the client resumes. Does nothing while already paused. If this code
   * cannot pause, sends a `console` output event instead.
   */
  stop(frame: Debugger.Frame, reason: string, extra: Record<string, unknown> = {}): void {
    if (this.pausedFrame !== undefined) {
      return;
    }
    if (!mayPause()) {
      this.output("console", `Skipped a stop (${reason}): this code cannot pause.\n`);
      return;
    }
    this.refs.clear();
    this.stepper.clear();
    this.lastStop = reason === "debugger statement" ? undefined : { frame, offset: frame.offset };
    this.pausedFrame = frame;
    this.sendEvent("stopped", { reason, threadId: THREAD_ID, allThreadsStopped: true, ...extra });
    try {
      pause();
    } finally {
      this.pausedFrame = undefined;
      this.refs.clear();
    }
  }

  private stopAtException(frame: Debugger.Frame, thrown: Thrown): void {
    const text = describe(thrown.value, this.refs).value;
    this.pausedException = thrown;
    try {
      this.stop(frame, "exception", {
        description: thrown.uncaught ? "Paused on uncaught exception" : "Paused on exception",
        text,
      });
    } finally {
      this.pausedException = undefined;
    }
  }

  /**
   * The `exceptionInfo` response for the exception the debuggee is paused at. The details of an
   * `Error` hold its message and its `stack` if that is a data property or has a built-in getter.
   */
  private exceptionInfo(): DebugProtocol.ExceptionInfoResponse["body"] {
    const thrown = this.pausedException;
    if (thrown === undefined) {
      throw new Error("The debuggee is not paused at an exception");
    }
    const value = thrown.value;
    const description = describe(value, this.refs).value;
    const exceptionId = value instanceof Debugger.Object ? value.class : typeof value;
    const details: DebugProtocol.ExceptionDetails = { typeName: exceptionId };
    if (value instanceof Debugger.Object && value.isError) {
      const message = value.getOwnPropertyDescriptor("message")?.value;
      details.message = typeof message === "string" ? message : undefined;
      details.stackTrace = errorStack(value);
    } else {
      details.message = description;
    }
    return {
      exceptionId,
      description,
      breakMode: thrown.uncaught ? "unhandled" : "always",
      details,
    };
  }

  private step(kind: StepKind): unknown {
    if (this.pausedFrame === undefined) {
      throw new Error("The debuggee is not paused");
    }
    this.stepper.start(kind, this.pausedFrame);
    resume();
    return undefined;
  }

  private scriptLoaded(script: Debugger.Script): void {
    // Code compiled by `Debugger.Frame.eval` and `executeInGlobal` is not reported as a loaded
    // source.
    if (script.source.introductionType === "debugger eval") {
      return;
    }
    if (this.sources.add(script.source)) {
      this.sendEvent("loadedSource", { reason: "new", source: this.sources.dapSource(script.source) });
    }
    for (const source of this.originalDapSources(script.source)) {
      const key = JSON.stringify(source);
      if (!this.loadedOriginals.has(key)) {
        this.loadedOriginals.add(key);
        this.sendEvent("loadedSource", { reason: "new", source });
      }
    }
    for (const breakpoint of this.breakpoints.scriptLoaded(script)) {
      this.sendEvent("breakpoint", { reason: "changed", breakpoint: this.breakpointToClient(breakpoint) });
    }
  }

  private attach(request: DebugProtocol.Request): unknown {
    if (this.attached) {
      throw new Error("The session is already launched or attached");
    }
    this.attached = true;
    const args: unknown = request.arguments;
    this.launchArguments = (typeof args === "object" && args !== null ? args : {}) as LaunchArguments;
    const { localRoot, remoteRoot } = this.launchArguments;
    this.sources.setRoots(
      typeof localRoot === "string" ? localRoot : undefined,
      typeof remoteRoot === "string" ? remoteRoot : undefined,
    );
    this.sourceMaps.setEnabled(this.launchArguments.sourceMaps !== false);
    this.afterResponse(() => this.sendEvent("initialized"));
    return undefined;
  }

  private disconnect(request: DebugProtocol.DisconnectRequest): unknown {
    if (request.arguments?.terminateDebuggee) {
      this.afterResponse(() => terminate());
      return undefined;
    }
    // A `disconnect` with `seq` 0 comes from a closed connection, so we don't respond to it.
    const result = request.seq === 0 ? RESPONDED : undefined;
    if (this.detached) {
      return result;
    }
    this.detached = true;
    this.breakpoints.clear();
    this.stepper.clear();
    this.exceptions.clear();
    this.dbg.onNewScript = undefined;
    this.dbg.onDebuggerStatement = undefined;
    this.dbg.onNewGlobalObject = undefined;
    this.dbg.removeAllDebuggees();
    configured();
    resume();
    this.afterResponse(() => detached());
    return result;
  }

  /**
   * The location that the DAP `source` names: its `sourceReference` if it is positive, and else
   * its `path`. Returns the reason as a string if it names neither.
   */
  private locationOf(source: unknown): Location | string {
    if (typeof source !== "object" || source === null) {
      throw new Error("'source' must be an object");
    }
    const { sourceReference, path } = source as DebugProtocol.Source;
    if (typeof sourceReference === "number" && sourceReference > 0) {
      return this.sources.lookup(sourceReference) === undefined
        ? `Unknown source reference ${sourceReference}`
        : { reference: sourceReference };
    }
    if (typeof path === "string") {
      return { path };
    }
    return "Breakpoints need a source path or a source reference";
  }

  /** The paused stack, innermost frame first. */
  private frames(): Debugger.Frame[] {
    if (this.pausedFrame === undefined) {
      throw new Error("The debuggee is not paused");
    }
    // Creating a `Debugger.Frame` for a frame that isn't observable walks the whole stack to make
    // it observable. An `onEnterFrame` hook makes every frame of the debuggees observable in one
    // walk, so `older` creates each frame without another walk.
    const onEnterFrame = this.dbg.onEnterFrame;
    this.dbg.onEnterFrame ??= () => undefined;
    try {
      const frames: Debugger.Frame[] = [];
      for (let frame: Debugger.Frame | null = this.pausedFrame; frame !== null; frame = frame.older) {
        frames.push(frame);
      }
      return frames;
    } finally {
      this.dbg.onEnterFrame = onEnterFrame;
    }
  }

  /** The paused frame with DAP id `frameId`, or the innermost one without an id. */
  private frame(frameId: number | undefined): Debugger.Frame {
    const frame = this.frames()[(frameId ?? 1) - 1];
    if (frame === undefined) {
      throw new Error(`Unknown frame ${frameId}`);
    }
    return frame;
  }

  private dapFrame(frame: Debugger.Frame, index: number): DebugProtocol.StackFrame {
    const id = index + 1;
    const name =
      frame.callee !== null
        ? (frame.callee.name ?? frame.callee.displayName ?? "(anonymous)")
        : `(${frame.type})`;
    return { id, name, line: 0, column: 0, ...this.location(frame) };
  }

  /**
   * The client's source, line and column of the position of `frame`, if it runs a script. A
   * position that the script's source map maps is reported at its original position.
   */
  private location(
    frame: Debugger.Frame,
  ): { source: DebugProtocol.Source; line: number; column: number } | undefined {
    if (frame.script === null) {
      return undefined;
    }
    const generated = frame.script.source;
    const position = frame.script.getOffsetMetadata(frame.offset);
    const original = this.sourceMaps.original(generated, position.lineNumber, position.columnNumber);
    if (original !== undefined) {
      return {
        source: this.sources.originalDapSource(generated, original.source, () =>
          this.sourceMaps.originalText(generated, original.source),
        ),
        line: original.line - this.lineOffset,
        column: original.column - this.columnOffset,
      };
    }
    return {
      source: this.sources.dapSource(generated),
      line: position.lineNumber - this.lineOffset,
      column: position.columnNumber - this.columnOffset,
    };
  }

  /**
   * The key of the line `frame` is on, for stepping: the original source and line in a script
   * with a source map, and the URL and line in other scripts. A position that a source map
   * doesn't map has no key.
   */
  private lineKey(frame: Debugger.Frame): string | undefined {
    const script = frame.script;
    if (script === null) {
      return undefined;
    }
    const { lineNumber, columnNumber } = script.getOffsetMetadata(frame.offset);
    if (this.sourceMaps.map(script.source) === undefined) {
      return `${script.url}:${lineNumber}`;
    }
    const original = this.sourceMaps.original(script.source, lineNumber, columnNumber);
    return original === undefined ? undefined : `${original.source}:${original.line}`;
  }

  /** The DAP sources of the original sources of `source`'s source map. */
  private originalDapSources(source: Debugger.Source): DebugProtocol.Source[] {
    return this.sourceMaps
      .originalSources(source)
      .map((original) =>
        this.sources.originalDapSource(source, original, () =>
          this.sourceMaps.originalText(source, original),
        ),
      );
  }

  /** The adapter's line for the client's `line`, or `NaN` if `line` is not a number. */
  private lineFromClient(line: unknown): number {
    return typeof line === "number" ? line + this.lineOffset : NaN;
  }

  private columnFromClient(column: unknown): number | undefined {
    return typeof column === "number" ? column + this.columnOffset : undefined;
  }

  private breakpointToClient(breakpoint: DebugProtocol.Breakpoint): DebugProtocol.Breakpoint {
    return {
      ...breakpoint,
      line: breakpoint.line === undefined ? undefined : breakpoint.line - this.lineOffset,
      column: breakpoint.column === undefined ? undefined : breakpoint.column - this.columnOffset,
    };
  }

  /**
   * Returns the value of `completion`. Throws an `Error` if the evaluation threw or was
   * interrupted.
   */
  private completionValue(completion: CompletionValue): unknown {
    return completionValue(completion, (thrown) => describe(thrown, this.refs).value);
  }

  /**
   * Returns the completion of a limited evaluation. Throws an `Error` that explains why it ended if
   * it was terminated or interrupted.
   */
  private limitedValue({ completion, ended }: Limited): CompletionValue {
    if (completion !== null) {
      return completion;
    }
    switch (ended) {
      case "side effect":
        throw new Error("Evaluation stopped at a possible side effect");
      case "time limit":
        throw new Error(`Evaluation stopped at its time limit of ${TIME_LIMIT} ms`);
      default:
        throw new Error(INTERRUPTED);
    }
  }

  /** Evaluate `code` in `frame`, or in the content global without a frame. */
  private evaluateIn(frame: Debugger.Frame | undefined, code: string): CompletionValue {
    return frame !== undefined ? frame.eval(code) : this.contentGlobal.executeInGlobal(code);
  }

  /**
   * Set a variable of a scope, or a property of an object. A property is named as its variable is:
   * by its string key or by the text of its symbol key. The rows that show internal state, such as
   * `[[Prototype]]`, private fields and the properties of proxies can't be set. Fails if the
   * object rejects the new value, as a frozen object or an accessor without a setter does.
   */
  private setVariable(args: DebugProtocol.SetVariableArguments): DebugProtocol.SetVariableResponse["body"] {
    const name = stringArgument(args.name, "name");
    const code = stringArgument(args.value, "value");
    const container = this.refs.get(args.variablesReference);
    if (container === undefined) {
      throw new Error("Unknown variables reference");
    }
    if (container.kind === "getter") {
      throw new Error("The value a getter returned cannot be set");
    }
    if (container.kind === "entries" || container.kind === "entry") {
      throw new Error("Entries cannot be set");
    }
    const frame =
      container.kind === "scope"
        ? container.frame
        : this.pausedFrame !== undefined
          ? this.frame(undefined)
          : undefined;
    if (container.kind === "object") {
      const object = container.object;
      if (object.isProxy) {
        throw new Error("The properties of a proxy cannot be set");
      }
      const found = propertyKey(object, name);
      if (found === undefined) {
        throw new Error(`'${name}' is not a property of the object`);
      }
      if (found.isPrivate) {
        throw new Error("Private fields cannot be set");
      }
      const value = this.completionValue(this.evaluateIn(frame, code));
      if (this.completionValue(object.setProperty(found.key, value)) !== true) {
        throw new Error(`The property '${name}' cannot be set`);
      }
      const { value: shown, type, variablesReference } = property(object, found.key, this.refs);
      return { value: shown, type, variablesReference };
    }
    const env = environmentWith(container.envs, name);
    if (env === undefined) {
      throw new Error(`No variable named '${name}'`);
    }
    const value = this.completionValue(this.evaluateIn(frame, code));
    env.setVariable(name, value);
    const { value: shown, type, variablesReference } = describe(env.getVariable(name), this.refs);
    return { value: shown, type, variablesReference };
  }

  /**
   * Assign the value of `args.value` to `args.expression`, both evaluated in the paused frame
   * with `args.frameId` or in the content global. Fails if the expression isn't a valid target of
   * an assignment.
   */
  private setExpression(
    args: DebugProtocol.SetExpressionArguments,
  ): DebugProtocol.SetExpressionResponse["body"] {
    const expression = stringArgument(args.expression, "expression");
    const code = stringArgument(args.value, "value");
    try {
      Reflect.parse(`(${expression}\n) = 0`);
    } catch (error) {
      throw new Error(`'${expression}' cannot be assigned to: ${describeError(error)}`);
    }
    const frame = this.pausedFrame !== undefined ? this.frame(args.frameId) : undefined;
    const value = this.completionValue(this.evaluateIn(frame, code));
    const assignment = `(${expression}\n) = ${ASSIGNED_VALUE}`;
    const bindings = { [ASSIGNED_VALUE]: value };
    const assigned = this.completionValue(
      frame !== undefined
        ? frame.evalWithBindings(assignment, bindings)
        : this.contentGlobal.executeInGlobalWithBindings(assignment, bindings),
    );
    const { value: shown, type, variablesReference, indexedVariables, namedVariables } = describe(
      assigned,
      this.refs,
    );
    return { value: shown, type, variablesReference, indexedVariables, namedVariables };
  }

  /**
   * The completions of the identifier before the cursor: the properties of the object before a
   * `.`, which is evaluated without side effects, or the variables in scope of the paused frame
   * with `args.frameId`, or of the content global.
   */
  private completions(
    args: DebugProtocol.CompletionsArguments,
  ): DebugProtocol.CompletionsResponse["body"] {
    const text = stringArgument(args.text, "text");
    const lines = text.split("\n");
    const line = lines[args.line === undefined ? lines.length - 1 : args.line - 1 + this.lineOffset];
    const context =
      line === undefined
        ? undefined
        : completionContext(line, integerArgument(args.column, "column") - 1 + this.columnOffset);
    if (context === undefined) {
      return { targets: [] };
    }
    const frame = this.pausedFrame !== undefined ? this.frame(args.frameId) : undefined;
    let found: DebugProtocol.CompletionItem[];
    if (context.object !== undefined) {
      const { completion } = evaluateWithoutSideEffects(
        this.dbg,
        `Object(${context.object})`,
        frame,
        this.rawContentGlobal,
      );
      const object = completion !== null && "return" in completion ? completion.return : undefined;
      found =
        object instanceof Debugger.Object ? targets(memberNames(object), context.word, "property") : [];
    } else {
      const names =
        frame !== undefined
          ? scopeNames(frame.environment)
          : scopeNames(this.contentGlobal.asEnvironment());
      found = targets(names, context.word, "variable");
    }
    const start = context.start + 1 - this.columnOffset;
    return { targets: found.map((target) => ({ ...target, start, length: context.word.length })) };
  }
}

/**
 * The `stack` of the error `error`: the value of an own or inherited data property, or what a
 * built-in getter returns. Returns `undefined` for a getter that is debuggee code, which isn't
 * called, and for a value that isn't a string.
 */
function errorStack(error: Debugger.Object): string | undefined {
  for (let object: Debugger.Object | null = error; object !== null; object = object.proto) {
    const descriptor = object.getOwnPropertyDescriptor("stack");
    if (descriptor === undefined) {
      continue;
    }
    let stack = descriptor.value;
    if (descriptor.get !== undefined && descriptor.get.script === undefined) {
      const completion = descriptor.get.call(error);
      stack = completion !== null && "return" in completion ? completion.return : undefined;
    }
    return typeof stack === "string" ? stack : undefined;
  }
  return undefined;
}
