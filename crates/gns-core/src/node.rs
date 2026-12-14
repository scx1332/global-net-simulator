//! Node behaviour: forwarding verdicts and socket tables (design section 9).

use crate::packet::Packet;
use crate::stats::DropReason;
use crate::topology::{DirId, NodeId, NodeKind, Topology};
use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// What a node does with a packet that arrived on one of its interfaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Offer the packet to this link direction.
    Forward(DirId),
    /// Deliver to a local socket (the caller looks up the socket table).
    Deliver,
    /// Drop with a reason (the caller counts it on the node).
    Drop(DropReason),
}

/// Processes a packet arriving at `node`. Routers decrement the hop limit.
///
/// Nodes are stateless: this is a function of the immutable topology, so
/// any worker thread can run it.
pub fn forward(topo: &Topology, node: NodeId, packet: &mut Packet) -> Verdict {
    let n = &topo.nodes[node];
    let dst = packet.dst.ip();
    match n.kind {
        NodeKind::Host => {
            if !topo.is_local(node, dst) {
                Verdict::Drop(DropReason::NotLocal)
            } else if packet.corrupted && n.udp_checksum {
                Verdict::Drop(DropReason::Checksum)
            } else {
                Verdict::Deliver
            }
        }
        NodeKind::Router => {
            if topo.is_local(node, dst) {
                return Verdict::Drop(DropReason::NoSocket);
            }
            let Some(d) = topo.route(node, dst) else {
                return Verdict::Drop(DropReason::NoRoute);
            };
            if packet.hop_limit <= 1 {
                return Verdict::Drop(DropReason::HopLimitExceeded);
            }
            packet.hop_limit -= 1;
            Verdict::Forward(d)
        }
    }
}

/// First port of the ephemeral range (RFC 6335).
pub const EPHEMERAL_FIRST: u16 = 49152;

/// Bound sockets of one host, mapping local addresses to values of type `T`.
#[derive(Clone, Debug)]
pub struct SocketTable<T> {
    map: HashMap<SocketAddr, T>,
    next_ephemeral: u16,
}

impl<T> Default for SocketTable<T> {
    fn default() -> Self {
        SocketTable {
            map: HashMap::new(),
            next_ephemeral: EPHEMERAL_FIRST,
        }
    }
}

fn unspecified(v6: bool) -> IpAddr {
    if v6 {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    } else {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    }
}

impl<T> SocketTable<T> {
    /// Empty table.
    pub fn new() -> Self {
        Self::default()
    }

    fn conflicts(&self, addr: SocketAddr) -> bool {
        self.map.keys().any(|k| {
            k.port() == addr.port()
                && k.is_ipv6() == addr.is_ipv6()
                && (k.ip() == addr.ip() || k.ip().is_unspecified() || addr.ip().is_unspecified())
        })
    }

    /// Binds `addr` on `node`. The address must be unspecified or one of the
    /// node's addresses; port 0 picks the next free ephemeral port. Returns
    /// the bound address.
    pub fn bind(
        &mut self,
        topo: &Topology,
        node: NodeId,
        addr: SocketAddr,
        value: T,
    ) -> io::Result<SocketAddr> {
        self.bind_with(topo, node, addr, |_| value)
    }

    /// Like [`bind`](Self::bind), but builds the value from the final bound
    /// address.
    pub fn bind_with(
        &mut self,
        topo: &Topology,
        node: NodeId,
        mut addr: SocketAddr,
        make: impl FnOnce(SocketAddr) -> T,
    ) -> io::Result<SocketAddr> {
        if topo.nodes[node].kind != NodeKind::Host {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "'{}' is a router; sockets bind on hosts",
                    topo.nodes[node].name
                ),
            ));
        }
        if !addr.ip().is_unspecified() && !topo.is_local(node, addr.ip()) {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!(
                    "{} is not an address of '{}'",
                    addr.ip(),
                    topo.nodes[node].name
                ),
            ));
        }
        if addr.port() == 0 {
            let mut found = None;
            for _ in 0..=(u16::MAX - EPHEMERAL_FIRST) {
                let p = self.next_ephemeral;
                self.next_ephemeral = if p == u16::MAX {
                    EPHEMERAL_FIRST
                } else {
                    p + 1
                };
                let cand = SocketAddr::new(addr.ip(), p);
                if !self.conflicts(cand) {
                    found = Some(cand);
                    break;
                }
            }
            addr = found.ok_or_else(|| {
                io::Error::new(io::ErrorKind::AddrInUse, "no free ephemeral port")
            })?;
        } else if self.conflicts(addr) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("{addr} is already bound on '{}'", topo.nodes[node].name),
            ));
        }
        self.map.insert(addr, make(addr));
        Ok(addr)
    }

    /// Removes a binding.
    pub fn unbind(&mut self, addr: SocketAddr) -> Option<T> {
        self.map.remove(&addr)
    }

    /// Socket receiving datagrams for `dst`: an exact binding, else the
    /// unspecified address of the same family with the same port.
    pub fn lookup(&self, dst: SocketAddr) -> Option<&T> {
        self.map.get(&dst).or_else(|| {
            self.map
                .get(&SocketAddr::new(unspecified(dst.is_ipv6()), dst.port()))
        })
    }

    /// Number of bound sockets.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// True if nothing is bound.
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}
