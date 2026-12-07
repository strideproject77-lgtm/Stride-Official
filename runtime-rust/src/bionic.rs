use std::collections::HashMap;
use std::ffi::c_void;

pub struct BionicEnvironment {
    symbols: HashMap<String, *const c_void>,
    log_buffer: Vec<String>,
}

impl BionicEnvironment {
    pub fn new() -> Self {
        let mut env = Self {
            symbols: HashMap::new(),
            log_buffer: Vec::new(),
        };
        env.register_default_symbols();
        env
    }

    fn register_default_symbols(&mut self) {
        self.symbols.insert("__android_log_print".to_string(), __android_log_print as *const c_void);
        self.symbols.insert("__android_log_write".to_string(), __android_log_write as *const c_void);
        self.symbols.insert("sin".to_string(), sin_impl as *const c_void);
        self.symbols.insert("cos".to_string(), cos_impl as *const c_void);
        self.symbols.insert("strlen".to_string(), strlen_impl as *const c_void);
    }

    pub fn resolve_symbol(&self, name: &str) -> Option<*const c_void> {
        self.symbols.get(name).copied()
    }

    pub fn register_symbol(&mut self, name: String, ptr: *const c_void) {
        self.symbols.insert(name, ptr);
    }

    pub fn get_logs(&self) -> &[String] {
        &self.log_buffer
    }
}

unsafe extern "C" fn __android_log_print(_prio: i32, tag: *const i8, fmt: *const i8) -> i32 {
    if !tag.is_null() && !fmt.is_null() {
        // Bionic log stub
        1
    } else {
        -1
    }
}

unsafe extern "C" fn __android_log_write(_prio: i32, tag: *const i8, text: *const i8) -> i32 {
    if !tag.is_null() && !text.is_null() {
        1
    } else {
        -1
    }
}

unsafe extern "C" fn sin_impl(x: f64) -> f64 {
    x.sin()
}

unsafe extern "C" fn cos_impl(x: f64) -> f64 {
    x.cos()
}

unsafe extern "C" fn strlen_impl(s: *const u8) -> usize {
    if s.is_null() {
        return 0;
    }
    let mut len = 0;
    while unsafe { *s.add(len) } != 0 {
        len += 1;
    }
    len
}

pub struct NativeLinker {
    loaded_libraries: HashMap<String, BionicEnvironment>,
}

impl NativeLinker {
    pub fn new() -> Self {
        Self {
            loaded_libraries: HashMap::new(),
        }
    }

    pub fn load_library(&mut self, name: &str) -> bool {
        if self.loaded_libraries.contains_key(name) {
            return true;
        }
        let env = BionicEnvironment::new();
        self.loaded_libraries.insert(name.to_string(), env);
        true
    }

    pub fn find_symbol(&self, name: &str) -> Option<*const c_void> {
        for env in self.loaded_libraries.values() {
            if let Some(ptr) = env.resolve_symbol(name) {
                return Some(ptr);
            }
        }
        None
    }
}

#[cfg(test)]
tests {
    use super::*;

    #[test]
    test_bionic_symbols() {
        let env = BionicEnvironment::new();
        assert!(env.resolve_symbol("__android_log_print").is_some());
        assert!(env.resolve_symbol("sin").is_some());
    }

    #[test]
    test_native_linker() {
        let mut linker = NativeLinker::new();
        assert!(linker.load_library("libm.so"));
        assert!(linker.find_symbol("sin").is_some());
    }
}
