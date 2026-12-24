//! Linux poll(2) and select(2) guest-record layouts and timeout semantics.
//!
//! `struct pollfd` on aarch64 is `{ i32 fd; i16 events; i16 revents; }`
//! (8 bytes, little-endian). `fd_set` is 1024 bits stored as 128 bytes of
//! `long`s; `struct timeval` is `{ i64 tv_sec; i64 tv_usec; }`. Readiness is
//! supplied by the caller through a callback, exactly as in `epoll.rs`.

/// poll event bits (`include/uapi/asm-generic/poll.h` / poll(2)).
pub const POLLIN: u16 = 0x0001;
pub const POLLPRI: u16 = 0x0002;
pub const POLLOUT: u16 = 0x0004;
pub const POLLERR: u16 = 0x0008;
pub const POLLHUP: u16 = 0x0010;
pub const POLLNVAL: u16 = 0x0020;
pub const POLLRDNORM: u16 = 0x0040;
pub const POLLWRNORM: u16 = 0x0100;

/// select failure modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectError {
    /// `EBADF` (9): an fd in a set is out of range for `nfds`.
    Ebadf,
    /// `EINVAL` (22): nfds out of range or negative timeout component.
    Einval,
}

impl SelectError {
    pub fn errno(self) -> i32 {
        match self {
            SelectError::Ebadf => 9,
            SelectError::Einval => 22,
        }
    }
}

impl core::fmt::Display for SelectError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let name = match self {
            SelectError::Ebadf => "EBADF",
            SelectError::Einval => "EINVAL",
        };
        write!(f, "{} (errno {})", name, self.errno())
    }
}

impl std::error::Error for SelectError {}

/// One parsed `struct pollfd` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PollFd {
    pub fd: i32,
    pub events: u16,
    pub revents: u16,
}

/// Parses `count` consecutive 8-byte little-endian `struct pollfd` records.
pub fn parse_pollfds(bytes: &[u8], count: usize) -> Result<Vec<PollFd>, String> {
    if count.checked_mul(8).filter(|need| *need <= bytes.len()).is_none() {
        return Err("pollfd buffer shorter than count * sizeof(struct pollfd)".into());
    }
    let mut result = Vec::with_capacity(count);
    for index in 0..count {
        let base = index * 8;
        result.push(PollFd {
            fd: i32::from_le_bytes(bytes[base..base + 4].try_into().unwrap()),
            events: u16::from_le_bytes(bytes[base + 4..base + 6].try_into().unwrap()),
            revents: 0,
        });
    }
    Ok(result)
}

/// Encodes `struct pollfd` records (events + revents) back into guest layout.
pub fn encode_pollfds(fds: &[PollFd]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(fds.len() * 8);
    for entry in fds {
        bytes.extend_from_slice(&entry.fd.to_le_bytes());
        bytes.extend_from_slice(&entry.events.to_le_bytes());
        bytes.extend_from_slice(&entry.revents.to_le_bytes());
    }
    bytes
}

/// `poll(fds, timeout_ms, ready_fn)`: fills `revents` for every entry and
/// returns the number of entries with a non-zero `revents`. `revents` is
/// `(current & requested) | (kernel bits ERR|HUP|NVAL)`. Timeout semantics
/// follow poll(2): `-1` blocks until readiness, `0` returns immediately,
/// `> 0` waits up to that many milliseconds (1 ms granularity).
pub fn poll(
    fds: &mut [PollFd],
    timeout_ms: i32,
    mut ready_fn: impl FnMut(i32) -> u16,
) -> usize {
    let deadline = if timeout_ms < 0 {
        None
    } else {
        Some(std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms as u64))
    };
    loop {
        let mut ready = 0usize;
        for entry in fds.iter_mut() {
            entry.revents = if entry.fd < 0 {
                0
            } else {
                let current = ready_fn(entry.fd);
                let requested = entry.events & !(POLLERR | POLLHUP | POLLNVAL);
                (current & requested) | (current & (POLLERR | POLLHUP))
            };
            if entry.revents != 0 {
                ready += 1;
            }
        }
        if ready > 0 {
            return ready;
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

/// A 1024-bit fd set (Linux `fd_set` on aarch64: 128 bytes of bitmaps),
/// bit `n` set means fd `n` is requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FdSet {
    pub bits: [u64; 16],
}

impl FdSet {
    /// Parses a 128-byte little-endian guest `fd_set` record.
    pub fn parse(bytes: &[u8]) -> Result<FdSet, String> {
        if bytes.len() != 128 {
            return Err("fd_set must be exactly 128 bytes".into());
        }
        let mut bits = [0u64; 16];
        for (index, word) in bits.iter_mut().enumerate() {
            *word = u64::from_le_bytes(bytes[index * 8..index * 8 + 8].try_into().unwrap());
        }
        Ok(FdSet { bits })
    }

    /// Encodes the set into the guest's 128-byte record.
    pub fn encode(&self) -> [u8; 128] {
        let mut bytes = [0u8; 128];
        for (index, word) in self.bits.iter().enumerate() {
            bytes[index * 8..index * 8 + 8].copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    pub fn is_set(&self, fd: i32) -> bool {
        if !(0..1024).contains(&fd) {
            return false;
        }
        self.bits[fd as usize / 64] >> (fd as u32 % 64) & 1 == 1
    }

    pub fn set(&mut self, fd: i32) {
        if (0..1024).contains(&fd) {
            self.bits[fd as usize / 64] |= 1u64 << (fd as u32 % 64);
        }
    }

    pub fn clear(&mut self, fd: i32) {
        if (0..1024).contains(&fd) {
            self.bits[fd as usize / 64] &= !(1u64 << (fd as u32 % 64));
        }
    }

    /// Iterates the requested fds in ascending order.
    pub fn requested(&self) -> impl Iterator<Item = i32> + '_ {
        (0..1024i32).filter(|fd| self.is_set(*fd))
    }

    /// Drops every fd >= `nfds` (the parts select(2) ignores).
    pub fn truncate_to(&mut self, nfds: i32) {
        for fd in nfds..1024 {
            self.clear(fd);
        }
    }
}

/// `select(nfds, readfds, writefds, exceptfds, timeout_ms, ready_fn)`:
/// keeps only ready fds in each set (modifying in place like Linux), returns
/// the total count. `timeout_ms = None` blocks, `Some(0)` polls, a positive
/// value waits up to that many milliseconds (1 ms granularity); a negative
/// timeout is `EINVAL` per select(2). `nfds = 0` sleeps without touching
/// any set.
pub fn select(
    nfds: i32,
    mut readfds: Option<&mut FdSet>,
    mut writefds: Option<&mut FdSet>,
    mut exceptfds: Option<&mut FdSet>,
    timeout_ms: Option<i32>,
    mut ready_fn: impl FnMut(i32) -> u16,
) -> Result<usize, SelectError> {
    if !(0..=1024).contains(&nfds) {
        return Err(SelectError::Einval);
    }
    for set in readfds.iter().chain(writefds.iter()).chain(exceptfds.iter()) {
        if set.requested().any(|fd| fd >= nfds) {
            return Err(SelectError::Ebadf);
        }
    }
    let deadline = match timeout_ms {
        None => None,
        Some(ms) if ms < 0 => return Err(SelectError::Einval),
        Some(ms) => Some(std::time::Instant::now() + std::time::Duration::from_millis(ms as u64)),
    };
    const POLLIN: u16 = 0x0001;
    const POLLOUT: u16 = 0x0004;
    const POLLPRI: u16 = 0x0002;
    loop {
        let mut total = 0usize;
        if let Some(set) = readfds.as_deref_mut() {
            for fd in set.requested().collect::<Vec<_>>() {
                if ready_fn(fd) & POLLIN != 0 {
                    total += 1;
                } else {
                    set.clear(fd);
                }
            }
        }
        if let Some(set) = writefds.as_deref_mut() {
            for fd in set.requested().collect::<Vec<_>>() {
                if ready_fn(fd) & POLLOUT != 0 {
                    total += 1;
                } else {
                    set.clear(fd);
                }
            }
        }
        if let Some(set) = exceptfds.as_deref_mut() {
            for fd in set.requested().collect::<Vec<_>>() {
                if ready_fn(fd) & POLLPRI != 0 {
                    total += 1;
                } else {
                    set.clear(fd);
                }
            }
        }
        if total > 0 {
            return Ok(total);
        }
        match deadline {
            None => std::thread::sleep(std::time::Duration::from_millis(1)),
            Some(deadline) => {
                if std::time::Instant::now() >= deadline {
                    // On timeout Linux leaves the sets emptied.
                    for set in readfds.as_deref_mut().into_iter().chain(writefds.as_deref_mut().into_iter()).chain(exceptfds.as_deref_mut().into_iter()) {
                        for fd in set.requested().collect::<Vec<_>>() {
                            set.clear(fd);
                        }
                    }
                    return Ok(0);
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pollfd_round_trip_matches_linux_layout() {
        let records: [u8; 24] = [
            0x03, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            0x07, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00,
            0xff, 0xff, 0xff, 0xff, 0x45, 0x01, 0x00, 0x00,
        ];
        let fds = parse_pollfds(&records, 3).unwrap();
        assert_eq!(fds[0], PollFd { fd: 3, events: 1, revents: 0 });
        assert_eq!(fds[1], PollFd { fd: 7, events: 4, revents: 0 });
        assert_eq!(fds[2], PollFd { fd: -1, events: 0x145, revents: 0 });
        let encoded = encode_pollfds(&fds);
        assert_eq!(encoded[..16], records[..16]);
    }

    #[test]
    fn parse_rejects_short_buffers() {
        assert!(parse_pollfds(&[0u8; 7], 1).is_err());
        assert!(parse_pollfds(&[0u8; 15], 2).is_err());
    }

    #[test]
    fn poll_sets_revents_and_counts_ready_entries() {
        let mut fds = vec![
            PollFd { fd: 3, events: POLLIN | POLLOUT, revents: 0 },
            PollFd { fd: 4, events: POLLIN, revents: 0 },
            PollFd { fd: -2, events: POLLIN, revents: 0 },
        ];
        let ready = poll(&mut fds, 0, |fd| match fd {
            3 => POLLIN | POLLOUT,
            4 => POLLERR,
            _ => 0,
        });
        assert_eq!(ready, 2);
        assert_eq!(fds[0].revents, POLLIN | POLLOUT);
        // ERR is reported even though not requested.
        assert_eq!(fds[1].revents, POLLERR);
        // Negative fds are ignored.
        assert_eq!(fds[2].revents, 0);
    }

    #[test]
    fn poll_timeout_expires_with_zero_result() {
        let started = std::time::Instant::now();
        let mut fds = vec![PollFd { fd: 9, events: POLLIN, revents: 0 }];
        assert_eq!(poll(&mut fds, 20, |_| 0), 0);
        assert!(started.elapsed() >= std::time::Duration::from_millis(15));
    }

    #[test]
    fn fdset_round_trip_and_bit_operations() {
        let mut set = FdSet::default();
        set.set(0);
        set.set(63);
        set.set(64);
        set.set(1023);
        let bytes = set.encode();
        let mut parsed = FdSet::parse(&bytes).unwrap();
        assert_eq!(parsed, set);
        assert!(parsed.is_set(0) && parsed.is_set(63) && parsed.is_set(64) && parsed.is_set(1023));
        assert!(!parsed.is_set(1) && !parsed.is_set(1024));
        parsed.clear(64);
        assert!(!parsed.is_set(64));
        assert!(FdSet::parse(&[0u8; 127]).is_err());
    }

    #[test]
    fn select_keeps_ready_fds_and_drops_the_rest() {
        let mut read = FdSet::default();
        read.set(3);
        read.set(5);
        let mut write = FdSet::default();
        write.set(3);
        let mut read_copy = read.clone();
        let mut write_copy = write.clone();
        let count = select(
            64,
            Some(&mut read_copy),
            Some(&mut write_copy),
            None,
            Some(0),
            |fd| if fd == 5 { POLLIN } else if fd == 3 { POLLOUT } else { 0 },
        )
        .unwrap();
        assert_eq!(count, 2);
        assert!(!read_copy.is_set(3));
        assert!(read_copy.is_set(5));
        assert!(write_copy.is_set(3));
    }

    #[test]
    fn select_reports_badf_for_out_of_range_fds() {
        let mut read = FdSet::default();
        read.set(100);
        let mut read_copy = read;
        assert_eq!(
            select(64, Some(&mut read_copy), None, None, Some(0), |_| POLLIN),
            Err(SelectError::Ebadf)
        );
        assert_eq!(SelectError::Ebadf.errno(), 9);
        assert_eq!(SelectError::Einval.errno(), 22);
    }

    #[test]
    fn select_timeout_empties_the_sets() {
        let mut read = FdSet::default();
        read.set(2);
        let mut read_copy = read;
        let started = std::time::Instant::now();
        assert_eq!(
            select(1024, Some(&mut read_copy), None, None, Some(15), |_| 0).unwrap(),
            0
        );
        assert!(read_copy.requested().next().is_none());
        assert!(started.elapsed() >= std::time::Duration::from_millis(10));
    }
}
