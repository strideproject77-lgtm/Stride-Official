use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodFlags {
    pub is_public: bool,
    pub is_private: bool,
    pub is_protected: bool,
    pub is_static: bool,
    pub is_final: bool,
    pub is_abstract: bool,
    pub is_interface: bool,
    pub is_native: bool,
    pub is_synchronized: bool,
}

impl MethodFlags {
    pub const ACC_PUBLIC: u32 = 0x0001;
    pub const ACC_PRIVATE: u32 = 0x0002;
    pub const ACC_PROTECTED: u32 = 0x0004;
    pub const ACC_STATIC: u32 = 0x0008;
    pub const ACC_FINAL: u32 = 0x0010;
    pub const ACC_ABSTRACT: u32 = 0x0400;
    pub const ACC_INTERFACE: u32 = 0x0200;
    pub const ACC_NATIVE: u32 = 0x0100;
    pub const ACC_SYNCHRONIZED: u32 = 0x0020;

    pub fn from_u32(access_flags: u32) -> Self {
        Self {
            is_public: (access_flags & Self::ACC_PUBLIC) != 0,
            is_private: (access_flags & Self::ACC_PRIVATE) != 0,
            is_protected: (access_flags & Self::ACC_PROTECTED) != 0,
            is_static: (access_flags & Self::ACC_STATIC) != 0,
            is_final: (access_flags & Self::ACC_FINAL) != 0,
            is_abstract: (access_flags & Self::ACC_ABSTRACT) != 0,
            is_interface: (access_flags & Self::ACC_INTERFACE) != 0,
            is_native: (access_flags & Self::ACC_NATIVE) != 0,
            is_synchronized: (access_flags & Self::ACC_SYNCHRONIZED) != 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClassNode {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub interfaces: Vec<String>,
    pub flags: MethodFlags,
    pub methods: HashMap<String, MethodFlags>,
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

    pub fn register_class(&mut self, node: ClassNode) -> Result<(), String> {
        if self.classes.contains_key(&node.descriptor) {
            return Err(format!("Class already registered: {}", node.descriptor));
        }
        self.classes.insert(node.descriptor.clone(), node);
        Ok(())
    }

    pub fn get_class(&self, descriptor: &str) -> Option<&ClassNode> {
        self.classes.get(descriptor)
    }

    pub fn is_assignable_from(&self, target: &str, source: &str) -> bool {
        if target == source {
            return true;
        }
        if target == "Ljava/lang/Object;" {
            return true;
        }
        let mut current = Some(source.to_string());
        while let Some(curr_desc) = current {
            if curr_desc == target {
                return true;
            }
            if let Some(node) = self.classes.get(&curr_desc) {
                for iface in &node.interfaces {
                    if iface == target {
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

    pub fn resolve_method(&self, start_descriptor: &str, name: &str, proto: &str) -> Option<(String, MethodFlags)> {
        let mut current = Some(start_descriptor.to_string());
        let key = format!("{}|{}", name, proto);
        while let Some(curr_desc) = current {
            if let Some(node) = self.classes.get(&curr_desc) {
                if let Some(flags) = node.methods.get(&key) {
                    return Some((curr_desc.clone(), flags.clone()));
                }
                current = node.super_descriptor.clone();
            } else {
                break;
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hierarchy_assignment() {
        let mut hierarchy = ClassHierarchy::new();
        let mut obj_methods = HashMap::new();
        obj_methods.insert("toString|()Ljava/lang/String;".to_string(), MethodFlags::from_u32(MethodFlags::ACC_PUBLIC));

        let base = ClassNode {
            descriptor: "LBase;".to_string(),
            super_descriptor: Some("Ljava/lang/Object;".to_string()),
            interfaces: vec![],
            flags: MethodFlags::from_u32(0),
            methods: obj_methods.clone(),
        };

        let derived = ClassNode {
            descriptor: "LDerived;".to_string(),
            super_descriptor: Some("LBase;".to_string()),
            interfaces: vec!["LInterface;".to_string()],
            flags: MethodFlags::from_u32(0),
            methods: obj_methods,
        };

        hierarchy.register_class(base).unwrap();
        hierarchy.register_class(derived).unwrap();

        assert!(hierarchy.is_assignable_from("LBase;", "LDerived;"));
        assert!(hierarchy.is_assignable_from("LInterface;", "LDerived;"));
        assert!(!hierarchy.is_assignable_from("LDerived;", "LBase;"));
    }
}
