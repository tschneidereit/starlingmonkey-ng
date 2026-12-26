// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! AES and its modes of operation for `crypto.subtle` and `node:crypto`: ECB, CBC, CTR, GCM and
//! CCM, and key wrapping as RFC 3394 and RFC 5649 define it.
//!
//! GCM and CCM are built from the block cipher, CTR mode and GHASH, because the lengths of their
//! IVs and tags are only known at runtime, and the types of the `aes-gcm` and `ccm` crates fix them
//! at compile time. The `aes-kw` crate only supports the default initial values.

use aes::{Aes128, Aes192, Aes256};
use cipher::{
    consts::U16, Block, BlockCipherDecClosure, BlockCipherDecrypt, BlockCipherEncClosure,
    BlockCipherEncrypt, BlockModeDecrypt, BlockModeEncrypt, BlockSizeUser, InnerIvInit, KeyInit,
    StreamCipher,
};
use digest::block_buffer::EagerBuffer;
use ghash::{universal_hash::UniversalHash, GHash};
use js::typedarray::{try_copy, try_zeroed};

use super::digest::constant_time_eq;

/// The size of AES's blocks in bytes.
pub const BLOCK_SIZE: usize = 16;

/// Whether a cipher encrypts or decrypts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Direction {
    #[default]
    Encrypt,
    Decrypt,
}

/// AES with a key of 128, 192 or 256 bits.
#[derive(Clone)]
pub enum Aes {
    Aes128(Aes128),
    Aes192(Aes192),
    Aes256(Aes256),
}

impl Aes {
    /// AES with `key`, or `None` if `key` doesn't have 16, 24 or 32 bytes.
    pub fn new(key: &[u8]) -> Option<Aes> {
        match key.len() {
            16 => Aes128::new_from_slice(key).ok().map(Aes::Aes128),
            24 => Aes192::new_from_slice(key).ok().map(Aes::Aes192),
            32 => Aes256::new_from_slice(key).ok().map(Aes::Aes256),
            _ => None,
        }
    }
}

impl BlockSizeUser for Aes {
    type BlockSize = U16;
}

impl BlockCipherEncrypt for Aes {
    fn encrypt_with_backend(&self, f: impl BlockCipherEncClosure<BlockSize = U16>) {
        match self {
            Aes::Aes128(aes) => aes.encrypt_with_backend(f),
            Aes::Aes192(aes) => aes.encrypt_with_backend(f),
            Aes::Aes256(aes) => aes.encrypt_with_backend(f),
        }
    }
}

impl BlockCipherDecrypt for Aes {
    fn decrypt_with_backend(&self, f: impl BlockCipherDecClosure<BlockSize = U16>) {
        match self {
            Aes::Aes128(aes) => aes.decrypt_with_backend(f),
            Aes::Aes192(aes) => aes.decrypt_with_backend(f),
            Aes::Aes256(aes) => aes.decrypt_with_backend(f),
        }
    }
}

/// The mode of a [`BlockStream`].
enum BlockMode {
    EcbEncrypt(Aes),
    EcbDecrypt(Aes),
    CbcEncrypt(cbc::Encryptor<Aes>),
    CbcDecrypt(cbc::Decryptor<Aes>),
}

impl BlockMode {
    fn direction(&self) -> Direction {
        match self {
            BlockMode::EcbEncrypt(_) | BlockMode::CbcEncrypt(_) => Direction::Encrypt,
            BlockMode::EcbDecrypt(_) | BlockMode::CbcDecrypt(_) => Direction::Decrypt,
        }
    }

    /// Encrypt or decrypt `blocks` in place.
    fn process(&mut self, blocks: &mut [Block<Aes>]) {
        match self {
            BlockMode::EcbEncrypt(aes) => aes.encrypt_blocks(blocks),
            BlockMode::EcbDecrypt(aes) => aes.decrypt_blocks(blocks),
            BlockMode::CbcEncrypt(cbc) => cbc.encrypt_blocks(blocks),
            BlockMode::CbcDecrypt(cbc) => cbc.decrypt_blocks(blocks),
        }
    }
}

/// The failure to finish the message of a [`BlockStream`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinishError {
    /// The message's length isn't a multiple of the block size, or it is zero for a message with
    /// padding that is decrypted.
    WrongLength,
    /// The decrypted message doesn't end with valid padding.
    BadPadding,
}

/// AES in ECB or CBC mode for a message that is processed in parts, with the padding of PKCS #7
/// unless [`BlockStream::set_padding`] disabled it.
pub struct BlockStream {
    mode: BlockMode,
    padding: bool,
    /// The first `held` bytes are the end of the message so far, which wasn't processed yet. That
    /// is an incomplete block, or the last complete block if it can contain padding to remove.
    block: Block<Aes>,
    held: usize,
}

impl BlockStream {
    fn new(mode: BlockMode) -> Self {
        BlockStream {
            mode,
            padding: true,
            block: Block::<Aes>::default(),
            held: 0,
        }
    }

    /// AES in ECB mode.
    pub fn ecb(aes: Aes, direction: Direction) -> Self {
        BlockStream::new(match direction {
            Direction::Encrypt => BlockMode::EcbEncrypt(aes),
            Direction::Decrypt => BlockMode::EcbDecrypt(aes),
        })
    }

    /// AES in CBC mode with the initialization vector `iv`.
    pub fn cbc(aes: Aes, direction: Direction, iv: &[u8; BLOCK_SIZE]) -> Self {
        let iv = iv.into();
        BlockStream::new(match direction {
            Direction::Encrypt => BlockMode::CbcEncrypt(cbc::Encryptor::inner_iv_init(aes, iv)),
            Direction::Decrypt => BlockMode::CbcDecrypt(cbc::Decryptor::inner_iv_init(aes, iv)),
        })
    }

    /// Set whether the message has padding.
    pub fn set_padding(&mut self, padding: bool) {
        self.padding = padding;
    }

    /// Process `data`, the next part of the message. Returns the output for the blocks completed so
    /// far, without a last block that can contain padding to remove, or `None` if it can't be
    /// allocated.
    pub fn update(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        let total = self.held + data.len();
        let mut held = total % BLOCK_SIZE;
        if held == 0 && total > 0 && self.padding && self.mode.direction() == Direction::Decrypt {
            held = BLOCK_SIZE;
        }
        let mut output = Vec::new();
        output.try_reserve_exact(total).ok()?;
        output.extend_from_slice(&self.block[..self.held]);
        output.extend_from_slice(data);
        self.block[..held].copy_from_slice(&output[total - held..]);
        self.held = held;
        output.truncate(total - held);
        self.mode
            .process(Block::<Aes>::slice_as_chunks_mut(&mut output).0);
        Some(output)
    }

    /// Finish the message. Returns the rest of the output, which has at most [`BLOCK_SIZE`] bytes.
    pub fn finish(mut self) -> Result<Vec<u8>, FinishError> {
        match self.mode.direction() {
            Direction::Encrypt if self.padding => {
                let padding = BLOCK_SIZE - self.held;
                self.block[self.held..].fill(padding as u8);
            }
            _ if self.held == 0 && !self.padding => return Ok(Vec::new()),
            _ if self.held != BLOCK_SIZE => return Err(FinishError::WrongLength),
            _ => {}
        }
        self.mode.process(std::slice::from_mut(&mut self.block));
        let mut length = BLOCK_SIZE;
        if self.padding && self.mode.direction() == Direction::Decrypt {
            length -= padding_length(&self.block).ok_or(FinishError::BadPadding)?;
        }
        Ok(self.block[..length].to_vec())
    }
}

/// The length of the PKCS #7 padding at the end of `block`, or `None` if it is invalid. Every byte of
/// the block is checked, even after an invalid one.
fn padding_length(block: &Block<Aes>) -> Option<usize> {
    let padding = block[BLOCK_SIZE - 1];
    let mut invalid = u8::from(padding == 0) | u8::from(padding as usize > BLOCK_SIZE);
    for (index, byte) in block.iter().rev().enumerate() {
        let is_padding = u8::from(index < padding as usize);
        invalid |= is_padding * (byte ^ padding);
    }
    (invalid == 0).then_some(padding as usize)
}

/// AES in CTR mode for a message that is processed in parts. Encryption and decryption are the same
/// operation.
pub struct Ctr(ctr::Ctr128BE<Aes>);

impl Ctr {
    /// AES in CTR mode with the initial counter block `counter`, which is incremented as one
    /// 128-bit big-endian integer and wraps around.
    pub fn new(aes: Aes, counter: &[u8; BLOCK_SIZE]) -> Self {
        let core = ctr::CtrCore::inner_iv_init(aes, counter.into());
        Ctr(ctr::Ctr128BE::from_core(core))
    }

    /// Encrypt or decrypt `data`, the next part of the message, in place.
    pub fn apply(&mut self, data: &mut [u8]) {
        self.0.apply_keystream(data);
    }
}

/// Encrypt or decrypt the message `data` in place with AES in CTR mode. Only the last `length` bits
/// of the initial counter block `counter`, from 1 to 128, are incremented, and they wrap around.
/// Returns `None` and leaves `data` as it is if `data` has more blocks than the counter has values.
pub fn ctr_with_counter_length(
    aes: Aes,
    counter: &[u8; BLOCK_SIZE],
    length: u8,
    data: &mut [u8],
) -> Option<()> {
    let initial = u128::from_be_bytes(*counter);
    let mask = u128::MAX >> (128 - u32::from(length));
    if data.len().div_ceil(BLOCK_SIZE) as u128 > mask.saturating_add(1) {
        return None;
    }
    // The counter wraps around at most once, so there are at most two parts without a wrap.
    let blocks = (mask - (initial & mask)).saturating_add(1);
    let split = usize::try_from(blocks.saturating_mul(BLOCK_SIZE as u128)).unwrap_or(usize::MAX);
    let (head, tail) = data.split_at_mut(split.min(data.len()));
    if !tail.is_empty() {
        Ctr::new(aes.clone(), &(initial & !mask).to_be_bytes()).apply(tail);
    }
    Ctr::new(aes, counter).apply(head);
    Some(())
}

/// The universal hash of an authenticated cipher, such as GHASH, for data that is added in parts.
#[derive(Clone)]
pub(super) struct HashStream<H: UniversalHash + BlockSizeUser<BlockSize = U16>> {
    hash: H,
    buffer: EagerBuffer<U16>,
}

impl<H: UniversalHash + BlockSizeUser<BlockSize = U16>> HashStream<H> {
    pub(super) fn new(hash: H) -> Self {
        HashStream {
            hash,
            buffer: EagerBuffer::default(),
        }
    }

    pub(super) fn update(&mut self, data: &[u8]) {
        let HashStream { hash, buffer } = self;
        buffer.digest_blocks(data, |blocks| hash.update(blocks));
    }

    /// Add zeros until the length of the data is a multiple of the block size.
    pub(super) fn pad(&mut self) {
        if self.buffer.get_pos() != 0 {
            let block = self.buffer.pad_with_zeros();
            self.hash.update(&[block]);
        }
    }

    /// Pad the data, add `lengths`, a last block, and return the hash.
    pub(super) fn finish(mut self, lengths: [u8; BLOCK_SIZE]) -> Block<Aes> {
        self.pad();
        self.hash.update(&[lengths.into()]);
        self.hash.finalize()
    }
}

/// The last block of GHASH: the lengths `first` and `second`, given in bytes, as 64-bit integers in
/// bits.
fn ghash_lengths(first: u64, second: u64) -> [u8; BLOCK_SIZE] {
    (u128::from(first * 8) << 64 | u128::from(second * 8)).to_be_bytes()
}

/// AES in GCM as NIST SP 800-38D defines it, for a message that is processed in parts.
pub struct Gcm {
    direction: Direction,
    ctr: ctr::Ctr32BE<Aes>,
    ghash: HashStream<GHash>,
    /// The first block of the key stream, which encrypts the tag.
    tag_mask: Block<Aes>,
    additional_length: u64,
    data_length: u64,
}

impl Gcm {
    /// AES in GCM with the initialization vector `iv`, which can have any length except zero.
    pub fn new(aes: Aes, direction: Direction, iv: &[u8]) -> Self {
        let mut key = Block::<Aes>::default();
        aes.encrypt_block(&mut key);
        let ghash = HashStream::new(GHash::new(&key));
        let mut counter = Block::<Aes>::default();
        if iv.len() == 12 {
            counter[..12].copy_from_slice(iv);
            counter[BLOCK_SIZE - 1] = 1;
        } else {
            let mut hash = ghash.clone();
            hash.update(iv);
            counter = hash.finish(ghash_lengths(0, iv.len() as u64));
        }
        let mut ctr = ctr::Ctr32BE::from_core(ctr::CtrCore::inner_iv_init(aes, &counter));
        let mut tag_mask = Block::<Aes>::default();
        ctr.apply_keystream(&mut tag_mask);
        Gcm {
            direction,
            ctr,
            ghash,
            tag_mask,
            additional_length: 0,
            data_length: 0,
        }
    }

    /// Add `data` to the additional authenticated data. Returns `None` if a part of the message was
    /// already processed.
    pub fn add_additional_data(&mut self, data: &[u8]) -> Option<()> {
        if self.data_length > 0 {
            return None;
        }
        self.ghash.update(data);
        self.additional_length += data.len() as u64;
        Some(())
    }

    /// Encrypt or decrypt `data`, the next part of the message, in place. Returns `None` and leaves
    /// `data` as it is if the message is longer than 2^36 - 32 bytes, the maximum length of GCM.
    pub fn apply(&mut self, data: &mut [u8]) -> Option<()> {
        self.ctr.check_remaining(data.len()).ok()?;
        if self.data_length == 0 && !data.is_empty() {
            self.ghash.pad();
        }
        self.data_length += data.len() as u64;
        match self.direction {
            Direction::Encrypt => {
                self.ctr.apply_keystream(data);
                self.ghash.update(data);
            }
            Direction::Decrypt => {
                self.ghash.update(data);
                self.ctr.apply_keystream(data);
            }
        }
        Some(())
    }

    /// The authentication tag of the message. Its first bytes are the tag for a shorter length.
    pub fn tag(self) -> [u8; BLOCK_SIZE] {
        let lengths = ghash_lengths(self.additional_length, self.data_length);
        let hash = self.ghash.finish(lengths);
        std::array::from_fn(|index| hash[index] ^ self.tag_mask[index])
    }

    /// Whether `tag` is the authentication tag of the message for its length, which must be from 1
    /// to 16 bytes. The time the comparison takes only depends on the length.
    pub fn verify(self, tag: &[u8]) -> bool {
        matches!(tag.len(), 1..=BLOCK_SIZE) && constant_time_eq(&self.tag()[..tag.len()], tag)
    }
}

/// The CBC-MAC of CCM.
struct CbcMac<'a> {
    aes: &'a Aes,
    state: Block<Aes>,
    buffer: EagerBuffer<U16>,
}

impl CbcMac<'_> {
    fn update(&mut self, data: &[u8]) {
        let CbcMac { aes, state, buffer } = self;
        buffer.digest_blocks(data, |blocks| {
            for block in blocks {
                for (state, byte) in state.iter_mut().zip(block) {
                    *state ^= byte;
                }
                aes.encrypt_block(state);
            }
        });
    }

    /// Add zeros until the length of the data is a multiple of the block size.
    fn pad(&mut self) {
        let position = self.buffer.get_pos();
        if position != 0 {
            self.update(&[0; BLOCK_SIZE][position..]);
        }
    }
}

/// Encrypt or decrypt the message `data` in place with AES in CCM as NIST SP 800-38C defines it.
/// Returns the authentication tag, whose first `tag_length` bytes are used.
///
/// `nonce` must have from 7 to 13 bytes, `tag_length` must be an even number from 4 to 16, and the
/// length of `data` must be below 2^(8 * (15 - `nonce.len()`)).
pub fn ccm(
    aes: &Aes,
    direction: Direction,
    nonce: &[u8],
    additional_data: &[u8],
    tag_length: usize,
    data: &mut [u8],
) -> [u8; BLOCK_SIZE] {
    let length_size = BLOCK_SIZE - 1 - nonce.len();
    // The first block of the MAC ends with the message's length, whose high bytes `nonce` replaces.
    let mut first = (data.len() as u128).to_be_bytes();
    first[0] = (length_size - 1) as u8 | ((tag_length - 2) / 2 * 8) as u8;
    if !additional_data.is_empty() {
        first[0] |= 0x40;
    }
    first[1..=nonce.len()].copy_from_slice(nonce);
    let mut mac = CbcMac {
        aes,
        state: Block::<Aes>::default(),
        buffer: EagerBuffer::default(),
    };
    mac.update(&first);
    match additional_data.len() as u64 {
        0 => {}
        length @ 1..0xff00 => mac.update(&(length as u16).to_be_bytes()),
        length @ 0xff00..=0xffff_ffff => {
            mac.update(&[0xff, 0xfe]);
            mac.update(&(length as u32).to_be_bytes());
        }
        length => {
            mac.update(&[0xff, 0xff]);
            mac.update(&length.to_be_bytes());
        }
    }
    mac.update(additional_data);
    mac.pad();

    let mut counter = [0; BLOCK_SIZE];
    counter[0] = (length_size - 1) as u8;
    counter[1..=nonce.len()].copy_from_slice(nonce);
    let mut ctr = Ctr::new(aes.clone(), &counter);
    let mut tag = [0; BLOCK_SIZE];
    ctr.apply(&mut tag);
    match direction {
        Direction::Encrypt => {
            mac.update(data);
            ctr.apply(data);
        }
        Direction::Decrypt => {
            ctr.apply(data);
            mac.update(data);
        }
    }
    mac.pad();
    for (byte, mac) in tag.iter_mut().zip(mac.state) {
        *byte ^= mac;
    }
    tag
}

/// The size of the blocks that key wrapping processes, and of its initial value, in bytes.
const SEMIBLOCK_SIZE: usize = BLOCK_SIZE / 2;

/// The default initial value of RFC 3394.
pub const WRAP_IV: [u8; SEMIBLOCK_SIZE] = [0xa6; SEMIBLOCK_SIZE];

/// Wrap `data` with the initial value `iv`, as section 2.2.1 of RFC 3394 defines it. Returns `None`
/// if the length of `data` isn't a multiple of 8 or is below 16, or if the output can't be
/// allocated.
pub fn wrap(aes: &Aes, iv: &[u8; SEMIBLOCK_SIZE], data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < BLOCK_SIZE || !data.len().is_multiple_of(SEMIBLOCK_SIZE) {
        return None;
    }
    let mut output = try_zeroed(data.len() + SEMIBLOCK_SIZE)?;
    output[..SEMIBLOCK_SIZE].copy_from_slice(iv);
    output[SEMIBLOCK_SIZE..].copy_from_slice(data);
    wrap_in_place(aes, &mut output);
    Some(output)
}

/// Unwrap `data`, which was wrapped with the initial value `iv`, as section 2.2.2 of RFC 3394
/// defines it. Returns `None` if the length of `data` isn't a multiple of 8 or is below 24, if the
/// initial value doesn't match, or if the output can't be allocated.
pub fn unwrap(aes: &Aes, iv: &[u8; SEMIBLOCK_SIZE], data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < BLOCK_SIZE + SEMIBLOCK_SIZE || !data.len().is_multiple_of(SEMIBLOCK_SIZE) {
        return None;
    }
    let mut output = try_copy(data)?;
    unwrap_in_place(aes, &mut output);
    if !constant_time_eq(&output[..SEMIBLOCK_SIZE], iv) {
        return None;
    }
    output.drain(..SEMIBLOCK_SIZE);
    Some(output)
}

/// Wrap `data`, which can have any length from 1 to 2^32 - 1 bytes, with the first half `iv` of the
/// alternative initial value, as section 4.1 of RFC 5649 defines it. Returns `None` for another
/// length, or if the output can't be allocated.
pub fn wrap_padded(aes: &Aes, iv: &[u8; 4], data: &[u8]) -> Option<Vec<u8>> {
    let length = u32::try_from(data.len()).ok().filter(|&n| n > 0)?;
    let padded = data.len().checked_next_multiple_of(SEMIBLOCK_SIZE)?;
    let mut output = try_zeroed(padded.checked_add(SEMIBLOCK_SIZE)?)?;
    output[..4].copy_from_slice(iv);
    output[4..SEMIBLOCK_SIZE].copy_from_slice(&length.to_be_bytes());
    output[SEMIBLOCK_SIZE..][..data.len()].copy_from_slice(data);
    match <&mut Block<Aes>>::try_from(output.as_mut_slice()) {
        Ok(block) => aes.encrypt_block(block),
        Err(_) => wrap_in_place(aes, &mut output),
    }
    Some(output)
}

/// Unwrap `data`, which [`wrap_padded`] wrapped with `iv`, as section 4.2 of RFC 5649 defines it.
/// Returns `None` if the length of `data` isn't a multiple of 8 or is below 16, if the initial value
/// or the padding is invalid, or if the output can't be allocated.
pub fn unwrap_padded(aes: &Aes, iv: &[u8; 4], data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < BLOCK_SIZE || !data.len().is_multiple_of(SEMIBLOCK_SIZE) {
        return None;
    }
    let mut output = try_copy(data)?;
    match <&mut Block<Aes>>::try_from(output.as_mut_slice()) {
        Ok(block) => aes.decrypt_block(block),
        Err(_) => unwrap_in_place(aes, &mut output),
    }
    let (initial, padded) = output.split_at(SEMIBLOCK_SIZE);
    let length = u32::from_be_bytes(initial[4..].try_into().ok()?) as usize;
    let valid = constant_time_eq(&initial[..4], iv)
        && length.checked_next_multiple_of(SEMIBLOCK_SIZE) == Some(padded.len())
        && constant_time_eq(
            &padded[length..],
            &[0; SEMIBLOCK_SIZE][..padded.len() - length],
        );
    if !valid {
        return None;
    }
    output.truncate(SEMIBLOCK_SIZE + length);
    output.drain(..SEMIBLOCK_SIZE);
    Some(output)
}

/// The number of the step of RFC 3394 for the block `index` in the round `round`, for `data` with an
/// initial value and at least two blocks.
fn wrap_step(data: &[u8], round: usize, index: usize) -> [u8; SEMIBLOCK_SIZE] {
    let blocks = (data.len() / SEMIBLOCK_SIZE - 1) as u64;
    (blocks * round as u64 + index as u64).to_be_bytes()
}

/// Wrap `data` in place. It starts with the initial value, which at least two blocks follow.
fn wrap_in_place(aes: &Aes, data: &mut [u8]) {
    let mut block = Block::<Aes>::default();
    block[..SEMIBLOCK_SIZE].copy_from_slice(&data[..SEMIBLOCK_SIZE]);
    for round in 0..6 {
        for index in 1..data.len() / SEMIBLOCK_SIZE {
            let step = wrap_step(data, round, index);
            let register = &mut data[index * SEMIBLOCK_SIZE..][..SEMIBLOCK_SIZE];
            block[SEMIBLOCK_SIZE..].copy_from_slice(register);
            aes.encrypt_block(&mut block);
            for (byte, step) in block.iter_mut().zip(step) {
                *byte ^= step;
            }
            register.copy_from_slice(&block[SEMIBLOCK_SIZE..]);
        }
    }
    data[..SEMIBLOCK_SIZE].copy_from_slice(&block[..SEMIBLOCK_SIZE]);
}

/// Unwrap `data`, at least three blocks, in place. It starts with the initial value afterwards.
fn unwrap_in_place(aes: &Aes, data: &mut [u8]) {
    let mut block = Block::<Aes>::default();
    block[..SEMIBLOCK_SIZE].copy_from_slice(&data[..SEMIBLOCK_SIZE]);
    for round in (0..6).rev() {
        for index in (1..data.len() / SEMIBLOCK_SIZE).rev() {
            let step = wrap_step(data, round, index);
            let register = &mut data[index * SEMIBLOCK_SIZE..][..SEMIBLOCK_SIZE];
            for (byte, step) in block.iter_mut().zip(step) {
                *byte ^= step;
            }
            block[SEMIBLOCK_SIZE..].copy_from_slice(register);
            aes.decrypt_block(&mut block);
            register.copy_from_slice(&block[SEMIBLOCK_SIZE..]);
        }
    }
    data[..SEMIBLOCK_SIZE].copy_from_slice(&block[..SEMIBLOCK_SIZE]);
}
