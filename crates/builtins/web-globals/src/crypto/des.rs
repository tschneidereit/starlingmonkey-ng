// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Decryption with triple DES, with which older tools encrypt private keys.

use cipher::block_padding::Pkcs7;
use cipher::{BlockModeDecrypt, KeyIvInit};

/// The size of a block, and of the initialization vector, in bytes.
pub const BLOCK_SIZE: usize = 8;

/// The size of the key in bytes.
pub const KEY_SIZE: usize = 24;

/// Decrypt `data` with triple DES in CBC mode. Returns `None` if `key` or `iv` doesn't have the
/// required size or if the padding of PKCS #7 is invalid. The time it takes depends on the key and the
/// data, because the implementation uses lookup tables.
pub fn decrypt_cbc(key: &[u8], iv: &[u8], mut data: Vec<u8>) -> Option<Vec<u8>> {
    let cipher = cbc::Decryptor::<des::TdesEde3>::new_from_slices(key, iv).ok()?;
    let size = cipher.decrypt_padded::<Pkcs7>(&mut data).ok()?.len();
    data.truncate(size);
    Some(data)
}
