use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct JniValue {
    pub tag: char,
    pub data: i64,
}

impl JniValue {
    pub fn int_val(v: i32) -> Self {
        Self { tag: 'I', data: v as i64 }
    }

    pub fn long_val(v: i64) -> Self {
        Self { tag: 'J', data: v }
    }

    pub fn float_val(v: f32) -> Self {
        Self { tag: 'F', data: v.to_bits() as i64 }
    }

    pub fn double_val(v: f64) -> Self {
        Self { tag: 'D', data: v.to_bits() as i64 }
    }

    pub fn object_val(v: u32) -> Self {
        Self { tag: 'L', data: v as i64 }
    }

    pub fn as_int(&self) -> i32 {
        self.data as i32
    }

    pub fn as_long(&self) -> i64 {
        self.data
    }

    pub fn as_float(&self) -> f32 {
        f32::from_bits(self.data as u32)
    }

    pub fn as_double(&self) -> f64 {
        f64::from_bits(self.data as u64)
    }

    pub fn as_object(&self) -> u32 {
        self.data as u32
    }
}

pub trait NativeMethod: Send + Sync {
    fn invoke(&self, env: &mut JniEnv, args: &[JniValue]) -> JniValue;
}

struct RegisteredNative {
    name: String,
    sig: String,
    func: Arc<dyn NativeMethod>,
}

pub struct JniEnv {
    natives: HashMap<String, RegisteredNative>,
    local_frames: Vec<Vec<u32>>,
    exception_pending: bool,
    exception_message: String,
}

impl JniEnv {
    pub fn new() -> Self {
        let mut env = Self {
            natives: HashMap::new(),
            local_frames: vec![Vec::new()],
            exception_pending: false,
            exception_message: String::new(),
        };
        env.register_builtin_methods();
        env
    }

    pub fn register_native(&mut self, class: &str, name: &str, sig: &str, func: Arc<dyn NativeMethod>) {
        let key = format!("Java_{}_{}", class.replace('/', "_"), name);
        self.natives.insert(key, RegisteredNative {
            name: name.to_string(),
            sig: sig.to_string(),
            func,
        });
    }

    pub fn find_native(&self, symbol: &str) -> Option<Arc<dyn NativeMethod>> {
        self.natives.get(symbol).map(|n| n.func.clone())
    }

    pub fn push_local_frame(&mut self, capacity: i32) -> i32 {
        if capacity < 0 {
            return -1;
        }
        self.local_frames.push(Vec::with_capacity(capacity as usize));
        0
    }

    pub fn pop_local_frame(&mut self, result: u32) -> u32 {
        if self.local_frames.len() > 1 {
            self.local_frames.pop();
        }
        result
    }

    pub fn throw_new(&mut self, message: &str) {
        self.exception_pending = true;
        self.exception_message = message.to_string();
    }

    pub fn exception_check(&self) -> bool {
        self.exception_pending
    }

    pub fn exception_clear(&mut self) {
        self.exception_pending = false;
        self.exception_message.clear();
    }

    fn register_builtin_methods(&mut self) {
        struct MathSqrt;
        impl NativeMethod for MathSqrt {
            fn invoke(&self, _env: &mut JniEnv, args: &[JniValue]) -> JniValue {
                if let Some(arg) = args.first() {
                    let val = arg.as_double();
                    JniValue::double_val(val.sqrt())
                } else {
                    JniValue::double_val(0.0)
                }
            }
        }
        self.register_native("java/lang/Math", "sqrt", "(D)D", Arc::new(MathSqrt));

        struct SystemUptime;
        impl NativeMethod for SystemUptime {
            fn invoke(&self, _env: &mut JniEnv, _args: &[JniValue]) -> JniValue {
                JniValue::long_val(123456789)
            }
        }
        self.register_native("android/os/SystemClock", "uptimeMillis", "()J", Arc::new(SystemUptime));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]体が
    fn test_jni_env_basics() {
        let mut env = JniEnv::new();
        assert!(!env.exception_check());
        env.throw_new("java/lang/RuntimeException");
        assert!(env.exception_check());
        env.exception_clear();
        assert!(!env.exception_check());
    }

    #[test]
    fn test_builtin_natives() {
        let env = JniEnv::new();
        let sqrt_native = env.find_native("Java_java_lang_Math_sqrt");
        assert!(sqrt_native.is_some());

        let mut env_mut = JniEnv::new();
        let res = sqrt_native.unwrap().invoke(&mut env_mut, &[JniValue::double_val(9.0)]);
        assert_eq!(res.as_double(), 3.0);
    }
}
