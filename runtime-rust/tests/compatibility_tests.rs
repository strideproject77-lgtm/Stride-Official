// SPDX-License-Identifier: MIT

use std::fs::File;
use std::io::Write;
use tempfile::tempdir;

use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::canvas::{Canvas, Paint, PaintStyle, Path, RectF, ScreenOrientation};
use dex_runtime::exceptions::RuntimeStackTrace;
use dex_runtime::framework::{
    ActivityLifecycleState, AndroidRuntime, AssetManager, Bundle, Intent, PackageManager, Resources,
    ServiceManager, SharedPreferences,
};
use dex_runtime::gl::{EglContext, EglWindowSurface, OpenGlEsEngine};
use dex_runtime::graphics::{DisplayMetrics, InputQueue, KeyEvent, MotionEvent, Surface};
use dex_runtime::heap::ManagedHeap;
use dex_runtime::jni::JniEnv;
use dex_runtime::launcher::LaunchReport;
use dex_runtime::telemetry::{AnrWatchdog, PerformanceTelemetry};

#[test]
fn test_end_to_end_bionic_and_framework_compatibility() {
    let mut bionic = BionicEnvironment::new();
    let log_result = bionic.call_symbol("__android_log_print", &[1, 0, 0]);
    assert!(log_result.is_ok());

    let sin_result = bionic.call_symbol("sin", &[0]);
    assert!(sin_result.is_ok());

    let mut prefs = SharedPreferences::new();
    prefs.put_string("username", "stride_user");
    prefs.put_int("version_code", 1016);
    assert_eq!(prefs.get_string("username"), Some("stride_user".to_string()));
    assert_eq!(prefs.get_int("version_code"), Some(1016));

    let mut surface = Surface::new(1080, 1920);
    let mut canvas = Canvas::new(&mut surface);
    let mut paint = Paint::new();
    paint.set_color(0xFFFF0000);
    paint.set_style(PaintStyle::Fill);

    let rect = RectF::new(0.0, 0.0, 100.0, 100.0);
    canvas.draw_rect(&rect, &paint);
    assert_eq!(surface.get_pixel(50, 50), 0xFFFF0000);

    let mut gl_engine = OpenGlEsEngine::new(1080, 1920);
    gl_engine.viewport(0, 0, 1080, 1920);
    gl_engine.clear_color(0.1, 0.2, 0.3, 1.0);
    gl_engine.clear(0x00004000);
    let swap_res = gl_engine.swap_buffers(&mut surface);
    assert!(swap_res.is_ok());

    let mut input_queue = InputQueue::new();
    let motion = MotionEvent::new(0, 100.0, 200.0, 1.0);
    input_queue.push_motion(motion);
    assert_eq!(input_queue.poll_motion().map(|m| m.x), Some(100.0));

    let mut service_mgr = ServiceManager::new();
    let start_res = service_mgr.start_service("com.fingersoft.hillclimb.PhysicsService");
    assert!(start_res.is_ok());
    let fg_res = service_mgr.start_foreground("com.fingersoft.hillclimb.PhysicsService", 1001);
    assert!(fg_res.is_ok());
    let stop_res = service_mgr.stop_service("com.fingersoft.hillclimb.PhysicsService");
    assert!(stop_res.is_ok());

    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.6);
    telemetry.record_frame(15.0);
    assert!(telemetry.get_fps() > 0.0);
    assert!(telemetry.one_percent_low_fps() > 0.0);

    let mut anr = AnrWatchdog::new(5);
    anr.tick(1);
    assert!(!anr.has_timed_out());
}
