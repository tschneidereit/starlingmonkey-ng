// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `node:tls`. See <https://nodejs.org/api/tls.html>.
//!
//! The sessions are those of [`platform::tls`]. A [`socket`]'s halves are those of the connection
//! below it with a session between (see [`link`]), so TLS runs in this process, also where the host
//! has a TLS implementation of its own.
//!
//! The certificate of a server is verified in two steps, as in Node.js. Its chain is verified during
//! the handshake, which fails if the chain isn't valid and `rejectUnauthorized` isn't `false`.
//! `checkServerIdentity` checks its names afterwards. A socket reads and writes no application data
//! before both succeeded or `rejectUnauthorized` allowed the failure.

mod certificate;
mod connect;
pub(crate) mod context;
mod identity;
pub(crate) mod link;
pub(crate) mod server;
mod sessions;
pub(crate) mod socket;

use std::cell::{Cell, RefCell};

use js::conversion::{FromJSVal, ToJSVal};
use js::error::ExnThrown;
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::Object;
use platform::tls::{CertificateDer, TlsError, CIPHERS};

pub(crate) use certificate::{certificate_object, fingerprint};
pub(crate) use connect::connect;

use crate::errors::{NodeError, Thrown};
use crate::support::Props;

/// The value of `tls.DEFAULT_CIPHERS`, which selects every cipher suite that is supported.
const DEFAULT_CIPHERS: &str = "TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:TLS_AES_128_GCM_SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES256-GCM-SHA384:DHE-RSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-SHA256:DHE-RSA-AES128-SHA256:ECDHE-RSA-AES256-SHA384:DHE-RSA-AES256-SHA384:ECDHE-RSA-AES256-SHA256:DHE-RSA-AES256-SHA256:HIGH:!aNULL:!eNULL:!EXPORT:!DES:!RC4:!MD5:!PSK:!SRP:!CAMELLIA";

js::instance_local! {
    /// Whether the module was created, so that code can have changed its exports.
    static LOADED: Cell<bool> = const { Cell::new(false) };
    /// The PEM text of the certificates that `setDefaultCACertificates` set.
    static DEFAULT_CA: RefCell<Option<Vec<u8>>> = const { RefCell::new(None) };
    /// Whether the instance was resumed from a snapshot.
    static RESUMED: Cell<bool> = const { Cell::new(false) };
    static WARNED_UNAUTHORIZED: Cell<bool> = const { Cell::new(false) };
}

/// The PEM text of the certificates that `setDefaultCACertificates` set, if it was called.
fn replaced_default_certificates() -> Option<Vec<u8>> {
    DEFAULT_CA.with_borrow(Clone::clone)
}

/// The current value of the export `name` of `node:tls`, one of `DEFAULT_CIPHERS`,
/// `DEFAULT_ECDH_CURVE`, `DEFAULT_MIN_VERSION`, `DEFAULT_MAX_VERSION`, `checkServerIdentity` and
/// `createSecureContext`, all of which code can replace. If the module isn't loaded, the functions
/// are `undefined`.
fn current_export<'s>(
    scope: &'s Scope<'_>,
    name: &'static std::ffi::CStr,
) -> Result<HandleValue<'s>, ExnThrown> {
    if LOADED.get() {
        let default = crate::internal_modules::module_default(scope, "node:tls")?;
        return default.get_property(scope, name);
    }
    match name.to_bytes() {
        b"DEFAULT_CIPHERS" => DEFAULT_CIPHERS.to_jsval_throwing(scope),
        b"DEFAULT_ECDH_CURVE" => "auto".to_jsval_throwing(scope),
        b"DEFAULT_MIN_VERSION" => "TLSv1.2".to_jsval_throwing(scope),
        b"DEFAULT_MAX_VERSION" => "TLSv1.3".to_jsval_throwing(scope),
        _ => Ok(HandleValue::undefined()),
    }
}

/// Whether `check` is `tls.checkServerIdentity`.
pub(crate) fn is_default_check(
    scope: &Scope<'_>,
    check: HandleValue<'_>,
) -> Result<bool, ExnThrown> {
    js::comparison::strictly_equal(scope, check, current_export(scope, c"checkServerIdentity")?)
}

/// Whether the environment variable `NODE_TLS_REJECT_UNAUTHORIZED` is `0`, so that connections
/// without the option `rejectUnauthorized` accept any certificate. The first call for which it is emits
/// Node.js's warning.
pub(crate) fn allows_unauthorized(scope: &Scope<'_>) -> Result<bool, ExnThrown> {
    let Some(env) = crate::process::global_process(scope)?.obj(scope, c"env")? else {
        return Ok(false);
    };
    let value = env.get_property(scope, c"NODE_TLS_REJECT_UNAUTHORIZED")?;
    if !crate::support::is_str(scope, value, c"0")? {
        return Ok(false);
    }
    if !WARNED_UNAUTHORIZED.replace(true) {
        crate::process::emit_warning(
            scope,
            "Setting the NODE_TLS_REJECT_UNAUTHORIZED environment variable to '0' makes TLS connections and HTTPS requests insecure by disabling certificate verification.",
            "Warning",
        )?;
    }
    Ok(true)
}

/// An `Error` with `message` and the properties Node.js gives OpenSSL's errors.
fn openssl_error<'s>(
    scope: &'s Scope<'_>,
    message: &str,
    library: &str,
    reason: &str,
    code: &str,
) -> Result<HandleValue<'s>, ExnThrown> {
    let error = js::error::new_error(scope, js::error::JSExnType::JSEXN_ERR, message)?;
    let object = Object::from_jsval_throwing(scope, error, ())?;
    object.set_property(scope, c"library", library)?;
    object.set_property(scope, c"reason", reason)?;
    object.set_property(scope, c"code", code)?;
    Ok(error)
}

/// The error Node.js has for `error`, a failure of a session: that of the peer's certificate chain
/// with OpenSSL's code for it, or an error of OpenSSL's "SSL routines".
fn session_error<'s>(scope: &'s Scope<'_>, error: &TlsError) -> Result<HandleValue<'s>, ExnThrown> {
    match error.to_ssl_error() {
        Some(error) => openssl_error(
            scope,
            &format!("{error}\n"),
            "SSL routines",
            &error.reason,
            &error.code(),
        ),
        None => match error {
            TlsError::Verify(error) => verify_error(scope, error),
            error => {
                js::error::new_error(scope, js::error::JSExnType::JSEXN_ERR, &error.to_string())
            }
        },
    }
}

/// The error of a certificate chain that isn't accepted.
fn verify_error<'s>(
    scope: &'s Scope<'_>,
    error: &platform::tls::VerifyError,
) -> Result<HandleValue<'s>, ExnThrown> {
    let value = js::error::new_error(scope, js::error::JSExnType::JSEXN_ERR, &error.message)?;
    Object::from_jsval_throwing(scope, value, ())?.set_property(scope, c"code", error.code)?;
    Ok(value)
}

/// Throw [`session_error`]'s error for `error`.
pub(crate) fn throw_session_error(scope: &Scope<'_>, error: &TlsError) -> ExnThrown {
    match session_error(scope, error) {
        Ok(error) => js::exception::throw_value(scope, error),
        Err(thrown) => thrown,
    }
}

/// `certificate` in PEM, as OpenSSL writes it.
fn to_pem(certificate: &CertificateDer<'_>) -> String {
    let encoded = web_globals::base64::encode(certificate, false).unwrap_or_default();
    let mut pem = String::with_capacity(encoded.len() + encoded.len() / 64 + 64);
    pem.push_str("-----BEGIN CERTIFICATE-----\n");
    for start in (0..encoded.len()).step_by(64) {
        pem.push_str(&encoded[start..encoded.len().min(start + 64)]);
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----");
    pem
}

/// The keys of the arrays that `getCACertificates` returns, which are the same for each call.
static BUNDLED_KEY: u8 = 0;
static SYSTEM_KEY: u8 = 0;
/// The second key of these two is for an instance resumed from a snapshot, whose
/// `NODE_EXTRA_CA_CERTS` can be another one.
static EXTRA_KEYS: [u8; 2] = [0; 2];
static DEFAULT_KEYS: [u8; 2] = [0; 2];

/// The frozen array of `certificates` in PEM, created on the first call for `key` in a global.
fn certificate_array<'s>(
    scope: &'s Scope<'_>,
    key: &'static u8,
    certificates: impl Fn() -> Vec<String>,
) -> Result<Object<'s>, ExnThrown> {
    js::class::get_or_init_shared_object(scope, std::ptr::from_ref(key).addr(), |scope| {
        let certificates = certificates();
        let certificates: Vec<&str> = certificates.iter().map(String::as_str).collect();
        let array = js::Array::with_contents(scope, &certificates)?;
        array.freeze(scope)?;
        Ok(*array)
    })
}

fn bundled_pems() -> Vec<String> {
    platform::tls::bundled_certificates()
        .iter()
        .map(to_pem)
        .collect()
}

fn extra_pems() -> Vec<String> {
    platform::tls::extra_certificates()
        .iter()
        .map(to_pem)
        .collect()
}

/// Forget the sessions and the lists of certificates that a snapshot holds, which an instance
/// resumed from it calls.
pub(crate) fn on_resume() {
    RESUMED.set(true);
    sessions::clear();
}

#[core_runtime::jsmodule(node_args, name = "node:tls", default_namespace)]
pub mod module {
    use super::*;

    pub use super::context::secure_context_class as SecureContext;
    pub use super::server::server_class as Server;
    pub use super::socket::tls_socket_class as TLSSocket;

    /// <https://nodejs.org/api/tls.html#tlsconnectoptions-callback>
    pub fn connect<'s>(
        scope: &'s Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::connect(scope, &args)
    }

    /// <https://nodejs.org/api/tls.html#tlscreatesecurecontextoptions>
    #[function(length = 1)]
    pub fn create_secure_context<'s>(
        scope: &'s Scope<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::context::create_secure_context(scope, options)
    }

    /// <https://nodejs.org/api/tls.html#tlscreateserveroptions-secureconnectionlistener>
    #[function(length = 2)]
    pub fn create_server<'s>(
        scope: &'s Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        let class = super::server::server_class::class_constructor(scope)?;
        let args: Vec<HandleValue<'_>> =
            args.iter().map(|arg| scope.root_value(arg.get())).collect();
        js::Function::construct(scope, class, &args)
    }

    /// <https://nodejs.org/api/tls.html#tlscheckserveridentityhostname-cert>
    pub fn check_server_identity<'s>(
        scope: &'s Scope<'_>,
        hostname: HandleValue<'_>,
        cert: HandleValue<'_>,
    ) -> Result<HandleValue<'s>, Thrown> {
        super::identity::check_server_identity(scope, hostname, cert)
    }

    /// `tls.convertALPNProtocols(protocols, out)`: set `out.ALPNProtocols` to a `Buffer` of
    /// `protocols` in the format of the protocol.
    #[function(name = "convertALPNProtocols")]
    pub fn convert_alpn_protocols(
        scope: &Scope<'_>,
        protocols: HandleValue<'_>,
        out: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        if let Some(protocols) = super::connect::alpn_protocols(scope, protocols)? {
            let out = Object::from_jsval_throwing(scope, out, ())?;
            super::connect::set_alpn_buffer(scope, out, &protocols)?;
        }
        Ok(())
    }

    /// <https://nodejs.org/api/tls.html#tlsgetciphers>: the names of the cipher suites that are
    /// supported, fewer than OpenSSL's.
    pub fn get_ciphers<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
        let mut names: Vec<String> = CIPHERS
            .iter()
            .map(|cipher| cipher.name.to_ascii_lowercase())
            .collect();
        names.sort_unstable();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        Ok(*js::Array::with_contents(scope, &names)?)
    }

    /// `tls.getCertificateCompressionAlgorithms()`: an empty array, since none is supported.
    pub fn get_certificate_compression_algorithms<'s>(
        scope: &'s Scope<'_>,
    ) -> Result<Object<'s>, ExnThrown> {
        Ok(*js::Array::new(scope, 0)?)
    }

    /// <https://nodejs.org/api/tls.html#tlsgetcacertificatestype>: the runtime can't read the
    /// certificates of the system, so `system` gives an empty array.
    #[function(name = "getCACertificates", length = 0)]
    pub fn get_ca_certificates<'s>(
        scope: &'s Scope<'_>,
        kind: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let kind = kind.filter(|kind| !kind.is_undefined());
        let name = match kind {
            Some(kind) => crate::errors::validate_string(scope, kind, "type")?,
            None => "default".to_string(),
        };
        let resumed = usize::from(RESUMED.get());
        Ok(match name.as_str() {
            "default" => match super::replaced_default_certificates() {
                Some(pem) => {
                    let pems: Vec<String> = platform::tls::certificate_chain(&pem)
                        .unwrap_or_default()
                        .iter()
                        .map(to_pem)
                        .collect();
                    let pems: Vec<&str> = pems.iter().map(String::as_str).collect();
                    let array = js::Array::with_contents(scope, &pems)?;
                    array.freeze(scope)?;
                    *array
                }
                None => certificate_array(scope, &DEFAULT_KEYS[resumed], || {
                    let mut pems = bundled_pems();
                    pems.extend(extra_pems());
                    pems
                })?,
            },
            "bundled" => certificate_array(scope, &BUNDLED_KEY, bundled_pems)?,
            "system" => certificate_array(scope, &SYSTEM_KEY, Vec::new)?,
            "extra" => certificate_array(scope, &EXTRA_KEYS[resumed], extra_pems)?,
            _ => {
                let kind = kind.unwrap_or(HandleValue::undefined());
                return Err(NodeError::invalid_arg_value(scope, "type", kind, "is invalid").into());
            }
        })
    }

    /// <https://nodejs.org/api/tls.html#tlssetdefaultcacertificatescerts>: connections of
    /// `node:tls` without the `ca` option trust only `certs` from now on. The requests that the
    /// host's HTTP client sends aren't affected.
    #[function(name = "setDefaultCACertificates")]
    pub fn set_default_ca_certificates(
        scope: &Scope<'_>,
        certs: HandleValue<'_>,
    ) -> Result<(), Thrown> {
        let Some(certs) = crate::support::array_elements(scope, certs)? else {
            return Err(
                NodeError::invalid_arg_type(scope, "certs", "an instance of Array", certs).into(),
            );
        };
        let mut pem = Vec::new();
        for (index, cert) in certs.into_iter().enumerate() {
            if cert.is_string() {
                pem.extend(String::from_jsval_throwing(scope, cert, ())?.into_bytes());
            } else if let Some(view) = js::ArrayBufferView::from_value(scope, cert) {
                pem.extend(view.copy_bytes(scope)?);
            } else {
                return Err(NodeError::invalid_arg_type(
                    scope,
                    &format!("certs[{index}]"),
                    "of type string or an instance of ArrayBufferView",
                    cert,
                )
                .into());
            }
            pem.push(b'\n');
        }
        if !pem.is_empty() && platform::tls::certificate_chain(&pem).is_err() {
            let message = "No valid certificates found in the provided array";
            return Err(crate::crypto::operation_failed(message).into());
        }
        DEFAULT_CA.with_borrow_mut(|certs| *certs = Some(pem));
        Ok(())
    }
}

/// Register `node:tls` with `rootCertificates`.
pub(crate) fn register_module(scope: &Scope<'_>, name: &'static str) -> bool {
    let roots = certificate_array(scope, &BUNDLED_KEY, bundled_pems)
        .and_then(|roots| roots.to_jsval_throwing(scope));
    let Ok(roots) = roots else {
        return false;
    };
    let overrides = [("rootCertificates", roots)];
    if !crate::stub::register_implemented_with::<module::js_module>(scope, name, &overrides) {
        return false;
    }
    LOADED.set(true);
    // Node.js defines `rootCertificates` as an accessor without a setter.
    let fixed = || -> Result<(), ExnThrown> {
        let flags = js::class_spec::JSPROP_ENUMERATE
            | js::class_spec::JSPROP_READONLY
            | js::class_spec::JSPROP_PERMANENT;
        let exports = crate::internal_modules::module_default(scope, name)?;
        exports.define_property(scope, c"rootCertificates", roots, flags as u32)
    };
    fixed().is_ok()
}

/// `_tls_common`, the deprecated module with the functions `node:tls` has for contexts.
#[core_runtime::jsmodule(node_args, name = "node:_tls_common", default_namespace)]
pub mod tls_common {
    use super::*;

    pub use super::context::secure_context_class as SecureContext;

    /// `tls.createSecureContext(options)`.
    #[function(length = 1)]
    pub fn create_secure_context<'s>(
        scope: &'s Scope<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::context::create_secure_context(scope, options)
    }
}

/// `_tls_wrap`, the deprecated module with the classes of `node:tls`.
#[core_runtime::jsmodule(node_args, name = "node:_tls_wrap", default_namespace)]
pub mod tls_wrap {
    use super::*;

    pub use super::server::server_class as Server;
    pub use super::socket::tls_socket_class as TLSSocket;

    /// `tls.connect(...)`.
    pub fn connect<'s>(
        scope: &'s Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::connect(scope, &args)
    }

    /// `tls.createServer(options, listener)`.
    #[function(length = 2)]
    pub fn create_server<'s>(
        scope: &'s Scope<'_>,
        args: RestArgs<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        super::module::create_server(scope, args)
    }
}

/// Register the classes of `node:tls` on `global`.
pub(crate) fn register_classes(scope: &Scope<'_>, global: Object<'_>) -> Result<(), ExnThrown> {
    context::NativeContext::add_to_global(scope, global);
    socket::TlsHandle::add_to_global(scope, global);
    link::StreamWrite::add_to_global(scope, global);
    socket::TlsSocketState::add_to_global(scope, global);
    server::TlsServerState::add_to_global(scope, global);
    context::secure_context_class::register(scope)?;
    socket::tls_socket_class::register(scope)?;
    server::server_class::register(scope)?;
    Ok(())
}
