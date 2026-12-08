use crate::axml::parse_axml;
use crate::classes::ClassInventory;
use crate::framework::{
    ActivityLifecycleState, AssetManager, Bundle, Intent, PackageManager, Resources,
    SharedPreferences,
};
use crate::graphics::{AudioTrack, DisplayMetrics, InputQueue, KeyEvent, MotionEvent, Surface};
use crate::heap::ManagedHeap;
use crate::jni::JniEnv;
use crate::loader::AppClassLoader;
use crate::sync::MonitorManager;
use crate::gl::OpenGlEsEngine;
use crate::bionic::BionicEnvironment;
use crate::service_manager::ServiceManager;
use crate::activity_manager::ActivityManager;
use crate::diagnostics::RuntimeDiagnostics;
use std::sync::Arc;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LaunchReport {
    pub package_name: String,
    pub main_activity: String,
    pub dex_count: usize,
    pub class_count: usize,
    pub method_count: usize,
    pub lifecycle_state: String,
    pub heap_allocated_bytes: usize,
    pub missing_apis_count: usize,
    pub warnings: Vec<String>,
}

pub struct AndroidRuntime {
    pub heap: ManagedHeap,
    pub sync: MonitorManager,
    pub class_loader: AppClassLoader,
    pub jni: JniEnv,
    pub resources: Resources,
    pub asset_manager: AssetManager,
    pub package_manager: PackageManager,
    pub prefs: SharedPreferences,
    pub display_metrics: DisplayMetrics,
    pub surface: Surface,
    pub input_queue: InputQueue,
    pub audio_track: AudioTrack,
    pub lifecycle_state: ActivityLifecycleState,
    pub gl_engine: OpenGlEsEngine,
    pub bionic: BionicEnvironment,
    pub service_manager: ServiceManager,
    pub activity_manager: ActivityManager,
    pub diagnostics: RuntimeDiagnostics,
    pub package_name: String,
    pub main_activity: String,
}

impl AndroidRuntime {
    pub fn new() -> Self {
        Self {
            heap: ManagedHeap::new(1024 * 1024),
            sync: MonitorManager::new(),
            class_loader: AppClassLoader::new(),
            jni: JniEnv::new(),
            resources: Resources::new(),
            asset_manager: AssetManager::new(),
            package_manager: PackageManager::new(),
            prefs: SharedPreferences::new(),
            display_metrics: DisplayMetrics::default(),
            surface: Surface::new(1080, 1920),
            input_queue: InputQueue::new(),
            audio_track: AudioTrack::new(44100),
            lifecycle_state: ActivityLifecycleState::Created,
            gl_engine: OpenGlEsEngine::new(1080, 1920),
            bionic: BionicEnvironment::new(),
            service_manager: ServiceManager::new(),
            activity_manager: ActivityManager::new(),
            diagnostics: RuntimeDiagnostics::new(),
            package_name: String::new(),
            main_activity: String::new(),
        }
    }

    pub fn load_dex_bytes(&mut self, dex_data: &[u8]) -> Result<(), String> {
        self.class_loader.load_dex(dex_data)
    }

    pub fn load_native_library(&mut self, name: &str, image: &[u8]) -> Result<(), String> {
        self.bionic.load_library(name, image)
    }

    pub fn parse_manifest(&mut self, axml_data: &[u8]) -> Result<(), String> {
        let document = parse_axml(axml_data).map_err(|e| format!("AXML parse error: {:?}", e))?;
        self.package_name = document.package_name;
        self.main_activity = document.main_activity;
        Ok()
    }

    pub fn launch(&mut self) -> Result<LaunchReport, String> {
        if self.main_activity.is_empty() {
            self.main_activity = "com.stride.default.MainActivity".to_string();
        }
        if self.package_name.is_empty() {
            self.package_name = "com.stride.default".to_string();
        }

        self.lifecycle_state = ActivityLifecycleState::Created;
        self.lifecycle_state = ActivityLifecycleState::Started;
        self.lifecycle_state = ActivityLifecycleState::Resumed;

        let total_classes = self.class_loader.inventory.classes.len();
        let total_methods = self.class_loader.inventory.methods.len();
        let total_dex = self.class_loader.inventory.dex_count;

        Ok(LaunchReport {
            package_name: self.package_name.clone(),
            main_activity: self.main_activity.clone(),
            dex_count: total_dex,
            class_count: total_classes,
            method_count: total_methods,
            lifecycle_state: format!("{:?}", self.lifecycle_state),
            heap_allocated_bytes: self.heap.allocated_bytes(),
            missing_apis_count: self.diagnostics.missing_apis_count(),
            warnings: self.diagnostics.warnings.clone(),
        })
    }

    pub fn dispatch_touch(&mut self, event: MotionEvent) {
        self.input_queue.push_motion(event);
    }

    pub fn dispatch_key(&mut self, event: KeyEvent) {
        self.input_queue.push_key(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_runtime_launch_defaults() {
        let mut rt = AndroidRuntime::new();
        let report = rt.launch().unwrap();
        assert_eq!(report.package_name, "com.stride.default");
        assert_eq!(report.lifecycle_state, "Resumed");
    }
}
