use std::collections::HashMap;
use std::sync::Arc;

use crate::classes::{ClassInventory, EncodedMethod};
use crate::hierarchy::{ClassHierarchy, MethodSignature};
use crate::interpreter::MethodCode;

#[derive(Debug, Clone)]
pub struct LoadedClass {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub interfaces: Vec<String>,
    pub access_flags: u32,
    pub direct_methods: Vec<EncodedMethod>,
    pub virtual_methods: Vec<EncodedMethod>,
    pub code_map: HashMap<MethodSignature, MethodCode>,
}

pub struct AppClassLoader {
    inventories: Vec<Arc<ClassInventory>>,
    classes: HashMap<String, LoadedClass>,
    hierarchy: ClassHierarchy,
}

impl AppClassLoader {
    pub fn new() -> Self {
        Self {
            inventories: Vec::new(),
            classes: HashMap::new(),
            hierarchy: ClassHierarchy::new(),
        }
    }

    pub fn add_inventory(&mut self, inventory: Arc<ClassInventory>) {
        self.inventories.push(inventory);
    }

    pub fn load_classes(&mut self) -> Result<usize, String> {
        let mut count = 0;
        let mut to_load = Vec::new();

        for inv in &self.inventories {
            for cls in inv.classes() {
                to_load.push((
                    cls.descriptor.clone(),
                    cls.super_descriptor.clone(),
                    cls.interfaces.clone(),
                    cls.access_flags,
                    cls.direct_methods.clone(),
                    cls.virtual_methods.clone(),
                ));
            }
        }

        for (descriptor, super_descriptor, interfaces, access_flags, direct_methods, virtual_methods) in to_load {
            if self.classes.contains_key(&descriptor) {
                continue;
            }

            let mut code_map = HashMap::new();

            for m in &direct_methods {
                let sig = MethodSignature {
                    name: m.name.clone(),
                    prototype: m.prototype.clone(),
                };
                if let Some(code) = &m.code {
                    code_map.insert(sig, code.clone());
                }
            }

            for m in &virtual_methods {
                let sig = MethodSignature {
                    name: m.name.clone(),
                    prototype: m.prototype.clone(),
                };
                if let Some(code) = &m.code {
                    code_map.insert(sig, code.clone());
                }
            }

            self.hierarchy.register_class(
                descriptor.clone(),
                super_descriptor.clone(),
                interfaces.clone(),
                access_flags,
            )?;

            let loaded = LoadedClass {
                descriptor: descriptor.clone(),
                super_descriptor,
                interfaces,
                access_flags,
                direct_methods,
                virtual_methods,
                code_map,
            };

            self.classes.insert(descriptor, loaded);
            count += 1;
        }

        Ok(count)
    }

    pub fn get_class(&self, descriptor: &str) -> Option<&LoadedClass> {
        self.classes.get(descriptor)
    }

    pub fn hierarchy(&self) -> &ClassHierarchy {
        &self.hierarchy
    }
}

impl Default for AppClassLoader {
    fn default() -> Self {
        Self::new()
    }
}
