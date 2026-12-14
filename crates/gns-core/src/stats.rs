//! Counters, drop reasons, histograms and snapshots.

use serde::ser::{SerializeMap, SerializeStruct};
use serde::{Serialize, Serializer};
use std::fmt;

/// Why a packet was dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DropReason {
    /// Egress queue full (link direction).
    QueueFull,
    /// Dropped by the queue discipline's active queue management (CoDel)
    /// when the packet was selected for transmission.
    Aqm,
    /// IP size above the direction's MTU.
    MtuExceeded,
    /// Selected by the loss model.
    Loss,
    /// Safety bound of bytes in propagation reached.
    InFlightLimit,
    /// The link was down: the packet was queued or in propagation when it
    /// went down, or was offered while it was down.
    LinkDown,
    /// The simulator could not keep up (real time: worker inbox full).
    Overload,
    /// No route to the destination.
    NoRoute,
    /// Hop limit reached zero at a router.
    HopLimitExceeded,
    /// A host received a packet not addressed to it.
    NotLocal,
    /// No socket bound to the destination (or destination is a router).
    NoSocket,
    /// Corrupted datagram discarded by the receiving host's UDP checksum.
    Checksum,
    /// Socket receive buffer full.
    RxBufferFull,
}

impl DropReason {
    /// All reasons, in index order.
    pub const ALL: [DropReason; 13] = [
        DropReason::QueueFull,
        DropReason::Aqm,
        DropReason::MtuExceeded,
        DropReason::Loss,
        DropReason::InFlightLimit,
        DropReason::LinkDown,
        DropReason::Overload,
        DropReason::NoRoute,
        DropReason::HopLimitExceeded,
        DropReason::NotLocal,
        DropReason::NoSocket,
        DropReason::Checksum,
        DropReason::RxBufferFull,
    ];

    /// Stable snake-case name.
    pub fn name(self) -> &'static str {
        match self {
            DropReason::QueueFull => "queue_full",
            DropReason::Aqm => "aqm",
            DropReason::MtuExceeded => "mtu_exceeded",
            DropReason::Loss => "loss",
            DropReason::InFlightLimit => "in_flight_limit",
            DropReason::LinkDown => "link_down",
            DropReason::Overload => "overload",
            DropReason::NoRoute => "no_route",
            DropReason::HopLimitExceeded => "hop_limit_exceeded",
            DropReason::NotLocal => "not_local",
            DropReason::NoSocket => "no_socket",
            DropReason::Checksum => "checksum",
            DropReason::RxBufferFull => "rx_buffer_full",
        }
    }

    fn index(self) -> usize {
        self as usize
    }

    /// Parses a name produced by [`name`](Self::name).
    pub fn from_name(s: &str) -> Option<DropReason> {
        DropReason::ALL.iter().copied().find(|r| r.name() == s)
    }

    /// True for reasons counted by link directions (the model's own
    /// losses), false for node, socket and simulator reasons.
    pub fn is_link(self) -> bool {
        matches!(
            self,
            DropReason::QueueFull
                | DropReason::Aqm
                | DropReason::MtuExceeded
                | DropReason::Loss
                | DropReason::InFlightLimit
                | DropReason::LinkDown
        )
    }
}

impl fmt::Display for DropReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Drop counters by reason. Serialised, and printed with `{:?}`, as a map
/// of the non-zero reasons.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Drops([u64; DropReason::ALL.len()]);

impl std::fmt::Debug for Drops {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(self.iter().map(|(r, n)| (r.name(), n)))
            .finish()
    }
}

impl Drops {
    /// Counts one drop.
    pub fn add(&mut self, r: DropReason) {
        self.0[r.index()] += 1;
    }
    /// Counts `n` drops.
    pub fn add_n(&mut self, r: DropReason, n: u64) {
        self.0[r.index()] += n;
    }
    /// Drops for one reason.
    pub fn get(&self, r: DropReason) -> u64 {
        self.0[r.index()]
    }
    /// Total over all reasons.
    pub fn total(&self) -> u64 {
        self.0.iter().sum()
    }
    /// Adds another set of counters.
    pub fn merge(&mut self, o: &Drops) {
        for (a, b) in self.0.iter_mut().zip(o.0.iter()) {
            *a += b;
        }
    }
    /// Non-zero (reason, count) pairs.
    pub fn iter(&self) -> impl Iterator<Item = (DropReason, u64)> + '_ {
        DropReason::ALL
            .iter()
            .map(|&r| (r, self.get(r)))
            .filter(|(_, n)| *n > 0)
    }
}

impl Serialize for Drops {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(None)?;
        for (r, n) in self.iter() {
            m.serialize_entry(r.name(), &n)?;
        }
        m.end()
    }
}

const SUB_BITS: u32 = 7;
const SUB: usize = 1 << SUB_BITS; // 128 sub-buckets per power of two
const EXACT_BITS: u32 = SUB_BITS + 1;
const EXACT: u64 = 1 << EXACT_BITS; // values below 256 are recorded exactly
#[cfg(test)]
const BUCKETS: usize = EXACT as usize + (64 - EXACT_BITS as usize) * SUB;

/// Log-linear histogram of `u64` values (nanoseconds in practice).
///
/// Values below 256 are exact; larger values fall in buckets whose width is
/// at most 1/128 of their lower bound, so a percentile (a bucket midpoint)
/// is within 0.4 % of the true value. Count, sum, minimum and maximum are
/// exact. Memory grows with the largest value recorded: 8 bytes per bucket,
/// about 24 KiB for values up to one second.
#[derive(Clone, Default)]
pub struct Histogram {
    buckets: Vec<u64>,
    count: u64,
    sum: u128,
    min: u64,
    max: u64,
}

impl PartialEq for Histogram {
    fn eq(&self, o: &Histogram) -> bool {
        let trim = |b: &[u64]| {
            let n = b.iter().rposition(|&x| x != 0).map_or(0, |i| i + 1);
            b[..n].to_vec()
        };
        self.count == o.count
            && self.sum == o.sum
            && self.min() == o.min()
            && self.max == o.max
            && trim(&self.buckets) == trim(&o.buckets)
    }
}

impl Eq for Histogram {}

impl fmt::Debug for Histogram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Histogram")
            .field("count", &self.count)
            .field("min", &self.min())
            .field("max", &self.max())
            .finish()
    }
}

fn bucket_of(v: u64) -> usize {
    if v < EXACT {
        v as usize
    } else {
        let e = 63 - v.leading_zeros(); // >= EXACT_BITS
        let shift = e - SUB_BITS;
        let m = (v >> shift) as usize; // in [SUB, 2 * SUB)
        EXACT as usize + (e - EXACT_BITS) as usize * SUB + (m - SUB)
    }
}

/// Inclusive range of values in bucket `b`.
fn bucket_range(b: usize) -> (u64, u64) {
    if b < EXACT as usize {
        (b as u64, b as u64)
    } else {
        let i = b - EXACT as usize;
        let e = EXACT_BITS + (i / SUB) as u32;
        let m = (SUB + i % SUB) as u64;
        let shift = e - SUB_BITS;
        let lo = m << shift;
        let hi = lo.saturating_add((1u64 << shift) - 1);
        (lo, hi)
    }
}

impl Histogram {
    /// Empty histogram.
    pub fn new() -> Histogram {
        Histogram::default()
    }

    /// Records one value.
    pub fn record(&mut self, v: u64) {
        self.record_n(v, 1);
    }

    /// Records `n` occurrences of a value.
    pub fn record_n(&mut self, v: u64, n: u64) {
        if n == 0 {
            return;
        }
        let b = bucket_of(v);
        if b >= self.buckets.len() {
            self.buckets.resize(b + 1, 0);
        }
        self.buckets[b] += n;
        self.min = if self.count == 0 { v } else { self.min.min(v) };
        self.max = self.max.max(v);
        self.count += n;
        self.sum += v as u128 * n as u128;
    }

    /// Number of values.
    pub fn count(&self) -> u64 {
        self.count
    }
    /// Smallest value (0 if empty).
    pub fn min(&self) -> u64 {
        if self.count == 0 { 0 } else { self.min }
    }
    /// Largest value (0 if empty).
    pub fn max(&self) -> u64 {
        self.max
    }
    /// Exact sum of the recorded values.
    pub fn sum(&self) -> u128 {
        self.sum
    }

    /// Arithmetic mean (0 if empty).
    pub fn mean(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.sum as f64 / self.count as f64
        }
    }

    /// Value at quantile `q` in `[0, 1]`: the midpoint of the bucket holding
    /// the `ceil(q * count)`-th smallest value, clamped to the exact minimum
    /// and maximum. The first and last ranks return the exact minimum and
    /// maximum.
    pub fn quantile(&self, q: f64) -> u64 {
        if self.count == 0 {
            return 0;
        }
        let rank = ((q.clamp(0.0, 1.0) * self.count as f64).ceil() as u64).max(1);
        if rank == 1 {
            return self.min;
        }
        if rank >= self.count {
            return self.max;
        }
        let mut seen = 0;
        for (b, &n) in self.buckets.iter().enumerate() {
            seen += n;
            if seen >= rank {
                let (lo, hi) = bucket_range(b);
                let mid = lo + (hi - lo) / 2;
                return mid.clamp(self.min, self.max);
            }
        }
        self.max
    }

    /// Adds all values of another histogram.
    pub fn merge(&mut self, o: &Histogram) {
        if o.count == 0 {
            return;
        }
        if self.count == 0 {
            *self = o.clone();
            return;
        }
        if o.buckets.len() > self.buckets.len() {
            self.buckets.resize(o.buckets.len(), 0);
        }
        for (a, b) in self.buckets.iter_mut().zip(o.buckets.iter()) {
            *a += b;
        }
        self.count += o.count;
        self.sum += o.sum;
        self.min = self.min.min(o.min);
        self.max = self.max.max(o.max);
    }

    /// Summary used for serialisation and reports.
    pub fn summary(&self) -> HistogramSummary {
        HistogramSummary {
            count: self.count,
            min: self.min(),
            mean: self.mean().round() as u64,
            p50: self.quantile(0.5),
            p90: self.quantile(0.9),
            p99: self.quantile(0.99),
            p999: self.quantile(0.999),
            max: self.max(),
        }
    }

    /// Fraction of recorded values strictly greater than `v` (bucket
    /// resolution: values in the same bucket as `v` count as not greater).
    pub fn fraction_above(&self, v: u64) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let b = bucket_of(v);
        let above: u64 = self.buckets.get(b + 1..).map_or(0, |r| r.iter().sum());
        above as f64 / self.count as f64
    }
}

impl Serialize for Histogram {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.summary().serialize(s)
    }
}

/// Summary of a histogram; all values in the histogram's unit (ns).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct HistogramSummary {
    /// Number of values.
    pub count: u64,
    /// Exact minimum.
    pub min: u64,
    /// Mean, rounded.
    pub mean: u64,
    /// Median.
    pub p50: u64,
    /// 90th percentile.
    pub p90: u64,
    /// 99th percentile.
    pub p99: u64,
    /// 99.9th percentile.
    pub p999: u64,
    /// Exact maximum.
    pub max: u64,
}

/// Counters of one link direction.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DirectionStats {
    /// Packets offered to the direction.
    pub offered_packets: u64,
    /// IP bytes offered.
    pub offered_bytes: u64,
    /// Packets whose transmission started.
    pub transmitted_packets: u64,
    /// IP bytes whose transmission started.
    pub transmitted_bytes: u64,
    /// Packets released at the far end (including duplicate copies).
    pub delivered_packets: u64,
    /// IP bytes released at the far end.
    pub delivered_bytes: u64,
    /// Drops by reason.
    pub drops: Drops,
    /// Extra copies created by duplication.
    pub duplicated: u64,
    /// Packets with a flipped bit.
    pub corrupted: u64,
    /// Packets held back by the reordering stage.
    pub reordered: u64,
    /// Packets marked CE by the queue discipline instead of being dropped.
    pub ecn_marked: u64,
    /// Packets waiting in the queue now.
    pub queue_packets: u64,
    /// Frame bytes waiting in the queue now.
    pub queue_bytes: u64,
    /// Largest number of packets ever waiting.
    pub queue_max_packets: u64,
    /// Largest number of frame bytes ever waiting.
    pub queue_max_bytes: u64,
    /// Packets in propagation now.
    pub in_flight_packets: u64,
    /// Frame bytes in propagation now.
    pub in_flight_bytes: u64,
    /// Packets admitted later than their logical time (real time only).
    pub late_admissions: u64,
    /// Parameter or link-state changes applied later than their scheduled
    /// time (real time only).
    pub late_changes: u64,
    /// True while the link direction is down.
    pub down: bool,
    /// Modelled one-way delay of delivered packets: arrival minus offer time.
    pub delay: Histogram,
    /// Real time: release time minus modelled arrival time.
    pub release_error: Histogram,
    /// Real time: how much later than its logical time a packet was admitted.
    pub admission_lag: Histogram,
}

/// Counters of one node.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct NodeStats {
    /// Packets that arrived on an interface.
    pub received: u64,
    /// Packets forwarded to another interface (routers).
    pub forwarded: u64,
    /// Packets delivered to a local socket.
    pub delivered: u64,
    /// Packets originated by local sockets.
    pub originated: u64,
    /// Drops by reason.
    pub drops: Drops,
}

impl NodeStats {
    /// Adds another set of counters.
    pub fn merge(&mut self, o: &NodeStats) {
        self.received += o.received;
        self.forwarded += o.forwarded;
        self.delivered += o.delivered;
        self.originated += o.originated;
        self.drops.merge(&o.drops);
    }
}

/// Counters of one socket.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SocketStats {
    /// Datagrams accepted by send calls (including those dropped afterwards
    /// on the socket's own account, see `drops`).
    pub tx_packets: u64,
    /// Payload bytes accepted by send calls.
    pub tx_bytes: u64,
    /// Datagrams queued for the application.
    pub rx_packets: u64,
    /// Payload bytes queued for the application.
    pub rx_bytes: u64,
    /// Datagrams dropped at this socket, by reason: `rx_buffer_full`
    /// (receive), `overload` and `no_route` (send).
    pub drops: Drops,
    /// Send calls rejected with an error (closed socket, address family
    /// mismatch, no source address).
    pub send_errors: u64,
}

impl SocketStats {
    /// Adds another socket's counters.
    pub fn merge(&mut self, o: &SocketStats) {
        self.tx_packets += o.tx_packets;
        self.tx_bytes += o.tx_bytes;
        self.rx_packets += o.rx_packets;
        self.rx_bytes += o.rx_bytes;
        self.drops.merge(&o.drops);
        self.send_errors += o.send_errors;
    }
}

/// One direction in a snapshot.
#[derive(Clone, Debug, Serialize)]
pub struct DirectionSnapshot {
    /// `"a->b"` with node names.
    pub name: String,
    /// Counters.
    #[serde(flatten)]
    pub stats: DirectionStats,
}

/// One link in a snapshot.
#[derive(Clone, Debug, Serialize)]
pub struct LinkSnapshot {
    /// Link name.
    pub name: String,
    /// Both directions, a->b first.
    pub directions: Vec<DirectionSnapshot>,
}

/// One node in a snapshot.
#[derive(Clone, Debug, Serialize)]
pub struct NodeSnapshot {
    /// Node name.
    pub name: String,
    /// `"host"` or `"router"`.
    pub kind: &'static str,
    /// Counters.
    #[serde(flatten)]
    pub stats: NodeStats,
    /// Sum of the counters of this host's closed sockets (closed sockets
    /// leave [`Snapshot::sockets`]).
    pub closed_sockets: SocketStats,
}

/// One socket in a snapshot.
#[derive(Clone, Debug, Serialize)]
pub struct SocketSnapshot {
    /// Host name.
    pub host: String,
    /// Bound address.
    pub local_addr: String,
    /// Counters.
    #[serde(flatten)]
    pub stats: SocketStats,
}

/// A point-in-time copy of all counters.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// Time of the snapshot (ns since start).
    pub time: u64,
    /// Links.
    pub links: Vec<LinkSnapshot>,
    /// Nodes.
    pub nodes: Vec<NodeSnapshot>,
    /// Open sockets. A closed socket's counters are added to its host's
    /// `closed_sockets` total.
    pub sockets: Vec<SocketSnapshot>,
}

impl Serialize for Snapshot {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut st = s.serialize_struct("Snapshot", 4)?;
        st.serialize_field("time_ns", &self.time)?;
        st.serialize_field("links", &self.links)?;
        st.serialize_field("nodes", &self.nodes)?;
        st.serialize_field("sockets", &self.sockets)?;
        st.end()
    }
}

impl Snapshot {
    /// Finds a direction by its `"a->b"` name.
    pub fn direction(&self, name: &str) -> Option<&DirectionStats> {
        self.links
            .iter()
            .flat_map(|l| l.directions.iter())
            .find(|d| d.name == name)
            .map(|d| &d.stats)
    }

    /// Finds a node by name.
    pub fn node(&self, name: &str) -> Option<&NodeStats> {
        self.nodes.iter().find(|n| n.name == name).map(|n| &n.stats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_bounds_are_consistent() {
        for v in (0..10_000u64).chain([u64::MAX, u64::MAX / 3, 1 << 40, (1 << 40) - 1]) {
            let b = bucket_of(v);
            let (lo, hi) = bucket_range(b);
            assert!(lo <= v && v <= hi, "v={v} b={b} lo={lo} hi={hi}");
            if v >= EXACT {
                assert!((hi - lo + 1) as f64 / lo as f64 <= 1.0 / 128.0 + 1e-12);
            }
        }
        assert_eq!(bucket_of(u64::MAX), BUCKETS - 1);
    }

    #[test]
    fn quantiles() {
        let mut h = Histogram::new();
        for v in 1..=1000u64 {
            h.record(v * 1000);
        }
        assert_eq!(h.count(), 1000);
        assert_eq!(h.min(), 1000);
        assert_eq!(h.max(), 1_000_000);
        let p50 = h.quantile(0.5) as f64;
        assert!((p50 - 500_000.0).abs() / 500_000.0 < 0.004, "{p50}");
        let p99 = h.quantile(0.99) as f64;
        assert!((p99 - 990_000.0).abs() / 990_000.0 < 0.004, "{p99}");
        assert_eq!(h.quantile(1.0), 1_000_000);
        assert_eq!(h.quantile(0.0), 1000);
        let mut h2 = Histogram::new();
        h2.record(5);
        h2.merge(&h);
        assert_eq!(h2.count(), 1001);
        assert_eq!(h2.min(), 5);
    }

    #[test]
    fn drops_serialize_non_zero_only() {
        let mut d = Drops::default();
        d.add(DropReason::Loss);
        d.add_n(DropReason::QueueFull, 3);
        assert_eq!(d.total(), 4);
        let json = serde_json::to_string(&d).unwrap();
        assert_eq!(json, r#"{"queue_full":3,"loss":1}"#);
        assert_eq!(format!("{d:?}"), r#"{"queue_full": 3, "loss": 1}"#);
        assert_eq!(format!("{:?}", Drops::default()), "{}");
    }
}
