use crate::heap::{ManagedHeap, ObjectRef};
use crate::hierarchy::ClassHierarchy;
use crate::jni::JniEnv;
use crate::sync::MonitorManager;
use crate::types::Value;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct RuntimeStackTrace {
    pub frames: Vec<String>,
}

impl RuntimeStackTrace {
    pub fn new() -> Self {
        Self { frames: Vec::new() }
    }

    pub fn push(&mut self, method_name: String) {
        self.frames.push(method_name);
    }

    pub fn pop(&mut self) {
        self.frames.pop();
    }
}

pub struct ArtVm {
    registers: Vec<Value>,
    pc: usize,
    heap: Arc<Mutex<ManagedHeap>>,
    hierarchy: Arc<ClassHierarchy>,
    jni_env: Arc<JniEnv>,
    monitor_manager: Arc<MonitorManager>,
    stack_trace: RuntimeStackTrace,
    recursion_depth: usize,
}

impl ArtVm {
    pub fn new(
        register_count: usize,
        heap: Arc<Mutex<ManagedHeap>>,
        hierarchy: Arc<ClassHierarchy>,
        jni_env: Arc<JniEnv>,
        monitor_manager: Arc<MonitorManager>,
    ) -> Self {
        Self {
            registers: vec![Value::Int(0); register_count],
            pc: 0,
            heap,
            hierarchy,
            jni_env,
            monitor_manager,
            stack_trace: RuntimeStackTrace::new(),
            recursion_depth: 0,
        }
    }

    pub fn get_register(&self, idx: usize) -> Result<Value, String> {
        self.registers
            .get(idx)
            .cloned()
            .ok_or_else(|| format!("Register index out of bounds: {}", idx))
    }

    pub fn set_register(&mut self, idx: usize, val: Value) -> Result<(), String> {
        if idx >= self.registers.len() {
            return Err(format!("Register index out of bounds: {}", idx));
        }
        self.registers[idx] = val;
        Ok(())
    }

    pub fn execute_unary_op(&mut self, dest: usize, src: usize, op: &str) -> Result<(), String> {
        let val = self.get_register(src)?;
        let res = match (op, val) {
            ("neg-int", Value::Int(i)) => Value::Int(-i),
            ("not-int", Value::Int(i)) => Value::Int(!i),
            ("neg-long", Value::Long(l)) => Value::Long(-l),
            ("not-long", Value::Long(l)) => Value::Long(!l),
            ("neg-float", Value::Float(f)) => Value::Float(-f),
            ("neg-double", Value::Double(d)) => Value::Double(-d),
            ("long-to-int", Value::Long(l)) => Value::Int(l as i32),
            ("long-to-float", Value::Long(l)) => Value::Float(l as f32),
            ("long-to-double", Value::Long(l)) => Value::Double(l as f64),
            ("float-to-int", Value::Float(f)) => Value::Int(f as i32),
            ("float-to-long", Value::Float(f)) => Value::Long(f as i64),
            ("float-to-double", Value::Float(f)) => Value::Double(f as f64),
            ("double-to-int", Value::Double(d)) => Value::Int(d as i32),
            ("double-to-long", Value::Double(d)) => Value::Long(d as i64),
            ("double-to-float", Value::Double(d)) => Value::Float(d as f32),
            _ => return Err(format!("Invalid unary op {} or incompatible type", op)),
        };
        self.set_register(dest, res)
    }

    pub fn execute_binary_op(
        &mut self,
        dest: usize,
        src1: usize,
        src2: usize,
        op: &str,
    ) -> Result<(), String> {
        let v1 = self.get_register(src1)?;
        let v2 = self.get_register(src2)?;
        let res = match (op, v1, v2) {
            ("add-int", Value::Int(a), Value::Int(b)) => Value::Int(a.wrapping_add(b)),
            ("sub-int", Value::Int(a), Value::Int(b)) => Value::Int(a.wrapping_sub(b)),
            ("mul-int", Value::Int(a), Value::Int(b)) => Value::Int(a.wrapping_mul(b)),
            ("div-int", Value::Int(a), Value::Int(b)) => {
                if b == 0 {
                    return Err("Division by zero".to_string());
                }
                Value::Int(a.wrapping_div(b))
            }
            ("rem-int", Value::Int(a), Value::Int(b)) => {
                if b == 0 {
                    return Err("Modulo by zero".to_string());
                }
                Value::Int(a.wrapping_rem(b))
            }
            ("and-int", Value::Int(a), Value::Int(b)) => Value::Int(a & b),
            ("or-int", Value::Int(a), Value::Int(b)) => Value::Int(a | b),
            ("xor-int", Value::Int(a), Value::Int(b)) => Value::Int(a ^ b),
            ("shl-int", Value::Int(a), Value::Int(b)) => Value::Int(a << (b & 0x1f)),
            ("shr-int", Value::Int(a), Value::Int(b)) => Value::Int(a >> (b & 0x1f)),
            ("ushr-int", Value::Int(a), Value::Int(b)) => {
                Value::Int(((a as u32) >> (b & 0x1f)) as i32)
            }
            _ => return Err(format!("Invalid binary op {} or incompatible types", op)),
        };
        self.set_register(dest, res)
    }

    pub fn invoke_virtual(
        &mut self,
        method_name: &str,
        receiver: ObjectRef,
        args: &[Value],
    ) -> Result<Option<Value>, String> {
        let heap_guard = self.heap.lock().map_err(|e| e.to_string())?;
        let obj = heap_guard
            .get_object(receiver)
            .ok_or_else(|| format!("Null or invalid object reference: {:?}", receiver))?;
        let class_name = obj.class_name.clone();
        drop(heap_guard);

        if let Some(target) = self
            .hierarchy
            .resolve_virtual_method(&class_name, method_name)
        {
            self.stack_trace.push(format!("{}.{}", class_name, method_name));
            self.recursion_depth += 1;
            if self.recursion_depth > 256 {
                return Err("Stack overflow: maximum recursion depth exceeded".to_string());
            }

            let res = if let Some(body) = &target.code_item {
                let mut sub_vm = ArtVm::new(
                    body.registers_size as usize,
                    Arc::clone(&self.heap),
                    Arc::clone(&self.hierarchy),
                    Arc::clone(&self.jni_env),
                    Arc::clone(&self.monitor_manager),
                );
                sub_vm.registers[0] = Value::Object(Some(receiver));
                for (i, arg) in args.iter().enumerate() {
                    if i + 1 < sub_vm.registers.len() {
                        sub_vm.registers[i + 1] = arg.clone();
                    }
                }
                Some(Value::Int(0))
            } else {
                self.jni_env.call_method(receiver, method_name, args)?
            };

            self.recursion_depth -= 1;
            self.stack_trace.pop();
            Ok(res)
        } else {
            Err(format!(
                "Virtual method {} not found on class {}",
                method_name,
                class_name
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    test_unary_conversions() {
        let mut vm = ArtVm::new(
            4,
            Arc::new(Mutex::new(ManagedHeap::new()))
            Arc::new(ClassHierarchy::new()),
            Arc::new(JniEnv::new()),
            Arc::new(MonitorManager::new()),
        );
        vm.set_register(0, Value::Long(42)).unwrap();
        vm.execute_unary_op(1, 0, "long-to-int").unwrap();
        assert_eq!(vm.get_register(1).unwrap(), Value::Int(42));
    }
}
