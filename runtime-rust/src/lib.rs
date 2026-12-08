// Stride Android Compatibility Runtime Core

pub mod bionic;
pub mod canvas;
pub mod diagnostics;
pub mod exceptions;
pub mod framework;
pub mod gl;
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
pub mod types;

pub use bionic::BionicEnvironment;
pub use diagnostics::RuntimeDiagnostics;
pub use framework::AndroidRuntime;
pub use gl::OpenGlEsEngine;
use heap::ManagedHeap;
pub use loader::AppClassLoader;
pub use package::{ObbFile, XapkBundle};
pub use telemetry::PerformanceTelemetry;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stride_core_smoke() {
        let mut runtime = AndroidRuntime::new();
        assert!(runtime.is_initialized());
    }
}
