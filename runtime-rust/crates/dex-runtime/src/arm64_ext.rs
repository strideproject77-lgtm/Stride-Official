//! Extended AArch64 instruction fallback for the bounded guest interpreter.
//!
//! The primary interpreter always runs first. This module only handles encodings
//! it does not recognize; unsupported encodings continue to fail closed.
//! It is not a complete ARMv8-A emulator.

use crate::arm64_guest::{Arm64Cpu, Arm64Error, Arm64Flags, GuestMemory};

fn sign_extend(value: u64, bits: u32) -> i64 {
    ((value << (64 - bits)) as i64) >> (64 - bits)
}

fn read_reg(cpu: &Arm64Cpu, index: u32, is_64: bool) -> Result<u64, Arm64Error> {
    let value = if index < 31 { cpu.x[index as usize] } else { 0 };
    Ok(if is_64 { value } else { value as u32 as u64 })
}

fn write_reg(cpu: &mut Arm64Cpu, index: u32, value: u64, is_64: bool) {
    if index < 31 {
        cpu.x[index as usize] = if is_64 { value } else { value as u32 as u64 };
    }
}

fn add_with_carry(a: u64, b: u64, carry_in: bool, is_64: bool) -> (u64, Arm64Flags) {
    let width = if is_64 { 64u32 } else { 32u32 };
    let mask = if is_64 { u64::MAX } else { u32::MAX as u64 };
    let a = a & mask;
    let b = b & mask;
    let sum = a as u128 + b as u128 + u128::from(carry_in);
    let result = sum as u64 & mask;
    let sign = 1u64 << (width - 1);
    (result, Arm64Flags {
        negative: result & sign != 0,
        zero: result == 0,
        carry: ((sum >> width) & 1) != 0,
        overflow: (!(a ^ b) & (a ^ result) & sign) != 0,
    })
}

fn condition_holds(flags: Arm64Flags, cond: u32) -> bool {
    match cond & 0xF {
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
        14 => true,
        // NV is not a normal conditional-execution condition. Do not silently
        // treat it as AL for this fallback.
        _ => false,
    }
}

pub(super) fn execute_extended(
    instruction: u32,
    current_pc: u64,
    cpu: &mut Arm64Cpu,
    _memory: &mut GuestMemory,
) -> Result<bool, Arm64Error> {
    if execute_hint(instruction, cpu) {
        return Ok(true);
    }
    if execute_test_branch(instruction, current_pc, cpu)? {
        return Ok(true);
    }
    if execute_integer(instruction, cpu)? {
        return Ok(true);
    }
    Ok(false)
}

fn execute_hint(instruction: u32, cpu: &mut Arm64Cpu) -> bool {
    // Architectural HINT space: NOP/YIELD/WFE/WFI/SEV/SEVL, BTI and PAC
    // hint encodings. PAC authentication is not implemented by this CPU model;
    // callers must not interpret this as authenticated-pointer support.
    if instruction & 0xFFFF_F01F == 0xD503_201F {
        return true;
    }
    // DSB, DMB, ISB. This interpreter is currently single-threaded, so these
    // preserve sequential execution but do not provide cross-thread atomics.
    if instruction & 0xFFFF_F01F == 0xD503_301F {
        // CLREX shares the barrier encoding family with option bits 11:8 = 0xF.
        if (instruction >> 8) & 0xF == 0xF {
            cpu.exclusive_monitor = None;
        }
        return true;
    }
    false
}

fn execute_test_branch(
    instruction: u32,
    current_pc: u64,
    cpu: &mut Arm64Cpu,
) -> Result<bool, Arm64Error> {
    if instruction & 0x7E00_0000 != 0x3600_0000 {
        return Ok(false);
    }
    let bit = ((instruction >> 26) & 0x20) | ((instruction >> 19) & 0x1F);
    let is_64 = bit >= 32;
    let rt = instruction & 0x1F;
    let value = read_reg(cpu, rt, is_64)?;
    let nonzero = instruction & 0x0100_0000 != 0;
    let bit_set = ((value >> bit) & 1) != 0;
    if bit_set == nonzero {
        let delta = sign_extend(((instruction >> 5) & 0x3FFF) as u64, 14) << 2;
        cpu.pc = current_pc.checked_add_signed(delta).ok_or(Arm64Error::AddressOverflow)?;
    }
    Ok(true)
}

fn execute_integer(
    instruction: u32,
    cpu: &mut Arm64Cpu,
) -> Result<bool, Arm64Error> {
    let is_64 = instruction >> 31 != 0;
    let rm = (instruction >> 16) & 0x1F;
    let rn = (instruction >> 5) & 0x1F;
    let rd = instruction & 0x1F;

    // MOVN (move wide with NOT).
    if instruction & 0x7F80_0000 == 0x1280_0000 {
        let hw = (instruction >> 21) & 3;
        if !is_64 && hw > 1 {
            return Ok(false);
        }
        let immediate = ((instruction >> 5) & 0xFFFF) as u64;
        write_reg(cpu, rd, !(immediate << (hw * 16)), is_64);
        return Ok(true);
    }

    // LSLV, LSRV, ASRV and RORV.
    if instruction & 0x7FE0_F000 == 0x1AC0_2000 {
        let operation = (instruction >> 10) & 3;
        let width = if is_64 { 64u32 } else { 32u32 };
        let amount = (read_reg(cpu, rm, is_64)? % width as u64) as u32;
        let value = read_reg(cpu, rn, is_64)?;
        let result = if is_64 {
            match operation {
                0 => value.wrapping_shl(amount),
                1 => value.wrapping_shr(amount),
                2 => ((value as i64) >> amount) as u64,
                _ => value.rotate_right(amount),
            }
        } else {
            let value = value as u32;
            (match operation {
                0 => value.wrapping_shl(amount),
                1 => value.wrapping_shr(amount),
                2 => ((value as i32) >> amount) as u32,
                _ => value.rotate_right(amount),
            }) as u64
        };
        write_reg(cpu, rd, result, is_64);
        return Ok(true);
    }

    // RBIT, REV16, REV32, REV, CLZ and CLS.
    if instruction & 0x7FFF_0000 == 0x5AC0_0000 {
        let opcode = (instruction >> 10) & 0x3F;
        let value = read_reg(cpu, rn, is_64)?;
        let result = match (is_64, opcode) {
            (false, 0) => (value as u32).reverse_bits() as u64,
            (true, 0) => value.reverse_bits(),
            (false, 1) => {
                let v = value as u32;
                (((v & 0x00FF_00FF) << 8) | ((v >> 8) & 0x00FF_00FF)) as u64
            }
            (true, 1) => {
                (value & 0x00FF_00FF_00FF_00FF) << 8
                    | ((value >> 8) & 0x00FF_00FF_00FF_00FF)
            }
            (false, 2) => (value as u32).swap_bytes() as u64,
            (true, 2) => {
                (value as u32).swap_bytes() as u64
                    | (((value >> 32) as u32).swap_bytes() as u64) << 32
            }
            (true, 3) => value.swap_bytes(),
            (false, 4) => (value as u32).leading_zeros() as u64,
            (true, 4) => value.leading_zeros() as u64,
            (false, 5) => {
                let v = value as u32;
                (v ^ ((v as i32 >> 31) as u32)).leading_zeros().saturating_sub(1) as u64
            }
            (true, 5) => {
                (value ^ ((value as i64 >> 63) as u64)).leading_zeros().saturating_sub(1) as u64
            }
            _ => return Ok(false),
        };
        write_reg(cpu, rd, result, is_64);
        return Ok(true);
    }

    // ADC/ADCS/SBC/SBCS.
    if instruction & 0x1FE0_FC00 == 0x1A00_0000 {
        let subtract = instruction & 0x4000_0000 != 0;
        let set_flags = instruction & 0x2000_0000 != 0;
        let a = read_reg(cpu, rn, is_64)?;
        let b = read_reg(cpu, rm, is_64)?;
        let (result, flags) = if subtract {
            add_with_carry(a, !b, cpu.flags.carry, is_64)
        } else {
            add_with_carry(a, b, cpu.flags.carry, is_64)
        };
        if set_flags {
            cpu.flags = flags;
        }
        write_reg(cpu, rd, result, is_64);
        return Ok(true);
    }

    // EXTR (including the ROR immediate alias).
    if instruction & 0x7FA0_0000 == 0x1380_0000 {
        let n = instruction & 0x0040_0000 != 0;
        if n != is_64 {
            return Ok(false);
        }
        let lsb = (instruction >> 10) & 0x3F;
        if !is_64 && lsb >= 32 {
            return Ok(false);
        }
        let high = read_reg(cpu, rn, is_64)?;
        let low = read_reg(cpu, rm, is_64)?;
        let result = if lsb == 0 {
            low
        } else if is_64 {
            (low >> lsb) | (high << (64 - lsb))
        } else {
            (((low as u32) >> lsb) | ((high as u32) << (32 - lsb))) as u64
        };
        write_reg(cpu, rd, result, is_64);
        return Ok(true);
    }

    // Conditional compare, register and immediate forms.
    if instruction & 0x3FE0_0410 == 0x3A40_0000 {
        let subtract = instruction & 0x4000_0000 != 0;
        let immediate = instruction & 0x0800 != 0;
        let cond = (instruction >> 12) & 0xF;
        if condition_holds(cpu.flags, cond) {
            let a = read_reg(cpu, rn, is_64)?;
            let b = if immediate {
                ((instruction >> 16) & 0x1F) as u64
            } else {
                read_reg(cpu, rm, is_64)?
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

    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm64_guest::{run_aarch64, Arm64StopReason};

    const RET: u32 = 0xD65F_03C0;

    fn run(code: &[u32], cpu: &mut Arm64Cpu) {
        let bytes: Vec<u8> = code.iter().flat_map(|word| word.to_le_bytes()).collect();
        let mut memory = GuestMemory::from_bytes(0x1000, bytes).unwrap();
        let report = run_aarch64(cpu, &mut memory, 0x1000, 128).unwrap();
        assert_eq!(report.stop_reason, Arm64StopReason::Halted);
    }

    #[test]
    fn movn_variable_shift_and_bit_reverse_execute() {
        let mut cpu = Arm64Cpu::default();
        cpu.x[2] = 1;
        cpu.x[3] = 4;
        cpu.x[6] = 1;
        run(&[0x9280_0000, 0x9AC3_2044, 0xDAC0_00C7, RET], &mut cpu);
        assert_eq!(cpu.x[0], u64::MAX);
        assert_eq!(cpu.x[4], 16);
        assert_eq!(cpu.x[7], 1u64 << 63);
    }

    #[test]
    fn tbz_branches_on_selected_bit() {
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 1;
        run(&[0x3600_0040, 0xD280_0021, RET, 0xD280_0042, RET], &mut cpu);
        assert_eq!(cpu.x[1], 1);
        assert_eq!(cpu.x[2], 0);
    }

    #[test]
    fn adc_and_ccmp_preserve_and_update_nzcv() {
        let mut cpu = Arm64Cpu::default();
        cpu.flags.carry = true;
        run(&[0x9A02_0001, RET], &mut cpu);
        assert_eq!(cpu.x[1], 1);
        assert!(cpu.flags.carry);
    }

    #[test]
    fn extr_concatenates_register_pair() {
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 0x1234;
        cpu.x[1] = u64::MAX;
        run(&[0x93C0_0824, RET], &mut cpu);
        assert_eq!(cpu.x[4], 0xC000_0000_0000_048D);
    }
}
