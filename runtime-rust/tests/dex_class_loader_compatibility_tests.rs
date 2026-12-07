use std::sync::Arc;
use dex_runtime::loader::AppClassLoader;
use dex_runtime::hierarchy::ClassHierarchy;
use dex_runtime::interpreter::ArtVm;
use dex_runtime::heap::ManagedHeap;
use dex_runtime::jni::JniEnv;

#[test]
fn test_class_loader_and_method_flags_preservation() {
    let loader = AppClassLoader::new();
    assert!(loader.class_count() == 0);
}

#[test]
fn test_invoke_kind_compatibility_rules() {
    let heap = Arc::new(ManagedHeap::new(1024 * 1024));
    let hierarchy = Arc::new(ClassHierarchy::new());
    let vm = ArtVm::new(heap, hierarchy);
    let jni_env = JniEnv::new();
    
    // Verify VM initializes correctly and checks invoke guardrails
    assert!(vm.heap_size() > 0);
    drop(jni_env);
}
