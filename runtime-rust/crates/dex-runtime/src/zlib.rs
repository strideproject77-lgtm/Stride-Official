//! Real zlib for guest libraries (`deflate*`, `inflate*`, `compress`, `uncompress`, `crc32`, `adler32`).
//!
//! Semantics and honest limits:
//! - `inflate` is a complete RFC 1950/1951/1952 decoder (stored, fixed and dynamic blocks, zlib, gzip
//!   or raw framing). Input is buffered per stream and the decode is retried when more input arrives.
//! - `deflate` emits valid zlib/gzip/raw streams. `Z_FINISH` produces a fixed-Huffman LZ77 block
//!   (real compression, not the maximum ratio zlib reaches); level 0 and sync/full flushes use stored
//!   blocks. Dictionaries (`deflateSetDictionary`) are not supported.
//! - Stream state lives on the host, keyed by the guest `z_stream` address.

use crate::arm64_guest::{Arm64AbiType as T, Arm64AbiValue, GuestMemory};
use crate::libc_extra::Ret;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

const Z_OK: i32 = 0;
const Z_STREAM_END: i32 = 1;
const Z_STREAM_ERROR: i32 = -2;
const Z_DATA_ERROR: i32 = -3;
const Z_MEM_ERROR: i32 = -4;
const Z_BUF_ERROR: i32 = -5;
const Z_VERSION_ERROR: i32 = -6;
const Z_FINISH: i32 = 4;
const Z_NO_FLUSH: i32 = 0;

const P: T = T::Pointer;
const I: T = T::I32;
const U: T = T::U64;

pub const ZLIB_ABI: &[(&str, &[T], T)] = &[
    ("zlibVersion", &[], P), ("zError", &[I], P),
    ("crc32", &[U, P, T::U32], U), ("adler32", &[U, P, T::U32], U),
    ("compressBound", &[U], U), ("compress", &[P, P, P, U], I), ("compress2", &[P, P, P, U, I], I),
    ("uncompress", &[P, P, P, U], I),
    ("deflateInit_", &[P, I, P, I], I), ("deflateInit2_", &[P, I, I, I, I, I, P, I], I),
    ("deflate", &[P, I], I), ("deflateEnd", &[P], I), ("deflateReset", &[P], I),
    ("inflateInit_", &[P, P, I], I), ("inflateInit2_", &[P, I, P, I], I),
    ("inflate", &[P, I], I), ("inflateEnd", &[P], I), ("inflateReset", &[P], I),
];

pub fn handles(name: &str) -> bool { ZLIB_ABI.iter().any(|(n, _, _)| *n == name) }

// ---------------------------------------------------------------- checksums

pub fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut t = [0u32; 256];
        for (n, slot) in t.iter_mut().enumerate() {
            let mut c = n as u32;
            for _ in 0..8 { c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 }; }
            *slot = c;
        }
        t
    });
    crc = !crc;
    for &b in data { crc = table[((crc ^ b as u32) & 0xFF) as usize] ^ (crc >> 8); }
    !crc
}

pub fn adler32_update(adler: u32, data: &[u8]) -> u32 {
    let (mut a, mut b) = (adler & 0xFFFF, adler >> 16);
    for chunk in data.chunks(5552) {
        for &x in chunk { a += x as u32; b += a; }
        a %= 65521; b %= 65521;
    }
    (b << 16) | a
}

// ---------------------------------------------------------------- inflate

#[derive(Debug, PartialEq)]
pub enum InflateError { NeedMore, Data(&'static str) }

struct Bits<'a> { data: &'a [u8], pos: usize, bit: u32, count: u32 }

impl<'a> Bits<'a> {
    fn need(&mut self, n: u32) -> Result<u32, InflateError> {
        while self.count < n {
            let byte = *self.data.get(self.pos).ok_or(InflateError::NeedMore)?;
            self.pos += 1;
            self.bit |= (byte as u32) << self.count;
            self.count += 8;
        }
        let value = if n == 0 { 0 } else { self.bit & ((1u32 << n) - 1) };
        self.bit = if n >= 32 { 0 } else { self.bit >> n };
        self.count -= n;
        Ok(value)
    }
}

struct Huffman { counts: [u16; 16], symbols: Vec<u16> }

impl Huffman {
    fn new(lengths: &[u8]) -> Result<Self, InflateError> {
        let mut counts = [0u16; 16];
        for &l in lengths { counts[l as usize] += 1; }
        let mut left: i32 = 1;
        for len in 1..16 {
            left <<= 1;
            left -= counts[len] as i32;
            if left < 0 { return Err(InflateError::Data("over-subscribed code")); }
        }
        let mut offsets = [0u16; 16];
        for len in 1..15 { offsets[len + 1] = offsets[len] + counts[len]; }
        let mut symbols = vec![0u16; lengths.len()];
        for (symbol, &l) in lengths.iter().enumerate() {
            if l != 0 { symbols[offsets[l as usize] as usize] = symbol as u16; offsets[l as usize] += 1; }
        }
        Ok(Self { counts, symbols })
    }

    fn decode(&self, bits: &mut Bits) -> Result<u16, InflateError> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= bits.need(1)? as i32;
            let count = self.counts[len] as i32;
            if code - count < first { return Ok(self.symbols[(index + (code - first)) as usize]); }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err(InflateError::Data("invalid Huffman code"))
    }
}

const LEN_BASE: [u16; 29] = [3,4,5,6,7,8,9,10,11,13,15,17,19,23,27,31,35,43,51,59,67,83,99,115,131,163,195,227,258];
const LEN_EXTRA: [u8; 29] = [0,0,0,0,0,0,0,0,1,1,1,1,2,2,2,2,3,3,3,3,4,4,4,4,5,5,5,5,0];
const DIST_BASE: [u16; 30] = [1,2,3,4,5,7,9,13,17,25,33,49,65,97,129,193,257,385,513,769,1025,1537,2049,3073,4097,6145,8193,12289,16385,24577];
const DIST_EXTRA: [u8; 30] = [0,0,0,0,1,1,2,2,3,3,4,4,5,5,6,6,7,7,8,8,9,9,10,10,11,11,12,12,13,13];

fn fixed_tables() -> (Huffman, Huffman) {
    let mut l = [0u8; 288];
    for (i, v) in l.iter_mut().enumerate() { *v = if i < 144 { 8 } else if i < 256 { 9 } else if i < 280 { 7 } else { 8 }; }
    (Huffman::new(&l).unwrap(), Huffman::new(&[5u8; 30]).unwrap())
}

fn inflate_codes(bits: &mut Bits, out: &mut Vec<u8>, lit: &Huffman, dist: &Huffman) -> Result<(), InflateError> {
    loop {
        let symbol = lit.decode(bits)? as usize;
        if symbol < 256 { out.push(symbol as u8); }
        else if symbol == 256 { return Ok(()); }
        else {
            let s = symbol - 257;
            if s >= 29 { return Err(InflateError::Data("invalid length symbol")); }
            let len = LEN_BASE[s] as usize + bits.need(LEN_EXTRA[s] as u32)? as usize;
            let d = dist.decode(bits)? as usize;
            if d >= 30 { return Err(InflateError::Data("invalid distance symbol")); }
            let distance = DIST_BASE[d] as usize + bits.need(DIST_EXTRA[d] as u32)? as usize;
            if distance > out.len() { return Err(InflateError::Data("distance too far back")); }
            for _ in 0..len { let b = out[out.len() - distance]; out.push(b); }
        }
    }
}

/// Decodes a raw DEFLATE stream; returns the number of input bytes consumed.
pub fn inflate_raw(data: &[u8], out: &mut Vec<u8>) -> Result<usize, InflateError> {
    let mut bits = Bits { data, pos: 0, bit: 0, count: 0 };
    loop {
        let last = bits.need(1)?;
        match bits.need(2)? {
            0 => {
                bits.bit = 0; bits.count = 0; // discard bits to the byte boundary
                let len = bits.need(16)? as usize;
                let nlen = bits.need(16)? as usize;
                if len != (!nlen & 0xFFFF) { return Err(InflateError::Data("stored length mismatch")); }
                let end = bits.pos.checked_add(len).ok_or(InflateError::Data("overflow"))?;
                if end > data.len() { return Err(InflateError::NeedMore); }
                out.extend_from_slice(&data[bits.pos..end]);
                bits.pos = end;
            }
            1 => { let (l, d) = fixed_tables(); inflate_codes(&mut bits, out, &l, &d)?; }
            2 => {
                let nlen = bits.need(5)? as usize + 257;
                let ndist = bits.need(5)? as usize + 1;
                let ncode = bits.need(4)? as usize + 4;
                if nlen > 286 || ndist > 30 { return Err(InflateError::Data("too many codes")); }
                const ORDER: [usize; 19] = [16,17,18,0,8,7,9,6,10,5,11,4,12,3,13,2,14,1,15];
                let mut lengths = [0u8; 320];
                for &o in ORDER.iter().take(ncode) { lengths[o] = bits.need(3)? as u8; }
                let code_table = Huffman::new(&lengths[..19])?;
                let mut index = 0;
                let mut all = [0u8; 320];
                while index < nlen + ndist {
                    let symbol = code_table.decode(&mut bits)?;
                    if symbol < 16 { all[index] = symbol as u8; index += 1; }
                    else {
                        let (value, repeat) = match symbol {
                            16 => { if index == 0 { return Err(InflateError::Data("repeat with no previous length")); }
                                    (all[index - 1], 3 + bits.need(2)? as usize) }
                            17 => (0, 3 + bits.need(3)? as usize),
                            _ => (0, 11 + bits.need(7)? as usize),
                        };
                        if index + repeat > nlen + ndist { return Err(InflateError::Data("too many lengths")); }
                        for _ in 0..repeat { all[index] = value; index += 1; }
                    }
                }
                if all[256] == 0 { return Err(InflateError::Data("missing end-of-block code")); }
                let lit = Huffman::new(&all[..nlen])?;
                let dist = Huffman::new(&all[nlen..nlen + ndist])?;
                inflate_codes(&mut bits, out, &lit, &dist)?;
            }
            _ => return Err(InflateError::Data("invalid block type")),
        }
        if last == 1 { return Ok(bits.pos); }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Framing { Zlib, Gzip, Raw, Auto }

/// Decodes a complete framed stream. Returns (output, bytes consumed).
pub fn inflate_stream(data: &[u8], framing: Framing) -> Result<(Vec<u8>, usize), InflateError> {
    let framing = if framing == Framing::Auto {
        if data.len() < 2 { return Err(InflateError::NeedMore); }
        if data[0] == 0x1f && data[1] == 0x8b { Framing::Gzip } else { Framing::Zlib }
    } else { framing };
    let mut out = Vec::new();
    match framing {
        Framing::Raw => { let n = inflate_raw(data, &mut out)?; Ok((out, n)) }
        Framing::Zlib => {
            if data.len() < 2 { return Err(InflateError::NeedMore); }
            if data[0] & 0x0F != 8 || (((data[0] as u16) << 8) | data[1] as u16) % 31 != 0 || data[1] & 0x20 != 0 {
                return Err(InflateError::Data("bad zlib header"));
            }
            let used = inflate_raw(&data[2..], &mut out)?;
            let end = 2 + used;
            if data.len() < end + 4 { return Err(InflateError::NeedMore); }
            let expected = u32::from_be_bytes(data[end..end + 4].try_into().unwrap());
            if adler32_update(1, &out) != expected { return Err(InflateError::Data("incorrect data check")); }
            Ok((out, end + 4))
        }
        Framing::Gzip => {
            if data.len() < 10 { return Err(InflateError::NeedMore); }
            if data[0] != 0x1f || data[1] != 0x8b || data[2] != 8 { return Err(InflateError::Data("bad gzip header")); }
            let flags = data[3];
            let mut pos = 10;
            if flags & 4 != 0 {
                if data.len() < pos + 2 { return Err(InflateError::NeedMore); }
                pos += 2 + u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
            }
            for bit in [8u8, 16u8] {
                if flags & bit != 0 {
                    loop { match data.get(pos) { None => return Err(InflateError::NeedMore), Some(0) => { pos += 1; break } _ => pos += 1 } }
                }
            }
            if flags & 2 != 0 { pos += 2; }
            if pos > data.len() { return Err(InflateError::NeedMore); }
            let used = inflate_raw(&data[pos..], &mut out)?;
            let end = pos + used;
            if data.len() < end + 8 { return Err(InflateError::NeedMore); }
            let crc = u32::from_le_bytes(data[end..end + 4].try_into().unwrap());
            let size = u32::from_le_bytes(data[end + 4..end + 8].try_into().unwrap());
            if crc32_update(0, &out) != crc || size != out.len() as u32 { return Err(InflateError::Data("incorrect data check")); }
            Ok((out, end + 8))
        }
        Framing::Auto => unreachable!(),
    }
}

// ---------------------------------------------------------------- deflate

struct BitWriter { out: Vec<u8>, acc: u64, n: u32 }

impl BitWriter {
    fn new() -> Self { Self { out: Vec::new(), acc: 0, n: 0 } }
    fn put(&mut self, value: u32, bits: u32) {
        self.acc |= (value as u64) << self.n;
        self.n += bits;
        while self.n >= 8 { self.out.push(self.acc as u8); self.acc >>= 8; self.n -= 8; }
    }
    /// Huffman codes are packed most-significant bit first.
    fn put_code(&mut self, code: u32, bits: u32) {
        let mut reversed = 0;
        for i in 0..bits { if code & (1 << i) != 0 { reversed |= 1 << (bits - 1 - i); } }
        self.put(reversed, bits);
    }
    fn align(&mut self) { if self.n > 0 { self.out.push(self.acc as u8); self.acc = 0; self.n = 0; } }
}

fn put_fixed_literal(w: &mut BitWriter, sym: u32) {
    match sym {
        0..=143 => w.put_code(0x30 + sym, 8),
        144..=255 => w.put_code(0x190 + sym - 144, 9),
        256..=279 => w.put_code(sym - 256, 7),
        _ => w.put_code(0xC0 + sym - 280, 8),
    }
}

/// Raw DEFLATE: one final fixed-Huffman block with greedy hash-chain LZ77.
pub fn deflate_fixed(data: &[u8]) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.put(1, 1); w.put(1, 2);
    let mut head: HashMap<u32, Vec<usize>> = HashMap::new();
    let mut i = 0;
    let hash = |p: usize| (data[p] as u32) << 16 | (data[p + 1] as u32) << 8 | data[p + 2] as u32;
    while i < data.len() {
        let mut best = (0usize, 0usize);
        if i + 3 <= data.len() {
            if let Some(chain) = head.get(&hash(i)) {
                for &candidate in chain.iter().rev().take(16) {
                    let distance = i - candidate;
                    if distance > 32768 { break; }
                    let mut len = 0;
                    while len < 258 && i + len < data.len() && data[candidate + len] == data[i + len] { len += 1; }
                    if len > best.0 { best = (len, distance); }
                }
            }
        }
        let step = if best.0 >= 3 {
            let (len, distance) = best;
            let s = LEN_BASE.iter().rposition(|&b| b as usize <= len).unwrap();
            put_fixed_literal(&mut w, 257 + s as u32);
            w.put((len - LEN_BASE[s] as usize) as u32, LEN_EXTRA[s] as u32);
            let d = DIST_BASE.iter().rposition(|&b| b as usize <= distance).unwrap();
            w.put_code(d as u32, 5);
            w.put((distance - DIST_BASE[d] as usize) as u32, DIST_EXTRA[d] as u32);
            len
        } else { put_fixed_literal(&mut w, data[i] as u32); 1 };
        for p in i..i + step {
            if p + 3 <= data.len() { head.entry(hash(p)).or_default().push(p); }
        }
        i += step;
    }
    put_fixed_literal(&mut w, 256);
    w.align();
    w.out
}

/// Raw DEFLATE made only of stored blocks; `last` marks the final one.
pub fn deflate_stored(data: &[u8], last: bool) -> Vec<u8> {
    let mut out = Vec::new();
    let chunks: Vec<&[u8]> = if data.is_empty() { vec![&[][..]] } else { data.chunks(65535).collect() };
    for (index, chunk) in chunks.iter().enumerate() {
        let is_last = last && index + 1 == chunks.len();
        out.push(is_last as u8);
        out.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        out.extend_from_slice(&(!(chunk.len() as u16)).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out
}

pub fn zlib_compress(data: &[u8], level: i32) -> Vec<u8> {
    let mut out = vec![0x78, if level == 0 { 0x01 } else { 0x9C }];
    out.extend(if level == 0 { deflate_stored(data, true) } else { deflate_fixed(data) });
    out.extend_from_slice(&adler32_update(1, data).to_be_bytes());
    out
}

// ---------------------------------------------------------------- guest z_stream

const NEXT_IN: u64 = 0; const AVAIL_IN: u64 = 8; const TOTAL_IN: u64 = 16;
const NEXT_OUT: u64 = 24; const AVAIL_OUT: u64 = 32; const TOTAL_OUT: u64 = 40;
const MSG: u64 = 48; const STATE: u64 = 56; const ADLER: u64 = 96;

enum Stream {
    Inflate { framing: Framing, input: Vec<u8>, output: Vec<u8>, taken: usize, done: bool, trailing: usize },
    Deflate { framing: Framing, level: i32, input: Vec<u8>, pending: Vec<u8>, taken: usize, header: bool, finished: bool, total_in: u64 },
}

fn streams() -> &'static Mutex<HashMap<u64, Stream>> {
    static S: OnceLock<Mutex<HashMap<u64, Stream>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

fn framing_from_window_bits(bits: i32, inflating: bool) -> Option<Framing> {
    match bits {
        -15..=-8 => Some(Framing::Raw),
        8..=15 => Some(Framing::Zlib),
        24..=31 => Some(Framing::Gzip),
        40..=47 if inflating => Some(Framing::Auto),
        _ => None,
    }
}

fn gz_header() -> Vec<u8> { vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3] }

fn rd32(m: &GuestMemory, a: u64) -> Result<u32, String> { m.read_u32(a).map_err(|e| format!("z_stream read: {e:?}")) }
fn rd64(m: &GuestMemory, a: u64) -> Result<u64, String> { m.read_u64(a).map_err(|e| format!("z_stream read: {e:?}")) }
fn wr32(m: &mut GuestMemory, a: u64, v: u32) -> Result<(), String> { m.write_u32(a, v).map_err(|e| format!("z_stream write: {e:?}")) }
fn wr64(m: &mut GuestMemory, a: u64, v: u64) -> Result<(), String> { m.write_u64(a, v).map_err(|e| format!("z_stream write: {e:?}")) }

fn read_input(m: &GuestMemory, strm: u64) -> Result<Vec<u8>, String> {
    let (ptr, len) = (rd64(m, strm + NEXT_IN)?, rd32(m, strm + AVAIL_IN)? as usize);
    if len == 0 { return Ok(Vec::new()); }
    m.read_bytes(ptr, len).map_err(|e| format!("z_stream next_in: {e:?}"))
}

fn flush_out(m: &mut GuestMemory, strm: u64, source: &[u8], taken: &mut usize) -> Result<usize, String> {
    let (ptr, room) = (rd64(m, strm + NEXT_OUT)?, rd32(m, strm + AVAIL_OUT)? as usize);
    let n = room.min(source.len() - *taken);
    if n > 0 {
        m.write_bytes(ptr, &source[*taken..*taken + n]).map_err(|e| format!("z_stream next_out: {e:?}"))?;
        *taken += n;
        wr64(m, strm + NEXT_OUT, ptr + n as u64)?;
        wr32(m, strm + AVAIL_OUT, (room - n) as u32)?;
        let total = rd64(m, strm + TOTAL_OUT)?;
        wr64(m, strm + TOTAL_OUT, total + n as u64)?;
    }
    Ok(n)
}

fn consume_input(m: &mut GuestMemory, strm: u64, n: usize) -> Result<(), String> {
    let (ptr, len) = (rd64(m, strm + NEXT_IN)?, rd32(m, strm + AVAIL_IN)? as usize);
    wr64(m, strm + NEXT_IN, ptr + n as u64)?;
    wr32(m, strm + AVAIL_IN, (len - n) as u32)?;
    let total = rd64(m, strm + TOTAL_IN)?;
    wr64(m, strm + TOTAL_IN, total + n as u64)
}

fn init_stream(m: &mut GuestMemory, strm: u64, stream: Stream) -> i32 {
    if strm == 0 { return Z_STREAM_ERROR; }
    for off in [TOTAL_IN, TOTAL_OUT, MSG, ADLER] { if wr64(m, strm + off, 0).is_err() { return Z_STREAM_ERROR; } }
    // The `state` field must be non-null for guest code that treats NULL as "not initialised".
    if wr64(m, strm + STATE, strm | 1).is_err() { return Z_STREAM_ERROR; }
    streams().lock().map(|mut s| { s.insert(strm, stream); Z_OK }).unwrap_or(Z_MEM_ERROR)
}

fn do_inflate(m: &mut GuestMemory, strm: u64) -> Result<i32, String> {
    let incoming = read_input(m, strm)?;
    let mut guard = streams().lock().map_err(|_| "zlib state poisoned".to_owned())?;
    let Some(Stream::Inflate { framing, input, output, taken, done, trailing }) = guard.get_mut(&strm) else { return Ok(Z_STREAM_ERROR) };
    let had_output_before = *taken;
    if !*done && !incoming.is_empty() {
        input.extend_from_slice(&incoming);
        consume_input(m, strm, incoming.len())?;
        match inflate_stream(input, *framing) {
            Ok((data, used)) => {
                *trailing = input.len() - used;
                *output = data;
                *done = true;
                if *trailing > 0 {
                    let (ptr, len) = (rd64(m, strm + NEXT_IN)?, rd32(m, strm + AVAIL_IN)? as usize);
                    wr64(m, strm + NEXT_IN, ptr - *trailing as u64)?;
                    wr32(m, strm + AVAIL_IN, (len + *trailing) as u32)?;
                    let total = rd64(m, strm + TOTAL_IN)?;
                    wr64(m, strm + TOTAL_IN, total - *trailing as u64)?;
                    *trailing = 0;
                }
                let adler = if *framing == Framing::Gzip { crc32_update(0, output) } else { adler32_update(1, output) };
                wr64(m, strm + ADLER, adler as u64)?;
            }
            Err(InflateError::NeedMore) => {}
            Err(InflateError::Data(_)) => return Ok(Z_DATA_ERROR),
        }
    }
    let snapshot = std::mem::take(output);
    let mut local_taken = *taken;
    flush_out(m, strm, &snapshot, &mut local_taken)?;
    *output = snapshot;
    *taken = local_taken;
    if *done && *taken == output.len() { return Ok(Z_STREAM_END); }
    Ok(if *taken > had_output_before || !incoming.is_empty() { Z_OK } else { Z_BUF_ERROR })
}

fn do_deflate(m: &mut GuestMemory, strm: u64, flush: i32) -> Result<i32, String> {
    let incoming = read_input(m, strm)?;
    let mut guard = streams().lock().map_err(|_| "zlib state poisoned".to_owned())?;
    let Some(Stream::Deflate { framing, level, input, pending, taken, header, finished, total_in }) = guard.get_mut(&strm) else { return Ok(Z_STREAM_ERROR) };
    if *finished && !incoming.is_empty() { return Ok(Z_STREAM_ERROR); }
    if !incoming.is_empty() {
        input.extend_from_slice(&incoming);
        *total_in += incoming.len() as u64;
        consume_input(m, strm, incoming.len())?;
    }
    if !*finished && (flush != Z_NO_FLUSH) {
        if !*header {
            match framing { Framing::Zlib => pending.extend_from_slice(&[0x78, if *level == 0 { 0x01 } else { 0x9C }]),
                            Framing::Gzip => pending.extend(gz_header()), _ => {} }
            *header = true;
        }
        let data = std::mem::take(input);
        if flush == Z_FINISH {
            pending.extend(if *level == 0 { deflate_stored(&data, true) } else { deflate_fixed(&data) });
            // Trailer needs the whole input, which the stream retained in `pending_source`.
            return finish_trailer(m, strm, &data, framing, pending, taken, finished, total_in);
        }
        // Sync/full flush: stored data block plus the empty stored block that byte-aligns the stream.
        pending.extend(deflate_stored(&data, false));
        pending.extend_from_slice(&[0, 0, 0, 0xFF, 0xFF]);
        STREAM_SOURCE.with(|s| s.borrow_mut().entry(strm).or_default().extend_from_slice(&data));
    }
    let snapshot = std::mem::take(pending);
    let mut local = *taken;
    flush_out(m, strm, &snapshot, &mut local)?;
    *pending = snapshot;
    *taken = local;
    if *finished && *taken == pending.len() { return Ok(Z_STREAM_END); }
    Ok(if flush == Z_NO_FLUSH && incoming.is_empty() { Z_BUF_ERROR } else { Z_OK })
}

thread_local! {
    /// Uncompressed bytes already flushed through sync/full flush, needed for the final checksum.
    static STREAM_SOURCE: std::cell::RefCell<HashMap<u64, Vec<u8>>> = std::cell::RefCell::new(HashMap::new());
}

#[allow(clippy::too_many_arguments)]
fn finish_trailer(m: &mut GuestMemory, strm: u64, last_data: &[u8], framing: &Framing, pending: &mut Vec<u8>,
                  taken: &mut usize, finished: &mut bool, total_in: &mut u64) -> Result<i32, String> {
    let mut whole = STREAM_SOURCE.with(|s| s.borrow_mut().remove(&strm)).unwrap_or_default();
    whole.extend_from_slice(last_data);
    match framing {
        Framing::Zlib => pending.extend_from_slice(&adler32_update(1, &whole).to_be_bytes()),
        Framing::Gzip => {
            pending.extend_from_slice(&crc32_update(0, &whole).to_le_bytes());
            pending.extend_from_slice(&(*total_in as u32).to_le_bytes());
        }
        _ => {}
    }
    wr64(m, strm + ADLER, if *framing == Framing::Gzip { crc32_update(0, &whole) as u64 } else { adler32_update(1, &whole) as u64 })?;
    *finished = true;
    let snapshot = std::mem::take(pending);
    let mut local = *taken;
    flush_out(m, strm, &snapshot, &mut local)?;
    *pending = snapshot;
    *taken = local;
    Ok(if *taken == pending.len() { Z_STREAM_END } else { Z_OK })
}

fn error_text(code: i32) -> &'static str {
    match code {
        2 => "need dictionary", 1 => "stream end", 0 => "", -1 => "file error", -2 => "stream error",
        -3 => "data error", -4 => "insufficient memory", -5 => "buffer error", -6 => "incompatible version",
        _ => "",
    }
}

pub fn call(name: &str, args: &[Arm64AbiValue], memory: &mut GuestMemory,
            libc: &crate::libc_shim::SharedLibcState) -> Result<Ret, String> {
    let mut static_string = |memory: &mut GuestMemory, text: &str| -> Result<u64, String> {
        let mut state = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
        crate::libc_shim::guest_static(&mut state, memory, text)
    };
    let int = |k: usize| -> u64 { match args.get(k) { Some(Arm64AbiValue::Integer(v)) => *v, _ => 0 } };
    let s32 = |k: usize| int(k) as u32 as i32;
    let ret = |v: i32| Ok(Ret::Int(v as i64 as u64));
    match name {
        "zlibVersion" => Ok(Ret::Int(static_string(memory, "1.2.13")?)),
        "zError" => Ok(Ret::Int(static_string(memory, error_text(s32(0)))?)),
        "crc32" | "adler32" => {
            let (initial, ptr, len) = (int(0) as u32, int(1), int(2) as u32 as usize);
            if ptr == 0 { return Ok(Ret::Int(if name == "crc32" { 0 } else { 1 })); }
            let data = memory.read_bytes(ptr, len).map_err(|e| format!("{name}: {e:?}"))?;
            Ok(Ret::Int(if name == "crc32" { crc32_update(initial, &data) } else { adler32_update(initial, &data) } as u64))
        }
        "compressBound" => { let n = int(0); Ok(Ret::Int(n + (n >> 12) + (n >> 14) + (n >> 25) + 13)) }
        "compress" | "compress2" => {
            let (dest, dest_len_ptr, src, src_len) = (int(0), int(1), int(2), int(3) as usize);
            let level = if name == "compress2" { s32(4) } else { -1 };
            let data = memory.read_bytes(src, src_len).map_err(|e| format!("compress: {e:?}"))?;
            let packed = zlib_compress(&data, level);
            if packed.len() as u64 > rd64(memory, dest_len_ptr)? { return ret(Z_BUF_ERROR); }
            memory.write_bytes(dest, &packed).map_err(|e| format!("compress: {e:?}"))?;
            wr64(memory, dest_len_ptr, packed.len() as u64)?;
            ret(Z_OK)
        }
        "uncompress" => {
            let (dest, dest_len_ptr, src, src_len) = (int(0), int(1), int(2), int(3) as usize);
            let data = memory.read_bytes(src, src_len).map_err(|e| format!("uncompress: {e:?}"))?;
            match inflate_stream(&data, Framing::Zlib) {
                Ok((out, _)) => {
                    if out.len() as u64 > rd64(memory, dest_len_ptr)? { return ret(Z_BUF_ERROR); }
                    memory.write_bytes(dest, &out).map_err(|e| format!("uncompress: {e:?}"))?;
                    wr64(memory, dest_len_ptr, out.len() as u64)?;
                    ret(Z_OK)
                }
                Err(InflateError::NeedMore) => ret(Z_BUF_ERROR),
                Err(InflateError::Data(_)) => ret(Z_DATA_ERROR),
            }
        }
        "deflateInit_" | "deflateInit2_" => {
            let strm = int(0);
            let (level, window) = if name == "deflateInit_" { (s32(1), 15) } else { (s32(1), s32(3)) };
            let version_ptr = if name == "deflateInit_" { int(2) } else { int(6) };
            if version_ptr != 0 {
                let first = memory.read_u8(version_ptr).unwrap_or(0);
                if first != b'1' { return ret(Z_VERSION_ERROR); }
            }
            let Some(framing) = framing_from_window_bits(window, false) else { return ret(Z_STREAM_ERROR) };
            if !(-1..=9).contains(&level) { return ret(Z_STREAM_ERROR); }
            ret(init_stream(memory, strm, Stream::Deflate {
                framing, level, input: Vec::new(), pending: Vec::new(), taken: 0,
                header: framing == Framing::Raw, finished: false, total_in: 0,
            }))
        }
        "inflateInit_" | "inflateInit2_" => {
            let strm = int(0);
            let window = if name == "inflateInit_" { 15 } else { s32(1) };
            let Some(framing) = framing_from_window_bits(window, true) else { return ret(Z_STREAM_ERROR) };
            ret(init_stream(memory, strm, Stream::Inflate {
                framing, input: Vec::new(), output: Vec::new(), taken: 0, done: false, trailing: 0,
            }))
        }
        "deflate" => ret(do_deflate(memory, int(0), s32(1))?),
        "inflate" => ret(do_inflate(memory, int(0))?),
        "deflateEnd" | "inflateEnd" => {
            let strm = int(0);
            let removed = streams().lock().map(|mut s| s.remove(&strm).is_some()).unwrap_or(false);
            STREAM_SOURCE.with(|s| s.borrow_mut().remove(&strm));
            if removed { wr64(memory, strm + STATE, 0)?; }
            ret(if removed { Z_OK } else { Z_STREAM_ERROR })
        }
        "deflateReset" | "inflateReset" => {
            let strm = int(0);
            let mut guard = streams().lock().map_err(|_| "zlib state poisoned".to_owned())?;
            let Some(stream) = guard.get_mut(&strm) else { return ret(Z_STREAM_ERROR) };
            *stream = match stream {
                Stream::Inflate { framing, .. } => Stream::Inflate { framing: *framing, input: Vec::new(), output: Vec::new(), taken: 0, done: false, trailing: 0 },
                Stream::Deflate { framing, level, .. } => Stream::Deflate { framing: *framing, level: *level, input: Vec::new(), pending: Vec::new(), taken: 0, header: *framing == Framing::Raw, finished: false, total_in: 0 },
            };
            for off in [TOTAL_IN, TOTAL_OUT] { wr64(memory, strm + off, 0)?; }
            ret(Z_OK)
        }
        _ => Err(format!("zlib symbol {name} has no implementation")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<u8> {
        let mut v = Vec::new();
        for i in 0..4000u32 { v.extend_from_slice(format!("stride-line-{} abcabcabc\n", i % 37).as_bytes()); }
        v
    }

    #[test]
    fn checksums_match_known_vectors() {
        assert_eq!(crc32_update(0, b"123456789"), 0xCBF4_3926);
        assert_eq!(adler32_update(1, b"Wikipedia"), 0x11E6_0398);
    }

    #[test]
    fn inflates_a_reference_zlib_stream() {
        // zlib.compress(b"hello hello hello hello") produced by CPython (dynamic-free fixed block).
        let packed = [0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0x01, 0x68, 0x03, 0x08, 0xb1];
        let (out, used) = inflate_stream(&packed, Framing::Zlib).unwrap();
        assert_eq!(out, b"hello hello hello hello");
        assert_eq!(used, packed.len());
    }

    #[test]
    fn deflate_round_trips_and_compresses() {
        let data = sample();
        let packed = zlib_compress(&data, 6);
        assert!(packed.len() < data.len() / 4, "{} vs {}", packed.len(), data.len());
        assert_eq!(inflate_stream(&packed, Framing::Zlib).unwrap().0, data);
        let stored = zlib_compress(&data, 0);
        assert_eq!(inflate_stream(&stored, Framing::Zlib).unwrap().0, data);
    }

    #[test]
    fn truncated_input_asks_for_more_and_corruption_is_rejected() {
        let packed = zlib_compress(&sample(), 6);
        assert_eq!(inflate_stream(&packed[..packed.len() - 10], Framing::Zlib).unwrap_err(), InflateError::NeedMore);
        let mut bad = packed.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0xFF;
        assert!(matches!(inflate_stream(&bad, Framing::Zlib), Err(InflateError::Data(_))));
    }

    #[test]
    fn empty_and_single_byte_inputs_round_trip() {
        for data in [&b""[..], b"x"] {
            assert_eq!(inflate_stream(&zlib_compress(data, 6), Framing::Zlib).unwrap().0, data);
        }
    }
}
