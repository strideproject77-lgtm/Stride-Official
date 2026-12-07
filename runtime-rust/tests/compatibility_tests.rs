use std::sync::Arc;
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::canvas::{Canvas, Paint, PaintStyle, RectF};
use dex_runtime::framework::{SharedPreferences, ServiceManager};
use dex_runtime::graphics::{DisplayMetrics, MotionEvent, Surface, TouchAction};
use dex_runtime::gl::OpenGlEsEngine;
use dex_runtime::telemetry::PerformanceTelemetry;

#[test]
fn test_end_to_end_compatibility_orchestration() {
    // 1. Bionic symbol resolution
    let bionic = BionicEnvironment::new();
    assert!(bionic.resolve_symbol("__android_log_print").is_some());
    assert!(bionic.resolve_symbol("sin").is_some());

    // 2. SharedPreferences persistence
    let prefs = SharedPreferences::new();
    prefs.put_string("username", "stride_driver");
    prefs.put_int("score", 1337);
    assert_eq!(prefs.get_string("username"), Some("stride_driver".to_string()));
    assert_eq!(prefs.get_int("score"), Some(1337));

    // 3. Canvas 2D rasterization
    let mut surface = Surface::new(100, 100);
    let mut canvas = Canvas::new(&mut surface);
    let mut paint = Paint::new();
    paint.set_style(PaintStyle::Fill);
    paint.set_color(0xFFFFFFFF);
    canvas.draw_rect(&RectF::new(0.0, 0.0, 50.0, 50.0), &paint);
    let pixel = surface.get_pixel(10, 10);
    assert_eq!(pixel, 0xFFFFFFFF);

    // 4. OpenGL ES context & presentation
    let mut gles = OpenGlEsEngine::new();
    assert!(gles.create_context(100, 100).is_ok());
    gles.viewport(0, 0, 100, 100);
    gles.clear_color(0.1, 0.2, 0.3, 1.0);
    gles.clear();
    assert!(gles.swap_buffers(&mut surface).is_ok());

    // 5. MotionEvent input dispatch
    let event = MotionEvent::new(TouchAction::Down, 10.0, 20.0, 1.0);
    assert_eq!(event.action, TouchAction::Down);
    assert_eq!(event.x, 10.0);

    // 6. ServiceManager lifecycle
    let mut sm = ServiceManager::new();
    assert!(sm.start_service("com.fingersoft.hillclimb.PhysicsService").is_ok());
    assert!(sm.stop_service("com.fingersoft.hillclimb.PhysicsService").is_ok());

    // 7. PerformanceTelemetry FPS and ANR watchdog
    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.6);
    telemetry.record_frame(16.6);
    assert!(telemetry.current_fps() > 0.0);
}
