// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Certificates as the objects Node.js's `getPeerCertificate` returns.

use js::conversion::ToJSVal;
use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use platform::tls::{hex_upper, Certificate, CertificateDer, PublicKey, Trust};
use web_globals::crypto::asymmetric;

/// The values of each key in `entries`, in the order in which the keys first occur.
fn grouped(entries: Vec<(String, String)>) -> Vec<(String, Vec<String>)> {
    let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
    for (key, value) in entries {
        match grouped.iter_mut().find(|(known, _)| *known == key) {
            Some((_, values)) => values.push(value),
            None => grouped.push((key, vec![value])),
        }
    }
    grouped
}

/// The object of a distinguished name with `attributes`, without a prototype: the value of each
/// attribute, or an array of its values if it occurs more than once.
fn name_object<'s>(
    scope: &'s Scope<'_>,
    attributes: Vec<(String, String)>,
) -> Result<Object<'s>, ExnThrown> {
    let object = Object::new_with_null_prototype(scope)?;
    for (key, values) in grouped(attributes) {
        let key = crate::support::property_key(scope, &key)?;
        let value = match &values[..] {
            [value] => value.as_str().to_jsval_throwing(scope)?,
            values => string_array(scope, values)?.to_jsval_throwing(scope)?,
        };
        object.set_property_by_id(scope, key, value)?;
    }
    Ok(object)
}

fn string_array<'s>(scope: &'s Scope<'_>, values: &[String]) -> Result<Object<'s>, ExnThrown> {
    let values: Vec<&str> = values.iter().map(String::as_str).collect();
    Ok(*js::Array::with_contents(scope, &values)?)
}

/// The digest `algorithm` of `der` as uppercase hexadecimal digits with colons between the bytes.
pub(crate) fn fingerprint(algorithm: &str, der: &[u8]) -> String {
    let mut hasher =
        web_globals::crypto::digest::hasher(algorithm).expect("the algorithm is supported");
    hasher.update(der);
    let bytes: Vec<String> = hasher
        .finalize_reset()
        .iter()
        .map(|byte| hex_upper(&[*byte]))
        .collect();
    bytes.join(":")
}

/// The object for the certificate `der`, without `issuerCertificate`. See
/// <https://nodejs.org/api/tls.html#certificate-object>. A certificate that can't be parsed only
/// has the fields that are made of its bytes.
pub(crate) fn certificate_object<'s>(
    scope: &'s Scope<'_>,
    der: &CertificateDer<'_>,
) -> Result<Object<'s>, ExnThrown> {
    let object = Object::new_plain(scope)?;
    let undefined = HandleValue::undefined();
    let certificate = Certificate::parse(der).ok();
    if let Some(certificate) = &certificate {
        let subject = name_object(scope, certificate.subject())?;
        object.set_property(scope, c"subject", subject)?;
        let issuer = name_object(scope, certificate.issuer())?;
        object.set_property(scope, c"issuer", issuer)?;
        match certificate.subject_alt_name() {
            Some(names) => object.set_property(scope, c"subjectaltname", names.as_str())?,
            None => object.set_property(scope, c"subjectaltname", undefined)?,
        }
        match certificate.info_access() {
            Some(access) => {
                let mut entries = Vec::with_capacity(access.len());
                for (method, location) in access {
                    let value = location.value_text();
                    let literal = value.starts_with('"');
                    let value = if literal {
                        super::identity::decode_json_string(&value[1..value.len() - 1])
                    } else {
                        value
                    };
                    entries.push((format!("{method} - {}", location.kind_name()), value));
                }
                let object_entries = Object::new_with_null_prototype(scope)?;
                for (key, values) in grouped(entries) {
                    let key = crate::support::property_key(scope, &key)?;
                    let values = string_array(scope, &values)?;
                    object_entries.set_property_by_id(scope, key, values)?;
                }
                object.set_property(scope, c"infoAccess", object_entries)?;
            }
            None => object.set_property(scope, c"infoAccess", undefined)?,
        }
        object.set_property(scope, c"ca", certificate.is_ca())?;
        define_public_key(scope, object, certificate)?;
        let (from, to) = (certificate.not_before(), certificate.not_after());
        object.set_property(scope, c"valid_from", from.text.as_str())?;
        object.set_property(scope, c"valid_to", to.text.as_str())?;
    }
    for (name, algorithm) in [
        (c"fingerprint", "sha1"),
        (c"fingerprint256", "sha256"),
        (c"fingerprint512", "sha512"),
    ] {
        object.set_property(scope, name, fingerprint(algorithm, der).as_str())?;
    }
    if let Some(certificate) = &certificate {
        match certificate.extended_key_usage() {
            Some(usages) => {
                object.set_property(scope, c"ext_key_usage", string_array(scope, &usages)?)?;
            }
            None => object.set_property(scope, c"ext_key_usage", undefined)?,
        }
        object.set_property(scope, c"serialNumber", certificate.serial_number().as_str())?;
    }
    object.set_property(scope, c"raw", crate::buffer::new_buffer(scope, der)?)?;
    let curves = match certificate.as_ref().map(Certificate::public_key) {
        Some(PublicKey::Ec {
            curve, nist_curve, ..
        }) => Some((curve, nist_curve)),
        _ => None,
    };
    match curves {
        Some((curve, nist_curve)) => {
            object.set_property(scope, c"asn1Curve", curve)?;
            match nist_curve {
                Some(curve) => object.set_property(scope, c"nistCurve", curve)?,
                None => object.set_property(scope, c"nistCurve", undefined)?,
            }
        }
        None => {
            object.set_property(scope, c"asn1Curve", undefined)?;
            object.set_property(scope, c"nistCurve", undefined)?;
        }
    }
    Ok(object)
}

/// Define the fields of the public key of `certificate` on `object`.
fn define_public_key(
    scope: &Scope<'_>,
    object: Object<'_>,
    certificate: &Certificate,
) -> Result<(), ExnThrown> {
    let undefined = HandleValue::undefined();
    let bits = match certificate.public_key() {
        PublicKey::Rsa { modulus, exponent } => {
            object.set_property(scope, c"modulus", hex_upper(&modulus).as_str())?;
            let exponent = hex_upper(&exponent);
            let exponent = format!(
                "0x{}",
                exponent.trim_start_matches('0').to_ascii_lowercase()
            );
            object.set_property(scope, c"exponent", exponent.as_str())?;
            let der = certificate.public_key_der();
            let key = match asymmetric::PublicKey::from_spki(der) {
                Some(asymmetric::PublicKey::Rsa(key)) => asymmetric::rsa_pubkey(&key),
                _ => der.to_vec(),
            };
            let key = crate::buffer::new_buffer(scope, &key)?;
            object.set_property(scope, c"pubkey", key)?;
            let leading = modulus.first().map_or(0, |byte| byte.leading_zeros());
            Some(modulus.len() as u32 * 8 - leading)
        }
        PublicKey::Ec { point, bits, .. } => {
            object.set_property(scope, c"modulus", undefined)?;
            object.set_property(scope, c"exponent", undefined)?;
            let key = crate::buffer::new_buffer(scope, &point)?;
            object.set_property(scope, c"pubkey", key)?;
            Some(bits)
        }
        PublicKey::Other { bits } => {
            for name in [c"modulus", c"exponent", c"pubkey"] {
                object.set_property(scope, name, undefined)?;
            }
            bits
        }
    };
    match bits {
        Some(bits) => object.set_property(scope, c"bits", f64::from(bits)),
        None => object.set_property(scope, c"bits", undefined),
    }
}

/// The maximum number of issuers in the `issuerCertificate` chain of an object.
const MAX_ISSUERS: usize = 16;

/// The object for the first certificate of `chain`, or `None` if it is empty. If `detailed` is
/// given, `issuerCertificate` is the object of the issuer's certificate, from `chain` or from the
/// certificates `detailed` trusts, and that of a self-issued certificate is its own object.
pub(super) fn chain_object<'s>(
    scope: &'s Scope<'_>,
    chain: &[CertificateDer<'static>],
    detailed: Option<&Trust>,
) -> Result<Option<Object<'s>>, ExnThrown> {
    let Some(first) = chain.first() else {
        return Ok(None);
    };
    let object = certificate_object(scope, first)?;
    let Some(trust) = detailed else {
        return Ok(Some(object));
    };
    let mut sent = chain[1..].iter().cloned();
    let mut current = object;
    let mut parsed = Certificate::parse(first).ok();
    for _ in 0..MAX_ISSUERS {
        let Some(certificate) = &parsed else {
            break;
        };
        if certificate.self_issued() {
            current.set_property(scope, c"issuerCertificate", current)?;
            break;
        }
        let Some(issuer) = sent.next().or_else(|| trust.issuer_of(certificate)) else {
            break;
        };
        let issuer_object = certificate_object(scope, &issuer)?;
        current.set_property(scope, c"issuerCertificate", issuer_object)?;
        parsed = Certificate::parse(&issuer).ok();
        current = issuer_object;
    }
    Ok(Some(object))
}
