use std::collections::HashMap;
use crate::hierarchy::ClassHierarchy;
use crate::errors::RuntimeError;

#[derive(Clone, Debug)]
pub struct ClassLoader {
    pub hierarchy: ClassHierarchy,
    loaded_classes: HashMap<String, bool>,
}

impl ClassLoader {
    pub fn new() -> Self {
        Self {
            hierarchy: ClassHierarchy::new(),
            loaded_classes: HashMap::new(),
        }
    }

    pub fn load_class(&mut self, descriptor: &str) -> Result<(), RuntimeError> {
        if self.loaded_classes.contains_key(descriptor) {
            return Ok(());
        }
        self.loaded_classes.insert(descriptor.to_string(), true);
        Ok(())
    }
}
