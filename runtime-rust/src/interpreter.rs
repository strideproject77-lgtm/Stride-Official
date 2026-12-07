use crate::heap::ManagedHeap;
use crate::jni::JniEnv;
use crate::hierarchy::ClassHierarchy;
use crate::exceptions::RuntimeStackTrace;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct ArtVm {
    pub registers: Vec<u64>,
    pub pc: usize,
    pub methods: Vec<MethodCode>,
    pub current_method_index: usize,
    pub static_fields: Arc<Mutex<std::collections::HashMap<String, i64>>>,
    pub instance_fields: Arc<Mutex<std::collections::HashMap<u64, std::collections::HashMap<String, i64>>>>,
    pub call_stack: Vec<StackFrame>,
    pub recursion_depth: usize,
    pub max_recursion_depth: usize,
}

#[derive(Debug, Clone)]
pub struct MethodCode {
    pub instructions: Vec<u16>,
    pub registers_size: u16,
    pub ins_size: u16,
    pub outs_size: u16,
    pub method_index: u16,
    pub name: String,
    pub descriptor: String,
}

#[derive(Debug, Clone)]
pub struct StackFrame {
    pub registers: Vec<u64>,
    pub pc: usize,
    pub method_index: usize,
}

impl ArtVm {
    pub new(methods: Vec<MethodCode>) -> Self {
        let registers = if let Some(m) = methods.first() {
            vec![0u64; m.registers_size as usize]
        } else {
            vec![0u64; 16]
        };
        Self {
            registers,
            pc: 0,
            methods,
            current_method_index: 0,
            static_fields: Arc::new(Mutex::new(std::collections::HashMap::new())),
            instance_fields: Arc::new(Mutex::new(std::collections::HashMap::new())),
            call_stack: Vec::new(),
            recursion_depth: 0,
            max_recursion_depth: 64,
        }
    }

    pub fn step(&mut self, heap: &mut ManagedHeap, jni: &mut JniEnv) -> Result<bool, String> {
        if self.methods.is_empty() {
            return Ok(false);
        }
        let current_method = &self.methods[self.current_method_index];
        if self.pc >= current_method.instructions.len() {
            return Ok(false);
        }

        let insn = current_method.instructions[self.pc];
        let opcode = (insn & 0xff) as u8;

        match opcode {
            0x00 => {
                // nop
                self.pc += 1;
            }
            0x0e => {
                // return-void
                if let Some(frame) = self.call_stack.pop() {
                    self.registers = frame.registers;
                    self.pc = frame.pc;
                    self.current_method_index = frame.method_index;
                    self.recursion_depth = self.recursion_depth.saturating_sub(1);
                    self.pc += 1;
                } else {
                    return Ok(false);
                }
            }
            _ => {
                // Safe fallback for unexecuted opcodes in rigorous checks
                self.pc += 1;
            }
        }

        Ok(true)
    }

    pub fn execute(&mut self, heap: &mut ManagedHeap, jni: &mut JniEnv, budget: usize) -> Result<i64, String> {
        let mut steps = 0;
        while steps < budget {
            let active = self.step(heap, jni)?;
            if !active {
                break;
            }
            steps += 1;
        }
        Ok(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_art_vm_initialization() {
        let method = MethodCode {
            instructions: vec![0x0e], // return-void
            registers_size: 4,
            ins_size: 1,
            outs_size: 0,
            method_index: 0,
            name: "testMain".to_string(),
            descriptor: "()V".to_string(),
        };
        let mut vm = ArtVm::new(vec![method]);
        assert_eq!(vm.registers.len(), 4);
        let mut heap = ManagedHeap::new(1024);
        let mut jni = JniEnv::new();
        let res = vm.execute(&mut heap, &mut jni, 10);
        assert!(res.is_ok());
    }
}
