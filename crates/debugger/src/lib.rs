// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Script debugging over the Debug Adapter Protocol.
//!
//! [`register`] installs the runtime hooks. If `--debug` is set, the session starts before the
//! content script. For `stdio`, for `connect` with a reachable client, and for `listen` with
//! `,wait`, the content script waits until the DAP client sends `configurationDone`. [`finish`]
//! ends the session before the process exits.

#[cfg(not(target_arch = "wasm32"))]
mod connection;
#[cfg(not(target_arch = "wasm32"))]
mod debugger_global;
#[cfg(not(target_arch = "wasm32"))]
mod native;
#[cfg(not(target_arch = "wasm32"))]
mod sequencer;
#[cfg(not(target_arch = "wasm32"))]
mod session;

#[cfg(not(target_arch = "wasm32"))]
pub use session::{
    before_request, dispatch_arrived, finish, finish_run, register, register_for_serve,
    serve_while_running, terminated, RunningLoop,
};

/// Exported for `tests/internals.rs` only.
#[doc(hidden)]
pub mod internals {
    pub use crate::connection::{Connection, Listener, LocalFuture, Received};
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::native::{
        tcp::{listen, open},
        threads::{ThreadConnection, Utf8Chunks},
    };
    pub use crate::sequencer::Sequencer;
    pub use crate::session::{debugger_loop, release};
}
