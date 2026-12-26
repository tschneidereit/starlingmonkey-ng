// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Compiles merve, the C++ lexer in `merve/`.

use std::env;

fn main() {
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++20")
        .flags(["-fno-exceptions", "-fno-rtti"])
        .include("merve")
        .file("merve/merve.cpp")
        .warnings(false);
    if env::var("CARGO_CFG_TARGET_ARCH").is_ok_and(|arch| arch == "wasm32") {
        // mozjs-sys links the C++ standard library.
        build.cpp_link_stdlib(None);
    }
    build.compile("merve");
    println!("cargo:rerun-if-changed=merve");
}
