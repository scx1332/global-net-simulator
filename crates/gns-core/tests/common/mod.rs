//! Helpers shared by the integration tests.
#![allow(dead_code)]

use bytes::Bytes;
use gns_core::{LinkOverrides, Simulation, SocketId, Topology, TopologyBuilder};
use std::net::SocketAddr;

pub const MS: u64 = 1_000_000;
pub const US: u64 = 1_000;

/// Two hosts `a` (10.0.0.1) and `b` (10.0.0.2) with one link.
pub fn pair(params: LinkOverrides) -> Topology {
    let mut b = TopologyBuilder::new();
    b.host("a")
        .ip("10.0.0.1".parse().unwrap())
        .ip("fd00::1".parse().unwrap());
    b.host("b")
        .ip("10.0.0.2".parse().unwrap())
        .ip("fd00::2".parse().unwrap());
    b.link("a", "b").params(params);
    b.build().unwrap()
}

/// `a - r1 - ... - rN - b` with one parameter set per hop.
pub fn chain(hops: &[LinkOverrides]) -> Topology {
    let mut b = TopologyBuilder::new();
    b.host("a").ip("10.0.0.1".parse().unwrap());
    b.host("b").ip("10.0.0.2".parse().unwrap());
    let n = hops.len();
    for i in 1..n {
        b.router(&format!("r{i}"));
    }
    let name = |i: usize| -> String {
        if i == 0 {
            "a".into()
        } else if i == n {
            "b".into()
        } else {
            format!("r{i}")
        }
    };
    for (i, p) in hops.iter().enumerate() {
        b.link(&name(i), &name(i + 1)).params(p.clone());
    }
    b.build().unwrap()
}

pub fn addr(s: &str) -> SocketAddr {
    s.parse().unwrap()
}

/// Binds `a:5000` and `b:6000` (IPv4).
pub fn sockets(sim: &mut Simulation) -> (SocketId, SocketId) {
    let tx = sim.bind("a", addr("10.0.0.1:5000")).unwrap();
    let rx = sim.bind("b", addr("0.0.0.0:6000")).unwrap();
    (tx, rx)
}

/// Payload of `len` bytes whose first 8 bytes are `seq`.
pub fn payload(seq: u64, len: usize) -> Bytes {
    let mut v = vec![0u8; len.max(8)];
    v[..8].copy_from_slice(&seq.to_be_bytes());
    Bytes::from(v)
}

pub fn seq_of(p: &[u8]) -> u64 {
    u64::from_be_bytes(p[..8].try_into().unwrap())
}

/// Sends `count` datagrams of `len` payload bytes, one every `interval`
/// starting at `start`, then runs until idle. Returns (arrival, seq) pairs.
pub fn send_series(
    sim: &mut Simulation,
    count: u64,
    interval: u64,
    start: u64,
    len: usize,
) -> Vec<(u64, u64)> {
    let (tx, rx) = sockets(sim);
    for i in 0..count {
        sim.run_until(start + i * interval);
        sim.send(tx, addr("10.0.0.2:6000"), payload(i, len))
            .unwrap();
    }
    sim.run_until_idle();
    let mut out = Vec::new();
    while let Some(d) = sim.recv(rx) {
        out.push((d.arrival, seq_of(&d.payload)));
    }
    out
}
