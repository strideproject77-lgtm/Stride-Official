use std::sync::Arc;
use dex_runtime::bionic::BionicEnvironment;
use dex_runtime::framework::{SharedPreferences, ServiceManager, Intent};
use dex_runtime::graphics::{Surface, MotionEvent, InputQueue, ScreenOrientation};
use dex_runtime::gl::{OpenGlEsEngine, GlesState};
use dex_runtime::telemetry::{PerformanceTelemetry, AnrWatchdog};

#[test]
fn test_bionic_and_shared_preferences()
{
    let bionic = BionicEnvironment::new();
    let log_result = bionic.call_log_print(3, "StrideTest", "Initializing compatibility checks");
    assert!(log_result.is_ok());

    let sin_val = bionic.call_libm_sin(0.0);
    assert!((sin_val - 0.0).abs() < 1e-5);

    let prefs = SharedPreferences::new();
    prefs.put_string("username", "stride_driver");
    prefs.put_int("high_score", 99999);
    
    assert_eq!(prefs.get_string("username"), Some("stride_driver".to_string()));
    assert_eq!(prefs.get_int("high_score"), Some(99999));
}

#[test]
fn test_opengl_and_graphics_pipeline()
{
    let mut surface = Surface::new(1080, 1920);
    assert_eq!(surface.width(), 1080);
    assert_eq!(surface.height(), 1920);

    let mut gles = OpenGlEsEngine::new();
    assert!(gles.create_context().is_ok());
    
    gles.viewport(0, 0, 1080, 1920);
    gles.clear_color(0.1, 0.2, 0.3, 1.0);
    assert!(gles.clear_buffer().is_ok());
    
    let swap_result = gles.swap_buffers(&mut surface);
    assert!(swap_result.is_ok());

    surface.resize(1920, 1080, ScreenOrientation::Landscape);
    assert_eq!(surface.width(), 1920);
    assert_eq!(surface.height(), 1080);
}

#[test]
fn test_input_and_service_lifecycle()
{
    let input_queue = InputQueue::new();
    let motion_event = MotionEvent::new_touch(0, 500.0, 500.0, 1.0);
    input_queue.push_motion(motion_event);
    
    let dispatched = input_queue.poll_motion();
    assert!(dispatched.is_some());
    assert_eq!(dispatched.unwrap().x(), 500.0);

    let service_mgr = ServiceManager::new();
    let intent = Intent::new("com.stride.test.BACKGROUND_SERVICE");
    let service_id = service_mgr.start_service(intent);
    
    assert!(service_mgr.is_running(service_id));
    assert!(service_mgr.start_foreground(service_id, 1001, "Active Session").is_ok());
    
    service_mgr.stop_service(service_id);
    assert!(!service_mgr.is_running(service_id));
}

#[test]
fn test_performance_telemetry_and_anr()
{
    let mut telemetry = PerformanceTelemetry::new();
    telemetry.record_frame(16.6);
    telemetry.record_frame(15.2);
    telemetry.record_frame(17.1);
    
    assert!(telemetry.current_fps() > 50.0);
    assert!(telemetry.one_percent_low_fps() > 40.0);

    let mut watchdog = AnrWatchdog::new(5000);
    watchdog.ping("main_loop");
    assert!(!watchdog.is_anr_triggered());
}
