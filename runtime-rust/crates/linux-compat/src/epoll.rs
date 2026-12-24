//! Linux epoll semantics (epoll(7), epoll_create(2), epoll_ctl(2), epoll_wait(2)).
//!
//! An interest set keyed by guest fd. Readiness is supplied by the caller
//! through a callback (`FnMut(i32) -> u32` returning current ready event
//! bits), because the objects behind the fds (eventfd, timerfd, sockets)
//! live in the integration layer. The set implements level-triggered
//! reporting by default, `EPOLLET` edge reporting (new event bits since the
//! last report), `EPOLLONESHOT` (disabled after one report until re-armed
//! with `EPOLL_CTL_MOD`), and the timeout semantics of `epoll_wait`:
//! `-1` blocks until an event, `0` returns immediately, `> 0` waits up to
//! that many milliseconds.

/// Event bits (Linux `include/uapi/asm-generic/epoll.h` / epoll(7)).
pub const EPOLLIN: u32 = 0x0000_0001;
pub const EPOLLPRI: u32 = 0x0000_0002;
pub const EPOLLOUT: u32 = 0x0000_0004;
pub const EPOLLERR: u32 = 0x0000_0008;
pub const EPOLLHUP: u32 = 0x0000_0010;
pub const EPOLLRDNORM: u32 = 0x0000_0040;
pub const EPOLLWRNORM: u32 = 0x0000_0100;
/// Requests edge-triggered reporting (input flag, never reported).
pub const EPOLLET: u32 = 1u32 << 31;
/// Requests one-shot reporting (input flag, never reported).
pub const EPOLLONESHOT: u32 = 1u32 << 30;

/// Input flags are not reported back through `epoll_wait`.
const INPUT_FLAGS: u32 = EPOLLET | EPOLLONESHOT;

/// `epoll_ctl` operations.
pub const EPOLL_CTL_ADD: i32 = 1;
pub const EPOLL_CTL_DEL: i32 = 2;
pub const EPOLL_CTL_MOD: i32 = 3;

/// One registered event, matching the guest `struct epoll_event` layout
/// (`u32 events; u64 data` on aarch64).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpollEvent {
    pub fd: i32,
    pub events: u32,
    pub data: u64,
}

/// epoll failure modes with their Linux errnos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpollError {
    /// `EEXIST` (17): the fd is already registered.
    Eexist,
    /// `ENOENT` (12 - Linux uses ENOENT 2 for DEL/MOD of an unknown fd).
    Enoent,
    /// `EINVAL` (22): bad op, negative fd, or maxevents <= 0.
    Einval,
    /// `EPERM` (1): epoll_ctl on an fd that cannot be polled.
    Eperm,
}

impl EpollError {
    pub fn errno(self) -> i32 {
        match self {
            EpollError::Eexist => 17,
            EpollError::Enoent => 2,
            EpollError::Einval => 22,
            EpollError::Eperm => 1,
        }
    }
}

impl core::fmt::Display for EpollError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let name = match self {
            EpollError::Eexist => "EEXIST",
            EpollError::Enoent => "ENOENT",
            EpollError::Einval => "EINVAL",
            EpollError::Eperm => "EPERM",
        };
        write!(f, "{} (errno {})", name, self.errno())
    }
}

impl std::error::Error for EpollError {}

#[derive(Debug, Clone)]
struct Interest {
    /// Requested input bits (IN/PRI/OUT + ET/ONESHOT flags).
    events: u32,
    data: u64,
    /// Set after ONESHOT reported once; cleared by EPOLL_CTL_MOD.
    disabled: bool,
    /// Last readiness reported, for edge detection on EPOLLET.
    last_ready: u32,
}

/// One epoll instance (one per guest `epoll_create` fd), owned by the
/// integration layer. No global statics.
#[derive(Debug, Default)]
pub struct EpollSet {
    interest: std::collections::HashMap<i32, Interest>,
}

impl EpollSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// `epoll_ctl`: ADD/DEL/MOD an fd's interest. Errors mirror epoll_ctl(2):
    /// ADD of a registered fd is `EEXIST`, DEL/MOD of an unknown fd is
    /// `ENOENT`, negative fds and unknown ops are `EINVAL`.
    pub fn ctl(&mut self, op: i32, fd: i32, event: EpollEvent) -> Result<(), EpollError> {
        if fd < 0 {
            return Err(EpollError::Einval);
        }
        match op {
            EPOLL_CTL_ADD => {
                if self.interest.contains_key(&fd) {
                    return Err(EpollError::Eexist);
                }
                if event.events & !(INPUT_FLAGS | EPOLLIN | EPOLLPRI | EPOLLOUT | EPOLLERR | EPOLLHUP | EPOLLRDNORM | EPOLLWRNORM) != 0 {
                    return Err(EpollError::Einval);
                }
                self.interest.insert(fd, Interest {
                    events: event.events,
                    data: event.data,
                    disabled: false,
                    last_ready: 0,
                });
                Ok(())
            }
            EPOLL_CTL_DEL => {
                self.interest.remove(&fd).map(|_| ()).ok_or(EpollError::Enoent)
            }
            EPOLL_CTL_MOD => {
                let entry = self.interest.get_mut(&fd).ok_or(EpollError::Enoent)?;
                if event.events & !(INPUT_FLAGS | EPOLLIN | EPOLLPRI | EPOLLOUT | EPOLLERR | EPOLLHUP | EPOLLRDNORM | EPOLLWRNORM) != 0 {
                    return Err(EpollError::Einval);
                }
                *entry = Interest {
                    events: event.events,
                    data: event.data,
                    disabled: false,
                    last_ready: 0,
                };
                Ok(())
            }
            _ => Err(EpollError::Einval),
        }
    }

    /// Number of registered fds (diagnostics/tests).
    pub fn len(&self) -> usize {
        self.interest.len()
    }

    pub fn is_empty(&self) -> bool {
        self.interest.is_empty()
    }

    /// `epoll_wait`: collect up to `max` ready events into `ready`, returning
    /// how many were reported. `ready_fn(fd)` supplies the fd's current ready
    /// bits (0 = not ready); `EPOLLERR`/`EPOLLHUP` are always OR-ed in by the
    /// kernel regardless of the requested mask, which this mirrors by letting
    /// the callback include them.
    ///
    /// Timing follows epoll_wait(2): `timeout_ms < 0` blocks until at least
    /// one fd is ready, `0` returns immediately, otherwise waits up to that
    /// many milliseconds (coarse 1 ms polling granularity, documented — the
    /// in-process emulation has no cross-thread wake channel).
    pub fn wait(
        &mut self,
        max: usize,
        timeout_ms: i32,
        ready: &mut Vec<EpollEvent>,
        mut ready_fn: impl FnMut(i32) -> u32,
    ) -> usize {
        if max == 0 {
            return 0;
        }
        let deadline = if timeout_ms < 0 {
            None
        } else {
            Some(std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms as u64))
        };
        loop {
            ready.clear();
            // Snapshot the registration list so the callback may mutate the
            // table (it cannot — readiness is computed externally — but the
            // borrow checker requires the split).
            let registrations: Vec<(i32, Interest)> = self
                .interest
                .iter()
                .map(|(fd, interest)| (*fd, interest.clone()))
                .collect();
            for (fd, interest) in registrations {
                if interest.disabled {
                    continue;
                }
                let requested = interest.events & !INPUT_FLAGS;
                let current = ready_fn(fd) & (requested | EPOLLERR | EPOLLHUP);
                let report = if interest.events & EPOLLET != 0 {
                    // Edge-triggered: only new bits since the last report.
                    let fresh = current & !interest.last_ready;
                    if fresh != 0 || (interest.last_ready == 0 && current != 0) {
                        current
                    } else {
                        0
                    }
                } else {
                    // Level-triggered: report while the condition holds.
                    current
                };
                if report == 0 {
                    continue;
                }
                ready.push(EpollEvent { fd, events: report, data: interest.data });
                let entry = self.interest.get_mut(&fd).expect("snapshot vanished");
                entry.last_ready = report;
                if interest.events & EPOLLONESHOT != 0 {
                    entry.disabled = true;
                }
                if ready.len() >= max {
                    break;
                }
            }
            if !ready.is_empty() {
                return ready.len();
            }
            match deadline {
                None => std::thread::sleep(std::time::Duration::from_millis(1)),
                Some(deadline) => {
                    if std::time::Instant::now() >= deadline {
                        return 0;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    fn event(fd: i32, events: u32, data: u64) -> EpollEvent {
        EpollEvent { fd, events, data }
    }

    #[test]
    fn add_modify_delete_follow_epoll_ctl_errors() {
        let mut set = EpollSet::new();
        assert_eq!(set.ctl(EPOLL_CTL_ADD, 5, event(5, EPOLLIN, 1)), Ok(()));
        assert_eq!(set.ctl(EPOLL_CTL_ADD, 5, event(5, EPOLLIN, 1)), Err(EpollError::Eexist));
        assert_eq!(set.ctl(EPOLL_CTL_ADD, -1, event(-1, EPOLLIN, 1)), Err(EpollError::Einval));
        assert_eq!(set.ctl(EPOLL_CTL_MOD, 9, event(9, EPOLLIN, 1)), Err(EpollError::Enoent));
        assert_eq!(set.ctl(EPOLL_CTL_DEL, 9, event(9, EPOLLIN, 1)), Err(EpollError::Enoent));
        assert_eq!(set.ctl(EPOLL_CTL_DEL, 5, event(5, EPOLLIN, 1)), Ok(()));
        assert!(set.is_empty());
        assert_eq!(EpollError::Eexist.errno(), 17);
        assert_eq!(EpollError::Enoent.errno(), 2);
    }

    #[test]
    fn level_triggered_reports_while_ready_and_stops_when_not() {
        let mut set = EpollSet::new();
        set.ctl(EPOLL_CTL_ADD, 3, event(3, EPOLLIN, 42)).unwrap();
        let flag = Arc::new(AtomicU32::new(1));
        let mut ready = Vec::new();
        let mut probe = |fd: i32| -> u32 {
            assert_eq!(fd, 3);
            flag.load(Ordering::SeqCst)
        };
        assert_eq!(set.wait(8, 0, &mut ready, &mut probe), 1);
        assert_eq!(ready[0], event(3, EPOLLIN, 42));
        // Not ready anymore -> immediate 0 with timeout 0.
        flag.store(0, Ordering::SeqCst);
        assert_eq!(set.wait(8, 0, &mut ready, &mut probe), 0);
        // Ready again -> level-triggered reports again.
        flag.store(EPOLLIN, Ordering::SeqCst);
        assert_eq!(set.wait(8, 0, &mut ready, &mut probe), 1);
    }

    #[test]
    fn edge_triggered_reports_only_on_new_bits() {
        let mut set = EpollSet::new();
        set.ctl(EPOLL_CTL_ADD, 7, event(7, EPOLLIN | EPOLLOUT | EPOLLET, 9)).unwrap();
        let flag = Arc::new(AtomicU32::new(EPOLLIN));
        let mut ready = Vec::new();
        let mut probe = |_fd: i32| -> u32 { flag.load(Ordering::SeqCst) };
        // First wait: edge from 0 -> IN reports.
        assert_eq!(set.wait(8, 0, &mut ready, &mut probe), 1);
        // Same readiness without new bits: no report.
        assert_eq!(set.wait(8, 0, &mut ready, &mut probe), 0);
        // New OUT bit appears: reports.
        flag.store(EPOLLIN | EPOLLOUT, Ordering::SeqCst);
        assert_eq!(set.wait(8, 0, &mut ready, &mut probe), 1);
        assert_eq!(ready[0].events, EPOLLIN | EPOLLOUT);
    }

    #[test]
    fn oneshot_disables_until_rearmed() {
        let mut set = EpollSet::new();
        set.ctl(EPOLL_CTL_ADD, 4, event(4, EPOLLIN | EPOLLONESHOT, 7)).unwrap();
        let mut ready = Vec::new();
        let mut probe = |_fd: i32| -> u32 { EPOLLIN };
        assert_eq!(set.wait(8, 0, &mut ready, &mut probe), 1);
        assert_eq!(set.wait(8, 0, &mut ready, &mut probe), 0);
        // Re-arm through MOD (as epoll_ctl(2) prescribes).
        set.ctl(EPOLL_CTL_MOD, 4, event(4, EPOLLIN | EPOLLONESHOT, 7)).unwrap();
        assert_eq!(set.wait(8, 0, &mut ready, &mut probe), 1);
    }

    #[test]
    fn err_and_hup_are_reported_beyond_the_requested_mask() {
        let mut set = EpollSet::new();
        set.ctl(EPOLL_CTL_ADD, 2, event(2, EPOLLIN, 3)).unwrap();
        let mut ready = Vec::new();
        let mut probe = |_fd: i32| -> u32 { EPOLLIN | EPOLLHUP };
        assert_eq!(set.wait(8, 0, &mut ready, &mut probe), 1);
        assert_eq!(ready[0].events, EPOLLIN | EPOLLHUP);
    }

    #[test]
    fn maxevents_caps_the_report() {
        let mut set = EpollSet::new();
        for fd in 0..5 {
            set.ctl(EPOLL_CTL_ADD, fd, event(fd, EPOLLIN, fd as u64)).unwrap();
        }
        let mut ready = Vec::new();
        let mut probe = |_fd: i32| -> u32 { EPOLLIN };
        assert_eq!(set.wait(2, 0, &mut ready, &mut probe), 2);
    }

    #[test]
    fn timeout_zero_returns_immediately_and_positive_timeouts_expire() {
        let mut set = EpollSet::new();
        set.ctl(EPOLL_CTL_ADD, 1, event(1, EPOLLIN, 0)).unwrap();
        let mut ready = Vec::new();
        let mut silent = |_fd: i32| -> u32 { 0 };
        let started = std::time::Instant::now();
        assert_eq!(set.wait(8, 25, &mut ready, &mut silent), 0);
        assert!(started.elapsed() >= std::time::Duration::from_millis(20));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }
}
