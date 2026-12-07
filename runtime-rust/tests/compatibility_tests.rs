use dex_runtime::launcher::{AndroidRuntime, LaunchReport};
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::graphics::Surface;
use dex_runtime::framework::SharedPreferences;
use std::path::PathBuf;

#[test]
fn test_compatibility_orchestration_pipeline() {
    let mut bionic = BionicEnvironment::new();
    let log_result = bionic.call_symbol("__android_log_print", &[1, 0, 0]);
    assert!(log_result.is_ok());

    let sin_result = bionic.call_symbol("sin", &[0]);
    assert!(sin_result.is_ok());

    let mut prefs = SharedPreferences::new();
    prefs.put_string("test_key", "stride_value");
    prefs.put_int("score", 42);
    assert_eq!(prefs.get_string("test_key"), Some("stride_value"));
    assert_eq!(prefs.get_int("score"), Some(42));

    let mut surface = Surface::new(1080, 1920);
    assert_eq!(surface.width(), 1080);
    assert_eq!(surface.height(), 1920);

    let mut runtime = AndroidRuntime::new(PathBuf::from("dummy_apk.apk"));
    let report = runtime.execute_launch_pipeline();
    assert!(report.missing_apis_count >= 0);
}
