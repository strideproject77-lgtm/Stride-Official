pub use dex_inspector;
pub use dex_runtime::*;

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};

#[repr(C)]
pub struct StrideRuntimeHandle {
    runtime: AndroidRuntime,
}

#[no_mangle]
pub extern "C" fn stride_runtime_create() -> *mut StrideRuntimeHandle {
    let runtime = AndroidRuntime::new();
    Box::into_raw(Box::new(StrideRuntimeHandle { runtime }))
}

#[no_mangle]
pub extern "C" fn stride_runtime_destroy(handle: *mut StrideRuntimeHandle) {
    if !handle.is_null() {
        unsafe {
            let _ = Box::from_raw(handle);
        }
    }
}

#[no_mangle]
pub extern "C" fn stride_runtime_load_dex(
    handle: *mut StrideRuntimeHandle,
    dex_bytes: *const u8,
    dex_len: usize,
) -> c_int {
    if handle.is_null() || dex_bytes.is_null() {
        return -1;
    }
    let runtime = unsafe { &mut (*handle).runtime };
    let bytes = unsafe { std::slice::from_raw_parts(dex_bytes, dex_len) };
    match runtime.load_dex_bytes(bytes) {
        Ok(_) => 0,
        Err(_) => -2,
    }
}

#[no_mangle]
pub extern "C" fn stride_runtime_launch_apk(
    handle: *mut StrideRuntimeHandle,
    apk_path_ptr: *const c_char,
) -> c_int {
    if handle.is_null() || apk_path_ptr.is_null() {
        return -1;
    }
    let runtime = unsafe { &mut (*handle).runtime };
    let c_str = unsafe { CStr::from_ptr(apk_path_ptr) };
    let path_str = match c_str.to_str() {
        Ok(s) => s,
        Err(_) => return -3,
    };
    match runtime.launch_apk(path_str) {
        Ok(report) => {
            if report.success {
                0
            } else {
                1
            }
        }
        Err(_) => -2,
    }
}

#[no_mangle]
pub extern "C" fn stride_runtime_dispatch_touch(
    handle: *mut StrideRuntimeHandle,
    action: c_int,
    x: f32,
    y: f32,
) -> c_int {
    if handle.is_null() {
        return -1;
    }
    let runtime = unsafe { &mut (*handle).runtime };
    let motion_action = match action {
        0 => MotionAction::Down,
        1 => MotionAction::Up,
        2 => MotionAction::Move,
        _ => MotionAction::Cancel,
    };
    let event = MotionEvent {
        action: motion_action,
        pointer_id: 0,
        x,
        y,
        pressure: 1.0,
    };
    runtime.dispatch_touch(event);
    0
}

#[no_mangle]
pub extern "C" fn stride_runtime_gl_viewport(
    handle: *mut StrideRuntimeHandle,
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
) -> c_int {
    if handle.is_null() {
        return -1;
    }
    let runtime = unsafe { &mut (*handle).runtime };
    runtime.gl_engine.viewport(x, y, width, height);
    0
}

#[no_mangle]
pub extern "C" fn stride_runtime_gl_clear(
    handle: *mut StrideRuntimeHandle,
    red: f32,
    green: f32,
    blue: f32,
    alpha: f32,
) -> c_int {
    if handle.is_null() {
        return -1;
    }
    let runtime = unsafe { &mut (*handle).runtime };
    runtime.gl_engine.clear_color(red, green, blue, alpha);
    runtime.gl_engine.clear(0x4000);
    0
}

#[no_mangle]
pub extern "C" fn stride_runtime_gl_swap_buffers(
    handle: *mut StrideRuntimeHandle,
) -> c_int {
    if handle.is_null() {
        return -1;
    }
    let runtime = unsafe { &mut (*handle).runtime };
    runtime.gl_engine.swap_buffers();
    0
}

#[no_mangle]
pub extern "C" fn stride_runtime_load_so(
    handle: *mut StrideRuntimeHandle,
    so_path_ptr: *const c_char,
) -> c_int {
    if handle.is_null() || so_path_ptr.is_null() {
        return -1;
    }
    let runtime = unsafe { &mut (*handle).runtime };
    let c_str = unsafe { CStr::from_ptr(so_path_ptr) };
    let path_str = match c_str.to_str() {
        Ok(s) => s,
        Err(_) => return -3,
    };
    match runtime.load_native_library(path_str) {
        Ok(_) => 0,
        Err(_) => -2,
    }
}

#[no_mangle]
pub extern "C" fn stride_runtime_record_frame(
    handle: *mut StrideRuntimeHandle,
    frame_time_nanos: u64,
) -> c_int {
    if handle.is_null() {
        return -1;
    }
    let runtime = unsafe { &mut (*handle).runtime };
    runtime.telemetry.record_frame(frame_time_nanos);
    0
}
