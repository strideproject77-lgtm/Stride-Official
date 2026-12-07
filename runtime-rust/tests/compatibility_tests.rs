use std::sync::Arc;
use dex_runtime::hierarchy::ClassHierarchy;
use dex_runtime::interpreter::ArtVm;
use dex_runtime::framework::AndroidRuntime;
use dex_runtime::heap::ManagedHeap;
use dex_runtime::jni::JniEnv;

#[test]
fn test_class_hierarchy_method_flags_and_regression()
{
    let mut hierarchy = ClassHierarchy::new();
    hierarchy.register_class("Lcom/stride/TestInterface;", vec!["abstract".to_string()], vec![]);
    hierarchy.register_class("Lcom/stride/TestImpl;", vec![], vec!["Lcom/stride/TestInterface;".to_string()]);

    let abstract_flags = hierarchy.get_method_flags("Lcom/stride/TestInterface;", "doWork", "()V");
    assert!(abstract_flags.is_some());
    assert!(abstract_flags.unwrap().contains(&"abstract".to_string()));
}

#[test]
fn test_invoke_kind_compatibility_rejection()
{
    let mut vm = ArtVm::new();
    let result = vm.invoke_static_checked("non/existent/Owner", "missingMethod", "()V", &[]);
    assert!(result.is_err());
}

#[test]
fn test_android_runtime_subsystem_smoke()
{
    let runtime = AndroidRuntime::new();
    assert_eq!(runtime.get_missing_apis_count(), 0);
}
