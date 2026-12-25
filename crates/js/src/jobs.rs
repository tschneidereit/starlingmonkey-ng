// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Job queue (microtask) management.
//!
//! SpiderMonkey requires a job queue to execute promise continuations and other
//! microtasks. This module provides wrappers for configuring and draining the
//! queue.

use std::cell::{Cell, RefCell};
use std::ptr::NonNull;

use crate::gc::handle::RootedHeap;
use crate::gc::scope::{RootScope, Scope};
use mozjs::jsapi::{JSContext as RawJSContext, PromiseRejectionHandlingState};
use mozjs::rust::wrappers2;
use mozjs_sys::jsval::ObjectValue;

use super::error::ExnThrown;

crate::instance_local! {
    /// Promises rejected while no handler was attached, in rejection order, until
    /// [`take_unhandled_rejections`] takes them. A promise that gets a handler first is removed
    /// once no unhandled promise follows it.
    static UNHANDLED_REJECTIONS: RefCell<Vec<RootedHeap<crate::promise::Promise>>> =
        const { RefCell::new(Vec::new()) };

    /// Jobs taken out of the job queue by [`hold_jobs_queued_during`], in queue order, until
    /// [`run_jobs`] enqueues them again.
    static HELD_JOBS: RefCell<Vec<RootedHeap<crate::object::Object>>> =
        const { RefCell::new(Vec::new()) };

    /// Set while [`hold_jobs_queued_during`] runs its closure.
    static HOLDING: Cell<bool> = const { Cell::new(false) };
}

/// Enable SpiderMonkey's built-in internal job queue.
///
/// This is the simplest way to get Promise resolution working. Must be called
/// before any promises are created. Call [`run_jobs`] after evaluation to
/// drain the queue.
pub fn use_internal_job_queues(scope: &Scope<'_>) -> Result<(), ExnThrown> {
    let ok = unsafe { wrappers2::UseInternalJobQueues(scope.cx()) };
    ExnThrown::check(ok)
}

/// Enqueue `job` on the job queue: it runs as its own microtask, in the same
/// FIFO the engine uses for promise reactions.
///
/// The queue holds only engine-internal job records, so `job` is enqueued as a
/// fulfillment reaction on an already-resolved promise. It is therefore called
/// with one argument, that promise's `undefined` result. An exception it throws
/// rejects a promise the engine allocates for the reaction, which counts as an
/// unhandled rejection. Observing that requires the embedding to install a
/// promise rejection tracker.
pub fn queue_microtask(scope: &Scope<'_>, job: &crate::Function<'_>) -> Result<(), ExnThrown> {
    let resolved = crate::Promise::shared_resolved_undefined(scope)?;
    resolved.add_reactions(scope, Some(**job), None)
}

/// Drain the job queue, executing all pending microtasks.
///
/// This runs all queued promise reactions and other microtasks until the
/// queue is empty. Before draining, the jobs held by
/// [`hold_jobs_queued_during`] are appended to the queue after the jobs already
/// in it, unless its closure is running. Jobs held while the queue drains are
/// enqueued and run in the same call.
pub fn run_jobs(scope: &Scope<'_>) {
    loop {
        let stuck = !enqueue_held_jobs(scope);
        unsafe { wrappers2::RunJobs(scope.cx_mut()) }
        if stuck || !has_held_jobs() {
            return;
        }
    }
}

/// Returns whether [`run_jobs`] would run anything: a promise reaction or
/// other microtask is pending in the job queue, or a held job would be
/// enqueued.
pub fn has_pending_jobs(scope: &Scope<'_>) -> bool {
    has_held_jobs() || unsafe { wrappers2::HasJobsPending(scope.cx_mut()) }
}

/// Whether [`enqueue_held_jobs`] would enqueue a job.
fn has_held_jobs() -> bool {
    !HOLDING.with(Cell::get) && HELD_JOBS.with(|held| !held.borrow().is_empty())
}

/// Run `f`, then take every regular microtask out of the job queue and hold
/// it until the next [`run_jobs`] outside `f`. While `f` runs, [`run_jobs`]
/// leaves held jobs held.
///
/// Must be called inside a `Debugger` hook. The engine runs a hook with a
/// separate job queue and drains it when the hook returns. Held jobs run in
/// the debuggee's queue instead. Called outside a hook, this also takes the
/// jobs queued before `f`.
pub fn hold_jobs_queued_during<R>(scope: &Scope<'_>, f: impl FnOnce() -> R) -> R {
    let holding = HOLDING.with(|holding| holding.replace(true));
    let result = f();
    HOLDING.with(|cell| cell.set(holding));
    let mut jobs = take_queued_jobs(scope);
    HELD_JOBS.with(|held| held.borrow_mut().append(&mut jobs));
    result
}

/// Take every regular microtask out of the job queue, in queue order.
fn take_queued_jobs(scope: &Scope<'_>) -> Vec<RootedHeap<crate::object::Object>> {
    let mut jobs = Vec::new();
    // SAFETY: the context is valid while `scope` is.
    while unsafe { wrappers2::HasRegularMicroTasks(scope.cx()) } {
        // SAFETY: as above. The job is rooted below before anything can GC.
        let job = unsafe { wrappers2::DequeueNextRegularMicroTask(scope.cx()) };
        // The internal job queue holds only job objects.
        debug_assert!(job.is_object(), "a regular microtask is an object");
        if !job.is_object() {
            continue;
        }
        // SAFETY: `job` is a live object the queue held until now.
        if let Some(job) = unsafe { crate::Object::from_raw(scope, job.to_object()) } {
            jobs.push(RootedHeap::new(job));
        }
    }
    jobs
}

/// Enqueue the held jobs, in the order they were taken, unless
/// [`hold_jobs_queued_during`] is running its closure. A job the queue cannot
/// take stays held, as do the jobs after it. Returns `false` if jobs were
/// held and none of them could be enqueued.
fn enqueue_held_jobs(scope: &Scope<'_>) -> bool {
    if HOLDING.with(Cell::get) {
        return true;
    }
    HELD_JOBS.with(|held| {
        let mut held = held.borrow_mut();
        let mut enqueued = 0;
        for job in held.iter() {
            // SAFETY: `EnqueueMicroTask` can't GC: it only appends `job` to a queue in
            // malloc'd memory. `held` roots the job until it is drained below.
            let job = ObjectValue(unsafe { job.as_ptr() });
            // SAFETY: the context is valid while `scope` is.
            if !unsafe { wrappers2::EnqueueMicroTask(scope.cx(), &job) } {
                break;
            }
            enqueued += 1;
        }
        let none_held = held.is_empty();
        held.drain(..enqueued);
        none_held || enqueued > 0
    })
}

/// Drop the queued and held jobs of the compartment of `scope`'s realm without running them, and
/// the promises of that compartment recorded for [`take_unhandled_rejections`]. The jobs and
/// promises of other compartments are kept in their order, with the held jobs after the queued
/// ones.
///
/// Call it when the event loop of the compartment's global has ended. Its jobs would otherwise
/// run in the next drain, on the event loop of whichever global drains the queue. Must not be
/// called during [`hold_jobs_queued_during`].
pub fn forget(scope: &Scope<'_>) {
    let mut jobs = take_queued_jobs(scope);
    HELD_JOBS.with(|held| {
        let mut held = held.borrow_mut();
        jobs.append(&mut held);
        jobs.retain(|job| !job_in_compartment(job, scope));
        *held = jobs;
    });
    enqueue_held_jobs(scope);
    UNHANDLED_REJECTIONS.with(|list| {
        list.borrow_mut()
            .retain(|promise| !promise_in_compartment(promise, scope));
    });
}

/// Whether the global in whose realm `job` runs is in the compartment of `scope`'s realm. A job
/// whose global is gone, which never runs, counts as in the compartment.
fn job_in_compartment(job: &RootedHeap<crate::object::Object>, scope: &Scope<'_>) -> bool {
    // SAFETY: `job` roots a live microtask, and nothing here can GC.
    let global = unsafe { mozjs::jsapi::JS::GetExecutionGlobalFromJSMicroTask(job.as_ptr()) };
    NonNull::new(global)
        .is_none_or(|global| crate::compartment::is_object_in_context_compartment(global, scope))
}

/// Whether `promise` is in the compartment of `scope`'s realm.
fn promise_in_compartment(
    promise: &RootedHeap<crate::promise::Promise>,
    scope: &Scope<'_>,
) -> bool {
    // SAFETY: `promise` roots a live object, and nothing here can GC.
    let promise = NonNull::new(unsafe { promise.as_ptr() }).expect("a rooted promise isn't null");
    crate::compartment::is_object_in_context_compartment(promise, scope)
}

/// Forget every held job. The held jobs are rooted, so this must run before
/// the context is destroyed.
pub fn clear_held_jobs() {
    HELD_JOBS.with(|held| held.borrow_mut().clear());
}

/// Stop draining the job queue.
///
/// After calling this, [`run_jobs`] becomes a no-op until the queue is
/// re-enabled.
pub fn stop_draining(scope: &Scope<'_>) {
    unsafe { wrappers2::StopDrainingJobQueue(scope.cx()) }
}

/// Clear the weak references kept alive for the current turn.
///
/// This implements the host hook for WeakRef liveness semantics. Should be
/// called between "turns" (e.g. between event loop iterations).
pub fn clear_kept_objects(scope: &Scope<'_>) {
    unsafe { wrappers2::ClearKeptObjects(scope.cx()) }
}

/// Track promises that are rejected while no handler is attached, for
/// [`take_unhandled_rejections`]. Call once per context.
pub fn track_unhandled_rejections(scope: &Scope<'_>) {
    // SAFETY: `track_rejection` has the callback signature, and takes no data.
    unsafe {
        wrappers2::SetPromiseRejectionTrackerCallback(
            scope.cx(),
            Some(track_rejection),
            std::ptr::null_mut(),
        )
    }
}

/// The engine's rejection tracker: records a promise rejected with no handler, and forgets it
/// again once a handler is attached and no unhandled promise follows it.
unsafe extern "C" fn track_rejection(
    cx: *mut RawJSContext,
    _muted_errors: bool,
    promise: mozjs::jsapi::HandleObject,
    state: PromiseRejectionHandlingState,
    _data: *mut std::ffi::c_void,
) {
    // SAFETY: the engine calls the tracker with a valid context. A realm is entered whenever a
    // promise is rejected or gets a handler. The check covers any other call.
    if unsafe { mozjs::jsapi::GetCurrentRealmOrNull(cx) }.is_null() {
        return;
    }
    // SAFETY: a realm is entered, as checked above.
    let scope = unsafe { RootScope::from_current_realm(cx) };
    // SAFETY: the engine passes a rooted handle to a live promise.
    let Some(promise) = (unsafe { crate::Object::from_raw(&scope, promise.get()) })
        .and_then(|object| object.cast::<crate::Promise>().ok())
    else {
        return;
    };
    UNHANDLED_REJECTIONS.with(|list| {
        let mut list = list.borrow_mut();
        if state == PromiseRejectionHandlingState::Unhandled {
            list.push(RootedHeap::new(promise));
            return;
        }
        // The handled promises at the end of the list are removed. The engine marks `promise` as
        // handled after this call.
        while let Some(tracked) = list.last() {
            if *tracked != promise && !tracked.get(&scope).is_handled() {
                break;
            }
            list.pop();
        }
    });
}

/// The promises of the compartment of `scope`'s realm that were rejected with no handler attached
/// since the last call for that compartment, and still have none, in rejection order. The promises
/// of other compartments stay recorded.
pub fn take_unhandled_rejections<'s>(scope: &'s Scope<'_>) -> Vec<crate::Promise<'s>> {
    let taken: Vec<_> = UNHANDLED_REJECTIONS.with(|list| {
        list.borrow_mut()
            .extract_if(.., |promise| promise_in_compartment(promise, scope))
            .collect()
    });
    taken
        .iter()
        .map(|tracked| tracked.get(scope))
        .filter(|promise| promise.is_rejected() && !promise.is_handled())
        .collect()
}

/// Forget every tracked rejection. The tracked promises are rooted, so this must run before the
/// context is destroyed.
pub fn clear_unhandled_rejections() {
    UNHANDLED_REJECTIONS.with(|list| list.borrow_mut().clear());
}
