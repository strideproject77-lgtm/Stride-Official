//! Capability-gated host bridge and baseline Dalvik -> AArch64 JIT compiler.
//!
//! This module does not request private entitlements or bypass iOS policy.
//! The platform adapter is intentionally separate from the portable Rust runtime.
//! A platform adapter must prove authorization and implement the W^X transition.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitArchitecture {
    Arm64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitHostCapabilities {
    pub architecture: JitArchitecture,
    pub max_code_bytes: usize,
    pub supports_write_xor_execute: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeRegion(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitArtifact<'a> {
    pub architecture: JitArchitecture,
    pub bytes: &'a [u8],
    pub entry_offset: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstalledCode {
    pub region: CodeRegion,
    pub entry_offset: usize,
    pub code_len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitError {
    AuthorizationDenied,
    WriteExecuteTransitionUnavailable,
    UnsupportedArchitecture,
    EmptyArtifact,
    ArtifactTooLarge,
    InvalidEntryOffset,
    HostFailure,
}

/// Implemented only by a platform adapter backed by a documented, authorized
/// executable-memory path. Writes happen before the region is sealed executable.
pub trait AuthorizedJitHost {
    fn authorize(&mut self) -> Result<JitHostCapabilities, JitError>;
    fn allocate_writable(&mut self, size: usize) -> Result<CodeRegion, JitError>;
    fn write_writable(
        &mut self,
        region: CodeRegion,
        offset: usize,
        bytes: &[u8],
    ) -> Result<(), JitError>;
    fn seal_executable(&mut self, region: CodeRegion) -> Result<(), JitError>;
    fn synchronize_instruction_cache(&mut self, region: CodeRegion) -> Result<(), JitError>;
    fn release(&mut self, region: CodeRegion) -> Result<(), JitError>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct AuthorizedJitBackend;

impl AuthorizedJitBackend {
    /// Installs compiler-produced ARM64 code only after the host confirms
    /// authorization, a bounded allocation, and a write-to-execute transition.
    /// The host owns all platform memory operations and policy enforcement.
    pub fn install<H: AuthorizedJitHost>(
        &self,
        host: &mut H,
        artifact: JitArtifact<'_>,
    ) -> Result<InstalledCode, JitError> {
        if artifact.bytes.is_empty() {
            return Err(JitError::EmptyArtifact);
        }
        if artifact.entry_offset >= artifact.bytes.len() {
            return Err(JitError::InvalidEntryOffset);
        }
        if artifact.architecture != JitArchitecture::Arm64 {
            return Err(JitError::UnsupportedArchitecture);
        }

        let caps = host.authorize()?;
        if caps.architecture != artifact.architecture {
            return Err(JitError::UnsupportedArchitecture);
        }
        if !caps.supports_write_xor_execute {
            return Err(JitError::WriteExecuteTransitionUnavailable);
        }
        if artifact.bytes.len() > caps.max_code_bytes {
            return Err(JitError::ArtifactTooLarge);
        }

        let region = host.allocate_writable(artifact.bytes.len())?;
        let install_result = (|| {
            host.write_writable(region, 0, artifact.bytes)?;
            host.seal_executable(region)?;
            host.synchronize_instruction_cache(region)?;
            Ok(InstalledCode {
                region,
                entry_offset: artifact.entry_offset,
                code_len: artifact.bytes.len(),
            })
        })();

        if install_result.is_err() {
            let _ = host.release(region);
        }
        install_result
    }

    pub fn release<H: AuthorizedJitHost>(
        &self,
        host: &mut H,
        installed: InstalledCode,
    ) -> Result<(), JitError> {
        host.release(installed.region)
    }
}

/// Result of compiling an integer/control-flow DEX method to AArch64.
///
/// The bytes are compiler output only. They are not executable until an
/// authorized platform host installs them through AuthorizedJitBackend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledDexMethod {
    pub architecture: JitArchitecture,
    pub code: Vec<u8>,
    pub entry_offset: usize,
    pub dex_instructions: usize,
}

impl CompiledDexMethod {
    pub fn artifact(&self) -> JitArtifact<'_> {
        JitArtifact {
            architecture: self.architecture,
            bytes: &self.code,
            entry_offset: self.entry_offset,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JitCompileError {
    EmptyMethod,
    InvalidRegisterCount(usize),
    TruncatedInstruction { pc: usize },
    InvalidRegister { pc: usize, register: usize },
    InvalidBranchTarget { pc: usize, target: isize },
    UnsupportedOpcode { pc: usize, opcode: u8 },
    MissingReturn,
}

fn emit_word(code: &mut Vec<u8>, instruction: u32) {
    code.extend_from_slice(&instruction.to_le_bytes());
}

fn emit_mov_imm32(code: &mut Vec<u8>, register: u8, value: i32) {
    let bits = value as u32;
    emit_word(code, 0x5280_0000 | ((bits & 0xffff) << 5) | register as u32);
    if bits >> 16 != 0 {
        emit_word(code, 0x72a0_0000 | (((bits >> 16) & 0xffff) << 5) | register as u32);
    }
}

fn emit_mov_register(code: &mut Vec<u8>, destination: u8, source: u8) {
    // ORR Wd, WZR, Wm (the AArch64 MOV register alias).
    emit_word(code, 0x2a00_03e0 | ((source as u32) << 16) | destination as u32);
}

fn emit_binop_reg(code: &mut Vec<u8>, opcode: u8, dst: u8, lhs: u8, rhs: u8) {
    let (d, l, r) = (dst as u32, lhs as u32, rhs as u32);
    let insn = match opcode {
        0x90 | 0xb0 => 0x0b00_0000 | (r << 16) | (l << 5) | d, // ADD Wd, Wn, Wm
        0x91 | 0xb1 => 0x4b00_0000 | (r << 16) | (l << 5) | d, // SUB Wd, Wn, Wm
        0x92 | 0xb2 => 0x1b00_7c00 | (r << 16) | (l << 5) | d, // MUL Wd, Wn, Wm
        0x95 | 0xb5 => 0x0a00_0000 | (r << 16) | (l << 5) | d, // AND Wd, Wn, Wm
        0x96 | 0xb6 => 0x2a00_0000 | (r << 16) | (l << 5) | d, // OR  Wd, Wn, Wm
        0x97 | 0xb7 => 0x4a00_0000 | (r << 16) | (l << 5) | d, // EOR Wd, Wn, Wm
        0x98 | 0xb8 => 0x1ac0_2000 | (r << 16) | (l << 5) | d, // LSLV Wd, Wn, Wm
        0x99 | 0xb9 => 0x1ac0_2800 | (r << 16) | (l << 5) | d, // ASRV Wd, Wn, Wm
        _ =>           0x1ac0_2400 | (r << 16) | (l << 5) | d, // LSRV Wd, Wn, Wm
    };
    emit_word(code, insn);
}

#[derive(Debug, Clone, Copy)]
enum BranchFixup {
    Uncond { code_byte_off: usize, target_pc: usize },
    Cond { code_byte_off: usize, target_pc: usize, cond: u32 },
}

/// Compile a baseline integer/control-flow DEX method into an AArch64 leaf function.
///
/// ABI: `int32_t entry(const uint32_t *dex_registers)` (`X0 = dex_registers`).
/// Maps DEX `v0..v15` directly onto `W0..W15`, keeping `X16` as the register-file
/// pointer and `X17` as scratch. Supports:
/// - `nop`, `move`, `move/from16`
/// - `const/4`, `const/16`, `const`
/// - `neg-int`, `not-int`
/// - `add/sub/mul/and/or/xor/shl/shr/ushr-int` (23x & 2addr)
/// - `add/rsub/mul/and/or/xor/shl/shr/ushr-int/lit8`
/// - `goto`, `goto/16`, `if-eq/ne/lt/ge/gt/le`, `if-eqz/nez/ltz/gez/gtz/lez`
/// - `return`, `return-void`
///
/// Calls, objects, arrays, and exception edges intentionally return
/// `JitCompileError::UnsupportedOpcode` so execution falls back cleanly to `ArtVm`.
pub fn compile_dex_method(
    code_units: &[u16],
    registers_size: usize,
) -> Result<CompiledDexMethod, JitCompileError> {
    if code_units.is_empty() {
        return Err(JitCompileError::EmptyMethod);
    }
    if registers_size == 0 || registers_size > 16 {
        return Err(JitCompileError::InvalidRegisterCount(registers_size));
    }

    let mut code = Vec::new();
    // Preserve the incoming register-file pointer in X16 before loading W0.
    emit_word(&mut code, 0xaa00_03f0);
    for register in 0..registers_size {
        let byte_offset = register * 4;
        emit_word(
            &mut code,
            0xb940_0000
                | (((byte_offset / 4) as u32) << 10)
                | (16 << 5)
                | register as u32,
        );
    }

    let mut pc_to_code_offset: Vec<Option<usize>> = vec![None; code_units.len() + 1];
    let mut fixups: Vec<BranchFixup> = Vec::new();

    let mut pc = 0usize;
    let mut instruction_count = 0usize;
    let mut returned = false;
    while pc < code_units.len() {
        pc_to_code_offset[pc] = Some(code.len());
        let first = code_units[pc];
        let opcode = (first & 0xff) as u8;
        let a8 = (first >> 8) as u8;
        let a4 = a8 & 0x0f;
        let b4 = a8 >> 4;
        let mut width = 1usize;

        let check_register = |register: usize| {
            if register >= registers_size || register >= 16 {
                Err(JitCompileError::InvalidRegister { pc, register })
            } else {
                Ok(register as u8)
            }
        };

        let check_target = |delta: isize| -> Result<usize, JitCompileError> {
            let target = pc as isize + delta;
            if target < 0 || (target as usize) >= code_units.len() {
                Err(JitCompileError::InvalidBranchTarget { pc, target })
            } else {
                Ok(target as usize)
            }
        };

        match opcode {
            0x00 => { // nop
                emit_word(&mut code, 0xd503_201f);
            }
            0x01 => { // move vA, vB
                let dst = check_register(a4 as usize)?;
                let src = check_register(b4 as usize)?;
                if dst != src { emit_mov_register(&mut code, dst, src); }
            }
            0x02 => { // move/from16 vAA, vBBBB
                if pc + 1 >= code_units.len() { return Err(JitCompileError::TruncatedInstruction { pc }); }
                width = 2;
                let dst = check_register(a8 as usize)?;
                let src = check_register(code_units[pc + 1] as usize)?;
                if dst != src { emit_mov_register(&mut code, dst, src); }
            }
            0x12 => { // const/4 vA, #+B
                let register = check_register(a4 as usize)?;
                let literal = ((first >> 12) & 0x0f) as i8;
                let literal = if literal & 0x08 != 0 { literal - 16 } else { literal };
                emit_mov_imm32(&mut code, register, literal as i32);
            }
            0x13 => { // const/16 vAA, #+BBBB
                if pc + 1 >= code_units.len() { return Err(JitCompileError::TruncatedInstruction { pc }); }
                width = 2;
                let register = check_register(a8 as usize)?;
                emit_mov_imm32(&mut code, register, code_units[pc + 1] as i16 as i32);
            }
            0x14 => { // const vAA, #+BBBBBBBB
                if pc + 2 >= code_units.len() { return Err(JitCompileError::TruncatedInstruction { pc }); }
                width = 3;
                let register = check_register(a8 as usize)?;
                let value = (code_units[pc + 1] as u32) | ((code_units[pc + 2] as u32) << 16);
                emit_mov_imm32(&mut code, register, value as i32);
            }
            0x7b => { // neg-int vA, vB
                let dst = check_register(a4 as usize)?;
                let src = check_register(b4 as usize)?;
                emit_word(&mut code, 0x4b00_03e0 | ((src as u32) << 16) | dst as u32); // SUB Wd, WZR, Wm
            }
            0x7c => { // not-int vA, vB
                let dst = check_register(a4 as usize)?;
                let src = check_register(b4 as usize)?;
                emit_word(&mut code, 0x2a20_03e0 | ((src as u32) << 16) | dst as u32); // ORN Wd, WZR, Wm
            }
            0x90 | 0x91 | 0x92 | 0x95 | 0x96 | 0x97 | 0x98 | 0x99 | 0x9a => { // 23x
                if pc + 1 >= code_units.len() { return Err(JitCompileError::TruncatedInstruction { pc }); }
                width = 2;
                let dst = check_register(a8 as usize)?;
                let sources = code_units[pc + 1];
                let lhs = check_register((sources & 0xff) as usize)?;
                let rhs = check_register((sources >> 8) as usize)?;
                emit_binop_reg(&mut code, opcode, dst, lhs, rhs);
            }
            0xb0 | 0xb1 | 0xb2 | 0xb5 | 0xb6 | 0xb7 | 0xb8 | 0xb9 | 0xba => { // 2addr
                let dst = check_register(a4 as usize)?;
                let rhs = check_register(b4 as usize)?;
                emit_binop_reg(&mut code, opcode, dst, dst, rhs);
            }
            0xd8 | 0xd9 | 0xda | 0xdd | 0xde | 0xdf | 0xe0 | 0xe1 | 0xe2 => { // lit8
                if pc + 1 >= code_units.len() { return Err(JitCompileError::TruncatedInstruction { pc }); }
                width = 2;
                let dst = check_register(a8 as usize)?;
                let extra = code_units[pc + 1];
                let src = check_register((extra & 0xff) as usize)?;
                let imm = (extra >> 8) as u8 as i8 as i32;
                emit_mov_imm32(&mut code, 17, imm);
                match opcode {
                    0xd8 => emit_binop_reg(&mut code, 0x90, dst, src, 17), // add
                    0xd9 => emit_binop_reg(&mut code, 0x91, dst, 17, src), // rsub (imm - src)
                    0xda => emit_binop_reg(&mut code, 0x92, dst, src, 17), // mul
                    0xdd => emit_binop_reg(&mut code, 0x95, dst, src, 17), // and
                    0xde => emit_binop_reg(&mut code, 0x96, dst, src, 17), // or
                    0xdf => emit_binop_reg(&mut code, 0x97, dst, src, 17), // xor
                    0xe0 => emit_binop_reg(&mut code, 0x98, dst, src, 17), // shl
                    0xe1 => emit_binop_reg(&mut code, 0x99, dst, src, 17), // shr
                    _ =>    emit_binop_reg(&mut code, 0x9a, dst, src, 17), // ushr
                }
            }
            0x28 => { // goto +AA
                let target_pc = check_target(a8 as i8 as isize)?;
                let off = code.len();
                emit_word(&mut code, 0x1400_0000);
                fixups.push(BranchFixup::Uncond { code_byte_off: off, target_pc });
            }
            0x29 => { // goto/16 +AAAA
                if pc + 1 >= code_units.len() { return Err(JitCompileError::TruncatedInstruction { pc }); }
                width = 2;
                let target_pc = check_target(code_units[pc + 1] as i16 as isize)?;
                let off = code.len();
                emit_word(&mut code, 0x1400_0000);
                fixups.push(BranchFixup::Uncond { code_byte_off: off, target_pc });
            }
            0x32..=0x37 => { // if-eq, if-ne, if-lt, if-ge, if-gt, if-le
                if pc + 1 >= code_units.len() { return Err(JitCompileError::TruncatedInstruction { pc }); }
                width = 2;
                let va = check_register(a4 as usize)?;
                let vb = check_register(b4 as usize)?;
                let target_pc = check_target(code_units[pc + 1] as i16 as isize)?;
                // SUBS WZR, Wa, Wb
                emit_word(&mut code, 0x6b00_001f | ((vb as u32) << 16) | ((va as u32) << 5));
                let cond = match opcode {
                    0x32 => 0x0, // EQ
                    0x33 => 0x1, // NE
                    0x34 => 0xB, // LT (signed)
                    0x35 => 0xA, // GE (signed)
                    0x36 => 0xC, // GT (signed)
                    _ => 0xD,    // LE (signed)
                };
                let off = code.len();
                emit_word(&mut code, 0x5400_0000 | cond);
                fixups.push(BranchFixup::Cond { code_byte_off: off, target_pc, cond });
            }
            0x38..=0x3d => { // if-eqz, if-nez, if-ltz, if-gez, if-gtz, if-lez
                if pc + 1 >= code_units.len() { return Err(JitCompileError::TruncatedInstruction { pc }); }
                width = 2;
                let va = check_register(a8 as usize)?;
                let target_pc = check_target(code_units[pc + 1] as i16 as isize)?;
                // SUBS WZR, Wa, #0
                emit_word(&mut code, 0x7100_001f | ((va as u32) << 5));
                let cond = match opcode {
                    0x38 => 0x0, // EQ
                    0x39 => 0x1, // NE
                    0x3a => 0xB, // LT
                    0x3b => 0xA, // GE
                    0x3c => 0xC, // GT
                    _ => 0xD,    // LE
                };
                let off = code.len();
                emit_word(&mut code, 0x5400_0000 | cond);
                fixups.push(BranchFixup::Cond { code_byte_off: off, target_pc, cond });
            }
            0x0f => { // return vAA
                let register = check_register(a8 as usize)?;
                if register != 0 {
                    emit_mov_register(&mut code, 0, register);
                }
                emit_word(&mut code, 0xd65f_03c0); // RET
                returned = true;
            }
            0x0e => { // return-void
                emit_mov_imm32(&mut code, 0, 0);
                emit_word(&mut code, 0xd65f_03c0);
                returned = true;
            }
            _ => return Err(JitCompileError::UnsupportedOpcode { pc, opcode }),
        }
        pc += width;
        instruction_count += 1;
    }

    if !returned {
        return Err(JitCompileError::MissingReturn);
    }

    // Resolve all branch fixups.
    for fixup in fixups {
        match fixup {
            BranchFixup::Uncond { code_byte_off, target_pc } => {
                let Some(target_off) = pc_to_code_offset.get(target_pc).and_then(|o| *o) else {
                    return Err(JitCompileError::InvalidBranchTarget { pc: target_pc, target: target_pc as isize });
                };
                let delta_words = (target_off as isize - code_byte_off as isize) / 4;
                let insn = 0x1400_0000 | ((delta_words as u32) & 0x03ff_ffff);
                code[code_byte_off..code_byte_off + 4].copy_from_slice(&insn.to_le_bytes());
            }
            BranchFixup::Cond { code_byte_off, target_pc, cond } => {
                let Some(target_off) = pc_to_code_offset.get(target_pc).and_then(|o| *o) else {
                    return Err(JitCompileError::InvalidBranchTarget { pc: target_pc, target: target_pc as isize });
                };
                let delta_words = (target_off as isize - code_byte_off as isize) / 4;
                let insn = 0x5400_0000 | (((delta_words as u32) & 0x7ffff) << 5) | cond;
                code[code_byte_off..code_byte_off + 4].copy_from_slice(&insn.to_le_bytes());
            }
        }
    }

    Ok(CompiledDexMethod {
        architecture: JitArchitecture::Arm64,
        code,
        entry_offset: 0,
        dex_instructions: instruction_count,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledDexMethod {
    pub code: InstalledCode,
    pub dex_instructions: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JitPipelineError {
    Compile(JitCompileError),
    Install(JitError),
}

impl AuthorizedJitBackend {
    /// Compiles a supported DEX method and installs it through the authorized
    /// platform host. This deliberately does not expose an entry point until
    /// the host has completed its W^X seal and instruction-cache synchronization.
    pub fn compile_and_install<H: AuthorizedJitHost>(
        &self,
        host: &mut H,
        code_units: &[u16],
        registers_size: usize,
    ) -> Result<InstalledDexMethod, JitPipelineError> {
        let compiled = compile_dex_method(code_units, registers_size)
            .map_err(JitPipelineError::Compile)?;
        let dex_instructions = compiled.dex_instructions;
        let code = self.install(host, compiled.artifact())
            .map_err(JitPipelineError::Install)?;
        Ok(InstalledDexMethod { code, dex_instructions })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm64_guest::{run_aarch64, Arm64Cpu, GuestMemory};

    fn exec_dex_jit(code_units: &[u16], registers_size: usize, init_regs: &[i32]) -> i32 {
        let method = compile_dex_method(code_units, registers_size).unwrap();
        let code_base = 0x10_0000u64;
        let regs_base = 0x11_0000u64;
        let mut bytes = vec![0u8; 0x2_0000];
        bytes[..method.code.len()].copy_from_slice(&method.code);
        for (i, &val) in init_regs.iter().enumerate() {
            let off = (regs_base - code_base) as usize + i * 4;
            bytes[off..off + 4].copy_from_slice(&(val as u32).to_le_bytes());
        }
        let mut mem = GuestMemory::from_bytes(code_base, bytes).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.pc = code_base;
        cpu.x[0] = regs_base;
        cpu.x[30] = 0;
        run_aarch64(&mut cpu, &mut mem, code_base, 100_000).unwrap();
        cpu.x[0] as u32 as i32
    }

    #[test]
    fn compiles_straight_line_dex_integer_add_to_arm64() {
        // const/4 v1, 3; const/4 v2, 4; add-int v0, v1, v2; return v0
        let method = compile_dex_method(&[0x3112, 0x4212, 0x0090, 0x0201, 0x000f], 3).unwrap();
        assert_eq!(method.architecture, JitArchitecture::Arm64);
        assert_eq!(method.entry_offset, 0);
        assert_eq!(method.dex_instructions, 4);
        assert_eq!(method.code.len() % 4, 0);
        assert_eq!(&method.code[method.code.len() - 4..], &[0xc0, 0x03, 0x5f, 0xd6]);
        assert_eq!(exec_dex_jit(&[0x3112, 0x4212, 0x0090, 0x0201, 0x000f], 3, &[0, 0, 0]), 7);
    }

    #[test]
    fn compiles_looping_sum_with_branches_and_lit8() {
        // v0 = sum = 0; v1 = i (input);
        // loop (pc=1):
        //   if-eqz v1, +6 (exit at pc=7)
        //   add-int/2addr v0, v1
        //   add-int/lit8 v1, v1, -1
        //   goto -5 (back to pc=1)
        // exit (pc=7):
        //   return v0
        let code: [u16; 8] = [
            0x0012, // 0: const/4 v0, 0
            0x0138, 0x0006, // 1..2: if-eqz v1, +6 -> pc=7
            0x10b0, // 3: add-int/2addr v0, v1
            0x01d8, 0xff01, // 4..5: add-int/lit8 v1, v1, -1
            0xfb28, // 6: goto -5 -> pc=1
            0x000f, // 7: return v0
        ];
        assert_eq!(exec_dex_jit(&code, 2, &[0, 10]), 55);
        assert_eq!(exec_dex_jit(&code, 2, &[0, 0]), 0);
        assert_eq!(exec_dex_jit(&code, 2, &[0, 100]), 5050);
    }

    #[test]
    fn compiler_sign_extends_negative_const4_values() {
        let method = compile_dex_method(&[0xf112, 0x010f], 2).unwrap();
        let words = method.code.chunks_exact(4)
            .map(|bytes| u32::from_le_bytes(bytes.try_into().unwrap()))
            .collect::<Vec<_>>();
        assert_eq!(words[3], 0x529f_ffe1); // MOVZ W1, #0xffff
        assert_eq!(words[4], 0x72bf_ffe1); // MOVK W1, #0xffff, LSL #16
        assert_eq!(*words.last().unwrap(), 0xd65f_03c0); // RET
        assert_eq!(exec_dex_jit(&[0xf112, 0x010f], 2, &[0, 0]), -1);
    }

    #[test]
    fn compiler_rejects_unimplemented_invoke_opcode() {
        assert_eq!(
            compile_dex_method(&[0x006e], 1), // invoke-virtual
            Err(JitCompileError::UnsupportedOpcode { pc: 0, opcode: 0x6e })
        );
    }

    #[test]
    fn compiler_rejects_truncated_const_and_invalid_registers() {
        assert_eq!(
            compile_dex_method(&[0x0013], 1),
            Err(JitCompileError::TruncatedInstruction { pc: 0 })
        );
        assert_eq!(
            compile_dex_method(&[0x1112, 0x000f], 1),
            Err(JitCompileError::InvalidRegister { pc: 0, register: 1 })
        );
    }

    #[derive(Default)]
    struct MockHost {
        authorized: bool,
        fail_seal: bool,
        released: bool,
        wrote: bool,
        sealed: bool,
        cache_synced: bool,
    }

    impl AuthorizedJitHost for MockHost {
        fn authorize(&mut self) -> Result<JitHostCapabilities, JitError> {
            if !self.authorized { return Err(JitError::AuthorizationDenied); }
            Ok(JitHostCapabilities {
                architecture: JitArchitecture::Arm64,
                max_code_bytes: 4096,
                supports_write_xor_execute: true,
            })
        }
        fn allocate_writable(&mut self, _size: usize) -> Result<CodeRegion, JitError> { Ok(CodeRegion(7)) }
        fn write_writable(&mut self, _region: CodeRegion, _offset: usize, _bytes: &[u8]) -> Result<(), JitError> {
            self.wrote = true; Ok(())
        }
        fn seal_executable(&mut self, _region: CodeRegion) -> Result<(), JitError> {
            if self.fail_seal { return Err(JitError::HostFailure); }
            self.sealed = true; Ok(())
        }
        fn synchronize_instruction_cache(&mut self, _region: CodeRegion) -> Result<(), JitError> {
            self.cache_synced = true; Ok(())
        }
        fn release(&mut self, _region: CodeRegion) -> Result<(), JitError> {
            self.released = true; Ok(())
        }
    }

    #[test]
    fn refuses_to_install_without_platform_authorization() {
        let mut host = MockHost::default();
        let result = AuthorizedJitBackend.install(&mut host, JitArtifact {
            architecture: JitArchitecture::Arm64, bytes: &[1, 2, 3, 4], entry_offset: 0,
        });
        assert_eq!(result, Err(JitError::AuthorizationDenied));
        assert!(!host.wrote);
    }

    #[test]
    fn installs_only_after_write_seal_and_cache_sync() {
        let mut host = MockHost { authorized: true, ..MockHost::default() };
        let installed = AuthorizedJitBackend.install(&mut host, JitArtifact {
            architecture: JitArchitecture::Arm64, bytes: &[1, 2, 3, 4], entry_offset: 0,
        }).unwrap();
        assert_eq!(installed.region, CodeRegion(7));
        assert!(host.wrote && host.sealed && host.cache_synced);
    }

    #[test]
    fn releases_region_when_executable_seal_fails() {
        let mut host = MockHost { authorized: true, fail_seal: true, ..MockHost::default() };
        let result = AuthorizedJitBackend.install(&mut host, JitArtifact {
            architecture: JitArchitecture::Arm64, bytes: &[1, 2, 3, 4], entry_offset: 0,
        });
        assert_eq!(result, Err(JitError::HostFailure));
        assert!(host.released);
    }

    #[test]
    fn compiles_and_installs_dex_method_through_authorized_host() {
        let mut host = MockHost { authorized: true, ..MockHost::default() };
        let installed = AuthorizedJitBackend
            .compile_and_install(&mut host, &[0x3112, 0x4212, 0x0090, 0x0201, 0x000f], 3)
            .unwrap();
        assert_eq!(installed.code.region, CodeRegion(7));
        assert_eq!(installed.dex_instructions, 4);
        assert!(host.wrote && host.sealed && host.cache_synced);
    }

    #[test]
    fn rejects_invalid_artifacts_before_requesting_authorization() {
        let mut host = MockHost::default();
        assert_eq!(AuthorizedJitBackend.install(&mut host, JitArtifact {
            architecture: JitArchitecture::Arm64, bytes: &[], entry_offset: 0,
        }), Err(JitError::EmptyArtifact));
        assert_eq!(AuthorizedJitBackend.install(&mut host, JitArtifact {
            architecture: JitArchitecture::Arm64, bytes: &[1, 2], entry_offset: 2,
        }), Err(JitError::InvalidEntryOffset));
    }
}
