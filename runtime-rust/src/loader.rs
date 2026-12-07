use std::collections::HashMap;
use std::sync::Arc;

use dex_inspector::classes::{ClassInventory, EncodedMethod};
use crate::hierarchy::{ClassHierarchy, MethodSignature};
use crate::heap::ManagedHeap;
use crate::interpreter::ArtVm;
use crate::jni::JniEnv;

#[derive(Debug, Clone)]
pub struct MethodCode {
    pub owner_descriptor: String,
    pub name: String,
    pub signature: MethodSignature,
    pub access_flags: u32,
    pub registers_size: u16,
    pub ins_size: u16,
    pub outs_size: u16,
    pub instructions: Vec<u16>,
    pub try_handlers: Vec<crate::exceptions::TryHandler>,
}

#[derive(Debug, Clone)]
pub struct FieldMetadata {
    pub owner_descriptor: String,
    pub name: String,
    pub descriptor: String,
    pub access_flags: u32,
    pub is_static: bool,
}

pub struct AppClassLoader {
    inventories: Vec<ClassInventory>,
    method_map: HashMap<(String, String, MethodSignature), MethodCode>,
    field_map: HashMap<(String, String), FieldMetadata>,
    hierarchy: ClassHierarchy,
    clinit_executed: HashMap<String, bool>,
}

impl AppClassLoader {
    pub fn new() -> Self {
        Self {
            inventories: Vec::new(),
            method_map: HashMap::new(),
            field_map: HashMap::new(),
            hierarchy: ClassHierarchy::new(),
            clinit_executed: HashMap::new(),
        }
    }

    pub fn add_dex_inventory(&mut self, inventory: ClassInventory) -> Result<(), String> {
        for class_def in &inventory.classes {
            self.hierarchy.register_class(class_def.clone())?;

            for field in &class_def.fields {
                let metadata = FieldMetadata {
                    owner_descriptor: class_def.descriptor.clone(),
                    name: field.name.clone(),
                    descriptor: field.descriptor.clone(),
                    access_flags: field.access_flags,
                    is_static: field.is_static,
                };
                self.field_map.insert((class_def.descriptor.clone(), field.name.clone()), metadata);
            }

            for method in &class_def.methods {
                let sig = MethodSignature {
                    name: method.name.clone(),
                    descriptor: method.descriptor.clone(),
                };

                let code = if let Some(code_item) = &method.code {
                    MethodCode {
                        owner_descriptor: class_def.descriptor.clone(),
                        name: method.name.clone(),
                        signature: sig.clone(),
                        access_flags: method.access_flags,
                        registers_size: code_item.registers_size,
                        ins_size: code_item.ins_size,
                        outs_size: code_item.outs_size,
                        instructions: code_item.instructions.clone(),
                        try_handlers: code_item.try_handlers.iter().map(|th| {
                            crate::exceptions::TryHandler {
                                start_addr: th.start_addr,
                                end_addr: th.end_addr,
                                catch_type_index: th.catch_type_index,
                                handler_addr: th.handler_addr,
                            }
                        }).collect(),
                    }
                } else {
                    MethodCode {
                        owner_descriptor: class_def.descriptor.clone(),
                        name: method.name.clone(),
                        signature: sig.clone(),
                        access_flags: method.access_flags,
                        registers_size: 0,
                        ins_size: 0,
                        outs_size: 0,
                        instructions: Vec::new(),
                        try_handlers: Vec::new(),
                    }
                };

                self.method_map.insert((class_def.descriptor.clone(), method.name.clone(), sig.clone()), code);
                self.hierarchy.register_method(&class_def.descriptor, method.clone())?;
            }
        }

        self.inventories.push(inventory);
        Ok(())
    }

    pub fn resolve_method(&self, owner: &str, name: &str, sig: &MethodSignature) -> Option<&MethodCode> {
        if let Some(code) = self.method_map.get(&(owner.to_string(), name.to_string(), sig.clone())) {
            return Some(code);
        }
        if let Some(parent) = self.hierarchy.get_superclass(owner) {
            return self.resolve_method(&parent, name, sig);
        }
        None
    }

    pub fn resolve_field(&self, owner: &str, name: &str) -> Option<&FieldMetadata> {
        if let Some(field) = self.field_map.get(&(owner.to_string(), name.to_string())) {
            return Some(field);
        }
        if let Some(parent) = self.hierarchy.get_superclass(owner) {
            return self.resolve_field(&parent, name);
        }
        None
    }

    pub fn execute_clinit(
        &mut self,
        class_descriptor: &str,
        heap: &mut ManagedHeap,
        jni_env: &mut JniEnv,
    ) -> Result<(), String> {
        if *self.clinit_executed.get(class_descriptor).unwrap_or(&false) {
            return Ok(());
        }

        self.clinit_executed.insert(class_descriptor.to_string(), true);

        let sig = MethodSignature {
            name: "<clinit>".to_string(),
            descriptor: "()V".to_string(),
        };

        if let Some(code) = self.resolve_method(class_descriptor, "<clinit>", &sig) {
            if !code.instructions.is_empty() {
                let mut vm = ArtVm::new(code.registers_size);
                vm.execute(&code.instructions, heap, jni_env)?;
            }
        }

        Ok(())
    }

    pub fn get_hierarchy(&self) -> &ClassHierarchy {
        &self.hierarchy
    }
}
