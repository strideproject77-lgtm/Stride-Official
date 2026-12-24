//! Launch-time preflight: one static pass that lists *every* gap a package is known to hit —
//! unsupported ARM64 encodings in its native libraries and framework APIs its DEX calls that this
//! runtime does not serve — so a single device log names all blockers instead of only the first
//! one the guest happens to reach. It is a static scan: it proves a gap exists, not that the code
//! path is executed, and it cannot see runtime-only failures (memory, threads, GL behaviour).
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::api_coverage::{analyze, Support};
use crate::arm64_guest::InstructionProbe;
use crate::bionic::LoadedNativeModule;
use crate::jni::JniNativeRegistry;

/// Words of one executable region that decode to nothing the interpreter supports, grouped by
/// encoding class (register fields masked) with a sample word and a count.
#[derive(Debug, Default, Clone)]
pub struct InstructionSweep {
    pub scanned_words: u64,
    pub total_words: u64,
    pub classes: BTreeMap<u32, (u32, u64, u64)>, // class -> (sample word, count, first guest offset)
}

pub fn encoding_class(word: u32) -> u32 {
    word & 0xFFE0_FC00
}

/// Sweeps `code` (little-endian words) and adds findings to `sweep`; stops at `deadline`.
pub fn sweep_code(probe: &mut InstructionProbe, code: &[u8], base_offset: u64, deadline: Instant, sweep: &mut InstructionSweep) {
    sweep.total_words += (code.len() / 4) as u64;
    let mut seen_supported: std::collections::HashSet<u32> = std::collections::HashSet::new();
    for (index, chunk) in code.chunks_exact(4).enumerate() {
        if index & 0x3FFF == 0 && Instant::now() >= deadline { return; }
        let word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        sweep.scanned_words += 1;
        // Branch/ALU encodings repeat heavily; classify each (register-masked) class once.
        let class = encoding_class(word);
        if let Some(entry) = sweep.classes.get_mut(&class) {
            entry.1 += 1;
            continue;
        }
        if seen_supported.contains(&class) { continue; }
        if probe.is_unsupported(word) {
            sweep.classes.insert(class, (word, 1, base_offset + (index as u64) * 4));
        } else {
            seen_supported.insert(class);
        }
    }
}

pub fn sweep_modules<'a>(modules: impl Iterator<Item = &'a LoadedNativeModule>, budget: Duration) -> Vec<(String, InstructionSweep)> {
    let deadline = Instant::now() + budget;
    let mut probe = InstructionProbe::new();
    let mut out = Vec::new();
    for module in modules {
        let mut sweep = InstructionSweep::default();
        for segment in &module.plan.segment_copies {
            if !segment.protection.executable { continue; }
            let start = segment.image_offset as usize;
            let Some(end) = start.checked_add(segment.memory_size as usize).filter(|e| *e <= module.mapped_image.len()) else { continue };
            sweep_code(&mut probe, &module.mapped_image[start..end], segment.image_offset, deadline, &mut sweep);
        }
        out.push((module.name.clone(), sweep));
    }
    out
}

pub fn render_instruction_sweep(results: &[(String, InstructionSweep)], per_module_limit: usize) -> String {
    let mut out = String::new();
    let mut total_classes = 0usize;
    for (name, sweep) in results {
        total_classes += sweep.classes.len();
        let coverage = if sweep.total_words == 0 { 100.0 } else { sweep.scanned_words as f64 * 100.0 / sweep.total_words as f64 };
        out.push_str(&format!("{}: scanned {:.0}% of {} words, {} unsupported encoding class(es)\n",
            name, coverage, sweep.total_words, sweep.classes.len()));
        let mut ranked: Vec<_> = sweep.classes.iter().collect();
        ranked.sort_by(|a, b| b.1 .1.cmp(&a.1 .1));
        for (_, (word, count, offset)) in ranked.into_iter().take(per_module_limit) {
            out.push_str(&format!("  {:#010x} x{} first at +{:#x}\n", word, count, offset));
        }
    }
    out.push_str(&format!("TOTAL unsupported encoding classes across modules: {total_classes}\n"));
    out.push_str("Note: words inside code sections can also be inline data (literal pools/jump tables); a class with a count of 1-2 may be data.");
    out
}

/// Static API coverage for the whole package; returns (rendered report, missing-method count).
pub fn render_dex_preflight(dexes: Vec<Vec<u8>>, jni: &JniNativeRegistry, limit: usize) -> (String, usize) {
    let report = analyze(&[dexes], jni);
    let missing = report.entries.iter().filter(|entry| entry.support == Support::Missing).count();
    (report.render(limit), missing)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_reports_unsupported_encodings_once_per_class_and_skips_supported_code() {
        let mut probe = InstructionProbe::new();
        assert!(!probe.is_unsupported(0xD503_201F), "nop is supported");
        assert!(!probe.is_unsupported(0xD65F_03C0), "ret is supported");
        assert!(probe.is_unsupported(0xFFFF_FFFF), "an undefined encoding is reported");
        let mut code = Vec::new();
        for word in [0xD503_201Fu32, 0xFFFF_FFFF, 0xD65F_03C0, 0xFFFF_FFFF] {
            code.extend_from_slice(&word.to_le_bytes());
        }
        let mut sweep = InstructionSweep::default();
        sweep_code(&mut probe, &code, 0x1000, Instant::now() + Duration::from_secs(5), &mut sweep);
        assert_eq!(sweep.scanned_words, 4);
        let entry = sweep.classes.get(&encoding_class(0xFFFF_FFFF)).expect("class recorded");
        assert_eq!((entry.0, entry.1, entry.2), (0xFFFF_FFFF, 2, 0x1004));
        let text = render_instruction_sweep(&[("libx.so".into(), sweep)], 5);
        assert!(text.contains("libx.so") && text.contains("0xffffffff x2"), "{text}");
    }
}
