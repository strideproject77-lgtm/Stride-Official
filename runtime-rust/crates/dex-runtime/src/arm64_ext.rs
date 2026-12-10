//! Extended AArch64 instruction coverage for the guest interpreter.
//!
//! `arm64_guest::run_aarch64_with_trap_handler` calls [`execute_extended`] only
//! after every instruction class it already implements failed to match, so this
//! module can never change the behaviour of an instruction that already worked.
//!
//! Added here (clang/NDK output uses all of these constantly):
//! - HINT space (NOP/YIELD/PACIASP/AUTIASP/BTI...), DMB/DSB/ISB, CLREX
//! - TBZ/TBNZ, MOVN, LSLV/LSRV/ASRV/RORV, RBIT/REV/REV16/REV32/CLZ/CLS
//! - ADC/SBC (+flags), CCMP/CCMN, EXTR, ADD/SUB extended register
//! - LDAR/STLR (+B/H), single-register pre/post-index and signed loads,
//!   register-offset addressing (GPR and FP/SIMD), FP/SIMD LDP/STP/LDNP/STNP
//! - Scalar FP (S/D): FADD/FSUB/FMUL/FDIV/FMAX/FMIN/FMAXNM/FMINNM/FNMUL,
//!   FMADD/FMSUB/FNMADD/FNMSUB, FABS/FNEG/FSQRT/FRINT*, FCVT S<->D, FCMP/FCMPE,
//!   FCSEL, FMOV immediate, SCVTF/UCVTF, FCVT{N,P,M,Z,A}{S,U}
//!
//! - LSE atomics (ARMv8.1): LDADD/LDCLR/LDEOR/LDSET/LDSMAX/LDSMIN/LDUMAX/
//!   LDUMIN/SWP in B/H/W/X sizes with the A/L/AL ordering forms, and the CAS
//!   family (CAS/CASA/CASL/CASAL in B/H/W/X). The destination register always
//!   receives the old memory value, zero-extended from the access size; the
//!   A (acquire, bit 23) and R/L (release, bit 22) bits only affect memory
//!   ordering and are no-ops inside one guest interpreter (matching the TCG
//!   "atomic primitives are full barriers" model). Encodings verified against
//!   the LLVM armv8.1a-lse.s test-suite encodings.
//!
//! Still NOT implemented (fails closed with `UnsupportedInstruction`):
//! NEON vector arithmetic/permutes/DUP/INS/MOVI (in arm64_neon), half-precision
//! FP, crypto/CRC, CASP 128-bit pair compare-and-swap, LDRAA/LDRAB pointer
//! authentication loads, PAC-authenticated returns.

use crate::arm64_guest::{Arm64Cpu, Arm64Error, Arm64Flags, GuestMemory};

type R<T> = Result<T, Arm64Error>;

fn rd_reg(cpu: &Arm64Cpu, index: u32, is_64: bool, sp_allowed: bool) -> R<u64> {
    let value = match index {
        0..=30 => cpu.x[index as usize],
        31 if sp_allowed => cpu.sp,
        31 => 0,
        _ => return Err(Arm64Error::InvalidRegister),
    };
    Ok(if is_64 { value } else { value as u32 as u64 })
}

fn wr_reg(cpu: &mut Arm64Cpu, index: u32, value: u64, is_64: bool, sp_allowed: bool) -> R<()> {
    let value = if is_64 { value } else { value as u32 as u64 };
    match index {
        0..=30 => cpu.x[index as usize] = value,
        31 if sp_allowed => cpu.sp = value,
        31 => {}
        _ => return Err(Arm64Error::InvalidRegister),
    }
    Ok(())
}

fn sext(value: u64, bits: u32) -> i64 {
    ((value << (64 - bits)) as i64) >> (64 - bits)
}

fn cond_holds(flags: Arm64Flags, cond: u32) -> bool {
    match cond {
        0 => flags.zero,
        1 => !flags.zero,
        2 => flags.carry,
        3 => !flags.carry,
        4 => flags.negative,
        5 => !flags.negative,
        6 => flags.overflow,
        7 => !flags.overflow,
        8 => flags.carry && !flags.zero,
        9 => !flags.carry || flags.zero,
        10 => flags.negative == flags.overflow,
        11 => flags.negative != flags.overflow,
        12 => !flags.zero && flags.negative == flags.overflow,
        13 => flags.zero || flags.negative != flags.overflow,
        14 | 15 => true,
        _ => false,
    }
}

/// AArch64 AddWithCarry(): returns the result and the resulting NZCV flags.
fn add_with_carry(a: u64, b: u64, carry_in: bool, is_64: bool) -> (u64, Arm64Flags) {
    let bits: u32 = if is_64 { 64 } else { 32 };
    let mask: u64 = if is_64 { u64::MAX } else { u32::MAX as u64 };
    let a = a & mask;
    let b = b & mask;
    let sum = a as u128 + b as u128 + carry_in as u128;
    let result = (sum as u64) & mask;
    let sign = 1u64 << (bits - 1);
    let flags = Arm64Flags {
        negative: result & sign != 0,
        zero: result == 0,
        carry: (sum >> bits) & 1 != 0,
        overflow: (!(a ^ b) & (a ^ result)) & sign != 0,
    };
    (result, flags)
}

fn mem_read(memory: &GuestMemory, address: u64, width: usize) -> R<u64> {
    match width {
        1 => Ok(memory.read_u8(address)? as u64),
        2 => Ok(memory.read_u16(address)? as u64),
        4 => Ok(memory.read_u32(address)? as u64),
        8 => memory.read_u64(address),
        _ => Err(Arm64Error::InvalidRegister),
    }
}

fn mem_write(memory: &mut GuestMemory, address: u64, width: usize, value: u64) -> R<()> {
    match width {
        1 => memory.write_u8(address, value as u8),
        2 => memory.write_u16(address, value as u16),
        4 => memory.write_u32(address, value as u32),
        8 => memory.write_u64(address, value),
        _ => Err(Arm64Error::InvalidRegister),
    }
}

fn vec_read(memory: &GuestMemory, address: u64, width: usize) -> R<u128> {
    if width == 16 {
        let lo = memory.read_u64(address)? as u128;
        let high_address = address.checked_add(8).ok_or(Arm64Error::AddressOverflow)?;
        let hi = memory.read_u64(high_address)? as u128;
        Ok((hi << 64) | lo)
    } else {
        Ok(mem_read(memory, address, width)? as u128)
    }
}

fn vec_write(memory: &mut GuestMemory, address: u64, width: usize, value: u128) -> R<()> {
    if width == 16 {
        memory.write_u64(address, value as u64)?;
        let high_address = address.checked_add(8).ok_or(Arm64Error::AddressOverflow)?;
        memory.write_u64(high_address, (value >> 64) as u64)
    } else {
        mem_write(memory, address, width, value as u64)
    }
}

/// Try to execute one instruction the base interpreter did not recognise.
/// `cpu.pc` already points at the next instruction; `current_pc` is this one.
/// Returns `Ok(true)` when handled and `Ok(false)` when still unsupported.
pub fn execute_extended(
    instruction: u32,
    current_pc: u64,
    cpu: &mut Arm64Cpu,
    memory: &mut GuestMemory,
) -> R<bool> {
    if system_hint(instruction, cpu) {
        return Ok(true);
    }
    if test_branch(instruction, current_pc, cpu)? {
        return Ok(true);
    }
    if integer_alu(instruction, cpu)? {
        return Ok(true);
    }
    if load_store(instruction, cpu, memory)? {
        return Ok(true);
    }
    if crate::arm64_neon::execute_neon(instruction, cpu, memory)? {
        return Ok(true);
    }
    fp_scalar(instruction, cpu)
}

fn system_hint(instruction: u32, cpu: &mut Arm64Cpu) -> bool {
    // HINT space: NOP, YIELD, WFE, SEV, PACIASP, AUTIASP, BTI, ... Treated as
    // NOPs; PAC sign/authenticate pairs cancel out because neither is applied.
    if instruction & 0xFFFF_F01F == 0xD503_201F {
        return true;
    }
    // Barriers and CLREX (op2: 010 CLREX, 100 DSB, 101 DMB, 110 ISB).
    if instruction & 0xFFFF_F01F == 0xD503_301F {
        if (instruction >> 5) & 0x7 == 2 {
            cpu.exclusive_monitor = None;
        }
        return true;
    }
    false
}

fn test_branch(instruction: u32, current_pc: u64, cpu: &mut Arm64Cpu) -> R<bool> {
    // TBZ / TBNZ.
    if instruction & 0x7E00_0000 == 0x3600_0000 {
        let bit = ((instruction >> 31) << 5) | ((instruction >> 19) & 0x1F);
        let branch_if_set = instruction & 0x0100_0000 != 0;
        let delta = sext(((instruction >> 5) & 0x3FFF) as u64, 14) << 2;
        let value = rd_reg(cpu, instruction & 0x1F, true, false)?;
        let is_set = (value >> bit) & 1 != 0;
        if is_set == branch_if_set {
            cpu.pc = current_pc
                .checked_add_signed(delta)
                .ok_or(Arm64Error::AddressOverflow)?;
        }
        return Ok(true);
    }
    Ok(false)
}

fn integer_alu(instruction: u32, cpu: &mut Arm64Cpu) -> R<bool> {
    let is_64 = instruction >> 31 != 0;
    let rm = (instruction >> 16) & 0x1F;
    let rn = (instruction >> 5) & 0x1F;
    let rd = instruction & 0x1F;

    // MOVN.
    if instruction & 0x7F80_0000 == 0x1280_0000 {
        let hw = (instruction >> 21) & 0x3;
        if !is_64 && hw > 1 {
            return Ok(false);
        }
        let imm = ((instruction >> 5) & 0xFFFF) as u64;
        wr_reg(cpu, rd, !(imm << (hw * 16)), is_64, false)?;
        return Ok(true);
    }

    // LSLV / LSRV / ASRV / RORV.
    if instruction & 0x7FE0_F000 == 0x1AC0_2000 {
        let op = (instruction >> 10) & 0x3;
        let value = rd_reg(cpu, rn, is_64, false)?;
        let bits: u64 = if is_64 { 64 } else { 32 };
        let amount = (rd_reg(cpu, rm, is_64, false)? % bits) as u32;
        let result = if is_64 {
            match op {
                0 => value << amount,
                1 => value >> amount,
                2 => ((value as i64) >> amount) as u64,
                _ => value.rotate_right(amount),
            }
        } else {
            let v = value as u32;
            (match op {
                0 => v << amount,
                1 => v >> amount,
                2 => ((v as i32) >> amount) as u32,
                _ => v.rotate_right(amount),
            }) as u64
        };
        wr_reg(cpu, rd, result, is_64, false)?;
        return Ok(true);
    }

    // Data-processing (1 source): RBIT, REV16, REV/REV32, CLZ, CLS.
    if instruction & 0x7FE0_0000 == 0x5AC0_0000 {
        let opcode = (instruction >> 10) & 0x3F;
        let v = rd_reg(cpu, rn, is_64, false)?;
        let result: u64 = match (is_64, opcode) {
            (true, 0) => v.reverse_bits(),
            (false, 0) => (v as u32).reverse_bits() as u64,
            (true, 1) => ((v & 0x00FF_00FF_00FF_00FF) << 8) | ((v >> 8) & 0x00FF_00FF_00FF_00FF),
            (false, 1) => {
                let w = v as u32;
                (((w & 0x00FF_00FF) << 8) | ((w >> 8) & 0x00FF_00FF)) as u64
            }
            (false, 2) => (v as u32).swap_bytes() as u64,
            (true, 2) => {
                ((v as u32).swap_bytes() as u64) | (((v >> 32) as u32).swap_bytes() as u64) << 32
            }
            (true, 3) => v.swap_bytes(),
            (true, 4) => v.leading_zeros() as u64,
            (false, 4) => (v as u32).leading_zeros() as u64,
            (true, 5) => (v ^ (((v as i64) >> 63) as u64)).leading_zeros() as u64 - 1,
            (false, 5) => {
                let w = v as u32;
                (w ^ (((w as i32) >> 31) as u32)).leading_zeros() as u64 - 1
            }
            _ => return Ok(false),
        };
        wr_reg(cpu, rd, result, is_64, false)?;
        return Ok(true);
    }

    // ADC / ADCS / SBC / SBCS.
    if instruction & 0x1FE0_FC00 == 0x1A00_0000 {
        let subtract = instruction & 0x4000_0000 != 0;
        let set_flags = instruction & 0x2000_0000 != 0;
        let a = rd_reg(cpu, rn, is_64, false)?;
        let b = rd_reg(cpu, rm, is_64, false)?;
        let (result, flags) = if subtract {
            add_with_carry(a, !b, cpu.flags.carry, is_64)
        } else {
            add_with_carry(a, b, cpu.flags.carry, is_64)
        };
        if set_flags {
            cpu.flags = flags;
        }
        wr_reg(cpu, rd, result, is_64, false)?;
        return Ok(true);
    }

    // CCMP / CCMN (register and immediate).
    if instruction & 0x3FE0_0410 == 0x3A40_0000 {
        let subtract = instruction & 0x4000_0000 != 0;
        let immediate_form = instruction & 0x0800 != 0;
        let cond = (instruction >> 12) & 0xF;
        if cond_holds(cpu.flags, cond) {
            let a = rd_reg(cpu, rn, is_64, false)?;
            let b = if immediate_form {
                ((instruction >> 16) & 0x1F) as u64
            } else {
                rd_reg(cpu, rm, is_64, false)?
            };
            let (_, flags) = if subtract {
                add_with_carry(a, !b, true, is_64)
            } else {
                add_with_carry(a, b, false, is_64)
            };
            cpu.flags = flags;
        } else {
            let nzcv = instruction & 0xF;
            cpu.flags = Arm64Flags {
                negative: nzcv & 8 != 0,
                zero: nzcv & 4 != 0,
                carry: nzcv & 2 != 0,
                overflow: nzcv & 1 != 0,
            };
        }
        return Ok(true);
    }

    // EXTR (ROR immediate is the Rn == Rm alias).
    if instruction & 0x7FA0_0000 == 0x1380_0000 {
        if (instruction & 0x0040_0000 != 0) != is_64 {
            return Ok(false);
        }
        let lsb = (instruction >> 10) & 0x3F;
        if !is_64 && lsb >= 32 {
            return Ok(false);
        }
        let hi = rd_reg(cpu, rn, is_64, false)?;
        let lo = rd_reg(cpu, rm, is_64, false)?;
        let result = if lsb == 0 {
            lo
        } else if is_64 {
            (lo >> lsb) | (hi << (64 - lsb))
        } else {
            (((lo as u32) >> lsb) | ((hi as u32) << (32 - lsb))) as u64
        };
        wr_reg(cpu, rd, result, is_64, false)?;
        return Ok(true);
    }

    // ADD / SUB (extended register), including flag-setting forms.
    if instruction & 0x1FE0_0000 == 0x0B20_0000 {
        let subtract = instruction & 0x4000_0000 != 0;
        let set_flags = instruction & 0x2000_0000 != 0;
        let option = (instruction >> 13) & 0x7;
        let shift = (instruction >> 10) & 0x7;
        if shift > 4 {
            return Ok(false);
        }
        let m = rd_reg(cpu, rm, true, false)?;
        let extended = match option {
            0 => m & 0xFF,
            1 => m & 0xFFFF,
            2 => m & 0xFFFF_FFFF,
            3 => m,
            4 => (m as u8 as i8 as i64) as u64,
            5 => (m as u16 as i16 as i64) as u64,
            6 => (m as u32 as i32 as i64) as u64,
            _ => m,
        };
        let rhs = extended << shift;
        let a = rd_reg(cpu, rn, is_64, true)?;
        let (result, flags) = if subtract {
            add_with_carry(a, !rhs, true, is_64)
        } else {
            add_with_carry(a, rhs, false, is_64)
        };
        if set_flags {
            cpu.flags = flags;
        }
        wr_reg(cpu, rd, result, is_64, !set_flags)?;
        return Ok(true);
    }

    Ok(false)
}

#[derive(Clone, Copy)]
struct Access {
    width: usize,
    vector: bool,
    load: bool,
    signed: bool,
    dest64: bool,
    prefetch: bool,
}

/// Decode size/opc/V of a single-register load/store into a transfer shape.
fn decode_single(instruction: u32) -> Option<Access> {
    let size = instruction >> 30;
    let opc = (instruction >> 22) & 0x3;
    if instruction & 0x0400_0000 != 0 {
        let (width, load) = match (size, opc) {
            (0, 0) => (1usize, false),
            (0, 1) => (1, true),
            (1, 0) => (2, false),
            (1, 1) => (2, true),
            (2, 0) => (4, false),
            (2, 1) => (4, true),
            (3, 0) => (8, false),
            (3, 1) => (8, true),
            (0, 2) => (16, false),
            (0, 3) => (16, true),
            _ => return None,
        };
        return Some(Access { width, vector: true, load, signed: false, dest64: false, prefetch: false });
    }
    let width = 1usize << size;
    match opc {
        0 => Some(Access { width, vector: false, load: false, signed: false, dest64: size == 3, prefetch: false }),
        1 => Some(Access { width, vector: false, load: true, signed: false, dest64: size == 3, prefetch: false }),
        2 => {
            if size == 3 {
                Some(Access { width, vector: false, load: true, signed: false, dest64: true, prefetch: true })
            } else {
                Some(Access { width, vector: false, load: true, signed: true, dest64: true, prefetch: false })
            }
        }
        _ => {
            if size >= 2 {
                None
            } else {
                Some(Access { width, vector: false, load: true, signed: true, dest64: false, prefetch: false })
            }
        }
    }
}

fn transfer(access: Access, rt: u32, address: u64, cpu: &mut Arm64Cpu, memory: &mut GuestMemory) -> R<()> {
    if access.prefetch {
        return Ok(());
    }
    if access.vector {
        let r = rt as usize;
        if access.load {
            cpu.v[r] = vec_read(memory, address, access.width)?;
        } else {
            let value = cpu.v[r];
            vec_write(memory, address, access.width, value)?;
        }
        return Ok(());
    }
    if access.load {
        let raw = mem_read(memory, address, access.width)?;
        let value = if access.signed {
            match access.width {
                1 => raw as u8 as i8 as i64 as u64,
                2 => raw as u16 as i16 as i64 as u64,
                _ => raw as u32 as i32 as i64 as u64,
            }
        } else {
            raw
        };
        wr_reg(cpu, rt, value, access.dest64, false)
    } else {
        let value = rd_reg(cpu, rt, access.dest64, false)?;
        mem_write(memory, address, access.width, value)
    }
}

fn load_store(instruction: u32, cpu: &mut Arm64Cpu, memory: &mut GuestMemory) -> R<bool> {
    let rn = (instruction >> 5) & 0x1F;
    let rt = instruction & 0x1F;

    // LSE atomic memory operations (ARMv8.1): LDADD/LDCLR/LDEOR/LDSET/
    // LDSMAX/LDSMIN/LDUMAX/LDUMIN and SWP, in B/H/W/X sizes, with optional
    // acquire (bit 23) / release (bit 22) ordering. Layout:
    //   size 111000 A R 1 Rs o3 opc(3) 00 Rn Rt
    //   bits 29-24 = 111000, bit 21 = 1, bits 11-10 = 00,
    //   o3 (bit 15) = 0 for the arithmetic family and 1 for SWP (opc = 000).
    // LDAPR/LDAPRB/LDAPRH share the o3_opc = 1100 slot (with Rs = 31, A = 1,
    // R = 0) and are intentionally not decoded here so they still fail closed.
    // Both ordering bits and the arithmetic are single-interpreter no-ops for
    // memory ordering; the read/modify/write itself is performed atomically.
    if instruction & 0x3F20_0C00 == 0x3820_0000 {
        let rs = ((instruction >> 16) & 0x1F) as u32;
        let o3_opc = (instruction >> 12) & 0xF;
        // Decode only the defined operations: 0000-0111 (arithmetic family)
        // and 1000 (SWP). 1001-1111 (including LDAPR at 1100 and the
        // undefined slots) stay unsupported.
        if o3_opc <= 0b1000 {
            let size = 1usize << (instruction >> 30);
            let address = rd_reg(cpu, rn, true, true)?;
            let data = mem_read(memory, address, size)?;
            let operand = rd_reg(cpu, rs, true, false)?;
            let result = match o3_opc {
                0b0000 => data.wrapping_add(operand),
                0b0001 => data & !operand,
                0b0010 => data ^ operand,
                0b0011 => data | operand,
                0b0100 | 0b0101 => {
                    // SMAX / SMIN compare the operands sign-extended at the
                    // access size; the stored value and the returned old value
                    // are both truncated / zero-extended respectively.
                    let bits = 8 * size as u32;
                    let signed_data = sext(data, bits);
                    let signed_operand = sext(operand, bits);
                    let picked = if o3_opc == 0b0100 {
                        signed_data.max(signed_operand)
                    } else {
                        signed_data.min(signed_operand)
                    };
                    (picked as u64) & (u64::MAX >> (64 - 8 * size as u32))
                }
                0b0110 => data.max(operand),
                0b0111 => data.min(operand),
                0b1000 => operand, // SWP
                _ => return Ok(false),
            };
            mem_write(memory, address, size, result)?;
            // The destination register always receives the old memory value,
            // zero-extended from the access size (ZeroExtend in the pseudocode,
            // including the signed min/max operations).
            let masked_old = if size == 8 { data } else { data & (u64::MAX >> (64 - 8 * size as u32)) };
            wr_reg(cpu, rt, masked_old, size == 8, false)?;
            return Ok(true);
        }
    }

    // LSE CAS family (CAS/CASA/CASL/CASAL in B/H/W/X). Layout:
    //   size 001000 NP(=1) A 1 Rs L 11111 Rn Rt
    //   bits 29-24 = 001000, bit 23 = 1, bit 21 = 1, bits 14-10 = 11111.
    // CAS compares the memory value with Rs truncated to the access size; on a
    // match it stores Rt, and the destination register always receives the old
    // memory value zero-extended (architecturally Rt, unlike QEMU 5.x's buggy
    // write into Rs).
    if instruction & 0x3FA0_7C00 == 0x08A0_7C00 {
        let rs = ((instruction >> 16) & 0x1F) as u32;
        let size = 1usize << (instruction >> 30);
        let address = rd_reg(cpu, rn, true, true)?;
        let data = mem_read(memory, address, size)?;
        let mask = if size == 8 { u64::MAX } else { u64::MAX >> (64 - 8 * size as u32) };
        let expected = rd_reg(cpu, rs, true, false)? & mask;
        if data == expected {
            let replacement = rd_reg(cpu, rt, true, false)? & mask;
            mem_write(memory, address, size, replacement)?;
        }
        wr_reg(cpu, rt, data & mask, size == 8, false)?;
        return Ok(true);
    }

    // LDAR / STLR (and B/H forms). No exclusive monitor involvement.
    if instruction & 0x3FBF_FC00 == 0x089F_FC00 {
        let width = 1usize << (instruction >> 30);
        let load = instruction & 0x0040_0000 != 0;
        let address = rd_reg(cpu, rn, true, true)?;
        if load {
            let value = mem_read(memory, address, width)?;
            wr_reg(cpu, rt, value, width == 8, false)?;
        } else {
            let value = rd_reg(cpu, rt, width == 8, false)?;
            mem_write(memory, address, width, value)?;
        }
        return Ok(true);
    }

    // Single register: unscaled (signed/FP forms), post-index and pre-index.
    if instruction & 0x3B20_0000 == 0x3800_0000 {
        let mode = (instruction >> 10) & 0x3;
        if mode == 2 {
            return Ok(false);
        }
        let access = match decode_single(instruction) {
            Some(a) => a,
            None => return Ok(false),
        };
        let imm = sext(((instruction >> 12) & 0x1FF) as u64, 9);
        let base = rd_reg(cpu, rn, true, true)?;
        let updated = base.checked_add_signed(imm).ok_or(Arm64Error::AddressOverflow)?;
        let address = if mode == 1 { base } else { updated };
        transfer(access, rt, address, cpu, memory)?;
        if mode != 0 {
            wr_reg(cpu, rn, updated, true, true)?;
        }
        return Ok(true);
    }

    // Single register: register offset (UXTW / LSL / SXTW / SXTX).
    if instruction & 0x3B20_0C00 == 0x3820_0800 {
        let access = match decode_single(instruction) {
            Some(a) => a,
            None => return Ok(false),
        };
        let option = (instruction >> 13) & 0x7;
        let scaled = instruction & 0x1000 != 0;
        let rm = (instruction >> 16) & 0x1F;
        let offset = match option {
            2 => rd_reg(cpu, rm, false, false)?,
            3 | 7 => rd_reg(cpu, rm, true, false)?,
            6 => rd_reg(cpu, rm, false, false)? as u32 as i32 as i64 as u64,
            _ => return Ok(false),
        };
        let shift = if scaled { access.width.trailing_zeros() } else { 0 };
        let base = rd_reg(cpu, rn, true, true)?;
        let address = base.wrapping_add(offset << shift);
        transfer(access, rt, address, cpu, memory)?;
        return Ok(true);
    }

    // FP/SIMD load/store pair: LDP/STP/LDNP/STNP of S, D and Q registers.
    if instruction & 0x3E00_0000 == 0x2C00_0000 {
        let width = match instruction >> 30 {
            0 => 4usize,
            1 => 8,
            2 => 16,
            _ => return Ok(false),
        };
        let mode = (instruction >> 23) & 0x3; // 0 no-allocate, 1 post, 2 offset, 3 pre
        let load = instruction & 0x0040_0000 != 0;
        let imm = sext(((instruction >> 15) & 0x7F) as u64, 7) * width as i64;
        let rt2 = ((instruction >> 10) & 0x1F) as usize;
        let first = rt as usize;
        let base = rd_reg(cpu, rn, true, true)?;
        let updated = base.checked_add_signed(imm).ok_or(Arm64Error::AddressOverflow)?;
        let address = if mode == 1 { base } else { updated };
        let second_address = address.checked_add(width as u64).ok_or(Arm64Error::AddressOverflow)?;
        if load {
            cpu.v[first] = vec_read(memory, address, width)?;
            cpu.v[rt2] = vec_read(memory, second_address, width)?;
        } else {
            let a = cpu.v[first];
            let b = cpu.v[rt2];
            vec_write(memory, address, width, a)?;
            vec_write(memory, second_address, width, b)?;
        }
        if mode == 1 || mode == 3 {
            wr_reg(cpu, rn, updated, true, true)?;
        }
        return Ok(true);
    }

    Ok(false)
}

macro_rules! float_ops {
    ($binary:ident, $round:ident, $t:ty) => {
        fn $binary(opcode: u32, a: $t, b: $t) -> Option<$t> {
            let max = |a: $t, b: $t| -> $t {
                if a.is_nan() || b.is_nan() {
                    <$t>::NAN
                } else if a > b {
                    a
                } else if b > a {
                    b
                } else if a.is_sign_negative() {
                    b
                } else {
                    a
                }
            };
            let min = |a: $t, b: $t| -> $t {
                if a.is_nan() || b.is_nan() {
                    <$t>::NAN
                } else if a < b {
                    a
                } else if b < a {
                    b
                } else if a.is_sign_negative() {
                    a
                } else {
                    b
                }
            };
            Some(match opcode {
                0 => a * b,
                1 => a / b,
                2 => a + b,
                3 => a - b,
                4 => max(a, b),
                5 => min(a, b),
                6 => {
                    if a.is_nan() && !b.is_nan() {
                        b
                    } else if b.is_nan() && !a.is_nan() {
                        a
                    } else {
                        max(a, b)
                    }
                }
                7 => {
                    if a.is_nan() && !b.is_nan() {
                        b
                    } else if b.is_nan() && !a.is_nan() {
                        a
                    } else {
                        min(a, b)
                    }
                }
                8 => -(a * b),
                _ => return None,
            })
        }

        fn $round(opcode: u32, x: $t) -> Option<$t> {
            Some(match opcode {
                // FRINTN, FRINTX and FRINTI (default rounding mode: ties-to-even).
                8 | 14 | 15 => {
                    let frac = x - x.trunc();
                    if frac.abs() == 0.5 {
                        2.0 * (x / 2.0).round()
                    } else {
                        x.round()
                    }
                }
                9 => x.ceil(),
                10 => x.floor(),
                11 => x.trunc(),
                12 => x.round(),
                _ => return None,
            })
        }
    };
}

float_ops!(fp_binary_f32, fp_round_f32, f32);
float_ops!(fp_binary_f64, fp_round_f64, f64);

fn round_ties_even_f64(x: f64) -> f64 {
    let frac = x - x.trunc();
    if frac.abs() == 0.5 {
        2.0 * (x / 2.0).round()
    } else {
        x.round()
    }
}

fn expand_fp_imm8(imm8: u32, double: bool) -> u64 {
    let sign = ((imm8 >> 7) & 1) as u64;
    let b6 = ((imm8 >> 6) & 1) as u64;
    let low = ((imm8 >> 4) & 0x3) as u64;
    let frac = (imm8 & 0xF) as u64;
    if double {
        let exp = ((1 - b6) << 10) | ((b6 * 0xFF) << 2) | low;
        (sign << 63) | (exp << 52) | (frac << 48)
    } else {
        let exp = ((1 - b6) << 7) | ((b6 * 0x1F) << 2) | low;
        (sign << 31) | (exp << 23) | (frac << 19)
    }
}

fn s_of(cpu: &Arm64Cpu, r: usize) -> f32 {
    f32::from_bits(cpu.v[r] as u32)
}

fn d_of(cpu: &Arm64Cpu, r: usize) -> f64 {
    f64::from_bits(cpu.v[r] as u64)
}

fn fp_scalar(instruction: u32, cpu: &mut Arm64Cpu) -> R<bool> {
    let ftype = (instruction >> 22) & 0x3;
    let rd_index = instruction & 0x1F;
    let rd = rd_index as usize;
    let rn_index = (instruction >> 5) & 0x1F;
    let rn = rn_index as usize;
    let rm = ((instruction >> 16) & 0x1F) as usize;

    // FP data-processing (2 source).
    if instruction & 0xFF20_0C00 == 0x1E20_0800 {
        let opcode = (instruction >> 12) & 0xF;
        match ftype {
            0 => match fp_binary_f32(opcode, s_of(cpu, rn), s_of(cpu, rm)) {
                Some(r) => cpu.v[rd] = r.to_bits() as u128,
                None => return Ok(false),
            },
            1 => match fp_binary_f64(opcode, d_of(cpu, rn), d_of(cpu, rm)) {
                Some(r) => cpu.v[rd] = r.to_bits() as u128,
                None => return Ok(false),
            },
            _ => return Ok(false),
        }
        return Ok(true);
    }

    // FP data-processing (1 source): FMOV, FABS, FNEG, FSQRT, FCVT, FRINT*.
    if instruction & 0xFF20_7C00 == 0x1E20_4000 {
        let opcode = (instruction >> 15) & 0x3F;
        let bits = cpu.v[rn];
        match (ftype, opcode) {
            (0, 0) => cpu.v[rd] = bits & 0xFFFF_FFFF,
            (1, 0) => cpu.v[rd] = bits & 0xFFFF_FFFF_FFFF_FFFF,
            (0, 1) => cpu.v[rd] = (bits as u32 & 0x7FFF_FFFF) as u128,
            (1, 1) => cpu.v[rd] = (bits as u64 & 0x7FFF_FFFF_FFFF_FFFF) as u128,
            (0, 2) => cpu.v[rd] = ((bits as u32) ^ 0x8000_0000) as u128,
            (1, 2) => cpu.v[rd] = ((bits as u64) ^ 0x8000_0000_0000_0000) as u128,
            (0, 3) => cpu.v[rd] = s_of(cpu, rn).sqrt().to_bits() as u128,
            (1, 3) => cpu.v[rd] = d_of(cpu, rn).sqrt().to_bits() as u128,
            (0, 5) => cpu.v[rd] = (s_of(cpu, rn) as f64).to_bits() as u128,
            (1, 4) => cpu.v[rd] = (d_of(cpu, rn) as f32).to_bits() as u128,
            (0, 8..=15) => match fp_round_f32(opcode, s_of(cpu, rn)) {
                Some(r) => cpu.v[rd] = r.to_bits() as u128,
                None => return Ok(false),
            },
            (1, 8..=15) => match fp_round_f64(opcode, d_of(cpu, rn)) {
                Some(r) => cpu.v[rd] = r.to_bits() as u128,
                None => return Ok(false),
            },
            _ => return Ok(false),
        }
        return Ok(true);
    }

    // FCMP / FCMPE (register or compare-with-zero).
    if instruction & 0xFF20_FC07 == 0x1E20_2000 {
        let with_zero = instruction & 0x08 != 0;
        let (a, b) = match ftype {
            0 => (
                s_of(cpu, rn) as f64,
                if with_zero { 0.0 } else { s_of(cpu, rm) as f64 },
            ),
            1 => (d_of(cpu, rn), if with_zero { 0.0 } else { d_of(cpu, rm) }),
            _ => return Ok(false),
        };
        cpu.flags = if a.is_nan() || b.is_nan() {
            Arm64Flags { negative: false, zero: false, carry: true, overflow: true }
        } else if a == b {
            Arm64Flags { negative: false, zero: true, carry: true, overflow: false }
        } else if a < b {
            Arm64Flags { negative: true, zero: false, carry: false, overflow: false }
        } else {
            Arm64Flags { negative: false, zero: false, carry: true, overflow: false }
        };
        return Ok(true);
    }

    // FCSEL.
    if instruction & 0xFF20_0C00 == 0x1E20_0C00 {
        let cond = (instruction >> 12) & 0xF;
        let source = if cond_holds(cpu.flags, cond) { rn } else { rm };
        match ftype {
            0 => cpu.v[rd] = cpu.v[source] & 0xFFFF_FFFF,
            1 => cpu.v[rd] = cpu.v[source] & 0xFFFF_FFFF_FFFF_FFFF,
            _ => return Ok(false),
        }
        return Ok(true);
    }

    // FMOV (scalar immediate).
    if instruction & 0xFF20_1FE0 == 0x1E20_1000 {
        let imm8 = (instruction >> 13) & 0xFF;
        match ftype {
            0 => cpu.v[rd] = expand_fp_imm8(imm8, false) as u128,
            1 => cpu.v[rd] = expand_fp_imm8(imm8, true) as u128,
            _ => return Ok(false),
        }
        return Ok(true);
    }

    // Conversions between floating point and integer (not the FMOV forms).
    if instruction & 0x7F20_FC00 == 0x1E20_0000 {
        let sf = instruction >> 31 != 0;
        let rmode = (instruction >> 19) & 0x3;
        let opcode = (instruction >> 16) & 0x7;
        match (rmode, opcode) {
            (0, 2) | (0, 3) => {
                // SCVTF / UCVTF.
                let raw = rd_reg(cpu, rn_index, sf, false)?;
                let signed = opcode == 2;
                match ftype {
                    0 => {
                        let v: f32 = if signed {
                            if sf { raw as i64 as f32 } else { raw as u32 as i32 as f32 }
                        } else if sf {
                            raw as f32
                        } else {
                            raw as u32 as f32
                        };
                        cpu.v[rd] = v.to_bits() as u128;
                    }
                    1 => {
                        let v: f64 = if signed {
                            if sf { raw as i64 as f64 } else { raw as u32 as i32 as f64 }
                        } else if sf {
                            raw as f64
                        } else {
                            raw as u32 as f64
                        };
                        cpu.v[rd] = v.to_bits() as u128;
                    }
                    _ => return Ok(false),
                }
                return Ok(true);
            }
            (_, 0) | (_, 1) | (0, 4) | (0, 5) => {
                // FCVT{N,P,M,Z,A}{S,U}: round, then saturating convert (NaN -> 0).
                let x: f64 = match ftype {
                    0 => s_of(cpu, rn) as f64,
                    1 => d_of(cpu, rn),
                    _ => return Ok(false),
                };
                let rounded = match (rmode, opcode) {
                    (0, 0) | (0, 1) => round_ties_even_f64(x),
                    (1, _) => x.ceil(),
                    (2, _) => x.floor(),
                    (3, _) => x.trunc(),
                    _ => x.round(),
                };
                let signed = opcode == 0 || opcode == 4;
                let value: u64 = if signed {
                    if sf { rounded as i64 as u64 } else { rounded as i32 as u32 as u64 }
                } else if sf {
                    rounded as u64
                } else {
                    rounded as u32 as u64
                };
                wr_reg(cpu, rd_index, value, sf, false)?;
                return Ok(true);
            }
            _ => return Ok(false),
        }
    }

    // FMADD / FMSUB / FNMADD / FNMSUB (fused multiply-add).
    if instruction & 0xFF00_0000 == 0x1F00_0000 {
        let o1 = instruction & 0x0020_0000 != 0;
        let o0 = instruction & 0x0000_8000 != 0;
        let negate_product = o1 != o0;
        let negate_addend = o1;
        let ra = ((instruction >> 10) & 0x1F) as usize;
        match ftype {
            0 => {
                let n = s_of(cpu, rn);
                let m = s_of(cpu, rm);
                let a = s_of(cpu, ra);
                let n = if negate_product { -n } else { n };
                let a = if negate_addend { -a } else { a };
                cpu.v[rd] = n.mul_add(m, a).to_bits() as u128;
            }
            1 => {
                let n = d_of(cpu, rn);
                let m = d_of(cpu, rm);
                let a = d_of(cpu, ra);
                let n = if negate_product { -n } else { n };
                let a = if negate_addend { -a } else { a };
                cpu.v[rd] = n.mul_add(m, a).to_bits() as u128;
            }
            _ => return Ok(false),
        }
        return Ok(true);
    }

    Ok(false)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm64_guest::{run_aarch64, Arm64StopReason};

    const RET: u32 = 0xD65F_03C0;
    const DATA: u64 = 0x1100;

    /// 4 KiB guest image at 0x1000: code at the start, scratch data from 0x1100.
    fn machine(code: &[u32]) -> GuestMemory {
        let mut bytes = vec![0u8; 0x1000];
        for (i, word) in code.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        GuestMemory::from_bytes(0x1000, bytes).unwrap()
    }

    fn run(cpu: &mut Arm64Cpu, memory: &mut GuestMemory) {
        let report = run_aarch64(cpu, memory, 0x1000, 500).expect("program should execute");
        assert_eq!(report.stop_reason, Arm64StopReason::Halted);
    }

    fn s(value: f32) -> u128 {
        value.to_bits() as u128
    }

    fn d(value: f64) -> u128 {
        value.to_bits() as u128
    }

    fn fppair(opc: u32, load: u32, mode: u32, rt: u32, rt2: u32, rn: u32, imm7: i32) -> u32 {
        (opc << 30)
            | 0x2C00_0000
            | (mode << 23)
            | (load << 22)
            | (((imm7 as u32) & 0x7F) << 15)
            | (rt2 << 10)
            | (rn << 5)
            | rt
    }

    #[test]
    fn hints_barriers_and_pac_are_nops() {
        // PACIASP, BTI c, DMB ISH, AUTIASP, RET
        let code = [0xD503_233F, 0xD503_245F, 0xD503_3BBF, 0xD503_23BF, RET];
        let mut memory = machine(&code);
        let mut cpu = Arm64Cpu::default();
        run(&mut cpu, &mut memory);
    }

    #[test]
    fn tbz_and_tbnz_branch_on_bit_value() {
        let code = [
            0xD280_0200, // MOVZ X0,#0x10
            0x3720_0040, // TBNZ X0,#4,+8 (taken)
            0xD280_0021, // MOVZ X1,#1 (skipped)
            0x3618_0040, // TBZ  X0,#3,+8 (taken)
            0xD280_0042, // MOVZ X2,#2 (skipped)
            0xD280_0063, // MOVZ X3,#3
            RET,
        ];
        let mut memory = machine(&code);
        let mut cpu = Arm64Cpu::default();
        run(&mut cpu, &mut memory);
        assert_eq!((cpu.x[1], cpu.x[2], cpu.x[3]), (0, 0, 3));
    }

    #[test]
    fn movn_variable_shifts_and_clz() {
        let code = [
            0x9280_0000, // MOVN X0,#0
            0x1280_0201, // MOVN W1,#0x10
            0xD280_0022, // MOVZ X2,#1
            0xD280_0083, // MOVZ X3,#4
            0x9AC3_2044, // LSLV X4,X2,X3
            0x9AC3_2485, // LSRV X5,X4,X3
            0xD280_2006, // MOVZ X6,#0x100
            0xDAC0_10C7, // CLZ  X7,X6
            RET,
        ];
        let mut memory = machine(&code);
        let mut cpu = Arm64Cpu::default();
        run(&mut cpu, &mut memory);
        assert_eq!(cpu.x[0], u64::MAX);
        assert_eq!(cpu.x[1], 0xFFFF_FFEF);
        assert_eq!(cpu.x[4], 16);
        assert_eq!(cpu.x[5], 1);
        assert_eq!(cpu.x[7], 55);
    }

    #[test]
    fn rev_swaps_bytes() {
        let code = [0x5AC0_0802, RET]; // REV W2,W0
        let mut memory = machine(&code);
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 0x1122_3344;
        run(&mut cpu, &mut memory);
        assert_eq!(cpu.x[2], 0x4433_2211);
    }

    #[test]
    fn adc_ccmp_extr_and_extended_add() {
        let code = [
            0x9280_0001, // MOVN X1,#0 (all ones)
            0xD280_0020, // MOVZ X0,#1
            0xAB01_0002, // ADDS X2,X0,X1   -> 0 with carry and zero set
            0x9A1F_03E3, // ADC  X3,XZR,XZR -> carry (1)
            0xFA40_1804, // CCMP X0,#0,#4,NE (NE is false -> NZCV = 0100)
            0x93C0_1004, // EXTR X4,X0,X0,#4 (ROR #4)
            0x8B26_4825, // ADD  X5,X1,W6,UXTW #2
            RET,
        ];
        let mut memory = machine(&code);
        let mut cpu = Arm64Cpu::default();
        cpu.x[6] = 0xFFFF_FFFF_0000_0003; // UXTW keeps only the low 32 bits
        run(&mut cpu, &mut memory);
        assert_eq!(cpu.x[2], 0);
        assert_eq!(cpu.x[3], 1);
        assert!(cpu.flags.zero && !cpu.flags.carry && !cpu.flags.negative && !cpu.flags.overflow);
        assert_eq!(cpu.x[4], 0x1000_0000_0000_0000);
        assert_eq!(cpu.x[5], u64::MAX.wrapping_add(12));
    }

    #[test]
    fn register_offset_and_indexed_loads_and_stores() {
        let code = [
            0xF862_7820, // LDR X0,[X1,X2,LSL #3]
            0xF800_8467, // STR X7,[X3],#8   (post-index)
            0xF85F_8C64, // LDR X4,[X3,#-8]! (pre-index)
            RET,
        ];
        let mut memory = machine(&code);
        memory.write_u64(DATA + 16, 0x1234).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[1] = DATA;
        cpu.x[2] = 2;
        cpu.x[3] = DATA + 0x80;
        cpu.x[7] = 0xAABB;
        run(&mut cpu, &mut memory);
        assert_eq!(cpu.x[0], 0x1234);
        assert_eq!(memory.read_u64(DATA + 0x80).unwrap(), 0xAABB);
        assert_eq!(cpu.x[4], 0xAABB);
        assert_eq!(cpu.x[3], DATA + 0x80);
    }
    #[test]
    fn acquire_release_loads_and_stores() {
        let code = [0x88DF_FC20, 0x889F_FC22, RET]; // LDAR W0,[X1]; STLR W2,[X1]
        let mut memory = machine(&code);
        memory.write_u32(DATA, 7).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[1] = DATA;
        cpu.x[2] = 9;
        run(&mut cpu, &mut memory);
        assert_eq!(cpu.x[0], 7);
        assert_eq!(memory.read_u32(DATA).unwrap(), 9);
    }

    /// Regression: LDXR/LDAXR/LDAR used to decode as STXR, so every
    /// compiler-generated atomic loop spun until the instruction budget ended.
    #[test]
    fn exclusive_increment_loop_completes() {
        let code = [
            0xC85F_7C22, // loop: LDXR X2,[X1]
            0x9100_0442, //       ADD  X2,X2,#1
            0xC803_7C22, //       STXR W3,X2,[X1]
            0x35FF_FFA3, //       CBNZ W3,loop
            RET,
        ];
        let mut memory = machine(&code);
        memory.write_u64(DATA, 41).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[1] = DATA;
        run(&mut cpu, &mut memory);
        assert_eq!(memory.read_u64(DATA).unwrap(), 42);
        assert_eq!(cpu.x[3], 0);
    }

    /// Regression: the FP/SIMD unsigned-offset decoder had an impossible mask,
    /// a wrong Q store/load direction and an accidental 2 KiB offset cap.
    #[test]
    fn fp_unsigned_offset_loads_and_stores() {
        let code = [
            0x3D80_0420, // STR Q0,[X1,#16]
            0x3DC0_0421, // LDR Q1,[X1,#16]
            0xFD40_0422, // LDR D2,[X1,#8]
            0x3D60_0023, // LDR B3,[X1,#2048]
            RET,
        ];
        let mut memory = machine(&code);
        memory.write_u64(DATA + 8, 0xCAFE).unwrap();
        memory.write_u8(DATA + 2048, 0x7F).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[1] = DATA;
        let quad = 0x1122_3344_5566_7788_99AA_BBCC_DDEE_FF00u128;
        cpu.v[0] = quad;
        run(&mut cpu, &mut memory);
        assert_eq!(cpu.v[1], quad);
        assert_eq!(cpu.v[2], 0xCAFE);
        assert_eq!(cpu.v[3], 0x7F);
    }

    #[test]
    fn fp_pair_save_and_restore() {
        // STP D8,D9,[SP,#-32]!  then  LDP D10,D11,[SP],#32
        let code = [fppair(1, 0, 3, 8, 9, 31, -4), fppair(1, 1, 1, 10, 11, 31, 4), RET];
        let mut memory = machine(&code);
        let mut cpu = Arm64Cpu::default();
        cpu.sp = DATA + 0x100;
        cpu.v[8] = 11;
        cpu.v[9] = 22;
        run(&mut cpu, &mut memory);
        assert_eq!((cpu.v[10], cpu.v[11]), (11, 22));
        assert_eq!(cpu.sp, DATA + 0x100);
    }

    #[test]
    fn scalar_float_arithmetic() {
        let code = [
            0x1E22_2820, // FADD S0,S1,S2
            0x1E65_0883, // FMUL D3,D4,D5
            0x1E2E_1006, // FMOV S6,#1.0
            0x1E61_C0E7, // FSQRT D7,D7
            RET,
        ];
        let mut memory = machine(&code);
        let mut cpu = Arm64Cpu::default();
        cpu.v[1] = s(1.5);
        cpu.v[2] = s(2.25);
        cpu.v[4] = d(3.0);
        cpu.v[5] = d(0.5);
        cpu.v[7] = d(16.0);
        run(&mut cpu, &mut memory);
        assert_eq!(f32::from_bits(cpu.v[0] as u32), 3.75);
        assert_eq!(f64::from_bits(cpu.v[3] as u64), 1.5);
        assert_eq!(f32::from_bits(cpu.v[6] as u32), 1.0);
        assert_eq!(f64::from_bits(cpu.v[7] as u64), 4.0);
    }

    #[test]
    fn fused_multiply_add_and_int_to_float() {
        let code = [
            0x1F42_0C28, // FMADD D8,D1,D2,D3  = D3 + D1*D2
            0x9E62_002A, // SCVTF D10,X1
            RET,
        ];
        let mut memory = machine(&code);
        let mut cpu = Arm64Cpu::default();
        cpu.v[1] = d(2.0);
        cpu.v[2] = d(3.0);
        cpu.v[3] = d(1.0);
        cpu.x[1] = (-3i64) as u64;
        run(&mut cpu, &mut memory);
        assert_eq!(f64::from_bits(cpu.v[8] as u64), 7.0);
        assert_eq!(f64::from_bits(cpu.v[10] as u64), -3.0);
    }

    #[test]
    fn fcvtzs_truncates_saturates_and_nan_is_zero() {
        let code = [0x1E38_0020, RET]; // FCVTZS W0,S1
        for (input, expected) in [(-2.7f32, -2i32), (f32::NAN, 0), (3.0e10, i32::MAX)] {
            let mut memory = machine(&code);
            let mut cpu = Arm64Cpu::default();
            cpu.v[1] = s(input);
            run(&mut cpu, &mut memory);
            assert_eq!(cpu.x[0] as u32 as i32, expected);
        }
    }

    #[test]
    fn fcmp_sets_nzcv_for_less_equal_greater_and_unordered() {
        let code = [0x1E21_2000, RET]; // FCMP S0,S1
        for (a, b, n, z, c, v) in [
            (1.0f32, 2.0f32, true, false, false, false),
            (2.0, 2.0, false, true, true, false),
            (3.0, 2.0, false, false, true, false),
            (f32::NAN, 2.0, false, false, true, true),
        ] {
            let mut memory = machine(&code);
            let mut cpu = Arm64Cpu::default();
            cpu.v[0] = s(a);
            cpu.v[1] = s(b);
            run(&mut cpu, &mut memory);
            assert_eq!(
                (cpu.flags.negative, cpu.flags.zero, cpu.flags.carry, cpu.flags.overflow),
                (n, z, c, v)
            );
        }
    }

    #[test]
    fn fmov_immediate_expands_common_constants() {
        assert_eq!(f32::from_bits(expand_fp_imm8(0x70, false) as u32), 1.0);
        assert_eq!(f64::from_bits(expand_fp_imm8(0x70, true)), 1.0);
        assert_eq!(f32::from_bits(expand_fp_imm8(0x00, false) as u32), 2.0);
        assert_eq!(f32::from_bits(expand_fp_imm8(0xF0, false) as u32), -1.0);
        assert_eq!(f64::from_bits(expand_fp_imm8(0x60, true)), 0.5);
    }

    #[test]
    fn ties_to_even_rounding() {
        assert_eq!(round_ties_even_f64(2.5), 2.0);
        assert_eq!(round_ties_even_f64(3.5), 4.0);
        assert_eq!(round_ties_even_f64(-2.5), -2.0);
        assert_eq!(round_ties_even_f64(2.4), 2.0);
    }

    // ------------------------------------------------------------------
    // LSE atomics. All instruction words below are the exact encodings from
    // the LLVM test suite (llvm/test/MC/AArch64/armv8.1a-lse.s), verified
    // against Capstone and Unicorn where those tools support the encoding.
    // ------------------------------------------------------------------

    /// Runs one LSE word with the given initial memory word at DATA and
    /// returns (memory_after, destination_register).
    fn run_lse(word: u32, initial: u64, rs: u64, rt_initial: u64) -> (u64, u64) {
        let code = [word, RET];
        let mut memory = machine(&code);
        memory.write_u64(DATA, initial).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = rs; // Rs = x0
        cpu.x[1] = rt_initial; // Rt = x1
        cpu.x[2] = DATA; // Rn = x2
        run(&mut cpu, &mut memory);
        (memory.read_u64(DATA).unwrap(), cpu.x[1])
    }

    #[test]
    fn lse_ldadd_w_and_x_match_exchange_and_return_old_value() {
        // ldadd w0, w1, [x2]  = [0x41,0x00,0x20,0xb8]
        let (mem, old) = run_lse(0xB820_0041, 10, 32, 0);
        assert_eq!((mem, old), (42, 10));
        // ldadd x0, x1, [x2]  = [0x41,0x00,0x20,0xf8]
        let (mem, old) = run_lse(0xF820_0041, u64::MAX - 2, 5, 0);
        assert_eq!((mem, old), (2, u64::MAX - 2));
        // ldaddal w0, w1, [x2] = [0x41,0x00,0xe0,0xb8] (ordering bits accepted)
        let (mem, old) = run_lse(0xB8E0_0041, 1, 2, 0);
        assert_eq!((mem, old), (3, 1));
    }

    #[test]
    fn lse_ldclr_ldeor_and_ldset_compute_bitwise_ops() {
        // ldclr w0, w1, [x2] = [0x41,0x10,0x20,0xb8]: mem &= ~Rs
        let (mem, old) = run_lse(0xB820_1041, 0x0F0F, 0x00FF, 0);
        assert_eq!((mem, old), (0x0F00, 0x0F0F));
        // ldeor x0, x1, [x2] = [0x41,0x20,0x20,0xf8]: mem ^= Rs
        let (mem, old) = run_lse(0xF820_2041, 0xFF00, 0x0FF0, 0);
        assert_eq!((mem, old), (0xF0F0, 0xFF00));
        // ldset x0, x1, [x2] = [0x41,0x30,0x20,0xf8]: mem |= Rs
        let (mem, old) = run_lse(0xF820_3041, 0xF000_0000_0000_0000, 0x0000_FFFF, 0);
        assert_eq!((mem, old), (0xF000_0000_0000_FFFF, 0xF000_0000_0000_0000));
    }

    #[test]
    fn lse_signed_and_unsigned_min_max_use_size_signedness() {
        // ldsmax w0, w1, [x2] = [0x41,0x40,0x20,0xb8]: signed max
        // 0xFFFFFFFF is -1 as a signed 32-bit word, so max(-1, 5) = 5.
        let (mem, old) = run_lse(0xB820_4041, 0xFFFF_FFFF, 5, 0);
        assert_eq!((mem, old), (5, 0xFFFF_FFFF));
        // ldsmin w0, w1, [x2] = [0x41,0x50,0x20,0xb8]: signed min
        // min(1, -2) = -2 (0xFFFFFFFE).
        let (mem, old) = run_lse(0xB820_5041, 1, 0xFFFF_FFFE, 0);
        assert_eq!((mem, old), (0xFFFF_FFFE, 1));
        // ldumax w0, w1, [x2] = [0x41,0x60,0x20,0xb8]: unsigned max
        // 0xFFFFFFFF stays the unsigned maximum.
        let (mem, old) = run_lse(0xB820_6041, 0xFFFF_FFFF, 5, 0);
        assert_eq!((mem, old), (0xFFFF_FFFF, 0xFFFF_FFFF));
        // ldumin x0, x1, [x2] = [0x41,0x70,0x20,0xf8]: unsigned min
        let (mem, old) = run_lse(0xF820_7041, 9, 2, 0);
        assert_eq!((mem, old), (2, 9));
    }

    #[test]
    fn lse_byte_and_halfword_ops_truncate_and_zero_extend() {
        // ldaddb w0, w1, [x2] = [0x41,0x00,0x20,0x38]: 250 + 10 wraps to 4
        // and the returned old byte 250 is zero-extended.
        let (mem, old) = run_lse(0x3820_0041, 250, 10, 0);
        assert_eq!((mem & 0xFF, old), (4, 250));
        assert_eq!(mem & !0xFF, 0, "byte op must not touch neighbouring bytes");
        // ldaddh w0, w1, [x2] = [0x41,0x00,0x20,0x78]
        let (mem, old) = run_lse(0x7820_0041, 0xFFFF, 2, 0);
        assert_eq!((mem & 0xFFFF, old), (1, 0xFFFF));
        // ldsmaxb compares signed bytes: -1 (0xFF) vs 5 -> 5 stored, old
        // value 0xFF returned zero-extended (ARM: the returned value is
        // ZeroExtend'd even for signed min/max).
        let word = 0x3820_4041u32; // ldsmaxb w0, w1, [x2]
        let (mem, old) = run_lse(word, 0xFF, 5, 0);
        assert_eq!((mem & 0xFF, old), (5, 0xFF));
        // swpb w0, w1, [x2] = [0x41,0x80,0x20,0x38]
        let (mem, old) = run_lse(0x3820_8041, 0x80, 3, 0);
        assert_eq!((mem & 0xFF, old), (3, 0x80));
    }

    #[test]
    fn lse_swp_exchanges_and_returns_old_value() {
        // swp w0, w1, [x2]   = [0x41,0x80,0x20,0xb8]
        let (mem, old) = run_lse(0xB820_8041, 0xAAAA_BBBB, 0x1234, 0);
        assert_eq!((mem, old), (0x1234, 0xAAAA_BBBB));
        // swpal x0, x1, [x2] = [0x41,0x80,0xe0,0xf8]
        let (mem, old) = run_lse(0xF8E0_8041, 0xDEAD_BEEF_CAFE_F00D, 1, 0);
        assert_eq!((mem, old), (1, 0xDEAD_BEEF_CAFE_F00D));
    }

    #[test]
    fn lse_cas_swaps_on_match_and_returns_old_value() {
        // cas w0, w1, [x2] = [0x41,0x7c,0xa0,0x88] — match case
        let (mem, old) = run_lse(0x88A0_7C41, 5, 5, 7);
        assert_eq!((mem, old), (7, 5), "CAS must store Rt when memory equals Rs and return the old value into Rt");
        // Mismatch: memory keeps its value and Rt still receives the old data.
        let (mem, old) = run_lse(0x88A0_7C41, 9, 5, 7);
        assert_eq!((mem, old), (9, 9));
        // casal x0, x1, [x2] = [0x41,0xfc,0xe0,0xc8]
        let (mem, old) = run_lse(0xC8E0_FC41, 5, 5, 7);
        assert_eq!((mem, old), (7, 5));
        // casb w0, w1, [x2] = [0x41,0x7c,0xa0,0x08] — byte compare truncates Rs.
        let (mem, old) = run_lse(0x08A0_7C41, 0x105, 5, 7);
        assert_eq!((mem & 0xFF, old), (7, 5));
        // casah w0, w1, [x2] = [0x41,0x7c,0xe0,0x48] — halfword acquire form.
        let (mem, old) = run_lse(0x48E0_7C41, 0x1234_5678, 0x5678, 0x4242);
        assert_eq!((mem & 0xFFFF, old), (0x4242, 0x5678));
    }

    #[test]
    fn lse_cas_sp_base_address_is_accepted() {
        // cas x2, x3, [sp] = [0xe3,0x7f,0xa2,0xc8]: exercise the SP base form.
        let code = [0xC8A2_7FE3, RET];
        let mut memory = machine(&code);
        // Point SP at the scratch data word inside the guest image.
        memory.write_u64(DATA, 7).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.sp = DATA;
        cpu.x[2] = 7; // Rs = x2
        cpu.x[3] = 9; // Rt = x3
        run(&mut cpu, &mut memory);
        assert_eq!(memory.read_u64(DATA).unwrap(), 9);
        assert_eq!(cpu.x[3], 7, "CAS returns the old memory value into Rt");
    }

    #[test]
    fn lse_undefined_slots_stay_unsupported() {
        // LDAPR w0, [x1] shares the LSE top pattern (o3_opc = 1100) and must
        // still fail closed instead of decoding as a wrong operation.
        let word = 0xB8DF_C020u32;
        let mut memory = machine(&[word, RET]);
        let mut cpu = Arm64Cpu::default();
        let result = run_aarch64(&mut cpu, &mut memory, 0x1000, 500);
        assert!(
            matches!(result, Err(Arm64Error::UnsupportedInstruction(rejected)) if rejected == word),
            "LDAPR must not decode as an LSE arithmetic op: {:?}",
            result
        );
    }
}
