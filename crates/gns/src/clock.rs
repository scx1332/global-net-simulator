//! Monotonic clock, timer slack, and the hybrid sleep/spin wait.

use std::time::{Duration, Instant};

/// Monotonic clock counting nanoseconds since the network started.
#[derive(Clone, Copy, Debug)]
pub struct Clock {
    start: Instant,
}

impl Clock {
    /// Clock starting now.
    pub fn new() -> Clock {
        Clock {
            start: Instant::now(),
        }
    }

    /// Nanoseconds since start.
    #[inline]
    pub fn now(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }
}

impl Default for Clock {
    fn default() -> Self {
        Clock::new()
    }
}

/// Sets the calling thread's timer slack (Linux only; elsewhere a no-op
/// returning `false`). The slack is how much later than requested the kernel
/// may expire a timed sleep in order to batch wake-ups; it is 50 us by
/// default for normal threads and bounds the accuracy of `park_timeout`.
pub fn set_timer_slack(slack: Duration) -> bool {
    #[cfg(target_os = "linux")]
    {
        let ns = slack.as_nanos().clamp(1, libc::c_ulong::MAX as u128) as libc::c_ulong;
        // SAFETY: prctl(PR_SET_TIMERSLACK, value) takes an unsigned long and
        // only changes the calling thread's timer slack; it reads no memory
        // from us and has no other effect. The remaining arguments are unused.
        #[allow(unsafe_code)]
        let r = unsafe { libc::prctl(libc::PR_SET_TIMERSLACK, ns, 0, 0, 0) };
        r == 0
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = slack;
        false
    }
}

/// Waits until `clock.now() >= deadline` or `interrupt()` returns true:
/// sleeps (with `park_timeout`) while more than `spin` remains, then spins.
/// `park` performs the timed sleep so that callers can integrate wake-up
/// signalling. Returns the time at which the wait ended.
pub fn wait_until(
    clock: &Clock,
    deadline: u64,
    spin: u64,
    mut interrupt: impl FnMut() -> bool,
    mut park: impl FnMut(Duration),
) -> u64 {
    loop {
        let now = clock.now();
        if now >= deadline || interrupt() {
            return now;
        }
        let remaining = deadline - now;
        if remaining > spin {
            park(Duration::from_nanos(remaining - spin));
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Smallest spin budget the adaptive waiter uses (ns).
const MIN_SPIN: u64 = 5_000;
/// Number of recent naps whose oversleep sets the adaptive spin budget.
const WINDOW: usize = 32;

/// The wait strategy of a worker (design section 11, waiting): sleeps in
/// naps of at most `max_nap`, so that the processor stays in shallow idle
/// states whose exit latency is a few microseconds, and spins for the last
/// `spin` before the deadline. With `adaptive`, the spin budget follows the
/// largest oversleep of the last 32 naps (plus a quarter and 2 us), between
/// 5 us and the configured `spin`.
#[derive(Clone, Debug)]
pub struct Waiter {
    spin_max: u64,
    max_nap: u64,
    adaptive: bool,
    recent: [u64; WINDOW],
    pos: usize,
    filled: usize,
    /// Current spin budget (ns).
    spin: u64,
}

impl Waiter {
    /// New waiter. `max_nap` of zero means naps are not limited.
    pub fn new(spin: Duration, max_nap: Duration, adaptive: bool) -> Waiter {
        let spin_max = spin.as_nanos().min(u64::MAX as u128) as u64;
        Waiter {
            spin_max,
            max_nap: match max_nap.as_nanos().min(u64::MAX as u128) as u64 {
                0 => u64::MAX,
                n => n,
            },
            adaptive,
            recent: [0; WINDOW],
            pos: 0,
            filled: 0,
            spin: spin_max,
        }
    }

    /// Current spin budget (ns).
    pub fn spin(&self) -> u64 {
        self.spin
    }

    fn record(&mut self, oversleep: u64) {
        self.recent[self.pos] = oversleep;
        self.pos = (self.pos + 1) % WINDOW;
        self.filled = (self.filled + 1).min(WINDOW);
        if self.adaptive && self.filled == WINDOW {
            let worst = self.recent.iter().copied().max().unwrap_or(0);
            let want = worst + worst / 4 + 2_000;
            self.spin = want.clamp(MIN_SPIN.min(self.spin_max), self.spin_max);
        }
    }

    /// Waits until `deadline` (or until `interrupt()` holds). Returns the
    /// time at which the wait ended.
    pub fn wait_until(
        &mut self,
        clock: &Clock,
        deadline: u64,
        mut interrupt: impl FnMut() -> bool,
        mut park: impl FnMut(Duration),
    ) -> u64 {
        loop {
            let now = clock.now();
            if now >= deadline || interrupt() {
                return now;
            }
            let remaining = deadline - now;
            if remaining > self.spin {
                let nap = (remaining - self.spin).min(self.max_nap);
                park(Duration::from_nanos(nap));
                let end = clock.now();
                let due = now + nap;
                // Only naps that ran their full length measure the oversleep
                // (an early wake-up means the worker was signalled).
                if end >= due {
                    self.record(end - due);
                }
            } else {
                std::hint::spin_loop();
            }
        }
    }

    /// Waits without a deadline for at most `d`, in naps of at most
    /// `max_nap` (keeping wake-up latency low), until `interrupt()` holds.
    pub fn linger(
        &mut self,
        clock: &Clock,
        d: Duration,
        mut interrupt: impl FnMut() -> bool,
        mut park: impl FnMut(Duration),
    ) {
        let end = clock
            .now()
            .saturating_add(d.as_nanos().min(u64::MAX as u128) as u64);
        loop {
            let now = clock.now();
            if now >= end || interrupt() {
                return;
            }
            park(Duration::from_nanos((end - now).min(self.max_nap)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_spin_follows_recent_oversleep() {
        let mut w = Waiter::new(Duration::from_micros(50), Duration::from_millis(1), true);
        assert_eq!(w.spin(), 50_000);
        for _ in 0..WINDOW {
            w.record(4_000);
        }
        assert_eq!(w.spin(), 7_000);
        w.record(100_000);
        assert_eq!(w.spin(), 50_000);
        let mut fixed = Waiter::new(Duration::from_micros(50), Duration::ZERO, false);
        for _ in 0..WINDOW {
            fixed.record(1_000);
        }
        assert_eq!(fixed.spin(), 50_000);
    }

    #[test]
    fn waits_until_deadline() {
        let c = Clock::new();
        let mut w = Waiter::new(Duration::from_micros(20), Duration::from_micros(200), true);
        let deadline = c.now() + 2_000_000;
        let end = w.wait_until(&c, deadline, || false, std::thread::park_timeout);
        assert!(end >= deadline);
    }
}
