use std::sync::Arc;
use dex_runtime::launcher::{AndroidRuntime, LaunchReport};
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::graphics::{Surface, MotionEvent, InputQueue};
use dex_runtime::framework::{SharedPreferences, Bundle};
use dex_runtime::service_manager::ServiceManager;
use dex_runtime::telemetry::PerformanceTelemetry;

#[test]
fn test_compatibility_suite_orchestration() {
    let mut bionic = BionicEnvironment::new();
    let log_result = bionic.log_print(3, "StrideTest", "Initializing compatibility test suite");
    assert!(log_result.is_ok());

    let sin_val = bionic.math_sin(0.0);
    assert!((sin_val - 0.0).abs() < f64::EPSILON);

    let mut prefs = SharedPreferences::new();
    prefs.put_string("session_id".to_string(), "stride_test_123".to_string());
    prefs.put_int("launch_count".to_string(), 42);
    assert_eq!(prefs.get_string("session_id"), Some(&"stride_test_123".to_string()));
    assert_eq!(prefs.get_int("launch_count"), Some(42));

    let mut surface = Surface::new(720, 1280);
    assert_eq!(surface.width(), 720);
    assert_eq!(surface.height(), 1280);

    let event = MotionEvent::new(0, 100.0, 200.0, 1.0);
    let mut input_queue = InputQueue::new();
    input_queue.push_event(event);
    assert_eq!(input_queue.pending_count(), 1);
    let dispatched = input_queue.pop_event();
    assert!(dispatched.is_some());
    assert_eq!(dispatched.unwrap().x, 100.0);

    let mut service_mgr = ServiceManager::new();
    let start_res = service_mgr.start_service("com.fingersoft.hillclimb.BackgroundService");
    assert!(start_res.is_ok());
    let active_services = service_mgr.list_active_services();
    assert_eq!(active_services.len(), 1);
    let stop_res = service_mgr.stop_service("com.fingersoft.hillclimb.BackgroundService");
    assert!(stop_res.is_ok());

    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(12.5);
    telemetry.record_frame(15.0);
    telemetry.record_frame(14.2);
    assert!(telemetry.current_fps() > 0.0);

    let report = LaunchReport {
        package_name: "com.fingersoft.hillclimb".to_string(),
        main_activity: "com.fingersoft.hillclimb.MainActivity".to_string(),
        dex_count: 1,
        class_count: 50,
        method_count: 400,
        native_libs_loaded: 2,
        success: true,
        error_message: None,
        average_fps: Some(60.0),
        heap_allocated_bytes: Some(1024 * 1024),
    };
    assert!(report.success);
    assert_eq!(report.package_name, "com.fingersoft.hillclimb");
}
