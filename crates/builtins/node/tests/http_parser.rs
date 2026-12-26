// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The unit tests of `src/http/parser.rs`, which this file compiles as its `parser` module because
//! the lib has no test harness.

// This file contains nothing platform-specific, so skip it on wasm32.
#![cfg(not(target_arch = "wasm32"))]

use node_builtins::http::METHODS;

/// The `crate::support` items that `parser` calls.
mod support {
    /// The monotonic clock in milliseconds.
    pub fn now_ms() -> f64 {
        platform::clock::monotonic_ns() as f64 / 1e6
    }
}

#[allow(dead_code)]
#[path = "../src/http/parser.rs"]
mod parser;
