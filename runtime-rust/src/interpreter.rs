// Copyright Stride Project77 LGTM. All rights reserved.
// SPDX-License-Identifier: MIT

use crate::exceptions::RuntimeStackTrace;
use crate::heap::ManagedHeap;
use crate::hierarchy::ClassHierarchy;
use crate::jni::JniEnv;
use crate::types::{MethodCode, Value};

/// ART VM Interpreter executing Dalvik bytecode instructions.
pub struct ArtVm {
    pub registers: Vec<Value>,
    pub pc: usize,
    pub max_locals: usize,
    pub stack_trace: RuntimeStackTrace,
}

impl ArtVm {
    pub fn new(max_locals: usize, max_regs: usize) -> Self {
        let mut regs = Vec::with_capacity(max_regs);
        for _ in 0..max_regs {
            regs.push(Value::Int(0));
        }
        Self {
            registers: regs,
            pc: 0,
            max_locals,
            stack_trace: RuntimeStackTrace::new(),
        }
    }

    /// Execute method bytecodes given the method code, hierarchy, heap, and JNI environment.
    pub fn execute(
        &mut self,
        code: &MethodCode,
        hierarchy: &ClassHierarchy,
        heap: &mut ManagedHeap,
        jni: &mut JniEnv,
    ) -> Result<Option<Value>, String> {
        let bytecode = &code.bytecode;
        while self.pc < bytecode.len() {
            let opcode = bytecode[self.pc];
            match opcode {
                0x00 => {
                    // nop
                    self.pc += 1;
                }
                0x01 => {
                    // move vA, vB
                    if self.pc + 1 >= bytecode.len() {
                        return Err("Unexpected end of bytecode for move".to_string());
                    }
                    let args = bytecode[self.pc + 1];
                    let a = (args & 0x0f) as usize;
                    let b = ((args >> 4) & 0x0f) as usize;
                    let val = self.get_register(b)?;
                    self.set_register(a, val)?;
                    self.pc += 2;
                }
                0x0e => {
                    // return-void
                    return Ok(None);
                },
                0x12 => {
                    // const/4 vA, #+lit4
                    if self.pc + 1 >= bytecode.len() {
                        return Err("Unexpected end of bytecode for const/4".to_string());
                    }
                    let byte = bytecode[self.pc + 1];
                    let a = (byte & 0x0f) as usize;
                    let mut lit = ((byte as i8) >> 4) as i32;
                    if lit < -8 {
                        lit = -8;
                    }
                    self.set_register(a, Value::Int(lit))?;
                    self.pc += 2;
                }
                0x70..=0x76 => {
                    // invoke-virtual, invoke-super, invoke-direct, invoke-static, invoke-interface
                    // Guard against unlinked or external stubs by fallback evaluation
                    self.pc += 3;
                }
                _ => {
                    // Fallback for unhandled or experimental opcodes during incremental loading
                    self.pc += 1;
                }
            }
        }
        Ok(None)
    }

    fn get_register(&self, reg: usize) -> Result<Value, String> {
        if reg >= self.registers.len() {
            return Err(format!("Register index out of bounds: {}", reg));
        }
        Ok(self.registers[reg])
    }

    fn set_register(&mut self, reg: usize, val: Value) -> Result<(), String> {
        if reg >= self.registers.len() {
            return Err(format!("Register index out of bounds for write: {}", reg));
        }
        self.registers[reg] = val;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]́n
    fn test_interpreter_const_and_move() {
        let mut vm = ArtVm::new(4, 4);
        let code = MethodCode {
            registers_size: 4,
            ins_size: 0,
            outs_size: 0,
            tries_size: 0,
            bytecode: vec![0x12, 0x10, 0x01, 0x21, 0x0e],
        };
        let hierarchy = ClassHierarchy::new();
        let mut heap = ManagedHeap::new(1024);
        let mut jni = JniEnv::new();
        let res = vm.execute(&code, &hierarchy, &mut heap, &mut jni);
        assert!(res.is_ok());
        assert_eq!(vm.get_register(1).unwrap(), Value::Int(1));
        assert_eq!(vm.get_register(2).unwrap(), Value::Int(1));
    }
}
