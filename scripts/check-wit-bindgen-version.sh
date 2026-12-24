#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception
#
# Fail unless the wasm32-wasip2 and wasm32-wasip3 builds of the runtime each contain exactly one
# `wit-bindgen` version. A task spawned through one version isn't polled by the executor of
# another, and `wasip2`, `wasip3` and `wit-dylib-ffi` each choose their own version.
#
# Usage:
#   ./scripts/check-wit-bindgen-version.sh
set -euo pipefail

cd "$(dirname "$0")/.."

for target in wasm32-wasip2 wasm32-wasip3; do
    tree="$(cargo tree --locked -p starlingmonkey --target "$target" -e normal --prefix none)"
    versions="$(sed -n 's/^wit-bindgen \(v[^ ]*\).*/\1/p' <<<"$tree" | sort -u)"
    if [ "$(wc -l <<<"$versions")" -ne 1 ] || [ -z "$versions" ]; then
        echo "the $target build contains these wit-bindgen versions, instead of exactly one:" >&2
        echo "${versions:-none}" >&2
        exit 1
    fi
    echo "$target uses wit-bindgen $versions"
done
