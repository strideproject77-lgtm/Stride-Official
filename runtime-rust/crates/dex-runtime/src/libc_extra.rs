//! Additional Bionic libc/libm functions that need only guest memory and registers.
//!
//! Real semantics only. Documented limits (never hidden):
//! - Time zone is UTC: `localtime*`, `mktime`, `%Z`/`%z` use UTC because the sandbox has no tz database.
//! - `setjmp`/`longjmp` save and restore the AAPCS64 callee-saved state (x19-x30, sp, d8-d15);
//!   the signal mask is not part of the jump buffer because signals are never delivered.
//! - `pthread_attr_*` store attributes in the guest attr block; `pthread_create` consumers read them.
//! - `drand48` family follows the POSIX linear congruential generator exactly.

use crate::arm64_guest::{Arm64AbiType as T, Arm64AbiValue, Arm64Cpu, GuestMemory};
use crate::libc_shim::{set_errno_pub, SharedLibcState};

pub const ENOMEM: u64 = 12;
pub const EINVAL: u64 = 22;

pub enum Ret {
    Int(u64),
    F32(f32),
    F64(f64),
}

const P: T = T::Pointer;
const I: T = T::I32;
const U: T = T::U64;
const L: T = T::I64;
const D: T = T::F64;
const F: T = T::F32;

pub const EXTRA_ABI: &[(&str, &[T], T)] = &[
    // --- strings / memory ---
    ("strcasecmp", &[P, P], I),
    ("strncasecmp", &[P, P, U], I),
    ("strpbrk", &[P, P], P),
    ("strspn", &[P, P], U),
    ("strcspn", &[P, P], U),
    ("strlcpy", &[P, P, U], U),
    ("strlcat", &[P, P, U], U),
    ("strndup", &[P, U], P),
    ("memrchr", &[P, I, U], P),
    ("stpcpy", &[P, P], P),
    ("stpncpy", &[P, P, U], P),
    ("strncat", &[P, P, U], P),
    ("bcopy", &[P, P, U], U),
    ("bzero", &[P, U], U),
    ("bcmp", &[P, P, U], I),
    ("strcoll", &[P, P], I),
    ("strsep", &[P, P], P),
    ("strtok", &[P, P], P),
    ("aligned_alloc", &[U, U], P),
    ("memalign", &[U, U], P),
    ("valloc", &[U], P),
    ("malloc_usable_size", &[P], U),
    // --- ctype ---
    ("toupper", &[I], I), ("tolower", &[I], I), ("isalpha", &[I], I), ("isalnum", &[I], I),
    ("isspace", &[I], I), ("isdigit", &[I], I), ("isxdigit", &[I], I), ("isupper", &[I], I),
    ("islower", &[I], I), ("ispunct", &[I], I), ("isprint", &[I], I), ("iscntrl", &[I], I),
    ("isgraph", &[I], I), ("isblank", &[I], I), ("isascii", &[I], I),
    ("towlower", &[I], I), ("towupper", &[I], I), ("iswalnum", &[I], I), ("iswspace", &[I], I),
    ("iswprint", &[I], I), ("iswcntrl", &[I], I), ("iswgraph", &[I], I), ("iswdigit", &[I], I),
    ("iswupper", &[I], I), ("iswlower", &[I], I), ("iswalpha", &[I], I), ("iswpunct", &[I], I),
    // --- wide strings (wchar_t = 4 bytes) ---
    ("wcscpy", &[P, P], P), ("wcscmp", &[P, P], I), ("wcsncpy", &[P, P, U], P),
    ("wctype", &[P], U), ("iswctype", &[I, U], I), ("wcsftime", &[P, U, P, P], U),
    ("nearbyintf", &[F], F), ("rintf", &[F], F), ("rint", &[D], D), ("lrintf", &[F], L), ("lroundf", &[F], L),
    ("llround", &[D], L), ("llrint", &[D], L), ("exp2f", &[F], F), ("fma", &[D, D, D], D), ("fmaf", &[F, F, F], F),
    ("wcscat", &[P, P], P), ("wcsncmp", &[P, P, U], I), ("wcschr", &[P, I], P), ("wcsrchr", &[P, I], P),
    // --- numeric ---
    ("labs", &[L], L), ("llabs", &[L], L), ("div", &[I, I], L), ("atol", &[P], L),
    ("strtof", &[P, P], F),
    ("rand_r", &[P], I), ("srandom", &[T::U32], U), ("srand48", &[L], U),
    ("lrand48", &[], L), ("rand", &[], I), ("srand", &[T::U32], U), ("mrand48", &[], L), ("drand48", &[], D), ("erand48", &[P], D),
    // --- libm ---
    ("exp2", &[D], D), ("expm1", &[D], D), ("log1p", &[D], D), ("trunc", &[D], D),
    ("cosh", &[D], D), ("tanh", &[D], D), ("nearbyint", &[D], D),
    ("acosh", &[D], D), ("asinh", &[D], D), ("atanh", &[D], D), ("sinh", &[D], D),
    ("erf", &[D], D), ("erfc", &[D], D),
    ("acoshf", &[F], F), ("asinhf", &[F], F), ("atanhf", &[F], F),
    ("coshf", &[F], F), ("sinhf", &[F], F), ("tanhf", &[F], F),
    ("expm1f", &[F], F), ("log1pf", &[F], F),
    ("erff", &[F], F), ("erfcf", &[F], F),
    ("nextafter", &[D, D], D), ("nextafterf", &[F, F], F),
    ("nanf", &[P], F),
    ("fegetround", &[], I), ("fesetround", &[I], I),
    ("fegetenv", &[P], I), ("fesetenv", &[P], I), ("feholdexcept", &[P], I), ("feupdateenv", &[P], I),
    ("feclearexcept", &[I], I), ("fetestexcept", &[I], I),
    ("copysign", &[D, D], D), ("fmin", &[D, D], D), ("fmax", &[D, D], D),
    ("lround", &[D], L), ("lrint", &[D], L),
    ("log2f", &[F], F), ("ceilf", &[F], F), ("floorf", &[F], F), ("truncf", &[F], F), ("cbrtf", &[F], F),
    ("hypotf", &[F, F], F), ("copysignf", &[F, F], F), ("fminf", &[F, F], F), ("fmaxf", &[F, F], F),
    ("isnan", &[D], I), ("isinf", &[D], I), ("finite", &[D], I),
    ("__isnanf", &[F], I), ("__isinff", &[F], I), ("__finitef", &[F], I),
    ("modf", &[D, P], D), ("modff", &[F, P], F), ("frexp", &[D, P], D), ("frexpf", &[F, P], F),
    ("ldexp", &[D, I], D), ("ldexpf", &[F, I], F), ("sincos", &[D, P, P], U), ("sincosf", &[F, P, P], U),
    // --- network byte order / address text ---
    ("htons", &[T::U32], T::U32), ("ntohs", &[T::U32], T::U32),
    ("htonl", &[T::U32], T::U32), ("ntohl", &[T::U32], T::U32),
    ("inet_pton", &[I, P, P], I), ("inet_ntop", &[I, P, P, T::U32], P),
    // --- time ---
    ("gmtime_r", &[P, P], P), ("localtime_r", &[P, P], P), ("gmtime", &[P], P), ("localtime", &[P], P),
    ("mktime", &[P], L), ("timegm", &[P], L), ("difftime", &[L, L], D),
    ("strftime", &[P, U, P, P], U), ("tzset", &[], U),
    // --- pthread attributes ---
    ("pthread_equal", &[U, U], I), ("pthread_attr_init", &[P], I), ("pthread_attr_destroy", &[P], I),
    ("pthread_attr_setstacksize", &[P, U], I), ("pthread_attr_getstacksize", &[P, P], I),
    ("pthread_attr_setdetachstate", &[P, I], I), ("pthread_attr_getdetachstate", &[P, P], I),
    ("pthread_attr_getguardsize", &[P, P], I), ("pthread_attr_setguardsize", &[P, U], I),
    ("pthread_attr_getstack", &[P, P, P], I), ("pthread_attr_setstack", &[P, P, U], I),
    ("pthread_attr_getschedpolicy", &[P, P], I), ("pthread_attr_setschedpolicy", &[P, I], I),
    ("pthread_attr_getschedparam", &[P, P], I), ("pthread_attr_setschedparam", &[P, P], I),
    ("pthread_attr_getscope", &[P, P], I), ("pthread_attr_setscope", &[P, I], I),
    ("pthread_attr_getinheritsched", &[P, P], I), ("pthread_attr_setinheritsched", &[P, I], I),
    // --- non-local jumps ---
    ("setjmp", &[P], I), ("_setjmp", &[P], I), ("sigsetjmp", &[P, I], I),
    ("longjmp", &[P, I], U), ("_longjmp", &[P, I], U), ("siglongjmp", &[P, I], U),
];

pub fn handles(name: &str) -> bool {
    EXTRA_ABI.iter().any(|(candidate, _, _)| *candidate == name)
}

pub(crate) fn err<E: std::fmt::Debug>(what: &'static str) -> impl FnOnce(E) -> String {
    move |e| format!("{what} failed: {e:?}")
}

/// Abramowitz & Stegun 7.1.26 rational approximation of erf (|error| <= 1.5e-7).
fn erf64(x: f64) -> f64 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let x = x.abs();
    let t = 1.0 / (1.0 + 0.3275911 * x);
    let y = 1.0 - (((((1.061405429 * t - 1.453152027) * t) + 1.421413741) * t - 0.284496736) * t + 0.254829592) * t * (-x * x).exp();
    sign * y
}

/// IEEE-754 next representable value from `x` toward `y`.
fn next_after_f64(x: f64, y: f64) -> f64 {
    if x.is_nan() || y.is_nan() || x == y { return y; }
    if x == 0.0 { return y.signum() * f64::from_bits(1); }
    let bits = x.to_bits();
    let magnitude = bits & !(1u64 << 63);
    let positive = x > 0.0;
    let step = if (positive && y > x) || (!positive && y < x) { 1u64 } else { u64::MAX };
    let next = magnitude.wrapping_add(step);
    let sign = if next == 0 { 0u64 } else { bits & (1u64 << 63) };
    f64::from_bits(sign | next)
}

pub(crate) fn read_cstr(memory: &GuestMemory, address: u64) -> Result<Vec<u8>, String> {
    let length = memory.c_string_length(address).map_err(err("string read"))?;
    if length > 16 * 1024 * 1024 { return Err("string longer than 16 MiB".into()); }
    (0..length as u64).map(|o| memory.read_u8(address + o).map_err(err("string read"))).collect()
}

pub(crate) fn write_bytes(memory: &mut GuestMemory, address: u64, bytes: &[u8]) -> Result<(), String> {
    for (offset, byte) in bytes.iter().enumerate() {
        memory.write_u8(address + offset as u64, *byte).map_err(err("memory write"))?;
    }
    Ok(())
}

fn read_wstr(memory: &GuestMemory, address: u64) -> Result<Vec<u32>, String> {
    let mut out = Vec::new();
    loop {
        let unit = memory.read_u32(address + out.len() as u64 * 4).map_err(err("wide string read"))?;
        if unit == 0 { return Ok(out); }
        out.push(unit);
        if out.len() > 4 * 1024 * 1024 { return Err("wide string longer than 4M characters".into()); }
    }
}

fn write_wstr(memory: &mut GuestMemory, address: u64, text: &[u32], terminate: bool) -> Result<(), String> {
    for (i, unit) in text.iter().enumerate() {
        memory.write_u32(address + i as u64 * 4, *unit).map_err(err("wide string write"))?;
    }
    if terminate { memory.write_u32(address + text.len() as u64 * 4, 0).map_err(err("wide string write"))?; }
    Ok(())
}

// ---- days/civil conversion (proleptic Gregorian), Howard Hinnant's algorithms ----

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { y + 1 } else { y }, month, day)
}

struct Tm { sec: i32, min: i32, hour: i32, mday: i32, mon: i32, year: i32, wday: i32, yday: i32 }

fn tm_from_time(seconds: i64) -> Tm {
    let days = seconds.div_euclid(86400);
    let rem = seconds.rem_euclid(86400);
    let (y, m, d) = civil_from_days(days);
    let yday = days - days_from_civil(y, 1, 1);
    Tm {
        sec: (rem % 60) as i32, min: ((rem / 60) % 60) as i32, hour: (rem / 3600) as i32,
        mday: d as i32, mon: (m - 1) as i32, year: (y - 1900) as i32,
        wday: (days + 4).rem_euclid(7) as i32, yday: yday as i32,
    }
}

fn write_tm(memory: &mut GuestMemory, address: u64, tm: &Tm) -> Result<(), String> {
    for (i, v) in [tm.sec, tm.min, tm.hour, tm.mday, tm.mon, tm.year, tm.wday, tm.yday, 0].iter().enumerate() {
        memory.write_u32(address + i as u64 * 4, *v as u32).map_err(err("tm write"))?;
    }
    memory.write_u64(address + 40, 0).map_err(err("tm write"))?; // tm_gmtoff (UTC)
    memory.write_u64(address + 48, 0).map_err(err("tm write"))?; // tm_zone left null
    Ok(())
}

/// Normalising `timegm`: out-of-range fields carry into larger units like C `mktime`.
fn read_tm_to_time(memory: &GuestMemory, address: u64) -> Result<i64, String> {
    let field = |i: u64| memory.read_u32(address + i * 4).map(|v| v as i32 as i64).map_err(err("tm read"));
    let (sec, min, hour, mday, mon, year) = (field(0)?, field(1)?, field(2)?, field(3)?, field(4)?, field(5)?);
    let total_months = year * 12 + mon;
    let y = 1900 + total_months.div_euclid(12);
    let m = total_months.rem_euclid(12) + 1;
    Ok((days_from_civil(y, m, 1) + mday - 1) * 86400 + hour * 3600 + min * 60 + sec)
}

const WEEKDAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July",
    "August", "September", "October", "November", "December"];

fn strftime_format(format: &[u8], tm: &Tm, epoch: i64) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < format.len() {
        if format[i] != b'%' { out.push(format[i]); i += 1; continue; }
        i += 1;
        // glibc/bionic flag characters `-`, `_`, `0`, `^`, `#` are tolerated for `-` only.
        let strip_pad = format.get(i) == Some(&b'-');
        if strip_pad { i += 1; }
        let Some(&c) = format.get(i) else { break };
        i += 1;
        let two = |v: i32| if strip_pad { format!("{v}") } else { format!("{v:02}") };
        let text: String = match c {
            b'Y' => format!("{}", tm.year + 1900),
            b'y' => two((tm.year + 1900).rem_euclid(100)),
            b'C' => two((tm.year + 1900).div_euclid(100)),
            b'm' => two(tm.mon + 1),
            b'd' => two(tm.mday),
            b'e' => format!("{:2}", tm.mday),
            b'H' => two(tm.hour),
            b'I' => two(if tm.hour % 12 == 0 { 12 } else { tm.hour % 12 }),
            b'M' => two(tm.min),
            b'S' => two(tm.sec),
            b'p' => (if tm.hour < 12 { "AM" } else { "PM" }).to_string(),
            b'j' => if strip_pad { format!("{}", tm.yday + 1) } else { format!("{:03}", tm.yday + 1) },
            b'a' => WEEKDAYS[tm.wday as usize % 7][..3].to_string(),
            b'A' => WEEKDAYS[tm.wday as usize % 7].to_string(),
            b'b' | b'h' => MONTHS[tm.mon as usize % 12][..3].to_string(),
            b'B' => MONTHS[tm.mon as usize % 12].to_string(),
            b'u' => format!("{}", if tm.wday == 0 { 7 } else { tm.wday }),
            b'w' => format!("{}", tm.wday),
            b'F' => format!("{}-{:02}-{:02}", tm.year + 1900, tm.mon + 1, tm.mday),
            b'T' => format!("{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec),
            b'R' => format!("{:02}:{:02}", tm.hour, tm.min),
            b'D' => format!("{:02}/{:02}/{:02}", tm.mon + 1, tm.mday, (tm.year + 1900).rem_euclid(100)),
            b'c' => format!("{} {} {:2} {:02}:{:02}:{:02} {}", &WEEKDAYS[tm.wday as usize % 7][..3],
                &MONTHS[tm.mon as usize % 12][..3], tm.mday, tm.hour, tm.min, tm.sec, tm.year + 1900),
            b'x' => format!("{:02}/{:02}/{:02}", tm.mon + 1, tm.mday, (tm.year + 1900).rem_euclid(100)),
            b'X' => format!("{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec),
            b'Z' => "UTC".to_string(),
            b'z' => "+0000".to_string(),
            b's' => format!("{epoch}"),
            b'n' => "\n".to_string(),
            b't' => "\t".to_string(),
            b'%' => "%".to_string(),
            other => return Err(format!("strftime conversion %{} is not supported", other as char)),
        };
        out.extend_from_slice(text.as_bytes());
    }
    Ok(out)
}

// ---- drand48 ----

fn rand48_step(state: &mut u64) {
    *state = state.wrapping_mul(0x5DEECE66D).wrapping_add(0xB) & 0xFFFF_FFFF_FFFF;
}

fn rand48_seed(state: &mut crate::libc_shim::LibcState) {
    if !state.rand48_seeded {
        state.rand48 = 0x1234_ABCD_330E;
        state.rand48_seeded = true;
    }
}

// ---- ctype ----

fn ctype(name: &str, c: i32) -> Option<i32> {
    let ascii = (0..128).contains(&c).then(|| c as u8 as char);
    let truth = |b: bool| Some(b as i32);
    Some(match name {
        "toupper" => return Some(if (b'a' as i32..=b'z' as i32).contains(&c) { c - 32 } else { c }),
        "tolower" => return Some(if (b'A' as i32..=b'Z' as i32).contains(&c) { c + 32 } else { c }),
        "isalpha" => return truth(ascii.is_some_and(|x| x.is_ascii_alphabetic())),
        "isalnum" => return truth(ascii.is_some_and(|x| x.is_ascii_alphanumeric())),
        "isspace" => return truth(ascii.is_some_and(|x| matches!(x, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c'))),
        "isdigit" => return truth(ascii.is_some_and(|x| x.is_ascii_digit())),
        "isxdigit" => return truth(ascii.is_some_and(|x| x.is_ascii_hexdigit())),
        "isupper" => return truth(ascii.is_some_and(|x| x.is_ascii_uppercase())),
        "islower" => return truth(ascii.is_some_and(|x| x.is_ascii_lowercase())),
        "ispunct" => return truth(ascii.is_some_and(|x| x.is_ascii_punctuation())),
        "isprint" => return truth(ascii.is_some_and(|x| (' '..='~').contains(&x))),
        "iscntrl" => return truth(ascii.is_some_and(|x| x.is_ascii_control())),
        "isgraph" => return truth(ascii.is_some_and(|x| x.is_ascii_graphic())),
        "isblank" => return truth(ascii.is_some_and(|x| x == ' ' || x == '\t')),
        "isascii" => return truth((0..128).contains(&c)),
        _ => {
            // wide variants use Unicode classification
            let ch = u32::try_from(c).ok().and_then(char::from_u32);
            match name {
                "towlower" => return Some(ch.map_or(c, |x| x.to_lowercase().next().map_or(c, |l| l as i32))),
                "towupper" => return Some(ch.map_or(c, |x| x.to_uppercase().next().map_or(c, |u| u as i32))),
                "iswalnum" => return truth(ch.is_some_and(|x| x.is_alphanumeric())),
                "iswspace" => return truth(ch.is_some_and(|x| x.is_whitespace())),
                "iswprint" => return truth(ch.is_some_and(|x| !x.is_control())),
                "iswcntrl" => return truth(ch.is_some_and(|x| x.is_control())),
                "iswgraph" => return truth(ch.is_some_and(|x| !x.is_control() && !x.is_whitespace())),
                "iswdigit" => return truth(ch.is_some_and(|x| x.is_ascii_digit())),
                "iswupper" => return truth(ch.is_some_and(|x| x.is_uppercase())),
                "iswlower" => return truth(ch.is_some_and(|x| x.is_lowercase())),
                "iswalpha" => return truth(ch.is_some_and(|x| x.is_alphabetic())),
                "iswpunct" => return truth(ch.is_some_and(|x| !x.is_alphanumeric() && !x.is_control() && !x.is_whitespace())),
                _ => return None,
            }
        }
    })
}

// ---- address text ----

fn inet_ntop_text(family: i32, bytes: &[u8]) -> Option<String> {
    match (family, bytes.len()) {
        (2, 4) => Some(std::net::Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]).to_string()),
        (10, 16) => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(bytes);
            Some(std::net::Ipv6Addr::from(octets).to_string())
        }
        _ => None,
    }
}

// ---- setjmp layout: [0]=magic [8]=sp [16]=lr [24..112]=x19..x29 [112..176]=d8..d15 ----

const JMP_MAGIC: u64 = 0x5354_5249_4445_4A42; // "STRIDEJB"

fn do_setjmp(cpu: &Arm64Cpu, memory: &mut GuestMemory, buffer: u64) -> Result<(), String> {
    memory.write_u64(buffer, JMP_MAGIC).map_err(err("setjmp"))?;
    memory.write_u64(buffer + 8, cpu.sp).map_err(err("setjmp"))?;
    memory.write_u64(buffer + 16, cpu.x[30]).map_err(err("setjmp"))?;
    for (i, reg) in (19..=29).enumerate() {
        memory.write_u64(buffer + 24 + i as u64 * 8, cpu.x[reg]).map_err(err("setjmp"))?;
    }
    for i in 0..8 {
        memory.write_u64(buffer + 112 + i as u64 * 8, cpu.v[8 + i] as u64).map_err(err("setjmp"))?;
    }
    Ok(())
}

fn do_longjmp(cpu: &mut Arm64Cpu, memory: &GuestMemory, buffer: u64) -> Result<(), String> {
    if memory.read_u64(buffer).map_err(err("longjmp"))? != JMP_MAGIC {
        return Err("longjmp on a jmp_buf that setjmp never initialised".into());
    }
    cpu.sp = memory.read_u64(buffer + 8).map_err(err("longjmp"))?;
    cpu.x[30] = memory.read_u64(buffer + 16).map_err(err("longjmp"))?;
    for (i, reg) in (19..=29).enumerate() {
        cpu.x[reg] = memory.read_u64(buffer + 24 + i as u64 * 8).map_err(err("longjmp"))?;
    }
    for i in 0..8 {
        let low = memory.read_u64(buffer + 112 + i as u64 * 8).map_err(err("longjmp"))?;
        cpu.v[8 + i] = (cpu.v[8 + i] & !(u64::MAX as u128)) | low as u128;
    }
    Ok(())
}

fn cmp_ci(a: &[u8], b: &[u8], limit: usize) -> i32 {
    for i in 0..limit {
        let x = a.get(i).copied().unwrap_or(0).to_ascii_lowercase() as i32;
        let y = b.get(i).copied().unwrap_or(0).to_ascii_lowercase() as i32;
        if x != y { return x - y; }
        if x == 0 { return 0; }
    }
    0
}

/// Executes one function from `EXTRA_ABI`. Float arguments are matched by class, so `args` is the
/// list produced by the AAPCS64 argument reader (integers and floats interleaved in call order).
pub fn call(
    name: &str,
    cpu: &mut Arm64Cpu,
    args: &[Arm64AbiValue],
    memory: &mut GuestMemory,
    libc: &SharedLibcState,
) -> Result<Ret, String> {
    let int = |k: usize| -> u64 { match args.get(k) { Some(Arm64AbiValue::Integer(v)) => *v, _ => 0 } };
    let dbl = |k: usize| -> f64 { match args.get(k) {
        Some(Arm64AbiValue::Float64(v)) => *v, Some(Arm64AbiValue::Float32(v)) => *v as f64, _ => 0.0 } };
    let flt = |k: usize| -> f32 { match args.get(k) {
        Some(Arm64AbiValue::Float32(v)) => *v, Some(Arm64AbiValue::Float64(v)) => *v as f32, _ => 0.0 } };
    let i32_arg = |k: usize| int(k) as u32 as i32;
    let ok = |v: u64| Ok(Ret::Int(v));

    if let Some(result) = ctype(name, i32_arg(0)) {
        if matches!(name, "toupper" | "tolower" | "isalpha" | "isalnum" | "isspace" | "isdigit" | "isxdigit"
            | "isupper" | "islower" | "ispunct" | "isprint" | "iscntrl" | "isgraph" | "isblank" | "isascii"
            | "towlower" | "towupper" | "iswalnum" | "iswspace" | "iswprint" | "iswcntrl" | "iswgraph"
            | "iswdigit" | "iswupper" | "iswlower" | "iswalpha" | "iswpunct") {
            return ok(result as i64 as u64);
        }
    }

    match name {
        // ---------------- strings ----------------
        "strcasecmp" | "strncasecmp" => {
            let (a, b) = (read_cstr(memory, int(0))?, read_cstr(memory, int(1))?);
            let limit = if name == "strncasecmp" { int(2) as usize } else { usize::MAX };
            ok(cmp_ci(&a, &b, limit.min(a.len().max(b.len()) + 1)) as i64 as u64)
        }
        "strcoll" => {
            let (a, b) = (read_cstr(memory, int(0))?, read_cstr(memory, int(1))?);
            ok(match a.cmp(&b) { std::cmp::Ordering::Less => -1i64 as u64, std::cmp::Ordering::Equal => 0, _ => 1 })
        }
        "strpbrk" => {
            let (s, set) = (read_cstr(memory, int(0))?, read_cstr(memory, int(1))?);
            ok(s.iter().position(|c| set.contains(c)).map_or(0, |i| int(0) + i as u64))
        }
        "strspn" | "strcspn" => {
            let (s, set) = (read_cstr(memory, int(0))?, read_cstr(memory, int(1))?);
            let want = name == "strspn";
            ok(s.iter().take_while(|c| set.contains(c) == want).count() as u64)
        }
        "strlcpy" => {
            let src = read_cstr(memory, int(1))?;
            let size = int(2) as usize;
            if size > 0 {
                let n = src.len().min(size - 1);
                write_bytes(memory, int(0), &src[..n])?;
                memory.write_u8(int(0) + n as u64, 0).map_err(err("strlcpy"))?;
            }
            ok(src.len() as u64)
        }
        "strlcat" => {
            let size = int(2) as usize;
            let dst_bytes = memory.read_c_string(int(0), size.min(1 << 20)).map_err(err("strlcat"))?;
            let dst_len = dst_bytes.len().min(size);
            let src = read_cstr(memory, int(1))?;
            if dst_len < size {
                let room = size - dst_len - 1;
                let n = src.len().min(room);
                write_bytes(memory, int(0) + dst_len as u64, &src[..n])?;
                memory.write_u8(int(0) + (dst_len + n) as u64, 0).map_err(err("strlcat"))?;
            }
            ok((dst_len + src.len()) as u64)
        }
        "strncat" => {
            let dst_len = memory.c_string_length(int(0)).map_err(err("strncat"))?;
            let src = read_cstr(memory, int(1))?;
            let n = src.len().min(int(2) as usize);
            write_bytes(memory, int(0) + dst_len as u64, &src[..n])?;
            memory.write_u8(int(0) + (dst_len + n) as u64, 0).map_err(err("strncat"))?;
            ok(int(0))
        }
        "strndup" => {
            let limit = int(1) as usize;
            let length = memory.c_string_length(int(0)).map_err(err("strndup"))?.min(limit);
            let bytes: Vec<u8> = (0..length as u64).map(|o| memory.read_u8(int(0) + o).map_err(err("strndup")))
                .collect::<Result<_, _>>()?;
            match memory.heap_allocate(length + 1) {
                Ok(block) => { write_bytes(memory, block, &bytes)?; memory.write_u8(block + length as u64, 0).map_err(err("strndup"))?; ok(block) }
                Err(_) => { let mut s = libc.lock().map_err(|_| "libc lock poisoned")?; set_errno_pub(&mut s, memory, ENOMEM)?; ok(0) }
            }
        }
        "memrchr" => {
            let (base, byte, n) = (int(0), int(1) as u8, int(2));
            for i in (0..n).rev() {
                if memory.read_u8(base + i).map_err(err("memrchr"))? == byte { return ok(base + i); }
            }
            ok(0)
        }
        "stpcpy" => {
            let src = read_cstr(memory, int(1))?;
            write_bytes(memory, int(0), &src)?;
            memory.write_u8(int(0) + src.len() as u64, 0).map_err(err("stpcpy"))?;
            ok(int(0) + src.len() as u64)
        }
        "stpncpy" => {
            let src = read_cstr(memory, int(1))?;
            let n = int(2) as usize;
            let copy = src.len().min(n);
            write_bytes(memory, int(0), &src[..copy])?;
            for k in copy..n { memory.write_u8(int(0) + k as u64, 0).map_err(err("stpncpy"))?; }
            ok(int(0) + copy as u64)
        }
        "bcopy" => {
            let n = int(2) as usize;
            let bytes: Vec<u8> = (0..n as u64).map(|o| memory.read_u8(int(0) + o).map_err(err("bcopy")))
                .collect::<Result<_, _>>()?;
            write_bytes(memory, int(1), &bytes)?;
            ok(0)
        }
        "bzero" => { memory.fill(int(0), int(1) as usize, 0).map_err(err("bzero"))?; ok(0) }
        "bcmp" => {
            for o in 0..int(2) {
                let (x, y) = (memory.read_u8(int(0) + o).map_err(err("bcmp"))?, memory.read_u8(int(1) + o).map_err(err("bcmp"))?);
                if x != y { return ok(1); }
            }
            ok(0)
        }
        "strsep" => {
            let location = int(0);
            let current = memory.read_u64(location).map_err(err("strsep"))?;
            if current == 0 { return ok(0); }
            let (text, delims) = (read_cstr(memory, current)?, read_cstr(memory, int(1))?);
            match text.iter().position(|c| delims.contains(c)) {
                Some(i) => {
                    memory.write_u8(current + i as u64, 0).map_err(err("strsep"))?;
                    memory.write_u64(location, current + i as u64 + 1).map_err(err("strsep"))?;
                }
                None => memory.write_u64(location, 0).map_err(err("strsep"))?,
            }
            ok(current)
        }
        "strtok" => {
            let mut state = libc.lock().map_err(|_| "libc lock poisoned")?;
            let start = if int(0) != 0 { int(0) } else { state.strtok_save };
            if start == 0 { return ok(0); }
            let (text, delims) = (read_cstr(memory, start)?, read_cstr(memory, int(1))?);
            let Some(first) = text.iter().position(|c| !delims.contains(c)) else { state.strtok_save = 0; return ok(0) };
            let token_start = start + first as u64;
            match text[first..].iter().position(|c| delims.contains(c)) {
                Some(len) => {
                    memory.write_u8(token_start + len as u64, 0).map_err(err("strtok"))?;
                    state.strtok_save = token_start + len as u64 + 1;
                }
                None => state.strtok_save = 0,
            }
            ok(token_start)
        }
        // ---------------- allocation ----------------
        "aligned_alloc" | "memalign" | "valloc" => {
            let (alignment, size) = match name { "valloc" => (4096, int(0)), _ => (int(0), int(1)) };
            if alignment == 0 || !alignment.is_power_of_two() {
                let mut s = libc.lock().map_err(|_| "libc lock poisoned")?;
                set_errno_pub(&mut s, memory, EINVAL)?;
                return ok(0);
            }
            if alignment <= 16 {
                return match memory.heap_allocate(size as usize) { Ok(b) => ok(b), Err(_) => {
                    let mut s = libc.lock().map_err(|_| "libc lock poisoned")?; set_errno_pub(&mut s, memory, ENOMEM)?; ok(0) } };
            }
            // Over-allocate and align inside the block; the slack is reclaimed with the block.
            match memory.heap_allocate(size as usize + alignment as usize) {
                Ok(block) => ok((block + alignment - 1) & !(alignment - 1)),
                Err(_) => { let mut s = libc.lock().map_err(|_| "libc lock poisoned")?; set_errno_pub(&mut s, memory, ENOMEM)?; ok(0) }
            }
        }
        "malloc_usable_size" => ok(memory.heap_block_size(int(0)).unwrap_or(0) as u64),
        // ---------------- wide strings ----------------
        "wcscpy" => { let s = read_wstr(memory, int(1))?; write_wstr(memory, int(0), &s, true)?; ok(int(0)) }
        "wcsncpy" => {
            let s = read_wstr(memory, int(1))?;
            let n = int(2) as usize;
            let mut out: Vec<u32> = s.into_iter().take(n).collect();
            out.resize(n, 0);
            write_wstr(memory, int(0), &out, false)?;
            ok(int(0))
        }
        "wcscat" => {
            let existing = read_wstr(memory, int(0))?.len() as u64;
            let s = read_wstr(memory, int(1))?;
            write_wstr(memory, int(0) + existing * 4, &s, true)?;
            ok(int(0))
        }
        "wcscmp" | "wcsncmp" => {
            let (a, b) = (read_wstr(memory, int(0))?, read_wstr(memory, int(1))?);
            let limit = if name == "wcsncmp" { int(2) as usize } else { usize::MAX };
            for i in 0..limit.min(a.len().max(b.len()) + 1) {
                let (x, y) = (a.get(i).copied().unwrap_or(0) as i32, b.get(i).copied().unwrap_or(0) as i32);
                if x != y { return ok(if x < y { -1i64 as u64 } else { 1 }); }
                if x == 0 { break; }
            }
            ok(0)
        }
        "wcschr" | "wcsrchr" => {
            let s = read_wstr(memory, int(0))?;
            let target = i32_arg(1) as u32;
            if target == 0 { return ok(int(0) + s.len() as u64 * 4); }
            let found = if name == "wcschr" { s.iter().position(|c| *c == target) } else { s.iter().rposition(|c| *c == target) };
            ok(found.map_or(0, |i| int(0) + i as u64 * 4))
        }
        // ---------------- numeric ----------------
        "labs" | "llabs" => ok((int(0) as i64).wrapping_abs() as u64),
        "div" => {
            let (n, d) = (i32_arg(0), i32_arg(1));
            if d == 0 { return Err("div by zero (SIGFPE)".into()); }
            let (q, r) = (n.wrapping_div(d), n.wrapping_rem(d));
            ok((q as u32 as u64) | ((r as u32 as u64) << 32))
        }
        "atol" => {
            let text = read_cstr(memory, int(0))?;
            let s = String::from_utf8_lossy(&text);
            let t = s.trim_start();
            let end = t.char_indices().find(|(i, c)| !(c.is_ascii_digit() || (*i == 0 && (*c == '-' || *c == '+')))).map_or(t.len(), |(i, _)| i);
            ok(t[..end].parse::<i64>().unwrap_or(0) as u64)
        }
        "strtof" => {
            let text = read_cstr(memory, int(0))?;
            let skip = text.iter().take_while(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)).count();
            let rest = &text[skip..];
            let mut end = 0;
            let mut seen_digit = false;
            let mut i = 0;
            if i < rest.len() && (rest[i] == b'+' || rest[i] == b'-') { i += 1; }
            while i < rest.len() && rest[i].is_ascii_digit() { i += 1; seen_digit = true; }
            if i < rest.len() && rest[i] == b'.' { i += 1; while i < rest.len() && rest[i].is_ascii_digit() { i += 1; seen_digit = true; } }
            if seen_digit {
                end = i;
                if i < rest.len() && (rest[i] | 0x20) == b'e' {
                    let mut j = i + 1;
                    if j < rest.len() && (rest[j] == b'+' || rest[j] == b'-') { j += 1; }
                    let d0 = j;
                    while j < rest.len() && rest[j].is_ascii_digit() { j += 1; }
                    if j > d0 { end = j; }
                }
            }
            let value = if end > 0 { std::str::from_utf8(&rest[..end]).ok().and_then(|t| t.parse::<f32>().ok()).unwrap_or(0.0) } else { 0.0 };
            if int(1) != 0 { memory.write_u64(int(1), int(0) + if end > 0 { (skip + end) as u64 } else { 0 }).map_err(err("strtof"))?; }
            Ok(Ret::F32(value))
        }
        "rand_r" => {
            let mut next = memory.read_u32(int(0)).map_err(err("rand_r"))?;
            // POSIX reference implementation.
            let mut result: u32;
            next = next.wrapping_mul(1103515245).wrapping_add(12345);
            result = (next / 65536) % 2048;
            next = next.wrapping_mul(1103515245).wrapping_add(12345);
            result = (result << 10) ^ ((next / 65536) % 1024);
            next = next.wrapping_mul(1103515245).wrapping_add(12345);
            result = (result << 10) ^ ((next / 65536) % 1024);
            memory.write_u32(int(0), next).map_err(err("rand_r"))?;
            ok(result as u64)
        }
        "srandom" | "srand48" | "srand" => {
            let mut s = libc.lock().map_err(|_| "libc lock poisoned")?;
            let seed = int(0) as u32 as u64;
            s.rand48 = (seed << 16) | 0x330E;
            s.rand48_seeded = true;
            ok(0)
        }
        "lrand48" | "mrand48" | "drand48" | "rand" => {
            let mut s = libc.lock().map_err(|_| "libc lock poisoned")?;
            rand48_seed(&mut s);
            rand48_step(&mut s.rand48);
            let state = s.rand48;
            match name {
                "lrand48" | "rand" => ok(state >> 17),
                "mrand48" => ok((state >> 16) as u32 as i32 as i64 as u64),
                _ => Ok(Ret::F64(state as f64 / (1u64 << 48) as f64)),
            }
        }
        "erand48" => {
            let mut state = 0u64;
            for k in 0..3u64 { state |= (memory.read_u16(int(0) + k * 2).map_err(err("erand48"))? as u64) << (16 * k); }
            rand48_step(&mut state);
            for k in 0..3u64 { memory.write_u16(int(0) + k * 2, (state >> (16 * k)) as u16).map_err(err("erand48"))?; }
            Ok(Ret::F64(state as f64 / (1u64 << 48) as f64))
        }
        // ---------------- libm ----------------
        "acosh" => Ok(Ret::F64(dbl(0).acosh())),
        "asinh" => Ok(Ret::F64(dbl(0).asinh())),
        "atanh" => Ok(Ret::F64(dbl(0).atanh())),
        "sinh" => Ok(Ret::F64(dbl(0).sinh())),
        "acoshf" => Ok(Ret::F32((flt(0) as f64).acosh() as f32)),
        "asinhf" => Ok(Ret::F32((flt(0) as f64).asinh() as f32)),
        "atanhf" => Ok(Ret::F32((flt(0) as f64).atanh() as f32)),
        "coshf" => Ok(Ret::F32((flt(0) as f64).cosh() as f32)),
        "sinhf" => Ok(Ret::F32((flt(0) as f64).sinh() as f32)),
        "tanhf" => Ok(Ret::F32((flt(0) as f64).tanh() as f32)),
        "expm1f" => Ok(Ret::F32((flt(0) as f64).exp_m1() as f32)),
        "log1pf" => Ok(Ret::F32((flt(0) as f64).ln_1p() as f32)),
        "erf" => Ok(Ret::F64(erf64(dbl(0)))),
        "erfc" => Ok(Ret::F64(1.0 - erf64(dbl(0)))),
        "erff" => Ok(Ret::F32(erf64(flt(0) as f64) as f32)),
        "erfcf" => Ok(Ret::F32((1.0 - erf64(flt(0) as f64)) as f32)),
        "nextafter" => Ok(Ret::F64(next_after_f64(dbl(0), dbl(1)))),
        "nextafterf" => Ok(Ret::F32(next_after_f64(flt(0) as f64, flt(1) as f64) as f32)),
        "nanf" => Ok(Ret::F32(f32::NAN)),
        "fegetround" => ok(0),           // FE_TONEAREST, the only mode this runtime uses
        "fesetround" => ok((i32_arg(0) >= 0 && i32_arg(0) <= 4) as u64),
        "fegetenv" | "fesetenv" | "feholdexcept" | "feupdateenv"
        | "feclearexcept" => ok(0),      // the guest FP environment never traps
        "fetestexcept" => ok(0),
        "exp2" => Ok(Ret::F64(dbl(0).exp2())),
        "expm1" => Ok(Ret::F64(dbl(0).exp_m1())),
        "log1p" => Ok(Ret::F64(dbl(0).ln_1p())),
        "trunc" => Ok(Ret::F64(dbl(0).trunc())),
        "cosh" => Ok(Ret::F64(dbl(0).cosh())),
        "tanh" => Ok(Ret::F64(dbl(0).tanh())),
        "nearbyint" | "rint" => Ok(Ret::F64(dbl(0).round_ties_even())),
        "nearbyintf" | "rintf" => Ok(Ret::F32(flt(0).round_ties_even())),
        "lrintf" => ok(flt(0).round_ties_even() as i64 as u64),
        "lroundf" => ok(flt(0).round() as i64 as u64),
        "llround" => ok(dbl(0).round() as i64 as u64),
        "llrint" => ok(dbl(0).round_ties_even() as i64 as u64),
        "exp2f" => Ok(Ret::F32(flt(0).exp2())),
        "fma" => Ok(Ret::F64(dbl(0).mul_add(dbl(1), dbl(2)))),
        "fmaf" => Ok(Ret::F32(flt(0).mul_add(flt(1), flt(2)))),
        "wctype" => {
            let name_bytes = read_cstr(memory, int(0))?;
            let classes = ["alnum", "alpha", "blank", "cntrl", "digit", "graph", "lower", "print", "punct", "space", "upper", "xdigit"];
            let wanted = String::from_utf8_lossy(&name_bytes).into_owned();
            ok(classes.iter().position(|c| *c == wanted).map_or(0, |i| i as u64 + 1))
        }
        "iswctype" => {
            let ch = u32::try_from(i32_arg(0)).ok().and_then(char::from_u32);
            let truth = match int(1) {
                1 => ch.is_some_and(|x| x.is_alphanumeric()),
                2 => ch.is_some_and(|x| x.is_alphabetic()),
                3 => ch.is_some_and(|x| x == ' ' || x == '\t'),
                4 => ch.is_some_and(|x| x.is_control()),
                5 => ch.is_some_and(|x| x.is_ascii_digit()),
                6 => ch.is_some_and(|x| !x.is_control() && !x.is_whitespace()),
                7 => ch.is_some_and(|x| x.is_lowercase()),
                8 => ch.is_some_and(|x| !x.is_control()),
                9 => ch.is_some_and(|x| !x.is_alphanumeric() && !x.is_control() && !x.is_whitespace()),
                10 => ch.is_some_and(|x| x.is_whitespace()),
                11 => ch.is_some_and(|x| x.is_uppercase()),
                12 => ch.is_some_and(|x| x.is_ascii_hexdigit()),
                _ => false,
            };
            ok(truth as u64)
        }
        "wcsftime" => {
            let (capacity, wide_format) = (int(1) as usize, read_wstr(memory, int(2))?);
            let format: Vec<u8> = wide_format.iter().filter_map(|c| u8::try_from(*c).ok()).collect();
            let tm_seconds = read_tm_to_time(memory, int(3))?;
            let text = strftime_format(&format, &tm_from_time(tm_seconds), tm_seconds)?;
            if capacity == 0 || text.len() + 1 > capacity { return ok(0); }
            let wide: Vec<u32> = text.iter().map(|b| *b as u32).collect();
            write_wstr(memory, int(0), &wide, true)?;
            ok(text.len() as u64)
        }
        "copysign" => Ok(Ret::F64(dbl(0).copysign(dbl(1)))),
        "fmin" => Ok(Ret::F64(dbl(0).min(dbl(1)))),
        "fmax" => Ok(Ret::F64(dbl(0).max(dbl(1)))),
        "lround" => ok(dbl(0).round() as i64 as u64),
        "lrint" => ok(dbl(0).round_ties_even() as i64 as u64),
        "log2f" => Ok(Ret::F32(flt(0).log2())),
        "ceilf" => Ok(Ret::F32(flt(0).ceil())),
        "floorf" => Ok(Ret::F32(flt(0).floor())),
        "truncf" => Ok(Ret::F32(flt(0).trunc())),
        "cbrtf" => Ok(Ret::F32(flt(0).cbrt())),
        "hypotf" => Ok(Ret::F32(flt(0).hypot(flt(1)))),
        "copysignf" => Ok(Ret::F32(flt(0).copysign(flt(1)))),
        "fminf" => Ok(Ret::F32(flt(0).min(flt(1)))),
        "fmaxf" => Ok(Ret::F32(flt(0).max(flt(1)))),
        "isnan" => ok(dbl(0).is_nan() as u64),
        "isinf" => ok(if dbl(0).is_infinite() { if dbl(0) > 0.0 { 1 } else { -1i64 as u64 } } else { 0 }),
        "finite" => ok(dbl(0).is_finite() as u64),
        "__isnanf" => ok(flt(0).is_nan() as u64),
        "__isinff" => ok(if flt(0).is_infinite() { if flt(0) > 0.0 { 1 } else { -1i64 as u64 } } else { 0 }),
        "__finitef" => ok(flt(0).is_finite() as u64),
        "modf" => {
            let x = dbl(0);
            let whole = x.trunc();
            memory.write_u64(int(1), whole.to_bits()).map_err(err("modf"))?;
            Ok(Ret::F64(if x.is_infinite() { 0.0f64.copysign(x) } else { (x - whole).copysign(x) }))
        }
        "modff" => {
            let x = flt(0);
            let whole = x.trunc();
            memory.write_u32(int(1), whole.to_bits()).map_err(err("modff"))?;
            Ok(Ret::F32(if x.is_infinite() { 0.0f32.copysign(x) } else { (x - whole).copysign(x) }))
        }
        "frexp" | "frexpf" => {
            let x = if name == "frexp" { dbl(0) } else { flt(0) as f64 };
            let (mantissa, exp) = if x == 0.0 || !x.is_finite() { (x, 0) } else {
                let bits = x.to_bits();
                let raw = ((bits >> 52) & 0x7FF) as i32;
                if raw == 0 { // subnormal: normalise first
                    let scaled = x * (1u64 << 54) as f64;
                    let b = scaled.to_bits();
                    let e = ((b >> 52) & 0x7FF) as i32 - 1022 - 54;
                    (f64::from_bits((b & !(0x7FFu64 << 52)) | (1022u64 << 52)), e)
                } else {
                    (f64::from_bits((bits & !(0x7FFu64 << 52)) | (1022u64 << 52)), raw - 1022)
                }
            };
            memory.write_u32(int(1), exp as u32).map_err(err("frexp"))?;
            if name == "frexp" { Ok(Ret::F64(mantissa)) } else { Ok(Ret::F32(mantissa as f32)) }
        }
        "ldexp" => {
            let (x, e) = (dbl(0), i32_arg(1));
            Ok(Ret::F64(x * 2f64.powi(e.clamp(-2200, 2200).min(1023)) * 2f64.powi((e.clamp(-2200, 2200) - e.clamp(-2200, 2200).min(1023)).max(0))))
        }
        "ldexpf" => Ok(Ret::F32(((flt(0) as f64) * 2f64.powi(i32_arg(1).clamp(-400, 400))) as f32)),
        "sincos" => {
            let x = dbl(0);
            memory.write_u64(int(1), x.sin().to_bits()).map_err(err("sincos"))?;
            memory.write_u64(int(2), x.cos().to_bits()).map_err(err("sincos"))?;
            ok(0)
        }
        "sincosf" => {
            let x = flt(0);
            memory.write_u32(int(1), x.sin().to_bits()).map_err(err("sincosf"))?;
            memory.write_u32(int(2), x.cos().to_bits()).map_err(err("sincosf"))?;
            ok(0)
        }
        // ---------------- network ----------------
        "htons" | "ntohs" => ok((int(0) as u16).swap_bytes() as u64),
        "htonl" | "ntohl" => ok((int(0) as u32).swap_bytes() as u64),
        "inet_pton" => {
            let family = i32_arg(0);
            let text = String::from_utf8_lossy(&read_cstr(memory, int(1))?).into_owned();
            match family {
                2 => match text.parse::<std::net::Ipv4Addr>() {
                    Ok(addr) => { write_bytes(memory, int(2), &addr.octets())?; ok(1) }
                    Err(_) => ok(0),
                },
                10 => match text.parse::<std::net::Ipv6Addr>() {
                    Ok(addr) => { write_bytes(memory, int(2), &addr.octets())?; ok(1) }
                    Err(_) => ok(0),
                },
                _ => ok(-1i64 as u64), // EAFNOSUPPORT
            }
        }
        "inet_ntop" => {
            let family = i32_arg(0);
            let len = if family == 2 { 4 } else { 16 };
            let bytes: Vec<u8> = (0..len as u64).map(|o| memory.read_u8(int(1) + o).map_err(err("inet_ntop"))).collect::<Result<_, _>>()?;
            match inet_ntop_text(family, &bytes) {
                Some(text) if text.len() < int(3) as usize => {
                    write_bytes(memory, int(2), text.as_bytes())?;
                    memory.write_u8(int(2) + text.len() as u64, 0).map_err(err("inet_ntop"))?;
                    ok(int(2))
                }
                _ => ok(0),
            }
        }
        // ---------------- time ----------------
        "gmtime_r" | "localtime_r" => {
            let seconds = memory.read_u64(int(0)).map_err(err("time_t read"))? as i64;
            write_tm(memory, int(1), &tm_from_time(seconds))?;
            ok(int(1))
        }
        "gmtime" | "localtime" => {
            let seconds = memory.read_u64(int(0)).map_err(err("time_t read"))? as i64;
            let mut s = libc.lock().map_err(|_| "libc lock poisoned")?;
            if s.tm_buffer == 0 || memory.read_u32(s.tm_buffer).is_err() {
                s.tm_buffer = memory.heap_allocate(64).map_err(err("tm alloc"))?;
            }
            let buffer = s.tm_buffer;
            drop(s);
            write_tm(memory, buffer, &tm_from_time(seconds))?;
            ok(buffer)
        }
        "mktime" | "timegm" => {
            let seconds = read_tm_to_time(memory, int(0))?;
            write_tm(memory, int(0), &tm_from_time(seconds))?; // normalise like C
            ok(seconds as u64)
        }
        "difftime" => Ok(Ret::F64(int(0) as i64 as f64 - int(1) as i64 as f64)),
        "strftime" => {
            let (capacity, format) = (int(1) as usize, read_cstr(memory, int(2))?);
            let tm_seconds = read_tm_to_time(memory, int(3))?;
            let tm = tm_from_time(tm_seconds);
            let text = strftime_format(&format, &tm, tm_seconds)?;
            if capacity == 0 || text.len() + 1 > capacity { return ok(0); }
            write_bytes(memory, int(0), &text)?;
            memory.write_u8(int(0) + text.len() as u64, 0).map_err(err("strftime"))?;
            ok(text.len() as u64)
        }
        "tzset" => ok(0),
        // ---------------- pthread attributes ----------------
        "pthread_equal" => ok((int(0) == int(1)) as u64),
        "pthread_attr_init" => {
            memory.fill(int(0), 56, 0).map_err(err("pthread_attr_init"))?;
            memory.write_u64(int(0) + 16, 1024 * 1024).map_err(err("pthread_attr_init"))?; // default stack
            memory.write_u64(int(0) + 24, 4096).map_err(err("pthread_attr_init"))?; // default guard size
            ok(0)
        }
        // Bionic pthread_attr_t layout: flags u32 @0, stack_base @8, stack_size @16, guard_size @24,
        // sched_policy i32 @32, sched_priority i32 @36.
        "pthread_attr_getguardsize" => {
            let size = memory.read_u64(int(0) + 24).map_err(err("pthread_attr_getguardsize"))?;
            memory.write_u64(int(1), size).map_err(err("pthread_attr_getguardsize"))?;
            ok(0)
        }
        "pthread_attr_setguardsize" => {
            memory.write_u64(int(0) + 24, int(1)).map_err(err("pthread_attr_setguardsize"))?;
            ok(0)
        }
        "pthread_attr_getstack" => {
            let base = memory.read_u64(int(0) + 8).map_err(err("pthread_attr_getstack"))?;
            let size = memory.read_u64(int(0) + 16).map_err(err("pthread_attr_getstack"))?;
            memory.write_u64(int(1), base).map_err(err("pthread_attr_getstack"))?;
            memory.write_u64(int(2), size).map_err(err("pthread_attr_getstack"))?;
            ok(0)
        }
        "pthread_attr_setstack" => {
            if int(2) < 16 * 1024 { return ok(EINVAL); }
            memory.write_u64(int(0) + 8, int(1)).map_err(err("pthread_attr_setstack"))?;
            memory.write_u64(int(0) + 16, int(2)).map_err(err("pthread_attr_setstack"))?;
            ok(0)
        }
        "pthread_attr_getschedpolicy" => {
            let policy = memory.read_u32(int(0) + 32).map_err(err("pthread_attr_getschedpolicy"))?;
            memory.write_u32(int(1), policy).map_err(err("pthread_attr_getschedpolicy"))?;
            ok(0)
        }
        "pthread_attr_setschedpolicy" => {
            memory.write_u32(int(0) + 32, i32_arg(1) as u32).map_err(err("pthread_attr_setschedpolicy"))?;
            ok(0)
        }
        "pthread_attr_getschedparam" => {
            let priority = memory.read_u32(int(0) + 36).map_err(err("pthread_attr_getschedparam"))?;
            memory.write_u32(int(1), priority).map_err(err("pthread_attr_getschedparam"))?;
            ok(0)
        }
        "pthread_attr_setschedparam" => {
            let priority = memory.read_u32(int(1)).map_err(err("pthread_attr_setschedparam"))?;
            memory.write_u32(int(0) + 36, priority).map_err(err("pthread_attr_setschedparam"))?;
            ok(0)
        }
        "pthread_attr_getscope" => { memory.write_u32(int(1), 0).map_err(err("pthread_attr_getscope"))?; ok(0) } // PTHREAD_SCOPE_SYSTEM
        "pthread_attr_setscope" => ok(if i32_arg(1) == 0 { 0 } else { EINVAL }),
        "pthread_attr_getinheritsched" => { memory.write_u32(int(1), 0).map_err(err("pthread_attr_getinheritsched"))?; ok(0) } // PTHREAD_INHERIT_SCHED
        "pthread_attr_setinheritsched" => ok(if i32_arg(1) == 0 || i32_arg(1) == 1 { 0 } else { EINVAL }),
        "pthread_attr_destroy" => ok(0),
        "pthread_attr_setstacksize" => {
            if int(1) < 16 * 1024 { return ok(EINVAL); }
            memory.write_u64(int(0) + 16, int(1)).map_err(err("pthread_attr_setstacksize"))?;
            ok(0)
        }
        "pthread_attr_getstacksize" => {
            let size = memory.read_u64(int(0) + 16).map_err(err("pthread_attr_getstacksize"))?;
            memory.write_u64(int(1), size).map_err(err("pthread_attr_getstacksize"))?;
            ok(0)
        }
        "pthread_attr_setdetachstate" => {
            if i32_arg(1) != 0 && i32_arg(1) != 1 { return ok(EINVAL); }
            let flags = memory.read_u32(int(0)).map_err(err("pthread_attr_setdetachstate"))?;
            memory.write_u32(int(0), (flags & !1) | i32_arg(1) as u32).map_err(err("pthread_attr_setdetachstate"))?;
            ok(0)
        }
        "pthread_attr_getdetachstate" => {
            let flags = memory.read_u32(int(0)).map_err(err("pthread_attr_getdetachstate"))?;
            memory.write_u32(int(1), flags & 1).map_err(err("pthread_attr_getdetachstate"))?;
            ok(0)
        }
        // ---------------- setjmp / longjmp ----------------
        "setjmp" | "_setjmp" | "sigsetjmp" => { do_setjmp(cpu, memory, int(0))?; ok(0) }
        "longjmp" | "_longjmp" | "siglongjmp" => {
            do_longjmp(cpu, memory, int(0))?;
            let value = i32_arg(1);
            ok(if value == 0 { 1 } else { value as u32 as u64 })
        }
        other => Err(format!("{other} is not a libc_extra function")),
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

    fn put(memory: &mut GuestMemory, text: &str) -> u64 {
        let a = memory.heap_allocate(text.len() + 1).unwrap();
        write_bytes(memory, a, text.as_bytes()).unwrap();
        a
    }

    fn text(memory: &GuestMemory, address: u64) -> String {
        String::from_utf8(read_cstr(memory, address).unwrap()).unwrap()
    }

    fn run(name: &str, args: Vec<Arm64AbiValue>, memory: &mut GuestMemory, state: &SharedLibcState, cpu: &mut Arm64Cpu) -> Ret {
        call(name, cpu, &args, memory, state).unwrap()
    }

    fn ints(values: &[u64]) -> Vec<Arm64AbiValue> { values.iter().map(|v| Arm64AbiValue::Integer(*v)).collect() }
    fn as_int(r: Ret) -> u64 { match r { Ret::Int(v) => v, _ => panic!("not an integer result") } }
    fn as_f64(r: Ret) -> f64 { match r { Ret::F64(v) => v, Ret::F32(v) => v as f64, _ => panic!("not a float result") } }

    #[test]
    fn every_listed_function_is_dispatchable() {
        let (mut memory, state, mut cpu) = setup();
        for (name, args, _) in EXTRA_ABI {
            let values: Vec<Arm64AbiValue> = args.iter().map(|t| match t {
                T::F64 => Arm64AbiValue::Float64(1.5), T::F32 => Arm64AbiValue::Float32(1.5), _ => Arm64AbiValue::Integer(0) }).collect();
            if let Err(message) = call(name, &mut cpu, &values, &mut memory, &state) {
                assert!(!message.contains("not a libc_extra function"), "{name}: {message}");
            }
        }
    }

    #[test]
    fn string_family_matches_c_semantics() {
        let (mut memory, state, mut cpu) = setup();
        let (a, b) = (put(&mut memory, "HeLLo"), put(&mut memory, "hello"));
        assert_eq!(as_int(run("strcasecmp", ints(&[a, b]), &mut memory, &state, &mut cpu)), 0);
        let (x, y) = (put(&mut memory, "abcdef"), put(&mut memory, "xcz"));
        assert_eq!(as_int(run("strpbrk", ints(&[x, y]), &mut memory, &state, &mut cpu)), x + 2);
        assert_eq!(as_int(run("strspn", ints(&[x, put(&mut memory, "abc")]), &mut memory, &state, &mut cpu)), 3);
        assert_eq!(as_int(run("strcspn", ints(&[x, put(&mut memory, "dz")]), &mut memory, &state, &mut cpu)), 3);
        let dst = memory.heap_allocate(8).unwrap();
        assert_eq!(as_int(run("strlcpy", ints(&[dst, x, 4]), &mut memory, &state, &mut cpu)), 6);
        assert_eq!(text(&memory, dst), "abc");
        assert_eq!(as_int(run("strlcat", ints(&[dst, put(&mut memory, "XYZ"), 6]), &mut memory, &state, &mut cpu)), 6);
        assert_eq!(text(&memory, dst), "abcXY");
        let dup = as_int(run("strndup", ints(&[x, 3]), &mut memory, &state, &mut cpu));
        assert_eq!(text(&memory, dup), "abc");
        // strtok across calls and strsep
        let s = put(&mut memory, ",,a,b,,c");
        let delim = put(&mut memory, ",");
        let t1 = as_int(run("strtok", ints(&[s, delim]), &mut memory, &state, &mut cpu));
        let t2 = as_int(run("strtok", ints(&[0, delim]), &mut memory, &state, &mut cpu));
        let t3 = as_int(run("strtok", ints(&[0, delim]), &mut memory, &state, &mut cpu));
        let t4 = as_int(run("strtok", ints(&[0, delim]), &mut memory, &state, &mut cpu));
        assert_eq!((text(&memory, t1), text(&memory, t2), text(&memory, t3), t4), ("a".into(), "b".into(), "c".into(), 0));
        let cursor = memory.heap_allocate(8).unwrap();
        let sep = put(&mut memory, "a::b");
        memory.write_u64(cursor, sep).unwrap();
        let colon = put(&mut memory, ":");
        let p1 = as_int(run("strsep", ints(&[cursor, colon]), &mut memory, &state, &mut cpu));
        let p2 = as_int(run("strsep", ints(&[cursor, colon]), &mut memory, &state, &mut cpu));
        let p3 = as_int(run("strsep", ints(&[cursor, colon]), &mut memory, &state, &mut cpu));
        assert_eq!((text(&memory, p1), text(&memory, p2), text(&memory, p3)), ("a".into(), "".into(), "b".into()));
    }

    #[test]
    fn ctype_and_wide_functions() {
        let (mut memory, state, mut cpu) = setup();
        assert_eq!(as_int(run("toupper", ints(&['q' as u64]), &mut memory, &state, &mut cpu)), 'Q' as u64);
        assert_eq!(as_int(run("isalpha", ints(&['1' as u64]), &mut memory, &state, &mut cpu)), 0);
        assert_eq!(as_int(run("isxdigit", ints(&['f' as u64]), &mut memory, &state, &mut cpu)), 1);
        assert_eq!(as_int(run("iswalpha", ints(&['é' as u64]), &mut memory, &state, &mut cpu)), 1);
        assert_eq!(as_int(run("towupper", ints(&['é' as u64]), &mut memory, &state, &mut cpu)), 'É' as u64);
        let w = memory.heap_allocate(64).unwrap();
        write_wstr(&mut memory, w, &[104, 105, 0x4E2D], true).unwrap();
        let w2 = memory.heap_allocate(64).unwrap();
        run("wcscpy", ints(&[w2, w]), &mut memory, &state, &mut cpu);
        assert_eq!(as_int(run("wcscmp", ints(&[w, w2]), &mut memory, &state, &mut cpu)), 0);
        assert_eq!(as_int(run("wcschr", ints(&[w, 105]), &mut memory, &state, &mut cpu)), w + 4);
    }

    #[test]
    fn math_and_pointer_output_functions() {
        let (mut memory, state, mut cpu) = setup();
        let out = memory.heap_allocate(16).unwrap();
        let frac = as_f64(run("modf", vec![Arm64AbiValue::Float64(-3.75), Arm64AbiValue::Integer(out)], &mut memory, &state, &mut cpu));
        assert_eq!((frac, f64::from_bits(memory.read_u64(out).unwrap())), (-0.75, -3.0));
        let m = as_f64(run("frexp", vec![Arm64AbiValue::Float64(48.0), Arm64AbiValue::Integer(out)], &mut memory, &state, &mut cpu));
        assert_eq!((m, memory.read_u32(out).unwrap() as i32), (0.75, 6));
        let tiny = as_f64(run("frexp", vec![Arm64AbiValue::Float64(5e-324), Arm64AbiValue::Integer(out)], &mut memory, &state, &mut cpu));
        assert_eq!((tiny, memory.read_u32(out).unwrap() as i32), (0.5, -1073));
        assert_eq!(as_f64(run("ldexp", vec![Arm64AbiValue::Float64(0.75), Arm64AbiValue::Integer(6)], &mut memory, &state, &mut cpu)), 48.0);
        let (s, c) = (memory.heap_allocate(8).unwrap(), memory.heap_allocate(8).unwrap());
        run("sincosf", vec![Arm64AbiValue::Float32(0.0), Arm64AbiValue::Integer(s), Arm64AbiValue::Integer(c)], &mut memory, &state, &mut cpu);
        assert_eq!((f32::from_bits(memory.read_u32(s).unwrap()), f32::from_bits(memory.read_u32(c).unwrap())), (0.0, 1.0));
        assert_eq!(as_int(run("lrint", vec![Arm64AbiValue::Float64(2.5)], &mut memory, &state, &mut cpu)), 2, "ties to even");
        assert_eq!(as_int(run("lround", vec![Arm64AbiValue::Float64(2.5)], &mut memory, &state, &mut cpu)), 3, "ties away");
        assert_eq!(as_int(run("isinf", vec![Arm64AbiValue::Float64(f64::NEG_INFINITY)], &mut memory, &state, &mut cpu)) as i64, -1);
    }

    #[test]
    fn rand48_matches_posix_reference_sequence() {
        let (mut memory, state, mut cpu) = setup();
        run("srand48", ints(&[1]), &mut memory, &state, &mut cpu);
        // Reference: X0 = (1<<16)|0x330E, X' = X*0x5DEECE66D + 0xB mod 2^48; lrand48 = X' >> 17.
        let mut x: u64 = (1u64 << 16) | 0x330E;
        for _ in 0..3 {
            x = (x.wrapping_mul(0x5DEECE66D).wrapping_add(0xB)) & 0xFFFF_FFFF_FFFF;
            assert_eq!(as_int(run("lrand48", vec![], &mut memory, &state, &mut cpu)), x >> 17);
        }
        let seed = memory.heap_allocate(8).unwrap();
        memory.write_u32(seed, 1).unwrap();
        // POSIX.1 reference rand_r (three chained LCG steps), seed=1, evaluated independently.
        assert_eq!(as_int(run("rand_r", ints(&[seed]), &mut memory, &state, &mut cpu)), 476707713);
        assert_eq!(memory.read_u32(seed).unwrap(), 662824084);
    }

    #[test]
    fn time_conversions_round_trip_and_format() {
        let (mut memory, state, mut cpu) = setup();
        let t = memory.heap_allocate(8).unwrap();
        memory.write_u64(t, 1_000_000_000).unwrap(); // 2001-09-09 01:46:40 UTC, a Sunday
        let tm = memory.heap_allocate(64).unwrap();
        run("gmtime_r", ints(&[t, tm]), &mut memory, &state, &mut cpu);
        let f = |i: u64| memory.read_u32(tm + i * 4).unwrap() as i32;
        assert_eq!((f(5) + 1900, f(4) + 1, f(3), f(2), f(1), f(0), f(6), f(7)), (2001, 9, 9, 1, 46, 40, 0, 251));
        assert_eq!(as_int(run("timegm", ints(&[tm]), &mut memory, &state, &mut cpu)), 1_000_000_000);
        let (buf, fmt) = (memory.heap_allocate(64).unwrap(), put(&mut memory, "%Y-%m-%d %H:%M:%S %a %b %j %p"));
        let n = as_int(run("strftime", ints(&[buf, 64, fmt, tm]), &mut memory, &state, &mut cpu));
        assert_eq!(text(&memory, buf), "2001-09-09 01:46:40 Sun Sep 252 AM");
        assert_eq!(n as usize, text(&memory, buf).len());
        // normalisation: 32 January -> 1 February
        memory.write_u32(tm + 12, 32).unwrap(); memory.write_u32(tm + 16, 0).unwrap();
        run("mktime", ints(&[tm]), &mut memory, &state, &mut cpu);
        assert_eq!((memory.read_u32(tm + 16).unwrap(), memory.read_u32(tm + 12).unwrap()), (1, 1));
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(tm_from_time(-1).year, 69, "negative times floor correctly");
    }

    #[test]
    fn network_helpers() {
        let (mut memory, state, mut cpu) = setup();
        assert_eq!(as_int(run("htons", ints(&[0x1234]), &mut memory, &state, &mut cpu)), 0x3412);
        assert_eq!(as_int(run("ntohl", ints(&[0x11223344]), &mut memory, &state, &mut cpu)), 0x44332211);
        let (text_in, bin) = (put(&mut memory, "192.168.1.20"), memory.heap_allocate(16).unwrap());
        assert_eq!(as_int(run("inet_pton", ints(&[2, text_in, bin]), &mut memory, &state, &mut cpu)), 1);
        assert_eq!(memory.read_u8(bin).unwrap(), 192);
        let out = memory.heap_allocate(64).unwrap();
        run("inet_ntop", ints(&[2, bin, out, 64]), &mut memory, &state, &mut cpu);
        assert_eq!(text(&memory, out), "192.168.1.20");
        let bad = put(&mut memory, "300.1.1.1");
        assert_eq!(as_int(run("inet_pton", ints(&[2, bad, bin]), &mut memory, &state, &mut cpu)), 0);
    }

    #[test]
    fn setjmp_longjmp_restore_callee_saved_state() {
        let (mut memory, state, mut cpu) = setup();
        let buf = memory.heap_allocate(256).unwrap();
        cpu.sp = 0x1F000; cpu.x[30] = 0x4242; cpu.x[19] = 111; cpu.x[29] = 222; cpu.v[8] = 0x1111_2222_3333_4444;
        assert_eq!(as_int(run("setjmp", ints(&[buf]), &mut memory, &state, &mut cpu)), 0);
        // the code continues, clobbering state ...
        cpu.sp = 0x1E000; cpu.x[30] = 0x9999; cpu.x[19] = 0; cpu.x[29] = 0; cpu.v[8] = 0;
        let v = as_int(run("longjmp", ints(&[buf, 7]), &mut memory, &state, &mut cpu));
        assert_eq!(v, 7);
        assert_eq!((cpu.sp, cpu.x[30], cpu.x[19], cpu.x[29], cpu.v[8] as u64), (0x1F000, 0x4242, 111, 222, 0x1111_2222_3333_4444));
        assert_eq!(as_int(run("longjmp", ints(&[buf, 0]), &mut memory, &state, &mut cpu)), 1, "longjmp(0) returns 1");
        let blank = memory.heap_allocate(256).unwrap();
        assert!(call("longjmp", &mut cpu, &ints(&[blank, 1]), &mut memory, &state).is_err(), "uninitialised jmp_buf fails closed");
    }

    #[test]
    fn allocation_helpers_and_pthread_attributes() {
        let (mut memory, state, mut cpu) = setup();
        let aligned = as_int(run("aligned_alloc", ints(&[256, 100]), &mut memory, &state, &mut cpu));
        assert_eq!(aligned % 256, 0);
        let plain = as_int(run("memalign", ints(&[16, 40]), &mut memory, &state, &mut cpu));
        assert!(as_int(run("malloc_usable_size", ints(&[plain]), &mut memory, &state, &mut cpu)) >= 40);
        let attr = memory.heap_allocate(64).unwrap();
        run("pthread_attr_init", ints(&[attr]), &mut memory, &state, &mut cpu);
        assert_eq!(as_int(run("pthread_attr_setstacksize", ints(&[attr, 4096]), &mut memory, &state, &mut cpu)), EINVAL);
        run("pthread_attr_setstacksize", ints(&[attr, 512 * 1024]), &mut memory, &state, &mut cpu);
        let out = memory.heap_allocate(8).unwrap();
        run("pthread_attr_getstacksize", ints(&[attr, out]), &mut memory, &state, &mut cpu);
        assert_eq!(memory.read_u64(out).unwrap(), 512 * 1024);
        run("pthread_attr_setdetachstate", ints(&[attr, 1]), &mut memory, &state, &mut cpu);
        run("pthread_attr_getdetachstate", ints(&[attr, out]), &mut memory, &state, &mut cpu);
        assert_eq!(memory.read_u32(out).unwrap(), 1);
    }
}
