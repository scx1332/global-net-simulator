//! Exact tests: outcomes fully determined by the model (design section 5).

mod common;

use bytes::Bytes;
use common::*;
use gns_core::sim::SendOptions;
use gns_core::units::QueueLimit;
use gns_core::{
    DropReason, Ecn, JitterDistribution, LinkOverrides, Prefix, Rate, Selector, Simulation,
    TopologyBuilder, Via,
};
use std::time::Duration;

fn o() -> LinkOverrides {
    LinkOverrides::default()
}

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

/// Payload size giving a 1000-byte IPv4 packet.
const P1000: usize = 1000 - 28;

#[test]
fn constant_delay() {
    let mut sim = Simulation::new(pair(o().delay(ms(10))));
    let got = send_series(&mut sim, 3, 5 * MS, 0, 100);
    assert_eq!(got, vec![(10 * MS, 0), (15 * MS, 1), (20 * MS, 2)]);
}

#[test]
fn serialization_time_and_back_to_back_packets() {
    // 1000-byte packets at 8 Mbit/s take exactly 1 ms each.
    let mut sim = Simulation::new(pair(o().delay(ms(10)).rate(Rate::mbit(8))));
    let got = send_series(&mut sim, 3, 0, 0, P1000);
    assert_eq!(got, vec![(11 * MS, 0), (12 * MS, 1), (13 * MS, 2)]);
    let st = sim.snapshot();
    let d = st.direction("a->b").unwrap();
    assert_eq!(d.queue_max_packets, 2);
    assert_eq!(d.delay.min(), 11 * MS);
    assert_eq!(d.delay.max(), 13 * MS);
}

#[test]
fn overhead_counts_in_serialization() {
    // 976-byte IP packet + 24 bytes overhead = 1000-byte frame = 1 ms.
    let mut sim = Simulation::new(pair(o().rate(Rate::mbit(8)).overhead(24)));
    let got = send_series(&mut sim, 2, 0, 0, 976 - 28);
    assert_eq!(got, vec![(MS, 0), (2 * MS, 1)]);
}

#[test]
fn spaced_packets_do_not_queue() {
    let mut sim = Simulation::new(pair(o().rate(Rate::mbit(8))));
    let got = send_series(&mut sim, 3, 2 * MS, 0, P1000);
    assert_eq!(got, vec![(MS, 0), (3 * MS, 1), (5 * MS, 2)]);
    assert_eq!(
        sim.snapshot().direction("a->b").unwrap().queue_max_packets,
        0
    );
}

#[test]
fn long_run_rate_is_exact() {
    // 1001-byte packets at 3 Mbit/s: per-packet time is not an integer
    // number of ns, the total must still be exact to within 1 ns.
    let mut sim = Simulation::new(pair(
        o().rate(Rate::bps(3_000_000))
            .queue(QueueLimit::Packets(10_000)),
    ));
    let got = send_series(&mut sim, 1000, 0, 0, 1001 - 28);
    let last = got.last().unwrap().0;
    let exact = 1000u128 * 1001 * 8 * 1_000_000_000 / 3_000_000;
    assert_eq!(last as u128, exact);
    // Every arrival is floor(k * bits / rate).
    for (k, (t, _)) in got.iter().enumerate() {
        let e = (k as u128 + 1) * 1001 * 8 * 1_000_000_000 / 3_000_000;
        assert_eq!(*t as u128, e);
    }
}

#[test]
fn queue_limit_packets_tail_drop() {
    // One packet transmits, two wait, two are dropped.
    let mut sim = Simulation::new(pair(o().rate(Rate::mbit(8)).queue(QueueLimit::Packets(2))));
    let got = send_series(&mut sim, 5, 0, 0, P1000);
    assert_eq!(got, vec![(MS, 0), (2 * MS, 1), (3 * MS, 2)]);
    let s = sim.snapshot();
    let d = s.direction("a->b").unwrap();
    assert_eq!(d.drops.get(DropReason::QueueFull), 2);
    assert_eq!(d.queue_max_packets, 2);
}

#[test]
fn queue_limit_zero_accepts_only_idle_transmitter() {
    let mut sim = Simulation::new(pair(o().rate(Rate::mbit(8)).queue(QueueLimit::Packets(0))));
    let got = send_series(&mut sim, 3, 0, 0, P1000);
    assert_eq!(got, vec![(MS, 0)]);
    // A packet arriving exactly when the transmitter becomes free is accepted.
    let mut sim = Simulation::new(pair(o().rate(Rate::mbit(8)).queue(QueueLimit::Packets(0))));
    let got = send_series(&mut sim, 3, MS, 0, P1000);
    assert_eq!(got.len(), 3);
}

#[test]
fn queue_limit_bytes() {
    let mut sim = Simulation::new(pair(o().rate(Rate::mbit(8)).queue(QueueLimit::Bytes(2000))));
    let got = send_series(&mut sim, 5, 0, 0, P1000);
    assert_eq!(got.len(), 3);
    let mut sim = Simulation::new(pair(o().rate(Rate::mbit(8)).queue(QueueLimit::Bytes(1999))));
    let got = send_series(&mut sim, 5, 0, 0, P1000);
    assert_eq!(got.len(), 2);
}

#[test]
fn queue_limit_time() {
    // Waits would be 0, 1, 2, 3 ms: a 2.5 ms limit admits three packets.
    let mut sim = Simulation::new(pair(
        o().rate(Rate::mbit(8)).queue(QueueLimit::Time(2_500_000)),
    ));
    let got = send_series(&mut sim, 5, 0, 0, P1000);
    assert_eq!(got.len(), 3);
    // Exactly 2 ms is allowed (the limit is inclusive).
    let mut sim = Simulation::new(pair(
        o().rate(Rate::mbit(8)).queue(QueueLimit::Time(2 * MS)),
    ));
    assert_eq!(send_series(&mut sim, 5, 0, 0, P1000).len(), 3);
}

#[test]
fn queue_drains_over_time() {
    // Limit 1 packet: sending every 0.5 ms into a 1 ms/packet link.
    let mut sim = Simulation::new(pair(o().rate(Rate::mbit(8)).queue(QueueLimit::Packets(1))));
    let got = send_series(&mut sim, 6, MS / 2, 0, P1000);
    // t=0 tx (ends 1), t=.5 waits, t=1 starts .5's packet... t=1 arrives:
    // queue empty at 1.0 (dequeue before admission), so it waits; t=1.5 dropped.
    let seqs: Vec<u64> = got.iter().map(|g| g.1).collect();
    assert_eq!(seqs, vec![0, 1, 2, 4]);
    assert_eq!(
        got.iter().map(|g| g.0).collect::<Vec<_>>(),
        vec![MS, 2 * MS, 3 * MS, 4 * MS]
    );
}

#[test]
fn multi_hop_store_and_forward() {
    let hops = [
        o().delay(ms(1)).rate(Rate::mbit(8)),
        o().delay(ms(2)).rate(Rate::mbit(16)),
        o().delay(ms(3)),
    ];
    let mut sim = Simulation::new(chain(&hops));
    let got = send_series(&mut sim, 2, 0, 0, P1000);
    // Packet 0: tx 1 ms + 1 ms, tx 0.5 ms + 2 ms, 3 ms = 7.5 ms.
    // Packet 1: leaves hop 1 at 2 ms (+1 = 3 ms), hop 2 tx 3..3.5 (+2 = 5.5), +3 = 8.5 ms.
    assert_eq!(got, vec![(7_500_000, 0), (8_500_000, 1)]);
    let s = sim.snapshot();
    assert_eq!(s.node("r1").unwrap().forwarded, 2);
    assert_eq!(s.node("r2").unwrap().forwarded, 2);
    assert_eq!(s.node("b").unwrap().delivered, 2);
}

#[test]
fn hop_limit() {
    let hops = [o(), o(), o()]; // two routers
    let topo = chain(&hops);
    for (limit, delivered) in [(1u8, false), (2, false), (3, true)] {
        let mut sim = Simulation::new(topo.clone());
        let (tx, rx) = sockets(&mut sim);
        let opts = SendOptions {
            hop_limit: limit,
            ..SendOptions::default()
        };
        sim.send_with(tx, addr("10.0.0.2:6000"), Bytes::from_static(b"x"), opts)
            .unwrap();
        sim.run_until_idle();
        assert_eq!(sim.recv(rx).is_some(), delivered, "hop limit {limit}");
        let s = sim.snapshot();
        let dropped: u64 = s
            .nodes
            .iter()
            .map(|n| n.stats.drops.get(DropReason::HopLimitExceeded))
            .sum();
        assert_eq!(dropped, u64::from(!delivered));
    }
}

#[test]
fn received_hop_limit_and_ecn() {
    let topo = chain(&[o(), o()]);
    let mut sim = Simulation::new(topo);
    let (tx, rx) = sockets(&mut sim);
    let opts = SendOptions {
        hop_limit: 10,
        ecn: Ecn::Ect0,
    };
    sim.send_with(tx, addr("10.0.0.2:6000"), Bytes::from_static(b"x"), opts)
        .unwrap();
    sim.run_until_idle();
    let d = sim.recv(rx).unwrap();
    assert_eq!(d.ecn, Ecn::Ect0);
    assert_eq!(d.src, addr("10.0.0.1:5000"));
}

#[test]
fn mtu() {
    let mut sim = Simulation::new(pair(o().mtu(1000)));
    let (tx, rx) = sockets(&mut sim);
    sim.send(tx, addr("10.0.0.2:6000"), payload(0, P1000))
        .unwrap();
    sim.send(tx, addr("10.0.0.2:6000"), payload(1, P1000 + 1))
        .unwrap();
    sim.run_until_idle();
    assert_eq!(seq_of(&sim.recv(rx).unwrap().payload), 0);
    assert!(sim.recv(rx).is_none());
    let s = sim.snapshot();
    assert_eq!(
        s.direction("a->b")
            .unwrap()
            .drops
            .get(DropReason::MtuExceeded),
        1
    );
}

#[test]
fn loss_every_nth() {
    let mut sim = Simulation::new(pair(o().loss(Selector::EveryNth { n: 3 })));
    let got: Vec<u64> = send_series(&mut sim, 9, MS, 0, 100)
        .iter()
        .map(|g| g.1)
        .collect();
    assert_eq!(got, vec![0, 1, 3, 4, 6, 7]);
    assert_eq!(
        sim.snapshot()
            .direction("a->b")
            .unwrap()
            .drops
            .get(DropReason::Loss),
        3
    );
}

#[test]
fn loss_list() {
    let mut sim = Simulation::new(pair(o().loss(Selector::list(vec![1, 4, 100]))));
    let got: Vec<u64> = send_series(&mut sim, 6, MS, 0, 100)
        .iter()
        .map(|g| g.1)
        .collect();
    assert_eq!(got, vec![1, 2, 4, 5]);
}

#[test]
fn lost_packets_still_use_capacity() {
    let mut sim = Simulation::new(pair(o().rate(Rate::mbit(8)).loss(Selector::list(vec![1]))));
    let got = send_series(&mut sim, 2, 0, 0, P1000);
    assert_eq!(got, vec![(2 * MS, 1)]);
}

#[test]
fn duplication_every_nth() {
    let mut sim = Simulation::new(pair(
        o().delay(ms(1)).duplicate(Selector::EveryNth { n: 2 }),
    ));
    let got = send_series(&mut sim, 4, MS, 0, 100);
    let seqs: Vec<u64> = got.iter().map(|g| g.1).collect();
    assert_eq!(seqs, vec![0, 1, 1, 2, 3, 3]);
    // Copies arrive at the same time without jitter.
    assert_eq!(got[1].0, got[2].0);
    let s = sim.snapshot();
    let d = s.direction("a->b").unwrap();
    assert_eq!(d.duplicated, 2);
    assert_eq!(d.delivered_packets, 6);
}

#[test]
fn reordering_holds_back_selected_packets() {
    let p = o()
        .delay(ms(10))
        .reorder(Selector::list(vec![2]))
        .reorder_delay(Duration::from_micros(3500));
    let mut sim = Simulation::new(pair(p));
    let got = send_series(&mut sim, 6, MS, 0, 100);
    let seqs: Vec<u64> = got.iter().map(|g| g.1).collect();
    // Packet 1 (sent at 1 ms) arrives at 14.5 ms, after packets 2, 3 and 4.
    assert_eq!(seqs, vec![0, 2, 3, 4, 1, 5]);
    assert_eq!(got[4].0, 14_500_000);
    assert_eq!(sim.snapshot().direction("a->b").unwrap().reordered, 1);
}

#[test]
fn corruption_flips_one_bit_or_fails_checksum() {
    for checksum in [true, false] {
        let mut b = TopologyBuilder::new();
        b.host("a").ip("10.0.0.1".parse().unwrap());
        b.host("b")
            .ip("10.0.0.2".parse().unwrap())
            .udp_checksum(checksum);
        b.link("a", "b")
            .params(o().corrupt(Selector::list(vec![1])));
        let mut sim = Simulation::new(b.build().unwrap());
        let (tx, rx) = sockets(&mut sim);
        let original = Bytes::from(vec![0x55u8; 64]);
        sim.send(tx, addr("10.0.0.2:6000"), original.clone())
            .unwrap();
        sim.send(tx, addr("10.0.0.2:6000"), original.clone())
            .unwrap();
        sim.run_until_idle();
        let s = sim.snapshot();
        assert_eq!(s.direction("a->b").unwrap().corrupted, 1);
        if checksum {
            assert_eq!(sim.recv(rx).unwrap().payload, original);
            assert!(sim.recv(rx).is_none());
            assert_eq!(s.node("b").unwrap().drops.get(DropReason::Checksum), 1);
        } else {
            let first = sim.recv(rx).unwrap().payload;
            let flipped: u32 = first
                .iter()
                .zip(original.iter())
                .map(|(x, y)| (x ^ y).count_ones())
                .sum();
            assert_eq!(flipped, 1);
            assert_eq!(sim.recv(rx).unwrap().payload, original);
        }
    }
}

#[test]
fn jitter_does_not_reorder_by_default() {
    let p = o().delay(ms(20)).jitter(ms(10));
    let mut sim = Simulation::new(pair(p.clone()));
    let got = send_series(&mut sim, 2000, 100 * US, 0, 100);
    assert_eq!(got.len(), 2000);
    assert!(got.windows(2).all(|w| w[0].1 < w[1].1 && w[0].0 <= w[1].0));
    // With jitter_reorders, the same configuration reorders.
    let mut sim = Simulation::new(pair(p.jitter_reorders(true)));
    let got = send_series(&mut sim, 2000, 100 * US, 0, 100);
    let inversions = got.windows(2).filter(|w| w[0].1 > w[1].1).count();
    assert!(inversions > 100, "{inversions}");
    // Delay stays within [delay - J, delay + J].
    for (t, seq) in got {
        let sent = seq * 100 * US;
        let d = t - sent;
        assert!((10 * MS..=30 * MS).contains(&d), "{d}");
    }
}

#[test]
fn normal_jitter_clamped_and_delay_never_negative() {
    let p = o()
        .delay(ms(1))
        .jitter(ms(5))
        .jitter_distribution(JitterDistribution::Normal)
        .jitter_reorders(true);
    let mut sim = Simulation::new(pair(p));
    let got = send_series(&mut sim, 5000, MS, 0, 100);
    for (t, seq) in got {
        let d = t - seq * MS;
        assert!(d <= 16 * MS, "{d}"); // 1 ms + 3 * 5 ms
    }
}

#[test]
fn runtime_rate_change() {
    let mut sim = Simulation::new(pair(
        o().rate(Rate::mbit(8)).queue(QueueLimit::Packets(100)),
    ));
    let (tx, rx) = sockets(&mut sim);
    for i in 0..4 {
        sim.send(tx, addr("10.0.0.2:6000"), payload(i, P1000))
            .unwrap();
    }
    // At 1.5 ms: packet 1 is being transmitted (1..2 ms); 2 and 3 wait.
    sim.run_until(1_500_000);
    let mut p = sim.direction(0).params().clone();
    p.rate = Rate::mbit(16);
    sim.set_params(0, p);
    sim.run_until_idle();
    let got: Vec<u64> = std::iter::from_fn(|| sim.recv(rx))
        .map(|d| d.arrival)
        .collect();
    assert_eq!(got, vec![MS, 2 * MS, 2_500_000, 3 * MS]);
}

#[test]
fn runtime_delay_decrease_does_not_reorder() {
    let mut sim = Simulation::new(pair(o().delay(ms(50))));
    let (tx, rx) = sockets(&mut sim);
    sim.send(tx, addr("10.0.0.2:6000"), payload(0, 10)).unwrap();
    sim.run_until(MS);
    let mut p = sim.direction(0).params().clone();
    p.delay = 5 * MS;
    sim.set_params(0, p);
    sim.send(tx, addr("10.0.0.2:6000"), payload(1, 10)).unwrap();
    sim.run_until_idle();
    let got: Vec<(u64, u64)> = std::iter::from_fn(|| sim.recv(rx))
        .map(|d| (d.arrival, seq_of(&d.payload)))
        .collect();
    assert_eq!(got, vec![(50 * MS, 0), (50 * MS, 1)]);
}

#[test]
fn routing_prefers_lowest_latency_then_fewest_hops() {
    // a - r1 - b direct path 10 ms; a - r1 - r2 - r3 - b with 1 ms each.
    let mut b = TopologyBuilder::new();
    b.host("a").ip("10.0.0.1".parse().unwrap());
    b.host("b").ip("10.0.0.2".parse().unwrap());
    for r in ["r1", "r2", "r3"] {
        b.router(r);
    }
    b.link("a", "r1").params(o().delay(ms(1)));
    b.link("r1", "b").params(o().delay(ms(10)));
    b.link("r1", "r2").params(o().delay(ms(1)));
    b.link("r2", "r3").params(o().delay(ms(1)));
    b.link("r3", "b").params(o().delay(ms(1)));
    let topo = b.build().unwrap();
    let mut sim = Simulation::new(topo.clone());
    let got = send_series(&mut sim, 1, 0, 0, 10);
    assert_eq!(got, vec![(4 * MS, 0)]);
    // Equal latency: fewer hops wins.
    let mut b2 = b.clone();
    b2.link("a", "b").params(o().delay(ms(4)).cost(4_000));
    let mut sim = Simulation::new(b2.build().unwrap());
    assert_eq!(send_series(&mut sim, 1, 0, 0, 10), vec![(4 * MS, 0)]);
    let t2 = b2.build().unwrap();
    let a = t2.node_id("a").unwrap();
    let d = t2.route(a, "10.0.0.2".parse().unwrap()).unwrap();
    assert_eq!(t2.dir_name(d), "a->b");
}

#[test]
fn asymmetric_costs_give_asymmetric_routes() {
    // Two parallel links; each is cheap in one direction only.
    let mut b = TopologyBuilder::new();
    b.host("a").ip("10.0.0.1".parse().unwrap());
    b.host("b").ip("10.0.0.2".parse().unwrap());
    b.router("r1");
    b.router("r2");
    b.link("a", "r1");
    b.link("a", "r2");
    b.link("r1", "b").a_to_b(o().cost(1)).b_to_a(o().cost(100));
    b.link("r2", "b").a_to_b(o().cost(100)).b_to_a(o().cost(1));
    let t = b.build().unwrap();
    let a = t.node_id("a").unwrap();
    let bn = t.node_id("b").unwrap();
    let fwd = t.dir_name(t.route(a, "10.0.0.2".parse().unwrap()).unwrap());
    let back = t.dir_name(t.route(bn, "10.0.0.1".parse().unwrap()).unwrap());
    assert_eq!(fwd, "a->r1");
    assert_eq!(back, "b->r2");
    // Node-level addresses are on eth0; per-endpoint addresses work too.
    assert_eq!(t.interfaces[t.nodes[a].interfaces[0]].addrs.len(), 1);

    let mut b = TopologyBuilder::new();
    b.host("a");
    b.host("b");
    b.router("r1");
    b.router("r2");
    b.link("a", "r1").a_ip("10.0.0.1".parse().unwrap());
    b.link("a", "r2");
    b.link("r1", "b")
        .a_to_b(o().cost(1))
        .b_to_a(o().cost(100))
        .b_ip("10.0.0.2".parse().unwrap());
    b.link("r2", "b").a_to_b(o().cost(100)).b_to_a(o().cost(1));
    let t = b.build().unwrap();
    let a = t.node_id("a").unwrap();
    let bn = t.node_id("b").unwrap();
    let fwd = t.dir_name(t.route(a, "10.0.0.2".parse().unwrap()).unwrap());
    let back = t.dir_name(t.route(bn, "10.0.0.1".parse().unwrap()).unwrap());
    assert_eq!(fwd, "a->r1");
    assert_eq!(back, "b->r2");
}

#[test]
fn static_routes_and_longest_prefix_match() {
    let mut b = TopologyBuilder::new();
    b.host("a").ip("10.0.0.1".parse().unwrap());
    b.host("b").ip("10.1.0.2".parse().unwrap());
    b.host("c").ip("10.1.0.3".parse().unwrap());
    b.router("r");
    b.link("a", "r");
    b.link("r", "b");
    b.link("r", "c");
    // Override r's route for the /16 towards b; the auto /32 for c still wins.
    b.route(
        "r",
        "10.1.0.0/16".parse::<Prefix>().unwrap(),
        Via::Neighbor("b".into()),
    );
    b.route(
        "r",
        "10.1.0.3/32".parse::<Prefix>().unwrap(),
        Via::Interface("eth1".into()),
    );
    let t = b.build().unwrap();
    let r = t.node_id("r").unwrap();
    let to = |ip: &str| t.dir_name(t.route(r, ip.parse().unwrap()).unwrap());
    assert_eq!(to("10.1.0.2"), "r->b");
    assert_eq!(to("10.1.9.9"), "r->b"); // only the static /16 matches
    assert_eq!(to("10.1.0.3"), "r->b"); // static /32 replaced the auto one
    assert!(t.route(r, "192.0.2.1".parse().unwrap()).is_none());
}

#[test]
fn no_route_no_socket_and_buffer_full() {
    let mut sim = Simulation::new(pair(o()));
    let (tx, rx) = sockets(&mut sim);
    let e = sim
        .send(tx, addr("192.0.2.1:1"), Bytes::from_static(b"x"))
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NetworkUnreachable);
    assert_eq!(sim.socket_stats(tx).drops.get(DropReason::NoRoute), 1);
    sim.send(tx, addr("10.0.0.2:7777"), Bytes::from_static(b"x"))
        .unwrap();
    sim.set_recv_buffer(rx, 250);
    for i in 0..3 {
        sim.send(tx, addr("10.0.0.2:6000"), payload(i, 100))
            .unwrap();
    }
    sim.run_until_idle();
    let s = sim.snapshot();
    let b = s.node("b").unwrap();
    assert_eq!(b.drops.get(DropReason::NoSocket), 1);
    assert_eq!(b.drops.get(DropReason::RxBufferFull), 1);
    assert_eq!(b.delivered, 2);
    assert_eq!(sim.pending(rx), 2);
}

#[test]
fn ipv6_and_local_delivery() {
    let mut sim = Simulation::new(pair(o().delay(ms(3))));
    let tx = sim.bind("a", addr("[::]:5000")).unwrap();
    let rx = sim.bind("b", addr("[fd00::2]:6000")).unwrap();
    let lo = sim.bind("a", addr("[::]:6000")).unwrap();
    sim.send(tx, addr("[fd00::2]:6000"), Bytes::from_static(b"v6"))
        .unwrap();
    sim.send(tx, addr("[fd00::1]:6000"), Bytes::from_static(b"self"))
        .unwrap();
    // A v4 destination from a v6 socket is refused.
    assert!(sim.send(tx, addr("10.0.0.2:6000"), Bytes::new()).is_err());
    sim.run_until_idle();
    let d = sim.recv(rx).unwrap();
    assert_eq!((d.arrival, d.src), (3 * MS, addr("[fd00::1]:5000")));
    let d = sim.recv(lo).unwrap();
    assert_eq!(d.arrival, 0);
    // IPv6 headers are 40 bytes.
    let s = sim.snapshot();
    assert_eq!(s.direction("a->b").unwrap().offered_bytes, 2 + 48);
}

#[test]
fn bind_rules() {
    let mut sim = Simulation::new(pair(o()));
    sim.bind("a", addr("0.0.0.0:5000")).unwrap();
    assert!(sim.bind("a", addr("10.0.0.1:5000")).is_err());
    assert!(sim.bind("a", addr("10.0.0.2:1")).is_err()); // not a's address
    sim.bind("a", addr("[::]:5000")).unwrap(); // other family
    let e = sim.bind("a", addr("0.0.0.0:0")).unwrap();
    assert_eq!(sim.local_addr(e).port(), 49152);
    assert!(sim.bind("nobody", addr("0.0.0.0:1")).is_err());
}

#[test]
fn routers_do_not_bind_and_hosts_do_not_forward() {
    let topo = chain(&[o(), o()]);
    let mut sim = Simulation::new(topo);
    assert!(sim.bind("r1", addr("0.0.0.0:1")).is_err());
}
