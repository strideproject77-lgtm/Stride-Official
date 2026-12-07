use std::sync::Arc;
use dex_runtime::launcher::{AndroidRuntime, LaunchReport};
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::graphics::{Canvas, Paint, PaintStyle, RectF, Surface, MotionEvent, MotionAction, InputQueue};
use dex_runtime::framework::{SharedPreferences, ServiceManager};
use dex_runtime::sync::PerformanceTelemetry;

#[test]
fn test_bionic_libc_libm_symbols() {
    let bionic = BionicEnvironment::new();
    let log_result = bionic.call_log_print(3, "StrideTest", "Hello Bionic");
    assert!(log_result.is_ok());

    let sin_val = bionic.call_libm_sin(0.0);
    assert!((sin_val - 0.0).abs() < 1.0_f64);
}

#[test]
fn test_shared_preferences_persistence() {
    let prefs = SharedPreferences::new();
    prefs.put_string("username", "stride_user");
    prefs.put_int("score", 42);

    assert_eq!(prefs.get_string("username").as_deref(), Some("stride_user"));
    assert_eq!(prefs.get_int("score"), Some(42));
}

#[test]
fn test_canvas_geometry_rasterization() {
    let mut surface = Surface::new(100, 100);
    let mut canvas = Canvas::new(&mut surface);
    let paint = Paint {
        color: 0xFFFF0000,
        stroke_width: 2.0,
        style: PaintStyle::Fill,
    };
    let rect = RectF { left: 10.0, top: 10.0, right: 40.0, bottom: 40.0 };
    canvas.draw_rect(&rect, &paint);

    let pixel = surface.get_pixel(20, 20);
    assert_eq!(pixel, 0xFFFF0000);
}

#[test]
fn test_motion_event_input_dispatch() {
    let queue = InputQueue::new();
    let event = MotionEvent {
        action: MotionAction::Down,
        x: 150.0,
        y: 250.0,
        pressure: 1.0,
        pointer_id: 0,
    };
    queue.push_motion_event(event);

    let dispatched = queue.pop_motion_event();
    assert!(dispatched.is_some());
    let ev = dispatched.unwrap();
    assert_eq!(ev.x, 150.0);
    assert_eq!(ev.y, 250.0);
}

#[test]
fn test_service_manager_lifecycle() {
    let mut sm = ServiceManager::new();
    let started = sm.start_service("com.stride.test.BackgroundService");
    assert!(started);
    assert!(sm.is_running("com.stride.test.BackgroundService"));

    let promoted = sm.start_foreground("com.stride.test.BackgroundService", 1001, "Active");
    assert!(promoted);

    let stopped = sm.stop_service("com.stride.test.BackgroundService");
    assert!(stopped);
    assert!(!sm.is_running("com.stride.test.BackgroundService"));
}

#[test]
fn test_performance_telemetry_and_anr() {
    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.6);
    telemetry.record_frame(15.0);
    assert!(telemetry.current_fps() > 50.0);

    let anr_flagged = telemetry.check_anr(6000);
    assert!(anr_flagged);
}
