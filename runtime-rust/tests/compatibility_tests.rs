use std::sync::Arc;
use dex_runtime::launcher::AndroidRuntime;
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::graphics::Surface;
use dex_runtime::input::MotionEvent;
use dex_runtime::framework::SharedPreferences;
use dex_runtime::telemetry::PerformanceTelemetry;

#[test]
fn test_compatibility_e2e_orchestration() {
    let mut bionic = BionicEnvironment::new();
    bionic.register_host_fn("sin", |_args| 0.0);
    bionic.register_host_fn("__android_log_print", |_args| 0.0);

    let mut runtime = AndroidRuntime::new();
    let surface = Arc::new(Surface::new(720, 1280));
    runtime.set_surface(surface.clone());

    let mut prefs = SharedPreferences::new();
    prefs.put_string("user_name".to_string(), "StrideTester".to_string());
    prefs.put_int("launch_count".to_string(), 42);
    assert_eq!(prefs.get_string("user_name"), Some("StrideTester".to_string()));
    assert_eq!(prefs.get_int("launch_count"), Some(42));

    let event = MotionEvent::new(0, 100.0, 200.0, 1.0);
    runtime.dispatch_touch(event);

    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.5);
    telemetry.record_frame(15.8);
    assert!(telemetry.average_fps() > 50.0);

    let report = runtime.generate_launch_report();
    assert_eq!(report.lifecycle_state, "Initialized");
}
