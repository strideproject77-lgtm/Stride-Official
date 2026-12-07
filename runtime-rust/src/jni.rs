use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug)]
pub struct JniValue {
    pub tag: char,
    pub val: i64,
}

pub struct JniEnv {
    local_frames: Vec<HashMap<String, JniValue>>,
    native_registry: Arc<Mutex<HashMap<String, extern "C" fn()>>>,
}

impl JniEnv {
    pub fn new() -> Self {
        let mut env = Self {
            local_frames: Vec::new(),
            native_registry: Arc::new(Mutex::new(HashMap::new())),
        };
        env.push_local_frame();
        env.register_builtin_natives();
        env
    }

    pub fn push_local_frame(&mut self) {
        self.local_frames.push(HashMap::new());
    }

    pub fn pop_local_frame(&mut self) {
        if self.local_frames.len() > 1 {
            self.local_frames.pop();
        }
    }

    pub fn register_native(&mut self, symbol: &str, func: extern "C" fn()) {
        if let Ok(mut reg) = self.native_registry.lock() {
            reg.insert(symbol.to_string(), func);
        }
    }

    pub fn lookup_native(&self, symbol: &str) -> Option<extern "C" fn()> {
        if let Ok(reg) = self.native_registry.lock() {
            reg.get(symbol).copied()
        } else {
            None
        }
    }

    fn register_builtin_natives(&mut self) {
        extern "C" fn dummy_native() {}
        self.register_native("Java_java_lang_Math_abs__I", dummy_native);
        self.register_native("Java_java_lang_Math_sqrt__D", dummy_native);
    }

    pub fn invoke_math_builtin(&self, name: &str, arg: i64) -> Option<i64> {
        match name {
            "abs" => Some(if arg < 0 { -arg } else { arg }),
            "sqrt" => Some((arg as f64).sqrt() as i64),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]体が_test_jni_env_lifecycle() {
        let mut env = JniEnv::new();
        env.push_local_frame();
        env.pop_local_frame();
        assert!(env.lookup_native("Java_java_lang_Math_abs__I").is_some());
        assert_eq!(env.invoke_math_builtin("abs", -42), Some(42));
    }
}
