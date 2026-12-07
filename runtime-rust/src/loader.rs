use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct MethodCode {
    pub class_descriptor: String,
    pub method_name: String,
    pub descriptor: String,
    pub access_flags: u32,
    pub instructions: Vec<u16>,
    pub registers_size: u16,
    pub ins_size: u16,
    pub outs_size: u16,
}

#[derive(Debug, Clone)]
pub struct ClassDefinition {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub access_flags: u32,
    pub methods: HashMap<String, MethodCode>,
}

#[derive(Debug, Default)]
pub struct AppClassLoader {
    classes: HashMap<String, ClassDefinition>,
}

impl AppClassLoader {
    pub fn new() -> Self {
        Self {
            classes: HashMap::new(),
        }
    }

    pub fn register_class(&mut self, class_def: ClassDefinition) -> Result<(), String> {
        if self.classes.contains_key(&class_def.descriptor) {
            return Err(format!("Class already registered: {}", class_def.descriptor));
        }
        self.classes.insert(class_def.descriptor.clone(), class_def);
        Ok(())
    }

    pub fn get_method(&self, class_desc: &str, method_name: &str, proto: &str) -> Option<&MethodCode> {
        let class_def = self.classes.get(class_desc)?;
        let key = format!("{}:{}", method_name, proto);
        if let Some(m) = class_def.methods.get(&key) {
            return Some(m);
        }
        // Check superclass if present
        if let Some(ref super_desc) = class_def.super_descriptor {
            return self.get_method(super_desc, method_name, proto);
        }
        None
    }

    pub fn verify_hierarchy(&self) -> Result<(), String> {
        for (desc, class_def) in &self.classes {
            if let Some(ref super_desc) = class_def.superclass_descriptor() {
                if !super_desc.is_empty() && super_desc != "Ljava/lang/Object;" && !self.classes.contains_key(super_desc) {
                    return Err(format!("Unresolved superclass {} for class {}", super_desc, desc));
                }
            }
        }
        Ok(())
    }
}

impl ClassDefinition {
    pub fn superclass_descriptor(&self) -> Option<&String> {
        self.super_descriptor.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_class_loader_hierarchy() {
        let mut loader = AppClassLoader::new();
        let base_class = ClassDefinition {
            descriptor: "Ljava/lang/Object;".to_string(),
            super_descriptor: None,
            access_flags: 1,
            methods: HashMap::new(),
        };
        loader.register_class(base_class).unwrap();

        let sub_class = ClassDefinition {
            descriptor: "Lcom/stride/Test;".to_string(),
            super_descriptor: Some("Ljava/lang/Object;".to_string()),
            access_flags: 1,
            methods: HashMap::new(),
        };
        loader.register_class(sub_class).unwrap();

        assert!(loader.verify_hierarchy().is_ok());
    }
}
