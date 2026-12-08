// Stride Autonomous Runtime - Phase 51 Authoritative Core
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
pub mod service_manager;
pub mod sync;
pub mod telemetry;
pub mod types;

pub use launcher::AndroidRuntime;
pub use telemetry::PerformanceTelemetry;
