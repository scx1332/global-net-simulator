//! Hand-off between threads: each worker has one inbox that producers
//! (application threads and other workers) append batches to.

use crate::observe::{CaptureTx, SamplingSpec};
use gns_core::observe::FlowTable;
use gns_core::stats::{DirectionStats, NodeStats};
use gns_core::{LinkParams, Packet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};
use std::thread::Thread;
use std::time::Duration;

/// A packet handed to the worker owning direction `dir`, with its logical
/// time.
#[derive(Debug)]
pub(crate) struct Hand {
    pub dir: u32,
    pub at: u64,
    pub packet: Packet,
}

/// What a worker reports for a snapshot.
#[derive(Debug)]
pub(crate) struct WorkerReport {
    pub dirs: Vec<(usize, DirectionStats)>,
    pub nodes: Vec<NodeStats>,
    pub time: u64,
    pub flows: Option<FlowTable>,
}

/// Control messages to a worker.
#[derive(Debug)]
pub(crate) enum Control {
    SetParams {
        dir: usize,
        params: Box<LinkParams>,
        done: Sender<()>,
    },
    SetUp {
        dir: usize,
        up: bool,
        done: Sender<()>,
    },
    Report {
        reply: Sender<WorkerReport>,
        /// Include the histograms (false: counters only, for cheap polling).
        histograms: bool,
        /// Include a copy of the flow table.
        flows: bool,
    },
    /// Starts (`Some`) or stops (`None`) per-flow accounting.
    Flows {
        limit: Option<usize>,
        done: Sender<()>,
    },
    /// Starts (`Some`) or stops (`None`) capturing.
    Capture {
        tx: Option<CaptureTx>,
        done: Sender<()>,
    },
    /// Starts (`Some`) or stops (`None`) periodic sampling.
    Sampling {
        spec: Option<SamplingSpec>,
        done: Sender<()>,
    },
}

/// Inbox of one worker.
#[derive(Debug)]
pub(crate) struct Inbox {
    queue: Mutex<Vec<Hand>>,
    control: Mutex<Vec<Control>>,
    len: AtomicUsize,
    /// Set by producers after appending; cleared by the worker when it takes.
    pending: AtomicBool,
    /// Set by the worker while parked.
    sleeping: AtomicBool,
    /// Set (under the control lock) when the worker has failed; control
    /// messages are dropped from then on, so that their reply channels
    /// close instead of waiting for an answer that never comes.
    dead: AtomicBool,
    thread: OnceLock<Thread>,
    capacity: usize,
}

impl Inbox {
    pub fn new(capacity: usize) -> Inbox {
        Inbox {
            queue: Mutex::new(Vec::new()),
            control: Mutex::new(Vec::new()),
            len: AtomicUsize::new(0),
            pending: AtomicBool::new(false),
            sleeping: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            thread: OnceLock::new(),
            capacity,
        }
    }

    pub fn set_thread(&self, t: Thread) {
        let _ = self.thread.set(t);
    }

    /// Approximate number of queued packets.
    pub fn len(&self) -> usize {
        self.len.load(Ordering::Relaxed)
    }

    /// Appends as many items of `batch` as fit, in order; the ones that do
    /// not fit are left in `batch` (the caller counts them as overload).
    /// Wakes the worker if it is parked.
    pub fn push_batch(&self, batch: &mut Vec<Hand>) {
        if batch.is_empty() {
            return;
        }
        {
            let mut q = self.queue.lock().expect("inbox lock");
            let room = self.capacity.saturating_sub(q.len());
            if room >= batch.len() {
                if q.is_empty() {
                    std::mem::swap(&mut *q, batch);
                } else {
                    q.append(batch);
                }
            } else {
                q.extend(batch.drain(..room));
            }
            self.len.store(q.len(), Ordering::Relaxed);
            self.pending.store(true, Ordering::SeqCst);
        }
        self.wake();
    }

    pub fn push_control(&self, c: Control) {
        {
            let mut q = self.control.lock().unwrap_or_else(|e| e.into_inner());
            if self.dead.load(Ordering::SeqCst) {
                return; // dropping `c` closes its reply channel
            }
            q.push(c);
        }
        self.pending.store(true, Ordering::SeqCst);
        self.wake();
    }

    /// Marks the worker as failed and drops its pending control messages.
    pub fn mark_dead(&self) {
        let mut q = self.control.lock().unwrap_or_else(|e| e.into_inner());
        self.dead.store(true, Ordering::SeqCst);
        q.clear();
    }

    /// Wakes the worker if it is parked (or about to park).
    pub fn wake(&self) {
        if self.sleeping.load(Ordering::SeqCst)
            && let Some(t) = self.thread.get()
        {
            t.unpark();
        }
    }

    /// Wakes the worker unconditionally (shutdown).
    pub fn wake_always(&self) {
        if let Some(t) = self.thread.get() {
            t.unpark();
        }
    }

    /// Takes everything queued (swapping buffers) and the control messages.
    pub fn take(&self, out: &mut Vec<Hand>, control: &mut Vec<Control>) {
        self.pending.store(false, Ordering::SeqCst);
        {
            let mut q = self.queue.lock().expect("inbox lock");
            std::mem::swap(&mut *q, out);
            self.len.store(0, Ordering::Relaxed);
        }
        let mut c = self.control.lock().unwrap_or_else(|e| e.into_inner());
        if !c.is_empty() {
            control.append(&mut c);
        }
    }

    pub fn has_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    /// Parks the calling worker for at most `d`, unless something is pending.
    pub fn park(&self, d: Duration, stop: &AtomicBool) {
        self.sleeping.store(true, Ordering::SeqCst);
        if !self.pending.load(Ordering::SeqCst) && !stop.load(Ordering::SeqCst) {
            std::thread::park_timeout(d);
        }
        self.sleeping.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use gns_core::HeaderSizes;
    use std::sync::Arc;
    use std::time::Instant;

    fn hand(id: u64) -> Hand {
        let mut p = Packet::udp(
            "10.0.0.1:1".parse().unwrap(),
            "10.0.0.2:2".parse().unwrap(),
            Bytes::new(),
            &HeaderSizes::default(),
            0,
        );
        p.id = id;
        Hand {
            dir: 0,
            at: 0,
            packet: p,
        }
    }

    #[test]
    fn partial_fill_leaves_the_rest() {
        let inbox = Inbox::new(3);
        let mut b: Vec<Hand> = (0..5).map(hand).collect();
        inbox.push_batch(&mut b);
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].packet.id, 3);
        let (mut out, mut c) = (Vec::new(), Vec::new());
        inbox.take(&mut out, &mut c);
        assert_eq!(
            out.iter().map(|h| h.packet.id).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert_eq!(inbox.len(), 0);
    }

    /// Producers and a consumer that parks whenever nothing is pending,
    /// with a park timeout far longer than any wake-up should take: a lost
    /// wake-up shows as a stall. Every item must arrive, in order per
    /// producer, and no batch may wait anywhere near the park timeout.
    #[test]
    fn no_lost_wakeups_under_contention() {
        const PRODUCERS: u64 = 4;
        const BATCHES: u64 = 5_000;
        let inbox = Arc::new(Inbox::new(1 << 20));
        let consumer = {
            let inbox = inbox.clone();
            std::thread::spawn(move || {
                inbox.set_thread(std::thread::current());
                let mut next = [0u64; PRODUCERS as usize];
                let (mut out, mut c) = (Vec::new(), Vec::new());
                let mut got = 0;
                let mut stalls = 0;
                let mut parks = 0u64;
                while got < PRODUCERS * BATCHES * 3 {
                    if inbox.has_pending() {
                        inbox.take(&mut out, &mut c);
                        for h in out.drain(..) {
                            let p = (h.packet.id >> 32) as usize;
                            assert_eq!(h.packet.id & 0xFFFF_FFFF, next[p], "order of producer {p}");
                            next[p] += 1;
                            got += 1;
                        }
                        continue;
                    }
                    let t = Instant::now();
                    parks += 1;
                    inbox.park(Duration::from_secs(2), &AtomicBool::new(false));
                    if t.elapsed() > Duration::from_millis(1500) && got < PRODUCERS * BATCHES * 3 {
                        stalls += 1;
                    }
                }
                (stalls, parks)
            })
        };
        std::thread::scope(|s| {
            for p in 0..PRODUCERS {
                let inbox = &inbox;
                s.spawn(move || {
                    for k in 0..BATCHES {
                        let mut b: Vec<Hand> =
                            (0..3).map(|i| hand((p << 32) | (k * 3 + i))).collect();
                        inbox.push_batch(&mut b);
                        assert!(b.is_empty());
                        if k % 16 == 0 {
                            // Let the consumer run dry and park.
                            std::thread::sleep(Duration::from_micros(20));
                        }
                    }
                });
            }
        });
        let (stalls, parks) = consumer.join().unwrap();
        assert_eq!(stalls, 0, "a parked consumer missed a wake-up");
        // The protocol was exercised: the consumer parked many times.
        assert!(parks > 100, "only {parks} parks");
    }
}
