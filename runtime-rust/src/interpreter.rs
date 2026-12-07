use crate::types::{DalvikValue, RegisterFile};
use crate::heap::ManagedHeap;
use crate::hierarchy::ClassHierarchy;
use crate::exceptions::{RuntimeStackTrace, Exception};
use crate::jni::JniEnv;
use crate::errors::{RuntimeError, Result};
use std::sync::{Arc, Mutex};

pub struct ArtVm {
    registers: RegisterFile,
    heap: Arc<Mutex<ManagedHeap>>,
    hierarchy: Arc<ClassHierarchy>,
    stack_trace: RuntimeStackTrace,
}

impl ArtVm {
    pub fn new(heap: Arc<Mutex<ManagedHeap>>, hierarchy: Arc<ClassHierarchy>) -> Self {
        Self {
            registers: RegisterFile::new(64),
            heap,
            hierarchy,
            stack_trace: RuntimeStackTrace::new(),
        }
    }

    pub fn execute_method(&mut self, method_name: &str, code: &[u16]) -> Result<Option<DalvikValue>> {
        let mut pc = 0;
        while pc < code.len() {
            let instruction = code[pc];
            let opcode = (instruction & 0xff) as u8;
            match opcode {
                0x00 => {
                    // nop
                    pc += 1;
                }
                0x0e => {
                    // return-void
                    return Ok(None);
                }
                _ => {
                    return Err(RuntimeError::ExecutionError(format!(
                        "Unsupported opcode 0x{:02x} at pc {} in method {}",
                        opcode, pc, method_name
                    )));
                }
            }
        }
        Ok(None)
    }
}
