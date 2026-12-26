// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `tls.checkServerIdentity`, ported from Node.js's `lib/tls.js`.

use std::net::IpAddr;

use js::conversion::{FromJSVal, ToJSVal};
use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;

use crate::errors::{ErrorKind, NodeError, Thrown};

/// `host` without a trailing dot.
fn without_final_dot(host: &str) -> &str {
    host.strip_suffix('.').unwrap_or(host)
}

/// The labels of `host` in lowercase.
fn split_host(host: &str) -> Vec<String> {
    without_final_dot(host)
        .to_ascii_lowercase()
        .split('.')
        .map(str::to_string)
        .collect()
}

/// Whether the name `pattern` of a certificate matches the labels `host`. The first label of a
/// pattern of at least three labels can have one `*`, unless it is an internationalized one.
fn matches(host: &[String], pattern: &str) -> bool {
    if pattern.is_empty() {
        return false;
    }
    let pattern = split_host(pattern);
    if host.len() != pattern.len()
        || pattern.iter().any(String::is_empty)
        || pattern
            .iter()
            .any(|label| label.chars().any(|c| !('\u{21}'..='\u{7f}').contains(&c)))
        || host[1..] != pattern[1..]
    {
        return false;
    }
    let (host_label, label) = (&host[0], &pattern[0]);
    if !label.contains('*') || label.contains("xn--") {
        return host_label == label;
    }
    let Some((prefix, suffix)) = label.split_once('*') else {
        return false;
    };
    !suffix.contains('*')
        && pattern.len() > 2
        && prefix.len() + suffix.len() <= host_label.len()
        && host_label.starts_with(prefix)
        && host_label.ends_with(suffix)
}

/// The names of `names`, a `subjectaltname` string. A name can have parts that are JSON string
/// literals, which keep what is in them from being read as further names.
fn split_alt_names(names: &str) -> Result<Vec<String>, NodeError> {
    if !names.contains('"') {
        return Ok(names.split(", ").map(str::to_string).collect());
    }
    let mut result = Vec::new();
    let mut current = String::new();
    let mut rest = names;
    while !rest.is_empty() {
        let separator = rest.find(',');
        let quote = rest.find('"');
        match (separator, quote) {
            (separator, Some(quote)) if separator.is_none_or(|separator| quote < separator) => {
                current.push_str(&rest[..quote]);
                let literal = &rest[quote..];
                let end = json_string_end(literal).ok_or_else(|| {
                    NodeError::new(
                        ErrorKind::Error,
                        "ERR_TLS_CERT_ALTNAME_FORMAT",
                        "Invalid subject alternative name string",
                    )
                })?;
                current.push_str(&decode_json_string(&literal[1..end - 1]));
                rest = &literal[end..];
            }
            (Some(separator), _) => {
                current.push_str(&rest[..separator]);
                result.push(std::mem::take(&mut current));
                // Names are separated by a comma and a space.
                let mut after = rest[separator + 1..].chars();
                after.next();
                rest = after.as_str();
            }
            (None, _) => {
                current.push_str(rest);
                rest = "";
            }
        }
    }
    result.push(current);
    Ok(result)
}

/// The length of the JSON string literal at the start of `text`, including its quotes.
fn json_string_end(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = 1;
    loop {
        match *bytes.get(index)? {
            b'"' => return Some(index + 1),
            b'\\' => match *bytes.get(index + 1)? {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => index += 2,
                b'u' => {
                    let digits = bytes.get(index + 2..index + 6)?;
                    if !digits.iter().all(u8::is_ascii_hexdigit) {
                        return None;
                    }
                    index += 6;
                }
                _ => return None,
            },
            0..=0x1f => return None,
            _ => index += 1,
        }
    }
}

/// The string of the well-formed JSON string literal with the contents `text`. Lone surrogates become U+FFFD.
pub(super) fn decode_json_string(text: &str) -> String {
    let mut units: Vec<u16> = Vec::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            units.extend_from_slice(c.encode_utf16(&mut [0; 2]));
            continue;
        }
        units.push(match chars.next() {
            Some('b') => 8,
            Some('f') => 12,
            Some('n') => 10,
            Some('r') => 13,
            Some('t') => 9,
            Some('u') => {
                let digits: String = chars.by_ref().take(4).collect();
                u16::from_str_radix(&digits, 16).unwrap_or(0xfffd)
            }
            Some(c) => u16::try_from(u32::from(c)).unwrap_or(0xfffd),
            None => break,
        });
    }
    String::from_utf16_lossy(&units)
}

/// `ERR_TLS_CERT_ALTNAME_INVALID` for the certificate object `cert`, which isn't valid for `host`
/// because of `reason`.
fn altname_error<'s>(
    scope: &'s Scope<'_>,
    reason: &str,
    host: &str,
    cert: Object<'_>,
) -> Result<HandleValue<'s>, ExnThrown> {
    let error = NodeError::new(
        ErrorKind::Error,
        "ERR_TLS_CERT_ALTNAME_INVALID",
        format!("Hostname/IP does not match certificate's altnames: {reason}"),
    )
    .to_value(scope)?;
    let object = Object::from_jsval_throwing(scope, error, ())?;
    object.set_property(scope, c"reason", reason)?;
    object.set_property(scope, c"host", host)?;
    object.set_property(scope, c"cert", cert)?;
    Ok(error)
}

/// <https://nodejs.org/api/tls.html#tlscheckserveridentityhostname-cert>: `undefined` if the
/// certificate object `cert` is for `hostname`, and an `ERR_TLS_CERT_ALTNAME_INVALID` error
/// otherwise. The common name only counts if there is no DNS name.
pub(super) fn check_server_identity<'s>(
    scope: &'s Scope<'_>,
    hostname: HandleValue<'_>,
    cert: HandleValue<'_>,
) -> Result<HandleValue<'s>, Thrown> {
    let cert = Object::from_jsval_throwing(scope, cert, ())?;
    let subject = cert.get_property(scope, c"subject")?;
    let alt_names = cert.get_property(scope, c"subjectaltname")?;
    let hostname = String::from_jsval_throwing(scope, hostname, ())?;
    let ascii = crate::url::ascii_hostname(scope, hostname.as_str().to_jsval_throwing(scope)?)?
        .unwrap_or_default();
    let hostname = without_final_dot(&hostname);
    let mut dns_names = Vec::new();
    let mut ips = Vec::new();
    let alt_names = if js::conversion::to_boolean(alt_names) {
        String::from_jsval_throwing(scope, alt_names, ())?
    } else {
        String::new()
    };
    for name in split_alt_names(&alt_names)? {
        if let Some(name) = name.strip_prefix("DNS:") {
            dns_names.push(name.to_string());
        } else if let Some(address) = name.strip_prefix("IP Address:") {
            ips.push(address.parse::<IpAddr>().ok());
        }
    }
    if crate::net::is_ipv4(hostname) || crate::net::is_ipv6(hostname) {
        let address = hostname
            .split('%')
            .next()
            .and_then(|address| address.parse::<IpAddr>().ok());
        if address.is_some() && ips.contains(&address) {
            return Ok(HandleValue::undefined());
        }
        let ips: Vec<String> = ips
            .iter()
            .map(|ip| ip.map_or_else(String::new, |ip| ip.to_string()))
            .collect();
        let reason = format!(
            "IP: {hostname} is not in the cert's list: {}",
            ips.join(", ")
        );
        return Ok(altname_error(scope, &reason, hostname, cert)?);
    }
    let common_name = match Object::from_raw_value(scope, *subject) {
        Ok(subject) => subject.get_property(scope, c"CN")?,
        Err(_) => HandleValue::undefined(),
    };
    let host = split_host(&ascii);
    let reason = if !dns_names.is_empty() {
        if dns_names.iter().any(|name| matches(&host, name)) {
            return Ok(HandleValue::undefined());
        }
        format!("Host: {hostname}. is not in the cert's altnames: {alt_names}")
    } else if js::conversion::to_boolean(common_name) {
        let names = match crate::support::array_elements(scope, common_name)? {
            Some(names) => names
                .into_iter()
                .map(|name| String::from_jsval_throwing(scope, name, ()))
                .collect::<Result<Vec<_>, _>>()?,
            None => vec![String::from_jsval_throwing(scope, common_name, ())?],
        };
        if names.iter().any(|name| matches(&host, name)) {
            return Ok(HandleValue::undefined());
        }
        format!("Host: {hostname}. is not cert's CN: {}", names.join(","))
    } else {
        "Cert does not contain a DNS name".to_string()
    };
    Ok(altname_error(scope, &reason, hostname, cert)?)
}
