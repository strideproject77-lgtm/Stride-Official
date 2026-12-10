use crate::classes::ClassInventory;
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InventoryAuditError {
    InvalidClassDescriptor(String),
    InvalidTypeDescriptor(String),
    InvalidMethodPrototype(String),
    DuplicateClass(String),
    DuplicateField(String),
    DuplicateMethod(String),
    InvalidInterface(String),
    InvalidSuperclass(String),
    InvalidMethodReference(String),
    InvalidFieldReference(String),
    InvalidClassMemberCounts(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryAuditReport {
    pub classes_checked: usize,
    pub methods_checked: usize,
    pub fields_checked: usize,
    pub method_references_checked: usize,
    pub field_references_checked: usize,
    pub type_descriptors_checked: usize,
}

fn parse_descriptor(bytes: &[u8], cursor: &mut usize, allow_void: bool) -> bool {
    let Some(&first) = bytes.get(*cursor) else { return false; };
    match first {
        b'V' if allow_void => { *cursor += 1; true }
        b'Z' | b'B' | b'C' | b'S' | b'I' | b'J' | b'F' | b'D' => {
            *cursor += 1;
            true
        }
        b'L' => {
            let start = *cursor + 1;
            let Some(relative_end) = bytes.get(start..).and_then(|tail| tail.iter().position(|b| *b == b';')) else {
                return false;
            };
            let end = start + relative_end;
            if end == start { return false; }
            let name = &bytes[start..end];
            if name[0] == b'/' || name[name.len() - 1] == b'/'
                || name.windows(2).any(|pair| pair == b"//")
                || name.iter().any(|b| matches!(*b, b'.' | b'[' | b'(' | b')' | b';' | b']') || *b == 0)
            {
                return false;
            }
            *cursor = end + 1;
            true
        }
        b'[' => {
            let mut dimensions = 0usize;
            while bytes.get(*cursor) == Some(&b'[') {
                dimensions += 1;
                *cursor += 1;
                if dimensions > 255 { return false; }
            }
            parse_descriptor(bytes, cursor, false)
        }
        _ => false,
    }
}

pub fn is_valid_type_descriptor(descriptor: &str, allow_void: bool) -> bool {
    let bytes = descriptor.as_bytes();
    let mut cursor = 0usize;
    parse_descriptor(bytes, &mut cursor, allow_void) && cursor == bytes.len()
}

pub fn is_valid_class_descriptor(descriptor: &str) -> bool {
    descriptor.starts_with('L') && descriptor.ends_with(';')
        && is_valid_type_descriptor(descriptor, false)
}

/// DEX method_id.class_idx may legally name an array type for array-specific
/// virtual methods such as [I.clone(). It is still a reference type, even
/// though it is not a class_def descriptor.
pub fn is_valid_method_owner_descriptor(descriptor: &str) -> bool {
    is_valid_class_descriptor(descriptor)
        || (descriptor.starts_with('[') && is_valid_type_descriptor(descriptor, false))
}

pub fn is_valid_method_prototype(prototype: &str) -> bool {
    let bytes = prototype.as_bytes();
    if bytes.first() != Some(&b'(') { return false; }
    let mut cursor = 1usize;
    let mut words = 0usize;
    while bytes.get(cursor) != Some(&b')') {
        let start = cursor;
        if !parse_descriptor(bytes, &mut cursor, false) { return false; }
        let descriptor = &prototype[start..cursor];
        words = match words.checked_add(if matches!(descriptor, "J" | "D") { 2 } else { 1 }) {
            Some(value) if value <= 255 => value,
            _ => return false,
        };
    }
    if bytes.get(cursor) != Some(&b')') { return false; }
    cursor += 1;
    parse_descriptor(bytes, &mut cursor, true) && cursor == bytes.len()
}

/// Audits all parsed metadata before any class or method is staged in the live loader.
pub fn audit_inventory(inventory: &ClassInventory) -> Result<InventoryAuditReport, InventoryAuditError> {
    let mut report = InventoryAuditReport {
        classes_checked: 0, methods_checked: 0, fields_checked: 0,
        method_references_checked: 0, field_references_checked: 0,
        type_descriptors_checked: 0,
    };
    for descriptor in &inventory.type_descriptors {
        if !is_valid_type_descriptor(descriptor, true) {
            return Err(InventoryAuditError::InvalidTypeDescriptor(descriptor.clone()));
        }
        report.type_descriptors_checked += 1;
    }

    let mut class_descriptors = HashSet::new();
    for class in &inventory.classes {
        if !is_valid_class_descriptor(&class.descriptor) {
            return Err(InventoryAuditError::InvalidClassDescriptor(class.descriptor.clone()));
        }
        if !class_descriptors.insert(class.descriptor.as_str()) {
            return Err(InventoryAuditError::DuplicateClass(class.descriptor.clone()));
        }
        if let Some(index) = class.superclass_index {
            let parent = inventory.type_descriptors.get(index as usize)
                .filter(|descriptor| is_valid_class_descriptor(descriptor))
                .ok_or_else(|| InventoryAuditError::InvalidSuperclass(format!("{} -> type@{}", class.descriptor, index)))?;
            if parent == &class.descriptor {
                return Err(InventoryAuditError::InvalidSuperclass(format!("{} extends itself", class.descriptor)));
            }
        }
        let mut interfaces = HashSet::new();
        for interface in &class.interface_descriptors {
            if !is_valid_class_descriptor(interface) || !interfaces.insert(interface.as_str()) {
                return Err(InventoryAuditError::InvalidInterface(format!("{} implements {}", class.descriptor, interface)));
            }
        }

        if class.static_field_count as usize + class.instance_field_count as usize != class.fields.len()
            || class.direct_method_count as usize + class.virtual_method_count as usize != class.methods.len()
        {
            return Err(InventoryAuditError::InvalidClassMemberCounts(class.descriptor.clone()));
        }

        let mut field_keys = HashSet::new();
        for field in &class.fields {
            if !is_valid_type_descriptor(&field.field_type, false) {
                return Err(InventoryAuditError::InvalidTypeDescriptor(format!("{}->{}:{}", class.descriptor, field.name, field.field_type)));
            }
            if field.name.is_empty() || !field_keys.insert((field.name.as_str(), field.field_type.as_str())) {
                return Err(InventoryAuditError::DuplicateField(format!("{}->{}:{}", class.descriptor, field.name, field.field_type)));
            }
            if (field.access_flags & 0x0008 != 0) != field.is_static {
                return Err(InventoryAuditError::DuplicateField(format!("{}->{}:{} (static flag mismatch)", class.descriptor, field.name, field.field_type)));
            }
            report.fields_checked += 1;
        }

        let mut method_keys = HashSet::new();
        for method in &class.methods {
            if !is_valid_method_prototype(&method.prototype) {
                return Err(InventoryAuditError::InvalidMethodPrototype(format!("{}->{}{}", class.descriptor, method.name, method.prototype)));
            }
            if method.name.is_empty() || !method_keys.insert((method.name.as_str(), method.prototype.as_str())) {
                return Err(InventoryAuditError::DuplicateMethod(format!("{}->{}{}", class.descriptor, method.name, method.prototype)));
            }
            report.methods_checked += 1;
        }
        report.classes_checked += 1;
    }

    let mut method_refs = HashSet::new();
    for reference in &inventory.method_references {
        if !is_valid_method_owner_descriptor(&reference.class_descriptor)
            || reference.name.is_empty()
            || !is_valid_method_prototype(&reference.prototype)
            || !method_refs.insert((reference.class_descriptor.as_str(), reference.name.as_str(), reference.prototype.as_str()))
        {
            return Err(InventoryAuditError::InvalidMethodReference(format!("{}->{}{}", reference.class_descriptor, reference.name, reference.prototype)));
        }
        report.method_references_checked += 1;
    }

    let mut field_refs = HashSet::new();
    for reference in &inventory.field_references {
        if !is_valid_class_descriptor(&reference.class_descriptor)
            || reference.name.is_empty()
            || !is_valid_type_descriptor(&reference.field_type, false)
            || !field_refs.insert((reference.class_descriptor.as_str(), reference.name.as_str(), reference.field_type.as_str()))
        {
            return Err(InventoryAuditError::InvalidFieldReference(format!("{}->{}:{}", reference.class_descriptor, reference.name, reference.field_type)));
        }
        report.field_references_checked += 1;
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classes::{ClassDefinition, ClassInventory};

    fn inventory() -> ClassInventory {
        ClassInventory {
            classes: Vec::new(), method_references: Vec::new(), field_references: Vec::new(),
            strings: Vec::new(), type_descriptors: Vec::new(),
            proto_references: Vec::new(), method_handles: Vec::new(), call_sites: Vec::new(),
        }
}

    #[test]
    fn accepts_primitive_reference_and_array_descriptors() {
        for descriptor in ["V", "Z", "B", "C", "S", "I", "J", "F", "D", "Ljava/lang/String;", "[I", "[[J", "[Ljava/lang/Object;"] {
            assert!(is_valid_type_descriptor(descriptor, true), "{descriptor}");
        }
    }

    #[test]
    fn rejects_malformed_descriptors() {
        for descriptor in ["", "Q", "Ljava/lang/String", "Ljava//lang/String;", "[V", "[[[", "L;", "Ljava.lang.String;", "L/a;"] {
            assert!(!is_valid_type_descriptor(descriptor, false), "{descriptor}");
        }
    }

    #[test]
    fn validates_method_prototypes_and_parameter_word_limit() {
        assert!(is_valid_method_prototype("(Ljava/lang/String;J[D)Ljava/lang/Object;"));
        assert!(is_valid_method_prototype("()V"));
        for prototype in ["", "(V)V", "(I)", "()VV", "(Ljava/lang/String)V", &format!("({})V", "I".repeat(256))] {
            assert!(!is_valid_method_prototype(prototype), "{prototype}");
        }
    }

    #[test]
    fn accepts_array_owned_method_references_from_real_dex_method_ids() {
        let mut data = inventory();
        for (method_index, class_descriptor) in [
            (0, "[I"),
            (1, "[B"),
            (2, "[Ljava/lang/Object;"),
        ] {
            data.method_references.push(crate::classes::MethodReference {
                method_index,
                class_descriptor: class_descriptor.into(),
                name: "clone".into(),
                prototype: "()Ljava/lang/Object;".into(),
            });
        }
        let report = audit_inventory(&data).expect("array method owners are valid DEX references");
        assert_eq!(report.method_references_checked, 3);
    }

    #[test]
    fn rejects_primitive_non_array_method_owners() {
        assert!(!is_valid_method_owner_descriptor("I"));
        assert!(!is_valid_method_owner_descriptor("V"));
        assert!(!is_valid_method_owner_descriptor("[V"));
        assert!(!is_valid_method_owner_descriptor("[["));
    }

    #[test]
    fn audits_empty_inventory() { assert_eq!(audit_inventory(&inventory()).unwrap().classes_checked, 0); }

    #[test]
    fn rejects_duplicate_class_definitions() {
        let mut data = inventory();
        let class = ClassDefinition {
            class_index: 0, descriptor: "Lsample/App;".into(), access_flags: 1,
            superclass_index: None, interface_descriptors: Vec::new(),
            static_field_count: 0, instance_field_count: 0, direct_method_count: 0,
            virtual_method_count: 0, fields: Vec::new(), methods: Vec::new(),
        };
        data.classes.push(class.clone());
        data.classes.push(class);
        assert!(matches!(audit_inventory(&data), Err(InventoryAuditError::DuplicateClass(_))));
    }
}
