//! The packet carried through the simulated network.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

/// Transport protocol of a packet. Only UDP is carried in this stage; the
/// enum leaves room for others.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// User Datagram Protocol.
    Udp,
}

impl Protocol {
    /// IANA protocol number.
    pub fn number(self) -> u8 {
        match self {
            Protocol::Udp => 17,
        }
    }
}

/// ECN codepoint (RFC 3168), carried unchanged through the network.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Ecn {
    /// Not ECN-capable transport (`00`).
    #[default]
    NotEct,
    /// ECN-capable transport, ECT(1) (`01`).
    Ect1,
    /// ECN-capable transport, ECT(0) (`10`).
    Ect0,
    /// Congestion experienced (`11`).
    Ce,
}

impl Ecn {
    /// The two-bit codepoint.
    pub fn bits(self) -> u8 {
        match self {
            Ecn::NotEct => 0b00,
            Ecn::Ect1 => 0b01,
            Ecn::Ect0 => 0b10,
            Ecn::Ce => 0b11,
        }
    }

    /// Codepoint from the two low bits of `b`.
    pub fn from_bits(b: u8) -> Ecn {
        match b & 0b11 {
            0b00 => Ecn::NotEct,
            0b01 => Ecn::Ect1,
            0b10 => Ecn::Ect0,
            _ => Ecn::Ce,
        }
    }
}

/// Largest UDP payload accepted by a send over IPv4 (65535 - 20 - 8).
pub const MAX_UDP_PAYLOAD_V4: usize = 65_507;
/// Largest UDP payload accepted by a send over IPv6 (65535 - 8).
pub const MAX_UDP_PAYLOAD_V6: usize = 65_527;

/// Largest UDP payload for a datagram to `dst`.
pub fn max_udp_payload(dst: &SocketAddr) -> usize {
    if dst.is_ipv6() {
        MAX_UDP_PAYLOAD_V6
    } else {
        MAX_UDP_PAYLOAD_V4
    }
}

/// Header sizes used to compute the IP size of a packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeaderSizes {
    /// IPv4 header bytes (20 without options).
    pub ipv4: u32,
    /// IPv6 header bytes (40 without extension headers).
    pub ipv6: u32,
    /// UDP header bytes (8).
    pub udp: u32,
}

impl Default for HeaderSizes {
    fn default() -> Self {
        HeaderSizes {
            ipv4: 20,
            ipv6: 40,
            udp: 8,
        }
    }
}

impl HeaderSizes {
    /// IP packet size of a UDP datagram with `payload` bytes.
    pub fn ip_size(&self, ipv6: bool, payload: usize) -> u32 {
        let ip = if ipv6 { self.ipv6 } else { self.ipv4 };
        ip + self.udp + payload as u32
    }
}

/// Default hop limit (TTL) of packets sent by sockets.
pub const DEFAULT_HOP_LIMIT: u8 = 64;

/// A packet in the simulated network.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    /// Identifier for tracing; duplicates keep the identifier of the original.
    pub id: u64,
    /// Source socket address.
    pub src: SocketAddr,
    /// Destination socket address (same address family as `src`).
    pub dst: SocketAddr,
    /// Transport protocol.
    pub protocol: Protocol,
    /// ECN codepoint.
    pub ecn: Ecn,
    /// IPv4 TTL or IPv6 hop limit.
    pub hop_limit: u8,
    /// True if a bit of the payload was flipped by the corruption stage.
    pub corrupted: bool,
    /// Size of the IP packet in bytes (payload + transport + IP header).
    pub ip_size: u32,
    /// Time (ns) the packet entered the network.
    pub sent_at: u64,
    /// Transport payload. Never copied on the path except by corruption.
    pub payload: Bytes,
}

impl Packet {
    /// Builds a UDP packet; `ip_size` is computed from `headers`.
    pub fn udp(
        src: SocketAddr,
        dst: SocketAddr,
        payload: Bytes,
        headers: &HeaderSizes,
        sent_at: u64,
    ) -> Packet {
        let ip_size = headers.ip_size(dst.is_ipv6(), payload.len());
        Packet {
            id: 0,
            src,
            dst,
            protocol: Protocol::Udp,
            ecn: Ecn::NotEct,
            hop_limit: DEFAULT_HOP_LIMIT,
            corrupted: false,
            ip_size,
            sent_at,
            payload,
        }
    }

    /// True if the packet is IPv6.
    pub fn is_ipv6(&self) -> bool {
        self.dst.is_ipv6()
    }
}
