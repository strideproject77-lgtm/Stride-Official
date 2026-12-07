use std::sync::Arc;
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::canvas::{Canvas, Paint, PaintStyle, RectF};
use dex_runtime::framework::{AndroidRuntime, LaunchReport, SharedPreferences};
use dex_runtime::gl::{GlesState, OpenGlEsEngine};
use dex_runtime::graphics::{DisplayMetrics, InputQueue, KeyEvent, MotionEvent, Surface};
use dex_runtime::jni::JniEnv;
use dex_runtime::service_manager::ServiceManager;
use dex_runtime::telemetry::PerformanceTelemetry;

#[test]
fn test_bionic_and_native_resolution() {
    let mut env = BionicEnvironment::new();
    let log_fn = env.resolve_symbol("__android_log_print");
    assert!(log_fn.is_some());
    let sin_fn = env.resolve_symbol("sin");
    assert!(sin_fn.is_some());
}

#[test]
fn test_shared_preferences_persistence() {
    let mut prefs = SharedPreferences::new();
    prefs.put_string("username", "stride_user");
    prefs.put_int("score", 1337);
    assert_eq!(prefs.get_string("username"), Some("stride_user".to_string()));
    assert_eq!(prefs.get_int("score"), Some(1337));
}

#[test]
fn test_canvas_rasterization() {
    let mut surface = Surface::new(100, 100);
    let mut canvas = Canvas::new(&mut surface);
    let paint = Paint::new(0xFF00FF00, PaintStyle::Fill);
    let rect = RectF::new(10.0, 10.0, 50.0, 50.0);
    canvas.draw_rect(&rect, &paint);
    assert_eq!(surface.get_pixel(20, 20), 0xFF00FF00);
}

#[test]
fn test_opengles_context_and_swap() {
    let mut gles = OpenGlEsEngine::new();
    let surface = Surface::new(64, 64);
    let ctx = gles.create_context();
    gles.make_current(ctx);
    gles.viewport(0, 0, 64, 64);
    gles.clear_color(1.0, 0.0, 0.0, 1.0);
    gles.clear(GlesState::COLOR_BUFFER_BIT);
    gles.swap_buffers(&surface);
    assert_eq!(surface.get_pixel(32, 32), 0xFFFF0000);
}

#[test]
fn test_input_queue_dispatch() {
    let mut queue = InputQueue::new();
    let event = MotionEvent::down(100.0, 200.0, 1.0);
    queue.push_motion(event);
    let dispatched = queue.pop_motion();
    assert!(dispatched.is_some());
    assert_eq!(dispatched.unwrap().x, 100.0);
}

#[test]
fn test_service_manager_lifecycle() {
    let mut sm = ServiceManager::new();
    let token = sm.start_service("com.stride.AudioService");
    assert!(sm.is_running(token));
    sm.start_foreground(token, 1, "Playing Audio");
    assert!(sm.is_foreground(token));
    sm.stop_service(token);
    assert!(!sm.is_running(token));
}

#[test]
fn test_performance_telemetry_fps() {
    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.6);
    telemetry.record_frame(16.6);
    assert!(telemetry.current_fps() > 50.0);
    assert!(telemetry.one_percent_low_fps() > 0.0);
}
