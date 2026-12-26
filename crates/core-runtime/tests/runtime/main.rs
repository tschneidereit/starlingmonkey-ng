// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The integration tests that also run on wasm targets. They share one test binary, so a wasm test
//! run compiles the engine once for all of them.

mod debugger_realm;
mod event_loop;
mod js_api;
mod runtime_hooks;
mod snapshot_idle;
#[cfg(target_arch = "wasm32")]
mod wasm_memory;
