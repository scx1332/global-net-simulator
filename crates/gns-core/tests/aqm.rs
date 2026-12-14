//! Queue disciplines against RFC 8289 (CoDel) and RFC 8290 (FQ-CoDel):
//! exact drop and mark times, flow isolation, fairness and overflow.

use bytes::Bytes;
use gns_core::link::{DirectionSeed, Dropped, LinkDirection, Released};
use gns_core::qdisc::{CodelParams, FqCodelParams, QueueDiscipline};
use gns_core::units::QueueLimit;
use gns_core::{DropReason, Ecn, HeaderSizes, LinkParams, Packet, Rate, parse_config};
use std::net::SocketAddr;

const MS: u64 = 1_000_000;

fn seed() -> DirectionSeed {
    DirectionSeed {
        global: 1,
        link_key: 2,
        direction: 0,
    }
}

fn packet(id: u64, src_port: u16, ip_size: usize, ecn: Ecn) -> Packet {
    let src: SocketAddr = format!("10.0.0.1:{src_port}").parse().unwrap();
    let mut p = Packet::udp(
        src,
        "10.0.0.2:9".parse().unwrap(),
        Bytes::from(vec![0u8; ip_size - 28]),
        &HeaderSizes::default(),
        0,
    );
    p.id = id;
    p.ecn = ecn;
    p
}

fn codel(ecn: bool) -> QueueDiscipline {
    QueueDiscipline::Codel(CodelParams {
        target: 5 * MS,
        interval: 100 * MS,
        ecn,
    })
}

/// 8 Mbit/s, no delay, MTU 1000: one 1000-byte packet per millisecond.
fn link(q: QueueDiscipline, limit: u64) -> LinkDirection {
    let p = LinkParams {
        rate: Rate::mbit(8),
        mtu: 1000,
        queue: QueueLimit::Packets(limit),
        qdisc: q,
        ..LinkParams::default()
    };
    p.validate().unwrap();
    let mut d = LinkDirection::new(p, seed());
    d.set_record_drops(true);
    d
}

fn run(d: &mut LinkDirection) -> (Vec<Released>, Vec<Dropped>) {
    let mut out = Vec::new();
    d.poll(u64::MAX, &mut out);
    let mut drops = Vec::new();
    d.take_drops(&mut drops);
    (out, drops)
}

/// RFC 8289 drop times for a queue whose sojourn time stays above target
/// from `above` on, with selections every millisecond: the first drop one
/// interval after `above`, then `drop_next += interval / sqrt(count)`,
/// each at the first selection at or after `drop_next`.
fn expected_drop_times(above: u64, n: usize) -> Vec<u64> {
    let interval = 100 * MS;
    let mut v = vec![above + interval];
    let mut next = above + interval + interval;
    let mut count = 1u64;
    while v.len() < n {
        let at = next.div_ceil(MS) * MS;
        v.push(at);
        count += 1;
        next += (interval as f64 / (count as f64).sqrt()) as u64;
    }
    v
}

#[test]
fn codel_drop_schedule_follows_the_control_law() {
    // 1000 packets at time 0: the packet selected at k ms has a sojourn
    // time of k ms. It reaches the 5 ms target at 5 ms; the first drop
    // comes one interval later, at 105 ms.
    let mut d = link(codel(false), 100_000);
    for i in 0..1000 {
        d.offer(0, packet(i, 1, 1000, Ecn::NotEct));
    }
    let (out, drops) = run(&mut d);
    let times: Vec<u64> = drops.iter().map(|x| x.time).take(8).collect();
    assert_eq!(times, expected_drop_times(5 * MS, 8));
    assert!(drops.iter().all(|x| x.reason == DropReason::Aqm));
    assert_eq!(out.len() + drops.len(), 1000);
    assert_eq!(d.stats().drops.get(DropReason::Aqm), drops.len() as u64);
    assert_eq!(d.stats().ecn_marked, 0);
}

#[test]
fn codel_marks_ecn_capable_packets_on_the_same_schedule() {
    let mut d = link(codel(true), 100_000);
    for i in 0..1000 {
        d.offer(0, packet(i, 1, 1000, Ecn::Ect0));
    }
    let (out, drops) = run(&mut d);
    assert!(drops.is_empty());
    assert_eq!(out.len(), 1000);
    // A marked packet is transmitted at its selection time and released
    // 1 ms later.
    let marked: Vec<u64> = out
        .iter()
        .filter(|r| r.packet.ecn == Ecn::Ce)
        .map(|r| r.arrival - MS)
        .take(8)
        .collect();
    assert_eq!(marked, expected_drop_times(5 * MS, 8));
    assert_eq!(
        d.stats().ecn_marked,
        out.iter().filter(|r| r.packet.ecn == Ecn::Ce).count() as u64
    );
    // Not-ECT packets are still dropped when ECN marking is on.
    let mut d = link(codel(true), 100_000);
    for i in 0..300 {
        d.offer(0, packet(i, 1, 1000, Ecn::NotEct));
    }
    let (_, drops) = run(&mut d);
    assert_eq!(drops[0].time, 105 * MS);
}

#[test]
fn codel_leaves_short_queues_alone() {
    // Bursts of 4 packets every 10 ms: sojourn times stay below 5 ms.
    let mut d = link(codel(false), 100_000);
    for b in 0..200u64 {
        for i in 0..4 {
            d.offer(b * 10 * MS, packet(b * 4 + i, 1, 1000, Ecn::NotEct));
        }
    }
    let (out, drops) = run(&mut d);
    assert!(drops.is_empty());
    assert_eq!(out.len(), 800);
}

#[test]
fn codel_does_not_drop_the_last_packet() {
    // A single standing packet of one MTU never counts as a standing queue
    // (the backlog after the dequeue is at most one maximum-size frame).
    let mut d = link(codel(false), 100_000);
    for i in 0..2 {
        d.offer(0, packet(i, 1, 1000, Ecn::NotEct));
    }
    // A sojourn of 200 ms for packet 1, but nothing behind it.
    d.set_params(
        0,
        LinkParams {
            rate: Rate::bps(40_000),
            mtu: 1000,
            queue: QueueLimit::Packets(100),
            qdisc: codel(false),
            ..LinkParams::default()
        },
    );
    let (out, drops) = run(&mut d);
    assert!(drops.is_empty());
    assert_eq!(out.len(), 2);
}

#[test]
fn codel_resumes_near_the_previous_drop_rate() {
    // RFC 8289: re-entering the dropping state soon after leaving it starts
    // with count = (count - lastcount) instead of 1, so drops come faster.
    let mut d = link(codel(false), 100_000);
    for i in 0..400 {
        d.offer(0, packet(i, 1, 1000, Ecn::NotEct));
    }
    let (out, first) = run(&mut d);
    // The queue drained; a second standing queue builds 50 ms later.
    let t0 = out.last().unwrap().arrival + 50 * MS;
    for i in 0..400 {
        d.offer(t0, packet(1000 + i, 1, 1000, Ecn::NotEct));
    }
    let (_, second) = run(&mut d);
    let gaps =
        |v: &[Dropped]| -> Vec<u64> { v.windows(2).map(|w| w[1].time - w[0].time).collect() };
    let g1 = gaps(&first);
    let g2 = gaps(&second);
    assert!(first.len() >= 3 && second.len() >= 3);
    // The first gaps of the second episode are shorter than those of the
    // first episode (100 ms, 71 ms, ...).
    assert!(g2[0] < g1[0], "{g1:?} {g2:?}");
}

fn fq(quantum: u32, flows: u32) -> QueueDiscipline {
    QueueDiscipline::FqCodel(FqCodelParams {
        codel: CodelParams {
            // Long enough that CoDel never acts in the scheduling tests.
            target: 86_400_000 * MS / 1000,
            interval: 86_400_000 * MS / 1000,
            ecn: false,
        },
        flows,
        quantum,
    })
}

#[test]
fn fq_codel_serves_a_new_sparse_flow_first() {
    // Flow A has 100 packets queued at 0; one packet of flow B arrives at
    // 10.5 ms. It is selected when the transmission in progress ends
    // (11 ms) and released 1 ms later, not after A's backlog.
    let mut d = link(fq(0, 1024), 10_000);
    for i in 0..100 {
        d.offer(0, packet(i, 1, 1000, Ecn::NotEct));
    }
    d.offer(10_500_000, packet(1000, 2, 1000, Ecn::NotEct));
    let (out, _) = run(&mut d);
    let b = out.iter().find(|r| r.packet.id == 1000).unwrap();
    assert_eq!(b.arrival, 12 * MS);
    // With drop-tail it would wait for all of A.
    let mut d = link(QueueDiscipline::DropTail, 10_000);
    for i in 0..100 {
        d.offer(0, packet(i, 1, 1000, Ecn::NotEct));
    }
    d.offer(10_500_000, packet(1000, 2, 1000, Ecn::NotEct));
    let (out, _) = run(&mut d);
    assert_eq!(out.last().unwrap().packet.id, 1000);
}

#[test]
fn fq_codel_shares_bytes_fairly() {
    // Flow A sends 1000-byte packets, flow B 250-byte packets, both
    // backlogged. Deficit round robin gives each the same bytes, within
    // one quantum, over any prefix of the schedule.
    let mut d = link(fq(1000, 1024), 100_000);
    for i in 0..400 {
        d.offer(0, packet(i, 1, 1000, Ecn::NotEct));
    }
    for i in 0..1600 {
        d.offer(0, packet(10_000 + i, 2, 250, Ecn::NotEct));
    }
    let (out, _) = run(&mut d);
    let (mut a, mut b) = (0i64, 0i64);
    for r in out.iter().take(1500) {
        if r.packet.id < 10_000 {
            a += 1000;
        } else {
            b += 250;
        }
        assert!((a - b).abs() <= 2000, "a {a} b {b}");
    }
    assert!(a > 100_000 && b > 100_000);
}

#[test]
fn fq_codel_overflow_drops_from_the_fattest_flow() {
    // Limit 10 packets: flow A holds 8, flow B 2 (plus one in
    // transmission). A new packet of B overflows the queue; the head of A,
    // the flow with the most bytes, is dropped.
    let mut d = link(fq(0, 1024), 10);
    for i in 0..9 {
        d.offer(0, packet(i, 1, 1000, Ecn::NotEct));
    }
    for i in 0..2 {
        d.offer(0, packet(100 + i, 2, 1000, Ecn::NotEct));
    }
    let mut drops = Vec::new();
    d.take_drops(&mut drops);
    assert!(drops.is_empty());
    d.offer(0, packet(102, 2, 1000, Ecn::NotEct));
    d.take_drops(&mut drops);
    assert_eq!(drops.len(), 1);
    assert_eq!(drops[0].reason, DropReason::QueueFull);
    // Packet 0 is in transmission; the head of A's queue is packet 1.
    assert_eq!(drops[0].packet.id, 1);
}

#[test]
fn fq_codel_with_one_bucket_is_codel() {
    let mk = |q| {
        let mut d = link(q, 100_000);
        for i in 0..1000 {
            d.offer(0, packet(i, (i % 7) as u16 + 1, 1000, Ecn::NotEct));
        }
        let (_, drops) = run(&mut d);
        drops.iter().map(|x| x.time).collect::<Vec<_>>()
    };
    let single = QueueDiscipline::FqCodel(FqCodelParams {
        codel: CodelParams {
            target: 5 * MS,
            interval: 100 * MS,
            ecn: false,
        },
        flows: 1,
        quantum: 0,
    });
    assert_eq!(mk(single), mk(codel(false)));
}

#[test]
fn qdisc_change_at_runtime_keeps_queued_packets() {
    let mut d = link(QueueDiscipline::DropTail, 1000);
    for i in 0..50 {
        d.offer(0, packet(i, (i % 3) as u16 + 1, 1000, Ecn::NotEct));
    }
    let mut p = d.params().clone();
    p.qdisc = fq(0, 16);
    d.set_params(10 * MS, p);
    let (out, drops) = run(&mut d);
    assert!(drops.is_empty());
    assert_eq!(out.len(), 50);
    // The first 10 left in admission order before the change.
    let first: Vec<u64> = out.iter().take(10).map(|r| r.packet.id).collect();
    assert_eq!(first, (0..10).collect::<Vec<_>>());
}

#[test]
fn qdisc_configuration() {
    let cfg = parse_config(
        r#"
        [[host]]
        name = "a"
        [[host]]
        name = "b"
        [[link]]
        a = "a"
        b = "b"
        rate = "10mbit"
        a_to_b = { qdisc = { kind = "codel", target = "2ms", ecn = true } }
        b_to_a = { qdisc = "fq_codel", burst = "3kB" }
        "#,
    )
    .unwrap();
    let t = cfg.build().unwrap();
    assert_eq!(
        t.dir_params(0).qdisc,
        QueueDiscipline::Codel(CodelParams {
            target: 2 * MS,
            interval: 100 * MS,
            ecn: true
        })
    );
    assert_eq!(t.dir_params(1).qdisc, QueueDiscipline::fq_codel());
    assert_eq!(t.dir_params(1).burst, 3000);
    for bad in [
        r#"qdisc = "red""#,
        r#"qdisc = { kind = "codel", flows = 4 }"#,
        r#"qdisc = { kind = "fq_codel", target = "0ms" }"#,
        r#"qdisc = { kind = "drop_tail", ecn = true }"#,
    ] {
        let src = format!(
            "[[host]]\nname = \"a\"\n[[host]]\nname = \"b\"\n[[link]]\na = \"a\"\nb = \"b\"\n{bad}\n"
        );
        let r = parse_config(&src).and_then(|c| c.build());
        assert!(r.is_err(), "{bad}");
    }
}
