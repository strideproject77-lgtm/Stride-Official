use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct BionicEnvironment {
    symbols: HashMap<String, usize>,
}

impl Default for BionicEnvironment {
    fn default() -> Self {
        let mut env = Self {
            symbols: HashMap::new(),
        };
        env.register_core_symbols();
        env
    }
}

impl BionicEnvironment {
    pub fn new() -> Self {
        Self::default()
    }

    fn register_core_symbols(&mut self) {
        // Log symbols
        self.symbols.insert("__android_log_print".to_string(), 0x1000);
        self.symbols.insert("__android_log_write".to_string(), 0x1040);
        self.symbols.insert("__android_log_vprint".to_string(), 0x1080);

        // Libm symbols
        self.symbols.insert("sin".to_string(), 0x2000);
        self.symbols.insert("cos".to_string(), 0x2040);
        self.symbols.insert("tan".to_string(), 0x2080);
        self.symbols.insert("atan2".to_string(), 0x20C0);
        self.symbols.insert("sqrt".to_string(), 0x2100);
        self.symbols.insert("pow".to_string(), 0x2140);
        self.symbols.insert("floor".to_string(), 0x2180);
        self.symbols.insert("ceil".to_string(), 0x21C0);

        // Libc symbols
        self.symbols.insert("strlen".to_string(), 0x3000);
        self.symbols.insert("memcpy".to_string(), 0x3040);
        self.symbols.insert("memset".to_string(), 0x3080);
        self.symbols.insert("memmove".to_string(), 0x30C0);
        self.symbols.insert("strcmp".to_string(), 0x3100);
        self.symbols.insert("abort".to_string(), 0x3140);
        self.symbols.insert("dlopen".to_string(), 0x3180);
        self.symbols.insert("dlsym".to_string(), 0x31C0);
    }

    pub fn resolve_symbol(&self, name: &str) -> Option<usize> {
        self.symbols.get(name).copied()
    }

    pub fn register_symbol(&mut self, name: String, addr: usize) {
        self.symbols.insert(name, addr);
    }
}

#[derive(Debug, Clone)]
pub struct NativeLinker {
    env: BionicEnvironment,
    loaded_libraries: HashMap<String, Vec<u8>>,
}

impl Default for NativeLinker {
    fn default() -> Self {
        Self {
            env: BionicEnvironment::new(),
            loaded_libraries: HashMap::new(),
        }
    }
}

impl NativeLinker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn load_library(&mut self, name: &str, elf_data: Vec<u8>) -> Result<(), String> {
        if elf_data.len() < 4 || &elf_data[0..4] != b"\x7fELF" {
            return Err(format!("Invalid ELF magic for native library: {}", name));
        }
        self.loaded_libraries.insert(name.to_string(), elf_data);
        Ok(())
    }

    pub fn resolve(&self, symbol_name: &str) -> Option<usize> {
        self.env.resolve_symbol(symbol_name)
    }

    pub fn loaded_count(&self) -> usize {
        self.loaded_libraries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bionic_symbol_resolution() {
        let env = BionicEnvironment::new();
        assert!(env.resolve_symbol("__android_log_print").is_some());
        assert!(env.resolve_symbol("sin").is_some());
        assert!(env.resolve_symbol("strlen").is_some());
        assert!(env.resolve_symbol("nonexistent_symbol").is_none());
    }

    #[test]
    fn test_native_linker_loading() {
        let mut linker = NativeLinker::new();
        let dummy_elf = vec![0x7f, b'E', b'L', b'F', 0x02, 0x01, 0x01, 0x00];
        assert!(linker.load_library("libtest.so", dummy_elf).is_ok());
        assert_eq!(linker.loaded_count(), 1);
        assert!(linker.resolve("abort").is_some());
    }
}
