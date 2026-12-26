// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The idle timers of sessions and streams, which emit `timeout`, as Node.js's `setStreamTimeout`
//! starts them.

use std::time::Duration;

use js::conversion::{FromJSVal, ToJSVal};
use js::error::ExnThrown;
use js::function::CallbackArgs;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::session::http2_session_class;
use super::stream::http2_stream_class;
use crate::errors::{validate_function, Thrown};
use crate::support::now_ms;

/// The idle timer of a session or a stream. It doesn't keep the event loop alive.
#[derive(Default)]
pub(super) struct IdleTimer {
    /// The timeout in milliseconds, or 0 for none.
    timeout: f64,
    /// The ID of the event loop timer, while it is pending.
    id: Option<u64>,
    /// When the session or stream was last active, in milliseconds of the monotonic clock.
    active_at: f64,
    /// Whether it was idle for its timeout and wasn't active since.
    fired: bool,
}

impl IdleTimer {
    /// Restart the timeout. The event loop timer keeps running, and waits for the rest of the
    /// timeout once it fires.
    pub(super) fn refresh(&mut self) {
        if self.timeout > 0.0 {
            self.active_at = now_ms();
            self.fired = false;
        }
    }
}

/// Call `f` with the timer of `target`, a session or a stream.
fn with_timer<R>(
    scope: &Scope<'_>,
    target: Object<'_>,
    f: impl FnOnce(&mut IdleTimer) -> R,
) -> Result<R, ExnThrown> {
    if let Some(stream) = http2_stream_class::try_state_of(scope, target)? {
        return Ok(f(&mut stream.data_mut().timer));
    }
    Ok(f(&mut http2_session_class::state_of(scope, target)?
        .data_mut()
        .timer))
}

fn start(scope: &Scope<'_>, target: Object<'_>, delay: f64) -> Result<(), ExnThrown> {
    let callback = crate::support::shared_function(scope, on_timer, 0)?;
    let callable =
        js::Callable::from_jsval_throwing(scope, callback.to_jsval_throwing(scope)?, ())?;
    let id = core_runtime::event_loop::timer::start_timer(
        scope,
        callable,
        target.to_jsval_throwing(scope)?,
        &[],
        Duration::from_millis(delay.ceil() as u64),
        false,
        None,
    )
    .ok_or_else(|| core_runtime::event_loop::throw_no_event_loop(scope, "setTimeout"))?;
    core_runtime::event_loop::with_active_event_loop(|event_loop| {
        event_loop.set_js_timer_ref(id, false)
    });
    with_timer(scope, target, |timer| timer.id = Some(id))
}

/// Stop the timer of `target`.
pub(super) fn stop(scope: &Scope<'_>, target: Object<'_>) -> Result<(), ExnThrown> {
    let id = with_timer(scope, target, |timer| {
        timer.timeout = 0.0;
        timer.id.take()
    })?;
    if let Some(id) = id {
        core_runtime::event_loop::with_active_event_loop(|event_loop| {
            event_loop.clear_js_timer(id)
        });
    }
    Ok(())
}

/// Wait for the whole timeout of `target` again, after its `_onTimeout` was called.
pub(super) fn restart(scope: &Scope<'_>, target: Object<'_>) -> Result<(), ExnThrown> {
    let delay = with_timer(scope, target, |timer| {
        timer.refresh();
        timer.timeout
    })?;
    if delay > 0.0 {
        start(scope, target, delay)?;
    }
    Ok(())
}

/// The callback of the event loop timer, whose `this` is the session or stream: call its
/// `_onTimeout` if it was idle for its timeout, and wait for the rest of the timeout otherwise. The
/// timer keeps running after that, so that `timeout` is emitted again after the next activity.
fn on_timer(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let target = crate::support::this_object(scope, &args)?;
    let (timeout, active_at, fired) = with_timer(scope, target, |timer| {
        timer.id = None;
        (timer.timeout, timer.active_at, timer.fired)
    })?;
    if timeout <= 0.0 {
        return Ok(js::value::undefined());
    }
    let remaining = active_at + timeout - now_ms();
    if remaining >= 1.0 {
        start(scope, target, remaining)?;
        return Ok(js::value::undefined());
    }
    if !fired {
        with_timer(scope, target, |timer| timer.fired = true)?;
        let none = js::function::EmptyArgs;
        Function::call_by_name(scope, target.handle(), c"_onTimeout", none)?;
    }
    // `_onTimeout` can stop or restart the timer.
    let waits = with_timer(scope, target, |timer| {
        timer.timeout > 0.0 && timer.id.is_none()
    })?;
    if waits {
        start(scope, target, timeout)?;
    }
    Ok(js::value::undefined())
}

/// `setTimeout(msecs, callback)` of `target`, a session or stream that isn't destroyed: emit
/// `timeout` once it was idle for `msecs` milliseconds, or never for 0.
pub(super) fn set_timeout(
    scope: &Scope<'_>,
    target: Object<'_>,
    msecs: HandleValue<'_>,
    callback: Option<HandleValue<'_>>,
) -> Result<(), Thrown> {
    target.set_property(scope, c"timeout", msecs)?;
    let msecs = crate::timers::get_timer_duration(scope, msecs, "msecs")?;
    stop(scope, target)?;
    if msecs > 0.0 {
        with_timer(scope, target, |timer| {
            timer.timeout = msecs.max(1.0);
            timer.refresh();
        })?;
        start(scope, target, msecs.max(1.0))?;
    }
    if let Some(callback) = callback.filter(|callback| !callback.is_undefined()) {
        let callback = validate_function(scope, callback, "callback")?;
        let method = if msecs > 0.0 {
            c"once"
        } else {
            c"removeListener"
        };
        crate::events::listen(scope, target, method, c"timeout", callback)?;
    }
    Ok(())
}
