use std::sync::Arc;
use dex_runtime::framework::{AndroidRuntime, LaunchReport};
use dex_runtime::heap::ManagedHeap;
use dex_runtime::graphics::Surface;
use dex_runtime::telemetry::PerformanceTelemetry;

#[test]
fn test_end_to_end_compatibility_orchestration() {
    let mut surface = Surface::new(1080, 1920);
    assert_eq!(surface.width(), 1080);
    assert_eq!(surface.height(), 1920);

    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.6);
    telemetry.record_frame(16.8);
    assert!(telemetry.current_fps() > 50.0);
    assert!(telemetry.one_percent_low_fps() > 0.0);

    let heap = Arc::new(ManagedHeap::new(1024 * 1024));
    let mut runtime = AndroidRuntime::new(heap);
    let report = runtime.launch_apk("com.fingersoft.hillclimb");
    assert_eq!(report.package_name, "com.fingersoft.hillclimb");
    assert!(report.success);
}
