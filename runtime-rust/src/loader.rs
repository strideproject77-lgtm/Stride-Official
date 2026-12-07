use std::collections::HashMap;
use std::sync::Arc;
use dex_inspector::classes::{ClassInventory, ClassDefinition};
use crate::hierarchy::ClassHierarchy;
use crate::interpreter::{MethodCode, ArtVm};
use crate::heap::ManagedHeap;
use crate::jni::JniEnv;
use crate::exceptions::RuntimeStackTrace;

#[derive(Clone)]
pub struct LoadedMethod {
    pub owner: String,
    pub name: String,
    pub prototype: String,
    pub access_flags: u32,
    pub code: Option<MethodCode>,
}

#[derive(Clone)]
pub struct LoadedClass {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub access_flags: u32,
    pub methods: HashMap<String, LoadedMethod>,
    pub initialized: bool,
}

pub struct AppClassLoader {
    classes: HashMap<String, LoadedClass>,
    hierarchy: ClassHierarchy,
}

impl AppClassLoader {
    pub fn new() -> Self {
        Self {
            classes: HashMap::new(),
            hierarchy: ClassHierarchy::new(),
        }
    }

    pub fn load_dex_inventory(&mut self, inventory: &ClassInventory) {
        for class_def in inventory.classes() {
            let descriptor = class_def.descriptor().to_string();
            let super_descriptor = class_def.superclass_descriptor().map(|s| s.to_string());
            let access_flags = class_def.access_flags();

            let mut methods = HashMap::new();
            for m in class_def.methods() {
                let key = format!("{}#{}", m.name(), m.prototype());
                let code = m.code_item().map(|ci| MethodCode {
                    registers_size: ci.registers_size() as usize,
                    ins_size: ci.ins_size() as usize,
                    outs_size: ci.outs_size() as usize,
                    instructions: ci.instructions().to_vec(),
                    tries: ci.tries().iter().map(|t| crate::interpreter::TryItem {
                        start_addr: t.start_addr,
                        insn_count: t.insn_count,
                        handler_off: t.handler_off,
                    }).collect(),
                    handlers: ci.handlers().iter().map(|h| crate::interpreter::CatchHandler {
                        type_idx: h.type_idx,
                        address: h.address,
                    }).collect(),
                });

                methods.insert(key, LoadedMethod {
                    owner: descriptor.clone(),
                    name: m.name().to_string(),
                    prototype: m.prototype().to_string(),
                    access_flags: m.access_flags(),
                    code,
                });
            }

            let loaded_class = LoadedClass {
                descriptor: descriptor.clone(),
                super_descriptor,
                access_flags,
                methods,
                initialized: false,
            };

            self.hierarchy.register_class(class_def.clone());
            self.classes.insert(descriptor, loaded_class);
        }

        self.hierarchy.link_hierarchies();
    }

    pub fn get_class(&self, descriptor: &str) -> Option<&LoadedClass> {
        self.classes.get(descriptor)
    }

    pub fn initialize_class(&mut self, descriptor: &str, heap: &mut ManagedHeap, jni: &mut JniEnv) {
        if let Some(class) = self.classes.get_mut(descriptor) {
            if class.initialized {
                return;
            }
            class.initialized = true;

            let clinit_key = "<clinit>()V".to_string();
            if let Some(method) = class.methods.get(&clinit_key) {
                if let Some(ref code) = method.code {
                    let mut vm = ArtVm::new(code.clone(), heap, jni);
                    let _ = vm.execute();
                }
            }
        }
    }
}
