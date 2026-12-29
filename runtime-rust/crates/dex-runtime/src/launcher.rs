//! APK Application Launcher and Runtime Execution Coordinator.
//!
//! Integrates Manifest parsing, Multi-DEX loading, runtime initialization,
//! class linking, Activity lifecycle startup, and actual bytecode execution.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use stride_axml::parse_manifest;
use crate::loader::AppClassLoader;
use crate::hierarchy::ClassHierarchy;
use crate::heap::ManagedHeap;
use crate::sync::MonitorTable;
use crate::jni::JniNativeRegistry;
use crate::framework::{AndroidEnvironment, ActivityLifecycleState, Intent, PackageInfo, ActivityInfo, ServiceInfo};
use crate::graphics::{Surface, InputQueue, DisplayMetrics, ScreenOrientation, ACTION_DOWN, ACTION_UP, ACTION_MOVE, ACTION_CANCEL};
use crate::interpreter::{ArtVm, ExecutionStopReason};
use crate::types::Value;
use crate::diagnostics::{RuntimeDiagnostics, DiagnosticSeverity};
use crate::bionic::NativeLinker;
use crate::gl::OpenGlEsEngine;
use crate::activity_manager::ActivityManager;
use crate::service_manager::ServiceManager;
use crate::telemetry::PerformanceTelemetry;
use crate::canvas::{Canvas, Paint, PaintStyle, RectF};
use crate::resources::ResourceCatalog;
use crate::unity::UnityPlayerBridge;
use crate::cocos2dx::Cocos2dxEngineBridge;
use crate::audio::AudioSession;
use crate::handler::{LooperCoordinator, RunnableQueue};
use crate::native_activity::NativeActivityLauncher;
use crate::native_execution::{NativeExecutionError, NativeGuestImage, NativeGuestProcess, NativeLibraryStage};
use crate::arm64_guest::Arm64Cpu;

/// Maps Android ActivityInfo.screenOrientation constants to the virtual display.
/// Sensor/user modes remain device-driven and do not force a fixed orientation.
fn android_screen_orientation(value: i32) -> Option<ScreenOrientation> {
    match value {
        0 | 6 | 8 | 11 => Some(ScreenOrientation::Landscape),
        1 | 7 | 9 | 12 => Some(ScreenOrientation::Portrait),
        _ => None,
    }
}

/// Diagnostic execution report returned after launching an APK.
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchReport {
    pub package_name: String,
    pub launcher_activity: String,
    pub lifecycle_state: ActivityLifecycleState,
    pub total_classes_loaded: usize,
    pub instructions_executed: usize,
    pub status: LaunchStatus,
    pub diagnostics_summary: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LaunchStatus {
    /// Launcher lifecycle callbacks completed, but no persistent guest loop is active yet.
    LifecycleReady,
    FinishedNormally,
    UncaughtException { class: String, message: Option<String> },
    ActivityNotFound(String),
    ManifestError(String),
}

/// DEX→native bridge: executes app-declared native methods inside the shared
/// native process. Resolution order: RegisterNatives bindings from JNI_OnLoad,
/// then JNI-mangled exports (`Java_...`). String arguments are registered with
/// the guest JNI boundary so native GetStringUTFChars serves them; object
/// arguments pass their managed heap ids (the boundary's object_classes map is
/// kept in sync so GetObjectClass resolves). Floating-point arguments are also
/// placed in v0..v7 as AAPCS64 requires (integer/pointer slots get a zero
/// placeholder); results come back from x0 (integers/pointers) or v0 (floats).
pub struct DexNativeBridge<'a> {
    process: &'a mut NativeGuestProcess,
    cpu: &'a mut Arm64Cpu,
    instruction_budget: u64,
}

impl DexNativeBridge<'_> {
    /// Split a prototype's parameter list into individual descriptors
    /// ("Ljava/lang/String;", "[I", "J", ...).
    fn parse_parameter_descriptors(prototype: &str) -> Vec<String> {
        let Some((parameters, _)) = prototype.split_once('(').and_then(|(_, rest)| rest.split_once(')')) else {
            return Vec::new();
        };
        let mut descriptors = Vec::new();
        let mut chars = parameters.chars().peekable();
        while let Some(first) = chars.next() {
            let mut descriptor = String::new();
            descriptor.push(first);
            match first {
                'L' => { for ch in chars.by_ref() { descriptor.push(ch); if ch == ';' { break; } } }
                '[' => {
                    while matches!(chars.peek(), Some('[')) { descriptor.push(chars.next().unwrap()); }
                    if let Some(component) = chars.next() {
                        descriptor.push(component);
                        if component == 'L' {
                            for ch in chars.by_ref() { descriptor.push(ch); if ch == ';' { break; } }
                        }
                    }
                }
                _ => {}
            }
            descriptors.push(descriptor);
        }
        descriptors
    }
}

impl<'a> crate::interpreter::GuestNativeBridge for DexNativeBridge<'a> {
    fn invoke(
        &mut self,
        class: &str,
        name: &str,
        prototype: &str,
        is_static: bool,
        arguments: &[Value],
        heap: &mut crate::heap::ManagedHeap,
    ) -> Result<Option<Value>, String> {
        let target = self.process.resolve_registered_native(class, name, prototype)
            .or_else(|| {
                NativeGuestImage::jni_export_candidates(class, name, prototype).iter()
                    .find_map(|candidate| self.process.module_exports.values()
                        .find_map(|exports| exports.get(candidate).copied()))
            });
        let target = match target { Some(target) => target, None => return Ok(None) };
        let layout = self.process.jni_state.layout
            .ok_or_else(|| "guest JNI boundary is not installed".to_owned())?;
        let env = layout.env_struct();
        let class_handle = self.process.jni_state.adopt_class(class.to_owned());
        let descriptors = Self::parse_parameter_descriptors(prototype);
        // The invoke's argument list carries the receiver first for instance calls.
        let values: &[Value] = if is_static || arguments.is_empty() { arguments } else { &arguments[1..] };
        if values.len() != descriptors.len() {
            return Err(format!(
                "argument count {} does not match prototype {} ({} parameters)",
                values.len(), prototype, descriptors.len()
            ));
        }
        let mut abi_arguments = vec![env, class_handle];
        let mut float_index = 0usize;
        for (descriptor, value) in descriptors.iter().zip(values.iter()) {
            match value {
                Value::Object(id) if *id != 0 => {
                    if descriptor == "Ljava/lang/String;" {
                        let contents = heap.get_string(*id)
                            .map_err(|error| format!("string argument lookup failed: {error:?}"))?.to_owned();
                        let handle = self.process.jni_state.adopt_string(contents);
                        abi_arguments.push(handle);
                    } else {
                        if let Ok(object) = heap.get(*id) {
                            self.process.jni_state.object_classes.insert(*id, object.class_descriptor().to_owned());
                        }
                        abi_arguments.push(u64::from(*id));
                    }
                }
                Value::Object(_) | Value::Null => abi_arguments.push(0),
                Value::Int(value) => abi_arguments.push(*value as i64 as u64),
                Value::Long(value) => abi_arguments.push(*value as u64),
                Value::Float(value) => {
                    self.cpu.v[float_index] = u64::from(value.to_bits()) as u128;
                    float_index += 1;
                    abi_arguments.push(0);
                }
                Value::Double(value) => {
                    self.cpu.v[float_index] = value.to_bits() as u128;
                    float_index += 1;
                    abi_arguments.push(0);
                }
            }
        }
        let report = self.process.run_address(target, &abi_arguments, self.cpu, self.instruction_budget)
            .map_err(|error| {
                let fault = self.process.memory.peek_fault()
                    .map(|detail| format!(" | guest fault: {}", detail))
                    .unwrap_or_default();
                let mut classes: std::collections::HashSet<&String> = std::collections::HashSet::new();
                let mut methods = 0usize;
                for (class, _, _) in self.process.jni_state.registered_natives.keys() {
                    classes.insert(class);
                    methods += 1;
                }
                format!("native execution failed: {error:?}{} | registered_natives: {} methods over {} classes", fault, methods, classes.len())
            })?;
        let returns = prototype.rsplit(')').next().unwrap_or("V");
        let value = match returns {
            "V" => Value::Null,
            "Z" | "B" => Value::Int(self.cpu.x[0] as u8 as i32),
            "C" | "S" | "I" => Value::Int(self.cpu.x[0] as u32 as i32),
            "J" => Value::Long(self.cpu.x[0] as i64),
            "F" => Value::Float(f32::from_bits(self.cpu.v[0] as u32)),
            "D" => Value::Double(f64::from_bits(self.cpu.v[0] as u64)),
            _ => Value::Object(self.cpu.x[0] as u32),
        };
        let _ = report;
        Ok(Some(value))
    }
}

/// The runtime instance managing the lifecycle of an executed Android APK.
pub struct AndroidRuntime {
    pub class_loader: AppClassLoader,
    pub heap: ManagedHeap,
    pub hierarchy: ClassHierarchy,
    pub monitors: MonitorTable,
    /// App-owned static field storage shared by every interpreter invocation in this session.
    pub static_fields: HashMap<(String, String), crate::types::Value>,
    /// Preference values shared by Activity instances for this guest process.
    pub shared_preferences_store: crate::shared_prefs::PreferenceStore,
    /// Pending changes staged by each guest SharedPreferences.Editor.
    pub shared_preferences_editors: crate::shared_prefs::EditorStore,
    /// Package-private directory backing guest SharedPreferences.
    pub shared_preferences_dir: crate::shared_prefs::PreferenceDir,
    pub storage_root: crate::sandbox_fs::StorageRoot,
    /// Shared parsed resource catalog visible to guest Resources JNI calls.
    pub shared_resource_catalog: crate::resource_jni::SharedResourceCatalog,
    shared_assets: crate::resource_api::SharedAssets,
    pub jni: JniNativeRegistry,
    pub environment: AndroidEnvironment,
    pub surface: Surface,
    pub input_queue: Arc<InputQueue>,
    /// Latest event-to-guest-callback-and-render latency for the current input pump.
    pub last_touch_processing_ms: Option<f32>,
    /// Successful guest OpenGL swaps; host display ticks never increment this counter.
    pub guest_frame_count: u64,
    /// Successful managed Canvas onDraw presentations (e.g. 2048).
    pub managed_frame_count: u64,
    pub last_managed_frame_at: Option<std::time::Instant>,
    pub last_guest_swap_at: Option<std::time::Instant>,
    pub display_metrics: DisplayMetrics,
    pub active_activity_obj: Option<u32>,
    pub active_activity_class: Option<String>,
    /// Prevents duplicate guest onPause delivery during runtime teardown.
    pub teardown_lifecycle_dispatched: bool,
    /// Ensures the first managed-view render emits one non-sensitive text-pipeline summary.
    pub initial_render_summary_recorded: bool,
    /// Last laid-out managed View bounds, in guest-surface pixels, used for hit testing.
    pub rendered_view_bounds: Vec<(u32, RectF)>,
    /// View-tree handle list backing `rendered_view_bounds`, for damage-skip
    /// equality checks that must not pass across a different tree.
    rendered_view_tree: Vec<u32>,
    /// Hashed widget state of each view in `rendered_view_tree` at the last
    /// rasterization. A frame whose snapshot matches did not change any pixel.
    widget_tree_snapshot: Vec<u64>,
    /// Set once the first render populated the snapshot; a first render always
    /// rasterizes.
    widget_tree_valid: bool,
    /// When the guest surface was last redrawn; idle frames reuse it.
    last_surface_render: Option<std::time::Instant>,
    /// Views that have received their initial WindowInsets callback.
    pub window_insets_dispatched: HashSet<u32>,
    /// View retained for the complete Android touch sequence, including swipes outside its bounds.
    pub active_touch_view: Option<u32>,
    /// Click candidate retained only for Android click-listener release matching.
    pub pressed_view: Option<u32>,
    /// EditText currently selected by the guest touch surface for native keyboard input.
    pub focused_edit_text: Option<u32>,
    pub diagnostics: Arc<RuntimeDiagnostics>,
    pub native_linker: NativeLinker,
    /// True after finish_native_loading has finalized native materialization
    /// once (shared process built or fallback chosen, staging images possibly
    /// released). A second call is a no-op so released staging buffers can
    /// never be re-read.
    native_loading_finalized: bool,
    /// Blocker count recorded by the last finished native loading pass; returned
    /// again for idempotent repeat calls.
    last_native_loading_blockers: usize,
    /// Libraries whose dependencies, relocations, constructors, and JNI_OnLoad passed.
    native_library_ready: Arc<Mutex<HashSet<String>>>,
    pub gl_engine: OpenGlEsEngine,
    pub activity_manager: ActivityManager,
    /// Guest Activity launches queued by JNI callbacks until the runtime pump handles them.
    pub pending_intent_queue: Arc<Mutex<VecDeque<Intent>>>,
    /// Guest Activity.finish() requests queued for safe processing outside JNI callbacks.
    pub pending_finish_requested: Arc<Mutex<bool>>,
    pub service_manager: ServiceManager,
    pub telemetry: PerformanceTelemetry,
    pub resources: ResourceCatalog,
    pub image_assets: std::collections::HashMap<u32,(u32,u32,Vec<u32>)>,
    /// Unity engine bridge for Unity IL2CPP applications.
    pub unity_bridge: UnityPlayerBridge,
    /// Cocos2d-x engine bridge for Cocos2dxActivity/Cocos2dxRenderer (Hill Climb Racing).
    pub cocos2dx_bridge: Cocos2dxEngineBridge,
    /// Audio session coordinating SoundPool and MediaPlayer subsystems.
    pub audio_session: AudioSession,
    /// Android Handler/Looper/MessageQueue scheduler.
    pub looper_coordinator: LooperCoordinator,
    /// Guest Handler.post()/postDelayed() callbacks dispatched on the frame pump.
    pub pending_runnables: RunnableQueue,
    /// NativeActivity launch pipeline for Unity and C++ apps.
    pub native_activity_launcher: NativeActivityLauncher,
    /// Legacy per-library execution views retained as a guarded fallback when
    /// the complete dependency graph cannot be assembled into one process.
    pub native_images: HashMap<String, Arc<Mutex<NativeGuestImage>>>,
    /// Process-wide native address space used when the complete ARM64 dependency
    /// graph has resolved successfully.
    pub native_process: Option<NativeGuestProcess>,
    /// Raw DEX bytes kept only until the launch-time preflight has scanned them.
    preflight_dex: Vec<Vec<u8>>,
    preflight_dex_bytes: usize,
    /// Guest CPU used for native constructors and entry points.
    pub native_cpu: Arm64Cpu,
    /// Interpreter dispatch caches carried between the short-lived ArtVm
    /// instances this runtime creates for every guest callback (touch events,
    /// lifecycle calls, runnables). Cache keys are stable across instances,
    /// so a warm cache from one frame speeds up every later frame.
    pub dispatch_caches: crate::interpreter::DispatchCaches,
    /// The application's raw AndroidManifest.xml bytes, kept so any later
    /// Activity launched through startActivity can resolve its own declared
    /// android:theme (activities may each override the application theme).
    manifest_bytes: Vec<u8>,
}

const PREFLIGHT_DEX_BUDGET_BYTES: usize = 32 * 1024 * 1024;

impl AndroidRuntime {
    /// Adds one package-backed native library to the process linker. ELF segments
    /// are materialized and dependency/relocation metadata is retained, but guest
    /// instructions and JNI_OnLoad are not invoked until the CPU/JNI execution
    /// bridge is available.
    pub fn load_native_library(&mut self, soname: &str, elf_bytes: &[u8]) -> Result<(), String> {
        let (architecture, image_size, relocation_count, has_jni_onload, jni_onload_address, dependency_count) = {
            let module = match self.native_linker.load_library(soname, elf_bytes) {
                Ok(module) => module,
                Err(error) => {
                    self.diagnostics.record_detailed(
                        DiagnosticSeverity::RuntimeError,
                        "NativeLinker",
                        "NATIVE_LIBRARY_LOAD_FAILED",
                        "Native shared library could not be materialized",
                        Some(&format!("{}: {}", soname, error)),
                        Some("Check ELF class, ABI, PT_LOAD bounds, dynamic tables and native image size"),
                    );
                    return Err(error);
                }
            };
            (
                format!("{:?}", module.architecture),
                module.mapped_image.len(),
                module.relocations.len(),
                module.has_jni_onload,
                module.jni_onload_address,
                module.needed_libraries.len(),
            )
        };
        self.diagnostics.record_detailed(
            DiagnosticSeverity::Info,
            "NativeLinker",
            "NATIVE_IMAGE_MATERIALIZED",
            &format!(
                "Materialized {} ({}, {} bytes, {} relocations, {} dependencies)",
                soname, architecture, image_size, relocation_count, dependency_count
            ),
            Some(&format!("JNI_OnLoad present: {}; address: {:?}", has_jni_onload, jni_onload_address)),
            Some("Resolve every reported dependency and apply supported relocations before native entry-point execution"),
        );
        Ok(())
    }

    /// Adds one APK assets/ entry to the guest Android AssetManager.
    /// Paths are stored relative to assets/ and reject traversal or absolute forms.
    pub fn add_package_asset(&mut self, path: &str, data: &[u8]) -> Result<(), String> {
        let normalized = path;
        if normalized.is_empty() || normalized.starts_with('/')
            || normalized.contains('\\')
            || normalized.split('/').any(|part| part.is_empty() || part == "." || part == "..")
            || normalized.as_bytes().contains(&0)
        {
            return Err("invalid Android asset path".into());
        }
        const MAX_ASSET_BYTES: usize = 64 * 1024 * 1024;
        const MAX_TOTAL_ASSET_BYTES: usize = 256 * 1024 * 1024;
        if data.len() > MAX_ASSET_BYTES {
            return Err("Android asset exceeds the per-file memory limit".into());
        }
        let existing_total = self.environment.assets.assets.values().try_fold(0usize, |total, asset| {
            total.checked_add(asset.len())
        }).ok_or("Android asset store size overflow")?;
        let replaced_size = self.environment.assets.assets.get(normalized).map(|asset| asset.len()).unwrap_or(0);
        let updated_total = existing_total.checked_sub(replaced_size)
            .and_then(|total| total.checked_add(data.len()))
            .filter(|total| *total <= MAX_TOTAL_ASSET_BYTES)
            .ok_or("Android asset store exceeds the package memory limit")?;
        let _ = updated_total;
        // The native, renderer and guest-Java views share one copy of the bytes.
        let bytes: Arc<[u8]> = data.into();
        self.native_linker.bionic.add_shared_package_asset(normalized, bytes.clone())?;
        self.shared_assets.lock().map_err(|_| "asset store lock poisoned")?
            .insert(normalized.to_owned(), bytes.clone());
        self.environment.assets.assets.insert(normalized.to_owned(), bytes);
        Ok(())
    }

    /// Call once after every package .so has been offered to the linker, so
    /// dependencies loaded later in archive order are not reported as missing.
    /// The call is idempotent: native staging images may have been released
    /// after the shared process was built, so a second call returns the
    /// previous blocker count instead of rebuilding from freed buffers.
    pub fn finish_native_loading(&mut self) -> usize {
        if self.native_loading_finalized {
            self.diagnostics.record_detailed(
                DiagnosticSeverity::Info, "NativeLinker", "NATIVE_LOADING_ALREADY_FINALIZED",
                "finish_native_loading called again after native materialization completed",
                None,
                Some("The second call is ignored; the shared native process and diagnostics from the first call remain authoritative"),
            );
            return self.last_native_loading_blockers;
        }
        if let Ok(mut ready) = self.native_library_ready.lock() {
            ready.clear();
        }
        let relocation_issues = self.native_linker.apply_relocations();
        if !relocation_issues.is_empty() {
            self.diagnostics.record_detailed(
                DiagnosticSeverity::MissingApi, "NativeLinker", "NATIVE_RELOCATIONS_INCOMPLETE",
                &format!("{} distinct native relocation issue(s) found; module relocation remains transactional", relocation_issues.len()),
                Some(&relocation_issues.join("\n")),
                Some("Implement the missing relocation kinds or load the required dependency libraries before native execution"),
            );
        }
        let mut module_blockers: HashMap<String, Vec<String>> = HashMap::new();
        for issue in &relocation_issues {
            if let Some((soname, detail)) = issue.split_once(": ") {
                module_blockers.entry(soname.to_owned())
                    .or_default()
                    .push(format!("unresolved relocation: {}", detail));
            }
        }

        let mut unresolved_modules = 0usize;
        for soname in &self.native_linker.loaded_order {
            let unresolved = match self.native_linker.unresolved_dependencies(soname) {
                Ok(items) => items,
                Err(error) => {
                    self.diagnostics.record_detailed(
                        DiagnosticSeverity::RuntimeError, "NativeLinker",
                        "NATIVE_DEPENDENCY_SCAN_FAILED", "Could not inspect native dependencies",
                        Some(&error), None,
                    );
                    continue;
                }
            };
            if !unresolved.is_empty() {
                unresolved_modules += 1;
                module_blockers.entry(soname.clone())
                    .or_default()
                    .push(format!("unloaded DT_NEEDED dependencies: {}", unresolved.join(", ")));
                self.diagnostics.record_detailed(
                    DiagnosticSeverity::MissingApi,
                    "NativeLinker",
                    "NATIVE_DEPENDENCIES_MISSING",
                    &format!("{} has {} unloaded DT_NEEDED dependency/dependencies", soname, unresolved.len()),
                    Some(&unresolved.join(", ")),
                    Some("Load the matching ABI libraries or provide ABI-compatible system-library implementations"),
                );
            }
        }

        // Build one process-wide guest address space only when the entire loaded
        // dependency graph is valid. Partial graphs keep the established isolated
        // image fallback; they are never mixed into a misleading shared process.
        self.native_process = None;
        if !self.native_linker.loaded_order.is_empty() {
            // Preflight: list every ARM64 encoding the interpreter cannot execute, once, up front.
            let results = crate::preflight::sweep_modules(
                self.native_linker.loaded_order.iter().filter_map(|name| self.native_linker.modules.get(name)),
                std::time::Duration::from_secs(3),
            );
            let classes: usize = results.iter().map(|(_, sweep)| sweep.classes.len()).sum();
            self.diagnostics.record_detailed(
                if classes == 0 { DiagnosticSeverity::Info } else { DiagnosticSeverity::MissingApi },
                "Preflight", "PREFLIGHT_NATIVE_INSTRUCTIONS",
                &format!("Static ARM64 sweep found {} unsupported encoding class(es) across {} module(s)", classes, results.len()),
                Some(&crate::preflight::render_instruction_sweep(&results, 12)),
                Some("Each class is an encoding the interpreter would reject if executed; implement them before expecting the owning code to run"),
            );
        }
        if !self.native_linker.loaded_order.is_empty() && module_blockers.is_empty() {
            match crate::native_process_linker::build_native_guest_process(&self.native_linker) {
                Ok(process) => {
                    // Main thread TP: every export/init/JNI_OnLoad call runs on this CPU.
                    self.native_cpu.tpidr_el0 = process.tls_tp;
                    // Approximate host residency for this guest process: module
                    // images + native stack + guest heap share one backing Vec.
                    let resident = process.resident_bytes();
                    self.diagnostics.record_detailed(
                        DiagnosticSeverity::Info,
                        "NativeExecution",
                        "SHARED_NATIVE_PROCESS_READY",
                        "Built one shared guest address space for the resolved ARM64 native dependency graph",
                        Some(&format!("modules={}; stack={:#x}..{:#x}; shared Bionic heap enabled; guest_resident_bytes={} ({:.1} MiB)",
                            self.native_linker.loaded_order.len(), process.stack_base, process.stack_top,
                            resident, resident as f64 / (1024.0 * 1024.0))),
                        Some("Native constructors and JNI_OnLoad will use this process memory; guest-callable JNI callbacks and pthread scheduling remain separately gated"),
                    );
                    self.native_process = Some(process);
                    // The process owns the mapped bytes now; drop the linker's
                    // staging copies so native images are resident exactly once
                    // (iOS jetsam counts both copies otherwise).
                    let staging = self.native_linker.release_staging_images();
                    self.diagnostics.record_detailed(
                        DiagnosticSeverity::Info,
                        "NativeExecution",
                        "NATIVE_STAGING_IMAGES_RELEASED",
                        "Dropped the linker's per-module staging images after the shared process was built",
                        Some(&format!("released_bytes={} ({:.1} MiB); remaining linker staging_bytes=0",
                            staging, staging as f64 / (1024.0 * 1024.0))),
                        Some("Native images are now resident once inside the shared guest process; the guarded per-library isolated fallback is disabled for this package"),
                    );
                }
                Err(error) => {
                    let staging = self.native_linker.staging_bytes();
                    let guest_limit = crate::arm64_guest::MAX_GUEST_MEMORY;
                    let memory_hint = match &error {
                        NativeExecutionError::GuestMemory(crate::arm64_guest::Arm64Error::MemoryLimit) => format!(
                            "GuestMemory(MemoryLimit): the process would need more than the {} byte guest budget; staging images total {} bytes",
                            guest_limit, staging
                        ),
                        other => format!("{:?}", other),
                    };
                    self.diagnostics.record_detailed(
                        DiagnosticSeverity::RuntimeError,
                        "NativeExecution",
                        "SHARED_NATIVE_PROCESS_BUILD_FAILED",
                        "Could not assemble the complete native dependency graph into one process",
                        Some(&format!("{} | module staging total {} bytes; guest budget {} bytes",
                            memory_hint, staging, guest_limit)),
                        Some("The runtime will retain the guarded per-library fallback; cross-DSO execution is not enabled for this package"),
                    );
                }
            }
        }

        // 1. Materialize only modules whose relocations and DT_NEEDED closure are
        // complete. A module with transactional relocation failures still contains
        // unrelocated pointers (including DT_INIT_ARRAY entries); trying to parse it
        // as executable would produce misleading secondary InvalidEntryPoint errors.
        for soname in &self.native_linker.loaded_order {
            if let Some(blockers) = module_blockers.get(soname) {
                self.diagnostics.record_detailed(
                    DiagnosticSeverity::MissingApi,
                    "NativeExecution",
                    "NATIVE_IMAGE_MATERIALIZATION_BLOCKED",
                    &format!("Skipping guest image materialization for {} because linking is incomplete", soname),
                    Some(&blockers.join("\n")),
                    Some("Resolve the module's relocation symbols and all DT_NEEDED dependencies before materialization"),
                );
                continue;
            }
            // The linker already holds one mapped copy of every module. The isolated
            // fallback would duplicate it, so very large images are not copied: on iOS the
            // second copy of a ~80 MB module is what gets Stride killed by jetsam.
            const ISOLATED_IMAGE_BUDGET_BYTES: usize = 32 * 1024 * 1024;
            if self.native_process.is_none() && !self.native_images.contains_key(soname) {
                let image_bytes = self.native_linker.modules.get(soname)
                    .map(|module| module.mapped_image.len()).unwrap_or(0);
                if image_bytes > ISOLATED_IMAGE_BUDGET_BYTES {
                    self.diagnostics.record_detailed(
                        DiagnosticSeverity::MissingApi,
                        "NativeExecution",
                        "ISOLATED_IMAGE_SKIPPED_MEMORY_BUDGET",
                        &format!("Skipping isolated guest-image copy of {} ({} bytes) to protect host memory", soname, image_bytes),
                        Some(&format!("budget={} bytes; the module stays linked but cannot run until the full dependency graph links into the shared process", ISOLATED_IMAGE_BUDGET_BYTES)),
                        Some("Resolve the remaining DT_NEEDED/relocation blockers so the shared process (which does not duplicate images) can be built"),
                    );
                    continue;
                }
                match crate::native_execution::NativeGuestImage::from_native_linker(&self.native_linker, soname) {
                    Ok(guest_image) => {
                        let stage_name = guest_image.stage.as_str();
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::Info,
                            "NativeExecution",
                            "ELF_MATERIALIZED",
                            &format!("Materialized guest image for {} (stage: {})", soname, stage_name),
                            Some(&format!("image_base={:#x}; size={}; stack_base={:#x}", guest_image.report.image_base, guest_image.report.image_size, guest_image.stack_base)),
                            None,
                        );
                        self.native_images.insert(soname.clone(), Arc::new(Mutex::new(guest_image)));
                    }
                    Err(error) => {
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::RuntimeError,
                            "NativeExecution",
                            "GUEST_IMAGE_MATERIALIZE_FAILED",
                            &format!("Failed to build guest image for {}: {:?}", soname, error),
                            None,
                            Some("Verify AArch64 architecture and page layout"),
                        );
                    }
                }
            }
        }

        // 2. Execute native startup in the shared address space. Dependency order
        // and process-owned exactly-once state are enforced by NativeGuestProcess.
        if self.native_process.is_some() {
            let loaded_order = self.native_linker.loaded_order.clone();
            let mut failed_or_blocked = HashSet::new();
            for root_soname in &loaded_order {
                let init_order = match self.native_linker.dependency_initialization_order(root_soname) {
                    Ok(order) => order,
                    Err(error) => {
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::RuntimeError, "NativeExecution",
                            "SHARED_DEPENDENCY_ORDER_FAILED",
                            &format!("Could not order shared native startup for {}: {}", root_soname, error),
                            None, None,
                        );
                        continue;
                    }
                };
                for soname in init_order {
                    if failed_or_blocked.contains(&soname) {
                        continue;
                    }
                    let failed_dependency = self.native_linker.modules.get(&soname)
                        .and_then(|module| module.needed_libraries.iter()
                            .find(|dependency| failed_or_blocked.contains(*dependency)))
                        .cloned();
                    if let Some(dependency) = failed_dependency {
                        failed_or_blocked.insert(soname.clone());
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::RuntimeError, "NativeExecution",
                            "SHARED_STARTUP_DEPENDENCY_FAILED",
                            &format!("Skipping {} because dependency {} failed native startup", soname, dependency),
                            None, None,
                        );
                        continue;
                    }
                    let process = match self.native_process.as_mut() {
                        Some(process) => process,
                        None => break,
                    };
                    // Mirror current managed statics (e.g. UnityPlayer.currentActivity)
                    // so native constructors and JNI_OnLoad read live Java values.
                    process.jni_state.refresh_managed_statics(&self.static_fields, &self.heap);
                    match process.run_initializers_for_module(&soname, &mut self.native_cpu, 100_000) {
                        Ok(reports) => self.diagnostics.record_detailed(
                            DiagnosticSeverity::Info, "NativeExecution", "SHARED_INITIALIZERS_EXECUTED",
                            &format!("Executed {} constructor(s) for {} in shared process memory", reports.len(), soname),
                            None, None,
                        ),
                        Err(error) => {
                            failed_or_blocked.insert(soname.clone());
                            let fault = process.take_guest_fault();
                            self.diagnostics.record_detailed(
                                DiagnosticSeverity::RuntimeError, "NativeExecution", "SHARED_INITIALIZER_FAILED",
                                &format!("Shared constructor execution failed for {}: {:?}{}",
                                    soname, error,
                                    fault.map(|context| format!(" | {context}")).unwrap_or_default()),
                                None, Some("Do not continue this module's JNI startup after a constructor failure"),
                            );
                            continue;
                        }
                    }

                    let has_jni_onload = process.resolve_export(&soname, "JNI_OnLoad").is_some();
                    if has_jni_onload {
                        process.jni_state.refresh_managed_statics(&self.static_fields, &self.heap);
                        match process.run_jni_onload_checked(&soname, &mut self.native_cpu, 100_000) {
                            Ok(Some((report, version))) => self.diagnostics.record_detailed(
                                DiagnosticSeverity::Info, "NativeExecution", "SHARED_JNI_ONLOAD_EXECUTED",
                                &format!("JNI_OnLoad returned supported version {:#x} for {} in shared process memory ({} instructions)",
                                    version, soname, report.instructions_executed),
                                Some("The current guest JavaVM/JNIEnv table is still a limited compatibility boundary; this does not establish full JNI callback support"),
                                None,
                            ),
                            Ok(None) => {},
                            Err(error) => {
                                failed_or_blocked.insert(soname.clone());
                                let fault = process.take_guest_fault();
                                self.diagnostics.record_detailed(
                                    DiagnosticSeverity::RuntimeError, "NativeExecution", "SHARED_JNI_ONLOAD_FAILED",
                                    &format!("Shared JNI_OnLoad failed for {}: {:?}{}",
                                        soname, error,
                                        fault.map(|context| format!(" | {context}")).unwrap_or_default()),
                                    None, Some("Verify JNI version return and the guest JNI interface calls used by this library"),
                                );
                                continue;
                            }
                        }
                    }
                    if let Ok(mut ready) = self.native_library_ready.lock() {
                        ready.insert(soname.clone());
                    }
                }
            }
        }

        // 2. Legacy isolated-image startup remains available only when the full
        // dependency graph could not be assembled into a shared process.
        {
        if self.native_process.is_none() {
            let loaded_order_clone = self.native_linker.loaded_order.clone();
            for root_soname in &loaded_order_clone {
                let init_order = match self.native_linker.dependency_initialization_order(root_soname) {
                    Ok(order) => order,
                    Err(error) => {
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::RuntimeError,
                            "NativeExecution",
                            "DEPENDENCY_ORDER_CYCLE",
                            &format!("Cyclic or malformed dependency walk for {}: {}", root_soname, error),
                            None,
                            None,
                        );
                        continue;
                    }
                };

                let mut blocked_reason = None;
                for dependency in &init_order {
                    match self.native_linker.unresolved_dependencies(dependency) {
                        Ok(missing) if !missing.is_empty() => {
                            blocked_reason = Some(format!(
                                "{} still requires unloaded dependencies: {}",
                                dependency, missing.join(", ")
                            ));
                            break;
                        }
                        Err(error) => {
                            blocked_reason = Some(format!(
                                "Could not inspect dependencies for {}: {}",
                                dependency, error
                            ));
                            break;
                        }
                        _ => {}
                    }
                    if let Some(blockers) = module_blockers.get(dependency) {
                        blocked_reason = Some(format!(
                            "{} is not link-ready:\n{}",
                            dependency, blockers.join("\n")
                        ));
                        break;
                    }
                }
                if let Some(reason) = blocked_reason {
                    self.diagnostics.record_detailed(
                        DiagnosticSeverity::MissingApi,
                        "NativeExecution",
                        "NATIVE_INITIALIZATION_BLOCKED",
                        &format!("Skipping native initialization for {} because its dependency closure is incomplete", root_soname),
                        Some(&reason),
                        Some("Resolve every dependency and relocation in this module's dependency closure"),
                    );
                    continue;
                }

                for soname in init_order {
                    if let Some(image_arc) = self.native_images.get(&soname).cloned() {
                        let mut image = match image_arc.lock() {
                            Ok(guard) => guard,
                            Err(_) => continue,
                        };

                        // Run DT_INIT and DT_INIT_ARRAY initializers
                        if !image.initializers_executed {
                            match image.run_initializers(&mut self.native_cpu, 100_000) {
                                Ok(reports) => {
                                    self.diagnostics.record_detailed(
                                        DiagnosticSeverity::Info,
                                        "NativeExecution",
                                        "INITIALIZERS_EXECUTED",
                                        &format!("Executed {} static constructor(s) for {} (stage: Initializers executed)", reports.len(), soname),
                                        None,
                                        None,
                                    );
                                }
                                Err(error) => {
                                    self.diagnostics.record_detailed(
                                        DiagnosticSeverity::RuntimeError,
                                        "NativeExecution",
                                        "INITIALIZER_FAILED",
                                        &format!("Constructor execution failed for {}: {:?}", soname, error),
                                        image.failure_reason.as_deref(),
                                        Some("Initializers must not execute repeatedly; module marked Failed"),
                                    );
                                    continue;
                                }
                            }
                        }

                        // Run JNI_OnLoad if exported
                        if image.resolve_export("JNI_OnLoad").is_some() && !image.jni_onload_executed {
                            let (java_vm, reserved) = match image.setup_guest_jni_environment() {
                                Ok(pair) => pair,
                                Err(error) => {
                                    self.diagnostics.record_detailed(
                                        DiagnosticSeverity::RuntimeError,
                                        "NativeExecution",
                                        "JNI_ENV_SETUP_FAILED",
                                        &format!("Failed to setup guest JNI environment for {}: {:?}", soname, error),
                                        None,
                                        None,
                                    );
                                    continue;
                                }
                            };

                            match image.run_jni_onload_checked(java_vm, reserved, &mut self.native_cpu, 100_000) {
                                Ok((report, version)) => {
                                    self.diagnostics.record_detailed(
                                        DiagnosticSeverity::Info,
                                        "NativeExecution",
                                        "JNI_ONLOAD_EXECUTED",
                                        &format!("JNI_OnLoad succeeded for {} (JNI version {:#x}; instructions: {})", soname, version, report.instructions_executed),
                                        None,
                                        None,
                                    );
                                }
                                Err(error) => {
                                    self.diagnostics.record_detailed(
                                        DiagnosticSeverity::RuntimeError,
                                        "NativeExecution",
                                        "JNI_ONLOAD_FAILED",
                                        &format!("JNI_OnLoad execution failed for {}: {:?}", soname, error),
                                        image.failure_reason.as_deref(),
                                        Some("Verify JNI version return and JNIEnv interface call sequences"),
                                    );
                                    continue;
                                }
                            }
                        }

                        // Preserve the native method table, but do not install a
                        // success-shaped placeholder. The current JNI boundary cannot
                        // marshal managed references/strings/arrays into guest JNIEnv
                        // handles, so invocation must fail explicitly until that bridge
                        // is implemented rather than silently returning a default value.
                        if !image.registered_natives.is_empty() {
                            let count = image.registered_natives.len();
                            self.diagnostics.record_detailed(
                                DiagnosticSeverity::MissingApi,
                                "NativeExecution",
                                "NATIVE_METHOD_DISPATCH_UNAVAILABLE",
                                &format!("Parsed {} JNI native method(s) for {}, but guest JNIEnv argument/handle dispatch is not connected", count, soname),
                                None,
                                Some("Implement managed-object to guest JNI handle marshalling before invoking these methods"),
                            );

                            for ((class_desc, method_name, proto), _) in image.registered_natives.clone() {
                                let target_class = class_desc.clone();
                                let target_method = method_name.clone();
                                let target_proto = proto.clone();
                                self.jni.register(&class_desc, &method_name, &proto, move |_env, _args| {
                                    Err(format!(
                                        "Native method {}->{}{} is registered, but guest JNI argument/handle dispatch is unavailable",
                                        target_class, target_method, target_proto
                                    ))
                                });
                            }
                        }
                        if let Ok(mut ready) = self.native_library_ready.lock() {
                            ready.insert(soname.clone());
                        }
                    }
                }
            }
        }
        }

        self.native_loading_finalized = true;
        self.last_native_loading_blockers = unresolved_modules;
        unresolved_modules
    }

    /// Execute an explicitly requested exported function in the shared process
    /// memory. Callers cannot accidentally fall back to an isolated image.
    pub fn run_shared_native_export(
        &mut self,
        soname: &str,
        symbol: &str,
        arguments: &[u64],
        instruction_budget: u64,
    ) -> Result<crate::arm64_guest::Arm64RunReport, String> {
        let process = self.native_process.as_mut()
            .ok_or_else(|| "shared native process is unavailable; dependency graph is incomplete".to_owned())?;
        if let Ok(ready) = self.native_library_ready.lock() {
            if !ready.contains(soname) {
                return Err(format!("native module {} has not completed shared startup", soname));
            }
        } else {
            return Err("native library readiness lock is poisoned".into());
        }
        // Keep native readers on current managed statics (e.g. a UnityPlayer
        // field assigned by Java between pumps).
        process.jni_state.refresh_managed_statics(&self.static_fields, &self.heap);
        let outcome = process.run_export(soname, symbol, arguments, &mut self.native_cpu, instruction_budget);
        outcome.map_err(|error| {
            // Attach the enriched fault record (pc/insn/registers/region) so a
            // failing export names the exact instruction and access, not just the
            // error variant. This is the string the session log and any on-device
            // diagnostics will show.
            let fault = self.native_process.as_ref()
                .and_then(|process| process.memory.peek_fault())
                .unwrap_or_else(|| "no fault recorded".into());
            format!("shared native export {}!{} failed: {:?} | {}", soname, symbol, error, fault)
        })
    }

    /// Parses and merges one `resources.arsc` (base or configuration split).
    pub fn load_resource_table(&mut self, data: &[u8]) -> Result<(), String> {
        let catalog = ResourceCatalog::parse(data)?;
        self.resources.merge(catalog);
        self.publish_resources()
    }

    /// Selects the guest locale (BCP-47, e.g. `en-US`) used for resource lookup.
    pub fn set_locale(&mut self, tag: &str) -> Result<(), String> {
        self.resources.set_locale(tag)?;
        self.publish_resources()
    }

    /// Shares the renderer's catalog (a cheap reference-counted clone) with JNI.
    fn publish_resources(&mut self) -> Result<(), String> {
        self.resources.set_display(crate::resources::DisplayInfo::from(&self.display_metrics));
        *self.shared_resource_catalog.lock().map_err(|_| "Resource catalog lock poisoned")? =
            self.resources.clone();
        Ok(())
    }

    pub fn set_resource_image(&mut self,id:u32,width:u32,height:u32,pixels:&[u32])->Result<(),String>{let count=(width as usize).checked_mul(height as usize).ok_or("image dimensions overflow")?;if width==0||height==0||count>16_777_216||pixels.len()!=count{return Err("invalid decoded image dimensions".into());}self.image_assets.insert(id,(width,height,pixels.to_vec()));Ok(())}

    /// Dispatches an explicit in-process Activity Intent through the runtime-owned
    /// ActivityManager, then synchronizes the visible Activity used by rendering/input.
    /// External/system package targets are rejected until package routing exists.
    pub fn dispatch_activity_intent(&mut self, mut intent: Intent) -> Result<u32, String> {
        let target_package = intent.component_package.as_deref()
            .ok_or_else(|| "Activity Intent must declare an explicit in-process package".to_string())?;
        if target_package != self.environment.package_name {
            self.diagnostics.record_detailed(
                DiagnosticSeverity::Warning, "ActivityManager", "EXTERNAL_ACTIVITY_REJECTED",
                "Activity dispatch target is outside the current guest package",
                Some(&format!("target={} current={}", target_package, self.environment.package_name)),
                Some("External/system Activity resolution is not implemented; keep dispatch within the imported APK"),
            );
            return Err(format!("External/system Activity target is not supported: {}", target_package));
        }
        let raw_class = intent.component_class.as_deref()
            .filter(|name| !name.trim().is_empty())
            .ok_or_else(|| "Activity Intent requires an explicit component class".to_string())?;
        let descriptor = if raw_class.starts_with('L') && raw_class.ends_with(';') {
            raw_class.to_owned()
        } else {
            format!("L{};", raw_class.replace('.', "/"))
        };
        intent.component_class = Some(descriptor.clone());

        self.class_loader.initialize_class(
            &descriptor, &mut self.heap, &mut self.hierarchy, &mut self.monitors,
            &mut self.jni, &mut self.static_fields, &[], Some(&self.diagnostics),
        ).map_err(|error| format!("Activity class initialization failed for {}: {}", descriptor, error))?;

        let method_map = self.class_loader.export_method_codes();
        let dex_metadata = self.class_loader.dex_inventories.first().cloned();
        let dex_strings = dex_metadata.as_ref()
            .map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
        let record_id = {
            // Resolve the target Activity's own manifest theme before dispatch so
            // AppCompat onCreate sees the right attributes; activities may each
            // override the application theme (e.g. a splash theme vs the app theme).
            let theme_override = (|| {
                let package = self.environment.package_name.clone();
                let class_name = intent.component_class.clone()
                    .map(|name| name.trim_start_matches('L').trim_end_matches(';').replace('/', "."))?;
                let root = stride_axml::parse_layout_tree(&self.manifest_bytes).ok()?;
                crate::resource_api::manifest_theme(&root, &package, Some(&class_name))
            })();
            let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
                &mut self.heap, &mut self.hierarchy, &mut self.monitors,
                &mut self.jni, &method_map, dex_strings,
            );
            vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
            if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
            vm.attach_static_fields(&mut self.static_fields);
            let dex_inventories = self.class_loader.dex_inventories.clone();
            let method_dex_indices = self.class_loader.method_dex_indices.clone();
            let method_lookup = self.class_loader.method_lookup.clone();
            vm.attach_multi_dex_metadata(&dex_inventories, &method_dex_indices);
            if let Some(inventory) = dex_metadata.as_ref() {
                vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
                vm.attach_method_resolver(&inventory.method_references, &method_lookup);
            }
            let dispatch_caches_saved_1 = vm.take_dispatch_caches();
            self.dispatch_caches = dispatch_caches_saved_1;
            self.activity_manager.start_activity(intent, &mut self.class_loader, &mut vm, theme_override)?
        };
        if let Some(top) = self.activity_manager.current_activity() {
            self.active_activity_obj = top.heap_object_ref;
            self.active_activity_class = Some(top.class_name.clone());
        }
        self.diagnostics.record_detailed(
            DiagnosticSeverity::Info, "ActivityManager", "ACTIVITY_INTENT_DISPATCHED",
            "Explicit guest Activity Intent entered the in-process task backstack",
            Some(&format!("record_id={} component={}", record_id, descriptor)),
            Some("Guest Context.startActivity JNI routing and ActivityManager task queue integrated"),
        );
        Ok(record_id)
    }

    /// Handles Back against the in-process Activity task and restores the runtime's
    /// active object/class pointers to the newly resumed top record.
    /// Drains and processes all pending activity events (startActivity, finish) requested by guest code.
    pub fn process_pending_activity_events(&mut self) -> Result<usize, String> {
        let mut processed = 0usize;

        let should_finish = {
            let mut guard = self.pending_finish_requested.lock().map_err(|e| format!("Lock poisoned: {:?}", e))?;
            let val = *guard;
            *guard = false;
            val
        };
        if should_finish {
            if self.handle_activity_back_pressed()? {
                processed += 1;
            }
        }

        let pending = {
            let mut guard = self.pending_intent_queue.lock().map_err(|e| format!("Lock poisoned: {:?}", e))?;
            guard.drain(..).collect::<Vec<_>>()
        };

        for intent in pending {
            self.activity_manager.queue_activity_launch(intent.clone());
            self.dispatch_activity_intent(intent)?;
            processed += 1;
        }

        Ok(processed)
    }

    pub fn handle_activity_back_pressed(&mut self) -> Result<bool, String> {
        let method_map = self.class_loader.export_method_codes();
        let dex_metadata = self.class_loader.dex_inventories.first().cloned();
        let dex_strings = dex_metadata.as_ref()
            .map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
        let handled = {
            let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
                &mut self.heap, &mut self.hierarchy, &mut self.monitors,
                &mut self.jni, &method_map, dex_strings,
            );
            vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
            if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
            vm.attach_static_fields(&mut self.static_fields);
            let dex_inventories = self.class_loader.dex_inventories.clone();
            let method_dex_indices = self.class_loader.method_dex_indices.clone();
            let method_lookup = self.class_loader.method_lookup.clone();
            vm.attach_multi_dex_metadata(&dex_inventories, &method_dex_indices);
            if let Some(inventory) = dex_metadata.as_ref() {
                vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
                vm.attach_method_resolver(&inventory.method_references, &method_lookup);
            }
            let dispatch_caches_saved_2 = vm.take_dispatch_caches();
            self.dispatch_caches = dispatch_caches_saved_2;
            self.activity_manager.handle_back_pressed(&mut self.class_loader, &mut vm)?
        };
        if let Some(top) = self.activity_manager.current_activity() {
            self.active_activity_obj = top.heap_object_ref;
            self.active_activity_class = Some(top.class_name.clone());
        } else {
            self.active_activity_obj = None;
            self.active_activity_class = None;
            self.rendered_view_bounds.clear();
            self.pressed_view = None;
            self.focused_edit_text = None;
        }
        self.diagnostics.record_detailed(
            DiagnosticSeverity::Info, "ActivityManager", "BACK_DISPATCH_COMPLETED",
            "Back event was applied to the in-process Activity task",
            Some(&format!("handled={} remaining={}", handled, self.activity_manager.activity_count())),
            None,
        );
        Ok(handled)
    }

    /// Attaches the Intent a home-screen launch delivers: `ACTION_MAIN` with
    /// `CATEGORY_LAUNCHER`, targeted at this package's launcher Activity.
    fn attach_launcher_intent(&mut self, activity: u32, descriptor: &str) -> Result<(), String> {
        let class_name = descriptor.trim_start_matches('L').trim_end_matches(';').replace('/', ".");
        let intent = self.heap.allocate_instance("Landroid/content/Intent;")
            .map_err(|error| format!("Intent allocation failed: {error:?}"))?;
        let mut set_text = |heap: &mut crate::heap::ManagedHeap, field: &str, value: &str| -> Result<(), String> {
            let text = heap.allocate_string(value).map_err(|error| format!("{field} allocation failed: {error:?}"))?;
            heap.set_instance_field(intent, field, Value::Object(text)).map_err(|error| format!("{field} store failed: {error:?}"))
        };
        set_text(&mut self.heap, "mAction", Intent::ACTION_MAIN)?;
        set_text(&mut self.heap, "mPackage", &self.environment.package_name.clone())?;
        set_text(&mut self.heap, "mClass", &class_name)?;
        self.heap.set_instance_field(intent, "mFlags", Value::Int(0x1000_0000)) // FLAG_ACTIVITY_NEW_TASK
            .map_err(|error| format!("flags store failed: {error:?}"))?;
        self.heap.set_instance_field(activity, "mIntent", Value::Object(intent))
            .map_err(|error| format!("mIntent store failed: {error:?}"))
    }

    /// Configure this package's private app data directory and restore saved preferences.
    /// Must be called before guest Activity launch.
    pub fn set_storage_dir(&mut self, dir: &str) -> Result<usize, String> {
        *self.storage_root.lock().map_err(|_| "storage root lock poisoned".to_owned())? =
            Some(std::path::PathBuf::from(dir));
        // Native file I/O (`open`, `mmap`, `opendir`...) is confined to the same directory.
        self.native_linker.bionic.set_sandbox(self.storage_root.clone(), &self.environment.package_name);
        let directory = std::path::PathBuf::from(dir).join("shared_prefs");
        std::fs::create_dir_all(&directory)
            .map_err(|error| format!("cannot create {}: {error}", directory.display()))?;
        let loaded = crate::shared_prefs::load_preferences_dir(&self.shared_preferences_store, &directory)?;
        *self.shared_preferences_dir.lock()
            .map_err(|_| "preference directory lock poisoned".to_owned())? = Some(directory);
        Ok(loaded)
    }

    /// Delivers guest Activity.onPause before final preference flush.
    /// Games commonly save their board state from onPause().
    pub fn dispatch_teardown_lifecycle(&mut self) -> Result<bool, String> {
        if self.teardown_lifecycle_dispatched {
            return Ok(false);
        }
        self.teardown_lifecycle_dispatched = true;
        let (Some(activity), Some(class_descriptor)) = (
            self.active_activity_obj, self.active_activity_class.clone(),
        ) else {
            return Ok(false);
        };
        let Some(method_id) = self.class_loader.find_method(
            &class_descriptor, "onPause", "()V",
        ) else {
            self.environment.transition_activity(&class_descriptor, ActivityLifecycleState::Paused);
            return Ok(false);
        };
        let method_map = self.class_loader.export_method_codes();
        let metadata = self.class_loader.dex_inventories.first().cloned();
        let strings = metadata.as_ref()
            .map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
        let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
            &mut self.heap, &mut self.hierarchy, &mut self.monitors,
            &mut self.jni, &method_map, strings,
        );
        vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
        if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
        vm.attach_static_fields(&mut self.static_fields);
        vm.attach_multi_dex_metadata(
            &self.class_loader.dex_inventories, &self.class_loader.method_dex_indices,
        );
        if let Some(inventory) = metadata.as_ref() {
            vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
            vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
        }
        let report = vm.execute_method(method_id, &[Value::Object(activity)], 250_000)
            .map_err(|error| format!("Guest Activity.onPause interpreter error: {}", error))?;
            let dispatch_caches_saved_3 = vm.take_dispatch_caches();
        drop(vm);
        match report.stop_reason {
            ExecutionStopReason::UncaughtException(exception) => {
                return Err(format!(
                    "Guest Activity.onPause threw {}: {:?}",
                    exception.class_descriptor, exception.message,
                ));
            }
            ExecutionStopReason::StepLimitExceeded => {
                return Err("Guest Activity.onPause exceeded its instruction budget".to_owned());
            }
            _ => {}
        }
        self.environment.transition_activity(&class_descriptor, ActivityLifecycleState::Paused);
        self.active_touch_view = None;
        self.pressed_view = None;
        self.focused_edit_text = None;
        self.diagnostics.record_detailed(
            DiagnosticSeverity::Info, "Lifecycle", "TEARDOWN_ONPAUSE_EXECUTED",
            "Guest Activity.onPause completed before runtime teardown",
            Some(&format!("activity={} instructions={} stop={:?}", class_descriptor, report.steps_executed, report.stop_reason)),
            None,
        );
        self.dispatch_caches = dispatch_caches_saved_3;
        Ok(true)
    }

    /// Flushes the current package's in-memory preferences before runtime teardown.
        pub fn flush_shared_preferences(&self) -> Result<usize, String> {
        let names: Vec<String> = self.shared_preferences_store.lock()
            .map_err(|_| "SharedPreferences store lock poisoned".to_owned())?
            .keys().cloned().collect();
        let mut flushed = 0;
        for name in names {
            crate::shared_prefs::flush_preference_file(
                &self.shared_preferences_store, &self.shared_preferences_dir, &name,
            )?;
            flushed += 1;
        }
        Ok(flushed)
    }

    /// Resize the guest Android display to the host's actual pixel dimensions before launch.
    /// This keeps Android DisplayMetrics, the managed Surface, and the iOS viewport on one aspect ratio.
    pub fn set_display_size(&mut self, width: u32, height: u32) -> Result<(), String> {
        let pixel_count = (width as usize).checked_mul(height as usize)
            .ok_or_else(|| "display dimensions overflow".to_owned())?;
        if width == 0 || height == 0 || pixel_count > 16_777_216 {
            return Err("display dimensions are outside the supported range".into());
        }
        self.display_metrics.width_pixels = width;
        self.display_metrics.height_pixels = height;
        self.surface.resize(width, height);
        // The EGL window surface / ANativeWindow layer must follow the display:
        // Unity's render thread sizes its EGL surface from the host window.
        crate::present::set_host_window_size(width, height);
        self.sync_display_metrics();
        Ok(())
    }

    /// Publishes the current display metrics to the shared resource catalog so
    /// guest `Resources` dimension and DisplayMetrics lookups match the surface.
    fn sync_display_metrics(&mut self) {
        // A poisoned catalog lock only affects later resource lookups, which report it.
        let _ = self.publish_resources();
    }

    /// Creates a new Android runtime environment.
    pub fn new(package_name: &str) -> Self {
        let mut jni = JniNativeRegistry::new();
        let shared_preferences_store = Arc::new(Mutex::new(HashMap::new()));
        let shared_preferences_editors: crate::shared_prefs::EditorStore = Arc::new(Mutex::new(HashMap::new()));
        let shared_preferences_dir: crate::shared_prefs::PreferenceDir = Arc::new(Mutex::new(None));
        let storage_root: crate::sandbox_fs::StorageRoot = Arc::new(Mutex::new(None));
        let shared_resource_catalog = Arc::new(Mutex::new(ResourceCatalog::default()));
        if let Ok(mut catalog) = shared_resource_catalog.lock() {
            catalog.set_display(crate::resources::DisplayInfo::from(&DisplayMetrics::default()));
        }
                let pending_intent_queue = Arc::new(Mutex::new(VecDeque::new()));
        let pending_finish_requested = Arc::new(Mutex::new(false));
        let native_library_ready = Arc::new(Mutex::new(HashSet::new()));
        let main_looper_ref = Arc::new(Mutex::new(None));
        let pending_runnables: RunnableQueue = Arc::new(Mutex::new(Vec::new()));
        let dispatch_caches = crate::interpreter::DispatchCaches::default();
        let dispatch_caches = crate::interpreter::DispatchCaches::default();
        let shared_assets = crate::resource_api::SharedAssets::default();
        Self::register_core_jni(&mut jni, shared_preferences_store.clone(), shared_preferences_editors.clone(), shared_resource_catalog.clone(), pending_intent_queue.clone(), pending_finish_requested.clone(), native_library_ready.clone());
        crate::resource_api::register_resource_api(&mut jni, shared_resource_catalog.clone(), shared_assets.clone());
        Self::register_game_jni(&mut jni);
        // Real SoundPool/MediaPlayer for package audio (overrides the earlier no-op stubs).
        crate::media_java::register_media_api(&mut jni, shared_resource_catalog.clone(), shared_assets.clone());
        // Override the old integer-returning Looper stubs with managed object
        // references after generic game JNI registration.
        crate::handler::register_looper_jni(&mut jni, main_looper_ref, pending_runnables.clone());
        UnityPlayerBridge::register_unity_jni(&mut jni);
        let mut cocos2dx_bridge = Cocos2dxEngineBridge::new();
        cocos2dx_bridge.register_jni_bridges(&mut jni);
        crate::shared_prefs::register_persistence(&mut jni, shared_preferences_store.clone(), shared_preferences_editors.clone(), shared_preferences_dir.clone());
        crate::sandbox_fs::register_sandbox_fs(&mut jni, storage_root.clone());

        Self {
            class_loader: AppClassLoader::new(),
            heap: ManagedHeap::default(),
            hierarchy: ClassHierarchy::new(),
            monitors: MonitorTable::new(),
            static_fields: HashMap::new(),
            shared_preferences_store,
            shared_preferences_editors,
            shared_preferences_dir,
            storage_root,
            shared_resource_catalog,
            shared_assets,
            jni,
            environment: AndroidEnvironment::new(package_name),
            surface: { crate::present::set_host_window_size(1080, 1920); crate::present::clear_gl_frame(); Surface::new(1080, 1920) },
            input_queue: Arc::new(InputQueue::new()),
            last_touch_processing_ms: None,
            guest_frame_count: 0,
            managed_frame_count: 0,
            last_managed_frame_at: None,
            last_guest_swap_at: None,
            display_metrics: DisplayMetrics::default(),
            active_activity_obj: None,
            active_activity_class: None,
            teardown_lifecycle_dispatched: false,
            initial_render_summary_recorded: false,
            rendered_view_bounds: Vec::new(),
            rendered_view_tree: Vec::new(),
            widget_tree_snapshot: Vec::new(),
            widget_tree_valid: false,
            last_surface_render: None,
            window_insets_dispatched: HashSet::new(),
            active_touch_view: None,
            pressed_view: None,
            focused_edit_text: None,
            diagnostics: Arc::new(RuntimeDiagnostics::new()),
            native_linker: NativeLinker::new(),
            native_loading_finalized: false,
            last_native_loading_blockers: 0,
            native_library_ready,
            gl_engine: OpenGlEsEngine::new(),
            activity_manager: ActivityManager::new(),
            pending_intent_queue,
            pending_finish_requested,
            service_manager: ServiceManager::new(),
            telemetry: PerformanceTelemetry::default(),
            resources: ResourceCatalog::default(),
            image_assets: std::collections::HashMap::new(),
            unity_bridge: UnityPlayerBridge::new(),
            cocos2dx_bridge,
            audio_session: AudioSession::new(),
            looper_coordinator: LooperCoordinator::new(),
            pending_runnables,
            dispatch_caches,
            native_activity_launcher: NativeActivityLauncher::new(),
            native_images: HashMap::new(),
            native_process: None,
            preflight_dex: Vec::new(),
            preflight_dex_bytes: 0,
            native_cpu: Arm64Cpu::default(),
            manifest_bytes: Vec::new(),
        }
    }

    /// Registers essential Android & Java core native methods.
    /// Registers JNI bridges for Hill Climb Racing and common game-engine patterns.
    fn register_game_jni(jni: &mut JniNativeRegistry) {
        let ok_unit: fn(&mut crate::jni::JniEnv, &[crate::types::Value]) -> Result<Option<crate::types::Value>, String>
            = |_env, _args| Ok(None);
        let ok_one: fn(&mut crate::jni::JniEnv, &[crate::types::Value]) -> Result<Option<crate::types::Value>, String>
            = |_env, _args| Ok(Some(crate::types::Value::Int(1)));
        let ok_zero: fn(&mut crate::jni::JniEnv, &[crate::types::Value]) -> Result<Option<crate::types::Value>, String>
            = |_env, _args| Ok(Some(crate::types::Value::Int(0)));

        // HCR's app-defined native entry points are deliberately not registered as
        // no-op successes. Until the ELF CPU/JNI bridge can execute them, the
        // interpreter must report the exact unresolved native signature rather
        // than falsely claiming nativeInit/nativeRender succeeded.

        // --- android.media.SoundPool ---
        jni.register("Landroid/media/SoundPool;", "<init>",     "(III)V", ok_unit);
        jni.register("Landroid/media/SoundPool;", "load",       "(Landroid/content/Context;II)I", ok_one);
        jni.register("Landroid/media/SoundPool;", "play",       "(IFFIIF)I", ok_one);
        jni.register("Landroid/media/SoundPool;", "stop",       "(I)V", ok_unit);
        jni.register("Landroid/media/SoundPool;", "pause",      "(I)V", ok_unit);
        jni.register("Landroid/media/SoundPool;", "resume",     "(I)V", ok_unit);
        jni.register("Landroid/media/SoundPool;", "setVolume",  "(IFF)V", ok_unit);
        jni.register("Landroid/media/SoundPool;", "release",    "()V", ok_unit);
        jni.register("Landroid/media/SoundPool;", "setOnLoadCompleteListener",
            "(Landroid/media/SoundPool$OnLoadCompleteListener;)V", ok_unit);

        // --- android.media.AudioManager ---
        jni.register("Landroid/media/AudioManager;", "getStreamMaxVolume", "(I)I",
            |_env, _args| Ok(Some(crate::types::Value::Int(15))));
        jni.register("Landroid/media/AudioManager;", "getStreamVolume", "(I)I",
            |_env, _args| Ok(Some(crate::types::Value::Int(10))));
        jni.register("Landroid/media/AudioManager;", "setStreamVolume", "(III)V", ok_unit);
        jni.register("Landroid/media/AudioManager;", "requestAudioFocus",
            "(Landroid/media/AudioManager$OnAudioFocusChangeListener;II)I", ok_one);
        jni.register("Landroid/media/AudioManager;", "abandonAudioFocus",
            "(Landroid/media/AudioManager$OnAudioFocusChangeListener;)I", ok_one);
        jni.register("Landroid/media/AudioManager;", "isMusicActive",     "()Z", ok_zero);
        jni.register("Landroid/media/AudioManager;", "isBluetoothA2dpOn", "()Z", ok_zero);
        jni.register("Landroid/media/AudioManager;", "isSpeakerphoneOn",  "()Z", ok_zero);

        // --- android.media.MediaPlayer ---
        jni.register("Landroid/media/MediaPlayer;", "<init>",   "()V", ok_unit);
        jni.register("Landroid/media/MediaPlayer;", "start",    "()V", ok_unit);
        jni.register("Landroid/media/MediaPlayer;", "stop",     "()V", ok_unit);
        jni.register("Landroid/media/MediaPlayer;", "pause",    "()V", ok_unit);
        jni.register("Landroid/media/MediaPlayer;", "release",  "()V", ok_unit);
        jni.register("Landroid/media/MediaPlayer;", "reset",    "()V", ok_unit);
        jni.register("Landroid/media/MediaPlayer;", "setLooping",  "(Z)V", ok_unit);
        jni.register("Landroid/media/MediaPlayer;", "setVolume",   "(FF)V", ok_unit);
        jni.register("Landroid/media/MediaPlayer;", "isPlaying",   "()Z", ok_zero);
        jni.register("Landroid/media/MediaPlayer;", "getDuration", "()I",
            |_env, _args| Ok(Some(crate::types::Value::Int(0))));
        jni.register("Landroid/media/MediaPlayer;", "getCurrentPosition", "()I",
            |_env, _args| Ok(Some(crate::types::Value::Int(0))));
        jni.register("Landroid/media/MediaPlayer;", "prepare",    "()V", ok_unit);
        jni.register("Landroid/media/MediaPlayer;", "prepareAsync", "()V", ok_unit);

        // --- android.os.Vibrator ---
        jni.register("Landroid/os/Vibrator;", "vibrate",     "(J)V", ok_unit);
        jni.register("Landroid/os/Vibrator;", "hasVibrator", "()Z",  ok_one);
        jni.register("Landroid/os/Vibrator;", "cancel",      "()V",  ok_unit);

        // --- android.os.Handler/Looper ---
        jni.register("Landroid/os/Handler;", "<init>",          "()V", ok_unit);
        jni.register("Landroid/os/Handler;", "post",            "(Ljava/lang/Runnable;)Z", ok_one);
        jni.register("Landroid/os/Handler;", "postDelayed",     "(Ljava/lang/Runnable;J)Z", ok_one);
        jni.register("Landroid/os/Handler;", "removeCallbacks", "(Ljava/lang/Runnable;)V", ok_unit);
        jni.register("Landroid/os/Handler;", "sendMessage",     "(Landroid/os/Message;)Z", ok_one);
        jni.register("Landroid/os/Looper;",  "getMainLooper",   "()Landroid/os/Looper;",
            |_env, _args| Ok(Some(crate::types::Value::Int(1))));
        jni.register("Landroid/os/Looper;",  "myLooper",        "()Landroid/os/Looper;",
            |_env, _args| Ok(Some(crate::types::Value::Int(1))));
        jni.register("Landroid/os/Looper;",  "loop",            "()V", ok_unit);
        jni.register("Landroid/os/Looper;",  "quit",            "()V", ok_unit);

        // --- Google Play Services stubs ---
        // 2048's optional cloud-snapshot adapter checks for a signed-in Play
        // Games account before creating a SnapshotsClient. Stride has no Play
        // Games account session, so return the documented signed-out state.
        jni.register("Lcom/google/android/gms/auth/api/signin/GoogleSignIn;",
            "getLastSignedInAccount",
            "(Landroid/content/Context;)Lcom/google/android/gms/auth/api/signin/GoogleSignInAccount;",
            |_env, _args| Ok(Some(Value::Null)));
        jni.register("Lcom/google/android/gms/common/GoogleApiAvailability;",
            "isGooglePlayServicesAvailable", "(Landroid/content/Context;)I", ok_zero);
        jni.register("Lcom/google/android/gms/ads/MobileAds;", "initialize",
            "(Landroid/content/Context;Lcom/google/android/gms/ads/initialization/OnInitializationCompleteListener;)V",
            ok_unit);

        // --- Billing stubs ---
        jni.register("Lcom/android/billingclient/api/BillingClient;", "isReady", "()Z", ok_zero);
        jni.register("Lcom/android/billingclient/api/BillingClient;", "startConnection",
            "(Lcom/android/billingclient/api/BillingClientStateListener;)V", ok_unit);
        jni.register("Lcom/android/billingclient/api/BillingClient;", "endConnection", "()V", ok_unit);

        let _ = ok_unit; let _ = ok_one; let _ = ok_zero;
    }

    fn extract_guest_intent(env: &mut crate::jni::JniEnv, intent_obj: u32) -> Result<Intent, String> {
        let action = match env.get_object_field(intent_obj, "mAction") {
            Ok(Value::Object(id)) if id != 0 => env.get_string_utf(id).ok().map(|s| s.to_string()),
            _ => None,
        };
        let package = match env.get_object_field(intent_obj, "mPackage") {
            Ok(Value::Object(id)) if id != 0 => env.get_string_utf(id).ok().map(|s| s.to_string()),
            _ => None,
        };
        let mut component_class = None;
        let mut component_package = package.clone();
        if let Ok(Value::Object(comp_id)) = env.get_object_field(intent_obj, "mComponent") {
            if comp_id != 0 {
                if let Ok(Value::Object(cls_id)) = env.get_object_field(comp_id, "mClass") {
                    if cls_id != 0 {
                        component_class = env.get_string_utf(cls_id).ok().map(|s| s.to_string());
                    }
                }
                if let Ok(Value::Object(pkg_id)) = env.get_object_field(comp_id, "mPackage") {
                    if pkg_id != 0 {
                        component_package = env.get_string_utf(pkg_id).ok().map(|s| s.to_string());
                    }
                }
            }
        }
        if component_class.is_none() {
            if let Ok(Value::Object(cls_id)) = env.get_object_field(intent_obj, "mClass") {
                if cls_id != 0 {
                    component_class = env.get_string_utf(cls_id).ok().map(|s| s.to_string());
                }
            }
        }
        let flags = match env.get_object_field(intent_obj, "mFlags") {
            Ok(Value::Int(f)) => f as u32,
            _ => 0,
        };
        let mut intent = Intent::new(action.as_deref());
        intent.flags = flags;
        if let (Some(pkg), Some(cls)) = (component_package.as_deref(), component_class.as_deref()) {
            intent = intent.with_component(pkg, cls);
        } else if let Some(cls) = component_class.as_deref() {
            intent.component_class = Some(cls.to_string());
        }
        Ok(intent)
    }

    fn register_core_jni(
        jni: &mut JniNativeRegistry,
        shared_preferences_store: crate::shared_prefs::PreferenceStore,
        shared_preferences_editors: crate::shared_prefs::EditorStore,
        shared_resource_catalog: crate::resource_jni::SharedResourceCatalog,
        pending_intent_queue: Arc<Mutex<VecDeque<Intent>>>,
        pending_finish_requested: Arc<Mutex<bool>>,
        native_library_ready: Arc<Mutex<HashSet<String>>>,
    ) {
        // Register guest Context.startActivity and Activity.startActivity JNI routing
        for class_name in [
            "Landroid/content/Context;",
            "Landroid/content/ContextWrapper;",
            "Landroid/app/Activity;",
        ] {
            let queue = pending_intent_queue.clone();
            jni.register(
                class_name,
                "startActivity",
                "(Landroid/content/Intent;)V",
                move |env, args| {
                    let intent_obj = args.get(1).and_then(Value::as_object)
                        .ok_or_else(|| "Context.startActivity intent argument is null".to_string())?;
                    let intent = Self::extract_guest_intent(env, intent_obj)?;
                    queue.lock().map_err(|e| format!("Lock poisoned: {:?}", e))?.push_back(intent);
                    Ok(None)
                },
            );

            let queue2 = pending_intent_queue.clone();
            jni.register(
                class_name,
                "startActivity",
                "(Landroid/content/Intent;Landroid/os/Bundle;)V",
                move |env, args| {
                    let intent_obj = args.get(1).and_then(Value::as_object)
                        .ok_or_else(|| "Context.startActivity intent argument is null".to_string())?;
                    let intent = Self::extract_guest_intent(env, intent_obj)?;
                    queue2.lock().map_err(|e| format!("Lock poisoned: {:?}", e))?.push_back(intent);
                    Ok(None)
                },
            );
        }

        let queue3 = pending_intent_queue.clone();
        jni.register(
            "Landroid/app/Activity;",
            "startActivityForResult",
            "(Landroid/content/Intent;I)V",
            move |env, args| {
                let intent_obj = args.get(1).and_then(Value::as_object)
                    .ok_or_else(|| "Activity.startActivityForResult intent argument is null".to_string())?;
                let intent = Self::extract_guest_intent(env, intent_obj)?;
                queue3.lock().map_err(|e| format!("Lock poisoned: {:?}", e))?.push_back(intent);
                Ok(None)
            },
        );

        let finish_flag = pending_finish_requested.clone();
        jni.register(
            "Landroid/app/Activity;",
            "finish",
            "()V",
            move |_env, _args| {
                if let Ok(mut flag) = finish_flag.lock() {
                    *flag = true;
                }
                Ok(None)
            },
        );
        // Activity lifecycle methods are framework-owned and therefore do not
        // have app DEX MethodCode entries. The launcher owns lifecycle state
        // transitions; this bridge safely accepts the Activity's super call.
        jni.register(
            "Landroid/app/Activity;",
            "<init>",
            "()V",
            |_env, _args| Ok(None),
        );

        // Android 13+ predictive back plumbing. AppCompat's decor attach probes
        // the Activity's OnBackInvokedDispatcher during startup; a stable
        // managed handle keeps that chain alive (back events are routed by the
        // runtime's own back dispatch, not by this handle).
        jni.register(
            "Landroid/app/Activity;",
            "getOnBackInvokedDispatcher",
            "()Landroid/window/OnBackInvokedDispatcher;",
            |env, args| {
                let activity = args.first().and_then(|value| value.as_object())
                    .filter(|id| *id != 0)
                    .ok_or_else(|| "Activity.getOnBackInvokedDispatcher receiver is null".to_string())?;
                if let Some(existing) = env.heap.get_instance_field(activity, "mStrideBackDispatcher")
                    .ok().and_then(|value| value.as_object()) {
                    return Ok(Some(Value::Object(existing)));
                }
                let dispatcher = env.heap.allocate_instance("Landroid/window/OnBackInvokedDispatcher;")
                    .map_err(|error| format!("Back dispatcher allocation failed: {:?}", error))?;
                env.heap.set_instance_field(activity, "mStrideBackDispatcher", Value::Object(dispatcher))
                    .map_err(|error| format!("Back dispatcher store failed: {:?}", error))?;
                Ok(Some(Value::Object(dispatcher)))
            },
        );

        // AppCompat's createSubDecor inflates abc_screen_toolbar/simple layouts
        // through LayoutInflater.from(activity). Return one stable inflater per
        // Context; the actual layout XML inflation is runtime-renderer work, so
        // inflate() itself returns the provided root without fabricating views.
        jni.register(
            "Landroid/view/LayoutInflater;",
            "from",
            "(Landroid/content/Context;)Landroid/view/LayoutInflater;",
            |env, args| {
                // Static factory: the Context is the first (and only) argument.
                let context = args.first().and_then(|value| value.as_object())
                    .filter(|id| *id != 0)
                    .ok_or_else(|| "LayoutInflater.from context is null".to_string())?;
                if let Some(existing) = env.heap.get_instance_field(context, "mStrideLayoutInflater")
                    .ok().and_then(|value| value.as_object()) {
                    return Ok(Some(Value::Object(existing)));
                }
                let inflater = env.heap.allocate_instance("Landroid/view/LayoutInflater;")
                    .map_err(|error| format!("LayoutInflater allocation failed: {:?}", error))?;
                env.heap.set_instance_field(context, "mStrideLayoutInflater", Value::Object(inflater))
                    .map_err(|error| format!("LayoutInflater store failed: {:?}", error))?;
                Ok(Some(Value::Object(inflater)))
            },
        );
        for prototype in ["(ILandroid/view/ViewGroup;)Landroid/view/View;", "(ILandroid/view/ViewGroup;Z)Landroid/view/View;"] {
            jni.register(
                "Landroid/view/LayoutInflater;",
                "inflate",
                prototype,
                |env, args| {
                    // AppCompat immediately casts the inflated root to ViewGroup
                    // to attach its toolbar/content containers, so allocate a
                    // real ViewGroup (it is a View subclass); the renderer works
                    // from setContentView trees either way.
                    let view = env.heap.allocate_instance("Landroid/view/ViewGroup;")
                        .map_err(|error| format!("Inflate ViewGroup allocation failed: {:?}", error))?;
                    Ok(Some(Value::Object(view)))
                },
            );
        }

        jni.register(
            "Landroid/app/Activity;",
            "onCreate",
            "(Landroid/os/Bundle;)V",
            |_env, _args| Ok(None),
        );

        // ActivityManager attaches the managed launch Intent before onCreate.
        // Never fabricate a default Intent when the Activity was not launched
        // through the supported in-process dispatch path.
        jni.register(
            "Landroid/app/Activity;",
            "getIntent",
            "()Landroid/content/Intent;",
            |env, args| {
                let activity = args.first().and_then(Value::as_object)
                    .filter(|id| *id != 0)
                    .ok_or_else(|| "Activity.getIntent receiver is null".to_string())?;
                let intent = env.heap.get_instance_field(activity, "mIntent")
                    .map_err(|error| format!("Activity launch Intent lookup failed: {:?}", error))?
                    .as_object()
                    .filter(|id| *id != 0)
                    .ok_or_else(|| "Activity has no attached launch Intent".to_string())?;
                Ok(Some(Value::Object(intent)))
            },
        );

        // Activity.getWindow() returns a stable per-Activity Window object.
        jni.register(
            "Landroid/app/Activity;",
            "getWindow",
            "()Landroid/view/Window;",
            |env, args| {
                let activity = args.first().and_then(|value| value.as_object())
                    .ok_or_else(|| "Activity.getWindow receiver is null".to_string())?;
                let existing = env.heap.get_instance_field(activity, "mWindow")
                    .map_err(|error| format!("Activity window lookup failed: {:?}", error))?
                    .as_object();
                let window = match existing {
                    Some(id) => id,
                    None => {
                        let id = env.heap.allocate_instance("Landroid/view/Window;")
                            .map_err(|error| format!("Window allocation failed: {:?}", error))?;
                        env.heap.set_instance_field(activity, "mWindow", Value::Object(id))
                            .map_err(|error| format!("Activity window store failed: {:?}", error))?;
                        env.heap.set_instance_field(id, "mActivity", Value::Object(activity))
                            .map_err(|error| format!("Window Activity link failed: {:?}", error))?;
                        id
                    }
                };
                Ok(Some(Value::Object(window)))
            },
        );

        jni.register("Landroid/view/Window;", "getDecorView", "()Landroid/view/View;", |env, args| {
            let window = args.first().and_then(|value| value.as_object())
                .ok_or_else(|| "Window.getDecorView receiver is null".to_string())?;
            if let Some(existing) = env.heap.get_instance_field(window, "mDecorView")
                .map_err(|error| format!("Window decor lookup failed: {:?}", error))?.as_object() {
                return Ok(Some(Value::Object(existing)));
            }
            let activity = env.heap.get_instance_field(window, "mActivity")
                .ok().and_then(|value| value.as_object());
            let content = activity.and_then(|id| env.heap.get_instance_field(id, "mContentView")
                .ok().and_then(|value| value.as_object()));
            let decor = content.or_else(|| env.heap.allocate_instance("Landroid/view/View;").ok());
            let decor = decor.ok_or("Window decor View allocation failed")?;
            env.heap.set_instance_field(window, "mDecorView", Value::Object(decor))
                .map_err(|error| format!("Window decor store failed: {:?}", error))?;
            Ok(Some(Value::Object(decor)))
        });

        // AppCompat's decor pipeline stores its DispatcherState through the
        // Window callback before installing the decor. A stable managed
        // callback handle keeps that chain alive; Activity callbacks are
        // already dispatched by the runtime's own lifecycle pump.
        jni.register("Landroid/view/Window;", "getCallback", "()Landroid/view/Window$Callback;", |env, args| {
            let window = args.first().and_then(|value| value.as_object())
                .ok_or_else(|| "Window.getCallback receiver is null".to_string())?;
            if let Some(existing) = env.heap.get_instance_field(window, "mCallback")
                .map_err(|error| format!("Window callback lookup failed: {:?}", error))?.as_object() {
                return Ok(Some(Value::Object(existing)));
            }
            let callback = env.heap.allocate_instance("Landroid/view/Window$Callback;")
                .map_err(|error| format!("Window callback allocation failed: {:?}", error))?;
            env.heap.set_instance_field(window, "mCallback", Value::Object(callback))
                .map_err(|error| format!("Window callback store failed: {:?}", error))?;
            Ok(Some(Value::Object(callback)))
        });
        jni.register("Landroid/view/Window;", "setCallback", "(Landroid/view/Window$Callback;)V", |env, args| {
            let window = args.first().and_then(|value| value.as_object())
                .ok_or_else(|| "Window.setCallback receiver is null".to_string())?;
            let callback = args.get(1).copied().unwrap_or(Value::Null);
            env.heap.set_instance_field(window, "mCallback", callback)
                .map_err(|error| format!("Window callback update failed: {:?}", error))?;
            Ok(None)
        });

        // AppCompat's createSubDecor finds its toolbar and content containers by
        // ID through the Window after inflating the decor root.
        jni.register("Landroid/view/Window;", "findViewById", "(I)Landroid/view/View;", |env, args| {
            let window = args.first().and_then(|value| value.as_object())
                .ok_or_else(|| "Window.findViewById receiver is null".to_string())?;
            let wanted = args.get(1).map(Value::as_int).unwrap_or(-1);
            let root = env.heap.get_instance_field(window, "mDecorView")
                .ok().and_then(|value| value.as_object());
            let Some(root_id) = root else { return Ok(Some(Value::Null)); };
            fn search(env: &crate::jni::JniEnv<'_>, node: u32, wanted: i32, seen: &mut std::collections::HashSet<u32>) -> Result<Value, String> {
                if !seen.insert(node) { return Ok(Value::Null); }
                if env.get_object_field(node, "mId")?.as_int() == wanted { return Ok(Value::Object(node)); }
                let count = env.get_object_field(node, "mChildCount")?.as_int().clamp(0, 4096) as usize;
                for index in 0..count {
                    if let Some(child) = env.get_object_field(node, &format!("mChild{}", index))?.as_object() {
                        let found = search(env, child, wanted, seen)?;
                        if !found.is_null() { return Ok(found); }
                    }
                }
                Ok(Value::Null)
            }
            let found = search(env, root_id, wanted, &mut std::collections::HashSet::new())?;
            // The decor tree is a stand-in for AppCompat's inflated toolbar
            // containers, which this runtime does not inflate node-by-node;
            // a not-found ID must still resolve to a usable View instead of
            // null, because createSubDecor dereferences the result.
            Ok(Some(if found.is_null() {
                let view = env.heap.allocate_instance("Landroid/view/ViewGroup;")
                    .map_err(|error| format!("Window.findViewById fallback allocation failed: {:?}", error))?;
                env.heap.set_instance_field(view, "mId", Value::Int(wanted))
                    .map_err(|error| format!("Window.findViewById fallback id store failed: {:?}", error))?;
                Value::Object(view)
            } else { found }))
        });

        // Window flag APIs used during app startup. Flags are retained on the
        // Window object; visual system-bar effects remain host-renderer work.
        for (name, prototype, operation) in [
            ("addFlags", "(I)V", 0i32),
            ("clearFlags", "(I)V", 1i32),
            ("setFlags", "(II)V", 2i32),
        ] {
            jni.register("Landroid/view/Window;", name, prototype, move |env, args| {
                let window = args.first().and_then(|value| value.as_object())
                    .ok_or_else(|| "Window receiver is null".to_string())?;
                let current = env.heap.get_instance_field(window, "flags")
                    .map_err(|error| format!("Window flags lookup failed: {:?}", error))?
                    .as_int();
                let flags = args.get(1).map(|value| value.as_int()).unwrap_or(0);
                let updated = match operation {
                    0 => current | flags,
                    1 => current & !flags,
                    _ => {
                        let mask = args.get(2).map(|value| value.as_int()).unwrap_or(0);
                        (current & !mask) | (flags & mask)
                    }
                };
                env.heap.set_instance_field(window, "flags", Value::Int(updated))
                    .map_err(|error| format!("Window flags update failed: {:?}", error))?;
                Ok(None)
            });
        }
        for name in ["setStatusBarColor", "setNavigationBarColor"] {
            jni.register("Landroid/view/Window;", name, "(I)V", move |env, args| {
                let window = args.first().and_then(|value| value.as_object())
                    .ok_or_else(|| "Window receiver is null".to_string())?;
                let color = args.get(1).map(Value::as_int).unwrap_or(0);
                let field = if name == "setStatusBarColor" { "mStatusBarColor" } else { "mNavigationBarColor" };
                env.heap.set_instance_field(window, field, Value::Int(color))
                    .map_err(|error| format!("Window system bar color update failed: {:?}", error))?;
                Ok(None)
            });
        }

        // App Activities commonly call these superclass implementations from
        // their lifecycle overrides. Register the full core callback set so
        // those calls resolve instead of being reported as missing framework APIs.
        for (name, signature) in [
            ("onRestart", "()V"),
            ("onStart", "()V"),
            ("onResume", "()V"),
            ("onPause", "()V"),
            ("onStop", "()V"),
            ("onDestroy", "()V"),
        ] {
            jni.register(
                "Landroid/app/Activity;",
                name,
                signature,
                |_env, _args| Ok(None),
            );
        }

        // MotionEvent instances created by the host input bridge expose
        // Android getters used by Activity.onTouchEvent implementations.
        for (name, prototype, field) in [
            ("getAction", "()I", "action"),
            ("getX", "()F", "x"),
            ("getY", "()F", "y"),
            ("getRawX", "()F", "x"),
            ("getRawY", "()F", "y"),
            ("getPressure", "()F", "pressure"),
        ] {
            jni.register("Landroid/view/MotionEvent;", name, prototype, move |env, args| {
                let receiver = args.first().and_then(|value| value.as_object())
                    .ok_or_else(|| "MotionEvent receiver is null".to_string())?;
                let value = env.heap.get_instance_field(receiver, field)
                    .map_err(|error| format!("MotionEvent.{} read failed: {:?}", field, error))?;
                let result = if prototype == "()I" { Value::Int(value.as_int()) } else { Value::Float(value.as_float()) };
                Ok(Some(result))
            });
        }
        jni.register("Landroid/view/MotionEvent;", "getActionMasked", "()I", |env, args| {
            let receiver = args.first().and_then(|value| value.as_object())
                .ok_or_else(|| "MotionEvent receiver is null".to_string())?;
            let action = env.heap.get_instance_field(receiver, "action")
                .map_err(|error| format!("MotionEvent action read failed: {:?}", error))?
                .as_int();
            Ok(Some(Value::Int(action & 0xff)))
        });

        let ready_libraries = native_library_ready.clone();
        let load_ready = native_library_ready.clone();
        jni.register(
            "Ljava/lang/System;",
            "loadLibrary",
            "(Ljava/lang/String;)V",
            move |env, args| {
                let name_id = args.first().and_then(Value::as_object)
                    .filter(|id| *id != 0)
                    .ok_or_else(|| "UnsatisfiedLinkError: loadLibrary name is null".to_string())?;
                let requested = env.get_string_utf(name_id)?.to_owned();
                if requested.is_empty() || requested.contains('/') || requested.contains('\\') {
                    return Err(format!("UnsatisfiedLinkError: invalid library name '{}'", requested));
                }
                let soname = if requested.ends_with(".so") {
                    requested
                } else {
                    format!("lib{}.so", requested)
                };
                let ready = ready_libraries.lock()
                    .map_err(|_| "native library registry lock poisoned".to_string())?;
                if ready.contains(&soname) {
                    Ok(None)
                } else {
                    Err(format!(
                        "UnsatisfiedLinkError: {} is not fully linked and initialized",
                        soname
                    ))
                }
            },
        );
        // System.load("/…/libunity.so"): UnityPlayer's constructor loads the
        // engine by absolute path. All package libraries already live in the
        // shared native process, so accept exactly those (basename match).
        jni.register(
            "Ljava/lang/System;",
            "load",
            "(Ljava/lang/String;)V",
            move |env, args| {
                let path_id = args.first().and_then(Value::as_object)
                    .filter(|id| *id != 0)
                    .ok_or_else(|| "UnsatisfiedLinkError: load path is null".to_string())?;
                let requested = env.get_string_utf(path_id)?.to_owned();
                let soname = requested.rsplit('/').next().unwrap_or(&requested).to_owned();
                if !soname.ends_with(".so") || soname.contains('\\') {
                    return Err(format!("UnsatisfiedLinkError: invalid library path '{}'", requested));
                }
                let ready = load_ready.lock()
                    .map_err(|_| "native library registry lock poisoned".to_string())?;
                if ready.contains(&soname) {
                    Ok(None)
                } else {
                    Err(format!(
                        "UnsatisfiedLinkError: {} is not fully linked and initialized",
                        soname
                    ))
                }
            },
        );

        jni.register(
            "Ljava/lang/System;",
            "currentTimeMillis",
            "()J",
            |_env, _args| {
                use std::time::{SystemTime, UNIX_EPOCH};
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                Ok(Some(Value::Long(now)))
            },
        );

        jni.register(
            "Ljava/lang/System;",
            "nanoTime",
            "()J",
            |_env, _args| {
                use std::time::{SystemTime, UNIX_EPOCH};
                let nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos() as i64;
                Ok(Some(Value::Long(nanos)))
            },
        );

        jni.register(
            "Ljava/lang/Float;",
            "floatToRawIntBits",
            "(F)I",
            |_env, args| {
                let f = args.first().map(|v| v.as_float()).unwrap_or(0.0);
                Ok(Some(Value::Int(f.to_bits() as i32)))
            },
        );

        jni.register(
            "Ljava/lang/Float;",
            "intBitsToFloat",
            "(I)F",
            |_env, args| {
                let i = args.first().map(|v| v.as_int()).unwrap_or(0);
                Ok(Some(Value::Float(f32::from_bits(i as u32))))
            },
        );

        jni.register(
            "Ljava/lang/Double;",
            "doubleToRawLongBits",
            "(D)J",
            |_env, args| {
                let d = args.first().map(|v| v.as_double()).unwrap_or(0.0);
                Ok(Some(Value::Long(d.to_bits() as i64)))
            },
        );

        jni.register(
            "Ljava/lang/Double;",
            "longBitsToDouble",
            "(J)D",
            |_env, args| {
                let l = args.first().map(|v| v.as_long()).unwrap_or(0);
                Ok(Some(Value::Double(f64::from_bits(l as u64))))
            },
        );

        let log_handler = |_env: &mut crate::jni::JniEnv, _args: &[Value]| {
            Ok(Some(Value::Int(1)))
        };

        jni.register("Landroid/util/Log;", "i", "(Ljava/lang/String;Ljava/lang/String;)I", log_handler);
        jni.register("Landroid/util/Log;", "d", "(Ljava/lang/String;Ljava/lang/String;)I", log_handler);
        jni.register("Landroid/util/Log;", "e", "(Ljava/lang/String;Ljava/lang/String;)I", log_handler);
        jni.register("Landroid/util/Log;", "w", "(Ljava/lang/String;Ljava/lang/String;)I", log_handler);
        jni.register("Landroid/util/Log;", "v", "(Ljava/lang/String;Ljava/lang/String;)I", log_handler);

        crate::view::register_core_view_methods(jni);
        crate::paint::register_core_paint_methods(jni);
        crate::canvas_jni::register_core_canvas_methods(jni);
        crate::bitmap::register_core_bitmap_methods(jni);
        crate::typeface::register_core_typeface_methods(jni);
        crate::drawable::register_core_drawable_methods(jni);
        crate::shared_prefs::register_shared_preferences(jni, shared_preferences_store, shared_preferences_editors);
        crate::resource_jni::register_resource_methods(jni, shared_resource_catalog);
    }

    /// Loads one or more DEX binaries into the runtime.
    pub fn load_dex(&mut self, dex_data: &[u8]) -> Result<usize, String> {
        self.diagnostics.record(
            DiagnosticSeverity::Info, "DexLoader",
            &format!("DEX load started ({} bytes)", dex_data.len()), None,
        );
        let count = match self.class_loader.load_dex_with_diagnostics(dex_data, &self.diagnostics) {
            Ok(count) => count,
            Err(error) => {
                self.diagnostics.record_detailed(
                    DiagnosticSeverity::RuntimeError, "DexLoader", "DEX_LOAD_FAILED",
                    "DEX load failed", Some(&error),
                    Some("Check DEX header, checksum, map offsets and class-data/code-item bounds"),
                );
                return Err(error);
            }
        };
        self.retain_for_preflight(dex_data);
        self.seed_loaded_static_fields();
        self.class_loader.link_hierarchy(&mut self.hierarchy);
        self.diagnostics.record(
            DiagnosticSeverity::Info, "DexLoader",
            &format!("DEX load completed ({} classes)", count), None,
        );
        Ok(count)
    }

    /// Keeps DEX bytes for the launch-time preflight. The scan re-parses every
    /// retained DEX at once (several times its size), which large multidex
    /// games cannot afford on a phone, so past the budget it is skipped whole:
    /// a partial set would report the app's own classes as missing APIs.
    fn retain_for_preflight(&mut self, dex_data: &[u8]) {
        if self.preflight_dex_bytes == usize::MAX {
            return;
        }
        if self.preflight_dex_bytes.saturating_add(dex_data.len()) <= PREFLIGHT_DEX_BUDGET_BYTES {
            self.preflight_dex_bytes += dex_data.len();
            self.preflight_dex.push(dex_data.to_vec());
            return;
        }
        self.preflight_dex = Vec::new();
        self.preflight_dex_bytes = usize::MAX;
        self.diagnostics.record(
            DiagnosticSeverity::Info, "Preflight",
            "DEX API preflight skipped to protect memory (package DEX exceeds the scan budget)", None,
        );
    }

    /// Copies DEX-encoded static constants into the interpreter's shared sget/sput store.
    /// This happens at load time because the current interpreter's sget fast path does
    /// not itself run class initialization before reading a static field.
    fn seed_loaded_static_fields(&mut self) {
        for class in self.class_loader.classes.values() {
            for (name, value) in &class.static_fields {
                self.static_fields
                    .entry((class.descriptor.clone(), name.clone()))
                    .or_insert(*value);
            }
        }
    }

    /// Gives guest code the package identity and the manifest-declared theme.
    fn apply_app_identity(&mut self, manifest_bytes: &[u8]) {
        let Some(info) = self.environment.package_info.clone() else { return };
        // The full launch path reports manifest errors; theme lookup is optional.
        if let Ok(root) = stride_axml::parse_layout_tree(manifest_bytes) {
            if let Some(theme) = crate::resource_api::manifest_theme(
                &root, &info.package_name, info.launcher_activity.as_deref(),
            ) {
                self.resources.set_default_theme(theme);
                self.sync_display_metrics();
            }
        }
        // Keep the manifest so startActivity-dispatched Activities can each
        // resolve their own android:theme later in this session.
        self.manifest_bytes = manifest_bytes.to_vec();
        if let Err(error) = self.jni.set_app_identity(info) {
            self.diagnostics.record_detailed(
                DiagnosticSeverity::Warning, "Launcher", "APP_IDENTITY_REJECTED",
                "The manifest package identity could not be exposed to guest code",
                Some(&error), None,
            );
        }
    }

    /// Loads and links an ELF shared library (.so) into the native environment.
    /// Launches an Android application package by reading its manifest and executing its main activity.
    pub fn launch_application(
        &mut self,
        manifest_bytes: &[u8],
        step_budget: usize,
    ) -> LaunchReport {
        let report = self.launch_application_unscanned(manifest_bytes, step_budget);
        let dexes = std::mem::take(&mut self.preflight_dex);
        self.preflight_dex_bytes = 0;
        // The whole-package scan delays the first frame, so a clean launch skips
        // it; it runs when there is something to diagnose.
        let clean = matches!(report.status, LaunchStatus::LifecycleReady | LaunchStatus::FinishedNormally)
            && self.diagnostics.missing_class_count() == 0
            && self.diagnostics.missing_method_count() == 0;
        if !clean && !dexes.is_empty() {
            let (text, missing) = crate::preflight::render_dex_preflight(dexes, &self.jni, 80);
            self.diagnostics.record_detailed(
                if missing == 0 { DiagnosticSeverity::Info } else { DiagnosticSeverity::MissingApi },
                "Preflight", "PREFLIGHT_DEX_API",
                &format!("Static DEX scan: {} framework method(s) called by the package are not served by this runtime", missing),
                Some(&text),
                Some("Static call-site scan; unreachable code (ads/analytics SDKs) is included, so rank by call sites and by what the launch path needs"),
            );
        }
        report
    }

    fn launch_application_unscanned(
        &mut self,
        manifest_bytes: &[u8],
        step_budget: usize,
    ) -> LaunchReport {
        self.diagnostics.record(DiagnosticSeverity::Info, "Launcher", "APK launch started", Some(&format!("manifest bytes={}, step budget={}", manifest_bytes.len(), step_budget)));
        let manifest = match parse_manifest(manifest_bytes) {
            Ok(m) => m,
            Err(e) => {
                self.diagnostics.record_detailed(
                    DiagnosticSeverity::RuntimeError, "Manifest", "AXML_PARSE_FAILED",
                    "Binary Android manifest parsing failed", Some(&format!("{:?}", e)),
                    Some("Inspect the reported AXML chunk/string-pool field; compare it with the real manifest fixture"),
                );
                return LaunchReport {
                    package_name: self.environment.package_name.clone(),
                    launcher_activity: String::new(),
                    lifecycle_state: ActivityLifecycleState::NotStarted,
                    total_classes_loaded: self.class_loader.classes.len(),
                    instructions_executed: 0,
                    status: LaunchStatus::ManifestError(format!("{:?}", e)),
                    diagnostics_summary: self.diagnostics.format_summary(),
                };
            }
        };

        let launcher_orientation = manifest.launcher_activity.as_deref()
            .and_then(|launcher| manifest.components.iter()
                .find(|component| component.name == launcher && component.kind == "activity"))
            .and_then(|component| component.screen_orientation);
        if let Some(raw_orientation) = launcher_orientation {
            if let Some(orientation) = android_screen_orientation(raw_orientation) {
                self.display_metrics.set_orientation(orientation);
                self.sync_display_metrics();
                self.surface.resize(
                    self.display_metrics.width_pixels,
                    self.display_metrics.height_pixels,
                );
                self.diagnostics.record(
                    DiagnosticSeverity::Info,
                    "Display",
                    "MANIFEST_ORIENTATION_APPLIED",
                    Some(&format!(
                        "Android screenOrientation={} resolved to {:?} ({}x{})",
                        raw_orientation, orientation, self.surface.width, self.surface.height
                    )),
                );
            }
        }

        if let Some(pkg) = manifest.package_name {
            self.environment.package_name = pkg.clone();
            self.environment.package_info = Some(PackageInfo {
                package_name: pkg,
                version_code: manifest.version_code.unwrap_or(1),
                version_name: manifest.version_name.unwrap_or_else(|| "1.0".into()),
                min_sdk: manifest.min_sdk.unwrap_or(21),
                target_sdk: manifest.target_sdk.unwrap_or(33),
                permissions: manifest.permissions,
                activities: manifest.components.iter().filter(|c| c.kind == "activity").map(|c| ActivityInfo {
                    name: c.name.clone(),
                    exported: c.exported.unwrap_or(false),
                    screen_orientation: c.screen_orientation.unwrap_or(-1),
                }).collect(),
                services: manifest.components.iter().filter(|c| c.kind == "service").map(|c| ServiceInfo {
                    name: c.name.clone(),
                    exported: c.exported.unwrap_or(false),
                    permission: None,
                }).collect(),
                application_class: manifest.application_name,
                launcher_activity: manifest.launcher_activity.clone(),
            });
        }
        self.apply_app_identity(manifest_bytes);

        let activity_class_raw = match manifest.launcher_activity {
            Some(a) => a,
            None => {
                self.diagnostics.record_detailed(
                    DiagnosticSeverity::RuntimeError, "Launcher", "LAUNCHER_ACTIVITY_MISSING",
                    "Manifest contains no MAIN/LAUNCHER activity",
                    Some("No launchable activity was extracted from AndroidManifest.xml"),
                    Some("Check the activity intent-filter for MAIN action and LAUNCHER category"),
                );
                return LaunchReport {
                    package_name: self.environment.package_name.clone(),
                    launcher_activity: String::new(),
                    lifecycle_state: ActivityLifecycleState::NotStarted,
                    total_classes_loaded: self.class_loader.classes.len(),
                    instructions_executed: 0,
                    status: LaunchStatus::ActivityNotFound("No launcher activity declared in AndroidManifest.xml".into()),
                    diagnostics_summary: self.diagnostics.format_summary(),
                };
            }
        };

        // Convert dot notation (com.example.MainActivity) to DEX descriptor (Lcom/example/MainActivity;)
        let activity_descriptor = if activity_class_raw.starts_with('L') && activity_class_raw.ends_with(';') {
            activity_class_raw.clone()
        } else {
            let replaced = activity_class_raw.replace('.', "/");
            format!("L{};", replaced)
        };

        // Run <clinit> on the activity class
        if let Err(error) = self.class_loader.initialize_class(
            &activity_descriptor,
            &mut self.heap,
            &mut self.hierarchy,
            &mut self.monitors,
            &mut self.jni,
            &mut self.static_fields,
            &[],
            Some(&self.diagnostics),
        ) {
            self.diagnostics.record_detailed(
                DiagnosticSeverity::RuntimeError, "ClassInitializer", "CLASS_INITIALIZATION_FAILED",
                "Launcher class static initialization failed", Some(&error),
                Some("Inspect <clinit>, static field references and unresolved superclass dependencies"),
            );
            return LaunchReport {
                package_name: self.environment.package_name.clone(),
                launcher_activity: activity_descriptor,
                lifecycle_state: ActivityLifecycleState::NotStarted,
                total_classes_loaded: self.class_loader.classes.len(),
                instructions_executed: 0,
                status: LaunchStatus::UncaughtException {
                    class: "ClassInitializationError".into(),
                    message: Some(error),
                },
                diagnostics_summary: self.diagnostics.format_summary(),
            };
        }

        // Allocate Activity object
        let activity_obj = match self.heap.allocate_instance(&activity_descriptor) {
            Ok(id) => id,
            Err(primary_error) => {
                self.diagnostics.record_detailed(
                    DiagnosticSeverity::Warning, "Heap", "ACTIVITY_ALLOCATION_FALLBACK",
                    "Could not allocate the app Activity class; trying generic Activity fallback",
                    Some(&format!("{:?}", primary_error)),
                    Some("Check managed heap usage and whether the Activity class was linked"),
                );
                match self.heap.allocate_instance("Landroid/app/Activity;") {
                    Ok(id) => id,
                    Err(fallback_error) => {
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::FatalCrash, "Heap", "ACTIVITY_ALLOCATION_FAILED",
                            "Activity allocation failed, including the generic fallback",
                            Some(&format!("primary={:?}; fallback={:?}", primary_error, fallback_error)),
                            Some("Stop this launch session; inspect heap limit, allocation accounting and object growth"),
                        );
                        return LaunchReport {
                            package_name: self.environment.package_name.clone(),
                            launcher_activity: activity_descriptor,
                            lifecycle_state: ActivityLifecycleState::NotStarted,
                            total_classes_loaded: self.class_loader.classes.len(),
                            instructions_executed: 0,
                            status: LaunchStatus::UncaughtException {
                                class: "OutOfMemoryError".into(),
                                message: Some(format!("{:?}", fallback_error)),
                            },
                            diagnostics_summary: self.diagnostics.format_summary(),
                        };
                    }
                }
            }
        };

        self.active_activity_obj = Some(activity_obj);
        self.active_activity_class = Some(activity_descriptor.clone());
        if let Err(error) = self.attach_launcher_intent(activity_obj, &activity_descriptor) {
            self.diagnostics.record_detailed(
                DiagnosticSeverity::Warning, "Lifecycle", "LAUNCH_INTENT_ATTACH_FAILED",
                "The launcher MAIN Intent could not be attached to the Activity",
                Some(&error), Some("Activity.getIntent() will fail for this launch"),
            );
        }

        // Android constructs an Activity before dispatching onCreate. Java field
        // initializers live in <init>, so skipping this callback leaves app state null.
        if let Some(constructor_id) = self.class_loader.find_method(&activity_descriptor, "<init>", "()V") {
            if let Ok(constructor_id32) = u32::try_from(constructor_id) {
                let method_map = self.class_loader.export_method_codes();
                let dex_metadata = self.class_loader.dex_inventories.first().cloned();
                let dex_strings = dex_metadata.as_ref()
                    .map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
                let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
                    &mut self.heap, &mut self.hierarchy, &mut self.monitors,
                    &mut self.jni, &method_map, dex_strings,
                );
                vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
                if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
                vm.attach_static_fields(&mut self.static_fields);
                vm.attach_multi_dex_metadata(&self.class_loader.dex_inventories, &self.class_loader.method_dex_indices);
                if let Some(inventory) = dex_metadata.as_ref() {
                    vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
                    vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
                }
                match vm.execute_method(constructor_id32, &[Value::Object(activity_obj)], step_budget) {
                    Ok(report) => match report.stop_reason {
                        ExecutionStopReason::UncaughtException(ex) => {
                            self.diagnostics.record_detailed(
                                DiagnosticSeverity::RuntimeError, "Lifecycle", "ACTIVITY_CONSTRUCTOR_FAILED",
                                "Activity constructor terminated with an uncaught exception",
                                Some(&format!("{:?}", ex)), None,
                            );
                            return LaunchReport {
                                package_name: self.environment.package_name.clone(),
                                launcher_activity: activity_descriptor,
                                lifecycle_state: ActivityLifecycleState::NotStarted,
                                total_classes_loaded: self.class_loader.classes.len(),
                                instructions_executed: report.steps_executed,
                                status: LaunchStatus::UncaughtException {
                                    class: ex.class_descriptor, message: ex.message,
                                },
                                diagnostics_summary: self.diagnostics.format_summary(),
                            };
                        }
                        ExecutionStopReason::StepLimitExceeded => {
                            return LaunchReport {
                                package_name: self.environment.package_name.clone(),
                                launcher_activity: activity_descriptor,
                                lifecycle_state: ActivityLifecycleState::NotStarted,
                                total_classes_loaded: self.class_loader.classes.len(),
                                instructions_executed: report.steps_executed,
                                status: LaunchStatus::UncaughtException {
                                    class: "InstructionBudgetExceeded".into(),
                                    message: Some("Activity constructor exceeded the instruction budget".into()),
                                },
                                diagnostics_summary: self.diagnostics.format_summary(),
                            };
                        }
                        _ => {}
                    },
                    Err(error) => {
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::RuntimeError, "Lifecycle", "ACTIVITY_CONSTRUCTOR_INTERPRETER_ERROR",
                            "ART interpreter failed while executing the Activity constructor",
                            Some(&error), None,
                        );
                        return LaunchReport {
                            package_name: self.environment.package_name.clone(),
                            launcher_activity: activity_descriptor,
                            lifecycle_state: ActivityLifecycleState::NotStarted,
                            total_classes_loaded: self.class_loader.classes.len(),
                            instructions_executed: 0,
                            status: LaunchStatus::UncaughtException {
                                class: "ConstructorError".into(), message: Some(error),
                            },
                            diagnostics_summary: self.diagnostics.format_summary(),
                        };
                    }
                }
                let dispatch_caches_saved_4 = vm.take_dispatch_caches();
                self.dispatch_caches = dispatch_caches_saved_4;
            }
        }

        self.environment.transition_activity(&activity_descriptor, ActivityLifecycleState::Created);
        self.diagnostics.record(DiagnosticSeverity::Info, "Lifecycle", "Activity created", Some(&activity_descriptor));

        // Find and execute onCreate(Landroid/os/Bundle;)V if present
        let mut total_steps = 0;
        let on_create_mid = self.class_loader.find_method(
            &activity_descriptor,
            "onCreate",
            "(Landroid/os/Bundle;)V",
        );

        if let Some(mid) = on_create_mid {
            if let Ok(mid32) = u32::try_from(mid) {
                let method_map = self.class_loader.export_method_codes();
                let dex_metadata = self.class_loader.dex_inventories.first().cloned();
                let dex_strings = dex_metadata.as_ref().map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
                let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
                    &mut self.heap,
                    &mut self.hierarchy,
                    &mut self.monitors,
                    &mut self.jni,
                    &method_map,
                    dex_strings,
                );
                vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
                if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
                vm.attach_static_fields(&mut self.static_fields);
                vm.attach_multi_dex_metadata(&self.class_loader.dex_inventories, &self.class_loader.method_dex_indices);
                if let Some(inventory) = dex_metadata.as_ref() {
                    vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
                    vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
                }
                // Call onCreate with this=activity_obj, savedInstanceState=null
                let args = [Value::Object(activity_obj), Value::Null];
                match vm.execute_method(mid32, &args, step_budget) {
                    Ok(report) => {
                        total_steps += report.steps_executed;
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::Info, "ART", "ONCREATE_EXECUTED",
                            "Activity onCreate execution returned",
                            Some(&format!("steps={} stop={:?}", report.steps_executed, report.stop_reason)),
                            None,
                        );
                        match report.stop_reason {
                            ExecutionStopReason::UncaughtException(ex) => {
                                self.diagnostics.record_detailed(
                                    DiagnosticSeverity::RuntimeError, "ART", "ONCREATE_UNCAUGHT_EXCEPTION",
                                    "Activity onCreate terminated with an uncaught exception",
                                    Some(&format!("{:?}", ex)),
                                    Some("Inspect the exception class, message and captured DEX stack trace"),
                                );
                                return LaunchReport {
                                    package_name: self.environment.package_name.clone(),
                                    launcher_activity: activity_descriptor,
                                    lifecycle_state: ActivityLifecycleState::Created,
                                    total_classes_loaded: self.class_loader.classes.len(),
                                    instructions_executed: total_steps,
                                    status: LaunchStatus::UncaughtException {
                                        class: ex.class_descriptor,
                                        message: ex.message,
                                    },
                                    diagnostics_summary: self.diagnostics.format_summary(),
                                };
                            }
                            ExecutionStopReason::StepLimitExceeded => {
                                self.diagnostics.record_detailed(
                                    DiagnosticSeverity::RuntimeError, "ART", "ONCREATE_STEP_LIMIT",
                                    "Activity onCreate exceeded the instruction budget",
                                    Some(&format!("executed={} budget={}", report.steps_executed, step_budget)),
                                    Some("Inspect the current method for an infinite loop or unusually expensive initialization before raising the budget"),
                                );
                                return LaunchReport {
                                    package_name: self.environment.package_name.clone(),
                                    launcher_activity: activity_descriptor,
                                    lifecycle_state: ActivityLifecycleState::Created,
                                    total_classes_loaded: self.class_loader.classes.len(),
                                    instructions_executed: total_steps,
                                    status: LaunchStatus::UncaughtException {
                                        class: "InstructionBudgetExceeded".into(),
                                        message: Some(format!("onCreate exceeded the {} instruction budget", step_budget)),
                                    },
                                    diagnostics_summary: self.diagnostics.format_summary(),
                                };
                            }
                            _ => {}
                        }
                    }
                    Err(error) => {
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::RuntimeError, "ART", "ONCREATE_INTERPRETER_ERROR",
                            "ART interpreter failed while executing Activity onCreate",
                            Some(&format!("method_id={} error={}", mid, error)),
                            Some("Inspect the failing opcode, register indices, method reference mapping and DEX code-item bounds"),
                        );
                        return LaunchReport {
                            package_name: self.environment.package_name.clone(),
                            launcher_activity: activity_descriptor,
                            lifecycle_state: ActivityLifecycleState::Created,
                            total_classes_loaded: self.class_loader.classes.len(),
                            instructions_executed: total_steps,
                            status: LaunchStatus::UncaughtException {
                                class: "InterpreterError".into(),
                                message: Some(error),
                            },
                            diagnostics_summary: self.diagnostics.format_summary(),
                        };
                    }
                }
                let dispatch_caches_saved_5 = vm.take_dispatch_caches();
                self.dispatch_caches = dispatch_caches_saved_5;
            }
        }

        // Android lifecycle callbacks must execute in order, not just update state labels.
        self.environment.transition_activity(&activity_descriptor, ActivityLifecycleState::Started);
        self.diagnostics.record(DiagnosticSeverity::Info, "Lifecycle", "Activity started", Some(&activity_descriptor));

        // Execute the app-defined onStart() callback before onResume().
        if let Some(mid) = self.class_loader.find_method(&activity_descriptor, "onStart", "()V") {
            if let Ok(mid32) = u32::try_from(mid) {
                let method_map = self.class_loader.export_method_codes();
                let dex_metadata = self.class_loader.dex_inventories.first().cloned();
                let dex_strings = dex_metadata.as_ref().map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
                let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
                    &mut self.heap, &mut self.hierarchy, &mut self.monitors,
                    &mut self.jni, &method_map, dex_strings,
                );
                vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
                if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
                vm.attach_static_fields(&mut self.static_fields);
                vm.attach_multi_dex_metadata(&self.class_loader.dex_inventories, &self.class_loader.method_dex_indices);
                if let Some(inventory) = dex_metadata.as_ref() {
                    vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
                    vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
                }
                match vm.execute_method(mid32, &[Value::Object(activity_obj)], step_budget.saturating_sub(total_steps)) {
                    Ok(report) => {
                        total_steps += report.steps_executed;
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::Info, "ART", "ONSTART_EXECUTED",
                            "Activity onStart execution returned",
                            Some(&format!("steps={} stop={:?}", report.steps_executed, report.stop_reason)),
                            None,
                        );
                        match report.stop_reason {
                            ExecutionStopReason::UncaughtException(ex) => {
                                self.diagnostics.record_detailed(
                                    DiagnosticSeverity::RuntimeError, "ART", "ONSTART_UNCAUGHT_EXCEPTION",
                                    "Activity onStart terminated with an uncaught exception",
                                    Some(&format!("{:?}", ex)),
                                    Some("Inspect the exception class, message and captured DEX stack trace"),
                                );
                                return LaunchReport {
                                    package_name: self.environment.package_name.clone(),
                                    launcher_activity: activity_descriptor,
                                    lifecycle_state: ActivityLifecycleState::Started,
                                    total_classes_loaded: self.class_loader.classes.len(),
                                    instructions_executed: total_steps,
                                    status: LaunchStatus::UncaughtException { class: ex.class_descriptor, message: ex.message },
                                    diagnostics_summary: self.diagnostics.format_summary(),
                                };
                            }
                            ExecutionStopReason::StepLimitExceeded => {
                                self.diagnostics.record_detailed(
                                    DiagnosticSeverity::RuntimeError, "ART", "ONSTART_STEP_LIMIT",
                                    "Activity onStart exceeded the remaining instruction budget",
                                    Some(&format!("executed={} remaining={}", report.steps_executed, step_budget.saturating_sub(total_steps))),
                                    Some("Inspect onStart for repeated work before increasing the instruction budget"),
                                );
                                return LaunchReport {
                                    package_name: self.environment.package_name.clone(),
                                    launcher_activity: activity_descriptor,
                                    lifecycle_state: ActivityLifecycleState::Started,
                                    total_classes_loaded: self.class_loader.classes.len(),
                                    instructions_executed: total_steps,
                                    status: LaunchStatus::UncaughtException {
                                        class: "InstructionBudgetExceeded".into(),
                                        message: Some("onStart exceeded the remaining instruction budget".into()),
                                    },
                                    diagnostics_summary: self.diagnostics.format_summary(),
                                };
                            }
                            _ => {}
                        }
                    }
                    Err(error) => {
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::RuntimeError, "ART", "ONSTART_INTERPRETER_ERROR",
                            "ART interpreter failed while executing Activity onStart",
                            Some(&format!("method_id={} error={}", mid, error)),
                            Some("Inspect the failing opcode, register indices, method reference mapping and DEX code-item bounds"),
                        );
                        return LaunchReport {
                            package_name: self.environment.package_name.clone(),
                            launcher_activity: activity_descriptor,
                            lifecycle_state: ActivityLifecycleState::Started,
                            total_classes_loaded: self.class_loader.classes.len(),
                            instructions_executed: total_steps,
                            status: LaunchStatus::UncaughtException { class: "InterpreterError".into(), message: Some(error) },
                            diagnostics_summary: self.diagnostics.format_summary(),
                        };
                    }
                }
                let dispatch_caches_saved_6 = vm.take_dispatch_caches();
                self.dispatch_caches = dispatch_caches_saved_6;
            }
        }

        self.environment.transition_activity(&activity_descriptor, ActivityLifecycleState::Resumed);
        self.diagnostics.record(DiagnosticSeverity::Info, "Lifecycle", "Activity resumed", Some(&activity_descriptor));

        // Check for onResume()V
        let on_resume_mid = self.class_loader.find_method(&activity_descriptor, "onResume", "()V");
        if let Some(mid) = on_resume_mid {
            if let Ok(mid32) = u32::try_from(mid) {
                let method_map = self.class_loader.export_method_codes();
                let dex_metadata = self.class_loader.dex_inventories.first().cloned();
                let dex_strings = dex_metadata.as_ref().map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
                let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
                    &mut self.heap,
                    &mut self.hierarchy,
                    &mut self.monitors,
                    &mut self.jni,
                    &method_map,
                    dex_strings,
                );
                vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
                if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
                vm.attach_static_fields(&mut self.static_fields);
                vm.attach_multi_dex_metadata(&self.class_loader.dex_inventories, &self.class_loader.method_dex_indices);
                if let Some(inventory) = dex_metadata.as_ref() {
                    vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
                    vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
                }
                let args = [Value::Object(activity_obj)];
                match vm.execute_method(mid32, &args, step_budget.saturating_sub(total_steps)) {
                    Ok(report) => {
                        total_steps += report.steps_executed;
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::Info, "ART", "ONRESUME_EXECUTED",
                            "Activity onResume execution returned",
                            Some(&format!("steps={} stop={:?}", report.steps_executed, report.stop_reason)),
                            None,
                        );
                        match report.stop_reason {
                            ExecutionStopReason::UncaughtException(ex) => {
                                self.diagnostics.record_detailed(
                                    DiagnosticSeverity::RuntimeError, "ART", "ONRESUME_UNCAUGHT_EXCEPTION",
                                    "Activity onResume terminated with an uncaught exception",
                                    Some(&format!("{:?}", ex)),
                                    Some("Inspect the exception class, message and captured DEX stack trace"),
                                );
                                return LaunchReport {
                                    package_name: self.environment.package_name.clone(),
                                    launcher_activity: activity_descriptor,
                                    lifecycle_state: ActivityLifecycleState::Resumed,
                                    total_classes_loaded: self.class_loader.classes.len(),
                                    instructions_executed: total_steps,
                                    status: LaunchStatus::UncaughtException {
                                        class: ex.class_descriptor,
                                        message: ex.message,
                                    },
                                    diagnostics_summary: self.diagnostics.format_summary(),
                                };
                            }
                            ExecutionStopReason::StepLimitExceeded => {
                                self.diagnostics.record_detailed(
                                    DiagnosticSeverity::RuntimeError, "ART", "ONRESUME_STEP_LIMIT",
                                    "Activity onResume exceeded the remaining instruction budget",
                                    Some(&format!("executed={} remaining={}", report.steps_executed, step_budget.saturating_sub(total_steps))),
                                    Some("Inspect onResume for repeated work or a loop; do not increase the budget without confirming progress"),
                                );
                                return LaunchReport {
                                    package_name: self.environment.package_name.clone(),
                                    launcher_activity: activity_descriptor,
                                    lifecycle_state: ActivityLifecycleState::Resumed,
                                    total_classes_loaded: self.class_loader.classes.len(),
                                    instructions_executed: total_steps,
                                    status: LaunchStatus::UncaughtException {
                                        class: "InstructionBudgetExceeded".into(),
                                        message: Some(format!("onResume exceeded the remaining instruction budget ({})", step_budget.saturating_sub(total_steps))),
                                    },
                                    diagnostics_summary: self.diagnostics.format_summary(),
                                };
                            }
                            _ => {}
                        }
                    }
                    Err(error) => {
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::RuntimeError, "ART", "ONRESUME_INTERPRETER_ERROR",
                            "ART interpreter failed while executing Activity onResume",
                            Some(&format!("method_id={} error={}", mid, error)),
                            Some("Inspect the failing opcode, register indices, method reference mapping and DEX code-item bounds"),
                        );
                        return LaunchReport {
                            package_name: self.environment.package_name.clone(),
                            launcher_activity: activity_descriptor,
                            lifecycle_state: ActivityLifecycleState::Resumed,
                            total_classes_loaded: self.class_loader.classes.len(),
                            instructions_executed: total_steps,
                            status: LaunchStatus::UncaughtException {
                                class: "InterpreterError".into(),
                                message: Some(error),
                            },
                            diagnostics_summary: self.diagnostics.format_summary(),
                        };
                    }
                }
                let dispatch_caches_saved_7 = vm.take_dispatch_caches();
                self.dispatch_caches = dispatch_caches_saved_7;
            }
        }

        match self.render_active_activity_surface() {
            Ok(true)=>self.diagnostics.record(DiagnosticSeverity::Info,"Graphics","ACTIVITY_VIEW_TREE_RENDERED",Some("Managed Activity View hierarchy rasterized into the guest Surface")),
            Ok(false)=>self.diagnostics.record(DiagnosticSeverity::Info,"Graphics","ACTIVITY_VIEW_TREE_EMPTY",Some("Activity resumed without a managed setContentView(View) root")),
            Err(error)=>self.diagnostics.record(DiagnosticSeverity::RuntimeError,"Graphics","ACTIVITY_VIEW_RENDER_FAILED",Some(&error)),
        }
        self.diagnostics.record_detailed(
            DiagnosticSeverity::Info, "Launcher", "LAUNCH_PIPELINE_RETURNED",
            "APK launch pipeline reached the resumed lifecycle state",
            Some(&format!(
                "instructions={} classes={} heap_bytes={} missing_api_events={}",
                total_steps,
                self.class_loader.classes.len(),
                self.heap.allocated_bytes(),
                self.diagnostics.count_by_severity(DiagnosticSeverity::MissingApi)
            )),
            Some("This confirms lifecycle dispatch only; it does not prove a persistent app session or rendered frames"),
        );
        LaunchReport {
            package_name: self.environment.package_name.clone(),
            launcher_activity: activity_descriptor,
            lifecycle_state: ActivityLifecycleState::Resumed,
            total_classes_loaded: self.class_loader.classes.len(),
            instructions_executed: total_steps,
            status: LaunchStatus::LifecycleReady,
            diagnostics_summary: self.diagnostics.format_summary(),
        }
    }


    /// Dispatches the Android View.OnApplyWindowInsetsListener once per visible
    /// View after its first layout. Insets default to zero until the host safe-area
    /// metrics are passed through the runtime boundary.
    fn dispatch_window_insets(&mut self) -> Result<bool, String> {
        let candidates = self.rendered_view_bounds.clone();
        let mut dispatched = false;
        for (view_id, _) in candidates {
            if self.window_insets_dispatched.contains(&view_id) { continue; }
            let listener = self.heap.get_instance_field(view_id, "mWindowInsetsListener")
                .ok().and_then(|value| value.as_object()).filter(|id| *id != 0);
            let Some(listener_id) = listener else { continue; };
            let listener_class = self.heap.get(listener_id)
                .map_err(|error| format!("WindowInsets listener lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            let signature = "(Landroid/view/View;Landroid/view/WindowInsets;)Landroid/view/WindowInsets;";
            let Some(method_id) = self.class_loader.find_method_in_hierarchy(
                &listener_class, "onApplyWindowInsets", signature,
            ) else {
                self.diagnostics.record(
                    DiagnosticSeverity::MissingApi, "WindowInsets",
                    "WINDOW_INSETS_CALLBACK_MISSING",
                    Some(&format!("{}->onApplyWindowInsets{}", listener_class, signature)),
                );
                self.window_insets_dispatched.insert(view_id);
                continue;
            };
            let insets_id = self.heap.allocate_instance("Landroid/view/WindowInsets;")
                .map_err(|error| format!("WindowInsets allocation failed: {:?}", error))?;
            for field in [
                "mStrideSystemInsetLeft", "mStrideSystemInsetTop",
                "mStrideSystemInsetRight", "mStrideSystemInsetBottom",
                "mStrideStableInsetLeft", "mStrideStableInsetTop",
                "mStrideStableInsetRight", "mStrideStableInsetBottom",
            ] {
                self.heap.set_instance_field(insets_id, field, Value::Int(0))
                    .map_err(|error| format!("WindowInsets field setup failed: {:?}", error))?;
            }
            self.heap.set_instance_field(insets_id, "mStrideConsumed", Value::Int(0))
                .map_err(|error| format!("WindowInsets consumed state setup failed: {:?}", error))?;
            let methods = self.class_loader.export_method_codes();
            let metadata = self.class_loader.dex_inventories.first().cloned();
            let strings = metadata.as_ref()
                .map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
            let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
                &mut self.heap, &mut self.hierarchy, &mut self.monitors,
                &mut self.jni, &methods, strings,
            );
            vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
            if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
            vm.attach_static_fields(&mut self.static_fields);
            vm.attach_multi_dex_metadata(
                &self.class_loader.dex_inventories,
                &self.class_loader.method_dex_indices,
            );
            if let Some(inventory) = metadata.as_ref() {
                vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
                vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
            }
            let report = vm.execute_method(
                method_id,
                &[Value::Object(listener_id), Value::Object(view_id), Value::Object(insets_id)],
                100_000,
            ).map_err(|error| format!("WindowInsets callback interpreter error: {}", error))?;
            let dispatch_caches_saved_8 = vm.take_dispatch_caches();
            drop(vm);
            match report.stop_reason {
                ExecutionStopReason::UncaughtException(exception) => return Err(format!(
                    "WindowInsets listener threw {}: {:?}", exception.class_descriptor, exception.message
                )),
                ExecutionStopReason::StepLimitExceeded => return Err(
                    "WindowInsets listener exceeded its instruction budget".into()
                ),
                ExecutionStopReason::ReturnedValue(Value::Object(returned)) if returned != 0 => {
                    self.heap.set_instance_field(view_id, "mStrideLastWindowInsets", Value::Object(returned))
                        .map_err(|error| format!("WindowInsets return retention failed: {:?}", error))?;
                }
                _ => {}
            }
            self.window_insets_dispatched.insert(view_id);
            self.diagnostics.record_detailed(
                DiagnosticSeverity::Info, "WindowInsets", "WINDOW_INSETS_CALLBACK_EXECUTED",
                "Guest View received its initial WindowInsets callback",
                Some(&format!("view_class={} listener_class={} zero_insets=true instructions={}",
                    self.heap.get(view_id).map(|o| o.class_descriptor()).unwrap_or("<unknown>"),
                    listener_class, report.steps_executed)),
                None,
            );
            dispatched = true;
            self.dispatch_caches = dispatch_caches_saved_8;
        }
        Ok(dispatched)
    }

    /// Rebuilds the current Activity's managed View hierarchy into the guest Surface.
    /// This is the first real Activity -> Canvas -> Surface bridge; unsupported custom
    /// drawing callbacks and unresolved layout-resource IDs are deliberately skipped.
    pub fn render_active_activity_surface(&mut self) -> Result<bool, String> {
        let Some(activity) = self.active_activity_obj else { return Ok(false) };
        let root = self.heap.get_instance_field(activity, "mContentView")
            .map_err(|error| format!("Activity content lookup failed: {:?}", error))?;
        let Some(root_id) = root.as_object() else { return Ok(false) };

        #[derive(Default)]
        struct RenderStats {
            views: usize,
            text_views: usize,
            text_views_with_text: usize,
            empty_text_views: usize,
            unresolved_text_references: usize,
            text_color_matches_background: usize,
        }

        // Snapshot each view's widget-relevant state. Two consecutive renders
        // with identical snapshots and no invalidate() flags skip rasterizing
        // entirely: the surface already holds the same pixels, so a display-link
        // pulse without state changes must not pay the full-surface pass.
        let snapshot = |heap: &ManagedHeap, id: u32| -> u64 {
            let mut state: u64 = 0xcbf29ce484222325; // FNV-1a seed
            let mut mix = |bytes: &[u8], state: &mut u64| {
                for byte in bytes { *state ^= u64::from(*byte); *state = state.wrapping_mul(0x100000001b3); }
            };
            for field in [
                "mVisibility", "mBackgroundColor", "mBackgroundResourceId", "mText",
                "mTextResourceId", "mTextColor", "mTextSize", "mImageResourceId",
                "mPaddingLeft", "mPaddingTop", "mPaddingRight", "mPaddingBottom",
                "mOrientation", "mLayoutWeight", "mChildCount",
            ] {
                match heap.get_instance_field(id, field) {
                    Ok(value) => match value {
                        crate::types::Value::Int(v) => mix(&v.to_le_bytes(), &mut state),
                        crate::types::Value::Float(v) => mix(&v.to_le_bytes(), &mut state),
                        crate::types::Value::Object(v) => mix(&v.to_le_bytes(), &mut state),
                        crate::types::Value::Null => mix(&[0], &mut state),
                        other => mix(format!("{:?}", other).as_bytes(), &mut state),
                    },
                    Err(_) => mix(b"<missing>", &mut state),
                }
            }
            for index in 0..heap.get_instance_field(id, "mChildCount")
                .map(|value| value.as_int().clamp(0, 4096)).unwrap_or(0)
            {
                match heap.get_instance_field(id, &format!("mChild{index}")).ok().and_then(|v| v.as_object()) {
                    Some(child) if child != 0 => mix(&child.to_le_bytes(), &mut state),
                    _ => mix(b"<null-child>", &mut state),
                }
            }
            state
        };
        fn collect_tree(heap: &ManagedHeap, id: u32, out: &mut Vec<u32>, seen: &mut std::collections::HashSet<u32>) {
            if out.len() > 4096 || !seen.insert(id) { return; }
            out.push(id);
            let count = heap.get_instance_field(id, "mChildCount")
                .map(|value| value.as_int().clamp(0, 4096)).unwrap_or(0);
            for index in 0..count {
                if let Some(child) = heap.get_instance_field(id, &format!("mChild{index}"))
                    .ok().and_then(|value| value.as_object()).filter(|child| *child != 0)
                { collect_tree(heap, child, out, seen); }
            }
        }
        let mut tree = Vec::new();
        let mut seen = std::collections::HashSet::new();
        collect_tree(&self.heap, root_id, &mut tree, &mut seen);
        let current: Vec<u64> = tree.iter()
            .map(|&id| snapshot(&self.heap, id))
            .collect();
        let pending_invalidate = self.rendered_view_bounds.iter().any(|(view_id, _)| {
            self.heap.get_instance_field(*view_id, "mNeedsDraw")
                .map(|value| value.as_int() != 0).unwrap_or(false)
        });
        // The damage region is only trustworthy for the very same view tree.
        // A first render after launch/resize must rasterize unconditionally.
        let tree_matches_previous = self.rendered_view_tree == tree;
        if self.widget_tree_valid
            && tree_matches_previous
            && self.widget_tree_snapshot == current
            && !pending_invalidate
            && self.rendered_view_bounds.len() == tree.len()
        {
            return Ok(false);
        }
        self.widget_tree_valid = true;
        self.rendered_view_tree = tree;
        self.widget_tree_snapshot = current;

        // Clear pending invalidate() flags before drawing: this frame satisfies
        // them, while an invalidate() issued by onDraw itself (an animation asking
        // for its next frame) is set afterwards and survives to the next pump.
        for (view_id, _) in &self.rendered_view_bounds {
            let _ = self.heap.set_instance_field(*view_id, "mNeedsDraw", Value::Int(0));
        }
        self.surface.clear(0xff000000);
        let width = self.surface.width as f32;
        let height = self.surface.height as f32;
        let mut canvas = Canvas::new(&mut self.surface);

        fn draw(
            heap: &ManagedHeap,
            resources: &ResourceCatalog,
            images: &std::collections::HashMap<u32, (u32, u32, Vec<u32>)>,
            canvas: &mut Canvas<'_>,
            id: u32,
            bounds: RectF,
            depth: usize,
            seen: &mut std::collections::HashSet<u32>,
            stats: &mut RenderStats,
            bounds_out: &mut Vec<(u32, RectF)>,
        ) -> Result<(), String> {
            if depth > 128 || !seen.insert(id) { return Ok(()); }
            stats.views += 1;

            let field = |name: &str| heap.get_instance_field(id, name)
                .map_err(|error| format!("View field {} read failed: {:?}", name, error));
            let visibility = field("mVisibility")?.as_int();
            if visibility != 0 { return Ok(()); }
            bounds_out.push((id, bounds));

            let bg = field("mBackgroundColor")?.as_int() as u32;
            if bg != 0 {
                let mut paint = Paint::new();
                paint.color = bg;
                paint.style = PaintStyle::Fill;
                canvas.draw_rect(bounds, &paint);
            }

            let is_text_view = heap.get(id)
                .map(|object| object.class_descriptor() == "Landroid/widget/TextView;")
                .unwrap_or(false);
            if is_text_view { stats.text_views += 1; }

            let text_value = field("mText")?;
            let text_resource = field("mTextResourceId").map(|value| value.as_int() as u32).unwrap_or(0);
            let mut text_to_draw: Option<String> = None;

            if let Some(text_id) = text_value.as_object() {
                match heap.get_string(text_id) {
                    Ok(text) => {
                        if text.is_empty() {
                            if is_text_view { stats.empty_text_views += 1; }
                        } else {
                            if is_text_view { stats.text_views_with_text += 1; }
                            text_to_draw = Some(text.to_owned());
                        }
                    }
                    Err(_) => {
                        if is_text_view { stats.unresolved_text_references += 1; }
                    }
                }
            } else if text_resource != 0 {
                match resources.string(text_resource) {
                    Some(text) if !text.is_empty() => {
                        if is_text_view { stats.text_views_with_text += 1; }
                        text_to_draw = Some(text.to_owned());
                    }
                    Some(_) => {
                        if is_text_view { stats.empty_text_views += 1; }
                    }
                    None => {
                        if is_text_view { stats.unresolved_text_references += 1; }
                    }
                }
            } else if is_text_view {
                stats.empty_text_views += 1;
            }

            let background_resource = field("mBackgroundResourceId").map(|value| value.as_int() as u32).unwrap_or(0);
            if background_resource != 0 {
                if let Some(color) = resources.color(background_resource) {
                    let mut paint = Paint::new();
                    paint.color = color;
                    canvas.draw_rect(bounds, &paint);
                }
            }

            if let Some(text) = text_to_draw {
                let mut paint = Paint::new();
                let color = field("mTextColor")?.as_int() as u32;
                paint.color = if color == 0 { 0xff000000 } else { color };
                if is_text_view && bg != 0 && (paint.color & 0x00ff_ffff) == (bg & 0x00ff_ffff) {
                    stats.text_color_matches_background += 1;
                }
                let size = field("mTextSize")?.as_float();
                paint.text_size = if size.is_finite() && size > 0.0 { size } else { 14.0 };
                let baseline = (bounds.top + bounds.bottom) * 0.5 + paint.text_size * 0.35;
                // The same shared advance table that backs Paint.measureText
                // and the guest Canvas path, so centered widget text (scores,
                // 2048 tile numbers, buttons) is positioned by its measured
                // width like on Android, not by a flat per-glyph estimate.
                let text_width = crate::font_metrics::text_width(&text, paint.text_size);
                canvas.draw_text(
                    &text,
                    bounds.left + (bounds.width() - text_width).max(0.0) * 0.5,
                    baseline,
                    &paint,
                );
            }

            let image_id = field("mImageResourceId").map(|value| value.as_int() as u32).unwrap_or(0);
            if let Some((image_width, image_height, pixels)) = images.get(&image_id) {
                canvas.draw_image_argb(pixels, *image_width, *image_height, bounds.left as i32, bounds.top as i32);
            }

            let count = field("mChildCount")?.as_int().clamp(0, 4096) as usize;
            if count == 0 { return Ok(()); }

            let padding_left = field("mPaddingLeft").map(|value| value.as_int().max(0) as f32).unwrap_or(0.0);
            let padding_top = field("mPaddingTop").map(|value| value.as_int().max(0) as f32).unwrap_or(0.0);
            let padding_right = field("mPaddingRight").map(|value| value.as_int().max(0) as f32).unwrap_or(0.0);
            let padding_bottom = field("mPaddingBottom").map(|value| value.as_int().max(0) as f32).unwrap_or(0.0);
            let content_bounds = RectF::new(
                (bounds.left + padding_left).min(bounds.right),
                (bounds.top + padding_top).min(bounds.bottom),
                (bounds.right - padding_right).max(bounds.left + padding_left),
                (bounds.bottom - padding_bottom).max(bounds.top + padding_top),
            );
            let orientation = field("mOrientation")?.as_int();
            let vertical = orientation != 0;
            let main_extent = if vertical { content_bounds.height() } else { content_bounds.width() };
            let mut weighted_total = 0.0f32;
            let mut weights = Vec::with_capacity(count);
            for index in 0..count {
                let child = field(&format!("mChild{}", index))?;
                let Some(child_id) = child.as_object() else {
                    weights.push((0, 0.0));
                    continue;
                };
                let raw = heap.get_instance_field(child_id, "mLayoutWeight")
                    .map(|value| value.as_float()).unwrap_or(0.0);
                let weight = if raw.is_finite() { raw.max(0.0) } else { 0.0 };
                weighted_total += weight;
                weights.push((child_id, weight));
            }

            let mut cursor = if vertical { content_bounds.top } else { content_bounds.left };
            let mut remaining = main_extent;
            let mut remaining_weight = weighted_total;
            let equal_segment = main_extent / count as f32;
            for (child_id, weight) in weights {
                if child_id == 0 { continue; }
                let extent = if weight > 0.0 && remaining_weight > 0.0 {
                    remaining * weight / remaining_weight
                } else if weighted_total > 0.0 {
                    equal_segment.min(remaining)
                } else {
                    equal_segment
                };
                let read_margin = |name: &str| {
                    heap.get_instance_field(child_id, name)
                        .map(|value| value.as_int()).unwrap_or(0).max(0) as f32
                };
                let left = read_margin("mMarginLeft");
                let top = read_margin("mMarginTop");
                let right = read_margin("mMarginRight");
                let bottom = read_margin("mMarginBottom");
                let child_bounds = if vertical {
                    RectF::new(
                        content_bounds.left + left,
                        cursor + top,
                        (content_bounds.right - right).max(content_bounds.left + left),
                        cursor + extent - bottom,
                    )
                } else {
                    RectF::new(
                        cursor + left,
                        content_bounds.top + top,
                        cursor + extent - right,
                        (content_bounds.bottom - bottom).max(content_bounds.top + top),
                    )
                };
                draw(heap, resources, images, canvas, child_id, child_bounds, depth + 1, seen, stats, bounds_out)?;
                cursor += extent;
                remaining = (remaining - extent).max(0.0);
                remaining_weight = (remaining_weight - weight).max(0.0);
            }
            Ok(())
        }

        let mut stats = RenderStats::default();
        let mut rendered_view_bounds = Vec::new();
        draw(
            &self.heap,
            &self.resources,
            &self.image_assets,
            &mut canvas,
            root_id,
            RectF::new(0.0, 0.0, width, height),
            0,
            &mut std::collections::HashSet::new(),
            &mut stats,
            &mut rendered_view_bounds,
        )?;
        drop(canvas);
        self.rendered_view_bounds = rendered_view_bounds;
        self.last_surface_render = Some(std::time::Instant::now());
        // Evidence for "text invisible on device": report once if the native text stack
        // painted nothing and the built-in glyph fallback had to be used.
        static REPORTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let fallbacks = crate::canvas::NATIVE_TEXT_FALLBACKS.load(std::sync::atomic::Ordering::Relaxed);
        if fallbacks > 0 && !REPORTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            self.diagnostics.record_detailed(
                DiagnosticSeverity::Warning, "Graphics", "NATIVE_TEXT_PAINTED_NOTHING",
                "CoreGraphics text drew no pixels; built-in glyph fallback is in use",
                Some(&format!("fallback_text_draws_so_far={fallbacks}")),
                Some("Text stays visible (blocky); the native text context needs investigation"),
            );
        }
        let insets_dispatched = self.dispatch_window_insets()?;
        self.render_guest_custom_view_drawing()?;
        // Insets listeners may call setPadding(). Re-run layout once after the
        // first callback so the very first visible frame uses the adjusted content
        // bounds; dispatched-view tracking prevents recursive callback delivery.
        if insets_dispatched {
            return self.render_active_activity_surface();
        }

        if !self.initial_render_summary_recorded {
            self.diagnostics.record(
                DiagnosticSeverity::Info,
                "Graphics",
                "ACTIVITY_TEXT_RENDER_SUMMARY",
                Some(&format!(
                    "views={} text_views={} text_views_with_text={} empty_text_views={} unresolved_text_references={} text_color_matches_background={}",
                    stats.views,
                    stats.text_views,
                    stats.text_views_with_text,
                    stats.empty_text_views,
                    stats.unresolved_text_references,
                    stats.text_color_matches_background,
                )),
            );
            self.initial_render_summary_recorded = true;
        }
        Ok(true)
    }

    fn replay_guest_canvas_commands(
        heap: &ManagedHeap,
        assets: &HashMap<String, Arc<[u8]>>,
        images: &HashMap<u32, (u32, u32, Vec<u32>)>,
        resources: &ResourceCatalog,
        canvas_id: u32,
        surface: &mut Surface,
    ) -> Result<usize, String> {
        let command_count = crate::canvas_jni::recorded_command_count(heap, canvas_id)?;
        let mut canvas = Canvas::new(surface);
        for index in 0..command_count {
            let prefix = format!("mStrideCommand{}", index);
            let read = |suffix: &str| heap.get_instance_field(canvas_id, &format!("{prefix}{suffix}"))
                .map_err(|error| format!("Guest Canvas command {}{} unavailable: {:?}", index, suffix, error));
            let number = |suffix: &str| -> Result<f32, String> { Ok(read(suffix)?.as_float()) };
            let color = |suffix: &str| -> Result<u32, String> { Ok(read(suffix)?.as_int() as u32) };
            match read("Type")?.as_int() {
                1 => canvas.draw_color(color("Arg0")?),
                2 => {
                    let mut paint = Paint::new();
                    paint.color = color("Arg4")?;
                    paint.style = match read("Arg5").map(|value| value.as_int()).unwrap_or(0) {
                        1 => PaintStyle::Stroke,
                        2 => PaintStyle::FillAndStroke,
                        _ => PaintStyle::Fill,
                    };
                    paint.stroke_width = read("Arg6")
                        .map(|value| value.as_float())
                        .unwrap_or(1.0)
                        .max(0.0);
                    canvas.draw_rect(
                        RectF::new(number("Arg0")?, number("Arg1")?, number("Arg2")?, number("Arg3")?),
                        &paint,
                    );
                }
                3 => {
                    let text_id = read("Arg0")?.as_object().ok_or("Guest Canvas drawText received null text")?;
                    let text = heap.get_string(text_id)
                        .map_err(|error| format!("Guest Canvas text lookup failed: {:?}", error))?.to_owned();
                    let mut paint = Paint::new();
                    paint.color = color("Arg3")?;
                    paint.text_size = number("Arg4")?;
                    // The layout anchor width comes from the same shared
                    // font-metrics table as Paint.measureText so centered and
                    // right-aligned text is positioned by the measured width.
                    let measured_width = crate::font_metrics::text_width(&text, paint.text_size);
                    let alignment = read("Arg5")?.as_int();
                    let anchor_x = number("Arg1")? - match alignment {
                        1 => measured_width * 0.5,
                        2 => measured_width,
                        _ => 0.0,
                    };
                    let font_data = read("Arg6").ok().and_then(|value| value.as_object())
                        .and_then(|typeface_id| heap.get_instance_field(typeface_id, "mStrideAssetPath").ok())
                        .and_then(|value| value.as_object())
                        .and_then(|path_id| heap.get_string(path_id).ok())
                        .and_then(|path| assets.get(path))
                        .map(|bytes| &bytes[..]);
                    canvas.draw_text_with_font(&text, anchor_x, number("Arg2")?, &paint, font_data);
                }
                4 => {
                    let mut paint = Paint::new();
                    paint.color = color("Arg4")?;
                    canvas.draw_line(number("Arg0")?, number("Arg1")?, number("Arg2")?, number("Arg3")?, &paint);
                }
                5 => {
                    let mut paint = Paint::new();
                    paint.color = color("Arg3")?;
                    canvas.draw_circle(number("Arg0")?, number("Arg1")?, number("Arg2")?, &paint);
                }
                6 => { canvas.save(); }
                7 => { canvas.restore(); }
                8 => { canvas.translate(number("Arg0")?, number("Arg1")?); }
                9 => { canvas.scale(number("Arg0")?, number("Arg1")?); }
                10 => {
                    let bitmap_id = read("Arg0")?.as_object().ok_or("Guest Canvas drawBitmap received null bitmap")?;
                    let width = heap.get_instance_field(bitmap_id, "mStrideWidth")
                        .map_err(|error| format!("Bitmap width lookup failed: {:?}", error))?.as_int();
                    let height = heap.get_instance_field(bitmap_id, "mStrideHeight")
                        .map_err(|error| format!("Bitmap height lookup failed: {:?}", error))?.as_int();
                    let pixels_id = heap.get_instance_field(bitmap_id, "mStridePixels")
                        .map_err(|error| format!("Bitmap pixel buffer lookup failed: {:?}", error))?.as_object()
                        .ok_or("Guest Bitmap pixel buffer is null")?;
                    if width <= 0 || height <= 0 || (width as i64) * (height as i64) > 16_777_216 {
                        return Err("Guest Bitmap dimensions are invalid".into());
                    }
                    let pixel_count = (width * height) as usize;
                    let pixels = bitmap_pixels_view(heap.get(pixels_id)
                        .map_err(|error| format!("Bitmap pixel array lookup failed: {:?}", error))?, pixel_count)
                        .ok_or("Guest Bitmap pixel array has an invalid shape")?;
                    let left = number("Arg1")? as i32;
                    let top = number("Arg2")? as i32;
                    // Older recorded commands may not contain Arg3; preserve their
                    // historical opaque behavior while honoring Paint alpha on new ones.
                    let alpha = heap.get_instance_field(canvas_id, &format!("{prefix}Arg3"))
                        .map(|value| value.as_int()).unwrap_or(255).clamp(0, 255) as u8;
                    canvas.draw_image_argb_scaled_alpha(
                        &pixels, width as u32, height as u32,
                        left, top,
                        left.saturating_add(width), top.saturating_add(height),
                        alpha,
                    );
                }
                13 => {
                    let int_arg = |suffix: &str| -> Result<i32, String> { Ok(read(suffix)?.as_int()) };
                    let (left, top) = (int_arg("Arg1")?, int_arg("Arg2")?);
                    let bounds = RectF::new(
                        left as f32, top as f32,
                        int_arg("Arg3")?.max(left) as f32, int_arg("Arg4")?.max(top) as f32,
                    );
                    crate::drawable_xml::draw_resource(
                        &crate::drawable_xml::DrawableSources { resources, assets, images },
                        int_arg("Arg0")? as u32, &mut canvas, bounds,
                        int_arg("Arg5")?.clamp(0, 255) as u8,
                    )?;
                }
                12 => {
                    let mut paint = Paint::new();
                    paint.color = color("Arg6")?;
                    paint.style = match read("Arg7").map(|value| value.as_int()).unwrap_or(0) {
                        1 => PaintStyle::Stroke,
                        2 => PaintStyle::FillAndStroke,
                        _ => PaintStyle::Fill,
                    };
                    paint.stroke_width = read("Arg8")
                        .map(|value| value.as_float())
                        .unwrap_or(1.0)
                        .max(0.0);
                    canvas.draw_round_rect(
                        RectF::new(number("Arg0")?, number("Arg1")?, number("Arg2")?, number("Arg3")?),
                        number("Arg4")?, number("Arg5")?, &paint,
                    );
                }
                11 => {
                    let bitmap_id = read("Arg0")?.as_object().ok_or("Guest Drawable draw received null bitmap")?;
                    let width = heap.get_instance_field(bitmap_id, "mStrideWidth")
                        .map_err(|error| format!("Drawable bitmap width lookup failed: {:?}", error))?.as_int();
                    let height = heap.get_instance_field(bitmap_id, "mStrideHeight")
                        .map_err(|error| format!("Drawable bitmap height lookup failed: {:?}", error))?.as_int();
                    let pixels_id = heap.get_instance_field(bitmap_id, "mStridePixels")
                        .map_err(|error| format!("Drawable bitmap pixels lookup failed: {:?}", error))?.as_object()
                        .ok_or("Guest Drawable bitmap pixel buffer is null")?;
                    if width <= 0 || height <= 0 || (width as i64) * (height as i64) > 16_777_216 {
                        return Err("Guest Drawable bitmap dimensions are invalid".into());
                    }
                    let pixel_count = (width * height) as usize;
                    let pixels = bitmap_pixels_view(heap.get(pixels_id)
                        .map_err(|error| format!("Drawable bitmap pixel array lookup failed: {:?}", error))?, pixel_count)
                        .ok_or("Guest Drawable bitmap pixel array has an invalid shape")?;
                    let int_arg = |suffix: &str| -> Result<i32, String> {
                        Ok(read(suffix)?.as_int())
                    };
                    let alpha = int_arg("Arg5")?.clamp(0, 255) as u8;
                    canvas.draw_image_argb_scaled_alpha(
                        &pixels, width as u32, height as u32,
                        int_arg("Arg1")?, int_arg("Arg2")?, int_arg("Arg3")?, int_arg("Arg4")?, alpha,
                    );
                }
                unknown => return Err(format!("Unsupported guest Canvas command type {}", unknown)),
            }
        }
        Ok(command_count)
    }

    /// Flushes offscreen Canvas(Bitmap) command queues into their managed pixel
    /// arrays before the screen Canvas consumes those bitmaps via drawBitmap().
    fn flush_guest_bitmap_canvases(&mut self) -> Result<(), String> {
        // Canvas instances are mixed with every other managed object in the heap.
        // Iterate live instances in place: this drain runs on every display-link
        // frame, so it must not allocate a fresh full-heap handle vector, and it
        // must skip (without copying) bitmaps whose command queue is empty.
        let mut canvas_ids: Vec<u32> = Vec::new();
        for id in self.heap.instances() {
            let is_canvas = self.heap.get(id)
                .map_err(|error| format!("Canvas object lookup failed: {:?}", error))?
                .class_descriptor() == "Landroid/graphics/Canvas;";
            if !is_canvas { continue; }
            let command_count = crate::canvas_jni::recorded_command_count(&self.heap, id)?;
            if command_count == 0 { continue; }
            let target = self.heap.get_instance_field(id, "mStrideBitmap")
                .ok().and_then(|value| value.as_object());
            if target.is_some() { canvas_ids.push(id); }
        }
        for canvas_id in canvas_ids {
            let bitmap_id = self.heap.get_instance_field(canvas_id, "mStrideBitmap")
                .ok().and_then(|value| value.as_object())
                .filter(|bitmap| *bitmap != 0)
                .ok_or("Offscreen Canvas lost its target Bitmap between passes")?;
            let width = self.heap.get_instance_field(bitmap_id, "mStrideWidth")
                .map_err(|error| format!("Offscreen Bitmap width lookup failed: {:?}", error))?.as_int();
            let height = self.heap.get_instance_field(bitmap_id, "mStrideHeight")
                .map_err(|error| format!("Offscreen Bitmap height lookup failed: {:?}", error))?.as_int();
            let pixels_id = self.heap.get_instance_field(bitmap_id, "mStridePixels")
                .map_err(|error| format!("Offscreen Bitmap pixel buffer lookup failed: {:?}", error))?.as_object()
                .ok_or("Offscreen Bitmap pixel buffer is null")?;
            if width <= 0 || height <= 0 || (width as i64) * (height as i64) > 16_777_216 {
                return Err("Offscreen Bitmap dimensions are invalid".into());
            }
            let pixel_count = (width * height) as usize;
            let initial = match self.heap.get(pixels_id)
                .map_err(|error| format!("Offscreen Bitmap pixel array lookup failed: {:?}", error))? {
                crate::heap::HeapObject::Array(array) if array.elements.len() == pixel_count =>
                    array.elements.iter().map(|value| value.as_int() as u32).collect::<Vec<_>>(),
                _ => return Err("Offscreen Bitmap pixel array has an invalid shape".into()),
            };
            let mut surface = Surface::new(width as u32, height as u32);
            surface.pixels.copy_from_slice(&initial);
            let commands = Self::replay_guest_canvas_commands(
                &self.heap, &self.environment.assets.assets, &self.image_assets, &self.resources, canvas_id, &mut surface,
            )?;
            // Mutate the primitive pixel array in one borrow instead of performing
            // a checked heap lookup and reference-edge validation for every pixel.
            let array = match self.heap.get_mut(pixels_id)
                .map_err(|error| format!("Offscreen Bitmap pixel buffer mutation failed: {:?}", error))? {
                crate::heap::HeapObject::Array(array) if array.elements.len() == pixel_count => array,
                _ => return Err("Offscreen Bitmap pixel array changed shape during flush".into()),
            };
            let slots = array.elements.as_ints_mut()
                .ok_or("Offscreen Bitmap pixel array is not a packed int[]")?;
            for (slot, pixel) in slots.iter_mut().zip(surface.pixels.into_iter()) {
                *slot = pixel as i32;
            }
            self.heap.set_instance_field(canvas_id, "mStrideCommandCount", Value::Int(0))
                .map_err(|error| format!("Offscreen Canvas queue reset failed: {:?}", error))?;
            // Evidence for text-in-bitmap problems (e.g. 2048 tile numbers): list the
            // text commands that were replayed into this bitmap.
            let mut text_samples = Vec::new();
            for index in 0..commands.min(64) {
                let field = |suffix: &str| self.heap
                    .get_instance_field(canvas_id, &format!("mStrideCommand{index}{suffix}")).ok();
                if field("Type").map(|value| value.as_int()) != Some(3) { continue; }
                let text = field("Arg0").and_then(|value| value.as_object())
                    .and_then(|id| self.heap.get_string(id).ok().map(str::to_owned));
                text_samples.push(format!(
                    "{:?}@({:.0},{:.0}) size={:.1} color=#{:08X} align={}",
                    text.as_deref().unwrap_or("<null>"),
                    field("Arg1").map_or(0.0, |v| v.as_float()), field("Arg2").map_or(0.0, |v| v.as_float()),
                    field("Arg4").map_or(0.0, |v| v.as_float()),
                    field("Arg3").map_or(0, |v| v.as_int() as u32),
                    field("Arg5").map_or(0, |v| v.as_int()),
                ));
            }
            let text_note = if text_samples.is_empty() { String::new() }
                else { format!(" text_commands={} samples={}", text_samples.len(), text_samples.join(" | ")) };
            self.diagnostics.record(
                DiagnosticSeverity::Info, "Graphics", "OFFSCREEN_BITMAP_CANVAS_FLUSHED",
                Some(&format!("bitmap={}x{} commands={}{}", width, height, commands, text_note)),
            );
        }
        Ok(())
    }

    /// Executes app-owned custom View.onDraw(Canvas) and replays the guest Canvas
    /// command stream onto the iOS-backed Surface. Standard framework Views keep
    /// using the hierarchy renderer above; only classes declaring a real DEX
    /// onDraw implementation are invoked here.
    fn render_guest_custom_view_drawing(&mut self) -> Result<(), String> {
        let frame_started_at = std::time::Instant::now();
        let mut rendered_any = false;
        let candidates = self.rendered_view_bounds.clone();
        for (view_id, _bounds) in candidates {
            let class_descriptor = self.heap.get(view_id)
                .map_err(|error| format!("Custom View class lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if class_descriptor.starts_with("Landroid/") { continue; }
            let Some(method_id) = self.class_loader.find_method(
                &class_descriptor, "onDraw", "(Landroid/graphics/Canvas;)V"
            ) else { continue };
            // Match hit-testing to the full guest Surface that this managed Canvas
            // renderer supplies to custom Views, including initially zero-sized bounds.
            self.align_custom_view_touch_bounds(view_id);
            // Deliver the first real size callback before drawing. This is where
            // custom Views commonly allocate their offscreen Bitmap/Canvas buffers.
            let width = self.surface.width as i32;
            let height = self.surface.height as i32;
            for (field, value) in [
                ("mWidth", Value::Int(width)), ("mHeight", Value::Int(height)),
                ("mRight", Value::Int(width)), ("mBottom", Value::Int(height)),
            ] {
                self.heap.set_instance_field(view_id, field, value)
                    .map_err(|error| format!("Custom View size state update failed: {:?}", error))?;
            }
            let size_delivered = self.heap.get_instance_field(view_id, "mStrideSizeChanged")
                .map(|value| value.as_int() != 0).unwrap_or(false);
            if !size_delivered {
                if let Some(size_method) = self.class_loader.find_method(
                    &class_descriptor, "onSizeChanged", "(IIII)V"
                ) {
                    let method_map = self.class_loader.export_method_codes();
                    let metadata = self.class_loader.dex_inventories.first().cloned();
                    let strings = metadata.as_ref().map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
                    let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
                        &mut self.heap, &mut self.hierarchy, &mut self.monitors,
                        &mut self.jni, &method_map, strings,
                    );
                    vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
                    if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
                    vm.attach_static_fields(&mut self.static_fields);
                    vm.attach_multi_dex_metadata(&self.class_loader.dex_inventories, &self.class_loader.method_dex_indices);
                    if let Some(inventory) = metadata.as_ref() {
                        vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
                        vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
                    }
                    let size_args = [
                        Value::Object(view_id), Value::Int(width), Value::Int(height),
                        Value::Int(0), Value::Int(0),
                    ];
                    let size_report = vm.execute_method(size_method, &size_args, 250_000)
                        .map_err(|error| format!("Guest onSizeChanged interpreter error in {}: {}", class_descriptor, error))?;
                        let dispatch_caches_saved_9 = vm.take_dispatch_caches();
                        drop(vm);
                    match size_report.stop_reason {
                        ExecutionStopReason::UncaughtException(exception) =>
                            return Err(format!("Guest {}.onSizeChanged threw {}: {:?}", class_descriptor, exception.class_descriptor, exception.message)),
                        ExecutionStopReason::StepLimitExceeded =>
                            return Err(format!("Guest {}.onSizeChanged exceeded its instruction budget", class_descriptor)),
                        _ => {}
                    }
                    self.heap.set_instance_field(view_id, "mStrideSizeChanged", Value::Int(1))
                        .map_err(|error| format!("Custom View size state update failed: {:?}", error))?;
                    self.dispatch_caches = dispatch_caches_saved_9;
                }
            }

            let canvas_id = self.heap.allocate_instance("Landroid/graphics/Canvas;")
                .map_err(|error| format!("Guest Canvas allocation failed: {:?}", error))?;
            for (field, value) in [
                ("mStrideCommandCount", Value::Int(0)),
                ("mStrideSaveDepth", Value::Int(0)),
                ("mStrideWidth", Value::Int(self.surface.width as i32)),
                ("mStrideHeight", Value::Int(self.surface.height as i32)),
                ("mStrideBitmap", Value::Null),
            ] {
                self.heap.set_instance_field(canvas_id, field, value)
                    .map_err(|error| format!("Guest Canvas initialization failed: {:?}", error))?;
            }

            let method_map = self.class_loader.export_method_codes();
            let metadata = self.class_loader.dex_inventories.first().cloned();
            let strings = metadata.as_ref().map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
            let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
                &mut self.heap, &mut self.hierarchy, &mut self.monitors,
                &mut self.jni, &method_map, strings,
            );
            vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
            if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
            vm.attach_static_fields(&mut self.static_fields);
            vm.attach_multi_dex_metadata(&self.class_loader.dex_inventories, &self.class_loader.method_dex_indices);
            if let Some(inventory) = metadata.as_ref() {
                vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
                vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
            }
            let report = vm.execute_method(
                method_id,
                &[Value::Object(view_id), Value::Object(canvas_id)],
                250_000,
            ).map_err(|error| format!("Guest onDraw interpreter error in {}: {}", class_descriptor, error))?;
            let dispatch_caches_saved_10 = vm.take_dispatch_caches();
            drop(vm);
            match report.stop_reason {
                ExecutionStopReason::UncaughtException(exception) => {
                    return Err(format!("Guest {}.onDraw threw {}: {:?}", class_descriptor, exception.class_descriptor, exception.message));
                }
                ExecutionStopReason::StepLimitExceeded => {
                    return Err(format!("Guest {}.onDraw exceeded its drawing instruction budget", class_descriptor));
                }
                _ => {}
            }

            self.flush_guest_bitmap_canvases()?;
            let command_count = crate::canvas_jni::recorded_command_count(&self.heap, canvas_id)?;
            if self.managed_frame_count == 0 {
                let mut text_samples = Vec::new();
                let mut text_command_count = 0usize;
                for index in 0..command_count {
                    let prefix = format!("mStrideCommand{}", index);
                    let command_type = self.heap.get_instance_field(canvas_id, &format!("{prefix}Type"))
                        .map(|value| value.as_int()).unwrap_or(-1);
                    if command_type == 3 {
                        text_command_count += 1;
                        if text_samples.len() < 4 {
                            let text = self.heap.get_instance_field(canvas_id, &format!("{prefix}Arg0"))
                                .ok().and_then(|value| value.as_object())
                                .and_then(|id| self.heap.get_string(id).ok().map(str::to_owned))
                                .unwrap_or_else(|| "<unreadable>".to_string());
                            let x = self.heap.get_instance_field(canvas_id, &format!("{prefix}Arg1"))
                                .map(|value| value.as_float()).unwrap_or_default();
                            let y = self.heap.get_instance_field(canvas_id, &format!("{prefix}Arg2"))
                                .map(|value| value.as_float()).unwrap_or_default();
                            let color = self.heap.get_instance_field(canvas_id, &format!("{prefix}Arg3"))
                                .map(|value| value.as_int() as u32).unwrap_or_default();
                            let size = self.heap.get_instance_field(canvas_id, &format!("{prefix}Arg4"))
                                .map(|value| value.as_float()).unwrap_or_default();
                            text_samples.push(format!("{:?}@({:.1},{:.1}) size={:.1} color=#{:08X}", text, x, y, size, color));
                        }
                    }
                }
                self.diagnostics.record_detailed(
                    DiagnosticSeverity::Info, "Graphics", "GUEST_CANVAS_TEXT_COMMANDS",
                    "Initial custom-view Canvas text commands were inspected before rasterization",
                    Some(&format!("commands={} text_commands={} samples={}", command_count, text_command_count, text_samples.join(" | "))),
                    None,
                );
            }
            Self::replay_guest_canvas_commands(
                &self.heap, &self.environment.assets.assets, &self.image_assets, &self.resources, canvas_id, &mut self.surface,
            )?;
            self.heap.set_instance_field(canvas_id, "mStrideCommandCount", Value::Int(0))
                .map_err(|error| format!("Guest Canvas queue reset failed: {:?}", error))?;
            if self.managed_frame_count == 0 {
                self.diagnostics.record_detailed(
                    DiagnosticSeverity::Info, "Graphics", "GUEST_CUSTOM_VIEW_ONDRAW_EXECUTED",
                    "App-owned custom View.onDraw(Canvas) executed and its drawing commands were replayed",
                    Some(&format!("class={} instructions={} commands={}", class_descriptor, report.steps_executed, command_count)),
                    None,
                );
            }
            rendered_any = true;
            self.dispatch_caches = dispatch_caches_saved_10;
        }
        if rendered_any {
            let now = std::time::Instant::now();
            if let Some(previous) = self.last_managed_frame_at.replace(now) {
                let elapsed_ms = now.duration_since(previous).as_secs_f64() as f32 * 1_000.0;
                if elapsed_ms.is_finite() && elapsed_ms > 0.0 {
                    self.telemetry.record_frame(elapsed_ms);
                }
            }
            self.managed_frame_count = self.managed_frame_count.saturating_add(1);
            if self.managed_frame_count == 1 {
                let render_ms = now.duration_since(frame_started_at).as_secs_f64() as f32 * 1_000.0;
                self.diagnostics.record_detailed(
                    DiagnosticSeverity::Info, "Graphics", "MANAGED_FRAME_PRESENTED",
                    "Guest Canvas frame completed and was copied to the host framebuffer",
                    Some(&format!("managed_frames={} first_frame_render_ms={:.2}", self.managed_frame_count, render_ms)),
                    None,
                );
            }
        }
        Ok(())
    }

    fn align_custom_view_touch_bounds(&mut self, view_id: u32) {
        let surface_bounds = RectF::new(
            0.0, 0.0, self.surface.width as f32, self.surface.height as f32,
        );
        if let Some((_, bounds)) = self.rendered_view_bounds.iter_mut()
            .find(|(candidate, _)| *candidate == view_id)
        {
            *bounds = surface_bounds;
        }
    }

    fn hit_test_edit_text(&self, x: f32, y: f32) -> Option<u32> {
        self.rendered_view_bounds.iter().rev().find_map(|(view_id, bounds)| {
            let inside = x >= bounds.left && x <= bounds.right
                && y >= bounds.top && y <= bounds.bottom;
            if !inside { return None; }
            let enabled = self.heap.get_instance_field(*view_id, "mEnabled")
                .map(|value| value.as_int() != 0).unwrap_or(true);
            if !enabled { return None; }
            let descriptor = self.heap.get(*view_id).ok()?.class_descriptor();
            (descriptor == "Landroid/widget/EditText;" || descriptor.ends_with("/EditText;"))
                .then_some(*view_id)
        })
    }

    fn dispatch_text_watcher_callbacks(
        &mut self,
        view_id: u32,
        old_text_id: u32,
        new_text_id: u32,
        old_length: usize,
        new_length: usize,
        step_budget: usize,
    ) -> Result<(), String> {
        let watcher_id = self.heap.get_instance_field(view_id, "mTextWatcher")
            .ok().and_then(|value| value.as_object()).filter(|id| *id != 0);
        let Some(watcher_id) = watcher_id else { return Ok(()) };
        let watcher_class = self.heap.get(watcher_id)
            .map_err(|error| format!("TextWatcher lookup failed: {:?}", error))?
            .class_descriptor().to_owned();
        let callbacks = [
            ("beforeTextChanged", "(Ljava/lang/CharSequence;III)V", old_text_id, old_length, new_length),
            ("onTextChanged", "(Ljava/lang/CharSequence;III)V", new_text_id, old_length, new_length),
        ];
        let resolved: Vec<_> = callbacks.iter().filter_map(|(name, proto, text_id, before, after)| {
            self.class_loader.find_method(&watcher_class, name, proto)
                .map(|id| (*name, id, *text_id, *before, *after))
        }).collect();
        if resolved.is_empty() { return Ok(()) }
        let method_map = self.class_loader.export_method_codes();
        let dex_metadata = self.class_loader.dex_inventories.first().cloned();
        let dex_strings = dex_metadata.as_ref().map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
        let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
            &mut self.heap, &mut self.hierarchy, &mut self.monitors,
            &mut self.jni, &method_map, dex_strings,
        );
        vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
        if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
        vm.attach_static_fields(&mut self.static_fields);
        vm.attach_multi_dex_metadata(&self.class_loader.dex_inventories, &self.class_loader.method_dex_indices);
        if let Some(inventory) = dex_metadata.as_ref() {
            vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
            vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
        }
        for (name, id, text_id, before, after) in resolved {
            let method_id = id;
            let args = [
                Value::Object(watcher_id),
                Value::Object(text_id),
                Value::Int(0),
                Value::Int(before.min(i32::MAX as usize) as i32),
                Value::Int(after.min(i32::MAX as usize) as i32),
            ];
            let report = vm.execute_method(method_id, &args, step_budget.max(1))
                .map_err(|error| format!("TextWatcher.{} failed: {}", name, error))?;
            self.dispatch_caches = vm.take_dispatch_caches();
            match report.stop_reason {
                ExecutionStopReason::UncaughtException(exception) =>
                    return Err(format!("TextWatcher.{} threw {}: {:?}", name, exception.class_descriptor, exception.message)),
                ExecutionStopReason::StepLimitExceeded =>
                    return Err(format!("TextWatcher.{} exceeded its instruction budget", name)),
                _ => {}
            }
        }
        Ok(())
    }

    /// Replaces the text in the EditText selected by the most recent guest tap.
    /// Text is stored in the guest heap and the next FFI render publishes the new frame.
    pub fn set_focused_edit_text(&mut self, text: &str) -> Result<bool, String> {
        if text.len() > 1_048_576 {
            return Err("Guest text input exceeds the 1 MiB safety limit".to_string());
        }
        let Some(view_id) = self.focused_edit_text else { return Ok(false) };
        let previous_value = self.heap.get_instance_field(view_id, "mText").unwrap_or(Value::Null);
        let old_text = previous_value.as_object()
            .and_then(|id| self.heap.get_string(id).ok().map(str::to_owned))
            .unwrap_or_default();
        let old_text_id = previous_value.as_object()
            .filter(|id| *id != 0)
            .unwrap_or(self.heap.allocate_string(&old_text)
                .map_err(|error| format!("Previous EditText string allocation failed: {:?}", error))?);
        let string_id = self.heap.allocate_string(text)
            .map_err(|error| format!("Guest input string allocation failed: {:?}", error))?;
        self.heap.set_instance_field(view_id, "mText", Value::Object(string_id))
            .map_err(|error| format!("EditText text update failed: {:?}", error))?;
        self.heap.set_instance_field(view_id, "mTextResourceId", Value::Int(0))
            .map_err(|error| format!("EditText resource reset failed: {:?}", error))?;
        self.heap.set_instance_field(view_id, "mSelectionStart", Value::Int(text.chars().count() as i32))
            .map_err(|error| format!("EditText selection update failed: {:?}", error))?;
        self.heap.set_instance_field(view_id, "mSelectionEnd", Value::Int(text.chars().count() as i32))
            .map_err(|error| format!("EditText selection update failed: {:?}", error))?;
        self.heap.set_instance_field(view_id, "mNeedsDraw", Value::Int(1))
            .map_err(|error| format!("EditText redraw flag update failed: {:?}", error))?;
        self.dispatch_text_watcher_callbacks(
            view_id, old_text_id, string_id, old_text.chars().count(),
            text.chars().count(), 20_000,
        )?;
        Ok(true)
    }

    fn hit_test_clickable_view(&self, x: f32, y: f32) -> Option<u32> {
        self.rendered_view_bounds.iter().rev().find_map(|(view_id, bounds)| {
            let inside = x >= bounds.left && x <= bounds.right
                && y >= bounds.top && y <= bounds.bottom;
            if !inside { return None; }
            let click_listener = self.heap.get_instance_field(*view_id, "mOnClickListener")
                .ok().and_then(|value| value.as_object()).filter(|id| *id != 0);
            let touch_listener = self.heap.get_instance_field(*view_id, "mOnTouchListener")
                .ok().and_then(|value| value.as_object()).filter(|id| *id != 0);
            let enabled = self.heap.get_instance_field(*view_id, "mEnabled")
                .map(|value| value.as_int() != 0).unwrap_or(true);
            if enabled && (click_listener.is_some() || touch_listener.is_some()) { Some(*view_id) } else { None }
        })
    }

    fn dispatch_view_touch(&mut self, view_id: u32, action: i32, x: f32, y: f32, step_budget: usize) -> Result<bool, String> {
        let listener_id = self.heap.get_instance_field(view_id, "mOnTouchListener")
            .ok().and_then(|value| value.as_object()).filter(|id| *id != 0);
        let Some(listener_id) = listener_id else { return Ok(false) };
        let listener_class = self.heap.get(listener_id)
            .map_err(|error| format!("Touch listener object lookup failed: {:?}", error))?
            .class_descriptor().to_owned();
        let method_id = self.class_loader.find_method_in_hierarchy(&listener_class, "onTouch", "(Landroid/view/View;Landroid/view/MotionEvent;)Z");
        let Some(method_id) = method_id else { return Ok(false) };
        let view_class = self.heap.get(view_id)
            .map(|object| object.class_descriptor().to_owned())
            .unwrap_or_else(|_| "<unknown>".to_owned());
        let (local_x, local_y) = self.rendered_view_bounds.iter()
            .find(|(candidate, _)| *candidate == view_id)
            .map(|(_, bounds)| (x - bounds.left, y - bounds.top))
            .unwrap_or((x, y));
        let event_id = self.heap.allocate_instance("Landroid/view/MotionEvent;")
            .map_err(|error| format!("MotionEvent allocation failed: {:?}", error))?;
        self.heap.set_instance_field(event_id, "action", Value::Int(action)).map_err(|e| format!("MotionEvent action setup failed: {:?}", e))?;
        self.heap.set_instance_field(event_id, "x", Value::Float(local_x)).map_err(|e| format!("MotionEvent X setup failed: {:?}", e))?;
        self.heap.set_instance_field(event_id, "y", Value::Float(local_y)).map_err(|e| format!("MotionEvent Y setup failed: {:?}", e))?;
        let method_map = self.class_loader.export_method_codes();
        let metadata = self.class_loader.dex_inventories.first().cloned();
        let strings = metadata.as_ref().map(|i| i.strings.as_slice()).unwrap_or(&[]);
        let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(&mut self.heap, &mut self.hierarchy, &mut self.monitors, &mut self.jni, &method_map, strings);
        vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
        if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
        vm.attach_static_fields(&mut self.static_fields);
                vm.attach_multi_dex_metadata(&self.class_loader.dex_inventories, &self.class_loader.method_dex_indices);
        if let Some(inventory) = metadata.as_ref() {
            vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
            vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
        }
        let args = [Value::Object(listener_id), Value::Object(view_id), Value::Object(event_id)];
        let report = vm.execute_method(method_id, &args, step_budget.max(1))
            .map_err(|error| format!("View touch listener interpreter error: {}", error))?;
        // MOVE (2) arrives dozens of times a second; logging it cost frames.
        if action != 2 { self.diagnostics.record_detailed(
            DiagnosticSeverity::Info, "Input", "VIEW_TOUCH_CALLBACK_EXECUTED",
            "Guest View.OnTouchListener callback executed",
            Some(&format!(
                "view={} listener={} action={} x={:.1} y={:.1} steps={} stop={:?}",
                view_class, listener_class, action, local_x, local_y, report.steps_executed, report.stop_reason
            )),
            None,
        ); }
        self.dispatch_caches = vm.take_dispatch_caches();
        match report.stop_reason {
            ExecutionStopReason::ReturnedValue(value) => Ok(value.as_int() != 0),
            ExecutionStopReason::UncaughtException(exception) => Err(format!("View touch listener threw {}: {:?}", exception.class_descriptor, exception.message)),
            ExecutionStopReason::StepLimitExceeded => Err("View touch listener exceeded its per-event instruction budget".to_string()),
            ExecutionStopReason::ReturnedVoid => Ok(false),
        }
    }
    fn dispatch_view_click(&mut self, view_id: u32, step_budget: usize) -> Result<bool, String> {
        let listener_id = self.heap.get_instance_field(view_id, "mOnClickListener")
            .map_err(|error| format!("View click listener lookup failed: {:?}", error))?
            .as_object().filter(|id| *id != 0);
        let Some(listener_id) = listener_id else {
            let view_class = self.heap.get(view_id)
                .map(|object| object.class_descriptor().to_owned())
                .unwrap_or_else(|_| "<unknown-view>".to_string());
            self.diagnostics.record_detailed(
                DiagnosticSeverity::Warning,
                "Input",
                "VIEW_CLICK_LISTENER_MISSING",
                "Tap landed on a View without a registered click listener",
                Some(&format!("view={} object_id={}", view_class, view_id)),
                Some("Check guest setOnClickListener registration and hit-test bounds"),
            );
            return Ok(false);
        };
        let listener_class = self.heap.get(listener_id)
            .map_err(|error| format!("Click listener object lookup failed: {:?}", error))?
            .class_descriptor().to_owned();
        let view_class = self.heap.get(view_id)
            .map_err(|error| format!("Clicked View lookup failed: {:?}", error))?
            .class_descriptor().to_owned();
        let Some(method_id) = self.class_loader.find_method_in_hierarchy(
            &listener_class, "onClick", "(Landroid/view/View;)V"
        ) else {
            self.diagnostics.record(
                DiagnosticSeverity::MissingApi,
                "Input",
                "VIEW_CLICK_LISTENER_METHOD_MISSING",
                Some(&format!("{}->onClick(Landroid/view/View;)V", listener_class)),
            );
            return Ok(false);
        };
        let method_map = self.class_loader.export_method_codes();
        let dex_metadata = self.class_loader.dex_inventories.first().cloned();
        let dex_strings = dex_metadata.as_ref()
            .map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
        let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
            &mut self.heap,
            &mut self.hierarchy,
            &mut self.monitors,
            &mut self.jni,
            &method_map,
            dex_strings,
        );
        vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
        if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
        vm.attach_static_fields(&mut self.static_fields);
                vm.attach_multi_dex_metadata(&self.class_loader.dex_inventories, &self.class_loader.method_dex_indices);
        if let Some(inventory) = dex_metadata.as_ref() {
            vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
            vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
        }
        let args = [Value::Object(listener_id), Value::Object(view_id)];
        let report = vm.execute_method(method_id, &args, step_budget.max(1))
            .map_err(|error| format!("View click listener interpreter error: {}", error))?;
            let dispatch_caches_saved_13 = vm.take_dispatch_caches();
        self.diagnostics.record_detailed(
            DiagnosticSeverity::Info,
            "Input",
            "VIEW_CLICK_CALLBACK_EXECUTED",
            "Guest View click listener callback returned to the runtime",
            Some(&format!(
                "view={} listener={} method_id={} steps={} stop={:?}",
                view_class, listener_class, method_id, report.steps_executed, report.stop_reason
            )),
            Some("Confirm the callback's state changes in the subsequent guest Surface render"),
        );
        self.dispatch_caches = vm.take_dispatch_caches();
        match report.stop_reason {
            ExecutionStopReason::UncaughtException(exception) => Err(format!(
                "View click listener threw {}: {:?}", exception.class_descriptor, exception.message
            )),
            ExecutionStopReason::StepLimitExceeded => Err(
                "View click listener exceeded its per-event instruction budget".to_string()
            ),
            _ => Ok(true),
        }
    }

    /// Executes due Handler Runnable callbacks on the guest main frame pump.
    fn dispatch_pending_runnables(&mut self, step_budget: usize) -> Result<bool, String> {
        let due = crate::handler::take_due_runnables(&self.pending_runnables, 64)?;
        let mut executed = false;
        for callback in due {
            if !self.heap.contains(callback.runnable_id) || !self.heap.contains(callback.handler_id) {
                self.diagnostics.record(
                    DiagnosticSeverity::Warning, "Looper", "HANDLER_CALLBACK_OBJECT_EXPIRED",
                    Some("A queued Handler or Runnable object was no longer present in the managed heap"),
                );
                continue;
            }
            let class = self.heap.get(callback.runnable_id)
                .map_err(|error| format!("Runnable class lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            let Some(method_id) = self.class_loader.find_method_in_hierarchy(&class, "run", "()V") else {
                self.diagnostics.record(
                    DiagnosticSeverity::MissingApi, "Looper", "RUNNABLE_RUN_METHOD_MISSING",
                    Some(&format!("{}->run()V", class)),
                );
                continue;
            };
            let methods = self.class_loader.export_method_codes();
            let metadata = self.class_loader.dex_inventories.first().cloned();
            let strings = metadata.as_ref()
                .map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
            let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
                &mut self.heap, &mut self.hierarchy, &mut self.monitors,
                &mut self.jni, &methods, strings,
            );
            vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
            if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
            vm.attach_static_fields(&mut self.static_fields);
            vm.attach_multi_dex_metadata(
                &self.class_loader.dex_inventories,
                &self.class_loader.method_dex_indices,
            );
            if let Some(inventory) = metadata.as_ref() {
                vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
                vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
            }
            let report = vm.execute_method(
                method_id, &[Value::Object(callback.runnable_id)], step_budget.max(1),
            ).map_err(|error| format!("Handler Runnable {}.run interpreter error: {}", class, error))?;
            let dispatch_caches_saved_14 = vm.take_dispatch_caches();
            match report.stop_reason {
                ExecutionStopReason::UncaughtException(exception) => return Err(format!(
                    "Handler Runnable {}.run threw {}: {:?}",
                    class, exception.class_descriptor, exception.message
                )),
                ExecutionStopReason::StepLimitExceeded => return Err(format!(
                    "Handler Runnable {}.run exceeded its frame instruction budget", class
                )),
                _ => {}
            }
            self.diagnostics.record_detailed(
                DiagnosticSeverity::Info, "Looper", "HANDLER_RUNNABLE_EXECUTED",
                "A due guest Handler Runnable callback completed",
                Some(&format!("class={} instructions={}", class, report.steps_executed)),
                None,
            );
            executed = true;
            self.dispatch_caches = dispatch_caches_saved_14;
        }
        Ok(executed)
    }

    /// Advances app-owned custom Views that expose a no-argument tick() method.
    /// The iOS CADisplayLink calls pump_guest_events every frame, so this is the
    /// managed frame callback for games such as 2048 that update animation state
    /// outside onDraw().
    fn tick_guest_custom_views(&mut self, step_budget: usize) -> Result<bool, String> {
        let candidates = self.rendered_view_bounds.clone();
        // Resolve only actual guest tick callbacks before exporting the method table.
        // Most Android Views have no tick(); cloning every loaded MethodCode on every
        // display-link pulse made an otherwise idle 2048 frame pay the full DEX cost.
        let mut tick_methods = Vec::new();
        for (view_id, _) in candidates {
            let descriptor = self.heap.get(view_id)
                .map_err(|error| format!("Guest frame View lookup failed: {:?}", error))?
                .class_descriptor().to_owned();
            if descriptor.starts_with("Landroid/") { continue; }
            if let Some(method_id) = self.class_loader.find_method(&descriptor, "tick", "()V") {
                tick_methods.push((view_id, descriptor, method_id));
            }
        }
        if tick_methods.is_empty() { return Ok(false); }
        let method_map = self.class_loader.export_method_codes();
        let metadata = self.class_loader.dex_inventories.first().cloned();
        let strings = metadata.as_ref()
            .map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
        let mut ticked = false;

        for (view_id, descriptor, method_id) in tick_methods {
            let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
                &mut self.heap, &mut self.hierarchy, &mut self.monitors,
                &mut self.jni, &method_map, strings,
            );
            vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
            if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
            vm.attach_static_fields(&mut self.static_fields);
            vm.attach_multi_dex_metadata(
                &self.class_loader.dex_inventories,
                &self.class_loader.method_dex_indices,
            );
            if let Some(inventory) = metadata.as_ref() {
                vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
                vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
            }
            let report = vm.execute_method(
                method_id,
                &[Value::Object(view_id)],
                step_budget.max(1),
            ).map_err(|error| format!("Guest {}.tick interpreter error: {}", descriptor, error))?;
            let dispatch_caches_saved_15 = vm.take_dispatch_caches();
            match report.stop_reason {
                ExecutionStopReason::UncaughtException(exception) => {
                    return Err(format!(
                        "Guest {}.tick threw {}: {:?}",
                        descriptor, exception.class_descriptor, exception.message
                    ));
                }
                ExecutionStopReason::StepLimitExceeded => {
                    return Err(format!("Guest {}.tick exceeded its frame instruction budget", descriptor));
                }
                _ => {}
            }
            ticked = true;
            self.dispatch_caches = dispatch_caches_saved_15;
        }
        Ok(ticked)
    }

    /// Pumps queued Android touch events on the host display-link cadence.
    /// Activity touch overrides run first; when they do not consume the gesture,
    /// ordinary View.setOnClickListener callbacks receive matching down/up taps.
    pub fn pump_guest_events(&mut self, max_events: usize, step_budget: usize) -> Result<usize, String> {
        for line in self.native_linker.bionic.drain_native_log_lines() {
            self.diagnostics.record_detailed(
                DiagnosticSeverity::Info, "NativeLog", "NATIVE_LOG", &line, None, None,
            );
        }
        // Draining pending activity events (startActivity/finish) must happen
        // even when the task is momentarily empty: a splash screen finishing
        // itself in the same onCreate as its startActivity(Intent) relies on
        // this pump cycle to launch the next Activity. A pending event that
        // fails must surface as an error instead of being silently dropped.
        if let Err(error) = self.process_pending_activity_events() {
            self.diagnostics.record_detailed(
                DiagnosticSeverity::RuntimeError, "ActivityManager", "PENDING_ACTIVITY_EVENT_FAILED",
                "A queued guest Activity event (startActivity/finish) failed to dispatch",
                Some(&error),
                Some("The guest kept its Activity record; inspect the reported failure to restore dispatch"),
            );
        }
        let Some(activity_obj) = self.active_activity_obj else {
            // An empty task with nothing more to dispatch is a quiet idle frame
            // (app finished its last Activity by design, e.g. a splash handing
            // control to the next one, or a deliberate exit), not a pump error.
            // Reporting one error per display-link frame flooded device logs
            // with 170+ false "No resumed Android Activity is active" lines.
            return Ok(0);
        };
        let activity_class = self.active_activity_class.clone()
            .ok_or_else(|| "No active Android Activity class is recorded".to_string())?;

        // dispatchTouchEvent is the Activity's outer dispatch hook. onTouchEvent
        // is only the final fallback after child Views have had a chance to handle
        // the gesture; invoking it first incorrectly swallows Button clicks.
        let dispatch_callback_method_id = self.class_loader
            .find_method(&activity_class, "dispatchTouchEvent", "(Landroid/view/MotionEvent;)Z");
        let on_touch_fallback_method_id = self.class_loader
            .find_method(&activity_class, "onTouchEvent", "(Landroid/view/MotionEvent;)Z");
        let mut delivered = 0usize;
        let mut had_events = false;
        let mut needs_redraw_for_input = false;
        let mut first_event_enqueued_at = None;

        while delivered < max_events {
            // Dispatch any activity transition queued since the last frame before
            // touching input, so the current frame delivers to the right Activity.
            if let Err(error) = self.process_pending_activity_events() {
                self.diagnostics.record_detailed(
                    DiagnosticSeverity::RuntimeError, "ActivityManager", "PENDING_ACTIVITY_EVENT_FAILED",
                    "A queued guest Activity event (startActivity/finish) failed to dispatch",
                    Some(&error),
                    Some("The guest kept its Activity record; inspect the reported failure to restore dispatch"),
                );
            }
            let Some(event) = self.input_queue.poll_motion() else { break };
            // Export the DEX method table only when there is real input to dispatch.
            // The display-link calls this method on every frame, including idle frames.
            let method_map = self.class_loader.export_method_codes();
            let dex_metadata = self.class_loader.dex_inventories.first().cloned();
            let dex_strings = dex_metadata.as_ref()
                .map(|inventory| inventory.strings.as_slice()).unwrap_or(&[]);
            self.cocos2dx_bridge.dispatch_motion_event(&event);
            first_event_enqueued_at.get_or_insert(event.host_enqueued_at);
            had_events = true;
            // ACTION_MOVE updates gesture state but should not force a full-surface
            // rasterization and 13 MiB framebuffer copy on every swipe sample.
            // The View's invalidate() flag below still requests a frame when needed.
            if event.action != ACTION_MOVE { needs_redraw_for_input = true; }
            let pointer = event.pointers.first();
            let x = pointer.map(|p| p.x).unwrap_or(0.0);
            let y = pointer.map(|p| p.y).unwrap_or(0.0);
            if event.action == ACTION_DOWN {
                self.focused_edit_text = self.hit_test_edit_text(x, y);
            }
            let mut activity_consumed = false;

            // Only the outer dispatchTouchEvent hook runs before child Views.
            if let Some(method_id) = dispatch_callback_method_id {
                let event_obj = self.heap.allocate_instance("Landroid/view/MotionEvent;")
                    .map_err(|error| format!("MotionEvent allocation failed: {:?}", error))?;
                self.heap.set_instance_field(event_obj, "action", Value::Int(event.action))
                    .map_err(|error| format!("MotionEvent action setup failed: {:?}", error))?;
                self.heap.set_instance_field(event_obj, "x", Value::Float(x))
                    .map_err(|error| format!("MotionEvent X setup failed: {:?}", error))?;
                self.heap.set_instance_field(event_obj, "y", Value::Float(y))
                    .map_err(|error| format!("MotionEvent Y setup failed: {:?}", error))?;
                self.heap.set_instance_field(event_obj, "pressure", Value::Float(pointer.map(|p| p.pressure).unwrap_or(0.0)))
                    .map_err(|error| format!("MotionEvent pressure setup failed: {:?}", error))?;
                let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
                    &mut self.heap, &mut self.hierarchy, &mut self.monitors,
                    &mut self.jni, &method_map, dex_strings,
                );
                vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
                if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
                vm.attach_static_fields(&mut self.static_fields);
                vm.attach_multi_dex_metadata(&self.class_loader.dex_inventories, &self.class_loader.method_dex_indices);
                if let Some(inventory) = dex_metadata.as_ref() {
                    vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
                    vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
                }
                let args = [Value::Object(activity_obj), Value::Object(event_obj)];
                let report = vm.execute_method(method_id, &args, step_budget.max(1))
                    .map_err(|error| format!("dispatchTouchEvent interpreter error: {}", error))?;
                    let dispatch_caches_saved_16 = vm.take_dispatch_caches();
                match report.stop_reason {
                    ExecutionStopReason::UncaughtException(exception) => return Err(format!(
                        "dispatchTouchEvent threw {}: {:?}", exception.class_descriptor, exception.message
                    )),
                    ExecutionStopReason::StepLimitExceeded => return Err(
                        "dispatchTouchEvent exceeded its per-event instruction budget".to_string()
                    ),
                    ExecutionStopReason::ReturnedValue(value) => activity_consumed = value.as_int() != 0,
                    ExecutionStopReason::ReturnedVoid => activity_consumed = false,
                }
                self.dispatch_caches = dispatch_caches_saved_16;
            }

            let mut dispatched_touch_target = None;
            let mut view_touch_consumed = false;
            if !activity_consumed {
                // Android pins the DOWN target for every MOVE/UP, including moves
                // outside its bounds. Re-hit-testing every MOVE breaks swipe gestures.
                let touch_target = self.active_touch_view
                    .or(self.pressed_view)
                    .or_else(|| self.hit_test_clickable_view(x, y));
                if let Some(view_id) = touch_target {
                    dispatched_touch_target = Some(view_id);
                    view_touch_consumed = self.dispatch_view_touch(view_id, event.action, x, y, step_budget)?;
                }
            }

            let mut child_consumed = activity_consumed || view_touch_consumed;
            match event.action {
                ACTION_DOWN => {
                    self.active_touch_view = if activity_consumed { None } else { dispatched_touch_target };
                    let has_click_listener = dispatched_touch_target.is_some_and(|view_id| {
                        self.heap.get_instance_field(view_id, "mOnClickListener")
                            .ok().and_then(|value| value.as_object()).is_some_and(|id| id != 0)
                    });
                    self.pressed_view = if !activity_consumed && !view_touch_consumed && has_click_listener {
                        dispatched_touch_target
                    } else { None };
                    if let Some(view_id) = self.active_touch_view {
                        let view_class = self.heap.get(view_id)
                            .map(|object| object.class_descriptor().to_owned())
                            .unwrap_or_else(|_| "<unknown-view>".to_string());
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::Info, "Input", "VIEW_TOUCH_TARGET_SELECTED",
                            "Guest touch-down matched a View touch target",
                            Some(&format!("view={} object_id={} x={:.1} y={:.1} listener_consumed={}",
                                view_class, view_id, x, y, view_touch_consumed)),
                            None,
                        );
                    } else {
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::Info, "Input", "VIEW_TOUCH_TARGET_MISSED",
                            "Guest touch-down did not match a View touch target",
                            Some(&format!("x={:.1} y={:.1} activity_consumed={}", x, y, activity_consumed)),
                            Some("Check listener registration and host-to-surface coordinate mapping"),
                        );
                    }
                    child_consumed |= view_touch_consumed || self.pressed_view.is_some();
                }
                ACTION_MOVE => {
                    // active_touch_view deliberately remains pinned until UP/CANCEL.
                }
                ACTION_UP => {
                    let released_view = self.hit_test_clickable_view(x, y);
                    let pressed_view = self.pressed_view.take();
                    self.active_touch_view = None;
                    if !activity_consumed && !view_touch_consumed
                        && pressed_view.is_some() && pressed_view == released_view
                    {
                        if let Some(view_id) = released_view {
                            if self.dispatch_view_click(view_id, step_budget)? { child_consumed = true; }
                        }
                    } else if pressed_view.is_some() {
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::Warning, "Input", "VIEW_CLICK_RELEASE_MISMATCH",
                            "Touch-up did not release the originally pressed clickable View",
                            Some(&format!("pressed={:?} released={:?} x={:.1} y={:.1}",
                                pressed_view, released_view, x, y)),
                            Some("Check hit-test bounds and coordinate scaling across the complete gesture"),
                        );
                    }
                }
                ACTION_CANCEL => {
                    self.active_touch_view = None;
                    self.pressed_view = None;
                }
                _ => {}
            }

            // Activity.onTouchEvent is the fallback after the View tree declines
            // the event, matching Android dispatch order rather than pre-empting
            // a focused EditText or a Button's click listener.
            if !child_consumed {
                if let Some(method_id) = on_touch_fallback_method_id {
                    let event_obj = self.heap.allocate_instance("Landroid/view/MotionEvent;")
                        .map_err(|error| format!("MotionEvent allocation failed: {:?}", error))?;
                    for (field, value) in [
                        ("action", Value::Int(event.action)),
                        ("x", Value::Float(x)),
                        ("y", Value::Float(y)),
                        ("pressure", Value::Float(pointer.map(|p| p.pressure).unwrap_or(0.0))),
                    ] {
                        self.heap.set_instance_field(event_obj, field, value)
                            .map_err(|error| format!("MotionEvent {} setup failed: {:?}", field, error))?;
                    }
                    let display_text = |heap: &ManagedHeap| -> Option<String> {
                        let display = heap.get_instance_field(activity_obj, "display").ok()
                            .and_then(|value| value.as_object())?;
                        let text = heap.get_instance_field(display, "mText").ok()
                            .and_then(|value| value.as_object())?;
                        heap.get_string(text).ok().map(str::to_owned)
                    };
                    let display_before = display_text(&self.heap);
                    let mut native_bridge = self.native_process.as_mut().map(|process| DexNativeBridge { process, cpu: &mut self.native_cpu, instruction_budget: 20_000_000 });
                let mut vm = ArtVm::new(
                        &mut self.heap, &mut self.hierarchy, &mut self.monitors,
                        &mut self.jni, &method_map, dex_strings,
                    );
                    vm.restore_dispatch_caches(std::mem::take(&mut self.dispatch_caches));
                    if let Some(bridge) = native_bridge.as_mut() { vm.attach_native_bridge(bridge); }
            vm.attach_diagnostics(&self.diagnostics);
                    vm.attach_static_fields(&mut self.static_fields);
                    vm.attach_multi_dex_metadata(&self.class_loader.dex_inventories, &self.class_loader.method_dex_indices);
                    if let Some(inventory) = dex_metadata.as_ref() {
                        vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
                        vm.attach_method_resolver(&inventory.method_references, &self.class_loader.method_lookup);
                    }
                    let args = [Value::Object(activity_obj), Value::Object(event_obj)];
                    let report = vm.execute_method(method_id, &args, step_budget.max(1))
                        .map_err(|error| format!("onTouchEvent fallback interpreter error: {}", error))?;
                        let dispatch_caches_saved_17 = vm.take_dispatch_caches();
                        drop(vm);
                    let callback_steps = report.steps_executed;
                    let callback_stop = format!("{:?}", report.stop_reason);
                    match report.stop_reason {
                        ExecutionStopReason::UncaughtException(exception) => return Err(format!(
                            "onTouchEvent fallback threw {}: {:?}", exception.class_descriptor, exception.message
                        )),
                        ExecutionStopReason::StepLimitExceeded => return Err(
                            "onTouchEvent fallback exceeded its per-event instruction budget".to_string()
                        ),
                        ExecutionStopReason::ReturnedValue(value) => activity_consumed = value.as_int() != 0,
                        ExecutionStopReason::ReturnedVoid => activity_consumed = false,
                    }
                    // The calculator fixture mutates its display on ACTION_DOWN and
                    // deliberately ignores ACTION_UP. Record both discrete transitions so
                    // diagnostics observe the state-changing callback, not only its release.
                    if event.action == ACTION_DOWN || event.action == ACTION_UP {
                        let display_after = display_text(&self.heap);
                        self.diagnostics.record_detailed(
                            DiagnosticSeverity::Info,
                            "Input",
                            "ACTIVITY_TOUCH_CALLBACK_EXECUTED",
                            "Guest Activity.onTouchEvent completed for a touch event",
                            Some(&format!(
                                "activity={} x={:.1} y={:.1} steps={} stop={} consumed={} display_before={:?} display_after={:?}",
                                activity_class, x, y, callback_steps, callback_stop, activity_consumed,
                                display_before, display_after
                            )),
                            Some("A changed display value confirms the calculator's guest input and TextView update path"),
                        );
                    }
                    self.dispatch_caches = dispatch_caches_saved_17;
                }
            }
            if dispatch_callback_method_id.is_some() || on_touch_fallback_method_id.is_some() || child_consumed {
                delivered += 1;
            }
        }
        // CADisplayLink invokes this pump every host frame, including frames
        // without touch input. Advance guest animation/game-loop callbacks before
        // redrawing so custom Views such as 2048's MainView can update continuously.
        let runnable_callbacks_executed = self.dispatch_pending_runnables(step_budget)?;
        // Redrawing the whole guest surface costs ~25 ms at full resolution, so an
        // idle frame must not pay it. Views flag themselves through invalidate()/
        // setText()/...; a slow safety refresh (5 Hz) covers state changes that
        // never flag a View.
        let invalidated = self.rendered_view_bounds.iter().any(|(view_id, _)| {
            self.heap.get_instance_field(*view_id, "mNeedsDraw")
                .map(|value| value.as_int() != 0).unwrap_or(false)
        });
        let refresh_due = self.last_surface_render
            .map_or(true, |at| at.elapsed() >= std::time::Duration::from_millis(1_000));
        let guest_frame_ticked = if had_events || runnable_callbacks_executed || invalidated || refresh_due {
            self.tick_guest_custom_views(step_budget)?
        } else { false };
        if needs_redraw_for_input || guest_frame_ticked || runnable_callbacks_executed || invalidated || refresh_due {
            self.render_active_activity_surface()
                .map_err(|error| format!("Guest redraw after input/frame failed: {error}"))?;
            if let Some(enqueued_at) = first_event_enqueued_at {
                self.last_touch_processing_ms =
                    Some(enqueued_at.elapsed().as_secs_f64() as f32 * 1_000.0);
            }
        }
        Ok(delivered)
    }
}


#[cfg(test)]
mod framework_bridge_tests {
    use super::*;

    #[test]
    fn native_module_with_unresolved_relocation_is_not_materialized() {
        use crate::bionic::{LoadedNativeModule, PlannedNativeRelocation};
        use stride_elf_inspector::{DynamicSymbol, Relocation, RelocationKind};
        use stride_native_loader::NativeImagePlan;

        let mut runtime = AndroidRuntime::new("com.stride.test");
        let load_bias = 0x0000_7000_0000_0000u64;
        runtime.native_linker.modules.insert(
            "libincomplete.so".to_string(),
            LoadedNativeModule {
                name: "libincomplete.so".to_string(),
                architecture: stride_elf_inspector::ElfArchitecture::Aarch64,
                plan: NativeImagePlan {
                    load_bias,
                    image_virtual_start: 0,
                    image_size: 16,
                    pages: Vec::new(),
                    segment_copies: Vec::new(),
                    architecture: stride_elf_inspector::ElfArchitecture::Aarch64,
                
                tls_template: None
},
                mapped_image: vec![0; 16],
                relocations: vec![PlannedNativeRelocation {
                    relocation: Relocation {
                        kind: RelocationKind::Rela,
                        offset: 0,
                        symbol_index: 1,
                        relocation_type: 257,
                        addend: Some(0),
                    },
                    image_offset: Some(0),
                }],
                dynamic_symbols: vec![
                    DynamicSymbol { index: 0, name: String::new(), value: 0, size: 0, binding: 0, symbol_type: 0, section_index: 0 },
                    DynamicSymbol { index: 1, name: "missing_native_symbol".into(), value: 0, size: 0, binding: 1, symbol_type: 0, section_index: 0 },
                ],
                load_bias,
                exported_symbols: HashMap::new(),
                needed_libraries: Vec::new(),
                dynamic_tags: Vec::new(),
                has_jni_onload: false,
                jni_onload_address: None,
                tls_template: None,
                tls_symbols: HashMap::new(),
            },
        );
        runtime.native_linker.loaded_order.push("libincomplete.so".to_string());

        runtime.finish_native_loading();
        assert!(
            !runtime.native_images.contains_key("libincomplete.so"),
            "a module with uncommitted relocations must not be materialized"
        );
    }

    #[test]
    fn activity_get_intent_returns_the_attached_launch_intent() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        let activity = runtime.heap.allocate_instance("Landroid/app/Activity;").unwrap();
        let intent = runtime.heap.allocate_instance("Landroid/content/Intent;").unwrap();
        runtime.heap.set_instance_field(activity, "mIntent", Value::Object(intent)).unwrap();

        let handler = runtime.jni.find(
            "Landroid/app/Activity;", "getIntent", "()Landroid/content/Intent;"
        ).unwrap().clone();
        let mut env = crate::jni::JniEnv::new(&mut runtime.heap);
        let result = handler(&mut env, &[Value::Object(activity)]).unwrap();
        assert_eq!(result, Some(Value::Object(intent)));
    }

    #[test]
    fn focused_edit_text_receives_native_keyboard_updates() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        let edit = runtime.heap.allocate_instance("Landroid/widget/EditText;").unwrap();
        runtime.heap.set_instance_field(edit, "mEnabled", Value::Int(1)).unwrap();
        runtime.rendered_view_bounds = vec![(edit, RectF::new(100.0, 200.0, 500.0, 280.0))];

        assert_eq!(runtime.hit_test_edit_text(250.0, 240.0), Some(edit));
        assert_eq!(runtime.hit_test_edit_text(20.0, 20.0), None);
        runtime.focused_edit_text = runtime.hit_test_edit_text(250.0, 240.0);
        assert!(runtime.set_focused_edit_text("42 + 7").unwrap());

        let text_id = runtime.heap.get_instance_field(edit, "mText").unwrap().as_object().unwrap();
        assert_eq!(runtime.heap.get_string(text_id).unwrap(), "42 + 7");
        assert_eq!(runtime.heap.get_instance_field(edit, "mSelectionEnd").unwrap().as_int(), 6);

        runtime.focused_edit_text = None;
        assert!(!runtime.set_focused_edit_text("ignored").unwrap());
    }

    #[test]
    fn offscreen_canvas_draw_color_flushes_into_bitmap_pixels() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        let bitmap = runtime.heap.allocate_instance("Landroid/graphics/Bitmap;").unwrap();
        let pixels = runtime.heap.allocate_array("[I", 4).unwrap();
        runtime.heap.set_instance_field(bitmap, "mStrideWidth", Value::Int(2)).unwrap();
        runtime.heap.set_instance_field(bitmap, "mStrideHeight", Value::Int(2)).unwrap();
        runtime.heap.set_instance_field(bitmap, "mStridePixels", Value::Object(pixels)).unwrap();

        let canvas = runtime.heap.allocate_instance("Landroid/graphics/Canvas;").unwrap();
        let ctor = runtime.jni.find("Landroid/graphics/Canvas;", "<init>",
            "(Landroid/graphics/Bitmap;)V").unwrap().clone();
        ctor(&mut crate::jni::JniEnv::new(&mut runtime.heap),
            &[Value::Object(canvas), Value::Object(bitmap)]).unwrap();
        let draw = runtime.jni.find("Landroid/graphics/Canvas;", "drawColor", "(I)V").unwrap().clone();
        draw(&mut crate::jni::JniEnv::new(&mut runtime.heap),
            &[Value::Object(canvas), Value::Int(0xffabcdefu32 as i32)]).unwrap();

        runtime.flush_guest_bitmap_canvases().unwrap();
        for index in 0..4 {
            assert_eq!(runtime.heap.get_array_element(pixels, index).unwrap(),
                Value::Int(0xffabcdefu32 as i32));
        }
        assert_eq!(runtime.heap.get_instance_field(canvas, "mStrideCommandCount").unwrap(), Value::Int(0));
    }

    #[test]
    fn managed_text_view_renders_initial_display_pixels_on_black_surface() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        let activity = runtime.heap.allocate_instance("Ltest/MainActivity;").unwrap();
        let root = runtime.heap.allocate_instance("Landroid/widget/LinearLayout;").unwrap();
        let display = runtime.heap.allocate_instance("Landroid/widget/TextView;").unwrap();
        let zero = runtime.heap.allocate_string("0").unwrap();

        runtime.heap.set_instance_field(activity, "mContentView", Value::Object(root)).unwrap();
        runtime.heap.set_instance_field(root, "mVisibility", Value::Int(0)).unwrap();
        runtime.heap.set_instance_field(root, "mBackgroundColor", Value::Int(0xff000000u32 as i32)).unwrap();
        runtime.heap.set_instance_field(root, "mOrientation", Value::Int(1)).unwrap();
        runtime.heap.set_instance_field(root, "mChildCount", Value::Int(6)).unwrap();
        runtime.heap.set_instance_field(root, "mChild0", Value::Object(display)).unwrap();
        // Match the calculator's six vertical segments: one display plus five key rows.
        for index in 0..5 {
            let row = runtime.heap.allocate_instance("Landroid/widget/LinearLayout;").unwrap();
            runtime.heap.set_instance_field(row, "mVisibility", Value::Int(0)).unwrap();
            runtime.heap.set_instance_field(row, "mOrientation", Value::Int(0)).unwrap();
            runtime.heap.set_instance_field(row, "mChildCount", Value::Int(0)).unwrap();
            runtime.heap.set_instance_field(root, &format!("mChild{}", index + 1), Value::Object(row)).unwrap();
        }
        runtime.heap.set_instance_field(display, "mVisibility", Value::Int(0)).unwrap();
        runtime.heap.set_instance_field(display, "mBackgroundColor", Value::Int(0xff000000u32 as i32)).unwrap();
        runtime.heap.set_instance_field(display, "mText", Value::Object(zero)).unwrap();
        runtime.heap.set_instance_field(display, "mTextColor", Value::Int(0xffffffffu32 as i32)).unwrap();
        runtime.heap.set_instance_field(display, "mTextSize", Value::Float(42.0)).unwrap();
        runtime.active_activity_obj = Some(activity);

        assert!(runtime.render_active_activity_surface().unwrap());
        let white_display_pixels = runtime.surface.as_slice()
            .iter()
            .take(1080 * 320)
            .filter(|pixel| **pixel == 0xffffffff)
            .count();
        assert!(white_display_pixels > 0, "the white initial value must be rasterized in the display region");

        let diagnostics = runtime.diagnostics.export_text();
        assert!(diagnostics.contains("ACTIVITY_TEXT_RENDER_SUMMARY"), "{diagnostics}");
        assert!(diagnostics.contains("text_views_with_text=1"), "{diagnostics}");
    }

    #[test]
    fn activity_core_lifecycle_super_calls_have_framework_bridges() {
        let runtime = AndroidRuntime::new("com.stride.test");
        for (name, signature) in [
            ("onCreate", "(Landroid/os/Bundle;)V"),
            ("onRestart", "()V"),
            ("onStart", "()V"),
            ("onResume", "()V"),
            ("onPause", "()V"),
            ("onStop", "()V"),
            ("onDestroy", "()V"),
        ] {
            assert!(
                runtime.jni.find("Landroid/app/Activity;", name, signature).is_some(),
                "Activity.{}{} must resolve through the framework bridge",
                name,
                signature
            );
        }
    }

    #[test]
    fn idle_pump_without_state_change_skips_rasterization() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        let activity = runtime.heap.allocate_instance("Ltest/MainActivity;").unwrap();
        let root = runtime.heap.allocate_instance("Landroid/widget/LinearLayout;").unwrap();
        let display = runtime.heap.allocate_instance("Landroid/widget/TextView;").unwrap();
        let text = runtime.heap.allocate_string("42").unwrap();
        runtime.heap.set_instance_field(activity, "mContentView", Value::Object(root)).unwrap();
        runtime.heap.set_instance_field(root, "mVisibility", Value::Int(0)).unwrap();
        runtime.heap.set_instance_field(root, "mBackgroundColor", Value::Int(0xff101010u32 as i32)).unwrap();
        runtime.heap.set_instance_field(root, "mOrientation", Value::Int(1)).unwrap();
        runtime.heap.set_instance_field(root, "mChildCount", Value::Int(1)).unwrap();
        runtime.heap.set_instance_field(root, "mChild0", Value::Object(display)).unwrap();
        runtime.heap.set_instance_field(display, "mVisibility", Value::Int(0)).unwrap();
        runtime.heap.set_instance_field(display, "mText", Value::Object(text)).unwrap();
        runtime.heap.set_instance_field(display, "mTextColor", Value::Int(0xffffffffu32 as i32)).unwrap();
        runtime.heap.set_instance_field(display, "mTextSize", Value::Float(40.0)).unwrap();
        runtime.active_activity_obj = Some(activity);

        // First render rasterizes and reports true.
        assert!(runtime.render_active_activity_surface().unwrap());
        assert!(runtime.widget_tree_valid);
        let before = runtime.surface.as_ptr();

        // Same widget state: the next pump must skip rasterizing entirely.
        assert!(!runtime.render_active_activity_surface().unwrap());

        // The skip must not leave stale flags: any view state change repaints.
        let twenty_four = runtime.heap.allocate_string("24").unwrap();
        runtime.heap.set_instance_field(display, "mText", Value::Object(twenty_four)).unwrap();
        assert!(runtime.render_active_activity_surface().unwrap());

        // An explicit invalidate() (mNeedsDraw) also forces the pass.
        assert!(!runtime.render_active_activity_surface().unwrap());
        for (view_id, _) in runtime.rendered_view_bounds.clone() {
            runtime.heap.set_instance_field(view_id, "mNeedsDraw", Value::Int(1)).unwrap();
        }
        assert!(runtime.render_active_activity_surface().unwrap());
        assert_eq!(before, runtime.surface.as_ptr());
    }

    #[test]
    fn widget_text_centering_uses_the_shared_advance_table() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        let activity = runtime.heap.allocate_instance("Ltest/MainActivity;").unwrap();
        let root = runtime.heap.allocate_instance("Landroid/widget/LinearLayout;").unwrap();
        let label = runtime.heap.allocate_instance("Landroid/widget/TextView;").unwrap();
        let text = runtime.heap.allocate_string("2048").unwrap();
        runtime.heap.set_instance_field(activity, "mContentView", Value::Object(root)).unwrap();
        runtime.heap.set_instance_field(root, "mVisibility", Value::Int(0)).unwrap();
        runtime.heap.set_instance_field(root, "mBackgroundColor", Value::Int(0xff000000u32 as i32)).unwrap();
        runtime.heap.set_instance_field(root, "mOrientation", Value::Int(1)).unwrap();
        runtime.heap.set_instance_field(root, "mChildCount", Value::Int(1)).unwrap();
        runtime.heap.set_instance_field(root, "mChild0", Value::Object(label)).unwrap();
        runtime.heap.set_instance_field(label, "mVisibility", Value::Int(0)).unwrap();
        runtime.heap.set_instance_field(label, "mText", Value::Object(text)).unwrap();
        runtime.heap.set_instance_field(label, "mTextColor", Value::Int(0xffffffffu32 as i32)).unwrap();
        runtime.heap.set_instance_field(label, "mTextSize", Value::Float(40.0)).unwrap();
        runtime.active_activity_obj = Some(activity);
        assert!(runtime.render_active_activity_surface().unwrap());

        // With the 5x7 builtin pen the digits would start at ~0.855*0.6 =
        // 51.3 px for "2048" (4 glyphs * 6/7 em * 40px = 137.1 -> left 46.4);
        // the shared table puts each digit at 0.55 em, so the anchor is
        // (1080 - 4*0.55*40)/2. Verify the first glyph pixel column matches the
        // table-based expectation within the builtin glyph cell inset.
        let expected_width = crate::font_metrics::text_width("2048", 40.0);
        let expected_left = (1080.0 - expected_width) * 0.5;
        // The label row is the only text on a black surface: scan its row band
        // (the display band is the first 1080/1 px tall) for white pixels.
        let surface = runtime.surface.as_slice();
        let width = runtime.surface.width as usize;
        let first_white_col = (0..width).find(|&x| {
            (0..runtime.surface.height as usize).any(|y| surface[y * width + x] == 0xffffffff)
        }).expect("text must rasterize");
        assert!(
            (first_white_col as f32) >= expected_left.floor() - 1.0
                && (first_white_col as f32) <= expected_left.ceil() + 3.5,
            "anchor mismatch: first white column {} vs table-based left {:.2} (width {:.2})",
            first_white_col, expected_left, expected_width
        );
    }

    #[test]
    fn flush_skips_canvases_without_commands_and_survives_extra_instances() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        // A heap with many non-Canvas instances plus one live offscreen Canvas.
        for index in 0..50 {
            let filler = runtime.heap.allocate_instance("Ljava/lang/Object;").unwrap();
            let _ = filler;
            let _ = index;
        }
        let bitmap = runtime.heap.allocate_instance("Landroid/graphics/Bitmap;").unwrap();
        let pixels = runtime.heap.allocate_array("[I", 4).unwrap();
        runtime.heap.set_instance_field(bitmap, "mStrideWidth", Value::Int(2)).unwrap();
        runtime.heap.set_instance_field(bitmap, "mStrideHeight", Value::Int(2)).unwrap();
        runtime.heap.set_instance_field(bitmap, "mStridePixels", Value::Object(pixels)).unwrap();
        let canvas = runtime.heap.allocate_instance("Landroid/graphics/Canvas;").unwrap();
        let ctor = runtime.jni.find("Landroid/graphics/Canvas;", "<init>",
            "(Landroid/graphics/Bitmap;)V").unwrap().clone();
        ctor(&mut crate::jni::JniEnv::new(&mut runtime.heap),
            &[Value::Object(canvas), Value::Object(bitmap)]).unwrap();
        let draw = runtime.jni.find("Landroid/graphics/Canvas;", "drawColor", "(I)V").unwrap().clone();
        draw(&mut crate::jni::JniEnv::new(&mut runtime.heap),
            &[Value::Object(canvas), Value::Int(0xff112233u32 as i32)]).unwrap();

        runtime.flush_guest_bitmap_canvases().unwrap();
        for index in 0..4 {
            assert_eq!(runtime.heap.get_array_element(pixels, index).unwrap(),
                Value::Int(0xff112233u32 as i32));
        }
        // A second flush with an empty queue must leave the pixels untouched.
        runtime.flush_guest_bitmap_canvases().unwrap();
        assert_eq!(runtime.heap.get_array_element(pixels, 0).unwrap(),
            Value::Int(0xff112233u32 as i32));
    }
}


#[cfg(test)]
mod managed_view_input_tests {
    use super::*;

    #[test]
    fn dex_resource_static_values_are_seeded_before_any_sget() {
        let descriptor = "Ltest/R$string;";
        let mut runtime = AndroidRuntime::new("com.test");
        runtime.class_loader.classes.insert(descriptor.into(), crate::loader::LoadedClass {
            descriptor: descriptor.into(),
            super_descriptor: None,
            interface_descriptors: Vec::new(),
            access_flags: 0x0011,
            init_state: crate::loader::ClassInitState::NotInitialized,
            static_fields: std::collections::HashMap::from([
                ("instructions".into(), crate::types::Value::Int(0x7f0e001c)),
            ]),
            instance_field_names: Vec::new(),
            field_definitions: Vec::new(),
            direct_methods: Vec::new(),
            virtual_methods: Vec::new(),
        });

        runtime.seed_loaded_static_fields();

        assert_eq!(
            runtime.static_fields.get(&(descriptor.into(), "instructions".into())),
            Some(&crate::types::Value::Int(0x7f0e001c)),
        );
    }

    #[test]
    fn guest_display_size_matches_host_surface_and_android_metrics() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        runtime.set_display_size(1242, 2688).unwrap();

        assert_eq!((runtime.surface.width, runtime.surface.height), (1242, 2688));
        assert_eq!((runtime.display_metrics.width_pixels, runtime.display_metrics.height_pixels), (1242, 2688));
        let display = crate::resources::DisplayInfo::from(&runtime.display_metrics);
        assert_eq!((display.width_pixels, display.height_pixels), (1242, 2688));
    }

    #[test]
    fn invalid_guest_display_size_is_rejected_without_resizing_surface() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        assert!(runtime.set_display_size(0, 2688).is_err());
        assert!(runtime.set_display_size(100_000, 100_000).is_err());
        assert_eq!((runtime.surface.width, runtime.surface.height), (1080, 1920));
    }

    #[test]
    fn android_screen_orientation_constants_map_to_correct_display_axes() {
        assert_eq!(android_screen_orientation(0), Some(ScreenOrientation::Landscape));
        assert_eq!(android_screen_orientation(1), Some(ScreenOrientation::Portrait));
        assert_eq!(android_screen_orientation(6), Some(ScreenOrientation::Landscape));
        assert_eq!(android_screen_orientation(7), Some(ScreenOrientation::Portrait));
        assert_eq!(android_screen_orientation(8), Some(ScreenOrientation::Landscape));
        assert_eq!(android_screen_orientation(9), Some(ScreenOrientation::Portrait));
        assert_eq!(android_screen_orientation(11), Some(ScreenOrientation::Landscape));
        assert_eq!(android_screen_orientation(12), Some(ScreenOrientation::Portrait));
        assert_eq!(android_screen_orientation(4), None);
        assert_eq!(android_screen_orientation(10), None);
    }

    #[test]
    fn system_load_library_only_succeeds_for_fully_initialized_modules() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        let handler = runtime.jni.find(
            "Ljava/lang/System;", "loadLibrary", "(Ljava/lang/String;)V"
        ).unwrap().clone();
        let library_name = runtime.heap.allocate_string("agent").unwrap();
        let mut env = crate::jni::JniEnv::new(&mut runtime.heap);
        assert!(handler(&mut env, &[Value::Object(library_name)]).is_err());
        drop(env);

        runtime.native_library_ready.lock().unwrap().insert("libagent.so".into());
        let mut env = crate::jni::JniEnv::new(&mut runtime.heap);
        assert_eq!(handler(&mut env, &[Value::Object(library_name)]).unwrap(), None);
    }

    #[test]
    fn external_activity_intents_are_rejected_without_mutating_backstack() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        let intent = Intent::new(Some(Intent::ACTION_VIEW))
            .with_component("android.settings", "Settings");
        let result = runtime.dispatch_activity_intent(intent);
        assert!(result.is_err());
        assert_eq!(runtime.activity_manager.activity_count(), 0);
        assert!(runtime.active_activity_obj.is_none());
    }

    #[test]
    fn back_on_empty_task_clears_stale_activity_and_input_state() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        runtime.active_activity_obj = Some(77);
        runtime.active_activity_class = Some("Ltest/StaleActivity;".to_string());
        runtime.pressed_view = Some(9);
        runtime.focused_edit_text = Some(10);
        assert!(!runtime.handle_activity_back_pressed().unwrap());
        assert!(runtime.active_activity_obj.is_none());
        assert!(runtime.active_activity_class.is_none());
        assert!(runtime.pressed_view.is_none());
        assert!(runtime.focused_edit_text.is_none());
    }

    #[test]
    fn custom_canvas_view_touch_bounds_match_guest_surface() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        let view = runtime.heap.allocate_instance("Lgame/BoardView;").unwrap();
        let listener = runtime.heap.allocate_instance("Lgame/InputListener;").unwrap();
        runtime.heap.set_instance_field(view, "mEnabled", Value::Int(1)).unwrap();
        runtime.heap.set_instance_field(view, "mOnTouchListener", Value::Object(listener)).unwrap();
        runtime.rendered_view_bounds = vec![(view, RectF::new(0.0, 0.0, 0.0, 0.0))];

        runtime.align_custom_view_touch_bounds(view);

        assert_eq!(runtime.hit_test_clickable_view(540.0, 960.0), Some(view));
    }

    #[test]
    fn hit_testing_finds_topmost_enabled_view_with_click_listener() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        let root = runtime.heap.allocate_instance("Landroid/widget/LinearLayout;").unwrap();
        let button = runtime.heap.allocate_instance("Landroid/widget/TextView;").unwrap();
        let listener = runtime.heap.allocate_instance("Ltest/CalculatorClickListener;").unwrap();
        runtime.heap.set_instance_field(button, "mOnClickListener", Value::Object(listener)).unwrap();
        runtime.heap.set_instance_field(button, "mEnabled", Value::Int(1)).unwrap();
        runtime.rendered_view_bounds = vec![
            (root, RectF::new(0.0, 0.0, 1080.0, 1920.0)),
            (button, RectF::new(100.0, 300.0, 500.0, 600.0)),
        ];

        assert_eq!(runtime.hit_test_clickable_view(250.0, 450.0), Some(button));
        assert_eq!(runtime.hit_test_clickable_view(700.0, 450.0), None);
    }

    #[test]
    fn disabled_view_is_not_a_click_target() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        let button = runtime.heap.allocate_instance("Landroid/widget/TextView;").unwrap();
        let listener = runtime.heap.allocate_instance("Ltest/CalculatorClickListener;").unwrap();
        runtime.heap.set_instance_field(button, "mOnClickListener", Value::Object(listener)).unwrap();
        runtime.heap.set_instance_field(button, "mEnabled", Value::Int(0)).unwrap();
        runtime.rendered_view_bounds = vec![(button, RectF::new(0.0, 0.0, 100.0, 100.0))];

        assert_eq!(runtime.hit_test_clickable_view(50.0, 50.0), None);
    }
}


/// Borrowed (packed int[]) or converted (boxed values) view of a Bitmap pixel array.
/// The packed case, used by every Bitmap, copies nothing.
fn bitmap_pixels_view(object: &crate::heap::HeapObject, pixel_count: usize) -> Option<std::borrow::Cow<'_, [u32]>> {
    match object {
        crate::heap::HeapObject::Array(array) if array.elements.len() == pixel_count => {
            if let Some(ints) = array.elements.as_ints() {
                // i32 and u32 share size and alignment; this reinterprets the pixel bits only.
                let view = unsafe { std::slice::from_raw_parts(ints.as_ptr() as *const u32, ints.len()) };
                Some(std::borrow::Cow::Borrowed(view))
            } else {
                Some(std::borrow::Cow::Owned(array.elements.iter().map(|value| value.as_int() as u32).collect()))
            }
        }
        _ => None,
    }
}

/// A3 memory residency coverage: staging images are dropped once the shared
/// guest process owns the bytes, the resident size is reported, and a second
/// finish_native_loading call can never re-read released buffers.
#[cfg(test)]
mod native_budget_tests {
    use super::*;
    use crate::bionic::LoadedNativeModule;
    use stride_elf_inspector::{DynamicSymbol, ElfArchitecture, Relocation, RelocationKind};
    use stride_native_loader::NativeImagePlan;

    fn linkable_module(name: &str) -> LoadedNativeModule {
        let load_bias = 0x0000_7000_0000_0000u64;
        LoadedNativeModule {
            name: name.to_string(),
            architecture: ElfArchitecture::Aarch64,
            plan: NativeImagePlan {
                load_bias,
                image_virtual_start: 0,
                image_size: 16,
                pages: Vec::new(),
                segment_copies: Vec::new(),
                architecture: ElfArchitecture::Aarch64,
                tls_template: None,
            },
            mapped_image: vec![0x41; 16],
            relocations: Vec::new(),
            dynamic_symbols: vec![
                DynamicSymbol { index: 0, name: String::new(), value: 0, size: 0, binding: 0, symbol_type: 0, section_index: 0 },
            ],
            load_bias,
            exported_symbols: HashMap::new(),
            needed_libraries: Vec::new(),
            dynamic_tags: Vec::new(),
            has_jni_onload: false,
            jni_onload_address: None,
            tls_template: None,
            tls_symbols: HashMap::new(),
        }
    }

    #[test]
    fn finish_native_loading_releases_staging_and_reports_residency() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        runtime.native_linker.modules.insert("libok.so".to_string(), linkable_module("libok.so"));
        runtime.native_linker.loaded_order.push("libok.so".to_string());
        assert_eq!(runtime.native_linker.staging_bytes(), 16);

        let blockers = runtime.finish_native_loading();
        assert_eq!(blockers, 0, "fully resolved module graph has no blockers");
        assert!(runtime.native_process.is_some(), "shared process built");
        assert_eq!(runtime.native_linker.staging_bytes(), 0, "staging images dropped");
        assert!(runtime.native_linker.staging_images_released);
        let resident = runtime.native_process.as_ref().unwrap().resident_bytes();
        assert!(resident > 0, "resident accounting reports the backing Vec size");

        let snapshot = runtime.diagnostics.snapshot();
        let ready = snapshot.iter().find(|record| record.code.as_deref() == Some("SHARED_NATIVE_PROCESS_READY"))
            .expect("process-ready diagnostic recorded");
        assert!(ready.details.as_deref().unwrap_or("").contains("guest_resident_bytes="),
            "resident bytes are part of the session log: {:?}", ready.details);
        let released = snapshot.iter().find(|record| record.code.as_deref() == Some("NATIVE_STAGING_IMAGES_RELEASED"))
            .expect("release diagnostic recorded");
        assert!(released.details.as_deref().unwrap_or("").contains("released_bytes=16"),
            "released byte count is exact: {:?}", released.details);
    }

    #[test]
    fn finish_native_loading_is_idempotent_after_staging_release() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        runtime.native_linker.modules.insert("libonce.so".to_string(), linkable_module("libonce.so"));
        runtime.native_linker.loaded_order.push("libonce.so".to_string());
        let first = runtime.finish_native_loading();
        assert_eq!(first, 0);
        assert!(runtime.native_linker.staging_images_released);

        // A second call must not attempt to rebuild from released buffers.
        let second = runtime.finish_native_loading();
        assert_eq!(second, first, "idempotent return of the recorded blocker count");
        let snapshot = runtime.diagnostics.snapshot();
        assert!(snapshot.iter().any(|record| record.code.as_deref() == Some("NATIVE_LOADING_ALREADY_FINALIZED")),
            "repeat finalization is logged, not silently ignored");
        let release_count = snapshot.iter()
            .filter(|record| record.code.as_deref() == Some("NATIVE_STAGING_IMAGES_RELEASED"))
            .count();
        assert_eq!(release_count, 1, "images are released exactly once");
        assert!(runtime.native_process.is_some(), "the process from the first call is kept");
    }

    #[test]
    fn memory_limit_process_failure_names_budget_and_staging_totals() {
        let mut runtime = AndroidRuntime::new("com.stride.test");
        // A module whose staged image is bigger than the guest budget: building
        // one process for it must fail with the exact numbers in the log.
        let load_bias = 0x0000_7000_0000_0000u64;
        let oversized = {
            let mut module = linkable_module("libhuge.so");
            module.mapped_image = vec![0u8; crate::arm64_guest::MAX_GUEST_MEMORY + 4096];
            module.plan.image_size = module.mapped_image.len() as u64;
            module
        };
        let staged = oversized.mapped_image.len() as u64;
        runtime.native_linker.modules.insert("libhuge.so".to_string(), oversized);
        runtime.native_linker.loaded_order.push("libhuge.so".to_string());

        let blockers = runtime.finish_native_loading();
        assert_eq!(blockers, 0, "no unresolved dependencies; the failure is the size");
        assert!(runtime.native_process.is_none(), "process build must fail closed");
        assert!(!runtime.native_linker.staging_images_released, "nothing is released on failure");
        let snapshot = runtime.diagnostics.snapshot();
        let failure = snapshot.iter().find(|record| record.code.as_deref() == Some("SHARED_NATIVE_PROCESS_BUILD_FAILED"))
            .expect("build failure recorded");
        let details = failure.details.as_deref().unwrap_or("");
        assert!(details.contains("MemoryLimit"), "names the exact error: {details}");
        assert!(details.contains(&format!("staging images total {}", staged)), "names the staging total: {details}");
        assert!(details.contains(&format!("guest budget {}", crate::arm64_guest::MAX_GUEST_MEMORY)), "names the budget: {details}");
    }
}
