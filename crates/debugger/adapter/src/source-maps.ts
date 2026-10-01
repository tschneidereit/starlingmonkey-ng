// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import resolveUri from "@jridgewell/resolve-uri";
import {
  FlattenMap,
  type TraceMap,
  originalPositionFor,
  sourceContentFor,
} from "@jridgewell/trace-mapping";
import { urlPath } from "./sources";

/** A position in an original source: the URL or path of the source, and 1-based line and column. */
export interface OriginalPosition {
  source: string;
  line: number;
  column: number;
}

/** A breakpoint position of a generated script, and the original position it maps to. */
export interface MappedPosition {
  position: Debugger.BreakpointPosition;
  original: OriginalPosition;
}

/**
 * The source maps of loaded sources.
 *
 * A source's map is named by its `sourceMapURL`: a `data:` URL, an absolute path, a `file:` URL,
 * or a path relative to the source's path. A map can be an index map with `sections` that embed
 * their maps. Other URLs, and maps that don't load or parse, are ignored, and `report` is called
 * once for each URL of a source with such a map, with a message naming the source and the reason. The `sources` of a map
 * are resolved against the map's path, or against the generated source's path for a `data:` URL.
 * Sources of code compiled from a string at runtime have no map.
 */
export class SourceMaps {
  private readonly maps = new WeakMap<Debugger.Source, TraceMap | null>();
  private readonly mappedPositions = new WeakMap<Debugger.Script, MappedPosition[]>();
  /** The URLs of the sources whose unusable maps were reported. */
  private readonly reported = new Set<string>();
  private enabled = true;

  constructor(private readonly report: (message: string) => void) {}

  /**
   * Uses source maps if `enabled` is `true`. Otherwise every source is treated as having no map,
   * and no map is loaded or reported. Call it before the first lookup, since `positions` caches
   * its result per script.
   */
  setEnabled(enabled: boolean): void {
    this.enabled = enabled;
  }

  /**
   * The map of `source`, which is loaded on first use, or `undefined` if it has none or source
   * maps are disabled.
   */
  map(source: Debugger.Source): TraceMap | undefined {
    if (!this.enabled) {
      return undefined;
    }
    let map = this.maps.get(source);
    if (map === undefined) {
      const loaded = load(source);
      if (typeof loaded === "string") {
        if (!this.reported.has(source.url)) {
          this.reported.add(source.url);
          this.report(`Ignored the source map of ${source.url}: ${loaded}\n`);
        }
        map = null;
      } else {
        map = loaded;
      }
      this.maps.set(source, map);
    }
    return map ?? undefined;
  }

  /**
   * The original position of the 1-based `line` and `column` of `source`, or `undefined` if
   * `source` has no map or the map has no mapping at or before that column on that line.
   */
  original(source: Debugger.Source, line: number, column: number): OriginalPosition | undefined {
    const map = this.map(source);
    if (map === undefined) {
      return undefined;
    }
    const found = originalPositionFor(map, { line, column: column - 1 });
    if (found.source === null || found.line === null || found.column === null) {
      return undefined;
    }
    return { source: found.source, line: found.line, column: found.column + 1 };
  }

  /** The original sources that the map of `source` names. */
  originalSources(source: Debugger.Source): string[] {
    return (this.map(source)?.resolvedSources ?? []).filter(
      (original): original is string => typeof original === "string",
    );
  }

  /** The text of `original` that the map of `source` embeds, if it embeds one. */
  originalText(source: Debugger.Source, original: string): string | undefined {
    const map = this.map(source);
    return map === undefined ? undefined : (sourceContentFor(map, original) ?? undefined);
  }

  /** The breakpoint positions of `script` that map to an original position, in offset order. */
  positions(script: Debugger.Script): MappedPosition[] {
    let positions = this.mappedPositions.get(script);
    if (positions === undefined) {
      positions = [];
      for (const position of script.getPossibleBreakpoints({})) {
        const original = this.original(script.source, position.lineNumber, position.columnNumber);
        if (original !== undefined) {
          positions.push({ position, original });
        }
      }
      this.mappedPositions.set(script, positions);
    }
    return positions;
  }
}

/**
 * Loads the map of `source`. Returns `null` if `source` has no map, and the reason as a string if
 * its map can't be used.
 */
function load(source: Debugger.Source): TraceMap | string | null {
  const url = source.sourceMapURL;
  const sourcePath = urlPath(source.url);
  if (!url || sourcePath === undefined) {
    return null;
  }
  let location: string;
  let mapPath: string;
  if (url.startsWith("data:")) {
    location = url;
    mapPath = sourcePath;
  } else {
    const path = urlPath(url) ?? (/^[A-Za-z][\w+.-]*:/.test(url) ? undefined : resolveUri(url, sourcePath));
    if (path === undefined) {
      return `'${url}' is not a data: URL, a file: URL or a path`;
    }
    location = path;
    mapPath = path;
  }
  const text = loadSourceMap(location);
  if (text === null) {
    return url.startsWith("data:")
      ? "the data: URL doesn't decode to UTF-8 text of at most 64 MiB"
      : `${location} can't be read as UTF-8 text of at most 64 MiB`;
  }
  try {
    return FlattenMap(text, mapPath);
  } catch (error) {
    return error instanceof Error ? error.message : String(error);
  }
}
