//! Property tests of model invariants over random topologies and traffic.

mod common;

use common::*;
use gns_core::sim::SendOptions;
use gns_core::units::QueueLimit;
use gns_core::{
    DropReason, JitterDistribution, LinkOverrides, Rate, Selector, Simulation, Snapshot, Topology,
};
use proptest::prelude::*;
use std::time::Duration;

#[derive(Clone, Debug)]
struct Hop {
    rate_mbit: Option<u64>,
    delay_us: u64,
    jitter_us: u64,
    normal: bool,
    corr: u8,
    queue: QueueLimit,
    loss: u8,
    dup: u8,
    reorder: u8,
    mtu: u32,
}

fn hop(allow_reorder: bool) -> impl Strategy<Value = Hop> {
    (
        prop_oneof![Just(None), (1u64..200).prop_map(Some)],
        0u64..20_000,
        prop_oneof![Just(0u64), 0u64..5_000],
        any::<bool>(),
        0u8..90,
        prop_oneof![
            (0u64..40).prop_map(QueueLimit::Packets),
            (0u64..40_000).prop_map(QueueLimit::Bytes),
            (0u64..5_000_000).prop_map(QueueLimit::Time),
        ],
        prop_oneof![Just(0u8), 0u8..30],
        prop_oneof![Just(0u8), 0u8..20],
        if allow_reorder {
            prop_oneof![Just(0u8), 0u8..20].boxed()
        } else {
            Just(0u8).boxed()
        },
        prop_oneof![Just(1500u32), 600u32..1500],
    )
        .prop_map(
            |(rate_mbit, delay_us, jitter_us, normal, corr, queue, loss, dup, reorder, mtu)| Hop {
                rate_mbit,
                delay_us,
                jitter_us,
                normal,
                corr,
                queue,
                loss,
                dup,
                reorder,
                mtu,
            },
        )
}

fn overrides(h: &Hop) -> LinkOverrides {
    LinkOverrides::default()
        .rate(h.rate_mbit.map_or(Rate::Unlimited, Rate::mbit))
        .delay(Duration::from_micros(h.delay_us))
        .jitter(Duration::from_micros(h.jitter_us))
        .jitter_distribution(if h.normal {
            JitterDistribution::Normal
        } else {
            JitterDistribution::Uniform
        })
        .jitter_correlation(h.corr as f64 / 100.0)
        .queue(h.queue)
        .loss(Selector::bernoulli(h.loss as f64 / 100.0))
        .duplicate(Selector::bernoulli(h.dup as f64 / 100.0))
        .reorder(Selector::bernoulli(h.reorder as f64 / 100.0))
        .mtu(h.mtu)
}

/// (gap to previous send in us, payload size)
fn traffic() -> impl Strategy<Value = Vec<(u64, usize)>> {
    prop::collection::vec((0u64..2_000, 24usize..1472), 1..250)
}

struct Outcome {
    received: Vec<(u64, u64, Vec<u8>)>,
    snapshot: Snapshot,
    sent: u64,
}

fn run(topo: &Topology, sends: &[(u64, usize)], stop_at: Option<u64>) -> (Simulation, Outcome) {
    let mut sim = Simulation::new(topo.clone());
    let (tx, rx) = sockets(&mut sim);
    sim.set_recv_buffer(rx, usize::MAX);
    let mut t = 0;
    for (i, (gap, size)) in sends.iter().enumerate() {
        t += gap * US;
        sim.run_until(t);
        let opts = SendOptions {
            hop_limit: 64,
            ..SendOptions::default()
        };
        sim.send_with(tx, addr("10.0.0.2:6000"), payload(i as u64, *size), opts)
            .unwrap();
    }
    match stop_at {
        Some(s) => sim.run_until(t + s),
        None => {
            sim.run_until_idle();
        }
    }
    let mut received = Vec::new();
    while let Some(d) = sim.recv(rx) {
        received.push((d.arrival, seq_of(&d.payload), d.payload.to_vec()));
    }
    let snapshot = sim.snapshot();
    (
        sim,
        Outcome {
            received,
            snapshot,
            sent: sends.len() as u64,
        },
    )
}

fn check_conservation(sim: &Simulation, out: &Outcome) -> Result<(), TestCaseError> {
    let s = &out.snapshot;
    let mut duplicated = 0;
    let mut drops = 0;
    let mut waiting = 0;
    for (d, dir) in s.links.iter().flat_map(|l| l.directions.iter()).enumerate() {
        let st = &dir.stats;
        let ld = sim.direction(d);
        let in_dir = ld.queued() as u64 + ld.in_flight() as u64;
        prop_assert_eq!(
            st.offered_packets + st.duplicated,
            st.delivered_packets + st.drops.total() + in_dir,
            "direction {}",
            dir.name
        );
        prop_assert_eq!(st.queue_packets + st.in_flight_packets, in_dir);
        duplicated += st.duplicated;
        drops += st.drops.total();
        waiting += in_dir;
    }
    for n in &s.nodes {
        let st = &n.stats;
        prop_assert_eq!(
            st.received + st.originated,
            st.forwarded + st.delivered + st.drops.total() + st.originated
        );
        drops += st.drops.total();
    }
    // End to end: every packet sent (and every copy made) is received,
    // dropped with a reason, or still in the network.
    prop_assert_eq!(
        out.sent + duplicated,
        out.received.len() as u64 + drops + waiting
    );
    Ok(())
}

fn ordered(received: &[(u64, u64, Vec<u8>)]) -> bool {
    received
        .windows(2)
        .all(|w| w[0].1 <= w[1].1 && w[0].0 <= w[1].0)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 96, ..ProptestConfig::default() })]

    #[test]
    fn conservation(hops in prop::collection::vec(hop(true), 1..5), sends in traffic(), stop in prop::option::of(0u64..30_000_000), seed in any::<u64>()) {
        let mut topo = chain(&hops.iter().map(overrides).collect::<Vec<_>>());
        topo.settings.seed = seed;
        let (sim, out) = run(&topo, &sends, stop);
        check_conservation(&sim, &out)?;
        if stop.is_none() {
            prop_assert!(sim.next_event_time().is_none());
        }
    }

    #[test]
    fn no_reordering_without_the_knob(hops in prop::collection::vec(hop(false), 1..5), sends in traffic(), seed in any::<u64>()) {
        let mut topo = chain(&hops.iter().map(overrides).collect::<Vec<_>>());
        topo.settings.seed = seed;
        let (_, out) = run(&topo, &sends, None);
        prop_assert!(ordered(&out.received), "received out of order: {:?}",
            out.received.iter().map(|r| (r.0, r.1)).collect::<Vec<_>>());
    }

    #[test]
    fn determinism(hops in prop::collection::vec(hop(true), 1..4), sends in traffic(), seed in any::<u64>()) {
        let mut topo = chain(&hops.iter().map(overrides).collect::<Vec<_>>());
        topo.settings.seed = seed;
        let (_, a) = run(&topo, &sends, None);
        let (_, b) = run(&topo, &sends, None);
        prop_assert_eq!(&a.received, &b.received);
        prop_assert_eq!(serde_json::to_string(&a.snapshot).unwrap(), serde_json::to_string(&b.snapshot).unwrap());
    }

    #[test]
    fn bounded_queues(hops in prop::collection::vec(hop(true), 1..4), sends in traffic()) {
        let topo = chain(&hops.iter().map(overrides).collect::<Vec<_>>());
        let (_, out) = run(&topo, &sends, None);
        for (d, dir) in out.snapshot.links.iter().flat_map(|l| l.directions.iter()).enumerate() {
            let p = topo.dir_params(d);
            match p.queue {
                QueueLimit::Packets(n) => prop_assert!(dir.stats.queue_max_packets <= n),
                QueueLimit::Bytes(b) => prop_assert!(dir.stats.queue_max_bytes <= b),
                QueueLimit::Time(_) => {}
            }
            if p.rate == Rate::Unlimited {
                prop_assert_eq!(dir.stats.queue_max_packets, 0);
            }
        }
    }

    #[test]
    fn delay_bounds_without_queueing(delay_us in 0u64..50_000, jitter_us in 0u64..10_000, sends in traffic()) {
        // Unlimited rate, uniform jitter, FIFO rule: every packet's delay is
        // at least delay - jitter, and at most delay + jitter unless the
        // FIFO rule held it behind its predecessor.
        let p = LinkOverrides::default().delay(Duration::from_micros(delay_us)).jitter(Duration::from_micros(jitter_us));
        let topo = pair(p);
        let (sim, out) = run(&topo, &sends, None);
        let lo = (delay_us.saturating_sub(jitter_us)) * US;
        let mut send_times = Vec::new();
        let mut t = 0;
        for (gap, _) in &sends { t += gap * US; send_times.push(t); }
        let mut prev = 0;
        for (arrival, seq, _) in &out.received {
            let d = arrival - send_times[*seq as usize];
            prop_assert!(d >= lo);
            prop_assert!(d <= (delay_us + jitter_us) * US || *arrival == prev);
            prev = *arrival;
        }
        prop_assert_eq!(sim.snapshot().direction("a->b").unwrap().drops.get(DropReason::Loss), 0);
    }
}
