use std::sync::Arc;
use dex_runtime::launcher::{AndroidRuntime, LaunchReport};
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::framework::SharedPreferences;
use dex_runtime::graphics::{Canvas, Paint, PaintStyle, Surface, MotionEvent, InputQueue};
use dex_runtime::opengl::{OpenGlEsEngine, GlesState};
use dex_runtime::service_manager::ServiceManager;
use dex_runtime::telemetry::PerformanceTelemetry;

#[test]
fn test_compatibility_suite_orchestration() {
    let mut bionic = BionicEnvironment::new();
    let log_result = bionic.call_symbol("__android_log_print", &[1, 0, 0]);
    assert!(log_result.is_ok());

    let sin_result = bionic.call_symbol("sin", &[0]);
    assert!(sin_result.is_ok());

    let mut prefs = SharedPreferences::new();
    prefs.put_string("test_key", "test_val");
    assert_eq!(prefs.get_string("test_key"), Some("test_val".to_string()));

    let mut surface = Surface::new(100, 100);
    let mut canvas = Canvas::new(&mut surface);
    let paint = Paint::new(PaintStyle::Fill, 0xFFFF0000);
    canvas.draw_rect(0.0, 0.0, 50.0, 50.0, &paint);
    assert_eq!(surface.get_pixel(10, 10), 0xFFFF0000);

    let mut gl_engine = OpenGlEsEngine::new(100, 100);
    gl_engine.viewport(0, 0, 100, 100);
    gl_engine.clear_color(0.0, 0.0, 0.0, 1.0);
    gl_engine.clear(0x00004000);
    let swap_res = gl_engine.swap_buffers(&mut surface);
    assert!(swap_res.is_ok());

    let mut input_queue = InputQueue::new();
    let motion = MotionEvent::new(0, 10.0, 20.0, 1.0);
    input_queue.push_motion(motion);
    assert_eq!(input_queue.poll_motion().map(|m| m.x), Some(10.0));

    let mut service_mgr = ServiceManager::new();
    let svc_res = service_mgr.start_service("com.example.TestService");
    assert!(svc_res.is_ok());
    let stop_res = service_mgr.stop_service("com.example.TestService");
    assert!(stop_res.is_ok());

    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.6);
    telemetry.record_frame(16.8);
    assert!(telemetry.average_fps() > 0.0);
    assert!(!telemetry.is_anr_flagged());
}
