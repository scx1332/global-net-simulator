//! The deterministic driver: virtual time, one thread, an event queue of
//! link wake-ups (design section 10).

use crate::capture::{CaptureDirection, CapturePoint, CaptureSink};
use crate::link::{Admission, Dropped, LinkDirection, Released};
use crate::node::{SocketTable, Verdict, forward};
use crate::observe::{FlowTable, Sample, Sampler};
use crate::packet::{DEFAULT_HOP_LIMIT, Ecn, Packet};
use crate::params::LinkParams;
use crate::stats::{
    DirectionSnapshot, DropReason, LinkSnapshot, NodeSnapshot, NodeStats, Snapshot, SocketSnapshot,
    SocketStats,
};
use crate::timeline::{Action, Change};
use crate::topology::{DirId, NodeId, Topology};
use bytes::Bytes;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

/// Default receive buffer of a socket, payload bytes.
pub const DEFAULT_RECV_BUFFER: usize = 4 << 20;

/// Handle of a socket in a [`Simulation`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SocketId(pub usize);

/// A datagram received by a socket.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Datagram {
    /// Modelled arrival time at the receiving host (ns).
    pub arrival: u64,
    /// Time the sender sent it (ns).
    pub sent_at: u64,
    /// Source address.
    pub src: SocketAddr,
    /// Destination address.
    pub dst: SocketAddr,
    /// ECN codepoint.
    pub ecn: Ecn,
    /// Packet identifier.
    pub id: u64,
    /// Payload.
    pub payload: Bytes,
}

/// Options of a send call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SendOptions {
    /// ECN codepoint.
    pub ecn: Ecn,
    /// Hop limit / TTL.
    pub hop_limit: u8,
}

impl Default for SendOptions {
    fn default() -> Self {
        SendOptions {
            ecn: Ecn::NotEct,
            hop_limit: DEFAULT_HOP_LIMIT,
        }
    }
}

#[derive(Debug)]
struct SimSocket {
    host: NodeId,
    local: SocketAddr,
    rx: VecDeque<Datagram>,
    rx_bytes: usize,
    rx_limit: usize,
    stats: SocketStats,
    open: bool,
}

struct Capture {
    /// Per direction, then per node.
    points: Vec<bool>,
    sink: Box<dyn CaptureSink>,
}

struct Sampling {
    sampler: Sampler,
    dirs: Vec<DirId>,
    next: u64,
    out: Vec<Sample>,
}

/// Deterministic simulation in virtual time.
///
/// A run is a pure function of the topology (including its seed) and the
/// sequence of calls with their virtual times.
pub struct Simulation {
    topo: Arc<Topology>,
    dirs: Vec<LinkDirection>,
    /// Time of the pending wake-up entry of each direction (`u64::MAX`: none).
    scheduled: Vec<u64>,
    wake: BinaryHeap<Reverse<(u64, usize)>>,
    node_stats: Vec<NodeStats>,
    tables: Vec<SocketTable<usize>>,
    sockets: Vec<SimSocket>,
    now: u64,
    next_id: u64,
    scratch: Vec<Released>,
    capture: Option<Capture>,
    dir_names: Vec<String>,
    /// Scheduled changes (the topology's timeline) and the next to apply.
    changes: Vec<Change>,
    next_change: usize,
    sampling: Option<Sampling>,
    flows: Option<FlowTable>,
    drops: Vec<Dropped>,
}

impl std::fmt::Debug for Simulation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Simulation")
            .field("now", &self.now)
            .finish_non_exhaustive()
    }
}

impl Simulation {
    /// New simulation at time 0.
    pub fn new(topo: impl Into<Arc<Topology>>) -> Simulation {
        let topo: Arc<Topology> = topo.into();
        let dirs = topo.new_directions();
        let n = topo.nodes.len();
        let dir_names = (0..topo.direction_count())
            .map(|d| topo.dir_name(d))
            .collect();
        Simulation {
            scheduled: vec![u64::MAX; dirs.len()],
            dirs,
            wake: BinaryHeap::new(),
            node_stats: vec![NodeStats::default(); n],
            tables: (0..n).map(|_| SocketTable::new()).collect(),
            sockets: Vec::new(),
            now: 0,
            next_id: 1,
            scratch: Vec::new(),
            capture: None,
            dir_names,
            changes: topo.timeline.changes().to_vec(),
            next_change: 0,
            sampling: None,
            flows: None,
            drops: Vec::new(),
            topo,
        }
    }

    /// The topology.
    pub fn topology(&self) -> &Topology {
        &self.topo
    }

    /// Current virtual time (ns).
    pub fn now(&self) -> u64 {
        self.now
    }

    /// State machine of a direction.
    pub fn direction(&self, d: DirId) -> &LinkDirection {
        &self.dirs[d]
    }

    /// Captures packets released by the given directions.
    pub fn set_capture(&mut self, dirs: &[DirId], sink: Box<dyn CaptureSink>) {
        let points: Vec<CapturePoint> = dirs.iter().map(|&d| CapturePoint::Direction(d)).collect();
        self.set_capture_at(&points, sink);
    }

    /// Captures packets at the given points (directions and hosts).
    pub fn set_capture_at(&mut self, at: &[CapturePoint], sink: Box<dyn CaptureSink>) {
        let nd = self.dirs.len();
        let mut points = vec![false; nd + self.topo.nodes.len()];
        for p in at {
            points[p.id(nd)] = true;
        }
        self.capture = Some(Capture { points, sink });
    }

    fn capture_host(&mut self, node: NodeId, time: u64, packet: &Packet, dir: CaptureDirection) {
        let nd = self.dirs.len();
        if let Some(c) = &mut self.capture
            && c.points[nd + node]
        {
            let name = &self.topo.nodes[node].name;
            c.sink.capture_directed(nd + node, name, time, packet, dir);
        }
    }

    /// Samples the given directions (all if empty) every `interval` ns,
    /// at times `interval`, `2 * interval`, ... (design section 13).
    pub fn set_sampling(&mut self, interval: u64, dirs: &[DirId]) {
        let dirs = if dirs.is_empty() {
            (0..self.dirs.len()).collect()
        } else {
            dirs.to_vec()
        };
        let interval = interval.max(1);
        let first = (self.now / interval + 1) * interval;
        let mut sampler = Sampler::starting_at(interval, first - interval);
        for &d in &dirs {
            self.dirs[d].take_peaks();
            sampler.baseline(d, &self.dirs[d]);
        }
        self.sampling = Some(Sampling {
            next: first,
            sampler,
            dirs,
            out: Vec::new(),
        });
    }

    /// Samples taken so far (removed from the simulation).
    pub fn take_samples(&mut self) -> Vec<Sample> {
        self.sampling
            .as_mut()
            .map(|s| std::mem::take(&mut s.out))
            .unwrap_or_default()
    }

    /// Counts packets per flow (5-tuple), keeping at most `limit` flows
    /// individually (design section 13).
    pub fn set_flow_accounting(&mut self, limit: usize) {
        self.flows = Some(FlowTable::new(limit));
        for d in &mut self.dirs {
            d.set_record_drops(true);
        }
    }

    /// Per-flow counters, if flow accounting is on.
    pub fn flows(&self) -> Option<&FlowTable> {
        self.flows.as_ref()
    }

    /// Moves the drops recorded by direction `d` into the flow table.
    fn collect_drops(&mut self, d: DirId) {
        if let Some(f) = &mut self.flows {
            self.dirs[d].take_drops(&mut self.drops);
            for x in self.drops.drain(..) {
                f.dropped(&x.packet, x.reason);
            }
        }
    }

    fn take_sample(&mut self) {
        let Some(s) = &mut self.sampling else { return };
        let t = s.next;
        for &d in &s.dirs {
            self.dirs[d].advance_to(t);
            let sample = s
                .sampler
                .sample(t, d, &self.dir_names[d], &mut self.dirs[d]);
            s.out.push(sample);
        }
        s.next += s.sampler.interval();
    }

    /// Removes and returns the capture sink.
    pub fn take_capture(&mut self) -> Option<Box<dyn CaptureSink>> {
        self.capture.take().map(|c| c.sink)
    }

    /// Binds a socket on `host`.
    pub fn bind(&mut self, host: &str, addr: SocketAddr) -> io::Result<SocketId> {
        let node = self.topo.node_id(host).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("unknown host '{host}'"))
        })?;
        let id = self.sockets.len();
        let local = self.tables[node].bind(&self.topo, node, addr, id)?;
        self.sockets.push(SimSocket {
            host: node,
            local,
            rx: VecDeque::new(),
            rx_bytes: 0,
            rx_limit: DEFAULT_RECV_BUFFER,
            stats: SocketStats::default(),
            open: true,
        });
        Ok(SocketId(id))
    }

    /// Closes a socket; queued datagrams are discarded.
    pub fn close(&mut self, s: SocketId) {
        let sock = &mut self.sockets[s.0];
        if sock.open {
            sock.open = false;
            sock.rx.clear();
            sock.rx_bytes = 0;
            self.tables[sock.host].unbind(sock.local);
        }
    }

    /// Bound address of a socket.
    pub fn local_addr(&self, s: SocketId) -> SocketAddr {
        self.sockets[s.0].local
    }

    /// Sets the receive buffer limit (payload bytes).
    pub fn set_recv_buffer(&mut self, s: SocketId, bytes: usize) {
        self.sockets[s.0].rx_limit = bytes;
    }

    /// Counters of a socket.
    pub fn socket_stats(&self, s: SocketId) -> &SocketStats {
        &self.sockets[s.0].stats
    }

    /// Sends a datagram at the current time.
    pub fn send(&mut self, s: SocketId, dst: SocketAddr, payload: Bytes) -> io::Result<()> {
        self.send_with(s, dst, payload, SendOptions::default())
    }

    /// Sends a datagram at the current time with options.
    pub fn send_with(
        &mut self,
        s: SocketId,
        dst: SocketAddr,
        payload: Bytes,
        opts: SendOptions,
    ) -> io::Result<()> {
        let sock = &self.sockets[s.0];
        if !sock.open {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "socket is closed",
            ));
        }
        let host = sock.host;
        let local = sock.local;
        let result = self.prepare(host, local, dst, payload, opts);
        let sock = &mut self.sockets[s.0];
        match result {
            Err(e) => {
                if e.kind() == io::ErrorKind::NetworkUnreachable {
                    sock.stats.drops.add(DropReason::NoRoute);
                } else {
                    sock.stats.send_errors += 1;
                }
                Err(e)
            }
            Ok((packet, route)) => {
                sock.stats.tx_packets += 1;
                sock.stats.tx_bytes += packet.payload.len() as u64;
                self.node_stats[host].originated += 1;
                if let Some(f) = &mut self.flows {
                    f.sent(&packet);
                }
                match route {
                    None => self.deliver(host, self.now, packet),
                    Some(d) => {
                        self.capture_host(host, self.now, &packet, CaptureDirection::Outbound);
                        let _ = self.dirs[d].offer(self.now, packet);
                        self.collect_drops(d);
                        self.schedule(d);
                    }
                }
                Ok(())
            }
        }
    }

    /// Builds the packet and finds its egress direction (`None`: local).
    fn prepare(
        &mut self,
        host: NodeId,
        local: SocketAddr,
        dst: SocketAddr,
        payload: Bytes,
        opts: SendOptions,
    ) -> io::Result<(Packet, Option<DirId>)> {
        if dst.is_ipv6() != local.is_ipv6() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "destination address family differs from the socket's",
            ));
        }
        let max = crate::packet::max_udp_payload(&dst);
        if payload.len() > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "datagram of {} bytes exceeds the UDP maximum of {max}",
                    payload.len()
                ),
            ));
        }
        let topo = &self.topo;
        let local_dst = topo.is_local(host, dst.ip());
        let route = if local_dst {
            None
        } else {
            Some(topo.route(host, dst.ip()).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NetworkUnreachable,
                    format!("no route to {dst}"),
                )
            })?)
        };
        let src_ip = if local.ip().is_unspecified() {
            if local_dst {
                dst.ip()
            } else {
                topo.source_addr(host, dst.ip()).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::AddrNotAvailable, "no source address")
                })?
            }
        } else {
            local.ip()
        };
        let mut p = Packet::udp(
            SocketAddr::new(src_ip, local.port()),
            dst,
            payload,
            &topo.settings.headers,
            self.now,
        );
        p.id = self.next_id;
        self.next_id += 1;
        p.ecn = opts.ecn;
        p.hop_limit = opts.hop_limit;
        Ok((p, route))
    }

    /// Next queued datagram of a socket.
    pub fn recv(&mut self, s: SocketId) -> Option<Datagram> {
        let sock = &mut self.sockets[s.0];
        let d = sock.rx.pop_front()?;
        sock.rx_bytes -= d.payload.len();
        Some(d)
    }

    /// Number of datagrams waiting in a socket.
    pub fn pending(&self, s: SocketId) -> usize {
        self.sockets[s.0].rx.len()
    }

    /// Changes the parameters of a direction at the current time
    /// (transmissions that start from now on use them).
    pub fn set_params(&mut self, d: DirId, params: LinkParams) {
        self.dirs[d].set_params(self.now, params);
        self.collect_drops(d);
        self.schedule(d);
    }

    /// Takes a direction down or brings it up at the current time (design
    /// section 5, link state).
    pub fn set_up(&mut self, d: DirId, up: bool) {
        self.dirs[d].set_up(self.now, up);
        self.collect_drops(d);
        self.schedule(d);
    }

    /// Time of the next pending event (a link wake-up or a scheduled
    /// change), if any.
    pub fn next_event_time(&self) -> Option<u64> {
        let wake = self
            .scheduled
            .iter()
            .copied()
            .filter(|&t| t != u64::MAX)
            .min();
        let change = self.changes.get(self.next_change).map(|c| c.time);
        match (wake, change) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn apply_change(&mut self, i: usize) {
        let c = &self.changes[i];
        let (time, d) = (c.time, c.dir);
        match &c.action {
            Action::Set(o) => {
                let mut p = self.dirs[d].params().clone();
                // Geo delays were resolved when the timeline was built and
                // the result was validated then.
                o.apply_to(&mut p, &|| Err("unresolved geo delay".into()))
                    .expect("timeline validated");
                self.dirs[d].set_params(time, p);
            }
            Action::Down => {
                self.dirs[d].set_up(time, false);
            }
            Action::Up => {
                self.dirs[d].set_up(time, true);
            }
        }
        self.collect_drops(d);
        self.schedule(d);
    }

    fn schedule(&mut self, d: DirId) {
        if let Some(w) = self.dirs[d].next_wakeup() {
            let w = w.max(self.now);
            if w < self.scheduled[d] {
                self.scheduled[d] = w;
                self.wake.push(Reverse((w, d)));
            }
        }
    }

    /// Processes every event up to and including time `t`, then sets the
    /// clock to `t` (if later than now). Scheduled changes at a time are
    /// applied before the link wake-ups at that time.
    pub fn run_until(&mut self, t: u64) {
        loop {
            let change = self.changes.get(self.next_change).map(|c| c.time);
            let wake = self.wake.peek().map(|Reverse((time, _))| *time);
            // A sample at T covers everything up to and including T: it is
            // taken once no event at or before T remains.
            if let Some(st) = self.sampling.as_ref().map(|s| s.next)
                && st <= t
                && change.is_none_or(|c| c > st)
                && wake.is_none_or(|w| w > st)
            {
                self.now = self.now.max(st);
                self.take_sample();
                continue;
            }
            if let Some(ct) = change
                && ct <= t
                && wake.is_none_or(|w| ct <= w)
            {
                self.now = self.now.max(ct);
                self.apply_change(self.next_change);
                self.next_change += 1;
                continue;
            }
            let Some(&Reverse((time, d))) = self.wake.peek() else {
                break;
            };
            if time > t {
                break;
            }
            self.wake.pop();
            if self.scheduled[d] != time {
                continue; // superseded by an earlier entry
            }
            self.scheduled[d] = u64::MAX;
            self.now = self.now.max(time);
            let mut released = std::mem::take(&mut self.scratch);
            self.dirs[d].poll(time, &mut released);
            self.collect_drops(d);
            for r in released.drain(..) {
                if let Some(c) = &mut self.capture
                    && c.points[d]
                {
                    c.sink.capture(d, &self.dir_names[d], r.arrival, &r.packet);
                }
                self.arrive(d, r.arrival, r.packet);
            }
            self.scratch = released;
            self.schedule(d);
        }
        self.now = self.now.max(t);
    }

    /// Earliest pending link wake-up, discarding superseded heap entries.
    fn next_wake(&mut self) -> Option<u64> {
        while let Some(&Reverse((time, d))) = self.wake.peek() {
            if self.scheduled[d] == time {
                return Some(time);
            }
            self.wake.pop();
        }
        None
    }

    /// Processes events until no packet is queued or in propagation on any
    /// link; returns the time of the last event processed. Scheduled
    /// changes up to that time are applied; later ones stay pending.
    pub fn run_until_idle(&mut self) -> u64 {
        while let Some(t) = self.next_wake() {
            self.run_until(t);
        }
        self.now
    }

    fn arrive(&mut self, d: DirId, at: u64, mut packet: Packet) {
        let node = self.topo.dir_to(d);
        self.node_stats[node].received += 1;
        self.capture_host(node, at, &packet, CaptureDirection::Inbound);
        match forward(&self.topo, node, &mut packet) {
            Verdict::Forward(next) => {
                self.node_stats[node].forwarded += 1;
                if let Admission::Dropped(_) = self.dirs[next].offer(at, packet) {
                    // Counted by the direction.
                }
                self.collect_drops(next);
                self.schedule(next);
            }
            Verdict::Deliver => self.deliver(node, at, packet),
            Verdict::Drop(r) => {
                self.node_stats[node].drops.add(r);
                if let Some(f) = &mut self.flows {
                    f.dropped(&packet, r);
                }
            }
        }
    }

    fn deliver(&mut self, node: NodeId, at: u64, packet: Packet) {
        let Some(&s) = self.tables[node].lookup(packet.dst) else {
            self.node_stats[node].drops.add(DropReason::NoSocket);
            if let Some(f) = &mut self.flows {
                f.dropped(&packet, DropReason::NoSocket);
            }
            return;
        };
        let sock = &mut self.sockets[s];
        let len = packet.payload.len();
        if sock.rx_bytes + len > sock.rx_limit {
            sock.stats.drops.add(DropReason::RxBufferFull);
            self.node_stats[node].drops.add(DropReason::RxBufferFull);
            if let Some(f) = &mut self.flows {
                f.dropped(&packet, DropReason::RxBufferFull);
            }
            return;
        }
        if let Some(f) = &mut self.flows {
            f.delivered(&packet, at);
        }
        self.node_stats[node].delivered += 1;
        sock.rx_bytes += len;
        sock.stats.rx_packets += 1;
        sock.stats.rx_bytes += len as u64;
        sock.rx.push_back(Datagram {
            arrival: at,
            sent_at: packet.sent_at,
            src: packet.src,
            dst: packet.dst,
            ecn: packet.ecn,
            id: packet.id,
            payload: packet.payload,
        });
    }

    /// Copy of all counters.
    pub fn snapshot(&self) -> Snapshot {
        let topo = &self.topo;
        Snapshot {
            time: self.now,
            links: topo
                .links
                .iter()
                .enumerate()
                .map(|(l, link)| LinkSnapshot {
                    name: link.name.clone(),
                    directions: (0..2)
                        .map(|s| DirectionSnapshot {
                            name: self.dir_names[2 * l + s].clone(),
                            stats: self.dirs[2 * l + s].stats().clone(),
                        })
                        .collect(),
                })
                .collect(),
            nodes: topo
                .nodes
                .iter()
                .enumerate()
                .map(|(n, node)| {
                    let mut closed = SocketStats::default();
                    for s in self.sockets.iter().filter(|s| !s.open && s.host == n) {
                        closed.merge(&s.stats);
                    }
                    NodeSnapshot {
                        name: node.name.clone(),
                        kind: node.kind.name(),
                        stats: self.node_stats[n].clone(),
                        closed_sockets: closed,
                    }
                })
                .collect(),
            sockets: self
                .sockets
                .iter()
                .filter(|s| s.open)
                .map(|s| SocketSnapshot {
                    host: topo.nodes[s.host].name.clone(),
                    local_addr: s.local.to_string(),
                    stats: s.stats.clone(),
                })
                .collect(),
        }
    }
}
