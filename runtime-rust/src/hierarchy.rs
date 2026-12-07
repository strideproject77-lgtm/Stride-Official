use std::collections::HashMap;

#[derive(Debug, Clone, Default)]
pub struct ClassHierarchy {
    pub classes: HashMap<String, ClassInfo>,
}

#[derive(Debug, Clone)]
pub struct ClassInfo {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub interfaces: Vec<String>,
    pub flags: u32,
}

impl ClassHierarchy {
    pub fn new() -> Self {
        Self {
            classes: HashMap::new(),
        }
    }

    pub fn register_class(&mut self, info: ClassInfo) {
        self.classes.insert(info.descriptor.clone(), info);
    }

    pub fn is_assignable_from(&self, target: &str, source: &str) -> bool {
        if target == source {
            return true;
        }
        let mut current = Some(source.to_string());
        while let Some(desc) = current {
            if desc == target {
                return true;
            }
            if let Some(info) = self.classes.get(&desc) {
                for iface in &info.interfaces {
                    if iface == target {
                        return true;
                    }
                }
                current = info.super_descriptor.clone();
            } else {
                break;
            }
        }
        false
    }
}
