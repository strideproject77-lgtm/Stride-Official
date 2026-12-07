use std::sync::Arc;
use dex_runtime::hierarchy::ClassHierarchy;
use dex_runtime::loader::AppClassLoader;
use dex_runtime::interpreter::ArtVm;
use dex_runtime::heap::ManagedHeap;
use dex_runtime::jni::JniEnv;

#[test]
fn test_class_hierarchy_linking_and_validation() {
    let mut hierarchy = ClassHierarchy::new();
    let base_class = Arc::new(dex_runtime::hierarchy::ClassDef {
        descriptor: "Landroid/app/Activity;".to_string(),
        superclass: Some("Ljava/lang/Object;".to_string()),
        interfaces: vec![],
        access_flags: 1,
        methods: vec![],
        fields: vec![],
    });
    let sub_class = Arc::new(dex_runtime::hierarchy::ClassDef {
        descriptor: "Lcom/stride/MainActivity;".to_string(),
        superclass: Some("Landroid/app/Activity;".to_string()),
        interfaces: vec![],
        access_flags: 1,
        methods: vec![],
        fields: vec![],
    });

    hierarchy.register_class(base_class).unwrap();
    hierarchy.register_class(sub_class).unwrap();

    assert!(hierarchy.is_subtype_of("Lcom/stride/MainActivity;", "Landroid/app/Activity;"));
    assert!(hierarchy.is_subtype_of("Lcom/stride/MainActivity;", "Ljava/lang/Object;"));
    assert!(!hierarchy.is_subtype_of("Landroid/app/Activity;", "Lcom/stride/MainActivity;"));
}

#[test]
fn test_interpreter_execution_safeguards() {
    let heap = Arc::new(ManagedHeap::new(1024 * 1024));
    let mut vm = ArtVm::new(heap);
    let result = vm.execute_method(9999, &[]);
    assert!(result.is_err());
}
