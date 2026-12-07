use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodSignature {
    pub name: String,
    pub descriptor: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodInfo {
    pub signature: MethodSignature,
    pub access_flags: u32,
    pub is_abstract: bool,
    pub is_private: bool,
    pub is_static: bool,
}

#[derive(Debug, Clone)]
pub struct ClassDefinition {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub interfaces: Vec<String>,
    pub access_flags: u32,
    pub methods: Vec<MethodInfo>,
}

#[derive(Debug, Default)]
pub struct ClassHierarchy {
    classes: HashMap<String, ClassDefinition>,
    resolved_vtable: HashMap<String, Vec<MethodInfo>>,
}

impl ClassHierarchy {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_class(&mut self, class_def: ClassDefinition) -> Result<(), String> {
        let desc = class_def.descriptor.clone();
        if self.classes.contains_key(&desc) {
            return Err(format!("Class already registered: {}", desc));
        }
        self.classes.insert(desc, class_def);
        Ok(()}

    pub fn link(&mut self) -> Result<(), String> {
        let descriptors: Vec<String> = self.classes.keys().cloned().collect();
        for desc in descriptors {
            self.build_vtable(&desc)?;
        }
        Ok(()}

    fn build_vtable(&mut self, descriptor: &str) -> Result<Vec<MethodInfo>, String> {
        if let Some(vtable) = self.resolved_vtable.get(descriptor) {
            return Ok(vtable.clone());
        }

        let class_def = self.classes.get(descriptor)
            .ok_or_else(|| format!("Class not found: {}", descriptor))?;

        let mut vtable: Vec<MethodInfo> = if let Some(super_desc) = &class_def.super_descriptor {
            if super_desc == descriptor {
                return Err(format!("Class {} cannot inherit from itself", descriptor));
            }
            self.build_vtable(super_desc)?
        } else {
            Vec::new()
        };

        for method in &class_def.methods {
            if method.is_private || method.is_static {
                continue;
            }
            if let Some(pos) = vtable.iter().position(|m| m.signature == method.signature) {
                vtable[pos] = method.clone();
            } else {
                vtable.push(method.clone());
            }
        }

        self.resolved_vtable.insert(descriptor.to_string(), vtable.clone());
        Ok(vtable)
    }

    pub fn get_vtable(&self, descriptor: &str) -> Option<&[MethodInfo]> {
        self.resolved_vtable.get(descriptor).map(|v| v.as_slice())
    }
}

#[cfg(test)]

mod tests {
    use super::*;

    #[test]
    fn test_hierarchy_linking_and_flags() {
        let mut hierarchy = ClassHierarchy::new();

        let base_class = ClassDefinition {
            descriptor: "LBase;".to_string(),
            super_descriptor: Some("Ljava/lang/Object;".to_string()),
            interfaces: vec![],
            access_flags: 1,
            methods: vec![
                MethodInfo {
                    signature: MethodSignature { name: "foo".to_string(), descriptor: "()V".to_string() },
                    access_flags: 1,
                    is_abstract: false,
                    is_private: false,
                    is_static: false,
                },
            ],
        };

        hierarchy.register_class(base_class).unwrap();
        hierarchy.link().unwrap();

        let vtable = hierarchy.get_vtable("LBase;").unwrap();
        assert_eq!(vtable.len(), 1);
        assert_eq!(vtable[0].signature.name, "foo");
    }
}
