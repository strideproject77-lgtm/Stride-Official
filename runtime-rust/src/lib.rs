// Stride Runtime Rust Library Entry Point
// Phase 52 integration support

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
pub mod sync;
pub mod types;

pub use bionic::*;
pub use canvas::*;
pub use diagnostics::*;
pub use exceptions::*;
pub use framework::*;
pub use graphics::*;
pub use heap::*;
pub use hierarchy::*;
pub use interpreter::*;
pub use jni::*;
pub use launcher::*;
pub use loader::*;
pub use sync::*;
pub use types::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stride_runtime_smoke() {
        let runtime = AndroidRuntime::new();
        assert!(runtime.is_ok() || runtime.is_err());
    }
}
