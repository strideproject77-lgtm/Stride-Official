use std::sync::Arc;
use dex_runtime::launcher::{AndroidRuntime, LaunchReport};
use dex_runtime::heap::ManagedHeap;
use dex_runtime::jni::JniEnv;
use dex_runtime::framework::{Context, Bundle, SharedPreferences};
use dex_runtime::graphics::{Surface, DisplayMetrics, ScreenOrientation, MotionEvent, KeyEvent, InputQueue};
use dex_runtime::audio::AudioTrack;
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::native_loader::NativeLinker;
use dex_runtime::gl::OpenGlEsEngine;
use dex_runtime::telemetry::PerformanceTelemetry;
use dex_runtime::activity_manager::ActivityManager;
use dex_runtime::service_manager::ServiceManager;
use dex_runtime::package::XapkBundle;

#[test]
fn test_compatibility_engine_milestone_orchestration() {
    let mut bionic = BionicEnvironment::new();
    assert!(bionic.resolve_symbol("sin").is_some());
    assert!(bionic.resolve_symbol("__android_log_print").is_some());

    let prefs = SharedPreferences::new();
    prefs.put_string("test_key".to_string(), "stride_value".to_string());
    assert_eq!(prefs.get_string("test_key").as_deref(), Some("stride_value"));

    let mut surface = Surface::new(720, 1280);
    assert_eq!(surface.width(), 720);
    assert_eq!(surface.height(), 1280);

    let mut gl_engine = OpenGlEsEngine::new(720, 1280);
    gl_engine.make_current();
    gl_engine.viewport(0, 0, 720, 1280);
    gl_engine.clear_color(0.1, 0.2, 0.3, 1.0);
    gl_engine.clear();
    gl_engine.swap_buffers(&mut surface);

    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.6);
    telemetry.record_frame(15.2);
    assert!(telemetry.average_fps() > 0.0);

    let activity_manager = ActivityManager::new();
    assert_eq!(activity_manager.backstack_depth(), 0);

    let service_manager = ServiceManager::new();
    assert!(service_manager.list_active_services().is_empty());
}
