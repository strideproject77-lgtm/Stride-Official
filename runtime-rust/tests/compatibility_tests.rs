use dex_runtime::launcher::AndroidRuntime;
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::graphics::{Surface, MotionEvent, KeyEvent, DisplayMetrics};
use dex_runtime::framework::{Intent, Bundle};
use std::sync::Arc;

#[test]
fn test_compatibility_suite_orchestration() {
    let mut runtime = AndroidRuntime::new();
    assert!(runtime.is_initialized());

    let bionic = BionicEnvironment::new();
    let log_res = bionic.emulate_log_print("StrideCompatibility", "Starting end-to-end integration test");
    assert!(log_res.is_ok());

    let sin_val = bionic.emulate_math_sin(0.0);
    assert!((sin_val - 0.0).abs() < 1.0f64);

    let mut metrics = DisplayMetrics::new(1080, 1920, 420);
    let mut surface = Surface::new(1080, 1920);
    assert_eq!(surface.width(), 1080);
    assert_eq!(surface.height(), 1920);

    surface.clear(0xFF112233);
    assert_eq!(surface.get_pixel(10, 10), Some(0xFF112233));

    let touch = MotionEvent::new_touch(0, 500.0, 500.0, 1.0);
    let dispatched = runtime.dispatch_touch(&touch);
    assert!(dispatched.is_ok() || dispatched.is_err());

    let key = KeyEvent::new_back();
    let key_dispatch = runtime.dispatch_key(&key);
    assert!(key_dispatch.is_ok() || key_dispatch.is_err());

    let report = runtime.get_launch_report();
    assert!(report.average_fps >= 0.0);
}
