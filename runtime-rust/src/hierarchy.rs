use std::collections::HashMap;
use crate::dex::{ClassDef, FieldId, MethodId, ProtoId, TypeId};

#[derive(Debug, Clone)]
pub struct ResolvedMethod {
    pub owner: String,
    pub name: String,
    pub proto: String,
    pub access_flags: u32,
    pub code_offset: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct ResolvedField {
    pub owner: String,
    pub name: String,
    pub descriptor: String,
    pub access_flags: u32,
    pub is_static: bool,
}

#[derive(Default)]
pub struct ClassRegistry {
    classes: HashMap<String, ClassDef>,
    methods: HashMap<String, ResolvedMethod>,
    fields: HashMap<String, ResolvedField>,
}

impl ClassRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_class(&mut self, descriptor: String, class_def: ClassDef) -> Result<(), String> {
        if self.classes.contains_key(&descriptor) {
            return Err(format!("Duplicate class descriptor registered: {}", descriptor));
        }
        self.classes.insert(descriptor, class_def);
        Ok(())
    }

    pub fn get_class(&self, descriptor: &str) -> Option<&ClassDef> {
        self.classes.get(descriptor)
    }

    pub fn register_method(&mut self, key: String, method: ResolvedMethod) -> Result<(), String> {
        self.methods.insert(key, method);
        Ok(())
    }

    pub fn get_method(&self, key: &str) -> Option<&ResolvedMethod> {
        self.methods.get(key)
    }

    pub fn register_field(&mut self, key: String, field: ResolvedField) -> Result<(), String> {
        self.fields.insert(key, field);
        Ok(())
    }

    pub fn get_field(&self, key: &str) -> Option<&ResolvedField> {
        self.fields.get(key)
    }
}
