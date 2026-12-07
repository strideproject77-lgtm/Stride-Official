use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodSignature {
    pub name: String,
    pub descriptor: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MethodFlags {
    pub is_abstract: bool,
    pub is_private: bool,
    pub is_static: bool,
    pub is_public: bool,
    pub is_protected: bool,
}

impl MethodFlags {
    pub fn from_dex_access_flags(access_flags: u32) -> Self {
        Self {
            is_abstract: (access_flags & 0x0400) != 0,
            is_private: (access_flags & 0x0002) != 0,
            is_static: (access_flags & 0x0008) != 0,
            is_public: (access_flags & 0x0001) != 0,
            is_protected: (access_flags & 0x0004) != 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ClassHierarchyNode {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub interfaces: Vec<String>,
    pub methods: HashMap<MethodSignature, MethodFlags>,
}

#[derive(Debug, Default, Clone)]
pub struct ClassHierarchy {
    classes: HashMap<String, ClassHierarchyNode>,
}

impl ClassHierarchy {
    pub fn new() -> Self {
        Self {
            classes: HashMap::new(),
        }
    }

    pub fn register_class(
        &mut self,
        descriptor: String,
        super_descriptor: Option<String>,
        interfaces: Vec<String>,
    ) -> Result<(), String> {
        if self.classes.contains_key(&descriptor) {
            return Err(format!("Class already registered: {}", descriptor));
        }
        self.classes.insert(
            descriptor.clone(),
            ClassHierarchyNode {
                descriptor,
                super_descriptor,
                interfaces,
                methods: HashMap::new(),
            },
        );
        Ok(())
    }

    pub fn add_method(
        &mut self,
        descriptor: &str,
        signature: MethodSignature,
        flags: MethodFlags,
    ) -> Result<(), String> {
        let class_node = self
            .classes
            .get_mut(descriptor)
            .ok_or_else(|| format!("Class not found: {}", descriptor))?;
        class_node.methods.insert(signature, flags);
        Ok(())
    }

    pub fn get_method_flags(
        &self,
        descriptor: &str,
        signature: &MethodSignature,
    ) -> Option<MethodFlags> {
        let node = self.classes.get(descriptor)?;
        if let Some(flags) = node.methods.get(signature) {
            return Some(*flags);
        }
        if let Some(ref super_desc) = node.super_descriptor {
            return self.get_method_flags(super_desc, signature);
        }
        None
    }

    pub fn is_subclass_of(&self, child: &str, target: &str) -> bool {
        if child == target {
            return true;
        }
        let mut current = self.classes.get(child);
        while let Some(node) = current {
            if let Some(ref sup) = node.super_descriptor {
                if sup == target {
                    return true;
                }
                current = self.classes.get(sup);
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
    fn test_method_flags_preservation() {
        let mut hierarchy = ClassHierarchy::new();
        hierarchy
            .register_class(
                "Lcom/example/Base;".to_string(),
                Some("Ljava/lang/Object;".to_string()),
                vec![],
            )
            .unwrap();

        let sig = MethodSignature {
            name: "testMethod".to_string(),
            descriptor: "()V".to_string(),
        };

        let flags = MethodFlags {
            is_abstract: true,
            is_private: false,
            is_static: false,
            is_public: true,
            is_protected: false,
        };

        hierarchy
            .add_method("Lcom/example/Base;", sig.clone(), flags)
            .unwrap();

        let retrieved = hierarchy
            .get_method_flags("Lcom/example/Base;", &sig)
            .unwrap();
        assert!(retrieved.is_abstract);
        assert!(retrieved.is_public);
        assert!(!retrieved.is_private);
    }
}
