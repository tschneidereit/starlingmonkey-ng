// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `Duplex`, `Transform` and `PassThrough`: Node's `lib/internal/streams/duplex.js`,
//! `transform.js` and `passthrough.js`.

use js::conversion::ToJSVal;
use js::error::ExnThrown;
use js::function::{cast_payload, CallbackArgs};
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::Object;

use super::readable::accessor;
use super::state::{ReadableSide, StreamState, TransformWrite, WritableSide, R, W};
use crate::errors::{NodeError, Thrown};
use crate::support::{this_object, truthy};

#[core_runtime::jsfunction_class(
    name = "Duplex",
    extends = "super::super::readable::readable",
    self_construct
)]
pub mod duplex {
    use super::*;

    /// <https://nodejs.org/api/stream.html#new-streamduplexoptions>
    #[constructor(length = 1)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        super::init_duplex(scope, this, options)
    }

    /// <https://nodejs.org/api/stream.html#streamduplexfromsrc>: a stub, which throws
    /// `ERR_METHOD_NOT_IMPLEMENTED` instead of inheriting `Readable.from`.
    #[static_method(length = 1)]
    pub fn from() -> Result<(), NodeError> {
        Err(NodeError::not_implemented("Duplex.from()"))
    }

    /// <https://nodejs.org/api/stream.html#streamduplexfromwebpair-options>
    #[static_method(length = 2)]
    pub fn from_web<'s>(
        scope: &'s Scope<'_>,
        pair: Option<HandleValue<'_>>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::super::adapters::duplex_from_web(scope, pair, options)
    }

    /// <https://nodejs.org/api/stream.html#streamduplextowebstreamduplex-options>
    #[static_method(length = 2)]
    pub fn to_web<'s>(
        scope: &'s Scope<'_>,
        duplex: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::super::adapters::duplex_to_web(scope, duplex, options)
    }

    /// Copy the methods and accessors of `Writable.prototype` that `Duplex.prototype` doesn't
    /// have, and define `destroyed` over both sides.
    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        super::setup_duplex(scope, proto)
    }
}

/// The `Duplex` constructor's body.
pub(crate) fn init_duplex(
    scope: &Scope<'_>,
    stream: Object<'_>,
    options: Option<HandleValue<'_>>,
) -> Result<(), Thrown> {
    let events = [
        c"close",
        c"error",
        c"prefinish",
        c"finish",
        c"drain",
        c"data",
        c"end",
        c"readable",
    ];
    super::readable::init_events(scope, stream, &events)?;
    super::readable::init_readable(scope, stream, options, true)?;
    super::writable::init_writable(scope, stream, options, true)?;
    match options.and_then(|options| Object::from_value(scope, options).ok()) {
        Some(options) => {
            let allow = options.get_property(scope, c"allowHalfOpen")?;
            stream.set_property(scope, c"allowHalfOpen", !crate::support::is_false(allow))?;
            if crate::support::is_false(options.get_property(scope, c"readable")?) {
                let side = ReadableSide::of(scope, stream)?;
                side.get().readable.set(js::value::from_bool(false));
                side.set(R::ENDED | R::END_EMITTED, true);
            }
            if crate::support::is_false(options.get_property(scope, c"writable")?) {
                let side = WritableSide::of(scope, stream)?;
                side.get_mut().writable = Some(false);
                side.set(W::ENDING | W::ENDED | W::FINISHED, true);
            }
            for (option, method) in [
                (c"read", c"_read"),
                (c"write", c"_write"),
                (c"writev", c"_writev"),
                (c"destroy", c"_destroy"),
                (c"final", c"_final"),
                (c"construct", c"_construct"),
            ] {
                let value = options.get_property(scope, option)?;
                if js::function::is_callable(value) {
                    stream.set_property(scope, method, value)?;
                }
            }
            let signal = options.get_property(scope, c"signal")?;
            if js::conversion::to_boolean(signal) {
                super::add_abort_signal(scope, signal, stream.to_jsval_throwing(scope)?)?;
            }
        }
        None => stream.set_property(scope, c"allowHalfOpen", true)?,
    }
    super::legacy::stream::init(scope, stream, options)?;
    super::readable::finish_construction(scope, stream)
}

/// The state of an accessor's `this`, if it has one.
fn this_state<'s>(
    scope: &'s Scope<'_>,
    args: &CallbackArgs<'_>,
) -> Result<Option<super::state::StreamState<'s>>, ExnThrown> {
    match Object::from_raw_value(scope, args.this()) {
        Ok(this) => super::state::try_state(scope, this),
        Err(_) => Ok(None),
    }
}

/// `duplex.destroyed`: whether both sides are destroyed.
fn get_destroyed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let Some(state) = this_state(scope, &args)? else {
        return Ok(js::value::from_bool(false));
    };
    let destroyed = state.duplex_destroyed(scope);
    Ok(js::value::from_bool(destroyed))
}

/// `duplex.destroyed = value`: set both sides.
fn set_destroyed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Some(state) = this_state(scope, &args)? {
        let destroyed = js::conversion::to_boolean(args.get(0));
        let readable = ReadableSide::of_state(scope, state);
        let writable = WritableSide::of_state(scope, state);
        if let (Some(r), Some(w)) = (readable, writable) {
            r.set(R::DESTROYED, destroyed);
            w.set(W::DESTROYED, destroyed);
        }
    }
    Ok(js::value::undefined())
}

/// The `Duplex` class's [`duplex::setup`].
fn setup_duplex(scope: &Scope<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
    let writable_proto = super::writable::writable::prototype_object(scope)?;
    let accessors = super::writable::accessors();
    for key in writable_proto.own_keys(scope)? {
        let Some(name) = crate::support::rust_string(scope, key) else {
            continue;
        };
        if name == "constructor"
            || accessors
                .iter()
                .any(|(accessor, ..)| accessor.to_bytes() == name.as_bytes())
        {
            continue;
        }
        let id = scope.root_id(js::id::value_to_id(scope, key)?);
        if js::conversion::to_boolean(proto.get_property_by_id(scope, id)?) {
            continue;
        }
        let value = writable_proto.get_property_by_id(scope, id)?;
        proto.set_property_by_id(scope, id, value)?;
    }
    for (name, getter, setter) in accessors {
        if [
            c"writable",
            c"writableHighWaterMark",
            c"writableObjectMode",
            c"writableBuffer",
            c"writableLength",
            c"writableFinished",
            c"writableCorked",
            c"writableEnded",
            c"writableNeedDrain",
        ]
        .contains(&name)
        {
            accessor(scope, proto, name, getter, setter)?;
        }
    }
    proto.set_property(
        scope,
        c"destroy",
        writable_proto.get_property(scope, c"destroy")?,
    )?;
    accessor(
        scope,
        proto,
        c"destroyed",
        get_destroyed,
        Some(set_destroyed),
    )
}

/// A `_write` of a `Transform` whose callback differs from that of the state's [`TransformWrite`],
/// such as the later ones of several concurrent calls.
#[core_runtime::jsclass(hidden)]
pub(crate) struct TransformCall {
    write: TransformWrite,
}

#[core_runtime::jsmethods]
impl TransformCall {}

/// The callback `_transform` gets for a [`TransformCall`], which is its payload.
fn transform_call_done(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let call = cast_payload::<TransformCall>(scope, payload);
    let (stream, callback, length) = {
        let data = call.data();
        (
            data.write.stream.get(scope),
            data.write.callback.get(scope),
            data.write.length,
        )
    };
    let state = super::readable::readable::state_of(scope, stream)?;
    finish_transform(scope, args, state, stream, callback, length)
}

/// The callback `_transform` gets for the state's [`TransformWrite`], whose payload is the
/// stream's state.
fn transform_callback(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<StreamState>(scope, payload);
    let (stream, callback, length) = {
        let data = state.data();
        let write = data
            .transform_write
            .as_ref()
            .expect("a `Transform`'s state holds a write once `_transform` is called");
        (
            write.stream.get(scope),
            write.callback.get(scope),
            write.length,
        )
    };
    finish_transform(scope, args, state, stream, callback, length)
}

/// Finish a `_write` of the `Transform` `stream`, whose state is `state`, with the arguments
/// `_transform` called back with: push the transformed value, and call the write callback once
/// there's room. `length` is the readable length before the write.
fn finish_transform(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    state: StreamState<'_>,
    stream: Object<'_>,
    callback: HandleValue<'_>,
    length: f64,
) -> Result<Value, ExnThrown> {
    let error = args.get(0);
    if js::conversion::to_boolean(error) {
        js::Function::call(scope, HandleValue::undefined(), callback, &[error])?;
        return Ok(js::value::undefined());
    }
    let value = args.get(1);
    if !value.is_null_or_undefined() {
        js::Function::call_by_name(scope, stream.handle(), c"push", &[value])?;
    }
    let (ended, call_now) = {
        let readable = ReadableSide::of(scope, stream)?;
        let writable_ended = WritableSide::try_of(scope, stream)?.is_some_and(|w| w.has(W::ENDED));
        let part = readable.get();
        (
            part.flags.contains(R::ENDED),
            writable_ended || length == part.length || part.length < part.high_water_mark,
        )
    };
    if ended {
        js::jobs::queue_tick(scope, callback, &[])?;
    } else if call_now {
        js::Function::call(
            scope,
            HandleValue::undefined(),
            callback,
            js::function::EmptyArgs,
        )?;
    } else {
        state.data_mut().transform_callback = Some(Heap::from(callback.get()));
    }
    Ok(js::value::undefined())
}

/// The state of a `Transform`'s flush: the stream and the callback of its `final`.
#[core_runtime::jsclass(hidden)]
pub(crate) struct FlushState {
    stream: Heap<js::object::Object>,
    callback: Heap<Value>,
}

#[core_runtime::jsmethods]
impl FlushState {}

/// The callback `_flush` gets, whose payload is a [`FlushState`]: push the flushed value and end
/// the readable side.
fn flush_callback(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let flush = cast_payload::<FlushState>(scope, payload);
    let (stream, callback) = {
        let data = flush.data();
        (data.stream.get(scope), data.callback.get(scope))
    };
    let error = args.get(0);
    if js::conversion::to_boolean(error) {
        if js::function::is_callable(callback) {
            js::Function::call(scope, HandleValue::undefined(), callback, &[error])?;
        } else {
            js::Function::call_by_name(scope, stream.handle(), c"destroy", &[error])?;
        }
        return Ok(js::value::undefined());
    }
    let data = args.get(1);
    if !data.is_null_or_undefined() {
        js::Function::call_by_name(scope, stream.handle(), c"push", &[data])?;
    }
    js::Function::call_by_name(scope, stream.handle(), c"push", &[HandleValue::null()])?;
    if js::function::is_callable(callback) {
        js::Function::call(
            scope,
            HandleValue::undefined(),
            callback,
            js::function::EmptyArgs,
        )?;
    }
    Ok(js::value::undefined())
}

/// Node's `final` for `Transform`: flush, then end the readable side.
fn transform_final(
    scope: &Scope<'_>,
    stream: Object<'_>,
    callback: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let flush = stream.get_property(scope, c"_flush")?;
    if js::function::is_callable(flush) && !truthy(scope, stream, c"destroyed")? {
        let state = js::class::create_instance_with::<FlushStateImpl>(scope, |_| FlushStateImpl {
            stream: Heap::from(stream),
            callback: Heap::from(callback.get()),
        })?;
        let done = js::Function::new_callback(scope, c"", 2, flush_callback, state)?;
        js::Function::call_by_name(
            scope,
            stream.handle(),
            c"_flush",
            &[(*done).to_jsval_throwing(scope)?],
        )?;
    } else {
        js::Function::call_by_name(scope, stream.handle(), c"push", &[HandleValue::null()])?;
        if js::function::is_callable(callback) {
            js::Function::call(
                scope,
                HandleValue::undefined(),
                callback,
                js::function::EmptyArgs,
            )?;
        }
    }
    Ok(())
}

/// The `prefinish` listener of a `Transform`: run its `final` if `_final` was replaced.
fn transform_prefinish(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = this_object(scope, &args)?;
    let ours = transform::prototype_object(scope)?.get_property(scope, c"_final")?;
    if !js::comparison::strictly_equal(scope, this.get_property(scope, c"_final")?, ours)? {
        transform_final(scope, this, HandleValue::undefined())?;
    }
    Ok(js::value::undefined())
}

#[core_runtime::jsfunction_class(name = "Transform", extends = "super::duplex", self_construct)]
pub mod transform {
    use super::*;

    /// <https://nodejs.org/api/stream.html#new-streamtransformoptions>
    #[constructor(length = 1)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        super::init_transform(scope, this, options)
    }

    #[method(name = "_final", length = 1)]
    pub fn final_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        let callback = callback.unwrap_or(HandleValue::undefined());
        super::transform_final(scope, this, callback)
    }

    #[method(name = "_transform", length = 3)]
    pub fn transform_impl() -> Result<(), NodeError> {
        Err(NodeError::not_implemented("_transform()"))
    }

    #[method(name = "_write")]
    pub fn write_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        chunk: HandleValue<'_>,
        encoding: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        let length = ReadableSide::of(scope, this)?.length();
        let state = crate::stream::readable_class::state_of(scope, this)?;
        let previous = state
            .data()
            .transform_write
            .as_ref()
            .map(|write| write.callback.get(scope));
        // Writes through the writable side all have the same callback, so they share a function.
        let shared = match previous {
            Some(previous) => js::comparison::strictly_equal(scope, previous, callback)?,
            None => true,
        };
        let done = if shared {
            let done = {
                let mut data = state.data_mut();
                match &mut data.transform_write {
                    Some(write) => {
                        write.stream.set(this);
                        write.length = length;
                    }
                    None => {
                        data.transform_write = Some(TransformWrite {
                            stream: Heap::from(this),
                            callback: Heap::from(callback.get()),
                            length,
                        });
                    }
                }
                data.transform_done.get(scope)
            };
            match done {
                Some(done) => done,
                None => {
                    let body = super::transform_callback;
                    let done = js::Function::new_callback(scope, c"", 2, body, state)?;
                    state.data_mut().transform_done = Some(Heap::from(*done));
                    *done
                }
            }
        } else {
            let call = js::class::create_instance_with::<TransformCallImpl>(scope, |_| {
                TransformCallImpl {
                    write: TransformWrite {
                        stream: Heap::from(this),
                        callback: Heap::from(callback.get()),
                        length,
                    },
                }
            })?;
            *js::Function::new_callback(scope, c"", 2, super::transform_call_done, call)?
        };
        js::Function::call_by_name(
            scope,
            this.handle(),
            c"_transform",
            &[chunk, encoding, done.to_jsval_throwing(scope)?],
        )?;
        Ok(())
    }

    #[method(name = "_read")]
    pub fn read_impl(scope: &Scope<'_>, this: Object<'_>) -> Result<(), ExnThrown> {
        let Some(state) = super::super::state::try_state(scope, this)? else {
            return Ok(());
        };
        let callback = state
            .data_mut()
            .transform_callback
            .take()
            .map(|callback| callback.get(scope));
        if let Some(callback) = callback.filter(|callback| js::function::is_callable(*callback)) {
            js::Function::call(
                scope,
                HandleValue::undefined(),
                callback,
                js::function::EmptyArgs,
            )?;
        }
        Ok(())
    }
}

/// The `Transform` constructor's body.
pub(crate) fn init_transform(
    scope: &Scope<'_>,
    stream: Object<'_>,
    options: Option<HandleValue<'_>>,
) -> Result<(), Thrown> {
    let mut options = options.map(|options| scope.root_value(options.get()));
    if let Some(object) = options.and_then(|options| Object::from_value(scope, options).ok()) {
        let mark =
            super::state::high_water_mark(scope, object, c"readableHighWaterMark", true, false)?;
        let explicit = object.get_property(scope, c"highWaterMark")?;
        let readable_explicit = object.get_property(scope, c"readableHighWaterMark")?;
        if mark == 0.0
            && (!explicit.is_null_or_undefined() || !readable_explicit.is_null_or_undefined())
        {
            let copy = Object::new_plain(scope)?;
            copy.assign(scope, object)?;
            copy.set_property(scope, c"highWaterMark", HandleValue::null())?;
            copy.set_property(scope, c"readableHighWaterMark", 0)?;
            let writable_mark = object.get_property(scope, c"writableHighWaterMark")?;
            if js::conversion::to_boolean(writable_mark) {
                copy.set_property(scope, c"writableHighWaterMark", writable_mark)?;
            } else {
                copy.set_property(scope, c"writableHighWaterMark", 0)?;
            }
            options = Some(copy.to_jsval_throwing(scope)?);
        }
    }
    init_duplex(scope, stream, options)?;
    ReadableSide::of(scope, stream)?.set(R::SYNC, false);
    if let Some(object) = options.and_then(|options| Object::from_value(scope, options).ok()) {
        for (option, method) in [(c"transform", c"_transform"), (c"flush", c"_flush")] {
            let value = object.get_property(scope, option)?;
            if js::function::is_callable(value) {
                stream.set_property(scope, method, value)?;
            }
        }
    }
    let prefinish =
        crate::support::shared_named_function(scope, transform_prefinish, c"prefinish", 0)?;
    crate::events::listen(scope, stream, c"on", c"prefinish", prefinish)?;
    Ok(())
}

#[core_runtime::jsfunction_class(
    name = "PassThrough",
    extends = "super::transform",
    self_construct
)]
pub mod pass_through {
    use super::*;

    /// <https://nodejs.org/api/stream.html#class-streampassthrough>
    #[constructor(length = 1)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        super::init_transform(scope, this, options)
    }

    #[method(name = "_transform")]
    pub fn transform_impl(
        scope: &Scope<'_>,
        chunk: HandleValue<'_>,
        _encoding: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), ExnThrown> {
        js::Function::call(
            scope,
            HandleValue::undefined(),
            callback,
            &[HandleValue::null(), chunk],
        )?;
        Ok(())
    }
}
