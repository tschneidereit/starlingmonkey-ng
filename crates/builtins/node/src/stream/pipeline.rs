// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `pipeline`: Node's `lib/internal/streams/pipeline.js`, for chains of Node streams, web streams,
//! iterables and functions. Node converts any other source with `Duplex.from`, including a
//! `Writable` or a `WritableStream`. Here they throw `ERR_INVALID_ARG_TYPE`.

use std::collections::VecDeque;

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::{cast_payload, Callback, CallbackArgs};
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::destroy::aggregate_two_errors;
use super::eos::{eos_native, premature_close, EosCallback, EosOptions, EosStateImpl};
use super::operators::{
    await_value, loop_close, loop_next, loop_open, reaction, End, LoopStateImpl, Reaction,
    Reactions,
};
use super::util::{
    is_iterable, is_node_stream, is_readable, is_readable_finished, is_readable_node_stream,
    is_web_readable, is_web_stream, is_web_transform, sides, Field,
};
use crate::errors::{validate_abort_signal, validate_function, ErrorKind, NodeError, Thrown};
use crate::support::{is_str, rust_string, truthy};
use web_globals::signals::abort_controller::{AbortController, AbortControllerImpl};

/// A cleanup the pipeline runs for its last stream once it finished without an error: an `eos`
/// cleanup, or the removal of its `error` listener from a stream.
#[js::must_root]
#[derive(core_runtime::Traceable)]
enum Cleanup {
    Eos(Heap<EosStateImpl>),
    ErrorListener {
        stream: Heap<js::object::Object>,
        listener: Heap<js::object::Object>,
    },
}

/// The state of a `pipeline` call: Node's `pipelineImpl` variables.
#[core_runtime::jsclass(hidden)]
pub(crate) struct PipelineState {
    /// The callback, unless the pipeline settles `promise`.
    callback: Heap<Value>,
    promise: Option<Heap<js::promise::Promise>>,
    error: Heap<Value>,
    value: Heap<Value>,
    #[no_trace]
    finish_count: f64,
    destroys: VecDeque<Heap<DestroyerStateImpl>>,
    last_cleanups: Vec<Cleanup>,
    #[no_trace]
    called: bool,
    controller: Option<Heap<AbortControllerImpl>>,
    outer_signal: Option<Heap<js::object::Object>>,
    abort_listener: Option<Heap<js::object::Object>>,
    /// Node's `finish`, as a function.
    finish_fn: Option<Heap<js::object::Object>>,
}

#[core_runtime::jsmethods]
impl PipelineState {}

/// Node's `finishImpl`: record the first error, destroy the streams once there is an error or the
/// pipeline is done, and call the callback once it is done.
fn finish_impl(
    scope: &Scope<'_>,
    state: PipelineState<'_>,
    error: HandleValue<'_>,
    done: bool,
) -> Result<(), ExnThrown> {
    let recorded = state.data().error.get(scope);
    if js::conversion::to_boolean(error) {
        let replaceable = match Object::from_value(scope, recorded).ok() {
            _ if !js::conversion::to_boolean(recorded) => true,
            Some(recorded) => {
                is_str(
                    scope,
                    recorded.get_property(scope, c"code")?,
                    c"ERR_STREAM_PREMATURE_CLOSE",
                )? || is_str(scope, recorded.get_property(scope, c"name")?, c"AbortError")?
            }
            None => false,
        };
        if replaceable {
            state.data().error.set(error.get());
        }
    }
    let error = state.data().error.get(scope);
    if !js::conversion::to_boolean(error) && !done {
        return Ok(());
    }
    loop {
        let destroyer = {
            let mut data = state.data_mut();
            let destroyer = data.destroys.front().map(|destroyer| destroyer.get(scope));
            drop(data.destroys.pop_front());
            destroyer
        };
        let Some(destroyer) = destroyer else {
            break;
        };
        destroy_stream(scope, destroyer, error)?;
    }
    let (signal, listener, controller) = {
        let data = state.data();
        (
            data.outer_signal.get(scope),
            data.abort_listener.get(scope),
            data.controller.get(scope),
        )
    };
    if let (Some(signal), Some(listener)) = (signal, listener) {
        crate::events::listen(scope, signal, c"removeEventListener", c"abort", listener)?;
    }
    if let Some(controller) = controller {
        controller.js_abort(scope, HandleValue::undefined())?;
    }
    if done && !state.data().called {
        state.data_mut().called = true;
        if !js::conversion::to_boolean(error) {
            run_last_cleanups(scope, state)?;
        }
        let error = if js::conversion::to_boolean(error) {
            error
        } else {
            HandleValue::undefined()
        };
        let (callback, promise, value) = {
            let data = state.data();
            (
                data.callback.get(scope),
                data.promise.get(scope),
                data.value.get(scope),
            )
        };
        match promise {
            Some(promise) => {
                js::jobs::queue_native_tick(
                    scope,
                    crate::support::settle_promise,
                    promise,
                    &[error, value],
                )?;
            }
            None => js::jobs::queue_tick(scope, callback, &[error, value])?,
        }
    }
    Ok(())
}

/// Run the cleanups of the last stream.
fn run_last_cleanups(scope: &Scope<'_>, state: PipelineState<'_>) -> Result<(), ExnThrown> {
    let count = state.data().last_cleanups.len();
    for index in 0..count {
        enum Rooted<'r> {
            Eos(super::eos::EosState<'r>),
            ErrorListener(Object<'r>, Object<'r>),
        }
        let cleanup = {
            let data = state.data();
            match &data.last_cleanups[index] {
                Cleanup::Eos(eos) => Rooted::Eos(eos.get(scope)),
                Cleanup::ErrorListener { stream, listener } => {
                    Rooted::ErrorListener(stream.get(scope), listener.get(scope))
                }
            }
        };
        match cleanup {
            Rooted::Eos(eos) => super::eos::cleanup(scope, eos)?,
            Rooted::ErrorListener(stream, listener) => {
                crate::events::listen(scope, stream, c"removeListener", c"error", listener)?
            }
        }
    }
    Ok(())
}

/// Node's `finish`, whose payload is the [`PipelineState`] and whose argument is the error.
fn finish(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<PipelineState>(scope, payload);
    state.data_mut().finish_count -= 1.0;
    let done = state.data().finish_count == 0.0;
    finish_impl(scope, state, args.get(0), done)?;
    Ok(js::value::undefined())
}

/// The outer signal's abort listener, whose payload is the [`PipelineState`]. The callback runs
/// once the streams have finished.
fn abort(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<PipelineState>(scope, payload);
    let signal = state.data().outer_signal.get(scope);
    let reason = match signal {
        Some(signal) => Some(signal.get_property(scope, c"reason")?),
        None => None,
    };
    let error = crate::errors::abort_error(scope, reason)?;
    finish_impl(scope, state, error, false)?;
    Ok(js::value::undefined())
}

/// The state of Node's `destroyer`: the stream, and whether it finished.
#[core_runtime::jsclass(hidden)]
pub(crate) struct DestroyerState {
    stream: Heap<js::object::Object>,
    #[no_trace]
    finished: bool,
}

#[core_runtime::jsmethods]
impl DestroyerState {}

/// The listener for `close` of [`destroyer`], whose payload is a [`DestroyerState`].
fn mark_finished(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    cast_payload::<DestroyerState>(scope, payload)
        .data_mut()
        .finished = true;
    Ok(js::value::undefined())
}

/// The `finished` callback of [`destroyer`], whose payload is a [`DestroyerState`].
fn mark_finished_unless_error(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let error = js::conversion::to_boolean(args.get(0));
    cast_payload::<DestroyerState>(scope, payload)
        .data_mut()
        .finished = !error;
    Ok(js::value::undefined())
}

/// The `destroy` of Node's `destroyer`: destroy the stream unless it finished.
fn destroy_stream(
    scope: &Scope<'_>,
    destroyer: DestroyerState<'_>,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    if destroyer.data().finished {
        return Ok(());
    }
    destroyer.data_mut().finished = true;
    let error = if js::conversion::to_boolean(error) {
        scope.root_value(error.get())
    } else {
        super::destroy::stream_destroyed("pipe").to_value(scope)?
    };
    let stream = destroyer.data().stream.get(scope);
    super::destroy::destroyer(scope, stream.to_jsval_throwing(scope)?, error)
}

/// Node's `destroyer`: the state of the destruction of `stream` unless it finished, and the state
/// of the `finished` it uses.
fn destroyer<'s>(
    scope: &'s Scope<'_>,
    stream: Object<'_>,
    reading: bool,
    writing: bool,
) -> Result<(DestroyerState<'s>, super::eos::EosState<'s>), Thrown> {
    let state =
        js::class::create_instance_with::<DestroyerStateImpl>(scope, |_| DestroyerStateImpl {
            stream: Heap::from(stream),
            finished: false,
        })?;
    let on_close = Function::new_callback(scope, c"", 0, mark_finished, state)?;
    crate::events::listen(scope, stream, c"on", c"close", *on_close)?;
    let options = EosOptions {
        readable: Some(reading),
        writable: Some(writing),
        ..EosOptions::default()
    };
    let payload = state.to_jsval_throwing(scope)?;
    let cleanup = eos_native(
        scope,
        stream,
        options,
        EosCallback::Native(mark_finished_unless_error, payload),
    )?;
    Ok((state, cleanup))
}

/// The error listener the pipeline adds to each stream, whose payload is the [`PipelineState`]:
/// record errors other than aborts and premature closes.
fn on_stream_error(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let error = args.get(0);
    if let Ok(object) = Object::from_value(scope, error) {
        let name = rust_string(scope, object.get_property(scope, c"name")?);
        let code = rust_string(scope, object.get_property(scope, c"code")?);
        if name.as_deref() == Some("AbortError")
            || code.as_deref() == Some("ERR_STREAM_PREMATURE_CLOSE")
        {
            return Ok(js::value::undefined());
        }
    } else if !js::conversion::to_boolean(error) {
        return Ok(js::value::undefined());
    }
    finish_impl(
        scope,
        cast_payload::<PipelineState>(scope, payload),
        error,
        false,
    )?;
    Ok(js::value::undefined())
}

/// The state of Node's `pipe` of `src` into `dst`.
#[core_runtime::jsclass(hidden)]
pub(crate) struct PipeLinkState {
    pipeline: Heap<PipelineStateImpl>,
    src: Heap<js::object::Object>,
    dst: Heap<js::object::Object>,
    /// Whether `src` ended `dst`.
    #[no_trace]
    ended: bool,
}

#[core_runtime::jsmethods]
impl PipeLinkState {}

/// The `close` listener [`pipe`] adds to `dst`, whose payload is a [`PipeLinkState`]: record a
/// premature close if `dst` closed before `src` ended.
fn pipe_dst_close(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let link = cast_payload::<PipeLinkState>(scope, payload);
    if !link.data().ended {
        let error = premature_close().to_value(scope)?;
        let pipeline = link.data().pipeline.get(scope);
        finish_impl(scope, pipeline, error, false)?;
    }
    Ok(js::value::undefined())
}

/// The function that ends `dst` once `src` ended, whose payload is a [`PipeLinkState`].
fn pipe_end(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let link = cast_payload::<PipeLinkState>(scope, payload);
    link.data_mut().ended = true;
    let dst = link.data().dst.get(scope);
    Function::call_by_name(scope, dst.handle(), c"end", js::function::EmptyArgs)?;
    Ok(js::value::undefined())
}

/// The `finished` callback for the source of [`pipe`], whose payload is a [`PipeLinkState`]:
/// finish once the source ended, also after a premature close of a source that ended cleanly.
fn pipe_src_finished(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let link = cast_payload::<PipeLinkState>(scope, payload);
    let (pipeline, src) = {
        let data = link.data();
        (data.pipeline.get(scope), data.src.get(scope))
    };
    let error = args.get(0);
    let premature = Object::from_value(scope, error)
        .ok()
        .map(|error| error.get_property(scope, c"code"))
        .transpose()?
        .is_some_and(|code| {
            rust_string(scope, code).as_deref() == Some("ERR_STREAM_PREMATURE_CLOSE")
        });
    let clean_end = match sides(scope, src)?.readable {
        Some(r) => {
            r.truthy(scope, Field::Ended)?
                && !r.truthy(scope, Field::Errored)?
                && !r.truthy(scope, Field::ErrorEmitted)?
        }
        None => false,
    };
    if js::conversion::to_boolean(error) && premature && clean_end {
        let finish_fn = pipeline.data().finish_fn.get(scope).ok_or(ExnThrown)?;
        crate::events::listen(scope, src, c"once", c"end", finish_fn)?;
        crate::events::listen(scope, src, c"once", c"error", finish_fn)?;
    } else {
        finish_now(scope, pipeline, Some(error))?;
    }
    Ok(js::value::undefined())
}

/// Node's `pipe`: pipe `src` into `dst` and finish the pipeline's two counts once both have
/// finished. Returns the state of the `finished` on `dst`.
fn pipe<'s>(
    scope: &'s Scope<'_>,
    state: PipelineState<'_>,
    src: Object<'_>,
    dst: Object<'_>,
    end: bool,
) -> Result<super::eos::EosState<'s>, Thrown> {
    let link =
        js::class::create_instance_with::<PipeLinkStateImpl>(scope, |_| PipeLinkStateImpl {
            pipeline: Heap::from(state),
            src: Heap::from(src),
            dst: Heap::from(dst),
            ended: false,
        })?;
    let on_close = Function::new_callback(scope, c"", 0, pipe_dst_close, link)?;
    crate::events::listen(scope, dst, c"on", c"close", *on_close)?;
    let options = Object::new_plain(scope)?;
    options.set_property(scope, c"end", false)?;
    Function::call_by_name(
        scope,
        src.handle(),
        c"pipe",
        &[
            dst.to_jsval_throwing(scope)?,
            options.to_jsval_throwing(scope)?,
        ],
    )?;
    if end {
        let end_fn = Function::new_callback(scope, c"", 0, pipe_end, link)?;
        if is_readable_finished(scope, src.to_jsval_throwing(scope)?, true)? == Some(true) {
            js::jobs::queue_tick(scope, (*end_fn).to_jsval_throwing(scope)?, &[])?;
        } else {
            crate::events::listen(scope, src, c"once", c"end", *end_fn)?;
        }
    } else {
        finish_now(scope, state, None)?;
    }
    let link_payload = link.to_jsval_throwing(scope)?;
    eos_native(
        scope,
        src,
        EosOptions {
            readable: Some(true),
            writable: Some(false),
            ..EosOptions::default()
        },
        EosCallback::Native(pipe_src_finished, link_payload),
    )?;
    let payload = state.to_jsval_throwing(scope)?;
    eos_native(
        scope,
        dst,
        EosOptions {
            readable: Some(false),
            writable: Some(true),
            ..EosOptions::default()
        },
        EosCallback::Native(finish, payload),
    )
}

/// Call Node's `finish` with `error`.
fn finish_now(
    scope: &Scope<'_>,
    state: PipelineState<'_>,
    error: Option<HandleValue<'_>>,
) -> Result<(), ExnThrown> {
    let args: Vec<HandleValue<'_>> = error.into_iter().collect();
    finish(
        scope,
        CallbackArgs::from_values(&args),
        state.to_jsval_throwing(scope)?,
    )?;
    Ok(())
}

/// The state of a [`pump_to_node`]: the pipeline, the iterable and the writable, the loop over the
/// iterable, the error the writable reported, and the promise that settles once the writable
/// drains, finishes or fails while the pump waits for it.
#[core_runtime::jsclass(hidden)]
pub(crate) struct PumpState {
    pipeline: Heap<PipelineStateImpl>,
    iterable: Heap<Value>,
    writable: Heap<js::object::Object>,
    over: Option<Heap<LoopStateImpl>>,
    error: Heap<Value>,
    waiting: Option<Heap<js::promise::Promise>>,
    eos: Option<Heap<EosStateImpl>>,
    reactions: Vec<Reaction>,
    /// Whether to end the writable once the loop is done.
    #[no_trace]
    end: bool,
}

#[core_runtime::jsmethods]
impl PumpState {}

impl Reactions for PumpState<'_> {
    fn reactions(&self) -> js::class::RefMut<'_, Vec<Reaction>> {
        js::class::RefMut::map(self.data_mut(), |data: &mut PumpStateImpl| {
            &mut data.reactions
        })
    }
}

/// Node's `pumpToNode`: write each value of `for await (const chunk of iterable)` to `writable`,
/// waiting for `drain` when `write` returns `false`, and finish the pipeline's single count once
/// `writable` finished or something failed. An error closes the iterator.
fn pump_to_node(
    scope: &Scope<'_>,
    pipeline: PipelineState<'_>,
    iterable: HandleValue<'_>,
    writable: Object<'_>,
    end: bool,
) -> Result<(), Thrown> {
    let state = js::class::create_instance_with::<PumpStateImpl>(scope, |_| PumpStateImpl {
        pipeline: Heap::from(pipeline),
        iterable: Heap::from(iterable.get()),
        writable: Heap::from(writable),
        over: None,
        error: Heap::default(),
        waiting: None,
        eos: None,
        reactions: Vec::new(),
        end,
    })?;
    let resume = reaction(scope, pump_resume, state)?;
    crate::events::listen(scope, writable, c"on", c"drain", resume)?;
    let payload = state.to_jsval_throwing(scope)?;
    let eos = eos_native(
        scope,
        writable,
        EosOptions {
            readable: Some(false),
            ..EosOptions::default()
        },
        EosCallback::Native(pump_resume, payload),
    )?;
    state.data_mut().eos = Some(Heap::from(eos));
    match truthy(scope, writable, c"writableNeedDrain") {
        Ok(true) => pump_wait(scope, state, pump_drained, pump_failed)?,
        Ok(false) => pump_loop(scope, state)?,
        Err(ExnThrown) => pump_catch_pending(scope, state)?,
    }
    Ok(())
}

/// The `drain` listener and `finished` callback of [`pump_to_node`], whose payload is the
/// [`PumpState`]: record an error, and settle the promise the pump waits for.
fn pump_resume(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<PumpState>(scope, payload);
    let error = args.get(0);
    if js::conversion::to_boolean(error) {
        state.data().error.set(error.get());
    }
    let waiting = state.data_mut().waiting.take_rooted(scope);
    if let Some(promise) = waiting {
        let error = state.data().error.get(scope);
        if js::conversion::to_boolean(error) {
            promise.reject(scope, error)?;
        } else {
            promise.resolve(scope, HandleValue::undefined())?;
        }
    }
    Ok(js::value::undefined())
}

/// Run `resumed` once [`pump_resume`] is called, or `failed` with the error if the writable
/// reports one or already did.
fn pump_wait(
    scope: &Scope<'_>,
    state: PumpState<'_>,
    resumed: Callback,
    failed: Callback,
) -> Result<(), ExnThrown> {
    let promise = js::Promise::new_pending(scope)?;
    let resumed = reaction(scope, resumed, state)?;
    let failed = reaction(scope, failed, state)?;
    promise.add_reactions(scope, Some(resumed), Some(failed))?;
    let error = state.data().error.get(scope);
    if js::conversion::to_boolean(error) {
        return promise.reject(scope, error);
    }
    state.data_mut().waiting = Some(Heap::from(promise));
    Ok(())
}

/// Start the loop over the iterable.
fn pump_loop(scope: &Scope<'_>, state: PumpState<'_>) -> Result<(), ExnThrown> {
    let iterable = state.data().iterable.get(scope);
    match loop_open(
        scope,
        iterable,
        state.as_object(),
        pump_value,
        pump_loop_ended,
    ) {
        Ok(over) => {
            state.data_mut().over = Some(Heap::from(over));
            loop_next(scope, over)
        }
        Err(ExnThrown) => pump_catch_pending(scope, state),
    }
}

/// The writable drained before the loop started.
fn pump_drained(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    pump_loop(scope, cast_payload::<PumpState>(scope, payload))?;
    Ok(js::value::undefined())
}

/// The [`PumpState`] that is `owner`.
fn pump_state(owner: Object<'_>) -> PumpState<'_> {
    owner.cast::<PumpState>().expect("the owner is a PumpState")
}

/// The body of the loop: write `chunk`, and take the next value once the writable has room.
fn pump_value(
    scope: &Scope<'_>,
    owner: Object<'_>,
    chunk: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let state = pump_state(owner);
    let (writable, over) = {
        let data = state.data();
        (data.writable.get(scope), data.over.get(scope))
    };
    let over = over.ok_or(ExnThrown)?;
    match Function::call_by_name(scope, writable.handle(), c"write", &[chunk]) {
        Ok(room) if js::conversion::to_boolean(room) => loop_next(scope, over),
        Ok(_) => pump_wait(scope, state, pump_written, pump_write_failed),
        Err(ExnThrown) => {
            let error = js::exception::take_pending_or_undefined(scope);
            loop_close(scope, over, Some(error))
        }
    }
}

/// The writable drained after a write.
fn pump_written(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<PumpState>(scope, payload);
    let over = state.data().over.get(scope).ok_or(ExnThrown)?;
    loop_next(scope, over)?;
    Ok(js::value::undefined())
}

/// The writable failed after a write: leave the loop with the error.
fn pump_write_failed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<PumpState>(scope, payload);
    let over = state.data().over.get(scope).ok_or(ExnThrown)?;
    loop_close(scope, over, Some(args.get(0)))?;
    Ok(js::value::undefined())
}

/// The end of the loop: end the writable and wait until it finished, or fail with the error the
/// loop threw.
fn pump_loop_ended(
    scope: &Scope<'_>,
    owner: Object<'_>,
    end: End,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let state = pump_state(owner);
    if end == End::Throw {
        return pump_catch(scope, state, error);
    }
    let (writable, end_writable) = {
        let data = state.data();
        (data.writable.get(scope), data.end)
    };
    if !end_writable {
        return pump_finish(scope, state, None);
    }
    match Function::call_by_name(scope, writable.handle(), c"end", js::function::EmptyArgs) {
        Ok(_) => pump_wait(scope, state, pump_finished, pump_failed),
        Err(ExnThrown) => pump_catch_pending(scope, state),
    }
}

/// The writable finished after the pump ended it.
fn pump_finished(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    pump_finish(scope, cast_payload::<PumpState>(scope, payload), None)?;
    Ok(js::value::undefined())
}

/// The writable failed before the loop started or after it ended.
fn pump_failed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    pump_catch(
        scope,
        cast_payload::<PumpState>(scope, payload),
        args.get(0),
    )?;
    Ok(js::value::undefined())
}

/// The `catch` block of Node's `pumpToNode`: finish with `error`, combined with a different error
/// the writable reported.
fn pump_catch(
    scope: &Scope<'_>,
    state: PumpState<'_>,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let reported = state.data().error.get(scope);
    let error = aggregate_two_errors(scope, reported, error)?;
    pump_finish(scope, state, Some(error))
}

/// [`pump_catch`] with the pending exception.
fn pump_catch_pending(scope: &Scope<'_>, state: PumpState<'_>) -> Result<(), ExnThrown> {
    let error = js::exception::take_pending_or_undefined(scope);
    pump_catch(scope, state, error)
}

/// Finish the pipeline's count with `error`, and remove the listeners from the writable.
fn pump_finish(
    scope: &Scope<'_>,
    state: PumpState<'_>,
    error: Option<HandleValue<'_>>,
) -> Result<(), ExnThrown> {
    let (pipeline, writable, eos) = {
        let data = state.data();
        (
            data.pipeline.get(scope),
            data.writable.get(scope),
            data.eos.get(scope),
        )
    };
    finish_now(scope, pipeline, error)?;
    if let Some(eos) = eos {
        super::eos::cleanup(scope, eos)?;
    }
    let resume = reaction(scope, pump_resume, state)?;
    crate::events::listen(scope, writable, c"off", c"drain", resume)
}

/// What a [`pump_to_web`] is doing, which determines what an error leads to.
#[derive(Clone, Copy, Default)]
enum WebPumpPhase {
    /// Looping over the iterable. An error closes the iterator and ends the loop.
    Loop,
    /// Closing the writer after the loop, or not looping yet. An error aborts the writer.
    #[default]
    Close,
    /// Aborting the writer. The pipeline finishes with an error the abort fails with.
    Abort,
}

/// The state of a [`pump_to_web`]: the pipeline, the writer, the loop over the iterable, the chunk
/// that waits for the writer to be ready, and the error the writer is aborted with.
#[core_runtime::jsclass(hidden)]
pub(crate) struct WebPumpState {
    pipeline: Heap<PipelineStateImpl>,
    writer: Heap<js::object::Object>,
    over: Option<Heap<LoopStateImpl>>,
    chunk: Heap<Value>,
    error: Heap<Value>,
    reactions: Vec<Reaction>,
    #[no_trace]
    phase: WebPumpPhase,
    /// Whether to close the writer once the loop is done.
    #[no_trace]
    end: bool,
}

#[core_runtime::jsmethods]
impl WebPumpState {}

impl Reactions for WebPumpState<'_> {
    fn reactions(&self) -> js::class::RefMut<'_, Vec<Reaction>> {
        js::class::RefMut::map(self.data_mut(), |data: &mut WebPumpStateImpl| {
            &mut data.reactions
        })
    }
}

/// Node's `pumpToWeb`: write each value of `for await (const chunk of iterable)` to `writable`, a
/// `WritableStream` or a pair with one, once its writer is ready, and finish the pipeline's single
/// count once the writer closed or something failed. An error closes the iterator and aborts the
/// writer. As in Node.js, failing to get a writer is an unhandled rejection, and the pipeline then
/// never finishes.
fn pump_to_web(
    scope: &Scope<'_>,
    pipeline: PipelineState<'_>,
    iterable: HandleValue<'_>,
    writable: HandleValue<'_>,
    end: bool,
) -> Result<(), ExnThrown> {
    let Ok(writer) = web_writer(scope, writable) else {
        js::Promise::new_rejected_with_pending_error(scope)?;
        return Ok(());
    };
    let state = js::class::create_instance_with::<WebPumpStateImpl>(scope, |_| WebPumpStateImpl {
        pipeline: Heap::from(pipeline),
        writer: Heap::from(writer),
        over: None,
        chunk: Heap::default(),
        error: Heap::default(),
        reactions: Vec::new(),
        phase: WebPumpPhase::Close,
        end,
    })?;
    match loop_open(
        scope,
        iterable,
        state.as_object(),
        web_pump_value,
        web_pump_loop_ended,
    ) {
        Ok(over) => {
            {
                let mut data = state.data_mut();
                data.over = Some(Heap::from(over));
                data.phase = WebPumpPhase::Loop;
            }
            loop_next(scope, over)
        }
        Err(ExnThrown) => web_pump_fail_pending(scope, state),
    }
}

/// The writer of `writable`, a `WritableStream`, or a pair with one as its `writable`.
fn web_writer<'s>(
    scope: &'s Scope<'_>,
    writable: HandleValue<'s>,
) -> Result<Object<'s>, ExnThrown> {
    let mut writable = Object::from_jsval_throwing(scope, writable, ())?;
    if is_web_transform(scope, writable.to_jsval_throwing(scope)?)? {
        writable =
            Object::from_jsval_throwing(scope, writable.get_property(scope, c"writable")?, ())?;
    }
    let no_args = js::function::EmptyArgs;
    let writer = Function::call_by_name(scope, writable.handle(), c"getWriter", no_args)?;
    Object::from_jsval_throwing(scope, writer, ())
}

/// The [`WebPumpState`] that is `owner`.
fn web_pump_state(owner: Object<'_>) -> WebPumpState<'_> {
    owner
        .cast::<WebPumpState>()
        .expect("the owner is a WebPumpState")
}

/// Run `resumed` once `value` fulfills. If it rejects, or is `Err` with a pending exception, the
/// pump fails.
fn web_pump_await(
    scope: &Scope<'_>,
    state: WebPumpState<'_>,
    value: Result<HandleValue<'_>, ExnThrown>,
    resumed: Callback,
) -> Result<(), ExnThrown> {
    let awaited = value.and_then(|value| {
        let fulfilled = reaction(scope, resumed, state)?;
        let rejected = reaction(scope, web_pump_rejected, state)?;
        await_value(scope, value, fulfilled, rejected)
    });
    awaited.or_else(|ExnThrown| web_pump_fail_pending(scope, state))
}

/// A promise the pump waited for rejected.
fn web_pump_rejected(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<WebPumpState>(scope, payload);
    web_pump_fail(scope, state, args.get(0))?;
    Ok(js::value::undefined())
}

/// [`web_pump_fail`] with the pending exception.
fn web_pump_fail_pending(scope: &Scope<'_>, state: WebPumpState<'_>) -> Result<(), ExnThrown> {
    let error = js::exception::take_pending_or_undefined(scope);
    web_pump_fail(scope, state, error)
}

/// Handle `error` as the current [`WebPumpPhase`] requires.
fn web_pump_fail(
    scope: &Scope<'_>,
    state: WebPumpState<'_>,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let (phase, pipeline, writer, over) = {
        let data = state.data();
        (
            data.phase,
            data.pipeline.get(scope),
            data.writer.get(scope),
            data.over.get(scope),
        )
    };
    match (phase, over) {
        (WebPumpPhase::Loop, Some(over)) => loop_close(scope, over, Some(error)),
        (WebPumpPhase::Loop | WebPumpPhase::Close, _) => {
            state.data_mut().phase = WebPumpPhase::Abort;
            state.data().error.set(error.get());
            let aborted = Function::call_by_name(scope, writer.handle(), c"abort", &[error]);
            web_pump_await(scope, state, aborted, web_pump_aborted)
        }
        (WebPumpPhase::Abort, _) => finish_now(scope, pipeline, Some(error)),
    }
}

/// The writer aborted: finish with the error it was aborted with.
fn web_pump_aborted(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<WebPumpState>(scope, payload);
    let (pipeline, error) = {
        let data = state.data();
        (data.pipeline.get(scope), data.error.get(scope))
    };
    finish_now(scope, pipeline, Some(error))?;
    Ok(js::value::undefined())
}

/// Run `resumed` once the writer is ready.
fn web_pump_await_ready(
    scope: &Scope<'_>,
    state: WebPumpState<'_>,
    resumed: Callback,
) -> Result<(), ExnThrown> {
    let writer = state.data().writer.get(scope);
    web_pump_await(scope, state, writer.get_property(scope, c"ready"), resumed)
}

/// The body of the loop: write `chunk` once the writer is ready.
fn web_pump_value(
    scope: &Scope<'_>,
    owner: Object<'_>,
    chunk: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let state = web_pump_state(owner);
    state.data().chunk.set(chunk.get());
    web_pump_await_ready(scope, state, web_pump_write)
}

/// The writer is ready for the chunk: write it, and take the next value. If the write fails, the
/// writer's `ready` rejects, so the promise `write` returns is ignored.
fn web_pump_write(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<WebPumpState>(scope, payload);
    let (writer, chunk, over) = {
        let data = state.data();
        (
            data.writer.get(scope),
            data.chunk.get(scope),
            data.over.get(scope),
        )
    };
    match Function::call_by_name(scope, writer.handle(), c"write", &[chunk]) {
        Ok(written) => {
            if let Ok(written) = js::Promise::from_jsval(scope, written, ()) {
                written.set_any_is_handled(scope)?;
            }
            loop_next(scope, over.ok_or(ExnThrown)?)?;
        }
        Err(ExnThrown) => web_pump_fail_pending(scope, state)?,
    }
    Ok(js::value::undefined())
}

/// The end of the loop: close the writer once it is ready, or fail with the error the loop threw.
fn web_pump_loop_ended(
    scope: &Scope<'_>,
    owner: Object<'_>,
    end: End,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let state = web_pump_state(owner);
    state.data_mut().phase = WebPumpPhase::Close;
    if end == End::Throw {
        return web_pump_fail(scope, state, error);
    }
    web_pump_await_ready(scope, state, web_pump_close)
}

/// The writer is ready after the loop: close it, or finish if it isn't to be closed.
fn web_pump_close(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<WebPumpState>(scope, payload);
    let (writer, end) = {
        let data = state.data();
        (data.writer.get(scope), data.end)
    };
    if !end {
        return web_pump_closed(scope, args, payload);
    }
    let no_args = js::function::EmptyArgs;
    let closed = Function::call_by_name(scope, writer.handle(), c"close", no_args);
    web_pump_await(scope, state, closed, web_pump_closed)?;
    Ok(js::value::undefined())
}

/// Everything was written, and the writer closed if it is to be closed.
fn web_pump_closed(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<WebPumpState>(scope, payload);
    let pipeline = state.data().pipeline.get(scope);
    finish_now(scope, pipeline, None)?;
    Ok(js::value::undefined())
}

/// The state of a final function stage that returned a promise: the pipeline, the `PassThrough`
/// the pipeline returns, and whether to end it.
#[core_runtime::jsclass(hidden)]
pub(crate) struct FinalStageState {
    pipeline: Heap<PipelineStateImpl>,
    pt: Heap<js::object::Object>,
    #[no_trace]
    end: bool,
}

#[core_runtime::jsmethods]
impl FinalStageState {}

/// The fulfillment of a final function stage's promise, whose payload is a [`FinalStageState`].
fn final_value(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stage = cast_payload::<FinalStageState>(scope, payload);
    let (pipeline, pt, end) = {
        let data = stage.data();
        (data.pipeline.get(scope), data.pt.get(scope), data.end)
    };
    let value = args.get(0);
    pipeline.data().value.set(value.get());
    if !value.is_null_or_undefined() {
        Function::call_by_name(scope, pt.handle(), c"write", &[value])?;
    }
    if end {
        Function::call_by_name(scope, pt.handle(), c"end", js::function::EmptyArgs)?;
    }
    js::jobs::queue_native_tick(scope, finish, pipeline, &[])?;
    Ok(js::value::undefined())
}

/// The rejection of a final function stage's promise, whose payload is a [`FinalStageState`].
fn final_error(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stage = cast_payload::<FinalStageState>(scope, payload);
    let (pipeline, pt) = {
        let data = stage.data();
        (data.pipeline.get(scope), data.pt.get(scope))
    };
    Function::call_by_name(scope, pt.handle(), c"destroy", &[args.get(0)])?;
    js::jobs::queue_native_tick(scope, finish, pipeline, &[args.get(0)])?;
    Ok(js::value::undefined())
}

/// `ERR_INVALID_RETURN_VALUE`.
fn invalid_return(
    scope: &Scope<'_>,
    expected: &str,
    name: &str,
    value: HandleValue<'_>,
) -> NodeError {
    let received = crate::errors::describe_value(scope, value);
    NodeError::new(
        ErrorKind::TypeError,
        "ERR_INVALID_RETURN_VALUE",
        format!(
            "Expected {expected} to be returned from the \"{name}\" function but got {received}."
        ),
    )
}

/// Node's `makeAsyncIterable`: `value` if it is iterable, an async iterator over it if it is a
/// readable stream, and `ERR_INVALID_ARG_TYPE` otherwise.
fn make_async_iterable<'s>(
    scope: &'s Scope<'_>,
    value: HandleValue<'s>,
) -> Result<HandleValue<'s>, Thrown> {
    if is_iterable(scope, value, true)? {
        return Ok(value);
    }
    if is_readable_node_stream(scope, value, false)? {
        let stream = Object::from_value(scope, value).expect("streams are objects");
        let iterator = super::readable::async_iterator(scope, stream, None)?;
        return Ok(iterator.to_jsval_throwing(scope)?);
    }
    Err(NodeError::invalid_arg_type(
        scope,
        "val",
        "an instance of Readable, Iterable, or AsyncIterable",
        value,
    )
    .into())
}

/// The `readable` of `value` if it is a `TransformStream` or another pair of web streams, and
/// `value` itself otherwise.
fn readable_side<'s>(
    scope: &'s Scope<'_>,
    value: HandleValue<'s>,
) -> Result<HandleValue<'s>, ExnThrown> {
    match Object::from_value(scope, value) {
        Ok(pair) if is_web_transform(scope, value)? => pair.get_property(scope, c"readable"),
        _ => Ok(value),
    }
}

/// What a pump iterates to read the previous stage `value`, which isn't a Node.js readable: an
/// iterable, a web readable, or the readable side of a pair of web streams.
fn pump_source<'s>(
    scope: &'s Scope<'_>,
    value: HandleValue<'s>,
) -> Result<HandleValue<'s>, Thrown> {
    if is_web_transform(scope, value)?
        || is_web_readable(scope, value)?
        || is_iterable(scope, value, true)?
    {
        return Ok(readable_side(scope, value)?);
    }
    Err(NodeError::invalid_arg_type(
        scope,
        "val",
        "an instance of Readable, Iterable, AsyncIterable, ReadableStream, or TransformStream",
        value,
    )
    .into())
}

/// The `{ signal }` options a function stage gets.
fn signal_options<'s>(
    scope: &'s Scope<'_>,
    signal: HandleValue<'_>,
) -> Result<HandleValue<'s>, ExnThrown> {
    let options = Object::new_plain(scope)?;
    options.set_property(scope, c"signal", signal)?;
    options.to_jsval_throwing(scope)
}

/// Node's `pipelineImpl`, which settles `promise` or calls `callback` once the pipeline finished.
/// Returns the last stream.
fn pipeline_impl<'s>(
    scope: &'s Scope<'_>,
    mut streams: Vec<HandleValue<'s>>,
    callback: HandleValue<'_>,
    promise: Option<js::Promise<'_>>,
    options: Option<Object<'_>>,
) -> Result<HandleValue<'s>, Thrown> {
    if streams.len() == 1 {
        if let Some(list) = Object::from_value(scope, streams[0])
            .ok()
            .and_then(|list| list.cast::<js::Array>().ok())
        {
            streams = list.to_vec(scope)?;
        }
    }
    if streams.len() < 2 {
        return Err(NodeError::new(
            ErrorKind::TypeError,
            "ERR_MISSING_ARGS",
            "The \"streams\" argument must be specified",
        )
        .into());
    }
    let outer_signal = match options {
        Some(options) => options.get_property(scope, c"signal")?,
        None => HandleValue::undefined(),
    };
    validate_abort_signal(scope, outer_signal, "options.signal")?;
    let end_option = match options {
        Some(options) => options.get_property(scope, c"end")?,
        None => HandleValue::undefined(),
    };

    let state =
        js::class::create_instance_with::<PipelineStateImpl>(scope, |_| PipelineStateImpl {
            callback: Heap::from(callback.get()),
            promise: promise.map(Heap::from),
            error: Heap::default(),
            value: Heap::default(),
            finish_count: 0.0,
            destroys: VecDeque::new(),
            last_cleanups: Vec::new(),
            called: false,
            controller: None,
            outer_signal: None,
            abort_listener: None,
            finish_fn: None,
        })?;
    let finish_fn = Function::new_callback(scope, c"finish", 1, finish, state)?;
    let error_fn = Function::new_callback(scope, c"onError", 1, on_stream_error, state)?;
    let controller = AbortController::new(scope)?;
    let signal = scope.root_value(controller.signal(scope).as_value());
    {
        let mut data = state.data_mut();
        data.finish_fn = Some(Heap::from(*finish_fn));
        data.controller = Some(Heap::from(controller));
    }
    if let Ok(outer) = Object::from_value(scope, outer_signal) {
        let listener = Function::new_callback(scope, c"abort", 0, abort, state)?;
        {
            let mut data = state.data_mut();
            data.outer_signal = Some(Heap::from(outer));
            data.abort_listener = Some(Heap::from(*listener));
        }
        if truthy(scope, outer, c"aborted")? {
            js::jobs::queue_microtask(scope, &listener)?;
        } else {
            crate::events::listen(scope, outer, c"addEventListener", c"abort", *listener)?;
        }
    }
    let add_finishes = |count: f64| state.data_mut().finish_count += count;
    let add_destroyer = |destroyer: DestroyerState<'_>| {
        state.data_mut().destroys.push_back(Heap::from(destroyer));
    };
    let add_eos_cleanup = |eos: super::eos::EosState<'_>| {
        state
            .data_mut()
            .last_cleanups
            .push(Cleanup::Eos(Heap::from(eos)));
    };
    let count = streams.len();
    let mut ret: HandleValue<'s> = HandleValue::undefined();
    for (index, stream) in streams.iter().copied().enumerate() {
        let reading = index < count - 1;
        let writing = index > 0;
        let is_last = index == count - 1;
        let end = reading || !(end_option.is_boolean() && !end_option.to_boolean());
        if is_node_stream(scope, stream)? {
            let stream_object = Object::from_value(scope, stream).expect("streams are objects");
            if let Some(next) = streams
                .get(index + 1)
                .and_then(|next| Object::from_value(scope, *next).ok())
            {
                if truthy(scope, next, c"closed")? || truthy(scope, next, c"destroyed")? {
                    return Err(NodeError::new(
                        ErrorKind::Error,
                        "ERR_STREAM_UNABLE_TO_PIPE",
                        "Cannot pipe to a closed or destroyed stream",
                    )
                    .into());
                }
            }
            if end {
                let (destroyer, cleanup) = destroyer(scope, stream_object, reading, writing)?;
                add_destroyer(destroyer);
                if is_readable(scope, stream)? == Some(true) && is_last {
                    add_eos_cleanup(cleanup);
                }
            }
            crate::events::listen(scope, stream_object, c"on", c"error", *error_fn)?;
            if is_readable(scope, stream)? == Some(true) && is_last {
                state.data_mut().last_cleanups.push(Cleanup::ErrorListener {
                    stream: Heap::from(stream_object),
                    listener: Heap::from(*error_fn),
                });
            }
        }
        if index == 0 {
            if js::function::is_callable(stream) {
                let options = signal_options(scope, signal)?;
                ret = Function::call(scope, HandleValue::undefined(), stream, &[options])?;
                if !is_iterable(scope, ret, true)? {
                    return Err(invalid_return(
                        scope,
                        "Iterable, AsyncIterable or Stream",
                        "source",
                        ret,
                    )
                    .into());
                }
            } else if is_iterable(scope, stream, true)?
                || is_readable_node_stream(scope, stream, false)?
                || is_web_transform(scope, stream)?
            {
                ret = stream;
            } else {
                return Err(NodeError::invalid_arg_type(
                    scope,
                    "source",
                    "an instance of Stream, Iterable, or AsyncIterable",
                    stream,
                )
                .into());
            }
            continue;
        }
        if js::function::is_callable(stream) {
            let source = make_async_iterable(scope, readable_side(scope, ret)?)?;
            let options = signal_options(scope, signal)?;
            let result =
                Function::call(scope, HandleValue::undefined(), stream, &[source, options])?;
            if reading {
                if !is_iterable(scope, result, false)? {
                    return Err(invalid_return(
                        scope,
                        "AsyncIterable",
                        &format!("transform[{}]", index - 1),
                        result,
                    )
                    .into());
                }
                ret = result;
                continue;
            }
            let pass_through = super::duplex::pass_through::class_constructor(scope)?;
            let pt_options = Object::new_plain(scope)?;
            pt_options.set_property(scope, c"objectMode", true)?;
            let pt =
                Function::construct(scope, pass_through, &[pt_options.to_jsval_throwing(scope)?])?;
            let then = match Object::from_value(scope, result).ok() {
                Some(result) => result.get_property(scope, c"then")?,
                None => HandleValue::undefined(),
            };
            if js::function::is_callable(then) {
                add_finishes(1.0);
                let stage = js::class::create_instance_with::<FinalStageStateImpl>(scope, |_| {
                    FinalStageStateImpl {
                        pipeline: Heap::from(state),
                        pt: Heap::from(pt),
                        end,
                    }
                })?;
                let on_value = Function::new_callback(scope, c"", 1, final_value, stage)?;
                let on_error = Function::new_callback(scope, c"", 1, final_error, stage)?;
                Function::call(
                    scope,
                    result,
                    then,
                    &[
                        (*on_value).to_jsval_throwing(scope)?,
                        (*on_error).to_jsval_throwing(scope)?,
                    ],
                )?;
            } else if is_iterable(scope, result, false)?
                || is_web_readable(scope, result)?
                || is_web_transform(scope, result)?
            {
                add_finishes(1.0);
                pump_to_node(scope, state, readable_side(scope, result)?, pt, end)?;
            } else {
                return Err(invalid_return(
                    scope,
                    "AsyncIterable or Promise",
                    "destination",
                    result,
                )
                .into());
            }
            ret = pt.to_jsval_throwing(scope)?;
            let (destroyer, cleanup) = destroyer(scope, pt, false, true)?;
            add_destroyer(destroyer);
            if is_last {
                add_eos_cleanup(cleanup);
            }
            continue;
        }
        if is_node_stream(scope, stream)? {
            let stream_object = Object::from_value(scope, stream).expect("streams are objects");
            if is_readable_node_stream(scope, ret, false)? {
                add_finishes(2.0);
                let source = Object::from_value(scope, ret).expect("streams are objects");
                let cleanup = pipe(scope, state, source, stream_object, end)?;
                if is_readable(scope, stream)? == Some(true) && is_last {
                    add_eos_cleanup(cleanup);
                }
            } else {
                let source = pump_source(scope, ret)?;
                add_finishes(1.0);
                pump_to_node(scope, state, source, stream_object, end)?;
            }
            ret = stream;
            continue;
        }
        if is_web_stream(scope, stream)? {
            let source = if is_readable_node_stream(scope, ret, false)? {
                make_async_iterable(scope, ret)?
            } else {
                pump_source(scope, ret)?
            };
            add_finishes(1.0);
            pump_to_web(scope, state, source, stream, end)?;
            ret = stream;
            continue;
        }
        return Err(NodeError::invalid_arg_type(
            scope,
            "streams",
            "an instance of Stream or a function",
            stream,
        )
        .into());
    }
    let aborted = |value: HandleValue<'_>| -> Result<bool, ExnThrown> {
        Ok(match Object::from_value(scope, value).ok() {
            Some(signal) => truthy(scope, signal, c"aborted")?,
            None => false,
        })
    };
    if aborted(signal)? || aborted(outer_signal)? {
        js::jobs::queue_native_tick(scope, abort, state, &[])?;
    }
    Ok(ret)
}

/// `stream.pipeline(...streams, callback)`.
pub(crate) fn pipeline<'s>(
    scope: &'s Scope<'_>,
    mut streams: Vec<HandleValue<'s>>,
) -> Result<HandleValue<'s>, Thrown> {
    let callback = streams.pop().unwrap_or(HandleValue::undefined());
    validate_function(scope, callback, "streams[stream.length - 1]")?;
    pipeline_impl(scope, streams, callback, None, None)
}

/// `stream/promises`' `pipeline(...streams, options)`.
pub(crate) fn pipeline_promise<'s>(
    scope: &'s Scope<'_>,
    mut streams: Vec<HandleValue<'s>>,
) -> Result<js::Promise<'s>, ExnThrown> {
    let promise = js::Promise::new_pending(scope)?;
    let mut options = None;
    if let Some(last) = streams.last().copied() {
        if let Ok(object) = Object::from_value(scope, last) {
            if !is_node_stream(scope, last)?
                && !is_iterable(scope, last, true)?
                && !js::function::is_callable(last)
                && !is_web_stream(scope, last)?
            {
                options = Some(object);
                streams.pop();
            }
        }
    }
    if let Err(error) = pipeline_impl(
        scope,
        streams,
        HandleValue::undefined(),
        Some(promise),
        options,
    ) {
        error.throw(scope);
        promise.reject_with_pending(scope)?;
    }
    Ok(promise)
}
