use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub struct JniEnv {
    pub local_refs: Vec<HashMap<usize, usize>>,
    pub method_cache: HashMap<String, usize>,
}

impl JniEnv {
    pub fn new() -> Self {
        Self {
            local_refs: vec![HashMap::new()],
            method_cache: HashMap::new(),
        }
    }

    pub fn push_local_frame(&mut self, _capacity: i32) -> i32 {
        self.local_refs.push(HashMap::new());
        0
    }

    pub fn pop_local_frame(&mut self) -> bool {
        if self.local_refs.len() > 1 {
            self.local_refs.pop();
            true
        } else {
            false
        }
    }

    pub fn register_native_method(&mut self, name: &str, ptr: usize) {
        self.method_cache.insert(name.to_string(), ptr);
    }

    pub fn resolve_native(&self, name: &str) -> Option<usize> {
        self.method_cache.get(name).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jni_local_frames() {
        let mut env = JniEnv::new();
        assert_eq!(env.local_refs.len(), 1);
        assert_eq!(env.push_local_frame(16), 0);
        assert_eq!(env.local_refs.len(), 2);
        assert!(env.pop_local_frame());
        assert_eq!(env.local_refs.len(), 1);
        assert!(!env.pop_local_frame());
    }

    #[test]
    fn test_native_registry() {
        let mut env = JniEnv::new();
        env.register_native_method("Java_com_example_App_nativeInit", 0xdeadbeef);
        assert_eq!(env.resolve_native("Java_com_example_App_nativeInit"), Some(0xdeadbeef));
        assert_eq!(env.resolve_native("nonexistent"), None);
    }
}
