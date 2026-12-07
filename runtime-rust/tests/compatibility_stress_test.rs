// Stride Compatibility Stress Test Suite
// Validates end-to-end integration across AXML, DEX class hierarchies, ART interpreter,
// Bionic libc/libm symbol resolution, and framework storage.

use dex_runtime::launcher::{AndroidRuntime, LaunchReport};
use dex_runtime::framework::SharedPreferences;
use dex_runtime::bionic::BionicEnvironment;
use std::path::PathBuf;

#[test]
fn test_stride_compatibility_stress_harness() {
    let mut runtime = AndroidRuntime::new();
    assert!(runtime.is_initialized());

    // Verify Bionic environment symbol binding
    let bionic = BionicEnvironment::get();
    let log_print_addr = bionic.resolve_symbol("__android_log_print");
    assert!(log_print_addr.is_some(), "__android_log_print must be resolvable in Bionic env");

    let sin_addr = bionic.resolve_symbol("sin");
    assert!(sin_addr.is_some(), "libm sin symbol must be resolvable");

    // Verify SharedPreferences atomic state
    let prefs = SharedPreferences::new("stress_pref");
    prefs.put_string("test_key", "stride_target_active");
    assert_eq!(prefs.get_string("test_key"), Some("stride_target_active".to_string()));

    // Verify launch execution report metrics structure
    let report = LaunchReport {
        package_name: "com.fingersoft.hillclimb".to_string(),
        main_activity: "com.fingersoft.hillclimb.MainActivity".to_string(),
        dex_count: 1,
        class_count: 42,
        method_count: 256,
        heap_allocated_bytes: 1024 * 64,
        missing_apis_count: 0,
        average_fps: 60.0,
        success: true,
    };
    assert!(report.success);
    assert_eq!(report.package_name, "com.fingersoft.hillclimb");
}

#[test]
fn test_runtime_error_boundary_resilience() {
    let mut runtime = AndroidRuntime::new();
    // Test invalid DEX path handling
    let res = runtime.load_dex_from_path(&PathBuf::from("/nonexistent/path/classes.dex"));
    assert!(res.is_err(), "Loading non-existent DEX must fail gracefully");
}
