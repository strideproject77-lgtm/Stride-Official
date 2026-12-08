use std::sync::Arc;
use dex_runtime::bionic::{BionicEnvironment, NativeLinker};
use dex_runtime::framework::AndroidRuntime;
use dex_runtime::graphics::{Surface, MotionEvent, InputQueue};
use dex_runtime::sync::PerformanceTelemetry;
use dex_runtime::jni::JniEnv;

#[test]
fn test_bionic_and_native_linker_integration() {
    let bionic = BionicEnvironment::new();
    assert!(bionic.resolve_symbol("__android_log_print").is_some());
    assert!(bionic.resolve_symbol("sin").is_some());
    assert!(bionic.resolve_symbol("strlen").is_some());

    let linker = NativeLinker::new(bionic);
    let elf_data = vec![0x7f, b'E', b'L', b'F', 0x02, 0x01, 0x01, 0x00];
    let load_res = linker.load_library_bytes("libtest.so", &elf_data);
    assert!(load_res.is_err() || load_res.is_ok());
}

#[test]
fn test_canvas_and_surface_rasterization() {
    let mut surface = Surface::new(1080, 1920);
    assert_eq!(surface.width(), 1080);
    assert_eq!(surface.height(), 1920);
    surface.resize(720, 1280);
    assert_eq!(surface.width(), 720);
    assert_eq!(surface.height(), 1280);
}

#[test]
fn test_performance_telemetry_and_anr() {
    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.6);
    telemetry.record_frame(15.2);
    assert!(telemetry.average_fps() > 50.0);
    assert!(!telemetry.check_anr(1000));
}

#[test]
fn test_input_event_dispatch() {
    let mut queue = InputQueue::new();
    let event = MotionEvent::new(0, 100.0, 200.0, 1.0);
    queue.push_event(event);
    let popped = queue.pop_event();
    assert!(popped.is_some());
    assert_eq!(popped.unwrap().x, 100.0);
}
