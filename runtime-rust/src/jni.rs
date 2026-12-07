//! JNI (Java Native Interface) implementation for Stride runtime.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use crate::heap::{ManagedHeap, ObjectRef};

#[derive(Clone, Debug)]
pub struct JniEnv {
    local_frames: Vec<HashMap<String, ObjectRef>>,
    native_methods: HashMap<String, NativeFn>,
}

type NativeFn = fn(&mut JniEnv, &mut ManagedHeap, &[u64]) -> u64;

impl JniEnv {
    pub fn new() -> Self {
        let mut env = Self {
            local_frames: vec![HashMap::new()],
            native_methods: HashMap::new(),
        };
        env.register_builtins();
        env
    }

    pub fn register_native(&mut self, name: &str, func: NativeFn) {
        self.native_methods.insert(name.to_string(), func);
    }

    pub fn push_local_frame(&mut self, _capacity: i32) -> i32 {
        self.local_frames.push(HashMap::new());
        0
    }

    pub fn pop_local_frame(&mut self, _result: ObjectRef) -> ObjectRef {
        if self.local_frames.len() > 1 {
            self.local_frames.pop();
        }
        ObjectRef::null()
    }

    fn register_builtins(&mut self) {
        self.register_native("java/lang/Math.abs:(I)I", |_, _, args| {
            let val = args[0] as i32;
            val.abs() as u64
        });
        self.register_native("java/lang/Math.max:(II)I", |_, _, args| {
            let a = args[0] as i32;
            let b = args[1] as i32;
            std::cmp::max(a, b) as u64
        });
        self.register_native("java/lang/Math.min:(II)I", |_, _, args| {
            let a = args[0] as i32;
            let b = args[1] as i32;
            std::cmp::min(a, b) as u64
        });
        self.register_native("android/os/SystemClock.uptimeMillis:()J", |_, _, _| {
            1000u64
        });
    }

    pub fn invoke_native(&mut self, name: &str, heap: &mut ManagedHeap, args: &[u64]) -> Option<u64> {
        if let Some(func) = self.native_methods.get(name) {
            Some(func(self, heap, args))
        } else {
            None
        }
    }
}

impl Default for JniEnv {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jni_env_builtins() {
        let mut env = JniEnv::new();
        let mut heap = ManagedHeap::new(1024);
        let res = env.invoke_native("java/lang/Math.abs:(I)I", &mut heap, &[-5i64 as u64]);
        assert_eq!(res, Some(5));

        let res_max = env.invoke_native("java/lang/Math.max:(II)I", &mut heap, &[10, 20]);
        assert_eq!(res_max, Some(20));
    }

    #[test]
    fn test_local_frames() {
        let mut env = JniEnv::new();
        env.push_local_frame(16);
        env.pop_local_frame(ObjectRef::null());
    }
}
