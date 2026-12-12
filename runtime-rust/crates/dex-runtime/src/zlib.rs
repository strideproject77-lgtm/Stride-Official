//! Real zlib for guest libraries (`deflate*`, `inflate*`, `compress`, `uncompress`, `crc32`, `adler32`).
//!
//! Semantics and honest limits:
//! - `inflate` is an incremental RFC 1950/1951/1952 decoder: it keeps bit-level state between calls,
//!   reports exactly the input it used (`avail_in`) and decodes zlib, gzip and raw streams with
//!   stored, fixed and dynamic blocks. Every call stops when the input is used up, when about 16 KiB
//!   of output are waiting, or at the end of the stream. `Z_BLOCK`/`Z_TREES` are treated like
//!   `Z_NO_FLUSH` (the call does not stop at block boundaries).
//! - `deflate` emits valid zlib/gzip/raw streams. Input given with `Z_NO_FLUSH` is held until a
//!   flush; `Z_FINISH` produces a fixed-Huffman LZ77 block (real compression, but not the ratio zlib
//!   reaches); level 0 and every other flush emit stored blocks, so nothing is compressed across a
//!   flush and no dynamic-Huffman block is ever produced. `memLevel` and `strategy` are validated
//!   and then ignored.
//! - Dictionaries are not supported: a stream that needs one stops with `Z_NEED_DICT`.
//! - Stream state lives in the environment's libc state, keyed by the guest `z_stream` address.
//!
//! Return codes, validation and message texts follow zlib 1.2.13.

use crate::arm64_guest::{Arm64AbiType as T, Arm64AbiValue, GuestMemory};
use crate::libc_extra::Ret;
use crate::libc_shim::{LibcState, SharedLibcState};
use std::io::{Read, Seek, Write};
use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;

const Z_OK: i32 = 0;
const Z_STREAM_END: i32 = 1;
const Z_NEED_DICT: i32 = 2;
const Z_ERRNO: i32 = -1;
const Z_STREAM_ERROR: i32 = -2;
const Z_DATA_ERROR: i32 = -3;
const Z_MEM_ERROR: i32 = -4;
const Z_BUF_ERROR: i32 = -5;
const Z_VERSION_ERROR: i32 = -6;
const Z_NO_FLUSH: i32 = 0;
const Z_SYNC_FLUSH: i32 = 2;
const Z_FULL_FLUSH: i32 = 3;
const Z_FINISH: i32 = 4;
const Z_BLOCK: i32 = 5;
const Z_FIXED: i32 = 4;
/// `z_stream.data_type` value `deflateResetKeep` leaves behind (zlib.h: Z_UNKNOWN is 2).
const Z_UNKNOWN: u32 = 2;
const Z_DEFLATED: i32 = 8;
/// Version the guest is told about; `*Init_` only compares its first byte.
const ZLIB_VERSION: &str = "1.2.13";
/// `sizeof(z_stream)` on LP64 Android; `*Init_` calls compare it.
const Z_STREAM_SIZE: u64 = 112;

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
    ("inflateReset2", &[P, I], I), ("deflateParams", &[P, I, I], I),
    ("gzopen", &[P, P], P), ("gzclose", &[P], I),
    ("gzread", &[P, P, U], I), ("gzwrite", &[P, P, U], I),
    ("gzeof", &[P], I), ("gzrewind", &[P], I),
    ("gzgets", &[P, P, I], P), ("gzputs", &[P, P], I), ("gzflush", &[P, I], I),
];

pub fn handles(name: &str) -> bool { ZLIB_ABI.iter().any(|(n, _, _)| *n == name) }

// ---------------------------------------------------------------- state

/// Stream table of one environment, keyed by the guest address of its `z_stream`.
#[derive(Debug, Default)]
pub struct ZlibState {
    streams: HashMap<u64, ZStream>,
    /// gz* file handles handed to the guest, keyed by the opaque gzFile value.
    gz_files: HashMap<u64, GzFile>,
    next_gz_handle: u64,
}

/// One `gzFile`: a host file plus transparent gzip framing in either direction.
#[derive(Debug)]
pub struct GzFile {
    file: std::fs::File,
    writing: bool,
    /// Reading path: inflator state (gzip header detected) and passthrough mode.
    decoder: Option<Inflater>,
    raw: bool,
    read_buffer: Vec<u8>,
    eof: bool,
    /// Writing path: gzip header/trailer bookkeeping over stored deflate blocks.
    wrote_header: bool,
    crc: u32,
    total: u32,
    pending_stored: Vec<u8>,
}

impl GzFile {
    fn new_reading(file: std::fs::File) -> Self {
        Self {
            file, writing: false, decoder: Some(Inflater::new(Framing::Auto)),
            raw: false, read_buffer: Vec::new(), eof: false,
            wrote_header: false, crc: 0, total: 0, pending_stored: Vec::new(),
        }
    }

    fn new_writing(file: std::fs::File) -> Self {
        Self {
            file, writing: true, decoder: None,
            raw: false, read_buffer: Vec::new(), eof: false,
            wrote_header: false, crc: 0, total: 0, pending_stored: Vec::new(),
        }
    }

    /// Emits stored deflate blocks for everything buffered; `finish` sets BFINAL.
    fn flush_stored(&mut self, finish: bool) -> Result<(), String> {
        if !self.wrote_header {
            const GZIP_HEADER: [u8; 10] = [0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0x03];
            self.file.write_all(&GZIP_HEADER).map_err(|e| format!("gz write header: {e}"))?;
            self.wrote_header = true;
        }
        while !self.pending_stored.is_empty() || finish {
            let take = self.pending_stored.len().min(65535);
            let last = finish && take == self.pending_stored.len();
            let length = take as u16;
            self.file.write_all(&[if last { 1 } else { 0 }]).map_err(|e| format!("gz block header: {e}"))?;
            self.file.write_all(&length.to_le_bytes()).map_err(|e| format!("gz block length: {e}"))?;
            self.file.write_all(&(!length).to_le_bytes()).map_err(|e| format!("gz block length: {e}"))?;
            let block: Vec<u8> = self.pending_stored.drain(..take).collect();
            self.file.write_all(&block).map_err(|e| format!("gz block data: {e}"))?;
            if last { break; }
        }
        Ok(())
    }

    fn track(&mut self, data: &[u8]) {
        self.crc = crc32_update(self.crc, data);
        self.total = self.total.wrapping_add(data.len() as u32);
    }

    /// Fills `read_buffer` from the file, decoding gzip content transparently.
    fn fill_read_buffer(&mut self) -> Result<(), String> {
        const CHUNK: usize = 32 * 1024;
        if self.eof || self.read_buffer.len() >= 16 * 1024 { return Ok(()); }
        if self.raw {
            let mut chunk = vec![0u8; CHUNK];
            let read = self.file.read(&mut chunk).map_err(|e| format!("gz read: {e}"))?;
            chunk.truncate(read);
            self.read_buffer.extend_from_slice(&chunk);
            if read == 0 { self.eof = true; }
            return Ok(());
        }
        let Some(decoder) = self.decoder.as_mut() else { return Ok(()); };
        loop {
            let mut chunk = vec![0u8; CHUNK];
            let read = self.file.read(&mut chunk).map_err(|e| format!("gz read: {e}"))?;
            chunk.truncate(read);
            if read == 0 {
                if decoder.pending_len() == 0 { self.eof = true; }
                break;
            }
            if !self.raw && self.read_buffer.is_empty() && decoder.pending_len() == 0
                && decoder.status() == StreamState::Open && chunk.len() >= 2 && !chunk.starts_with(&[0x1f, 0x8b]) {
                // First bytes decide gzip vs plain passthrough, like zlib's gzread.
                self.raw = true;
                self.read_buffer.extend_from_slice(&chunk);
                self.decoder = None;
                return Ok(());
            }
            let mut input: &[u8] = &chunk;
            loop {
                match decoder.step(&mut input) {
                    Ok(Step::NeedInput) => break,
                    Ok(Step::OutputFull) | Ok(Step::Done) => break,
                    Err(_) => { self.eof = true; return Ok(()); }
                }
            }
            decoder.copy_out(&mut self.read_buffer, 64 * 1024);
            if decoder.status() == StreamState::Finished {
                decoder.copy_out(&mut self.read_buffer, usize::MAX);
                self.eof = true;
                break;
            }
            if self.read_buffer.len() >= 16 * 1024 { break; }
        }
        Ok(())
    }
}

#[derive(Debug)]
enum ZStream {
    Inflate(Box<Inflater>),
    Deflate(Box<DeflateStream>),
}

fn lock(libc: &SharedLibcState) -> Result<std::sync::MutexGuard<'_, LibcState>, String> {
    libc.lock().map_err(|_| "libc lock poisoned".to_owned())
}

fn static_text(libc: &SharedLibcState, memory: &mut GuestMemory, text: &str) -> Result<u64, String> {
    let mut state = lock(libc)?;
    crate::libc_shim::guest_static(&mut state, memory, text)
}

fn put_stream(libc: &SharedLibcState, address: u64, stream: ZStream) -> Result<(), String> {
    lock(libc)?.zlib.streams.insert(address, stream);
    Ok(())
}

/// Takes the stream out of the environment for the duration of one call.
fn take_stream(libc: &SharedLibcState, address: u64) -> Result<ZStream, i32> {
    lock(libc).map_err(|_| Z_STREAM_ERROR)?.zlib.streams.remove(&address).ok_or(Z_STREAM_ERROR)
}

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

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InflateError {
    /// The input ended before the next piece of the stream was complete.
    NeedMore,
    /// The stream breaks the format; the text is what zlib puts into `z_stream.msg`.
    Data(&'static str),
    /// A preset dictionary is required, and dictionaries are not supported.
    NeedDict,
    /// One-shot decoding filled the destination buffer before the stream ended.
    TooLarge,
}

impl InflateError {
    /// The text zlib leaves in `z_stream.msg` for this outcome. `Z_NEED_DICT` comes without a
    /// message in 1.2.13 (`inflate()` returns before it sets one).
    fn message(self) -> Option<&'static str> {
        match self { Self::Data(text) => Some(text), _ => None }
    }
}

/// LSB-first bit reader. `acc` holds `have` bits and the lowest `used` of them are consumed already.
/// Nothing is ever consumed half-way: `take` and `ensure` either return complete or leave every
/// bit they looked at unconsumed, so whole unread bytes can be handed back to the input and the
/// guest's `avail_in` count stays exact.
struct Bits<'a> { input: &'a [u8], pos: usize, acc: u64, have: u32, used: u32 }

impl<'a> Bits<'a> {
    fn new(input: &'a [u8], acc: u64, have: u32, used: u32) -> Self { Self { input, pos: 0, acc, have, used } }
    /// Hands whole unread bytes back to the input by moving `pos` back over them.
    fn settle(&mut self) {
        let whole = (self.have - self.used) / 8;
        self.have -= whole * 8;
        self.acc &= (1u64 << self.have) - 1;
        self.pos -= whole as usize;
    }
    /// Loads input until at least `count` unread bits are available; false if the input ends first.
    fn ensure(&mut self, count: u32) -> bool {
        while self.have - self.used < count {
            let Some(&byte) = self.input.get(self.pos) else { return false; };
            self.pos += 1;
            if self.used > 0 { self.acc >>= self.used; self.have -= self.used; self.used = 0; }
            self.acc |= (byte as u64) << self.have;
            self.have += 8;
        }
        true
    }
    fn take(&mut self, count: u32) -> Result<u32, InflateError> {
        if !self.ensure(count) { return Err(InflateError::NeedMore); }
        let value = ((self.acc >> self.used) & ((1u64 << count) - 1)) as u32;
        self.used += count;
        Ok(value)
    }
}

/// Canonical Huffman table: `counts[length]` codes of each length, then the symbols by length.
#[derive(Debug)]
struct Huffman { counts: [u16; 16], symbols: Vec<u16> }

impl Huffman {
    /// Builds the table; an incomplete set is only usable when it is a single 1-bit code
    /// (`strict` rejects every incomplete set, as the code-length table requires). A set with no
    /// code at all is built, like zlib does, and fails only when it is used.
    fn build(lengths: &[u8], strict: bool, message: &'static str) -> Result<Self, InflateError> {
        let mut counts = [0u16; 16];
        for &length in lengths { counts[length as usize] += 1; }
        if counts[1..].iter().all(|&count| count == 0) { return Ok(Self { counts, symbols: Vec::new() }); }
        let mut left: i32 = 1;
        for length in 1..16 {
            left <<= 1;
            left -= counts[length] as i32;
            if left < 0 { return Err(InflateError::Data(message)); }
        }
        let single_short_code = counts[1] == 1 && counts[2..].iter().all(|&count| count == 0);
        if left > 0 && (strict || !single_short_code) { return Err(InflateError::Data(message)); }
        let mut offsets = [0u16; 16];
        for length in 1..15 { offsets[length + 1] = offsets[length] + counts[length]; }
        let mut symbols = vec![0u16; lengths.len()];
        for (symbol, &length) in lengths.iter().enumerate() {
            if length != 0 { symbols[offsets[length as usize] as usize] = symbol as u16; offsets[length as usize] += 1; }
        }
        Ok(Self { counts, symbols })
    }

    /// Decodes one symbol. Bits are consumed only once the whole code is known, so running out of
    /// input in the middle of a code leaves the reader where it was. A table with no code at all
    /// fails immediately, the way zlib's invalid-entry table does.
    fn decode(&self, bits: &mut Bits, message: &'static str) -> Result<u16, InflateError> {
        if self.symbols.is_empty() { return Err(InflateError::Data(message)); }
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for length in 1..16 {
            if !bits.ensure(length as u32) { return Err(InflateError::NeedMore); }
            code |= ((bits.acc >> (bits.used + length as u32 - 1)) & 1) as i32;
            let count = self.counts[length] as i32;
            if code - count < first {
                // The whole code is known, so its bits are consumed before the symbol is returned.
                bits.used += length as u32;
                return Ok(self.symbols[(index + (code - first)) as usize]);
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err(InflateError::Data(message))
    }
}

const LEN_BASE: [u16; 29] = [3,4,5,6,7,8,9,10,11,13,15,17,19,23,27,31,35,43,51,59,67,83,99,115,131,163,195,227,258];
const LEN_EXTRA: [u8; 29] = [0,0,0,0,0,0,0,0,1,1,1,1,2,2,2,2,3,3,3,3,4,4,4,4,5,5,5,5,0];
const DIST_BASE: [u16; 30] = [1,2,3,4,5,7,9,13,17,25,33,49,65,97,129,193,257,385,513,769,1025,1537,2049,3073,4097,6145,8193,12289,16385,24577];
const DIST_EXTRA: [u8; 30] = [0,0,0,0,1,1,2,2,3,3,4,4,5,5,6,6,7,7,8,8,9,9,10,10,11,11,12,12,13,13];

fn fixed_tables() -> &'static (Huffman, Huffman) {
    static TABLES: OnceLock<(Huffman, Huffman)> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut lengths = [0u8; 288];
        for (index, slot) in lengths.iter_mut().enumerate() {
            *slot = if index < 144 { 8 } else if index < 256 { 9 } else if index < 280 { 7 } else { 8 };
        }
        (Huffman::build(&lengths, false, "invalid literal/lengths set").unwrap(),
         Huffman::build(&[5u8; 32], false, "invalid distances set").unwrap())
    })
}

const BAD_LENGTHS_SET: &str = "invalid literal/lengths set";
const BAD_DISTANCES_SET: &str = "invalid distances set";
const BAD_LITERAL: &str = "invalid literal/length code";
const BAD_DISTANCE: &str = "invalid distance code";

#[derive(Debug)]
enum Block {
    Stored { remaining: usize },
    Fixed,
    Dynamic { literal: Huffman, distance: Huffman },
}

/// Incremental parse state of one block header. A non-final block ends mid-byte, so the next
/// header starts at an arbitrary bit position, and dynamic headers span many bytes: the parse
/// must survive the input ending anywhere inside it. Every `Bits::take` and `Huffman::decode`
/// below consumes nothing when the input runs out, so each of them is a safe resumption point.
#[derive(Debug, Default)]
struct HeaderParse {
    step: u8,
    final_block: bool,
    stored_len: usize,
    literal_count: usize,
    distance_count: usize,
    code_count: usize,
    code_lengths: [u8; 19],
    clen_at: usize,
    code_table: Option<Huffman>,
    lengths: Vec<u8>,
    lengths_filled: usize,
    /// A decoded repeat symbol (16/17/18) whose extra bits have not arrived yet.
    repeat: Option<(u8, u32)>,
}

const WINDOW: usize = 1 << 15;
const WINDOW_MASK: usize = WINDOW - 1;
/// Decoding stops while at least this much output is waiting for the guest.
const PENDING_TARGET: usize = 16 * 1024;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Framing { Zlib, Gzip, Raw, Auto }

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase { Header, GzipFields, BlockHeader, Body, Trailer, Done, NeedDict, Bad(&'static str) }

/// What the next `Inflater::step` call needs.
#[derive(Debug, PartialEq)]
pub enum Step {
    /// Every input byte was used and the stream is not finished.
    NeedInput,
    /// About 16 KiB of output are waiting and must be delivered before decoding continues.
    OutputFull,
    /// The stream ended and its checksum was verified.
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StreamState { Open, Finished, NeedsDictionary, Failed(&'static str) }

enum Body { Progress, End, Full, NeedInput }

/// Incremental DEFLATE decoder for one framed stream.
#[derive(Debug)]
pub struct Inflater {
    /// Framing the stream was opened with; `Auto` resolves to zlib or gzip in `framing`.
    requested: Framing,
    framing: Framing,
    phase: Phase,
    /// Bit reader state kept between calls.
    acc: u64,
    have: u32,
    used: u32,
    /// Header bytes collected so far.
    head: [u8; 10],
    head_have: usize,
    gz_flags: u8,
    gz_stage: u8,
    skip: usize,
    header_crc: u32,
    block: Option<Block>,
    final_block: bool,
    /// A match that did not fit into the output budget: (bytes left, distance).
    pending_match: Option<(usize, usize)>,
    /// Sub-element the symbol decoder is waiting inside: 0 = fresh symbol,
    /// 1 = length extra bits, 2 = distance code, 3 = distance extra bits. A pause
    /// mid-symbol must not decode the literal/length code twice, so the sub-element
    /// the input ran out inside is kept and resumed exactly there.
    symbol_step: u8,
    /// The literal/length symbol whose extra bits are still being waited for.
    held_symbol: u16,
    /// The decoded match length, once its extra bits have arrived.
    held_length: usize,
    /// The decoded distance code, waiting for its extra bits.
    held_dist: u16,
    /// Incremental parse state of the block header being read.
    header: Box<HeaderParse>,
    trailer: [u8; 8],
    trailer_have: usize,
    /// 32 KiB history ring for matches.
    window: Vec<u8>,
    window_pos: usize,
    window_filled: usize,
    /// Window bits requested from `inflateInit2_`; zero takes the header's value.
    window_bits: u32,
    /// Output bytes delivered so far (gzip `ISIZE`).
    size: u64,
    /// Checksum of delivered output: Adler-32, or CRC-32 for gzip.
    checksum: u32,
    pending: VecDeque<u8>,
}

fn fold_output(framing: Framing, checksum: &mut u32, size: &mut u64, bytes: &[u8]) {
    *checksum = if framing == Framing::Gzip { crc32_update(*checksum, bytes) } else { adler32_update(*checksum, bytes) };
    *size += bytes.len() as u64;
}

impl Inflater {
    pub fn new(framing: Framing) -> Self {
        Self {
            requested: framing, framing, phase: Phase::Header, acc: 0, have: 0, used: 0,
            head: [0; 10], head_have: 0, gz_flags: 0, gz_stage: 0, skip: 0, header_crc: 0,
            block: None, final_block: false, pending_match: None, symbol_step: 0,
            held_symbol: 0, held_length: 0, held_dist: 0, header: Box::default(),
            trailer: [0; 8], trailer_have: 0,
            window: vec![0; WINDOW], window_pos: 0, window_filled: 0, window_bits: 15,
            size: 0, checksum: 1, pending: VecDeque::new(),
        }
    }

    pub fn framing(&self) -> Framing { self.framing }

    /// The framing requested from `inflateInit2_`, which `inflateReset` restores.
    pub fn requested_framing(&self) -> Framing { self.requested }

    pub fn status(&self) -> StreamState {
        match self.phase {
            Phase::Done => StreamState::Finished,
            Phase::NeedDict => StreamState::NeedsDictionary,
            Phase::Bad(text) => StreamState::Failed(text),
            _ => StreamState::Open,
        }
    }

    pub fn pending_len(&self) -> usize { self.pending.len() }

    /// The first contiguous run of pending output.
    pub fn pending_head(&self) -> &[u8] { self.pending.as_slices().0 }

    pub fn checksum(&self) -> u32 { self.checksum }

    /// Decodes until the input is used up, the output budget is full, or the stream ends.
    pub fn step(&mut self, input: &mut &[u8]) -> Result<Step, InflateError> {
        loop {
            if self.pending.len() >= PENDING_TARGET { return Ok(Step::OutputFull); }
            match self.phase {
                Phase::Done => return Ok(Step::Done),
                Phase::NeedDict => {
                    // zlib reads the four-byte dictionary id, turns it into `adler`, and only
                    // then reports Z_NEED_DICT.
                    while self.trailer_have < 4 {
                        let Some(&byte) = input.first() else { return Ok(Step::NeedInput); };
                        *input = &input[1..];
                        self.trailer[self.trailer_have] = byte;
                        self.trailer_have += 1;
                    }
                    self.checksum = u32::from_be_bytes(self.trailer[..4].try_into().unwrap());
                    return Err(InflateError::NeedDict);
                }
                Phase::Bad(text) => return Err(InflateError::Data(text)),
                Phase::Header => if !self.read_header(input)? { return Ok(Step::NeedInput); },
                Phase::GzipFields => if !self.read_gzip_fields(input)? { return Ok(Step::NeedInput); },
                Phase::BlockHeader => if !self.read_block_header(input)? { return Ok(Step::NeedInput); },
                Phase::Body => match self.read_body(input)? {
                    Body::NeedInput => return Ok(Step::NeedInput),
                    Body::Full => return Ok(Step::OutputFull),
                    Body::Progress | Body::End => {}
                },
                Phase::Trailer => {
                    if !self.pending.is_empty() { return Ok(Step::OutputFull); }
                    if !self.read_trailer(input)? { return Ok(Step::NeedInput); }
                }
            }
        }
    }

    /// Writes up to `count` bytes of pending output to the guest and folds them into the checksum.
    pub fn deliver(&mut self, memory: &mut GuestMemory, pointer: u64, count: usize) -> Result<(), String> {
        let bytes = &self.pending.as_slices().0[..count];
        let checksum = &mut self.checksum;
        let size = &mut self.size;
        memory.write_bytes(pointer, bytes).map_err(|e| format!("z_stream next_out: {e:?}"))?;
        fold_output(self.framing, checksum, size, bytes);
        self.pending.drain(..count).for_each(drop);
        Ok(())
    }

    /// Moves at most `budget` bytes of pending output into `buffer`; returns how many.
    pub fn copy_out(&mut self, buffer: &mut Vec<u8>, budget: usize) -> usize {
        let count = budget.min(self.pending.len());
        let start = buffer.len();
        buffer.extend(self.pending.drain(..count));
        fold_output(self.framing, &mut self.checksum, &mut self.size, &buffer[start..]);
        count
    }

    fn fail<T>(&mut self, message: &'static str) -> Result<T, InflateError> {
        self.phase = Phase::Bad(message);
        Err(InflateError::Data(message))
    }

    fn store(&mut self, bits: &Bits) { self.acc = bits.acc; self.have = bits.have; self.used = bits.used; }

    /// Collected header bytes count towards the optional gzip header CRC.
    fn note_header(&mut self, byte: u8) { self.header_crc = crc32_update(self.header_crc, &[byte]); }

    /// `z_stream.data_type` as `inflate()` reports it: bits still held from the input, plus 64
    /// inside the final block and 128 at a block boundary. zlib's 256 (an end-of-block that
    /// filled the output exactly) is not reported.
    pub fn data_type(&self) -> i32 {
        (self.used as i32) + if self.final_block { 64 } else { 0 } + if self.phase == Phase::BlockHeader && !self.final_block { 128 } else { 0 }
    }

    /// Limits the zlib header's declared window the way `inflateInit2_(windowBits)` does;
    /// zero takes whatever the header says.
    pub fn with_window_bits(mut self, bits: u32) -> Self { self.window_bits = bits; self }

    fn fill(&mut self, input: &mut &[u8], want: usize) -> Result<bool, InflateError> {
        while self.head_have < want {
            let Some(&byte) = input.first() else { return Ok(false); };
            *input = &input[1..];
            self.head[self.head_have] = byte;
            self.head_have += 1;
            let counted = (self.phase == Phase::Header && self.framing == Framing::Gzip)
                || (self.phase == Phase::GzipFields && self.gz_stage != 4);
            if counted { self.note_header(byte); }
        }
        Ok(true)
    }

    fn skip_bytes(&mut self, input: &mut &[u8], left: &mut usize) -> bool {
        while *left > 0 {
            let Some(&byte) = input.first() else { return false; };
            *input = &input[1..];
            self.note_header(byte);
            *left -= 1;
        }
        true
    }

    fn skip_to_zero(&mut self, input: &mut &[u8]) -> bool {
        loop {
            let Some(&byte) = input.first() else { return false; };
            *input = &input[1..];
            self.note_header(byte);
            if byte == 0 { return true; }
        }
    }

    /// Reads the stream header; false when more input is needed.
    fn read_header(&mut self, input: &mut &[u8]) -> Result<bool, InflateError> {
        if self.framing == Framing::Raw { self.phase = Phase::BlockHeader; return Ok(true); }
        if !self.fill(input, if self.framing == Framing::Gzip { 10 } else { 2 })? { return Ok(false); }
        if self.framing == Framing::Auto {
            self.framing = if self.head[0] == 0x1f && self.head[1] == 0x8b { Framing::Gzip } else { Framing::Zlib };
            if self.framing == Framing::Gzip {
                // The two sniffed bytes are part of the gzip header and count towards its CRC.
                self.note_header(self.head[0]);
                self.note_header(self.head[1]);
                return self.read_header(input);
            }
        }
        if self.framing == Framing::Gzip {
            if self.head[0] != 0x1f || self.head[1] != 0x8b { return self.fail("incorrect header check"); }
            if self.head[2] != Z_DEFLATED as u8 { return self.fail("unknown compression method"); }
            self.gz_flags = self.head[3];
            if self.head[3] & 0xE0 != 0 { return self.fail("unknown header flags set"); }
            self.checksum = 0; // the gzip trailer carries a CRC-32
            self.head_have = 0;
            self.gz_stage = 0;
            self.phase = Phase::GzipFields;
            return Ok(true);
        }
        let (method_flags, flags) = (self.head[0], self.head[1]);
        // zlib 1.2.13 checks the header in this order: checksum, method, then the window.
        if ((method_flags as u32) << 8 | flags as u32) % 31 != 0 { return self.fail("incorrect header check"); }
        if method_flags & 0x0F != Z_DEFLATED as u8 { return self.fail("unknown compression method"); }
        let window = u32::from(method_flags >> 4) + 8;
        if window > 15 || (self.window_bits != 0 && window > self.window_bits) { return self.fail("invalid window size"); }
        self.checksum = 1;
        self.trailer_have = 0;
        self.phase = if flags & 0x20 != 0 { Phase::NeedDict } else { Phase::BlockHeader };
        Ok(true)
    }

    /// Skips the optional gzip header fields (RFC 1952: FEXTRA, FNAME, FCOMMENT, FHCRC).
    fn read_gzip_fields(&mut self, input: &mut &[u8]) -> Result<bool, InflateError> {
        loop {
            match self.gz_stage {
                0 => {
                    if self.gz_flags & 0x04 == 0 { self.gz_stage = 2; continue; }
                    if !self.fill(input, 2)? { return Ok(false); }
                    self.skip = u16::from_le_bytes([self.head[0], self.head[1]]) as usize;
                    self.head_have = 0;
                    self.gz_stage = 1;
                }
                1 => {
                    let mut skip = self.skip;
                    let complete = self.skip_bytes(input, &mut skip);
                    self.skip = skip;
                    if !complete { return Ok(false); }
                    self.gz_stage = 2;
                }
                2 => {
                    if self.gz_flags & 0x08 != 0 && !self.skip_to_zero(input) { return Ok(false); }
                    self.gz_stage = 3;
                }
                3 => {
                    if self.gz_flags & 0x10 != 0 && !self.skip_to_zero(input) { return Ok(false); }
                    self.gz_stage = 4;
                }
                4 => {
                    // The block header follows the optional header CRC; the phase must only
                    // change once the field is complete, so a pause inside it resumes here.
                    if self.gz_flags & 0x02 == 0 { self.phase = Phase::BlockHeader; return Ok(true); }
                    if !self.fill(input, 2)? { return Ok(false); }
                    let expected = u16::from_le_bytes([self.head[0], self.head[1]]);
                    if expected != (self.header_crc & 0xFFFF) as u16 { return self.fail("header crc mismatch"); }
                    self.phase = Phase::BlockHeader;
                    return Ok(true);
                }
                _ => { self.phase = Phase::BlockHeader; return Ok(true); }
            }
        }
    }

    /// One atomic take: `None` means the input ended before the value; nothing was consumed.
    fn take_step(bits: &mut Bits, count: u32) -> Result<Option<u32>, InflateError> {
        match bits.take(count) {
            Ok(value) => Ok(Some(value)),
            Err(InflateError::NeedMore) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Hands the bit-reader state back to the stream and reports "more input needed".
    /// Bytes already pulled into the accumulator stay there, the way zlib keeps its `hold`:
    /// they count as consumed, so a one-byte caller makes progress instead of re-feeding the
    /// same byte forever.
    fn pause_header<'a>(&mut self, bits: &mut Bits<'a>, input: &mut &'a [u8], live: &'a [u8]) -> Result<bool, InflateError> {
        *input = &live[bits.pos..];
        (self.acc, self.have, self.used) = (bits.acc, bits.have, bits.used);
        Ok(false)
    }

    /// The header is complete: save the bit state and start the block body at its position.
    fn complete_header<'a>(&mut self, bits: &mut Bits<'a>, input: &mut &'a [u8], live: &'a [u8], block: Block) -> Result<bool, InflateError> {
        *input = &live[bits.pos..];
        (self.acc, self.have, self.used) = (bits.acc, bits.have, bits.used);
        self.begin(self.header.final_block, block);
        Ok(true)
    }

    /// Extends the dynamic header's length list by as much as the input allows. `Ok(false)`
    /// means the list is unfinished and the parse resumes here on the next call.
    fn read_dynamic_lengths(&mut self, bits: &mut Bits) -> Result<bool, InflateError> {
        let total = self.header.lengths.len();
        let mut index = self.header.lengths_filled;
        while index < total {
            let symbol = if let Some((symbol, extra_bits)) = self.header.repeat {
                let Some(extra) = Self::take_step(bits, extra_bits)? else { self.header.lengths_filled = index; return Ok(false); };
                self.header.repeat = None;
                let (value, count) = match symbol {
                    16 => (self.header.lengths[index - 1], 3 + extra as usize),
                    17 => (0, 3 + extra as usize),
                    _ => (0, 11 + extra as usize),
                };
                if index + count > total { return Err(InflateError::Data("invalid bit length repeat")); }
                self.header.lengths[index..index + count].fill(value);
                index += count;
                continue;
            };
            let symbol = match self.header.code_table.as_ref().expect("the dynamic header built its code table").decode(bits, "invalid code lengths set") {
                Ok(symbol) => symbol as usize,
                Err(InflateError::NeedMore) => { self.header.lengths_filled = index; return Ok(false); }
                Err(error) => return Err(error),
            };
            if symbol < 16 {
                self.header.lengths[index] = symbol as u8;
                index += 1;
                continue;
            }
            if symbol == 16 && index == 0 { return Err(InflateError::Data("invalid bit length repeat")); }
            let extra_bits = match symbol { 16 => 2, 17 => 3, _ => 7 };
            self.header.repeat = Some((symbol as u8, extra_bits));
            self.header.lengths_filled = index;
        }
        self.header.lengths_filled = index;
        Ok(true)
    }

    /// Reads one block header incrementally, at any bit position the stream left off at.
    fn read_block_header(&mut self, input: &mut &[u8]) -> Result<bool, InflateError> {
        let live = *input;
        let mut bits = Bits::new(live, self.acc, self.have, self.used);
        loop {
            match self.header.step {
                0 => {
                    let Some(value) = Self::take_step(&mut bits, 1)? else { return self.pause_header(&mut bits, input, live) };
                    self.header.final_block = value == 1;
                    self.header.step = 1;
                }
                1 => {
                    let Some(block_type) = Self::take_step(&mut bits, 2)? else { return self.pause_header(&mut bits, input, live) };
                    match block_type {
                        0 => self.header.step = 2,
                        1 => return self.complete_header(&mut bits, input, live, Block::Fixed),
                        2 => self.header.step = 5,
                        _ => return self.fail("invalid block type"),
                    }
                }
                2 => {
                    // Stored blocks skip to the next byte boundary. 8 * pos - (have - used)
                    // stream bits are consumed, so (have - used) % 8 remain of this byte.
                    let padding = (bits.have - bits.used) % 8;
                    if Self::take_step(&mut bits, padding)?.is_none() { return self.pause_header(&mut bits, input, live); }
                    self.header.step = 3;
                }
                3 => {
                    let Some(length) = Self::take_step(&mut bits, 16)? else { return self.pause_header(&mut bits, input, live) };
                    self.header.stored_len = length as usize;
                    self.header.step = 4;
                }
                4 => {
                    let Some(complement) = Self::take_step(&mut bits, 16)? else { return self.pause_header(&mut bits, input, live) };
                    if self.header.stored_len != (!complement as usize & 0xFFFF) {
                        return self.fail("invalid stored block lengths");
                    }
                    let remaining = self.header.stored_len;
                    return self.complete_header(&mut bits, input, live, Block::Stored { remaining });
                }
                5 => {
                    let Some(value) = Self::take_step(&mut bits, 5)? else { return self.pause_header(&mut bits, input, live) };
                    self.header.literal_count = 257 + value as usize;
                    self.header.step = 6;
                }
                6 => {
                    let Some(value) = Self::take_step(&mut bits, 5)? else { return self.pause_header(&mut bits, input, live) };
                    self.header.distance_count = 1 + value as usize;
                    self.header.step = 7;
                }
                7 => {
                    let Some(value) = Self::take_step(&mut bits, 4)? else { return self.pause_header(&mut bits, input, live) };
                    self.header.code_count = 4 + value as usize;
                    if self.header.literal_count > 286 || self.header.distance_count > 30 {
                        return self.fail("too many length or distance symbols");
                    }
                    self.header.step = 8;
                }
                8 => {
                    const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
                    while self.header.clen_at < self.header.code_count {
                        let symbol = ORDER[self.header.clen_at];
                        let Some(value) = Self::take_step(&mut bits, 3)? else { return self.pause_header(&mut bits, input, live) };
                        self.header.code_lengths[symbol] = value as u8;
                        self.header.clen_at += 1;
                    }
                    match Huffman::build(&self.header.code_lengths, true, "invalid code lengths set") {
                        Ok(table) => self.header.code_table = Some(table),
                        Err(error) => return self.fail(error.message().unwrap_or("invalid code lengths set")),
                    }
                    self.header.lengths = vec![0u8; self.header.literal_count + self.header.distance_count];
                    self.header.lengths_filled = 0;
                    self.header.step = 9;
                }
                9 => match self.read_dynamic_lengths(&mut bits) {
                    Ok(false) => return self.pause_header(&mut bits, input, live),
                    Ok(true) => {
                        if self.header.lengths[256] == 0 { return self.fail("invalid code -- missing end-of-block"); }
                        let literal_count = self.header.literal_count;
                        match (
                            Huffman::build(&self.header.lengths[..literal_count], false, BAD_LENGTHS_SET),
                            Huffman::build(&self.header.lengths[literal_count..], false, BAD_DISTANCES_SET),
                        ) {
                            (Ok(literal), Ok(distance)) => {
                                return self.complete_header(&mut bits, input, live, Block::Dynamic { literal, distance })
                            }
                            (Err(error), _) | (_, Err(error)) => return self.fail(error.message().unwrap_or(BAD_LENGTHS_SET)),
                        }
                    }
                    Err(error) => return self.fail(error.message().unwrap_or("invalid deflate data")),
                },
                _ => unreachable!("the header state machine is closed"),
            }
        }
    }

    fn begin(&mut self, final_block: bool, block: Block) {
        self.final_block = final_block;
        self.block = Some(block);
        self.pending_match = None;
        self.symbol_step = 0;
        self.phase = Phase::Body;
    }

    /// Decodes until the input is used up, the output budget is full or the block ends.
    fn read_body(&mut self, input: &mut &[u8]) -> Result<Body, InflateError> {
        let live = *input;
        let mut bits = Bits::new(live, self.acc, self.have, self.used);
        let mut room = PENDING_TARGET - self.pending.len();
        let mut block = self.block.take().expect("a block body needs a block");
        let outcome = match &mut block {
            Block::Stored { remaining } => self.copy_stored(&mut bits, remaining, &mut room),
            Block::Fixed => { let tables = fixed_tables(); self.decode_symbols(&mut bits, &tables.0, &tables.1, &mut room) }
            Block::Dynamic { literal, distance } => self.decode_symbols(&mut bits, literal, distance, &mut room),
        };
        *input = &live[bits.pos..];
        let body = match outcome {
            Err(error) => return self.fail(error.message().unwrap_or("invalid deflate data")),
            Ok(Body::End) => {
                // The stream ends here: hand whole unread bytes back (the guest's avail_in
                // must not count them) and keep the bit position: a non-final block continues
                // mid-byte.
                bits.settle();
                *input = &live[bits.pos..];
                self.store(&bits);
                self.finish_block();
                return Ok(Body::End);
            }
            Ok(body) => body,
        };
        self.block = Some(block);
        self.store(&bits);
        Ok(body)
    }

    fn copy_stored(&mut self, bits: &mut Bits, remaining: &mut usize, room: &mut usize) -> Result<Body, InflateError> {
        if *remaining == 0 { return Ok(Body::End); }
        // The header's LEN/NLEN reads may have pulled whole bytes into the accumulator;
        // the stored content starts with those, in stream order.
        while (bits.have - bits.used) >= 8 && *remaining > 0 && *room > 0 {
            let byte = ((bits.acc >> bits.used) & 0xFF) as u8;
            self.emit(byte);
            bits.used += 8;
            *remaining -= 1;
            *room -= 1;
        }
        if *remaining == 0 { return Ok(Body::End); }
        let available = bits.input.len() - bits.pos;
        let count = (*remaining).min(available).min(*room);
        if count == 0 { return Ok(if available == 0 { Body::NeedInput } else { Body::Full }); }
        let start = bits.pos;
        for offset in 0..count { let byte = bits.input[start + offset]; self.emit(byte); }
        bits.pos += count;
        *remaining -= count;
        *room -= count;
        Ok(Body::Progress)
    }

    fn decode_symbols(&mut self, bits: &mut Bits, literal: &Huffman, distance: &Huffman, room: &mut usize) -> Result<Body, InflateError> {
        if let Some((left, distance)) = self.pending_match {
            let count = left.min(*room);
            self.copy_match(count, distance);
            *room -= count;
            self.pending_match = if count < left { Some((left - count, distance)) } else { None };
            return Ok(if count < left { Body::Full } else { Body::Progress });
        }
        if *room == 0 { return Ok(Body::Full); }
        // Resumable at every sub-element: the input can run out between the literal code,
        // its extra bits, the distance code and the distance extra bits, and re-entering at
        // the wrong point would consume a code twice and desynchronise the stream.
        loop {
            match self.symbol_step {
                0 => {
                    let symbol = match literal.decode(bits, BAD_LITERAL) {
                        Ok(symbol) => symbol,
                        Err(InflateError::NeedMore) => return Ok(Body::NeedInput),
                        Err(error) => return Err(error),
                    };
                    if symbol < 256 {
                        self.emit(symbol as u8);
                        *room -= 1;
                        return Ok(Body::Progress);
                    }
                    if symbol == 256 { return Ok(Body::End); }
                    let (Some(&base), Some(&extra)) = (LEN_BASE.get(symbol as usize - 257), LEN_EXTRA.get(symbol as usize - 257)) else {
                        return Err(InflateError::Data(BAD_LITERAL));
                    };
                    self.held_symbol = symbol;
                    self.held_length = base as usize;
                    self.symbol_step = if extra == 0 { 2 } else { 1 };
                }
                1 => {
                    let extra = LEN_EXTRA[self.held_symbol as usize - 257] as u32;
                    match bits.take(extra) {
                        Ok(value) => {
                            self.held_length += value as usize;
                            self.symbol_step = 2;
                        }
                        Err(InflateError::NeedMore) => return Ok(Body::NeedInput),
                        Err(error) => return Err(error),
                    }
                }
                2 => {
                    match distance.decode(bits, BAD_DISTANCE) {
                        Ok(code) => {
                            if code as usize >= DIST_BASE.len() { return Err(InflateError::Data(BAD_DISTANCE)); }
                            self.held_dist = code;
                            self.symbol_step = 3;
                        }
                        Err(InflateError::NeedMore) => return Ok(Body::NeedInput),
                        Err(error) => return Err(error),
                    }
                }
                _ => {
                    let extra = DIST_EXTRA[self.held_dist as usize] as u32;
                    let dist = match bits.take(extra) {
                        Ok(value) => DIST_BASE[self.held_dist as usize] as usize + value as usize,
                        Err(InflateError::NeedMore) => return Ok(Body::NeedInput),
                        Err(error) => return Err(error),
                    };
                    if dist > self.window_filled { return Err(InflateError::Data("invalid distance too far back")); }
                    self.symbol_step = 0;
                    let length = self.held_length;
                    let count = length.min(*room);
                    self.copy_match(count, dist);
                    *room -= count;
                    if count < length { self.pending_match = Some((length - count, dist)); return Ok(Body::Full); }
                    return Ok(Body::Progress);
                }
            }
        }
    }

    fn copy_match(&mut self, count: usize, distance: usize) {
        for _ in 0..count {
            let byte = self.window[(self.window_pos + WINDOW - distance) & WINDOW_MASK];
            self.emit(byte);
        }
    }

    fn emit(&mut self, byte: u8) {
        self.pending.push_back(byte);
        self.window[self.window_pos] = byte;
        self.window_pos = (self.window_pos + 1) & WINDOW_MASK;
        if self.window_filled < WINDOW { self.window_filled += 1; }
    }

    /// Ends the block. The trailer of a final block starts on the next byte boundary, so the rest
    /// of the current partial byte is dropped; a non-final block continues at the exact bit
    /// position, so its reader state is kept for the next header.
    fn finish_block(&mut self) {
        self.block = None;
        self.pending_match = None;
        if self.final_block {
            (self.acc, self.have, self.used) = (0, 0, 0);
            self.phase = match self.framing { Framing::Raw => Phase::Done, _ => Phase::Trailer };
            self.trailer_have = 0;
        } else {
            self.phase = Phase::BlockHeader;
            self.header = Box::default();
        }
    }

    fn read_trailer(&mut self, input: &mut &[u8]) -> Result<bool, InflateError> {
        let want = if self.framing == Framing::Gzip { 8 } else { 4 };
        while self.trailer_have < want {
            let Some(&byte) = input.first() else { return Ok(false); };
            *input = &input[1..];
            self.trailer[self.trailer_have] = byte;
            self.trailer_have += 1;
        }
        if self.framing == Framing::Gzip {
            let crc = u32::from_le_bytes(self.trailer[0..4].try_into().unwrap());
            let size = u32::from_le_bytes(self.trailer[4..8].try_into().unwrap());
            if crc != self.checksum { return self.fail("incorrect data check"); }
            if size != self.size as u32 { return self.fail("incorrect length check"); }
        } else {
            let adler = u32::from_be_bytes(self.trailer[0..4].try_into().unwrap());
            if adler != self.checksum { return self.fail("incorrect data check"); }
        }
        self.phase = Phase::Done;
        Ok(true)
    }
}

/// Result of one-shot decoding: what was produced and consumed, and how it ended.
#[derive(Debug)]
pub struct InflateOutcome {
    pub output: Vec<u8>,
    pub consumed: usize,
    pub result: Result<(), InflateError>,
}

/// Decodes up to the end of the stream or until `capacity` output bytes exist. Output produced
/// before a failure is kept, as `uncompress2` reports it through `destLen`.
pub fn inflate_bounded(data: &[u8], framing: Framing, capacity: usize) -> InflateOutcome {
    let mut decoder = Inflater::new(framing);
    let mut input = data;
    let mut output = Vec::new();
    let result = loop {
        if decoder.pending_len() > 0 {
            if output.len() >= capacity { break Err(InflateError::TooLarge); }
            let room = capacity - output.len();
            decoder.copy_out(&mut output, room);
            continue;
        }
        match decoder.status() {
            StreamState::Finished => break Ok(()),
            StreamState::NeedsDictionary => break Err(InflateError::NeedDict),
            StreamState::Failed(text) => break Err(InflateError::Data(text)),
            StreamState::Open => {}
        }
        if input.is_empty() { break Err(InflateError::NeedMore); }
        // The status decides what a decode error means; `step` only moves the decoder.
        let _ = decoder.step(&mut input);
    };
    InflateOutcome { output, consumed: data.len() - input.len(), result }
}

/// Decodes a complete framed stream. Returns (output, bytes consumed).
pub fn inflate_stream(data: &[u8], framing: Framing) -> Result<(Vec<u8>, usize), InflateError> {
    let outcome = inflate_bounded(data, framing, usize::MAX);
    outcome.result?;
    Ok((outcome.output, outcome.consumed))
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

const HASH_BITS: u32 = 15;
const HASH_SIZE: usize = 1 << HASH_BITS;
const MAX_CHAIN: usize = 32;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
/// zlib drops 3-byte matches that are farther back than this.
const TOO_FAR: usize = 4096;

/// Raw DEFLATE: one final fixed-Huffman block with greedy hash-chain LZ77. The chains live in
/// fixed-size arrays indexed by position modulo the window, so memory never grows with the
/// input. Any candidate is compared with the real bytes, so a stale ring entry can only cost a
/// missed match, never a wrong one.
pub fn deflate_fixed(data: &[u8]) -> Vec<u8> { deflate_fixed_in_window(data, 15) }

/// `deflate_fixed` with matches no farther back than `window_bits` (8..=15) allow, which is what
/// a decoder opened with the same windowBits can reach.
fn deflate_fixed_in_window(data: &[u8], window_bits: u32) -> Vec<u8> {
    let (window, mask) = (1usize << window_bits, (1usize << window_bits) - 1);
    let mut w = BitWriter::new();
    w.put(1, 1); w.put(1, 2);
    let mut head = vec![0u32; HASH_SIZE];
    let mut prev = vec![0u32; window];
    let hash = |p: usize| -> usize {
        (((data[p] as u32) << 16 | (data[p + 1] as u32) << 8 | data[p + 2] as u32).wrapping_mul(0x9E37_79B1) >> (32 - HASH_BITS)) as usize
    };
    let mut i = 0usize;
    while i < data.len() {
        let mut best = (0usize, 0usize);
        if i + MIN_MATCH <= data.len() {
            let mut candidate = head[hash(i)];
            let mut chain = 0usize;
            while candidate != 0 && chain < MAX_CHAIN {
                // Slot values are (position mod window) + 1; zero means empty.
                let ring = candidate as usize - 1;
                let distance = (i + window - ring) & mask;
                // The slot is this very position, or exactly one window back: neither is usable.
                if distance == 0 { break; }
                let start = i - distance;
                if data[start..start + best.0] == data[i..i + best.0] {
                    let limit = MAX_MATCH.min(data.len() - i);
                    let mut len = 0usize;
                    while len < limit && data[start + len] == data[i + len] { len += 1; }
                    if len > best.0 { best = (len, distance); }
                }
                candidate = prev[ring];
                chain += 1;
            }
        }
        let step = if best.0 >= MIN_MATCH && !(best.0 == MIN_MATCH && best.1 > TOO_FAR) {
            let (len, distance) = best;
            let s = LEN_BASE.iter().rposition(|&b| b as usize <= len).unwrap();
            let d = DIST_BASE.iter().rposition(|&b| b as usize <= distance).unwrap();
            put_fixed_literal(&mut w, 257 + s as u32);
            w.put((len - LEN_BASE[s] as usize) as u32, LEN_EXTRA[s] as u32);
            w.put_code(d as u32, 5);
            w.put((distance - DIST_BASE[d] as usize) as u32, DIST_EXTRA[d] as u32);
            len
        } else { put_fixed_literal(&mut w, data[i] as u32); 1 };
        // Every position of the match (or the literal) enters the hash chains; the hash needs
        // three bytes, so positions closer than that to the end are skipped.
        let hash_end = data.len().saturating_sub(2);
        for p in i..(i + step).min(hash_end) {
            let key = hash(p);
            prev[p & mask] = head[key];
            head[key] = (p & mask) as u32 + 1;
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

/// zlib header for a level and a 32 KiB window.
fn zlib_header(level: i32) -> [u8; 2] { zlib_header_for(level, 15) }

/// zlib header as `deflate` writes it: method 8, CINFO from the window size (8..=15 bits), and
/// FLEVEL from the level, with check bits that make the header divisible by 31.
fn zlib_header_for(level: i32, window_bits: u32) -> [u8; 2] {
    let level_flags = if level < 2 { 0 } else if level < 6 { 1 } else if level == 6 { 2 } else { 3 };
    let mut header = (Z_DEFLATED as u32 + ((window_bits - 8) << 4)) << 8 | (level_flags << 6);
    header += 31 - (header % 31);
    [(header >> 8) as u8, header as u8]
}

/// gzip header as `deflate` writes it: no name, comment or extra data, zero time, Unix.
fn gz_header(level: i32) -> [u8; 10] {
    let extra_flags = if level == 9 { 2 } else if level < 2 { 4 } else { 0 };
    [0x1f, 0x8b, Z_DEFLATED as u8, 0, 0, 0, 0, 0, extra_flags, 3]
}

/// One-shot zlib stream: level 0 stores, any other level uses the fixed-Huffman encoder.
pub fn zlib_compress(data: &[u8], level: i32) -> Vec<u8> {
    let level = if level == -1 { 6 } else { level };
    let mut out = Vec::from(&zlib_header(level));
    out.extend(if level == 0 { deflate_stored(data, true) } else { deflate_fixed(data) });
    out.extend_from_slice(&adler32_update(1, data).to_be_bytes());
    out
}

// ---------------------------------------------------------------- guest z_stream

const NEXT_IN: u64 = 0; const AVAIL_IN: u64 = 8; const TOTAL_IN: u64 = 16;
const NEXT_OUT: u64 = 24; const AVAIL_OUT: u64 = 32; const TOTAL_OUT: u64 = 40;
const MSG: u64 = 48; const STATE: u64 = 56; const DATA_TYPE: u64 = 88; const ADLER: u64 = 96;

/// State of one `deflate` stream.
#[derive(Debug)]
pub struct DeflateStream {
    framing: Framing,
    level: i32,
    /// Log2 of the match window the framing header declares (8..=15); matches never reach back
    /// farther than this.
    window_bits: u32,
    /// Input accepted with `Z_NO_FLUSH`, waiting for a flush.
    input: Vec<u8>,
    /// Encoded bytes; `taken` of them have been written to the guest.
    pending: Vec<u8>,
    taken: usize,
    /// True once the first flush has emitted bytes (the framing header included).
    started: bool,
    finished: bool,
    /// Checksum of all input consumed so far: Adler-32, or CRC-32 for gzip framing.
    checksum: u32,
    /// Input bytes consumed so far (gzip `ISIZE`).
    size: u64,
}

impl DeflateStream {
    fn new(framing: Framing, level: i32, window_bits: u32) -> Self {
        Self {
            framing, level, window_bits, input: Vec::new(), pending: Vec::new(), taken: 0, started: false, finished: false,
            checksum: if framing == Framing::Gzip { 0 } else { 1 }, size: 0,
        }
    }

    /// `deflateEnd` fails on a stream whose first block was written but never finished.
    fn busy(&self) -> bool { self.started && !self.finished }
}

/// Framing and window bits `inflateInit2_(windowBits)` accepts (zlib 1.2.13 `inflateReset2`).
/// Besides the documented ranges, 0 means "the header decides", 16 is gzip-only and 32 is
/// gzip-or-zlib, each with the window taken from the header.
fn inflate_framing(bits: i32) -> Option<(Framing, u32)> {
    match bits {
        -15..=-8 => Some((Framing::Raw, -bits as u32)),
        0 => Some((Framing::Zlib, 0)),
        8..=15 => Some((Framing::Zlib, bits as u32)),
        16 => Some((Framing::Gzip, 0)),
        24..=31 => Some((Framing::Gzip, (bits - 16) as u32)),
        32 => Some((Framing::Auto, 0)),
        40..=47 => Some((Framing::Auto, (bits - 32) as u32)),
        _ => None,
    }
}

/// Framing and window bits `deflateInit2_(windowBits)` accepts (zlib 1.2.13 `deflateInit2_`):
/// 8..15 writes a zlib header, 25..31 a gzip wrapper, -15..-9 none. zlib rejects an 8-bit
/// window except for plain zlib streams, where it quietly uses 9 bits instead.
fn deflate_framing(bits: i32) -> Option<(Framing, u32)> {
    match bits {
        -15..=-9 => Some((Framing::Raw, -bits as u32)),
        8..=15 => Some((Framing::Zlib, if bits == 8 { 9 } else { bits as u32 })),
        25..=31 => Some((Framing::Gzip, (bits - 16) as u32)),
        _ => None,
    }
}

fn rd32(m: &GuestMemory, a: u64) -> Result<u32, String> { m.read_u32(a).map_err(|e| format!("z_stream read: {e:?}")) }
fn rd64(m: &GuestMemory, a: u64) -> Result<u64, String> { m.read_u64(a).map_err(|e| format!("z_stream read: {e:?}")) }
fn wr32(m: &mut GuestMemory, a: u64, v: u32) -> Result<(), String> { m.write_u32(a, v).map_err(|e| format!("z_stream write: {e:?}")) }
fn wr64(m: &mut GuestMemory, a: u64, v: u64) -> Result<(), String> { m.write_u64(a, v).map_err(|e| format!("z_stream write: {e:?}")) }

fn consume_input(m: &mut GuestMemory, strm: u64, n: usize) -> Result<(), String> {
    let (ptr, len) = (rd64(m, strm + NEXT_IN)?, rd32(m, strm + AVAIL_IN)? as usize);
    wr64(m, strm + NEXT_IN, ptr + n as u64)?;
    wr32(m, strm + AVAIL_IN, (len - n) as u32)?;
    let total = rd64(m, strm + TOTAL_IN)?;
    wr64(m, strm + TOTAL_IN, total + n as u64)
}

/// Writes as many pending bytes as `avail_out` allows; returns how many.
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

/// zlib 1.2.13 checks the version and the struct size before it looks at anything else.
fn init_error(memory: &GuestMemory, address: u64, version: u64, stream_size: u64) -> Option<i32> {
    if version == 0 || memory.read_u8(version).unwrap_or(0) != ZLIB_VERSION.as_bytes()[0] || stream_size != Z_STREAM_SIZE {
        return Some(Z_VERSION_ERROR);
    }
    if address == 0 { return Some(Z_STREAM_ERROR); }
    None
}

/// Resets the guest-visible fields the way `*ResetKeep` does.
fn write_init(memory: &mut GuestMemory, address: u64, adler: Option<u64>, data_type: Option<u32>) -> Result<(), String> {
    for offset in [TOTAL_IN, TOTAL_OUT, MSG] { wr64(memory, address + offset, 0)?; }
    if let Some(value) = adler { wr64(memory, address + ADLER, value)?; }
    if let Some(value) = data_type { wr32(memory, address + DATA_TYPE, value)?; }
    // The `state` field must be non-null for guest code that treats NULL as "not initialised".
    wr64(memory, address + STATE, address | 1)
}

fn set_msg(libc: &SharedLibcState, memory: &mut GuestMemory, strm: u64, message: Option<&'static str>) -> Result<(), String> {
    if let Some(text) = message {
        let pointer = static_text(libc, memory, text)?;
        wr64(memory, strm + MSG, pointer)?;
    }
    Ok(())
}

/// One `inflate` call. Returns (code, `msg` text, output bytes written).
fn inflate_call(m: &mut GuestMemory, strm: u64, flush: i32, decoder: &mut Inflater) -> Result<(i32, Option<&'static str>, usize), String> {
    // inflate() rejects a missing output buffer and input without a buffer before anything else.
    let mut out_pointer = rd64(m, strm + NEXT_OUT)?;
    if out_pointer == 0 { return Ok((Z_STREAM_ERROR, None, 0)); }
    let (in_pointer, in_avail) = (rd64(m, strm + NEXT_IN)?, rd32(m, strm + AVAIL_IN)? as usize);
    if in_pointer == 0 && in_avail != 0 { return Ok((Z_STREAM_ERROR, None, 0)); }
    let input: Vec<u8> = if in_avail == 0 { Vec::new() } else { m.read_bytes(in_pointer, in_avail).map_err(|e| format!("z_stream next_in: {e:?}"))? };
    let (mut at, mut accounted, mut written) = (0usize, 0usize, 0usize);
    // inf_leave: Z_OK becomes Z_BUF_ERROR when the input is used up together with the output
    // room, or when Z_FINISH did not reach the end.
    let stalled = |input_left: usize| if input_left == 0 || flush == Z_FINISH { Z_BUF_ERROR } else { Z_OK };
    let (code, message) = loop {
        if decoder.pending_len() > 0 {
            let room = rd32(m, strm + AVAIL_OUT)? as usize;
            let count = room.min(decoder.pending_head().len());
            if count > 0 {
                decoder.deliver(m, out_pointer, count)?;
                out_pointer += count as u64;
                wr64(m, strm + NEXT_OUT, out_pointer)?;
                wr32(m, strm + AVAIL_OUT, (room - count) as u32)?;
                wr64(m, strm + TOTAL_OUT, rd64(m, strm + TOTAL_OUT)? + count as u64)?;
                written += count;
                continue;
            }
        }
        match decoder.status() {
            StreamState::Finished => break (Z_STREAM_END, None),
            // `adler` carries the dictionary id the header announced.
            StreamState::NeedsDictionary => {
                wr64(m, strm + ADLER, decoder.checksum() as u64)?;
                break (Z_NEED_DICT, None);
            }
            StreamState::Failed(text) => break (Z_DATA_ERROR, Some(text)),
            StreamState::Open => {}
        }
        // Input used up: the call ends here, as a buffer error when nothing can be produced
        // either (the window is full) or Z_FINISH did not reach the end.
        if at == input.len() {
            let window_full = decoder.pending_len() > 0 || rd32(m, strm + AVAIL_OUT)? == 0;
            break (if window_full || flush == Z_FINISH { Z_BUF_ERROR } else { Z_OK }, None);
        }
        // The status decides what a decode error means; `step` only moves the decoder. With a
        // full window the decoder keeps reading input, as zlib does, until about 16 KiB are
        // waiting; then the call has to end and report the input it did not take.
        let mut slice = &input[at..];
        let _ = decoder.step(&mut slice);
        let before = at;
        at = input.len() - slice.len();
        if at > accounted {
            consume_input(m, strm, at - accounted)?;
            accounted = at;
        }
        // Nothing moved although input is left: the decoder needs output room.
        if at == before && decoder.status() == StreamState::Open { break (stalled(input.len() - at), None); }
    };
    if written > 0 && decoder.framing() != Framing::Raw { wr64(m, strm + ADLER, decoder.checksum() as u64)?; }
    wr32(m, strm + DATA_TYPE, decoder.data_type() as u32)?;
    Ok((code, message, written))
}

/// One `deflate` call. Returns (code, `msg` text).
fn deflate_call(m: &mut GuestMemory, strm: u64, flush: i32, stream: &mut DeflateStream) -> Result<(i32, Option<&'static str>), String> {
    let out_pointer = rd64(m, strm + NEXT_OUT)?;
    if out_pointer == 0 { return Ok((Z_STREAM_ERROR, Some("stream error"))); }
    let (in_pointer, in_avail) = (rd64(m, strm + NEXT_IN)?, rd32(m, strm + AVAIL_IN)? as usize);
    if in_pointer == 0 && in_avail != 0 { return Ok((Z_STREAM_ERROR, Some("stream error"))); }
    if stream.finished && flush != Z_FINISH { return Ok((Z_STREAM_ERROR, Some("stream error"))); }
    // "User must not provide more input after the first FINISH."
    if stream.finished && in_avail != 0 { return Ok((Z_BUF_ERROR, Some("buffer error"))); }
    let consumed = if in_avail == 0 { 0 } else {
        let bytes = m.read_bytes(in_pointer, in_avail).map_err(|e| format!("z_stream next_in: {e:?}"))?;
        stream.checksum = if stream.framing == Framing::Gzip { crc32_update(stream.checksum, &bytes) } else { adler32_update(stream.checksum, &bytes) };
        stream.input.extend_from_slice(&bytes);
        consume_input(m, strm, bytes.len())?;
        bytes.len()
    };
    // zlib writes the framing header on the first call, whatever the flush (INIT_STATE).
    if !stream.started {
        match stream.framing {
            Framing::Zlib => stream.pending.extend_from_slice(&zlib_header_for(stream.level, stream.window_bits)),
            Framing::Gzip => stream.pending.extend_from_slice(&gz_header(stream.level)),
            Framing::Raw | Framing::Auto => {}
        }
        stream.started = true;
    }
    if !stream.finished && flush != Z_NO_FLUSH {
        let data = std::mem::take(&mut stream.input);
        stream.size += data.len() as u64;
        if flush == Z_FINISH {
            stream.pending.extend(if stream.level == 0 { deflate_stored(&data, true) } else { deflate_fixed_in_window(&data, stream.window_bits) });
            match stream.framing {
                Framing::Zlib => stream.pending.extend_from_slice(&stream.checksum.to_be_bytes()),
                Framing::Gzip => {
                    stream.pending.extend_from_slice(&stream.checksum.to_le_bytes());
                    stream.pending.extend_from_slice(&(stream.size as u32).to_le_bytes());
                }
                Framing::Raw | Framing::Auto => {}
            }
            stream.finished = true;
        } else {
            // A flush emits what was held as stored blocks. Sync and full flushes add the empty
            // stored block that byte-aligns the stream, like zlib.
            if !data.is_empty() { stream.pending.extend(deflate_stored(&data, false)); }
            if flush != Z_BLOCK { stream.pending.extend_from_slice(&[0, 0, 0, 0xFF, 0xFF]); }
        }
    }
    let produced = flush_out(m, strm, &stream.pending, &mut stream.taken)?;
    if stream.framing != Framing::Raw { wr64(m, strm + ADLER, stream.checksum as u64)?; }
    if stream.finished && stream.taken == stream.pending.len() { return Ok((Z_STREAM_END, None)); }
    let code = if consumed == 0 && produced == 0 { Z_BUF_ERROR } else { Z_OK };
    Ok((code, if code == Z_BUF_ERROR { Some("buffer error") } else { None }))
}

fn error_text(code: i32) -> &'static str {
    match code {
        2 => "need dictionary", 1 => "stream end", 0 => "", -1 => "file error", -2 => "stream error",
        -3 => "data error", -4 => "insufficient memory", -5 => "buffer error", -6 => "incompatible version",
        _ => "",
    }
}

pub fn call(name: &str, args: &[Arm64AbiValue], memory: &mut GuestMemory, libc: &SharedLibcState) -> Result<Ret, String> {
    let int = |k: usize| -> u64 { match args.get(k) { Some(Arm64AbiValue::Integer(v)) => *v, _ => 0 } };
    let s32 = |k: usize| int(k) as u32 as i32;
    let s64 = |k: usize| int(k) as i64;
    let ret = |v: i32| Ok(Ret::Int(v as i64 as u64));
    match name {
        "zlibVersion" => Ok(Ret::Int(static_text(libc, memory, ZLIB_VERSION)?)),
        "zError" => Ok(Ret::Int(static_text(libc, memory, error_text(s32(0)))?)),
        "crc32" | "adler32" => {
            let (initial, ptr, len) = (int(0) as u32, int(1), int(2) as u32 as usize);
            if ptr == 0 { return Ok(Ret::Int(if name == "crc32" { 0 } else { 1 })); }
            let data = memory.read_bytes(ptr, len).map_err(|e| format!("{name}: {e:?}"))?;
            Ok(Ret::Int(if name == "crc32" { crc32_update(initial, &data) } else { adler32_update(initial, &data) } as u64))
        }
        "compressBound" => { let n = int(0); Ok(Ret::Int(n.wrapping_add((n >> 12).wrapping_add((n >> 14).wrapping_add(n >> 25).wrapping_add(13))))) }
        "compress" | "compress2" => {
            let (dest, dest_len_ptr, src, src_len) = (int(0), int(1), int(2), int(3) as usize);
            let level = if name == "compress2" { s32(4) } else { -1 };
            // compress2 clears *destLen at entry and leaves there the number of bytes written.
            let room = rd64(memory, dest_len_ptr)?;
            wr64(memory, dest_len_ptr, 0)?;
            let data = memory.read_bytes(src, src_len).map_err(|e| format!("compress: {e:?}"))?;
            if !(-1..=9).contains(&level) { return ret(Z_STREAM_ERROR); }
            let packed = zlib_compress(&data, level);
            let written = (room as usize).min(packed.len());
            if written > 0 { memory.write_bytes(dest, &packed[..written]).map_err(|e| format!("compress: {e:?}"))?; }
            wr64(memory, dest_len_ptr, written as u64)?;
            ret(if written == packed.len() { Z_OK } else { Z_BUF_ERROR })
        }
            "uncompress" => {
            let (dest, dest_len_ptr, src, src_len) = (int(0), int(1), int(2), int(3) as usize);
            let room = rd64(memory, dest_len_ptr)?;
            wr64(memory, dest_len_ptr, 0)?;
            let data = memory.read_bytes(src, src_len).map_err(|e| format!("uncompress: {e:?}"))?;
            let outcome = inflate_bounded(&data, Framing::Zlib, room as usize);
            let written = outcome.output.len();
            if written > 0 { memory.write_bytes(dest, &outcome.output).map_err(|e| format!("uncompress: {e:?}"))?; }
            if room > 0 { wr64(memory, dest_len_ptr, written as u64)?; }
            ret(match (outcome.result, room) {
                (Ok(()), _) => Z_OK,
                // Without a destination only an empty stream is accepted.
                (_, 0) => Z_DATA_ERROR,
                (Err(InflateError::TooLarge), _) => Z_BUF_ERROR,
                // Truncated input is a data error, unless the output was filled exactly; zlib
                // tells those apart by whether any destination room was left.
                (Err(InflateError::NeedMore), _) if written as u64 == room => Z_BUF_ERROR,
                (Err(_), _) => Z_DATA_ERROR,
            })
        }
        "deflateInit_" | "deflateInit2_" => {
            let strm = int(0);
            let (level, method, window, mem_level, strategy, version, stream_size) = if name == "deflateInit_" {
                (s32(1), Z_DEFLATED, 15, 8, 0, int(2), s64(3))
            } else { (s32(1), s32(2), s32(3), s32(4), s32(5), int(6), s64(7)) };
            if let Some(error) = init_error(memory, strm, version, stream_size as u64) { return ret(error); }
            // zlib clears `msg` before it validates anything else, so a failed init leaves none.
            wr64(memory, strm + MSG, 0)?;
            let valid = (-1..=9).contains(&level) && method == Z_DEFLATED && (1..=9).contains(&mem_level) && (0..=Z_FIXED).contains(&strategy);
            let Some((framing, window_bits)) = deflate_framing(window).filter(|_| valid) else { return ret(Z_STREAM_ERROR) };
            let checksum = if framing == Framing::Gzip { 0 } else { 1 };
            write_init(memory, strm, Some(checksum), Some(Z_UNKNOWN))?;
            put_stream(libc, strm, ZStream::Deflate(Box::new(DeflateStream::new(framing, level, window_bits))))?;
            ret(Z_OK)
        }
        "inflateInit_" | "inflateInit2_" => {
            let strm = int(0);
            let (window, version, stream_size) = if name == "inflateInit_" { (15, int(1), s64(2)) } else { (s32(1), int(2), s64(3)) };
            if let Some(error) = init_error(memory, strm, version, stream_size as u64) { return ret(error); }
            wr64(memory, strm + MSG, 0)?;
            let Some((framing, window_bits)) = inflate_framing(window) else { return ret(Z_STREAM_ERROR) };
            let adler = match framing { Framing::Gzip => Some(0), Framing::Raw => None, _ => Some(1) };
            write_init(memory, strm, adler, None)?;
            put_stream(libc, strm, ZStream::Inflate(Box::new(Inflater::new(framing).with_window_bits(window_bits))))?;
            ret(Z_OK)
        }
        "deflate" => {
            let (strm, flush) = (int(0), s32(1));
            if flush > Z_BLOCK || flush < 0 { return ret(Z_STREAM_ERROR); }
            let mut stream = match take_stream(libc, strm) {
                Ok(ZStream::Deflate(stream)) => stream,
                Ok(other) => { put_stream(libc, strm, other)?; return ret(Z_STREAM_ERROR); }
                Err(code) => return ret(code),
            };
            let outcome = deflate_call(memory, strm, flush, &mut stream);
            put_stream(libc, strm, ZStream::Deflate(stream))?;
            let (code, message) = outcome?;
            set_msg(libc, memory, strm, message)?;
            ret(code)
        }
        "inflate" => {
            let (strm, flush) = (int(0), s32(1));
            let mut decoder = match take_stream(libc, strm) {
                Ok(ZStream::Inflate(decoder)) => decoder,
                Ok(other) => { put_stream(libc, strm, other)?; return ret(Z_STREAM_ERROR); }
                Err(code) => return ret(code),
            };
            let outcome = inflate_call(memory, strm, flush, &mut decoder);
            put_stream(libc, strm, ZStream::Inflate(decoder))?;
            let (code, message, _) = outcome?;
            set_msg(libc, memory, strm, message)?;
            ret(code)
        }
        "deflateEnd" | "inflateEnd" => {
            let strm = int(0);
            let taken = take_stream(libc, strm);
            let (removed, busy) = match taken {
                Ok(ZStream::Deflate(stream)) if name == "deflateEnd" => (true, stream.busy()),
                Ok(ZStream::Inflate(_)) if name == "inflateEnd" => (true, false),
                Ok(other) => { put_stream(libc, strm, other)?; (false, false) }
                Err(_) => (false, false),
            };
            if !removed { return ret(Z_STREAM_ERROR); }
            wr64(memory, strm + STATE, 0)?;
            ret(if busy { Z_DATA_ERROR } else { Z_OK })
        }
        "deflateReset" | "inflateReset" => {
            let strm = int(0);
            let taken = take_stream(libc, strm);
            let replacement = match taken {
                Ok(ZStream::Deflate(stream)) if name == "deflateReset" => {
                    let fresh = DeflateStream::new(stream.framing, stream.level, stream.window_bits);
                    write_init(memory, strm, Some(fresh.checksum as u64), Some(Z_UNKNOWN))?;
                    ZStream::Deflate(Box::new(fresh))
                }
                Ok(ZStream::Inflate(decoder)) if name == "inflateReset" => {
                    let (framing, window_bits) = (decoder.requested_framing(), decoder.window_bits);
                    write_init(memory, strm, match framing { Framing::Gzip => Some(0), Framing::Raw => None, _ => Some(1) }, None)?;
                    ZStream::Inflate(Box::new(Inflater::new(framing).with_window_bits(window_bits)))
                }
                Ok(other) => { put_stream(libc, strm, other)?; return ret(Z_STREAM_ERROR); }
                Err(code) => return ret(code),
            };
            put_stream(libc, strm, replacement)?;
            ret(Z_OK)
        }
        "inflateReset2" => {
            let (strm, bits) = (int(0), s32(1));
            let Some((framing, window_bits)) = inflate_framing(bits) else { return ret(Z_STREAM_ERROR); };
            let taken = take_stream(libc, strm);
            match taken {
                Ok(ZStream::Inflate(_)) => {
                    write_init(memory, strm, match framing { Framing::Gzip => Some(0), Framing::Raw => None, _ => Some(1) }, None)?;
                    put_stream(libc, strm, ZStream::Inflate(Box::new(Inflater::new(framing).with_window_bits(window_bits))))?;
                    ret(Z_OK)
                }
                Ok(other) => { put_stream(libc, strm, other)?; ret(Z_STREAM_ERROR) }
                Err(code) => ret(code),
            }
        }
        "deflateParams" => {
            // Validated and accepted without changing the already-chosen framing:
            // the streaming writer never re-configures mid-flight.
            let (strm, level, strategy) = (int(0), s32(1), s32(2));
            let params_ok = (-1..=9).contains(&level) && (0..=4).contains(&strategy);
            let taken = take_stream(libc, strm);
            match taken {
                Ok(stream) if params_ok => { put_stream(libc, strm, stream)?; ret(Z_OK) }
                Ok(other) => { put_stream(libc, strm, other)?; ret(Z_STREAM_ERROR) }
                Err(code) => ret(code),
            }
        }
        // ---------------- gz* : gzip FILE layer over the sandbox filesystem ----------------
        "gzopen" => {
            let (path_pointer, mode_pointer) = (int(0), int(1));
            let path = crate::libc_fs::guest_string(memory, path_pointer)
                .map_err(|e| format!("gzopen path: {e}"))?;
            let mode = crate::libc_fs::guest_string(memory, mode_pointer)
                .unwrap_or_else(|_| "rb".to_owned());
            let mut state = lock(libc)?;
            let Some(host) = crate::libc_fs::to_host(&state.fs, &path) else { return Ok(Ret::Int(0)); };
            let writing = mode.contains('w');
            let appending = mode.contains('a');
            let file = std::fs::OpenOptions::new()
                .read(!writing && !appending || mode.contains('+'))
                .write(writing || appending)
                .create(writing || appending)
                .truncate(writing)
                .append(appending)
                .open(&host)
                .map_err(|e| format!("gzopen {}: {e}", host.display()))?;
            state.zlib.next_gz_handle += 1;
            let handle = 0x5000_0000_0000u64 + state.zlib.next_gz_handle;
            let gz = if writing || appending {
                let mut gz = GzFile::new_writing(file);
                if appending {
                    // Resuming a gzip stream mid-file is not reconstructible here;
                    // start a fresh member at the end like zlib's gzopen("ab").
                    let _ = gz.file.seek(std::io::SeekFrom::End(0));
                }
                gz
            } else {
                GzFile::new_reading(file)
            };
            state.zlib.gz_files.insert(handle, gz);
            Ok(Ret::Int(handle))
        }
        "gzclose" => {
            let handle = int(0);
            let mut state = lock(libc)?;
            let Some(mut gz) = state.zlib.gz_files.remove(&handle) else { return ret(Z_ERRNO) };
            if gz.writing {
                gz.flush_stored(true)?;
                gz.file.write_all(&gz.crc.to_le_bytes()).map_err(|e| format!("gz trailer: {e}"))?;
                gz.file.write_all(&gz.total.to_le_bytes()).map_err(|e| format!("gz trailer: {e}"))?;
                gz.file.flush().map_err(|e| format!("gz flush: {e}"))?;
            }
            ret(Z_OK)
        }
        "gzread" => {
            let (handle, buffer, wanted) = (int(0), int(1), int(2) as usize);
            let mut state = lock(libc)?;
            let Some(gz) = state.zlib.gz_files.get_mut(&handle) else { return ret(Z_ERRNO) };
            if gz.writing { return ret(Z_ERRNO) };
            let mut delivered = 0usize;
            while delivered < wanted {
                if gz.read_buffer.is_empty() && !gz.eof {
                    gz.fill_read_buffer()?;
                }
                if gz.read_buffer.is_empty() { break; }
                let take = (wanted - delivered).min(gz.read_buffer.len());
                let chunk: Vec<u8> = gz.read_buffer.drain(..take).collect();
                memory.write_bytes(buffer + delivered as u64, &chunk)
                    .map_err(|e| format!("gzread buffer: {e:?}"))?;
                delivered += chunk.len();
            }
            Ok(Ret::Int(delivered as i64 as u64))
        }
        "gzwrite" => {
            let (handle, buffer, count) = (int(0), int(1), int(2) as usize);
            let data = memory.read_bytes(buffer, count.min(64 * 1024 * 1024))
                .map_err(|e| format!("gzwrite buffer: {e:?}"))?;
            let mut state = lock(libc)?;
            let Some(gz) = state.zlib.gz_files.get_mut(&handle) else { return ret(Z_ERRNO) };
            if !gz.writing { return ret(Z_ERRNO) };
            gz.track(&data);
            gz.pending_stored.extend_from_slice(&data);
            if gz.pending_stored.len() >= 32 * 1024 { gz.flush_stored(false)?; }
            Ok(Ret::Int(count as i64 as u64))
        }
        "gzputs" => {
            let (handle, text_pointer) = (int(0), int(1));
            let data = crate::libc_fs::guest_string(memory, text_pointer)
                .map_err(|e| format!("gzputs text: {e}"))?;
            let mut state = lock(libc)?;
            let Some(gz) = state.zlib.gz_files.get_mut(&handle) else { return ret(-1) };
            if !gz.writing { return ret(Z_ERRNO) };
            gz.track(data.as_bytes());
            gz.pending_stored.extend_from_slice(data.as_bytes());
            gz.pending_stored.push(b'\n');
            if gz.pending_stored.len() >= 32 * 1024 { gz.flush_stored(false)?; }
            Ok(Ret::Int(data.len() as i64 as u64))
        }
        "gzgets" => {
            // Reads like fgets: stops at a newline, always NUL-terminates.
            let (handle, buffer, size) = (int(0), int(1), int(2) as usize);
            if buffer == 0 || size == 0 { return Ok(Ret::Int(0)); }
            let mut state = lock(libc)?;
            let Some(gz) = state.zlib.gz_files.get_mut(&handle) else { return Ok(Ret::Int(0)); };
            if gz.writing { return Ok(Ret::Int(0)); }
            let mut line: Vec<u8> = Vec::new();
            while line.len() + 1 < size {
                if gz.read_buffer.is_empty() && !gz.eof {
                    gz.fill_read_buffer()?;
                }
                let Some(byte) = gz.read_buffer.first().copied() else { break };
                gz.read_buffer.drain(..1);
                line.push(byte);
                if byte == b'\n' { break; }
            }
            if line.is_empty() { return Ok(Ret::Int(0)); }
            line.push(0);
            memory.write_bytes(buffer, &line).map_err(|e| format!("gzgets buffer: {e:?}"))?;
            Ok(Ret::Int(buffer))
        }
        "gzeof" => {
            let handle = int(0);
            let mut state = lock(libc)?;
            let Some(gz) = state.zlib.gz_files.get_mut(&handle) else { return ret(Z_ERRNO) };
            if !gz.writing && gz.read_buffer.is_empty() && gz.eof {
                gz.fill_read_buffer()?;
            }
            Ok(Ret::Int(i64::from(gz.read_buffer.is_empty() && gz.eof) as u64))
        }
        "gzrewind" => {
            let handle = int(0);
            let mut state = lock(libc)?;
            let Some(gz) = state.zlib.gz_files.get_mut(&handle) else { return ret(Z_ERRNO) };
            if gz.writing { return ret(Z_ERRNO) };
            gz.file.seek(std::io::SeekFrom::Start(0)).map_err(|e| format!("gzrewind: {e}"))?;
            gz.decoder = Some(Inflater::new(Framing::Auto));
            gz.raw = false;
            gz.read_buffer.clear();
            gz.eof = false;
            ret(Z_OK)
        }
        "gzflush" => {
            let handle = int(0);
            let mut state = lock(libc)?;
            let Some(gz) = state.zlib.gz_files.get_mut(&handle) else { return ret(Z_ERRNO) };
            if gz.writing {
                gz.flush_stored(false)?;
                gz.file.flush().map_err(|e| format!("gzflush: {e}"))?;
            }
            ret(Z_OK)
        }
        _ => Err(format!("zlib symbol {name} has no implementation")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn sample() -> Vec<u8> {
        let mut data = Vec::new();
        for i in 0..4000u32 { data.extend_from_slice(format!("stride-line-{} abcabcabc\n", i % 37).as_bytes()); }
        data
    }

    /// `count` pseudorandom bytes: incompressible, so they exercise stored blocks and literals.
    fn noise(count: usize) -> Vec<u8> {
        let mut state = 0x1234_5678_9ABC_DEF0u64;
        (0..count).map(|_| { state ^= state << 13; state ^= state >> 7; state ^= state << 17; state as u8 }).collect()
    }

    /// gzip stream around our DEFLATE with the RFC 1952 optional fields named by `flags` switched on.
    fn gzip_stream(data: &[u8], flags: u8) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, Z_DEFLATED as u8, flags, 0, 0, 0, 0, 0, 3];
        if flags & 0x04 != 0 { out.extend_from_slice(&3u16.to_le_bytes()); out.extend_from_slice(b"abc"); }
        if flags & 0x08 != 0 { out.extend_from_slice(b"name.txt\0"); }
        if flags & 0x10 != 0 { out.extend_from_slice(b"a comment\0"); }
        if flags & 0x02 != 0 { let crc16 = (crc32_update(0, &out) & 0xFFFF) as u16; out.extend_from_slice(&crc16.to_le_bytes()); }
        out.extend(deflate_fixed(data));
        out.extend_from_slice(&crc32_update(0, data).to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out
    }

    /// Feeds `packed` in `input_chunk`-byte pieces, draining at most `output_chunk` pending bytes
    /// per round. Returns (output, bytes of `packed` consumed).
    fn decode_in_chunks(packed: &[u8], framing: Framing, input_chunk: usize, output_chunk: usize) -> (Vec<u8>, usize) {
        let mut decoder = Inflater::new(framing);
        let (mut output, mut rest) = (Vec::new(), packed);
        loop {
            // One piece at a time: the decoder cannot read past the piece it was given.
            let offered = input_chunk.min(rest.len());
            let mut piece = &rest[..offered];
            let result = decoder.step(&mut piece);
            // `step` shrinks the piece to the bytes it did not use, so the rest moves past those;
            // on Done the final call may have consumed its whole piece as well.
            rest = &rest[offered - piece.len()..];
            // Drain before acting on the result: the final call can leave output pending.
            decoder.copy_out(&mut output, output_chunk);
            match result {
                Err(error) => panic!("{framing:?} {input_chunk}/{output_chunk}: {error:?}"),
                Ok(Step::Done) => break,
                Ok(_) => {}
            }
            if rest.is_empty() { panic!("{framing:?} {input_chunk}/{output_chunk}: input ran out before the stream ended"); }
        }
        // The throttle is only for the decode rounds: once the stream has ended, everything
        // it decoded must reach the output, however small the output chunk was.
        decoder.copy_out(&mut output, usize::MAX);
        (output, packed.len() - rest.len())
    }







    #[test]
    fn checksums_match_known_vectors() {
        assert_eq!(crc32_update(0, b"123456789"), 0xCBF4_3926);
        assert_eq!(adler32_update(1, b"Wikipedia"), 0x11E6_0398);
    }

    #[test]
    fn inflates_a_reference_zlib_stream() {
        let packed = [0x78, 0x9c, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0x57, 0xc8, 0x40, 0x27, 0x01, 0x68, 0x03, 0x08, 0xb1];
        let (output, consumed) = inflate_stream(&packed, Framing::Zlib).unwrap();
        assert_eq!(output, b"hello hello hello hello");
        assert_eq!(consumed, packed.len());
    }

    #[test]
    fn deflate_round_trips_and_compresses() {
        let data = sample();
        let packed = deflate_fixed(&data);
        assert!(packed.len() < data.len() / 4, "{} bytes for {}", packed.len(), data.len());
        assert_eq!(inflate_stream(&packed, Framing::Raw).unwrap(), (data.clone(), packed.len()));
        for level in [-1, 0, 1, 6, 9] {
            let stream = zlib_compress(&data, level);
            assert_eq!(inflate_stream(&stream, Framing::Zlib).unwrap(), (data.clone(), stream.len()), "level {level}");
        }
    }

    #[test]
    fn empty_and_single_byte_inputs_round_trip() {
        for data in [&b""[..], b"x", b"aaaa", &noise(100_000)] {
            let packed = deflate_fixed(data);
            assert_eq!(inflate_stream(&packed, Framing::Raw).unwrap(), (data.to_vec(), packed.len()));
            let stream = zlib_compress(data, 6);
            assert_eq!(inflate_stream(&stream, Framing::Zlib).unwrap(), (data.to_vec(), stream.len()));
        }
    }

    #[test]
    fn truncated_input_asks_for_more_and_corruption_is_rejected() {
        let data = sample();
        let packed = zlib_compress(&data, 6);
        // Without its checksum the stream decodes all of its data but does not end.
        let cut = inflate_bounded(&packed[..packed.len() - 4], Framing::Zlib, usize::MAX);
        assert_eq!(cut.result, Err(InflateError::NeedMore));
        assert_eq!((cut.output, cut.consumed), (data.clone(), packed.len() - 4));
        // A wrong checksum is a data error that names the check, after all the data came out.
        let mut broken = packed.clone();
        *broken.last_mut().unwrap() ^= 0xFF;
        let outcome = inflate_bounded(&broken, Framing::Zlib, usize::MAX);
        assert_eq!(outcome.result, Err(InflateError::Data("incorrect data check")));
        assert_eq!(outcome.output, data);
        // Flipping bits inside the DEFLATE data never yields the original output.
        for at in [2, 3, 9, 40, packed.len() / 2, packed.len() - 8] {
            let mut broken = packed.clone();
            broken[at] ^= 0x55;
            assert_ne!(inflate_stream(&broken, Framing::Zlib), Ok((data.clone(), packed.len())), "byte {at}");
        }
    }

    #[test]
    fn incremental_decoding_matches_one_shot_decoding() {
        let periodic: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        // A 32 000-byte distance is inside the window, a 34 000-byte one is not: the copy of
        // the first 10 000 bytes is a chain of maximum-length far matches.
        let mut far = noise(30_000);
        far.extend_from_slice(&noise(2_000));
        let head = far[..10_000].to_vec();
        far.extend_from_slice(&head);
        let payloads = vec![Vec::new(), b"x".to_vec(), sample(), noise(70_000), periodic, far];
        for payload in payloads {
            let streams = [
                (Framing::Zlib, zlib_compress(&payload, 6)),
                (Framing::Zlib, zlib_compress(&payload, 0)),
                (Framing::Gzip, gzip_stream(&payload, 0x1F)),
                (Framing::Auto, gzip_stream(&payload, 0)),
                (Framing::Raw, deflate_fixed(&payload)),
            ];
            for (framing, packed) in streams {
                assert_eq!(inflate_stream(&packed, framing).unwrap(), (payload.clone(), packed.len()), "{framing:?} one-shot");
                for (input_chunk, output_chunk) in [(1, 7), (1, 1), (3, 1000), (100_000, 7), (5, 1), (2, 64 * 1024)] {
                    // Bytes after the stream must stay unread.
                    let mut buffer = packed.clone();
                    buffer.extend_from_slice(b"TRAILING BYTES");
                    assert_eq!(
                        decode_in_chunks(&buffer, framing, input_chunk, output_chunk),
                        (payload.clone(), packed.len()),
                        "{framing:?} {input_chunk}/{output_chunk}");
                }
            }
        }
    }

    #[test]
    fn every_split_point_decodes_the_same() {
        let data = sample()[..3000].to_vec();
        for packed in [zlib_compress(&data, 6), gzip_stream(&data, 0x1F)] {
            let framing = if packed[0] == 0x1f { Framing::Gzip } else { Framing::Zlib };
            for split in 0..=packed.len() {
                // The first call sees only the bytes before the split - it may stop anywhere
                // inside a header, a symbol or a trailer - and the second call finishes the
                // stream from exactly that state. The output must not depend on the split.
                let mut decoder = Inflater::new(framing);
                let mut output = Vec::new();
                let mut first = &packed[..split];
                match decoder.step(&mut first) {
                    Err(error) => panic!("{framing:?} split {split}: first call: {error:?}"),
                    Ok(_) => {}
                }
                // The tail starts at the first byte the first call did not use, and it may
                // need a few calls: a full output window pauses the trailer.
                let consumed_first = split - first.len();
                let mut rest = &packed[consumed_first..];
                let mut rounds = 0;
                loop {
                    match decoder.step(&mut rest) {
                        Ok(Step::Done) => break,
                        Ok(_) => {}
                        Err(error) => panic!("{framing:?} split {split}: later call: {error:?}"),
                    }
                    decoder.copy_out(&mut output, usize::MAX);
                    rounds += 1;
                    assert!(rounds < 100, "{framing:?} split {split}: too many rounds");
                }
                decoder.copy_out(&mut output, usize::MAX);
                let consumed_total = packed.len() - rest.len();
                assert_eq!(output, data, "{framing:?} split {split}");
                assert_eq!(consumed_total, packed.len(), "{framing:?} split {split}");
            }
        }
    }

    #[test]
    fn gzip_optional_fields_and_auto_detection_are_handled() {
        let data = sample();
        for flags in [0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F] {
            let packed = gzip_stream(&data, flags);
            for framing in [Framing::Gzip, Framing::Auto] {
                assert_eq!(inflate_stream(&packed, framing).unwrap(), (data.clone(), packed.len()), "flags {flags:#x}");
                assert_eq!(decode_in_chunks(&packed, framing, 1, 5), (data.clone(), packed.len()), "flags {flags:#x}");
            }
        }
        // gzip and zlib framing each reject the other's header with zlib's first complaint:
        // the checksum is checked before the method, and 1f 8b fails it.
        assert_eq!(inflate_stream(&gzip_stream(b"abc", 0), Framing::Zlib), Err(InflateError::Data("incorrect header check")));
        assert_eq!(inflate_stream(&zlib_compress(b"abc", 6), Framing::Gzip), Err(InflateError::Data("incorrect header check")));
        let zlib = zlib_compress(b"abc", 6);
        assert_eq!(inflate_stream(&zlib, Framing::Auto).unwrap(), (b"abc".to_vec(), zlib.len()));
        // A gzip member ends at its trailer; the next member stays unread, as with zlib's inflate.
        let (first, second) = (gzip_stream(b"first", 0), gzip_stream(b"second", 0));
        let mut both = first.clone();
        both.extend_from_slice(&second);
        assert_eq!(inflate_stream(&both, Framing::Gzip).unwrap(), (b"first".to_vec(), first.len()));
        assert_eq!(inflate_stream(&both[first.len()..], Framing::Gzip).unwrap(), (b"second".to_vec(), second.len()));
    }

    fn reason(packed: &[u8], framing: Framing) -> &'static str {
        match inflate_stream(packed, framing) {
            Err(InflateError::Data(text)) => text,
            other => panic!("{other:?} on {:02x?} ({framing:?})", &packed[..packed.len().min(24)]),
        }
    }

    #[test]
    fn malformed_streams_report_their_reason() {
        let body = zlib_compress(b"abc", 6)[2..].to_vec();
        let framed = |header: &[u8], suffix: &[u8]| { let mut packed = header.to_vec(); packed.extend_from_slice(&body); packed.extend_from_slice(suffix); packed };
        // zlib checks its header in this order: checksum, method, window.
        let mut bad = zlib_compress(b"abc", 6);
        bad[1] ^= 1;
        assert_eq!(reason(&bad, Framing::Zlib), "incorrect header check");
        assert_eq!(reason(&framed(&[0x79, 0x18], &[]), Framing::Zlib), "unknown compression method");
        assert_eq!(reason(&framed(&[0x88, 0x1C], &[]), Framing::Zlib), "invalid window size");
        // A 32 KiB window is more than a stream opened with windowBits 9 allows.
        let mut decoder = Inflater::new(Framing::Zlib).with_window_bits(9);
        assert_eq!(decoder.step(&mut zlib_compress(b"abc", 6).as_slice()), Err(InflateError::Data("invalid window size")));
        // A header that needs a dictionary stops the stream before any data.
        let mut dict = vec![0x78, 0x20, 0, 0, 0, 1];
        dict.extend(deflate_fixed(b"needs a dictionary"));
        assert_eq!(inflate_stream(&dict, Framing::Zlib), Err(InflateError::NeedDict));
        // Block errors, laid out by hand in raw framing.
        assert_eq!(reason(&[0x07], Framing::Raw), "invalid block type"); // BFINAL = 1, BTYPE = 11
        assert_eq!(reason(&[0x01, 5, 0, 0, 0], Framing::Raw), "invalid stored block lengths"); // LEN and ~LEN differ
        let mut w = BitWriter::new();
        w.put(1, 1); w.put(1, 2);
        put_fixed_literal(&mut w, 257); w.put(0, 5); put_fixed_literal(&mut w, 256); w.align();
        assert_eq!(reason(&w.out, Framing::Raw), "invalid distance too far back"); // match of 3 before any history
        let mut w = BitWriter::new();
        w.put(1, 1); w.put(1, 2);
        put_fixed_literal(&mut w, 286); w.align();
        assert_eq!(reason(&w.out, Framing::Raw), "invalid literal/length code");
        let mut w = BitWriter::new();
        w.put(1, 1); w.put(1, 2);
        put_fixed_literal(&mut w, b'a' as u32); put_fixed_literal(&mut w, 257); w.put_code(30, 5); w.align();
        assert_eq!(reason(&w.out, Framing::Raw), "invalid distance code");
        // Trailers and gzip header fields.
        let mut bad = zlib_compress(b"abc", 6);
        *bad.last_mut().unwrap() ^= 0xFF;
        assert_eq!(reason(&bad, Framing::Zlib), "incorrect data check");
        let packed = gzip_stream(b"hello", 0);
        let mut bad = packed.clone();
        bad[packed.len() - 8] ^= 1;
        assert_eq!(reason(&bad, Framing::Gzip), "incorrect data check");
        let mut bad = packed.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert_eq!(reason(&bad, Framing::Gzip), "incorrect length check");
        let mut bad = gzip_stream(b"hello", 0x02);
        bad[10] ^= 1;
        assert_eq!(reason(&bad, Framing::Gzip), "header crc mismatch");
        for (at, value, text) in [(3, 0x20, "unknown header flags set"), (2, 7, "unknown compression method"), (0, 0x1e, "incorrect header check")] {
            let mut bad = gzip_stream(b"hello", 0);
            bad[at] = value;
            assert_eq!(reason(&bad, Framing::Gzip), text);
        }
    }

    /// Header bits of a dynamic block: final, dynamic, then the three sizes and the code
    /// lengths in zlib's order.
    fn dynamic_header(literals: u32, distances: u32, code_count: u32, code_lengths: &[u8]) -> BitWriter {
        let mut w = BitWriter::new();
        w.put(1, 1); w.put(2, 2);
        w.put(literals, 5); w.put(distances, 5); w.put(code_count, 4);
        const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
        for &symbol in ORDER.iter().take(4 + code_count as usize) { w.put(code_lengths[symbol] as u32, 3); }
        w
    }

    #[test]
    fn hand_built_dynamic_blocks_follow_zlib_rules() {
        // Code-length code {2: "0", 1: "10", 18: "11"}.
        let code_lengths = [0, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2];
        let mut w = dynamic_header(0, 0, 14, &code_lengths);
        w.put_code(0b11, 2); w.put(54, 7);                                    // 18: 65 zero lengths (literals 0..64)
        for _ in 0..3 { w.put_code(0, 1); }                                   // literals 'A', 'B', 'C': length 2
        w.put_code(0b11, 2); w.put(127, 7);                                    // 18: 138 zero lengths (literals 68..205)
        w.put_code(0b11, 2); w.put(39, 7);                                     // 18: 50 zero lengths (literals 206..255)
        w.put_code(0, 1);                                                      // end-of-block: length 2
        w.put_code(0b10, 2);                                                    // distance code 0: length 1
        w.put_code(0b00, 2); w.put_code(0b01, 2); w.put_code(0b10, 2);         // "ABC"
        w.put_code(0b11, 2);                                                    // end-of-block
        w.align();
        let mut packed = vec![0x78, 0x01];
        packed.extend_from_slice(&w.out);
        packed.extend_from_slice(&adler32_update(1, b"ABC").to_be_bytes());
        assert_eq!(inflate_stream(&packed, Framing::Zlib).unwrap(), (b"ABC".to_vec(), packed.len()));
        let raw = |w: &mut BitWriter| { w.align(); reason(&w.out, Framing::Raw) };

        assert_eq!(raw(&mut dynamic_header(30, 0, 14, &code_lengths)), "too many length or distance symbols");
        assert_eq!(raw(&mut dynamic_header(0, 30, 14, &code_lengths)), "too many length or distance symbols");
        assert_eq!(raw(&mut dynamic_header(0, 0, 0, &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1])), "invalid code lengths set"); // three 1-bit codes
        assert_eq!(raw(&mut dynamic_header(0, 0, 0, &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 2, 0])), "invalid code lengths set"); // one code missing
        // Code-length code {18: "0", 1: "10", 2: "11"}: two maximal runs of zero lengths overflow.
        let lengths = [0, 2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        let mut w = dynamic_header(0, 0, 14, &lengths);
        w.put_code(0, 1); w.put(127, 7); w.put_code(0, 1); w.put(127, 7);
        assert_eq!(raw(&mut w), "invalid bit length repeat");
        // Code-length code {18: "0", 0: "10", 1: "11"}; end-of-block gets no code.
        let lengths = [2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        let mut w = dynamic_header(0, 0, 14, &lengths);
        w.put_code(0, 1); w.put(127, 7); w.put_code(0, 1); w.put(107, 7); w.put_code(0b10, 2); w.put_code(0b10, 2);
        assert_eq!(raw(&mut w), "invalid code -- missing end-of-block");
        // Code-length code {18: "0", 1: "10", 2: "11"}: one 1-bit code is complete, but one
        // 2-bit literal code is not.
        let lengths = [0, 2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        let mut w = dynamic_header(0, 0, 14, &lengths);
        w.put_code(0, 1); w.put(127, 7); w.put_code(0, 1); w.put(107, 7); w.put_code(0b11, 2); w.put_code(0b10, 2);
        assert_eq!(raw(&mut w), "invalid literal/lengths set");
        // Two 2-bit distance codes are incomplete as well (end-of-block keeps a 1-bit code).
        let mut w = dynamic_header(0, 1, 14, &lengths);
        w.put_code(0, 1); w.put(127, 7); w.put_code(0, 1); w.put(107, 7); w.put_code(0b10, 2); w.put_code(0b11, 2); w.put_code(0b11, 2);
        assert_eq!(raw(&mut w), "invalid distances set");
        // A distance table without any code is legal; using a length code then fails.
        // Literals: 'A' = 2, end-of-block = 2, 257 = 2, 258 = 2; 286 literal symbols.
        // Code-length code {18: "0", 0: "10", 2: "11"}.
        let lengths = [2, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1];
        let mut w = dynamic_header(29, 0, 14, &lengths);
        w.put_code(0, 1); w.put(54, 7);                                     // 65 zeros (0..64)
        w.put_code(0b11, 2);                                                 // 'A': length 2
        w.put_code(0, 1); w.put(127, 7); w.put_code(0, 1); w.put(41, 7);      // 190 zeros (66..255)
        w.put_code(0b11, 2); w.put_code(0b11, 2); w.put_code(0b11, 2);      // 256..258
        w.put_code(0, 1); w.put(16, 7);                                      // 27 zeros (259..285)
        w.put_code(0b10, 2);                                                   // distance symbol 0: no code
        w.put_code(0b00, 2);                                                  // 'A'
        w.put_code(0b10, 2);                                                  // length 3
        w.align();
        assert_eq!(raw(&mut w), "invalid distance code");
    }

    #[test]
    fn zlib_headers_carry_the_level() {
        for (level, header) in [(0, [0x78, 0x01]), (1, [0x78, 0x01]), (3, [0x78, 0x5E]), (6, [0x78, 0x9C]), (9, [0x78, 0xDA])] {
            assert_eq!(zlib_header(level), header, "level {level}");
            assert_eq!(&zlib_compress(b"abc", level)[..2], &header);
        }
        assert_eq!(gz_header(9), [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 2, 3]);
        assert_eq!(gz_header(1), [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 4, 3]);
        assert_eq!(gz_header(6), [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3]);
    }

    // ------------------------------------------------------------ the guest z_stream ABI

    /// A guest address space with its own libc state, and helpers to call the zlib ABI.
    struct Harness { memory: GuestMemory, libc: SharedLibcState }

    impl Harness {
        fn new() -> Self {
            let mut memory = GuestMemory::new(0x1000, 0x1000).expect("guest memory");
            memory.configure_heap(1 << 20).expect("heap");
            Self { memory, libc: Mutex::new(LibcState::default()) }
        }

        fn alloc(&mut self, bytes: &[u8]) -> u64 {
            let address = self.memory.heap_allocate(bytes.len().max(16)).expect("heap allocation");
            self.memory.write_bytes(address, bytes).expect("heap write");
            address
        }

        fn invoke(&mut self, name: &str, arguments: &[u64]) -> u64 {
            let values: Vec<Arm64AbiValue> = arguments.iter().map(|value| Arm64AbiValue::Integer(*value)).collect();
            match call(name, &values, &mut self.memory, &self.libc).expect("zlib call") {
                Ret::Int(value) => value,
                _ => panic!("{name} must return an int"),
            }
        }

        fn code(&mut self, name: &str, arguments: &[u64]) -> i32 { self.invoke(name, arguments) as u32 as i32 }

        fn string_at(&self, address: u64) -> String {
            String::from_utf8_lossy(&self.memory.read_c_string(address, 256).expect("string in guest memory")).into_owned()
        }

        fn u32_at(&self, base: u64, offset: u64) -> usize { self.memory.read_u32(base + offset).expect("z_stream read") as usize }
        fn u64_at(&self, base: u64, offset: u64) -> u64 { self.memory.read_u64(base + offset).expect("z_stream read") }
        fn set32(&mut self, base: u64, offset: u64, value: usize) { self.memory.write_u32(base + offset, value as u32).expect("z_stream write"); }
        fn set64(&mut self, base: u64, offset: u64, value: u64) { self.memory.write_u64(base + offset, value).expect("z_stream write"); }

        /// Allocates a zeroed `z_stream` and points it at the given input and output windows.
        fn stream(&mut self, next_in: u64, avail_in: usize, next_out: u64, avail_out: usize) -> u64 {
            let strm = self.memory.heap_allocate(112).expect("z_stream");
            self.set64(strm, NEXT_IN, next_in);
            self.set32(strm, AVAIL_IN, avail_in);
            self.set64(strm, NEXT_OUT, next_out);
            self.set32(strm, AVAIL_OUT, avail_out);
            strm
        }

        /// One `deflate` call whose output window starts where the stream last stopped writing.
        fn deflate_into(&mut self, strm: u64, base: u64, capacity: usize, flush: i32) -> i32 {
            let written = self.u64_at(strm, TOTAL_OUT) as usize;
            self.set64(strm, NEXT_OUT, base + written as u64);
            self.set32(strm, AVAIL_OUT, capacity - written);
            self.code("deflate", &[strm, flush as u64])
        }
    }

    /// Deflates `len` bytes at `src` in one Z_FINISH call and returns the number of bytes written.
    fn deflate_once(h: &mut Harness, strm: u64, version: u64, src: u64, len: usize, packed: u64, window: i32, level: i32) -> usize {
        h.set64(strm, NEXT_IN, src);
        h.set32(strm, AVAIL_IN, len);
        h.set64(strm, NEXT_OUT, packed);
        h.set32(strm, AVAIL_OUT, 1 << 16);
        assert_eq!(h.code("deflateInit2_", &[strm, level as u64, 8, window as u64, 8, 0, version, 112]), Z_OK);
        assert_eq!(h.code("deflate", &[strm, Z_FINISH as u64]), Z_STREAM_END);
        assert_eq!(h.code("deflateEnd", &[strm]), Z_OK);
        h.u64_at(strm, TOTAL_OUT) as usize
    }

    /// Inflates `len` bytes at `src` into `output` in one call and returns the code.
    fn inflate_once(h: &mut Harness, istrm: u64, version: u64, src: u64, len: usize, output: u64, out_len: usize, window: i32) -> i32 {
        assert_eq!(h.code("inflateInit2_", &[istrm, window as u64, version, 112]), Z_OK);
        h.set64(istrm, NEXT_IN, src);
        h.set32(istrm, AVAIL_IN, len);
        h.set64(istrm, NEXT_OUT, output);
        h.set32(istrm, AVAIL_OUT, out_len);
        let code = h.code("inflate", &[istrm, Z_NO_FLUSH as u64]);
        assert_eq!(h.code("inflateEnd", &[istrm]), Z_OK);
        code
    }

    #[test]
    fn guest_deflate_inflate_round_trip_in_small_chunks() {
        let mut h = Harness::new();
        let data = sample();
        let (source, version) = (h.alloc(&data), h.alloc(b"1.2.13\0"));
        let packed = h.memory.heap_allocate(1 << 16).expect("output window");
        let version_pointer = h.invoke("zlibVersion", &[]);
        assert_eq!(h.string_at(version_pointer), "1.2.13");

        let strm = h.stream(source, 0, packed, 0);
        assert_eq!(h.code("deflateInit_", &[strm, 6, version, 112]), Z_OK);
        assert_ne!(h.u64_at(strm, STATE), 0);
        assert_eq!((h.u64_at(strm, ADLER), h.u32_at(strm, DATA_TYPE)), (1, Z_UNKNOWN as usize));
        // 700 bytes of input per call; Z_NO_FLUSH produces nothing until a flush.
        for (offset, chunk) in data.chunks(700).enumerate() {
            h.set64(strm, NEXT_IN, source + (offset * 700) as u64);
            h.set32(strm, AVAIL_IN, chunk.len());
            h.set32(strm, AVAIL_OUT, 300);
            assert_eq!(h.code("deflate", &[strm, Z_NO_FLUSH as u64]), Z_OK, "call {offset}");
            assert_eq!(h.u32_at(strm, AVAIL_IN), 0, "Z_NO_FLUSH consumes all of its input");
        }
        assert_eq!(h.u64_at(strm, TOTAL_IN), data.len() as u64);
        // The zlib header went out with the first call; the data itself waits for a flush.
        assert_eq!(h.u64_at(strm, TOTAL_OUT), 2);
        // Z_FINISH writes in 64 KiB windows until the stream is complete.
        loop {
            let code = h.deflate_into(strm, packed, 1 << 16, Z_FINISH);
            assert_ne!(code, Z_BUF_ERROR);
            if code == Z_STREAM_END { break; }
            assert_eq!(code, Z_OK);
        }
        let produced = h.u64_at(strm, TOTAL_OUT) as usize;
        let compressed = zlib_compress(&data, 6);
        assert_eq!(produced, compressed.len());
        assert_eq!(h.memory.read_bytes(packed, produced).expect("compressed bytes"), compressed);
        assert_eq!(h.u64_at(strm, ADLER), adler32_update(1, &data) as u64);
        assert_eq!(h.u64_at(strm, MSG), 0);
        assert_eq!(h.code("deflateEnd", &[strm]), Z_OK);
        assert_eq!(h.u64_at(strm, STATE), 0);
        assert_eq!(h.code("deflateEnd", &[strm]), Z_STREAM_ERROR);

        // The decoder is driven one input byte and seven output bytes per call.
        let output = h.memory.heap_allocate(data.len() + 16).expect("output buffer");
        let istrm = h.stream(packed, 0, output, 0);
        assert_eq!(h.code("inflateInit_", &[istrm, version, 112]), Z_OK);
        assert_eq!(h.u64_at(istrm, ADLER), 1);
        let (mut in_at, mut out_at, mut calls) = (0usize, 0usize, 0usize);
        loop {
            h.set64(istrm, NEXT_IN, packed + in_at as u64);
            h.set32(istrm, AVAIL_IN, 1);
            h.set64(istrm, NEXT_OUT, output + out_at as u64);
            h.set32(istrm, AVAIL_OUT, 7);
            let code = h.code("inflate", &[istrm, Z_NO_FLUSH as u64]);
            let (used, written) = (1 - h.u32_at(istrm, AVAIL_IN), 7 - h.u32_at(istrm, AVAIL_OUT));
            in_at += used;
            out_at += written;
            calls += 1;
            assert!(used + written > 0 || code == Z_STREAM_END, "call {calls} made no progress");
            assert!(calls < compressed.len() + data.len() + 16, "too many calls");
            match code {
                Z_STREAM_END => break,
                Z_OK | Z_BUF_ERROR => {}
                other => panic!("inflate returned {other} on call {calls}"),
            }
        }
        assert_eq!(in_at, compressed.len());
        let left = h.u32_at(istrm, AVAIL_IN);
        assert!(left <= 1, "the byte past the stream is left alone");
        assert_eq!(out_at, data.len());
        assert_eq!(h.memory.read_bytes(output, data.len()).expect("inflated bytes"), data);
        assert_eq!((h.u64_at(istrm, TOTAL_IN), h.u64_at(istrm, TOTAL_OUT)), (compressed.len() as u64, data.len() as u64));
        assert_eq!(h.u64_at(istrm, ADLER), adler32_update(1, &data) as u64);
        assert_eq!(h.u64_at(istrm, MSG), 0);
        // Past the end inflate keeps answering Z_STREAM_END and leaves the input alone.
        assert_eq!(h.code("inflate", &[istrm, Z_FINISH as u64]), Z_STREAM_END);
        assert_eq!(h.u32_at(istrm, AVAIL_IN), left);
        assert_eq!(h.code("inflateEnd", &[istrm]), Z_OK);
        assert_eq!(h.u64_at(istrm, STATE), 0);
        assert_eq!(h.code("inflate", &[istrm, 0]), Z_STREAM_ERROR);
    }

    #[test]
    fn guest_sync_flush_releases_the_data() {
        let mut h = Harness::new();
        let (first, second) = (b"first part of the message".to_vec(), b" and the second one".to_vec());
        let (a, b) = (h.alloc(&first), h.alloc(&second));
        let version = h.alloc(b"1.2.13\0");
        let packed = h.memory.heap_allocate(256).expect("output");
        let strm = h.stream(a, first.len(), packed, 256);
        assert_eq!(h.code("deflateInit_", &[strm, 6, version, 112]), Z_OK);
        assert_eq!(h.code("deflate", &[strm, Z_NO_FLUSH as u64]), Z_OK);
        assert_eq!(h.u32_at(strm, AVAIL_IN), 0);
        // A call with nothing to consume and nothing to produce is a buffer error.
        assert_eq!(h.code("deflate", &[strm, Z_NO_FLUSH as u64]), Z_BUF_ERROR);
        assert_eq!(h.string_at(h.u64_at(strm, MSG)), "buffer error");
        // Z_SYNC_FLUSH writes the header, the held data as a stored block, and the empty stored
        // block that byte-aligns the stream.
        assert_eq!(h.deflate_into(strm, packed, 256, Z_SYNC_FLUSH), Z_OK);
        let released = h.u64_at(strm, TOTAL_OUT) as usize;
        assert_eq!(released, 2 + 5 + first.len() + 5);
        let flushed = h.memory.read_bytes(packed, released).expect("flushed bytes");
        assert_eq!(&flushed[..2][..], &[0x78, 0x9c][..]);
        assert_eq!(&flushed[2..7][..], &[0x00, first.len() as u8, 0, !(first.len() as u8), 0xff][..]);
        assert_eq!(&flushed[7..7 + first.len()][..], first.as_slice());
        assert_eq!(&flushed[released - 5..][..], &[0, 0, 0, 0xff, 0xff][..]);

        // The second part is held until Z_FINISH, which then ends the stream.
        h.set64(strm, NEXT_IN, b);
        h.set32(strm, AVAIL_IN, second.len());
        assert_eq!(h.deflate_into(strm, packed, 256, Z_NO_FLUSH), Z_OK);
        assert_eq!(h.u64_at(strm, TOTAL_IN), (first.len() + second.len()) as u64);
        assert_eq!(h.deflate_into(strm, packed, 256, Z_FINISH), Z_STREAM_END);
        let total = h.u64_at(strm, TOTAL_OUT) as usize;
        let mut both = first.clone();
        both.extend_from_slice(&second);
        assert_eq!(h.u64_at(strm, ADLER), adler32_update(1, &both) as u64);
        // A repeated Z_FINISH keeps reporting the end of the stream.
        assert_eq!(h.deflate_into(strm, packed, 256, Z_FINISH), Z_STREAM_END);
        assert_eq!(h.code("deflate", &[strm, Z_NO_FLUSH as u64]), Z_STREAM_ERROR);
        assert_eq!(h.string_at(h.u64_at(strm, MSG)), "stream error");
        assert_eq!(h.code("deflateEnd", &[strm]), Z_OK);

        // The receiving side gets the first part as soon as the flush has been read.
        let out = h.memory.heap_allocate(256).expect("output");
        let istrm = h.stream(packed, released, out, 256);
        assert_eq!(h.code("inflateInit_", &[istrm, version, 112]), Z_OK);
        assert_eq!(h.code("inflate", &[istrm, Z_NO_FLUSH as u64]), Z_OK);
        assert_eq!(h.u32_at(istrm, AVAIL_IN), 0);
        assert_eq!(h.u32_at(istrm, TOTAL_OUT) as usize, first.len());
        assert_eq!(h.memory.read_bytes(out, first.len()).expect("first part"), first);
        h.set64(istrm, NEXT_IN, packed + released as u64);
        h.set32(istrm, AVAIL_IN, total - released);
        h.set64(istrm, NEXT_OUT, out + first.len() as u64);
        h.set32(istrm, AVAIL_OUT, 256 - first.len());
        assert_eq!(h.code("inflate", &[istrm, Z_NO_FLUSH as u64]), Z_STREAM_END);
        assert_eq!(h.memory.read_bytes(out + first.len() as u64, second.len()).expect("second part"), second);
        assert_eq!(h.u64_at(istrm, ADLER), adler32_update(1, &both) as u64);
        assert_eq!(h.code("inflateEnd", &[istrm]), Z_OK);
    }

    #[test]
    fn guest_truncated_and_corrupt_streams_report_errors() {
        let mut h = Harness::new();
        let data = sample();
        let mut broken = zlib_compress(&data, 6);
        let last = broken.len() - 1;
        broken[last] ^= 0xff;
        let (source, version) = (h.alloc(&broken), h.alloc(b"1.2.13\0"));
        let out = h.memory.heap_allocate(data.len() + 16).expect("output");
        let cut = broken.len() - 5;
        let strm = h.stream(source, cut, out, data.len() + 16);
        assert_eq!(h.code("inflateInit_", &[strm, version, 112]), Z_OK);
        // The truncated stream decodes a prefix of the data and asks for more.
        assert_eq!(h.code("inflate", &[strm, Z_NO_FLUSH as u64]), Z_OK);
        assert_eq!(h.u32_at(strm, AVAIL_IN), 0);
        let decoded = h.u64_at(strm, TOTAL_OUT) as usize;
        assert!(decoded <= data.len() && decoded + 258 >= data.len(), "{decoded} of {} bytes decoded", data.len());
        assert_eq!(h.memory.read_bytes(out, decoded).expect("prefix"), data[..decoded].to_vec());
        assert_eq!(h.u64_at(strm, MSG), 0);
        // The last five bytes complete the stream, and its checksum is wrong.
        h.set64(strm, NEXT_IN, source + cut as u64);
        h.set32(strm, AVAIL_IN, 5);
        h.set64(strm, NEXT_OUT, out + decoded as u64);
        h.set32(strm, AVAIL_OUT, data.len() + 16 - decoded);
        assert_eq!(h.code("inflate", &[strm, Z_NO_FLUSH as u64]), Z_DATA_ERROR);
        assert_eq!(h.string_at(h.u64_at(strm, MSG)), "incorrect data check");
        // A failed stream keeps failing with the same message.
        assert_eq!(h.code("inflate", &[strm, Z_NO_FLUSH as u64]), Z_DATA_ERROR);
        assert_eq!(h.string_at(h.u64_at(strm, MSG)), "incorrect data check");
        // inflateReset clears the counters and the message and takes the stream back to its start.
        assert_eq!(h.code("inflateReset", &[strm]), Z_OK);
        assert_eq!((h.u64_at(strm, TOTAL_IN), h.u64_at(strm, TOTAL_OUT), h.u64_at(strm, MSG), h.u64_at(strm, ADLER)), (0, 0, 0, 1));
        h.set64(strm, NEXT_IN, source);
        h.set32(strm, AVAIL_IN, broken.len());
        h.set64(strm, NEXT_OUT, out);
        h.set32(strm, AVAIL_OUT, data.len() + 16);
        assert_eq!(h.code("inflate", &[strm, Z_NO_FLUSH as u64]), Z_DATA_ERROR);
        assert_eq!(h.string_at(h.u64_at(strm, MSG)), "incorrect data check");
        assert_eq!(h.u64_at(strm, TOTAL_OUT) as usize, data.len());
        assert_eq!(h.memory.read_bytes(out, data.len()).expect("decoded"), data);
        assert_eq!(h.code("inflateEnd", &[strm]), Z_OK);
    }

    #[test]
    fn guest_preset_dictionary_stream_stops_with_need_dict() {
        let mut h = Harness::new();
        let mut packed = vec![0x78, 0x20, 0x00, 0x00, 0x00, 0x01];
        packed.extend(deflate_fixed(b"needs a dictionary"));
        let (source, version) = (h.alloc(&packed), h.alloc(b"1.2.13\0"));
        let out = h.memory.heap_allocate(64).expect("output");
        let strm = h.stream(source, packed.len(), out, 64);
        assert_eq!(h.code("inflateInit_", &[strm, version, 112]), Z_OK);
        // The four dictionary-id bytes are consumed, become `adler`, and no message is set.
        assert_eq!(h.code("inflate", &[strm, Z_NO_FLUSH as u64]), Z_NEED_DICT);
        assert_eq!(h.u32_at(strm, AVAIL_IN), packed.len() - 6);
        assert_eq!((h.u64_at(strm, ADLER), h.u64_at(strm, MSG), h.u32_at(strm, TOTAL_OUT)), (1, 0, 0));
        assert_eq!(h.code("inflate", &[strm, Z_NO_FLUSH as u64]), Z_NEED_DICT);
        assert_eq!(h.code("inflateReset", &[strm]), Z_OK);
        assert_eq!(h.code("inflateEnd", &[strm]), Z_OK);
    }

    #[test]
    fn guest_bad_arguments_follow_zlib() {
        let mut h = Harness::new();
        let (good, other) = (h.alloc(b"1.2.13\0"), h.alloc(b"9.9.9\0"));
        let strm = h.memory.heap_allocate(112).expect("z_stream");
        // The version string and the struct size are checked before the stream pointer.
        assert_eq!(h.code("deflateInit_", &[strm, 6, other, 112]), Z_VERSION_ERROR);
        assert_eq!(h.code("deflateInit_", &[strm, 6, good, 111]), Z_VERSION_ERROR);
        assert_eq!(h.code("deflateInit_", &[strm, 6, 0, 112]), Z_VERSION_ERROR);
        assert_eq!(h.code("inflateInit_", &[strm, other, 112]), Z_VERSION_ERROR);
        assert_eq!(h.code("inflateInit_", &[0, good, 112]), Z_STREAM_ERROR);
        assert_eq!(h.code("deflateInit_", &[0, 6, good, 112]), Z_STREAM_ERROR);
        for level in [10, -2] {
            assert_eq!(h.code("deflateInit_", &[strm, level as u64, good, 112]), Z_STREAM_ERROR, "level {level}");
        }
        // Ranges deflateInit2_ refuses: level, method, windowBits, memLevel and strategy. An
        // 8-bit window is only allowed for plain zlib streams.
        for (level, method, window, mem_level, strategy) in [
            (10, 8, 15, 8, 0), (-2, 8, 15, 8, 0), (6, 7, 15, 8, 0), (6, 8, 7, 8, 0), (6, 8, 0, 8, 0),
            (6, 8, 16, 8, 0), (6, 8, 24, 8, 0), (6, 8, 32, 8, 0), (6, 8, -8, 8, 0), (6, 8, -16, 8, 0),
            (6, 8, 15, 0, 0), (6, 8, 15, 10, 0), (6, 8, 15, 8, 5), (6, 8, 15, 8, -1),
        ] {
            let arguments = [strm, level as u64, method as u64, window as u64, mem_level as u64, strategy as u64, good, 112];
            assert_eq!(h.code("deflateInit2_", &arguments), Z_STREAM_ERROR, "{level} {method} {window} {mem_level} {strategy}");
        }
        // inflateInit2_ takes 0 (the header decides), 16 (gzip only) and 32 (either), but not these.
        for window in [7, 17, 23, 33, 48, -7, -16] {
            assert_eq!(h.code("inflateInit2_", &[strm, window as u64, good, 112]), Z_STREAM_ERROR, "windowBits {window}");
        }
        assert_eq!(h.code("inflateInit2_", &[strm, 0, good, 112]), Z_OK);
        assert_eq!(h.code("inflateEnd", &[strm]), Z_OK);
        // No rejected call left a stream behind.
        assert_eq!(h.code("inflate", &[strm, 0]), Z_STREAM_ERROR);
        assert_eq!(h.code("deflate", &[strm, 0]), Z_STREAM_ERROR);
        assert_eq!(h.code("inflateEnd", &[strm]), Z_STREAM_ERROR);
        assert_eq!(h.code("deflateEnd", &[strm]), Z_STREAM_ERROR);
        assert_eq!(h.code("inflateReset", &[strm]), Z_STREAM_ERROR);
        assert_eq!(h.code("deflateReset", &[strm]), Z_STREAM_ERROR);
        // deflate() refuses a flush value outside Z_NO_FLUSH..Z_BLOCK without a message.
        assert_eq!(h.code("deflateInit_", &[strm, 6, good, 112]), Z_OK);
        for flush in [6, -1] {
            assert_eq!(h.code("deflate", &[strm, flush as u64]), Z_STREAM_ERROR);
            assert_eq!(h.u64_at(strm, MSG), 0);
        }
        // A missing output buffer, or input without a buffer, is a stream error for both.
        let istrm = h.stream(0, 0, 0, 16);
        assert_eq!(h.code("inflateInit_", &[istrm, good, 112]), Z_OK);
        assert_eq!(h.code("deflate", &[strm, Z_NO_FLUSH as u64]), Z_STREAM_ERROR);
        assert_eq!(h.code("inflate", &[istrm, Z_NO_FLUSH as u64]), Z_STREAM_ERROR);
        let out = h.memory.heap_allocate(16).expect("output");
        h.set64(istrm, NEXT_OUT, out);
        h.set32(istrm, AVAIL_IN, 4);
        assert_eq!(h.code("inflate", &[istrm, Z_NO_FLUSH as u64]), Z_STREAM_ERROR);
        // An empty call is fine unless it was told to finish; inflate() accepts any flush value.
        h.set32(istrm, AVAIL_IN, 0);
        assert_eq!(h.code("inflate", &[istrm, Z_FINISH as u64]), Z_BUF_ERROR);
        assert_eq!(h.code("inflate", &[istrm, 99]), Z_OK);
        assert_eq!(h.code("inflate", &[istrm, -7i64 as u64]), Z_OK);
        // A deflate stream given to inflate, and the other way round, is refused and left in place.
        let data = h.alloc(b"some bytes to compress");
        let buf = h.memory.heap_allocate(64).expect("output");
        h.set64(strm, NEXT_IN, data);
        h.set32(strm, AVAIL_IN, 22);
        h.set64(strm, NEXT_OUT, buf);
        h.set32(strm, AVAIL_OUT, 64);
        assert_eq!(h.code("inflate", &[strm, Z_NO_FLUSH as u64]), Z_STREAM_ERROR);
        assert_eq!(h.code("inflateEnd", &[strm]), Z_STREAM_ERROR);
        assert_eq!(h.code("inflateReset", &[strm]), Z_STREAM_ERROR);
        assert_eq!(h.code("deflate", &[istrm, Z_FINISH as u64]), Z_STREAM_ERROR);
        assert_eq!(h.code("deflateEnd", &[istrm]), Z_STREAM_ERROR);
        assert_eq!(h.code("deflateReset", &[istrm]), Z_STREAM_ERROR);
        assert_eq!(h.code("deflate", &[strm, Z_FINISH as u64]), Z_STREAM_END);
        assert_eq!(h.code("deflateEnd", &[strm]), Z_OK);
        assert_eq!(h.code("inflateEnd", &[istrm]), Z_OK);
    }

    #[test]
    fn guest_reset_and_end_follow_zlib() {
        let mut h = Harness::new();
        let (version, data) = (h.alloc(b"1.2.13\0"), h.alloc(b"some bytes to compress"));
        let out = h.memory.heap_allocate(64).expect("output");
        let strm = h.stream(data, 22, out, 64);
        assert_eq!(h.code("deflateInit_", &[strm, 9, version, 112]), Z_OK);
        assert_eq!(h.code("deflate", &[strm, Z_NO_FLUSH as u64]), Z_OK);
        // The header is already out, so the stream is busy (BUSY_STATE) and cannot be ended.
        assert_eq!(h.code("deflateEnd", &[strm]), Z_DATA_ERROR);
        assert_eq!(h.code("deflateInit_", &[strm, 9, version, 112]), Z_OK);
        h.set64(strm, NEXT_IN, data);
        h.set32(strm, AVAIL_IN, 22);
        assert_eq!(h.code("deflate", &[strm, Z_SYNC_FLUSH as u64]), Z_OK);
        // A stream left between a flush and its end is a data error at deflateEnd.
        assert_eq!(h.code("deflateEnd", &[strm]), Z_DATA_ERROR);
        assert_eq!(h.code("deflateEnd", &[strm]), Z_STREAM_ERROR);
        assert_eq!(h.code("deflateInit_", &[strm, 9, version, 112]), Z_OK);
        h.set64(strm, NEXT_IN, data);
        h.set32(strm, AVAIL_IN, 22);
        assert_eq!(h.code("deflate", &[strm, Z_SYNC_FLUSH as u64]), Z_OK);
        // deflateReset starts over with the same framing and level: totals and message cleared,
        // Adler-32 back to 1, data_type unknown.
        assert_eq!(h.code("deflateReset", &[strm]), Z_OK);
        assert_eq!(h.code("deflateReset", &[strm]), Z_OK);
        assert_eq!((h.u64_at(strm, TOTAL_IN), h.u64_at(strm, TOTAL_OUT), h.u64_at(strm, MSG), h.u64_at(strm, ADLER)), (0, 0, 0, 1));
        assert_eq!(h.u32_at(strm, DATA_TYPE), Z_UNKNOWN as usize);
        h.set32(strm, AVAIL_IN, 0);
        h.set64(strm, NEXT_OUT, out);
        h.set32(strm, AVAIL_OUT, 64);
        assert_eq!(h.code("deflate", &[strm, Z_FINISH as u64]), Z_STREAM_END);
        let written = h.u64_at(strm, TOTAL_OUT) as usize;
        assert_eq!(h.memory.read_bytes(out, written).expect("stream"), zlib_compress(&[], 9));
        assert_eq!(h.code("deflateEnd", &[strm]), Z_OK);
    }

    #[test]
    fn guest_pending_output_is_delivered_over_several_calls() {
        let mut h = Harness::new();
        let data = noise(300);
        let (version, src) = (h.alloc(b"1.2.13\0"), h.alloc(&data));
        let packed = h.memory.heap_allocate(1024).expect("output");
        let strm = h.stream(src, data.len(), packed, 40);
        assert_eq!(h.code("deflateInit_", &[strm, 6, version, 112]), Z_OK);
        // Z_FINISH with a 40-byte window: only part of the stream fits, the rest waits.
        assert_eq!(h.code("deflate", &[strm, Z_FINISH as u64]), Z_OK);
        assert_eq!(h.u32_at(strm, AVAIL_IN), 0);
        assert_eq!(h.u64_at(strm, TOTAL_OUT), 40);
        assert_eq!(h.u32_at(strm, AVAIL_OUT), 0);
        // A full window is a buffer error; nothing is lost.
        assert_eq!(h.code("deflate", &[strm, Z_FINISH as u64]), Z_BUF_ERROR);
        assert_eq!(h.string_at(h.u64_at(strm, MSG)), "buffer error");
        let expected = zlib_compress(&data, 6);
        loop {
            let code = h.deflate_into(strm, packed, 1024, Z_FINISH);
            assert_ne!(code, Z_BUF_ERROR);
            if code == Z_STREAM_END { break; }
        }
        assert_eq!(h.u64_at(strm, TOTAL_OUT) as usize, expected.len());
        assert_eq!(h.memory.read_bytes(packed, expected.len()).expect("stream"), expected);
        assert_eq!(h.code("deflateEnd", &[strm]), Z_OK);
        // The same on the inflate side: a small output window collects the bytes over calls.
        let output = h.memory.heap_allocate(data.len()).expect("output");
        let istrm = h.stream(packed, expected.len(), output, 100);
        assert_eq!(h.code("inflateInit_", &[istrm, version, 112]), Z_OK);
        let mut delivered = 0usize;
        loop {
            h.set64(istrm, NEXT_OUT, output + delivered as u64);
            h.set32(istrm, AVAIL_OUT, (data.len() - delivered).min(100));
            let code = h.code("inflate", &[istrm, Z_NO_FLUSH as u64]);
            delivered = h.u64_at(istrm, TOTAL_OUT) as usize;
            match code {
                Z_STREAM_END => break,
                // Z_BUF_ERROR comes back once the window and the input are used up together.
                Z_OK | Z_BUF_ERROR => {}
                other => panic!("inflate returned {other} after {delivered} bytes"),
            }
        }
        assert_eq!(delivered, data.len());
        assert_eq!(h.memory.read_bytes(output, data.len()).expect("inflated"), data);
        assert_eq!(h.u64_at(istrm, ADLER), adler32_update(1, &data) as u64);
        assert_eq!(h.code("inflateEnd", &[istrm]), Z_OK);
    }

    #[test]
    fn guest_compress_uncompress_and_checksums_through_the_abi() {
        let mut h = Harness::new();
        let data = "Pack my box with five dozen liquor jugs. ".repeat(40).into_bytes();
        let (n, src) = (data.len() as u64, h.alloc(&data));
        let bound = h.invoke("compressBound", &[n]);
        assert_eq!(bound, n + (n >> 12) + (n >> 14) + (n >> 25) + 13);
        let (dest, dest_len) = (h.memory.heap_allocate(bound as usize + 16).expect("destination"), h.memory.heap_allocate(16).expect("length cell"));
        h.set64(dest_len, 0, bound);
        assert_eq!(h.code("compress", &[dest, dest_len, src, n]), Z_OK);
        let packed_len = h.u64_at(dest_len, 0) as usize;
        let packed = zlib_compress(&data, -1);
        assert!(packed_len < bound as usize);
        assert_eq!(h.memory.read_bytes(dest, packed_len).expect("compressed"), packed);
        // One byte short: the prefix that fits is written and reported, with Z_BUF_ERROR.
        let mut smaller = packed.clone();
        smaller.pop();
        h.set64(dest_len, 0, (packed_len - 1) as u64);
        assert_eq!(h.code("compress", &[dest, dest_len, src, n]), Z_BUF_ERROR);
        assert_eq!(h.u64_at(dest_len, 0), packed_len as u64 - 1);
        assert_eq!(h.memory.read_bytes(dest, packed_len - 1).expect("prefix"), smaller);
        // An invalid level clears *destLen and writes nothing.
        h.set64(dest_len, 0, bound);
        assert_eq!(h.code("compress2", &[dest, dest_len, src, n, 12]), Z_STREAM_ERROR);
        assert_eq!(h.u64_at(dest_len, 0), 0);
        assert_eq!(h.memory.read_bytes(dest, 1).expect("untouched"), smaller[..1].to_vec());

        let (out, out_len) = (h.memory.heap_allocate(data.len()).expect("output"), h.memory.heap_allocate(16).expect("length cell"));
        h.set64(out_len, 0, n);
        assert_eq!(h.code("uncompress", &[out, out_len, dest, packed_len as u64]), Z_OK);
        assert_eq!(h.u64_at(out_len, 0), n);
        assert_eq!(h.memory.read_bytes(out, data.len()).expect("uncompressed"), data);
        // A destination one byte short is filled completely and fails with Z_BUF_ERROR.
        h.set64(out_len, 0, n - 1);
        assert_eq!(h.code("uncompress", &[out, out_len, dest, packed_len as u64]), Z_BUF_ERROR);
        assert_eq!(h.u64_at(out_len, 0), n - 1);
        // Truncated input is a data error carrying the prefix that was decoded; if the prefix
        // happens to fill the destination exactly, zlib reports that as a buffer error.
        h.set64(out_len, 0, n);
        let code = h.code("uncompress", &[out, out_len, dest, (packed_len - 6) as u64]);
        let decoded = h.u64_at(out_len, 0) as usize;
        assert!(decoded <= data.len() && decoded + 258 >= data.len(), "{decoded} of {} decoded", data.len());
        assert_eq!(code, if decoded == data.len() { Z_BUF_ERROR } else { Z_DATA_ERROR });
        assert_eq!(h.memory.read_bytes(out, decoded).expect("prefix"), data[..decoded].to_vec());
        // A wrong checksum is a data error too, reported after all the data was decoded.
        h.set64(out_len, 0, n);
        h.memory.write_bytes(dest + packed_len as u64 - 1, &[packed[packed_len - 1] ^ 0xff]).expect("corrupt the checksum");
        assert_eq!(h.code("uncompress", &[out, out_len, dest, packed_len as u64]), Z_DATA_ERROR);
        assert_eq!(h.u64_at(out_len, 0), n);
        // With no destination at all only an empty stream is accepted.
        h.set64(out_len, 0, 0);
        assert_eq!(h.code("uncompress", &[out, out_len, dest, packed_len as u64]), Z_DATA_ERROR);
        assert_eq!(h.u64_at(out_len, 0), 0);
        // compress() needs destination room; the empty stream is 8 bytes.
        h.set64(dest_len, 0, bound);
        assert_eq!(h.code("compress", &[dest, dest_len, src, 0]), Z_OK);
        assert_eq!(h.u64_at(dest_len, 0), 8);
        h.set64(out_len, 0, 0);
        assert_eq!(h.code("uncompress", &[out, out_len, dest, 8]), Z_OK);
        assert_eq!(h.u64_at(out_len, 0), 0);

        // Streaming checksums and the zError texts.
        let (digits, wiki) = (h.alloc(b"123456789"), h.alloc(b"Wikipedia"));
        assert_eq!(h.invoke("crc32", &[0, digits, 9]), 0xcbf4_3926);
        assert_eq!(h.invoke("adler32", &[1, wiki, 9]), 0x11e6_0398);
        assert_eq!(h.invoke("crc32", &[0x1234_5678, 0, 0]), 0);
        assert_eq!(h.invoke("adler32", &[0x1234_5678, 0, 0]), 1);
        let first_half = h.invoke("crc32", &[0, digits, 4]);
        assert_eq!(h.invoke("crc32", &[first_half, digits + 4, 5]), 0xcbf4_3926);
        for (code, text) in [(2, "need dictionary"), (1, "stream end"), (0, ""), (-1, "file error"), (-2, "stream error"), (-3, "data error"), (-4, "insufficient memory"), (-5, "buffer error"), (-6, "incompatible version")] {
            let pointer = h.invoke("zError", &[code as i64 as u64]);
            assert_eq!(h.string_at(pointer), text, "zError({code})");
        }
    }

    #[test]
    fn guest_stream_state_belongs_to_the_environment() {
        // Two environments that happen to use the same guest addresses keep separate streams.
        let mut a = Harness::new();
        let mut b = Harness::new();
        let (version_a, version_b) = (a.alloc(b"1.2.13\0"), b.alloc(b"1.2.13\0"));
        let (strm_a, strm_b) = (a.memory.heap_allocate(112).expect("z_stream"), b.memory.heap_allocate(112).expect("z_stream"));
        assert_eq!(strm_a, strm_b);
        assert_eq!(a.code("deflateInit_", &[strm_a, 6, version_a, 112]), Z_OK);
        assert_eq!(b.code("inflateInit_", &[strm_b, version_b, 112]), Z_OK);
        // Each call refuses the other kind of stream.
        assert_eq!(a.code("inflate", &[strm_a, 0]), Z_STREAM_ERROR);
        assert_eq!(b.code("deflate", &[strm_b, 0]), Z_STREAM_ERROR);
        // Ending the stream in the second environment leaves the first one alone.
        assert_eq!(b.code("inflateEnd", &[strm_b]), Z_OK);
        assert_ne!(a.u64_at(strm_a, STATE), 0);
        assert_eq!(a.code("deflateEnd", &[strm_a]), Z_OK);
        assert_eq!(b.code("inflate", &[strm_b, 0]), Z_STREAM_ERROR);
    }

    #[test]
    fn guest_gzip_raw_and_auto_streams_round_trip() {
        let mut h = Harness::new();
        // 40 KiB keeps every case inside the 64 KiB output window, level 0 included: a stored
        // stream is a few bytes larger than its input.
        let data = sample()[..40_000].to_vec();
        let (version, src) = (h.alloc(b"1.2.13\0"), h.alloc(&data));
        let packed = h.memory.heap_allocate(1 << 16).expect("compressed");
        let output = h.memory.heap_allocate(data.len()).expect("output");
        let crc = crc32_update(0, &data);
        // Deflate windowBits, the inflate windowBits that reads it (zlib never writes an 8-bit
        // window), and the level.
        for (deflate_window, inflate_window, level) in [(31, 31, 9), (25, 25, 6), (-15, -15, 6), (-9, -9, 6), (15, 15, 0), (8, 9, 6), (9, 9, 6)] {
            let (strm, istrm) = (h.stream(src, data.len(), packed, 1 << 16), h.memory.heap_allocate(112).expect("z_stream"));
            assert_eq!(h.code("deflateInit2_", &[strm, level as u64, 8, deflate_window as u64, 8, 0, version, 112]), Z_OK);
            assert_eq!(h.code("deflate", &[strm, Z_FINISH as u64]), Z_STREAM_END, "windowBits {deflate_window}");
            let written = h.u64_at(strm, TOTAL_OUT) as usize;
            let bits = if deflate_window > 15 { deflate_window - 16 } else if deflate_window < 0 { -deflate_window } else if deflate_window == 8 { 9 } else { deflate_window } as u32;
            let mut expected = Vec::new();
            // Level 0 stores; every other level uses the fixed-Huffman encoder.
            let body = if level == 0 { deflate_stored(&data, true) } else { deflate_fixed_in_window(&data, bits) };
            if deflate_window > 15 {
                expected.extend_from_slice(&gz_header(level));
                expected.extend(body);
                expected.extend_from_slice(&crc.to_le_bytes());
                expected.extend_from_slice(&(data.len() as u32).to_le_bytes());
            } else if deflate_window < 0 {
                expected.extend(body);
            } else {
                expected.extend_from_slice(&zlib_header_for(level, bits));
                expected.extend(body);
                expected.extend_from_slice(&adler32_update(1, &data).to_be_bytes());
            }
            assert_eq!(h.memory.read_bytes(packed, written).expect("compressed"), expected, "windowBits {deflate_window}");
            assert_eq!(h.code("deflateEnd", &[strm]), Z_OK);
            assert_eq!(h.code("inflateInit2_", &[istrm, inflate_window as u64, version, 112]), Z_OK);
            h.set64(istrm, NEXT_IN, packed);
            h.set32(istrm, AVAIL_IN, written);
            h.set64(istrm, NEXT_OUT, output);
            h.set32(istrm, AVAIL_OUT, data.len());
            assert_eq!(h.code("inflate", &[istrm, Z_NO_FLUSH as u64]), Z_STREAM_END, "windowBits {deflate_window}");
            assert_eq!(h.memory.read_bytes(output, data.len()).expect("inflated"), data, "windowBits {deflate_window}");
            let adler = if deflate_window > 15 { crc } else if deflate_window < 0 { 0 } else { adler32_update(1, &data) };
            assert_eq!(h.u64_at(istrm, ADLER), adler as u64, "windowBits {deflate_window}");
            assert_eq!(h.code("inflateEnd", &[istrm]), Z_OK);
        }
        // The 8-bit header zlib writes for windowBits 8: CINFO 1, FLEVEL 2, check bits.
        assert_eq!(zlib_header_for(6, 9), [0x18, 0x95]);

        // windowBits 47 takes gzip and zlib streams alike, 16 accepts gzip only, and 0 takes
        // whatever window the header declares. The two streams need their own windows, or the
        // second deflate overwrites the first one's bytes.
        let (strm, istrm) = (h.memory.heap_allocate(112).expect("z_stream"), h.memory.heap_allocate(112).expect("z_stream"));
        let packed_zlib = h.memory.heap_allocate(1 << 16).expect("zlib window");
        let packed_gzip = h.memory.heap_allocate(1 << 16).expect("gzip window");
        let zlib_len = deflate_once(&mut h, strm, version, src, data.len(), packed_zlib, 15, 6);
        let gzip_len = deflate_once(&mut h, strm, version, src, data.len(), packed_gzip, 31, 6);
        for (length, source, window, expected, message) in [
            (zlib_len, packed_zlib, 47, Z_STREAM_END, ""), (zlib_len, packed_zlib, 0, Z_STREAM_END, ""), (zlib_len, packed_zlib, 15, Z_STREAM_END, ""),
            (zlib_len, packed_zlib, 16, Z_DATA_ERROR, "incorrect header check"),
            (gzip_len, packed_gzip, 47, Z_STREAM_END, ""), (gzip_len, packed_gzip, 16, Z_STREAM_END, ""), (gzip_len, packed_gzip, 31, Z_STREAM_END, ""),
            (gzip_len, packed_gzip, 0, Z_DATA_ERROR, "incorrect header check"),
        ] {
            let code = inflate_once(&mut h, istrm, version, source, length, output, data.len(), window);
            assert_eq!(code, expected, "windowBits {window}");
            if message.is_empty() {
                assert_eq!(h.memory.read_bytes(output, data.len()).expect("inflated"), data, "windowBits {window}");
                assert_eq!(h.u64_at(istrm, MSG), 0, "windowBits {window}");
            } else {
                assert_eq!(h.string_at(h.u64_at(istrm, MSG)), message, "windowBits {window}");
            }
        }
    }
}
