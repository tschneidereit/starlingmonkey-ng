// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { test } from "node:test";
import { problem, type StarlingConfiguration } from "../src/configuration.ts";
import { HOST_TEMPLATES } from "../src/hosts.ts";

const ROOT = path.join(import.meta.dirname, "..");
const manifest = JSON.parse(readFileSync(path.join(ROOT, "package.json"), "utf8"));
const contribution = manifest.contributes.debuggers[0];
const readme = readFileSync(path.join(ROOT, "README.md"), "utf8");

type Properties = Record<string, { description?: string }>;
const launchProperties: Properties = contribution.configurationAttributes.launch.properties;
const attachProperties: Properties = contribution.configurationAttributes.attach.properties;

/** A workspace folder with the files that the examples name. */
function workspace(): string {
  const folder = realpathSync(mkdtempSync(path.join(tmpdir(), "starling-debug-examples-")));
  for (const file of [
    "app.wasm",
    "starling.wasm",
    "main.js",
    "server.js",
    "target/debug/starlingmonkey",
    "target/wasm32-wasip3/release/starling.wasm",
  ]) {
    mkdirSync(path.dirname(path.join(folder, file)), { recursive: true });
    writeFileSync(path.join(folder, file), "");
  }
  return folder;
}

/** Replaces the variables that VS Code would substitute in `config`. */
function substitute(config: Record<string, unknown>, folder: string): StarlingConfiguration {
  const text = JSON.stringify(config)
    .replaceAll("${workspaceFolder}", folder)
    .replaceAll("${file}", path.join(folder, "main.js"))
    .replaceAll("/path/to/StarlingMonkey", folder);
  return JSON.parse(text) as StarlingConfiguration;
}

test("every configuration attribute has a description", () => {
  for (const [name, property] of [...Object.entries(launchProperties), ...Object.entries(attachProperties)]) {
    assert.ok(property.description !== undefined && property.description.length > 0, name);
  }
});

test("the README's reference table lists every attribute with its requests", () => {
  const rows = new Map<string, string>();
  for (const match of readme.matchAll(/^\| `(\w+)` \| (launch|attach|both) \|/gm)) {
    rows.set(match[1], match[2]);
  }
  const names = new Set([...Object.keys(launchProperties), ...Object.keys(attachProperties)]);
  assert.deepEqual([...rows.keys()].sort(), [...names].sort());
  for (const name of names) {
    const expected = name in launchProperties && name in attachProperties ? "both" : name in launchProperties ? "launch" : "attach";
    assert.equal(rows.get(name), expected, name);
  }
});

test("the snippets, the initial configuration and the README's examples are valid", () => {
  const folder = workspace();
  const examples: Array<Record<string, unknown>> = [...contribution.initialConfigurations];
  for (const snippet of contribution.configurationSnippets) {
    // A snippet value written as `^"..."` is inserted without its quotes, and `\$` stands for `$`.
    const body = Object.fromEntries(
      Object.entries(snippet.body as Record<string, unknown>).map(([key, value]) => [
        key,
        typeof value === "string" && value.startsWith('^"') ? value.slice(2, -1).replaceAll("\\$", "$") : value,
      ]),
    );
    examples.push(body);
  }
  for (const block of readme.matchAll(/```jsonc\n([\s\S]*?)```/g)) {
    const parsed = JSON.parse(block[1]);
    examples.push(...(parsed.configurations ?? [parsed]));
  }
  const names = new Set<string>();
  const saved = { STARLINGMONKEY: process.env.STARLINGMONKEY, STARLING_RUNTIME: process.env.STARLING_RUNTIME };
  process.env.STARLINGMONKEY = path.join(folder, "target/debug/starlingmonkey");
  process.env.STARLING_RUNTIME = path.join(folder, "starling.wasm");
  try {
    for (const example of examples) {
      assert.equal(problem(substitute(example, folder), folder), undefined, JSON.stringify(example));
      names.add(example.name as string);
    }
  } finally {
    for (const [name, value] of Object.entries(saved)) {
      if (value === undefined) {
        delete process.env[name];
      } else {
        process.env[name] = value;
      }
    }
  }
  assert.ok(examples.length >= 10);
  for (const name of names) {
    assert.match(name as string, /^StarlingMonkey: /);
  }
});

test("the README lists the command line of each built-in host", () => {
  for (const [name, template] of Object.entries(HOST_TEMPLATES)) {
    const row = `| \`${name}\` | \`${[template.command, ...template.args].join(" ")}\` |`;
    assert.ok(readme.includes(row), row);
  }
});
