//! Local reproduction of the Privacy Friendly 2048 splash flow from the
//! 2026-12-13 device logs: SplashActivity.onCreate dispatches
//! startActivity(MainActivity) + finish(); the first pump must start
//! MainActivity instead of leaving the task empty ("No resumed Android
//! Activity is active" loop).
//!
//! Usage: cargo run --release --example pfa2048_repro -- <apk-path>

use std::ffi::c_char;
use std::io::Read;
use stride_dex_ffi::StrideLaunchReport;

/// Opaque runtime handle produced by `stride_runtime_create`.
#[repr(C)]
pub struct AndroidRuntime {
    _private: [u8; 0],
}

extern "C" {
    fn stride_runtime_create(package_name: *const c_char) -> *mut AndroidRuntime;
    fn stride_runtime_load_dex(runtime: *mut AndroidRuntime, data: *const u8, len: usize) -> i32;
    fn stride_runtime_load_resource_table(runtime: *mut AndroidRuntime, data: *const u8, len: usize) -> i32;
    fn stride_runtime_launch_apk(
        runtime: *mut AndroidRuntime,
        manifest: *const u8,
        manifest_len: usize,
        step_budget: usize,
        report: *mut StrideLaunchReport,
    ) -> i32;
    fn stride_runtime_pump_guest_events(
        runtime: *mut AndroidRuntime,
        max_events: u32,
        step_budget: usize,
        out_delivered: *mut u32,
    ) -> i32;
    fn stride_runtime_diagnostics_export(runtime: *mut AndroidRuntime, buffer: *mut u8, capacity: usize) -> usize;
    fn stride_runtime_destroy(runtime: *mut AndroidRuntime);
}

fn export_diagnostics(rt: *mut AndroidRuntime) -> String {
    let required = unsafe { stride_runtime_diagnostics_export(rt, std::ptr::null_mut(), 0) };
    if required <= 1 { return String::new(); }
    let mut buffer = vec![0u8; required];
    let written = unsafe { stride_runtime_diagnostics_export(rt, buffer.as_mut_ptr(), buffer.len()) };
    if written <= 1 { return String::new(); }
    buffer.truncate(written);
    String::from_utf8_lossy(&buffer).into_owned()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let apk_path = args.get(1).expect("usage: pfa2048_repro <apk-path>");
    let file = std::fs::File::open(&apk_path).expect("open apk");
    let mut zip = zip::ZipArchive::new(file).expect("open zip");

    // Extract manifest + all DEX files like the iOS host does.
    let mut manifest = Vec::new();
    zip.by_name("AndroidManifest.xml").expect("manifest entry")
        .read_to_end(&mut manifest).expect("manifest bytes");

    let rt = unsafe { stride_runtime_create(b"org.secuso.privacyfriendly2048\0".as_ptr() as *const c_char) };

    let mut dex_names: Vec<String> = zip.file_names()
        .filter(|n| n.ends_with(".dex"))
        .map(str::to_owned)
        .collect();
    dex_names.sort();
    for name in dex_names {
        let mut data = Vec::new();
        zip.by_name(&name).expect("dex entry").read_to_end(&mut data).expect("dex bytes");
        let status = unsafe { stride_runtime_load_dex(rt, data.as_ptr(), data.len()) };
        println!("[repro] loaded {} ({} bytes) status={}", name, data.len(), status);
    }

    // Resource table merge matters for Activity onCreate resource lookups.
    let mut arsc = Vec::new();
    if zip.by_name("resources.arsc").map(|mut e| e.read_to_end(&mut arsc)).is_ok() {
        unsafe { let _ = stride_runtime_load_resource_table(rt, arsc.as_ptr(), arsc.len()); }
        println!("[repro] resource table loaded ({} bytes)", arsc.len());
    }

    let mut report = StrideLaunchReport::default();
    let status = unsafe {
        let p = manifest.as_ptr();
        stride_runtime_launch_apk(rt, p, manifest.len(), 200_000, &mut report)
    };
    println!("[repro] launch status={} lifecycle={} classes={} instructions={} missing_apis={}",
        status, report.lifecycle_state, report.total_classes_loaded, report.instructions_executed, report.missing_apis_count);

    // Pump twice — this is where the device log showed the task becoming empty
    // and every later frame failing with "No resumed Android Activity is active".
    let mut delivered: u32 = 0;
    let pump_status = unsafe { stride_runtime_pump_guest_events(rt, 32, 50_000, &mut delivered) };
    println!("[repro] pump#1 status={} delivered={}", pump_status, delivered);
    let mut delivered2: u32 = 0;
    let pump_status2 = unsafe { stride_runtime_pump_guest_events(rt, 32, 50_000, &mut delivered2) };
    println!("[repro] pump#2 status={} delivered={}", pump_status2, delivered2);

    println!("[repro] ===== diagnostics =====\n{}", export_diagnostics(rt));
    unsafe { stride_runtime_destroy(rt) };
}
