//! Real-time driver and socket tests. They run briefly and assert generous
//! bounds so that they pass on a loaded machine; the measured numbers are
//! printed (run with `--nocapture` to see them).

use bytes::Bytes;
use gns::core::stats::DropReason;
use gns::core::traffic::{FlowRate, FlowSpec, run_virtual};
use gns::core::units::QueueLimit;
use gns::core::{Ecn, Histogram, LinkOverrides, Rate, Selector, Topology, TopologyBuilder};
use gns::flows::{RunOptions, run_flows};
use gns::{Network, RecvMeta, RtConfig, Transmit, UdpSocket, overload_drops};
use std::io::IoSliceMut;
use std::net::SocketAddr;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

const MS: u64 = 1_000_000;

fn addr(s: &str) -> SocketAddr {
    s.parse().unwrap()
}

fn pair(p: LinkOverrides) -> Topology {
    let mut b = TopologyBuilder::new();
    b.host("a")
        .ip("10.0.0.1".parse().unwrap())
        .ip("fd00::1".parse().unwrap());
    b.host("b")
        .ip("10.0.0.2".parse().unwrap())
        .ip("fd00::2".parse().unwrap());
    b.link("a", "b").params(p);
    b.build().unwrap()
}

fn cfg(workers: usize) -> RtConfig {
    RtConfig {
        workers,
        ..RtConfig::default()
    }
}

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

#[test]
fn sockets_are_send_and_sync() {
    fn check<T: Send + Sync>() {}
    check::<UdpSocket>();
    check::<Network>();
}

#[test]
fn one_datagram_with_delay() {
    let net = Network::start(pair(LinkOverrides::default().delay(ms(10))), cfg(1)).unwrap();
    let a = net.bind("a", addr("0.0.0.0:5000")).unwrap();
    let b = net.bind("b", addr("10.0.0.2:6000")).unwrap();
    let t0 = Instant::now();
    a.send_to(b"hello", addr("10.0.0.2:6000")).unwrap();
    let d = b.recv_bytes().unwrap();
    let wall = t0.elapsed();
    assert_eq!(&d.payload[..], b"hello");
    assert_eq!(d.src, addr("10.0.0.1:5000"));
    assert_eq!(d.dst, addr("10.0.0.2:6000"));
    // Model time is exact; wall time is at least the delay.
    assert_eq!(d.arrival - d.sent_at, 10 * MS);
    assert!(wall >= ms(10), "{wall:?}");
    assert!(wall < ms(500), "{wall:?}");
    println!(
        "one datagram: wall {wall:?}, lateness {} ns",
        b.now() - d.arrival
    );
}

#[test]
fn release_accuracy_sparse_traffic() {
    let net = Network::start(pair(LinkOverrides::default().delay(ms(5))), cfg(1)).unwrap();
    let a = net.bind("a", addr("0.0.0.0:0")).unwrap();
    let b = net.bind("b", addr("0.0.0.0:6000")).unwrap();
    let mut lateness = Histogram::new();
    for i in 0..200u32 {
        a.send_to(&i.to_be_bytes(), addr("10.0.0.2:6000")).unwrap();
        let d = b.recv_bytes().unwrap();
        lateness.record(b.now() - d.arrival);
        std::thread::sleep(Duration::from_micros(700));
    }
    let snap = net.snapshot();
    let rel = snap.direction("a->b").unwrap().release_error.summary();
    let s = lateness.summary();
    println!("sparse: release error {rel:?}");
    println!("sparse: receiver lateness {s:?}");
    assert_eq!(rel.count, 200);
    // Generous: a loaded machine can delay threads by milliseconds.
    assert!(rel.p50 < 2 * MS, "{rel:?}");
    assert!(s.p50 < 5 * MS, "{s:?}");
}

struct ThreadWaker(std::thread::Thread);
impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

#[test]
fn poll_recv_loses_no_wakeups() {
    let net = Network::start(pair(LinkOverrides::default()), cfg(2)).unwrap();
    let a = net.bind("a", addr("0.0.0.0:0")).unwrap();
    let b = net.bind("b", addr("0.0.0.0:6000")).unwrap();
    const N: usize = 20_000;
    let receiver = std::thread::spawn(move || {
        let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        let mut storage = vec![[0u8; 64]; 32];
        let mut meta = vec![RecvMeta::default(); 32];
        let mut got = 0;
        let mut stalls = 0;
        let start = Instant::now();
        while got < N && start.elapsed() < Duration::from_secs(20) {
            let mut bufs: Vec<IoSliceMut<'_>> =
                storage.iter_mut().map(|b| IoSliceMut::new(b)).collect();
            match b.poll_recv(&mut cx, &mut bufs, &mut meta) {
                Poll::Ready(Ok(n)) => {
                    assert!(n <= 32);
                    for m in &meta[..n] {
                        assert_eq!(m.len, 8);
                        assert_eq!(m.dst_ip, Some("10.0.0.2".parse().unwrap()));
                    }
                    got += n;
                }
                Poll::Ready(Err(e)) => panic!("{e}"),
                Poll::Pending => {
                    // A lost wake-up shows up as a full one-second stall.
                    let t = Instant::now();
                    std::thread::park_timeout(Duration::from_secs(1));
                    if t.elapsed() >= Duration::from_millis(990) {
                        stalls += 1;
                    }
                }
            }
        }
        (got, stalls)
    });
    for burst in 0..(N / 100) {
        for i in 0..100 {
            a.send_to(
                &((burst * 100 + i) as u64).to_be_bytes(),
                addr("10.0.0.2:6000"),
            )
            .unwrap();
        }
        if burst % 10 == 0 {
            std::thread::sleep(Duration::from_micros(200));
        }
    }
    let (got, stalls) = receiver.join().unwrap();
    assert_eq!(got, N);
    assert_eq!(stalls, 0);
}

#[test]
fn segmented_transmit_and_metadata() {
    let net = Network::start(pair(LinkOverrides::default().delay(ms(1))), cfg(1)).unwrap();
    let a = net.bind("a", addr("[::]:5000")).unwrap();
    let b = net.bind("b", addr("[::]:6000")).unwrap();
    let contents: Vec<u8> = (0..950u32).map(|i| (i / 100) as u8).collect();
    let t = Transmit {
        destination: addr("[fd00::2]:6000"),
        ecn: Some(Ecn::Ect0),
        contents: &contents,
        segment_size: Some(100),
        src_ip: Some("fd00::1".parse().unwrap()),
    };
    assert_eq!(a.send_transmit(&t).unwrap(), 10);
    let mut out = Vec::new();
    while out.len() < 10 {
        b.recv_batch(&mut out, 64, Some(Duration::from_secs(5)))
            .unwrap();
    }
    for (i, d) in out.iter().enumerate() {
        let len = if i == 9 { 50 } else { 100 };
        assert_eq!(d.payload.len(), len);
        assert!(d.payload.iter().all(|&x| x == i as u8));
        assert_eq!(d.ecn, Ecn::Ect0);
        assert_eq!(d.src, addr("[fd00::1]:5000"));
    }
    // 65 segments are refused; segment size 0 is refused.
    let big = vec![0u8; 65];
    let t65 = Transmit {
        segment_size: Some(1),
        contents: &big,
        ..t
    };
    assert!(a.send_transmit(&t65).is_err());
    let t0 = Transmit {
        segment_size: Some(0),
        ..t
    };
    assert!(a.send_transmit(&t0).is_err());
    // A foreign source address is refused.
    let tf = Transmit {
        src_ip: Some("fd00::2".parse().unwrap()),
        ..t
    };
    assert!(a.send_transmit(&tf).is_err());
}

#[test]
fn segments_are_not_copied() {
    let net = Network::start(pair(LinkOverrides::default()), cfg(1)).unwrap();
    let a = net.bind("a", addr("0.0.0.0:5000")).unwrap();
    let b = net.bind("b", addr("0.0.0.0:6000")).unwrap();
    let payload = Bytes::from(vec![7u8; 64 * 1200]);
    let range = payload.as_ptr() as usize..payload.as_ptr() as usize + payload.len();
    let n = a
        .send_segments(
            payload.clone(),
            Some(1200),
            addr("10.0.0.2:6000"),
            None,
            Ecn::NotEct,
        )
        .unwrap();
    assert_eq!(n, 64);
    let mut out = Vec::new();
    while out.len() < 64 {
        b.recv_batch(&mut out, 64, Some(Duration::from_secs(5)))
            .unwrap();
    }
    for (i, d) in out.iter().enumerate() {
        // Each received datagram is a slice of the sender's buffer.
        assert_eq!(d.payload.as_ptr() as usize, range.start + i * 1200);
        assert!(range.contains(&(d.payload.as_ptr() as usize)));
        assert_eq!(d.payload.len(), 1200);
    }
}

#[test]
fn errors_and_drops_by_reason() {
    let net = Network::start(pair(LinkOverrides::default()), cfg(1)).unwrap();
    let a = net.bind("a", addr("0.0.0.0:5000")).unwrap();
    // No route: send_to fails, transmit counts.
    let e = a.send_to(b"x", addr("192.0.2.1:1")).unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::NetworkUnreachable);
    let t = Transmit {
        destination: addr("192.0.2.1:1"),
        ecn: None,
        contents: b"xy",
        segment_size: Some(1),
        src_ip: None,
    };
    assert_eq!(a.send_transmit(&t).unwrap(), 2);
    assert_eq!(a.stats().drops.get(DropReason::NoRoute), 3);
    // Family mismatch is an error.
    assert!(a.send_to(b"x", addr("[fd00::2]:1")).is_err());
    assert_eq!(a.stats().send_errors, 1);
    // Receive buffer full.
    let b = net.bind("b", addr("0.0.0.0:6000")).unwrap();
    b.set_recv_buffer_size(1000);
    for _ in 0..20 {
        a.send_to(&[0u8; 100], addr("10.0.0.2:6000")).unwrap();
    }
    assert!(net.wait_idle(Duration::from_secs(5)));
    std::thread::sleep(ms(20));
    let s = b.stats();
    assert_eq!(s.rx_packets, 10);
    assert_eq!(s.drops.get(DropReason::RxBufferFull), 10);
    // Closed socket: later datagrams to its port are dropped at the host.
    drop(b);
    a.send_to(b"late", addr("10.0.0.2:6000")).unwrap();
    assert!(net.wait_idle(Duration::from_secs(5)));
    let snap = net.snapshot();
    assert_eq!(snap.node("b").unwrap().drops.get(DropReason::NoSocket), 1);
    assert_eq!(
        snap.node("b").unwrap().drops.get(DropReason::RxBufferFull),
        10
    );
    // Binding rules.
    assert!(net.bind("a", addr("0.0.0.0:5000")).is_err());
    assert!(net.bind("nobody", addr("0.0.0.0:1")).is_err());
}

#[test]
fn local_delivery_is_counted_like_virtual_time() {
    let net = Network::start(pair(LinkOverrides::default()), cfg(1)).unwrap();
    let a1 = net.bind("a", addr("10.0.0.1:5000")).unwrap();
    let a2 = net.bind("a", addr("0.0.0.0:5001")).unwrap();
    a2.set_recv_buffer_size(250);
    for _ in 0..3 {
        a1.send_to(&[1u8; 100], addr("10.0.0.1:5001")).unwrap();
    }
    a1.send_to(b"nobody", addr("10.0.0.1:5999")).unwrap();
    let d = a2.recv_bytes().unwrap();
    // Local delivery takes no time and crosses no link.
    assert_eq!(d.arrival, d.sent_at);
    let n = net.snapshot().node("a").unwrap().clone();
    assert_eq!(n.originated, 4);
    assert_eq!(n.delivered, 2);
    assert_eq!(n.drops.get(DropReason::RxBufferFull), 1);
    assert_eq!(n.drops.get(DropReason::NoSocket), 1);
    assert_eq!(a2.stats().drops.get(DropReason::RxBufferFull), 1);
}

#[test]
fn rate_limit_and_queue_drops_in_real_time() {
    // 10 Mbit/s bottleneck, 100-packet queue, offered 20 Mbit/s for 1 s.
    let p = LinkOverrides::default()
        .delay(ms(5))
        .rate(Rate::mbit(10))
        .queue(QueueLimit::Packets(100));
    let net = Network::start(pair(p), cfg(2)).unwrap();
    let mut f = FlowSpec::cbr("a", "b", Rate::mbit(20));
    f.size = 1222; // 1250-byte IP packets: exactly 1 ms at 10 Mbit/s
    let opts = RunOptions {
        duration: Duration::from_secs(1),
        ..RunOptions::default()
    };
    let run = run_flows(&net, &[f], &opts).unwrap();
    let r = &run.reports[0];
    println!("rate limit: {r:#?}");
    assert!(run.drained);
    // The receive rate is the link rate (10 Mbit/s), within 5 %.
    assert!(
        (r.rx_rate_bps - 10e6).abs() / 10e6 < 0.05,
        "{}",
        r.rx_rate_bps
    );
    // About half of the 1600 packets are lost to the queue.
    let d = run.snapshot.direction("a->b").unwrap();
    assert!(d.drops.get(DropReason::QueueFull) > 500, "{:?}", d.drops);
    assert_eq!(d.drops.get(DropReason::QueueFull), r.lost);
    assert!(d.queue_max_packets <= 100);
    assert_eq!(overload_drops(&run.snapshot), 0);
}

fn check_conservation(s: &gns::core::Snapshot) {
    for l in &s.links {
        for d in &l.directions {
            let st = &d.stats;
            assert_eq!(
                st.offered_packets + st.duplicated,
                st.delivered_packets + st.drops.total() + st.queue_packets + st.in_flight_packets,
                "{}",
                d.name
            );
        }
    }
}

/// Several clients and several servers sharing a bottleneck.
fn clients_servers(clients: usize, servers: usize, bottleneck: Rate) -> Topology {
    let mut b = TopologyBuilder::new();
    b.router("left");
    b.router("right");
    for i in 0..clients {
        b.host(&format!("c{i}"))
            .ip(format!("10.1.0.{}", i + 1).parse().unwrap());
        b.link(&format!("c{i}"), "left")
            .params(LinkOverrides::default().rate(Rate::gbit(1)).delay(ms(1)));
    }
    for i in 0..servers {
        b.host(&format!("s{i}"))
            .ip(format!("10.2.0.{}", i + 1).parse().unwrap());
        b.link("right", &format!("s{i}"))
            .params(LinkOverrides::default().rate(Rate::gbit(1)).delay(ms(1)));
    }
    b.link("left", "right").params(
        LinkOverrides::default()
            .rate(bottleneck)
            .delay(ms(18))
            .queue(QueueLimit::Bytes(4 << 20)),
    );
    b.build().unwrap()
}

#[test]
fn many_hosts_many_flows_shared_bottleneck() {
    let topo = clients_servers(8, 8, Rate::mbit(400));
    let mut flows = Vec::new();
    for i in 0..8 {
        for j in [i, (i + 3) % 8] {
            let mut f = FlowSpec::cbr(&format!("c{i}"), &format!("s{j}"), Rate::mbit(20));
            f.name = format!("c{i}->s{j}");
            flows.push(f);
        }
        let mut back = FlowSpec::cbr(&format!("s{i}"), &format!("c{i}"), Rate::mbit(2));
        back.size = 200;
        back.name = format!("s{i}->c{i}");
        flows.push(back);
    }
    // 16 x 20 Mbit/s = 320 Mbit/s through a 400 Mbit/s bottleneck: no loss.
    let net = Network::start(topo.clone(), cfg(4)).unwrap();
    let opts = RunOptions {
        duration: Duration::from_millis(800),
        ..RunOptions::default()
    };
    let run = run_flows(&net, &flows, &opts).unwrap();
    assert!(run.drained);
    check_conservation(&run.snapshot);
    assert_eq!(overload_drops(&run.snapshot), 0);
    let mut worst = 0u64;
    for r in &run.reports {
        assert!(r.sent > 0);
        assert_eq!(r.lost, 0, "{}", r.name);
        assert_eq!(r.reordered, 0, "{}", r.name);
        worst = worst.max(r.rx_lateness.unwrap().p99);
    }
    // The generator's sockets are closed by now: their counters are in the
    // hosts' totals.
    assert!(run.snapshot.sockets.is_empty());
    let sent: u64 = run.reports.iter().map(|r| r.sent).sum();
    let tx: u64 = run
        .snapshot
        .nodes
        .iter()
        .map(|n| n.closed_sockets.tx_packets)
        .sum();
    assert_eq!(tx, sent);
    println!(
        "many flows: {} flows, worst p99 receive lateness {} us",
        flows.len(),
        worst / 1000
    );
    // Virtual time gives the same delivery counts.
    let v = run_virtual(Arc::new(topo), &flows, 800 * MS).unwrap();
    for (rt, vt) in run.reports.iter().zip(&v.reports) {
        assert_eq!(vt.lost, 0);
        // Modelled latency in virtual time: 20 ms plus serialization.
        assert!(
            vt.latency.p50 >= 20 * MS && vt.latency.p50 < 21 * MS,
            "{:?}",
            vt.latency
        );
        assert!(rt.latency.p50 >= 20 * MS, "{:?}", rt.latency);
    }
}

#[test]
fn loss_pattern_is_reproducible_across_runs() {
    let p = LinkOverrides::default()
        .delay(ms(2))
        .loss(Selector::bernoulli(0.1))
        .queue(QueueLimit::Packets(1_000_000));
    let topo = pair(p);
    let run_once = || {
        let net = Network::start(topo.clone(), cfg(2)).unwrap();
        let a = net.bind("a", addr("0.0.0.0:0")).unwrap();
        let b = net.bind("b", addr("0.0.0.0:6000")).unwrap();
        for i in 0..2000u32 {
            a.send_to(&i.to_be_bytes(), addr("10.0.0.2:6000")).unwrap();
        }
        assert!(net.wait_idle(Duration::from_secs(10)));
        let mut got = Vec::new();
        let mut out = Vec::new();
        while b.try_recv_batch(&mut out, 1000).is_ok() {}
        for d in out {
            got.push(u32::from_be_bytes(d.payload[..4].try_into().unwrap()));
        }
        got
    };
    let x = run_once();
    let y = run_once();
    assert!(x.len() > 1700 && x.len() < 1900, "{}", x.len());
    assert_eq!(x, y);
}

#[test]
fn parameters_change_at_runtime() {
    let net = Network::start(pair(LinkOverrides::default().delay(ms(30))), cfg(1)).unwrap();
    let a = net.bind("a", addr("0.0.0.0:0")).unwrap();
    let b = net.bind("b", addr("0.0.0.0:6000")).unwrap();
    a.send_to(b"1", addr("10.0.0.2:6000")).unwrap();
    let d1 = b.recv_bytes().unwrap();
    assert_eq!(d1.arrival - d1.sent_at, 30 * MS);
    let dir = net.direction_by_name("a->b").unwrap();
    let mut p = net.topology().dir_params(dir).clone();
    p.delay = 2 * MS;
    net.set_params(dir, p).unwrap();
    a.send_to(b"2", addr("10.0.0.2:6000")).unwrap();
    let d2 = b.recv_bytes().unwrap();
    assert_eq!(d2.arrival - d2.sent_at, 2 * MS);
}

#[test]
fn as_fast_as_possible_flow_through_hops() {
    let mut b = TopologyBuilder::new();
    b.host("a").ip("10.0.0.1".parse().unwrap());
    b.host("b").ip("10.0.0.2".parse().unwrap());
    b.router("r1");
    b.router("r2");
    b.link("a", "r1");
    b.link("r1", "r2");
    b.link("r2", "b");
    let net = Network::start(b.build().unwrap(), cfg(3)).unwrap();
    let mut f = FlowSpec::cbr("a", "b", Rate::Unlimited);
    f.rate = FlowRate::Max;
    let opts = RunOptions {
        duration: Duration::from_millis(500),
        ..RunOptions::default()
    };
    let run = run_flows(&net, &[f], &opts).unwrap();
    let r = &run.reports[0];
    let b = run.snapshot.node("b").unwrap();
    println!(
        "max rate, 3 hops, 1200 B: offered to b {} packets, received {} ({:.2} Gbit/s), b drops {:?}",
        b.received,
        r.received,
        r.rx_rate_bps / 1e9,
        b.drops
    );
    assert!(run.drained);
    // Every packet sent arrived at b; any loss is the receiving application
    // not keeping up (receive buffer), never the network.
    assert_eq!(b.received, r.sent);
    assert_eq!(r.lost, b.drops.get(DropReason::RxBufferFull));
    assert_eq!(b.drops.total(), b.drops.get(DropReason::RxBufferFull));
    assert_eq!(r.reordered, 0);
    assert_eq!(overload_drops(&run.snapshot), 0);
    // Even a slow debug build on a busy machine moves this much.
    assert!(r.received > 1000);
    check_conservation(&run.snapshot);
}
