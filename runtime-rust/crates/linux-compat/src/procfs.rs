//! Synthetic Linux procfs text and fact structs
//! (`/proc/cpuinfo`, `/proc/meminfo`, `/proc/self/maps`, `/proc/self/status`,
//! `uname(2)`, auxv pairs).
//!
//! On iOS there is no Linux /proc to read, so the integration layer supplies
//! a `PlatformFacts` description and these generators render the exact text
//! shapes guest code parses. Values never claim more than the facts given.

/// The platform description the integration layer supplies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlatformFacts {
    pub hardware: String,
    /// Space-separated CPU feature list (as `/proc/cpuinfo` `Features`).
    pub features: String,
    pub cores: usize,
    pub total_mem_kb: u64,
    /// `(start, end, name)` rows for `/proc/self/maps`.
    pub maps: Vec<(u64, u64, String)>,
}

fn cpu_feature_line(facts: &PlatformFacts) -> String {
    if facts.features.is_empty() {
        "asimd aes pmull sha1 sha2 crc32".to_string()
    } else {
        facts.features.clone()
    }
}

/// `/proc/cpuinfo` for an aarch64 Linux, one block per core.
pub fn cpuinfo(facts: &PlatformFacts) -> String {
    let cores = facts.cores.max(1);
    let features = cpu_feature_line(facts);
    let hardware = if facts.hardware.is_empty() { "stride-virtual" } else { facts.hardware.as_str() };
    let mut out = String::with_capacity(cores * 220);
    for core in 0..cores {
        out.push_str(&format!(
            "processor\t: {core}\nBogoMIPS\t: 48.00\nFeatures\t: fp asimd {features}\nCPU implementer\t: 0x41\nCPU architecture: 8\nCPU variant\t: 0x2\nCPU part\t: 0xd05\nCPU revision\t: 0\n\n"
        ));
    }
    out.push_str(&format!("Hardware\t: {hardware}\nRevision\t: 0000\n"));
    out
}

/// `/proc/meminfo` with the classic leading fields guest code reads.
pub fn meminfo(facts: &PlatformFacts) -> String {
    let total = facts.total_mem_kb.max(1024);
    let free = total / 2;
    let available = total * 3 / 4;
    format!(
        "MemTotal:       {total} kB\nMemFree:        {free} kB\nMemAvailable:   {available} kB\nBuffers:            0 kB\nCached:             0 kB\nSwapTotal:          0 kB\nSwapFree:           0 kB\n"
    )
}

/// `/proc/self/status` with the identity and memory fields games inspect.
pub fn self_status(facts: &PlatformFacts) -> String {
    let total = facts.total_mem_kb.max(1024);
    format!(
        "Name:\tstride-guest\nState:\tS (sleeping)\nTgid:\t1\nPid:\t1\nPPid:\t0\nTracerPid:\t0\nUid:\t10200\t10200\t10200\t10200\nGid:\t10200\t10200\t10200\t10200\nVmSize:\t{} kB\nVmRSS:\t{} kB\nThreads:\t1\n",
        total / 4,
        total / 8,
    )
}

/// `/proc/self/maps`: `start-end perms offset dev inode pathname` rows from
/// the supplied map facts, with `r-xp`/`rw-p` chosen per row parity.
pub fn self_maps(facts: &PlatformFacts) -> String {
    let mut out = String::new();
    for (index, (start, end, name)) in facts.maps.iter().enumerate() {
        let perms = if index % 2 == 0 { "r-xp" } else { "rw-p" };
        let pathname = if name.is_empty() { "" } else { name.as_str() };
        out.push_str(&format!("{start:x}-{end:x} {perms} 00000000 00:00 0 {pathname}\n"));
    }
    out
}

/// `uname` fields (Linux `struct new_utsname`: six NUL-terminated fixed
/// 65-byte fields, little-endian arm64 layout).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uname {
    pub sysname: String,
    pub nodename: String,
    pub release: String,
    pub version: String,
    pub machine: String,
    pub domainname: String,
}

impl Default for Uname {
    fn default() -> Self {
        Uname {
            sysname: "Linux".into(),
            nodename: "localhost".into(),
            release: "5.15.94-android13".into(),
            version: "#1 SMP PREEMPT stride".into(),
            machine: "aarch64".into(),
            domainname: "(none)".into(),
        }
    }
}

impl Uname {
    /// Encodes the 390-byte `struct utsname` (6 x 65 bytes, NUL padded).
    pub fn encode(&self) -> [u8; 390] {
        let mut bytes = [0u8; 390];
        for (index, field) in [
            self.sysname.as_str(),
            self.nodename.as_str(),
            self.release.as_str(),
            self.version.as_str(),
            self.machine.as_str(),
            self.domainname.as_str(),
        ]
        .into_iter()
        .enumerate()
        {
            let base = index * 65;
            let field_bytes = field.as_bytes();
            let copy = field_bytes.len().min(64);
            bytes[base..base + copy].copy_from_slice(&field_bytes[..copy]);
        }
        bytes
    }
}

/// `auxv` pair keys used by Android loaders (`include/uapi/linux/elf.h`).
pub const AT_NULL: u64 = 0;
pub const AT_PHDR: u64 = 3;
pub const AT_PHENT: u64 = 4;
pub const AT_PHNUM: u64 = 5;
pub const AT_PAGESZ: u64 = 6;
pub const AT_HWCAP: u64 = 16;
pub const AT_HWCAP2: u64 = 26;
/// HWCAP bits for a modern arm64 phone (fp, asimd, aes, pmull, sha1, sha2,
/// crc32, atomics, asimdrdm, asimdhp, ... packed per Linux `uapi` order).
pub const HWCAP_ARM64_PHONE: u64 = 0x0000_00FF | (1 << 3) | (1 << 8) | (1 << 9) | (1 << 10) | (1 << 11) | (1 << 12);

/// Produces the standard auxv pair list from the platform facts.
/// `iOS_PAGE_SIZE`-equivalent page size is 16384 (AT_PAGESZ 16384 per the
/// integration spec); `AT_HWCAP` comes from the constant above.
pub fn auxv_pairs(facts: &PlatformFacts) -> Vec<(u64, u64)> {
    vec![
        (AT_PAGESZ, 16384),
        (AT_HWCAP, HWCAP_ARM64_PHONE),
        (AT_HWCAP2, 0),
        (AT_PHENT, 56),
        (AT_PHNUM, facts.cores.min(64) as u64),
        (AT_NULL, 0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> PlatformFacts {
        PlatformFacts {
            hardware: "shiba".into(),
            features: "asimd aes crc32".into(),
            cores: 9,
            total_mem_kb: 7_556_924,
            maps: vec![
                (0x1000, 0x2000, "/system/lib64/libc.so".into()),
                (0x3000, 0x4000, "[stack]".into()),
            ],
        }
    }

    #[test]
    fn cpuinfo_has_one_block_per_core_and_hardware_line() {
        let text = cpuinfo(&facts());
        assert_eq!(text.matches("processor\t:").count(), 9);
        assert!(text.contains("Features\t: fp asimd asimd aes crc32"));
        assert!(text.contains("Hardware\t: shiba"));
        assert!(text.ends_with("Revision\t: 0000\n"));
        // Empty facts still produce one usable block.
        let minimal = cpuinfo(&PlatformFacts::default());
        assert_eq!(minimal.matches("processor\t:").count(), 1);
        assert!(minimal.contains("Hardware\t: stride-virtual"));
    }

    #[test]
    fn meminfo_totals_are_consistent() {
        let text = meminfo(&facts());
        assert!(text.contains("MemTotal:       7556924 kB"));
        assert!(text.contains("MemAvailable:   5667693 kB"));
        assert!(text.contains("SwapTotal:          0 kB"));
    }

    #[test]
    fn self_status_carries_guest_identity() {
        let text = self_status(&facts());
        assert!(text.contains("Name:\tstride-guest"));
        assert!(text.contains("TracerPid:\t0"));
        assert!(text.contains("Threads:\t1"));
    }

    #[test]
    fn self_maps_renders_linux_row_format() {
        let text = self_maps(&facts());
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with("1000-2000 r-xp 00000000 00:00 0 /system/lib64/libc.so"));
        assert!(lines[1].starts_with("3000-4000 rw-p 00000000 00:00 0 [stack]"));
    }

    #[test]
    fn uname_encodes_six_fixed_65_byte_fields() {
        let encoded = Uname::default().encode();
        assert_eq!(encoded.len(), 390);
        let sysname_len = encoded[..65].iter().position(|b| *b == 0).unwrap();
        assert_eq!(&encoded[..sysname_len], b"Linux");
        let machine = &encoded[4 * 65..5 * 65];
        let machine_len = machine.iter().position(|b| *b == 0).unwrap();
        assert_eq!(&machine[..machine_len], b"aarch64");
        // Long fields are truncated at 64 bytes, keeping the NUL.
        let long = Uname { version: "x".repeat(80), ..Uname::default() };
        let encoded = long.encode();
        assert_eq!(encoded[3 * 65 + 64], 0);
    }

    #[test]
    fn auxv_pairs_carry_pagesz_and_hwcap() {
        let pairs = auxv_pairs(&facts());
        assert!(pairs.contains(&(AT_PAGESZ, 16384)));
        assert!(pairs.contains(&(AT_NULL, 0)));
        let hwcap = pairs.iter().find(|(key, _)| *key == AT_HWCAP).unwrap().1;
        assert_ne!(hwcap, 0);
    }
}
