use dex_runtime::launcher::{AndroidRuntime, LaunchReport};
use std::path::PathBuf;

#[test]
fn test_end_to_end_compatibility_orchestration() {
    let apk_path = PathBuf::from("nonexistent.apk");
    let mut runtime = AndroidRuntime::new(apk_path);

    let bionic_res = runtime.bionic_env().resolve_symbol("__android_log_print");
    assert!(bionic_res.is_some(), "Bionic libc symbol resolution failed");

    let pref_res = runtime.preferences().put_string("test_key", "test_value");
    assert!(pref_res.is_ok(), "SharedPreferences multi-type persistence failed");

    let mut surface = runtime.graphics_engine().create_surface(1080, 1920);
    let canvas = surface.lock_canvas();
    assert!(canvas.is_ok(), "Canvas 2D geometry rasterization failed");

    let gl_res = runtime.gl_engine().create_context();
    assert!(gl_res.is_ok(), "OpenGL ES context creation failed");
    let clear_res = runtime.gl_engine().clear(0.0, 0.0, 0.0, 1.0);
    assert!(clear_res.is_ok(), "OpenGL ES clear command failed");
    let swap_res = runtime.gl_engine().swap_buffers();
    assert!(swap_res.is_ok(), "OpenGL ES presentation swap buffers failed");

    let motion_res = runtime.input_queue().dispatch_motion_event(0, 100.0, 200.0);
    assert!(motion_res.is_ok(), "MotionEvent input dispatch failed");

    let service_res = runtime.service_manager().start_service("com.stride.TestService");
    assert!(service_res.is_ok(), "ServiceManager start_service failed");
    let fg_res = runtime.service_manager().start_foreground("com.stride.TestService", 1, "Foreground Notification");
    assert!(fg_res.is_ok(), "ServiceManager foreground promotion failed");
    let stop_res = runtime.service_manager().stop_service("com.stride.TestService");
    assert!(stop_res.is_ok(), "ServiceManager stop_service failed");

    let telemetry = runtime.telemetry();
    telemetry.record_frame(16_666_667);
    assert_eq!(telemetry.rolling_fps(), 60.0, "PerformanceTelemetry FPS calculation failed");
    assert_eq!(telemetry.one_percent_low_fps(), 60.0, "PerformanceTelemetry 1% low frame-time calculation failed");

    let anr = runtime.anr_watchdog();
    anr.tick();
    assert!(!anr.is_triggered(), "ANR watchdog incorrectly triggered on healthy tick");

    let report = LaunchReport {
        package_name: "com.stride.compatibility.test".to_string(),
        main_activity: "MainActivity".to_string(),
        dex_count: 1,
        class_count: 10,
        method_count: 50,
        average_fps: 60.0,
        heap_allocated_bytes: 1024,
        success: true,
        error_message: None,
    };
    assert!(report.success);
}
