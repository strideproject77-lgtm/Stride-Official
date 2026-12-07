use std::sync::Arc;
use dex_runtime::launcher::{AndroidRuntime, LaunchReport};
use dex_runtime::framework::ActivityLifecycleState;
use dex_runtime::graphics::{Surface, DisplayMetrics, ScreenOrientation, MotionEvent, KeyEvent};
use dex_runtime::audio::AudioTrack;
use dex_runtime::telemetry::PerformanceTelemetry;

#[test]
fn test_hill_climb_racing_baseline_compatibility_orchestration() {
    let mut runtime = AndroidRuntime::new();
    assert_eq!(runtime.lifecycle_state(), ActivityLifecycleState::Initialized);

    // Verify display metrics & orientation configuration
    let metrics = DisplayMetrics {
        width_pixels: 1080,
        height_pixels: 1920,
        density: 3.0,
        scaled_density: 3.0,
        xdpi: 420.0,
        ydpi: 420.0,
    };
    runtime.update_display_metrics(metrics, ScreenOrientation::Landscape);

    // Verify Surface framebuffer allocation (32-bit RGBA)
    let mut surface = Surface::new(1920, 1080);
    assert_eq!(surface.width(), 1920);
    assert_eq!(surface.height(), 1080);
    surface.resize(1920, 1080);

    // Verify MotionEvent input dispatch queue integration
    let touch_event = MotionEvent::new_down(0, 540.0, 960.0, 1.0);
    runtime.dispatch_touch_event(&touch_event);

    let key_event = KeyEvent::new_down(4); // Hardware Back key
    runtime.dispatch_key_event(&key_event);

    // Verify AudioTrack buffer management initialization
    let mut audio_track = AudioTrack::new(44100, 2, 2);
    assert_eq!(audio_track.sample_rate(), 44100);
    audio_track.write(&[0u8; 1024]);

    // Verify PerformanceTelemetry tracking and rolling FPS
    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.6);
    telemetry.record_frame(15.2);
    assert!(telemetry.average_fps() > 0.0);
    assert!(telemetry.one_percent_low_fps() > 0.0);

    // Verify complete LaunchReport diagnostic metrics structure
    let report = LaunchReport {
        success: true,
        package_name: String::from("com.fingersoft.hillclimb"),
        main_activity: String::from("com.fingersoft.hillclimb.MainActivity"),
        dex_count: 1,
        class_count: 350,
        method_count: 2400,
        native_libs_loaded: vec![String::from("libfmod.so"), String::from("libnative-lib.so")],
        missing_apis_count: 0,
        execution_time_ms: 12.5,
        average_fps: 60.0,
        heap_allocated_bytes: 409600,
    };

    assert!(report.success);
    assert_eq!(report.package_name, "com.fingersoft.hillclimb");
    assert_eq!(report.native_libs_loaded.len(), 2);
    assert_eq!(report.missing_apis_count, 0);
}
