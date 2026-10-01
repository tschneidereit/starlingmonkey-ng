// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import assert from "node:assert/strict";
import { test } from "node:test";
import { completionContext, targets } from "../src/completions";

test("an identifier before the cursor completes a variable", () => {
  assert.deepEqual(completionContext("1 + fo", 6), { word: "fo", start: 4, object: undefined });
  assert.deepEqual(completionContext("", 0), { word: "", start: 0, object: undefined });
  assert.deepEqual(completionContext("foo bar", 3), { word: "foo", start: 0, object: undefined });
});

test("a member access completes a property of the chain before the dot", () => {
  assert.deepEqual(completionContext("a.b?.c", 6), { word: "c", start: 5, object: "a.b" });
  assert.deepEqual(completionContext("x = obj.", 8), { word: "", start: 8, object: "obj" });
});

test("member accesses on calls, literals and numbers have no completions", () => {
  assert.equal(completionContext("f().a", 5), undefined);
  assert.equal(completionContext("f().a.b", 7), undefined);
  assert.equal(completionContext("1.", 2), undefined);
  assert.equal(completionContext("[1].", 4), undefined);
});

test("targets start with the word, differ from it and are sorted without duplicates", () => {
  const found = targets(["value", "valueOf", "valid", "value", "x", "0", "va-l"], "val", "property");
  assert.deepEqual(
    found.map((target) => target.label),
    ["valid", "value", "valueOf"],
  );
  assert.deepEqual(targets(["value"], "value", "property"), []);
});
