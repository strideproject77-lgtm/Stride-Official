use std::collections::HashMap;

pub struct BionicEnvironment {
    symbols: HashMap<String, usize>,
}

impl BionicEnvironment {
    pub fn new() -> Self {
        let mut symbols = HashMap::new();
        symbols.insert("__android_log_print".to_string(), 0x1000);
        symbols.insert("__android_log_write".to_string(), 0x1040);
        symbols.insert("sin".to_string(), 0x2000);
        symbols.insert("cos".to_string(), 0x2040);
        symbols.insert("tan".to_string(), 0x2080);
        symbols.insert("strlen".to_string(), 0x3000);
        symbols.insert("abort".to_string(), 0x3040);
        Self { symbols }
    }

    pub fn resolve_symbol(&self, name: &str) -> Option<usize> {
        self.symbols.get(name).copied()
    }

    pub fn register_symbol(&mut self, name: &str, addr: usize) {
        self.symbols.insert(name.to_string(), addr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bionic_resolution() {
        let env = BionicEnvironment::new();
        assert_eq!(env.resolve_symbol("__android_log_print"), Some(0x1000));
        assert_eq!(env.resolve_symbol("sin"), Some(0x2000));
        assert_eq!(env.resolve_symbol("nonexistent"), None);
    }
}
