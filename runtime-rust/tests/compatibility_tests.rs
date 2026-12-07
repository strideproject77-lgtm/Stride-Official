use std::sync::Arc;
use dex_runtime::launcher::{AndroidRuntime, LaunchConfig};
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::gl::OpenGlEsEngine;
use dex_runtime::framework::{ActivityLifecycleState, Intent};

#[test]
fn test_phase52_compatibility_suite_orchestration() {
    let mut runtime = AndroidRuntime::new();
    assert_eq!(runtime.lifecycle_state(), ActivityLifecycleState::Initial);

    let mut bionic = BionicEnvironment::new();
    let log_result = bionic.call_log_print(3, "StrideCompat", "Phase 52 initialization check");
    assert!(log_result.is_ok());

    let mut gl_engine = OpenGlEsEngine::new(720, 1280);
    gl_engine.viewport(0, 0, 720, 1280);
    gl_engine.clear_color(0.1, 0.1, 0.1, 1.0);
    let clear_res = gl_engine.clear(0x00004000); // GL_COLOR_BUFFER_BIT
    assert!(clear_res.is_ok());

    let swap_res = gl_engine.swap_buffers();
    assert!(swap_res.is_ok());

    let intent = Intent::new("android.intent.action.MAIN");
    let dispatch_res = runtime.dispatch_intent(&intent);
    assert!(dispatch_res.is_ok());

    let telemetry = runtime.telemetry();
    assert!(telemetry.rolling_fps() >= 0.0);
    assert_eq!(runtime.missing_apis_count(), 0);
}
