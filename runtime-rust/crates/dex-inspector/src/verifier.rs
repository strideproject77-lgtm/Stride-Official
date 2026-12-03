use std::collections::{HashMap, HashSet, VecDeque};

use crate::{decode_instructions, DecodedInstruction, InstructionKind};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifyError {
    Decode(String),
    EmptyMethod,
    InvalidEntryPoint,
    InvalidFallthrough { pc: usize },
    InvalidBranch { pc: usize, target: usize },
    InvalidPayload { pc: usize },
    InvalidSwitchTarget { pc: usize, target: usize },
    InvalidReturn { pc: usize, opcode: u8, return_type: String },
    InvalidMoveResult { pc: usize },
    InvalidMoveException { pc: usize },
    InvalidTryHandler { pc: usize },
    InvalidInstructionBoundary { pc: usize },
    InvalidPrototype,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationReport {
    pub instruction_count: usize,
    pub reachable_instruction_count: usize,
    pub branch_count: usize,
    pub switch_count: usize,
    pub maximum_successor_count: usize,
}

fn read_s32(units: &[u16], pc: usize) -> Option<i32> {
    let low = u32::from(*units.get(pc)?);
    let high = u32::from(*units.get(pc.checked_add(1)?)?);
    Some(((high << 16) | low) as i32)
}

fn instruction_map(decoded: &[DecodedInstruction]) -> HashMap<usize, DecodedInstruction> {
    decoded.iter()
        .map(|instruction| (instruction.code_unit_offset, instruction.clone()))
        .collect()
}

fn is_terminal(opcode: u8) -> bool {
    matches!(opcode, 0x0e..=0x11 | 0x27)
}

fn is_invoke(opcode: u8) -> bool {
    matches!(opcode, 0x6e..=0x72 | 0x74..=0x78 | 0xfa..=0xfd)
}

/// DEX move-result may consume a method return value or the array produced by
/// filled-new-array / filled-new-array-range. Those array instructions are not
/// method invokes, but they are valid producers for move-result-object.
fn is_result_producer(opcode: u8) -> bool {
    is_invoke(opcode) || matches!(opcode, 0x24 | 0x25)
}

fn parse_type_descriptor(bytes: &[u8], cursor: &mut usize, allow_void: bool) -> bool {
    let Some(&first) = bytes.get(*cursor) else { return false; };
    match first {
        b'V' if allow_void => {
            *cursor += 1;
            true
        }
        b'Z' | b'B' | b'C' | b'S' | b'I' | b'J' | b'F' | b'D' => {
            *cursor += 1;
            true
        }
        b'L' => {
            let start = *cursor + 1;
            let Some(relative_end) = bytes.get(start..).and_then(|tail| tail.iter().position(|b| *b == b';')) else {
                return false;
            };
            let end = start + relative_end;
            if end == start || bytes[start..end].iter().any(|b| matches!(*b, b'.' | b'[' | b'(' | b')')) {
                return false;
            }
            *cursor = end + 1;
            true
        }
        b'[' => {
            let mut dimensions = 0usize;
            while bytes.get(*cursor) == Some(&b'[') {
                dimensions += 1;
                *cursor += 1;
                if dimensions > 255 { return false; }
            }
            parse_type_descriptor(bytes, cursor, false)
        }
        _ => false,
    }
}

fn validate_prototype(prototype: &str) -> Result<&str, VerifyError> {
    let bytes = prototype.as_bytes();
    if bytes.first() != Some(&b'(') {
        return Err(VerifyError::InvalidPrototype);
    }
    let mut cursor = 1usize;
    while bytes.get(cursor) != Some(&b')') {
        if !parse_type_descriptor(bytes, &mut cursor, false) {
            return Err(VerifyError::InvalidPrototype);
        }
    }
    cursor += 1;
    let return_start = cursor;
    if !parse_type_descriptor(bytes, &mut cursor, true) || cursor != bytes.len() {
        return Err(VerifyError::InvalidPrototype);
    }
    Ok(&prototype[return_start..])
}

fn validate_return(opcode: u8, return_type: &str, pc: usize) -> Result<(), VerifyError> {
    let valid = match opcode {
        0x0e => return_type == "V",
        0x0f => matches!(return_type, "Z" | "B" | "C" | "S" | "I" | "F"),
        0x10 => matches!(return_type, "J" | "D"),
        0x11 => return_type.starts_with('L') || return_type.starts_with('['),
        _ => true,
    };
    if valid {
        Ok(())
    } else {
        Err(VerifyError::InvalidReturn {
            pc,
            opcode,
            return_type: return_type.to_owned(),
        })
    }
}

fn branch_target(
    units: &[u16],
    instruction: &DecodedInstruction,
) -> Result<Option<usize>, VerifyError> {
    let pc = instruction.code_unit_offset;
    let delta = match instruction.opcode {
        0x28 => Some(((units.get(pc).copied().unwrap_or(0) >> 8) as u8 as i8) as i32),
        0x29 | 0x32..=0x3d => {
            Some(i32::from(*units.get(pc + 1).ok_or(VerifyError::InvalidBranch {
                pc, target: usize::MAX,
            })? as i16))
        }
        0x2a | 0x26 | 0x2b | 0x2c => Some(read_s32(units, pc + 1).ok_or(
            VerifyError::InvalidBranch { pc, target: usize::MAX },
        )?),
        _ => None,
    };
    match delta {
        Some(delta) => {
            let target = (pc as i64)
                .checked_add(i64::from(delta))
                .filter(|value| *value >= 0)
                .and_then(|value| usize::try_from(value).ok())
                .ok_or(VerifyError::InvalidBranch { pc, target: usize::MAX })?;
            Ok(Some(target))
        }
        None => Ok(None),
    }
}

fn switch_targets(
    units: &[u16],
    switch_pc: usize,
    payload_pc: usize,
    kind: InstructionKind,
    boundaries: &HashSet<usize>,
) -> Result<Vec<usize>, VerifyError> {
    let count = usize::from(*units.get(payload_pc + 1)
        .ok_or(VerifyError::InvalidPayload { pc: payload_pc })?);
    let target_start = match kind {
        InstructionKind::PackedSwitchPayload => payload_pc.checked_add(4),
        // Sparse payload contains count 32-bit keys before count 32-bit targets.
        InstructionKind::SparseSwitchPayload => count.checked_mul(2)
            .and_then(|key_units| payload_pc.checked_add(2)?.checked_add(key_units)),
        _ => return Err(VerifyError::InvalidPayload { pc: payload_pc }),
    }.ok_or(VerifyError::InvalidPayload { pc: payload_pc })?;

    let mut targets = Vec::with_capacity(count);
    for index in 0..count {
        let offset = target_start.checked_add(index.checked_mul(2)
            .ok_or(VerifyError::InvalidPayload { pc: payload_pc })?)
            .ok_or(VerifyError::InvalidPayload { pc: payload_pc })?;
        let delta = read_s32(units, offset)
            .ok_or(VerifyError::InvalidPayload { pc: payload_pc })?;
        let target = (switch_pc as i64)
            .checked_add(i64::from(delta))
            .filter(|value| *value >= 0)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or(VerifyError::InvalidSwitchTarget { pc: switch_pc, target: usize::MAX })?;
        if !boundaries.contains(&target) {
            return Err(VerifyError::InvalidSwitchTarget { pc: switch_pc, target });
        }
        targets.push(target);
    }
    Ok(targets)
}

/// Structural DEX method verification. This is not a replacement for ART's
/// register type-state, monitor-state, or uninitialized-reference verifier.
pub fn verify_method(
    code_units: &[u16],
    registers_size: u16,
    ins_size: u16,
    _access_flags: u32,
    prototype: &str,
    try_handler_pcs: &[usize],
) -> Result<VerificationReport, VerifyError> {
    if code_units.is_empty() {
        return Err(VerifyError::EmptyMethod);
    }
    if ins_size > registers_size {
        return Err(VerifyError::InvalidEntryPoint);
    }
    let return_type = validate_prototype(prototype)?;
    let bytes: Vec<u8> = code_units.iter().flat_map(|word| word.to_le_bytes()).collect();
    let decoded = decode_instructions(&bytes)
        .map_err(|error| VerifyError::Decode(format!("{:?}", error)))?;
    let instructions = instruction_map(&decoded);
    let boundaries: HashSet<usize> = decoded.iter()
        .filter(|instruction| instruction.kind == InstructionKind::Opcode)
        .map(|instruction| instruction.code_unit_offset)
        .collect();

    if !boundaries.contains(&0) {
        return Err(VerifyError::InvalidEntryPoint);
    }

    let mut payload_for_switch = HashMap::new();
    let mut branch_count = 0usize;
    let mut switch_count = 0usize;

    for instruction in &decoded {
        if instruction.kind != InstructionKind::Opcode {
            continue;
        }
        let pc = instruction.code_unit_offset;
        let opcode = instruction.opcode;

        if matches!(opcode, 0x0e..=0x11) {
            validate_return(opcode, return_type, pc)?;
        }

        if matches!(opcode, 0x0a..=0x0c) {
            let previous = decoded.iter().rev().find(|candidate| {
                candidate.kind == InstructionKind::Opcode
                    && candidate.code_unit_offset + candidate.width == pc
            });
            let valid_producer = previous.is_some_and(|candidate| {
                if matches!(candidate.opcode, 0x24 | 0x25) {
                    opcode == 0x0c
                } else {
                    is_result_producer(candidate.opcode)
                }
            });
            if !valid_producer {
                return Err(VerifyError::InvalidMoveResult { pc });
            }
        }

        if opcode == 0x0d && !try_handler_pcs.contains(&pc) {
            return Err(VerifyError::InvalidMoveException { pc });
        }

        if matches!(opcode, 0x26 | 0x2b | 0x2c) {
            let payload_pc = branch_target(code_units, instruction)?
                .ok_or(VerifyError::InvalidPayload { pc })?;
            let expected = match opcode {
                0x2b => InstructionKind::PackedSwitchPayload,
                0x2c => InstructionKind::SparseSwitchPayload,
                _ => InstructionKind::ArrayDataPayload,
            };
            let payload = instructions.get(&payload_pc);
            if !payload.is_some_and(|item| item.kind == expected) {
                return Err(VerifyError::InvalidPayload { pc });
            }
            if payload_pc % 2 != 0 {
                return Err(VerifyError::InvalidPayload { pc });
            }
            payload_for_switch.insert(pc, payload_pc);
            if matches!(opcode, 0x2b | 0x2c) {
                switch_count += 1;
            }
        }

        if matches!(opcode, 0x28..=0x2a | 0x32..=0x3d) {
            let target = branch_target(code_units, instruction)?
                .ok_or(VerifyError::InvalidBranch { pc, target: usize::MAX })?;
            if !boundaries.contains(&target) {
                return Err(VerifyError::InvalidBranch { pc, target });
            }
            branch_count += 1;
        }
    }

    for &handler_pc in try_handler_pcs {
        if !boundaries.contains(&handler_pc) {
            return Err(VerifyError::InvalidTryHandler { pc: handler_pc });
        }
    }

    let mut queue = VecDeque::from([0usize]);
    let mut visited = HashSet::new();
    let mut maximum_successors = 0usize;

    while let Some(pc) = queue.pop_front() {
        if !visited.insert(pc) {
            continue;
        }
        let instruction = instructions.get(&pc)
            .ok_or(VerifyError::InvalidInstructionBoundary { pc })?;
        if instruction.kind != InstructionKind::Opcode {
            return Err(VerifyError::InvalidInstructionBoundary { pc });
        }

        let opcode = instruction.opcode;
        if is_terminal(opcode) {
            continue;
        }
        let next = pc.checked_add(instruction.width)
            .ok_or(VerifyError::InvalidFallthrough { pc })?;
        let mut successors = Vec::with_capacity(4);

        match opcode {
            0x28..=0x2a => {
                let target = branch_target(code_units, instruction)?
                    .ok_or(VerifyError::InvalidBranch { pc, target: usize::MAX })?;
                // goto, goto/16 and goto/32 are all unconditional: control never
                // falls through to the next code unit (often a switch payload).
                successors.push(target);
            }
            0x32..=0x3d => {
                let target = branch_target(code_units, instruction)?
                    .ok_or(VerifyError::InvalidBranch { pc, target: usize::MAX })?;
                successors.push(target);
                successors.push(next);
            }
            0x2b | 0x2c => {
                let payload_pc = *payload_for_switch.get(&pc)
                    .ok_or(VerifyError::InvalidPayload { pc })?;
                let kind = instructions.get(&payload_pc)
                    .ok_or(VerifyError::InvalidPayload { pc })?.kind;
                successors.extend(switch_targets(code_units, pc, payload_pc, kind, &boundaries)?);
                successors.push(next);
            }
            _ => successors.push(next),
        }

        maximum_successors = maximum_successors.max(successors.len());
        for target in successors {
            if !boundaries.contains(&target) {
                return Err(VerifyError::InvalidFallthrough { pc });
            }
            queue.push_back(target);
        }
    }

    Ok(VerificationReport {
        instruction_count: boundaries.len(),
        reachable_instruction_count: visited.len(),
        branch_count,
        switch_count,
        maximum_successor_count: maximum_successors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(values: &[u16]) -> Vec<u16> { values.to_vec() }

    #[test]
    fn goto_16_and_goto_32_do_not_fall_through_into_payload_or_end_of_method() {
        // goto/16 +3 ; (skipped) packed-switch payload ; return-void
        let code = words(&[0x0029, 0x0006, 0x0100, 0x0000, 0, 0, 0x000e]);
        assert!(verify_method(&code, 1, 0, 0x0008, "()V", &[]).is_ok(), "goto/16 before a payload");
        // goto/32 over a spare unit, then return-void
        let code = words(&[0x002a, 0x0003, 0x0000, 0x0000, 0x000e]);
        assert!(verify_method(&code, 1, 0, 0x0008, "()V", &[]).is_ok(), "goto/32 before dead code");
        // A conditional branch still falls through, so it must not end the method.
        let code = words(&[0x0038, 0x0002]);
        assert!(matches!(verify_method(&code, 1, 0, 0x0008, "()V", &[]), Err(_)));
    }

    #[test]
    fn accepts_simple_void_method() {
        assert!(verify_method(&words(&[0x000e]), 0, 0, 0x0008, "()V", &[]).is_ok());
    }

    #[test]
    fn rejects_void_return_from_integer_method() {
        assert!(matches!(
            verify_method(&words(&[0x000e]), 0, 0, 0x0008, "()I", &[]),
            Err(VerifyError::InvalidReturn { .. })
        ));
    }

    #[test]
    fn accepts_integer_return() {
        assert!(verify_method(&words(&[0x0012, 0x000f]), 1, 0, 0x0008, "()I", &[]).is_ok());
    }

    #[test]
    fn accepts_move_result_object_after_filled_new_array() {
        // filled-new-array v0; move-result-object v0; return-void
        let code = words(&[0x0024, 0x0000, 0x0000, 0x000c, 0x000e]);
        assert!(verify_method(&code, 1, 0, 0x0008, "()V", &[]).is_ok());
    }

    #[test]
    fn accepts_move_result_object_after_filled_new_array_range() {
        // filled-new-array/range {v0 .. v0}; move-result-object v0; return-void
        let code = words(&[0x0025, 0x0000, 0x0000, 0x000c, 0x000e]);
        assert!(verify_method(&code, 1, 0, 0x0008, "()V", &[]).is_ok());
    }

    #[test]
    fn rejects_primitive_move_result_after_filled_new_array() {
        // filled-new-array only produces an object reference.
        let code = words(&[0x0024, 0x0000, 0x0000, 0x000a, 0x000e]);
        assert!(matches!(
            verify_method(&code, 1, 0, 0x0008, "()V", &[]),
            Err(VerifyError::InvalidMoveResult { .. })
        ));
    }

    #[test]
    fn rejects_move_result_without_invoke() {
        assert!(matches!(
            verify_method(&words(&[0x000a, 0x000e]), 1, 0, 0x0008, "()V", &[]),
            Err(VerifyError::InvalidMoveResult { .. })
        ));
    }

    #[test]
    fn rejects_invalid_method_prototype() {
        assert_eq!(
            verify_method(&words(&[0x000e]), 0, 0, 0x0008, "(V)V", &[]),
            Err(VerifyError::InvalidPrototype)
        );
        assert_eq!(
            verify_method(&words(&[0x000e]), 0, 0, 0x0008, "()Lmissing", &[]),
            Err(VerifyError::InvalidPrototype)
        );
    }

    #[test]
    fn rejects_invalid_handler_entry() {
        assert!(matches!(
            verify_method(&words(&[0x000e]), 0, 0, 0x0008, "()V", &[4]),
            Err(VerifyError::InvalidTryHandler { .. })
        ));
    }

    #[test]
    fn computes_reachable_control_flow() {
        // goto +2; return-void; return-void
        let report = verify_method(
            &words(&[0x0228, 0x000e, 0x000e]), 0, 0, 0x0008, "()V", &[],
        ).unwrap();
        assert_eq!(report.reachable_instruction_count, 2);
    }

    #[test]
    fn validates_packed_switch_destinations() {
        // switch at 0 -> payload at 4; default and case both reach return at 3.
        let code = words(&[
            0x002b, 0x0004, 0x0000, 0x000e,
            0x0100, 0x0001, 0x0000, 0x0000, 0x0003, 0x0000,
        ]);
        let report = verify_method(&code, 1, 0, 0x0008, "()V", &[]).unwrap();
        assert_eq!(report.switch_count, 1);
    }

    #[test]
    fn validates_sparse_switch_target_table_extent() {
        // sparse payload: ident, size, one 32-bit key, one 32-bit target.
        let code = words(&[
            0x002c, 0x0004, 0x0000, 0x000e,
            0x0200, 0x0001, 0x0000, 0x0000, 0x0003, 0x0000,
        ]);
        let report = verify_method(&code, 1, 0, 0x0008, "()V", &[]).unwrap();
        assert_eq!(report.switch_count, 1);
    }

    #[test]
    fn rejects_switch_target_inside_instruction_operand() {
        let code = words(&[
            0x002b, 0x0004, 0x0000, 0x000e,
            0x0100, 0x0001, 0x0000, 0x0000, 0x0002, 0x0000,
        ]);
        assert!(matches!(
            verify_method(&code, 1, 0, 0x0008, "()V", &[]),
            Err(VerifyError::InvalidSwitchTarget { .. })
        ));
    }
}
