// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `node:stream/consumers`. See <https://nodejs.org/api/webstreams.html#utility-consumers>.
//!
//! Each function reads a stream to its end with a `for await` loop, and returns a promise of its
//! content. The stream can be a `Readable`, a `ReadableStream` or another async iterable.

use js::conversion::{FromJSVal, ToJSVal};
use js::error::ExnThrown;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};
use web_files::blob::{Blob, BlobImpl};

use super::operators::{loop_close, loop_next, loop_open, End, LoopStateImpl};

/// What a consumer's promise resolves with.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Content {
    ArrayBuffer,
    #[default]
    Blob,
    Buffer,
    Bytes,
    Json,
    Text,
}

/// A call of a consumer function.
#[core_runtime::jsclass(hidden)]
pub(crate) struct Consumer {
    #[no_trace]
    content: Content,
    promise: Heap<js::promise::Promise>,
    looping: Option<Heap<LoopStateImpl>>,
    /// The chunks read so far, except for [`Content::Json`] and [`Content::Text`].
    chunks: Vec<Heap<Value>>,
    /// The `TextDecoder` of [`Content::Json`] and [`Content::Text`].
    decoder: Option<Heap<js::object::Object>>,
    /// The text decoded so far for [`Content::Json`] and [`Content::Text`].
    text: Heap<Value>,
}

#[core_runtime::jsmethods]
impl Consumer {}

/// Read `stream` to its end, and return a promise of its content as `content`.
fn consume<'s>(
    scope: &'s Scope<'_>,
    stream: Option<HandleValue<'_>>,
    content: Content,
) -> Result<js::Promise<'s>, ExnThrown> {
    let promise = js::Promise::new_pending(scope)?;
    let start = || -> Result<(), ExnThrown> {
        let decoder = match content {
            Content::Json | Content::Text => {
                let class = web_encoding::text_decoder_constructor(scope)?;
                Some(Function::construct(scope, class, js::function::EmptyArgs)?)
            }
            _ => None,
        };
        let text = js::JSString::from_str(scope, "")?;
        let consumer = js::class::create_instance_with::<ConsumerImpl>(scope, |_| ConsumerImpl {
            content,
            promise: Heap::from(promise),
            looping: None,
            chunks: Vec::new(),
            decoder: decoder.map(Heap::from),
            text: Heap::from(text.as_value()),
        })?;
        let stream = stream.unwrap_or(HandleValue::undefined());
        let looping = loop_open(scope, stream, consumer.as_object(), take_chunk, finish)?;
        consumer.data_mut().looping = Some(Heap::from(looping));
        loop_next(scope, looping)
    };
    if start().is_err() {
        promise.reject_with_pending(scope)?;
    }
    Ok(promise)
}

/// The [`Consumer`] that owns a loop.
fn consumer_of(owner: Object<'_>) -> Consumer<'_> {
    owner
        .cast::<Consumer>()
        .expect("the loop's owner is a Consumer")
}

/// The body of the loop: keep `chunk`, or append its text, and take the next chunk. A chunk that
/// can't be decoded ends the loop with the error.
fn take_chunk(
    scope: &Scope<'_>,
    owner: Object<'_>,
    chunk: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let consumer = consumer_of(owner);
    let (decoder, looping) = {
        let data = consumer.data();
        (data.decoder.get(scope), data.looping.get(scope))
    };
    let looping = looping.expect("a Consumer's loop runs only once it is set");
    let Some(decoder) = decoder else {
        consumer.data_mut().chunks.push(Heap::from(chunk.get()));
        return loop_next(scope, looping);
    };
    let decoded = if chunk.is_string() {
        append_text(scope, consumer, chunk)
    } else {
        decode(scope, decoder, chunk, true).and_then(|text| append_text(scope, consumer, text))
    };
    match decoded {
        Ok(()) => loop_next(scope, looping),
        Err(ExnThrown) => {
            let error = js::exception::take_pending_or_undefined(scope);
            loop_close(scope, looping, Some(error))
        }
    }
}

/// `decoder.decode(chunk, { stream })`.
fn decode<'s>(
    scope: &'s Scope<'_>,
    decoder: Object<'_>,
    chunk: HandleValue<'s>,
    stream: bool,
) -> Result<HandleValue<'s>, ExnThrown> {
    let options = Object::new_plain(scope)?;
    options.set_property(scope, c"stream", stream)?;
    let options = options.to_jsval_throwing(scope)?;
    Function::call_by_name(scope, decoder.handle(), c"decode", &[chunk, options])
}

/// Append the string `text` to the consumer's text.
fn append_text(
    scope: &Scope<'_>,
    consumer: Consumer<'_>,
    text: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let so_far = consumer.data().text.get(scope);
    let so_far = js::JSString::from_value(scope, so_far)?;
    let joined = so_far.concat(scope, js::JSString::from_value(scope, text)?)?;
    consumer.data().text.set(joined.as_value());
    Ok(())
}

/// The end of the loop: resolve the promise with the content, or reject it with the error.
fn finish(
    scope: &Scope<'_>,
    owner: Object<'_>,
    end: End,
    error: HandleValue<'_>,
) -> Result<(), ExnThrown> {
    let consumer = consumer_of(owner);
    let promise = consumer.data().promise.get(scope);
    if end == End::Throw {
        return promise.reject(scope, error);
    }
    match content_value(scope, consumer) {
        Ok(value) => promise.resolve(scope, value),
        Err(ExnThrown) => promise.reject_with_pending(scope),
    }
}

/// The value the promise resolves with once the stream ended.
fn content_value<'s>(
    scope: &'s Scope<'_>,
    consumer: Consumer<'_>,
) -> Result<HandleValue<'s>, ExnThrown> {
    let content = consumer.data().content;
    if let Some(decoder) = consumer.data().decoder.get(scope) {
        let rest = decode(scope, decoder, HandleValue::undefined(), false)?;
        append_text(scope, consumer, rest)?;
        let text = consumer.data().text.get(scope);
        if content == Content::Text {
            return Ok(text);
        }
        let text = String::from_jsval_throwing(scope, text, ())?;
        return js::json::parse(scope, &text);
    }
    let chunks: Vec<HandleValue<'_>> = consumer
        .data()
        .chunks
        .iter()
        .map(|chunk| chunk.get(scope))
        .collect();
    let chunks = js::Array::with_contents(scope, &chunks)?;
    let class = js::class::class_constructor::<BlobImpl>(scope)?;
    let blob = Function::construct(scope, class, &[*chunks])?;
    if content == Content::Blob {
        return blob.to_jsval_throwing(scope);
    }
    let bytes = blob
        .cast::<Blob>()
        .expect("the Blob constructor creates a Blob")
        .data()
        .bytes
        .clone();
    match content {
        Content::Buffer => crate::buffer::new_buffer(scope, &bytes)?.to_jsval_throwing(scope),
        Content::Bytes => js::Uint8Array::with_data(scope, &bytes)?.to_jsval_throwing(scope),
        _ => js::ArrayBuffer::with_data(scope, &bytes)?.to_jsval_throwing(scope),
    }
}

#[core_runtime::jsmodule(node_args, name = "node:stream/consumers", default_namespace)]
pub mod module {
    use super::*;

    /// <https://nodejs.org/api/webstreams.html#streamconsumersarraybufferstream>
    #[function(length = 1)]
    pub fn array_buffer<'s>(
        scope: &'s Scope<'_>,
        stream: Option<HandleValue<'_>>,
    ) -> Result<js::Promise<'s>, ExnThrown> {
        consume(scope, stream, Content::ArrayBuffer)
    }

    /// <https://nodejs.org/api/webstreams.html#streamconsumersblobstream>
    #[function(length = 1)]
    pub fn blob<'s>(
        scope: &'s Scope<'_>,
        stream: Option<HandleValue<'_>>,
    ) -> Result<js::Promise<'s>, ExnThrown> {
        consume(scope, stream, Content::Blob)
    }

    /// <https://nodejs.org/api/webstreams.html#streamconsumersbufferstream>
    #[function(length = 1)]
    pub fn buffer<'s>(
        scope: &'s Scope<'_>,
        stream: Option<HandleValue<'_>>,
    ) -> Result<js::Promise<'s>, ExnThrown> {
        consume(scope, stream, Content::Buffer)
    }

    /// `streamConsumers.bytes(stream)`: a `Uint8Array` of the content.
    #[function(length = 1)]
    pub fn bytes<'s>(
        scope: &'s Scope<'_>,
        stream: Option<HandleValue<'_>>,
    ) -> Result<js::Promise<'s>, ExnThrown> {
        consume(scope, stream, Content::Bytes)
    }

    /// <https://nodejs.org/api/webstreams.html#streamconsumersjsonstream>
    #[function(length = 1)]
    pub fn json<'s>(
        scope: &'s Scope<'_>,
        stream: Option<HandleValue<'_>>,
    ) -> Result<js::Promise<'s>, ExnThrown> {
        consume(scope, stream, Content::Json)
    }

    /// <https://nodejs.org/api/webstreams.html#streamconsumerstextstream>
    #[function(length = 1)]
    pub fn text<'s>(
        scope: &'s Scope<'_>,
        stream: Option<HandleValue<'_>>,
    ) -> Result<js::Promise<'s>, ExnThrown> {
        consume(scope, stream, Content::Text)
    }
}
