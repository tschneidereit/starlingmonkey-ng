// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `fs.ReadStream` and `fs.WriteStream`, following Node.js v24's `lib/internal/fs/streams.js`.

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::{cast_payload, CallbackArgs, EmptyArgs};
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::promises::{FileHandle, FileHandleImpl};
use crate::errors::{validate_function, validate_integer, ErrorKind, NodeError, Thrown};
use crate::stream::state::{StreamState, StreamStateImpl};
use crate::support::Props;

/// The payload of the `open` and `write` callbacks, of the `close` listener on a stream's
/// `FileHandle` and of the `emit` that `_construct` installs for a replaced `open` method: the
/// stream, the callback of its `_construct` or `_write` or its `close` method, and for the
/// installed `emit`, the stream's previous `emit`.
#[core_runtime::jsclass(hidden)]
pub(super) struct StreamRequest {
    stream: Heap<js::object::Object>,
    callback: Heap<Value>,
    emit: Heap<Value>,
}

#[core_runtime::jsmethods]
impl StreamRequest {}

/// A new [`StreamRequest`] of `stream` with `callback`.
fn stream_request<'s>(
    scope: &'s Scope<'_>,
    stream: Object<'_>,
    callback: HandleValue<'_>,
) -> Result<StreamRequest<'s>, ExnThrown> {
    js::class::create_instance_with::<StreamRequestImpl>(scope, |_| StreamRequestImpl {
        stream: Heap::from(stream),
        callback: Heap::from(callback.get()),
        emit: Heap::from(js::value::undefined()),
    })
}

/// The payload of the `fsync` and `close` callbacks: the stream, the callback of `_destroy`, and
/// the error the stream was destroyed with.
#[core_runtime::jsclass(hidden)]
pub(super) struct CloseRequest {
    stream: Heap<js::object::Object>,
    callback: Heap<Value>,
    error: Heap<Value>,
}

#[core_runtime::jsmethods]
impl CloseRequest {}

/// A new [`CloseRequest`] of `stream`, `callback` and `error`.
fn close_request<'s>(
    scope: &'s Scope<'_>,
    stream: Object<'_>,
    error: HandleValue<'_>,
    callback: HandleValue<'_>,
) -> Result<CloseRequest<'s>, ExnThrown> {
    js::class::create_instance_with::<CloseRequestImpl>(scope, |_| CloseRequestImpl {
        stream: Heap::from(stream),
        callback: Heap::from(callback.get()),
        error: Heap::from(error.get()),
    })
}

/// The payload of the callbacks of the writes of `_write` and `_writev`, as Node.js's `writeAll`
/// and `writevAll` run them: the stream, the callback of `_write` or `_writev`, the count of
/// bytes left to write, the position of the next write, the count of writes in a row that wrote
/// no bytes, and whether the writes are `writev` calls.
#[core_runtime::jsclass(hidden)]
pub(super) struct WriteRequest {
    stream: Heap<js::object::Object>,
    callback: Heap<Value>,
    #[no_trace]
    size: f64,
    position: Heap<Value>,
    #[no_trace]
    retries: u32,
    #[no_trace]
    vector: bool,
}

#[core_runtime::jsmethods]
impl WriteRequest {}

/// A copy of the stream options `options`, which may be an encoding name, for the stream base
/// class: with `highWaterMark` defaulting to `high_water_mark`, and `autoDestroy` following
/// `autoClose`. As in Node.js's `getOptions`, `options` other than a string, an object,
/// `undefined` and `null` throw `ERR_INVALID_ARG_TYPE`, and an unknown encoding throws
/// `ERR_INVALID_ARG_VALUE`. As in Node.js's `copyObject`, the copy has the inherited enumerable
/// properties too.
fn base_options<'s>(
    scope: &'s Scope<'_>,
    options: Option<HandleValue<'_>>,
    high_water_mark: Option<f64>,
) -> Result<Object<'s>, Thrown> {
    super::encoding_option(scope, options, None)?;
    let copy = Object::new_plain(scope)?;
    match options {
        Some(options) if options.is_string() => copy.set_property(scope, c"encoding", options)?,
        Some(options) if options.is_object() && !js::function::is_callable(options) => {
            let options = Object::from_jsval_throwing(scope, options, ())?;
            for key in options.for_in_keys(scope)? {
                let id = scope.root_id(js::id::value_to_id(scope, key)?);
                let value = options.get_property_by_id(scope, id)?;
                copy.set_property_by_id(scope, id, value)?;
            }
        }
        _ => {}
    }
    if let Some(mark) = high_water_mark {
        if copy.val(scope, c"highWaterMark")?.is_undefined() {
            copy.set_property(scope, c"highWaterMark", mark)?;
        }
    }
    let auto_close = copy.val(scope, c"autoClose")?;
    match auto_close.is_undefined() {
        true => copy.set_property(scope, c"autoDestroy", true)?,
        false => copy.set_property(scope, c"autoDestroy", auto_close)?,
    }
    Ok(copy)
}

/// The state of an `fs.ReadStream` or an `fs.WriteStream`: the state of the stream, the
/// `FileHandle` it reads or writes, which the stream closes, the object whose functions the stream
/// calls to open, read, write and close the file, and whether a read or write is in progress.
///
/// The rest is in the own data properties that Node.js's constructors create, and that its methods
/// read and change, as code that replaces a stream's `open` method does:
///
/// - `fd`: the descriptor, a number once the file is open, and `null` before and after.
/// - `path`, `flags` and `mode`: what the file is opened with. A stream of a descriptor lacks them.
/// - `start` and, for a `ReadStream`, `end`: the options, where `end` is the position of the last byte
///   to read.
/// - `pos`: the position of the next read or write, or `undefined` for the file's position.
/// - `bytesRead` of a `ReadStream` and `bytesWritten` of a `WriteStream`.
/// - `flush` of a `WriteStream`: whether to sync the file before closing it.
#[core_runtime::jsclass(hidden, extends = StreamState)]
pub(crate) struct FileStreamState {
    parent: StreamStateImpl,
    handle: Option<Heap<FileHandleImpl>>,
    /// Node's `kFs`: the `fs` option, or else the `node:fs` module. `None` for a stream of a
    /// `FileHandle`, which runs the operations on the handle's descriptor, as Node's
    /// `FileHandleOperations` runs them on the handle.
    fs: Option<Heap<js::object::Object>>,
    #[no_trace]
    performing_io: bool,
    /// The `_destroy` that waits for the read or write in progress to finish.
    pending_close: Option<Heap<CloseRequestImpl>>,
}

#[core_runtime::jsmethods]
impl FileStreamState {}

/// The `close` listener on a stream's `FileHandle`, whose payload is a [`StreamRequest`]: call the
/// stream's `close` method.
fn handle_closed(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let request = cast_payload::<StreamRequest>(scope, payload);
    let (stream, close) = {
        let data = request.data();
        (data.stream.get(scope), data.callback.get(scope))
    };
    Function::call(scope, stream, close, EmptyArgs)?;
    Ok(js::value::undefined())
}

/// Add `count` to `stream[name]`, the bytes it read or wrote, as Node.js's `+=` adds it to a number.
fn add_transferred(
    scope: &Scope<'_>,
    stream: Object<'_>,
    name: &'static std::ffi::CStr,
    count: f64,
) -> Result<(), ExnThrown> {
    let total = f64::from_jsval_throwing(scope, stream.get_property(scope, name)?, ())?;
    stream.set_property(scope, name, total + count)
}

/// The `_writableState` of `this` if `write`, or else its `_readableState`, as the `autoClose`
/// accessors read it. Objects without a file stream's state throw `ERR_INVALID_THIS`.
fn auto_close_state<'s>(
    scope: &'s Scope<'_>,
    args: &CallbackArgs<'_>,
    write: bool,
) -> Result<Object<'s>, ExnThrown> {
    let this = crate::support::this_object(scope, args)?;
    let (class, state) = match write {
        true => ("WriteStream", c"_writableState"),
        false => ("ReadStream", c"_readableState"),
    };
    if read_stream_class::try_state_of(scope, this)?.is_none() {
        return Err(NodeError::invalid_this(class).throw(scope));
    }
    let state = this.get_property(scope, state)?;
    Object::from_jsval_throwing(scope, state, ())
}

/// The getter of `autoClose`, whose payload is `true` on `WriteStream.prototype`: the
/// `autoDestroy` of the stream's state.
fn get_auto_close(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = auto_close_state(scope, &args, js::conversion::to_boolean(payload))?;
    Ok(state.get_property(scope, c"autoDestroy")?.get())
}

/// The setter of `autoClose`, whose payload is `true` on `WriteStream.prototype`: set the
/// `autoDestroy` of the stream's state.
fn set_auto_close(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = auto_close_state(scope, &args, js::conversion::to_boolean(payload))?;
    state.set_property(scope, c"autoDestroy", args.get(0))?;
    Ok(js::value::undefined())
}

/// `ReadStream.prototype.open()`, which does nothing but emit the deprecation warning DEP0135.
fn open_read(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let message = "ReadStream.prototype.open() is deprecated";
    crate::process::deprecate_once(scope, message, "DEP0135")?;
    Ok(js::value::undefined())
}

/// `WriteStream.prototype.open()`, which does nothing but emit the deprecation warning DEP0135.
fn open_write(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let message = "WriteStream.prototype.open() is deprecated";
    crate::process::deprecate_once(scope, message, "DEP0135")?;
    Ok(js::value::undefined())
}

/// The `fs` option of the stream options `options`, or else the `node:fs` module, as Node.js's
/// `options.fs || fs` picks it. A truthy primitive is an object without properties, which fails
/// the checks of [`init_fields`] as the primitive's properties do.
fn fs_option<'s>(scope: &'s Scope<'_>, options: Object<'_>) -> Result<Object<'s>, ExnThrown> {
    let fs = options.val(scope, c"fs")?;
    if !js::conversion::to_boolean(fs) {
        return crate::internal_modules::module_default(scope, "node:fs");
    }
    match Object::from_raw_value(scope, *fs) {
        Ok(fs) => Ok(fs),
        Err(_) => Object::new_with_null_prototype(scope),
    }
}

/// Set the properties both stream classes share on `stream` from `path` and the `options` copy, and
/// check the functions of the stream's `kFs`, in the order of Node.js's constructors of
/// `WriteStream` if `write`, and of `ReadStream` otherwise:
///
/// - `fd` and `path`, and for a path, `flags` and `mode`, with `kFs.open` checked before the path.
///   A `FileHandle` as `options.fd` is kept in the stream's [`FileStreamState`], and as in
///   Node.js's `importFd`, the stream references the handle's descriptor and is closed when the
///   handle emits `close`.
/// - `kFs.read`, or `kFs.write` and `kFs.writev`, at least one of which must be given, and
///   `kFs.close` if the stream closes itself.
/// - For a `WriteStream`, `flush`, which needs `kFs.fsync`. A `kFs` without `write` or `writev`
///   sets the stream's own `_write` or `_writev` to `null`.
/// - `start`.
///
/// Returns `options.start`, which is `undefined` or a validated integer.
fn init_fields<'s>(
    scope: &'s Scope<'_>,
    stream: Object<'_>,
    path: HandleValue<'_>,
    options: Object<'_>,
    write: bool,
) -> Result<HandleValue<'s>, Thrown> {
    let fd = options.val(scope, c"fd")?;
    let windows_handle = options.val(scope, c"windowsHandle")?;
    if !windows_handle.is_null_or_undefined() {
        if !fd.is_null_or_undefined() {
            let message =
                "Option \"windowsHandle\" cannot be used in combination with option \"fd\"";
            let code = "ERR_INCOMPATIBLE_OPTION_PAIR";
            return Err(NodeError::new(ErrorKind::TypeError, code, message).into());
        }
        if cfg!(windows) {
            return Err(NodeError::not_implemented("windowsHandle").into());
        }
        let message = "The feature windowsHandle is unavailable on the current platform, which is \
                       being used to run Node.js";
        let code = "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM";
        return Err(NodeError::new(ErrorKind::TypeError, code, message).into());
    }
    let set_fs = |fs: Object<'_>| -> Result<(), ExnThrown> {
        let state = read_stream_class::state_of(scope, stream)?;
        state.data_mut().fs = Some(Heap::from(fs));
        Ok(())
    };
    if fd.is_null() || fd.is_undefined() {
        stream.set_property(scope, c"fd", HandleValue::null())?;
        let fs = fs_option(scope, options)?;
        set_fs(fs)?;
        validate_function(scope, fs.val(scope, c"open")?, "options.fs.open")?;
        let name = super::path_arg(scope, path, "path")?;
        // As Node.js's `toPathIfFileURL`, only a `URL` is converted.
        match crate::url::is_url(scope, path)? {
            true => stream.set_property(scope, c"path", name)?,
            false => stream.set_property(scope, c"path", path)?,
        }
        let mut flags = options.val(scope, c"flags")?;
        if flags.is_undefined() {
            let default_flags = if write { "w" } else { "r" };
            flags = js::JSString::from_str(scope, default_flags)?.to_jsval_throwing(scope)?;
        }
        stream.set_property(scope, c"flags", flags)?;
        let mode = options.val(scope, c"mode")?;
        if mode.is_undefined() {
            stream.set_property(scope, c"mode", f64::from(0o666))?;
        } else {
            stream.set_property(scope, c"mode", mode)?;
        }
    } else {
        let fd = match super::promises::file_handle_fd(scope, fd)? {
            _ if fd.is_number() => {
                set_fs(fs_option(scope, options)?)?;
                super::fd_arg(scope, fd)?
            }
            Some(_) if crate::support::truthy(scope, options, c"fs")? => {
                return Err(NodeError::not_implemented("FileHandle with fs").into());
            }
            Some(handle_fd) => {
                let handle = Object::from_jsval_throwing(scope, fd, ())?
                    .cast::<FileHandle>()
                    .map_err(|e| js::error::TypeError(e.to_string()).throw(scope))?;
                // `state_of` can run a GC, which doesn't trace a `Heap` that isn't stored yet, so
                // the state is looked up before the `Heap` is created.
                let state = read_stream_class::state_of(scope, stream)?;
                state.data_mut().handle = Some(Heap::from(handle));
                handle.retain();
                let close = stream.get_property(scope, c"close")?;
                let request = stream_request(scope, stream, close)?;
                let listener = Function::new_callback(scope, c"", 0, handle_closed, request)?;
                let close = js::class::get_or_init_atom(scope, c"close")?;
                Function::call_by_name(
                    scope,
                    handle.handle(),
                    c"on",
                    &[close, (*listener).to_jsval_throwing(scope)?],
                )?;
                handle_fd
            }
            None => {
                let expected = "of type number or an instance of FileHandle";
                return Err(NodeError::invalid_arg_type(scope, "options.fd", expected, fd).into());
            }
        };
        stream.set_property(scope, c"fd", f64::from(fd))?;
    }
    // A stream of a `FileHandle` has every operation.
    let fs = read_stream_class::state_of(scope, stream)?
        .data()
        .fs
        .get(scope);
    let mut methods = (true, true);
    if let Some(fs) = fs {
        if write {
            let (write, writev) = (fs.val(scope, c"write")?, fs.val(scope, c"writev")?);
            methods = (
                js::conversion::to_boolean(write),
                js::conversion::to_boolean(writev),
            );
            if methods == (false, false) {
                let expected = "of type function";
                return Err(NodeError::invalid_arg_type(
                    scope,
                    "options.fs.write",
                    expected,
                    write,
                )
                .into());
            }
            if methods.0 {
                validate_function(scope, write, "options.fs.write")?;
            }
            if methods.1 {
                validate_function(scope, writev, "options.fs.writev")?;
            }
        } else {
            validate_function(scope, fs.val(scope, c"read")?, "options.fs.read")?;
        }
        if crate::support::truthy(scope, options, c"autoDestroy")? {
            validate_function(scope, fs.val(scope, c"close")?, "options.fs.close")?;
        }
    }
    if write {
        let flush = options.val(scope, c"flush")?;
        if flush.is_null_or_undefined() {
            stream.set_property(scope, c"flush", false)?;
        } else {
            stream.set_property(scope, c"flush", flush)?;
            crate::errors::validate_boolean(scope, flush, "options.flush")?;
            if let Some(fs) = fs {
                validate_function(scope, fs.val(scope, c"fsync")?, "options.fs.fsync")?;
            }
        }
        if !methods.0 {
            stream.set_property(scope, c"_write", HandleValue::null())?;
        }
        if !methods.1 {
            stream.set_property(scope, c"_writev", HandleValue::null())?;
        }
    }
    let start = options.val(scope, c"start")?;
    if !start.is_undefined() {
        validate_integer(scope, start, "start", 0.0, crate::errors::MAX_SAFE_INTEGER)?;
    }
    stream.set_property(scope, c"start", start)?;
    Ok(start)
}

/// Call the function `name` of the `kFs` of `stream` with `args` followed by `callback`. For a
/// stream of a `FileHandle`, call the handle's method instead, as Node.js's
/// `FileHandleOperations` does: `read`, `write` and `writev` with the arguments after the
/// descriptor, `sync` for `fsync`, and `open` throws `ERR_METHOD_NOT_IMPLEMENTED`. The callback
/// gets the error, or `null`, the count of bytes and the buffer or buffers from the promise the
/// method returns.
fn call_fs(
    scope: &Scope<'_>,
    stream: Object<'_>,
    name: &'static std::ffi::CStr,
    args: &[HandleValue<'_>],
    callback: Function<'_>,
) -> Result<(), Thrown> {
    let (fs, handle) = {
        let state = read_stream_class::state_of(scope, stream)?;
        let data = state.data();
        (data.fs.get(scope), data.handle.get(scope))
    };
    if let Some(fs) = fs {
        let mut values = args.to_vec();
        values.push(callback.to_jsval_throwing(scope)?);
        Function::call_by_name(scope, fs.handle(), name, &values)?;
        return Ok(());
    }
    let handle = handle.expect("a stream without kFs has a FileHandle");
    let (method, kind) = match name.to_bytes() {
        b"read" => (c"read", HandleOpKind::Read),
        b"write" => (c"write", HandleOpKind::Write),
        b"writev" => (c"writev", HandleOpKind::Writev),
        b"fsync" => (c"sync", HandleOpKind::Sync),
        _ => return Err(NodeError::not_implemented("open()").into()),
    };
    // The arguments after the descriptor, and the buffer or buffers, which the callback gets
    // with a count of 0 on failure.
    let (method_args, data) = match kind {
        HandleOpKind::Sync => (&[][..], HandleValue::undefined()),
        _ => (&args[1..], args[1]),
    };
    let promise = Function::call_by_name(scope, handle.handle(), method, method_args)?;
    let promise = js::Promise::from_jsval_throwing(scope, promise, ())?;
    let request = js::class::create_instance_with::<HandleOpImpl>(scope, |_| HandleOpImpl {
        callback: Heap::from(callback.as_value()),
        data: Heap::from(data.get()),
        kind,
    })?;
    let fulfilled = Function::new_callback(scope, c"", 1, handle_op_fulfilled, request)?;
    let rejected = Function::new_callback(scope, c"", 1, handle_op_rejected, request)?;
    promise.then(scope, Some(*fulfilled), Some(*rejected))?;
    Ok(())
}

/// The `FileHandle` methods a stream calls.
#[derive(Clone, Copy, Default, PartialEq)]
enum HandleOpKind {
    #[default]
    Read,
    Write,
    Writev,
    Sync,
}

/// The payload of the reactions to a `FileHandle` method that a stream called: the stream's
/// callback, the buffer or buffers it passed, and the method.
#[core_runtime::jsclass(hidden)]
pub(super) struct HandleOp {
    callback: Heap<Value>,
    data: Heap<Value>,
    #[no_trace]
    kind: HandleOpKind,
}

#[core_runtime::jsmethods]
impl HandleOp {}

/// The fulfillment reaction of a `FileHandle` method a stream called, whose payload is a
/// [`HandleOp`]: call the callback with `null`, the result's count of bytes and its buffer or
/// buffers, or with no arguments for a method without a count.
fn handle_op_fulfilled(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let request = cast_payload::<HandleOp>(scope, payload);
    let (callback, kind) = {
        let data = request.data();
        (data.callback.get(scope), data.kind)
    };
    let (count, buffer) = match kind {
        HandleOpKind::Read => (c"bytesRead", c"buffer"),
        HandleOpKind::Write => (c"bytesWritten", c"buffer"),
        HandleOpKind::Writev => (c"bytesWritten", c"buffers"),
        HandleOpKind::Sync => {
            Function::call(scope, HandleValue::undefined(), callback, EmptyArgs)?;
            return Ok(js::value::undefined());
        }
    };
    let result = Object::from_jsval_throwing(scope, args.get(0), ())?;
    let bytes = result.get_property(scope, count)?;
    let data = result.get_property(scope, buffer)?;
    Function::call(
        scope,
        HandleValue::undefined(),
        callback,
        &[HandleValue::null(), bytes, data],
    )?;
    Ok(js::value::undefined())
}

/// The rejection reaction of a `FileHandle` method a stream called, whose payload is a
/// [`HandleOp`]: call the callback with the error, and for a method with a count of bytes, 0 and
/// the buffer or buffers.
fn handle_op_rejected(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let request = cast_payload::<HandleOp>(scope, payload);
    let (callback, data, kind) = {
        let request = request.data();
        (
            request.callback.get(scope),
            request.data.get(scope),
            request.kind,
        )
    };
    let zero = scope.root_value(js::value::from_f64(0.0));
    let values = match kind {
        HandleOpKind::Sync => vec![args.get(0)],
        _ => vec![args.get(0), zero, data],
    };
    Function::call(scope, HandleValue::undefined(), callback, &values)?;
    Ok(js::value::undefined())
}

/// The `open` callback of `_construct`, whose payload is a [`StreamRequest`]: record the
/// descriptor, call the callback, and emit `open` and `ready`, or pass the error on.
fn opened(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let request = cast_payload::<StreamRequest>(scope, payload);
    let stream = request.data().stream.get(scope);
    let callback = request.data().callback.get(scope);
    let error = args.get(0);
    if js::conversion::to_boolean(error) {
        Function::call(scope, HandleValue::undefined(), callback, &[error])?;
        return Ok(js::value::undefined());
    }
    stream.set_property(scope, c"fd", args.get(1))?;
    Function::call(scope, HandleValue::undefined(), callback, EmptyArgs)?;
    let fd = stream.get_property(scope, c"fd")?;
    crate::events::emit(scope, stream, c"open", &[fd])?;
    crate::events::emit(scope, stream, c"ready", &[])?;
    Ok(js::value::undefined())
}

/// The `emit` that `_construct` installs on a stream whose `open` method was replaced, whose
/// payload is a [`StreamRequest`]: an `open` event restores the stream's `emit`, calls the
/// callback of `_construct`, and is emitted. An `error` event restores the `emit` and calls the
/// callback with the error. Other events are emitted.
fn replaced_open_emit(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let request = cast_payload::<StreamRequest>(scope, payload);
    let (callback, emit) = {
        let data = request.data();
        (data.callback.get(scope), data.emit.get(scope))
    };
    let this = scope.root_value(args.this());
    let event = args.get(0);
    let is_open = crate::support::is_str(scope, event, c"open")?;
    if is_open || crate::support::is_str(scope, event, c"error")? {
        let this_object = Object::from_jsval_throwing(scope, this, ())?;
        this_object.set_property(scope, c"emit", emit)?;
        if !is_open {
            Function::call(scope, HandleValue::undefined(), callback, &[args.get(1)])?;
            return Ok(js::value::undefined());
        }
        Function::call(scope, HandleValue::undefined(), callback, EmptyArgs)?;
    }
    let values = args.rest(0);
    Function::call(scope, this, emit, &values)?;
    Ok(js::value::undefined())
}

/// The `_construct` of both stream classes. A stream with a descriptor is constructed at once. A
/// stream whose `open` method isn't the prototypes' is opened by calling it, with an `emit` that
/// completes the construction on the `open` or `error` event it emits, as in Node.js. Otherwise
/// the stream's path is opened with `kFs.open`.
fn construct(scope: &Scope<'_>, this: Object<'_>, callback: HandleValue<'_>) -> Result<(), Thrown> {
    if this.get_property(scope, c"fd")?.is_number() {
        Function::call(scope, HandleValue::undefined(), callback, EmptyArgs)?;
        return Ok(());
    }
    let open = this.get_property(scope, c"open")?;
    let originals = [
        crate::support::shared_named_function(scope, open_read, c"deprecated", 0)?,
        crate::support::shared_named_function(scope, open_write, c"deprecated", 0)?,
    ];
    let replaced = match Object::from_raw_value(scope, *open) {
        Ok(open) => originals
            .iter()
            .all(|original| original.as_raw() != open.as_raw()),
        Err(_) => true,
    };
    if replaced {
        let request = stream_request(scope, this, callback)?;
        request
            .data()
            .emit
            .set(this.get_property(scope, c"emit")?.get());
        let emit = Function::new_callback(scope, c"", 0, replaced_open_emit, request)?;
        this.set_property(scope, c"emit", *emit)?;
        Function::call_by_name(scope, this.handle(), c"open", EmptyArgs)?;
        return Ok(());
    }
    let args = [
        this.get_property(scope, c"path")?,
        this.get_property(scope, c"flags")?,
        this.get_property(scope, c"mode")?,
    ];
    let done = Function::new_callback(
        scope,
        c"",
        2,
        opened,
        stream_request(scope, this, callback)?,
    )?;
    call_fs(scope, this, c"open", &args, done)
}

/// The `close` callback of `_destroy`, whose payload is a [`CloseRequest`]: call the callback
/// with the close error, or else the destroy error, as Node.js's `cb(er || err)` picks it.
fn closed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let request = cast_payload::<CloseRequest>(scope, payload);
    let close_error = args.get(0);
    let error = if js::conversion::to_boolean(close_error) {
        close_error
    } else {
        request.data().error.get(scope)
    };
    let callback = request.data().callback.get(scope);
    Function::call(scope, HandleValue::undefined(), callback, &[error])?;
    Ok(js::value::undefined())
}

/// The `_destroy` of both stream classes: once the read or write in progress, if there is one,
/// finished, close the `FileHandle` or descriptor, if there is one, and call `callback` with the
/// first error.
fn destroy(
    scope: &Scope<'_>,
    this: Object<'_>,
    error: HandleValue<'_>,
    callback: HandleValue<'_>,
) -> Result<(), Thrown> {
    let state = read_stream_class::try_state_of(scope, this)?;
    if let Some(state) = state.filter(|state| state.data().performing_io) {
        let request = close_request(scope, this, error, callback)?;
        state.data_mut().pending_close = Some(Heap::from(request));
        return Ok(());
    }
    close(scope, this, error, callback)
}

/// Record a read or write as in progress on `stream`, and start it with [`call_fs`]. It is in
/// progress until `done` runs, unless it fails to start.
fn start_io(
    scope: &Scope<'_>,
    stream: Object<'_>,
    name: &'static std::ffi::CStr,
    args: &[HandleValue<'_>],
    done: Function<'_>,
) -> Result<(), Thrown> {
    let state = read_stream_class::state_of(scope, stream)?;
    state.data_mut().performing_io = true;
    let started = call_fs(scope, stream, name, args, done);
    if started.is_err() {
        state.data_mut().performing_io = false;
    }
    started
}

/// Record that the read or write in progress on `stream` finished. If the stream was destroyed,
/// run the `_destroy` that waited for it, with its error, or else `io_error`, and return `true`.
fn io_done(
    scope: &Scope<'_>,
    stream: Object<'_>,
    io_error: HandleValue<'_>,
) -> Result<bool, Thrown> {
    let state = read_stream_class::state_of(scope, stream)?;
    state.data_mut().performing_io = false;
    if !stream.flag(scope, c"destroyed")? {
        return Ok(false);
    }
    let pending = state
        .data_mut()
        .pending_close
        .take()
        .map(|request| request.take(scope));
    if let Some(request) = pending {
        let (error, callback) = {
            let data = request.data();
            (data.error.get(scope), data.callback.get(scope))
        };
        let error = if js::conversion::to_boolean(error) {
            error
        } else {
            io_error
        };
        close(scope, stream, error, callback)?;
    }
    Ok(true)
}

/// Node.js's `close`: unless the descriptor of `this` is falsy, sync the file with `kFs.fsync` if
/// the stream's `flush` is truthy, and close it with [`close_fd`]. Then call `callback` with the
/// first error.
fn close(
    scope: &Scope<'_>,
    this: Object<'_>,
    error: HandleValue<'_>,
    callback: HandleValue<'_>,
) -> Result<(), Thrown> {
    let fd = this.get_property(scope, c"fd")?;
    if !js::conversion::to_boolean(fd) {
        Function::call(scope, HandleValue::undefined(), callback, &[error])?;
        return Ok(());
    }
    if js::conversion::to_boolean(this.get_property(scope, c"flush")?) {
        let request = close_request(scope, this, error, callback)?;
        let done = Function::new_callback(scope, c"", 1, flushed, request)?;
        return call_fs(scope, this, c"fsync", &[fd], done);
    }
    close_fd(scope, this, error, callback)
}

/// The `fsync` callback of [`close`], whose payload is a [`CloseRequest`]: close the descriptor,
/// and call the callback with the first error of the close, the destroy and the sync.
fn flushed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let request = cast_payload::<CloseRequest>(scope, payload);
    let (stream, error, callback) = {
        let data = request.data();
        (
            data.stream.get(scope),
            data.error.get(scope),
            data.callback.get(scope),
        )
    };
    let error = if js::conversion::to_boolean(error) {
        error
    } else {
        args.get(0)
    };
    close_fd(scope, stream, error, callback).map_err(|thrown| thrown.throw(scope))?;
    Ok(js::value::undefined())
}

/// Node.js's `_close`: close the `FileHandle` or descriptor of `this` and set its descriptor to
/// `null`. Then call `callback` with the close error, or else `error`.
fn close_fd(
    scope: &Scope<'_>,
    this: Object<'_>,
    error: HandleValue<'_>,
    callback: HandleValue<'_>,
) -> Result<(), Thrown> {
    let fd = this.get_property(scope, c"fd")?;
    let request = close_request(scope, this, error, callback)?;
    let done = Function::new_callback(scope, c"", 1, closed, request)?;
    let handle = read_stream_class::try_state_of(scope, this)?
        .and_then(|state| state.data().handle.get(scope));
    if let Some(handle) = handle {
        // As Node.js's `FileHandleOperations.close`: release the stream's reference, then close
        // the handle.
        this.set_property(scope, c"fd", HandleValue::null())?;
        handle.release(scope)?;
        let closing = handle.close(scope)?;
        closing.add_reactions(scope, Some(*done), Some(*done))?;
        return Ok(());
    }
    call_fs(scope, this, c"close", &[fd], done)?;
    this.set_property(scope, c"fd", HandleValue::null())?;
    Ok(())
}

/// The getter of `pending`: whether the stream's descriptor is `null`, as it is before the file is
/// open and once it is closed.
fn pending(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = Object::from_jsval_throwing(scope, scope.root_value(args.this()), ())?;
    let fd = this.get_property(scope, c"fd")?;
    Ok(js::value::from_bool(fd.is_null()))
}

/// Define the `pending` getter, the `autoClose` accessor of a `WriteStream` if `write`, or else of a
/// `ReadStream`, and the deprecated `open` method implemented by `open` on `prototype`.
fn define_prototype(
    scope: &Scope<'_>,
    prototype: Object<'_>,
    write: bool,
    open: js::function::Callback,
) -> Result<(), ExnThrown> {
    let getter = Function::new_callback(scope, c"pending", 0, pending, ())?;
    prototype.define_accessor(scope, c"pending", Some(*getter), None, 0)?;
    let getter = Function::new_callback(scope, c"get", 0, get_auto_close, write)?;
    let setter = Function::new_callback(scope, c"set", 1, set_auto_close, write)?;
    let permanent = js::class_spec::JSPROP_PERMANENT as u32;
    prototype.define_accessor(scope, c"autoClose", Some(*getter), Some(*setter), permanent)?;
    let attrs = js::class_spec::JSPROP_ENUMERATE as u32;
    let open = crate::support::shared_named_function(scope, open, c"deprecated", 0)?;
    prototype.define_property(scope, c"open", open, attrs)
}

/// The `read` callback of `_read`, whose payload is the stream and whose arguments are the error,
/// the count and the buffer read into: advance the position, unless it is `undefined`, and push
/// the bytes, or `null` at the end of the file, or pass the error to Node's `errorOrDestroy`. A
/// buffer whose length isn't the count is copied into a new `Buffer` of the count's size. On a
/// destroyed stream, run the `_destroy` that waited for the read instead.
fn was_read(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let stream = cast_payload::<Object>(scope, payload);
    let error = args.get(0);
    if io_done(scope, stream, error).map_err(|thrown| thrown.throw(scope))? {
        return Ok(js::value::undefined());
    }
    if js::conversion::to_boolean(error) {
        crate::stream::error_or_destroy(scope, stream, error, false)?;
        return Ok(js::value::undefined());
    }
    let count = f64::from_jsval_throwing(scope, args.get(1), ())?;
    if count.is_nan() || count <= 0.0 {
        Function::call_by_name(scope, stream.handle(), c"push", &[HandleValue::null()])?;
        return Ok(js::value::undefined());
    }
    let position = stream.get_property(scope, c"pos")?;
    if !position.is_undefined() {
        let position = f64::from_jsval_throwing(scope, position, ())? + count;
        stream.set_property(scope, c"pos", position)?;
    }
    add_transferred(scope, stream, c"bytesRead", count)?;
    let mut chunk = args.get(2);
    let view = js::ArrayBufferView::from_value(scope, chunk);
    if view.is_none_or(|view| view.byte_length() as f64 != count) {
        // As Node.js's `Buffer.allocUnsafeSlow(bytesRead)` and `buf.copy(dst, 0, 0, bytesRead)`.
        let copy = crate::buffer::new_buffer_with(scope, count as usize, |_| {})?;
        if let (Some(view), Some(target)) = (view, js::ArrayBufferView::from_object(copy)) {
            let length = view.byte_length().min(target.byte_length());
            target.copy_region_from(0, view, 0, length);
        }
        chunk = copy.to_jsval_throwing(scope)?;
    }
    Function::call_by_name(scope, stream.handle(), c"push", &[chunk])?;
    Ok(js::value::undefined())
}

#[core_runtime::jsfunction_class(
    name = "ReadStream",
    extends = "crate::stream::readable_class",
    state = "FileStreamState",
    self_construct
)]
pub mod read_stream_class {
    use super::*;

    /// <https://nodejs.org/api/fs.html#class-fsreadstream>: a stream of the file `path`, or of
    /// `options.fd`, from `options.start` through `options.end`.
    #[constructor]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        path: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let options = base_options(scope, options, Some(64.0 * 1024.0))?;
        let start = init_fields(scope, this, path, options, false)?;
        let end = options.val(scope, c"end")?;
        // As in Node.js, `Infinity` is the one end that isn't a safe integer.
        let end = if end.is_undefined() || (end.is_number() && end.to_number() == f64::INFINITY) {
            f64::INFINITY
        } else {
            validate_integer(scope, end, "end", 0.0, crate::errors::MAX_SAFE_INTEGER)?
        };
        if start.is_number() && start.to_number() > end {
            let end = crate::errors::number_to_string(end);
            return Err(NodeError::out_of_range(
                "start",
                &format!("<= \"end\" (here: {end})"),
                &crate::errors::out_of_range_received(start.to_number()),
            )
            .into());
        }
        this.set_property(scope, c"end", end)?;
        this.set_property(scope, c"pos", start)?;
        this.set_property(scope, c"bytesRead", 0.0)?;
        crate::stream::readable_class::init(scope, this, Some(options.to_jsval_throwing(scope)?))
    }

    #[method(name = "_construct")]
    pub fn construct_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::construct(scope, this, callback)
    }

    #[method(name = "_read")]
    pub fn read_impl(scope: &Scope<'_>, this: Object<'_>, size: f64) -> Result<(), Thrown> {
        let position = this.get_property(scope, c"pos")?;
        let end = this.get_property(scope, c"end")?;
        let end = f64::from_jsval_throwing(scope, end, ())?;
        let start = if position.is_undefined() {
            None
        } else {
            Some(f64::from_jsval_throwing(scope, position, ())?)
        };
        let limit = match start {
            None => {
                let bytes_read = this.get_property(scope, c"bytesRead")?;
                end - f64::from_jsval_throwing(scope, bytes_read, ())? + 1.0
            }
            Some(start) => end - start + 1.0,
        };
        // The size is `NaN` if `limit` is, as `Math.min` computes it.
        let size = if limit.is_nan() {
            limit
        } else {
            size.min(limit)
        };
        if size <= 0.0 {
            Function::call_by_name(scope, this.handle(), c"push", &[HandleValue::null()])?;
            return Ok(());
        }
        // Node.js allocates the buffer for the read here, which fails for a size of `NaN`.
        if size.is_nan() {
            let range = ">= 0 && <= 9007199254740991";
            return Err(NodeError::out_of_range("size", range, "NaN").into());
        }
        // `kFs.read(this.fd, buf, 0, n, this.pos, cb)`, as Node.js's `_read` calls it.
        let buffer = crate::buffer::new_buffer_with(scope, size as usize, |_| {})?;
        let args = [
            this.get_property(scope, c"fd")?,
            buffer.to_jsval_throwing(scope)?,
            scope.root_value(js::value::from_f64(0.0)),
            scope.root_value(js::value::from_f64(size)),
            position,
        ];
        let done = Function::new_callback(scope, c"", 3, was_read, this)?;
        super::start_io(scope, this, c"read", &args, done)
    }

    #[method(name = "_destroy")]
    pub fn destroy_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        error: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::destroy(scope, this, error, callback)
    }

    /// <https://nodejs.org/api/fs.html#readstreamclosecallback>
    pub fn close(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        if let Some(callback) = callback.filter(|callback| js::function::is_callable(*callback)) {
            crate::stream::end_of_stream(scope, this.to_jsval_throwing(scope)?, None, callback)
                .map_err(|thrown| thrown.throw(scope))?;
        }
        Function::call_by_name(scope, this.handle(), c"destroy", js::function::EmptyArgs)?;
        Ok(())
    }

    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        super::define_prototype(scope, proto, false, super::open_read)
    }
}

/// Start the next write of `request` with `data`, as Node.js's `writeAll` and `writevAll` do:
/// `kFs.write(fd, data, 0, size, position, cb)`, or `kFs.writev(fd, data, stream.pos, cb)` for
/// the writes of `_writev`.
fn write_next(
    scope: &Scope<'_>,
    request: WriteRequest<'_>,
    data: HandleValue<'_>,
) -> Result<(), Thrown> {
    let (stream, size, position, vector) = {
        let data = request.data();
        (
            data.stream.get(scope),
            data.size,
            data.position.get(scope),
            data.vector,
        )
    };
    let fd = stream.get_property(scope, c"fd")?;
    let done = Function::new_callback(scope, c"", 3, written, request)?;
    if vector {
        let position = stream.get_property(scope, c"pos")?;
        return start_io(scope, stream, c"writev", &[fd, data, position], done);
    }
    let args = [
        fd,
        data,
        scope.root_value(js::value::from_f64(0.0)),
        scope.root_value(js::value::from_f64(size)),
        position,
    ];
    start_io(scope, stream, c"write", &args, done)
}

/// The callback of a write of `_write` or `_writev`, whose payload is a [`WriteRequest`] and whose
/// arguments are the error, the count of bytes written and the data, as Node.js's `writeAll` and
/// `writevAll` handle it: `EAGAIN` counts as a write of no bytes. Count the bytes written and
/// write the rest, or finish the `_write` or `_writev` with the error, with
/// `ERR_STREAM_DESTROYED` if the stream was destroyed, or with `ERR_SYSTEM_ERROR` after more than
/// five writes in a row that wrote no bytes.
fn written(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let request = cast_payload::<WriteRequest>(scope, payload);
    let run = || -> Result<(), Thrown> {
        let stream = request.data().stream.get(scope);
        let vector = request.data().vector;
        let mut error = args.get(0);
        let mut count = args.get(1);
        if let Ok(object) = Object::from_raw_value(scope, *error) {
            if crate::support::is_str(scope, object.get_property(scope, c"code")?, c"EAGAIN")? {
                error = HandleValue::null();
                count = scope.root_value(js::value::from_f64(0.0));
            }
        }
        let syscall = if vector { "writev" } else { "write" };
        if stream.flag(scope, c"destroyed")? || js::conversion::to_boolean(error) {
            if !js::conversion::to_boolean(error) {
                error = crate::stream::stream_destroyed(syscall).to_value(scope)?;
            }
            return write_done(scope, request, error);
        }
        let count = f64::from_jsval_throwing(scope, count, ())?;
        add_transferred(scope, stream, c"bytesWritten", count)?;
        let (retries, size) = {
            let mut data = request.data_mut();
            data.retries = if count != 0.0 && !count.is_nan() {
                0
            } else {
                data.retries.saturating_add(1)
            };
            data.size -= count;
            (data.retries, data.size)
        };
        // `pos += bytesWritten`, where a position that isn't a number gives `NaN`.
        let position = request.data().position.get(scope);
        let position = match position.is_number() {
            true => position.to_number() + count,
            false => f64::NAN,
        };
        request.data().position.set(js::value::from_f64(position));
        if retries > 5 {
            let message = "A system error occurred: undefined returned undefined (undefined)";
            let error =
                crate::errors::system_error(scope, "ERR_SYSTEM_ERROR", message.into(), |_| Ok(()))?;
            return write_done(scope, request, error);
        }
        if size == 0.0 || size.is_nan() {
            return write_done(scope, request, HandleValue::undefined());
        }
        let count = scope.root_value(js::value::from_f64(count));
        let rest = if vector {
            // `[Buffer.concat(buffers).slice(bytesWritten)]`
            let joined = crate::buffer::buffer::concat(scope, args.get(2), None)?;
            let rest = Function::call_by_name(scope, joined.handle(), c"slice", &[count])?;
            js::Array::with_contents(scope, &[rest])?.to_jsval_throwing(scope)?
        } else {
            let buffer = Object::from_jsval_throwing(scope, args.get(2), ())?;
            Function::call_by_name(scope, buffer.handle(), c"slice", &[count])?
        };
        write_next(scope, request, rest)
    };
    run().map_err(|thrown| thrown.throw(scope))?;
    Ok(js::value::undefined())
}

/// Finish the `_write` or `_writev` of `request`: call its callback with `error`, and on a
/// destroyed stream, run the `_destroy` that waited for the write.
fn write_done(
    scope: &Scope<'_>,
    request: WriteRequest<'_>,
    error: HandleValue<'_>,
) -> Result<(), Thrown> {
    let (stream, callback) = {
        let data = request.data();
        (data.stream.get(scope), data.callback.get(scope))
    };
    let state = read_stream_class::state_of(scope, stream)?;
    if stream.flag(scope, c"destroyed")? {
        Function::call(scope, HandleValue::undefined(), callback, &[error])?;
        io_done(scope, stream, error)?;
        return Ok(());
    }
    state.data_mut().performing_io = false;
    Function::call(scope, HandleValue::undefined(), callback, &[error])?;
    Ok(())
}

/// Start the writes of `data`, of `size` bytes, for `_write` or `_writev` if `vector`, which call
/// `callback` once they finished, and advance the position, unless it is `undefined`, by `size`.
fn start_write(
    scope: &Scope<'_>,
    stream: Object<'_>,
    data: HandleValue<'_>,
    size: f64,
    vector: bool,
    callback: HandleValue<'_>,
) -> Result<(), Thrown> {
    let position = stream.get_property(scope, c"pos")?;
    let request =
        js::class::create_instance_with::<WriteRequestImpl>(scope, |_| WriteRequestImpl {
            stream: Heap::from(stream),
            callback: Heap::from(callback.get()),
            size,
            position: Heap::from(position.get()),
            retries: 0,
            vector,
        })?;
    write_next(scope, request, data)?;
    if position.is_number() {
        stream.set_property(scope, c"pos", position.to_number() + size)?;
    }
    Ok(())
}

#[core_runtime::jsfunction_class(
    name = "WriteStream",
    extends = "crate::stream::writable_class",
    state = "FileStreamState",
    self_construct
)]
pub mod write_stream_class {
    use super::*;

    /// <https://nodejs.org/api/fs.html#class-fswritestream>: a stream to the file `path`, or to
    /// `options.fd`, from `options.start`.
    #[constructor]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        path: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let options = base_options(scope, options, None)?;
        options.set_property(scope, c"decodeStrings", true)?;
        let start = init_fields(scope, this, path, options, true)?;
        this.set_property(scope, c"pos", start)?;
        this.set_property(scope, c"bytesWritten", 0.0)?;
        crate::stream::writable_class::init(scope, this, Some(options.to_jsval_throwing(scope)?))?;
        let encoding = options.val(scope, c"encoding")?;
        if js::conversion::to_boolean(encoding) {
            Function::call_by_name(scope, this.handle(), c"setDefaultEncoding", &[encoding])?;
        }
        Ok(())
    }

    #[method(name = "_construct")]
    pub fn construct_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::construct(scope, this, callback)
    }

    #[method(name = "_write")]
    pub fn write_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        chunk: HandleValue<'_>,
        _encoding: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::start_write(
            scope,
            this,
            chunk,
            super::chunk_length(scope, chunk),
            false,
            callback,
        )
    }

    #[method(name = "_writev")]
    pub fn writev_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        data: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let mut size = 0.0;
        let mut chunks = Vec::new();
        for entry in crate::support::array_elements(scope, data)?.unwrap_or_default() {
            let entry = Object::from_jsval_throwing(scope, entry, ())?;
            let chunk = entry.get_property(scope, c"chunk")?;
            size += super::chunk_length(scope, chunk);
            chunks.push(chunk);
        }
        let chunks = js::Array::with_contents(scope, &chunks)?.to_jsval_throwing(scope)?;
        super::start_write(scope, this, chunks, size, true, callback)
    }

    #[method(name = "_destroy")]
    pub fn destroy_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        error: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::destroy(scope, this, error, callback)
    }

    /// <https://nodejs.org/api/fs.html#writestreamclosecallback>: end the stream, and call
    /// `callback` once it closed.
    pub fn close(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<(), ExnThrown> {
        if let Some(callback) = callback.filter(|callback| js::function::is_callable(*callback)) {
            if this.flag(scope, c"closed")? {
                crate::support::next_tick_call(scope, callback, &[])?;
                return Ok(());
            }
            Function::call_by_name(
                scope,
                this.handle(),
                c"on",
                &[js::class::get_or_init_atom(scope, c"close")?, callback],
            )?;
        }
        let auto_close = crate::stream::writable_auto_destroy(scope, this)?.unwrap_or(true);
        if !auto_close {
            let destroy = this.val(scope, c"destroy")?;
            Function::call_by_name(
                scope,
                this.handle(),
                c"on",
                &[js::class::get_or_init_atom(scope, c"finish")?, destroy],
            )?;
        }
        Function::call_by_name(scope, this.handle(), c"end", js::function::EmptyArgs)?;
        Ok(())
    }

    #[setup]
    pub fn setup(scope: &Scope<'_>, _ctor: Object<'_>, proto: Object<'_>) -> Result<(), ExnThrown> {
        super::define_prototype(scope, proto, true, super::open_write)?;
        // As in Node.js, `destroySoon` is the `end` function.
        let end = proto.get_property(scope, c"end")?;
        let attrs = js::class_spec::JSPROP_ENUMERATE as u32;
        proto.define_property(scope, c"destroySoon", end, attrs)
    }
}

/// The byte length of `chunk`, a `Buffer` that a `WriteStream` writes, or 0 for other values.
fn chunk_length(scope: &Scope<'_>, chunk: HandleValue<'_>) -> f64 {
    js::ArrayBufferView::from_value(scope, chunk).map_or(0.0, |view| view.byte_length() as f64)
}

/// A new stream of `class` for the `FileHandle` `handle`, with `options`. The stream closes the
/// handle.
pub(super) fn with_fd_stream<'s>(
    scope: &'s Scope<'_>,
    class: Object<'s>,
    handle: Object<'_>,
    options: Option<HandleValue<'_>>,
) -> Result<Object<'s>, ExnThrown> {
    // `{ ...options, fd: handle }`.
    let copy = Object::new_plain(scope)?;
    if let Some(options) = options.and_then(|options| Object::from_raw_value(scope, *options).ok())
    {
        copy.assign(scope, options)?;
    }
    copy.set_property(scope, c"fd", handle)?;
    Function::construct(
        scope,
        class,
        &[HandleValue::undefined(), copy.to_jsval_throwing(scope)?],
    )
}
