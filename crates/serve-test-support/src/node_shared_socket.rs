// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Scenarios for sockets that a request opens and later requests use. They run against both the
//! native runtime and the p3 component.

use std::io::{Read, Write};
use std::time::Duration;

use crate::{bind_local, full_request_within, request};

/// The script to serve, with Node.js compatibility. The first request to `/<name>/<action>?<port>`
/// connects the socket `name` to `port`, and each one sends a byte over it and waits for the reply.
/// The socket named `unref` is unreferenced.
pub const SCRIPT: &str = r#"import http from 'node:http';
import net from 'node:net';
import { setTimeout as delay } from 'node:timers/promises';

const sockets = {};

function ask(name, port) {
    const socket = sockets[name] ??= net.connect(port, '127.0.0.1');
    if (name === 'unref') socket.unref();
    return new Promise((resolve, reject) => {
        socket.once('data', (data) => {
            socket.off('error', reject);
            resolve(String(data));
        });
        socket.once('error', (error) => {
            delete sockets[name];
            reject(error);
        });
        socket.write('?');
    });
}

http.createServer(async (req, res) => {
    const [, name, action, port] = req.url.split(/[/?]/);
    let reply;
    try {
        reply = await ask(name, Number(port));
    } catch (error) {
        return res.end(error.code);
    }
    if (action === 'delay') await delay(10);
    if (action === 'throw') throw new Error('expected');
    if (action !== 'none') res.end(reply);
}).listen(8080);
"#;

/// Start a server that replies to each byte with the number of the connection and of the byte on
/// it, and return its port.
pub fn start_upstream() -> u16 {
    let (listener, port) = bind_local();
    std::thread::spawn(move || {
        for (connection, stream) in listener.incoming().flatten().enumerate() {
            std::thread::spawn(move || {
                let mut stream = stream;
                let mut count = 0;
                while matches!(stream.read(&mut [0]), Ok(1)) {
                    count += 1;
                    if stream
                        .write_all(format!("{}:{count}", connection + 1).as_bytes())
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
    });
    port
}

/// Run every scenario on the server on `port`, which serves [`SCRIPT`] with one instance.
pub fn check(port: u16) {
    let upstream = start_upstream();
    let get = |path: &str| request(port, "GET", &format!("{path}?{upstream}"), "");
    // The socket's reads work after the response to the request that opened it.
    assert_eq!(get("/shared/end"), "1:1");
    assert_eq!(get("/shared/end"), "1:2");
    // The rest of a request's work is done although the data arrived on another request's loop.
    assert_eq!(get("/shared/delay"), "1:3");
    // An unreferenced socket keeps working too.
    for expected in ["2:1", "2:2", "2:3"] {
        assert_eq!(get("/unref/end"), expected);
        std::thread::sleep(Duration::from_millis(50));
    }
    // A handler that fails after it got data on another request's loop gets a 500.
    let path = format!("/shared/throw?{upstream}");
    let failed = full_request_within(port, "GET", &path, "", Duration::from_secs(10))
        .expect("the failed request got a response");
    assert!(failed.starts_with("HTTP/1.1 500"), "{failed}");
    assert_eq!(get("/shared/end"), "1:5");
}
