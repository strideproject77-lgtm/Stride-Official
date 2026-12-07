// Copyright 2026 Stride Project
// SPDX-License-Identifier: MIT

//! JNI native method registry and JniEnv boundary.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct JniEnv {
    registry: Arc<Mutex<HashMap<String, NativeMethod>>>,
    local_frames: Vec<Vec<String>>,
}

type NativeMethod = fn(&mut JniEnv, Vec<u64>) -> u64;

impl JniEnv {
    pub fn new() -> Self {
        let mut env = Self {
            registry: Arc::new(Mutex::new(HashMap::new())),
            local_frames: vec![Vec::new()],
        };
        env.register_builtins();
        env
    }

    pub fn register_native(&mut self, name: &str, func: NativeMethod) {
        let mut reg = self.registry.lock().unwrap();
        reg.insert(name.to_string(), func);
    }

    pub fn call_native(&mut self, name: &str, args: Vec<u64>) -> Result<u64, String> {
        let reg = self.registry.lock().unwrap();
        if let Some(func) = reg.get(name) {
            let f = *func;
            drop(reg);
            Ok(f(self, args))
        } else {
            Err(format!("Native method not found: {}", name))
        }
    }

    pub fn push_local_frame(&mut self, capacity: usize) {
        self.local_frames.push(Vec::with_capacity(capacity));
    }

    pub fn pop_local_frame(&mut self) {
        if self.local_frames.len() > 1 {
            self.local_frames.pop();
        }
    }

    fn register_builtins(&mut self) {
        self.register_native("java/lang/Math_min_II", |_, args| {
            let a = args.get(0).copied().unwrap_or(0) as i32;
            let b = args.get(1).copied().unwrap_or(0) as i32;
            std::cmp::min(a, b) as u64
        });

        self.register_native("java/lang/Math_max_II", |_, args| {
            let a = args.get(0).copied().unwrap_or(0) as i32;
            let b = args.get(1).copied().unwrap_or(0) as i32;
            std::cmp::max(a, b) as u64
        });

        self.register_native("android/os/SystemClock_uptimeMillis__J", |_, _| {
            1000u64
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jni_math_builtins() {
        let mut env = JniEnv::new();
        let res = env.call_native("java/lang/Math_min_II", vec![5, 10]).unwrap();
        assert_eq!(res, 5);

        let res_max = env.call_native("java/lang/Math_max_II", vec![5, 10]).unwrap();
        assert_eq!(res_max, 10);
    }

    #[test]
    fn test_local_frames() {
        let mut env = JniEnv::new();
        env.push_local_frame(4);
        env.pop_local_frame();
    }
}
