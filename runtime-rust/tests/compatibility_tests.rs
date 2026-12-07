use std::sync::Arc;
use dex_runtime::launcher::{AndroidRuntime, LaunchReport};
use dex_runtime::framework::{Bundle, Intent, ActivityLifecycleState};
use dex_runtime::graphics::{Surface, DisplayMetrics, ScreenOrientation, MotionEvent, KeyEvent, InputQueue};
use dex_runtime::audio::AudioTrack;
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::native::NativeLinker;
use dex_runtime::telemetry::PerformanceTelemetry;
use dex_runtime::service_manager::ServiceManager;
use dex_runtime::activity_manager::ActivityManager;
use dex_runtime::package::{ObbFile, XapkBundle};

#[test]
fn test_compatibility_suite_orchestration() {
    let mut bionic = BionicEnvironment::new();
    assert!(bionic.resolve_symbol("__android_log_print").is_some());
    assert!(bionic.resolve_symbol("sin").is_some());
    assert!(bionic.resolve_symbol("strlen").is_some());

    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.6);
    telemetry.record_frame(15.0);
    assert!(telemetry.average_fps() > 0.0);
    assert!(telemetry.one_percent_low_fps() > 0.0);

    let mut input_queue = InputQueue::new();
    input_queue.push_motion(MotionEvent::new(0, 100.0, 200.0, 1));
    input_queue.push_key(KeyEvent::new(4, 1));
    assert!(input_queue.poll_motion().is_some());
    assert!(input_queue.poll_key().is_some());

    let mut service_mgr = ServiceManager::new();
    service_mgr.start_service("com.example.TestService");
    assert!(service_mgr.is_running("com.example.TestService"));
    service_mgr.stop_service("com.example.TestService");
    assert!(!service_mgr.is_running("com.example.TestService"));

    let mut activity_mgr = ActivityManager::new();
    activity_mgr.push_activity("com.example.MainActivity");
    assert_eq!(activity_mgr.current_activity(), Some("com.example.MainActivity"));
    activity_mgr.pop_activity();
    assert_eq!(activity_mgr.current_activity(), None);

    let surface = Surface::new(1080, 1920);
    assert_eq!(surface.width(), 1080);
    assert_eq!(surface.height(), 1920);
}
