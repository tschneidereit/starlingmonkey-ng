// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! `node:http2`. See <https://nodejs.org/api/http2.html>.
//!
//! [`engine`] has the protocol, without I/O. An `Http2Session` (see [`session`]) connects it to a
//! `net.Socket`, a `tls.TLSSocket` or another duplex stream (see [`connection`]), and its streams
//! are `Http2Stream`s (see [`stream`] and [`server_stream`]). [`compat`] has the requests and
//! responses with the interface of `node:http`, and [`served`] the requests that the runtime's
//! host received.

mod client;
mod compat;
mod connection;
mod constants;
// Public for `tests/http2_engine.rs` only.
#[doc(hidden)]
pub mod engine;
mod errors;
mod headers;
#[doc(hidden)]
pub mod hpack;
mod messaging;
mod proxy;
mod served;
mod server;
mod server_stream;
mod session;
mod settings;
mod stream;
mod timer;

use fetch_event::fetch_event::FetchEvent;
use js::conversion::ToJSVal;
use js::error::{ExnThrown, ThrowException};
use js::gc::scope::Scope;
use js::prelude::HandleValue;
use js::{Function, Object};

use crate::errors::Thrown;
pub(crate) use connection::{received, take_held};

pub(crate) use session::K_SOCKET;

/// The constructor of `Http2Session`.
pub(crate) fn session_constructor<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
    session::http2_session_class::class_constructor(scope)
}

/// The constructor of `ServerHttp2Session`.
pub(crate) fn server_session_constructor<'s>(
    scope: &'s Scope<'_>,
) -> Result<Object<'s>, ExnThrown> {
    session::server_session_class::class_constructor(scope)
}

/// The constructor of `Http2Stream`.
pub(crate) fn stream_constructor<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
    stream::http2_stream_class::class_constructor(scope)
}

/// The constructor of `NghttpError`.
pub(crate) fn nghttp_error_constructor<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
    errors::nghttp_error_class::class_constructor(scope)
}

/// Whether `server` is an HTTP/2 server.
pub(crate) fn is_server(scope: &Scope<'_>, server: Object<'_>) -> Result<bool, ExnThrown> {
    Ok(server::try_state_of(scope, server)?.is_some())
}

/// Serve the request of `event`, whose URL is `url`, with `server`, an HTTP/2 server.
pub(crate) fn serve(
    scope: &Scope<'_>,
    server: Object<'_>,
    event: FetchEvent<'_>,
    url: &url::Url,
) -> Result<(), ExnThrown> {
    served::serve(scope, server, event, url)
}

#[core_runtime::jsmodule(node_args, name = "node:http2", default_namespace)]
pub mod module {
    use super::*;

    pub use super::compat::request_class as Http2ServerRequest;
    pub use super::compat::response_class as Http2ServerResponse;

    /// <https://nodejs.org/api/http2.html#http2createserveroptions-onrequesthandler>
    #[function(length = 2)]
    pub fn create_server<'s>(
        scope: &'s Scope<'_>,
        options: Option<HandleValue<'_>>,
        handler: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        let undefined = HandleValue::undefined();
        let options = options.unwrap_or(undefined);
        let args = if js::function::is_callable(options) {
            [undefined, options]
        } else {
            [options, handler.unwrap_or(undefined)]
        };
        let args = args.map(|arg| scope.root_value(arg.get()));
        let class = super::server::http2_server_class::class_constructor(scope)?;
        Function::construct(scope, class, &args)
    }

    /// <https://nodejs.org/api/http2.html#http2createsecureserveroptions-onrequesthandler>
    #[function(length = 2)]
    pub fn create_secure_server<'s>(
        scope: &'s Scope<'_>,
        options: Option<HandleValue<'_>>,
        handler: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, ExnThrown> {
        let undefined = HandleValue::undefined();
        let args = [options.unwrap_or(undefined), handler.unwrap_or(undefined)];
        let args = args.map(|arg| scope.root_value(arg.get()));
        let class = super::server::http2_secure_server_class::class_constructor(scope)?;
        Function::construct(scope, class, &args)
    }

    /// <https://nodejs.org/api/http2.html#http2getdefaultsettings>
    pub fn get_default_settings<'s>(scope: &'s Scope<'_>) -> Result<Object<'s>, ExnThrown> {
        let settings = super::engine::Settings {
            max_header_list_size: 65535,
            ..Default::default()
        };
        super::settings::to_object(scope, &settings, true)
    }

    /// <https://nodejs.org/api/http2.html#http2getpackedsettingssettings>
    #[function(length = 1)]
    pub fn get_packed_settings<'s>(
        scope: &'s Scope<'_>,
        settings: Option<HandleValue<'_>>,
    ) -> Result<HandleValue<'s>, Thrown> {
        super::settings::pack(scope, settings.unwrap_or(HandleValue::undefined()))
    }

    /// <https://nodejs.org/api/http2.html#http2getunpackedsettingsbuf>
    #[function(length = 1)]
    pub fn get_unpacked_settings<'s>(
        scope: &'s Scope<'_>,
        buf: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        super::settings::unpack(scope, buf, options)
    }

    /// <https://nodejs.org/api/http2.html#http2performserverhandshakesocket-options>
    #[function(length = 1)]
    pub fn perform_server_handshake<'s>(
        scope: &'s Scope<'_>,
        socket: HandleValue<'_>,
        options: Option<HandleValue<'_>>,
    ) -> Result<Object<'s>, Thrown> {
        let options = options.unwrap_or(HandleValue::undefined());
        let options = super::server::initialize_options(scope, options)?;
        let socket = js::conversion::FromJSVal::from_jsval_throwing(scope, socket, ())?;
        super::session::create(scope, options, socket, false, None)
    }
}

/// The function `http2.connect`.
fn connect(
    scope: &Scope<'_>,
    args: js::function::CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<js::native::Value, ExnThrown> {
    client::connect(scope, args.get(0), args.get(1), args.get(2))
        .map_err(|thrown| thrown.throw(scope))?
        .to_jsval_raw_throwing(scope)
}

/// Register `node:http2` with `connect`, `constants` and `sensitiveHeaders`.
pub(crate) fn register_module(scope: &Scope<'_>, name: &'static str) -> bool {
    let exports = || -> Result<[(&'static str, HandleValue<'_>); 3], ExnThrown> {
        let connect = Function::new_callback(scope, c"connect", 3, connect, ())?;
        let promisified =
            Function::new_callback(scope, c"connect", 2, client::connect_promisified, ())?;
        let custom = crate::util::PROMISIFY_CUSTOM.id(scope)?;
        connect.define_value_by_id(
            scope,
            custom,
            *promisified,
            u32::from(js::class_spec::JSPROP_READONLY),
        )?;
        Ok([
            ("connect", connect.to_jsval_throwing(scope)?),
            (
                "constants",
                constants::create(scope)?.to_jsval_throwing(scope)?,
            ),
            ("sensitiveHeaders", headers::SENSITIVE_HEADERS.value(scope)?),
        ])
    };
    let Ok(exports) = exports() else {
        return false;
    };
    crate::stub::register_implemented_with::<module::js_module>(scope, name, &exports)
}

/// Register the classes of `node:http2` on `global`.
pub(crate) fn register_classes(scope: &Scope<'_>, global: Object<'_>) -> Result<(), ExnThrown> {
    session::SessionState::add_to_global(scope, global);
    stream::Http2StreamState::add_to_global(scope, global);
    server::Http2ServerState::add_to_global(scope, global);
    compat::RequestState::add_to_global(scope, global);
    compat::ResponseState::add_to_global(scope, global);
    errors::nghttp_error_class::register(scope)?;
    session::http2_session_class::register(scope)?;
    session::server_session_class::register(scope)?;
    session::client_session_class::register(scope)?;
    stream::http2_stream_class::register(scope)?;
    stream::client_stream_class::register(scope)?;
    server_stream::server_stream_class::register(scope)?;
    compat::request_class::register(scope)?;
    compat::response_class::register(scope)?;
    server::http2_server_class::register(scope)?;
    server::http2_secure_server_class::register(scope)?;
    Ok(())
}
