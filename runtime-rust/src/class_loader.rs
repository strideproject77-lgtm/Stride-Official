use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct MethodRef {
    pub class_descriptor: String,
    pub method_name: String,
    pub signature: String,
}

#[derive(Debug, Clone)]
pub struct ClassLoader {
    loaded_classes: HashMap<String, Arc<ClassDefinition>>,
    method_cache: HashMap<String, MethodRef>,
}

#[derive(Debug, Clone)]
pub struct ClassDefinition {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub methods: Vec<MethodRef>,
}

impl ClassLoader {
    pub fn new() -> Self {
        Self {
            loaded_classes: HashMap::new(),
            method_cache: HashMap::new(),
        }
    }

    pub fn define_class(&mut self, class_def: ClassDefinition) -> Result<(), String> {
        let desc = class_def.descriptor.clone();
        if self.loaded_classes.contains_key(&desc) {
            return Err(format!("Class already defined: {}", desc));
        }
        for m in &class_def.methods {
            let key = format!("{}->{}{}", desc, m.method_name, m.signature);
            self.method_cache.insert(key, m.clone());
        }
        self.loaded_classes.insert(desc, Arc::new(class_def));
        Ok(())
    }

    pub fn resolve_method(&mut self, class_descriptor: &str, name: &str, signature: &str) -> Option<MethodRef> {
        let cache_key = format!("{}->{}{}", class_descriptor, name, signature);
        if let Some(m) = self.method_cache.get(&cache_key) {
            return Some(m.clone());
        }

        let mut current_class = self.loaded_classes.get(class_descriptor).cloned();
        while let Some(class_def) = current_class {
            for m in &class_def.methods {
                if m.method_name == name && m.signature == signature {
                    self.method_cache.insert(cache_key.clone(), m.clone());
                    return Some(m.clone());
                }
            }
            current_class = class_def.super_descriptor.as_ref().and_then(|sup| self.loaded_classes.get(sup).cloned());
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test] fn test_class_loader_resolution() {
        let mut loader = ClassLoader::new();
        let def = ClassDefinition {
            descriptor: "LTest;".to_string(),
            super_descriptor: None,
            methods: vec![MethodRef {
                class_descriptor: "LTest;".to_string(),
                method_name: "foo".to_string(),
                signature: "()V".to_string(),
            }],
        };
        assert!(loader.define_class(def).is_ok());
        let res = loader.resolve_method("LTest;", "foo", "()V");
        assert!(res.is_some());
    }
}
