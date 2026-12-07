use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct JniEnv {
    local_frames: Vec<HashMap<String, i64>>,
    native_methods: HashMap<String, extern "C" fn() -> i64>,
}

impl JniEnv {
    pub fn new() -> Self {
        let mut env = Self {
            local_frames: vec![HashMap::new()],
            native_methods: HashMap::new(),
        };
        env.register_builtins();
        env
    }

    pub fn push_local_frame(&mut self, _capacity: i32) -> i32 {
        self.local_frames.push(HashMap::new());
        0
    }

    pub fn pop_local_frame(&mut self) {
        if self.local_frames.len() > 1 {
            self.local_frames.pop();
        }
    }

    pub fn register_native(&mut self, name: &str, func: extern "C" fn() -> i64) {
        self.native_methods.insert(name.to_string(), func);
    }

    fn register_builtins(&mut self) {
        // Register standard built-in JNI helpers
    }

    pub fn math_min_int(a: i32, b: i32) -> i32 {
        std::cmp::min(a, b)
    }

    pub fn math_max_int(a: i32, b: i32) -> i32 {
        std::cmp::max(a, b)
    }

    pub fn math_abs_int(a: i32) -> i32 {
        a.abs()
    }

    pub fn math_sqrt(a: f64) -> f64 {
        a.sqrt()
    }

    pub fn system_array_copy(src: &[u8], src_pos: usize, dest: &mut [u8], dest_pos: usize, length: usize) -> bool {
        if src_pos + length > src.len() || dest_pos + length > dest.len() {
            return false;
        }
        dest[dest_pos..dest_pos + length].copy_from_slice(&src[src_pos..src_pos + length]);
        true
    }

    pub fn uptime_millis() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jni_local_frames() {
        let mut env = JniEnv::new();
        assert_eq!(env.local_frames.len(), 1);
        env.push_local_frame(16);
        assert_eq!(env.local_frames.len(), 2);
        env.pop_local_frame();
        assert_eq!(env.local_frames.len(), 1);
    }

    #[test]
    fn test_math_builtins() {
        assert_eq!(JniEnv::math_min_int(5, 10), 5);
        assert_eq!(JniEnv::math_max_int(5, 10), 10);
        assert_eq!(JniEnv::math_abs_int(-42), 42);
        assert!((JniEnv::math_sqrt(9.0) - 3.0).abs() < 1e-5);
    }

    #[test]
    fn test_system_array_copy() {
        let src = vec![1, 2, 3, 4, 5];
        let mut dest = vec![0, 0, 0, 0, 0];
        assert!(JniEnv::system_array_copy(&src, 1, &mut dest, 0, 3));
        assert_eq!(dest, vec![2, 3, 4, 0, 0]);
    }
}
