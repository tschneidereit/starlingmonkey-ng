// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Decoding the content codings of a `fetch` response's body.
//!
//! <https://fetch.spec.whatwg.org/#handle-content-codings>
//!
//! A [`HostBody`] stays encoded until it is read. Its bytes are decoded as they are read, so that
//! the consumer's demand bounds both the bytes read from the host and the decoded bytes. A body
//! that is forwarded without being read is sent as received, with its `Content-Encoding`.

use compression::{Codec, Flush, Format, Params};
use platform::http::{BodyBytes, IncomingBody};
use web_streams::readable::native_byte_source::{ByteRead, ByteReader};

use crate::algorithms::{get_decode_and_split, get_header_for_name};
use crate::headers::HeaderList;

/// The number of bytes that a decoding step reads and produces at most.
const STEP_BYTES: usize = 64 * 1024;

/// The maximum number of codings of a body. A body with more isn't decoded.
const MAX_CODINGS: usize = 5;

/// A content coding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Coding {
    Gzip,
    Deflate,
    Brotli,
    Zstd,
}

/// The codings of the `Content-Encoding` header in `headers`, in the order they were applied. If
/// one of them isn't supported, there is no way to decode the body, so the result is empty.
pub(crate) fn content_codings(headers: &HeaderList) -> Vec<Coding> {
    let Some(value) = get_header_for_name(headers, "Content-Encoding") else {
        return Vec::new();
    };
    let mut codings = Vec::new();
    for name in get_decode_and_split(&value) {
        let coding = match name.to_ascii_lowercase().as_str() {
            "gzip" | "x-gzip" => Coding::Gzip,
            "deflate" => Coding::Deflate,
            "br" => Coding::Brotli,
            "zstd" => Coding::Zstd,
            "identity" | "" => continue,
            _ => return Vec::new(),
        };
        if codings.len() == MAX_CODINGS {
            return Vec::new();
        }
        codings.push(coding);
    }
    codings
}

/// A body as received from the host.
pub(crate) struct HostBody {
    /// The body, which is still encoded.
    pub(crate) body: IncomingBody,
    /// The codings to decode when the body is read, in the order they were applied.
    pub(crate) codings: Vec<Coding>,
}

impl HostBody {
    /// Read the whole body and decode it. The error describes why that failed.
    pub(crate) async fn read_all(self) -> Result<BodyBytes, String> {
        if self.codings.is_empty() {
            return self.body.read_all().await.map_err(|e| read_error(&e));
        }
        let mut reader = DecodingReader::new(self);
        let mut decoded = Vec::new();
        loop {
            // A small body can decode to any number of bytes.
            decoded
                .try_reserve(STEP_BYTES)
                .map_err(|_| "there is no memory for the decoded body".to_string())?;
            if !reader.read_decoded(&mut decoded, STEP_BYTES).await? {
                return Ok(decoded.into());
            }
        }
    }
}

/// The message for a body that the host failed to deliver.
fn read_error(error: &platform::http::Error) -> String {
    format!("the body could not be read: {error}")
}

/// Reads a [`HostBody`] and decodes it.
pub(crate) struct DecodingReader {
    body: IncomingBody,
    /// The decoder of each coding, in the order the codings were applied. The last one decodes the
    /// bytes from the host, and the first one produces the decoded body.
    stages: Vec<Stage>,
}

/// The decoder of one coding.
struct Stage {
    coding: Coding,
    /// The decoder, or `None` before the first byte of input.
    codec: Option<Codec>,
    /// The input, of which the decoder consumed the first `consumed` bytes.
    input: Vec<u8>,
    consumed: usize,
    /// Whether no input follows `input`.
    input_ended: bool,
}

/// What [`decode`] did.
enum Decoded {
    /// It appended output.
    Output,
    /// All input of the last stage was decoded, and more is needed for further output.
    NeedsInput,
    /// All output was produced.
    End,
}

impl DecodingReader {
    /// A reader of `body`, whose codings must not be empty.
    pub(crate) fn new(body: HostBody) -> Self {
        debug_assert!(!body.codings.is_empty());
        let stage = |coding| Stage {
            coding,
            codec: None,
            input: Vec::new(),
            consumed: 0,
            input_ended: false,
        };
        Self {
            body: body.body,
            stages: body.codings.into_iter().map(stage).collect(),
        }
    }

    /// Whether the codings of the body are `codings`.
    pub(crate) fn has_codings(&self, codings: &[Coding]) -> bool {
        self.stages.iter().map(|stage| &stage.coding).eq(codings)
    }

    /// The body as received from the host. No bytes must have been read.
    pub(crate) fn into_encoded(self) -> IncomingBody {
        debug_assert!(self.stages.iter().all(|stage| stage.codec.is_none()));
        self.body
    }

    /// Append between 1 and `limit` decoded bytes to `output`, reading from the host until there
    /// are some. Returns `false` once the body ended.
    async fn read_decoded(&mut self, output: &mut Vec<u8>, limit: usize) -> Result<bool, String> {
        loop {
            match decode(&mut self.stages, output, limit)? {
                Decoded::Output => return Ok(true),
                Decoded::End => return Ok(false),
                Decoded::NeedsInput => {}
            }
            let first = self.stages.last_mut().expect("there is a coding");
            let mut buffer = std::mem::take(&mut first.input);
            buffer.reserve_exact(STEP_BYTES);
            match self.body.read_into(buffer).await {
                Ok(Some(bytes)) => first.input = bytes,
                Ok(None) => first.input_ended = true,
                Err(error) => return Err(read_error(&error)),
            }
        }
    }
}

impl ByteReader for DecodingReader {
    async fn read(mut self, mut buf: Vec<u8>) -> ByteRead<Self> {
        let limit = buf.capacity();
        match self.read_decoded(&mut buf, limit).await {
            Ok(true) => ByteRead::Bytes(self, buf),
            Ok(false) => ByteRead::End,
            Err(message) => ByteRead::Failed(message),
        }
    }
}

/// Append at most `limit` bytes of the output of the first of `stages` to `output`. Its input is
/// the output of the stages after it.
fn decode(stages: &mut [Stage], output: &mut Vec<u8>, limit: usize) -> Result<Decoded, String> {
    let (stage, sources) = stages.split_first_mut().expect("there is a coding");
    let start = output.len();
    loop {
        stage.create_codec();
        if let Some(codec) = &mut stage.codec {
            // Truncated bodies are accepted, as browsers do, so the decoder isn't told
            // that its input ended. The zstd decoder doesn't produce output before that.
            let flush = if stage.input_ended && stage.coding == Coding::Zstd {
                Flush::Finish
            } else {
                Flush::None
            };
            let progress = codec
                .process(&stage.input[stage.consumed..], flush, limit, output)
                .map_err(|error| format!("the body could not be decoded: {}", error.message))?;
            stage.consumed += progress.consumed;
            if progress.done {
                stage.input.clear();
                stage.consumed = 0;
            }
            if output.len() > start {
                return Ok(Decoded::Output);
            }
            if !progress.done {
                continue;
            }
        }
        if stage.input_ended {
            return Ok(Decoded::End);
        }
        if sources.is_empty() {
            return Ok(Decoded::NeedsInput);
        }
        match decode(sources, &mut stage.input, STEP_BYTES)? {
            Decoded::Output => {}
            Decoded::NeedsInput => return Ok(Decoded::NeedsInput),
            Decoded::End => stage.input_ended = true,
        }
    }
}

impl Stage {
    /// Create the decoder if the first byte of input is available. That byte tells whether a
    /// `deflate` body is in the zlib format, or in the raw format that some servers send.
    fn create_codec(&mut self) {
        let (None, Some(&first)) = (&self.codec, self.input.first()) else {
            return;
        };
        let format = match self.coding {
            Coding::Gzip => Format::Gunzip,
            Coding::Deflate if first & 0x0f == 8 => Format::Inflate,
            Coding::Deflate => Format::InflateRaw,
            Coding::Brotli => Format::BrotliDecompress,
            Coding::Zstd => Format::ZstdDecompress,
        };
        self.codec = Some(Codec::new(format, &Params::default()));
    }
}
