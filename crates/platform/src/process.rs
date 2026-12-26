// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The running process or instance.

/// The function [`exit`] calls first. Set by [`set_exit_hook`].
static EXIT_HOOK: std::sync::Mutex<Option<fn(u8)>> = std::sync::Mutex::new(None);

/// Make [`exit`] call `hook` with the exit code before it exits, replacing the hook set before.
/// The hook runs at most once: [`exit`] removes it before calling it.
pub fn set_exit_hook(hook: fn(u8)) {
    *EXIT_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
}

/// Exit the process (natively) or the instance (on wasm) with `code`, after calling the hook
/// [`set_exit_hook`] set.
///
/// Natively, this flushes stdout and stderr, then exits without running thread-local destructors
/// or `atexit` handlers: the runtime still holds engine state, such as rooted handles in
/// thread-locals, whose destructors fail once the engine's own thread-locals are gone.
pub fn exit(code: u8) -> ! {
    let hook = EXIT_HOOK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(hook) = hook {
        hook(code);
    }
    #[cfg(target_arch = "wasm32")]
    {
        wasip3::cli::exit::exit_with_code(code);
        unreachable!("`exit-with-code` returned")
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        // SAFETY: `_exit` ends the process at once, so nothing can observe state it leaves behind.
        unsafe { libc::_exit(code.into()) }
    }
}

/// Abort the process (natively) or trap the instance (on wasm).
///
/// Natively, this flushes stdout and stderr, then raises `SIGABRT` with its default action
/// restored.
pub fn abort() -> ! {
    #[cfg(target_arch = "wasm32")]
    {
        core::arch::wasm32::unreachable()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        // SAFETY: restoring the default action of `SIGABRT` and raising it end the process.
        unsafe {
            libc::signal(libc::SIGABRT, libc::SIG_DFL);
            libc::raise(libc::SIGABRT);
            libc::_exit(134)
        }
    }
}

/// A standard output stream of the process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// Write all of `bytes` to `stream` and flush it. Natively, a stream that doesn't block, as another
/// process that shares it can make it, is waited for whenever it takes no more bytes.
pub fn write_output(stream: OutputStream, bytes: &[u8]) -> std::io::Result<()> {
    match stream {
        OutputStream::Stdout => write_waiting(&mut std::io::stdout().lock(), 1, bytes),
        OutputStream::Stderr => write_waiting(&mut std::io::stderr().lock(), 2, bytes),
    }
}

/// The body of [`write_output`] for `stream`, whose descriptor is `fd`.
fn write_waiting(
    stream: &mut impl std::io::Write,
    fd: i32,
    mut bytes: &[u8],
) -> std::io::Result<()> {
    while !bytes.is_empty() {
        match stream.write(bytes) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(written) => bytes = &bytes[written..],
            Err(error) => wait_to_write(fd, error)?,
        }
    }
    while let Err(error) = stream.flush() {
        wait_to_write(fd, error)?;
    }
    Ok(())
}

/// Wait until the descriptor `fd` takes more bytes after a write failed with `error`, if a later
/// write can succeed, and return `error` otherwise.
fn wait_to_write(fd: i32, error: std::io::Error) -> std::io::Result<()> {
    match error.kind() {
        std::io::ErrorKind::Interrupted => Ok(()),
        #[cfg(all(unix, not(target_arch = "wasm32")))]
        std::io::ErrorKind::WouldBlock => {
            let mut poll = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            // SAFETY: `poll` is one entry, valid for the duration of the call.
            if unsafe { libc::poll(&mut poll, 1, -1) } < 0 {
                let failure = std::io::Error::last_os_error();
                if failure.kind() != std::io::ErrorKind::Interrupted {
                    return Err(failure);
                }
            }
            Ok(())
        }
        _ => {
            let _ = fd;
            Err(error)
        }
    }
}

#[cfg(all(unix, not(target_arch = "wasm32")))]
pub use signals::{SignalRegistration, Signals};
#[cfg(not(all(unix, not(target_arch = "wasm32"))))]
pub use unsupported_signals::{SignalRegistration, Signals};

/// Whether [`Signals::listen`] can listen for signals here.
pub const SIGNALS_SUPPORTED: bool = cfg!(all(unix, not(target_arch = "wasm32")));

#[cfg(all(unix, not(target_arch = "wasm32")))]
mod signals {
    use std::cell::Cell;
    use std::io;
    use std::rc::{Rc, Weak};
    use std::sync::{Mutex, MutexGuard, PoisonError};

    use tokio::signal::unix::{signal, Signal, SignalKind};

    /// The deliveries of one signal to this process. While its [`SignalRegistration`] lasts, the
    /// signal's previous action doesn't happen.
    pub struct Signals {
        stream: Signal,
        registration: Rc<SignalRegistration>,
    }

    /// A listener for a signal. The signal's previous action is restored once every registration
    /// for it was released or dropped.
    pub struct SignalRegistration {
        signal: i32,
        active: Cell<bool>,
    }

    /// The handling of a signal that was listened for.
    struct Handling {
        signal: i32,
        registrations: usize,
        /// The action from before the first registration.
        previous: libc::sigaction,
        /// tokio's handler, while `previous` is restored. tokio installs its handler only once.
        handler: Option<libc::sigaction>,
    }

    static HANDLINGS: Mutex<Vec<Handling>> = Mutex::new(Vec::new());

    fn handlings() -> MutexGuard<'static, Vec<Handling>> {
        HANDLINGS.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Set the action of `signal` to `action`, if given, and return the one it had.
    fn exchange_action(
        signal: i32,
        action: Option<&libc::sigaction>,
    ) -> io::Result<libc::sigaction> {
        // SAFETY: all-zero bytes are a valid `sigaction`, which has the default action.
        let mut old = unsafe { std::mem::zeroed::<libc::sigaction>() };
        let action = action.map_or(std::ptr::null(), std::ptr::from_ref);
        // SAFETY: `action` is null or an action this function returned, and `old` is writable.
        if unsafe { libc::sigaction(signal, action, &mut old) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(old)
    }

    /// Subscribe to `signal` with tokio, which installs its handler on the first subscription to a
    /// signal. Subscribing needs a tokio runtime, but the subscription isn't bound to it, so a
    /// temporary runtime is used if none is entered.
    fn subscribe(kind: i32) -> io::Result<Signal> {
        let kind = SignalKind::from_raw(kind);
        if tokio::runtime::Handle::try_current().is_ok() {
            return signal(kind);
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()?;
        let _entered = runtime.enter();
        signal(kind)
    }

    impl Signals {
        /// Start listening for `signal`. A signal that arrives from now on is delivered once a
        /// tokio runtime runs. Fails with `EINVAL` for a signal that can't be handled, and with
        /// [`io::ErrorKind::Unsupported`] for `SIGILL`, `SIGFPE` and `SIGSEGV`, which tokio
        /// refuses.
        pub fn listen(signal: i32) -> io::Result<Self> {
            match signal {
                libc::SIGKILL | libc::SIGSTOP => {
                    return Err(io::Error::from_raw_os_error(libc::EINVAL))
                }
                libc::SIGILL | libc::SIGFPE | libc::SIGSEGV => {
                    return Err(io::ErrorKind::Unsupported.into())
                }
                _ => {}
            }
            let mut handlings = handlings();
            let previous = exchange_action(signal, None)?;
            let stream = subscribe(signal)?;
            match handlings
                .iter_mut()
                .find(|handling| handling.signal == signal)
            {
                Some(handling) => {
                    if let Some(handler) = handling.handler.take() {
                        exchange_action(signal, Some(&handler))?;
                    }
                    handling.registrations += 1;
                }
                None => handlings.push(Handling {
                    signal,
                    registrations: 1,
                    previous,
                    handler: None,
                }),
            }
            Ok(Signals {
                stream,
                registration: Rc::new(SignalRegistration {
                    signal,
                    active: Cell::new(true),
                }),
            })
        }

        /// The registration, which lasts until it is released or this is dropped.
        pub fn registration(&self) -> Weak<SignalRegistration> {
            Rc::downgrade(&self.registration)
        }

        /// Wait for the signal. Deliveries since the last wait count as one. Must be awaited
        /// inside a tokio runtime.
        pub async fn next(&mut self) {
            self.stream.recv().await;
        }
    }

    impl SignalRegistration {
        /// Stop listening. Does nothing after the first call. The handler of `SIGCHLD`, which
        /// waiting for child processes uses, and whose default action does nothing, is kept.
        pub fn release(&self) {
            if !self.active.replace(false) || self.signal == libc::SIGCHLD {
                return;
            }
            let mut handlings = handlings();
            let Some(handling) = handlings
                .iter_mut()
                .find(|handling| handling.signal == self.signal)
            else {
                return;
            };
            handling.registrations -= 1;
            if handling.registrations == 0 {
                handling.handler = exchange_action(self.signal, Some(&handling.previous)).ok();
            }
        }
    }

    impl Drop for SignalRegistration {
        fn drop(&mut self) {
            self.release();
        }
    }
}

#[cfg(not(all(unix, not(target_arch = "wasm32"))))]
mod unsupported_signals {
    use std::rc::Weak;

    /// The deliveries of a signal, which can't be listened for here.
    pub enum Signals {}

    /// A listener for a signal, which can't exist here.
    pub enum SignalRegistration {}

    impl Signals {
        /// Fails: signals aren't delivered here.
        pub fn listen(_signal: i32) -> std::io::Result<Self> {
            Err(std::io::ErrorKind::Unsupported.into())
        }

        pub fn registration(&self) -> Weak<SignalRegistration> {
            match *self {}
        }

        pub async fn next(&mut self) {
            match *self {}
        }
    }

    impl SignalRegistration {
        pub fn release(&self) {
            match *self {}
        }
    }
}

/// The environment variables the host gives this process or instance.
///
/// On wasm, this queries the host on every call, so an instance resumed from a Wizer snapshot gets
/// its own environment rather than the one the snapshot was taken with.
pub fn env_vars() -> Vec<(String, String)> {
    #[cfg(target_arch = "wasm32")]
    {
        wasip3::cli::environment::get_environment()
    }
    #[cfg(not(target_arch = "wasm32"))]
    std::env::vars_os()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

/// Set the environment variable `key` to `value` in this process's environment, which child
/// processes inherit. Does nothing on wasm, where the host fixes the environment. Natively, this
/// must be called before other threads start.
pub fn set_env_var(key: &str, value: &str) {
    #[cfg(not(target_arch = "wasm32"))]
    std::env::set_var(key, value);
    #[cfg(target_arch = "wasm32")]
    let _ = (key, value);
}

/// Set the `TZ` variable of libc's environment to `zone`, or remove it if `zone` is `None`. The
/// engine reads the time zone from it. As in Node.js, no other thread may read libc's environment
/// at the same time, which name lookups can.
pub fn set_time_zone_variable(zone: Option<&str>) {
    match zone {
        // `set_var` panics for these values.
        Some(zone) if zone.contains('\0') => {}
        Some(zone) => std::env::set_var("TZ", zone),
        None => std::env::remove_var("TZ"),
    }
}

/// The host's name, as `gethostname` reports it. `None` on wasm, on platforms without
/// `gethostname`, and when it fails.
pub fn hostname() -> Option<String> {
    #[cfg(unix)]
    {
        let mut buffer = [0u8; 256];
        // SAFETY: `buffer` is valid for writes of its length.
        let result = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) };
        if result != 0 {
            return None;
        }
        let end = buffer.iter().position(|&byte| byte == 0)?;
        Some(String::from_utf8_lossy(&buffer[..end]).into_owned())
    }
    #[cfg(not(unix))]
    None
}

/// The real user ID of this process. 0 on wasm and on platforms without user IDs.
pub fn uid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: `getuid` has no preconditions and always succeeds.
        unsafe { libc::getuid() }
    }
    #[cfg(not(unix))]
    0
}

/// The effective user ID of this process. 0 on wasm and on platforms without user IDs.
pub fn euid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` has no preconditions and always succeeds.
        unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    0
}

/// The real group ID of this process. 0 on wasm and on platforms without group IDs.
pub fn gid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: `getgid` has no preconditions and always succeeds.
        unsafe { libc::getgid() }
    }
    #[cfg(not(unix))]
    0
}

/// The effective group ID of this process. 0 on wasm and on platforms without group IDs.
pub fn egid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: `getegid` has no preconditions and always succeeds.
        unsafe { libc::getegid() }
    }
    #[cfg(not(unix))]
    0
}

/// The command-line arguments the host gives this process or instance, starting with the program
/// name.
///
/// On wasm, this queries the host on every call, as [`env_vars`] does.
pub fn args() -> Vec<String> {
    #[cfg(target_arch = "wasm32")]
    {
        wasip3::cli::environment::get_arguments()
    }
    #[cfg(not(target_arch = "wasm32"))]
    std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect()
}

/// The process's standard input, read asynchronously.
///
/// Natively, a thread started on first use reads one chunk of stdin for each read that finds no
/// chunk waiting, and doesn't read otherwise. A read that is cancelled by dropping its future
/// loses no input: the next read receives the chunk it requested. On wasm, this reads the
/// `wasi:cli` stdin stream, and a cancelled read can lose the bytes it was receiving.
pub struct Stdin {
    #[cfg(not(target_arch = "wasm32"))]
    reader: &'static std::sync::Mutex<StdinReader>,
    #[cfg(target_arch = "wasm32")]
    stream: Option<wit_bindgen::StreamReader<u8>>,
}

/// The chunk of standard input the stdin thread reads.
#[cfg(not(target_arch = "wasm32"))]
type Chunk = std::io::Result<Vec<u8>>;

/// The requests to the stdin thread, and the reply to the request in progress.
#[cfg(not(target_arch = "wasm32"))]
struct StdinReader {
    /// Each request is the sender of the reply, which is the next chunk. The thread drops the
    /// sender without a reply at the end of stdin.
    requests: std::sync::mpsc::Sender<futures_channel::oneshot::Sender<Chunk>>,
    reply: Option<futures_channel::oneshot::Receiver<Chunk>>,
}

impl Stdin {
    /// Standard input. On wasm, each `Stdin` opens its own `wasi:cli` stdin stream, and under
    /// wasmtime the streams of several `Stdin`s each receive a part of the input.
    pub fn open() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            use std::sync::{Mutex, OnceLock};
            static READER: OnceLock<Mutex<StdinReader>> = OnceLock::new();
            let reader = READER.get_or_init(|| {
                let (requests, received) =
                    std::sync::mpsc::channel::<futures_channel::oneshot::Sender<Chunk>>();
                std::thread::Builder::new()
                    .name("stdin".into())
                    .spawn(move || {
                        use std::io::Read;
                        let mut buffer = vec![0; 64 * 1024];
                        for reply in received {
                            let chunk = loop {
                                match std::io::stdin().read(&mut buffer) {
                                    Ok(0) => return,
                                    Ok(count) => break Ok(buffer[..count].to_vec()),
                                    Err(error)
                                        if error.kind() == std::io::ErrorKind::Interrupted => {}
                                    Err(error) => break Err(error),
                                }
                            };
                            let failed = chunk.is_err();
                            if reply.send(chunk).is_err() || failed {
                                return;
                            }
                        }
                    })
                    .expect("spawning the stdin thread succeeds");
                Mutex::new(StdinReader {
                    requests,
                    reply: None,
                })
            });
            Stdin { reader }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let (stream, _outcome) = wasip3::cli::stdin::read_via_stream();
            Stdin {
                stream: Some(stream),
            }
        }
    }

    /// The next bytes of standard input, or `None` at its end.
    pub async fn read(&mut self) -> std::io::Result<Option<Vec<u8>>> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            use std::future::Future;
            use std::task::Poll;
            std::future::poll_fn(|cx| {
                let mut reader = self
                    .reader
                    .lock()
                    .expect("the stdin lock is never poisoned");
                let StdinReader { requests, reply } = &mut *reader;
                let receiver = match reply {
                    Some(receiver) => receiver,
                    None => {
                        let (sender, receiver) = futures_channel::oneshot::channel();
                        if requests.send(sender).is_err() {
                            return Poll::Ready(Ok(None));
                        }
                        reply.insert(receiver)
                    }
                };
                let chunk = std::task::ready!(std::pin::Pin::new(receiver).poll(cx));
                *reply = None;
                Poll::Ready(chunk.ok().transpose())
            })
            .await
        }
        #[cfg(target_arch = "wasm32")]
        {
            while let Some(stream) = self.stream.as_mut() {
                let (result, bytes) = stream.read(Vec::with_capacity(64 * 1024)).await;
                if result == wit_bindgen::StreamResult::Dropped {
                    self.stream = None;
                }
                if !bytes.is_empty() {
                    return Ok(Some(bytes));
                }
            }
            Ok(None)
        }
    }
}
