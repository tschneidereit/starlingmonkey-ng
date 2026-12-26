// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The native HTTP client.

#![cfg(not(target_arch = "wasm32"))]

use platform::http::{send, Cause, Operation, OutgoingBody, RefusedHeaders, Request};

#[test]
fn the_error_of_a_failed_request_leaves_out_the_url() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let request = Request {
        method: "GET".to_string(),
        url: format!("http://{addr}/path?token=s3cret"),
        headers: Vec::new(),
        body: OutgoingBody::Bytes(bytes::Bytes::new()),
        refused_headers: RefusedHeaders::Fail,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let Err(error) = runtime.block_on(send(request)) else {
        panic!("connecting to a closed port succeeded");
    };
    let refused = Cause {
        operation: Operation::Connect,
        code: "ECONNREFUSED",
    };
    assert_eq!(error.cause, Some(refused));
    let message = error.message.to_ascii_lowercase();
    assert!(message.contains("connection refused"), "{message}");
    assert!(!message.contains("s3cret"), "{message}");
}
