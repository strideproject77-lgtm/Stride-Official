use std::collections::{HashMap, HashSet};
use crate::classes::{ClassInventory, EncodedMethod, MethodCode};
use crate::hierarchy::{ClassHierarchy, MethodSignature};
use crate::errors::{RuntimeError, Result};

#[derive(Clone, Debug)]
pub struct LoadedClass {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub interfaces: Vec<String>,
    pub access_flags: u32,
    pub methods: Vec<EncodedMethod>,
    pub static_fields_count: usize,
    pub instance_fields_count: usize,
}

pub struct AppClassLoader {
    classes: HashMap<String, LoadedClass>,
    method_codes: HashMap<(String, String, String), MethodCode>,
    hierarchy: ClassHierarchy,
}

impl AppClassLoader {
    pub fn new() -> Self {
        Self {
            classes: HashMap::new(),
            method_codes: HashMap::new(),
            hierarchy: ClassHierarchy::new(),
        }
    }

    pub fn load_inventory(&mut self, inventory: &ClassInventory) -> Result<()> {
        for class_def in inventory.classes() {
            let descriptor = class_def.descriptor.clone();
            if self.classes.contains_key(&descriptor) {
                return Err(RuntimeError::DuplicateClass(descriptor));
            }

            let super_descriptor = class_def.super_descriptor.clone();
            let interfaces = class_def.interfaces.clone();
            let access_flags = class_def.access_flags;

            let mut methods = Vec::new();
            for m in &class_def.direct_methods {
                methods.push(m.clone());
                if let Some(code) = &m.code {
                    let key = (descriptor.clone(), m.name.clone(), m.prototype.clone());
                    self.method_codes.insert(key, code.clone());
                }
            }
            for m in &class_def.virtual_methods {
                methods.push(m.clone());
                if let Some(code) = &m.code {
                    let key = (descriptor.clone(), m.name.clone(), m.prototype.clone());
                    self.method_codes.insert(key, code.clone());
                }
            }

            let loaded = LoadedClass {
                descriptor: descriptor.clone(),
                super_descriptor: super_descriptor.clone(),
                interfaces: interfaces.clone(),
                access_flags,
                methods,
                static_fields_count: class_def.static_fields.len(),
                instance_fields_count: class_def.instance_fields.len(),
            };

            self.hierarchy.register_class(
                descriptor.clone(),
                super_descriptor,
                interfaces,
                access_flags,
            )?;

            self.classes.insert(descriptor, loaded);
        }

        self.hierarchy.link_hierarchies()?;
        Ok(())
    }

    pub fn get_method_code(&self, owner: &str, name: &str, proto: &str) -> Option<&MethodCode> {
        self.method_codes.get(&(owner.to_string(), name.to_string(), proto.to_string()))
    }

    pub fn find_class(&self, descriptor: &str) -> Option<&LoadedClass> {
        self.classes.get(descriptor)
    }

    pub fn hierarchy(&self) -> &ClassHierarchy {
        &self.hierarchy
    }
}
