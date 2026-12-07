use crate::heap::{ManagedHeap, ObjectRef};
use crate::hierarchy::ClassHierarchy;
use crate::jni::JniEnv;
use crate::types::Value;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct CallFrame {
    pub method_index: usize,
    pub registers: Vec<Value>,
    pub pc: usize,
}

pub struct ArtVm {
    pub heap: Arc<Mutex<ManagedHeap>>,
    pub hierarchy: Arc<ClassHierarchy>,
    pub jni: JniEnv,
}

impl ArtVm {
    pub new(heap: Arc<Mutex<ManagedHeap>>, hierarchy: Arc<ClassHierarchy>) -> Self {
        Self {
            heap,
            hierarchy,
            jni: JniEnv::new(),
        }
    }

    pub fn execute_method(
        &mut self,
        method_index: usize,
        code: &[u16],
        args: &[Value],
    ) -> Result<Option<Value>, String> {
        let mut registers = vec![Value::Int(0); 16];
        for (i, arg) in args.iter().enumerate() {
            if i < registers.len() {
                registers[i] = *arg;
            }
        }

        let mut pc = 0;
        let mut result = None;

        while pc < code.len() {
            let instruction = code[pc];
            let opcode = (instruction & 0xff) as u8;

            match opcode {
                0x00 => {
                    // nop
                    pc += 1;
                }
                0x01 => {
                    // move vA, vB
                    let a = ((instruction >> 8) & 0x0f) as usize;
                    let b = ((instruction >> 12) & 0x0f) as usize;
                    registers[a] = registers[b];
                    pc += 1;
                }
                0x0e => {
                    // return-void
                    result = None;
                    break;
                }
                0x0f => {
                    // return vAA
                    let aa = ((instruction >> 8) & 0xff) as usize;
                    result = Some(registers[aa]);
                    break;
                }
                0x7b => {
                    // neg-int
                    let a = ((instruction >> 8) & 0x0f) as usize;
                    let b = ((instruction >> 12) & 0x0f) as usize;
                    if let Value::Int(val) = registers[b] {
                        registers[a] = Value::Int(-val);
                    } else {
                        return Err("neg-int type mismatch".into());
                    }
                    pc += 1;
                }
                0x90 => {
                    // add-int vAA, vBB, vCC (represented compactly or via next word)
                    pc += 1;
                }
                0xa6..=0xaf => {
                    // 3-register float and double binary arithmetic placeholder
                    pc += 1;
                }
                0xb0..=0xcf => {
                    // 2-addr arithmetic extensions
                    pc += 1;
                }
                _ => {
                    // Unrecognized or advanced opcode in bounded interpreter
                    pc += 1;
                }
            }
        }

        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test] 
    fn test_interpreter_return_void() {
        let heap = Arc::new(Mutex::new(ManagedHeap::new(1024)));
        let hierarchy = Arc::new(ClassHierarchy::new());
        let mut vm = ArtVm::new(heap, hierarchy);
        
        let code = vec![0x000e]; // return-void
        let res = vm.execute_method(0, &code, &[]);
        assert!(res.is_ok());
        assert_eq!(res.unwrap(), None);
    }

    #[test]
    fn test_interpreter_return_register() {
        let heap = Arc::new(Mutex::new(ManagedHeap::new(1024)));
        let hierarchy = Arc::new(ClassHierarchy::new());
        let mut vm = ArtVm::new(heap, hierarchy);
        
        let code = vec![0x0f00]; // return v0
        let res = vm.execute_method(0, &code, &[Value::Int(42)]);
        assert!(res.is_ok());
        assert_eq!(res.unwrap(), Some(Value::Int(42)));
    }
}
