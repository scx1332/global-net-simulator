//! The real-time network: configuration, shared state, the send path,
//! snapshots and parameter changes (design section 11).

use crate::clock::Clock;
use crate::inbox::{Control, Hand, Inbox, WorkerReport};
use crate::socket::{RxDatagram, SocketShared, UdpSocket};
use crate::worker::Worker;
use bytes::Bytes;
use gns_core::node::SocketTable;
use gns_core::stats::{
    DirectionSnapshot, DirectionStats, DropReason, LinkSnapshot, NodeSnapshot, NodeStats,
    SocketSnapshot,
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
    /// Number of worker threads (at least 1).
    pub workers: usize,
    /// Spin budget: a worker sleeps until `due - spin`, then spins.
    pub spin: Duration,
    /// Timer slack requested for worker threads (Linux). `None` keeps the
    /// operating system default (50 us for normal threads).
    pub timer_slack: Option<Duration>,
    /// Capacity of each worker's inbox, packets.
    pub inbox_capacity: usize,
    /// Worker of each link (index = link). `None`: round-robin by link.
    pub link_workers: Option<Vec<usize>>,
}

impl Default for RtConfig {
    fn default() -> Self {
        RtConfig {
            workers: 2,
            spin: Duration::from_micros(50),
            timer_slack: Some(Duration::from_nanos(1)),
            inbox_capacity: 1 << 18,
            link_workers: None,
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
    sockets: Mutex<Vec<Arc<SocketShared>>>,
    next_socket: AtomicU64,
}

impl Shared {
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
            let n = payloads.count() as u64;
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
            let out = s.deliver_batch(&mut one);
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
    }
}

/// A running real-time network.
///
/// Dropping it stops and joins the worker threads.
#[derive(Debug)]
pub struct Network {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

impl Network {
    /// Starts the worker threads.
    pub fn start(topo: impl Into<Arc<Topology>>, config: RtConfig) -> io::Result<Network> {
        let topo: Arc<Topology> = topo.into();
        let workers = config.workers.max(1);
        let links = topo.links.len();
        let link_worker: Vec<usize> = match &config.link_workers {
            Some(v) => {
                if v.len() != links || v.iter().any(|&w| w >= workers) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "link_workers must give a worker below `workers` for every link",
                    ));
                }
                v.clone()
            }
            None => (0..links).map(|l| l % workers).collect(),
        };
        let owner: Vec<usize> = (0..2 * links).map(|d| link_worker[d / 2]).collect();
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
            sockets: Mutex::new(Vec::new()),
            next_socket: AtomicU64::new(0),
            config: RtConfig { workers, ..config },
            topo,
        });
        let mut threads = Vec::with_capacity(workers);
        for w in 0..workers {
            let sh = shared.clone();
            let t = std::thread::Builder::new()
                .name(format!("gns-worker-{w}"))
                .spawn(move || Worker::new(w, sh).run())?;
            shared.inboxes[w].set_thread(t.thread().clone());
            threads.push(t);
        }
        Ok(Network { shared, threads })
    }

    /// The topology.
    pub fn topology(&self) -> &Topology {
        &self.shared.topo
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
        self.shared
            .sockets
            .lock()
            .expect("sockets")
            .push(inner.clone());
        Ok(UdpSocket {
            inner,
            net: self.shared.clone(),
        })
    }

    /// Replaces the parameters of direction `d` (see `docs/design.md`,
    /// runtime changes). Returns when the owning worker has applied them.
    pub fn set_params(&self, d: DirId, params: LinkParams) -> io::Result<()> {
        if d >= self.shared.owner.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no such direction",
            ));
        }
        params
            .validate()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let (tx, rx) = mpsc::channel();
        self.shared.inboxes[self.shared.owner[d]].push_control(Control::SetParams {
            dir: d,
            params: Box::new(params),
            done: tx,
        });
        rx.recv_timeout(Duration::from_secs(10))
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "worker did not answer"))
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

    fn snapshot_with(&self, histograms: bool) -> Snapshot {
        let sh = &self.shared;
        let mut reports = Vec::new();
        if !sh.stop.load(Ordering::SeqCst) {
            let (tx, rx) = mpsc::channel();
            for inbox in &sh.inboxes {
                inbox.push_control(Control::Report {
                    reply: tx.clone(),
                    histograms,
                });
            }
            drop(tx);
            for _ in 0..sh.inboxes.len() {
                match rx.recv_timeout(Duration::from_secs(10)) {
                    Ok(r) => reports.push(r),
                    Err(_) => break,
                }
            }
        }
        assemble(sh, reports)
    }

    /// Stops the workers and returns the final counters.
    pub fn shutdown(mut self) -> Snapshot {
        let snap = self.snapshot();
        self.stop_and_join();
        snap
    }

    fn stop_and_join(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        for inbox in &self.shared.inboxes {
            inbox.wake_always();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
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
    let sockets = sh.sockets.lock().expect("sockets");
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
            .map(|(n, stats)| NodeSnapshot {
                name: n.name.clone(),
                kind: n.kind.name(),
                stats,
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

/// Total `overload` drops in a snapshot (sockets and nodes): non-zero means
/// the simulator could not keep up and the run is not a valid model run.
pub fn overload_drops(s: &Snapshot) -> u64 {
    s.sockets
        .iter()
        .map(|x| x.stats.drops.get(DropReason::Overload))
        .sum::<u64>()
        + s.nodes
            .iter()
            .map(|x| x.stats.drops.get(DropReason::Overload))
            .sum::<u64>()
}
