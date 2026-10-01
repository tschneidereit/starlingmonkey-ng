// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Bundles the debugger's DAP adapter, `adapter/src`, into `$OUT_DIR/adapter.js`, which
//! `debugger_global.rs` embeds. The bundle is built by the adapter's `bundle` npm script with the
//! esbuild in `adapter/node_modules`. If `adapter/node_modules` is missing, or older than
//! `adapter/package-lock.json`, `npm ci` installs it first. Node and npm must be on `PATH`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

/// The adapter's npm package, relative to this crate.
const ADAPTER: &str = "adapter";

fn main() {
    let adapter = Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join(ADAPTER);
    let installed = adapter.join("node_modules/.package-lock.json");
    let lock = adapter.join("package-lock.json");
    for input in ["src", "package.json", "package-lock.json", "tsconfig.json"] {
        println!("cargo::rerun-if-changed={ADAPTER}/{input}");
    }
    println!("cargo::rerun-if-changed={ADAPTER}/node_modules/.package-lock.json");

    if modified(&installed).is_none_or(|installed| modified(&lock) > Some(installed)) {
        npm(&adapter, &["ci", "--silent", "--no-audit", "--no-fund"]);
    }
    let bundle = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("adapter.js");
    let outfile = format!("--outfile={}", bundle.display());
    npm(&adapter, &["run", "--silent", "bundle", "--", &outfile]);
}

/// Runs `npm <args>` in `dir`. Panics if npm can't be started or fails.
fn npm(dir: &Path, args: &[&str]) {
    let program = if cfg!(windows) { "npm.cmd" } else { "npm" };
    let status = Command::new(program)
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap_or_else(|error| {
            panic!(
                "Bundling the debugger's DAP adapter needs Node and npm on `PATH`, but `{program}` \
                 couldn't be started: {error}"
            )
        });
    assert!(
        status.success(),
        "`npm {}` in {} failed with {status}",
        args.join(" "),
        dir.display()
    );
}

/// Returns the modification time of `path`, or `None` if it doesn't exist.
fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
}
