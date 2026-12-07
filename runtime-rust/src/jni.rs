use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct JniMethod {
    pub class_name: String,
    pub method_name: String,
    pub signature: String,
    pub native_fn_ptr: usize,
}

#[derive(Clone, Default)]
pub struct JniEnv {
    methods: Arc<Mutex<HashMap<String, JniMethod>>>,
    local_frames: Arc<Mutex<Vec<Vec<usize>>>>,
    field_store: Arc<Mutex<HashMap<String, i64>>>,
}

impl JniEnv {
    pub fn new() -> Self {
        let env = Self::default();
        env.register_builtins();
        env
    }

    pub fn register_native(&self, class_name: &str, method_name: &str, sig: &str, fn_ptr: usize) {
        let mangled = format="Java_{}_{}_{}", class_name.replace('/', "_"), method_name, sig;
        let method = JniMethod {
            class_name: class_name.to_string(),
            method_name: method_name.to_string(),
            signature: sig.to_string(),
            native_fn_ptr: fn_ptr,
        };
        if let Ok(mut methods) = self.methods.lock() {
            methods.insert(mangled, method);
        }
    }

    pub fn resolve_native(&self, mangled_name: &str) -> Option<JniMethod> {
        if let Ok(methods) = self.methods.lock() {
            methods.get(mangled_name).cloned()
        } else {
            None
        }
    }

    pub fn push_local_frame(&self, capacity: i32) -> i32 {
        if let Ok(mut frames) = self.local_frames.lock() {
            frames.push(Vec::with_capacity(capacity.max(0) as usize));
            0
        } else {
            -1
        }
    }

    pub fn pop_local_frame(&self) {
        if let Ok(mut frames) = self.local_frames.lock() {
            frames.pop();
        }
    }

    fn register_builtins(&self) {
        self.register_native("java/lang/Math", "min", "(II)I", 0);
        self.register_native("java/lang/Math", "max", "(II)I", 0);
        self.register_native("java/lang/Math", "abs", "(I)I", 0);
        self.register_native("java/lang/Math", "sqrt", "(D)D", 0);
        self.register_native("java/lang/System", "arraycopy", "(Ljava/lang/Object;ILjava/lang/Object;II)V", 0);
        self.register_native("android/os/SystemClock", "uptimeMillis", "()J", 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]́n
    fn test_jni_env_registration() {
        let env = JniEnv::new();
        let resolved = env.resolve_native("Java_java_lang_Math_min_II_I");
        assert!(resolved.is_some());
        let method = resolved.unwrap();
        assert_eq!(method.method_name, "min");
    }

    #[test]
    fn test_local_frames() {
        let env = JniEnv::new();
        assert_eq!(env.push_local_frame(16), 0);
        env.pop_local_frame();
    }
}
