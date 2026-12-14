//! `gns validate`: the model against closed-form results, and the real-time
//! driver against the virtual-time driver (`docs/validation.md`).

use clap::Args;
use gns::flows::{RunOptions, run_flows};
use gns::{Network, RtConfig};
use gns_core::impair::{JitterState, SelectorState};
use gns_core::link::{DirectionSeed, LinkDirection};
use gns_core::rng::{Rng, normal_cdf};
use gns_core::stats::DropReason;
use gns_core::traffic::{
    Arrivals, FlowEndpoints, FlowRate, FlowSource, FlowSpec, Sizes, run_virtual,
};
use gns_core::units::QueueLimit;
use gns_core::{
    HeaderSizes, Jitter, JitterDistribution, LinkParams, Packet, Rate, Selector, Snapshot,
};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Args)]
pub struct ValidateArgs {
    /// Smaller samples and fewer real-time runs (a few seconds in total);
    /// tolerances widen with the smaller samples.
    #[arg(long)]
    quick: bool,
    /// Skip the real-time comparisons.
    #[arg(long)]
    no_real_time: bool,
    /// Directory with the example topologies compared in real time.
    #[arg(long, default_value = "examples")]
    examples: PathBuf,
    /// Print the results as JSON.
    #[arg(long)]
    json: bool,
}

/// One check: what was expected, what was measured, and the tolerance.
#[derive(Clone, Debug, Serialize)]
struct Check {
    group: &'static str,
    name: String,
    expected: String,
    measured: String,
    tolerance: String,
    pass: bool,
}

fn check(
    group: &'static str,
    name: impl Into<String>,
    expected: f64,
    measured: f64,
    tol: f64,
    unit: &str,
) -> Check {
    let f = |v: f64| format!("{} {unit}", sig(v));
    Check {
        group,
        name: name.into(),
        expected: f(expected),
        measured: f(measured),
        tolerance: format!("± {}", f(tol)),
        pass: (measured - expected).abs() <= tol,
    }
}

/// Four significant digits.
fn sig(v: f64) -> String {
    if v == 0.0 || !v.is_finite() {
        return format!("{v}");
    }
    let d = (4 - 1 - v.abs().log10().floor() as i32).max(0) as usize;
    format!("{v:.d$}")
}

fn mean(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len().max(1) as f64
}

/// Batch-means standard error of the mean of a correlated series.
fn batch_se(v: &[f64], batches: usize) -> f64 {
    let n = v.len() / batches;
    let means: Vec<f64> = (0..batches).map(|b| mean(&v[b * n..(b + 1) * n])).collect();
    let m = mean(&means);
    let var = means.iter().map(|x| (x - m) * (x - m)).sum::<f64>() / (batches - 1) as f64;
    (var / batches as f64).sqrt()
}

fn seed(k: u64) -> DirectionSeed {
    DirectionSeed {
        global: 0x5eed,
        link_key: k,
        direction: 0,
    }
}

fn udp(payload: usize, id: u64, at: u64) -> Packet {
    let mut p = Packet::udp(
        "10.0.0.1:1".parse().expect("addr"),
        "10.0.0.2:2".parse().expect("addr"),
        gns_core::traffic::encode_payload(payload, 0, id, at),
        &HeaderSizes::default(),
        at,
    );
    p.id = id;
    p
}

/// A single-server queue fed by a Poisson process: returns the waiting
/// times (s), and the mean and second moment of the service time.
fn queue_waits(sizes: Sizes, rho: f64, n: usize, k: u64) -> (Vec<f64>, f64, f64, f64) {
    let rate = 100_000_000u64; // link: 100 Mbit/s
    let size = 500usize; // mean payload
    let ip = size as u64 + 28;
    // Offered rate so that rho = lambda * E[S] with the nominal size.
    let offered = (rho * rate as f64) as u64;
    let mut spec = FlowSpec::cbr("a", "b", Rate::bps(offered));
    spec.arrivals = Arrivals::Poisson;
    spec.sizes = sizes;
    spec.size = size;
    let ep = FlowEndpoints {
        from: 0,
        to: 1,
        dst: "10.0.0.2:2".parse().expect("addr"),
        bind: "0.0.0.0:0".parse().expect("addr"),
        ip_size: ip,
        ip_overhead: 28,
    };
    let mut src = FlowSource::for_flow(0, &spec, &ep, offered, 0, u64::MAX, k);
    let lambda = offered as f64 / (ip as f64 * 8.0);
    let params = LinkParams {
        rate: Rate::bps(rate),
        mtu: 65_535,
        queue: QueueLimit::Packets(u64::MAX),
        ..LinkParams::default()
    };
    let mut link = LinkDirection::new(params, seed(k));
    let mut out = Vec::new();
    let mut waits = Vec::with_capacity(n);
    let (mut s1, mut s2) = (0.0, 0.0);
    let mut service = std::collections::HashMap::new();
    for id in 0..n as u64 {
        let t = src.next_send().expect("unbounded source");
        let len = src.next_size();
        src.next_payload(t);
        let s = (len as f64 + 28.0) * 8.0 / rate as f64;
        s1 += s;
        s2 += s * s;
        service.insert(id, s);
        link.offer(t, udp(len, id, t));
        link.poll(t, &mut out);
        for r in out.drain(..) {
            let s = service.remove(&r.packet.id).expect("sent");
            waits.push((r.arrival - r.packet.sent_at) as f64 / 1e9 - s);
        }
    }
    link.poll(u64::MAX, &mut out);
    for r in out.drain(..) {
        let s = service.remove(&r.packet.id).expect("sent");
        waits.push((r.arrival - r.packet.sent_at) as f64 / 1e9 - s);
    }
    let nf = n as f64;
    (waits, s1 / nf, s2 / nf, lambda)
}

fn queueing(quick: bool) -> Vec<Check> {
    let n = if quick { 100_000 } else { 1_000_000 };
    let mut v = Vec::new();
    for (sizes, label) in [
        (Sizes::Fixed, "M/D/1"),
        (Sizes::Exponential, "M/G/1 (shifted exponential sizes)"),
    ] {
        for rho in [0.5, 0.8] {
            let (w, es, es2, lambda) = queue_waits(sizes, rho, n, (rho * 10.0) as u64);
            // Discard the first 1% (the queue starts empty).
            let w = &w[n / 100..];
            let rho_eff = lambda * es;
            // Pollaczek-Khinchine: W = lambda E[S^2] / (2 (1 - rho)).
            let expect = lambda * es2 / (2.0 * (1.0 - rho_eff));
            let se = batch_se(w, 20);
            v.push(check(
                "queueing",
                format!("{label} mean wait, rho {rho}"),
                expect * 1e6,
                mean(w) * 1e6,
                4.0 * se * 1e6,
                "us",
            ));
        }
    }
    v
}

fn loss_models(quick: bool) -> Vec<Check> {
    let n: usize = if quick { 200_000 } else { 2_000_000 };
    let mut v = Vec::new();
    // Gilbert: p = 1% (good -> bad), r = 25% (bad -> good): loss rate
    // p / (p + r), bursts of mean 1 / r, gaps of mean 1 / p.
    let (p, r) = (0.01, 0.25);
    let mut s = SelectorState::new(Selector::gilbert(p, r), Rng::new(17));
    let lost: Vec<bool> = (0..n).map(|_| s.select()).collect();
    let rate = lost.iter().filter(|x| **x).count() as f64 / n as f64;
    let pi = p / (p + r);
    let lam = 1.0 - p - r;
    let se_rate = (pi * (1.0 - pi) / n as f64 * (1.0 + lam) / (1.0 - lam)).sqrt();
    v.push(check(
        "loss",
        "Gilbert loss rate (p 1%, r 25%)",
        pi * 100.0,
        rate * 100.0,
        4.0 * se_rate * 100.0,
        "%",
    ));
    let runs = |want: bool| -> Vec<f64> {
        let mut out = Vec::new();
        let mut len = 0u64;
        for &x in &lost {
            if x == want {
                len += 1;
            } else if len > 0 {
                out.push(len as f64);
                len = 0;
            }
        }
        out
    };
    let bursts = runs(true);
    let sd_b = (1.0 - r).sqrt() / r;
    v.push(check(
        "loss",
        "Gilbert mean burst length",
        1.0 / r,
        mean(&bursts),
        4.0 * sd_b / (bursts.len() as f64).sqrt(),
        "packets",
    ));
    let gaps = runs(false);
    let sd_g = (1.0 - p).sqrt() / p;
    v.push(check(
        "loss",
        "Gilbert mean gap length",
        1.0 / p,
        mean(&gaps),
        4.0 * sd_g / (gaps.len() as f64).sqrt(),
        "packets",
    ));
    // Gilbert-Elliott with losses in both states.
    let ge = Selector::GilbertElliott {
        p: 0.02,
        r: 0.2,
        loss_good: 0.01,
        loss_bad: 0.5,
    };
    let mut s = SelectorState::new(ge, Rng::new(23));
    let count = (0..n).filter(|_| s.select()).count() as f64 / n as f64;
    let pib = 0.02 / 0.22;
    let expect = (1.0 - pib) * 0.01 + pib * 0.5;
    // Conservative: the Markov factor of the state chain on the full
    // variance.
    let lam = 1.0 - 0.22;
    let se = (expect * (1.0 - expect) / n as f64 * (1.0 + lam) / (1.0 - lam)).sqrt();
    v.push(check(
        "loss",
        "Gilbert-Elliott loss rate (p 2%, r 20%, 1% / 50%)",
        expect * 100.0,
        count * 100.0,
        4.0 * se * 100.0,
        "%",
    ));
    // Bernoulli through a link: every packet offered, losses counted.
    let params = LinkParams {
        loss: Selector::bernoulli(0.03),
        queue: QueueLimit::Packets(u64::MAX),
        ..LinkParams::default()
    };
    let mut link = LinkDirection::new(params, seed(5));
    let mut out = Vec::new();
    for id in 0..n as u64 {
        link.offer(id * 1000, udp(100, id, id * 1000));
        if id % 1024 == 0 {
            link.poll(id * 1000, &mut out);
            out.clear();
        }
    }
    let lost = link.stats().drops.total() as f64 / n as f64;
    v.push(check(
        "loss",
        "Bernoulli 3% through a link",
        3.0,
        lost * 100.0,
        4.0 * (0.03f64 * 0.97 / n as f64).sqrt() * 100.0,
        "%",
    ));
    v
}

/// Kolmogorov-Smirnov statistic of `x` (sorted) against `cdf`.
fn ks(x: &[f64], cdf: impl Fn(f64) -> f64) -> f64 {
    let n = x.len() as f64;
    let mut d: f64 = 0.0;
    for (i, &v) in x.iter().enumerate() {
        let f = cdf(v);
        d = d
            .max((f - i as f64 / n).abs())
            .max(((i + 1) as f64 / n - f).abs());
    }
    d
}

fn jitter_checks(quick: bool) -> Vec<Check> {
    let n = if quick { 50_000 } else { 400_000 };
    let mut v = Vec::new();
    // KS critical value at a significance level of 0.1%.
    let crit = (-(0.0005f64).ln() / 2.0).sqrt() / (n as f64).sqrt();
    let amount = 1_000_000u64; // 1 ms
    let normal_clamped = |x: f64| {
        if x >= 3.0 {
            1.0
        } else if x < -3.0 {
            0.0
        } else {
            normal_cdf(x)
        }
    };
    for (dist, name) in [
        (JitterDistribution::Uniform, "uniform"),
        (JitterDistribution::Normal, "normal"),
    ] {
        // Through a link: delay 10 ms, jitter 1 ms, reordering allowed so
        // that the FIFO rule does not reshape the distribution.
        let params = LinkParams {
            delay: 10_000_000,
            jitter: Jitter {
                amount,
                distribution: dist,
                correlation: 0.0,
                reorders: true,
            },
            queue: QueueLimit::Packets(u64::MAX),
            ..LinkParams::default()
        };
        let mut link = LinkDirection::new(params, seed(9));
        let mut out = Vec::new();
        for id in 0..n as u64 {
            link.offer(id * 100_000, udp(100, id, id * 100_000));
        }
        link.poll(u64::MAX, &mut out);
        let mut x: Vec<f64> = out
            .iter()
            .map(|r| (r.arrival as f64 - r.packet.sent_at as f64 - 1e7) / amount as f64)
            .collect();
        x.sort_by(f64::total_cmp);
        let d = match dist {
            JitterDistribution::Uniform => ks(&x, |u| ((u + 1.0) / 2.0).clamp(0.0, 1.0)),
            JitterDistribution::Normal => ks(&x, normal_clamped),
        };
        v.push(Check {
            group: "jitter",
            name: format!("{name} jitter, KS distance"),
            expected: "0".into(),
            measured: sig(d),
            tolerance: format!("< {} (KS, 0.1% level)", sig(crit)),
            pass: d < crit,
        });
    }
    // Correlated normal jitter: lag-1 autocorrelation of the samples.
    let rho = 0.6;
    let mut j = JitterState::new(
        Jitter {
            amount,
            distribution: JitterDistribution::Normal,
            correlation: rho,
            reorders: true,
        },
        Rng::new(31),
    );
    let s: Vec<f64> = (0..n).map(|_| j.sample() as f64).collect();
    let m = mean(&s);
    let var = s.iter().map(|x| (x - m) * (x - m)).sum::<f64>();
    let cov = s.windows(2).map(|w| (w[0] - m) * (w[1] - m)).sum::<f64>();
    let r1 = cov / var;
    // Clamping at 3 sigma lowers the correlation slightly (by about 0.2%
    // relative); the sampling error of r1 is about (1 - rho^2) / sqrt(n).
    v.push(check(
        "jitter",
        "jitter correlation 0.6, lag-1 autocorrelation",
        rho,
        r1,
        4.0 * (1.0 - rho * rho) / (n as f64).sqrt() + 0.005,
        "",
    ));
    v
}

fn conservation(s: &Snapshot) -> Result<(), String> {
    for l in &s.links {
        for d in &l.directions {
            let st = &d.stats;
            let lhs = st.offered_packets + st.duplicated;
            let rhs =
                st.delivered_packets + st.drops.total() + st.queue_packets + st.in_flight_packets;
            if lhs != rhs {
                return Err(format!(
                    "{}: offered + duplicated {lhs} != delivered + dropped + held {rhs}",
                    d.name
                ));
            }
        }
    }
    Ok(())
}

fn scaled(flows: &[FlowSpec], factor: f64, offset: u64) -> Vec<FlowSpec> {
    flows
        .iter()
        .filter(|f| matches!(f.rate, FlowRate::Cbr(_)))
        .map(|f| {
            let mut f = f.clone();
            if let FlowRate::Cbr(b) = f.rate {
                f.rate = FlowRate::Cbr(((b as f64) * factor).max(1.0) as u64);
            }
            f.start += offset;
            f
        })
        .collect()
}

/// The directions a flow's packets cross.
fn flow_path(topo: &gns_core::Topology, f: &FlowSpec) -> Vec<usize> {
    let (Some(mut node), Some(to)) = (topo.node_id(&f.from), topo.node_id(&f.to)) else {
        return Vec::new();
    };
    let Some(dst) = topo.node_addrs(to).next() else {
        return Vec::new();
    };
    let mut v = Vec::new();
    while node != to && v.len() < 64 {
        let Some(d) = topo.route(node, dst) else {
            break;
        };
        v.push(d);
        node = topo.dir_to(d);
    }
    v
}

/// Virtual time against real time over the example topologies.
fn agreement(dir: &Path, quick: bool, out: &mut Vec<Check>) -> Result<(), String> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .collect();
    files.sort();
    if quick {
        files.retain(|p| {
            let n = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            n == "two-hosts" || n == "outage"
        });
    }
    let factors: &[f64] = if quick { &[1.0] } else { &[0.5, 1.0] };
    let duration: u64 = if quick { 600_000_000 } else { 2_000_000_000 };
    // Real-time traffic starts at 100 ms of network time; the virtual runs
    // shift the flows by the same amount so that timeline events line up.
    let offset = 100_000_000u64;
    for path in files {
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("?")
            .to_string();
        let cfg = gns_core::load_config(&path).map_err(|e| e.to_string())?;
        let topo = Arc::new(cfg.build().map_err(|e| format!("{name}: {e}"))?);
        for &f in factors {
            let flows = scaled(&cfg.flows, f, offset);
            if flows.is_empty() {
                continue;
            }
            let v = run_virtual(topo.clone(), &flows, duration + offset)?;
            let net =
                Network::start(topo.clone(), RtConfig::default()).map_err(|e| e.to_string())?;
            let opts = RunOptions {
                duration: Duration::from_nanos(duration),
                begin_at: Some(Duration::from_nanos(offset)),
                ..RunOptions::default()
            };
            // Real-time flows start at `begin_at` and their start times are
            // relative to it: undo the virtual offset.
            let rt_flows: Vec<FlowSpec> = flows
                .iter()
                .map(|x| {
                    let mut x = x.clone();
                    x.start -= offset;
                    x
                })
                .collect();
            let r = run_flows(&net, &rt_flows, &opts)?;
            let validity = net.validity(&r.snapshot, &gns::ValidityThresholds::default());
            drop(net);
            let tag = format!("{name} x{f}");
            out.push(Check {
                group: "conservation",
                name: format!("{tag}: per-direction conservation"),
                expected: "holds".into(),
                measured: match (conservation(&v.snapshot), conservation(&r.snapshot)) {
                    (Ok(()), Ok(())) => "holds".into(),
                    (Err(e), _) => format!("virtual: {e}"),
                    (_, Err(e)) => format!("real time: {e}"),
                },
                tolerance: "exact".into(),
                pass: conservation(&v.snapshot).is_ok() && conservation(&r.snapshot).is_ok(),
            });
            out.push(Check {
                group: "agreement",
                name: format!("{tag}: real-time run valid"),
                expected: "valid".into(),
                measured: if validity.valid {
                    "valid".into()
                } else {
                    validity.problems.join("; ")
                },
                tolerance: "default thresholds".into(),
                pass: validity.valid,
            });
            // Directions where a queue dropped packets (overload). Which
            // flow loses packets at a full drop-tail queue depends on the
            // phase of the arrivals to within a transmission time; real
            // time cannot reproduce that phase, so flows crossing such a
            // queue are compared in aggregate, per direction.
            let overloaded: Vec<usize> = (0..topo.direction_count())
                .filter(|&d| {
                    let n = topo.dir_name(d);
                    [&v.snapshot, &r.snapshot].iter().any(|s| {
                        s.direction(&n).is_some_and(|x| {
                            x.drops.get(DropReason::QueueFull) + x.drops.get(DropReason::Aqm) > 0
                        })
                    })
                })
                .collect();
            for &d in &overloaded {
                let n = topo.dir_name(d);
                let (Some(x), Some(y)) = (v.snapshot.direction(&n), r.snapshot.direction(&n))
                else {
                    continue;
                };
                let q = |s: &gns_core::stats::DirectionStats| {
                    (s.drops.get(DropReason::QueueFull) + s.drops.get(DropReason::Aqm)) as f64
                        / s.offered_packets.max(1) as f64
                };
                out.push(check(
                    "agreement",
                    format!("{tag}: {n} queue drops (overloaded)"),
                    q(x) * 100.0,
                    q(y) * 100.0,
                    1.0,
                    "% of offered",
                ));
                let mbit =
                    |s: &gns_core::stats::DirectionStats| s.delivered_bytes as f64 * 8.0 / 1e6;
                out.push(check(
                    "agreement",
                    format!("{tag}: {n} delivered (overloaded)"),
                    mbit(x),
                    mbit(y),
                    0.01 * mbit(x) + 0.1,
                    "Mbit",
                ));
            }
            for (spec, (a, b)) in flows.iter().zip(v.reports.iter().zip(&r.reports)) {
                if flow_path(&topo, spec)
                    .iter()
                    .any(|d| overloaded.contains(d))
                {
                    continue;
                }
                let n = a.sent.max(1) as f64;
                let p = a.loss_ratio.clamp(0.0, 1.0);
                // The two runs see the same random selections only while
                // the packet order on each direction is the same; edge
                // effects (packets sent within a few ms of a change) add a
                // little.
                let tol = 4.0 * (p * (1.0 - p) / n).sqrt() + 3.0 / n + 0.002;
                out.push(check(
                    "agreement",
                    format!("{tag}: {} loss", a.name),
                    a.loss_ratio * 100.0,
                    b.loss_ratio * 100.0,
                    tol * 100.0,
                    "%",
                ));
                if a.received > 0 && b.received > 0 {
                    let m = a.latency.p50 as f64 / 1e6;
                    out.push(check(
                        "agreement",
                        format!("{tag}: {} latency p50", a.name),
                        m,
                        b.latency.p50 as f64 / 1e6,
                        0.2 + 0.02 * m,
                        "ms",
                    ));
                }
            }
        }
    }
    Ok(())
}

pub fn validate(a: ValidateArgs) -> Result<(), String> {
    let t0 = Instant::now();
    let mut checks = Vec::new();
    checks.extend(queueing(a.quick));
    checks.extend(loss_models(a.quick));
    checks.extend(jitter_checks(a.quick));
    if !a.no_real_time {
        agreement(&a.examples, a.quick, &mut checks)?;
    }
    let failed = checks.iter().filter(|c| !c.pass).count();
    if a.json {
        let v = serde_json::json!({
            "checks": checks,
            "failed": failed,
            "seconds": t0.elapsed().as_secs_f64(),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?
        );
    } else {
        println!(
            "{:<13} {:<52} {:>14} {:>14} {:>28}  result",
            "group", "check", "expected", "measured", "tolerance"
        );
        for c in &checks {
            println!(
                "{:<13} {:<52} {:>14} {:>14} {:>28}  {}",
                c.group,
                c.name,
                c.expected,
                c.measured,
                c.tolerance,
                if c.pass { "ok" } else { "FAIL" }
            );
        }
        println!(
            "\n{} checks, {} failed, {:.1} s",
            checks.len(),
            failed,
            t0.elapsed().as_secs_f64()
        );
    }
    if failed > 0 {
        Err(format!("{failed} validation checks failed"))
    } else {
        Ok(())
    }
}
