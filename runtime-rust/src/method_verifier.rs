//! DEX method verification and instruction-stream bounds checker for Stride.

use crate::classes::{ClassInventory, EncodedMethod};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerificationError {
    InvalidInstructionLength(usize),
    UnknownOpcode(u8),
    RegisterOutOfBounds { reg: u16, max: u16 },
    InvalidRegisterPair(u16),
    InvalidTryCatchRange { start: u16, end: u16, code_len: u16 },
    HandlerOffsetOutOfBounds { offset: u16, code_len: u16 },
    InvalidMethodReference(u16),
    InvalidFieldReference(u16),
    ArgumentWidthMismatch { expected: usize, found: usize },
}

pub struct MethodVerifier;

impl MethodVerifier {
    pub fn verify_method_code(method: &EncodedMethod, code_bytes: &[u8], inventory: &ClassInventory) -> Result<(), VerificationError> {
        let code_len = code_bytes.len();
        let mut pc = 0;

        while pc < code_len {
            if pc + 1 > code_len {
                return Err(VerificationError::InvalidInstructionLength(pc));
            }
            let opcode = code_bytes[pc];

            // Decode instruction size in 16-bit code units
            let units = match opcode {
                0x00 => 1, // nop
                0x01 => 1, // move
                0x02 => 2, // move/from16
                0x03 => 3, // move/16
                0x04 => 1, // move-wide
                0x05 => 2, // move-wide/from16
                0x06 => 3, // move-wide/16
                0x07 => 1, // move-object
                0x08 => 2, // move-object/from16
                0x09 => 3, // move-object/16
                0x0a => 1, // move-result
                0x0b => 1, // move-result-wide
                0x0c => 1, // move-result-object
                0x0d => 1, // move-exception
                0x0e => 1, // return-void
                0x0f => 1, // return
                0x10 => 1, // return-wide
                0x11 => 1, // return-object
                0x12 => 1, // const/4
                0x13 => 2, // const/16
                0x14 => 3, // const
                0x15 => 2, // const/high16
                0x16 => 2, // const-wide/16
                0x17 => 3, // const-wide/32
                0x18 => 4, // const-wide
                0x19 => 2, // const-wide/high16
                0x1a => 2, // const-string
                0x1b => 3, // const-string/jumbo
                0x1c => 2, // const-class
                0x1d => 1, // monitor-enter
                0x1e => 1, // monitor-exit
                0x1f => 2, // check-cast
                0x20 => 2, // instanceof
                0x21 => 2, // array-length
                0x22 => 2, // new-instance
                0x23 => 3, // new-array
                0x24 => 3, // filled-new-array
                0x25 => 3, // filled-new-array/range
                0x26 => 3, // fill-array-data
                0x27 => 1, // athrow
                0x28 => 1, // goto
                0x29 => 2, // goto/16
                0x2a => 3, // goto/32
                0x2b => 3, // packed-switch
                0x2c => 3, // sparse-switch
                0x2d..=0x31 => 2, // cmpl/cmpg/cmp-long
                0x32..=0x37 => 2, // if-test
                0x38..=0x3d => 2, // if-testz
                0x52..=0x58 => 2, // iget/iput
                0x59..=0x5f => 2, // sget/sput
                0x6e..=0x72 => 3, // invoke-virtual/super/direct/static/interface
                0x74..=0x78 => 3, // invoke-.../range
                _ => {
                    // Basic arithmetic and unary operators
                    if (0x90..=0xcf).contains(&opcode) {
                        1
                    } else {
                        return Err(VerificationError::UnknownOpcode(opcode));
                    }
                }
            };

            let byte_len = units * 2;
            if pc + byte_len > code_len {
                return Err(VerificationError::InvalidInstructionLength(pc));
            }

            pc += byte_len;
        }

        Ok(
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty_code_verification() {
        let method = EncodedMethod {
            method_idx: 0,
            access_flags: 0,
            name: "test".to_string(),
            descriptor: "()V".to_string(),
            code_offset: 0,
        };
        let inventory = ClassInventory::new();
        assert!(MethodVerifier::verify_method_code(&method, &[], &inventory).is_ok());
    }

    #[test]
    fn test_unknown_opcode_rejection() {
        let method = EncodedMethod {
            method_idx: 0,
            access_flags: 0,
            name: "test".to_string(),
            descriptor: "()V".to_string(),
            code_offset: 0,
        };
        let inventory = ClassInventory::new();
        let invalid_code = vec![0xFF, 0x00];
        assert_eq!(
            MethodVerifier::verify_method_code(&method, &invalid_code, &inventory),
            Err(VerificationError::UnknownOpcode(0xFF))
        );
    }
}
