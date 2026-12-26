// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Platform abstraction layer for host capabilities that need different
//! implementations natively, on WASIp2 and on WASIp3.
//!
//! Builtins call the backend-agnostic APIs here. Each capability holds its
//! platform-agnostic parts in one module and its backends in `<capability>_native`,
//! `<capability>_p2` and `<capability>_p3` modules, or `<capability>_wasm` for both wasm targets,
//! selected with `#[cfg]` on `target_arch` and `target_env`. The capabilities are HTTP
//! ([`http`]), used by `fetch`, the monotonic clock ([`clock`]), random bytes ([`random`]), files held
//! in a component's snapshot ([`embedded`]), and on wasm, running futures on the host's executor
//! ([`task`]). Natively and on WASIp3, they also
//! include the filesystem ([`fs`]), the process ([`process`]), child processes ([`child`]), TCP
//! sockets and name lookup ([`net`]), and TLS client sessions ([`tls`]). [`stream`] holds the
//! WASIp3 stream pumps those build on.

#[cfg(any(not(target_arch = "wasm32"), target_env = "p3"))]
pub mod child;
pub mod clock;
pub mod embedded;
#[cfg(any(not(target_arch = "wasm32"), target_env = "p3"))]
pub mod fs;
pub mod http;
#[cfg(not(target_arch = "wasm32"))]
mod http_native;
#[cfg(target_env = "p2")]
mod http_p2;
#[cfg(target_env = "p3")]
mod http_p3;
#[cfg(target_arch = "wasm32")]
mod http_wasm;
#[cfg(any(not(target_arch = "wasm32"), target_env = "p3"))]
pub mod net;
#[cfg(not(target_arch = "wasm32"))]
mod net_native;
#[cfg(target_env = "p3")]
mod net_wasm;
#[cfg(any(not(target_arch = "wasm32"), target_env = "p3"))]
pub mod process;
pub mod random;
#[cfg(target_env = "p3")]
pub mod stream;
#[cfg(target_arch = "wasm32")]
pub mod task;
#[cfg(target_env = "p2")]
mod task_p2;
#[cfg(any(not(target_arch = "wasm32"), target_env = "p3"))]
pub mod tls;

/// Run `future` to completion, blocking the current task.
///
/// Tasks that the enclosing task spawned with `spawn_local` don't run while this blocks. Tasks
/// spawned by `future` run, and this returns only once they completed and no operation `future`
/// polled is pending. An operation that can stay pending must be cancelled inside `future`.
///
/// Blocking holds the component instance's lock, which stalls every other task of the instance.
/// Callers must not block inside a synchronous export, where blocking traps.
#[cfg(target_env = "p3")]
pub fn block_on<T>(future: impl std::future::Future<Output = T>) -> T {
    wit_bindgen::block_on(future)
}
