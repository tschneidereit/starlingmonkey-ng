# Node.js compatibility

This document specifies StarlingMonkey's Node.js compatibility layer: which Node APIs exist, how
they are enabled, and how they behave where WASI cannot provide what Node does. It is the
specification for the implementation in `crates/builtins/node` and the module-system support in
`crates/core-runtime/src/module.rs`, and it is kept in sync with both.

## Enabling Node compatibility

Node compatibility is opt-in:

- The CLI takes `--node-compat`. With `--allow-node-runtime-flags` as well, it also takes Node.js
  runtime flags, such as `--expose-gc` (see [Runtime flags](#runtime-flags)).
- `starling-componentize` takes `--node-compat`, which it passes to the runtime's `init` export
  (`starling:componentize/init@0.2.0`). Components don't take Node.js runtime flags.

A runtime built for WASIp2 doesn't support Node.js compatibility: the CLI and
`starling-componentize` refuse `--node-compat` for it with an error.

Without the flag the runtime is web-only: no Node globals, no `node:` modules, no CommonJS, and
module resolution uses the web condition set (see [Module resolution](#module-resolution)).

With the flag:

- Every Node.js builtin module can be imported, with and without the `node:` prefix (except the
  modules Node only has with the prefix, such as `node:test`), and `require`d.
- `process`, `global`, `Buffer`, `setImmediate` and `clearImmediate` are installed on every
  global, and `setTimeout` and `setInterval` return `Timeout` objects (see
  [`node:timers`](#nodetimers-nodetimerspromises-and-the-timer-globals)).
- `location` and `WorkerLocation` only exist if `--init-location` is given, since packages take a
  `location` for a sign of a browser.
- CommonJS modules can be `require`d and imported from ES modules, and an entry script can be one.
- Module resolution adds the `node` condition.
- `SharedArrayBuffer` and `Atomics` are defined on every global, and `Atomics.wait` can block.
- The methods of `console` format, indent and tabulate as Node's do, and `console.Console` creates
  consoles for other streams. The global console writes to `process.stdout` and `process.stderr`, so
  replacing their `write` captures its output, but replacing only their `_write` doesn't. `warn` and
  `error` print without the runtime's `Warn: ` and `Error: ` prefixes. Colors aren't supported,
  `console.table` logs a `Map` or `Set` iterator without showing its entries, and a debugger gets
  the output in a `console.group` as indented messages. `console.timeStamp`, `profile` and
  `profileEnd` do nothing, as in Node.js without an inspector. `console.createTask(name).run(f)`
  calls `f`, and the methods of the object `console.context(name)` returns do nothing.

The CLI also takes `--node-http-listen`, which makes `http.Server.listen()` in a script run as a
command accept HTTP/1.1 connections itself, through `net.Server` (see
[`node:http`](#nodehttp-and-nodehttps)). Without it, `listen()` emits `ERR_SERVE_MODE_REQUIRED`
there. It has no effect with `--serve` or in a component.

## Runtime flags

`--allow-node-runtime-flags`, which requires `--node-compat`, makes the CLI accept Node.js runtime
flags before the script path:

```sh
starlingmonkey --node-compat --allow-node-runtime-flags --expose-internals --no-warnings test.js
```

Every argument before the script path that starts with `-` and isn't an option of the runtime is
a Node.js flag. The runtime's options keep their meaning where Node.js has an option of the same
name, such as `-e` and `-v`. A flag is written as `--name` or `--name=value`. A value in the next
argument isn't supported, since that argument is taken for the script path. Dashes and underscores
in a name are interchangeable, as in Node.js. The flags are `process.execArgv`, as given.

A flag takes effect, is accepted without effect, or is rejected. A rejected or unknown flag ends
the process with status 1 and an error naming it, before the script runs. Without
`--allow-node-runtime-flags`, every Node.js flag is an unknown option of the runtime.

These flags take effect:

- `--expose-internals`: `require` and `import` resolve Node.js's internal modules (see
  [Internal modules](#internal-modules)).
- `--expose-gc`: a global `gc(options)` runs a full garbage collection. With
  `options.execution` `'async'` it returns a promise resolved after the collection. `options.type`
  is ignored.
- `--no-warnings` and `--warnings`: with `--no-warnings`, process warnings aren't printed, and
  are still emitted as `warning` events. `process.noProcessWarnings` is then `true`.
- `--pending-deprecation`: the pending deprecations emit their warnings. `Buffer()` (DEP0005) and
  loading `punycode` (DEP0040) warn when called from a module in `node_modules` as well, assigning
  a value other than a string, number or boolean to a `process.env` property warns (DEP0104), and
  so do `process.binding()` (DEP0111), `crypto.pseudoRandomBytes` and its aliases (DEP0115), and a
  SHAKE128 or SHAKE256 digest without an `outputLength` (DEP0198).
- `--no-deprecation`, `--deprecation` and `--throw-deprecation`: the initial
  `process.noDeprecation` and `process.throwDeprecation`.
- `--trace-warnings` and `--trace-deprecation`: the initial `process.traceProcessWarnings` and
  `process.traceDeprecation`, with which a printed warning shows its `stack`.
- `--abort-on-uncaught-exception`: an uncaught exception, unless
  `process.setUncaughtExceptionCaptureCallback` set a callback, prints `Uncaught` with the error
  and its stack frames, as Node.js does, and aborts the process with `SIGABRT` natively and traps
  on wasm, without emitting `uncaughtException`. A rejection nothing handles is printed as without
  the flag, and then aborts the process.
- `--title=title`: the initial `process.title`.
- `--network-family-autoselection`, `--no-network-family-autoselection` and
  `--network-family-autoselection-attempt-timeout=ms`: the initial
  `net.getDefaultAutoSelectFamily()` and `net.getDefaultAutoSelectFamilyAttemptTimeout()`.
  Connecting tries the addresses a host resolves to in turn either way.
- `--experimental-stream-iter`: `stream/iter` and `zlib/iter` can be imported. Their exports are
  stubs.
- `--test-udp-no-try-send`: `dgram` sockets queue every send instead of sending it at once.
- `--dns-result-order=verbatim|ipv4first|ipv6first`: the initial `dns.getDefaultResultOrder()`.
- `--unhandled-rejections=throw|strict|warn|none|warn-with-error-code`: how a rejection nothing
  handled is handled, as in Node.js. `throw` is the default.
- `--insecure-http-parser`: HTTP servers and client requests without the `insecureHTTPParser` and
  `httpValidation` options parse messages leniently (see [`node:http`](#nodehttp-and-nodehttps)),
  and the first one to do so emits a warning.
- `--no-experimental-websocket` and `--experimental-websocket`: with
  `--no-experimental-websocket`, the globals `WebSocket` and `CloseEvent` don't exist (see
  [`WebSocket`](#websocket)).

These flags are accepted without effect:

- `--zero-fill-buffers`: every new `Buffer` is zero-filled, including those of `allocUnsafe`.
- `--max-old-space-size`, `--max-semi-space-size` and `--no-concurrent-array-buffer-sweeping`:
  V8 heap settings.
- `--experimental-vm-modules`: `vm.Module`, `vm.SourceTextModule` and `vm.SyntheticModule`
  aren't implemented.

These flags are rejected:

- `--allow-natives-syntax`: V8's `%` intrinsics have no SpiderMonkey equivalent.
- `--expose-externalize-string`: V8's external strings have no SpiderMonkey equivalent.
- `--permission`, `--allow-fs-read`, `--allow-fs-write`, `--allow-child-process`,
  `--allow-worker`, `--allow-addons` and `--allow-wasi`: the permission model isn't implemented,
  and a script given them would otherwise run without the restrictions they ask for.

### Internal modules

With `--expose-internals`, the internal modules Node.js's tests load can be `require`d and imported,
with and without the `node:` prefix: `internal/assert/myers_diff`, `internal/async_context_frame`,
`internal/async_hooks`, `internal/blocklist`, `internal/buffer`, `internal/crypto/x509`,
`internal/errors`, `internal/event_target`, `internal/fs/glob`, `internal/fs/promises`,
`internal/fs/recursive_watch`, `internal/fs/utils`, `internal/fs/watchers`, `internal/http`,
`internal/js_stream_socket`, `internal/linkedlist`, `internal/net`, `internal/options`,
`internal/readline/utils`, `internal/socketaddress`, `internal/streams/add-abort-signal`,
`internal/streams/end-of-stream`, `internal/streams/state`, `internal/test/binding`,
`internal/timers`, `internal/url`, `internal/util` and `internal/util/inspect`. Unlike Node.js,
`module.builtinModules` doesn't list them. Each has Node.js's export names. The exports below are
implemented, and the others are stubs, as in a stub module, with a new symbol for each symbol
export. Loading `internal/test/binding` emits Node.js's warning about it.

- `internal/assert/myers_diff`: `myersDiff`.
- `internal/blocklist` and `internal/socketaddress`: `BlockList` and `SocketAddress`, which are
  `node:net`'s.
- `internal/buffer`: `FastBuffer`, which is `Buffer[Symbol.species]`.
- `internal/crypto/x509`: `X509Certificate` and `isX509Certificate`.
- `internal/errors`: `AbortError`, and `kIsNodeError`, the symbol of the property that marks the
  errors of Node's `ERR_` codes.
- `internal/event_target`: `Event`, `EventTarget` and `CustomEvent`, which are the globals.
- `internal/fs/utils`: `BigIntStats`, `Dirent`, `Stats`, `getDirent`, `getDirents`, `stringToFlags`,
  `validateOffsetLengthRead` and `validateOffsetLengthWrite`.
- `internal/linkedlist`: `append`, `init`, `isEmpty`, `peek` and `remove`.
- `internal/net`: `isIP`, `isIPv4`, `isIPv6`, and `normalizedArgsSymbol`, which marks the arrays
  `net._normalizeArgs` returns.
- `internal/options`: `getOptionValue`, for the options the flags above set and
  `--max-http-header-size`. Other options are `undefined`.
- `internal/readline/utils`: `CSI`.
- `internal/streams/add-abort-signal`: `addAbortSignal` and `addAbortSignalNoValidate`.
- `internal/streams/end-of-stream`: `eos` and `finished`, which are `stream.finished`.
- `internal/streams/state`: `getDefaultHighWaterMark` and `setDefaultHighWaterMark`.
- `internal/timers`: `setUnrefTimeout`.
- `internal/url`: `isURL`, and `node:url`'s `URL`, `URLSearchParams`, `domainToASCII`,
  `domainToUnicode`, `fileURLToPath`, `pathToFileURL` and `urlToHttpOptions`.
- `internal/util`: `deprecate`, `emitExperimentalWarning`, `pendingDeprecate`, `promisify` and
  `sleep`.
- `internal/util/inspect`: `format`, `formatWithOptions`, `getStringWidth`, `inspect`,
  `inspectDefaultOptions` and `stripVTControlCharacters`.

`internal/test/binding`'s `internalBinding(name)` returns an object for each of Node.js's binding
names, and throws an `Error` with the code `ERR_INVALID_MODULE` for other names. The objects hold
these members, and nothing else:

- `buffer`: `fill`.
- `constants`: `fs` and `os`, which are `fs.constants` and `os.constants`.
- `performance`: `constants`, which are `perf_hooks.constants`, and `observerCounts`, a
  `Uint32Array` of the number of observers of each `NODE_PERFORMANCE_ENTRY_TYPE_*` type.
- `timers`: `getLibuvNow`, which is `process.uptime()` in milliseconds, as an integer.
- `uv`: a `UV_` constant for each libuv error code, and `errname`.

The runtime's modules don't use the binding objects, so replacing a member of one changes no
module's behavior. `process.binding(name)` returns the same objects for the names Node.js allows it, and throws an
`Error` otherwise. `process.binding('util')` is the exception: as in Node.js, it returns a new
object holding `util.types`' `isAnyArrayBuffer`, `isArrayBuffer`, `isArrayBufferView`,
`isAsyncFunction`, `isDataView`, `isDate`, `isExternal`, `isMap`, `isMapIterator`,
`isNativeError`, `isPromise`, `isRegExp`, `isSet`, `isSetIterator`, `isTypedArray` and
`isUint8Array`.

## Implementation rules

These rules add to the practices for all builtins in
[builtin-development.md](builtin-development.md).

- Every Node module is implemented natively in Rust with the proc macros (`#[jsmodule]`,
  `#[jsclass]`/`#[jsmethods]`, `#[jsfunction_class]`, `#[jsnamespace]`). No JavaScript from
  Node's `lib/` is vendored.
- Internal state lives in Rust: in the private data of a `#[jsclass]` instance, with `Heap<T>`
  fields for JS values. It is not kept in JS properties, symbol-keyed properties or JS arrays.
  Where Node exposes part of the state publicly, it is an accessor over the Rust state, or an own
  data property where Node defines one. The implementation reads such a property back only where
  Node's own code reads it, as the streams read `allowHalfOpen`, and keeps state in one only as
  [Accepted exceptions](#accepted-exceptions) lists.
- Classes that Node code subclasses ES5-style (`EventEmitter.call(this)` with `util.inherits`) or
  whose prototype methods it copies onto other objects are `#[jsfunction_class]`es: constructor
  functions callable without `new`. With `state = "Type"`, all of an instance's Rust state is the
  private data of an instance of `Type`'s class:
  - `new` and `super()` create instances of that class, with the prototype of `new.target`.
  - `Base.call(obj)` on an object the constructor didn't create gives `obj` a handle: an instance
    of that class, which `obj` holds in a property under a private name symbol, the kind of key
    the engine uses for `#private` fields. JavaScript can't read, list, copy or delete it. For a
    `Proxy`, its innermost target holds the handle.
  - Methods reach the state with the generated `state_of`, which reads the private data of the
    instance, of its handle, of a `Proxy`'s target or of an object on the prototype chain without
    running JavaScript, and throws `ERR_INVALID_THIS` for other objects.
  - A class whose instances combine the parts of several classes, as `Duplex` combines `Readable`
    and `Writable`, has one state type holding all parts, which the other classes' methods reach
    through a `js::class::InstanceState` implementation.
  - Note: `structuredClone` throws for instances with state, which Node clones as plain objects.
- Methods and static methods of `#[jsfunction_class]`es are enumerable, as the members Node
  assigns to its function-style classes are, except for the classes Node writes with `class`
  syntax, which use `#[jsfunction_class(class_syntax)]` and throw when called without `new`.
  Those can also be plain `#[jsclass]`es. The classes that return a new instance when called
  without `new`, such as the stream classes, `net.Socket` and the zlib classes, use
  `#[jsfunction_class(self_construct)]`.
- The state of a native callback is its payload: the value itself for one value, and a
  `#[jsclass(hidden)]` instance, read with `js::function::cast_payload`, for several. Work
  queued for the tick queue is a native callback with a payload and arguments, queued with
  `js::jobs::queue_native_tick`.
- Internal classes are `#[jsclass(hidden)]`. Every class is registered for each global when the
  global is set up, in `register_classes` in `crates/builtins/node/src/lib.rs`, and none is created
  on first use.
- Standard classes, web classes, and the objects the global setup installs, such as `process`,
  `console`, `atob` and `btoa`, are reached through `js::class::get_class_object`, the class
  registry or realm objects, and not through the global's properties, which code can replace. The
  stubbed exports of `stream/web` and `worker_threads` are the exception: when one of the modules is
  first imported, an export takes the value of the global of the same name, such as `stream/web`'s
  classes.
- Node APIs have no step-structured specification. Each implemented function's doc comment links
  to the section of the Node.js API documentation it implements, and states where the
  implementation deviates from it.
- Every builtin module can be imported. A module or export that isn't implemented is a stub with
  Node's export names (`crates/builtins/node/src/exports_table.rs`, generated from Node.js by
  `scripts/node-builtin-exports.mjs`): functions throw `ERR_METHOD_NOT_IMPLEMENTED` when called,
  classes when constructed (and can be extended), and primitive constants have Node's values.
- Errors that Node gives a `code` have the same `code` and constructor (`Error`, `TypeError`,
  `RangeError`, `URIError`). Those with an `ERR_` code that Node creates in JavaScript inherit from
  a prototype for their constructor and code, which inherits from the constructor's prototype, as
  the classes of Node's `makeNodeErrorWithCode` do. It has a `constructor` getter returning the
  constructor, a `toString` returning `` `${name} [${code}]: ${message}` `` with the code the error
  was created with, and a `kIsNodeError` getter returning `true`. The errors themselves have an
  own `code` and no own `toString`. Errors that Node creates in C++, such as `ERR_INVALID_URL`,
  inherit from the constructor's prototype.
- Where Node's behavior comes from its JavaScript or C++ implementation rather than from its
  documentation, such as argument validation order or event order, the implementation ports that
  code. [Testing](#testing) describes how the behavior is compared with Node's.
- Native code calls a method that Node calls from JavaScript, and that applications can replace,
  such as `emit` or `writeHead`, through the object. `events::emit`, `events::listen`,
  `events::listener_count` and `support::call_method` look the method up, and run its Rust
  implementation directly if it wasn't replaced.

### Accepted exceptions

These deviate from the rules above and from
[builtin-development.md](builtin-development.md#instance-state-lives-in-rust) on purpose:

- `EventEmitter`'s `_events`, `_eventsCount` and `_maxListeners` stay own data properties, because
  libraries read and change them in place.
- An ES5 constructor called on a foreign object (`Base.call(obj)`) links a state handle from the
  object under one private name symbol, `js::class::STATE_HANDLE_KEY`.
- `support::Props` reads caller options and Node-public properties that Node.js itself reads
  dynamically. That includes the `aborted` and `reason` of a signal, which `readline` and other
  modules read, and its `addEventListener`, which they call, by name from any object
  `validateAbortSignal` accepts, as Node.js does.
- An `http.Agent`'s `requests`, `sockets`, `freeSockets` and `totalSocketCount` stay own data
  properties, which the agent reads and changes as Node.js's does, because libraries such as
  `agent-base` change them in place.
- The setup of the Node.js globals replaces the methods of the global `console` object, which the
  C++ builtins create without a Rust handle, and attaches the state of a `Console` to it. It reads
  the object from the global when the global is set up, before any content code runs. A message is
  written by the C++ method it replaced, which passes it to a debugger, until the program replaces
  `process.stdout`, `process.stderr` or their `write`.
- `Readable.toWeb` defines Node's `kErrorSentinelAttached` symbol property on the streams it
  adds its `error` listener to, as Node.js does. It reads the property back only for a stream
  without Rust state, and reads a flag in the state otherwise.
- File streams keep `fd`, `path`, `flags`, `mode`, `start`, `end`, `pos`, `bytesRead`, `bytesWritten`
  and `flush` as own data properties, which they read back as Node.js's do, because libraries check
  for them with `hasOwnProperty`, and code that replaces a stream's `open` method assigns `fd`.
- `node:domain` keeps a domain's `members` array and the `domain` property of emitters, timers,
  async resources and bound functions as own data properties, which it reads back as Node.js's
  does, because libraries read and assign them. The errors a domain handles get the same own
  properties as in Node.js.

## Module resolution

Specifiers resolve with `oxc_resolver` using these `package.json` `exports`/`imports` conditions,
in addition to `default`:

| Mode | ES module `import` | CommonJS `require` |
|---|---|---|
| web (default) | `starlingmonkey`, `import`, `module-sync` | n/a |
| `--node-compat` | `starlingmonkey`, `node`, `import`, `module-sync` | `starlingmonkey`, `node`, `require`, `module-sync` |

If several conditions match, the one listed first in the package's `exports` map is used, as in Node.

Recognized extensions are `.js`, `.mjs`, `.cjs` and `.json` for imports, and `.js`, `.cjs`,
`.json` and `.node` for `require`. Builtin module names take precedence over packages of the same
name.

A file's format follows Node: `.mjs` is an ES module, `.cjs` is CommonJS, and `.js` files and files
without an extension follow the `type` of the nearest `package.json`. Such a file with no `type` in
reach is CommonJS if it compiles as a CommonJS module body, and an ES module otherwise. `require`
applies that rule to files with an extension that isn't recognized too, and to files without an
extension in packages of `type` `module`. `import` loads a file with an extension that isn't
recognized as an ES module, where Node.js throws `ERR_UNKNOWN_FILE_EXTENSION`, and an entry script
with such an extension runs as an ES module. Without `--node-compat`, every JavaScript file is an ES
module. `.node` native addons are refused with `ERR_DLOPEN_FAILED`. Bytes in a source file that
aren't valid UTF-8 are decoded as U+FFFD.

If `--node-compat` is set, a relative or absolute `import` specifier is a URL, as in Node. Percent
escapes are decoded, and imports of a file with different queries or fragments load separate
modules, whose `import.meta.url` has the query and fragment. A `require` specifier is a path.

## CommonJS

- A CommonJS module's source is the body of a function with the parameters `exports`, `require`,
  `module`, `__filename` and `__dirname`, called with `this` its `module.exports`. A byte order
  mark is removed and a leading `#!` line ignored.
- Modules are cached in `require.cache` (`Module._cache`) under their canonical path before they
  run, so a cycle gets the partial `module.exports`. Deleting an entry makes the next `require`
  load the module again. A module that throws is removed from the cache.
- `require` loads builtin modules (their `default` export), CommonJS modules, JSON files, and ES
  modules. An ES module is loaded, linked and evaluated synchronously, and `require` returns its
  export named `"module.exports"` if it has one, and otherwise its namespace. If the module has a
  `default` export and no `__esModule` export, the returned object also has an `__esModule` property
  of `true`, as in Node. An ES module graph whose top-level `await` doesn't settle synchronously
  can't be `require`d.
- `require` of an ES module throws `ERR_REQUIRE_CYCLE_MODULE` if the module is still loading or
  evaluating, if its graph imports a module that is, or if it imports the CommonJS module that
  requires it. That includes an ES module entry script that a CommonJS module requires while the
  script loads or evaluates. If that script is a `.js` file without a package `type` in reach,
  Node.js returns an empty object instead.
- As in Node.js, `require(id)` calls `module.require(id)`, which calls `Module._load(id, module,
  false)`. That calls `Module._resolveFilename` for a specifier without the `node:` scheme, then,
  for a module that isn't cached, `module.load(filename)`, which calls the `Module._extensions`
  loader of the file's longest registered extension, or the `.js` one. The `.js` loader reads the
  file and calls `module._compile(content, filename)`. Replacing any of these, as loaders and
  instrumentation do, takes effect. An ES module's `import` of a CommonJS module starts at
  `module.load`.
- `require.resolve(request, options)` returns `Module._resolveFilename(request, module, false,
  options)`: the resolved path, or the builtin module name. `options.paths` is supported, and
  `options.conditions` has no effect. `require.resolve.paths(request)` returns
  `Module._resolveLookupPaths(request, module)`.
- `module.createRequire(filename)` takes an absolute path or a `file:` URL.
- An ES module importing a CommonJS module gets its `module.exports` as the `default` export and as
  the `"module.exports"` export, and each own enumerable string-keyed property of `module.exports`
  as a named export. Array indices and names with a lone surrogate aren't exported. Every getter
  runs at the import, and one that throws is exported as `undefined`.
- The names that Node.js finds by reading the module's source are exported too. `module.exports` may
  not have a property of that name, as for `act` of `react` in production, and the export is then
  `undefined`. The `commonjs-lexer` crate finds the names with [merve](https://github.com/nodejs/merve),
  the lexer Node.js uses. An import of any other name fails with the `SyntaxError` Node.js throws.
- A componentized program's main module can be a CommonJS module too, by the same rules as the
  CLI's entry script. The component exports the properties of its `module.exports`.
- `require` blocks while it reads a file, which isn't allowed once the runtime serves requests (see
  [Synchronous host I/O](#synchronous-host-io)). So in a script that serves requests, loading a
  module while the top level runs, or before the Wizer snapshot, also resolves and reads the modules
  that its source `require`s with a string literal, and their dependencies in turn. That covers
  CommonJS modules, JSON files, and ES modules with their static imports, and in an ES module the
  calls of a function that `createRequire` returned. The specifiers of `require.resolve` calls are
  only resolved. A later `require` of one of the modules loads it from memory, and one of a package
  that wasn't found throws `MODULE_NOT_FOUND`. A `require` whose specifier isn't a literal still
  reads the file, and throws `ERR_BLOCKING_NOT_ALLOWED` while serving, unless the file is
  [embedded](#embedded-files).
- `import()` suspends while it reads files, so it works while serving. Before the imported graph
  evaluates, its files are read the same way, along with what its CommonJS modules `require` with
  string literals. An instance resumed from a snapshot may not have access to the files. So before a
  snapshot, the modules that `import()` calls name with string literals are read too.
- As in Node.js, the path that a specifier resolved to from a directory is remembered. A later
  `require` or `require.resolve` with the same specifier from that directory doesn't look at the file
  system, so a loaded module can be `require`d while serving.

Deviation: Node.js runs a CommonJS module when the importing graph evaluates. StarlingMonkey runs it
when the importing graph loads, before any ES module in that graph evaluates. The named exports of
properties that Node.js doesn't find in the source are an extension. Node.js doesn't run the getters
of an object assigned to `module.exports`.

## `import.meta`

Every file-backed ES module has:

- `import.meta.url`: the module's `file:` URL.
- `import.meta.filename` and `import.meta.dirname`: the module's absolute path and its directory.
- `import.meta.resolve(specifier)`: the `file:` URL `specifier` resolves to from this module, or the
  builtin module's `node:` name, resolved synchronously without loading anything. It throws
  `ERR_BLOCKING_NOT_ALLOWED` where [blocking isn't allowed](#synchronous-host-io), except for
  builtin modules.
- `import.meta.main`: `true` for the entry module.

These exist with and without `--node-compat`. Modules with no file (`-e` scripts, native modules)
have `resolve` and `main` only.

## The command line

If `--node-compat` comes before the script path, the arguments after the script path are the
script's, also if they look like options of the runtime, and `process.argv` ends with them. `-e`
code runs as Node.js runs it: `module`, `exports`, `require`, `__filename`
(`[eval]`) and `__dirname` (`.`) are set on the global object for a CommonJS module `[eval]` whose
`require` resolves from the working directory, and the code runs as a classic script, or as an ES
module if it has ES module syntax or a top-level `await`. `-p` runs its code the same way and logs
the completion value when the process exits, and refuses code that compiles only as an ES module
with `ERR_EVAL_ESM_CANNOT_PRINT`. `-p` without a script prints the completion value of the `-e`
script, and `-pe` is `-p -e`. With `-e` or `-p`, `process.execArgv` starts with the flag and the
script, `process._eval` is the script, `util.parseArgs` reads its default arguments from
`process.argv` after the first element, and `child_process.fork` leaves the flag and the script out
of the `execArgv` it inherits.

## Stack traces

The `stack` of an error, of a `DOMException` and of an object `Error.captureStackTrace` was called on
has V8's format: a line with the error's name and message, then a line `    at name (file:line:column)`
for each frame. As in V8, it is determined when it is first read. The frames and
`Error.stackTraceLimit` are SpiderMonkey's, which causes these differences:

- A method is named `m` instead of `A.m`, a constructor `A` instead of `new A`, and the code of a
  CommonJS module has no name instead of `Object.<anonymous>`.
- There are no frames of builtin functions, such as `Array.map`, and of Node.js's own code.
- The position of code that `eval` compiled has the line of the `eval` call, but not its column.
- `stack` is an accessor of `Error.prototype` instead of the error, until it is first read.

V8's `Error.prepareStackTrace` hook is supported: while it is a function, the `stack` is the hook's
result for the error and an array of `CallSite` objects, one per frame.

- `getFunctionName`, `getFileName`, `getLineNumber`, `getColumnNumber`, `isEval`, `getEvalOrigin`,
  `isAsync` and `toString` come from the stack. `getThis`, `getFunction`, `getTypeName` and
  `getMethodName` return `undefined` or `null`, and `isNative`, `isConstructor` and
  `isPromiseAll` return `false`. `isToplevel` returns `true` unless the function's name is a
  property path such as `obj.method`.
- V8 calls the hook when `stack` is first read. StarlingMonkey calls it then for errors, but for
  `captureStackTrace` during the call, so a hook removed before reading `stack` still applies.
- For a non-extensible error, the hook runs on each read. `stack` reads while the hook runs get
  SpiderMonkey's string, `name@file:line:column` per line.

## Synchronous host I/O

Synchronous Node APIs that touch the host, such as `require()` of a file on disk or
`fs.readFileSync`, block the current task while the host does the I/O. That is allowed in
`wasi:cli/run`, during Wizer initialization, and in a served script's top level. From the first
request on, they throw `ERR_BLOCKING_NOT_ALLOWED` instead, because a blocked task holds the
component instance's lock and stalls every request the instance serves concurrently.

An application can finish its start after its server listens, such as in the callback of `listen` or
in a timer. This work can still block while requests are served, as long as at most one request is in
flight, until only intervals and unreferenced work of the top level are left. Request handlers can't
block in that time, with one exception: a handler that awaits a promise of the unfinished start
continues as part of it. In an instance resumed from a snapshot, the start ended with the snapshot,
so the timers that the snapshot holds can't block.

`--allow-blocking-host-io` allows blocking while serving. With `--serve-isolated`, which serves
one request at a time and evaluates the script for each, blocking is always allowed. Writes to
standard output and standard error, as with `fs.writeSync(1, …)`, are always allowed. Inside
synchronous component exports, which must not block at all, all other blocking calls throw.
Libraries often catch the error and report another problem: Express's `res.render` fails with
`Failed to lookup view`, and Hono's `serveStatic` responds with a 404. So each refused call is also
written to stderr as `Refused a blocking call: fs.statSync would block …`, with its call stack, once
per call site and for at most 20 of them. A watcher that skips its polls is reported the same way.
`core_runtime::event_loop::blocking_host_io_refusal` implements the policy. On wasm, the callback
and promise forms of the `node:fs` operations on paths, and of those on descriptors that a callback
or promise form of `open` opened, suspend instead of blocking, so they work while serving (see
[`node:fs`](#nodefs-and-nodefspromises)). The others block and follow the same policy. So do the
file watchers: `fs.watch`, `fsPromises.watch` and `fs.watchFile` read the
filesystem synchronously on the JS thread at every poll, and `fs.watch` and `fsPromises.watch`
also when they start. Starting one of those two throws `ERR_BLOCKING_NOT_ALLOWED` where blocking
isn't allowed. Every watcher skips its polls there, so it doesn't report changes while the runtime
serves requests unless `--allow-blocking-host-io` is given.

### Embedded files

`starling-componentize componentize --embed <PATH>` stores a file or directory in the component. The
application then reads it from memory, so synchronous reads are allowed while the component serves
requests, and the host doesn't need to grant the directory. `PATH` is a path on the machine that runs
the componentizer, within the base directory (`-p`) or the `HOST` of an `--init-dir`. The application
finds the files at the same paths while its top level runs and afterwards. For example, this
component contains a Next.js server built with `output: "standalone"`:

```sh
cd .next/standalone
starling-componentize componentize --export-http --node-compat --init-env PORT=3000 \
    --embed .next --embed node_modules --embed public -o app.wasm server.js
```

- The files are read after the top level has finished, along with the work it left behind, right before
  the snapshot is taken. So they include what the top level wrote.
- An embedded directory is complete: a path in it that wasn't embedded doesn't exist, even if the host
  grants a directory that has it. A symlink that leads out of the embedded files is looked up on the
  host.
- The files are read-only. Operations that would change them fail with `EROFS`.
- `access`, `close`, `copyFile` from an embedded file, `exists`, `fstat`, `lstat`, `open`, `opendir`,
  `read`, `readFile`, `readdir`, `readlink`, `readv`, `realpath`, `stat`, `createReadStream` and
  `FileHandle` read embedded files. `cp`, `statfs` and the watchers only see the host's files. The
  directories above embedded files exist too (see [`node:fs`](#nodefs-and-nodefspromises)).
- `require` and `import()` load embedded modules. If an embedded module imports a file that isn't
  embedded, a `require` of it throws `ERR_BLOCKING_NOT_ALLOWED` while serving.
- The JavaScript files outside of `node_modules` directories that the top level didn't load are also
  compiled, but not run, before the snapshot is taken. An instance that loads them for its first request
  then doesn't have to compile them. In a Next.js application, that made the first render of an instance
  22% to 50% faster.
- The component grows by the size of the files, and by the compiled code. Everyone who gets the component
  can read the files, so don't embed files with secrets, such as `.env`.

## Runtime constants

- `process.version` is `v24.21.0`, the Node.js version whose API surface is targeted and whose
  tests and behavior the implementation is compared with, and `process.versions.node` is
  `24.21.0`. `process.versions.starlingmonkey` is the runtime's version. The other entries are
  `brotli`, `openssl`, `zlib` and `zstd`, with the versions of the libraries in that Node.js version,
  since packages check for them to detect the formats of `node:zlib` and whether `node:crypto` is
  available. The runtime doesn't use OpenSSL. `process.features.tls`, `tls_alpn` and `tls_sni` are
  `true`, and `tls_ocsp` is `false`.
- `process.platform` is `'linux'` on wasm, since WASI paths are POSIX paths, and the host's
  platform natively (`darwin`, `linux`, `win32`).
- `process.arch` is `'wasm32'` on wasm, and the host's architecture in Node's naming natively.

## Errors of the web classes

Node.js implements its web classes, such as `URL`, `EventTarget`, `TextDecoder`, `Blob`,
`performance` and the streams, on its own validators, so their errors carry Node's codes and
messages. In `--node-compat` mode, the web builtins throw those errors too. Without the flag they
throw the errors the specifications and WPT require.

The web builtins report their errors through `js::error::throw_binding_error`, with the
`BindingSite` of the member: the interface's name, the member's name and its kind. The binding
code that the class macros generate reports a missing argument, an argument that fails to
convert, a `this` that isn't an instance, a constructor that only the runtime calls and a
constructor called without `new`. The builtins' own steps report the errors that Node.js gives a
code, such as `ERR_INVALID_URL`, `ERR_ENCODING_NOT_SUPPORTED`, `ERR_INVALID_TUPLE`,
`ERR_PERFORMANCE_INVALID_TIMESTAMP` and the streams' `ERR_INVALID_STATE` and
`ERR_INVALID_ARG_VALUE`, as `Operation` errors with the code and the values the message includes,
and argument errors that their steps find, such as an `addEventListener` listener that isn't an
object, as the binding error of that argument. Errors of a class's algorithms that run outside a
call of one of its members, such as a compression stream's transform, have a site with an empty
member name.

`--node-compat` installs the hook of `crates/builtins/node/src/errors/web.rs`. Its tables give,
for each interface, Node's error for an invalid `this` (`ERR_INVALID_THIS` naming the type,
undici's "Illegal invocation", or V8's error for a private field) and for a constructor that only
the runtime calls, and for each member, Node's names of the arguments that `ERR_MISSING_ARGS`
lists and Node's error for each argument that fails to convert. The `ERR_INVALID_STATE` messages
are Node's for the stream operations the table maps. Members and arguments without an entry keep
the web error. Where Node.js validates a value WebIDL accepts, or accepts a value WebIDL rejects,
the web behavior applies, and [`node-compat-issues.md`](node-compat-issues.md) lists the known
cases.

## Modules

### `node:path`

The POSIX implementation, which `path.posix` and `node:path/posix` also are. `path.win32` and
`node:path/win32` are the Windows implementation, on every platform.

`path.matchesGlob` matches as the minimatch that Node.js bundles, with the options Node passes:
brace expansion including sequences, `*`, `**`, `?`, character classes with ranges, negation and
POSIX classes, and extglobs. Backslashes are path separators, a leading `!` and `#` are literal,
and `.` segments and `<segment>/..` are collapsed in both the pattern and the path. Segments with
magic match case-insensitively where `process.platform` is `darwin` or `win32`, which is natively
on macOS and Windows, and never on wasm. Segment patterns compile to minimatch's regular
expressions, which run on the JS engine's `RegExp`. Matching follows minimatch's POSIX rules on
every platform, without its Windows drive and UNC handling.

### `node:perf_hooks`

`performance`, `Performance`, `PerformanceEntry`, `PerformanceMark`, `PerformanceMeasure`,
`PerformanceObserver` and `PerformanceObserverEntryList` are the globals, the web performance
timeline of `web_globals::performance`, so marks, measures and observers are shared with code that
uses the globals. `createHistogram`, `monitorEventLoopDelay`, `eventLoopUtilization`, `timerify`
and `constants` are implemented. `performance.markResourceTiming`, which HTTP clients such as undici
call, creates `PerformanceResourceTiming` entries. The runtime's own `fetch` doesn't create any.

- An observer's callback runs in a zero-delay timer queued once for all
  observers with new entries, as Node.js's `setImmediate`, with the entries sorted by start
  time. The argument errors of the shared classes are Node's (see
  [Errors of the web classes](#errors-of-the-web-classes)), but `performance.mark` throws a
  `SyntaxError` `DOMException` for a `nodeTiming` milestone name, where Node.js throws
  `ERR_INVALID_ARG_VALUE`.
- `Performance.prototype` gets Node.js's non-enumerable `eventLoopUtilization`, `nodeTiming` and
  `timerify`, and Node.js's `toJSON`. `measure` takes options with neither `start` nor `end`, as
  Node.js's does, and resolves the `nodeTiming` milestone names.
- `resource` entries go to observers only. They aren't added to the performance entry buffer, so
  `performance.getEntries()` doesn't return them, `clearResourceTimings` and
  `setResourceTimingBufferSize` have no effect, and `onresourcetimingbufferfull` is missing.
- `PerformanceObserver.supportedEntryTypes` is Node.js's list. Of the types Node.js produces itself,
  `function` entries come from `timerify` and `gc` entries from the engine's collection
  callbacks, which are installed only while an observer observes `gc`. A nursery collection is
  `NODE_PERFORMANCE_GC_MINOR`, a slice of an incremental major collection other than the last is
  `NODE_PERFORMANCE_GC_INCREMENTAL`, and the last slice of a major collection is
  `NODE_PERFORMANCE_GC_MAJOR`. Collections that `gc()` or the embedding requested have
  `NODE_PERFORMANCE_GC_FLAGS_FORCED`, and others `NODE_PERFORMANCE_GC_FLAGS_NO`. The entries are
  queued by an unreferenced timer, which doesn't keep the event loop running. `dns`, `http`,
  `http2`, `net` and `quic` entries are never produced.
- `nodeTiming`'s `nodeStart` and `v8Start` are when the Node.js setup of the global started,
  `environment` when the classes of the Node.js builtins were registered, and
  `bootstrapComplete` when the setup finished. `loopStart` is when the event loop first stepped,
  `-1` before that, and `loopExit` is always `-1`. `idleTime` is the time the event loop's driver
  spent waiting for timers, tasks and I/O. `uvMetricsInfo`'s counts are 0.
- `eventLoopUtilization` computes Node.js's idle and active times from the event loop's start and
  idle time, and returns zeros before the event loop's first step. In serve mode, it is the
  utilization of the event loop of the request that calls it.
- Histograms hold their counts in the `hdrhistogram` crate, which has HdrHistogram_c's bucket
  layout. The statistics are ports of HdrHistogram_c's and Node.js's, so percentiles, the
  `percentiles` map, means and the analysis methods match Node.js's results, apart from the last
  bits of some floating-point results. A histogram can't be transferred or cloned.
- `monitorEventLoopDelay` samples with an unreferenced repeating timer of `resolution`
  milliseconds, which records the time between its runs. With `samplePerIteration`, it samples
  with the timer as well, as the event loop has no hook that runs on each of its iterations.
- `logBuckets` with a `base` below 2 stops after the first bucket, where Node.js's iteration
  doesn't end.

### `node:crypto`

Hashes, HMACs, ciphers, keys, X.509 certificates, signatures, encryption with RSA, key agreement,
key derivation, prime numbers and random values are implemented:
`createHash`, `createHmac`, `hash`, `getHashes`, `createCipheriv`, `createDecipheriv`, `getCiphers`,
`getCipherInfo`, `KeyObject`, `createSecretKey`, `createPublicKey`, `createPrivateKey`,
`generateKey`, `generateKeySync`, `generateKeyPair`, `generateKeyPairSync`, `createSign`,
`createVerify`, `sign`, `verify`, `publicEncrypt`, `publicDecrypt`, `privateEncrypt`,
`privateDecrypt`, `X509Certificate`, `diffieHellman`, `createDiffieHellman`,
`createDiffieHellmanGroup`, `getDiffieHellman`, `DiffieHellman`, `DiffieHellmanGroup`, `createECDH`,
`ECDH`, `getCurves`, `generatePrime`, `generatePrimeSync`, `checkPrime`, `checkPrimeSync`, `pbkdf2`,
`pbkdf2Sync`, `scrypt`, `scryptSync`, `hkdf`, `hkdfSync`, `argon2`, `argon2Sync`, `randomBytes`,
`randomFill`, `randomFillSync`, `randomInt`, `randomUUID`, `randomUUIDv7`, `getRandomValues`,
`timingSafeEqual`, `getFips`, `setFips`, `secureHeapUsed` and `constants`. `pseudoRandomBytes`,
`prng` and `rng` are non-enumerable aliases of `randomBytes`, as in Node. `webcrypto` is the global
`crypto`, and `subtle` is its `subtle`. The rest of the module is stubs, including `Certificate`,
`encapsulate` and `decapsulate`.

- The digests are MD5, RIPEMD-160, SHA-1, SHA-224, SHA-256, SHA-384, SHA-512, SHA-512/224,
  SHA-512/256 and SHA3-224, SHA3-256, SHA3-384 and SHA3-512, under their names with or without an
  `RSA-` prefix. `createHash` and `hash` also support SHAKE128 and SHAKE256, with any
  `outputLength`.
- `getFips` returns 0, and `setFips(true)` throws `ERR_CRYPTO_FIPS_UNAVAILABLE`.
- `Hash` and `Hmac` are the classes `createHash` and `createHmac` instantiate. Their objects
  have `_options`, `update`, `digest` and, for `Hash`, `copy`, and are `Transform` streams, whose
  state is created when a stream member is first used. Calling the classes directly emits DEP0179
  and DEP0181.
  `digest` returns a `Buffer` for an encoding it doesn't know, as Node does. A second `digest` of
  an `Hmac` returns an empty `Buffer` or string, and a second `digest` of a `Hash` throws
  `ERR_CRYPTO_HASH_FINALIZED`, as in Node.js.
- `createHmac` decodes a string key in `options.encoding`.
- The ciphers are AES with keys of 128, 192 and 256 bits in the modes CBC, ECB, CTR, GCM and CCM,
  AES key wrapping with and without padding, and `chacha20-poly1305`, under the names that
  `getCiphers` lists and OpenSSL's other names for them. OpenSSL's other ciphers throw
  `ERR_CRYPTO_UNKNOWN_CIPHER`.
- `Cipheriv` and `Decipheriv` are the classes `createCipheriv` and `createDecipheriv` instantiate.
  They are `Transform` streams like `Hash`, with `update`, `final`, `setAutoPadding`, `setAAD`, and
  `getAuthTag` or `setAuthTag`. They differ from Node.js in two ways. The decoder for
  `outputEncoding` isn't exposed as the `_decoder` property. With CCM, the first `update` processes
  the whole message. Afterwards, `setAAD` throws `ERR_CRYPTO_INVALID_STATE` and an empty `update` of a
  `Cipheriv` has no effect, where Node.js starts another message with the same nonce.
- `final` of a `chacha20-poly1305` `Decipheriv` fails if `setAuthTag` wasn't called. Node.js returns
  the data without authenticating it if `setAAD` wasn't called either.
- The key of `createHmac`, `createCipheriv` and `createDecipheriv` can be a secret `KeyObject` or, with
  the deprecation warning DEP0203, a secret `CryptoKey`.
- `KeyObject`s are secret, public and private keys. They keep their material private, and have
  `type`, `equals`, `toCryptoKey` and `export`, `symmetricKeySize` for secret keys, and
  `asymmetricKeyType` and `asymmetricKeyDetails` for the others. The asymmetric keys are RSA and
  RSA-PSS keys with moduli of up to 16384 bits, keys on the curves `prime256v1`, `secp384r1`,
  `secp521r1` and `secp256k1`, Ed25519 and X25519 keys, and Diffie-Hellman keys (`dh`) with primes
  of up to 10000 bits. Other types of keys, such as Ed448, X448 and DSA, other curves, curves with
  explicit parameters, and RSA keys with more than two primes or with a public exponent that is
  even, less than 3 or more than 2^33 - 1 are rejected.
- Asymmetric keys are read and exported as PEM, DER, JSON Web Keys and the raw formats, with the
  types `pkcs1`, `spki`, `pkcs8` and `sec1`. `createPublicKey` also accepts a certificate in PEM
  format. Only DER is accepted, where OpenSSL accepts some encodings that are BER but not DER. The
  members of a JSON Web Key have to be consistent, which Node.js doesn't check for RSA and EC keys.
  Private keys are encrypted with AES in CBC mode only. They are decrypted if they are encrypted
  with AES or triple DES in CBC mode, with a key that PBKDF2 or scrypt derived or in the older PEM
  encryption with a `DEK-Info` header. The schemes of PKCS #12 and PKCS #5 version 1.5, such as
  `PBE-SHA1-3DES`, aren't supported.
- `X509Certificate` reads PEM and DER, and `structuredClone` and `postMessage` copy its objects.
  Differences from Node.js:
  - A certificate is rejected if its dates have a time zone offset, fractions of a second or an
    invalid format, or if a name contains a `UniversalString`. Node.js accepts these. Attributes of a
    name that have a type such as `INTEGER`, or that aren't valid UTF-8, are accepted, and Node.js
    rejects them.
  - `ca` and `checkIssued` are `false` for a certificate authority with a `pathLenConstraint` above
    255.
  - `checkIssued` throws `ERR_INVALID_ARG_TYPE` for `undefined` and `null`, and calls with a foreign
    receiver throw `ERR_INVALID_THIS`, where Node.js throws a `TypeError` without a code.
  - `verify` returns `false` for an RSA-PSS signature with different digests for the message and for
    MGF1.
- Diffie-Hellman keys can have the groups `modp1`, `modp2`, `modp5` and `modp14` to `modp18` or
  their own prime. Primes generated with the `add` option never have more than the requested number
  of bits. In Node.js, small ones can.
- The time of a computation with a Diffie-Hellman key depends on the size of the private key, and
  not on its value. The time of generating and testing primes and of decrypting a key file with
  triple DES depends on the secret values.
- `sign`, `verify`, `Sign` and `Verify` support RSASSA-PKCS1-v1_5, RSA-PSS, ECDSA with both values of
  `dsaEncoding`, and, for the one-shot functions, Ed25519. SHAKE digests, X9.31 padding, a `context`
  that isn't empty, and signatures with RSA-PSS keys that have different digests for the message
  and for MGF1 aren't supported. The functions with a callback compute their result on the JS thread and call back in a
  later turn of the event loop. The same applies to `generateKeyPair` and `diffieHellman`.
- The errors for keys and signatures have the codes, `library` and `reason` of OpenSSL's. The
  contents of `opensslErrorStack` can differ.
- `crypto.subtle` is available without `--node-compat` too. It has `digest` for SHA-1, SHA-256,
  SHA-384 and SHA-512, `encrypt` and `decrypt` for AES-CBC, AES-CTR and AES-GCM, `sign` and `verify`
  for HMAC, and `deriveBits` and `deriveKey` for PBKDF2 and HKDF. `generateKey`, and `importKey` and
  `exportKey` with the `raw` and `jwk` formats, support the keys of the three AES algorithms, AES-KW
  and HMAC. `wrapKey` and `unwrapKey` wrap these keys with the four AES algorithms, and `deriveKey`
  derives them. PBKDF2 and HKDF keys are imported with the `raw` format. RSASSA-PKCS1-v1_5, RSA-PSS,
  RSA-OAEP, ECDSA and ECDH with P-256, P-384 and P-521, Ed25519 and X25519 are supported in all
  operations that the specification defines for them, with the `spki`, `pkcs8` and `jwk` formats, and
  `raw` for the public keys of the elliptic curves. Other algorithms and operations reject with a
  `NotSupportedError`. If `derivedKeyType` is HMAC with a `length` of 0,
  `deriveKey` rejects with a `TypeError`, as the specification requires, and Node.js rejects with a
  `DataError`. HKDF's `info` can have any length, and Node.js rejects more than 1024 bytes. The
  `iv` of AES-GCM can have any length except 0, and Node.js rejects fewer than 12 and more than 128
  bytes.
- `pbkdf2`, `scrypt` and `hkdf` validate their arguments and options as Node does, and derive the
  keys of RFC 8018, RFC 7914 and RFC 5869 with the supported digests. scrypt's parameters are
  checked as OpenSSL checks them, including `maxmem`. `argon2` derives the keys of RFC 9106 with its
  three algorithms. Its `associatedData` is limited to 32 bytes, which Node.js doesn't limit, and
  longer data fails with `Deriving bits failed`. The keys are derived on the JS thread, including in
  the callback forms, which call back in a later turn of the event loop. The callback forms of
  `generatePrime` and `checkPrime` do the same.
- Random bytes come from the operating system natively, and from `wasi:random/random` on wasm.
- The callbacks of `randomBytes` and `randomFill` run in a later turn of the event loop, and
  `randomInt`'s in a tick.

### `node:diagnostics_channel`

`channel`, `hasSubscribers`, `subscribe`, `unsubscribe`, `tracingChannel` and `Channel` are
implemented, including `bindStore`, `unbindStore` and `runStores`, and `TracingChannel`'s
`traceSync`, `tracePromise` and `traceCallback`.

- A channel with subscribers or bound stores has the prototype of Node's internal
  `ActiveChannel` class, and `Channel[Symbol.hasInstance]` accepts both prototypes, as in Node.
  `_subscribers`, `_stores`, `name` and `_index` are own data properties that reflect the
  channel's state, but changing them doesn't change it.
- As in Node, a realm holds a channel that has no subscribers or bound stores weakly, so it is
  collected once nothing references it, and its name's entry is removed.
- An exception a subscriber or a store's transform throws is uncaught, so it reaches the
  `uncaughtException` listeners, and the remaining subscribers still run.

The runtime publishes on these channels, with the messages Node.js publishes:

- `http.server.request.start`, `http.server.response.created` and `http.server.response.finish`, for
  requests over sockets and for served requests
- `http.client.request.created`, `http.client.request.start`, `http.client.request.error` and
  `http.client.response.finish`, whichever way the request is sent
- `net.client.socket`, `net.server.socket`, `tracing:net.server.listen` and `udp.socket`. Each served
  request has a new socket, which is published on `net.server.socket`.
- `child_process` and `tracing:child_process.spawn`
- `console.log`, `console.info`, `console.debug`, `console.warn` and `console.error`, with the array of
  arguments, which a subscriber can change before they are formatted
- `undici:request:create`, `undici:client:sendHeaders`, `undici:request:bodySent`,
  `undici:request:headers`, `undici:request:trailers` and `undici:request:error`, for the requests of
  `fetch`, with one request for each redirect that is followed

Tracing libraries such as `@opentelemetry/instrumentation-undici` and Sentry's SDK subscribe to them. The
`request` of the `undici:*` messages has the properties of undici's `Request` and its `addHeader`
method. Headers that a subscriber adds or changes until `undici:client:sendHeaders` is published are
sent. The `undici:*` messages differ from Node.js's in these points:

- The host connects, so `undici:client:sendHeaders` and `undici:request:bodySent` are also published
  for a request whose connection fails. The `socket` of `undici:client:sendHeaders` has a
  `remoteAddress` only if the URL's host is an IP address.
- The `body` of a request with a body is an empty object.
- Messages have the async context of the `fetch` call. In Node.js, those about the response have the
  context of the request that opened the connection.
- A `fetch` call is only observed if one of the channels has a subscriber when it is made. The body of
  an observed response is read ahead of its consumer, up to 8 chunks, so that
  `undici:request:trailers` is published for a small body that isn't read.

### `node:events`

`EventEmitter`, the module's `default` export, keeps an emitter's listeners in `_events`,
`_eventsCount` and `_maxListeners`, as Node does. Its static members (`defaultMaxListeners`,
`errorMonitor`, `captureRejectionSymbol`, `captureRejections`, `usingDomains`, `init`) are also
named exports. `getEventListeners`, `getMaxListeners`, `setMaxListeners` and `listenerCount` are
implemented, as are `once` and `on`, for emitters and `EventTarget`s. `on`'s `highWaterMark` and
`lowWaterMark` options call the emitter's `pause` and `resume` if it has them.
`addAbortListener` and `EventEmitterAsyncResource` are implemented.

- Exceeding the listener limit emits a `MaxListenersExceededWarning`, whose `emitter`, `type` and
  `count` are the emitter, the event and the number of listeners.
- An `EventTarget` emits a `MaxListenersExceededWarning` with the `target`, `type` and `count`
  once `addEventListener` gives it more listeners for a type than its limit, and again only after
  `setMaxListeners` sets a new limit. A target's limit is `defaultMaxListeners` as it was when the
  target was created, and 0 for an `AbortSignal`, which disables the warning. Listeners that event
  handler attributes such as `onmessage` add count toward the limit, but adding one doesn't emit
  the warning. Node's weak listeners, which its internal `kWeakHandler` option adds, aren't
  implemented.
- An exception an `EventTarget` listener throws is rethrown in a later tick, where it reaches
  `uncaughtException`. The remaining listeners still run.
- With the `captureRejections` option, a promise a listener returns that rejects emits `error`
  in a later tick, or calls the emitter's `Symbol.for('nodejs.rejection')` method if it has one.
  The static `EventEmitter.captureRejections` is a constant `false`.
- An emitter has the own symbol-keyed properties `kCapture` and `shapeMode`, as in Node.

### `node:process` and `process`

`process` is an `EventEmitter`, and `node:process`'s `default` export, with its properties as named
exports.

- `env` and `argv` read the host's environment and arguments on first use after the runtime starts
  or resumes from a Wizer snapshot. On wasm they come from `wasi:cli/environment`. Assigning
  either replaces it until the next resume. `env` converts the values assigned to it to strings.
  `argv` is the program, followed by the entry module's path if it has one.
- `nextTick(callback, ...args)` queues the callback in a tick queue, which runs before the
  promise reactions and other microtasks each time they run. Ticks queued by microtasks run once
  the microtasks are done. As in Node, an ES module entry runs its first promise reactions before
  its ticks. A tick runs with the async context current when it was queued.
- When a script runs as a command, the process emits `beforeExit` once the event loop has no work
  left, runs the loop again if a listener queued work, and emits `exit` with the exit code at the
  end. An exception nothing caught, including one the entry script's top level throws, or a
  rejection nothing handled, goes to the `uncaughtException` or `unhandledRejection` listeners, and
  without one ends the process with exit code 1 after printing the `util.inspect` of the error,
  followed by the Node.js version. The file, source line and caret that Node.js prints first are
  left out. A rejection with a reason that isn't an error is handled as an
  `UnhandledPromiseRejection` error with the code `ERR_UNHANDLED_REJECTION`, and
  `--unhandled-rejections` selects the other modes of Node.js. An `uncaughtException` listener that
  throws ends it with exit code 7. If the entry module's top-level `await` never settles, the
  process prints a warning, without the location Node.js adds, and exits with code 13, unless
  `process.exitCode` is set to a code other than 0. `setUncaughtExceptionCaptureCallback` is
  implemented. A promise that gets a handler after its rejection was reported emits
  `rejectionHandled`, or a `PromiseRejectionHandledWarning` if nothing listens.
- When an instance resumed from a snapshot calls the application's `run` function, `beforeExit` and
  `exit` are emitted once `run` has settled successfully and its async work is done, and
  `process.exitCode` is the exit code. Timers don't keep the instance running at that point,
  including those `beforeExit` listeners start.
- `config` holds the `target_defaults` and `variables` fields test suites probe.
- `exit(code)` emits `exit`, flushes stdout and stderr, and exits with `code`, `process.exitCode`,
  or 0. `exitCode` accepts the values Node accepts.
- `emitWarning` follows Node: it emits `warning` in a tick, and prints the warning to stderr, the
  first one followed by Node's hint about `--trace-warnings` or `--trace-deprecation`.
- `getBuiltinModule` returns a builtin module's namespace.
- `stdout` and `stderr` are `Writable` streams that write synchronously. A write that fails, for
  example because the pipe is closed, emits `error`. Ending or destroying them doesn't close the
  descriptor. Their `isTTY` is `true` for a terminal and `undefined` otherwise.
- `hrtime`, `hrtime.bigint` and `uptime` read the monotonic clock.
- `getActiveResourcesInfo()` lists `Timeout` for each referenced `setTimeout` and `setInterval`
  timer and `Immediate` for each referenced `setImmediate` whose callback hasn't started. Sockets,
  servers and pending fs requests aren't listed.
- `cwd()` and `chdir()` use the process's working directory, which WASI emulates in the guest.
  `cwd()` throws `ENOENT` if the directory was removed, but the functions that resolve relative
  paths, such as `path.resolve`, use `/` then, where Node.js throws `ENOENT` too. `chdir()` throws
  `ERR_BLOCKING_NOT_ALLOWED` where [blocking isn't allowed](#synchronous-host-io).
- Natively on Unix, a listener for a signal event such as `SIGTERM` or `SIGINT` replaces the
  signal's default action and is called with the signal's name and number. Removing the last
  listener restores the previous action. As in Node.js, such listeners don't keep the process
  running, and adding one for `SIGKILL` or `SIGSTOP` throws `EINVAL`. A listener is called only
  while the event loop in which it was added runs, which for a served request is the request's.
  Listeners for `SIGILL`, `SIGFPE` and `SIGSEGV` are never called. On wasm, listeners for signal
  events are never called.
- `Object.defineProperty` on `env` throws `ERR_INVALID_OBJECT_DEFINE_PROPERTY` unless the descriptor
  is a configurable, writable and enumerable data property, as in Node.js.
- Setting or deleting `process.env.TZ` changes the time zone, as in Node.js.
- `process.allowedNodeEnvironmentFlags` is an empty `Set`, since `NODE_OPTIONS` isn't read.
- `structuredClone(process.env)` and `structuredClone(process.argv)` throw a `DataCloneError`,
  because both are proxies. Node.js clones them.
- `execArgv` is the Node.js runtime flags (see [Runtime flags](#runtime-flags)), and `title` is
  `starlingmonkey` unless `--title` sets it. `binding(name)` returns the binding objects of
  [Internal modules](#internal-modules).
- `memoryUsage()` reports the size of SpiderMonkey's heap as `heapTotal` and its size in use as
  `heapUsed`, which counts the whole nursery. `external` and `arrayBuffers` are 0. `rss` is the
  size of the linear memory on wasm, and 0 natively. `constrainedMemory()` is 4 GiB on wasm, the
  size of a 32-bit address space, and 0 natively, as in Node.js without a limit.
  `availableMemory()` returns how much the linear memory can still grow on wasm, and how much the
  engine's heap can still grow natively. `resourceUsage()` reports `rss` as `maxRSS`. Its other figures,
  `cpuUsage()` and `threadCpuUsage()` are 0.
- `report.getReport()` returns the header, the JavaScript stack and figures of the heap. The other
  sections, among them the environment variables, are empty. `header.glibcVersionRuntime` is missing.
  `report.writeReport` is a stub.
- `loadEnvFile(path)` reads the file synchronously, and throws `ERR_BLOCKING_NOT_ALLOWED` where
  [blocking isn't allowed](#synchronous-host-io), unless the file is [embedded](#embedded-files).
- `mainModule` is the entry script's module if that is a CommonJS module, and `undefined` otherwise.
  `exit()` ends the process with `reallyExit()`, which libraries replace. `_getActiveHandles()` and
  `_getActiveRequests()` return empty arrays.
- `pid` is 1 and `ppid` 0 on wasm. `umask()` is `0o022`. `getuid()`, `geteuid()`, `getgid()` and `getegid()` return the process's IDs
  natively, and 0 on wasm, where WASI has no users. `kill()` sends signals natively, and throws
  `ENOSYS` on wasm (see [`node:child_process`](#nodechild_process)).
- These are stubs: `dlopen`, `execve`, `getgroups`, `initgroups`, `setegid`, `seteuid`, `setgid`,
  `setgroups` and `setuid`.

### `node:module`

`Module` is the `default` export. `createRequire`, `isBuiltin`, `builtinModules`,
`syncBuiltinESMExports` (which does nothing), `getSourceMapsSupport`, `setSourceMapsSupport`,
`findSourceMap`, `_cache`, `_load`, `_resolveFilename`, `_resolveLookupPaths`, `_findPath`,
`_nodeModulePaths`, `_initPaths`, `_preloadModules`, `globalPaths`, `constants`, `wrap` and
`wrapper` are implemented, as are
`module.require`, `module.load` and `module._compile` (see [CommonJS](#commonjs)). `globalPaths`
starts with the entries of `NODE_PATH`, and a bare specifier that no `node_modules` directory has is
looked up in each of them, as in Node.js. A bare specifier is also looked up in the directories
added to `module.paths`, but removing entries from it has no effect. `Module._extensions` has
loaders for `.js`, `.json` and `.node` files, and `require` also tries the other extensions
registered in it. Replacing `wrap` or `wrapper` doesn't change how modules are compiled. The rest is
stubs. `Module.prototype.parent` reads and writes the parent kept in the module's Rust state, so the
module has no property JavaScript can see for it, as in Node. Assigning `parent` on an object
without that state gives the object its own.

- `require` resolves a specifier without calling `Module._resolveLookupPaths` and
  `Module._findPath`, unless one of them was replaced. If the lookup with them fails then, the
  specifier is resolved as if they weren't replaced. `_findPath` doesn't use
  `Module._pathCache`.
- There is no compile cache. `enableCompileCache()` returns the status `DISABLED`,
  `getCompileCacheDir()` returns `undefined`, and `flushCompileCache()` does nothing.
- Source maps aren't loaded. `setSourceMapsSupport` and `process.setSourceMapsEnabled` change what
  `getSourceMapsSupport` and `process.sourceMapsEnabled` return, but stack traces aren't mapped, and
  `findSourceMap` returns `undefined`.

The legacy internal modules `_stream_duplex`, `_stream_passthrough`, `_stream_readable`,
`_stream_transform` and `_stream_writable` are the `stream` classes. `_http_agent`,
`_http_client`, `_http_common`, `_http_incoming`, `_http_outgoing` and `_http_server` hold the
`http` classes and helpers Node.js exports from them. Their other exports are stubs. The
`internal/` modules exist with `--expose-internals` (see [Internal modules](#internal-modules)).

### `node:async_hooks`

`AsyncLocalStorage` and `AsyncResource` keep their stores in an async context: a frame holding
each `AsyncLocalStorage`'s store, as in Node's `AsyncContextFrame` implementation. Setting a store
replaces the context with a copy that holds it, and `disable()` removes the store from the current
frame. Promise reactions, `process.nextTick` and
`queueMicrotask` callbacks, timers and other event-loop tasks capture the context current when
they are created, and run with it. Event listeners run with the context current when the event is
emitted.

- `run`, `exit`, `getStore`, `enterWith`, `disable`, `withScope`, `AsyncLocalStorage.bind`,
  `AsyncLocalStorage.snapshot`, and the `defaultValue` and `name` options are implemented.
  `AsyncLocalStorage.bind` and `AsyncLocalStorage.snapshot` bind through a new `AsyncResource`,
  as in Node.
- `AsyncResource`'s `runInAsyncScope`, `bind`, `asyncId`, `triggerAsyncId` and `AsyncResource.bind`
  are implemented. `emitDestroy` does nothing. A bound function has the deprecated
  `asyncResource` accessor, which emits `DEP0172`.
- `executionAsyncId()` returns 1, `triggerAsyncId()` returns 0, and `executionAsyncResource()`
  returns the same empty object on every call. `createHook` returns a hook with working `enable` and
  `disable` methods, but never calls its callbacks. The first call of `enable` warns about this, since
  packages that keep a context with hooks, such as `cls-hooked`, lose it.
- Natively, jobs that off-thread work queues, such as the reactions to `WebAssembly.compile`'s
  promise, run without a context.
- If the condition of a breakpoint creates reactions to settled promises, those reactions and the
  ones queued before the condition ran can run with another reaction's context.

### `node:domain`

`create`, `createDomain`, `Domain`, `active` and `_stack` are implemented, as are a domain's
`run`, `enter`, `exit`, `add`, `remove`, `bind`, `intercept`, `_errorHandler` and `members`, and
the `domain`, `domainEmitter`, `domainBound` and `domainThrown` properties of the errors a domain
handles. As in Node.js 24, domains have no `dispose` or `parent`.

- Loading the module makes `process.domain` an accessor, sets `EventEmitter.usingDomains`, and
  makes `process` keep Node's `domainUncaughtExceptionClear` as its first `uncaughtException`
  listener. Loading it while `process.setUncaughtExceptionCaptureCallback` set a callback throws
  `ERR_DOMAIN_CALLBACK_NOT_AVAILABLE`, and setting one afterwards throws
  `ERR_DOMAIN_CANNOT_SET_UNCAUGHT_EXCEPTION_CAPTURE`.
- The async context holds the domain `process.domain` is when it is set. Timers, immediates,
  `process.nextTick` callbacks, promise reactions, I/O callbacks and
  `AsyncResource.runInAsyncScope` run with the domain of the context they captured entered, and
  exit it afterwards. `Timeout`, `Immediate` and `AsyncResource` objects created while a domain
  is active get it as their `domain`. Promises don't.
- Emitters created while a domain is active get it as their `domain`. Once the module is loaded,
  `emit` on an emitter with a domain calls the listeners with the domain entered, and emits an
  `error` event without listeners on the domain.
- An exception nothing caught goes to the `_errorHandler` of `process.domain` while a domain with
  `error` listeners is entered, instead of to `uncaughtException`, and
  `process.hasUncaughtExceptionCaptureCallback()` returns `true`. Whether a domain has `error`
  listeners is checked when the exception is uncaught. A rejection nothing handles is emitted on
  the domain it was rejected in. An exception a `queueMicrotask` callback throws is handled after
  the callback exited its domain, as in Node.js.
- `active` and `_stack` are accessors of the module object. `_stack` returns a new array of the
  entered domains on each read. The named exports `active` and `_stack` of the ES module keep the
  values they had when the module was loaded.

### `node:buffer` and `Buffer`

`Buffer` is installed on every global. A `Buffer` is a `Uint8Array` whose prototype is
`Buffer.prototype`, which inherits from `Uint8Array.prototype`, and `Buffer`'s methods accept plain
`Uint8Array`s as `this`. `Buffer(...)` and `new Buffer(...)` behave as `Buffer.from` and
`Buffer.alloc`, and emit DEP0005 once, unless called from a module in `node_modules`.
`Buffer[Symbol.species]` is a constructor that creates `Buffer`s without the warning, which the
`Uint8Array` methods such as `map` use. A `Buffer` of a resizable `ArrayBuffer` created without a
length follows the buffer's length. The encodings are `utf8`, `utf16le`, `latin1`, `ascii`, `base64`, `base64url`
and `hex`, with Node's aliases. Decoding is lenient as in Node: base64 skips characters outside
both alphabets and stops at `=`, hex stops at the first pair that isn't hex, and both read only
the low byte of each UTF-16 code unit.

- The methods validate and convert their arguments as Node's `lib/buffer.js` does, including the
  order of the checks and which error codes they throw.
- `Buffer.copyBytesFrom`, the `parent` and `offset` getters, and the `utf8Slice`-style and
  `utf8Write`-style methods exist, and the `Uint` spellings of the read and write methods are the
  same functions as the `UInt` ones.
- `kMaxLength` and `constants.MAX_LENGTH` are 9007199254740991, as in Node.js, and the size
  checks report that bound. The runtime creates buffers of at most 2147483647 bytes. A larger size
  fails with the error Node.js throws when the allocation fails: a `RangeError` with the message
  `Array buffer allocation failed`, or `ERR_MEMORY_ALLOCATION_FAILED` where Node.js creates the
  buffer with `createUnsafeBuffer`.
- No pool backs small buffers: `Buffer.allocUnsafe` and `Buffer.from` of a string create a
  buffer with an `ArrayBuffer` of its own, whose `byteOffset` is 0. `Buffer.poolSize` is 65536,
  as in Node.js, and has no effect.

`atob` and `btoa` are the globals. `isUtf8`, `isAscii`, `transcode`, `constants`, `kMaxLength`,
`kStringMaxLength`, `INSPECT_MAX_BYTES` and `SlowBuffer`, which emits DEP0030, are implemented. `transcode` converts between UTF-8,
UTF-16LE, Latin-1 and ASCII as Node.js's ICU-based implementation does. `Blob` and `File` are
the globals, which implement the File API's `Blob` and `File` without `textStream()`, with and
without `--node-compat`. `resolveObjectURL` is a stub.

### `node:http` and `node:https`

Servers serve the runtime's incoming requests, or accept HTTP/1.1 connections themselves.
Clients write HTTP/1.1 to sockets, or send requests through the runtime's HTTP client, which also
serves `fetch` (see "For clients" below). `Server`, `createServer`, `IncomingMessage`,
`OutgoingMessage`, `ServerResponse`, `ClientRequest`, `request`, `get`, `Agent`, `globalAgent`,
`METHODS`, `STATUS_CODES`, `validateHeaderName` and `validateHeaderValue` are implemented. The
rest of the modules are stubs.

- `Server` extends `net.Server`. Its options are validated and stored as Node.js stores them.
- `listen()` depends on how the runtime runs:
  - When the CLI runs a script as a command with `--node-http-listen`, `listen()` is
    `net.Server`'s, and the server handles the connections it accepts, as described below.
  - Otherwise, `listen()` adds a `fetch` event listener: with `--serve` natively, and in a
    `wasi:http` component. A request goes to the listening server whose port is the request URL's,
    or else to the first server that listened. When the CLI runs a script as a command without
    `--node-http-listen`, nothing serves requests, and `listen()` emits an
    `ERR_SERVE_MODE_REQUIRED` error. In a component without a `wasi:http/handler` export,
    `listen()` throws that error, which fails the build when the top level listens. A server that
    listens while the component is built emits `listening` then.
- A server of `https.createServer` extends `tls.Server`. With `--node-http-listen` it accepts TLS
  connections itself (see [`node:tls`](#nodetls)). Otherwise the host terminates TLS for the requests
  it serves, and the TLS options are only checked.
- `setHeaders` sets the headers of a `Headers` or `Map`, and `writeHeader` is `writeHead`. The first
  `write` or `end` calls `writeHead` through the response, so a patched `writeHead` sees implicit
  headers too. As in Node.js, the headers `writeHead` is given are sent without being set, so
  `getHeader` doesn't return them, unless a header was set before.
- Header values given to `setHeader`, `appendHeader`, `writeHead`, `addTrailers` and
  `writeInformation` are checked leniently, with only NUL, CR, LF and characters above `0xff`
  invalid, for a message whose `httpValidation`, or its server's, is set and isn't `'strict'`,
  and otherwise for one whose `insecureHTTPParser`, or its server's, is `true`, or with
  `--insecure-http-parser`, as in Node.js's `_isLenientHeaderValidation`.
- A `ServerResponse` that doesn't respond to a served request writes HTTP/1.1 to the socket it is
  assigned with `assignSocket`, and queues what it writes in `outputData` until then, as in
  Node.js. The `data` of each entry is a `Buffer` of the bytes written.

The own data properties that Node's constructors give `IncomingMessage`, `OutgoingMessage`,
`ServerResponse` and `ClientRequest` objects, and those of emitters and readable streams, are
created in Node's order from `js::object::PropertyTemplate`s. The messages that the module creates
itself, for the requests a server parses or serves, their responses, and the responses of client
requests, get their properties defined with the values of the request or response head. Objects
that a constructor is given, including those of the `IncomingMessage` and `ServerResponse`
classes a server is created with, get them assigned, as in Node.js. Other shape details:

- `headersSent`, `socket`, `connection`, `closed`, `errored`, the `writable*` getters and the
  `kHighWaterMark` symbol property of an `OutgoingMessage` are accessors over its Rust state.
  `statusCode` and `statusMessage` are data properties of `ServerResponse.prototype`, as in
  Node.js.
- An `IncomingMessage`'s `headers`, `trailers`, `headersDistinct` and `trailersDistinct` are built
  from the header and trailer lines when they are first read.
- The `parser` of a connection or of a client request's socket is a `ParserHandle`. A client
  request's parser is reused by a later request once it is freed, as in Node.js.
- An agent's own data properties `requests`, `sockets`, `freeSockets` and `totalSocketCount`
  hold its pools, as in Node.js.
- A served request's socket has the server as its `server` property, as an accepted socket has in
  Node.js. It gets the own properties of an emitter, such as `_events`, once `_events` is first
  read or set, which adding a listener does.

A server that accepts connections itself handles each connection's requests as Node.js does:

- Request heads are parsed with `httparse` and checked as `llhttp` checks them in its strict mode:
  methods of `METHODS`, URLs of visible ASCII characters, HTTP/0.9, 1.0, 1.1 and 2.0, header names
  of token characters, header values without control characters other than a tab, CRLF line ends,
  and at most `maxHeadersCount` (by default 1000) header lines in at most `maxHeaderSize` (by
  default 16 KiB) bytes. With `insecureHTTPParser`, an `httpValidation` of `'relaxed'` or
  `'insecure'`, or `--insecure-http-parser`, the parser is lenient as `llhttp` is with its lenient
  flags: header values can have control characters, start lines can have any HTTP version, lines can
  end with a line feed alone, a line that starts with a space or a tab continues the header before
  it, a request can have both `Transfer-Encoding` and `Content-Length`, and data after a request
  that closes the connection is ignored. `'relaxed'` relaxes more than `llhttp` does. Bodies are
  framed by `Content-Length` or chunked transfer coding, with trailers. A parse error has `llhttp`'s
  `code`, `reason` and the position it reports as `bytesParsed`, and `rawPacket`. It is emitted as
  `clientError`, and without listeners the server responds with a 400, 408, 413 or 431 and destroys
  the socket. Data after a request that closes the connection is an `HPE_CLOSED_CONNECTION` error.
- `maxHeaderSize` limits all bytes of a message's head. Node.js counts only the URL or reason phrase
  and the header names and values, so it accepts slightly longer heads. `maxHeadersCount` also
  limits `rawHeaders`, which in Node.js has every received line if the head has fewer than 32 lines.
- `rawHeaders` keep the names as received, and `headers` join duplicates as Node.js does
  (`joinDuplicateHeaders` included). `headersDistinct`, `trailersDistinct` and `trailers` are
  set.
- Connections are kept alive and requests can be pipelined: responses are written in the order of
  their requests. `requireHostHeader`, `maxRequestsPerSocket` (with `dropRequest`),
  `Expect: 100-continue` (with `checkContinue`), other expectations (with `checkExpectation`),
  and `upgrade` and `connect` with the socket and the bytes after the head (with
  `shouldUpgradeCallback`) behave as in Node.js. The socket's `setEncoding` throws
  `ERR_HTTP_SOCKET_ENCODING`.
- `headersTimeout` and `requestTimeout` are checked every `connectionsCheckingInterval`
  milliseconds, and a request that exceeds them gets a 408. Between requests, a connection times
  out after `keepAliveTimeout` plus `keepAliveTimeoutBuffer` milliseconds. `timeout` and
  `setTimeout` apply to the connections accepted later.
- Responses have Node.js's wire format: the headers set, then `Date` unless `sendDate` is false,
  `Connection` and `Keep-Alive`, and `Content-Length` when `end` is given the whole body before
  the head was stored, or chunked transfer coding otherwise. Responses to `HEAD` requests and
  responses with status 1xx, 204 or 304 have no body. `writeContinue`, `writeProcessing`,
  `writeEarlyHints` and `writeInformation` write informational responses, and `addTrailers` adds
  trailers to a chunked response. The head is encoded as Node.js encodes it, as UTF-8 when it is
  sent with a string body chunk in UTF-8 and as Latin-1 otherwise. `cork` and `uncork` cork the
  socket, and `writableLength`, `writableHighWaterMark`, `writableCorked`, `closed` and `errored`
  are Node.js's.
- `close()` destroys the connections without a request in progress, as Node.js does, except for
  those that haven't received a complete request, as `closeIdleConnections` does. A connection
  whose response finishes after `close()` is destroyed if it is still without a request 500
  milliseconds later, where Node.js waits for the client or `keepAliveTimeout`.
  `closeAllConnections` and `closeIdleConnections` destroy the connections.
- After it passes a request body chunk or trailers to the request, the server runs the tick queue,
  as Node.js does for a TCP socket. The microtasks don't run then, so their effects can come
  after events Node.js emits after them, such as a `clientError` for a later pipelined request.

For served requests:

- The server handles a served request like one it accepted itself: with the `IncomingMessage` and
  `ServerResponse` classes and the options it was created with, `Expect` headers with
  `checkContinue` and `checkExpectation`, `Host` checks, `dropRequest`, and with the events, the
  buffering and the callbacks of Node.js's streams. The difference is the request's socket, which
  passes the response's status, headers, body and trailers to the host instead of writing them as
  HTTP/1.1.
- Every request has a new socket, and the server emits `connection` with it. The socket closes once
  the response finished, whether or not the client's connection is kept alive, and the
  `Connection` header of a response has no effect on the client's connection.
- The socket of a request has the client's `remoteAddress`, `remotePort` and `remoteFamily`
  natively. On wasm they are `undefined`, as for a closed socket in Node.js, since `wasi:http`
  doesn't report the client's address. `localPort` is the port of the request's URL, `encrypted`
  is `true` for `https:` URLs, and `localAddress` is `undefined`. `destroy`, `destroySoon`, `end`,
  `setTimeout`, `cork`, `uncork`, `bytesRead` and `bytesWritten` work. `setNoDelay`, `setKeepAlive`,
  `ref` and `unref` have no effect, and `write` throws, since the host writes the response.
- `https.createServer` returns a server that serves requests like those of `http.createServer`. The
  host terminates TLS. Servers of [`node:http2`](#nodehttp2) serve requests too, as streams.
- `listen` with the port 0 picks a free port of the instance's servers, starting at 49152, and
  `listen` with the port of another server emits `EADDRINUSE`. `address()` returns the port. No
  server is reachable at such a port, since the host determines where it accepts connections.
- `req.url` is the path and query as the host reports them. `wasmtime serve` and `--serve` pass
  them on as the client sent them. The names in `rawHeaders` are lowercase if the host reports them
  that way, as `wasi:http` does, and `httpVersion` is `1.1`. A `wasi:http` host passes the host as
  the request's authority, which becomes its `host` header.
- A request with an `Upgrade` header, or a `CONNECT` request, gets a 501 response when the server
  has `upgrade` or `connect` listeners, since served requests have no connection to give them.
  Without such listeners it is a `request` event.
- `writeContinue`, `writeProcessing`, `writeEarlyHints` and `writeInformation` check their arguments
  and call their callbacks, but no informational response is sent. The host sends a
  `100 Continue` itself if the client expects it.
- A request without a `Content-Length` that isn't a `GET` or `HEAD` request and has a `Content-Type`
  has the header `Transfer-Encoding: chunked`, whether or not the client sent it. `wasi:http` hosts
  leave the header out, and `body-parser`, `multer` and other packages would ignore the body.
- The host frames the response, so `Connection`, `Keep-Alive` and `Transfer-Encoding` headers set on
  it are left out. The body of a response that `end` completes before anything was sent is passed on
  whole, with its length, and the body of any other response is streamed, with the `Content-Length`
  that was set, or chunked. A response's status must be from 200 to 599, since the host's responses
  can't have other statuses.
- Response trailers are passed to the host. HTTP/1.1 hosts based on `hyper`, such as
  `wasmtime serve` and `--serve`, send them only if the request has a `TE: trailers` header.
- With `--node-compat`, the event loop of a request keeps running after its response was sent until
  it has no work left, so timers, client requests and other work a handler started finish. This
  includes unreferenced work other than timers, so a socket opened while one request was handled, such
  as that of a database client created on first use, works for later requests. `--waituntil-timeout`
  ends all this work once no request was in progress for that long. A socket that was open then fails
  with `ECONNRESET` when it is written to.
- On wasm, timers run while something else keeps the instance alive: a request, `waitUntil` work, or
  other work that isn't finished, such as an open socket. By themselves:
  - Timers of the script's top level, `setInterval` timers and unreferenced timers don't keep an
    instance alive.
  - The `setTimeout` timers a request leaves behind keep it alive for up to 200 ms in total per
    request, including timers that such timers start. `--timers-timeout` sets another limit. The
    timeout of a client request that isn't sent yet counts as such a timer.

  Afterwards, timers wait until something else keeps the instance alive again, such as the next
  request. They are lost if the host drops the instance. Without `--node-compat`, the timers of a
  request end with its `waitUntil` work, and timers of the top level behave as described here.
- `wasmtime serve` keeps an instance as long as other work is left, such as an open socket.
  `--idle-instance-timeout` doesn't apply to such
  an instance, and an instance that reached `--max-instance-reuse-count` (by default 128 requests)
  isn't dropped while it has work. Set wasmtime's `--post-return-timeout`, which drops an instance
  once it had no request for that long, for applications that keep sockets.
- `wasmtime serve` starts another instance if a request arrives while an instance has work to run,
  even if the instance can serve requests concurrently. That includes timers and other work left
  from earlier requests, so requests a client sends one after the other can reach different
  instances. State kept in memory, such as `express-session`'s default store or the sessions of
  `socket.io`, isn't shared between them.
- When a client disconnects, the request emits `aborted`, the response `close`, and the request
  `error` with the code `ECONNRESET`, unless it was read completely, and `close`, as in Node.js. That
  also happens when a request exceeds `--dispatch-timeout`. A `wasi:http` host reports a disconnect
  only through the streams of the bodies: at once while the request's body is read or the
  response's body is written, and within a second while a started response is idle. Before
  the head of the response was sent, a disconnect isn't noticed on wasm unless the request has a
  body that is still being received.
- Destroying a request before it ended, its socket, or its response, before the response's head was
  sent, results in a 500 response, where Node.js closes the connection. Destroying them later ends
  the response as incomplete.
- An exception or a rejection nothing handles while a request is served is reported, and the
  request gets a 500 if the response's head wasn't sent, where Node.js ends the process. With an
  `uncaughtException` or `unhandledRejection` listener, the listener has to respond. If the error
  comes from code that runs on another request's event loop, such as a handler that got data from a
  socket opened by an earlier request, the request that failed is known only if no other is being
  served. Otherwise the error is only reported, and the request ends with the client's or
  `--dispatch-timeout`'s time limit.
- `headersTimeout`, `requestTimeout`, `keepAliveTimeout`, `maxHeaderSize`, `maxHeadersCount`,
  `maxRequestsPerSocket`, `noDelay`, `keepAlive` and `insecureHTTPParser` have no effect on how
  requests are received, since the host accepts the connections and parses the requests.

A client request writes HTTP/1.1 to a socket and parses the response the socket reads, as
Node.js's `ClientRequest` does. A socket created by an agent or a request without one has one of
three connections:

- An `http:` request in a script the CLI runs as a command, natively or on wasm, gets a
  `net.Socket` with a TCP connection.
- An `https:` request with an option that the runtime's HTTP client can't honor gets a
  `tls.TLSSocket` of [`node:tls`](#nodetls), in every mode. On wasm, the host has to grant
  `wasi:sockets` for it. These options are `ca`, `cert`, `key`, `pfx`, `crl`, `ciphers`,
  `minVersion`, `maxVersion`, `secureProtocol`, `secureOptions`, `secureContext`, `sigalgs`,
  `ecdhCurve`, `ALPNProtocols`, `checkServerIdentity`, `socket` and `session`, of the request or its
  agent. A request with `rejectUnauthorized: false` (or `NODE_TLS_REJECT_UNAUTHORIZED=0`), `family`,
  `localAddress`, or a `servername` other than its host gets one too, but uses the runtime's HTTP
  client if the host denies the connection. That client ignores these options and always verifies the
  server's certificate for the request's host.
- Every other request gets a `net.Socket` whose requests are sent by the runtime's HTTP client,
  reqwest natively and `wasi:http` on wasm. These are the other requests to `https:` URLs, and
  every `http:` request while the runtime serves requests, with `--serve` or in a `wasi:http`
  component, including Spin, whose host may not grant `wasi:sockets`.

A socket from the `createConnection` option, an agent's `createConnection` or an agent's `addRequest`
is used as it is. Packages that pass a socket of `net.connect` or `tls.connect`, such as `ws` and `https-proxy-agent`,
use TCP in every mode, if the host grants it.

A request behaves as in Node.js:

- It gets its socket from `agent.addRequest`, from the `createConnection` option, or from
  `net.createConnection` without an agent and without `createConnection`, all called by name,
  so agents and options can replace them. `onSocket` assigns the socket in the tick queue, and the
  request emits `socket`, writes its queued header block and body, and parses the response with
  the parser of the server's requests in response mode (see above). Its `rawHeaders` keep the
  names as received, and `statusMessage` is the reason phrase as received.
- The header block is Node.js's, from `_storeHeader`: the headers in the order they were set, with
  `Host` (unless `setHost` is `false`), `Authorization` for `auth`, and `Connection`, and
  `Content-Length` or chunked transfer coding as the method and `end()` allow. `headers` given as
  an array is sent as given, `uniqueHeaders` sends the values of its headers on one line, and
  `setDefaultHeaders: false` leaves out `Connection`, `Content-Length` and `Transfer-Encoding`.
  The request target is `path` as given, and nothing is added or normalized.
- A response with status 100 emits `continue`, and every informational response but 101 emits
  `information`. A response with status 101 and `Upgrade`, or any response to a `CONNECT`
  request, emits `upgrade` or `connect` with the response, the socket and the bytes after the
  head, and destroys the socket without listeners. Responses to `HEAD` requests and with status
  304 have no body, and a response without `Content-Length` or chunked transfer coding ends when
  the connection closes. `maxHeaderSize` (by default 16 KiB), `maxHeadersCount`,
  `insecureHTTPParser`, `httpValidation` and `joinDuplicateHeaders` apply to the response's head.
  A listener that throws while the response's head or body is handled throws an uncaught
  exception, and the parser fails the bytes that follow.
- Errors before a response are `error` events, such as `ECONNRESET` "socket hang up" when the
  connection closes, and the parser's errors with `llhttp`'s codes. A response whose connection
  closes before it is complete is destroyed with `ECONNRESET` "aborted". `timeout`, `setTimeout`,
  `setNoDelay`, `setSocketKeepAlive` and `signal` work on the socket, as in Node.js.
- An `Agent` keeps sockets per connection name from `getName`, creates them with
  `createConnection` up to `maxSockets` per name and `maxTotalSockets` in all, and queues the
  requests that find none in `requests`. With `keepAlive`, a socket whose response ended goes to
  `freeSockets`, up to `maxFreeSockets` per name, with the agent's `timeout` or the response's
  `Keep-Alive` timeout less `agentKeepAliveTimeoutBuffer`, and is given to the next request in
  `scheduling` order, whose `reusedSocket` is then `true`. A free socket doesn't keep the event
  loop alive, and is destroyed if it receives data. `http.globalAgent` keeps connections alive
  with a timeout of 5 seconds, as in Node.js, and assigning `http.globalAgent` replaces the
  default agent of later requests. Queued requests don't keep the async context they were
  created in. `proxyEnv` and the environment's proxy settings have no effect.
- An `https.Agent` caches the sessions of its `tls.TLSSocket`s for up to `maxCachedSessions` names. A
  request with its own `checkServerIdentity` doesn't share a connection or a session with other
  requests, as in Node.js. The agent doesn't emit `keylog`.
- `socketPath` is passed to `createConnection` as `path`, where `net` refuses it, since `net` has
  no IPC sockets. `localAddress`, `family` and `lookup` reach `net.connect`.

The runtime's HTTP client restricts what a request and its response can express:

- The runtime parses the header block and body written to the socket, and sends them with the HTTP
  client. A request is sent when its header block and the bytes written with it reach the socket. A
  body of up to 256 KiB with a `Content-Length` that is written at once is sent whole, and any other
  body is streamed, with backpressure from the host. The response can arrive before the body ends. If
  the host stops reading the body, the rest is dropped.
- The host manages the actual connections and TLS, so the socket only stands for a sequence of
  requests to one origin. `connect` and `secureConnect` don't mean that the server was reached. A
  failure to connect is an `error` after `connect`. The socket has no local address, and has a remote
  address if the host is an IP address. An `https:` socket has `encrypted` and `authorized` set, but
  no other property of a `tls.TLSSocket`. The host always verifies the server's certificate. On
  wasm, it doesn't trust the certificates of `NODE_EXTRA_CA_CERTS` or `tls.setDefaultCACertificates`.
- `lookup` is called, and its errors and the addresses blocked by `blockList` fail the request, but
  the host looks the name up itself. `localAddress` and `family` have no effect for `http:`.
- The `Connection`, `Keep-Alive`, `Proxy-Connection`, `Transfer-Encoding` and `Upgrade` headers
  aren't sent. On wasm, the host sets `Host` to the host and port of the request's options, so a
  `Host` header with another value isn't sent, and neither are other headers the host refuses, such
  as `Proxy-Authorization` with Wasmtime. Natively, a `Host` header is sent as given.
- Upgrades aren't supported. `CONNECT`, the target `*` and an absolute URL of another origin as
  `path` fail with `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`. A `path` without a leading slash gets one.
- The host reports no informational responses. A request with `Expect: 100-continue` emits
  `continue` once it is sent, unless its response is there already, so that it writes its body.
- The response's `rawHeaders` have the lowercase names the host reports, `statusMessage` is the
  standard reason phrase, and `httpVersion` is `1.1`. `trailers` are the ones the host reports.
  reqwest reports none, and sends none for a request.
- If the host reports the cause of a failure, the error is Node.js's: `ECONNREFUSED`, `EHOSTUNREACH`,
  `ENETUNREACH`, `EACCES` or `ETIMEDOUT` of `connect` with `address` and `port`, `ENOTFOUND` or
  `EAI_AGAIN` of `getaddrinfo` with `hostname`, or `ECONNRESET` "socket hang up". `address` is the
  host as given. Another failure is an error with the host's message.

An agent that is used by several served requests gives the sockets of one to another. A request
queued by the agent keeps its served request running until it gets a socket. If a served request
ends while a socket's operation is in progress, as when it exceeds a time limit, the agent drops the
socket.

### `node:http2`

Clients and servers for HTTP/2 over the runtime's sockets, natively and on wasm: `connect`,
`createServer`, `createSecureServer`, `performServerHandshake`, the settings functions, the session
and stream classes, and the compatibility API with `Http2ServerRequest` and `Http2ServerResponse`.
Sessions run over a `net.Socket`, a [`tls.TLSSocket`](#nodetls) or any `Duplex` that
`createConnection` returns. Frames, flow control and header compression are implemented in Rust,
with the behavior and the error codes of the nghttp2 version that Node.js uses. On wasm, clients
need the same grants as `node:net`.

The options that limit what a peer can make a session do have Node.js's defaults:
`maxSessionMemory`, `maxHeaderListPairs`, `maxSettings`, `maxOutstandingPings`,
`maxOutstandingSettings`, `maxSessionInvalidFrames`, `maxSessionRejectedStreams`,
`maxReservedRemoteStreams`, `maxSendHeaderBlockLength`, `streamResetBurst` and `streamResetRate`. As
with nghttp2, a session also ends if a header block has more than 8 `CONTINUATION` frames, or if more
than 1000 acknowledgements wait to be sent.

On wasm, a session combines the frames of a few turns of the event loop into one write, since
`wasi:sockets` can delay the second of two small writes by 40 ms. Small chunks that a stream writes
further apart can still be delayed.

Servers get requests in one of two ways, like those of `node:http`:

- With `--node-http-listen`, `listen()` accepts HTTP/2 connections on a socket. `createSecureServer`
  negotiates the protocol with ALPN, and serves HTTP/1.1 clients if `allowHTTP1` is set.
- Otherwise, servers handle the requests that the host received, whichever HTTP version the client
  used:
  - Each request is the only stream of a separate `ServerHttp2Session`, so the server emits
    `session`, `stream` and `request` as for a connection. State that an application keeps for a
    session isn't shared by the requests of a connection.
  - Streams can't be pushed, and informational headers aren't sent.
  - The body of a `GET` or `HEAD` request is only received if the request has a `Content-Length` or
    `Transfer-Encoding` header.
  - A stream that is reset before its response started results in a 500 response. A later reset cuts
    the response's body off. Clients don't see the error code of the reset.
  - Trailers are subject to the same rules as those of `node:http` servers. HTTP/1.1 hosts drop
    trailers that no `Trailer` header announced if the response was streamed.
  - The headers of a response that has a `grpc-status` header and no body are sent as trailers, except
    for `content-type` and `date`. gRPC clients take the status from the headers only if the stream
    ends with them, and `wasi:http` hosts end it later.
  - `wasmtime serve` accepts HTTP/2 connections without TLS, so gRPC clients can call the services of
    a `@grpc/grpc-js` server through it. `--serve` accepts only HTTP/1.1 connections, which gRPC
    clients can't use.

Differences from Node.js:

- Streams with data to send take turns after each `DATA` frame. Node.js sends the queued data of one
  stream before that of the next.
- If the whole body is passed to `end()` on a stream with `waitForTrailers`, `wantTrailers` is emitted
  after `finish`. In Node.js, it comes first.
- The `http2` entries of `node:perf_hooks`, the output of `NODE_DEBUG=http2` and
  `internalBinding('http2')` are missing.
- If an HTTP/2 client connects to an `http.createServer` server, the server's `clientError` event has
  the code `HPE_INVALID_METHOD` instead of `HPE_PAUSED_H2_UPGRADE`.

### `fetch`

A failed `fetch` rejects with `TypeError: fetch failed`, whose `cause` is the error a failed
`http.request` emits, with its `code`, and its `syscall`, `address`, `port` and `hostname` where
Node.js sets them. If the server closed the connection, the `cause` is undici's `SocketError` with the
code `UND_ERR_SOCKET`. Reading a body that is incomplete or can't be decoded rejects with
`TypeError: terminated`, whose `cause` is that `SocketError` or the error of `node:zlib`. Without
`--node-compat`, the message of the `TypeError` describes the failure.

The default `User-Agent` is `node`, `Accept-Language` is `*` by default, and `Sec-Fetch-Mode` is the
request's mode. Without `--node-compat`, the default `User-Agent` is `StarlingMonkey`, and the other
two headers aren't added.

Natively, `statusText` is the reason phrase the server sent, and empty for HTTP/2, as in Node.js. On
wasm, it is the standard phrase of the status, as `wasi:http` has no field for the reason phrase or the
HTTP version. Without `--node-compat`, it is always empty.

### `WebSocket`

`WebSocket` and `CloseEvent` are globals in every mode, as the web builtins of
`crates/builtins/web-websocket` implement them, and `node:http` exports them and `MessageEvent`,
as in Node.js. A socket speaks the WebSocket protocol through tungstenite over a `net` TCP
connection, and over TLS for `wss:` URLs, natively and on wasm.

- With `--node-compat`, the constructor's second argument can also be Node.js's options object,
  `{ protocols, headers }`, where `headers` is anything `new Headers()` takes. Node's `dispatcher`
  option is ignored. The handshake sends its own `Host`, `Connection`, `Upgrade`,
  `Sec-WebSocket-Version` and `Sec-WebSocket-Key`, and leaves out those of `headers`. Node.js
  sends the URL's host too, but fails the connection for a `Connection` or `Upgrade` header and
  sends both values of the other two.
- `wss:` connections verify the server's certificate against the default certificates of
  [`node:tls`](#nodetls), including those of the PEM file that `NODE_EXTRA_CA_CERTS` names. A local
  server with a self-signed certificate is trusted by putting the certificate of its CA there.
- The opening handshake requests no extension, so `permessage-deflate` isn't used and `extensions`
  is always the empty string. Node.js negotiates `permessage-deflate`.
- The username and password of the URL are sent as `Authorization: Basic`, as browsers do and
  Node.js doesn't. They aren't sent if `headers` has an `Authorization` header. `Origin` is sent
  when the runtime has a location (`--init-location`, or a WPT run). No cookies are sent.
- A connection that ends without the closing handshake fires `error` before `close`, as in
  Node.js. Bad ports fail the connection before connecting, as in Node.js.
- Incoming messages and frames are limited to 64 MiB. A failed allocation for data sent with
  `send()` fails the connection.
- After the closing handshake completes, the socket ends its sending side and waits for the
  server to close the connection, without a timeout.
- An open socket keeps the event loop alive. While serving, that is the event loop of the request
  that opened it, which keeps running after the response was sent. On wasm, the host must grant
  `wasi:sockets` and name lookups, as `wasmtime run -Sinherit-network=y,tcp=y,allow-ip-name-lookup=y`
  does.

### `node:net` and `node:dns`

TCP sockets and servers, over tokio natively and `wasi:sockets` on wasm: `Socket`, `Stream`,
`Server`, `connect`, `createConnection`, `createServer`, `BlockList`, `SocketAddress`, `isIP`,
`isIPv4`, `isIPv6` and `_normalizeArgs`, and `dns.lookup` (see [`node:dns`](#nodedns)). The rest of
`node:net` is stubs.

- A socket's `bytesRead`, `bytesWritten`, `readyState`, `pending`, address getters and `_handle`
  are accessors over its Rust state, and a server's `_connections` mirrors its number of open
  connections.
- IPC paths are not supported. A server listens on every IPv4 address unless given an address or
  `localhost`, and its `address()` reports that address.
- `setNoDelay` and `setKeepAlive` have no effect, and so do the `noDelay` and `keepAlive` options.
  Natively, Nagle's algorithm is always off. `wasi:sockets` can't turn it off, so on wasm, a small
  write waits until the peer acknowledged the one before, which can take 40 ms.
  `unref` on a socket or server keeps its connect, reads, writes and accepts from keeping the event
  loop alive, and `ref` undoes it. `connect` supports the `family`, `hints`, `signal`,
  `localAddress` and `localPort` options, and `lookup`, which it calls for a host that isn't an IP
  address, with `all: true` unless the connect has an address family or a local address or
  `autoSelectFamily` is `false`, and emits a `lookup` event for each address the callback gives.
  Without `lookup` it emits no `lookup` event. The `onread` option is supported. Servers support
  `allowHalfOpen`, `pauseOnConnect`, `highWaterMark`, `maxConnections` and `Symbol.asyncDispose`,
  and `listen` supports the `signal` option. The `backlog`, `ipv6Only`, `reusePort` and `exclusive`
  options of `listen` have no effect. `setTimeout` emits `timeout` once the socket was idle for the
  given time. Unless the socket allows half-open connections, a write after the peer ended the
  connection destroys the socket with `EPIPE`, as in Node.js.
- `connect` tries the addresses of a host in turn, in the order of the lookup, where Node.js
  alternates between the families. Unless the connect has an address family or a local address or
  `autoSelectFamily` is `false`, it gives up on an address after `autoSelectFamilyAttemptTimeout` if
  there are more. If the host has several addresses, it then also sets
  `autoSelectFamilyAttemptedAddresses` once it completed, and fails with an `AggregateError` if
  every address failed. Otherwise it fails with the error of the last address. The
  `connectionAttempt`, `connectionAttemptFailed` and `connectionAttemptTimeout` events aren't
  emitted.
- A socket destroyed and connected again in the same turn connects to the new address, where Node.js
  fails with `ECANCELED`. A `connect` with `lookup` on a connected socket fails with `EISCONN`, also
  if the lookup gives several addresses, for which Node.js replaces the connection.
- The diagnostics channels `net.client.socket`, `net.server.socket` and `tracing:net.server.listen`
  get their messages.
- A connection that was accepted but not emitted yet when the server is closed is dropped.
- A write sends what the connection takes at once before returning, and waits for the rest.
  `destroy` and exiting cancel the rest, and what was sent at once still reaches the peer, as in
  Node.js. `bytesWritten` counts the bytes handed to the connection and the bytes the socket
  buffers, as in Node.js, and `destroySoon` ends the socket and destroys it once it finished
  writing.
- `resetAndDestroy` resets the connection, waiting for a connect in progress first, as in
  Node.js. On wasm, `wasi:sockets` can't reset a connection, so the connection is closed
  normally.
- A socket's `blockList` option makes `connect` skip the addresses the list blocks, and fail with
  `ERR_IP_BLOCKED` if it blocks the only address or, for a connect without an attempt timeout, the
  last one. A server's `blockList` closes connections from the peers it blocks without emitting an
  event. A `blockList` in the options of a request over a socket reaches `net.connect`.
- `BlockList` and `SocketAddress` parse, format and match addresses as Node.js does, with these
  differences: `rules` lists address rules in the order they were first added, where Node.js lists
  them in hash table order. An IPv6 zone ID is accepted and ignored, so addresses that differ
  only in their zone are equal. A flow label above 0xFFFFF for IPv6, or above 2\*\*31 - 1 for
  IPv4, throws `ERR_OUT_OF_RANGE`, where Node.js aborts. Neither class can be sent with
  `postMessage`.
- Errors have Node's message, `errno`, `code` and `syscall`, plus `address` and `port` for
  `connect` and `listen`, and `hostname` for lookups. The `EALREADY` error of a `connect` on a
  socket that is connecting doesn't name the socket's local address in its message.
- On wasm, `localhost` resolves to `127.0.0.1` and `::1` without asking the host, since
  `wasi:sockets` hosts may not resolve it. The wasm module must be run with network access, such
  as `wasmtime run -Sinherit-network=y,tcp=y`.
- A component built with `starling-componentize` imports `wasi:sockets` only with `--sockets`, or if
  its world does. Otherwise connections and name lookups fail with `EACCES`.

### `node:tls`

TLS 1.2 and 1.3 over the runtime's sockets, natively and on wasm, with [rustls](https://docs.rs/rustls)
in place of OpenSSL: `connect`, `TLSSocket`, `createServer`, `Server`, `createSecureContext`,
`SecureContext`, `checkServerIdentity`, `getCiphers`, `rootCertificates`, `getCACertificates`,
`setDefaultCACertificates`, `convertALPNProtocols` and the `DEFAULT_*` constants. TLS runs in the
component on wasm, so the host only has to grant `wasi:sockets` and, to connect to names, name
lookups. `wasi:tls` isn't used. The cryptography is `aws-lc-rs`'s natively and `ring`'s on wasm, whose
random numbers come from `wasi:random`.

`tls.connect({ socket })` upgrades a connected `net.Socket`, as clients of databases and mail servers
do, or runs TLS over any `Duplex`, including another `TLSSocket`.

Verification:

- The server's certificate chain is verified during the handshake, unless `rejectUnauthorized` is
  `false`, and `checkServerIdentity` is called once it completed. No data and no client certificate
  are sent before the server is accepted, except the certificate of a TLS 1.2 client. If a chain is
  rejected, the peer gets an alert, which OpenSSL doesn't send, and the socket emits no `secure`
  event.
- Chains are built and checked by `webpki`, and errors have OpenSSL's codes and messages, such as
  `UNABLE_TO_VERIFY_LEAF_SIGNATURE`, `DEPTH_ZERO_SELF_SIGNED_CERT` and `CERT_HAS_EXPIRED`.
  `webpki` is stricter than OpenSSL: it rejects X.509 certificates of version 1 that an intermediate
  certificate issued, unknown critical extensions, RSA keys of less than 2048 bits and signatures
  with SHA-1.
- The default certificates are Mozilla's, from `webpki-root-certs`, and those of the PEM file that
  `NODE_EXTRA_CA_CERTS` names. In a component, the file is read again when the component starts. The
  certificates of the system aren't available, and `getCACertificates('system')` returns none.
- `NODE_TLS_REJECT_UNAUTHORIZED=0` is honored for connections of `node:tls`, with Node.js's warning.
- Revocation is only checked against the `crl` option, which takes lists of version 2.
- Server names are checked for resumed sessions too, where Node.js skips `checkServerIdentity`.

Differences from Node.js:

- The cipher suites are those of TLS 1.3 and the ECDHE suites of TLS 1.2 with AES-GCM or
  ChaCha20-Poly1305. `ciphers` selects among them, and other names are ignored, as unknown names are
  in Node.js. If none is left, `createSecureContext` throws `ERR_SSL_NO_CIPHER_MATCH`. TLS 1.0 and
  1.1 aren't supported, so a `minVersion` below 1.2 acts like 1.2.
- On wasm, ChaCha20-Poly1305 is preferred over AES, which is slow without hardware support.
- The options `pfx`, `sigalgs` and `pskCallback`, and `setTicketKeys` and `getTicketKeys` of a server,
  throw `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM`. `dhparam`, `sessionTimeout`, `ticketKeys`,
  `honorCipherOrder`, `enableTrace` and `setMaxSendFragment` are checked and have no effect.
- Sessions aren't serialized. The `Buffer` of a `session` event and of `getSession` names a session
  of the runtime instance. It resumes one connection to the same host, made with the same
  `secureContext` or without options that need a context of their own.
- `renegotiate` calls back with `ERR_TLS_RENEGOTIATION_UNSUPPORTED`.
- A server emits no `newSession`, `resumeSession` and `OCSPRequest` events. `setKeyCert` is missing,
  and `getFinished`, `getPeerFinished` and `getTLSTicket` return `undefined`.
- `getPeerX509Certificate` returns the same certificate and its issuers for each call. Node.js
  removes the certificates that it returned from the connection, so a second call on a client
  returns `undefined`, and the certificate of a client has no `issuerCertificate` on the server.
- A `net.Socket` below a TLS socket can't be written to. In Node.js, such a write breaks the TLS
  connection.
- The server name indication isn't sent for names that aren't valid DNS names, such as `a.0`.

### `node:dns`

`node:dns` and `node:dns/promises`, which is `dns.promises`: `lookup` and `lookupService` over the
host's name lookup, `setDefaultResultOrder` and `getDefaultResultOrder`, and the resolver, with
`Resolver`, `resolve`, `resolve4`, `resolve6`, `resolveAny`, `resolveCaa`, `resolveCname`,
`resolveMx`, `resolveNaptr`, `resolveNs`, `resolvePtr`, `resolveSoa`, `resolveSrv`, `resolveTlsa`,
`resolveTxt`, `reverse`, `getServers` and `setServers`, and the error code constants.

- The resolver queries name servers itself, with DNS messages that `hickory-proto` encodes and
  decodes, over the UDP and TCP sockets of `platform::net`, natively and on wasm alike. A query
  goes over UDP, and over TCP after a truncated response. It goes to the servers in turn, `tries`
  times through all of them, with c-ares's timeouts: `timeout`, at least 250 ms and at most
  `maxTimeout` or 5 s, doubled for each pass after the first, reduced by a random amount of up to
  half after the first pass, and at most `maxTimeout`. Servers that failed are tried last.
  c-ares's adaptation of the timeouts to the latency it measures isn't implemented.
- Results, their key order, error codes (`ENODATA`, `ENOTFOUND`, `ESERVFAIL`, `EREFUSED`,
  `ETIMEOUT`, `ECONNREFUSED`, `EBADNAME`, `EBADRESP`, `ECANCELLED` and the others) and errors'
  `errno`, `code`, `syscall` and `hostname` are those of Node.js with c-ares. Query names go
  through UTS #46 and c-ares's checks, names in results are escaped as c-ares escapes them, and
  `.onion` names fail with `ENOTFOUND` without a query. A query without servers fails with
  `UNKNOWN_ARES_ERROR`, as in Node.js.
- A resolver's queries in progress keep the event loop alive. `cancel` completes them with
  `ECANCELLED`, and `setServers` throws `ERR_DNS_SET_SERVERS_FAILED` while there are any.
  `_handle` is an own data property holding a plain object, which the methods don't use.
- `dns.setServers` and `dnsPromises.setServers` replace the default resolver and bind the
  module-level functions to the new one, as in Node.js. The ES module named exports keep the
  functions they had when the module was first imported.
- Natively, a resolver's servers are the `nameserver` lines of `/etc/resolv.conf` when it is
  created. Its options and search domains aren't used. Without servers, and on wasm, where WASI
  provides no resolver configuration, the server is `127.0.0.1`, c-ares's fallback, until
  `setServers` names others.
  A resolver whose only server is that fallback reads the configuration again after a query is
  refused, as Node.js does.
- `reverse` queries the PTR record of the address only, and doesn't consult `/etc/hosts`, which
  c-ares does first. It fails with `ENOTFOUND` for every error but `ECANCELLED`, as c-ares does.
- `setLocalAddress` sets the source address of UDP queries. TCP queries don't use it.
- Responses are bounded by the size of a datagram or of a TCP message, 64 KiB, and decoding rejects
  names whose compression pointers don't point backwards. The whole response is `EBADRESP` if any of
  its records, in any section, has content that `hickory-proto` rejects, such as a NAPTR record
  whose flags aren't alphanumeric, or a CAA record whose tag isn't 1 to 15 letters and digits.
  c-ares accepts some of these. Records of another class than `IN`, a CAA record with an empty value
  and a TLSA record without data are returned, where c-ares leaves them out.
- `lookup` filters the addresses of the host's name lookup by `family`. With `family: 6`, the
  `V4MAPPED` hint maps the IPv4 addresses to IPv6 if there are no IPv6 addresses, and with `ALL`
  also adds them after the IPv6 addresses. The `ADDRCONFIG` hint has no effect.
- `lookupService` uses the host's `getnameinfo` natively. On wasm, `wasi:sockets` has no such
  lookup, and it fails with `ENOTSUP`. Failed lookups are `ENOTFOUND`.

### `node:dgram`

UDP sockets, over tokio natively and `wasi:sockets` on wasm: `createSocket` and `Socket`, with
`bind`, `bindSync`, `connect`, `connectSync`, `disconnect`, `send`, `sendto`, `close`, `address`,
`remoteAddress`, `ref`, `unref`, the buffer size and send queue methods, the TTL, broadcast and
multicast methods, `Symbol.asyncDispose`, and the deprecated `_`-prefixed members.
`_createSocketHandle` is a stub.

- The OS socket is created when the socket binds, so options set before that throw `EBADF`, as in
  Node.js.
- A new socket is published on the `udp.socket` diagnostics channel.
- Addresses go through the socket's `lookup` option, or through `dns.lookup`, which is read from
  `node:dns` for each lookup. An IP address of the socket's family needs no lookup.
- A send that the OS socket takes at once calls its callback in the tick queue. Others wait for
  the earlier ones, and their callbacks are called once sent. A datagram above 65535 bytes fails
  with `EMSGSIZE` without being sent. `--test-udp-no-try-send` makes every send wait.
- `unref` makes the receive in progress stop keeping the event loop alive, and it goes on
  receiving while other work keeps the loop alive. Sends and lookups keep the loop alive until
  they complete. Closing a socket can drop a datagram that arrived but wasn't emitted yet.
- `bind` doesn't take a file descriptor or a handle, and throws `ERR_METHOD_NOT_IMPLEMENTED` for
  them. The `exclusive` option has no effect, since there are no cluster workers.
- `addMembership`, `dropMembership` and the source-specific variants throw `EBADF` on an unbound
  socket, which Node.js binds instead. The source-specific variants support IPv4 groups only, and
  throw `ENOSYS` for IPv6 groups.
- `reuseAddr` sets `SO_REUSEPORT` on macOS and the BSDs and `SO_REUSEADDR` elsewhere, so
  sockets with the option can bind the same address and port, as in Node.js. `reusePort` is
  supported on Linux only. Elsewhere, binding with `reusePort` emits `ENOTSUP`.
- On wasm, `wasi:sockets` provides no broadcast and no multicast: `setBroadcast`,
  `setMulticastTTL`, `setMulticastLoopback`, `setMulticastInterface` and the membership methods
  throw `ENOTSUP` once the arguments are valid. `reuseAddr` and `ipv6Only` have no effect there,
  and binding with `reusePort` emits `ENOTSUP`. Every send waits. The wasm module must be run
  with UDP access, such as `wasmtime run -Sinherit-network=y,udp=y`.

### `node:child_process`

Child processes, natively on Unix: `spawn`, `exec`, `execFile`, `fork`, `spawnSync`, `execSync`,
`execFileSync`, `ChildProcess`, and the `util.promisify.custom` versions of `exec` and `execFile`,
with Node.js's validation, events and errors. `process.kill(pid, signal)` sends signals with
`kill(2)`.

- `pid`, `exitCode`, `signalCode`,
  `killed`, `connected`, `spawnfile`, `spawnargs`, `stdin`, `stdout`, `stderr`, `stdio`,
  `_closesNeeded` and `_closesGot` are own data properties, as in Node.js, which the
  implementation writes and never reads. `_handle` is a plain object until the child exits, and
  `null` after that.
- Pipes are Unix socket pairs, as libuv's are. The standard streams, and a pipe on a descriptor
  above 2, are `net.Socket`s over them. A pipe's output that arrived before the child exited is
  emitted before `exit`.
- `stdio` takes `pipe`, `overlapped`, `ignore`, `inherit` and `ipc`, descriptor numbers, objects
  with a numeric `fd`, such as `process.stdout`, and the streams of other children. Descriptors
  above 2 are the files `fs` opened. Another child's stream gives the new child its pipe, and stops
  reading from it, as in Node.js. Other streams without a descriptor, such as a TCP `net.Socket`,
  throw `ERR_INVALID_ARG_VALUE`, where Node.js passes their handle.
- The child starts with the default action for every signal, as libuv's children do, and leads a
  new session with `detached`. `uid` and `gid` set its user and group. `windowsHide` and
  `windowsVerbatimArguments` are validated and have no effect.
- `ref` and `unref` set whether waiting for the exit keeps the event loop alive. The pipes keep it
  alive until they are unreferenced or closed, as in Node.js. A referenced child keeps the event
  loop of a served request running after the response until it exits.
- A spawn that fails with `EACCES`, `EAGAIN`, `EMFILE`, `ENFILE`, `ENOENT` or `ENOSYS` emits
  `error` in the tick queue, and `close` with the negated error number. Other errors throw, as in
  Node.js.
- Spawning `process.execPath`, this runtime's binary, adds `--node-compat`,
  `--allow-node-runtime-flags`, and `--node-http-listen` if this process has it, after the program
  name, unless the arguments before the script path have them. So the Node.js runtime flags among
  the arguments apply to the child as [Runtime flags](#runtime-flags) describes.
- At startup, this runtime natively sets `STARLINGMONKEY_NODE_OPTIONS` in its own environment to
  the same options, separated by spaces, replacing any value it had, and `process.env` lists it.
  This runtime's native command line adds the options in that variable after the program name, so
  this runtime started by a shell or another program in a child process runs with them too, if the
  child inherits the environment: with `env` omitted, or with an `env` that copies `process.env`.
  An `env` without the variable, such as `{}`, leaves it out, as Node.js leaves out `NODE_OPTIONS`.
  The runtime exits with status 9 if it contains `-e`, `-p`, `-i`, `-d`, `--eval`, `--print`,
  `--initializer-script`, `--debug`, `--serve`, `--serve-isolated` or a value that isn't an option.
- `fork`, and an `ipc` entry in `stdio`, connect parent and child over a socket pair. Each
  message is a JSON text followed by a newline, Node.js's `json` serialization. `send`,
  `disconnect`, `connected`, `channel` with its `ref` and `unref`, and the `message` and
  `disconnect` events are supported. A process of this runtime whose environment has
  `NODE_CHANNEL_FD` connects `process` to its parent before its entry script runs, as Node.js
  does. `serialization: 'advanced'` and sending a handle throw `ERR_METHOD_NOT_IMPLEMENTED`.
- A new `ChildProcess` is published on the `child_process` diagnostics channel, and each spawn
  on the `child_process.spawn` tracing channel's `start`, `end` and `error` channels, with Node.js's
  messages.
- `spawnSync`, `execSync` and `execFileSync` block until the child exits, and throw
  `ERR_BLOCKING_NOT_ALLOWED` where [blocking isn't allowed](#synchronous-host-io). Their
  `maxBuffer` counts the bytes of all pipes, as Node.js's does.
- On wasm, which can't spawn processes, spawning fails with `ENOSYS`: `spawn`, `exec`, `execFile`
  and `fork` emit it as an `error` event, `spawnSync` returns it as the result's `error`, and
  `execSync`, `execFileSync` and `process.kill` throw it.

### `node:tty` and `process.stdin`

`isatty` is `true` only for a standard stream connected to a terminal. `ReadStream` is the class
of `process.stdin`, a `Readable` of standard input, and only reads descriptor 0. The rest of the
module is stubs.

- A `ReadStream` is a `net.Socket` that reads standard input in place of a connection.
- `process.stdin` reads only while it flows or has `readable` listeners, and pausing it stops the
  read in progress, so a paused `process.stdin` doesn't keep the process running natively. On
  wasm, the process waits until standard input delivers more bytes or ends.
- Natively, an unreferenced `process.stdin` lets the process exit while a read of standard input is
  in progress. Input is still read while other work keeps the event loop running.
- `setRawMode` records the mode in `isRaw` and has no other effect.

### `node:readline` and `node:readline/promises`

Line mode only: `Interface`, `createInterface`, `cursorTo`, `moveCursor`, `clearLine`,
`clearScreenDown` and `emitKeypressEvents`, and the promise `Interface` and `createInterface`.
`Readline` is a stub.

- An interface emits a `line` event for each line of its input, which ends at `\n`, `\r\n`,
  `\r`, U+2028 or U+2029, and decodes `Buffer` input as UTF-8. A `\n` that starts a chunk within
  `crlfDelay` milliseconds of a chunk that ended with `\r` ends no line. A line read while a
  `question` is pending goes to the question instead, and the question's query is the prompt
  until then. An unterminated last line is emitted as a `line` event when the input ends. `[Symbol.asyncIterator]()` returns the same iterator on every call,
  Node's `events.on` iterator over the `line` events, which ends when the interface closes. It
  gives the lines emitted after it is created, rejects with an error the input emits, pauses the
  interface while more than 1024 lines wait, and leaves the interface open when a loop over it
  ends early.
- The `signal` option closes the interface when it aborts, or in a tick if it already has. A
  `question`'s `signal` option cancels the question when it aborts, and rejects the promise
  `node:readline/promises` returns with an `AbortError`.
- An error the input emits is emitted as the interface's `error`.
- `terminal` is always `false`: keypresses, history, completion and cursor editing are not
  supported, and `emitKeypressEvents` has no effect. The `history`, `historySize`, `tabSize`,
  `escapeCodeTimeout` and `completer` options are validated and stored as Node.js stores them,
  except that a `completer` is stored as it is, where Node.js wraps one that doesn't take two
  arguments.
- `close()` pauses the interface, which emits `pause`, before it emits `close`. `[Symbol.dispose]()`
  closes the interface too.
- `line` stays empty, as in Node's line mode, and `getCursorPos()` gives the column after the
  prompt.

### `node:constants`

The deprecated module of the `os.constants` `dlopen`, `errno`, `priority` and `signals` values, the
`fs.constants` values and the `crypto.constants` values, merged in that order as Node does.

### `node:os`

WASI exposes no information about the host machine, so on wasm `os` describes a single processor
with unknown speed and load, no network interfaces, and 4 GiB of memory. Natively it describes the
host where `std` can, and uses the same placeholders elsewhere. `hostname()` returns the host's
name natively, and `HOSTNAME` or `localhost` on wasm. `homedir()`, `tmpdir()` and `userInfo()`
read `HOME`, `TMPDIR`, `USER` and `SHELL`. `userInfo()`'s `uid` and `gid` are those of
`process.getuid()` and `process.getgid()`. `setPriority()` validates its arguments and does
nothing, and `getPriority()` returns 0. `constants.dlopen` has the values of macOS on macOS and of Linux
elsewhere.

### `node:stream` and `node:stream/promises`

The implementation follows Node.js v24's `lib/internal/streams` function by function. `Stream`,
`Readable`, `Writable`, `Duplex`, `Transform` and `PassThrough` are implemented, with
`Readable.from`, `pipeline`, `finished`, `addAbortSignal`, `destroy`, `isReadable`, `isWritable`,
`isErrored`, `isDisturbed`, `isDestroyed`, `getDefaultHighWaterMark` and
`setDefaultHighWaterMark`, and `node:stream/promises`' `pipeline` and `finished`.

- A stream's `_readableState` and `_writableState` are `ReadableState` and `WritableState`
  objects whose prototype accessors read and write the stream's state under the names Node's
  states expose, such as `objectMode`, `flowing`, `ended` and `needDrain`. They have no own
  properties. Assigning a value that isn't an array to `buffer` or `pipes` is ignored, as is
  assigning `bufferedIndex`.
- Assigning a stream the `_readableState` or `_writableState` of another stream, or a new
  `ReadableState` or `WritableState`, makes the stream use that state, which both streams share
  then, as in Node.js. Next.js replays request bodies this way. Deviations: the two properties are
  own enumerable accessors of the stream, where Node.js has data properties. `util.inspect` shows
  them as data properties. Another value, such as `null` or the state of a stream of the
  `readable-stream` package, is only what the property returns from then on.
- The buffered chunks, the destinations of `pipe` and the writers a pipe waits for `drain` from
  are kept in Rust. Deviation: each read of `buffer`, `pipes` and `readableBuffer` returns a new
  array, and each read of `awaitDrainWriters` while it holds several writers a new `Set`.
  Changing the array or the `Set` doesn't change the stream's state, and assigning `buffer`,
  `pipes` or a `Set` to `awaitDrainWriters` copies their contents.
- Work Node schedules with `process.nextTick` goes in the tick queue `process.nextTick` uses.
- `pipeline` accepts web streams, including pairs such as `CompressionStream`, at every position
  that Node.js accepts them at, except that a `WritableStream` as the source throws
  `ERR_INVALID_ARG_TYPE`. Node.js converts it with `Duplex.from`, to a stream that ends at once.
- `finished` and `addAbortSignal` accept a `ReadableStream` or `WritableStream`, and don't lock it.
  As in Node.js, the function `finished` returns has no effect on a web stream, and
  `addAbortSignal` doesn't error a readable byte stream. Deviation: web streams of other
  implementations throw `ERR_INVALID_ARG_TYPE`, where Node.js throws a `TypeError` without a code.
- `isReadable`, `isWritable`, `isErrored` and `isDisturbed` read the state of web streams, including
  the `body` of a `Response` or `Request`. Deviation: the web streams don't have the
  `Symbol.for("nodejs.stream.…")` and `Symbol.for("nodejs.webstream.…")` getters through which
  Node.js reads the state, and which the `readable-stream` package uses too.
- `duplexPair` returns two `Duplex` streams, each reading what the other writes.
- `Readable.toWeb`, `Readable.fromWeb`, `Writable.toWeb`, `Writable.fromWeb`, `Duplex.toWeb` and
  `Duplex.fromWeb` follow Node's `lib/internal/webstreams/adapters.js`, with the runtime's
  `ReadableStream` and `WritableStream`. `Duplex.toWeb` doesn't take the internal options Node's
  `CompressionStream` and `DecompressionStream` pass to it.
- The static `Readable.wrap(src, options)` wraps an old-style stream in a `Readable` that destroys
  `src` when destroyed.
- The experimental iterator helpers `map`, `filter`, `flatMap`, `drop`, `take`, `every`,
  `forEach`, `reduce`, `toArray`, `some` and `find` follow Node's
  `lib/internal/streams/operators.js`, including `concurrency`, `highWaterMark` and `signal`.
  Their async generators are objects whose `next`, `return` and `throw` run promise reactions,
  so a result can settle after a different number of microtasks than in Node.
- `compose` and `Duplex.from` are stubs, and `Readable.prototype.compose` doesn't exist.

`node:stream/consumers` is implemented. Its functions take a `Readable`, a `ReadableStream` or
another async iterable.

### `node:string_decoder`

`StringDecoder` holds back the bytes that end a chunk in the middle of a UTF-8 or UTF-16
character, or of a base64 group, until a later chunk or `end()` completes them. It follows
Node.js's `src/string_decoder.cc`, including where that differs from decoding the chunks'
concatenation, and has the legacy `lastChar`, `lastNeed`, `lastTotal` and `text`. Like Node's, it
can be called on any object, as constructors that inherit from it do.

### `node:punycode`

Punycode.js 2.1.0's API: `encode`, `decode`, `toASCII`, `toUnicode` and `ucs2`. Loading the module
emits DEP0040, unless it is loaded from a module in `node_modules`. `toASCII` and
`toUnicode` convert each label without case mapping or normalization, as Punycode.js does.

### `node:querystring`

`parse`/`decode`, `stringify`/`encode`, `escape`, `unescape` and `unescapeBuffer` are implemented,
including the `maxKeys`, `decodeURIComponent` and `encodeURIComponent` options. They follow
Node.js's `lib/querystring.js` on UTF-16 code units, so lone surrogates pass through `parse` and
`unescape`, and `escape` throws `ERR_INVALID_URI` for a surrogate that ends its input.

### `node:url`

`URL`, `URLSearchParams` and `URLPattern` are the globals. `fileURLToPath`, `fileURLToPathBuffer`,
`pathToFileURL`, `urlToHttpOptions`, `domainToASCII` and `domainToUnicode` are implemented, with
POSIX paths only. The legacy API, `Url`, `parse`, `format`, `resolve` and `resolveObject`, follows Node's
`lib/url.js`, including its escaping and IDNA hostnames, except that lone surrogates become
U+FFFD, and that `xn--` labels the `idna` crate rejects, which Node accepts, are errors.
`new Url()` assigns its `null` fields by copying them from a `Url` that each global creates when
it registers the class, with `Object.assign`'s semantics.

### `node:worker_threads`

Workers aren't implemented. `markAsUncloneable` is, except that an object which contains a marked
object can still be cloned. The rest of the module is a stub whose `MessageChannel`, `MessagePort`
and `BroadcastChannel` are the globals. They deliver messages within the global, with Node's
`ref()` and `unref()`, and `hasRef()` for ports:

- Adding a `message` listener with `addEventListener` starts a port, as `start()` does.
- A started port keeps the event loop alive while it is entangled, has a `message` listener and
  isn't closed, transferred or unreferenced. An open `BroadcastChannel` keeps it alive until it is
  closed or unreferenced. In serve mode they keep a request's event loop running as a timer does,
  also after the response was sent.
- Closing a port drops the messages queued for it, unless a listener closes it while a message is
  delivered. The messages already queued are then still delivered, as in Node.
- In serve mode, a message that wasn't delivered when the request that posted it ended is dropped.
- `port.on()` and the other `EventEmitter` methods of Node's ports don't exist.

### `node:util` and `node:util/types`

`util.inspect` follows Node's `lib/internal/util/inspect.js`, including its line breaking and the
grouping of long arrays into columns. It doesn't show the entries of `Map` and `Set` iterators or the contents of `WeakMap` and `WeakSet`, and a
class instance without a prototype is shown without its class name. A proxy is shown as its target
without running its traps, or as its target and handler with `showProxy`. Colors are not supported,
though `inspect.colors` and `inspect.styles` hold Node's tables. `format` and `formatWithOptions`
use `inspect` for `%o`, `%O` and non-string arguments. `EventTarget`, `AbortSignal`,
`AbortController` and `MessagePort` show themselves as in Node, with `[util.inspect.custom]`
methods. A `MessagePort` shows `active` and `refed`, without the symbol-keyed properties of Node's
implementation. `Blob`, `File`, `Headers`, `Request`, `Response`, `TextDecoder`, `TextEncoder`,
`URL` and `URLSearchParams` show the properties Node's do. `format`, `styleText` and the functions
of `node:path` replace lone surrogates with U+FFFD.

`isDeepStrictEqual`, `inherits`, `promisify` (with `promisify.custom`), `callbackify`,
`deprecate`, `debuglog` and `debug` (with the sections `NODE_DEBUG` enables), `getCallSites`,
`parseArgs`, `stripVTControlCharacters`, `styleText`, `toUSVString`, `getSystemErrorName`,
`isArray`, `_extend`, `MIMEType`, `MIMEParams`, `parseEnv`, `aborted`, `getSystemErrorMap`,
`getSystemErrorMessage`, `convertProcessSignalToExitCode`, `_errnoException` and
`_exceptionWithHostPort` are implemented, and `deprecate` takes the `modifyPrototype` option.
`styleText` styles its text whatever the output stream. `types` is `node:util/types`, and
`TextEncoder` and `TextDecoder` are the globals. `diff` is a stub.

- The iterators of `MIMEParams` are `Map` iterators, where Node.js has generators.
- The promise of `aborted(signal, resource)` stays pending until the signal aborts, also once
  `resource` was garbage-collected.
- `transferableAbortController` and `transferableAbortSignal` return an ordinary `AbortController`
  and their argument, and the signals can't be transferred. `setTraceSigInt` has no effect.
- The `[util.inspect.custom]` methods of the web classes are writable, so code can assign the
  property on an instance.

`node:util/types` implements the predicates with brand checks. `isExternal` always returns `false`.

### `node:assert` and `node:assert/strict`

The assertion functions follow Node's `lib/assert.js`, and a failed assertion throws an
`AssertionError` with `code` `ERR_ASSERTION`, the assertion's `actual`, `expected` and `operator`,
and Node's generated message, including its diff. Deep equality follows Node's
`lib/internal/util/comparisons.js`. `AssertionError` has an own `name` and a `toString` that
includes the code, as Node's does. The deprecated `CallTracker` follows Node's
`lib/internal/assert/calltracker.js`, and emits DEP0173 when the first one is created.
`partialDeepStrictEqual` and the `Assert` class are stubs.

### `node:test`

`test`, which is also `it` and the module's `default` export, `suite`, which is also `describe`,
their `skip`, `todo`, `only` and `expectFailure` variants, the hooks `before`, `after`,
`beforeEach` and `afterEach`, `getTestContext`, `mock` and `assert.register` are implemented.
`run` and `snapshot` are stubs, and so are `t.waitFor`, `t.log` and `mock.timers`. Module mocks
and `t.assert.snapshot` are missing.

- The function of a test, suite or hook runs in the async context in which the test, suite or
  hook was created, with the `AsyncLocalStorage` stores of that context.
- Tests run one at a time, in the order they start, whatever their `concurrency` option.
  Top-level tests start in a later job than the one that registered them, once the functions of
  the suites registered by then have finished. A test or suite registered while the function of
  another one or of its hook runs, including after an `await` in it, becomes its subtest.
- A test fails if its function throws or rejects, passes an error to its callback, runs out of
  time, misses its plan, or has a failed subtest. An uncaught exception or unhandled rejection in
  a running test's async context fails the test. A test waits for its subtests until none of
  them is pending for the first time, and subtests it started after that are cancelled if they
  haven't finished when it does.
- `only` leaves out the other tests, as Node.js does for a file it runs without `--test`.
- The `signal` option and `t.plan`'s `wait` option are ignored.
- A test with an invalid `plan` option fails with the validation error. In Node.js, the test never
  finishes.
- The results are written with `process.stdout.write`, in the format of Node's `spec` reporter
  without colors. The list of failed tests doesn't show their locations. The summary is written
  when `process` emits `beforeExit`, and sets `process.exitCode` to 1 if a test failed. Tests that
  haven't finished by then are cancelled, where Node.js keeps waiting for them.

### `node:timers`, `node:timers/promises` and the timer globals

`setTimeout` and `setInterval` return `Timeout` objects instead of numbers, and `setImmediate`
returns an `Immediate`. A `Timeout` converts to its timer's ID, which `clearTimeout` and
`clearInterval` accept as well, as in Node: they clear by ID only a `Timeout` that was converted to
its ID and isn't destroyed. `node:timers` exports the functions the globals start out as.

- `Timeout` and `Immediate` keep their state in Rust. Their own data properties are Node's, such as
  `_idleTimeout`, `_onTimeout`, `_timerArgs`, `_repeat` and `_destroyed`, and reflect the state.
  As in Node, a timer reads its callback and arguments from `_onTimeout` and `_timerArgs`, or
  `_onImmediate` and `_argv`, when it fires. Changing the other properties doesn't change the
  timer. `_idlePrev` and `_idleNext` are the timer itself while it is queued, where Node links
  its timer lists.
- `new Timeout(callback, after, args, isRepeat, isRefed)` creates a timeout without starting it,
  and `new Immediate(callback, args)` starts an immediate, as in Node.
- Clearing a timeout by its ID clears the `Timeout` as clearing the `Timeout` itself does.

- `setImmediate` callbacks run as zero-delay timers.
- `ref()`, `unref()`, `hasRef()`, `refresh()` and `close()` are implemented. An unreferenced timer
  runs while other work keeps the event loop running, and doesn't keep it running by itself.
  An unreferenced timer still pending when its event loop finishes is dropped with the loop. A
  request handler's timers belong to the request's event loop, so they never run during a later
  request. A component's snapshot holds the timers its top level left pending, and the instance
  resumed from it runs them.
- Timer callbacks get the timer as `this`, delays follow Node's rules, including its warnings for
  negative and too large delays, and nested timers aren't clamped.
- `node:timers/promises` implements `setTimeout`, `setInterval`, `setImmediate`, `scheduler.wait`
  and `scheduler.yield`, with the `signal` and `ref` options. An aborted `signal` rejects the
  promise of a function other than `setInterval` before the `abort` listeners of the signal run.

### `node:fs` and `node:fs/promises`

The host filesystem: the host's natively, and the component's preopened directories on wasm.
The synchronous, callback and promise forms of `access`, `appendFile`, `chmod`, `chown`, `close`,
`copyFile`, `cp`, `exists`, `fchmod`, `fchown`, `fdatasync`, `fstat`, `fsync`, `ftruncate`,
`futimes`, `lchmod`, `lchown`, `link`, `lstat`, `mkdir`, `mkdtemp`, `open`, `opendir`, `read`,
`readFile`, `readdir`, `readlink`, `readv`, `realpath`, `rename`, `rm`, `rmdir`, `stat`, `statfs`,
`symlink`, `truncate`, `unlink`, `utimes`, `write`, `writeFile` and `writev` are implemented, as
are `createReadStream`, `createWriteStream`, `Dir`, `watch`, `watchFile`, `unwatchFile`, `Stats`,
`Dirent`, `constants`, and `node:fs/promises` with `FileHandle` and `watch`. `fs.promises` holds
the same functions as `node:fs/promises`. The rest of the modules are stubs.

- A pending callback or promise form keeps the event loop it started in running until it settles,
  as a pending libuv request does in Node. So the operations a served request starts, such as the
  writes of a `WriteStream` that outlives the request, complete after its response is sent,
  within the serve layer's `waitUntil` time limit.
- Natively, the callback and promise forms run on four worker threads. Where
  [blocking isn't allowed](#synchronous-host-io), the synchronous forms throw
  `ERR_BLOCKING_NOT_ALLOWED`.
- The operations on paths are written once, over the functions of `platform::fs::host`. Those use
  `std::fs` natively, and `wasi:filesystem`'s asynchronous API on wasm.
- On wasm, the callback and promise forms of the operations on paths never block. So these operations,
  `createReadStream`, `createWriteStream` and the `FileHandle` methods work while the runtime serves
  requests. Paths resolve the way wasi-libc resolves them: a relative path is made absolute against
  the working directory, the preopened directory whose name is the longest prefix of whole path
  components wins, and a preopen named `.` contains every path.
- On wasm, the callback and promise forms of the operations on descriptors don't block either for
  descriptors that the callback and promise forms of `open` opened. For descriptors 0, 1 and 2 and
  descriptors that `openSync` opened, they block the instance like the synchronous forms, and throw
  `ERR_BLOCKING_NOT_ALLOWED` where blocking isn't allowed. The synchronous forms work on descriptors
  from the callback and promise forms of `open`, and block on them.
- On wasm, the root directory and the other directories above preopened directories and
  [embedded files](#embedded-files) exist, even if the host doesn't grant them. With only `/srv/app`
  preopened, `/` contains `srv`, and `/srv` contains `app`. These directories are read-only: creating
  something in them fails with `EROFS`, and creating them fails with `EEXIST`, or succeeds with
  `recursive`. If the host has a directory at such a path, it's used instead, and only lists what the
  host has. If no preopened directory contains a path, the synchronous forms of `access`, `exists`,
  `lstat`, `mkdir`, `readdir` without `recursive`, and `stat` are allowed for it while serving, since
  they don't use the host. Opening one of these directories fails with `EISDIR`. The module loader
  doesn't have them.
- A `FileHandle` is an `EventEmitter` that emits `close` when it is closed. Its descriptor is
  the `fd` getter's, and it lacks `readLines`, `readableWebStream` and `getAsyncId`.
- `opendir` lists the directory when it opens it, and the `Dir` reads the listed entries in
  batches of `bufferSize`, as Node.js reads them, with `read()` taking a batch asynchronously.
  With `recursive`, reading the entry of a subdirectory lists the subdirectory. Node.js opens it
  synchronously, and so do `readSync()` and natively the other methods. On wasm, `read()` and the
  async iterator list it asynchronously. `new fs.Dir()` throws `ERR_MISSING_ARGS`, as Node.js's does
  without a directory handle.
- `readv` reads the total length of its buffers with one read and copies the bytes into the
  buffers in order. `writev` writes the bytes of its buffers with one write. As in libuv, `readv`
  without buffers fails with `EINVAL`.
- File descriptors index a table of open files, starting at 3. Descriptors 0, 1 and 2 are the
  standard streams. Natively on Unix, reads of stdin honor a position, and the other descriptor
  operations act on the streams too. On wasm, a write without a position to a descriptor that the
  callback or promise form of `open` opened for appending leaves its position unchanged.
- Files that are open when a Wizer snapshot is taken aren't open in the resumed instance. Operations
  on their descriptors fail with `EBADF`, and their numbers aren't reused until they are closed.
- `copyFile` with `COPYFILE_FICLONE_FORCE` always fails with `ENOSYS`, as in Node.js on macOS.
  Node.js on Linux clones the file if the filesystem supports it.
- Errors have Node's message, `errno`, `code`, `syscall`, `path` and `dest`. `errno` is the host's
  natively and Linux's on wasm.
- `rm` retries a removal that fails with `EBUSY`, `EMFILE`, `ENFILE`, `ENOTEMPTY` or `EPERM` up to
  `maxRetries` times, waiting `retryDelay` milliseconds longer before each retry. The errors of a
  recursive `rm` name the path passed to `rm`. Node.js names the entry that couldn't be removed.
- `cp` follows Node's two implementations: `cpSync` the C++ one, with its messages and its handling
  of `dereference`, and the callback and promise forms the JS one. As in Node, `cpSync` without a
  `filter` creates directories with default permissions, skips sockets and FIFOs inside them, and
  points copied symlinks at the canonical path of their target unless `verbatimSymlinks` is set. On
  wasm, copies keep the default permissions, since WASI has none to set. `wasmtime` refuses symlinks with
  an absolute target with `EPERM`, and Node.js's `cp` makes the targets it copies absolute, so copying a
  symlink needs `verbatimSymlinks` there. The asynchronous forms call `filter` on the JS thread, and
  natively copy on the worker threads between calls.
- On wasm, `Stats` has no owners, and `mode` holds `0o644` for files, `0o755` for directories and
  `0o777` for symlinks. `chmod` and `fchmod` fail with `ENOSYS`, `chown` and `lchown` do nothing, and
  `access` only checks `W_OK` for read-only directories and files that the host doesn't have.
- On wasm, `ino` is the lower 53 bits of WASI's metadata hash, which numbers represent exactly. It's the
  same for every hard link to a file, and as `wasmtime` computes it, for every path to a file. `dev`
  is 1, since the hash identifies a file among all of the host's. Directories above preopened
  directories have the `dev` 2, and embedded files have the `dev` 3. The hash takes a second call of the
  host, which runs concurrently with the first in the callback and promise forms. That makes `stat`
  about 10% slower under `wasmtime serve`.
- `statfs` reports what statfs(2) reports. On wasm, which has no such call, it fails with `ENOSYS`,
  as libuv's does on a platform without one. As in Node.js, `lchmod` and `lchmodSync` exist where
  `fs.constants.O_SYMLINK` does, which is natively on macOS, and are `undefined` elsewhere, where
  `fsPromises.lchmod` rejects with `ERR_METHOD_NOT_IMPLEMENTED`.
- `readFile`, `writeFile` and `appendFile`, their promise forms and the `FileHandle` methods of
  the same names take `signal`, and `fs.watch` and `fsPromises.watch` do too. As Node.js's, the
  functions check the signal of their options as `getOptions` does. Node.js checks whether the
  signal was aborted between the steps of an operation, such as opening the file and each read.
  These operations run in one step, so they check it before they start and once they finished,
  and fail with an `AbortError` if it was aborted. So an abort while the last read or write runs
  fails the operation, which Node.js completes. As in Node.js, the callback form of `readFile`
  with a file descriptor calls back with the `AbortError` in a later task, and the other forms
  call back or reject at once.
- As in Node.js, the promise forms of `writeFile` and `appendFile` and the `FileHandle` methods of
  the same names take an iterable or async iterable that isn't a string or an `ArrayBufferView`,
  and write its chunks one at a time. They check the signal before each chunk and after each
  write.
- As in Node.js, `ReadStream` and `WriteStream` open, read, write, sync and close their file by
  calling the functions of their `fs` option, or else of the `node:fs` module, so functions
  assigned to the module's properties are used. A stream of a `FileHandle` calls the handle's
  `read`, `write`, `writev` and `sync` methods instead, as Node.js's `FileHandleOperations` does.
- There is no file watching API on WASI, so the watchers poll with JS timers. `unref()` and
  `persistent: false` unreference a watcher's timer, so that it doesn't keep the event loop
  running, and `ref()` references it again. `fs.watch` and `fsPromises.watch` take a snapshot of
  the watched file or directory every 100 ms: the metadata of every entry, and with `recursive`
  of every entry below it, without following symlinks. A new, removed or
  replaced entry is a `rename`, and a file whose size, mode or times changed is a `change`.
  Directories whose entries changed aren't reported themselves. Filenames are relative to the
  watched directory, and changes of the watched path itself are named after its basename. A file
  created and removed between two polls is invisible to the snapshots, so when the watched
  directory's modification time changed without an entry appearing, disappearing or being
  replaced, the change is a `rename` with a `null` filename, as Node documents filenames may be.
  Changes from one poll are reported in path order. A watched file or directory that disappears
  is a `rename`, and the watcher keeps polling, so it reports another `rename` if the path
  reappears. A file replaced by another file is told apart from a changed one by its inode
  number, so on Windows, which reports none, it is a `change`.
- `fs.watch` creates the watcher Node creates on the platform `process.platform` names. With
  `recursive` on Linux and on wasm, that is the watcher of Node's `internal/fs/recursive_watch`:
  its options are validated as Node validates them, `close()` emits `close` at once, `ref()` and
  `unref()` do nothing, it is an async iterable, the watched path's own removal is named `''`, and
  every change has a filename. Otherwise it is Node's `FSWatcher`, which emits `close` in the tick
  queue. `ignore` filters the reported changes by filename with minimatch's `matchBase` (see
  [`node:path`](#nodepath)), a `RegExp` or a function. The Linux recursive watcher also drops the
  changes below an ignored directory. `FSWatcher` and `StatWatcher` aren't exported, as in Node.
  Their `_handle` and `_ignoreMatcher` reflect their poll handle and ignore matcher.
- `fs.watchFile` stats the file every `interval` milliseconds as libuv's `uv_fs_poll` does: the
  first stat runs right after the call, a failing stat reports zeroed `Stats` as the current ones
  once per error, and the previous `Stats` are those of the last successful stat. A watcher that a
  served request started stops when the request's event loop ends. The next `watchFile` of the file
  starts a new watcher, without the listeners of the stopped one. `process.getActiveResourcesInfo()`
  lists referenced `fs.watch` watchers as `FSEventWrap` and `watchFile` watchers as `StatWatcher`.

### `node:zlib`

The deflate, zlib, gzip, Brotli and zstd formats are implemented: the synchronous functions, such
as `gzipSync`, the callback functions, such as `gzip`, the stream classes and their `create`
functions, `crc32`, `constants` and `codes`. The module's `default` export also has the deprecated
constants, such as `zlib.Z_SYNC_FLUSH`, as non-enumerable properties.

- The callback functions compress or decompress synchronously, and call back in a tick.
- Errors have zlib's message, `code` and `errno`, such as `Z_DATA_ERROR` and -3.
- Every option is validated as Node validates it. `level`, `flush`, `finishFlush`,
  `rejectGarbageAfterEnd` and, in the synchronous and callback functions, `info` are used, and the
  streams ignore `encoding`, `objectMode` and `writableObjectMode`, as Node's do. The synchronous
  and callback functions stop once their output exceeds `maxOutputLength`, and fail with
  `ERR_BUFFER_TOO_LARGE`. Streams push their output in buffers of at most `chunkSize` bytes, and
  stop producing output while the readable side is full, until it's read. A stream starts processing
  a write in a tick after `write` returns, and produces each further output buffer in a tick of its
  own, where Node.js processes the write on its thread pool. A stream copies the chunk, so changing
  it after `write` returns doesn't change the output, as it can in Node.js. `windowBits`,
  `memLevel`, `strategy` and `dictionary` have no effect. Streams have Node's `_chunkSize`,
  `_defaultFlushFlag`, `_finishFlushFlag`, `_maxOutputLength`, `_outOffset` and, for the zlib
  formats, `_level`, `_strategy` and `_mode` properties, and the `_closed` getter, but no
  `_outBuffer` or `_writeState`. `flush(kind)` validates `kind` against the flush constants of the
  stream's format.
- The legacy `Z_*` constants on the module object are missing. They're in `constants`.
- `flush(Z_FINISH)` ends the compressed stream, as in Node.js, so a later write fails with
  `Z_STREAM_ERROR`.
- `params` validates the level and the strategy as Node does, and flushes and records them in
  `_level` and `_strategy` unless both are unchanged. The codec ignores the strategy, and keeps
  its level when the stream has already compressed input and the new level uses a different zlib
  strategy function.
- Brotli's `params` are validated as Node validates them. `BROTLI_PARAM_MODE`,
  `BROTLI_PARAM_QUALITY`, `BROTLI_PARAM_LGWIN`, `BROTLI_PARAM_LGBLOCK`,
  `BROTLI_PARAM_DISABLE_LITERAL_CONTEXT_MODELING`, `BROTLI_PARAM_SIZE_HINT` and
  `BROTLI_PARAM_LARGE_WINDOW` are used, and the others have no effect. Of the decoder's parameters,
  `BROTLI_DECODER_PARAM_LARGE_WINDOW` is used: if it isn't set, a stream with a window of more than
  16 MiB fails with `ERR__ERROR_FORMAT_WINDOW_BITS`. A flush of a Brotli stream is
  `BROTLI_OPERATION_FLUSH`, and `flush()` defaults to it.
- zstd's `params` are validated as Node validates them, and have no effect: the compressors
  compress at one level, close to zstd's level 1. `pledgedSrcSize` and `dictionary` are ignored.
  A zstd compressor writes one frame when its input ends, and a zstd decompressor decompresses the
  first frame of its input when the input ends, so flushes don't produce output. A zstd
  decompressor ignores input after the first frame, unless `rejectGarbageAfterEnd` is set.
- Corrupt Brotli and zstd input can fail with another error than in Node.js, and some corrupt
  zstd input decompresses without an error.
- The Brotli and zstd stream classes extend the zlib stream classes' base class, where Node.js
  gives them their own.
- `_handle` only has the methods `writeSync` and `close`, which `minizlib`, and through it `tar`, and
  `pngjs` use. `_processChunk` is implemented too. Their errors destroy the stream.
- Destroying a stream frees its codec and sets `_handle` to `null`, as in Node.js. `reset()` of a
  destroyed stream throws `ERR_INVALID_THIS`, where Node.js throws `ERR_INTERNAL_ASSERTION`.

### `node:v8`

`getHeapStatistics` and `getHeapSpaceStatistics` report SpiderMonkey's heap: its nursery as
`new_space`, and its tenured heap as `old_space`. `heap_size_limit` is the engine's limit, and on
wasm at most the size that the linear memory leaves room for. The nursery counts as in use as a whole. The
figures without a counterpart in SpiderMonkey are 0: the other spaces, `malloced_memory`,
`peak_malloced_memory`, `external_memory`, `total_heap_size_executable`, the global handles and
everything `getHeapCodeStatistics` reports.

`cachedDataVersionTag`, which is a hash of the runtime's version, `isStringOneByteRepresentation` and
`startupSnapshot`, whose functions throw `ERR_NOT_BUILDING_SNAPSHOT` as they do in Node.js outside
of a snapshot build, are implemented. `setFlagsFromString`, `setHeapSnapshotNearHeapLimit`,
`takeCoverage` and `stopCoverage` have no effect. The rest is stubs, including `serialize`,
`deserialize` and heap snapshots.

### `node:vm`

`vm.Script`, `createContext`, `isContext`, `runInContext`, `runInNewContext`, `runInThisContext`,
`createScript`, `compileFunction`, `measureMemory` and `constants` are implemented, with Node's
option validation. `vm.Module`, `vm.SourceTextModule` and `vm.SyntheticModule` aren't.

- A context's global is a new global in a new realm of the creating global's compartment, so
  objects pass between them without wrappers, and a context's objects have its own `Object`,
  `Array` and other prototypes. It has the standard classes and a `console` whose methods do
  nothing, as a new V8 context has, and none of the runtime's web or Node.js globals.
- A proxy of the contextified object is on the environment chain of the scripts that run in its
  context, so they find its properties before the global's own, and their `var` and function
  declarations define its properties. A declaration that the contextified object refuses, such as
  one in a frozen object, defines a property of the context's global instead. The global's
  prototype is a proxy that reads properties the global
  lacks from the contextified object and assigns them to it, and properties added to the global,
  such as by an assignment to an undeclared variable, move to it.
- The top-level `this` of a script that runs in a context is the proxy of the contextified object,
  where it is the context's global in Node.js. A function that a script calls by a name the
  contextified object has gets the proxy as its `this` too. In Node.js its `this` is `undefined`, or
  its realm's global if it isn't a strict function. Reflection on the global (`Object.keys`,
  `hasOwnProperty`, `Object.getOwnPropertyDescriptor`, `delete`) sees the global's own properties
  only. `var` declarations are non-configurable properties of the contextified object, including
  those without an initializer, which Node.js leaves off it.
- The source text of a function that `compileFunction` returns has Unicode escapes for the
  characters above U+00FF in its parameters.
- `timeout` interrupts a script that runs past it with `ERR_SCRIPT_EXECUTION_TIMEOUT`, natively.
  On wasm, which has no threads, it isn't enforced. `breakOnSigint` and `microtaskMode` are
  validated and have no effect: microtasks run in the runtime's queue.
- `codeGeneration.strings: false` makes `eval` and `Function` throw an `EvalError`.
  `codeGeneration.wasm` has no effect.
- `import()` in a script fails with `ERR_VM_DYNAMIC_IMPORT_CALLBACK_MISSING`, or
  `ERR_VM_DYNAMIC_IMPORT_CALLBACK_MISSING_FLAG` for an `importModuleDynamically` function, which
  isn't called. With `vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER`, it loads modules as the
  runtime's loader does in a script that runs in the current global.
- No code cache is produced or used: `createCachedData` and `produceCachedData` produce an empty
  `Buffer`, and any `cachedData` is rejected.
- An error that a script created and throws gets Node's location, source line and caret
  prepended to its `stack`, unless `displayErrors` is `false`.
- `measureMemory` resolves with the size of the GC heap.

## Testing

Four kinds of tests check the implementation.

- `crates/builtins/node/tests/js` has a script per module, run by
  `cargo test -p node-builtins --test modules`. The tests in `starling/tests` run `stdin.mjs`,
  `stdin-position.mjs`, `stdin_events.mjs` and `fork.mjs` with the `starlingmonkey` binary.
  `scripts/test-runtime.sh` runs `fs.mjs`, `net.mjs`, `dns.mjs`, `http2.mjs` and `stdin.mjs` on
  wasm.
- `tests/node-harness/run-node-tests.mjs` runs Node.js's own tests from `test/parallel`, at the
  tag `scripts/clone-node-tests.sh` pins, with Node's unmodified `test/common`. Each test runs as a
  process of its own, with `--node-http-listen`, and passes if it exits with status 0. It leads a
  process group, which ends with it, so the processes it leaves running don't outlive it.
  `tests.txt` selects the tests by file name: every test except those of Node's build tooling,
  V8's heap and trace tooling, the inspector and QUIC. The runtime gets the flags of a test's
  `// Flags:` line with `--allow-node-runtime-flags`. Tests with flags the runtime doesn't accept,
  tests whose source needs workers, `cluster` or `inspector`, and on wasm, tests whose source needs
  child processes, are skipped without running. Natively, the child processes of `process.execPath` run
  the runtime with Node.js compatibility (see [`node:child_process`](#nodechild_process)).
  `--target=wasi-http` serves each test with `wasmtime serve`. Its servers get their requests
  through the component's `wasi:http/handler` export, and its clients send theirs through the
  host. Tests that connect to a server with `node:net` then talk to the host's HTTP/1.1 or HTTP/2
  implementation, so tests of the wire format fail.
  `expectations.json` records each test's status for the native, wasm and `wasi:http` targets. The
  run fails if a test's status changes to anything but `PASS`, and tests marked `FLAKY` aren't
  compared. `--update-expectations` records the current results. `--target=deno` and `--target=bun` run the tests under Deno and Bun, as
  `scripts/fetch-other-runtimes.sh` downloads them, and `report.mjs --compare` lists the tests they
  pass and the runtime fails.
- `tests/node-diff/fuzz.mjs` compares the runtime with Node.js on generated programs. The
  generators in `generators.mjs` draw operations on the implemented modules, such as `Buffer`
  conversions with edge-case arguments, `StringDecoder` chunk sequences, event orders of streams
  and emitters, file system sequences, and HTTP exchanges between a listening server and
  `http.request` or raw requests over a `net` socket. Each program runs twice under Node.js, to
  drop operations whose result varies, and once under the runtime, with `--node-http-listen`. The
  fuzzer reruns each difference as a program of its one operation, groups the differences by
  signature, and writes a report and reproductions to `target/node-diff`. A signature names the
  generator, the variant, the kind of difference and its detail: the error code, the first log
  line that differs, or the first field of a result that differs. Calls to unimplemented
  functions share one signature per function. `known-diffs.json` lists the accepted signatures by
  their exact names, each with a reason. The oracle is the Node.js release
  `scripts/fetch-node-oracle.sh` downloads, the same version as the Node.js tests, and the fuzzer
  runs itself under it, since some generators read the running Node.js's modules.
- `tests/express-apps/run.mjs` runs Express and Koa applications under Node.js and under the
  runtime, sends both the requests of each application's scenario, and compares the responses,
  natively, with `--serve`, on wasm, and under Spin (`--mode`).

```sh
./scripts/clone-node-tests.sh
node tests/node-harness/run-node-tests.mjs -j 8            # native, target/debug/starlingmonkey
node tests/node-harness/run-node-tests.mjs --target=wasm   # the release starling.wasm
node tests/node-harness/run-node-tests.mjs --target=wasi-http   # starling.wasm in wasmtime serve
./scripts/fetch-node-oracle.sh
cargo build --release -p starlingmonkey
node tests/node-diff/fuzz.mjs --programs=200 --only=buffer,stream
node tests/node-diff/fuzz.mjs --repro=target/node-diff/repro/<signature>.js
```
