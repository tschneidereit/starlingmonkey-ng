// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The `CompressionStream` and `DecompressionStream` interfaces of
//! <https://compression.spec.whatwg.org/>, over the codecs of the `compression` crate.
//!
//! Each call to a codec produces at most [`OUTPUT_LIMIT`] bytes, which become one `Uint8Array`
//! chunk. While the readable side has backpressure, the rest of a written chunk waits in the
//! stream's state, and the promise of its write stays pending.

pub mod compression_stream;
pub mod decompression_stream;

use compression::{Codec, Flush};
use js::conversion::{FromJSVal, ToJSVal};
use js::error::{
    throw_binding_error, BindingError, BindingSite, ExnThrown, MemberKind, ThrowException,
    TypeError,
};
use js::function::Callback;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Object, Promise, Uint8Array};
use web_encoding::ArrayBufferViewOrArrayBuffer;
use web_globals::signals::algorithms::add_native_abort_algorithm;
use web_streams::transform::transform_stream::{TransformStream, TransformStreamImpl};

js::webidl_enum! {
    /// <https://compression.spec.whatwg.org/#enumdef-compressionformat>
    pub enum CompressionFormat {
        Brotli => "brotli",
        Deflate => "deflate",
        DeflateRaw => "deflate-raw",
        Gzip => "gzip",
    }
}

/// The most bytes of output one call to a codec produces.
const OUTPUT_LIMIT: usize = 64 * 1024;

pub fn add_to_global(scope: &Scope<'_>, global: Object<'_>) {
    compression_stream::CompressionStream::add_to_global(scope, global);
    decompression_stream::DecompressionStream::add_to_global(scope, global);
}

/// A copy of the bytes of `chunk`, a chunk written to a stream of the class `interface`. A
/// `chunk` that isn't a `BufferSource`, which is an `ArrayBuffer` or a view on one that isn't a
/// `SharedArrayBuffer`, throws the binding error of an invalid argument of the class's transform
/// algorithm, whose member name is empty.
fn buffer_source_bytes(
    scope: &Scope<'_>,
    chunk: HandleValue<'_>,
    interface: &'static str,
) -> Result<Vec<u8>, ExnThrown> {
    match ArrayBufferViewOrArrayBuffer::from_jsval(scope, chunk, ()) {
        Ok(ArrayBufferViewOrArrayBuffer::Buffer(buffer)) => buffer.copy_bytes(scope),
        Ok(ArrayBufferViewOrArrayBuffer::View(view)) if !view.is_shared() => view.copy_bytes(scope),
        Err(js::conversion::ConversionError::ExnPending) => Err(ExnThrown),
        _ => {
            let site = BindingSite {
                interface,
                member: "",
                kind: MemberKind::Method,
            };
            let error = BindingError::InvalidArgument {
                index: 0,
                value: chunk,
                message: c"The chunk is not an ArrayBuffer or ArrayBufferView",
            };
            Err(throw_binding_error(scope, &site, error))
        }
    }
}

/// The state of a `CompressionStream` or `DecompressionStream`.
///
/// The `pending_*` fields hold a written chunk whose output isn't all produced yet, while the
/// readable side has backpressure. [`resume`] continues with it, and [`stop`] drops it.
#[js::must_root]
#[derive(core_runtime::Traceable, Default)]
struct CodecState {
    /// <https://compression.spec.whatwg.org/#compressionstream-context> or
    /// <https://compression.spec.whatwg.org/#decompressionstream-context>, which holds the format.
    #[no_trace]
    context: Codec,
    /// <https://streams.spec.whatwg.org/#generictransformstream-transform>, set by the
    /// constructor.
    transform: Option<Heap<TransformStreamImpl>>,
    #[no_trace]
    pending_input: Vec<u8>,
    /// The count of bytes of `pending_input` the codec consumed.
    #[no_trace]
    pending_offset: usize,
    /// The promise the transform algorithm returned for the pending chunk.
    pending_promise: Option<Heap<js::promise::Promise>>,
    /// Whether [`CodecStream::STOP`] is an abort algorithm of the writable side's signal.
    #[no_trace]
    observes_abort: bool,
    /// Whether [`stop`] ran. No more output of a written chunk is enqueued then.
    #[no_trace]
    stopped: bool,
}

/// A `CompressionStream` or `DecompressionStream`.
trait CodecStream {
    /// Calls [`resume`] with the stream that is its payload.
    const RESUME: Callback;
    /// Calls [`stop`] with the stream that is its payload.
    const STOP: Callback;

    /// Call `f`, which can't run JS, with the state of the stream.
    fn with_state<R>(&self, f: impl FnOnce(&mut CodecState) -> R) -> R;

    fn transform<'r>(&self, scope: &'r Scope<'_>) -> TransformStream<'r> {
        self.with_state(|state| state.transform.get(scope))
            .expect("set by the constructor")
    }
}

/// Call the codec of `stream` once on `input` from `offset` with `flush`, enqueue its output as a
/// `Uint8Array`, and advance `offset` by the bytes consumed. Returns whether the codec consumed
/// all of `input` and produced all output.
///
/// A codec error throws a `TypeError` with its message. For the errors that follow the output of
/// the input (see [`ZlibError::follows_output`]), that output is enqueued first. For the others,
/// the output of the call that failed isn't enqueued.
///
/// [`ZlibError::follows_output`]: compression::ZlibError::follows_output
fn process_and_enqueue(
    scope: &Scope<'_>,
    stream: &impl CodecStream,
    input: &[u8],
    offset: &mut usize,
    flush: Flush,
) -> Result<bool, ExnThrown> {
    let mut output = Vec::new();
    let result = stream.with_state(|state| {
        state
            .context
            .process(&input[*offset..], flush, OUTPUT_LIMIT, &mut output)
    });
    if let Err(error) = &result {
        if !error.follows_output() {
            output.clear();
        }
    }
    if !output.is_empty() {
        let chunk = Uint8Array::with_data(scope, &output)?;
        let chunk = scope.root_value(chunk.as_value());
        stream.transform(scope).enqueue(scope, chunk)?;
    }
    match result {
        Ok(progress) => {
            *offset += progress.consumed;
            Ok(progress.done)
        }
        Err(error) if error.code.is_empty() => {
            js::exception::report_out_of_memory(scope);
            Err(ExnThrown)
        }
        Err(error) => Err(TypeError(error.message).throw(scope)),
    }
}

/// Process the written chunk `input` and enqueue its output while the readable side has no
/// backpressure. Returns undefined, or a promise that [`resume`] or [`stop`] settles if output
/// remains.
fn process_chunk<'r>(
    scope: &'r Scope<'_>,
    stream: impl CodecStream + ToJSVal<'r>,
    input: Vec<u8>,
) -> Result<Value, ExnThrown> {
    let promise = process_until_full(scope, stream, input, 0, None)?;
    Ok(promise.map_or(js::value::undefined(), |promise| promise.as_value()))
}

/// Enqueue the output of the written chunk `input` from `offset` until all of it is enqueued or the
/// readable side has backpressure. In the latter case, the rest of the chunk is stored in the state
/// of `stream` with `promise`, or with a new promise, which is returned. If the writable side was
/// aborted or the readable side was cancelled, the rest is dropped.
fn process_until_full<'r, S: CodecStream + ToJSVal<'r>>(
    scope: &'r Scope<'_>,
    stream: S,
    input: Vec<u8>,
    mut offset: usize,
    promise: Option<Promise<'r>>,
) -> Result<Option<Promise<'r>>, ExnThrown> {
    let (change, signal) = loop {
        if process_and_enqueue(scope, &stream, &input, &mut offset, Flush::None)? {
            return Ok(None);
        }
        // Enqueuing can run a `then` getter of `Object.prototype`, which can cancel the readable
        // side.
        if stream.with_state(|state| state.stopped) {
            return Ok(None);
        }
        if let Some(change) = stream.transform(scope).backpressure_change(scope) {
            break change;
        }
    };
    // Enqueuing can run a `then` getter of `Object.prototype`, which can abort the writable side.
    if signal.aborted() {
        return Ok(None);
    }
    let promise = match promise {
        Some(promise) => promise,
        None => Promise::new_pending(scope)?,
    };
    if !stream.with_state(|state| state.observes_abort) {
        add_native_abort_algorithm(scope, &signal, S::STOP, &stream)?;
        stream.with_state(|state| state.observes_abort = true);
    }
    change.react_ignoring_unhandled_rejection(scope, &stream, Some(S::RESUME), None)?;
    stream.with_state(|state| {
        state.pending_input = input;
        state.pending_offset = offset;
        state.pending_promise.set(promise);
    });
    Ok(Some(promise))
}

/// Continue with the pending chunk of `stream`, if it has one, and settle its promise once all of
/// its output is enqueued or an error is thrown. Called once the backpressure changed.
fn resume<'r>(
    scope: &'r Scope<'_>,
    stream: impl CodecStream + ToJSVal<'r>,
) -> Result<Value, ExnThrown> {
    let (input, offset, promise) = stream.with_state(|state| {
        (
            std::mem::take(&mut state.pending_input),
            state.pending_offset,
            state.pending_promise.take_rooted(scope),
        )
    });
    if let Some(promise) = promise {
        match process_until_full(scope, stream, input, offset, Some(promise)) {
            Ok(Some(_)) => {}
            Ok(None) => promise.resolve(scope, HandleValue::undefined())?,
            Err(_) => promise.reject_with_pending(scope)?,
        }
    }
    Ok(js::value::undefined())
}

/// Drop the pending chunk of `stream`, if it has one, and resolve its promise, which completes the
/// write in progress. Called when the readable side is cancelled or the writable side is aborted.
fn stop(scope: &Scope<'_>, stream: &impl CodecStream) -> Result<Value, ExnThrown> {
    let promise = stream.with_state(|state| {
        state.stopped = true;
        state.pending_input = Vec::new();
        state.pending_promise.take_rooted(scope)
    });
    if let Some(promise) = promise {
        promise.resolve(scope, HandleValue::undefined())?;
    }
    Ok(js::value::undefined())
}

/// Enqueue the output that the codec of `stream` holds back until the end of the input, without
/// waiting for the readable side: its size is limited by what the codec buffers, and nothing
/// reports that the readable side is cancelled during a flush.
fn flush_and_enqueue(scope: &Scope<'_>, stream: &impl CodecStream) -> Result<(), ExnThrown> {
    while !process_and_enqueue(scope, stream, &[], &mut 0, Flush::Finish)? {}
    Ok(())
}
