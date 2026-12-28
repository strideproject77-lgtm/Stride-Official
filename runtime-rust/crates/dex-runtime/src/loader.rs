//! Multi-DEX Class Loading, Linking, and Class Initialization Engine.
//!
//! Handles class definitions across one or more DEX files, links class hierarchies,
//! resolves method/field references, and executes static initializers (<clinit>).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use stride_dex_inspector::classes::{ClassInventory, inspect_classes_for_loading};
use stride_dex_inspector::read_code_item;
use stride_dex_inspector::classes::validate_method_register_layout;
use stride_dex_inspector::{validate_register_operands, register_operand_failure_context};
use crate::hierarchy::{ClassHierarchy, RuntimeClass};
use crate::interpreter::{MethodCode, ArtVm, ExecutionStopReason};
use crate::heap::ManagedHeap;
use crate::sync::MonitorTable;
use crate::jni::JniNativeRegistry;
use crate::types::Value;
use crate::exceptions::{TryBlock, CatchHandler};
use crate::diagnostics::{DiagnosticSeverity, RuntimeDiagnostics};

/// Initialization state of a class in the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassInitState {
    NotInitialized,
    Initializing,
    Initialized,
    Error,
}

/// A loaded method in the Multi-DEX class loader.
#[derive(Debug, Clone)]
pub struct LoadedMethod {
    pub method_id: u32,
    pub class_descriptor: String,
    pub name: String,
    pub prototype: String,
    pub access_flags: u32,
    pub is_direct: bool,
    pub code: Option<MethodCode>,
}

/// A loaded class in the Multi-DEX class loader.
#[derive(Debug, Clone)]
pub struct LoadedClass {
    pub descriptor: String,
    pub super_descriptor: Option<String>,
    pub interface_descriptors: Vec<String>,
    pub access_flags: u32,
    pub init_state: ClassInitState,
    pub static_fields: HashMap<String, Value>,
    pub instance_field_names: Vec<String>,
    /// Complete field declarations (name, type, flags, staticness) kept for
    /// reflection: `Class.getDeclaredField(s)` and `Field.get/set` walk the
    /// runtime hierarchy, which previously saw methods only.
    pub field_definitions: Vec<stride_dex_inspector::classes::FieldDefinition>,
    pub direct_methods: Vec<u32>,
    pub virtual_methods: Vec<u32>,
}

/// Multi-DEX Class Loader that manages loaded classes, methods, and hierarchies.
pub struct AppClassLoader {
    pub classes: HashMap<String, LoadedClass>,
    pub methods_by_id: HashMap<u32, LoadedMethod>,
    pub method_lookup: Arc<HashMap<(String, String, String), u32>>,
    pub next_method_id: u32,
    pub dex_inventories: Vec<Arc<ClassInventory>>,
    /// DEX-local identifier tables are selected by the method currently executing.
    pub method_dex_indices: Arc<HashMap<u32, usize>>,
    /// `(method count, code map)` built on demand and shared by every execution.
    code_cache: Mutex<Option<(usize, Arc<HashMap<u32, MethodCode>>)>>,
    pub string_pool: Vec<String>,
}

impl AppClassLoader {
    pub fn new() -> Self {
        Self {
            classes: HashMap::new(),
            methods_by_id: HashMap::new(),
            method_lookup: Arc::default(),
            next_method_id: 1,
            dex_inventories: Vec::new(),
            method_dex_indices: Arc::default(),
            code_cache: Mutex::new(None),
            string_pool: Vec::new(),
        }
    }

    /// Loads a DEX binary without a session recorder (useful for isolated loader tests).
    pub fn load_dex(&mut self, dex_bytes: &[u8]) -> Result<usize, String> {
        self.load_dex_internal(dex_bytes, None)
    }

    /// Loads a DEX binary and records parser, duplicate-definition and code-item faults.
    pub fn load_dex_with_diagnostics(
        &mut self,
        dex_bytes: &[u8],
        diagnostics: &RuntimeDiagnostics,
    ) -> Result<usize, String> {
        self.load_dex_internal(dex_bytes, Some(diagnostics))
    }

    fn load_dex_internal(
        &mut self,
        dex_bytes: &[u8],
        diagnostics: Option<&RuntimeDiagnostics>,
    ) -> Result<usize, String> {
        let inventory = match inspect_classes_for_loading(dex_bytes) {
            Ok(inventory) => inventory,
            Err(error) => {
                let detail = format!("DEX class inspection failed: {:?}", error);
                if let Some(diagnostics) = diagnostics {
                    diagnostics.record_detailed(
                        DiagnosticSeverity::RuntimeError, "DexLoader", "DEX_CLASS_INSPECTION_FAILED",
                        "DEX metadata inspection failed", Some(&detail),
                        Some("Use the reported method_id, code_item offset and DecodeError to identify the unsupported opcode, malformed branch/payload, or invalid register operand"),
                    );
                }
                return Err(detail);
            }
        };

        // Audit the complete parsed inventory before staging any class or method.
        if let Err(error) = stride_dex_inspector::inventory_audit::audit_inventory(&inventory) {
            let detail = format!("DEX inventory audit failed: {:?}", error);
            if let Some(diagnostics) = diagnostics {
                diagnostics.record_detailed(
                    DiagnosticSeverity::RuntimeError,
                    "DexLoader",
                    "DEX_INVENTORY_AUDIT_FAILED",
                    "DEX metadata failed the inventory audit",
                    Some(&detail),
                    Some("Inspect class, method, field and type descriptors before retrying package loading"),
                );
            }
            return Err(detail);
        }

        // ART multidex semantics: a class defined in several DEX inputs resolves to
        // the FIRST definition seen; later duplicates are skipped, never fatal.
        // Real-world multidex packages (e.g. Subway Surfers 3.73: Lkotlin/Metadata;)
        // legitimately ship duplicates across classes*.dex, so reject nothing here.
        let mut seen_classes = HashSet::new();
        let mut duplicates = HashSet::new();
        for class_def in &inventory.classes {
            let descriptor = class_def.descriptor.as_str();
            if self.classes.contains_key(descriptor) || !seen_classes.insert(descriptor.to_owned()) {
                duplicates.insert(descriptor.to_owned());
            }
        }
        if !duplicates.is_empty() {
            if let Some(diagnostics) = diagnostics {
                let mut samples: Vec<&str> = duplicates.iter().map(String::as_str).collect();
                samples.sort_unstable();
                let sample_list = samples.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
                diagnostics.record_detailed(
                    DiagnosticSeverity::Warning, "ClassLoader", "DUPLICATE_CLASS_SKIPPED",
                    "Duplicate class definitions skipped (first definition wins, ART multidex semantics)",
                    Some(&format!(
                        "{} duplicate class definition(s) in this DEX were skipped; first definitions kept. Samples: {}{}",
                        duplicates.len(), sample_list,
                        if samples.len() > 5 { " …" } else { "" }
                    )),
                    Some("Later definitions lose to earlier DEX inputs, matching Android ART; no action needed"),
                );
            }
        }

        // Stage every registration locally. Even the practically unreachable method-ID
        // overflow path must not leave half of a DEX registered in the live loader.
        let mut classes_loaded = 0;
        let dex_index = self.dex_inventories.len();
        let mut next_method_id = self.next_method_id;
        let mut pending_classes = HashMap::new();
        let mut pending_methods = HashMap::new();
        let mut pending_method_lookup = HashMap::new();
        let mut pending_method_dex_indices = HashMap::new();

        let link_index = stride_dex_inspector::link_verifier::LinkIndex::new(&inventory);
        for class_def in &inventory.classes {
            let descriptor = class_def.descriptor.clone();
            // First definition wins: skip classes already provided by an earlier
            // DEX input or earlier in this same DEX (ART multidex semantics).
            if duplicates.contains(&descriptor) {
                continue;
            }
            // DEX superclass_idx is a type_idx, not a class_def_idx.
            // Resolve against the owning DEX type table, including external parents.
            let super_descriptor = class_def.superclass_index
                .and_then(|idx| inventory.type_descriptors.get(idx as usize).cloned());

            let mut static_fields = HashMap::new();
            let mut instance_field_names = Vec::new();

            for field in &class_def.fields {
                if field.is_static {
                    static_fields.insert(
                        field.name.clone(),
                        Value::Int(field.initial_int_value.unwrap_or(0)),
                    );
                } else {
                    instance_field_names.push(field.name.clone());
                }
            }

            let mut direct_methods = Vec::new();
            let mut virtual_methods = Vec::new();

            for m in &class_def.methods {
                let mid = next_method_id;
                let Some(next_id) = next_method_id.checked_add(1) else {
                    let detail = format!("Runtime method ID space exhausted while loading {}->{}{}", descriptor, m.name, m.prototype);
                    if let Some(diagnostics) = diagnostics {
                        diagnostics.record_detailed(
                            DiagnosticSeverity::FatalCrash, "ClassLoader", "METHOD_ID_SPACE_EXHAUSTED",
                            "Runtime method ID counter overflowed", Some(&detail),
                            Some("Stop loading this package; reduce method count or widen the runtime method-ID representation"),
                        );
                    }
                    return Err(detail);
                };
                next_method_id = next_id;
                let code = if m.code_offset != 0 {
                    match read_code_item(dex_bytes, m.code_offset) {
                        Ok(item) => {
                            let code_units: Vec<u16> = item.instructions.chunks_exact(2)
                                .map(|chunk| u16::from_le_bytes([chunk[0], chunk[1]]))
                                .collect();
                            let handler_pcs: Vec<usize> = item.try_blocks.iter()
                                .flat_map(|block| block.handlers.iter())
                                .map(|handler| handler.target_pc)
                                .collect();
                            let validation = validate_method_register_layout(
                                item.registers_size, item.ins_size, m.access_flags, &m.prototype,
                            )
                            .map_err(|error| format!("register layout: {:?}", error))
                            .and_then(|_| {
                                validate_register_operands(item.instructions, item.registers_size)
                                    .map_err(|error| format!("register operands: {:?}", error))
                            })
                            .and_then(|_| {
                                stride_dex_inspector::verifier::verify_method(
                                    &code_units,
                                    item.registers_size,
                                    item.ins_size,
                                    m.access_flags,
                                    &m.prototype,
                                    &handler_pcs,
                                )
                                .map_err(|error| format!("DEX structural verification: {:?}", error))
                            })
                            .and_then(|_| {
                                stride_dex_inspector::link_verifier::verify_method_links_indexed(
                                    &code_units,
                                    &link_index,
                                )
                                .map(|_| ())
                                .map_err(|error| format!("DEX linkage verification: {:?}", error))
                            });
                            if let Err(error) = validation {
                                if let Some(diagnostics) = diagnostics {
                                    diagnostics.record_detailed(
                                        DiagnosticSeverity::Warning, "DexLoader", "DEX_METHOD_VERIFICATION_REJECTED",
                                        "DEX method failed structural or linkage verification",
                                        Some(&format!(
                                            "{}->{}{} code_offset={} registers_size={} ins_size={} outs_size={} access_flags=0x{:04x} error={} {}",
                                            descriptor, m.name, m.prototype, m.code_offset,
                                            item.registers_size, item.ins_size, item.outs_size,
                                            m.access_flags, error,
                                            register_operand_failure_context(item.instructions, item.registers_size)
                                                .unwrap_or_else(|| "instruction_context=unavailable (failure may be incoming-layout validation)".to_owned())
                                        )),
                                        Some("Check incoming argument word counts and every encoded register operand; this method will not execute"),
                                    );
                                }
                                None
                            } else {
                                let units = code_units;
                                let mut try_blocks = Vec::with_capacity(item.try_blocks.len());
                                for raw_block in &item.try_blocks {
                                    let mut handlers = Vec::with_capacity(raw_block.handlers.len());
                                    for raw_handler in &raw_block.handlers {
                                        let catch_type = match raw_handler.type_index {
                                            Some(type_index) => Some(
                                                inventory.type_descriptors.get(type_index as usize)
                                                    .cloned()
                                                    .ok_or_else(|| format!(
                                                        "Invalid catch type index {} in {}->{}{}",
                                                        type_index, descriptor, m.name, m.prototype
                                                    ))?
                                            ),
                                            None => None,
                                        };
                                        handlers.push(CatchHandler {
                                            catch_type,
                                            target_pc: raw_handler.target_pc,
                                        });
                                    }
                                    try_blocks.push(TryBlock {
                                        start_pc: raw_block.start_pc,
                                        end_pc: raw_block.end_pc,
                                        handlers,
                                    });
                                }
                                Some(MethodCode {
                                    class_descriptor: descriptor.clone(),
                                    name: m.name.clone(),
                                    prototype: m.prototype.clone(),
                                    code_units: units,
                                    registers_size: item.registers_size as usize,
                                    ins_size: item.ins_size as usize,
                                    try_blocks,
                                })
                            }
                        }
                        Err(error) => {
                            if let Some(diagnostics) = diagnostics {
                                diagnostics.record_detailed(
                                    DiagnosticSeverity::Warning, "DexLoader", "DEX_CODE_ITEM_REJECTED",
                                    "Method code item could not be decoded; method metadata was retained without executable code",
                                    Some(&format!(
                                        "{}->{}{} code_offset={} error={:?}",
                                        descriptor, m.name, m.prototype, m.code_offset, error
                                    )),
                                    Some("Inspect code-item bounds, instruction length, try/catch data and DEX integrity; this method will not execute"),
                                );
                            }
                            None
                        },
                    }
                } else {
                    None
                };

                let loaded_m = LoadedMethod {
                    method_id: mid,
                    class_descriptor: descriptor.clone(),
                    name: m.name.clone(),
                    prototype: m.prototype.clone(),
                    access_flags: m.access_flags,
                    is_direct: m.is_direct,
                    code,
                };

                pending_methods.insert(mid, loaded_m);
                pending_method_dex_indices.insert(mid, dex_index);
                pending_method_lookup.insert(
                    (descriptor.clone(), m.name.clone(), m.prototype.clone()),
                    mid,
                );

                if m.is_direct {
                    direct_methods.push(mid);
                } else {
                    virtual_methods.push(mid);
                }
            }

            let loaded_class = LoadedClass {
                descriptor: descriptor.clone(),
                super_descriptor,
                interface_descriptors: class_def.interface_descriptors.clone(),
                access_flags: class_def.access_flags,
                init_state: ClassInitState::NotInitialized,
                static_fields,
                instance_field_names,
                field_definitions: class_def.fields.clone(),
                direct_methods,
                virtual_methods,
            };

            pending_classes.insert(descriptor, loaded_class);
            classes_loaded += 1;
        }

        // Commit only after every class and method has been staged successfully.
        self.classes.extend(pending_classes);
        self.methods_by_id.extend(pending_methods);
        Arc::make_mut(&mut self.method_lookup).extend(pending_method_lookup);
        Arc::make_mut(&mut self.method_dex_indices).extend(pending_method_dex_indices);
        self.next_method_id = next_method_id;
        self.dex_inventories.push(Arc::new(inventory));
        Ok(classes_loaded)
    }

    /// Links all loaded classes into the given ClassHierarchy.
    pub fn link_hierarchy(&self, hierarchy: &mut ClassHierarchy) {
        for (desc, class) in &self.classes {
            let super_name = class.super_descriptor.as_deref().or(Some("Ljava/lang/Object;"));
            let mut rt_class = RuntimeClass::new(desc, super_name);
            rt_class.interface_descriptors = class.interface_descriptors.clone();
            rt_class.access_flags = class.access_flags;
            for &mid in &class.virtual_methods {
                if let Some(m) = self.methods_by_id.get(&mid) {
                    rt_class.register_method_with_flags(&m.name, &m.prototype, mid, false, m.access_flags);
                }
            }
            for &mid in &class.direct_methods {
                if let Some(m) = self.methods_by_id.get(&mid) {
                    rt_class.register_method_with_flags(&m.name, &m.prototype, mid, true, m.access_flags);
                }
            }
            // Reflection (getDeclaredField/getField/getDeclaredFields, and via
            // sun.misc.Unsafe bridges) resolves fields through the runtime
            // hierarchy, so every DEX field declaration must be registered here.
            // Field names with '$' (kotlinx.atomicfu's `_state$volatile`) are
            // ordinary DEX identifiers and are linked verbatim.
            for field in &class.field_definitions {
                rt_class.fields.insert(field.name.clone(), field.clone());
            }
            hierarchy.register_class(rt_class);
        }
    }

    /// Finds a method ID by class descriptor, method name, and prototype.
    pub fn find_method(&self, class: &str, name: &str, proto: &str) -> Option<u32> {
        self.method_lookup.get(&(class.to_string(), name.to_string(), proto.to_string())).copied()
    }

    /// Resolves an instance callback through the concrete class, its
    /// superclasses, and implemented interfaces (including default methods).
    pub fn find_method_in_hierarchy(&self, class: &str, name: &str, proto: &str) -> Option<u32> {
        let mut pending = vec![class.to_owned()];
        let mut visited = std::collections::HashSet::new();
        while let Some(owner) = pending.pop() {
            if !visited.insert(owner.clone()) {
                continue;
            }
            if let Some(method_id) = self.find_method(&owner, name, proto) {
                return Some(method_id);
            }
            if let Some(loaded_class) = self.classes.get(&owner) {
                // Search class inheritance before interface defaults, matching
                // normal virtual-method resolution precedence.
                pending.extend(loaded_class.interface_descriptors.iter().cloned());
                if let Some(superclass) = loaded_class.super_descriptor.as_ref() {
                    pending.push(superclass.clone());
                }
            }
        }
        None
    }

    /// Loaded methods in the format consumed by ArtVm. The map is built once and
    /// shared until another DEX is loaded or the method count changes; callers
    /// that replace method code in place must do so before the first export.
    pub fn export_method_codes(&mut self) -> Arc<HashMap<u32, MethodCode>> {
        // Method bodies are MOVED out of `methods_by_id` into the shared map instead of
        // cloned, so each body is resident once. Loading another DEX only adds entries.
        let cache = self.code_cache.get_mut().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_, map) = cache.get_or_insert_with(|| (0, Arc::new(HashMap::new())));
        let mut moved = Vec::new();
        for (id, loaded) in self.methods_by_id.iter_mut() {
            if let Some(code) = loaded.code.take() {
                moved.push((*id, code));
            }
        }
        if !moved.is_empty() {
            Arc::make_mut(map).extend(moved);
        }
        map.clone()
    }

    /// Approximate resident bytes of parsed DEX structures (diagnostics only).
    pub fn approx_resident_bytes(&self) -> usize {
        let mut total = 0usize;
        for m in self.methods_by_id.values() {
            total += 96 + m.class_descriptor.len() + m.name.len() + m.prototype.len();
            if let Some(c) = &m.code { total += c.code_units.len() * 2; }
        }
        if let Ok(cache) = self.code_cache.lock() {
            if let Some((_, map)) = cache.as_ref() {
                for c in map.values() { total += 96 + c.code_units.len() * 2 + c.class_descriptor.len() + c.name.len() + c.prototype.len(); }
            }
        }
        total + self.classes.len() * 200 + self.method_lookup.len() * 96
    }

    /// True only when an interface declares at least one concrete instance
    /// method. Static, private and abstract methods do not count as defaults.
    fn interface_declares_default_method(&self, descriptor: &str) -> bool {
        let Some(class) = self.classes.get(descriptor) else { return false; };
        if class.access_flags & 0x0200 == 0 { return false; }
        class.virtual_methods.iter().any(|method_id| {
            let Some(method) = self.methods_by_id.get(method_id) else { return false; };
            let flags = method.access_flags;
            let is_abstract = flags & 0x0400 != 0;
            let is_static = flags & 0x0008 != 0;
            let is_private = flags & 0x0002 != 0;
            !is_abstract && !is_static && !is_private
                && method.name != "<init>" && method.name != "<clinit>"
        })
    }

    /// Initialize superinterfaces that declare default methods, depth-first.
    fn initialize_default_interfaces(
        &mut self, interfaces: &[String], visited: &mut HashSet<String>,
        heap: &mut ManagedHeap, hierarchy: &mut ClassHierarchy,
        monitors: &mut MonitorTable, jni: &mut JniNativeRegistry,
        static_fields: &mut HashMap<(String, String), Value>, strings: &[String],
        diagnostics: Option<&RuntimeDiagnostics>,
    ) -> Result<(), String> {
        for descriptor in interfaces {
            if !visited.insert(descriptor.clone()) { continue; }
            let parents = self.classes.get(descriptor)
                .map(|class| class.interface_descriptors.clone())
                .unwrap_or_default();
            self.initialize_default_interfaces(
                &parents, visited, heap, hierarchy, monitors, jni, static_fields, strings,
                diagnostics,
            )?;
            if self.interface_declares_default_method(descriptor) {
                self.initialize_class(
                    descriptor, heap, hierarchy, monitors, jni, static_fields, strings, diagnostics,
                )?;
            }
        }
        Ok(())
    }

    /// Runs `<clinit>` static class initializers for a class if not already initialized.
    pub fn initialize_class(
        &mut self,
        class_descriptor: &str,
        heap: &mut ManagedHeap,
        hierarchy: &mut ClassHierarchy,
        monitors: &mut MonitorTable,
        jni: &mut JniNativeRegistry,
        static_fields: &mut HashMap<(String, String), Value>,
        strings: &[String],
        diagnostics: Option<&RuntimeDiagnostics>,
    ) -> Result<(), String> {
        // The interpreter may already have initialized this class on first use.
        if hierarchy.get_class(class_descriptor).is_some_and(|class| class.is_initialized) {
            if let Some(class) = self.classes.get_mut(class_descriptor) {
                if class.init_state == ClassInitState::NotInitialized {
                    class.init_state = ClassInitState::Initialized;
                }
            }
        }

        let state = self.classes.get(class_descriptor).map(|c| c.init_state);
        match state {
            Some(ClassInitState::Initialized) | Some(ClassInitState::Initializing) => return Ok(()),
            Some(ClassInitState::Error) => {
                return Err(format!(
                    "Class initialization previously failed; refusing unsafe retry: {}",
                    class_descriptor
                ));
            }
            None => return Ok(()), // External / framework class
            Some(ClassInitState::NotInitialized) => {}
        }

        if let Some(c) = self.classes.get_mut(class_descriptor) {
            c.init_state = ClassInitState::Initializing;
        }

        // Initialize superclass first
        let super_desc = self.classes.get(class_descriptor).and_then(|c| c.super_descriptor.clone());
        if let Some(ref superclass) = super_desc {
            if let Err(error) = self.initialize_class(superclass, heap, hierarchy, monitors, jni, static_fields, strings, diagnostics) {
                if let Some(class) = self.classes.get_mut(class_descriptor) {
                    class.init_state = ClassInitState::Error;
                }
                return Err(format!(
                    "Superclass initialization failed ({} -> {}): {}",
                    class_descriptor, superclass, error
                ));
            }
        }

        // Initialize recursively inherited superinterfaces that declare default methods.
        // Initializing an interface itself does not initialize its parent interfaces.
        let is_interface = self.classes.get(class_descriptor)
            .map(|class| class.access_flags & 0x0200 != 0).unwrap_or(false);
        if !is_interface {
            let interfaces = self.classes.get(class_descriptor)
                .map(|class| class.interface_descriptors.clone()).unwrap_or_default();
            let mut visited_interfaces = HashSet::new();
            if let Err(error) = self.initialize_default_interfaces(
                &interfaces, &mut visited_interfaces, heap, hierarchy, monitors, jni,
                static_fields, strings, diagnostics,
            ) {
                if let Some(class) = self.classes.get_mut(class_descriptor) {
                    class.init_state = ClassInitState::Error;
                }
                return Err(format!(
                    "Default-method interface initialization failed for {}: {}",
                    class_descriptor, error
                ));
            }
        }

        // Install DEX-encoded static field constants before <clinit>. Android's
        // generated R classes store resource IDs in class_def_item static_values;
        // without copying them into the shared ART field store, every R field
        // reads as zero even though the DEX metadata contains the real ID.
        let initial_static_fields: Vec<(String, Value)> = self.classes.get(class_descriptor)
            .map(|class| class.static_fields.iter()
                .map(|(name, value)| (name.clone(), *value))
                .collect())
            .unwrap_or_default();
        for (name, value) in initial_static_fields {
            static_fields.entry((class_descriptor.to_owned(), name)).or_insert(value);
        }

        if let Some(class) = hierarchy.get_class_mut(class_descriptor) {
            class.is_initialized = true;
        }

        // Look for <clinit>()V
        let clinit_id = self.find_method(class_descriptor, "<clinit>", "()V");
        if let Some(mid) = clinit_id {
            let runtime_method_id = mid;
            let method_map = self.export_method_codes();
            let metadata = self.dex_inventories.first().cloned();
            let dex_strings = metadata.as_ref().map(|inventory| inventory.strings.as_slice()).unwrap_or(strings);
            let method_lookup = self.method_lookup.clone();
            let dex_inventories = self.dex_inventories.clone();
            let method_dex_indices = self.method_dex_indices.clone();
            let mut vm = ArtVm::new(heap, hierarchy, monitors, jni, &method_map, dex_strings);
            vm.attach_multi_dex_metadata(&dex_inventories, &method_dex_indices);
            if let Some(inventory) = metadata.as_ref() {
                vm.attach_dex_metadata(&inventory.type_descriptors, &inventory.field_references);
                vm.attach_method_resolver(&inventory.method_references, &method_lookup);
            }
            vm.attach_static_fields(static_fields);
            if let Some(diagnostics) = diagnostics {
                vm.attach_diagnostics(diagnostics);
            }
            let execution_result = vm.execute_method(runtime_method_id, &[], 50_000);
            drop(vm);
            let report = match execution_result {
                Ok(report) => report,
                Err(error) => {
                    if let Some(class) = self.classes.get_mut(class_descriptor) {
                        class.init_state = ClassInitState::Error;
                    }
                    return Err(format!(
                        "Class initializer execution failed for {}: {}",
                        class_descriptor, error
                    ));
                }
            };
            match report.stop_reason {
                ExecutionStopReason::UncaughtException(ex) => {
                    if let Some(class) = self.classes.get_mut(class_descriptor) {
                        class.init_state = ClassInitState::Error;
                    }
                    return Err(format!("Class initialization failed for {}: {:?}", class_descriptor, ex));
                }
                ExecutionStopReason::StepLimitExceeded => {
                    if let Some(class) = self.classes.get_mut(class_descriptor) {
                        class.init_state = ClassInitState::Error;
                    }
                    return Err(format!("Class initializer exceeded 50000 instructions: {}", class_descriptor));
                }
                _ => {}
            }
        }

        if let Some(c) = self.classes.get_mut(class_descriptor) {
            c.init_state = ClassInitState::Initialized;
        }

        Ok(())
    }
}

#[cfg(test)]
mod diagnostics_tests {
    use super::*;

    #[test]
    fn dex_static_constants_are_installed_before_class_initialization() {
        let descriptor = "Ltest/R$string;";
        let mut loader = AppClassLoader::new();
        loader.classes.insert(descriptor.into(), LoadedClass {
            descriptor: descriptor.into(),
            super_descriptor: None,
            interface_descriptors: Vec::new(),
            access_flags: 0x0011,
            init_state: ClassInitState::NotInitialized,
            static_fields: HashMap::from([
                ("instructions".into(), Value::Int(0x7f0e001c)),
                ("game_over".into(), Value::Int(0x7f0e001d)),
            ]),
            instance_field_names: Vec::new(),
            field_definitions: Vec::new(),
            direct_methods: Vec::new(),
            virtual_methods: Vec::new(),
        });

        let mut heap = ManagedHeap::new(1024 * 1024);
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let mut static_fields = HashMap::new();
        loader.initialize_class(
            descriptor, &mut heap, &mut hierarchy, &mut monitors,
            &mut jni, &mut static_fields, &[], None,
        ).expect("resource class initialization should succeed");

        assert_eq!(
            static_fields.get(&(descriptor.into(), "instructions".into())),
            Some(&Value::Int(0x7f0e001c)),
        );
        assert_eq!(
            static_fields.get(&(descriptor.into(), "game_over".into())),
            Some(&Value::Int(0x7f0e001d)),
        );
    }

    #[test]
    fn callback_method_lookup_walks_superclasses_and_interfaces() {
        let mut loader = AppClassLoader::new();
        let child = "Ltest/CalculatorListener;";
        let parent = "Ltest/BaseListener;";
        let contract = "Ltest/ClickContract;";
        let signature = "(Landroid/view/View;)V";
        loader.classes.insert(child.into(), LoadedClass {
            descriptor: child.into(),
            super_descriptor: Some(parent.into()),
            interface_descriptors: vec![contract.into()],
            access_flags: 0,
            init_state: ClassInitState::NotInitialized,
            static_fields: HashMap::new(),
            instance_field_names: Vec::new(),
            field_definitions: Vec::new(),
            direct_methods: Vec::new(),
            virtual_methods: Vec::new(),
        });
        loader.classes.insert(parent.into(), LoadedClass {
            descriptor: parent.into(),
            super_descriptor: None,
            interface_descriptors: Vec::new(),
            access_flags: 0,
            init_state: ClassInitState::NotInitialized,
            static_fields: HashMap::new(),
            instance_field_names: Vec::new(),
            field_definitions: Vec::new(),
            direct_methods: Vec::new(),
            virtual_methods: Vec::new(),
        });
        Arc::make_mut(&mut loader.method_lookup).insert(
            (parent.into(), "onClick".into(), signature.into()), 41,
        );
        Arc::make_mut(&mut loader.method_lookup).insert(
            (contract.into(), "onClick".into(), signature.into()), 43,
        );
        assert_eq!(
            loader.find_method_in_hierarchy(child, "onClick", signature),
            Some(41),
            "class implementations must take precedence over interface defaults",
        );

        Arc::make_mut(&mut loader.method_lookup).remove(&(parent.into(), "onClick".into(), signature.into()));
        Arc::make_mut(&mut loader.method_lookup).insert(
            (contract.into(), "onClick".into(), signature.into()), 42,
        );
        assert_eq!(loader.find_method_in_hierarchy(child, "onClick", signature), Some(42));
        assert_eq!(loader.find_method_in_hierarchy(child, "missing", signature), None);
    }

    #[test]
    fn hierarchy_linking_preserves_dex_access_flags_for_interface_methods() {
        let base = "Ltest/BaseContract;";
        let child = "Ltest/AbstractContract;";
        let mut loader = AppClassLoader::new();
        loader.classes.insert(base.into(), LoadedClass {
            descriptor: base.into(),
            super_descriptor: Some("Ljava/lang/Object;".into()),
            interface_descriptors: Vec::new(),
            access_flags: 0x0601,
            init_state: ClassInitState::NotInitialized,
            static_fields: HashMap::new(),
            instance_field_names: Vec::new(),
            field_definitions: Vec::new(),
            direct_methods: vec![12, 13],
            virtual_methods: vec![10],
        });
        loader.classes.insert(child.into(), LoadedClass {
            descriptor: child.into(),
            super_descriptor: Some("Ljava/lang/Object;".into()),
            interface_descriptors: vec![base.into()],
            access_flags: 0x0601,
            init_state: ClassInitState::NotInitialized,
            static_fields: HashMap::new(),
            instance_field_names: Vec::new(),
            field_definitions: Vec::new(),
            direct_methods: Vec::new(),
            virtual_methods: vec![11],
        });
        loader.methods_by_id.insert(10, LoadedMethod {
            method_id: 10, class_descriptor: base.into(), name: "render".into(),
            prototype: "()V".into(), access_flags: 0x0001, is_direct: false, code: None,
        });
        loader.methods_by_id.insert(11, LoadedMethod {
            method_id: 11, class_descriptor: child.into(), name: "render".into(),
            prototype: "()V".into(), access_flags: 0x0401, is_direct: false, code: None,
        });
        loader.methods_by_id.insert(12, LoadedMethod {
            method_id: 12, class_descriptor: base.into(), name: "secret".into(),
            prototype: "()V".into(), access_flags: 0x0002, is_direct: true, code: None,
        });
        loader.methods_by_id.insert(13, LoadedMethod {
            method_id: 13, class_descriptor: base.into(), name: "create".into(),
            prototype: "()V".into(), access_flags: 0x0008, is_direct: true, code: None,
        });

        let mut hierarchy = ClassHierarchy::new();
        loader.link_hierarchy(&mut hierarchy);
        let child_method = hierarchy.get_class(child).unwrap().methods
            .get(&("render".into(), "()V".into())).unwrap();
        assert_eq!(child_method.access_flags, 0x0401);
        let base_methods = &hierarchy.get_class(base).unwrap().methods;
        assert_eq!(base_methods.get(&("secret".into(), "()V".into())).unwrap().access_flags, 0x0002);
        assert_eq!(base_methods.get(&("create".into(), "()V".into())).unwrap().access_flags, 0x0008);

        let mut widget = RuntimeClass::new("Ltest/Widget;", Some("Ljava/lang/Object;"));
        widget.interface_descriptors = vec![child.into()];
        hierarchy.register_class(widget);
        assert!(hierarchy.resolve_virtual_method("Ltest/Widget;", "render", "()V").is_none(),
            "abstract child declaration must suppress the parent default after DEX linking");
    }

    #[test]
    fn interface_default_method_detection_respects_access_flags() {
        let mut loader = AppClassLoader::new();
        let interface = "Ltest/DefaultInterface;";
        loader.classes.insert(interface.into(), LoadedClass {
            descriptor: interface.into(), super_descriptor: None,
            interface_descriptors: Vec::new(), access_flags: 0x0601,
            init_state: ClassInitState::NotInitialized, static_fields: HashMap::new(),
            instance_field_names: Vec::new(),
            field_definitions: Vec::new(), direct_methods: Vec::new(),
            virtual_methods: vec![1, 2, 3, 4],
        });
        for (method_id, name, flags) in [
            (1, "calculate", 0x0001), (2, "abstractMethod", 0x0401),
            (3, "staticMethod", 0x0009), (4, "privateMethod", 0x0002),
        ] {
            loader.methods_by_id.insert(method_id, LoadedMethod {
                method_id, class_descriptor: interface.into(), name: name.into(),
                prototype: "()V".into(), access_flags: flags,
                is_direct: flags & (0x0008 | 0x0002) != 0, code: None,
            });
        }
        assert!(loader.interface_declares_default_method(interface));
        loader.methods_by_id.remove(&1);
        assert!(!loader.interface_declares_default_method(interface));
    }

    #[test]
    fn class_initialization_visits_default_interfaces_and_skips_abstract_only() {
        let parent = "Ltest/ParentDefault;";
        let child = "Ltest/ChildDefault;";
        let abstract_only = "Ltest/AbstractOnly;";
        let concrete = "Ltest/Concrete;";
        let mut loader = AppClassLoader::new();
        let make_interface = |descriptor: &str, parents: Vec<String>, methods: Vec<u32>| LoadedClass {
            descriptor: descriptor.into(), super_descriptor: None,
            interface_descriptors: parents, access_flags: 0x0601,
            init_state: ClassInitState::NotInitialized, static_fields: HashMap::new(),
            instance_field_names: Vec::new(), field_definitions: Vec::new(),
            direct_methods: Vec::new(), virtual_methods: methods,
        };
        loader.classes.insert(parent.into(), make_interface(parent, vec![], vec![10]));
        loader.classes.insert(child.into(), make_interface(child, vec![parent.into()], vec![11]));
        loader.classes.insert(abstract_only.into(), make_interface(abstract_only, vec![], vec![12]));
        loader.classes.insert(concrete.into(), LoadedClass {
            descriptor: concrete.into(), super_descriptor: None,
            interface_descriptors: vec![child.into(), abstract_only.into()], access_flags: 0x0001,
            init_state: ClassInitState::NotInitialized, static_fields: HashMap::new(),
            instance_field_names: Vec::new(),
            field_definitions: Vec::new(), direct_methods: Vec::new(), virtual_methods: Vec::new(),
        });
        for (method_id, owner, name, flags) in [
            (10, parent, "parentDefault", 0x0001),
            (11, child, "childDefault", 0x0001),
            (12, abstract_only, "abstractMethod", 0x0401),
        ] {
            loader.methods_by_id.insert(method_id, LoadedMethod {
                method_id, class_descriptor: owner.into(), name: name.into(),
                prototype: "()V".into(), access_flags: flags, is_direct: false, code: None,
            });
        }
        let mut heap = ManagedHeap::new(1024 * 1024);
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let mut static_fields = HashMap::new();
        let strings = Vec::new();
        loader.initialize_class(concrete, &mut heap, &mut hierarchy, &mut monitors,
            &mut jni, &mut static_fields, &strings, None).expect("initialization should succeed");
        assert_eq!(loader.classes[parent].init_state, ClassInitState::Initialized);
        assert_eq!(loader.classes[child].init_state, ClassInitState::Initialized);
        assert_eq!(loader.classes[abstract_only].init_state, ClassInitState::NotInitialized);
        assert_eq!(loader.classes[concrete].init_state, ClassInitState::Initialized);
    }

    #[test]
    fn initializing_an_interface_does_not_initialize_its_parents() {
        let parent = "Ltest/ParentInterface;";
        let child = "Ltest/ChildInterface;";
        let mut loader = AppClassLoader::new();
        for (descriptor, parents, method_id) in [
            (parent, Vec::new(), 20), (child, vec![parent.to_owned()], 21),
        ] {
            loader.classes.insert(descriptor.into(), LoadedClass {
                descriptor: descriptor.into(), super_descriptor: None,
                interface_descriptors: parents, access_flags: 0x0601,
                init_state: ClassInitState::NotInitialized, static_fields: HashMap::new(),
                instance_field_names: Vec::new(),
            field_definitions: Vec::new(), direct_methods: Vec::new(),
                virtual_methods: vec![method_id],
            });
            loader.methods_by_id.insert(method_id, LoadedMethod {
                method_id, class_descriptor: descriptor.into(), name: "defaultMethod".into(),
                prototype: "()V".into(), access_flags: 0x0001, is_direct: false, code: None,
            });
        }
        let mut heap = ManagedHeap::new(1024 * 1024);
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let mut static_fields = HashMap::new();
        let strings = Vec::new();
        loader.initialize_class(child, &mut heap, &mut hierarchy, &mut monitors,
            &mut jni, &mut static_fields, &strings, None).expect("interface init should succeed");
        assert_eq!(loader.classes[child].init_state, ClassInitState::Initialized);
        assert_eq!(loader.classes[parent].init_state, ClassInitState::NotInitialized);
    }

    #[test]
    fn dex_parse_failure_is_written_to_the_attached_session_report() {
        let mut loader = AppClassLoader::new();
        let diagnostics = RuntimeDiagnostics::new();
        let invalid_dex = [0u8; 8];
        let error = loader.load_dex_with_diagnostics(&invalid_dex, &diagnostics).unwrap_err();
        assert!(error.contains("DEX class inspection failed"));
        let report = diagnostics.export_text();
        assert!(report.contains("DEX_CLASS_INSPECTION_FAILED"), "{report}");
        assert!(report.contains("Recovery:"), "{report}");
    }
    #[test]
    fn loads_real_pocket_ridge_lite_dex_and_keeps_launcher_code() {
        let dex = include_bytes!("../tests/fixtures/pocket-ridge-lite-classes.dex");
        let mut loader = AppClassLoader::new();
        let diagnostics = RuntimeDiagnostics::new();

        let classes_loaded = loader
            .load_dex_with_diagnostics(dex, &diagnostics)
            .expect("real Pocket Ridge DEX should load");

        assert_eq!(classes_loaded, 2);
        assert!(loader.classes.contains_key("Lcom/stride/compatgame/MainActivity;"));
        let method_id = loader
            .find_method(
                "Lcom/stride/compatgame/MainActivity;",
                "onCreate",
                "(Landroid/os/Bundle;)V",
            )
            .expect("launcher onCreate method should be indexed");
        let method = loader.methods_by_id.get(&method_id).expect("method metadata should be retained");
        let code = method.code.as_ref().expect("launcher onCreate code item should decode");
        assert!(!code.code_units.is_empty());

        let report = diagnostics.export_text();
        assert!(!report.contains("DEX_CODE_ITEM_REJECTED"), "{report}");
    }
    #[test]
    fn failed_class_initializer_is_sticky_and_never_reported_as_success() {
        let descriptor = "Ltest/FailedInitializer;";
        let mut loader = AppClassLoader::new();
        loader.classes.insert(descriptor.into(), LoadedClass {
            descriptor: descriptor.into(),
            super_descriptor: None,
            interface_descriptors: Vec::new(),
            access_flags: 0,
            init_state: ClassInitState::NotInitialized,
            static_fields: HashMap::new(),
            instance_field_names: Vec::new(),
            field_definitions: Vec::new(),
            direct_methods: vec![1],
            virtual_methods: Vec::new(),
        });
        Arc::make_mut(&mut loader.method_lookup).insert(
            (descriptor.into(), "<clinit>".into(), "()V".into()),
            1,
        );
        loader.methods_by_id.insert(1, LoadedMethod {
            method_id: 1,
            class_descriptor: descriptor.into(),
            name: "<clinit>".into(),
            prototype: "()V".into(),
            access_flags: 0x0008,
            is_direct: true,
            code: Some(MethodCode {
                class_descriptor: descriptor.into(),
                name: "<clinit>".into(),
                prototype: "()V".into(),
                code_units: vec![0x0073], // unused opcode: interpreter must reject it
                registers_size: 0,
                ins_size: 0,
                try_blocks: Vec::new(),
            }),
        });

        let mut heap = ManagedHeap::new(1024 * 1024);
        let mut hierarchy = ClassHierarchy::new();
        let mut monitors = MonitorTable::new();
        let mut jni = JniNativeRegistry::new();
        let mut static_fields = HashMap::new();
        let strings = Vec::new();

        let first_error = loader.initialize_class(
            descriptor, &mut heap, &mut hierarchy, &mut monitors, &mut jni,
            &mut static_fields, &strings, None,
        ).expect_err("invalid class initializer must fail");
        assert!(first_error.contains("Class initializer execution failed"));
        assert_eq!(loader.classes[descriptor].init_state, ClassInitState::Error);

        let retry_error = loader.initialize_class(
            descriptor, &mut heap, &mut hierarchy, &mut monitors, &mut jni,
            &mut static_fields, &strings, None,
        ).expect_err("a failed initializer must not be silently treated as initialized");
        assert!(retry_error.contains("previously failed"));
        assert_eq!(loader.classes[descriptor].init_state, ClassInitState::Error);
    }
    #[test]
    fn method_id_overflow_does_not_partially_register_a_dex() {
        let dex = include_bytes!("../tests/fixtures/pocket-ridge-lite-classes.dex");
        let mut loader = AppClassLoader::new();
        loader.next_method_id = u32::MAX;

        let error = loader.load_dex(dex).expect_err("method ID overflow must reject the DEX");
        assert!(error.contains("method ID space exhausted"));
        assert!(loader.classes.is_empty());
        assert!(loader.methods_by_id.is_empty());
        assert!(loader.method_lookup.is_empty());
        assert!(loader.method_dex_indices.is_empty());
        assert!(loader.dex_inventories.is_empty());
        assert_eq!(loader.next_method_id, u32::MAX);
    }



    #[test]
    fn link_hierarchy_registers_field_declarations_for_reflection() {
        // Reflection (getDeclaredField, sun.misc.Unsafe bridges) resolves fields
        // through the runtime hierarchy; every DEX field declaration must be
        // linked, including '$'-containing atomicfu names like _state$volatile.
        let descriptor = "Ltest/Atom;";
        let mut loader = AppClassLoader::new();
        loader.classes.insert(descriptor.into(), LoadedClass {
            descriptor: descriptor.into(),
            super_descriptor: Some("Ljava/lang/Object;".into()),
            interface_descriptors: Vec::new(),
            access_flags: 0x0001,
            init_state: ClassInitState::NotInitialized,
            static_fields: HashMap::new(),
            instance_field_names: vec!["_state$volatile".into()],
            field_definitions: vec![stride_dex_inspector::classes::FieldDefinition {
                field_index: 0,
                name: "_state$volatile".into(),
                field_type: "Ljava/lang/Object;".into(),
                access_flags: 0x0002,
                is_static: false,
                initial_int_value: None,
            }],
            direct_methods: Vec::new(),
            virtual_methods: Vec::new(),
        });
        let mut hierarchy = ClassHierarchy::new();
        loader.link_hierarchy(&mut hierarchy);
        let linked = hierarchy.get_class(descriptor).expect("class must be linked");
        let field = linked.fields.get("_state$volatile")
            .expect("reflection must find the _state$volatile declaration");
        assert_eq!(field.field_type, "Ljava/lang/Object;");
        assert!(!field.is_static);
    }

}
