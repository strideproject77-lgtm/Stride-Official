//! Process, threading and number-parsing libc symbols that real Android native libraries import
//! (`pthread_*`, `sem_*`, `abort`, `getpid`, `strtol`, `strtod`, `nanosleep`, `dlopen`...).
//!
//! Semantics are real for what the sandbox can honour, and documented where it cannot:
//! - Guest code runs on one interpreter thread, so mutexes/rwlocks never block. Their state word in
//!   guest memory is still maintained so `trylock` and recursion behave sensibly.
//! - `pthread_cond_wait` returns 0 (a spurious wakeup, which POSIX allows); `timedwait` returns
//!   `ETIMEDOUT`, because nothing else can signal the condition.
//! - `sem_wait` on a zero semaphore returns -1/`EINTR` instead of blocking forever.
//! - `abort`, `exit` and `raise` stop the guest with an error; they never pretend to return.
//! - `dlopen` resolves any library the runtime already linked (Unity's NativeLoader dlopens
//!   libunity.so/libil2cpp.so a second time from Java); unknown names fail with `dlerror`.
//!   `dlsym` resolves against that same module set; `dladdr` finds nothing and `dl_iterate_phdr`
//!   visits no objects, so unwinders see no frame tables.
//! - `getenv` reads the process environment kept by `libc_posix` (empty until the guest sets variables).

use crate::arm64_guest::{Arm64AbiType as T, Arm64AbiValue, Arm64Cpu, GuestMemory};
use crate::libc_extra::{err, read_cstr, write_bytes, Ret};
use crate::libc_shim::{set_errno_pub, SharedLibcState};
use std::collections::HashMap;
use std::sync::Arc;

const EBUSY: u64 = 16;
const EAGAIN: u64 = 11;
const EINTR: u64 = 4;
const EINVAL: u64 = 22;
const ERANGE: u64 = 34;
const ETIMEDOUT: u64 = 110;
const NEG1: u64 = u64::MAX;

/// One loaded native library visible to guest `dlopen`/`dlsym`.
/// The handle is the module's guest image base: stable, unique, never null.
#[derive(Debug, Clone)]
pub struct DlModule {
    pub handle: u64,
    /// Exported dynamic symbols: name -> guest address (shared with the process exports).
    pub exports: Arc<HashMap<String, u64>>,
}

/// Per-process state for these symbols.
#[derive(Debug, Default)]
pub struct SysState {
    /// Thread-local-storage slots for the single guest thread; `None` marks a deleted key.
    tls: Vec<Option<u64>>,
    /// Guest-heap `dlerror` string and whether an error is pending.
    dl_error: u64,
    dl_error_pending: bool,
    /// Libraries addressable through guest `dlopen`, keyed by soname ("libunity.so").
    pub dl_modules: HashMap<String, DlModule>,
}

const P: T = T::Pointer;
const I: T = T::I32;
const U: T = T::U64;
const L: T = T::I64;
const D: T = T::F64;
const F: T = T::F32;

pub const SYS_ABI: &[(&str, &[T], T)] = &[
    ("abort", &[], U), ("exit", &[I], U), ("_exit", &[I], U), ("raise", &[I], I),
    ("getpid", &[], I), ("gettid", &[], I), ("getppid", &[], I),
    ("getuid", &[], I), ("geteuid", &[], I), ("getgid", &[], I), ("getegid", &[], I),
    ("pthread_self", &[], U),
    ("atoi", &[P], I), ("strtol", &[P, P, I], L), ("strtod", &[P, P], D), ("strtof", &[P, P], F),
    ("atof", &[P], D), ("nanosleep", &[P, P], I),
    ("pthread_mutex_init", &[P, P], I), ("pthread_mutex_destroy", &[P], I),
    ("pthread_mutex_lock", &[P], I), ("pthread_mutex_trylock", &[P], I), ("pthread_mutex_unlock", &[P], I),
    ("pthread_cond_init", &[P, P], I), ("pthread_cond_destroy", &[P], I),
    ("pthread_cond_signal", &[P], I), ("pthread_cond_broadcast", &[P], I),
    ("pthread_cond_wait", &[P, P], I), ("pthread_cond_timedwait", &[P, P, P], I),
    ("pthread_rwlock_init", &[P, P], I), ("pthread_rwlock_destroy", &[P], I),
    ("pthread_rwlock_rdlock", &[P], I), ("pthread_rwlock_wrlock", &[P], I),
    ("pthread_rwlock_tryrdlock", &[P], I), ("pthread_rwlock_trywrlock", &[P], I),
    ("pthread_rwlock_unlock", &[P], I),
    ("pthread_key_create", &[P, P], I), ("pthread_key_delete", &[I], I),
    ("pthread_getspecific", &[I], P), ("pthread_setspecific", &[I, P], I),
    ("sem_init", &[P, I, I], I), ("sem_destroy", &[P], I), ("sem_post", &[P], I),
    ("sem_wait", &[P], I), ("sem_trywait", &[P], I), ("sem_getvalue", &[P, P], I),
    ("dlopen", &[P, I], P), ("dlsym", &[P, P], P), ("dlclose", &[P], I), ("dlerror", &[], P),
    ("dladdr", &[P, P], I), ("dl_iterate_phdr", &[P, P], I), ("__register_atfork", &[P, P, P, P], I),
];

pub fn handles(name: &str) -> bool {
    SYS_ABI.iter().any(|(candidate, _, _)| *candidate == name)
}

/// Longest integer prefix (strtol rules) → (value clamped to i64, bytes consumed, overflowed).
pub(crate) fn parse_integer(text: &[u8], base: u32) -> (i64, usize, bool) {
    let mut i = 0;
    while i < text.len() && (text[i] == b' ' || (9..=13).contains(&text[i])) { i += 1; }
    let negative = match text.get(i) { Some(b'-') => { i += 1; true } Some(b'+') => { i += 1; false } _ => false };
    let mut base = base;
    let has_hex_prefix = text.get(i) == Some(&b'0') && matches!(text.get(i + 1), Some(b'x') | Some(b'X'))
        && text.get(i + 2).is_some_and(|c| c.is_ascii_hexdigit());
    if (base == 0 || base == 16) && has_hex_prefix { i += 2; base = 16; }
    else if base == 0 { base = if text.get(i) == Some(&b'0') { 8 } else { 10 }; }
    if !(2..=36).contains(&base) { return (0, 0, false); }
    let start = i;
    let mut value: i128 = 0;
    let mut overflow = false;
    while let Some(digit) = text.get(i).and_then(|c| (*c as char).to_digit(36)) {
        if digit >= base { break; }
        if !overflow {
            value = value * base as i128 + digit as i128;
            if value > (i64::MAX as i128) + 1 { overflow = true; }
        }
        i += 1;
    }
    if i == start { return (0, 0, false); }
    let signed = if negative { -value } else { value };
    if overflow || signed > i64::MAX as i128 { return (i64::MAX, i, true); }
    if signed < i64::MIN as i128 { return (i64::MIN, i, true); }
    (signed as i64, i, false)
}

/// Longest decimal floating-point prefix (strtod rules, plus inf/nan) → (value, bytes consumed).
pub(crate) fn parse_float(text: &[u8]) -> (f64, usize) {
    let mut i = 0;
    while i < text.len() && (text[i] == b' ' || (9..=13).contains(&text[i])) { i += 1; }
    let begin = i;
    if matches!(text.get(i), Some(b'-') | Some(b'+')) { i += 1; }
    let rest: String = text[i..].iter().take(8).map(|c| c.to_ascii_lowercase() as char).collect();
    let negative = text.get(begin) == Some(&b'-');
    if rest.starts_with("infinity") { return (if negative { f64::NEG_INFINITY } else { f64::INFINITY }, i + 8); }
    if rest.starts_with("inf") { return (if negative { f64::NEG_INFINITY } else { f64::INFINITY }, i + 3); }
    if rest.starts_with("nan") { return (f64::NAN, i + 3); }
    let digits_start = i;
    while text.get(i).is_some_and(u8::is_ascii_digit) { i += 1; }
    let mut mantissa_digits = i - digits_start;
    if text.get(i) == Some(&b'.') {
        let fraction_start = i + 1;
        let mut j = fraction_start;
        while text.get(j).is_some_and(u8::is_ascii_digit) { j += 1; }
        mantissa_digits += j - fraction_start;
        if mantissa_digits > 0 { i = j; }
    }
    if mantissa_digits == 0 { return (0.0, 0); }
    if matches!(text.get(i), Some(b'e') | Some(b'E')) {
        let mut j = i + 1;
        if matches!(text.get(j), Some(b'-') | Some(b'+')) { j += 1; }
        let exponent_start = j;
        while text.get(j).is_some_and(u8::is_ascii_digit) { j += 1; }
        if j > exponent_start { i = j; }
    }
    let literal = std::str::from_utf8(&text[begin..i]).unwrap_or("0");
    (literal.parse::<f64>().unwrap_or(0.0), i)
}

fn set_errno(libc: &SharedLibcState, memory: &mut GuestMemory, value: u64) -> Result<(), String> {
    let mut state = libc.lock().map_err(|_| "libc lock poisoned")?;
    set_errno_pub(&mut state, memory, value)
}

fn failure(libc: &SharedLibcState, memory: &mut GuestMemory, errno: u64) -> Result<Ret, String> {
    set_errno(libc, memory, errno)?;
    Ok(Ret::Int(NEG1))
}

pub fn call(
    name: &str,
    cpu: &mut Arm64Cpu,
    args: &[Arm64AbiValue],
    memory: &mut GuestMemory,
    libc: &SharedLibcState,
) -> Result<Ret, String> {
    let _ = &cpu;
    let int = |k: usize| -> u64 { match args.get(k) { Some(Arm64AbiValue::Integer(v)) => *v, _ => 0 } };
    let ok = |v: u64| Ok(Ret::Int(v));
    // The mutex/cond/rwlock/semaphore state word is the first 32-bit field of the guest object.
    let word = |memory: &GuestMemory, address: u64| memory.read_u32(address).map_err(err("sync object read"));

    match name {
        "abort" | "exit" | "_exit" => {
            let context = libc.lock().map(|s| {
                let recent: Vec<String> = s.recent_abi.iter().cloned().collect();
                let log: Vec<String> = s.log_lines.iter().rev().take(3).cloned().collect::<Vec<_>>().into_iter().rev().collect();
                format!(" | abort_message={:?} | recent_calls=[{}] | log_tail={:?}", s.abort_message, recent.join(","), log)
            }).unwrap_or_default();
            if name == "abort" { Err(format!("guest called abort(){}", context)) }
            else { Err(format!("guest called {}({}){}", name, int(0) as u32 as i32, context)) }
        }
        "raise" => Err(format!("guest raised signal {}", int(0) as u32 as i32)),
        "getpid" | "gettid" => ok(std::process::id() as u64),
        "getppid" => ok(1),
        "getuid" | "geteuid" | "getgid" | "getegid" => ok(10_000),
        "pthread_self" => ok(1),

        "atoi" => {
            let text = read_cstr(memory, int(0))?;
            ok(parse_integer(&text, 10).0 as i32 as i64 as u64)
        }
        "strtol" => {
            let text = read_cstr(memory, int(0))?;
            let (value, consumed, overflow) = parse_integer(&text, int(2) as u32);
            if int(1) != 0 { memory.write_u64(int(1), int(0) + consumed as u64).map_err(err("strtol endptr"))?; }
            if overflow { set_errno(libc, memory, ERANGE)?; }
            ok(value as u64)
        }
        "strtod" | "strtof" | "atof" => {
            let text = read_cstr(memory, int(0))?;
            let (value, consumed) = parse_float(&text);
            if name != "atof" && int(1) != 0 {
                memory.write_u64(int(1), int(0) + consumed as u64).map_err(err("strtod endptr"))?;
            }
            if value.is_infinite() && !text.iter().any(|c| matches!(c, b'i' | b'I')) { set_errno(libc, memory, ERANGE)?; }
            Ok(if name == "strtof" { Ret::F32(value as f32) } else { Ret::F64(value) })
        }
        "nanosleep" => {
            let seconds = memory.read_u64(int(0)).map_err(err("nanosleep"))?;
            let nanos = memory.read_u64(int(0) + 8).map_err(err("nanosleep"))?;
            if nanos >= 1_000_000_000 { return failure(libc, memory, EINVAL); }
            // Bounded so a runaway guest loop cannot hang the host thread for long.
            let requested = std::time::Duration::new(seconds.min(5), nanos as u32);
            std::thread::sleep(requested);
            if int(1) != 0 { memory.write_u64(int(1), 0).map_err(err("nanosleep rem"))?; memory.write_u64(int(1) + 8, 0).map_err(err("nanosleep rem"))?; }
            ok(0)
        }

        // ---- mutex: state word = lock depth ----
        "pthread_mutex_init" | "pthread_cond_init" | "pthread_rwlock_init" => {
            for offset in 0..8u64 { memory.write_u32(int(0) + offset * 4, 0).map_err(err("sync init"))?; }
            ok(0)
        }
        "pthread_mutex_destroy" | "pthread_cond_destroy" | "pthread_rwlock_destroy"
        | "pthread_cond_signal" | "pthread_cond_broadcast" => ok(0),
        "pthread_mutex_lock" | "pthread_rwlock_rdlock" | "pthread_rwlock_wrlock" => {
            let depth = word(memory, int(0))?;
            memory.write_u32(int(0), depth.saturating_add(1)).map_err(err("lock"))?;
            ok(0)
        }
        "pthread_mutex_trylock" | "pthread_rwlock_trywrlock" => {
            if word(memory, int(0))? != 0 { return ok(EBUSY); }
            memory.write_u32(int(0), 1).map_err(err("trylock"))?;
            ok(0)
        }
        "pthread_rwlock_tryrdlock" => {
            let depth = word(memory, int(0))?;
            memory.write_u32(int(0), depth.saturating_add(1)).map_err(err("tryrdlock"))?;
            ok(0)
        }
        "pthread_mutex_unlock" | "pthread_rwlock_unlock" => {
            let depth = word(memory, int(0))?;
            memory.write_u32(int(0), depth.saturating_sub(1)).map_err(err("unlock"))?;
            ok(0)
        }
        "pthread_cond_wait" => ok(0),
        "pthread_cond_timedwait" => ok(ETIMEDOUT),

        // ---- thread-local storage ----
        "pthread_key_create" => {
            let mut state = libc.lock().map_err(|_| "libc lock poisoned")?;
            let slot = match state.sys.tls.iter().position(Option::is_none) {
                Some(index) => { state.sys.tls[index] = Some(0); index }
                None => { state.sys.tls.push(Some(0)); state.sys.tls.len() - 1 }
            };
            drop(state);
            memory.write_u32(int(0), slot as u32).map_err(err("pthread_key_create"))?;
            ok(0)
        }
        "pthread_key_delete" => {
            let mut state = libc.lock().map_err(|_| "libc lock poisoned")?;
            match state.sys.tls.get_mut(int(0) as u32 as usize) {
                Some(slot @ Some(_)) => { *slot = None; ok(0) }
                _ => ok(EINVAL),
            }
        }
        "pthread_getspecific" => {
            let state = libc.lock().map_err(|_| "libc lock poisoned")?;
            ok(state.sys.tls.get(int(0) as u32 as usize).copied().flatten().unwrap_or(0))
        }
        "pthread_setspecific" => {
            let mut state = libc.lock().map_err(|_| "libc lock poisoned")?;
            match state.sys.tls.get_mut(int(0) as u32 as usize) {
                Some(slot @ Some(_)) => { *slot = Some(int(1)); ok(0) }
                _ => ok(EINVAL),
            }
        }

        // ---- semaphores: state word = count ----
        "sem_init" => { memory.write_u32(int(0), int(2) as u32).map_err(err("sem_init"))?; ok(0) }
        "sem_destroy" => ok(0),
        "sem_post" => {
            let count = word(memory, int(0))?;
            memory.write_u32(int(0), count.saturating_add(1)).map_err(err("sem_post"))?;
            ok(0)
        }
        "sem_wait" | "sem_trywait" => {
            let count = word(memory, int(0))?;
            if count == 0 { return failure(libc, memory, if name == "sem_wait" { EINTR } else { EAGAIN }); }
            memory.write_u32(int(0), count - 1).map_err(err("sem_wait"))?;
            ok(0)
        }
        "sem_getvalue" => {
            let count = word(memory, int(0))?;
            memory.write_u32(int(1), count).map_err(err("sem_getvalue"))?;
            ok(0)
        }

        // ---- dynamic loading ----
        "dlopen" => {
            let requested = if int(0) == 0 { "<main program>".to_owned() }
                else { String::from_utf8_lossy(&read_cstr(memory, int(0))?).into_owned() };
            // Android resolves dlopen by the final path component first; loaders
            // built for it (Unity's NativeLoader) pass both full data paths and
            // bare sonames for the same already-linked library.
            let basename = requested.rsplit('/').next().unwrap_or(&requested).to_owned();
            let mut state = libc.lock().map_err(|_| "libc lock poisoned")?;
            let resolved = state.sys.dl_modules.get(&basename).cloned()
                .or_else(|| {
                    let alt = format!("lib{basename}.so");
                    state.sys.dl_modules.get(&alt).cloned()
                });
            match resolved {
                Some(module) => {
                    // Android keeps one link-map per library; a second dlopen of an
                    // already-loaded soname returns the same handle without re-running
                    // initializers.
                    state.sys.dl_error_pending = false;
                    drop(state);
                    ok(module.handle)
                }
                None => {
                    let message = format!(
                        "dlopen failed: library \"{requested}\" is not available in the Stride sandbox\0"
                    );
                    let existing = state.sys.dl_error;
                    drop(state);
                    let address = if existing != 0 { existing } else {
                        memory.heap_allocate(512).map_err(err("dlerror buffer"))?
                    };
                    write_bytes(memory, address, &message.as_bytes()[..message.len().min(511)])?;
                    let mut state = libc.lock().map_err(|_| "libc lock poisoned")?;
                    state.sys.dl_error = address;
                    state.sys.dl_error_pending = true;
                    ok(0)
                }
            }
        }
        "dlerror" => {
            let mut state = libc.lock().map_err(|_| "libc lock poisoned")?;
            if state.sys.dl_error_pending { state.sys.dl_error_pending = false; ok(state.sys.dl_error) } else { ok(0) }
        }
        "dlsym" => {
            let handle = int(0);
            if int(1) == 0 { return ok(0); }
            let symbol = String::from_utf8_lossy(&read_cstr(memory, int(1))?).into_owned();
            let state = libc.lock().map_err(|_| "libc lock poisoned")?;
            // RTLD_DEFAULT (null handle) searches every loaded module, first match wins.
            let found = if handle == 0 {
                state.sys.dl_modules.values()
                    .find_map(|module| module.exports.get(&symbol).copied())
            } else {
                state.sys.dl_modules.values()
                    .find(|module| module.handle == handle)
                    .and_then(|module| module.exports.get(&symbol).copied())
            };
            if let Some(address) = found {
                if std::env::var_os("STRIDE_TRACE_NATIVE").is_some() {
                    eprintln!("NATIVE dlsym({symbol}) -> {address:#x}");
                }
                ok(address)
            } else {
                ok(0)
            }
        }
        "dladdr" => ok(0),
        "dlclose" => ok(0),
        "dl_iterate_phdr" => ok(0),
        "__register_atfork" => ok(0),
        other => Err(format!("{other} is not a libc_sys function")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn setup() -> (GuestMemory, SharedLibcState, Arm64Cpu) {
        let mut memory = GuestMemory::new(0x10000, 0x10000).unwrap();
        memory.configure_heap(0x8000).unwrap();
        (memory, Mutex::new(Default::default()), Arm64Cpu::default())
    }
    fn ints(values: &[u64]) -> Vec<Arm64AbiValue> { values.iter().map(|v| Arm64AbiValue::Integer(*v)).collect() }
    fn put(memory: &mut GuestMemory, text: &str) -> u64 {
        let a = memory.heap_allocate(text.len() + 1).unwrap();
        write_bytes(memory, a, text.as_bytes()).unwrap();
        a
    }
    fn int(r: Result<Ret, String>) -> u64 { match r.unwrap() { Ret::Int(v) => v, _ => panic!("not int") } }

    #[test]
    fn every_listed_function_is_handled() {
        let (mut memory, state, mut cpu) = setup();
        for (name, _, _) in SYS_ABI {
            if matches!(*name, "abort" | "exit" | "_exit" | "raise") { assert!(call(name, &mut cpu, &ints(&[0]), &mut memory, &state).is_err()); }
            else if let Err(message) = call(name, &mut cpu, &ints(&[0, 0, 0, 0]), &mut memory, &state) {
                assert!(!message.contains("is not a libc_sys function"), "{name} is listed but not implemented");
            }
        }
    }

    #[test]
    fn strtol_parses_bases_sign_endptr_and_overflow() {
        let (mut memory, state, mut cpu) = setup();
        let text = put(&mut memory, "  -0x1fz");
        let end = memory.heap_allocate(8).unwrap();
        assert_eq!(int(call("strtol", &mut cpu, &ints(&[text, end, 0]), &mut memory, &state)) as i64, -31);
        assert_eq!(memory.read_u64(end).unwrap(), text + 7);
        let none = put(&mut memory, "xyz");
        assert_eq!(int(call("strtol", &mut cpu, &ints(&[none, end, 10]), &mut memory, &state)), 0);
        assert_eq!(memory.read_u64(end).unwrap(), none);
        let huge = put(&mut memory, "99999999999999999999");
        assert_eq!(int(call("strtol", &mut cpu, &ints(&[huge, 0, 10]), &mut memory, &state)) as i64, i64::MAX);
        let octal = put(&mut memory, "0755");
        assert_eq!(int(call("strtol", &mut cpu, &ints(&[octal, 0, 0]), &mut memory, &state)), 0o755);
        let a = put(&mut memory, "-42abc");
        assert_eq!(int(call("atoi", &mut cpu, &ints(&[a]), &mut memory, &state)) as u32 as i32, -42);
    }

    #[test]
    fn strtod_parses_prefixes_exponents_and_specials() {
        let (mut memory, state, mut cpu) = setup();
        let end = memory.heap_allocate(8).unwrap();
        let t = put(&mut memory, " 3.5e2xyz");
        match call("strtod", &mut cpu, &ints(&[t, end]), &mut memory, &state).unwrap() { Ret::F64(v) => assert_eq!(v, 350.0), _ => panic!() }
        assert_eq!(memory.read_u64(end).unwrap(), t + 6);
        let n = put(&mut memory, "-inf");
        match call("strtod", &mut cpu, &ints(&[n, 0]), &mut memory, &state).unwrap() { Ret::F64(v) => assert_eq!(v, f64::NEG_INFINITY), _ => panic!() }
        let bad = put(&mut memory, ".e5");
        match call("atof", &mut cpu, &ints(&[bad]), &mut memory, &state).unwrap() { Ret::F64(v) => assert_eq!(v, 0.0), _ => panic!() }
    }

    #[test]
    fn mutex_trylock_semaphores_and_tls_behave() {
        let (mut memory, state, mut cpu) = setup();
        let mutex = memory.heap_allocate(40).unwrap();
        assert_eq!(int(call("pthread_mutex_init", &mut cpu, &ints(&[mutex, 0]), &mut memory, &state)), 0);
        assert_eq!(int(call("pthread_mutex_trylock", &mut cpu, &ints(&[mutex]), &mut memory, &state)), 0);
        assert_eq!(int(call("pthread_mutex_trylock", &mut cpu, &ints(&[mutex]), &mut memory, &state)), EBUSY);
        assert_eq!(int(call("pthread_mutex_unlock", &mut cpu, &ints(&[mutex]), &mut memory, &state)), 0);
        assert_eq!(int(call("pthread_mutex_trylock", &mut cpu, &ints(&[mutex]), &mut memory, &state)), 0);

        let sem = memory.heap_allocate(32).unwrap();
        call("sem_init", &mut cpu, &ints(&[sem, 0, 1]), &mut memory, &state).unwrap();
        assert_eq!(int(call("sem_wait", &mut cpu, &ints(&[sem]), &mut memory, &state)), 0);
        assert_eq!(int(call("sem_trywait", &mut cpu, &ints(&[sem]), &mut memory, &state)), NEG1);
        call("sem_post", &mut cpu, &ints(&[sem]), &mut memory, &state).unwrap();
        assert_eq!(int(call("sem_trywait", &mut cpu, &ints(&[sem]), &mut memory, &state)), 0);

        let key = memory.heap_allocate(4).unwrap();
        call("pthread_key_create", &mut cpu, &ints(&[key, 0]), &mut memory, &state).unwrap();
        let k = memory.read_u32(key).unwrap() as u64;
        assert_eq!(int(call("pthread_getspecific", &mut cpu, &ints(&[k]), &mut memory, &state)), 0);
        call("pthread_setspecific", &mut cpu, &ints(&[k, 0xABCD]), &mut memory, &state).unwrap();
        assert_eq!(int(call("pthread_getspecific", &mut cpu, &ints(&[k]), &mut memory, &state)), 0xABCD);
        call("pthread_key_delete", &mut cpu, &ints(&[k]), &mut memory, &state).unwrap();
        assert_eq!(int(call("pthread_setspecific", &mut cpu, &ints(&[k, 1]), &mut memory, &state)), EINVAL);
    }

    #[test]
    fn dlopen_reports_a_real_dlerror_and_abort_stops_the_guest() {
        let (mut memory, state, mut cpu) = setup();
        let name = put(&mut memory, "libfoo.so");
        assert_eq!(int(call("dlerror", &mut cpu, &[], &mut memory, &state)), 0);
        assert_eq!(int(call("dlopen", &mut cpu, &ints(&[name, 2]), &mut memory, &state)), 0);
        let message = int(call("dlerror", &mut cpu, &[], &mut memory, &state));
        assert_ne!(message, 0);
        assert!(String::from_utf8(read_cstr(&memory, message).unwrap()).unwrap().contains("libfoo.so"));
        assert_eq!(int(call("dlerror", &mut cpu, &[], &mut memory, &state)), 0, "dlerror clears after reading");
        assert!(call("abort", &mut cpu, &[], &mut memory, &state).is_err());
    }
}
