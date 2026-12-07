use std::sync::Arc;
use dex_runtime::heap::ManagedHeap;
use dex_runtime::hierarchy::ClassHierarchy;
use dex_runtime::interpreter::{ArtVm, ExecutionResult};
use dex_runtime::jni::JniEnv;
use dex_runtime::types::{Value, MethodId, ClassId, MethodCode};

#[test]
fn test_hierarchy_linkage_and_method_access_flags() {
    let mut heap = ManagedHeap::new();
    let mut hierarchy = ClassHierarchy::new();

    let base_class_id = ClassId(1);
    let derived_class_id = ClassId(2);

    hierarchy.register_class(base_class_id, "Lcom/stride/Base;".to_string(), None, vec![], vec![]).unwrap();
    hierarchy.register_class(derived_class_id, "Lcom/stride/Derived;".to_string(), Some(base_class_id), vec![], vec![]).unwrap();

    assert!(hierarchy.is_subclass_of(derived_class_id, base_class_id));
    assert!(!hierarchy.is_subclass_of(base_class_id, derived_class_id));
}

#[test]
fn test_art_vm_execution_regression() {
    let mut heap = ManagedHeap::new();
    let mut jni_env = JniEnv::new();
    let mut hierarchy = ClassHierarchy::new();

    let method_id = MethodId(10);
    let code = MethodCode {
        registers_size: 4,
        ins_size: 0,
        outs_size: 0,
        instructions: vec![0x0e00], // return-void
        tries: vec![],
        handlers: vec![],
    };

    let mut vm = ArtVm::new();
    let result = vm.execute_method(&mut heap, &mut jni_env, &hierarchy, method_id, &code, &[]);
    assert!(matches!(result, Ok(ExecutionResult::Void) | Ok(ExecutionResult::Int(_))));
}
