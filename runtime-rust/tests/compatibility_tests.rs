use std::sync::Arc;
use dex_runtime::hierarchy::{ClassHierarchy, ClassDefinition};
use dex_runtime::heap::ManagedHeap;
use dex_runtime::sync::MonitorManager;
use dex_runtime::exceptions::RuntimeStackTrace;
use dex_runtime::jni::JniEnv;
use dex_runtime::framework::AndroidRuntime;

#[test]
fn test_compatibility_hierarchy_and_multidex_lookup() {
    let mut hierarchy = ClassHierarchy::new();
    let mut heap = ManagedHeap::new();
    let monitors = MonitorManager::new();
    let mut stack = RuntimeStackTrace::new();
    let mut jni = JniEnv::new();

    let class_def = ClassDefinition {
        descriptor: "Lcom/stride/TestClass;".to_string(),
        access_flags: 1,
        superclass_descriptor: Some("Ljava/lang/Object;".to_string()),
        interfaces: vec![],
        methods: vec![],
        fields: vec![],
    };

    assert!(hierarchy.register_class(class_def).is_ok());
    let resolved = hierarchy.resolve_class("Lcom/stride/TestClass;");
    assert!(resolved.is_some());
    assert_eq!(resolved.unwrap().descriptor, "Lcom/stride/TestClass;");
}
