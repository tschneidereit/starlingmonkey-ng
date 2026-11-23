#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception
#
# Run the VS Code extension's tests against the native runtime and the p3 runtime component, and
# fail if any test is skipped. The tests that debug a runtime are skipped if the runtime they need
# is missing, or for the component, if wasmtime isn't on PATH.
#
# Usage:
#   ./scripts/test-vscode-extension.sh <starlingmonkey> <starling.wasm>
set -euo pipefail

if [ $# -ne 2 ]; then
    echo "usage: $0 <starlingmonkey> <starling.wasm>" >&2
    exit 1
fi
for file in "$1" "$2"; do
    if [ ! -f "$file" ]; then
        echo "$file doesn't exist" >&2
        exit 1
    fi
done
if ! command -v wasmtime >/dev/null; then
    echo "wasmtime isn't on PATH" >&2
    exit 1
fi

STARLINGMONKEY="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
STARLING_RUNTIME="$(cd "$(dirname "$2")" && pwd)/$(basename "$2")"
export STARLINGMONKEY STARLING_RUNTIME

cd "$(dirname "$0")/../crates/debugger/vscode-extension"
tap="$(mktemp)"
trap 'rm -f "$tap"' EXIT
# The spec reporter writes the usual output, and the TAP reporter writes the summary read below.
NODE_OPTIONS="${NODE_OPTIONS:-} --test-reporter=spec --test-reporter-destination=stdout \
--test-reporter=tap --test-reporter-destination=$tap" npm test

skipped="$(sed -n 's/^# skipped \([0-9]*\)$/\1/p' "$tap")"
if [ -z "$skipped" ]; then
    echo "the test run reported no count of skipped tests" >&2
    exit 1
fi
if [ "$skipped" -ne 0 ]; then
    echo "$skipped of the VS Code extension's tests were skipped:" >&2
    grep -E '^ *(not )?ok .* # SKIP' "$tap" >&2 || true
    exit 1
fi
