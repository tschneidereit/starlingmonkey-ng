// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! <https://compression.spec.whatwg.org/#compression-stream>

use compression::{Codec, Format, Params};
use core_runtime::{webidl_interface, webidl_methods};
use js::error::ExnThrown;
use js::function::{cast_payload, Callback, CallbackArgs};
use js::gc::handle::OptionHeapExt;
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use web_streams::readable::ReadableStream;
use web_streams::transform::transform_stream::TransformStream;
use web_streams::writable::WritableStream;
use web_streams::AlgorithmArg;

use crate::{
    buffer_source_bytes, flush_and_enqueue, process_chunk, resume, stop, CodecState, CodecStream,
    CompressionFormat,
};

/// <https://compression.spec.whatwg.org/#compressionstream>
#[webidl_interface]
pub struct CompressionStream {
    state: CodecState,
}

#[webidl_methods]
impl CompressionStream {
    /// <https://compression.spec.whatwg.org/#dom-compressionstream-compressionstream>
    #[constructor]
    fn new(&self, scope: &Scope<'_>, format: CompressionFormat) -> Result<(), ExnThrown> {
        // Step 1: If _format_ is unsupported in ``CompressionStream``, then throw a
        //         ``TypeError``.
        // The ``CompressionFormat`` conversion throws for the unsupported formats.
        // Step 2: Set `this`'s `format` to _format_.
        let format = match format {
            CompressionFormat::Brotli => Format::BrotliCompress,
            CompressionFormat::Deflate => Format::Deflate,
            CompressionFormat::DeflateRaw => Format::DeflateRaw,
            CompressionFormat::Gzip => Format::Gzip,
        };
        self.data_mut().state.context = Codec::new(format, &Params::default());
        // Step 3: Let _transformAlgorithm_ be an algorithm which takes a _chunk_ argument and runs
        //         the `compress and enqueue a chunk` algorithm with `this` and _chunk_.
        let transform_algorithm = AlgorithmArg::native(scope, transform_algorithm, *self)?;
        // Step 4: Let _flushAlgorithm_ be an algorithm which takes no argument and runs the
        //         `compress flush and enqueue` algorithm with `this`.
        let flush_algorithm = AlgorithmArg::native(scope, flush_algorithm, *self)?;
        let cancel_algorithm = AlgorithmArg::native(scope, Self::STOP, *self)?;
        // Step 5: Set `this`'s `transform` to a `new` ``TransformStream``.
        // Step 6: `Set up` `this`'s `transform` with `transformAlgorithm` set to
        //         _transformAlgorithm_ and `flushAlgorithm` set to _flushAlgorithm_.
        let transform = TransformStream::new_native(
            scope,
            transform_algorithm,
            flush_algorithm,
            cancel_algorithm,
        )?;
        self.data_mut().state.transform.set(transform);
        Ok(())
    }

    /// <https://streams.spec.whatwg.org/#dom-generictransformstream-readable>
    #[getter]
    fn readable<'r>(&self, scope: &'r Scope<'_>) -> ReadableStream<'r> {
        self.transform(scope).readable(scope)
    }

    /// <https://streams.spec.whatwg.org/#dom-generictransformstream-writable>
    #[getter]
    fn writable<'r>(&self, scope: &'r Scope<'_>) -> WritableStream<'r> {
        self.transform(scope).writable(scope)
    }

    /// <https://compression.spec.whatwg.org/#compress-and-enqueue-a-chunk>
    ///
    /// Returns undefined, or a promise if output remains that waits for the readable side.
    fn compress_and_enqueue_a_chunk(
        &self,
        scope: &Scope<'_>,
        chunk: HandleValue<'_>,
    ) -> Result<Value, ExnThrown> {
        // Step 1: If _chunk_ is not a ``BufferSource`` type, then throw a ``TypeError``.
        let input = buffer_source_bytes(scope, chunk, "CompressionStream")?;
        // Step 2: Let _buffer_ be the result of compressing _chunk_ with _cs_'s `format` and
        //         `context`.
        // Step 3: If _buffer_ is empty, return.
        // Step 4: Let _arrays_ be the result of splitting _buffer_ into one or more non-empty
        //         pieces and converting them into ``Uint8Array``s.
        // Step 5: For each ``Uint8Array`` _array_ of _arrays_, `enqueue` _array_ in _cs_'s
        //         `transform`.
        process_chunk(scope, *self, input)
    }

    /// <https://compression.spec.whatwg.org/#compress-flush-and-enqueue>
    fn compress_flush_and_enqueue(&self, scope: &Scope<'_>) -> Result<(), ExnThrown> {
        // Step 1: Let _buffer_ be the result of compressing an empty input with _cs_'s `format`
        //         and `context`, with the finish flag.
        // Step 2: If _buffer_ is empty, return.
        // Step 3: Let _arrays_ be the result of splitting _buffer_ into one or more non-empty
        //         pieces and converting them into ``Uint8Array``s.
        // Step 4: For each ``Uint8Array`` _array_ of _arrays_, `enqueue` _array_ in _cs_'s
        //         `transform`.
        flush_and_enqueue(scope, self)
    }
}

impl CodecStream for CompressionStream<'_> {
    const RESUME: Callback =
        |scope, _args, payload| resume(scope, cast_payload::<CompressionStream>(scope, payload));
    const STOP: Callback =
        |scope, _args, payload| stop(scope, &cast_payload::<CompressionStream>(scope, payload));

    fn with_state<R>(&self, f: impl FnOnce(&mut CodecState) -> R) -> R {
        f(&mut self.data_mut().state)
    }
}

/// The `transformAlgorithm` of a `CompressionStream`, whose payload is the stream.
fn transform_algorithm(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    payload: HandleValue<'_>,
) -> Result<Value, ExnThrown> {
    let stream = cast_payload::<CompressionStream>(scope, payload);
    stream.compress_and_enqueue_a_chunk(scope, args.get(0))
}

/// The `flushAlgorithm` of a `CompressionStream`, whose payload is the stream.
fn flush_algorithm(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue<'_>,
) -> Result<Value, ExnThrown> {
    let stream = cast_payload::<CompressionStream>(scope, payload);
    stream.compress_flush_and_enqueue(scope)?;
    Ok(js::value::undefined())
}
