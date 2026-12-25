// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! TCP connections and host name lookup.

#![cfg(not(target_arch = "wasm32"))]

use platform::net::{connect_stream, resolve, NetError};
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn localhost_resolves_to_a_loopback_address() {
    let addrs = runtime().block_on(resolve("localhost")).unwrap();
    assert!(addrs.iter().all(IpAddr::is_loopback), "{addrs:?}");
    assert!(!addrs.is_empty());
}

#[test]
fn an_unknown_host_has_no_address() {
    let error = runtime()
        .block_on(resolve("nonexistent.invalid"))
        .unwrap_err();
    assert!(matches!(error, NetError::NoAddress(_)), "{error}");
}

#[test]
fn a_connection_exchanges_bytes_with_its_peer() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    // The peer returns the bytes it received once the connection's side ended.
    let peer = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut received = Vec::new();
        stream.read_to_end(&mut received).unwrap();
        stream.write_all(&received).unwrap();
    });
    runtime().block_on(async {
        let mut connection = connect_stream(addr, None).await.unwrap();
        let unsent = connection.writer.try_write(b"hel".to_vec());
        assert!(unsent.is_empty());
        connection.writer.write(b"lo".to_vec()).await.unwrap();
        connection.writer.shutdown().await.unwrap();
        let mut received = Vec::new();
        while let Some(bytes) = connection.reader.read().await.unwrap() {
            received.extend(bytes);
        }
        assert_eq!(received, b"hello");
    });
    peer.join().unwrap();
}
