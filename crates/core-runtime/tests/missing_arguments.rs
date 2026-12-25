// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! A call without a required argument throws before any argument is converted.

// This file contains nothing platform-specific, so skip it on wasm32.
#![cfg(not(target_arch = "wasm32"))]

use core_runtime::jsnamespace;
use core_runtime::test_util::eval_with_setup;
use js::gc::scope::Scope;

#[jsnamespace(name = "strict")]
mod strict {
    pub fn repeat(text: String, count: u32) -> String {
        text.repeat(count as usize)
    }
}

fn setup() {
    core_runtime::runtime::register_global_initializer(|scope: &Scope<'_>, global| {
        strict::add_to_global(scope, global);
    });
}

#[test]
fn a_missing_required_argument_throws_before_conversions_run() {
    let result = eval_with_setup(
        setup,
        "let converted = 0;
         const text = { toString() { converted++; return 'a'; } };
         let error;
         try { strict.repeat(text); } catch (e) { error = `${e.name}: ${e.message}`; }
         [error, converted, strict.repeat(text, 2), converted].join()",
    );
    assert_eq!(result, "TypeError: Not enough arguments,0,aa,1");
}
