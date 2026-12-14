//! Built-in traffic generators and sinks (sans-IO), flow reports, and the
//! virtual-time flow runner.
//!
//! Every generated datagram starts with a 24-byte header: magic `"GNS1"`
//! (u32), flow index (u32), sequence number (u64, from 0) and the sender's
//! send time in ns (u64), all big-endian. The rest of the payload is zero.

use crate::sim::Simulation;
use crate::stats::{Histogram, HistogramSummary, Snapshot};
use crate::topology::Topology;
use crate::units::{NANOS_PER_SEC, Rate, format_rate};
use bytes::{BufMut, Bytes, BytesMut};
use serde::Serialize;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

/// Length of the generator header in each payload.
pub const HEADER_LEN: usize = 24;
const MAGIC: u32 = 0x474E_5331;

/// Sending rate of a flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlowRate {
    /// Constant bit rate of IP packets (payload + UDP + IP headers), bit/s.
    Cbr(u64),
    /// As fast as possible. In virtual time: the rate of the first link
    /// direction (an error if it is unlimited).
    Max,
}

/// A traffic flow between two hosts.
#[derive(Clone, Debug, PartialEq)]
pub struct FlowSpec {
    /// Name used in reports.
    pub name: String,
    /// Sending host.
    pub from: String,
    /// Receiving host.
    pub to: String,
    /// Rate.
    pub rate: FlowRate,
    /// UDP payload bytes per datagram (at least [`HEADER_LEN`]).
    pub size: usize,
    /// Start time (ns from the beginning of the run).
    pub start: u64,
    /// Sending duration (ns); `None`: until the end of the run.
    pub duration: Option<u64>,
    /// Destination port; 0 picks `9000 + flow index`.
    pub port: u16,
    /// Use IPv6 addresses.
    pub ipv6: bool,
}

impl FlowSpec {
    /// A constant-rate flow with defaults: 1200-byte payloads, IPv4, whole run.
    pub fn cbr(from: &str, to: &str, rate: Rate) -> FlowSpec {
        FlowSpec {
            name: format!("{from}->{to}"),
            from: from.into(),
            to: to.into(),
            rate: match rate {
                Rate::Unlimited => FlowRate::Max,
                Rate::Bps(b) => FlowRate::Cbr(b),
            },
            size: 1200,
            start: 0,
            duration: None,
            port: 0,
            ipv6: false,
        }
    }

    /// Checks the values.
    pub fn validate(&self) -> Result<(), String> {
        if self.size < HEADER_LEN {
            return Err(format!(
                "flow '{}': size {} is below the {HEADER_LEN}-byte generator header",
                self.name, self.size
            ));
        }
        if self.size > 65_507 {
            return Err(format!(
                "flow '{}': size {} exceeds a UDP datagram",
                self.name, self.size
            ));
        }
        if self.from == self.to {
            return Err(format!(
                "flow '{}': source and destination are the same host",
                self.name
            ));
        }
        Ok(())
    }

    /// Human description of the rate.
    pub fn rate_label(&self) -> String {
        match self.rate {
            FlowRate::Cbr(b) => format_rate(b),
            FlowRate::Max => "max".into(),
        }
    }
}

/// Writes the generator header into the first [`HEADER_LEN`] bytes.
pub fn encode_payload(size: usize, flow: u32, seq: u64, sent: u64) -> Bytes {
    let mut b = BytesMut::with_capacity(size);
    b.put_u32(MAGIC);
    b.put_u32(flow);
    b.put_u64(seq);
    b.put_u64(sent);
    b.resize(size.max(HEADER_LEN), 0);
    b.freeze()
}

/// Reads the generator header: (flow, sequence, send time).
pub fn decode_payload(p: &[u8]) -> Option<(u32, u64, u64)> {
    if p.len() < HEADER_LEN || u32::from_be_bytes(p[0..4].try_into().ok()?) != MAGIC {
        return None;
    }
    Some((
        u32::from_be_bytes(p[4..8].try_into().ok()?),
        u64::from_be_bytes(p[8..16].try_into().ok()?),
        u64::from_be_bytes(p[16..24].try_into().ok()?),
    ))
}

/// Exact pacing: send times `start + k * bits * 1e9 / rate`, with the
/// remainder of each division carried so that the long-run rate is exact.
#[derive(Clone, Debug)]
pub struct Pacer {
    bits: u128,
    rate: u128,
    carry: u128,
    next: u64,
    end: u64,
}

impl Pacer {
    /// Pacer for packets of `ip_size` bytes at `rate` bit/s, sending in
    /// `[start, end)`.
    pub fn new(ip_size: u64, rate: u64, start: u64, end: u64) -> Pacer {
        Pacer {
            bits: ip_size as u128 * 8,
            rate: rate.max(1) as u128,
            carry: 0,
            next: start,
            end,
        }
    }

    /// Next send time, if before the end.
    pub fn next(&self) -> Option<u64> {
        (self.next < self.end).then_some(self.next)
    }

    /// Moves to the following send time.
    pub fn advance(&mut self) {
        let num = self.bits * NANOS_PER_SEC as u128 + self.carry;
        self.carry = num % self.rate;
        self.next += (num / self.rate) as u64;
    }
}

/// Receiver-side accounting of one flow.
#[derive(Clone, Debug, Default)]
pub struct FlowSink {
    ip_overhead: u64,
    received: u64,
    received_bytes: u64,
    first_bytes: u64,
    duplicates: u64,
    reordered: u64,
    malformed: u64,
    next_expected: u64,
    seen: Vec<u64>,
    first_rx: Option<u64>,
    last_rx: u64,
    latency: Histogram,
    rx_lateness: Histogram,
}

impl FlowSink {
    /// New sink; `ip_overhead` is IP + UDP header bytes (for IP-level rates).
    pub fn new(ip_overhead: u64) -> FlowSink {
        FlowSink {
            ip_overhead,
            ..FlowSink::default()
        }
    }

    /// Accounts one datagram received at `rx_time`. `arrival` is the
    /// modelled arrival time (equal to `rx_time` in virtual time).
    pub fn on_datagram(&mut self, payload: &[u8], rx_time: u64, arrival: u64) {
        let Some((_, seq, sent)) = decode_payload(payload) else {
            self.malformed += 1;
            return;
        };
        let word = (seq / 64) as usize;
        if word >= self.seen.len() {
            self.seen.resize(word + 1, 0);
        }
        let bit = 1u64 << (seq % 64);
        if self.seen[word] & bit != 0 {
            self.duplicates += 1;
            return;
        }
        self.seen[word] |= bit;
        if seq < self.next_expected {
            self.reordered += 1;
        } else {
            self.next_expected = seq + 1;
        }
        let ip = payload.len() as u64 + self.ip_overhead;
        if self.first_rx.is_none() {
            self.first_rx = Some(rx_time);
            self.first_bytes = ip;
        }
        self.received += 1;
        self.received_bytes += ip;
        self.last_rx = self.last_rx.max(rx_time);
        self.latency.record(rx_time.saturating_sub(sent));
        self.rx_lateness.record(rx_time.saturating_sub(arrival));
    }

    /// Unique datagrams received.
    pub fn received(&self) -> u64 {
        self.received
    }

    /// One-way latency histogram (ns).
    pub fn latency(&self) -> &Histogram {
        &self.latency
    }

    /// Builds the report. `sent` and `sent_bytes` (IP bytes) come from the
    /// source; `send_window` is the time between the first and last send.
    pub fn report(
        &self,
        spec: &FlowSpec,
        sent: u64,
        sent_bytes: u64,
        send_window: u64,
        real_time: bool,
    ) -> FlowReport {
        let rate = |bytes: u64, window: u64| {
            if window == 0 {
                0.0
            } else {
                bytes as f64 * 8.0 * 1e9 / window as f64
            }
        };
        let per_packet = sent_bytes.checked_div(sent).unwrap_or(0);
        let lost = sent.saturating_sub(self.received);
        let rx_window = self.first_rx.map_or(0, |f| self.last_rx - f);
        FlowReport {
            name: spec.name.clone(),
            from: spec.from.clone(),
            to: spec.to.clone(),
            payload_size: spec.size,
            offered: spec.rate_label(),
            sent,
            received: self.received,
            lost,
            loss_ratio: if sent > 0 {
                lost as f64 / sent as f64
            } else {
                0.0
            },
            duplicates: self.duplicates,
            reordered: self.reordered,
            malformed: self.malformed,
            tx_rate_bps: rate(sent_bytes.saturating_sub(per_packet), send_window),
            rx_rate_bps: rate(
                self.received_bytes.saturating_sub(self.first_bytes),
                rx_window,
            ),
            latency: self.latency.summary(),
            rx_lateness: real_time.then(|| self.rx_lateness.summary()),
        }
    }
}

/// Result of one flow.
#[derive(Clone, Debug, Serialize)]
pub struct FlowReport {
    /// Flow name.
    pub name: String,
    /// Sending host.
    pub from: String,
    /// Receiving host.
    pub to: String,
    /// UDP payload size.
    pub payload_size: usize,
    /// Offered rate label.
    pub offered: String,
    /// Datagrams sent.
    pub sent: u64,
    /// Unique datagrams received.
    pub received: u64,
    /// `sent - received`.
    pub lost: u64,
    /// `lost / sent`.
    pub loss_ratio: f64,
    /// Extra copies received.
    pub duplicates: u64,
    /// Datagrams received after a higher sequence number (RFC 4737 sense).
    pub reordered: u64,
    /// Datagrams without a valid generator header (for example corrupted
    /// with `udp_checksum = false`).
    pub malformed: u64,
    /// IP-level sending rate over the send window, bit/s.
    pub tx_rate_bps: f64,
    /// IP-level receive rate over the receive window, bit/s.
    pub rx_rate_bps: f64,
    /// One-way latency, ns.
    pub latency: HistogramSummary,
    /// Real time only: receive time minus modelled arrival time, ns.
    pub rx_lateness: Option<HistogramSummary>,
}

/// A source of a flow: pacing and payload generation.
#[derive(Clone, Debug)]
pub struct FlowSource {
    index: u32,
    size: usize,
    ip_size: u64,
    pacer: Pacer,
    seq: u64,
    first_send: Option<u64>,
    last_send: u64,
}

impl FlowSource {
    /// Source of flow `index` with IP packets of `ip_size` bytes.
    pub fn new(index: u32, size: usize, ip_size: u64, pacer: Pacer) -> FlowSource {
        FlowSource {
            index,
            size,
            ip_size,
            pacer,
            seq: 0,
            first_send: None,
            last_send: 0,
        }
    }

    /// Index of the flow (written into every payload).
    pub fn flow_index(&self) -> u32 {
        self.index
    }

    /// Next send time.
    pub fn next_send(&self) -> Option<u64> {
        self.pacer.next()
    }

    /// Payload of the next datagram, stamped with `now`; advances the pacer.
    pub fn next_payload(&mut self, now: u64) -> Bytes {
        let p = encode_payload(self.size, self.index, self.seq, now);
        self.seq += 1;
        self.first_send.get_or_insert(now);
        self.last_send = now;
        self.pacer.advance();
        p
    }

    /// Datagrams generated.
    pub fn sent(&self) -> u64 {
        self.seq
    }

    /// IP bytes generated.
    pub fn sent_bytes(&self) -> u64 {
        self.seq * self.ip_size
    }

    /// Time between the first and the last send.
    pub fn send_window(&self) -> u64 {
        self.first_send.map_or(0, |f| self.last_send - f)
    }
}

/// Resolved endpoints of a flow.
#[derive(Clone, Debug)]
pub struct FlowEndpoints {
    /// Sending host id.
    pub from: usize,
    /// Receiving host id.
    pub to: usize,
    /// Destination socket address.
    pub dst: SocketAddr,
    /// Address the source socket binds (unspecified, ephemeral port).
    pub bind: SocketAddr,
    /// IP size of each datagram.
    pub ip_size: u64,
    /// IP + UDP header bytes.
    pub ip_overhead: u64,
}

/// Resolves the hosts and addresses of flow number `index`.
pub fn resolve_flow(
    topo: &Topology,
    spec: &FlowSpec,
    index: usize,
) -> Result<FlowEndpoints, String> {
    spec.validate()?;
    let host = |name: &str| {
        topo.node_id(name)
            .ok_or_else(|| format!("flow '{}': unknown host '{name}'", spec.name))
    };
    let (from, to) = (host(&spec.from)?, host(&spec.to)?);
    let dst_ip = topo
        .node_addrs(to)
        .find(|a| a.is_ipv6() == spec.ipv6)
        .ok_or_else(|| {
            format!(
                "flow '{}': host '{}' has no {} address",
                spec.name,
                spec.to,
                if spec.ipv6 { "IPv6" } else { "IPv4" }
            )
        })?;
    let port = if spec.port == 0 {
        9000 + index as u16
    } else {
        spec.port
    };
    let unspec = if spec.ipv6 {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    } else {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    };
    let ip_size = topo.settings.headers.ip_size(spec.ipv6, spec.size) as u64;
    Ok(FlowEndpoints {
        from,
        to,
        dst: SocketAddr::new(dst_ip, port),
        bind: SocketAddr::new(unspec, 0),
        ip_size,
        ip_overhead: ip_size - spec.size as u64,
    })
}

/// Result of a virtual-time run.
#[derive(Clone, Debug)]
pub struct VirtualRun {
    /// One report per flow.
    pub reports: Vec<FlowReport>,
    /// Counters at the end.
    pub snapshot: Snapshot,
    /// Virtual time when the network became idle.
    pub end: u64,
}

/// Runs `flows` for `duration` ns of virtual time, then lets the network
/// drain until idle.
pub fn run_virtual(
    topo: Arc<Topology>,
    flows: &[FlowSpec],
    duration: u64,
) -> Result<VirtualRun, String> {
    let mut sim = Simulation::new(topo.clone());
    let mut sources = Vec::new();
    let mut sinks = Vec::new();
    for (i, spec) in flows.iter().enumerate() {
        let ep = resolve_flow(&topo, spec, i)?;
        let rx = sim
            .bind(&spec.to, SocketAddr::new(ep.bind.ip(), ep.dst.port()))
            .map_err(|e| format!("flow '{}': {e}", spec.name))?;
        let tx = sim
            .bind(&spec.from, ep.bind)
            .map_err(|e| format!("flow '{}': {e}", spec.name))?;
        let rate = match spec.rate {
            FlowRate::Cbr(b) => b,
            FlowRate::Max => {
                let d = topo
                    .route(ep.from, ep.dst.ip())
                    .ok_or_else(|| format!("flow '{}': no route", spec.name))?;
                topo.dir_params(d).rate.as_bps().ok_or_else(|| {
                    format!(
                        "flow '{}': rate \"max\" in virtual time needs a rate on the first link",
                        spec.name
                    )
                })?
            }
        };
        let end = spec
            .duration
            .map_or(duration, |d| (spec.start + d).min(duration));
        let pacer = Pacer::new(ep.ip_size, rate, spec.start, end);
        sources.push((
            tx,
            FlowSource::new(i as u32, spec.size, ep.ip_size, pacer),
            ep.dst,
        ));
        sinks.push((rx, FlowSink::new(ep.ip_overhead)));
    }
    let drain = |sim: &mut Simulation, sinks: &mut Vec<(crate::sim::SocketId, FlowSink)>| {
        for (s, sink) in sinks.iter_mut() {
            while let Some(d) = sim.recv(*s) {
                sink.on_datagram(&d.payload, d.arrival, d.arrival);
            }
        }
    };
    loop {
        let next = sources.iter().filter_map(|(_, s, _)| s.next_send()).min();
        let Some(t) = next else { break };
        sim.run_until(t);
        drain(&mut sim, &mut sinks);
        for (tx, src, dst) in sources.iter_mut() {
            while src.next_send() == Some(t) {
                let payload = src.next_payload(t);
                // A failed send (no route) is counted on the socket.
                let _ = sim.send(*tx, *dst, payload);
            }
        }
    }
    sim.run_until(duration);
    let end = sim.run_until_idle();
    drain(&mut sim, &mut sinks);
    let reports = flows
        .iter()
        .zip(sources.iter().zip(sinks.iter()))
        .map(|(spec, ((_, src, _), (_, sink)))| {
            sink.report(spec, src.sent(), src.sent_bytes(), src.send_window(), false)
        })
        .collect();
    Ok(VirtualRun {
        reports,
        snapshot: sim.snapshot(),
        end,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_round_trip() {
        let p = encode_payload(100, 3, 42, 123_456);
        assert_eq!(p.len(), 100);
        assert_eq!(decode_payload(&p), Some((3, 42, 123_456)));
        assert_eq!(decode_payload(&p[..10]), None);
        assert_eq!(decode_payload(&[0u8; 30]), None);
    }

    #[test]
    fn pacer_is_exact() {
        // 1228-byte IP packets at 1 Gbit/s: 9824 ns each, exactly.
        let mut p = Pacer::new(1228, 1_000_000_000, 0, u64::MAX);
        for _ in 0..1000 {
            p.advance();
        }
        assert_eq!(p.next(), Some(9_824_000));
        // 1000-byte packets at 3 bit/s: carries the remainder.
        let mut p = Pacer::new(1000, 3, 0, u64::MAX);
        for _ in 0..3 {
            p.advance();
        }
        assert_eq!(p.next(), Some(8000 * NANOS_PER_SEC));
    }

    #[test]
    fn sink_counts_reordering_and_duplicates() {
        let mut s = FlowSink::new(28);
        for seq in [0u64, 1, 3, 2, 3, 5, 4] {
            s.on_datagram(&encode_payload(50, 0, seq, 0), 10, 10);
        }
        assert_eq!(s.received, 6);
        assert_eq!(s.duplicates, 1);
        assert_eq!(s.reordered, 2); // 2 after 3, 4 after 5
    }
}
