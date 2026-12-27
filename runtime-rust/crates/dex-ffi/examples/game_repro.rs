//! Headless full-package game repro: mirrors the iOS host's
//! `ExecutionBackend.launch` sequence (create → mode → display → storage →
//! assets → resource table → DEX → .so → finish native loading → launch)
//! followed by the 60 Hz guest pump loop with touch injection and
//! framebuffer capture, so a real game package (e.g. Subway Surfers) can be
//! driven end to end from a Linux sandbox with full diagnostics.
//!
//! Usage:
//!   cargo run --release --example game_repro -- <apk-path> [options]
//! Options:
//!   --frames N         pump iterations (default 240 ≈ 4 s at 60 Hz)
//!   --display WxH      guest display size (default 1170x2532)
//!   --launch-budget N  launch step budget (default 200000)
//!   --pump-budget N    per-pump step budget (default 50000)
//!   --tap X,Y          inject one tap (DOWN+UP) after the first 30 pumps
//!   --realtime         sleep 16.7 ms between pumps (default: no sleep)
//!   --out DIR          output dir for diagnostics + frames (default: ./repro_out)
//!   --mode M           0 jit-less (default), 1 JIT, 2 auto

use std::ffi::c_char;
use std::io::Read;
use std::time::{Duration, Instant};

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
    fn stride_runtime_load_so(runtime: *mut AndroidRuntime, soname: *const c_char, data: *const u8, len: usize) -> i32;
    fn stride_runtime_add_asset(runtime: *mut AndroidRuntime, path: *const c_char, data: *const u8, len: usize) -> i32;
    fn stride_runtime_finish_native_loading(runtime: *mut AndroidRuntime) -> u32;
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
    fn stride_runtime_dispatch_touch(runtime: *mut AndroidRuntime, action: i32, x: f32, y: f32) -> i32;
    fn stride_runtime_copy_framebuffer(
        runtime: *const AndroidRuntime,
        out_width: *mut u32,
        out_height: *mut u32,
        out_pixels: *mut u32,
        capacity_pixels: usize,
    ) -> i32;
    fn stride_runtime_guest_frame_count(runtime: *const AndroidRuntime) -> u64;
    fn stride_runtime_guest_fps(runtime: *const AndroidRuntime) -> f32;
    fn stride_runtime_set_display_size(runtime: *mut AndroidRuntime, width: u32, height: u32) -> i32;
    fn stride_runtime_set_storage_dir(runtime: *mut AndroidRuntime, path: *const c_char) -> i32;
    fn stride_runtime_set_mode(runtime: *mut AndroidRuntime, mode: u8, allow_jitless_fallback: u8) -> i32;
    fn stride_runtime_set_jit_available(runtime: *mut AndroidRuntime, available: u8) -> i32;
    fn stride_runtime_diagnostics_export(runtime: *mut AndroidRuntime, buffer: *mut u8, capacity: usize) -> usize;
    fn stride_runtime_destroy(runtime: *mut AndroidRuntime);
    fn stride_manifest_package_name(
        manifest: *const u8,
        manifest_len: usize,
        out: *mut c_char,
        out_len: usize,
    ) -> i32;
}

const MAX_PACKAGE_ASSET_BYTES: u64 = 256 * 1024 * 1024;
const MAX_SINGLE_ASSET_BYTES: u64 = 64 * 1024 * 1024;

struct Options {
    frames: usize,
    display: (u32, u32),
    launch_budget: usize,
    pump_budget: usize,
    tap: Option<(f32, f32)>,
    realtime: bool,
    out_dir: String,
    mode: u8,
}

fn parse_args() -> (String, Options) {
    let mut apk = None;
    let mut opts = Options {
        frames: 240,
        display: (1170, 2532),
        launch_budget: 200_000,
        pump_budget: 50_000,
        tap: None,
        realtime: false,
        out_dir: "./repro_out".to_string(),
        mode: 0,
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--frames" => {
                i += 1;
                opts.frames = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(240);
            }
            "--display" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    if let Some((w, h)) = v.split_once('x') {
                        if let (Ok(w), Ok(h)) = (w.parse(), h.parse()) {
                            opts.display = (w, h);
                        }
                    }
                }
            }
            "--launch-budget" => {
                i += 1;
                opts.launch_budget = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(200_000);
            }
            "--pump-budget" => {
                i += 1;
                opts.pump_budget = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(50_000);
            }
            "--tap" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    if let Some((x, y)) = v.split_once(',') {
                        if let (Ok(x), Ok(y)) = (x.parse(), y.parse()) {
                            opts.tap = Some((x, y));
                        }
                    }
                }
            }
            "--realtime" => opts.realtime = true,
            "--out" => {
                i += 1;
                opts.out_dir = args.get(i).cloned().unwrap_or_else(|| "./repro_out".to_string());
            }
            "--mode" => {
                i += 1;
                opts.mode = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(0);
            }
            other => apk = Some(other.to_string()),
        }
        i += 1;
    }
    let apk = apk.unwrap_or_else(|| {
        eprintln!("usage: game_repro <apk-path> [--frames N] [--display WxH] [--tap X,Y] [--realtime] [--out DIR] [--mode M]");
        std::process::exit(2);
    });
    (apk, opts)
}

fn export_diagnostics(rt: *mut AndroidRuntime) -> String {
    let required = unsafe { stride_runtime_diagnostics_export(rt, std::ptr::null_mut(), 0) };
    if required <= 1 {
        return String::new();
    }
    let mut buffer = vec![0u8; required];
    let written = unsafe { stride_runtime_diagnostics_export(rt, buffer.as_mut_ptr(), buffer.len()) };
    if written <= 1 {
        return String::new();
    }
    buffer.truncate(written);
    String::from_utf8_lossy(&buffer).into_owned()
}

/// Writes a binary PPM (P6) from ARGB pixels, flipping rows top-first.
fn write_ppm(path: &str, width: u32, height: u32, pixels: &[u32]) {
    use std::io::Write;
    if pixels.len() < (width as usize) * (height as usize) {
        return;
    }
    let mut out = match std::fs::File::create(path) {
        Ok(f) => std::io::BufWriter::new(f),
        Err(_) => return,
    };
    let _ = write!(out, "P6\n{} {}\n255\n", width, height);
    let mut row = vec![0u8; (width as usize) * 3];
    for y in (0..height as usize).rev() {
        for x in 0..width as usize {
            let p = pixels[y * width as usize + x];
            row[x * 3] = ((p >> 16) & 0xFF) as u8;
            row[x * 3 + 1] = ((p >> 8) & 0xFF) as u8;
            row[x * 3 + 2] = (p & 0xFF) as u8;
        }
        let _ = out.write_all(&row);
    }
    let _ = out.flush();
}

fn main() {
    let (apk_path, opts) = parse_args();
    let started = Instant::now();
    std::fs::create_dir_all(&opts.out_dir).expect("create out dir");

    let file = std::fs::File::open(&apk_path).expect("open apk");
    let mut zip = zip::ZipArchive::new(file).expect("open zip archive");

    // ---- inventory pass (names only, keep memory flat) ----
    let mut manifest = Vec::new();
    {
        zip.by_name("AndroidManifest.xml").expect("manifest entry").read_to_end(&mut manifest).expect("manifest bytes");
    }
    // Only root classes.dex / classesN.dex are guest DEX inputs; DEX files that
    // live under assets/ (e.g. assets/audience_network.dex) are AssetManager data.
    let mut dex_names: Vec<String> = zip.file_names()
        .filter(|n| *n == "classes.dex" || (n.starts_with("classes") && n.ends_with(".dex") && !n.contains('/')))
        .map(str::to_owned)
        .collect();
    dex_names.sort();
    let has_arsc = zip.file_names().any(|n| n == "resources.arsc");

    let asset_names: Vec<String> = zip.file_names()
        .filter(|n| n.starts_with("assets/") && n.len() > "assets/".len())
        .map(str::to_owned)
        .collect();
    let so_names: Vec<String> = zip.file_names()
        .filter(|n| n.starts_with("lib/arm64-v8a/") && n.ends_with(".so"))
        .map(str::to_owned)
        .collect();
    println!("[repro] apk={} dex={} assets={} so(arm64)={} arsc={}",
        apk_path, dex_names.len(), asset_names.len(), so_names.len(), has_arsc);

    // ---- package identity from the manifest (like the host) ----
    let mut package_buffer = [0u8; 512];
    let package_len = unsafe {
        stride_manifest_package_name(manifest.as_ptr(), manifest.len(), package_buffer.as_mut_ptr() as *mut c_char, package_buffer.len())
    };
    let package_name = if package_len > 1 && (package_len as usize) <= package_buffer.len() {
        let end = package_buffer.iter().position(|b| *b == 0).unwrap_or(package_buffer.len());
        String::from_utf8_lossy(&package_buffer[..end]).into_owned()
    } else {
        eprintln!("[repro] FATAL: could not resolve package identity");
        std::process::exit(3);
    };
    println!("[repro] package identity: {}", package_name);

    // ---- runtime create + host configuration ----
    let rt = unsafe { stride_runtime_create(format!("{}\0", package_name).as_ptr() as *const c_char) };
    if rt.is_null() {
        eprintln!("[repro] FATAL: runtime creation returned null");
        std::process::exit(4);
    }
    unsafe {
        stride_runtime_set_jit_available(rt, 0);
        let mode_status = stride_runtime_set_mode(rt, opts.mode, 0);
        println!("[repro] set_mode({}) = {}", opts.mode, mode_status);
        let display_status = stride_runtime_set_display_size(rt, opts.display.0, opts.display.1);
        println!("[repro] display {}x{} status={}", opts.display.0, opts.display.1, display_status);
    }
    let storage_dir = format!("{}/storage_{}", opts.out_dir, package_name.replace('.', "_"));
    std::fs::create_dir_all(&storage_dir).expect("create storage dir");
    unsafe {
        let storage_status = stride_runtime_set_storage_dir(rt, format!("{}\0", storage_dir).as_ptr() as *const c_char);
        println!("[repro] storage dir status={} ({})", storage_status, storage_dir);
    }

    // ---- assets (bounded like the host) ----
    let mut registered = 0usize;
    let mut asset_total: u64 = 0;
    for (index, name) in asset_names.iter().enumerate() {
        let entry_size = zip.by_name(name).map(|e| e.size() as u64).unwrap_or(u64::MAX);
        if entry_size > MAX_SINGLE_ASSET_BYTES || asset_total + entry_size > MAX_PACKAGE_ASSET_BYTES {
            continue;
        }
        let mut data = Vec::new();
        let read_ok = match zip.by_name(name) {
            Ok(mut entry) => entry.read_to_end(&mut data).is_ok(),
            Err(_) => false,
        };
        if !read_ok {
            continue;
        }
        let relative = &name["assets/".len()..];
        let status = unsafe {
            stride_runtime_add_asset(rt, format!("{}\0", relative).as_ptr() as *const c_char, data.as_ptr(), data.len())
        };
        if status == 0 {
            registered += 1;
            asset_total += data.len() as u64;
        }
        data = Vec::new();
        if (index + 1) % 512 == 0 {
            println!("[repro] assets {}/{}", index + 1, asset_names.len());
        }
    }
    println!("[repro] registered {}/{} assets ({} bytes)", registered, asset_names.len(), asset_total);

    // ---- resource table ----
    if has_arsc {
        let mut arsc = Vec::new();
        zip.by_name("resources.arsc").unwrap().read_to_end(&mut arsc).unwrap();
        let status = unsafe { stride_runtime_load_resource_table(rt, arsc.as_ptr(), arsc.len()) };
        println!("[repro] resource table ({} bytes) status={}", arsc.len(), status);
    }

    // ---- dex ----
    for (i, name) in dex_names.iter().enumerate() {
        let mut data = Vec::new();
        zip.by_name(name).unwrap().read_to_end(&mut data).unwrap();
        let status = unsafe { stride_runtime_load_dex(rt, data.as_ptr(), data.len()) };
        println!("[repro] dex[{}/{}] {} ({} bytes) status={}", i + 1, dex_names.len(), name, data.len(), status);
        if status != 0 {
            eprintln!("[repro] FATAL: dex load failed for {}", name);
            let diag = export_diagnostics(rt);
            std::fs::write(format!("{}/diagnostics_dex_fail.txt", opts.out_dir), &diag).ok();
            unsafe { stride_runtime_destroy(rt) };
            std::process::exit(5);
        }
        data = Vec::new();
    }

    // ---- native libraries (arm64 only, like the host) ----
    for (i, name) in so_names.iter().enumerate() {
        let mut data = Vec::new();
        zip.by_name(name).unwrap().read_to_end(&mut data).unwrap();
        let soname = name.rsplit('/').next().unwrap_or(name);
        let t0 = Instant::now();
        let status = unsafe {
            stride_runtime_load_so(rt, format!("{}\0", soname).as_ptr() as *const c_char, data.as_ptr(), data.len())
        };
        println!("[repro] so[{}/{}] {} ({} bytes) status={} [{:.1}s]",
            i + 1, so_names.len(), soname, data.len(), status, t0.elapsed().as_secs_f32());
        data = Vec::new();
    }
    let unresolved = unsafe { stride_runtime_finish_native_loading(rt) };
    println!("[repro] finish_native_loading: unresolved native modules = {}", unresolved);

    // ---- launch ----
    let mut report = StrideLaunchReport::default();
    let launch_status = unsafe {
        stride_runtime_launch_apk(rt, manifest.as_ptr(), manifest.len(), opts.launch_budget, &mut report)
    };
    println!("[repro] launch status={} lifecycle={} classes={} instructions={} missing_apis={} fps={:.1} heap={}",
        launch_status, report.lifecycle_state, report.total_classes_loaded, report.instructions_executed,
        report.missing_apis_count, report.average_fps, report.heap_allocated_bytes);

    // ---- pump loop (60 Hz host cadence) ----
    let capture_at: Vec<usize> = [10usize, 60, 120, opts.frames.saturating_sub(1)]
        .iter().copied().filter(|f| *f < opts.frames).collect();
    let mut delivered: u32 = 0;
    let tap_at = if opts.tap.is_some() { 30 } else { usize::MAX };
    let mut last_frame_count: u64 = unsafe { stride_runtime_guest_frame_count(rt) };
    let pump_started = Instant::now();
    for frame in 0..opts.frames {
        if frame == tap_at {
            if let Some((x, y)) = opts.tap {
                let down = unsafe { stride_runtime_dispatch_touch(rt, 0, x, y) };
                let up = unsafe { stride_runtime_dispatch_touch(rt, 1, x, y) };
                println!("[repro] tap at ({},{}) down={} up={}", x, y, down, up);
            }
        }
        let status = unsafe { stride_runtime_pump_guest_events(rt, 32, opts.pump_budget, &mut delivered) };
        if status != 0 {
            println!("[repro] pump #{} status={} (stopping)", frame + 1, status);
            break;
        }
        let count = unsafe { stride_runtime_guest_frame_count(rt) };
        if count != last_frame_count {
            let fps = unsafe { stride_runtime_guest_fps(rt) };
            println!("[repro] frame {:4} | guest frames {} (+{}) | fps {:.1} | delivered {}",
                frame + 1, count, count - last_frame_count, fps, delivered);
            last_frame_count = count;
        }
        if capture_at.contains(&frame) {
            let (mut w, mut h) = (0u32, 0u32);
            let query = unsafe { stride_runtime_copy_framebuffer(rt, &mut w, &mut h, std::ptr::null_mut(), 0) };
            if query == 3 && w > 0 && h > 0 {
                let mut pixels = vec![0u32; (w as usize) * (h as usize)];
                let copy = unsafe { stride_runtime_copy_framebuffer(rt, &mut w, &mut h, pixels.as_mut_ptr(), pixels.len()) };
                if copy == 0 {
                    let path = format!("{}/frame_{:04}.ppm", opts.out_dir, frame + 1);
                    write_ppm(&path, w, h, &pixels);
                    println!("[repro] captured {} ({}x{})", path, w, h);
                }
            }
        }
        if opts.realtime {
            std::thread::sleep(Duration::from_millis(16));
        }
    }
    let total_frames = unsafe { stride_runtime_guest_frame_count(rt) };
    let fps = unsafe { stride_runtime_guest_fps(rt) };
    println!("[repro] pump loop done: {} iterations in {:.1}s | guest frames={} | fps={:.1}",
        opts.frames, pump_started.elapsed().as_secs_f32(), total_frames, fps);

    // ---- diagnostics ----
    let diag = export_diagnostics(rt);
    let diag_path = format!("{}/diagnostics.txt", opts.out_dir);
    std::fs::write(&diag_path, &diag).expect("write diagnostics");
    println!("[repro] diagnostics ({} bytes) -> {}", diag.len(), diag_path);
    // Print the [EVENT]/[WARN]/missing-API tail for quick triage.
    let mut lines: Vec<&str> = diag.lines().collect();
    if lines.len() > 120 {
        lines = lines.split_off(lines.len() - 120);
    }
    for line in lines {
        println!("    {}", line);
    }
    println!("[repro] total wall time {:.1}s", started.elapsed().as_secs_f32());
    unsafe { stride_runtime_destroy(rt) };
}
