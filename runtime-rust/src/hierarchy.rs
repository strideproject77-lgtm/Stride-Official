use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodSignature {
    pub name: String,
    pub descriptor: String,
}

#[derive(Clone, Debug)]
pub struct ClassDefinition {
    pub descriptor: String,
    pub super_class: Option<String>,
    pub interfaces: Vec<String>,
    pub access_flags: u32,
    pub methods: Vec<MethodSignature>,
}

#[derive(Default)]
pub struct ClassHierarchy {
    classes: HashMap<String, ClassDefinition>,
    vtable: HashMap<String, Vec<MethodSignature>>,
}

impl ClassHierarchy {
    pub fn new() -> Self {
        Self {
            classes: HashMap::new(),
            vtable: HashMap::new(),
        }
    }

    pub fn register_class(&mut self, class_def: ClassDefinition) -> Result<(), String> {
        let desc = class_def.descriptor.clone();
        if self.classes.contains_key(&desc) {
            return Err(format!("Class already registered: {}", desc));
        }
        self.classes.insert(desc, class_def);
        self.rebuild_vtables();
        Ok(())
    }

    pub fn resolve_method(&self, class_desc: &str, method_name: &str, descriptor: &str) -> Option<MethodSignature> {
        let mut current = Some(class_desc.to_string());
        while let Some(c) = current {
            if let Some(methods) = self.vtable.get(&c) {
                for m in methods {
                    if m.name == method_name && m.descriptor == descriptor {
                        return Some(m.clone());
                    }
                }
            }
            if let Some(def) = self.classes.get(&c) {
                current = def.super_class.clone();
            } else {
                break;
            }
        }
        None
    }

    fn rebuild_vtables(&mut self) {
        let descriptors: Vec<String> = self.classes.keys().cloned().collect();
        for desc in descriptors {
            let mut resolved = Vec::new();
            if let Some(def) = self.classes.get(&desc) {
                if let Some(ref sup) = def.super_class {
                    if let Some(parent_vtable) = self.vtable.get(sup) {
                        resolved.clone_from(parent_vtable);
                    }
                }
                for m in &def.methods {
                    if let Some(pos) = resolved.iter().position(|existing: &MethodSignature| existing.name == m.name && existing.descriptor == m.descriptor) {
                        resolved[pos] = m.clone();
                    } else {
                        resolved.push(m.clone());
                    }
                }
            }
            self.vtable.insert(desc, resolved);
        }
    }
}

#[cfg(test)]
tests {
    use super::*;

    #[test]
    fn test_hierarchy_inheritance_and_vtable() {
        let mut hierarchy = ClassHierarchy::new();
        let base = ClassDefinition {
            descriptor: "LBase;".to_string(),
            super_class: Some("Ljava/lang/Object;".to_string()),
            interfaces: vec![],
            access_flags: 1,
            methods: vec![MethodSignature {
                name: "run".to_string(),
                descriptor: "()V".to_string(),
            }],
        };
        let derived = ClassDefinition {
            descriptor: "LDerived;".to_string(),
            super_class: Some("LBase;".to_string()),
            interfaces: vec![],
            access_flags: 1,
            methods: vec![MethodSignature {
                name: "run".to_string(),
                descriptor: "()V".to_string(),
            }],
        };
        hierarchy.register_class(base).unwrap();
        hierarchy.register_class(derived).unwrap();
        let resolved = hierarchy.resolve_method("LDerived;", "run", "()V");
        assert!(resolved.is_some());
    }
}
