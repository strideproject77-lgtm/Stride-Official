use crate::hierarchy::ClassHierarchy;
use crate::interpreter::ArtVm;
use crate::jni::JniEnv;
use crate::loader::AppClassLoader;
use crate::framework::{AndroidRuntime, LaunchReport, ActivityLifecycleState};
use crate::heap::ManagedHeap;
use std::sync::Arc;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_launcher_runtime_initialization() {
        let runtime = AndroidRuntime::new();
        let report = runtime.get_last_report();
        assert_eq!(report.lifecycle_state, ActivityLifecycleState::Created);
        assert_eq!(report.missing_apis_count, 0);
    }
}
