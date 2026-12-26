// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `setInterval` of `node:timers/promises`, an async generator. See
//! <https://nodejs.org/api/timers.html#timerspromisessetintervaldelay-value-options>.

use js::conversion::ToJSVal;
use js::error::{ExnThrown, ThrowException};
use js::function::{cast_payload, CallbackArgs};
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use crate::errors::{abort_error, NodeError};
use crate::stream::{gen_return, gen_throw, gen_yield, new_generator, GeneratorImpl, Request};
use crate::timers::{create_timeout, wait_options, TimeoutImpl};

/// The state of the generator's body.
#[core_runtime::jsclass(hidden)]
pub(crate) struct Interval {
    gen: Option<Heap<GeneratorImpl>>,
    delay: Heap<Value>,
    value: Heap<Value>,
    options: Heap<Value>,
    /// The repeating timer, once the first `next()` started it.
    timer: Option<Heap<TimeoutImpl>>,
    signal: Option<Heap<js::object::Object>>,
    /// The `abort` listener of `signal`.
    listener: Option<Heap<js::object::Object>>,
    /// How many times the timer ran for which `value` wasn't yielded yet. The one whose `yield`
    /// didn't resume yet counts too.
    #[no_trace]
    not_yielded: u64,
    /// Whether the body waits for the timer.
    #[no_trace]
    waiting: bool,
}

#[core_runtime::jsmethods]
impl Interval {}

/// `setInterval(delay, value, options)`: a new generator that yields `value` each time a timer of
/// `delay` milliseconds runs. The arguments are checked by the first `next()`.
pub(crate) fn set_interval<'s>(
    scope: &'s Scope<'_>,
    delay: Option<HandleValue<'_>>,
    value: Option<HandleValue<'_>>,
    options: Option<HandleValue<'_>>,
) -> Result<Object<'s>, ExnThrown> {
    let undefined = HandleValue::undefined();
    let interval = js::class::create_instance_with::<IntervalImpl>(scope, |_| IntervalImpl {
        gen: None,
        delay: Heap::from(delay.unwrap_or(undefined).get()),
        value: Heap::from(value.unwrap_or(undefined).get()),
        options: Heap::from(options.unwrap_or(undefined).get()),
        timer: None,
        signal: None,
        listener: None,
        not_yielded: 0,
        waiting: false,
    })?;
    let (gen, object) = new_generator(scope, interval.as_object(), start, resume)?;
    interval.data_mut().gen = Some(Heap::from(gen));
    Ok(object)
}

/// The [`Interval`] that is `body`.
fn interval_of(body: Object<'_>) -> Interval<'_> {
    body.cast::<Interval>()
        .expect("the generator's body is an Interval")
}

/// The first `next()`: check the arguments, start the timer, and wait for it.
fn start(scope: &Scope<'_>, body: Object<'_>) -> Result<(), ExnThrown> {
    let interval = interval_of(body);
    let (delay, options) = {
        let data = interval.data();
        (data.delay.get(scope), data.options.get(scope))
    };
    if !delay.is_undefined() && !delay.is_number() {
        let error = NodeError::invalid_arg_type(scope, "delay", "of type number", delay);
        return Err(error.throw(scope));
    }
    let (signal, referenced) =
        wait_options(scope, Some(options)).map_err(|error| error.throw(scope))?;
    if let Some(signal) = signal {
        interval.data_mut().signal = Some(Heap::from(signal));
        if js::conversion::to_boolean(signal.get_property(scope, c"aborted")?) {
            return throw_abort_error(scope, interval);
        }
    }
    let callback = Function::new_callback(scope, c"", 0, on_timer, interval)?;
    let callback = (*callback).to_jsval_throwing(scope)?;
    let timer = create_timeout(scope, callback, delay, &[], true, referenced)?;
    interval.data_mut().timer = Some(Heap::from(timer));
    if let Some(signal) = signal {
        let listener = Function::new_callback(scope, c"onCancel", 0, on_abort, interval)?;
        interval.data_mut().listener = Some(Heap::from(*listener));
        let abort = js::class::get_or_init_atom(scope, c"abort")?;
        let listener = (*listener).to_jsval_throwing(scope)?;
        crate::events_async::add_listener(scope, signal, abort, listener, true)
            .map_err(|error| error.throw(scope))?;
    }
    interval.data_mut().waiting = true;
    Ok(())
}

/// A request after a `yield`: yield again if the timer ran since, wait for it for `next()`, or stop
/// the timer and end the generator.
fn resume(
    scope: &Scope<'_>,
    body: Object<'_>,
    request: Request,
    value: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let interval = interval_of(body);
    let gen = interval.data().gen.get(scope);
    let gen = gen.expect("the generator is set when it is created");
    match request {
        Request::Next => {}
        Request::Return => {
            stop(scope, interval)?;
            return gen_return(scope, gen, value);
        }
        Request::Throw => {
            stop(scope, interval)?;
            return gen_throw(scope, gen, value);
        }
    }
    let left = {
        let mut data = interval.data_mut();
        data.not_yielded -= 1;
        data.not_yielded
    };
    if left > 0 {
        let value = interval.data().value.get(scope);
        return gen_yield(scope, gen, value);
    }
    let signal = interval.data().signal.get(scope);
    if let Some(signal) = signal {
        if js::conversion::to_boolean(signal.get_property(scope, c"aborted")?) {
            return throw_abort_error(scope, interval);
        }
    }
    interval.data_mut().waiting = true;
    Ok(())
}

/// The timer's callback, whose payload is the [`Interval`]: yield the value if the body waits.
fn on_timer(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let interval = cast_payload::<Interval>(scope, payload);
    let (waited, gen, value) = {
        let mut data = interval.data_mut();
        data.not_yielded += 1;
        let waited = std::mem::take(&mut data.waiting);
        (waited, data.gen.get(scope), data.value.get(scope))
    };
    if let (true, Some(gen)) = (waited, gen) {
        gen_yield(scope, gen, value)?;
    }
    Ok(js::value::undefined())
}

/// The `abort` listener, whose payload is the [`Interval`]: stop the timer, and end the generator
/// if the body waits for it. Otherwise, the next request ends it.
fn on_abort(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let interval = cast_payload::<Interval>(scope, payload);
    stop_timer(scope, interval)?;
    let waited = std::mem::take(&mut interval.data_mut().waiting);
    if waited {
        throw_abort_error(scope, interval)?;
    }
    Ok(js::value::undefined())
}

/// Stop the timer, and end the generator with an `AbortError` whose cause is the signal's reason.
fn throw_abort_error(scope: &Scope<'_>, interval: Interval<'_>) -> Result<(), ExnThrown> {
    stop(scope, interval)?;
    let (gen, signal) = {
        let data = interval.data();
        (data.gen.get(scope), data.signal.get(scope))
    };
    let reason = match signal {
        Some(signal) => signal.get_property(scope, c"reason")?,
        None => HandleValue::undefined(),
    };
    let error = abort_error(scope, Some(reason))?;
    let gen = gen.expect("the generator is set when it is created");
    gen_throw(scope, gen, error)
}

/// Stop the timer, if it runs.
fn stop_timer(scope: &Scope<'_>, interval: Interval<'_>) -> Result<(), ExnThrown> {
    let timer = interval.data().timer.get(scope);
    match timer {
        Some(timer) => timer.clear(scope),
        None => Ok(()),
    }
}

/// Stop the timer and remove the `abort` listener.
fn stop(scope: &Scope<'_>, interval: Interval<'_>) -> Result<(), ExnThrown> {
    stop_timer(scope, interval)?;
    let (signal, listener) = {
        let mut data = interval.data_mut();
        (data.signal.get(scope), data.listener.take_rooted(scope))
    };
    if let (Some(signal), Some(listener)) = (signal, listener) {
        let abort = js::class::get_or_init_atom(scope, c"abort")?;
        let listener = listener.to_jsval_throwing(scope)?;
        crate::events_async::remove_listener(scope, signal, abort, listener)?;
    }
    Ok(())
}
