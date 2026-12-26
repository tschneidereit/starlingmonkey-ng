// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The memory that a long-lived wasm instance uses. With the engine's default limits, these tests fail.

use core_runtime::config::RuntimeConfig;
use core_runtime::runtime::Runtime;

/// The size of the linear memory in MiB.
fn memory_mib() -> usize {
    core::arch::wasm32::memory_size(0) / 16
}

/// Garbage in the nursery, the tenured heap and `malloc` memory is collected before it takes much
/// more memory than is in use.
#[test]
fn garbage_does_not_grow_the_memory() {
    let runtime = Runtime::init(&RuntimeConfig::default()).unwrap();
    let scope = runtime.default_global();
    let before = memory_mib();
    js::compile::evaluate(
        &scope,
        "const kept = [];
         for (let i = 0; i < 200000; i++) {
             kept[i % 2000] = { id: i, name: 'row ' + i, tags: ['a', String(i)], bytes: new Uint8Array(300) };
         }",
    )
    .unwrap();
    let growth = memory_mib() - before;
    assert!(growth < 64, "the memory grew by {growth} MiB");
}
