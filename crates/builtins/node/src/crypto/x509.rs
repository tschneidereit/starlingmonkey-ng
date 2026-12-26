// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `X509Certificate`, whose fields and checks are those of [`platform::tls::Certificate`].

use std::net::IpAddr;
use std::rc::Rc;

use js::conversion::{FromJSVal, ToJSVal};
use js::error::{ExnThrown, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::structured_clone::CloneableClass;
use js::Object;
use platform::tls::{signed_parts, Certificate, CertificateDer, Date, HostFlags};
use web_globals::crypto::asymmetric::PublicKey;

use super::key_encoding::{certificate_pem, read_certificate};
use super::keys::{key_object, new_asymmetric_key, AsymmetricKey};
use super::OpensslError;
use crate::errors::{validate_boolean, validate_plain_object, validate_string, ErrorKind};
use crate::errors::{NodeError, Thrown};

/// The public key of a certificate can't be parsed or isn't supported.
const DECODE_ERROR: OpensslError = OpensslError {
    number: "03000072",
    library: "digital envelope routines",
    reason: "decode error",
    code: "ERR_OSSL_EVP_DECODE_ERROR",
};

/// A certificate and its DER encoding.
struct ParsedCertificate {
    der: CertificateDer<'static>,
    certificate: Certificate,
}

impl ParsedCertificate {
    fn new(der: CertificateDer<'static>) -> Option<Rc<Self>> {
        let certificate = Certificate::parse(&der).ok()?;
        Some(Rc::new(ParsedCertificate { der, certificate }))
    }

    fn public_key(&self) -> Result<PublicKey, OpensslError> {
        PublicKey::from_spki(self.certificate.public_key_der()).ok_or(DECODE_ERROR)
    }

    /// Whether the certificate has a signature that the private key of `key` made.
    fn is_signed_by(&self, key: &PublicKey) -> bool {
        let parts = signed_parts(&self.der).ok();
        self.certificate.signs_algorithm()
            && parts.is_some_and(|parts| {
                key.verify_with_algorithm(parts.algorithm, parts.signed, parts.signature)
            })
    }
}

/// See <https://nodejs.org/api/crypto.html#class-x509certificate>. The getters whose values are
/// objects return the same object each time.
#[core_runtime::jsclass(
    name = "X509Certificate",
    hidden,
    invalid_this = "crate::errors::invalid_this"
)]
pub struct X509Certificate {
    /// The certificate, which every instance has.
    #[no_trace]
    parsed: Option<Rc<ParsedCertificate>>,
    /// The next certificate of the chain that a peer sent.
    issuer: Option<Heap<X509CertificateImpl>>,
    raw: Option<Heap<js::object::Object>>,
    public_key: Option<Heap<js::object::Object>>,
    not_before: Option<Heap<js::date::Date>>,
    not_after: Option<Heap<js::date::Date>>,
    key_usage: Option<Heap<js::object::Object>>,
}

impl X509CertificateImpl {
    fn new(parsed: Rc<ParsedCertificate>) -> Self {
        X509CertificateImpl {
            parsed: Some(parsed),
            ..Default::default()
        }
    }
}

/// `value`, or `undefined` if there is none.
fn or_undefined<'s>(
    scope: &'s Scope<'_>,
    value: Option<impl ToJSVal<'s>>,
) -> Result<HandleValue<'s>, ExnThrown> {
    value.map_or(Ok(HandleValue::undefined()), |value| {
        value.to_jsval_throwing(scope)
    })
}

fn date<'s>(scope: &'s Scope<'_>, date: &Date) -> Result<js::Date<'s>, ExnThrown> {
    js::Date::new(scope, date.timestamp as f64 * 1000.0)
}

/// `ERR_INVALID_ARG_VALUE` for a name that can't be compared with those of a certificate.
fn invalid_name() -> NodeError {
    NodeError::new(
        ErrorKind::TypeError,
        "ERR_INVALID_ARG_VALUE",
        "Invalid name",
    )
    .native()
}

/// The argument `value`, named `name`, and the flags in `options`, checked as Node.js's `getFlags`
/// checks them.
fn name_and_flags(
    scope: &Scope<'_>,
    value: HandleValue<'_>,
    name: &str,
    options: Option<HandleValue<'_>>,
) -> Result<(String, HostFlags), Thrown> {
    let value = validate_string(scope, value, name)?;
    let mut flags = HostFlags {
        check_subject: None,
        wildcards: true,
        partial_wildcards: true,
        multi_label_wildcards: false,
        single_label_subdomains: false,
    };
    let Some(options) = options.filter(|options| !options.is_undefined()) else {
        return Ok((value, flags));
    };
    let options = validate_plain_object(scope, options, "options", false)?;
    let subject = options.get_property(scope, c"subject")?;
    let booleans = [
        (c"wildcards", &mut flags.wildcards),
        (c"partialWildcards", &mut flags.partial_wildcards),
        (c"multiLabelWildcards", &mut flags.multi_label_wildcards),
        (c"singleLabelSubdomains", &mut flags.single_label_subdomains),
    ];
    let mut values = Vec::with_capacity(booleans.len());
    for (option, flag) in booleans {
        values.push((option, options.get_property(scope, option)?, flag));
    }
    let subject_name = if subject.is_undefined() {
        "default".to_string()
    } else {
        validate_string(scope, subject, "options.subject")?
    };
    for (option, value, flag) in values {
        if !value.is_undefined() {
            let label = format!("options.{}", option.to_string_lossy());
            *flag = validate_boolean(scope, value, &label)?;
        }
    }
    flags.check_subject = match subject_name.as_str() {
        "default" => None,
        "always" => Some(true),
        "never" => Some(false),
        _ => {
            let label = "options.subject";
            return Err(NodeError::invalid_arg_value(scope, label, subject, "is invalid").into());
        }
    };
    Ok((value, flags))
}

/// `name` without a NUL at its end, which OpenSSL ignores, or an error if it has another one.
fn without_nul(name: &str) -> Result<&str, NodeError> {
    let name = match name.strip_suffix('\0') {
        Some(rest) if !rest.is_empty() => rest,
        _ => name,
    };
    if name.contains('\0') {
        return Err(invalid_name());
    }
    Ok(name)
}

/// The public or private key in the argument `key`, a `KeyObject` that is private if `private` is
/// true.
fn key_argument(
    scope: &Scope<'_>,
    key: HandleValue<'_>,
    private: bool,
) -> Result<AsymmetricKey, Thrown> {
    let object = key_object(scope, key).ok_or_else(|| {
        NodeError::invalid_arg_type(scope, "pkey", "an instance of KeyObject", key)
    })?;
    object
        .asymmetric_key()
        .filter(|key| matches!(key, AsymmetricKey::Private(_)) == private)
        .ok_or_else(|| NodeError::invalid_arg_value(scope, "pkey", key, "is invalid").into())
}

impl X509Certificate<'_> {
    fn parsed(&self) -> Rc<ParsedCertificate> {
        let parsed = self.data().parsed.clone();
        parsed.expect("the constructors set the certificate")
    }
}

#[core_runtime::jsmethods(node_args)]
impl X509Certificate {
    /// <https://nodejs.org/api/crypto.html#new-x509certificatebuffer>
    #[constructor(length = 1)]
    pub fn create(scope: &Scope<'_>, buffer: Option<HandleValue<'_>>) -> Result<Self, Thrown> {
        let buffer = buffer.unwrap_or(HandleValue::undefined());
        let bytes = if buffer.is_string() {
            String::from_jsval_throwing(scope, buffer, ())?.into_bytes()
        } else {
            let view = js::ArrayBufferView::from_value(scope, buffer).ok_or_else(|| {
                let expected = "of type string or an instance of Buffer, TypedArray, or DataView";
                NodeError::invalid_arg_type(scope, "buffer", expected, buffer)
            })?;
            view.copy_bytes(scope)?
        };
        let parsed = read_certificate(&bytes).map_err(|error| error.throw(scope, false))?;
        let parsed = ParsedCertificate::new(parsed).expect("the certificate was parsed before");
        Ok(X509CertificateImpl::new(parsed))
    }

    /// <https://nodejs.org/api/crypto.html#x509subject>: `undefined` if the name is empty.
    #[getter]
    pub fn subject<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        let subject = Some(self.parsed().certificate.subject_text());
        or_undefined(scope, subject.filter(|subject| !subject.is_empty()))
    }

    /// <https://nodejs.org/api/crypto.html#x509subjectaltname>
    #[getter]
    pub fn subject_alt_name<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        or_undefined(scope, self.parsed().certificate.subject_alt_name())
    }

    /// <https://nodejs.org/api/crypto.html#x509issuer>: `undefined` if the name is empty.
    #[getter]
    pub fn issuer<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        let issuer = Some(self.parsed().certificate.issuer_text());
        or_undefined(scope, issuer.filter(|issuer| !issuer.is_empty()))
    }

    /// <https://nodejs.org/api/crypto.html#x509issuercertificate>: the next certificate that a peer
    /// sent, for the certificates that `tls.TLSSocket` returns.
    #[getter]
    pub fn issuer_certificate<'r>(
        &self,
        scope: &'r Scope<'_>,
    ) -> Result<HandleValue<'r>, ExnThrown> {
        let issuer = self.data().issuer.get(scope);
        or_undefined(scope, issuer.map(|issuer| issuer.as_object()))
    }

    /// <https://nodejs.org/api/crypto.html#x509infoaccess>
    #[getter]
    pub fn info_access<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        let parsed = self.parsed();
        let access = parsed.certificate.info_access().map(|entries| {
            let entries = entries.iter();
            let lines = entries.map(|(method, location)| format!("{method} - {location}"));
            lines.collect::<Vec<_>>().join("\n")
        });
        or_undefined(scope, access)
    }

    /// <https://nodejs.org/api/crypto.html#x509validfrom>
    #[getter]
    pub fn valid_from(&self) -> String {
        self.parsed().certificate.not_before().text.clone()
    }

    /// <https://nodejs.org/api/crypto.html#x509validto>
    #[getter]
    pub fn valid_to(&self) -> String {
        self.parsed().certificate.not_after().text.clone()
    }

    /// <https://nodejs.org/api/crypto.html#x509validfromdate>
    #[getter]
    pub fn valid_from_date<'r>(&self, scope: &'r Scope<'_>) -> Result<Object<'r>, ExnThrown> {
        if let Some(value) = self.data().not_before.get(scope) {
            return Ok(*value);
        }
        let value = date(scope, self.parsed().certificate.not_before())?;
        self.data_mut().not_before.set(value);
        Ok(*value)
    }

    /// <https://nodejs.org/api/crypto.html#x509validtodate>
    #[getter]
    pub fn valid_to_date<'r>(&self, scope: &'r Scope<'_>) -> Result<Object<'r>, ExnThrown> {
        if let Some(value) = self.data().not_after.get(scope) {
            return Ok(*value);
        }
        let value = date(scope, self.parsed().certificate.not_after())?;
        self.data_mut().not_after.set(value);
        Ok(*value)
    }

    /// <https://nodejs.org/api/crypto.html#x509fingerprint>
    #[getter]
    pub fn fingerprint(&self) -> String {
        crate::tls::fingerprint("sha1", &self.parsed().der)
    }

    /// <https://nodejs.org/api/crypto.html#x509fingerprint256>
    #[getter]
    pub fn fingerprint256(&self) -> String {
        crate::tls::fingerprint("sha256", &self.parsed().der)
    }

    /// <https://nodejs.org/api/crypto.html#x509fingerprint512>
    #[getter]
    pub fn fingerprint512(&self) -> String {
        crate::tls::fingerprint("sha512", &self.parsed().der)
    }

    /// <https://nodejs.org/api/crypto.html#x509keyusage>: the identifiers of the extended key usages.
    #[getter]
    pub fn key_usage<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        if let Some(usages) = self.data().key_usage.get(scope) {
            return usages.to_jsval_throwing(scope);
        }
        let Some(usages) = self.parsed().certificate.extended_key_usage() else {
            return Ok(HandleValue::undefined());
        };
        let usages: Vec<&str> = usages.iter().map(String::as_str).collect();
        let usages = js::Array::with_contents(scope, &usages)?;
        self.data_mut().key_usage.set(*usages);
        usages.to_jsval_throwing(scope)
    }

    /// <https://nodejs.org/api/crypto.html#x509serialnumber>
    #[getter]
    pub fn serial_number(&self) -> String {
        self.parsed().certificate.serial_number()
    }

    /// <https://nodejs.org/api/crypto.html#x509signaturealgorithm>
    #[getter]
    pub fn signature_algorithm<'r>(
        &self,
        scope: &'r Scope<'_>,
    ) -> Result<HandleValue<'r>, ExnThrown> {
        or_undefined(scope, self.parsed().certificate.signature_algorithm())
    }

    /// <https://nodejs.org/api/crypto.html#x509signaturealgorithmoid>
    #[getter]
    pub fn signature_algorithm_oid(&self) -> String {
        self.parsed().certificate.signature_algorithm_id()
    }

    /// <https://nodejs.org/api/crypto.html#x509raw>
    #[getter]
    pub fn raw<'r>(&self, scope: &'r Scope<'_>) -> Result<Object<'r>, ExnThrown> {
        if let Some(raw) = self.data().raw.get(scope) {
            return Ok(raw);
        }
        let raw = crate::buffer::new_buffer(scope, &self.parsed().der)?;
        self.data_mut().raw.set(raw);
        Ok(raw)
    }

    /// <https://nodejs.org/api/crypto.html#x509publickey>
    #[getter]
    pub fn public_key<'r>(&self, scope: &'r Scope<'_>) -> Result<Object<'r>, Thrown> {
        if let Some(key) = self.data().public_key.get(scope) {
            return Ok(key);
        }
        let key = self.parsed().public_key();
        let key = key.map_err(|error| error.throw(scope, false))?;
        let key = new_asymmetric_key(scope, AsymmetricKey::Public(Rc::new(key)))?;
        self.data_mut().public_key.set(key);
        Ok(key)
    }

    /// <https://nodejs.org/api/crypto.html#x509tostring>: the certificate in PEM format.
    #[method]
    pub fn to_string(&self) -> Result<String, js::error::OutOfMemory> {
        certificate_pem(&self.parsed().der).ok_or(js::error::OutOfMemory)
    }

    /// <https://nodejs.org/api/crypto.html#x509tojson>
    #[method(name = "toJSON")]
    pub fn to_json<'r>(&self, scope: &'r Scope<'_>) -> Result<HandleValue<'r>, ExnThrown> {
        js::Function::call_by_name(scope, self.handle(), c"toString", js::function::EmptyArgs)
    }

    /// <https://nodejs.org/api/crypto.html#x509ca>
    #[getter]
    pub fn ca(&self) -> bool {
        self.parsed().certificate.is_ca()
    }

    /// <https://nodejs.org/api/crypto.html#x509checkhostname-options>
    #[method(length = 2)]
    pub fn check_host<'r>(
        &self,
        scope: &'r Scope<'_>,
        name: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'r>, Thrown> {
        let (name, flags) = name_and_flags(scope, name, "name", options)?;
        let name = without_nul(&name)?;
        Ok(or_undefined(
            scope,
            self.parsed().certificate.matching_host(name, flags),
        )?)
    }

    /// <https://nodejs.org/api/crypto.html#x509checkemailemail-options>
    #[method(length = 2)]
    pub fn check_email<'r>(
        &self,
        scope: &'r Scope<'_>,
        email: HandleValue<'r>,
        options: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'r>, Thrown> {
        let (address, flags) = name_and_flags(scope, email, "email", options)?;
        let address = without_nul(&address)?;
        let certificate = &self.parsed().certificate;
        let matches = certificate.matches_email(address, flags.check_subject);
        Ok(if matches {
            email
        } else {
            HandleValue::undefined()
        })
    }

    /// <https://nodejs.org/api/crypto.html#x509checkipip>: the options are checked too, but have no
    /// effect.
    #[method(name = "checkIP", length = 2)]
    pub fn check_ip<'r>(
        &self,
        scope: &'r Scope<'_>,
        ip: HandleValue<'r>,
        options: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'r>, Thrown> {
        let (address, _) = name_and_flags(scope, ip, "ip", options)?;
        let address: IpAddr = address.parse().map_err(|_| invalid_name())?;
        let matches = self.parsed().certificate.matches_ip(address);
        Ok(if matches {
            ip
        } else {
            HandleValue::undefined()
        })
    }

    /// <https://nodejs.org/api/crypto.html#x509checkissuedothercert>
    #[method(length = 1)]
    pub fn check_issued(
        &self,
        scope: &Scope<'_>,
        other: Option<HandleValue<'_>>,
    ) -> Result<bool, Thrown> {
        let other = other.unwrap_or(HandleValue::undefined());
        let issuer = x509_certificate(scope, other).ok_or_else(|| {
            let expected = "an instance of X509Certificate";
            NodeError::invalid_arg_type(scope, "otherCert", expected, other)
        })?;
        let issuer = issuer.parsed();
        Ok(self.parsed().certificate.issued_by(&issuer.certificate))
    }

    /// <https://nodejs.org/api/crypto.html#x509checkprivatekeyprivatekey>
    #[method(length = 1)]
    pub fn check_private_key(
        &self,
        scope: &Scope<'_>,
        key: Option<HandleValue<'_>>,
    ) -> Result<bool, Thrown> {
        let key = key_argument(scope, key.unwrap_or(HandleValue::undefined()), true)?;
        let own = self.parsed().public_key();
        Ok(own.is_ok_and(|own| own == *key.public_key()))
    }

    /// <https://nodejs.org/api/crypto.html#x509verifypublickey>: only checks the signature.
    #[method(length = 1)]
    pub fn verify(&self, scope: &Scope<'_>, key: Option<HandleValue<'_>>) -> Result<bool, Thrown> {
        let key = key_argument(scope, key.unwrap_or(HandleValue::undefined()), false)?;
        Ok(self.parsed().is_signed_by(&key.public_key()))
    }

    /// <https://nodejs.org/api/crypto.html#x509tolegacyobject>: the object that
    /// `tlsSocket.getPeerCertificate()` returns.
    #[method]
    pub fn to_legacy_object<'r>(&self, scope: &'r Scope<'_>) -> Result<Object<'r>, ExnThrown> {
        crate::tls::certificate_object(scope, &self.parsed().der)
    }
}

/// `value` as an `X509Certificate`, if it is one.
pub(crate) fn x509_certificate<'s>(
    scope: &'s Scope<'_>,
    value: HandleValue<'_>,
) -> Option<X509Certificate<'s>> {
    let object = Object::from_raw_value(scope, *value).ok()?;
    object.cast::<X509Certificate>().ok()
}

/// The `X509Certificate` of the first certificate of `chain`, each of which has the next one as its
/// `issuerCertificate`. Returns `None` if `chain` is empty. A certificate that can't be parsed ends the
/// chain.
pub(crate) fn certificate_chain<'s>(
    scope: &'s Scope<'_>,
    chain: &[CertificateDer<'static>],
) -> Result<Option<Object<'s>>, ExnThrown> {
    let parsed = chain.iter().cloned().map_while(ParsedCertificate::new);
    let parsed: Vec<_> = parsed.collect();
    let mut issuer: Option<X509Certificate<'s>> = None;
    for parsed in parsed.into_iter().rev() {
        let certificate = js::class::create_instance_with::<X509CertificateImpl>(scope, |_| {
            X509CertificateImpl::new(parsed)
        })?;
        if let Some(issuer) = issuer {
            certificate.data_mut().issuer.set(issuer);
        }
        issuer = Some(certificate);
    }
    Ok(issuer.map(|certificate| certificate.as_object()))
}

/// Clones an `X509Certificate` without its `issuerCertificate`, as Node.js does.
static CLONEABLE: CloneableClass = CloneableClass {
    serialize: |scope, object| {
        let value = scope.root_value(object.as_value());
        Some(x509_certificate(scope, value)?.parsed().der.to_vec())
    },
    deserialize: |scope, data| {
        let certificate = certificate_chain(scope, &[CertificateDer::from(data.to_vec())])?;
        certificate.ok_or(ExnThrown)
    },
};

/// The properties that `util.inspect` shows, in this order.
const INSPECTED: [&std::ffi::CStr; 15] = [
    c"subject",
    c"subjectAltName",
    c"issuer",
    c"infoAccess",
    c"validFrom",
    c"validTo",
    c"validFromDate",
    c"validToDate",
    c"fingerprint",
    c"fingerprint256",
    c"fingerprint512",
    c"keyUsage",
    c"serialNumber",
    c"signatureAlgorithm",
    c"signatureAlgorithmOid",
];

/// `X509Certificate.prototype[util.inspect.custom](depth, options)`: `X509Certificate` followed by
/// [`INSPECTED`], or the certificate itself if `depth` is negative.
fn inspect_certificate(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if crate::inspect::below_depth(args.get(0)) {
        return Ok(args.this());
    }
    let this = Object::from_raw_value(scope, args.this()).map_err(|error| error.throw(scope))?;
    let shown = Object::new_plain(scope)?;
    for name in INSPECTED {
        shown.set_property(scope, name, this.get_property(scope, name)?)?;
    }
    crate::inspect::named_inspection(scope, "X509Certificate", shown, args.get(1))
}

/// Register the class, and make `structuredClone` clone its instances.
pub(super) fn register_classes(scope: &Scope<'_>, global: Object<'_>) -> Result<(), ExnThrown> {
    X509Certificate::add_to_global(scope, global);
    js::structured_clone::register_cloneable_class(&CLONEABLE);
    let proto = js::class::get_prototype_object_for::<X509CertificateImpl>(scope)
        .expect("X509Certificate was registered above");
    crate::inspect::define_custom_inspect(scope, proto, inspect_certificate)
}

/// `internal/crypto/x509`'s `isX509Certificate(value)`.
pub(crate) fn is_x509_certificate(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let is_certificate = x509_certificate(scope, args.get(0)).is_some();
    Ok(js::value::from_bool(is_certificate))
}
