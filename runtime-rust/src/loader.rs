use std::collections::HashMap;
use dex_inspector::classes::ClassInventory;

#[derive(Debug, Clone)]
pub struct ClassHierarchy {
    pub classes: HashMap<String, ClassDefinition>,
}

#[derive(Debug, Clone)]
pub struct ClassDefinition {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub methods: HashMap<String, MethodMetadata>,
    pub access_flags: u32,
}

#[derive(Debug, Clone)]
pub struct MethodMetadata {
    pub name: String,
    pub prototype: String,
    pub access_flags: u32,
}

impl ClassHierarchy {
    pub fn new() -> Self {
        Self {
            classes: HashMap::new(),
        }
    }

    pub fn register_inventory(&mut self, inventory: &ClassInventory) {
        for class_def in &inventory.classes {
            let mut methods = HashMap::new();
            for method in &class_def.methods {
                methods.insert(
                    format!("{}:{}", method.name, method.prototype),
                    MethodMetadata {
                        name: method.name.clone(),
                        prototype: method.prototype.clone(),
                        access_flags: method.access_flags,
                    },
                );
            }
            self.classes.insert(
                class_def.descriptor.clone(),
                ClassDefinition {
                    descriptor: class_def.descriptor.clone(),
                    super_descriptor: class_def.super_descriptor.clone(),
                    methods,
                    access_flags: class_def.access_flags,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_class_hierarchy_empty() {
        let hierarchy = ClassHierarchy::new();
        assert!(hierarchy.classes.is_empty());
    }
}
