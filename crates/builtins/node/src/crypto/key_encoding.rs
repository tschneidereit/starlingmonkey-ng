// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Reading and writing public and private keys as PEM and DER: the structures of PKCS #1, SEC 1,
//! PKCS #8 and `SubjectPublicKeyInfo`, the keys of X.509 certificates, and private keys that are
//! encrypted with a passphrase.
//!
//! PKCS #8 keys are decrypted with PBES2, using PBKDF2 or scrypt and AES or triple DES in CBC mode.
//! PEM files with a `DEK-Info` header are decrypted with the same ciphers. Keys are encrypted with
//! AES, and with PBKDF2 for PKCS #8.

use std::rc::Rc;

use pkcs8::der::asn1::AnyRef;
use pkcs8::der::{Decode, Encode, Header, Reader, SliceReader, Tag, Tagged};
use pkcs8::pkcs5::pbes2::{self, Kdf, Pbkdf2Params, Pbkdf2Prf};
use pkcs8::pkcs5::EncryptionScheme;
use pkcs8::spki::SubjectPublicKeyInfoRef;
use pkcs8::{EncryptedPrivateKeyInfoRef, PrivateKeyInfoRef};
use platform::tls::{Certificate, CertificateDer};
use web_globals::crypto::aes::{Aes, BlockStream, Direction, BLOCK_SIZE};
use web_globals::crypto::asymmetric::{PrivateKey, PublicKey};
use web_globals::crypto::des;
use web_globals::crypto::digest::{hasher, pbkdf2};
use web_globals::crypto::rsa::{RsaPrivateKey, RsaPublicKey};

use super::cipher::CipherType;
use super::keys::AsymmetricKey;
use super::OpensslError;

/// The structure of an encoded key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyEncoding {
    Pkcs1,
    Pkcs8,
    Spki,
    Sec1,
}

/// The reason for which a key can't be read.
pub(super) enum ReadError {
    Openssl(OpensslError),
    /// A public key in DER is malformed.
    Public,
    /// The data of a private key in DER is empty.
    Empty,
    /// A private key in DER is encrypted, and there is no passphrase.
    PassphraseRequired,
}

/// The data isn't a key that is supported.
const UNSUPPORTED: ReadError = ReadError::Openssl(OpensslError {
    number: "1E08010C",
    library: "DECODER routines",
    reason: "unsupported",
    code: "ERR_OSSL_UNSUPPORTED",
});
const WRONG_TAG: ReadError = ReadError::Openssl(WRONG_TAG_ERROR);
const WRONG_TAG_ERROR: OpensslError = OpensslError {
    number: "068000A8",
    library: "asn1 encoding routines",
    reason: "wrong tag",
    code: "ERR_OSSL_ASN1_WRONG_TAG",
};
const NOT_ENOUGH_DATA: ReadError = ReadError::Openssl(OpensslError {
    number: "0680008E",
    library: "asn1 encoding routines",
    reason: "not enough data",
    code: "ERR_OSSL_ASN1_NOT_ENOUGH_DATA",
});
const BAD_DECRYPT: ReadError = ReadError::Openssl(OpensslError {
    number: "1C800064",
    library: "Provider routines",
    reason: "bad decrypt",
    code: "ERR_OSSL_BAD_DECRYPT",
});
/// The initialization vector of a `DEK-Info` header is too short or isn't in hex.
const BAD_IV: ReadError = ReadError::Openssl(OpensslError {
    number: "04800067",
    library: "PEM routines",
    reason: "bad iv chars",
    code: "ERR_OSSL_PEM_BAD_IV_CHARS",
});
/// A private key in PEM is encrypted, and there is no passphrase or it is too long.
const NO_PASSPHRASE: ReadError = ReadError::Openssl(OpensslError {
    number: "07880109",
    library: "common libcrypto routines",
    reason: "interrupted or cancelled",
    code: "ERR_OSSL_CRYPTO_INTERRUPTED_OR_CANCELLED",
});

/// The maximum size of a passphrase in bytes, which is OpenSSL's limit.
const MAX_PASSPHRASE_SIZE: usize = 1024;

/// The number of iterations of PBKDF2 for a key that is encrypted, which is OpenSSL's default.
const PBKDF2_ITERATIONS: u32 = 2048;

/// A block of a PEM file.
struct PemBlock<'a> {
    label: &'a str,
    /// The value of the `DEK-Info` header, which an encrypted block has.
    encryption: Option<&'a str>,
    data: Vec<u8>,
}

/// The blocks of the PEM file `text` whose data is valid and not empty. Other lines between the
/// blocks are ignored.
fn pem_blocks(text: &[u8]) -> Vec<PemBlock<'_>> {
    let text = match std::str::from_utf8(text) {
        Ok(text) => text,
        Err(error) => {
            // The text after the first invalid byte is ignored.
            std::str::from_utf8(&text[..error.valid_up_to()]).unwrap_or_default()
        }
    };
    let mut blocks = Vec::new();
    let mut lines = text.lines().map(str::trim_end);
    while let Some(line) = lines.next() {
        let label = line
            .strip_prefix("-----BEGIN ")
            .and_then(|rest| rest.strip_suffix("-----"));
        let Some(label) = label else { continue };
        let mut encryption = None;
        let mut base64 = String::new();
        let mut complete = false;
        for line in lines.by_ref() {
            if let Some(rest) = line.strip_prefix("-----END ") {
                complete = rest.strip_suffix("-----") == Some(label);
                break;
            }
            match line.split_once(':') {
                Some(("DEK-Info", value)) => encryption = Some(value.trim()),
                Some(_) => {}
                None => base64.push_str(line),
            }
        }
        let data = web_globals::base64::forgiving_base64_decode(&base64).unwrap_or_default();
        if complete && !data.is_empty() {
            blocks.push(PemBlock {
                label,
                encryption,
                data,
            });
        }
    }
    blocks
}

/// The PEM block with `label`, the lines `headers` and the data `der`.
fn pem(label: &str, headers: &str, der: &[u8]) -> Option<String> {
    let base64 = web_globals::base64::encode(der, false)?;
    let mut text = format!("-----BEGIN {label}-----\n{headers}");
    let mut rest = base64.as_str();
    while !rest.is_empty() {
        let (line, next) = rest.split_at(rest.len().min(64));
        text.push_str(line);
        text.push('\n');
        rest = next;
    }
    text.push_str(&format!("-----END {label}-----\n"));
    Some(text)
}

/// The label of the PEM block of a key with the structure `encoding`.
fn label(encoding: KeyEncoding, private: bool) -> &'static str {
    match encoding {
        KeyEncoding::Pkcs1 if private => "RSA PRIVATE KEY",
        KeyEncoding::Pkcs1 => "RSA PUBLIC KEY",
        KeyEncoding::Sec1 => "EC PRIVATE KEY",
        KeyEncoding::Pkcs8 => "PRIVATE KEY",
        KeyEncoding::Spki => "PUBLIC KEY",
    }
}

/// The first DER value in `data`. The bytes after it are ignored.
fn first_value(data: &[u8]) -> Option<&[u8]> {
    SliceReader::new(data).ok()?.tlv_bytes().ok()
}

/// The contents of the DER sequence `der`.
fn sequence_contents(der: &[u8]) -> Option<&[u8]> {
    let value = AnyRef::from_der(der).ok()?;
    (value.tag() == Tag::Sequence).then_some(value.value())
}

/// The labels of the PEM blocks with a certificate. OpenSSL adds data after the certificate in a
/// trusted one.
const CERTIFICATE_LABELS: [&str; 3] = ["CERTIFICATE", "X509 CERTIFICATE", "TRUSTED CERTIFICATE"];

/// The first certificate in `data`, a PEM file or the DER encoding of a certificate, which can have
/// other data after it.
pub(super) fn read_certificate(data: &[u8]) -> Result<CertificateDer<'static>, OpensslError> {
    let parse = |der: &[u8]| {
        let der = CertificateDer::from(first_value(der)?.to_vec());
        Certificate::parse(&der).is_ok().then_some(der)
    };
    let blocks = pem_blocks(data);
    let mut blocks = blocks.iter();
    if let Some(block) = blocks.find(|block| CERTIFICATE_LABELS.contains(&block.label)) {
        return parse(&block.data).ok_or(WRONG_TAG_ERROR);
    }
    let begins = |label: &&str| {
        let line = format!("-----BEGIN {label}-----");
        memchr::memmem::find(data, line.as_bytes()).is_some()
    };
    parse(data).ok_or_else(|| {
        if CERTIFICATE_LABELS.iter().any(begins) {
            OpensslError {
                number: "04800066",
                library: "PEM routines",
                reason: "bad end line",
                code: "ERR_OSSL_PEM_BAD_END_LINE",
            }
        } else {
            OpensslError {
                number: "0480006C",
                library: "PEM routines",
                reason: "no start line",
                code: "ERR_OSSL_PEM_NO_START_LINE",
            }
        }
    })
}

/// The certificate `der` in PEM format, or `None` if it can't be allocated.
pub(super) fn certificate_pem(der: &[u8]) -> Option<String> {
    pem("CERTIFICATE", "", der)
}

fn public_key(key: PublicKey) -> AsymmetricKey {
    AsymmetricKey::Public(Rc::new(key))
}

fn private_key(key: PrivateKey) -> AsymmetricKey {
    AsymmetricKey::Private(Rc::new(key))
}

fn rsa_public_key(der: &[u8]) -> Option<AsymmetricKey> {
    let key = RsaPublicKey::from_pkcs1(der)?;
    Some(public_key(PublicKey::Rsa(key)))
}

fn rsa_private_key(der: &[u8]) -> Option<AsymmetricKey> {
    let key = RsaPrivateKey::from_pkcs1(der)?;
    Some(private_key(PrivateKey::Rsa(Box::new(key))))
}

/// The key of the `SubjectPublicKeyInfo` structure `der`.
fn spki_key(der: &[u8]) -> Result<AsymmetricKey, ReadError> {
    if let Some(key) = PublicKey::from_spki(der) {
        return Ok(public_key(key));
    }
    // A well-formed structure has a key that isn't supported.
    Err(match SubjectPublicKeyInfoRef::from_der(der) {
        Ok(_) => UNSUPPORTED,
        Err(_) => WRONG_TAG,
    })
}

/// The first public or private key in the PEM file `text`. A public key is preferred to a private
/// key, and a public key to the key of a certificate.
pub(super) fn read_pem(text: &[u8], passphrase: Option<&[u8]>) -> Result<AsymmetricKey, ReadError> {
    let blocks = pem_blocks(text);
    let find = |labels: &[&str]| blocks.iter().find(|block| labels.contains(&block.label));
    if let Some(block) = find(&["PUBLIC KEY"]) {
        return spki_key(&block.data);
    }
    if let Some(block) = find(&["RSA PUBLIC KEY"]) {
        return rsa_public_key(&block.data).ok_or(WRONG_TAG);
    }
    if let Some(block) = find(&CERTIFICATE_LABELS[..2]) {
        let certificate = first_value(&block.data).ok_or(WRONG_TAG)?;
        let certificate = Certificate::parse(&CertificateDer::from(certificate));
        return spki_key(certificate.map_err(|_| WRONG_TAG)?.public_key_der());
    }
    read_private_block(&blocks, passphrase)
}

/// The first private key in the PEM file `text`, whose structure doesn't have to be the one of its
/// label.
pub(super) fn read_private_pem(
    text: &[u8],
    passphrase: Option<&[u8]>,
) -> Result<AsymmetricKey, ReadError> {
    read_private_block(&pem_blocks(text), passphrase)
}

fn read_private_block(
    blocks: &[PemBlock<'_>],
    passphrase: Option<&[u8]>,
) -> Result<AsymmetricKey, ReadError> {
    let labels = [
        "PRIVATE KEY",
        "RSA PRIVATE KEY",
        "EC PRIVATE KEY",
        "ENCRYPTED PRIVATE KEY",
    ];
    let block = blocks
        .iter()
        .find(|block| labels.contains(&block.label))
        .ok_or(UNSUPPORTED)?;
    let passphrase = passphrase
        .filter(|passphrase| passphrase.len() <= MAX_PASSPHRASE_SIZE)
        .ok_or(NO_PASSPHRASE);
    if block.label == "ENCRYPTED PRIVATE KEY" {
        sequence_contents(&block.data).ok_or(UNSUPPORTED)?;
        let passphrase = passphrase?;
        let info = EncryptedPrivateKeyInfoRef::from_der(&block.data).map_err(|_| UNSUPPORTED)?;
        return decrypt_pkcs8(&info, passphrase);
    }
    let decrypted;
    let der = match block.encryption {
        Some(encryption) => {
            decrypted = decrypt_pem(encryption, &block.data, passphrase)?;
            &decrypted
        }
        None => &block.data,
    };
    any_private_key(der)
}

/// The private key `der`, which has one of the structures of an unencrypted private key.
fn any_private_key(der: &[u8]) -> Result<AsymmetricKey, ReadError> {
    let key = rsa_private_key(der)
        .or_else(|| PrivateKey::from_sec1(der).map(private_key))
        .or_else(|| PrivateKey::from_pkcs8(der).map(private_key));
    key.ok_or(UNSUPPORTED)
}

/// The public key `der` with the structure `encoding`, which is `Pkcs1` or `Spki`.
fn read_public_der(encoding: KeyEncoding, der: &[u8]) -> Result<AsymmetricKey, ReadError> {
    let der = first_value(der).ok_or(ReadError::Public)?;
    if encoding == KeyEncoding::Pkcs1 {
        return rsa_public_key(der).ok_or(ReadError::Public);
    }
    spki_key(der).map_err(|_| ReadError::Public)
}

/// The public or private key `der` with the structure `encoding`.
pub(super) fn read_der(
    encoding: KeyEncoding,
    der: &[u8],
    passphrase: Option<&[u8]>,
) -> Result<AsymmetricKey, ReadError> {
    // The structures of private keys start with the version 0 or 1.
    let has_version = || {
        let header = Header::peek(&SliceReader::new(der).ok()?).ok()?;
        let start = usize::try_from(header.encoded_len().ok()?).ok()?;
        Some(matches!(der.get(start..start + 3)?, [2, 1, 0 | 1]))
    };
    let public = match encoding {
        KeyEncoding::Pkcs1 => has_version() != Some(true),
        KeyEncoding::Spki => true,
        KeyEncoding::Pkcs8 | KeyEncoding::Sec1 => false,
    };
    if public {
        read_public_der(encoding, der)
    } else {
        read_private_der(encoding, der, passphrase)
    }
}

/// The private key `der` with the structure `encoding`. `Pkcs1` and `Sec1` stand for each structure
/// of a private key.
pub(super) fn read_private_der(
    encoding: KeyEncoding,
    der: &[u8],
    passphrase: Option<&[u8]>,
) -> Result<AsymmetricKey, ReadError> {
    if der.is_empty() {
        return Err(ReadError::Empty);
    }
    let der = first_value(der).ok_or(NOT_ENOUGH_DATA)?;
    if encoding != KeyEncoding::Pkcs8 {
        return any_private_key(der);
    }
    if let Ok(info) = EncryptedPrivateKeyInfoRef::from_der(der) {
        return decrypt_pkcs8(&info, passphrase.ok_or(ReadError::PassphraseRequired)?);
    }
    match PrivateKey::from_pkcs8(der) {
        Some(key) => Ok(private_key(key)),
        None if PrivateKeyInfoRef::from_der(der).is_ok() => Err(UNSUPPORTED),
        None => Err(WRONG_TAG),
    }
}

/// Encrypt or decrypt `data` with AES in CBC mode and the padding of PKCS #7. Returns `None` if the
/// padding is invalid.
fn cbc(direction: Direction, key: &[u8], iv: &[u8; BLOCK_SIZE], data: &[u8]) -> Option<Vec<u8>> {
    let mut stream = BlockStream::cbc(Aes::new(key)?, direction, iv);
    let mut output = stream.update(data)?;
    output.extend_from_slice(&stream.finish().ok()?);
    Some(output)
}

/// Decrypt `data` in CBC mode, with triple DES if `iv` has the size of its blocks and with AES
/// otherwise.
fn decrypt_cbc(key: &[u8], iv: &[u8], data: &[u8]) -> Result<Vec<u8>, ReadError> {
    let decrypted = match iv.try_into() {
        Ok(iv) => cbc(Direction::Decrypt, key, iv, data),
        Err(_) => des::decrypt_cbc(key, iv, data.to_vec()),
    };
    decrypted.ok_or(BAD_DECRYPT)
}

/// The key of the PKCS #8 `EncryptedPrivateKeyInfo` structure `info`.
fn decrypt_pkcs8(
    info: &EncryptedPrivateKeyInfoRef<'_>,
    passphrase: &[u8],
) -> Result<AsymmetricKey, ReadError> {
    let EncryptionScheme::Pbes2(parameters) = &info.encryption_algorithm else {
        return Err(UNSUPPORTED);
    };
    let (key_size, iv): (_, &[u8]) = match &parameters.encryption {
        pbes2::EncryptionScheme::Aes128Cbc { iv } => (16, iv),
        pbes2::EncryptionScheme::Aes192Cbc { iv } => (24, iv),
        pbes2::EncryptionScheme::Aes256Cbc { iv } => (32, iv),
        pbes2::EncryptionScheme::DesEde3Cbc { iv } => (des::KEY_SIZE, iv),
        _ => return Err(UNSUPPORTED),
    };
    let mut key = vec![0; key_size];
    match &parameters.kdf {
        Kdf::Pbkdf2(params) => {
            let digest = match params.prf {
                Pbkdf2Prf::HmacWithSha1 => "sha1",
                Pbkdf2Prf::HmacWithSha224 => "sha224",
                Pbkdf2Prf::HmacWithSha256 => "sha256",
                Pbkdf2Prf::HmacWithSha384 => "sha384",
                Pbkdf2Prf::HmacWithSha512 => "sha512",
                _ => return Err(UNSUPPORTED),
            };
            let salt = params.salt.as_bytes();
            pbkdf2(digest, passphrase, salt, params.iteration_count, &mut key)
                .ok_or(UNSUPPORTED)?;
        }
        Kdf::Scrypt(params) => {
            let scrypt = super::ScryptParams {
                cost: params.cost_parameter,
                block_size: params.block_size.into(),
                parallelization: params.parallelization.into(),
                ..Default::default()
            };
            let salt = params.salt.as_bytes();
            key = super::scrypt_bytes(passphrase, salt, &scrypt, key_size)
                .map_err(|_| UNSUPPORTED)?;
        }
        _ => return Err(UNSUPPORTED),
    }
    let data = info.encrypted_data.as_bytes();
    let der = decrypt_cbc(&key, iv, data)?;
    let key = PrivateKey::from_pkcs8(&der);
    key.map(private_key).ok_or(UNSUPPORTED)
}

/// The key that OpenSSL's `EVP_BytesToKey` derives from `passphrase` and the first 8 bytes of `iv`
/// with one iteration of MD5, for encrypted PEM files with headers.
fn pem_encryption_key(passphrase: &[u8], iv: &[u8], key_size: usize) -> Vec<u8> {
    let mut key = Vec::new();
    let mut block = Vec::new();
    while key.len() < key_size {
        let mut md5 = hasher("md5").expect("MD5 is supported");
        md5.update(&block);
        md5.update(passphrase);
        md5.update(&iv[..8]);
        block = md5.finalize().into_vec();
        key.extend_from_slice(&block);
    }
    key.truncate(key_size);
    key
}

/// Decrypt the `data` of a PEM block. `encryption` is the value of its `DEK-Info` header, the name
/// of a cipher and the initialization vector in hex, whose excess digits are ignored. An invalid
/// header is reported before a missing passphrase.
fn decrypt_pem(
    encryption: &str,
    data: &[u8],
    passphrase: Result<&[u8], ReadError>,
) -> Result<Vec<u8>, ReadError> {
    let (name, iv) = encryption.split_once(',').ok_or(UNSUPPORTED)?;
    let (key_size, block_size) = if name.eq_ignore_ascii_case("DES-EDE3-CBC") {
        (des::KEY_SIZE, des::BLOCK_SIZE)
    } else {
        let cipher = CipherType::from_name(name).and_then(CipherType::cbc_key_size);
        (cipher.ok_or(UNSUPPORTED)?, BLOCK_SIZE)
    };
    let iv = iv.trim().get(..2 * block_size);
    let iv = iv
        .and_then(|iv| u128::from_str_radix(iv, 16).ok())
        .ok_or(BAD_IV)?
        .to_be_bytes();
    let iv = &iv[iv.len() - block_size..];
    let key = pem_encryption_key(passphrase?, iv, key_size);
    decrypt_cbc(&key, iv, data)
}

/// The cipher and the passphrase with which a private key is encrypted.
pub(super) struct KeyEncryption<'a> {
    pub cipher: CipherType,
    pub passphrase: &'a [u8],
}

/// The reason for which a key can't be written.
pub(super) enum WriteError {
    /// The key can't be encrypted with the cipher.
    Cipher(OpensslError),
    OutOfMemory,
}

/// An encoded key.
pub(super) enum EncodedKey {
    Pem(String),
    Der(Vec<u8>),
}

/// The encoding of `key` with the structure `encoding`, which must be one for the type of the key.
/// Only a private key can be encrypted, and it can't be encrypted as DER other than PKCS #8.
pub(super) fn write_key(
    key: &AsymmetricKey,
    encoding: KeyEncoding,
    as_pem: bool,
    encryption: Option<KeyEncryption<'_>>,
) -> Result<EncodedKey, WriteError> {
    let private = matches!(key, AsymmetricKey::Private(_));
    let der = match (key, encoding) {
        (AsymmetricKey::Public(key), KeyEncoding::Pkcs1) => match &**key {
            PublicKey::Rsa(key) => key.to_pkcs1(),
            _ => key.to_spki(),
        },
        (AsymmetricKey::Public(key), _) => key.to_spki(),
        (AsymmetricKey::Private(key), KeyEncoding::Pkcs1 | KeyEncoding::Sec1) => match &**key {
            PrivateKey::Rsa(key) => key.to_pkcs1(),
            PrivateKey::Ec(key) => web_globals::crypto::asymmetric::ec_key_info(key, true),
            _ => key.to_pkcs8(),
        },
        (AsymmetricKey::Private(key), _) => key.to_pkcs8(),
    };
    let mut iv = [0; BLOCK_SIZE];
    let to_pem = |label: &str, headers: &str, der: &[u8]| {
        let text = pem(label, headers, der).ok_or(WriteError::OutOfMemory)?;
        Ok(EncodedKey::Pem(text))
    };
    match encryption {
        None if as_pem => to_pem(label(encoding, private), "", &der),
        None => Ok(EncodedKey::Der(der)),
        Some(encryption) if encoding == KeyEncoding::Pkcs8 => {
            let key_size =
                encryption
                    .cipher
                    .cbc_key_size()
                    .ok_or(WriteError::Cipher(OpensslError {
                        number: "0680006C",
                        library: "asn1 encoding routines",
                        reason: "cipher has no object identifier",
                        code: "ERR_OSSL_ASN1_CIPHER_HAS_NO_OBJECT_IDENTIFIER",
                    }))?;
            platform::random::fill(&mut iv);
            let der = encrypt_pkcs8(&der, key_size, iv, encryption.passphrase);
            if as_pem {
                to_pem("ENCRYPTED PRIVATE KEY", "", &der)
            } else {
                Ok(EncodedKey::Der(der))
            }
        }
        Some(encryption) => {
            let key_size =
                encryption
                    .cipher
                    .cbc_key_size()
                    .ok_or(WriteError::Cipher(OpensslError {
                        number: "04800071",
                        library: "PEM routines",
                        reason: "unsupported cipher",
                        code: "ERR_OSSL_PEM_UNSUPPORTED_CIPHER",
                    }))?;
            platform::random::fill(&mut iv);
            let key = pem_encryption_key(encryption.passphrase, &iv, key_size);
            let data = cbc(Direction::Encrypt, &key, &iv, &der).ok_or(WriteError::OutOfMemory)?;
            let iv: String = iv.iter().map(|byte| format!("{byte:02X}")).collect();
            let headers = format!(
                "Proc-Type: 4,ENCRYPTED\nDEK-Info: AES-{}-CBC,{iv}\n\n",
                key_size * 8
            );
            to_pem(label(encoding, private), &headers, &data)
        }
    }
}

/// The PKCS #8 `EncryptedPrivateKeyInfo` structure of the `PrivateKeyInfo` structure `der`,
/// encrypted with AES in CBC mode and a key that PBKDF2 derives from `passphrase`.
fn encrypt_pkcs8(der: &[u8], key_size: usize, iv: [u8; BLOCK_SIZE], passphrase: &[u8]) -> Vec<u8> {
    let mut salt = [0; 16];
    platform::random::fill(&mut salt);
    let mut key = vec![0; key_size];
    pbkdf2("sha256", passphrase, &salt, PBKDF2_ITERATIONS, &mut key).expect("SHA-256 is supported");
    let data = cbc(Direction::Encrypt, &key, &iv, der).expect("the size of the key is limited");
    let encryption = match key_size {
        16 => pbes2::EncryptionScheme::Aes128Cbc { iv },
        24 => pbes2::EncryptionScheme::Aes192Cbc { iv },
        _ => pbes2::EncryptionScheme::Aes256Cbc { iv },
    };
    let kdf = Pbkdf2Params::hmac_sha256(PBKDF2_ITERATIONS, &salt).expect("the salt is short");
    let info = EncryptedPrivateKeyInfoRef {
        encryption_algorithm: pbes2::Parameters {
            kdf: kdf.into(),
            encryption,
        }
        .into(),
        encrypted_data: pkcs8::der::asn1::OctetStringRef::new(&data)
            .expect("the size of the key is limited"),
    };
    info.to_der().expect("the size of the key is limited")
}
