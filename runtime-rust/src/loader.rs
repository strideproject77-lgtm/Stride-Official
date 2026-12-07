use std::sync::Arc;
use dex_inspector::classes::{ClassInventory, ClassDefinition};
use crate::hierarchy::ClassHierarchy;

pub struct AppClassLoader {
    inventories: Vec<Arc<ClassInventory>>,
    hierarchy: ClassHierarchy,
}

impl AppClassLoader {
    pub fn new() -> Self {
        Self {
            inventories: Vec::new(),
            hierarchy: ClassHierarchy::new(),
        }
    }

    pub fn add_inventory(&mut self, inventory: Arc<ClassInventory>) {
        for class_def in &inventory.classes {
            self.hierarchy.register_class(class_def.clone());
        }
        self.inventories.push(inventory);
    }

    pub fn find_class(&self, descriptor: &str) -> Option<&ClassDefinition> {
        for inv in &self.inventories {
            if let Some(def) = inv.find_class(descriptor) {
                return Some(def);
            }
        }
        None
    }

    pub fn hierarchy(&self) -> &ClassHierarchy {
        &self.hierarchy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_class_loader_creation() {
        let loader = AppClassLoader::new();
        assert!(loader.find_class("Ljava/lang/String;").is_none());
    }
}
