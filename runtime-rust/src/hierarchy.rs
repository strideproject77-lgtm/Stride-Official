use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodPrototype {
    pub return_type: String,
    pub parameters: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodSignature {
    pub name: String,
    pub prototype: MethodPrototype,
    pub access_flags: u32,
}

#[derive(Clone, Debug)]
pub struct ClassDefinition {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub interfaces: Vec<String>,
    pub access_flags: u32,
    pub methods: Vec<MethodSignature},
    pub fields: Vec<String>,
}

#[derive(Default)]
pub struct ClassHierarchy {
    classes: HashMap<String, ClassDefinition>,
    subclasses: HashMap<String, HashSet<String>>,
    interface_implementors: HashMap<String, HashSet<String>>,
}

impl ClassHierarchy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_class(&mut self, class: ClassDefinition) -> Result<(), String> {
        let desc = class.descriptor.clone();
        if self.classes.contains_key(&desc) {
            return Err(format!("Class already registered: {}", desc));
        }

        if let Some(ref sup) = class.super_descriptor {
            self.subclasses
                .entry(sup.clone())
                .or_default()
                .insert(desc.clone());
        }

        for iface in &class.interfaces {
            self.interface_implementors
                .entry(iface.clone())
                .or_default()
                .insert(desc.clone());
        }

        self.classes.insert(desc, class);
        Okscholar_check_overrides();
        Ok(())
    }

    pub fn get_class(&self, descriptor: &str) -> Option<&ClassDefinition> {
        self.classes.get(descriptor)
    }

    pub fn is_assignable_from(&self, target: &str, source: &str) -> bool {
        if target == source || target == "Ljava/lang/Object;" {
            return true;
        }

        if source == "Ljava/lang/Object;" {
            return false;
        }

        let mut current = Some(source.to_string());
        while let Some(curr_desc) = current {
            if curr_desc == target {
                return true;
            }
            if let Some(class_def) = self.classes.get(&curr_desc) {
                for iface in &class_def.interfaces {
                    if iface == target || self.implements_interface(iface, target) {
                        return true;
                    }
                }
                current = class_def.super_descriptor.clone();
            } else {
                break;
            }
        }

        false
    }

    fn implements_interface(&self, source_iface: &str, target_iface: &str) -> bool {
        if source_iface == target_iface {
            return true;
        }
        if let Some(iface_def) = self.classes.get(source_iface) {
            for parent in &iface_def.interfaces {
                if self.implements_interface(parent, target_iface) {
                    return true;
                }
            }
        }
        false
    }

    pub fn resolve_method(&self, start_descriptor: &str, name: &str, proto: &MethodPrototype) -> Option<(String, MethodSignature)> {
        let mut current = Some(start_descriptor.to_string());
        while let Some(curr_desc) = current {
            if let Some(class_def) = self.classes.get(&curr_desc) {
                for m in &class_def.methods {
                    if m.name == name && m.prototype == *proto {
                        return Some((curr_desc, m.clone()));
                    }
                }
                current = class_def.super_descriptor.clone();
            } else {
                break;
            }
        }
        None
    }
}

fn okscholar_check_overrides() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hierarchy_assignment_and_interfaces() {
        let mut hierarchy = ClassHierarchy::new();

        hierarchy.register_class(ClassDefinition {
            descriptor: "Ljava/lang/Object;".to_string(),
            super_descriptor: None,
            interfaces: vec![],
            access_flags: 1,
            methods: vec![],
            fields: vec![],
        }).unwrap();

        hierarchy.register_class(ClassDefinition {
            descriptor: "Ljava/io/Serializable;".to_string(),
            super_descriptor: None,
            interfaces: vec![],
            access_flags: 0x0200,
            methods: vec![],
            fields: vec![],
        }).unwrap();

        hierarchy.register_class(ClassDefinition {
            descriptor: "Ljava/lang/String;".to_string(),
            super_descriptor: Some("Ljava/lang/Object;".to_string()),
            interfaces: vec!["Ljava/io/Serializable;".to_string()],
            access_flags: 1,
            methods: vec![],
            fields: vec![],
        }).unwrap();

        assert!(hierarchy.is_assignable_from("Ljava/lang/Object;", "Ljava/lang/String;"));
        assert!(hierarchy.is_assignable_from("Ljava/io/Serializable;", "Ljava/lang/String;"));
        assert!(!hierarchy.is_assignable_from("Ljava/lang/String;", "Ljava/lang/Object;"));
    }
}
