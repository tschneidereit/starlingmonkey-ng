// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Compressors and decompressors for the deflate, zlib, gzip and Brotli formats, and a zstd
//! decompressor, which take their input in pieces and limit the output each call produces.
//!
//! The codecs use the `flate2` crate's zlib engine, the `brotli` crate and the `ruzstd` crate.
//!
//! The zstd decompressor decodes each block once all of it has arrived. Until a frame ends, as many
//! bytes of its output as its window size are held back.

use brotli::enc::encode::{BrotliEncoderOperation, BrotliEncoderStateStruct};
use brotli::enc::StandardAlloc;
use brotli::{BrotliDecompressStream, BrotliResult, BrotliState};
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};

/// The messages for input that doesn't start with a zstd frame, for corrupt frames, for frame
/// headers with the reserved bit set and for frames whose checksum doesn't match their content.
const ZSTD_PREFIX_UNKNOWN: &str = "Unknown frame descriptor";
const ZSTD_CORRUPTION_DETECTED: &str = "Data corruption detected";
const ZSTD_FRAME_PARAMETER_UNSUPPORTED: &str = "Unsupported frame parameter";
const ZSTD_CHECKSUM_WRONG: &str = "Restored data doesn't match checksum";

/// The size of the output buffer each step of the engine fills.
const CHUNK: usize = 16 * 1024;

/// A compression format, or the decompression of one.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Deflate,
    Inflate,
    Gzip,
    Gunzip,
    DeflateRaw,
    InflateRaw,
    BrotliCompress,
    BrotliDecompress,
    ZstdDecompress,
}

impl Format {
    fn decompresses(self) -> bool {
        matches!(
            self,
            Format::Inflate
                | Format::Gunzip
                | Format::InflateRaw
                | Format::BrotliDecompress
                | Format::ZstdDecompress
        )
    }
}

/// How much of the compressed data a call to [`Codec::process`] produces.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Flush {
    /// Only what the engine doesn't buffer.
    None,
    /// Everything, ending the compressed stream.
    Finish,
}

/// The error of a codec: the message, and the name of the zlib error code for it, such as
/// `Z_DATA_ERROR`. The code is empty if allocating memory failed.
pub struct ZlibError {
    pub message: String,
    pub code: &'static str,
}

impl ZlibError {
    fn new(code: &'static str, message: &str) -> Self {
        ZlibError {
            message: message.to_string(),
            code,
        }
    }

    fn data(message: &str) -> Self {
        ZlibError::new("Z_DATA_ERROR", message)
    }

    /// The error of a decompression that failed with `error`: `Z_NEED_DICT` for data that needs a
    /// dictionary, and a [`ZlibError::data`] error otherwise.
    fn decompress(error: &flate2::DecompressError) -> Self {
        if error.needs_dictionary().is_some() {
            return ZlibError::new("Z_NEED_DICT", "Missing dictionary");
        }
        ZlibError::data(error.message().unwrap_or("invalid data"))
    }

    fn unexpected_end() -> Self {
        ZlibError::new("Z_BUF_ERROR", "unexpected end of file")
    }

    /// zlib's error for input with `Z_FINISH` after the end of the compressed stream.
    fn buffer() -> Self {
        ZlibError::new("Z_BUF_ERROR", "buffer error")
    }

    /// The error of input after the end of a compressed stream.
    fn trailing_data() -> Self {
        ZlibError::new(
            "Z_BUF_ERROR",
            "Trailing junk found after the end of the compressed stream",
        )
    }

    /// Whether the codec appended all output of its input before failing, which it does for input
    /// after the end of the compressed stream and for the end of input in the middle of one.
    pub fn follows_output(&self) -> bool {
        self.code == "Z_BUF_ERROR"
    }

    fn out_of_memory() -> Self {
        ZlibError::new("", "out of memory")
    }

    /// The error of a zstd decoder that failed with `error`.
    fn zstd(error: &FrameDecoderError) -> Self {
        let truncated =
            std::iter::successors(Some(error as &(dyn std::error::Error + 'static)), |error| {
                error.source()
            })
            .any(|error| {
                error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::UnexpectedEof)
            });
        if truncated {
            return ZlibError::unexpected_end();
        }
        ZlibError::data(match error {
            FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::BadMagicNumber(_)) => {
                ZSTD_PREFIX_UNKNOWN
            }
            FrameDecoderError::WindowSizeTooBig { .. } => {
                "Frame requires too much memory for decoding"
            }
            _ => ZSTD_CORRUPTION_DETECTED,
        })
    }
}

/// The compression level for [`Params::level`], where values outside 0 to 9 select the default.
fn compression(level: i32) -> Compression {
    match u32::try_from(level) {
        Ok(level) if level <= 9 => Compression::new(level),
        _ => Compression::default(),
    }
}

/// The options a [`Codec`] is created with.
pub struct Params {
    /// The zlib compression level, -1 for the default.
    pub level: i32,
}

impl Default for Params {
    fn default() -> Self {
        Params { level: -1 }
    }
}

/// The Brotli decoder's state.
type BrotliDecoder = BrotliState<StandardAlloc, StandardAlloc, StandardAlloc>;

/// The engine of a [`Codec`].
enum Engine {
    Compress(Compress),
    Decompress(Decompress),
    BrotliCompress(Box<BrotliEncoderStateStruct<StandardAlloc>>),
    BrotliDecompress(Box<BrotliDecoder>),
    /// The zstd input not decoded yet, and the decoder of its frame once its header arrived.
    ZstdDecompress {
        pending: Vec<u8>,
        frame: Option<Box<ZstdFrame>>,
    },
}

/// A compressor or decompressor that takes its input in pieces.
pub struct Codec {
    format: Format,
    /// The engine, or `None` for the default codec.
    engine: Option<Engine>,
    /// Whether the decompressor reached the end of a compressed stream.
    ended: bool,
    /// Whether input after the end of the compressed stream is an error, and a gzip stream has
    /// one member.
    single_stream: bool,
}

/// A codec without an engine, which can't process data.
impl Default for Codec {
    fn default() -> Self {
        Codec {
            format: Format::Deflate,
            engine: None,
            ended: false,
            single_stream: false,
        }
    }
}

impl Codec {
    pub fn new(format: Format, params: &Params) -> Self {
        let level = params.level;
        let compress = |engine| Some(Engine::Compress(engine));
        let decompress = |engine| Some(Engine::Decompress(engine));
        let engine = match format {
            Format::Deflate => {
                compress(Compress::new_with_window_bits(compression(level), true, 15))
            }
            Format::Gzip => compress(Compress::new_gzip(compression(level), 15)),
            Format::DeflateRaw => compress(Compress::new_with_window_bits(
                compression(level),
                false,
                15,
            )),
            Format::Inflate => decompress(Decompress::new_with_window_bits(true, 15)),
            Format::Gunzip => decompress(Decompress::new_gzip(15)),
            Format::InflateRaw => decompress(Decompress::new_with_window_bits(false, 15)),
            Format::BrotliCompress => {
                let state = BrotliEncoderStateStruct::new(StandardAlloc::default());
                Some(Engine::BrotliCompress(Box::new(state)))
            }
            Format::BrotliDecompress => {
                // A strict decoder refuses large windows, which take up to 1 GiB.
                Some(Engine::BrotliDecompress(Box::new(
                    BrotliDecoder::new_strict(
                        StandardAlloc::default(),
                        StandardAlloc::default(),
                        StandardAlloc::default(),
                    ),
                )))
            }
            Format::ZstdDecompress => Some(Engine::ZstdDecompress {
                pending: Vec::new(),
                frame: None,
            }),
        };
        Codec {
            format,
            engine,
            ended: false,
            single_stream: false,
        }
    }

    /// A codec of `format` for which input after the end of the compressed stream is an error
    /// (see [`Codec::process`]), and whose gzip decompressor takes one member.
    pub fn new_single_stream(format: Format, params: &Params) -> Self {
        Codec {
            single_stream: true,
            ..Codec::new(format, params)
        }
    }

    /// Process `input` with `flush`, and append at most `limit` bytes of output to `output`. With
    /// `Flush::Finish`, a decompressor that hasn't reached the end of a compressed stream fails
    /// once it produced all output.
    ///
    /// A codec from [`Codec::new_single_stream`] fails when input follows the end of the compressed
    /// stream, after appending the output of the input before it.
    pub fn process(
        &mut self,
        input: &[u8],
        flush: Flush,
        limit: usize,
        output: &mut Vec<u8>,
    ) -> Result<Progress, ZlibError> {
        let finish = flush == Flush::Finish;
        if self.single_stream && self.ended && !input.is_empty() {
            return Err(ZlibError::trailing_data());
        }
        let progress = if let Some(Engine::Decompress(_)) = self.engine {
            self.decompress(input, limit, output)?
        } else {
            match self.engine.as_mut() {
                Some(Engine::Compress(engine)) => deflate(engine, input, flush, limit, output)?,
                Some(Engine::BrotliCompress(state)) => {
                    brotli_compress(state, input, flush, limit, output)?
                }
                Some(Engine::BrotliDecompress(_)) if self.ended => Progress::done(0),
                Some(Engine::BrotliDecompress(state)) => {
                    let (progress, ended) = brotli_decompress(state, input, limit, output)?;
                    self.ended = ended;
                    progress
                }
                Some(Engine::ZstdDecompress { .. }) if self.ended => Progress::done(input.len()),
                Some(Engine::ZstdDecompress { pending, frame }) => {
                    hold(pending, input)?;
                    if frame.is_none() {
                        // Without `Flush::Finish`, the input of an incomplete frame header is held
                        // until more arrives.
                        match zstd_frame(pending) {
                            Ok(decoder) => *frame = Some(decoder),
                            Err(error) if !finish && error.code == "Z_BUF_ERROR" => {
                                return Ok(Progress::done(input.len()));
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    let frame = frame.as_mut().expect("created above");
                    let step = zstd_decompress(frame, pending, limit, output)?;
                    let ended = step == ZstdStep::Ended;
                    if ended && self.single_stream && frame.read < pending.len() {
                        return Err(ZlibError::trailing_data());
                    }
                    pending.drain(..frame.read);
                    frame.read = 0;
                    self.ended = ended;
                    Progress {
                        consumed: input.len(),
                        done: step != ZstdStep::OutputFull,
                    }
                }
                Some(Engine::Decompress(_)) => unreachable!("handled above"),
                None => unreachable!("only the default codec has no engine"),
            }
        };
        if finish && progress.done && !self.ended && self.format.decompresses() {
            return Err(ZlibError::unexpected_end());
        }
        if self.single_stream && self.ended && progress.consumed < input.len() {
            return Err(ZlibError::trailing_data());
        }
        Ok(progress)
    }

    /// Decompress `input` into at most `room` bytes of `output`. After the end of a gzip member, a
    /// non-zero byte starts another member, and a zero byte ends the input. Bytes after the end of
    /// other formats' streams are ignored.
    fn decompress(
        &mut self,
        input: &[u8],
        mut room: usize,
        output: &mut Vec<u8>,
    ) -> Result<Progress, ZlibError> {
        let mut consumed = 0;
        loop {
            if self.ended {
                let rest = &input[consumed..];
                if self.format != Format::Gunzip
                    || self.single_stream
                    || rest.first().is_none_or(|&byte| byte == 0)
                {
                    return Ok(Progress::done(consumed));
                }
                *self = Codec::new(Format::Gunzip, &Params::default());
            }
            if room == 0 {
                return Ok(Progress::partial(consumed));
            }
            let Some(Engine::Decompress(engine)) = self.engine.as_mut() else {
                unreachable!("decompressing formats have a decompressor");
            };
            let start = grow(output, room)?;
            let space = output.len() - start;
            let (before_in, before_out) = (engine.total_in(), engine.total_out());
            let status = engine.decompress(
                &input[consumed..],
                &mut output[start..],
                FlushDecompress::None,
            );
            let produced = (engine.total_out() - before_out) as usize;
            let taken = (engine.total_in() - before_in) as usize;
            output.truncate(start + produced);
            let status = status.map_err(|error| ZlibError::decompress(&error))?;
            consumed += taken;
            room -= produced;
            if status == Status::StreamEnd {
                self.ended = true;
            } else if (produced < space && consumed == input.len()) || (produced == 0 && taken == 0)
            {
                return Ok(Progress::done(consumed));
            }
        }
    }
}

/// What a call to [`Codec::process`] did: the count of input bytes the engine took, and whether
/// it produced all the output of the input and the flush. When it didn't, the output reached the
/// limit, and a call with the rest of the input and the same flush continues.
#[derive(Clone, Copy)]
pub struct Progress {
    pub consumed: usize,
    pub done: bool,
}

impl Progress {
    fn done(consumed: usize) -> Self {
        Progress {
            consumed,
            done: true,
        }
    }

    fn partial(consumed: usize) -> Self {
        Progress {
            consumed,
            done: false,
        }
    }
}

/// Append zero bytes to `output` for an engine to write into, as many as `room` allows but at most
/// [`CHUNK`], and return where they start. Fails if allocating them fails.
fn grow(output: &mut Vec<u8>, room: usize) -> Result<usize, ZlibError> {
    let length = room.min(CHUNK);
    output
        .try_reserve(length)
        .map_err(|_| ZlibError::out_of_memory())?;
    let start = output.len();
    output.resize(start + length, 0);
    Ok(start)
}

/// Append `bytes` to `buffer`, or fail if allocating the room fails.
fn hold(buffer: &mut Vec<u8>, bytes: &[u8]) -> Result<(), ZlibError> {
    buffer
        .try_reserve(bytes.len())
        .map_err(|_| ZlibError::out_of_memory())?;
    buffer.extend_from_slice(bytes);
    Ok(())
}

/// Compress `input` with the zlib engine `engine` and `flush` into at most `room` bytes of
/// `output`.
fn deflate(
    engine: &mut Compress,
    input: &[u8],
    flush: Flush,
    mut room: usize,
    output: &mut Vec<u8>,
) -> Result<Progress, ZlibError> {
    let flush = match flush {
        Flush::None => FlushCompress::None,
        Flush::Finish => FlushCompress::Finish,
    };
    let mut consumed = 0;
    loop {
        if room == 0 {
            return Ok(Progress::partial(consumed));
        }
        let start = grow(output, room)?;
        let space = output.len() - start;
        let (before_in, before_out) = (engine.total_in(), engine.total_out());
        let status = engine.compress(&input[consumed..], &mut output[start..], flush);
        let produced = (engine.total_out() - before_out) as usize;
        output.truncate(start + produced);
        let status = status.map_err(|error| {
            ZlibError::new("Z_STREAM_ERROR", error.message().unwrap_or("stream error"))
        })?;
        let taken = (engine.total_in() - before_in) as usize;
        consumed += taken;
        room -= produced;
        // A call that takes no input and produces no output while input remains makes no
        // progress, which happens for input with `Z_FINISH` after the end of the stream.
        if status == Status::BufError && taken == 0 && produced == 0 && consumed < input.len() {
            return Err(ZlibError::buffer());
        }
        // The engine is done once it consumed all input and left output space unused.
        if status == Status::StreamEnd || (consumed == input.len() && produced < space) {
            return Ok(Progress::done(consumed));
        }
    }
}

/// Compress `input` with the Brotli encoder `state` into at most `room` bytes of `output`, with
/// the operation `flush` selects: `BROTLI_OPERATION_PROCESS` for `Flush::None`, and
/// `BROTLI_OPERATION_FINISH` for `Flush::Finish`.
fn brotli_compress(
    state: &mut BrotliEncoderStateStruct<StandardAlloc>,
    mut input: &[u8],
    flush: Flush,
    mut room: usize,
    output: &mut Vec<u8>,
) -> Result<Progress, ZlibError> {
    let operation = match flush {
        Flush::None if input.is_empty() => return Ok(Progress::done(0)),
        Flush::None => BrotliEncoderOperation::BROTLI_OPERATION_PROCESS,
        Flush::Finish => BrotliEncoderOperation::BROTLI_OPERATION_FINISH,
    };
    let finish = flush == Flush::Finish;
    let total = input.len();
    loop {
        if room == 0 {
            return Ok(Progress::partial(total - input.len()));
        }
        let start = grow(output, room)?;
        let mut available_in = input.len();
        let mut input_offset = 0;
        let mut available_out = output.len() - start;
        let mut output_offset = 0;
        let compressed = state.compress_stream(
            operation,
            &mut available_in,
            input,
            &mut input_offset,
            &mut available_out,
            &mut output[start..],
            &mut output_offset,
            &mut None,
            &mut |_, _, _, _| (),
        );
        output.truncate(start + output_offset);
        input = &input[input_offset..];
        room -= output_offset;
        if !compressed {
            return Err(ZlibError::data("Compression failed"));
        }
        let done = if finish {
            state.is_finished()
        } else {
            input.is_empty() && !state.has_more_output()
        };
        if done {
            return Ok(Progress::done(total - input.len()));
        }
    }
}

/// Decompress `input` with the Brotli decoder `state` into at most `room` bytes of `output`.
/// Returns the progress and whether the compressed stream ended. Bytes after its end are ignored.
fn brotli_decompress(
    state: &mut BrotliDecoder,
    mut input: &[u8],
    mut room: usize,
    output: &mut Vec<u8>,
) -> Result<(Progress, bool), ZlibError> {
    let total = input.len();
    loop {
        if room == 0 {
            return Ok((Progress::partial(total - input.len()), false));
        }
        let start = grow(output, room)?;
        let mut available_in = input.len();
        let mut input_offset = 0;
        let mut available_out = output.len() - start;
        let mut output_offset = 0;
        let mut total_out = 0;
        let result = BrotliDecompressStream(
            &mut available_in,
            &mut input_offset,
            input,
            &mut available_out,
            &mut output_offset,
            &mut output[start..],
            &mut total_out,
            state,
        );
        output.truncate(start + output_offset);
        input = &input[input_offset..];
        room -= output_offset;
        match result {
            BrotliResult::ResultSuccess => return Ok((Progress::done(total - input.len()), true)),
            // A decoder that filled the buffer can have more output after consuming all input.
            BrotliResult::NeedsMoreInput if available_out > 0 => {
                return Ok((Progress::done(total - input.len()), false));
            }
            BrotliResult::NeedsMoreInput | BrotliResult::NeedsMoreOutput => {}
            BrotliResult::ResultFailure => {
                return Err(ZlibError::data("Decompression failed"));
            }
        }
    }
}

/// The largest block content of a zstd frame.
const ZSTD_MAX_BLOCK: usize = 128 * 1024;

/// The zstd frame a decompressor decodes: the decoder, the count of input bytes it read, whether
/// the frame header declares the size of the content, whether the frame ends with a checksum,
/// and the count of bytes produced.
struct ZstdFrame {
    decoder: FrameDecoder,
    read: usize,
    declares_size: bool,
    checksum: bool,
    produced: u64,
}

/// How a call of [`zstd_decompress`] ended.
#[derive(PartialEq, Eq)]
enum ZstdStep {
    /// The frame ended, and all its output was produced.
    Ended,
    /// The next block hasn't arrived whole.
    NeedsInput,
    /// The output reached the limit.
    OutputFull,
}

/// Whether `input`, which starts at a block of a zstd frame, holds all of that block, and the
/// checksum after it if the block is the last and the frame has a `checksum`. A block whose header
/// is invalid counts as whole, so that decoding it fails.
fn zstd_block_arrived(input: &[u8], checksum: bool) -> bool {
    let &[first, second, third, ..] = input else {
        return false;
    };
    let header = usize::from(first) | usize::from(second) << 8 | usize::from(third) << 16;
    let size = header >> 3;
    let content = match (header >> 1) & 3 {
        // An RLE block holds one byte.
        1 => 1,
        // The reserved block type.
        3 => return true,
        _ => size,
    };
    if size > ZSTD_MAX_BLOCK {
        return true;
    }
    let trailer = if header & 1 != 0 && checksum { 4 } else { 0 };
    input.len() >= 3 + content + trailer
}

/// The decoder of the first zstd frame in `input`. Skippable frames before it are skipped.
fn zstd_frame(input: &[u8]) -> Result<Box<ZstdFrame>, ZlibError> {
    let mut rest = input;
    let mut decoder = FrameDecoder::new();
    loop {
        if rest.is_empty() {
            return Err(ZlibError::unexpected_end());
        }
        // A frame starts with the magic number 0xFD2FB528, and a skippable frame with one from
        // 0x184D2A50 to 0x184D2A5F, both little-endian.
        let head = &rest[..rest.len().min(4)];
        let frame = head == &[0x28, 0xb5, 0x2f, 0xfd][..head.len()];
        let skippable = head[0] & 0xf0 == 0x50 && head[1..] == [0x2a, 0x4d, 0x18][..head.len() - 1];
        if !frame && !skippable {
            return Err(ZlibError::data(ZSTD_PREFIX_UNKNOWN));
        }
        // The frame header descriptor's `Frame_Content_Size_flag` and `Single_Segment_flag`
        // tell whether the header holds the size of the frame's content.
        let descriptor = rest.get(4).copied().unwrap_or(0);
        let declares_size = frame && (descriptor >> 6 != 0 || descriptor & 0x20 != 0);
        let checksum = descriptor & 0x04 != 0;
        // Its reserved bit must be 0.
        if frame && descriptor & 0x08 != 0 {
            return Err(ZlibError::data(ZSTD_FRAME_PARAMETER_UNSUPPORTED));
        }
        match decoder.init(&mut rest) {
            Ok(()) => {
                return Ok(Box::new(ZstdFrame {
                    decoder,
                    read: input.len() - rest.len(),
                    declares_size,
                    checksum,
                    produced: 0,
                }))
            }
            Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
                length,
                ..
            })) => {
                rest = rest
                    .get(length as usize..)
                    .ok_or_else(ZlibError::unexpected_end)?;
            }
            Err(error) => return Err(ZlibError::zstd(&error)),
        }
    }
}

/// Decode the blocks of `frame` in `input` that arrived whole into at most `room` bytes of
/// `output`. The bytes after the frame are ignored.
fn zstd_decompress(
    frame: &mut ZstdFrame,
    input: &[u8],
    mut room: usize,
    output: &mut Vec<u8>,
) -> Result<ZstdStep, ZlibError> {
    loop {
        if room == 0 {
            return Ok(ZstdStep::OutputFull);
        }
        let available = frame.decoder.can_collect();
        if available > 0 {
            let start = grow(output, room.min(available))?;
            let read = std::io::Read::read(&mut frame.decoder, &mut output[start..]);
            let count = read.as_ref().copied().unwrap_or(0);
            output.truncate(start + count);
            read.map_err(|_| ZlibError::data(ZSTD_CORRUPTION_DETECTED))?;
            room -= count;
            frame.produced += count as u64;
            continue;
        }
        if frame.decoder.is_finished() {
            if frame.declares_size && frame.produced != frame.decoder.content_size() {
                return Err(ZlibError::data(ZSTD_CORRUPTION_DETECTED));
            }
            if let (Some(expected), Some(actual)) = (
                frame.decoder.get_checksum_from_data(),
                frame.decoder.get_calculated_checksum(),
            ) {
                if expected != actual {
                    return Err(ZlibError::data(ZSTD_CHECKSUM_WRONG));
                }
            }
            return Ok(ZstdStep::Ended);
        }
        let mut source = &input[frame.read..];
        if !zstd_block_arrived(source, frame.checksum) {
            return Ok(ZstdStep::NeedsInput);
        }
        frame
            .decoder
            .decode_blocks(&mut source, BlockDecodingStrategy::UptoBlocks(1))
            .map_err(|error| ZlibError::zstd(&error))?;
        frame.read = input.len() - source.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The value of `result`, or a panic with its error's code and message.
    fn ok<T>(result: Result<T, ZlibError>) -> T {
        result.unwrap_or_else(|error| panic!("{}: {}", error.code, error.message))
    }

    /// The output of `codec` for `input` with `flush`, in calls of at most `limit` bytes of output,
    /// each with the rest of the input, until a call is done.
    fn convert(codec: &mut Codec, input: &[u8], flush: Flush, limit: usize) -> Vec<u8> {
        let mut output = Vec::new();
        let mut offset = 0;
        loop {
            let progress = ok(codec.process(&input[offset..], flush, limit, &mut output));
            offset += progress.consumed;
            if progress.done {
                return output;
            }
        }
    }

    /// Bytes that compress, with matches at many distances.
    fn sample(length: usize) -> Vec<u8> {
        (0..length as u64)
            .map(|index| {
                let position = (index * index / 7 + index / 13) % 36;
                b"abcdefghijklmnopqrstuvwxyz0123456789"[position as usize]
            })
            .collect()
    }

    #[test]
    fn zlib_finish_after_end_fails() {
        for format in [Format::Deflate, Format::Gzip, Format::DeflateRaw] {
            let mut codec = Codec::new(format, &Params::default());
            convert(&mut codec, b"abc", Flush::Finish, usize::MAX);
            let mut output = Vec::new();
            let error = codec
                .process(b"def", Flush::Finish, usize::MAX, &mut output)
                .err()
                .expect("input after the end fails");
            assert_eq!(error.code, "Z_BUF_ERROR");
            assert_eq!(error.message, "buffer error");
        }
    }

    #[test]
    fn brotli_decompresses_all_output_before_the_end() {
        use std::io::Write;
        let input = sample(36_000);
        // A flush makes the compressor write all of the input without ending the stream.
        let mut compressor = brotli::CompressorWriter::new(Vec::new(), 4096, 11, 22);
        compressor.write_all(&input).unwrap();
        compressor.flush().unwrap();
        let compressed = compressor.get_ref();
        for limit in [1024, 16 * 1024, 65536, usize::MAX] {
            let mut decompressor = Codec::new(Format::BrotliDecompress, &Params::default());
            let output = convert(&mut decompressor, compressed, Flush::None, limit);
            assert_eq!(output, input, "limit {limit}");
        }
    }

    #[test]
    fn zstd_decompresses_without_finishing() {
        let input = sample(1000);
        let frame = ruzstd::encoding::compress_to_vec(
            input.as_slice(),
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        let mut decompressor = Codec::new(Format::ZstdDecompress, &Params::default());
        let output = convert(&mut decompressor, &frame, Flush::None, usize::MAX);
        assert_eq!(output, input);

        // Without `Flush::Finish`, input that ends inside the header or a block is held until the
        // rest arrives.
        let end = frame.len() - 3;
        let mut decompressor = Codec::new(Format::ZstdDecompress, &Params::default());
        for part in [&frame[..2], &frame[2..7], &frame[7..end]] {
            assert!(convert(&mut decompressor, part, Flush::None, usize::MAX).is_empty());
        }
        let output = convert(&mut decompressor, &frame[end..], Flush::Finish, usize::MAX);
        assert_eq!(output, input);

        // With `Flush::Finish`, such input fails.
        let mut decompressor = Codec::new(Format::ZstdDecompress, &Params::default());
        let mut output = Vec::new();
        let error = decompressor
            .process(&frame[..end], Flush::Finish, usize::MAX, &mut output)
            .err()
            .expect("truncated input fails");
        assert_eq!(error.code, "Z_BUF_ERROR");
    }
}
