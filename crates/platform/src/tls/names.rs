// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The names in X.509 certificates: distinguished names and general names, how OpenSSL and Node.js
//! print them, and how OpenSSL compares them with host names and email addresses.

use std::fmt::{self, Write};
use std::net::IpAddr;

use x509_cert::der::asn1::{AnyRef, ObjectIdentifier};
use x509_cert::der::{Decode, Encode, Error, Reader, SliceReader, Tag, Tagged};

use super::certificate::hex_upper;

/// The names OpenSSL gives the attributes of a distinguished name.
const ATTRIBUTES: [(&str, &str); 66] = [
    ("2.5.4.3", "CN"),
    ("2.5.4.4", "SN"),
    ("2.5.4.5", "serialNumber"),
    ("2.5.4.6", "C"),
    ("2.5.4.7", "L"),
    ("2.5.4.8", "ST"),
    ("2.5.4.9", "street"),
    ("2.5.4.10", "O"),
    ("2.5.4.11", "OU"),
    ("2.5.4.12", "title"),
    ("2.5.4.13", "description"),
    ("2.5.4.14", "searchGuide"),
    ("2.5.4.15", "businessCategory"),
    ("2.5.4.16", "postalAddress"),
    ("2.5.4.17", "postalCode"),
    ("2.5.4.18", "postOfficeBox"),
    ("2.5.4.19", "physicalDeliveryOfficeName"),
    ("2.5.4.20", "telephoneNumber"),
    ("2.5.4.21", "telexNumber"),
    ("2.5.4.22", "teletexTerminalIdentifier"),
    ("2.5.4.23", "facsimileTelephoneNumber"),
    ("2.5.4.24", "x121Address"),
    ("2.5.4.25", "internationaliSDNNumber"),
    ("2.5.4.26", "registeredAddress"),
    ("2.5.4.27", "destinationIndicator"),
    ("2.5.4.28", "preferredDeliveryMethod"),
    ("2.5.4.29", "presentationAddress"),
    ("2.5.4.30", "supportedApplicationContext"),
    ("2.5.4.31", "member"),
    ("2.5.4.32", "owner"),
    ("2.5.4.33", "roleOccupant"),
    ("2.5.4.34", "seeAlso"),
    ("2.5.4.35", "userPassword"),
    ("2.5.4.36", "userCertificate"),
    ("2.5.4.41", "name"),
    ("2.5.4.42", "GN"),
    ("2.5.4.43", "initials"),
    ("2.5.4.44", "generationQualifier"),
    ("2.5.4.45", "x500UniqueIdentifier"),
    ("2.5.4.46", "dnQualifier"),
    ("2.5.4.47", "enhancedSearchGuide"),
    ("2.5.4.48", "protocolInformation"),
    ("2.5.4.49", "distinguishedName"),
    ("2.5.4.50", "uniqueMember"),
    ("2.5.4.51", "houseIdentifier"),
    ("2.5.4.52", "supportedAlgorithms"),
    ("2.5.4.53", "deltaRevocationList"),
    ("2.5.4.54", "dmdName"),
    ("2.5.4.65", "pseudonym"),
    ("2.5.4.72", "role"),
    ("2.5.4.97", "organizationIdentifier"),
    ("2.5.4.98", "c3"),
    ("2.5.4.99", "n3"),
    ("2.5.4.100", "dnsName"),
    ("0.9.2342.19200300.100.1.1", "UID"),
    ("0.9.2342.19200300.100.1.3", "mail"),
    ("0.9.2342.19200300.100.1.25", "DC"),
    ("0.9.2342.19200300.100.1.37", "associatedDomain"),
    ("1.2.840.113549.1.9.1", "emailAddress"),
    ("1.2.840.113549.1.9.2", "unstructuredName"),
    ("1.2.840.113549.1.9.7", "challengePassword"),
    ("1.2.840.113549.1.9.8", "unstructuredAddress"),
    ("1.3.6.1.4.1.311.60.2.1.1", "jurisdictionL"),
    ("1.3.6.1.4.1.311.60.2.1.2", "jurisdictionST"),
    ("1.3.6.1.4.1.311.60.2.1.3", "jurisdictionC"),
    ("1.3.6.1.4.1.311.20.2.3", "msUPN"),
];

/// An attribute of a distinguished name.
#[derive(Clone, Debug)]
struct Attribute {
    /// OpenSSL's name of the attribute, or its object identifier if it has none.
    name: String,
    /// Whether OpenSSL has a name for the attribute.
    known: bool,
    /// The text of the value, whose bytes are read as Latin-1 if its type isn't a string type.
    text: String,
    /// Whether the type of the value is a string type.
    is_text: bool,
    /// The DER encoding of the value.
    der: Vec<u8>,
}

impl Attribute {
    fn new(id: ObjectIdentifier, value: AnyRef<'_>) -> Result<Self, Error> {
        let id = id.to_string();
        let known = ATTRIBUTES.iter().find(|(known, _)| *known == id);
        let (text, is_text) = value_text(value);
        Ok(Attribute {
            known: known.is_some(),
            name: known.map_or(id, |(_, name)| (*name).to_string()),
            text,
            is_text,
            der: value.to_der()?,
        })
    }

    /// The attribute as RFC 2253 formats it, or the DER encoding of its value in hexadecimal digits if
    /// OpenSSL has no name for the attribute or the type isn't a string type.
    fn rfc2253(&self) -> String {
        if self.known && self.is_text {
            format!("{}={}", self.name, escape(&self.text, false))
        } else {
            format!("{}=#{}", self.name, hex_upper(&self.der))
        }
    }

    /// Whether the attributes are the same to OpenSSL, which ignores differences in the types of
    /// strings, in case, and in the number of spaces.
    fn matches(&self, other: &Attribute) -> bool {
        if self.name != other.name {
            return false;
        }
        if !self.is_text || !other.is_text {
            return self.der == other.der;
        }
        let words = |text: &str| {
            let words = text.split(|c: char| c.is_ascii_whitespace() || c == '\u{b}');
            words
                .filter(|word| !word.is_empty())
                .map(str::to_ascii_lowercase)
                .collect::<Vec<_>>()
        };
        words(&self.text) == words(&other.text)
    }
}

/// The text of `value`, and whether its type is a string type. Like OpenSSL, we read the bytes of
/// other types, and of strings that aren't in UTF-8, UTF-16 or UTF-32, as Latin-1.
fn value_text(value: AnyRef<'_>) -> (String, bool) {
    // `UniversalString`, for which the `der` crate has no tag, doesn't get this far.
    let bytes = value.value();
    let latin1 = || bytes.iter().map(|&byte| char::from(byte)).collect();
    match value.tag() {
        Tag::Utf8String => (String::from_utf8_lossy(bytes).into_owned(), true),
        Tag::BmpString => {
            let units = bytes.as_chunks::<2>().0;
            let units = units.iter().map(|unit| u16::from_be_bytes(*unit));
            (
                char::decode_utf16(units)
                    .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                    .collect(),
                true,
            )
        }
        Tag::NumericString
        | Tag::PrintableString
        | Tag::TeletexString
        | Tag::Ia5String
        | Tag::VisibleString
        | Tag::UtcTime
        | Tag::GeneralizedTime => (latin1(), true),
        _ => (latin1(), false),
    }
}

/// `text` with characters escaped as RFC 2253 requires. If `escape_control` is set, control
/// characters are escaped too, as two hexadecimal digits.
fn escape(text: &str, escape_control: bool) -> String {
    let mut escaped = String::with_capacity(text.len());
    let last = text.char_indices().next_back().map(|(index, _)| index);
    for (index, c) in text.char_indices() {
        let at_end = index == 0 || Some(index) == last;
        match c {
            ',' | '+' | '"' | '\\' | '<' | '>' | ';' => escaped.extend(['\\', c]),
            '#' if index == 0 && last != Some(0) => escaped.push_str("\\#"),
            ' ' if at_end => escaped.push_str("\\ "),
            '\0'..='\u{1f}' | '\u{7f}' if escape_control => {
                let _ = write!(escaped, "\\{:02X}", u32::from(c));
            }
            _ => escaped.push(c),
        }
    }
    escaped
}

/// A distinguished name.
#[derive(Clone, Debug)]
pub(super) struct DistinguishedName {
    der: Vec<u8>,
    /// The relative distinguished names, each of which has one or more attributes.
    parts: Vec<Vec<Attribute>>,
}

impl PartialEq for DistinguishedName {
    fn eq(&self, other: &Self) -> bool {
        self.der == other.der
    }
}

impl DistinguishedName {
    pub(super) fn parse(der: &[u8]) -> Result<Self, Error> {
        let mut reader = SliceReader::new(der)?;
        let parts = reader.sequence(|reader| {
            let mut parts = Vec::new();
            while !reader.is_finished() {
                let part = AnyRef::decode(reader)?;
                part.tag().assert_eq(Tag::Set)?;
                let mut attributes = Vec::new();
                let mut part = SliceReader::new(part.value())?;
                while !part.is_finished() {
                    attributes.push(part.sequence(|attribute| {
                        let id = ObjectIdentifier::decode(attribute)?;
                        Attribute::new(id, AnyRef::decode(attribute)?)
                    })?);
                }
                parts.push(attributes);
            }
            Ok::<_, Error>(parts)
        })?;
        Ok(DistinguishedName {
            der: der.to_vec(),
            parts,
        })
    }

    pub(super) fn der(&self) -> &[u8] {
        &self.der
    }

    /// The names of the attributes with their values, in order.
    pub(super) fn attributes(&self) -> Vec<(String, String)> {
        let attributes = self.parts.iter().flatten();
        attributes
            .map(|attribute| (attribute.name.clone(), attribute.text.clone()))
            .collect()
    }

    /// The values of the attributes named `name`, in order.
    pub(super) fn values_of(&self, name: &str) -> Vec<String> {
        let attributes = self.parts.iter().flatten();
        attributes
            .filter(|attribute| attribute.name == name)
            .map(|attribute| attribute.text.clone())
            .collect()
    }

    /// The relative distinguished names in lines, as OpenSSL prints them with `XN_FLAG_SEP_MULTILINE`.
    pub(super) fn lines(&self) -> String {
        let line = |part: &Vec<Attribute>| {
            let attributes: Vec<String> = part
                .iter()
                .map(|attribute| format!("{}={}", attribute.name, escape(&attribute.text, true)))
                .collect();
            attributes.join(" + ")
        };
        self.parts.iter().map(line).collect::<Vec<_>>().join("\n")
    }

    /// The name as RFC 2253 formats it, which starts with the last attribute.
    fn rfc2253(&self) -> String {
        let part = |part: &Vec<Attribute>| {
            let attributes: Vec<String> = part.iter().rev().map(Attribute::rfc2253).collect();
            attributes.join("+")
        };
        let parts: Vec<String> = self.parts.iter().rev().map(part).collect();
        parts.join(",")
    }

    /// Whether the names are the same to OpenSSL's `X509_NAME_cmp`.
    pub(super) fn matches(&self, other: &DistinguishedName) -> bool {
        self.parts.len() == other.parts.len()
            && self.parts.iter().zip(&other.parts).all(|(mine, theirs)| {
                mine.len() == theirs.len()
                    && mine
                        .iter()
                        .all(|mine| theirs.iter().any(|theirs| mine.matches(theirs)))
            })
    }
}

/// The kinds of a general name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GeneralNameKind {
    Other,
    Email,
    Dns,
    X400,
    Directory,
    EdiParty,
    Uri,
    IpAddress,
    RegisteredId,
}

/// A general name. [`fmt::Display`] formats it as Node.js does.
#[derive(Clone, Copy, Debug)]
pub struct GeneralNameRef<'a> {
    pub(super) kind: GeneralNameKind,
    /// The contents of the name's field, which is the DER encoding of the distinguished name for
    /// [`GeneralNameKind::Directory`].
    pub(super) value: &'a [u8],
}

/// The general names in the sequence `der`.
pub(super) fn general_names(der: &[u8]) -> Result<Vec<GeneralNameRef<'_>>, Error> {
    let mut reader = SliceReader::new(der)?;
    reader.sequence(|reader| {
        let mut names = Vec::new();
        while !reader.is_finished() {
            names.push(GeneralNameRef::decode(reader)?);
        }
        Ok(names)
    })
}

/// The general name of the `otherName` type for an email address with characters that aren't ASCII.
const SMTP_UTF8_MAILBOX: &str = "1.3.6.1.5.5.7.8.9";

impl<'a> GeneralNameRef<'a> {
    pub(super) fn decode(reader: &mut SliceReader<'a>) -> Result<Self, Error> {
        let field = AnyRef::decode(reader)?;
        let Tag::ContextSpecific { number, .. } = field.tag() else {
            return Err(field.tag().value_error().into());
        };
        let kind = match number.value() {
            0 => GeneralNameKind::Other,
            1 => GeneralNameKind::Email,
            2 => GeneralNameKind::Dns,
            3 => GeneralNameKind::X400,
            4 => GeneralNameKind::Directory,
            5 => GeneralNameKind::EdiParty,
            6 => GeneralNameKind::Uri,
            7 => GeneralNameKind::IpAddress,
            8 => GeneralNameKind::RegisteredId,
            _ => return Err(field.tag().value_error().into()),
        };
        Ok(GeneralNameRef {
            kind,
            value: field.value(),
        })
    }

    /// The type and the value of a name of the `otherName` type.
    fn other_name(&self) -> Option<(String, AnyRef<'a>)> {
        let mut reader = SliceReader::new(self.value).ok()?;
        let id: ObjectIdentifier = reader.decode().ok()?;
        let value = AnyRef::decode(&mut reader).ok()?;
        Some((id.to_string(), AnyRef::from_der(value.value()).ok()?))
    }

    /// The email address, or `None` for other names.
    pub(super) fn email(&self) -> Option<&'a [u8]> {
        match self.kind {
            GeneralNameKind::Email => Some(self.value),
            GeneralNameKind::Other => {
                let (id, value) = self.other_name()?;
                let is_email = id == SMTP_UTF8_MAILBOX && value.tag() == Tag::Utf8String;
                is_email.then(|| value.value())
            }
            _ => None,
        }
    }

    /// The name of the kind, as OpenSSL prints it.
    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            GeneralNameKind::Other => "othername",
            GeneralNameKind::Email => "email",
            GeneralNameKind::Dns => "DNS",
            GeneralNameKind::X400 => "X400Name",
            GeneralNameKind::Directory => "DirName",
            GeneralNameKind::EdiParty => "EdiPartyName",
            GeneralNameKind::Uri => "URI",
            GeneralNameKind::IpAddress => "IP Address",
            GeneralNameKind::RegisteredId => "Registered ID",
        }
    }

    /// The name's value. It is a JSON string literal if it has characters that could end it in a list of
    /// names.
    pub fn value_text(&self) -> String {
        const UNSUPPORTED: &str = "<unsupported>";
        let latin1 = |bytes: &[u8]| {
            bytes
                .iter()
                .map(|&byte| char::from(byte))
                .collect::<String>()
        };
        match self.kind {
            GeneralNameKind::Email | GeneralNameKind::Dns | GeneralNameKind::Uri => {
                quote("", &latin1(self.value), false)
            }
            GeneralNameKind::IpAddress => {
                let address = match self.value.len() {
                    4 => <[u8; 4]>::try_from(self.value).ok().map(IpAddr::from),
                    16 => <[u8; 16]>::try_from(self.value).ok().map(IpAddr::from),
                    _ => None,
                };
                match address {
                    Some(IpAddr::V4(address)) => address.to_string(),
                    Some(IpAddr::V6(address)) => address
                        .segments()
                        .map(|group| format!("{group:X}"))
                        .join(":"),
                    None => format!("<invalid length={}>", self.value.len()),
                }
            }
            GeneralNameKind::Directory => match DistinguishedName::parse(self.value) {
                Ok(name) => quote("", &name.rfc2253(), true),
                Err(_) => UNSUPPORTED.to_string(),
            },
            GeneralNameKind::RegisteredId => ObjectIdentifier::from_bytes(self.value)
                .map_or_else(|_| UNSUPPORTED.to_string(), |id| id.to_string()),
            GeneralNameKind::Other => {
                let Some((id, value)) = self.other_name() else {
                    return UNSUPPORTED.to_string();
                };
                let (name, tag) = match id.as_str() {
                    SMTP_UTF8_MAILBOX => ("SmtpUTF8Mailbox", Tag::Utf8String),
                    "1.3.6.1.5.5.7.8.5" => ("XmppAddr", Tag::Utf8String),
                    "1.3.6.1.5.5.7.8.7" => ("SRVName", Tag::Ia5String),
                    "1.3.6.1.5.5.7.8.8" => ("NAIRealm", Tag::Utf8String),
                    "1.3.6.1.4.1.311.20.2.3" => ("UPN", Tag::Utf8String),
                    _ => return UNSUPPORTED.to_string(),
                };
                if value.tag() != tag {
                    return UNSUPPORTED.to_string();
                }
                let prefix = format!("{name}:");
                if tag == Tag::Utf8String {
                    quote(&prefix, &String::from_utf8_lossy(value.value()), true)
                } else {
                    quote(&prefix, &latin1(value.value()), false)
                }
            }
            GeneralNameKind::X400 | GeneralNameKind::EdiParty => UNSUPPORTED.to_string(),
        }
    }
}

impl fmt::Display for GeneralNameRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind_name(), self.value_text())
    }
}

/// `prefix` and `value`, or a JSON string literal of them if `value` has a comma, a quote, a
/// backslash or a control character, or a character that isn't ASCII unless `allow_unicode` is set.
/// Without this, a name such as `a, DNS:b` would read as two names.
fn quote(prefix: &str, value: &str, allow_unicode: bool) -> String {
    let allowed = |c: char| (' '..='~').contains(&c) || (allow_unicode && !c.is_ascii());
    let safe = value
        .chars()
        .all(|c| allowed(c) && !matches!(c, ',' | '"' | '\\' | '\''));
    if safe {
        return format!("{prefix}{value}");
    }
    let mut quoted = format!("\"{prefix}");
    for c in value.chars() {
        match c {
            '"' | '\\' => quoted.extend(['\\', c]),
            _ if allowed(c) && c != ',' => quoted.push(c),
            // The others are control characters and those of Latin-1.
            _ => {
                let _ = write!(quoted, "\\u{:04x}", u32::from(c));
            }
        }
    }
    quoted.push('"');
    quoted
}

/// The options of OpenSSL's `X509_check_host`.
#[derive(Clone, Copy, Debug)]
pub struct HostFlags {
    /// Whether the subject's common names are compared too, or `None` to compare them only if the
    /// certificate has no DNS name.
    pub check_subject: Option<bool>,
    /// Whether a `*` in a name stands for other characters.
    pub wildcards: bool,
    /// Whether a `*` can stand for a part of a label.
    pub partial_wildcards: bool,
    /// Whether a `*` that is a whole label can stand for several labels.
    pub multi_label_wildcards: bool,
    /// Whether a host that starts with a `.` matches only names with one more label.
    pub single_label_subdomains: bool,
}

/// Whether `pattern`, a name of a certificate, matches `host`, with the rules of OpenSSL's
/// `equal_wildcard` and `equal_nocase`.
pub(super) fn host_matches(pattern: &[u8], host: &[u8], flags: HostFlags) -> bool {
    if pattern.is_empty() {
        return false;
    }
    let subdomains = host.len() > 1 && host[0] == b'.';
    if !subdomains && flags.wildcards {
        if let Some(star) = valid_wildcard(pattern, flags.partial_wildcards) {
            return wildcard_matches(&pattern[..star], &pattern[star + 1..], host, flags);
        }
    }
    let pattern = if subdomains {
        without_subdomain(pattern, host.len(), flags.single_label_subdomains)
    } else {
        pattern
    };
    !pattern.contains(&0) && pattern.eq_ignore_ascii_case(host)
}

/// The last `length` bytes of `pattern`, or `pattern` itself if it is shorter, if what is before them
/// has a NUL, or if `single_label` is set and it has a `.`.
fn without_subdomain(pattern: &[u8], length: usize, single_label: bool) -> &[u8] {
    let Some(prefix) = pattern.len().checked_sub(length) else {
        return pattern;
    };
    let (prefix, suffix) = pattern.split_at(prefix);
    if prefix.contains(&0) || (single_label && prefix.contains(&b'.')) {
        return pattern;
    }
    suffix
}

/// The index of the `*` in `pattern`, if it is a name with one wildcard that OpenSSL accepts: at the
/// start or the end of the first of at least three labels, which isn't an internationalized one. If
/// `partial` isn't set, the wildcard must be the whole label.
fn valid_wildcard(pattern: &[u8], partial: bool) -> Option<usize> {
    let mut star = None;
    let mut labels = 0;
    let mut start = 0;
    for label in pattern.split(|&byte| byte == b'.') {
        let internationalized = label.len() >= 4 && label[..4].eq_ignore_ascii_case(b"xn--");
        for (index, &byte) in label.iter().enumerate() {
            let (at_start, at_end) = (index == 0, index == label.len() - 1);
            match byte {
                b'*' => {
                    if star.is_some() || labels > 0 || internationalized {
                        return None;
                    }
                    if !(at_start || at_end) || (!partial && !(at_start && at_end)) {
                        return None;
                    }
                    star = Some(start + index);
                }
                b'-' if at_start || at_end || label[index + 1..] == *b"*" => return None,
                b'-' => {}
                _ if byte.is_ascii_alphanumeric() => {}
                _ => return None,
            }
        }
        if label.is_empty() {
            return None;
        }
        start += label.len() + 1;
        labels += 1;
    }
    star.filter(|_| labels > 2)
}

/// Whether `host` starts with `prefix`, ends with `suffix`, and has only what a wildcard can stand
/// for between them.
fn wildcard_matches(prefix: &[u8], suffix: &[u8], host: &[u8], flags: HostFlags) -> bool {
    if host.len() < prefix.len() + suffix.len() {
        return false;
    }
    let (start, rest) = host.split_at(prefix.len());
    let (matched, end) = rest.split_at(rest.len() - suffix.len());
    if !start.eq_ignore_ascii_case(prefix) || !end.eq_ignore_ascii_case(suffix) {
        return false;
    }
    let whole_label = prefix.is_empty() && suffix.first() == Some(&b'.');
    if whole_label && matched.is_empty() {
        return false;
    }
    let internationalized = rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(b"xn--");
    if !whole_label && internationalized {
        return false;
    }
    let several_labels = whole_label && flags.multi_label_wildcards;
    matched == b"*"
        || matched.iter().all(|&byte| {
            byte.is_ascii_alphanumeric() || byte == b'-' || (several_labels && byte == b'.')
        })
}

/// Whether the email addresses are the same, regardless of case in the domain.
pub(super) fn email_matches(name: &[u8], address: &[u8]) -> bool {
    if name.is_empty() || name.len() != address.len() {
        return false;
    }
    let at = (1..name.len())
        .rev()
        .find(|&index| name[index] == b'@' || address[index] == b'@')
        .unwrap_or(name.len());
    name[..at] == address[..at]
        && !name[at..].contains(&0)
        && name[at..].eq_ignore_ascii_case(&address[at..])
}
