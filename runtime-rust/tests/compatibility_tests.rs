use dex_runtime::launcher::{AndroidRuntime, LaunchReport};
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::canvas::{Canvas, Paint, PaintStyle, RectF, Path};
use dex_runtime::graphics::MotionEvent;
use dex_runtime::service_manager::ServiceManager;
use dex_runtime::telemetry::PerformanceTelemetry;
use std::sync::Arc;

#[test]
fn test_end_to_end_compatibility_orchestration() {
    let mut bionic = BionicEnvironment::new();
    let log_result = bionic.call_symbol("__android_log_print", &[1, 0, 0]);
    assert!(log_result.is_ok());

    let sin_result = bionic.call_symbol("sin", &[4607182418800017408]);
    assert!(sin_result.is_ok());

    let mut rt = AndroidRuntime::new();
    let report = rt.get_launch_report();
    assert_eq!(report.lifecycle_state, "Initialized");

    let mut canvas = Canvas::new(1080, 1920);
    let mut paint = Paint::new();
    paint.set_style(PaintStyle::Fill);
    paint.set_color(0xFFFF0000);
    let rect = RectF::new(0.0, 0.0, 100.0, 100.0);
    canvas.draw_rect(&rect, &paint);
    let surface = canvas.get_surface();
    assert_eq!(surface.width(), 1080);
    assert_eq!(surface.height(), 1920);

    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.6);
    telemetry.record_frame(16.7);
    assert!(telemetry.get_fps() > 0.0);

    let mut service_mgr = ServiceManager::new();
    let service_res = service_mgr.start_service("com.example.TestService");
    assert!(service_res.is_ok());
    service_mgr.stop_service("com.example.TestService");
}
