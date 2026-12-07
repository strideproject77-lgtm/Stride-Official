use std::collections::HashMap;

pub struct BionicEnvironment {
    symbols: HashMap<String, usize>,
}

impl BionicEnvironment {
    pub fn new() -> Self {
        let mut env = Self {
            symbols: HashMap::new(),
        };
        env.register_standard_symbols();
        env
    }

    pub fn register_standard_symbols(&mut self) {
        // libc / libm / liblog stubs
        self.symbols.insert("__android_log_print".to_string(), 0x1000);
        self.symbols.insert("__android_log_write".to_string(), 0x1040);
        self.symbols.insert("sin".to_string(), 0x2000);
        self.symbols.insert("cos".to_string(), 0x2040);
        self.symbols.insert("tan".to_string(), 0x2080);
        self.symbols.insert("sqrt".to_string(), 0x2100);
        self.symbols.insert("strlen".to_string(), 0x3000);
        self.symbols.insert("abort".to_string(), 0x3040);
    }

    pub fn resolve_symbol(&self, name: &str) -> Option<usize> {
        self.symbols.get(name).copied()
    }

    pub fn register_symbol(&mut self, name: String, addr: usize) {
        self.symbols.insert(name, addr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    test_bionic_resolution() {
        let env = BionicEnvironment::new();
        assert!(env.resolve_symbol("sin").is_some());
        assert!(env.resolve_symbol("__android_log_print").is_some());
        assert!(env.resolve_symbol("nonexistent_symbol").is_none());
    }
}
