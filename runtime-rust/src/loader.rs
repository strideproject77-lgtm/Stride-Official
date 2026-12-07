use std::collections::HashMap;
use std::sync::Arc;
use dex_inspector::classes::{ClassInventory, MethodCode, ClassDefinition};
use crate::hierarchy::ClassHierarchy;
use crate::diagnostics::{RuntimeDiagnostics, DiagnosticSeverity};

#[derive(Clone)]
pub struct LoadedClass {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub methods: Vec<MethodCode>,
    pub definition: ClassDefinition,
}

pub struct AppClassLoader {
    classes: HashMap<String, LoadedClass>,
    hierarchy: ClassHierarchy,
    diagnostics: Arc<RuntimeDiagnostics>,
}

impl AppClassLoader {
    pub fn new(diagnostics: Arc<RuntimeDiagnostics>) -> Self {
        Self {
            classes: HashMap::new(),
            hierarchy: ClassHierarchy::new(),
            diagnostics,
        }
    }

    pub fn load_inventory(&mut self, inventory: &ClassInventory) -> Result<(), String> {
        for class_def in inventory.classes() {
            let descriptor = class_def.descriptor.clone();
            if self.classes.contains_key(&descriptor) {
                self.diagnostics.record(
                    DiagnosticSeverity::Warning,
                    format!("Duplicate class descriptor ignored: {}", descriptor),
                );
                continue;
            }

            let super_desc = class_def.super_descriptor.clone();
            let loaded = LoadedClass {
                descriptor: descriptor.clone(),
                super_descriptor: super_desc.clone(),
                methods: class_def.methods.clone(),
                definition: class_def.clone(),
            };

            self.hierarchy.register_class(descriptor.clone(), super_desc);
            self.classes.insert(descriptor, loaded);
        }

        if let Err(e) = self.hierarchy.link_all() {
            self.diagnostics.record(
                DiagnosticSeverity::Error,
                format!("Class hierarchy linking failed: {}", e),
            );
            return Err(e);
        }

        Ok(() സമൂln    }

    pub fn get_class(&self, descriptor: &str) -> Option<&LoadedClass> {
        self.classes.get(descriptor)
    }

    pub fn hierarchy(&self) -> &ClassHierarchy {
        &self.hierarchy
    }
}
