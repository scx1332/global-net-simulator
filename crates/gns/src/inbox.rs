//! Hand-off between threads: each worker has one inbox that producers
//! (application threads and other workers) append batches to.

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
}

/// Control messages to a worker.
#[derive(Debug)]
pub(crate) enum Control {
    SetParams {
        dir: usize,
        params: Box<LinkParams>,
        done: Sender<()>,
    },
    Report {
        reply: Sender<WorkerReport>,
        /// Include the histograms (false: counters only, for cheap polling).
        histograms: bool,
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
        self.control.lock().expect("control lock").push(c);
        self.pending.store(true, Ordering::SeqCst);
        self.wake();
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
        let mut c = self.control.lock().expect("control lock");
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
