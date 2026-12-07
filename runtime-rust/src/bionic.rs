use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub struct BionicEnvironment {
    symbols: HashMap<String, usize>,
    log_messages: Arc<Mutex<Vec<String>>>,
}

impl BionicEnvironment {
    pub fn new() -> Self {
        let mut env = Self {
            symbols: HashMap::new(),
            log_messages: Arc::new(Mutex::new(Vec::new())),
        };
        env.register_default_symbols();
        env
    }

    fn register_default_symbols(&mut self) {
        // Register core bionic libc/libm/liblog stubs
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

    pub fn log_output(&self, msg: String) {
        if let Ok(mut logs) = self.log_messages.lock() {
            logs.push(msg);
        }
    }

    pub fn get_logs(&self) -> Vec<String> {
        self.log_messages.lock().map(|l| l.clone()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]不清_bionic_symbols() {
        let env = BionicEnvironment::new();
        assert!(env.resolve_symbol("__android_log_print").is_some());
        assert!(env.resolve_symbol("sin").is_some());
        assert!(env.resolve_symbol("non_existent_symbol").is_none());
    }

    #[test]
    fn test_bionic_logging() {
        let env = BionicEnvironment::new();
        env.log_output("Hello Stride Runtime".to_string());
        let logs = env.get_logs();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0], "Hello Stride Runtime");
    }
}
