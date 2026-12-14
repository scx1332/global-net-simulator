//! A worker thread: owns a set of link directions, admits handed-off
//! packets at their logical times, releases due packets, forwards them and
//! delivers them to sockets (design section 11).

use crate::clock::{set_timer_slack, wait_until};
use crate::inbox::{Control, Hand, WorkerReport};
use crate::network::Shared;
use crate::socket::{RxDatagram, SocketShared};
use gns_core::link::{LinkDirection, Released};
use gns_core::node::{SocketTable, Verdict, forward};
use gns_core::stats::{DirectionStats, DropReason, NodeStats};
use gns_core::{Packet, Topology};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

const NONE: u64 = u64::MAX;
/// Longest park when nothing is scheduled (the stop flag is checked after).
const IDLE_PARK: Duration = Duration::from_millis(50);

struct Slot {
    dir: usize,
    link: LinkDirection,
    /// Cached `link.next_wakeup()`.
    wake: u64,
}

type Table = Arc<SocketTable<Arc<SocketShared>>>;

pub(crate) struct Worker {
    id: usize,
    sh: Arc<Shared>,
    topo: Arc<Topology>,
    slots: Vec<Slot>,
    slot_of: Vec<u32>,
    incoming: Vec<Hand>,
    control: Vec<Control>,
    released: Vec<Released>,
    outgoing: Vec<Vec<Hand>>,
    deliveries: Vec<(Arc<SocketShared>, Vec<RxDatagram>)>,
    node_stats: Vec<NodeStats>,
    tables: Vec<Option<(u64, Table)>>,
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
        Worker {
            id,
            outgoing: (0..sh.inboxes.len()).map(|_| Vec::new()).collect(),
            node_stats: vec![NodeStats::default(); topo.nodes.len()],
            tables: vec![None; topo.nodes.len()],
            slots,
            slot_of,
            incoming: Vec::new(),
            control: Vec::new(),
            released: Vec::new(),
            deliveries: Vec::new(),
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
        let spin = sh.config.spin.as_nanos() as u64;
        while !sh.stop.load(Ordering::Relaxed) {
            if inbox.has_pending() {
                inbox.take(&mut self.incoming, &mut self.control);
                self.admit();
            }
            self.release_due();
            self.flush();
            // Control messages are answered here, where no packet is held
            // outside the link directions (`incoming` admitted, batches
            // flushed), so that reports are consistent.
            if !self.control.is_empty() {
                self.handle_control();
            }
            let next = self.slots.iter().map(|s| s.wake).min().unwrap_or(NONE);
            if inbox.has_pending() {
                continue;
            }
            if next == NONE {
                inbox.park(IDLE_PARK, &sh.stop);
            } else {
                wait_until(
                    &sh.clock,
                    next,
                    spin,
                    || inbox.has_pending() || sh.stop.load(Ordering::Relaxed),
                    |d| inbox.park(d, &sh.stop),
                );
            }
        }
    }

    fn handle_control(&mut self) {
        for c in std::mem::take(&mut self.control) {
            match c {
                Control::SetParams { dir, params, done } => {
                    let s = self.slot_of[dir] as usize;
                    let now = self.sh.clock.now();
                    let slot = &mut self.slots[s];
                    slot.link.set_params(now, *params);
                    slot.wake = slot.link.next_wakeup().unwrap_or(NONE);
                    let _ = done.send(());
                }
                Control::Report { reply, histograms } => {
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
                    });
                }
            }
        }
    }

    /// Offers handed-off packets at their logical times.
    fn admit(&mut self) {
        let mut incoming = std::mem::take(&mut self.incoming);
        if !incoming.is_sorted_by_key(|h| h.at) {
            incoming.sort_by_key(|h| h.at);
        }
        for h in incoming.drain(..) {
            self.offer_local(h.dir as usize, h.at, h.packet);
        }
        self.incoming = incoming;
    }

    fn offer_local(&mut self, dir: usize, at: u64, packet: Packet) {
        let slot = &mut self.slots[self.slot_of[dir] as usize];
        slot.link.offer(at, packet);
        slot.wake = slot.link.next_wakeup().unwrap_or(NONE);
    }

    /// Polls every direction that may have something due.
    fn release_due(&mut self) {
        let mut released = std::mem::take(&mut self.released);
        for i in 0..self.slots.len() {
            if self.slots[i].wake == NONE {
                continue;
            }
            let now = self.sh.clock.now();
            if self.slots[i].wake > now {
                continue;
            }
            let dir = self.slots[i].dir;
            self.slots[i].link.poll(now, &mut released);
            {
                let stats = self.slots[i].link.stats_mut();
                for r in &released {
                    stats.release_error.record(now - r.arrival);
                }
            }
            self.slots[i].wake = self.slots[i].link.next_wakeup().unwrap_or(NONE);
            for r in released.drain(..) {
                self.arrive(dir, r.arrival, r.packet);
            }
        }
        self.released = released;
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
                    None => self.node_stats[node].drops.add(DropReason::NoSocket),
                    Some(s) => {
                        let d = RxDatagram {
                            src: packet.src,
                            dst: packet.dst,
                            ecn: packet.ecn,
                            arrival: at,
                            sent_at: packet.sent_at,
                            payload: packet.payload,
                        };
                        match self.deliveries.iter_mut().find(|(x, _)| Arc::ptr_eq(x, s)) {
                            Some((_, v)) => v.push(d),
                            None => self.deliveries.push((s.clone(), vec![d])),
                        }
                    }
                }
            }
            Verdict::Drop(r) => self.node_stats[node].drops.add(r),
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
            }
            self.outgoing[w] = batch;
        }
        for (sock, mut batch) in self.deliveries.drain(..) {
            let n = batch.len() as u64;
            let out = sock.deliver_batch(&mut batch);
            let st = &mut self.node_stats[sock.host];
            st.delivered += n - out.rx_buffer_full - out.closed;
            st.drops.add_n(DropReason::RxBufferFull, out.rx_buffer_full);
            st.drops.add_n(DropReason::NoSocket, out.closed);
        }
    }
}
