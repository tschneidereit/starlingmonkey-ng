// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `tls.createSecureContext` and `tls.SecureContext`, ported from Node.js's
//! `lib/internal/tls/common.js` and `lib/internal/tls/secure-context.js`.

use std::sync::Arc;

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use platform::tls::{
    certificate_chain, key_exchange_group, Cipher, Context, ContextOptions, Crl, Identity,
    IdentityError, NamedGroup, Trust, TrustSource, Version, CIPHERS,
};

use crate::errors::{validate_string, ErrorKind, NodeError, Thrown};

/// The object that the `context` property of a `SecureContext` holds.
#[core_runtime::jsclass(hidden)]
pub(crate) struct NativeContext {
    #[no_trace]
    context: Option<Arc<Context>>,
}

#[core_runtime::jsmethods]
impl NativeContext {
    /// Trust the certificates of the PEM file `pem` too, which programs that add the certificates
    /// of the system call on the contexts that `tls.createSecureContext` returns.
    #[method(name = "addCACert")]
    fn add_ca_cert(&self, scope: &Scope<'_>, pem: HandleValue<'_>) -> Result<(), Thrown> {
        let pem = pem_bytes(scope, pem, "cert")?;
        let mut data = self.data_mut();
        if let Some(context) = &data.context {
            let context = context.with_certificates(&pem);
            data.context = Some(Arc::new(context));
        }
        Ok(())
    }
}

/// The context of `value`, a `SecureContext` or the object its `context` property holds, or
/// `ERR_TLS_INVALID_CONTEXT`.
pub(super) fn context_of(
    scope: &Scope<'_>,
    value: HandleValue<'_>,
) -> Result<Arc<Context>, Thrown> {
    let invalid = || {
        NodeError::new(
            ErrorKind::TypeError,
            "ERR_TLS_INVALID_CONTEXT",
            "context must be a SecureContext",
        )
    };
    let object = Object::from_raw_value(scope, *value).map_err(|_| invalid())?;
    let native = match object.cast::<NativeContext>() {
        Ok(native) => native,
        Err(_) => Object::from_raw_value(scope, *object.get_property(scope, c"context")?)
            .ok()
            .and_then(|native| native.cast::<NativeContext>().ok())
            .ok_or_else(invalid)?,
    };
    let context = native.data().context.clone();
    Ok(context.ok_or_else(invalid)?)
}

/// An error of an OpenSSL library with Node.js's properties for it.
pub(super) struct OpensslError {
    pub(super) number: &'static str,
    pub(super) library: &'static str,
    pub(super) reason: &'static str,
    pub(super) code: &'static str,
}

impl ThrowException for OpensslError {
    fn throw(self, scope: &Scope<'_>) -> ExnThrown {
        let message = format!("error:{}:{}::{}", self.number, self.library, self.reason);
        match super::openssl_error(scope, &message, self.library, self.reason, self.code) {
            Ok(error) => js::exception::throw_value(scope, error),
            Err(thrown) => thrown,
        }
    }
}

const NO_CIPHER_MATCH: OpensslError = OpensslError {
    number: "0A0000B9",
    library: "SSL routines",
    reason: "no cipher match",
    code: "ERR_SSL_NO_CIPHER_MATCH",
};

impl From<IdentityError> for OpensslError {
    fn from(error: IdentityError) -> Self {
        let (number, library, reason, code) = match error {
            IdentityError::NoCertificate => (
                "0480006C",
                "PEM routines",
                "no start line",
                "ERR_OSSL_PEM_NO_START_LINE",
            ),
            IdentityError::BadCertificate => (
                "0688010A",
                "asn1 encoding routines",
                "nested asn1 error",
                "ERR_OSSL_ASN1_NESTED_ASN1_ERROR",
            ),
            IdentityError::UnsupportedKey => (
                "1E08010C",
                "DECODER routines",
                "unsupported",
                "ERR_OSSL_UNSUPPORTED",
            ),
            IdentityError::Mismatch => (
                "05800074",
                "x509 certificate routines",
                "key values mismatch",
                "ERR_OSSL_X509_KEY_VALUES_MISMATCH",
            ),
        };
        OpensslError {
            number,
            library,
            reason,
            code,
        }
    }
}

/// `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` for the option `option`. An option that restricts what is
/// accepted, or without which a connection fails, isn't ignored silently.
pub(super) fn unsupported_option(option: &str) -> NodeError {
    NodeError::new(
        ErrorKind::TypeError,
        "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM",
        format!("The TLS option '{option}' is unavailable in this runtime"),
    )
}

/// The bytes of `value`, a string or an `ArrayBufferView`, which is the option `name`.
fn pem_bytes(scope: &Scope<'_>, value: HandleValue<'_>, name: &str) -> Result<Vec<u8>, Thrown> {
    if value.is_string() {
        return Ok(String::from_jsval_throwing(scope, value, ())?.into_bytes());
    }
    match js::ArrayBufferView::from_value(scope, value) {
        Some(view) => Ok(view.copy_bytes(scope)?),
        None => Err(NodeError::invalid_arg_type(
            scope,
            name,
            "of type string or an instance of Buffer, TypedArray, or DataView",
            value,
        )
        .into()),
    }
}

/// The elements of `value` if it is an array, and `value` itself otherwise.
fn one_or_many<'s>(
    scope: &'s Scope<'_>,
    value: HandleValue<'s>,
) -> Result<Vec<HandleValue<'s>>, ExnThrown> {
    Ok(crate::support::array_elements(scope, value)?.unwrap_or_else(|| vec![value]))
}

/// The protocol version `value`, or the one the module's export `default` names for `null` and
/// `undefined`. `which` is `minimum` or `maximum`.
fn version(
    scope: &Scope<'_>,
    value: HandleValue<'_>,
    default: &'static std::ffi::CStr,
    which: &str,
) -> Result<Version, Thrown> {
    let value = if value.is_null_or_undefined() {
        super::current_export(scope, default)?
    } else {
        scope.root_value(value.get())
    };
    match crate::support::rust_string(scope, value).as_deref() {
        Some("TLSv1" | "TLSv1.1") => Ok(Version::Older),
        Some("TLSv1.2") => Ok(Version::Tls12),
        Some("TLSv1.3") => Ok(Version::Tls13),
        _ => {
            let shown = crate::errors::js_string(scope, value)?;
            let shown = format!("{shown:?}");
            Err(NodeError::new(
                ErrorKind::TypeError,
                "ERR_TLS_INVALID_PROTOCOL_VERSION",
                format!("{shown} is not a valid {which} TLS protocol version"),
            )
            .into())
        }
    }
}

/// The protocol versions of the `secureProtocol` option `method`, the name of an OpenSSL method.
fn method_versions(method: &str) -> Result<(Version, Version), NodeError> {
    let name = method
        .strip_suffix("_client_method")
        .or_else(|| method.strip_suffix("_server_method"))
        .or_else(|| method.strip_suffix("_method"));
    match name {
        Some("TLS" | "SSLv23") => Ok((Version::Older, Version::Tls13)),
        Some("TLSv1_2") => Ok((Version::Tls12, Version::Tls12)),
        Some("TLSv1" | "TLSv1_1") => Ok((Version::Older, Version::Older)),
        Some(old @ ("SSLv2" | "SSLv3")) => Err(NodeError::new(
            ErrorKind::TypeError,
            "ERR_TLS_INVALID_PROTOCOL_METHOD",
            format!("{old} methods disabled"),
        )),
        _ => Err(NodeError::new(
            ErrorKind::TypeError,
            "ERR_TLS_INVALID_PROTOCOL_METHOD",
            format!("Unknown method: {method}"),
        )),
    }
}

/// Whether the keyword or name `keyword` of an OpenSSL cipher string selects `cipher`, one of the
/// suites of TLS 1.2 that sessions support. All of them use ECDHE and AEAD ciphers.
fn selects(keyword: &str, cipher: &Cipher) -> bool {
    let name = cipher.name;
    match keyword {
        "ALL" | "DEFAULT" | "HIGH" | "ECDHE" | "EECDH" | "kECDHE" | "kEECDH" | "TLSv1.2" => true,
        "aRSA" | "RSA" => keyword == "aRSA" && name.contains("-RSA-"),
        "aECDSA" | "ECDSA" => name.contains("-ECDSA-"),
        "AES" | "AESGCM" => name.contains("-AES"),
        "AES128" => name.contains("-AES128-"),
        "AES256" => name.contains("-AES256-"),
        "CHACHA20" => name.contains("-CHACHA20-"),
        "SHA256" => name.ends_with("-SHA256"),
        "SHA384" => name.ends_with("-SHA384"),
        _ => keyword == name || keyword == cipher.standard_name,
    }
}

/// The cipher suites that the OpenSSL cipher string `list` selects, in its order, with those of TLS
/// 1.3 first. Without a suite of TLS 1.3 in the list, all of them are selected. The flag is whether
/// the list only has suites of TLS 1.3. `None` stands for a list that selects no supported suite.
fn parse_ciphers(list: &str) -> Option<(Vec<Cipher>, bool)> {
    let (tls13, others): (Vec<&str>, Vec<&str>) = list
        .split([':', ',', ' '])
        .filter(|item| !item.is_empty())
        .partition(|item| item.starts_with("TLS_") || item.starts_with("!TLS_"));
    let mut selected: Vec<Cipher> = Vec::new();
    if tls13.is_empty() {
        selected.extend(CIPHERS.iter().filter(|cipher| cipher.is_tls13()));
    }
    for name in tls13 {
        match name.strip_prefix('!') {
            Some(excluded) => selected.retain(|cipher| cipher.name != excluded),
            None => selected.extend(
                CIPHERS
                    .iter()
                    .filter(|cipher| cipher.is_tls13() && cipher.name == name),
            ),
        }
    }
    let only_tls13 = others.is_empty();
    let first_older = selected.len();
    let mut excluded: Vec<&str> = Vec::new();
    for item in others {
        if item.starts_with('@') {
            continue;
        }
        let (action, keywords) = match item.as_bytes()[0] {
            action @ (b'!' | b'-' | b'+') => (action, &item[1..]),
            _ => (b' ', item),
        };
        let matching: Vec<Cipher> = CIPHERS
            .iter()
            .filter(|cipher| {
                !cipher.is_tls13() && keywords.split('+').all(|keyword| selects(keyword, cipher))
            })
            .copied()
            .collect();
        let matches = |cipher: &Cipher| matching.iter().any(|other| other.name == cipher.name);
        match action {
            b'!' | b'-' => {
                let mut index = 0;
                selected.retain(|cipher| {
                    index += 1;
                    index <= first_older || !matches(cipher)
                });
                if action == b'!' {
                    excluded.extend(matching.iter().map(|cipher| cipher.name));
                }
            }
            b'+' => {
                let older = selected.split_off(first_older);
                let (moved, kept): (Vec<Cipher>, Vec<Cipher>) =
                    older.into_iter().partition(matches);
                selected.extend(kept.into_iter().chain(moved));
            }
            _ => {
                for cipher in matching {
                    let known = selected.iter().any(|own| own.name == cipher.name);
                    if !known && !excluded.contains(&cipher.name) {
                        selected.push(cipher);
                    }
                }
            }
        }
    }
    let selects_any = if only_tls13 {
        !selected.is_empty()
    } else {
        selected.len() > first_older
    };
    selects_any.then_some((selected, only_tls13))
}

/// `SSL_OP_NO_TLSv1_2` and `SSL_OP_NO_TLSv1_3`, the bits of the `secureOptions` option that
/// disable the versions that sessions support.
const NO_TLS12: i64 = 0x0800_0000;
const NO_TLS13: i64 = 0x2000_0000;

/// The value of `options[name]` unless it is `null` or `undefined`.
fn given<'s>(
    scope: &'s Scope<'_>,
    options: Object<'_>,
    name: &'static std::ffi::CStr,
) -> Result<Option<HandleValue<'s>>, ExnThrown> {
    let value = options.get_property(scope, name)?;
    Ok((!value.is_null_or_undefined()).then_some(value))
}

/// The value of `options[name]` if it is truthy.
fn truthy<'s>(
    scope: &'s Scope<'_>,
    options: Object<'_>,
    name: &'static std::ffi::CStr,
) -> Result<Option<HandleValue<'s>>, ExnThrown> {
    let value = options.get_property(scope, name)?;
    Ok(js::conversion::to_boolean(value).then_some(value))
}

/// The protocol versions that `options` allow.
fn versions(scope: &Scope<'_>, options: Object<'_>) -> Result<(Version, Version), Thrown> {
    let min = options.get_property(scope, c"minVersion")?;
    let max = options.get_property(scope, c"maxVersion")?;
    let mut range = match truthy(scope, options, c"secureProtocol")? {
        Some(method) => {
            let method = String::from_jsval_throwing(scope, method, ())?;
            for version in [min, max] {
                if !version.is_null_or_undefined() {
                    let version = crate::errors::js_string(scope, version)?;
                    return Err(NodeError::new(
                        ErrorKind::TypeError,
                        "ERR_TLS_PROTOCOL_VERSION_CONFLICT",
                        format!(
                            "TLS protocol version {version:?} conflicts with secureProtocol {method:?}"
                        ),
                    )
                    .into());
                }
            }
            method_versions(&method)?
        }
        None => (
            version(scope, min, c"DEFAULT_MIN_VERSION", "minimum")?,
            version(scope, max, c"DEFAULT_MAX_VERSION", "maximum")?,
        ),
    };
    if let Some(bits) = truthy(scope, options, c"secureOptions")? {
        let max = crate::errors::MAX_SAFE_INTEGER;
        let bits = crate::errors::validate_integer(scope, bits, "secureOptions", -max, max)?;
        let bits = bits as i64;
        if bits & NO_TLS13 != 0 {
            range.1 = range.1.min(Version::Tls12);
        }
        if bits & NO_TLS12 != 0 {
            if range.1 == Version::Tls12 {
                range.1 = Version::Older;
            } else {
                range.0 = Version::Tls13;
            }
        }
    }
    Ok(range)
}

/// The certificates that `options` give, each with its key: those of `cert` with those of `key`. A
/// certificate without a key isn't used, and neither is a key without a certificate. As in OpenSSL,
/// a certificate that comes without its issuers gets them from the `ca` option.
fn identities(
    scope: &Scope<'_>,
    options: Object<'_>,
    trust: &TrustSource,
) -> Result<Vec<Identity>, Thrown> {
    let mut chains = Vec::new();
    if let Some(cert) = truthy(scope, options, c"cert")? {
        for cert in one_or_many(scope, cert)? {
            let pem = pem_bytes(scope, cert, "options.cert")?;
            let mut chain = certificate_chain(&pem)
                .map_err(|error| Thrown::from(OpensslError::from(error).throw(scope)))?;
            if let (TrustSource::Custom(trust), 1) = (trust, chain.len()) {
                trust.complete_chain(&mut chain);
            }
            chains.push(chain);
        }
    }
    let mut keys = Vec::new();
    if let Some(key) = truthy(scope, options, c"key")? {
        let shared = options.get_property(scope, c"passphrase")?;
        let list = crate::support::array_elements(scope, key)?;
        let several = list.is_some();
        for key in list.unwrap_or_else(|| vec![key]) {
            let (mut pem, mut passphrase) = (key, shared);
            if let (true, Ok(object)) = (several, Object::from_raw_value(scope, *key)) {
                pem = given(scope, object, c"pem")?.unwrap_or(key);
                passphrase = given(scope, object, c"passphrase")?.unwrap_or(shared);
            }
            let pem = pem_bytes(scope, pem, "options.key")?;
            let passphrase = if passphrase.is_null_or_undefined() {
                None
            } else {
                Some(validate_string(scope, passphrase, "options.passphrase")?)
            };
            keys.push(crate::crypto::tls_private_key(
                scope,
                &pem,
                passphrase.as_deref(),
            )?);
        }
    }
    let mut identities = Vec::new();
    let mut unmatched = false;
    for chain in chains {
        let mut failure = None;
        for key in &keys {
            match Identity::new(chain.clone(), key.clone_key()) {
                Ok(identity) => {
                    identities.push(identity);
                    failure = None;
                    break;
                }
                Err(error) => failure = Some(error),
            }
        }
        match failure {
            Some(IdentityError::Mismatch) => unmatched = true,
            Some(error) => return Err(OpensslError::from(error).throw(scope).into()),
            None => {}
        }
    }
    if unmatched && identities.len() < keys.len() {
        return Err(OpensslError::from(IdentityError::Mismatch)
            .throw(scope)
            .into());
    }
    Ok(identities)
}

/// The certificates and revocation lists that `options` give to verify the peer with.
fn trust(scope: &Scope<'_>, options: Object<'_>) -> Result<TrustSource, Thrown> {
    let allow_partial_chain = truthy(scope, options, c"allowPartialTrustChain")?.is_some();
    let mut crls = Vec::new();
    if let Some(crl) = given(scope, options, c"crl")? {
        for crl in one_or_many(scope, crl)? {
            let pem = pem_bytes(scope, crl, "options.crl")?;
            crls.extend(
                Crl::from_pem(&pem)
                    .ok_or_else(|| crate::crypto::operation_failed("Failed to parse CRL"))?,
            );
        }
    }
    let Some(ca) = truthy(scope, options, c"ca")? else {
        if let Some(pem) = super::replaced_default_certificates() {
            let trust = Trust::from_pem(&[&pem], crls, allow_partial_chain);
            return Ok(TrustSource::Custom(trust));
        }
        // The first call reads `NODE_EXTRA_CA_CERTS`, and prints a warning if that fails.
        platform::tls::extra_certificates();
        return Ok(TrustSource::Default {
            added: Vec::new(),
            crls,
            allow_partial_chain,
        });
    };
    let pems = one_or_many(scope, ca)?
        .into_iter()
        .map(|ca| pem_bytes(scope, ca, "options.ca"))
        .collect::<Result<Vec<_>, _>>()?;
    let pems: Vec<&[u8]> = pems.iter().map(Vec::as_slice).collect();
    Ok(TrustSource::Custom(Trust::from_pem(
        &pems,
        crls,
        allow_partial_chain,
    )))
}

/// The key exchange groups that the `ecdhCurve` option of `options` selects, or `None` for all of
/// them.
fn groups(scope: &Scope<'_>, options: Object<'_>) -> Result<Option<Vec<NamedGroup>>, Thrown> {
    let curve = options.get_property(scope, c"ecdhCurve")?;
    let curve = if curve.is_undefined() {
        super::current_export(scope, c"DEFAULT_ECDH_CURVE")?
    } else {
        curve
    };
    let curve = validate_string(scope, curve, "options.ecdhCurve")?;
    if curve.is_empty() || curve == "auto" {
        return Ok(None);
    }
    let groups: Vec<NamedGroup> = curve.split(':').filter_map(key_exchange_group).collect();
    if groups.is_empty() {
        return Err(crate::crypto::operation_failed("Failed to set ECDH curve").into());
    }
    Ok(Some(groups))
}

/// Check the options that have no effect or aren't supported, as Node.js's `configSecureContext`
/// checks them.
fn check_other_options(scope: &Scope<'_>, options: Object<'_>) -> Result<(), Thrown> {
    if let Some(sigalgs) = given(scope, options, c"sigalgs")? {
        if validate_string(scope, sigalgs, "options.sigalgs")?.is_empty() {
            return Err(NodeError::invalid_arg_value(
                scope,
                "options.sigalgs",
                sigalgs,
                "is invalid",
            )
            .into());
        }
        return Err(unsupported_option("sigalgs").into());
    }
    if given(scope, options, c"pfx")?.is_some() {
        return Err(unsupported_option("pfx").into());
    }
    let mut needs_engine = false;
    for name in [
        c"privateKeyIdentifier",
        c"privateKeyEngine",
        c"clientCertEngine",
    ] {
        if let Some(engine) = given(scope, options, name)? {
            if !engine.is_string() {
                let name = format!("options.{}", name.to_string_lossy());
                let expected = "of type string or one of null or undefined";
                return Err(NodeError::invalid_arg_type(scope, &name, expected, engine).into());
            }
            needs_engine = true;
        }
    }
    if needs_engine {
        return Err(NodeError::new(
            ErrorKind::Error,
            "ERR_CRYPTO_CUSTOM_ENGINE_NOT_SUPPORTED",
            "Custom engines not supported by this OpenSSL",
        )
        .into());
    }
    if let Some(dhparam) = given(scope, options, c"dhparam")? {
        pem_bytes(scope, dhparam, "options.dhparam")?;
    }
    if let Some(context) = given(scope, options, c"sessionIdContext")? {
        validate_string(scope, context, "options.sessionIdContext")?;
    }
    if let Some(keys) = given(scope, options, c"ticketKeys")? {
        let view = crate::errors::validate_buffer(scope, keys, "options.ticketKeys")?;
        if view.byte_length() != 48 {
            let length = scope.root_value(js::value::from_f64(view.byte_length() as f64));
            return Err(NodeError::invalid_arg_value(
                scope,
                "options.ticketKeys",
                length,
                "must be exactly 48 bytes",
            )
            .into());
        }
    }
    if let Some(timeout) = given(scope, options, c"sessionTimeout")? {
        let name = "options.sessionTimeout";
        crate::errors::validate_integer(scope, timeout, name, 0.0, f64::from(i32::MAX))?;
    }
    Ok(())
}

/// The context for `options` from `tls.createSecureContext`, which programs replace to change the
/// options or the context.
pub(super) fn context_for(scope: &Scope<'_>, options: Object<'_>) -> Result<Arc<Context>, Thrown> {
    let options = options.to_jsval_throwing(scope)?;
    let create = super::current_export(scope, c"createSecureContext")?;
    let context = if js::function::is_callable(create) {
        js::Function::call(scope, HandleValue::undefined(), create, &[options])?
    } else {
        create_secure_context(scope, Some(options))?.to_jsval_throwing(scope)?
    };
    context_of(scope, context)
}

/// <https://nodejs.org/api/tls.html#tlscreatesecurecontextoptions>: `dhparam`, `sessionIdContext`,
/// `sessionTimeout`, `ticketKeys`, `honorCipherOrder` and `certificateCompression` have no effect.
/// `pfx`, `sigalgs` and engines aren't supported, and throw.
pub(super) fn create_secure_context<'s>(
    scope: &'s Scope<'_>,
    options: Option<HandleValue<'_>>,
) -> Result<Object<'s>, Thrown> {
    let options = match options.filter(|options| js::conversion::to_boolean(*options)) {
        Some(options) => crate::errors::validate_object(scope, options, "options")?,
        None => Object::new_plain(scope)?,
    };
    let (mut min_version, max_version) = versions(scope, options)?;
    let default_ciphers = super::current_export(scope, c"DEFAULT_CIPHERS")?;
    let ciphers = options.get_property(scope, c"ciphers")?;
    let ciphers = if js::conversion::to_boolean(ciphers) {
        ciphers
    } else if ciphers.is_undefined() || ciphers.is_null() || ciphers.is_string() {
        default_ciphers
    } else {
        // This throws for a value of another type.
        validate_string(scope, ciphers, "options.ciphers")?;
        default_ciphers
    };
    let list = validate_string(scope, ciphers, "options.ciphers")?;
    let ciphers = if list == super::DEFAULT_CIPHERS {
        None
    } else {
        if list.split(':').all(str::is_empty) {
            return Err(NodeError::invalid_arg_value(
                scope,
                "options.ciphers",
                ciphers,
                "is invalid",
            )
            .into());
        }
        let (ciphers, only_tls13) =
            parse_ciphers(&list).ok_or_else(|| Thrown::from(NO_CIPHER_MATCH.throw(scope)))?;
        if only_tls13 && min_version < Version::Tls13 && max_version == Version::Tls13 {
            min_version = Version::Tls13;
        }
        Some(ciphers)
    };
    let trust = trust(scope, options)?;
    let identities = identities(scope, options, &trust)?;
    let groups = groups(scope, options)?;
    check_other_options(scope, options)?;
    new_secure_context(
        scope,
        ContextOptions {
            trust,
            identities,
            min_version,
            max_version,
            ciphers,
            groups,
        },
    )
}

/// A new `SecureContext` with the context that `options` make.
fn new_secure_context<'s>(
    scope: &'s Scope<'_>,
    options: ContextOptions,
) -> Result<Object<'s>, Thrown> {
    let context = secure_context_class::new_instance(scope)?;
    set_context(scope, context, options)?;
    Ok(context)
}

fn set_context(
    scope: &Scope<'_>,
    context: Object<'_>,
    options: ContextOptions,
) -> Result<(), ExnThrown> {
    let native =
        js::class::create_instance_with::<NativeContextImpl>(scope, |_| NativeContextImpl {
            context: Some(Arc::new(Context::new(options))),
        })?;
    context.set_property(scope, c"context", native.as_object())
}

#[core_runtime::jsfunction_class(name = "SecureContext", self_construct)]
pub mod secure_context_class {
    use super::*;

    /// Node.js's internal `SecureContext(secureProtocol, secureOptions, minVersion, maxVersion)`:
    /// a context for these versions that trusts the default certificates.
    #[constructor(length = 4)]
    pub fn init(
        scope: &Scope<'_>,
        this: Object<'_>,
        secure_protocol: Option<HandleValue<'_>>,
        secure_options: Option<HandleValue<'_>>,
        min_version: Option<HandleValue<'_>>,
        max_version: Option<HandleValue<'_>>,
    ) -> Result<(), Thrown> {
        let options = Object::new_plain(scope)?;
        for (name, value) in [
            (c"secureProtocol", secure_protocol),
            (c"secureOptions", secure_options),
            (c"minVersion", min_version),
            (c"maxVersion", max_version),
        ] {
            options.set_property(scope, name, value.unwrap_or(HandleValue::undefined()))?;
        }
        let (min_version, max_version) = versions(scope, options)?;
        let options = ContextOptions {
            trust: trust(scope, options)?,
            identities: Vec::new(),
            min_version,
            max_version,
            ciphers: None,
            groups: None,
        };
        Ok(set_context(scope, this, options)?)
    }
}
