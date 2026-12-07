use std::collections::HashMap;
use crate::classes::{ClassInventory, ClassDefinition, FieldDefinition, MethodDefinition};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoaderError {
    DuplicateClass(String),
    ClassNotFoundError(String),
    MethodNotFoundError(String),
    InvalidHierarchy(String),
}

#[derive(Debug, Clone)]
pub struct LinkedMethod {
    pub owner: String,
    pub name: String,
    pub prototype: String,
    pub access_flags: u32,
    pub code_item_offset: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct LinkedClass {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub interfaces: Vec<String>,
    pub access_flags: u32,
    pub methods: HashMap<String, LinkedMethod>,
    pub fields: HashMap<String, FieldDefinition>,
}

#[derive(Debug, Default)]
pub struct ClassHierarchy {
    classes: HashMap<String, LinkedClass>,
}

impl ClassHierarchy {
    pub fn new() -> Self {
        Self {
            classes: HashMap::new(),
        }
    }

    pub fn link_inventory(&mut self, inventory: &ClassInventory) -> Result<(), LoaderError> {
        for class in inventory.classes() {
            if self.classes.contains_key(&class.descriptor) {
                return Err(LoaderError::DuplicateClass(class.descriptor.clone()));
            }

            let mut linked_methods = HashMap::new();
            for m in &class.methods {
                let key = format!("{}:{}", m.name, m.prototype);
                let linked_method = LinkedMethod {
                    owner: class.descriptor.clone(),
                    name: m.name.clone(),
                    prototype: m.prototype.clone(),
                    access_flags: m.access_flags,
                    code_item_offset: m.code_item_offset,
                };
                linked_methods.insert(key, linked_method);
            }

            let mut linked_fields = HashMap::new();
            for f in &class.fields {
                linked_fields.insert(f.name.clone(), f.clone());
            }

            let linked_class = LinkedClass {
                descriptor: class.descriptor.clone(),
                super_descriptor: class.super_descriptor.clone(),
                interfaces: class.interfaces.clone(),
                access_flags: class.access_flags,
                methods: linked_methods,
                fields: linked_fields,
            };

            self.classes.insert(class.descriptor.clone(), linked_class);
        }

        self.validate_hierarchy()?;
        Ok(())
    }

    fn validate_hierarchy(&self) -> Result<(), LoaderError> {
        for (desc, class) in &self.classes {
            if let Some(ref super_desc) = class.super_descriptor {
                if super_desc != "Ljava/lang/Object;" && !self.classes.contains_key(super_desc) {
                    return Err(LoaderError::ClassNotFoundError(format!(
                        "Class {} references missing super {} ",
                        desc, super_desc
                    )));
                }
            }
            for iface in &class.interfaces {
                if !self.classes.contains_key(iface) {
                    return Err(LoaderError::ClassNotFoundError(format!(
                        "Class {} references missing interface {}",
                        desc, iface
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn get_class(&self, descriptor: &str) -> Option<&LinkedClass> {
        self.classes.get(descriptor)
    }

    pub fn resolve_method(&self, owner: &str, name: &str, proto: &str) -> Result<LinkedMethod, LoaderError> {
        let mut current_owner = Some(owner.to_string());
        let method_key = format!("{}:{}", name, proto);

        while let Some(desc) = current_owner {
            if let Some(class) = self.classes.get(&desc) {
                if let Some(m) = class.methods.get(&method_key) {
                    return Ok(m.clone());
                }
                current_owner = class.super_descriptor.clone();
            } else {
                break;
            }
        }

        Err(LoaderError::MethodNotFoundError(format!(
            "Method {}.{} ({}) not found",
            owner, name, proto
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test] 
    fn test_empty_hierarchy() {
        let hierarchy = ClassHierarchy::new();
        assert!(hierarchy.get_class("LNonExistent;").is_none());
    }

    #[test]
    fn test_hierarchy_validation() {
        let mut hierarchy = ClassHierarchy::new();
        let mut inv = ClassInventory::new();
        // Create a dummy class pointing to an unresolvable super
        let class_def = ClassDefinition {
            descriptor: "LAppClass;".to_string(),
            super_descriptor: Some("LMissingSuper;".to_string()),
            interfaces: vec![],
            access_flags: 1,
            fields: vec![],
            methods: vec![],
        };
        inv.add_class(class_def);
        let res = hierarchy.link_inventory(&inv);
        assert!(res.is_err());
    }
}
