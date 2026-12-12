//! Process-wide libc *data* symbols that native libraries import by address (`__sF`, `_ctype_`,
//! `__stack_chk_guard`, `tzname`, `optind`, `sys_signame`...). One region is built once and shared by
//! every loaded module, so `stdout` compares equal across libraries.

use std::collections::HashMap;

/// `sizeof(FILE)` in Bionic LP64; `stdin/stdout/stderr` are `&__sF[0..3]` at this stride.
pub const FILE_SIZE: u64 = 152;
pub const SIGNAL_COUNT: usize = 65;

const SIGNAL_NAMES: [&str; 32] = [
    "Unknown signal", "HUP", "INT", "QUIT", "ILL", "TRAP", "ABRT", "BUS", "FPE", "KILL", "USR1", "SEGV",
    "USR2", "PIPE", "ALRM", "TERM", "STKFLT", "CHLD", "CONT", "STOP", "TSTP", "TTIN", "TTOU", "URG",
    "XCPU", "XFSZ", "VTALRM", "PROF", "WINCH", "IO", "PWR", "SYS",
];

/// Bionic `_ctype_` classification bits.
const U: u8 = 0x01;
const L: u8 = 0x02;
const N: u8 = 0x04;
const S: u8 = 0x08;
const P: u8 = 0x10;
const C: u8 = 0x20;
const X: u8 = 0x40;
const B: u8 = 0x80;

fn ctype_flags(c: u8) -> u8 {
    match c {
        b' ' => S | B,
        9..=13 => C | S,
        0..=31 | 127 => C,
        b'0'..=b'9' => N,
        b'A'..=b'F' => U | X,
        b'G'..=b'Z' => U,
        b'a'..=b'f' => L | X,
        b'g'..=b'z' => L,
        33..=126 => P,
        _ => 0,
    }
}

pub struct DataRegion {
    pub bytes: Vec<u8>,
    /// Symbol name → absolute guest address.
    pub symbols: HashMap<String, u64>,
}

/// Builds the data region for a guest address `base` (the first byte of the region).
pub fn build(base: u64) -> DataRegion {
    let mut bytes: Vec<u8> = Vec::new();
    let mut symbols = HashMap::new();
    let mut place = |bytes: &mut Vec<u8>, name: &str, size: usize| -> usize {
        while bytes.len() % 16 != 0 { bytes.push(0); }
        let offset = bytes.len();
        bytes.resize(offset + size, 0);
        symbols.insert(name.to_owned(), base + offset as u64);
        offset
    };

    let sf_offset = place(&mut bytes, "__sF", FILE_SIZE as usize * 3);
    let sf = base + sf_offset as u64;
    let guard = place(&mut bytes, "__stack_chk_guard", 8);
    // Fixed, non-zero canary with a zero low byte (stops C-string overruns), as glibc does.
    bytes[guard..guard + 8].copy_from_slice(&0x5A17_C0DE_B16B_0A00u64.to_le_bytes());

    let ctype = place(&mut bytes, "_ctype_", 257);
    for c in 0..=255u8 { bytes[ctype + 1 + c as usize] = ctype_flags(c); }

    let strings_start = bytes.len();
    let _ = strings_start;
    // Strings first so pointers can reference them.
    let mut string_address = |bytes: &mut Vec<u8>, text: &str| -> u64 {
        while bytes.len() % 16 != 0 { bytes.push(0); }
        let offset = bytes.len();
        bytes.extend_from_slice(text.as_bytes());
        bytes.push(0);
        base + offset as u64
    };
    let utc = string_address(&mut bytes, "UTC");
    let signal_strings: Vec<u64> = (0..SIGNAL_COUNT).map(|index| {
        let text = if index < SIGNAL_NAMES.len() { SIGNAL_NAMES[index].to_owned() } else { format!("RT{}", index) };
        string_address(&mut bytes, &text)
    }).collect();

    let tzname = place(&mut bytes, "tzname", 16);
    bytes[tzname..tzname + 8].copy_from_slice(&utc.to_le_bytes());
    bytes[tzname + 8..tzname + 16].copy_from_slice(&utc.to_le_bytes());
    place(&mut bytes, "daylight", 4);
    place(&mut bytes, "timezone", 8);
    place(&mut bytes, "optarg", 8);
    let optind = place(&mut bytes, "optind", 4);
    bytes[optind..optind + 4].copy_from_slice(&1u32.to_le_bytes());
    let opterr = place(&mut bytes, "opterr", 4);
    bytes[opterr..opterr + 4].copy_from_slice(&1u32.to_le_bytes());
    place(&mut bytes, "optopt", 4);
    let signame = place(&mut bytes, "sys_signame", SIGNAL_COUNT * 8);
    for (index, address) in signal_strings.iter().enumerate() {
        bytes[signame + index * 8..signame + index * 8 + 8].copy_from_slice(&address.to_le_bytes());
    }
    // stdio stream variables point into the shared `__sF` array.
    for (index, name) in ["stdin", "stdout", "stderr"].iter().enumerate() {
        let at = place(&mut bytes, name, 8);
        bytes[at..at + 8].copy_from_slice(&(sf + FILE_SIZE * index as u64).to_le_bytes());
    }
    // `environ` points at an empty NULL-terminated vector until the guest sets variables.
    let empty_env = place(&mut bytes, "__stride_empty_environ", 8);
    let empty_env_address = base + empty_env as u64;
    for name in ["environ", "__environ"] {
        let at = place(&mut bytes, name, 8);
        bytes[at..at + 8].copy_from_slice(&empty_env_address.to_le_bytes());
    }
    // OpenSL ES interface IDs are pointers to unique 16-byte identity structures.
    for name in ["SL_IID_ENGINE", "SL_IID_PLAY", "SL_IID_RECORD", "SL_IID_VOLUME", "SL_IID_ANDROIDSIMPLEBUFFERQUEUE",
                 "SL_IID_BUFFERQUEUE", "SL_IID_ANDROIDCONFIGURATION"] {
        let id = place(&mut bytes, &format!("__stride_iid_{name}"), 16);
        let tag = name.bytes().fold(0u64, |h, b| h.wrapping_mul(131).wrapping_add(b as u64));
        bytes[id..id + 8].copy_from_slice(&tag.to_le_bytes());
        let id_address = base + id as u64;
        let at = place(&mut bytes, name, 8);
        bytes[at..at + 8].copy_from_slice(&id_address.to_le_bytes());
    }
    // AMediaFormat key constants are exported data objects (`const char*` in
    // the NDK); each resolves to the address of its key string.
    for (symbol, key) in [
        ("AMEDIAFORMAT_KEY_BIT_RATE", "bit-rate"),
        ("AMEDIAFORMAT_KEY_I_FRAME_INTERVAL", "i-frame-interval"),
        ("AMEDIAFORMAT_KEY_CHANNEL_COUNT", "channel-count"),
        ("AMEDIAFORMAT_KEY_COLOR_FORMAT", "color-format"),
        ("AMEDIAFORMAT_KEY_DURATION", "duration-us"),
        ("AMEDIAFORMAT_KEY_FRAME_RATE", "frame-rate"),
        ("AMEDIAFORMAT_KEY_HEIGHT", "height"),
        ("AMEDIAFORMAT_KEY_LANGUAGE", "language"),
        ("AMEDIAFORMAT_KEY_MIME", "mime"),
        ("AMEDIAFORMAT_KEY_SAMPLE_RATE", "sample-rate"),
        ("AMEDIAFORMAT_KEY_STRIDE", "stride"),
        ("AMEDIAFORMAT_KEY_WIDTH", "width"),
    ] {
        let value = string_address(&mut bytes, key);
        let at = place(&mut bytes, symbol, 8);
        bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    while bytes.len() % 16 != 0 { bytes.push(0); }
    DataRegion { bytes, symbols }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_u64(region: &DataRegion, base: u64, address: u64) -> u64 {
        let offset = (address - base) as usize;
        u64::from_le_bytes(region.bytes[offset..offset + 8].try_into().unwrap())
    }

    #[test]
    fn ctype_table_matches_bionic_classes() {
        let base = 0x7000_0000_0000u64;
        let region = build(base);
        let table = (region.symbols["_ctype_"] - base) as usize;
        let flags = |c: u8| region.bytes[table + 1 + c as usize];
        assert_eq!(region.bytes[table], 0, "entry for EOF");
        assert_eq!(flags(b'A'), U | X);
        assert_eq!(flags(b'z'), L);
        assert_eq!(flags(b'7'), N);
        assert_eq!(flags(b' '), S | B);
        assert_eq!(flags(b'\n'), C | S);
        assert_eq!(flags(b'!'), P);
        assert_eq!(flags(0), C);
        assert_eq!(flags(200), 0);
    }

    #[test]
    fn symbols_are_distinct_aligned_and_pointers_resolve_inside_the_region() {
        let base = 0x7000_0000_1000u64;
        let region = build(base);
        let end = base + region.bytes.len() as u64;
        let mut seen = std::collections::HashSet::new();
        for (name, address) in &region.symbols {
            assert!(*address >= base && *address < end, "{name} outside the region");
            assert!(seen.insert(*address), "{name} overlaps another symbol");
        }
        assert_eq!(region.symbols["__sF"], base);
        let tzname = region.symbols["tzname"];
        let utc = read_u64(&region, base, tzname);
        assert_eq!(&region.bytes[(utc - base) as usize..(utc - base) as usize + 4], b"UTC\0");
        let signame = region.symbols["sys_signame"];
        let hup = read_u64(&region, base, signame + 8);
        assert_eq!(&region.bytes[(hup - base) as usize..(hup - base) as usize + 4], b"HUP\0");
        let optind = (region.symbols["optind"] - base) as usize;
        assert_eq!(u32::from_le_bytes(region.bytes[optind..optind + 4].try_into().unwrap()), 1);
        let guard = (region.symbols["__stack_chk_guard"] - base) as usize;
        assert_ne!(u64::from_le_bytes(region.bytes[guard..guard + 8].try_into().unwrap()), 0);
    }
}
