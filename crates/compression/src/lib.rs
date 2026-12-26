// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Compressors and decompressors for the deflate, zlib, gzip, Brotli and zstd formats, which take
//! their input in pieces and limit the output each call produces.
//!
//! The codecs use the `flate2` crate's zlib engine, the `brotli` crate and the `ruzstd` crate.
//! `ruzstd` compresses at one level, which is close to zstd's level 1.
//!
//! The zstd compressor holds its input until a flush. `Flush::Finish` compresses the input into
//! one frame, and the other flushes write it as uncompressed blocks of a frame that the next
//! `Flush::Finish` ends with uncompressed blocks. The zstd decompressor decodes each block once
//! all of it has arrived. Until a frame ends, as many bytes of its output as its window size are
//! held back.
//!
//! Errors have the messages, code names and numbers of Node.js's zlib errors.

use brotli::enc::encode::{
    BrotliEncoderOperation, BrotliEncoderParameter, BrotliEncoderStateStruct,
};
use brotli::enc::StandardAlloc;
use brotli::{BrotliDecompressStream, BrotliResult, BrotliState};
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};

/// Node.js's code names of the Brotli decoder's errors: `ERR_` and the name of the constant without
/// `BROTLI_DECODER`, by error code.
const BROTLI_ERROR_CODES: [(i32, &str); 25] = [
    (-1, "ERR__ERROR_FORMAT_EXUBERANT_NIBBLE"),
    (-2, "ERR__ERROR_FORMAT_RESERVED"),
    (-3, "ERR__ERROR_FORMAT_EXUBERANT_META_NIBBLE"),
    (-4, "ERR__ERROR_FORMAT_SIMPLE_HUFFMAN_ALPHABET"),
    (-5, "ERR__ERROR_FORMAT_SIMPLE_HUFFMAN_SAME"),
    (-6, "ERR__ERROR_FORMAT_CL_SPACE"),
    (-7, "ERR__ERROR_FORMAT_HUFFMAN_SPACE"),
    (-8, "ERR__ERROR_FORMAT_CONTEXT_MAP_REPEAT"),
    (-9, "ERR__ERROR_FORMAT_BLOCK_LENGTH_1"),
    (-10, "ERR__ERROR_FORMAT_BLOCK_LENGTH_2"),
    (-11, "ERR__ERROR_FORMAT_TRANSFORM"),
    (-12, "ERR__ERROR_FORMAT_DICTIONARY"),
    (-13, "ERR__ERROR_FORMAT_WINDOW_BITS"),
    (-14, "ERR__ERROR_FORMAT_PADDING_1"),
    (-15, "ERR__ERROR_FORMAT_PADDING_2"),
    (-16, "ERR__ERROR_FORMAT_DISTANCE"),
    (-19, "ERR__ERROR_DICTIONARY_NOT_SET"),
    (-20, "ERR__ERROR_INVALID_ARGUMENTS"),
    (-21, "ERR__ERROR_ALLOC_CONTEXT_MODES"),
    (-22, "ERR__ERROR_ALLOC_TREE_GROUPS"),
    (-25, "ERR__ERROR_ALLOC_CONTEXT_MAP"),
    (-26, "ERR__ERROR_ALLOC_RING_BUFFER_1"),
    (-27, "ERR__ERROR_ALLOC_RING_BUFFER_2"),
    (-30, "ERR__ERROR_ALLOC_BLOCK_TYPE_TREES"),
    (-31, "ERR__ERROR_UNREACHABLE"),
];

/// zstd's errors for input that doesn't start with a frame, for corrupt frames, for frame headers
/// with the reserved bit set and for frames whose checksum doesn't match their content: the
/// message, the code name and its number.
const ZSTD_PREFIX_UNKNOWN: (&str, &str, i32) =
    ("Unknown frame descriptor", "ZSTD_error_prefix_unknown", 10);
const ZSTD_CORRUPTION_DETECTED: (&str, &str, i32) = (
    "Data corruption detected",
    "ZSTD_error_corruption_detected",
    20,
);
const ZSTD_FRAME_PARAMETER_UNSUPPORTED: (&str, &str, i32) = (
    "Unsupported frame parameter",
    "ZSTD_error_frameParameter_unsupported",
    14,
);
const ZSTD_CHECKSUM_WRONG: (&str, &str, i32) = (
    "Restored data doesn't match checksum",
    "ZSTD_error_checksum_wrong",
    22,
);

/// The size of the output buffer each step of the engine fills.
const CHUNK: usize = 16 * 1024;

/// A compression format, or the decompression of one. `Unzip` decompresses gzip or zlib,
/// whichever the input starts with.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Deflate,
    Inflate,
    Gzip,
    Gunzip,
    DeflateRaw,
    InflateRaw,
    Unzip,
    BrotliCompress,
    BrotliDecompress,
    ZstdCompress,
    ZstdDecompress,
}

impl Format {
    pub fn decompresses(self) -> bool {
        matches!(
            self,
            Format::Inflate
                | Format::Gunzip
                | Format::InflateRaw
                | Format::Unzip
                | Format::BrotliDecompress
                | Format::ZstdDecompress
        )
    }
}

/// How much of the compressed data a call to [`Codec::process`] produces.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum Flush {
    /// Only what the engine doesn't buffer.
    #[default]
    None,
    /// Everything up to the end of the input, as `Z_SYNC_FLUSH` does.
    Sync,
    /// Everything up to the end of the input, as `Z_FULL_FLUSH` does.
    Full,
    /// Everything, ending the compressed stream.
    Finish,
}

/// A zlib error: the message, the code name, such as `Z_DATA_ERROR`, and its number, or
/// `ERR_BUFFER_TOO_LARGE`, a `RangeError` without a number.
pub struct ZlibError {
    pub message: String,
    pub code: &'static str,
    pub errno: Option<i32>,
}

impl ZlibError {
    fn data(message: Option<&str>) -> Self {
        ZlibError {
            message: message.unwrap_or("invalid data").to_string(),
            code: "Z_DATA_ERROR",
            errno: Some(-3),
        }
    }

    fn stream(message: Option<&str>) -> Self {
        ZlibError {
            message: message.unwrap_or("stream error").to_string(),
            code: "Z_STREAM_ERROR",
            errno: Some(-2),
        }
    }

    /// The error of a decompression that failed with `error`: `Z_NEED_DICT` for data that needs a
    /// dictionary, and a [`ZlibError::data`] error otherwise.
    fn decompress(error: &flate2::DecompressError) -> Self {
        if error.needs_dictionary().is_some() {
            return ZlibError {
                message: "Missing dictionary".into(),
                code: "Z_NEED_DICT",
                errno: Some(2),
            };
        }
        ZlibError::data(error.message())
    }

    fn unexpected_end() -> Self {
        ZlibError {
            message: "unexpected end of file".into(),
            code: "Z_BUF_ERROR",
            errno: Some(-5),
        }
    }

    /// zlib's error for input with `Z_FINISH` after the end of the compressed stream.
    fn buffer() -> Self {
        ZlibError {
            message: "buffer error".into(),
            code: "Z_BUF_ERROR",
            errno: Some(-5),
        }
    }

    /// The error of input after the end of a compressed stream.
    pub fn trailing_data() -> Self {
        ZlibError {
            message: "Trailing junk found after the end of the compressed stream".into(),
            code: "ERR_TRAILING_JUNK_AFTER_STREAM_END",
            errno: None,
        }
    }

    /// Whether the codec appended all output of its input before failing, which it does for
    /// [`ZlibError::trailing_data`] and for the end of input in the middle of a compressed stream.
    pub fn follows_output(&self) -> bool {
        matches!(
            self.code,
            "Z_BUF_ERROR" | "ERR_TRAILING_JUNK_AFTER_STREAM_END"
        )
    }

    pub fn too_large(message: String) -> Self {
        ZlibError {
            message,
            code: "ERR_BUFFER_TOO_LARGE",
            errno: None,
        }
    }

    /// The `RangeError` without a code of an output buffer that can't be allocated.
    fn out_of_memory() -> Self {
        ZlibError {
            message: "Array buffer allocation failed".into(),
            code: "",
            errno: None,
        }
    }

    /// The error of a Brotli decoder that failed with the error code `code`.
    fn brotli(code: i32) -> Self {
        let name = BROTLI_ERROR_CODES
            .iter()
            .find(|&&(value, _)| value == code)
            .map_or("ERR__ERROR_UNREACHABLE", |&(_, name)| name);
        ZlibError {
            message: "Decompression failed".into(),
            code: name,
            errno: Some(code),
        }
    }

    /// The zstd error `code`: its message, code name and number.
    fn zstd_code((message, code, errno): (&str, &'static str, i32)) -> Self {
        ZlibError {
            message: message.into(),
            code,
            errno: Some(errno),
        }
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
        ZlibError::zstd_code(match error {
            FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::BadMagicNumber(_)) => {
                ZSTD_PREFIX_UNKNOWN
            }
            FrameDecoderError::WindowSizeTooBig { .. } => (
                "Frame requires too much memory for decoding",
                "ZSTD_error_frameParameter_windowTooLarge",
                16,
            ),
            _ => ZSTD_CORRUPTION_DETECTED,
        })
    }
}

/// The compression level for the `level` option `level`, where values outside 0 to 9 select
/// the default.
fn compression(level: i32) -> Compression {
    match u32::try_from(level) {
        Ok(level) if level <= 9 => Compression::new(level),
        _ => Compression::default(),
    }
}

/// The options a [`Codec`] is created with.
#[derive(Clone)]
pub struct Params {
    /// The zlib compression level, -1 for the default.
    pub level: i32,
    /// The Brotli parameters: the keys, which are `BROTLI_PARAM_*` values for a compressor and
    /// `BROTLI_DECODER_PARAM_*` values for a decompressor, and their values.
    pub brotli: Vec<(u32, u32)>,
}

impl Default for Params {
    fn default() -> Self {
        Params {
            level: -1,
            brotli: Vec::new(),
        }
    }
}

/// The `BROTLI_PARAM_MODE`, `BROTLI_MODE_FONT` and `BROTLI_PARAM_LARGE_WINDOW` values.
const BROTLI_PARAM_MODE: u32 = 0;
const BROTLI_MODE_FONT: u32 = 2;
const BROTLI_PARAM_LARGE_WINDOW: u32 = 6;

/// The Brotli encoder parameter with the `BROTLI_PARAM_*` value `key`. `BROTLI_PARAM_NPOSTFIX` and
/// `BROTLI_PARAM_NDIRECT` have none, so they have no effect.
fn brotli_parameter(key: u32) -> Option<BrotliEncoderParameter> {
    Some(match key {
        0 => BrotliEncoderParameter::BROTLI_PARAM_MODE,
        1 => BrotliEncoderParameter::BROTLI_PARAM_QUALITY,
        2 => BrotliEncoderParameter::BROTLI_PARAM_LGWIN,
        3 => BrotliEncoderParameter::BROTLI_PARAM_LGBLOCK,
        4 => BrotliEncoderParameter::BROTLI_PARAM_DISABLE_LITERAL_CONTEXT_MODELING,
        5 => BrotliEncoderParameter::BROTLI_PARAM_SIZE_HINT,
        6 => BrotliEncoderParameter::BROTLI_PARAM_LARGE_WINDOW,
        _ => return None,
    })
}

/// The Brotli decoder parameter that allows windows of more than 16 MiB.
const BROTLI_DECODER_PARAM_LARGE_WINDOW: u32 = 1;

/// The Brotli decoder's state.
type BrotliDecoder = BrotliState<StandardAlloc, StandardAlloc, StandardAlloc>;

/// The engine of a [`Codec`].
enum Engine {
    Compress(Compress),
    Decompress(Decompress),
    BrotliCompress(Box<BrotliEncoderStateStruct<StandardAlloc>>),
    BrotliDecompress(Box<BrotliDecoder>),
    ZstdCompress(ZstdCompressor),
    /// The zstd input not decoded yet, and the decoder of its frame once its header arrived.
    ZstdDecompress {
        pending: Vec<u8>,
        frame: Option<Box<ZstdFrame>>,
    },
}

/// A compressor or decompressor that takes its input in pieces.
pub struct Codec {
    /// The format, which `Unzip` replaces with the format it detects.
    format: Format,
    /// The format the codec was created for, which `reset` restores.
    created: Format,
    params: Params,
    /// The engine, or `None` for `Unzip` until two bytes have arrived.
    engine: Option<Engine>,
    /// The input `Unzip` buffers until two bytes have arrived.
    held: Vec<u8>,
    /// Whether the decompressor reached the end of a compressed stream.
    ended: bool,
    /// Whether input after the end of the compressed stream is an error, and a gzip stream has
    /// one member.
    single_stream: bool,
}

impl Default for Codec {
    fn default() -> Self {
        Codec::closed(Format::Deflate, Params::default())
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
            Format::Unzip => None,
            Format::BrotliCompress => {
                let mut state = BrotliEncoderStateStruct::new(StandardAlloc::default());
                // The `brotli` crate's encoder panics at quality 11 with font mode and a large
                // window, so we compress in the generic mode when the window is large.
                let large_window = params
                    .brotli
                    .iter()
                    .any(|&(key, value)| key == BROTLI_PARAM_LARGE_WINDOW && value != 0);
                for &(key, value) in &params.brotli {
                    if large_window && key == BROTLI_PARAM_MODE && value == BROTLI_MODE_FONT {
                        continue;
                    }
                    if let Some(parameter) = brotli_parameter(key) {
                        state.set_parameter(parameter, value);
                    }
                }
                Some(Engine::BrotliCompress(Box::new(state)))
            }
            Format::BrotliDecompress => {
                // A large window takes up to 1 GiB, so the input can only select one if the
                // parameter allows it.
                let large_window = params
                    .brotli
                    .iter()
                    .rfind(|&&(key, _)| key == BROTLI_DECODER_PARAM_LARGE_WINDOW)
                    .is_some_and(|&(_, value)| value != 0);
                let new = match large_window {
                    true => BrotliDecoder::new,
                    false => BrotliDecoder::new_strict,
                };
                Some(Engine::BrotliDecompress(Box::new(new(
                    StandardAlloc::default(),
                    StandardAlloc::default(),
                    StandardAlloc::default(),
                ))))
            }
            Format::ZstdCompress => Some(Engine::ZstdCompress(ZstdCompressor::default())),
            Format::ZstdDecompress => Some(Engine::ZstdDecompress {
                pending: Vec::new(),
                frame: None,
            }),
        };
        Codec {
            engine,
            ..Codec::closed(format, params.clone())
        }
    }

    /// A codec of `format` for which input after the end of the compressed stream is an error
    /// that [`ZlibError::trailing_data`] describes, and whose gzip decompressor takes one member.
    pub fn new_single_stream(format: Format, params: &Params) -> Self {
        Codec {
            single_stream: true,
            ..Codec::new(format, params)
        }
    }

    /// A codec without an engine, which holds no compression state.
    pub fn closed(format: Format, params: Params) -> Self {
        Codec {
            format,
            created: format,
            params,
            engine: None,
            held: Vec::new(),
            ended: false,
            single_stream: false,
        }
    }

    /// The format, which an `Unzip` codec replaces with the format it detects.
    pub fn format(&self) -> Format {
        self.format
    }

    /// The format the codec was created for.
    pub fn created(&self) -> Format {
        self.created
    }

    pub fn params(&self) -> &Params {
        &self.params
    }

    /// Set the zlib compression level of the codec and its `params`. A zlib compressor keeps its
    /// level, and `params` keep theirs, when `flate2` fails to change the level.
    pub fn set_level(&mut self, level: i32) {
        let changed = match self.engine.as_mut() {
            Some(Engine::Compress(engine)) => engine.set_level(compression(level)).is_ok(),
            _ => true,
        };
        if changed {
            self.params.level = level;
        }
    }

    /// Process `input` with `flush`, and append at most `limit` bytes of output to `output`. With
    /// `Flush::Finish`, a decompressor that hasn't reached the end of a compressed stream fails
    /// once it produced all output. Decompressors ignore the other flushes.
    ///
    /// A codec from [`Codec::new_single_stream`] fails with [`ZlibError::trailing_data`] when
    /// input follows the end of the compressed stream, after appending the output of the input
    /// before it.
    pub fn process(
        &mut self,
        input: &[u8],
        flush: Flush,
        limit: usize,
        output: &mut Vec<u8>,
    ) -> Result<Progress, ZlibError> {
        let finish = flush == Flush::Finish;
        let start = output.len();
        if self.single_stream && self.ended && !input.is_empty() {
            return Err(ZlibError::trailing_data());
        }
        if self.engine.is_none() {
            let mut head = self.held.clone();
            head.extend(input.iter().take(2));
            if head.len() < 2 && !finish {
                self.held.extend_from_slice(input);
                return Ok(Progress::done(input.len()));
            }
            let format = if head.starts_with(&[0x1f, 0x8b]) {
                Format::Gunzip
            } else {
                Format::Inflate
            };
            // At most one byte is held, which is too short for a header and produces no output.
            let held = std::mem::take(&mut self.held);
            self.restart(format);
            self.decompress(&held, limit, output)?;
        }
        let room = limit.saturating_sub(output.len() - start);
        let progress = if let Some(Engine::Decompress(_)) = self.engine {
            self.decompress(input, room, output)?
        } else {
            match self.engine.as_mut() {
                // A flush before the first input doesn't produce output, and leaves the engine able
                // to change its level.
                Some(Engine::Compress(engine))
                    if input.is_empty() && engine.total_in() == 0 && !finish =>
                {
                    Progress::done(0)
                }
                Some(Engine::Compress(engine)) => deflate(engine, input, flush, room, output)?,
                Some(Engine::BrotliCompress(state)) => {
                    brotli_compress(state, input, flush, room, output)?
                }
                Some(Engine::BrotliDecompress(_)) if self.ended => Progress::done(0),
                Some(Engine::BrotliDecompress(state)) => {
                    let (progress, ended) = brotli_decompress(state, input, room, output)?;
                    self.ended = ended;
                    progress
                }
                Some(Engine::ZstdCompress(compressor)) => {
                    compressor.process(input, flush, room, output)?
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
                    let step = zstd_decompress(frame, pending, room, output)?;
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
                Some(Engine::Decompress(_)) | None => {
                    unreachable!("the engine was created above")
                }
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

    /// Replace the codec's state with that of a new codec for `format`, keeping the format the
    /// codec was created for and whether it is single-stream.
    fn restart(&mut self, format: Format) {
        *self = Codec {
            created: self.created,
            single_stream: self.single_stream,
            ..Codec::new(format, &self.params)
        };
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
                self.restart(Format::Gunzip);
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
        Flush::Sync => FlushCompress::Sync,
        Flush::Full => FlushCompress::Full,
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
        let status = status.map_err(|error| ZlibError::stream(error.message()))?;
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
/// the operation `flush` selects: `BROTLI_OPERATION_PROCESS` for `Flush::None`,
/// `BROTLI_OPERATION_FINISH` for `Flush::Finish`, and `BROTLI_OPERATION_FLUSH` otherwise.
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
        Flush::Sync | Flush::Full => BrotliEncoderOperation::BROTLI_OPERATION_FLUSH,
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
            return Err(ZlibError::data(Some("Compression failed")));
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
                return Err(ZlibError::brotli(state.error_code as i32));
            }
        }
    }
}

/// The zstd frame header a compressor starts a frame with at a flush: the magic number, a frame
/// header descriptor without a content size, checksum or dictionary, and a window size of 2 MiB.
/// zstd's streaming compressor writes the same header.
const ZSTD_STREAM_HEADER: [u8; 6] = [0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x58];

/// The largest block content of a zstd frame.
const ZSTD_MAX_BLOCK: usize = 128 * 1024;

/// A zstd compressor: the input not compressed yet, whether a flush started a frame that hasn't
/// ended, and the compressed bytes not produced yet, from `produced` on.
#[derive(Default)]
struct ZstdCompressor {
    pending: Vec<u8>,
    started: bool,
    queued: Vec<u8>,
    produced: usize,
}

impl ZstdCompressor {
    /// Hold `input`, compress the input held as `flush` selects, and append at most `room` bytes
    /// of the compressed bytes to `output`. When compressed bytes of an earlier call remain, the
    /// call only appends them.
    fn process(
        &mut self,
        input: &[u8],
        flush: Flush,
        room: usize,
        output: &mut Vec<u8>,
    ) -> Result<Progress, ZlibError> {
        hold(&mut self.pending, input)?;
        if self.produced == self.queued.len() {
            self.queued.clear();
            self.produced = 0;
            match flush {
                Flush::None => {}
                Flush::Sync | Flush::Full if self.pending.is_empty() => {}
                Flush::Sync | Flush::Full => self.queue_blocks(false)?,
                Flush::Finish if self.started => self.queue_blocks(true)?,
                Flush::Finish => {
                    self.queued = ruzstd::encoding::compress_to_vec(
                        self.pending.as_slice(),
                        ruzstd::encoding::CompressionLevel::Fastest,
                    );
                    self.pending.clear();
                }
            }
        }
        let count = room.min(self.queued.len() - self.produced);
        hold(output, &self.queued[self.produced..self.produced + count])?;
        self.produced += count;
        Ok(Progress {
            consumed: input.len(),
            done: self.produced == self.queued.len(),
        })
    }

    /// Queue the input held as uncompressed blocks, after [`ZSTD_STREAM_HEADER`] if no frame was
    /// started. With `last`, the last block ends the frame, and is empty if no input is held.
    fn queue_blocks(&mut self, last: bool) -> Result<(), ZlibError> {
        if !self.started {
            hold(&mut self.queued, &ZSTD_STREAM_HEADER)?;
            self.started = true;
        }
        let count = self.pending.len().div_ceil(ZSTD_MAX_BLOCK).max(1);
        for (index, block) in self.pending.chunks(ZSTD_MAX_BLOCK).enumerate() {
            let is_last = last && index + 1 == count;
            hold(
                &mut self.queued,
                &zstd_raw_block_header(block.len(), is_last),
            )?;
            hold(&mut self.queued, block)?;
        }
        if last && self.pending.is_empty() {
            hold(&mut self.queued, &zstd_raw_block_header(0, true))?;
        }
        self.pending.clear();
        self.started = !last;
        Ok(())
    }
}

/// The header of an uncompressed zstd block of `size` bytes, at most [`ZSTD_MAX_BLOCK`], which
/// ends the frame if `last`.
fn zstd_raw_block_header(size: usize, last: bool) -> [u8; 3] {
    let header = (size << 3) | usize::from(last);
    [header as u8, (header >> 8) as u8, (header >> 16) as u8]
}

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

/// The decoder of the first zstd frame in `input`, as Node.js decodes it. Skippable frames before
/// it are skipped.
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
            return Err(ZlibError::zstd_code(ZSTD_PREFIX_UNKNOWN));
        }
        // The frame header descriptor's `Frame_Content_Size_flag` and `Single_Segment_flag`
        // tell whether the header holds the size of the frame's content.
        let descriptor = rest.get(4).copied().unwrap_or(0);
        let declares_size = frame && (descriptor >> 6 != 0 || descriptor & 0x20 != 0);
        let checksum = descriptor & 0x04 != 0;
        // Its reserved bit must be 0.
        if frame && descriptor & 0x08 != 0 {
            return Err(ZlibError::zstd_code(ZSTD_FRAME_PARAMETER_UNSUPPORTED));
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
            read.map_err(|_| ZlibError::zstd_code(ZSTD_CORRUPTION_DETECTED))?;
            room -= count;
            frame.produced += count as u64;
            continue;
        }
        if frame.decoder.is_finished() {
            if frame.declares_size && frame.produced != frame.decoder.content_size() {
                return Err(ZlibError::zstd_code(ZSTD_CORRUPTION_DETECTED));
            }
            if let (Some(expected), Some(actual)) = (
                frame.decoder.get_checksum_from_data(),
                frame.decoder.get_calculated_checksum(),
            ) {
                if expected != actual {
                    return Err(ZlibError::zstd_code(ZSTD_CHECKSUM_WRONG));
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
    fn brotli_font_mode_with_large_window() {
        let params = Params {
            level: -1,
            brotli: vec![
                (BROTLI_PARAM_MODE, BROTLI_MODE_FONT),
                (BROTLI_PARAM_LARGE_WINDOW, 1),
            ],
        };
        for input in [&b""[..], b"abc", &sample(100_000)] {
            let mut compressor = Codec::new(Format::BrotliCompress, &params);
            let compressed = convert(&mut compressor, input, Flush::Finish, usize::MAX);
            let mut state = BrotliState::new(
                StandardAlloc::default(),
                StandardAlloc::default(),
                StandardAlloc::default(),
            );
            state.large_window = true;
            let mut decompressed = vec![0; input.len() + 1];
            let (mut available_in, mut input_offset) = (compressed.len(), 0);
            let (mut available_out, mut output_offset, mut total_out) = (decompressed.len(), 0, 0);
            let result = BrotliDecompressStream(
                &mut available_in,
                &mut input_offset,
                &compressed,
                &mut available_out,
                &mut output_offset,
                &mut decompressed,
                &mut total_out,
                &mut state,
            );
            assert!(matches!(result, BrotliResult::ResultSuccess));
            assert_eq!(&decompressed[..output_offset], input);
        }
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
            assert_eq!((error.code, error.errno), ("Z_BUF_ERROR", Some(-5)));
            assert_eq!(error.message, "buffer error");
        }
    }

    #[test]
    fn brotli_flush_decompresses_all_output() {
        let input = sample(36_000);
        let mut compressor = Codec::new(Format::BrotliCompress, &Params::default());
        let compressed = convert(&mut compressor, &input, Flush::Sync, usize::MAX);
        for limit in [1024, 16 * 1024, 65536, usize::MAX] {
            let mut decompressor = Codec::new(Format::BrotliDecompress, &Params::default());
            let output = convert(&mut decompressor, &compressed, Flush::Sync, limit);
            assert_eq!(output, input, "limit {limit}");
        }
    }

    #[test]
    fn zstd_flush_writes_uncompressed_blocks() {
        let mut compressor = Codec::new(Format::ZstdCompress, &Params::default());
        assert!(convert(&mut compressor, b"abc", Flush::None, usize::MAX).is_empty());
        let mut compressed = convert(&mut compressor, b"", Flush::Sync, usize::MAX);
        // The frame header and a block of `abc` that doesn't end the frame, as zstd writes them.
        assert_eq!(compressed, b"\x28\xb5\x2f\xfd\x00\x58\x18\x00\x00abc");
        assert!(convert(&mut compressor, b"", Flush::Sync, usize::MAX).is_empty());
        compressed.extend(convert(&mut compressor, b"def", Flush::Finish, 1));
        assert_eq!(&compressed[12..], b"\x19\x00\x00def");
        let mut decompressor = Codec::new(Format::ZstdDecompress, &Params::default());
        let output = convert(&mut decompressor, &compressed, Flush::Finish, usize::MAX);
        assert_eq!(output, b"abcdef");

        // Blocks hold at most 128 KiB, and a finishing flush without input ends the frame with an
        // empty block.
        let input = sample(300_000);
        let mut compressor = Codec::new(Format::ZstdCompress, &Params::default());
        let mut compressed = convert(&mut compressor, &input, Flush::Full, 7);
        compressed.extend(convert(&mut compressor, b"", Flush::Finish, usize::MAX));
        assert!(compressed.ends_with(b"\x01\x00\x00"));
        let mut decompressor = Codec::new(Format::ZstdDecompress, &Params::default());
        let output = convert(&mut decompressor, &compressed, Flush::Finish, 1000);
        assert_eq!(output, input);
    }

    #[test]
    fn zstd_input_after_a_frame_starts_another() {
        let mut compressor = Codec::new(Format::ZstdCompress, &Params::default());
        let first = convert(&mut compressor, b"first ", Flush::Finish, usize::MAX);
        let second = convert(&mut compressor, b"second", Flush::Finish, usize::MAX);
        let mut decompressor = Codec::new(Format::ZstdDecompress, &Params::default());
        let output = convert(&mut decompressor, &second, Flush::Finish, usize::MAX);
        assert_eq!(output, b"second");
        assert_ne!(first, second);
    }

    #[test]
    fn zstd_decompresses_without_finishing() {
        let input = sample(1000);
        let mut compressor = Codec::new(Format::ZstdCompress, &Params::default());
        let frame = convert(&mut compressor, &input, Flush::Finish, usize::MAX);
        for flush in [Flush::None, Flush::Sync] {
            let mut decompressor = Codec::new(Format::ZstdDecompress, &Params::default());
            assert_eq!(convert(&mut decompressor, &frame, flush, usize::MAX), input);
        }

        // Without `Flush::Finish`, input that ends inside the header or a block is held until the
        // rest arrives.
        let mut decompressor = Codec::new(Format::ZstdDecompress, &Params::default());
        let mut output = Vec::new();
        output.extend(convert(
            &mut decompressor,
            &frame[..2],
            Flush::Sync,
            usize::MAX,
        ));
        output.extend(convert(
            &mut decompressor,
            &frame[2..7],
            Flush::Sync,
            usize::MAX,
        ));
        output.extend(convert(
            &mut decompressor,
            &frame[7..frame.len() - 3],
            Flush::Sync,
            usize::MAX,
        ));
        assert!(output.is_empty());
        output.extend(convert(
            &mut decompressor,
            &frame[frame.len() - 3..],
            Flush::Finish,
            usize::MAX,
        ));
        assert_eq!(output, input);

        // With `Flush::Finish`, such input fails.
        let mut decompressor = Codec::new(Format::ZstdDecompress, &Params::default());
        let mut output = Vec::new();
        let error = decompressor
            .process(
                &frame[..frame.len() - 3],
                Flush::Finish,
                usize::MAX,
                &mut output,
            )
            .err()
            .expect("truncated input fails");
        assert_eq!(error.code, "Z_BUF_ERROR");
    }
}
