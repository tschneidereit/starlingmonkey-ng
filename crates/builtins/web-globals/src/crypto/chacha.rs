// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! ChaCha20-Poly1305 for `node:crypto`, as RFC 8439 defines it, for a message that is processed in
//! parts.
//!
//! It is built from the stream cipher and the authenticator, because the `chacha20poly1305` crate
//! only processes whole messages.

use chacha20::ChaCha20;
use cipher::{KeyInit, KeyIvInit, StreamCipher};
use poly1305::Poly1305;

use super::aes::{Direction, HashStream, BLOCK_SIZE};
use super::digest::constant_time_eq;

/// The size of the key in bytes.
pub const KEY_SIZE: usize = 32;

/// The size of the nonce in bytes.
pub const NONCE_SIZE: usize = 12;

/// ChaCha20-Poly1305 for one message. Both parts run in constant time.
pub struct ChaCha20Poly1305 {
    direction: Direction,
    cipher: ChaCha20,
    hash: HashStream<Poly1305>,
    additional_length: u64,
    data_length: u64,
}

impl ChaCha20Poly1305 {
    pub fn new(key: &[u8; KEY_SIZE], nonce: &[u8; NONCE_SIZE], direction: Direction) -> Self {
        let mut cipher = ChaCha20::new(key.into(), nonce.into());
        // The first half of the first block is the key of the authenticator.
        let mut block = [0; 64];
        cipher.apply_keystream(&mut block);
        let (hash_key, _) = block.split_at(KEY_SIZE);
        let hash = Poly1305::new_from_slice(hash_key).expect("the size of the key is right");
        ChaCha20Poly1305 {
            direction,
            cipher,
            hash: HashStream::new(hash),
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
        self.hash.update(data);
        self.additional_length += data.len() as u64;
        Some(())
    }

    /// Encrypt or decrypt `data`, the next part of the message, in place. Returns `None` and leaves
    /// `data` as it is if the message is longer than 2^38 - 64 bytes, the maximum length.
    pub fn apply(&mut self, data: &mut [u8]) -> Option<()> {
        self.cipher.check_remaining(data.len()).ok()?;
        if self.data_length == 0 && !data.is_empty() {
            self.hash.pad();
        }
        self.data_length += data.len() as u64;
        match self.direction {
            Direction::Encrypt => {
                self.cipher.apply_keystream(data);
                self.hash.update(data);
            }
            Direction::Decrypt => {
                self.hash.update(data);
                self.cipher.apply_keystream(data);
            }
        }
        Some(())
    }

    /// The authentication tag of the message. Its first bytes are the tag for a shorter length.
    pub fn tag(self) -> [u8; BLOCK_SIZE] {
        let lengths = u128::from(self.data_length) << 64 | u128::from(self.additional_length);
        self.hash.finish(lengths.to_le_bytes()).into()
    }

    /// Whether `tag` is the authentication tag of the message for its length, which must be from 1
    /// to 16 bytes. The time the comparison takes only depends on the length.
    pub fn verify(self, tag: &[u8]) -> bool {
        matches!(tag.len(), 1..=BLOCK_SIZE) && constant_time_eq(&self.tag()[..tag.len()], tag)
    }
}
