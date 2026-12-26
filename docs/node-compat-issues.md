# Node.js compatibility: known issues

This document lists the known deficiencies of the Node.js compatibility work and its supporting
setup, as a list to work through. Each item states what is wrong, and what is known about the
cause. Differences from Node.js that [`node-compat.md`](node-compat.md) documents aren't repeated
here unless their cause needs recording. Check that an item still applies before working on it,
and remove it once it is fixed.

## Priorities for missing and incorrect APIs

Ordered by the use real applications make of them, not by the number of Node.js tests they
unblock:

1. The rest of `node:crypto`: Ed448, X448, DSA and the post-quantum algorithms. The releases of
   `ed448-goldilocks` and `x448` that fit the other RustCrypto crates are pre-releases.
2. Unix domain sockets for `net`, and `socketPath` for `http`, which local databases and the Docker
   API use. Natively only, since WASI has no Unix sockets.

Node.js internals that only Node's own tests load (`internal/repl`, `internal/webstreams/*`,
`internal/dgram` and others) and `repl`, `cluster` and `worker_threads` come after these.

## Rule violations

These deviate from the [implementation rules](node-compat.md#implementation-rules) without being
accepted exceptions.

- **Emitter state in symbol-keyed properties.** `events.rs` keeps `kCapture` and `shapeMode` in
  own symbol-keyed properties and reads them back as state: `kCapture` in `captures_rejections`
  for every listener that returns a value, and `shapeMode` in `removeListener`. `emit_rejection`
  saves, sets and restores `kCapture` around an emit. The `EventTarget` listener limit uses the
  same pattern. Either make these accepted exceptions, since Node.js defines the same own
  properties and any object can be an emitter, or keep the values in Rust state and write the
  properties without reading them back.
- **Error values made by throwing and taking the exception.** `transcode` in `buffer.rs` (which also
  ignores a failed `set_property` of `errno`), the `ERR_UNHANDLED_ERROR` of `events.rs`, the key
  derivation callbacks of `crypto.rs`, `complete` in `zlib.rs` and `emitWarning` in `process.rs`.
  `write_message` in `console.rs` discards an exception with `take_pending_or_undefined`. Use
  `NodeError::to_value` or `js::error::new_error`, and `exception::clear`.
- **`then` with an unused derived promise, and next-tick work through bound functions.** The
  stream adapters (`stream/adapters.rs`) call `then` and discard its result. `emit_in_tick` in
  `fs/watch.rs` calls `emit.bind` by name and queues the bound function. Use
  `Promise::add_reactions` and `js::jobs::queue_native_tick` with a payload.
- **Duplicate helpers.** `events::with_method` duplicates `support::has_method`. `refuse_blocking`
  in core-runtime's `module.rs` duplicates the node crate's `errors::blocking_not_allowed` without
  the `toString` of its errors. Use one shared helper.
- **A runtime object reached by name.** `process::install` reads `process` back from the global
  right after `functions::add_to_global` defines it. Use the registration's return value.
- **Implemented functions without a Node.js documentation link.** Most `*Sync`, callback and
  `create*` functions in `zlib.rs`, the `Stats` and `Dirent` `is*` methods in `fs/classes.rs`, the
  operations in `fs/ops.rs`, and `_write`, `_undestroy`, `_destroy`, `pipe`, `_final`,
  `_transform` and `_read` in `stream/writable.rs` and `stream/duplex.rs`.
- **Safety prose on safe code.** `internals/mod.rs` has a `SAFETY` comment on the call of the safe
  `register_synthetic_module`.
- **`AsyncIteratorRecord` is registered twice.** Both `web-streams` (`lib.rs`) and
  `stream/operators.rs` register it. Whether the second registration replaces the prototype isn't
  known.

## Correctness

### Unexplained failures

- **`js::Unbox` crashes on scripted proxies.** A guard in `unbox` avoids the segmentation fault,
  but the root cause in the binding is unknown. A cross-compartment wrapper around a proxy may
  still reach it.
- **The Express `data` app differed on one request occasionally.** It passed on rerun. The cause
  is unknown. Its scenario and the app wait for readiness signals rather than fixed delays, and 60
  runs, 20 of them with 12 busy processes on 10 CPUs, didn't reproduce it.

### Defects

- **The Linux `os.constants.errno` table lacks 22 names.** The table that wasm and Linux use has 57
  of Node's 79 names, among them `EPROTO`, `ENOTSOCK` and `EMSGSIZE`, and is sorted by number where
  Node's keys are alphabetical. `util.getSystemErrorName(-71)` returns an unknown-error string
  there. The Linux signals lack `SIGSTKFLT`.
- **Served responses emit `finish` after `destroy()`.** `write` and `end` with a chunk report
  `ERR_STREAM_DESTROYED` after `destroy`, as in Node.js, but `end` then still emits `finish` and
  calls its callback. Node.js emits only `close`.
- **`net.Server` stops accepting after most accept errors.** `net/server.rs` accepts again only
  after `ECONNABORTED`, `ECONNRESET` and `ENOTCONN`. After `EMFILE` the server stays `listening`
  but never accepts again. Node.js keeps accepting. Keep accepting while listening, with a backoff
  for `EMFILE` and `ENFILE`. Not reproduced.
- **The resolver's cache is only cleared while serving.** `oxc_resolver` caches file and
  `package.json` lookups for the runtime's lifetime, so a `require` that failed keeps failing after
  the file is created, where Node.js finds it. So does an `import()` while the top level runs. While
  requests are served, an `import()` looks a missing file up again. The cache also grows with every
  probed path on a reused instance. Clear the cache and retry on a failed resolution.
- **An `import()` of a CommonJS module that threw runs the module again.** In Node.js, every later
  `import()` of it rejects with the first error.
- **`ERR_MODULE_NOT_FOUND` names the specifier.** For a relative or absolute specifier, Node.js's
  message has the resolved path, and for a bare one it starts with `Cannot find package`.
- **`require()` of an ES module with top-level `await` runs it before throwing.** The module is
  evaluated, and a `TypeError` without a `code` is thrown when the evaluation promise is pending.
  Node.js throws `ERR_REQUIRE_ASYNC_MODULE` before evaluating. Code that falls back to `import()`
  runs the module's side effects twice. Detect top-level `await` after linking, which may need
  mozjs glue.
- **The equality assertions don't throw `ERR_MISSING_ARGS`.** A missing argument is treated as
  `undefined`, so `assert.deepEqual(undefined)` passes and `assert.strictEqual(1)` throws an
  `AssertionError`. Check the argument count.
- **An unreferenced child process that a served request spawned and that outlives the request's
  event loop is never reaped**, and stays a zombie until the server exits: waiting for its exit is
  cancelled with the request's other pending work, and `platform::child::Child` doesn't reap on
  drop. Its `exit` and `close` aren't emitted. A referenced child keeps the loop running instead.
- **Blocking checks on wasm run before the work.** On wasm, `refuse_blocking` runs when an operation
  on a descriptor that `openSync` opened starts, but `platform::fs::offload` runs the work when the
  future is first polled, which can be after serving began.
- **The web streams, `Event` and `performance` are inspected without their properties.** For the
  streams, Node.js shows `locked`, `state` and, for a `ReadableStream`, `supportsBYOB`. Their state
  is `pub(crate)` in `web-streams`. Add accessors for it there, and entries to `WEB_CLASSES` in
  `inspect.rs`.
- **A request can stop getting the changes of a file it watches with `fs.watchFile`.** Concurrent
  requests that watch the same file share a watcher, which stops when the request that started it
  ends.
- **`IMMEDIATE_IDS` keeps the ids of dropped immediates.** An immediate that is still pending when
  its request's event loop is dropped leaves its id in the instance-wide set in `timers.rs`, and
  only `process.getActiveResourcesInfo()` prunes it. That call also removes the ids of immediates
  pending on the event loops of concurrent requests, which then count as timeouts there. Keep the
  ids per event loop.
- **`import.meta.resolve` and `builtin_namespace` ignore the `node_compat` flag.** They consult the
  builtin modules unconditionally, unlike the load hook. This affects embedders that create a
  runtime without `--node-compat` after registering the builtins.
- **Shared-crate details:**
  - `class_syntax` constructors of `#[jsfunction_class]` get a writable `prototype`.
  - `run_next_tick` drops the popped `Tick` while the `data_mut()` guard is live. A GC during the
    drop reads the private data through the trace hook under the guard.
  - `queue_js_timer_with_id` doesn't check that its id belongs to no queued timer. Its one caller
    cancels first.
  - `new Blob([new SharedArrayBuffer(3)]).size` is 26, since a `SharedArrayBuffer` blob part is
    stringified. Node.js gives 3.

### Behavior that differs from Node.js

- `url.resolveObject` and `Url.prototype.resolveObject` give the result the fields they copy from
  the relative URL object as strings or `null`, where Node.js copies the values: a `port` of `80`
  becomes `'80'`, a `hash` of `0` becomes `null`, and a missing `hash` becomes `null` instead of
  `undefined`. The legacy URL code holds each field as a Rust `Option<String>`.
- The Node.js tests that replace `internalBinding('cares_wrap')` functions
  (`test-dns-default-order-*`, `test-dns-lookup`, `test-dns-lookup-promises`,
  `test-dns-lookupService`, `test-dns-resolve-promises` and `test-dns-set-default-order`) and
  `test-dns-get-server`, which replaces `resolver._handle.getServers`, fail, since the
  implementation doesn't go through those objects.
- `net.Server.prototype.listen` ignores `backlog`, `ipv6Only`, `reusePort` and `exclusive`
  because `platform::net::listen_stream` takes no socket options. Natively it listens with a
  backlog of 511.
- The `ADDRCONFIG` hint of `dns.lookup` and of a connect's lookup has no effect, since
  `platform::net` can't list the addresses the host's interfaces have. Node.js's `getaddrinfo`
  then leaves out the addresses of a family the host has no address of.
- The callback of a socket write that `destroy` cancels is never called. Node.js calls it with an
  `ECANCELED` error.
- The callback of a socket `end` that waits for the connect gets
  `ERR_SOCKET_CLOSED_BEFORE_CONNECTION` if the socket is destroyed first. In Node.js it gets
  `ERR_STREAM_DESTROYED`.
- An `OutgoingMessage` or `ServerResponse` whose `highWaterMark` option isn't a number has the
  default high water mark. Node.js keeps the value, which `writableHighWaterMark` returns.
- A file `ReadStream` whose `pos` is set to a value that converts to a number but that `fs.read`
  rejects as a position, such as `"3"` or `true`, is destroyed with that error. Node.js destroys
  it without emitting `error` or `close`.
- Object shapes:
  - `_readableState` has no own keys. Node.js has six.
  - `joinDuplicateHeaders` is `false` where Node.js has `null`.
  - `_onPendingData` has a different function name.
  - Emitters have Node's `shapeMode` and `kCapture` symbol properties, but the other internal
    symbol properties are absent, such as `kOutHeaders` and `kSocket` on `OutgoingMessage` and
    `ClientRequest`, and `kCallback` and `kError` on zlib streams.
- Reassigning a constructor's `prototype` after its first use isn't observed by native instance
  creation and instance checks.
- Objects the runtime creates natively, such as served requests and responses, get their own
  properties defined, so setters on the module's own prototypes aren't called.
- Messaging (`MessageChannel`, `MessagePort`, `BroadcastChannel`):
  - Open `BroadcastChannel`s stay in a per-global registry until `close()`, including channels
    without listeners, which the spec lets the garbage collector free. A server that creates
    channels and never closes them grows without bound.
  - Disentangled ports emit no `close` event.
  - Within one event-loop step, messages run before timers. Node.js runs timers first.
- `CompressionStream` and `DecompressionStream` reject string chunks, which Node.js accepts.
- The `PerformanceObserver` callbacks of the web platform's timeline classes get a third argument.
- The errors of the web classes (see
  [Errors of the web classes](node-compat.md#errors-of-the-web-classes)) differ from Node's in
  these cases:
  - Node.js validates values that WebIDL converts: `AbortSignal.timeout` takes any number, where
    Node.js requires an integer from 0 to 2³²−1, `TextEncoder.prototype.encodeInto` converts its
    source to a string, `addEventListener` takes any non-object `options` as `capture`,
    `performance.measure` converts a number to a mark name, `URLPattern` and its `exec` and `test`
    methods convert a number to a string, and `URLPattern` also converts an object that is its base
    URL. Node.js throws `ERR_INVALID_ARG_TYPE` or `ERR_OUT_OF_RANGE` for these.
  - Options that are WebIDL dictionaries, such as those of the `Event` constructors,
    `performance.mark` and `PerformanceObserver.prototype.observe`, take arrays and functions,
    which Node's `validateObject` rejects with `ERR_INVALID_ARG_TYPE`. `new File(undefined, name)`
    throws, where Node.js creates an empty file.
  - A `postMessage` transfer list element that isn't an object throws a `TypeError`, where
    Node.js throws a `DataCloneError` `DOMException`.
  - `structuredClone` and `postMessage` throw a `DataCloneError` for `Blob`s, `DOMException`s and
    transferred streams, which Node.js clones or transfers.
  - An argument that fails to convert is read again to create Node's error: the getters of an
    options object, such as `type` of `ReadableStream`'s source, and the iterator of
    `AbortSignal.any`'s argument run twice. An exception from the second read replaces the error,
    and `AbortSignal.any` of a generator with an invalid element throws the web error, without a
    code.
  - `this` of `undefined` is the global object for the `EventTarget` methods, as WebIDL's
    `[Global]` semantics define, where Node.js throws `ERR_INVALID_THIS`.
  - Errors that V8 or undici create have V8's or undici's messages in Node.js, and the web
    messages here: converting a symbol to a string, `ReadableStream.from` with a value that
    isn't iterable (`ERR_ARG_NOT_ITERABLE`), the controllers of `ReadableStream` called on
    another object, `MessageChannel`'s getters, `Headers` and `Request` conversions, the
    `MessageEvent` constructor's dictionary, and invalid header names and methods.
  - The message of a call of a value that isn't a function names the callee as SpiderMonkey's
    expression decompiler prints it, where V8 quotes the source text. In CommonJS modules,
    functions and `vm` scripts, an array literal prints as `[...]` (`[...].nope is not a
    function` for `[1].nope()`), and `obj?.nope()` and `(0, obj.nope)()` print as `obj.nope`.
    Builtins that call a method of an argument that has none name only the method (`on is not a
    function`), where Node.js names its own variable (`dest.on is not a function`).
  - The `DOMException`s of `atob`, `btoa`, `crypto.getRandomValues`, `structuredClone`,
    `BroadcastChannel.prototype.postMessage` and `WebSocket`'s constructor, `send` and `close`
    have the right names and codes, but the web messages. `crypto.getRandomValues` of a value
    that isn't a typed array throws a `TypeError` where Node.js throws a `TypeMismatchError`
    `DOMException`.
  - Of the stream errors, the `ERR_OUT_OF_RANGE` and `ERR_INVALID_ARG_VALUE` errors of a BYOB
    reader's `min` option and of `respond`'s `bytesWritten`, and the `RangeError` of a size
    function's result, have the web messages without codes. `ERR_INVALID_STATE` errors without
    a Node.js counterpart in `errors/web.rs` have the web message as their detail.
  - `TextDecoderStream` rejects a chunk that isn't a buffer source with the web error, where
    Node.js throws `ERR_INVALID_ARG_TYPE`.
- `URLPattern` percent-encodes a `/` that follows a group in the pathname of a non-special scheme,
  so `new URLPattern({ protocol: 'custom', pathname: 'item/:id/edit' })` doesn't match
  `custom:item/1/edit`. The cause is `canonicalize_an_opaque_pathname` in the `urlpattern` crate.
- `StringDecoder.prototype.lastChar` returns a copy of the buffered bytes. In Node.js it views
  the decoder's state, so writing to it changes what the decoder decodes next.
- `util.inspect` labels `map.entries()` as `[Map Iterator]` where Node.js writes `[Map Entries]`. It
  detects generator and async functions unless their `Symbol.toStringTag` was changed. Custom
  inspect functions don't get the caller's extra options, and non-enumerable options are read.
  Buffers ignore the enclosing call's options.
- Recursion limits differ from Node's. Natively, they follow from SpiderMonkey's stack quota for
  untrusted script, which mozjs's `Runtime::new` derives from the thread's stack size. On a macOS
  main thread, release builds format 2675 levels with `util.inspect` and `depth: null` (Node.js
  903), compare 9993 levels deeply (Node.js 1110), expand 9368 levels of brace globs (Node.js
  3774) and 8326 of extglobs (Node.js 757), and recurse through 47860 JavaScript frames (Node.js
  10382). On wasm, a depth of 350 levels of recursion bounds them, which fits wasmtime's default
  512 KiB native stack. `RecursionGuard` levels and the engine's own checks count together:
  inspection stops at 345 levels, deep comparison and brace globs at 345 and extglobs at 172. Most
  of the engine's checks count as one level, and those of the parser's expression functions as a
  quarter or half of a level. The parser stops at 225 nested parentheses, array literals or operands
  of a parenthesized `||` chain, 270 arrow functions, 79 function expressions and 30 class
  expressions. The validators that Ajv generates for an `enum` nest one operand per value below its
  `loopEnum` option, 200 by default, so they compile.
  A JavaScript function called by a native one, such as an `emit` listener, the callback of
  `AsyncLocalStorage.run` or of `sort`, nests 114 deep, and getters nest 170 deep. The depth doesn't
  bound direct calls and those through `call`, `apply`, bound functions and spread arguments.
  `--recursion-limit` raises the depth for hosts with a larger native stack: 1400 works with
  `wasmtime -W max-wasm-stack=2097152,async-stack-size=4194304`. Beyond the limits, inspection
  prints Node's "Inspection interrupted prematurely" marker and the others throw a `RangeError`.
- `node:domain`:
  - The callback hooks enter and exit a callback's domain without calling its `enter` and `exit`
    methods, so overrides of those methods don't run for implicitly bound callbacks.
  - Instances of `Domain` lack Node's `kWeak` symbol property.
  - While a domain stays entered after the code that entered it returned, Node.js also enters it
    around each run of its timer and immediate queues, through `MakeCallback` on `process`, and
    emits `DEP0097`. The runtime doesn't.
- `assert.ok(value)` and `assert(value)` without a message fail with `The expression evaluated to
  a falsy value` alone. Node.js appends the source text of the call, such as `assert(1 === 2)`,
  which it finds by tokenizing the calling line that V8 keeps for the captured frame. No runtime
  API reads the source text of the calling script.
- `events`: an `Object.create(Error.prototype)` error is wrapped in `ERR_UNHANDLED_ERROR`.
- CommonJS: `require.resolve.paths` and `process.mainModule` are missing. The main module's `parent`
  is `undefined`, not `null`. JSON parse errors lack the filename prefix, and
  `MODULE_NOT_FOUND` errors have no `requireStack`.
- `--abort-on-uncaught-exception` splits stack frames at the last `@`, which breaks frames under
  `node_modules/@scope`. Use `Frame::parse`.
- `util.inherits` rejects a non-function `ctor` and a `null` `superCtor.prototype`, which Node.js
  accepts.
- `parseArgs` splits `--=foo` at the `=`. Node.js treats it as the long option `=foo`.
- `fs`: `Buffer` paths and `encoding: 'buffer'` directory entries are converted lossily to UTF-8.
  `POLL_TIMERS` in `fs/watch.rs` keeps entries of timers whose event loop ended, and a stale entry
  can hide a later timer with the same id from `getActiveResourcesInfo()`.
- `FileHandle`: garbage collection of an open `FileHandle` closes its descriptor but emits no
  DEP0137 warning, because a finalizer can't run JavaScript and core-runtime has no GC-safe way to
  queue work. Operations other than streams don't take a reference on the handle while they run.
- `promisify`: `internal/util`'s `customPromisifyArgs` is a stub symbol, not
  `util::CUSTOM_PROMISIFY_ARGS`. `stream.pipeline` and `stream.finished` don't define
  `promisify.custom`. Native functions have no `prototype` property, which Node's JavaScript
  functions have.
- `stream`: `endReadableNT` reads `allowHalfOpen` before `writable`. `prepend_listener` appends for
  emitters without `prependListener`. `readable[Symbol.asyncIterator]()` returns a plain object
  with own methods, not an async generator.

### The HTTP client

- A listener that throws while the parser handles a response's head or body leaves the parser
  failed and reports the exception, as in Node.js, but the socket's other `data` listeners still
  get the chunk, which Node.js's exception skips.
- A client socket can read the end of the connection before its response's `end` closes it,
  where Node.js destroys the socket first, so the socket emits `end` where Node.js's doesn't.
  The order depends on when the peer's FIN arrives.

Requests sent by the runtime's HTTP client, as `https:` requests without TLS options and every `http:`
request while the runtime serves requests are (see [`node:http`](node-compat.md#nodehttp-and-nodehttps)):

- Upgrades and `CONNECT` aren't supported.

### Missing APIs

- `node:test`: `TestContext.tags`, `MockTracker.property`.
- `fetch` doesn't send the `Accept-Encoding: gzip, deflate` that Node.js sends by default. Compressed
  response bodies are decoded whether or not the request asked for them. Sending the header would
  have a side effect: a handler that returns a `fetch` response without reading its body passes the
  body on as received, so clients that didn't ask for a compressed response would get one.
- The `SocketError` of a failed `fetch` has no `socket` property.
- The `Navigator` and `PerformanceResourceTiming` globals.
- `diagnostics_channel`: the channels `undici:client:beforeConnect`, `undici:client:connected`,
  `undici:client:connectError`, `undici:request:bodyChunkSent`, `undici:request:bodyChunkReceived`,
  `undici:websocket:*`, `undici:proxy:connected`, `tracing:module.require`, `tracing:module.import`,
  `tracing:node.test`, `locks.*`, `process.execve` and `worker_threads` get no messages. The connections
  of `fetch` aren't published on `net.client.socket`.
- When `http.server.response.created` is published for a request that closes its connection, the
  response's `shouldKeepAlive` is already `false`, where Node.js sets it afterwards.
- `http.Server` doesn't override `on` and `addListener` on its connections' sockets, as Node.js
  does.
- `WebSocket`:
  - tungstenite accepts a handshake response's `Connection` header only if it is exactly
    `Upgrade`, where RFC 6455 accepts a list of tokens that contains it.
  - tungstenite replaces a close frame whose status code isn't allowed, such as 1005 or 2500, with
    code 1002 and the reason `Protocol violation`, so the `close` event is clean and has those
    values. Node.js fires `error` and a `close` event with code 1006. The code 1014, which Node.js
    accepts, is replaced too. The fix is a change to `do_close` and `CloseCode::is_allowed` in
    tungstenite.
- `tls`:
  - The `pfx` option.
  - `setKeyCert`.
  - A session is resumed only with the same `SecureContext`, so the connections of an `https.Agent`
    with `ca` or `cert` don't resume sessions. rustls compares the identity of the verifier and of
    the client's certificate. Reusing contexts with equal options would fix this.
  - The keys and sockets of `keylog` events don't reach the agent of a request.
- `Intl`: the engine's locale data covers 44 languages with all their regional variants, to keep the
  module small. Formatting for another language, such as Icelandic, Georgian or Swahili, uses the
  default locale. Collation covers all languages. `Intl.Segmenter` doesn't split Chinese and Japanese
  text into words, since the dictionary for that isn't included. The languages are listed in
  `mozjs-sys/icu-data/languages.txt` in the mozjs repository.
- `Function.prototype.toString` of a native function has line breaks, as SpiderMonkey writes it.
  `oidc-provider` compares it with V8's text and doesn't start.
- `cluster` is an `EventEmitter` whose functions throw.
- Sockets have no `_handle` whose functions can be replaced. `@mswjs/interceptors`, which `msw` and
  `nock` use to intercept requests in tests, replaces them.
- Unimplemented modules: `repl`, `worker_threads`, and `inspector`, of which only `url`,
  `close` and `waitForDebugger` are implemented, for when no inspector is active.
- `child_process`:
  - `internal/child_process` can't be loaded, so the tests that replace its functions fail.
  - The child-process tests also fail for gaps elsewhere: `net.Socket` doesn't take `fd`,
    `--stack-size` is rejected, `process.argv0` is `starlingmonkey` rather than the `argv[0]` the
    process got, and `process.openStdin` and `process.getgroups` are stubs.
- `vm`:
  - Reflection on a context's global doesn't see the contextified object's properties.
  - `import()` with `importModuleDynamically: vm.constants.USE_MAIN_CONTEXT_DEFAULT_LOADER` in a
    script that runs in a context fails with `ERR_VM_DYNAMIC_IMPORT_CALLBACK_MISSING`, where
    Node.js loads the module with the main context's loader. A context is a global of its own,
    and the engine's module loading creates the imported module in the importing global, where
    the Node.js classes that builtin modules such as `fs` and CommonJS loading use aren't
    registered. Loading the module in the main global and resolving the context's `import()`
    with that namespace needs another import path in `core_runtime::module`.
  - A `vm.Script` is compiled again each time it runs. The stencil APIs that would compile a
    script once for every context return `already_AddRefed` by value, which the mozjs bindings
    can't call. A glue function in the mozjs fork's engine patch would make them usable.

### Serve mode and components

[`tests/express-apps/README.md`](../tests/express-apps/README.md#limitations) lists the
limitations the Express applications run into.

- Under Spin, `wasi:http` provides no client address, so `express-rate-limit` logs
  `ERR_ERL_UNDEFINED_IP_ADDRESS`.
- `wasi:http` doesn't report that a client disconnected before the response's head was sent, unless
  the request's body is still being received. A handler that polls or waits for an event before it
  responds goes on until then, and its response is dropped. Calling `res.flushHeaders()` early makes
  disconnects visible.
- `wasmtime serve` doesn't drop an instance that has an open socket or other work left
  and reached its maximum number of requests, so such instances accumulate, one for every 128
  requests by default. Its `--post-return-timeout` option drops them. A component can't tell the
  host that its remaining work doesn't matter, and it doesn't know that it gets no more requests.
- An exception or rejection nothing handles, in code that runs on another request's event loop, only
  ends its request if no other request is being served. The request's event loop would have to be
  part of the async context to know which request failed.
- Destroying a request, its response or its socket before the head was sent results in a 500
  response, where Node.js closes the connection without a response. `wasi:http` has no way to do that.
- `--serve` accepts only HTTP/1.1 connections, so gRPC clients can't reach a `node:http2` server
  through it. The connections of `libstarling`'s native server would have to use `hyper`'s HTTP/2
  support.
- Spin's default instance reuse (128 requests per instance, 1 s idle) drops in-memory state such
  as sessions between instances.
- `fetch` to a blocked port reports a different error than Node.js. `fetch` doesn't check the
  port with `web_fetch::algorithms::is_bad_port`, which `WebSocket` uses.
- `wasi:sockets` has no option for `TCP_NODELAY`, and wasmtime 52 leaves Nagle's algorithm on. A
  protocol that sends two small writes in a row can wait 40 ms for the peer's acknowledgement.
  `node:http2` combines its writes (`combine_writes` in `http2/connection.rs`), and other modules
  don't. If wasmtime turned the algorithm off, `combine_writes` could be removed.
- The listeners of an HTTP/2 session on its socket refer to the session, so a destroyed session stays
  in memory for as long as code refers to the socket. `test-h2leak-destroy-session-on-socket-ended.js`
  fails for this reason. Node.js clears the socket's reference to the session.

### wasm platform limits

These tests fail only on wasm because of the platform:

- Absolute symlink targets give `EPERM`.
- `process.execPath` is `starling.wasm`.
- `::1` is refused.
- The stack is shallower (see the recursion limits above).
- The wasm build has no `WebAssembly` global.

## Performance

- **CPU per request is about twice Node's.** On rest-api `/health` at c=32 natively it is about
  48 µs per request, against Node's 23 µs. [`express-benchmarks.md`](express-benchmarks.md) has
  the profile.
- **Adding properties to new objects.** The messages, `Url`s, timers, `Stats` and `Dirent`s the
  builtins create get all their properties in one engine call, and fixed slots for them, up to
  SpiderMonkey's 16 fixed slots, which include the state slot of a class's instances. Most of the
  remaining time is SpiderMonkey's `NativeObject::addProperty`, one shape transition per
  property, and growing the dynamic slots of a `ServerResponse` (33 properties) and an
  `IncomingMessage` (23). Creating them with a shape cached per template and their dynamic slots
  allocated up front needs more glue. Objects that constructors called from JavaScript create,
  such as the `new Url()` of Express's `parseurl` and each `net.Socket`, still get their
  properties one by one, by assignment as in Node. readline's `Interface` and assertion errors
  set their properties with `set_property`, which also calls setters on the prototypes. They need
  `PropertyTemplate`s in Node's key order. readline's `history`, `historyIndex`, `historySize` and
  `isFlushing` are data properties where Node has accessors, and `historyManager` is missing.
- **Memory under load.** Natively, peak RSS under load is up to 2.2 times Node's. The cause is
  unknown. One candidate is Rust state that stays alive until its wrapper is finalized.
- **Memory of components.** Components reach 0.9 to 1.6 GiB RSS under wasmtime and 1.7 to 2.5 GiB
  under Spin. Spin's process holds about 1.3 GiB after start. The causes are unknown.
- **Concurrency scaling.** Throughput gains less from concurrency than Node's does. The cause is
  unknown.
- **`setTimeout(1)` takes about 2.3 ms**, against Node's 1.2 ms. The native event loop waits with
  `tokio::time::sleep`, which has millisecond resolution.
- **No JIT in wasm.** JavaScript runs about 4.6 times slower in components than natively.
- **`fs.watch` polling.** Each watcher walks its directory tree synchronously on the JS thread
  every 100 ms.
- **CommonJS.** An ambiguous `.js` file with ES module syntax is compiled twice: the compile as a
  CommonJS function body fails, and the file is compiled again as a module. Its `Module` object is
  dropped and removed from the parent's `children`, where Node.js keeps it with the namespace as its
  `exports`. Ambiguous CommonJS files compile once, except an entry script: `is_commonjs_entry`
  compiles it as a function body to choose the CommonJS shim, the shim's load reads the file again,
  and `run_wrapped` compiles it again. The prefetch cache of core-runtime's `module_prefetch.rs` keeps
  the source of every prefetched CommonJS module and JSON file, and every resolution, for the
  instance's whole lifetime, and `read_source` clones the whole source on every hit. For components,
  the sources are also part of the Wizer snapshot's linear memory. Dropping a source on its first
  load would fix both, but a module deleted from `require.cache` can then not be loaded again while
  serving.
- **`querystring.parse`** reads back the result object it builds, where a Rust accumulator would
  write it once.
- **Each relative `path.resolve` calls `getcwd`.** Node.js caches the working directory until
  `process.chdir`, and the cache needs `process.rs` to clear it.
- **The first `req.headers` read groups the header lines by a linear search.** It is quadratic in
  the number of lines, which `maxHeadersCount` bounds.
- **Per-chunk lookups in the readable byte path.** With `setEncoding()`, every pushed chunk calls
  the decoder's `write` by name, as Node.js's `state.decoder.write(chunk)` does, since code can
  reach the decoder through `_readableState`. `chunk_length` checks each typed array chunk for an
  own `length`, which Node.js reads by name.
- **Listing the keys of an array or typed array that aren't indices is linear in its length.**
  `Object::own_non_index_keys` gets every own property id from `GetPropertyKeys`, which has no
  flag to leave out elements, and skips the index ids. `util.inspect` of a 5,000,000-element
  `Uint8Array` takes about 120 ms in a debug build. Node.js's `getOwnNonIndexProperties` doesn't
  depend on the length.
- **`new_error` deletes the `cause` that `CreateError` adds.** The mozjs glue's `CreateError`
  passes the cause as `mozilla::ToMaybe(&cause)`, which is never `Nothing`, so every error it
  creates gets a `cause`. A glue variant without a cause avoids the lookup and the delete.
- **Inspecting a prototype chain without constructors takes quadratic time**, as in Node.js.

## Setup and tooling

- **CI runs none of the Node.js compatibility suites.** `just node-test`, `node-test-wasm`,
  `node-fuzz` and `express-test` run them locally, but no CI job does, so `expectations.json` and
  `known-diffs.json` are enforced only by hand. The harness expectations were recorded on macOS,
  and some results depend on the platform (`os` constants, error codes), so a CI job needs either
  a macOS runner or separately recorded Linux results.
- **Crown can't run in a nested worktree.** `check-crown.sh` fails in agent worktrees. Running crown
  there needs a temporary empty `[workspace]` table in `crown/Cargo.toml`, or the main checkout's
  prebuilt binary.
- **Flaky tests:**
  - The Node.js tests marked `FLAKY` in `tests/node-harness/expectations.json`, natively in `status`
    and on wasm in `wasm_status`. `test-http-agent-maxsockets` is flaky on wasm: in about half of
    the runs one of the agent's two sockets isn't free yet when the test counts the free sockets.
    The cause is unknown.
  - WPT `hr-time/basic.any.js`
  - The Express `realtime` app, and `auth` timing out at startup on wasm. The `realtime` scenario
    waits until `/stats` shows that the long poll started and the closed WebSockets were removed.
    60 runs, 20 of them with 12 busy processes on 10 CPUs, didn't reproduce either failure, so the
    cause is unknown.
  - The Express `rest-api` app on wasm once printed that it was listening on its port, but no
    connection to `127.0.0.1` on that port succeeded for 30 seconds. It passed on the next 10
    runs. The cause is unknown.
- **Fuzzer signatures not on the accepted list.** `http/raw:log-differs["bytes"]` appears in about
  1 in 15,000 operations because of microtask ordering. It isn't on the accepted list, because
  that key would hide real bugs. `http/raw:log-differs["clientError socket"]` has the same cause.
  `zlib/fixture`, which decompresses corrupted input, has a long tail of error code pairs: three
  runs of 10,000 `zlib/fixture` programs found 4, 2 and 0 pairs that weren't listed yet. A new
  pair fails the run until it is added.
- **Spin.** The bundle needs `--allow-transient-write`, and Spin's `--direct-mounts` resolves mount
  paths against the current directory, which makes it unusable for the bundle.
- **`node-builtins` is always linked** into every runtime and component, even without
  `--node-compat`.
- **Known failure:** crown reports 20 errors in `component-model`.
- **The first wasm harness runs after a rebuild time out.** wasmtime compiles a new
  `starling.wasm` in each of the parallel processes until its cache holds the module, which can
  exceed the 30 s timeout. The wasm runs also time out when anything else loads the machine. The
  harness warns when the runtime binary is older than the last commit, since `just test-wasm`
  doesn't build `target/wasm32-wasip3/release/starling.wasm`.
