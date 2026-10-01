#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception
#
# Fail unless the `debugger` crate's wasm32-wasip3 build uses the `wit-bindgen` revision that the
# workspace's `[patch.crates-io]` names. Cargo only warns about a patch that matches no
# dependency, for example after a version bump on either side, and then builds the crates.io
# release instead.
#
# Usage:
#   ./scripts/check-wit-bindgen-patch.sh [<workspace Cargo.toml>]
set -euo pipefail

manifest="${1:-$(dirname "$0")/../Cargo.toml}"
rev="$(sed -n 's/^wit-bindgen = { git = "[^"]*", rev = "\([0-9a-f]*\)" }$/\1/p' "$manifest")"
if [ -z "$rev" ]; then
    echo "$manifest has no \`wit-bindgen = { git = ..., rev = ... }\` patch" >&2
    exit 1
fi

if ! tree="$(cargo tree --manifest-path "$manifest" --locked -p debugger --target wasm32-wasip3 \
    -e normal --depth 1 --prefix none 2>&1)"; then
    echo "$tree" >&2
    exit 1
fi
if grep -q 'was not used in the crate graph' <<<"$tree"; then
    echo "a patch in $manifest is unused:" >&2
    echo "$tree" >&2
    exit 1
fi
used="$(grep '^wit-bindgen v' <<<"$tree" || true)"
if ! grep -q "rev=$rev" <<<"$used"; then
    echo "the wasm32-wasip3 build of \`debugger\` uses ${used:-no wit-bindgen}, not revision $rev" >&2
    exit 1
fi
echo "debugger uses $used"
