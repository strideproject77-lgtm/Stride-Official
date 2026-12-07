use dex_runtime::launcher::AndroidRuntime;
use dex_runtime::framework::SharedPreferences;
use dex_runtime::graphics::{Surface, MotionEvent};
use dex_runtime::sync::PerformanceTelemetry;
use std::path::PathBuf;

#[test]
fn test_stride_compatibility_pipeline() {
    let mut runtime = AndroidRuntime::new();
    assert!(runtime.get_metrics().methods_executed == 0);

    let prefs = SharedPreferences::new();
    prefs.put_int("launch_count", 1);
    assert_eq!(prefs.get_int("launch_count"), Some(1));

    let mut surface = Surface::new(1080, 1920);
    assert_eq!(surface.width(), 1080);
    assert_eq!(surface.height(), 1920);

    let event = MotionEvent::new(0, 100.0, 200.0, 1.0);
    assert_eq!(event.action, 0);

    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16_666_666);
    assert!(telemetry.current_fps() > 0.0);
}
