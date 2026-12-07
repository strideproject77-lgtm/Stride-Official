use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassDefinition {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub interfaces: Vec<String>,
    pub access_flags: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MethodDefinition {
    pub owner_descriptor: String,
    pub name: String,
    pub prototype: String,
    pub access_flags: u32,
}

#[derive(Default)]
pub struct ClassHierarchy {
    classes: HashMap<String, ClassDefinition>,
    methods: HashMap<(String, String, String), MethodDefinition>,
}

impl ClassHierarchy {
    pub fn new() -> Self {
        Self {
            classes: HashMap::new(),
            methods: HashMap::new(),
        }
    }

    pub fn register_class(&mut self, class: ClassDefinition) -> Result<(), String> {
        if self.classes.contains_key(&class.descriptor) {
            return Err(format!("Class already registered: {}", class.descriptor));
        }
        self.classes.insert(class.descriptor.clone(), class);
        Ok(())
    }

    pub fn register_method(&mut self, method: MethodDefinition) -> Result<(), String> {
        let key = (
            method.owner_descriptor.clone(),
            method.name.clone(),
            method.prototype.clone(),
        );
        self.methods.insert(key, method);
        Ok(())
    }

    pub fn get_class(&self, descriptor: &str) -> Option<&ClassDefinition> {
        self.classes.get(descriptor)
    }

    pub fn get_method(&self, owner: &str, name: &str, proto: &str) -> Option<&MethodDefinition> {
        self.methods.get(&(owner.to_string(), name.to_string(), proto.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hierarchy_basic() {
        let mut hierarchy = ClassHierarchy::new();
        let class_def = ClassDefinition {
            descriptor: "Ljava/lang/Object;".to_string(),
            super_descriptor: None,
            interfaces: vec![],
            access_flags: 1,
        };
        assert!(hierarchy.register_class(class_def).is_ok());
        assert!(hierarchy.get_class("Ljava/lang/Object;").is_some());
    }
}
