//! C `printf` family over guest memory and AAPCS64 variadic arguments.
//!
//! One formatter serves `sprintf/snprintf/asprintf/printf`, their `v*` and fortified `__*_chk`
//! variants, and `__android_log_print`. Variadic arguments come either from the registers/stack
//! of the call (`...`) or from an AAPCS64 `va_list` in guest memory.
//!
//! Supported: flags `-+ #0`, width/precision (also `*`), length `hh h l ll z t j`, and
//! `d i u x X o c s p f F e E g G %`. `%n` and `%a` are rejected (fail closed) rather than guessed.
//! Output of `printf` has no console: it is line-buffered into the runtime's native log.

use crate::arm64_guest::{Arm64AbiType as T, Arm64Cpu, GuestMemory};
use crate::libc_shim::{LibcState, SharedLibcState};

/// Name, *named* argument classes (variadic part excluded), return class.
pub const PRINTF_ABI: &[(&str, &[T], T)] = &[
    ("sprintf", &[T::Pointer, T::Pointer], T::I32),
    ("snprintf", &[T::Pointer, T::U64, T::Pointer], T::I32),
    ("vsprintf", &[T::Pointer, T::Pointer, T::Pointer], T::I32),
    ("vsnprintf", &[T::Pointer, T::U64, T::Pointer, T::Pointer], T::I32),
    ("asprintf", &[T::Pointer, T::Pointer], T::I32),
    ("vasprintf", &[T::Pointer, T::Pointer, T::Pointer], T::I32),
    ("__sprintf_chk", &[T::Pointer, T::I32, T::U64, T::Pointer], T::I32),
    ("__snprintf_chk", &[T::Pointer, T::U64, T::I32, T::U64, T::Pointer], T::I32),
    ("__vsprintf_chk", &[T::Pointer, T::I32, T::U64, T::Pointer, T::Pointer], T::I32),
    ("__vsnprintf_chk", &[T::Pointer, T::U64, T::I32, T::U64, T::Pointer, T::Pointer], T::I32),
    ("printf", &[T::Pointer], T::I32),
    ("fprintf", &[T::Pointer, T::Pointer], T::I32),
    ("vfprintf", &[T::Pointer, T::Pointer, T::Pointer], T::I32),
    ("__fprintf_chk", &[T::Pointer, T::I32, T::Pointer], T::I32),
    ("__vfprintf_chk", &[T::Pointer, T::I32, T::Pointer, T::Pointer], T::I32),
    ("dprintf", &[T::I32, T::Pointer], T::I32),
    ("vdprintf", &[T::I32, T::Pointer, T::Pointer], T::I32),
    ("vprintf", &[T::Pointer, T::Pointer], T::I32),
    ("__android_log_print", &[T::I32, T::Pointer, T::Pointer], T::I32),
    ("__android_log_vprint", &[T::I32, T::Pointer, T::Pointer, T::Pointer], T::I32),
    ("__android_log_write", &[T::I32, T::Pointer, T::Pointer], T::I32),
];

pub fn handles(name: &str) -> bool {
    PRINTF_ABI.iter().any(|(candidate, _, _)| *candidate == name)
}

/// Reads a NUL-terminated guest string of up to `max` bytes (`read_c_string` itself caps at 4 KiB).
fn read_cstr(memory: &GuestMemory, address: u64, max: usize) -> Result<Vec<u8>, String> {
    let length = memory.c_string_length(address).map_err(|e| format!("string read failed: {e:?}"))?;
    if length > max {
        return Err(format!("string of {length} bytes exceeds the {max} byte limit"));
    }
    (0..length as u64)
        .map(|offset| memory.read_u8(address + offset).map_err(|e| format!("string read failed: {e:?}")))
        .collect()
}

/// Source of the next variadic argument.
pub trait ArgSource {
    fn next_int(&mut self, memory: &mut GuestMemory) -> Result<u64, String>;
    fn next_float(&mut self, memory: &mut GuestMemory) -> Result<f64, String>;
}

/// `...` arguments of the current call: registers first, then the caller's stack.
pub struct CallArgs<'a> {
    cpu: &'a Arm64Cpu,
    gpr: usize,
    simd: usize,
    stack: u64,
}

impl<'a> CallArgs<'a> {
    pub fn new(cpu: &'a Arm64Cpu, named_integers: usize) -> Self {
        Self { cpu, gpr: named_integers, simd: 0, stack: cpu.sp }
    }
    fn pop_stack(&mut self, memory: &GuestMemory) -> Result<u64, String> {
        let value = memory.read_u64(self.stack).map_err(|e| format!("variadic stack read failed: {e:?}"))?;
        self.stack = self.stack.checked_add(8).ok_or("variadic stack overflow")?;
        Ok(value)
    }
}

impl ArgSource for CallArgs<'_> {
    fn next_int(&mut self, memory: &mut GuestMemory) -> Result<u64, String> {
        if self.gpr < 8 {
            self.gpr += 1;
            Ok(self.cpu.x[self.gpr - 1])
        } else {
            self.pop_stack(memory)
        }
    }
    fn next_float(&mut self, memory: &mut GuestMemory) -> Result<f64, String> {
        if self.simd < 8 {
            self.simd += 1;
            Ok(f64::from_bits(self.cpu.v[self.simd - 1] as u64))
        } else {
            Ok(f64::from_bits(self.pop_stack(memory)?))
        }
    }
}

/// AAPCS64 `va_list`: `{ void *stack; void *gr_top; void *vr_top; int gr_offs; int vr_offs; }`.
/// The list is updated in guest memory as arguments are consumed, exactly as `va_arg` does.
pub struct VaListArgs {
    address: u64,
}

impl VaListArgs {
    pub fn new(address: u64) -> Self {
        Self { address }
    }

    fn pop_stack(&self, memory: &mut GuestMemory) -> Result<u64, String> {
        let err = |e| format!("va_list access failed: {e:?}");
        let stack = memory.read_u64(self.address).map_err(err)?;
        let value = memory.read_u64(stack).map_err(err)?;
        memory.write_u64(self.address, stack.checked_add(8).ok_or("va_list stack overflow")?).map_err(err)?;
        Ok(value)
    }
}

impl ArgSource for VaListArgs {
    fn next_int(&mut self, memory: &mut GuestMemory) -> Result<u64, String> {
        let err = |e| format!("va_list access failed: {e:?}");
        let gr_offs = memory.read_u32(self.address + 24).map_err(err)? as i32;
        if gr_offs < 0 {
            let top = memory.read_u64(self.address + 8).map_err(err)?;
            let value = memory.read_u64(top.wrapping_add(gr_offs as i64 as u64)).map_err(err)?;
            memory.write_u32(self.address + 24, (gr_offs + 8) as u32).map_err(err)?;
            Ok(value)
        } else {
            self.pop_stack(memory)
        }
    }
    fn next_float(&mut self, memory: &mut GuestMemory) -> Result<f64, String> {
        let err = |e| format!("va_list access failed: {e:?}");
        let vr_offs = memory.read_u32(self.address + 28).map_err(err)? as i32;
        if vr_offs < 0 {
            let top = memory.read_u64(self.address + 16).map_err(err)?;
            let bits = memory.read_u64(top.wrapping_add(vr_offs as i64 as u64)).map_err(err)?;
            memory.write_u32(self.address + 28, (vr_offs + 16) as u32).map_err(err)?;
            Ok(f64::from_bits(bits))
        } else {
            Ok(f64::from_bits(self.pop_stack(memory)?))
        }
    }
}

#[derive(Default)]
struct Spec {
    minus: bool,
    plus: bool,
    space: bool,
    alt: bool,
    zero: bool,
    width: Option<usize>,
    precision: Option<usize>,
    length: u8, // 0 none, 1 hh, 2 h, 3 l/ll/z/t/j
}

fn pad(out: &mut Vec<u8>, body: &[u8], spec: &Spec, zero_ok: bool) {
    let width = spec.width.unwrap_or(0);
    if body.len() >= width {
        out.extend_from_slice(body);
    } else if spec.minus {
        out.extend_from_slice(body);
        out.extend(std::iter::repeat(b' ').take(width - body.len()));
    } else if spec.zero && zero_ok {
        // Zeros go after any sign / 0x prefix.
        let prefix = if body.starts_with(b"0x") || body.starts_with(b"0X") {
            2
        } else if matches!(body.first(), Some(b'+' | b'-' | b' ')) {
            1
        } else {
            0
        };
        out.extend_from_slice(&body[..prefix]);
        out.extend(std::iter::repeat(b'0').take(width - body.len()));
        out.extend_from_slice(&body[prefix..]);
    } else {
        out.extend(std::iter::repeat(b' ').take(width - body.len()));
        out.extend_from_slice(body);
    }
}

fn format_exponent(value: f64, precision: usize, upper: bool) -> String {
    let raw = format!("{:.*e}", precision, value);
    let (mantissa, exponent) = raw.split_once('e').unwrap_or((&raw, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let marker = if upper { 'E' } else { 'e' };
    format!("{mantissa}{marker}{}{:02}", if exponent < 0 { '-' } else { '+' }, exponent.abs())
}

fn strip_trailing_zeros(text: String) -> String {
    match text.find(|c| c == 'e' || c == 'E') {
        Some(split) => {
            let (mantissa, exponent) = text.split_at(split);
            let mantissa = if mantissa.contains('.') { mantissa.trim_end_matches('0').trim_end_matches('.') } else { mantissa };
            format!("{mantissa}{exponent}")
        }
        None if text.contains('.') => text.trim_end_matches('0').trim_end_matches('.').to_string(),
        None => text,
    }
}

fn format_float(value: f64, conv: u8, spec: &Spec) -> Vec<u8> {
    let upper = conv.is_ascii_uppercase();
    let mut sign = String::new();
    if value.is_sign_negative() && !value.is_nan() {
        sign.push('-');
    } else if spec.plus {
        sign.push('+');
    } else if spec.space {
        sign.push(' ');
    }
    let magnitude = value.abs();
    let text = if magnitude.is_nan() {
        if upper { "NAN".to_string() } else { "nan".to_string() }
    } else if magnitude.is_infinite() {
        if upper { "INF".to_string() } else { "inf".to_string() }
    } else {
        let precision = spec.precision.unwrap_or(6);
        match conv.to_ascii_lowercase() {
            b'f' => {
                let mut text = format!("{:.*}", precision, magnitude);
                if spec.alt && precision == 0 { text.push('.'); }
                text
            }
            b'e' => format_exponent(magnitude, precision, upper),
            _ => {
                let p = if precision == 0 { 1 } else { precision };
                let exponent = if magnitude == 0.0 {
                    0
                } else {
                    let raw = format!("{:.*e}", p - 1, magnitude);
                    raw.split_once('e').and_then(|(_, e)| e.parse::<i32>().ok()).unwrap_or(0)
                };
                let text = if exponent < -4 || exponent >= p as i32 {
                    format_exponent(magnitude, p - 1, upper)
                } else {
                    format!("{:.*}", (p as i32 - 1 - exponent).max(0) as usize, magnitude)
                };
                if spec.alt { text } else { strip_trailing_zeros(text) }
            }
        }
    };
    let mut body = sign.into_bytes();
    body.extend_from_slice(text.as_bytes());
    body
}

fn format_integer(raw: u64, conv: u8, spec: &Spec) -> Vec<u8> {
    let signed = matches!(conv, b'd' | b'i');
    let (negative, magnitude) = if signed {
        let value: i64 = match spec.length {
            1 => raw as i8 as i64,
            2 => raw as i16 as i64,
            3 => raw as i64,
            _ => raw as i32 as i64,
        };
        (value < 0, value.unsigned_abs())
    } else {
        let value = match spec.length {
            1 => raw as u8 as u64,
            2 => raw as u16 as u64,
            3 => raw,
            _ => raw as u32 as u64,
        };
        (false, value)
    };
    let mut digits = match conv {
        b'x' => format!("{magnitude:x}"),
        b'X' => format!("{magnitude:X}"),
        b'o' => format!("{magnitude:o}"),
        _ => magnitude.to_string(),
    };
    if spec.precision == Some(0) && magnitude == 0 {
        digits.clear();
    }
    if let Some(precision) = spec.precision {
        if digits.len() < precision {
            digits = "0".repeat(precision - digits.len()) + &digits;
        }
    }
    if spec.alt && conv == b'o' && !digits.starts_with('0') {
        digits.insert(0, '0');
    }
    let mut body = Vec::new();
    if signed {
        if negative { body.push(b'-'); } else if spec.plus { body.push(b'+'); } else if spec.space { body.push(b' '); }
    }
    if spec.alt && magnitude != 0 && conv == b'x' { body.extend_from_slice(b"0x"); }
    if spec.alt && magnitude != 0 && conv == b'X' { body.extend_from_slice(b"0X"); }
    body.extend_from_slice(digits.as_bytes());
    body
}

/// Formats `format` with arguments from `args`. Returns the full output (never truncated).
pub fn format_c(
    format: &[u8],
    args: &mut dyn ArgSource,
    memory: &mut GuestMemory,
) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(format.len() + 16);
    let mut index = 0;
    while index < format.len() {
        let byte = format[index];
        index += 1;
        if byte != b'%' {
            out.push(byte);
            continue;
        }
        let mut spec = Spec::default();
        while let Some(&flag) = format.get(index) {
            match flag {
                b'-' => spec.minus = true,
                b'+' => spec.plus = true,
                b' ' => spec.space = true,
                b'#' => spec.alt = true,
                b'0' => spec.zero = true,
                _ => break,
            }
            index += 1;
        }
        if format.get(index) == Some(&b'*') {
            index += 1;
            let value = args.next_int(memory)? as i32;
            if value < 0 { spec.minus = true; }
            spec.width = Some(value.unsigned_abs() as usize);
        } else {
            let mut width = None;
            while let Some(d @ b'0'..=b'9') = format.get(index).copied() {
                width = Some(width.unwrap_or(0usize).saturating_mul(10).saturating_add((d - b'0') as usize));
                index += 1;
            }
            spec.width = width;
        }
        if format.get(index) == Some(&b'.') {
            index += 1;
            if format.get(index) == Some(&b'*') {
                index += 1;
                let value = args.next_int(memory)? as i32;
                spec.precision = if value < 0 { None } else { Some(value as usize) };
            } else {
                let mut precision = 0usize;
                while let Some(d @ b'0'..=b'9') = format.get(index).copied() {
                    precision = precision.saturating_mul(10).saturating_add((d - b'0') as usize);
                    index += 1;
                }
                spec.precision = Some(precision);
            }
        }
        if spec.width.map_or(false, |w| w > 1 << 20) || spec.precision.map_or(false, |p| p > 1 << 20) {
            return Err("printf width/precision is unreasonably large".into());
        }
        loop {
            match format.get(index) {
                Some(b'h') => { spec.length = if spec.length == 2 { 1 } else { 2 }; index += 1; }
                Some(b'l' | b'z' | b't' | b'j' | b'q') => { spec.length = 3; index += 1; }
                _ => break,
            }
        }
        let Some(&conv) = format.get(index) else {
            return Err("printf format ends inside a conversion".into());
        };
        index += 1;
        match conv {
            b'%' => out.push(b'%'),
            b'd' | b'i' | b'u' | b'x' | b'X' | b'o' => {
                let raw = args.next_int(memory)?;
                let body = format_integer(raw, conv, &spec);
                pad(&mut out, &body, &spec, spec.precision.is_none());
            }
            b'c' => {
                let value = args.next_int(memory)? as u8;
                pad(&mut out, &[value], &spec, false);
            }
            b's' => {
                let pointer = args.next_int(memory)?;
                let text = if pointer == 0 {
                    b"(null)".to_vec()
                } else {
                    let mut text = read_cstr(memory, pointer, 1 << 20)
                        .map_err(|e| format!("printf %s: {e}"))?;
                    if let Some(limit) = spec.precision { text.truncate(limit); }
                    text
                };
                pad(&mut out, &text, &spec, false);
            }
            b'p' => {
                let pointer = args.next_int(memory)?;
                let body = if pointer == 0 { b"(null)".to_vec() } else { format!("0x{pointer:x}").into_bytes() };
                pad(&mut out, &body, &spec, false);
            }
            b'f' | b'F' | b'e' | b'E' | b'g' | b'G' => {
                let value = args.next_float(memory)?;
                let finite = value.is_finite();
                let body = format_float(value, conv, &spec);
                pad(&mut out, &body, &spec, finite);
            }
            b'n' | b'a' | b'A' => {
                return Err(format!("printf conversion %{} is not supported", conv as char));
            }
            other => return Err(format!("printf conversion %{} is not recognised", other as char)),
        }
        if out.len() > 4 * 1024 * 1024 {
            return Err("printf output exceeds 4 MiB".into());
        }
    }
    Ok(out)
}

fn push_log_line(state: &mut LibcState, line: String) {
    state.push_log(line);
}

/// Writes `text` into `buffer` as `snprintf` does (`capacity` bytes including the NUL) and
/// returns the length the full output would have had.
fn store_truncated(memory: &mut GuestMemory, buffer: u64, capacity: u64, text: &[u8]) -> Result<u64, String> {
    if capacity > 0 && buffer != 0 {
        let writable = (capacity - 1).min(text.len() as u64) as usize;
        for (offset, byte) in text[..writable].iter().enumerate() {
            memory.write_u8(buffer + offset as u64, *byte).map_err(|e| format!("snprintf write failed: {e:?}"))?;
        }
        memory.write_u8(buffer + writable as u64, 0).map_err(|e| format!("snprintf write failed: {e:?}"))?;
    }
    Ok(text.len() as u64)
}

fn store_unbounded(memory: &mut GuestMemory, buffer: u64, text: &[u8]) -> Result<u64, String> {
    store_truncated(memory, buffer, text.len() as u64 + 1, text)
}

/// Executes one printf-family call. The result is the raw integer return value.
pub fn call(
    name: &str,
    cpu: &Arm64Cpu,
    memory: &mut GuestMemory,
    libc: &SharedLibcState,
) -> Result<u64, String> {
    let x = |index: usize| cpu.x[index];
    // (format pointer register index, number of named integer registers, va_list register index)
    let (fmt, named, va): (u64, usize, Option<u64>) = match name {
        "sprintf" => (x(1), 2, None),
        "snprintf" => (x(2), 3, None),
        "vsprintf" => (x(1), 2, Some(x(2))),
        "vsnprintf" => (x(2), 3, Some(x(3))),
        "asprintf" => (x(1), 2, None),
        "vasprintf" => (x(1), 2, Some(x(2))),
        "__sprintf_chk" => (x(3), 4, None),
        "__snprintf_chk" => (x(4), 5, None),
        "__vsprintf_chk" => (x(3), 4, Some(x(4))),
        "__vsnprintf_chk" => (x(4), 5, Some(x(5))),
        "printf" => (x(0), 1, None),
        "fprintf" => (x(1), 2, None),
        "vfprintf" => (x(1), 2, Some(x(2))),
        "__fprintf_chk" => (x(2), 3, None),
        "__vfprintf_chk" => (x(2), 3, Some(x(3))),
        "dprintf" => (x(1), 2, None),
        "vdprintf" => (x(1), 2, Some(x(2))),
        "vprintf" => (x(0), 1, Some(x(1))),
        "__android_log_print" => (x(2), 3, None),
        "__android_log_vprint" => (x(2), 3, Some(x(3))),
        "__android_log_write" => (0, 3, None),
        other => return Err(format!("{other} is not a printf-family function")),
    };

    let output = if name == "__android_log_write" {
        if x(2) == 0 { Vec::new() } else { read_cstr(memory, x(2), 64 * 1024).map_err(|e| format!("{name} text: {e}"))? }
    } else {
        if fmt == 0 {
            return Err(format!("{name} received a null format string"));
        }
        let format = read_cstr(memory, fmt, 64 * 1024).map_err(|e| format!("{name} format: {e}"))?;
        match va {
            Some(list) => format_c(&format, &mut VaListArgs::new(list), memory)?,
            None => format_c(&format, &mut CallArgs::new(cpu, named), memory)?,
        }
    };

    let mut state = libc.lock().map_err(|_| "libc state lock poisoned".to_string())?;
    match name {
        "sprintf" | "vsprintf" => store_unbounded(memory, x(0), &output),
        "__sprintf_chk" | "__vsprintf_chk" => {
            if output.len() as u64 + 1 > x(2) {
                return Err(format!("FORTIFY: {name} overflows a buffer of {} bytes", x(2)));
            }
            store_unbounded(memory, x(0), &output)
        }
        "snprintf" | "vsnprintf" => store_truncated(memory, x(0), x(1), &output),
        "__snprintf_chk" | "__vsnprintf_chk" => {
            if x(1) > x(3) {
                return Err(format!("FORTIFY: {name} size {} exceeds the buffer of {} bytes", x(1), x(3)));
            }
            store_truncated(memory, x(0), x(1), &output)
        }
        "asprintf" | "vasprintf" => {
            let block = match memory.heap_allocate(output.len() + 1) {
                Ok(block) => block,
                // glibc/bionic return -1 here; the guest sees the failure through the return value.
                Err(_) => return Ok(u64::MAX),
            };
            store_unbounded(memory, block, &output)?;
            memory.write_u64(x(0), block).map_err(|e| format!("{name} write failed: {e:?}"))?;
            Ok(output.len() as u64)
        }
        "fprintf" | "vfprintf" | "__fprintf_chk" | "__vfprintf_chk" => {
            if !crate::libc_stdio::write_stream(&mut state, memory, x(0), &output)? { return Ok(u64::MAX); }
            Ok(output.len() as u64)
        }
        "dprintf" | "vdprintf" => {
            let scratch = memory.heap_allocate(output.len().max(1)).map_err(|e| format!("{name} buffer: {e:?}"))?;
            memory.write_bytes(scratch, &output).map_err(|e| format!("{name} buffer write: {e:?}"))?;
            let written = crate::libc_fs::call("write", &[x(0), scratch, output.len() as u64], memory, &mut state);
            let _ = memory.heap_free(scratch);
            Ok(if written? == output.len() as u64 { output.len() as u64 } else { u64::MAX })
        }
        "printf" | "vprintf" => {
            state.stdout_pending.extend_from_slice(&output);
            while let Some(newline) = state.stdout_pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = state.stdout_pending.drain(..=newline).collect();
                push_log_line(&mut state, format!("[stdout] {}", String::from_utf8_lossy(&line[..line.len() - 1])));
            }
            Ok(output.len() as u64)
        }
        _ => {
            // Android log: priority 2..7, tag, message.
            let priority = x(0) as i32;
            if !(2..=7).contains(&priority) || x(1) == 0 {
                return Ok(u64::MAX);
            }
            let tag = memory.read_c_string(x(1), 4096).map_err(|e| format!("{name} tag read failed: {e:?}"))?;
            let letter = ['?', '?', 'V', 'D', 'I', 'W', 'E', 'F'][priority as usize];
            push_log_line(
                &mut state,
                format!("[{letter}/{}] {}", String::from_utf8_lossy(&tag), String::from_utf8_lossy(&output)),
            );
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Fixed {
        ints: Vec<u64>,
        floats: Vec<f64>,
    }
    impl ArgSource for Fixed {
        fn next_int(&mut self, _m: &mut GuestMemory) -> Result<u64, String> {
            if self.ints.is_empty() { Err("no more integer args".into()) } else { Ok(self.ints.remove(0)) }
        }
        fn next_float(&mut self, _m: &mut GuestMemory) -> Result<f64, String> {
            if self.floats.is_empty() { Err("no more float args".into()) } else { Ok(self.floats.remove(0)) }
        }
    }

    fn memory() -> GuestMemory {
        let mut memory = GuestMemory::new(0x1000, 128).unwrap();
        memory.configure_heap(16384).unwrap();
        memory
    }

    fn put(memory: &mut GuestMemory, text: &str) -> u64 {
        let address = memory.heap_allocate(text.len() + 1).unwrap();
        for (i, byte) in text.bytes().enumerate() {
            memory.write_u8(address + i as u64, byte).unwrap();
        }
        address
    }

    fn fmt(format: &str, ints: &[u64], floats: &[f64]) -> String {
        let mut memory = memory();
        let mut args = Fixed { ints: ints.to_vec(), floats: floats.to_vec() };
        String::from_utf8(format_c(format.as_bytes(), &mut args, &mut memory).unwrap()).unwrap()
    }

    #[test]
    fn integers_follow_c_rules() {
        assert_eq!(fmt("%d|%5d|%-5d|%05d|%+d|% d", &[42, 42, 42, 42, 42, 42], &[]), "42|   42|42   |00042|+42| 42");
        assert_eq!(fmt("%d %i", &[(-7i32) as u32 as u64, (-8i64) as u64], &[]), "-7 -8");
        assert_eq!(fmt("%u", &[(-1i32) as u32 as u64], &[]), "4294967295");
        assert_eq!(fmt("%ld %lld %zu", &[(-1i64) as u64, i64::MAX as u64, 7], &[]), "-1 9223372036854775807 7");
        assert_eq!(fmt("%x %X %#x %#o %o", &[255, 255, 255, 8, 8], &[]), "ff FF 0xff 010 10");
        assert_eq!(fmt("%hhd %hd", &[0x1ff, 0x1ffff], &[]), "-1 -1");
        assert_eq!(fmt("%.5d|%8.3d|%.0d", &[42, 7, 0], &[]), "00042|     007|");
        assert_eq!(fmt("%*d|%-*d|%.*d", &[5, 1, 5, 2, 3, 4], &[]), "    1|2    |004");
    }

    #[test]
    fn strings_chars_pointers_and_percent() {
        let mut memory = memory();
        let hello = put(&mut memory, "hello");
        let mut args = Fixed { ints: vec![hello, hello, 0, b'x' as u64, 0x1234], floats: vec![] };
        let out = format_c(b"%s|%8s|%-8s|%.2s|%s|%c|%%|%p", &mut Fixed { ints: vec![hello, hello, hello, hello, 0, b'x' as u64, 0x1234], floats: vec![] }, &mut memory).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "hello|   hello|hello   |he|(null)|x|%|0x1234");
        let _ = &mut args;
    }

    #[test]
    fn floats_cover_f_e_g_and_special_values() {
        assert_eq!(fmt("%f", &[], &[3.14159265]), "3.141593");
        assert_eq!(fmt("%.2f|%8.3f|%-8.1f|%08.2f", &[], &[2.0, 3.14159, 2.55, -1.5]), "2.00|   3.142|2.5     |-0001.50");
        assert_eq!(fmt("%e", &[], &[12345.678]), "1.234568e+04");
        assert_eq!(fmt("%E", &[], &[0.00012]), "1.200000E-04");
        assert_eq!(fmt("%g|%g|%g|%g", &[], &[100000.0, 1000000.0, 0.0001, 0.00001]), "100000|1e+06|0.0001|1e-05");
        assert_eq!(fmt("%g|%.3g|%g", &[], &[1.5, 3.14159, 0.0]), "1.5|3.14|0");
        assert_eq!(fmt("%f|%f|%F", &[], &[f64::INFINITY, f64::NAN, f64::NEG_INFINITY]), "inf|nan|-INF");
        assert_eq!(fmt("%+.1f", &[], &[2.0]), "+2.0");
    }

    #[test]
    fn unsupported_or_malformed_conversions_fail_closed() {
        let mut memory = memory();
        let mut args = Fixed { ints: vec![0], floats: vec![] };
        assert!(format_c(b"%n", &mut args, &mut memory).is_err());
        assert!(format_c(b"%", &mut args, &mut memory).is_err());
        assert!(format_c(b"%q", &mut args, &mut memory).is_err());
        assert!(format_c(b"%9999999d", &mut args, &mut memory).is_err());
        assert!(format_c(b"%d", &mut Fixed { ints: vec![], floats: vec![] }, &mut memory).is_err());
    }

    fn state() -> SharedLibcState {
        Mutex::new(LibcState::default())
    }

    #[test]
    fn snprintf_reads_register_arguments_and_truncates_like_libc() {
        let mut memory = memory();
        let state = state();
        let buffer = memory.heap_allocate(32).unwrap();
        let format = put(&mut memory, "n=%d s=%s f=%.1f");
        let word = put(&mut memory, "ab");
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = buffer;
        cpu.x[1] = 10;
        cpu.x[2] = format;
        cpu.x[3] = 5;
        cpu.x[4] = word;
        cpu.v[0] = 2.5f64.to_bits() as u128;
        let needed = call("snprintf", &cpu, &mut memory, &state).unwrap();
        assert_eq!(needed, "n=5 s=ab f=2.5".len() as u64, "returns the untruncated length");
        assert_eq!(memory.read_c_string(buffer, 64).unwrap(), b"n=5 s=ab ");
        cpu.x[1] = 0;
        cpu.x[0] = 0;
        assert_eq!(call("snprintf", &cpu, &mut memory, &state).unwrap(), 14, "size 0 only measures");
    }

    #[test]
    fn variadic_arguments_overflow_to_the_stack_after_eight_registers() {
        let mut memory = memory();
        let state = state();
        let buffer = memory.heap_allocate(64).unwrap();
        let format = put(&mut memory, "%d %d %d %d %d %d %d %d");
        let stack = memory.heap_allocate(32).unwrap();
        memory.write_u64(stack, 7).unwrap();
        memory.write_u64(stack + 8, 8).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = buffer;
        cpu.x[1] = format;
        for i in 2..8 { cpu.x[i] = (i as u64) - 1; } // 1..=6
        cpu.sp = stack;
        call("sprintf", &cpu, &mut memory, &state).unwrap();
        assert_eq!(memory.read_c_string(buffer, 64).unwrap(), b"1 2 3 4 5 6 7 8");
    }

    #[test]
    fn va_list_arguments_are_consumed_and_the_list_is_advanced() {
        let mut memory = memory();
        let state = state();
        let buffer = memory.heap_allocate(64).unwrap();
        let format = put(&mut memory, "%d,%d,%.1f");
        // Register save area: x-regs at gr_top-16.. ; v-regs at vr_top-32..
        let gr_area = memory.heap_allocate(32).unwrap();
        memory.write_u64(gr_area, 11).unwrap();
        memory.write_u64(gr_area + 8, 22).unwrap();
        let vr_area = memory.heap_allocate(32).unwrap();
        memory.write_u64(vr_area, 1.5f64.to_bits()).unwrap();
        let list = memory.heap_allocate(32).unwrap();
        memory.write_u64(list, 0).unwrap();
        memory.write_u64(list + 8, gr_area + 16).unwrap();
        memory.write_u64(list + 16, vr_area + 16).unwrap();
        memory.write_u32(list + 24, (-16i32) as u32).unwrap();
        memory.write_u32(list + 28, (-16i32) as u32).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = buffer;
        cpu.x[1] = 64;
        cpu.x[2] = format;
        cpu.x[3] = list;
        call("vsnprintf", &cpu, &mut memory, &state).unwrap();
        assert_eq!(memory.read_c_string(buffer, 64).unwrap(), b"11,22,1.5");
        assert_eq!(memory.read_u32(list + 24).unwrap() as i32, 0, "gr_offs advanced by two slots");
        assert_eq!(memory.read_u32(list + 28).unwrap() as i32, 0, "vr_offs advanced by one slot");
    }

    #[test]
    fn fortified_variants_reject_overflowing_buffers() {
        let mut memory = memory();
        let state = state();
        let buffer = memory.heap_allocate(16).unwrap();
        let format = put(&mut memory, "%s");
        let long = put(&mut memory, "0123456789abcdef");
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = buffer;
        cpu.x[1] = 1;
        cpu.x[2] = 8; // object size
        cpu.x[3] = format;
        cpu.x[4] = long;
        assert!(call("__sprintf_chk", &cpu, &mut memory, &state).is_err());
        cpu.x[2] = 64;
        assert_eq!(call("__sprintf_chk", &cpu, &mut memory, &state).unwrap(), 16);
    }

    #[test]
    fn asprintf_allocates_in_the_guest_heap() {
        let mut memory = memory();
        let state = state();
        let out = memory.heap_allocate(8).unwrap();
        let format = put(&mut memory, "v%d");
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = out;
        cpu.x[1] = format;
        cpu.x[2] = 9;
        assert_eq!(call("asprintf", &cpu, &mut memory, &state).unwrap(), 2);
        let block = memory.read_u64(out).unwrap();
        assert_eq!(memory.read_c_string(block, 16).unwrap(), b"v9");
    }

    #[test]
    fn android_log_and_printf_are_captured_not_dropped() {
        let mut memory = memory();
        let state = state();
        let tag = put(&mut memory, "Game");
        let format = put(&mut memory, "level %d");
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 4;
        cpu.x[1] = tag;
        cpu.x[2] = format;
        cpu.x[3] = 3;
        call("__android_log_print", &cpu, &mut memory, &state).unwrap();
        let text = put(&mut memory, "plain");
        cpu.x[0] = 6;
        cpu.x[2] = text;
        call("__android_log_write", &cpu, &mut memory, &state).unwrap();
        let line = put(&mut memory, "out:%d\npart");
        cpu.x[0] = line;
        cpu.x[1] = 1;
        call("printf", &cpu, &mut memory, &state).unwrap();
        let lines: Vec<String> = state.lock().unwrap().log_lines.iter().cloned().collect();
        assert_eq!(lines, vec!["[I/Game] level 3", "[E/Game] plain", "[stdout] out:1"]);
        assert_eq!(state.lock().unwrap().stdout_pending, b"part");
        cpu.x[0] = 1;
        assert_eq!(call("__android_log_write", &cpu, &mut memory, &state).unwrap(), u64::MAX, "invalid priority");
    }
}
