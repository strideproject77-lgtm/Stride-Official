//! Guest-side native ELF image materialization and guarded AArch64 entry execution.
//!
//! This module joins the ELF program-header planner, relocation engine, and
//! bounded AArch64 interpreter. It does not call host function pointers or claim
//! full Android ABI/JNI support.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use stride_elf_inspector::{
    inspect_elf, inspect_elf_dynamic, DynamicSymbol, ElfArchitecture, ElfByteOrder,
    ElfProgramInfo,
};
use stride_native_loader::{
    apply_relocations, materialize_native_image, plan_native_image, NativeImagePlan,
    PageProtection, RelocationError, LoadImageError, LoadPlanError,
};
use crate::bionic::{BionicEnvironment, LoadedNativeModule, NativeLinker};
use crate::arm64_guest::{
    run_aarch64, run_aarch64_with_trap_handler, run_aarch64_with_return_trap, Arm64Cpu, Arm64Error, Arm64RunReport, GuestMemory, MemoryProtection, MAX_GUEST_MEMORY,
};

pub const DEFAULT_GUEST_LOAD_BIAS: u64 = 0x0000_0001_0000_0000;
pub const GUEST_NATIVE_STACK_SIZE: usize = 1024 * 1024;
pub const GUEST_NATIVE_HEAP_SIZE: usize = 8 * 1024 * 1024;
/// Heap of the shared guest process. Large engines (Unity/il2cpp, custom C++ engines) allocate
/// hundreds of MiB while their constructors and first frames run; an 8 MiB heap made `malloc`
/// return NULL and the libraries `abort()`. The buffer is calloc-backed so only touched pages
/// are committed by the OS.
pub const SHARED_NATIVE_HEAP_SIZE: usize = 384 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeExecutionError {
    Elf(String),
    UnsupportedArchitecture,
    LoadPlan(LoadPlanError),
    Materialize(LoadImageError),
    DynamicInfo(String),
    Relocation(RelocationError),
    GuestMemory(Arm64Error),
    MissingExecutableEntry,
    NativeModuleNotFound(String),
    InvalidJniRegistration(String),
    UnsupportedJniVersion(u32),
    EntryAddressOverflow,
    InvalidEntryPoint,
}

/// Discrete lifecycle stages for a native shared library in the execution pipeline.
/// Distinguishes inspection, materialization, relocation, initialization, JNI setup,
/// and actual guest method invocation without reporting unearned success.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NativeLibraryStage {
    /// ELF header, program headers, and dynamic table validated.
    ElfInspected,
    /// Memory image planned and load segments materialized.
    ElfMaterialized,
    /// Dynamic relocations applied to the mapped image.
    RelocationsApplied,
    /// DT_INIT and DT_INIT_ARRAY static initializers executed.
    InitializersExecuted,
    /// JNI_OnLoad executed with valid guest-side JavaVM/JNIEnv boundary.
    JniOnLoadExecuted,
    /// Native method bindings registered via RegisterNatives or exports.
    NativeMethodsRegistered,
    /// A native method was actually invoked by guest execution.
    NativeMethodInvoked,
    /// Native execution failed with a recorded error.
    Failed,
}

impl NativeLibraryStage {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ElfInspected => "ELF inspected",
            Self::ElfMaterialized => "ELF materialized",
            Self::RelocationsApplied => "Relocations applied",
            Self::InitializersExecuted => "Initializers executed",
            Self::JniOnLoadExecuted => "JNI_OnLoad executed",
            Self::NativeMethodsRegistered => "Native methods registered",
            Self::NativeMethodInvoked => "Native method actually invoked",
            Self::Failed => "Failed",
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeImageReport {
    pub soname: Option<String>,
    pub needed_libraries: Vec<String>,
    pub image_base: u64,
    pub image_size: u64,
    pub entry_point: u64,
    pub mapped_pages: usize,
    pub relocated_symbols: usize,
}

#[derive(Debug)]
pub struct NativeGuestImage {
    pub memory: GuestMemory,
    pub plan: NativeImagePlan,
    pub entry_point: u64,
    pub report: NativeImageReport,
    pub exports: HashMap<String, u64>,
    pub registered_natives: HashMap<(String, String, String), u64>,
    /// Guest JNI boundary (JavaVM/JNIEnv tables + SVC trampolines).
    pub jni_state: crate::jni_guest::JniGuestState,
    pub init_function: Option<u64>,
    pub init_array: Vec<u64>,
    pub stack_base: u64,
    pub stack_top: u64,
    pub stage: NativeLibraryStage,
    pub initializers_executed: bool,
    pub jni_onload_executed: bool,
    pub failure_reason: Option<String>,
    /// Set only by from_native_linker; standalone images fail closed on SVC.
    pub bionic: Option<BionicEnvironment>,
}

/// JNI method descriptor validator. Accepts primitive, object and array
/// types, rejects void parameters, malformed object names and trailing bytes.
fn is_valid_jni_method_descriptor(descriptor: &str) -> bool {
    fn parse_type(bytes: &[u8], cursor: &mut usize, allow_void: bool) -> bool {
        if *cursor >= bytes.len() { return false; }
        match bytes[*cursor] {
            b'V' if allow_void => { *cursor += 1; true }
            b'Z' | b'B' | b'C' | b'S' | b'I' | b'J' | b'F' | b'D' => {
                *cursor += 1; true
            }
            b'L' => {
                *cursor += 1;
                let start = *cursor;
                while *cursor < bytes.len() && bytes[*cursor] != b';' {
                    let ch = bytes[*cursor];
                    if ch == b'.' || ch == b'[' || ch == b'(' || ch == b')' { return false; }
                    *cursor += 1;
                }
                if *cursor == start || *cursor >= bytes.len() { return false; }
                *cursor += 1;
                true
            }
            b'[' => {
                let mut dimensions = 0;
                while *cursor < bytes.len() && bytes[*cursor] == b'[' {
                    *cursor += 1;
                    dimensions += 1;
                    if dimensions > 255 { return false; }
                }
                parse_type(bytes, cursor, false)
            }
            _ => false,
        }
    }

    let bytes = descriptor.as_bytes();
    if bytes.first() != Some(&b'(') { return false; }
    let mut cursor = 1;
    while cursor < bytes.len() && bytes[cursor] != b')' {
        if !parse_type(bytes, &mut cursor, false) { return false; }
    }
    if cursor >= bytes.len() || bytes[cursor] != b')' { return false; }
    cursor += 1;
    parse_type(bytes, &mut cursor, true) && cursor == bytes.len()
}

fn collect_native_initializers(
    memory: &GuestMemory,
    image_base: u64,
    plan: &NativeImagePlan,
    load_bias: u64,
    dynamic_tags: &[(i64, u64)],
) -> Result<(Option<u64>, Vec<u64>), NativeExecutionError> {
    const DT_INIT: i64 = 12;
    const DT_INIT_ARRAY: i64 = 25;
    const DT_INIT_ARRAYSZ: i64 = 27;
    const MAX_INIT_ARRAY_BYTES: u64 = 32 * 1024;

    let tag = |kind| dynamic_tags.iter().find(|(key, _)| *key == kind).map(|(_, value)| *value);
    let executable_ranges = plan.segment_copies.iter()
        .filter(|segment| segment.protection.executable)
        .map(|segment| {
            let start = image_base.saturating_add(segment.image_offset);
            let end = start.saturating_add(segment.memory_size);
            format!("{:#x}..{:#x}", start, end)
        })
        .collect::<Vec<_>>()
        .join(", ");
    let is_executable = |address: u64| plan.segment_copies.iter().any(|segment| {
        if !segment.protection.executable { return false; }
        let start = image_base.saturating_add(segment.image_offset);
        let end = start.saturating_add(segment.memory_size);
        address >= start && address < end
    });

    let init_function = match tag(DT_INIT).unwrap_or(0) {
        0 => None,
        value => {
            let address = load_bias.checked_add(value).ok_or(NativeExecutionError::EntryAddressOverflow)?;
            if !is_executable(address) {
                return Err(NativeExecutionError::DynamicInfo(format!(
                    "DT_INIT target {:#x} is outside executable PT_LOAD ranges [{}]",
                    address, executable_ranges
                )));
            }
            Some(address)
        }
    };

    let array_size = tag(DT_INIT_ARRAYSZ).unwrap_or(0);
    let mut init_array = Vec::new();
    if array_size != 0 {
        if array_size > MAX_INIT_ARRAY_BYTES || array_size % 8 != 0 {
            return Err(NativeExecutionError::DynamicInfo("invalid or oversized DT_INIT_ARRAYSZ".into()));
        }
        let array_vaddr = tag(DT_INIT_ARRAY)
            .ok_or_else(|| NativeExecutionError::DynamicInfo("DT_INIT_ARRAYSZ is present without DT_INIT_ARRAY".into()))?;
        let array_address = load_bias.checked_add(array_vaddr).ok_or(NativeExecutionError::EntryAddressOverflow)?;
        let count = usize::try_from(array_size / 8).map_err(|_| NativeExecutionError::EntryAddressOverflow)?;
        init_array.try_reserve_exact(count).map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
        for index in 0..count {
            let slot = array_address.checked_add((index as u64) * 8)
                .ok_or(NativeExecutionError::EntryAddressOverflow)?;
            let target = memory.read_u64(slot).map_err(NativeExecutionError::GuestMemory)?;
            if target == 0 || target == u64::MAX { continue; }
            if !is_executable(target) {
                return Err(NativeExecutionError::DynamicInfo(format!(
                    "DT_INIT_ARRAY[{}] target {:#x} (slot {:#x}) is outside executable PT_LOAD ranges [{}]",
                    index, target, slot, executable_ranges
                )));
            }
            init_array.push(target);
        }
    }
    Ok((init_function, init_array))
}


/// Lifecycle state for a cooperatively scheduled guest thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeGuestThreadState {
    Runnable,
    Exited(u64),
    Joined,
    Detached,
    Failed(String),
}

/// AArch64 register context plus independently allocated guest stack and TLS.
#[derive(Debug)]
pub struct NativeGuestThread {
    pub id: u64,
    pub cpu: Arm64Cpu,
    pub stack_base: u64,
    pub stack_top: u64,
    pub tls_base: u64,
    pub state: NativeGuestThreadState,
}

/// One Android process-wide guest address space shared by all loaded native modules.
/// Unlike NativeGuestImage (a single-module diagnostic/execution view), this type
/// maps every linked module at its assigned guest address so cross-DSO pointers
/// refer to the same mutable bytes during execution.
#[derive(Debug)]
pub struct NativeGuestProcess {
    pub memory: GuestMemory,
    pub stack_base: u64,
    pub stack_top: u64,
    pub module_exports: HashMap<String, Arc<HashMap<String, u64>>>,
    executable_ranges: Vec<(u64, u64)>,
    module_initializers: HashMap<String, (Option<u64>, Vec<u64>)>,
    initialized_modules: HashSet<String>,
    jni_onload_executed: HashSet<String>,
    registered_natives: HashMap<(String, String, String), u64>,
    /// Guest JNI boundary (JavaVM/JNIEnv tables + SVC trampolines).
    pub jni_state: crate::jni_guest::JniGuestState,
    guest_threads: HashMap<u64, NativeGuestThread>,
    next_guest_thread_id: u64,
    pub bionic: BionicEnvironment,
    /// Static TLS: combined module-TLS bytes per thread plus the thread pointer.
    /// Every thread allocates [module TLS blocks][TCB]; TP sits at base+total so
    /// all relocation-baked TP-relative offsets work identically on every thread.
    pub tls_region_base: u64,
    pub tls_total_size: u64,
    /// Main-thread TP. 0 when no loaded module has a PT_TLS template.
    pub tls_tp: u64,
    /// Combined module-TLS template image (tls_total_size bytes) copied into
    /// each new thread's TLS block.
    tls_template_image: Vec<u8>,
}


/// Run every runnable guest thread for one bounded cooperative slice. Called
/// when the main guest blocks on a still-runnable thread (pthread_join), so
/// spawn+join loaders (Unity's NativeLoader) complete instead of spinning on
/// EBUSY forever. Worker threads share the process memory and the Bionic ABI;
/// they have no JNIEnv, so JNI thunks from a thread fail closed.
#[allow(clippy::too_many_arguments)]
fn schedule_runnable_threads(
    memory: &mut GuestMemory,
    bionic: &BionicEnvironment,
    threads: &mut HashMap<u64, NativeGuestThread>,
    next_thread_id: &mut u64,
    executable_ranges: &[(u64, u64)],
    tls_total_size: u64,
    tls_template_image: &[u8],
) {
    const SLICE_BUDGET: u64 = 500_000;
    let ids: Vec<u64> = threads.iter()
        .filter(|(_, thread)| matches!(thread.state, NativeGuestThreadState::Runnable | NativeGuestThreadState::Detached))
        .map(|(id, _)| *id)
        .collect();
    for id in ids {
        let Some(mut thread) = threads.remove(&id) else { continue };
        let start_pc = thread.cpu.pc;
        let result = run_aarch64_with_trap_handler(
            &mut thread.cpu, memory, start_pc, SLICE_BUDGET,
            |nested_id, nested_cpu, nested_memory| {
                if crate::jni_guest::is_jni_svc(nested_id) {
                    nested_memory.record_fault(format!(
                        "guest thread {id} called a JNI thunk; worker threads have no JNIEnv"));
                    return Err(Arm64Error::ProcessAbiCallFailed { call_id: nested_id });
                }
                if dispatch_process_pthread(
                    nested_id, bionic, nested_cpu, nested_memory,
                    threads, next_thread_id, executable_ranges,
                    tls_total_size, tls_template_image,
                ).map_err(|error| {
                    nested_memory.record_fault(format!("process ABI call {} failed: {:?}", nested_id, error));
                    Arm64Error::ProcessAbiCallFailed { call_id: nested_id }
                })? {
                    return Ok(());
                }
                bionic.invoke_abi(nested_id, nested_cpu, nested_memory).map_err(|reason| {
                    nested_memory.record_fault(format!("Bionic ABI call {} failed: {}", nested_id, reason));
                    Arm64Error::ProcessAbiCallFailed { call_id: nested_id }
                })
            },
        );
        match result {
            Ok(report) if report.stop_reason == crate::arm64_guest::Arm64StopReason::Halted => {
                if thread.state == NativeGuestThreadState::Detached {
                    let _ = memory.heap_free(thread.tls_base);
                    let _ = memory.heap_free(thread.stack_base);
                } else {
                    thread.state = NativeGuestThreadState::Exited(thread.cpu.x[0]);
                    threads.insert(id, thread);
                }
            }
            _ => { threads.insert(id, thread); }
        }
    }
}

/// Dispatch the pthread subset implemented by the cooperative process scheduler.
/// pthread_create uses default attributes only; join is non-blocking and reports
/// EBUSY while the target still needs a scheduler slice.
fn dispatch_process_pthread(
    call_id: u16,
    bionic: &BionicEnvironment,
    cpu: &mut Arm64Cpu,
    memory: &mut GuestMemory,
    threads: &mut HashMap<u64, NativeGuestThread>,
    next_thread_id: &mut u64,
    executable_ranges: &[(u64, u64)],
    tls_total_size: u64,
    tls_template_image: &[u8],
) -> Result<bool, Arm64Error> {
    let create_id = bionic.abi_call_id("pthread_create");
    let join_id = bionic.abi_call_id("pthread_join");
    let detach_id = bionic.abi_call_id("pthread_detach");
    if Some(call_id) == create_id {
        let thread_out = cpu.x[0];
        let attributes = cpu.x[1];
        let entry = cpu.x[2];
        let argument = cpu.x[3];
        if thread_out == 0 || attributes != 0
            || !executable_ranges.iter().any(|(start, end)| entry >= *start && entry < *end) {
            cpu.x[0] = 22; // EINVAL
            return Ok(true);
        }
        let id = *next_thread_id;
        let Some(next_id) = id.checked_add(1) else {
            cpu.x[0] = 11; // EAGAIN
            return Ok(true);
        };
        let stack_size = GUEST_NATIVE_STACK_SIZE;
        // Per-thread static TLS: [module TLS blocks][TCB]. The same TP-relative
        // offsets baked into the GOT at load time work because TP always sits
        // tls_total_size bytes above the block region.
        let tls_size = 4096usize.checked_add(usize::try_from(tls_total_size)
            .map_err(|_| Arm64Error::MemoryLimit)?)
            .ok_or(Arm64Error::MemoryLimit)?;
        let stack_base = match memory.heap_allocate(stack_size) {
            Ok(address) => address,
            Err(_) => { cpu.x[0] = 11; return Ok(true); }
        };
        let tls_base = match memory.heap_allocate(tls_size) {
            Ok(address) => address,
            Err(_) => {
                let _ = memory.heap_free(stack_base);
                cpu.x[0] = 11;
                return Ok(true);
            }
        };
        if memory.write_u64(thread_out, id).is_err() {
            let _ = memory.heap_free(tls_base);
            let _ = memory.heap_free(stack_base);
            cpu.x[0] = 14; // EFAULT
            return Ok(true);
        }
        let Some(stack_top) = stack_base.checked_add(stack_size as u64).map(|value| value & !0xF) else {
            let _ = memory.heap_free(tls_base);
            let _ = memory.heap_free(stack_base);
            cpu.x[0] = 11;
            return Ok(true);
        };
        if !tls_template_image.is_empty() {
            memory.write_bytes(tls_base, tls_template_image)?;
        }
        let mut thread_cpu = Arm64Cpu::default();
        thread_cpu.pc = entry;
        thread_cpu.sp = stack_top;
        thread_cpu.x[0] = argument;
        thread_cpu.x[30] = 0;
        thread_cpu.tpidr_el0 = tls_base + tls_total_size;
        threads.insert(id, NativeGuestThread {
            id, cpu: thread_cpu, stack_base, stack_top, tls_base,
            state: NativeGuestThreadState::Runnable,
        });
        *next_thread_id = next_id;
        cpu.x[0] = 0;
        return Ok(true);
    }
    if Some(call_id) == join_id {
        let id = cpu.x[0];
        let result_out = cpu.x[1];
        let Some(thread) = threads.get(&id) else { cpu.x[0] = 3; return Ok(true); }; // ESRCH
        let mut state = thread.state.clone();
        drop(thread);
        // Cooperative scheduling: joining a still-runnable thread first runs
        // pending guest threads (bounded slices) so the join can complete —
        // spawn+join loaders otherwise spin on EBUSY forever.
        if matches!(state, NativeGuestThreadState::Runnable | NativeGuestThreadState::Detached) {
            schedule_runnable_threads(
                memory, bionic, threads, next_thread_id,
                executable_ranges, tls_total_size, tls_template_image,
            );
            if let Some(thread) = threads.get(&id) { state = thread.state.clone(); }
        }
        match state {
            NativeGuestThreadState::Exited(result) => {
                if result_out != 0 && memory.write_u64(result_out, result).is_err() {
                    cpu.x[0] = 14; // EFAULT
                    return Ok(true);
                }
                if let Some(thread) = threads.get_mut(&id) {
                    let tls_base = thread.tls_base;
                    let stack_base = thread.stack_base;
                    let _ = memory.heap_free(tls_base);
                    let _ = memory.heap_free(stack_base);
                    thread.state = NativeGuestThreadState::Joined;
                }
                cpu.x[0] = 0;
            }
            NativeGuestThreadState::Runnable => cpu.x[0] = 16, // EBUSY; slices exhausted
            NativeGuestThreadState::Failed(_) => cpu.x[0] = 3,
            NativeGuestThreadState::Joined | NativeGuestThreadState::Detached => cpu.x[0] = 22,
        }
        return Ok(true);
    }
    if Some(call_id) == detach_id {
        let id = cpu.x[0];
        let Some(thread) = threads.get_mut(&id) else { cpu.x[0] = 3; return Ok(true); };
        match thread.state.clone() {
            NativeGuestThreadState::Runnable => {
                thread.state = NativeGuestThreadState::Detached;
                cpu.x[0] = 0;
            }
            NativeGuestThreadState::Exited(_) => {
                let tls_base = thread.tls_base;
                let stack_base = thread.stack_base;
                let _ = memory.heap_free(tls_base);
                let _ = memory.heap_free(stack_base);
                thread.state = NativeGuestThreadState::Detached;
                cpu.x[0] = 0;
            }
            _ => cpu.x[0] = 22,
        }
        return Ok(true);
    }
    Ok(false)
}

impl NativeGuestProcess {
    /// Build a shared process mapping from already linked modules. Relocations
    /// must have been applied before this call. The complete address span is
    /// bounded by MAX_GUEST_MEMORY; sparse/unmapped gaps remain inaccessible.
    pub fn from_modules(
        modules: &[&LoadedNativeModule],
        bionic: BionicEnvironment,
    ) -> Result<Self, NativeExecutionError> {
        if modules.is_empty() {
            return Err(NativeExecutionError::DynamicInfo("native process has no loaded modules".into()));
        }
        for module in modules {
            if module.mapped_image.is_empty() && module.plan.image_size > 0 {
                return Err(NativeExecutionError::DynamicInfo(format!(
                    "module {} staging image was already released; the shared guest process can only be built once per linker",
                    module.name
                )));
            }
        }

        let mut lowest = u64::MAX;
        let mut highest = 0u64;
        for module in modules {
            if module.architecture != ElfArchitecture::Aarch64
                || module.mapped_image.len() as u64 != module.plan.image_size {
                return Err(NativeExecutionError::UnsupportedArchitecture);
            }
            let base = module.load_bias.checked_add(module.plan.image_virtual_start)
                .ok_or(NativeExecutionError::EntryAddressOverflow)?;
            let end = base.checked_add(module.mapped_image.len() as u64)
                .ok_or(NativeExecutionError::EntryAddressOverflow)?;
            lowest = lowest.min(base);
            highest = highest.max(end);
        }

        let stack_base = highest.checked_add(15).map(|value| value & !15)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?;
        let stack_top = stack_base.checked_add(GUEST_NATIVE_STACK_SIZE as u64)
            .ok_or(NativeExecutionError::EntryAddressOverflow)? & !0xF;
        // The guest JNI boundary lives directly above the stack: one RX
        // trampoline page plus RW table/scratch pages (see jni_guest).
        let jni_boundary_end = stack_top.checked_add(crate::jni_guest::JNI_BOUNDARY_REGION_BYTES)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?;
        let process_end = jni_boundary_end;
        let total_len = usize::try_from(process_end.checked_sub(lowest)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?)
            .map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
        if total_len.checked_add(SHARED_NATIVE_HEAP_SIZE)
            .filter(|size| *size <= MAX_GUEST_MEMORY).is_none() {
            return Err(NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit));
        }

        // calloc-backed: the heap tail stays uncommitted until the guest touches it.
        let mut bytes = vec![0u8; total_len + SHARED_NATIVE_HEAP_SIZE];

        let mut module_exports: HashMap<String, Arc<HashMap<String, u64>>> = HashMap::new();
        let mut module_bases: HashMap<String, u64> = HashMap::new();
        let mut executable_ranges = Vec::new();
        for module in modules {
            let image_base = module.load_bias.checked_add(module.plan.image_virtual_start)
                .ok_or(NativeExecutionError::EntryAddressOverflow)?;
            module_exports.insert(module.name.clone(), Arc::new(module.exported_symbols.clone()));
            module_bases.insert(module.name.clone(), image_base);

            // mapped_image is a contiguous staging buffer. Its zero-filled gaps
            // are not PT_LOAD mappings and must not overwrite another DSO that
            // legitimately occupies one of those guest virtual ranges.
            for segment in &module.plan.segment_copies {
                let source_start = usize::try_from(segment.image_offset)
                    .map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
                let segment_length = usize::try_from(segment.memory_size)
                    .map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
                let source_end = source_start.checked_add(segment_length)
                    .filter(|end| *end <= module.mapped_image.len())
                    .ok_or(NativeExecutionError::GuestMemory(Arm64Error::MemoryOutOfBounds))?;
                let guest_start = image_base.checked_add(segment.image_offset)
                    .ok_or(NativeExecutionError::EntryAddressOverflow)?;
                let destination_start = usize::try_from(guest_start.checked_sub(lowest)
                    .ok_or(NativeExecutionError::EntryAddressOverflow)?)
                    .map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
                let destination_end = destination_start.checked_add(segment_length)
                    .filter(|end| *end <= bytes.len())
                    .ok_or(NativeExecutionError::GuestMemory(Arm64Error::MemoryOutOfBounds))?;
                bytes[destination_start..destination_end]
                    .copy_from_slice(&module.mapped_image[source_start..source_end]);

                if segment.protection.executable {
                    let finish = guest_start.checked_add(segment.memory_size)
                        .ok_or(NativeExecutionError::EntryAddressOverflow)?;
                    executable_ranges.push((guest_start, finish));
                }
            }
        }


        let mut memory = GuestMemory::from_bytes(lowest, bytes)
            .map_err(NativeExecutionError::GuestMemory)?;
        for module in modules {
            let image_base = module.load_bias.checked_add(module.plan.image_virtual_start)
                .ok_or(NativeExecutionError::EntryAddressOverflow)?;
            for segment in &module.plan.segment_copies {
                let address = image_base.checked_add(segment.image_offset)
                    .ok_or(NativeExecutionError::EntryAddressOverflow)?;
                let length = usize::try_from(segment.memory_size)
                    .map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
                memory.map_protection(address, length, MemoryProtection {
                    readable: segment.protection.readable,
                    writable: segment.protection.writable,
                    executable: segment.protection.executable,
                }).map_err(NativeExecutionError::GuestMemory)?;
            }
        }
        memory.map_protection(stack_base, GUEST_NATIVE_STACK_SIZE, MemoryProtection {
            readable: true, writable: true, executable: false,
        }).map_err(NativeExecutionError::GuestMemory)?;
        let jni_boundary_base = stack_base
            .checked_add(GUEST_NATIVE_STACK_SIZE as u64)
            .map(|value| (value + 0xF) & !0xF)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?;
        memory.map_protection(jni_boundary_base, 0x1000, MemoryProtection {
            readable: true, writable: false, executable: true,
        }).map_err(NativeExecutionError::GuestMemory)?;
        memory.map_protection(jni_boundary_base + 0x1000, 0x2000, MemoryProtection {
            readable: true, writable: true, executable: false,
        }).map_err(NativeExecutionError::GuestMemory)?;
        // Second RX page: per-slot JNI thunks for unimplemented table entries.
        memory.map_protection(jni_boundary_base + 0x3000, 0x1000, MemoryProtection {
            readable: true, writable: false, executable: true,
        }).map_err(NativeExecutionError::GuestMemory)?;
        let mut jni_state = crate::jni_guest::JniGuestState::default();
        jni_state.install(&mut memory, jni_boundary_base)
            .map_err(NativeExecutionError::DynamicInfo)?;
        memory.adopt_trailing_heap(SHARED_NATIVE_HEAP_SIZE)
            .map_err(NativeExecutionError::GuestMemory)?;
        memory.enable_strict_protections();

        // Constructor metadata is read only after every module has been copied
        // into the shared address space, so relocated init-array pointers are
        // validated against the same memory that guest code will execute.
        let mut module_initializers = HashMap::new();
        for module in modules {
            let image_base = module.load_bias.checked_add(module.plan.image_virtual_start)
                .ok_or(NativeExecutionError::EntryAddressOverflow)?;
            let (init_function, init_array) = collect_native_initializers(
                &memory, image_base, &module.plan, module.load_bias, &module.dynamic_tags,
            )?;
            module_initializers.insert(module.name.clone(), (init_function, init_array));
        }

        // Publish the loaded-module registry for guest dlopen/dlsym. Unity's
        // NativeLoader.load dlopens libunity.so/libil2cpp.so from Java after the
        // runtime already linked them; without this every dlopen returns null and
        // Unity shows "NativeLoader.load failure".
        if let Ok(mut libc_state) = bionic.libc_state().lock() {
            for (name, exports) in &module_exports {
                if let Some(base) = module_bases.get(name) {
                    libc_state.sys.dl_modules.insert(
                        name.clone(),
                        crate::libc_sys::DlModule { handle: *base, exports: exports.clone() },
                    );
                }
            }
        }

        Ok(Self {
            memory, stack_base, stack_top, module_exports, executable_ranges,
            module_initializers, initialized_modules: HashSet::new(),
            jni_onload_executed: HashSet::new(), registered_natives: HashMap::new(),
            jni_state,
            guest_threads: HashMap::new(), next_guest_thread_id: 1, bionic,
            tls_region_base: 0, tls_total_size: 0, tls_tp: 0, tls_template_image: Vec::new(),
        })
    }

    /// Allocate the process-wide static-TLS region and build the combined
    /// module template image. Called after from_modules, once the linker has
    /// computed the layout. tls_total == 0 (no module has PT_TLS) still allocates a zeroed thread block.
    pub fn initialize_tls(
        &mut self,
        template_entries: &[(u64, u64, Vec<u8>)],
        tls_total: u64,
    ) -> Result<(), NativeExecutionError> {
        if tls_total == 0 {
            // No module has PT_TLS, but NDK code still reads the thread pointer (stack-protector canary at
            // TP+0x28, errno, ...). Give the main thread a zeroed 4 KiB thread-control block so TPIDR_EL0
            // is never null; there is no module template to copy.
            let base = self.memory.heap_allocate(4096).map_err(NativeExecutionError::GuestMemory)?;
            self.memory.fill(base, 4096, 0).map_err(NativeExecutionError::GuestMemory)?;
            self.tls_region_base = base;
            self.tls_total_size = 0;
            self.tls_tp = base;
            return Ok(());
        }
        let total = usize::try_from(tls_total)
            .map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
        let region_size = total.checked_add(4096)
            .ok_or(NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
        let base = self.memory.heap_allocate(region_size)
            .map_err(NativeExecutionError::GuestMemory)?;
        let mut image = vec![0u8; total];
        for (block_offset, _memory_size, bytes) in template_entries {
            let start = usize::try_from(*block_offset)
                .map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
            let end = start.checked_add(bytes.len())
                .filter(|end| *end <= image.len())
                .ok_or(NativeExecutionError::GuestMemory(Arm64Error::MemoryOutOfBounds))?;
            image[start..end].copy_from_slice(bytes);
        }
        self.memory.write_bytes(base, &image)
            .map_err(NativeExecutionError::GuestMemory)?;
        self.tls_region_base = base;
        self.tls_total_size = tls_total;
        self.tls_tp = base.checked_add(tls_total)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?;
        self.tls_template_image = image;
        Ok(())
    }

    /// Create a cooperative guest thread with its own bounded stack and TLS block.
    /// This is a runtime primitive; pthread_create is not advertised as supported
    /// until its Bionic ABI callback is connected to this scheduler.
    pub fn create_guest_thread(
        &mut self,
        entry: u64,
        argument: u64,
        stack_size: usize,
        tls_size: usize,
    ) -> Result<u64, NativeExecutionError> {
        if !self.is_executable_address(entry)
            || !(16 * 1024..=1024 * 1024).contains(&stack_size)
            || !(256..=64 * 1024).contains(&tls_size) {
            return Err(NativeExecutionError::InvalidEntryPoint);
        }
        let stack_base = self.memory.heap_allocate(stack_size)
            .map_err(NativeExecutionError::GuestMemory)?;
        let tls_base = match self.memory.heap_allocate(tls_size) {
            Ok(address) => address,
            Err(error) => {
                let _ = self.memory.heap_free(stack_base);
                return Err(NativeExecutionError::GuestMemory(error));
            }
        };
        let id = self.next_guest_thread_id;
        let Some(next_id) = id.checked_add(1) else {
            let _ = self.memory.heap_free(tls_base);
            let _ = self.memory.heap_free(stack_base);
            return Err(NativeExecutionError::DynamicInfo("guest thread ID space exhausted".into()));
        };
        let stack_top = match stack_base.checked_add(stack_size as u64) {
            Some(value) => value & !0xF,
            None => {
                let _ = self.memory.heap_free(tls_base);
                let _ = self.memory.heap_free(stack_base);
                return Err(NativeExecutionError::EntryAddressOverflow);
            }
        };
        if !self.tls_template_image.is_empty() {
            self.memory.write_bytes(tls_base, &self.tls_template_image)
                .map_err(NativeExecutionError::GuestMemory)?;
        }
        let mut cpu = Arm64Cpu::default();
        cpu.pc = entry;
        cpu.sp = stack_top;
        cpu.x[0] = argument;
        cpu.x[30] = 0;
        cpu.tpidr_el0 = tls_base.checked_add(self.tls_total_size)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?;
        self.guest_threads.insert(id, NativeGuestThread {
            id, cpu, stack_base, stack_top, tls_base, state: NativeGuestThreadState::Runnable,
        });
        self.next_guest_thread_id = next_id;
        Ok(id)
    }

    /// Run one bounded cooperative slice. Budget exhaustion leaves the thread
    /// runnable; RET to the zero return address marks it exited.
    pub fn run_guest_thread_slice(
        &mut self,
        thread_id: u64,
        instruction_budget: u64,
    ) -> Result<Arm64RunReport, NativeExecutionError> {
        let mut thread = self.guest_threads.remove(&thread_id)
            .ok_or_else(|| NativeExecutionError::DynamicInfo(format!("unknown guest thread {thread_id}")))?;
        if !matches!(thread.state, NativeGuestThreadState::Runnable | NativeGuestThreadState::Detached) {
            self.guest_threads.insert(thread_id, thread);
            return Err(NativeExecutionError::DynamicInfo("guest thread is not runnable".into()));
        }
        let start_pc = thread.cpu.pc;
        let bionic = self.bionic.clone();
        let executable_ranges = self.executable_ranges.clone();
        let tls_total_size = self.tls_total_size;
        let tls_template_image = self.tls_template_image.clone();
        let threads = &mut self.guest_threads;
        let next_thread_id = &mut self.next_guest_thread_id;
        let result = run_aarch64_with_trap_handler(
            &mut thread.cpu,
            &mut self.memory,
            start_pc,
            instruction_budget,
            |call_id, guest_cpu, guest_memory| {
                if dispatch_process_pthread(
                    call_id, &bionic, guest_cpu, guest_memory,
                    threads, next_thread_id, &executable_ranges,
                    tls_total_size, &tls_template_image,
                ).map_err(|error| {
                    guest_memory.record_fault(format!("process ABI call {} failed: {:?}", call_id, error));
                    Arm64Error::ProcessAbiCallFailed { call_id }
                })? {
                    return Ok(());
                }
                bionic.invoke_abi(call_id, guest_cpu, guest_memory).map_err(|reason| {
                    guest_memory.record_fault(format!("Bionic ABI call {} failed: {}", call_id, reason));
                    Arm64Error::ProcessAbiCallFailed { call_id }
                })
            },
        );
        match result {
            Ok(report) => {
                if report.stop_reason == crate::arm64_guest::Arm64StopReason::Halted {
                    if thread.state == NativeGuestThreadState::Detached {
                        let _ = self.memory.heap_free(thread.tls_base);
                        let _ = self.memory.heap_free(thread.stack_base);
                    } else {
                        thread.state = NativeGuestThreadState::Exited(thread.cpu.x[0]);
                    }
                }
                if thread.state != NativeGuestThreadState::Detached
                    || report.stop_reason != crate::arm64_guest::Arm64StopReason::Halted {
                    self.guest_threads.insert(thread_id, thread);
                }
                Ok(report)
            }
            Err(error) => {
                thread.state = NativeGuestThreadState::Failed(format!("{:?}", error));
                self.guest_threads.insert(thread_id, thread);
                Err(NativeExecutionError::GuestMemory(error))
            }
        }
    }

    /// Join only an already-exited thread. A running thread returns a would-block
    /// error instead of fabricating a successful join result.
    pub fn join_guest_thread(&mut self, thread_id: u64) -> Result<u64, NativeExecutionError> {
        let thread = self.guest_threads.get_mut(&thread_id)
            .ok_or_else(|| NativeExecutionError::DynamicInfo(format!("unknown guest thread {thread_id}")))?;
        match &thread.state {
            NativeGuestThreadState::Exited(value) => {
                let result = *value;
                thread.state = NativeGuestThreadState::Joined;
                Ok(result)
            }
            NativeGuestThreadState::Runnable => Err(NativeExecutionError::DynamicInfo(
                "guest thread has not exited; cooperative join would block".into(),
            )),
            NativeGuestThreadState::Failed(reason) => Err(NativeExecutionError::DynamicInfo(
                format!("guest thread failed: {reason}"),
            )),
            _ => Err(NativeExecutionError::DynamicInfo("guest thread is already joined or detached".into())),
        }
    }

    pub fn detach_guest_thread(&mut self, thread_id: u64) -> Result<(), NativeExecutionError> {
        let thread = self.guest_threads.get_mut(&thread_id)
            .ok_or_else(|| NativeExecutionError::DynamicInfo(format!("unknown guest thread {thread_id}")))?;
        match thread.state.clone() {
            NativeGuestThreadState::Runnable => {
                thread.state = NativeGuestThreadState::Detached;
                Ok(())
            }
            NativeGuestThreadState::Exited(_) => {
                let tls_base = thread.tls_base;
                let stack_base = thread.stack_base;
                let _ = self.memory.heap_free(tls_base);
                let _ = self.memory.heap_free(stack_base);
                thread.state = NativeGuestThreadState::Detached;
                Ok(())
            }
            _ => Err(NativeExecutionError::DynamicInfo("guest thread cannot be detached in its current state".into())),
        }
    }

    pub fn guest_thread_state(&self, thread_id: u64) -> Option<&NativeGuestThreadState> {
        self.guest_threads.get(&thread_id).map(|thread| &thread.state)
    }

    /// Diagnostic read-only view of a guest thread's TLS placement:
    /// (tpidr_el0, allocated block base). Used by TLS tests and session logging.
    pub fn guest_thread_tls(&self, thread_id: u64) -> Option<(u64, u64)> {
        self.guest_threads.get(&thread_id).map(|thread| (thread.cpu.tpidr_el0, thread.tls_base))
    }

    /// Approximate host-side residency of this guest process: module images,
    /// the native stack and the guest heap share one backing Vec, so its
    /// length is the number of bytes the host actually keeps for this
    /// process (iOS jetsam accounting works against this Vec). Thread stacks
    /// and TLS blocks are carved from the same heap and are included once
    /// allocated.
    pub fn resident_bytes(&self) -> u64 {
        self.memory.len() as u64
    }

    /// Execute DT_INIT and DT_INIT_ARRAY exactly once in the shared process
    /// memory. The caller must visit modules in dependency initialization order.
    pub fn run_initializers_for_module(
        &mut self,
        soname: &str,
        cpu: &mut Arm64Cpu,
        instruction_budget_per_constructor: u64,
    ) -> Result<Vec<Arm64RunReport>, NativeExecutionError> {
        if self.initialized_modules.contains(soname) { return Ok(Vec::new()); }
        let (init_function, init_array) = self.module_initializers.get(soname)
            .cloned().ok_or_else(|| NativeExecutionError::NativeModuleNotFound(soname.to_owned()))?;
        let mut targets = Vec::with_capacity(init_array.len() + if init_function.is_some() { 1 } else { 0 });
        if let Some(address) = init_function { targets.push(address); }
        targets.extend(init_array);
        let mut reports = Vec::with_capacity(targets.len());
        for target in targets {
            let report = self.run_address(target, &[], cpu, instruction_budget_per_constructor)?;
            reports.push(report);
        }
        self.initialized_modules.insert(soname.to_owned());
        Ok(reports)
    }

    /// Create guest-side JavaVM/JNIEnv pointer structures in the shared process stack.
    ///
    /// The tables are materialized by `jni_guest` (real SVC trampolines in every
    /// slot, installed when the process was built); this accessor returns the
    /// (JavaVM*, JNIEnv*) pair for JNI_OnLoad argument marshalling.
    pub fn setup_guest_jni_environment(&mut self) -> Result<(u64, u64), NativeExecutionError> {
        let layout = self.jni_state.layout
            .ok_or_else(|| NativeExecutionError::DynamicInfo(
                "guest JNI boundary has not been installed".to_owned(),
            ))?;
        Ok((layout.vm_struct(), layout.env_struct()))
    }

    /// Run one module's JNI_OnLoad against the process-wide address space.
    /// JNI version validation and exactly-once state are process-owned.
    pub fn run_jni_onload_checked(
        &mut self,
        soname: &str,
        cpu: &mut Arm64Cpu,
        instruction_budget: u64,
    ) -> Result<Option<(Arm64RunReport, u32)>, NativeExecutionError> {
        if self.jni_onload_executed.contains(soname) { return Ok(None); }
        let Some(target) = self.resolve_export(soname, "JNI_OnLoad") else { return Ok(None); };
        let (java_vm, _env_struct) = self.setup_guest_jni_environment()?;
        // JNI_OnLoad's second parameter is reserved and must be null. The
        // JNIEnv pointer is obtained by the guest through JavaVM.GetEnv().
        let report = self.run_address(target, &[java_vm, 0], cpu, instruction_budget)?;
        let version = NativeGuestImage::validate_jni_version(cpu.x[0] as u32 as i32)?;
        self.jni_onload_executed.insert(soname.to_owned());
        Ok(Some((report, version)))
    }

    /// Parse and atomically register a module's guest JNINativeMethod table.
    pub fn register_jni_natives(
        &mut self,
        class_descriptor: &str,
        methods_address: u64,
        count: usize,
    ) -> Result<usize, NativeExecutionError> {
        if count > 4096 || (count > 0 && methods_address == 0)
            || !class_descriptor.starts_with('L') || !class_descriptor.ends_with(';') {
            return Err(NativeExecutionError::InvalidJniRegistration(
                "invalid class descriptor, method count, or null method table".into(),
            ));
        }
        let mut staged = Vec::with_capacity(count);
        let mut seen = HashSet::with_capacity(count);
        for index in 0..count {
            let record = methods_address.checked_add((index as u64).checked_mul(24)
                .ok_or(NativeExecutionError::EntryAddressOverflow)?)
                .ok_or(NativeExecutionError::EntryAddressOverflow)?;
            let name_ptr = self.memory.read_u64(record).map_err(NativeExecutionError::GuestMemory)?;
            let signature_slot = record.checked_add(8).ok_or(NativeExecutionError::EntryAddressOverflow)?;
            let function_slot = record.checked_add(16).ok_or(NativeExecutionError::EntryAddressOverflow)?;
            let signature_ptr = self.memory.read_u64(signature_slot).map_err(NativeExecutionError::GuestMemory)?;
            let function_ptr = self.memory.read_u64(function_slot).map_err(NativeExecutionError::GuestMemory)?;
            if name_ptr == 0 || signature_ptr == 0 || function_ptr == 0 || !self.is_executable_address(function_ptr) {
                return Err(NativeExecutionError::InvalidJniRegistration(format!("invalid JNI method pointer at entry {index}")));
            }
            let name = String::from_utf8(self.memory.read_c_string(name_ptr, 256).map_err(NativeExecutionError::GuestMemory)?)
                .map_err(|_| NativeExecutionError::InvalidJniRegistration(format!("method name {index} is not UTF-8")))?;
            let signature = String::from_utf8(self.memory.read_c_string(signature_ptr, 1024).map_err(NativeExecutionError::GuestMemory)?)
                .map_err(|_| NativeExecutionError::InvalidJniRegistration(format!("method signature {index} is not UTF-8")))?;
            if name.is_empty() || !is_valid_jni_method_descriptor(&signature) {
                return Err(NativeExecutionError::InvalidJniRegistration(format!("malformed JNI method declaration at entry {index}")));
            }
            let key = (class_descriptor.to_owned(), name, signature);
            if !seen.insert(key.clone()) {
                return Err(NativeExecutionError::InvalidJniRegistration(format!("duplicate JNI method declaration at entry {index}")));
            }
            staged.push((key, function_ptr));
        }
        for (key, address) in &staged { self.registered_natives.insert(key.clone(), *address); }
        Ok(staged.len())
    }

    pub fn unregister_jni_natives(&mut self, class_descriptor: &str) -> usize {
        let before = self.registered_natives.len();
        self.registered_natives.retain(|(class, _, _), _| class != class_descriptor);
        before - self.registered_natives.len()
    }

    pub fn resolve_registered_native(&self, class_descriptor: &str, method_name: &str, prototype: &str) -> Option<u64> {
        let key = (class_descriptor.to_owned(), method_name.to_owned(), prototype.to_owned());
        self.jni_state.registered_natives.get(&key).copied()
            .or_else(|| self.registered_natives.get(&key).copied())
    }

    /// Take the last recorded guest fault description (pc, instruction,
    /// registers) for inclusion in native failure diagnostics.
    pub fn take_guest_fault(&mut self) -> Option<String> {
        self.memory.take_fault()
    }

    /// Invoke a registered or statically-mangled JNI method in shared process memory.
    /// Only up to six integer/pointer arguments after JNIEnv and receiver are supported.
    pub fn run_jni_native(
        &mut self,
        class_descriptor: &str,
        method_name: &str,
        prototype: &str,
        jni_env: u64,
        receiver_or_class: u64,
        arguments: &[u64],
        cpu: &mut Arm64Cpu,
        instruction_budget: u64,
    ) -> Result<(Arm64RunReport, u64), NativeExecutionError> {
        if arguments.len() > 6 {
            return Err(NativeExecutionError::InvalidEntryPoint);
        }
        let target = self.resolve_registered_native(class_descriptor, method_name, prototype)
            .or_else(|| NativeGuestImage::jni_export_candidates(class_descriptor, method_name, prototype)
                .iter().find_map(|candidate| self.resolve_export_by_symbol(candidate)))
            .ok_or(NativeExecutionError::MissingExecutableEntry)?;
        let mut abi_arguments = Vec::with_capacity(arguments.len() + 2);
        abi_arguments.push(jni_env);
        abi_arguments.push(receiver_or_class);
        abi_arguments.extend_from_slice(arguments);
        let report = self.run_address(target, &abi_arguments, cpu, instruction_budget)?;
        if std::env::var_os("STRIDE_TRACE_NATIVE").is_some() {
            eprintln!(
                "NATIVE bridge:{}{}{} target={:#x} -> x0={:#x} steps={} stop={:?}",
                class_descriptor, method_name, prototype, target, cpu.x[0],
                report.instructions_executed, report.stop_reason
            );
        }
        Ok((report, cpu.x[0]))
    }

    fn resolve_export_by_symbol(&self, symbol: &str) -> Option<u64> {
        self.module_exports.values().find_map(|exports| exports.get(symbol).copied())
    }

    pub fn resolve_export(&self, soname: &str, symbol: &str) -> Option<u64> {
        self.module_exports.get(soname)?.get(symbol).copied()
    }

    pub fn is_executable_address(&self, address: u64) -> bool {
        self.executable_ranges.iter().any(|(start, end)| address >= *start && address < *end)
    }

    /// Execute a linked module entry in the shared process address space.
    /// Only scalar/pointer AAPCS64 arguments in x0..x7 are accepted here.
    pub fn run_address(
        &mut self,
        target: u64,
        arguments: &[u64],
        cpu: &mut Arm64Cpu,
        instruction_budget: u64,
    ) -> Result<Arm64RunReport, NativeExecutionError> {
        if arguments.len() > 8 || !self.is_executable_address(target) {
            return Err(NativeExecutionError::MissingExecutableEntry);
        }
        cpu.x = [0; 31];
        cpu.flags = Default::default();
        cpu.halted = false;
        cpu.pc = target;
        cpu.sp = self.stack_top;
        let return_address = self.memory.base().checked_add(self.memory.len() as u64)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?;
        cpu.x[30] = return_address;
        NativeGuestImage::prepare_aapcs64_arguments(cpu, arguments)?;
        // Chunked execution with cooperative scheduling between chunks: a main
        // thread that spins on a memory flag without any libc call still lets
        // pthread-created worker threads run every chunk, so spawn+flag-wait
        // loaders (Unity's NativeLoader) complete instead of dead-locking.
        const CHUNK: u64 = 1_000_000;
        let mut remaining = instruction_budget;
        let mut total_executed: u64 = 0;
        let mut completed: Option<Arm64RunReport> = None;
        while remaining > 0 {
            let slice = remaining.min(CHUNK);
            remaining -= slice;
            let bionic = self.bionic.clone();
            let executable_ranges = self.executable_ranges.clone();
            let tls_total_size = self.tls_total_size;
            let tls_template_image = self.tls_template_image.clone();
            let threads = &mut self.guest_threads;
            let next_thread_id = &mut self.next_guest_thread_id;
            let jni_state = &mut self.jni_state;
            let resume_pc = cpu.pc;
            let result = run_aarch64_with_return_trap(
                cpu, &mut self.memory, resume_pc, return_address, slice,
                |call_id, guest_cpu, guest_memory| {
                    if crate::jni_guest::is_jni_svc(call_id) {
                        jni_state.dispatch(call_id, guest_cpu, guest_memory).map_err(|reason| {
                            guest_memory.record_fault(format!("guest JNI call {:#06x} failed: {}", call_id, reason));
                            Arm64Error::ProcessAbiCallFailed { call_id }
                        })?;
                        return Ok(());
                    }
                    if dispatch_process_pthread(
                        call_id, &bionic, guest_cpu, guest_memory,
                        threads, next_thread_id, &executable_ranges,
                        tls_total_size, &tls_template_image,
                    ).map_err(|error| {
                        guest_memory.record_fault(format!("process ABI call {} failed: {:?}", call_id, error));
                        Arm64Error::ProcessAbiCallFailed { call_id }
                    })? {
                        return Ok(());
                    }
                    bionic.invoke_abi(call_id, guest_cpu, guest_memory).map_err(|reason| {
                        guest_memory.record_fault(format!("Bionic ABI call {} failed: {}", call_id, reason));
                        Arm64Error::ProcessAbiCallFailed { call_id }
                    })
                },
            );
            match result {
                Ok(report) => {
                    total_executed = total_executed.saturating_add(report.instructions_executed);
                    completed = Some(report);
                    break;
                }
                Err(Arm64Error::InstructionLimit) => {
                    total_executed = total_executed.saturating_add(slice);
                    // The main thread's slice is exhausted: run pending guest
                    // threads before resuming it (cooperative scheduling).
                    schedule_runnable_threads(
                        &mut self.memory, &self.bionic, &mut self.guest_threads,
                        &mut self.next_guest_thread_id, &self.executable_ranges,
                        self.tls_total_size, &self.tls_template_image,
                    );
                }
                Err(other) => return Err(NativeExecutionError::GuestMemory(other)),
            }
        }
        match completed {
            Some(mut report) => {
                report.instructions_executed = total_executed;
                Ok(report)
            }
            None => Err(NativeExecutionError::GuestMemory(Arm64Error::InstructionLimit)),
        }
    }

    pub fn run_export(
        &mut self,
        soname: &str,
        symbol: &str,
        arguments: &[u64],
        cpu: &mut Arm64Cpu,
        instruction_budget: u64,
    ) -> Result<Arm64RunReport, NativeExecutionError> {
        let target = self.resolve_export(soname, symbol)
            .ok_or(NativeExecutionError::MissingExecutableEntry)?;
        self.run_address(target, arguments, cpu, instruction_budget)
    }
}

impl NativeGuestImage {
    /// Resolve an already-loaded NativeLinker module by SONAME and create its
    /// guest execution view. Call apply_relocations() first and reject the
    /// module if the linker returned any relocation diagnostics.
    pub fn from_native_linker(linker: &NativeLinker, soname: &str) -> Result<Self, NativeExecutionError> {
        let module = linker.modules.get(soname)
            .ok_or_else(|| NativeExecutionError::NativeModuleNotFound(soname.to_owned()))?;
        let mut image = Self::from_linked_module(module)?;
        image.bionic = Some(linker.bionic.clone());
        Ok(image)
    }
    /// Build an executable guest image from Stride's existing NativeLinker output.
    /// The caller must run NativeLinker::apply_relocations first and verify that
    /// the module has no unresolved relocation diagnostics.
    pub fn from_linked_module(module: &LoadedNativeModule) -> Result<Self, NativeExecutionError> {
        if module.architecture != ElfArchitecture::Aarch64 { return Err(NativeExecutionError::UnsupportedArchitecture); }
        if module.mapped_image.len() as u64 != module.plan.image_size
            || module.mapped_image.len().checked_add(GUEST_NATIVE_STACK_SIZE)
                .and_then(|size| size.checked_add(GUEST_NATIVE_HEAP_SIZE))
                .and_then(|size| size.checked_add(crate::jni_guest::JNI_BOUNDARY_REGION_BYTES as usize))
                .filter(|size| *size <= MAX_GUEST_MEMORY).is_none() {
            return Err(NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit));
        }
        let image_base = module.load_bias.checked_add(module.plan.image_virtual_start)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?;
        let image_size = module.mapped_image.len() as u64;
        let stack_base = image_base.checked_add(image_size).ok_or(NativeExecutionError::EntryAddressOverflow)?;
        let stack_top = stack_base.checked_add(GUEST_NATIVE_STACK_SIZE as u64)
            .ok_or(NativeExecutionError::EntryAddressOverflow)? & !0xF;
        // The boundary sits above the stack's true end, rounded up to 16 bytes
        // so it never overlaps the stack mapping; the image is sized to its end.
        let jni_boundary_base = stack_base
            .checked_add(GUEST_NATIVE_STACK_SIZE as u64)
            .map(|value| (value + 0xF) & !0xF)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?;
        let total_end = jni_boundary_base
            .checked_add(crate::jni_guest::JNI_BOUNDARY_REGION_BYTES)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?;
        let mut image = module.mapped_image.clone();
        let total_bytes = usize::try_from(total_end.checked_sub(image_base)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?)
            .map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
        image.try_reserve_exact(total_bytes.checked_sub(image.len())
            .ok_or(NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?)
            .map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
        image.resize(total_bytes, 0);
        let mut memory = GuestMemory::from_bytes(image_base, image)
            .map_err(NativeExecutionError::GuestMemory)?;
        // Enforce the original ELF PT_LOAD permissions on each exact guest
        // segment range. A coarse 16 KiB iOS page may contain adjacent Android
        // RX and RW 4 KiB segments; mapping the page-wide union would create
        // guest RWX memory. Segment-granular ranges preserve W^X.
        for segment in &module.plan.segment_copies {
            let address = image_base.checked_add(segment.image_offset)
                .ok_or(NativeExecutionError::EntryAddressOverflow)?;
            let length = usize::try_from(segment.memory_size)
                .map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
            memory.map_protection(address, length, MemoryProtection {
                readable: segment.protection.readable,
                writable: segment.protection.writable,
                executable: segment.protection.executable,
            }).map_err(NativeExecutionError::GuestMemory)?;
        }
        memory.map_protection(stack_base, GUEST_NATIVE_STACK_SIZE, MemoryProtection {
            readable: true, writable: true, executable: false,
        }).map_err(NativeExecutionError::GuestMemory)?;
        memory.map_protection(jni_boundary_base, 0x1000, MemoryProtection {
            readable: true, writable: false, executable: true,
        }).map_err(NativeExecutionError::GuestMemory)?;
        memory.map_protection(jni_boundary_base + 0x1000, 0x2000, MemoryProtection {
            readable: true, writable: true, executable: false,
        }).map_err(NativeExecutionError::GuestMemory)?;
        // Second RX page: per-slot JNI thunks for unimplemented table entries.
        memory.map_protection(jni_boundary_base + 0x3000, 0x1000, MemoryProtection {
            readable: true, writable: false, executable: true,
        }).map_err(NativeExecutionError::GuestMemory)?;
        let mut jni_state = crate::jni_guest::JniGuestState::default();
        jni_state.install(&mut memory, jni_boundary_base)
            .map_err(NativeExecutionError::DynamicInfo)?;
        memory.configure_heap(GUEST_NATIVE_HEAP_SIZE).map_err(NativeExecutionError::GuestMemory)?;
        memory.enable_strict_protections();
        let (init_function, init_array) = collect_native_initializers(
            &memory, image_base, &module.plan, module.load_bias, &module.dynamic_tags,
        )?;
        let entry_point = module.jni_onload_address.unwrap_or(0);
        let report = NativeImageReport {
            soname: Some(module.name.clone()),
            needed_libraries: module.needed_libraries.clone(),
            image_base, image_size: module.plan.image_size, entry_point,
            mapped_pages: module.plan.pages.len(), relocated_symbols: module.relocations.len(),
        };
        Ok(Self {
            memory, plan: module.plan.clone(), entry_point, report,
            exports: module.exported_symbols.clone(), registered_natives: HashMap::new(), jni_state, init_function, init_array, stack_base, stack_top,
            stage: if !module.relocations.is_empty() { NativeLibraryStage::RelocationsApplied } else { NativeLibraryStage::ElfMaterialized },
            initializers_executed: false,
            jni_onload_executed: false,
            failure_reason: None,
            bionic: None,
        })
    }

    /// Validate the version returned by JNI_OnLoad against versions supported
    /// by this compatibility layer (JNI 1.1, 1.2, 1.4 and 1.6).
    pub fn validate_jni_version(version: i32) -> Result<u32, NativeExecutionError> {
        const JNI_VERSION_1_1: u32 = 0x0001_0001;
        const JNI_VERSION_1_2: u32 = 0x0001_0002;
        const JNI_VERSION_1_4: u32 = 0x0001_0004;
        const JNI_VERSION_1_6: u32 = 0x0001_0006;
        let value = version as u32;
        match value {
            JNI_VERSION_1_1 | JNI_VERSION_1_2 | JNI_VERSION_1_4 | JNI_VERSION_1_6 => Ok(value),
            _ => Err(NativeExecutionError::UnsupportedJniVersion(value)),
        }
    }

    /// Invoke JNI_OnLoad and reject unsupported/invalid version returns.
    pub fn run_jni_onload_checked(
        &mut self, java_vm: u64, reserved: u64, cpu: &mut Arm64Cpu, instruction_budget: u64,
    ) -> Result<(Arm64RunReport, u32), NativeExecutionError> {
        if self.jni_onload_executed {
            return Ok((Arm64RunReport { stop_reason: crate::arm64_guest::Arm64StopReason::Halted, instructions_executed: 0, final_pc: self.entry_point }, 0x0001_0006));
        }
        let (report, version) = match self.run_jni_onload(java_vm, reserved, cpu, instruction_budget) {
            Ok(pair) => pair,
            Err(error) => {
                self.stage = NativeLibraryStage::Failed;
                let fault = self.memory.take_fault()
                    .map(|context| format!(" | {context}"))
                    .unwrap_or_default();
                self.failure_reason = Some(format!("JNI_OnLoad execution failed: {:?}{}", error, fault));
                return Err(error);
            }
        };
        let validated_version = match Self::validate_jni_version(version) {
            Ok(v) => v,
            Err(error) => {
                self.stage = NativeLibraryStage::Failed;
                self.failure_reason = Some(format!("JNI_OnLoad returned unsupported version {:#x}", version));
                return Err(error);
            }
        };
        self.jni_onload_executed = true;
        self.stage = NativeLibraryStage::JniOnLoadExecuted;
        Ok((report, validated_version))
    }

    /// Invoke JNI_OnLoad with guest JavaVM* and reserved arguments. The return
    /// value is read from x0 after guest execution; the JavaVM bridge itself
    /// must be provided by a compatible guest-side JNI implementation.
    pub fn run_jni_onload(
        &mut self, java_vm: u64, reserved: u64, cpu: &mut Arm64Cpu, instruction_budget: u64,
    ) -> Result<(Arm64RunReport, i32), NativeExecutionError> {
        let report = self.run_export("JNI_OnLoad", &[java_vm, reserved], cpu, instruction_budget)?;
        Ok((report, cpu.x[0] as u32 as i32))
    }

    /// Invoke a statically-mangled JNI native export with guest handles and
    /// integer/pointer ABI words. This does not convert host JniEnv objects.
    pub fn run_jni_native(
        &mut self, class_descriptor: &str, method_name: &str, prototype: &str,
        jni_env: u64, receiver_or_class: u64, arguments: &[u64],
        cpu: &mut Arm64Cpu, instruction_budget: u64,
    ) -> Result<(Arm64RunReport, u64), NativeExecutionError> {
        let target = self.resolve_registered_native(class_descriptor, method_name, prototype)
            .or_else(|| Self::jni_export_candidates(class_descriptor, method_name, prototype).iter().find_map(|name| self.resolve_export(name)))
            .ok_or(NativeExecutionError::MissingExecutableEntry)?;
        let mut abi_arguments = Vec::with_capacity(arguments.len() + 2);
        abi_arguments.push(jni_env);
        abi_arguments.push(receiver_or_class);
        abi_arguments.extend_from_slice(arguments);
        let report = self.run_address(target, &abi_arguments, cpu, instruction_budget)?;
        self.stage = NativeLibraryStage::NativeMethodInvoked;
        Ok((report, cpu.x[0]))
    }
    /// Parse, plan, materialize, relocate, and permission-map one ARM64 ELF image.
    /// Undefined symbols are resolved by the caller to guest addresses; returning
    /// None fails relocation rather than installing a fake function address.
    pub fn from_elf<F>(
        bytes: &[u8],
        load_bias: u64,
        mut resolve_import: F,
    ) -> Result<Self, NativeExecutionError>
    where
        F: FnMut(&DynamicSymbol) -> Option<u64>,
    {
        let info = inspect_elf(bytes).map_err(|error| NativeExecutionError::Elf(format!("{error:?}")))?;
        if info.identity.architecture != ElfArchitecture::Aarch64 {
            return Err(NativeExecutionError::UnsupportedArchitecture);
        }
        if info.byte_order != ElfByteOrder::Little {
            return Err(NativeExecutionError::UnsupportedArchitecture);
        }

        let plan = plan_native_image(&info, load_bias).map_err(NativeExecutionError::LoadPlan)?;
        let image_size = usize::try_from(plan.image_size).map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
        if image_size.checked_add(GUEST_NATIVE_STACK_SIZE)
            .and_then(|size| size.checked_add(crate::jni_guest::JNI_BOUNDARY_REGION_BYTES as usize))
            .filter(|size| *size <= MAX_GUEST_MEMORY).is_none() {
            return Err(NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit));
        }
        let mut image = materialize_native_image(bytes, &plan).map_err(NativeExecutionError::Materialize)?;

        let mut exports = HashMap::new();
        let (needed_libraries, relocated_symbols, dynamic_tags) = if info.dynamic_segment.is_some() {
            let dynamic = inspect_elf_dynamic(bytes, &info)
                .map_err(|error| NativeExecutionError::DynamicInfo(format!("{error:?}")))?;
            let needed = dynamic.needed_libraries.clone();
            let dynamic_tags = dynamic.dynamic_tags.clone();
            for symbol in &dynamic.symbols {
                if symbol.section_index != 0 && !symbol.name.is_empty() && (symbol.binding == 1 || symbol.binding == 2) {
                    if let Some(address) = load_bias.checked_add(symbol.value) {
                        exports.entry(symbol.name.clone()).or_insert(address);
                    }
                }
            }
            let count = apply_relocations(
                &mut image,
                &plan,
                &dynamic,
                info.byte_order,
                &mut resolve_import,
            ).map_err(NativeExecutionError::Relocation)?;
            (needed, count, dynamic_tags)
        } else {
            (Vec::new(), 0, Vec::new())
        };

        let image_base = load_bias.checked_add(plan.image_virtual_start)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?;
        let entry_point = load_bias.checked_add(info.entry)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?;
        let image_size = image.len() as u64;
        let stack_base = image_base.checked_add(image_size).ok_or(NativeExecutionError::EntryAddressOverflow)?;
        let stack_top = stack_base.checked_add(GUEST_NATIVE_STACK_SIZE as u64).ok_or(NativeExecutionError::EntryAddressOverflow)? & !0xF;
        // The boundary sits above the stack's true end, rounded up to 16 bytes
        // so it never overlaps the stack mapping; the image is sized to its end.
        let jni_boundary_base = stack_base
            .checked_add(GUEST_NATIVE_STACK_SIZE as u64)
            .map(|value| (value + 0xF) & !0xF)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?;
        let total_end = jni_boundary_base
            .checked_add(crate::jni_guest::JNI_BOUNDARY_REGION_BYTES)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?;
        let total_bytes = usize::try_from(total_end.checked_sub(image_base)
            .ok_or(NativeExecutionError::EntryAddressOverflow)?)
            .map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
        image.try_reserve_exact(total_bytes.checked_sub(image.len())
            .ok_or(NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?)
            .map_err(|_| NativeExecutionError::GuestMemory(Arm64Error::MemoryLimit))?;
        image.resize(total_bytes, 0);
        let mut memory = GuestMemory::from_bytes(image_base, image)
            .map_err(NativeExecutionError::GuestMemory)?;

        for page in &plan.pages {
            let protection = MemoryProtection {
                readable: page.protection.readable,
                writable: page.protection.writable,
                executable: page.protection.executable,
            };
            let address = image_base.checked_add(page.image_offset)
                .ok_or(NativeExecutionError::EntryAddressOverflow)?;
            memory.map_protection(address, stride_native_loader::IOS_PAGE_SIZE as usize, protection)
                .map_err(NativeExecutionError::GuestMemory)?;
        }

        memory.map_protection(stack_base, GUEST_NATIVE_STACK_SIZE, MemoryProtection { readable: true, writable: true, executable: false })
            .map_err(NativeExecutionError::GuestMemory)?;
        memory.map_protection(jni_boundary_base, 0x1000, MemoryProtection {
            readable: true, writable: false, executable: true,
        }).map_err(NativeExecutionError::GuestMemory)?;
        memory.map_protection(jni_boundary_base + 0x1000, 0x2000, MemoryProtection {
            readable: true, writable: true, executable: false,
        }).map_err(NativeExecutionError::GuestMemory)?;
        // Second RX page: per-slot JNI thunks for unimplemented table entries.
        memory.map_protection(jni_boundary_base + 0x3000, 0x1000, MemoryProtection {
            readable: true, writable: false, executable: true,
        }).map_err(NativeExecutionError::GuestMemory)?;
        let mut jni_state = crate::jni_guest::JniGuestState::default();
        jni_state.install(&mut memory, jni_boundary_base)
            .map_err(NativeExecutionError::DynamicInfo)?;
        memory.enable_strict_protections();

        let (init_function, init_array) = collect_native_initializers(
            &memory, image_base, &plan, load_bias, &dynamic_tags,
        )?;
        let report = NativeImageReport {
            soname: None,
            needed_libraries,
            image_base,
            image_size: plan.image_size,
            entry_point,
            mapped_pages: plan.pages.len(),
            relocated_symbols,
        };
        Ok(Self {
            memory, plan, entry_point, report, exports, registered_natives: HashMap::new(), jni_state, init_function, init_array, stack_base, stack_top,
            stage: if relocated_symbols > 0 { NativeLibraryStage::RelocationsApplied } else { NativeLibraryStage::ElfMaterialized },
            initializers_executed: false,
            jni_onload_executed: false,
            failure_reason: None,
            bionic: None,
        })
    }

    /// Run DT_INIT followed by DT_INIT_ARRAY entries after dependencies have
    /// been relocated and initialized. Each constructor receives no arguments.
    /// The caller is responsible for invoking this once per module in dependency order.
    pub fn run_initializers(
        &mut self,
        cpu: &mut Arm64Cpu,
        instruction_budget_per_constructor: u64,
    ) -> Result<Vec<Arm64RunReport>, NativeExecutionError> {
        if self.initializers_executed { return Ok(Vec::new()); }
        let mut targets = Vec::with_capacity(self.init_array.len() + if self.init_function.is_some() { 1 } else { 0 });
        if let Some(address) = self.init_function { targets.push(address); }
        targets.extend(self.init_array.iter().copied());
        let mut reports = Vec::with_capacity(targets.len());
        for target in targets {
            match self.run_address(target, &[], cpu, instruction_budget_per_constructor) {
                Ok(report) => reports.push(report),
                Err(error) => {
                    self.stage = NativeLibraryStage::Failed;
                    let fault = self.memory.take_fault()
                        .map(|context| format!(" | {context}"))
                        .unwrap_or_default();
                    self.failure_reason = Some(format!("Initializer at {:#x} failed: {:?}{}", target, error, fault));
                    return Err(error);
                }
            }
        }
        self.initializers_executed = true;
        self.stage = NativeLibraryStage::InitializersExecuted;
        Ok(reports)
    }

    /// Execute the ELF entry point using the current bounded interpreter subset.
    /// Uses the writable guest stack region allocated alongside this image.
    pub fn run_entry(
        &mut self,
        cpu: &mut Arm64Cpu,
        stack_pointer: u64,
        instruction_budget: u64,
    ) -> Result<Arm64RunReport, NativeExecutionError> {
        if !self.is_executable_address(self.entry_point) || stack_pointer & 0xF != 0 || stack_pointer < self.stack_base || stack_pointer > self.stack_top {
            return Err(NativeExecutionError::InvalidEntryPoint);
        }
        cpu.pc = self.entry_point;
        cpu.sp = stack_pointer;
        cpu.x[30] = 0;
        run_aarch64(cpu, &mut self.memory, self.entry_point, instruction_budget)
            .map_err(NativeExecutionError::GuestMemory)
    }

    /// Parse a guest JNINativeMethod array and register its function pointers.
    /// Each AArch64 record is { name*, signature*, fnPtr } (24 bytes). All
    /// strings must be readable guest memory and each function must belong to
    /// an executable page in this image. Registration is staged atomically.
    pub fn register_jni_natives(
        &mut self, class_descriptor: &str, methods_address: u64, count: usize,
    ) -> Result<usize, NativeExecutionError> {
        if count > 4096 || (count > 0 && methods_address == 0) {
            return Err(NativeExecutionError::InvalidJniRegistration("invalid method count or null method table".into()));
        }
        if !class_descriptor.starts_with('L') || !class_descriptor.ends_with(';') {
            return Err(NativeExecutionError::InvalidJniRegistration("class descriptor must use L...; form".into()));
        }
        let mut staged = Vec::with_capacity(count);
        let mut seen = HashSet::with_capacity(count);
        for index in 0..count {
            let offset = (index as u64).checked_mul(24).ok_or(NativeExecutionError::EntryAddressOverflow)?;
            let record = methods_address.checked_add(offset).ok_or(NativeExecutionError::EntryAddressOverflow)?;
            let name_ptr = self.memory.read_u64(record).map_err(NativeExecutionError::GuestMemory)?;
            let signature_ptr = self.memory.read_u64(record.checked_add(8).ok_or(NativeExecutionError::EntryAddressOverflow)?)
                .map_err(NativeExecutionError::GuestMemory)?;
            let function_ptr = self.memory.read_u64(record.checked_add(16).ok_or(NativeExecutionError::EntryAddressOverflow)?)
                .map_err(NativeExecutionError::GuestMemory)?;
            if name_ptr == 0 || signature_ptr == 0 || function_ptr == 0 || !self.is_executable_address(function_ptr) {
                return Err(NativeExecutionError::InvalidJniRegistration(format!("invalid JNI method pointer at entry {index}")));
            }
            let name = String::from_utf8(self.memory.read_c_string(name_ptr, 256).map_err(NativeExecutionError::GuestMemory)?)
                .map_err(|_| NativeExecutionError::InvalidJniRegistration(format!("method name {index} is not UTF-8")))?;
            let signature = String::from_utf8(self.memory.read_c_string(signature_ptr, 1024).map_err(NativeExecutionError::GuestMemory)?)
                .map_err(|_| NativeExecutionError::InvalidJniRegistration(format!("method signature {index} is not UTF-8")))?;
            if name.is_empty() || !is_valid_jni_method_descriptor(&signature) {
                return Err(NativeExecutionError::InvalidJniRegistration(format!("malformed JNI method declaration at entry {index}")));
            }
            let key = (class_descriptor.to_owned(), name, signature);
            if !seen.insert(key.clone()) {
                return Err(NativeExecutionError::InvalidJniRegistration(format!("duplicate JNI method declaration at entry {index}")));
            }
            staged.push((key, function_ptr));
        }
        for (key, address) in staged.iter() { self.registered_natives.insert(key.clone(), *address); }
        if !self.registered_natives.is_empty() { self.stage = NativeLibraryStage::NativeMethodsRegistered; }
        Ok(staged.len())
    }

    /// Implements the state change requested by JNI UnregisterNatives.
    /// Returns the number of guest native bindings removed for this class.
    pub fn unregister_jni_natives(&mut self, class_descriptor: &str) -> usize {
        let before = self.registered_natives.len();
        self.registered_natives.retain(|(class, _, _), _| class != class_descriptor);
        before - self.registered_natives.len()
    }

    pub fn resolve_registered_native(&self, class_descriptor: &str, method_name: &str, prototype: &str) -> Option<u64> {
        let key = (class_descriptor.to_owned(), method_name.to_owned(), prototype.to_owned());
        self.jni_state.registered_natives.get(&key).copied()
            .or_else(|| self.registered_natives.get(&key).copied())
    }
    /// Resolve a globally/weakly exported ELF symbol to its guest virtual address.
    pub fn resolve_export(&self, symbol: &str) -> Option<u64> {
        self.exports.get(symbol).copied()
    }

    /// Execute one exported function with up to eight AAPCS64 integer/pointer
    /// arguments. This runs guest instructions in the bounded interpreter.
    pub fn run_export(
        &mut self, symbol: &str, arguments: &[u64], cpu: &mut Arm64Cpu, instruction_budget: u64,
    ) -> Result<Arm64RunReport, NativeExecutionError> {
        if arguments.len() > 8 { return Err(NativeExecutionError::InvalidEntryPoint); }
        let target = self.resolve_export(symbol).ok_or(NativeExecutionError::MissingExecutableEntry)?;
        self.run_address(target, arguments, cpu, instruction_budget)
    }

    fn run_address(
        &mut self, target: u64, arguments: &[u64], cpu: &mut Arm64Cpu, instruction_budget: u64,
    ) -> Result<Arm64RunReport, NativeExecutionError> {
        if arguments.len() > 8 || !self.is_executable_address(target) {
            return Err(NativeExecutionError::MissingExecutableEntry);
        }
        cpu.x = [0; 31];
        cpu.flags = Default::default();
        cpu.halted = false;
        cpu.pc = target;
        // Isolated images have no Bionic TLS block, but NDK code reads TPIDR_EL0 (stack-protector
        // canary at TP+0x28, errno, ...). Reserve a zeroed TLS block above the stack pointer so those
        // reads hit mapped memory of *this* image rather than a stale or null thread pointer.
        let tls_block = self.stack_top.saturating_sub(0x400);
        let _ = self.memory.fill(tls_block, 0x400, 0);
        cpu.tpidr_el0 = tls_block;
        cpu.sp = self.stack_top.saturating_sub(0x800);
        cpu.x[30] = 0;
        Self::prepare_aapcs64_arguments(cpu, arguments)?;
        let jni_state = &mut self.jni_state;
        if let Some(bionic) = self.bionic.clone() {
            run_aarch64_with_trap_handler(
                cpu, &mut self.memory, target, instruction_budget,
                |call_id, guest_cpu, guest_memory| {
                    if crate::jni_guest::is_jni_svc(call_id) {
                        jni_state.dispatch(call_id, guest_cpu, guest_memory).map_err(|reason| {
                            guest_memory.record_fault(format!("guest JNI call {:#06x} failed: {}", call_id, reason));
                            Arm64Error::ProcessAbiCallFailed { call_id }
                        })?;
                        return Ok(());
                    }
                    bionic.invoke_abi(call_id, guest_cpu, guest_memory).map_err(|reason| {
                        guest_memory.record_fault(format!("Bionic ABI call {} failed: {}", call_id, reason));
                        Arm64Error::ProcessAbiCallFailed { call_id }
                    })
                },
            ).map_err(NativeExecutionError::GuestMemory)
        } else {
            run_aarch64_with_trap_handler(
                cpu, &mut self.memory, target, instruction_budget,
                |call_id, guest_cpu, guest_memory| {
                    if crate::jni_guest::is_jni_svc(call_id) {
                        jni_state.dispatch(call_id, guest_cpu, guest_memory).map_err(|reason| {
                            guest_memory.record_fault(format!("guest JNI call {:#06x} failed: {}", call_id, reason));
                            Arm64Error::ProcessAbiCallFailed { call_id }
                        })?;
                        return Ok(());
                    }
                    Err(Arm64Error::UnsupportedInstruction(0xD400_0001 | ((call_id as u32) << 5)))
                },
            ).map_err(NativeExecutionError::GuestMemory)
        }
    }
    /// JNI short/long native symbol candidates using JNI name-escaping rules.
    pub fn jni_export_candidates(class_descriptor: &str, method_name: &str, prototype: &str) -> Vec<String> {
        fn encode(value: &str) -> String {
            let mut output = String::new();
            for ch in value.chars() {
                match ch {
                    '/' | '.' => output.push('_'),
                    '_' => output.push_str("_1"),
                    ';' => output.push_str("_2"),
                    '[' => output.push_str("_3"),
                    ch if ch.is_ascii_alphanumeric() => output.push(ch),
                    ch => output.push_str(&format!("_0{:04x}", ch as u32)),
                }
            }
            output
        }
        let owner = class_descriptor.trim_start_matches('L').trim_end_matches(';');
        let args = prototype.split_once('(').and_then(|(_, rest)| rest.split_once(')'))
            .map(|(arguments, _)| arguments).unwrap_or("");
        let base = format!("Java_{}_{}", encode(owner), encode(method_name));
        vec![base.clone(), format!("{}__{}", base, encode(args))]
    }

    /// Resolve a DEX native declaration against JNI-mangled ELF exports.
    pub fn resolve_jni_export(&self, class_descriptor: &str, method_name: &str, prototype: &str) -> Option<u64> {
        Self::jni_export_candidates(class_descriptor, method_name, prototype)
            .iter().find_map(|candidate| self.resolve_export(candidate))
    }
    /// Place up to eight integer/pointer arguments in AAPCS64 x0..x7.
    /// This is register preparation only; floating-point/SIMD arguments,
    /// stack arguments, JNI reference conversion and callbacks are not handled.
    pub fn prepare_aapcs64_arguments(
        cpu: &mut Arm64Cpu,
        arguments: &[u64],
    ) -> Result<(), NativeExecutionError> {
        if arguments.len() > 8 {
            return Err(NativeExecutionError::InvalidEntryPoint);
        }
        cpu.x[..arguments.len()].copy_from_slice(arguments);
        Ok(())
    }

    /// Set up the JavaVM/JNIEnv pointer-to-function-table layout for this image.
    /// The tables are materialized by `jni_guest` (real SVC trampolines in every
    /// slot, installed when the image was built); this accessor returns the
    /// (JavaVM*, JNIEnv*) pair for JNI_OnLoad argument marshalling.
    pub fn setup_guest_jni_environment(&mut self) -> Result<(u64, u64), NativeExecutionError> {
        let layout = self.jni_state.layout
            .ok_or_else(|| NativeExecutionError::DynamicInfo(
                "guest JNI boundary has not been installed".to_owned(),
            ))?;
        Ok((layout.vm_struct(), layout.env_struct()))
    }
    pub fn is_executable_address(&self, address: u64) -> bool {
        self.plan.segment_copies.iter().any(|segment| {
            if !segment.protection.executable { return false; }
            let start = self.report.image_base.saturating_add(segment.image_offset);
            let end = start.saturating_add(segment.memory_size);
            address >= start && address < end
        })
    }

    pub fn page_protection(&self, address: u64) -> Option<PageProtection> {
        self.plan.pages.iter().find_map(|page| {
            let start = self.report.image_base.checked_add(page.image_offset)?;
            let end = start.checked_add(stride_native_loader::IOS_PAGE_SIZE)?;
            (address >= start && address < end).then_some(page.protection)
        })
    }
}

/// Convenience path for a pre-inspected ELF program header table. Kept separate
/// from from_elf so higher-level package loaders can reuse their parsed metadata.
pub fn plan_guest_native_image(
    info: &ElfProgramInfo,
    load_bias: u64,
) -> Result<NativeImagePlan, NativeExecutionError> {
    if info.identity.architecture != ElfArchitecture::Aarch64 {
        return Err(NativeExecutionError::UnsupportedArchitecture);
    }
    plan_native_image(info, load_bias).map_err(NativeExecutionError::LoadPlan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_process_guest_thread_uses_independent_stack_tls_and_join_state() {
        use stride_native_loader::{NativeImagePlan, PageProtection, PlannedPage, SegmentCopy};
        let load_bias = 0x0000_7000_0000_0000u64;
        let rx = PageProtection { readable: true, writable: false, executable: true };
        let mut code = Vec::new();
        code.extend_from_slice(&0xD280_0540u32.to_le_bytes()); // MOVZ X0, #42
        code.extend_from_slice(&0xD65F_03C0u32.to_le_bytes()); // RET
        let module = LoadedNativeModule {
            name: "libthread-fixture.so".into(),
            architecture: ElfArchitecture::Aarch64,
            plan: NativeImagePlan {
                load_bias, image_virtual_start: 0, image_size: code.len() as u64,
                pages: vec![PlannedPage { image_offset: 0, protection: rx }],
                segment_copies: vec![SegmentCopy {
                    file_offset: 0, image_offset: 0, file_size: code.len() as u64,
                    memory_size: code.len() as u64, protection: rx,
                }],
                architecture: ElfArchitecture::Aarch64,
            
            tls_template: None
},
            mapped_image: code,
            relocations: Vec::new(),
            dynamic_symbols: Vec::new(),
            load_bias,
            exported_symbols: HashMap::from([("thread_entry".into(), load_bias)]),
            needed_libraries: Vec::new(),
            dynamic_tags: Vec::new(),
            has_jni_onload: false,
            jni_onload_address: None,
            tls_template: None,
            tls_symbols: HashMap::new(),
        };
        let mut process = NativeGuestProcess::from_modules(&[&module], BionicEnvironment::new())
            .expect("shared process address space");
        let thread_id = process.create_guest_thread(load_bias, 0, 16 * 1024, 256)
            .expect("guest thread creation");
        let report = process.run_guest_thread_slice(thread_id, 16)
            .expect("guest thread execution");
        assert_eq!(report.stop_reason, crate::arm64_guest::Arm64StopReason::Halted);
        assert_eq!(process.guest_thread_state(thread_id), Some(&NativeGuestThreadState::Exited(42)));
        assert_eq!(process.join_guest_thread(thread_id).unwrap(), 42);
        assert_eq!(process.guest_thread_state(thread_id), Some(&NativeGuestThreadState::Joined));
        assert!(process.join_guest_thread(thread_id).is_err());
    }

    #[test]
    fn native_process_maps_multiple_modules_into_one_mutable_address_space() {
        use stride_native_loader::{NativeImagePlan, PageProtection, PlannedPage, SegmentCopy};

        fn module(name: &str, base: u64) -> LoadedNativeModule {
            let rx = PageProtection { readable: true, writable: false, executable: true };
            let rw = PageProtection { readable: true, writable: true, executable: false };
            LoadedNativeModule {
                name: name.into(),
                architecture: ElfArchitecture::Aarch64,
                plan: NativeImagePlan {
                    load_bias: base,
                    image_virtual_start: 0,
                    image_size: 0x2000,
                    pages: vec![
                        PlannedPage { image_offset: 0, protection: rx },
                        PlannedPage { image_offset: 0x1000, protection: rw },
                    ],
                    segment_copies: vec![
                        SegmentCopy { file_offset: 0, image_offset: 0, file_size: 0x1000, memory_size: 0x1000, protection: rx },
                        SegmentCopy { file_offset: 0x1000, image_offset: 0x1000, file_size: 0x1000, memory_size: 0x1000, protection: rw },
                    ],
                    architecture: ElfArchitecture::Aarch64,
                
                tls_template: None
},
                mapped_image: vec![0; 0x2000],
                relocations: Vec::new(),
                dynamic_symbols: Vec::new(),
                load_bias: base,
                exported_symbols: HashMap::new(),
                needed_libraries: Vec::new(),
                dynamic_tags: Vec::new(),
                has_jni_onload: false,
                jni_onload_address: None,
                tls_template: None,
                tls_symbols: HashMap::new(),
            }
        }

        let first = module("libfirst.so", 0x0000_7000_0000_0000);
        let second = module("libsecond.so", 0x0000_7000_0001_0000);
        let mut process = NativeGuestProcess::from_modules(
            &[&first, &second], BionicEnvironment::new(),
        ).expect("shared process mapping");
        let shared_data = first.load_bias + 0x1000;
        process.memory.write_u64(shared_data, 0x1234_5678_9abc_def0).unwrap();
        assert_eq!(process.memory.read_u64(shared_data).unwrap(), 0x1234_5678_9abc_def0);
        assert!(process.is_executable_address(first.load_bias));
        assert!(process.is_executable_address(second.load_bias));
        assert!(!process.is_executable_address(shared_data));
    }

    #[test]
    fn native_process_rejects_overlapping_segment_ranges() {
        use stride_native_loader::{NativeImagePlan, PageProtection, PlannedPage, SegmentCopy};
        let rx = PageProtection { readable: true, writable: false, executable: true };
        let module = |name: &str| LoadedNativeModule {
            name: name.into(),
            architecture: ElfArchitecture::Aarch64,
            plan: NativeImagePlan {
                load_bias: 0x0000_7000_0000_0000,
                image_virtual_start: 0,
                image_size: 0x1000,
                pages: vec![PlannedPage { image_offset: 0, protection: rx }],
                segment_copies: vec![SegmentCopy {
                    file_offset: 0, image_offset: 0, file_size: 0x1000,
                    memory_size: 0x1000, protection: rx,
                }],
                architecture: ElfArchitecture::Aarch64,
            
            tls_template: None
},
            mapped_image: vec![0; 0x1000],
            relocations: Vec::new(),
            dynamic_symbols: Vec::new(),
            load_bias: 0x0000_7000_0000_0000,
            exported_symbols: HashMap::new(),
            needed_libraries: Vec::new(),
            dynamic_tags: Vec::new(),
            has_jni_onload: false,
            jni_onload_address: None,
            tls_template: None,
            tls_symbols: HashMap::new(),
        };
        let first = module("libfirst.so");
        let second = module("libsecond.so");
        let result = NativeGuestProcess::from_modules(
            &[&first, &second], BionicEnvironment::new(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn maps_adjacent_rx_and_rw_segments_without_creating_guest_rwx() {
        let load_bias = 0x0000_7000_0000_0000u64;
        let rx = PageProtection { readable: true, writable: false, executable: true };
        let rw = PageProtection { readable: true, writable: true, executable: false };
        let module = LoadedNativeModule {
            name: "libsegment-fixture.so".into(),
            architecture: ElfArchitecture::Aarch64,
            plan: NativeImagePlan {
                load_bias,
                image_virtual_start: 0,
                image_size: 0x4000,
                pages: vec![stride_native_loader::PlannedPage {
                    image_offset: 0,
                    protection: PageProtection { readable: true, writable: true, executable: true },
                }],
                segment_copies: vec![
                    stride_native_loader::SegmentCopy {
                        file_offset: 0, image_offset: 0, file_size: 0x1000,
                        memory_size: 0x1000, protection: rx,
                    },
                    stride_native_loader::SegmentCopy {
                        file_offset: 0x1000, image_offset: 0x1000, file_size: 0x1000,
                        memory_size: 0x1000, protection: rw,
                    },
                ],
                architecture: ElfArchitecture::Aarch64,
            
            tls_template: None
},
            mapped_image: vec![0; 0x4000],
            relocations: Vec::new(),
            dynamic_symbols: Vec::new(),
            load_bias,
            exported_symbols: HashMap::new(),
            needed_libraries: Vec::new(),
            dynamic_tags: Vec::new(),
            has_jni_onload: false,
            jni_onload_address: None,
            tls_template: None,
            tls_symbols: HashMap::new(),
        };

        let mut image = NativeGuestImage::from_linked_module(&module).unwrap();
        assert!(image.is_executable_address(load_bias));
        assert!(!image.is_executable_address(load_bias + 0x1000));
        assert!(image.memory.read_u32(load_bias).is_ok());
        assert!(image.memory.write_u32(load_bias, 1).is_err());
        assert!(image.memory.read_u32(load_bias + 0x1000).is_ok());
        assert!(image.memory.write_u32(load_bias + 0x1000, 1).is_ok());
    }

    #[test]
    fn process_mapping_preserves_loaded_segment_when_another_image_gap_overlaps_it() {
        use stride_native_loader::{NativeImagePlan, PageProtection, SegmentCopy};
        let rw = PageProtection { readable: true, writable: true, executable: false };
        let first_base = 0x0000_7000_0000_0000u64;
        let second_base = first_base + 0x800;
        let first = LoadedNativeModule {
            name: "libfirst.so".into(), architecture: ElfArchitecture::Aarch64,
            plan: NativeImagePlan {
                load_bias: first_base, image_virtual_start: 0, image_size: 0x2000,
                pages: Vec::new(),
                segment_copies: vec![SegmentCopy {
                    file_offset: 0, image_offset: 0x1000, file_size: 0x1000,
                    memory_size: 0x1000, protection: rw,
                }],
                architecture: ElfArchitecture::Aarch64,
            
            tls_template: None
},
            mapped_image: {
                let mut image = vec![0; 0x2000];
                image[0x1000..0x2000].fill(0xA5);
                image
            },
            relocations: Vec::new(), dynamic_symbols: Vec::new(), load_bias: first_base,
            exported_symbols: HashMap::new(), needed_libraries: Vec::new(),
            dynamic_tags: Vec::new(), has_jni_onload: false, jni_onload_address: None,
            tls_template: None, tls_symbols: HashMap::new(),
};
        let second = LoadedNativeModule {
            name: "libsecond.so".into(), architecture: ElfArchitecture::Aarch64,
            plan: NativeImagePlan {
                load_bias: second_base, image_virtual_start: 0, image_size: 0x1000,
                pages: Vec::new(),
                segment_copies: vec![SegmentCopy {
                    file_offset: 0, image_offset: 0, file_size: 0x800,
                    memory_size: 0x800, protection: rw,
                }],
                architecture: ElfArchitecture::Aarch64,
            
            tls_template: None
},
            mapped_image: vec![0; 0x1000],
            relocations: Vec::new(), dynamic_symbols: Vec::new(), load_bias: second_base,
            exported_symbols: HashMap::new(), needed_libraries: Vec::new(),
            dynamic_tags: Vec::new(), has_jni_onload: false, jni_onload_address: None,
            tls_template: None, tls_symbols: HashMap::new(),
};

        let process = NativeGuestProcess::from_modules(
            &[&first, &second], BionicEnvironment::new(),
        ).expect("disjoint PT_LOAD ranges should map despite overlapping staging-buffer spans");
        assert_eq!(process.memory.read_u8(first_base + 0x1000).unwrap(), 0xA5);
        assert_eq!(process.memory.read_u8(first_base + 0x1800).unwrap(), 0xA5);
        assert!(process.memory.read_u8(first_base + 0x700).is_err());
    }

    #[test]
    fn validates_jni_method_descriptors_strictly() {
        for valid in ["()V", "(I)I", "(Ljava/lang/String;[I)Z", "([[Ljava/lang/Object;)Ljava/lang/String;"] {
            assert!(is_valid_jni_method_descriptor(valid), "expected valid descriptor: {valid}");
        }
        for invalid in ["", "I)V", "(V)V", "(Ljava/lang/String)V", "([V)V", "()VV", "(L;)V", "(I)"] {
            assert!(!is_valid_jni_method_descriptor(invalid), "expected invalid descriptor: {invalid}");
        }
    }

    #[test]
    fn accepts_only_supported_jni_onload_versions() {
        assert_eq!(NativeGuestImage::validate_jni_version(0x0001_0001).unwrap(), 0x0001_0001);
        assert_eq!(NativeGuestImage::validate_jni_version(0x0001_0002).unwrap(), 0x0001_0002);
        assert_eq!(NativeGuestImage::validate_jni_version(0x0001_0004).unwrap(), 0x0001_0004);
        assert!(NativeGuestImage::validate_jni_version(0x0001_0008).is_err());
        assert!(NativeGuestImage::validate_jni_version(0).is_err());
    }

    #[test]
    fn rejects_non_aarch64_image_before_mapping() {
        // ELF magic and class are intentionally insufficient: inspect_elf must
        // parse a complete header, and architecture is checked before mapping.
        let result = NativeGuestImage::from_elf(&[0u8; 64], DEFAULT_GUEST_LOAD_BIAS, |_| None);
        assert!(matches!(result, Err(NativeExecutionError::Elf(_))));
    }

    #[test]
    fn aapcs64_argument_registers_are_bounded() {
        let mut cpu = Arm64Cpu::default();
        NativeGuestImage::prepare_aapcs64_arguments(&mut cpu, &[1, 2, 3]).unwrap();
        assert_eq!(&cpu.x[..3], &[1, 2, 3]);
        assert!(NativeGuestImage::prepare_aapcs64_arguments(&mut cpu, &[0; 9]).is_err());
    }
    #[test]
    fn unregisters_only_the_requested_classes_native_methods() {
        let mut image = NativeGuestImage {
            memory: GuestMemory::new(DEFAULT_GUEST_LOAD_BIAS, 4096).unwrap(),
            plan: NativeImagePlan {
                load_bias: DEFAULT_GUEST_LOAD_BIAS,
                image_virtual_start: 0,
                image_size: 4096,
                pages: Vec::new(),
                segment_copies: Vec::new(),
                architecture: stride_elf_inspector::ElfArchitecture::Aarch64,
            
            tls_template: None
},
            entry_point: 0, report: NativeImageReport {
                soname: None, needed_libraries: Vec::new(), image_base: DEFAULT_GUEST_LOAD_BIAS,
                image_size: 4096, entry_point: 0, mapped_pages: 0, relocated_symbols: 0,
            },
            exports: HashMap::new(),
            registered_natives: HashMap::from([
                (("Lcom/example/A;".into(), "start".into(), "()V".into()), 1),
                (("Lcom/example/A;".into(), "stop".into(), "()V".into()), 2),
                (("Lcom/example/B;".into(), "start".into(), "()V".into()), 3),
            ]),
            jni_state: crate::jni_guest::JniGuestState::default(),
            init_function: None, init_array: Vec::new(),
            stack_base: DEFAULT_GUEST_LOAD_BIAS, stack_top: DEFAULT_GUEST_LOAD_BIAS + 4096,
            stage: NativeLibraryStage::ElfMaterialized,
            initializers_executed: false,
            jni_onload_executed: false,
            failure_reason: None,
            bionic: None,
        };
        assert_eq!(image.unregister_jni_natives("Lcom/example/A;"), 2);
        assert_eq!(image.registered_natives.len(), 1);
        assert_eq!(image.resolve_registered_native("Lcom/example/B;", "start", "()V"), Some(3));
        assert_eq!(image.unregister_jni_natives("Lmissing;"), 0);
    }

    #[test]
    fn generates_jni_short_and_long_symbol_names() {
        let names = NativeGuestImage::jni_export_candidates(
            "Lcom/example/Game_Native;", "nativeInit", "(Ljava/lang/String;I)V",
        );
        assert_eq!(names[0], "Java_com_example_Game_1Native_nativeInit");
        assert_eq!(names[1], "Java_com_example_Game_1Native_nativeInit__Ljava_lang_String_2I");
    }
    #[test]
    fn stage_transitions_and_descriptions_distinguish_all_seven_phases() {
        assert_eq!(NativeLibraryStage::ElfInspected.as_str(), "ELF inspected");
        assert_eq!(NativeLibraryStage::ElfMaterialized.as_str(), "ELF materialized");
        assert_eq!(NativeLibraryStage::RelocationsApplied.as_str(), "Relocations applied");
        assert_eq!(NativeLibraryStage::InitializersExecuted.as_str(), "Initializers executed");
        assert_eq!(NativeLibraryStage::JniOnLoadExecuted.as_str(), "JNI_OnLoad executed");
        assert_eq!(NativeLibraryStage::NativeMethodsRegistered.as_str(), "Native methods registered");
        assert_eq!(NativeLibraryStage::NativeMethodInvoked.as_str(), "Native method actually invoked");
        assert_eq!(NativeLibraryStage::Failed.as_str(), "Failed");
        assert!(NativeLibraryStage::ElfInspected < NativeLibraryStage::ElfMaterialized);
        assert!(NativeLibraryStage::ElfMaterialized < NativeLibraryStage::RelocationsApplied);
        assert!(NativeLibraryStage::RelocationsApplied < NativeLibraryStage::InitializersExecuted);
        assert!(NativeLibraryStage::InitializersExecuted < NativeLibraryStage::JniOnLoadExecuted);
        assert!(NativeLibraryStage::JniOnLoadExecuted < NativeLibraryStage::NativeMethodsRegistered);
        assert!(NativeLibraryStage::NativeMethodsRegistered < NativeLibraryStage::NativeMethodInvoked);
    }

    #[test]
    fn initializers_idempotency_guard_prevents_repeated_execution() {
        let mut image = NativeGuestImage {
            memory: GuestMemory::new(DEFAULT_GUEST_LOAD_BIAS, 4096).unwrap(),
            plan: NativeImagePlan {
                load_bias: DEFAULT_GUEST_LOAD_BIAS,
                image_virtual_start: 0,
                image_size: 4096,
                pages: Vec::new(),
                segment_copies: Vec::new(),
                architecture: stride_elf_inspector::ElfArchitecture::Aarch64,
            
            tls_template: None
},
            entry_point: 0,
            report: NativeImageReport {
                soname: Some("libtest.so".into()),
                needed_libraries: Vec::new(),
                image_base: DEFAULT_GUEST_LOAD_BIAS,
                image_size: 4096,
                entry_point: 0,
                mapped_pages: 0,
                relocated_symbols: 0,
            },
            exports: HashMap::new(),
            registered_natives: HashMap::new(),
            jni_state: crate::jni_guest::JniGuestState::default(),
            init_function: None,
            init_array: Vec::new(),
            stack_base: DEFAULT_GUEST_LOAD_BIAS,
            stack_top: DEFAULT_GUEST_LOAD_BIAS + 4096,
            stage: NativeLibraryStage::RelocationsApplied,
            initializers_executed: true,
            jni_onload_executed: false,
            failure_reason: None,
            bionic: None,
        };
        let mut cpu = Arm64Cpu::default();
        let reports = image.run_initializers(&mut cpu, 1000).unwrap();
        assert!(reports.is_empty(), "repeat execution must return empty without error");
        assert_eq!(image.stage, NativeLibraryStage::RelocationsApplied);
    }

    #[test]
    fn accepts_jni_version_1_6_returned_by_modern_android_libraries() {
        assert_eq!(NativeGuestImage::validate_jni_version(0x0001_0006).unwrap(), 0x0001_0006);
    }

    #[test]
    fn jni_onload_idempotency_guard_prevents_repeated_invocation() {
        let mut image = NativeGuestImage {
            memory: GuestMemory::new(DEFAULT_GUEST_LOAD_BIAS, 4096).unwrap(),
            plan: NativeImagePlan {
                load_bias: DEFAULT_GUEST_LOAD_BIAS,
                image_virtual_start: 0,
                image_size: 4096,
                pages: Vec::new(),
                segment_copies: Vec::new(),
                architecture: stride_elf_inspector::ElfArchitecture::Aarch64,
            
            tls_template: None
},
            entry_point: 0,
            report: NativeImageReport {
                soname: Some("libtest.so".into()),
                needed_libraries: Vec::new(),
                image_base: DEFAULT_GUEST_LOAD_BIAS,
                image_size: 4096,
                entry_point: 0,
                mapped_pages: 0,
                relocated_symbols: 0,
            },
            exports: HashMap::new(),
            registered_natives: HashMap::new(),
            jni_state: crate::jni_guest::JniGuestState::default(),
            init_function: None,
            init_array: Vec::new(),
            stack_base: DEFAULT_GUEST_LOAD_BIAS,
            stack_top: DEFAULT_GUEST_LOAD_BIAS + 4096,
            stage: NativeLibraryStage::JniOnLoadExecuted,
            initializers_executed: true,
            jni_onload_executed: true,
            failure_reason: None,
            bionic: None,
        };
        let mut cpu = Arm64Cpu::default();
        let (_, version) = image.run_jni_onload_checked(0x1000, 0, &mut cpu, 1000).unwrap();
        assert_eq!(version, 0x0001_0006);
    }

    #[test]
    fn guest_jni_environment_setup_places_valid_pointers() {
        // The JNI boundary region lives directly above the stack with one RX
        // trampoline page plus RW table pages; setup returns the JavaVM and
        // JNIEnv struct addresses and every table slot is a real thunk.
        let stack_base = DEFAULT_GUEST_LOAD_BIAS + 4096;
        let stack_top = DEFAULT_GUEST_LOAD_BIAS + 8192;
        let region_base = stack_top; // 16-aligned boundary region
        let mut memory = GuestMemory::new(DEFAULT_GUEST_LOAD_BIAS, 0x9000).unwrap();
        memory.map_protection(region_base, 0x1000, MemoryProtection {
            readable: true, writable: false, executable: true,
        }).unwrap();
        memory.map_protection(region_base + 0x1000, 0x2000, MemoryProtection {
            readable: true, writable: true, executable: false,
        }).unwrap();
        memory.map_protection(region_base + 0x3000, 0x1000, MemoryProtection {
            readable: true, writable: false, executable: true,
        }).unwrap();
        let mut jni_state = crate::jni_guest::JniGuestState::default();
        let layout = jni_state.install(&mut memory, region_base).unwrap();
        let mut image = NativeGuestImage {
            memory,
            plan: NativeImagePlan {
                load_bias: DEFAULT_GUEST_LOAD_BIAS,
                image_virtual_start: 0,
                image_size: 8192,
                pages: Vec::new(),
                segment_copies: Vec::new(),
                architecture: stride_elf_inspector::ElfArchitecture::Aarch64,
            
            tls_template: None
},
            entry_point: DEFAULT_GUEST_LOAD_BIAS + 0x1000,
            report: NativeImageReport {
                soname: Some("libtest.so".into()),
                needed_libraries: Vec::new(),
                image_base: DEFAULT_GUEST_LOAD_BIAS,
                image_size: 8192,
                entry_point: DEFAULT_GUEST_LOAD_BIAS + 0x1000,
                mapped_pages: 0,
                relocated_symbols: 0,
            },
            exports: HashMap::new(),
            registered_natives: HashMap::new(),
            jni_state,
            init_function: None,
            init_array: Vec::new(),
            stack_base,
            stack_top,
            stage: NativeLibraryStage::RelocationsApplied,
            initializers_executed: false,
            jni_onload_executed: false,
            failure_reason: None,
            bionic: None,
        };
        let (vm_ptr, env_ptr) = image.setup_guest_jni_environment().unwrap();
        assert_eq!(vm_ptr, layout.vm_struct());
        assert_eq!(env_ptr, layout.env_struct());
        assert!(vm_ptr >= image.stack_top, "the boundary lives above the stack");
        let vm_vtable = image.memory.read_u64(vm_ptr).unwrap();
        assert_eq!(vm_vtable, layout.vm_table());
        let env_vtable = image.memory.read_u64(env_ptr).unwrap();
        assert_eq!(env_vtable, layout.env_table());
        // Every slot is a real trampoline (never null, never arbitrary guest
        // code): the reserved VM slots and both ends of the JNIEnv table all
        // point at SVC thunks — dedicated ones on the first RX page, per-slot
        // ones on the second RX page at +0x3000.
        for (table, entries) in [(vm_vtable, 10u64), (env_vtable, 250u64)] {
            for index in 0..entries {
                let slot = image.memory.read_u64(table + index * 8).unwrap();
                let dedicated = slot >= region_base && slot < region_base + 0x1000;
                let per_slot = slot >= region_base + 0x3000 && slot < region_base + 0x4000;
                assert!(dedicated || per_slot,
                    "slot {index} must be a trampoline, got {slot:#x}");
            }
        }
    }
}


/// Regression coverage for the guest pthread ABI-to-scheduler bridge.
#[cfg(test)]
mod process_pthread_bridge_tests {
    use super::*;

    #[test]
    fn pthread_create_allocates_guest_stack_tls_and_returns_schedulable_id() {
        let bionic = BionicEnvironment::new();
        let mut memory = GuestMemory::new(0x1000, 0x4000).unwrap();
        memory.configure_heap(2 * 1024 * 1024).unwrap();
        let mut threads = HashMap::new();
        let mut next_id = 1;
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 0x1100; // pthread_t*
        cpu.x[1] = 0;      // default attributes
        cpu.x[2] = 0x1200; // executable start routine
        cpu.x[3] = 0xCAFE; // argument
        let create = bionic.abi_call_id("pthread_create").unwrap();

        assert!(dispatch_process_pthread(
            create, &bionic, &mut cpu, &mut memory, &mut threads,
            &mut next_id, &[(0x1000, 0x5000)], 0, &[],
        ).unwrap());
        assert_eq!(cpu.x[0], 0);
        let id = memory.read_u64(0x1100).unwrap();
        assert_eq!(id, 1);
        assert_eq!(next_id, 2);
        let thread = threads.get(&id).unwrap();
        assert_eq!(thread.cpu.pc, 0x1200);
        assert_eq!(thread.cpu.x[0], 0xCAFE);
        assert_eq!(thread.cpu.tpidr_el0, thread.tls_base);
        assert_eq!(thread.state, NativeGuestThreadState::Runnable);
    }

    #[test]
    fn pthread_join_reports_busy_until_cooperative_thread_exits() {
        let bionic = BionicEnvironment::new();
        let mut memory = GuestMemory::new(0x1000, 0x4000).unwrap();
        memory.configure_heap(2 * 1024 * 1024).unwrap();
        let mut threads = HashMap::new();
        threads.insert(7, NativeGuestThread {
            id: 7,
            cpu: Arm64Cpu::default(),
            stack_base: 0,
            stack_top: 0,
            tls_base: 0,
            state: NativeGuestThreadState::Runnable,
        });
        let mut next_id = 8;
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 7;
        cpu.x[1] = 0;
        let join = bionic.abi_call_id("pthread_join").unwrap();

        assert!(dispatch_process_pthread(
            join, &bionic, &mut cpu, &mut memory, &mut threads,
            &mut next_id, &[], 0, &[],
        ).unwrap());
        assert_eq!(cpu.x[0], 16); // EBUSY; no fake blocking success
        assert_eq!(threads.get(&7).unwrap().state, NativeGuestThreadState::Runnable);
    }

    #[test]
    fn pthread_create_gives_each_thread_a_static_tls_block_and_fresh_tp() {
        let bionic = BionicEnvironment::new();
        let mut memory = GuestMemory::new(0x1000, 0x8000).unwrap();
        // Two 1 MiB guest stacks + TLS blocks must both fit.
        memory.configure_heap(8 * 1024 * 1024).unwrap();
        let mut threads = HashMap::new();
        let mut next_id = 1;
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 0x1100;
        cpu.x[1] = 0;
        cpu.x[2] = 0x1200;
        cpu.x[3] = 0;
        let create = bionic.abi_call_id("pthread_create").unwrap();

        // Combined module-TLS template: 32 bytes, counter value 0x11223344 at offset 4.
        let mut template = [0u8; 32];
        template[4..8].copy_from_slice(&0x1122_3344u32.to_le_bytes());

        assert!(dispatch_process_pthread(
            create, &bionic, &mut cpu, &mut memory, &mut threads,
            &mut next_id, &[(0x1000, 0x5000)], 32, &template,
        ).unwrap());
        assert_eq!(cpu.x[0], 0, "pthread_create succeeds");
        let id = memory.read_u64(0x1100).unwrap();
        let (thread_tp, thread_tls_base) = {
            let thread = threads.get(&id).unwrap();
            (thread.cpu.tpidr_el0, thread.tls_base)
        };
        assert_eq!(thread_tp, thread_tls_base + 32, "TP sits above the module-TLS block");
        // The GOT bakes "counter at TP-28"; the thread's own copy must carry the template value.
        assert_eq!(memory.read_u32(thread_tp.wrapping_add((4 - 32) as u64)).unwrap(), 0x1122_3344);
        // Two threads must not share one block: a second create gets a different TP region.
        let mut cpu2 = Arm64Cpu::default();
        cpu2.x[0] = 0x1108;
        cpu2.x[1] = 0;
        cpu2.x[2] = 0x1200;
        cpu2.x[3] = 0;
        assert!(dispatch_process_pthread(
            create, &bionic, &mut cpu2, &mut memory, &mut threads,
            &mut next_id, &[(0x1000, 0x5000)], 32, &template,
        ).unwrap());
        let id2 = memory.read_u64(0x1108).unwrap();
        let (thread2_tp, thread2_tls_base) = {
            let thread2 = threads.get(&id2).unwrap();
            (thread2.cpu.tpidr_el0, thread2.tls_base)
        };
        assert_ne!(thread2_tls_base, thread_tls_base, "each thread owns a distinct TLS block");
        assert_eq!(memory.read_u32(thread2_tp.wrapping_add((4 - 32) as u64)).unwrap(), 0x1122_3344,
            "second thread also gets a fresh template copy");
    }
}
