use std::sync::Arc;
use dex_runtime::launcher::{AndroidRuntime, LaunchReport};
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::framework::{SharedPreferences, ServiceManager};
use dex_runtime::graphics::{Canvas, Paint, PaintStyle, RectF, Path, MotionEvent, InputQueue, Surface};
use dex_runtime::gl::OpenGlEsEngine;
use dex_runtime::telemetry::PerformanceTelemetry;

#[test]
fn test_end_to_end_compatibility_orchestration() {
    let mut bionic = BionicEnvironment::new();
    let log_result = bionic.call_symbol("__android_log_print", &[3, 0, 0]);
    assert!(log_result.is_ok());

    let sin_result = bionic.call_symbol("sin", &[4607182418800017408]);
    assert!(sin_result.is_ok());

    let mut prefs = SharedPreferences::new();
    prefs.put_string("username", "stride_user");
    prefs.put_int("score", 9999);
    assert_eq!(prefs.get_string("username"), Some("stride_user".to_string()));
    assert_eq!(prefs.get_int("score"), Some(9999));

    let mut surface = Surface::new(1080, 1920);
    let mut canvas = Canvas::new(&mut surface);
    let mut paint = Paint::new();
    paint.set_style(PaintStyle::Fill);
    let rect = RectF::new(0.0, 0.0, 100.0, 100.0);
    canvas.draw_rect(&rect, &paint);
    assert_eq!(surface.width(), 1080);
    assert_eq!(surface.height(), 1920);

    let mut gl_engine = OpenGlEsEngine::new();
    assert!(gl_engine.init_surface(1080, 1920).is_ok());
    gl_engine.viewport(0, 0, 1080, 1920);
    gl_engine.clear_color(0.0, 0.0, 0.0, 1.0);
    gl_engine.clear();
    assert!(gl_engine.swap_buffers().is_ok());

    let mut input_queue = InputQueue::new();
    let event = MotionEvent::new(0, 100.0, 200.0, 1.0);
    input_queue.push_event(event);
    let dispatched = input_queue.pop_event();
    assert!(dispatched.is_some());

    let mut service_mgr = ServiceManager::new();
    assert!(service_mgr.start_service("com.stride.TestService").is_ok());
    assert!(service_mgr.stop_service("com.stride.TestService").is_ok());

    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16_666_667);
    telemetry.record_frame(16_000_000);
    assert!(telemetry.average_fps() > 0.0);
    assert!(!telemetry.is_anr_flagged());
}
