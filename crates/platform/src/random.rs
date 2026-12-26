// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Cryptographically secure random bytes: the operating system's source natively, and
//! `wasi:random/random` on wasm.

/// Fill `bytes` with cryptographically secure random bytes.
///
/// # Panics
///
/// Natively, if the operating system provides no random source.
#[cfg(not(target_arch = "wasm32"))]
pub fn fill(bytes: &mut [u8]) {
    getrandom::fill(bytes).expect("the operating system provides random bytes");
}

#[cfg(target_env = "p2")]
use wasip2::random::random::get_random_bytes;
#[cfg(target_env = "p3")]
use wasip3::random::random::get_random_bytes;

/// Fill `bytes` with cryptographically secure random bytes, requested in chunks of at most
/// 64 KiB.
#[cfg(target_arch = "wasm32")]
pub fn fill(bytes: &mut [u8]) {
    const CHUNK: usize = 64 * 1024;
    let mut filled = 0;
    while filled < bytes.len() {
        let remaining = (bytes.len() - filled).min(CHUNK) as u64;
        let chunk = get_random_bytes(remaining);
        let count = chunk.len().min(bytes.len() - filled);
        bytes[filled..filled + count].copy_from_slice(&chunk[..count]);
        filled += count;
    }
}

/// [`fill`] under the name by which the replacement of `getrandom` 0.2 in `crates/getrandom-0_2`
/// calls it.
#[cfg(target_arch = "wasm32")]
#[no_mangle]
fn starling_random_fill(bytes: &mut [u8]) {
    fill(bytes);
}

/// A version 4 UUID from 16 random bytes, in the lowercase hyphenated form.
pub fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    fill(&mut bytes);
    format_uuid(bytes, 4)
}

/// A version 7 UUID of the current time and 10 random bytes, in the lowercase hyphenated form.
pub fn uuid_v7() -> String {
    let unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64);
    let mut bytes = [0u8; 16];
    let (time, random) = bytes.split_at_mut(6);
    time.copy_from_slice(&unix_ms.to_be_bytes()[2..]);
    fill(random);
    format_uuid(bytes, 7)
}

/// The lowercase hyphenated form of the UUID `bytes`, with its version set to `version` and its
/// variant to the one of RFC 9562.
fn format_uuid(mut bytes: [u8; 16], version: u8) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes[6] = (bytes[6] & 0x0f) | (version << 4);
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut uuid = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            uuid.push('-');
        }
        uuid.push(char::from(DIGITS[usize::from(byte >> 4)]));
        uuid.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    uuid
}
