// SPDX-License-Identifier: Apache-2.0-WITH-LLVM-exception

//! TCP sockets and host name lookup over `wasi:sockets`.

use std::fmt;
use std::future::{poll_fn, Future, IntoFuture};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::pin::pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use wasip3::sockets::ip_name_lookup::{self, resolve_addresses};
pub use wasip3::sockets::types::TcpSocket;
use wasip3::sockets::types::{
    ErrorCode, IpAddress, IpAddressFamily, IpSocketAddress, Ipv4SocketAddress, Ipv6SocketAddress,
};
use wit_bindgen::StreamReader;

use crate::clock::within;

/// Why a socket operation failed.
#[derive(Debug)]
pub enum NetError {
    /// A `wasi:sockets` operation failed.
    Socket(ErrorCode),
    /// Looking up a host name failed.
    Lookup(ip_name_lookup::ErrorCode),
    /// A host name resolved to no address.
    NoAddress(String),
    /// Connecting did not finish within the given time.
    TimedOut(Duration),
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NetError::Socket(code) => write!(f, "{code}"),
            NetError::Lookup(code) => write!(f, "{code}"),
            NetError::NoAddress(host) => write!(f, "`{host}` resolves to no address"),
            NetError::TimedOut(timeout) => {
                write!(f, "connecting timed out after {} ms", timeout.as_millis())
            }
        }
    }
}

impl std::error::Error for NetError {}

impl From<ErrorCode> for NetError {
    fn from(code: ErrorCode) -> Self {
        NetError::Socket(code)
    }
}

/// The addresses `host` resolves to: `host` itself if it is an IP address literal, the loopback
/// addresses for `localhost`, which RFC 6761 reserves for them and `wasi:sockets` hosts may not
/// resolve, and the result of a `wasi:sockets` lookup otherwise.
pub async fn resolve(host: &str) -> Result<Vec<IpAddr>, NetError> {
    if let Ok(addr) = host.parse::<IpAddr>() {
        return Ok(vec![addr]);
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Ok(vec![Ipv4Addr::LOCALHOST.into(), Ipv6Addr::LOCALHOST.into()]);
    }
    let addrs = resolve_addresses(host.to_string())
        .await
        .map_err(NetError::Lookup)?;
    if addrs.is_empty() {
        return Err(NetError::NoAddress(host.to_string()));
    }
    Ok(addrs.into_iter().map(from_wasi_ip).collect())
}

/// A TCP socket connected to `addr`. With a `timeout`, connecting fails with
/// [`NetError::TimedOut`] once it has not finished in that time.
pub async fn connect(addr: SocketAddr, timeout: Option<Duration>) -> Result<TcpSocket, NetError> {
    let socket = TcpSocket::create(family(addr.ip()))?;
    match within(timeout, socket.connect(to_wasi(addr))).await {
        Some(Ok(())) => Ok(socket),
        Some(Err(error)) => Err(error.into()),
        None => Err(NetError::TimedOut(timeout.unwrap_or_default())),
    }
}

/// A listening TCP socket.
pub struct TcpListener {
    /// The listening socket. Accepting stops when it is dropped.
    pub socket: TcpSocket,
    /// The accepted sockets, in arrival order.
    pub incoming: StreamReader<TcpSocket>,
    /// The address the socket is bound to.
    pub local_addr: SocketAddr,
}

/// A TCP socket bound to `addr` and listening.
pub fn listen(addr: SocketAddr) -> Result<TcpListener, NetError> {
    let socket = TcpSocket::create(family(addr.ip()))?;
    socket.bind(to_wasi(addr))?;
    let incoming = socket.listen()?;
    let local_addr = from_wasi(socket.get_local_address()?);
    Ok(TcpListener {
        socket,
        incoming,
        local_addr,
    })
}

/// The `wasi:sockets` address family of `addr`.
fn family(addr: IpAddr) -> IpAddressFamily {
    match addr {
        IpAddr::V4(_) => IpAddressFamily::Ipv4,
        IpAddr::V6(_) => IpAddressFamily::Ipv6,
    }
}

/// `addr` as a `wasi:sockets` address.
fn to_wasi(addr: SocketAddr) -> IpSocketAddress {
    match addr {
        SocketAddr::V4(addr) => {
            let [a, b, c, d] = addr.ip().octets();
            IpSocketAddress::Ipv4(Ipv4SocketAddress {
                port: addr.port(),
                address: (a, b, c, d),
            })
        }
        SocketAddr::V6(addr) => {
            let [a, b, c, d, e, f, g, h] = addr.ip().segments();
            IpSocketAddress::Ipv6(Ipv6SocketAddress {
                port: addr.port(),
                flow_info: addr.flowinfo(),
                address: (a, b, c, d, e, f, g, h),
                scope_id: addr.scope_id(),
            })
        }
    }
}

/// A `wasi:sockets` IP address as a `std` one.
fn from_wasi_ip(addr: IpAddress) -> IpAddr {
    match addr {
        IpAddress::Ipv4((a, b, c, d)) => Ipv4Addr::new(a, b, c, d).into(),
        IpAddress::Ipv6((a, b, c, d, e, f, g, h)) => Ipv6Addr::new(a, b, c, d, e, f, g, h).into(),
    }
}

/// A `wasi:sockets` socket address as a `std` one.
fn from_wasi(addr: IpSocketAddress) -> SocketAddr {
    match addr {
        IpSocketAddress::Ipv4(addr) => {
            let (a, b, c, d) = addr.address;
            SocketAddrV4::new(Ipv4Addr::new(a, b, c, d), addr.port).into()
        }
        IpSocketAddress::Ipv6(addr) => {
            let (a, b, c, d, e, f, g, h) = addr.address;
            let ip = Ipv6Addr::new(a, b, c, d, e, f, g, h);
            SocketAddrV6::new(ip, addr.port, addr.flow_info, addr.scope_id).into()
        }
    }
}

/// The reading half of a [`Connection`]: the reads of the socket's receive stream, and the future
/// of its outcome.
pub struct ConnectionReader {
    incoming: crate::stream::ReadPump<u8>,
    outcome: Option<wit_bindgen::FutureReader<Result<(), ErrorCode>>>,
    /// The socket, which must outlive its streams, so it is declared last.
    _socket: Rc<TcpSocket>,
}

impl ConnectionReader {
    /// The next bytes received, or `None` once the peer ended its side. The bytes of a read that
    /// was cancelled by dropping its future are returned by the next read.
    pub async fn read(&mut self) -> Result<Option<Vec<u8>>, NetError> {
        while let Some(bytes) = poll_fn(|cx| self.incoming.poll_read(cx)).await {
            if !bytes.is_empty() {
                return Ok(Some(bytes));
            }
        }
        if let Some(outcome) = self.outcome.take() {
            outcome.await?;
        }
        Ok(None)
    }
}

/// The writing half of a [`Connection`]: the stream the socket sends, and the future of the
/// outcome of sending it. The outcome is only read after a failed write and when the stream ends,
/// so an idle connection doesn't keep a task running.
pub struct ConnectionWriter {
    stream: Option<wit_bindgen::StreamWriter<u8>>,
    sent: Option<wit_bindgen::FutureReader<Result<(), ErrorCode>>>,
    /// The socket, which must outlive its streams, so it is declared last.
    _socket: Rc<TcpSocket>,
}

impl ConnectionWriter {
    /// Send as much of `data` as the host takes without waiting, and return the bytes not sent.
    /// The write is polled once, and cancelled if the host doesn't complete it in that poll. A
    /// failed write doesn't send bytes, and the next [`ConnectionWriter::write`] reports the error.
    pub fn try_write(&mut self, data: Vec<u8>) -> Vec<u8> {
        let Some(stream) = self.stream.as_mut() else {
            return data;
        };
        let mut write = pin!(stream.write(data));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let (_, unwritten) = match write.as_mut().poll(&mut cx) {
            Poll::Ready(outcome) => outcome,
            Poll::Pending => write.cancel(),
        };
        unwritten.into_vec()
    }

    /// Send all of `data`.
    pub async fn write(&mut self, data: Vec<u8>) -> Result<(), NetError> {
        let Some(stream) = self.stream.as_mut() else {
            return Err(NetError::Socket(ErrorCode::InvalidState));
        };
        let unwritten = stream.write_all(data).await;
        if unwritten.is_empty() {
            return Ok(());
        }
        self.stream = None;
        if let Some(sent) = self.sent.take() {
            sent.await?;
        }
        Err(NetError::Socket(ErrorCode::ConnectionBroken))
    }

    /// End this side of the connection, without waiting for the host. Fails with the error of
    /// the send if the send already failed.
    pub async fn shutdown(&mut self) -> Result<(), NetError> {
        self.stream = None;
        let Some(sent) = self.sent.take() else {
            return Ok(());
        };
        let mut outcome = pin!(sent.into_future());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let result = match outcome.as_mut().poll(&mut cx) {
            Poll::Ready(result) => result,
            Poll::Pending => outcome.cancel().unwrap_or(Ok(())),
        };
        Ok(result?)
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
    let socket = connect(addr, timeout).await?;
    let (received, outcome) = socket.receive();
    let (tx, rx) = wasip3::wit_stream::new::<u8>();
    let sent = socket.send(rx);
    let socket = Rc::new(socket);
    Ok(Connection {
        reader: ConnectionReader {
            incoming: crate::stream::ReadPump::new(received, 64 * 1024),
            outcome: Some(outcome),
            _socket: Rc::clone(&socket),
        },
        writer: ConnectionWriter {
            stream: Some(tx),
            sent: Some(sent),
            _socket: socket,
        },
    })
}
