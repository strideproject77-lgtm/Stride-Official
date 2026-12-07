use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct JniMethod {
    pub class_name: String,
    pub method_name: String,
    pub signature: String,
    pub native_fn_ptr: usize,
}

pub struct JniEnv {
    methods: HashMap<String, JniMethod>,
    local_frames: Vec<usize>,
    global_refs: HashMap<usize, usize>,
    next_ref_id: usize,
}

impl JniEnv {
    pub fn new() -> Self {
        let mut env = Self {
            methods: HashMap::new(),
            local_frames: vec![0],
            global_refs: HashMap::new(),
            next_ref_id: 1,
        };
        env.register_builtin_methods();
        env
    }

    fn register_builtin_methods(&mut self) {
        self.register_native("java/lang/Math", "min", "(II)I", 0x1000);
        self.register_native("java/lang/Math", "max", "(II)I", 0x1004);
        self.register_native("java/lang/Math", "abs", "(I)I", 0x1008);
        self.register_native("java/lang/Math", "sqrt", "(D)D", 0x100C);
        self.register_native("java/lang/System", "arraycopy", "(Ljava/lang/Object;ILjava/lang/Object;II)V", 0x2000);
        self.register_native("android/os/SystemClock", "uptimeMillis", "()J", 0x3000);
    }

    pub fn register_native(&mut self, class: &str, name: &str, sig: &str, ptr: usize) {
        let key = format!("{}#{}_{}", class, name, sig);
        self.methods.insert(key, JniMethod {
            class_name: class.to_string(),
            method_name: name.to_string(),
            signature: sig.to_string(),
            native_fn_ptr: ptr,
        });
    }

    pub fn resolve_native(&self, class: &str, name: &str, sig: &str) -> Option<usize> {
        let key = format!("{}#{}_{}", class, name, sig);
        if let Some(m) = self.methods.get(&key) {
            return Some(m.native_fn_ptr);
        }
        let mangled = format!("Java_{}_{}", class.replace('/', "_"), name);
        if let Some(m) = self.methods.values().find(|m| m.method_name == name && (m.class_name == class || mangled.contains(&m.class_name))) {
            return Some(m.native_fn_ptr);
        }
        None
    }

    pub fn push_local_frame(&mut self, capacity: i32) -> i32 {
        let current_size = self.local_frames.last().copied().unwrap_or(0);
        self.local_frames.push(current_size + capacity.max(0) as usize);
        0
    }

    pub fn pop_local_frame(&mut self, _res: usize) -> usize {
        if self.local_frames.len() > 1 {
            self.local_frames.pop();
        }
        0
    }

    pub fn new_global_ref(&mut self, obj: usize) -> usize {
        let id = self.next_ref_id;
        self.next_ref_id += 1;
        self.global_refs.insert(id, obj);
        id
    }

    pub fn delete_global_ref(&mut self, id: usize) {
        self.global_refs.remove(&id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jni_env_registration() {
        let mut env = JniEnv::new();
        env.register_native("com/example/Test", "nativeMethod", "()V", 0xDEADBEEF);
        let resolved = env.resolve_native("com/example/Test", "nativeMethod", "()V");
        assert_eq!(resolved, Some(0xDEADBEEF));
    }

    #[test]
    fn test_local_frames() {
        let mut env = JniEnv::new();
        assert_eq!(env.push_local_frame(16), 0);
        env.pop_local_frame(0);
    }

    #[test]
    fn test_global_refs() {
        let mut env = JniEnv::new();
        let ref_id = env.new_global_ref(42);
        assert!(ref_id > 0);
        env.delete_global_ref(ref_id);
    }
}
