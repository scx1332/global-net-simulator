//! Exact tests of runtime dynamics (design section 5): the admission
//! horizon, parameter changes, link state, the timeline, the token bucket,
//! and parameter bounds.

mod common;

use bytes::Bytes;
use common::*;
use gns_core::link::{DirectionSeed, LinkDirection, Released};
use gns_core::timeline::{Event, EventAction, Ramp, Target};
use gns_core::units::QueueLimit;
use gns_core::{
    Admission, DelaySpec, DropReason, HeaderSizes, LinkOverrides, LinkParams, Packet, Rate,
    Simulation, TopologyBuilder, parse_config,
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

fn seed() -> DirectionSeed {
    DirectionSeed {
        global: 1,
        link_key: 2,
        direction: 0,
    }
}

fn packet(id: u64, payload: usize) -> Packet {
    let mut p = Packet::udp(
        addr("10.0.0.1:1"),
        addr("10.0.0.2:2"),
        Bytes::from(vec![0u8; payload]),
        &HeaderSizes::default(),
        0,
    );
    p.id = id;
    p
}

fn dir(params: LinkParams) -> LinkDirection {
    LinkDirection::new(params, seed())
}

fn params(rate: Rate, delay: u64) -> LinkParams {
    LinkParams {
        rate,
        delay,
        queue: QueueLimit::Packets(10_000),
        ..LinkParams::default()
    }
}

fn drain(d: &mut LinkDirection, until: u64) -> Vec<(u64, u64)> {
    let mut out: Vec<Released> = Vec::new();
    d.poll(until, &mut out);
    out.into_iter().map(|r| (r.arrival, r.packet.id)).collect()
}

#[test]
fn polling_ahead_does_not_make_offers_late() {
    // A poll that starts no transmission decides nothing: an offer at an
    // earlier time is still exact (real-time hand-offs rely on this).
    let mut d = dir(params(Rate::mbit(8), 10 * MS));
    let mut out = Vec::new();
    d.poll(50 * MS, &mut out);
    assert_eq!(d.offer(20 * MS, packet(1, P1000)), Admission::Accepted);
    assert_eq!(d.stats().late_admissions, 0);
    assert_eq!(drain(&mut d, u64::MAX), vec![(31 * MS, 1)]);
}

#[test]
fn offers_before_a_decision_are_late() {
    let mut d = dir(params(Rate::mbit(8), 0));
    d.offer(10 * MS, packet(1, P1000));
    // The transmission of packet 1 started at 10 ms; an offer at 5 ms is
    // admitted at 10 ms and counted late by 5 ms.
    d.offer(5 * MS, packet(2, P1000));
    let st = d.stats();
    assert_eq!(st.late_admissions, 1);
    assert_eq!(st.admission_lag.max(), 5 * MS);
    assert_eq!(drain(&mut d, u64::MAX), vec![(11 * MS, 1), (12 * MS, 2)]);
}

#[test]
fn change_applies_to_transmissions_starting_at_its_time() {
    // Two 1000-byte packets at 8 Mbit/s: the second starts at 1 ms. A rate
    // change at exactly 1 ms applies to it (0.5 ms at 16 Mbit/s).
    let mut d = dir(params(Rate::mbit(8), 0));
    d.offer(0, packet(1, P1000));
    d.offer(0, packet(2, P1000));
    let t = d.set_params(MS, params(Rate::mbit(16), 0));
    assert_eq!(t, MS);
    assert_eq!(d.stats().late_changes, 0);
    assert_eq!(drain(&mut d, u64::MAX), vec![(MS, 1), (1_500_000, 2)]);
}

#[test]
fn timeline_change_precedes_wake_ups_at_the_same_time() {
    // Same as above through the simulation: the scheduled change at 1 ms is
    // applied before the wake-up at 1 ms that starts packet 2.
    let mut b = TopologyBuilder::new();
    b.host("a").ip("10.0.0.1".parse().unwrap());
    b.host("b").ip("10.0.0.2".parse().unwrap());
    b.link("a", "b").params(o().rate(Rate::mbit(8)));
    b.event(Event::new(
        MS,
        Target::Direction("a->b".into()),
        EventAction::Set(o().rate(Rate::mbit(16))),
    ));
    let mut sim = Simulation::new(b.build().unwrap());
    let (tx, rx) = sockets(&mut sim);
    for i in 0..2 {
        sim.send(tx, addr("10.0.0.2:6000"), payload(i, P1000))
            .unwrap();
    }
    sim.run_until_idle();
    let got: Vec<u64> = std::iter::from_fn(|| sim.recv(rx))
        .map(|d| d.arrival)
        .collect();
    assert_eq!(got, vec![MS, 1_500_000]);
}

#[test]
fn delay_step_keeps_fifo_order() {
    // Delay steps from 120 ms down to 20 ms at 100 ms: packets sent after
    // the step catch up and wait behind the earlier ones (FIFO rule).
    let mut b = TopologyBuilder::new();
    b.host("a").ip("10.0.0.1".parse().unwrap());
    b.host("b").ip("10.0.0.2".parse().unwrap());
    b.link("a", "b").params(o().delay(ms(120)));
    b.event(Event::new(
        100 * MS,
        Target::Link("a--b".into()),
        EventAction::Set(o().delay(ms(20))),
    ));
    let mut sim = Simulation::new(b.build().unwrap());
    let got = send_series(&mut sim, 15, 10 * MS, 0, 100);
    let arrivals: Vec<u64> = got.iter().map(|g| g.0 / MS).collect();
    // Sent at 0..=90 ms: +120 ms. Sent at 100..=200: +20 ms, but not
    // before 210 ms (the last 120 ms packet).
    assert_eq!(
        arrivals,
        vec![
            120, 130, 140, 150, 160, 170, 180, 190, 200, 210, 210, 210, 210, 210, 210
        ]
    );
    let seqs: Vec<u64> = got.iter().map(|g| g.1).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn link_down_drops_queue_and_propagation_then_recovers() {
    // 8 Mbit/s, 10 ms: 1000-byte packets sent every 1 ms from 0 to 29 ms.
    // Down from 15 ms to 20 ms.
    let mut b = TopologyBuilder::new();
    b.host("a").ip("10.0.0.1".parse().unwrap());
    b.host("b").ip("10.0.0.2".parse().unwrap());
    b.link("a", "b")
        .params(o().rate(Rate::mbit(8)).delay(ms(10)));
    b.event(Event::new(
        15 * MS,
        Target::Direction("a->b".into()),
        EventAction::Down {
            duration: Some(5 * MS),
        },
    ));
    let mut sim = Simulation::new(b.build().unwrap());
    let got = send_series(&mut sim, 30, MS, 0, P1000);
    let seqs: Vec<u64> = got.iter().map(|g| g.1).collect();
    // Packet k arrives at k + 11 ms. At 15 ms packets 0..=4 have arrived
    // (arrival at 15 ms counts as arrived); 5..=14 are in propagation or in
    // transmission (14 started at 14 ms) and are lost; 15..=19 are offered
    // while down. From 20 ms the link is idle again.
    let expect: Vec<u64> = (0..=4).chain(20..30).collect();
    assert_eq!(seqs, expect);
    assert_eq!(got[5].0, 31 * MS); // packet 20: sent at 20 ms
    let s = sim.snapshot();
    let st = s.direction("a->b").unwrap();
    assert_eq!(st.drops.get(DropReason::LinkDown), 15);
    assert!(!st.down);
    assert_eq!(st.offered_packets, 30);
    assert_eq!(st.delivered_packets + st.drops.total(), 30);
}

#[test]
fn ramp_steps_at_exact_times() {
    let mut b = TopologyBuilder::new();
    b.host("a").ip("10.0.0.1".parse().unwrap());
    b.host("b").ip("10.0.0.2".parse().unwrap());
    b.link("a", "b").params(o().delay(ms(10)));
    b.event(
        Event::new(
            100 * MS,
            Target::Direction("a->b".into()),
            EventAction::Ramp {
                ramp: Ramp::default().delay(ms(10), ms(50)),
                duration: 40 * MS,
                steps: 4,
            },
        )
        .repeat(2, 100 * MS),
    );
    let topo = b.build().unwrap();
    let times: Vec<u64> = topo
        .timeline
        .changes()
        .iter()
        .map(|c| c.time / MS)
        .collect();
    assert_eq!(
        times,
        vec![100, 110, 120, 130, 140, 200, 210, 220, 230, 240]
    );
    let mut sim = Simulation::new(topo);
    // One packet just after each step of the first repetition.
    let (tx, rx) = sockets(&mut sim);
    for k in 0..5 {
        sim.run_until(100 * MS + k * 10 * MS);
        sim.send(tx, addr("10.0.0.2:6000"), payload(k, 100))
            .unwrap();
    }
    sim.run_until_idle();
    let delays: Vec<u64> = std::iter::from_fn(|| sim.recv(rx))
        .map(|d| (d.arrival - d.sent_at) / MS)
        .collect();
    assert_eq!(delays, vec![10, 20, 30, 40, 50]);
}

#[test]
fn token_bucket_burst_then_rate() {
    // 8 Mbit/s with a 10 kB bucket: ten 1000-byte packets leave at once,
    // the rest one per millisecond.
    let mut p = params(Rate::mbit(8), 0);
    p.burst = 10_000;
    p.validate().unwrap();
    let mut d = dir(p);
    for i in 0..15 {
        d.offer(0, packet(i, P1000));
    }
    let got: Vec<u64> = drain(&mut d, u64::MAX).iter().map(|g| g.0).collect();
    let mut expect = vec![0; 10];
    expect.extend((1..=5).map(|k| k * MS));
    assert_eq!(got, expect);
    // After 30 ms idle the bucket is full again (capped at 10 kB).
    for i in 0..12 {
        d.offer(40 * MS, packet(100 + i, P1000));
    }
    let got: Vec<u64> = drain(&mut d, u64::MAX).iter().map(|g| g.0).collect();
    assert_eq!(got[9], 40 * MS);
    assert_eq!(got[10], 41 * MS);
    assert_eq!(got[11], 42 * MS);
}

#[test]
fn token_bucket_long_run_rate_is_exact() {
    // 3 Mbit/s with a 1500-byte bucket and 1000-byte packets: after the
    // first packet, the n-th departure is at exactly n * 8000 / 3 us.
    let mut p = params(Rate::bps(3_000_000), 0);
    p.burst = 1500;
    let mut d = dir(p);
    for i in 0..3001 {
        d.offer(0, packet(i, P1000));
    }
    let got = drain(&mut d, u64::MAX);
    // Bucket starts with 1500 bytes: packet 0 at 0; packet n (n >= 1)
    // when 1000 * (n + 1) - 1500 bytes have accumulated.
    let at = |n: u64| ((1000 * (n + 1) - 1500) * 8 * 1_000_000_000).div_ceil(3_000_000);
    assert_eq!(got[1].0, at(1));
    assert_eq!(got[3000].0, at(3000));
}

#[test]
fn time_queue_limit_counts_token_bucket() {
    // With a bucket, the predicted wait counts the tokens: a 2 ms limit at
    // 8 Mbit/s admits the burst plus two packets' worth of waiting.
    let mut p = params(Rate::mbit(8), 0);
    p.burst = 3000;
    p.queue = QueueLimit::Time(2 * MS);
    let mut d = dir(p);
    let mut accepted = 0;
    for i in 0..10 {
        if d.offer(0, packet(i, P1000)) == Admission::Accepted {
            accepted += 1;
        }
    }
    // Packets 0..2 use the bucket (wait 0); 3 waits 1 ms, 4 waits 2 ms;
    // 5 would wait 3 ms.
    assert_eq!(accepted, 5);
}

#[test]
fn bounds_and_saturating_conversions() {
    // A delay beyond one day is rejected instead of wrapping.
    let err = parse_config(
        r#"
        [[host]]
        name = "a"
        [[host]]
        name = "b"
        [[link]]
        a = "a"
        b = "b"
        delay = "3000000h"
        "#,
    )
    .unwrap()
    .build()
    .unwrap_err();
    assert!(err.message.contains("exceeds one day"), "{err}");
    // Builder setters saturate instead of truncating.
    let o = LinkOverrides::default().delay(Duration::MAX);
    assert_eq!(o.delay, Some(DelaySpec::Fixed(u64::MAX)));
    let mut b = TopologyBuilder::new();
    b.host("a");
    b.host("b");
    b.link("a", "b").params(o);
    assert!(b.build().is_err());
    // A burst smaller than one frame, or without a rate, is rejected.
    let mut p = LinkParams {
        burst: 1000,
        rate: Rate::mbit(1),
        ..LinkParams::default()
    };
    assert!(p.validate().is_err());
    p.burst = 2000;
    assert!(p.validate().is_ok());
    p.rate = Rate::Unlimited;
    assert!(p.validate().is_err());
}

#[test]
fn timeline_configuration() {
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
        [[event]]
        at = "1s"
        link = "a--b"
        set = { delay = "120ms", loss = "1%" }
        [[event]]
        at = "2s"
        direction = "a->b"
        down = "500ms"
        [[event]]
        at = "3s"
        direction = "b->a"
        ramp = { rate = ["10mbit", "1mbit"] }
        duration = "100ms"
        repeat = 2
        every = "1s"
        "#,
    )
    .unwrap();
    let topo = cfg.build().unwrap();
    let c = topo.timeline.changes();
    // 2 set + down + up + 2 * 11 ramp steps (10 ms steps by default).
    assert_eq!(c.len(), 2 + 2 + 22);
    assert_eq!(c[0].time, 1_000_000_000);
    assert_eq!(c[3].time, 2_500_000_000);
    for (src, msg) in [
        (
            r#"at = "1s"
            link = "nope"
            down = true"#,
            "unknown link",
        ),
        (
            r#"at = "1s"
            link = "a--b"
            set = { delay = "1ms" }
            down = true"#,
            "exactly one of",
        ),
        (
            r#"at = "1s"
            link = "a--b"
            ramp = { delay = ["1ms", "2ms"] }"#,
            "needs 'duration'",
        ),
        (
            r#"at = "1s"
            link = "a--b"
            down = "1s"
            repeat = 3
            every = "1s""#,
            "must be longer",
        ),
        (
            r#"at = "1s"
            link = "a--b"
            set = { burst = "100B" }"#,
            "burst",
        ),
        (
            r#"at = "1s"
            link = "a--b"
            sett = { delay = "1ms" }"#,
            "unknown event key",
        ),
    ] {
        let text = format!(
            "[[host]]\nname = \"a\"\n[[host]]\nname = \"b\"\n[[link]]\na = \"a\"\nb = \"b\"\nrate = \"1mbit\"\n[[event]]\n{src}\n"
        );
        let err = parse_config(&text).and_then(|c| c.build()).expect_err(msg);
        assert!(err.to_string().contains(msg), "{err} should mention {msg}");
        assert!(err.path.starts_with("event[0]"), "{}", err.path);
    }
}

#[test]
fn conservation_with_timeline_and_aqm() {
    // Everything offered is delivered, dropped, or (here) nothing remains.
    let src = r#"
        [simulation]
        seed = 4
        [[host]]
        name = "a"
        [[host]]
        name = "b"
        [[router]]
        name = "r"
        [[link]]
        a = "a"
        b = "r"
        rate = "100mbit"
        [[link]]
        a = "r"
        b = "b"
        rate = "20mbit"
        delay = "5ms"
        queue = "200p"
        qdisc = "fq_codel"
        loss = "1%"
        [[event]]
        at = "200ms"
        link = "r--b"
        down = "100ms"
        [[event]]
        at = "400ms"
        direction = "r->b"
        ramp = { rate = ["20mbit", "5mbit"] }
        duration = "300ms"
        [[flow]]
        from = "a"
        to = "b"
        rate = "30mbit"
        arrivals = "poisson"
        sizes = "exponential"
        size = 600
    "#;
    let cfg = parse_config(src).unwrap();
    let topo = std::sync::Arc::new(cfg.build().unwrap());
    let run = gns_core::traffic::run_virtual(topo, &cfg.flows, 1_000_000_000).unwrap();
    let s = &run.snapshot;
    for l in &s.links {
        for d in &l.directions {
            let st = &d.stats;
            assert_eq!(st.queue_packets + st.in_flight_packets, 0);
            assert_eq!(
                st.offered_packets + st.duplicated,
                st.delivered_packets + st.drops.total(),
                "{}",
                d.name
            );
        }
    }
    let r = &run.reports[0];
    assert_eq!(r.sent, r.received + r.lost);
    let st = s.direction("r->b").unwrap();
    assert!(st.drops.get(DropReason::LinkDown) > 0);
    assert!(st.drops.get(DropReason::Loss) > 0);
}

#[test]
fn oversized_datagrams_are_rejected() {
    let mut sim = Simulation::new(pair(o()));
    let a = sim.bind("a", addr("0.0.0.0:1000")).unwrap();
    let e = sim
        .send(a, addr("10.0.0.2:9"), Bytes::from(vec![0u8; 65_508]))
        .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(sim.socket_stats(a).send_errors, 1);
    sim.send(a, addr("10.0.0.2:9"), Bytes::from(vec![0u8; 65_507]))
        .unwrap();
}
