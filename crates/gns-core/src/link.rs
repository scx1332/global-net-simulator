//! The link direction state machine (design section 5).
//!
//! A [`LinkDirection`] is sans-IO: it is driven by `offer(t, packet)` and
//! `poll(t, out)` with caller-supplied times and reports when it next needs
//! attention through [`LinkDirection::next_wakeup`].

use crate::impair::{JitterState, SelectorState};
use crate::packet::Packet;
use crate::params::LinkParams;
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

#[derive(Debug)]
struct Queued {
    /// Admission time.
    at: u64,
    frame: u64,
    packet: Packet,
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

/// State machine of one direction of a link.
#[derive(Debug)]
pub struct LinkDirection {
    params: LinkParams,
    /// Latest time the direction has been advanced to.
    now: u64,
    queue: VecDeque<Queued>,
    queue_bytes: u64,
    /// End of the current (or last) transmission.
    tx_free_at: u64,
    /// Remainder of the last serialization-time division, in units of
    /// 1/rate nanoseconds.
    tx_carry: u128,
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
}

impl LinkDirection {
    /// New idle direction at time 0.
    pub fn new(params: LinkParams, seed: DirectionSeed) -> LinkDirection {
        LinkDirection {
            loss: SelectorState::new(params.loss.clone(), seed.rng(Stream::Loss)),
            duplicate: SelectorState::new(params.duplicate.clone(), seed.rng(Stream::Duplicate)),
            corrupt: SelectorState::new(params.corrupt.clone(), seed.rng(Stream::Corrupt)),
            corrupt_bit: seed.rng(Stream::CorruptBit),
            reorder: SelectorState::new(params.reorder.clone(), seed.rng(Stream::Reorder)),
            jitter: JitterState::new(params.jitter, seed.rng(Stream::Jitter)),
            params,
            now: 0,
            queue: VecDeque::new(),
            queue_bytes: 0,
            tx_free_at: 0,
            tx_carry: 0,
            fifo: VecDeque::new(),
            held: BinaryHeap::new(),
            last_fifo_arrival: 0,
            in_flight_bytes: 0,
            seq: 0,
            stats: DirectionStats::default(),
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

    /// Packets waiting in the queue.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// Packets in propagation.
    pub fn in_flight(&self) -> usize {
        self.fifo.len() + self.held.len()
    }

    /// Serialization time of `frame` bytes without updating the carry.
    fn tx_time_peek(&self, frame: u64) -> u64 {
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

    /// Offers a packet at logical time `t`. If `t` is earlier than the last
    /// time this direction processed, the packet is admitted at that time and
    /// the lag is recorded (real-time hand-off).
    pub fn offer(&mut self, t: u64, packet: Packet) -> Admission {
        let t = if t < self.now {
            self.stats.late_admissions += 1;
            self.stats.admission_lag.record(self.now - t);
            self.now
        } else {
            t
        };
        self.advance(t);
        self.stats.offered_packets += 1;
        self.stats.offered_bytes += packet.ip_size as u64;

        if packet.ip_size > self.params.mtu {
            self.stats.drops.add(DropReason::MtuExceeded);
            return Admission::Dropped(DropReason::MtuExceeded);
        }
        let frame = packet.ip_size as u64 + self.params.overhead as u64;

        // A packet that finds the transmitter idle and the queue empty starts
        // at once and never waits, whatever the limit.
        let must_wait = !self.queue.is_empty() || self.tx_free_at > t;
        if must_wait {
            let full = match self.params.queue {
                QueueLimit::Packets(n) => self.queue.len() as u64 >= n,
                QueueLimit::Bytes(b) => self.queue_bytes + frame > b,
                QueueLimit::Time(limit) => {
                    let busy = self.tx_free_at.saturating_sub(t) as u128;
                    let backlog = match self.params.rate {
                        Rate::Unlimited => 0,
                        Rate::Bps(r) => {
                            self.queue_bytes as u128 * 8 * NANOS_PER_SEC as u128 / r as u128
                        }
                    };
                    busy + backlog > limit as u128
                }
            };
            if full {
                self.stats.drops.add(DropReason::QueueFull);
                return Admission::Dropped(DropReason::QueueFull);
            }
        }
        self.queue_bytes += frame;
        self.queue.push_back(Queued {
            at: t,
            frame,
            packet,
        });
        self.advance(t);
        self.stats.queue_max_packets = self.stats.queue_max_packets.max(self.queue.len() as u64);
        self.stats.queue_max_bytes = self.stats.queue_max_bytes.max(self.queue_bytes);
        Admission::Accepted
    }

    /// Starts every transmission due at or before `t`.
    fn advance(&mut self, t: u64) {
        while let Some(head) = self.queue.front() {
            let start = self.tx_free_at.max(head.at);
            if start > t {
                break;
            }
            let q = self.queue.pop_front().expect("head exists");
            self.queue_bytes -= q.frame;
            self.transmit(start, q);
        }
        self.stats.queue_packets = self.queue.len() as u64;
        self.stats.queue_bytes = self.queue_bytes;
        if t > self.now {
            self.now = t;
        }
    }

    /// Transmission of `q` starting at `start`: serialization, impairments,
    /// propagation.
    fn transmit(&mut self, start: u64, q: Queued) {
        let tx = self.tx_time(q.frame);
        let tx_end = start + tx;
        self.tx_free_at = tx_end;
        self.stats.transmitted_packets += 1;
        self.stats.transmitted_bytes += q.packet.ip_size as u64;

        if self.loss.select() {
            self.stats.drops.add(DropReason::Loss);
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
            let prop = (self.params.delay as i64).saturating_add(j).max(0) as u64;
            let mut arrival = tx_end + prop;

            if self.in_flight_bytes + frame > self.params.max_in_flight {
                self.stats.drops.add(DropReason::InFlightLimit);
                continue;
            }
            self.seq += 1;
            let seq = self.seq;
            if reordered {
                arrival += self.params.reorder_delay;
                self.stats.reordered += 1;
                self.held.push(InFlight {
                    arrival,
                    seq,
                    admitted,
                    frame,
                    packet,
                });
            } else if self.params.jitter.reorders {
                self.held.push(InFlight {
                    arrival,
                    seq,
                    admitted,
                    frame,
                    packet,
                });
            } else {
                arrival = arrival.max(self.last_fifo_arrival);
                self.last_fifo_arrival = arrival;
                self.fifo.push_back(InFlight {
                    arrival,
                    seq,
                    admitted,
                    frame,
                    packet,
                });
            }
            self.in_flight_bytes += frame;
        }
        self.stats.in_flight_packets = self.in_flight() as u64;
        self.stats.in_flight_bytes = self.in_flight_bytes;
    }

    /// Advances to `now` and appends every packet whose arrival time is at or
    /// before `now` to `out`, in arrival order (ties: transmission order).
    /// Returns the number of packets released.
    pub fn poll(&mut self, now: u64, out: &mut Vec<Released>) -> usize {
        self.advance(now);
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
            self.stats.delay.record(f.arrival - f.admitted);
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
    /// release nothing (the queue head's jitter is not drawn until its
    /// transmission starts), in which case the bound moves forward.
    pub fn next_wakeup(&self) -> Option<u64> {
        let mut next = None::<u64>;
        let mut consider = |t: u64| next = Some(next.map_or(t, |n| n.min(t)));
        if let Some(f) = self.fifo.front() {
            consider(f.arrival);
        }
        if let Some(h) = self.held.peek() {
            consider(h.arrival);
        }
        if let Some(q) = self.queue.front() {
            let start = self.tx_free_at.max(q.at);
            consider(start + self.tx_time_peek(q.frame) + self.params.min_propagation());
        }
        next
    }

    /// Replaces the parameters at time `t` (design section 5, runtime
    /// changes). Transmissions starting before `t` use the old parameters.
    pub fn set_params(&mut self, t: u64, params: LinkParams) {
        let t = t.max(self.now);
        self.advance(t);
        if params.rate != self.params.rate {
            self.tx_carry = 0;
        }
        self.loss.set_model(&params.loss);
        self.duplicate.set_model(&params.duplicate);
        self.corrupt.set_model(&params.corrupt);
        self.reorder.set_model(&params.reorder);
        self.jitter.set_params(params.jitter);
        self.params = params;
        // Starting transmissions may now be possible at a different time.
        self.advance(t);
    }
}
