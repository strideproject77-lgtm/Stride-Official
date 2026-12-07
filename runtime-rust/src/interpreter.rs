//! Dalvik bytecode interpreter for Stride ART emulation.

use crate::types::{DexResult, DexError, RegisterFile};
use crate::heap::ManagedHeap;
use crate::hierarchy::ClassHierarchy;
use crate::jni::JniEnv;
use crate::exceptions::RuntimeStackTrace;

pub struct ArtVm {
    registers: RegisterFile,
    pc: usize,
    instruction_count: usize,
    max_instructions: usize,
}

impl ArtVm {
    pub fn new(register_count: usize, max_instructions: usize) -> Self {
        Self {
            registers: RegisterFile::new(register_count),
            pc: 0,
            instruction_count: 0,
            max_instructions,
        }
    }

    pub fn step(&mut self, bytecode: &[u16]) -> DexResult<bool> {
        if self.pc >= bytecode.len() {
            return Ok(false);
        }

        if self.instruction_count >= self.max_instructions {
            return Err(DexError::RuntimeError("instruction budget exceeded".into()));
        }

        self.instruction_count += 1;
        let op = bytecode[self.pc];
        let opcode = (op & 0xff) as u8;

        match opcode {
            0x00 => {
                // nop
                self.pc += 1;
            }
            0x0e => {
                // return-void
                self.pc += 1;
                return Ok(false);
            }
            _ => {
                return Err(DexError::RuntimeError(format!("unsupported opcode: 0x{:02x}", opcode)));
            }
        }

        Ok(true)
    }

    pub fn execute(&mut self, bytecode: &[u16]) -> DexResult<()> {
        while self.step(bytecode)? {}
        Ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_nop_and_return()
    {
        let mut vm = ArtVm::new(4, 100);
        let bytecode = vec![0x0000, 0x000e];
        vm.execute(&bytecode).unwrap();
        assert_eq!(vm.instruction_count, 2);
    }
}
