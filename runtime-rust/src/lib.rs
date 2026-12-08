// Stride runtime library root
// Phase 29: Real-device JIT integration & APK validation support.

pub mod bionic;
pub mod canvas;
pub mod diagnostics;
pub mod exceptions;
pub mod framework;
pub mod graphics;
pub mod heap;
pub mod hierarchy;
pub mod interpreter;
pub mod jni;
pub mod launcher;
pub mod loader;
pub mod package;
pub mod service_manager;
pub mod sync;
pub mod telemetry;

pub use launcher::{AndroidRuntime, LaunchReport, RuntimeStackTrace};

#[no_mangle]
pub extern "C" fn stride_runtime_version() -> u32 {
    29000
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_runtime_version() {
        assert_eq!(stride_runtime_version(), 29000);
    }
}
