// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import type { DebugProtocol } from "@vscode/debugprotocol";
import { conditionHit, interpolate } from "./evaluation";
import type { SourceMaps } from "./source-maps";
import { isIntroduced, type Sources } from "./sources";
import { hook } from "./hooks";

/** How many lines past the requested one a line breakpoint may move to find code. */
const MAX_LINE_SLIDE = 20;

/**
 * Where the client sets line breakpoints: a path or a URL, as in `source.path`, or a reference
 * that the adapter handed out, as in `source.sourceReference`.
 */
export type Location = { path: string } | { reference: number };

/**
 * A script in which breakpoints of a location are set, and the original source that the location
 * names if the script's source map maps it from that source.
 */
interface Target {
  script: Debugger.Script;
  original: string | undefined;
}

/** A breakpoint position of a script, at `line` and `column` of the client's file. */
interface Candidate {
  script: Debugger.Script;
  position: Debugger.BreakpointPosition;
  line: number;
  column: number;
}

/** The properties of a requested line or function breakpoint. */
interface Requested {
  line: number;
  column: number | undefined;
  functionName: string | undefined;
  condition: string | undefined;
  hitCondition: string | undefined;
  logMessage: string | undefined;
}

interface Entry {
  id: number;
  /** The requested properties as JSON, which identify the breakpoint when it is set again. */
  identity: string;
  /** The requested line of a line breakpoint, and 0 for a function breakpoint. */
  line: number;
  column: number | undefined;
  /** The name of the functions at whose start a function breakpoint is set. */
  functionName: string | undefined;
  /** An expression that must be truthy for the breakpoint to count a hit. */
  condition: string | undefined;
  /** Whether the breakpoint triggers at a given hit count, if it has a hit condition. */
  hitCondition: ((hits: number) => boolean) | undefined;
  /** The message of a logpoint, with expressions in braces. */
  logMessage: string | undefined;
  /** The number of hits counted so far. */
  hits: number;
  /** Why the breakpoint can't be set, if its arguments are invalid. */
  invalid: string | undefined;
  /**
   * The position the breakpoint is set at, once it is set in a script, and the source of a
   * function breakpoint's position.
   */
  bound: { line: number; column: number; source?: DebugProtocol.Source } | undefined;
  /** The sites the breakpoint is set at. */
  sites: Set<Site>;
}

/**
 * A position in the scripts of one file, or of one source compiled from a string at runtime, with
 * the handler that is set there. Every breakpoint bound to the position shares the handler, so
 * that one execution of the position stops once.
 */
interface Site {
  key: string;
  handler: Debugger.BreakpointHandler;
  entries: Set<Entry>;
  /** The scripts the handler is set in. */
  scripts: Set<Debugger.Script>;
}

/** How the adapter acts on breakpoint hits. */
export interface BreakpointActions {
  /** Stop in `frame` for the breakpoints with `ids`. */
  stop(frame: Debugger.Frame, ids: number[], reason: "breakpoint" | "function breakpoint"): void;
  /** Called when execution reached breakpoints in `frame` and none of them stopped. */
  passed(frame: Debugger.Frame): void;
  /** Whether code is being evaluated for the client, or for a condition or a logpoint. */
  isEvaluating(): boolean;
  /** Evaluate a condition or a logpoint expression in `frame`. */
  evaluate(frame: Debugger.Frame, code: string): CompletionValue;
  /** Report the message of a logpoint in `frame`, or the failure of a condition. */
  log(frame: Debugger.Frame, message: string): void;
  /** Returns the text a logpoint shows for `value`. */
  format(value: unknown): string;
}

/**
 * Line breakpoints, keyed by location, and function breakpoints.
 *
 * A line breakpoint of a path is set in every loaded script of its file, including the scripts
 * compiled from that file by each global, and in each script of that file that loads later. Code
 * that `eval` or `new Function` compiles from a string in that file doesn't belong to the file. A
 * path that names an original source of a script's source map gets its breakpoints in that
 * script, at the positions that map to the breakpoint's line. A URL that isn't a path, such as
 * `webpack:///src/app.ts`, names the original source with that URL. A source reference names
 * one loaded source, or an original source of the scripts with the URL of the generated source.
 * Lines and columns are 1-based.
 *
 * A function breakpoint is set at the first breakpoint position of every loaded function whose
 * name is its name, and of each such function that loads later.
 *
 * Setting the breakpoints of a location again keeps the id and the hit count of each breakpoint
 * whose properties didn't change.
 *
 * When execution reaches a breakpoint, the breakpoint counts a hit if it has no condition or its
 * condition evaluates to a truthy value. A condition that throws or is interrupted doesn't count a
 * hit, and its error is logged. A counted hit triggers the breakpoint unless its hit condition
 * rejects the count. A triggered logpoint logs its message, and any other triggered breakpoint
 * stops. Breakpoints reached while code is evaluated for the client, a condition or a logpoint
 * expression are ignored.
 */
export class Breakpoints {
  private nextId = 1;
  private readonly byLocation = new Map<string, { location: Location; entries: Entry[] }>();
  private functionEntries: Entry[] = [];
  private readonly sites = new Map<string, Site>();
  /** The ids of sources compiled from a string at runtime, for the keys of their sites. */
  private readonly sourceIds = new WeakMap<Debugger.Source, number>();
  private nextSourceId = 1;

  constructor(
    private readonly dbg: Debugger,
    private readonly sources: Sources,
    private readonly sourceMaps: SourceMaps,
    private readonly actions: BreakpointActions,
  ) {}

  /**
   * Replace the line breakpoints of `location`, and set each one in the loaded scripts of that
   * location if they have code at or after its line.
   */
  set(location: Location, requested: DebugProtocol.SourceBreakpoint[]): DebugProtocol.Breakpoint[] {
    const key = "path" in location ? `path:${location.path}` : `reference:${location.reference}`;
    const entries = this.replace(
      this.byLocation.get(key)?.entries ?? [],
      requested.map((breakpoint) => ({
        line: breakpoint.line,
        column: breakpoint.column,
        functionName: undefined,
        condition: nonEmpty(breakpoint.condition),
        hitCondition: nonEmpty(breakpoint.hitCondition),
        logMessage: nonEmpty(breakpoint.logMessage),
      })),
    );
    if (entries.length === 0) {
      this.byLocation.delete(key);
      if ("path" in location) {
        this.sources.removeClientPath(location.path);
      }
      return [];
    }
    this.byLocation.set(key, { location, entries });
    if ("path" in location) {
      this.sources.addClientPath(location.path);
    }
    const targets = this.targetsFor(location);
    for (const entry of entries) {
      this.bind(entry, targets);
    }
    return entries.map((entry) => toDap(entry));
  }

  /** Replace the function breakpoints, and set each one in the loaded functions of its name. */
  setFunctions(requested: DebugProtocol.FunctionBreakpoint[]): DebugProtocol.Breakpoint[] {
    this.functionEntries = this.replace(
      this.functionEntries,
      requested.map((breakpoint) => ({
        line: 0,
        column: undefined,
        functionName: typeof breakpoint.name === "string" ? breakpoint.name.trim() : "",
        condition: nonEmpty(breakpoint.condition),
        hitCondition: nonEmpty(breakpoint.hitCondition),
        logMessage: undefined,
      })),
    );
    if (this.functionEntries.some((entry) => entry.bound === undefined)) {
      const scripts = this.dbg
        .findScripts()
        .filter((script) => script.source.introductionType !== "debugger eval");
      for (const entry of this.functionEntries) {
        this.bindFunction(entry, scripts);
      }
    }
    return this.functionEntries.map((entry) => toDap(entry));
  }

  /**
   * Set the breakpoints of the locations that `script` belongs to, in the scripts of the file of
   * `script` in its global, and set the function breakpoints in the functions of `script`.
   * Returns the breakpoints that were not set in any script before.
   */
  scriptLoaded(script: Debugger.Script): DebugProtocol.Breakpoint[] {
    const changed: DebugProtocol.Breakpoint[] = [];
    let scripts: Debugger.Script[] | undefined;
    const sameFile = () => (scripts ??= this.scriptsOf(script.url, script.global));
    for (const { location, entries } of this.byLocation.values()) {
      const targets = this.loadedTargets(location, script, sameFile);
      if (targets.length === 0) {
        continue;
      }
      for (const entry of entries) {
        const wasBound = entry.bound !== undefined;
        if (this.bind(entry, targets) && !wasBound) {
          changed.push(toDap(entry));
        }
      }
    }
    if (this.functionEntries.length > 0) {
      const functions = withChildScripts(script);
      for (const entry of this.functionEntries) {
        const wasBound = entry.bound !== undefined;
        if (this.bindFunction(entry, functions) && !wasBound) {
          changed.push(toDap(entry));
        }
      }
    }
    return changed;
  }

  /**
   * The positions on lines `line` through `endLine` of `location` at which a breakpoint can be
   * set.
   */
  locations(location: Location, line: number, endLine = line): DebugProtocol.BreakpointLocation[] {
    if (!isLine(line) || !isLine(endLine)) {
      return [];
    }
    const seen = new Set<string>();
    const locations: DebugProtocol.BreakpointLocation[] = [];
    for (const candidate of this.candidates(this.targetsFor(location), line, endLine)) {
      const key = `${candidate.line}:${candidate.column}`;
      if (!seen.has(key)) {
        seen.add(key);
        locations.push({ line: candidate.line, column: candidate.column });
      }
    }
    return locations;
  }

  clear(): void {
    for (const { location, entries } of this.byLocation.values()) {
      for (const entry of entries) {
        this.unbind(entry);
      }
      if ("path" in location) {
        this.sources.removeClientPath(location.path);
      }
    }
    this.byLocation.clear();
    for (const entry of this.functionEntries) {
      this.unbind(entry);
    }
    this.functionEntries = [];
  }

  /**
   * Returns an entry for each of `requested`: the entry of `previous` with the same properties if
   * there is one, and a new entry otherwise. The entries of `previous` that are not returned are
   * removed from their sites.
   */
  private replace(previous: Entry[], requested: Requested[]): Entry[] {
    const unused = [...previous];
    const entries = requested.map((breakpoint) => {
      const identity = JSON.stringify(breakpoint);
      const index = unused.findIndex((entry) => entry.identity === identity);
      return index === -1 ? this.create(breakpoint, identity) : unused.splice(index, 1)[0];
    });
    for (const entry of unused) {
      this.unbind(entry);
    }
    return entries;
  }

  private create(requested: Requested, identity: string): Entry {
    const { hitCondition } = requested;
    const parsedHitCondition = hitCondition === undefined ? undefined : parseHitCondition(hitCondition);
    let invalid: string | undefined;
    if (requested.functionName === "") {
      invalid = "A function breakpoint needs a name";
    } else if (hitCondition !== undefined && parsedHitCondition === undefined) {
      invalid = `Invalid hit condition '${hitCondition}'`;
    }
    return {
      id: this.nextId++,
      identity,
      line: requested.line,
      column: requested.column,
      functionName: requested.functionName,
      condition: requested.condition,
      hitCondition: parsedHitCondition,
      logMessage: requested.logMessage,
      hits: 0,
      invalid,
      bound: undefined,
      sites: new Set(),
    };
  }

  /**
   * Handle execution reaching `site` in `frame`: count the hits of its breakpoints, log the
   * messages of the triggered logpoints, and stop for the other triggered breakpoints.
   */
  private reached(site: Site, frame: Debugger.Frame): void {
    if (this.actions.isEvaluating()) {
      return;
    }
    const stopping: Entry[] = [];
    for (const entry of [...site.entries]) {
      if (!this.counts(entry, frame)) {
        continue;
      }
      entry.hits++;
      if (entry.hitCondition !== undefined && !entry.hitCondition(entry.hits)) {
        continue;
      }
      if (entry.logMessage !== undefined) {
        this.actions.log(
          frame,
          interpolate(
            entry.logMessage,
            (expression) => this.actions.evaluate(frame, expression),
            (value) => this.actions.format(value),
          ),
        );
      } else {
        stopping.push(entry);
      }
    }
    if (stopping.length === 0) {
      this.actions.passed(frame);
      return;
    }
    const reason = stopping.every((entry) => entry.functionName !== undefined)
      ? "function breakpoint"
      : "breakpoint";
    this.actions.stop(
      frame,
      stopping.map((entry) => entry.id),
      reason,
    );
  }

  /**
   * Whether `entry` counts a hit in `frame`: it has no condition, or its condition evaluates to a
   * truthy value.
   */
  private counts(entry: Entry, frame: Debugger.Frame): boolean {
    if (entry.condition === undefined) {
      return true;
    }
    const { hit, failure } = conditionHit(this.actions.evaluate(frame, entry.condition), (value) =>
      this.actions.format(value),
    );
    if (failure !== undefined) {
      this.actions.log(frame, `Breakpoint condition '${entry.condition}' ${failure}`);
    }
    return hit;
  }

  /** The scripts of the loaded files and sources that `location` names. */
  private targetsFor(location: Location): Target[] {
    if ("reference" in location) {
      const referenced = this.sources.lookup(location.reference);
      if (referenced === undefined) {
        return [];
      }
      if ("source" in referenced) {
        return this.dbg
          .findScripts({ source: referenced.source })
          .map((script) => ({ script, original: undefined }));
      }
      return this.scriptsOf(referenced.generated.url).map((script) => ({
        script,
        original: referenced.original,
      }));
    }
    const targets: Target[] = [];
    for (const source of this.sources.loaded()) {
      if (isIntroduced(source)) {
        continue;
      }
      const { direct, originals } = this.matching(source, location.path);
      if (!direct && originals.length === 0) {
        continue;
      }
      for (const script of this.scriptsOf(source.url)) {
        if (direct) {
          targets.push({ script, original: undefined });
        }
        for (const original of originals) {
          targets.push({ script, original });
        }
      }
    }
    return targets;
  }

  /**
   * The targets of `location` among the scripts of the file of `script`, which just loaded.
   * `sameFile` returns those scripts. A source reference to a loaded source has no targets among
   * scripts that load later.
   */
  private loadedTargets(
    location: Location,
    script: Debugger.Script,
    sameFile: () => Debugger.Script[],
  ): Target[] {
    if (isIntroduced(script.source)) {
      return [];
    }
    let direct = false;
    let originals: string[];
    if ("path" in location) {
      ({ direct, originals } = this.matching(script.source, location.path));
    } else {
      const referenced = this.sources.lookup(location.reference);
      if (referenced === undefined || "source" in referenced || referenced.generated.url !== script.url) {
        return [];
      }
      originals = this.sourceMaps
        .originalSources(script.source)
        .filter((original) => original === referenced.original);
    }
    if (!direct && originals.length === 0) {
      return [];
    }
    return [
      ...(direct ? sameFile().map((found) => ({ script: found, original: undefined })) : []),
      ...originals.flatMap((original) => sameFile().map((found) => ({ script: found, original }))),
    ];
  }

  /**
   * Whether `source` is the file that `clientPath` names, and the original sources of its source
   * map that `clientPath` names.
   */
  private matching(source: Debugger.Source, clientPath: string): { direct: boolean; originals: string[] } {
    return {
      direct: this.sources.matches(source.url, clientPath),
      originals: this.sourceMaps
        .originalSources(source)
        .filter((original) => this.sources.matches(original, clientPath)),
    };
  }

  /** The scripts with `url`, in `global` if given, that weren't compiled from a string at runtime. */
  private scriptsOf(url: string, global?: Debugger.Object): Debugger.Script[] {
    return this.dbg
      .findScripts(global === undefined ? { url } : { url, global })
      .filter((script) => !isIntroduced(script.source));
  }

  /**
   * Returns the site at `position` of `script`, creating it if needed. The scripts of one file
   * share their sites, and so do the scripts of one source compiled from a string at runtime.
   */
  private site(script: Debugger.Script, position: Debugger.BreakpointPosition): Site {
    const source = script.source;
    let sourceKey = script.url;
    if (isIntroduced(source)) {
      let id = this.sourceIds.get(source);
      if (id === undefined) {
        id = this.nextSourceId++;
        this.sourceIds.set(source, id);
      }
      sourceKey = `#${id}`;
    }
    const key = `${position.lineNumber}:${position.columnNumber}:${sourceKey}`;
    let site = this.sites.get(key);
    if (site === undefined) {
      site = {
        key,
        entries: new Set(),
        scripts: new Set(),
        handler: {
          hit: hook((frame: Debugger.Frame) => {
            this.reached(site!, frame);
            return undefined;
          }),
        },
      };
      this.sites.set(key, site);
    }
    return site;
  }

  /** Add `entry` to the site at `position` of `script`, and set the site's handler there. */
  private addToSite(entry: Entry, script: Debugger.Script, position: Debugger.BreakpointPosition): void {
    const site = this.site(script, position);
    if (!site.scripts.has(script)) {
      script.setBreakpoint(position.offset, site.handler);
      site.scripts.add(script);
    }
    site.entries.add(entry);
    entry.sites.add(site);
  }

  /**
   * Set the breakpoint in `targets` at the first position on the first line at or after its line
   * that has code, preferring its requested column on that line. Each script gets the breakpoint
   * at most once. Returns whether any script has code there. A breakpoint whose line is not a
   * positive integer is not set.
   */
  private bind(entry: Entry, targets: Target[]): boolean {
    if (!isLine(entry.line) || entry.invalid !== undefined) {
      return false;
    }
    const candidates = this.candidates(targets, entry.line, entry.line + MAX_LINE_SLIDE);
    if (candidates.length === 0) {
      return false;
    }
    const line = candidates[0].line;
    const onLine = candidates.filter((candidate) => candidate.line === line);
    const column = (onLine.find((candidate) => candidate.column === entry.column) ?? onLine[0]).column;
    // Through a source map, several positions of one script can map to the same line and column,
    // so we keep the first of them.
    const bound = new Set<Debugger.Script>();
    for (const { script, position, column: candidateColumn } of onLine) {
      if (candidateColumn !== column || bound.has(script)) {
        continue;
      }
      bound.add(script);
      this.addToSite(entry, script, position);
    }
    entry.bound ??= { line, column };
    return true;
  }

  /**
   * Set the function breakpoint `entry` at the first breakpoint position of each of `scripts`
   * that is a function with its name. Returns whether it was set in any of them.
   */
  private bindFunction(entry: Entry, scripts: Debugger.Script[]): boolean {
    if (entry.invalid !== undefined) {
      return false;
    }
    let found = false;
    for (const script of scripts) {
      if (script.displayName !== entry.functionName) {
        continue;
      }
      const first = script
        .getPossibleBreakpoints({})
        .reduce<Debugger.BreakpointPosition | undefined>(
          (earliest, position) =>
            earliest === undefined || position.offset < earliest.offset ? position : earliest,
          undefined,
        );
      if (first === undefined) {
        continue;
      }
      found = true;
      this.addToSite(entry, script, first);
      entry.bound ??= this.positionForClient(script, first);
    }
    return found;
  }

  /** The source, line and column of `position` of `script`, in its original source if mapped. */
  private positionForClient(
    script: Debugger.Script,
    position: Debugger.BreakpointPosition,
  ): { line: number; column: number; source: DebugProtocol.Source } {
    const generated = script.source;
    const original = this.sourceMaps.original(generated, position.lineNumber, position.columnNumber);
    if (original !== undefined) {
      return {
        line: original.line,
        column: original.column,
        source: this.sources.originalDapSource(generated, original.source, () =>
          this.sourceMaps.originalText(generated, original.source),
        ),
      };
    }
    return {
      line: position.lineNumber,
      column: position.columnNumber,
      source: this.sources.dapSource(generated),
    };
  }

  /** Remove the breakpoint from its sites. A site without breakpoints is cleared. */
  private unbind(entry: Entry): void {
    for (const site of entry.sites) {
      site.entries.delete(entry);
      if (site.entries.size === 0) {
        for (const script of site.scripts) {
          script.clearBreakpoint(site.handler);
        }
        this.sites.delete(site.key);
      }
    }
    entry.sites.clear();
    entry.bound = undefined;
  }

  /**
   * Breakpoint positions of `targets` on lines `minLine` through `maxLine` of the client's file,
   * in the order of their lines and columns there, and then of their positions in the script.
   */
  private candidates(targets: Target[], minLine: number, maxLine: number): Candidate[] {
    const found: Candidate[] = [];
    for (const { script, original } of targets) {
      if (original === undefined) {
        // `getPossibleBreakpoints` treats its `maxLine` as exclusive.
        for (const position of script.getPossibleBreakpoints({ minLine, maxLine: maxLine + 1 })) {
          found.push({ script, position, line: position.lineNumber, column: position.columnNumber });
        }
        continue;
      }
      for (const mapped of this.sourceMaps.positions(script)) {
        const { source, line, column } = mapped.original;
        if (source === original && line >= minLine && line <= maxLine) {
          found.push({ script, position: mapped.position, line, column });
        }
      }
    }
    return found.sort(
      (a, b) =>
        a.line - b.line ||
        a.column - b.column ||
        a.position.lineNumber - b.position.lineNumber ||
        a.position.columnNumber - b.position.columnNumber,
    );
  }
}

/** Returns `script` and the scripts of the functions nested in it, at any depth. */
function withChildScripts(script: Debugger.Script): Debugger.Script[] {
  const scripts: Debugger.Script[] = [];
  const pending = [script];
  while (pending.length > 0) {
    const next = pending.pop()!;
    scripts.push(next);
    pending.push(...next.getChildScripts());
  }
  return scripts;
}

function isLine(line: number): boolean {
  return Number.isInteger(line) && line >= 1;
}

/** Returns `text`, or `undefined` if it is missing, not a string or only whitespace. */
function nonEmpty(text: unknown): string | undefined {
  return typeof text !== "string" || text.trim() === "" ? undefined : text;
}

/**
 * Parses a hit condition: a count, optionally preceded by `>`, `>=`, `<`, `<=`, `==`, `===`, `=`
 * or `%`. The breakpoint triggers when the number of hits compares to the count with the operator.
 * `%` triggers on every multiple of the count, and a count without an operator works as `>=`.
 * Returns `undefined` for any other text.
 */
function parseHitCondition(text: string): ((hits: number) => boolean) | undefined {
  const match = /^\s*(>=|<=|===|==|=|>|<|%)?\s*(\d+)\s*$/.exec(text);
  if (match === null) {
    return undefined;
  }
  const count = Number(match[2]);
  switch (match[1]) {
    case ">":
      return (hits) => hits > count;
    case "<":
      return (hits) => hits < count;
    case "<=":
      return (hits) => hits <= count;
    case "=":
    case "==":
    case "===":
      return (hits) => hits === count;
    case "%":
      return count === 0 ? undefined : (hits) => hits % count === 0;
    default:
      return (hits) => hits >= count;
  }
}

function toDap(entry: Entry): DebugProtocol.Breakpoint {
  if (entry.bound !== undefined) {
    return { id: entry.id, verified: true, ...entry.bound };
  }
  let message = entry.invalid;
  if (message === undefined) {
    if (entry.functionName !== undefined) {
      message = `No loaded function is named '${entry.functionName}'`;
    } else {
      message = isLine(entry.line) ? "No loaded code at this line" : "Not a valid line number";
    }
  }
  return {
    id: entry.id,
    verified: false,
    line: entry.functionName === undefined ? entry.line : undefined,
    message,
  };
}
