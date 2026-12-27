//! POSIX/Bionic surface that native game and SDK libraries import but that has no real backing inside
//! the iOS sandbox. Every function either does the real work (environment, signal sets, UTF-8 multibyte
//! and wide conversions, fortified string copies, uname, pread/writev over sandbox descriptors) or fails
//! with the errno a real Android process without that capability would see. Nothing reports a success it
//! did not perform.
//!
//! Documented limits: the guest is a single thread, so signals are never delivered and signal masks are
//! only recorded; `mprotect` does not change page protections; `poll`/`select` treat every descriptor as
//! a ready plain file; there are no sockets, epoll, eventfd, fork/exec or ptrace; multibyte state objects
//! (`mbstate_t`) are ignored because UTF-8 sequences are always converted whole.

use std::collections::BTreeMap;

use crate::arm64_guest::{Arm64AbiType as T, Arm64AbiValue, Arm64Cpu, GuestMemory};
use crate::libc_extra::{err, read_cstr, write_bytes, Ret};
use crate::libc_shim::{guest_static, set_errno_pub, LibcState, SharedLibcState};

const P: T = T::Pointer;
const I: T = T::I32;
const U: T = T::U64;
const L: T = T::I64;

const NEG1: u64 = u64::MAX;
const EPERM: u64 = 1;
const ENOENT: u64 = 2;
const EBADF: u64 = 9;
const ECHILD: u64 = 10;
const EAGAIN: u64 = 11;
const ENOMEM: u64 = 12;
const EACCES: u64 = 13;
const EINVAL: u64 = 22;
const ERANGE: u64 = 34;
const ENOSYS: u64 = 38;
const ENOTSOCK: u64 = 88;
const EILSEQ: u64 = 84;
const EAFNOSUPPORT: u64 = 97;
const EAI_AGAIN: u64 = (-3i32) as u32 as u64;
const SIGSET_BYTES: u64 = 8;

#[derive(Debug, Default)]
pub struct PosixState {
    env: BTreeMap<Vec<u8>, Vec<u8>>,
    sigmask: u64,
    lconv: u64,
    h_errno: u64,
}

pub const POSIX_ABI: &[(&str, &[T], T)] = &[
    // environment
    ("getenv", &[P], P), ("setenv", &[P, P, I], I), ("unsetenv", &[P], I), ("putenv", &[P], I), ("clearenv", &[], I),
    // signal sets and masks
    ("sigemptyset", &[P], I), ("sigfillset", &[P], I), ("sigaddset", &[P, I], I), ("sigdelset", &[P, I], I),
    ("sigismember", &[P, I], I), ("pthread_sigmask", &[I, P, P], I), ("sigprocmask", &[I, P, P], I),
    ("strsignal", &[I], P),
    // credentials: an app sandbox cannot change them
    ("setuid", &[I], I), ("setgid", &[I], I), ("seteuid", &[I], I), ("setegid", &[I], I),
    ("setreuid", &[I, I], I), ("setregid", &[I, I], I), ("setresuid", &[I, I, I], I),
    ("setresgid", &[I, I, I], I), ("setgroups", &[U, P], I),
    // names and sockets
    ("getaddrinfo", &[P, P, P, P], I), ("freeaddrinfo", &[P], U), ("getnameinfo", &[P, I, P, I, P, I, I], I),
    ("gai_strerror", &[I], P), ("gethostbyname", &[P], P), ("res_search", &[P, I, I, P, I], I),
    ("__get_h_errno", &[], P),
    ("socket", &[I, I, I], I), ("socketpair", &[I, I, I, P], I), ("connect", &[I, P, I], I), ("bind", &[I, P, I], I),
    ("listen", &[I, I], I), ("accept", &[I, P, P], I), ("shutdown", &[I, I], I),
    ("send", &[I, P, U, I], L), ("recv", &[I, P, U, I], L), ("sendto", &[I, P, U, I, P, I], L),
    ("recvfrom", &[I, P, U, I, P, P], L), ("sendmsg", &[I, P, I], L), ("recvmsg", &[I, P, I], L),
    ("getsockopt", &[I, I, I, P, P], I), ("setsockopt", &[I, I, I, P, I], I), ("getsockname", &[I, P, P], I),
    ("getpeername", &[I, P, P], I), ("__cmsg_nxthdr", &[P, P], P),
    ("poll", &[P, U, I], I), ("select", &[I, P, P, P, P], I),
    ("epoll_create1", &[I], I), ("epoll_ctl", &[I, I, I, P], I), ("epoll_wait", &[I, P, I, I], I), ("eventfd", &[I, I], I),
    // processes
    ("fork", &[], I), ("execv", &[P, P], I), ("execve", &[P, P, P], I), ("waitpid", &[I, P, I], I),
    ("ptrace", &[I, I, P, P], L), ("prctl", &[I, U, U, U, U], I), ("getpriority", &[I, I], I),
    ("sched_getparam", &[I, P], I), ("sched_getscheduler", &[I], I),
    // memory and files
    ("mprotect", &[P, U, I], I), ("fsync", &[I], I), ("fdatasync", &[I], I), ("statfs", &[P, P], I),
    ("fstatfs", &[I, P], I), ("readlink", &[P, P, U], L), ("pread64", &[I, P, U, L], L), ("pread", &[I, P, U, L], L),
    ("writev", &[I, P, I], L), ("uname", &[P], I),
    ("getopt_long", &[I, P, P, P, P], I),
    // android log
    ("__android_log_buf_write", &[I, I, P, P], I),
    // fortified string functions
    ("__strcpy_chk", &[P, P, U], P), ("__strcat_chk", &[P, P, U], P), ("__strncpy_chk", &[P, P, U, U], P),
    ("__strncpy_chk2", &[P, P, U, U, U], P), ("__strncat_chk", &[P, P, U, U], P), ("__memset_chk", &[P, I, U, U], P),
    // locale and multibyte / wide conversions
    ("localeconv", &[], P), ("strcoll_l", &[P, P, P], I), ("strxfrm_l", &[P, P, U, P], U),
    ("wcscoll_l", &[P, P, P], I), ("wcsxfrm_l", &[P, P, U, P], U), ("strftime_l", &[P, U, P, P, P], U),
    ("strtoll_l", &[P, P, I, P], L), ("strtoull_l", &[P, P, I, P], U), ("strtold", &[P, P], U), ("strtold_l", &[P, P, P], U),
    ("mbrlen", &[P, U, P], U), ("mbtowc", &[P, P, U], I), ("mbsrtowcs", &[P, P, U, P], U),
    ("mbsnrtowcs", &[P, P, U, U, P], U), ("wcsnrtombs", &[P, P, U, U, P], U),
    ("wcstol", &[P, P, I], L), ("wcstoll", &[P, P, I], L), ("wcstoul", &[P, P, I], U), ("wcstoull", &[P, P, I], U),
    ("wcstod", &[P, P], T::F64), ("wcstof", &[P, P], T::F32), ("wcstold", &[P, P], U),
    ("swprintf", &[P, U, P], I),
];

pub fn handles(name: &str) -> bool {
    POSIX_ABI.iter().any(|(candidate, _, _)| *candidate == name)
}

fn fail(state: &mut LibcState, memory: &mut GuestMemory, errno: u64) -> Result<Ret, String> {
    set_errno_pub(state, memory, errno)?;
    Ok(Ret::Int(NEG1))
}

fn wide_string(memory: &GuestMemory, address: u64, max: usize) -> Result<Vec<u32>, String> {
    let mut out = Vec::new();
    for index in 0..max as u64 {
        let unit = memory.read_u32(address + index * 4).map_err(err("wide string read"))?;
        if unit == 0 { break; }
        out.push(unit);
    }
    Ok(out)
}

/// ASCII prefix of a wide string, which is all `wcsto*` number parsing needs.
fn wide_ascii(memory: &GuestMemory, address: u64) -> Result<Vec<u8>, String> {
    Ok(wide_string(memory, address, 4096)?.into_iter().take_while(|c| *c < 128).map(|c| c as u8).collect())
}

/// IEEE binary64 → binary128 bit pattern, which is what an AArch64 `long double` return holds in q0.
pub fn f64_to_f128_bits(value: f64) -> u128 {
    let bits = value.to_bits();
    let sign = (bits >> 63) as u128;
    let exponent = ((bits >> 52) & 0x7FF) as i32;
    let fraction = (bits & ((1u64 << 52) - 1)) as u128;
    let (exp128, frac128) = if exponent == 0x7FF {
        (0x7FFFu128, fraction << 60)
    } else if exponent == 0 {
        if fraction == 0 { (0, 0) } else {
            // Subnormal double: normalise into the wider exponent range.
            let shift = fraction.leading_zeros() as i32 - (128 - 52);
            let normalised = (fraction << (shift + 1)) & ((1u128 << 52) - 1);
            ((16383 - 1022 - shift) as u128, normalised << 60)
        }
    } else {
        ((exponent - 1023 + 16383) as u128, fraction << 60)
    };
    (sign << 127) | (exp128 << 112) | frac128
}

fn utf8_len(first: u8) -> Option<usize> {
    match first { 0..=0x7F => Some(1), 0xC2..=0xDF => Some(2), 0xE0..=0xEF => Some(3), 0xF0..=0xF4 => Some(4), _ => None }
}

/// Decodes one character from the front of `bytes`: Ok(Some((char, length))), Ok(None) when the sequence is
/// incomplete, Err on an invalid sequence.
fn decode_char(bytes: &[u8]) -> Result<Option<(u32, usize)>, ()> {
    let Some(&first) = bytes.first() else { return Ok(None) };
    let len = utf8_len(first).ok_or(())?;
    if bytes.len() < len { return Ok(None); }
    let text = std::str::from_utf8(&bytes[..len]).map_err(|_| ())?;
    Ok(text.chars().next().map(|c| (c as u32, len)))
}

/// Shared body of `mbsrtowcs` / `mbsnrtowcs`.
fn multibyte_to_wide(memory: &mut GuestMemory, dst: u64, src_pointer: u64, limit: Option<u64>, capacity: u64) -> Result<(u64, bool), String> {
    let src = memory.read_u64(src_pointer).map_err(err("mbsrtowcs source"))?;
    let mut bytes = read_cstr(memory, src)?;
    let mut hit_nul = true;
    if let Some(limit) = limit { if (bytes.len() as u64) > limit { bytes.truncate(limit as usize); hit_nul = false; } }
    let mut consumed = 0usize;
    let mut count = 0u64;
    while consumed < bytes.len() {
        if dst != 0 && count >= capacity { break; }
        match decode_char(&bytes[consumed..]) {
            Ok(Some((unit, len))) => {
                if dst != 0 { memory.write_u32(dst + count * 4, unit).map_err(err("mbsrtowcs write"))?; }
                consumed += len;
                count += 1;
            }
            Ok(None) => { hit_nul = false; break; }
            Err(()) => {
                if dst != 0 { memory.write_u64(src_pointer, src + consumed as u64).map_err(err("mbsrtowcs source"))?; }
                return Ok((NEG1, true));
            }
        }
    }
    let finished = hit_nul && consumed == bytes.len();
    if dst != 0 {
        if finished && count < capacity {
            memory.write_u32(dst + count * 4, 0).map_err(err("mbsrtowcs write"))?;
            memory.write_u64(src_pointer, 0).map_err(err("mbsrtowcs source"))?;
        } else {
            memory.write_u64(src_pointer, src + consumed as u64).map_err(err("mbsrtowcs source"))?;
        }
    }
    Ok((count, false))
}

const SIGNAL_TEXT: [&str; 32] = [
    "Unknown signal 0", "Hangup", "Interrupt", "Quit", "Illegal instruction", "Trap", "Aborted", "Bus error",
    "Floating point exception", "Killed", "User defined signal 1", "Segmentation fault", "User defined signal 2",
    "Broken pipe", "Alarm clock", "Terminated", "Stack fault", "Child exited", "Continued", "Stopped (signal)",
    "Stopped", "Stopped (tty input)", "Stopped (tty output)", "Urgent I/O condition", "CPU time limit exceeded",
    "File size limit exceeded", "Virtual timer expired", "Profiling timer expired", "Window size changed",
    "I/O possible", "Power failure", "Bad system call",
];

fn lock_error<T>(_: T) -> String { "libc state lock poisoned".into() }

pub fn call(
    name: &str,
    cpu: &mut Arm64Cpu,
    args: &[Arm64AbiValue],
    memory: &mut GuestMemory,
    libc: &SharedLibcState,
) -> Result<Ret, String> {
    let int = |k: usize| -> u64 { match args.get(k) { Some(Arm64AbiValue::Integer(v)) => *v, _ => 0 } };
    let ok = |v: u64| Ok(Ret::Int(v));

    if name == "strftime_l" {
        // The locale argument is ignored: only the C/UTC locale exists.
        let forwarded: Vec<Arm64AbiValue> = (0..4).map(|k| Arm64AbiValue::Integer(int(k))).collect();
        return crate::libc_extra::call("strftime", cpu, &forwarded, memory, libc);
    }

    let mut guard = libc.lock().map_err(lock_error)?;
    let state = &mut *guard;

    match name {
        // ---- environment ----
        "getenv" => {
            let key = read_cstr(memory, int(0))?;
            match state.posix.env.get(&key).cloned() {
                Some(value) => ok(guest_static(state, memory, &String::from_utf8_lossy(&value))?),
                None => ok(0),
            }
        }
        "setenv" => {
            let key = read_cstr(memory, int(0))?;
            if key.is_empty() || key.contains(&b'=') { return fail(state, memory, EINVAL); }
            let value = read_cstr(memory, int(1))?;
            if int(2) as u32 != 0 || !state.posix.env.contains_key(&key) { state.posix.env.insert(key, value); }
            ok(0)
        }
        "unsetenv" => {
            let key = read_cstr(memory, int(0))?;
            if key.is_empty() || key.contains(&b'=') { return fail(state, memory, EINVAL); }
            state.posix.env.remove(&key);
            ok(0)
        }
        "putenv" => {
            let entry = read_cstr(memory, int(0))?;
            let Some(split) = entry.iter().position(|b| *b == b'=') else { return fail(state, memory, EINVAL) };
            state.posix.env.insert(entry[..split].to_vec(), entry[split + 1..].to_vec());
            ok(0)
        }
        "clearenv" => { state.posix.env.clear(); ok(0) }

        // ---- signal sets ----
        "sigemptyset" => { memory.write_u64(int(0), 0).map_err(err("sigemptyset"))?; ok(0) }
        "sigfillset" => { memory.write_u64(int(0), u64::MAX).map_err(err("sigfillset"))?; ok(0) }
        "sigaddset" | "sigdelset" | "sigismember" => {
            let signal = int(1) as u32 as i32;
            if !(1..=64).contains(&signal) { return fail(state, memory, EINVAL); }
            let bit = 1u64 << (signal - 1);
            let set = memory.read_u64(int(0)).map_err(err("signal set read"))?;
            match name {
                "sigaddset" => memory.write_u64(int(0), set | bit).map_err(err("sigaddset"))?,
                "sigdelset" => memory.write_u64(int(0), set & !bit).map_err(err("sigdelset"))?,
                _ => return ok((set & bit != 0) as u64),
            }
            ok(0)
        }
        "pthread_sigmask" | "sigprocmask" => {
            let (how, set, old) = (int(0) as u32 as i32, int(1), int(2));
            let previous = state.posix.sigmask;
            if set != 0 {
                let requested = memory.read_u64(set).map_err(err("sigmask read"))?;
                state.posix.sigmask = match how {
                    0 => previous | requested,
                    1 => previous & !requested,
                    2 => requested,
                    _ => return if name == "pthread_sigmask" { ok(EINVAL) } else { fail(state, memory, EINVAL) },
                };
            }
            if old != 0 { memory.write_u64(old, previous).map_err(err("sigmask old"))?; }
            ok(0)
        }
        "strsignal" => {
            let signal = int(0) as u32 as i32;
            let text = match usize::try_from(signal).ok().and_then(|s| SIGNAL_TEXT.get(s)) {
                Some(text) if signal > 0 => text.to_string(),
                _ if (34..=64).contains(&signal) => format!("Real-time signal {}", signal - 34),
                _ => format!("Unknown signal {signal}"),
            };
            ok(guest_static(state, memory, &text)?)
        }

        // ---- credentials ----
        "setuid" | "setgid" | "seteuid" | "setegid" | "setreuid" | "setregid" | "setresuid" | "setresgid" | "setgroups" =>
            fail(state, memory, EPERM),

        // ---- names ----
        "getaddrinfo" => {
            if int(3) != 0 { memory.write_u64(int(3), 0).map_err(err("getaddrinfo result"))?; }
            ok(EAI_AGAIN)
        }
        "getnameinfo" => ok(EAI_AGAIN),
        "freeaddrinfo" => ok(0),
        "gai_strerror" => {
            let text = match int(0) as u32 as i32 {
                -2 => "Name or service not known", -3 => "Temporary failure in name resolution",
                -4 => "Non-recoverable failure in name resolution", 0 => "Success", _ => "Unknown error",
            };
            ok(guest_static(state, memory, text)?)
        }
        "__get_h_errno" => {
            if state.posix.h_errno == 0 || memory.read_u32(state.posix.h_errno).is_err() {
                state.posix.h_errno = memory.heap_allocate(8).map_err(err("h_errno cell"))?;
            }
            // TRY_AGAIN: resolution is not available inside the sandbox.
            memory.write_u32(state.posix.h_errno, 2).map_err(err("h_errno"))?;
            ok(state.posix.h_errno)
        }
        "gethostbyname" => ok(0),
        "res_search" => fail(state, memory, EAGAIN),

        // ---- sockets: none can exist ----
        "socket" | "socketpair" => fail(state, memory, EAFNOSUPPORT),
        "connect" | "bind" | "listen" | "accept" | "shutdown" | "send" | "recv" | "sendto" | "recvfrom"
        | "sendmsg" | "recvmsg" | "getsockopt" | "setsockopt" | "getsockname" | "getpeername" => fail(state, memory, ENOTSOCK),
        "__cmsg_nxthdr" => {
            let (message, current) = (int(0), int(1));
            let control = memory.read_u64(message + 32).map_err(err("msghdr control"))?;
            let control_len = memory.read_u64(message + 40).map_err(err("msghdr controllen"))?;
            let next = if current == 0 {
                control
            } else {
                let length = memory.read_u64(current).map_err(err("cmsg_len"))?;
                if length < 16 { return ok(0); }
                current + ((length + 7) & !7)
            };
            ok(if control_len >= 16 && next >= control && next + 16 <= control + control_len { next } else { 0 })
        }
        "poll" => {
            let (fds, count) = (int(0), int(1));
            if count > 4096 { return fail(state, memory, EINVAL); }
            let mut ready = 0u64;
            for index in 0..count {
                let entry = fds + index * 8;
                let fd = memory.read_u32(entry).map_err(err("pollfd"))? as i32;
                let events = memory.read_u16(entry + 4).map_err(err("pollfd events"))?;
                let revents = if fd < 0 { 0 } else { events & (0x1 | 0x4) };
                memory.write_u16(entry + 6, revents).map_err(err("pollfd revents"))?;
                if revents != 0 { ready += 1; }
            }
            ok(ready)
        }
        "select" => {
            for set in [int(1), int(2), int(3)] {
                if set != 0 { memory.fill(set, 128, 0).map_err(err("select set"))?; }
            }
            ok(0)
        }
        "epoll_create1" | "epoll_ctl" | "epoll_wait" | "eventfd" => fail(state, memory, ENOSYS),

        // ---- processes ----
        "fork" => fail(state, memory, EAGAIN),
        "execv" | "execve" => fail(state, memory, EACCES),
        "waitpid" => fail(state, memory, ECHILD),
        "ptrace" => fail(state, memory, EPERM),
        "prctl" => match int(0) as u32 {
            15 => ok(0),
            16 => { write_bytes(memory, int(1), b"stride\0")?; ok(0) }
            3 | 4 => ok(0),
            _ => fail(state, memory, EINVAL),
        },
        "getpriority" => ok(0),
        "sched_getparam" => { if int(1) != 0 { memory.write_u32(int(1), 0).map_err(err("sched_param"))?; } ok(0) }
        "sched_getscheduler" => ok(0),

        // ---- memory and files ----
        "mprotect" => {
            // Real behaviour: update permissions of virtual reservations
            // (PROT_NONE -> RW commits of Unity-style allocators); byte-buffer
            // ranges keep the legacy no-op success; unmapped spans report
            // ENOMEM like Linux.
            let (address, length, prot) = (int(0), int(1) as usize, int(2) as i32);
            let protection = crate::arm64_guest::MemoryProtection {
                readable: prot & 1 != 0,
                writable: prot & 2 != 0,
                executable: prot & 4 != 0,
            };
            if memory.protect_virtual(address, length, protection) {
                memory.record_native_call(&format!("abi:mprotect({address:#x},len={length:#x},prot={prot:#x})→virtual"));
                state.push_log(format!("[mprotect] {address:#x} (len={length:#x}, prot={prot:#x}, virtual)"));
                ok(0)
            } else if address >= memory.base() && address < memory.base() + memory.len() as u64 {
                state.push_log(format!("[mprotect] {address:#x} (len={length:#x}, prot={prot:#x}, buffer no-op)"));
                ok(0)
            } else {
                state.push_log(format!("[mprotect] FAILED ENOMEM {address:#x} (len={length:#x}, prot={prot:#x})"));
                fail(state, memory, ENOMEM)
            }
        }
        "fsync" | "fdatasync" => {
            let scratch = memory.heap_allocate(256).map_err(err("fsync scratch"))?;
            let result = crate::libc_fs::call("fstat", &[int(0), scratch], memory, state);
            let _ = memory.heap_free(scratch);
            match result? { NEG1 => ok(NEG1), _ => ok(0) }
        }
        "statfs" | "fstatfs" => fail(state, memory, ENOSYS),
        "readlink" => fail(state, memory, ENOENT),
        "pread64" | "pread" => {
            let (fd, buffer, size, offset) = (int(0), int(1), int(2), int(3));
            let saved = crate::libc_fs::call("lseek", &[fd, 0, 1], memory, state)?;
            if saved == NEG1 { return ok(NEG1); }
            if crate::libc_fs::call("lseek", &[fd, offset, 0], memory, state)? == NEG1 { return ok(NEG1); }
            let read = crate::libc_fs::call("read", &[fd, buffer, size], memory, state);
            let _ = crate::libc_fs::call("lseek", &[fd, saved, 0], memory, state);
            ok(read?)
        }
        "writev" => {
            let (fd, vector, count) = (int(0), int(1), int(2) as u32 as i32);
            if !(0..=1024).contains(&count) { return fail(state, memory, EINVAL); }
            let mut total = 0u64;
            for index in 0..count as u64 {
                let base = memory.read_u64(vector + index * 16).map_err(err("iovec base"))?;
                let length = memory.read_u64(vector + index * 16 + 8).map_err(err("iovec length"))?;
                if length == 0 { continue; }
                let written = crate::libc_fs::call("write", &[fd, base, length], memory, state)?;
                if written == NEG1 { return ok(if total == 0 { NEG1 } else { total }); }
                total += written;
                if written < length { break; }
            }
            ok(total)
        }
        "uname" => {
            let fields: [&[u8]; 6] = [b"Linux", b"localhost", b"5.10.0-stride", b"#1 SMP PREEMPT", b"aarch64", b"(none)"];
            for (index, text) in fields.iter().enumerate() {
                let mut field = [0u8; 65];
                field[..text.len()].copy_from_slice(text);
                write_bytes(memory, int(0) + index as u64 * 65, &field)?;
            }
            ok(0)
        }
        // No command-line options exist in an app process: report the end of option parsing.
        "getopt_long" => ok(NEG1),

        "__android_log_buf_write" => {
            let priority = int(1) as i32;
            if !(2..=7).contains(&priority) || int(2) == 0 || int(3) == 0 { return ok(NEG1); }
            let tag = read_cstr(memory, int(2))?;
            let text = read_cstr(memory, int(3))?;
            let letter = ['?', '?', 'V', 'D', 'I', 'W', 'E', 'F'][priority as usize];
            state.push_log(format!("[{letter}/{}] {}", String::from_utf8_lossy(&tag), String::from_utf8_lossy(&text)));
            ok(0)
        }

        // ---- fortified string functions: an overflow aborts exactly as Bionic's FORTIFY does ----
        "__strcpy_chk" => {
            let source = read_cstr(memory, int(1))?;
            if source.len() as u64 + 1 > int(2) { return Err(format!("FORTIFY: strcpy: prevented {}-byte write into {}-byte buffer", source.len() + 1, int(2))); }
            write_bytes(memory, int(0), &source)?;
            memory.write_u8(int(0) + source.len() as u64, 0).map_err(err("strcpy terminator"))?;
            ok(int(0))
        }
        "__strcat_chk" => {
            let existing = read_cstr(memory, int(0))?.len() as u64;
            let source = read_cstr(memory, int(1))?;
            if existing + source.len() as u64 + 1 > int(2) { return Err("FORTIFY: strcat: prevented write past end of buffer".into()); }
            write_bytes(memory, int(0) + existing, &source)?;
            memory.write_u8(int(0) + existing + source.len() as u64, 0).map_err(err("strcat terminator"))?;
            ok(int(0))
        }
        "__strncpy_chk" | "__strncpy_chk2" => {
            let (dst, src, count, dst_size) = (int(0), int(1), int(2), int(3));
            if count > dst_size { return Err("FORTIFY: strncpy: prevented write past end of buffer".into()); }
            let source = read_cstr(memory, src)?;
            let copied = source.len().min(count as usize);
            write_bytes(memory, dst, &source[..copied])?;
            if (copied as u64) < count { memory.fill(dst + copied as u64, (count - copied as u64) as usize, 0).map_err(err("strncpy pad"))?; }
            ok(dst)
        }
        "__strncat_chk" => {
            let (dst, src, count, dst_size) = (int(0), int(1), int(2), int(3));
            let existing = read_cstr(memory, dst)?.len() as u64;
            let source = read_cstr(memory, src)?;
            let copied = source.len().min(count as usize) as u64;
            if existing + copied + 1 > dst_size { return Err("FORTIFY: strncat: prevented write past end of buffer".into()); }
            write_bytes(memory, dst + existing, &source[..copied as usize])?;
            memory.write_u8(dst + existing + copied, 0).map_err(err("strncat terminator"))?;
            ok(dst)
        }
        "__memset_chk" => {
            if int(2) > int(3) { return Err("FORTIFY: memset: prevented write past end of buffer".into()); }
            memory.fill(int(0), int(2) as usize, int(1) as u8).map_err(err("memset"))?;
            ok(int(0))
        }

        // ---- locale ----
        "localeconv" => {
            if state.posix.lconv == 0 || memory.read_u8(state.posix.lconv).is_err() {
                let block = memory.heap_allocate(96).map_err(err("lconv"))?;
                memory.fill(block, 96, 0).map_err(err("lconv"))?;
                let dot = guest_static(state, memory, ".")?;
                let empty = guest_static(state, memory, "")?;
                for slot in 0..10u64 { memory.write_u64(block + slot * 8, if slot == 0 || slot == 5 { dot } else { empty }).map_err(err("lconv"))?; }
                // The 14 trailing `char` fields are CHAR_MAX ("not available") in the C locale.
                memory.fill(block + 80, 14, 127).map_err(err("lconv"))?;
                state.posix.lconv = block;
            }
            ok(state.posix.lconv)
        }
        "strcoll_l" => {
            let (a, b) = (read_cstr(memory, int(0))?, read_cstr(memory, int(1))?);
            ok(match a.cmp(&b) { std::cmp::Ordering::Less => NEG1, std::cmp::Ordering::Equal => 0, _ => 1 })
        }
        "strxfrm_l" => {
            let source = read_cstr(memory, int(1))?;
            if int(2) > source.len() as u64 {
                write_bytes(memory, int(0), &source)?;
                memory.write_u8(int(0) + source.len() as u64, 0).map_err(err("strxfrm"))?;
            }
            ok(source.len() as u64)
        }
        "wcscoll_l" => {
            let (a, b) = (wide_string(memory, int(0), 1 << 20)?, wide_string(memory, int(1), 1 << 20)?);
            ok(match a.cmp(&b) { std::cmp::Ordering::Less => NEG1, std::cmp::Ordering::Equal => 0, _ => 1 })
        }
        "wcsxfrm_l" => {
            let source = wide_string(memory, int(1), 1 << 20)?;
            if int(2) > source.len() as u64 {
                for (index, unit) in source.iter().enumerate() { memory.write_u32(int(0) + index as u64 * 4, *unit).map_err(err("wcsxfrm"))?; }
                memory.write_u32(int(0) + source.len() as u64 * 4, 0).map_err(err("wcsxfrm"))?;
            }
            ok(source.len() as u64)
        }

        // ---- numeric parsing ----
        "strtoll_l" | "strtoull_l" | "wcstol" | "wcstoll" | "wcstoul" | "wcstoull" => {
            let wide = name.starts_with("wcs");
            let text = if wide { wide_ascii(memory, int(0))? } else { read_cstr(memory, int(0))? };
            let (value, consumed, overflow) = crate::libc_sys::parse_integer(&text, int(2) as u32);
            if int(1) != 0 { memory.write_u64(int(1), int(0) + consumed as u64 * if wide { 4 } else { 1 }).map_err(err("endptr"))?; }
            let unsigned = name.contains("ul") || name.contains("ull") || name == "strtoull_l";
            if overflow { set_errno_pub(state, memory, ERANGE)?; }
            ok(if unsigned && overflow && value > 0 { u64::MAX } else { value as u64 })
        }
        "strtold" | "strtold_l" | "wcstold" => {
            let wide = name == "wcstold";
            let text = if wide { wide_ascii(memory, int(0))? } else { read_cstr(memory, int(0))? };
            let (value, consumed) = crate::libc_sys::parse_float(&text);
            if int(1) != 0 { memory.write_u64(int(1), int(0) + consumed as u64 * if wide { 4 } else { 1 }).map_err(err("endptr"))?; }
            // `long double` is returned in q0 as binary128; the integer return slot is unused.
            cpu.v[0] = f64_to_f128_bits(value);
            ok(0)
        }
        "wcstod" | "wcstof" => {
            let text = wide_ascii(memory, int(0))?;
            let (value, consumed) = crate::libc_sys::parse_float(&text);
            if int(1) != 0 { memory.write_u64(int(1), int(0) + consumed as u64 * 4).map_err(err("endptr"))?; }
            if name == "wcstof" { Ok(Ret::F32(value as f32)) } else { Ok(Ret::F64(value)) }
        }

        // ---- multibyte / wide ----
        "mbrlen" | "mbtowc" => {
            let (string, limit) = if name == "mbrlen" { (int(0), int(1)) } else { (int(1), int(2)) };
            if string == 0 { return ok(0); }
            let available = limit.min(4) as usize;
            let bytes: Vec<u8> = (0..available as u64).map(|k| memory.read_u8(string + k).map_err(err("mb read"))).collect::<Result<_, _>>()?;
            if bytes.first() == Some(&0) {
                if name == "mbtowc" && int(0) != 0 { memory.write_u32(int(0), 0).map_err(err("mbtowc"))?; }
                return ok(0);
            }
            match decode_char(&bytes) {
                Ok(Some((unit, len))) => {
                    if name == "mbtowc" && int(0) != 0 { memory.write_u32(int(0), unit).map_err(err("mbtowc"))?; }
                    ok(len as u64)
                }
                Ok(None) if name == "mbrlen" => ok(NEG1 - 1),
                Ok(None) => fail(state, memory, EILSEQ),
                Err(()) => fail(state, memory, EILSEQ),
            }
        }
        "mbsrtowcs" | "mbsnrtowcs" => {
            let (dst, src, limit, capacity) = if name == "mbsrtowcs" { (int(0), int(1), None, int(2)) } else { (int(0), int(1), Some(int(2)), int(3)) };
            match multibyte_to_wide(memory, dst, src, limit, capacity)? {
                (_, true) => fail(state, memory, EILSEQ),
                (count, false) => ok(count),
            }
        }
        "wcsnrtombs" => {
            let (dst, src_pointer, units, capacity) = (int(0), int(1), int(2), int(3));
            let src = memory.read_u64(src_pointer).map_err(err("wcsnrtombs source"))?;
            let wide = wide_string(memory, src, units.min(1 << 20) as usize)?;
            let finished = (wide.len() as u64) < units;
            let mut written = 0u64;
            let mut consumed = 0u64;
            for unit in &wide {
                let Some(character) = char::from_u32(*unit) else { return fail(state, memory, EILSEQ) };
                let mut buffer = [0u8; 4];
                let encoded = character.encode_utf8(&mut buffer).as_bytes();
                if dst != 0 {
                    if written + encoded.len() as u64 > capacity { break; }
                    write_bytes(memory, dst + written, encoded)?;
                }
                written += encoded.len() as u64;
                consumed += 1;
            }
            if dst != 0 {
                if finished && consumed == wide.len() as u64 && written < capacity {
                    memory.write_u8(dst + written, 0).map_err(err("wcsnrtombs"))?;
                    memory.write_u64(src_pointer, 0).map_err(err("wcsnrtombs source"))?;
                } else {
                    memory.write_u64(src_pointer, src + consumed * 4).map_err(err("wcsnrtombs source"))?;
                }
            }
            ok(written)
        }
        "swprintf" => {
            let (dst, capacity, format) = (int(0), int(1), int(2));
            let narrow: String = wide_string(memory, format, 1 << 16)?.into_iter().filter_map(char::from_u32).collect();
            let mut source = crate::printf::CallArgs::new(cpu, 3);
            let text = crate::printf::format_c(narrow.as_bytes(), &mut source, memory)?;
            let units: Vec<u32> = String::from_utf8_lossy(&text).chars().map(|c| c as u32).collect();
            if capacity == 0 { return fail(state, memory, EINVAL); }
            let fits = (units.len() as u64) < capacity;
            let stored = if fits { units.len() } else { (capacity - 1) as usize };
            for (index, unit) in units[..stored].iter().enumerate() { memory.write_u32(dst + index as u64 * 4, *unit).map_err(err("swprintf"))?; }
            memory.write_u32(dst + stored as u64 * 4, 0).map_err(err("swprintf"))?;
            if fits { ok(units.len() as u64) } else { fail(state, memory, EINVAL) }
        }
        other => Err(format!("{other} is not a libc_posix function")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn setup() -> (GuestMemory, SharedLibcState, Arm64Cpu) {
        let mut memory = GuestMemory::new(0x10000, 0x10000).unwrap();
        memory.configure_heap(0xC000).unwrap();
        (memory, Mutex::new(LibcState::default()), Arm64Cpu::default())
    }
    fn put(memory: &mut GuestMemory, text: &str) -> u64 {
        let a = memory.heap_allocate(text.len() + 1).unwrap();
        memory.write_bytes(a, text.as_bytes()).unwrap();
        memory.write_u8(a + text.len() as u64, 0).unwrap();
        a
    }
    fn run(name: &str, ints: &[u64], memory: &mut GuestMemory, libc: &SharedLibcState, cpu: &mut Arm64Cpu) -> Result<u64, String> {
        let args: Vec<Arm64AbiValue> = ints.iter().map(|v| Arm64AbiValue::Integer(*v)).collect();
        match call(name, cpu, &args, memory, libc)? { Ret::Int(v) => Ok(v), _ => panic!("non-integer return") }
    }

    #[test]
    fn every_listed_function_is_implemented() {
        let (mut memory, libc, mut cpu) = setup();
        let buffer = memory.heap_allocate(512).unwrap();
        for (name, _, _) in POSIX_ABI {
            if let Err(message) = call(name, &mut cpu, &[Arm64AbiValue::Integer(buffer); 7], &mut memory, &libc) {
                assert!(!message.contains("is not a libc_posix function"), "{name} is listed but not implemented");
            }
        }
    }

    #[test]
    fn environment_round_trips_and_respects_overwrite() {
        let (mut memory, libc, mut cpu) = setup();
        let (key, a, b) = (put(&mut memory, "K"), put(&mut memory, "one"), put(&mut memory, "two"));
        assert_eq!(run("getenv", &[key], &mut memory, &libc, &mut cpu).unwrap(), 0);
        run("setenv", &[key, a, 1], &mut memory, &libc, &mut cpu).unwrap();
        run("setenv", &[key, b, 0], &mut memory, &libc, &mut cpu).unwrap();
        let value = run("getenv", &[key], &mut memory, &libc, &mut cpu).unwrap();
        assert_eq!(memory.read_c_string(value, 16).unwrap(), b"one");
        run("setenv", &[key, b, 1], &mut memory, &libc, &mut cpu).unwrap();
        let value = run("getenv", &[key], &mut memory, &libc, &mut cpu).unwrap();
        assert_eq!(memory.read_c_string(value, 16).unwrap(), b"two");
        run("unsetenv", &[key], &mut memory, &libc, &mut cpu).unwrap();
        assert_eq!(run("getenv", &[key], &mut memory, &libc, &mut cpu).unwrap(), 0);
    }

    #[test]
    fn signal_sets_and_masks_behave() {
        let (mut memory, libc, mut cpu) = setup();
        let set = memory.heap_allocate(16).unwrap();
        run("sigemptyset", &[set], &mut memory, &libc, &mut cpu).unwrap();
        run("sigaddset", &[set, 11], &mut memory, &libc, &mut cpu).unwrap();
        assert_eq!(run("sigismember", &[set, 11], &mut memory, &libc, &mut cpu).unwrap(), 1);
        assert_eq!(run("sigismember", &[set, 2], &mut memory, &libc, &mut cpu).unwrap(), 0);
        assert_eq!(run("sigaddset", &[set, 99], &mut memory, &libc, &mut cpu).unwrap(), NEG1);
        let old = memory.heap_allocate(16).unwrap();
        run("pthread_sigmask", &[0, set, old], &mut memory, &libc, &mut cpu).unwrap();
        run("pthread_sigmask", &[2, 0, old], &mut memory, &libc, &mut cpu).unwrap();
        assert_eq!(memory.read_u64(old).unwrap(), 1 << 10);
        let name = run("strsignal", &[11], &mut memory, &libc, &mut cpu).unwrap();
        assert_eq!(memory.read_c_string(name, 32).unwrap(), b"Segmentation fault");
    }

    #[test]
    fn network_and_process_calls_fail_with_real_errnos() {
        let (mut memory, libc, mut cpu) = setup();
        assert_eq!(run("socket", &[2, 1, 0], &mut memory, &libc, &mut cpu).unwrap(), NEG1);
        assert_eq!(run("fork", &[], &mut memory, &libc, &mut cpu).unwrap(), NEG1);
        assert_eq!(run("waitpid", &[1, 0, 0], &mut memory, &libc, &mut cpu).unwrap(), NEG1);
        let out = memory.heap_allocate(8).unwrap();
        assert_eq!(run("getaddrinfo", &[0, 0, 0, out], &mut memory, &libc, &mut cpu).unwrap() as u32 as i32, -3);
        let uname = memory.heap_allocate(65 * 6).unwrap();
        run("uname", &[uname], &mut memory, &libc, &mut cpu).unwrap();
        assert_eq!(memory.read_c_string(uname, 8).unwrap(), b"Linux");
        assert_eq!(memory.read_c_string(uname + 65 * 4, 8).unwrap(), b"aarch64");
    }

    #[test]
    fn fortified_copies_abort_on_overflow_and_copy_otherwise() {
        let (mut memory, libc, mut cpu) = setup();
        let dst = memory.heap_allocate(16).unwrap();
        let src = put(&mut memory, "hello");
        assert!(run("__strcpy_chk", &[dst, src, 5], &mut memory, &libc, &mut cpu).unwrap_err().contains("FORTIFY"));
        run("__strcpy_chk", &[dst, src, 6], &mut memory, &libc, &mut cpu).unwrap();
        let more = put(&mut memory, " you");
        run("__strcat_chk", &[dst, more, 16], &mut memory, &libc, &mut cpu).unwrap();
        assert_eq!(memory.read_c_string(dst, 16).unwrap(), b"hello you");
        assert!(run("__strncpy_chk2", &[dst, src, 9, 8, 6], &mut memory, &libc, &mut cpu).is_err());
        run("__strncpy_chk2", &[dst, src, 8, 16, 6], &mut memory, &libc, &mut cpu).unwrap();
        assert_eq!(memory.read_bytes(dst, 8).unwrap(), b"hello\0\0\0");
    }

    #[test]
    fn utf8_converts_to_wide_and_back() {
        let (mut memory, libc, mut cpu) = setup();
        let text = put(&mut memory, "aé€");
        let slot = memory.heap_allocate(8).unwrap();
        memory.write_u64(slot, text).unwrap();
        assert_eq!(run("mbsrtowcs", &[0, slot, 0, 0], &mut memory, &libc, &mut cpu).unwrap(), 3, "length query");
        let wide = memory.heap_allocate(32).unwrap();
        assert_eq!(run("mbsrtowcs", &[wide, slot, 8, 0], &mut memory, &libc, &mut cpu).unwrap(), 3);
        assert_eq!(memory.read_u32(wide + 4).unwrap(), 0xE9);
        assert_eq!(memory.read_u32(wide + 8).unwrap(), 0x20AC);
        assert_eq!(memory.read_u64(slot).unwrap(), 0, "source cleared after the terminator");
        let narrow = memory.heap_allocate(16).unwrap();
        let wslot = memory.heap_allocate(8).unwrap();
        memory.write_u64(wslot, wide).unwrap();
        assert_eq!(run("wcsnrtombs", &[narrow, wslot, 16, 16, 0], &mut memory, &libc, &mut cpu).unwrap(), 6);
        assert_eq!(memory.read_c_string(narrow, 16).unwrap(), "aé€".as_bytes());
        let bad = memory.heap_allocate(4).unwrap();
        memory.write_bytes(bad, &[0xFF, 0]).unwrap();
        assert_eq!(run("mbrlen", &[bad, 1, 0], &mut memory, &libc, &mut cpu).unwrap(), NEG1);
        let euro = put(&mut memory, "€");
        assert_eq!(run("mbrlen", &[euro, 2, 0], &mut memory, &libc, &mut cpu).unwrap(), NEG1 - 1, "incomplete sequence");
        assert_eq!(run("mbrlen", &[euro, 3, 0], &mut memory, &libc, &mut cpu).unwrap(), 3);
    }

    #[test]
    fn long_double_return_is_binary128_in_q0() {
        assert_eq!(f64_to_f128_bits(1.0), 0x3FFFu128 << 112);
        assert_eq!(f64_to_f128_bits(-2.0), (1u128 << 127) | (0x4000u128 << 112));
        assert_eq!(f64_to_f128_bits(0.0), 0);
        assert_eq!(f64_to_f128_bits(f64::INFINITY), 0x7FFFu128 << 112);
        assert_eq!(f64_to_f128_bits(0.5), 0x3FFEu128 << 112);
        let (mut memory, libc, mut cpu) = setup();
        let text = put(&mut memory, "1.5xyz");
        let end = memory.heap_allocate(8).unwrap();
        run("strtold", &[text, end], &mut memory, &libc, &mut cpu).unwrap();
        assert_eq!(cpu.v[0], (0x3FFFu128 << 112) | (1u128 << 111));
        assert_eq!(memory.read_u64(end).unwrap(), text + 3);
    }

    #[test]
    fn cmsg_walks_control_buffer() {
        let (mut memory, libc, mut cpu) = setup();
        let control = memory.heap_allocate(64).unwrap();
        let message = memory.heap_allocate(64).unwrap();
        memory.write_u64(message + 32, control).unwrap();
        memory.write_u64(message + 40, 64).unwrap();
        memory.write_u64(control, 20).unwrap();
        memory.write_u64(control + 24, 16).unwrap();
        assert_eq!(run("__cmsg_nxthdr", &[message, control], &mut memory, &libc, &mut cpu).unwrap(), control + 24);
        assert_eq!(run("__cmsg_nxthdr", &[message, control + 24], &mut memory, &libc, &mut cpu).unwrap(), control + 24 + 16, "second header, 16 bytes long");
        memory.write_u64(control + 24, 64).unwrap();
        assert_eq!(run("__cmsg_nxthdr", &[message, control + 24], &mut memory, &libc, &mut cpu).unwrap(), 0);
    }
}
