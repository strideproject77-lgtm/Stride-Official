use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct JniEnv {
    local_refs: Vec<Vec<usize>>,
    native_methods: Arc<Mutex<HashMap<String, usize>>>,
}

impl JniEnv {
    pub fn new() -> Self {
        let mut env = Self {
            local_refs: vec![Vec::new()],
            native_methods: Arc::new(Mutex::new(HashMap::new())),
        };
        env.register_builtins();
        env
    }

    pub fn push_local_frame(&mut self, capacity: i32) -> i32 {
        let _ = capacity;
        self.local_refs.push(Vec::new());
        0
    }

    pub fn pop_local_frame(&mut self, result: usize) -> usize {
        if self.local_refs.len() > 1 {
            self.local_refs.pop();
        }
        result
    }

    pub fn register_native(&mut self, name: &str, ptr: usize) {
        if let Ok(mut methods) = self.native_methods.lock() {
            methods.insert(name.to_string(), ptr);
        }
    }

    pub fn find_native(&self, name: &str) -> Option<usize> {
        if let Ok(methods) = self.native_methods.lock() {
            methods.get(name).copied()
        } else {
            None
        }
    }

    fn register_builtins(&mut self) {
        self.register_native("java/lang/Math.abs:(I)I", 0x1001);
        self.register_native("java/lang/Math.max:(II)I", 0x1002);
        self.register_native("java/lang/Math.min:(II)I", 0x1003);
        self.register_native("java/lang/Math.sqrt:(D)D", 0x1004);
        self.register_native("java/lang/System.arraycopy:(Ljava/lang/Object;ILjava/lang/Object;II)V", 0x1005);
        self.register_native("android/os/SystemClock.uptimeMillis:()J", 0x1006);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jni_local_frames() {
        let mut env = JniEnv::new();
        assert_eq!(env.push_local_frame(16), 0);
        assert_eq!(env.pop_local_frame(42), 42);
    }

    #[test]
    fn test_builtin_registration() {
        let env = JniEnv::new();
        assert!(env.find_native("java/lang/Math.abs:(I)I").is_some());
        assert!(env.find_native("nonexistent.method:()V").is_none());
    }
}
