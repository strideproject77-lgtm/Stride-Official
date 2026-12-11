//! Native EGL (libEGL.so) entry points for guest libraries.
//!
//! What is real: every entry point exists so the dynamic linker resolves it,
//! eglGetDisplay hands out a stable non-NULL display handle, eglGetError
//! answers EGL_SUCCESS/EGL_BAD_* exactly as the spec does, eglGetProcAddress
//! returns NULL for anything the surface does not provide, and eglQueryString
//! reports an honest empty extension set.
//!
//! What is not, and says so: there is no EGL implementation, no surface, no
//! context and no swapchain behind these handles. eglInitialize reports
//! EGL_NOT_INITIALIZED because nothing was initialized; eglCreateContext and
//! eglCreate*Surface return EGL_NO_CONTEXT/EGL_NO_SURFACE (0); eglMakeCurrent
//! fails with EGL_BAD_ACCESS; eglSwapBuffers fails with EGL_BAD_NATIVE_WINDOW.
//! No pixel is ever claimed to have been presented.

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

/// EGL display handle: the NDK's EGL_DEFAULT_DISPLAY (0) is the only display
/// any guest asks for in practice; a stable non-NULL identity answers it.
const STRIDE_EGL_DISPLAY: &str = "stride-egl-display";

/// Per-environment EGL state: the latched thread error eglGetError reports.
#[derive(Debug, Default)]
pub struct EglState {
    pub error: u32,
}

pub const EGL_ABI: &[(&str, &[T], T)] = &[
    ("eglChooseConfig", &[P, P, P, I], U),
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

/// Raises the thread's EGL error, like a real implementation does on failure.
fn raise(libc: &SharedLibcState, code: u32) {
    if let Ok(mut guard) = libc.lock() {
        guard.egl.error = code;
    }
}

pub fn call(
    name: &str,
    args: &[Arm64AbiValue],
    memory: &mut GuestMemory,
    libc: &SharedLibcState,
) -> Result<Ret, String> {
    let int = |k: usize| -> u64 { match args.get(k) { Some(Arm64AbiValue::Integer(v)) => *v, _ => 0 } };
    let uint = |k: usize| int(k) as u32;
    let ok = |v: u64| Ok(Ret::Int(v));
    let boolean = |value: bool| {
        if value { ok(1) } else { ok(0) } // EGL_TRUE/EGL_FALSE
    };

    match name {
        "eglGetDisplay" => {
            // EGL_DEFAULT_DISPLAY (0) maps to the stable identity; the native
            // display tokens the NDK also accepts answer the same handle.
            let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
            let address = guest_static(&mut guard, memory, STRIDE_EGL_DISPLAY)?;
            ok(address)
        }
        "eglInitialize" => {
            raise(libc, EGL_NOT_INITIALIZED);
            boolean(false)
        }
        "eglTerminate" => {
            raise(libc, EGL_SUCCESS);
            boolean(true) // nothing was ever initialized; terminate is a no-op
        }
        "eglGetError" => {
            let code = libc.lock().map(|mut guard| {
                    let code = guard.egl.error;
                    guard.egl.error = EGL_SUCCESS;
                    code
                })
                .map_err(|_| "libc lock poisoned".to_owned())?;
            ok(code as u64)
        }
        "eglGetProcAddress" => {
            // Only entries this surface really provides could be proc addresses;
            // none of the stateful ones can be, so the honest answer is NULL.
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
                0x3054 | 0x3080 => { // EGL_VERSION, EGL_EXTENSIONS: empty is honest
                    let mut guard = libc.lock().map_err(|_| "libc lock poisoned".to_owned())?;
                    ok(guest_static(&mut guard, memory, "")?)
                }
                _ => { raise(libc, EGL_BAD_PARAMETER); ok(0) }
            }
        }
        "eglChooseConfig" => {
            // No configs exist: zero matched, zero returned, per the spec both
            // out integers are written when the pointers are non-NULL.
            if int(2) != 0 { memory.write_u32(int(2), 0).map_err(err("eglChooseConfig"))?; }
            if int(3) != 0 { memory.write_u32(int(3), 0).map_err(err("eglChooseConfig"))?; }
            raise(libc, EGL_SUCCESS);
            boolean(true)
        }
        "eglGetConfigAttrib" => {
            raise(libc, EGL_BAD_CONFIG);
            boolean(false)
        }
        "eglCreateContext" => {
            raise(libc, EGL_BAD_CONFIG); // no config was ever chosen
            ok(0) // EGL_NO_CONTEXT
        }
        "eglCreatePbufferSurface" => {
            raise(libc, EGL_BAD_ALLOC);
            ok(0) // EGL_NO_SURFACE
        }
        "eglCreateWindowSurface" => {
            raise(libc, EGL_BAD_NATIVE_WINDOW); // no native window exists
            ok(0)
        }
        "eglDestroyContext" => {
            raise(libc, EGL_BAD_CONTEXT);
            boolean(false)
        }
        "eglDestroySurface" => {
            raise(libc, EGL_BAD_SURFACE);
            boolean(false)
        }
        "eglGetCurrentContext" => {
            let _ = (EGL_BAD_CURRENT_SURFACE, EGL_CONFIG_MISMATCH, EGL_BAD_MATCH, EGL_BAD_NATIVE_PIXMAP, EGL_BAD_ATTRIBUTE, EGL_BAD_DISPLAY, EGL_BAD_ACCESS, EGL_BAD_ALLOC);
            ok(0) // EGL_NO_CONTEXT: nothing was ever made current
        }
        "eglGetCurrentSurface" => ok(0), // EGL_NO_SURFACE
        "eglMakeCurrent" => {
            raise(libc, EGL_BAD_ACCESS);
            boolean(false)
        }
        "eglQuerySurface" => {
            raise(libc, EGL_BAD_SURFACE);
            boolean(false)
        }
        "eglSurfaceAttrib" => {
            raise(libc, EGL_BAD_SURFACE);
            boolean(false)
        }
        "eglSwapBuffers" => {
            raise(libc, EGL_BAD_NATIVE_WINDOW); // no presentation path exists
            boolean(false)
        }
        "eglSwapInterval" => {
            raise(libc, EGL_BAD_SURFACE);
            boolean(false)
        }
        _ => Err(format!("egl_api symbol {name} has no implementation")),
    }
}


/// GuestMemory with a configured heap, as the production linker sets up.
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
        use crate::arm64_guest::Arm64AbiValue;
        let args = || vec![Arm64AbiValue::Integer(0)];
        let first = call("eglGetDisplay", &args(), &mut memory, &libc).unwrap();
        let second = call("eglGetDisplay", &args(), &mut memory, &libc).unwrap();
        assert!(matches!((&first, &second), (Ret::Int(a), Ret::Int(b)) if a == b));
        assert!(!matches!(first, Ret::Int(0)));
        // eglInitialize fails and latches EGL_NOT_INITIALIZED into eglGetError.
        call("eglInitialize", &[Arm64AbiValue::Integer(0), Arm64AbiValue::Integer(0), Arm64AbiValue::Integer(0)], &mut memory, &libc).unwrap();
        let error = call("eglGetError", &[], &mut memory, &libc).unwrap();
        assert_eq!(matches!(error, Ret::Int(code) if code == EGL_NOT_INITIALIZED as u64), true);
        // The next read reports EGL_SUCCESS again, like a real implementation.
        let next = call("eglGetError", &[], &mut memory, &libc).unwrap();
        assert_eq!(matches!(next, Ret::Int(code) if code == EGL_SUCCESS as u64), true);
    }
}
