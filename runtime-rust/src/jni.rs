use std::collections::HashMap;

pub struct JniEnv {
    pub local_refs: Vec<Vec<u32>>,
    pub methods: HashMap<String, usize>,
}

impl JniEnv {
    pub fn new() -> Self {
        let mut env = Self {
            local_refs: vec![vec![]],
            methods: HashMap::new(),
        };
        env.register_builtins();
        env
    }

    pub fn push_local_frame(&mut self, _capacity: i32) -> i32 {
        self.local_refs.push(Vec::new());
        0
    }

    pub fn pop_local_frame(&mut self, _result: u32) -> u32 {
        if self.local_refs.len() > 1 {
            self.local_refs.pop();
        }
        0
    }

    pub fn register_native_method(&mut self, name: &str, ptr: usize) {
        self.methods.insert(name.to_string(), ptr);
    }

    pub fn find_native_method(&self, name: &str) -> Option<usize> {
        self.methods.get(name).copied()
    }

    fn register_builtins(&mut self) {
        self.register_native_method("java_lang_Math_min_II", 0x1000);
        self.register_native_method("java_lang_Math_max_II", 0x1001);
        self.register_native_method("java_lang_Math_abs_I", 0x1002);
        self.register_native_method("java_lang_Math_sqrt_D", 0x1003);
        self.register_native_method("java_lang_System_arraycopy", 0x1004);
        self.register_native_method("android_os_SystemClock_uptimeMillis", 0x1005);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jni_local_frames() {
        let mut env = JniEnv::new();
        assert_eq!(env.local_refs.len(), 1);
        env.push_local_frame(16);
        assert_eq!(env.local_refs.len(), 2);
        env.pop_local_frame(0);
        assert_eq!(env.local_refs.len(), 1);
    }

    #[test]
    fn test_native_method_resolution() {
        let env = JniEnv::new();
        assert!(env.find_native_method("java_lang_Math_min_II").is_some());
        assert!(env.find_native_method("nonexistent").is_none());
    }
}
