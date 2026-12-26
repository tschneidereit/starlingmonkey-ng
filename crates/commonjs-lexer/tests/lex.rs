// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception
#![cfg(not(target_arch = "wasm32"))]

use commonjs_lexer::{lex, Exports};

/// Exports and reexports are found, and an ES module has none.
#[test]
fn exports_and_reexports_are_found() {
    let exports = lex(
        "#!/usr/bin/env node\nif (x) exports.a = 1; exports['ü'] = 2; exports.a = 3;\n\
         module.exports = require('./dep');",
    );
    assert_eq!(exports.names, ["a", "ü"]);
    assert_eq!(exports.reexports, ["./dep"]);
    assert_eq!(lex("export const a = 1;"), Exports::default());
    assert_eq!(lex(""), Exports::default());
}
