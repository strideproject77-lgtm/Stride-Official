//! Linux eventfd semantics (eventfd(2)).
//!
//! A counter with blocking read/write. With `EFD_SEMAPHORE`, each read
//! returns 1 and decrements; without it, a read returns the whole counter
//! and resets it to zero. Writes block while the counter is within
//! `u64::MAX - 1` of overflowing; reads block while the counter is zero.

use std::sync::{Condvar, Mutex};

/// eventfd failure modes with their Linux errnos.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventFdError {
    /// `EAGAIN` (11): operation would block but the fd is nonblocking.
    Eagain,
    /// `EINVAL` (22): `u64::MAX` is an invalid write value.
    Einval,
}

impl EventFdError {
    pub fn errno(self) -> i32 {
        match self {
            EventFdError::Eagain => 11,
            EventFdError::Einval => 22,
        }
    }
}

impl core::fmt::Display for EventFdError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let name = match self {
            EventFdError::Eagain => "EAGAIN",
            EventFdError::Einval => "EINVAL",
        };
        write!(f, "{} (errno {})", name, self.errno())
    }
}

impl std::error::Error for EventFdError {}

struct EventFdState {
    counter: u64,
    semaphore: bool,
    nonblocking: bool,
}

/// One eventfd object. One instance per guest fd, owned by the integration
/// layer.
pub struct EventFd {
    state: Mutex<EventFdState>,
    cond: Condvar,
}

impl EventFd {
    pub fn new(init: u32, semaphore: bool, nonblocking: bool) -> Self {
        EventFd {
            state: Mutex::new(EventFdState {
                counter: init as u64,
                semaphore,
                nonblocking,
            }),
            cond: Condvar::new(),
        }
    }

    /// Reads the counter per `EFD_SEMAPHORE` semantics; blocks (or returns
    /// `EAGAIN` when nonblocking) while the counter is zero.
    pub fn read(&self) -> Result<u64, EventFdError> {
        let mut state = self.state.lock().unwrap();
        loop {
            if state.counter > 0 {
                let value = if state.semaphore {
                    state.counter -= 1;
                    1
                } else {
                    let value = state.counter;
                    state.counter = 0;
                    value
                };
                drop(state);
                // A blocked writer may now be able to proceed.
                self.cond.notify_all();
                return Ok(value);
            }
            if state.nonblocking {
                return Err(EventFdError::Eagain);
            }
            state = self.cond.wait(state).unwrap();
        }
    }

    /// Adds `value` to the counter; blocks (or returns `EAGAIN` when
    /// nonblocking) while the addition would overflow `u64::MAX - 1`,
    /// exactly as eventfd(2) specifies.
    pub fn write(&self, value: u64) -> Result<(), EventFdError> {
        if value == u64::MAX {
            return Err(EventFdError::Einval);
        }
        let mut state = self.state.lock().unwrap();
        loop {
            let room = u64::MAX - 1 - state.counter;
            if value <= room {
                state.counter += value;
                drop(state);
                self.cond.notify_all();
                return Ok(());
            }
            if state.nonblocking {
                return Err(EventFdError::Eagain);
            }
            state = self.cond.wait(state).unwrap();
        }
    }

    /// Current counter value (diagnostics/tests).
    pub fn current(&self) -> u64 {
        self.state.lock().unwrap().counter
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn non_semaphore_read_returns_and_resets_the_counter() {
        let fd = EventFd::new(42, false, false);
        assert_eq!(fd.read(), Ok(42));
        assert_eq!(fd.current(), 0);
    }

    #[test]
    fn semaphore_read_returns_one_and_decrements() {
        let fd = EventFd::new(3, true, false);
        assert_eq!(fd.read(), Ok(1));
        assert_eq!(fd.read(), Ok(1));
        assert_eq!(fd.current(), 1);
    }

    #[test]
    fn writes_accumulate() {
        let fd = EventFd::new(1, false, false);
        fd.write(5).unwrap();
        fd.write(7).unwrap();
        assert_eq!(fd.current(), 13);
    }

    #[test]
    fn nonblocking_read_of_empty_counter_is_eagain() {
        let fd = EventFd::new(0, false, true);
        assert_eq!(fd.read(), Err(EventFdError::Eagain));
        assert_eq!(EventFdError::Eagain.errno(), 11);
    }

    #[test]
    fn write_of_u64_max_is_einval() {
        let fd = EventFd::new(0, false, false);
        assert_eq!(fd.write(u64::MAX), Err(EventFdError::Einval));
        assert_eq!(EventFdError::Einval.errno(), 22);
    }

    #[test]
    fn nonblocking_write_past_max_minus_one_is_eagain() {
        let fd = EventFd::new(0, false, true);
        fd.write(u64::MAX - 1).unwrap();
        assert_eq!(fd.write(1), Err(EventFdError::Eagain));
    }

    #[test]
    fn blocking_read_wakes_on_write() {
        let fd = Arc::new(EventFd::new(0, false, false));
        let reader = {
            let fd = Arc::clone(&fd);
            std::thread::spawn(move || fd.read())
        };
        std::thread::sleep(Duration::from_millis(80));
        fd.write(9).unwrap();
        assert_eq!(reader.join().unwrap(), Ok(9));
    }

    #[test]
    fn blocking_write_wakes_after_draining_read() {
        let fd = Arc::new(EventFd::new(0, false, false));
        fd.write(u64::MAX - 1).unwrap();
        let writer = {
            let fd = Arc::clone(&fd);
            std::thread::spawn(move || fd.write(2))
        };
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(fd.read(), Ok(u64::MAX - 1));
        writer.join().unwrap().unwrap();
        assert_eq!(fd.current(), 2);
    }
}
