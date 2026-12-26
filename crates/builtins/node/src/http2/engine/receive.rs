// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The receiving side of an [`Engine`].

use super::*;

/// What is received next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// The preface of the client.
    Preface,
    /// The peer's first frame, which has to be a `SETTINGS` frame.
    FirstFrame,
    Frame,
    /// Bytes are dropped, since the session ends.
    Ignore,
}

/// The part of a header block received so far.
#[derive(Debug)]
struct Block {
    /// The frame that started the block.
    frame: u8,
    flags: u8,
    id: u32,
    /// The stream a `PUSH_PROMISE` frame promises.
    promised: u32,
    bytes: Vec<u8>,
    continuations: usize,
}

/// A `DATA` frame of which a part was received.
#[derive(Debug)]
struct Data {
    id: u32,
    flags: u8,
    /// The length of the frame.
    length: usize,
    /// The number of bytes of the frame that weren't received, without the padding.
    left: usize,
    /// The number of bytes of padding that weren't received.
    padding: usize,
    /// Whether the frame starts with the length of its padding.
    padded: bool,
    /// Whether the data is dropped.
    dropped: bool,
}

/// What follows a reported event once the caller handled it.
#[derive(Clone, Copy, Debug)]
enum After {
    /// The peer ended the stream.
    EndStream(u32),
    /// The peer reset the stream.
    Reset(u32, u32),
    /// The peer sent a `GOAWAY` frame with this last stream ID.
    Goaway(u32),
}

/// The bytes received and not processed, and the frame they belong to.
pub(super) struct Receiver {
    phase: Phase,
    input: Vec<u8>,
    /// The number of bytes of `input` that were processed.
    position: usize,
    block: Option<Block>,
    data: Option<Data>,
    after: Option<After>,
}

impl Receiver {
    pub(super) fn new(server: bool) -> Self {
        Receiver {
            phase: if server {
                Phase::Preface
            } else {
                Phase::FirstFrame
            },
            input: Vec::new(),
            position: 0,
            block: None,
            data: None,
            after: None,
        }
    }

    /// Drop what was received and what will be.
    pub(super) fn ignore(&mut self) {
        self.phase = Phase::Ignore;
        self.input = Vec::new();
        self.position = 0;
        self.block = None;
        self.data = None;
    }

    fn available(&self) -> &[u8] {
        &self.input[self.position..]
    }
}

/// The big-endian integer in `bytes`, which has at most 4 bytes.
fn integer(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .fold(0, |value, &byte| value << 8 | u32::from(byte))
}

/// What to do with a header block.
enum Admission {
    /// Report the headers.
    Accept(Category),
    /// Decode the block, which updates the compression state, and drop the headers.
    Drop,
    /// The session ends.
    Fail,
}

impl Engine {
    /// Add received bytes. They are dropped if the session ended. Fails if allocating room for them
    /// does.
    pub fn feed(&mut self, bytes: Vec<u8>) -> Result<(), std::collections::TryReserveError> {
        if self.receiver.phase == Phase::Ignore || !self.wants_read() {
            return Ok(());
        }
        self.memory += bytes.len();
        let receiver = &mut self.receiver;
        if receiver.position == receiver.input.len() {
            receiver.input = bytes;
            receiver.position = 0;
            return Ok(());
        }
        receiver.input.drain(..receiver.position);
        receiver.position = 0;
        receiver.input.try_reserve(bytes.len())?;
        receiver.input.extend_from_slice(&bytes);
        Ok(())
    }

    /// The next event of what was received, or `None` once more bytes are needed.
    pub fn receive(&mut self) -> Option<Event> {
        loop {
            if let Some(event) = self.events.pop_front() {
                return Some(event);
            }
            if let Some(after) = self.receiver.after.take() {
                self.finish_event(after);
                continue;
            }
            if !self.process() {
                return self.events.pop_front();
            }
        }
    }

    fn finish_event(&mut self, after: After) {
        match after {
            After::EndStream(id) => {
                if let Some(stream) = self.streams.get_mut(&id) {
                    stream.read_closed = true;
                }
                self.close_if_ended(id);
            }
            After::Reset(id, code) => {
                self.close_stream(id, code);
                if self.config.server && !self.goaway_submitted && !self.resets.allows(self.now) {
                    let last = self.last_received_id;
                    self.queue_goaway(code::INTERNAL_ERROR, last, Vec::new(), false);
                }
            }
            After::Goaway(last) => self.close_after_goaway(last, true),
        }
    }

    /// Mark the next `length` received bytes as processed.
    fn advance(&mut self, length: usize) {
        self.receiver.position += length;
        self.memory = self.memory.saturating_sub(length);
    }

    /// Report the error `code` of [`nghttp2`], and drop everything received after it.
    fn fail(&mut self, code: i32, flooded: bool) {
        self.receiver.ignore();
        self.events.push_back(Event::Error { code, flooded });
    }

    /// Count an invalid frame, whose error is `code`. Returns `false` if the session failed because
    /// of it.
    fn invalid_frame(&mut self, code: i32) -> bool {
        let count = self.invalid_frames;
        self.invalid_frames += 1;
        if count > self.config.max_invalid_frames {
            self.fail(nghttp2::CALLBACK_FAILURE, true);
            return false;
        }
        if matches!(
            code,
            nghttp2::STREAM_CLOSED | nghttp2::FLOW_CONTROL | nghttp2::PROTO
        ) {
            self.events.push_back(Event::Error {
                code,
                flooded: false,
            });
        }
        true
    }

    /// End the session because of an invalid frame, whose error is `code`.
    fn invalid_connection(&mut self, code: i32, reason: &str) {
        if !self.invalid_frame(code) {
            return;
        }
        let code = match code {
            nghttp2::STREAM_CLOSED => code::STREAM_CLOSED,
            nghttp2::FLOW_CONTROL => code::FLOW_CONTROL_ERROR,
            nghttp2::FRAME_SIZE_ERROR => code::FRAME_SIZE_ERROR,
            nghttp2::HEADER_COMP => code::COMPRESSION_ERROR,
            nghttp2::PROTO => code::PROTOCOL_ERROR,
            _ => code::INTERNAL_ERROR,
        };
        self.terminate_with_reason(code, reason);
    }

    /// Reset the stream `id` because of an invalid message, whose error is `code`. Returns `false` if
    /// the session failed or ends because of it.
    fn invalid_message(&mut self, id: u32, code: i32) -> bool {
        self.reset(id, code::PROTOCOL_ERROR);
        if !self.invalid_frame(code) {
            return false;
        }
        self.glitch();
        self.receiver.phase != Phase::Ignore
    }

    /// Count a frame that has no use. Ends the session if there are too many.
    fn glitch(&mut self) {
        if !self.terminating && !self.glitches.allows(self.now) {
            self.terminate(code::ENHANCE_YOUR_CALM);
        }
    }

    /// Process what was received up to the next event. Returns `false` if more bytes are needed.
    fn process(&mut self) -> bool {
        match self.receiver.phase {
            Phase::Ignore => {
                let rest = self.receiver.available().len();
                self.advance(rest);
                false
            }
            Phase::Preface => self.process_preface(),
            Phase::FirstFrame | Phase::Frame if self.receiver.data.is_some() => self.process_data(),
            Phase::FirstFrame | Phase::Frame => self.process_frame(),
        }
    }

    fn process_preface(&mut self) -> bool {
        let available = self.receiver.available();
        let length = available.len().min(PREFACE.len());
        if available[..length] != PREFACE[..length] {
            self.fail(nghttp2::BAD_CLIENT_MAGIC, false);
            return true;
        }
        if length < PREFACE.len() {
            return false;
        }
        self.advance(length);
        self.receiver.phase = Phase::FirstFrame;
        true
    }

    fn process_frame(&mut self) -> bool {
        let available = self.receiver.available();
        let Some(header) = available.first_chunk::<FRAME_HEADER>() else {
            return false;
        };
        let buffered = available.len();
        let length = integer(&header[..3]) as usize;
        let (frame, flags) = (header[3], header[4]);
        let id = integer(&header[5..]) & MAX_STREAM_ID;
        if self.receiver.phase == Phase::FirstFrame {
            if frame != frame_type::SETTINGS || flags & flag::ACK != 0 {
                self.events.push_back(Event::Error {
                    code: nghttp2::PROTO,
                    flooded: false,
                });
                self.terminate_with_reason(code::PROTOCOL_ERROR, "SETTINGS expected");
                return true;
            }
            self.receiver.phase = Phase::Frame;
        }
        let block = self.receiver.block.as_ref();
        if let Some((continuations, block_id)) = block.map(|b| (b.continuations, b.id)) {
            if continuations >= MAX_CONTINUATIONS {
                self.fail(nghttp2::TOO_MANY_CONTINUATIONS, false);
                return true;
            }
            if frame != frame_type::CONTINUATION || id != block_id {
                let reason = "unexpected non-CONTINUATION frame or stream_id is invalid";
                self.terminate_with_reason(code::PROTOCOL_ERROR, reason);
                return true;
            }
        }
        if length > self.local.max_frame_size as usize {
            self.terminate_with_reason(code::FRAME_SIZE_ERROR, "too large frame size");
            return true;
        }
        if frame == frame_type::DATA {
            self.advance(FRAME_HEADER);
            self.start_data(id, flags, length);
            return true;
        }
        if buffered < FRAME_HEADER + length {
            return false;
        }
        // The payload is taken out of the input while it is processed, and put back unless the
        // session failed.
        let input = std::mem::take(&mut self.receiver.input);
        let start = self.receiver.position + FRAME_HEADER;
        self.advance(FRAME_HEADER + length);
        self.process_payload(frame, flags, id, &input[start..start + length]);
        if self.receiver.phase == Phase::Ignore {
            self.memory = self
                .memory
                .saturating_sub(input.len() - (start + length).min(input.len()));
        } else {
            self.receiver.input = input;
        }
        true
    }

    fn process_payload(&mut self, frame: u8, flags: u8, id: u32, payload: &[u8]) {
        match frame {
            frame_type::HEADERS | frame_type::PUSH_PROMISE => {
                self.start_block(frame, flags, id, payload)
            }
            frame_type::CONTINUATION => self.continue_block(flags, payload),
            frame_type::PRIORITY => self.on_priority(id, payload),
            frame_type::RST_STREAM => self.on_reset(id, payload),
            frame_type::SETTINGS => self.on_settings(flags, id, payload),
            frame_type::PING => self.on_ping(flags, id, payload),
            frame_type::GOAWAY => self.on_goaway(id, payload),
            frame_type::WINDOW_UPDATE => self.on_window_update(id, payload),
            frame_type::ALTSVC if !self.config.server => self.on_altsvc(id, payload),
            frame_type::ORIGIN if !self.config.server && id == 0 && flags & 0xf0 == 0 => {
                self.on_origins(payload)
            }
            _ => self.glitch(),
        }
    }

    fn frame_size_error(&mut self) {
        self.terminate(code::FRAME_SIZE_ERROR);
    }

    /// Start a `DATA` frame, whose header was processed.
    fn start_data(&mut self, id: u32, flags: u8, length: usize) {
        let mut data = Data {
            id,
            flags,
            length,
            left: length,
            padding: 0,
            padded: flags & flag::PADDED != 0,
            dropped: false,
        };
        let local = self.is_local(id);
        let failure = if id == 0 {
            Some((code::PROTOCOL_ERROR, "DATA: stream_id == 0"))
        } else if self.is_idle(id) {
            Some((code::PROTOCOL_ERROR, "DATA: stream in idle"))
        } else {
            match self.streams.get(&id) {
                None => {
                    data.dropped = true;
                    None
                }
                Some(stream) if stream.read_closed => {
                    Some((code::STREAM_CLOSED, "DATA: stream in half-closed(remote)"))
                }
                Some(stream) => match stream.state {
                    State::Closing => {
                        data.dropped = true;
                        None
                    }
                    State::Opening if local => {
                        Some((code::PROTOCOL_ERROR, "DATA: stream not opened"))
                    }
                    State::Reserved => Some((code::PROTOCOL_ERROR, "DATA: stream in reserved")),
                    _ => None,
                },
            }
        };
        if let Some((code, reason)) = failure {
            self.terminate_with_reason(code, reason);
            return;
        }
        if data.dropped {
            // The padding is dropped with the rest.
            data.padded = false;
        } else if data.padded && length == 0 {
            let reason = "DATA: insufficient padding space";
            self.terminate_with_reason(code::PROTOCOL_ERROR, reason);
            return;
        } else if length <= usize::from(data.padded) && flags & flag::END_STREAM == 0 {
            // An empty frame that doesn't end the stream has no use.
            self.glitch();
        }
        if self.receiver.phase != Phase::Ignore {
            self.receiver.data = Some(data);
        }
    }

    /// Count `length` received bytes in the windows of the connection and of the stream `id`, if
    /// it is given. Returns `false` if the peer wasn't allowed to send them, which ends the
    /// session.
    fn count_received(&mut self, id: Option<u32>, length: usize) -> bool {
        let stream = id.and_then(|id| self.streams.get_mut(&id));
        let allowed = self.receive_window.receive(length)
            && stream.is_none_or(|stream| stream.receive_window.receive(length));
        if !allowed {
            self.terminate(code::FLOW_CONTROL_ERROR);
        }
        allowed
    }

    /// Process the bytes of a `DATA` frame that were received.
    fn process_data(&mut self) -> bool {
        let Some(mut data) = self.receiver.data.take() else {
            return true;
        };
        let available = self.receiver.available();
        if data.padded {
            let Some(&padding) = available.first() else {
                self.receiver.data = Some(data);
                return false;
            };
            data.padded = false;
            data.left -= 1;
            self.advance(1);
            if !self.count_received(Some(data.id), 1) {
                return true;
            }
            self.connection_consumed(1);
            self.consumed(data.id, 1);
            data.padding = usize::from(padding);
            if data.padding > data.left {
                self.terminate_with_reason(code::PROTOCOL_ERROR, "DATA: invalid padding");
                return true;
            }
            data.left -= data.padding;
            self.receiver.data = Some(data);
            return true;
        }
        if data.left + data.padding == 0 {
            self.end_data(&data);
            return true;
        }
        if available.is_empty() {
            self.receiver.data = Some(data);
            return false;
        }
        // The stream can close between two parts of the frame.
        data.dropped |= self
            .streams
            .get(&data.id)
            .is_none_or(|stream| stream.state == State::Closing);
        if data.left == 0 || data.dropped {
            let length = available.len().min(data.left + data.padding);
            let from_data = length.min(data.left);
            data.left -= from_data;
            data.padding -= length - from_data;
            self.advance(length);
            let id = (!data.dropped).then_some(data.id);
            if !self.count_received(id, length) {
                return true;
            }
            self.connection_consumed(length);
            if let Some(id) = id {
                self.consumed(id, length);
            }
            self.receiver.data = Some(data);
            return true;
        }
        let length = available.len().min(data.left);
        let bytes = js::typedarray::try_copy(&available[..length]);
        data.left -= length;
        self.advance(length);
        if !self.count_received(Some(data.id), length) {
            return true;
        }
        let valid = self
            .streams
            .get_mut(&data.id)
            .is_some_and(|stream| stream.message.data(length));
        self.connection_consumed(length);
        if !valid {
            if self.invalid_message(data.id, nghttp2::PROTO) {
                data.dropped = true;
                self.receiver.data = Some(data);
            }
            return true;
        }
        let Some(bytes) = bytes else {
            self.fail(nghttp2::NOMEM, false);
            return true;
        };
        let id = data.id;
        self.receiver.data = Some(data);
        if self.is_attached(id) {
            self.events.push_back(Event::Data { id, bytes });
        }
        true
    }

    /// Finish a `DATA` frame that was received completely.
    fn end_data(&mut self, data: &Data) {
        let end = data.flags & flag::END_STREAM != 0;
        let open = self
            .streams
            .get(&data.id)
            .filter(|stream| stream.state != State::Closing);
        let Some(stream) = open.filter(|_| !data.dropped) else {
            return;
        };
        if end && !stream.message.end_stream() {
            if self.invalid_message(data.id, nghttp2::HTTP_MESSAGING) {
                self.close_reading(data.id);
            }
            return;
        }
        if end {
            if self.is_attached(data.id) {
                self.events.push_back(Event::End { id: data.id });
            }
            self.receiver.after = Some(After::EndStream(data.id));
        } else if data.length == 0 {
            let count = self.invalid_frames;
            self.invalid_frames += 1;
            if count > self.config.max_invalid_frames {
                self.fail(nghttp2::CALLBACK_FAILURE, true);
            }
        }
    }

    /// Start a header block with the payload of a `HEADERS` or `PUSH_PROMISE` frame.
    fn start_block(&mut self, frame: u8, flags: u8, id: u32, payload: &[u8]) {
        let push = frame == frame_type::PUSH_PROMISE;
        let name = if push { "PUSH_PROMISE" } else { "HEADERS" };
        let mut rest = payload;
        let mut padding = 0;
        if flags & flag::PADDED != 0 {
            let Some((&length, tail)) = rest.split_first() else {
                let reason = format!("{name}: insufficient padding space");
                return self.terminate_with_reason(code::PROTOCOL_ERROR, &reason);
            };
            padding = usize::from(length);
            rest = tail;
        }
        let prefix = if push {
            4
        } else if flags & flag::PRIORITY != 0 {
            5
        } else {
            0
        };
        if rest.len() < prefix {
            return self.frame_size_error();
        }
        if padding + prefix > rest.len() {
            let reason = format!("{name}: invalid padding");
            return self.terminate_with_reason(code::PROTOCOL_ERROR, &reason);
        }
        let first = integer(&rest[..prefix.min(4)]) & MAX_STREAM_ID;
        if !push && prefix > 0 && first == id && self.config.server && self.is_idle(id) {
            let reason = "request HEADERS: depend on itself";
            return self.invalid_connection(nghttp2::PROTO, reason);
        }
        let Some(bytes) = js::typedarray::try_copy(&rest[prefix..rest.len() - padding]) else {
            return self.fail(nghttp2::NOMEM, false);
        };
        self.receiver.block = Some(Block {
            frame,
            flags,
            id,
            promised: if push { first } else { 0 },
            bytes,
            continuations: 0,
        });
        if flags & flag::END_HEADERS != 0 {
            self.end_block();
        }
    }

    fn continue_block(&mut self, flags: u8, payload: &[u8]) {
        let Some(block) = &mut self.receiver.block else {
            return self.terminate_with_reason(code::PROTOCOL_ERROR, "CONTINUATION: unexpected");
        };
        block.continuations += 1;
        block.flags |= flags & flag::END_HEADERS;
        if js::typedarray::try_append(&mut block.bytes, payload).is_err() {
            return self.fail(nghttp2::NOMEM, false);
        }
        if flags & flag::END_HEADERS != 0 {
            self.end_block();
        }
    }

    /// Process a header block that was received completely.
    fn end_block(&mut self) {
        let Some(block) = self.receiver.block.take() else {
            return;
        };
        let push = block.frame == frame_type::PUSH_PROMISE;
        let admission = if push {
            self.admit_push(&block)
        } else {
            self.admit_headers(&block)
        };
        // The stream the headers are for.
        let id = if push { block.promised } else { block.id };
        match admission {
            Admission::Accept(category) => self.accept_block(&block, id, category),
            Admission::Drop => {
                if !push {
                    self.glitch();
                }
                if self.decoder.decode(&block.bytes, |_, _, _| {}).is_err() {
                    self.terminate(code::COMPRESSION_ERROR);
                }
            }
            Admission::Fail => {}
        }
    }

    /// Check a `HEADERS` frame, and open the stream if it is new.
    fn admit_headers(&mut self, block: &Block) -> Admission {
        let id = block.id;
        let Some(stream) = self.streams.get_mut(&id) else {
            return self.admit_request(id);
        };
        match stream.state {
            State::Reserved => {
                if self.config.server {
                    let reason = "HEADERS: no HEADERS allowed from client in reserved state";
                    self.invalid_connection(nghttp2::PROTO, reason);
                    return Admission::Fail;
                }
                if self.incoming_streams >= self.local.max_concurrent_streams {
                    let reason = "push response HEADERS: max concurrent streams exceeded";
                    self.invalid_connection(nghttp2::PROTO, reason);
                    return Admission::Fail;
                }
                if self.terminating || self.goaway_sent {
                    return Admission::Drop;
                }
                if self.incoming_streams >= self.pending_max_streams {
                    self.queue_reset(id, code::REFUSED_STREAM, true);
                    return self.admit_after_invalid_frame(nghttp2::REFUSED_STREAM);
                }
                stream.state = State::Open;
                stream.pushed = false;
                self.reserved_streams -= 1;
                self.incoming_streams += 1;
                Admission::Accept(Category::PushResponse)
            }
            _ if stream.read_closed => {
                self.invalid_connection(nghttp2::STREAM_CLOSED, "HEADERS: stream closed");
                Admission::Fail
            }
            State::Closing => Admission::Drop,
            State::Opening if !self.config.server => {
                stream.state = State::Open;
                Admission::Accept(Category::Response)
            }
            _ => Admission::Accept(Category::Headers),
        }
    }

    /// Count an invalid frame that only affects its stream, and drop its headers.
    fn admit_after_invalid_frame(&mut self, code: i32) -> Admission {
        if self.invalid_frame(code) {
            Admission::Drop
        } else {
            Admission::Fail
        }
    }

    /// Check a `HEADERS` frame for the stream `id`, which isn't open.
    fn admit_request(&mut self, id: u32) -> Admission {
        let failure = if id == 0 {
            Some("request HEADERS: stream_id == 0")
        } else if !self.config.server {
            if !self.is_idle(id) {
                return Admission::Drop;
            }
            Some("request HEADERS: client received request")
        } else if self.is_local(id) {
            Some("request HEADERS: invalid stream_id")
        } else if id <= self.last_received_id {
            // The stream closed, possibly before the peer knew.
            return Admission::Drop;
        } else {
            self.last_received_id = id;
            (self.incoming_streams >= self.local.max_concurrent_streams)
                .then_some("request HEADERS: max concurrent streams exceeded")
        };
        if let Some(reason) = failure {
            self.invalid_connection(nghttp2::PROTO, reason);
            return Admission::Fail;
        }
        if self.terminating || self.goaway_sent {
            return Admission::Drop;
        }
        if self.incoming_streams >= self.pending_max_streams {
            self.queue_reset(id, code::REFUSED_STREAM, true);
            return self.admit_after_invalid_frame(nghttp2::REFUSED_STREAM);
        }
        self.open_stream(id, State::Opening);
        self.last_processed_id = id;
        self.admit_stream(id, Category::Request)
    }

    /// Reject the new stream `id` if there are too many streams or if the session's memory is used
    /// up. Too many rejected streams in a row fail the session.
    fn admit_stream(&mut self, id: u32, category: Category) -> Admission {
        if self.handles.len() < self.local.max_concurrent_streams as usize
            && self.has_memory(STREAM_MEMORY)
        {
            self.rejected_streams = 0;
            return Admission::Accept(category);
        }
        let count = self.rejected_streams;
        self.rejected_streams += 1;
        if count > self.config.max_rejected_streams {
            self.fail(nghttp2::CALLBACK_FAILURE, false);
            return Admission::Fail;
        }
        self.reset(id, code::ENHANCE_YOUR_CALM);
        Admission::Drop
    }

    /// Check a `PUSH_PROMISE` frame, and reserve the promised stream.
    fn admit_push(&mut self, block: &Block) -> Admission {
        let (id, promised) = (block.id, block.promised);
        let failure = if id == 0 {
            Some("PUSH_PROMISE: stream_id == 0")
        } else if self.config.server || !self.local.enable_push {
            Some("PUSH_PROMISE: push disabled")
        } else if !self.is_local(id) {
            Some("PUSH_PROMISE: invalid stream_id")
        } else if self.terminating || self.goaway_sent {
            return Admission::Drop;
        } else if promised == 0 || self.is_local(promised) || promised <= self.last_received_id {
            Some("PUSH_PROMISE: invalid promised_stream_id")
        } else if self.is_idle(id) {
            Some("PUSH_PROMISE: stream in idle")
        } else {
            None
        };
        if let Some(reason) = failure {
            self.invalid_connection(nghttp2::PROTO, reason);
            return Admission::Fail;
        }
        self.last_received_id = promised;
        let stream = self
            .streams
            .get(&id)
            .filter(|stream| stream.state != State::Closing);
        let Some(stream) = stream.filter(|_| {
            self.pending_push && self.reserved_streams < self.config.max_reserved_streams
        }) else {
            self.queue_reset(promised, code::CANCEL, true);
            return Admission::Drop;
        };
        if stream.read_closed {
            self.invalid_connection(nghttp2::STREAM_CLOSED, "PUSH_PROMISE: stream closed");
            return Admission::Fail;
        }
        self.open_stream(promised, State::Reserved);
        self.last_processed_id = promised;
        self.admit_stream(promised, Category::Request)
    }

    /// Decode the header block `block` of the stream `id`, and report its headers.
    fn accept_block(&mut self, block: &Block, id: u32, category: Category) {
        let push = block.frame == frame_type::PUSH_PROMISE;
        let end_stream = !push && block.flags & flag::END_STREAM != 0;
        let Some(mut message) = self.streams.get(&id).map(|stream| stream.message) else {
            return;
        };
        let kind = match category {
            Category::Request => BlockKind::Request {
                pushed: push,
                protocol: self.config.server && self.pending_connect_protocol,
            },
            Category::Response | Category::PushResponse => BlockKind::Response,
            Category::Headers if self.config.server => BlockKind::Trailers,
            Category::Headers => message.next_response_kind(),
        };
        let strict = self.config.strict_whitespace;
        let max_pairs = self.config.max_header_pairs;
        let max_list_size = self
            .handles
            .get(&id)
            .map_or(self.local.max_header_list_size, |handle| {
                handle.max_header_list_size
            });
        let max_memory = (max_list_size as usize)
            .min(MAX_FRAME_SIZE_LIMIT)
            .min(self.config.max_session_memory.saturating_sub(self.memory));
        let mut headers = HeaderList::default();
        let mut malformed = false;
        let mut too_large = false;
        let mut dropped = 0;
        let decoded = self.decoder.decode(&block.bytes, |name, value, sensitive| {
            if malformed || too_large || name.is_empty() {
                return;
            }
            match message.header(kind, name, value, strict) {
                Verdict::Keep => {
                    let memory = name.len() + value.len() + HEADER_OVERHEAD;
                    too_large = headers.len() + dropped >= max_pairs
                        || headers.memory() + memory > max_memory
                        || headers.push(name, value, sensitive).is_err();
                }
                // A byte of the block can stand for a header of 4 KB, so the number of headers to
                // validate is limited even if none is reported.
                Verdict::Drop => {
                    dropped += 1;
                    too_large = headers.len() + dropped > max_pairs;
                }
                Verdict::Malformed => malformed = true,
            }
        });
        if decoded.is_err() {
            self.reset(id, code::COMPRESSION_ERROR);
            self.terminate(code::COMPRESSION_ERROR);
            return;
        }
        if malformed {
            self.invalid_message(id, nghttp2::HTTP_HEADER);
            return;
        }
        if too_large {
            self.reset(id, code::ENHANCE_YOUR_CALM);
            return;
        }
        if !message.end_block(kind, end_stream) {
            if self.invalid_message(id, nghttp2::HTTP_MESSAGING) && end_stream {
                self.close_reading(id);
            }
            return;
        }
        if let Some(stream) = self.streams.get_mut(&id) {
            stream.message = message;
        }
        let memory = headers.memory();
        match self.handles.get_mut(&id) {
            Some(handle) => {
                handle.headers_memory += memory;
                self.memory += memory;
            }
            None => self.add_handle(
                id,
                Handle {
                    headers_memory: memory,
                    // A client can't write to a pushed stream.
                    ended: push,
                    ..Handle::default()
                },
            ),
        }
        if self.is_attached(id) {
            self.events.push_back(Event::Headers {
                id,
                category,
                flags: block.flags,
                headers,
            });
        }
        if end_stream {
            self.receiver.after = Some(After::EndStream(id));
        }
    }

    /// Record that the peer ended the stream `id`, which is being reset.
    fn close_reading(&mut self, id: u32) {
        if let Some(stream) = self.streams.get_mut(&id) {
            stream.read_closed = true;
        }
    }

    /// Check a `PRIORITY` frame, which has no effect.
    fn on_priority(&mut self, id: u32, payload: &[u8]) {
        if payload.len() != 5 {
            return self.frame_size_error();
        }
        self.glitch();
        if id == 0 {
            self.invalid_connection(nghttp2::PROTO, "PRIORITY: stream_id == 0");
        }
    }

    fn on_reset(&mut self, id: u32, payload: &[u8]) {
        if payload.len() != 4 {
            return self.frame_size_error();
        }
        if id == 0 {
            return self.invalid_connection(nghttp2::PROTO, "RST_STREAM: stream_id == 0");
        }
        if self.is_idle(id) {
            return self.invalid_connection(nghttp2::PROTO, "RST_STREAM: stream in idle");
        }
        if let Some(stream) = self.streams.get_mut(&id) {
            stream.read_closed = true;
        }
        self.receiver.after = Some(After::Reset(id, integer(payload)));
    }

    fn on_settings(&mut self, flags: u8, id: u32, payload: &[u8]) {
        let ack = flags & flag::ACK != 0;
        if payload.len() % 6 != 0 || (ack && !payload.is_empty()) {
            return self.frame_size_error();
        }
        if ack {
            if id != 0 {
                return self.invalid_connection(nghttp2::PROTO, "SETTINGS: stream_id != 0");
            }
            return self.on_settings_ack();
        }
        if self.queued_acks >= MAX_QUEUED_ACKS {
            return self.fail(nghttp2::FLOODED, false);
        }
        if payload.len() / 6 > self.config.max_settings {
            let reason = "SETTINGS: too many setting entries";
            return self.terminate_with_reason(code::ENHANCE_YOUR_CALM, reason);
        }
        if id != 0 {
            return self.invalid_connection(nghttp2::PROTO, "SETTINGS: stream_id != 0");
        }
        if !self.remote_received {
            self.remote_received = true;
            self.remote.max_concurrent_streams = u32::MAX;
        }
        for entry in payload.as_chunks::<6>().0 {
            let id = integer(&entry[..2]) as u16;
            let value = integer(&entry[2..]);
            if let Err((code, reason)) = self.apply_remote_setting(id, value) {
                return self.invalid_connection(code, reason);
            }
        }
        if !self.is_closing() {
            self.queued_acks += 1;
            self.urgent.push_back(Frame::SettingsAck);
        }
        self.events.push_back(Event::Settings);
    }

    /// Apply a setting of the peer. Fails with an error of [`nghttp2`] and its reason.
    fn apply_remote_setting(&mut self, id: u16, value: u32) -> Result<(), (i32, &'static str)> {
        match id {
            setting::HEADER_TABLE_SIZE => self.encoder.set_peer_limit(value as usize),
            setting::ENABLE_PUSH => {
                if value > 1 {
                    return Err((nghttp2::PROTO, "SETTINGS: invalid SETTINGS_ENBLE_PUSH"));
                }
                if !self.config.server && value != 0 {
                    let reason = "SETTINGS: server attempted to enable push";
                    return Err((nghttp2::PROTO, reason));
                }
            }
            setting::INITIAL_WINDOW_SIZE => {
                if i64::from(value) > MAX_WINDOW {
                    let reason = "SETTINGS: too large SETTINGS_INITIAL_WINDOW_SIZE";
                    return Err((nghttp2::FLOW_CONTROL, reason));
                }
                self.resize_send_windows(value)?;
            }
            setting::MAX_FRAME_SIZE => {
                if !(MAX_PAYLOAD..=MAX_FRAME_SIZE_LIMIT).contains(&(value as usize)) {
                    let reason = "SETTINGS: invalid SETTINGS_MAX_FRAME_SIZE";
                    return Err((nghttp2::PROTO, reason));
                }
            }
            setting::ENABLE_CONNECT_PROTOCOL => {
                if value > 1 {
                    let reason = "SETTINGS: invalid SETTINGS_ENABLE_CONNECT_PROTOCOL";
                    return Err((nghttp2::PROTO, reason));
                }
                if !self.config.server && self.remote.enable_connect_protocol && value == 0 {
                    let reason =
                        "SETTINGS: server attempted to disable SETTINGS_ENABLE_CONNECT_PROTOCOL";
                    return Err((nghttp2::PROTO, reason));
                }
            }
            id if self.config.remote_custom_settings.contains(&id) => {
                self.remote.set_custom(id, value)
            }
            _ => {}
        }
        self.remote.set(id, value);
        Ok(())
    }

    /// Change the windows of the open streams for a new `SETTINGS_INITIAL_WINDOW_SIZE` of the
    /// peer.
    fn resize_send_windows(&mut self, size: u32) -> Result<(), (i32, &'static str)> {
        let delta = i64::from(size) - i64::from(self.remote.initial_window_size);
        let mut opened = Vec::new();
        for (&id, stream) in &mut self.streams {
            stream.send_window += delta;
            if stream.send_window > MAX_WINDOW {
                return Err((nghttp2::FLOW_CONTROL, ""));
            }
            if stream.send_window > 0 && stream.sending == Sending::WaitsForWindow {
                opened.push(id);
            }
        }
        for id in opened {
            self.queue_data(id);
        }
        Ok(())
    }

    /// Apply the oldest settings that weren't acknowledged.
    fn on_settings_ack(&mut self) {
        let Some(entries) = self.unacknowledged.pop_front() else {
            return self.invalid_connection(nghttp2::PROTO, "SETTINGS: unexpected ACK");
        };
        for (id, value) in entries {
            match id {
                setting::HEADER_TABLE_SIZE => self.decoder.set_limit(value as usize),
                setting::INITIAL_WINDOW_SIZE => {
                    let delta = i64::from(value) - i64::from(self.local.initial_window_size);
                    let ids: Vec<u32> = self.streams.keys().copied().collect();
                    for id in ids {
                        if let Some(stream) = self.streams.get_mut(&id) {
                            stream.receive_window.size += delta;
                        }
                        self.consumed(id, 0);
                    }
                }
                _ => {}
            }
            self.local.set(id, value);
        }
        self.events.push_back(Event::SettingsAck);
    }

    fn on_ping(&mut self, flags: u8, id: u32, payload: &[u8]) {
        let Ok(payload) = <[u8; 8]>::try_from(payload) else {
            return self.frame_size_error();
        };
        if id != 0 {
            return self.invalid_connection(nghttp2::PROTO, "PING: stream_id != 0");
        }
        if flags & flag::ACK != 0 {
            self.events.push_back(Event::PingAck(payload));
            return;
        }
        if !self.is_closing() {
            if self.queued_acks >= MAX_QUEUED_ACKS {
                return self.fail(nghttp2::FLOODED, false);
            }
            self.queued_acks += 1;
            self.urgent.push_back(Frame::PingAck(payload));
        }
        self.events.push_back(Event::Ping(payload));
    }

    fn on_goaway(&mut self, id: u32, payload: &[u8]) {
        let Some((header, data)) = payload.split_first_chunk::<8>() else {
            return self.frame_size_error();
        };
        if id != 0 {
            return self.invalid_connection(nghttp2::PROTO, "GOAWAY: stream_id != 0");
        }
        let last_stream = integer(&header[..4]) & MAX_STREAM_ID;
        if (last_stream > 0 && !self.is_local(last_stream)) || last_stream > self.remote_last_id {
            return self.invalid_connection(nghttp2::PROTO, "GOAWAY: invalid last_stream_id");
        }
        self.goaway_received = true;
        self.remote_last_id = last_stream;
        self.events.push_back(Event::Goaway {
            code: integer(&header[4..]),
            last_stream,
            data: data.to_vec(),
        });
        self.receiver.after = Some(After::Goaway(last_stream));
    }

    fn on_window_update(&mut self, id: u32, payload: &[u8]) {
        if payload.len() != 4 {
            return self.frame_size_error();
        }
        let increment = i64::from(integer(payload) & MAX_STREAM_ID);
        if id != 0 && self.is_idle(id) {
            return self.invalid_connection(nghttp2::PROTO, "WINDOW_UPDATE to idle stream");
        }
        let stream = self.streams.get_mut(&id);
        if id != 0 && stream.is_none() {
            return;
        }
        let reserved = stream
            .as_ref()
            .is_some_and(|stream| stream.pushed && stream.write_closed);
        if reserved {
            let reason = "WINDOW_UPADATE to reserved stream";
            return self.invalid_connection(nghttp2::PROTO, reason);
        }
        if increment == 0 {
            let reason = "WINDOW_UPDATE: window_size_increment == 0";
            return self.invalid_connection(nghttp2::PROTO, reason);
        }
        let (window, waits) = match stream {
            Some(stream) => (
                &mut stream.send_window,
                stream.sending == Sending::WaitsForWindow,
            ),
            None => (&mut self.send_window, false),
        };
        *window += increment;
        let window = *window;
        if window > MAX_WINDOW {
            let reason = "WINDOW_UPDATE: window size overflow";
            return self.invalid_connection(nghttp2::FLOW_CONTROL, reason);
        }
        if waits && window > 0 {
            self.queue_data(id);
        }
    }

    fn on_altsvc(&mut self, id: u32, payload: &[u8]) {
        let Some((length, rest)) = payload.split_first_chunk::<2>() else {
            return self.frame_size_error();
        };
        let Some((origin, value)) = rest.split_at_checked(integer(length) as usize) else {
            return self.frame_size_error();
        };
        if (id == 0) == origin.is_empty() {
            self.invalid_frame(nghttp2::PROTO);
            return;
        }
        let open = self
            .streams
            .get(&id)
            .is_some_and(|stream| stream.state != State::Closing);
        if id != 0 && !open {
            return;
        }
        if value.is_empty() {
            self.invalid_frame(nghttp2::PROTO);
            return;
        }
        self.events.push_back(Event::Altsvc {
            id,
            origin: origin.to_vec(),
            value: value.to_vec(),
        });
    }

    /// Report the origins of an `ORIGIN` frame. Malformed frames are dropped.
    fn on_origins(&mut self, payload: &[u8]) {
        let mut origins = Vec::new();
        let mut rest = payload;
        while !rest.is_empty() {
            let Some((length, tail)) = rest.split_first_chunk::<2>() else {
                return;
            };
            let Some((origin, tail)) = tail.split_at_checked(integer(length) as usize) else {
                return;
            };
            if !origin.is_empty() {
                origins.push(origin.to_vec());
            }
            rest = tail;
        }
        self.events.push_back(Event::Origins(origins));
    }
}
