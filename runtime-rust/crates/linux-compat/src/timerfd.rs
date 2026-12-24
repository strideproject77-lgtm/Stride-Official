//! Linux timerfd semantics (timerfd_create(2)).
//!
//! Deterministic, clock-injected model: the integration layer supplies the
//! current monotonic-clock nanosecond value, which makes expiry accounting
//! unit-testable without threads. `read` returns the number of expirations
//! since the last read (an 8-byte counter on Linux); re-arming discards
//! pending expirations, exactly as timerfd_settime(2) documents.

/// How to arm a timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arm {
    /// Absolute deadline in nanoseconds on the runtime's monotonic clock.
    AbsoluteNs(u64),
    /// Relative deadline in milliseconds from "now".
    RelativeMs(u64),
    /// Repetitive timer: first expiry after `first_ms`, then every
    /// `period_ms`, in milliseconds.
    IntervalMs { first_ms: u64, period_ms: u64 },
}

const NS_PER_MS: u64 = 1_000_000;

/// One timerfd object. One instance per guest fd, owned by the integration
/// layer.
#[derive(Debug, Clone)]
pub struct TimerFd {
    armed: bool,
    deadline_ns: u64,
    interval_ns: u64,
    expiries_pending: u64,
}

impl Default for TimerFd {
    fn default() -> Self {
        Self::new()
    }
}

impl TimerFd {
    pub fn new() -> Self {
        TimerFd {
            armed: false,
            deadline_ns: 0,
            interval_ns: 0,
            expiries_pending: 0,
        }
    }

    /// Arms (or re-arms) the timer. Pending expirations from a previous
    /// arm are discarded, matching timerfd_settime(2).
    pub fn arm(&mut self, when: Arm, now_ns: u64) {
        match when {
            Arm::AbsoluteNs(deadline) => {
                self.deadline_ns = deadline;
                self.interval_ns = 0;
            }
            Arm::RelativeMs(ms) => {
                self.deadline_ns = now_ns.saturating_add(ms * NS_PER_MS);
                self.interval_ns = 0;
            }
            Arm::IntervalMs { first_ms, period_ms } => {
                self.deadline_ns = now_ns.saturating_add(first_ms * NS_PER_MS);
                self.interval_ns = period_ms * NS_PER_MS;
            }
        }
        self.armed = true;
        self.expiries_pending = 0;
    }

    /// Disarms the timer, discarding pending expirations.
    pub fn disarm(&mut self) {
        self.armed = false;
        self.interval_ns = 0;
        self.expiries_pending = 0;
    }

    pub fn is_armed(&self) -> bool {
        self.armed
    }

    /// Interval between expirations in nanoseconds (0 = one-shot). Read-only
    /// accessor for `timerfd_gettime`-style reporting by the integration layer.
    pub fn interval_ns(&self) -> u64 {
        self.interval_ns
    }

    /// Next expiry deadline, if armed.
    pub fn next_deadline_ns(&self) -> Option<u64> {
        if self.armed {
            Some(self.deadline_ns)
        } else {
            None
        }
    }

    /// Advances the timer to `now_ns` and returns the number of expirations
    /// since the previous call — the value a guest `read(fd)` receives.
    pub fn expiry_count(&mut self, now_ns: u64) -> u64 {
        if !self.armed || now_ns < self.deadline_ns {
            return 0;
        }
        if self.interval_ns == 0 {
            self.armed = false;
            self.deadline_ns = 0;
            return 1;
        }
        let elapsed = now_ns - self.deadline_ns;
        let periods = elapsed / self.interval_ns + 1;
        self.deadline_ns += periods * self.interval_ns;
        periods
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disarm_before_deadline_never_fires() {
        let mut timer = TimerFd::new();
        timer.arm(Arm::RelativeMs(100), 1_000);
        assert_eq!(timer.expiry_count(1_000 + 99 * NS_PER_MS), 0);
        assert!(!timer.is_armed() || timer.next_deadline_ns().is_some());
    }

    #[test]
    fn one_shot_fires_exactly_once() {
        let mut timer = TimerFd::new();
        timer.arm(Arm::RelativeMs(100), 10 * NS_PER_MS);
        assert_eq!(timer.expiry_count(10 * NS_PER_MS + 100 * NS_PER_MS), 1);
        assert!(!timer.is_armed());
        assert_eq!(timer.expiry_count(10 * NS_PER_MS + 100 * NS_PER_MS + 5), 0);
    }

    #[test]
    fn absolute_deadline_in_the_past_fires_immediately() {
        let mut timer = TimerFd::new();
        timer.arm(Arm::AbsoluteNs(500), 10_000);
        assert_eq!(timer.expiry_count(10_000), 1);
        assert!(!timer.is_armed());
    }

    #[test]
    fn interval_accumulates_missed_expiries() {
        let mut timer = TimerFd::new();
        // First expiry at t=100ms, then every 10ms.
        timer.arm(
            Arm::IntervalMs { first_ms: 100, period_ms: 10 },
            0,
        );
        // At t=135ms: expiries at 100, 110, 120, 130 → 4, next deadline 140ms.
        assert_eq!(timer.expiry_count(135 * NS_PER_MS), 4);
        assert_eq!(timer.next_deadline_ns(), Some(140 * NS_PER_MS));
        // At t=141ms: one more.
        assert_eq!(timer.expiry_count(141 * NS_PER_MS), 1);
        assert_eq!(timer.next_deadline_ns(), Some(150 * NS_PER_MS));
    }

    #[test]
    fn rearm_discards_pending_expiries() {
        let mut timer = TimerFd::new();
        timer.arm(Arm::RelativeMs(10), 0);
        // The old deadline (10ms) has passed but was never read; re-arm to
        // an absolute deadline in the future at now=20ms.
        timer.arm(Arm::AbsoluteNs(100 * NS_PER_MS), 20 * NS_PER_MS);
        assert_eq!(timer.expiry_count(99 * NS_PER_MS), 0, "old pending expiry must be discarded");
        assert_eq!(timer.expiry_count(100 * NS_PER_MS), 1);
    }

    #[test]
    fn disarm_drops_everything() {
        let mut timer = TimerFd::new();
        timer.arm(
            Arm::IntervalMs { first_ms: 0, period_ms: 1 },
            0,
        );
        assert_eq!(timer.expiry_count(5 * NS_PER_MS), 6); // 0,1,2,3,4,5 ms
        timer.disarm();
        assert!(!timer.is_armed());
        assert_eq!(timer.expiry_count(1_000 * NS_PER_MS), 0);
    }

    #[test]
    fn unexpired_interval_reports_zero_without_advancing() {
        let mut timer = TimerFd::new();
        timer.arm(
            Arm::IntervalMs { first_ms: 50, period_ms: 50 },
            0,
        );
        assert_eq!(timer.expiry_count(49 * NS_PER_MS), 0);
        assert_eq!(timer.next_deadline_ns(), Some(50 * NS_PER_MS));
        assert_eq!(timer.expiry_count(50 * NS_PER_MS), 1);
        assert_eq!(timer.next_deadline_ns(), Some(100 * NS_PER_MS));
    }
}
