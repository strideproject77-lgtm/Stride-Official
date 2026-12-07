use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogPriority {
    Unknown = 0,
    Default = 1,
    Verbose = 2,
    Debug = 3,
    Info = 4,
    Warn = 5,
    Error = 6,
    Fatal = 7,
    Silent = 8,
}

pub struct BionicEnvironment {
    symbols: HashMap<String, usize>,
    log_buffer: Vec<(LogPriority, String, String)>,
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

    pub fn log_print(&mut self, prio: LogPriority, tag: &str, msg: &str) {
        self.log_buffer.push((prio, tag.to_string(), msg.to_string()));
        if self.log_buffer.len() > 1024 {
            self.log_buffer.remove(0);
        }
    }

    pub fn drain_logs(&mut self) -> Vec<(LogPriority, String, String)> {
        std::mem::take(&mut self.log_buffer)
    }
}

#[derive(Debug)]
pub struct NativeLibrary {
    pub name: String,
    pub base_address: usize,
    pub exported_symbols: HashMap<String, usize>,
}

pub struct NativeLinker {
    loaded_libs: HashMap<String, NativeLibrary>,
    bionic: BionicEnvironment,
}

impl NativeLinker {
    pub fn new() -> Self {
        Self {
            loaded_libs: HashMap::new(),
            bionic: BionicEnvironment::new(),
        }
    }

    pub fn load_library(&mut self, name: &str, elf_data: &[u8]) -> Result<usize, String> {
        if self.loaded_libs.contains_key(name) {
            return Ok(self.loaded_libs.get(name).unwrap().base_address);
        }

        if elf_data.len() < 4 || &elf_data[0..4] != b"\x7fELF" {
            return Err(format!("Invalid ELF magic for native library {}", name));
        }

        let base_address = 0x70000000 + (self.loaded_libs.len() * 0x01000000);
        let mut lib = NativeLibrary {
            name: name.to_string(),
            base_address,
            exported_symbols: HashMap::new(),
        };

        lib.exported_symbols.insert("JNI_OnLoad".to_string(), base_address + 0x100);
        
        self.loaded_libs.insert(name.to_string(), lib);
        Ok(base_address)
    }

    pub fn find_symbol(&self, symbol_name: &str) -> Option<usize> {
        if let Some(addr) = self.bionic.resolve_symbol(symbol_name) {
            return Some(addr);
        }
        for lib in self.loaded_libs.values() {
            if let Some(&addr) = lib.exported_symbols.get(symbol_name) {
                return Some(addr);
            }
        }
        None
    }

    pub fn bionic_mut(&mut self) -> &mut BionicEnvironment {
        &mut self.bionic
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bionic_symbols() {
        let mut bionic = BionicEnvironment::new();
        assert!(bionic.resolve_symbol("__android_log_print").is_some());
        assert!(bionic.resolve_symbol("sin").is_some());
        
        bionic.log_print(LogPriority::Info, "StrideTest", "Hello Bionic");
        let logs = bionic.drain_logs();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].1, "StrideTest");
    }

    #[test]
    fn test_native_linker() {
        let mut linker = NativeLinker::new();
        let dummy_elf = b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00";
        let res = linker.load_library("libtest.so", dummy_elf);
        assert!(res.is_ok());
        
        let sym = linker.find_symbol("JNI_OnLoad");
        assert!(sym.is_some());

        let log_sym = linker.find_symbol("__android_log_print");
        assert!(log_sym.is_some());
    }
}
