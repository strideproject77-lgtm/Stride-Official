//! Native import coverage probe.
//!
//! Answers one question for a list of import symbol names: does the native
//! linker resolve this import *today*? The names usually come from a device
//! session log (see `scripts/device_log_symbols.py`); the probe then tells
//! which of the reported unresolved imports are still unresolved by the
//! current runtime, so coverage work can be ranked by real evidence.
//!
//! Every name is turned into one undefined GLOBAL symbol plus one
//! R_AARCH64_ABS64 relocation inside a minimal but complete ELF64 AArch64
//! shared library. That library goes through the production `load_library`
//! path (Bionic ABI thunks, shared libc data symbols) and the production
//! `apply_relocations` path, so the answer is the linker's real behaviour and
//! not a re-implementation of its lookup rules.
//!
//! Output: one line per name, `<STATUS>\t<name>`, sorted by name:
//!   RESOLVED   the relocation was applied
//!   NO_THUNK   a Bionic host handler exists but no guest ABI thunk/address
//!   MISSING    unresolved relocation symbol
//!   OTHER      any other relocation issue (the issue text is appended)
//!
//! Usage: cargo run --release --example symbol_probe -- <names.txt>
//! (`names.txt`: one symbol name per line, blank lines ignored.)

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use stride_dex_runtime::bionic::NativeLinker;

const PROBE_SONAME: &str = "libstride-import-probe.so";
const R_AARCH64_ABS64: u64 = 257;
const STB_GLOBAL: u8 = 1;

fn align_up(value: u64, alignment: u64) -> u64 {
    value.checked_add(alignment - 1).map(|sum| sum & !(alignment - 1)).unwrap_or(u64::MAX)
}

fn put_u16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}
fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}
fn put_u64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

/// Minimal ELF64 little-endian AArch64 shared library with one undefined
/// GLOBAL symbol and one ABS64 relocation slot per name. File offsets equal
/// virtual addresses, so the dynamic table addresses need no translation.
fn build_import_probe_elf(names: &[&str]) -> Vec<u8> {
    let count = names.len() as u64;
    let strings_len: u64 = 1 + names.iter().map(|name| name.len() as u64 + 1).sum::<u64>();

    let slots = 0x1000u64;
    let rela = slots + 8 * count;
    let dynsym = rela + 24 * count;
    let dynstr = dynsym + 24 * (count + 1);
    let hash = align_up(dynstr + strings_len, 8);
    // nbucket, nchain, one (empty) bucket, then one chain word per symbol.
    let dynamic = align_up(hash + 8 + 4 + 4 * (count + 1), 8);
    let dynamic_size = 9 * 16;
    let total = (dynamic + dynamic_size) as usize;

    let mut elf = vec![0u8; total];

    // ELF header.
    elf[0..4].copy_from_slice(b"\x7fELF");
    elf[4] = 2; // ELFCLASS64
    elf[5] = 1; // ELFDATA2LSB
    elf[6] = 1; // EV_CURRENT
    put_u16(&mut elf, 16, 3); // ET_DYN
    put_u16(&mut elf, 18, 183); // EM_AARCH64
    put_u32(&mut elf, 20, 1); // e_version
    put_u64(&mut elf, 32, 64); // e_phoff
    put_u16(&mut elf, 52, 64); // e_ehsize
    put_u16(&mut elf, 54, 56); // e_phentsize
    put_u16(&mut elf, 56, 2); // e_phnum

    fn phdr(elf: &mut [u8], index: usize, kind: u32, flags: u32, offset: u64, vaddr: u64, size: u64, align: u64) {
        let p = 64 + index * 56;
        put_u32(elf, p, kind);
        put_u32(elf, p + 4, flags);
        put_u64(elf, p + 8, offset);
        put_u64(elf, p + 16, vaddr);
        put_u64(elf, p + 24, vaddr); // p_paddr = p_vaddr
        put_u64(elf, p + 32, size);
        put_u64(elf, p + 40, size); // p_memsz = p_filesz
        put_u64(elf, p + 48, align);
    }
    phdr(&mut elf, 0, 1, 6, slots, slots, (dynamic + dynamic_size - slots) as u64, 0x1000); // PT_LOAD R+W
    phdr(&mut elf, 1, 2, 0, dynamic, dynamic, dynamic_size as u64, 8); // PT_DYNAMIC

    let mut name_offset = 1u64;
    for (index, name) in names.iter().enumerate() {
        let entry = rela as usize + index * 24;
        put_u64(&mut elf, entry, slots + 8 * index as u64); // r_offset
        put_u64(&mut elf, entry + 8, ((index as u64 + 1) << 32) | R_AARCH64_ABS64); // r_info
        put_u64(&mut elf, entry + 16, 0); // r_addend

        let symbol = dynsym as usize + (index + 1) * 24;
        put_u32(&mut elf, symbol, name_offset as u32); // st_name
        elf[symbol + 4] = (STB_GLOBAL << 4) | 0; // GLOBAL, NOTYPE
        put_u16(&mut elf, symbol + 6, 0); // SHN_UNDEF

        let start = dynstr as usize + name_offset as usize;
        elf[start..start + name.len()].copy_from_slice(name.as_bytes());
        name_offset += name.len() as u64 + 1;
    }

    put_u32(&mut elf, hash as usize, 1); // nbucket
    put_u32(&mut elf, hash as usize + 4, (count + 1) as u32); // nchain = symbol count
    // bucket[0] and every chain word stay zero: the table defines no lookup hits.

    let tags: [(i64, u64); 9] = [
        (4, hash),           // DT_HASH
        (5, dynstr),         // DT_STRTAB
        (10, strings_len),   // DT_STRSZ
        (6, dynsym),         // DT_SYMTAB
        (11, 24),            // DT_SYMENT
        (7, rela),           // DT_RELA
        (8, 24 * count),     // DT_RELASZ
        (9, 24),             // DT_RELAENT
        (0, 0),              // DT_NULL
    ];
    for (index, (tag, value)) in tags.iter().enumerate() {
        let at = dynamic as usize + index * 16;
        put_u64(&mut elf, at, *tag as u64);
        put_u64(&mut elf, at + 8, *value);
    }
    elf
}

/// Maps every issue of one module that names `name` to a status for it.
fn classify(issues: &[String], name: &str) -> &'static str {
    let module_prefix = format!("{PROBE_SONAME}: ");
    let builtin = format!("Bionic builtin {name} has a host handler but no guest ABI thunk/address");
    let missing = format!("unresolved relocation symbol {name} (");
    let mentioned = format!(" {name} (");
    issues.iter()
        .filter(|issue| issue.starts_with(&module_prefix))
        .find_map(|issue| {
            if issue.contains(&builtin) {
                Some("NO_THUNK")
            } else if issue.contains(&missing) {
                Some("MISSING")
            } else if issue.contains(&mentioned) {
                Some("OTHER")
            } else {
                None
            }
        })
        .unwrap_or("RESOLVED")
}

fn main() {
    let mut arguments = std::env::args().skip(1);
    let Some(names_path) = arguments.next() else {
        eprintln!("usage: symbol_probe <names.txt>");
        std::process::exit(2);
    };
    let text = fs::read_to_string(Path::new(&names_path)).unwrap_or_else(|error| {
        eprintln!("cannot read {names_path}: {error}");
        std::process::exit(2);
    });
    let names: Vec<&str> = text.lines().map(str::trim)
        .filter(|line| !line.is_empty()).collect();
    if names.is_empty() {
        eprintln!("no symbol names in {names_path}");
        std::process::exit(2);
    }

    let elf = build_import_probe_elf(&names);
    let mut linker = NativeLinker::new();
    linker.load_library(PROBE_SONAME, &elf).unwrap_or_else(|error| {
        eprintln!("probe library failed to load: {error}");
        std::process::exit(1);
    });
    let issues = linker.apply_relocations();

    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for name in &names {
        let status = classify(&issues, name);
        *counts.entry(status).or_insert(0) += 1;
        println!("{status}\t{name}");
    }
    eprintln!("probe: {} name(s): {:?} (issue lines: {})", names.len(), counts, issues.len());
    if std::env::var_os("SYMBOL_PROBE_ISSUES").is_some() {
        for issue in &issues {
            eprintln!("issue: {issue}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_a_loadable_probe_elf() {
        let elf = build_import_probe_elf(&["malloc", "__ definitely not a symbol"]);
        let mut linker = NativeLinker::new();
        linker.load_library(PROBE_SONAME, &elf).expect("probe ELF loads");
        let issues = linker.apply_relocations();
        assert_eq!(classify(&issues, "malloc"), "RESOLVED");
        assert_eq!(classify(&issues, "__ definitely not a symbol"), "MISSING");
    }
}
