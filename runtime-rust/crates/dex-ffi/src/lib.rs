//! C ABI for passing DEX inventory summaries and ART runtime execution to Swift.

use std::ffi::CStr;
use std::os::raw::c_char;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::slice;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use stride_dex_runtime::{
    AndroidRuntime, LaunchReport, LaunchStatus, ActivityLifecycleState,
    MotionEvent, PointerCoords, ACTION_DOWN, ACTION_UP, ACTION_MOVE, ACTION_CANCEL,
    GL_COLOR_BUFFER_BIT, ExecutionMode, RuntimeCapabilities, NativeExecutionBackend,
    classify_app_profile,
};

/// Summary returned after a successful DEX metadata scan.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StrideDexSummary {
    pub class_count: u32,
    pub method_count: u32,
}

/// Execution report returned from the ART runtime launch pipeline.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct StrideLaunchReport {
    /// 0: running, 1: finished normally, 2: uncaught exception, 3: activity not found, 4: manifest error
    pub status_code: i32,
    pub total_classes_loaded: u32,
    pub instructions_executed: u32,
    /// 0: not started, 1: created, 2: started, 3: resumed, 4: paused, 5: stopped, 6: destroyed
    pub lifecycle_state: i32,
    pub missing_apis_count: u32,
    pub average_fps: f32,
    pub heap_allocated_bytes: u32,
}


#[repr(C)]
#[derive(Clone, Copy)]
pub struct StrideAppProfile {
    pub native_weight: u8,
    pub needs_native: u8,
    pub has_arm64: u8,
    pub arm64_native_bytes: u64,
    pub engines: [u8; 96],
}

impl Default for StrideAppProfile {
    fn default() -> Self {
        Self { native_weight: 0, needs_native: 0, has_arm64: 0, arm64_native_bytes: 0, engines: [0; 96] }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct StrideModeStatus {
    pub requested: u8,
    pub effective: u8,
    pub native_backend: u8,
    pub jit_available: u8,
    pub fell_back: u8,
    pub reason: [u8; 160],
}

impl Default for StrideModeStatus {
    fn default() -> Self {
        Self { requested: 0, effective: 0, native_backend: 0, jit_available: 0, fell_back: 0, reason: [0; 160] }
    }
}

#[derive(Clone, Copy)]
struct RuntimeModeState {
    requested: ExecutionMode,
    jit_available: bool,
    allow_jitless_fallback: bool,
}

fn runtime_modes() -> &'static Mutex<HashMap<usize, RuntimeModeState>> {
    static MODES: OnceLock<Mutex<HashMap<usize, RuntimeModeState>>> = OnceLock::new();
    MODES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn write_c_string(destination: &mut [u8], value: &str) {
    let count = value.as_bytes().len().min(destination.len().saturating_sub(1));
    destination[..count].copy_from_slice(&value.as_bytes()[..count]);
    if !destination.is_empty() { destination[count] = 0; }
}

/// Classifies an APK listing encoded as UTF-8 "path<TAB>size" lines.
#[no_mangle]
pub unsafe extern "C" fn stride_app_profile_classify(
    listing: *const u8, length: usize, out: *mut StrideAppProfile,
) -> i32 {
    if listing.is_null() || out.is_null() || length > isize::MAX as usize { return 1; }
    let bytes = unsafe { slice::from_raw_parts(listing, length) };
    let Ok(text) = std::str::from_utf8(bytes) else { return 2; };
    let profile = classify_app_profile(&text.lines().filter_map(|line| {
        let (path, size) = line.split_once('\t')?;
        Some((path.to_owned(), size.trim().parse::<u64>().ok()?))
    }).collect::<Vec<_>>());
    let mut result = StrideAppProfile::default();
    result.native_weight = match profile.weight {
        stride_dex_runtime::NativeWeight::Light => 0,
        stride_dex_runtime::NativeWeight::Medium => 1,
        stride_dex_runtime::NativeWeight::Heavy => 2,
    };
    result.needs_native = u8::from(profile.needs_native);
    result.has_arm64 = u8::from(profile.has_arm64);
    result.arm64_native_bytes = profile.arm64_native_bytes;
    write_c_string(&mut result.engines, &profile.engines.join(","));
    unsafe { out.write(result); }
    0
}

#[no_mangle]
pub unsafe extern "C" fn stride_runtime_set_jit_available(runtime: *mut AndroidRuntime, available: u8) -> i32 {
    if runtime.is_null() { return 1; }
    let Ok(mut modes) = runtime_modes().lock() else { return 2; };
    let state = modes.entry(runtime as usize).or_insert(RuntimeModeState {
        requested: ExecutionMode::JitLess, jit_available: false, allow_jitless_fallback: false,
    });
    state.jit_available = available != 0;
    0
}

#[no_mangle]
pub unsafe extern "C" fn stride_runtime_set_mode(
    runtime: *mut AndroidRuntime, mode: u8, allow_jitless_fallback: u8,
) -> i32 {
    if runtime.is_null() { return 1; }
    let Some(requested) = ExecutionMode::from_u8(mode) else { return 2; };
    let Ok(mut modes) = runtime_modes().lock() else { return 3; };
    let state = modes.entry(runtime as usize).or_insert(RuntimeModeState {
        requested: ExecutionMode::JitLess, jit_available: false, allow_jitless_fallback: false,
    });
    state.requested = requested;
    state.allow_jitless_fallback = allow_jitless_fallback != 0;
    let plan = requested.resolve_allowing_fallback(
        RuntimeCapabilities { jit_available: state.jit_available },
        state.allow_jitless_fallback,
    );
    if plan.effective.is_some() { 0 } else { -1 }
}

#[no_mangle]
pub unsafe extern "C" fn stride_runtime_mode_status(
    runtime: *const AndroidRuntime, out: *mut StrideModeStatus,
) -> i32 {
    if runtime.is_null() || out.is_null() { return 1; }
    let Ok(modes) = runtime_modes().lock() else { return 2; };
    let state = modes.get(&(runtime as usize)).copied().unwrap_or(RuntimeModeState {
        requested: ExecutionMode::JitLess, jit_available: false, allow_jitless_fallback: false,
    });
    let plan = state.requested.resolve_allowing_fallback(
        RuntimeCapabilities { jit_available: state.jit_available },
        state.allow_jitless_fallback,
    );
    let mut result = StrideModeStatus::default();
    result.requested = state.requested.as_u8();
    result.effective = plan.effective.map(ExecutionMode::as_u8).unwrap_or(u8::MAX);
    result.native_backend = match plan.native {
        NativeExecutionBackend::Interpreter => 0,
        NativeExecutionBackend::BlockJit => 1,
        NativeExecutionBackend::Unavailable { .. } => 2,
    };
    result.jit_available = u8::from(state.jit_available);
    result.fell_back = u8::from(plan.fell_back);
    if let Some(reason) = plan.blocker { write_c_string(&mut result.reason, &reason.to_string()); }
    unsafe { out.write(result); }
    0
}

// --- JIT capability ladder (Phase 1 Part A) ---------------------------------
//
// The platform host (Swift `JitAvailabilityProbe`) performs the real device
// probe — mmap(MAP_JIT), W^X toggle, stub execution and the attribution
// signals — and reports the outcome here. The Rust core owns the vocabulary
// and the resolution logic (`stride_dex_runtime::jit_capability`) so the
// session-log line and the wire codes have exactly one source of truth.

/// Last reported capability, encoded as `jit_capability::JitState::to_parts`.
#[repr(C)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct StrideJitCapability {
    /// 0 unknown, 1 available, 2 unavailable
    pub state: u8,
    /// 0 none, 1 debugger_attached, 2 entitlement_install, 3 jailbreak, 4 map_jit
    pub method: u8,
    /// 0 none, 1 not_arm64_host, 2 no_executable_memory, 3 wx_toggle_failed,
    /// 4 icache_flush_failed, 5 execution_test_failed,
    /// 6 execution_test_wrong_result, 7 disabled_by_mode
    pub reason: u8,
    /// errno for `no_executable_memory`, otherwise 0
    pub errno_value: i32,
}

fn reported_capability() -> &'static Mutex<(StrideJitCapability, String)> {
    static CAPABILITY: OnceLock<Mutex<(StrideJitCapability, String)>> = OnceLock::new();
    CAPABILITY.get_or_init(|| Mutex::new((StrideJitCapability::default(), String::new())))
}

/// Records the platform probe result. `available`: 0 = not available,
/// 1 = available, anything else leaves the state unknown. `method`/`reason`
/// are the stable u8 codes documented in `StrideJitCapability`. Returns
/// 0 when accepted, 2 when a code is invalid.
#[no_mangle]
pub unsafe extern "C" fn stride_jit_capability_report(
    available: u8,
    method: u8,
    reason: u8,
    errno_value: i32,
    detail: *const c_char,
) -> i32 {
    let state = match available {
        1 => stride_dex_runtime::jit_capability::JitMethod::from_u8(method)
            .map(stride_dex_runtime::jit_capability::JitState::Available),
        0 => stride_dex_runtime::jit_capability::JitUnavailableReason::from_u8(reason, errno_value)
            .map(stride_dex_runtime::jit_capability::JitState::Unavailable),
        _ => Some(stride_dex_runtime::jit_capability::JitState::Unknown),
    };
    let Some(state) = state else { return 2; };
    let detail_text = if detail.is_null() {
        String::new()
    } else {
        CStr::from_ptr(detail).to_string_lossy().into_owned()
    };
    let (state_code, method_code, reason_code, errno_code) = state.to_parts();
    let Ok(mut slot) = reported_capability().lock() else { return 3; };
    *slot = (
        StrideJitCapability {
            state: state_code,
            method: method_code,
            reason: reason_code,
            errno_value: errno_code,
        },
        detail_text,
    );
    0
}

/// Reads the last reported capability. 0 = written, 1 = null pointer.
#[no_mangle]
pub unsafe extern "C" fn stride_jit_capability_state(out: *mut StrideJitCapability) -> i32 {
    if out.is_null() { return 1; }
    let Ok(slot) = reported_capability().lock() else { return 3; };
    unsafe { out.write(slot.0) };
    0
}

/// Writes the canonical `[EVENT] JIT_CAPABILITY ...` session-log line for the
/// last report into `out` (NUL-terminated). Returns 0 = written, 1 = null
/// pointer or too-small buffer (needs 256 bytes to be safe).
#[no_mangle]
pub unsafe extern "C" fn stride_jit_capability_event_line(out: *mut u8, out_len: u32) -> i32 {
    if out.is_null() || out_len < 16 { return 1; }
    let Ok(slot) = reported_capability().lock() else { return 3; };
    let state = stride_dex_runtime::jit_capability::JitState::from_parts(
        slot.0.state, slot.0.method, slot.0.reason, slot.0.errno_value,
    )
    .unwrap_or(stride_dex_runtime::jit_capability::JitState::Unknown);
    let line = stride_dex_runtime::jit_capability::session_event_line(state, &slot.1);
    let destination = unsafe { slice::from_raw_parts_mut(out, out_len as usize) };
    write_c_string(destination, &line);
    0
}

// --- Block JIT engine ---------------------------------------------------------

unsafe fn write_line(out: *mut u8, out_len: u32, line: &str) -> i32 {
    if out.is_null() || out_len < 16 { return 1; }
    let destination = unsafe { slice::from_raw_parts_mut(out, out_len as usize) };
    write_c_string(destination, line);
    0
}

/// Allocates executable memory, proves it with a stub and enables translation for runtimes
/// created afterwards. Call only after the capability probe reported "available".
/// Returns 0 on success; the message buffer explains either outcome.
#[no_mangle]
pub unsafe extern "C" fn stride_jit_engine_enable(debugger_protocol: u8, out: *mut u8, out_len: u32) -> i32 {
    let result = stride_dex_runtime::jit_engine::enable(debugger_protocol != 0);
    let (status, line) = match result {
        Ok(()) => (0, "[EVENT] JIT_ENGINE status=enabled".to_string()),
        Err(reason) => (2, format!("[EVENT] JIT_ENGINE status=failed reason={reason}")),
    };
    unsafe { write_line(out, out_len, &line) };
    status
}

#[no_mangle]
pub extern "C" fn stride_jit_engine_disable() {
    stride_dex_runtime::jit_engine::disable();
}

/// Counters proving whether translated code really ran.
#[no_mangle]
pub unsafe extern "C" fn stride_jit_engine_stats_line(out: *mut u8, out_len: u32) -> i32 {
    unsafe { write_line(out, out_len, &stride_dex_runtime::jit_engine::stats_line()) }
}

/// Runs the same guest loop interpreted and translated and reports both times.
#[no_mangle]
pub unsafe extern "C" fn stride_jit_benchmark_line(out: *mut u8, out_len: u32) -> i32 {
    unsafe { write_line(out, out_len, &stride_dex_runtime::jit_engine::benchmark_line()) }
}

#[cfg(test)]
mod jit_capability_tests {
    use super::*;

    /// The full device round trip: report, read back, and reproduce the exact
    /// canonical session-log line from the Rust core (single source of truth).
    #[test]
    fn report_state_and_event_line_round_trip() {
        unsafe {
            let detail = c"debugserver attached";
            assert_eq!(stride_jit_capability_report(1, 1, 0, 0, detail.as_ptr()), 0);
            let mut state = StrideJitCapability::default();
            assert_eq!(stride_jit_capability_state(&mut state), 0);
            assert_eq!((state.state, state.method, state.reason, state.errno_value), (1, 1, 0, 0));

            let mut buffer = [0u8; 256];
            assert_eq!(stride_jit_capability_event_line(buffer.as_mut_ptr(), buffer.len() as u32), 0);
            let line = CStr::from_bytes_until_nul(&buffer).unwrap().to_string_lossy().into_owned();
            assert_eq!(line, "[EVENT] JIT_CAPABILITY status=available method=debugger_attached detail=debugserver attached");

            assert_eq!(stride_jit_capability_report(0, 0, 2, 13, c"".as_ptr()), 0);
            let mut buffer = [0u8; 256];
            assert_eq!(stride_jit_capability_event_line(buffer.as_mut_ptr(), buffer.len() as u32), 0);
            let line = CStr::from_bytes_until_nul(&buffer).unwrap().to_string_lossy().into_owned();
            assert_eq!(line, "[EVENT] JIT_CAPABILITY status=unavailable reason=no_executable_memory errno=13");
        }
    }

    /// Invalid wire codes are rejected instead of being coerced into a claim.
    #[test]
    fn report_rejects_unknown_method_and_reason_codes() {
        unsafe {
            assert_eq!(stride_jit_capability_report(1, 7, 0, 0, c"".as_ptr()), 2);
            assert_eq!(stride_jit_capability_report(0, 0, 9, 0, c"".as_ptr()), 2);
            assert_eq!(stride_jit_capability_report(1, 0, 0, 0, c"".as_ptr()), 2);
        }
    }
}


/// Inspect one DEX buffer and return the total class and encoded method counts.
#[no_mangle]
pub unsafe extern "C" fn stride_dex_inventory_counts(
    data: *const u8,
    len: usize,
    out: *mut StrideDexSummary,
) -> i32 {
    if data.is_null() || out.is_null() {
        return 1;
    }
    if len > isize::MAX as usize {
        return 2;
    }

    let result = catch_unwind(AssertUnwindSafe(|| {
        let bytes = unsafe { slice::from_raw_parts(data, len) };
        let inventory = stride_dex_inspector::classes::inspect_classes(bytes)
            .map_err(|_| 3i32)?;
        let class_count = u32::try_from(inventory.classes.len()).map_err(|_| 5i32)?;
        let method_count = inventory.classes.iter().try_fold(0u32, |total, class| {
            total.checked_add(u32::try_from(class.methods.len()).ok()?)
        }).ok_or(5i32)?;
        Ok::<_, i32>(StrideDexSummary { class_count, method_count })
    }));

    match result {
        Ok(Ok(summary)) => {
            unsafe { out.write(summary) };
            0
        }
        Ok(Err(code)) => {
            unsafe { out.write(StrideDexSummary::default()) };
            code
        }
        Err(_) => {
            unsafe { out.write(StrideDexSummary::default()) };
            4
        }
    }
}

/// Creates a new ART-compatible Android runtime instance.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_create(package_name: *const c_char) -> *mut AndroidRuntime {
    let pkg = if !package_name.is_null() {
        unsafe { CStr::from_ptr(package_name).to_str().unwrap_or("unknown") }
    } else {
        "unknown"
    };

    let runtime = Box::new(AndroidRuntime::new(pkg));
    let pointer = Box::into_raw(runtime);
    if let Ok(mut modes) = runtime_modes().lock() {
        modes.insert(pointer as usize, RuntimeModeState { requested: ExecutionMode::JitLess, jit_available: false, allow_jitless_fallback: false });
    }
    pointer
}

/// Configure the guest display surface and Android DisplayMetrics before launch.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_set_display_size(
    runtime: *mut AndroidRuntime,
    width: u32,
    height: u32,
) -> i32 {
    if runtime.is_null() { return -1; }
    match catch_unwind(AssertUnwindSafe(|| unsafe { (&mut *runtime).set_display_size(width, height) })) {
        Ok(Ok(())) => 0,
        Ok(Err(_)) => -2,
        Err(_) => -3,
    }
}

/// Configure package-private app data and restore SharedPreferences before launch.
/// Returns loaded preference file count, or a negative status on failure.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_set_storage_dir(
    runtime: *mut AndroidRuntime,
    path: *const c_char,
) -> i32 {
    if runtime.is_null() || path.is_null() { return -1; }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let path = unsafe { CStr::from_ptr(path) }.to_str().map_err(|_| -2i32)?;
        unsafe { &mut *runtime }.set_storage_dir(path).map_err(|_| -3i32)
    }));
    match result {
        Ok(Ok(loaded)) => i32::try_from(loaded).unwrap_or(-4),
        Ok(Err(code)) => code,
        Err(_) => -5,
    }
}

/// Copy resource file entries as packed (id, UTF-8 path) records.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_resource_file_count(runtime:*const AndroidRuntime)->usize{
 if runtime.is_null(){return 0;} unsafe{(&*runtime).resources.file_entries().len()}
}
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_resource_file_entry(runtime:*const AndroidRuntime,index:usize,out_id:*mut u32,out_path:*mut u8,capacity:usize)->usize{
 if runtime.is_null()||out_id.is_null(){return 0;}let entries=unsafe{(&*runtime).resources.file_entries()};
 let Some((id,path))=entries.get(index)else{return 0};let bytes=path.as_bytes();unsafe{out_id.write(*id)};
 if !out_path.is_null()&&capacity>0{let n=bytes.len().min(capacity-1);unsafe{std::ptr::copy_nonoverlapping(bytes.as_ptr(),out_path,n);out_path.add(n).write(0);}}
 bytes.len()+1
}
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_set_resource_image(runtime:*mut AndroidRuntime,id:u32,width:u32,height:u32,pixels:*const u32,count:usize)->i32{
 if runtime.is_null()||pixels.is_null()||count>16_777_216{return 1;}let data=unsafe{slice::from_raw_parts(pixels,count)};
 match catch_unwind(AssertUnwindSafe(||unsafe{(&mut *runtime).set_resource_image(id,width,height,data)})){Ok(Ok(()))=>0,Ok(Err(_))=>2,Err(_)=>3}
}

/// Loads Android resources.arsc into the runtime resource catalog.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_load_resource_table(runtime:*mut AndroidRuntime,data:*const u8,len:usize)->i32{
 if runtime.is_null()||data.is_null()||len==0||len>isize::MAX as usize{return 1;}
 let rt=unsafe{&mut *runtime};let bytes=unsafe{slice::from_raw_parts(data,len)};
 match catch_unwind(AssertUnwindSafe(||rt.load_resource_table(bytes))){Ok(Ok(()))=>0,Ok(Err(_))=>2,Err(_)=>3}
}

/// Loads a DEX binary into an active Android runtime instance.
/// Returns 0 on success, 1 on null pointer, 2 on invalid DEX.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_load_dex(
    runtime: *mut AndroidRuntime,
    data: *const u8,
    len: usize,
) -> i32 {
    if runtime.is_null() || data.is_null() || len == 0 {
        return 1;
    }

    let rt = unsafe { &mut *runtime };
    let bytes = unsafe { slice::from_raw_parts(data, len) };

    match rt.load_dex(bytes) {
        Ok(_) => 0,
        Err(_) => 2,
    }
}

/// Loads and links an ELF shared library (.so) into the active Android runtime.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_load_so(
    runtime: *mut AndroidRuntime,
    soname: *const c_char,
    data: *const u8,
    len: usize,
) -> i32 {
    if runtime.is_null() || data.is_null() || len == 0 || len > isize::MAX as usize {
        return 1;
    }
    let name = if !soname.is_null() {
        CStr::from_ptr(soname).to_str().unwrap_or("libnative.so")
    } else {
        "libnative.so"
    };

    let rt = unsafe { &mut *runtime };
    let bytes = unsafe { slice::from_raw_parts(data, len) };

    match catch_unwind(AssertUnwindSafe(|| rt.load_native_library(name, bytes))) {
        Ok(Ok(())) => 0,
        Ok(Err(_)) => 2,
        Err(_) => 3,
    }
}


/// Adds one package assets/ entry to the guest Android AssetManager.
/// The path is relative to assets/; data is copied into bounded runtime storage.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_add_asset(
    runtime: *mut AndroidRuntime,
    path: *const c_char,
    data: *const u8,
    len: usize,
) -> i32 {
    if runtime.is_null() || path.is_null() || (data.is_null() && len != 0)
        || len > 64 * 1024 * 1024 || len > isize::MAX as usize {
        return 1;
    }
    let path = match unsafe { CStr::from_ptr(path) }.to_str() {
        Ok(value) => value,
        Err(_) => return 2,
    };
    let bytes = if len == 0 { &[][..] } else { unsafe { slice::from_raw_parts(data, len) } };
    match catch_unwind(AssertUnwindSafe(|| unsafe { (&mut *runtime).add_package_asset(path, bytes) })) {
        Ok(Ok(())) => 0,
        Ok(Err(_)) => 3,
        Err(_) => 4,
    }
}

/// Finalizes the current native-library batch and records dependencies
/// that remain unresolved after all package splits have been loaded.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_finish_native_loading(runtime: *mut AndroidRuntime) -> u32 {
    if runtime.is_null() { return u32::MAX; }
    match catch_unwind(AssertUnwindSafe(|| unsafe { (&mut *runtime).finish_native_loading() })) {
        Ok(count) => count.min(u32::MAX as usize) as u32,
        Err(_) => u32::MAX - 1,
    }
}

/// Copies the Android package name from the binary manifest into a caller-owned UTF-8 buffer.
/// Returns the required buffer size including the null terminator, or 0 when parsing fails.
#[no_mangle]
pub unsafe extern "C" fn stride_manifest_package_name(
    manifest_data: *const u8,
    manifest_len: usize,
    out_name: *mut c_char,
    capacity: usize,
) -> usize {
    if manifest_data.is_null() || manifest_len == 0 || manifest_len > isize::MAX as usize {
        return 0;
    }
    let bytes = unsafe { slice::from_raw_parts(manifest_data, manifest_len) };
    let metadata = match stride_dex_runtime::parse_manifest(bytes) {
        Ok(metadata) => metadata,
        Err(_) => return 0,
    };
    let Some(package_name) = metadata.package_name else { return 0 };
    let name = package_name.as_bytes();
    let Some(required) = name.len().checked_add(1) else { return 0 };
    if out_name.is_null() || capacity < required {
        return required;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(name.as_ptr(), out_name.cast::<u8>(), name.len());
        *out_name.add(name.len()) = 0;
    }
    required
}

#[no_mangle]
pub unsafe extern "C" fn stride_manifest_screen_orientation(
    manifest_data: *const u8, manifest_len: usize, out_orientation: *mut i32,
) -> i32 {
    if manifest_data.is_null() || out_orientation.is_null() || manifest_len == 0
        || manifest_len > isize::MAX as usize { return 1; }
    let bytes = unsafe { slice::from_raw_parts(manifest_data, manifest_len) };
    match stride_dex_runtime::parse_manifest(bytes) {
        Ok(manifest) => { unsafe { out_orientation.write(manifest.screen_orientation.unwrap_or(-1)) }; 0 }
        Err(_) => 2,
    }
}

/// Launches the main Activity from AndroidManifest.xml and executes its lifecycle.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_launch_apk(
    runtime: *mut AndroidRuntime,
    manifest_data: *const u8,
    manifest_len: usize,
    step_budget: usize,
    out_report: *mut StrideLaunchReport,
) -> i32 {
    if runtime.is_null() || manifest_data.is_null() || manifest_len == 0 || out_report.is_null() {
        return 1;
    }

    let rt = unsafe { &mut *runtime };
    let manifest_bytes = unsafe { slice::from_raw_parts(manifest_data, manifest_len) };

    let report: LaunchReport = rt.launch_application(manifest_bytes, step_budget);

    let status_code = match report.status {
        // Lifecycle dispatch completed; this is not a claim that guest frames are running.
        LaunchStatus::LifecycleReady => 5,
        LaunchStatus::FinishedNormally => 1,
        LaunchStatus::UncaughtException { .. } => 2,
        LaunchStatus::ActivityNotFound(_) => 3,
        LaunchStatus::ManifestError(_) => 4,
    };

    let lifecycle_state = match report.lifecycle_state {
        ActivityLifecycleState::NotStarted => 0,
        ActivityLifecycleState::Created => 1,
        ActivityLifecycleState::Started => 2,
        ActivityLifecycleState::Resumed => 3,
        ActivityLifecycleState::Paused => 4,
        ActivityLifecycleState::Stopped => 5,
        ActivityLifecycleState::Destroyed => 6,
    };

    let missing_apis_count = rt.diagnostics.count_by_severity(stride_dex_runtime::DiagnosticSeverity::MissingApi) as u32;

    let summary = StrideLaunchReport {
        status_code,
        total_classes_loaded: report.total_classes_loaded as u32,
        instructions_executed: report.instructions_executed as u32,
        lifecycle_state,
        missing_apis_count,
        average_fps: rt.telemetry.current_fps(),
        heap_allocated_bytes: rt.heap.allocated_bytes() as u32,
    };

    unsafe { out_report.write(summary) };
    0
}

/// Dispatches a touch event to the active runtime input queue.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_dispatch_touch(
    runtime: *mut AndroidRuntime,
    action: i32,
    x: f32,
    y: f32,
) -> i32 {
    if runtime.is_null() {
        return 1;
    }

    let rt = unsafe { &*runtime };
    let motion_action = match action {
        0 => ACTION_DOWN,
        1 => ACTION_UP,
        2 => ACTION_MOVE,
        _ => ACTION_CANCEL,
    };

    let event = MotionEvent {
        action: motion_action,
        event_time_ms: 0,
        host_enqueued_at: std::time::Instant::now(),
        pointers: vec![PointerCoords {
            id: 0,
            x,
            y,
            pressure: 1.0,
        }],
    };

    rt.input_queue.enqueue_motion(event);
    // Record discrete input transitions; high-frequency MOVE events remain
    // in the input queue and are deliberately not emitted as individual logs.
    if motion_action != ACTION_MOVE {
        let action_name = match motion_action {
            ACTION_DOWN => "DOWN",
            ACTION_UP => "UP",
            ACTION_CANCEL => "CANCEL",
            _ => "OTHER",
        };
        rt.diagnostics.record(
            stride_dex_runtime::DiagnosticSeverity::Info,
            "Input",
            &format!("Touch {}", action_name),
            Some(&format!("x={:.1}, y={:.1}", x, y)),
        );
    }
    0
}

/// Replaces text in the currently focused guest EditText and refreshes its framebuffer.
/// Returns 0 on success, 1 for invalid arguments, 2 for guest errors,
/// 3 for a runtime panic, and 4 when no EditText has focus.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_set_focused_text(
    runtime: *mut AndroidRuntime,
    text: *const u8,
    length: usize,
) -> i32 {
    if runtime.is_null() || (text.is_null() && length != 0) || length > 1_048_576 {
        return 1;
    }
    let rt = unsafe { &mut *runtime };
    let bytes = if length == 0 { &[][..] } else { unsafe { std::slice::from_raw_parts(text, length) } };
    let Ok(value) = std::str::from_utf8(bytes) else { return 1 };
    let result = catch_unwind(AssertUnwindSafe(|| {
        let updated = rt.set_focused_edit_text(value)?;
        if updated { rt.render_active_activity_surface()?; }
        Ok::<bool, String>(updated)
    }));
    match result {
        Ok(Ok(true)) => 0,
        Ok(Ok(false)) => 4,
        Ok(Err(_)) => 2,
        Err(_) => 3,
    }
}

/// Delivers queued Android touch events to the active Activity callback.
/// Returns 0 on success, 1 for invalid arguments, 2 for a guest callback error,
/// and 3 if the runtime panics while processing the event batch.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_pump_guest_events(
    runtime: *mut AndroidRuntime,
    max_events: u32,
    step_budget: usize,
    out_delivered: *mut u32,
) -> i32 {
    if runtime.is_null() || out_delivered.is_null() {
        return 1;
    }
    let rt = unsafe { &mut *runtime };
    rt.last_touch_processing_ms = None;
    let result = catch_unwind(AssertUnwindSafe(|| {
        // The iOS display-link calls this once per frame. The runtime dispatches
        // queued input, advances app-owned custom View tick() callbacks, and redraws
        // only when input or a guest frame callback actually changed guest state.
        rt.pump_guest_events(max_events as usize,step_budget)
    }));
    match result {
        Ok(Ok(delivered)) => {
            unsafe { out_delivered.write(delivered.min(u32::MAX as usize) as u32) };
            0
        }
        Ok(Err(error)) => {
            rt.diagnostics.record(
                stride_dex_runtime::DiagnosticSeverity::RuntimeError,
                "Input",
                "GUEST_TOUCH_DISPATCH_FAILED",
                Some(&error),
            );
            unsafe { out_delivered.write(0) };
            2
        }
        Err(_) => {
            rt.diagnostics.record(
                stride_dex_runtime::DiagnosticSeverity::FatalCrash,
                "Input",
                "GUEST_EVENT_PUMP_PANIC",
                Some("Rust runtime panicked while pumping guest input events"),
            );
            unsafe { out_delivered.write(0) };
            3
        }
    }
}


/// Returns the latest touch event's measured queue-to-guest-render processing time in ms.
/// Returns a negative value when this pump has not processed a touch event.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_last_touch_processing_ms(runtime: *const AndroidRuntime) -> f32 {
    if runtime.is_null() { return -1.0; }
    unsafe { (&*runtime).last_touch_processing_ms.unwrap_or(-1.0) }
}

/// Records a completed frame time and returns the updated rolling FPS.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_record_frame(
    runtime: *mut AndroidRuntime,
    duration_ms: f32,
) -> f32 {
    if runtime.is_null() {
        return 0.0;
    }
    let rt = unsafe { &mut *runtime };
    rt.telemetry.record_frame(duration_ms);
    rt.telemetry.current_fps()
}

/// Swaps the active OpenGL ES / EGL buffer to the runtime surface.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_gl_swap_buffers(runtime: *mut AndroidRuntime) -> i32 {
    if runtime.is_null() {
        return 1;
    }
    let rt = unsafe { &mut *runtime };
    let status = rt.gl_engine.egl_swap_buffers(&mut rt.surface);
    if status == 0 {
        let now = std::time::Instant::now();
        if let Some(previous) = rt.last_guest_swap_at.replace(now) {
            let elapsed_ms = now.duration_since(previous).as_secs_f64() as f32 * 1_000.0;
            if elapsed_ms.is_finite() && elapsed_ms > 0.0 {
                rt.telemetry.record_frame(elapsed_ms);
            }
        }
        rt.guest_frame_count = rt.guest_frame_count.saturating_add(1);
    }
    status
}

/// Returns rolling FPS from successful guest presentations: OpenGL swaps or managed Canvas frames.
/// A negative value means fewer than two guest frames have been observed.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_guest_fps(runtime: *const AndroidRuntime) -> f32 {
    if runtime.is_null() { return -1.0; }
    let rt = unsafe { &*runtime };
    let total_frames = rt.guest_frame_count.saturating_add(rt.managed_frame_count);
    if total_frames < 2 { return -1.0; }
    let gl_recent = rt.last_guest_swap_at.is_some_and(|last| last.elapsed().as_secs_f64() <= 1.0);
    let canvas_recent = rt.last_managed_frame_at.is_some_and(|last| last.elapsed().as_secs_f64() <= 1.0);
    if !gl_recent && !canvas_recent { 0.0 } else { rt.telemetry.current_fps() }
}

/// Returns successful guest presentations across OpenGL and managed Canvas renderers.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_guest_frame_count(runtime: *const AndroidRuntime) -> u64 {
    if runtime.is_null() { return 0; }
    let rt = unsafe { &*runtime };
    // Native EGL swaps (eglSwapBuffers) also count, so the host copies each newly presented GL frame.
    rt.guest_frame_count
        .saturating_add(rt.managed_frame_count)
        .saturating_add(stride_dex_runtime::present::frame_generation())
}

/// Pulls up to `frames` interleaved stereo 44.1 kHz `i16` frames of guest audio (OpenSL ES output)
/// into `out`; the remainder is filled with silence. Returns the number of real frames written.
/// The first call tells the runtime a host audio device is consuming audio.
///
/// # Safety
/// `out` must be valid for writing `frames * 2` `i16` values.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_pull_audio(out: *mut i16, frames: u32) -> u32 {
    if out.is_null() || frames == 0 || frames > 1 << 20 { return 0; }
    let slice = unsafe { std::slice::from_raw_parts_mut(out, frames as usize * 2) };
    stride_dex_runtime::audio_out::pull(slice) as u32
}

/// Declares whether the host provides an accelerometer (CoreMotion). Call before launching the guest.
#[no_mangle]
pub extern "C" fn stride_runtime_set_sensor_support(supported: u8) {
    stride_dex_runtime::sensors::set_supported(supported != 0);
}

/// Feeds one accelerometer sample in Android axes/units (m/s^2; device at rest face-up: z = +9.81).
#[no_mangle]
pub extern "C" fn stride_runtime_set_accelerometer(x: f32, y: f32, z: f32, timestamp_ns: i64) {
    if x.is_finite() && y.is_finite() && z.is_finite() {
        stride_dex_runtime::sensors::set_accelerometer(x, y, z, timestamp_ns);
    }
}

/// Sets the OpenGL ES viewport.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_gl_viewport(
    runtime: *mut AndroidRuntime,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> i32 {
    if runtime.is_null() {
        return 1;
    }
    let rt = unsafe { &mut *runtime };
    rt.gl_engine.gl_viewport(x, y, width, height);
    0
}

/// Clears the OpenGL ES color buffer.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_gl_clear(
    runtime: *mut AndroidRuntime,
    r: f32,
    g: f32,
    b: f32,
    a: f32,
) -> i32 {
    if runtime.is_null() {
        return 1;
    }
    let rt = unsafe { &mut *runtime };
    rt.gl_engine.gl_clear_color(r, g, b, a);
    rt.gl_engine.gl_clear(GL_COLOR_BUFFER_BIT);
    0
}

/// Copies the guest Surface into caller-owned ARGB8888 pixels. Query with null pixels first.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_copy_framebuffer(runtime:*const AndroidRuntime,out_width:*mut u32,out_height:*mut u32,out_pixels:*mut u32,capacity_pixels:usize)->i32{
 if runtime.is_null()||out_width.is_null()||out_height.is_null(){return 1;}
 let surface=&unsafe{&*runtime}.surface;
 // Native GL frames (eglSwapBuffers) take precedence over the Java/Canvas surface once one exists.
 let (width,height)=stride_dex_runtime::present::host_frame_dimensions(surface.width,surface.height);
 let Some(required)=(width as usize).checked_mul(height as usize)else{return 2;};
 unsafe{out_width.write(width);out_height.write(height);}
 if out_pixels.is_null()||capacity_pixels<required{return 3;}
 let out=unsafe{std::slice::from_raw_parts_mut(out_pixels,capacity_pixels)};
 match stride_dex_runtime::present::copy_host_frame(surface.width,surface.height,&surface.pixels,out){Ok(_)=>0,Err(_)=>3}
}

/// Copies the current diagnostic report into a caller-owned UTF-8 buffer.
/// Returns the required byte count including the trailing NUL. If out is null
/// or capacity is too small, no bytes are written; call once for size, then again.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_diagnostics_export(
    runtime: *const AndroidRuntime,
    out: *mut c_char,
    capacity: usize,
) -> usize {
    if runtime.is_null() {
        return 0;
    }
    let report = unsafe { &*runtime }.diagnostics.export_text();
    let bytes = report.as_bytes();
    let required = bytes.len().saturating_add(1);
    if out.is_null() || capacity < required {
        return required;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.cast::<u8>(), bytes.len());
        out.add(bytes.len()).write(0);
    }
    required
}

/// Destroys an Android runtime instance and frees its resources.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_destroy(runtime: *mut AndroidRuntime) {
    if !runtime.is_null() {
        if let Ok(mut modes) = runtime_modes().lock() { modes.remove(&(runtime as usize)); }
        let mut runtime = unsafe { Box::from_raw(runtime) };
        if let Err(error) = runtime.dispatch_teardown_lifecycle() {
            runtime.diagnostics.record(
                stride_dex_runtime::DiagnosticSeverity::Warning,
                "Lifecycle",
                "TEARDOWN_ONPAUSE_FAILED",
                Some(&error),
            );
        }
        if let Err(error) = runtime.flush_shared_preferences() {
            runtime.diagnostics.record(
                stride_dex_runtime::DiagnosticSeverity::Warning,
                "Storage",
                "SHARED_PREFERENCES_FINAL_FLUSH_FAILED",
                Some(&error),
            );
        }
        drop(runtime);
    }
}

/// Steps one Unity game loop frame. Returns 0 on success, 1 if runtime is null, 2 if not running.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_unity_step_frame(
    runtime: *mut AndroidRuntime,
) -> i32 {
    if runtime.is_null() {
        return 1;
    }
    let rt = &mut *runtime;
    if rt.unity_bridge.step_frame(&mut rt.gl_engine, &mut rt.surface) {
        0
    } else {
        2
    }
}

/// Sends a Unity message (UnitySendMessage). Returns 0 on success, 1 if runtime is null.
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_unity_send_message(
    runtime: *mut AndroidRuntime,
    game_object: *const c_char,
    method_name: *const c_char,
    message: *const c_char,
) -> i32 {
    if runtime.is_null() || game_object.is_null() || method_name.is_null() || message.is_null() {
        return 1;
    }
    let rt = &mut *runtime;
    let go  = unsafe { CStr::from_ptr(game_object) }.to_string_lossy().into_owned();
    let mn  = unsafe { CStr::from_ptr(method_name) }.to_string_lossy().into_owned();
    let msg = unsafe { CStr::from_ptr(message) }.to_string_lossy().into_owned();
    rt.unity_bridge.send_message(&go, &mn, &msg);
    0
}

/// Resumes the Unity player (call after app foreground).
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_unity_resume(runtime: *mut AndroidRuntime) -> i32 {
    if runtime.is_null() { return 1; }
    (*runtime).unity_bridge.resume();
    0
}

/// Pauses the Unity player (call when app goes to background).
#[no_mangle]
pub unsafe extern "C" fn stride_runtime_unity_pause(runtime: *mut AndroidRuntime) -> i32 {
    if runtime.is_null() { return 1; }
    (*runtime).unity_bridge.pause();
    0
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_null_pointers() {
        let mut summary = StrideDexSummary::default();
        assert_eq!(unsafe {
            stride_dex_inventory_counts(std::ptr::null(), 0, &mut summary)
        }, 1);
        assert_eq!(unsafe {
            stride_dex_inventory_counts([0u8; 1].as_ptr(), 1, std::ptr::null_mut())
        }, 1);
    }

    #[test]
    fn reports_invalid_dex_without_exposing_rust_errors() {
        let bytes = [0u8; 8];
        let mut summary = StrideDexSummary { class_count: 99, method_count: 99 };
        let status = unsafe {
            stride_dex_inventory_counts(bytes.as_ptr(), bytes.len(), &mut summary)
        };
        assert_eq!(status, 3);
        assert_eq!(summary, StrideDexSummary::default());
    }

    #[test]
    fn exports_exact_dex_loader_failure_to_session_diagnostics() {
        unsafe {
            let rt = stride_runtime_create(b"com.stride.diagnostic.test\\0".as_ptr() as *const c_char);
            assert!(!rt.is_null());
            let invalid_dex = [0u8; 8];
            assert_eq!(stride_runtime_load_dex(rt, invalid_dex.as_ptr(), invalid_dex.len()), 2);

            let required = stride_runtime_diagnostics_export(rt, std::ptr::null_mut(), 0);
            assert!(required > 1);
            let mut buffer = vec![0i8; required];
            assert_eq!(
                stride_runtime_diagnostics_export(rt, buffer.as_mut_ptr(), buffer.len()),
                required
            );
            let report = CStr::from_ptr(buffer.as_ptr()).to_string_lossy();
            assert!(report.contains("DEX load failed"), "{report}");
            assert!(report.contains("DEX class inspection failed: TruncatedHeader"), "{report}");
            stride_runtime_destroy(rt);
        }
    }

    #[test]
    fn manifest_orientation_reader_rejects_invalid_input() {
        let mut orientation = 99;
        assert_eq!(unsafe { stride_manifest_screen_orientation(std::ptr::null(), 0, &mut orientation) }, 1);
        assert_eq!(unsafe { stride_manifest_screen_orientation([0u8; 8].as_ptr(), 8, &mut orientation) }, 2);
        assert_eq!(orientation, 99);
    }

    #[test]
    fn manifest_orientation_reader_reads_real_fixture_declaration() {
        let bytes = include_bytes!("../../axml/tests/fixtures/pocket-ridge-manifest.axml");
        let mut orientation = 99;
        assert_eq!(unsafe { stride_manifest_screen_orientation(bytes.as_ptr(), bytes.len(), &mut orientation) }, 0);
        assert_eq!(orientation, 0); // Fixture declares Android landscape.
    }

    #[test]
    fn creates_and_destroys_runtime() {
        unsafe {
            let rt = stride_runtime_create(b"com.example.test\0".as_ptr() as *const c_char);
            assert!(!rt.is_null());
            assert_eq!(stride_runtime_dispatch_touch(rt, 0, 100.0, 200.0), 0);
            assert_eq!(stride_runtime_gl_viewport(rt, 0, 0, 800, 600), 0);
            assert_eq!(stride_runtime_gl_clear(rt, 0.1, 0.2, 0.3, 1.0), 0);
            let required = stride_runtime_diagnostics_export(rt, std::ptr::null_mut(), 0);
            assert!(required > 1);
            let mut buffer = vec![0i8; required];
            assert_eq!(stride_runtime_diagnostics_export(rt, buffer.as_mut_ptr(), buffer.len()), required);
            assert!(CStr::from_ptr(buffer.as_ptr()).to_string_lossy().contains("STRIDE SESSION DIAGNOSTICS"));
            stride_runtime_destroy(rt);
        }
    }
}
