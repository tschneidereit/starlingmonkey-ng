// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Garbage collections triggered by memory outside the GC heap.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use mozjs::jsapi::GCReason;

use super::scope::Scope;

/// The registered bytes up to which no collection is triggered.
const MIN_THRESHOLD: usize = 64 * 1024 * 1024;

/// The bytes registered by the runtimes of a thread.
#[derive(Default)]
struct Registered {
    /// The bytes of all [`ExternalMemory`] values that exist.
    live: Arc<AtomicUsize>,
    /// The lowest value of `live` seen since the last collection. Garbage can be finalized on a
    /// helper thread after a collection returns, so this approaches the size of what is reachable.
    retained: Cell<usize>,
}

crate::instance_local! {
    static REGISTERED: Registered = Registered::default();
}

/// Memory that is freed when a GC thing is finalized and that isn't part of the GC heap, such as
/// the contents of an external `ArrayBuffer`.
///
/// SpiderMonkey schedules collections without counting this memory, so garbage that owns it would
/// pile up. The owner keeps this value as long as the memory. A class whose private data owns the
/// memory uses [`AssociatedMemory`](super::AssociatedMemory) instead.
pub struct ExternalMemory {
    bytes: usize,
    live: Arc<AtomicUsize>,
}

impl ExternalMemory {
    /// Register `bytes` bytes. Runs a full garbage collection first if more than 64 MiB are
    /// registered then, and more than twice the bytes that the last collection left.
    pub fn new(scope: &Scope<'_>, bytes: usize) -> Self {
        let (live, retained) =
            REGISTERED.with(|registered| (registered.live.clone(), registered.retained.get()));
        let current = live.load(Ordering::Relaxed);
        let mut retained = retained.min(current);
        if current.saturating_add(bytes) > MIN_THRESHOLD.max(retained.saturating_mul(2)) {
            super::gc(scope, GCReason::TOO_MUCH_MALLOC);
            retained = live.load(Ordering::Relaxed);
        }
        REGISTERED.with(|registered| registered.retained.set(retained));
        live.fetch_add(bytes, Ordering::Relaxed);
        ExternalMemory { bytes, live }
    }
}

impl Drop for ExternalMemory {
    fn drop(&mut self) {
        self.live.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}
