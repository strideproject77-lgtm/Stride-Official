use std::collections::{HashMap, HashSet};
use crate::classes::ClassInventory;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassHierarchy {
    classes: HashMap<String, ClassDefinition>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassDefinition {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub interfaces: Vec<String>,
    pub access_flags: u32,
    pub methods: Vec<MethodInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodInfo {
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

    pub fn build_from_inventory(inventory: &ClassInventory) -> Self {
        let mut hierarchy = Self::new();
        for class in inventory.classes() {
            let def = ClassDefinition {
                descriptor: class.descriptor().to_string(),
                super_descriptor: class.super_descriptor().map(|s| s.to_string()),
                interfaces: class.interfaces().iter().map(|s| s.to_string()).collect(),
                access_flags: class.access_flags(),
                methods: class.methods().iter().map(|m| MethodInfo {
                    name: m.name().to_string(),
                    prototype: m.prototype().to_string(),
                    access_flags: m.access_flags(),
                }).collect(),
            };
            hierarchy.classes.insert(def.descriptor.clone(), def);
        }
        hierarchy
    }

    pub fn get_class(&self, descriptor: &str) -> Option<&ClassDefinition> {
        self.classes.get(descriptor)
    }

    pub fn is_assignable_from(&self, target: &str, source: &str) -> bool {
        if target == source {
            return true
        }
        if source == "Ljava/lang/Object;" {
            return false
        }
        let mut current = Some(source.to_string());
        while let Some(curr_desc) = current {
            if curr_desc == target {
                return true
            }
            if let Some(def) = self.classes.get(&curr_desc) {
                for interface in &def.interfaces {
                    if interface == target {
                        return true
                    }
                }
                current = def.super_descriptor.clone();
            } else {
                break
            }
        }
        false
    }
}
