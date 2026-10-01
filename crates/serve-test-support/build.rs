// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Sets the `wasm_component` cfg while `STARLING_WASM_COMPONENT` is set. Without it, the tests in
//! `tests/debugger_wasm.rs` are ignored.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(wasm_component)");
    println!("cargo::rerun-if-env-changed=STARLING_WASM_COMPONENT");
    if std::env::var_os("STARLING_WASM_COMPONENT").is_some() {
        println!("cargo::rustc-cfg=wasm_component");
    }
}
