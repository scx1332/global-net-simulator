//! Real-time flow runner: the built-in traffic generators of
//! [`gns_core::traffic`] driven by threads over in-process sockets.
//!
//! Constant-rate flows are multiplexed over a few sender threads, each
//! sending every due datagram of its flows as one segmented transmit per
//! flow. As-fast-as-possible flows get a sender thread each and use
//! [`OverloadPolicy::Wait`]. Receivers are multiplexed over a few threads
//! that use the poll-based receive API with a thread-unparking waker.

use crate::Network;
use crate::clock::set_timer_slack;
use crate::socket::{OverloadPolicy, RxDatagram, UdpSocket};
use bytes::BytesMut;
use gns_core::Snapshot;
use gns_core::traffic::{
    FlowRate, FlowReport, FlowSink, FlowSource, FlowSpec, Pacer, resolve_flow,
};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::Thread;
use std::time::{Duration, Instant};

/// Options of a real-time run.
#[derive(Clone, Debug)]
pub struct RunOptions {
    /// How long the flows send.
    pub duration: Duration,
    /// Longest wait for the network to drain after the senders stop.
    pub drain_timeout: Duration,
    /// Sender threads for constant-rate flows (at least 1).
    pub sender_threads: usize,
    /// Receiver threads (at least 1).
    pub receiver_threads: usize,
    /// Spin budget of the sender threads' pacing.
    pub spin: Duration,
    /// Most datagrams per segmented send of one flow.
    pub max_batch: usize,
    /// Network time at which the traffic starts (flow start times are
    /// relative to it). `None`, or a time less than 5 ms ahead: 20 ms after
    /// the call, leaving time for setup.
    pub begin_at: Option<Duration>,
}

impl Default for RunOptions {
    fn default() -> Self {
        RunOptions {
            duration: Duration::from_secs(2),
            drain_timeout: Duration::from_secs(10),
            sender_threads: 2,
            receiver_threads: 2,
            spin: Duration::from_micros(50),
            max_batch: 32,
            begin_at: None,
        }
    }
}

/// Result of a real-time run.
#[derive(Debug)]
pub struct RtRun {
    /// One report per flow.
    pub reports: Vec<FlowReport>,
    /// Counters after the drain.
    pub snapshot: Snapshot,
    /// True if the network drained before the timeout.
    pub drained: bool,
    /// Wall time of the whole run.
    pub elapsed: Duration,
}

struct TxFlow {
    socket: UdpSocket,
    source: FlowSource,
    dst: SocketAddr,
    size: usize,
}

struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Sends every due datagram of `f` at `now` as segmented transmits (one
/// datagram per send when sizes vary).
fn send_due(f: &mut TxFlow, now: u64, max_batch: usize) {
    if !f.source.fixed_size() {
        while f.source.next_send().is_some_and(|t| t <= now) {
            let p = f.source.next_payload(now);
            let _ = f.socket.send_bytes_to(p, f.dst);
        }
        return;
    }
    while f.source.next_send().is_some_and(|t| t <= now) {
        let mut buf = BytesMut::with_capacity(f.size * max_batch);
        let mut k = 0;
        while k < max_batch && f.source.next_send().is_some_and(|t| t <= now) {
            buf.extend_from_slice(&f.source.next_payload(now));
            k += 1;
        }
        // Per-datagram failures are counted on the socket.
        let _ = f.socket.send_segments(
            buf.freeze(),
            Some(f.size),
            f.dst,
            None,
            gns_core::Ecn::NotEct,
        );
    }
}

fn pace_thread(net: &Network, mut flows: Vec<TxFlow>, spin: u64, max_batch: usize) -> Vec<TxFlow> {
    set_timer_slack(Duration::from_nanos(1));
    while let Some(next) = flows.iter().filter_map(|f| f.source.next_send()).min() {
        loop {
            let now = net.now();
            if now >= next {
                break;
            }
            let left = next - now;
            if left > spin {
                std::thread::sleep(Duration::from_nanos(left - spin));
            } else {
                std::hint::spin_loop();
            }
        }
        let now = net.now();
        for f in flows.iter_mut() {
            send_due(f, now, max_batch);
        }
    }
    flows
}

fn max_thread(net: &Network, mut f: TxFlow, end: u64, max_batch: usize) -> TxFlow {
    f.socket.set_overload_policy(OverloadPolicy::Wait);
    while net.now() < end {
        let now = net.now();
        let mut buf = BytesMut::with_capacity(f.size * max_batch);
        for _ in 0..max_batch {
            buf.extend_from_slice(&f.source.next_payload(now));
        }
        let _ = f.socket.send_segments(
            buf.freeze(),
            Some(f.size),
            f.dst,
            None,
            gns_core::Ecn::NotEct,
        );
    }
    f
}

fn receive_thread(
    net: &Network,
    mut sinks: Vec<(UdpSocket, FlowSink)>,
    stop: &AtomicBool,
) -> Vec<(UdpSocket, FlowSink)> {
    set_timer_slack(Duration::from_nanos(1));
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let mut buf: Vec<RxDatagram> = Vec::with_capacity(64);
    loop {
        let stopping = stop.load(Ordering::SeqCst);
        let mut got = 0;
        for (s, sink) in sinks.iter_mut() {
            while let Poll::Ready(Ok(n)) = s.poll_recv_bytes(&mut cx, &mut buf, 64) {
                let now = net.now();
                for d in buf.drain(..) {
                    sink.on_datagram(&d.payload, now, d.arrival);
                }
                got += n;
            }
        }
        if got == 0 {
            if stopping {
                break;
            }
            std::thread::park_timeout(Duration::from_millis(20));
        }
    }
    sinks
}

/// Runs `flows` on a started network for `opts.duration`, waits for the
/// network to drain, and reports per flow.
pub fn run_flows(net: &Network, flows: &[FlowSpec], opts: &RunOptions) -> Result<RtRun, String> {
    let started = Instant::now();
    let topo = net.topology();
    let mut cbr: Vec<Vec<TxFlow>> = (0..opts.sender_threads.max(1))
        .map(|_| Vec::new())
        .collect();
    let mut max: Vec<(usize, TxFlow)> = Vec::new();
    let mut rx: Vec<Vec<(usize, UdpSocket, FlowSink)>> = (0..opts.receiver_threads.max(1))
        .map(|_| Vec::new())
        .collect();
    // Start 20 ms from now (after setup) unless told otherwise.
    let now = net.now();
    let begin = opts
        .begin_at
        .map(|b| u64::try_from(b.as_nanos()).unwrap_or(u64::MAX))
        .filter(|&b| b >= now + 5_000_000)
        .unwrap_or(now + 20_000_000);
    let end_all = begin + opts.duration.as_nanos() as u64;
    let mut n_cbr = 0;
    for (i, spec) in flows.iter().enumerate() {
        let ep = resolve_flow(topo, spec, i)?;
        let r = net
            .bind(&spec.to, SocketAddr::new(ep.bind.ip(), ep.dst.port()))
            .map_err(|e| format!("flow '{}': {e}", spec.name))?;
        r.set_recv_buffer_size(64 << 20);
        let s = net
            .bind(&spec.from, ep.bind)
            .map_err(|e| format!("flow '{}': {e}", spec.name))?;
        let start = begin + spec.start;
        let end = spec.duration.map_or(end_all, |d| (start + d).min(end_all));
        let threads = rx.len();
        rx[i % threads].push((i, r, FlowSink::new(ep.ip_overhead)));
        match spec.rate {
            FlowRate::Cbr(rate) => {
                let source =
                    FlowSource::for_flow(i as u32, spec, &ep, rate, start, end, topo.settings.seed);
                let f = TxFlow {
                    socket: s,
                    source,
                    dst: ep.dst,
                    size: spec.size,
                };
                let threads = cbr.len();
                cbr[n_cbr % threads].push(f);
                n_cbr += 1;
            }
            FlowRate::Max => {
                // The pacer only bounds the window; sending is unpaced.
                let pacer = Pacer::new(ep.ip_size, u64::MAX, start, end);
                let f = TxFlow {
                    socket: s,
                    source: FlowSource::new(i as u32, spec.size, ep.ip_size, pacer),
                    dst: ep.dst,
                    size: spec.size,
                };
                max.push((i, f));
            }
        }
    }
    let stop = AtomicBool::new(false);
    let spin = opts.spin.as_nanos() as u64;
    let results: Mutex<Vec<(usize, FlowSource)>> = Mutex::new(Vec::new());
    let sinks_out: Mutex<Vec<(usize, FlowSink)>> = Mutex::new(Vec::new());
    let mut drained = false;
    std::thread::scope(|scope| {
        let mut receivers = Vec::new();
        for group in rx.drain(..) {
            let stop = &stop;
            let sinks_out = &sinks_out;
            receivers.push(scope.spawn(move || {
                let ids: Vec<usize> = group.iter().map(|g| g.0).collect();
                let sinks = group.into_iter().map(|(_, s, k)| (s, k)).collect();
                let done = receive_thread(net, sinks, stop);
                let mut out = sinks_out.lock().expect("sinks");
                for (id, (_, sink)) in ids.into_iter().zip(done) {
                    out.push((id, sink));
                }
            }));
        }
        let mut senders = Vec::new();
        for group in cbr.drain(..).filter(|g| !g.is_empty()) {
            let results = &results;
            senders.push(scope.spawn(move || {
                let done = pace_thread(net, group, spin, opts.max_batch);
                let mut out = results.lock().expect("results");
                for f in done {
                    out.push((usize::MAX, f.source));
                }
            }));
        }
        for (i, f) in max.drain(..) {
            let results = &results;
            senders.push(scope.spawn(move || {
                // Wait for the common start.
                while net.now() < begin {
                    std::thread::sleep(Duration::from_micros(200));
                }
                let done = max_thread(net, f, end_all, opts.max_batch);
                results.lock().expect("results").push((i, done.source));
            }));
        }
        for s in senders {
            let _ = s.join();
        }
        drained = net.wait_idle(opts.drain_timeout);
        stop.store(true, Ordering::SeqCst);
        for r in &receivers {
            r.thread().unpark();
        }
        for r in receivers {
            let _ = r.join();
        }
    });
    let mut sources: Vec<Option<FlowSource>> = (0..flows.len()).map(|_| None).collect();
    for (i, src) in results.into_inner().expect("results") {
        let idx = if i == usize::MAX {
            src.flow_index() as usize
        } else {
            i
        };
        sources[idx] = Some(src);
    }
    let mut sinks: Vec<Option<FlowSink>> = (0..flows.len()).map(|_| None).collect();
    for (i, s) in sinks_out.into_inner().expect("sinks") {
        sinks[i] = Some(s);
    }
    let reports = flows
        .iter()
        .enumerate()
        .map(|(i, spec)| {
            let src = sources[i].as_ref().expect("source");
            let sink = sinks[i].as_ref().expect("sink");
            sink.report(spec, src.sent(), src.sent_bytes(), src.send_window(), true)
        })
        .collect();
    Ok(RtRun {
        reports,
        snapshot: net.snapshot(),
        drained,
        elapsed: started.elapsed(),
    })
}
