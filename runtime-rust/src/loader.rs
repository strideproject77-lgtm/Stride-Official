use std::collections::HashMap;
use std::sync::Arc;
use crate::hierarchy::ClassHierarchy;
use crate::interpreter::MethodCode;

#[derive(Debug, Clone)]
pub struct LoadedClass {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub methods: HashMap<String, MethodCode>,
    pub access_flags: u32,
}

pub struct AppClassLoader {
    pub loaded_classes: HashMap<String, LoadedClass>,
    pub hierarchy: ClassHierarchy,
}

impl AppClassLoader {
    pub fn new() -> Self {
        Self {
            loaded_classes: HashMap::new(),
            hierarchy: ClassHierarchy::new(),
        }
    }

    pub fn register_class(&mut self, class: LoadedClass) -> Result<(), String> {
        let desc = class.descriptor.clone();
        if self.loaded_classes.contains_key(&desc) {
            return Err(format!("Class already loaded: {}", desc));
        }
        self.hierarchy.register_class(desc.clone(), class.super_descriptor.clone(), class.access_flags);
        self.loaded_classes.insert(desc, class);
        Ok(())
    }

    pub fn get_method(&self, class_descriptor: &str, method_name: &str, proto: &str) -> Option<&MethodCode> {
        let key = format!("{}->{}{}", class_descriptor, method_name, proto);
        if let Some(cls) = self.loaded_classes.get(class_descriptor) {
            if let Some(m) = cls.methods.get(&key) {
                return Some(m);
            }
        }
        None
    }
}

#[cfg(test)]
tests {
    use super::*;

    #[test]
    test_loader_registration() {
        let mut loader = AppClassLoader::new();
        let cls = LoadedClass {
            descriptor: "Lcom/stride/Test;".to_string(),
            super_descriptor: Some("Ljava/lang/Object;".to_string()),
            methods: HashMap::new(),
            access_flags: 1,
        };
        assert!(loader.register_class(cls).is_ok());
        assert!(loader.loaded_classes.contains_key("Lcom/stride/Test;"));
    }
}
