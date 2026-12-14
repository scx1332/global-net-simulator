//! The real-time network: configuration, shared state, the send path,
//! snapshots and parameter changes (design section 11).

use crate::clock::Clock;
use crate::inbox::{Control, Hand, Inbox, WorkerReport};
use crate::observe::{
    CaptureHandle, DEFAULT_CAPTURE_BUFFER, SamplingSpec, Validity, ValidityThresholds,
};
use crate::placement::{self, Placement};
use crate::socket::{RxDatagram, SocketShared, UdpSocket};
use crate::worker::Worker;
use bytes::Bytes;
use gns_core::capture::{CapturePoint, CaptureSink};
use gns_core::node::SocketTable;
use gns_core::observe::{FlowTable, Sample};
use gns_core::stats::{
    DirectionSnapshot, DirectionStats, DropReason, LinkSnapshot, NodeSnapshot, NodeStats,
    SocketSnapshot, SocketStats,
};
use gns_core::{DirId, Ecn, LinkParams, NodeId, NodeKind, Packet, Snapshot, Topology};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

/// Configuration of the real-time driver.
#[derive(Clone, Debug, PartialEq)]
pub struct RtConfig {
    /// Number of worker threads; 0 chooses automatically (one per group of
    /// links that may carry traffic, at most 4 and at most a quarter of the
    /// processors; see `docs/design.md`, placement).
    pub workers: usize,
    /// Spin budget: a worker sleeps until `due - spin`, then spins. The
    /// default 0 sleeps until the deadline: releases are a few microseconds
    /// late (with the default timer slack) and a worker with a busy link
    /// uses a fraction of a core. A budget such as 50 us gives
    /// sub-microsecond releases but can keep a core busy per worker. With
    /// `adaptive_spin` this is the upper bound of the budget.
    pub spin: Duration,
    /// Timer slack requested for worker threads (Linux). `None` keeps the
    /// operating system default (50 us for normal threads).
    pub timer_slack: Option<Duration>,
    /// Capacity of each worker's inbox, packets.
    pub inbox_capacity: usize,
    /// Worker of each link (index = link). `None`: chosen by `placement`.
    pub link_workers: Option<Vec<usize>>,
    /// How links are assigned to workers when `link_workers` is `None`.
    pub placement: Placement,
    /// Longest single sleep while a deadline is pending; short naps keep
    /// the processor in shallow idle states (0: no limit).
    pub max_nap: Duration,
    /// After the last activity, an idle worker keeps napping (instead of
    /// parking until woken) for this long, so that a packet arriving after
    /// a pause is admitted within microseconds.
    pub linger: Duration,
    /// Adapt the spin budget to the observed oversleep of naps (bounded by
    /// `spin`).
    pub adaptive_spin: bool,
}

impl Default for RtConfig {
    fn default() -> Self {
        RtConfig {
            workers: 0,
            spin: Duration::ZERO,
            timer_slack: Some(Duration::from_nanos(1)),
            inbox_capacity: 1 << 18,
            link_workers: None,
            placement: Placement::Auto,
            max_nap: Duration::from_millis(1),
            linger: Duration::from_secs(1),
            adaptive_spin: true,
        }
    }
}

#[derive(Debug)]
pub(crate) struct HostSockets {
    table: RwLock<Arc<SocketTable<Arc<SocketShared>>>>,
    generation: AtomicU64,
}

impl HostSockets {
    fn new() -> HostSockets {
        HostSockets {
            table: RwLock::new(Arc::new(SocketTable::new())),
            generation: AtomicU64::new(0),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn table(&self) -> Arc<SocketTable<Arc<SocketShared>>> {
        self.table.read().expect("socket table").clone()
    }
}

#[derive(Debug, Default)]
struct LocalCounters {
    delivered: AtomicU64,
    no_socket: AtomicU64,
    rx_buffer_full: AtomicU64,
}

/// State shared by workers, sockets and the [`Network`] handle.
#[derive(Debug)]
pub(crate) struct Shared {
    pub topo: Arc<Topology>,
    pub clock: Clock,
    pub config: RtConfig,
    pub inboxes: Vec<Inbox>,
    /// Owning worker of each direction.
    pub owner: Vec<usize>,
    pub hosts: Vec<HostSockets>,
    pub originated: Vec<AtomicU64>,
    /// Per node: datagrams a host sent to its own address, delivered or
    /// dropped on the sender's thread (no worker involved).
    local: Vec<LocalCounters>,
    pub stop: AtomicBool,
    /// Open sockets, and per node the summed counters of closed ones.
    sockets: Mutex<(Vec<Arc<SocketShared>>, Vec<SocketStats>)>,
    next_socket: AtomicU64,
    /// Samples pushed by the workers, with their direction.
    samples: Mutex<Vec<(usize, Sample)>>,
    /// Messages of failed workers.
    failures: Mutex<Vec<String>>,
    /// True while a capture runs.
    capturing: Mutex<bool>,
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, "network is stopped")
}

impl Shared {
    pub(crate) fn push_samples(&self, mut v: Vec<(usize, Sample)>) {
        if !v.is_empty() {
            self.samples.lock().expect("samples").append(&mut v);
        }
    }

    /// Sends a control message to every live worker and waits for each to
    /// answer through `done`. Fails if a worker has failed.
    fn broadcast(&self, make: &dyn Fn(mpsc::Sender<()>) -> Control) -> io::Result<()> {
        let (tx, rx) = mpsc::channel();
        for inbox in &self.inboxes {
            inbox.push_control(make(tx.clone()));
        }
        drop(tx);
        let mut answered = 0;
        while rx.recv_timeout(Duration::from_secs(10)).is_ok() {
            answered += 1;
        }
        if answered == self.inboxes.len() {
            Ok(())
        } else {
            Err(self.worker_error())
        }
    }

    fn worker_error(&self) -> io::Error {
        match self.failures.lock().expect("failures").first() {
            Some(f) => io::Error::other(format!("a worker thread failed: {f}")),
            None if self.stop.load(Ordering::SeqCst) => stopped(),
            None => io::Error::new(io::ErrorKind::TimedOut, "worker did not answer"),
        }
    }

    pub(crate) fn stop_capture(&self) {
        let _ = self.broadcast(&|done| Control::Capture { tx: None, done });
        *self.capturing.lock().expect("capturing") = false;
    }

    /// The send path, run on the caller's thread. `strict`: report "no
    /// route" as an error (single-datagram sends) instead of only counting it.
    pub(crate) fn send(
        &self,
        sock: &SocketShared,
        dst: SocketAddr,
        src_ip: Option<IpAddr>,
        ecn: Ecn,
        payloads: &mut dyn Iterator<Item = Bytes>,
        strict: bool,
    ) -> io::Result<usize> {
        let c = &sock.counters;
        let fail = |kind: io::ErrorKind, msg: String| {
            c.send_errors.fetch_add(1, Ordering::Relaxed);
            Err(io::Error::new(kind, msg))
        };
        if self.stop.load(Ordering::Relaxed) {
            return fail(io::ErrorKind::NotConnected, "network is stopped".into());
        }
        if sock.closed.load(Ordering::Relaxed) {
            return fail(io::ErrorKind::NotConnected, "socket is closed".into());
        }
        if dst.is_ipv6() != sock.local.is_ipv6() {
            return fail(
                io::ErrorKind::InvalidInput,
                "destination address family differs from the socket's".into(),
            );
        }
        let max_payload = gns_core::packet::max_udp_payload(&dst);
        let payloads: Vec<Bytes> = payloads.collect();
        if let Some(p) = payloads.iter().find(|p| p.len() > max_payload) {
            return fail(
                io::ErrorKind::InvalidInput,
                format!(
                    "datagram of {} bytes exceeds the UDP maximum of {max_payload}",
                    p.len()
                ),
            );
        }
        let topo = &self.topo;
        let host = sock.host;
        let local_dst = topo.is_local(host, dst.ip());
        let dir = if local_dst {
            None
        } else {
            topo.route(host, dst.ip())
        };
        let src = match src_ip {
            Some(ip) => {
                if ip.is_ipv6() != dst.is_ipv6() || !topo.is_local(host, ip) {
                    return fail(
                        io::ErrorKind::AddrNotAvailable,
                        format!("{ip} is not an address of this host"),
                    );
                }
                ip
            }
            None if !sock.local.ip().is_unspecified() => sock.local.ip(),
            None if local_dst => dst.ip(),
            None => match topo.source_addr(host, dst.ip()) {
                Some(ip) => ip,
                None => {
                    return fail(io::ErrorKind::AddrNotAvailable, "no source address".into());
                }
            },
        };
        let src = SocketAddr::new(src, sock.local.port());
        if !local_dst && dir.is_none() {
            let n = payloads.len() as u64;
            c.no_route.fetch_add(n, Ordering::Relaxed);
            return if strict {
                Err(io::Error::new(
                    io::ErrorKind::NetworkUnreachable,
                    format!("no route to {dst}"),
                ))
            } else {
                Ok(n as usize)
            };
        }
        let now = self.clock.now();
        let hop_limit = sock.hop_limit.load(Ordering::Relaxed);
        let headers = &topo.settings.headers;
        let mut batch: Vec<Hand> = Vec::new();
        let mut bytes = 0u64;
        let dir_u32 = dir.unwrap_or(0) as u32;
        for payload in payloads {
            bytes += payload.len() as u64;
            let mut p = Packet::udp(src, dst, payload, headers, now);
            p.ecn = ecn;
            p.hop_limit = hop_limit;
            batch.push(Hand {
                dir: dir_u32,
                at: now,
                packet: p,
            });
        }
        let n = batch.len();
        let first_id = sock.next_ids(n as u64);
        for (i, h) in batch.iter_mut().enumerate() {
            h.packet.id = first_id + i as u64;
        }
        c.tx_packets.fetch_add(n as u64, Ordering::Relaxed);
        c.tx_bytes.fetch_add(bytes, Ordering::Relaxed);
        self.originated[host].fetch_add(n as u64, Ordering::Relaxed);
        match dir {
            None => self.deliver_local(host, now, batch),
            Some(d) => {
                let inbox = &self.inboxes[self.owner[d]];
                if sock.overload_wait.load(Ordering::Relaxed) {
                    // End-to-end backpressure for generators: hold back
                    // while any worker is falling behind.
                    let limit = self.config.inbox_capacity / 4;
                    while self.inboxes.iter().any(|i| i.len() > limit)
                        && !self.stop.load(Ordering::Relaxed)
                    {
                        std::thread::sleep(Duration::from_micros(20));
                    }
                }
                inbox.push_batch(&mut batch);
                if !batch.is_empty() {
                    if sock.overload_wait.load(Ordering::Relaxed) {
                        while !batch.is_empty() && !self.stop.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_micros(20));
                            inbox.push_batch(&mut batch);
                        }
                    }
                    c.overload.fetch_add(batch.len() as u64, Ordering::Relaxed);
                }
            }
        }
        Ok(n)
    }

    /// Delivery of datagrams a host sends to one of its own addresses.
    fn deliver_local(&self, host: NodeId, now: u64, batch: Vec<Hand>) {
        let table = self.hosts[host].table();
        let c = &self.local[host];
        for h in batch {
            let p = h.packet;
            let Some(s) = table.lookup(p.dst) else {
                c.no_socket.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            let mut one = vec![RxDatagram {
                src: p.src,
                dst: p.dst,
                ecn: p.ecn,
                arrival: now,
                sent_at: p.sent_at,
                payload: p.payload,
            }];
            let out = s.deliver_batch(&mut one, None);
            c.rx_buffer_full
                .fetch_add(out.rx_buffer_full, Ordering::Relaxed);
            c.no_socket.fetch_add(out.closed, Ordering::Relaxed);
            c.delivered
                .fetch_add(1 - out.rx_buffer_full - out.closed, Ordering::Relaxed);
        }
    }

    pub(crate) fn unbind(&self, s: &SocketShared) {
        let hs = &self.hosts[s.host];
        let mut t = hs.table.write().expect("socket table");
        let mut new = (**t).clone();
        new.unbind(s.local);
        *t = Arc::new(new);
        hs.generation.fetch_add(1, Ordering::Release);
        drop(t);
        // The socket is closed (its counters no longer change): fold them
        // into the host's total and forget it.
        let mut g = self.sockets.lock().unwrap_or_else(|e| e.into_inner());
        let (open, closed) = &mut *g;
        if let Some(i) = open.iter().position(|x| x.index == s.index) {
            open.remove(i);
            closed[s.host].merge(&s.stats());
        }
    }
}

/// A running real-time network.
///
/// Dropping it stops and joins the worker threads.
#[derive(Debug)]
pub struct Network {
    shared: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    /// Counters at the moment the network was stopped.
    last: Mutex<Option<Snapshot>>,
}

impl Network {
    /// Starts the worker threads.
    pub fn start(topo: impl Into<Arc<Topology>>, config: RtConfig) -> io::Result<Network> {
        let topo: Arc<Topology> = topo.into();
        let links = topo.links.len();
        let weights = match &config.placement {
            Placement::Weighted(w) => {
                if w.len() != topo.direction_count() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "placement weights must give one value per direction",
                    ));
                }
                Some(w.as_slice())
            }
            _ => None,
        };
        let workers = match (&config.link_workers, config.workers) {
            (Some(v), 0) => v.iter().max().map_or(1, |m| m + 1),
            (None, 0) => placement::auto_workers(&topo, weights),
            (_, n) => n,
        };
        let owner: Vec<usize> = match &config.link_workers {
            Some(v) => {
                if v.len() != links || v.iter().any(|&w| w >= workers) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "link_workers must give a worker below `workers` for every link",
                    ));
                }
                (0..2 * links).map(|d| v[d / 2]).collect()
            }
            None => placement::assign(&topo, workers, &config.placement),
        };
        let shared = Arc::new(Shared {
            clock: Clock::new(),
            inboxes: (0..workers)
                .map(|_| Inbox::new(config.inbox_capacity))
                .collect(),
            owner,
            hosts: (0..topo.nodes.len()).map(|_| HostSockets::new()).collect(),
            originated: (0..topo.nodes.len()).map(|_| AtomicU64::new(0)).collect(),
            local: (0..topo.nodes.len())
                .map(|_| LocalCounters::default())
                .collect(),
            stop: AtomicBool::new(false),
            sockets: Mutex::new((Vec::new(), vec![SocketStats::default(); topo.nodes.len()])),
            next_socket: AtomicU64::new(0),
            samples: Mutex::new(Vec::new()),
            failures: Mutex::new(Vec::new()),
            capturing: Mutex::new(false),
            config: RtConfig { workers, ..config },
            topo,
        });
        let mut threads = Vec::with_capacity(workers);
        for w in 0..workers {
            let sh = shared.clone();
            let t = std::thread::Builder::new()
                .name(format!("gns-worker-{w}"))
                .spawn(move || {
                    let worker = Worker::new(w, sh.clone());
                    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker.run()));
                    if let Err(e) = r {
                        let msg = e
                            .downcast_ref::<&str>()
                            .map(|s| s.to_string())
                            .or_else(|| e.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "panic".into());
                        sh.failures
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push(format!("worker {w}: {msg}"));
                        sh.inboxes[w].mark_dead();
                    }
                })?;
            shared.inboxes[w].set_thread(t.thread().clone());
            threads.push(t);
        }
        Ok(Network {
            shared,
            threads: Mutex::new(threads),
            last: Mutex::new(None),
        })
    }

    /// Worker thread owning each direction (index = direction).
    pub fn placement(&self) -> &[usize] {
        &self.shared.owner
    }

    /// Message of the first worker thread that failed (panicked), if any.
    /// A network with a failed worker keeps running, but the directions of
    /// that worker no longer move and the run is not valid.
    pub fn failure(&self) -> Option<String> {
        self.shared
            .failures
            .lock()
            .expect("failures")
            .first()
            .cloned()
    }

    /// The topology.
    pub fn topology(&self) -> &Topology {
        &self.shared.topo
    }

    /// Addresses of a node, in interface order (`None`: no such node).
    pub fn addrs_of(&self, node: &str) -> Option<Vec<IpAddr>> {
        self.shared.topo.addrs_of(node)
    }

    /// First IPv4 address of a node.
    pub fn ipv4_of(&self, node: &str) -> Option<std::net::Ipv4Addr> {
        self.shared.topo.ipv4_of(node)
    }

    /// First IPv6 address of a node.
    pub fn ipv6_of(&self, node: &str) -> Option<std::net::Ipv6Addr> {
        self.shared.topo.ipv6_of(node)
    }

    /// Network time in ns since start.
    pub fn now(&self) -> u64 {
        self.shared.clock.now()
    }

    /// The configuration in effect.
    pub fn config(&self) -> &RtConfig {
        &self.shared.config
    }

    /// Binds a UDP socket on `host`. The address must be unspecified or an
    /// address of the host; port 0 picks an ephemeral port.
    pub fn bind(&self, host: &str, addr: SocketAddr) -> io::Result<UdpSocket> {
        let topo = &self.shared.topo;
        let node = topo.node_id(host).ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("unknown host '{host}'"))
        })?;
        if topo.nodes[node].kind != NodeKind::Host {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("'{host}' is a router; sockets bind on hosts"),
            ));
        }
        let hs = &self.shared.hosts[node];
        let mut t = hs.table.write().expect("socket table");
        let mut table = (**t).clone();
        let index = self.shared.next_socket.fetch_add(1, Ordering::Relaxed);
        let mut created = None;
        table.bind_with(topo, node, addr, |local| {
            let s = Arc::new(SocketShared::new(node, local, index));
            created = Some(s.clone());
            s
        })?;
        let inner = created.expect("bound");
        *t = Arc::new(table);
        hs.generation.fetch_add(1, Ordering::Release);
        drop(t);
        {
            let mut g = self
                .shared
                .sockets
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            g.0.push(inner.clone());
            // A stop that ran before this socket was listed did not see it.
            if self.shared.stop.load(Ordering::SeqCst) {
                inner.network_stopped();
            }
        }
        Ok(UdpSocket {
            inner,
            net: self.shared.clone(),
        })
    }

    fn control_one(
        &self,
        d: DirId,
        make: impl FnOnce(mpsc::Sender<()>) -> Control,
    ) -> io::Result<()> {
        if d >= self.shared.owner.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no such direction",
            ));
        }
        if self.shared.stop.load(Ordering::SeqCst) {
            return Err(stopped());
        }
        let (tx, rx) = mpsc::channel();
        self.shared.inboxes[self.shared.owner[d]].push_control(make(tx));
        rx.recv_timeout(Duration::from_secs(10))
            .map_err(|_| self.shared.worker_error())
    }

    /// Replaces the parameters of direction `d` (see `docs/design.md`,
    /// runtime changes): transmissions that start from now on use them.
    /// Returns when the owning worker has applied them.
    pub fn set_params(&self, d: DirId, params: LinkParams) -> io::Result<()> {
        params
            .validate()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        self.control_one(d, |done| Control::SetParams {
            dir: d,
            params: Box::new(params),
            done,
        })
    }

    /// Takes direction `d` down or brings it up now (see `docs/design.md`,
    /// link state). Returns when the owning worker has applied it.
    pub fn set_up(&self, d: DirId, up: bool) -> io::Result<()> {
        self.control_one(d, |done| Control::SetUp { dir: d, up, done })
    }

    /// Starts capturing packets at `points` into `sink`; the sink runs on a
    /// writer thread fed through a buffer of `buffer` packets (0: default,
    /// 65536). Packets that find the buffer full are counted as dropped,
    /// never waited for. One capture at a time.
    pub fn start_capture(
        &self,
        points: &[CapturePoint],
        sink: Box<dyn CaptureSink>,
        buffer: usize,
    ) -> io::Result<CaptureHandle> {
        let sh = &self.shared;
        let topo = &sh.topo;
        let nd = topo.direction_count();
        {
            let mut c = sh.capturing.lock().expect("capturing");
            if *c {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "a capture is already running",
                ));
            }
            *c = true;
        }
        let mut mask = vec![false; nd + topo.nodes.len()];
        let mut names = Vec::with_capacity(mask.len());
        for d in 0..nd {
            names.push(topo.dir_name(d));
        }
        for n in &topo.nodes {
            names.push(n.name.clone());
        }
        for p in points {
            let id = p.id(nd);
            if id >= mask.len() {
                *sh.capturing.lock().expect("capturing") = false;
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "no such capture point",
                ));
            }
            mask[id] = true;
        }
        let buffer = if buffer == 0 {
            DEFAULT_CAPTURE_BUFFER
        } else {
            buffer
        };
        let started = CaptureHandle::start(sh.clone(), mask, names, sink, buffer);
        let (handle, tx) = match started {
            Ok(x) => x,
            Err(e) => {
                *sh.capturing.lock().expect("capturing") = false;
                return Err(e);
            }
        };
        sh.broadcast(&|done| Control::Capture {
            tx: Some(tx.clone()),
            done,
        })?;
        drop(tx);
        Ok(handle)
    }

    /// Samples the given directions (all if empty) every `interval`
    /// (design section 13, time series); collect with
    /// [`take_samples`](Self::take_samples). Replaces an earlier sampling.
    pub fn start_sampling(&self, interval: Duration, dirs: &[DirId]) -> io::Result<()> {
        let sh = &self.shared;
        let nd = sh.topo.direction_count();
        let interval = u64::try_from(interval.as_nanos()).unwrap_or(u64::MAX);
        if interval == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "sampling interval must be positive",
            ));
        }
        let mut mask = vec![dirs.is_empty(); nd];
        for &d in dirs {
            if d >= nd {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "no such direction",
                ));
            }
            mask[d] = true;
        }
        let spec = SamplingSpec {
            interval,
            start: sh.clock.now(),
            dirs: Arc::new(mask),
        };
        sh.broadcast(&|done| Control::Sampling {
            spec: Some(spec.clone()),
            done,
        })
    }

    /// Stops sampling (samples already taken stay available).
    pub fn stop_sampling(&self) -> io::Result<()> {
        self.shared
            .broadcast(&|done| Control::Sampling { spec: None, done })
    }

    /// Samples taken so far, ordered by time and direction (removed from
    /// the network).
    pub fn take_samples(&self) -> Vec<Sample> {
        let mut v = std::mem::take(&mut *self.shared.samples.lock().expect("samples"));
        v.sort_by_key(|(d, s)| (s.time, *d));
        v.into_iter().map(|(_, s)| s).collect()
    }

    /// Starts counting packets per flow (5-tuple) on every worker, keeping
    /// at most `limit` flows individually per worker (`None` stops and
    /// discards the tables). See `docs/design.md`, section 13.
    pub fn set_flow_accounting(&self, limit: Option<usize>) -> io::Result<()> {
        self.shared
            .broadcast(&|done| Control::Flows { limit, done })
    }

    /// Per-flow counters merged over the workers (empty if accounting is
    /// off). `limit` bounds the merged table.
    pub fn flows(&self, limit: usize) -> FlowTable {
        let mut t = FlowTable::new(limit);
        for r in self.reports(false, true) {
            if let Some(f) = &r.flows {
                t.merge(f);
            }
        }
        t
    }

    /// Checks a snapshot of this network against `thresholds` (design
    /// section 13, validity).
    pub fn validity(&self, snapshot: &Snapshot, thresholds: &ValidityThresholds) -> Validity {
        Validity::check(snapshot, self.failure(), thresholds)
    }

    /// Direction by `"from->to"` or `"<link>:a->b"` name.
    pub fn direction_by_name(&self, name: &str) -> Option<DirId> {
        self.shared.topo.find_direction(name)
    }

    /// Copy of all counters. Each worker contributes its own consistent
    /// view; views of different workers are taken at slightly different
    /// times.
    pub fn snapshot(&self) -> Snapshot {
        self.snapshot_with(true)
    }

    fn reports(&self, histograms: bool, flows: bool) -> Vec<WorkerReport> {
        let sh = &self.shared;
        let mut reports = Vec::new();
        if sh.stop.load(Ordering::SeqCst) {
            return reports;
        }
        let (tx, rx) = mpsc::channel();
        for inbox in &sh.inboxes {
            inbox.push_control(Control::Report {
                reply: tx.clone(),
                histograms,
                flows,
            });
        }
        drop(tx);
        // Ends when every live worker has answered (a failed worker's
        // request is dropped, which closes its end of the channel).
        while let Ok(r) = rx.recv_timeout(Duration::from_secs(10)) {
            reports.push(r);
        }
        reports
    }

    fn snapshot_with(&self, histograms: bool) -> Snapshot {
        if let Some(s) = &*self.last.lock().unwrap_or_else(|e| e.into_inner()) {
            return s.clone();
        }
        let reports = self.reports(histograms, false);
        assemble(&self.shared, reports)
    }

    /// Stops the workers and returns the final counters.
    pub fn shutdown(self) -> Snapshot {
        self.stop()
    }

    /// Stops the network through a shared reference: takes the final
    /// snapshot, stops and joins the workers, and wakes every receiver
    /// (receives then return the datagrams already queued, then fail with
    /// `NotConnected` "network is stopped", like sends). Idempotent: later
    /// calls, and [`snapshot`](Self::snapshot), return the same final
    /// snapshot.
    pub fn stop(&self) -> Snapshot {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = &*last {
            return s.clone();
        }
        let snap = assemble(&self.shared, self.reports(true, false));
        self.stop_and_join();
        *last = Some(snap.clone());
        snap
    }

    /// True once the network has been stopped.
    pub fn is_stopped(&self) -> bool {
        self.shared.stop.load(Ordering::SeqCst)
    }

    fn stop_and_join(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        for inbox in &self.shared.inboxes {
            inbox.wake_always();
        }
        let threads = std::mem::take(&mut *self.threads.lock().unwrap_or_else(|e| e.into_inner()));
        for t in threads {
            let _ = t.join();
        }
        // Receivers blocked on a socket return once its queue is empty.
        let open = self
            .shared
            .sockets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .clone();
        for s in open {
            s.network_stopped();
        }
    }

    /// True when no packet is waiting or in propagation anywhere and no
    /// inbox holds packets. Checked twice, 2 ms apart, with unchanged
    /// counters, so that a packet in a hand-off between two workers is not
    /// missed.
    pub fn is_idle(&self) -> bool {
        let quiet = |s: &Snapshot| {
            self.shared.inboxes.iter().all(|i| i.len() == 0)
                && s.links
                    .iter()
                    .flat_map(|l| l.directions.iter())
                    .all(|d| d.stats.queue_packets == 0 && d.stats.in_flight_packets == 0)
        };
        let total = |s: &Snapshot| -> u64 {
            s.links
                .iter()
                .flat_map(|l| l.directions.iter())
                .map(|d| d.stats.offered_packets + d.stats.delivered_packets)
                .sum()
        };
        let a = self.snapshot_with(false);
        if !quiet(&a) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
        let b = self.snapshot_with(false);
        quiet(&b) && total(&a) == total(&b)
    }

    /// Waits until [`is_idle`](Self::is_idle) holds or `timeout` passes;
    /// returns whether it became idle.
    pub fn wait_idle(&self, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if self.is_idle() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn assemble(sh: &Shared, reports: Vec<WorkerReport>) -> Snapshot {
    let topo = &sh.topo;
    let mut dirs: Vec<DirectionStats> = vec![DirectionStats::default(); topo.direction_count()];
    let mut nodes: Vec<NodeStats> = vec![NodeStats::default(); topo.nodes.len()];
    let mut time = 0;
    for r in reports {
        time = time.max(r.time);
        for (d, s) in r.dirs {
            dirs[d] = s;
        }
        for (n, s) in r.nodes.iter().enumerate() {
            nodes[n].merge(s);
        }
    }
    for (n, o) in sh.originated.iter().enumerate() {
        nodes[n].originated += o.load(Ordering::Relaxed);
        let l = &sh.local[n];
        nodes[n].delivered += l.delivered.load(Ordering::Relaxed);
        nodes[n]
            .drops
            .add_n(DropReason::NoSocket, l.no_socket.load(Ordering::Relaxed));
        nodes[n].drops.add_n(
            DropReason::RxBufferFull,
            l.rx_buffer_full.load(Ordering::Relaxed),
        );
    }
    let g = sh.sockets.lock().unwrap_or_else(|e| e.into_inner());
    let (sockets, closed) = &*g;
    let mut dirs = dirs.into_iter();
    Snapshot {
        time: time.max(sh.clock.now()),
        links: topo
            .links
            .iter()
            .enumerate()
            .map(|(l, link)| LinkSnapshot {
                name: link.name.clone(),
                directions: (0..2)
                    .map(|s| DirectionSnapshot {
                        name: topo.dir_name(2 * l + s),
                        stats: dirs.next().expect("direction"),
                    })
                    .collect(),
            })
            .collect(),
        nodes: topo
            .nodes
            .iter()
            .zip(nodes)
            .zip(closed)
            .map(|((n, stats), closed)| NodeSnapshot {
                name: n.name.clone(),
                kind: n.kind.name(),
                stats,
                closed_sockets: closed.clone(),
            })
            .collect(),
        sockets: sockets
            .iter()
            .map(|s| SocketSnapshot {
                host: topo.nodes[s.host].name.clone(),
                local_addr: s.local.to_string(),
                stats: s.stats(),
            })
            .collect(),
    }
}

/// Total `overload` drops in a snapshot (sockets, closed sockets and
/// nodes): non-zero means the simulator could not keep up and the run is
/// not a valid model run.
pub fn overload_drops(s: &Snapshot) -> u64 {
    s.sockets
        .iter()
        .map(|x| x.stats.drops.get(DropReason::Overload))
        .sum::<u64>()
        + s.nodes
            .iter()
            .map(|x| {
                x.stats.drops.get(DropReason::Overload)
                    + x.closed_sockets.drops.get(DropReason::Overload)
            })
            .sum::<u64>()
}
