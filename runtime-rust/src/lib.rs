//! Stride Common Compatibility Engine - DEX Runtime Library FFI & Core Orchestration

pub mod types;
pub mod heap;
pub mod hierarchy;
pub mod sync;
pub mod exceptions;
pub mod jni;
pub mod framework;
pub mod interpreter;
pub mod loader;
pub mod launcher;
pub mod diagnostics;
pub mod gl;
pub mod canvas;
pub mod graphics;
pub mod bionic;

pub use types::*;
pub use heap::*;
pub use hierarchy::*;
pub use sync::*;
pub use exceptions::*;
pub use jni::*;
pub use framework::*;
pub use interpreter::*;
pub use loader::*;
pub use launcher::*;
pub use diagnostics::*;
pub use gl::*;
pub use canvas::*;
pub use graphics::*;
pub use bionic::*;

use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::sync::Mutex;

pub struct StrideRuntimeHandle {
    pub runtime: AndroidRuntime,
    pub diagnostics: RuntimeDiagnostics,
}

lazy_static::lazy_static! {
    static ref ACTIVE_RUNTIME: Mutex<Option<StrideRuntimeHandle>> = Mutex::new(None);
}

#[no_mangle]
pub extern "C" fn stride_runtime_create() -> *mut StrideRuntimeHandle {
    let runtime = AndroidRuntime::new();
    let diagnostics = RuntimeDiagnostics::new();
    let handle = Box::new(StrideRuntimeHandle { runtime, diagnostics });
    Box::into_raw(handle)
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
pub extern "C" fn stride_runtime_load_dex(handle: *mut StrideRuntimeHandle, data: *const u8, len: usize) -> i32 {
    if handle.is_null() || data.is_null() {
        return -1;
    }
    let slice = unsafe { std::slice::from_raw_parts(data, len) };
    let runtime = unsafe { &mut (*handle).runtime };
    match runtime.load_dex(slice) {
        Ok(_) => 0,
        Err(_) => -2,
    }
}

#[no_mangle]
pub extern "C" fn stride_runtime_launch_apk(handle: *mut StrideRuntimeHandle, manifest_xml: *const u8, manifest_len: usize) -> *const c_char {
    if handle.is_null() {
        return std::ptr::null();
    }
    let runtime = unsafe { &mut (*handle).runtime };
    let manifest_slice = if manifest_xml.is_null() || manifest_len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(manifest_xml, manifest_len) }
    };

    let report = runtime.launch(manifest_slice);
    let summary_str = format!(
        "APK Launch Report: status={}, activity={}, missing_apis={}, fps={:.1}, heap_bytes={}",
        if report.success { "SUCCESS" } else { "FAILED" },
        report.launched_activity,
        report.missing_apis_count,
        report.average_fps,
        report.heap_allocated_bytes
    );

    match CString::new(summary_str) {
        Ok(c_str) => c_str.into_raw(),
        Err(_) => std::ptr::null(),
    }
}

#[no_mangle]
pub extern "C" fn stride_runtime_dispatch_touch(handle: *mut StrideRuntimeHandle, action: i32, x: f32, y: f32) -> i32 {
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
pub extern "C" fn stride_runtime_gl_swap_buffers(handle: *mut StrideRuntimeHandle) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let runtime = unsafe { &mut (*handle).runtime };
    runtime.gl_engine.swap_buffers();
    0
}

#[no_mangle]
pub extern "C" fn stride_runtime_gl_viewport(handle: *mut StrideRuntimeHandle, x: i32, y: i32, width: i32, height: i32) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let runtime = unsafe { &mut (*handle).runtime };
    runtime.gl_engine.state.viewport = [x, y, width, height];
    0
}

#[no_mangle]
pub extern "C" fn stride_runtime_gl_clear(handle: *mut StrideRuntimeHandle, mask: u32) -> i32 {
    if handle.is_null() {
        return -1;
    }
    let runtime = unsafe { &mut (*handle).runtime };
    runtime.gl_engine.clear(mask);
    0
}

#[no_mangle]
pub extern "C" fn stride_runtime_load_so(handle: *mut StrideRuntimeHandle, path: *const c_char) -> i32 {
    if handle.is_null() || path.is_null() {
        return -1;
    }
    let c_str = unsafe { CStr::from_ptr(path) };
    let path_str = match c_str.to_str() {
        Ok(s) => s,
        Err(_) => return -2,
    };
    let runtime = unsafe { &mut (*handle).runtime };
    match runtime.load_native_library(path_str) {
        Ok(_) => 0,
        Err(_) => -3,
    }
}

#[no_mangle]
pub extern "C" fn stride_runtime_record_frame(handle: *mut StrideRuntimeHandle, frame_time_ms: f32) {
    if !handle.is_null() {
        let runtime = unsafe { &mut (*handle).runtime };
        runtime.record_frame(frame_time_ms);
    }
}
