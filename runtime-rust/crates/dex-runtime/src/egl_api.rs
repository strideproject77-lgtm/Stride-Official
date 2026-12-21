//! Native EGL 1.4 (`libEGL.so`) entry points backed by Stride's software
//! GLES 2.0 framebuffer in `gles_api`.
//!
//! Real lifecycle:
//! `eglGetDisplay` -> `eglInitialize` -> `eglChooseConfig` -> `eglGetConfigAttrib`
//! -> `eglCreateContext` -> `eglCreatePbufferSurface` / `eglCreateWindowSurface`
//! -> `eglMakeCurrent` -> `eglQuerySurface` -> `eglSwapBuffers` -> `eglDestroy*`
//! -> `eglTerminate`.
//!
//! Calling `eglInitialize` with an invalid display handle (`0`) fails closed
//! with `EGL_NOT_INITIALIZED`. Calling `eglSwapBuffers` without a current
//! surface fails with `EGL_BAD_SURFACE`. No presentation claim is made for
//! physical screen display until the host Swift app copies out the framebuffer.

use std::collections::HashMap;

use crate::arm64_guest::{Arm64AbiType as T, Arm64AbiValue, GuestMemory};
use crate::libc_extra::{err, read_cstr, Ret};
use crate::libc_shim::{guest_static, SharedLibcState};

const P: T = T::Pointer;
const I: T = T::I32;
const U: T = T::U32;

// EGL error codes (EGL/egl.h).
const EGL_SUCCESS: u32 = 0x3000;
const EGL_NOT_INITIALIZED: u32 = 0x3001;
const EGL_BAD_ACCESS: u32 = 0x3002;
const EGL_BAD_ALLOC: u32 = 0x3003;
const EGL_BAD_ATTRIBUTE: u32 = 0x3004;
const EGL_BAD_CONFIG: u32 = 0x3005;
const EGL_BAD_CONTEXT: u32 = 0x3006;
const EGL_BAD_CURRENT_SURFACE: u32 = 0x3007;
const EGL_BAD_DISPLAY: u32 = 0x3008;
const EGL_BAD_MATCH: u32 = 0x3009;
const EGL_BAD_NATIVE_PIXMAP: u32 = 0x300A;
const EGL_BAD_NATIVE_WINDOW: u32 = 0x300B;
const EGL_BAD_PARAMETER: u32 = 0x300C;
const EGL_BAD_SURFACE: u32 = 0x300D;
const EGL_CONFIG_MISMATCH: u32 = 0x300F;

// EGL attribute names.
const EGL_BUFFER_SIZE: u32 = 0x3020;
const EGL_ALPHA_SIZE: u32 = 0x3021;
const EGL_BLUE_SIZE: u32 = 0x3022;
const EGL_GREEN_SIZE: u32 = 0x3023;
const EGL_RED_SIZE: u32 = 0x3024;
const EGL_DEPTH_SIZE: u32 = 0x3025;
const EGL_STENCIL_SIZE: u32 = 0x3026;
const EGL_CONFIG_ID: u32 = 0x3028;
const EGL_SURFACE_TYPE: u32 = 0x3033;
const EGL_NONE: u32 = 0x3038;
const EGL_RENDERABLE_TYPE: u32 = 0x3040;
const EGL_HEIGHT: u32 = 0x3056;
const EGL_WIDTH: u32 = 0x3057;
const EGL_OPENGL_ES2_BIT: u32 = 0x0004;
const EGL_WINDOW_BIT: u32 = 0x0004;
const EGL_PBUFFER_BIT: u32 = 0x0001;
const EGL_DEFAULT_CONFIG_HANDLE: u64 = 0x1001;

const STRIDE_EGL_DISPLAY: &str = "stride-egl-display";

#[derive(Debug, Clone, Copy)]
pub struct EglSurfaceInfo {
    pub width: u32,
    pub height: u32,
    pub is_pbuffer: bool,
}

/// Per-environment EGL state.
#[derive(Debug, Default)]
pub struct EglState {
    pub error: u32,
    pub display_handle: u64,
    pub initialized: bool,
    next_id: u64,
    pub contexts: HashMap<u64, u32>, // handle -> client version (2)
    pub surfaces: HashMap<u64, EglSurfaceInfo>,
    pub current_context: u64,
    pub current_draw_surface: u64,
    pub current_read_surface: u64,
    pub swap_interval: i32,
    pub swap_count: u64,
    /// Snapshot of the most recently swapped RGBA8 frame for host presentation.
    pub last_swapped_rgba: Vec<u8>,
    pub last_swapped_size: (u32, u32),
}

impl EglState {
    fn alloc_handle(&mut self) -> u64 {
        self.next_id += 1;
        0x2000 + self.next_id
    }
}

pub const EGL_ABI: &[(&str, &[T], T)] = &[
    ("eglChooseConfig", &[P, P, P, I, P], U),
    ("eglCreateContext", &[P, P, P, P], P),
    ("eglCreatePbufferSurface", &[P, P, P], P),
    ("eglCreateWindowSurface", &[P, P, P, P], P),
    ("eglDestroyContext", &[P, P], U),
    ("eglDestroySurface", &[P, P], U),
    ("eglGetConfigAttrib", &[P, P, I, P], U),
    ("eglGetCurrentContext", &[], P),
    ("eglGetCurrentSurface", &[I], P),
    ("eglGetDisplay", &[P], P),
    ("eglGetError", &[], U),
    ("eglGetProcAddress", &[P], P),
    ("eglInitialize", &[P, P, P], U),
    ("eglMakeCurrent", &[P, P, P, P], U),
    ("eglQueryString", &[P, I], P),
    ("eglQuerySurface", &[P, P, I, P], U),
    ("eglSurfaceAttrib", &[P, P, I, I], U),
    ("eglSwapBuffers", &[P, P], U),
    ("eglSwapInterval", &[P, I], U),
    ("eglTerminate", &[P], U),
];

pub fn handles(name: &str) -> bool {
    EGL_ABI.iter().any(|(candidate, _, _)| *candidate == name)
}

fn raise(libc: &SharedLibcState, code: u32) {
    if let Ok(mut guard) = libc.lock() {
        guard.egl.error = code;
    }
}

fn parse_attrib_pair_list(memory: &GuestMemory, ptr: u64, max_pairs: usize) -> Vec<(u32, i32)> {
    let mut pairs = Vec::new();
    if ptr == 0 { return pairs; }
    for i in 0..max_pairs {
        let Ok(key) = memory.read_u32(ptr + (i * 8) as u64) else { break };
        if key == EGL_NONE { break; }
        let Ok(val) = memory.read_u32(ptr + (i * 8 + 4) as u64) else { break };
        pairs.push((key, val as i32));
    }
    pairs
}

pub fn call(
    name: &str,
    args: &[Arm64AbiValue],
    memory: &mut GuestMemory,
    libc: &SharedLibcState,
) -> Result<Ret, String> {
    let int = |k: usize| -> u64 { match args.get(k) { Some(Arm64AbiValue::Integer(v)) => *v, _ => 0 } };
    let uint = |k: usize| int(k) as u32;
    let sint = |k: usize| int(k) as u32 as i32;
    let ok = |v: u64| Ok(Ret::Int(v));
    let boolean = |value: bool| if value { ok(1) } else { ok(0) };

    match name {
        "eglGetDisplay" => {
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            let address = guest_static(&mut guard, memory, STRIDE_EGL_DISPLAY)?;
            guard.egl.display_handle = address;
            guard.egl.error = EGL_SUCCESS;
            ok(address)
        }
        "eglInitialize" => {
            let dpy = int(0);
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            if dpy == 0 || (guard.egl.display_handle != 0 && dpy != guard.egl.display_handle) {
                guard.egl.error = EGL_NOT_INITIALIZED;
                return boolean(false);
            }
            guard.egl.display_handle = dpy;
            guard.egl.initialized = true;
            guard.egl.error = EGL_SUCCESS;
            if int(1) != 0 { memory.write_u32(int(1), 1).map_err(err("eglInitialize"))?; }
            if int(2) != 0 { memory.write_u32(int(2), 4).map_err(err("eglInitialize"))?; }
            boolean(true)
        }
        "eglTerminate" => {
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            guard.egl.initialized = false;
            guard.egl.contexts.clear();
            guard.egl.surfaces.clear();
            guard.egl.current_context = 0;
            guard.egl.current_draw_surface = 0;
            guard.egl.current_read_surface = 0;
            guard.egl.error = EGL_SUCCESS;
            boolean(true)
        }
        "eglGetError" => {
            let code = libc.lock().map(|mut guard| {
                let code = guard.egl.error;
                guard.egl.error = EGL_SUCCESS;
                code
            }).map_err(|_| "libc lock poisoned".to_owned())?;
            ok(code as u64)
        }
        "eglGetProcAddress" => {
            let _ = read_cstr(memory, int(0))?;
            ok(0)
        }
        "eglQueryString" => {
            let query = uint(1);
            match query {
                0x3055 => { // EGL_VENDOR
                    let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
                    ok(guest_static(&mut guard, memory, "Stride")?)
                }
                0x3054 => { // EGL_VERSION
                    let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
                    ok(guest_static(&mut guard, memory, "1.4 Stride")?)
                }
                0x3080 => { // EGL_EXTENSIONS
                    let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
                    ok(guest_static(&mut guard, memory, "")?)
                }
                _ => { raise(libc, EGL_BAD_PARAMETER); ok(0) }
            }
        }
        "eglChooseConfig" => {
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            if !guard.egl.initialized {
                guard.egl.error = EGL_NOT_INITIALIZED;
                return boolean(false);
            }
            let configs_ptr = int(2);
            let config_size = sint(3);
            let num_config_ptr = int(4);
            if configs_ptr != 0 && config_size > 0 {
                memory.write_u64(configs_ptr, EGL_DEFAULT_CONFIG_HANDLE).map_err(err("eglChooseConfig"))?;
            }
            if num_config_ptr != 0 {
                memory.write_u32(num_config_ptr, 1).map_err(err("eglChooseConfig"))?;
            }
            guard.egl.error = EGL_SUCCESS;
            boolean(true)
        }
        "eglGetConfigAttrib" => {
            let cfg = int(1);
            let attr = uint(2);
            let out = int(3);
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            if !guard.egl.initialized {
                guard.egl.error = EGL_NOT_INITIALIZED;
                return boolean(false);
            }
            if cfg != EGL_DEFAULT_CONFIG_HANDLE {
                guard.egl.error = EGL_BAD_CONFIG;
                return boolean(false);
            }
            let value = match attr {
                EGL_BUFFER_SIZE => 32,
                EGL_RED_SIZE | EGL_GREEN_SIZE | EGL_BLUE_SIZE | EGL_ALPHA_SIZE => 8,
                EGL_DEPTH_SIZE => 24,
                EGL_STENCIL_SIZE => 8,
                EGL_CONFIG_ID => 1,
                EGL_SURFACE_TYPE => (EGL_WINDOW_BIT | EGL_PBUFFER_BIT) as i32,
                EGL_RENDERABLE_TYPE => EGL_OPENGL_ES2_BIT as i32,
                _ => {
                    guard.egl.error = EGL_BAD_ATTRIBUTE;
                    return boolean(false);
                }
            };
            if out != 0 { memory.write_u32(out, value as u32).map_err(err("eglGetConfigAttrib"))?; }
            guard.egl.error = EGL_SUCCESS;
            boolean(true)
        }
        "eglCreateContext" => {
            let cfg = int(1);
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            if !guard.egl.initialized {
                guard.egl.error = EGL_NOT_INITIALIZED;
                return ok(0);
            }
            if cfg != EGL_DEFAULT_CONFIG_HANDLE {
                guard.egl.error = EGL_BAD_CONFIG;
                return ok(0);
            }
            let handle = guard.egl.alloc_handle();
            guard.egl.contexts.insert(handle, 2);
            guard.egl.error = EGL_SUCCESS;
            ok(handle)
        }
        "eglCreatePbufferSurface" | "eglCreateWindowSurface" => {
            let cfg = int(1);
            let is_pbuffer = name == "eglCreatePbufferSurface";
            let attrib_ptr = if is_pbuffer { int(2) } else { int(3) };
            let attribs = parse_attrib_pair_list(memory, attrib_ptr, 32);
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            if !guard.egl.initialized {
                guard.egl.error = EGL_NOT_INITIALIZED;
                return ok(0);
            }
            if cfg != EGL_DEFAULT_CONFIG_HANDLE {
                guard.egl.error = EGL_BAD_CONFIG;
                return ok(0);
            }
            let mut width = guard.gles.default_framebuffer.width.max(1);
            let mut height = guard.gles.default_framebuffer.height.max(1);
            if !is_pbuffer {
                // A window surface takes the size of the host window (ANativeWindow), not 1x1.
                if let Some((w, h)) = crate::present::host_window_size() { width = w; height = h; }
            }
            for (k, v) in attribs {
                if k == EGL_WIDTH && v > 0 { width = v as u32; }
                if k == EGL_HEIGHT && v > 0 { height = v as u32; }
            }
            let handle = guard.egl.alloc_handle();
            guard.egl.surfaces.insert(handle, EglSurfaceInfo { width, height, is_pbuffer });
            guard.egl.error = EGL_SUCCESS;
            ok(handle)
        }
        "eglDestroyContext" => {
            let ctx = int(1);
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            if guard.egl.contexts.remove(&ctx).is_some() {
                if guard.egl.current_context == ctx { guard.egl.current_context = 0; }
                guard.egl.error = EGL_SUCCESS;
                boolean(true)
            } else {
                guard.egl.error = EGL_BAD_CONTEXT;
                boolean(false)
            }
        }
        "eglDestroySurface" => {
            let surf = int(1);
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            if guard.egl.surfaces.remove(&surf).is_some() {
                if guard.egl.current_draw_surface == surf { guard.egl.current_draw_surface = 0; }
                if guard.egl.current_read_surface == surf { guard.egl.current_read_surface = 0; }
                guard.egl.error = EGL_SUCCESS;
                boolean(true)
            } else {
                guard.egl.error = EGL_BAD_SURFACE;
                boolean(false)
            }
        }
        "eglGetCurrentContext" => {
            let _ = (EGL_BAD_CURRENT_SURFACE, EGL_CONFIG_MISMATCH, EGL_BAD_MATCH, EGL_BAD_NATIVE_PIXMAP, EGL_BAD_DISPLAY, EGL_BAD_ACCESS, EGL_BAD_ALLOC, EGL_BAD_NATIVE_WINDOW);
            let ctx = libc.lock().map(|g| g.egl.current_context).unwrap_or(0);
            ok(ctx)
        }
        "eglGetCurrentSurface" => {
            let readdraw = sint(0);
            let surf = libc.lock().map(|g| {
                if readdraw == 0x305A { g.egl.current_read_surface } else { g.egl.current_draw_surface }
            }).unwrap_or(0);
            ok(surf)
        }
        "eglMakeCurrent" => {
            let (draw, read, ctx) = (int(1), int(2), int(3));
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            if !guard.egl.initialized {
                guard.egl.error = EGL_NOT_INITIALIZED;
                return boolean(false);
            }
            if ctx == 0 && draw == 0 && read == 0 {
                guard.egl.current_context = 0;
                guard.egl.current_draw_surface = 0;
                guard.egl.current_read_surface = 0;
                guard.egl.error = EGL_SUCCESS;
                return boolean(true);
            }
            if !guard.egl.contexts.contains_key(&ctx) {
                guard.egl.error = EGL_BAD_CONTEXT;
                return boolean(false);
            }
            let Some(info) = guard.egl.surfaces.get(&draw).copied() else {
                guard.egl.error = EGL_BAD_SURFACE;
                return boolean(false);
            };
            guard.egl.current_context = ctx;
            guard.egl.current_draw_surface = draw;
            guard.egl.current_read_surface = if read != 0 { read } else { draw };
            guard.gles.resize_default_surface(info.width, info.height);
            guard.egl.error = EGL_SUCCESS;
            boolean(true)
        }
        "eglQuerySurface" => {
            let surf = int(1);
            let attr = uint(2);
            let out = int(3);
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            let Some(info) = guard.egl.surfaces.get(&surf).copied() else {
                guard.egl.error = EGL_BAD_SURFACE;
                return boolean(false);
            };
            let val = match attr {
                EGL_WIDTH => info.width as i32,
                EGL_HEIGHT => info.height as i32,
                EGL_CONFIG_ID => 1,
                _ => { guard.egl.error = EGL_BAD_ATTRIBUTE; return boolean(false); }
            };
            if out != 0 { memory.write_u32(out, val as u32).map_err(err("eglQuerySurface"))?; }
            guard.egl.error = EGL_SUCCESS;
            boolean(true)
        }
        "eglSurfaceAttrib" => {
            let surf = int(1);
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            if !guard.egl.surfaces.contains_key(&surf) {
                guard.egl.error = EGL_BAD_SURFACE;
                boolean(false)
            } else {
                guard.egl.error = EGL_SUCCESS;
                boolean(true)
            }
        }
        "eglSwapBuffers" => {
            let surf = int(1);
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            if !guard.egl.surfaces.contains_key(&surf) {
                guard.egl.error = EGL_BAD_SURFACE;
                return boolean(false);
            }
            let fb = guard.gles.default_framebuffer.clone();
            if !guard.egl.surfaces.get(&surf).map(|s| s.is_pbuffer).unwrap_or(true) {
                crate::present::publish_gl_frame(fb.width, fb.height, &fb.color);
            }
            guard.egl.last_swapped_rgba = fb.color;
            guard.egl.last_swapped_size = (fb.width, fb.height);
            guard.egl.swap_count += 1;
            guard.egl.error = EGL_SUCCESS;
            boolean(true)
        }
        "eglSwapInterval" => {
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            guard.egl.swap_interval = sint(1);
            guard.egl.error = EGL_SUCCESS;
            boolean(true)
        }
        _ => Err(format!("egl_api symbol {name} has no implementation")),
    }
}

#[cfg(test)]
fn memory_with_heap() -> GuestMemory {
    let mut memory = GuestMemory::new(0x1000, 8 << 20).unwrap();
    memory.configure_heap(1 << 20).unwrap();
    memory
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_table_symbol_is_dispatched() {
        let libc = SharedLibcState::default();
        let mut memory = memory_with_heap();
        for (name, _, _) in EGL_ABI {
            let result = call(name, &[], &mut memory, &libc);
            if let Err(message) = result {
                assert!(!message.contains("has no implementation"), "{name}: {message}");
            }
        }
    }

    #[test]
    fn display_handle_is_stable_and_error_semantics_latch() {
        let libc = SharedLibcState::default();
        let mut memory = memory_with_heap();
        let args = || vec![Arm64AbiValue::Integer(0)];
        let first = call("eglGetDisplay", &args(), &mut memory, &libc).unwrap();
        let second = call("eglGetDisplay", &args(), &mut memory, &libc).unwrap();
        assert!(matches!((&first, &second), (Ret::Int(a), Ret::Int(b)) if a == b));
        assert!(!matches!(first, Ret::Int(0)));
        // Invalid NULL display handle fails closed with EGL_NOT_INITIALIZED.
        call("eglInitialize", &[Arm64AbiValue::Integer(0), Arm64AbiValue::Integer(0), Arm64AbiValue::Integer(0)], &mut memory, &libc).unwrap();
        let error = call("eglGetError", &[], &mut memory, &libc).unwrap();
        assert!(matches!(error, Ret::Int(code) if code == EGL_NOT_INITIALIZED as u64));
        let next = call("eglGetError", &[], &mut memory, &libc).unwrap();
        assert!(matches!(next, Ret::Int(code) if code == EGL_SUCCESS as u64));
    }

    #[test]
    fn full_egl_lifecycle_creates_context_surface_and_swaps() {
        let libc = SharedLibcState::default();
        let mut memory = memory_with_heap();
        let Ret::Int(dpy) = call("eglGetDisplay", &[Arm64AbiValue::Integer(0)], &mut memory, &libc).unwrap() else { panic!() };
        let major = memory.heap_allocate(4).unwrap();
        let minor = memory.heap_allocate(4).unwrap();
        assert!(matches!(call("eglInitialize", &[Arm64AbiValue::Integer(dpy), Arm64AbiValue::Integer(major), Arm64AbiValue::Integer(minor)], &mut memory, &libc).unwrap(), Ret::Int(1)));
        assert_eq!(memory.read_u32(major).unwrap(), 1);
        assert_eq!(memory.read_u32(minor).unwrap(), 4);

        let cfg_buf = memory.heap_allocate(8).unwrap();
        let num_cfg = memory.heap_allocate(4).unwrap();
        assert!(matches!(call("eglChooseConfig", &[
            Arm64AbiValue::Integer(dpy), Arm64AbiValue::Integer(0),
            Arm64AbiValue::Integer(cfg_buf), Arm64AbiValue::Integer(1),
            Arm64AbiValue::Integer(num_cfg),
        ], &mut memory, &libc).unwrap(), Ret::Int(1)));
        let cfg = memory.read_u64(cfg_buf).unwrap();

        let Ret::Int(ctx) = call("eglCreateContext", &[Arm64AbiValue::Integer(dpy), Arm64AbiValue::Integer(cfg), Arm64AbiValue::Integer(0), Arm64AbiValue::Integer(0)], &mut memory, &libc).unwrap() else { panic!() };
        assert_ne!(ctx, 0);

        let pbuf_attribs = memory.heap_allocate(32).unwrap();
        for (i, w) in [EGL_WIDTH, 32, EGL_HEIGHT, 24, EGL_NONE, 0].iter().enumerate() {
            memory.write_u32(pbuf_attribs + i as u64 * 4, *w).unwrap();
        }
        let Ret::Int(surf) = call("eglCreatePbufferSurface", &[Arm64AbiValue::Integer(dpy), Arm64AbiValue::Integer(cfg), Arm64AbiValue::Integer(pbuf_attribs)], &mut memory, &libc).unwrap() else { panic!() };
        assert_ne!(surf, 0);

        assert!(matches!(call("eglMakeCurrent", &[Arm64AbiValue::Integer(dpy), Arm64AbiValue::Integer(surf), Arm64AbiValue::Integer(surf), Arm64AbiValue::Integer(ctx)], &mut memory, &libc).unwrap(), Ret::Int(1)));
        assert!(matches!(call("eglSwapBuffers", &[Arm64AbiValue::Integer(dpy), Arm64AbiValue::Integer(surf)], &mut memory, &libc).unwrap(), Ret::Int(1)));
        let g = libc.lock().unwrap();
        assert_eq!(g.egl.swap_count, 1);
        assert_eq!(g.egl.last_swapped_size, (32, 24));
        assert_eq!(g.egl.last_swapped_rgba.len(), 32 * 24 * 4);
    }

    #[test]
    fn window_surface_takes_host_window_size_and_swap_publishes_a_flipped_argb_frame() {
        let _guard = crate::present::TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        crate::present::clear_gl_frame();
        crate::present::set_host_window_size(8, 6);
        let libc = SharedLibcState::default();
        let mut memory = memory_with_heap();
        let a = |v: u64| Arm64AbiValue::Integer(v);
        let Ret::Int(dpy) = call("eglGetDisplay", &[a(0)], &mut memory, &libc).unwrap() else { panic!() };
        call("eglInitialize", &[a(dpy), a(0), a(0)], &mut memory, &libc).unwrap();
        let Ret::Int(ctx) = call("eglCreateContext", &[a(dpy), a(0x1001), a(0), a(0)], &mut memory, &libc).unwrap() else { panic!() };
        // Window surface with no attribute list: size must come from the host window, not 1x1.
        let Ret::Int(surf) = call("eglCreateWindowSurface", &[a(dpy), a(0x1001), a(0x1234), a(0)], &mut memory, &libc).unwrap() else { panic!() };
        assert_ne!(surf, 0);
        assert!(matches!(call("eglMakeCurrent", &[a(dpy), a(surf), a(surf), a(ctx)], &mut memory, &libc).unwrap(), Ret::Int(1)));
        {
            let mut g = libc.lock().unwrap();
            assert_eq!((g.gles.default_framebuffer.width, g.gles.default_framebuffer.height), (8, 6));
            // Bottom-left GL pixel (row 0, col 0) = opaque red, everything else opaque blue.
            let fb = &mut g.gles.default_framebuffer;
            for px in fb.color.chunks_exact_mut(4) { px.copy_from_slice(&[0, 0, 255, 255]); }
            fb.color[0..4].copy_from_slice(&[255, 0, 0, 255]);
        }
        let before = crate::present::frame_generation();
        assert!(matches!(call("eglSwapBuffers", &[a(dpy), a(surf)], &mut memory, &libc).unwrap(), Ret::Int(1)));
        assert_eq!(crate::present::frame_generation(), before + 1);
        assert_eq!(crate::present::host_frame_dimensions(1, 1), (8, 6));
        let mut out = vec![0u32; 48];
        assert_eq!(crate::present::copy_host_frame(1, 1, &[], &mut out), Ok((8, 6)));
        assert_eq!(out[5 * 8], 0xFFFF_0000, "GL bottom-left must appear at the host's bottom-left row");
        assert_eq!(out[0], 0xFF00_00FF);
        // Pbuffer swaps are off-screen and must not replace the presented frame.
        let pb = memory.heap_allocate(32).unwrap();
        for (i, w) in [EGL_WIDTH, 4, EGL_HEIGHT, 4, EGL_NONE, 0].iter().enumerate() { memory.write_u32(pb + i as u64 * 4, *w).unwrap(); }
        let Ret::Int(pbuf) = call("eglCreatePbufferSurface", &[a(dpy), a(0x1001), a(pb)], &mut memory, &libc).unwrap() else { panic!() };
        let gen = crate::present::frame_generation();
        call("eglSwapBuffers", &[a(dpy), a(pbuf)], &mut memory, &libc).unwrap();
        assert_eq!(crate::present::frame_generation(), gen);
        crate::present::clear_gl_frame();
        crate::present::set_host_window_size(0, 0);
    }
}
