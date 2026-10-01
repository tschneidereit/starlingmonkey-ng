// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import type { DebugProtocol } from "@vscode/debugprotocol";

/** The maximum number of targets in one `completions` response. */
const MAX_TARGETS = 1000;

/** The maximum number of elements of an array whose own property names are listed. */
const MAX_LISTED_LENGTH = 1000;

/**
 * What the text before the cursor completes: the identifier `word` that ends at the cursor and
 * starts at index `start`, which may be empty, and the expression `object` before a `.` or `?.`
 * that precedes `word`, if there is one.
 */
export interface CompletionContext {
  word: string;
  start: number;
  object: string | undefined;
}

/**
 * Returns what `text` completes at index `cursor`, or `undefined` if the text before the cursor
 * doesn't end with an identifier or a member access. The object expression of a member access is
 * a chain of identifiers separated by `.` or `?.`.
 */
export function completionContext(text: string, cursor: number): CompletionContext | undefined {
  const before = text.slice(0, cursor);
  const word = /[A-Za-z_$][\w$]*$/.exec(before)?.[0] ?? "";
  const start = cursor - word.length;
  const preceding = before.slice(0, start);
  if (/\.$/.test(preceding)) {
    const member = /([A-Za-z_$][\w$]*(?:\??\.[A-Za-z_$][\w$]*)*)\??\.$/.exec(preceding);
    if (member === null || /[\w$.)\]]$/.test(preceding.slice(0, member.index))) {
      return undefined;
    }
    return { word, start, object: member[1] };
  }
  if (/[\w$]$/.test(preceding)) {
    return undefined;
  }
  return { word, start, object: undefined };
}

/**
 * Returns the completion targets among `names` that start with `word` and differ from it, sorted
 * and without duplicates, at most `MAX_TARGETS` of them.
 */
export function targets(
  names: Iterable<string>,
  word: string,
  type: DebugProtocol.CompletionItemType,
): DebugProtocol.CompletionItem[] {
  const matching = new Set<string>();
  for (const name of names) {
    if (name.startsWith(word) && name !== word && /^[A-Za-z_$][\w$]*$/.test(name)) {
      matching.add(name);
    }
  }
  return [...matching]
    .sort()
    .slice(0, MAX_TARGETS)
    .map((label) => ({ label, type }));
}

/**
 * The names of the properties of `object` and of the objects on its prototype chain. Proxies end
 * the chain, and the own names of an array or typed array with more than `MAX_LISTED_LENGTH`
 * elements are skipped. Listing them doesn't run debuggee code.
 */
export function memberNames(object: Debugger.Object): string[] {
  const names: string[] = [];
  for (let current: Debugger.Object | null = object; current !== null; current = current.proto) {
    if (current.isProxy) {
      break;
    }
    const length = current.getOwnPropertyDescriptor("length")?.value;
    if (current.class.endsWith("Array") && typeof length === "number" && length > MAX_LISTED_LENGTH) {
      continue;
    }
    names.push(...current.getOwnPropertyNames());
  }
  return names;
}

/**
 * The names of the variables in scope at `environment`: its bindings, those of its parents, and
 * the own properties of the objects of object environments other than proxies.
 */
export function scopeNames(environment: Debugger.Environment | null): string[] {
  const names: string[] = [];
  for (let env = environment; env !== null; env = env.parent) {
    if (env.optimizedOut) {
      continue;
    }
    if (env.type === "declarative") {
      names.push(...env.names());
    } else if (env.object !== undefined && !env.object.isProxy) {
      names.push(...env.object.getOwnPropertyNames());
    }
  }
  return names;
}
