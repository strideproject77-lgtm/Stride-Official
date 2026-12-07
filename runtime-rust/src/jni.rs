// JNI Native Subsystem implementation for Stride Runtime

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JniValue {
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    Object(Option<usize>),
    Void,
}

pub struct JniEnv {
    local_references: Vec<Vec<Option<usize>>>,
    method_registry: HashMap<String, fn(&mut JniEnv, &[JniValue]) -> JniValue>,
}

impl JniEnv {
    pub fn new() -> Self {
        let mut env = Self {
            local_references: vec![Vec::new()],
            method_registry: HashMap::new(),
        };
        env.register_builtins();
        env
    }

    pub fn push_local_frame(&mut self, capacity: usize) -> Result<(), &'static str> {
        if self.local_references.len() > 256 {
            return Err("JniEnv local reference frame stack overflow");
        }
        let mut frame = Vec::with_capacity(capacity);
        frame.resize(capacity, None);
        self.local_references.push(frame);
        Ok(())
    }

    pub fn pop_local_frame(&mut self, _result: Option<usize>) -> Result<Option<usize>, &'static str> {
        if self.local_references.len() <= 1 {
            return Err("JniEnv cannot pop initial local reference frame");
        }
        self.local_references.pop();
        Ok(None)
    }

    pub fn register_native(&mut self, name: &str, f: fn(&mut JniEnv, &[JniValue]) -> JniValue) {
        self.method_registry.insert(name.to_string(), f);
    }

    pub fn invoke_native(&mut self, name: &str, args: &[JniValue]) -> Result<JniValue, &'static str> {
        if let Some(f) = self.method_registry.get(name) {
            Ok(f(self, args))
        } else {
            Err("JNI native method not found")
        }
    }

    pub fn mangle_symbol(class_name: &str, method_name: &str, signature: &str) -> String {
        let formatted_class = class_name.replace('/', "_").replace('.', "_");
        let formatted_method = method_name.replace('_', "_1");
        let sig_mangled = signature
            .replace('(', '_')
            .replace(')', '_')
            .replace(';', '_')
            .replace('[', '_')
            .replace('/', "_");
        format!("Java_{}_{}__{}", formatted_class, formatted_method, sig_mangled)
    }

    pub fn parse_signature_argument_count(signature: &str) -> Result<usize, &'static str> {
        if !signature.starts_with('(') {
            return Err("Invalid JNI signature: missing opening parenthesis");
        }
        let mut count = 0;
        let mut chars = signature.chars().peekable();
        chars.next(); // consume '('

        while let Some(&c) = chars.peek() {
            if c == ')' {
                chars.next();
                return Ok(count);
            }
            match c {
                'B' | 'C' | 'D' | 'F' | 'I' | 'J' | 'S' | 'Z' => {
                    chars.next();
                    count += 1;
                }
                'L' => {
                    chars.next();
                    while let Some(&nc) = chars.peek() {
                        chars.next();
                        if nc == ';' {
                            break;
                        }
                    }
                    count += 1;
                }
                '[' => {
                    chars.next();
                    while let Some(&nc) = chars.peek() {
                        if nc == '[' {
                            chars.next();
                        } else if nc == 'L' {
                            chars.next();
                            while let Some(&inner_c) = chars.peek() {
                                chars.next();
                                if inner_c == ';' {
                                    break;
                                }
                            }
                            break;
                        } else {
                            chars.next();
                            break;
                        }
                    }
                    count += 1;
                }
                _ => return Err("Invalid JNI signature character"),
            }
        }
        Err("Invalid JNI signature: missing closing parenthesis")
    }

    fn register_builtins(&mut self) {
        self.register_native("java_lang_Math_abs_I", |_env, args<b>
            match args.get(0) {
                Some(JniValue::Int(v)) => JniValue::Int(v.abs()),
                _ => JniValue::Int(0),
            }
        });
        self.register_native("java_lang_Math_max_II", |_env, args<b>
            match (args.get(0), args.get(1)) {
                (Some(JniValue::Int(a)), Some(JniValue::Int(b))) => JniValue::Int((*a).max(*b)),
                _ => JniValue::Int(0),
            }
        });
        self.register_native("java_lang_Math_min_II", |_env, args<b>
            match (args.get(0), args.get(1)) {
                (Some(JniValue::Int(a)), Some(JniValue::Int(b))) => JniValue::Int((*a).min(*b)),
                _ => JniValue::Int(0),
            }
        });
        self.register_native("android_os_SystemClock_uptimeMillis__J", |_env, _args<b>
            JniValue::Long(123456789)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jni_local_frames() {
        let mut env = JniEnv::new();
        assert!(env.push_local_frame(16).is_ok());
        assert!(env.pop_local_frame(None).is_ok());
        assert!(env.pop_local_frame(None).is_err());
    }

    #[test]
    fn test_jni_symbol_mangling() {
        let mangled = JniEnv::mangle_symbol("com/example/App", "nativeMethod", "(ILjava/lang/String;)V");
        assert_eq!(mangled, "Java_com_example_App_nativeMethod___ILjava_lang_String__V");
    }

    #[test]
    fn test_signature_parsing() {
        assert_eq!(JniEnv::parse_signature_argument_count("()V").unwrap(), 0);
        assert_eq!(JniEnv::parse_signature_argument_count("(I)I").unwrap(), 1);
        assert_eq!(JniEnv::parse_signature_argument_count("(ILjava/lang/String;[B)Z").unwrap(), 3);
        assert_eq!(JniEnv::parse_signature_argument_count("([[IDLjava/lang/Object;)V").unwrap(), 4);
        assert!(JniEnv::parse_signature_argument_count("invalid").is_err());
    }

    #[test]
    fn test_builtins() {
        let mut env = JniEnv::new();
        let res = env.invoke_native("java_lang_Math_abs_I", &[JniValue::Int(-42)]);
        assert_eq!(res.unwrap(), JniValue::Int(42));

        let res_max = env.invoke_native("java_lang_Math_max_II", &[JniValue::Int(10), JniValue::Int(20)]);
        assert_eq!(res_max.unwrap(), JniValue::Int(20));

        let uptime = env.invoke_native("android_os_SystemClock_uptimeMillis__J", &[]);
        assert_eq!(uptime.unwrap(), JniValue::Long(123456789));
    }
}
