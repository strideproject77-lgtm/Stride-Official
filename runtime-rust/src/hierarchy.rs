use std::collections::{HashMap, HashSet};
use crate::dex::{ClassDef, ClassInventory};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessFlags {
    Public = 0x1,
    Private = 0x2,
    Protected = 0x4,
    Static = 0x8,
    Final = 0x10,
    Interface = 0x200,
    Abstract = 0x400,
    Synthetic = 0x1000,
    Annotation = 0x2000,
    Enum = 0x4000,
}

#[derive(Debug, Clone)]
pub struct MethodHierarchyInfo {
    pub name: String,
    pub descriptor: String,
    pub access_flags: u32,
    pub declaring_class: String,
}

#[derive(Debug, Clone)]
pub struct ClassNode {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub interfaces: Vec<String>,
    pub access_flags: u32,
    pub methods: HashMap<String, MethodHierarchyInfo>,
}

#[derive(Debug, Default)]
pub struct ClassHierarchy {
    classes: HashMap<String, ClassNode>,
}

impl ClassHierarchy {
    pub fn new() -> Self {
        Self {
            classes: HashMap::new(),
        }
    }

    pub fn register_inventory(&mut self, inventory: &ClassInventory) -> Result<(), String> {
        for class_def in inventory.classes() {
            self.register_class(class_def)?;
        }
        Ok(())
    }

    pub fn register_class(&mut self, class_def: &ClassDef) -> Result<(), String> {
        let descriptor = class_def.descriptor.clone();
        if self.classes.contains_key(&descriptor) {
            return Err(format!("Class already registered in hierarchy: {}", descriptor));
        }

        let super_descriptor = class_def.super_descriptor.clone();
        let interfaces = class_def.interfaces.clone();
        let access_flags = class_def.access_flags;

        let mut methods = HashMap::new();
        for method in &class_def.methods {
            let key = format!("{}--{}", method.name, method.descriptor);
            methods.insert(
                key,
                MethodHierarchyInfo {
                    name: method.name.clone(),
                    descriptor: method.descriptor.clone(),
                    access_flags: method.access_flags,
                    declaring_class: descriptor.clone(),
                },
            );
        }

        let node = ClassNode {
            descriptor: descriptor.clone(),
            super_descriptor,
            interfaces,
            access_flags,
            methods,
        };

        self.classes.insert(descriptor, node);
        Ok(())
    }

    pub fn resolve_method(&self, start_class: &str, name: &str, descriptor: &str) -> Option<MethodHierarchyInfo> {
        let method_key = format!("{}--{}", name, descriptor);
        let mut current = Some(start_class.to_string());
        let mut visited = HashSet::new();

        while let Some(class_name) = current {
            if !visited.insert(class_name.clone()) {
                break;
            }
            if let Some(node) = self.classes.get(&class_name) {
                if let Some(m) = node.methods.get(&method_key) {
                    return Some(m.clone());
                }
                current = node.super_descriptor.clone();
            } else {
                break;
            }
        }
        None
    }

    pub fn is_assignable_from(&self, target: &str, source: &str) -> bool {
        if target == source {
            return true;
        }
        if target == "Ljava/lang/Object;" {
            return true;
        }

        let mut current = Some(source.to_string());
        let mut visited = HashSet::new();

        while let Some(class_name) = current {
            if !visited.insert(class_name.clone()) {
                break;
            }
            if class_name == target {
                return true;
            }
            if let Some(node) = self.classes.get(&class_name) {
                for interface in &node.interfaces {
                    if interface == target {
                        return true;
                    }
                }
                current = node.super_descriptor.clone();
            } else {
                break;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hierarchy_assignment() {
        let mut h = ClassHierarchy::new();
        let mut c1 = ClassDef::default();
        c1.descriptor = "LBase;".to_string();
        c1.super_descriptor = Some("Ljava/lang/Object;".to_string());

        let mut c2 = ClassDef::default();
        c2.descriptor = "LDerived;".to_string();
        c2.super_descriptor = Some("LBase;".to_string());

        h.register_class(&c1).unwrap();
        h.register_class(&c2).unwrap();

        assert!(h.is_assignable_from("LBase;", "LDerived;"));
        assert!(h.is_assignable_from("Ljava/lang/Object;", "LDerived;"));
        assert!(!h.is_assignable_from("LDerived;", "LBase;"));
    }
}
