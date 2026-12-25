// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! TCP connections and host name lookup over tokio. Every future must run inside a tokio runtime.

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};

/// Why a socket operation failed.
#[derive(Debug)]
pub enum NetError {
    /// A socket operation failed.
    Io(std::io::Error),
    /// Looking up a host name failed, or it resolved to no address.
    NoAddress(String),
    /// Connecting did not finish within the given time.
    TimedOut(Duration),
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NetError::Io(error) => write!(f, "{error}"),
            NetError::NoAddress(host) => write!(f, "`{host}` resolves to no address"),
            NetError::TimedOut(timeout) => {
                write!(f, "connecting timed out after {} ms", timeout.as_millis())
            }
        }
    }
}

impl std::error::Error for NetError {}

impl From<std::io::Error> for NetError {
    fn from(error: std::io::Error) -> Self {
        NetError::Io(error)
    }
}

/// The addresses `host` resolves to: `host` itself if it is an IP address literal, the result of
/// the host's lookup otherwise.
pub async fn resolve(host: &str) -> Result<Vec<IpAddr>, NetError> {
    if let Ok(addr) = host.parse::<IpAddr>() {
        return Ok(vec![addr]);
    }
    let addrs: Vec<IpAddr> = tokio::net::lookup_host((host, 0))
        .await
        .map_err(|_| NetError::NoAddress(host.to_string()))?
        .map(|addr| addr.ip())
        .collect();
    if addrs.is_empty() {
        return Err(NetError::NoAddress(host.to_string()));
    }
    Ok(addrs)
}

/// The size of each read of a [`Connection`].
const READ_SIZE: usize = 64 * 1024;

/// The reading half of a [`Connection`].
pub struct ConnectionReader(OwnedReadHalf);

impl ConnectionReader {
    /// The next bytes received, or `None` once the peer ended its side. The bytes are returned in
    /// a buffer of capacity [`READ_SIZE`], which is allocated once the socket is readable.
    pub async fn read(&mut self) -> Result<Option<Vec<u8>>, NetError> {
        loop {
            self.0.readable().await?;
            let mut buffer = Vec::with_capacity(READ_SIZE);
            match self.0.try_read_buf(&mut buffer) {
                Ok(0) => return Ok(None),
                Ok(_) => return Ok(Some(buffer)),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// The writing half of a [`Connection`].
pub struct ConnectionWriter(OwnedWriteHalf);

impl ConnectionWriter {
    /// Send all of `data`.
    pub async fn write(&mut self, data: Vec<u8>) -> Result<(), NetError> {
        Ok(self.0.write_all(&data).await?)
    }

    /// Send as much of `data` as the socket takes without waiting, and return the bytes not sent.
    /// After an error, no bytes are sent, and the next [`ConnectionWriter::write`] reports it.
    ///
    /// The bytes go to the socket directly. Tokio's `try_write` refuses them until its reactor has
    /// polled the socket, which it hasn't yet right after a connect.
    pub fn try_write(&mut self, mut data: Vec<u8>) -> Vec<u8> {
        let stream: &tokio::net::TcpStream = self.0.as_ref();
        let written = socket2::SockRef::from(stream).send(&data).unwrap_or(0);
        data.drain(..written);
        data
    }

    /// End this side of the connection.
    pub async fn shutdown(&mut self) -> Result<(), NetError> {
        Ok(self.0.shutdown().await?)
    }
}

/// A TCP connection, split into its halves.
pub struct Connection {
    pub reader: ConnectionReader,
    pub writer: ConnectionWriter,
}

/// A TCP connection to `addr`. With a `timeout`, connecting fails with [`NetError::TimedOut`]
/// once it has not finished in that time.
pub async fn connect_stream(
    addr: SocketAddr,
    timeout: Option<Duration>,
) -> Result<Connection, NetError> {
    let connect = tokio::net::TcpStream::connect(addr);
    let stream = match timeout {
        Some(timeout) => tokio::time::timeout(timeout, connect)
            .await
            .map_err(|_| NetError::TimedOut(timeout))??,
        None => connect.await?,
    };
    let (reader, writer) = stream.into_split();
    Ok(Connection {
        reader: ConnectionReader(reader),
        writer: ConnectionWriter(writer),
    })
}
