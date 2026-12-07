use std::sync::Arc;
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::canvas::{Canvas, Paint, PaintStyle, RectF, Path};
use dex_runtime::framework::{AndroidRuntime, LaunchReport, SharedPreferences};
use dex_runtime::graphics::{DisplayMetrics, MotionEvent, Surface};
use dex_runtime::opengl::{OpenGlEsEngine, GlesState};
use dex_runtime::service_manager::ServiceManager;
use dex_runtime::telemetry::PerformanceTelemetry;

#[test]
fn test_end_to_end_compatibility_and_orchestration() {
    let mut bionic = BionicEnvironment::new();
    let log_res = bionic.call_symbol("__android_log_print", &[1, 0, 0]);
    assert!(log_res.is_ok());

    let sin_res = bionic.call_symbol("sin", &[0]);
    assert!(sin_res.is_ok());

    let prefs = SharedPreferences::new();
    prefs.put_string("username", "stride_user");
    prefs.put_int("session_count", 42);
    assert_eq!(prefs.get_string("username"), Some("stride_user".to_string()));
    assert_eq!(prefs.get_int("session_count"), Some(42));

    let mut surface = Surface::new(1080, 1920);
    let mut canvas = Canvas::new(&mut surface);
    canvas.translate(10.0, 20.0);
    canvas.scale(1.0, 1.0);
    canvas.save();
    canvas.restore();

    let mut paint = Paint::new();
    paint.set_style(PaintStyle::Fill);
    let rect = RectF::new(0.0, 0.0, 100.0, 100.0);
    canvas.draw_rect(&rect, &paint);

    let mut path = Path::new();
    path.move_to(0.0, 0.0);
    path.line_to(50.0, 50.0);
    canvas.draw_path(&path, &paint);

    let mut gl_engine = OpenGlEsEngine::new(1080, 1920);
    assert!(gl_engine.initialize_context().is_ok());
    gl_engine.viewport(0, 0, 1080, 1920);
    gl_engine.clear_color(0.1, 0.2, 0.3, 1.0);
    gl_engine.clear(1);
    assert!(gl_engine.draw_arrays(0, 4).is_ok());
    assert!(gl_engine.swap_buffers().is_ok());

    let motion_event = MotionEvent::new(0, 100.0, 200.0, 1.0);
    assert_eq!(motion_event.action, 0);

    let service_mgr = ServiceManager::new();
    assert!(service_mgr.start_service("com.stride.AudioService").is_ok());
    assert!(service_mgr.start_foreground("com.stride.AudioService", 1001).is_ok());
    assert!(service_mgr.stop_service("com.stride.AudioService").is_ok());

    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.6);
    telemetry.record_frame(16.7);
    assert!(telemetry.current_fps() > 50.0);
    assert!(telemetry.one_percent_low_fps() > 0.0);

    let mut anr_watchdog = dex_runtime::telemetry::AnrWatchdog::new(5);
    anr_watchdog.ping();
    assert!(!anr_watchdog.is_anr_flagged());
}
