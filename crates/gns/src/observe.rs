//! Observation of a running network (design section 13): capture through a
//! writer thread, periodic samples, and the validity summary of a run.

use crate::network::Shared;
use gns_core::capture::{CaptureDirection, CaptureSink};
use gns_core::stats::{DropReason, Histogram, HistogramSummary};
use gns_core::{Packet, Snapshot};
use serde::Serialize;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;

/// Default number of captured packets that may wait for the writer thread.
pub const DEFAULT_CAPTURE_BUFFER: usize = 1 << 16;

pub(crate) struct Record {
    point: u32,
    time: u64,
    direction: CaptureDirection,
    packet: Packet,
}

/// The workers' end of a capture: which points are captured and the
/// channel to the writer.
#[derive(Clone, Debug)]
pub(crate) struct CaptureTx {
    /// Per direction, then per node.
    pub points: Arc<Vec<bool>>,
    tx: SyncSender<Record>,
    dropped: Arc<AtomicU64>,
}

impl CaptureTx {
    /// Queues a copy of `packet` (the payload is shared, not copied); counts
    /// it as dropped if the writer is behind.
    pub fn send(&self, point: usize, time: u64, direction: CaptureDirection, packet: &Packet) {
        let r = Record {
            point: point as u32,
            time,
            direction,
            packet: packet.clone(),
        };
        match self.tx.try_send(r) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// Outcome of a finished capture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CaptureReport {
    /// Packets passed to the sink.
    pub captured: u64,
    /// Packets lost because the writer thread fell behind (the capture
    /// buffer was full).
    pub dropped: u64,
    /// Packets the sink did not write (for example beyond a size limit).
    pub skipped: u64,
}

/// A running capture; [`finish`](Self::finish) stops it and flushes the
/// sink. Dropping the handle also stops it.
#[derive(Debug)]
pub struct CaptureHandle {
    net: Arc<Shared>,
    writer: Option<JoinHandle<io::Result<(u64, u64)>>>,
    dropped: Arc<AtomicU64>,
}

impl CaptureHandle {
    pub(crate) fn start(
        net: Arc<Shared>,
        points: Vec<bool>,
        names: Vec<String>,
        mut sink: Box<dyn CaptureSink>,
        buffer: usize,
    ) -> io::Result<(CaptureHandle, CaptureTx)> {
        let (tx, rx): (SyncSender<Record>, Receiver<Record>) = mpsc::sync_channel(buffer.max(1));
        let dropped = Arc::new(AtomicU64::new(0));
        let writer = std::thread::Builder::new()
            .name("gns-capture".into())
            .spawn(move || {
                let mut n = 0u64;
                for r in rx {
                    sink.capture_directed(
                        r.point as usize,
                        &names[r.point as usize],
                        r.time,
                        &r.packet,
                        r.direction,
                    );
                    n += 1;
                }
                sink.flush()?;
                Ok((n, sink.packets_skipped()))
            })?;
        let ctx = CaptureTx {
            points: Arc::new(points),
            tx,
            dropped: dropped.clone(),
        };
        Ok((
            CaptureHandle {
                net,
                writer: Some(writer),
                dropped,
            },
            ctx,
        ))
    }

    /// Packets lost so far because the writer fell behind.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Stops capturing, waits for the writer to drain and flushes the sink.
    pub fn finish(mut self) -> io::Result<CaptureReport> {
        self.stop()
    }

    fn stop(&mut self) -> io::Result<CaptureReport> {
        let Some(writer) = self.writer.take() else {
            return Ok(CaptureReport::default());
        };
        // Workers drop their senders; the writer ends when all are gone.
        self.net.stop_capture();
        let (captured, skipped) = writer
            .join()
            .map_err(|_| io::Error::other("capture writer panicked"))??;
        Ok(CaptureReport {
            captured,
            dropped: self.dropped(),
            skipped,
        })
    }
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// What a worker samples.
#[derive(Clone, Debug)]
pub(crate) struct SamplingSpec {
    pub interval: u64,
    /// Time of the first sample is `start + interval`.
    pub start: u64,
    /// Sampled directions.
    pub dirs: Arc<Vec<bool>>,
}

/// Limits within which a real-time run counts as a faithful model run
/// (design section 13, validity).
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct ValidityThresholds {
    /// Largest acceptable 99th percentile of the release error (ns).
    pub release_error_p99: u64,
    /// Largest acceptable 99.9th percentile of the release error (ns).
    pub release_error_p999: u64,
    /// Largest acceptable fraction of offered packets admitted late.
    pub late_admission_fraction: f64,
}

impl Default for ValidityThresholds {
    fn default() -> Self {
        ValidityThresholds {
            release_error_p99: 200_000,
            release_error_p999: 1_000_000,
            late_admission_fraction: 0.001,
        }
    }
}

/// Whether a real-time run stayed within its timing budget, with the
/// numbers behind the verdict.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Validity {
    /// True if no problem was found.
    pub valid: bool,
    /// What exceeded a threshold, in words.
    pub problems: Vec<String>,
    /// Packets dropped because the simulator could not keep up.
    pub overload_drops: u64,
    /// Packets offered to link directions.
    pub offered_packets: u64,
    /// Packets admitted later than their logical time.
    pub late_admissions: u64,
    /// Scheduled or requested changes applied later than their time.
    pub late_changes: u64,
    /// Release error over all directions (ns).
    pub release_error: HistogramSummary,
    /// Lateness of late admissions (ns).
    pub admission_lag: HistogramSummary,
    /// Message of a failed worker thread, if any.
    pub worker_failure: Option<String>,
    /// Thresholds applied.
    pub thresholds: ValidityThresholds,
}

fn us(ns: u64) -> String {
    format!("{:.1} us", ns as f64 / 1e3)
}

impl Validity {
    /// Checks a snapshot against thresholds.
    pub fn check(s: &Snapshot, failure: Option<String>, t: &ValidityThresholds) -> Validity {
        let mut release = Histogram::new();
        let mut lag = Histogram::new();
        let (mut offered, mut late, mut late_changes) = (0, 0, 0);
        for d in s.links.iter().flat_map(|l| l.directions.iter()) {
            release.merge(&d.stats.release_error);
            lag.merge(&d.stats.admission_lag);
            offered += d.stats.offered_packets;
            late += d.stats.late_admissions;
            late_changes += d.stats.late_changes;
        }
        let overload = crate::network::overload_drops(s);
        let mut problems = Vec::new();
        if let Some(f) = &failure {
            problems.push(format!("a worker thread failed: {f}"));
        }
        if overload > 0 {
            problems.push(format!(
                "{overload} packets dropped because the simulator could not keep up"
            ));
        }
        let frac = if offered == 0 {
            0.0
        } else {
            late as f64 / offered as f64
        };
        if frac > t.late_admission_fraction {
            problems.push(format!(
                "{late} of {offered} packets ({:.3}%) admitted late (limit {:.3}%)",
                frac * 100.0,
                t.late_admission_fraction * 100.0
            ));
        }
        if late_changes > 0 {
            problems.push(format!("{late_changes} changes applied late"));
        }
        let r = release.summary();
        if r.p99 > t.release_error_p99 {
            problems.push(format!(
                "release error p99 {} exceeds {}",
                us(r.p99),
                us(t.release_error_p99)
            ));
        }
        if r.p999 > t.release_error_p999 {
            problems.push(format!(
                "release error p99.9 {} exceeds {}",
                us(r.p999),
                us(t.release_error_p999)
            ));
        }
        Validity {
            valid: problems.is_empty(),
            problems,
            overload_drops: overload,
            offered_packets: offered,
            late_admissions: late,
            late_changes,
            release_error: r,
            admission_lag: lag.summary(),
            worker_failure: failure,
            thresholds: *t,
        }
    }
}

impl fmt::Display for Validity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let r = &self.release_error;
        writeln!(
            f,
            "run validity: {}",
            if self.valid { "valid" } else { "NOT VALID" }
        )?;
        writeln!(
            f,
            "  release error: p50 {}, p99 {}, p99.9 {}, max {} ({} packets)",
            us(r.p50),
            us(r.p99),
            us(r.p999),
            us(r.max),
            r.count
        )?;
        writeln!(
            f,
            "  late admissions: {} of {} (max lag {}); late changes: {}; overload drops: {}",
            self.late_admissions,
            self.offered_packets,
            us(self.admission_lag.max),
            self.late_changes,
            self.overload_drops
        )?;
        for p in &self.problems {
            writeln!(f, "  problem: {p}")?;
        }
        Ok(())
    }
}

/// Total drops of `reason` in a snapshot over directions, nodes and
/// sockets.
pub fn total_drops(s: &Snapshot, reason: DropReason) -> u64 {
    s.links
        .iter()
        .flat_map(|l| l.directions.iter())
        .map(|d| d.stats.drops.get(reason))
        .sum::<u64>()
        + s.nodes
            .iter()
            .map(|n| n.stats.drops.get(reason))
            .sum::<u64>()
}
