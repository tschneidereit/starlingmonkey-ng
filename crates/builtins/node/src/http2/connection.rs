// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The I/O of a session: the bytes between its [`Engine`](super::engine::Engine) and its socket,
//! and the events of the engine. It follows the `Http2Session` of Node.js's `src/node_http2.cc`,
//! which determines when frames are written: once the received bytes were processed, or in an
//! immediate.

use js::conversion::ToJSVal;
use js::error::{ExnThrown, OutOfMemory, ThrowException};
use js::function::CallbackArgs;
use js::gc::handle::{Heap, OptionHeapExt};
use js::gc::scope::Scope;
use js::native::Value;
use js::prelude::HandleValue;
use js::{Function, Object};

use super::engine::{code, nghttp2, Event};
use super::session::{self, SessionState};
use super::stream;

/// Whether small writes to the socket are combined. `wasi:sockets` can't turn Nagle's algorithm off,
/// so a small write waits until the peer acknowledged the one before, and peers can delay that by
/// 40 ms. Responses are often sent in two or three parts in successive turns of the event loop.
const COMBINES_WRITES: bool = cfg!(target_family = "wasm");

/// The number of held bytes that are written at once.
const MAX_HELD: usize = 128 * 1024;

/// The number of immediates without new frames after which held bytes are written.
const QUIET_TURNS: u32 = 2;

/// The number of immediates after which held bytes are written.
const MAX_HELD_TURNS: u32 = 8;

/// The state of a session's I/O.
#[derive(Default)]
pub(super) struct Io {
    /// Whether frames are being serialized, or their write is in progress.
    sending: bool,
    /// Whether the events of received bytes are being handled.
    receiving: bool,
    /// Whether [`received`] is running, which sends what the events queue.
    in_scope: bool,
    write_scheduled: bool,
    write_in_progress: bool,
    /// Whether the write in progress was started by the caller, and whether it completed already.
    writing: bool,
    written: bool,
    /// Whether the socket stopped reading.
    reading_stopped: bool,
    /// Whether [`close`] was called.
    closing: bool,
    /// The arguments of a [`close`] that waits until the received bytes were processed.
    close_pending: Option<(u32, bool)>,
    /// Whether the engine sent its last frames, so nothing is sent anymore.
    closed: bool,
    /// Whether the session is to be detached from its socket once the frames were serialized.
    finish_pending: bool,
    /// Whether the session was closed, so it's destroyed once the engine is done.
    graceful: bool,
    goaway_submitted: bool,
    /// The number of writes, and the number of them when the idle timer last fired.
    writes: u64,
    writes_seen: u64,
    /// The streams to reset once the frames before that were sent, and the codes to reset them with.
    pending_resets: Vec<(u32, u32)>,
    held: Held,
}

/// The bytes that wait to be written with those of the next turns of the event loop, if
/// [`COMBINES_WRITES`].
#[derive(Default)]
struct Held {
    bytes: Vec<u8>,
    /// Whether the immediate that sends the held bytes is pending, and whether it is running.
    scheduled: bool,
    running: bool,
    /// The number of immediates since the first of the bytes was held, and since the last was.
    turns: u32,
    quiet_turns: u32,
}

impl Held {
    /// Add `output`, and return everything to write now, or `None` if it is held. `flush` writes it in
    /// any case. Fails if allocating room for the bytes does.
    fn add(
        &mut self,
        output: Vec<u8>,
        flush: bool,
    ) -> Result<Option<Vec<u8>>, std::collections::TryReserveError> {
        let turn = u32::from(self.running);
        self.turns += turn;
        self.quiet_turns = if output.is_empty() {
            self.quiet_turns + turn
        } else {
            0
        };
        if self.bytes.is_empty() {
            self.bytes = output;
        } else {
            js::typedarray::try_append(&mut self.bytes, &output)?;
        }
        let waited = self.quiet_turns >= QUIET_TURNS || self.turns >= MAX_HELD_TURNS;
        if self.bytes.is_empty() || flush || waited || self.bytes.len() >= MAX_HELD {
            self.turns = 0;
            self.quiet_turns = 0;
            return Ok(Some(std::mem::take(&mut self.bytes)));
        }
        Ok(None)
    }
}

impl Io {
    /// A `GOAWAY` frame was queued by code.
    pub(super) fn goaway_submitted(&mut self) {
        self.goaway_submitted = true;
    }

    /// Destroy the session once the engine is done.
    pub(super) fn close_gracefully(&mut self) {
        self.graceful = true;
    }

    /// A stream wrote data, so the next call of [`Io::sent_since_last_timeout`] returns `true` if the
    /// session ever wrote.
    pub(super) fn data_written(&mut self) {
        self.writes_seen = 0;
    }

    /// Whether a write to the socket was started since the last call.
    pub(super) fn sent_since_last_timeout(&mut self) -> bool {
        std::mem::replace(&mut self.writes_seen, self.writes) != self.writes
    }

    /// Reset the stream `id` with `code` once the frames before that were sent.
    fn add_pending_reset(&mut self, id: u32, code: u32) {
        self.take_pending_reset(id);
        self.pending_resets.push((id, code));
    }

    /// Remove the pending reset of the stream `id`, and return its code.
    fn take_pending_reset(&mut self, id: u32) -> Option<u32> {
        let index = self
            .pending_resets
            .iter()
            .position(|(pending, _)| *pending == id)?;
        Some(self.pending_resets.remove(index).1)
    }
}

/// Handle the result of code that an event called. An exception is reported as uncaught, as
/// Node.js reports the exceptions of its callbacks. Fails if the code was terminated.
fn report(scope: &Scope<'_>, result: Result<(), ExnThrown>) -> Result<(), ExnThrown> {
    if result.is_err() {
        if !js::exception::is_pending(scope) {
            return Err(ExnThrown);
        }
        core_runtime::event_loop::handle_and_clear_exception(scope);
    }
    Ok(())
}

/// The socket of `session` received `bytes`. If `top_level`, no JavaScript is running, and the tick
/// queue and microtasks run after each event. Returns whether the socket is to read on.
pub(crate) fn received(
    scope: &Scope<'_>,
    session: Object<'_>,
    bytes: Vec<u8>,
    top_level: bool,
) -> Result<bool, ExnThrown> {
    let state = session::state_of(scope, session)?;
    let owns_scope = {
        let mut data = state.data_mut();
        let Some(engine) = data.engine.as_mut() else {
            // The bytes that arrive after the session closed are dropped.
            return Ok(true);
        };
        if engine.feed(bytes).is_err() {
            drop(data);
            return Err(OutOfMemory.throw(scope));
        }
        let owns_scope = !data.io.in_scope && !data.io.write_scheduled;
        data.io.in_scope |= owns_scope;
        owns_scope
    };
    let result = process(scope, session, top_level);
    if owns_scope {
        state.data_mut().io.in_scope = false;
    }
    result?;
    let mut data = state.data_mut();
    stop_reading_if_done(&mut data);
    let read_on = !data.io.reading_stopped;
    drop(data);
    schedule_write(scope, session)?;
    Ok(read_on)
}

/// Stop reading from the socket while a write is in progress, and once the engine doesn't process
/// what the peer sends anymore.
fn stop_reading_if_done(data: &mut session::SessionStateImpl) {
    if data.io.reading_stopped || data.io.closing {
        return;
    }
    let wants_read = data
        .engine
        .as_ref()
        .is_some_and(|engine| engine.wants_read());
    data.io.reading_stopped = !wants_read || data.io.write_in_progress;
}

/// Read from the socket again.
pub(super) fn resume_reading(scope: &Scope<'_>, session: Object<'_>) -> Result<(), ExnThrown> {
    let state = session::state_of(scope, session)?;
    state.data_mut().io.reading_stopped = false;
    let socket = state.data().socket.get(scope);
    match socket {
        Some(socket) => crate::net::socket::read_on(scope, socket),
        None => Ok(()),
    }
}

/// Handle the events of the received bytes, and send what they queued. After data, the rest waits
/// while a write is in progress.
fn process(scope: &Scope<'_>, session: Object<'_>, top_level: bool) -> Result<(), ExnThrown> {
    let state = session::state_of(scope, session)?;
    if state.data().io.receiving {
        // The caller handles the events that the new bytes add.
        return Ok(());
    }
    state.data_mut().io.receiving = true;
    let result = loop {
        let scope = &*scope.inner_scope();
        let event = {
            let mut data = state.data_mut();
            match data.engine.as_mut() {
                Some(engine) => {
                    engine.set_time(platform::clock::monotonic_ns() / 1_000_000_000);
                    engine.receive()
                }
                None => None,
            }
        };
        let Some(event) = event else {
            break Ok(());
        };
        let is_data = matches!(event, Event::Data { .. });
        let handled = handle_event(scope, session, &state, event);
        if let Err(thrown) = report(scope, handled) {
            break Err(thrown);
        }
        if top_level && !js::jobs::run_jobs(scope) {
            break Err(ExnThrown);
        }
        let data = state.data();
        if data.io.close_pending.is_some() || (is_data && data.io.write_in_progress) {
            break Ok(());
        }
    };
    let close_pending = {
        let mut data = state.data_mut();
        data.io.receiving = false;
        if data.io.write_in_progress {
            data.io.reading_stopped = true;
        }
        data.io.close_pending.take()
    };
    if let Some((code, socket_closed)) = close_pending {
        finish_close(scope, session, code, socket_closed)?;
    }
    result?;
    send_pending(scope, session, top_level)?;
    Ok(())
}

/// Handle `event` of the engine of `session` in the async context of its stream, or of the
/// session if the event is about that.
fn handle_event(
    scope: &Scope<'_>,
    session: Object<'_>,
    state: &SessionState<'_>,
    event: Event,
) -> Result<(), ExnThrown> {
    let context = match &event {
        Event::Headers { id, .. }
        | Event::Data { id, .. }
        | Event::End { id }
        | Event::Closed { id, .. }
        | Event::WantTrailers { id }
        | Event::Written { id } => stream::context_of(scope, state, *id)?,
        _ => None,
    };
    let context = context.or_else(|| state.data().context.clone());
    match context {
        Some(context) => context.run(|| dispatch_event(scope, session, state, event)),
        None => dispatch_event(scope, session, state, event),
    }
}

/// Handle `event` of the engine of `session`.
fn dispatch_event(
    scope: &Scope<'_>,
    session: Object<'_>,
    state: &SessionState<'_>,
    event: Event,
) -> Result<(), ExnThrown> {
    match event {
        Event::Headers {
            id,
            category,
            flags,
            headers,
        } => stream::headers_received(scope, session, id, category, flags, &headers),
        Event::Data { id, bytes } => {
            let length = bytes.len();
            stream::data_received(scope, session, id, bytes)?;
            let many = state
                .data()
                .engine
                .as_ref()
                .is_some_and(|engine| engine.pending_length(id) > 4096);
            // This does nothing while the event of received data is handled.
            if many && length > 0 {
                send_pending(scope, session, false)?;
            }
            Ok(())
        }
        Event::End { id } => stream::ended(scope, session, id),
        Event::Closed { id, code } => stream::closed(scope, session, id, code),
        Event::WantTrailers { id } => stream::wants_trailers(scope, session, id),
        Event::Written { id } => match session::find_stream(scope, state, id) {
            Some(stream) => stream::write_completed(scope, stream),
            None => Ok(()),
        },
        Event::FrameError { id, frame, code } => {
            stream::frame_error(scope, session, id, frame, code)
        }
        Event::Settings => session::settings_received(scope, session),
        Event::SettingsAck => session::settings_acknowledged(scope, session),
        Event::Ping(payload) => session::ping_received(scope, session, payload),
        Event::PingAck(payload) => match session::take_ping(scope, state) {
            Some(ping) => ping
                .context
                .run(|| session::ping_done(scope, ping.callback, ping.since, Some(payload))),
            None => fail(scope, session, nghttp2::PROTO, false),
        },
        Event::Goaway {
            code,
            last_stream,
            data,
        } => session::goaway_received(scope, session, code, last_stream, data),
        Event::Altsvc { id, origin, value } => {
            session::altsvc_received(scope, session, id, &origin, &value)
        }
        Event::Origins(origins) => session::add_origins(scope, session, origins),
        Event::Error { code, flooded } => fail(scope, session, code, flooded),
    }
}

/// Destroy `session` with the error `code` of the protocol implementation.
fn fail(scope: &Scope<'_>, session: Object<'_>, code: i32, flooded: bool) -> Result<(), ExnThrown> {
    let error = super::errors::nghttp_error(scope, code, flooded)?;
    session::destroy(scope, session, error, None)
}

/// Send the queued frames. If `top_level`, no JavaScript is running, and the tick queue and
/// microtasks run after each event, so that the frames they queue are sent too. Returns `true`,
/// without sending the frames, if frames are being sent or received, after which these are sent.
pub(super) fn send_pending(
    scope: &Scope<'_>,
    session: Object<'_>,
    top_level: bool,
) -> Result<bool, ExnThrown> {
    let state = session::state_of(scope, session)?;
    {
        let mut data = state.data_mut();
        if data.io.closed {
            return Ok(false);
        }
        data.io.write_scheduled = false;
        if data.io.sending || data.io.receiving {
            return Ok(true);
        }
        data.io.sending = true;
    }
    loop {
        let scope = &*scope.inner_scope();
        let event = {
            let mut data = state.data_mut();
            data.engine.as_mut().and_then(|engine| engine.send())
        };
        let Some(event) = event else {
            break;
        };
        let handled = handle_event(scope, session, &state, event);
        if let Err(thrown) = report(scope, handled) {
            state.data_mut().io.sending = false;
            return Err(thrown);
        }
        if top_level && !js::jobs::run_jobs(scope) {
            state.data_mut().io.sending = false;
            return Err(ExnThrown);
        }
    }
    let output = {
        let mut data = state.data_mut();
        let Some(engine) = data.engine.as_mut() else {
            data.io.sending = false;
            return Ok(false);
        };
        let (output, written) = engine.take_output();
        drop(data);
        for id in written {
            if let Some(stream) = session::find_stream(scope, &state, id) {
                state.data_mut().completing.push(Heap::from(stream));
            }
        }
        output
    };
    let output = if COMBINES_WRITES {
        combine_writes(scope, session, &state, output)?
    } else {
        output
    };
    if output.is_empty() {
        writes_done(scope, session, &state)?;
    } else {
        write(scope, session, &state, output)?;
    }
    if std::mem::take(&mut state.data_mut().io.finish_pending) && !state.data().io.write_in_progress
    {
        return finish(scope, session).map(|()| false);
    }
    let ended = {
        let mut data = state.data_mut();
        stop_reading_if_done(&mut data);
        // The engine ends the session itself for some errors of the peer.
        let io = &data.io;
        !(io.closing || io.graceful || io.goaway_submitted)
            && data
                .engine
                .as_ref()
                .is_some_and(|engine| engine.is_terminated())
    };
    if ended {
        fail(scope, session, nghttp2::PROTO, false)?;
    }
    Ok(false)
}

/// The bytes to write to the socket of `session` now that the engine returned `output`: these and
/// the held ones, or none if they are held. The writes of the streams complete in both cases.
fn combine_writes(
    scope: &Scope<'_>,
    session: Object<'_>,
    state: &SessionState<'_>,
    output: Vec<u8>,
) -> Result<Vec<u8>, ExnThrown> {
    let socket = state.data().socket.get(scope);
    let (served, first_of_server) = {
        let data = state.data();
        (data.served.is_some(), data.io.writes == 0 && !data.client)
    };
    // The host frames the responses of served requests. The settings of a server don't wait.
    let write_now = match socket {
        Some(socket) if !served && !first_of_server => {
            crate::net::js_stream::is_over_stream(scope, socket)?
        }
        _ => true,
    };
    if write_now {
        return Ok(output);
    }
    {
        let mut data = state.data_mut();
        let flush = data.io.closing;
        match data.io.held.add(output, flush) {
            Ok(Some(output)) => return Ok(output),
            Ok(None) => {}
            Err(_) => {
                data.io.sending = false;
                drop(data);
                return Err(OutOfMemory.throw(scope));
            }
        }
        if std::mem::replace(&mut data.io.held.scheduled, true) {
            return Ok(Vec::new());
        }
    }
    let send = crate::support::shared_function(scope, send_held, 1)?;
    crate::timers::create_immediate(
        scope,
        send.to_jsval_throwing(scope)?,
        &[session.to_jsval_throwing(scope)?],
    )?;
    Ok(Vec::new())
}

/// Take the held bytes of `session`, whose socket is being destroyed.
pub(crate) fn take_held(scope: &Scope<'_>, session: Object<'_>) -> Result<Vec<u8>, ExnThrown> {
    let state = session::state_of(scope, session)?;
    let held = std::mem::take(&mut state.data_mut().io.held.bytes);
    Ok(held)
}

/// The immediate of [`combine_writes`], whose argument is the session: send the queued frames, and
/// write the held bytes if they waited long enough.
fn send_held(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Ok(session) = Object::from_value(scope, args.get(0)) {
        let state = session::state_of(scope, session)?;
        {
            let mut data = state.data_mut();
            data.io.held.scheduled = false;
            if data.io.held.bytes.is_empty() {
                return Ok(js::value::undefined());
            }
            data.io.held.running = true;
        }
        let sent = send_pending(scope, session, true);
        state.data_mut().io.held.running = false;
        sent?;
    }
    Ok(js::value::undefined())
}

/// Write `output` to the socket of `session`.
fn write(
    scope: &Scope<'_>,
    session: Object<'_>,
    state: &SessionState<'_>,
    output: Vec<u8>,
) -> Result<(), ExnThrown> {
    let (socket, served, callback) = {
        let mut data = state.data_mut();
        data.io.writes += 1;
        (
            data.socket.get(scope),
            data.served.clone(),
            data.on_written.get(scope),
        )
    };
    if let Some(served) = served {
        super::served::receive_response(scope, session, &served, output)?;
        writes_done(scope, session, state)?;
        return notify_if_done(scope, session, state);
    }
    let Some(socket) = socket else {
        return writes_done(scope, session, state);
    };
    let callback = match callback {
        Some(callback) => callback,
        None => {
            let callback = *Function::new_callback(scope, c"", 1, on_written, session)?;
            state.data_mut().on_written = Some(Heap::from(callback));
            callback
        }
    };
    {
        let mut data = state.data_mut();
        data.io.write_in_progress = true;
        data.io.writing = true;
        data.io.written = false;
    }
    let mut output = output;
    let result = match crate::net::js_stream::write(scope, socket, &mut output, callback) {
        Ok(false) => {
            let callback = callback.to_jsval_throwing(scope)?;
            crate::net::socket::write_bytes(scope, socket, output, callback)
        }
        Ok(true) => Ok(()),
        Err(thrown) => Err(thrown),
    };
    let written = {
        let mut data = state.data_mut();
        data.io.writing = false;
        let written = data.io.written || result.is_err();
        if written {
            data.io.write_in_progress = false;
        }
        written
    };
    result?;
    if written {
        writes_done(scope, session, state)?;
        notify_if_done(scope, session, state)?;
    }
    Ok(())
}

/// The callback of a write to the socket, whose payload is the session. An error isn't used: the
/// socket's reads fail too, or its `close` event follows.
fn on_written(
    scope: &Scope<'_>,
    _args: CallbackArgs<'_>,
    payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = js::function::cast_payload::<js::Object>(scope, payload);
    let state = session::state_of(scope, session)?;
    let writing = {
        let mut data = state.data_mut();
        data.io.written = true;
        data.io.writing
    };
    if !writing && state.data().io.write_in_progress {
        after_write(scope, session, true)?;
    }
    Ok(js::value::undefined())
}

/// Complete a write in progress that its destroyed socket cancelled.
pub(super) fn write_cancelled(scope: &Scope<'_>, session: Object<'_>) -> Result<(), ExnThrown> {
    if session::state_of(scope, session)?
        .data()
        .io
        .write_in_progress
    {
        after_write(scope, session, false)?;
    }
    Ok(())
}

/// The write in progress completed after [`write`] returned: complete the writes of the streams,
/// read from the socket again, and process what was received since.
fn after_write(scope: &Scope<'_>, session: Object<'_>, top_level: bool) -> Result<(), ExnThrown> {
    let state = session::state_of(scope, session)?;
    notify_if_done(scope, session, &state)?;
    state.data_mut().io.write_in_progress = false;
    writes_done(scope, session, &state)?;
    let (resume, closed) = {
        let data = state.data();
        let wants_read = data
            .engine
            .as_ref()
            .is_some_and(|engine| engine.wants_read());
        let io = &data.io;
        (
            io.reading_stopped && !io.write_in_progress && wants_read,
            io.closed,
        )
    };
    if closed {
        return finish(scope, session);
    }
    if resume {
        resume_reading(scope, session)?;
    }
    process(scope, session, top_level)?;
    schedule_write(scope, session)
}

/// Complete the writes of the streams whose data was written, and then reset the streams that
/// waited for that.
fn writes_done(
    scope: &Scope<'_>,
    session: Object<'_>,
    state: &SessionState<'_>,
) -> Result<(), ExnThrown> {
    let completing: Vec<Object<'_>> = {
        let mut data = state.data_mut();
        data.io.sending = false;
        let completing = data
            .completing
            .iter()
            .map(|stream| stream.get(scope))
            .collect();
        data.completing.clear();
        completing
    };
    for stream in completing {
        let completed = stream::write_completed(scope, stream);
        report(scope, completed)?;
    }
    let resets = std::mem::take(&mut state.data_mut().io.pending_resets);
    if !resets.is_empty() {
        send_pending(scope, session, false)?;
        for (id, code) in resets {
            submit_reset(scope, session, id, code)?;
        }
    }
    Ok(())
}

/// Destroy a session that was closed once the engine is done.
fn notify_if_done(
    scope: &Scope<'_>,
    session: Object<'_>,
    state: &SessionState<'_>,
) -> Result<(), ExnThrown> {
    let done = {
        let data = state.data();
        data.io.graceful
            && !data
                .engine
                .as_ref()
                .is_some_and(|engine| engine.wants_read() || engine.wants_write())
    };
    if done {
        let destroyed = session::maybe_destroy(scope, session);
        report(scope, destroyed)?;
    }
    Ok(())
}

/// Send the queued frames in an immediate, unless that is scheduled already or [`received`] is
/// about to send them.
pub(super) fn schedule_write(scope: &Scope<'_>, session: Object<'_>) -> Result<(), ExnThrown> {
    let state = session::state_of(scope, session)?;
    {
        let mut data = state.data_mut();
        let wants_write = data
            .engine
            .as_ref()
            .is_some_and(|engine| engine.wants_write());
        if data.io.in_scope || data.io.write_scheduled || !wants_write {
            return Ok(());
        }
        data.io.write_scheduled = true;
    }
    let callback = crate::support::shared_function(scope, scheduled_write, 1)?;
    crate::timers::create_immediate(
        scope,
        callback.to_jsval_throwing(scope)?,
        &[session.to_jsval_throwing(scope)?],
    )?;
    Ok(())
}

/// The immediate of [`schedule_write`], whose argument is the session.
fn scheduled_write(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    if let Ok(session) = Object::from_value(scope, args.get(0)) {
        let scheduled = {
            let state = session::state_of(scope, session)?;
            let data = state.data();
            data.io.write_scheduled && data.engine.is_some()
        };
        if scheduled {
            send_pending(scope, session, true)?;
        }
    }
    Ok(js::value::undefined())
}

/// Reset the stream `id` of `session` with `code`, after the frames that are queued for it. While an
/// event is handled, `ENHANCE_YOUR_CALM` and `REFUSED_STREAM` reset it at once.
pub(super) fn reset_stream(
    scope: &Scope<'_>,
    session: Object<'_>,
    id: u32,
    code: u32,
) -> Result<(), ExnThrown> {
    let state = session::state_of(scope, session)?;
    let (receiving, in_scope) = {
        let data = state.data();
        (data.io.receiving, data.io.in_scope)
    };
    if receiving && matches!(code, code::ENHANCE_YOUR_CALM | code::REFUSED_STREAM) {
        return submit_reset(scope, session, id, code);
    }
    if receiving || (in_scope && code == code::CANCEL) {
        // The data queued before, such as the end of the stream, is sent first.
        state.data_mut().io.add_pending_reset(id, code);
        return Ok(());
    }
    if in_scope && code == code::REFUSED_STREAM {
        return submit_reset(scope, session, id, code);
    }
    if send_pending(scope, session, false)? {
        state.data_mut().io.add_pending_reset(id, code);
        return Ok(());
    }
    submit_reset(scope, session, id, code)
}

/// Queue the `RST_STREAM` frame of the stream `id`.
fn submit_reset(
    scope: &Scope<'_>,
    session: Object<'_>,
    id: u32,
    code: u32,
) -> Result<(), ExnThrown> {
    let state = session::state_of(scope, session)?;
    {
        let mut data = state.data_mut();
        data.io.take_pending_reset(id);
        if let Some(engine) = data.engine.as_mut() {
            engine.reset(id, code);
        }
    }
    schedule_write(scope, session)
}

/// `stream` was destroyed: forget it, after its reset if that is pending. While events of received
/// bytes are handled, that happens in an immediate, so that the data queued for it is still sent.
pub(super) fn destroy_stream(
    scope: &Scope<'_>,
    session: Object<'_>,
    stream: Object<'_>,
    id: u32,
) -> Result<(), ExnThrown> {
    let state = session::state_of(scope, session)?;
    let receiving = {
        let mut data = state.data_mut();
        if let Some(engine) = data.engine.as_mut() {
            engine.detach(id);
        }
        data.io.receiving
    };
    if !receiving {
        return release_stream(scope, session, stream, id);
    }
    let release = crate::support::shared_function(scope, release_later, 3)?;
    let args = [
        session.to_jsval_throwing(scope)?,
        stream.to_jsval_throwing(scope)?,
        scope.root_value(js::value::from_f64(f64::from(id))),
    ];
    crate::timers::create_immediate(scope, release.to_jsval_throwing(scope)?, &args)?;
    Ok(())
}

/// The immediate of [`destroy_stream`], whose arguments are the session, the stream and its ID.
fn release_later(
    scope: &Scope<'_>,
    args: CallbackArgs<'_>,
    _payload: HandleValue,
) -> Result<Value, ExnThrown> {
    let session = Object::from_value(scope, args.get(0)).map_err(|_| ExnThrown)?;
    let stream = Object::from_value(scope, args.get(1)).map_err(|_| ExnThrown)?;
    release_stream(scope, session, stream, args.get(2).to_number() as u32)?;
    Ok(js::value::undefined())
}

/// Forget the stream `id`, and complete its last write in an immediate.
fn release_stream(
    scope: &Scope<'_>,
    session: Object<'_>,
    stream: Object<'_>,
    id: u32,
) -> Result<(), ExnThrown> {
    let state = session::state_of(scope, session)?;
    let pending_reset = state.data_mut().io.take_pending_reset(id);
    if let Some(code) = pending_reset {
        submit_reset(scope, session, id, code)?;
    }
    if let Some(engine) = state.data_mut().engine.as_mut() {
        engine.release(id);
    }
    stream::cancel_write(scope, stream)
}

/// End the connection of `session` with `code`, and detach the session from its socket.
pub(super) fn close(
    scope: &Scope<'_>,
    session: Object<'_>,
    code: u32,
    socket_closed: bool,
) -> Result<(), ExnThrown> {
    let state = session::state_of(scope, session)?;
    {
        let mut data = state.data_mut();
        if std::mem::replace(&mut data.io.closing, true) {
            return Ok(());
        }
        if data.io.receiving {
            data.io.close_pending = Some((code, socket_closed));
            return Ok(());
        }
    }
    finish_close(scope, session, code, socket_closed)
}

/// Send the last frames of `session`, unless its socket closed, and detach it from the socket once
/// they were written.
fn finish_close(
    scope: &Scope<'_>,
    session: Object<'_>,
    code: u32,
    socket_closed: bool,
) -> Result<(), ExnThrown> {
    let state = session::state_of(scope, session)?;
    state.data_mut().io.reading_stopped = true;
    if !socket_closed {
        if let Some(engine) = state.data_mut().engine.as_mut() {
            engine.terminate(code);
        }
        send_pending(scope, session, false)?;
    }
    let (serializing, writing) = {
        let mut data = state.data_mut();
        data.io.closed = true;
        let writing = data.io.write_in_progress && !socket_closed;
        let serializing = data.io.sending && !data.io.write_in_progress;
        data.io.finish_pending = serializing;
        (serializing, writing)
    };
    session::cancel_pings(scope, session)?;
    if serializing || writing {
        // The end of the write detaches the session.
        return Ok(());
    }
    finish(scope, session)
}

/// Detach `session` from its socket, and read on, to detect the end of the connection.
fn finish(scope: &Scope<'_>, session: Object<'_>) -> Result<(), ExnThrown> {
    let state = session::state_of(scope, session)?;
    state.data_mut().io.finish_pending = false;
    let socket = state.data().socket.get(scope);
    session::finish_close(scope, session)?;
    match socket {
        Some(socket) => crate::net::socket::read_on(scope, socket),
        None => Ok(()),
    }
}
