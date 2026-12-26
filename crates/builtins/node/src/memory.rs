// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The memory figures `node:process` and `node:v8` report, in bytes. They come from SpiderMonkey's
//! garbage collector, and on wasm from the size of the linear memory.

use js::gc::scope::Scope;
use js::gc::{get_heap_usage, get_parameter, JSGCParamKey};

/// The size of the garbage-collected heap and its limit.
#[derive(Clone, Copy)]
pub(crate) struct HeapFigures {
    /// The size of the nursery, where new objects are allocated.
    pub(crate) nursery: f64,
    /// The size of the memory chunks of the tenured heap.
    pub(crate) tenured: f64,
    /// The size of the arenas in use in the tenured heap.
    pub(crate) tenured_used: f64,
    /// The size the tenured heap can grow to: the engine's limit, and on wasm at most the size that
    /// the linear memory leaves room for.
    pub(crate) limit: f64,
}

impl HeapFigures {
    /// The current figures of the engine's heap.
    pub(crate) fn current(scope: &Scope<'_>) -> Self {
        let parameter = |key| f64::from(get_parameter(scope, key));
        let tenured_used = get_heap_usage(scope) as f64;
        let chunks = parameter(JSGCParamKey::JSGC_TOTAL_CHUNKS);
        let limit = parameter(JSGCParamKey::JSGC_MAX_BYTES);
        HeapFigures {
            nursery: parameter(JSGCParamKey::JSGC_NURSERY_BYTES),
            tenured: chunks * parameter(JSGCParamKey::JSGC_CHUNK_BYTES),
            tenured_used,
            limit: match linear_memory() {
                Some(size) => limit.min(tenured_used + ADDRESS_SPACE - size),
                None => limit,
            },
        }
    }

    /// The size of the whole heap.
    pub(crate) fn total(&self) -> f64 {
        self.nursery + self.tenured
    }

    /// The size of the heap in use. The whole nursery counts, as the engine doesn't report how much
    /// of it is in use.
    pub(crate) fn used(&self) -> f64 {
        self.nursery + self.tenured_used
    }

    /// How much more the heap can grow.
    pub(crate) fn available(&self) -> f64 {
        (self.limit - self.tenured_used).max(0.0)
    }
}

/// The size of a 32-bit address space, the maximum size of a linear memory.
const ADDRESS_SPACE: f64 = 4294967296.0;

/// The size of the instance's linear memory on wasm, and `None` natively.
fn linear_memory() -> Option<f64> {
    #[cfg(target_arch = "wasm32")]
    {
        Some(core::arch::wasm32::memory_size::<0>() as f64 * 65536.0)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        None
    }
}

/// The memory the process occupies: the size of the linear memory on wasm, and 0 natively, where it
/// isn't tracked.
pub(crate) fn resident_set_size() -> f64 {
    linear_memory().unwrap_or(0.0)
}

/// The maximum memory of the process: the size of the address space on wasm, and 0 natively, where
/// no limit is known.
pub(crate) fn constrained_memory() -> f64 {
    linear_memory().map_or(0.0, |_| ADDRESS_SPACE)
}

/// How much more memory the process can allocate: how much the linear memory can still grow on wasm,
/// and how much the engine's heap can still grow natively.
pub(crate) fn available_memory(scope: &Scope<'_>) -> f64 {
    match linear_memory() {
        Some(size) => ADDRESS_SPACE - size,
        None => HeapFigures::current(scope).available(),
    }
}
