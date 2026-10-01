// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! The stdio transport. Messages arrive on stdin and leave on the process's original stdout.
//! File descriptors 1 and 2 are redirected into pipes, and what is written to them becomes
//! `output` events in the `stdout` and `stderr` categories.

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::time::Duration;

use super::check;
use super::threads::{duplicate, StdioCapture, ThreadConnection};
use crate::connection::WRITE_TIMEOUT;

/// Redirect fds 1 and 2, and connect over stdin and the original stdout. Child processes do not
/// inherit the original stdout.
pub(crate) fn connect() -> io::Result<ThreadConnection> {
    let protocol_out = duplicate(1)?;
    let capture = StdioCapture::start()?;
    ThreadConnection::new(
        io::stdin(),
        TimeoutWriter {
            file: protocol_out,
            timeout: WRITE_TIMEOUT,
        },
        Some(capture),
    )
}

/// Connect over stdin and stdout, without redirecting fds 1 and 2.
pub(crate) fn connect_uncaptured() -> io::Result<ThreadConnection> {
    ThreadConnection::new(
        io::stdin(),
        TimeoutWriter {
            file: duplicate(1)?,
            timeout: WRITE_TIMEOUT,
        },
        None,
    )
}

/// A blocking file whose writes fail with `TimedOut` once the file accepted no bytes for
/// `timeout`. Each write passes at most `PIPE_BUF` bytes, which a pipe that polls writable accepts
/// without blocking.
struct TimeoutWriter {
    file: File,
    timeout: Duration,
}

impl Write for TimeoutWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut fd = libc::pollfd {
            fd: self.file.as_raw_fd(),
            events: libc::POLLOUT,
            revents: 0,
        };
        let timeout = libc::c_int::try_from(self.timeout.as_millis()).unwrap_or(libc::c_int::MAX);
        loop {
            // SAFETY: `fd` is a valid `pollfd`.
            match check(unsafe { libc::poll(&mut fd, 1, timeout) }) {
                Ok(0) => return Err(io::ErrorKind::TimedOut.into()),
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        (&self.file).write(&bytes[..bytes.len().min(libc::PIPE_BUF)])
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
