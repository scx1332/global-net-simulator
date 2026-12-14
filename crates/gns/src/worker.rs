//! A worker thread: owns a set of link directions, admits handed-off
//! packets at their logical times, applies scheduled changes, releases due
//! packets, forwards them and delivers them to sockets (design section 11).

use crate::clock::{Waiter, set_timer_slack};
use crate::inbox::{Control, Hand, WorkerReport};
use crate::network::Shared;
use crate::observe::{CaptureTx, SamplingSpec};
use crate::socket::{RxDatagram, SocketShared};
use gns_core::capture::CaptureDirection;
use gns_core::link::{Dropped, LinkDirection, Released};
use gns_core::node::{SocketTable, Verdict, forward};
use gns_core::observe::{FlowKey, FlowTable, Sampler};
use gns_core::stats::{DirectionStats, DropReason, NodeStats};
use gns_core::timeline::{Action, Change};
use gns_core::{NodeKind, Packet, Protocol, Topology};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

const NONE: u64 = u64::MAX;
/// Longest park when nothing is scheduled (the stop flag is checked after).
const IDLE_PARK: Duration = Duration::from_millis(50);

struct Slot {
    dir: usize,
    link: LinkDirection,
    /// Cached `link.next_wakeup()`; the heap holds an entry with this time.
    wake: u64,
}

type Table = Arc<SocketTable<Arc<SocketShared>>>;

struct Sampling {
    spec: SamplingSpec,
    sampler: Sampler,
    next: u64,
}

pub(crate) struct Worker {
    id: usize,
    sh: Arc<Shared>,
    topo: Arc<Topology>,
    slots: Vec<Slot>,
    slot_of: Vec<u32>,
    /// Wake-up times of the slots, with lazy deletion: an entry is valid
    /// only if it equals the slot's `wake`.
    heap: BinaryHeap<Reverse<(u64, u32)>>,
    changes: Vec<Change>,
    next_change: usize,
    incoming: Vec<Hand>,
    /// (time, index) of the incoming packets, sorted when a batch is not
    /// in time order.
    order: Vec<(u64, u32)>,
    /// Takes the place of a packet moved out of `incoming` by index.
    placeholder: Packet,
    control: Vec<Control>,
    released: Vec<Released>,
    outgoing: Vec<Vec<Hand>>,
    deliveries: Vec<(Arc<SocketShared>, Vec<RxDatagram>)>,
    /// Position in `deliveries` by socket index.
    delivery_of: HashMap<u64, usize, BuildHasherDefault<IndexHasher>>,
    /// Per-datagram delivery outcomes (flow accounting only).
    marks: Vec<Option<DropReason>>,
    node_stats: Vec<NodeStats>,
    tables: Vec<Option<(u64, Table)>>,
    is_host: Vec<bool>,
    flows: Option<FlowTable>,
    drops: Vec<Dropped>,
    capture: Option<CaptureTx>,
    sampling: Option<Sampling>,
    waiter: Waiter,
    /// Time of the last packet or change handled (for lingering).
    last_activity: u64,
}

impl Worker {
    pub fn new(id: usize, sh: Arc<Shared>) -> Worker {
        let topo = sh.topo.clone();
        let mut slot_of = vec![u32::MAX; topo.direction_count()];
        let mut slots = Vec::new();
        for (d, slot) in slot_of.iter_mut().enumerate() {
            if sh.owner[d] == id {
                *slot = slots.len() as u32;
                slots.push(Slot {
                    dir: d,
                    link: LinkDirection::new(topo.dir_params(d).clone(), topo.dir_seed(d)),
                    wake: NONE,
                });
            }
        }
        let changes = topo.timeline.filter(|d| sh.owner[d] == id);
        let c = &sh.config;
        Worker {
            id,
            outgoing: (0..sh.inboxes.len()).map(|_| Vec::new()).collect(),
            node_stats: vec![NodeStats::default(); topo.nodes.len()],
            tables: vec![None; topo.nodes.len()],
            is_host: topo
                .nodes
                .iter()
                .map(|n| n.kind == NodeKind::Host)
                .collect(),
            slots,
            slot_of,
            heap: BinaryHeap::new(),
            changes,
            next_change: 0,
            incoming: Vec::new(),
            order: Vec::new(),
            placeholder: Packet::udp(
                ([0, 0, 0, 0], 0).into(),
                ([0, 0, 0, 0], 0).into(),
                bytes::Bytes::new(),
                &gns_core::packet::HeaderSizes::default(),
                0,
            ),
            control: Vec::new(),
            released: Vec::new(),
            deliveries: Vec::new(),
            delivery_of: HashMap::default(),
            marks: Vec::new(),
            flows: None,
            drops: Vec::new(),
            capture: None,
            sampling: None,
            waiter: Waiter::new(c.spin, c.max_nap, c.adaptive_spin),
            last_activity: 0,
            topo,
            sh,
        }
    }

    pub fn run(mut self) {
        if let Some(s) = self.sh.config.timer_slack {
            set_timer_slack(s);
        }
        let sh = self.sh.clone();
        let inbox = &sh.inboxes[self.id];
        let linger = sh.config.linger;
        while !sh.stop.load(Ordering::Relaxed) {
            if inbox.has_pending() {
                inbox.take(&mut self.incoming, &mut self.control);
            }
            // One clock reading per iteration. Admissions are ordered with
            // the scheduled changes by their logical times; then the
            // changes due by `now` are applied and everything due is
            // released (a change at `T` applies to transmissions starting
            // at or after `T`, so releasing after it is exact).
            let now = sh.clock.now();
            self.admit(now);
            self.apply_due_changes(now);
            self.release_due(now);
            self.sample_due(now);
            self.flush();
            // Control messages are answered here, where no packet is held
            // outside the link directions (`incoming` admitted, batches
            // flushed), so that reports are consistent.
            if !self.control.is_empty() {
                self.handle_control();
            }
            if inbox.has_pending() {
                continue;
            }
            let next = self.next_deadline();
            let stop = || inbox.has_pending() || sh.stop.load(Ordering::Relaxed);
            if next == NONE {
                let idle_for = sh.clock.now().saturating_sub(self.last_activity);
                let lingering = Duration::from_nanos(idle_for) < linger;
                if lingering {
                    let left = linger - Duration::from_nanos(idle_for);
                    self.waiter
                        .linger(&sh.clock, left, stop, |d| inbox.park(d, &sh.stop));
                } else {
                    inbox.park(IDLE_PARK, &sh.stop);
                }
            } else {
                self.waiter
                    .wait_until(&sh.clock, next, stop, |d| inbox.park(d, &sh.stop));
            }
        }
    }

    /// Earliest of the next link wake-up, scheduled change and sample.
    fn next_deadline(&mut self) -> u64 {
        let mut next = self.peek_wake();
        if let Some(c) = self.changes.get(self.next_change) {
            next = next.min(c.time);
        }
        if let Some(s) = &self.sampling {
            next = next.min(s.next);
        }
        next
    }

    /// Earliest valid heap entry (stale entries are discarded).
    fn peek_wake(&mut self) -> u64 {
        while let Some(&Reverse((t, s))) = self.heap.peek() {
            if self.slots[s as usize].wake == t {
                return t;
            }
            self.heap.pop();
        }
        NONE
    }

    /// Recomputes a slot's wake-up time and schedules it.
    fn reschedule(&mut self, s: usize) {
        let w = self.slots[s].link.next_wakeup().unwrap_or(NONE);
        if w != self.slots[s].wake {
            self.slots[s].wake = w;
            if w != NONE {
                self.heap.push(Reverse((w, s as u32)));
            }
        }
        // Stale entries are discarded lazily; rebuild if they pile up.
        if self.heap.len() > 4 * self.slots.len() + 1024 {
            self.heap = self
                .slots
                .iter()
                .enumerate()
                .filter(|(_, x)| x.wake != NONE)
                .map(|(i, x)| Reverse((x.wake, i as u32)))
                .collect();
        }
    }

    fn handle_control(&mut self) {
        for c in std::mem::take(&mut self.control) {
            match c {
                Control::SetParams { dir, params, done } => {
                    let s = self.slot_of[dir] as usize;
                    let now = self.sh.clock.now();
                    self.slots[s].link.set_params(now, *params);
                    self.after_change(s);
                    let _ = done.send(());
                }
                Control::SetUp { dir, up, done } => {
                    let s = self.slot_of[dir] as usize;
                    let now = self.sh.clock.now();
                    self.slots[s].link.set_up(now, up);
                    self.after_change(s);
                    let _ = done.send(());
                }
                Control::Report {
                    reply,
                    histograms,
                    flows,
                } => {
                    let copy = |s: &mut Slot| -> DirectionStats {
                        if histograms {
                            return s.link.stats().clone();
                        }
                        let st = s.link.stats_mut();
                        let h = (
                            std::mem::take(&mut st.delay),
                            std::mem::take(&mut st.release_error),
                            std::mem::take(&mut st.admission_lag),
                        );
                        let c = st.clone();
                        (st.delay, st.release_error, st.admission_lag) = h;
                        c
                    };
                    let _ = reply.send(WorkerReport {
                        dirs: self.slots.iter_mut().map(|s| (s.dir, copy(s))).collect(),
                        nodes: self.node_stats.clone(),
                        time: self.sh.clock.now(),
                        flows: if flows { self.flows.clone() } else { None },
                    });
                }
                Control::Flows { limit, done } => {
                    self.flows = limit.map(FlowTable::new);
                    for s in &mut self.slots {
                        s.link.set_record_drops(limit.is_some());
                    }
                    let _ = done.send(());
                }
                Control::Capture { tx, done } => {
                    self.capture = tx;
                    let _ = done.send(());
                }
                Control::Sampling { spec, done } => {
                    self.sampling = spec.map(|spec| {
                        for s in &mut self.slots {
                            if spec.dirs[s.dir] {
                                s.link.take_peaks();
                            }
                        }
                        let mut sampler = Sampler::starting_at(spec.interval, spec.start);
                        for s in &self.slots {
                            if spec.dirs[s.dir] {
                                sampler.baseline(s.dir, &s.link);
                            }
                        }
                        Sampling {
                            sampler,
                            next: spec.start + spec.interval,
                            spec,
                        }
                    });
                    let _ = done.send(());
                }
            }
        }
    }

    fn after_change(&mut self, s: usize) {
        self.collect_drops(s);
        self.reschedule(s);
        self.last_activity = self.sh.clock.now();
    }

    fn apply_change(&mut self, i: usize) {
        let c = &self.changes[i];
        let s = self.slot_of[c.dir] as usize;
        let link = &mut self.slots[s].link;
        match &c.action {
            Action::Set(o) => {
                let mut p = link.params().clone();
                o.apply_to(&mut p, &|| Err("unresolved geo delay".into()))
                    .expect("timeline validated");
                link.set_params(c.time, p);
            }
            Action::Down => {
                link.set_up(c.time, false);
            }
            Action::Up => {
                link.set_up(c.time, true);
            }
        }
        self.after_change(s);
    }

    /// Offers handed-off packets at their logical times, interleaved with
    /// the scheduled changes (a change at `T` applies before admissions at
    /// `T`).
    fn admit(&mut self, now: u64) {
        let mut incoming = std::mem::take(&mut self.incoming);
        if incoming.is_empty() {
            self.incoming = incoming;
            return;
        }
        self.last_activity = now;
        if incoming.is_sorted_by_key(|h| h.at) {
            for h in incoming.drain(..) {
                self.admit_one(h);
            }
        } else {
            // Batches from several producers interleave. Admit in time
            // order, sorting (time, index) pairs rather than the packets,
            // which are large: each packet is then moved out once.
            let mut order = std::mem::take(&mut self.order);
            order.clear();
            order.extend(incoming.iter().enumerate().map(|(i, h)| (h.at, i as u32)));
            order.sort_unstable();
            for &(_, i) in &order {
                let empty = Hand {
                    dir: 0,
                    at: 0,
                    packet: self.placeholder.clone(),
                };
                let h = std::mem::replace(&mut incoming[i as usize], empty);
                self.admit_one(h);
            }
            incoming.clear();
            self.order = order;
        }
        self.incoming = incoming;
    }

    fn admit_one(&mut self, h: Hand) {
        while let Some(c) = self.changes.get(self.next_change)
            && c.time <= h.at
        {
            self.apply_change(self.next_change);
            self.next_change += 1;
        }
        let dir = h.dir as usize;
        let from = self.topo.dir_from(dir);
        if self.is_host[from] {
            // Hosts do not forward: this is the packet's first link.
            if let Some(f) = &mut self.flows {
                f.sent(&h.packet);
            }
            self.capture_host(from, h.at, &h.packet, CaptureDirection::Outbound);
        }
        self.offer_local(dir, h.at, h.packet);
    }

    /// Applies the scheduled changes due by `now`.
    fn apply_due_changes(&mut self, now: u64) {
        while let Some(c) = self.changes.get(self.next_change)
            && c.time <= now
        {
            self.apply_change(self.next_change);
            self.next_change += 1;
        }
    }

    fn offer_local(&mut self, dir: usize, at: u64, packet: Packet) {
        let s = self.slot_of[dir] as usize;
        self.slots[s].link.offer(at, packet);
        self.collect_drops(s);
        self.reschedule(s);
    }

    fn collect_drops(&mut self, s: usize) {
        if let Some(f) = &mut self.flows {
            self.slots[s].link.take_drops(&mut self.drops);
            for x in self.drops.drain(..) {
                f.dropped(&x.packet, x.reason);
            }
        }
    }

    fn capture_host(&self, node: usize, time: u64, p: &Packet, dir: CaptureDirection) {
        if let Some(c) = &self.capture {
            let point = self.slot_of.len() + node;
            if c.points[point] {
                c.send(point, time, dir, p);
            }
        }
    }

    /// Polls every direction whose wake-up time has come.
    fn release_due(&mut self, now: u64) {
        let mut released = std::mem::take(&mut self.released);
        while let Some(&Reverse((t, s))) = self.heap.peek() {
            if t > now {
                break;
            }
            self.heap.pop();
            let s = s as usize;
            if self.slots[s].wake != t {
                continue; // stale
            }
            self.slots[s].wake = NONE;
            let dir = self.slots[s].dir;
            self.slots[s].link.poll(now, &mut released);
            {
                let stats = self.slots[s].link.stats_mut();
                for r in &released {
                    stats.release_error.record(now - r.arrival);
                }
            }
            self.collect_drops(s);
            self.reschedule(s);
            if !released.is_empty() {
                self.last_activity = now;
            }
            for r in released.drain(..) {
                if let Some(c) = &self.capture
                    && c.points[dir]
                {
                    c.send(dir, r.arrival, CaptureDirection::Release, &r.packet);
                }
                self.arrive(dir, r.arrival, r.packet);
            }
        }
        self.released = released;
    }

    fn sample_due(&mut self, now: u64) {
        let Some(smp) = &mut self.sampling else {
            return;
        };
        if smp.next > now {
            return;
        }
        // Late by more than one interval: one sample covers the whole gap.
        let k = (now - smp.spec.start) / smp.spec.interval;
        let t = smp.spec.start + k * smp.spec.interval;
        let mut out = Vec::new();
        for s in &mut self.slots {
            if smp.spec.dirs[s.dir] {
                s.link.advance_to(now);
                let name = self.topo.dir_name(s.dir);
                out.push((s.dir, smp.sampler.sample(t, s.dir, &name, &mut s.link)));
            }
        }
        smp.next = t + smp.spec.interval;
        for s in 0..self.slots.len() {
            if smp_dirs(&self.sampling, self.slots[s].dir) {
                self.reschedule(s);
            }
        }
        self.sh.push_samples(out);
    }

    fn table(&mut self, node: usize) -> Table {
        let hs = &self.sh.hosts[node];
        let gen_now = hs.generation();
        match &self.tables[node] {
            Some((g, t)) if *g == gen_now => t.clone(),
            _ => {
                let t = hs.table();
                self.tables[node] = Some((gen_now, t.clone()));
                t
            }
        }
    }

    fn arrive(&mut self, d: usize, at: u64, mut packet: Packet) {
        let node = self.topo.dir_to(d);
        self.node_stats[node].received += 1;
        if self.is_host[node] {
            self.capture_host(node, at, &packet, CaptureDirection::Inbound);
        }
        match forward(&self.topo, node, &mut packet) {
            Verdict::Forward(next) => {
                let w = self.sh.owner[next];
                if w == self.id {
                    self.node_stats[node].forwarded += 1;
                    self.offer_local(next, at, packet);
                } else {
                    // Counted as forwarded when the hand-off succeeds.
                    self.outgoing[w].push(Hand {
                        dir: next as u32,
                        at,
                        packet,
                    });
                }
            }
            Verdict::Deliver => {
                let table = self.table(node);
                match table.lookup(packet.dst) {
                    None => {
                        self.node_stats[node].drops.add(DropReason::NoSocket);
                        if let Some(f) = &mut self.flows {
                            f.dropped(&packet, DropReason::NoSocket);
                        }
                    }
                    Some(s) => {
                        let d = RxDatagram {
                            src: packet.src,
                            dst: packet.dst,
                            ecn: packet.ecn,
                            arrival: at,
                            sent_at: packet.sent_at,
                            payload: packet.payload,
                        };
                        // Consecutive packets usually go to the same socket.
                        if let Some((x, v)) = self.deliveries.last_mut()
                            && x.index == s.index
                        {
                            v.push(d);
                        } else {
                            match self.delivery_of.get(&s.index) {
                                Some(&i) => self.deliveries[i].1.push(d),
                                None => {
                                    self.delivery_of.insert(s.index, self.deliveries.len());
                                    self.deliveries.push((s.clone(), vec![d]));
                                }
                            }
                        }
                    }
                }
            }
            Verdict::Drop(r) => {
                self.node_stats[node].drops.add(r);
                if let Some(f) = &mut self.flows {
                    f.dropped(&packet, r);
                }
            }
        }
    }

    /// Hands batches to other workers and delivers to sockets: one lock and
    /// at most one wake-up per destination.
    fn flush(&mut self) {
        for w in 0..self.outgoing.len() {
            if self.outgoing[w].is_empty() {
                continue;
            }
            for h in &self.outgoing[w] {
                self.node_stats[self.topo.dir_from(h.dir as usize)].forwarded += 1;
            }
            let mut batch = std::mem::take(&mut self.outgoing[w]);
            self.sh.inboxes[w].push_batch(&mut batch);
            for h in batch.drain(..) {
                let node = self.topo.dir_from(h.dir as usize);
                self.node_stats[node].forwarded -= 1;
                self.node_stats[node].drops.add(DropReason::Overload);
                if let Some(f) = &mut self.flows {
                    f.dropped(&h.packet, DropReason::Overload);
                }
            }
            self.outgoing[w] = batch;
        }
        if !self.delivery_of.is_empty() {
            self.delivery_of.clear();
        }
        let mut marks = std::mem::take(&mut self.marks);
        for (sock, mut batch) in self.deliveries.drain(..) {
            let n = batch.len() as u64;
            let info: Vec<(FlowKey, u64, u64)> = if self.flows.is_some() {
                batch
                    .iter()
                    .map(|d| {
                        let k = FlowKey {
                            src: d.src,
                            dst: d.dst,
                            protocol: Protocol::Udp,
                        };
                        (
                            k,
                            d.payload.len() as u64,
                            d.arrival.saturating_sub(d.sent_at),
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            };
            marks.clear();
            let out = sock.deliver_batch(&mut batch, self.flows.is_some().then_some(&mut marks));
            let st = &mut self.node_stats[sock.host];
            st.delivered += n - out.rx_buffer_full - out.closed;
            st.drops.add_n(DropReason::RxBufferFull, out.rx_buffer_full);
            st.drops.add_n(DropReason::NoSocket, out.closed);
            if let Some(f) = &mut self.flows {
                for ((k, bytes, delay), m) in info.into_iter().zip(&marks) {
                    match m {
                        None => f.record_delivery(k, bytes, delay),
                        Some(r) => f.record_drop(k, *r),
                    }
                }
            }
        }
        self.marks = marks;
    }
}

fn smp_dirs(s: &Option<Sampling>, dir: usize) -> bool {
    s.as_ref().is_some_and(|s| s.spec.dirs[dir])
}

/// Hasher for socket indices (small distinct integers): a multiplication
/// spreads them over the table; no protection against chosen keys is needed.
#[derive(Default)]
struct IndexHasher(u64);

impl Hasher for IndexHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
        }
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = v.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}
