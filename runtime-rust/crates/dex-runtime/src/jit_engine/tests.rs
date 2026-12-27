use super::*;
use crate::arm64_guest::{run_aarch64, run_aarch64_with_trap_handler, MemoryProtection};

const CODE: u64 = 0x10000;
const DATA: u64 = 0x11000;
const STACK_TOP: u64 = 0x14000;

/// Runs emitted blocks inside the interpreter, which plays the role of the host CPU.
struct Oracle {
    blocks: Vec<Vec<u8>>,
    epoch: u64,
    capacity: usize,
}

impl BlockExecutor for Oracle {
    fn install(&mut self, code: &[u8]) -> Option<u64> {
        if self.blocks.len() >= self.capacity { return None; }
        self.blocks.push(code.to_vec());
        Some(self.blocks.len() as u64 - 1)
    }
    fn reset(&mut self) { self.blocks.clear(); self.epoch += 1; }
    fn epoch(&self) -> u64 { self.epoch }
    fn execute(&mut self, handle: u64, state: &mut [u64; STATE_WORDS], guest: &mut [u8], guest_base: u64, pages: &[u8]) {
        const HOST: u64 = 0x100_0000;
        const STATE_AT: usize = 0x8000;
        const TABLE_AT: usize = 0x9000;
        const GUEST_AT: usize = 0x10000;
        let code = &self.blocks[handle as usize];
        assert!(code.len() <= STATE_AT);
        let mut bytes = vec![0u8; GUEST_AT + guest.len()];
        bytes[..code.len()].copy_from_slice(code);
        state[STATE_OFF_HOST_BASE / 8] = HOST + GUEST_AT as u64;
        state[STATE_OFF_GUEST_BASE / 8] = guest_base;
        state[STATE_OFF_PAGES / 8] = pages.len() as u64;
        state[STATE_OFF_TABLE / 8] = HOST + TABLE_AT as u64;
        for (i, word) in state.iter().enumerate() {
            bytes[STATE_AT + i * 8..STATE_AT + i * 8 + 8].copy_from_slice(&word.to_le_bytes());
        }
        bytes[TABLE_AT..TABLE_AT + pages.len()].copy_from_slice(pages);
        bytes[GUEST_AT..].copy_from_slice(guest);
        let mut memory = GuestMemory::from_bytes(HOST, bytes).unwrap();
        memory.set_jit(None);
        let mut cpu = Arm64Cpu { pc: HOST, ..Default::default() };
        cpu.x[0] = HOST + STATE_AT as u64;
        run_aarch64(&mut cpu, &mut memory, HOST, 100_000).expect("generated code must execute");
        let out = memory.read_bytes(HOST + STATE_AT as u64, STATE_SIZE_BYTES).unwrap();
        for (i, word) in state.iter_mut().enumerate() {
            *word = u64::from_le_bytes(out[i * 8..i * 8 + 8].try_into().unwrap());
        }
        guest.copy_from_slice(&memory.read_bytes(HOST + GUEST_AT as u64, guest.len()).unwrap());
    }
}

fn oracle(capacity: usize) -> Box<JitAttachment> {
    Box::new(JitAttachment::new(Arc::new(Mutex::new(Oracle { blocks: Vec::new(), epoch: 1, capacity }))))
}

fn guest(words: &[u32], attachment: Option<Box<JitAttachment>>) -> (Arm64Cpu, GuestMemory) {
    let mut bytes = vec![0u8; 0x4000];
    for (i, word) in words.iter().enumerate() {
        bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    for (i, byte) in bytes[0x1000..0x2000].iter_mut().enumerate() {
        *byte = (i * 37 + 11) as u8;
    }
    let mut memory = GuestMemory::from_bytes(CODE, bytes).unwrap();
    memory.set_jit(attachment);
    memory.map_protection(CODE, 0x1000, MemoryProtection { readable: true, writable: false, executable: true }).unwrap();
    memory.map_protection(DATA, 0x3000, MemoryProtection { readable: true, writable: true, executable: false }).unwrap();
    memory.enable_strict_protections();
    let mut cpu = Arm64Cpu { pc: CODE, ..Default::default() };
    cpu.x[0] = 200; // loop counter
    cpu.x[1] = DATA;
    cpu.x[2] = 3;
    cpu.sp = STACK_TOP - 0x100;
    (cpu, memory)
}

/// Runs `body` 200 times both ways and requires identical registers, flags and memory.
fn same_as_interpreter(body: &[u32]) -> u64 {
    let mut words = body.to_vec();
    words.push(0xF100_0400); // SUBS X0, X0, #1
    let back = (-(body.len() as i32 + 1)) as u32 & 0x7FFFF;
    words.push(0x5400_0001 | (back << 5)); // B.NE start
    words.push(0xD65F_03C0); // RET
    let run = |attachment| {
        let (mut cpu, mut memory) = guest(&words, attachment);
        cpu.x[30] = 0;
        let report = run_aarch64_with_trap_handler(&mut cpu, &mut memory, CODE, 100_000, |_, _, _| Ok(()));
        let data = memory.read_bytes(DATA, 0x3000).unwrap();
        (report.map(|r| r.instructions_executed), cpu, data)
    };
    let (slow_report, slow, slow_data) = run(None);
    let before = NATIVE_INSTRUCTIONS.load(Ordering::Relaxed);
    let (fast_report, fast, fast_data) = run(Some(oracle(1000)));
    assert_eq!(slow_report, fast_report, "{body:08x?}");
    assert_eq!(slow.x, fast.x, "{body:08x?}");
    assert_eq!((slow.sp, slow.pc, slow.flags), (fast.sp, fast.pc, fast.flags), "{body:08x?}");
    assert!(slow_data == fast_data, "memory differs for {body:08x?}");
    NATIVE_INSTRUCTIONS.load(Ordering::Relaxed) - before
}

#[test]
fn loads_and_stores_of_every_form_match_the_interpreter() {
    let programs: &[&[u32]] = &[
        &[0xF940_0423, 0x8B02_0063, 0xF900_0823],          // LDR/ADD/STR X, unsigned offset
        &[0xB940_0423, 0xB900_1023],                       // LDR/STR W
        &[0x3940_0423, 0x3900_1423, 0x7940_0424, 0x7900_2424], // bytes and halfwords
        &[0x3980_1423, 0x39C0_1424, 0x7980_1425, 0x79C0_1426, 0xB980_1427], // sign extension
        &[0xF840_8423, 0xF81F_8423],                       // LDR post-index, STR post-index
        &[0xF840_8C23, 0xF81F_8C23],                       // pre-index
        &[0xF85F_8023, 0xB800_5023],                       // LDUR / STUR
        &[0xF862_6823, 0xF822_7823],                       // register offset, LSL
        &[0xB862_4823, 0xB862_C824],                       // UXTW / SXTW
        &[0xA941_1023, 0xA902_1023],                       // LDP / STP offset
        &[0xA9BF_13E3, 0xA8C1_13E5],                       // STP pre / LDP post on SP
        &[0x2941_1023, 0x2902_1023, 0x6941_1023],          // LDP/STP W, LDPSW
        &[0x8B22_C023, 0xCB22_63E4, 0x93C2_1C25, 0xFA42_0804, 0x9A9F_17E6], // extended, EXTR, CCMP, CSET
    ];
    for body in programs {
        assert!(same_as_interpreter(body) > 0, "nothing ran translated for {body:08x?}");
    }
}

#[test]
fn faults_are_identical_and_leave_through_the_interpreter() {
    // Walk a pointer off the end of the data mapping inside a hot loop: LDR X3, [X1], #255.
    let words = [0xF84F_F423u32, 0x17FF_FFFF, 0xD65F_03C0];
    let run = |attachment| {
        let (mut cpu, mut memory) = guest(&words, attachment);
        let error = run_aarch64(&mut cpu, &mut memory, CODE, 100_000).unwrap_err();
        (error, cpu.pc, cpu.x, memory.take_fault().map(|f| f.split(" | last").next().unwrap().to_string()))
    };
    let slow = run(None);
    let fast = run(Some(oracle(1000)));
    assert_eq!(slow.0, fast.0);
    assert_eq!(slow.1, fast.1);
    assert_eq!(slow.2, fast.2);
}

#[test]
fn stores_into_code_are_refused_natively_and_a_full_arena_is_flushed() {
    let (mut cpu, mut memory) = guest(&[0xF900_0023, 0x17FF_FFFF], Some(oracle(1000)));
    cpu.x[1] = CODE; // STR X3, [code]
    assert!(run_aarch64(&mut cpu, &mut memory, CODE, 1000).is_err());
    assert_eq!(memory.read_u32(CODE).unwrap(), 0xF900_0023);

    // Three blocks with room for one: translations are dropped and rebuilt, results stay right.
    let words = [0x9100_0463u32, 0x1400_0001, 0x9100_0884, 0x1400_0001, 0xF100_0400, 0x54FF_FF61, 0xD65F_03C0];
    let (mut cpu, mut memory) = guest(&words, Some(oracle(1)));
    run_aarch64(&mut cpu, &mut memory, CODE, 100_000).unwrap();
    assert_eq!((cpu.x[3], cpu.x[4]), (200, 400));
}

#[test]
fn mapping_changes_drop_translations_and_budget_is_exact() {
    let words = [0x9100_0463u32, 0x17FF_FFFF];
    for attachment in [None, Some(oracle(1000))] {
        let (mut cpu, mut memory) = guest(&words, attachment);
        let report = run_aarch64(&mut cpu, &mut memory, CODE, 1001).unwrap();
        assert_eq!(report.instructions_executed, 1001);
        assert_eq!(cpu.x[3], 501);
    }
}

#[test]
fn benchmark_reports_the_interpreter_when_disabled() {
    if !is_enabled() {
        assert!(benchmark_line().contains("jit=disabled"));
    }
}

/// Random load/store words: whatever the outcome (success or fault), both engines must agree.
#[test]
fn fuzzed_loads_and_stores_match_the_interpreter() {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
    let (mut translated, mut cases) = (0u32, 0u32);
    for _ in 0..6000 {
        let r = next();
        let size = (r & 3) as u32;
        let opc = ((r >> 2) & 3) as u32;
        // Small registers so that rt/rn/rm collisions (and X31) are frequent.
        let pick = |v: u64| if v % 8 == 7 { 31 } else { (v % 8) as u32 };
        let (rt, rn, rm, rt2) = (pick(r >> 8), pick(r >> 16), pick(r >> 24), pick(r >> 32));
        let imm = (r >> 40) as u32;
        let word = match (r >> 5) % 5 {
            0 => 0x3900_0000 | (size << 30) | (opc << 22) | ((imm & 0x3F) << 10) | (rn << 5) | rt,
            1 => 0x3800_0000 | (size << 30) | (opc << 22) | ((imm & 0x1FF) << 12) | (((r >> 50) as u32 & 3) << 10) | (rn << 5) | rt,
            2 => 0x3820_0800 | (size << 30) | (opc << 22) | (rm << 16) | ((imm & 7) << 13) | (((r >> 50) as u32 & 1) << 12) | (rn << 5) | rt,
            _ => 0x2800_0000 | (size << 30) | (((r >> 50) as u32 % 3 + 1) << 23) | ((opc & 1) << 22) | ((imm & 0x7F) << 15) | (rt2 << 10) | (rn << 5) | rt,
        };
        let block = compile_arm64_block(CODE, &[word, 0xD65F_03C0]);
        if block.guest_instructions == 0 { continue; }
        // HOT_THRESHOLD + a few visits, then stop.
        let words = [word, 0xF100_0400 | (9 << 5) | 9, 0x54FF_FFC1, 0xD65F_03C0];
        let run = |attachment| {
            let (mut cpu, mut memory) = guest(&words, attachment);
            for i in 0..31 { cpu.x[i] = DATA + 0x1000 + (i as u64) * 24; }
            cpu.x[9] = 40;
            cpu.x[30] = 0;
            cpu.sp = DATA + 0x1800;
            // Register offsets stay small so most accesses are in range.
            if rm != 31 && rm != rn { cpu.x[rm as usize] = 16; }
            let report = run_aarch64(&mut cpu, &mut memory, CODE, 500);
            (report.map(|r| r.instructions_executed), cpu.x, cpu.sp, cpu.pc, memory.read_bytes(DATA, 0x3000).unwrap())
        };
        let slow = run(None);
        let fast = run(Some(oracle(1000)));
        // The interpreter may reject a form the translator also must not run.
        assert_eq!(slow.0, fast.0, "word {word:#010x}");
        assert_eq!(slow.1, fast.1, "registers, word {word:#010x}");
        assert_eq!((slow.2, slow.3), (fast.2, fast.3), "sp/pc, word {word:#010x}");
        assert!(slow.4 == fast.4, "memory, word {word:#010x}");
        cases += 1;
        if slow.0.is_ok() { translated += 1; }
    }
    assert!(translated > 1000, "too few successful cases: {translated}/{cases}");
}

/// Real executable memory on an arm64 Apple host (the macOS CI runner): the translated code runs
/// on the actual CPU and must agree with the interpreter.
#[cfg(all(target_arch = "aarch64", any(target_os = "macos", target_os = "ios")))]
#[test]
fn translated_code_runs_on_the_real_cpu() {
    let executor: SharedExecutor = Arc::new(Mutex::new(
        host::DeviceExecutor::new(false).expect("an unsigned test process may map executable memory"),
    ));
    let body: &[&[u32]] = &[
        &[0xF940_0423, 0x8B02_0063, 0xF900_0823],
        &[0xA941_1023, 0xA902_1023],
        &[0xF862_6823, 0xF822_7823],
        &[0x8B22_C023, 0xCB22_63E4, 0x93C2_1C25, 0xFA42_0804, 0x9A9F_17E6],
    ];
    for program in body {
        let mut words = program.to_vec();
        words.push(0xF100_0400);
        let back = (-(program.len() as i32 + 1)) as u32 & 0x7FFFF;
        words.push(0x5400_0001 | (back << 5));
        words.push(0xD65F_03C0);
        let run = |attachment| {
            let (mut cpu, mut memory) = guest(&words, attachment);
            cpu.x[30] = 0;
            run_aarch64_with_trap_handler(&mut cpu, &mut memory, CODE, 100_000, |_, _, _| Ok(())).unwrap();
            (cpu.x, cpu.sp, cpu.flags, memory.read_bytes(DATA, 0x3000).unwrap())
        };
        assert!(run(None) == run(Some(Box::new(JitAttachment::new(executor.clone())))), "{program:08x?}");
    }
}
