use dex_runtime::launcher::{AndroidRuntime, LaunchReport};
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::graphics::{Surface, MotionEvent, KeyEvent, InputQueue};
use dex_runtime::gl::OpenGlEsEngine;
use dex_runtime::framework::{SharedPreferences, Bundle};
use std::path::PathBuf;

#[test]
fn test_end_to_end_compatibility_orchestration() {
    let mut bionic = BionicEnvironment::new();
    assert!(bionic.resolve_symbol("__android_log_print").is_some());
    assert!(bionic.resolve_symbol("sin").is_some());

    let prefs = SharedPreferences::new();
    prefs.put_string("username".to_string(), "stride_user".to_string());
    prefs.put_int("launch_count".to_string(), 42);
    assert_eq!(prefs.get_string("username"), Some("stride_user".to_string()));
    assert_eq!(prefs.get_int("launch_count"), Some(42));

    let mut surface = Surface::new(1080, 1920);
    assert_eq!(surface.width(), 1080);
    assert_eq!(surface.height(), 1920);

    let mut gl_engine = OpenGlEsEngine::new();
    gl_engine.viewport(0, 0, 1080, 1920);
    gl_engine.clear_color(0.1, 0.2, 0.3, 1.0);
    gl_engine.clear();
    let swapped = gl_engine.swap_buffers(&mut surface);
    assert!(swapped.is_ok());

    let mut input_queue = InputQueue::new();
    let motion = MotionEvent::new(0, 100.0, 200.0, 1.0);
    input_queue.push_motion(motion);
    assert!(input_queue.pop_motion().is_some());

    let key = KeyEvent::new(4, true);
    input_queue.push_key(key);
    assert!(input_queue.pop_key().is_some());

    let mut runtime = AndroidRuntime::new(PathBuf::from("/nonexistent"));
    let report = runtime.diagnostic_report();
    assert_eq!(report.missing_apis_count, 0);
}
