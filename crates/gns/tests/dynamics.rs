//! Real-time tests of the timeline, link state, observation, validity and
//! shutdown behaviour. Generous bounds: they must pass on a loaded machine.

use bytes::Bytes;
use gns::core::capture::{CaptureDirection, CapturePoint, CaptureSink};
use gns::core::stats::DropReason;
use gns::core::timeline::{Event, EventAction, Target};
use gns::core::traffic::{FlowSpec, run_virtual};
use gns::core::{LinkOverrides, Packet, Rate, Topology, TopologyBuilder};
use gns::flows::{RunOptions, run_flows};
use gns::{Network, RtConfig, ValidityThresholds};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MS: u64 = 1_000_000;

fn addr(s: &str) -> SocketAddr {
    s.parse().unwrap()
}

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

fn chain(events: Vec<Event>) -> Topology {
    let mut b = TopologyBuilder::new();
    b.host("a").ip("10.0.0.1".parse().unwrap());
    b.host("b").ip("10.0.0.2".parse().unwrap());
    b.router("r");
    b.link("a", "r")
        .params(LinkOverrides::default().rate(Rate::mbit(100)).delay(ms(1)));
    b.link("r", "b")
        .params(LinkOverrides::default().rate(Rate::mbit(20)).delay(ms(5)));
    for e in events {
        b.event(e);
    }
    b.build().unwrap()
}

#[test]
fn receivers_wake_when_the_network_stops() {
    let mut b = TopologyBuilder::new();
    b.host("a");
    b.host("b");
    b.link("a", "b");
    let net = Network::start(b.build().unwrap(), RtConfig::default()).unwrap();
    let s = Arc::new(net.bind("b", addr("0.0.0.0:7")).unwrap());
    let s2 = s.clone();
    let t = std::thread::spawn(move || s2.recv_bytes().map(|_| ()));
    std::thread::sleep(ms(50));
    let t0 = Instant::now();
    drop(net);
    let r = t.join().unwrap();
    assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::NotConnected);
    assert!(t0.elapsed() < Duration::from_secs(5));
    // Later calls fail at once instead of blocking.
    assert!(s.recv_bytes().is_err());
    assert!(s.try_recv_bytes().is_err());
}

#[test]
fn timeline_outage_matches_virtual_time() {
    // Down 200..400 ms on r->b; a 2 Mbit/s flow of 1228-byte packets
    // (about 204 packets/s). Real time loses the same packets as virtual
    // time, up to packets sent within a few milliseconds of the edges.
    let ev = Event::new(
        220 * MS,
        Target::Direction("r->b".into()),
        EventAction::Down {
            duration: Some(200 * MS),
        },
    );
    let topo = Arc::new(chain(vec![ev]));
    let flow = FlowSpec::cbr("a", "b", Rate::mbit(2));
    let v = run_virtual(topo.clone(), std::slice::from_ref(&flow), 600 * MS).unwrap();
    let net = Network::start(topo, RtConfig::default()).unwrap();
    let opts = RunOptions {
        duration: ms(600),
        ..RunOptions::default()
    };
    let r = run_flows(&net, std::slice::from_ref(&flow), &opts).unwrap();
    let lost_v = v.reports[0].lost as i64;
    let lost_r = r.reports[0].lost as i64;
    println!("outage: lost virtual {lost_v}, real {lost_r}");
    // The real-time run starts 20 ms after the network: the outage covers
    // 200..400 ms of its traffic instead of 220..420 ms; the count of lost
    // packets is the same up to the edges.
    assert!((lost_v - lost_r).abs() <= 3, "{lost_v} vs {lost_r}");
    assert!(lost_v > 30);
    let st = r.snapshot.direction("r->b").unwrap();
    assert!(st.drops.get(DropReason::LinkDown) > 0);
    assert_eq!(st.late_changes, 0);
}

#[test]
fn delay_step_in_real_time() {
    let ev = Event::new(
        200 * MS,
        Target::Link("r--b".into()),
        EventAction::Set(LinkOverrides::default().delay(ms(40))),
    );
    let net = Network::start(chain(vec![ev]), RtConfig::default()).unwrap();
    let a = net.bind("a", addr("0.0.0.0:0")).unwrap();
    let b = net.bind("b", addr("0.0.0.0:6000")).unwrap();
    let mut delays = Vec::new();
    for _ in 0..2 {
        a.send_to(b"x", addr("10.0.0.2:6000")).unwrap();
        let d = b.recv_bytes().unwrap();
        delays.push((d.sent_at, d.arrival - d.sent_at));
        // Past the step.
        while net.now() < 250 * MS {
            std::thread::sleep(ms(5));
        }
    }
    // 1 ms + 5 ms (+ serialization) before, 1 ms + 40 ms after.
    assert!(delays[0].1 < 7 * MS, "{delays:?}");
    assert!(delays[1].1 > 41 * MS && delays[1].1 < 42 * MS, "{delays:?}");
}

#[test]
fn set_up_api_and_validity() {
    let topo = chain(vec![]);
    let net = Network::start(topo, RtConfig::default()).unwrap();
    let d = net.direction_by_name("r->b").unwrap();
    let a = net.bind("a", addr("0.0.0.0:0")).unwrap();
    let b = net.bind("b", addr("0.0.0.0:6000")).unwrap();
    net.set_up(d, false).unwrap();
    for _ in 0..5 {
        a.send_to(b"down", addr("10.0.0.2:6000")).unwrap();
    }
    std::thread::sleep(ms(30));
    net.set_up(d, true).unwrap();
    a.send_to(b"up", addr("10.0.0.2:6000")).unwrap();
    let got = b.recv_bytes().unwrap();
    assert_eq!(&got.payload[..], b"up");
    assert!(net.wait_idle(Duration::from_secs(5)));
    let s = net.snapshot();
    assert_eq!(
        s.direction("r->b").unwrap().drops.get(DropReason::LinkDown),
        5
    );
    let v = net.validity(&s, &ValidityThresholds::default());
    assert_eq!(v.overload_drops, 0);
    assert_eq!(v.worker_failure, None);
    assert!(v.offered_packets >= 12);
    assert!(net.failure().is_none());
    assert!(net.set_up(1000, true).is_err());
}

#[derive(Clone, Default)]
struct Collect(Arc<Mutex<Vec<(usize, u64, CaptureDirection)>>>);

impl CaptureSink for Collect {
    fn capture(&mut self, _: usize, _: &str, _: u64, _: &Packet) {
        unreachable!("the network calls capture_directed");
    }
    fn capture_directed(
        &mut self,
        point: usize,
        _: &str,
        time: u64,
        _: &Packet,
        d: CaptureDirection,
    ) {
        self.0.lock().unwrap().push((point, time, d));
    }
}

#[test]
fn capture_sampling_and_flows() {
    let topo = chain(vec![]);
    let nd = topo.direction_count();
    let host_a = topo.node_id("a").unwrap();
    let r_b = topo.find_direction("r->b").unwrap();
    let net = Network::start(topo, RtConfig::default()).unwrap();
    let sink = Collect::default();
    let cap = net
        .start_capture(
            &[CapturePoint::Host(host_a), CapturePoint::Direction(r_b)],
            Box::new(sink.clone()),
            0,
        )
        .unwrap();
    assert!(
        net.start_capture(&[], Box::new(Collect::default()), 0)
            .is_err()
    );
    net.start_sampling(ms(20), &[r_b]).unwrap();
    net.set_flow_accounting(Some(16)).unwrap();
    let a = net.bind("a", addr("0.0.0.0:4000")).unwrap();
    let b = net.bind("b", addr("0.0.0.0:6000")).unwrap();
    for i in 0..20u8 {
        a.send_to(&[i; 100], addr("10.0.0.2:6000")).unwrap();
        std::thread::sleep(ms(2));
    }
    for _ in 0..20 {
        b.recv_bytes().unwrap();
    }
    std::thread::sleep(ms(60));
    let report = cap.finish().unwrap();
    assert_eq!(report.captured, 40);
    assert_eq!(report.dropped, 0);
    let recs = sink.0.lock().unwrap();
    let out = recs
        .iter()
        .filter(|r| r.0 == nd + host_a && r.2 == CaptureDirection::Outbound)
        .count();
    let rel = recs
        .iter()
        .filter(|r| r.0 == r_b && r.2 == CaptureDirection::Release)
        .count();
    assert_eq!((out, rel), (20, 20));
    // Samples: one direction, every 20 ms, delivered packets add up.
    let samples = net.take_samples();
    assert!(samples.len() >= 4, "{}", samples.len());
    assert!(samples.iter().all(|s| s.direction == "r->b"));
    assert!(samples.windows(2).all(|w| w[0].time < w[1].time));
    let delivered: u64 = samples.iter().map(|s| s.delivered_packets).sum();
    assert_eq!(delivered, 20);
    // Flows: one 5-tuple, 20 sent and delivered, delay 6 ms and a bit.
    let flows = net.flows(16);
    let e = flows.entries();
    assert_eq!(e.len(), 1);
    assert_eq!(e[0].src, addr("10.0.0.1:4000"));
    assert_eq!(e[0].stats.sent_packets, 20);
    assert_eq!(e[0].stats.delivered_packets, 20);
    assert!(e[0].stats.delay_min >= 6 * MS && e[0].stats.delay_max < 7 * MS);
}

#[test]
fn bound_payload_size() {
    let topo = chain(vec![]);
    let net = Network::start(topo, RtConfig::default()).unwrap();
    let a = net.bind("a", addr("0.0.0.0:0")).unwrap();
    let big = Bytes::from(vec![0u8; 65_508]);
    let e = a.send_bytes_to(big, addr("10.0.0.2:9")).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(a.stats().send_errors, 1);
}

#[test]
fn automatic_workers_and_placement() {
    let net = Network::start(chain(vec![]), RtConfig::default()).unwrap();
    // One router: all four directions form one unit, one worker.
    assert_eq!(net.config().workers, 1);
    assert!(net.placement().iter().all(|&w| w == 0));
    let explicit = RtConfig {
        workers: 2,
        link_workers: Some(vec![1, 0]),
        ..RtConfig::default()
    };
    let net = Network::start(chain(vec![]), explicit).unwrap();
    assert_eq!(net.placement(), &[1, 1, 0, 0]);
}

#[derive(Default)]
struct Flag(std::sync::atomic::AtomicBool);

impl std::task::Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

fn two_hosts() -> Topology {
    let mut b = TopologyBuilder::new();
    b.host("a")
        .ip("10.0.0.1".parse().unwrap())
        .ip("fd00::1".parse().unwrap());
    b.host("b").ip("10.0.0.2".parse().unwrap());
    b.link("a", "b");
    b.build().unwrap()
}

#[test]
fn closed_sockets_are_folded_into_host_totals() {
    let net = Network::start(two_hosts(), RtConfig::default()).unwrap();
    let a = net.bind("a", addr("0.0.0.0:0")).unwrap();
    for port in 1..=3u16 {
        let s = net
            .bind("b", SocketAddr::new(addr("10.0.0.2:0").ip(), port))
            .unwrap();
        a.send_to(b"x", SocketAddr::new(addr("10.0.0.2:0").ip(), port))
            .unwrap();
        s.recv_bytes().unwrap();
    }
    let snap = net.snapshot();
    assert_eq!(snap.sockets.len(), 1, "{:?}", snap.sockets);
    assert_eq!(snap.sockets[0].host, "a");
    let b = snap.nodes.iter().find(|n| n.name == "b").unwrap();
    assert_eq!(b.closed_sockets.rx_packets, 3);
    assert_eq!(b.closed_sockets.rx_bytes, 3);
    // The same in virtual time.
    let mut sim = gns::core::Simulation::new(two_hosts());
    let x = sim.bind("a", addr("0.0.0.0:0")).unwrap();
    let y = sim.bind("b", addr("0.0.0.0:9")).unwrap();
    sim.send(x, addr("10.0.0.2:9"), Bytes::from_static(b"hi"))
        .unwrap();
    sim.run_until_idle();
    sim.close(y);
    let snap = sim.snapshot();
    assert_eq!(snap.sockets.len(), 1);
    let b = snap.nodes.iter().find(|n| n.name == "b").unwrap();
    assert_eq!(b.closed_sockets.rx_packets, 1);
}

#[test]
fn stop_through_a_shared_reference_wakes_pollers() {
    let net = Arc::new(Network::start(two_hosts(), RtConfig::default()).unwrap());
    let s = net.bind("b", addr("0.0.0.0:7")).unwrap();
    let a = net.bind("a", addr("0.0.0.0:0")).unwrap();
    let flag = Arc::new(Flag::default());
    let waker = std::task::Waker::from(flag.clone());
    let mut cx = std::task::Context::from_waker(&waker);
    let mut buf = [0u8; 16];
    let mut bufs = [std::io::IoSliceMut::new(&mut buf)];
    let mut meta = [gns::RecvMeta::default()];
    assert!(s.poll_recv(&mut cx, &mut bufs, &mut meta).is_pending());
    let n2 = net.clone();
    let first = std::thread::spawn(move || n2.stop()).join().unwrap();
    assert!(
        flag.0.load(std::sync::atomic::Ordering::SeqCst),
        "not woken"
    );
    match s.poll_recv(&mut cx, &mut bufs, &mut meta) {
        std::task::Poll::Ready(Err(e)) => assert_eq!(e.kind(), std::io::ErrorKind::NotConnected),
        other => panic!("{other:?}"),
    }
    let e = a.send_to(b"x", addr("10.0.0.2:7")).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NotConnected);
    // Idempotent; the final snapshot is kept.
    assert!(net.is_stopped());
    let again = net.stop();
    assert_eq!(first.time, again.time);
    assert_eq!(net.snapshot().time, first.time);
    // A socket bound after the stop fails at once.
    let late = net.bind("b", addr("0.0.0.0:8")).unwrap();
    assert!(late.recv_bytes().is_err());
}

#[test]
fn addresses_by_host_name() {
    let net = Network::start(two_hosts(), RtConfig::default()).unwrap();
    assert_eq!(
        net.addrs_of("a").unwrap(),
        vec![addr("10.0.0.1:0").ip(), addr("[fd00::1]:0").ip()]
    );
    assert_eq!(net.ipv4_of("b"), Some("10.0.0.2".parse().unwrap()));
    assert_eq!(net.ipv6_of("a"), Some("fd00::1".parse().unwrap()));
    assert_eq!(net.ipv6_of("b"), None);
    assert_eq!(net.addrs_of("nobody"), None);
}

#[test]
fn socket_default_ecn_codepoint() {
    let net = Network::start(two_hosts(), RtConfig::default()).unwrap();
    let a = net.bind("a", addr("0.0.0.0:0")).unwrap();
    let b = net.bind("b", addr("0.0.0.0:9")).unwrap();
    a.set_ecn(gns::core::Ecn::Ect0);
    assert_eq!(a.ecn(), gns::core::Ecn::Ect0);
    a.send_to(b"x", addr("10.0.0.2:9")).unwrap();
    assert_eq!(b.recv_bytes().unwrap().ecn, gns::core::Ecn::Ect0);
    // A transmit without a codepoint takes the default; an explicit one
    // wins.
    for (ecn, want) in [
        (None, gns::core::Ecn::Ect0),
        (Some(gns::core::Ecn::Ect1), gns::core::Ecn::Ect1),
    ] {
        a.send_transmit(&gns::Transmit {
            destination: addr("10.0.0.2:9"),
            ecn,
            contents: b"y",
            segment_size: None,
            src_ip: None,
        })
        .unwrap();
        assert_eq!(b.recv_bytes().unwrap().ecn, want);
    }
}

#[test]
fn drops_debug_names_the_reasons() {
    let mut d = gns::core::stats::Drops::default();
    d.add_n(DropReason::QueueFull, 2);
    assert_eq!(format!("{d:?}"), r#"{"queue_full": 2}"#);
}
