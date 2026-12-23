//! Linux futex semantics (futex(2)) for guest threads, implemented as a
//! userspace waiter table.
//!
//! Atomicity model: every futex-word check and waiter-list mutation happens
//! under the single waiter-table lock, which is this emulation's atomicity
//! point for guest memory words. Guest threads are host threads in Stride,
//! so waiting parks the calling thread on a per-waiter condition variable.
//!
//! Timeouts: `op` takes a *relative* duration; the integration layer
//! converts absolute `FUTEX_WAIT_BITSET` deadlines to relative durations
//! before calling (documented limitation: absolute deadlines drift by
//! conversion jitter, acceptable for the runtime's purposes).

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// `FUTEX_WAIT` — sleep until the word at `addr` no longer equals `val`, or a wake.
pub const FUTEX_WAIT: u32 = 0;
/// `FUTEX_WAKE` — wake up to `val` waiters.
pub const FUTEX_WAKE: u32 = 1;
/// `FUTEX_REQUEUE` — wake on `addr`, then move remaining waiters to `addr2`.
pub const FUTEX_REQUEUE: u32 = 3;
/// `FUTEX_CMP_REQUEUE` — `FUTEX_REQUEUE` with a value pre-check.
pub const FUTEX_CMP_REQUEUE: u32 = 4;
/// `FUTEX_WAKE_OP` — atomic op on `addr2`, then a conditional double wake.
pub const FUTEX_WAKE_OP: u32 = 5;
/// `FUTEX_WAIT_BITSET` — `FUTEX_WAIT` with a waiter bitset.
pub const FUTEX_WAIT_BITSET: u32 = 9;
/// `FUTEX_WAKE_BITSET` — `FUTEX_WAKE` with a bitset filter.
pub const FUTEX_WAKE_BITSET: u32 = 10;
/// `FUTEX_PRIVATE_FLAG` — stripped before dispatch.
pub const FUTEX_PRIVATE_FLAG: u32 = 128;
/// The bitset that matches every waiter.
pub const FUTEX_BITSET_MATCH_ANY: u32 = u32::MAX;

// `FUTEX_WAKE_OP` encodings (linux/futex.h).
const OP_SET: u32 = 0;
const OP_ADD: u32 = 1;
const OP_OR: u32 = 2;
const OP_ANDN: u32 = 3;
const OP_XOR: u32 = 4;
const CMP_EQ: u32 = 0;
const CMP_NE: u32 = 1;
const CMP_LT: u32 = 2;
const CMP_LE: u32 = 3;
const CMP_GT: u32 = 4;
const CMP_GE: u32 = 5;

/// Builds a `FUTEX_WAKE_OP` encoding the way the kernel's `FUTEX_OP()` macro does.
pub const fn encode_wake_op(op: u32, cmp: u32, oparg: u32, cmparg: u32) -> u32 {
    ((op & 0xf) << 28) | ((cmp & 0xf) << 24) | ((oparg & 0xfff) << 12) | (cmparg & 0xfff)
}

/// Linux errno values surfaced by the futex emulation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FutexError {
    /// `EAGAIN` (11): the value check failed.
    Eagain,
    /// `EINVAL` (22): malformed arguments.
    Einval,
    /// `ENOSYS` (38): operation not implemented (e.g. PI futexes).
    Enosys,
    /// `ETIMEDOUT` (110): the wait deadline elapsed.
    Etimeout,
}

impl FutexError {
    pub fn errno(self) -> i32 {
        match self {
            FutexError::Eagain => 11,
            FutexError::Einval => 22,
            FutexError::Enosys => 38,
            FutexError::Etimeout => 110,
        }
    }
}

impl core::fmt::Display for FutexError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let name = match self {
            FutexError::Eagain => "EAGAIN",
            FutexError::Einval => "EINVAL",
            FutexError::Enosys => "ENOSYS",
            FutexError::Etimeout => "ETIMEDOUT",
        };
        write!(f, "{} (errno {})", name, self.errno())
    }
}

impl std::error::Error for FutexError {}

/// Guest-memory access for futex words (32-bit words at guest byte addresses).
pub trait FutexMemory {
    fn load_u32(&mut self, addr: u32) -> u32;
    fn store_u32(&mut self, addr: u32, value: u32);
}

struct Waiter {
    woken: Mutex<bool>,
    cond: Condvar,
    bitset: u32,
}

/// A table of guest futex waiters. One instance per runtime.
///
/// Lock ordering (deadlock rule): the waiter-table lock is never taken
/// while holding a waiter's `woken` mutex. Wake paths take the table lock
/// first, move handles out, drop the table lock, then set `woken`.
pub struct FutexTable {
    waiters: Mutex<HashMap<u32, Vec<Arc<Waiter>>>>,
}

impl Default for FutexTable {
    fn default() -> Self {
        Self::new()
    }
}

impl FutexTable {
    pub fn new() -> Self {
        FutexTable {
            waiters: Mutex::new(HashMap::new()),
        }
    }

    /// Number of threads currently blocked on `addr` (diagnostics/tests).
    pub fn waiter_count(&self, addr: u32) -> usize {
        self.waiters.lock().unwrap().get(&addr).map_or(0, |list| list.len())
    }

    /// Executes one futex operation.
    ///
    /// * `timeout` — relative wait deadline (only meaningful for waits).
    /// * `addr2`, `val2`, `val3` — second address, requeue count or the
    ///   `FUTEX_WAKE_OP` encoding, and the bitset / wake count / compare
    ///   value respectively, mirroring futex(2) after the caller splits
    ///   the raw syscall's overloaded fourth argument.
    ///
    /// Returns the operation result (0 for completed waits, the wake count
    /// for wakes, woken+requeued for requeues) or an errno-compatible error.
    pub fn op(
        &self,
        mem: &mut dyn FutexMemory,
        addr: u32,
        op: u32,
        val: u32,
        timeout: Option<Duration>,
        addr2: u32,
        val2: u32,
        val3: u32,
    ) -> Result<i64, FutexError> {
        let op = op & !FUTEX_PRIVATE_FLAG;
        match op {
            FUTEX_WAIT => self.wait(mem, addr, val, FUTEX_BITSET_MATCH_ANY, timeout),
            FUTEX_WAIT_BITSET => {
                if val3 == 0 {
                    return Err(FutexError::Einval);
                }
                self.wait(mem, addr, val, val3, timeout)
            }
            FUTEX_WAKE => self.wake(addr, FUTEX_BITSET_MATCH_ANY, val),
            FUTEX_WAKE_BITSET => {
                if val3 == 0 {
                    return Err(FutexError::Einval);
                }
                self.wake(addr, val3, val)
            }
            FUTEX_WAKE_OP => self.wake_op(mem, addr, val, addr2, val2, val3),
            FUTEX_REQUEUE | FUTEX_CMP_REQUEUE => {
                if addr == addr2 {
                    return Err(FutexError::Einval);
                }
                let mut map = self.waiters.lock().unwrap();
                if op == FUTEX_CMP_REQUEUE && mem.load_u32(addr) != val3 {
                    return Err(FutexError::Eagain);
                }
                let woken = take_waiters(&mut map, addr, FUTEX_BITSET_MATCH_ANY, val);
                let mut requeued: usize = 0;
                if val2 > 0 {
                    let drained: Vec<Arc<Waiter>> = map
                        .get_mut(&addr)
                        .map(|source| {
                            let take = (val2 as usize).min(source.len());
                            source.drain(..take).collect()
                        })
                        .unwrap_or_default();
                    requeued = drained.len();
                    map.entry(addr2).or_default().extend(drained);
                }
                drop(map);
                let woken_count = woken.len() as i64;
                notify_all(woken);
                Ok(woken_count + requeued as i64)
            }
            _ => Err(FutexError::Enosys),
        }
    }

    fn wait(
        &self,
        mem: &mut dyn FutexMemory,
        addr: u32,
        expected: u32,
        bitset: u32,
        timeout: Option<Duration>,
    ) -> Result<i64, FutexError> {
        let handle = Arc::new(Waiter {
            woken: Mutex::new(false),
            cond: Condvar::new(),
            bitset,
        });
        {
            let mut map = self.waiters.lock().unwrap();
            // Value check and enqueue under the same lock: the emulation's
            // atomicity point (kernel: enqueue if value matches).
            if mem.load_u32(addr) != expected {
                return Err(FutexError::Eagain);
            }
            map.entry(addr).or_default().push(handle.clone());
        }

        let deadline = timeout.map(|duration| Instant::now() + duration);
        let mut guard = handle.woken.lock().unwrap();
        loop {
            if *guard {
                // The waker already removed the handle from the table.
                return Ok(0);
            }
            let Some(deadline) = deadline else {
                guard = handle.cond.wait(guard).unwrap();
                continue;
            };
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (next, _) = handle.cond.wait_timeout(guard, deadline - now).unwrap();
            guard = next;
        }
        drop(guard);

        // Timeout path: remove ourselves, then re-check the flag in case a
        // wake raced us. The waker removes handles before setting the flag,
        // so at most one of us cleans up; no lock inversion occurs because
        // the `woken` mutex was dropped before taking the table lock.
        let mut map = self.waiters.lock().unwrap();
        if let Some(list) = map.get_mut(&addr) {
            list.retain(|waiter| !Arc::ptr_eq(waiter, &handle));
        }
        drop(map);
        if *handle.woken.lock().unwrap() {
            return Ok(0);
        }
        Err(FutexError::Etimeout)
    }

    fn wake(&self, addr: u32, bitset: u32, count: u32) -> Result<i64, FutexError> {
        let mut map = self.waiters.lock().unwrap();
        let woken = take_waiters(&mut map, addr, bitset, count);
        drop(map);
        let woken_count = woken.len();
        notify_all(woken);
        Ok(woken_count as i64)
    }

    fn wake_op(
        &self,
        mem: &mut dyn FutexMemory,
        addr: u32,
        nr_wake: u32,
        addr2: u32,
        encoding: u32,
        nr_wake2: u32,
    ) -> Result<i64, FutexError> {
        let op = (encoding >> 28) & 0xf;
        let cmp = (encoding >> 24) & 0xf;
        let oparg = (encoding >> 12) & 0xfff;
        let cmparg = encoding & 0xfff;
        if op > OP_XOR || cmp > CMP_GE {
            return Err(FutexError::Einval);
        }

        let mut map = self.waiters.lock().unwrap();
        // The atomic operation runs under the table lock, which is the
        // emulation's atomicity point for the second futex word.
        let oldval = mem.load_u32(addr2);
        let newval = match op {
            OP_SET => oparg,
            OP_ADD => oldval.wrapping_add(oparg),
            OP_OR => oldval | oparg,
            OP_ANDN => oldval & !oparg,
            _ => oldval ^ oparg,
        };
        mem.store_u32(addr2, newval);

        let old = oldval as i32;
        let arg = cmparg as i32;
        let comparison = match cmp {
            CMP_EQ => old == arg,
            CMP_NE => old != arg,
            CMP_LT => old < arg,
            CMP_LE => old <= arg,
            CMP_GT => old > arg,
            _ => old >= arg,
        };

        let mut woken = take_waiters(&mut map, addr, FUTEX_BITSET_MATCH_ANY, if comparison { nr_wake } else { 0 });
        let woken2 = take_waiters(&mut map, addr2, FUTEX_BITSET_MATCH_ANY, nr_wake2);
        drop(map);
        let total = woken.len() + woken2.len();
        woken.extend(woken2);
        notify_all(woken);
        Ok(total as i64)
    }
}

/// Removes up to `count` waiters whose bitset intersects `bitset`, without
/// notifying (caller must hold the table lock; notification happens after
/// the lock is dropped so wakes never run under the lock).
fn take_waiters(
    map: &mut HashMap<u32, Vec<Arc<Waiter>>>,
    addr: u32,
    bitset: u32,
    count: u32,
) -> Vec<Arc<Waiter>> {
    let mut taken = Vec::new();
    let Some(list) = map.get_mut(&addr) else {
        return taken;
    };
    let mut index = 0usize;
    while taken.len() < count as usize && index < list.len() {
        if list[index].bitset & bitset != 0 {
            taken.push(list.remove(index));
        } else {
            index += 1;
        }
    }
    if list.is_empty() {
        map.remove(&addr);
    }
    taken
}

fn notify_all(waiters: Vec<Arc<Waiter>>) {
    for waiter in waiters {
        {
            let mut guard = waiter.woken.lock().unwrap();
            *guard = true;
        }
        waiter.cond.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct TestMem {
        words: HashMap<u32, u32>,
    }

    impl TestMem {
        fn with(addr: u32, value: u32) -> Self {
            TestMem { words: [(addr, value)].into_iter().collect() }
        }
    }

    impl FutexMemory for TestMem {
        fn load_u32(&mut self, addr: u32) -> u32 {
            *self.words.get(&addr).unwrap_or(&0)
        }
        fn store_u32(&mut self, addr: u32, value: u32) {
            self.words.insert(addr, value);
        }
    }

    #[test]
    fn wait_value_mismatch_returns_eagain() {
        let table = FutexTable::new();
        let mut mem = TestMem::with(0x100, 7);
        let result = table.op(&mut mem, 0x100, FUTEX_WAIT, 6, Some(Duration::from_secs(1)), 0, 0, 0);
        assert_eq!(result, Err(FutexError::Eagain));
        assert_eq!(FutexError::Eagain.errno(), 11);
    }

    #[test]
    fn wait_bitset_zero_bitset_is_einval() {
        let table = FutexTable::new();
        let mut mem = TestMem::with(0x100, 7);
        let result = table.op(&mut mem, 0x100, FUTEX_WAIT_BITSET, 7, None, 0, 0, 0);
        assert_eq!(result, Err(FutexError::Einval));
    }

    #[test]
    fn wake_without_waiters_returns_zero() {
        let table = FutexTable::new();
        let mut mem = TestMem::default();
        let woken = table.op(&mut mem, 0x100, FUTEX_WAKE, u32::MAX, None, 0, 0, 0).unwrap();
        assert_eq!(woken, 0);
    }

    #[test]
    fn wait_times_out_with_etimedout() {
        let table = FutexTable::new();
        let mut mem = TestMem::with(0x100, 1);
        let result =
            table.op(&mut mem, 0x100, FUTEX_WAIT, 1, Some(Duration::from_millis(30)), 0, 0, 0);
        assert_eq!(result, Err(FutexError::Etimeout));
        assert_eq!(FutexError::Etimeout.errno(), 110);
        assert_eq!(table.waiter_count(0x100), 0);
    }

    #[test]
    fn private_flag_is_stripped() {
        let table = FutexTable::new();
        let mut mem = TestMem::with(0x100, 2);
        let result = table.op(
            &mut mem,
            0x100,
            FUTEX_WAIT | FUTEX_PRIVATE_FLAG,
            3,
            Some(Duration::from_millis(10)),
            0,
            0,
            0,
        );
        assert_eq!(result, Err(FutexError::Eagain));
    }

    #[test]
    fn unimplemented_operation_returns_enosys() {
        let table = FutexTable::new();
        let mut mem = TestMem::default();
        // 6 = FUTEX_LOCK_PI, deliberately not implemented.
        let result = table.op(&mut mem, 0x100, 6, 0, None, 0, 0, 0);
        assert_eq!(result, Err(FutexError::Enosys));
        assert_eq!(FutexError::Enosys.errno(), 38);
    }

    #[test]
    fn wake_wakes_only_the_requested_count() {
        let table = Arc::new(FutexTable::new());
        let started = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..3 {
            let table = Arc::clone(&table);
            let started = Arc::clone(&started);
            handles.push(std::thread::spawn(move || {
                started.fetch_add(1, Ordering::SeqCst);
                let mut mem = TestMem::with(0x100, 1);
                table.op(&mut mem, 0x100, FUTEX_WAIT, 1, Some(Duration::from_secs(10)), 0, 0, 0)
            }));
        }
        while started.load(Ordering::SeqCst) < 3 {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(80));

        let mut mem = TestMem::default();
        let woken = table.op(&mut mem, 0x100, FUTEX_WAKE, 2, None, 0, 0, 0).unwrap();
        assert_eq!(woken, 2);
        assert_eq!(table.waiter_count(0x100), 1);

        // Release the remaining waiter before joining so the test ends promptly.
        let woken = table.op(&mut mem, 0x100, FUTEX_WAKE, 1, None, 0, 0, 0).unwrap();
        assert_eq!(woken, 1);
        assert_eq!(table.waiter_count(0x100), 0);

        let results: Vec<_> = handles.into_iter().map(|handle| handle.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| **r == Ok(0)).count(), 3);
        assert_eq!(results.iter().filter(|r| **r == Err(FutexError::Etimeout)).count(), 0);
    }

    #[test]
    fn wake_bitset_filters_by_waiter_bitset() {
        let table = Arc::new(FutexTable::new());
        let started = Arc::new(AtomicUsize::new(0));
        let waiters: Vec<u32> = vec![0b0011, 0b1100];
        let mut handles = Vec::new();
        for bitset in waiters {
            let table = Arc::clone(&table);
            let started = Arc::clone(&started);
            handles.push(std::thread::spawn(move || {
                started.fetch_add(1, Ordering::SeqCst);
                let mut mem = TestMem::with(0x100, 1);
                table.op(&mut mem, 0x100, FUTEX_WAIT_BITSET, 1, Some(Duration::from_secs(10)), 0, 0, bitset)
            }));
        }
        while started.load(Ordering::SeqCst) < 2 {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(80));

        let mut mem = TestMem::default();
        // Wakes only the waiter whose bitset intersects 0b0100 (the 0b1100 one).
        let woken = table.op(&mut mem, 0x100, FUTEX_WAKE_BITSET, 1, None, 0, 0, 0b0100).unwrap();
        assert_eq!(woken, 1);

        // Drain the other waiter with a matching-any wake.
        let woken = table.op(&mut mem, 0x100, FUTEX_WAKE, 1, None, 0, 0, 0).unwrap();
        assert_eq!(woken, 1);
        for handle in handles {
            assert_eq!(handle.join().unwrap(), Ok(0));
        }
    }

    #[test]
    fn requeue_moves_remaining_waiters_and_counts_total() {
        let table = Arc::new(FutexTable::new());
        let started = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..3 {
            let table = Arc::clone(&table);
            let started = Arc::clone(&started);
            handles.push(std::thread::spawn(move || {
                started.fetch_add(1, Ordering::SeqCst);
                let mut mem = TestMem::with(0x100, 1);
                table.op(&mut mem, 0x100, FUTEX_WAIT, 1, Some(Duration::from_secs(10)), 0, 0, 0)
            }));
        }
        while started.load(Ordering::SeqCst) < 3 {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(80));

        let mut mem = TestMem::default();
        // Wake 1 on 0x100, requeue 2 to 0x200; returns 1 + 2.
        let total = table.op(&mut mem, 0x100, FUTEX_REQUEUE, 1, None, 0x200, 2, 0).unwrap();
        assert_eq!(total, 3);
        assert_eq!(table.waiter_count(0x100), 0);
        assert_eq!(table.waiter_count(0x200), 2);

        let woken = table.op(&mut mem, 0x200, FUTEX_WAKE, u32::MAX, None, 0, 0, 0).unwrap();
        assert_eq!(woken, 2);
        for handle in handles {
            assert_eq!(handle.join().unwrap(), Ok(0));
        }
    }

    #[test]
    fn cmp_requeue_value_mismatch_returns_eagain() {
        let table = Arc::new(FutexTable::new());
        let started = Arc::new(AtomicUsize::new(0));
        let handle = {
            let table = Arc::clone(&table);
            let started = Arc::clone(&started);
            std::thread::spawn(move || {
                started.fetch_add(1, Ordering::SeqCst);
                let mut mem = TestMem::with(0x100, 1);
                table.op(&mut mem, 0x100, FUTEX_WAIT, 1, Some(Duration::from_secs(10)), 0, 0, 0)
            })
        };
        while started.load(Ordering::SeqCst) < 1 {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(80));

        // Word still holds 1 but val3 claims 42 → EAGAIN, nothing moves.
        let mut mem = TestMem::default();
        let result = table.op(&mut mem, 0x100, FUTEX_CMP_REQUEUE, 1, None, 0x200, 1, 42);
        assert_eq!(result, Err(FutexError::Eagain));
        assert_eq!(table.waiter_count(0x100), 1);

        let woken = table.op(&mut mem, 0x100, FUTEX_WAKE, 1, None, 0, 0, 0).unwrap();
        assert_eq!(woken, 1);
        assert_eq!(handle.join().unwrap(), Ok(0));
    }

    #[test]
    fn requeue_to_same_address_is_einval() {
        let table = FutexTable::new();
        let mut mem = TestMem::default();
        let result = table.op(&mut mem, 0x100, FUTEX_REQUEUE, 1, None, 0x100, 1, 0);
        assert_eq!(result, Err(FutexError::Einval));
    }

    #[test]
    fn wake_op_applies_all_five_operations() {
        let table = FutexTable::new();
        let cases: [(u32, u32, u32, u32); 5] = [
            // (op, oldval, oparg, expected newval)
            (OP_SET, 0x1234, 0x0F, 0x0F),
            (OP_ADD, 0xFFFF_FFFF, 2, 1), // wrapping add
            (OP_OR, 0b1010, 0b0110, 0b1110),
            (OP_ANDN, 0b1111, 0b0011, 0b1100),
            (OP_XOR, 0b1111, 0b0101, 0b1010),
        ];
        for (op, oldval, oparg, expected) in cases {
            let mut mem = TestMem::with(0x200, oldval);
            // cmp NE with a never-matching cmparg keeps the addr-wake at zero
            // so the memory effect can be observed in isolation.
            let encoding = encode_wake_op(op, CMP_NE, oparg, oldval ^ 1);
            let table_wake = table.op(&mut mem, 0x100, FUTEX_WAKE_OP, 5, None, 0x200, encoding, 0).unwrap();
            assert_eq!(table_wake, 0, "op {} should wake nobody (no waiters)", op);
            assert_eq!(mem.load_u32(0x200), expected, "op {} newval", op);
        }
    }

    #[test]
    fn wake_op_wakes_first_address_only_when_comparison_holds() {
        let table = Arc::new(FutexTable::new());
        for comparison_holds in [true, false] {
            let started = Arc::new(AtomicUsize::new(0));
            let handle = {
                let table = Arc::clone(&table);
                let started = Arc::clone(&started);
                std::thread::spawn(move || {
                    started.fetch_add(1, Ordering::SeqCst);
                    let mut mem = TestMem::with(0x100, 1);
                    table.op(&mut mem, 0x100, FUTEX_WAIT, 1, Some(Duration::from_secs(10)), 0, 0, 0)
                })
            };
            while started.load(Ordering::SeqCst) < 1 {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(80));

            // oldval = 6, cmparg = 5: GT holds, LE does not.
            let mut mem = TestMem::with(0x200, 6);
            let cmp = if comparison_holds { CMP_GT } else { CMP_LE };
            let encoding = encode_wake_op(OP_ADD, cmp, 1, 5);
            let woken = table.op(&mut mem, 0x100, FUTEX_WAKE_OP, 1, None, 0x200, encoding, 0).unwrap();
            assert_eq!(woken, if comparison_holds { 1 } else { 0 });
            assert_eq!(mem.load_u32(0x200), 7, "the atomic op applies regardless of the comparison");
            if comparison_holds {
                assert_eq!(handle.join().unwrap(), Ok(0));
            } else {
                let mut mem = TestMem::default();
                table.op(&mut mem, 0x100, FUTEX_WAKE, 1, None, 0, 0, 0).unwrap();
                assert_eq!(handle.join().unwrap(), Ok(0));
            }
        }
    }

    #[test]
    fn wake_op_wakes_second_address_unconditionally() {
        let table = Arc::new(FutexTable::new());
        let started = Arc::new(AtomicUsize::new(0));
        let handle = {
            let table = Arc::clone(&table);
            let started = Arc::clone(&started);
            std::thread::spawn(move || {
                started.fetch_add(1, Ordering::SeqCst);
                let mut mem = TestMem::with(0x200, 1);
                table.op(&mut mem, 0x200, FUTEX_WAIT, 1, Some(Duration::from_secs(10)), 0, 0, 0)
            })
        };
        while started.load(Ordering::SeqCst) < 1 {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(80));

        // Comparison deliberately false: CMP_EQ with a non-matching cmparg,
        // and addr2 initially has no waiters.
        let mut mem = TestMem::with(0x300, 0);
        let encoding = encode_wake_op(OP_SET, CMP_EQ, 9, 1);
        let woken = table.op(&mut mem, 0x100, FUTEX_WAKE_OP, 7, None, 0x300, encoding, 3).unwrap();
        assert_eq!(woken, 0);
        assert_eq!(mem.load_u32(0x300), 9);

        // Now the real unconditional case: addr2 carries the waiter.
        let encoding = encode_wake_op(OP_SET, CMP_EQ, 9, 1);
        let woken = table.op(&mut mem, 0x100, FUTEX_WAKE_OP, 7, None, 0x200, encoding, 3).unwrap();
        assert_eq!(woken, 1);
        assert_eq!(handle.join().unwrap(), Ok(0));
    }

    #[test]
    fn wake_op_rejects_bad_encodings() {
        let table = FutexTable::new();
        let mut mem = TestMem::default();
        let bad_op = encode_wake_op(5, CMP_EQ, 0, 0);
        assert_eq!(
            table.op(&mut mem, 0x100, FUTEX_WAKE_OP, 1, None, 0x200, bad_op, 0),
            Err(FutexError::Einval)
        );
        let bad_cmp = encode_wake_op(OP_SET, 6, 0, 0);
        assert_eq!(
            table.op(&mut mem, 0x100, FUTEX_WAKE_OP, 1, None, 0x200, bad_cmp, 0),
            Err(FutexError::Einval)
        );
    }
}
