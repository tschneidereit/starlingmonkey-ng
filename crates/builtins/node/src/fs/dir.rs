// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `fs.Dir`, which `fs.opendir`, `fs.opendirSync` and `fsPromises.opendir` create, following
//! Node.js v24's `lib/internal/fs/dir.js`. See <https://nodejs.org/api/fs.html#class-fsdir>.
//!
//! `opendir` lists the directory, and a `Dir` keeps the entries it hasn't read yet, which take the
//! place of Node's directory handle. As in Node.js, a `Dir` takes them in batches of `bufferSize`
//! entries, and its `read()` takes a batch asynchronously. With `recursive`, reading a
//! subdirectory's entry lists the subdirectory. Node.js opens it synchronously. Here, `read()` and
//! the async iterator list it asynchronously on WASI, where synchronous host I/O can be refused.

use std::collections::VecDeque;

use js::conversion::ToJSVal;
use js::error::{ExnThrown, ThrowException};
use js::function::{cast_payload, CallbackArgs};
use js::gc::handle::{Heap, RootedHeap};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};
use platform::fs::FileKind;

use super::{run_callback, Entry, Output, Prepared, Variant};
use crate::buffer::Encoding;
use crate::errors::{validate_function, ErrorKind, NodeError, Thrown};

/// The entries of a directory that a `Dir` hasn't read yet.
type Entries = VecDeque<Entry>;

/// `ERR_DIR_CLOSED`.
fn dir_closed() -> NodeError {
    NodeError::new(
        ErrorKind::Error,
        "ERR_DIR_CLOSED",
        "Directory handle was closed",
    )
}

/// `ERR_DIR_CONCURRENT_OPERATION`.
fn concurrent_operation() -> NodeError {
    NodeError::new(
        ErrorKind::Error,
        "ERR_DIR_CONCURRENT_OPERATION",
        "Cannot do synchronous work on directory handle with concurrent asynchronous operations",
    )
}

/// A `read` or `close` called while a read of the directory runs, which runs once the read
/// finished: its callback, and for a `read`, whether it calls back in a tick.
#[js::must_root]
#[derive(core_runtime::Traceable)]
pub(super) struct QueuedOp {
    callback: Heap<Value>,
    #[no_trace]
    read: Option<bool>,
}

/// A `Dir`: an open directory. See <https://nodejs.org/api/fs.html#class-fsdir>.
#[core_runtime::jsclass(name = "Dir", hidden, invalid_this = "crate::errors::invalid_this")]
pub struct Dir {
    #[no_trace]
    path: String,
    #[no_trace]
    encoding: Option<Encoding>,
    #[no_trace]
    buffer_size: usize,
    #[no_trace]
    recursive: bool,
    #[no_trace]
    closed: bool,
    /// The entries of the directory that haven't been taken in a batch yet.
    #[no_trace]
    handle: Entries,
    /// Node's `#handlerQueue`: the entries of the subdirectories of a recursive `Dir` that haven't
    /// been taken in a batch yet.
    #[no_trace]
    handlers: VecDeque<Entries>,
    /// Node's `#bufferedEntries`: the entries taken in batches that haven't been read yet.
    #[no_trace]
    buffered: Entries,
    /// Node's `#operationQueue`: `None` unless a read of the directory runs, and otherwise the
    /// calls that wait for it.
    queue: Option<Vec<QueuedOp>>,
}

#[core_runtime::jsmethods(node_args)]
impl Dir {
    /// Node.js's constructor takes a directory handle, which JavaScript can't create. Without
    /// one, it throws `ERR_MISSING_ARGS`, and so does this constructor for every argument.
    #[constructor]
    pub fn new(&self, _scope: &Scope<'_>) -> Result<(), Thrown> {
        Err(NodeError::missing_args(&["handle"]).into())
    }

    /// <https://nodejs.org/api/fs.html#dirpath>
    #[getter]
    pub fn path(&self) -> String {
        self.data().path.clone()
    }

    /// <https://nodejs.org/api/fs.html#dirread>: without arguments, a promise for the next
    /// entry, and otherwise a call of the callback with it.
    #[method]
    pub fn read<'r>(
        &self,
        scope: &'r Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<HandleValue<'r>, Thrown> {
        match args.first() {
            None => Ok(read_promise(scope, *self)?.to_jsval_throwing(scope)?),
            Some(callback) => read_impl(scope, *self, true, *callback),
        }
    }

    /// <https://nodejs.org/api/fs.html#dirreadsync>: the next entry, or `null` once every entry
    /// was read.
    #[method]
    pub fn read_sync<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, Thrown> {
        {
            let data = self.data();
            if data.closed {
                return Err(dir_closed().into());
            }
            if data.queue.is_some() {
                return Err(concurrent_operation().into());
            }
        }
        if !process_handler_queue(self) && !take_batch(self) {
            return Ok(HandleValue::null());
        }
        shift_dirent(scope, *self)
    }

    /// <https://nodejs.org/api/fs.html#dirclose>: without a callback, a promise.
    #[method(length = 1)]
    pub fn close<'r>(
        &self,
        scope: &'r Scope<'_>,
        callback: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'r>, Thrown> {
        close_impl(scope, *self, callback.unwrap_or(HandleValue::undefined()))
    }

    /// <https://nodejs.org/api/fs.html#dirclosesync>
    #[method]
    pub fn close_sync(&self) -> Result<(), Thrown> {
        let mut data = self.data_mut();
        if data.closed {
            return Err(dir_closed().into());
        }
        if data.queue.is_some() {
            return Err(concurrent_operation().into());
        }
        mark_closed(&mut data);
        Ok(())
    }

    /// <https://nodejs.org/api/fs.html#direntries>: an async iterator of the entries, which
    /// closes the `Dir` once it ends. `Dir.prototype[Symbol.asyncIterator]` is this method.
    #[method]
    pub fn entries<'r>(&self, scope: &'r Scope<'_>) -> Result<Object<'r>, ExnThrown> {
        let state =
            js::class::create_instance_with::<DirIteratorImpl>(scope, |_| DirIteratorImpl {
                dir: Heap::from(*self),
                started: false,
                done: false,
            })?;
        let iterator =
            Object::new_plain_with_proto(scope, js::class::get_async_iterator_prototype(scope)?)?;
        for (name, body) in [
            (c"next", iterator_next as js::function::Callback),
            (c"return", iterator_return),
            (c"throw", iterator_throw),
        ] {
            let function = Function::new_callback(scope, name, 1, body, state)?;
            iterator.set_property(scope, name, *function)?;
        }
        Ok(iterator)
    }
}

/// Mark `data` closed, and drop the entries it hasn't read.
fn mark_closed(data: &mut DirImpl) {
    data.closed = true;
    data.handle.clear();
    data.handlers.clear();
    data.buffered.clear();
}

/// A new `Dir` of the directory `path` with the entries `entries`, with Node.js's options: the
/// names in `encoding`, batches of `buffer_size` entries, which must be an integer from 1 to
/// 2^32 - 1 if given, and with `recursive`, the entries of the subdirectories.
pub(super) fn new_dir<'s>(
    scope: &'s Scope<'_>,
    path: String,
    encoding: Option<Encoding>,
    buffer_size: Option<HandleValue<'_>>,
    recursive: bool,
    entries: Vec<Entry>,
) -> Result<Dir<'s>, Thrown> {
    let buffer_size = match buffer_size {
        None => 32,
        Some(size) => {
            crate::errors::validate_integer(scope, size, "options.bufferSize", 1.0, 4294967295.0)?
                as usize
        }
    };
    let dir = js::class::create_instance_with::<DirImpl>(scope, |_| DirImpl {
        path,
        encoding,
        buffer_size,
        recursive,
        closed: false,
        handle: entries.into(),
        handlers: VecDeque::new(),
        buffered: VecDeque::new(),
        queue: None,
    })?;
    Ok(dir)
}

/// Node's `#processHandlerQueue`: take batches from the subdirectories, in turn, until an entry
/// was taken or every subdirectory is read. Returns whether entries are buffered.
fn process_handler_queue(dir: &Dir<'_>) -> bool {
    let mut data = dir.data_mut();
    let size = data.buffer_size;
    while let Some(mut handler) = data.handlers.pop_front() {
        if !handler.is_empty() {
            let count = size.min(handler.len());
            data.buffered.extend(handler.drain(..count));
            data.handlers.push_back(handler);
        }
        if !data.buffered.is_empty() {
            break;
        }
    }
    !data.buffered.is_empty()
}

/// Take the next batch of the directory's own entries into the buffered entries. Returns `false`
/// if every entry was taken, where Node's handle reads `null`.
fn take_batch(dir: &Dir<'_>) -> bool {
    let mut data = dir.data_mut();
    let count = data.buffer_size.min(data.handle.len());
    let batch: Vec<Entry> = data.handle.drain(..count).collect();
    data.buffered.extend(batch);
    count > 0
}

/// The path of the directory to list when the first buffered entry is read: that of the entry, if it
/// is a directory and `dir` is recursive.
fn directory_to_list(dir: &Dir<'_>) -> Option<String> {
    let data = dir.data();
    let entry = data.buffered.front()?;
    (data.recursive && entry.kind == FileKind::Directory)
        .then(|| crate::path::normalize_path(&format!("{}/{}", entry.parent, entry.name)))
}

/// The operation that lists the directory `path` for the recursive `dir`.
fn list_directory(dir: Dir<'_>, path: String) -> Prepared {
    let dir = RootedHeap::<DirImpl>::new(dir);
    let is_embedded = super::embedded::locate(&path, true, "opendir").is_some();
    let run = async move {
        let entries = super::ops::list_tree(&path, false, true, true, "opendir").await?;
        Ok(Output::Entries(entries))
    };
    Prepared::custom_future(run, move |scope, output, _| {
        if let Output::Entries(entries) = output {
            let dir = dir.get(scope);
            let mut data = dir.data_mut();
            if !data.closed {
                data.handlers.push_back(entries.into());
            }
        }
        Ok(Vec::new())
    })
    .allowed_if(is_embedded)
}

/// Read the first buffered entry as a `Dirent`. For a recursive `Dir`, an entry of a directory
/// lists the directory, as Node's `readSyncRecursive` opens it, which blocks.
fn shift_dirent<'s>(scope: &'s Scope<'_>, dir: Dir<'_>) -> Result<HandleValue<'s>, Thrown> {
    let directory = directory_to_list(&dir);
    let dirent = take_dirent(scope, dir)?;
    if let Some(path) = directory {
        super::run_sync(scope, "opendir", list_directory(dir, path))?;
    }
    Ok(dirent)
}

/// Take the first buffered entry as a `Dirent`.
fn take_dirent<'s>(scope: &'s Scope<'_>, dir: Dir<'_>) -> Result<HandleValue<'s>, Thrown> {
    let (entry, encoding) = {
        let mut data = dir.data_mut();
        let entry = data.buffered.pop_front().expect("an entry is buffered");
        (entry, data.encoding)
    };
    let parent = js::JSString::from_str(scope, &entry.parent)?.to_jsval_throwing(scope)?;
    Ok(super::classes::dirent_value(
        scope, &entry, parent, encoding,
    )?)
}

/// The operation that takes the place of a read or close of Node's directory handle: it does
/// nothing, and finishes asynchronously without values.
fn later() -> Prepared {
    fn finish<'s>(_: &'s Scope<'_>, _: Output, _: Variant) -> Result<Vec<HandleValue<'s>>, Thrown> {
        Ok(Vec::new())
    }
    Prepared::custom_future(async { Ok(Output::Unit) }, finish)
}

/// The payload of the callback of a `Dir`'s read of the directory: the `Dir` and the callback of
/// the `read` call.
#[core_runtime::jsclass(hidden)]
pub(super) struct DirRead {
    dir: Heap<DirImpl>,
    callback: Heap<Value>,
}

#[core_runtime::jsmethods]
impl DirRead {}

/// Node's `#readImpl`: call `callback` with the next entry, or `null` once every entry was read.
/// A buffered entry is passed in a tick if `maybe_sync`, and at once otherwise. Without buffered
/// entries, the next batch is taken asynchronously. On WASI, the directory that a buffered entry of a
/// recursive `Dir` names is listed asynchronously too. The `read` and `close` calls made meanwhile
/// wait for either. Without a callback, returns a promise for the entry.
fn read_impl<'s>(
    scope: &'s Scope<'_>,
    dir: Dir<'_>,
    maybe_sync: bool,
    callback: HandleValue<'_>,
) -> Result<HandleValue<'s>, Thrown> {
    if dir.data().closed {
        return Err(dir_closed().into());
    }
    if callback.is_undefined() {
        return Ok(read_promise(scope, dir)?.to_jsval_throwing(scope)?);
    }
    validate_function(scope, callback, "callback")?;
    if let Some(queue) = dir.data_mut().queue.as_mut() {
        queue.push(QueuedOp {
            callback: Heap::from(callback.get()),
            read: Some(maybe_sync),
        });
        return Ok(HandleValue::undefined());
    }
    let buffered = process_handler_queue(&dir);
    if buffered && start_listing(scope, dir, callback)? {
        dir.data_mut().queue = Some(Vec::new());
        return Ok(HandleValue::undefined());
    }
    if buffered {
        match shift_dirent(scope, dir) {
            Ok(dirent) if maybe_sync => {
                crate::support::next_tick_call(scope, callback, &[HandleValue::null(), dirent])?
            }
            Ok(dirent) => {
                Function::call(
                    scope,
                    HandleValue::undefined(),
                    callback,
                    &[HandleValue::null(), dirent],
                )?;
            }
            Err(thrown) => {
                thrown.throw(scope);
                let error = js::exception::take_pending_or_undefined(scope);
                Function::call(scope, HandleValue::undefined(), callback, &[error])?;
            }
        }
        return Ok(HandleValue::undefined());
    }
    dir.data_mut().queue = Some(Vec::new());
    start_read(scope, dir, callback, later(), was_read)?;
    Ok(HandleValue::undefined())
}

/// Start `operation`, which reads for a `read` call of `dir` with `callback`, and call `done` with a
/// [`DirRead`] payload once it finished.
fn start_read(
    scope: &Scope<'_>,
    dir: Dir<'_>,
    callback: HandleValue<'_>,
    operation: Prepared,
    done: js::function::Callback,
) -> Result<(), Thrown> {
    let request = js::class::create_instance_with::<DirReadImpl>(scope, |_| DirReadImpl {
        dir: Heap::from(dir),
        callback: Heap::from(callback.get()),
    })?;
    let done = Function::new_callback(scope, c"", 1, done, request)?;
    let done = done.to_jsval_throwing(scope)?;
    run_callback(scope, "opendir", operation, done, true)
}

/// On WASI, start listing the directory that the first buffered entry of `dir` names, if `dir` is
/// recursive, for a `read` call with `callback`. Returns whether it was started, which it never is
/// natively, where [`shift_dirent`] lists the directory.
fn start_listing(
    scope: &Scope<'_>,
    dir: Dir<'_>,
    callback: HandleValue<'_>,
) -> Result<bool, Thrown> {
    let path = match cfg!(target_arch = "wasm32") {
        true => directory_to_list(&dir),
        false => None,
    };
    let Some(path) = path else {
        return Ok(false);
    };
    start_read(scope, dir, callback, list_directory(dir, path), was_listed)?;
    Ok(true)
}

/// The callback of [`start_listing`]'s operation, whose payload is a [`DirRead`] and whose first
/// argument is the operation's error or `null`: run the calls that waited for the listing in a tick,
/// and call the callback of the `read` call with the error or the entry. A failed listing drops the
/// entry, as in Node.js.
fn was_listed(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let request = cast_payload::<DirRead>(scope, payload);
    let (dir, callback) = {
        let data = request.data();
        (data.dir.get(scope), data.callback.get(scope))
    };
    js::jobs::queue_native_tick(scope, run_queue, dir, &[])?;
    let dirent = take_dirent(scope, dir).map_err(|thrown| thrown.throw(scope))?;
    let error = args.get(0);
    let args = match error.is_null_or_undefined() {
        true => vec![HandleValue::null(), dirent],
        false => vec![error],
    };
    Function::call(scope, HandleValue::undefined(), callback, &args)?;
    Ok(js::value::undefined())
}

/// The callback of a `Dir`'s read of the directory, whose payload is a [`DirRead`]: run the calls
/// that waited for the read in a tick, take the next batch, and call the callback of the `read`
/// call with the first entry of the batch, or with `null` if there is none. If [`start_listing`]
/// starts listing a directory for that entry, both happen once it is listed.
fn was_read(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let request = cast_payload::<DirRead>(scope, payload);
    let (dir, callback) = {
        let data = request.data();
        (data.dir.get(scope), data.callback.get(scope))
    };
    let taken = take_batch(&dir);
    if taken && start_listing(scope, dir, callback).map_err(|thrown| thrown.throw(scope))? {
        return Ok(js::value::undefined());
    }
    js::jobs::queue_native_tick(scope, run_queue, dir, &[])?;
    let args = if taken {
        match shift_dirent(scope, dir) {
            Ok(dirent) => vec![HandleValue::null(), dirent],
            Err(thrown) => {
                thrown.throw(scope);
                vec![js::exception::take_pending_or_undefined(scope)]
            }
        }
    } else {
        vec![HandleValue::null(), HandleValue::null()]
    };
    Function::call(scope, HandleValue::undefined(), callback, &args)?;
    Ok(js::value::undefined())
}

/// The tick after a `Dir`'s read of the directory finished, whose payload is the `Dir`: run the
/// calls that waited for the read, in order.
fn run_queue(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let dir = cast_payload::<Dir>(scope, payload);
    let calls: Vec<(HandleValue<'_>, Option<bool>)> = {
        let mut data = dir.data_mut();
        data.queue
            .take()
            .unwrap_or_default()
            .iter()
            .map(|call| (call.callback.get(scope), call.read))
            .collect()
    };
    for (callback, read) in calls {
        let result = match read {
            Some(maybe_sync) => read_impl(scope, dir, maybe_sync, callback),
            None => close_impl(scope, dir, callback),
        };
        result.map_err(|thrown| thrown.throw(scope))?;
    }
    Ok(js::value::undefined())
}

/// Node's `close`: close the `Dir`, and call `callback` once it is closed, or with
/// `ERR_DIR_CLOSED` in a tick if it was closed. A close called while a read of the directory runs
/// waits for it. Without a callback, returns a promise, which is rejected with `ERR_DIR_CLOSED` if
/// the `Dir` was closed.
fn close_impl<'s>(
    scope: &'s Scope<'_>,
    dir: Dir<'_>,
    callback: HandleValue<'_>,
) -> Result<HandleValue<'s>, Thrown> {
    if callback.is_undefined() {
        let promise = if dir.data().closed {
            js::Promise::new_rejected_with_error(scope, dir_closed().to_value(scope)?)?
        } else {
            close_promise(scope, dir)?
        };
        return Ok(promise.to_jsval_throwing(scope)?);
    }
    validate_function(scope, callback, "callback")?;
    if dir.data().closed {
        let error = dir_closed().to_value(scope)?;
        crate::support::next_tick_call(scope, callback, &[error])?;
        return Ok(HandleValue::undefined());
    }
    if let Some(queue) = dir.data_mut().queue.as_mut() {
        queue.push(QueuedOp {
            callback: Heap::from(callback.get()),
            read: None,
        });
        return Ok(HandleValue::undefined());
    }
    mark_closed(&mut dir.data_mut());
    run_callback(scope, "opendir", later(), callback, true)?;
    Ok(HandleValue::undefined())
}

/// A promise for the next entry of `dir`, as Node's `#readPromisified` makes it.
fn read_promise<'s>(scope: &'s Scope<'_>, dir: Dir<'_>) -> Result<js::Promise<'s>, ExnThrown> {
    let promise = js::Promise::new_pending(scope)?;
    let settle = Function::new_callback(scope, c"", 2, crate::support::settle_promise, *promise)?;
    if let Err(thrown) = read_impl(scope, dir, false, settle.to_jsval_throwing(scope)?) {
        thrown.throw(scope);
        promise.reject_with_pending(scope)?;
    }
    Ok(promise)
}

/// A promise that `dir` was closed, as Node's `#closePromisified` makes it.
fn close_promise<'s>(scope: &'s Scope<'_>, dir: Dir<'_>) -> Result<js::Promise<'s>, ExnThrown> {
    let promise = js::Promise::new_pending(scope)?;
    let settle = Function::new_callback(scope, c"", 2, crate::support::settle_promise, *promise)?;
    if let Err(thrown) = close_impl(scope, dir, settle.to_jsval_throwing(scope)?) {
        thrown.throw(scope);
        promise.reject_with_pending(scope)?;
    }
    Ok(promise)
}

/// The state of the iterator `Dir.prototype.entries()` returns, which follows Node's async
/// generator: the `Dir`, whether `next()` was called, and whether the iterator is done.
#[core_runtime::jsclass(hidden)]
pub(super) struct DirIterator {
    dir: Heap<DirImpl>,
    #[no_trace]
    started: bool,
    #[no_trace]
    done: bool,
}

#[core_runtime::jsmethods]
impl DirIterator {}

/// The `next()` of an entries iterator, whose payload is its [`DirIterator`]: a promise for the
/// next entry, or for the end once the `Dir` was read and closed.
fn iterator_next(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<DirIterator>(scope, payload);
    let (dir, done) = {
        let mut data = state.data_mut();
        data.started = true;
        (data.dir.get(scope), data.done)
    };
    if done {
        let result = js::iteration::create_iter_result(scope, HandleValue::undefined(), true)?;
        return js::Promise::new_resolved_with_value(scope, result)?.to_jsval_raw_throwing(scope);
    }
    let on_entry = Function::new_callback(scope, c"", 1, iterator_entry, state)?;
    let on_error = Function::new_callback(scope, c"", 1, iterator_error, state)?;
    read_promise(scope, dir)?
        .then(scope, Some(*on_entry), Some(*on_error))?
        .to_jsval_raw_throwing(scope)
}

/// The reaction to an entry an entries iterator read, whose payload is its [`DirIterator`]: the
/// entry's iterator result, or for `null`, a promise that ends the iterator once the `Dir` is
/// closed.
fn iterator_entry(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<DirIterator>(scope, payload);
    let entry = args.get(0);
    if !entry.is_null() {
        return js::iteration::create_iter_result(scope, entry, false)?
            .to_jsval_raw_throwing(scope);
    }
    finish_iterator(scope, state, HandleValue::undefined(), None)
}

/// The reaction to an error of an entries iterator's read, whose payload is its [`DirIterator`]:
/// a promise that is rejected with the error once the `Dir` is closed.
fn iterator_error(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<DirIterator>(scope, payload);
    finish_iterator(scope, state, HandleValue::undefined(), Some(args.get(0)))
}

/// The `return(value)` of an entries iterator, whose payload is its [`DirIterator`]. An iterator
/// that started and isn't done closes the `Dir` first, as the generator's `finally` does.
fn iterator_return(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<DirIterator>(scope, payload);
    finish_iterator(scope, state, args.get(0), None)
}

/// The `throw(error)` of an entries iterator, whose payload is its [`DirIterator`]. An iterator
/// that started and isn't done closes the `Dir` first, as the generator's `finally` does.
fn iterator_throw(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let state = cast_payload::<DirIterator>(scope, payload);
    finish_iterator(scope, state, HandleValue::undefined(), Some(args.get(0)))
}

/// End the iterator of `state`: a promise for the iterator result of `value` that is done, or
/// rejected with `error` if given. An iterator that started and wasn't done closes its `Dir` first,
/// and the promise is rejected with the close error, if there is one.
fn finish_iterator(
    scope: &Scope<'_>,
    state: DirIterator<'_>,
    value: HandleValue<'_>,
    error: Option<HandleValue<'_>>,
) -> Result<Value, ExnThrown> {
    let (dir, closes) = {
        let mut data = state.data_mut();
        let closes = data.started && !data.done;
        data.done = true;
        (data.dir.get(scope), closes)
    };
    let settle = match error {
        Some(error) => Function::new_callback(scope, c"", 0, rethrow, error)?,
        None => {
            let result = js::iteration::create_iter_result(scope, value, true)?;
            Function::new_callback(scope, c"", 0, return_payload, result)?
        }
    };
    let closed = if closes {
        close_promise(scope, dir)?
    } else {
        js::Promise::new_resolved_with_value(scope, HandleValue::undefined())?
    };
    closed
        .then(scope, Some(*settle), None)?
        .to_jsval_raw_throwing(scope)
}

/// A reaction whose payload is its result.
fn return_payload(
    _scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    Ok(payload.get())
}

/// A reaction that throws its payload.
fn rethrow(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    Err(js::exception::throw_value(scope, payload))
}

/// `Dir.prototype[Symbol.dispose]()`: close the `Dir` synchronously unless it is closed.
fn dispose(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = crate::support::this_object(scope, &args)?;
    let dir = this
        .cast::<Dir>()
        .map_err(|_| crate::errors::invalid_this(scope, "Dir"))?;
    if !dir.data().closed {
        dir.close_sync().map_err(|thrown| thrown.throw(scope))?;
    }
    Ok(js::value::undefined())
}

/// `Dir.prototype[Symbol.asyncDispose]()`: a promise that the `Dir` was closed unless it was.
fn async_dispose(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let this = crate::support::this_object(scope, &args)?;
    let dir = this
        .cast::<Dir>()
        .map_err(|_| crate::errors::invalid_this(scope, "Dir"))?;
    let promise = if dir.data().closed {
        js::Promise::new_resolved_with_value(scope, HandleValue::undefined())?
    } else {
        close_promise(scope, dir)?
    };
    promise.to_jsval_raw_throwing(scope)
}

/// Register `Dir` and its internal classes, and define `Dir.prototype[Symbol.asyncIterator]`,
/// which is `entries`, `[Symbol.dispose]` and `[Symbol.asyncDispose]`.
pub(super) fn register_classes(scope: &Scope<'_>, global: Object<'_>) -> Result<(), ExnThrown> {
    Dir::add_to_global(scope, global);
    DirRead::add_to_global(scope, global);
    DirIterator::add_to_global(scope, global);
    let proto =
        js::class::get_prototype_object_for::<DirImpl>(scope).expect("Dir was registered above");
    let entries = proto.get_property(scope, c"entries")?;
    let async_iterator = js::native::SymbolCode::asyncIterator;
    js::class::define_well_known_symbol_property(scope, proto, async_iterator, entries)?;
    let dispose = Function::new_callback(scope, c"[Symbol.dispose]", 0, dispose, ())?;
    js::class::define_well_known_symbol_property(
        scope,
        proto,
        js::native::SymbolCode::dispose,
        *dispose,
    )?;
    let async_dispose =
        Function::new_callback(scope, c"[Symbol.asyncDispose]", 0, async_dispose, ())?;
    js::class::define_well_known_symbol_property(
        scope,
        proto,
        js::native::SymbolCode::asyncDispose,
        *async_dispose,
    )
}
