use std::sync::Arc;
use dex_runtime::launcher::{AndroidRuntime, LaunchConfig};
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::canvas::{Canvas, Paint, PaintStyle, RectF, Path};
use dex_runtime::graphics::{Surface, DisplayMetrics, MotionEvent, KeyEvent, InputQueue};
use dex_runtime::framework::{SharedPreferences, Bundle, Intent, PackageManager, ActivityRecord, ActivityLifecycleState};
use dex_runtime::service_manager::ServiceManager;
use dex_runtime::telemetry::PerformanceTelemetry;

#[test]
fn test_end_to_end_compatibility_orchestration() {
    let mut bionic = BionicEnvironment::new();
    assert!(bionic.resolve_symbol("__android_log_print").is_some());
    assert!(bionic.resolve_symbol("sin").is_some());

    let mut prefs = SharedPreferences::new();
    prefs.put_string("username", "stride_user");
    prefs.put_int("session_count", 42);
    assert_eq!(prefs.get_string("username"), Some("stride_user".to_string()));
    assert_eq!(prefs.get_int("session_count"), Some(42));

    let mut surface = Surface::new(1080, 1920);
    let mut canvas = Canvas::new(&mut surface);
    let paint = Paint {
        color: 0xFFFF0000,
        stroke_width: 5.0,
        style: PaintStyle::Fill,
        anti_alias: true,
    };
    canvas.draw_rect(RectF::new(0.0, 0.0, 100.0, 100.0), &paint);
    assert_eq!(surface.get_pixel(50, 50), 0xFFFF0000);

    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.6);
    telemetry.record_frame(16.6);
    assert!(telemetry.average_fps() > 50.0);
    assert!(!telemetry.anr_watchdog.check_anr(1000));

    let mut service_manager = ServiceManager::new();
    let service_res = service_manager.start_service("com.stride.test.TestService");
    assert!(service_res.is_ok());
    let promoted = service_manager.start_foreground("com.stride.test.TestService", 1, Bundle::new());
    assert!(promoted.is_ok());
    let stopped = service_manager.stop_service("com.stride.test.TestService");
    assert!(stopped.is_ok());

    let mut input_queue = InputQueue::new();
    let motion_event = MotionEvent::down(1, 100.0, 200.0);
    input_queue.push_motion(motion_event);
    assert_eq!(input_queue.pending_motion_count(), 1);
    let dispatched = input_queue.pop_motion();
    assert!(dispatched.is_some());

    let config = LaunchConfig {
        apk_path: "dummy.apk".to_string(),
        max_execution_steps: 1000,
    };
    let runtime = AndroidRuntime::new(config);
    assert!(runtime.is_ok());
}
