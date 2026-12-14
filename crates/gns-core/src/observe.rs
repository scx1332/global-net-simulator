//! Observation beyond the cumulative counters (design section 13): periodic
//! per-direction samples (time series) and per-flow accounting by 5-tuple
//! with bounded memory. Both drivers use these types.

use crate::link::LinkDirection;
use crate::packet::{Packet, Protocol};
use crate::stats::{DropReason, Drops};
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use std::collections::HashMap;
use std::net::SocketAddr;

/// One periodic sample of a link direction, covering the interval
/// `(time - interval, time]`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Sample {
    /// End of the interval (ns).
    #[serde(rename = "time_ns")]
    pub time: u64,
    /// Length of the interval (ns).
    #[serde(rename = "interval_ns")]
    pub interval: u64,
    /// Direction name (`"a->b"`).
    pub direction: String,
    /// Packets offered in the interval.
    pub offered_packets: u64,
    /// Packets released at the far end in the interval.
    pub delivered_packets: u64,
    /// IP bytes released at the far end in the interval.
    pub delivered_bytes: u64,
    /// `delivered_bytes * 8 / interval`, bit/s.
    pub throughput_bps: f64,
    /// Packets waiting at the end of the interval.
    pub queue_packets: u64,
    /// Frame bytes waiting at the end of the interval.
    pub queue_bytes: u64,
    /// Most packets waiting at any time in the interval.
    pub queue_max_packets: u64,
    /// Most frame bytes waiting at any time in the interval.
    pub queue_max_bytes: u64,
    /// Drops in the interval, by reason.
    pub drops: Drops,
    /// Packets marked CE in the interval.
    pub ecn_marked: u64,
    /// Mean modelled delay of the packets released in the interval (ns;
    /// 0 if none).
    pub delay_mean_ns: u64,
    /// Largest modelled delay of a packet released in the interval (ns).
    pub delay_max_ns: u64,
    /// True if the direction was down at the end of the interval.
    pub down: bool,
}

impl Sample {
    /// Column names of [`csv_row`](Self::csv_row).
    pub fn csv_header() -> String {
        let mut cols = vec![
            "time_ns",
            "interval_ns",
            "direction",
            "offered_packets",
            "delivered_packets",
            "delivered_bytes",
            "throughput_bps",
            "queue_packets",
            "queue_bytes",
            "queue_max_packets",
            "queue_max_bytes",
        ]
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
        cols.extend(
            DropReason::ALL
                .iter()
                .filter(|r| r.is_link())
                .map(|r| format!("drops_{}", r.name())),
        );
        cols.extend(
            ["ecn_marked", "delay_mean_ns", "delay_max_ns", "down"]
                .into_iter()
                .map(String::from),
        );
        cols.join(",")
    }

    /// One CSV line (no newline), columns as in
    /// [`csv_header`](Self::csv_header).
    pub fn csv_row(&self) -> String {
        let mut v = vec![
            self.time.to_string(),
            self.interval.to_string(),
            self.direction.clone(),
            self.offered_packets.to_string(),
            self.delivered_packets.to_string(),
            self.delivered_bytes.to_string(),
            format!("{:.0}", self.throughput_bps),
            self.queue_packets.to_string(),
            self.queue_bytes.to_string(),
            self.queue_max_packets.to_string(),
            self.queue_max_bytes.to_string(),
        ];
        v.extend(
            DropReason::ALL
                .iter()
                .filter(|r| r.is_link())
                .map(|r| self.drops.get(*r).to_string()),
        );
        v.push(self.ecn_marked.to_string());
        v.push(self.delay_mean_ns.to_string());
        v.push(self.delay_max_ns.to_string());
        v.push(u8::from(self.down).to_string());
        v.join(",")
    }
}

#[derive(Clone, Debug, Default)]
struct Prev {
    time: u64,
    offered: u64,
    delivered: u64,
    delivered_bytes: u64,
    drops: Drops,
    ecn_marked: u64,
    delay_count: u64,
    delay_sum: u128,
}

/// Computes samples of link directions from their cumulative counters.
#[derive(Clone, Debug)]
pub struct Sampler {
    interval: u64,
    start: u64,
    prev: HashMap<usize, Prev>,
}

impl Sampler {
    /// Sampler for intervals of `interval` ns (at least 1) from time 0.
    pub fn new(interval: u64) -> Sampler {
        Sampler::starting_at(interval, 0)
    }

    /// Sampler whose first interval starts at `start`. Counters before
    /// `start` are included in the first sample unless
    /// [`baseline`](Self::baseline) is called.
    pub fn starting_at(interval: u64, start: u64) -> Sampler {
        Sampler {
            interval: interval.max(1),
            start,
            prev: HashMap::new(),
        }
    }

    /// Takes the current counters of `link` as the baseline of direction
    /// `dir`, so that the first sample covers only what follows.
    pub fn baseline(&mut self, dir: usize, link: &LinkDirection) {
        let s = link.stats();
        self.prev.insert(
            dir,
            Prev {
                time: self.start,
                offered: s.offered_packets,
                delivered: s.delivered_packets,
                delivered_bytes: s.delivered_bytes,
                drops: s.drops,
                ecn_marked: s.ecn_marked,
                delay_count: s.delay.count(),
                delay_sum: s.delay.sum(),
            },
        );
    }

    /// Sampling interval (ns).
    pub fn interval(&self) -> u64 {
        self.interval
    }

    /// Samples direction `dir` (named `name`) at the end of the interval
    /// ending at `time` (the interval starts at the previous sample of the
    /// direction, or at the start). The direction should have been advanced
    /// to `time`. Resets the direction's interval peaks.
    pub fn sample(
        &mut self,
        time: u64,
        dir: usize,
        name: &str,
        link: &mut LinkDirection,
    ) -> Sample {
        let peaks = link.take_peaks();
        let s = link.stats();
        let start = self.start;
        let p = self.prev.entry(dir).or_insert_with(|| Prev {
            time: start,
            ..Prev::default()
        });
        let interval = time.saturating_sub(p.time).max(1);
        let mut drops = Drops::default();
        for (r, n) in s.drops.iter() {
            drops.add_n(r, n - p.drops.get(r));
        }
        let dc = s.delay.count() - p.delay_count;
        let ds = s.delay.sum() - p.delay_sum;
        let delivered_bytes = s.delivered_bytes - p.delivered_bytes;
        let out = Sample {
            time,
            interval,
            direction: name.to_string(),
            offered_packets: s.offered_packets - p.offered,
            delivered_packets: s.delivered_packets - p.delivered,
            delivered_bytes,
            throughput_bps: delivered_bytes as f64 * 8e9 / interval as f64,
            queue_packets: s.queue_packets,
            queue_bytes: s.queue_bytes,
            queue_max_packets: peaks.queue_packets,
            queue_max_bytes: peaks.queue_bytes,
            drops,
            ecn_marked: s.ecn_marked - p.ecn_marked,
            delay_mean_ns: if dc == 0 { 0 } else { (ds / dc as u128) as u64 },
            delay_max_ns: peaks.delay,
            down: s.down,
        };
        *p = Prev {
            time,
            offered: s.offered_packets,
            delivered: s.delivered_packets,
            delivered_bytes: s.delivered_bytes,
            drops: s.drops,
            ecn_marked: s.ecn_marked,
            delay_count: s.delay.count(),
            delay_sum: s.delay.sum(),
        };
        out
    }
}

/// Identifies a flow: protocol and source and destination socket addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FlowKey {
    /// Source address and port.
    pub src: SocketAddr,
    /// Destination address and port.
    pub dst: SocketAddr,
    /// Transport protocol.
    pub protocol: Protocol,
}

impl PartialOrd for Protocol {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Protocol {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.number().cmp(&o.number())
    }
}

impl FlowKey {
    /// Key of a packet.
    pub fn of(p: &Packet) -> FlowKey {
        FlowKey {
            src: p.src,
            dst: p.dst,
            protocol: p.protocol,
        }
    }
}

/// Counters of one flow.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FlowStats {
    /// Packets the source host sent into the network (offered to the first
    /// link).
    pub sent_packets: u64,
    /// Payload bytes of those packets.
    pub sent_bytes: u64,
    /// Packets delivered to a socket.
    pub delivered_packets: u64,
    /// Payload bytes delivered.
    pub delivered_bytes: u64,
    /// Packets dropped anywhere on the path, by reason.
    pub drops: Drops,
    /// Smallest one-way delay (send to arrival at the host) of a delivered
    /// packet (ns).
    pub delay_min: u64,
    /// Largest one-way delay (ns).
    pub delay_max: u64,
    /// Sum of the one-way delays (ns).
    pub delay_sum: u128,
}

impl FlowStats {
    /// Mean one-way delay of the delivered packets (ns; 0 if none).
    pub fn delay_mean(&self) -> u64 {
        if self.delivered_packets == 0 {
            0
        } else {
            (self.delay_sum / self.delivered_packets as u128) as u64
        }
    }

    /// Adds another flow's counters.
    pub fn merge(&mut self, o: &FlowStats) {
        if o.delivered_packets > 0 {
            self.delay_min = if self.delivered_packets == 0 {
                o.delay_min
            } else {
                self.delay_min.min(o.delay_min)
            };
        }
        self.sent_packets += o.sent_packets;
        self.sent_bytes += o.sent_bytes;
        self.delivered_packets += o.delivered_packets;
        self.delivered_bytes += o.delivered_bytes;
        self.drops.merge(&o.drops);
        self.delay_max = self.delay_max.max(o.delay_max);
        self.delay_sum += o.delay_sum;
    }
}

impl Serialize for FlowStats {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(None)?;
        m.serialize_entry("sent_packets", &self.sent_packets)?;
        m.serialize_entry("sent_bytes", &self.sent_bytes)?;
        m.serialize_entry("delivered_packets", &self.delivered_packets)?;
        m.serialize_entry("delivered_bytes", &self.delivered_bytes)?;
        m.serialize_entry("drops", &self.drops)?;
        m.serialize_entry("delay_min_ns", &self.delay_min)?;
        m.serialize_entry("delay_mean_ns", &self.delay_mean())?;
        m.serialize_entry("delay_max_ns", &self.delay_max)?;
        m.end()
    }
}

/// Default number of flows a [`FlowTable`] keeps individually.
pub const DEFAULT_FLOW_LIMIT: usize = 4096;

/// Per-flow counters with bounded memory: the first `limit` distinct flows
/// seen are kept individually; packets of further flows are added to one
/// `other` entry.
#[derive(Clone, Debug)]
pub struct FlowTable {
    flows: HashMap<FlowKey, FlowStats>,
    limit: usize,
    other: FlowStats,
}

impl Default for FlowTable {
    fn default() -> Self {
        FlowTable::new(DEFAULT_FLOW_LIMIT)
    }
}

/// One row of a flow report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FlowEntry {
    /// Source address and port.
    pub src: SocketAddr,
    /// Destination address and port.
    pub dst: SocketAddr,
    /// Counters.
    #[serde(flatten)]
    pub stats: FlowStats,
}

impl FlowTable {
    /// Table keeping at most `limit` flows individually.
    pub fn new(limit: usize) -> FlowTable {
        FlowTable {
            flows: HashMap::new(),
            limit,
            other: FlowStats::default(),
        }
    }

    fn entry(&mut self, p: &Packet) -> &mut FlowStats {
        self.entry_key(FlowKey::of(p))
    }

    fn entry_key(&mut self, k: FlowKey) -> &mut FlowStats {
        if self.flows.len() < self.limit || self.flows.contains_key(&k) {
            self.flows.entry(k).or_default()
        } else {
            &mut self.other
        }
    }

    /// A packet the source host sent into the network.
    pub fn sent(&mut self, p: &Packet) {
        let e = self.entry(p);
        e.sent_packets += 1;
        e.sent_bytes += p.payload.len() as u64;
    }

    /// A packet delivered to a socket at time `at`.
    pub fn delivered(&mut self, p: &Packet, at: u64) {
        self.record_delivery(
            FlowKey::of(p),
            p.payload.len() as u64,
            at.saturating_sub(p.sent_at),
        );
    }

    /// A delivery of `bytes` payload bytes after a one-way delay of
    /// `delay` ns.
    pub fn record_delivery(&mut self, k: FlowKey, bytes: u64, delay: u64) {
        let e = self.entry_key(k);
        let d = delay;
        e.delay_min = if e.delivered_packets == 0 {
            d
        } else {
            e.delay_min.min(d)
        };
        e.delay_max = e.delay_max.max(d);
        e.delay_sum += d as u128;
        e.delivered_packets += 1;
        e.delivered_bytes += bytes;
    }

    /// A packet dropped for `reason`.
    pub fn dropped(&mut self, p: &Packet, reason: DropReason) {
        self.entry(p).drops.add(reason);
    }

    /// A drop of a packet of flow `k`.
    pub fn record_drop(&mut self, k: FlowKey, reason: DropReason) {
        self.entry_key(k).drops.add(reason);
    }

    /// Adds another table (for example another worker's).
    pub fn merge(&mut self, o: &FlowTable) {
        for (k, v) in &o.flows {
            if self.flows.len() < self.limit || self.flows.contains_key(k) {
                self.flows.entry(*k).or_default().merge(v);
            } else {
                self.other.merge(v);
            }
        }
        self.other.merge(&o.other);
    }

    /// Number of flows kept individually.
    pub fn len(&self) -> usize {
        self.flows.len()
    }

    /// True if no packet was counted.
    pub fn is_empty(&self) -> bool {
        self.flows.is_empty() && self.other == FlowStats::default()
    }

    /// Counters of one flow.
    pub fn get(&self, k: &FlowKey) -> Option<&FlowStats> {
        self.flows.get(k)
    }

    /// Counters of the flows that did not fit.
    pub fn other(&self) -> &FlowStats {
        &self.other
    }

    /// The flows sorted by key.
    pub fn entries(&self) -> Vec<FlowEntry> {
        let mut v: Vec<(&FlowKey, &FlowStats)> = self.flows.iter().collect();
        v.sort_by_key(|(k, _)| **k);
        v.into_iter()
            .map(|(k, s)| FlowEntry {
                src: k.src,
                dst: k.dst,
                stats: s.clone(),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::HeaderSizes;
    use bytes::Bytes;

    fn pkt(src: &str, sent_at: u64) -> Packet {
        Packet::udp(
            src.parse().unwrap(),
            "10.0.0.9:9".parse().unwrap(),
            Bytes::from_static(b"abcd"),
            &HeaderSizes::default(),
            sent_at,
        )
    }

    #[test]
    fn flow_table_bounds_memory_and_merges() {
        let mut t = FlowTable::new(2);
        for port in 1..=3 {
            let p = pkt(&format!("10.0.0.1:{port}"), 10);
            t.sent(&p);
            t.delivered(&p, 25);
        }
        t.dropped(&pkt("10.0.0.1:1", 0), DropReason::Loss);
        assert_eq!(t.len(), 2);
        assert_eq!(t.other().sent_packets, 1);
        let e = t.entries();
        assert_eq!(e[0].stats.drops.get(DropReason::Loss), 1);
        assert_eq!(e[0].stats.delay_min, 15);
        let mut u = FlowTable::new(2);
        u.merge(&t);
        u.merge(&t);
        assert_eq!(u.entries()[1].stats.delivered_packets, 2);
        assert_eq!(u.other().delivered_bytes, 8);
    }
}
