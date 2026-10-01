// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! Tests of the debugger's sequencer, native transports and serve loop, using the items
//! `debugger::internals` exports.

#![cfg(not(target_arch = "wasm32"))]

mod sequencer {
    use debugger::internals::Sequencer;

    #[test]
    fn sequencer_numbers_messages_from_one() {
        let mut sequencer = Sequencer::default();
        assert_eq!(
            sequencer.stamp(r#"{"type":"event","body":{"b":1,"a":2}}"#),
            r#"{"seq":1,"type":"event","body":{"b":1,"a":2}}"#
        );
        assert_eq!(sequencer.stamp("{}"), r#"{"seq":2}"#);
        assert_eq!(sequencer.stamp("[1]"), "[1]");
        assert_eq!(sequencer.stamp(r#"{"a":1}"#), r#"{"seq":3,"a":1}"#);
    }
}

mod threads {
    use std::io::{self, BufReader, Write};
    use std::sync::{Arc, Mutex};

    use dap_framing::{read_message, write_message, MAX_CONTENT_LENGTH};
    use debugger::internals::{Connection, Received, ThreadConnection, Utf8Chunks};
    use futures_lite::future::block_on;

    /// A writer that appends to a buffer the test reads afterwards.
    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<u8>>>);

    impl Write for Recorder {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn messages_arrive_in_order_and_close_writes_every_queued_message() {
        let mut wire = Vec::new();
        write_message(&mut wire, r#"{"a":1}"#).unwrap();
        write_message(&mut wire, r#"{"b":2}"#).unwrap();
        let written = Recorder::default();
        let connection =
            ThreadConnection::new(io::Cursor::new(wire), written.clone(), None).unwrap();

        assert_eq!(connection.recv_blocking().as_deref(), Some(r#"{"a":1}"#));
        block_on(connection.ready());
        assert!(matches!(connection.try_recv(), Received::Message(m) if m == r#"{"b":2}"#));
        block_on(connection.ready());
        assert!(matches!(connection.try_recv(), Received::Closed));
        assert_eq!(connection.recv_blocking(), None);

        connection.send(r#"{"event":"first"}"#.to_string());
        connection.close(vec![r#"{"event":"last"}"#.to_string()]);
        connection.send(r#"{"event":"dropped"}"#.to_string());

        let bytes = written.0.lock().unwrap().clone();
        let mut reader = BufReader::new(&bytes[..]);
        let mut messages = Vec::new();
        while let Some(body) = read_message(&mut reader).unwrap() {
            messages.push(serde_json::from_str::<serde_json::Value>(&body).unwrap());
        }
        assert_eq!(
            messages,
            [
                serde_json::json!({ "event": "first", "seq": 1 }),
                serde_json::json!({ "event": "last", "seq": 2 }),
            ]
        );
    }

    #[test]
    fn a_message_over_the_maximum_length_ends_the_connection() {
        let mut wire = Vec::new();
        write_message(&mut wire, r#"{"a":1}"#).unwrap();
        let oversized = format!("Content-Length: {}\r\n\r\n", MAX_CONTENT_LENGTH + 1);
        wire.extend_from_slice(oversized.as_bytes());
        write_message(&mut wire, r#"{"b":2}"#).unwrap();
        let connection = ThreadConnection::new(io::Cursor::new(wire), io::sink(), None).unwrap();

        assert_eq!(connection.recv_blocking().as_deref(), Some(r#"{"a":1}"#));
        assert_eq!(connection.recv_blocking(), None);
    }

    #[test]
    fn a_body_that_is_not_utf8_is_discarded_and_a_malformed_header_ends_the_connection() {
        let mut wire = Vec::new();
        write_message(&mut wire, r#"{"a":1}"#).unwrap();
        wire.extend_from_slice(b"Content-Length: 1\r\n\r\n\xff");
        write_message(&mut wire, r#"{"b":2}"#).unwrap();
        wire.extend_from_slice(b"Content-Length: abc\r\n\r\n");
        write_message(&mut wire, r#"{"c":3}"#).unwrap();
        let connection = ThreadConnection::new(io::Cursor::new(wire), io::sink(), None).unwrap();

        assert_eq!(connection.recv_blocking().as_deref(), Some(r#"{"a":1}"#));
        assert_eq!(connection.recv_blocking().as_deref(), Some(r#"{"b":2}"#));
        assert_eq!(connection.recv_blocking(), None);
    }

    /// A writer whose writes fail with `TimedOut`, and a reader that never ends.
    struct Stalled;

    impl Write for Stalled {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::TimedOut.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl io::Read for Stalled {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            std::thread::park();
            Ok(0)
        }
    }

    #[test]
    fn a_failed_write_ends_the_connection_while_the_input_stays_open() {
        let connection = ThreadConnection::new(Stalled, Stalled, None).unwrap();
        connection.send(r#"{"type":"event","event":"output"}"#.to_string());
        assert!(matches!(
            connection.recv_timeout(std::time::Duration::from_secs(10)),
            Received::Closed
        ));
        assert!(matches!(connection.try_recv(), Received::Closed));
        assert_eq!(connection.recv_blocking(), None);
    }

    #[test]
    fn recv_timeout_returns_empty_once_the_timeout_elapsed() {
        let connection = ThreadConnection::new(Stalled, io::sink(), None).unwrap();
        assert!(matches!(
            connection.recv_timeout(std::time::Duration::from_millis(50)),
            Received::Empty
        ));
    }

    #[test]
    fn a_character_split_between_chunks_is_decoded_whole() {
        let mut text = Utf8Chunks::default();
        let mut decoded = String::new();
        for byte in "aé€😀".as_bytes() {
            decoded.push_str(&text.push(std::slice::from_ref(byte)));
        }
        assert_eq!(decoded, "aé€😀");
    }

    #[test]
    fn invalid_bytes_become_replacement_characters() {
        let mut text = Utf8Chunks::default();
        assert_eq!(text.push(b"a\xffb\xe2"), "a\u{FFFD}b");
        assert_eq!(text.push(b"\x82\xac"), "€");
        assert_eq!(text.push(b"\xe2\x28"), "\u{FFFD}(");
    }

    #[test]
    fn a_message_peeked_by_ready_is_received_next() {
        let mut wire = Vec::new();
        write_message(&mut wire, r#"{"a":1}"#).unwrap();
        write_message(&mut wire, r#"{"b":2}"#).unwrap();
        let connection = ThreadConnection::new(io::Cursor::new(wire), io::sink(), None).unwrap();

        block_on(connection.ready());
        assert_eq!(connection.recv_blocking().as_deref(), Some(r#"{"a":1}"#));
        assert_eq!(connection.recv_blocking().as_deref(), Some(r#"{"b":2}"#));
        assert_eq!(connection.recv_blocking(), None);
    }
}

mod tcp {
    use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
    use std::task::{Context, Waker};
    use std::time::{Duration, Instant};

    use debugger::internals::{listen, open, Connection, Listener};

    /// The write timeout of the connection to a client that does not read.
    const WRITE_TIMEOUT: Duration = Duration::from_millis(200);

    /// How long a `close` that ends after the write timeout may take on a loaded machine.
    const CLOSE_LIMIT: Duration = Duration::from_secs(30);

    #[test]
    fn a_connection_is_accepted_only_once_one_is_asked_for() {
        let (listener, bound) = listen(IpAddr::V4(Ipv4Addr::LOCALHOST), 0).unwrap();
        let _first = TcpStream::connect(bound).unwrap();
        let _second = TcpStream::connect(bound).unwrap();
        assert!(listener.accept_blocking().is_some());
        std::thread::sleep(Duration::from_millis(200));
        assert!(listener.try_accept().is_none());
        assert!(listener.accept_blocking().is_some());
    }

    #[test]
    fn dropping_a_listener_with_a_request_outstanding_closes_its_socket() {
        let (listener, bound) = listen(IpAddr::V4(Ipv4Addr::LOCALHOST), 0).unwrap();
        {
            let mut ready = listener.ready();
            assert!(ready
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending());
        }
        drop(listener);
        TcpListener::bind(bound).unwrap();
    }

    #[test]
    fn closing_a_connection_to_a_client_that_does_not_read_ends_after_the_write_timeout() {
        let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let client = TcpStream::connect(server.local_addr().unwrap()).unwrap();
        let (_peer, _) = server.accept().unwrap();
        let connection = open(client, WRITE_TIMEOUT).unwrap();
        let chunk = format!("\"{}\"", "x".repeat(1024 * 1024));
        for _ in 0..16 {
            connection.send(chunk.clone());
        }
        let start = Instant::now();
        connection.close(Vec::new());
        let elapsed = start.elapsed();
        assert!(
            (WRITE_TIMEOUT..CLOSE_LIMIT).contains(&elapsed),
            "{elapsed:?}"
        );
    }
}

mod session {
    use std::cell::Cell;
    use std::future::Future;
    use std::rc::Rc;
    use std::task::{Context, Waker};

    use core_runtime::config::RuntimeConfig;
    use core_runtime::event_loop::{request_stop, with_active_event_loop, EventLoop, Task, TaskId};
    use core_runtime::runtime::Runtime;
    use debugger::internals::{debugger_loop, release};
    use debugger::{serve_while_running, RunningLoop};
    use js::error::ExnThrown;
    use js::gc::scope::Scope;
    use js::native::JSTracer;

    /// Sets a flag when it runs.
    struct SetFlag(Rc<Cell<bool>>);

    impl Task for SetFlag {
        fn kind(&self) -> &'static str {
            "set-flag"
        }

        fn run(self: Box<Self>, _scope: &Scope<'_>, _id: TaskId) -> Result<(), ExnThrown> {
            self.0.set(true);
            Ok(())
        }

        fn trace(&self, _trc: *mut JSTracer) {}
    }

    /// Counts its runs, requests that the active loop stop, and queues itself again until it ran
    /// three times.
    struct StopAndRequeue(Rc<Cell<u32>>);

    impl Task for StopAndRequeue {
        fn kind(&self) -> &'static str {
            "stop-and-requeue"
        }

        fn run(self: Box<Self>, _scope: &Scope<'_>, _id: TaskId) -> Result<(), ExnThrown> {
            let runs = self.0.get() + 1;
            self.0.set(runs);
            request_stop();
            if runs < 3 {
                with_active_event_loop(|event_loop| event_loop.queue_ready(self));
            }
            Ok(())
        }

        fn trace(&self, _trc: *mut JSTracer) {}
    }

    /// Poll `serve_while_running` once, without a session, with a ready task queued on its loop:
    /// the debugger's event loop with `RunningLoop::Debugger` if `use_debugger_loop` is set, and
    /// another loop with `RunningLoop::Content` otherwise. Returns whether the task ran.
    fn task_ran(runtime: &Runtime, use_debugger_loop: bool) -> bool {
        let content = runtime.default_global();
        let content_loop = EventLoop::new();
        let state = debugger_loop(runtime);
        let (event_loop, running) = if use_debugger_loop {
            (state.event_loop(), RunningLoop::Debugger)
        } else {
            (&content_loop, RunningLoop::Content(&content_loop))
        };
        let ran = Rc::new(Cell::new(false));
        event_loop.queue_ready(Box::new(SetFlag(Rc::clone(&ran))));
        {
            // SAFETY: `content` keeps its realm entered and outlives the future, which is dropped
            // at the end of this block.
            let serve = unsafe {
                serve_while_running(content.raw_cx_no_gc(), running, |_| std::future::pending())
            };
            let mut serve = std::pin::pin!(serve);
            let mut cx = Context::from_waker(Waker::noop());
            assert!(serve.as_mut().poll(&mut cx).is_pending());
        }
        release(runtime);
        ran.get()
    }

    #[test]
    fn serve_while_running_drives_only_the_debugger_loop() {
        let runtime = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
        assert!(!task_ran(&runtime, false));
        assert!(task_ran(&runtime, true));
    }

    #[test]
    fn serve_while_running_does_not_restart_a_stopped_loop_without_a_dispatch() {
        let runtime = Runtime::init(&RuntimeConfig::default()).expect("runtime init");
        let content = runtime.default_global();
        let state = debugger_loop(&runtime);
        let runs = Rc::new(Cell::new(0));
        state
            .event_loop()
            .queue_ready(Box::new(StopAndRequeue(Rc::clone(&runs))));
        {
            // SAFETY: `content` keeps its realm entered and outlives the future, which is dropped
            // at the end of this block.
            let serve = unsafe {
                serve_while_running(content.raw_cx_no_gc(), RunningLoop::Debugger, |_| {
                    std::future::pending()
                })
            };
            let mut serve = std::pin::pin!(serve);
            let mut cx = Context::from_waker(Waker::noop());
            assert!(serve.as_mut().poll(&mut cx).is_pending());
        }
        release(&runtime);
        assert_eq!(runs.get(), 1);
    }
}
