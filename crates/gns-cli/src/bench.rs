//! `gns bench`: the simulator's own throughput ceiling and timing accuracy.

use crate::run::{duration, timer_slack};
use clap::{Args, Subcommand};
use gns::flows::{RunOptions, run_flows};
use gns::{Network, RtConfig, overload_drops};
use gns_core::stats::DropReason;
use gns_core::traffic::{FlowRate, FlowSpec};
use gns_core::units::{format_duration, parse_rate};
use gns_core::{LinkOverrides, Rate, Topology, TopologyBuilder};
use serde::Serialize;
use std::time::Duration;

#[derive(Subcommand)]
pub enum BenchCommand {
    /// Packets/s and Gbit/s through chains of hops with as-fast-as-possible
    /// flows (one independent chain per flow).
    Throughput(ThroughputArgs),
    /// Release-time error of a single link at several loads, with and
    /// without spinning.
    Timing(TimingArgs),
    /// Many constant-rate flows between many clients and servers through
    /// one shared link: does the simulator keep up, and how accurately.
    Shared(SharedArgs),
}

#[derive(Args)]
pub struct SharedArgs {
    /// Numbers of flows (each with its own client, server and two sockets).
    #[arg(long, value_delimiter = ',', default_value = "16,64,256")]
    flows: Vec<usize>,
    /// Aggregate offered rates (IP level), split evenly over the flows.
    #[arg(long, value_delimiter = ',', default_value = "1gbit,10gbit")]
    total: Vec<String>,
    /// UDP payload size.
    #[arg(long, default_value_t = 1200)]
    size: usize,
    /// Worker thread counts (0 = automatic).
    #[arg(long, value_delimiter = ',', default_value = "0,4")]
    workers: Vec<usize>,
    /// Assignment of links to workers.
    #[arg(long, value_enum, default_value_t = Placement::Auto)]
    placement: Placement,
    /// Delay of the shared link.
    #[arg(long, default_value = "18ms", value_parser = duration)]
    delay: u64,
    /// Start times of the flows.
    #[arg(long, value_enum, default_value_t = Phase::Staggered)]
    phase: Phase,
    /// Duration of each measurement.
    #[arg(long, default_value = "1s", value_parser = duration)]
    duration: u64,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

/// Relative start times of the flows of `gns bench shared`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// Flow `i` of `n` starts `i / n` of a packet interval after flow 0, so
    /// the aggregate is evenly spaced.
    Staggered,
    /// All flows start together: every flow sends at the same instants, so
    /// packets arrive in bursts of `n`.
    Aligned,
}

#[derive(Args)]
pub struct ThroughputArgs {
    /// Hops (links) between sender and receiver.
    #[arg(long, value_delimiter = ',', default_value = "1,2,4")]
    hops: Vec<usize>,
    /// UDP payload sizes in bytes.
    #[arg(long, value_delimiter = ',', default_value = "64,1200,9000")]
    sizes: Vec<usize>,
    /// Worker thread counts (0 = automatic).
    #[arg(long, value_delimiter = ',', default_value = "1,2,4,8")]
    workers: Vec<usize>,
    /// Flows (independent chains); 0 = min(workers, 4), or 4 with automatic
    /// workers.
    #[arg(long, default_value_t = 0)]
    flows: usize,
    /// Duration of each measurement.
    #[arg(long, default_value = "1s", value_parser = duration)]
    duration: u64,
    /// Propagation delay of every link.
    #[arg(long, default_value = "0", value_parser = duration)]
    delay: u64,
    /// Assignment of links to workers.
    #[arg(long, value_enum, default_value_t = Placement::Auto)]
    placement: Placement,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

/// How a benchmark assigns links to workers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Placement {
    /// The driver's default (`Placement::Auto`): connected groups of links
    /// stay on one worker; large groups are split into contiguous parts.
    Auto,
    /// The driver's default weighted by the expected load of the flows
    /// (what `gns run` uses).
    Flows,
    /// Link `l` on worker `l % workers`. In the chain topology every hop
    /// then crosses to another worker.
    RoundRobin,
    /// Throughput benchmark only: all links of flow `f` on worker
    /// `f % workers`, given explicitly.
    PerFlow,
}

/// Placement settings for `RtConfig`.
fn placement(
    p: Placement,
    topo: &Topology,
    flows: &[FlowSpec],
    per_flow: impl FnOnce() -> Vec<usize>,
) -> (gns::Placement, Option<Vec<usize>>) {
    match p {
        Placement::Auto => (gns::Placement::Auto, None),
        Placement::Flows => (
            gns::Placement::Weighted(gns::placement::expected_load(topo, flows)),
            None,
        ),
        Placement::RoundRobin => (gns::Placement::RoundRobin, None),
        Placement::PerFlow => (gns::Placement::Auto, Some(per_flow())),
    }
}

#[derive(Args)]
pub struct TimingArgs {
    /// Loads: "idle" (no packets: the cost of waiting), "sparse" (50
    /// packets/s), a packet rate such as "5pps", a bit rate such as
    /// "10mbit", or "max".
    #[arg(
        long,
        value_delimiter = ',',
        default_value = "idle,5pps,sparse,10mbit,1gbit,max"
    )]
    loads: Vec<String>,
    /// Spin budgets (the upper bound with adaptive spinning).
    #[arg(long, value_delimiter = ',', default_value = "0,50us")]
    spins: Vec<String>,
    /// Spin modes: "adaptive" (the default) or "fixed".
    #[arg(long, value_delimiter = ',', default_value = "adaptive,fixed")]
    modes: Vec<String>,
    /// Longest single sleep while a deadline is pending (0: no limit).
    #[arg(long, default_value = "1ms", value_parser = duration)]
    max_nap: u64,
    /// How long an idle worker keeps napping before it parks.
    #[arg(long, value_delimiter = ',', default_value = "1s")]
    lingers: Vec<String>,
    /// Timer slack settings: "default" (operating system) or a duration.
    #[arg(long, value_delimiter = ',', default_value = "1ns")]
    slacks: Vec<String>,
    /// Duration of each measurement.
    #[arg(long, default_value = "1s", value_parser = duration)]
    duration: u64,
    /// Link delay.
    #[arg(long, default_value = "5ms", value_parser = duration)]
    delay: u64,
    /// Link rate ("unlimited" or a rate such as "1gbit"): with a rate at or
    /// below the load, the queue stays busy and the worker has a deadline
    /// every transmission time.
    #[arg(long, default_value = "unlimited")]
    rate: String,
    /// UDP payload size.
    #[arg(long, default_value_t = 1200)]
    size: usize,
    /// Print JSON.
    #[arg(long)]
    json: bool,
}

pub fn bench(cmd: BenchCommand) -> Result<(), String> {
    match cmd {
        BenchCommand::Throughput(a) => throughput(a),
        BenchCommand::Timing(a) => timing(a),
        BenchCommand::Shared(a) => shared(a),
    }
}

/// CPU time (user + system) of this process in seconds, from
/// `/proc/self/stat` (Linux; `None` elsewhere). Resolution 10 ms.
fn cpu_seconds() -> Option<f64> {
    let s = std::fs::read_to_string("/proc/self/stat").ok()?;
    let rest = &s[s.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    // Fields 14 and 15 of the full line are utime and stime; `rest` starts
    // at field 3.
    let utime: f64 = f.get(11)?.parse().ok()?;
    let stime: f64 = f.get(12)?.parse().ok()?;
    Some((utime + stime) / 100.0)
}

/// CPU time (user + system) of the simulator's worker threads in seconds
/// (Linux; `None` elsewhere). Resolution 10 ms.
fn worker_cpu_seconds() -> Option<f64> {
    let mut total = 0.0;
    for e in std::fs::read_dir("/proc/self/task").ok()? {
        let dir = e.ok()?.path();
        let comm = std::fs::read_to_string(dir.join("comm")).ok()?;
        if !comm.starts_with("gns-worker") {
            continue;
        }
        let s = std::fs::read_to_string(dir.join("stat")).ok()?;
        let rest = &s[s.rfind(')')? + 2..];
        let f: Vec<&str> = rest.split_whitespace().collect();
        total += f.get(11)?.parse::<f64>().ok()? + f.get(12)?.parse::<f64>().ok()?;
    }
    Some(total / 100.0)
}

/// `flows` independent chains `sF - rF_1 - ... - dF` of `hops` links.
fn chains(flows: usize, hops: usize, delay: u64, mtu: u32) -> Topology {
    let mut b = TopologyBuilder::new();
    let p = LinkOverrides::default()
        .delay(Duration::from_nanos(delay))
        .mtu(mtu)
        .queue(gns_core::QueueLimit::Packets(100_000));
    for f in 0..flows {
        b.host(&format!("s{f}"))
            .ip(format!("10.{}.0.1", f + 1).parse().unwrap());
        b.host(&format!("d{f}"))
            .ip(format!("10.{}.0.2", f + 1).parse().unwrap());
        let name = |i: usize| {
            if i == 0 {
                format!("s{f}")
            } else if i == hops {
                format!("d{f}")
            } else {
                format!("r{f}_{i}")
            }
        };
        for i in 1..hops {
            b.router(&name(i));
        }
        for i in 0..hops {
            b.link(&name(i), &name(i + 1)).params(p.clone());
        }
    }
    b.build().expect("valid benchmark topology")
}

#[derive(Serialize)]
struct ThroughputRow {
    placement: Placement,
    hops: usize,
    size: usize,
    workers: usize,
    flows: usize,
    threads: usize,
    network_mpps: f64,
    network_gbps: f64,
    app_mpps: f64,
    app_gbps: f64,
    rx_buffer_drops: u64,
    overload_drops: u64,
    cpu_percent: Option<f64>,
}

fn throughput(a: ThroughputArgs) -> Result<(), String> {
    let mut rows = Vec::new();
    if !a.json {
        println!(
            "{:>4} {:>6} {:>7} {:>5} {:>7} {:>10} {:>10} {:>10} {:>10} {:>9} {:>8} {:>6}",
            "hops",
            "size",
            "workers",
            "flows",
            "threads",
            "net Mpps",
            "net Gbit/s",
            "app Mpps",
            "app Gbit/s",
            "rx drops",
            "overload",
            "cpu%"
        );
    }
    for &hops in &a.hops {
        for &size in &a.sizes {
            for &workers in &a.workers {
                let flows = match (a.flows, workers) {
                    (0, 0) => 4,
                    (0, w) => w.min(4),
                    (f, _) => f,
                };
                let topo = chains(flows, hops, a.delay, 9216);
                let ip = topo.settings.headers.ip_size(false, size) as f64;
                let specs: Vec<FlowSpec> = (0..flows)
                    .map(|f| {
                        let mut s =
                            FlowSpec::cbr(&format!("s{f}"), &format!("d{f}"), Rate::Unlimited);
                        s.rate = FlowRate::Max;
                        s.size = size;
                        s
                    })
                    .collect();
                let links = topo.links.len();
                let (placement, link_workers) = placement(a.placement, &topo, &specs, || {
                    (0..links).map(|l| (l / hops) % workers.max(1)).collect()
                });
                let net = Network::start(
                    topo,
                    RtConfig {
                        workers,
                        link_workers,
                        placement,
                        ..RtConfig::default()
                    },
                )
                .map_err(|e| e.to_string())?;
                let workers = net.config().workers;
                let receivers = flows.min(4);
                let opts = RunOptions {
                    duration: Duration::from_nanos(a.duration),
                    receiver_threads: receivers,
                    ..RunOptions::default()
                };
                let cpu0 = cpu_seconds();
                let run = run_flows(&net, &specs, &opts)?;
                let cpu1 = cpu_seconds();
                drop(net);
                let secs = a.duration as f64 / 1e9;
                let arrived: u64 = (0..flows)
                    .map(|f| {
                        run.snapshot
                            .node(&format!("d{f}"))
                            .map_or(0, |n| n.received)
                    })
                    .sum();
                let app: u64 = run.reports.iter().map(|r| r.received).sum();
                let rx_drops: u64 = (0..flows)
                    .map(|f| {
                        run.snapshot
                            .node(&format!("d{f}"))
                            .map_or(0, |n| n.drops.get(DropReason::RxBufferFull))
                    })
                    .sum();
                let wall = run.elapsed.as_secs_f64();
                let row = ThroughputRow {
                    placement: a.placement,
                    hops,
                    size,
                    workers,
                    flows,
                    threads: workers + flows + receivers,
                    network_mpps: arrived as f64 / secs / 1e6,
                    network_gbps: arrived as f64 * ip * 8.0 / secs / 1e9,
                    app_mpps: app as f64 / secs / 1e6,
                    app_gbps: app as f64 * ip * 8.0 / secs / 1e9,
                    rx_buffer_drops: rx_drops,
                    overload_drops: overload_drops(&run.snapshot),
                    cpu_percent: cpu0.zip(cpu1).map(|(x, y)| (y - x) / wall * 100.0),
                };
                if !a.json {
                    println!(
                        "{:>4} {:>6} {:>7} {:>5} {:>7} {:>10.3} {:>10.2} {:>10.3} {:>10.2} {:>9} {:>8} {:>6}",
                        row.hops,
                        row.size,
                        row.workers,
                        row.flows,
                        row.threads,
                        row.network_mpps,
                        row.network_gbps,
                        row.app_mpps,
                        row.app_gbps,
                        row.rx_buffer_drops,
                        row.overload_drops,
                        row.cpu_percent.map_or("-".into(), |c| format!("{c:.0}")),
                    );
                }
                rows.push(row);
            }
        }
    }
    if a.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "placement {:?}; net = packets arriving at the destination hosts; app = packets \
             read by the receiving threads; Gbit/s counts IP packets (payload + 28 bytes)",
            a.placement
        );
    }
    Ok(())
}

#[derive(Serialize)]
struct TimingRow {
    load: String,
    spin: String,
    mode: &'static str,
    linger: String,
    max_nap: String,
    timer_slack: String,
    offered_pps: f64,
    packets: u64,
    release_error: gns_core::stats::HistogramSummary,
    rx_lateness: gns_core::stats::HistogramSummary,
    cpu_percent: Option<f64>,
    worker_cpu_percent: Option<f64>,
}

#[allow(clippy::too_many_arguments)]
fn timing_one(
    a: &TimingArgs,
    topo: &Topology,
    ip: u64,
    load: &str,
    spin: u64,
    slack_s: &str,
    adaptive: bool,
    linger: u64,
) -> Result<TimingRow, String> {
    let slack = timer_slack(slack_s)?;
    let rate = match load {
        "idle" => None,
        "sparse" => Some(FlowRate::Cbr(50 * ip * 8)),
        "max" => Some(FlowRate::Max),
        r if r.ends_with("pps") => {
            let n: f64 = r[..r.len() - 3]
                .parse()
                .map_err(|_| format!("bad packet rate {r:?}"))?;
            Some(FlowRate::Cbr((n * (ip * 8) as f64).round().max(1.0) as u64))
        }
        r => Some(match parse_rate(r)? {
            Rate::Unlimited => FlowRate::Max,
            Rate::Bps(b) => FlowRate::Cbr(b),
        }),
    };
    let net = Network::start(
        topo.clone(),
        RtConfig {
            workers: 1,
            spin: Duration::from_nanos(spin),
            timer_slack: slack,
            adaptive_spin: adaptive,
            max_nap: Duration::from_nanos(a.max_nap),
            linger: Duration::from_nanos(linger),
            ..RtConfig::default()
        },
    )
    .map_err(|e| e.to_string())?;
    let mode = if adaptive { "adaptive" } else { "fixed" };
    let Some(rate) = rate else {
        // Idle: no traffic at all; only the cost of waiting.
        let t0 = std::time::Instant::now();
        let cpu0 = cpu_seconds();
        let w0 = worker_cpu_seconds();
        std::thread::sleep(Duration::from_nanos(a.duration));
        let cpu1 = cpu_seconds();
        let w1 = worker_cpu_seconds();
        let wall = t0.elapsed().as_secs_f64();
        drop(net);
        return Ok(TimingRow {
            load: load.to_string(),
            spin: format_duration(spin),
            mode,
            linger: format_duration(linger),
            max_nap: format_duration(a.max_nap),
            timer_slack: slack_s.to_string(),
            offered_pps: 0.0,
            packets: 0,
            release_error: Default::default(),
            rx_lateness: Default::default(),
            cpu_percent: cpu0.zip(cpu1).map(|(x, y)| (y - x) / wall * 100.0),
            worker_cpu_percent: w0.zip(w1).map(|(x, y)| (y - x) / wall * 100.0),
        });
    };
    let mut f = FlowSpec::cbr("a", "b", Rate::Unlimited);
    f.rate = rate;
    f.size = a.size;
    let opts = RunOptions {
        duration: Duration::from_nanos(a.duration),
        sender_threads: 1,
        receiver_threads: 1,
        spin: Duration::from_nanos(spin.max(20_000)),
        ..RunOptions::default()
    };
    let cpu0 = cpu_seconds();
    let w0 = worker_cpu_seconds();
    let run = run_flows(&net, &[f], &opts)?;
    let cpu1 = cpu_seconds();
    let w1 = worker_cpu_seconds();
    drop(net);
    let d = run.snapshot.direction("a->b").ok_or("missing direction")?;
    let r = &run.reports[0];
    Ok(TimingRow {
        load: load.to_string(),
        spin: format_duration(spin),
        mode,
        linger: format_duration(linger),
        max_nap: format_duration(a.max_nap),
        timer_slack: slack_s.to_string(),
        offered_pps: r.sent as f64 / (a.duration as f64 / 1e9),
        packets: d.release_error.count(),
        release_error: d.release_error.summary(),
        rx_lateness: r.rx_lateness.unwrap_or_default(),
        cpu_percent: cpu0
            .zip(cpu1)
            .map(|(x, y)| (y - x) / run.elapsed.as_secs_f64() * 100.0),
        worker_cpu_percent: w0
            .zip(w1)
            .map(|(x, y)| (y - x) / run.elapsed.as_secs_f64() * 100.0),
    })
}

fn timing(a: TimingArgs) -> Result<(), String> {
    let mut b = TopologyBuilder::new();
    b.host("a").ip("10.0.0.1".parse().unwrap());
    b.host("b").ip("10.0.0.2".parse().unwrap());
    b.link("a", "b").params(
        LinkOverrides::default()
            .delay(Duration::from_nanos(a.delay))
            .rate(parse_rate(&a.rate)?)
            .queue(gns_core::QueueLimit::Packets(1_000_000)),
    );
    let topo = b.build().map_err(|e| e.to_string())?;
    let ip = topo.settings.headers.ip_size(false, a.size) as u64;
    let mut rows = Vec::new();
    if !a.json {
        println!(
            "{:>7} {:>5} {:>8} {:>6} {:>7} {:>9} {:>8} | {:>30} | {:>24} | {:>5} {:>5}",
            "load",
            "spin",
            "mode",
            "linger",
            "slack",
            "pkt/s",
            "packets",
            "release error p50/p90/p99/p99.9/max us",
            "rx lateness p50/p99/max us",
            "cpu%",
            "wcpu%"
        );
    }
    for load in &a.loads {
        for spin_s in &a.spins {
            for slack_s in &a.slacks {
                for mode in &a.modes {
                    for linger_s in &a.lingers {
                        let adaptive = match mode.as_str() {
                            "adaptive" => true,
                            "fixed" => false,
                            m => return Err(format!("unknown spin mode {m:?}")),
                        };
                        let row = timing_one(
                            &a,
                            &topo,
                            ip,
                            load,
                            duration(spin_s)?,
                            slack_s,
                            adaptive,
                            duration(linger_s)?,
                        )?;
                        if !a.json {
                            let u = |ns: u64| format!("{:.1}", ns as f64 / 1e3);
                            let e = &row.release_error;
                            let l = &row.rx_lateness;
                            println!(
                                "{:>7} {:>5} {:>8} {:>6} {:>7} {:>9.0} {:>8} | {:>30} | {:>24} | {:>5} {:>5}",
                                row.load,
                                row.spin,
                                row.mode,
                                row.linger,
                                row.timer_slack,
                                row.offered_pps,
                                row.packets,
                                format!(
                                    "{}/{}/{}/{}/{}",
                                    u(e.p50),
                                    u(e.p90),
                                    u(e.p99),
                                    u(e.p999),
                                    u(e.max)
                                ),
                                format!("{}/{}/{}", u(l.p50), u(l.p99), u(l.max)),
                                row.cpu_percent.map_or("-".into(), |c| format!("{c:.1}")),
                                row.worker_cpu_percent
                                    .map_or("-".into(), |c| format!("{c:.1}")),
                            );
                        }
                        rows.push(row);
                    }
                }
            }
        }
    }
    if a.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "release error = worker release time minus modelled arrival (simulator); \
             receiver lateness = time the receiving thread read the datagram minus modelled \
             arrival (includes the application's own wake-up); cpu% = whole process \
             (sender and receiver threads included); wcpu% = worker thread; max nap {}",
            format_duration(a.max_nap)
        );
    }
    Ok(())
}

/// `n` clients on router `left`, `n` servers on router `right`, one shared
/// link between the routers. Links have unlimited rate, so the run measures
/// the simulator, not queueing.
fn shared_topology(n: usize, delay: u64) -> Topology {
    let mut b = TopologyBuilder::new();
    b.router("left");
    b.router("right");
    let access = LinkOverrides::default().delay(Duration::from_micros(50));
    for i in 0..n {
        let (hi, lo) = (i / 250, i % 250 + 1);
        b.host(&format!("c{i}"))
            .ip(format!("10.1.{hi}.{lo}").parse().expect("address"));
        b.host(&format!("s{i}"))
            .ip(format!("10.2.{hi}.{lo}").parse().expect("address"));
        b.link(&format!("c{i}"), "left").params(access.clone());
        b.link("right", &format!("s{i}")).params(access.clone());
    }
    b.link("left", "right")
        .params(LinkOverrides::default().delay(Duration::from_nanos(delay)));
    b.build().expect("valid benchmark topology")
}

#[derive(Serialize)]
struct SharedRow {
    phase: Phase,
    workers: usize,
    flows: usize,
    sockets: usize,
    total: String,
    offered_pps: f64,
    sent: u64,
    received: u64,
    lost: u64,
    overload_drops: u64,
    late_admission_percent: f64,
    admission_lag: gns_core::stats::HistogramSummary,
    release_error: gns_core::stats::HistogramSummary,
    rx_lateness_p50_median: u64,
    rx_lateness_p99_worst: u64,
    cpu_percent: Option<f64>,
}

fn shared(a: SharedArgs) -> Result<(), String> {
    let mut rows = Vec::new();
    if !a.json {
        println!(
            "{:>7} {:>5} {:>7} {:>7} {:>9} {:>9} {:>6} {:>8} {:>7} {:>16} | {:>26} | {:>16} | {:>5}",
            "workers",
            "flows",
            "sockets",
            "total",
            "pkt/s",
            "received",
            "lost",
            "overload",
            "late%",
            "lag p50/p99 us",
            "release error p50/p99/max us",
            "late p50/p99 us",
            "cpu%"
        );
    }
    for &n in &a.flows {
        for total in &a.total {
            for &workers in &a.workers {
                let bps = match parse_rate(total)? {
                    Rate::Bps(b) => b,
                    Rate::Unlimited => return Err("--total needs finite rates".into()),
                };
                let topo = shared_topology(n, a.delay);
                let ip = topo.settings.headers.ip_size(false, a.size) as u64;
                let per_flow = (bps / n as u64).max(1);
                // Interval between two packets of one flow, ns.
                let interval = (ip * 8 * 1_000_000_000) / per_flow;
                let specs: Vec<FlowSpec> = (0..n)
                    .map(|i| {
                        let mut f =
                            FlowSpec::cbr(&format!("c{i}"), &format!("s{i}"), Rate::Bps(per_flow));
                        f.size = a.size;
                        if a.phase == Phase::Staggered {
                            f.start = interval * i as u64 / n as u64;
                        }
                        f
                    })
                    .collect();
                if a.placement == Placement::PerFlow {
                    return Err("per-flow placement applies to the throughput benchmark".into());
                }
                let (placement, _) = placement(a.placement, &topo, &specs, Vec::new);
                let net = Network::start(
                    topo,
                    RtConfig {
                        workers,
                        placement,
                        ..RtConfig::default()
                    },
                )
                .map_err(|e| e.to_string())?;
                let workers = net.config().workers;
                let opts = RunOptions {
                    duration: Duration::from_nanos(a.duration),
                    ..RunOptions::default()
                };
                let cpu0 = cpu_seconds();
                let run = run_flows(&net, &specs, &opts)?;
                let cpu1 = cpu_seconds();
                drop(net);
                let mut rel = gns_core::Histogram::new();
                let mut lag = gns_core::Histogram::new();
                let (mut late, mut offered) = (0u64, 0u64);
                for l in &run.snapshot.links {
                    for d in &l.directions {
                        rel.merge(&d.stats.release_error);
                        lag.merge(&d.stats.admission_lag);
                        late += d.stats.late_admissions;
                        offered += d.stats.offered_packets;
                    }
                }
                let mut p50s: Vec<u64> = run
                    .reports
                    .iter()
                    .filter_map(|r| r.rx_lateness.map(|l| l.p50))
                    .collect();
                p50s.sort_unstable();
                let row = SharedRow {
                    phase: a.phase,
                    workers,
                    flows: n,
                    sockets: 2 * n,
                    total: total.clone(),
                    offered_pps: bps as f64 / (ip * 8) as f64,
                    sent: run.reports.iter().map(|r| r.sent).sum(),
                    received: run.reports.iter().map(|r| r.received).sum(),
                    lost: run.reports.iter().map(|r| r.lost).sum(),
                    overload_drops: overload_drops(&run.snapshot),
                    late_admission_percent: if offered == 0 {
                        0.0
                    } else {
                        late as f64 * 100.0 / offered as f64
                    },
                    admission_lag: lag.summary(),
                    release_error: rel.summary(),
                    rx_lateness_p50_median: p50s.get(p50s.len() / 2).copied().unwrap_or(0),
                    rx_lateness_p99_worst: run
                        .reports
                        .iter()
                        .filter_map(|r| r.rx_lateness.map(|l| l.p99))
                        .max()
                        .unwrap_or(0),
                    cpu_percent: cpu0
                        .zip(cpu1)
                        .map(|(x, y)| (y - x) / run.elapsed.as_secs_f64() * 100.0),
                };
                if !a.json {
                    let u = |ns: u64| format!("{:.1}", ns as f64 / 1e3);
                    let e = &row.release_error;
                    println!(
                        "{:>7} {:>5} {:>7} {:>7} {:>9.0} {:>9} {:>6} {:>8} {:>7.2} {:>16} | {:>26} | {:>16} | {:>5}",
                        row.workers,
                        row.flows,
                        row.sockets,
                        row.total,
                        row.offered_pps,
                        row.received,
                        row.lost,
                        row.overload_drops,
                        row.late_admission_percent,
                        format!("{}/{}", u(row.admission_lag.p50), u(row.admission_lag.p99)),
                        format!("{}/{}/{}", u(e.p50), u(e.p99), u(e.max)),
                        format!(
                            "{}/{}",
                            u(row.rx_lateness_p50_median),
                            u(row.rx_lateness_p99_worst)
                        ),
                        row.cpu_percent.map_or("-".into(), |c| format!("{c:.0}")),
                    );
                }
                rows.push(row);
            }
        }
    }
    if a.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "phase {:?}; placement {:?}; 2 sender and 2 receiver threads; links unlimited, \
             shared link {}; release error over all directions; late p50 = median over flows, \
             p99 = worst flow",
            a.phase,
            a.placement,
            format_duration(a.delay)
        );
    }
    Ok(())
}
