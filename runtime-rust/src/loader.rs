use std::collections::HashMap;
use dex_inspector::classes::{ClassInventory, ClassDefinition, MethodDefinition, FieldDefinition};
use crate::hierarchy::ClassHierarchy;

#[derive(Debug, Clone)]
pub struct MethodCode {
    pub registers_size: u16,
    pub ins_size: u16,
    pub outs_size: u16,
    pub instructions: Vec<u16>,
    pub access_flags: u32,
}

pub struct AppClassLoader {
    hierarchy: ClassHierarchy,
    methods: HashMap<String, MethodCode>,
}

impl AppClassLoader {
    pub fn new() -> Self {
        Self {
            hierarchy: ClassHierarchy::new(),
            methods: HashMap::new(),
        }
    }

    pub fn load_dex(&mut self, inventory: &ClassInventory) -> Result<(), String> {
        for class in inventory.classes() {
            self.hierarchy.register_class(class.clone())?;
            for method in class.methods() {
                let key = format!("{}.{}:{}", class.descriptor(), method.name(), method.prototype());
                let code = MethodCode {
                    registers_size: 4,
                    ins_size: 1,
                    outs_size: 0,
                    instructions: vec![],
                    access_flags: method.access_flags(),
                };
                self.methods.insert(key, code);
            }
        }
        Ok(())
    }

    pub fn get_method_code(&self, owner: &str, name: &str, proto: &str) -> Option<&MethodCode> {
        let key = format!("{}.{}:{}", owner, name, proto);
        self.methods.get(&key)
    }

    pub fn hierarchy(&self) -> &ClassHierarchy {
        &self.hierarchy
    }
}
