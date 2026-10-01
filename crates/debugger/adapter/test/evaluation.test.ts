// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import assert from "node:assert/strict";
import { test } from "node:test";
import { INTERRUPTED, completionValue, conditionHit, interpolate } from "../src/evaluation";

// `conditionHit` checks for `Debugger.Object`, which only the runtime defines.
class DebuggeeObject {}
Object.assign(globalThis, { Debugger: { Object: DebuggeeObject } });

const format = (value: unknown) => String(value);

/**
 * Returns a logpoint evaluator that completes each expression with its entry in `values`, and
 * other expressions with `null`, as an interrupted evaluation does.
 */
function evaluateFrom(values: Record<string, CompletionValue>) {
  return (expression: string): CompletionValue =>
    expression in values ? values[expression] : null;
}

test("an interrupted evaluation fails with the interruption message", () => {
  assert.throws(() => completionValue(null, format), { message: INTERRUPTED });
  assert.equal(INTERRUPTED, "Evaluation interrupted");
});

test("a thrown value fails the evaluation and a returned value is its result", () => {
  assert.throws(() => completionValue({ throw: "x" }, (value) => `<${String(value)}>`), {
    message: "Uncaught <x>",
  });
  assert.equal(completionValue({ return: 5 }, format), 5);
});

test("an interrupted condition counts no hit and reports the interruption", () => {
  assert.deepEqual(conditionHit(null, format), { hit: false, failure: "was interrupted" });
});

test("a condition counts a hit for truthy values and objects only", () => {
  assert.deepEqual(conditionHit({ return: 0 }, format), { hit: false, failure: undefined });
  assert.deepEqual(conditionHit({ return: "yes" }, format), { hit: true, failure: undefined });
  assert.deepEqual(conditionHit({ return: new DebuggeeObject() }, format), {
    hit: true,
    failure: undefined,
  });
  assert.deepEqual(conditionHit({ throw: "boom" }, format), { hit: false, failure: "threw boom" });
});

test("a logpoint prints <interrupted> for an interrupted expression", () => {
  const message = interpolate("a={a} b={b}", evaluateFrom({ a: { return: 1 } }), format);
  assert.equal(message, "a=1 b=<interrupted>");
});

test("logpoint expressions end at the brace that balances their opening brace", () => {
  const seen: string[] = [];
  const evaluate = (expression: string): CompletionValue => {
    seen.push(expression);
    return { return: "v" };
  };
  interpolate("{({a:1}).a} {'}'} {`${x}}`} {\"{\"}", evaluate, format);
  assert.deepEqual(seen, ["({a:1}).a", "'}'", "`${x}}`", '"{"']);
});

test("doubled braces, empty expressions and unbalanced braces are kept as text", () => {
  const evaluate = (): CompletionValue => ({ return: "v" });
  assert.equal(interpolate("{{x}} {} { } {a", evaluate, format), "{x} {} { } {a");
  assert.equal(interpolate("{a} {{", evaluate, format), "v {");
});

test("a thrown logpoint expression prints its value in angle brackets", () => {
  assert.equal(interpolate("{a}", () => ({ throw: "E" }), format), "<E>");
});
