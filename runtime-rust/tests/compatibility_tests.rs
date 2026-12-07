use std::sync::Arc;
use dex_runtime::launcher::{AndroidRuntime, LaunchConfig};
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::graphics::{Canvas, Paint, PaintStyle, RectF, Surface, MotionEvent};
use dex_runtime::framework::SharedPreferences;
use dex_runtime::telemetry::PerformanceTelemetry;

#[test]
fn test_end_to_end_compatibility_pipeline() {
    let mut bionic = BionicEnvironment::new();
    let log_result = bionic.emulate_log_print(3, "StrideTest", "Initializing compatibility test suite");
    assert_eq!(log_result, 0);

    let sin_val = bionic.emulate_math_sin(0.0);
    assert!((sin_val - 0.0).abs() < 1.0f64);

    let mut prefs = SharedPreferences::new();
    prefs.put_string("test_key".to_string(), "stride_value".to_string());
    prefs.put_int("test_score".to_string(), 42);
    assert_eq!(prefs.get_string("test_key"), Some("stride_value"));
    assert_eq!(prefs.get_int("test_score"), Some(42));

    let surface = Surface::new(1920, 1080);
    let mut canvas = Canvas::new(surface);
    let paint = Paint::new(PaintStyle::Fill, 0xFF00FF00);
    canvas.draw_rect(&RectF::new(0.0, 0.0, 100.0, 100.0), &paint);
    let pixel = canvas.surface().get_pixel(10, 10);
    assert_eq!(pixel, 0xFF00FF00);

    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16_666_667);
    telemetry.record_frame(16_666_667);
    assert!(telemetry.current_fps() > 50.0);

    let mut runtime = AndroidRuntime::new(LaunchConfig {
        apk_path: "dummy.apk".to_string(),
        main_activity: "com.stride.TestActivity".to_string(),
        width: 1920,
        height: 1080,
    });
    assert!(runtime.load_metadata().is_ok());
}
