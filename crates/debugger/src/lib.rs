// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Script debugging over the Debug Adapter Protocol.
//!
//! [`register`] installs the runtime hooks. If `--debug` is set, the session starts before the
//! content script. For `stdio`, for `connect` with a reachable client, and for `listen` with
//! `,wait`, the content script waits until the DAP client sends `configurationDone`. [`finish`]
//! ends the session before the process exits. In an instance resumed from a snapshot,
//! `start_after_resume` starts the session from `STARLING_DEBUG` instead.

mod connection;
mod debugger_global;
#[cfg(not(target_arch = "wasm32"))]
mod native;
mod sequencer;
mod session;
#[cfg(target_arch = "wasm32")]
mod wasm;

pub use session::{
    allow_debugging_in_snapshot, before_request, dispatch_arrived, finish, finish_run, register,
    register_for_serve, serve_while_running, terminated, RunningLoop,
};
#[cfg(target_arch = "wasm32")]
pub use session::{before_export, exit_if_terminated, start_after_resume};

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
