// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The `.length` of a class constructor: the value of `length = N` in the `#[constructor]`
//! attribute.

// This file contains nothing platform-specific, so skip it on wasm32.
#![cfg(not(target_arch = "wasm32"))]

use core_runtime::test_util::eval_with_setup;
use core_runtime::{jsclass, jsmethods};
use js::error::ExnThrown;
use js::gc::scope::Scope;

#[jsclass]
struct Counted {
    start: f64,
}

#[jsmethods]
impl Counted {
    #[constructor(length = 2)]
    fn new(&self, start: Option<f64>) -> Result<(), ExnThrown> {
        self.data_mut().start = start.unwrap_or(1.0);
        Ok(())
    }

    #[getter]
    fn start(&self) -> f64 {
        self.data().start
    }
}

fn setup() {
    core_runtime::runtime::register_global_initializer(|scope: &Scope<'_>, global| {
        Counted::add_to_global(scope, global);
    });
}

#[test]
fn class_constructors_take_their_length_from_the_marker() {
    let result = eval_with_setup(
        setup,
        "[Counted.length, new Counted().start, new Counted(3).start].join()",
    );
    assert_eq!(result, "2,1,3");
}
