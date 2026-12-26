// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! TLS sessions between two ends in one process. `fixtures/tls/generate.sh` describes the
//! certificates.

#![cfg(any(not(target_arch = "wasm32"), target_env = "p3"))]

use platform::tls::{
    certificate_chain, private_key, Certificate, ClientOptions, Context, ContextOptions, Crl,
    Identity, IdentityError, Resumable, ServerOptions, Session, TlsError, Trust, TrustSource,
    Verify, Version, CIPHERS,
};

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!("fixtures/tls/", $name)).as_slice()
    };
}

const KEY: &[u8] = fixture!("key.pem");
const ROOT: &[u8] = fixture!("root.pem");
const LEAF: &[u8] = fixture!("leaf.pem");

fn context_with(trust: TrustSource, identity: Option<&[u8]>) -> Context {
    let identity = identity.map(|chain| {
        let key = private_key(KEY).unwrap();
        Identity::new(certificate_chain(chain).unwrap(), key).unwrap()
    });
    Context::new(ContextOptions {
        trust,
        identities: identity.into_iter().collect(),
        min_version: Version::Tls12,
        max_version: Version::Tls13,
        ciphers: None,
        groups: None,
    })
}

fn trusting(roots: &[&[u8]]) -> TrustSource {
    TrustSource::Custom(Trust::from_pem(roots, Vec::new(), false))
}

fn client_options(verify: Verify) -> ClientOptions {
    ClientOptions {
        server_name: Some("localhost".to_string()),
        alpn: Vec::new(),
        verify,
        resume: None,
        key_log: false,
        ocsp: false,
    }
}

fn server_options() -> ServerOptions {
    ServerOptions {
        alpn: Vec::new(),
        client_certificate: None,
        key_log: false,
    }
}

/// Run the handshake between `client` and `server`, which accepts with `context` and `options`.
/// Returns the error of each end.
fn handshake(
    client: &mut Session,
    server: &mut Session,
    context: &Context,
    options: ServerOptions,
) -> (Option<TlsError>, Option<TlsError>) {
    let mut options = Some(options);
    let (mut client_error, mut server_error) = (None, None);
    let mut plaintext = Vec::new();
    for _ in 0..10 {
        let outgoing = client.take_outgoing();
        if let Err(error) = server.receive(&outgoing, &mut plaintext) {
            server_error.get_or_insert(error);
        }
        if server.client_hello().is_some() {
            if let Err(error) = server.accept(context, options.take().unwrap()) {
                server_error.get_or_insert(error);
            }
        }
        let incoming = server.take_outgoing();
        if let Err(error) = client.receive(&incoming, &mut plaintext) {
            client_error.get_or_insert(error);
        }
        if outgoing.is_empty() && incoming.is_empty() {
            break;
        }
    }
    assert!(plaintext.is_empty());
    (client_error, server_error)
}

/// A connection of a client that trusts `trust` to a server with the certificate chain `chain`:
/// the code of the error of the handshake if the chain is verified during the handshake, and
/// otherwise the code of the error that [`Session::verify_peer`] returns.
fn verify(chain: &[u8], trust: impl Fn() -> TrustSource) -> [Option<&'static str>; 2] {
    let server_context = context_with(trusting(&[]), Some(chain));
    [Verify::Chain, Verify::Report].map(|mode| {
        let client_context = context_with(trust(), None);
        let mut client = Session::client(&client_context, client_options(mode)).unwrap();
        let mut server = Session::server();
        let (error, _) = handshake(&mut client, &mut server, &server_context, server_options());
        match (mode, error) {
            (Verify::Report, None) => {
                assert!(!client.is_handshaking());
                client
                    .verify_peer(&client_context.trust())
                    .err()
                    .map(|error| error.code)
            }
            (_, Some(TlsError::Verify(error))) => {
                assert!(client.is_handshaking());
                Some(error.code)
            }
            (_, None) => None,
            (_, Some(error)) => panic!("unexpected error: {error}"),
        }
    })
}

#[test]
fn chains_are_verified_with_the_rules_of_openssl() {
    let inter = fixture!("inter.pem");
    let self_signed = fixture!("self.pem");
    let old_root = fixture!("old-root.pem");
    /// A name, the server's chain, the trusted certificates, and the code of the error.
    type Case<'a> = (&'a str, &'a [u8], &'a [&'a [u8]], Option<&'a str>);
    let cases: [Case<'_>; 19] = [
        ("trusted root", LEAF, &[ROOT], None),
        ("two trusted roots", LEAF, &[old_root, ROOT], None),
        ("intermediate", fixture!("chain.pem"), &[ROOT], None),
        (
            "no trusted root",
            LEAF,
            &[],
            Some("UNABLE_TO_VERIFY_LEAF_SIGNATURE"),
        ),
        (
            "intermediate without a trusted root",
            fixture!("chain.pem"),
            &[],
            Some("UNABLE_TO_GET_ISSUER_CERT_LOCALLY"),
        ),
        (
            "only the intermediate is trusted",
            fixture!("chain.pem"),
            &[inter],
            Some("UNABLE_TO_GET_ISSUER_CERT"),
        ),
        (
            "self-signed",
            self_signed,
            &[ROOT],
            Some("DEPTH_ZERO_SELF_SIGNED_CERT"),
        ),
        ("trusted self-signed", self_signed, &[self_signed], None),
        (
            "expired",
            fixture!("expired.pem"),
            &[ROOT],
            Some("CERT_HAS_EXPIRED"),
        ),
        (
            "expired without a trusted root",
            fixture!("expired.pem"),
            &[],
            Some("CERT_HAS_EXPIRED"),
        ),
        (
            "not valid yet",
            fixture!("future.pem"),
            &[ROOT],
            Some("CERT_NOT_YET_VALID"),
        ),
        (
            "expired root",
            fixture!("old-leaf.pem"),
            &[old_root],
            Some("CERT_HAS_EXPIRED"),
        ),
        (
            "client certificate",
            fixture!("client.pem"),
            &[ROOT],
            Some("INVALID_PURPOSE"),
        ),
        ("version 1", fixture!("v1.pem"), &[ROOT], None),
        (
            "version 1 without a trusted root",
            fixture!("v1.pem"),
            &[old_root],
            Some("UNABLE_TO_VERIFY_LEAF_SIGNATURE"),
        ),
        (
            "version 1 with a signature of another root",
            fixture!("v1-forged.pem"),
            &[ROOT],
            Some("CERT_SIGNATURE_FAILURE"),
        ),
        (
            "a leaf that isn't self-issued",
            LEAF,
            &[LEAF],
            Some("UNABLE_TO_VERIFY_LEAF_SIGNATURE"),
        ),
        (
            "a renewed root after the expired one",
            fixture!("renewed-leaf.pem"),
            &[fixture!("renewed-old.pem"), fixture!("renewed.pem")],
            None,
        ),
        (
            "a common name that the root can't issue",
            fixture!("constrained-cn.pem"),
            &[fixture!("constrained.pem")],
            Some("PERMITTED_VIOLATION"),
        ),
    ];
    for (name, chain, roots, expected) in cases {
        assert_eq!(verify(chain, || trusting(roots)), [expected; 2], "{name}");
    }
}

#[test]
fn partial_chains_end_at_any_trusted_certificate() {
    let partial = |roots: &'static [u8]| {
        move || TrustSource::Custom(Trust::from_pem(&[roots], Vec::new(), true))
    };
    assert_eq!(
        verify(fixture!("chain.pem"), partial(fixture!("inter.pem"))),
        [None; 2]
    );
    assert_eq!(verify(LEAF, partial(LEAF)), [None; 2]);
}

#[test]
fn revoked_certificates_are_rejected() {
    let revoking = || {
        let crls = Crl::from_pem(fixture!("crl.pem")).unwrap();
        TrustSource::Custom(Trust::from_pem(&[ROOT], crls, false))
    };
    assert_eq!(verify(LEAF, revoking), [None; 2]);
    assert_eq!(
        verify(fixture!("revoked.pem"), revoking),
        [Some("CERT_REVOKED"); 2]
    );
    assert!(Crl::from_pem(b"not a list").is_none());
}

#[test]
fn default_certificates_do_not_include_the_test_root() {
    assert_eq!(
        verify(LEAF, TrustSource::default_certificates),
        [Some("UNABLE_TO_VERIFY_LEAF_SIGNATURE"); 2]
    );
    for source in [TrustSource::default_certificates, || trusting(&[])] {
        assert_eq!(verify(LEAF, || source().with_certificates(ROOT)), [None; 2]);
    }
}

/// Send `data` through `from`, and return what `to` receives and whether `from` closed the session.
fn transfer(from: &mut Session, to: &mut Session) -> (Vec<u8>, bool) {
    let mut plaintext = Vec::new();
    let closed = to.receive(&from.take_outgoing(), &mut plaintext).unwrap();
    (plaintext, closed)
}

#[test]
fn data_is_exchanged_and_bytes_after_close_notify_are_discarded() {
    let client_context = context_with(trusting(&[ROOT]), None);
    let server_context = context_with(trusting(&[]), Some(LEAF));
    let mut client = Session::client(&client_context, client_options(Verify::Chain)).unwrap();
    client.send(b"sent before the handshake").unwrap();
    let mut server = Session::server();
    let mut plaintext = Vec::new();
    server
        .receive(&client.take_outgoing(), &mut plaintext)
        .unwrap();
    server.accept(&server_context, server_options()).unwrap();
    client
        .receive(&server.take_outgoing(), &mut plaintext)
        .unwrap();
    assert_eq!(
        transfer(&mut client, &mut server),
        (b"sent before the handshake".to_vec(), false)
    );

    let large = vec![7; 100_000];
    server.send(&large).unwrap();
    server.close();
    let mut incoming = server.take_outgoing();
    incoming.resize(incoming.len() + 8192, 0);
    let mut received = Vec::new();
    assert!(client.receive(&incoming, &mut received).unwrap());
    assert!(!client.receive(&[0; 16], &mut received).unwrap());
    assert_eq!(received, large);
}

/// The first session that a client gets from a connection to `server_context`.
fn resumable(
    client_context: &Context,
    server_context: &Context,
    verify: Verify,
    client_certificate: Option<bool>,
    resume: Option<Resumable>,
) -> (bool, Option<Resumable>) {
    let options = ClientOptions {
        resume,
        ..client_options(verify)
    };
    let mut client = Session::client(client_context, options).unwrap();
    let mut server = Session::server();
    let options = ServerOptions {
        client_certificate,
        ..server_options()
    };
    let errors = handshake(&mut client, &mut server, server_context, options);
    assert!(errors.0.is_none() && errors.1.is_none(), "{errors:?}");
    let resumed = client.negotiated().unwrap().resumed;
    assert_eq!(server.negotiated().unwrap().resumed, resumed);
    (resumed, client.take_resumable())
}

#[test]
fn unverified_sessions_are_not_resumed_where_verification_is_required() {
    for max_version in [Version::Tls13, Version::Tls12] {
        let context = |identity: Option<&[u8]>| {
            let key = private_key(KEY).unwrap();
            let identity = identity
                .map(|chain| Identity::new(certificate_chain(chain).unwrap(), key).unwrap());
            Context::new(ContextOptions {
                trust: trusting(&[ROOT]),
                identities: identity.into_iter().collect(),
                min_version: Version::Tls12,
                max_version,
                ciphers: None,
                groups: None,
            })
        };
        let client = context(Some(fixture!("client.pem")));
        let server = context(Some(LEAF));
        let chain = Verify::Chain;
        let (resumed, session) = resumable(&client, &server, chain, None, None);
        assert!(!resumed);
        assert!(session.is_some());
        let (resumed, _) = resumable(&client, &server, chain, None, session);
        assert!(resumed);

        // The client didn't verify the server.
        let (_, session) = resumable(&client, &server, Verify::Report, None, None);
        let (resumed, _) = resumable(&client, &server, chain, None, session);
        assert!(!resumed);

        // The server didn't verify the client.
        let (_, session) = resumable(&client, &server, chain, Some(false), None);
        let (resumed, _) = resumable(&client, &server, chain, Some(true), session);
        assert!(!resumed);
    }
}

#[test]
fn a_server_verifies_the_certificates_of_clients() {
    let connect = |identity: Option<&[u8]>, reject: bool| {
        let client_context = context_with(trusting(&[ROOT]), identity);
        let server_context = context_with(trusting(&[ROOT]), Some(LEAF));
        let mut client = Session::client(&client_context, client_options(Verify::Chain)).unwrap();
        let mut server = Session::server();
        let options = ServerOptions {
            client_certificate: Some(reject),
            ..server_options()
        };
        let (_, error) = handshake(&mut client, &mut server, &server_context, options);
        match error {
            Some(TlsError::Verify(error)) => Err(error.code.to_string()),
            Some(error) => Err(error.to_ssl_error().unwrap().code()),
            None => Ok(server
                .verify_peer(&server_context.trust())
                .err()
                .map(|error| error.code)),
        }
    };
    let client = Some(fixture!("client.pem"));
    let self_signed = Some(fixture!("self.pem"));
    assert_eq!(connect(client, true), Ok(None));
    assert_eq!(connect(client, false), Ok(None));
    assert_eq!(
        connect(self_signed, true),
        Err("DEPTH_ZERO_SELF_SIGNED_CERT".to_string())
    );
    assert_eq!(
        connect(self_signed, false),
        Ok(Some("DEPTH_ZERO_SELF_SIGNED_CERT"))
    );
    assert_eq!(
        connect(None, true),
        Err("ERR_SSL_PEER_DID_NOT_RETURN_A_CERTIFICATE".to_string())
    );
    assert_eq!(connect(None, false), Ok(Some("UNABLE_TO_GET_ISSUER_CERT")));
}

#[test]
fn the_server_name_and_the_application_protocol_are_negotiated() {
    let client_context = context_with(trusting(&[ROOT]), None);
    let server_context = context_with(trusting(&[]), Some(LEAF));
    let connect = |name: Option<&str>, offered: &[&str], accepted: &[&str]| {
        let protocols = |names: &[&str]| -> Vec<Vec<u8>> {
            names.iter().map(|name| name.as_bytes().to_vec()).collect()
        };
        let options = ClientOptions {
            server_name: name.map(str::to_string),
            alpn: protocols(offered),
            ..client_options(Verify::Chain)
        };
        let mut client = Session::client(&client_context, options).unwrap();
        let mut server = Session::server();
        let options = ServerOptions {
            alpn: protocols(accepted),
            ..server_options()
        };
        let (client_error, server_error) =
            handshake(&mut client, &mut server, &server_context, options);
        let codes = [client_error, server_error]
            .map(|error| error.map(|error| error.to_ssl_error().unwrap().code()));
        let protocol = client
            .alpn_protocol()
            .map(|protocol| String::from_utf8(protocol.to_vec()).unwrap());
        (
            protocol,
            server.received_server_name().map(str::to_string),
            codes,
        )
    };
    assert_eq!(
        connect(Some("localhost"), &["b", "a"], &["a", "b"]),
        (Some("a".into()), Some("localhost".into()), [None, None])
    );
    for name in [None, Some("127.0.0.1"), Some("not a name")] {
        assert_eq!(connect(name, &[], &[]), (None, None, [None, None]));
    }
    let (_, _, codes) = connect(None, &["a"], &["b"]);
    assert_eq!(
        codes,
        [
            Some("ERR_SSL_TLSV1_ALERT_NO_APPLICATION_PROTOCOL".to_string()),
            Some("ERR_SSL_NO_APPLICATION_PROTOCOL".to_string())
        ]
    );
}

#[test]
fn every_cipher_suite_works() {
    for cipher in CIPHERS.iter().filter(|cipher| !cipher.name.contains("RSA")) {
        let context = |identity: Option<&[u8]>| {
            let key = private_key(KEY).unwrap();
            let identity = identity
                .map(|chain| Identity::new(certificate_chain(chain).unwrap(), key).unwrap());
            Context::new(ContextOptions {
                trust: trusting(&[ROOT]),
                identities: identity.into_iter().collect(),
                min_version: Version::Older,
                max_version: Version::Tls13,
                ciphers: Some(vec![*cipher]),
                groups: None,
            })
        };
        let mut client = Session::client(&context(None), client_options(Verify::Chain)).unwrap();
        let mut server = Session::server();
        let errors = handshake(
            &mut client,
            &mut server,
            &context(Some(LEAF)),
            server_options(),
        );
        assert!(
            errors.0.is_none() && errors.1.is_none(),
            "{cipher:?}: {errors:?}"
        );
        assert_eq!(
            client.negotiated().unwrap().cipher.unwrap().name,
            cipher.name
        );
        let version = if cipher.is_tls13() {
            "TLSv1.3"
        } else {
            "TLSv1.2"
        };
        assert_eq!(client.negotiated().unwrap().version, version);
        client.send(b"data").unwrap();
        assert_eq!(transfer(&mut client, &mut server).0, b"data");
    }
}

#[test]
fn a_peer_without_tls_is_reported_as_openssl_reports_it() {
    let context = context_with(trusting(&[]), None);
    let mut client = Session::client(&context, client_options(Verify::Chain)).unwrap();
    let error = client
        .receive(b"HTTP/1.1 400 Bad Request\r\n\r\n", &mut Vec::new())
        .unwrap_err();
    assert_eq!(
        error.to_ssl_error().unwrap().code(),
        "ERR_SSL_WRONG_VERSION_NUMBER"
    );
    assert!(client.take_outgoing().is_empty());
    let mut server = Session::server();
    assert!(server
        .receive(b"GET / HTTP/1.1\r\n\r\n", &mut Vec::new())
        .is_err());
    assert!(server.take_outgoing().is_empty());
}

#[test]
fn private_keys_are_read_and_matched() {
    let leaf = || certificate_chain(LEAF).unwrap();
    assert!(Identity::new(leaf(), private_key(KEY).unwrap()).is_ok());
    let other = private_key(fixture!("server.key")).unwrap();
    assert_eq!(
        Identity::new(leaf(), other).unwrap_err(),
        IdentityError::Mismatch
    );
    assert_eq!(
        private_key(LEAF).unwrap_err(),
        IdentityError::UnsupportedKey
    );
    assert_eq!(
        certificate_chain(KEY).unwrap_err(),
        IdentityError::NoCertificate
    );
}

#[test]
fn a_name_with_a_comma_is_quoted() {
    let certificate = certificate_chain(fixture!("comma.pem")).unwrap();
    let certificate = Certificate::parse(&certificate[0]).unwrap();
    assert_eq!(
        certificate.subject_alt_name(),
        Some("DNS:\"a.test\\u002c DNS:localhost\"".to_string())
    );
}

/// The default certificates with a `NODE_EXTRA_CA_CERTS` file.
#[cfg(not(target_arch = "wasm32"))]
mod extra_certificates {
    use super::*;

    /// This is the only test that connects with the default certificates of a process whose
    /// `NODE_EXTRA_CA_CERTS` file has the root of the server.
    #[test]
    fn certificates_before_a_malformed_one_are_trusted() {
        let mut pem = fixture!("ca.pem").to_vec();
        pem.extend_from_slice(
            b"-----BEGIN CERTIFICATE-----\nnot base64!\n-----END CERTIFICATE-----\n",
        );
        let path = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("extra-certs.pem");
        std::fs::write(&path, pem).unwrap();
        // The other tests of this binary don't set variables, and only read this one.
        std::env::set_var("NODE_EXTRA_CA_CERTS", &path);
        platform::tls::reload_default_certificates();

        let chain = certificate_chain(fixture!("server.pem")).unwrap();
        let key = private_key(fixture!("server.key")).unwrap();
        let server_context = Context::new(ContextOptions {
            trust: trusting(&[]),
            identities: vec![Identity::new(chain, key).unwrap()],
            min_version: Version::Tls12,
            max_version: Version::Tls13,
            ciphers: None,
            groups: None,
        });
        for (name, expected) in [
            ("localhost", None),
            ("other.test", Some("HOSTNAME_MISMATCH")),
        ] {
            let mut client = Session::connect_to(name).unwrap();
            let mut server = Session::server();
            let (error, _) = handshake(&mut client, &mut server, &server_context, server_options());
            let code = error.map(|error| match error {
                TlsError::Verify(error) => error.code,
                error => panic!("unexpected error: {error}"),
            });
            assert_eq!(code, expected);
        }
    }
}
