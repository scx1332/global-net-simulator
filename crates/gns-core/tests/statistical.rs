//! Statistical tests of the random models with fixed seeds.
//!
//! Each test states its tolerance. Tolerances are about four standard errors
//! of the estimate, so a correct model fails with probability well below
//! 1e-4 for a random seed; with the fixed seeds used here the outcome is
//! deterministic.

mod common;

use common::*;
use gns_core::link::{DirectionSeed, LinkDirection, Released};
use gns_core::{HeaderSizes, JitterDistribution, LinkParams, Packet, Selector};

/// Runs `n` packets through one direction, `spacing` ns apart, and returns
/// for each packet sent whether it arrived (by id) and the per-packet
/// propagation time (arrival - send) of the delivered copies, in send order.
fn run_direction(
    params: LinkParams,
    seed: u64,
    n: u64,
    spacing: u64,
) -> (Vec<bool>, Vec<(u64, i64)>) {
    let mut dir = LinkDirection::new(
        params,
        DirectionSeed {
            global: seed,
            link_key: 7,
            direction: 0,
        },
    );
    let h = HeaderSizes::default();
    let mut out: Vec<Released> = Vec::new();
    for i in 0..n {
        let t = i * spacing;
        dir.poll(t, &mut out);
        let mut p = Packet::udp(
            addr("10.0.0.1:1"),
            addr("10.0.0.2:2"),
            payload(i, 16),
            &h,
            t,
        );
        p.id = i;
        dir.offer(t, p);
    }
    while let Some(w) = dir.next_wakeup() {
        dir.poll(w, &mut out);
    }
    let mut arrived = vec![false; n as usize];
    let mut delays = Vec::new();
    for r in &out {
        arrived[r.packet.id as usize] = true;
        delays.push((r.packet.id, r.arrival as i64 - r.packet.sent_at as i64));
    }
    delays.sort();
    (arrived, delays)
}

fn params() -> LinkParams {
    LinkParams::default()
}

#[test]
fn bernoulli_loss_rate() {
    // p = 1 %, n = 200 000: standard error 0.022 %; tolerance 0.09 %.
    let mut p = params();
    p.loss = Selector::bernoulli(0.01);
    let (arrived, _) = run_direction(p, 1, 200_000, 1000);
    let lost = arrived.iter().filter(|a| !**a).count() as f64 / 200_000.0;
    assert!((lost - 0.01).abs() < 0.0009, "loss {lost}");
}

#[test]
fn gilbert_elliott_rate_and_burst_length() {
    // Simple Gilbert: p = 1 %, r = 25 %. Mean loss p/(p+r) = 3.846 %,
    // mean burst length 1/r = 4 packets.
    let mut p = params();
    p.loss = Selector::gilbert(0.01, 0.25);
    let n = 400_000u64;
    let (arrived, _) = run_direction(p, 2, n, 1000);
    let lost = arrived.iter().filter(|a| !**a).count();
    let rate = lost as f64 / n as f64;
    assert!((rate - 0.01 / 0.26).abs() < 0.003, "loss {rate}");
    let mut bursts = Vec::new();
    let mut run = 0;
    for a in &arrived {
        if !*a {
            run += 1;
        } else if run > 0 {
            bursts.push(run);
            run = 0;
        }
    }
    let mean = bursts.iter().sum::<u64>() as f64 / bursts.len() as f64;
    // About 4000 bursts, geometric with mean 4 (sd 3.5): standard error 0.055.
    assert!((mean - 4.0).abs() < 0.25, "mean burst {mean}");
    // Geometric distribution: P(length = 1) = r.
    let ones = bursts.iter().filter(|&&b| b == 1).count() as f64 / bursts.len() as f64;
    assert!((ones - 0.25).abs() < 0.03, "P(len=1) {ones}");
}

#[test]
fn gilbert_elliott_with_partial_loss() {
    let mut p = params();
    p.loss = Selector::GilbertElliott {
        p: 0.05,
        r: 0.2,
        loss_good: 0.01,
        loss_bad: 0.5,
    };
    let expected = p.loss.mean_rate(); // 0.01 * 0.8 + 0.5 * 0.2 = 0.108
    assert!((expected - 0.108).abs() < 1e-12);
    let (arrived, _) = run_direction(p, 3, 300_000, 1000);
    let rate = arrived.iter().filter(|a| !**a).count() as f64 / 300_000.0;
    assert!((rate - expected).abs() < 0.005, "loss {rate}");
}

fn moments(xs: &[f64]) -> (f64, f64) {
    let n = xs.len() as f64;
    let mean = xs.iter().sum::<f64>() / n;
    let var = xs.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>() / n;
    (mean, var.sqrt())
}

fn lag1(xs: &[f64]) -> f64 {
    let (m, s) = moments(xs);
    let cov: f64 =
        xs.windows(2).map(|w| (w[0] - m) * (w[1] - m)).sum::<f64>() / (xs.len() - 1) as f64;
    cov / (s * s)
}

fn jitter_samples(dist: JitterDistribution, corr: f64, seed: u64) -> Vec<f64> {
    let mut p = params();
    p.delay = 50 * MS;
    p.jitter.amount = MS;
    p.jitter.distribution = dist;
    p.jitter.correlation = corr;
    // Spacing larger than the jitter range: the FIFO rule never binds.
    let (_, d) = run_direction(p, seed, 100_000, 10 * MS);
    d.iter()
        .map(|(_, d)| (*d - 50 * MS as i64) as f64 / MS as f64)
        .collect()
}

#[test]
fn uniform_jitter_distribution() {
    let xs = jitter_samples(JitterDistribution::Uniform, 0.0, 4);
    assert!(xs.iter().all(|x| (-1.0..=1.0).contains(x)));
    let (mean, sd) = moments(&xs);
    // Uniform on [-1, 1]: mean 0, sd 1/sqrt(3) = 0.5774.
    assert!(mean.abs() < 0.01, "mean {mean}");
    assert!((sd - 0.57735).abs() < 0.006, "sd {sd}");
    // Each tenth of the range holds 10 % of samples (+-1 %).
    for k in 0..10 {
        let lo = -1.0 + 0.2 * k as f64;
        let frac =
            xs.iter().filter(|x| **x >= lo && **x < lo + 0.2).count() as f64 / xs.len() as f64;
        assert!((frac - 0.1).abs() < 0.01, "bin {k}: {frac}");
    }
    assert!(lag1(&xs).abs() < 0.015);
}

#[test]
fn normal_jitter_distribution() {
    let xs = jitter_samples(JitterDistribution::Normal, 0.0, 5);
    assert!(xs.iter().all(|x| (-3.0..=3.0).contains(x)));
    let (mean, sd) = moments(&xs);
    // Standard normal clamped at +-3: sd 0.99750.
    assert!(mean.abs() < 0.013, "mean {mean}");
    assert!((sd - 0.9975).abs() < 0.01, "sd {sd}");
    let within1 = xs.iter().filter(|x| x.abs() <= 1.0).count() as f64 / xs.len() as f64;
    assert!((within1 - 0.6827).abs() < 0.006, "P(|z|<=1) {within1}");
}

#[test]
fn correlated_jitter_keeps_marginal_and_has_target_correlation() {
    // Normal: lag-1 correlation rho = 0.5 (clamping changes it negligibly).
    let xs = jitter_samples(JitterDistribution::Normal, 0.5, 6);
    let (mean, sd) = moments(&xs);
    assert!(mean.abs() < 0.03, "mean {mean}");
    assert!((sd - 0.9975).abs() < 0.015, "sd {sd}");
    let r = lag1(&xs);
    assert!((r - 0.5).abs() < 0.02, "lag-1 {r}");
    // Uniform through the Gaussian copula: correlation (6/pi) asin(rho/2).
    let xs = jitter_samples(JitterDistribution::Uniform, 0.5, 7);
    let (mean, sd) = moments(&xs);
    assert!(mean.abs() < 0.02, "mean {mean}");
    assert!((sd - 0.57735).abs() < 0.008, "sd {sd}");
    let expected = 6.0 / std::f64::consts::PI * (0.25f64).asin();
    let r = lag1(&xs);
    assert!((r - expected).abs() < 0.02, "lag-1 {r} expected {expected}");
}

#[test]
fn duplicate_corrupt_reorder_rates() {
    let n = 200_000u64;
    let mut p = params();
    p.duplicate = Selector::bernoulli(0.02);
    p.corrupt = Selector::bernoulli(0.01);
    p.reorder = Selector::bernoulli(0.05);
    let mut dir = LinkDirection::new(
        p,
        DirectionSeed {
            global: 8,
            link_key: 1,
            direction: 1,
        },
    );
    let h = HeaderSizes::default();
    let mut out = Vec::new();
    for i in 0..n {
        dir.offer(
            i * 1000,
            Packet::udp(
                addr("10.0.0.1:1"),
                addr("10.0.0.2:2"),
                payload(i, 16),
                &h,
                0,
            ),
        );
        dir.poll(i * 1000, &mut out);
    }
    let s = dir.stats();
    let dup = s.duplicated as f64 / n as f64;
    assert!((dup - 0.02).abs() < 0.0013, "dup {dup}");
    // Corruption and reordering apply per copy.
    let copies = (n + s.duplicated) as f64;
    let cor = s.corrupted as f64 / copies;
    assert!((cor - 0.01).abs() < 0.0009, "corrupt {cor}");
    let reo = s.reordered as f64 / copies;
    assert!((reo - 0.05).abs() < 0.002, "reorder {reo}");
}

#[test]
fn streams_are_independent() {
    // Enabling jitter does not change which packets are lost.
    let mut p = params();
    p.loss = Selector::bernoulli(0.1);
    let (a, _) = run_direction(p.clone(), 9, 10_000, 1000);
    p.jitter.amount = 500;
    p.duplicate = Selector::bernoulli(0.0); // explicitly none
    let (b, _) = run_direction(p, 9, 10_000, 1000);
    assert_eq!(a, b);
    // A different seed gives a different pattern.
    let mut p = params();
    p.loss = Selector::bernoulli(0.1);
    let (c, _) = run_direction(p, 10, 10_000, 1000);
    assert_ne!(a, c);
}
