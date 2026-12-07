use std::path::{Path, PathBuf};
use std::fs;
use crate::classes::ClassInventory;
use crate::hierarchy::ClassHierarchy;
use crate::interpreter::ArtVm;
use crate::heap::ManagedHeap;
use crate::jni::JniEnv;
use crate::framework::{AndroidRuntime, LaunchReport, ActivityLifecycleState};

pub struct LauncherConfig {
    pub apk_path: PathBuf,
    pub work_dir: PathBuf,
}

pub struct ApkLauncher {
    config: LauncherConfig,
}

impl ApkLauncher {
    pub fn new(config: LauncherConfig) -> Self {
        Self { config }
    }

    pub fn inspect_package(&self) -> Result<LaunchReport, String> {
        let path = &self.config.apk_path;
        if !path.exists() {
            return Err(format!("APK path does not exist: {:?}", path));
        }
        if path.extension().map_or(false, |ext| ext.eq_ignore_ascii_case("xapk")
            || ext.eq_ignore_ascii_case("apks")
            || ext.eq_ignore_ascii_case("apkm")) {
            let _ = fs::read(path).map_err(|e| e.to_string())?;
        }
        let mut runtime = AndroidRuntime::new();
        runtime.launch(&self.config.apk_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_launcher_config_missing_path() {
        let config = LauncherConfig {
            apk_path: PathBuf::from("nonexistent_stride_test_apk.apk"),
            work_dir: PathBuf::from("/tmp"),
        };
        let launcher = ApkLauncher::new(config);
        let res = launcher.inspect_package();
        assert!(res.is_err());
    }
}
