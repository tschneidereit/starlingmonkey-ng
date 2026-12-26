#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception
#
# End-to-end test of the runtime component: build the debug starling.wasm and run JS scripts with
# it under wasmtime: a hello-world that logs before and after a timer, a top level that rejects
# after a timer, which fails the run, and the Node.js test scripts that use host I/O.
# `RUNTIME_TARGET` picks the target, as for `scripts/build-runtime.sh`. The Node.js scripts are
# skipped for wasm32-wasip2, whose runtime doesn't support `--node-compat`.
set -euo pipefail

cd "$(dirname "$0")/.."
. scripts/wasm-target.sh
ROOT="$PWD"
TARGET="$(wasm_target "${RUNTIME_TARGET:-p3}")"

./scripts/build-runtime.sh --debug
RUNTIME="$(runtime_path "$TARGET" debug)"
RUNTIME="$(cd "$(dirname "$RUNTIME")" && pwd)/$(basename "$RUNTIME")"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
cd "$WORK"

cat >hello.js <<'JS'
console.log("hello from JS");
setTimeout(() => {
  console.log("timer fired");
}, 10);
JS

cat >late_rejection.js <<'JS'
await new Promise((resolve) => setTimeout(resolve, 10));
throw new Error("late top-level failure");
JS

run_script() {
    wasmtime run --dir=.::/cwd --dir=. -Shttp=y "$RUNTIME" "$@"
}

output=$(run_script hello.js)
echo "$output"
[[ "$output" == *"hello from JS"* ]] || { echo "FAIL: missing console output"; exit 1; }
[[ "$output" == *"timer fired"* ]] || { echo "FAIL: missing timer output"; exit 1; }
[[ "$output" == *"hello from JS"*"timer fired"* ]] || { echo "FAIL: console/timer output out of order"; exit 1; }

if errors=$(run_script late_rejection.js 2>&1 >/dev/null); then
    echo "FAIL: a late top-level rejection must fail the run"; exit 1
fi
echo "$errors"
[[ "$errors" == *"late top-level failure"* ]] || { echo "FAIL: missing rejection message"; exit 1; }

if [[ "$TARGET" == wasm32-wasip2 ]]; then
    echo "SKIP: the Node.js test scripts need a wasm32-wasip3 runtime"
    echo "runtime e2e OK"
    exit 0
fi

# Run the Node.js test script $1 from the repository's root. `fs.mjs` reads `Cargo.toml` from the
# working directory and creates its files in `/tmp`.
run_node_script() {
    (cd "$ROOT" && wasmtime run --dir=.::/cwd --dir=. --dir=/tmp \
        -Sinherit-env=y,inherit-network=y,http=y,tcp=y,udp=y,p3=y \
        "$RUNTIME" --node-compat --node-http-listen "crates/builtins/node/tests/js/$1")
}

# The Node.js test scripts that use host I/O, on wasm.
for script in fs.mjs net.mjs dns.mjs http2.mjs; do
    if ! output=$(run_node_script "$script" 2>&1); then
        echo "$output"
        echo "FAIL: $script"
        exit 1
    fi
done

stdin_output=$(printf 'a\nb\n' | run_node_script stdin.mjs)
[[ "$stdin_output" == '{"lines":["a","b"]}' ]] || {
    echo "$stdin_output"
    echo "FAIL: process.stdin"
    exit 1
}

echo "runtime e2e OK"
