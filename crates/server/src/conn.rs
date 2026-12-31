//! Bounds on a connection, whatever it asks for: how many may be open, and
//! how long one may leave a response unread.  Both hold before any token is
//! checked, so a client without one cannot use up the server's file
//! descriptors or memory.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Instant, Sleep};

/// Connections the server takes beside its change streams, which hold one
/// each: with the default 256 streams, 512 in all.  That and the server's
/// own files stay under the usual limit of 1,024 descriptors.
const BESIDE_STREAMS: usize = 256;
/// Connections no single address can take.  The rest is enough for every
/// change stream and 128 requests beside them, since a reverse proxy brings
/// all of its clients from one address.
const FOR_OTHERS: usize = 128;
/// How long a client may take nothing of a response being sent to it.  A
/// slow client that does read can look idle for a while, since the kernel
/// asks for more only once a good part of its buffer has gone out.
const WRITE_STALL: Duration = Duration::from_secs(60);
/// How often a full table is logged, however many clients it turns away.
const WARN_EVERY: Duration = Duration::from_secs(60);

/// What [`crate::serve`] holds every connection to.
#[derive(Clone, Copy)]
pub struct Limits {
    /// Until the request's headers (and a TLS handshake) are complete.
    pub header_read: Duration,
    /// [`WRITE_STALL`]; tests shorten it.
    pub write_stall: Duration,
    /// Connections open at once.
    pub connections: usize,
    /// Of those, the most from one address.
    pub per_address: usize,
}

impl Limits {
    /// The limits for a server of up to `max_streams` change streams.
    pub fn new(max_streams: usize, header_read: Duration) -> Self {
        let connections = max_streams.saturating_add(BESIDE_STREAMS);
        Limits {
            header_read,
            write_stall: WRITE_STALL,
            connections,
            per_address: connections - FOR_OTHERS,
        }
    }
}

/// The open connections, in all and by client.
#[derive(Default)]
pub struct Open {
    total: usize,
    per: HashMap<IpAddr, usize>,
    warned: Option<Instant>,
}

/// One connection's place in [`Open`], freed when dropped.
pub struct Place {
    open: Arc<Mutex<Open>>,
    client: IpAddr,
}

impl Drop for Place {
    fn drop(&mut self) {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        open.total -= 1;
        if let Some(n) = open.per.get_mut(&self.client) {
            *n -= 1;
            if *n == 0 {
                open.per.remove(&self.client);
            }
        }
    }
}

/// A place for a connection from `peer`, or `None` when `limits` has none
/// left, in all or for this client.
pub fn place(open: &Arc<Mutex<Open>>, limits: &Limits, peer: IpAddr) -> Option<Place> {
    let client = client(peer);
    let mut o = open.lock().unwrap_or_else(PoisonError::into_inner);
    let mine = o.per.get(&client).copied().unwrap_or(0);
    if o.total >= limits.connections || mine >= limits.per_address {
        if o.warned.is_none_or(|t| t.elapsed() >= WARN_EVERY) {
            o.warned = Some(Instant::now());
            eprintln!(
                "improv-server: too many connections ({} open, {mine} of them from {client}): \
                 closing new ones",
                o.total
            );
        }
        return None;
    }
    o.total += 1;
    *o.per.entry(client).or_default() += 1;
    drop(o);
    Some(Place {
        open: open.clone(),
        client,
    })
}

/// Who `peer` counts as: its address, or for IPv6 its /64 network, since
/// one machine is commonly given all of that.
fn client(peer: IpAddr) -> IpAddr {
    match peer.to_canonical() {
        IpAddr::V6(ip) if !ip.is_loopback() => {
            IpAddr::V6((u128::from(ip) & !u128::from(u64::MAX)).into())
        }
        ip => ip,
    }
}

/// A socket whose writes fail with `TimedOut` once the peer has taken
/// nothing for `limit`.  The clock runs only while a write waits, so a
/// quiet connection (a change stream between changes) is not affected.
pub struct Stall<I> {
    io: I,
    limit: Duration,
    waiting: Option<Pin<Box<Sleep>>>,
}

impl<I> Stall<I> {
    pub fn new(io: I, limit: Duration) -> Self {
        Stall {
            io,
            limit,
            waiting: None,
        }
    }

    fn bound<T>(
        &mut self,
        cx: &mut Context<'_>,
        wrote: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if wrote.is_ready() {
            self.waiting = None;
            return wrote;
        }
        let limit = self.limit;
        let clock = self
            .waiting
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(limit)));
        clock
            .as_mut()
            .poll(cx)
            .map(|()| Err(io::ErrorKind::TimedOut.into()))
    }
}

impl<I: AsyncRead + Unpin> AsyncRead for Stall<I> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for Stall<I> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let wrote = Pin::new(&mut self.io).poll_write(cx, buf);
        self.bound(cx, wrote)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let wrote = Pin::new(&mut self.io).poll_write_vectored(cx, bufs);
        self.bound(cx, wrote)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let flushed = Pin::new(&mut self.io).poll_flush(cx);
        self.bound(cx, flushed)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let shut = Pin::new(&mut self.io).poll_shutdown(cx);
        self.bound(cx, shut)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests;
