//! In-process UDP sockets bound to a host of a running [`Network`]
//! (design section 12).
//!
//! [`Network`]: crate::Network

use crate::network::Shared;
use bytes::Bytes;
use gns_core::stats::{DropReason, Drops, SocketStats};
use gns_core::{Ecn, NodeId};
use std::collections::VecDeque;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

/// Default receive buffer, payload bytes (like a kernel socket with a raised
/// `SO_RCVBUF`).
pub const DEFAULT_RECV_BUFFER: usize = gns_core::sim::DEFAULT_RECV_BUFFER;

/// Most segments accepted in one segmented transmit.
pub const MAX_SEGMENTS: usize = 64;

/// A received datagram with its metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RxDatagram {
    /// Source address.
    pub src: SocketAddr,
    /// Destination address (one of the receiving host's addresses).
    pub dst: SocketAddr,
    /// ECN codepoint.
    pub ecn: Ecn,
    /// Modelled arrival time at the host (ns since the network started).
    pub arrival: u64,
    /// Time the sender sent it (ns since the network started).
    pub sent_at: u64,
    /// Payload.
    pub payload: Bytes,
}

/// Per-datagram metadata of [`UdpSocket::poll_recv`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecvMeta {
    /// Source address.
    pub addr: SocketAddr,
    /// Bytes written to the buffer (a datagram longer than the buffer is
    /// truncated, as with a kernel socket).
    pub len: usize,
    /// Size of each datagram in the buffer; always equal to `len` (one
    /// datagram per buffer, no receive coalescing).
    pub stride: usize,
    /// ECN codepoint.
    pub ecn: Option<Ecn>,
    /// Local destination address of the datagram.
    pub dst_ip: Option<IpAddr>,
    /// Modelled arrival time (ns since the network started).
    pub arrival: u64,
}

/// An outgoing transmit: one buffer holding one datagram, or several
/// datagrams of `segment_size` bytes each (the last may be shorter).
#[derive(Clone, Copy, Debug)]
pub struct Transmit<'a> {
    /// Destination.
    pub destination: SocketAddr,
    /// ECN codepoint; `None`: the socket's default
    /// ([`UdpSocket::set_ecn`], Not-ECT unless set).
    pub ecn: Option<Ecn>,
    /// Datagram(s).
    pub contents: &'a [u8],
    /// Segment size for segmented transmits.
    pub segment_size: Option<usize>,
    /// Source address; must be an address of the host. `None`: the bound
    /// address, or the address chosen by the route.
    pub src_ip: Option<IpAddr>,
}

/// What a send does when the simulator itself is overloaded (the inbox of
/// the worker owning the first link is full).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum OverloadPolicy {
    /// Drop and count (`overload` on the socket); the send still succeeds.
    /// This is the default: sends never block and never report pending.
    #[default]
    Drop,
    /// Wait until the worker has room. Meant for benchmarks and
    /// as-fast-as-possible generators that want a lossless ceiling.
    Wait,
}

#[derive(Debug, Default)]
struct RxQueue {
    q: VecDeque<RxDatagram>,
    bytes: usize,
    limit: usize,
    waker: Option<Waker>,
    waiters: usize,
    /// The socket is closed: deliveries are refused. Checked under the lock
    /// so that no datagram is queued after `close` emptied the queue.
    closed: bool,
    /// The network has stopped: no datagram will arrive any more.
    stopped: bool,
}

/// Outcome of [`SocketShared::deliver_batch`]: datagrams not queued.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Delivery {
    /// Dropped because the receive buffer was full.
    pub rx_buffer_full: u64,
    /// Dropped because the socket was closed (counted as `no_socket`).
    pub closed: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub tx_packets: AtomicU64,
    pub tx_bytes: AtomicU64,
    pub rx_packets: AtomicU64,
    pub rx_bytes: AtomicU64,
    pub rx_full: AtomicU64,
    pub overload: AtomicU64,
    pub no_route: AtomicU64,
    pub send_errors: AtomicU64,
}

/// State shared between a socket handle and the workers delivering to it.
#[derive(Debug)]
pub(crate) struct SocketShared {
    pub host: NodeId,
    pub local: SocketAddr,
    pub index: u64,
    rx: Mutex<RxQueue>,
    cv: Condvar,
    pub counters: Counters,
    pub closed: AtomicBool,
    pub hop_limit: AtomicU8,
    /// Default ECN codepoint (bits) of sends that do not give one.
    pub ecn: AtomicU8,
    pub overload_wait: AtomicBool,
    next_id: AtomicU64,
    rx_limit: AtomicUsize,
}

impl SocketShared {
    pub fn new(host: NodeId, local: SocketAddr, index: u64) -> SocketShared {
        SocketShared {
            host,
            local,
            index,
            rx: Mutex::new(RxQueue {
                limit: DEFAULT_RECV_BUFFER,
                ..RxQueue::default()
            }),
            cv: Condvar::new(),
            counters: Counters::default(),
            closed: AtomicBool::new(false),
            hop_limit: AtomicU8::new(gns_core::packet::DEFAULT_HOP_LIMIT),
            ecn: AtomicU8::new(0),
            overload_wait: AtomicBool::new(false),
            next_id: AtomicU64::new(0),
            rx_limit: AtomicUsize::new(DEFAULT_RECV_BUFFER),
        }
    }

    /// Identifiers: socket index in the high bits, a counter in the low 40.
    pub fn next_ids(&self, n: u64) -> u64 {
        (self.index << 40) | self.next_id.fetch_add(n, Ordering::Relaxed)
    }

    /// Delivers a batch under one lock with at most one wake-up. `marks`,
    /// if given, receives per datagram in order `None` if it was queued or
    /// the reason it was refused.
    pub fn deliver_batch(
        &self,
        batch: &mut Vec<RxDatagram>,
        mut marks: Option<&mut Vec<Option<DropReason>>>,
    ) -> Delivery {
        let mut dropped = 0u64;
        let mut closed = 0u64;
        let mut accepted = 0u64;
        let mut bytes = 0u64;
        let (waker, notify) = {
            let mut rx = self.rx.lock().expect("rx lock");
            for d in batch.drain(..) {
                let mut mark = |m| {
                    if let Some(v) = marks.as_deref_mut() {
                        v.push(m);
                    }
                };
                if rx.closed {
                    closed += 1;
                    mark(Some(DropReason::NoSocket));
                    continue;
                }
                let len = d.payload.len();
                if rx.bytes + len > rx.limit {
                    dropped += 1;
                    mark(Some(DropReason::RxBufferFull));
                    continue;
                }
                rx.bytes += len;
                accepted += 1;
                bytes += len as u64;
                rx.q.push_back(d);
                mark(None);
            }
            // Counted under the lock: once a socket is closed (under this
            // lock) its counters are final.
            let c = &self.counters;
            c.rx_packets.fetch_add(accepted, Ordering::Relaxed);
            c.rx_bytes.fetch_add(bytes, Ordering::Relaxed);
            if dropped > 0 {
                c.rx_full.fetch_add(dropped, Ordering::Relaxed);
            }
            let w = if accepted > 0 { rx.waker.take() } else { None };
            (w, accepted > 0 && rx.waiters > 0)
        };
        if notify {
            self.cv.notify_all();
        }
        if let Some(w) = waker {
            w.wake();
        }
        Delivery {
            rx_buffer_full: dropped,
            closed,
        }
    }

    /// Wakes every receiver: the network has stopped.
    pub fn network_stopped(&self) {
        let waker = {
            let mut rx = self.rx.lock().expect("rx lock");
            rx.stopped = true;
            rx.waker.take()
        };
        self.cv.notify_all();
        if let Some(w) = waker {
            w.wake();
        }
    }

    pub fn stats(&self) -> SocketStats {
        let c = &self.counters;
        let mut drops = Drops::default();
        drops.add_n(DropReason::RxBufferFull, c.rx_full.load(Ordering::Relaxed));
        drops.add_n(DropReason::Overload, c.overload.load(Ordering::Relaxed));
        drops.add_n(DropReason::NoRoute, c.no_route.load(Ordering::Relaxed));
        SocketStats {
            tx_packets: c.tx_packets.load(Ordering::Relaxed),
            tx_bytes: c.tx_bytes.load(Ordering::Relaxed),
            rx_packets: c.rx_packets.load(Ordering::Relaxed),
            rx_bytes: c.rx_bytes.load(Ordering::Relaxed),
            drops,
            send_errors: c.send_errors.load(Ordering::Relaxed),
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let waker = {
            let mut rx = self.rx.lock().expect("rx lock");
            rx.closed = true;
            rx.q.clear();
            rx.bytes = 0;
            rx.waker.take()
        };
        self.cv.notify_all();
        if let Some(w) = waker {
            w.wake();
        }
    }
}

/// A UDP socket bound to a host of the simulated network.
///
/// `Send + Sync`: share it between threads with an `Arc`. Sends never block
/// and never report pending (unless [`OverloadPolicy::Wait`] is chosen): a
/// datagram is either accepted into the network or dropped and counted.
/// Dropping the socket closes it.
#[derive(Debug)]
pub struct UdpSocket {
    pub(crate) inner: Arc<SocketShared>,
    pub(crate) net: Arc<Shared>,
}

fn closed_err() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "socket is closed")
}

fn stopped_err() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "network is stopped")
}

impl UdpSocket {
    /// Bound local address.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.inner.local)
    }

    /// Name of the host the socket is bound on.
    pub fn host(&self) -> &str {
        &self.net.topo.nodes[self.inner.host].name
    }

    /// Network time in ns (the clock used for all timestamps).
    pub fn now(&self) -> u64 {
        self.net.clock.now()
    }

    /// Sets the hop limit (TTL) of sent packets.
    pub fn set_ttl(&self, ttl: u8) {
        self.inner.hop_limit.store(ttl, Ordering::Relaxed);
    }

    /// Sets the ECN codepoint of datagrams sent without one: by
    /// [`send_to`](Self::send_to), [`send_bytes_to`](Self::send_bytes_to)
    /// and transmits whose `ecn` is `None` (default Not-ECT). Queues with ECN
    /// marking (CoDel, FQ-CoDel) mark ECN-capable packets (ECT(0), ECT(1))
    /// as CE instead of dropping them; Not-ECT packets are dropped.
    pub fn set_ecn(&self, ecn: Ecn) {
        self.inner.ecn.store(ecn.bits(), Ordering::Relaxed);
    }

    /// The default ECN codepoint (see [`set_ecn`](Self::set_ecn)).
    pub fn ecn(&self) -> Ecn {
        Ecn::from_bits(self.inner.ecn.load(Ordering::Relaxed))
    }

    /// Sets the receive buffer limit in payload bytes. Datagrams already
    /// queued are kept.
    pub fn set_recv_buffer_size(&self, bytes: usize) {
        self.inner.rx.lock().expect("rx lock").limit = bytes;
        self.inner.rx_limit.store(bytes, Ordering::Relaxed);
    }

    /// Receive buffer limit in payload bytes.
    pub fn recv_buffer_size(&self) -> usize {
        self.inner.rx_limit.load(Ordering::Relaxed)
    }

    /// Chooses what sends do when the simulator is overloaded.
    pub fn set_overload_policy(&self, p: OverloadPolicy) {
        self.inner
            .overload_wait
            .store(p == OverloadPolicy::Wait, Ordering::Relaxed);
    }

    /// Counters of this socket.
    pub fn stats(&self) -> SocketStats {
        self.inner.stats()
    }

    /// Sends one datagram (copied once into a buffer). Returns
    /// `NetworkUnreachable` if the host has no route (the datagram is also
    /// counted as a `no_route` drop), like `sendto` with `ENETUNREACH`.
    pub fn send_to(&self, buf: &[u8], dst: SocketAddr) -> io::Result<usize> {
        self.send_bytes_to(Bytes::copy_from_slice(buf), dst)
            .map(|_| buf.len())
    }

    /// Sends one datagram without copying the payload.
    pub fn send_bytes_to(&self, payload: Bytes, dst: SocketAddr) -> io::Result<()> {
        let mut one = std::iter::once(payload);
        self.net
            .send(&self.inner, dst, None, self.ecn(), &mut one, true)
            .map(|_| ())
    }

    /// Sends a transmit: one datagram, or several of `segment_size` bytes
    /// (at most [`MAX_SEGMENTS`]). The contents are copied once; segments
    /// are slices of that copy. Every datagram is accepted or dropped and
    /// counted; per-datagram failures (no route, overload) do not make the
    /// call fail. Returns the number of datagrams.
    pub fn send_transmit(&self, t: &Transmit<'_>) -> io::Result<usize> {
        self.send_segments(
            Bytes::copy_from_slice(t.contents),
            t.segment_size,
            t.destination,
            t.src_ip,
            t.ecn.unwrap_or_else(|| self.ecn()),
        )
    }

    /// Zero-copy form of [`send_transmit`](Self::send_transmit): `payload`
    /// is split into `segment_size` slices.
    pub fn send_segments(
        &self,
        payload: Bytes,
        segment_size: Option<usize>,
        dst: SocketAddr,
        src_ip: Option<IpAddr>,
        ecn: Ecn,
    ) -> io::Result<usize> {
        let seg = match segment_size {
            Some(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "segment size 0",
                ));
            }
            Some(s) => s,
            None => payload.len().max(1),
        };
        let count = payload.len().div_ceil(seg).max(1);
        if count > MAX_SEGMENTS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{count} segments exceed the limit of {MAX_SEGMENTS}"),
            ));
        }
        let mut segments = (0..count).map(|i| {
            let start = i * seg;
            payload.slice(start..(start + seg).min(payload.len()))
        });
        self.net
            .send(&self.inner, dst, src_ip, ecn, &mut segments, false)
    }

    /// Poll-based send: always `Ready` (sends never wait, see
    /// [`send_transmit`](Self::send_transmit)).
    pub fn poll_send(&self, _cx: &mut Context<'_>, t: &Transmit<'_>) -> Poll<io::Result<usize>> {
        Poll::Ready(self.send_transmit(t))
    }

    fn take_batch(&self, rx: &mut RxQueue, out: &mut Vec<RxDatagram>, max: usize) -> usize {
        let n = rx.q.len().min(max);
        for _ in 0..n {
            let d = rx.q.pop_front().expect("counted");
            rx.bytes -= d.payload.len();
            out.push(d);
        }
        n
    }

    /// Takes up to `max` queued datagrams without waiting (`WouldBlock` if
    /// none; `NotConnected` once the network has stopped and the queue is
    /// empty).
    pub fn try_recv_batch(&self, out: &mut Vec<RxDatagram>, max: usize) -> io::Result<usize> {
        let mut rx = self.inner.rx.lock().expect("rx lock");
        if rx.closed {
            return Err(closed_err());
        }
        match self.take_batch(&mut rx, out, max) {
            0 if rx.stopped => Err(stopped_err()),
            0 => Err(io::ErrorKind::WouldBlock.into()),
            n => Ok(n),
        }
    }

    /// Waits until at least one datagram is queued (or `timeout` passes)
    /// and takes up to `max`. Returns `TimedOut` on timeout, and
    /// `NotConnected` once the network has stopped and the queue is empty.
    pub fn recv_batch(
        &self,
        out: &mut Vec<RxDatagram>,
        max: usize,
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        let deadline = timeout.map(|t| Instant::now() + t);
        let mut rx = self.inner.rx.lock().expect("rx lock");
        loop {
            if rx.closed {
                return Err(closed_err());
            }
            let n = self.take_batch(&mut rx, out, max);
            if n > 0 {
                return Ok(n);
            }
            if rx.stopped {
                return Err(stopped_err());
            }
            rx.waiters += 1;
            rx = match deadline {
                None => self.inner.cv.wait(rx).expect("rx lock"),
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        rx.waiters -= 1;
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    self.inner.cv.wait_timeout(rx, d - now).expect("rx lock").0
                }
            };
            rx.waiters -= 1;
        }
    }

    /// Blocking receive of one datagram without copying.
    pub fn recv_bytes(&self) -> io::Result<RxDatagram> {
        let mut v = Vec::with_capacity(1);
        self.recv_batch(&mut v, 1, None)?;
        Ok(v.pop().expect("one datagram"))
    }

    /// Non-blocking receive of one datagram without copying.
    pub fn try_recv_bytes(&self) -> io::Result<RxDatagram> {
        let mut v = Vec::with_capacity(1);
        self.try_recv_batch(&mut v, 1)?;
        Ok(v.pop().expect("one datagram"))
    }

    fn copy_out(d: &RxDatagram, buf: &mut [u8]) -> usize {
        let n = d.payload.len().min(buf.len());
        buf[..n].copy_from_slice(&d.payload[..n]);
        n
    }

    /// Blocking receive into `buf`. A longer datagram is truncated.
    pub fn recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let d = self.recv_bytes()?;
        Ok((Self::copy_out(&d, buf), d.src))
    }

    /// Receive into `buf`, waiting at most `timeout` (`TimedOut` after).
    pub fn recv_from_timeout(
        &self,
        buf: &mut [u8],
        timeout: Duration,
    ) -> io::Result<(usize, SocketAddr)> {
        let mut v = Vec::with_capacity(1);
        self.recv_batch(&mut v, 1, Some(timeout))?;
        let d = v.pop().expect("one datagram");
        Ok((Self::copy_out(&d, buf), d.src))
    }

    /// Non-blocking receive into `buf` (`WouldBlock` if nothing is queued).
    pub fn try_recv_from(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
        let d = self.try_recv_bytes()?;
        Ok((Self::copy_out(&d, buf), d.src))
    }

    /// Poll-based batch receive: fills up to `min(bufs.len(), meta.len())`
    /// buffers, one datagram each, and returns how many. When nothing is
    /// queued, registers the waker (under the same lock that deliveries take,
    /// so no wake-up is lost) and returns `Pending`. One waker slot: the
    /// last registered waker is woken.
    pub fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let max = bufs.len().min(meta.len());
        let mut rx = self.inner.rx.lock().expect("rx lock");
        if rx.closed {
            return Poll::Ready(Err(closed_err()));
        }
        if rx.q.is_empty() {
            if rx.stopped {
                return Poll::Ready(Err(stopped_err()));
            }
            rx.waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        let n = rx.q.len().min(max);
        for i in 0..n {
            let d = rx.q.pop_front().expect("counted");
            rx.bytes -= d.payload.len();
            let len = Self::copy_out(&d, &mut bufs[i]);
            meta[i] = RecvMeta {
                addr: d.src,
                len,
                stride: len,
                ecn: Some(d.ecn),
                dst_ip: Some(d.dst.ip()),
                arrival: d.arrival,
            };
        }
        Poll::Ready(Ok(n))
    }

    /// Poll-based batch receive without copying.
    pub fn poll_recv_bytes(
        &self,
        cx: &mut Context<'_>,
        out: &mut Vec<RxDatagram>,
        max: usize,
    ) -> Poll<io::Result<usize>> {
        let mut rx = self.inner.rx.lock().expect("rx lock");
        if rx.closed {
            return Poll::Ready(Err(closed_err()));
        }
        if rx.q.is_empty() {
            if rx.stopped {
                return Poll::Ready(Err(stopped_err()));
            }
            rx.waker = Some(cx.waker().clone());
            return Poll::Pending;
        }
        Poll::Ready(Ok(self.take_batch(&mut rx, out, max)))
    }

    /// Number of datagrams waiting.
    pub fn pending(&self) -> usize {
        self.inner.rx.lock().expect("rx lock").q.len()
    }
}

impl Drop for UdpSocket {
    fn drop(&mut self) {
        self.inner.close();
        self.net.unbind(&self.inner);
    }
}

impl Default for RecvMeta {
    fn default() -> Self {
        RecvMeta {
            addr: SocketAddr::from(([0, 0, 0, 0], 0)),
            len: 0,
            stride: 0,
            ecn: None,
            dst_ip: None,
            arrival: 0,
        }
    }
}
