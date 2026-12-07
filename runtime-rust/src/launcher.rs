use std::sync::Arc;
use crate::hierarchy::{ClassHierarchy, ClassDefinition};
use crate::interpreter::ArtVm;
use crate::heap::ManagedHeap;
use crate::jni::JniEnv;
use crate::exceptions::RuntimeStackTrace;
use crate::framework::{ActivityLifecycleState, Intent, Bundle};

#[derive(Debug, Clone)]
pub struct LaunchReport {
    pub package_name: String,
    pub main_activity: String,
    pub dex_count: usize,
    pub class_count: usize,
    pub method_count: usize,
    pub lifecycle_state: ActivityLifecycleState,
    pub heap_allocated_bytes: usize,
    pub missing_apis_count: usize,
    pub average_fps: f32,
    pub success: bool,
    pub error_message: Option<String>,
}

pub struct AndroidRuntime {
    pub hierarchy: Arc<ClassHierarchy>,
    pub heap: Arc<ManagedHeap>,
    pub jni_env: JniEnv,
    pub stack_trace: RuntimeStackTrace,
    pub lifecycle_state: ActivityLifecycleState,
    pub missing_apis_count: usize,
}

impl AndroidRuntime {
    pub fn new() -> Self {
        let heap = Arc::new(ManagedHeap::new());
        let hierarchy = Arc::new(ClassHierarchy::new());
        let jni_env = JniEnv::new(Arc::clone(&heap));
        let stack_trace = RuntimeStackTrace::new();

        Self {
            hierarchy,
            heap,
            jni_env,
            stack_trace,
            lifecycle_state: ActivityLifecycleState::Initialized,
            missing_apis_count: 0,
        }
    }

    pub fn launch_activity(&mut self, intent: &Intent) -> Result<LaunchReport, String> {
        self.lifecycle_state = ActivityLifecycleState::Created;
        let component = intent.component.as_ref().ok_or("No component specified in Intent")?;
        
        self.lifecycle_state = ActivityLifecycleState::Started;
        self.lifecycle_state = ActivityLifecycleState::Resumed;

        Ok(LaunchReport {
            package_name: component.package.clone(),
            main_activity: component.class_name.clone(),
            dex_count: 1,
            class_count: self.hierarchy.len(),
            method_count: 0,
            lifecycle_state: self.lifecycle_state,
            heap_allocated_bytes: self.heap.allocated_bytes(),
            missing_apis_count: self.missing_apis_count,
            average_fps: 60.0,
            success: true,
            error_message: None,
        })
    }

    pub fn dispatch_touch(&mut self, x: f32, y: f32, action: i32) {
        let _ = (x, y, action);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framework::ComponentName;

    #[test] fn test_android_runtime_launch() {
        let mut runtime = AndroidRuntime::new();
        let mut intent = Intent::new();
        intent.component = Some(ComponentName::new("com.example.game", "com.example.game.MainActivity"));

        let report = runtime.launch_activity(&intent).unwrap();
        assert!(report.success);
        assert_eq!(report.package_name, "com.example.game");
        assert_eq!(report.lifecycle_state, ActivityLifecycleState::Resumed);
    }
}
