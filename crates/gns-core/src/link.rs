//! The link direction state machine (design section 5).
//!
//! A [`LinkDirection`] is sans-IO: it is driven by `offer(t, packet)` and
//! `poll(t, out)` with caller-supplied times and reports when it next needs
//! attention through [`LinkDirection::next_wakeup`].

use crate::impair::{JitterState, SelectorState};
use crate::packet::Packet;
use crate::params::LinkParams;
use crate::qdisc::{Qdisc, Queued, SelectOutcome};
use crate::rng::{Rng, derive_seed};
use crate::stats::{DirectionStats, DropReason};
use crate::units::{NANOS_PER_SEC, QueueLimit, Rate};
use bytes::BytesMut;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, VecDeque};

/// Identifiers of the independent random streams of a direction.
#[derive(Clone, Copy, Debug)]
#[repr(u64)]
enum Stream {
    Loss = 1,
    Duplicate = 2,
    Corrupt = 3,
    CorruptBit = 4,
    Reorder = 5,
    Jitter = 6,
    /// Key of the FQ-CoDel flow hash (not a random stream: drawn once).
    FlowHash = 7,
}

/// Seeds of a direction's random streams, derived from
/// (global seed, link key, direction).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectionSeed {
    /// Global seed of the simulation.
    pub global: u64,
    /// Stable key of the link (hash of endpoint names and ordinal).
    pub link_key: u64,
    /// 0 for a->b, 1 for b->a.
    pub direction: u64,
}

impl DirectionSeed {
    fn rng(&self, s: Stream) -> Rng {
        Rng::new(derive_seed(&[
            self.global,
            self.link_key,
            self.direction,
            s as u64,
        ]))
    }
}

/// A packet released at the far end of a direction.
#[derive(Clone, Debug)]
pub struct Released {
    /// Modelled arrival time at the far interface (ns).
    pub arrival: u64,
    /// The packet.
    pub packet: Packet,
}

/// A packet dropped by a direction, kept when drop recording is on
/// ([`LinkDirection::set_record_drops`]).
#[derive(Clone, Debug)]
pub struct Dropped {
    /// Model time of the drop (ns).
    pub time: u64,
    /// Why.
    pub reason: DropReason,
    /// The packet.
    pub packet: Packet,
}

/// Largest values since the last [`LinkDirection::take_peaks`]: what a
/// periodic sampler needs besides the cumulative counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Peaks {
    /// Most packets waiting.
    pub queue_packets: u64,
    /// Most frame bytes waiting.
    pub queue_bytes: u64,
    /// Largest modelled delay of a delivered packet (ns).
    pub delay: u64,
}

#[derive(Debug)]
struct InFlight {
    arrival: u64,
    seq: u64,
    admitted: u64,
    frame: u64,
    packet: Packet,
}

impl PartialEq for InFlight {
    fn eq(&self, o: &Self) -> bool {
        self.arrival == o.arrival && self.seq == o.seq
    }
}
impl Eq for InFlight {}
impl PartialOrd for InFlight {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for InFlight {
    // Reversed so that BinaryHeap pops the earliest (arrival, seq) first.
    fn cmp(&self, o: &Self) -> Ordering {
        (o.arrival, o.seq).cmp(&(self.arrival, self.seq))
    }
}

/// Result of offering a packet to a direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    /// Accepted into the queue or straight onto the wire.
    Accepted,
    /// Dropped (already counted in the direction's statistics).
    Dropped(DropReason),
}

/// Token units: one bit is `NANOS_PER_SEC` units, so a rate of `r` bit/s
/// adds exactly `r` units per nanosecond.
const UNITS_PER_BIT: u128 = NANOS_PER_SEC as u128;

/// State machine of one direction of a link.
#[derive(Debug)]
pub struct LinkDirection {
    params: LinkParams,
    seed: DirectionSeed,
    /// Latest time the direction has been advanced to.
    now: u64,
    /// Latest time of a decision that depends on the order of arrivals: an
    /// accepted admission, a selection or transmission start, a parameter
    /// or link-state change. An offer at or after this time is processed
    /// exactly at its own time, even if it is earlier than `now`.
    decided: u64,
    up: bool,
    qdisc: Qdisc,
    /// Packet selected by the queue discipline, with its selection time,
    /// waiting for tokens (token bucket mode only).
    shaper: Option<(u64, Queued)>,
    admit_seq: u64,
    /// End of the current (or last) transmission.
    tx_free_at: u64,
    /// Remainder of the last serialization-time division, in units of
    /// 1/rate nanoseconds.
    tx_carry: u128,
    /// Token bucket content (units of `UNITS_PER_BIT`) at `tokens_at`.
    tokens: u128,
    tokens_at: u64,
    /// Packets in propagation subject to the FIFO rule (arrival non-decreasing).
    fifo: VecDeque<InFlight>,
    /// Packets in propagation exempt from the FIFO rule.
    held: BinaryHeap<InFlight>,
    last_fifo_arrival: u64,
    in_flight_bytes: u64,
    seq: u64,
    loss: SelectorState,
    duplicate: SelectorState,
    corrupt: SelectorState,
    corrupt_bit: Rng,
    reorder: SelectorState,
    jitter: JitterState,
    stats: DirectionStats,
    peaks: Peaks,
    record_drops: bool,
    drops: Vec<Dropped>,
    select_out: SelectOutcome,
}

fn flow_key(seed: &DirectionSeed) -> u64 {
    seed.rng(Stream::FlowHash).next_u64()
}

impl LinkDirection {
    /// New idle direction at time 0.
    pub fn new(params: LinkParams, seed: DirectionSeed) -> LinkDirection {
        let qdisc = Qdisc::new(&params.qdisc, flow_key(&seed), params.max_frame());
        LinkDirection {
            loss: SelectorState::new(params.loss.clone(), seed.rng(Stream::Loss)),
            duplicate: SelectorState::new(params.duplicate.clone(), seed.rng(Stream::Duplicate)),
            corrupt: SelectorState::new(params.corrupt.clone(), seed.rng(Stream::Corrupt)),
            corrupt_bit: seed.rng(Stream::CorruptBit),
            reorder: SelectorState::new(params.reorder.clone(), seed.rng(Stream::Reorder)),
            jitter: JitterState::new(params.jitter, seed.rng(Stream::Jitter)),
            tokens: params.burst as u128 * 8 * UNITS_PER_BIT,
            tokens_at: 0,
            params,
            seed,
            now: 0,
            decided: 0,
            up: true,
            qdisc,
            shaper: None,
            admit_seq: 0,
            tx_free_at: 0,
            tx_carry: 0,
            fifo: VecDeque::new(),
            held: BinaryHeap::new(),
            last_fifo_arrival: 0,
            in_flight_bytes: 0,
            seq: 0,
            stats: DirectionStats::default(),
            peaks: Peaks::default(),
            record_drops: false,
            drops: Vec::new(),
            select_out: SelectOutcome::default(),
        }
    }

    /// Current parameters.
    pub fn params(&self) -> &LinkParams {
        &self.params
    }

    /// Counters (queue and in-flight gauges are current).
    pub fn stats(&self) -> &DirectionStats {
        &self.stats
    }

    /// Mutable counters, for drivers that record release errors.
    pub fn stats_mut(&mut self) -> &mut DirectionStats {
        &mut self.stats
    }

    /// Latest time the direction has processed.
    pub fn now(&self) -> u64 {
        self.now
    }

    /// Latest time of an order-dependent decision: offers at or after it
    /// are processed exactly at their own time; earlier offers are late.
    pub fn decided(&self) -> u64 {
        self.decided
    }

    /// True while the direction is up.
    pub fn is_up(&self) -> bool {
        self.up
    }

    /// Packets waiting in the queue (including one held by the token
    /// bucket).
    pub fn queued(&self) -> usize {
        self.qdisc.len() + usize::from(self.shaper.is_some())
    }

    fn queued_bytes(&self) -> u64 {
        self.qdisc.bytes() + self.shaper.as_ref().map_or(0, |(_, q)| q.frame)
    }

    /// Packets in propagation.
    pub fn in_flight(&self) -> usize {
        self.fifo.len() + self.held.len()
    }

    /// Keeps dropped packets for [`take_drops`](Self::take_drops) (for
    /// per-flow accounting and capture). Off by default.
    pub fn set_record_drops(&mut self, on: bool) {
        self.record_drops = on;
        if !on {
            self.drops.clear();
        }
    }

    /// Moves the recorded drops into `out`.
    pub fn take_drops(&mut self, out: &mut Vec<Dropped>) {
        out.append(&mut self.drops);
    }

    /// Returns the peaks since the last call and resets them.
    pub fn take_peaks(&mut self) -> Peaks {
        let q = self.queued() as u64;
        let b = self.queued_bytes();
        std::mem::replace(
            &mut self.peaks,
            Peaks {
                queue_packets: q,
                queue_bytes: b,
                delay: 0,
            },
        )
    }

    fn drop(&mut self, time: u64, reason: DropReason, packet: Packet) {
        self.stats.drops.add(reason);
        if self.record_drops {
            self.drops.push(Dropped {
                time,
                reason,
                packet,
            });
        }
    }

    fn bucket_mode(&self) -> bool {
        self.params.burst > 0 && self.params.rate != Rate::Unlimited
    }

    /// Token bucket content at time `t` (not before `tokens_at`).
    fn tokens_at(&self, t: u64) -> u128 {
        let cap = self.params.burst as u128 * 8 * UNITS_PER_BIT;
        let r = self.params.rate.as_bps().unwrap_or(0) as u128;
        let gained = t.saturating_sub(self.tokens_at) as u128 * r;
        (self.tokens + gained).min(cap)
    }

    /// Earliest time at or after `from` at which the bucket holds a frame.
    fn token_ready(&self, from: u64, frame: u64) -> u64 {
        let cost = frame as u128 * 8 * UNITS_PER_BIT;
        let have = self.tokens_at(from);
        if have >= cost {
            return from;
        }
        let r = self.params.rate.as_bps().unwrap_or(1) as u128;
        from + (cost - have).div_ceil(r) as u64
    }

    /// Serialization time of `frame` bytes without updating the carry.
    fn tx_time_peek(&self, frame: u64) -> u64 {
        if self.bucket_mode() {
            return 0;
        }
        match self.params.rate {
            Rate::Unlimited => 0,
            Rate::Bps(r) => {
                ((frame as u128 * 8 * NANOS_PER_SEC as u128 + self.tx_carry) / r as u128) as u64
            }
        }
    }

    fn tx_time(&mut self, frame: u64) -> u64 {
        match self.params.rate {
            Rate::Unlimited => 0,
            Rate::Bps(r) => {
                let num = frame as u128 * 8 * NANOS_PER_SEC as u128 + self.tx_carry;
                self.tx_carry = num % r as u128;
                (num / r as u128) as u64
            }
        }
    }

    /// Wait before the transmission of a frame of `frame` bytes arriving at
    /// `t` would start, with `ahead` frame bytes waiting in front of it.
    fn predicted_wait(&self, t: u64, ahead: u64, frame: u64) -> u128 {
        let Rate::Bps(r) = self.params.rate else {
            return 0;
        };
        if self.bucket_mode() {
            let need = (ahead + frame) as u128 * 8 * UNITS_PER_BIT;
            need.saturating_sub(self.tokens_at(t.max(self.tokens_at)))
                .div_ceil(r as u128)
        } else {
            let busy = self.tx_free_at.saturating_sub(t) as u128;
            busy + ahead as u128 * 8 * NANOS_PER_SEC as u128 / r as u128
        }
    }

    /// Offers a packet at logical time `t`. An offer earlier than the last
    /// order-dependent decision (real-time hand-off) is admitted at that
    /// decision's time and counted as a late admission.
    pub fn offer(&mut self, t: u64, packet: Packet) -> Admission {
        let t = if t < self.decided {
            self.stats.late_admissions += 1;
            self.stats.admission_lag.record(self.decided - t);
            self.decided
        } else {
            t
        };
        self.advance(t, true);
        self.stats.offered_packets += 1;
        self.stats.offered_bytes += packet.ip_size as u64;

        if !self.up {
            self.drop(t, DropReason::LinkDown, packet);
            return Admission::Dropped(DropReason::LinkDown);
        }
        if packet.ip_size > self.params.mtu {
            self.drop(t, DropReason::MtuExceeded, packet);
            return Admission::Dropped(DropReason::MtuExceeded);
        }
        let frame = packet.ip_size as u64 + self.params.overhead as u64;

        // A packet that finds the transmitter idle and the queue empty starts
        // at once and never waits, whatever the limit.
        let busy = self.shaper.is_some() || !self.qdisc.is_empty() || self.tx_free_at > t;
        let fq = matches!(self.params.qdisc, crate::qdisc::QueueDiscipline::FqCodel(_));
        if busy && !fq {
            let full = match self.params.queue {
                QueueLimit::Packets(n) => self.queued() as u64 >= n,
                QueueLimit::Bytes(b) => self.queued_bytes() + frame > b,
                QueueLimit::Time(limit) => {
                    self.predicted_wait(t, self.queued_bytes(), frame) > limit as u128
                }
            };
            if full {
                self.drop(t, DropReason::QueueFull, packet);
                return Admission::Dropped(DropReason::QueueFull);
            }
        }
        self.admit_seq += 1;
        let q = Queued {
            at: t,
            frame,
            seq: self.admit_seq,
            packet,
        };
        if !busy && !self.bucket_mode() && self.qdisc.is_fifo_droptail() {
            // Idle transmitter, empty drop-tail queue, no token bucket: the
            // transmission starts now (what the queue would decide anyway).
            self.decided = self.decided.max(t);
            self.transmit(t, q);
            self.stats.queue_packets = 0;
            self.stats.queue_bytes = 0;
            return Admission::Accepted;
        }
        let mut admitted = Admission::Accepted;
        if fq {
            let seq = q.seq;
            let slot = u64::from(self.shaper.is_some());
            let slot_bytes = self.shaper.as_ref().map_or(0, |(_, s)| s.frame);
            let limit = self.params.queue;
            // Snapshot of what the limit check needs (the closure cannot
            // borrow the direction while the queue is borrowed).
            let wait_ctx = (
                self.params.rate,
                self.bucket_mode(),
                self.tx_free_at,
                self.tokens_at(t.max(self.tokens_at)),
            );
            let mut over = |len: usize, bytes: u64| -> bool {
                if !busy {
                    return false;
                }
                let len = len as u64 + slot;
                let bytes = bytes + slot_bytes;
                match limit {
                    QueueLimit::Packets(n) => len > n,
                    QueueLimit::Bytes(b) => bytes > b,
                    QueueLimit::Time(lim) => {
                        let (rate, bucket, free_at, tokens) = wait_ctx;
                        let Rate::Bps(r) = rate else { return false };
                        let ahead = bytes.saturating_sub(frame);
                        let wait = if bucket {
                            ((ahead + frame) as u128 * 8 * UNITS_PER_BIT)
                                .saturating_sub(tokens)
                                .div_ceil(r as u128)
                        } else {
                            free_at.saturating_sub(t) as u128
                                + ahead as u128 * 8 * NANOS_PER_SEC as u128 / r as u128
                        };
                        wait > lim as u128
                    }
                }
            };
            for d in self.qdisc.enqueue(q, &mut over) {
                if d.seq == seq {
                    admitted = Admission::Dropped(DropReason::QueueFull);
                }
                self.drop(t, DropReason::QueueFull, d.packet);
            }
        } else {
            let mut never = |_: usize, _: u64| false;
            self.qdisc.enqueue(q, &mut never);
        }
        self.decided = self.decided.max(t);
        self.advance(t, true);
        let (qp, qb) = (self.queued() as u64, self.queued_bytes());
        self.peaks.queue_packets = self.peaks.queue_packets.max(qp);
        self.peaks.queue_bytes = self.peaks.queue_bytes.max(qb);
        self.stats.queue_max_packets = self.stats.queue_max_packets.max(qp);
        self.stats.queue_max_bytes = self.stats.queue_max_bytes.max(qb);
        admitted
    }

    /// Selects and starts every transmission due at or before `t`
    /// (`inclusive`) or strictly before `t`.
    fn advance(&mut self, t: u64, inclusive: bool) {
        let due = |x: u64| if inclusive { x <= t } else { x < t };
        loop {
            if self.shaper.is_none() {
                let Some(first) = self.qdisc.earliest_at() else {
                    break;
                };
                let d = self.tx_free_at.max(first);
                if !due(d) {
                    break;
                }
                let mut out = std::mem::take(&mut self.select_out);
                let sel = self.qdisc.select(d, &mut out);
                self.stats.ecn_marked += out.marked;
                out.marked = 0;
                for (reason, q) in out.dropped.drain(..) {
                    self.drop(d, reason, q.packet);
                }
                self.select_out = out;
                self.decided = self.decided.max(d);
                match sel {
                    None => continue,
                    Some(q) => {
                        debug_assert!(q.at <= d, "selected before arrival");
                        if !self.bucket_mode() {
                            // Without a token bucket the transmission starts
                            // at the selection time.
                            self.transmit(d, q);
                            continue;
                        }
                        self.shaper = Some((d, q));
                    }
                }
            }
            let (d, frame) = {
                let (d, q) = self.shaper.as_ref().expect("selected");
                (*d, q.frame)
            };
            let start = if self.bucket_mode() {
                self.token_ready(d, frame)
            } else {
                d
            };
            if !due(start) {
                break;
            }
            let (_, q) = self.shaper.take().expect("selected");
            self.transmit(start, q);
        }
        self.stats.queue_packets = self.queued() as u64;
        self.stats.queue_bytes = self.queued_bytes();
        if t > self.now {
            self.now = t;
        }
    }

    /// Transmission of `q` starting at `start`: serialization (or tokens),
    /// impairments, propagation.
    fn transmit(&mut self, start: u64, q: Queued) {
        let tx = if self.bucket_mode() {
            let cost = q.frame as u128 * 8 * UNITS_PER_BIT;
            self.tokens = self.tokens_at(start) - cost;
            self.tokens_at = start;
            0
        } else {
            self.tx_time(q.frame)
        };
        let tx_end = start + tx;
        self.tx_free_at = tx_end;
        self.decided = self.decided.max(start);
        self.stats.transmitted_packets += 1;
        self.stats.transmitted_bytes += q.packet.ip_size as u64;

        if self.loss.select() {
            self.drop(start, DropReason::Loss, q.packet);
            return;
        }
        let copies = if self.duplicate.select() { 2 } else { 1 };
        if copies == 2 {
            self.stats.duplicated += 1;
        }
        let admitted = q.at;
        let frame = q.frame;
        let mut original = Some(q.packet);
        for i in 0..copies {
            let mut packet = if i + 1 == copies {
                original.take().expect("original present")
            } else {
                original.as_ref().expect("original present").clone()
            };
            if self.corrupt.select() && !packet.payload.is_empty() {
                let bit = self.corrupt_bit.below(packet.payload.len() as u64 * 8);
                let mut buf = BytesMut::from(&packet.payload[..]);
                buf[(bit / 8) as usize] ^= 1 << (bit % 8);
                packet.payload = buf.freeze();
                packet.corrupted = true;
                self.stats.corrupted += 1;
            }
            let reordered = self.reorder.select();
            let j = self.jitter.sample();
            // Delay and jitter are bounded by validation (one day each), so
            // the conversions cannot overflow.
            let prop = (self.params.delay as i64).saturating_add(j).max(0) as u64;
            let mut arrival = tx_end + prop;

            if self.in_flight_bytes + frame > self.params.max_in_flight {
                self.drop(start, DropReason::InFlightLimit, packet);
                continue;
            }
            self.seq += 1;
            let seq = self.seq;
            let entry = |arrival| InFlight {
                arrival,
                seq,
                admitted,
                frame,
                packet,
            };
            if reordered {
                arrival += self.params.reorder_delay;
                self.stats.reordered += 1;
                self.held.push(entry(arrival));
            } else if self.params.jitter.reorders {
                self.held.push(entry(arrival));
            } else {
                arrival = arrival.max(self.last_fifo_arrival);
                self.last_fifo_arrival = arrival;
                self.fifo.push_back(entry(arrival));
            }
            self.in_flight_bytes += frame;
        }
        self.stats.in_flight_packets = self.in_flight() as u64;
        self.stats.in_flight_bytes = self.in_flight_bytes;
    }

    /// Starts every transmission due at or before `t` without releasing
    /// anything (for sampling the queue at an exact time).
    pub fn advance_to(&mut self, t: u64) {
        self.advance(t, true);
    }

    /// Advances to `now` and appends every packet whose arrival time is at or
    /// before `now` to `out`, in arrival order (ties: transmission order).
    /// Returns the number of packets released.
    pub fn poll(&mut self, now: u64, out: &mut Vec<Released>) -> usize {
        self.advance(now, true);
        let mut n = 0;
        loop {
            let from_fifo = match (self.fifo.front(), self.held.peek()) {
                (Some(f), Some(h)) => (f.arrival, f.seq) <= (h.arrival, h.seq),
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            let arrival = if from_fifo {
                self.fifo.front().expect("checked").arrival
            } else {
                self.held.peek().expect("checked").arrival
            };
            if arrival > now {
                break;
            }
            let f = if from_fifo {
                self.fifo.pop_front().expect("checked")
            } else {
                self.held.pop().expect("checked")
            };
            self.in_flight_bytes -= f.frame;
            self.stats.delivered_packets += 1;
            self.stats.delivered_bytes += f.packet.ip_size as u64;
            let delay = f.arrival - f.admitted;
            self.stats.delay.record(delay);
            self.peaks.delay = self.peaks.delay.max(delay);
            out.push(Released {
                arrival: f.arrival,
                packet: f.packet,
            });
            n += 1;
        }
        self.stats.in_flight_packets = self.in_flight() as u64;
        self.stats.in_flight_bytes = self.in_flight_bytes;
        n
    }

    /// Earliest time at which `poll` may release a packet, or `None` if the
    /// direction is empty. This is a lower bound: polling at that time may
    /// release nothing (the next packet's jitter is not drawn until its
    /// transmission starts, and a queue discipline may drop it), in which
    /// case the bound moves forward.
    pub fn next_wakeup(&self) -> Option<u64> {
        let mut next = None::<u64>;
        let mut consider = |t: u64| next = Some(next.map_or(t, |n| n.min(t)));
        if let Some(f) = self.fifo.front() {
            consider(f.arrival);
        }
        if let Some(h) = self.held.peek() {
            consider(h.arrival);
        }
        if self.shaper.is_none() && self.qdisc.is_empty() {
            return next;
        }
        let min_prop = self.params.min_propagation();
        if let Some((d, q)) = &self.shaper {
            let start = if self.bucket_mode() {
                self.token_ready(*d, q.frame)
            } else {
                *d
            };
            consider(start.saturating_add(self.tx_time_peek(q.frame) + min_prop));
        } else if let Some(first) = self.qdisc.earliest_at() {
            let d = self.tx_free_at.max(first);
            match self.qdisc.fifo_head() {
                Some(h) if self.qdisc.is_fifo_droptail() => {
                    let start = if self.bucket_mode() {
                        self.token_ready(d, h.frame)
                    } else {
                        d
                    };
                    consider(start.saturating_add(self.tx_time_peek(h.frame) + min_prop));
                }
                // Active queue management may drop the head; the selection
                // time plus the minimum propagation is a lower bound.
                _ => consider(d.saturating_add(min_prop)),
            }
        }
        next
    }

    /// Time at which a change requested for `t` takes effect: `t`, or the
    /// last decision if that is later (counted as a late change).
    fn change_time(&mut self, t: u64) -> u64 {
        if t < self.decided {
            self.stats.late_changes += 1;
            self.decided
        } else {
            t
        }
    }

    /// Replaces the parameters at time `t` (design section 5, runtime
    /// changes): transmissions that start before `t` use the old
    /// parameters, transmissions that start at or after `t` and packets
    /// offered at or after `t` use the new ones. Returns the time at which
    /// the change took effect (later than `t` only if the direction had
    /// already decided something after `t`; real time only).
    pub fn set_params(&mut self, t: u64, params: LinkParams) -> u64 {
        let t = self.change_time(t);
        self.advance(t, false);
        if self.bucket_mode() {
            self.tokens = self.tokens_at(t.max(self.tokens_at));
            self.tokens_at = self.tokens_at.max(t);
        }
        if params.rate != self.params.rate {
            self.tx_carry = 0;
        }
        let new_cap = params.burst as u128 * 8 * UNITS_PER_BIT;
        if params.burst > 0 && !self.bucket_mode() {
            // A bucket that starts now starts full, as a new tbf.
            self.tokens = new_cap;
            self.tokens_at = t;
        } else {
            self.tokens = self.tokens.min(new_cap);
        }
        self.loss.set_model(&params.loss);
        self.duplicate.set_model(&params.duplicate);
        self.corrupt.set_model(&params.corrupt);
        self.reorder.set_model(&params.reorder);
        self.jitter.set_params(params.jitter);
        if !self.qdisc.update(&params.qdisc, params.max_frame()) {
            // A different discipline: move the queued packets over in
            // admission order; the new discipline starts with fresh state.
            let old = self.qdisc.drain();
            self.qdisc = Qdisc::new(&params.qdisc, flow_key(&self.seed), params.max_frame());
            let mut never = |_: usize, _: u64| false;
            for q in old {
                self.qdisc.enqueue(q, &mut never);
            }
        }
        self.params = params;
        self.decided = self.decided.max(t);
        if t > self.now {
            self.now = t;
        }
        t
    }

    /// Takes the direction down or brings it up at time `t` (design
    /// section 5, link state). Going down drops every queued packet and
    /// every packet in propagation that has not arrived by `t`; while down,
    /// offered packets are dropped. Returns the time the change took
    /// effect.
    pub fn set_up(&mut self, t: u64, up: bool) -> u64 {
        let t = self.change_time(t);
        self.advance(t, false);
        if up == self.up {
            return t;
        }
        if !up {
            if let Some((_, q)) = self.shaper.take() {
                self.drop(t, DropReason::LinkDown, q.packet);
            }
            for q in self.qdisc.drain() {
                self.drop(t, DropReason::LinkDown, q.packet);
            }
            while self.fifo.back().is_some_and(|f| f.arrival > t) {
                let f = self.fifo.pop_back().expect("checked");
                self.in_flight_bytes -= f.frame;
                self.drop(t, DropReason::LinkDown, f.packet);
            }
            if self.held.iter().any(|h| h.arrival > t) {
                let (keep, lost): (Vec<InFlight>, Vec<InFlight>) = std::mem::take(&mut self.held)
                    .into_iter()
                    .partition(|h| h.arrival <= t);
                self.held = keep.into_iter().collect();
                for f in lost {
                    self.in_flight_bytes -= f.frame;
                    self.drop(t, DropReason::LinkDown, f.packet);
                }
            }
            self.last_fifo_arrival = self.fifo.back().map_or(0, |f| f.arrival);
        } else {
            // The transmitter is idle when the link comes back.
            self.tx_free_at = t;
            self.tx_carry = 0;
        }
        self.up = up;
        self.stats.down = !up;
        self.stats.queue_packets = self.queued() as u64;
        self.stats.queue_bytes = self.queued_bytes();
        self.stats.in_flight_packets = self.in_flight() as u64;
        self.stats.in_flight_bytes = self.in_flight_bytes;
        self.decided = self.decided.max(t);
        if t > self.now {
            self.now = t;
        }
        t
    }
}
