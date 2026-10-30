# SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

# The wasm target the `-wasm` recipes build for. The default is `wasm32-wasip3`, which can be
# overridden using `WASM_TARGET`. Valid values are `p2`, `p3` and full triples.
WASM_TARGET := `. ./scripts/wasm-target.sh && wasm_target "${WASM_TARGET:-p3}"`

# The cargo build directory, as a shell expression.
_target := "${CARGO_TARGET_DIR:-" + justfile_directory() + "/target}"
_wasm_out := _target + "/" + WASM_TARGET

# The options that leave the crates wasm32-wasip2 doesn't support out of `--workspace`. They use
# `platform` capabilities that only native and wasm32-wasip3 builds have.
_wasm_exclude := if WASM_TARGET == "wasm32-wasip2" { "--exclude debugger --exclude node-builtins --exclude web-websocket" } else { "" }

# The wasm target of the runtime `scripts/build-runtime.sh` builds, which the componentizer embeds
# and its suites link against. `RUNTIME_TARGET` retargets it, and it defaults to wasm32-wasip3.
RUNTIME_TARGET := `. ./scripts/wasm-target.sh && wasm_target "${RUNTIME_TARGET:-p3}"`
_runtime_out := _target + "/" + RUNTIME_TARGET

# Cargo for the `componentize` workspace, which is separate from the runtime's. Run from inside
# its directory: cargo reads `componentize/.cargo/config.toml`, which points the build directory
# at the repository's `target/`, only from there.
_componentize := "cd " + justfile_directory() + "/componentize && cargo"

# Build in debug mode.
build *TARGET:
    cargo build --features debugmozjs {{TARGET}}

# Build in release mode.
build-release *TARGET:
    cargo build --release {{TARGET}}

# Run all Rust tests.
test *TARGET:
    cargo test --features debugmozjs --workspace {{TARGET}}

# Run all Rust tests in the `test-release` profile: release optimizations without LTO.
test-release *TARGET:
    cargo test --profile test-release --workspace {{TARGET}}

# Run the starling shell with the given args.
run *ARGS:
    cargo run --features debugmozjs -- {{ARGS}}

# Clone the WPT test suite (shallow clone, ~200MB).
[group('wpt')]
clone-wpt-tests *ARGS:
    ./scripts/clone-wpt.sh {{ARGS}}

# Add the hosts entries the WPT server needs to /etc/hosts.
[group('wpt')]
wpt-setup *ARGS:
    cat deps/wpt-hosts | sudo tee -a /etc/hosts

# Run WPT tests, optionally filtering by pattern.
[group('wpt')]
wpt-test *PATTERN:
    @just build
    node tests/wpt-harness/run-wpt.mjs {{PATTERN}}

# Run WPT tests against the release build, optionally filtering by pattern.
[group('wpt')]
wpt-test-release *PATTERN:
    @just build-release
    node tests/wpt-harness/run-wpt.mjs --runtime=target/release/starlingmonkey {{PATTERN}}

# Run WPT tests with verbose output.
[group('wpt')]
wpt-test-verbose *PATTERN:
    @just build
    node tests/wpt-harness/run-wpt.mjs -vv {{PATTERN}}

# Run WPT tests and update expectation files.
[group('wpt')]
wpt-update *PATTERN:
    @just build
    node tests/wpt-harness/run-wpt.mjs --update-expectations {{PATTERN}}

# Run WPT tests with request restrictions disabled (the non-WPT default).
[group('wpt')]
wpt-test-permissive *PATTERN:
    @just build
    node tests/wpt-harness/run-wpt.mjs --permissive {{PATTERN}}

# Run permissive WPT tests and update `permissive_status` expectations.
[group('wpt')]
wpt-update-permissive *PATTERN:
    @just build
    node tests/wpt-harness/run-wpt.mjs --permissive --update-expectations {{PATTERN}}

# Clone Node.js's own tests into `deps/node` for the Node.js test harness.
[group('node')]
clone-node-tests *ARGS:
    ./scripts/clone-node-tests.sh {{ARGS}}

# Download the Node.js release the tests come from into `deps/node-bin`, the fuzzer's oracle.
[group('node')]
fetch-node-oracle:
    ./scripts/fetch-node-oracle.sh

# Run Node.js's tests against the debug build, optionally filtered by substrings of test names.
[group('node')]
node-test *PATTERN:
    @just build
    node tests/node-harness/run-node-tests.mjs {{PATTERN}}

# Run Node.js's tests against the release wasm32-wasip3 `starling.wasm`, built first.
[group('node')]
node-test-wasm *PATTERN:
    RUNTIME_TARGET=p3 ./scripts/build-runtime.sh
    node tests/node-harness/run-node-tests.mjs --target=wasm {{PATTERN}}

# Run Node.js's tests against the release `starling.wasm`, served through `wasi:http`.
[group('node')]
node-test-wasi-http *PATTERN:
    RUNTIME_TARGET=p3 ./scripts/build-runtime.sh
    node tests/node-harness/run-node-tests.mjs --target=wasi-http {{PATTERN}}

# Run the differential fuzzer against the release build, with Node.js as the oracle.
[group('node')]
node-fuzz *ARGS:
    @just build-release
    node tests/node-diff/fuzz.mjs --runtime="{{_target}}/release/starlingmonkey" {{ARGS}}

# Compare the Express and Koa apps under the release build with Node.js (`--mode=` for others).
[group('node')]
express-test *ARGS:
    @just build-release
    node tests/express-apps/run.mjs --runtime="{{_target}}/release/starlingmonkey" {{ARGS}}

# Compare the Express and Koa apps served through `wasi:http` by `wasmtime serve` with Node.js.
[group('node')]
express-test-wasm *ARGS:
    RUNTIME_TARGET=p3 ./scripts/build-runtime.sh
    node tests/express-apps/run.mjs --mode=wasmtime-serve {{ARGS}}

# Crown is formatted with the runtime workspace's toolchain.
#
# Format all code.
fmt:
    cargo fmt
    {{_componentize}} fmt --all
    cargo fmt --manifest-path crown/Cargo.toml

# Check formatting without modifying files. ARGS go to the runtime workspace's `cargo fmt`.
fmt-check *ARGS:
    cargo fmt --check {{ARGS}}
    {{_componentize}} fmt --all --check
    cargo fmt --manifest-path crown/Cargo.toml --check

# Run clippy lints, failing on any warning. ARGS go to the runtime workspace's `cargo clippy`.
clippy *ARGS:
    cargo clippy --features debugmozjs --all-targets {{ARGS}} -- -D warnings
    {{_componentize}} clippy --workspace --all-targets -- -D warnings

# Run clippy lints for the wasm target (`WASM_TARGET`), failing on any warning. ARGS go to
# `cargo clippy`.
clippy-wasm *ARGS:
    cargo clippy --target {{WASM_TARGET}} --features debugmozjs --workspace {{_wasm_exclude}} \
        --lib --bins --tests --examples {{ARGS}} -- -D warnings

# Without arguments, it runs the quick zeal modes over `js`, `core-runtime`, `wit-bridge`,
# `debugger` and the builtin crates except `node-builtins` and `web-websocket`.
# `scripts/test-gc-zeal.sh` documents the arguments.
#
# Run GC zeal stress tests.
gc-zeal *ARGS:
    ./scripts/test-gc-zeal.sh {{ARGS}}

# It checks every workspace library and example natively, then the runtime and its dependencies
# for wasm32-wasip2 and for wasm32-wasip3, which between them include the code only wasm builds
# compile. Then it runs crown's own tests.
#
# Run crown static GC analysis.
check-gc:
    ./scripts/check-crown.sh --workspace --lib --examples
    ./scripts/check-crown.sh -p starlingmonkey --target wasm32-wasip2
    ./scripts/check-crown.sh -p starlingmonkey --target wasm32-wasip3
    cd crown && RUSTC_BOOTSTRAP=1 cargo test

# Needs Node and npm. The `debugger` crate's build script bundles the adapter.
#
# Type-check and lint the debugger's DAP adapter, and run its unit tests.
check-debugger-adapter:
    cd crates/debugger/adapter && npm ci --silent && npm run --silent check && npm test

# Needs Node and npm.
#
# Type-check, lint and bundle the VS Code extension into `crates/debugger/vscode-extension/dist`.
build-vscode-extension:
    cd crates/debugger/vscode-extension && npm ci --silent && npm run --silent check && npm run --silent bundle

# The tests that debug a runtime use `target/debug/starlingmonkey` and
# `target/wasm32-wasip3/release/starling.wasm`, or `STARLINGMONKEY` and `STARLING_RUNTIME`, and are
# skipped if those don't exist. `test-vscode-extension` builds both and fails on a skipped test.
#
# Build and test the VS Code extension.
check-vscode-extension:
    just build-vscode-extension
    cd crates/debugger/vscode-extension && npm test

# The recipe builds the native debug binary and the release p3 component, which needs
# `WASI_SDK_PATH` naming a wasi-sdk that builds p3. The tests need wasmtime on PATH, and a skipped
# test fails the run.
#
# Build and test the VS Code extension, including the tests that debug a runtime.
test-vscode-extension:
    just build-vscode-extension
    just build -p starlingmonkey
    RUNTIME_TARGET=p3 ./scripts/build-runtime.sh
    ./scripts/test-vscode-extension.sh "{{_target}}/debug/starlingmonkey" \
        "{{_target}}/wasm32-wasip3/release/starling.wasm"

# Build the VS Code extension into `crates/debugger/vscode-extension/dist/starling-debug.vsix`.
package-vscode-extension:
    just build-vscode-extension
    cd crates/debugger/vscode-extension && npm run --silent package

# Run basic checks: formatting, clippy, tests, and the componentizer's unit tests.
check:
    just fmt-check --all
    just clippy --all
    just test --examples
    just test-componentize-unit

# `check-debugger-adapter` and `check-vscode-extension` need Node and npm.
#
# Run most checks: `check` + `check-debugger-adapter` + `check-vscode-extension` + `check-gc` +
# `gc-zeal`.
check-all:
    just check
    just check-debugger-adapter
    just check-vscode-extension
    just check-gc
    just gc-zeal

# Run basic checks: formatting, clippy, and the tests on the wasm target.
check-wasm:
    just fmt-check --all
    just clippy-wasm
    just test-wasm --examples

# Build for the wasm target (`WASM_TARGET`, default wasm32-wasip3).
build-wasm *TARGET:
    cargo build --target {{WASM_TARGET}} --features debugmozjs {{TARGET}}

# Build for the wasm target in release mode.
build-wasm-release *TARGET:
    cargo build --target {{WASM_TARGET}} --release {{TARGET}}

# A run with no arguments also runs the wasm serve end-to-end suite. Arguments (a filter,
# `--examples`) reach only the cargo tests and leave that suite out.
#
# Run all Rust tests on the wasm target.
test-wasm *TARGET:
    cargo test --target {{WASM_TARGET}} --features debugmozjs --workspace {{_wasm_exclude}} {{TARGET}}
    @{{ if TARGET == "" { "just test-serve-wasm" } else { "echo 'Skipped the wasm serve end-to-end suite; run it with: just test-serve-wasm'" } }}

# A run with no arguments also runs the wasm serve end-to-end suite against the release build.
#
# Run all Rust tests on the wasm target in the `test-release` profile.
test-wasm-release *TARGET:
    cargo test --target {{WASM_TARGET}} --profile test-release --workspace {{_wasm_exclude}} {{TARGET}}
    @{{ if TARGET == "" { "just test-serve-wasm-release" } else { "echo 'Skipped the wasm serve end-to-end suite; run it with: just test-serve-wasm-release'" } }}

# Snapshot the component with `wasmtime wizer` and serve the result. Needs wasmtime on PATH.
test-wizer *ARGS:
    ./scripts/test-wizer.sh {{ARGS}}

# The recipe builds the component first, with `scripts/build-runtime.sh`, so the componentize
# suites can use the same build. The suite runs it with the wasmtime on PATH.
#
# Run the serve end-to-end suite against the component under `wasmtime serve`.
test-serve-wasm *ARGS:
    RUNTIME_TARGET={{WASM_TARGET}} ./scripts/build-runtime.sh --debug
    STARLING_WASM_COMPONENT="{{_wasm_out}}/debug/starling.wasm" \
        cargo test -p serve-test-support --test serve_wasm_e2e {{ARGS}}

# `test-serve-wasm` against the release component. The harness itself stays a debug build.
test-serve-wasm-release *ARGS:
    @just build-wasm-release -p starlingmonkey
    STARLING_WASM_COMPONENT="{{_wasm_out}}/release/starling.wasm" \
        cargo test -p serve-test-support --test serve_wasm_e2e {{ARGS}}

# The recipe builds the p3 component first, with `just build-runtime-debug`, so the componentize
# suites can use the same build. That needs `WASI_SDK_PATH` naming a wasi-sdk that builds p3. The
# suite runs the component under `wasmtime run` and `wasmtime serve`, and needs wasmtime on PATH.
#
# Run the wasm debugger tests: a DAP client debugs the p3 component.
test-debugger-wasm *ARGS:
    RUNTIME_TARGET=p3 ./scripts/build-runtime.sh --debug
    STARLING_WASM_COMPONENT="{{_target}}/wasm32-wasip3/debug/starling.wasm" \
        cargo test -p serve-test-support --test debugger_wasm {{ARGS}}

# Build the `starling-dap-relay` component for wasm32-wasip3 in release mode.
build-dap-relay:
    cargo build -p dap-relay --target wasm32-wasip3 --release

# The recipe builds the relay first. The tests run it under `wasmtime run`, and need wasmtime on
# PATH.
#
# Run the relay tests: a DAP client debugs a native debuggee through the relay component.
test-dap-relay *ARGS:
    @just build-dap-relay
    STARLING_DAP_RELAY="{{_target}}/wasm32-wasip3/release/dap_relay.wasm" \
        cargo test --features debugmozjs -p starlingmonkey --test debugger_relay {{ARGS}}

# Run WPT tests against the wasm binary.
[group('wpt')]
wpt-test-wasm *PATTERN:
    @just build-wasm
    node tests/wpt-harness/run-wpt.mjs --target=wasm --runtime="{{_wasm_out}}/debug/starling.wasm" {{PATTERN}}

# Run WPT tests against the wasm binary with verbose output.
[group('wpt')]
wpt-test-wasm-verbose *PATTERN:
    @just build-wasm
    node tests/wpt-harness/run-wpt.mjs --target=wasm --runtime="{{_wasm_out}}/debug/starling.wasm" -vv {{PATTERN}}

# Run WPT tests against the wasm binary and update expectations.
[group('wpt')]
wpt-update-wasm *PATTERN:
    @just build-wasm
    node tests/wpt-harness/run-wpt.mjs --target=wasm --runtime="{{_wasm_out}}/debug/starling.wasm" --update-expectations {{PATTERN}}

# Each test runs inside a `fetch` handler rather than as a one-shot command. The server runs each
# request in its own global (`--serve-isolated`) and one at a time, so tests can't collide through
# shared global state.
#
# Run WPT tests through a native serve-mode runtime.
[group('wpt')]
wpt-test-serve *PATTERN:
    @just build
    node tests/wpt-harness/run-wpt.mjs --mode=serve {{PATTERN}}

# Each test runs inside a `fetch` handler of a Wizer snapshot. The harness passes
# `--max-instance-reuse-count 1` to `wasmtime serve`, since a WASIp3 host reuses an instance for
# many requests by default. Drop `--wizen` to skip the snapshot step.
#
# Run WPT tests against the wasm binary through a serve-mode runtime, pre-initialized with Wizer.
[group('wpt')]
wpt-test-wasm-serve *PATTERN:
    @just build-wasm
    node tests/wpt-harness/run-wpt.mjs --target=wasm --runtime="{{_wasm_out}}/debug/starling.wasm" --mode=serve --wizen {{PATTERN}}

# Run WPT across every configuration: both targets, each as a command and as a server.
[group('wpt')]
wpt-test-all *PATTERN:
    @just wpt-test {{PATTERN}}
    @just wpt-test-wasm {{PATTERN}}
    @just wpt-test-wasm-serve {{PATTERN}}
    @just wpt-test-serve {{PATTERN}}

# Build the runtime component (starling.wasm) that releases ship, in release mode.
build-runtime:
    ./scripts/build-runtime.sh

# The componentize suites and `test-runtime` run against this build.
#
# Build the runtime component (starling.wasm) in debug mode, with `debugmozjs`.
build-runtime-debug:
    ./scripts/build-runtime.sh --debug

# Build the release runtime, then install `starling-componentize` with it embedded.
install-componentize:
    ./scripts/build-runtime.sh
    export STARLING_EMBED_RUNTIME="{{_runtime_out}}/release/starling.wasm" && \
        {{_componentize}} install --path . --locked

# The componentizer is built from this checkout, and embeds the wasm32-wasip3 runtime
# `just build-runtime` writes, or none if there is no such build. ARGS are passed through
# unchanged, and it runs in the directory `just` was invoked from, so relative paths in them
# resolve there. For example:
#
#   just componentize --export-http componentize app.js -o app.wasm
#   just componentize -w wit -n app types -o app.d.ts
#
# Run `starling-componentize` with ARGS.
[no-cd]
[positional-arguments]
componentize *ARGS:
    @{{_componentize}} build -q --bin starling-componentize
    @"{{_target}}/debug/starling-componentize" "$@"

# The packages are the one that resolves the binary and the one for this platform, which holds a
# release build with the release runtime embedded. `componentize/npm/package.mjs` documents the
# layout, and `.github/workflows/release.yml` builds and publishes every platform's packages.
# VERSION defaults to the workspace's version, in `Cargo.toml`. The packages' tarballs go to
# `target/npm/tarballs`.
#
# Assemble the npm packages of `starling-componentize` for this platform in `target/npm`.
npm-componentize VERSION="":
    ./scripts/build-runtime.sh
    export STARLING_EMBED_RUNTIME="{{_runtime_out}}/release/starling.wasm" && \
        {{_componentize}} build --release --locked --bin starling-componentize
    rm -rf "{{_target}}/npm"
    node componentize/npm/package.mjs {{ if VERSION == "" { "" } else { "--version " + VERSION } }} \
        --out "{{_target}}/npm" --pack "{{_target}}/npm/tarballs" \
        "$(node -p 'process.platform + "-" + process.arch')={{_target}}/release/starling-componentize"

# End-to-end test of the debug runtime component (build, run scripts under wasmtime).
test-runtime:
    ./scripts/test-runtime.sh

# Each suite is a test target in `componentize/tests/`, and each file's head comment describes
# what it covers. `componentize` is a workspace of its own (see its `Cargo.toml`), so its recipes
# run cargo from its directory rather than with `-p`. ARGS go to `test-componentize-only`.
#
# Build the debug runtime, then run every componentization suite against it.
test-componentize *ARGS:
    just build-runtime-debug
    just test-componentize-only {{ARGS}}

# The suites use the runtime build STARLING_RUNTIME names, by default the one
# `just build-runtime-debug` writes, and this recipe never rebuilds it, so editing a test rebuilds
# neither the runtime nor SpiderMonkey. A missing runtime build fails the suites with its path.
# ARGS go to libtest, so `just test-componentize-only echo_stream` runs only the matching tests
# and componentizes only the `streams` world. `scripts/test-componentize.sh` runs several suites
# at a time and describes how many.
#
# Run the componentization suites against a prebuilt runtime (no runtime build).
test-componentize-only *ARGS:
    export STARLING_RUNTIME="${STARLING_RUNTIME:-{{_runtime_out}}/debug/starling.wasm}" && \
        ./scripts/test-componentize.sh --nocapture {{ARGS}}

# Run the unit tests of the componentizer's workspace. They need no runtime build.
test-componentize-unit:
    {{_componentize}} test --workspace --lib

# For a world exporting `wasi:http/handler`, the interface's declarations come from the runtime
# build STARLING_RUNTIME names, or else from the one the componentizer embeds.
#
#   just ts-bindings <wit-path> [<world>]   # print the .d.ts to stdout
#   just ts-bindings --export-cli           # the built-in cli/run world
#   just ts-bindings --export-http          # the built-in serve world
#   just ts-bindings componentize/tests/wit_to_ts/primitives.wit primitives
#
# Omitting <world> selects the only world of the last package the WIT path loads.
#
# Print the TypeScript declaration (`.d.ts`) of the guest JS module a WIT world expects.
[no-cd]
ts-bindings WIT WORLD="":
    @just --justfile "{{justfile()}}" componentize \
        {{ if WIT == "--export-cli" { "--export-cli" } else if WIT == "--export-http" { "--export-http" } else { "-w '" + WIT + "'" + if WORLD == "" { "" } else { " -n '" + WORLD + "'" } } }} \
        types
