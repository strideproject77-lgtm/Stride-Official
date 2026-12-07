use std::collections::HashMap;
use std::sync::Arc;
use dex_inspector::classes::{ClassInventory, EncodedMethod, EncodedField};
use crate::hierarchy::{ClassHierarchy, MethodId, FieldId};
use crate::heap::ManagedHeap;
use crate::interpreter::ArtVm;
use crate::exceptions::RuntimeStackTrace;

#[derive(Clone, Debug)]
pub struct MethodCode {
    pub owner_descriptor: String,
    pub name: String,
    pub descriptor: String,
    pub access_flags: u32,
    pub registers_size: u16,
    pub ins_size: u16,
    pub outs_size: u16,
    pub instructions: Vec<u16>,
    pub try_handlers: Vec<crate::exceptions::TryCatchHandler>,
}

pub struct AppClassLoader {
    inventories: Vec<ClassInventory>,
    methods: HashMap<String, MethodCode>,
    hierarchy: ClassHierarchy,
}

impl AppClassLoader {
    pub fn new() -> Self {
        Self {
            inventories: Vec::new(),
            methods: HashMap::new(),
            hierarchy: ClassHierarchy::new(),
        }
    }

    pub fn add_dex(&mut self, inventory: ClassInventory) {
        for class in &inventory.classes {
            self.hierarchy.register_class(
                class.descriptor.clone(),
                class.super_descriptor.clone(),
                class.interfaces.clone(),
            );

            for method in &class.direct_methods {
                let key = format!("{}->{}{}", class.descriptor, method.name, method.prototype);
                let code = MethodCode {
                    owner_descriptor: class.descriptor.clone(),
                    name: method.name.clone(),
                    descriptor: method.prototype.clone(),
                    access_flags: method.access_flags,
                    registers_size: method.registers_size,
                    ins_size: method.ins_size,
                    outs_size: method.outs_size,
                    instructions: method.instructions.clone(),
                    try_handlers: method.try_handlers.clone(),
                };
                self.methods.insert(key, code);

                self.hierarchy.register_method(MethodId {
                    owner: class.descriptor.clone(),
                    name: method.name.clone(),
                    prototype: method.prototype.clone(),
                    access_flags: method.access_flags,
                });
            }

            for method in &class.virtual_methods {
                let key = format!("{}->{}{}", class.descriptor, method.name, method.prototype);
                let code = MethodCode {
                    owner_descriptor: class.descriptor.clone(),
                    name: method.name.clone(),
                    descriptor: method.prototype.clone(),
                    access_flags: method.access_flags,
                    registers_size: method.registers_size,
                    ins_size: method.ins_size,
                    outs_size: method.outs_size,
                    instructions: method.instructions.clone(),
                    try_handlers: method.try_handlers.clone(),
                };
                self.methods.insert(key, code);

                self.hierarchy.register_method(MethodId {
                    owner: class.descriptor.clone(),
                    name: method.name.clone(),
                    prototype: method.prototype.clone(),
                    access_flags: method.access_flags,
                });
            }

            for field in &class.static_fields {
                self.hierarchy.register_field(FieldId {
                    owner: class.descriptor.clone(),
                    name: field.name.clone(),
                    descriptor: field.descriptor.clone(),
                    access_flags: field.access_flags,
                    is_static: true,
                });
            }

            for field in &class.instance_fields {
                self.hierarchy.register_field(FieldId {
                    owner: class.descriptor.clone(),
                    name: field.name.clone(),
                    descriptor: field.descriptor.clone(),
                    access_flags: field.access_flags,
                    is_static: false,
                });
            }
        }

        self.inventories.push(inventory);
    }

    pub fn get_method_code(&self, owner: &str, name: &str, proto: &str) -> Option<&MethodCode> {
        let key = format!("{}->{}{}", owner, name, proto);
        if let Some(code) = self.methods.get(&key) {
            return Some(code);
        }
        if let Some(parent) = self.hierarchy.get_superclass(owner) {
            return self.get_method_code(&parent, name, proto);
        }
        None
    }

    pub fn get_hierarchy(&self) -> &ClassHierarchy {
        &self.hierarchy
    }

    pub fn run_clinit(&self, class_descriptor: &str, heap: &mut ManagedHeap) -> Result<(), String> {
        if let Some(code) = self.get_method_code(class_descriptor, "<clinit>", "()V") {
            let mut vm = ArtVm::new(code.registers_size as usize);
            let mut stack = RuntimeStackTrace::new();
            vm.execute(code, self, heap, &mut stack)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_loader_basic() {
        let mut loader = AppClassLoader::new();
        assert_eq!(loader.methods.len(), 0);
    }
}
