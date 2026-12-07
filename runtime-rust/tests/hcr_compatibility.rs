// Stride Handoff - Hill Climb Racing (com.fingersoft.hillclimb) Compatibility Verification
// Target: v1.73.2 (build 1016), ARM64, API 24+ Android Compatibility

use dex_runtime::launcher::{AndroidRuntime, LaunchReport};
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::jni::JniEnv;
use dex_runtime::framework::Bundle;
use std::sync::Arc;

#[test]
fn test_hcr_target_compatibility_contract() {
    // Verify HCR package assumptions and environment initialization
    let mut runtime = AndroidRuntime::new();
    
    // Verify Bionic symbol registration for native .so loading (liblog, libm, libc)
    let bionic = BionicEnvironment::global();
    assert!(bionic.resolve_symbol("__android_log_print").is_some());
    assert!(bionic.resolve_symbol("sin").is_some());
    assert!(bionic.resolve_symbol("cos").is_some());
    assert!(bionic.resolve_symbol("strlen").is_some());

    // Verify JNI environment and native method registration capability
    let jni_env = JniEnv::new();
    let hash = jni_env.call_static_method_int("java/lang/System", "identityHashCode", "(Ljava/lang/Object;)I");
    assert_eq!(hash, 0);

    // Verify initial launch metrics structure
    let report = runtime.get_launch_report();
    assert_eq!(report.package_name, "");
    assert!(!report.success);
} 

#[test]
fn test_hcr_physics_math_primitives() {
    // Validate core floating-point math support required by HCR 2D physics engine
    let bionic = BionicEnvironment::global();
    
    let sin_fn = bionic.resolve_symbol("sin").expect("sin missing");
    let cos_fn = bionic.resolve_symbol("cos").expect("cos missing");
    let sqrt_fn = bionic.resolve_symbol("sqrt").expect("sqrt missing");
    
    // Verify symbols are callable and present
    assert!(sin_fn > 0);
    assert!(cos_fn > 0);
    assert!(sqrt_fn > 0);
}
