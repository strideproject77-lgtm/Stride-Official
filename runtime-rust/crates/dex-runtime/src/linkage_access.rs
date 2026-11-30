use crate::hierarchy::ClassHierarchy;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberKind { Method, Field }

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessError {
    PrivateAccess { owner: String, caller: String },
    ProtectedAccess { owner: String, caller: String },
    PackageAccess { owner: String, caller: String },
    InvalidClassDescriptor(String),
}

pub const ACC_PUBLIC: u32 = 0x0001;
pub const ACC_PRIVATE: u32 = 0x0002;
pub const ACC_PROTECTED: u32 = 0x0004;
pub const ACC_STATIC: u32 = 0x0008;

fn package_name(descriptor: &str) -> Option<&str> {
    let inner = descriptor.strip_prefix('L')?.strip_suffix(';')?;
    let separator = inner.rfind('/');
    match separator {
        Some(index) => Some(&inner[..index]),
        None => Some(""),
    }
}

fn is_same_package(left: &str, right: &str) -> bool {
    package_name(left).is_some() && package_name(left) == package_name(right)
}

fn is_valid_class_descriptor(descriptor: &str) -> bool {
    let Some(inner) = descriptor.strip_prefix('L').and_then(|s| s.strip_suffix(';')) else {
        return false;
    };
    !inner.is_empty()
        && !inner.contains('.')
        && !inner.contains(';')
        && !inner.contains('[')
        && !inner.contains("//")
        && !inner.starts_with('/')
        && !inner.ends_with('/')
}

pub fn check_member_access(
    hierarchy: &ClassHierarchy,
    owner: &str,
    caller: &str,
    access_flags: u32,
) -> Result<(), AccessError> {
    if !is_valid_class_descriptor(owner) {
        return Err(AccessError::InvalidClassDescriptor(owner.to_owned()));
    }
    if !is_valid_class_descriptor(caller) {
        return Err(AccessError::InvalidClassDescriptor(caller.to_owned()));
    }
    // Reject contradictory visibility bits rather than allowing public to win.
    let visibility = access_flags & (ACC_PUBLIC | ACC_PRIVATE | ACC_PROTECTED);
    if visibility.count_ones() > 1 {
        return Err(AccessError::PackageAccess {
            owner: owner.to_owned(), caller: caller.to_owned(),
        });
    }
    if visibility == ACC_PUBLIC || owner == caller {
        return Ok(());
    }
    if visibility == ACC_PRIVATE {
        return Err(AccessError::PrivateAccess {
            owner: owner.to_owned(), caller: caller.to_owned(),
        });
    }
    let same_package = is_same_package(owner, caller);
    if visibility == ACC_PROTECTED {
        if same_package || hierarchy.is_assignable_from(owner, caller) {
            return Ok(());
        }
        return Err(AccessError::ProtectedAccess {
            owner: owner.to_owned(), caller: caller.to_owned(),
        });
    }
    if same_package {
        return Ok(());
    }
    Err(AccessError::PackageAccess {
        owner: owner.to_owned(), caller: caller.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hierarchy::{ClassHierarchy, RuntimeClass};

    fn hierarchy() -> ClassHierarchy {
        let mut hierarchy = ClassHierarchy::new();
        hierarchy.register_class(RuntimeClass::new("Lsample/Base;", Some("Ljava/lang/Object;")));
        hierarchy.register_class(RuntimeClass::new("Lsample/Child;", Some("Lsample/Base;")));
        hierarchy.register_class(RuntimeClass::new("Lother/External;", Some("Ljava/lang/Object;")));
        hierarchy
    }

    #[test]
    fn public_member_is_accessible() {
        assert!(check_member_access(&hierarchy(), "Lsample/Base;", "Lother/External;", ACC_PUBLIC).is_ok());
    }

    #[test]
    fn private_member_is_only_accessible_to_owner() {
        let h = hierarchy();
        assert!(check_member_access(&h, "Lsample/Base;", "Lsample/Base;", ACC_PRIVATE).is_ok());
        assert!(matches!(check_member_access(&h, "Lsample/Base;", "Lsample/Child;", ACC_PRIVATE), Err(AccessError::PrivateAccess { .. })));
    }

    #[test]
    fn package_private_requires_same_package() {
        let h = hierarchy();
        assert!(check_member_access(&h, "Lsample/Base;", "Lsample/Child;", 0).is_ok());
        assert!(matches!(check_member_access(&h, "Lsample/Base;", "Lother/External;", 0), Err(AccessError::PackageAccess { .. })));
    }

    #[test]
    fn protected_allows_subclass_outside_package() {
        let h = hierarchy();
        assert!(check_member_access(&h, "Lsample/Base;", "Lsample/Child;", ACC_PROTECTED).is_ok());
        assert!(matches!(check_member_access(&h, "Lsample/Base;", "Lother/External;", ACC_PROTECTED), Err(AccessError::ProtectedAccess { .. })));
    }

    #[test]
    fn rejects_malformed_class_descriptors() {
        assert!(matches!(check_member_access(&hierarchy(), "sample/Base", "Lsample/Child;", ACC_PUBLIC), Err(AccessError::InvalidClassDescriptor(_))));
    }

    #[test]
    fn array_covariance_and_primitive_array_rules() {
        let h = hierarchy();
        assert!(h.is_assignable_from("[Ljava/lang/Object;", "[Ljava/lang/String;"));
        assert!(h.is_assignable_from("Ljava/lang/Object;", "[I"));
        assert!(h.is_assignable_from("Ljava/lang/Cloneable;", "[[I"));
        assert!(!h.is_assignable_from("[J", "[I"));
        assert!(!h.is_assignable_from("[I", "[F"));
        assert!(h.is_assignable_from("[[I", "[[I"));
        assert!(!h.is_assignable_from("[[I", "[I"));
    }

    #[test]
    fn nested_interface_cycle_is_detected() {
        let mut h = ClassHierarchy::new();
        let mut a = RuntimeClass::new("Lcycle/A;", Some("Ljava/lang/Object;"));
        let mut b = RuntimeClass::new("Lcycle/B;", Some("Ljava/lang/Object;"));
        let mut c = RuntimeClass::new("Lcycle/C;", Some("Ljava/lang/Object;"));
        a.access_flags |= 0x0200;
        b.access_flags |= 0x0200;
        c.access_flags |= 0x0200;
        a.interface_descriptors.push("Lcycle/B;".into());
        b.interface_descriptors.push("Lcycle/C;".into());
        c.interface_descriptors.push("Lcycle/B;".into());
        h.register_class(a); h.register_class(b); h.register_class(c);
        assert!(matches!(h.validate_hierarchy(), Err(crate::hierarchy::HierarchyError::CircularInterface(_))));
    }

    #[test]
    fn resolves_inherited_field_by_exact_descriptor() {
        use stride_dex_inspector::classes::FieldDefinition;
        let mut h = ClassHierarchy::new();
        let mut parent = RuntimeClass::new("Lsample/Parent;", Some("Ljava/lang/Object;"));
        parent.fields.insert("score".into(), FieldDefinition {
            field_index: 0, name: "score".into(), field_type: "I".into(),
            access_flags: ACC_PUBLIC, is_static: false, initial_int_value: None,
        });
        h.register_class(parent);
        h.register_class(RuntimeClass::new("Lsample/Child;", Some("Lsample/Parent;")));
        assert!(h.resolve_field_typed("Lsample/Child;", "score", "I").is_some());
        assert!(h.resolve_field_typed("Lsample/Child;", "score", "J").is_none());
    }
}
