// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The ciphers of `node:crypto`: `Cipheriv`, `Decipheriv`, `getCiphers` and `getCipherInfo`.
//!
//! The ciphers are AES with keys of 128, 192 and 256 bits in the modes CBC, ECB, CTR, GCM and CCM,
//! AES key wrapping with and without padding, and ChaCha20-Poly1305, under the names that OpenSSL
//! gives them.

use js::conversion::ToJSVal;
use js::error::{ExnThrown, ThrowException};
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use web_globals::crypto::aes::{
    ccm, unwrap, unwrap_padded, wrap, wrap_padded, Aes, BlockStream, Ctr, Direction, FinishError,
    Gcm, BLOCK_SIZE,
};
use web_globals::crypto::chacha::{self, ChaCha20Poly1305};
use web_globals::crypto::digest::constant_time_eq;

use super::{
    array_buffer_or_view, byte_source, data_bytes, openssl_error, plain_error, secret_key_bytes,
    string_option, validate_int32, BUFFER_SOURCE_TYPES,
};
use crate::buffer::{buffer_from_vec, decode_bytes, encode_string, new_buffer, Encoding};
use crate::errors::{validate_plain_object, validate_string, ErrorKind, NodeError, Thrown};
use crate::stream::lazy_transform_class;
use crate::stream::state::{StreamState, StreamStateImpl};
use crate::string_decoder::{encoding_name, parse_encoding, NativeDecoderImpl};

/// The names of the ciphers, as `getCiphers` lists them, in the order in which Node.js sorts them.
const CIPHERS: &[&str] = &[
    "aes-128-cbc",
    "aes-128-ccm",
    "aes-128-ctr",
    "aes-128-ecb",
    "aes-128-gcm",
    "aes-192-cbc",
    "aes-192-ccm",
    "aes-192-ctr",
    "aes-192-ecb",
    "aes-192-gcm",
    "aes-256-cbc",
    "aes-256-ccm",
    "aes-256-ctr",
    "aes-256-ecb",
    "aes-256-gcm",
    "aes128",
    "aes128-wrap",
    "aes128-wrap-pad",
    "aes192",
    "aes192-wrap",
    "aes192-wrap-pad",
    "aes256",
    "aes256-wrap",
    "aes256-wrap-pad",
    "chacha20-poly1305",
    "id-aes128-CCM",
    "id-aes128-GCM",
    "id-aes128-wrap",
    "id-aes128-wrap-pad",
    "id-aes192-CCM",
    "id-aes192-GCM",
    "id-aes192-wrap",
    "id-aes192-wrap-pad",
    "id-aes256-CCM",
    "id-aes256-GCM",
    "id-aes256-wrap",
    "id-aes256-wrap-pad",
];

/// The mode of a cipher, or [`Mode::ChaCha20Poly1305`] for the only cipher that isn't AES.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Cbc,
    Ecb,
    Ctr,
    Gcm,
    Ccm,
    Wrap,
    WrapPad,
    ChaCha20Poly1305,
}

impl Mode {
    /// The modes of AES.
    const AES: [Mode; 7] = [
        Mode::Cbc,
        Mode::Ecb,
        Mode::Ctr,
        Mode::Gcm,
        Mode::Ccm,
        Mode::Wrap,
        Mode::WrapPad,
    ];

    /// The mode in the name of a cipher, and the one that `getCipherInfo` reports.
    fn name(self) -> &'static str {
        match self {
            Mode::Cbc => "cbc",
            Mode::Ecb => "ecb",
            Mode::Ctr => "ctr",
            Mode::Gcm => "gcm",
            Mode::Ccm => "ccm",
            Mode::Wrap => "wrap",
            Mode::WrapPad => "wrap-pad",
            Mode::ChaCha20Poly1305 => "stream",
        }
    }

    /// Whether OpenSSL's name for the ciphers with this mode has the form `id-aes128-<mode>`
    /// rather than `aes-128-<mode>`.
    fn has_id_name(self) -> bool {
        !matches!(self, Mode::Cbc | Mode::Ecb | Mode::Ctr)
    }

    /// Whether the ciphers with this mode authenticate the message.
    fn is_authenticated(self) -> bool {
        matches!(self, Mode::Gcm | Mode::Ccm | Mode::ChaCha20Poly1305)
    }
}

/// A cipher that `createCipheriv` supports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CipherType {
    mode: Mode,
    /// 16, 24 or 32.
    key_size: usize,
}

const CHACHA20_POLY1305: CipherType = CipherType {
    mode: Mode::ChaCha20Poly1305,
    key_size: chacha::KEY_SIZE,
};
const CHACHA20_POLY1305_NAME: &str = "chacha20-poly1305";

impl CipherType {
    /// The cipher `name`, which is case-insensitive, or `None` if it isn't supported.
    pub(super) fn from_name(name: &str) -> Option<CipherType> {
        let name = name.to_ascii_lowercase();
        if name == CHACHA20_POLY1305_NAME {
            return Some(CHACHA20_POLY1305);
        }
        let find = |size: &str, mode: &str| {
            let key_size = match size {
                "128" => 16,
                "192" => 24,
                "256" => 32,
                _ => return None,
            };
            let mode = Mode::AES
                .into_iter()
                .find(|candidate| candidate.name() == mode)?;
            Some(CipherType { mode, key_size })
        };
        if let Some(rest) = name.strip_prefix("aes-") {
            let (size, mode) = rest.split_once('-')?;
            return find(size, mode);
        }
        if let Some(rest) = name.strip_prefix("id-aes") {
            let (size, mode) = rest.split_once('-')?;
            return find(size, mode).filter(|cipher| cipher.mode.has_id_name());
        }
        let rest = name.strip_prefix("aes")?;
        match rest.split_once('-') {
            None => find(rest, "cbc"),
            Some((size, mode)) => {
                find(size, mode).filter(|cipher| matches!(cipher.mode, Mode::Wrap | Mode::WrapPad))
            }
        }
    }

    /// The size of the key in bytes of a cipher with the mode CBC, or `None` for other modes.
    pub(super) fn cbc_key_size(self) -> Option<usize> {
        (self.mode == Mode::Cbc).then_some(self.key_size)
    }

    /// The cipher with OpenSSL's numeric identifier `nid`, or `None` if it isn't supported.
    fn from_nid(nid: i32) -> Option<CipherType> {
        Mode::AES
            .into_iter()
            .flat_map(|mode| [16, 24, 32].map(|key_size| CipherType { mode, key_size }))
            .chain([CHACHA20_POLY1305])
            .find(|cipher| cipher.nid() == nid)
    }

    /// OpenSSL's numeric identifier of the cipher.
    fn nid(self) -> i32 {
        let (first, distance) = match self.mode {
            Mode::Cbc => (419, 4),
            Mode::Ecb => (418, 4),
            Mode::Ctr => (904, 1),
            Mode::Gcm => (895, 3),
            Mode::Ccm => (896, 3),
            Mode::Wrap => (788, 1),
            Mode::WrapPad => (897, 3),
            Mode::ChaCha20Poly1305 => (1018, 0),
        };
        first + distance * (self.key_size as i32 / 8 - 2)
    }

    /// The name that `getCipherInfo` reports.
    fn name(self) -> String {
        if self == CHACHA20_POLY1305 {
            return CHACHA20_POLY1305_NAME.to_string();
        }
        let bits = self.key_size * 8;
        let mode = self.mode.name();
        if self.mode.has_id_name() {
            format!("id-aes{bits}-{mode}")
        } else {
            format!("aes-{bits}-{mode}")
        }
    }

    /// The size of the initialization vector in bytes, which is the default size for GCM and CCM, or
    /// 0 for ECB, which has none.
    fn iv_size(self) -> usize {
        match self.mode {
            Mode::Cbc | Mode::Ctr => BLOCK_SIZE,
            Mode::Ecb => 0,
            Mode::Gcm | Mode::Ccm => 12,
            Mode::Wrap => 8,
            Mode::WrapPad => 4,
            Mode::ChaCha20Poly1305 => chacha::NONCE_SIZE,
        }
    }

    /// The block size that `getCipherInfo` reports, or `None` for a stream cipher.
    fn block_size(self) -> Option<usize> {
        match self.mode {
            Mode::Cbc | Mode::Ecb => Some(BLOCK_SIZE),
            Mode::Ctr | Mode::Gcm | Mode::Ccm => Some(1),
            Mode::Wrap | Mode::WrapPad => Some(8),
            Mode::ChaCha20Poly1305 => None,
        }
    }
}

/// Why processing a part of a message failed.
enum UpdateError {
    /// The cipher can't process the data in its state.
    Unsupported,
    /// `ERR_CRYPTO_INVALID_MESSAGELEN`: a CCM message is too long for the size of the nonce.
    MessageLength,
    /// The output can't be allocated.
    OutOfMemory,
}

/// Why finishing a message failed.
enum FinalError {
    Finish(FinishError),
    /// The message isn't authentic or the authentication tag is missing.
    Unauthenticated,
}

/// AES in CCM, which processes the whole message in one `update`.
struct CcmState {
    aes: Aes,
    nonce: Vec<u8>,
    additional_data: Vec<u8>,
    /// The `plaintextLength` option of `setAAD`.
    message_length: Option<usize>,
    /// Whether the message was processed.
    processed: bool,
    /// Whether a call of `update` failed, which `final` reports.
    failed: bool,
}

impl CcmState {
    /// The maximum length of the message in bytes. Node.js limits it to 2^31 - 1.
    fn max_message_length(&self) -> usize {
        match self.nonce.len() {
            12 => (1 << 24) - 1,
            13 => (1 << 16) - 1,
            _ => i32::MAX as usize,
        }
    }

    /// Process `data` as the whole message and return the output with the authentication tag, or
    /// `None` if it can't be allocated.
    fn process(
        &mut self,
        direction: Direction,
        tag_length: usize,
        data: &[u8],
    ) -> Option<(Vec<u8>, [u8; BLOCK_SIZE])> {
        self.processed = true;
        let mut output = js::typedarray::try_copy(data)?;
        let tag = ccm(
            &self.aes,
            direction,
            &self.nonce,
            &self.additional_data,
            tag_length,
            &mut output,
        );
        Some((output, tag))
    }
}

/// The state of a cipher whose message isn't finished.
enum CipherState {
    Block(BlockStream),
    Ctr(Ctr),
    Gcm(Gcm),
    ChaCha20Poly1305(Box<ChaCha20Poly1305>),
    Ccm(CcmState),
    /// Every `update` wraps or unwraps a whole key.
    Wrap {
        aes: Aes,
        iv: [u8; 8],
    },
    WrapPad {
        aes: Aes,
        iv: [u8; 4],
    },
}

/// A cipher with its message and authentication tag.
#[derive(Default)]
struct Message {
    direction: Direction,
    /// The cipher, or `None` once the message is finished.
    cipher: Option<Box<CipherState>>,
    /// The length of the authentication tag in bytes: the `authTagLength` option or the length of the
    /// tag that `setAuthTag` set, or `None` if neither is given.
    tag_length: Option<usize>,
    /// The authentication tag that `setAuthTag` set or, once the message was encrypted, the computed
    /// one. The first `tag_length` bytes are used.
    tag: Option<[u8; BLOCK_SIZE]>,
}

/// The state of a `Cipheriv` or a `Decipheriv`.
#[core_runtime::jsclass(hidden, extends = StreamState)]
pub(crate) struct NativeCipher {
    parent: StreamStateImpl,
    #[no_trace]
    message: Message,
    /// The decoder of the output for the `outputEncoding` of the first `update` or `final` that had
    /// one.
    #[no_trace]
    decoder: Option<NativeDecoderImpl>,
}

#[core_runtime::jsmethods]
impl NativeCipher {}

impl Message {
    /// Process `data`, the next part of the message.
    fn update(&mut self, data: &[u8]) -> Result<Vec<u8>, UpdateError> {
        let cipher = self.cipher.as_deref_mut().ok_or(UpdateError::Unsupported)?;
        let copy = || js::typedarray::try_copy(data).ok_or(UpdateError::OutOfMemory);
        match cipher {
            CipherState::Block(stream) => stream.update(data).ok_or(UpdateError::OutOfMemory),
            CipherState::Ctr(ctr) => {
                let mut output = copy()?;
                ctr.apply(&mut output);
                Ok(output)
            }
            CipherState::Gcm(gcm) => {
                let mut output = copy()?;
                gcm.apply(&mut output).ok_or(UpdateError::Unsupported)?;
                Ok(output)
            }
            CipherState::ChaCha20Poly1305(cipher) => {
                let mut output = copy()?;
                cipher.apply(&mut output).ok_or(UpdateError::Unsupported)?;
                Ok(output)
            }
            CipherState::Ccm(state) => {
                if data.len() > state.max_message_length() {
                    return Err(UpdateError::MessageLength);
                }
                if state.processed && data.is_empty() && self.direction == Direction::Encrypt {
                    return Ok(Vec::new());
                }
                let wrong_length = state
                    .message_length
                    .is_some_and(|length| length != data.len());
                if state.processed || state.failed || wrong_length {
                    state.failed = true;
                    // `final` reports the error of a `Decipheriv`.
                    return match self.direction {
                        Direction::Encrypt => Err(UpdateError::Unsupported),
                        Direction::Decrypt => Ok(Vec::new()),
                    };
                }
                let tag_length = self.tag_length.unwrap_or(BLOCK_SIZE);
                let Some((output, tag)) = state.process(self.direction, tag_length, data) else {
                    state.failed = true;
                    return Err(UpdateError::OutOfMemory);
                };
                if self.direction == Direction::Encrypt {
                    self.tag = Some(tag);
                    return Ok(output);
                }
                let expected = self.tag.unwrap_or_default();
                let authentic = constant_time_eq(&tag[..tag_length], &expected[..tag_length]);
                if self.tag.is_some() && authentic {
                    return Ok(output);
                }
                state.failed = true;
                Ok(Vec::new())
            }
            CipherState::Wrap { .. } | CipherState::WrapPad { .. } if data.is_empty() => {
                Ok(Vec::new())
            }
            CipherState::Wrap { aes, iv } => match self.direction {
                Direction::Encrypt => wrap(aes, iv, data),
                Direction::Decrypt => unwrap(aes, iv, data),
            }
            .ok_or(UpdateError::Unsupported),
            CipherState::WrapPad { aes, iv } => match self.direction {
                Direction::Encrypt => wrap_padded(aes, iv, data),
                Direction::Decrypt => unwrap_padded(aes, iv, data),
            }
            .ok_or(UpdateError::Unsupported),
        }
    }

    /// Finish the message of `cipher`, which was taken from the state, and return the rest of the
    /// output.
    fn finish(&mut self, cipher: CipherState) -> Result<Vec<u8>, FinalError> {
        match (cipher, self.direction) {
            (CipherState::Block(stream), _) => stream.finish().map_err(FinalError::Finish),
            (CipherState::Gcm(gcm), Direction::Encrypt) => {
                self.tag_length.get_or_insert(BLOCK_SIZE);
                self.tag = Some(gcm.tag());
                Ok(Vec::new())
            }
            (CipherState::Gcm(gcm), Direction::Decrypt) => {
                let tag = self.tag.zip(self.tag_length);
                match tag.filter(|(tag, length)| gcm.verify(&tag[..*length])) {
                    Some(_) => Ok(Vec::new()),
                    None => Err(FinalError::Unauthenticated),
                }
            }
            (CipherState::ChaCha20Poly1305(cipher), Direction::Encrypt) => {
                self.tag = Some(cipher.tag());
                Ok(Vec::new())
            }
            // Node.js accepts a message without additional data whose authentication tag wasn't set.
            (CipherState::ChaCha20Poly1305(cipher), Direction::Decrypt) => {
                let tag = self.tag.zip(self.tag_length);
                match tag.filter(|(tag, length)| cipher.verify(&tag[..*length])) {
                    Some(_) => Ok(Vec::new()),
                    None => Err(FinalError::Unauthenticated),
                }
            }
            (CipherState::Ccm(mut state), Direction::Encrypt) => {
                let missing = !state.processed && state.message_length.is_some_and(|n| n > 0);
                if state.failed || missing {
                    return Err(FinalError::Unauthenticated);
                }
                if !state.processed {
                    let tag_length = self.tag_length.unwrap_or(BLOCK_SIZE);
                    let output = state.process(Direction::Encrypt, tag_length, &[]);
                    self.tag = output.map(|(_, tag)| tag);
                }
                Ok(Vec::new())
            }
            // Without a call of `update`, Node.js doesn't check the authentication tag.
            (CipherState::Ccm(state), Direction::Decrypt) if state.failed => {
                Err(FinalError::Unauthenticated)
            }
            _ => Ok(Vec::new()),
        }
    }
}

/// `ERR_CRYPTO_INVALID_IV`.
fn invalid_iv() -> Thrown {
    NodeError::new(
        ErrorKind::TypeError,
        "ERR_CRYPTO_INVALID_IV",
        "Invalid initialization vector",
    )
    .native()
    .into()
}

/// `ERR_CRYPTO_INVALID_AUTH_TAG` for an authentication tag of `length` bytes.
fn invalid_tag_length(length: usize) -> Thrown {
    let message = format!("Invalid authentication tag length: {length}");
    invalid_tag(message)
}

/// `ERR_CRYPTO_INVALID_AUTH_TAG` with `message`.
fn invalid_tag(message: String) -> Thrown {
    NodeError::new(ErrorKind::TypeError, "ERR_CRYPTO_INVALID_AUTH_TAG", message)
        .native()
        .into()
}

/// `ERR_CRYPTO_INVALID_STATE` for the method `operation`.
fn invalid_state(operation: &str) -> Thrown {
    NodeError::new(
        ErrorKind::Error,
        "ERR_CRYPTO_INVALID_STATE",
        format!("Invalid state for operation {operation}"),
    )
    .into()
}

/// `ERR_CRYPTO_INVALID_MESSAGELEN`.
fn invalid_message_length() -> Thrown {
    NodeError::new(
        ErrorKind::RangeError,
        "ERR_CRYPTO_INVALID_MESSAGELEN",
        "Invalid message length",
    )
    .native()
    .into()
}

/// Whether GCM supports an authentication tag of `length` bytes.
fn is_gcm_tag_length(length: usize) -> bool {
    matches!(length, 4 | 8 | 12..=16)
}

/// `options[name]` as a uint32, or `None` if `options` isn't an object or the option is `undefined`
/// or `null`, as Node.js's `getUIntOption` reads it. Other values are `ERR_INVALID_ARG_VALUE`.
fn uint_option(
    scope: &Scope<'_>,
    options: Option<HandleValue<'_>>,
    name: &'static std::ffi::CStr,
    label: &str,
) -> Result<Option<usize>, Thrown> {
    let Some(options) = options.and_then(|options| Object::from_raw_value(scope, *options).ok())
    else {
        return Ok(None);
    };
    let value = options.get_property(scope, name)?;
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    let number = value.is_number().then(|| value.to_number());
    match number.filter(|n| n.fract() == 0.0 && (0.0..=f64::from(u32::MAX)).contains(n)) {
        Some(number) => Ok(Some(number as usize)),
        None => Err(NodeError::invalid_arg_value(scope, label, value, "is invalid").into()),
    }
}

/// Check the size of `iv` and the `authTagLength` option `tag_length` for `cipher`, which is named
/// `name`, in Node.js's order, and return the state of the cipher.
fn cipher_state(
    cipher: CipherType,
    name: &str,
    direction: Direction,
    key: &[u8],
    iv: Vec<u8>,
    tag_length: Option<usize>,
) -> Result<CipherState, Thrown> {
    let valid_iv = match cipher.mode {
        // OpenSSL limits the size of an initialization vector of GCM to 1024 bits.
        Mode::Gcm => (1..=128).contains(&iv.len()),
        Mode::Ccm => (7..=13).contains(&iv.len()),
        _ => iv.len() == cipher.iv_size(),
    };
    if !valid_iv {
        return Err(invalid_iv());
    }
    match (cipher.mode, tag_length) {
        (Mode::Ccm, None) => {
            return Err(invalid_tag(format!("authTagLength required for {name}")));
        }
        (Mode::Ccm, Some(length)) if !matches!(length, 4 | 6 | 8 | 10 | 12 | 14 | 16) => {
            return Err(invalid_tag_length(length));
        }
        (Mode::Gcm, Some(length)) if !is_gcm_tag_length(length) => {
            return Err(invalid_tag_length(length));
        }
        (Mode::ChaCha20Poly1305, Some(length)) if !(1..=BLOCK_SIZE).contains(&length) => {
            return Err(invalid_tag_length(length));
        }
        _ => {}
    }
    let invalid_key = || {
        NodeError::new(
            ErrorKind::RangeError,
            "ERR_CRYPTO_INVALID_KEYLEN",
            "Invalid key length",
        )
        .native()
    };
    if key.len() != cipher.key_size {
        return Err(invalid_key().into());
    }
    if cipher == CHACHA20_POLY1305 {
        let key = key.try_into().map_err(|_| invalid_key())?;
        let nonce = iv.as_slice().try_into().map_err(|_| invalid_iv())?;
        let cipher = ChaCha20Poly1305::new(key, nonce, direction);
        return Ok(CipherState::ChaCha20Poly1305(Box::new(cipher)));
    }
    let aes = Aes::new(key).ok_or_else(invalid_key)?;
    // `valid_iv` checked the sizes that the conversions to arrays need.
    Ok(match cipher.mode {
        Mode::Cbc => {
            let iv = iv.as_slice().try_into().map_err(|_| invalid_iv())?;
            CipherState::Block(BlockStream::cbc(aes, direction, iv))
        }
        Mode::Ecb => CipherState::Block(BlockStream::ecb(aes, direction)),
        Mode::Ctr => {
            let counter = iv.as_slice().try_into().map_err(|_| invalid_iv())?;
            CipherState::Ctr(Ctr::new(aes, counter))
        }
        Mode::Gcm => CipherState::Gcm(Gcm::new(aes, direction, &iv)),
        Mode::Ccm => CipherState::Ccm(CcmState {
            aes,
            nonce: iv,
            additional_data: Vec::new(),
            message_length: None,
            processed: false,
            failed: false,
        }),
        Mode::Wrap => {
            let iv = iv.try_into().map_err(|_| invalid_iv())?;
            CipherState::Wrap { aes, iv }
        }
        Mode::WrapPad => {
            let iv = iv.try_into().map_err(|_| invalid_iv())?;
            CipherState::WrapPad { aes, iv }
        }
        Mode::ChaCha20Poly1305 => unreachable!("the cipher was handled above"),
    })
}

/// The arguments of `createCipheriv` and `createDecipheriv` and of the constructors.
#[derive(Clone, Copy)]
pub(super) struct CipherArgs<'a> {
    pub(super) cipher: HandleValue<'a>,
    pub(super) key: HandleValue<'a>,
    pub(super) iv: HandleValue<'a>,
    pub(super) options: Option<HandleValue<'a>>,
}

/// Make `this`, whose state is `state`, a `Cipheriv` or `Decipheriv` for `args`, with the options as
/// its own `_options`.
fn init_cipher(
    scope: &Scope<'_>,
    this: Object<'_>,
    state: NativeCipher<'_>,
    direction: Direction,
    args: CipherArgs<'_>,
) -> Result<(), Thrown> {
    let name = validate_string(scope, args.cipher, "cipher")?;
    let encoding = string_option(scope, args.options, c"encoding", "options.encoding")?;
    let key = secret_key_bytes(scope, args.key, encoding.as_deref())?;
    let iv = if args.iv.is_null() {
        Vec::new()
    } else {
        array_buffer_or_view(scope, args.iv, "iv", BUFFER_SOURCE_TYPES)?
    };
    let label = "options.authTagLength";
    // Node.js uses 2^32 - 1 for a missing option.
    let tag_length = uint_option(scope, args.options, c"authTagLength", label)?
        .filter(|length| *length != u32::MAX as usize);
    let cipher = CipherType::from_name(&name).ok_or_else(|| {
        NodeError::new(
            ErrorKind::Error,
            "ERR_CRYPTO_UNKNOWN_CIPHER",
            "Unknown cipher",
        )
        .native()
    })?;
    let new_state = cipher_state(cipher, &name, direction, &key, iv, tag_length)?;
    let tag_length = match cipher.mode {
        Mode::ChaCha20Poly1305 => tag_length.or(Some(BLOCK_SIZE)),
        mode => tag_length.filter(|_| mode.is_authenticated()),
    };
    {
        let mut data = state.data_mut();
        data.message = Message {
            direction,
            cipher: Some(Box::new(new_state)),
            tag_length,
            tag: None,
        };
        data.decoder = None;
    }
    Ok(lazy_transform_class::init(scope, this, args.options)?)
}

/// Process `data`, a string in `encoding` or a view, with the cipher of `state`.
fn update_bytes(
    scope: &Scope<'_>,
    state: NativeCipher<'_>,
    data: &super::DataBytes<'_>,
) -> Result<Vec<u8>, Thrown> {
    let output = {
        let mut state = state.data_mut();
        let message = &mut state.message;
        data.with(|bytes| {
            if bytes.len() > i32::MAX as usize {
                return Err(None);
            }
            message.update(bytes).map_err(Some)
        })
    };
    output.map_err(|error| match error {
        None => NodeError::new(
            ErrorKind::RangeError,
            "ERR_OUT_OF_RANGE",
            "data is too long",
        )
        .into(),
        Some(UpdateError::Unsupported) => {
            plain_error(scope, "Trying to add data in unsupported state")
        }
        Some(UpdateError::MessageLength) => invalid_message_length(),
        Some(UpdateError::OutOfMemory) => js::error::OutOfMemory.throw(scope).into(),
    })
}

/// Finish the message of `state`, and return the rest of the output.
fn final_bytes(scope: &Scope<'_>, state: NativeCipher<'_>) -> Result<Vec<u8>, Thrown> {
    let output = {
        let mut data = state.data_mut();
        let message = &mut data.message;
        let cipher = message.cipher.take().ok_or_else(|| {
            NodeError::new(
                ErrorKind::Error,
                "ERR_CRYPTO_INVALID_STATE",
                "Invalid state",
            )
            .native()
        })?;
        message.finish(*cipher)
    };
    output.map_err(|error| {
        let (number, reason, code) = match error {
            FinalError::Unauthenticated => {
                let message = "Unsupported state or unable to authenticate data";
                return plain_error(scope, message);
            }
            FinalError::Finish(FinishError::WrongLength) => (
                "1C80006B",
                "wrong final block length",
                "ERR_OSSL_WRONG_FINAL_BLOCK_LENGTH",
            ),
            FinalError::Finish(FinishError::BadPadding) => {
                ("1C800064", "bad decrypt", "ERR_OSSL_BAD_DECRYPT")
            }
        };
        openssl_error(scope, number, "Provider routines", reason, code, true)
    })
}

/// `bytes` as a `Buffer`, or as a string if `encoding` is truthy and isn't the string `buffer`. The
/// strings that `update` returns are decoded as parts of one text, which ends with the string that
/// `final` returns, for which `last` is true.
fn output<'s>(
    scope: &'s Scope<'_>,
    state: NativeCipher<'_>,
    bytes: Vec<u8>,
    encoding: Option<HandleValue<'_>>,
    last: bool,
) -> Result<HandleValue<'s>, Thrown> {
    let encoding_value = match encoding.filter(|value| js::conversion::to_boolean(*value)) {
        Some(value) if !crate::support::is_str(scope, value, c"buffer")? => value,
        _ => return Ok(buffer_from_vec(scope, bytes)?.to_jsval_throwing(scope)?),
    };
    let encoding = parse_encoding(scope, Some(encoding_value))?;
    let current = state
        .data_mut()
        .decoder
        .get_or_insert_with(|| NativeDecoderImpl::new(encoding))
        .encoding();
    if current != encoding {
        let reason = format!("cannot be changed from '{}'", encoding_name(current));
        let name = "outputEncoding";
        return Err(NodeError::invalid_arg_value(scope, name, encoding_value, &reason).into());
    }
    let (decoded, rest) = {
        let mut data = state.data_mut();
        let decoder = data
            .decoder
            .get_or_insert_with(|| NativeDecoderImpl::new(encoding));
        let decoded = decoder.decode_chunk(&bytes);
        (decoded, last.then(|| decoder.flush()))
    };
    let mut text = decoded.into_js_string(scope)?;
    if let Some((rest, length)) = rest.filter(|(_, length)| *length > 0) {
        text = text.concat(scope, decode_bytes(scope, &rest[..length], encoding)?)?;
    }
    Ok(text.to_jsval_throwing(scope)?)
}

/// The `update` of `Cipheriv` and `Decipheriv`.
fn update<'s>(
    scope: &'s Scope<'_>,
    state: NativeCipher<'_>,
    data: HandleValue<'_>,
    input_encoding: Option<HandleValue<'_>>,
    output_encoding: Option<HandleValue<'_>>,
) -> Result<HandleValue<'s>, Thrown> {
    let data = data_bytes(scope, data, input_encoding, "data")?;
    let bytes = update_bytes(scope, state, &data)?;
    output(scope, state, bytes, output_encoding, false)
}

/// The `_transform` of `Cipheriv` and `Decipheriv`: push the output for `chunk` to `this`, and call
/// `callback`. An odd digit at the end of a hex string is ignored.
fn transform(
    scope: &Scope<'_>,
    this: Object<'_>,
    state: NativeCipher<'_>,
    chunk: HandleValue<'_>,
    encoding: HandleValue<'_>,
    callback: HandleValue<'_>,
) -> Result<(), Thrown> {
    let data = if chunk.is_string() && encoding.is_string() {
        let name = js::JSString::from_value(scope, encoding)?;
        let encoding = Encoding::from_js(scope, name)?.unwrap_or_default();
        let string = js::JSString::from_value(scope, chunk)?;
        super::DataBytes::Encoded(encode_string(scope, string, encoding)?)
    } else {
        data_bytes(scope, chunk, None, "chunk")?
    };
    let bytes = update_bytes(scope, state, &data)?;
    push_and_call(scope, this, bytes, callback)
}

/// The `_flush` of `Cipheriv` and `Decipheriv`: push the rest of the output to `this`, and call
/// `callback`, with the error if finishing the message fails.
fn flush(
    scope: &Scope<'_>,
    this: Object<'_>,
    state: NativeCipher<'_>,
    callback: HandleValue<'_>,
) -> Result<(), Thrown> {
    match final_bytes(scope, state) {
        Ok(bytes) => push_and_call(scope, this, bytes, callback),
        Err(error) => {
            error.throw(scope);
            let error = js::exception::take_pending_or_undefined(scope);
            js::Function::call(scope, HandleValue::undefined(), callback, &[error])?;
            Ok(())
        }
    }
}

/// Push `bytes` as a `Buffer` to the stream `this`, and call `callback`.
fn push_and_call(
    scope: &Scope<'_>,
    this: Object<'_>,
    bytes: Vec<u8>,
    callback: HandleValue<'_>,
) -> Result<(), Thrown> {
    let buffer = buffer_from_vec(scope, bytes)?.to_jsval_throwing(scope)?;
    js::Function::call_by_name(scope, this.handle(), c"push", &[buffer])?;
    let undefined = HandleValue::undefined();
    js::Function::call(scope, undefined, callback, js::function::EmptyArgs)?;
    Ok(())
}

/// The `setAutoPadding` of `Cipheriv` and `Decipheriv`. It has no effect for modes without padding.
fn set_auto_padding(
    state: NativeCipher<'_>,
    padding: Option<HandleValue<'_>>,
) -> Result<(), Thrown> {
    let padding = padding.is_some_and(js::conversion::to_boolean);
    match state.data_mut().message.cipher.as_deref_mut() {
        Some(CipherState::Block(stream)) => stream.set_padding(padding),
        Some(_) => {}
        None => return Err(invalid_state("setAutoPadding")),
    }
    Ok(())
}

/// The `setAAD` of `Cipheriv` and `Decipheriv`.
fn set_aad(
    scope: &Scope<'_>,
    state: NativeCipher<'_>,
    buffer: HandleValue<'_>,
    options: Option<HandleValue<'_>>,
) -> Result<(), Thrown> {
    let encoding = string_option(scope, options, c"encoding", "options.encoding")?;
    let label = "options.plaintextLength";
    let length = uint_option(scope, options, c"plaintextLength", label)?;
    let data = byte_source(scope, buffer, encoding.as_deref())?
        .ok_or_else(|| NodeError::invalid_arg_type(scope, "aadbuf", BUFFER_SOURCE_TYPES, buffer))?;
    match state.data_mut().message.cipher.as_deref_mut() {
        Some(CipherState::Gcm(gcm)) => gcm
            .add_additional_data(&data)
            .ok_or_else(|| invalid_state("setAAD")),
        Some(CipherState::ChaCha20Poly1305(cipher)) => cipher
            .add_additional_data(&data)
            .ok_or_else(|| invalid_state("setAAD")),
        Some(CipherState::Ccm(ccm)) => {
            let length = length.ok_or_else(|| {
                NodeError::new(
                    ErrorKind::TypeError,
                    "ERR_MISSING_ARGS",
                    "options.plaintextLength required for CCM mode with AAD",
                )
                .native()
            })?;
            if length > ccm.max_message_length() {
                return Err(invalid_message_length());
            }
            if ccm.processed {
                return Err(invalid_state("setAAD"));
            }
            ccm.additional_data = data;
            ccm.message_length = Some(length);
            Ok(())
        }
        _ => Err(invalid_state("setAAD")),
    }
}

#[core_runtime::jsfunction_class(
    name = "Cipheriv",
    extends = "crate::stream::lazy_transform_class",
    self_construct,
    state = "NativeCipher",
    invalid_this = "crate::errors::invalid_this"
)]
pub mod cipheriv_class {
    use super::*;

    /// <https://nodejs.org/api/crypto.html#class-cipheriv>
    #[constructor(length = 4)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        cipher: HandleValue<'_>,
        key: HandleValue<'_>,
        iv: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let args = CipherArgs {
            cipher,
            key,
            iv,
            options,
        };
        super::init_cipher(
            scope,
            this,
            state_of(scope, this)?,
            Direction::Encrypt,
            args,
        )
    }

    #[method(name = "_transform")]
    pub fn transform_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        chunk: HandleValue<'_>,
        encoding: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::transform(
            scope,
            this,
            state_of(scope, this)?,
            chunk,
            encoding,
            callback,
        )
    }

    #[method(name = "_flush")]
    pub fn flush_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::flush(scope, this, state_of(scope, this)?, callback)
    }

    /// <https://nodejs.org/api/crypto.html#cipherupdatedata-inputencoding-outputencoding>
    #[method(length = 3)]
    pub fn update<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        data: HandleValue<'_>,
        input_encoding: Option<HandleValue<'_>>,
        output_encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let state = state_of(scope, this)?;
        super::update(scope, state, data, input_encoding, output_encoding)
    }

    /// <https://nodejs.org/api/crypto.html#cipherfinaloutputencoding>
    #[method(name = "final", length = 1)]
    pub fn finish<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        output_encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let state = state_of(scope, this)?;
        let bytes = super::final_bytes(scope, state)?;
        super::output(scope, state, bytes, output_encoding, true)
    }

    /// <https://nodejs.org/api/crypto.html#ciphersetautopaddingautopadding>
    #[method(length = 1)]
    pub fn set_auto_padding<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        padding: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::set_auto_padding(state_of(scope, this)?, padding)?;
        Ok(this)
    }

    /// <https://nodejs.org/api/crypto.html#ciphergetauthtag>
    pub fn get_auth_tag<'s>(scope: &'s Scope<'_>, this: Object<'_>) -> Result<Object<'s>, Thrown> {
        let state = state_of(scope, this)?;
        let tag = {
            let message = &state.data().message;
            let finished = message.cipher.is_none();
            message.tag.zip(message.tag_length).filter(|_| finished)
        };
        let (tag, length) = tag.ok_or_else(|| invalid_state("getAuthTag"))?;
        Ok(new_buffer(scope, &tag[..length])?)
    }

    /// <https://nodejs.org/api/crypto.html#ciphersetaadbuffer-options>
    #[method(name = "setAAD", length = 2)]
    pub fn set_aad<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        buffer: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::set_aad(scope, state_of(scope, this)?, buffer, options)?;
        Ok(this)
    }
}

#[core_runtime::jsfunction_class(
    name = "Decipheriv",
    extends = "crate::stream::lazy_transform_class",
    self_construct,
    state = "NativeCipher",
    invalid_this = "crate::errors::invalid_this"
)]
pub mod decipheriv_class {
    use super::*;

    /// <https://nodejs.org/api/crypto.html#class-decipheriv>
    #[constructor(length = 4)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        cipher: HandleValue<'_>,
        key: HandleValue<'_>,
        iv: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let args = CipherArgs {
            cipher,
            key,
            iv,
            options,
        };
        super::init_cipher(
            scope,
            this,
            state_of(scope, this)?,
            Direction::Decrypt,
            args,
        )
    }

    #[method(name = "_transform")]
    pub fn transform_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        chunk: HandleValue<'_>,
        encoding: HandleValue<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::transform(
            scope,
            this,
            state_of(scope, this)?,
            chunk,
            encoding,
            callback,
        )
    }

    #[method(name = "_flush")]
    pub fn flush_impl(
        scope: &Scope<'_>,
        this: Object<'_>,
        callback: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        super::flush(scope, this, state_of(scope, this)?, callback)
    }

    /// <https://nodejs.org/api/crypto.html#decipherupdatedata-inputencoding-outputencoding>
    #[method(length = 3)]
    pub fn update<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        data: HandleValue<'_>,
        input_encoding: Option<HandleValue<'_>>,
        output_encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let state = state_of(scope, this)?;
        super::update(scope, state, data, input_encoding, output_encoding)
    }

    /// <https://nodejs.org/api/crypto.html#decipherfinaloutputencoding>
    #[method(name = "final", length = 1)]
    pub fn finish<'s>(
        scope: &'s Scope<'_>,
        this: Object<'_>,
        output_encoding: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        let state = state_of(scope, this)?;
        let bytes = super::final_bytes(scope, state)?;
        super::output(scope, state, bytes, output_encoding, true)
    }

    /// <https://nodejs.org/api/crypto.html#deciphersetautopaddingautopadding>
    #[method(length = 1)]
    pub fn set_auto_padding<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        padding: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::set_auto_padding(state_of(scope, this)?, padding)?;
        Ok(this)
    }

    /// <https://nodejs.org/api/crypto.html#deciphersetauthtagbuffer-encoding>. With GCM, a tag of
    /// less than 16 bytes without the `authTagLength` option emits DEP0182.
    #[method(length = 2)]
    pub fn set_auth_tag<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        buffer: HandleValue<'_>,
        encoding: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let state = state_of(scope, this)?;
        let encoding = match encoding.filter(|encoding| encoding.is_string()) {
            Some(encoding) => Some(validate_string(scope, encoding, "encoding")?),
            None => None,
        };
        let tag = byte_source(scope, buffer, encoding.as_deref())?.ok_or_else(|| {
            NodeError::invalid_arg_type(scope, "buffer", BUFFER_SOURCE_TYPES, buffer)
        })?;
        let expected_length = {
            let message = &state.data().message;
            let gcm = match message.cipher.as_deref() {
                Some(CipherState::Gcm(_)) if message.tag.is_none() => true,
                Some(CipherState::Ccm(_) | CipherState::ChaCha20Poly1305(_))
                    if message.tag.is_none() =>
                {
                    false
                }
                _ => return Err(invalid_state("setAuthTag")),
            };
            let expected = message.tag_length;
            if expected.is_some_and(|length| length != tag.len())
                || (gcm && !is_gcm_tag_length(tag.len()))
            {
                return Err(invalid_tag_length(tag.len()));
            }
            expected
        };
        if expected_length.is_none() && tag.len() != BLOCK_SIZE {
            let message = "Using AES-GCM authentication tags of less than 128 bits without \
                           specifying the authTagLength option when initializing decryption is \
                           deprecated.";
            crate::process::deprecate_once(scope, message, "DEP0182")?;
        }
        let mut bytes = [0; BLOCK_SIZE];
        bytes[..tag.len()].copy_from_slice(&tag);
        let message = &mut state.data_mut().message;
        message.tag_length = Some(tag.len());
        message.tag = Some(bytes);
        Ok(this)
    }

    /// <https://nodejs.org/api/crypto.html#deciphersetaadbuffer-options>
    #[method(name = "setAAD", length = 2)]
    pub fn set_aad<'s>(
        scope: &Scope<'_>,
        this: Object<'s>,
        buffer: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::set_aad(scope, state_of(scope, this)?, buffer, options)?;
        Ok(this)
    }
}

/// `createCipheriv`: a new `Cipheriv` for `args`.
pub(super) fn new_cipheriv<'s>(
    scope: &'s Scope<'_>,
    args: CipherArgs<'_>,
) -> Result<Object<'s>, Thrown> {
    let object = cipheriv_class::new_instance(scope)?;
    let state = cipheriv_class::state_of(scope, object)?;
    init_cipher(scope, object, state, Direction::Encrypt, args)?;
    Ok(object)
}

/// `createDecipheriv`: a new `Decipheriv` for `args`.
pub(super) fn new_decipheriv<'s>(
    scope: &'s Scope<'_>,
    args: CipherArgs<'_>,
) -> Result<Object<'s>, Thrown> {
    let object = decipheriv_class::new_instance(scope)?;
    let state = decipheriv_class::state_of(scope, object)?;
    init_cipher(scope, object, state, Direction::Decrypt, args)?;
    Ok(object)
}

/// Register the classes of the ciphers.
pub(super) fn register_classes(scope: &Scope<'_>, global: Object<'_>) -> Result<(), ExnThrown> {
    NativeCipher::add_to_global(scope, global);
    cipheriv_class::register(scope)?;
    decipheriv_class::register(scope)?;
    Ok(())
}

/// `getCiphers`: a new array of the names of the ciphers.
pub(super) fn cipher_names<'s>(scope: &'s Scope<'_>) -> Result<js::Array<'s>, ExnThrown> {
    super::string_array(scope, CIPHERS)
}

/// `getCipherInfo`: the properties of the cipher `name_or_nid`, or `undefined` if the cipher or a
/// key or initialization vector with the size in `options` isn't supported.
pub(super) fn cipher_info<'s>(
    scope: &'s Scope<'_>,
    name_or_nid: HandleValue<'_>,
    options: Option<HandleValue<'_>>,
) -> Result<HandleValue<'s>, Thrown> {
    let undefined = HandleValue::undefined();
    let cipher = if name_or_nid.is_string() {
        CipherType::from_name(&validate_string(scope, name_or_nid, "nameOrNid")?)
    } else if name_or_nid.is_number() {
        let nid = validate_int32(scope, name_or_nid, "nameOrNid", f64::from(i32::MIN))?;
        CipherType::from_nid(nid as i32)
    } else {
        let expected = "one of type string or number";
        return Err(NodeError::invalid_arg_type(scope, "nameOrNid", expected, name_or_nid).into());
    };
    let (mut key_length, mut iv_length) = (None, None);
    if let Some(options) = options.filter(|options| !options.is_undefined()) {
        let options = validate_plain_object(scope, options, "options", false)?;
        let key_value = options.get_property(scope, c"keyLength")?;
        let iv_value = options.get_property(scope, c"ivLength")?;
        let length = |value: HandleValue<'_>, label: &str| {
            if value.is_undefined() {
                return Ok(None);
            }
            validate_int32(scope, value, label, f64::from(i32::MIN)).map(|n| Some(n as i32))
        };
        key_length = length(key_value, "options.keyLength")?;
        iv_length = length(iv_value, "options.ivLength")?;
    }
    let Some(cipher) = cipher else {
        return Ok(undefined);
    };
    let key_size = cipher.key_size as i32;
    let iv_size = iv_length.unwrap_or(cipher.iv_size() as i32);
    let supported = match cipher.mode {
        Mode::Gcm => true,
        Mode::Ccm => (7..=13).contains(&iv_size),
        _ => iv_size == cipher.iv_size() as i32,
    };
    if !supported || key_length.is_some_and(|length| length != key_size) {
        return Ok(undefined);
    }
    let info = Object::new_plain(scope)?;
    let mode = match cipher.mode {
        Mode::WrapPad => Mode::Wrap.name(),
        mode => mode.name(),
    };
    info.set_property(scope, c"mode", mode)?;
    info.set_property(scope, c"name", cipher.name().as_str())?;
    info.set_property(scope, c"nid", cipher.nid())?;
    if let Some(size) = cipher.block_size() {
        info.set_property(scope, c"blockSize", size as i32)?;
    }
    if iv_size != 0 {
        info.set_property(scope, c"ivLength", iv_size)?;
    }
    info.set_property(scope, c"keyLength", key_size)?;
    Ok(info.to_jsval_throwing(scope)?)
}
