// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Tests of the HTTP/2 protocol and its header compression in `src/http2`, without sockets.

// The code under test contains nothing platform-specific, so skip it on wasm32.
#![cfg(not(target_arch = "wasm32"))]

use bytes::Bytes;
use node_builtins::http2::engine::{
    code, flag, nghttp2, setting, Category, Config, Engine, Event, HeaderList, Padding,
};
use node_builtins::http2::hpack::{Decoder, Encoder};

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

type Headers = Vec<(String, String)>;

fn hex(text: &str) -> Vec<u8> {
    let digits: Vec<u8> = text.bytes().filter(u8::is_ascii_hexdigit).collect();
    let digits = std::str::from_utf8(&digits).unwrap();
    (0..digits.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&digits[index..index + 2], 16).unwrap())
        .collect()
}

fn decode(decoder: &mut Decoder, block: &[u8]) -> Option<Headers> {
    let mut headers = Vec::new();
    decoder
        .decode(block, |name, value, _| {
            headers.push((
                String::from_utf8_lossy(name).into_owned(),
                String::from_utf8_lossy(value).into_owned(),
            ));
        })
        .ok()?;
    Some(headers)
}

fn list(headers: &[(&str, &str)]) -> HeaderList {
    let mut list = HeaderList::default();
    for (name, value) in headers {
        list.push(name.as_bytes(), value.as_bytes(), false).unwrap();
    }
    list
}

fn strings(headers: &[(&str, &str)]) -> Headers {
    let own = |text: &str| text.to_string();
    headers
        .iter()
        .map(|(name, value)| (own(name), own(value)))
        .collect()
}

/// The examples of appendix C of RFC 7541, whose blocks share a compression context.
#[test]
fn hpack_examples() {
    let requests = [
        strings(&[
            (":method", "GET"),
            (":scheme", "http"),
            (":path", "/"),
            (":authority", "www.example.com"),
        ]),
        strings(&[
            (":method", "GET"),
            (":scheme", "http"),
            (":path", "/"),
            (":authority", "www.example.com"),
            ("cache-control", "no-cache"),
        ]),
        strings(&[
            (":method", "GET"),
            (":scheme", "https"),
            (":path", "/index.html"),
            (":authority", "www.example.com"),
            ("custom-key", "custom-value"),
        ]),
    ];
    let plain = [
        "828684410f7777772e6578616d706c652e636f6d",
        "828684be58086e6f2d6361636865",
        "828785bf400a637573746f6d2d6b65790c637573746f6d2d76616c7565",
    ];
    let huffman = [
        "828684418cf1e3c2e5f23a6ba0ab90f4ff",
        "828684be5886a8eb10649cbf",
        "828785bf408825a849e95ba97d7f8925a849e95bb8e8b4bf",
    ];
    for blocks in [plain, huffman] {
        let mut decoder = Decoder::default();
        for (block, expected) in blocks.iter().zip(&requests) {
            assert_eq!(decode(&mut decoder, &hex(block)).as_ref(), Some(expected));
        }
        assert_eq!(decoder.table_size(), 164);
    }

    // The responses of C.6, for a table of 256 bytes that evicts entries.
    let mut decoder = Decoder::default();
    decoder.set_limit(256);
    let blocks = [
        "3fe101 488264025885aec3771a4b6196d07abe941054d444a8200595040b8166e082a62d1bff
         6e919d29ad171863c78f0b97c8e9ae82ae43d3",
        "4883640effc1c0bf",
        "88c16196d07abe941054d444a8200595040b8166e084a62d1bffc05a839bd9ab77ad94e7821dd7f2e6c7b3
         35dfdfcd5b3960d5af27087f3672c1ab270fb5291f9587316065c003ed4ee5b1063d5007",
    ];
    let date = "Mon, 21 Oct 2013 20:13:22 GMT";
    let cookie = "foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1";
    let mut last = strings(&[
        (":status", "200"),
        ("cache-control", "private"),
        ("date", date),
        ("location", "https://www.example.com"),
        ("content-encoding", "gzip"),
        ("set-cookie", cookie),
    ]);
    for (block, status) in blocks.iter().zip(["302", "307", "200"]) {
        let headers = decode(&mut decoder, &hex(block)).unwrap();
        if status == "200" {
            assert_eq!(headers, last);
        } else {
            last[0].1 = status.to_string();
            last[2].1 = "Mon, 21 Oct 2013 20:13:21 GMT".to_string();
            assert_eq!(headers, last[..4]);
        }
        last[0].1 = "200".to_string();
        last[2].1 = date.to_string();
    }
    assert_eq!(decoder.table_size(), 215);
}

/// The decoder reads what the encoder writes, also after the table's size changed, and rejects each
/// truncated block or decodes a prefix of its headers.
#[test]
fn hpack_round_trip() {
    let mut encoder = Encoder::new(4096);
    let mut decoder = Decoder::default();
    for round in 0..50usize {
        if round == 20 {
            decoder.set_limit(100);
            encoder.set_peer_limit(100);
        }
        let long = "x".repeat(round * 7);
        let number = round.to_string();
        let headers = [
            (":path", "/a?b=\u{1f600}"),
            ("x-number", number.as_str()),
            ("x-long", long.as_str()),
            ("x-same", "same"),
            ("x-same", ""),
        ];
        let mut block = Vec::new();
        encoder.start(&mut block);
        for (name, value) in headers {
            let sensitive = name == "x-number";
            encoder.encode(name.as_bytes(), value.as_bytes(), sensitive, &mut block);
        }
        for end in 0..block.len() {
            let mut fresh = Decoder::default();
            let _ = decode(&mut fresh, &block[..end]);
        }
        assert_eq!(decode(&mut decoder, &block), Some(strings(&headers)));
    }
}

#[test]
fn hpack_errors() {
    for block in [
        "80",               // index 0
        "ff80808080808000", // an integer that is too large
        "ffffffffffffffffff7f",
        "be",             // past the end of the dynamic table
        "0085f2b24a87ff", // a string longer than the block
        "3fe21f",         // a table size above the limit
        "8220",           // a table size after a header
        "400181ff00",     // Huffman padding longer than 7 bits
    ] {
        let mut decoder = Decoder::default();
        assert_eq!(decode(&mut decoder, &hex(block)), None, "{block}");
    }
}

/// A frame of the type `kind`.
fn frame(kind: u8, flags: u8, id: u32, payload: &[u8]) -> Vec<u8> {
    let mut frame = (payload.len() as u32).to_be_bytes()[1..].to_vec();
    frame.extend([kind, flags]);
    frame.extend(id.to_be_bytes());
    frame.extend(payload);
    frame
}

/// The type, flags, stream ID and payload of each frame in `bytes`.
fn frames(mut bytes: &[u8]) -> Vec<(u8, u8, u32, Vec<u8>)> {
    let mut frames = Vec::new();
    while !bytes.is_empty() {
        let length = u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]]) as usize;
        let id = u32::from_be_bytes(bytes[5..9].try_into().unwrap());
        frames.push((bytes[3], bytes[4], id, bytes[9..9 + length].to_vec()));
        bytes = &bytes[9 + length..];
    }
    frames
}

fn events(engine: &mut Engine, bytes: Vec<u8>) -> Vec<Event> {
    engine.feed(bytes).unwrap();
    std::iter::from_fn(|| engine.receive()).collect()
}

fn output(engine: &mut Engine) -> Vec<u8> {
    while engine.send().is_some() {}
    engine.take_output().0
}

/// A server that got the preface and settings of a client, and sent its own.
fn server(config: Config) -> Engine {
    let mut server = Engine::new(config);
    server.settings(Vec::new());
    let mut hello = PREFACE.to_vec();
    hello.extend(frame(4, 0, 0, &[]));
    hello.extend(frame(4, 1, 0, &[]));
    assert_eq!(
        events(&mut server, hello),
        [Event::Settings, Event::SettingsAck]
    );
    output(&mut server);
    server
}

/// The block of a `GET` request.
fn request_block() -> Vec<u8> {
    let mut block = Vec::new();
    let mut encoder = Encoder::new(4096);
    encoder.start(&mut block);
    for (name, value) in [
        (":method", "GET"),
        (":scheme", "http"),
        (":path", "/"),
        (":authority", "a"),
    ] {
        encoder.encode(name.as_bytes(), value.as_bytes(), true, &mut block);
    }
    block
}

/// Two engines connected to each other, and what each of them reported.
struct Pair {
    client: Engine,
    server: Engine,
    client_events: Vec<Event>,
    server_events: Vec<Event>,
}

impl Pair {
    fn new(padding: Padding) -> Self {
        let config = |server| Config {
            padding,
            ..Config::new(server)
        };
        let mut pair = Pair {
            client: Engine::new(config(false)),
            server: Engine::new(config(true)),
            client_events: Vec::new(),
            server_events: Vec::new(),
        };
        pair.client.settings(Vec::new());
        pair.server.settings(Vec::new());
        pair.exchange();
        pair.client_events.clear();
        pair.server_events.clear();
        pair
    }

    /// Pass frames on until neither side has any left.
    fn exchange(&mut self) {
        loop {
            let mut idle = true;
            for from_client in [true, false] {
                let client = (&mut self.client, &mut self.client_events);
                let server = (&mut self.server, &mut self.server_events);
                let ((from, sent), (to, received)) = if from_client {
                    (client, server)
                } else {
                    (server, client)
                };
                while let Some(event) = from.send() {
                    if let Event::WantTrailers { id } = event {
                        from.trailers(id, list(&[("x-trailer", "t")])).unwrap();
                    }
                    sent.push(event);
                }
                let (bytes, _) = from.take_output();
                idle &= bytes.is_empty();
                // The receiver gets the bytes in pieces of all sizes.
                for piece in bytes.chunks(997) {
                    to.feed(piece.to_vec()).unwrap();
                    received.extend(std::iter::from_fn(|| to.receive()));
                }
            }
            if idle {
                return;
            }
        }
    }
}

/// The data in `events`, and the number of bytes in it.
fn data(events: &[Event]) -> Vec<u8> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Data { bytes, .. } => Some(bytes.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

const GET: [(&str, &str); 4] = [
    (":method", "GET"),
    (":scheme", "http"),
    (":path", "/"),
    (":authority", "a"),
];

/// A request and a response with bodies and trailers, with each kind of padding.
#[test]
fn exchange() {
    for padding in [Padding::None, Padding::Aligned, Padding::Max] {
        let mut pair = Pair::new(padding);
        let mut post = GET;
        post[0].1 = "POST";
        let id = pair.client.request(list(&post), false, true).unwrap();
        let body = vec![7; 30_000];
        assert!(pair
            .client
            .write(id, vec![Bytes::from(body.clone()), Bytes::new()]));
        pair.client.end(id);
        pair.exchange();
        assert_eq!(data(&pair.server_events), body);
        assert!(matches!(
            &pair.server_events[0],
            Event::Headers { id: 1, category: Category::Request, headers, .. }
                if *headers == list(&post)
        ));
        assert!(matches!(
            &pair.server_events[pair.server_events.len() - 1],
            Event::Headers { id: 1, category: Category::Headers, flags, headers }
                if flags & flag::END_STREAM != 0 && headers.get(b"x-trailer") == Some(b"t")
        ));
        pair.server
            .respond(id, list(&[(":status", "200")]), false, false);
        assert!(pair.server.write(id, vec![Bytes::from_static(b"response")]));
        pair.server.end(id);
        pair.exchange();
        assert_eq!(data(&pair.client_events), b"response");
        for events in [&pair.client_events, &pair.server_events] {
            assert_eq!(events.last(), Some(&Event::Closed { id, code: 0 }));
        }
        assert!(!pair.client.has_writes(id));
    }
}

/// A stream whose trailers are requested after its data was sent doesn't send an empty frame before
/// them. Peers end the session after a number of empty frames.
#[test]
fn trailers_after_data() {
    let mut pair = Pair::new(Padding::None);
    let id = pair.client.request(list(&GET), true, false).unwrap();
    pair.exchange();
    let headers = list(&[(":status", "200")]);
    pair.server.respond(id, headers, false, true);
    pair.server.write(id, vec![Bytes::from_static(b"a")]);
    pair.exchange();
    pair.server.end(id);
    assert_eq!(pair.server.send(), Some(Event::WantTrailers { id }));
    pair.server.trailers(id, HeaderList::default()).unwrap();
    while pair.server.send().is_some() {}
    let sent = frames(&output(&mut pair.server));
    assert_eq!(sent, [(0, flag::END_STREAM, id, Vec::new())]);
}

/// Data waits for the window of the stream until the receiver consumed what it got, and the window
/// of the connection doesn't let one stream block the others.
#[test]
fn flow_control() {
    let mut pair = Pair::new(Padding::None);
    let slow = pair.client.request(list(&GET), true, false).unwrap();
    let other = pair.client.request(list(&GET), true, false).unwrap();
    pair.exchange();
    for id in [slow, other] {
        pair.server
            .respond(id, list(&[(":status", "200")]), false, false);
        pair.server.write(id, vec![Bytes::from(vec![1; 200_000])]);
        pair.server.end(id);
    }
    pair.exchange();
    let received = |pair: &Pair, wanted| -> usize {
        let length = |event: &Event| match event {
            Event::Data { id, bytes } if *id == wanted => bytes.len(),
            _ => 0,
        };
        pair.client_events.iter().map(length).sum()
    };
    assert_eq!(
        (received(&pair, slow), received(&pair, other)),
        (65535, 65535)
    );
    let mut consumed = 0;
    while received(&pair, other) < 200_000 {
        let length = received(&pair, other) - consumed;
        assert!(length > 0);
        consumed += length;
        pair.client.consumed(other, length);
        pair.exchange();
    }
    assert_eq!(received(&pair, slow), 65535);
}

/// A sender that ignores the window ends the session.
#[test]
fn flow_control_violation() {
    let mut server = server(Config::new(true));
    let mut bytes = frame(1, 4, 1, &request_block());
    for _ in 0..5 {
        bytes.extend(frame(0, 0, 1, &[0; 16384]));
    }
    events(&mut server, bytes);
    let sent = frames(&output(&mut server));
    let (kind, _, _, payload) = sent.last().unwrap();
    assert_eq!((*kind, payload[7]), (7, code::FLOW_CONTROL_ERROR as u8));
    assert!(server.is_terminated());
}

/// The limits on what a peer can make a server hold or do.
#[test]
fn floods() {
    let error = |code| Event::Error {
        code,
        flooded: false,
    };

    // A header block of endless CONTINUATION frames.
    let mut engine = server(Config::new(true));
    let mut bytes = frame(1, 0, 1, &request_block());
    for _ in 0..100 {
        bytes.extend(frame(9, 0, 1, b"\x00\x01a\x01b"));
    }
    let got = events(&mut engine, bytes);
    assert_eq!(got, [error(nghttp2::TOO_MANY_CONTINUATIONS)]);

    // Small blocks that decode to many headers. Those with a newline are dropped.
    for last in *b"b\n" {
        let mut engine = server(Config::new(true));
        let mut block = request_block();
        block.extend(b"\x40\x01a\x7f\x81\x1e");
        block.extend([b'b'; 3967]);
        block.push(last);
        block.extend([0xbe; 10_000]);
        let got = events(&mut engine, frame(1, 5, 1, &block));
        assert_eq!(got, []);
        let sent = frames(&output(&mut engine));
        assert_eq!(
            sent,
            [(3, 0, 1, code::ENHANCE_YOUR_CALM.to_be_bytes().to_vec())]
        );
    }

    // Streams that are reset at once. The session ends after 1000 of them.
    let mut engine = server(Config::new(true));
    let mut bytes = Vec::new();
    for index in 0..1100 {
        bytes.extend(frame(1, 5, index * 2 + 1, &request_block()));
        bytes.extend(frame(3, 0, index * 2 + 1, &code::CANCEL.to_be_bytes()));
    }
    engine.feed(bytes).unwrap();
    while let Some(event) = engine.receive() {
        if let Event::Closed { id, .. } = event {
            engine.release(id);
        }
    }
    let goaway = |frame: &(u8, u8, u32, Vec<u8>)| frame.0 == 7;
    assert!(frames(&output(&mut engine)).iter().any(goaway));

    // Pings whose acknowledgements aren't read.
    let mut engine = server(Config::new(true));
    let mut bytes = Vec::new();
    for _ in 0..1100 {
        bytes.extend(frame(6, 0, 0, &[0; 8]));
    }
    let got = events(&mut engine, bytes);
    assert_eq!(got.last(), Some(&error(nghttp2::FLOODED)));

    // Empty DATA frames.
    let mut engine = server(Config {
        max_invalid_frames: 100,
        ..Config::new(true)
    });
    let mut bytes = frame(1, 4, 1, &request_block());
    for _ in 0..200 {
        bytes.extend(frame(0, 0, 1, &[]));
    }
    let got = events(&mut engine, bytes);
    assert!(matches!(
        got.last(),
        Some(Event::Error { flooded: true, .. })
    ));

    // More streams than allowed, which are refused.
    let mut engine = server(Config::new(true));
    engine.settings(vec![(setting::MAX_CONCURRENT_STREAMS, 10)]);
    let mut bytes = Vec::new();
    for index in 0..20 {
        bytes.extend(frame(1, 5, index * 2 + 1, &request_block()));
    }
    let got = events(&mut engine, bytes);
    let opened = |event: &&Event| matches!(event, Event::Headers { .. });
    assert_eq!(got.iter().filter(opened).count(), 10);
}

/// A linear congruential generator, so that failures can be reproduced.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as usize % limit
    }
}

/// Frames with random contents, some of them valid, never make an engine panic, and what it holds
/// stays accounted for. The bytes sent in response are always whole frames.
#[test]
fn random_frames() {
    let mut random = Random(1);
    for round in 0..3000 {
        let is_server = round % 2 == 0;
        let mut engine = Engine::new(Config::new(is_server));
        engine.settings(Vec::new());
        let mut open = Vec::new();
        if !is_server {
            for _ in 0..3 {
                open.push(engine.request(list(&GET), false, true).unwrap());
            }
        }
        let mut bytes = if is_server {
            PREFACE.to_vec()
        } else {
            Vec::new()
        };
        bytes.extend(frame(4, 0, 0, &[]));
        let block = if is_server {
            request_block()
        } else {
            vec![0x88]
        };
        for _ in 0..random.below(40) {
            let id = random.below(8) as u32;
            let kind = random.below(14) as u8;
            let flags = [0, 1, 4, 5, 8, 0xc, 0x20, 0x2d][random.below(8)];
            let mut payload = match random.below(4) {
                0 => block.clone(),
                1 => vec![0; [0, 4, 5, 6, 8, 12][random.below(6)]],
                2 => (0..random.below(40))
                    .map(|_| random.below(256) as u8)
                    .collect(),
                _ => {
                    let mut block = block.clone();
                    let index = random.below(block.len());
                    block[index] = random.below(256) as u8;
                    block
                }
            };
            if kind == 0 && random.below(2) == 0 {
                payload.resize(random.below(17_000), 1);
            }
            bytes.extend(frame(kind, flags, id, &payload));
        }
        for piece in bytes.chunks(random.below(5000) + 1) {
            engine.feed(piece.to_vec()).unwrap();
            while let Some(event) = engine.receive() {
                match event {
                    Event::Headers { id, .. } => open.push(id),
                    Event::Data { id, bytes } if random.below(2) == 0 => {
                        engine.consumed(id, bytes.len())
                    }
                    Event::Closed { id, .. } if random.below(2) == 0 => engine.release(id),
                    _ => {}
                }
                if !open.is_empty() {
                    let id = open[random.below(open.len())];
                    match random.below(8) {
                        0 => engine.respond(id, list(&[(":status", "200")]), false, true),
                        1 => drop(engine.write(id, vec![Bytes::from(vec![1; 3000])])),
                        2 => engine.end(id),
                        3 => engine.reset(id, code::CANCEL),
                        4 => drop(engine.trailers(id, HeaderList::default())),
                        5 => engine.detach(id),
                        6 => engine.release(id),
                        _ => engine.goaway(0, 0, Vec::new()),
                    }
                }
            }
            let mut sent = output(&mut engine);
            if sent.starts_with(PREFACE) {
                sent.drain(..PREFACE.len());
            }
            frames(&sent);
        }
        let _ = (engine.info(), engine.is_out_of_memory());
    }
}
