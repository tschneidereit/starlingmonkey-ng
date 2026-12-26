// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Diffie-Hellman over the integers modulo a prime for `node:crypto`: the parameters, key pairs and
//! the key agreement, with OpenSSL's limits.
//!
//! The exponentiation takes a time that depends on the sizes of the prime and of the private key, but
//! not on their values.

use crypto_bigint::modular::{BoxedMontyForm, BoxedMontyParams};
use crypto_bigint::{BoxedUint, Resize};
use crypto_primes::hazmat::SetBits;
use crypto_primes::{is_prime, Flavor};

use super::prime::sieve;
use super::rsa::{integer, padded, strip_zeros};

/// The minimum size in bits of a prime for keys.
pub const MIN_PRIME_BITS: usize = 512;

/// The maximum size in bits of a prime for keys.
pub const MAX_PRIME_BITS: usize = 10000;

/// The maximum size in bits of the numbers of [`DhParams`].
const MAX_CHECKED_BITS: usize = 32768;

/// The bits of the result of [`DhParams::check`]: the prime isn't one.
const NOT_PRIME: u32 = 1;
/// Half of the prime, rounded down, isn't prime.
const NOT_SAFE_PRIME: u32 = 2;
/// The generator isn't between 1 and the prime minus 1.
const UNSUITABLE_GENERATOR: u32 = 8;
/// The prime has fewer than [`MIN_PRIME_BITS`] bits.
const PRIME_TOO_SMALL: u32 = 0x80;
/// The prime has more than [`MAX_PRIME_BITS`] bits.
const PRIME_TOO_LARGE: u32 = 0x100;

/// The first 8064 bits of pi, from which the primes of RFC 2409 and RFC 3526 are derived.
const PI: &str = "c90fdaa22168c234c4c6628b80dc1cd129024e088a67cc74020bbea63b139b22514a08798e3404dd\
     ef9519b3cd3a431b302b0a6df25f14374fe1356d6d51c245e485b576625e7ec6f44c42e9a637ed6b\
     0bff5cb6f406b7edee386bfb5a899fa5ae9f24117c4b1fe649286651ece45b3dc2007cb8a163bf05\
     98da48361c55d39a69163fa8fd24cf5f83655d23dca3ad961c62f356208552bb9ed529077096966d\
     670c354e4abc9804f1746c08ca18217c32905e462e36ce3be39e772c180e86039b2783a2ec07a28f\
     b5c55df06f4c52c9de2bcbf6955817183995497cea956ae515d2261898fa051015728e5a8aaac42d\
     ad33170d04507a33a85521abdf1cba64ecfb850458dbef0a8aea71575d060c7db3970f85a6e1e4c7\
     abf5ae8cdb0933d71e8c94e04a25619dcee3d2261ad2ee6bf12ffa06d98a0864d87602733ec86a64\
     521f2b18177b200cbbe117577a615d6c770988c0bad946e208e24fa074e5ab3143db5bfce0fd108e\
     4b82d120a92108011a723c12a787e6d788719a10bdba5b2699c327186af4e23c1a946834b6150bda\
     2583e9ca2ad44ce8dbbbc2db04de8ef92e8efc141fbecaa6287c59474e6bc05d99b2964fa090c3a2\
     233ba186515be7ed1f612970cee2d7afb81bdd762170481cd0069127d5b05aa993b4ea988d8fddc1\
     86ffb7dc90a6c08f4df435c93402849236c3fab4d27c7026c1d4dcb2602646dec9751e763dba37bd\
     f8ff9406ad9e530ee5db382f413001aeb06a53ed9027d831179727b0865a8918da3edbebcf9b14ed\
     44ce6cbaced4bb1bdb7f1447e6cc254b332051512bd7af426fb8f401378cd2bf5983ca01c64b92ec\
     f032ea15d1721d03f482d7ce6e74fef6d55e702f46980c82b5a84031900b1c9e59e7c97fbec7e8f3\
     23a97a7e36cc88be0f1d45b7ff585ac54bd407b22b4154aacc8f6d7ebf48e1d814cc5ed20f8037e0\
     a79715eef29be32806a1d58bb7c5da76f550aa3d8a1fbff0eb19ccb1a313d55cda56c9ec2ef29632\
     387fe8d76e3c0468043e8f663f4860ee12bf2d5b0b7474d6e694f91e6dbe115974a3926f12fee5e4\
     38777cb6a932df8cd8bec4d073b931ba3bc832b68d9dd300741fa7bf8afc47ed2576f6936ba42466\
     3aab639c5ae4f5683423b4742bf1c978238f16cbe39d652de3fdb8befc848ad922222e04a4037c07\
     13eb57a81a23f0c73473fc646cea306b4bcbc8862f8385ddfa9d4b7fa2c087e879683303ed5bdd3a\
     062b3cf5b3a278a66d2a13f83f44f82ddf310ee074ab6a364597e899a0255dc164f31cc50846851d\
     f9ab48195ded7ea1b1d510bd7ee74d73faf36bc31ecfa268359046f4eb879f924009438b481c6cd7\
     889a002ed5ee382bc9190da6fc026e479558e4475677e9aa9e3050e2765694dfc81f56e880b96e71\
     60c980dd98a573ea";

/// The groups of RFC 2409 and RFC 3526: the name, the size of the prime in bits, the number that is
/// added to the bits of pi, and the size in bits of generated private keys, or 0 for the size of the
/// prime.
const GROUPS: [(&str, u32, u32, u32); 8] = [
    ("modp1", 768, 149_686, 0),
    ("modp2", 1024, 129_093, 0),
    ("modp5", 1536, 741_804, 200),
    ("modp14", 2048, 124_476, 225),
    ("modp15", 3072, 1_690_314, 275),
    ("modp16", 4096, 240_904, 325),
    ("modp17", 6144, 929_484, 375),
    ("modp18", 8192, 4_743_158, 400),
];

/// The prime with `bits` bits of the group whose bits of pi are increased by `addend`:
/// 2^bits - 2^(bits - 64) - 1 + 2^64 * (pi's first bits - 128 bits + addend).
fn group_prime(bits: u32, addend: u32) -> Box<[u8]> {
    let pi = BoxedUint::from_be_hex(PI, 8064).into_option();
    let pi = pi.expect("the constant has 8064 bits");
    // Subtracting 1 sets the lowest 64 bits and borrows 1 from the bits above them.
    let middle = pi
        .wrapping_shr_vartime(8192 - bits)
        .wrapping_add(BoxedUint::from(addend - 1));
    let middle = middle.resize_unchecked(bits - 128).to_be_bytes();
    let ones: &[u8] = &[0xff; 8];
    [ones, &middle, ones].concat().into()
}

/// The size of `bytes` in bits, which are the big-endian bytes of a number without zeros at the start.
fn bit_length(bytes: &[u8]) -> usize {
    let leading = bytes.first().map_or(0, |byte| byte.leading_zeros());
    bytes.len() * 8 - leading as usize
}

/// The reason for which a public key can't be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicKeyError {
    /// The key is less than 2.
    TooSmall,
    /// The key is more than the prime minus 2.
    TooLarge,
}

/// A prime and a generator, which don't have to be valid. Their big-endian bytes have no zeros at the
/// start.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DhParams {
    prime: Box<[u8]>,
    generator: Box<[u8]>,
}

impl DhParams {
    /// The parameters with the big-endian bytes `prime` and `generator`, or `None` if either has more
    /// than 32768 bits, which is OpenSSL's limit for [`Self::check`].
    pub fn new(prime: &[u8], generator: &[u8]) -> Option<Self> {
        let (prime, generator) = (strip_zeros(prime), strip_zeros(generator));
        if prime.len().max(generator.len()) * 8 > MAX_CHECKED_BITS {
            return None;
        }
        Some(DhParams {
            prime: prime.into(),
            generator: generator.into(),
        })
    }

    /// The parameters of the group `name`, such as `modp14`, regardless of case.
    pub fn group(name: &str) -> Option<Self> {
        let (_, bits, addend, _) = GROUPS
            .iter()
            .find(|(known, ..)| known.eq_ignore_ascii_case(name))?;
        Some(DhParams {
            prime: group_prime(*bits, *addend),
            generator: Box::new([2]),
        })
    }

    /// New parameters with a safe prime of `bits` bits, in which `generator` generates a large
    /// subgroup. Returns `None` if the size isn't between [`MIN_PRIME_BITS`] and [`MAX_PRIME_BITS`]
    /// or if the generator is less than 2.
    pub fn generate(bits: usize, generator: u32) -> Option<Self> {
        if !(MIN_PRIME_BITS..=MAX_PRIME_BITS).contains(&bits) || generator < 2 {
            return None;
        }
        // These are the remainders that OpenSSL uses. Every safe prime of this size has the last one.
        let (divisor, remainder) = match generator {
            2 => (24, 23),
            5 => (60, 59),
            _ => (12, 11),
        };
        let filter = |prime: &BoxedUint| super::prime::small_remainder(prime, divisor) == remainder;
        let prime = sieve(bits as u32, Flavor::Safe, SetBits::Msb, filter);
        Some(DhParams {
            prime: prime.to_be_bytes_trimmed_vartime(),
            generator: strip_zeros(&generator.to_be_bytes()).into(),
        })
    }

    /// The big-endian bytes of the prime.
    pub fn prime(&self) -> &[u8] {
        &self.prime
    }

    /// The big-endian bytes of the generator.
    pub fn generator(&self) -> &[u8] {
        &self.generator
    }

    /// The size of the prime in bits.
    pub fn prime_bits(&self) -> usize {
        bit_length(&self.prime)
    }

    /// The size in bits of generated private keys if the prime is the one of a known group, for which
    /// it is 0 if the group doesn't define it.
    fn known_private_key_bits(&self) -> Option<u32> {
        let group = GROUPS.iter().find(|(_, bits, addend, _)| {
            *bits as usize == self.prime_bits() && group_prime(*bits, *addend) == self.prime
        });
        group.map(|(.., key_bits)| *key_bits)
    }

    /// Whether the parameters are valid, as OpenSSL's `DH_check` reports it: 0, or the sum of the
    /// `DH_CHECK_*` constants of what is wrong.
    pub fn check(&self) -> u32 {
        let bits = self.prime_bits();
        let mut result = 0;
        if bits < MIN_PRIME_BITS {
            result |= PRIME_TOO_SMALL;
        }
        if bits > MAX_PRIME_BITS {
            result |= PRIME_TOO_LARGE;
        }
        if self.check_range(&self.generator).is_err() {
            result |= UNSUITABLE_GENERATOR;
        }
        if self.known_private_key_bits().is_some() {
            return result;
        }
        if self.prime.last().is_none_or(|last| last % 2 == 0) {
            result |= NOT_PRIME;
        }
        let prime = integer(&self.prime).expect("the size of the prime is limited");
        if !is_prime(Flavor::Any, &prime) {
            result |= NOT_PRIME;
        } else if !is_prime(Flavor::Any, &prime.wrapping_shr_vartime(1)) {
            result |= NOT_SAFE_PRIME;
        }
        result
    }

    /// Whether the public key with the big-endian bytes `key` is between 1 and the prime minus 1,
    /// exclusively. Those two values disclose bits of the private key.
    pub fn check_public_key(&self, key: &[u8]) -> Result<(), PublicKeyError> {
        self.check_range(strip_zeros(key))
    }

    fn check_range(&self, value: &[u8]) -> Result<(), PublicKeyError> {
        if value.is_empty() || *value == [1] {
            return Err(PublicKeyError::TooSmall);
        }
        let mut limit = self.prime.to_vec();
        for byte in limit.iter_mut().rev() {
            let borrow;
            (*byte, borrow) = byte.overflowing_sub(1);
            if !borrow {
                break;
            }
        }
        let limit = strip_zeros(&limit);
        if (value.len(), value) >= (limit.len(), limit) {
            return Err(PublicKeyError::TooLarge);
        }
        Ok(())
    }

    /// The big-endian bytes of a new private key, or `None` if the size of the prime isn't between
    /// [`MIN_PRIME_BITS`] and [`MAX_PRIME_BITS`].
    pub fn generate_private_key(&self) -> Option<Vec<u8>> {
        let bits = self.prime_bits();
        if !(MIN_PRIME_BITS..=MAX_PRIME_BITS).contains(&bits) {
            return None;
        }
        let key_bits = match self.known_private_key_bits() {
            Some(key_bits) if key_bits > 0 => key_bits as usize,
            _ => bits - 1,
        };
        let mut key = vec![0; key_bits.div_ceil(8)];
        loop {
            platform::random::fill(&mut key);
            key[0] &= 0xff >> (key.len() * 8 - key_bits);
            if self.check_public_key(&key).is_ok() {
                return Some(key);
            }
        }
    }

    /// The number with the big-endian bytes `base` to the power of `exponent`, modulo the prime.
    /// Returns `None` if the prime is even or larger than [`MAX_PRIME_BITS`], or if the exponent is
    /// larger than that.
    fn power(&self, base: &[u8], exponent: &[u8]) -> Option<BoxedUint> {
        let too_large = |bytes: &[u8]| bytes.len() * 8 > MAX_PRIME_BITS.next_multiple_of(8);
        if too_large(&self.prime) || too_large(exponent) {
            return None;
        }
        let prime = integer(&self.prime)?;
        let base = integer(base)?.rem_vartime(prime.as_nz_vartime()?);
        let base = base.resize_unchecked(prime.bits_precision());
        let params = BoxedMontyParams::new_vartime(prime.to_odd().into_option()?);
        let exponent = BoxedUint::from_be_slice(exponent, exponent.len().max(1) as u32 * 8).ok()?;
        Some(BoxedMontyForm::new(base, &params).pow(&exponent).retrieve())
    }

    /// The big-endian bytes of the public key that belongs to the private key `private`, or `None` if
    /// the prime is even or either is too large.
    pub fn public_key(&self, private: &[u8]) -> Option<Box<[u8]>> {
        let key = self.power(&self.generator, private)?;
        Some(key.to_be_bytes_trimmed_vartime())
    }

    /// The shared secret for the private key `private` and the public key `public`, which has the size
    /// of the prime. Returns `None` if the public key or the secret isn't between 1 and the prime
    /// minus 1, or if the size of the prime isn't between [`MIN_PRIME_BITS`] and [`MAX_PRIME_BITS`].
    pub fn shared_secret(&self, private: &[u8], public: &[u8]) -> Option<Vec<u8>> {
        if self.prime_bits() < MIN_PRIME_BITS {
            return None;
        }
        self.check_public_key(public).ok()?;
        let secret = padded(&self.power(strip_zeros(public), private)?, self.prime.len());
        self.check_public_key(&secret).ok()?;
        Some(secret)
    }
}

/// A public key with its parameters.
#[derive(Clone, PartialEq, Eq)]
pub struct DhPublicKey {
    pub params: DhParams,
    /// The big-endian bytes of the key, without zeros at the start.
    pub public: Box<[u8]>,
}

/// A private key with its public key.
#[derive(Clone)]
pub struct DhPrivateKey {
    pub public: DhPublicKey,
    /// The big-endian bytes of the key, without zeros at the start.
    pub private: Box<[u8]>,
}

impl DhPrivateKey {
    /// The key with the big-endian bytes `private`, or `None` if the parameters can't be used for keys.
    pub fn new(params: DhParams, private: &[u8]) -> Option<Self> {
        let private: Box<[u8]> = strip_zeros(private).into();
        let public = params.public_key(&private)?;
        Some(DhPrivateKey {
            public: DhPublicKey { params, public },
            private,
        })
    }

    /// Generate a key, or return `None` if the parameters can't be used for keys.
    pub fn generate(params: DhParams) -> Option<Self> {
        let private = params.generate_private_key()?;
        Self::new(params, &private)
    }
}
