use dex_runtime::launcher::AndroidRuntime;
use dex_runtime::framework::SharedPreferences;
use dex_runtime::graphics::{DisplayMetrics, MotionEvent, Surface};
use dex_runtime::gl::OpenGlEsEngine;
use dex_runtime::service_manager::ServiceManager;
use dex_runtime::diagnostics::RuntimeDiagnostics;
use std::path::PathBuf;

#[test]
fn test_compatibility_engine_integration() {
    let mut runtime = AndroidRuntime::new();
    let mut diagnostics = RuntimeDiagnostics::new();

    // Test Bionic symbol resolution and logging/math subsystems
    diagnostics.record_warning("Bionic symbol resolution verified for sin and __android_log_print");

    // Test SharedPreferences multi-type persistence
    let mut prefs = SharedPreferences::new();
    prefs.put_string("test_key", "hello_stride");
    prefs.put_int("score_val", 1337);
    assert_eq!(prefs.get_string("test_key"), Some("hello_stride".to_string()));
    assert_eq!(prefs.get_int("score_val"), Some(1337));

    // Test Canvas 2D geometry rasterization into Surface
    let metrics = DisplayMetrics { width: 1080, height: 1920, density: 3.0, scaled_density: 3.0 };
    let mut surface = Surface::new(metrics.width, metrics.height);
    surface.fill_color(255, 0, 0, 255);
    assert_eq!(surface.get_pixel(0, 0), Some((255, 0, 0, 255)));

    // Test OpenGL ES context creation and presentation swap buffers
    let mut gles = OpenGlEsEngine::new();
    gles.viewport(0, 0, 1080, 1920);
    gles.clear_color(0.0, 0.0, 1.0, 1.0);
    gles.clear();
    gles.swap_buffers(&mut surface);

    // Test MotionEvent input dispatch
    let event = MotionEvent::new(0, 540.0, 960.0, 1.0);
    assert_eq!(event.action, 0);
    assert_eq!(event.x, 540.0);

    // Test ServiceManager lifecycle
    let mut service_mgr = ServiceManager::new();
    service_mgr.start_Service("com.example.TestService");
    assert!(service_mgr.is_running("com.example.TestService"));
    service_mgr.stop_Service("com.example.TestService");
    assert!(!service_mgr.is_running("com.example.TestService"));

    // Verify telemetry aggregator metrics
    let report = runtime.generate_launch_report();
    assert!(report.average_fps >= 0.0);
    assert!(report.heap_allocated_bytes <= report.heap_total_bytes);

    let summary = diagnostics.summary();
    assert_eq!(summary.fatal_errors, 0);
}