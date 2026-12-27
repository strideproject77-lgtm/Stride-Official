//! AArch64 Advanced SIMD (NEON) vector subset for the guest interpreter.
//!
//! Called from `arm64_ext::execute_extended` after every scalar class failed to
//! match, so it can never change the behaviour of an instruction that already
//! worked. Everything not decoded here still fails closed with
//! `UnsupportedInstruction` in the caller.
//!
//! Implemented:
//! - modified immediate: MOVI/MVNI/ORR/BIC/FMOV (vector)
//! - three-same: AND/BIC/ORR/ORN/EOR/BSL/BIT/BIF, ADD/SUB/MUL/MLA/MLS, CMEQ/CMTST/
//!   CMGT/CMGE/CMHI/CMHS, S/UMAX, S/UMIN, ADDP, S/UQADD, S/UQSUB, FADD/FSUB/FMUL/
//!   FDIV/FMLA/FMLS/FMAX/FMIN/FABD/FADDP/FCMEQ/FCMGE/FCMGT
//! - copy: DUP (element/general), INS (general/element), UMOV, SMOV
//! - two-register misc: REV16/32/64, CNT, NOT, RBIT, ABS, NEG, CMxx #0, XTN/XTN2,
//!   FABS/FNEG/FSQRT, SCVTF/UCVTF/FCVTZS/FCVTZU (vector)
//! - across lanes: ADDV, S/UMAXV, S/UMINV
//! - permute: UZP1/2, TRN1/2, ZIP1/2, EXT
//! - shift immediate: SSHR/USHR/SSRA/USRA/SHL/SLI/SRI/SHRN/SSHLL/USHLL
//! - by element: MUL/MLA/MLS, FMUL/FMLA/FMLS
//! - structure load/store: LD1/ST1 (1-4 regs), LD2/3/4, ST2/3/4, LD1R, single-lane
//!   LD1/ST1, with optional post-index
//!
//! Not implemented: half-precision, crypto, scalar-form NEON, FRINT*/FCVT vector
//! conversions between precisions, saturating shifts, widening multiplies.

use crate::arm64_guest::{Arm64Cpu, Arm64Error, GuestMemory};

type R<T> = Result<T, Arm64Error>;

fn bits(instruction: u32, hi: u32, lo: u32) -> u32 {
    (instruction >> lo) & ((1u32 << (hi - lo + 1)) - 1)
}

fn ones(esize: u32) -> u128 {
    if esize >= 128 { u128::MAX } else { (1u128 << esize) - 1 }
}

fn lane(v: u128, esize: u32, index: u32) -> u64 {
    ((v >> (esize * index)) & ones(esize)) as u64
}

fn set_lane(v: &mut u128, esize: u32, index: u32, value: u64) {
    let shift = esize * index;
    let mask = ones(esize) << shift;
    *v = (*v & !mask) | (((value as u128) & ones(esize)) << shift);
}

fn sx(value: u64, esize: u32) -> i64 {
    if esize >= 64 { value as i64 } else { ((value << (64 - esize)) as i64) >> (64 - esize) }
}

fn reg_or_zero(cpu: &Arm64Cpu, index: u32) -> u64 {
    if index == 31 { 0 } else { cpu.x[index as usize] }
}

fn set_x(cpu: &mut Arm64Cpu, index: u32, value: u64) {
    if index < 31 {
        cpu.x[index as usize] = value;
    }
}

fn base_address(cpu: &Arm64Cpu, index: u32) -> u64 {
    if index == 31 { cpu.sp } else { cpu.x[index as usize] }
}

fn set_base(cpu: &mut Arm64Cpu, index: u32, value: u64) {
    if index == 31 { cpu.sp = value } else { cpu.x[index as usize] = value }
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

/// Try to execute one NEON instruction. `Ok(false)` means "not mine / unsupported".
pub fn execute_neon(instruction: u32, cpu: &mut Arm64Cpu, memory: &mut GuestMemory) -> R<bool> {
    // Advanced SIMD scalar classes (bits 31:30 = 01, bits 28:24 = 11110 / 11111).
    if instruction & 0xC000_0000 == 0x4000_0000 && matches!(instruction & 0x1F00_0000, 0x1E00_0000 | 0x1F00_0000) {
        return scalar_simd(instruction, cpu);
    }
    // Structure loads/stores (bit 31 = 0, bit 29 = 0, bits 28:24 = 01100/01101).
    if instruction & 0xBF9F_0000 == 0x0C00_0000 || instruction & 0xBF80_0000 == 0x0C80_0000 {
        return struct_multiple(instruction, cpu, memory);
    }
    if instruction & 0xBF9F_0000 == 0x0D00_0000 || instruction & 0xBF80_0000 == 0x0D80_0000 {
        return struct_single(instruction, cpu, memory);
    }
    if instruction & 0x9FF8_0400 == 0x0F00_0400 {
        return modified_immediate(instruction, cpu);
    }
    if instruction & 0x9F20_0400 == 0x0E20_0400 {
        return three_same(instruction, cpu);
    }
    if instruction & 0x9FE0_8400 == 0x0E00_0400 {
        return copy(instruction, cpu);
    }
    // AdvSIMD widening add/sub (SADDW/UADDW/SSUBW/USUBW and the 2 forms)
    // and FCVTL/FCVTL2 must be checked before the broader two-reg-misc group
    // they fall inside (il2cpp's startup uses both).
    if instruction & 0xBF3F_FC00 == 0x0E60_1000 {
        return widening_add_sub(instruction, cpu);
    }
    if instruction & 0xBF3F_FC00 == 0x0E21_7800 {
        return fcvtl(instruction, cpu);
    }
    if instruction & 0x9F3E_0C00 == 0x0E20_0800 {
        return two_reg_misc(instruction, cpu);
    }
    if instruction & 0x9F3E_0C00 == 0x0E30_0800 {
        return across_lanes(instruction, cpu);
    }
    if instruction & 0xBF20_8C00 == 0x0E00_0800 {
        return permute(instruction, cpu);
    }
    if instruction & 0xBFE0_8400 == 0x2E00_0000 {
        return ext(instruction, cpu);
    }
    if instruction & 0x9F80_0400 == 0x0F00_0400 {
        return shift_immediate(instruction, cpu);
    }
    if instruction & 0x9F00_0400 == 0x0F00_0000 {
        return by_element(instruction, cpu);
    }
    // AdvSIMD widening add/sub (SADDW/UADDW/SSUBW/USUBW and the 2 forms):
    // il2cpp's startup math widens halfword lanes into word accumulators.
    if instruction & 0xBF3F_FC00 == 0x0E60_1000 {
        return widening_add_sub(instruction, cpu);
    }
    Ok(false)
}

/// SADDW/UADDW/SSUBW/USUBW (plus the Q=1 high-half forms): the destination
/// lanes are double the source's; Vm's low (Q=0) or high (Q=1) half widens.
fn widening_add_sub(instruction: u32, cpu: &mut Arm64Cpu) -> R<bool> {
    let unsigned = bits(instruction, 29, 29) == 1;
    let high_half = bits(instruction, 30, 30) == 1;
    let subtract = bits(instruction, 13, 13) == 1;
    let size = bits(instruction, 23, 22);
    if size == 3 { return Ok(false); }
    let narrow = 8u32 << size;
    let wide = narrow * 2;
    let lanes = 128 / wide;
    let rm = bits(instruction, 20, 16) as usize;
    let rn = bits(instruction, 9, 5) as usize;
    let rd = bits(instruction, 4, 0) as usize;
    let source_n = cpu.v[rn];
    let source_m = cpu.v[rm];
    let mut result: u128 = 0;
    for index in 0..lanes {
        let a = lane(source_n, wide, index);
        let m_index = index + if high_half { lanes } else { 0 };
        let raw = lane(source_m, narrow, m_index);
        let b = if unsigned { raw } else { sx(raw, narrow) as u64 };
        let value = if subtract { a.wrapping_sub(b) } else { a.wrapping_add(b) };
        set_lane(&mut result, wide, index, value);
    }
    cpu.v[rd] = result;
    Ok(true)
}

/// FCVTL/FCVTL2: widen float lanes (half->single at size 0, single->double at
/// size 1). The Q form takes the high half of the source.
fn fcvtl(instruction: u32, cpu: &mut Arm64Cpu) -> R<bool> {
    let high_half = bits(instruction, 30, 30) == 1;
    let size = bits(instruction, 23, 22);
    let rn = bits(instruction, 9, 5) as usize;
    let rd = bits(instruction, 4, 0) as usize;
    let source = cpu.v[rn];
    let mut result: u128 = 0;
    if size == 0 {
        // 4 halfs -> 4 singles; FCVTL2 takes halfs 4..8.
        for index in 0..4u32 {
            let m_index = index + if high_half { 4 } else { 0 };
            let value = f32::from_bits(lane(source, 16, m_index) as u32) as f64;
            set_lane(&mut result, 32, index, value.to_bits() as u64);
        }
    } else if size == 1 {
        // 2 singles -> 2 doubles; FCVTL2 takes singles 2..4.
        for index in 0..2u32 {
            let m_index = index + if high_half { 2 } else { 0 };
            let value = f32::from_bits(lane(source, 32, m_index) as u32) as f64;
            set_lane(&mut result, 64, index, value.to_bits());
        }
    } else {
        return Ok(false);
    }
    cpu.v[rd] = result;
    Ok(true)
}

fn lane_mask_for(q: bool, value: u128) -> u128 {
    if q { value } else { value & u64::MAX as u128 }
}

fn modified_immediate(instruction: u32, cpu: &mut Arm64Cpu) -> R<bool> {
    let q = bits(instruction, 30, 30) == 1;
    let op = bits(instruction, 29, 29);
    let cmode = bits(instruction, 15, 12);
    let rd = bits(instruction, 4, 0) as usize;
    let imm8 = (bits(instruction, 18, 16) << 5) | bits(instruction, 9, 5);
    let rep32 = |v: u64| -> u64 { (v & 0xFFFF_FFFF) | (v << 32) };
    let rep16 = |v: u64| -> u64 { let h = v & 0xFFFF; h | (h << 16) | (h << 32) | (h << 48) };
    let imm = imm8 as u64;
    let (value, kind): (u64, u8) = match cmode {
        0b0000 | 0b0010 | 0b0100 | 0b0110 => (rep32(imm << (8 * (cmode >> 1))), 0),
        0b0001 | 0b0011 | 0b0101 | 0b0111 => (rep32(imm << (8 * (cmode >> 1))), 1),
        0b1000 => (rep16(imm), 0),
        0b1010 => (rep16(imm << 8), 0),
        0b1001 => (rep16(imm), 1),
        0b1011 => (rep16(imm << 8), 1),
        0b1100 => (rep32((imm << 8) | 0xFF), 0),
        0b1101 => (rep32((imm << 16) | 0xFFFF), 0),
        0b1110 => {
            if op == 0 {
                (imm * 0x0101_0101_0101_0101, 2)
            } else {
                let mut v = 0u64;
                for bit in 0..8 {
                    if (imm >> bit) & 1 == 1 {
                        v |= 0xFFu64 << (bit * 8);
                    }
                }
                (v, 2)
            }
        }
        _ => {
            // cmode 1111: FMOV vector immediate.
            if op == 0 {
                (rep32(expand_fp_imm8(imm8, false)), 2)
            } else if q {
                (expand_fp_imm8(imm8, true), 2)
            } else {
                return Ok(false);
            }
        }
    };
    let pattern = (value as u128) | ((value as u128) << 64);
    let result = match kind {
        0 => if op == 0 { pattern } else { !pattern },
        1 => if op == 0 { cpu.v[rd] | pattern } else { cpu.v[rd] & !pattern },
        _ => pattern,
    };
    cpu.v[rd] = lane_mask_for(q, result);
    Ok(true)
}

macro_rules! fp_ops {
    ($name:ident, $t:ty) => {
        fn $name(opcode: u32, u: u32, a: u32, x: $t, y: $t, acc: $t) -> Option<$t> {
            let nan = <$t>::NAN;
            Some(match (opcode, u, a) {
                (0b11010, 0, 0) => x + y,
                (0b11010, 0, 1) => x - y,
                (0b11010, 1, 0) => x + y, // FADDP (pairwise handled by caller)
                (0b11010, 1, 1) => (x - y).abs(),
                (0b11011, 1, 0) => x * y,
                (0b11111, 1, 0) => x / y,
                (0b11001, 0, 0) => x.mul_add(y, acc),
                (0b11001, 0, 1) => (-x).mul_add(y, acc),
                (0b11110, 0, 0) | (0b11110, 1, 0) => if x.is_nan() || y.is_nan() { nan } else { x.max(y) },
                (0b11110, 0, 1) | (0b11110, 1, 1) => if x.is_nan() || y.is_nan() { nan } else { x.min(y) },
                _ => return None,
            })
        }
    };
}
fp_ops!(fp_op_f32, f32);
fp_ops!(fp_op_f64, f64);

fn three_same(instruction: u32, cpu: &mut Arm64Cpu) -> R<bool> {
    let q = bits(instruction, 30, 30) == 1;
    let u = bits(instruction, 29, 29);
    let size = bits(instruction, 23, 22);
    let rm = cpu.v[bits(instruction, 20, 16) as usize];
    let opcode = bits(instruction, 15, 11);
    let rn = cpu.v[bits(instruction, 9, 5) as usize];
    let rd_index = bits(instruction, 4, 0) as usize;
    let old = cpu.v[rd_index];
    let width: u32 = if q { 128 } else { 64 };

    // Bitwise logic.
    if opcode == 0b00011 {
        let result = match (u, size) {
            (0, 0) => rn & rm,
            (0, 1) => rn & !rm,
            (0, 2) => rn | rm,
            (0, _) => rn | !rm,
            (_, 0) => rn ^ rm,
            (_, 1) => (old & rn) | (!old & rm),  // BSL: Vd selects between Vn and Vm
            (_, 2) => (old & !rm) | (rn & rm),   // BIT: insert Vn where Vm is 1
            _ => (old & rm) | (rn & !rm),        // BIF: insert Vn where Vm is 0
        };
        cpu.v[rd_index] = lane_mask_for(q, result);
        return Ok(true);
    }

    // Floating point three-same (opcode >= 11000).
    if opcode >= 0b11000 {
        let a = size >> 1;
        let sz = size & 1;
        let esize = if sz == 1 { 64 } else { 32 };
        if sz == 1 && !q {
            return Ok(false);
        }
        let lanes = width / esize;
        let mut result = 0u128;
        // FP compares.
        if opcode == 0b11100 || (opcode == 0b11110 && u == 1 && a == 1) {
            for i in 0..lanes {
                let (x, y) = (lane(rn, esize, i), lane(rm, esize, i));
                let hit = if esize == 32 {
                    let (x, y) = (f32::from_bits(x as u32), f32::from_bits(y as u32));
                    match (u, a, opcode) { (0, 0, 0b11100) => x == y, (1, 0, 0b11100) => x >= y, (1, 1, 0b11100) => x > y, (1, 1, 0b11110) => x > y, _ => return Ok(false) }
                } else {
                    let (x, y) = (f64::from_bits(x), f64::from_bits(y));
                    match (u, a, opcode) { (0, 0, 0b11100) => x == y, (1, 0, 0b11100) => x >= y, (1, 1, 0b11100) => x > y, (1, 1, 0b11110) => x > y, _ => return Ok(false) }
                };
                set_lane(&mut result, esize, i, if hit { ones(esize) as u64 } else { 0 });
            }
            cpu.v[rd_index] = result;
            return Ok(true);
        }
        let pairwise = u == 1 && ((opcode == 0b11010 && a == 0) || (opcode == 0b11110));
        let concat: Vec<u64> = if pairwise {
            (0..lanes).map(|i| lane(rn, esize, i)).chain((0..lanes).map(|i| lane(rm, esize, i))).collect()
        } else {
            Vec::new()
        };
        for i in 0..lanes {
            let (x, y) = if pairwise {
                (concat[(2 * i) as usize], concat[(2 * i + 1) as usize])
            } else {
                (lane(rn, esize, i), lane(rm, esize, i))
            };
            let acc = lane(old, esize, i);
            let out = if esize == 32 {
                fp_op_f32(opcode, u, a, f32::from_bits(x as u32), f32::from_bits(y as u32), f32::from_bits(acc as u32))
                    .map(|f| f.to_bits() as u64)
            } else {
                fp_op_f64(opcode, u, a, f64::from_bits(x), f64::from_bits(y), f64::from_bits(acc)).map(|f| f.to_bits())
            };
            match out {
                Some(value) => set_lane(&mut result, esize, i, value),
                None => return Ok(false),
            }
        }
        cpu.v[rd_index] = result;
        return Ok(true);
    }

    // Shift-by-register family, distinguished by bit10: the per-lane amount is the
    // signed low byte of each Vm element. Positive shifts left, negative right.
    //   0b01000:1 -> SSHL (U=0) / USHL (U=1)
    //   0b01001:1 -> SQSHL / UQSHL   (saturating left shifts)
    //   0b01010:1 -> SRSHL / URSHL   (rounding right shifts)
    //   0b01011:1 -> SQRSHL / UQRSHL (rounding + saturating)
    if (0b01000..=0b01011).contains(&opcode) && bits(instruction, 10, 10) == 1 {
        let group = opcode - 0b01000;
        let esize = 8u32 << (size & 3);
        if size == 3 && !q {
            return Ok(false);
        }
        let lanes = width / esize;
        let mask = ones(esize) as u64;
        let mut result = 0u128;
        for i in 0..lanes {
            let x = lane(rn, esize, i);
            let y = lane(rm, esize, i);
            let amount = y as u8 as i8 as i32;
            let signed = u == 0;
            let saturating = group == 1 || group == 3;
            let rounding = group >= 2;
            let value: u64 = if amount >= 0 {
                if amount as u32 >= esize {
                    // Everything shifted out: saturating variants clamp, plain
                    // SSHL/USHL shifts to zero.
                    if saturating {
                        if signed {
                            if sx(x, esize) < 0 { 1u64 << (esize - 1) }
                            else if x != 0 { ones(esize - 1) as u64 }
                            else { 0 }
                        } else {
                            if x != 0 { mask } else { 0 }
                        }
                    } else {
                        0
                    }
                } else {
                    let shift = amount as u32;
                    if saturating {
                        if signed {
                            saturate_signed((sx(x, esize) as i128) << shift, esize)
                        } else {
                            ((x as u128) << shift).min(ones(esize)) as u64
                        }
                    } else {
                        (x << shift) & mask
                    }
                }
            } else {
                let magnitude = (-(amount as i64)) as u32;
                if magnitude >= esize {
                    // Fully shifted right: sign fill for signed shifts, zero otherwise.
                    if signed && sx(x, esize) < 0 { mask } else { 0 }
                } else {
                    let rounding_bit = if rounding && magnitude > 0 {
                        1u64 << (magnitude - 1)
                    } else { 0 };
                    if signed {
                        let rounded = sx(x, esize).wrapping_add(rounding_bit as i64);
                        ((rounded >> magnitude) as u64) & mask
                    } else {
                        (x.wrapping_add(rounding_bit) >> magnitude) & mask
                    }
                }
            };
            set_lane(&mut result, esize, i, value & mask);
        }
        cpu.v[rd_index] = result;
        return Ok(true);
    }

    // Integer three-same.
    let esize = 8u32 << size;
    if size == 3 && !q {
        return Ok(false);
    }
    let lanes = width / esize;
    let mask = ones(esize) as u64;
    let mut result = 0u128;

    if opcode == 0b10111 && u == 0 {
        // ADDP
        let concat: Vec<u64> = (0..lanes).map(|i| lane(rn, esize, i)).chain((0..lanes).map(|i| lane(rm, esize, i))).collect();
        for i in 0..lanes {
            set_lane(&mut result, esize, i, concat[(2 * i) as usize].wrapping_add(concat[(2 * i + 1) as usize]) & mask);
        }
        cpu.v[rd_index] = result;
        return Ok(true);
    }

    for i in 0..lanes {
        let (x, y) = (lane(rn, esize, i), lane(rm, esize, i));
        let (sx_x, sx_y) = (sx(x, esize), sx(y, esize));
        let acc = lane(old, esize, i);
        let hit = |c: bool| if c { mask } else { 0 };
        let value: u64 = match (opcode, u) {
            (0b10000, 0) => x.wrapping_add(y),
            (0b10000, 1) => x.wrapping_sub(y),
            (0b10011, 0) if size != 3 => x.wrapping_mul(y),
            (0b10010, 0) if size != 3 => acc.wrapping_add(x.wrapping_mul(y)),
            (0b10010, 1) if size != 3 => acc.wrapping_sub(x.wrapping_mul(y)),
            (0b10001, 0) => hit(x & y != 0),
            (0b10001, 1) => hit(x == y),
            (0b00110, 0) => hit(sx_x > sx_y),
            (0b00110, 1) => hit(x > y),
            (0b00111, 0) => hit(sx_x >= sx_y),
            (0b00111, 1) => hit(x >= y),
            (0b01100, 0) if size != 3 => (sx_x.max(sx_y)) as u64,
            (0b01100, 1) if size != 3 => x.max(y),
            (0b01101, 0) if size != 3 => (sx_x.min(sx_y)) as u64,
            (0b01101, 1) if size != 3 => x.min(y),
            (0b00001, 0) => saturate_signed(sx_x as i128 + sx_y as i128, esize),
            (0b00001, 1) => ((x as u128 + y as u128).min(ones(esize))) as u64,
            (0b00101, 0) => saturate_signed(sx_x as i128 - sx_y as i128, esize),
            (0b00101, 1) => x.saturating_sub(y),
            _ => return Ok(false),
        };
        set_lane(&mut result, esize, i, value & mask);
    }
    cpu.v[rd_index] = result;
    Ok(true)
}

fn saturate_signed(value: i128, esize: u32) -> u64 {
    let max = (1i128 << (esize - 1)) - 1;
    let min = -(1i128 << (esize - 1));
    (value.clamp(min, max) as i64) as u64 & ones(esize) as u64
}

fn copy(instruction: u32, cpu: &mut Arm64Cpu) -> R<bool> {
    let q = bits(instruction, 30, 30) == 1;
    let op = bits(instruction, 29, 29);
    let imm5 = bits(instruction, 20, 16);
    let imm4 = bits(instruction, 14, 11);
    let rn = bits(instruction, 9, 5);
    let rd = bits(instruction, 4, 0);
    if imm5 & 0xF == 0 && imm5 != 0b10000 {
        return Ok(false);
    }
    let k = imm5.trailing_zeros();
    if k > 3 {
        return Ok(false);
    }
    let esize = 8u32 << k;
    let index = imm5 >> (k + 1);
    let total = if q { 128 } else { 64 };
    if op == 1 {
        // INS (element)
        if !q { return Ok(false); }
        let src_index = imm4 >> k;
        let value = lane(cpu.v[rn as usize], esize, src_index);
        let mut dest = cpu.v[rd as usize];
        set_lane(&mut dest, esize, index, value);
        cpu.v[rd as usize] = dest;
        return Ok(true);
    }
    match imm4 {
        0b0000 => {
            // DUP (element)
            let value = lane(cpu.v[rn as usize], esize, index);
            let mut result = 0u128;
            for i in 0..total / esize { set_lane(&mut result, esize, i, value); }
            cpu.v[rd as usize] = result;
        }
        0b0001 => {
            // DUP (general)
            let value = reg_or_zero(cpu, rn);
            let mut result = 0u128;
            for i in 0..total / esize { set_lane(&mut result, esize, i, value); }
            cpu.v[rd as usize] = result;
        }
        0b0011 => {
            // INS (general)
            if !q { return Ok(false); }
            let value = reg_or_zero(cpu, rn);
            let mut dest = cpu.v[rd as usize];
            set_lane(&mut dest, esize, index, value);
            cpu.v[rd as usize] = dest;
        }
        0b0101 => {
            // SMOV
            let value = sx(lane(cpu.v[rn as usize], esize, index), esize) as u64;
            let value = if q { value } else { value & 0xFFFF_FFFF };
            set_x(cpu, rd, value);
        }
        0b0111 => {
            // UMOV / MOV Xd, Vn.D[i]
            if (esize == 64) != q { return Ok(false); }
            set_x(cpu, rd, lane(cpu.v[rn as usize], esize, index));
        }
        _ => return Ok(false),
    }
    Ok(true)
}

fn two_reg_misc(instruction: u32, cpu: &mut Arm64Cpu) -> R<bool> {
    let q = bits(instruction, 30, 30) == 1;
    let u = bits(instruction, 29, 29);
    let size = bits(instruction, 23, 22);
    let opcode = bits(instruction, 16, 12);
    let rn = cpu.v[bits(instruction, 9, 5) as usize];
    let rd = bits(instruction, 4, 0) as usize;
    let width: u32 = if q { 128 } else { 64 };
    let mut result = 0u128;

    // Floating point forms.
    let fp_form = matches!(opcode, 0b01111 | 0b11111 | 0b11101 | 0b11011);
    if fp_form {
        let a = size >> 1;
        let esize = if size & 1 == 1 { 64 } else { 32 };
        if esize == 64 && !q { return Ok(false); }
        for i in 0..width / esize {
            let raw = lane(rn, esize, i);
            let value: u64 = if esize == 32 {
                let x = f32::from_bits(raw as u32);
                match (opcode, u, a) {
                    (0b01111, 0, 1) => x.abs().to_bits() as u64,
                    (0b01111, 1, 1) => (-x).to_bits() as u64,
                    (0b11111, 1, 1) => x.sqrt().to_bits() as u64,
                    (0b11101, 0, 0) => ((raw as u32 as i32) as f32).to_bits() as u64,
                    (0b11101, 1, 0) => (raw as u32 as f32).to_bits() as u64,
                    (0b11011, 0, 1) => (x as i32) as u32 as u64,
                    (0b11011, 1, 1) => (x as u32) as u64,
                    _ => return Ok(false),
                }
            } else {
                let x = f64::from_bits(raw);
                match (opcode, u, a) {
                    (0b01111, 0, 1) => x.abs().to_bits(),
                    (0b01111, 1, 1) => (-x).to_bits(),
                    (0b11111, 1, 1) => x.sqrt().to_bits(),
                    (0b11101, 0, 0) => ((raw as i64) as f64).to_bits(),
                    (0b11101, 1, 0) => (raw as f64).to_bits(),
                    (0b11011, 0, 1) => (x as i64) as u64,
                    (0b11011, 1, 1) => x as u64,
                    _ => return Ok(false),
                }
            };
            set_lane(&mut result, esize, i, value);
        }
        cpu.v[rd] = result;
        return Ok(true);
    }

    // Narrowing XTN/XTN2.
    if opcode == 0b10010 && u == 0 {
        if size == 3 { return Ok(false); }
        let dest_esize = 8u32 << size;
        let src_esize = dest_esize * 2;
        let lanes = 64 / dest_esize;
        let mut narrowed = 0u128;
        for i in 0..lanes {
            set_lane(&mut narrowed, dest_esize, i, lane(rn, src_esize, i));
        }
        cpu.v[rd] = if q { (cpu.v[rd] & u64::MAX as u128) | (narrowed << 64) } else { narrowed };
        return Ok(true);
    }

    let esize = 8u32 << size;
    if size == 3 && !q && !matches!(opcode, 0b00101) {
        return Ok(false);
    }
    let lanes = width / esize;
    let mask = ones(esize) as u64;

    match (opcode, u) {
        (0b00000, 0) | (0b00000, 1) | (0b00001, 0) => {
            // REV64 / REV32 / REV16: reverse elements within containers.
            let container = match (opcode, u) { (0b00000, 0) => 64, (0b00000, 1) => 32, _ => 16 };
            if esize >= container { return Ok(false); }
            let per = container / esize;
            for c in 0..width / container {
                for i in 0..per {
                    set_lane(&mut result, esize, c * per + i, lane(rn, esize, c * per + (per - 1 - i)));
                }
            }
        }
        (0b00101, 0) if size == 0 => {
            for i in 0..lanes { set_lane(&mut result, 8, i, lane(rn, 8, i).count_ones() as u64); }
        }
        (0b00101, 1) if size == 0 => result = !rn,
        (0b00101, 1) if size == 1 => {
            for i in 0..lanes { set_lane(&mut result, 8, i, (lane(rn, 8, i) as u8).reverse_bits() as u64); }
        }
        _ => {
            for i in 0..lanes {
                let x = lane(rn, esize, i);
                let s = sx(x, esize);
                let hit = |c: bool| if c { mask } else { 0 };
                let value = match (opcode, u) {
                    (0b01011, 0) => s.unsigned_abs() & mask,
                    (0b01011, 1) => (s.wrapping_neg() as u64) & mask,
                    (0b01001, 0) => hit(s == 0),
                    (0b01001, 1) => hit(s <= 0),
                    (0b01000, 0) => hit(s > 0),
                    (0b01000, 1) => hit(s >= 0),
                    (0b01010, 0) => hit(s < 0),
                    _ => return Ok(false),
                };
                set_lane(&mut result, esize, i, value);
            }
        }
    }
    cpu.v[rd] = lane_mask_for(q, result);
    Ok(true)
}

fn across_lanes(instruction: u32, cpu: &mut Arm64Cpu) -> R<bool> {
    let q = bits(instruction, 30, 30) == 1;
    let u = bits(instruction, 29, 29);
    let size = bits(instruction, 23, 22);
    let opcode = bits(instruction, 16, 12);
    let rn = cpu.v[bits(instruction, 9, 5) as usize];
    let rd = bits(instruction, 4, 0) as usize;
    let esize = 8u32 << size;
    if size == 3 || (size == 2 && !q) {
        return Ok(false);
    }
    let lanes = (if q { 128 } else { 64 }) / esize;
    let values: Vec<u64> = (0..lanes).map(|i| lane(rn, esize, i)).collect();
    let mask = ones(esize) as u64;
    let result = match (opcode, u) {
        (0b11011, 0) => values.iter().fold(0u64, |a, v| a.wrapping_add(*v)) & mask,
        // SADDLV/UADDLV: accumulate into a result of double the element size
        // (e.g. UADDLV h0, v0.8b sums 8 zero-extended bytes into a halfword).
        (0b00011, 0) => values.iter().fold(0u64, |a, v| a.wrapping_add(sx(*v, esize) as u64)) & ones(esize * 2) as u64,
        (0b00011, 1) => values.iter().fold(0u64, |a, v| a.wrapping_add(*v & mask)) & ones(esize * 2) as u64,
        (0b01010, 1) => *values.iter().max().unwrap(),
        (0b11010, 1) => *values.iter().min().unwrap(),
        (0b01010, 0) => values.iter().map(|v| sx(*v, esize)).max().unwrap() as u64 & mask,
        (0b11010, 0) => values.iter().map(|v| sx(*v, esize)).min().unwrap() as u64 & mask,
        _ => return Ok(false),
    };
    cpu.v[rd] = result as u128;
    Ok(true)
}

fn permute(instruction: u32, cpu: &mut Arm64Cpu) -> R<bool> {
    let q = bits(instruction, 30, 30) == 1;
    let size = bits(instruction, 23, 22);
    let rm = cpu.v[bits(instruction, 20, 16) as usize];
    let opcode = bits(instruction, 14, 12);
    let rn = cpu.v[bits(instruction, 9, 5) as usize];
    let rd = bits(instruction, 4, 0) as usize;
    let esize = 8u32 << size;
    if size == 3 && !q { return Ok(false); }
    let lanes = (if q { 128 } else { 64 }) / esize;
    let half = lanes / 2;
    let mut result = 0u128;
    for i in 0..lanes {
        let value = match opcode {
            0b001 => { let j = 2 * i; if j < lanes { lane(rn, esize, j) } else { lane(rm, esize, j - lanes) } } // UZP1
            0b101 => { let j = 2 * i + 1; if j < lanes { lane(rn, esize, j) } else { lane(rm, esize, j - lanes) } } // UZP2
            0b010 => if i % 2 == 0 { lane(rn, esize, i) } else { lane(rm, esize, i - 1) }, // TRN1
            0b110 => if i % 2 == 0 { lane(rn, esize, i + 1) } else { lane(rm, esize, i) }, // TRN2
            0b011 => if i % 2 == 0 { lane(rn, esize, i / 2) } else { lane(rm, esize, i / 2) }, // ZIP1
            0b111 => if i % 2 == 0 { lane(rn, esize, half + i / 2) } else { lane(rm, esize, half + i / 2) }, // ZIP2
            _ => return Ok(false),
        };
        set_lane(&mut result, esize, i, value);
    }
    cpu.v[rd] = result;
    Ok(true)
}

fn ext(instruction: u32, cpu: &mut Arm64Cpu) -> R<bool> {
    let q = bits(instruction, 30, 30) == 1;
    let rm = cpu.v[bits(instruction, 20, 16) as usize];
    let imm4 = bits(instruction, 14, 11);
    let rn = cpu.v[bits(instruction, 9, 5) as usize];
    let rd = bits(instruction, 4, 0) as usize;
    if !q && imm4 >= 8 { return Ok(false); }
    let bytes = if q { 16 } else { 8 };
    let mut joined = Vec::with_capacity(32);
    for i in 0..bytes { joined.push(lane(rn, 8, i) as u8); }
    for i in 0..bytes { joined.push(lane(rm, 8, i) as u8); }
    let mut result = 0u128;
    for i in 0..bytes {
        set_lane(&mut result, 8, i, joined[(imm4 + i) as usize] as u64);
    }
    cpu.v[rd] = result;
    Ok(true)
}

fn shift_immediate(instruction: u32, cpu: &mut Arm64Cpu) -> R<bool> {
    let q = bits(instruction, 30, 30) == 1;
    let u = bits(instruction, 29, 29);
    let immh = bits(instruction, 22, 19);
    if immh == 0 { return Ok(false); }
    let immhb = (immh << 3) | bits(instruction, 18, 16);
    let opcode = bits(instruction, 15, 11);
    let rn = cpu.v[bits(instruction, 9, 5) as usize];
    let rd = bits(instruction, 4, 0) as usize;
    let old = cpu.v[rd];
    let esize = if immh & 0b1000 != 0 { 64 } else if immh & 0b0100 != 0 { 32 } else if immh & 0b0010 != 0 { 16 } else { 8 };
    if esize == 64 && !q && !matches!(opcode, 0b10000 | 0b10100) { return Ok(false); }
    let mask = ones(esize) as u64;
    let width: u32 = if q { 128 } else { 64 };
    let lanes = width / esize;
    let right = 2 * esize - immhb;
    let left = immhb - esize;
    let mut result = 0u128;

    match opcode {
        0b00000 | 0b00010 => {
            // SSHR/USHR, SSRA/USRA
            for i in 0..lanes {
                let x = lane(rn, esize, i);
                let shifted = if u == 1 {
                    if right >= 64 { 0 } else { x >> right }
                } else {
                    (sx(x, esize) >> right.min(63)) as u64
                };
                let value = if opcode == 0b00010 { lane(old, esize, i).wrapping_add(shifted) } else { shifted };
                set_lane(&mut result, esize, i, value & mask);
            }
        }
        0b01010 => {
            // SHL (U=0) / SLI (U=1)
            for i in 0..lanes {
                let x = lane(rn, esize, i);
                let shifted = if left >= 64 { 0 } else { (x << left) & mask };
                let value = if u == 1 {
                    let keep = if left == 0 { 0 } else { ones(left.min(esize)) as u64 };
                    (lane(old, esize, i) & keep) | shifted
                } else { shifted };
                set_lane(&mut result, esize, i, value & mask);
            }
        }
        0b01000 if u == 1 => {
            // SRI
            for i in 0..lanes {
                let x = lane(rn, esize, i);
                let shifted = if right >= 64 { 0 } else { x >> right };
                let keep_mask = if right >= esize { 0 } else { mask & !(mask >> right) };
                let value = (lane(old, esize, i) & keep_mask) | shifted;
                set_lane(&mut result, esize, i, value & mask);
            }
        }
        0b10000 if u == 0 => {
            // SHRN/SHRN2 (immh selects the narrow destination size)
            if esize == 64 { return Ok(false); }
            let src_esize = esize * 2;
            let right = 2 * esize - immhb;
            let mut narrowed = 0u128;
            for i in 0..64 / esize {
                let x = lane(rn, src_esize, i);
                let v = if right >= 64 { 0 } else { x >> right };
                set_lane(&mut narrowed, esize, i, v & mask);
            }
            cpu.v[rd] = if q { (old & u64::MAX as u128) | (narrowed << 64) } else { narrowed };
            return Ok(true);
        }
        0b10100 => {
            // SSHLL/USHLL (SXTL/UXTL when shift = 0): destination lanes are 2*esize wide.
            if esize == 64 { return Ok(false); }
            let dest = esize * 2;
            let source_base = if q { 64 / esize } else { 0 };
            for i in 0..64 / esize {
                let x = lane(rn, esize, source_base + i);
                let widened = if u == 1 { x } else { sx(x, esize) as u64 };
                set_lane(&mut result, dest, i, widened << left);
            }
        }
        _ => return Ok(false),
    }
    cpu.v[rd] = lane_mask_for(q, result);
    Ok(true)
}

fn by_element(instruction: u32, cpu: &mut Arm64Cpu) -> R<bool> {
    let q = bits(instruction, 30, 30) == 1;
    let u = bits(instruction, 29, 29);
    let size = bits(instruction, 23, 22);
    let l = bits(instruction, 21, 21);
    let m = bits(instruction, 20, 20);
    let rm_low = bits(instruction, 19, 16);
    let opcode = bits(instruction, 15, 12);
    let h = bits(instruction, 11, 11);
    let rn = cpu.v[bits(instruction, 9, 5) as usize];
    let rd = bits(instruction, 4, 0) as usize;
    let old = cpu.v[rd];
    let width: u32 = if q { 128 } else { 64 };
    let mut result = 0u128;
    let fp = matches!(opcode, 0b0001 | 0b0101 | 0b1001) && size >= 2;
    if fp {
        let double = size == 3;
        let esize = if double { 64 } else { 32 };
        let (rm_index, index) = if double {
            if l == 1 || !q { return Ok(false); }
            ((m << 4) | rm_low, h)
        } else {
            ((m << 4) | rm_low, (h << 1) | l)
        };
        let element = lane(cpu.v[rm_index as usize], esize, index);
        for i in 0..width / esize {
            let x = lane(rn, esize, i);
            let acc = lane(old, esize, i);
            let value = if double {
                let (x, y, c) = (f64::from_bits(x), f64::from_bits(element), f64::from_bits(acc));
                match (opcode, u) {
                    (0b1001, 0) => (x * y).to_bits(),
                    (0b0001, 0) => x.mul_add(y, c).to_bits(),
                    (0b0101, 0) => (-x).mul_add(y, c).to_bits(),
                    _ => return Ok(false),
                }
            } else {
                let (x, y, c) = (f32::from_bits(x as u32), f32::from_bits(element as u32), f32::from_bits(acc as u32));
                (match (opcode, u) {
                    (0b1001, 0) => x * y,
                    (0b0001, 0) => x.mul_add(y, c),
                    (0b0101, 0) => (-x).mul_add(y, c),
                    _ => return Ok(false),
                }).to_bits() as u64
            };
            set_lane(&mut result, esize, i, value);
        }
        cpu.v[rd] = lane_mask_for(q, result);
        return Ok(true);
    }
    // Integer MUL / MLA / MLS by element (H or S).
    if size == 0 || size == 3 { return Ok(false); }
    let esize = 8u32 << size;
    let (rm_index, index) = if size == 1 { (rm_low, (h << 2) | (l << 1) | m) } else { ((m << 4) | rm_low, (h << 1) | l) };
    let element = lane(cpu.v[rm_index as usize], esize, index);
    let mask = ones(esize) as u64;
    for i in 0..width / esize {
        let x = lane(rn, esize, i);
        let acc = lane(old, esize, i);
        let product = x.wrapping_mul(element);
        let value = match (opcode, u) {
            (0b1000, 0) => product,
            (0b0000, 1) => acc.wrapping_add(product),
            (0b0100, 1) => acc.wrapping_sub(product),
            _ => return Ok(false),
        };
        set_lane(&mut result, esize, i, value & mask);
    }
    cpu.v[rd] = lane_mask_for(q, result);
    Ok(true)
}

fn read_element(memory: &GuestMemory, address: u64, esize: u32) -> R<u64> {
    let bytes = memory.read_bytes(address, (esize / 8) as usize)?;
    let mut value = 0u64;
    for (i, b) in bytes.iter().enumerate() { value |= (*b as u64) << (8 * i); }
    Ok(value)
}

fn write_element(memory: &mut GuestMemory, address: u64, esize: u32, value: u64) -> R<()> {
    let bytes: Vec<u8> = (0..esize / 8).map(|i| (value >> (8 * i)) as u8).collect();
    memory.write_bytes(address, &bytes)
}

fn post_index(instruction: u32, cpu: &mut Arm64Cpu, rn: u32, total_bytes: u64) {
    if instruction & 0x0080_0000 != 0 {
        let rm = bits(instruction, 20, 16);
        let step = if rm == 31 { total_bytes } else { reg_or_zero(cpu, rm) };
        let base = base_address(cpu, rn);
        set_base(cpu, rn, base.wrapping_add(step));
    }
}

fn struct_multiple(instruction: u32, cpu: &mut Arm64Cpu, memory: &mut GuestMemory) -> R<bool> {
    let q = bits(instruction, 30, 30) == 1;
    let load = bits(instruction, 22, 22) == 1;
    let opcode = bits(instruction, 15, 12);
    let size = bits(instruction, 11, 10);
    let rn = bits(instruction, 9, 5);
    let rt = bits(instruction, 4, 0);
    let (regs, interleave) = match opcode {
        0b0111 => (1, 1), 0b1010 => (2, 1), 0b0110 => (3, 1), 0b0010 => (4, 1),
        0b1000 => (2, 2), 0b0100 => (3, 3), 0b0000 => (4, 4),
        _ => return Ok(false),
    };
    let esize = 8u32 << size;
    if size == 3 && !q && interleave > 1 { return Ok(false); }
    let reg_bytes: u64 = if q { 16 } else { 8 };
    let lanes = (reg_bytes as u32 * 8) / esize;
    let ebytes = (esize / 8) as u64;
    let base = base_address(cpu, rn);
    if interleave == 1 {
        for r in 0..regs {
            let index = ((rt + r) % 32) as usize;
            let address = base.wrapping_add(r as u64 * reg_bytes);
            if load {
                let bytes = memory.read_bytes(address, reg_bytes as usize)?;
                let mut v = 0u128;
                for (i, b) in bytes.iter().enumerate() { v |= (*b as u128) << (8 * i); }
                cpu.v[index] = v;
            } else {
                let v = cpu.v[index];
                let bytes: Vec<u8> = (0..reg_bytes).map(|i| (v >> (8 * i)) as u8).collect();
                memory.write_bytes(address, &bytes)?;
            }
        }
    } else {
        let mut staged = [0u128; 4];
        if !load {
            for r in 0..interleave { staged[r as usize] = cpu.v[((rt + r) % 32) as usize]; }
        }
        for i in 0..lanes {
            for r in 0..interleave {
                let address = base.wrapping_add((i * interleave + r) as u64 * ebytes);
                if load {
                    let value = read_element(memory, address, esize)?;
                    set_lane(&mut staged[r as usize], esize, i, value);
                } else {
                    write_element(memory, address, esize, lane(staged[r as usize], esize, i))?;
                }
            }
        }
        if load {
            for r in 0..interleave { cpu.v[((rt + r) % 32) as usize] = staged[r as usize]; }
        }
    }
    post_index(instruction, cpu, rn, reg_bytes * regs as u64);
    Ok(true)
}

fn struct_single(instruction: u32, cpu: &mut Arm64Cpu, memory: &mut GuestMemory) -> R<bool> {
    let q = bits(instruction, 30, 30);
    let load = bits(instruction, 22, 22) == 1;
    let r_bit = bits(instruction, 21, 21);
    let opcode = bits(instruction, 15, 13);
    let s = bits(instruction, 12, 12);
    let size = bits(instruction, 11, 10);
    let rn = bits(instruction, 9, 5);
    let rt = bits(instruction, 4, 0) as usize;
    if r_bit != 0 { return Ok(false); } // LD2/3/4 single-structure not implemented
    let base = base_address(cpu, rn);
    if opcode == 0b110 && load && s == 0 {
        // LD1R
        let esize = 8u32 << size;
        let value = read_element(memory, base, esize)?;
        let total = if q == 1 { 128 } else { 64 };
        let mut result = 0u128;
        for i in 0..total / esize { set_lane(&mut result, esize, i, value); }
        cpu.v[rt] = result;
        post_index(instruction, cpu, rn, (esize / 8) as u64);
        return Ok(true);
    }
    let (esize, index) = match opcode {
        0b000 => (8u32, (q << 3) | (s << 2) | size),
        0b010 if size & 1 == 0 => (16u32, (q << 2) | (s << 1) | (size >> 1)),
        0b100 if size == 0 => (32u32, (q << 1) | s),
        0b100 if size == 1 && s == 0 => (64u32, q),
        _ => return Ok(false),
    };
    if load {
        let value = read_element(memory, base, esize)?;
        let mut dest = cpu.v[rt];
        set_lane(&mut dest, esize, index, value);
        cpu.v[rt] = dest;
    } else {
        write_element(memory, base, esize, lane(cpu.v[rt], esize, index))?;
    }
    post_index(instruction, cpu, rn, (esize / 8) as u64);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm64_guest::{run_aarch64, Arm64StopReason};

    const RET: u32 = 0xD65F_03C0;
    const DATA: u64 = 0x1100;

    fn machine(code: &[u32]) -> GuestMemory {
        let mut bytes = vec![0u8; 0x1000];
        for (i, word) in code.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        GuestMemory::from_bytes(0x1000, bytes).unwrap()
    }

    fn run(cpu: &mut Arm64Cpu, memory: &mut GuestMemory, code: &[u32]) {
        let mut program = code.to_vec();
        program.push(RET);
        *memory = machine(&program);
        let report = run_aarch64(cpu, memory, 0x1000, 500).expect("program should execute");
        assert_eq!(report.stop_reason, Arm64StopReason::Halted);
    }

    fn cpu() -> Arm64Cpu {
        Arm64Cpu::default()
    }

    #[test]
    fn executes_scalar_simd_forms() {
        // 0x7EA5D4C6 = fabd s6, s6, s5 — the word libunity's constructor hit on device.
        let mut c = cpu();
        let mut m = machine(&[]);
        c.v[6] = (0xDEAD_BEEFu128 << 32) | 1.0f32.to_bits() as u128;
        c.v[5] = 3.5f32.to_bits() as u128;
        run(&mut c, &mut m, &[0x7EA5_D4C6]);
        assert_eq!(f32::from_bits(c.v[6] as u32), 2.5);
        assert_eq!(c.v[6] >> 32, 0, "scalar results zero the upper bits");

        // 0x7E70D820 = faddp d0, v1.2d
        let mut c = cpu();
        let mut m = machine(&[]);
        c.v[1] = ((2.25f64.to_bits() as u128) << 64) | 1.5f64.to_bits() as u128;
        run(&mut c, &mut m, &[0x7E70_D820]);
        assert_eq!(f64::from_bits(c.v[0] as u64), 3.75);

        // 0x5E0C0420 = mov s0, v1.s[1]
        let mut c = cpu();
        let mut m = machine(&[]);
        c.v[1] = (0x1111_2222u128 << 32) | 0x3333_4444;
        c.v[0] = u128::MAX;
        run(&mut c, &mut m, &[0x5E0C_0420]);
        assert_eq!(c.v[0], 0x1111_2222);
    }

    #[test]
    fn executes_ushl_and_sshl_shift_by_register() {
        // 0x6EE14461 = ushl v1.2d, v3.2d, v1.2d — the exact word that crashed the
        // rust-chess shared constructor on device.
        let mut c = cpu();
        let mut m = machine(&[]);
        c.v[1] = (1u128 << 64) | 1;                       // Vm lanes: amount 1
        c.v[3] = ((0x0000_0000_8000_0000u128) << 64) | 0x4000_0000_0000_0000u128;
        run(&mut c, &mut m, &[0x6EE1_4461]);
        let lane0 = lane(c.v[1], 64, 0);
        let lane1 = lane(c.v[1], 64, 1);
        assert_eq!(lane0, 0x8000_0000_0000_0000); // 0x4000.. << 1 shifted out -> 0x8000..
        assert_eq!(lane1, 0x0000_0001_0000_0000);

        // 0x4E214421 = sshl v1.16b, v1.16b, v1.16b (decode-verified signed variant).
        let mut c = cpu();
        let mut m = machine(&[]);
        c.v[1] = 0x88F0_80F0; // Vn=Vm=v1: lanes 0xF0,0x80,0xF0,0x88 (all negative)
        run(&mut c, &mut m, &[0x4E21_4421]);
        assert_eq!(lane(c.v[1], 8, 0), 0xFF); // -128 shifted by amount -128 => sign fill
        assert_eq!(lane(c.v[1], 8, 1), 0xFF); // -16 shifted by amount -16 => sign fill
        assert_eq!(lane(c.v[1], 8, 2), 0xFF);
        assert_eq!(lane(c.v[1], 8, 3), 0xFF);

        // ushl with a negative lane amount performs a logical right shift.
        let mut c = cpu();
        let mut m = machine(&[]);
        c.v[1] = (0xFEu128 << 64) | 0xFF;           // Vm: lane amounts -1, -2
        c.v[3] = (0x1234_5678u128 << 64) | 0x1234_5678; // Vn: both lanes carry the value
        run(&mut c, &mut m, &[0x6EE1_4461]);
        assert_eq!(lane(c.v[1], 64, 0), 0x091A_2B3C); // 0x12345678 >> 1
        assert_eq!(lane(c.v[1], 64, 1), 0x048D_159E); // 0x12345678 >> 2
    }

    #[test]
    fn executes_sqshl_saturating_shift_by_register() {
        // 0x4E614C40 = sqshl v0.8h, v2.8h, v1.8h (size=01, Q=1, decode-verified)
        let mut c = cpu();
        let mut m = machine(&[]);
        c.v[2] = 0x7F00_7F00_0100_0100; // 16-bit lanes: 0x0100 x2, 0x7F00 x2
        c.v[1] = 0x0001_0001_0001_0001; // amounts = +1
        run(&mut c, &mut m, &[0x4E61_4C40]);
        // 0x0100 << 1 = 0x0200 fits; 0x7F00 << 1 saturates to 0x7FFF.
        let lanes = [
            lane(c.v[0], 16, 0), lane(c.v[0], 16, 1),
            lane(c.v[0], 16, 2), lane(c.v[0], 16, 3),
        ];
        assert_eq!(lanes, [0x0200, 0x0200, 0x7FFF, 0x7FFF]);
    }

    fn v4s(a: u32, b: u32, c: u32, d: u32) -> u128 {
        (a as u128) | ((b as u128) << 32) | ((c as u128) << 64) | ((d as u128) << 96)
    }

    #[test]
    fn movi_zero_and_orr_move_from_device_logs() {
        // 0x6f00e400 = movi v0.2d,#0 ; 0x4ea11c28 = orr v8.16b,v1.16b,v1.16b
        let mut c = cpu();
        c.v[0] = u128::MAX;
        c.v[1] = 0x1234_5678_9abc_def0_1122_3344_5566_7788;
        let mut m = machine(&[]);
        run(&mut c, &mut m, &[0x6f00_e400, 0x4ea1_1c28]);
        assert_eq!(c.v[0], 0);
        assert_eq!(c.v[8], 0x1234_5678_9abc_def0_1122_3344_5566_7788);
    }

    #[test]
    fn movi_bytes_and_add_sub_lanes() {
        let mut c = cpu();
        let mut m = machine(&[]);
        // movi v0.16b,#0xff ; add v3.4s,v1.4s,v2.4s ; sub v4.4s,v1.4s,v2.4s
        c.v[1] = v4s(1, 2, 3, 0xFFFF_FFFF);
        c.v[2] = v4s(10, 20, 30, 1);
        run(&mut c, &mut m, &[0x4f07_e7e0, 0x4ea2_8423, 0x6ea2_8424]);
        assert_eq!(c.v[0], u128::MAX);
        assert_eq!(c.v[3], v4s(11, 22, 33, 0));
        assert_eq!(c.v[4], v4s(0xFFFF_FFF7, 0xFFFF_FFEE, 0xFFFF_FFE5, 0xFFFF_FFFE));
    }

    #[test]
    fn fp_lanes_fadd_fmla_and_fmul_by_element() {
        let f = |a: f32, b: f32, c: f32, d: f32| v4s(a.to_bits(), b.to_bits(), c.to_bits(), d.to_bits());
        let mut c = cpu();
        let mut m = machine(&[]);
        c.v[1] = f(1.0, 2.0, 3.0, 4.0);
        c.v[2] = f(0.5, 0.5, 0.5, 2.0);
        c.v[5] = f(1.0, 1.0, 1.0, 1.0);
        // fadd v0.4s,v1.4s,v2.4s ; fmla v5.4s,v1.4s,v2.4s ; fmul v6.4s,v1.4s,v2.s[3]
        run(&mut c, &mut m, &[0x4e22_d420, 0x4e22_cc25, 0x4fa2_9826]);
        assert_eq!(c.v[0], f(1.5, 2.5, 3.5, 6.0));
        assert_eq!(c.v[5], f(1.5, 2.0, 2.5, 9.0));
        assert_eq!(c.v[6], f(2.0, 4.0, 6.0, 8.0));
    }

    #[test]
    fn dup_umov_and_ins() {
        let mut c = cpu();
        let mut m = machine(&[]);
        c.x[1] = 0xDEAD_BEEF;
        // dup v0.4s,w1 ; umov w2,v0.s[1] ; ins v7.s[2], w1
        run(&mut c, &mut m, &[0x4e04_0c20, 0x0e0c_3c02, 0x4e14_1c27]);
        assert_eq!(c.v[0], v4s(0xDEAD_BEEF, 0xDEAD_BEEF, 0xDEAD_BEEF, 0xDEAD_BEEF));
        assert_eq!(c.x[2], 0xDEAD_BEEF);
        assert_eq!(c.v[7], v4s(0, 0, 0xDEAD_BEEF, 0));
    }

    #[test]
    fn ld1_st1_with_post_index_round_trip() {
        let mut c = cpu();
        let mut m = machine(&[]);
        c.x[0] = DATA;
        c.x[1] = DATA + 0x100;
        // ld1 {v0.16b,v1.16b},[x0],#32 ; st1 {v0.16b,v1.16b},[x1],#32
        let mut program = vec![0x4cdf_a000u32, 0x4c9f_a020];
        program.push(RET);
        m = machine(&program);
        for i in 0..32u8 { m.write_u8(DATA + i as u64, i + 1).unwrap(); }
        run_aarch64(&mut c, &mut m, 0x1000, 100).unwrap();
        assert_eq!(c.x[0], DATA + 32);
        assert_eq!(c.x[1], DATA + 0x100 + 32);
        for i in 0..32u8 {
            assert_eq!(m.read_u8(DATA + 0x100 + i as u64).unwrap(), i + 1);
        }
    }

    #[test]
    fn cnt_addv_ushr_and_zip() {
        let mut c = cpu();
        let mut m = machine(&[]);
        c.v[1] = v4s(0xFF, 0x0F, 0x01, 0);
        c.v[2] = v4s(0x1000, 0x2000, 0x3000, 0x4000);
        c.v[3] = v4s(1, 2, 3, 4);
        c.v[4] = v4s(5, 6, 7, 8);
        // cnt v0.16b,v1.16b ; addv b5,v0.16b ; ushr v6.4s,v2.4s,#4 ; zip1 v7.4s,v3.4s,v4.4s
        run(&mut c, &mut m, &[0x4e20_5820, 0x4e31_b805, 0x6f3c_0446, 0x4e84_3867]);
        assert_eq!(c.v[5], 8 + 4 + 1);
        assert_eq!(c.v[6], v4s(0x100, 0x200, 0x300, 0x400));
        assert_eq!(c.v[7], v4s(1, 5, 2, 6));
    }

    #[test]
    fn saddlv_and_uaddlv_accumulate_into_double_width() {
        // UADDLV H0, V0.8B (0x2E303800 — the libunity JNI_OnLoad encoding) and
        // SADDLV H1, V0.8B: byte lanes summed into a 16-bit halfword result.
        let mut c = cpu();
        let mut m = machine(&[]);
        // Eight byte lanes: 1,2,3,4,5,6,7,8 -> 36.
        c.v[0] = 0x0807_0605_0403_0201u128;
        run(&mut c, &mut m, &[0x2E30_3800, 0x0E30_3801]);
        assert_eq!(c.v[0] as u64 & 0xFFFF, 36, "UADDLV sums zero-extended bytes into a halfword");
        assert_eq!(c.v[1] as u64 & 0xFFFF, 36, "SADDLV matches for non-negative lanes");
        // Signed accumulation: 0xFF (-1) x8 -> -8, seen as 0xFFF8 in 16 bits.
        let mut s = cpu();
        let mut sm = machine(&[]);
        s.v[0] = 0xFFFF_FFFF_FFFF_FFFFu128;
        run(&mut s, &mut sm, &[0x0E30_3802]);
        assert_eq!(s.v[2] as u64 & 0xFFFF, 0xFFF8, "SADDLV sign-extends lanes");
    }

    #[test]
    #[test]
    fn unsupported_vector_form_stays_unsupported() {
        let mut c = cpu();
        let mut m = machine(&[0x0000_0000]);
        assert_eq!(execute_neon(0xFFFF_FFFF, &mut c, &mut m), Ok(false));
    }
}

/// Runs the vector implementation on a 128-bit view and keeps only lane 0 (zeroing the rest),
/// which is exactly the architectural behaviour of the scalar form of lane-wise operations.
fn scalar_via_vector(
    instruction: u32,
    cpu: &mut Arm64Cpu,
    esize: u32,
    run: fn(u32, &mut Arm64Cpu) -> R<bool>,
) -> R<bool> {
    let vector_form = (instruction & !0x1000_0000 & !0x4000_0000) | 0x4000_0000;
    let rd = bits(instruction, 4, 0) as usize;
    let handled = run(vector_form, cpu)?;
    if handled {
        cpu.v[rd] &= ones(esize);
    }
    Ok(handled)
}

fn scalar_simd(instruction: u32, cpu: &mut Arm64Cpu) -> R<bool> {
    let u = bits(instruction, 29, 29);
    let size = bits(instruction, 23, 22);
    let rd = bits(instruction, 4, 0) as usize;
    let rn = bits(instruction, 9, 5) as usize;
    // Scalar three-same.
    if instruction & 0xDF20_0400 == 0x5E20_0400 {
        let opcode = bits(instruction, 15, 11);
        let esize = if opcode >= 0b11000 { if size & 1 == 1 { 64 } else { 32 } } else { 8 << size };
        return scalar_via_vector(instruction, cpu, esize, three_same);
    }
    // Scalar two-register miscellaneous (whitelist of lane-wise operations).
    if instruction & 0xDF3E_0C00 == 0x5E20_0800 {
        let opcode = bits(instruction, 16, 12);
        if matches!(opcode, 0b01000 | 0b01001 | 0b01010 | 0b01011 | 0b01100 | 0b01101 | 0b01110 | 0b11011 | 0b11101) {
            let esize = if opcode >= 0b01100 { if size & 1 == 1 { 64 } else { 32 } } else { 8 << size };
            return scalar_via_vector(instruction, cpu, esize, two_reg_misc);
        }
        return Ok(false);
    }
    // Scalar pairwise: ADDP Dd, Vn.2D and FADDP Sd/Dd, Vn.2S/2D.
    if instruction & 0xDF3E_0C00 == 0x5E30_0800 {
        let opcode = bits(instruction, 16, 12);
        let v = cpu.v[rn];
        if opcode == 0b11011 && u == 0 && size == 3 {
            cpu.v[rd] = (lane(v, 64, 0).wrapping_add(lane(v, 64, 1))) as u128;
            return Ok(true);
        }
        if opcode == 0b01101 && u == 1 {
            if size & 1 == 1 {
                let sum = f64::from_bits(lane(v, 64, 0)) + f64::from_bits(lane(v, 64, 1));
                cpu.v[rd] = sum.to_bits() as u128;
            } else {
                let sum = f32::from_bits(lane(v, 32, 0) as u32) + f32::from_bits(lane(v, 32, 1) as u32);
                cpu.v[rd] = sum.to_bits() as u128;
            }
            return Ok(true);
        }
        return Ok(false);
    }
    // Scalar copy: DUP Bd/Hd/Sd/Dd, Vn.T[index].
    if instruction & 0xDFE0_8400 == 0x5E00_0400 && bits(instruction, 14, 11) == 0 {
        let imm5 = bits(instruction, 20, 16);
        if imm5 & 0xF == 0 && imm5 != 0b10000 { return Ok(false); }
        let k = imm5.trailing_zeros();
        if k > 3 { return Ok(false); }
        let esize = 8u32 << k;
        let index = imm5 >> (k + 1);
        let value = lane(cpu.v[rn], esize, index);
        cpu.v[rd] = value as u128;
        return Ok(true);
    }
    // Scalar by-element: FMUL / FMLA / FMLS (and FMULX is left unsupported).
    if instruction & 0xDF00_0400 == 0x5F00_0000 {
        let opcode = bits(instruction, 15, 12);
        if matches!(opcode, 0b1001 | 0b0001 | 0b0101) && size >= 2 {
            let esize = if size & 1 == 1 { 64 } else { 32 };
            return scalar_via_vector(instruction, cpu, esize, by_element);
        }
        return Ok(false);
    }
    // Scalar shift by immediate on a 64-bit element: SSHR/USHR/SSRA/USRA/SHL/SLI/SRI.
    if instruction & 0xDF80_0400 == 0x5F00_0400 && bits(instruction, 22, 19) & 0x8 != 0 {
        return scalar_via_vector(instruction, cpu, 64, shift_immediate);
    }
    Ok(false)
}
