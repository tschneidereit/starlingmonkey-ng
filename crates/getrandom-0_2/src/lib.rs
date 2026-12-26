// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The API of `getrandom` 0.2 that `ring` uses, for `[patch.crates-io]` in the workspace's
//! `Cargo.toml`.
//!
//! The published crate's WASI backend calls WASIp1's `random_get`, which would make the component
//! import WASIp2 interfaces. On wasm, this crate gets its bytes from `platform::random::fill`, and
//! natively from `getrandom` 0.4.

use std::fmt;

/// The error of [`getrandom`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error(());

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the platform provides no random bytes")
    }
}

impl std::error::Error for Error {}

/// Fill `dest` with cryptographically secure random bytes. This never fails on wasm.
pub fn getrandom(dest: &mut [u8]) -> Result<(), Error> {
    fill(dest)
}

#[cfg(not(target_arch = "wasm32"))]
fn fill(dest: &mut [u8]) -> Result<(), Error> {
    getrandom_os::fill(dest).map_err(|_| Error(()))
}

#[cfg(target_arch = "wasm32")]
fn fill(dest: &mut [u8]) -> Result<(), Error> {
    extern "Rust" {
        /// `platform::random::fill`, which the `platform` crate exports under this name.
        fn starling_random_fill(bytes: &mut [u8]);
    }
    // SAFETY: the signature is that of the definition in `platform::random`.
    unsafe { starling_random_fill(dest) };
    Ok(())
}
