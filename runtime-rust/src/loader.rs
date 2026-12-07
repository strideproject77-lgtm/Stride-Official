use std::collections::HashMap;
use std::sync::Arc;
use dex_inspector::classes::{ClassInventory, ClassDefinition, EncodedMethod};
use dex_inspector::dex::DexFile;
use crate::hierarchy::{ClassHierarchy, MethodRef};
use crate::exceptions::RuntimeStackTrace;
use crate::heap::ManagedHeap;
use crate::interpreter::ArtVm;
use crate::jni::JniEnv;

#[derive(Debug, Clone)]
pub struct MethodCode {
    pub owner: String,
    pub name: String,
    pub descriptor: String,
    pub access_flags: u32,
    pub registers_size: u16,
    pub ins_size: u16,
    pub outs_size: u16,
    pub instructions: Vec<u16>,
}

pub struct AppClassLoader {
    pub inventories: Vec<ClassInventory>,
    pub methods: HashMap<String, MethodCode>,
    pub hierarchy: ClassHierarchy,
}

impl AppClassLoader {
    pub fn new() -> Self {
        Self {
            inventories: Vec::new(),
            methods: HashMap::new(),
            hierarchy: ClassHierarchy::new(),
        }
    }

    pub fn load_dex(&mut self, dex: &DexFile) -> Result<(), String> {
        let inventory = ClassInventory::parse(dex)?;
        for class in &inventory.classes {
            self.hierarchy.register_class(class.clone())?;
            for method in &class.direct_methods {
                self.index_method(&class.descriptor, method)?;
            }
            for method in &class.virtual_methods {
                self.index_method(&class.descriptor, method)?;
            }
        }
        self.inventories.push(inventory);
        Ok(())
    }

    fn index_method(&mut self, owner: &str,
                    method: &EncodedMethod) -> Result<(), String> {
        let key = format!("{}->{}{}", owner, method.name, method.descriptor);
        let code = MethodCode {
            owner: owner.to_string(),
            name: method.name.clone(),
            descriptor: method.descriptor.clone(),
            access_flags: method.access_flags,
            registers_size: method.code.as_ref().map(|c| c.registers_size).unwrap_or(0),
            ins_size: method.code.as_ref().map(|c| c.ins_size).unwrap_or(0),
            outs_size: method.code.as_ref().map(|c| c.outs_size).unwrap_or(0),
            instructions: method.code.as_ref().map(|c| c.instructions.clone()).unwrap_or_default(),
        };
        self.methods.insert(key, code);
        Ok(())
    }

    pub fn run_clinit(&self, heap: &mut ManagedHeap, jni: &mut JniEnv) -> Result<(), String> {
        for inventory in &self.inventories {
            for class in &inventory.classes {
                let clinit_key = format!("{}-><clinit>()V", class.descriptor);
                if let Some(method) = self.methods.get(&clinit_key) {
                    if !method.instructions.is_empty() {
                        let mut vm = ArtVm::new();
                        vm.execute(method, &self.methods, heap, jni)?;
                    }
                }
            }
        }
        Ok(())
    }
}
