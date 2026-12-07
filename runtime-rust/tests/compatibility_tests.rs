use dex_runtime::AndroidRuntime;
use std::path::PathBuf;

#[test]
fn test_compatibility_engine_milestone() {
    let mut runtime = AndroidRuntime::new();
    let report = runtime.launch_apk(&PathBuf::from("nonexistent.apk"));
    assert!(!report.success);
    assert!(report.missing_apis_count >= 0);
}
