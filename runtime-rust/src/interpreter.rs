use crate::types::{DexResult, DexError, RegisterFile};
use crate::hierarchy::ClassHierarchy;
use crate::heap::ManagedHeap;
use crate::jni::JniEnv;
use crate::exceptions::{RuntimeStackTrace, ExceptionHandler};

pub struct ArtVm {
    registers: RegisterFile,
    pc: usize,
    instruction_budget: usize,
}

impl ArtVm {
    pub fn new(register_count: usize) -> Self {
        Self {
            registers: RegisterFile::new(register_count),
            pc: 0,
            instruction_budget: 100_000,
        }
    }

    pub fn execute_bytecode(
        &mut self,
        code: &[u16],
        heap: &mut ManagedHeap,
        hierarchy: &ClassHierarchy,
        jni: &mut JniEnv,
        stack_trace: &mut RuntimeStackTrace,
    ) -> DexResult<i64> {
        while self.pc < code.len() {
            if self.instruction_budget == 0 {
                return Err(DexError::RuntimeError("Instruction budget exhausted".into()));
            }
            self.instruction_budget -= 1;

            let insn = code[self.pc];
            let opcode = (insn & 0xff) as u8;

            match opcode {
                0x00 => {
                    // nop
                    self.pc += 1;
                }
                0x01 => {
                    // move vA, vB
                    let a = ((insn >> 8) & 0x0f) as usize;
                    let b = ((insn >> 12) & 0x0f) as usize;
                    let val = self.registers.get_int(b)?;
                    self.registers.set_int(a, val)?;
                    self.pc += 1;
                }
                0x0e => {
                    // return-void
                    return Ok(0);
                }
                0x12 => {
                    // const/4 vA, #+B
                    let a = (insn & 0x0f) as usize;
                    let b = (((insn & 0xf0) as i8) >> 4) as i64;
                    self.registers.set_int(a, b)?;
                    self.pc += 1;
                }
                _ => {
                    return Err(DexError::RuntimeError(format!("Unsupported opcode: 0x{:02x}", opcode)));
                }
            }
        }
        Ok(0)
    }
}
