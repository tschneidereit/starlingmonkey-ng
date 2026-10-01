// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! End-to-end tests of `starlingmonkey --debug`, driven by a DAP client. [`stdio`], [`tcp`] and
//! [`transports`] cover the transports, [`serve`] sessions while serving, [`lifecycle`] how
//! sessions start and end, and [`breakpoints`], [`exceptions`], [`requests`] and [`source_maps`]
//! the adapter's features.

#![cfg(not(target_arch = "wasm32"))]

mod breakpoints;
mod exceptions;
mod lifecycle;
mod requests;
mod serve;
mod source_maps;
mod stdio;
mod tcp;
mod transports;

use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;

use serve_test_support::dap::Dap;
use serve_test_support::debuggee::{spawn_piped, Debuggee, Spawned};

const STARLINGMONKEY: &str = env!("CARGO_BIN_EXE_starlingmonkey");

/// The `starlingmonkey` binary under test, for the scenarios in [`serve_test_support::scenarios`].
fn native() -> Debuggee {
    Debuggee::Native(STARLINGMONKEY.into())
}

/// Start `starlingmonkey <args>` with stdout and stderr piped.
fn spawn(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Spawned {
    let mut command = Command::new(STARLINGMONKEY);
    command.args(args);
    spawn_piped(command)
}

/// Start `starlingmonkey --debug=stdio <args>`.
fn spawn_dap_with_args(args: &[&str]) -> Dap {
    Dap::spawn(Command::new(STARLINGMONKEY), args)
}

/// Start `starlingmonkey --debug=stdio <script>`.
fn spawn_dap(script: &Path) -> Dap {
    spawn_dap_with_args(&[script.to_str().expect("UTF-8 script path")])
}
