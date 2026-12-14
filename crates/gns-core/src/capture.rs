//! Packet capture: the capture hook and a pcapng writer that synthesizes
//! IPv4/IPv6 and UDP headers so that captures open in Wireshark.

use crate::packet::Packet;
use std::collections::HashMap;
use std::io::{self, Write};
use std::net::SocketAddr;

/// Where packets are captured.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CapturePoint {
    /// A link direction: packets as released at its far end.
    Direction(crate::topology::DirId),
    /// A host: packets it sends and packets that arrive at it.
    Host(crate::topology::NodeId),
}

impl CapturePoint {
    /// Number passed as `point` to [`CaptureSink`]: the direction id, or
    /// the number of directions plus the node id.
    pub fn id(self, directions: usize) -> usize {
        match self {
            CapturePoint::Direction(d) => d,
            CapturePoint::Host(n) => directions + n,
        }
    }

    /// Parses `"a->b"`, `"<link>:a->b"` (directions) or a host name.
    pub fn parse(topo: &crate::topology::Topology, s: &str) -> Result<CapturePoint, String> {
        if let Some(d) = topo.find_direction(s) {
            return Ok(CapturePoint::Direction(d));
        }
        match topo.node_id(s) {
            Some(n) if topo.nodes[n].kind == crate::topology::NodeKind::Host => {
                Ok(CapturePoint::Host(n))
            }
            Some(_) => Err(format!(
                "'{s}' is a router; capture on its link directions (\"{s}->next\")"
            )),
            None => Err(format!("no direction or host named '{s}'")),
        }
    }

    /// Display name: the direction name or the host name.
    pub fn name(self, topo: &crate::topology::Topology) -> String {
        match self {
            CapturePoint::Direction(d) => topo.dir_name(d),
            CapturePoint::Host(n) => topo.nodes[n].name.clone(),
        }
    }
}

/// Direction of a packet at a host capture point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureDirection {
    /// Released by a link direction at its far end (direction points).
    Release,
    /// Sent by the host (host points, at the send time).
    Outbound,
    /// Received by the host (host points, at the arrival time).
    Inbound,
}

/// Receives packets at capture points (design section 13). A capture point
/// is a link direction (packets as they are released at the far end, with
/// the modelled arrival time) or a host (packets it sends, at the send
/// time, and packets that arrive at it, at the arrival time).
pub trait CaptureSink: Send {
    /// One captured packet. `point` identifies the capture point and `name`
    /// describes it (for example `"alice->r1"`).
    fn capture(&mut self, point: usize, name: &str, time: u64, packet: &Packet);
    /// One captured packet with its direction; the default forwards to
    /// [`capture`](Self::capture).
    fn capture_directed(
        &mut self,
        point: usize,
        name: &str,
        time: u64,
        packet: &Packet,
        direction: CaptureDirection,
    ) {
        let _ = direction;
        self.capture(point, name, time, packet);
    }
    /// Flushes buffered output.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
    /// Packets the sink chose not to write (for example beyond a size
    /// limit).
    fn packets_skipped(&self) -> u64 {
        0
    }
}

/// LINKTYPE_RAW: raw IPv4 or IPv6 packets.
const LINKTYPE_RAW: u16 = 101;

/// Writes a pcapng file: one section, one interface per capture point,
/// nanosecond timestamps.
#[derive(Debug)]
pub struct PcapngWriter<W: Write> {
    out: W,
    interfaces: HashMap<usize, u32>,
    error: Option<io::Error>,
    written: u64,
    /// Bytes of packet data kept per packet (0: all).
    snaplen: u32,
    /// Largest output size in bytes (0: unlimited).
    limit: u64,
    bytes: u64,
    skipped: u64,
}

fn push_option(buf: &mut Vec<u8>, code: u16, value: &[u8]) {
    buf.extend_from_slice(&code.to_le_bytes());
    buf.extend_from_slice(&(value.len() as u16).to_le_bytes());
    buf.extend_from_slice(value);
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn write_block(out: &mut impl Write, block_type: u32, body: &[u8]) -> io::Result<()> {
    let total = (12 + body.len()) as u32;
    out.write_all(&block_type.to_le_bytes())?;
    out.write_all(&total.to_le_bytes())?;
    out.write_all(body)?;
    out.write_all(&total.to_le_bytes())
}

/// Internet checksum (RFC 1071) over `data`, continuing from `sum`.
fn checksum_add(mut sum: u32, data: &[u8]) -> u32 {
    let mut chunks = data.chunks_exact(2);
    for c in &mut chunks {
        sum += u16::from_be_bytes([c[0], c[1]]) as u32;
    }
    if let [last] = chunks.remainder() {
        sum += (*last as u32) << 8;
    }
    sum
}

fn checksum_finish(mut sum: u32) -> u16 {
    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }
    !(sum as u16)
}

/// Serialises a packet as an IP packet with a UDP header, as it would appear
/// on the wire (20-byte IPv4 or 40-byte IPv6 header, regardless of the
/// header sizes configured for accounting). A corrupted packet gets a UDP
/// checksum that does not verify.
pub fn synthesize_ip(packet: &Packet) -> Vec<u8> {
    let payload = &packet.payload[..];
    let udp_len = (8 + payload.len()).min(u16::MAX as usize) as u16;
    let mut udp = Vec::with_capacity(8 + payload.len());
    udp.extend_from_slice(&packet.src.port().to_be_bytes());
    udp.extend_from_slice(&packet.dst.port().to_be_bytes());
    udp.extend_from_slice(&udp_len.to_be_bytes());
    udp.extend_from_slice(&[0, 0]);
    udp.extend_from_slice(payload);

    let mut out = Vec::with_capacity(40 + udp.len());
    let proto = packet.protocol.number();
    match (packet.src, packet.dst) {
        (SocketAddr::V4(s), SocketAddr::V4(d)) => {
            let total = (20 + udp.len()).min(u16::MAX as usize) as u16;
            let mut h = [0u8; 20];
            h[0] = 0x45;
            h[1] = packet.ecn.bits();
            h[2..4].copy_from_slice(&total.to_be_bytes());
            h[4..6].copy_from_slice(&(packet.id as u16).to_be_bytes());
            h[6] = 0x40; // don't fragment
            h[8] = packet.hop_limit;
            h[9] = proto;
            h[12..16].copy_from_slice(&s.ip().octets());
            h[16..20].copy_from_slice(&d.ip().octets());
            let c = checksum_finish(checksum_add(0, &h));
            h[10..12].copy_from_slice(&c.to_be_bytes());
            let mut sum = checksum_add(0, &s.ip().octets());
            sum = checksum_add(sum, &d.ip().octets());
            sum += proto as u32 + udp_len as u32;
            let mut c = checksum_finish(checksum_add(sum, &udp));
            if packet.corrupted {
                c ^= 1;
            }
            if c == 0 {
                c = 0xFFFF;
            }
            udp[6..8].copy_from_slice(&c.to_be_bytes());
            out.extend_from_slice(&h);
        }
        (SocketAddr::V6(s), SocketAddr::V6(d)) => {
            let mut h = [0u8; 40];
            let tc = packet.ecn.bits();
            h[0] = 0x60 | (tc >> 4);
            h[1] = tc << 4;
            h[4..6].copy_from_slice(&udp_len.to_be_bytes());
            h[6] = proto;
            h[7] = packet.hop_limit;
            h[8..24].copy_from_slice(&s.ip().octets());
            h[24..40].copy_from_slice(&d.ip().octets());
            let mut sum = checksum_add(0, &s.ip().octets());
            sum = checksum_add(sum, &d.ip().octets());
            sum += udp_len as u32 + proto as u32;
            let mut c = checksum_finish(checksum_add(sum, &udp));
            if packet.corrupted {
                c ^= 1;
            }
            if c == 0 {
                c = 0xFFFF;
            }
            udp[6..8].copy_from_slice(&c.to_be_bytes());
            out.extend_from_slice(&h);
        }
        _ => {
            // Mixed families never occur in the network; write the payload
            // after an IPv4 header with unspecified addresses.
            let mut h = [0u8; 20];
            h[0] = 0x45;
            h[8] = packet.hop_limit;
            h[9] = proto;
            out.extend_from_slice(&h);
        }
    }
    out.extend_from_slice(&udp);
    out
}

impl<W: Write> PcapngWriter<W> {
    /// Writes the section header.
    pub fn new(mut out: W) -> io::Result<Self> {
        let mut body = Vec::new();
        body.extend_from_slice(&0x1A2B_3C4Du32.to_le_bytes());
        body.extend_from_slice(&1u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&(-1i64).to_le_bytes());
        push_option(&mut body, 4, b"gns"); // shb_userappl
        push_option(&mut body, 0, &[]);
        write_block(&mut out, 0x0A0D_0D0A, &body)?;
        Ok(PcapngWriter {
            out,
            interfaces: HashMap::new(),
            error: None,
            written: 0,
            snaplen: 0,
            limit: 0,
            bytes: 12 + body.len() as u64,
            skipped: 0,
        })
    }

    /// Keeps at most `bytes` bytes of each packet (IP header included);
    /// 0 keeps everything. Takes effect for interfaces not yet written.
    pub fn set_snaplen(&mut self, bytes: u32) {
        self.snaplen = bytes;
    }

    /// Stops writing packets once the output would exceed `bytes` (0: no
    /// limit). Packets not written are counted by
    /// [`packets_skipped`](Self::packets_skipped).
    pub fn set_limit(&mut self, bytes: u64) {
        self.limit = bytes;
    }

    /// Packets not written because of the size limit.
    pub fn packets_skipped(&self) -> u64 {
        self.skipped
    }

    /// Bytes written so far.
    pub fn bytes_written(&self) -> u64 {
        self.bytes
    }

    fn interface(&mut self, point: usize, name: &str) -> io::Result<u32> {
        if let Some(&i) = self.interfaces.get(&point) {
            return Ok(i);
        }
        let id = self.interfaces.len() as u32;
        let mut body = Vec::new();
        body.extend_from_slice(&LINKTYPE_RAW.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&self.snaplen.to_le_bytes()); // 0: no limit
        push_option(&mut body, 2, name.as_bytes()); // if_name
        push_option(&mut body, 9, &[9]); // if_tsresol: 10^-9 s
        push_option(&mut body, 0, &[]);
        write_block(&mut self.out, 1, &body)?;
        self.bytes += 12 + body.len() as u64;
        self.interfaces.insert(point, id);
        Ok(id)
    }

    /// Writes one packet observed at `point` at `time` (ns).
    pub fn write_packet(
        &mut self,
        point: usize,
        name: &str,
        time: u64,
        packet: &Packet,
    ) -> io::Result<()> {
        self.write_directed(point, name, time, packet, CaptureDirection::Release)
    }

    /// Writes one packet with its direction (recorded in the `epb_flags`
    /// option for host points).
    pub fn write_directed(
        &mut self,
        point: usize,
        name: &str,
        time: u64,
        packet: &Packet,
        direction: CaptureDirection,
    ) -> io::Result<()> {
        let data = synthesize_ip(packet);
        let kept = if self.snaplen > 0 {
            data.len().min(self.snaplen as usize)
        } else {
            data.len()
        };
        let flags = match direction {
            CaptureDirection::Release => 0u32,
            CaptureDirection::Inbound => 1,
            CaptureDirection::Outbound => 2,
        };
        let block = 12 + 20 + kept.next_multiple_of(4) as u64 + if flags != 0 { 12 } else { 0 };
        let idb = if self.interfaces.contains_key(&point) {
            0
        } else {
            40 + name.len().next_multiple_of(4) as u64
        };
        if self.limit > 0 && self.bytes + block + idb > self.limit {
            self.skipped += 1;
            return Ok(());
        }
        let iface = self.interface(point, name)?;
        let mut body = Vec::with_capacity(20 + kept + 16);
        body.extend_from_slice(&iface.to_le_bytes());
        body.extend_from_slice(&((time >> 32) as u32).to_le_bytes());
        body.extend_from_slice(&(time as u32).to_le_bytes());
        body.extend_from_slice(&(kept as u32).to_le_bytes());
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(&data[..kept]);
        while !body.len().is_multiple_of(4) {
            body.push(0);
        }
        if flags != 0 {
            push_option(&mut body, 2, &flags.to_le_bytes()); // epb_flags
            push_option(&mut body, 0, &[]);
        }
        write_block(&mut self.out, 6, &body)?;
        self.bytes += 12 + body.len() as u64;
        self.written += 1;
        Ok(())
    }

    /// Number of packets written.
    pub fn packets_written(&self) -> u64 {
        self.written
    }

    /// First write error encountered by the [`CaptureSink`] implementation.
    pub fn take_error(&mut self) -> Option<io::Error> {
        self.error.take()
    }

    /// Returns the underlying writer.
    pub fn into_inner(self) -> W {
        self.out
    }
}

impl<W: Write + Send> CaptureSink for PcapngWriter<W> {
    fn capture(&mut self, point: usize, name: &str, time: u64, packet: &Packet) {
        self.capture_directed(point, name, time, packet, CaptureDirection::Release);
    }

    fn capture_directed(
        &mut self,
        point: usize,
        name: &str,
        time: u64,
        packet: &Packet,
        direction: CaptureDirection,
    ) {
        if self.error.is_some() {
            return;
        }
        if let Err(e) = self.write_directed(point, name, time, packet, direction) {
            self.error = Some(e);
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        self.out.flush()
    }

    fn packets_skipped(&self) -> u64 {
        self.skipped
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packet::HeaderSizes;
    use bytes::Bytes;

    fn pkt(src: &str, dst: &str, payload: &'static [u8]) -> Packet {
        Packet::udp(
            src.parse().unwrap(),
            dst.parse().unwrap(),
            Bytes::from_static(payload),
            &HeaderSizes::default(),
            0,
        )
    }

    fn verify_v4(ip: &[u8]) {
        assert_eq!(
            checksum_finish(checksum_add(0, &ip[..20])),
            0,
            "ip header checksum"
        );
        let udp = &ip[20..];
        let mut sum = checksum_add(0, &ip[12..20]);
        sum += 17 + udp.len() as u32;
        assert_eq!(checksum_finish(checksum_add(sum, udp)), 0, "udp checksum");
    }

    #[test]
    fn ipv4_udp_headers_verify() {
        let p = pkt("10.0.0.1:1234", "10.0.0.2:80", b"hello world");
        let b = synthesize_ip(&p);
        assert_eq!(b.len(), 20 + 8 + 11);
        assert_eq!(u16::from_be_bytes([b[2], b[3]]), 39);
        assert_eq!(b[8], 64);
        verify_v4(&b);
    }

    #[test]
    fn ipv6_udp_checksum_verifies_and_corruption_breaks_it() {
        let mut p = pkt("[fd00::1]:5000", "[fd00::2]:6000", b"odd");
        let b = synthesize_ip(&p);
        assert_eq!(b[0] >> 4, 6);
        let udp = &b[40..];
        let mut sum = checksum_add(0, &b[8..40]);
        sum += 17 + udp.len() as u32;
        assert_eq!(checksum_finish(checksum_add(sum, udp)), 0);
        p.corrupted = true;
        let b = synthesize_ip(&p);
        let udp = &b[40..];
        let mut sum = checksum_add(0, &b[8..40]);
        sum += 17 + udp.len() as u32;
        assert_ne!(checksum_finish(checksum_add(sum, udp)), 0);
    }

    #[test]
    fn pcapng_structure() {
        let mut w = PcapngWriter::new(Vec::new()).unwrap();
        let p = pkt("10.0.0.1:1", "10.0.0.2:2", b"x");
        w.write_packet(7, "a->b", 1_500_000_123, &p).unwrap();
        w.write_packet(7, "a->b", 1_500_000_124, &p).unwrap();
        w.write_packet(3, "b->a", 2, &p).unwrap();
        let buf = w.into_inner();
        // Walk the blocks: SHB, IDB, EPB, EPB, IDB, EPB.
        let mut types = Vec::new();
        let mut off = 0;
        while off < buf.len() {
            let t = u32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
            let len = u32::from_le_bytes(buf[off + 4..off + 8].try_into().unwrap()) as usize;
            assert_eq!(len % 4, 0);
            let trailer = u32::from_le_bytes(buf[off + len - 4..off + len].try_into().unwrap());
            assert_eq!(trailer as usize, len);
            types.push(t);
            off += len;
        }
        assert_eq!(off, buf.len());
        assert_eq!(types, [0x0A0D_0D0A, 1, 6, 6, 1, 6]);
    }

    #[test]
    fn snaplen_and_size_limit() {
        let mut w = PcapngWriter::new(Vec::new()).unwrap();
        w.set_snaplen(28);
        let p = pkt("10.0.0.1:1", "10.0.0.2:2", b"0123456789");
        w.write_directed(0, "h", 5, &p, CaptureDirection::Outbound)
            .unwrap();
        let after_one = w.bytes_written();
        w.set_limit(after_one + 10);
        w.write_packet(0, "h", 6, &p).unwrap();
        assert_eq!(w.packets_written(), 1);
        assert_eq!(w.packets_skipped(), 1);
        let buf = w.into_inner();
        assert_eq!(buf.len() as u64, after_one);
        // The EPB after SHB and IDB: captured length 28, original 38.
        let shb = u32::from_le_bytes(buf[4..8].try_into().unwrap()) as usize;
        let idb = u32::from_le_bytes(buf[shb + 4..shb + 8].try_into().unwrap()) as usize;
        let epb = &buf[shb + idb..];
        assert_eq!(u32::from_le_bytes(epb[20..24].try_into().unwrap()), 28);
        assert_eq!(u32::from_le_bytes(epb[24..28].try_into().unwrap()), 38);
    }
}
