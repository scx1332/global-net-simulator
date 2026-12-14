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
