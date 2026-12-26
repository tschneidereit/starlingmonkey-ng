// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The fields of X.509 certificates, formatted as OpenSSL prints them.
//!
//! [`Certificate::parse`] reads the structure itself, and not with `x509_cert`'s `Certificate`, because
//! that type rejects dates before 1970, attributes that aren't sorted and names that aren't ASCII,
//! which OpenSSL accepts.

use rustls::pki_types::{CertificateDer, UnixTime};
use x509_cert::der::asn1::{AnyRef, BitStringRef, ObjectIdentifier, UintRef};
use x509_cert::der::oid::AssociatedOid;
use x509_cert::der::{Decode, Reader, SliceReader, Tag, TagMode, TagNumber, Tagged};
use x509_cert::ext::pkix::{
    AuthorityKeyIdentifier, BasicConstraints, ExtendedKeyUsage, KeyUsage, NameConstraints,
    SubjectKeyIdentifier,
};
use x509_cert::ext::Extension;

use super::names::{general_names, DistinguishedName, GeneralNameKind, GeneralNameRef, HostFlags};

/// The certificate, or a field of it, isn't valid DER of its type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Malformed;

impl From<x509_cert::der::Error> for Malformed {
    fn from(_: x509_cert::der::Error) -> Self {
        Malformed
    }
}

/// A date of a certificate's validity.
#[derive(Clone, Debug)]
pub struct Date {
    /// The seconds since the start of 1970, which are negative for earlier dates.
    pub timestamp: i64,
    /// The date as OpenSSL's `ASN1_TIME_print` prints it, such as `Sep  3 21:40:37 2022 GMT`.
    pub text: String,
}

/// A parsed certificate.
#[derive(Clone, Debug)]
pub struct Certificate {
    /// The number of the version, which is 0 for version 1.
    version: u8,
    /// The contents of the serial number's `INTEGER`.
    serial_number: Vec<u8>,
    signature_algorithm: ObjectIdentifier,
    /// Whether the signed copy of the signature algorithm is the same.
    signs_algorithm: bool,
    issuer: DistinguishedName,
    not_before: Date,
    not_after: Date,
    subject: DistinguishedName,
    /// The DER encoding of the `SubjectPublicKeyInfo`.
    public_key: Vec<u8>,
    extensions: Vec<Extension>,
}

/// The public key of a certificate.
#[derive(Clone, Debug)]
pub enum PublicKey {
    /// The modulus and the exponent, as big-endian bytes without leading zeros.
    Rsa { modulus: Vec<u8>, exponent: Vec<u8> },
    /// The point, its curve's OpenSSL name and NIST name, if it has one, and the size of the curve in
    /// bits.
    Ec {
        point: Vec<u8>,
        curve: &'static str,
        nist_curve: Option<&'static str>,
        bits: u32,
    },
    /// A key of another type, with its size in bits if it is known.
    Other { bits: Option<u32> },
}

const RSA_ENCRYPTION: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");
const RSASSA_PSS: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.10");
const EC_PUBLIC_KEY: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10045.2.1");
const ED25519: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.101.112");
const ED448: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.101.113");
const DSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.10040.4.1");
const SUBJECT_ALT_NAME: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.5.29.17");
const AUTHORITY_INFO_ACCESS: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.1.1");
const SERVER_AUTH: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.3.1");
const CLIENT_AUTH: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.5.5.7.3.2");

/// The curves with names, with their OpenSSL and NIST names and their sizes in bits.
const CURVES: [(ObjectIdentifier, &str, Option<&str>, u32); 4] = [
    (
        ObjectIdentifier::new_unwrap("1.2.840.10045.3.1.7"),
        "prime256v1",
        Some("P-256"),
        256,
    ),
    (
        ObjectIdentifier::new_unwrap("1.3.132.0.34"),
        "secp384r1",
        Some("P-384"),
        384,
    ),
    (
        ObjectIdentifier::new_unwrap("1.3.132.0.35"),
        "secp521r1",
        Some("P-521"),
        521,
    ),
    (
        ObjectIdentifier::new_unwrap("1.3.132.0.10"),
        "secp256k1",
        None,
        256,
    ),
];

/// The signature algorithms with their OpenSSL names, and the algorithm of the keys that make the
/// signatures, or `None` if OpenSSL doesn't support the signature algorithm in certificates.
const SIGNATURE_ALGORITHMS: [(&str, &str, Option<ObjectIdentifier>); 36] = [
    (
        "1.2.840.113549.1.1.2",
        "md2WithRSAEncryption",
        Some(RSA_ENCRYPTION),
    ),
    (
        "1.2.840.113549.1.1.3",
        "md4WithRSAEncryption",
        Some(RSA_ENCRYPTION),
    ),
    (
        "1.2.840.113549.1.1.4",
        "md5WithRSAEncryption",
        Some(RSA_ENCRYPTION),
    ),
    (
        "1.2.840.113549.1.1.5",
        "sha1WithRSAEncryption",
        Some(RSA_ENCRYPTION),
    ),
    ("1.2.840.113549.1.1.10", "rsassaPss", Some(RSASSA_PSS)),
    (
        "1.2.840.113549.1.1.11",
        "sha256WithRSAEncryption",
        Some(RSA_ENCRYPTION),
    ),
    (
        "1.2.840.113549.1.1.12",
        "sha384WithRSAEncryption",
        Some(RSA_ENCRYPTION),
    ),
    (
        "1.2.840.113549.1.1.13",
        "sha512WithRSAEncryption",
        Some(RSA_ENCRYPTION),
    ),
    (
        "1.2.840.113549.1.1.14",
        "sha224WithRSAEncryption",
        Some(RSA_ENCRYPTION),
    ),
    ("1.2.840.113549.1.1.15", "sha512-224WithRSAEncryption", None),
    ("1.2.840.113549.1.1.16", "sha512-256WithRSAEncryption", None),
    ("1.3.36.3.3.1.2", "ripemd160WithRSA", Some(RSA_ENCRYPTION)),
    (
        "2.16.840.1.101.3.4.3.13",
        "RSA-SHA3-224",
        Some(RSA_ENCRYPTION),
    ),
    (
        "2.16.840.1.101.3.4.3.14",
        "RSA-SHA3-256",
        Some(RSA_ENCRYPTION),
    ),
    (
        "2.16.840.1.101.3.4.3.15",
        "RSA-SHA3-384",
        Some(RSA_ENCRYPTION),
    ),
    (
        "2.16.840.1.101.3.4.3.16",
        "RSA-SHA3-512",
        Some(RSA_ENCRYPTION),
    ),
    ("1.2.840.10045.4.1", "ecdsa-with-SHA1", Some(EC_PUBLIC_KEY)),
    (
        "1.2.840.10045.4.3.1",
        "ecdsa-with-SHA224",
        Some(EC_PUBLIC_KEY),
    ),
    (
        "1.2.840.10045.4.3.2",
        "ecdsa-with-SHA256",
        Some(EC_PUBLIC_KEY),
    ),
    (
        "1.2.840.10045.4.3.3",
        "ecdsa-with-SHA384",
        Some(EC_PUBLIC_KEY),
    ),
    (
        "1.2.840.10045.4.3.4",
        "ecdsa-with-SHA512",
        Some(EC_PUBLIC_KEY),
    ),
    (
        "2.16.840.1.101.3.4.3.9",
        "ecdsa_with_SHA3-224",
        Some(EC_PUBLIC_KEY),
    ),
    (
        "2.16.840.1.101.3.4.3.10",
        "ecdsa_with_SHA3-256",
        Some(EC_PUBLIC_KEY),
    ),
    (
        "2.16.840.1.101.3.4.3.11",
        "ecdsa_with_SHA3-384",
        Some(EC_PUBLIC_KEY),
    ),
    (
        "2.16.840.1.101.3.4.3.12",
        "ecdsa_with_SHA3-512",
        Some(EC_PUBLIC_KEY),
    ),
    ("1.2.840.10040.4.3", "dsaWithSHA1", Some(DSA)),
    ("2.16.840.1.101.3.4.3.1", "dsa_with_SHA224", Some(DSA)),
    ("2.16.840.1.101.3.4.3.2", "dsa_with_SHA256", Some(DSA)),
    ("2.16.840.1.101.3.4.3.3", "dsa_with_SHA384", Some(DSA)),
    ("2.16.840.1.101.3.4.3.4", "dsa_with_SHA512", Some(DSA)),
    ("1.3.14.3.2.29", "sha1WithRSA", Some(RSA_ENCRYPTION)),
    ("1.3.101.112", "ED25519", Some(ED25519)),
    ("1.3.101.113", "ED448", Some(ED448)),
    ("2.16.840.1.101.3.4.3.17", "ML-DSA-44", None),
    ("2.16.840.1.101.3.4.3.18", "ML-DSA-65", None),
    ("2.16.840.1.101.3.4.3.19", "ML-DSA-87", None),
];

/// The modulus and the exponent of `key`, an RSA public key as PKCS #1 encodes it.
fn rsa_public_key(key: &[u8]) -> Result<PublicKey, Malformed> {
    let mut reader = SliceReader::new(key)?;
    let (modulus, exponent) = reader.sequence(|reader| {
        let modulus = UintRef::decode(reader)?;
        let exponent = UintRef::decode(reader)?;
        Ok::<_, x509_cert::der::Error>((modulus, exponent))
    })?;
    Ok(PublicKey::Rsa {
        modulus: modulus.as_bytes().to_vec(),
        exponent: exponent.as_bytes().to_vec(),
    })
}

/// A field with the tag `[number]` around its value, whose bytes it returns, or `None` if the next
/// field has another tag.
fn explicit_field<'a>(
    reader: &mut SliceReader<'a>,
    number: u32,
) -> Result<Option<AnyRef<'a>>, x509_cert::der::Error> {
    let tag = Tag::ContextSpecific {
        constructed: true,
        number: TagNumber(number),
    };
    if reader.is_finished() || Tag::peek(reader)? != tag {
        return Ok(None);
    }
    AnyRef::from_der(AnyRef::decode(reader)?.value()).map(Some)
}

impl Certificate {
    pub fn parse(der: &CertificateDer<'_>) -> Result<Self, Malformed> {
        let parts = signed_parts(der)?;
        let mut reader = SliceReader::new(parts.signed)?;
        reader.sequence(|fields| {
            let version = match explicit_field(fields, 0)? {
                Some(version) => version.decode_as::<u8>()?,
                None => 0,
            };
            let serial_number = AnyRef::decode(fields)?;
            serial_number.tag().assert_eq(Tag::Integer)?;
            let signed_algorithm = AnyRef::decode(fields)?;
            let issuer = DistinguishedName::parse(fields.tlv_bytes()?)?;
            let (not_before, not_after) = fields.sequence(|validity| {
                let dates = (AnyRef::decode(validity)?, AnyRef::decode(validity)?);
                Ok::<_, x509_cert::der::Error>(dates)
            })?;
            let subject = DistinguishedName::parse(fields.tlv_bytes()?)?;
            let public_key = fields.tlv_bytes()?.to_vec();
            for number in [1, 2] {
                fields
                    .context_specific::<BitStringRef<'_>>(TagNumber(number), TagMode::Implicit)?;
            }
            let extensions = match explicit_field(fields, 3)? {
                Some(extensions) => extensions.decode_as()?,
                None => Vec::new(),
            };
            Ok(Certificate {
                version,
                serial_number: serial_number.value().to_vec(),
                signature_algorithm: algorithm_identifier(parts.algorithm)?.0,
                signs_algorithm: signed_algorithm.value() == parts.algorithm,
                issuer,
                not_before: parse_date(not_before)?,
                not_after: parse_date(not_after)?,
                subject,
                public_key,
                extensions,
            })
        })
    }

    /// The DER encoding of the subject.
    pub(super) fn subject_der(&self) -> Vec<u8> {
        self.subject.der().to_vec()
    }

    /// The DER encoding of the issuer.
    pub(super) fn issuer_der(&self) -> Vec<u8> {
        self.issuer.der().to_vec()
    }

    /// Whether the subject and the issuer are the same.
    pub fn self_issued(&self) -> bool {
        self.subject == self.issuer
    }

    /// Whether this is an X.509 version 1 certificate, which has no extensions.
    pub(super) fn is_version_1(&self) -> bool {
        self.version == 0 && self.extensions.is_empty()
    }

    /// Whether this certificate, which the application trusts, can issue any certificate: it is one
    /// of version 1, or its basic constraints and key usage allow issuing, and it doesn't constrain
    /// the names or the length of the path.
    pub(super) fn issues_without_constraints(&self) -> bool {
        if self.is_version_1() {
            return true;
        }
        self.is_ca() && !self.constrains_names()
    }

    /// Whether the certificate has name constraints, or ones that can't be parsed.
    pub(super) fn constrains_names(&self) -> bool {
        !matches!(self.extension::<NameConstraints>(), Ok(None))
    }

    /// Whether the certificate has no alternative DNS name, and a common name that OpenSSL reads as
    /// a host name: one with a dot and without spaces.
    pub(super) fn common_name_is_host_name(&self) -> bool {
        let has_dns_name = self
            .readable_alt_names()
            .iter()
            .any(|name| name.kind == GeneralNameKind::Dns);
        !has_dns_name
            && self
                .subject()
                .iter()
                .any(|(key, value)| key == "CN" && value.contains('.') && !value.contains(' '))
    }

    /// The DER encoding of the `SubjectPublicKeyInfo`.
    pub fn public_key_der(&self) -> &[u8] {
        &self.public_key
    }

    /// OpenSSL's code and description for a certificate that isn't valid yet or has expired at
    /// `now`.
    pub(super) fn validity_error(&self, now: UnixTime) -> Option<(&'static str, &'static str)> {
        let now = now.as_secs() as i64;
        if now < self.not_before.timestamp {
            Some(("CERT_NOT_YET_VALID", "certificate is not yet valid"))
        } else if now > self.not_after.timestamp {
            Some(("CERT_HAS_EXPIRED", "certificate has expired"))
        } else {
            None
        }
    }

    /// The contents of the extension `id`, or `None` if the certificate doesn't have it. Fails if the
    /// certificate has several.
    fn extension_value(&self, id: ObjectIdentifier) -> Result<Option<&[u8]>, Malformed> {
        let mut extensions = self.extensions.iter().filter(|other| other.extn_id == id);
        match (extensions.next(), extensions.next()) {
            (_, Some(_)) => Err(Malformed),
            (extension, None) => Ok(extension.map(|extension| extension.extn_value.as_bytes())),
        }
    }

    /// The value of the extension of type `T`, if the certificate has it.
    fn extension<'a, T>(&'a self) -> Result<Option<T>, Malformed>
    where
        T: Decode<'a, Error = x509_cert::der::Error> + AssociatedOid,
    {
        let value = self.extension_value(T::OID)?;
        Ok(value.map(T::from_der).transpose()?)
    }

    /// Whether the extensions that OpenSSL parses before checking a certificate are well-formed. A
    /// certificate with a malformed extension can't issue others.
    fn has_valid_extensions(&self) -> bool {
        let empty_usage =
            matches!(self.extension::<KeyUsage>(), Ok(Some(usage)) if usage.0.is_empty());
        !empty_usage
            && self.extension::<BasicConstraints>().is_ok()
            && self.extension::<KeyUsage>().is_ok()
            && self.extension::<ExtendedKeyUsage>().is_ok()
            && self.extension::<SubjectKeyIdentifier>().is_ok()
            && self.extension::<AuthorityKeyIdentifier>().is_ok()
            && self.extension::<NameConstraints>().is_ok()
            && self.has_valid_alt_names()
    }

    /// Whether the key usage, if the certificate has one, includes signing certificates.
    fn allows_signing_certificates(&self) -> bool {
        match self.extension::<KeyUsage>() {
            Ok(Some(usage)) => usage.key_cert_sign(),
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// Whether the extended key usage, if the certificate has one, includes the authentication of
    /// a server if `server`, and of a client otherwise.
    pub(super) fn allows_usage(&self, server: bool) -> bool {
        let usage = if server { SERVER_AUTH } else { CLIENT_AUTH };
        match self.extension::<ExtendedKeyUsage>() {
            Ok(Some(usages)) => usages.0.contains(&usage),
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// The object identifiers of the extended key usages, if the certificate has any.
    pub fn extended_key_usage(&self) -> Option<Vec<String>> {
        let usages = self.extension::<ExtendedKeyUsage>().ok()??;
        Some(usages.0.iter().map(ToString::to_string).collect())
    }

    /// Whether the basic constraints and the key usage make this a CA certificate.
    pub fn is_ca(&self) -> bool {
        let constraints = self.extension::<BasicConstraints>();
        matches!(constraints, Ok(Some(constraints)) if constraints.ca)
            && self.allows_signing_certificates()
            && self.has_valid_extensions()
    }

    /// The names of the subject's attributes with their values, in order.
    pub fn subject(&self) -> Vec<(String, String)> {
        self.subject.attributes()
    }

    /// The names of the issuer's attributes with their values, in order.
    pub fn issuer(&self) -> Vec<(String, String)> {
        self.issuer.attributes()
    }

    /// The subject as OpenSSL prints it on several lines, with characters escaped as RFC 2253
    /// describes.
    pub fn subject_text(&self) -> String {
        self.subject.lines()
    }

    /// The issuer as [`Self::subject_text`] formats the subject.
    pub fn issuer_text(&self) -> String {
        self.issuer.lines()
    }

    /// The serial number in uppercase hexadecimal digits, after a `-` if it is negative.
    pub fn serial_number(&self) -> String {
        let negative = self.serial_number.first().is_some_and(|byte| *byte >= 0x80);
        let mut magnitude = self.serial_number.clone();
        if negative {
            // The magnitude is the two's complement.
            let mut carry = true;
            for byte in magnitude.iter_mut().rev() {
                (*byte, carry) = (!*byte).overflowing_add(u8::from(carry));
            }
        }
        let zeros = magnitude.iter().take_while(|byte| **byte == 0).count();
        let digits = hex_upper(&magnitude[zeros..]);
        match (digits.as_str(), negative) {
            ("", _) => "0".to_string(),
            (digits, true) => format!("-{digits}"),
            (digits, false) => digits.to_string(),
        }
    }

    /// The first date at which the certificate is valid.
    pub fn not_before(&self) -> &Date {
        &self.not_before
    }

    /// The last date at which the certificate is valid.
    pub fn not_after(&self) -> &Date {
        &self.not_after
    }

    fn subject_alt_names(&self) -> Result<Option<Vec<GeneralNameRef<'_>>>, Malformed> {
        let names = self.extension_value(SUBJECT_ALT_NAME)?;
        Ok(names.map(general_names).transpose()?)
    }

    /// Whether the certificate has no subject alternative names, or one extension with them that is
    /// well-formed.
    pub(super) fn has_valid_alt_names(&self) -> bool {
        self.subject_alt_names().is_ok()
    }

    /// The subject alternative names. There are none if the extension is malformed.
    fn readable_alt_names(&self) -> Vec<GeneralNameRef<'_>> {
        let names = self.subject_alt_names();
        names.ok().flatten().unwrap_or_default()
    }

    /// The subject alternative names as OpenSSL prints them, such as
    /// `DNS:localhost, IP Address:127.0.0.1`. A value that could be confused with the names around
    /// it is a JSON string literal, as in Node.js. Returns `None` if there is no such extension or if
    /// it is malformed.
    pub fn subject_alt_name(&self) -> Option<String> {
        // Of several extensions, only the first is shown, and none is used to check a name.
        let mut extensions = self.extensions.iter();
        let extension = extensions.find(|extension| extension.extn_id == SUBJECT_ALT_NAME)?;
        let names = general_names(extension.extn_value.as_bytes()).ok()?;
        let names: Vec<String> = names.iter().map(ToString::to_string).collect();
        Some(names.join(", "))
    }

    /// The access methods of the authority information with their locations, in order, such as `OCSP`
    /// with a URL.
    pub fn info_access(&self) -> Option<Vec<(String, GeneralNameRef<'_>)>> {
        let value = self.extension_value(AUTHORITY_INFO_ACCESS).ok()??;
        let entries = Vec::<AnyRef<'_>>::from_der(value).ok()?;
        let entries = entries.into_iter().map(|description| {
            description.sequence(|reader| {
                let method: ObjectIdentifier = reader.decode()?;
                let method = method.to_string();
                let method = match method.as_str() {
                    "1.3.6.1.5.5.7.48.1" => "OCSP".to_string(),
                    "1.3.6.1.5.5.7.48.2" => "CA Issuers".to_string(),
                    "1.3.6.1.5.5.7.48.3" => "AD Time Stamping".to_string(),
                    "1.3.6.1.5.5.7.48.4" => "ad dvcs".to_string(),
                    "1.3.6.1.5.5.7.48.5" => "CA Repository".to_string(),
                    "1.3.6.1.5.5.7.48.10" => "RPKI Manifest".to_string(),
                    "1.3.6.1.5.5.7.48.11" => "Signed Object".to_string(),
                    "1.3.6.1.5.5.7.48.13" => "RPKI Notify".to_string(),
                    _ => method,
                };
                Ok::<_, x509_cert::der::Error>((method, GeneralNameRef::decode(reader)?))
            })
        });
        entries.collect::<Result<_, _>>().ok()
    }

    /// The object identifier of the signature algorithm.
    pub fn signature_algorithm_id(&self) -> String {
        self.signature_algorithm.to_string()
    }

    /// Whether the signed copy of the signature algorithm is the same as the one next to the signature,
    /// without which the signature isn't valid.
    pub fn signs_algorithm(&self) -> bool {
        self.signs_algorithm
    }

    fn known_signature_algorithm(&self) -> Option<(&'static str, Option<ObjectIdentifier>)> {
        let id = self.signature_algorithm_id();
        SIGNATURE_ALGORITHMS
            .iter()
            .find(|(known, ..)| *known == id)
            .map(|(_, name, key)| (*name, *key))
    }

    /// OpenSSL's name of the signature algorithm, or `None` if it is unknown.
    pub fn signature_algorithm(&self) -> Option<&'static str> {
        self.known_signature_algorithm().map(|(name, _)| name)
    }

    /// Whether `issuer` can have issued this certificate, with the rules of OpenSSL's
    /// `X509_check_issued`: the issuer's name, the authority key identifier and the signature
    /// algorithm match it, and its key usage allows signing certificates. The signature isn't checked.
    pub fn issued_by(&self, issuer: &Certificate) -> bool {
        if !issuer.subject.matches(&self.issuer)
            || !issuer.has_valid_extensions()
            || !self.has_valid_extensions()
            || !issuer.allows_signing_certificates()
        {
            return false;
        }
        if let Some(expected) = self.authority_field(0) {
            let key = issuer.extension::<SubjectKeyIdentifier>();
            if matches!(key, Ok(Some(key)) if key.0.as_bytes() != expected) {
                return false;
            }
        }
        let serial = self.authority_field(2);
        if serial.is_some_and(|serial| serial != issuer.serial_number) {
            return false;
        }
        let name = self.authority_field(1).and_then(first_directory_name);
        if name.is_some_and(|name| !name.matches(&issuer.issuer)) {
            return false;
        }
        let Some((_, Some(key))) = self.known_signature_algorithm() else {
            return false;
        };
        let issuer_key = algorithm_of(&issuer.public_key);
        let is_rsa = matches!(issuer_key, Some(RSA_ENCRYPTION | RSASSA_PSS));
        if is_rsa && !matches!(issuer.public_key(), PublicKey::Rsa { .. }) {
            return false;
        }
        issuer_key == Some(key) || (issuer_key == Some(RSA_ENCRYPTION) && key == RSASSA_PSS)
    }

    /// The contents of the field with the tag `[number]` in the authority key identifier: 0 is the
    /// identifier of the key, 1 the issuer of the issuer's certificate, and 2 its serial number.
    fn authority_field(&self, number: u32) -> Option<&[u8]> {
        let value = self.extension_value(AuthorityKeyIdentifier::OID).ok()??;
        let fields = Vec::<AnyRef<'_>>::from_der(value).ok()?;
        let field = fields.iter().find(|field| {
            matches!(field.tag(), Tag::ContextSpecific { number: tag, .. } if tag == TagNumber(number))
        });
        field.map(|field| field.value())
    }

    /// The name of the certificate that matches the host name `host`, with the rules of OpenSSL's
    /// `X509_check_host`: a DNS name or, depending on `flags`, a common name.
    pub fn matching_host(&self, host: &str, flags: HostFlags) -> Option<String> {
        let names = self.readable_alt_names();
        let mut names = names
            .iter()
            .filter(|name| name.kind == GeneralNameKind::Dns)
            .peekable();
        let check_subject = flags.check_subject.unwrap_or(names.peek().is_none());
        let matches = |name: &&[u8]| super::names::host_matches(name, host.as_bytes(), flags);
        if let Some(name) = names.map(|name| name.value).find(matches) {
            return Some(name.iter().map(|&byte| char::from(byte)).collect());
        }
        if !check_subject {
            return None;
        }
        let names = self.subject.values_of("CN");
        names.into_iter().find(|name| matches(&name.as_bytes()))
    }

    /// Whether the certificate is for the email address `address`, with the rules of OpenSSL's
    /// `X509_check_email`: the case of the domain is ignored. `check_subject` is
    /// [`HostFlags::check_subject`].
    pub fn matches_email(&self, address: &str, check_subject: Option<bool>) -> bool {
        let names = self.readable_alt_names();
        let mut names = names.iter().filter_map(GeneralNameRef::email).peekable();
        let check_subject = check_subject.unwrap_or(names.peek().is_none());
        let matches = |name: &[u8]| super::names::email_matches(name, address.as_bytes());
        names.any(matches)
            || (check_subject
                && self
                    .subject
                    .values_of("emailAddress")
                    .iter()
                    .any(|name| matches(name.as_bytes())))
    }

    /// Whether the IP address `address` is one of the subject alternative names.
    pub fn matches_ip(&self, address: std::net::IpAddr) -> bool {
        let (v4, v6);
        let octets: &[u8] = match address {
            std::net::IpAddr::V4(address) => {
                v4 = address.octets();
                &v4
            }
            std::net::IpAddr::V6(address) => {
                v6 = address.octets();
                &v6
            }
        };
        let names = self.readable_alt_names();
        names
            .iter()
            .any(|name| name.kind == GeneralNameKind::IpAddress && name.value == octets)
    }

    /// The public key.
    pub fn public_key(&self) -> PublicKey {
        let other = PublicKey::Other { bits: None };
        let mut reader = match SliceReader::new(&self.public_key) {
            Ok(reader) => reader,
            Err(_) => return other,
        };
        let parts = reader.sequence(|reader| {
            let algorithm = AnyRef::decode(reader)?;
            let key = BitStringRef::decode(reader)?;
            Ok::<_, x509_cert::der::Error>((algorithm, key))
        });
        let Ok((algorithm, key)) = parts else {
            return other;
        };
        let Ok((algorithm, parameters)) = algorithm_identifier(algorithm.value()) else {
            return other;
        };
        let key = key.raw_bytes();
        match algorithm {
            RSA_ENCRYPTION | RSASSA_PSS => rsa_public_key(key).unwrap_or(other),
            EC_PUBLIC_KEY => {
                let curve = parameters.and_then(|curve| curve.decode_as::<ObjectIdentifier>().ok());
                let known = CURVES.iter().find(|(oid, ..)| Some(*oid) == curve);
                match known {
                    Some(&(_, curve, nist_curve, bits)) => PublicKey::Ec {
                        point: key.to_vec(),
                        curve,
                        nist_curve,
                        bits,
                    },
                    None => other,
                }
            }
            ED25519 => PublicKey::Other { bits: Some(253) },
            _ => other,
        }
    }
}

/// The object identifier and the parameters of an `AlgorithmIdentifier` with the contents
/// `algorithm`.
fn algorithm_identifier(
    algorithm: &[u8],
) -> Result<(ObjectIdentifier, Option<AnyRef<'_>>), x509_cert::der::Error> {
    let mut reader = SliceReader::new(algorithm)?;
    let id = ObjectIdentifier::decode(&mut reader)?;
    let parameters = (!reader.is_finished())
        .then(|| AnyRef::decode(&mut reader))
        .transpose()?;
    Ok((id, parameters))
}

/// The algorithm of the key in the `SubjectPublicKeyInfo` structure `key`.
fn algorithm_of(key: &[u8]) -> Option<ObjectIdentifier> {
    let fields = AnyRef::from_der(key).ok()?;
    let algorithm = SliceReader::new(fields.value())
        .and_then(|mut fields| AnyRef::decode(&mut fields))
        .ok()?;
    Some(algorithm_identifier(algorithm.value()).ok()?.0)
}

/// The first directory name in `names`, the contents of a sequence of general names.
fn first_directory_name(names: &[u8]) -> Option<DistinguishedName> {
    let mut names = SliceReader::new(names).ok()?;
    while !names.is_finished() {
        let name = GeneralNameRef::decode(&mut names).ok()?;
        if name.kind == GeneralNameKind::Directory {
            return DistinguishedName::parse(name.value).ok();
        }
    }
    None
}

/// The date in `time`, a `UTCTime` or a `GeneralizedTime` in the form that DER requires.
fn parse_date(time: AnyRef<'_>) -> Result<Date, Malformed> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let digits = time.value().strip_suffix(b"Z").ok_or(Malformed)?;
    if !digits.iter().all(u8::is_ascii_digit) {
        return Err(Malformed);
    }
    let number = |digits: &[u8]| {
        digits
            .iter()
            .fold(0i64, |number, digit| number * 10 + i64::from(digit - b'0'))
    };
    let (year, rest) = match time.tag() {
        // The years of a `UTCTime` are those from 1950 to 2049.
        Tag::UtcTime if digits.len() == 12 => match number(&digits[..2]) {
            year @ 50.. => (1900 + year, &digits[2..]),
            year => (2000 + year, &digits[2..]),
        },
        Tag::GeneralizedTime if digits.len() == 14 => (number(&digits[..4]), &digits[4..]),
        _ => return Err(Malformed),
    };
    let mut fields = rest.as_chunks::<2>().0.iter().map(|digits| number(digits));
    let mut field = || fields.next().unwrap_or_default();
    let [month, day, hour, minute, second] = [field(), field(), field(), field(), field()];
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    let valid = (1..=12).contains(&month)
        && (1..=days).contains(&day)
        && hour < 24
        && minute < 60
        && second < 60;
    if !valid {
        return Err(Malformed);
    }
    // The years start in March here, so that a leap day is the last day of a year.
    let (march_year, march_month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let day_of_year = (153 * march_month + 2) / 5 + day - 1;
    let leap_days =
        march_year.div_euclid(4) - march_year.div_euclid(100) + march_year.div_euclid(400);
    // 719468 is the number of days from March 1 of the year 0 to the start of 1970.
    let days = march_year * 365 + leap_days + day_of_year - 719_468;
    Ok(Date {
        timestamp: days * 86400 + hour * 3600 + minute * 60 + second,
        text: format!(
            "{} {day:2} {hour:02}:{minute:02}:{second:02} {year} GMT",
            MONTHS[month as usize - 1],
        ),
    })
}

/// The parts of a certificate that its signature is verified with.
pub struct SignedParts<'a> {
    pub signed: &'a [u8],
    /// The contents of the signature's `AlgorithmIdentifier`.
    pub algorithm: &'a [u8],
    pub signature: &'a [u8],
}

pub fn signed_parts<'a>(der: &'a CertificateDer<'_>) -> Result<SignedParts<'a>, Malformed> {
    let mut reader = SliceReader::new(der)?;
    let parts = reader.sequence(|reader| {
        let signed = reader.tlv_bytes()?;
        let algorithm = AnyRef::decode(reader)?;
        let signature = BitStringRef::decode(reader)?;
        Ok::<_, x509_cert::der::Error>(SignedParts {
            signed,
            algorithm: algorithm.value(),
            signature: signature.raw_bytes(),
        })
    })?;
    Ok(parts)
}

/// `bytes` in uppercase hexadecimal digits.
pub fn hex_upper(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02X}")).collect()
}
