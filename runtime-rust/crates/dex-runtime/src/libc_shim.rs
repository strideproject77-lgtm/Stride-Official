//! Bionic libc functions that only need guest memory (no host I/O).
//!
//! These are real semantics, not stubs that report success: parsing, copying, searching and
//! fortify checks behave like Bionic; anything that cannot be honoured returns the same
//! error a real libc would (`-1` + `errno`). Functions that need a filesystem, sockets or
//! signal delivery are intentionally not here.
//!
//! Known limits (reported, not hidden):
//! - `sigaction`/`sigaltstack` accept registrations but the runtime never delivers signals.
//! - `pthread_mutexattr_settype` records nothing; mutex kind is not modelled.
//! - `posix_memalign` supports alignments up to the 16 bytes the guest heap guarantees.
//! - `errno` is one cell per guest memory (not per guest thread yet).

use std::sync::Mutex;

use crate::arm64_guest::{Arm64AbiType as T, Arm64Error, GuestMemory};

pub const EINVAL: u64 = 22;
pub const ENOMEM: u64 = 12;
pub const ERANGE: u64 = 34;
pub const ENOSYS: u64 = 38;
pub const ENOENT: u64 = 2;

/// Name, argument classes, return class for every function in this module.
pub const LIBC_ABI: &[(&str, &[T], T)] = &[
    ("__errno", &[], T::Pointer),
    ("__stack_chk_fail", &[], T::U64),
    ("memchr", &[T::Pointer, T::I32, T::U64], T::Pointer),
    ("strdup", &[T::Pointer], T::Pointer),
    ("strtoul", &[T::Pointer, T::Pointer, T::I32], T::U64),
    ("strtoull", &[T::Pointer, T::Pointer, T::I32], T::U64),
    ("strtoll", &[T::Pointer, T::Pointer, T::I32], T::I64),
    ("__strlen_chk", &[T::Pointer, T::U64], T::U64),
    ("__memcpy_chk", &[T::Pointer, T::Pointer, T::U64, T::U64], T::Pointer),
    ("__memmove_chk", &[T::Pointer, T::Pointer, T::U64, T::U64], T::Pointer),
    ("getpagesize", &[], T::I32),
    ("sysconf", &[T::I32], T::I64),
    ("getauxval", &[T::U64], T::U64),
    ("android_set_abort_message", &[T::Pointer], T::U64),
    ("openlog", &[T::Pointer, T::I32, T::I32], T::U64),
    ("closelog", &[], T::U64),
    ("syslog", &[T::I32, T::Pointer], T::U64),
    ("syscall", &[T::I64], T::I64),
    ("posix_memalign", &[T::Pointer, T::U64, T::U64], T::I32),
    ("wcslen", &[T::Pointer], T::U64),
    ("wmemchr", &[T::Pointer, T::I32, T::U64], T::Pointer),
    ("wmemset", &[T::Pointer, T::I32, T::U64], T::Pointer),
    ("pthread_mutexattr_init", &[T::Pointer], T::I32),
    ("pthread_mutexattr_destroy", &[T::Pointer], T::I32),
    ("pthread_mutexattr_settype", &[T::Pointer, T::I32], T::I32),
    ("sigemptyset", &[T::Pointer], T::I32),
    ("sigaction", &[T::I32, T::Pointer, T::Pointer], T::I32),
    ("sigaltstack", &[T::Pointer, T::Pointer], T::I32),
];

/// Names handled here, for dispatch.
pub fn handles(name: &str) -> bool {
    LIBC_ABI.iter().any(|(candidate, _, _)| *candidate == name) || crate::libc_fs::handles(name)
}

#[derive(Debug, Default)]
pub struct LibcState {
    errno_cell: u64,
    pub abort_message: Option<String>,
    /// Bounded native log (logcat + stdout lines) for runtime diagnostics.
    pub log_lines: std::collections::VecDeque<String>,
    /// Bytes written with `printf` that have not yet formed a full line.
    pub stdout_pending: Vec<u8>,
    pub stderr_pending: Vec<u8>,
    /// Sandboxed file descriptors, mappings and directory handles.
    pub fs: crate::libc_fs::FsState,
}

impl LibcState {
    /// Appends to the bounded native log.
    pub fn push_log(&mut self, line: String) {
        const MAX_LINES: usize = 512;
        if self.log_lines.len() >= MAX_LINES {
            self.log_lines.pop_front();
        }
        self.log_lines.push_back(line);
    }
}

/// Sets errno from other native shim modules.
pub fn set_errno_pub(state: &mut LibcState, memory: &mut GuestMemory, value: u64) -> Result<(), String> {
    set_errno(state, memory, value)
}

pub type SharedLibcState = Mutex<LibcState>;

fn mem_error(name: &str, error: Arm64Error) -> String {
    format!("{name} guest-memory access failed: {error:?}")
}

fn errno_cell(state: &mut LibcState, memory: &mut GuestMemory) -> Result<u64, String> {
    // The cell is revalidated so a state shared with a different address space never hands
    // out an address that is not mapped there.
    if state.errno_cell == 0 || memory.read_u32(state.errno_cell).is_err() {
        state.errno_cell = memory.heap_allocate(8).map_err(|e| mem_error("__errno", e))?;
    }
    Ok(state.errno_cell)
}

fn set_errno(state: &mut LibcState, memory: &mut GuestMemory, value: u64) -> Result<(), String> {
    let cell = errno_cell(state, memory)?;
    memory.write_u32(cell, value as u32).map_err(|e| mem_error("errno", e))
}

/// Parses an integer the way `strtoul`/`strtoll` do. Returns (magnitude, negative, consumed
/// bytes, overflowed). `consumed == 0` means no conversion happened.
fn parse_integer(text: &[u8], mut base: u32) -> (u64, bool, usize, bool) {
    let mut index = 0;
    while index < text.len() && matches!(text[index], b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r') {
        index += 1;
    }
    let mut negative = false;
    if index < text.len() && (text[index] == b'+' || text[index] == b'-') {
        negative = text[index] == b'-';
        index += 1;
    }
    let digit = |byte: u8| -> Option<u32> {
        match byte {
            b'0'..=b'9' => Some((byte - b'0') as u32),
            b'a'..=b'z' => Some((byte - b'a') as u32 + 10),
            b'A'..=b'Z' => Some((byte - b'A') as u32 + 10),
            _ => None,
        }
    };
    let has_hex_prefix = index + 2 < text.len()
        && text[index] == b'0'
        && (text[index + 1] | 0x20) == b'x'
        && digit(text[index + 2]).map_or(false, |d| d < 16);
    if (base == 0 || base == 16) && has_hex_prefix {
        index += 2;
        base = 16;
    } else if base == 0 {
        base = if index < text.len() && text[index] == b'0' { 8 } else { 10 };
    }
    if !(2..=36).contains(&base) {
        return (0, false, 0, false);
    }
    let start = index;
    let mut value: u64 = 0;
    let mut overflow = false;
    while index < text.len() {
        match digit(text[index]) {
            Some(d) if d < base => {
                match value.checked_mul(base as u64).and_then(|v| v.checked_add(d as u64)) {
                    Some(next) => value = next,
                    None => overflow = true,
                }
                index += 1;
            }
            _ => break,
        }
    }
    if index == start {
        return (0, false, 0, false);
    }
    (value, negative, index, overflow)
}

fn read_text(memory: &GuestMemory, address: u64, name: &str) -> Result<Vec<u8>, String> {
    memory.read_c_string(address, 4096).map_err(|e| mem_error(name, e))
}

/// Executes one libc call. `args` are the raw AAPCS64 integer arguments.
pub fn call(
    name: &str,
    args: &[u64],
    memory: &mut GuestMemory,
    state: &SharedLibcState,
) -> Result<u64, String> {
    let arg = |index: usize| -> u64 { args.get(index).copied().unwrap_or(0) };
    let mut state = state.lock().map_err(|_| "libc state lock poisoned".to_string())?;
    if crate::libc_fs::handles(name) {
        return crate::libc_fs::call(name, args, memory, &mut state);
    }
    match name {
        "__errno" => errno_cell(&mut state, memory),
        "__stack_chk_fail" => Err("stack smashing detected: guest called __stack_chk_fail".into()),
        "memchr" => {
            let (start, wanted, length) = (arg(0), arg(1) as u8, arg(2));
            for offset in 0..length {
                let address = start.checked_add(offset).ok_or("memchr address overflow")?;
                if memory.read_u8(address).map_err(|e| mem_error(name, e))? == wanted {
                    return Ok(address);
                }
            }
            Ok(0)
        }
        "strdup" => {
            let length = memory.c_string_length(arg(0)).map_err(|e| mem_error(name, e))?;
            let copy = match memory.heap_allocate(length + 1) {
                Ok(address) => address,
                Err(_) => {
                    set_errno(&mut state, memory, ENOMEM)?;
                    return Ok(0);
                }
            };
            memory.copy(copy, arg(0), length + 1).map_err(|e| mem_error(name, e))?;
            Ok(copy)
        }
        "strtoul" | "strtoull" | "strtoll" => {
            let text = read_text(memory, arg(0), name)?;
            let signed = name == "strtoll";
            let (magnitude, negative, consumed, overflow) = parse_integer(&text, arg(2) as u32);
            if arg(2) as u32 == 1 || arg(2) as u32 > 36 {
                set_errno(&mut state, memory, EINVAL)?;
                return Ok(0);
            }
            if arg(1) != 0 {
                let end = if consumed == 0 { arg(0) } else { arg(0) + consumed as u64 };
                memory.write_u64(arg(1), end).map_err(|e| mem_error(name, e))?;
            }
            if consumed == 0 {
                return Ok(0);
            }
            let result = if signed {
                let limit = if negative { 1u64 << 63 } else { (1u64 << 63) - 1 };
                if overflow || magnitude > limit {
                    set_errno(&mut state, memory, ERANGE)?;
                    if negative { i64::MIN as u64 } else { i64::MAX as u64 }
                } else if negative {
                    (magnitude as i64).wrapping_neg() as u64
                } else {
                    magnitude
                }
            } else if overflow {
                set_errno(&mut state, memory, ERANGE)?;
                u64::MAX
            } else if negative {
                magnitude.wrapping_neg()
            } else {
                magnitude
            };
            Ok(result)
        }
        "__strlen_chk" => {
            let length = memory.c_string_length(arg(0)).map_err(|e| mem_error(name, e))? as u64;
            if length >= arg(1) {
                return Err("FORTIFY: strlen read overflows its object size".into());
            }
            Ok(length)
        }
        "__memcpy_chk" | "__memmove_chk" => {
            if arg(2) > arg(3) {
                return Err(format!("FORTIFY: {name} would write {} bytes into {}", arg(2), arg(3)));
            }
            let length = usize::try_from(arg(2)).map_err(|_| "copy length overflow")?;
            memory.copy(arg(0), arg(1), length).map_err(|e| mem_error(name, e))?;
            Ok(arg(0))
        }
        "getpagesize" => Ok(4096),
        "sysconf" => match arg(0) as u32 {
            0x0027 => Ok(4096),                       // _SC_PAGESIZE
            0x0002 => Ok(100),                        // _SC_CLK_TCK
            0x0004 => Ok(1024),                       // _SC_OPEN_MAX
            0x0060 | 0x0061 => Ok(1),                 // _SC_NPROCESSORS_CONF / _ONLN: one interpreter core
            _ => {
                set_errno(&mut state, memory, EINVAL)?;
                Ok(u64::MAX)
            }
        },
        "getauxval" => match arg(0) {
            6 => Ok(4096), // AT_PAGESZ
            _ => {
                set_errno(&mut state, memory, ENOENT)?;
                Ok(0)
            }
        },
        "android_set_abort_message" => {
            if arg(0) != 0 {
                let message = read_text(memory, arg(0), name)?;
                state.abort_message = Some(String::from_utf8_lossy(&message).into_owned());
            }
            Ok(0)
        }
        // The runtime has no syslog daemon; calls are accepted and produce no output.
        "openlog" | "closelog" | "syslog" => Ok(0),
        "syscall" => {
            set_errno(&mut state, memory, ENOSYS)?;
            Ok(u64::MAX)
        }
        "posix_memalign" => {
            let (out, alignment, size) = (arg(0), arg(1), arg(2));
            if alignment < 8 || !alignment.is_power_of_two() || alignment > 16 {
                return Ok(EINVAL);
            }
            match memory.heap_allocate(usize::try_from(size).map_err(|_| "size overflow")?) {
                Ok(address) => {
                    memory.write_u64(out, address).map_err(|e| mem_error(name, e))?;
                    Ok(0)
                }
                Err(_) => Ok(ENOMEM),
            }
        }
        "wcslen" => {
            let mut length = 0u64;
            loop {
                let address = arg(0).checked_add(length * 4).ok_or("wcslen address overflow")?;
                if memory.read_u32(address).map_err(|e| mem_error(name, e))? == 0 {
                    return Ok(length);
                }
                length += 1;
            }
        }
        "wmemchr" => {
            for index in 0..arg(2) {
                let address = arg(0).checked_add(index * 4).ok_or("wmemchr address overflow")?;
                if memory.read_u32(address).map_err(|e| mem_error(name, e))? == arg(1) as u32 {
                    return Ok(address);
                }
            }
            Ok(0)
        }
        "wmemset" => {
            for index in 0..arg(2) {
                let address = arg(0).checked_add(index * 4).ok_or("wmemset address overflow")?;
                memory.write_u32(address, arg(1) as u32).map_err(|e| mem_error(name, e))?;
            }
            Ok(arg(0))
        }
        "pthread_mutexattr_init" => {
            memory.write_u32(arg(0), 0).map_err(|e| mem_error(name, e))?;
            Ok(0)
        }
        "pthread_mutexattr_destroy" | "pthread_mutexattr_settype" => Ok(0),
        "sigemptyset" => {
            memory.write_u64(arg(0), 0).map_err(|e| mem_error(name, e))?;
            Ok(0)
        }
        "sigaction" => {
            if arg(2) != 0 {
                memory.fill(arg(2), 32, 0).map_err(|e| mem_error(name, e))?;
            }
            Ok(0)
        }
        "sigaltstack" => {
            if arg(1) != 0 {
                memory.fill(arg(1), 24, 0).map_err(|e| mem_error(name, e))?;
            }
            Ok(0)
        }
        other => Err(format!("{other} is not a libc_shim function")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (GuestMemory, SharedLibcState) {
        let mut memory = GuestMemory::new(0x1000, 128).unwrap();
        memory.configure_heap(8192).unwrap();
        (memory, Mutex::new(LibcState::default()))
    }

    fn put(memory: &mut GuestMemory, text: &str) -> u64 {
        let address = memory.heap_allocate(text.len() + 1).unwrap();
        for (i, byte) in text.bytes().enumerate() {
            memory.write_u8(address + i as u64, byte).unwrap();
        }
        address
    }

    fn errno(memory: &mut GuestMemory, state: &SharedLibcState) -> u32 {
        let cell = call("__errno", &[], memory, state).unwrap();
        memory.read_u32(cell).unwrap()
    }

    #[test]
    fn every_listed_function_is_dispatchable() {
        let (mut memory, state) = setup();
        for (name, args, _) in LIBC_ABI {
            let zeros = vec![0u64; args.len()];
            let result = call(name, &zeros, &mut memory, &state);
            if let Err(message) = &result {
                assert!(!message.contains("not a libc_shim function"), "{name}: {message}");
            }
        }
    }

    #[test]
    fn errno_cell_is_stable_and_starts_at_zero() {
        let (mut memory, state) = setup();
        let first = call("__errno", &[], &mut memory, &state).unwrap();
        assert_eq!(call("__errno", &[], &mut memory, &state).unwrap(), first);
        assert_eq!(memory.read_u32(first).unwrap(), 0);
    }

    #[test]
    fn strtoul_parses_bases_prefixes_and_end_pointer() {
        let (mut memory, state) = setup();
        let text = put(&mut memory, "  0x1fz");
        let end = memory.heap_allocate(8).unwrap();
        assert_eq!(call("strtoul", &[text, end, 0], &mut memory, &state).unwrap(), 0x1f);
        assert_eq!(memory.read_u64(end).unwrap(), text + 6);
        let octal = put(&mut memory, "017");
        assert_eq!(call("strtoul", &[octal, 0, 0], &mut memory, &state).unwrap(), 15);
        let binary = put(&mut memory, "1011");
        assert_eq!(call("strtoull", &[binary, 0, 2], &mut memory, &state).unwrap(), 11);
        let junk = put(&mut memory, "zzz");
        assert_eq!(call("strtoul", &[junk, end, 10], &mut memory, &state).unwrap(), 0);
        assert_eq!(memory.read_u64(end).unwrap(), junk, "no conversion leaves endptr at the start");
    }

    #[test]
    fn strtoll_handles_signs_and_range_errors() {
        let (mut memory, state) = setup();
        let negative = put(&mut memory, "-42");
        assert_eq!(call("strtoll", &[negative, 0, 10], &mut memory, &state).unwrap() as i64, -42);
        let huge = put(&mut memory, "99999999999999999999999");
        assert_eq!(call("strtoll", &[huge, 0, 10], &mut memory, &state).unwrap() as i64, i64::MAX);
        assert_eq!(errno(&mut memory, &state), ERANGE as u32);
        let huge_unsigned = put(&mut memory, "99999999999999999999999");
        assert_eq!(call("strtoull", &[huge_unsigned, 0, 10], &mut memory, &state).unwrap(), u64::MAX);
        let min = put(&mut memory, "-9223372036854775808");
        assert_eq!(call("strtoll", &[min, 0, 10], &mut memory, &state).unwrap() as i64, i64::MIN);
        let bad_base = put(&mut memory, "1");
        call("strtoul", &[bad_base, 0, 1], &mut memory, &state).unwrap();
        assert_eq!(errno(&mut memory, &state), EINVAL as u32);
    }

    #[test]
    fn memchr_strdup_and_wide_helpers_work_on_guest_memory() {
        let (mut memory, state) = setup();
        let text = put(&mut memory, "hello");
        assert_eq!(call("memchr", &[text, b'l' as u64, 5], &mut memory, &state).unwrap(), text + 2);
        assert_eq!(call("memchr", &[text, b'z' as u64, 5], &mut memory, &state).unwrap(), 0);
        assert_eq!(call("memchr", &[text, b'o' as u64, 4], &mut memory, &state).unwrap(), 0, "bounded by n");
        let copy = call("strdup", &[text], &mut memory, &state).unwrap();
        assert_ne!(copy, text);
        assert_eq!(memory.read_c_string(copy, 64).unwrap(), b"hello");

        let wide = memory.heap_allocate(32).unwrap();
        call("wmemset", &[wide, 0x41, 3], &mut memory, &state).unwrap();
        assert_eq!(call("wcslen", &[wide], &mut memory, &state).unwrap(), 3);
        assert_eq!(call("wmemchr", &[wide, 0x41, 3], &mut memory, &state).unwrap(), wide);
    }

    #[test]
    fn fortify_checks_fail_closed_instead_of_corrupting_memory() {
        let (mut memory, state) = setup();
        let text = put(&mut memory, "abcd");
        assert_eq!(call("__strlen_chk", &[text, 8], &mut memory, &state).unwrap(), 4);
        assert!(call("__strlen_chk", &[text, 4], &mut memory, &state).is_err());
        let destination = memory.heap_allocate(16).unwrap();
        assert!(call("__memcpy_chk", &[destination, text, 8, 4], &mut memory, &state).is_err());
        call("__memmove_chk", &[destination, text, 4, 16], &mut memory, &state).unwrap();
        assert_eq!(memory.read_u8(destination + 3).unwrap(), b'd');
        assert!(call("__stack_chk_fail", &[], &mut memory, &state).is_err());
    }

    #[test]
    fn system_queries_report_real_values_or_a_real_error() {
        let (mut memory, state) = setup();
        assert_eq!(call("getpagesize", &[], &mut memory, &state).unwrap(), 4096);
        assert_eq!(call("sysconf", &[0x27], &mut memory, &state).unwrap(), 4096);
        assert_eq!(call("sysconf", &[0x7777], &mut memory, &state).unwrap() as i64, -1);
        assert_eq!(errno(&mut memory, &state), EINVAL as u32);
        assert_eq!(call("getauxval", &[6], &mut memory, &state).unwrap(), 4096);
        assert_eq!(call("getauxval", &[9999], &mut memory, &state).unwrap(), 0);
        assert_eq!(errno(&mut memory, &state), ENOENT as u32);
        assert_eq!(call("syscall", &[1], &mut memory, &state).unwrap() as i64, -1);
        assert_eq!(errno(&mut memory, &state), ENOSYS as u32);
    }

    #[test]
    fn posix_memalign_returns_aligned_memory_or_a_real_error_code() {
        let (mut memory, state) = setup();
        let out = memory.heap_allocate(8).unwrap();
        assert_eq!(call("posix_memalign", &[out, 16, 100], &mut memory, &state).unwrap(), 0);
        assert_eq!(memory.read_u64(out).unwrap() & 15, 0);
        assert_eq!(call("posix_memalign", &[out, 3, 8], &mut memory, &state).unwrap(), EINVAL);
        assert_eq!(call("posix_memalign", &[out, 64, 8], &mut memory, &state).unwrap(), EINVAL, "above guest heap alignment");
    }

    #[test]
    fn abort_message_is_recorded_for_diagnostics() {
        let (mut memory, state) = setup();
        let message = put(&mut memory, "boom");
        call("android_set_abort_message", &[message], &mut memory, &state).unwrap();
        assert_eq!(state.lock().unwrap().abort_message.as_deref(), Some("boom"));
    }
}
