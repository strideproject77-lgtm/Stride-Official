//! Ogg Vorbis I decoder (floor type 1, residue types 0/1/2, channel coupling) written from the
//! Vorbis I specification. `decode_ogg` returns interleaved 16-bit PCM. Floor type 0 streams (not
//! produced by any modern encoder) are rejected with an error rather than decoded wrongly.

use std::collections::HashMap;
use std::f64::consts::PI;

#[derive(Debug, Clone)]
pub struct DecodedAudio {
    pub sample_rate: u32,
    pub channels: u16,
    /// Interleaved samples.
    pub samples: Vec<i16>,
}

// ---------------------------------------------------------------- Ogg container

/// Splits an Ogg stream (single logical stream) into packets and returns the final granule position.
fn ogg_packets(data: &[u8]) -> Result<(Vec<Vec<u8>>, Option<u64>), String> {
    let mut packets = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let mut pos = 0usize;
    let mut last_granule = None;
    while pos < data.len() {
        if data.len() - pos < 27 || &data[pos..pos + 4] != b"OggS" { return Err("invalid Ogg page header".into()); }
        let granule = u64::from_le_bytes(data[pos + 6..pos + 14].try_into().unwrap());
        let count = data[pos + 26] as usize;
        let table_end = pos + 27 + count;
        if table_end > data.len() { return Err("truncated Ogg segment table".into()); }
        let lacing = &data[pos + 27..table_end];
        let body: usize = lacing.iter().map(|b| *b as usize).sum();
        if table_end + body > data.len() { return Err("truncated Ogg page body".into()); }
        let mut at = table_end;
        for lace in lacing {
            current.extend_from_slice(&data[at..at + *lace as usize]);
            at += *lace as usize;
            if *lace < 255 { packets.push(std::mem::take(&mut current)); }
        }
        if granule != u64::MAX { last_granule = Some(granule); }
        pos = table_end + body;
    }
    Ok((packets, last_granule))
}

// ---------------------------------------------------------------- bit reader

struct Bits<'a> { data: &'a [u8], pos: usize }

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self { Self { data, pos: 0 } }
    fn eof(&self) -> bool { self.pos >= self.data.len() * 8 }
    fn bit(&mut self) -> Result<u32, String> {
        let byte = *self.data.get(self.pos >> 3).ok_or("end of packet")?;
        let b = (byte >> (self.pos & 7)) & 1;
        self.pos += 1;
        Ok(b as u32)
    }
    fn read(&mut self, n: u32) -> Result<u32, String> {
        let mut v = 0u32;
        for i in 0..n { v |= self.bit()? << i; }
        Ok(v)
    }
}

fn ilog(mut v: u32) -> u32 { let mut n = 0; while v > 0 { n += 1; v >>= 1; } n }

fn float32_unpack(x: u32) -> f64 {
    let mantissa = (x & 0x1f_ffff) as f64;
    let exponent = ((x & 0x7fe0_0000) >> 21) as i32;
    let m = if x & 0x8000_0000 != 0 { -mantissa } else { mantissa };
    m * 2f64.powi(exponent - 788)
}

// ---------------------------------------------------------------- codebooks

struct Codebook {
    dimensions: usize,
    codes: HashMap<u64, u32>, // (length << 32 | code) -> entry
    max_length: u32,
    /// entries * dimensions vector values (empty without a lookup table)
    vectors: Vec<f32>,
}

impl Codebook {
    fn parse(b: &mut Bits) -> Result<Self, String> {
        if b.read(24)? != 0x564342 { return Err("codebook sync pattern missing".into()); }
        let dimensions = b.read(16)? as usize;
        let entries = b.read(24)? as usize;
        if dimensions == 0 { return Err("codebook with zero dimensions".into()); }
        let mut lengths = vec![0u32; entries];
        if b.bit()? == 1 {
            let mut entry = 0usize;
            let mut len = b.read(5)? + 1;
            while entry < entries {
                let number = b.read(ilog((entries - entry) as u32))? as usize;
                if entry + number > entries || len > 32 { return Err("invalid ordered codebook".into()); }
                for l in lengths.iter_mut().skip(entry).take(number) { *l = len; }
                entry += number;
                len += 1;
            }
        } else {
            let sparse = b.bit()? == 1;
            for l in lengths.iter_mut() {
                if sparse { if b.bit()? == 1 { *l = b.read(5)? + 1; } } else { *l = b.read(5)? + 1; }
            }
        }
        // codeword assignment (libvorbis _make_words)
        let mut marker = [0u32; 33];
        let mut codes = HashMap::new();
        let mut max_length = 0;
        for (i, &length) in lengths.iter().enumerate() {
            if length == 0 { continue; }
            let mut entry = marker[length as usize];
            if length < 32 && (entry >> length) != 0 { return Err("overpopulated Huffman tree".into()); }
            codes.insert(((length as u64) << 32) | entry as u64, i as u32);
            max_length = max_length.max(length);
            let mut j = length as usize;
            while j > 0 {
                if marker[j] & 1 == 1 {
                    if j == 1 { marker[1] += 1; } else { marker[j] = marker[j - 1] << 1; }
                    break;
                }
                marker[j] += 1;
                j -= 1;
            }
            for j in (length as usize + 1)..33 {
                if (marker[j] >> 1) == entry { entry = marker[j]; marker[j] = marker[j - 1] << 1; } else { break; }
            }
        }
        let lookup_type = b.read(4)?;
        let mut vectors = Vec::new();
        if lookup_type == 1 || lookup_type == 2 {
            let min = float32_unpack(b.read(32)?);
            let delta = float32_unpack(b.read(32)?);
            let value_bits = b.read(4)? + 1;
            let sequence = b.bit()? == 1;
            let lookup_values = if lookup_type == 1 {
                let mut r = 0usize;
                loop {
                    let next = r + 1;
                    let mut p = 1u128;
                    for _ in 0..dimensions { p = p.saturating_mul(next as u128); }
                    if p > entries as u128 { break; }
                    r = next;
                }
                r
            } else { entries * dimensions };
            let mut mult = Vec::with_capacity(lookup_values);
            for _ in 0..lookup_values { mult.push(b.read(value_bits)? as f64); }
            vectors = vec![0f32; entries * dimensions];
            for e in 0..entries {
                let mut last = 0.0f64;
                let mut divisor = 1usize;
                for i in 0..dimensions {
                    let idx = if lookup_type == 1 { (e / divisor) % lookup_values.max(1) } else { e * dimensions + i };
                    let value = mult.get(idx).copied().unwrap_or(0.0) * delta + min + last;
                    if sequence { last = value; }
                    vectors[e * dimensions + i] = value as f32;
                    if lookup_type == 1 { divisor = divisor.saturating_mul(lookup_values.max(1)); }
                }
            }
        } else if lookup_type != 0 {
            return Err("unsupported codebook lookup type".into());
        }
        Ok(Self { dimensions, codes, max_length, vectors })
    }

    fn decode_entry(&self, b: &mut Bits) -> Result<u32, String> {
        let mut code = 0u64;
        for length in 1..=self.max_length {
            code = (code << 1) | b.bit()? as u64;
            if let Some(entry) = self.codes.get(&(((length as u64) << 32) | code)) { return Ok(*entry); }
        }
        Err("invalid Huffman code".into())
    }

    fn vector(&self, entry: u32) -> Result<&[f32], String> {
        if self.vectors.is_empty() { return Err("codebook used for VQ has no lookup table".into()); }
        let at = entry as usize * self.dimensions;
        self.vectors.get(at..at + self.dimensions).ok_or_else(|| "codebook entry out of range".to_owned())
    }
}

// ---------------------------------------------------------------- setup structures

struct Floor1 {
    partition_classes: Vec<usize>,
    class_dimensions: Vec<usize>,
    class_subclasses: Vec<u32>,
    class_masterbooks: Vec<usize>,
    subclass_books: Vec<Vec<i32>>,
    multiplier: i32,
    x: Vec<i32>,
    /// indices of `x` sorted by value
    order: Vec<usize>,
    range_bits: u32,
}

struct Residue {
    kind: u32,
    begin: usize,
    end: usize,
    partition_size: usize,
    classifications: usize,
    classbook: usize,
    books: Vec<[i32; 8]>,
}

struct Mapping {
    coupling: Vec<(usize, usize)>,
    mux: Vec<usize>,
    submaps: Vec<(usize, usize)>, // (floor, residue)
}

struct Mode { blockflag: bool, mapping: usize }

struct Setup {
    codebooks: Vec<Codebook>,
    floors: Vec<Floor1>,
    residues: Vec<Residue>,
    mappings: Vec<Mapping>,
    modes: Vec<Mode>,
}

fn parse_setup(data: &[u8], channels: usize) -> Result<Setup, String> {
    let mut b = Bits::new(data);
    if b.read(8)? != 5 || data.get(1..7) != Some(b"vorbis") { return Err("not a Vorbis setup header".into()); }
    b.pos = 56;
    let count = b.read(8)? + 1;
    let mut codebooks = Vec::new();
    for _ in 0..count { codebooks.push(Codebook::parse(&mut b)?); }
    let count = b.read(6)? + 1;
    for _ in 0..count { if b.read(16)? != 0 { return Err("nonzero time domain transform".into()); } }
    let count = b.read(6)? + 1;
    let mut floors = Vec::new();
    for _ in 0..count {
        if b.read(16)? != 1 { return Err("floor type 0 streams are not supported".into()); }
        let partitions = b.read(5)? as usize;
        let mut partition_classes = Vec::new();
        let mut max_class = 0usize;
        for _ in 0..partitions { let c = b.read(4)? as usize; max_class = max_class.max(c); partition_classes.push(c); }
        let (mut class_dimensions, mut class_subclasses, mut class_masterbooks, mut subclass_books) = (vec![], vec![], vec![], vec![]);
        for _ in 0..=max_class {
            class_dimensions.push(b.read(3)? as usize + 1);
            let sub = b.read(2)?;
            class_subclasses.push(sub);
            class_masterbooks.push(if sub > 0 { b.read(8)? as usize } else { 0 });
            let mut books = Vec::new();
            for _ in 0..(1u32 << sub) { books.push(b.read(8)? as i32 - 1); }
            subclass_books.push(books);
        }
        let multiplier = b.read(2)? as i32 + 1;
        let range_bits = b.read(4)?;
        let mut x = vec![0, 1i32 << range_bits];
        for &c in &partition_classes { for _ in 0..class_dimensions[c] { x.push(b.read(range_bits)? as i32); } }
        let mut order: Vec<usize> = (0..x.len()).collect();
        order.sort_by_key(|&i| x[i]);
        floors.push(Floor1 { partition_classes, class_dimensions, class_subclasses, class_masterbooks, subclass_books, multiplier, x, order, range_bits });
    }
    let count = b.read(6)? + 1;
    let mut residues = Vec::new();
    for _ in 0..count {
        let kind = b.read(16)?;
        if kind > 2 { return Err("unknown residue type".into()); }
        let begin = b.read(24)? as usize;
        let end = b.read(24)? as usize;
        let partition_size = b.read(24)? as usize + 1;
        let classifications = b.read(6)? as usize + 1;
        let classbook = b.read(8)? as usize;
        let mut cascade = Vec::new();
        for _ in 0..classifications {
            let low = b.read(3)?;
            let high = if b.bit()? == 1 { b.read(5)? } else { 0 };
            cascade.push(high * 8 + low);
        }
        let mut books = Vec::new();
        for c in cascade {
            let mut row = [-1i32; 8];
            for (j, slot) in row.iter_mut().enumerate() { if c & (1 << j) != 0 { *slot = b.read(8)? as i32; } }
            books.push(row);
        }
        residues.push(Residue { kind, begin, end, partition_size, classifications, classbook, books });
    }
    let count = b.read(6)? + 1;
    let mut mappings = Vec::new();
    for _ in 0..count {
        if b.read(16)? != 0 { return Err("unknown mapping type".into()); }
        let submaps_n = if b.bit()? == 1 { b.read(4)? as usize + 1 } else { 1 };
        let mut coupling = Vec::new();
        if b.bit()? == 1 {
            let steps = b.read(8)? + 1;
            for _ in 0..steps {
                let m = b.read(ilog(channels as u32 - 1))? as usize;
                let a = b.read(ilog(channels as u32 - 1))? as usize;
                if m >= channels || a >= channels || m == a { return Err("invalid channel coupling".into()); }
                coupling.push((m, a));
            }
        }
        if b.read(2)? != 0 { return Err("reserved mapping bits set".into()); }
        let mut mux = vec![0usize; channels];
        if submaps_n > 1 { for m in mux.iter_mut() { *m = b.read(4)? as usize; } }
        let mut submaps = Vec::new();
        for _ in 0..submaps_n { b.read(8)?; submaps.push((b.read(8)? as usize, b.read(8)? as usize)); }
        mappings.push(Mapping { coupling, mux, submaps });
    }
    let count = b.read(6)? + 1;
    let mut modes = Vec::new();
    for _ in 0..count {
        let blockflag = b.bit()? == 1;
        if b.read(16)? != 0 || b.read(16)? != 0 { return Err("unsupported window/transform type".into()); }
        modes.push(Mode { blockflag, mapping: b.read(8)? as usize });
    }
    if b.bit()? != 1 { return Err("setup framing bit missing".into()); }
    for m in &mappings {
        if m.submaps.iter().any(|(f, r)| *f >= floors.len() || *r >= residues.len()) { return Err("mapping references a missing floor/residue".into()); }
    }
    if modes.iter().any(|m| m.mapping >= mappings.len()) { return Err("mode references a missing mapping".into()); }
    for r in &residues {
        if r.classbook >= codebooks.len() || r.books.iter().any(|row| row.iter().any(|b| *b >= codebooks.len() as i32)) { return Err("residue references a missing codebook".into()); }
    }
    for f in &floors {
        if f.class_masterbooks.iter().any(|b| *b >= codebooks.len()) || f.subclass_books.iter().any(|v| v.iter().any(|b| *b >= codebooks.len() as i32)) { return Err("floor references a missing codebook".into()); }
    }
    Ok(Setup { codebooks, floors, residues, mappings, modes })
}

// ---------------------------------------------------------------- floor 1

fn floor_db(i: i32) -> f32 {
    // Vorbis floor1_inverse_dB_table: 256 entries spaced 140/256 dB apart, 1.0 at index 255.
    10f64.powf(-((255 - i.clamp(0, 255)) as f64) * (140.0 / 256.0) / 20.0) as f32
}

fn render_point(x0: i32, y0: i32, x1: i32, y1: i32, x: i32) -> i32 {
    let dy = y1 - y0;
    let adx = x1 - x0;
    let off = (dy.abs() * (x - x0)) / adx;
    if dy < 0 { y0 - off } else { y0 + off }
}

/// Returns None when the channel's floor is unused ("nonzero" flag clear).
fn decode_floor(f: &Floor1, books: &[Codebook], b: &mut Bits, half: usize) -> Result<Option<Vec<f32>>, String> {
    if b.bit()? == 0 { return Ok(None); }
    let range = [256, 128, 86, 64][(f.multiplier - 1) as usize];
    let n = f.x.len();
    let mut y = vec![0i32; n];
    y[0] = b.read(ilog(range as u32 - 1))? as i32;
    y[1] = b.read(ilog(range as u32 - 1))? as i32;
    let mut offset = 2;
    for &class in &f.partition_classes {
        let cdim = f.class_dimensions[class];
        let cbits = f.class_subclasses[class];
        let csub = (1u32 << cbits) - 1;
        let mut cval = if cbits > 0 { books[f.class_masterbooks[class]].decode_entry(b)? } else { 0 };
        for j in 0..cdim {
            let book = f.subclass_books[class][(cval & csub) as usize];
            cval >>= cbits;
            y[offset + j] = if book >= 0 { books[book as usize].decode_entry(b)? as i32 } else { 0 };
        }
        offset += cdim;
    }
    // amplitude value synthesis
    let mut fin = vec![0i32; n];
    let mut step2 = vec![false; n];
    fin[0] = y[0];
    fin[1] = y[1];
    step2[0] = true;
    step2[1] = true;
    for i in 2..n {
        let (mut low, mut high) = (0usize, 1usize);
        let (mut best_low, mut best_high) = (-1i32, i32::MAX);
        for j in 0..i {
            if f.x[j] < f.x[i] && f.x[j] > best_low { best_low = f.x[j]; low = j; }
            if f.x[j] > f.x[i] && f.x[j] < best_high { best_high = f.x[j]; high = j; }
        }
        let predicted = render_point(f.x[low], fin[low], f.x[high], fin[high], f.x[i]);
        let val = y[i];
        let highroom = range - predicted;
        let lowroom = predicted;
        let room = if highroom < lowroom { highroom * 2 } else { lowroom * 2 };
        if val != 0 {
            step2[low] = true;
            step2[high] = true;
            step2[i] = true;
            fin[i] = if val >= room {
                if highroom > lowroom { val - lowroom + predicted } else { predicted - val + highroom - 1 }
            } else if val & 1 == 1 { predicted - ((val + 1) / 2) } else { predicted + (val / 2) };
        } else {
            step2[i] = false;
            fin[i] = predicted;
        }
    }
    // curve synthesis
    let mut floor = vec![0f32; half];
    let first = f.order[0];
    let (mut lx, mut ly) = (0i32, (fin[first] * f.multiplier).clamp(0, 255));
    let (mut hx, mut hy) = (0i32, ly);
    let mut render = |x0: i32, y0: i32, x1: i32, y1: i32, floor: &mut Vec<f32>| {
        let dy = y1 - y0;
        let adx = x1 - x0;
        if adx <= 0 { return; }
        let ady0 = dy.abs();
        let base = dy / adx;
        let sy = if dy < 0 { base - 1 } else { base + 1 };
        let ady = ady0 - base.abs() * adx;
        let (mut y, mut err) = (y0, 0);
        if (x0 as usize) < half { floor[x0 as usize] = floor_db(y); }
        for x in (x0 + 1)..x1.min(half as i32) {
            err += ady;
            if err >= adx { err -= adx; y += sy; } else { y += base; }
            floor[x as usize] = floor_db(y);
        }
    };
    for &idx in f.order.iter().skip(1) {
        if step2[idx] {
            hy = (fin[idx] * f.multiplier).clamp(0, 255);
            hx = f.x[idx];
            render(lx, ly, hx, hy, &mut floor);
            lx = hx;
            ly = hy;
        }
    }
    if (hx as usize) < half { render(hx, hy, half as i32, hy, &mut floor); }
    Ok(Some(floor))
}

// ---------------------------------------------------------------- residue

fn decode_residue(r: &Residue, books: &[Codebook], b: &mut Bits, vectors: &mut [Vec<f32>], skip: &[bool], actual: usize) -> Result<(), String> {
    let classbook = &books[r.classbook];
    let cw = classbook.dimensions;
    let begin = r.begin.min(actual);
    let end = r.end.min(actual);
    if end <= begin { return Ok(()); }
    let partitions = (end - begin) / r.partition_size;
    let channels = vectors.len();
    let mut classes = vec![vec![0usize; partitions + cw]; channels];
    for pass in 0..8 {
        let mut p = 0;
        while p < partitions {
            if pass == 0 {
                for j in 0..channels {
                    if skip[j] { continue; }
                    let mut temp = classbook.decode_entry(b)? as usize;
                    for i in (0..cw).rev() {
                        classes[j][p + i] = temp % r.classifications;
                        temp /= r.classifications;
                    }
                }
            }
            for i in 0..cw {
                if p >= partitions { break; }
                for j in 0..channels {
                    if skip[j] { continue; }
                    let book_index = r.books[classes[j][p]][pass];
                    if book_index < 0 { continue; }
                    let book = &books[book_index as usize];
                    let offset = begin + p * r.partition_size;
                    let dim = book.dimensions;
                    if r.kind == 0 {
                        let step = r.partition_size / dim;
                        for s in 0..step {
                            let v = book.vector(book.decode_entry(b)?)?;
                            for k in 0..dim { if let Some(slot) = vectors[j].get_mut(offset + s + k * step) { *slot += v[k]; } }
                        }
                    } else {
                        let mut s = 0;
                        while s < r.partition_size {
                            let v = book.vector(book.decode_entry(b)?)?;
                            for k in 0..dim { if let Some(slot) = vectors[j].get_mut(offset + s + k) { *slot += v[k]; } }
                            s += dim;
                        }
                    }
                }
                p += 1;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- IMDCT

struct Imdct { m: usize, twiddle: Vec<(f64, f64)>, pre: Vec<(f64, f64)>, post: Vec<(f64, f64)> }

impl Imdct {
    fn new(n: usize) -> Self {
        let m = n / 2;
        let l = m / 2;
        let twiddle = (0..l / 2).map(|k| { let a = -2.0 * PI * k as f64 / l as f64; (a.cos(), a.sin()) }).collect();
        let pre = (0..l).map(|i| { let a = -PI * i as f64 / m as f64; (a.cos(), a.sin()) }).collect();
        let post = (0..l).map(|k| { let a = -PI * (k as f64 + 0.25) / m as f64; (a.cos(), a.sin()) }).collect();
        Self { m, twiddle, pre, post }
    }

    fn fft(&self, re: &mut [f64], im: &mut [f64]) {
        let n = re.len();
        let mut j = 0;
        for i in 1..n {
            let mut bit = n >> 1;
            while j & bit != 0 { j ^= bit; bit >>= 1; }
            j ^= bit;
            if i < j { re.swap(i, j); im.swap(i, j); }
        }
        let mut len = 2;
        while len <= n {
            let step = n / len;
            for start in (0..n).step_by(len) {
                for k in 0..len / 2 {
                    let (wr, wi) = self.twiddle[k * step];
                    let (a, c) = (start + k, start + k + len / 2);
                    let tr = re[c] * wr - im[c] * wi;
                    let ti = re[c] * wi + im[c] * wr;
                    re[c] = re[a] - tr; im[c] = im[a] - ti;
                    re[a] += tr; im[a] += ti;
                }
            }
            len <<= 1;
        }
    }

    /// DCT-IV of length m: C[k] = sum x[n] cos(pi/m (n+1/2)(k+1/2)).
    fn dct4(&self, x: &[f32]) -> Vec<f64> {
        let (m, l) = (self.m, self.m / 2);
        let mut re = vec![0f64; l];
        let mut im = vec![0f64; l];
        for i in 0..l {
            let (a, c) = (x[2 * i] as f64, x[m - 1 - 2 * i] as f64);
            let (pr, pi) = self.pre[i];
            re[i] = a * pr - c * pi;
            im[i] = a * pi + c * pr;
        }
        self.fft(&mut re, &mut im);
        let mut out = vec![0f64; m];
        for k in 0..l {
            let (pr, pi) = self.post[k];
            let (wr, wi) = (re[k] * pr - im[k] * pi, re[k] * pi + im[k] * pr);
            out[2 * k] = wr;
            out[m - 1 - 2 * k] = -wi;
        }
        out
    }

    /// n = 2m outputs: y[i] = sum_k X[k] cos(pi/m (i + 1/2 + m/2)(k + 1/2)).
    fn inverse(&self, coefficients: &[f32]) -> Vec<f32> {
        let m = self.m;
        let z = self.dct4(coefficients);
        (0..2 * m).map(|i| {
            let u = i + m / 2;
            (if u < m { z[u] } else if u < 2 * m { -z[2 * m - 1 - u] } else { -z[u - 2 * m] }) as f32
        }).collect()
    }
}

fn window_value(i: usize, start: usize, end: usize, rising: bool) -> f32 {
    let n = (end - start) as f64;
    let t = (i - start) as f64 + 0.5;
    let angle = if rising { t / n * PI / 2.0 } else { t / n * PI / 2.0 + PI / 2.0 };
    ((PI / 2.0) * angle.sin().powi(2)).sin() as f32
}

fn build_window(n: usize, blockflag: bool, prev_long: bool, next_long: bool, short: usize) -> Vec<f32> {
    let (ls, le) = if blockflag && !prev_long { (n / 4 - short / 4, n / 4 + short / 4) } else { (0, n / 2) };
    let (rs, re) = if blockflag && !next_long { (n * 3 / 4 - short / 4, n * 3 / 4 + short / 4) } else { (n / 2, n) };
    (0..n).map(|i| {
        if i < ls { 0.0 } else if i < le { window_value(i, ls, le, true) }
        else if i < rs { 1.0 } else if i < re { window_value(i, rs, re, false) } else { 0.0 }
    }).collect()
}

// ---------------------------------------------------------------- decoder

pub fn decode_ogg(data: &[u8]) -> Result<DecodedAudio, String> {
    let (packets, granule) = ogg_packets(data)?;
    if packets.len() < 4 { return Err("Ogg stream has too few packets for Vorbis".into()); }
    let id = &packets[0];
    if id.len() < 30 || id[0] != 1 || &id[1..7] != b"vorbis" { return Err("not a Vorbis stream".into()); }
    if u32::from_le_bytes(id[7..11].try_into().unwrap()) != 0 { return Err("unsupported Vorbis version".into()); }
    let channels = id[11] as usize;
    let sample_rate = u32::from_le_bytes(id[12..16].try_into().unwrap());
    let (bs0, bs1) = (1usize << (id[28] & 15), 1usize << (id[28] >> 4));
    if channels == 0 || sample_rate == 0 || bs0 < 64 || bs1 < bs0 || bs1 > 8192 { return Err("invalid Vorbis identification header".into()); }
    let setup = parse_setup(&packets[2], channels)?;
    let imdct = [Imdct::new(bs0), Imdct::new(bs1)];
    let mut out: Vec<Vec<f32>> = vec![Vec::new(); channels];
    let mut prev: Option<(usize, Vec<Vec<f32>>)> = None; // previous block size and its windowed output per channel
    let mode_bits = ilog(setup.modes.len() as u32 - 1);
    for packet in &packets[3..] {
        let mut b = Bits::new(packet);
        if b.bit()? != 0 { continue; } // not an audio packet
        let mode = &setup.modes[b.read(mode_bits)? as usize % setup.modes.len()];
        let (prev_long, next_long) = if mode.blockflag { (b.bit()? == 1, b.bit()? == 1) } else { (false, false) };
        let n = if mode.blockflag { bs1 } else { bs0 };
        let half = n / 2;
        let mapping = &setup.mappings[mode.mapping];
        // floors
        let mut floors: Vec<Option<Vec<f32>>> = Vec::new();
        for ch in 0..channels {
            let (floor_index, _) = mapping.submaps[mapping.mux[ch].min(mapping.submaps.len() - 1)];
            match decode_floor(&setup.floors[floor_index], &setup.codebooks, &mut b, half) {
                Ok(f) => floors.push(f),
                Err(_) if b.eof() => floors.push(None),
                Err(e) => return Err(e),
            }
        }
        // residues
        let mut spectra: Vec<Vec<f32>> = vec![vec![0f32; half]; channels];
        let no_residue: Vec<bool> = floors.iter().map(|f| f.is_none()).collect();
        for (smi, &(_, residue_index)) in mapping.submaps.iter().enumerate() {
            let chans: Vec<usize> = (0..channels).filter(|c| mapping.mux[*c] == smi || mapping.submaps.len() == 1).collect();
            if chans.is_empty() { continue; }
            let residue = &setup.residues[residue_index];
            let skip: Vec<bool> = chans.iter().map(|c| no_residue[*c]).collect();
            let result = if residue.kind == 2 {
                if skip.iter().all(|s| *s) { Ok(()) } else {
                    let mut v = vec![vec![0f32; half * chans.len()]];
                    let r = decode_residue(residue, &setup.codebooks, &mut b, &mut v, &[false], half * chans.len());
                    for (ci, &c) in chans.iter().enumerate() { for i in 0..half { spectra[c][i] = v[0][i * chans.len() + ci]; } }
                    r
                }
            } else {
                let mut v = vec![vec![0f32; half]; chans.len()];
                let r = decode_residue(residue, &setup.codebooks, &mut b, &mut v, &skip, half);
                for (ci, &c) in chans.iter().enumerate() { spectra[c] = std::mem::take(&mut v[ci]); }
                r
            };
            match result { Ok(()) => {}, Err(_) if b.eof() => {}, Err(e) => return Err(e) }
        }
        // inverse coupling
        for &(mi, ai) in mapping.coupling.iter().rev() {
            for i in 0..half {
                let (m, a) = (spectra[mi][i], spectra[ai][i]);
                let (nm, na) = if m > 0.0 { if a > 0.0 { (m, m - a) } else { (m + a, m) } } else if a > 0.0 { (m, m + a) } else { (m - a, m) };
                spectra[mi][i] = nm;
                spectra[ai][i] = na;
            }
        }
        // floor * residue, IMDCT, window
        let window = build_window(n, mode.blockflag, prev_long, next_long, bs0);
        let transform = &imdct[mode.blockflag as usize];
        let mut blocks = Vec::with_capacity(channels);
        for ch in 0..channels {
            match &floors[ch] {
                Some(floor) => for i in 0..half { spectra[ch][i] *= floor[i]; },
                None => spectra[ch].iter_mut().for_each(|v| *v = 0.0),
            }
            let mut time = transform.inverse(&spectra[ch]);
            for (t, w) in time.iter_mut().zip(&window) { *t *= *w; }
            blocks.push(time);
        }
        if let Some((prev_n, prev_blocks)) = &prev {
            let count = prev_n / 4 + n / 4;
            for ch in 0..channels {
                for i in 0..count {
                    // Each block only contributes inside its own extent; its window is zero elsewhere.
                    let a = prev_n / 2 + i;
                    let c = (n / 2 + i) as isize - count as isize;
                    let from_prev = if a < *prev_n { prev_blocks[ch][a] } else { 0.0 };
                    let from_cur = if c >= 0 { blocks[ch][c as usize] } else { 0.0 };
                    out[ch].push(from_prev + from_cur);
                }
            }
        }
        prev = Some((n, blocks));
    }
    let mut frames = out[0].len();
    if let Some(g) = granule { frames = frames.min(g as usize); }
    let mut samples = Vec::with_capacity(frames * channels);
    for i in 0..frames {
        for ch in 0..channels { samples.push((out[ch][i] * 32768.0).round().clamp(-32768.0, 32767.0) as i16); }
    }
    Ok(DecodedAudio { sample_rate, channels: channels as u16, samples })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/tests/fixtures/audio/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    fn compare(name: &str, reference: &str, channels: u16, rate: u32) {
        let audio = decode_ogg(&fixture(name)).unwrap();
        assert_eq!((audio.channels, audio.sample_rate), (channels, rate));
        let want: Vec<i16> = fixture(reference).chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        eprintln!("{name}: decoded {} samples, ffmpeg reference {}", audio.samples.len(), want.len());
        let common = audio.samples.len().min(want.len());
        let max_diff = (0..common).map(|i| (audio.samples[i] as i32 - want[i] as i32).abs()).max().unwrap();
        let peak = want.iter().map(|v| (*v as i32).abs()).max().unwrap();
        assert!(peak > 3000, "reference must be a real signal");
        assert!(max_diff <= 2, "{name}: max sample difference vs ffmpeg is {max_diff}");
        assert!(audio.samples.len().abs_diff(want.len()) <= 2 * channels as usize * 512, "length differs too much");
    }

    #[test]
    fn imdct_matches_the_direct_formula() {
        let n = 256;
        let t = Imdct::new(n);
        let x: Vec<f32> = (0..n / 2).map(|k| ((k * 37 % 11) as f32 - 5.0) / 7.0).collect();
        let fast = t.inverse(&x);
        let m = n / 2;
        for i in 0..n {
            let direct: f64 = (0..m).map(|k| x[k] as f64 * (PI / m as f64 * (i as f64 + 0.5 + m as f64 / 2.0) * (k as f64 + 0.5)).cos()).sum();
            assert!((fast[i] as f64 - direct).abs() < 1e-3, "i={i} fast={} direct={direct}", fast[i]);
        }
    }

    #[test]
    fn mono_tone_matches_ffmpeg_reference() { compare("tone_mono.ogg", "tone_mono.s16le", 1, 22050); }

    #[test]
    fn stereo_coupled_stream_matches_ffmpeg_reference() { compare("music_stereo.ogg", "music_stereo.s16le", 2, 22050); }

    /// Real-world check: `STRIDE_OGG=<file.ogg> STRIDE_OGG_REF=<ffmpeg s16le of it>` (ignored by default).
    #[test]
    #[ignore]
    fn external_file_matches_reference() {
        let (Ok(path), Ok(reference)) = (std::env::var("STRIDE_OGG"), std::env::var("STRIDE_OGG_REF")) else { return };
        let audio = decode_ogg(&std::fs::read(path).unwrap()).unwrap();
        let want: Vec<i16> = std::fs::read(reference).unwrap().chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        let common = audio.samples.len().min(want.len());
        let max_diff = (0..common).map(|i| (audio.samples[i] as i32 - want[i] as i32).abs()).max().unwrap();
        eprintln!("decoded {} ref {} max_diff {max_diff} rate {} ch {}", audio.samples.len(), want.len(), audio.sample_rate, audio.channels);
        assert!(max_diff <= 2);
    }

    #[test]
    fn rejects_garbage_and_truncated_streams() {
        assert!(decode_ogg(b"not ogg").is_err());
        let ogg = fixture("tone_mono.ogg");
        assert!(decode_ogg(&ogg[..60]).is_err());
        let mut bad = ogg.clone();
        bad[27 + 1 + 5] ^= 0xFF; // corrupt the identification header
        assert!(decode_ogg(&bad).is_err());
    }
}
