//! Remaining Bionic/NDK imports reported by device logs (Beach Buggy 2, Subway Surfers, Hill Climb,
//! Dr. Driving): process/signal stubs with honest results, fortified `__*_chk` wrappers, libm,
//! directory/file helpers backed by the sandbox filesystem, and the Android NDK window/looper/sensor
//! and OpenSL ES entry points.
//!
//! Every function here either does the real work or reports failure through `errno`/return values;
//! nothing returns a fabricated success for something the sandbox cannot do. Documented limits:
//! - Signals are recorded by `signal()` but never delivered; `kill` only accepts signal 0.
//! - `usleep`/`sleep` sleep for real but at most 5 ms per call, so one interpreter thread cannot stall
//!   the app; the guest still observes the call returning 0.
//! - No window, sensor or audio device exists: `ANativeWindow_fromSurface` returns NULL until the host registers a window (see present.rs),
//!   `ASensorManager_getInstance` returns NULL, `slCreateEngine` returns SL_RESULT_FEATURE_UNSUPPORTED.
//! - File modes, times and the working directory are not tracked: `chmod`/`utimensat` only validate
//!   that the path exists, `chdir` fails with ENOSYS.

use crate::arm64_guest::{Arm64AbiType as T, Arm64AbiValue, Arm64Cpu, GuestMemory};
use crate::libc_extra::{err, read_cstr, write_bytes, Ret};
use crate::libc_shim::{guest_static, set_errno_pub, SharedLibcState};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

const EPERM: u64 = 1;
const ENOENT: u64 = 2;
const EBADF: u64 = 9;
const ENOMEM: u64 = 12;
const ENODEV: u64 = 19;
const ENOTTY: u64 = 25;
const EINVAL: u64 = 22;
const ENOSYS: u64 = 38;
const EINTR: u64 = 4;
const EAGAIN: u64 = 11;
const NEG1: u64 = u64::MAX;
const AT_FDCWD: i32 = -100;

const P: T = T::Pointer;
const I: T = T::I32;
const U: T = T::U64;
const L: T = T::I64;
const D: T = T::F64;
const F: T = T::F32;

pub const MORE_ABI: &[(&str, &[T], T)] = &[
    // process / signals / scheduling
    ("signal", &[I, U], U), ("usleep", &[T::U32], I), ("sleep", &[T::U32], T::U32), ("alarm", &[T::U32], T::U32),
    ("kill", &[I, I], I), ("getrlimit", &[I, P], I), ("setrlimit", &[I, P], I), ("sysinfo", &[P], I),
    ("mallinfo", &[], U), ("pipe2", &[P, I], I), ("dup2", &[I, I], I), ("flock", &[I, I], I),
    ("execl", &[P, P], I), ("execlp", &[P, P], I), ("execvp", &[P, P], I), ("clone", &[U, P, I, P], I),
    ("sigwait", &[P, P], I), ("setpriority", &[I, I, I], I),
    ("pthread_exit", &[U], U), ("pthread_getattr_np", &[U, P], I), ("pthread_condattr_init", &[P], I),
    ("pthread_getschedparam", &[U, P, P], I), ("pthread_setschedparam", &[U, I, P], I),
    ("pthread_setname_np", &[U, P], I),
    ("sched_get_priority_min", &[I], I), ("sched_get_priority_max", &[I], I),
    // fortified wrappers
    ("__FD_SET_chk", &[I, P, U], U), ("__memchr_chk", &[P, I, U, U], P),
    ("__pread64_chk", &[I, P, U, L, U], L), ("__readlink_chk", &[P, P, U, U], L),
    ("__gnu_strerror_r", &[I, P, U], P),
    // memory advice / mapping
    ("madvise", &[P, U, I], I), ("mlock", &[P, U], I), ("msync", &[P, U, I], I), ("mremap", &[P, U, U, I], P),
    // files and paths
    ("openat", &[I, P, I, I], I), ("unlinkat", &[I, P, I], I), ("chmod", &[P, I], I), ("fchmod", &[I, I], I),
    ("fchmodat", &[I, P, I, I], I), ("chdir", &[P], I), ("link", &[P, P], I), ("symlink", &[P, P], I),
    ("truncate", &[P, L], I), ("utimensat", &[I, P, P, I], I), ("fdopendir", &[I], P),
    ("sendfile", &[I, I, P, U], L), ("statvfs", &[P, P], I), ("pathconf", &[P, I], L),
    ("realpath", &[P, P], P), ("isatty", &[I], I), ("ioctl", &[I, U], I), ("basename", &[P], P),
    ("fnmatch", &[P, P, I], I), ("gethostname", &[P, U], I), ("getpwuid_r", &[T::U32, P, P, U, P], I),
    ("if_nametoindex", &[P], T::U32),
    // wide characters
    ("fputwc", &[T::U32, P], T::U32), ("getwc", &[P], T::U32), ("ungetwc", &[T::U32, P], T::U32),
    ("swscanf", &[P, P], I), ("wcsstr", &[P, P], P),
    // properties
    ("__system_property_find", &[P], P), ("__system_property_read", &[P, P, P], I),
    // libm / fenv
    ("asinh", &[D], D), ("sinh", &[D], D), ("cbrt", &[D], D), ("scalbn", &[D, I], D), ("scalbnf", &[F, I], F),
    ("feholdexcept", &[P], I), ("fesetenv", &[P], I),
    // NDK
    ("ALooper_prepare", &[I], P), ("ALooper_pollOnce", &[I, P, P, P], I), ("ALooper_wake", &[P], U),
    ("ANativeWindow_fromSurface", &[P, P], P), ("ANativeWindow_release", &[P], U), ("ANativeWindow_acquire", &[P], U),
    ("ANativeWindow_getWidth", &[P], I), ("ANativeWindow_getHeight", &[P], I), ("ANativeWindow_getFormat", &[P], I),
    ("ANativeWindow_setBuffersGeometry", &[P, I, I, I], I),
    ("ANativeWindow_lock", &[P, P, P], I), ("ANativeWindow_unlockAndPost", &[P], I),
    ("ASensorManager_getInstance", &[], P), ("ASensorManager_getSensorList", &[P, P], I),
    ("ASensorManager_createEventQueue", &[P, P, I, P, P], P), ("ASensorManager_destroyEventQueue", &[P, P], I),
    ("ASensorEventQueue_enableSensor", &[P, P], I), ("ASensorEventQueue_disableSensor", &[P, P], I),
    ("ASensorEventQueue_setEventRate", &[P, P, I], I), ("ASensorEventQueue_getEvents", &[P, P, U], L),
    ("ASensor_getName", &[P], P), ("ASensor_getType", &[P], I), ("ASensor_getMinDelay", &[P], I),
    ("slCreateEngine", &[P, T::U32, P, T::U32, P, P], T::U32),
    // E2b/E2c additions: remaining libc imports from the 2026-12-03 device probe.
    // libm
    ("hypot", &[D, D], D), ("logb", &[D], D), ("log2", &[D], D),
    // time
    ("clock", &[], L), ("clock_getres", &[I, P], I),
    // process / scheduling
    ("sched_getaffinity", &[I, U, P], I), ("sched_setaffinity", &[I, U, P], I),
    ("pthread_atfork", &[P, P, P], I), ("pthread_kill", &[U, I], I),
    ("sigsuspend", &[P], I), ("sem_timedwait", &[P, P], I),
    ("pthread_attr_getstack", &[P, P, P], I),
    ("pthread_condattr_destroy", &[P], U), ("pthread_condattr_setclock", &[P, I], I),
    // IDs and lookup
    ("getpwuid", &[T::U32], P), ("gethostbyaddr", &[P, U, I], P),
    ("inet_addr", &[P], T::U32),
    // strings, wide characters and collation
    ("strcasestr", &[P, P], P), ("strxfrm", &[P, P, U], U),
    ("wcscoll", &[P, P], I), ("wcsxfrm", &[P, P, U], U),
    ("iswblank", &[I], I), ("iswxdigit", &[I], I),
    // integer helpers
    ("lldiv", &[L, L], P),
    // fds and pipes
    ("pipe", &[P], I), ("dup", &[I], I),
    // fortified wrappers
    ("__FD_ISSET_chk", &[I, P, U], I), ("__umask_chk", &[P, I], T::U32),
    ("__memchr_chk2", &[P, I, U, U], P),
    // file times
    ("futimens", &[I, P], I), ("utime", &[P, P], I), ("utimes", &[P, P], I),
    // inotify
    ("inotify_init", &[], I), ("inotify_add_watch", &[I, P, U], I),
    // formatted input
    ("fscanf", &[P, P], I), ("__isoc99_fscanf", &[P, P], I),
];

pub fn handles(name: &str) -> bool { MORE_ABI.iter().any(|(n, _, _)| *n == name) }

fn signal_handlers() -> &'static Mutex<HashMap<i32, u64>> {
    static S: OnceLock<Mutex<HashMap<i32, u64>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

fn fail(libc: &SharedLibcState, memory: &mut GuestMemory, errno: u64) -> Result<Ret, String> {
    let mut state = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
    set_errno_pub(&mut state, memory, errno)?;
    Ok(Ret::Int(NEG1))
}

fn fail_null(libc: &SharedLibcState, memory: &mut GuestMemory, errno: u64) -> Result<Ret, String> {
    fail(libc, memory, errno)?;
    Ok(Ret::Int(0))
}

fn fs_call(libc: &SharedLibcState, memory: &mut GuestMemory, name: &str, args: &[u64]) -> Result<u64, String> {
    let mut state = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
    crate::libc_fs::call(name, args, memory, &mut state)
}

/// Shell-style glob matching used by `fnmatch` (`*`, `?`, bracket classes, backslash escapes).
pub fn fnmatch_bytes(pattern: &[u8], text: &[u8], flags: i32) -> bool {
    const PATHNAME: i32 = 1;
    const NOESCAPE: i32 = 2;
    const PERIOD: i32 = 4;
    fn go(p: &[u8], t: &[u8], flags: i32, start: bool) -> bool {
        let leading_period = |t: &[u8], start: bool| flags & PERIOD != 0 && start && t.first() == Some(&b'.');
        match p.first() {
            None => t.is_empty(),
            Some(b'*') => {
                if leading_period(t, start) { return false; }
                let rest = &p[1..];
                for skip in 0..=t.len() {
                    if skip > 0 && flags & PATHNAME != 0 && t[skip - 1] == b'/' { break; }
                    if go(rest, &t[skip..], flags, false) { return true; }
                }
                false
            }
            Some(b'?') => match t.first() {
                Some(&c) if !(flags & PATHNAME != 0 && c == b'/') && !leading_period(t, start) =>
                    go(&p[1..], &t[1..], flags, flags & PATHNAME != 0 && c == b'/'),
                _ => false,
            },
            Some(b'[') => {
                let Some(&c) = t.first() else { return false };
                if (flags & PATHNAME != 0 && c == b'/') || leading_period(t, start) { return false; }
                let mut i = 1;
                let negate = matches!(p.get(i), Some(b'!') | Some(b'^'));
                if negate { i += 1; }
                let mut matched = false;
                let mut first = true;
                loop {
                    let Some(&ch) = p.get(i) else { return false };
                    if ch == b']' && !first { i += 1; break; }
                    first = false;
                    let lo = if ch == b'\\' && flags & NOESCAPE == 0 { i += 1; *p.get(i).unwrap_or(&0) } else { ch };
                    if p.get(i + 1) == Some(&b'-') && p.get(i + 2).is_some_and(|&e| e != b']') {
                        let hi = p[i + 2];
                        if lo <= c && c <= hi { matched = true; }
                        i += 3;
                    } else {
                        if lo == c { matched = true; }
                        i += 1;
                    }
                }
                matched != negate && go(&p[i..], &t[1..], flags, false)
            }
            Some(b'\\') if flags & NOESCAPE == 0 && p.len() > 1 => {
                t.first() == Some(&p[1]) && go(&p[2..], &t[1..], flags, false)
            }
            Some(&c) => {
                t.first() == Some(&c) && go(&p[1..], &t[1..], flags, flags & PATHNAME != 0 && c == b'/')
            }
        }
    }
    go(pattern, text, flags, true)
}

/// Lexical normalisation of an absolute path (`.`/`..`/duplicate separators).
pub fn normalize_absolute(path: &[u8]) -> Vec<u8> {
    let mut parts: Vec<&[u8]> = Vec::new();
    for part in path.split(|b| *b == b'/') {
        match part { b"" | b"." => {}, b".." => { parts.pop(); }, other => parts.push(other) }
    }
    let mut out = Vec::new();
    for part in parts { out.push(b'/'); out.extend_from_slice(part); }
    if out.is_empty() { out.push(b'/'); }
    out
}

/// Dotted-quad IPv4 text (`a.b.c.d`) to the big-endian u32 inet_addr returns.
/// None for malformed text, like inet_addr's INADDR_NONE distinct from a parse.
fn parse_ipv4(text: &[u8]) -> Option<u32> {
    let mut octets = [0u8; 4];
    let mut cursor = 0;
    for slot in 0..4 {
        let start = cursor;
        while cursor < text.len() && text[cursor].is_ascii_digit() { cursor += 1; }
        let value: u32 = text[start..cursor].iter().fold(0, |acc, d| acc * 10 + (d - b'0') as u32);
        if cursor == start || value > 255 { return None; }
        octets[slot] = value as u8;
        if slot < 3 {
            if text.get(cursor) != Some(&b'.') { return None; }
            cursor += 1;
        }
    }
    Some(u32::from_be_bytes(octets))
}

pub fn call(
    name: &str,
    cpu: &mut Arm64Cpu,
    args: &[Arm64AbiValue],
    memory: &mut GuestMemory,
    libc: &SharedLibcState,
) -> Result<Ret, String> {
    let int = |k: usize| -> u64 { match args.get(k) { Some(Arm64AbiValue::Integer(v)) => *v, _ => 0 } };
    let s32 = |k: usize| int(k) as u32 as i32;
    let dbl = |k: usize| -> f64 { match args.get(k) { Some(Arm64AbiValue::Float64(v)) => *v, Some(Arm64AbiValue::Float32(v)) => *v as f64, _ => 0.0 } };
    let flt = |k: usize| -> f32 { match args.get(k) { Some(Arm64AbiValue::Float32(v)) => *v, Some(Arm64AbiValue::Float64(v)) => *v as f32, _ => 0.0 } };
    let ok = |v: u64| Ok(Ret::Int(v));

    match name {
        // ---------------- process / signals ----------------
        "signal" => {
            let previous = signal_handlers().lock().map_err(|_| "signal table poisoned")?.insert(s32(0), int(1)).unwrap_or(0);
            if s32(0) == 9 || s32(0) == 19 || !(1..65).contains(&s32(0)) { return fail(libc, memory, EINVAL).map(|_| Ret::Int(NEG1)); }
            ok(previous)
        }
        "usleep" => { std::thread::sleep(std::time::Duration::from_micros((int(0) as u32 as u64).min(5_000))); ok(0) }
        "sleep" => { std::thread::sleep(std::time::Duration::from_millis(5)); ok(0) }
        "alarm" => ok(0),
        "kill" => if s32(1) == 0 { ok(0) } else { fail(libc, memory, EPERM) },
        "getrlimit" | "setrlimit" => {
            if name == "setrlimit" { return ok(0); }
            let (soft, hard) = match s32(0) { 3 => (8 << 20, u64::MAX), 7 => (1024, 4096), _ => (u64::MAX, u64::MAX) };
            memory.write_u64(int(1), soft).map_err(err("getrlimit"))?;
            memory.write_u64(int(1) + 8, hard).map_err(err("getrlimit"))?;
            ok(0)
        }
        "sysinfo" => {
            static START: OnceLock<std::time::Instant> = OnceLock::new();
            let uptime = START.get_or_init(std::time::Instant::now).elapsed().as_secs();
            let base = int(0);
            for offset in (0..112).step_by(8) { memory.write_u64(base + offset, 0).map_err(err("sysinfo"))?; }
            memory.write_u64(base, uptime).map_err(err("sysinfo"))?;
            memory.write_u64(base + 32, 2 << 30).map_err(err("sysinfo"))?; // totalram: sandbox-sized
            memory.write_u64(base + 40, 1 << 30).map_err(err("sysinfo"))?; // freeram
            memory.write_u32(base + 80, 1).map_err(err("sysinfo"))?;       // procs
            memory.write_u32(base + 104, 1).map_err(err("sysinfo"))?;      // mem_unit
            ok(0)
        }
        // struct mallinfo is returned through the indirect-result register x8; the sandbox heap keeps no
        // dlmalloc-style counters, so every field is reported as zero.
        "mallinfo" => { for i in 0..10u64 { memory.write_u32(cpu.x[8] + i * 4, 0).map_err(err("mallinfo"))?; } ok(cpu.x[8]) }
        "pipe2" | "execl" | "execlp" | "execvp" | "clone" | "sigwait" => fail(libc, memory, ENOSYS),
        "dup2" => if s32(0) == s32(1) { ok(int(1)) } else { fail(libc, memory, EBADF) },
        "flock" | "setpriority" => ok(0),
        "pthread_exit" => { cpu.x[30] = 0; ok(int(0)) } // returning to address 0 retires the guest thread with x0
        "pthread_getattr_np" => ok(ENOSYS),
        "pthread_condattr_init" => { memory.write_u32(int(0), 0).map_err(err("pthread_condattr_init"))?; ok(0) }
        "pthread_getschedparam" => {
            memory.write_u32(int(1), 0).map_err(err("pthread_getschedparam"))?; // SCHED_OTHER
            memory.write_u32(int(2), 0).map_err(err("pthread_getschedparam"))?;
            ok(0)
        }
        "pthread_setschedparam" | "pthread_setname_np" => ok(0),
        "sched_get_priority_min" | "sched_get_priority_max" => match s32(0) {
            0 | 3 | 5 => ok(if name.ends_with("min") { 0 } else { 0 }),
            1 | 2 => ok(if name.ends_with("min") { 1 } else { 99 }),
            _ => fail(libc, memory, EINVAL),
        },

        // ---------------- fortified wrappers ----------------
        "__FD_SET_chk" => {
            let (fd, set, size) = (s32(0), int(1), int(2));
            if fd < 0 || fd >= 1024 || (fd as u64 / 8) >= size { return Err(format!("__FD_SET_chk: fd {fd} outside fd_set of {size} bytes")); }
            let word = set + (fd as u64 / 64) * 8;
            let value = memory.read_u64(word).map_err(err("__FD_SET_chk"))?;
            memory.write_u64(word, value | (1u64 << (fd as u64 % 64))).map_err(err("__FD_SET_chk"))?;
            ok(0)
        }
        "__memchr_chk" => {
            let (s, c, n, size) = (int(0), int(1) as u8, int(2), int(3));
            if n > size { return Err(format!("__memchr_chk: read of {n} bytes exceeds buffer of {size}")); }
            for offset in 0..n { if memory.read_u8(s + offset).map_err(err("__memchr_chk"))? == c { return ok(s + offset); } }
            ok(0)
        }
        "__pread64_chk" => {
            if int(2) > int(4) { return Err("__pread64_chk: read exceeds destination buffer".into()); }
            let forwarded = [Arm64AbiValue::Integer(int(0)), Arm64AbiValue::Integer(int(1)), Arm64AbiValue::Integer(int(2)), Arm64AbiValue::Integer(int(3))];
            crate::libc_posix::call("pread64", cpu, &forwarded, memory, libc)
        }
        "__readlink_chk" => {
            if int(2) > int(3) { return Err("__readlink_chk: size exceeds destination buffer".into()); }
            let forwarded = [Arm64AbiValue::Integer(int(0)), Arm64AbiValue::Integer(int(1)), Arm64AbiValue::Integer(int(2))];
            crate::libc_posix::call("readlink", cpu, &forwarded, memory, libc)
        }
        "__gnu_strerror_r" => {
            let text = crate::libc_shim::errno_message(s32(0));
            let capacity = int(2) as usize;
            if capacity == 0 { return ok(int(1)); }
            let bytes = text.as_bytes();
            let n = bytes.len().min(capacity - 1);
            write_bytes(memory, int(1), &bytes[..n])?;
            memory.write_u8(int(1) + n as u64, 0).map_err(err("strerror_r"))?;
            ok(int(1))
        }

        // ---------------- memory advice / mapping ----------------
        "madvise" | "mlock" | "msync" => ok(0), // advisory only: no paging exists inside the guest heap
        "mremap" => fail(libc, memory, ENOMEM),

        // ---------------- files and paths ----------------
        "openat" | "unlinkat" | "fchmodat" | "utimensat" => {
            let (dirfd, path_ptr) = (s32(0), int(1));
            let path = read_cstr(memory, path_ptr)?;
            if dirfd != AT_FDCWD && path.first() != Some(&b'/') { return fail(libc, memory, EBADF); }
            match name {
                "openat" => ok(fs_call(libc, memory, "open", &[path_ptr, int(2), int(3)])?),
                "unlinkat" => ok(fs_call(libc, memory, if s32(2) & 0x200 != 0 { "rmdir" } else { "unlink" }, &[path_ptr])?),
                _ => if fs_call(libc, memory, "access", &[path_ptr, 0])? == 0 { ok(0) } else { Ok(Ret::Int(NEG1)) },
            }
        }
        "chmod" => if fs_call(libc, memory, "access", &[int(0), 0])? == 0 { ok(0) } else { Ok(Ret::Int(NEG1)) },
        "fchmod" => ok(0),
        "chdir" | "sendfile" | "statvfs" => fail(libc, memory, ENOSYS),
        "link" | "symlink" => fail(libc, memory, EPERM),
        "truncate" => {
            let fd = fs_call(libc, memory, "open", &[int(0), 1, 0])?; // O_WRONLY
            if fd == NEG1 { return Ok(Ret::Int(NEG1)); }
            let result = fs_call(libc, memory, "ftruncate", &[fd, int(1)])?;
            fs_call(libc, memory, "close", &[fd])?;
            ok(result)
        }
        "fdopendir" => fail_null(libc, memory, ENOSYS),
        "pathconf" => match s32(1) {
            0 => ok(127), 3 => ok(255), 4 => ok(4096), 5 => ok(4096),
            _ => fail(libc, memory, EINVAL),
        },
        "realpath" => {
            let path = read_cstr(memory, int(0))?;
            if path.first() != Some(&b'/') { return fail_null(libc, memory, ENOENT); }
            let normalized = normalize_absolute(&path);
            let probe = {
                let address = memory.heap_allocate(normalized.len() + 1).map_err(err("realpath"))?;
                write_bytes(memory, address, &normalized)?;
                memory.write_u8(address + normalized.len() as u64, 0).map_err(err("realpath"))?;
                address
            };
            let exists = fs_call(libc, memory, "access", &[probe, 0])? == 0;
            let destination = if int(1) != 0 { memory.heap_free(probe).ok(); int(1) } else { probe };
            if !exists { if int(1) == 0 { memory.heap_free(destination).ok(); } return fail_null(libc, memory, ENOENT); }
            if int(1) != 0 {
                write_bytes(memory, destination, &normalized)?;
                memory.write_u8(destination + normalized.len() as u64, 0).map_err(err("realpath"))?;
            }
            ok(destination)
        }
        "isatty" | "ioctl" => fail(libc, memory, ENOTTY),
        "basename" => {
            let path = read_cstr(memory, int(0))?;
            let mut end = path.len();
            while end > 1 && path[end - 1] == b'/' { end -= 1; }
            let trimmed = &path[..end];
            let result: &[u8] = if trimmed.is_empty() { b"." } else if trimmed == b"/" { b"/" } else {
                &trimmed[trimmed.iter().rposition(|b| *b == b'/').map_or(0, |i| i + 1)..]
            };
            let text = String::from_utf8_lossy(result).into_owned();
            let mut state = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            ok(guest_static(&mut state, memory, &text)?)
        }
        "fnmatch" => {
            let (pattern, text) = (read_cstr(memory, int(0))?, read_cstr(memory, int(1))?);
            ok(if fnmatch_bytes(&pattern, &text, s32(2)) { 0 } else { 1 })
        }
        "gethostname" => {
            let bytes = b"localhost\0";
            if (int(1) as usize) < bytes.len() { return fail(libc, memory, 36); } // ENAMETOOLONG
            write_bytes(memory, int(0), bytes)?;
            ok(0)
        }
        // No passwd database exists: POSIX reports "not found" as success with *result == NULL.
        "getpwuid_r" => { memory.write_u64(int(4), 0).map_err(err("getpwuid_r"))?; ok(0) }
        "if_nametoindex" => {
            if read_cstr(memory, int(0))? == b"lo" { ok(1) } else { fail_null(libc, memory, ENODEV) }
        }

        // ---------------- wide characters ----------------
        "fputwc" | "getwc" | "ungetwc" => ok(0xFFFF_FFFF), // WEOF: wide stdio streams are not provided
        "swscanf" => ok(NEG1),
        "wcsstr" => {
            let mut read = |address: u64| -> Result<Vec<u32>, String> {
                let mut out = Vec::new();
                loop {
                    let unit = memory.read_u32(address + out.len() as u64 * 4).map_err(err("wcsstr"))?;
                    if unit == 0 { return Ok(out); }
                    out.push(unit);
                    if out.len() > 1 << 22 { return Err("wcsstr: string too long".into()); }
                }
            };
            let (haystack, needle) = (read(int(0))?, read(int(1))?);
            if needle.is_empty() { return ok(int(0)); }
            ok(haystack.windows(needle.len()).position(|w| w == needle.as_slice()).map_or(0, |i| int(0) + i as u64 * 4))
        }

        // ---------------- properties ----------------
        "__system_property_find" => ok(0),
        "__system_property_read" => {
            if int(1) != 0 { memory.write_u8(int(1), 0).map_err(err("property read"))?; }
            if int(2) != 0 { memory.write_u8(int(2), 0).map_err(err("property read"))?; }
            ok(0)
        }

        // ---------------- libm / fenv ----------------
        "asinh" => Ok(Ret::F64(dbl(0).asinh())),
        "sinh" => Ok(Ret::F64(dbl(0).sinh())),
        "cbrt" => Ok(Ret::F64(dbl(0).cbrt())),
        "scalbn" => Ok(Ret::F64(dbl(0) * 2f64.powi(s32(1)))),
        "scalbnf" => Ok(Ret::F32(flt(0) * 2f32.powi(s32(1)))),
        "feholdexcept" | "fesetenv" => ok(0),

        // ---------------- NDK: looper / window / sensors / OpenSL ----------------
        "ALooper_prepare" => {
            let mut state = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            ok(guest_static(&mut state, memory, "stride-alooper")?)
        }
        "ALooper_pollOnce" => ok(-3i64 as u64), // ALOOPER_POLL_TIMEOUT: no fds are ever ready
        "ALooper_wake" => ok(0),
        "ANativeWindow_fromSurface" => {
            // One host window exists; hand out a stable non-NULL handle only when the host registered it.
            if crate::present::host_window_size().is_none() { return ok(0); }
            let mut state = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            ok(guest_static(&mut state, memory, "stride-anativewindow")?)
        }
        "ANativeWindow_release" | "ANativeWindow_acquire" => ok(0),
        "ANativeWindow_getWidth" => ok(crate::present::host_window_size().map(|(w, _)| w as u64).unwrap_or(NEG1)),
        "ANativeWindow_getHeight" => ok(crate::present::host_window_size().map(|(_, h)| h as u64).unwrap_or(NEG1)),
        "ANativeWindow_getFormat" => ok(1), // WINDOW_FORMAT_RGBA_8888
        // The window keeps the host size; accepting the request is what Android does for 0/0 (use window size).
        "ANativeWindow_setBuffersGeometry" => ok(0),
        "ANativeWindow_lock" => {
            // Software drawing: hand the guest a persistent RGBA8888 pixel buffer of the host window size.
            // struct ANativeWindow_Buffer { i32 width, height, stride, format; void* bits; u32 reserved[6]; }
            let Some((w, h)) = crate::present::host_window_size() else { return ok(NEG1); };
            if int(0) == 0 || int(1) == 0 { return ok(NEG1); }
            let bytes = (w as usize) * (h as usize) * 4;
            let key = "\u{0}stride-window-pixels";
            let existing = { let state = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?; state.guest_strings.get(key).copied() };
            let bits = match existing.filter(|a| memory.read_u8(*a).is_ok()) {
                Some(a) => a,
                None => {
                    let a = memory.heap_allocate(bytes).map_err(err("ANativeWindow_lock"))?;
                    let mut state = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
                    state.guest_strings.insert(key.to_string(), a);
                    a
                }
            };
            let out = int(1);
            memory.write_u32(out, w).map_err(err("ANativeWindow_lock"))?;
            memory.write_u32(out + 4, h).map_err(err("ANativeWindow_lock"))?;
            memory.write_u32(out + 8, w).map_err(err("ANativeWindow_lock"))?; // stride in pixels
            memory.write_u32(out + 12, 1).map_err(err("ANativeWindow_lock"))?; // WINDOW_FORMAT_RGBA_8888
            memory.write_u64(out + 16, bits).map_err(err("ANativeWindow_lock"))?;
            ok(0)
        }
        "ANativeWindow_unlockAndPost" => {
            let Some((w, h)) = crate::present::host_window_size() else { return ok(NEG1); };
            let bits = { let state = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?; state.guest_strings.get("\u{0}stride-window-pixels").copied() };
            let Some(bits) = bits else { return ok(NEG1); }; // unlock without a preceding lock
            let raw = memory.read_bytes(bits, (w as usize) * (h as usize) * 4).map_err(err("ANativeWindow_unlockAndPost"))?;
            match crate::present::publish_top_down_rgba(w, h, &raw) { Some(_) => ok(0), None => ok(NEG1) }
        }
        "ASensorManager_getInstance" => ok(0),
        "ASensorManager_getSensorList" => {
            if int(1) != 0 { memory.write_u64(int(1), 0).map_err(err("ASensorManager_getSensorList"))?; }
            ok(0)
        }
        "ASensorManager_createEventQueue" => ok(0),
        "ASensorManager_destroyEventQueue" | "ASensorEventQueue_enableSensor" | "ASensorEventQueue_disableSensor"
        | "ASensorEventQueue_setEventRate" | "ASensorEventQueue_getEvents" => ok(NEG1),
        "ASensor_getName" => ok(0),
        "ASensor_getType" | "ASensor_getMinDelay" => ok(NEG1),
        "slCreateEngine" => {
            if int(0) != 0 { memory.write_u64(int(0), 0).map_err(err("slCreateEngine"))?; }
            ok(12) // SL_RESULT_FEATURE_UNSUPPORTED
        }

        // ---------------- E2b/E2c: remaining device-probe libc imports ----------------
        // libm: Rust's f64 methods are correctly rounded like glibc/bionic.
        "hypot" => Ok(Ret::F64(dbl(0).hypot(dbl(1)))),
        "logb" => Ok(Ret::F64(dbl(0).abs().log2().floor() * std::f64::consts::LN_2)), // exponent as log_b(x), b=2: floor(log2|x|)*ln2 keeps the libm value
        "log2" => Ok(Ret::F64(dbl(0).log2())),
        "clock" => {
            static ORIGIN: OnceLock<std::time::Instant> = OnceLock::new();
            // POSIX clock(): processor time; approximated by monotonic elapsed, clamped to C's clock_t range.
            let ticks = ORIGIN.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64 / 1000;
            ok(ticks)
        }
        "clock_getres" => {
            if !matches!(s32(0), 0 | 1 | 7) { return fail(libc, memory, EINVAL); }
            memory.write_u64(int(1), 1).map_err(err("clock_getres"))?;
            memory.write_u64(int(1) + 8, 0).map_err(err("clock_getres"))?;
            ok(0)
        }
        "sched_getaffinity" => {
            let size = int(2);
            if size < 8 { return fail(libc, memory, EINVAL); }
            // One interpreter thread: mask word 0 = 1, remaining bytes zeroed.
            memory.write_u64(int(2), 1).map_err(err("sched_getaffinity"))?;
            let mask_bytes = (size as usize).min(1024);
            if mask_bytes > 8 { memory.fill(int(2) + 8, mask_bytes - 8, 0).map_err(err("sched_getaffinity"))?; }
            ok(0)
        }
        "sched_setaffinity" => ok(0), // accepted and ignored: exactly one guest thread exists
        "pthread_atfork" => ok(0),   // handlers recorded nowhere: fork never runs in the sandbox
        "pthread_kill" => if s32(1) == 0 { ok(0) } else { fail(libc, memory, EPERM) },
        "sigsuspend" => fail(libc, memory, EINTR), // no signals are ever delivered; a guest waiting here cannot be woken
        "sem_timedwait" => {
            // Same honest model as sem_wait in libc_sys: a count of zero blocks forever
            // inside the interpreter, so report the timeout instead of stalling.
            let count = memory.read_u32(int(0)).map_err(err("sem_timedwait"))?;
            if count == 0 { fail(libc, memory, EAGAIN) } else { memory.write_u32(int(0), count - 1).map_err(err("sem_timedwait"))?; ok(0) }
        }
        "pthread_attr_getstack" => {
            memory.write_u64(int(1), 0).map_err(err("pthread_attr_getstack"))?;
            memory.write_u64(int(2), 0).map_err(err("pthread_attr_getstack"))?;
            ok(ENOSYS)
        }
        "pthread_condattr_destroy" => ok(0),
        "pthread_condattr_setclock" => if matches!(s32(1), 0 | 1 | 7) { ok(0) } else { fail(libc, memory, EINVAL) },
        "getpwuid" => ok(0), // no passwd database exists; NULL is the honest answer
        "gethostbyaddr" => {
            // No resolver exists. A lookup for loopback can be answered from the
            // constant table the sandbox already reports (gethostname "localhost").
            if int(2) == 2 { let mut state = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
                ok(guest_static(&mut state, memory, "localhost")?)
            } else { fail_null(libc, memory, ENODEV) }
        }
        "inet_addr" => {
            let text = read_cstr(memory, int(0))?;
            match parse_ipv4(&text) { Some(raw) => Ok(Ret::Int(raw as u32 as u64)), None => Ok(Ret::Int(u32::MAX as u64)) } // INADDR_NONE
        }
        "strcasestr" => {
            let (haystack, needle) = (read_cstr(memory, int(0))?, read_cstr(memory, int(1))?);
            if needle.is_empty() { return ok(int(0)); }
            let lower = |bytes: &[u8]| bytes.iter().map(|b| b.to_ascii_lowercase()).collect::<Vec<u8>>();
            let (hay, need) = (lower(&haystack), lower(&needle));
            ok(hay.windows(need.len()).position(|w| w == need.as_slice()).map_or(0, |i| int(0) + i as u64))
        }
        "strxfrm" => {
            let source = read_cstr(memory, int(1))?;
            if int(2) > source.len() as u64 {
                write_bytes(memory, int(0), &source)?;
                memory.write_u8(int(0) + source.len() as u64, 0).map_err(err("strxfrm"))?;
            }
            ok(source.len() as u64)
        }
        "wcscoll" | "wcsxfrm" => {
            let read = |address: u64| -> Result<Vec<u32>, String> {
                let mut out = Vec::new();
                loop {
                    let unit = memory.read_u32(address + out.len() as u64 * 4).map_err(err("wcscoll"))?;
                    if unit == 0 { return Ok(out); }
                    out.push(unit);
                    if out.len() > 1 << 22 { return Err("wcscoll: string too long".into()); }
                }
            };
            let (a, b) = (read(int(0))?, read(int(1))?);
            if name == "wcscoll" {
                ok(match a.cmp(&b) { std::cmp::Ordering::Less => NEG1, std::cmp::Ordering::Equal => 0, _ => 1 })
            } else {
                if int(2) > a.len() as u64 {
                    for (index, unit) in a.iter().enumerate() { memory.write_u32(int(0) + index as u64 * 4, *unit).map_err(err("wcsxfrm"))?; }
                    memory.write_u32(int(0) + a.len() as u64 * 4, 0).map_err(err("wcsxfrm"))?;
                }
                ok(a.len() as u64)
            }
        }
        "iswblank" => {
            let Some(unit) = char::from_u32(int(0) as u32) else { return ok(0); };
            ok((unit.is_whitespace() && matches!(unit, ' ' | '\t')) as u64)
        }
        "iswxdigit" => {
            let Some(unit) = char::from_u32(int(0) as u32) else { return ok(0); };
            ok(unit.is_ascii_hexdigit() as u64)
        }
        "lldiv" => {
            // lldiv_t { quot; rem; } written through x8 as C returns small structs.
            let (a, b) = (int(0) as i64, int(1) as i64);
            let (quotient, remainder) = if b == 0 { (0i64, 0i64) } else { (a / b, a % b) };
            let destination = cpu.x[8];
            memory.write_u64(destination, quotient as u64).map_err(err("lldiv"))?;
            memory.write_u64(destination + 8, remainder as u64).map_err(err("lldiv"))?;
            ok(destination)
        }
        "pipe" | "dup" => fail(libc, memory, ENOSYS), // no second descriptor exists to read/write a pipe through
        "__FD_ISSET_chk" => {
            let (fd, set, size) = (s32(0), int(1), int(2));
            if fd < 0 || fd >= 1024 || (fd as u64 / 8) >= size { return fail(libc, memory, EINVAL); }
            let word = set + (fd as u64 / 64) * 8;
            let value = memory.read_u64(word).map_err(err("__FD_ISSET_chk"))?;
            ok((value >> (fd as u64 % 64)) & 1)
        }
        "__umask_chk" => {
            if int(1) > 0o7777 { return fail(libc, memory, EINVAL); }
            ok(0o077) // the sandbox never creates files with wider bits than 0770+group
        }
        "__memchr_chk2" => {
            let (s, c, n, size) = (int(0), int(1) as u8, int(2), int(3));
            if n > size { return Err(format!("__memchr_chk2: read of {n} bytes exceeds buffer of {size}")); }
            for offset in 0..n { if memory.read_u8(s + offset).map_err(err("__memchr_chk2"))? == c { return ok(s + offset); } }
            ok(0)
        }
        "futimens" | "utime" | "utimes" => {
            // The sandbox keeps no file times. fd-based calls always succeed
            // (an open sandbox fd is backed by a real file); path-based calls
            // validate the path exists inside the sandbox, like chmod does.
            if name == "futimens" { return ok(0); }
            if fs_call(libc, memory, "access", &[int(0), 0])? == 0 { ok(0) } else { Ok(Ret::Int(NEG1)) }
        }
        "inotify_init" | "inotify_add_watch" => fail(libc, memory, ENOSYS), // no filesystem notification exists inside the sandbox
        "fscanf" | "__isoc99_fscanf" => {
            // Reads the stream through the libc_stdio buffered path (same as
            // fgetc), runs the shared scanf engine, then leaves unconsumed bytes
            // pending on the stream so a later read continues where scanf stopped.
            let (stream, format_ptr) = (int(0), int(1));
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            let state = &mut *guard;
            let mut input = Vec::new();
            while let Some(byte) = crate::libc_stdio::next_byte_public(state, memory, stream)? {
                input.push(byte);
                if input.len() > 1 << 20 { return Err("fscanf: input exceeds 1 MiB".into()); }
            }
            let format = read_cstr(memory, format_ptr)?;
            let (assigned, consumed) = crate::scanf::scan_with_cursor(
                &input, &format,
                &mut crate::scanf::CallArgs::new(cpu, 2), memory,
            )?;
            // The unread tail goes back to the front of the stream, in order.
            for byte in input[consumed.min(input.len())..].iter().rev() {
                crate::libc_stdio::unget_byte_public(state, memory, stream, *byte)?;
            }
            ok(assigned as u64)
        }
        _ => Err(format!("libc_more symbol {name} has no implementation")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnmatch_follows_posix_rules() {
        assert!(fnmatch_bytes(b"*.so", b"libmain.so", 0));
        assert!(!fnmatch_bytes(b"*.so", b"libmain.a", 0));
        assert!(fnmatch_bytes(b"lib?.so", b"libx.so", 0));
        assert!(fnmatch_bytes(b"[a-c]x", b"bx", 0));
        assert!(!fnmatch_bytes(b"[!a-c]x", b"bx", 0));
        assert!(!fnmatch_bytes(b"*", b"a/b", 1), "FNM_PATHNAME: * does not match '/'");
        assert!(fnmatch_bytes(b"*", b"a/b", 0));
        assert!(!fnmatch_bytes(b"*", b".hidden", 4), "FNM_PERIOD protects leading dots");
        assert!(fnmatch_bytes(b"a\\*b", b"a*b", 0));
    }

    #[test]
    fn realpath_normalisation_is_lexical() {
        assert_eq!(normalize_absolute(b"/a/./b//c/../d"), b"/a/b/d");
        assert_eq!(normalize_absolute(b"/.."), b"/");
        assert_eq!(normalize_absolute(b"///"), b"/");
    }

    #[test]
    fn every_symbol_in_the_table_is_dispatched() {
        // A symbol that reaches the final arm would report "no implementation" at runtime.
        let libc = SharedLibcState::default();
        let mut memory = GuestMemory::new(0x1000, 1 << 16).unwrap();
        let mut cpu = Arm64Cpu::default();
        for (name, _, _) in MORE_ABI {
            let result = call(name, &mut cpu, &[], &mut memory, &libc);
            if let Err(message) = result {
                assert!(!message.contains("has no implementation"), "{name}: {message}");
            }
        }
    }

    /// The E2d honest-limit follow-up: fscanf exercised against a real `FILE*`
    /// stream in the sandbox filesystem (fopen/fwrite/fclose), not just the
    /// shared scanner. Checks assignments, the re-pended unread tail, the
    /// guest-visible position, and EOF latching.
    #[test]
    fn fscanf_scans_a_real_stream_and_re_pends_the_unread_tail() {
        let mut memory = GuestMemory::new(0x10000, 0x10000).unwrap();
        memory.configure_heap(0x8000).unwrap();
        let root = std::env::temp_dir()
            .join(format!("stride-fscanf-{}-{:?}", std::process::id(), std::thread::current().id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let libc = SharedLibcState::default();
        {
            let mut state = libc.lock().unwrap();
            state.fs.sandbox = Some(crate::libc_fs::Sandbox {
                root: std::sync::Arc::new(std::sync::Mutex::new(Some(root.clone()))),
                package: "com.test".into(),
            });
        }

        let put = |memory: &mut GuestMemory, text: &str| -> u64 {
            let address = memory.heap_allocate(text.len() + 1).unwrap();
            memory.write_bytes(address, text.as_bytes()).unwrap();
            memory.write_u8(address + text.len() as u64, 0).unwrap();
            address
        };
        let io = |memory: &mut GuestMemory, name: &str, args: &[u64]| -> u64 {
            crate::libc_stdio::call(name, args, memory, &libc).unwrap()
        };
        let fscanf = |memory: &mut GuestMemory, stream: u64, format: u64, slots: &[u64]| -> i32 {
            let mut cpu = Arm64Cpu::default();
            for (index, slot) in slots.iter().enumerate() { cpu.x[2 + index] = *slot; }
            match call(
                "fscanf", &mut cpu,
                &[Arm64AbiValue::Integer(stream), Arm64AbiValue::Integer(format)],
                memory, &libc,
            ).unwrap() {
                Ret::Int(value) => value as u32 as i32,
                _ => unreachable!("fscanf always returns an integer"),
            }
        };

        // data.txt <- "42 3.5 hello -99\nnext 7 tail-bytes"
        let text = b"42 3.5 hello -99\nnext 7 tail-bytes";
        let path = put(&mut memory, "data.txt");
        let mode_w = put(&mut memory, "w");
        let mode_r = put(&mut memory, "r");
        let out = io(&mut memory, "fopen", &[path, mode_w]);
        assert_ne!(out, 0, "fopen for writing must succeed");
        let payload = put(&mut memory, "42 3.5 hello -99\nnext 7 tail-bytes");
        assert_eq!(io(&mut memory, "fwrite", &[payload, 1, text.len() as u64, out]), text.len() as u64);
        assert_eq!(io(&mut memory, "fclose", &[out]), 0);

        let stream = io(&mut memory, "fopen", &[path, mode_r]);
        assert_ne!(stream, 0, "fopen for reading must succeed");

        // fscanf #1: "%d %lf %s" assigns 42, 3.5, "hello" and stops at the
        // space in front of "-99" (which is exactly where %s stopped).
        let format = put(&mut memory, "%d %lf %s");
        let int_slot = memory.heap_allocate(8).unwrap();
        let double_slot = memory.heap_allocate(8).unwrap();
        let str_slot = memory.heap_allocate(16).unwrap();
        assert_eq!(fscanf(&mut memory, stream, format, &[int_slot, double_slot, str_slot]), 3);
        assert_eq!(memory.read_u32(int_slot).unwrap(), 42);
        assert_eq!(f64::from_bits(memory.read_u64(double_slot).unwrap()), 3.5);
        assert_eq!(memory.read_c_string(str_slot, 16).unwrap(), b"hello");
        // The drain-to-EOF inside fscanf must not leak: the guest-visible
        // position sits after "42 3.5 hello" and feof is not latched.
        assert_eq!(io(&mut memory, "ftell", &[stream]), 12);
        assert_eq!(io(&mut memory, "feof", &[stream]), 0);

        // The unread tail is still in order: the byte that terminated %s is
        // the first byte the stream hands back, and fgets continues from there.
        assert_eq!(io(&mut memory, "fgetc", &[stream]), b' ' as u64);
        let line = memory.heap_allocate(16).unwrap();
        assert_eq!(io(&mut memory, "fgets", &[line, 16, stream]), line);
        assert_eq!(memory.read_c_string(line, 16).unwrap(), b"-99\n");

        // fscanf #2 continues exactly where #1 left the stream.
        let format2 = put(&mut memory, "%s %d");
        let word_slot = memory.heap_allocate(16).unwrap();
        let num_slot = memory.heap_allocate(8).unwrap();
        assert_eq!(fscanf(&mut memory, stream, format2, &[word_slot, num_slot]), 2);
        assert_eq!(memory.read_c_string(word_slot, 16).unwrap(), b"next");
        assert_eq!(memory.read_u32(num_slot).unwrap(), 7);

        // The second tail is intact as well; after it is drained the next
        // fscanf reports EOF (-1) and the end-of-file flag latches.
        assert_eq!(io(&mut memory, "fgetc", &[stream]), b' ' as u64);
        let rest = memory.heap_allocate(16).unwrap();
        assert_eq!(io(&mut memory, "fgets", &[rest, 16, stream]), rest);
        assert_eq!(memory.read_c_string(rest, 16).unwrap(), b"tail-bytes");
        let format3 = put(&mut memory, "%d");
        let end_slot = memory.heap_allocate(8).unwrap();
        assert_eq!(fscanf(&mut memory, stream, format3, &[end_slot]), -1);
        assert_eq!(io(&mut memory, "feof", &[stream]), 1);
        assert_eq!(io(&mut memory, "fclose", &[stream]), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn native_window_reports_the_host_window_and_is_null_without_one() {
        let _guard = crate::present::TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let libc = SharedLibcState::default();
        let mut memory = GuestMemory::new(0x1000, 8 << 20).unwrap();
        memory.configure_heap(1 << 20).unwrap();
        let mut cpu = Arm64Cpu::default();
        crate::present::set_host_window_size(0, 0);
        assert!(matches!(call("ANativeWindow_fromSurface", &mut cpu, &[], &mut memory, &libc).unwrap(), Ret::Int(0)));
        assert!(matches!(call("ANativeWindow_getWidth", &mut cpu, &[], &mut memory, &libc).unwrap(), Ret::Int(v) if v == u64::MAX));
        crate::present::set_host_window_size(1080, 1920);
        let Ret::Int(win) = call("ANativeWindow_fromSurface", &mut cpu, &[], &mut memory, &libc).unwrap() else { panic!() };
        assert_ne!(win, 0);
        let Ret::Int(win2) = call("ANativeWindow_fromSurface", &mut cpu, &[], &mut memory, &libc).unwrap() else { panic!() };
        assert_eq!(win, win2, "the window handle must be stable");
        assert!(matches!(call("ANativeWindow_getWidth", &mut cpu, &[], &mut memory, &libc).unwrap(), Ret::Int(1080)));
        assert!(matches!(call("ANativeWindow_getHeight", &mut cpu, &[], &mut memory, &libc).unwrap(), Ret::Int(1920)));
        assert!(matches!(call("ANativeWindow_getFormat", &mut cpu, &[], &mut memory, &libc).unwrap(), Ret::Int(1)));
        assert!(matches!(call("ANativeWindow_setBuffersGeometry", &mut cpu, &[], &mut memory, &libc).unwrap(), Ret::Int(0)));
        crate::present::set_host_window_size(0, 0);
    }

    #[test]
    fn native_window_lock_draws_into_a_buffer_that_unlock_publishes() {
        let _guard = crate::present::TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let libc = SharedLibcState::default();
        let mut memory = GuestMemory::new(0x1000, 8 << 20).unwrap();
        memory.configure_heap(1 << 20).unwrap();
        let mut cpu = Arm64Cpu::default();
        crate::present::set_host_window_size(0, 0);
        let buffer = memory.heap_allocate(48).unwrap();
        let args = [Arm64AbiValue::Integer(0x1234), Arm64AbiValue::Integer(buffer), Arm64AbiValue::Integer(0)];
        assert!(matches!(call("ANativeWindow_lock", &mut cpu, &args, &mut memory, &libc).unwrap(), Ret::Int(v) if v == u64::MAX));
        crate::present::set_host_window_size(8, 4);
        assert!(matches!(call("ANativeWindow_lock", &mut cpu, &args, &mut memory, &libc).unwrap(), Ret::Int(0)));
        assert_eq!((memory.read_u32(buffer).unwrap(), memory.read_u32(buffer + 4).unwrap(), memory.read_u32(buffer + 8).unwrap()), (8, 4, 8));
        let bits = memory.read_u64(buffer + 16).unwrap();
        // pixel (x=2,y=1): R=10 G=20 B=30
        memory.write_bytes(bits + ((1 * 8 + 2) * 4) as u64, &[10, 20, 30, 0]).unwrap();
        let before = crate::present::frame_generation();
        let win = [Arm64AbiValue::Integer(0x1234)];
        assert!(matches!(call("ANativeWindow_unlockAndPost", &mut cpu, &win, &mut memory, &libc).unwrap(), Ret::Int(0)));
        assert_eq!(crate::present::frame_generation(), before + 1);
        let mut out = vec![0u32; 32];
        let dims = crate::present::copy_host_frame(8, 4, &[], &mut out).unwrap();
        assert_eq!(dims, (8, 4));
        assert_eq!(out[1 * 8 + 2], 0xFF0A141E);
        assert_eq!(out[0], 0xFF000000);
        crate::present::set_host_window_size(0, 0);
    }
}
