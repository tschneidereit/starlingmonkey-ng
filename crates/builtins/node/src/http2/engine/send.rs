// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The sending side of an [`Engine`].

use super::*;

/// Why a frame can't be sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    /// The session or the stream closes, so the frame has no use.
    Closing,
    /// The frame is invalid now, which is reported with this code.
    Invalid(u32),
}

/// Append the header of a frame to `output`.
fn write_header(output: &mut Vec<u8>, length: usize, frame: u8, flags: u8, id: u32) {
    output.extend_from_slice(&(length as u32).to_be_bytes()[1..]);
    output.extend_from_slice(&[frame, flags]);
    output.extend_from_slice(&id.to_be_bytes());
}

impl Engine {
    /// Serialize the queued frames, until something is to be reported, which is returned, or
    /// nothing more can be sent.
    pub fn send(&mut self) -> Option<Event> {
        loop {
            if let Some(event) = self.events.pop_front() {
                return Some(event);
            }
            let frame = match self.urgent.pop_front() {
                Some(frame) => Some(frame),
                None => self.regular.pop_front(),
            };
            if let Some(frame) = frame {
                self.send_frame(frame);
                continue;
            }
            if !self.at_stream_limit() {
                if let Some(opening) = self.openings.pop_front() {
                    self.send_opening(opening);
                    continue;
                }
            }
            if self.send_window <= 0 {
                return None;
            }
            let id = self.sending.pop_front()?;
            self.send_data(id);
        }
    }

    /// The bytes serialized since the last call, and the streams with writes that they complete,
    /// one entry for each write.
    pub fn take_output(&mut self) -> (Vec<u8>, Vec<u32>) {
        (
            std::mem::take(&mut self.output),
            std::mem::take(&mut self.written),
        )
    }

    /// The number of bytes serialized since the last [`Engine::take_output`], or of the stream
    /// `id`'s data that wasn't serialized, if that is more.
    pub fn pending_length(&self, id: u32) -> usize {
        let available = self.handles.get(&id).map_or(0, |handle| handle.available);
        self.output.len().max(available)
    }

    fn write_frame(&mut self, frame: u8, flags: u8, id: u32, payload: &[u8]) {
        write_header(&mut self.output, payload.len(), frame, flags, id);
        self.output.extend_from_slice(payload);
    }

    /// Report that a frame of the type `frame` for the stream `id` can't be sent, unless it has no
    /// use anymore.
    fn refuse(&mut self, id: u32, frame: u8, refusal: Refusal) {
        if let Refusal::Invalid(code) = refusal {
            self.events.push_back(Event::FrameError { id, frame, code });
        }
    }

    fn send_frame(&mut self, frame: Frame) {
        let closing = self.is_closing();
        match frame {
            Frame::Settings(entries) => {
                let mut payload = Vec::with_capacity(entries.len() * 6);
                for (id, value) in entries {
                    payload.extend_from_slice(&id.to_be_bytes());
                    payload.extend_from_slice(&value.to_be_bytes());
                }
                self.write_frame(frame_type::SETTINGS, 0, 0, &payload);
            }
            Frame::SettingsAck => {
                self.queued_acks -= 1;
                if !closing {
                    self.write_frame(frame_type::SETTINGS, flag::ACK, 0, &[]);
                }
            }
            Frame::Ping(payload) => {
                if !self.terminating {
                    self.write_frame(frame_type::PING, 0, 0, &payload);
                }
            }
            Frame::PingAck(payload) => {
                self.queued_acks -= 1;
                if !self.terminating {
                    self.write_frame(frame_type::PING, flag::ACK, 0, &payload);
                }
            }
            Frame::Headers {
                id,
                headers,
                end_stream,
                data,
            } => match self.check_headers(id, closing) {
                Ok(()) => {
                    if self.write_headers(id, None, &headers, end_stream) {
                        self.headers_sent(id, end_stream, data);
                    }
                }
                Err(refusal) => self.refuse(id, frame_type::HEADERS, refusal),
            },
            Frame::PushPromise {
                id,
                promised,
                headers,
            } => {
                let sent = match self.check_push(id, closing) {
                    Ok(()) => self.write_headers(id, Some(promised), &headers, false),
                    Err(refusal) => {
                        self.refuse(id, frame_type::PUSH_PROMISE, refusal);
                        false
                    }
                };
                if sent {
                    if let Some(stream) = self.streams.get_mut(&promised) {
                        let method = headers.get(b":method").unwrap_or_default();
                        stream.message = Message::for_response(method);
                    }
                } else {
                    self.close_stream(promised, code::INTERNAL_ERROR);
                }
            }
            Frame::RstStream { id, code, always } => {
                if !closing && (always || self.streams.contains_key(&id)) {
                    self.write_frame(frame_type::RST_STREAM, 0, id, &code.to_be_bytes());
                    self.close_stream(id, code);
                }
            }
            Frame::WindowUpdate { id, increment } => {
                self.send_window_update(id, increment, closing)
            }
            Frame::Goaway {
                last_stream,
                code,
                data,
                terminate,
            } => {
                let mut payload = Vec::with_capacity(8 + data.len());
                payload.extend_from_slice(&last_stream.to_be_bytes());
                payload.extend_from_slice(&code.to_be_bytes());
                payload.extend_from_slice(&data);
                self.write_frame(frame_type::GOAWAY, 0, 0, &payload);
                self.local_last_id = last_stream;
                self.terminated |= terminate;
                self.goaway_sent = true;
                self.close_after_goaway(last_stream, false);
            }
            Frame::Altsvc { id, origin, value } => {
                let open = self
                    .streams
                    .get(&id)
                    .is_some_and(|stream| stream.state != State::Closing);
                if !closing && (id == 0 || open) {
                    let mut payload = Vec::with_capacity(2 + origin.len() + value.len());
                    payload.extend_from_slice(&(origin.len() as u16).to_be_bytes());
                    payload.extend_from_slice(&origin);
                    payload.extend_from_slice(&value);
                    self.write_frame(frame_type::ALTSVC, 0, id, &payload);
                }
            }
            Frame::Origins(origins) => {
                if !closing {
                    let mut payload = Vec::new();
                    for origin in origins {
                        payload.extend_from_slice(&(origin.len() as u16).to_be_bytes());
                        payload.extend_from_slice(&origin);
                    }
                    self.write_frame(frame_type::ORIGIN, 0, 0, &payload);
                }
            }
        }
    }

    /// Check that headers for the stream `id`, which a response or trailers follow, can be sent.
    fn check_headers(&self, id: u32, closing: bool) -> Result<(), Refusal> {
        let stream = self.streams.get(&id).ok_or(Refusal::Closing)?;
        if closing || stream.state == State::Closing {
            return Err(Refusal::Closing);
        }
        if stream.write_closed || stream.state == State::Reserved {
            return Err(Refusal::Invalid(code::INTERNAL_ERROR));
        }
        Ok(())
    }

    /// Check that a stream can be pushed on the stream `id`.
    fn check_push(&self, id: u32, closing: bool) -> Result<(), Refusal> {
        let stream = self.streams.get(&id).ok_or(Refusal::Closing)?;
        if closing || stream.state == State::Closing {
            return Err(Refusal::Closing);
        }
        if stream.write_closed || !self.remote.enable_push || self.goaway_received {
            return Err(Refusal::Invalid(code::INTERNAL_ERROR));
        }
        Ok(())
    }

    /// Update the stream `id` after its headers were sent. Data follows them if `data`.
    fn headers_sent(&mut self, id: u32, end_stream: bool, data: bool) {
        let server = self.config.server;
        if let Some(stream) = self.streams.get_mut(&id) {
            // The first headers of a server start the response. Informational headers do too, as in
            // nghttp2.
            if server {
                stream.state = State::Open;
            }
            stream.write_closed |= end_stream;
        }
        self.close_if_ended(id);
        if data {
            self.queue_data(id);
        }
    }

    /// Send headers that open a stream.
    fn send_opening(&mut self, opening: Opening) {
        let Opening {
            id,
            headers,
            end_stream,
            pushed,
            canceled,
        } = opening;
        if pushed {
            let refusal = match self.streams.get(&id) {
                None => Some(Refusal::Closing),
                Some(stream) if stream.state == State::Closing || self.is_closing() => {
                    Some(Refusal::Closing)
                }
                Some(_) if self.goaway_received => Some(Refusal::Invalid(code::INTERNAL_ERROR)),
                Some(_) => None,
            };
            if let Some(refusal) = refusal {
                return self.refuse(id, frame_type::HEADERS, refusal);
            }
            if self.write_headers(id, None, &headers, end_stream) {
                if let Some(stream) = self.streams.get_mut(&id) {
                    stream.pushed = false;
                }
                self.outgoing_streams += 1;
                self.headers_sent(id, end_stream, !end_stream);
            }
            return;
        }
        // An opening stream keeps the session from closing.
        self.open_stream(id, State::Opening);
        if let Some(code) = canceled {
            return self.close_stream(id, code);
        }
        if self.goaway_received || self.is_closing() {
            let refusal = Refusal::Invalid(code::INTERNAL_ERROR);
            self.refuse(id, frame_type::HEADERS, refusal);
            return self.close_stream(id, code::REFUSED_STREAM);
        }
        if let Some(stream) = self.streams.get_mut(&id) {
            stream.message = Message::for_response(headers.get(b":method").unwrap_or_default());
        }
        if self.write_headers(id, None, &headers, end_stream) {
            self.headers_sent(id, end_stream, !end_stream);
        } else {
            self.close_stream(id, code::REFUSED_STREAM);
        }
    }

    /// The size of the padding of a frame whose payload has `length` bytes and can have
    /// [`MAX_PAYLOAD`], including the byte that has its length.
    fn padding(&self, length: usize, max_payload: usize) -> usize {
        // The length of the padding has to fit into a byte.
        let most = (max_payload - length).min(256);
        match self.config.padding {
            Padding::None => 0,
            Padding::Max => most,
            Padding::Aligned => ((8 - (length + FRAME_HEADER) % 8) % 8).min(most),
        }
    }

    /// Send a `HEADERS` frame for the stream `id`, or a `PUSH_PROMISE` frame if `promised` is given,
    /// and `CONTINUATION` frames for what doesn't fit. Returns `false`, and reports it, if the
    /// header block is larger than the limit.
    fn write_headers(
        &mut self,
        id: u32,
        promised: Option<u32>,
        headers: &HeaderList,
        end_stream: bool,
    ) -> bool {
        let frame = match promised {
            Some(_) => frame_type::PUSH_PROMISE,
            None => frame_type::HEADERS,
        };
        // The largest size the block can have when it's encoded, as nghttp2 estimates it.
        let estimate = 12
            + headers
                .iter()
                .map(|header| 12 + header.name.len() + header.value.len())
                .sum::<usize>();
        if estimate > self.config.max_send_header_block {
            self.refuse(id, frame, Refusal::Invalid(code::FRAME_SIZE_ERROR));
            return false;
        }
        let mut block = Vec::new();
        if let Some(promised) = promised {
            block.extend_from_slice(&promised.to_be_bytes());
        }
        self.encoder.start(&mut block);
        for header in headers.iter() {
            self.encoder
                .encode(header.name, header.value, header.sensitive, &mut block);
        }
        let mut flags = if end_stream { flag::END_STREAM } else { 0 };
        let first = block.len().min(MAX_PAYLOAD);
        let padding = self.padding(first, MAX_PAYLOAD);
        if first == block.len() {
            flags |= flag::END_HEADERS;
        }
        if padding > 0 {
            flags |= flag::PADDED;
        }
        write_header(&mut self.output, first + padding, frame, flags, id);
        if padding > 0 {
            self.output.push((padding - 1) as u8);
        }
        self.output.extend_from_slice(&block[..first]);
        self.write_padding(padding);
        let mut rest = &block[first..];
        while !rest.is_empty() {
            let (part, tail) = rest.split_at(rest.len().min(MAX_PAYLOAD));
            let flags = if tail.is_empty() {
                flag::END_HEADERS
            } else {
                0
            };
            self.write_frame(frame_type::CONTINUATION, flags, id, part);
            rest = tail;
        }
        true
    }

    /// Append the padding of a frame, `padding` bytes with the byte that has its length.
    fn write_padding(&mut self, padding: usize) {
        self.output
            .resize(self.output.len() + padding.saturating_sub(1), 0);
    }

    fn send_window_update(&mut self, id: u32, increment: u32, closing: bool) {
        let allowed = match self.streams.get(&id) {
            None => id == 0,
            Some(stream) => stream.state != State::Closing && !stream.pushed,
        };
        if closing || !allowed {
            return;
        }
        self.write_frame(frame_type::WINDOW_UPDATE, 0, id, &increment.to_be_bytes());
        // What was consumed since the update was queued can be enough for another one.
        if id == 0 {
            self.receive_window.update_queued = false;
            self.connection_consumed(0);
        } else if let Some(stream) = self.streams.get_mut(&id) {
            stream.receive_window.update_queued = false;
            if !stream.read_closed {
                self.consumed(id, 0);
            }
        }
    }

    /// Send a `DATA` frame of the stream `id`, whose turn it is.
    fn send_data(&mut self, id: u32) {
        let closing = self.terminating;
        let Some(stream) = self.streams.get_mut(&id) else {
            return;
        };
        if closing || stream.write_closed || stream.state == State::Closing {
            stream.sending = Sending::No;
            return;
        }
        let max_length = stream
            .send_window
            .min(self.send_window)
            .min(i64::from(self.remote.max_frame_size))
            .min(MAX_PAYLOAD as i64);
        if max_length <= 0 {
            stream.sending = Sending::WaitsForWindow;
            return;
        }
        let max_length = max_length as usize;
        let Some(handle) = self.handles.get_mut(&id) else {
            stream.sending = Sending::WaitsForData;
            return;
        };
        while handle
            .writes
            .front()
            .is_some_and(|write| write.bytes.is_empty())
        {
            let write = handle.writes.pop_front();
            if write.is_some_and(|write| write.last) && !handle.detached {
                self.events.push_back(Event::Written { id });
            }
        }
        let length = handle.available.min(max_length);
        if length == 0 && !handle.ended {
            stream.sending = Sending::WaitsForData;
            return;
        }
        // The frame has at most 256 bytes of padding.
        if self
            .output
            .try_reserve(FRAME_HEADER + length + 256)
            .is_err()
        {
            stream.sending = Sending::No;
            self.events.push_back(Event::Error {
                code: nghttp2::NOMEM,
                flooded: false,
            });
            return;
        }
        handle.available -= length;
        self.memory -= length;
        let ends = handle.ended && handle.available == 0;
        let trailers = ends && std::mem::take(&mut handle.has_trailers) && !handle.detached;
        if trailers {
            self.events.push_back(Event::WantTrailers { id });
        }
        if ends {
            stream.sending = Sending::No;
        }
        let end_stream = ends && !trailers;
        let padding = self.padding(length, MAX_PAYLOAD.min(max_length));
        if trailers && length + padding == 0 {
            // A frame that is empty and doesn't end the stream has no use, and peers limit how many
            // of those they accept.
            return;
        }
        let mut flags = if end_stream { flag::END_STREAM } else { 0 };
        if padding > 0 {
            flags |= flag::PADDED;
        }
        write_header(
            &mut self.output,
            length + padding,
            frame_type::DATA,
            flags,
            id,
        );
        if padding > 0 {
            self.output.push((padding - 1) as u8);
        }
        self.write_data(id, length);
        self.write_padding(padding);
        let sent = (length + padding) as i64;
        self.send_window -= sent;
        let Some(stream) = self.streams.get_mut(&id) else {
            return;
        };
        stream.send_window -= sent;
        if !ends {
            self.sending.push_back(id);
            return;
        }
        stream.write_closed |= end_stream;
        self.close_if_ended(id);
    }

    /// Append `length` bytes of the writes of the stream `id` to the output, and remove them and
    /// the empty writes after them from its queue.
    fn write_data(&mut self, id: u32, length: usize) {
        let Some(handle) = self.handles.get_mut(&id) else {
            return;
        };
        let mut left = length;
        while let Some(write) = handle.writes.front_mut() {
            if left == 0 && !write.bytes.is_empty() {
                return;
            }
            let part = write.bytes.split_to(left.min(write.bytes.len()));
            self.output.extend_from_slice(&part);
            left -= part.len();
            if write.bytes.is_empty() {
                if write.last {
                    self.written.push(id);
                }
                handle.writes.pop_front();
            }
        }
    }
}
