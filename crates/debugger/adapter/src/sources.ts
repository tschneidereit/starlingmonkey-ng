// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import type { DebugProtocol } from "@vscode/debugprotocol";

/** The introduction types of code compiled from a string at runtime. */
const INTRODUCED_TYPES = new Set([
  "eval",
  "debugger eval",
  "Function",
  "GeneratorFunction",
  "AsyncFunction",
  "AsyncGenerator",
]);

/** Whether `source` holds code compiled from a string at runtime, such as by `eval`. */
export function isIntroduced(source: Debugger.Source): boolean {
  return INTRODUCED_TYPES.has(source.introductionType ?? "");
}

/**
 * What a source reference names: a loaded source, or an original source of the source map of a
 * loaded source. `text` returns the text of an original source that the map embeds.
 */
export type Referenced =
  | { source: Debugger.Source }
  | { generated: Debugger.Source; original: string; text: () => string | undefined };

/**
 * Maps between script URLs, which are paths inside the runtime, and the paths the client uses,
 * and tracks the loaded sources.
 *
 * A path that starts with a drive letter, such as `C:\proj`, or with `\\` is a Windows path.
 * Windows paths are compared with paths of either separator without regard to case.
 */
export class Sources {
  private localRoot: string | undefined;
  private remoteRoot: string | undefined;
  /** The client paths that have breakpoints, in the order in which they were added. */
  private readonly clientPaths = new Set<string>();
  private readonly sourcesByUrl = new Map<string, Debugger.Source>();
  /** The references of sources, keyed by a `Debugger.Source` or by the key of an original source. */
  private readonly references = new Map<unknown, number>();
  private readonly referenced = new Map<number, Referenced>();
  private nextReference = 1;

  /**
   * Map URLs under `remoteRoot` to paths under `localRoot`. A mapped path keeps the separators of
   * `localRoot`: backslashes if it is a Windows path or contains a backslash, and slashes
   * otherwise.
   */
  setRoots(localRoot?: string, remoteRoot?: string): void {
    this.localRoot = trimTrailingSeparators(localRoot);
    this.remoteRoot = trimTrailingSeparators(remoteRoot);
  }

  addClientPath(clientPath: string): void {
    this.clientPaths.add(clientPath);
  }

  removeClientPath(clientPath: string): void {
    this.clientPaths.delete(clientPath);
  }

  /**
   * Whether `url` names the file the client calls `clientPath`. A URL that doesn't name a file,
   * such as `webpack:///src/app.ts`, matches only the identical client path. If both roots are
   * set, a URL under the remote root matches only its mapped path. Otherwise the paths must be
   * equal, or one must end with the other at a path segment boundary. Backslashes in
   * `clientPath` count as slashes.
   *
   * Of the client paths that have breakpoints, a URL matches only the one with the longest match,
   * and the earliest added one among equally long matches. A client path without breakpoints
   * matches only if no client path with breakpoints matches as well.
   */
  matches(url: string, clientPath: string): boolean {
    const path = urlPath(url);
    if (path === undefined) {
      return url === clientPath;
    }
    const length = this.matchLength(path, clientPath);
    if (length === 0) {
      return false;
    }
    let addedBefore = true;
    for (const other of this.clientPaths) {
      if (other === clientPath) {
        addedBefore = false;
        continue;
      }
      const otherLength = this.matchLength(path, other);
      if (otherLength > length || (addedBefore && otherLength === length)) {
        return false;
      }
    }
    return true;
  }

  /** Record a loaded source. Returns `true` if its URL was not loaded before. */
  add(source: Debugger.Source): boolean {
    if (this.sourcesByUrl.has(source.url)) {
      return false;
    }
    this.sourcesByUrl.set(source.url, source);
    return true;
  }

  loadedUrls(): string[] {
    return [...this.sourcesByUrl.keys()];
  }

  loaded(): Debugger.Source[] {
    return [...this.sourcesByUrl.values()];
  }

  /**
   * The DAP source for `source`. A URL that names a file gets a `path`, which the client opens
   * itself. Code compiled from a string at runtime, and any other URL, gets a `sourceReference`
   * for the `source` request.
   */
  dapSource(source: Debugger.Source): DebugProtocol.Source {
    const path = isIntroduced(source) ? undefined : this.clientPath(source.url);
    if (path !== undefined) {
      return { name: basename(path), path };
    }
    return { name: basename(source.url), sourceReference: this.reference(source, { source }) };
  }

  /**
   * The DAP source for `original`, an original source named by the source map of `generated`. An
   * original source that names a file gets a `path`. Any other gets a `sourceReference`, whose
   * text `text` returns from the map.
   */
  originalDapSource(
    generated: Debugger.Source,
    original: string,
    text: () => string | undefined,
  ): DebugProtocol.Source {
    const path = urlPath(original) === undefined ? undefined : this.clientPath(original);
    if (path !== undefined) {
      return { name: basename(path), path };
    }
    return {
      name: basename(original),
      sourceReference: this.reference(`${generated.url}\n${original}`, { generated, original, text }),
    };
  }

  /** What `reference` names, or `undefined` if the adapter didn't hand it out. */
  lookup(reference: number): Referenced | undefined {
    return this.referenced.get(reference);
  }

  private reference(key: unknown, referenced: Referenced): number {
    let reference = this.references.get(key);
    if (reference === undefined) {
      reference = this.nextReference++;
      this.references.set(key, reference);
      this.referenced.set(reference, referenced);
    }
    return reference;
  }

  /**
   * The client path for `url`: the client path with breakpoints that matches it best, or else
   * the path `url` names, mapped from the remote root.
   */
  private clientPath(url: string): string | undefined {
    const path = urlPath(url);
    if (path === undefined) {
      return undefined;
    }
    let best: string | undefined;
    let bestLength = 0;
    for (const clientPath of this.clientPaths) {
      const length = this.matchLength(path, clientPath);
      if (length > bestLength) {
        best = clientPath;
        bestLength = length;
      }
    }
    return best ?? this.mapRemote(path) ?? path;
  }

  /**
   * Returns how closely `clientPath` matches the runtime path `path`: `Infinity` for the same
   * path or the mapped path, the length of the shorter path if one ends with the other, and 0 if
   * they don't match.
   */
  private matchLength(path: string, clientPath: string): number {
    const mapped = this.mapRemote(path);
    if (mapped !== undefined) {
      return comparable(mapped, clientPath) === comparable(clientPath, mapped) ? Infinity : 0;
    }
    const runtime = comparable(path, clientPath);
    const client = comparable(clientPath, path);
    if (runtime === client) {
      return Infinity;
    }
    if (endsWithSegments(runtime, client)) {
      return client.length;
    }
    return endsWithSegments(client, runtime) ? runtime.length : 0;
  }

  private mapRemote(path: string): string | undefined {
    if (this.localRoot === undefined || this.remoteRoot === undefined) {
      return undefined;
    }
    const runtime = comparable(path, this.remoteRoot);
    const root = comparable(this.remoteRoot, path);
    if (runtime !== root && !runtime.startsWith(`${root}/`)) {
      return undefined;
    }
    const separator = isWindowsPath(this.localRoot) || this.localRoot.includes("\\") ? "\\" : "/";
    return this.localRoot + path.slice(this.remoteRoot.length).replaceAll(/[\\/]/g, separator);
  }
}

/**
 * Returns the filesystem path named by a script URL, or `undefined` for URLs that don't name a
 * file, such as `debugger eval code`.
 */
export function urlPath(url: string): string | undefined {
  if (url.startsWith("file://")) {
    const path = decodeURIComponent(url.slice("file://".length));
    // `file:///C:/a.js` names the Windows path `C:/a.js`.
    return /^\/[A-Za-z]:\//.test(path) ? path.slice(1) : path;
  }
  if (url.startsWith("/") || isWindowsPath(url)) {
    return url;
  }
  return undefined;
}

function isWindowsPath(path: string): boolean {
  return /^[A-Za-z]:([\\/]|$)/.test(path) || path.startsWith("\\\\");
}

/**
 * Returns `path` with backslashes replaced by slashes, and in lower case if `path` or `other` is
 * a Windows path.
 */
function comparable(path: string, other: string): string {
  const slashed = path.replaceAll("\\", "/");
  return isWindowsPath(path) || isWindowsPath(other) ? slashed.toLowerCase() : slashed;
}

function endsWithSegments(path: string, suffix: string): boolean {
  if (!path.endsWith(suffix)) {
    return false;
  }
  const boundary = path.length - suffix.length;
  return boundary === 0 || suffix.startsWith("/") || path[boundary - 1] === "/";
}

function basename(path: string): string {
  return path.slice(path.replaceAll("\\", "/").lastIndexOf("/") + 1);
}

function trimTrailingSeparators(path: string | undefined): string | undefined {
  return path?.replace(/[\\/]+$/, "");
}
