// CommonJS modules, `require`, and importing CommonJS from ES modules.

import fs from "node:fs";
import { createRequire, builtinModules, isBuiltin } from "node:module";
import { tmpdir } from "node:os";
import { pathToFileURL } from "node:url";
import { join } from "node:path";
import Module from "module";
import math, { add, delete as deleted } from "./commonjs/math.cjs";
import greet from "./commonjs/replace.cjs";
import dual from "dual";
import ambiguousCjs from "./commonjs/ambiguous/cjs.js";
import { kind as ambiguousEsmKind } from "./commonjs/ambiguous/esm.js";
import { deepEq, eq, throws } from "./harness.mjs";

eq(add(2, 3), 5, "named exports of a CommonJS module");
eq(math.add, add, "the default export is module.exports");
eq(deleted, "reserved words are fine export names", "reserved-word export names");
eq(math.meta.filename.endsWith("/commonjs/math.cjs"), true, "__filename");
eq(math.meta.dirname.endsWith("/commonjs"), true, "__dirname");
eq(math.meta.thisIsExports, true, "this is exports");
eq(math.json.answer, 42, "require of JSON");
eq(math.esm.fromEsm, "esm", "require of an ES module returns its namespace");
eq(math.esm.default, "esm default", "the namespace has the default export");
eq(math.path, math.nodePath, "require of a builtin, with and without the prefix");
eq(math.path.join("a", "b"), "a/b", "a required builtin works");
eq(greet("you"), "hello you", "module.exports replaced by a function");
eq(greet.extra, 1, "properties of a replaced module.exports");
eq(ambiguousCjs.kind, "commonjs", "a .js file without ES module syntax is CommonJS");
eq(ambiguousEsmKind, "module", "a .js file with ES module syntax is an ES module");

const require = createRequire(import.meta.url);
eq(typeof require, "function", "createRequire");
const a = require("./commonjs/cycle-a.cjs");
eq(a.loaded, true, "a cycle finishes");
eq(a.sawB, true, "the inner module ran");
eq(require("./commonjs/cycle-b.cjs").sawPartialA, true, "a cycle sees partial exports");
eq(require("./commonjs/math.cjs"), math, "require and import share one module.exports");
eq(require("dual"), "required", "require uses the require condition");
eq(dual, "imported", "import uses the import condition");
eq(require.resolve("./commonjs/math.cjs").endsWith("/commonjs/math.cjs"), true, "require.resolve");
eq(require.resolve("fs"), "fs", "require.resolve of a builtin");
eq(require.resolve("node:fs"), "node:fs", "require.resolve keeps the prefix");
const cachedKey = require.resolve("./commonjs/replace.cjs");
eq(require.cache[cachedKey].exports, greet, "require.cache holds the module");
delete require.cache[cachedKey];
const reloaded = require("./commonjs/replace.cjs");
eq(reloaded === greet, false, "deleting from require.cache reloads the module");
throws(() => require("./commonjs/missing.cjs"), "MODULE_NOT_FOUND", "a missing module");
throws(() => require("dual/missing"), "ERR_PACKAGE_PATH_NOT_EXPORTED", "a subpath exports omits");
throws(() => require("node:nonexistent"), "ERR_UNKNOWN_BUILTIN_MODULE", "an unknown builtin");
for (const [specifier, code] of [
  ["nonexistent_pkg", "ERR_MODULE_NOT_FOUND"],
  ["./commonjs/missing.mjs", "ERR_MODULE_NOT_FOUND"],
  ["dual/missing", "ERR_PACKAGE_PATH_NOT_EXPORTED"],
  ["node:nonexistent", "ERR_UNKNOWN_BUILTIN_MODULE"],
]) {
  const error = await import(specifier).then(() => null, (error) => error);
  eq(error?.code, code, `the error of import("${specifier}")`);
}
eq(import.meta.resolve("./nope.js"), new URL("./nope.js", import.meta.url).href, "import.meta.resolve of a missing file");
throws(() => import.meta.resolve("nonexistent_pkg"), "ERR_MODULE_NOT_FOUND", "import.meta.resolve of a missing package");
throws(() => require(42), "ERR_INVALID_ARG_TYPE", "require validates its argument");

eq(Module.createRequire, createRequire, "createRequire is a static of Module");
eq(isBuiltin("fs") && isBuiltin("node:fs") && !isBuiltin("nope"), true, "isBuiltin");
eq(builtinModules.includes("fs") && builtinModules.includes("node:test"), true, "builtinModules");
eq(typeof new Module("/x").exports, "object", "new Module");

// `require` goes through `module.require`, `Module._load`, `Module._resolveFilename`,
// `Module._extensions` and `module._compile`, so replacing them takes effect.
{
  const calls = [];
  const wrap = (object, name, label, index) => {
    const original = object[name];
    object[name] = function (...args) {
      calls.push(`${label} ${args[index].split("/").pop()}`);
      return original.apply(this, args);
    };
    return () => { object[name] = original; };
  };
  const restores = [
    wrap(Module.prototype, "require", "require", 0),
    wrap(Module, "_load", "_load", 0),
    wrap(Module, "_resolveFilename", "resolve", 0),
    wrap(Module._extensions, ".js", "extension", 1),
    wrap(Module.prototype, "_compile", "compile", 1),
  ];
  const path = require.resolve("./commonjs/replace.cjs");
  delete require.cache[path];
  require("./commonjs/replace.cjs");
  require("os");
  for (const restore of restores) restore();
  eq(
    calls.join(),
    [
      "resolve replace.cjs",
      "require replace.cjs",
      "_load replace.cjs",
      "resolve replace.cjs",
      "extension replace.cjs",
      "compile replace.cjs",
      "require os",
      "_load os",
      "resolve os",
    ].join(),
    "require calls the replaceable steps",
  );
  const virtual = Module._resolveFilename;
  Module._resolveFilename = (request, ...rest) => request === "virtual" ? path : virtual(request, ...rest);
  eq(typeof require("virtual"), "function", "a replaced _resolveFilename resolves requires");
  Module._resolveFilename = virtual;
  Module._extensions[".txt"] = (module, filename) => {
    module.exports = `txt ${filename.split("/").pop()}`;
  };
  eq(require("./commonjs/note.txt"), "txt note.txt", "a registered extension's loader runs");
  eq(require("./commonjs/note.spec.txt"), "txt note.spec.txt", "the last extension without a longer one");
  delete require.cache[require.resolve("./commonjs/note.spec.txt")];
  Module._extensions[".spec.txt"] = (module) => {
    module.exports = "spec";
  };
  eq(require("./commonjs/note.spec.txt"), "spec", "the longest registered extension wins");
  {
    const directory = fs.mkdtempSync(join(tmpdir(), "commonjs-"));
    try {
      for (const name of ["both", "directory"]) {
        fs.mkdirSync(join(directory, name));
        fs.writeFileSync(join(directory, name, "index.txt"), "");
      }
      fs.writeFileSync(join(directory, "both.txt"), "");
      eq(require(join(directory, "directory")), "txt index.txt", "a directory's index with a registered extension");
      eq(require(join(directory, "both")), "txt both.txt", "a file wins over a directory's index");
    } finally {
      fs.rmSync(directory, { recursive: true });
    }
  }
  delete Module._extensions[".txt"];
  delete Module._extensions[".spec.txt"];
  eq(typeof Module._load("path", null, false).join, "function", "Module._load loads builtins");
  eq(Module._resolveFilename("node:fs", null), "node:fs", "_resolveFilename returns builtin names");
}

// `Module._nodeModulePaths` lists the `node_modules` directories Node.js searches, and `module.load`
// sets `module.paths` through it.
deepEq(Module._nodeModulePaths("/a/node_modules/b"), ["/a/node_modules/b/node_modules", "/a/node_modules", "/node_modules"], "_nodeModulePaths");
deepEq(Module._nodeModulePaths("/"), ["/node_modules"], "_nodeModulePaths of the root");
{
  const nodeModulePaths = Module._nodeModulePaths;
  Module._nodeModulePaths = () => ["patched"];
  const patched = new Module("/x.js");
  try {
    patched.load(require.resolve("./commonjs/math.cjs"));
  } finally {
    Module._nodeModulePaths = nodeModulePaths;
  }
  deepEq(patched.paths, ["patched"], "load calls Module._nodeModulePaths");
}

// A `require` of a module found in `require.cache` adds the module to the parent's `children`.
{
  const parent = new Module("/parent.js");
  parent.filename = new URL("./parent.js", import.meta.url).pathname;
  parent.require("./commonjs/math.cjs");
  parent.require("./commonjs/math.cjs");
  eq(parent.children.length, 1, "a cached module is added to children once");
  eq(parent.children[0].exports, math, "the cached module is the child");
}

// `require` of an ES module that hasn't finished, or whose graph imports a module that hasn't,
// throws `ERR_REQUIRE_CYCLE_MODULE`.
{
  const file = (name) => new URL(`./commonjs/cycles/${name}`, import.meta.url).pathname;
  const cycle = (message) => `Error ERR_REQUIRE_CYCLE_MODULE ${message}`;
  const requireCycle = (name, from) =>
    cycle(
      `Cannot require() ES Module ${file(name)} in a cycle. (from ${file(from)}) ` +
        "A cycle involving require(esm) is not allowed to maintain invariants mandated by the " +
        "ECMAScript specification. Try making at least part of the dependency in the graph lazily loaded.",
    );
  const importCycle = (specifier, from) =>
    cycle(`Cannot import Module ${specifier} in a cycle. (from ${file(from)})`);

  const importer = await import("./commonjs/cycles/importer.mjs");
  deepEq(
    importer.results,
    [
      requireCycle("importer.mjs", "requires-importers.cjs"),
      requireCycle("importer-dep.mjs", "requires-importers.cjs"),
    ],
    "requiring the modules that import the CommonJS module",
  );
  eq(require("./commonjs/cycles/importer.mjs"), importer, "requiring an importer after it finished");

  const outer = require("./commonjs/cycles/outer.cjs");
  eq(outer.result, "inner", "the outer require of the cycle succeeds");
  eq(
    require("./commonjs/cycles/inner.cjs").result,
    cycle(`Cannot require() ES Module ${file("required.mjs")} in a cycle. (from ${file("outer.cjs")})`),
    "requiring a module that an outer require is loading",
  );

  deepEq(
    (await import("./commonjs/cycles/ring-a.mjs")).results,
    [requireCycle("ring-b.mjs", "requires-ring.cjs"), importCycle("./ring-a.mjs", "imports-ring.mjs")],
    "requiring modules that import an importer",
  );

  deepEq(
    (await import("./commonjs/cycles/evaluating.mjs")).results,
    [
      requireCycle("evaluating.mjs", "evaluating.mjs"),
      requireCycle("evaluating-peer.mjs", "evaluating.mjs"),
      importCycle("./evaluating.mjs", "imports-evaluating.mjs"),
    ],
    "requiring modules while they evaluate",
  );

  const running = require("./commonjs/cycles/running.cjs");
  eq(
    running.result,
    cycle(
      `Cannot import CommonJS Module ./running.cjs in a cycle. (from ${file("imports-running.mjs")})`,
    ),
    "requiring a module that imports the requiring one",
  );
  eq(running.late, 1, "the requiring module finishes");

  const finished = await import("./commonjs/cycles/finished.mjs");
  eq((await finished.load()).default, 1, "a CommonJS module that a finished module imports requires it");
  const siblings = await import("./commonjs/cycles/siblings.mjs");
  eq(siblings.before, "sibling", "requiring a module that its importer imports later");
  eq(siblings.value, "sibling", "importing a module that was required during the load");
}

// `import()` in a CommonJS module resolves against that module.
eq((await require("./commonjs/nested/imports.cjs")()).where, "nested", "import() in a CommonJS module");

// `require` of an ES module with a default export adds `__esModule`, unless the module exports it.
{
  const esm = require("./commonjs/esm.mjs");
  eq(esm.__esModule, true, "__esModule of an ES module with a default export");
  eq(esm.fromEsm, "esm", "the other exports of an ES module with a default export");
  eq(require("./commonjs/esm.mjs"), esm, "a second require returns the same object");
  eq(require("./commonjs/esm-marked.mjs").__esModule, "own", "an exported __esModule");
}

throws(
  () => Module._extensions[".js"](new Module("long"), `/${"a".repeat(300)}`),
  "ENAMETOOLONG",
  "a file that can't be read throws the operating system's error code",
);

// Files without a known extension load as JavaScript, and registered extensions are searched.
eq(require("./commonjs/tool"), "tool", "require of a file without an extension");
eq((await import("./commonjs/tool")).default, "tool", "import of a file without an extension");
eq(require("./commonjs/esm-tool").kind, "module", "an ES module without an extension");
eq(require("./commonjs/plain.text"), "text", "require of a file with another extension");
{
  throws(() => require("./commonjs/custom"), "MODULE_NOT_FOUND", "an extension that isn't registered");
  Module._extensions[".foo"] = (module, filename) => {
    module.exports = `foo ${filename.split("/").pop()}`;
  };
  try {
    eq(require("./commonjs/custom"), "foo custom.foo", "a registered extension is searched");
  } finally {
    delete Module._extensions[".foo"];
  }
}

// Source files that aren't valid UTF-8 are decoded with replacement characters.
eq(require("./commonjs/latin1.cjs"), 4, "a CommonJS module with an invalid byte");
eq((await import("./commonjs/latin1.mjs")).default, 4, "an ES module with an invalid byte");

// The properties of `module.exports` as named exports.
{
  const names = await import("./commonjs/exports.cjs");
  eq(names.intact, 1, "exports next to a throwing getter");
  eq(names.broken, undefined, "an export with a throwing getter");
  eq(names["\u00e9"], "Latin-1", "a Latin-1 export name");
  eq(names["\u4e2d"], "CJK", "an export name outside Latin-1");
  eq(names["a\0b"], "NUL", "an export name with a NUL");
  eq("0" in names, false, "array indices aren't named exports");
  eq(names.default[0], "index", "the default export has the array indices");
}

// The names in the source of a CommonJS module are exports too, whether `module.exports` has them when
// it is imported or not.
{
  const names = await import("./commonjs/conditional-names.cjs");
  eq("conditional" in names, true, "a name that the source exports conditionally");
  eq(names.conditional, undefined, "the value of a name that module.exports doesn't have");
  eq(names.hidden, "hidden", "a property that isn't enumerable");
  eq("unnamed" in names, false, "a property that the source doesn't name as an export");
  const reexported = await import("./commonjs/reexported-names.cjs");
  eq(reexported.own, 2, "a property of the module itself");
  eq("conditional" in reexported, true, "a name that a reexported module exports");
  eq(reexported.present, undefined, "a reexported name that module.exports doesn't have");
}

// The error of an import of a name that a module doesn't export.
{
  const directory = fs.mkdtempSync(join(tmpdir(), "commonjs-"));
  const failure = async (source) => {
    const path = join(directory, `${Math.random()}.mjs`);
    fs.writeFileSync(path, source);
    const error = await import(path).then(() => null, (error) => error);
    return `${error?.name}: ${error?.message}`;
  };
  const commonjs = (name, specifier, statement) =>
    `SyntaxError: Named export '${name}' not found. The requested module '${specifier}' is a ` +
    "CommonJS module, which may not support all module.exports as named exports.\nCommonJS modules " +
    "can always be imported via the default export, for example using:\n\nimport pkg from " +
    `'${specifier}';\n${statement}`;
  try {
    fs.writeFileSync(join(directory, "names.cjs"), "exports.a = 1;");
    fs.writeFileSync(join(directory, "names.mjs"), "export const a = 1;");
    eq(
      await failure("import x from 'fs';\nimport { a, b as c } from './names.cjs';"),
      commonjs("b", "./names.cjs", "const { a, b: c } = pkg;\n"),
      "a missing name of a CommonJS module",
    );
    eq(
      await failure("import {\n  a,\n  b,\n} from './names.cjs';"),
      commonjs("b", "./names.cjs", ""),
      "a missing name in a statement of several lines",
    );
    eq(
      await failure("export { b } from './names.mjs';"),
      "SyntaxError: The requested module './names.mjs' does not provide an export named 'b'",
      "a missing name of an ES module",
    );
    eq(
      await failure("import { b } from 'fs';"),
      "SyntaxError: The requested module 'fs' does not provide an export named 'b'",
      "a missing name of a builtin module",
    );
  } finally {
    fs.rmSync(directory, { recursive: true });
  }
}

// The query and fragment of an import are part of the module's identity.
{
  const first = await import("./commonjs/query.mjs?v=1");
  const second = await import("./commonjs/query.mjs?v=2#hash");
  eq(first === second, false, "two queries give two modules");
  eq(await import("./commonjs/query.mjs?v=1"), first, "the same query gives the same module");
  eq(first.url, new URL("./commonjs/query.mjs?v=1", import.meta.url).href, "import.meta.url has the query");
  eq(second.url.endsWith("/query.mjs?v=2#hash"), true, "import.meta.url has the fragment");
  eq(first.filename, second.filename, "import.meta.filename has no query");
  eq((await import("./commonjs/with%20space.mjs")).default, "space", "percent escapes are decoded");
  eq(
    import.meta.resolve("./commonjs/query.mjs?v=1"),
    new URL("./commonjs/query.mjs?v=1", import.meta.url).href,
    "import.meta.resolve keeps the query",
  );
}

// `import.meta` can be used for the first time after its module evaluated.
{
  const { url } = await import("./commonjs/late-meta.mjs");
  await new Promise((resolve) => setTimeout(resolve));
  eq(url(), new URL("./commonjs/late-meta.mjs", import.meta.url).href, "import.meta after evaluation");
}

// `Module.wrap` and `Module.wrapper` aren't enumerable.
eq(Module.wrap("x"), `${Module.wrapper[0]}x${Module.wrapper[1]}`, "Module.wrap");
eq((0, eval)(Module.wrap("return arguments.length"))(1, 2), 2, "the wrapped source is a function");
eq(Object.keys(Module).some((name) => name.startsWith("wrap")), false, "Module.wrap isn't enumerable");

// `require` searches the directories added to `module.paths`.
{
  const parent = new Module("/parent.js");
  parent.filename = "/parent.js";
  parent.paths = [new URL("./commonjs/extra-modules", import.meta.url).pathname];
  eq(parent.require("only-in-paths"), "found through module.paths", "module.paths");
}

// An entry of `require.cache` replaces a builtin module, except with the `node:` scheme.
{
  const os = require("os");
  require.cache.os = { exports: "replaced" };
  try {
    eq(require("os"), "replaced", "a replaced builtin module");
    eq(require("node:os"), os, "node: names the builtin module");
  } finally {
    delete require.cache.os;
  }
}

eq(require("./commonjs/requires-throwing.cjs").children, 0, "a module that throws isn't a child");

{
  const error = throws(() => require("./commonjs/ambiguous/broken.js"), SyntaxError, "a broken file");
  eq(/strict/.test(error.message), false, "the error is that of the CommonJS source");
}

// A file with ES module syntax and another syntax error is an ES module, so the error is the other
// one.
{
  const directory = fs.mkdtempSync(join(tmpdir(), "commonjs-"));
  try {
    const path = join(directory, "typo.js");
    fs.writeFileSync(path, 'import fs from "fs";\nconst b = = 2;\n');
    const required = throws(() => require(path), SyntaxError, "require of an ES module with a typo");
    const imported = await import(path).then(() => null, (error) => error);
    for (const error of [required, imported]) {
      eq(/expected expression/.test(error.message), true, `the error of the typo: ${error.message}`);
    }
  } finally {
    fs.rmSync(directory, { recursive: true });
  }
}

// An import with a query from a directory whose name has a `?`, and an import whose fragment looks
// like a key the loader uses for a required ES module.
{
  const directory = fs.mkdtempSync(join(tmpdir(), "commonjs-?-"));
  try {
    const path = join(directory, "main.mjs");
    fs.writeFileSync(join(directory, "value.mjs"), "export default 1;");
    fs.writeFileSync(path, 'export { default } from "./value.mjs?v=1";');
    eq((await import(pathToFileURL(path).href)).default, 1, "a `?` in the importing directory's name");
    const value = join(directory, "value.mjs");
    eq(require(value).__esModule, true, "a required ES module with a default export");
    const imported = await import(`${pathToFileURL(value).href}#required`);
    deepEq(Object.keys(imported), ["default"], "the import doesn't get the required namespace");
  } finally {
    fs.rmSync(directory, { recursive: true });
  }
}

// `require.cache` keys are paths with any characters.
{
  const directory = fs.mkdtempSync(join(tmpdir(), "commonjs-"));
  try {
    const path = join(directory, "\u00e9\u4e2d.cjs");
    fs.writeFileSync(path, "module.exports = {};");
    const loaded = require(path);
    eq(require.cache[require.resolve(path)].exports, loaded, "a require.cache key outside ASCII");
  } finally {
    fs.rmSync(directory, { recursive: true });
  }
}

// A CommonJS module can import a graph that contains it while it runs, and the graph gets the same
// `module.exports`.
{
  const required = require("./commonjs/import-cycle/required.cjs");
  eq((await required.importer).module, required, "import() of an importer of a required module");
  eq(required.after, 2, "the required module finished");

  const importer = await import("./commonjs/import-cycle/imports-imported.mjs");
  eq(await importer.module.importer, importer, "import() of the module that is importing the caller");
  eq(importer.module.after, 2, "the imported module finished");

  const late = await import("./commonjs/import-cycle/imports-late.mjs");
  eq((await late.module.importer).module, late.module, "import() of another importer of an imported module");
  eq(late.late, 2, "a named export added after the import() call");
}

// A getter of a CommonJS module's exports that imports the module again doesn't recurse without
// bound. When the stack runs out, the getter's `catch` call can throw as well, which leaves the
// rejection of the innermost import unhandled.
{
  const ignore = () => {};
  process.on("unhandledRejection", ignore);
  eq(typeof (await import("./commonjs/self-import-getter.cjs")).self, "number", "a self-importing export getter");
  await new Promise((resolve) => setTimeout(resolve, 1));
  process.off("unhandledRejection", ignore);
}

// `isBuiltin` of a value that isn't a string is false, without converting it.
eq(isBuiltin({ toString() { throw new Error("converted"); } }), false, "isBuiltin of an object");
eq(isBuiltin(Symbol("fs")), false, "isBuiltin of a symbol");

// A truthy `filename` of a parent that isn't a string throws, and a falsy one is ignored.
throws(
  () => Module._resolveFilename("/x.js", { filename: { toString() { throw new Error("converted"); } } }),
  "ERR_INVALID_ARG_TYPE",
  "a parent filename that is an object",
);
eq(
  Module._resolveFilename(require.resolve("./commonjs/math.cjs"), { filename: null }),
  require.resolve("./commonjs/math.cjs"),
  "a parent filename that is null",
);

// `_nodeModulePaths` handles non-ASCII directories and long paths.
deepEq(Module._nodeModulePaths("/é/node_modules/b"), ["/é/node_modules/b/node_modules", "/é/node_modules", "/node_modules"], "_nodeModulePaths of a non-ASCII path");
{
  const paths = Module._nodeModulePaths("/日a".repeat(30000));
  eq(paths.length, 30001, "_nodeModulePaths of a long path");
  eq(paths[0], `${"/日a".repeat(30000)}/node_modules`, "the first path of a long path");
  eq(paths[29999], "/日a/node_modules", "the last directory's path of a long path");
}

// `require.extensions` is `Module._extensions`, so loaders registered through it are used.
{
  eq(require.extensions, Module._extensions, "require.extensions");
  deepEq(Object.keys(require), ["resolve", "main", "extensions", "cache"], "the properties of require");
  const original = require.extensions[".js"];
  const loaded = [];
  require.extensions[".js"] = (module, filename) => {
    loaded.push(filename);
    return original(module, filename);
  };
  const path = require.resolve("./commonjs/replace.cjs");
  delete require.cache[path];
  require(path);
  require.extensions[".js"] = original;
  deepEq(loaded, [path], "a replaced require.extensions loader");
}

// The source map setting is kept, and source maps aren't loaded.
{
  const support = (enabled, nodeModules, generatedCode) => ({ enabled, nodeModules, generatedCode });
  const current = () => ({ ...Module.getSourceMapsSupport() });
  deepEq(current(), support(false, false, false), "getSourceMapsSupport");
  eq(Object.isFrozen(Module.getSourceMapsSupport()), true, "getSourceMapsSupport returns a frozen object");
  eq(Object.getPrototypeOf(Module.getSourceMapsSupport()), null, "the prototype of getSourceMapsSupport's object");
  Module.setSourceMapsSupport(true, { nodeModules: true });
  deepEq(current(), support(true, true, false), "setSourceMapsSupport");
  eq(process.sourceMapsEnabled, true, "process.sourceMapsEnabled");
  process.setSourceMapsEnabled(false);
  deepEq(current(), support(false, false, false), "process.setSourceMapsEnabled(false)");
  process.setSourceMapsEnabled(true);
  deepEq(current(), support(true, true, true), "process.setSourceMapsEnabled(true)");
  for (const args of [[], [1], [true, null], [true, 1], [true, { nodeModules: 1 }], [true, { generatedCode: "x" }]]) {
    throws(() => Module.setSourceMapsSupport(...args), "ERR_INVALID_ARG_TYPE", "invalid setSourceMapsSupport arguments");
  }
  throws(() => process.setSourceMapsEnabled(), "ERR_INVALID_ARG_TYPE", "setSourceMapsEnabled without arguments");
  deepEq(current(), support(true, true, true), "invalid arguments don't change the setting");
  Module.setSourceMapsSupport(false);
  eq(process.sourceMapsEnabled, false, "setSourceMapsSupport(false)");
  eq(Module.findSourceMap(import.meta.url), undefined, "findSourceMap");
}

// Module lookups
{
  const require = createRequire(import.meta.url);
  const directory = import.meta.dirname;
  const packages = join(directory, "node_modules");
  const nested = join(directory, "commonjs", "nested");
  deepEq(require.resolve.paths("dual").slice(0, 2), [packages, join(directory, "..", "node_modules")], "the directories of a bare specifier");
  deepEq(require.resolve.paths("./x"), [directory], "the directory of a relative specifier");
  deepEq([require.resolve.paths("fs"), require.resolve.paths("node:fs")], [null, null], "a builtin module has none");
  throws(() => require.resolve.paths(1), "ERR_INVALID_ARG_TYPE", "require.resolve.paths of a number");
  deepEq(Module._resolveLookupPaths("./x"), ["."], "a relative specifier without a parent");
  deepEq(Module._resolveLookupPaths("x", { paths: ["/a"] })[0], "/a", "the paths of the parent");

  const dualPath = join(packages, "dual", "required.cjs");
  eq(Module._findPath("dual", [nested, packages]), dualPath, "_findPath of a package with exports");
  eq(Module._findPath("./data", [join(directory, "commonjs")]), join(directory, "commonjs", "data.json"), "_findPath tries the registered extensions");
  eq(Module._findPath("./missing", [directory]), false, "_findPath of a missing file");
  eq(Module._findPath("x", []), false, "_findPath without directories");
  eq(Module._findPath(dualPath), dualPath, "_findPath of an absolute path");
  throws(() => Module._findPath("x", [1]), "ERR_INVALID_ARG_TYPE", "_findPath with invalid directories");

  const other = createRequire("/");
  throws(() => other.resolve("dual"), "MODULE_NOT_FOUND", "a package that isn't found from the root");
  eq(other.resolve("dual", { paths: [nested] }), dualPath, "options.paths for a package");
  eq(other.resolve("./sibling.mjs", { paths: ["/", nested] }), join(nested, "sibling.mjs"), "options.paths for a relative specifier");
  const missing = throws(() => other.resolve("nope", { paths: [nested] }), "MODULE_NOT_FOUND", "options.paths without a match");
  eq(missing.message, "Cannot find module 'nope'\nRequire stack:\n- /noop.js", "the message names the requiring module");
  deepEq(missing.requireStack, ["/noop.js"], "requireStack");
  throws(() => other.resolve("dual", { paths: 1 }), "ERR_INVALID_ARG_VALUE", "invalid options.paths");

  const { _findPath } = Module;
  Module._findPath = (request, paths, isMain) => (request === "virtual" ? join(nested, "sibling.mjs") : _findPath(request, paths, isMain));
  eq(other.resolve("virtual"), join(nested, "sibling.mjs"), "a replaced _findPath");
  Module._findPath = _findPath;

  const main = createRequire(import.meta.url);
  eq(main.main, process.mainModule, "require.main is process.mainModule");
  eq(typeof Module.enableCompileCache().status, "number", "enableCompileCache");
}
