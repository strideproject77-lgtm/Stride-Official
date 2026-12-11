//! C `sscanf` family over guest memory and AAPCS64 variadic pointer arguments.
//!
//! Supported conversions: `%d %i %u %o %x %X %c %s %[set] %f %e %g %E %G %a(as float) %p %n %%`,
//! assignment suppression `*`, maximum field width, and length modifiers `hh h l ll j z t L`.
//! Behaviour follows C: whitespace in the format skips any input whitespace, `%c`/`%[`/`%n` do not
//! skip whitespace, a matching failure stops the scan and returns the number of assignments made,
//! and input exhaustion before the first conversion returns EOF (-1).

use crate::arm64_guest::{Arm64AbiType as T, Arm64Cpu, GuestMemory};
use crate::printf::{ArgSource, VaListArgs};

pub use crate::printf::CallArgs;

pub const SCANF_ABI: &[(&str, &[T], T)] = &[
    ("sscanf", &[T::Pointer, T::Pointer], T::I32),
    ("__isoc99_sscanf", &[T::Pointer, T::Pointer], T::I32),
    ("vsscanf", &[T::Pointer, T::Pointer, T::Pointer], T::I32),
    ("__isoc99_vsscanf", &[T::Pointer, T::Pointer, T::Pointer], T::I32),
];

pub fn handles(name: &str) -> bool {
    SCANF_ABI.iter().any(|(candidate, _, _)| *candidate == name)
}

fn read_bytes(memory: &GuestMemory, address: u64, max: usize) -> Result<Vec<u8>, String> {
    let length = memory.c_string_length(address).map_err(|e| format!("string read failed: {e:?}"))?;
    if length > max { return Err(format!("string of {length} bytes exceeds the {max} byte limit")); }
    (0..length as u64)
        .map(|offset| memory.read_u8(address + offset).map_err(|e| format!("string read failed: {e:?}")))
        .collect()
}

pub fn call(name: &str, cpu: &Arm64Cpu, memory: &mut GuestMemory) -> Result<u64, String> {
    let input = read_bytes(memory, cpu.x[0], 1 << 20).map_err(|e| format!("{name} input: {e}"))?;
    let format = read_bytes(memory, cpu.x[1], 64 * 1024).map_err(|e| format!("{name} format: {e}"))?;
    let result = if name.contains("vsscanf") {
        scan(&input, &format, &mut VaListArgs::new(cpu.x[2]), memory)?
    } else {
        scan(&input, &format, &mut CallArgs::new(cpu, 2), memory)?
    };
    Ok(result as i64 as u64)
}

#[derive(Clone, Copy, PartialEq)]
enum Size { Char, Short, Int, Long, LongLong, LongDouble }

fn is_space(byte: u8) -> bool { matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c) }

fn store_int(memory: &mut GuestMemory, address: u64, size: Size, value: u64) -> Result<(), String> {
    let result = match size {
        Size::Char => memory.write_u8(address, value as u8),
        Size::Short => memory.write_u16(address, value as u16),
        Size::Int => memory.write_u32(address, value as u32),
        Size::Long | Size::LongLong | Size::LongDouble => memory.write_u64(address, value),
    };
    result.map_err(|e| format!("scanf store failed: {e:?}"))
}

/// Longest prefix of `text` that is a valid decimal/exponent floating literal (also inf/nan).
fn float_prefix(text: &[u8]) -> usize {
    let mut i = 0;
    if i < text.len() && (text[i] == b'+' || text[i] == b'-') { i += 1; }
    let lower: Vec<u8> = text[i..].iter().take(8).map(|b| b.to_ascii_lowercase()).collect();
    if lower.starts_with(b"infinity") { return i + 8; }
    if lower.starts_with(b"inf") || lower.starts_with(b"nan") { return i + 3; }
    let digits_start = i;
    while i < text.len() && text[i].is_ascii_digit() { i += 1; }
    let mut mantissa_digits = i - digits_start;
    if i < text.len() && text[i] == b'.' {
        i += 1;
        let frac = i;
        while i < text.len() && text[i].is_ascii_digit() { i += 1; }
        mantissa_digits += i - frac;
    }
    if mantissa_digits == 0 { return 0; }
    if i < text.len() && (text[i] == b'e' || text[i] == b'E') {
        let mut j = i + 1;
        if j < text.len() && (text[j] == b'+' || text[j] == b'-') { j += 1; }
        let exp_start = j;
        while j < text.len() && text[j].is_ascii_digit() { j += 1; }
        if j > exp_start { i = j; }
    }
    i
}

pub fn scan(
    input: &[u8],
    format: &[u8],
    args: &mut dyn ArgSource,
    memory: &mut GuestMemory,
) -> Result<i32, String> {
    scan_with_cursor(input, format, args, memory).map(|(assigned, _consumed)| assigned)
}

/// Runs the shared scanner and additionally reports how many input bytes it
/// consumed, so stream callers (fscanf) can push the unread tail back.
pub fn scan_with_cursor(
    input: &[u8],
    format: &[u8],
    args: &mut dyn ArgSource,
    memory: &mut GuestMemory,
) -> Result<(i32, usize), String> {
    let mut pos = 0usize;
    let mut f = 0usize;
    let mut assigned = 0i32;
    let mut consumed_any_input_failure = false;
    while f < format.len() {
        let fc = format[f];
        if is_space(fc) {
            while pos < input.len() && is_space(input[pos]) { pos += 1; }
            f += 1;
            continue;
        }
        if fc != b'%' {
            if pos >= input.len() { consumed_any_input_failure = true; break; }
            if input[pos] != fc { break; }
            pos += 1; f += 1;
            continue;
        }
        f += 1;
        if f >= format.len() { break; }
        if format[f] == b'%' {
            while pos < input.len() && is_space(input[pos]) { pos += 1; }
            if pos >= input.len() { consumed_any_input_failure = true; break; }
            if input[pos] != b'%' { break; }
            pos += 1; f += 1;
            continue;
        }
        let suppress = format[f] == b'*';
        if suppress { f += 1; }
        let mut width = 0usize;
        while f < format.len() && format[f].is_ascii_digit() {
            width = width.saturating_mul(10).saturating_add((format[f] - b'0') as usize);
            f += 1;
        }
        let mut size = Size::Int;
        loop {
            match format.get(f) {
                Some(b'h') => { size = if size == Size::Short { Size::Char } else { Size::Short }; f += 1; }
                Some(b'l') => { size = if size == Size::Long { Size::LongLong } else { Size::Long }; f += 1; }
                Some(b'j') | Some(b'z') | Some(b't') => { size = Size::LongLong; f += 1; }
                Some(b'L') => { size = Size::LongDouble; f += 1; }
                _ => break,
            }
        }
        let Some(&conv) = format.get(f) else { break };
        f += 1;
        let limit = |start: usize| if width == 0 { input.len() } else { input.len().min(start.saturating_add(width)) };

        match conv {
            b'n' => {
                if !suppress { let p = args.next_int(memory)?; store_int(memory, p, size, pos as u64)?; }
            }
            b'c' => {
                let count = width.max(1);
                if pos + count > input.len() { consumed_any_input_failure = pos >= input.len(); break; }
                if !suppress {
                    let p = args.next_int(memory)?;
                    for k in 0..count {
                        memory.write_u8(p + k as u64, input[pos + k]).map_err(|e| format!("scanf store failed: {e:?}"))?;
                    }
                    assigned += 1;
                }
                pos += count;
            }
            b's' => {
                while pos < input.len() && is_space(input[pos]) { pos += 1; }
                if pos >= input.len() { consumed_any_input_failure = true; break; }
                let end_limit = limit(pos);
                let mut end = pos;
                while end < end_limit && !is_space(input[end]) { end += 1; }
                if !suppress {
                    let p = args.next_int(memory)?;
                    for (k, byte) in input[pos..end].iter().enumerate() {
                        memory.write_u8(p + k as u64, *byte).map_err(|e| format!("scanf store failed: {e:?}"))?;
                    }
                    memory.write_u8(p + (end - pos) as u64, 0).map_err(|e| format!("scanf store failed: {e:?}"))?;
                    assigned += 1;
                }
                pos = end;
            }
            b'[' => {
                let mut negate = false;
                if format.get(f) == Some(&b'^') { negate = true; f += 1; }
                let mut set = Vec::new();
                if format.get(f) == Some(&b']') { set.push(b']'); f += 1; }
                while f < format.len() && format[f] != b']' {
                    if format[f] == b'-' && !set.is_empty() && f + 1 < format.len() && format[f + 1] != b']' {
                        let low = *set.last().unwrap();
                        let high = format[f + 1];
                        for b in low..=high { set.push(b); }
                        f += 2;
                    } else { set.push(format[f]); f += 1; }
                }
                f += 1; // closing ]
                if pos >= input.len() { consumed_any_input_failure = true; break; }
                let end_limit = limit(pos);
                let mut end = pos;
                while end < end_limit && (set.contains(&input[end]) != negate) { end += 1; }
                if end == pos { break; }
                if !suppress {
                    let p = args.next_int(memory)?;
                    for (k, byte) in input[pos..end].iter().enumerate() {
                        memory.write_u8(p + k as u64, *byte).map_err(|e| format!("scanf store failed: {e:?}"))?;
                    }
                    memory.write_u8(p + (end - pos) as u64, 0).map_err(|e| format!("scanf store failed: {e:?}"))?;
                    assigned += 1;
                }
                pos = end;
            }
            b'd' | b'i' | b'u' | b'o' | b'x' | b'X' | b'p' => {
                while pos < input.len() && is_space(input[pos]) { pos += 1; }
                if pos >= input.len() { consumed_any_input_failure = true; break; }
                let end_limit = limit(pos);
                let mut i = pos;
                let mut negative = false;
                if i < end_limit && (input[i] == b'+' || input[i] == b'-') { negative = input[i] == b'-'; i += 1; }
                let mut base = match conv { b'o' => 8, b'x' | b'X' | b'p' => 16, b'i' => 0, _ => 10 };
                if (base == 0 || base == 16) && i + 1 < end_limit && input[i] == b'0' && (input[i + 1] | 0x20) == b'x' {
                    i += 2; base = 16;
                } else if base == 0 {
                    base = if i < end_limit && input[i] == b'0' { 8 } else { 10 };
                }
                let digit_start = i;
                let mut value: u64 = 0;
                while i < end_limit {
                    let digit = match input[i] {
                        b @ b'0'..=b'9' => (b - b'0') as u32,
                        b @ b'a'..=b'f' => (b - b'a') as u32 + 10,
                        b @ b'A'..=b'F' => (b - b'A') as u32 + 10,
                        _ => break,
                    };
                    if digit >= base { break; }
                    value = value.wrapping_mul(base as u64).wrapping_add(digit as u64);
                    i += 1;
                }
                if i == digit_start { break; }
                if negative { value = value.wrapping_neg(); }
                if !suppress {
                    let p = args.next_int(memory)?;
                    store_int(memory, p, if conv == b'p' { Size::Long } else { size }, value)?;
                    assigned += 1;
                }
                pos = i;
            }
            b'f' | b'F' | b'e' | b'E' | b'g' | b'G' | b'a' | b'A' => {
                while pos < input.len() && is_space(input[pos]) { pos += 1; }
                if pos >= input.len() { consumed_any_input_failure = true; break; }
                let end_limit = limit(pos);
                let length = float_prefix(&input[pos..end_limit]);
                if length == 0 { break; }
                let text = std::str::from_utf8(&input[pos..pos + length]).map_err(|_| "scanf float is not UTF-8")?;
                let value: f64 = text.parse().map_err(|_| format!("scanf could not parse float {text:?}"))?;
                if !suppress {
                    let p = args.next_int(memory)?;
                    match size {
                        Size::Long | Size::LongLong | Size::LongDouble =>
                            memory.write_u64(p, value.to_bits()).map_err(|e| format!("scanf store failed: {e:?}"))?,
                        _ => memory.write_u32(p, (value as f32).to_bits()).map_err(|e| format!("scanf store failed: {e:?}"))?,
                    }
                    assigned += 1;
                }
                pos += length;
            }
            other => return Err(format!("scanf conversion %{} is not supported", other as char)),
        }
    }
    if assigned == 0 && consumed_any_input_failure { Ok((-1, pos)) } else { Ok((assigned, pos)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Argument source that hands out pre-reserved guest addresses.
    struct Slots(Vec<u64>);
    impl ArgSource for Slots {
        fn next_int(&mut self, _: &mut GuestMemory) -> Result<u64, String> { Ok(self.0.remove(0)) }
        fn next_float(&mut self, _: &mut GuestMemory) -> Result<f64, String> { Err("no floats".into()) }
    }

    fn memory() -> GuestMemory { GuestMemory::new(0x1000, 0x4000).unwrap() }

    #[test]
    fn parses_ints_floats_strings_and_hex_with_widths() {
        let mut m = memory();
        let mut a = Slots(vec![0x1000, 0x1010, 0x1020, 0x1040, 0x1050]);
        let n = scan(b"  42 3.5e2 hello 0x1F zz", b"%d %lf %s %i", &mut a, &mut m).unwrap();
        // %d -> 0x1000, %lf -> 0x1010, %s -> 0x1020, %i -> 0x1040
        assert_eq!(n, 4);
        assert_eq!(m.read_u32(0x1000).unwrap(), 42);
        assert_eq!(f64::from_bits(m.read_u64(0x1010).unwrap()), 350.0);
        assert_eq!(m.c_string_length(0x1020).unwrap(), 5);
        assert_eq!(m.read_u32(0x1040).unwrap(), 0x1F);
    }

    #[test]
    fn matching_failure_stops_and_counts_only_completed_assignments() {
        let mut m = memory();
        let mut a = Slots(vec![0x1000, 0x1004]);
        assert_eq!(scan(b"7 x", b"%d %d", &mut a, &mut m).unwrap(), 1);
        assert_eq!(m.read_u32(0x1000).unwrap(), 7);
    }

    #[test]
    fn empty_input_returns_eof_and_suppression_and_sets_work() {
        let mut m = memory();
        let mut a = Slots(vec![0x1000]);
        assert_eq!(scan(b"", b"%d", &mut a, &mut m).unwrap(), -1);
        let mut a = Slots(vec![0x1100, 0x1200]);
        assert_eq!(scan(b"abc123:99", b"%[a-c]%*d:%hhd", &mut a, &mut m).unwrap(), 2);
        assert_eq!(m.read_u8(0x1100).unwrap(), b'a');
        assert_eq!(m.read_u8(0x1102).unwrap(), b'c');
        assert_eq!(m.read_u8(0x1103).unwrap(), 0);
        assert_eq!(m.read_u8(0x1200).unwrap(), 99);
    }

    #[test]
    fn width_limits_and_percent_n_report_consumed_count() {
        let mut m = memory();
        let mut a = Slots(vec![0x1000, 0x1004, 0x1008]);
        assert_eq!(scan(b"12345", b"%2d%3d%n", &mut a, &mut m).unwrap(), 2);
        assert_eq!(m.read_u32(0x1000).unwrap(), 12);
        assert_eq!(m.read_u32(0x1004).unwrap(), 345);
        assert_eq!(m.read_u32(0x1008).unwrap(), 5);
    }
}
