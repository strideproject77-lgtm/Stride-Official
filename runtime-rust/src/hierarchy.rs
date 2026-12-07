use std::collections::HashMap;
use crate::dex::{ClassDefinition, ClassInventory};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HierarchyError {
    DuplicateClass(String),
    NoSuchClass(String),
    NoSuchMethod(String),
    InvalidOverride(String),
    MethodDescriptorMismatch(String),
}

#[derive(Debug, Clone)]
pub struct MethodSignature {
    pub name: String, 
    pub descriptor: String,
    pub access_flags: u32,
}

#[derive(Debug, Clone)]
pub struct ClassMetadata {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub methods: HashMap<String, MethodSignature>,
    pub interfaces: Vec<String>,
}

#[derive(Debug, Default)]
pub struct ClassHierarchy {
    classes: HashMap<String, ClassMetadata>,
}

impl ClassHierarchy {
    pub fn new() -> Self {
        Self {
            classes: HashMap::new(),
        }
    }

    pub fn register_class(&mut self, class_def: &ClassDefinition, inventory: &ClassInventory) -> Result<(), HierarchyError> {
        let descriptor = inventory.get_string(class_def.class_idx as usize)
            .unwrap_or_else(|| format!("LClass_{};", class_def.class_idx));
            
        if self.classes.contains_key(&descriptor) {
            return Err(HierarchyError::DuplicateClass(descriptor));
        }

        let super_descriptor = if class_def.superclass_idx != 0xFFFF {
            Some(inventory.get_string(class_def.superclass_idx as usize)
                .unwrap_or_else(|| "Ljava/lang/Object;".to_string()))
        } else {
            None
        };

        let mut methods = HashMap::new();
        for m in &class_def.direct_methods {
            let sig = MethodSignature {
                name: m.name.clone(),
                descriptor: m.descriptor.clone(),
                access_flags: m.access_flags,
            };
            let key = format!("{}@{}", sig.name, sig.descriptor);
            methods.insert(key, sig);
        }

        for m in &class_def.virtual_methods {
            let sig = MethodSignature {
                name: m.name.clone(),
                descriptor: m.descriptor.clone(),
                access_flags: m.access_flags,
            };
            let key = format!("{}@{}", sig.name, sig.descriptor);
            if methods.contains_key(&key) {
                return Err(HierarchyError::InvalidOverride(format!("Duplicate method signature in class {}: {}", descriptor, key)));
            }
            methods.insert(key, sig);
        }

        let metadata = ClassMetadata {
            descriptor: descriptor.clone(),
            super_descriptor,
            methods,
            interfaces: Vec::new(),
        };

        self.classes.insert(descriptor, metadata);
        Ok(())
    }

    pub fn resolve_method(&self, owner: &str, name: &str, descriptor: &str) -> Result<&MethodSignature,
 HierarchyError> {
        let mut current = Some(owner.to_string());
        let key = format!("{}@{}", name, descriptor);

        while let Some(class_desc) = current {
            if let Some(class_meta) = self.classes.get(&class_desc) {
                if let Some(method) = class_meta.methods.get(&key) {
                    return Ok(method);
                }
                current = class_meta.super_descriptor.clone();
            } else {
                break;
            }
        }

        Err(HierarchyError::NoSuchMethod(format!("Method not found: {}->{}{}", owner, name, descriptor)))
    }

    pub fn get_class(&self, descriptor: &str) -> Option<&ClassMetadata> {
        self.classes.get(descriptor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test] 
    fn test_empty_hierarchy() {
        let hierarchy = ClassHierarchy::new();
        assert!(hierarchy.get_class("Ljava/lang/Object;").is_none());
    }
}
