// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Prime numbers for `node:crypto`: generating and testing them, with the options of OpenSSL's
//! `BN_generate_prime_ex`.

use crypto_bigint::{BoxedUint, Gcd, Limb, NonZero, RandomBits, Resize};
use crypto_primes::hazmat::{MillerRabin, SetBits, SmallFactorsSieveFactory};
use crypto_primes::{is_prime, sieve_and_find, Flavor};

use super::asymmetric::PlatformRng;
use super::rsa::{integer, strip_zeros};

/// The maximum size in bits of a prime that is generated or tested. Neither finishes in a reasonable
/// time for larger ones.
pub const MAX_PRIME_BITS: usize = 1 << 20;

/// The size in bytes from which on OpenSSL doesn't read a number.
const OPENSSL_MAX_BYTES: usize = 1 << 26;

/// The maximum number of additional rounds of the Miller-Rabin test.
const MAX_CHECKS: u32 = 64;

/// The reason for which there is no prime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrimeError {
    /// There are no primes with this size.
    TooSmall,
    /// The number is larger than [`MAX_PRIME_BITS`].
    TooLarge,
    /// `add` is zero.
    DivisionByZero,
    /// No prime with this size fits `add` and `rem`.
    Impossible,
}

/// Whether the number with the big-endian `bytes` is prime, by the Baillie-PSW test, of which no wrong
/// result is known, and by `checks` additional rounds of the Miller-Rabin test with random bases, of
/// which no more than 64 are run. The time this takes depends on the number.
pub fn check_prime(bytes: &[u8], checks: u32) -> Result<bool, PrimeError> {
    let bytes = strip_zeros(bytes);
    if bytes.len() >= OPENSSL_MAX_BYTES {
        return Err(PrimeError::TooLarge);
    }
    if bytes.last().is_none_or(|last| last % 2 == 0) {
        return Ok(*bytes == [2]);
    }
    if bytes.len() * 8 > MAX_PRIME_BITS {
        return Err(PrimeError::TooLarge);
    }
    let candidate = integer(bytes).expect("the size is limited");
    if !is_prime(Flavor::Any, &candidate) {
        return Ok(false);
    }
    // There is no base other than 1 and -1 modulo 3.
    let Some(odd) = candidate.to_odd().into_option().filter(|_| *bytes != [3]) else {
        return Ok(true);
    };
    let test = MillerRabin::new(odd);
    Ok((0..checks.min(MAX_CHECKS))
        .all(|_| test.test_random_base(&mut PlatformRng).is_probably_prime()))
}

/// The options of [`generate_prime`].
#[derive(Clone, Copy, Debug, Default)]
pub struct PrimeOptions<'a> {
    /// Whether half of the prime, rounded down, has to be prime too.
    pub safe: bool,
    /// The big-endian bytes of the number by which the prime is divided for `rem`.
    pub add: Option<&'a [u8]>,
    /// The big-endian bytes of the remainder of that division. The default is 1, or 3 for a safe
    /// prime. It has no effect without `add`.
    pub rem: Option<&'a [u8]>,
}

/// The big-endian bytes of a random prime with `bits` bits. Its two most significant bits are set if
/// `options` has no `add`.
pub fn generate_prime(bits: u32, options: PrimeOptions<'_>) -> Result<Box<[u8]>, PrimeError> {
    if bits < 2 || (options.add.is_none() && options.safe && bits < 6 && bits != 3) {
        return Err(PrimeError::TooSmall);
    }
    if bits as usize > MAX_PRIME_BITS {
        return Err(PrimeError::TooLarge);
    }
    let flavor = if options.safe {
        Flavor::Safe
    } else {
        Flavor::Any
    };
    let prime = match options.add {
        None => sieve(bits, flavor, SetBits::TwoMsb, |_| true),
        Some(add) => {
            let default = if options.safe { 3 } else { 1 };
            prime_with_remainder(bits, flavor, add, options.rem.unwrap_or(&[default]))?
        }
    };
    Ok(prime.to_be_bytes_trimmed_vartime())
}

/// A random prime with `bits` bits for which `filter` returns true.
pub(super) fn sieve(
    bits: u32,
    flavor: Flavor,
    set_bits: SetBits,
    filter: impl Fn(&BoxedUint) -> bool,
) -> BoxedUint {
    let factory = SmallFactorsSieveFactory::new(flavor, bits, set_bits)
        .expect("the caller checked the number of bits");
    let found = sieve_and_find(&mut PlatformRng, factory, |_, candidate| {
        filter(candidate) && is_prime(flavor, candidate)
    });
    found
        .expect("the integers have any size")
        .expect("the sieve is replaced until a prime is found")
}

/// The odd primes below 2^13, with which [`prime_with_remainder`] rules out candidates.
fn small_primes() -> Vec<u32> {
    const LIMIT: usize = 1 << 13;
    let mut composite = vec![false; LIMIT];
    let mut primes = Vec::new();
    for number in (3..LIMIT).step_by(2) {
        if !composite[number] {
            primes.push(number as u32);
            for multiple in (number * number..LIMIT).step_by(number) {
                composite[multiple] = true;
            }
        }
    }
    primes
}

/// The remainder of `number` divided by `divisor`, which isn't 0.
pub(super) fn small_remainder(number: &BoxedUint, divisor: u32) -> u32 {
    let divisor = NonZero::new(Limb::from(divisor)).expect("the divisor isn't 0");
    number.rem_limb(divisor).0 as u32
}

/// A random prime with `bits` bits whose remainder divided by `add` is that of `rem`.
fn prime_with_remainder(
    bits: u32,
    flavor: Flavor,
    add: &[u8],
    rem: &[u8],
) -> Result<BoxedUint, PrimeError> {
    // One more bit holds the first candidate that is too large.
    let precision = bits + 1;
    let number = |bytes: &[u8]| {
        let number = integer(bytes).ok_or(PrimeError::Impossible)?;
        let precision = precision.max(number.bits_precision());
        Ok(number.resize_unchecked(precision))
    };
    let add = number(add)?;
    let step = add.clone().into_nz().into_option();
    let step = step.ok_or(PrimeError::DivisionByZero)?;
    let rem = number(rem)?.rem_vartime(&step);
    if add.bit_width_vartime() > bits {
        return Err(PrimeError::Impossible);
    }
    let one = BoxedUint::one_with_precision(add.bits_precision());
    let only_candidate = |candidate: BoxedUint| {
        let fits = candidate.bit_width_vartime() == bits
            && candidate.rem_vartime(&step) == rem
            && is_prime(flavor, &candidate);
        fits.then_some(candidate).ok_or(PrimeError::Impossible)
    };
    // The common divisor of `add` and the remainder divides all candidates.
    let divisor = add.gcd_vartime(&rem);
    if divisor > one {
        return only_candidate(divisor);
    }
    // The common divisor of `add` and the remainder minus 1 divides all candidates minus 1.
    if flavor == Flavor::Safe && !bool::from(rem.is_zero()) {
        let divisor = add.gcd_vartime(&rem.wrapping_sub(&one));
        let half = if divisor.bit_vartime(0) {
            divisor
        } else {
            divisor.wrapping_shr_vartime(1)
        };
        if half > one {
            return only_candidate(half.wrapping_shl_vartime(1).wrapping_add(&one));
        }
    }
    let low = one.wrapping_shl_vartime(bits - 1);
    let high = one.wrapping_shl_vartime(bits);
    // The first number from `start` on with the remainder.
    let first_from = |start: &BoxedUint| {
        let number = start
            .wrapping_sub(start.rem_vartime(&step))
            .wrapping_add(&rem);
        if number < *start {
            number.wrapping_add(&add)
        } else {
            number
        }
    };
    let first = first_from(&low);
    if first >= high {
        return Err(PrimeError::Impossible);
    }
    // Small candidates can be one of the small primes, and they are tested quickly anyway.
    let primes = if bits > 32 {
        small_primes()
    } else {
        Vec::new()
    };
    let remainders = |number: &BoxedUint| -> Vec<u32> {
        let remainder = |prime: &u32| small_remainder(number, *prime);
        primes.iter().map(remainder).collect()
    };
    let steps = remainders(&add);
    let random =
        BoxedUint::random_bits_with_precision(&mut PlatformRng, bits - 1, low.bits_precision());
    let mut candidate = first_from(&low.wrapping_add(&random));
    if candidate >= high {
        candidate = first.clone();
    }
    let start = candidate.clone();
    let mut current = remainders(&candidate);
    loop {
        // If a safe prime has the remainder 1, its half is divisible by the small prime.
        let excluded = if flavor == Flavor::Safe { 1 } else { 0 };
        if !current.iter().any(|remainder| *remainder <= excluded) && is_prime(flavor, &candidate) {
            return Ok(candidate);
        }
        candidate.wrapping_add_assign(&add);
        for ((remainder, step), prime) in current.iter_mut().zip(&steps).zip(&primes) {
            *remainder = (*remainder + step) % prime;
        }
        if candidate >= high {
            candidate = first.clone();
            current = remainders(&candidate);
        }
        if candidate == start {
            return Err(PrimeError::Impossible);
        }
    }
}
