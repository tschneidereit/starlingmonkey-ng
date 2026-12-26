// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `CompressionStream` and `DecompressionStream` produce the output of a written chunk as the
//! readable side is read, and drop the chunk when either side ends first.

// This file contains nothing platform-specific, so skip it on wasm32.
#![cfg(not(target_arch = "wasm32"))]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use compression::{Codec, Flush, Format, Params};
use core_runtime::config::RuntimeConfig;
use core_runtime::runtime::{clear_global_initializers, register_global_initializer, Runtime};
use core_runtime::test_util::eval_and_read_out;
use js::gc::scope::Scope;
use js::Uint8Array;

thread_local! {
    /// The bytes this thread allocated in Rust and didn't free.
    static LIVE_BYTES: Cell<isize> = const { Cell::new(0) };
}

/// The system allocator, which counts [`LIVE_BYTES`].
struct CountingAllocator;

// SAFETY: all calls are forwarded to the system allocator.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = LIVE_BYTES.try_with(|live| live.set(live.get() + layout.size() as isize));
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let _ = LIVE_BYTES.try_with(|live| live.set(live.get() - layout.size() as isize));
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

/// The size of the pieces the streams enqueue.
const PIECE: usize = 64 * 1024;

/// The size of the chunks of the tests that check that a chunk is freed.
const LARGE: usize = 2 << 20;

/// `size` bytes that don't compress.
fn noise(size: usize) -> Vec<u8> {
    let mut state = 1u64;
    (0..size)
        .map(|_| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (state >> 56) as u8
        })
        .collect()
}

/// `data` compressed as gzip with the zlib compression level `level`.
fn gzip(data: &[u8], level: i32) -> Vec<u8> {
    let params = Params {
        level,
        ..Params::default()
    };
    let mut codec = Codec::new(Format::Gzip, &params);
    let mut output = Vec::new();
    let mut offset = 0;
    loop {
        match codec.process(&data[offset..], Flush::Finish, PIECE, &mut output) {
            Ok(progress) if progress.done => return output,
            Ok(progress) => offset += progress.consumed,
            Err(error) => panic!("compressing failed: {}", error.message),
        }
    }
}

/// The JS helpers of the tests: `open(stream)` returns a reader and a writer of `stream`, `state`
/// describes whether and how a promise is settled, and `join` concatenates pieces.
const HELPERS: &str = r#"
    globalThis.open = (stream) => {
        const writer = stream.writable.getWriter();
        const reader = stream.readable.getReader();
        for (const promise of [writer.closed, writer.ready, reader.closed]) promise.catch(() => {});
        return { reader, writer };
    };
    globalThis.state = async (promise) => {
        const pending = Symbol();
        for (let i = 0; i < 20; i++) await undefined;
        try {
            const value = await Promise.race([promise, pending]);
            return value === pending ? "pending" : "fulfilled";
        } catch (error) {
            return `rejected ${error?.name ?? error}`;
        }
    };
    globalThis.join = (pieces) => {
        const joined = new Uint8Array(pieces.reduce((length, piece) => length + piece.length, 0));
        let offset = 0;
        for (const piece of pieces) {
            joined.set(piece, offset);
            offset += piece.length;
        }
        return joined;
    };
    globalThis.report = (promise) => {
        globalThis.__out = "pending";
        promise.then((value) => { __out = value; }, (error) => { __out = `failed: ${error}`; });
    };
"#;

/// Call `f` with the scope of a new runtime with [`HELPERS`] and `input` as the global `input`.
fn with_runtime(input: &[u8], f: impl FnOnce(&Scope<'_>)) {
    clear_global_initializers();
    register_global_initializer(web_globals::add_to_global);
    register_global_initializer(web_streams::add_to_global);
    register_global_initializer(web_compression::add_to_global);
    let rt = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
    let scope = rt.default_global();
    let input = Uint8Array::with_data(&scope, input).expect("creating the input");
    let input = scope.root_value(input.as_value());
    scope
        .global()
        .set_property(&scope, c"input", input)
        .expect("exposing the input");
    eval_and_read_out(&scope, HELPERS);
    f(&scope);
}

/// Return the JS string that the async function body `code` returns once microtasks are drained.
fn run(scope: &Scope<'_>, code: &str) -> String {
    eval_and_read_out(scope, &format!("report((async () => {{ {code} }})());"))
}

/// Write a chunk of [`LARGE`] bytes to a stream created by each of the constructor calls, read one
/// piece, and collect garbage. Then check that `end`, a function body with the `reader`, the
/// `writer` and the promise `write` of the write, returns `expected`, and that the stream freed its
/// copy of the chunk.
fn check_end(end: &str, expected: &str) {
    let data = noise(LARGE);
    let stored = gzip(&data, 0);
    for (constructor, input) in [
        ("new CompressionStream('gzip')", &data),
        ("new DecompressionStream('gzip')", &stored),
    ] {
        with_runtime(input, |scope| {
            let before = LIVE_BYTES.get();
            let started = format!(
                "globalThis.ends = open({constructor});
                 ends.write = ends.writer.write(input);
                 const {{ value }} = await ends.reader.read();
                 return `${{value.length > 0}} ${{await state(ends.write)}}`;"
            );
            assert_eq!(run(scope, &started), "true pending", "{constructor}");
            js::gc::gc(scope, js::gc::GCReason::API);
            let held = LIVE_BYTES.get() - before;
            assert!(held > LARGE as isize, "{constructor} holds {held} bytes");
            let ended = format!("const {{ reader, writer, write }} = ends; {end}");
            assert_eq!(run(scope, &ended), expected, "{constructor}");
            let held = LIVE_BYTES.get() - before;
            assert!(
                held < LARGE as isize / 2,
                "{constructor} holds {held} bytes"
            );
        });
    }
}

/// Decompression reports the wrong checksum after three pieces of output only once the pieces
/// before it are read. An error clears the readable side's queue, so if any piece were produced
/// before the one preceding it is read, an earlier read would fail.
#[test]
fn a_piece_is_produced_once_the_one_before_is_read() {
    let mut input = gzip(&vec![0; 3 * PIECE + 1], 9);
    let checksum = input.len() - 8;
    input[checksum] ^= 1;
    with_runtime(&input, |scope| {
        let out = run(
            scope,
            "const { reader, writer } = open(new DecompressionStream('gzip'));
             const write = writer.write(input);
             write.catch(() => {});
             const log = [await state(write)];
             for (let i = 0; i < 3; i++) {
                 log.push((await reader.read()).value.length, await state(write));
             }
             log.push(await state(reader.read()), await state(write), await state(writer.closed));
             return log.join();",
        );
        assert_eq!(
            out,
            "pending,65536,pending,65536,pending,65536,pending,\
             rejected TypeError,rejected TypeError,rejected TypeError"
        );
    });
}

/// Reads requested before the output exists are all fulfilled.
#[test]
fn several_requested_reads_are_fulfilled() {
    with_runtime(&gzip(&vec![0; 4 * PIECE], 9), |scope| {
        let out = run(
            scope,
            "const { reader, writer } = open(new DecompressionStream('gzip'));
             const reads = [reader.read(), reader.read(), reader.read()];
             const write = writer.write(input);
             const lengths = (await Promise.all(reads)).map(({ value }) => value.length);
             return `${lengths} ${await state(write)}`;",
        );
        assert_eq!(out, "65536,65536,65536 pending");
    });
}

/// All output of a chunk arrives, in order, for each format and when the streams are piped.
#[test]
fn the_output_is_complete() {
    let mut data = noise(300_000);
    data.resize(1_000_000, 7);
    with_runtime(&data, |scope| {
        let out = run(
            scope,
            "const results = [];
             for (const format of ['gzip', 'deflate', 'deflate-raw', 'brotli']) {
                 const source = new ReadableStream({
                     start(controller) {
                         controller.enqueue(input.subarray(0, 200000));
                         controller.enqueue(input.subarray(200000));
                         controller.close();
                     },
                 });
                 const output = source
                     .pipeThrough(new CompressionStream(format))
                     .pipeThrough(new DecompressionStream(format));
                 const pieces = [];
                 for await (const piece of output) pieces.push(piece);
                 const joined = join(pieces);
                 results.push(joined.length === input.length && joined.every((byte, i) => byte === input[i]));
             }
             return results.join();",
        );
        assert_eq!(out, "true,true,true,true");
    });
}

/// Cancelling the readable side after one read completes the write and frees the chunk.
#[test]
fn cancel_drops_the_chunk() {
    check_end(
        "const cancel = reader.cancel('reason');
         return [await state(cancel), await state(write), await state(writer.closed),
             (await reader.read()).done].join();",
        "fulfilled,fulfilled,rejected reason,true",
    );
}

/// Cancelling the readable side also ends a close that waits for the write.
#[test]
fn cancel_drops_the_chunk_before_a_close() {
    check_end(
        "const close = writer.close();
         close.catch(() => {});
         const cancel = reader.cancel('reason');
         return [await state(cancel), await state(write), await state(close)].join();",
        "fulfilled,fulfilled,rejected reason",
    );
}

/// Aborting the writable side completes the write without a read, errors the readable side and
/// frees the chunk.
#[test]
fn abort_drops_the_chunk() {
    check_end(
        "const abort = writer.abort('reason');
         return [await state(abort), await state(write), await state(writer.closed),
             await state(reader.read())].join();",
        "fulfilled,fulfilled,rejected reason,rejected reason",
    );
}

/// Aborting the writable side also ends a close that waits for the write.
#[test]
fn abort_drops_the_chunk_before_a_close() {
    check_end(
        "const close = writer.close();
         close.catch(() => {});
         const abort = writer.abort('reason');
         return [await state(abort), await state(write), await state(close),
             await state(reader.read())].join();",
        "fulfilled,fulfilled,rejected reason,rejected reason",
    );
}

/// An abort from a `then` getter that runs while a read is fulfilled completes the write.
#[test]
fn abort_while_a_piece_is_enqueued() {
    with_runtime(&gzip(&vec![0; 4 * PIECE], 9), |scope| {
        let out = run(
            scope,
            "const { reader, writer } = open(new DecompressionStream('gzip'));
             const read = reader.read();
             let abort;
             Object.defineProperty(Object.prototype, 'then', {
                 get() {
                     delete Object.prototype.then;
                     abort = writer.abort('reason');
                 },
                 configurable: true,
             });
             const write = writer.write(input);
             await read;
             return [await state(abort), await state(write), await state(reader.read())].join();",
        );
        assert_eq!(out, "fulfilled,fulfilled,rejected reason");
    });
}

/// A cancel from a `then` getter that runs while a read of a later piece is fulfilled completes the
/// write.
#[test]
fn cancel_while_a_later_piece_is_enqueued() {
    with_runtime(&gzip(&vec![0; 8 * PIECE], 9), |scope| {
        let out = run(
            scope,
            "const { reader, writer } = open(new DecompressionStream('gzip'));
             const write = writer.write(input);
             await reader.read();
             const read = reader.read();
             Object.defineProperty(Object.prototype, 'then', {
                 get() {
                     delete Object.prototype.then;
                     reader.cancel('reason');
                 },
                 configurable: true,
             });
             await read;
             return state(write);",
        );
        assert_eq!(out, "fulfilled");
    });
}

/// A corrupt chunk fails the write and both sides once the output before the error is read, and is
/// freed.
#[test]
fn an_error_drops_the_chunk() {
    let mut input = gzip(&noise(LARGE + 1), 0);
    let checksum = input.len() - 8;
    input[checksum] ^= 1;
    with_runtime(&input, |scope| {
        let before = LIVE_BYTES.get();
        let out = run(
            scope,
            "globalThis.ends = open(new DecompressionStream('gzip'));
             const { reader, writer } = ends;
             const write = writer.write(input);
             write.catch(() => {});
             let length = 0;
             try {
                 for (;;) length += (await reader.read()).value.length;
             } catch (error) {
                 return [length, error.name, await state(write), await state(writer.closed)].join();
             }",
        );
        assert_eq!(
            out,
            format!("{LARGE},TypeError,rejected TypeError,rejected TypeError")
        );
        let held = LIVE_BYTES.get() - before;
        assert!(held < LARGE as isize / 2, "the stream holds {held} bytes");
    });
}

/// An error of the source of a pipe reaches the reader after the output of the chunk before it.
#[test]
fn a_failing_pipe_source_errors_the_output() {
    with_runtime(&gzip(&vec![0; 4 * PIECE], 9), |scope| {
        let out = run(
            scope,
            "const source = new ReadableStream({
                 pull(controller) {
                     if (this.sent) return controller.error('reason');
                     this.sent = true;
                     controller.enqueue(input);
                 },
             });
             const reader = source.pipeThrough(new DecompressionStream('gzip')).getReader();
             reader.closed.catch(() => {});
             const log = [];
             for (let i = 0; i < 4; i++) log.push((await reader.read()).value?.length);
             log.push(await state(reader.read()));
             return log.join();",
        );
        assert_eq!(out, "65536,65536,65536,65536,rejected reason");
    });
}
