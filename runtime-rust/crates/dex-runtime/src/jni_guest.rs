//! Guest-side JNI boundary: JavaVM/JNIEnv function tables backed by real
//! guest-callable SVC trampolines.
//!
//! `JNI_OnLoad` receives a `JavaVM*` and immediately dereferences its function
//! table (`vm->GetEnv`). Previously both native execution paths wrote tables
//! full of null slots, so every table dereference faulted at a near-null
//! address (Open Sudoku's libandroidx.graphics.path.so failed reading
//! `[null + 0x28]`). Each table slot now points at an 8-byte guest thunk
//! (`SVC #id; RET`) living in a dedicated RX trampoline region; the native
//! executors dispatch those SVC ids back to this module.
//!
//! Supported entry points implement real behaviour (GetEnv writes the JNIEnv
//! pointer, FindClass hands out stable per-class handles, RegisterNatives
//! parses the guest JNINativeMethod table into the registered-native map).
//! Every table entry WITHOUT dedicated behaviour gets its own 8-byte thunk
//! firing a per-slot SVC id, so a guest call through an unimplemented slot
//! completes with a benign zero result AND is attributed by its standard JNI
//! function name (e.g. `jni:GetMethodID`) in `recent_native_calls`, which the
//! fault report prints — instead of every unimplemented slot being
//! indistinguishable through the one generic zero thunk.

use crate::arm64_guest::{Arm64Cpu, GuestMemory};
use std::collections::HashMap;

/// STRIDE_TRACE_NATIVE: shared with bionic.rs — one env var gates the whole
/// native-side trace (bionic ABI calls + JNI boundary calls).
fn jni_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("STRIDE_TRACE_NATIVE").is_some())
}

/// SVC dispatch IDs reserved for the JNI guest boundary. The Bionic
/// environment allocates its ABI call IDs from a counter that starts at 1 and
/// stays far below this range for every shipped package; `is_jni_svc` is the
/// membership test used before Bionic dispatch.
pub const JNI_SVC_ZERO: u16 = 0x9000;
pub const JNI_SVC_GET_VERSION: u16 = 0x9001;
pub const JNI_SVC_FIND_CLASS: u16 = 0x9002;
pub const JNI_SVC_REGISTER_NATIVES: u16 = 0x9003;
pub const JNI_SVC_GET_ENV: u16 = 0x9004;
pub const JNI_SVC_GET_JAVA_VM: u16 = 0x9005;
pub const JNI_SVC_NEW_STRING_UTF: u16 = 0x9006;
pub const JNI_SVC_GET_STRING_UTF_CHARS: u16 = 0x9007;
pub const JNI_SVC_GET_STRING_UTF_LENGTH: u16 = 0x9008;
pub const JNI_SVC_RELEASE_STRING_UTF_CHARS: u16 = 0x9009;
pub const JNI_SVC_IDENTITY_REF: u16 = 0x900A;
pub const JNI_SVC_IS_SAME_OBJECT: u16 = 0x900B;
pub const JNI_SVC_POP_LOCAL_FRAME: u16 = 0x900C;
pub const JNI_SVC_GET_STATIC_FIELD_ID: u16 = 0x900D;
pub const JNI_SVC_GET_STATIC_OBJECT_FIELD: u16 = 0x900E;
pub const JNI_SVC_SET_STATIC_OBJECT_FIELD: u16 = 0x900F;
pub const JNI_SVC_GET_STATIC_INT_FIELD: u16 = 0x9010;
pub const JNI_SVC_GET_OBJECT_CLASS: u16 = 0x9011;
pub const JNI_SVC_EXCEPTION_CHECK: u16 = 0x9012;

/// Per-slot SVC ids for JNIEnv table entries without dedicated behaviour
/// (0x9100 + slot index, slot < ENV_TABLE_ENTRIES). Each thunk lives on the
/// second RX page of the boundary region and names its slot in diagnostics.
pub const JNI_SVC_ENV_SLOT_BASE: u16 = 0x9100;
const JNI_SVC_ENV_SLOT_LAST: u16 = JNI_SVC_ENV_SLOT_BASE + ENV_TABLE_ENTRIES as u16 - 1;

/// Per-slot SVC ids for JavaVM table entries without dedicated behaviour.
pub const JNI_SVC_VM_SLOT_BASE: u16 = 0x9200;
const JNI_SVC_VM_SLOT_LAST: u16 = JNI_SVC_VM_SLOT_BASE + VM_TABLE_ENTRIES as u16 - 1;

const JNI_SVC_LAST: u16 = JNI_SVC_VM_SLOT_LAST;

pub fn is_jni_svc(call_id: u16) -> bool {
    (JNI_SVC_ZERO..=JNI_SVC_LAST).contains(&call_id)
}

/// JNINativeInterface (JNI 1.6) table indices (Oracle JNI spec, Chapter 4)
/// for the entries with dedicated behaviour. Every other slot points at the
/// generic zero-return thunk.
const ENV_GET_VERSION: u64 = 4;
const ENV_FIND_CLASS: u64 = 6;
const ENV_GET_OBJECT_CLASS: u64 = 31;
const ENV_POP_LOCAL_FRAME: u64 = 20;
const ENV_NEW_GLOBAL_REF: u64 = 21;
const ENV_IS_SAME_OBJECT: u64 = 24;
const ENV_NEW_LOCAL_REF: u64 = 25;
const ENV_GET_STATIC_FIELD_ID: u64 = 144;
const ENV_GET_STATIC_OBJECT_FIELD: u64 = 145;
const ENV_GET_STATIC_INT_FIELD: u64 = 150;
const ENV_SET_STATIC_OBJECT_FIELD: u64 = 154;
const ENV_NEW_STRING_UTF: u64 = 167;
const ENV_GET_STRING_UTF_LENGTH: u64 = 168;
const ENV_GET_STRING_UTF_CHARS: u64 = 169;
const ENV_RELEASE_STRING_UTF_CHARS: u64 = 170;
const ENV_REGISTER_NATIVES: u64 = 215;
const ENV_GET_JAVA_VM: u64 = 219;
const ENV_EXCEPTION_CHECK: u64 = 228;
const ENV_TABLE_ENTRIES: u64 = 250;

/// JNIInvokeInterface table indices.
const VM_DESTROY: u64 = 3;
const VM_ATTACH_CURRENT_THREAD: u64 = 4;
const VM_DETACH_CURRENT_THREAD: u64 = 5;
const VM_GET_ENV: u64 = 6;
const VM_ATTACH_AS_DAEMON: u64 = 7;
const VM_TABLE_ENTRIES: u64 = 10;

/// Bytes of guest scratch reserved for UTF string materialization.
const STRING_SCRATCH_BYTES: usize = 0x1000;
const MAX_STRING_SCRATCH: usize = 0xF00;
const MAX_UTF_STRING: usize = 4096;

const PAGE: u64 = 0x4000;

/// Total guest bytes the executors must reserve for the boundary region:
/// one RX trampoline page plus three RW pages for tables and scratch.
pub const JNI_BOUNDARY_REGION_BYTES: u64 = 0x4000;

/// Layout of the guest JNI boundary region, carved out above the stack:
///   +0x000 .. +0x1000  RX trampolines (one 8-byte thunk per dedicated SVC id)
///   +0x1000 .. +0x1100  JavaVM struct (8 bytes) + function table (10 slots)
///   +0x1100 .. +0x2000  JNIEnv struct (8 bytes) + function table (250 slots)
///   +0x2000 .. +0x3000  string scratch (RW)
///   +0x3000 .. +0x3800  RX per-slot thunks for the 250 JNIEnv slots
///   +0x3800 .. +0x4000  RX per-slot thunks for the 10 JavaVM slots
#[derive(Debug, Clone, Copy)]
pub struct JniGuestLayout {
    pub region_base: u64,
}

impl JniGuestLayout {
    pub fn new(region_base: u64) -> Self {
        Self { region_base }
    }

    pub fn trampoline(&self, svc: u16) -> u64 {
        self.region_base + (svc as u64 - JNI_SVC_ZERO as u64) * 8
    }

    pub fn vm_struct(&self) -> u64 {
        self.region_base + 0x1000
    }

    pub fn vm_table(&self) -> u64 {
        self.region_base + 0x1010
    }

    pub fn env_struct(&self) -> u64 {
        self.region_base + 0x1100
    }

    pub fn env_table(&self) -> u64 {
        self.region_base + 0x1108
    }

    pub fn string_scratch(&self) -> u64 {
        self.region_base + 0x2000
    }

    /// Trampoline for an unimplemented JNIEnv table slot (second RX page).
    pub fn env_slot_trampoline(&self, index: u64) -> u64 {
        self.region_base + 0x3000 + index * 8
    }

    /// Trampoline for an unimplemented JavaVM table slot (after the env slots).
    pub fn vm_slot_trampoline(&self, index: u64) -> u64 {
        self.region_base + 0x3800 + index * 8
    }

    pub fn region_end(&self) -> u64 {
        self.region_base + 0x4000
    }
}

/// Per-executor JNI boundary state: the guest layout, FindClass handle table
/// and the registered natives map. Shared between the interpreter-side
/// resolution (`resolve_registered_native`) and the SVC dispatch below.
#[derive(Debug)]
pub struct JniGuestState {
    pub layout: Option<JniGuestLayout>,
    /// FindClass handle -> class descriptor. Handles are opaque non-zero
    /// guest values; `RegisterNatives` receives them back as `jclass`.
    pub class_handles: HashMap<u64, String>,
    next_class_handle: u64,
    /// Fake jstring handles -> UTF-8 contents.
    pub string_handles: HashMap<u64, String>,
    next_string_handle: u64,
    /// jfieldID handles -> (class descriptor, field name).
    pub field_handles: HashMap<u64, (String, String)>,
    next_field_handle: u64,
    /// Managed static field values mirrored from the interpreter's static-field
    /// store at every native execution entry point (single cooperative thread:
    /// the guest only observes Java state at those quiescent points).
    /// Keyed (class descriptor, field name).
    pub managed_statics: HashMap<(String, String), crate::types::Value>,
    /// Managed heap object id -> class descriptor, for jobjects handed to
    /// native code through the static-field bridge (GetObjectClass).
    pub object_classes: HashMap<u32, String>,
    /// (class descriptor, method name, prototype) -> guest function address.
    pub registered_natives: HashMap<(String, String, String), u64>,
    /// Diagnostics counters surfaced by the executors.
    pub jni_onload_calls: u32,
    pub registered_native_count: usize,
}

impl Default for JniGuestState {
    fn default() -> Self {
        Self {
            layout: None,
            class_handles: HashMap::new(),
            // Handles must be non-zero: guest code null-checks jclass/jstring
            // results before using them.
            next_class_handle: 0x1_0000,
            string_handles: HashMap::new(),
            next_string_handle: 0x2_0000,
            field_handles: HashMap::new(),
            next_field_handle: 0x3_0000,
            managed_statics: HashMap::new(),
            object_classes: HashMap::new(),
            registered_natives: HashMap::new(),
            jni_onload_calls: 0,
            registered_native_count: 0,
        }
    }
}

impl JniGuestState {
    /// Write the trampoline thunks and the JavaVM/JNIEnv function tables into
    /// guest memory. Call before `enable_strict_protections`: the trampoline
    /// page is RX, and installing means writing code bytes into it.
    pub fn install(&mut self, memory: &mut GuestMemory, region_base: u64) -> Result<JniGuestLayout, String> {
        let layout = JniGuestLayout::new(region_base);
        // Trampolines: SVC #id; RET for each dispatch id.
        for svc in JNI_SVC_ZERO..=JNI_SVC_EXCEPTION_CHECK {
            write_svc_thunk(memory, layout.trampoline(svc), svc)?;
        }
        // Per-slot trampolines: every table entry without dedicated behaviour
        // fires its own SVC id so the dispatch records the exact JNI function.
        for index in 0..ENV_TABLE_ENTRIES {
            write_svc_thunk(memory, layout.env_slot_trampoline(index), JNI_SVC_ENV_SLOT_BASE + index as u16)?;
        }
        for index in 0..VM_TABLE_ENTRIES {
            write_svc_thunk(memory, layout.vm_slot_trampoline(index), JNI_SVC_VM_SLOT_BASE + index as u16)?;
        }
        // JavaVM struct -> function table with dedicated + per-slot thunks.
        memory.write_u64(layout.vm_struct(), layout.vm_table())
            .map_err(|e| format!("JNI vm struct write failed: {e:?}"))?;
        for index in 0..VM_TABLE_ENTRIES {
            let address = match index {
                VM_ATTACH_CURRENT_THREAD | VM_GET_ENV => layout.trampoline(JNI_SVC_GET_ENV),
                _ => layout.vm_slot_trampoline(index),
            };
            memory.write_u64(layout.vm_table() + index * 8, address)
                .map_err(|e| format!("JNI vm table write failed: {e:?}"))?;
        }
        // JNIEnv struct -> function table.
        memory.write_u64(layout.env_struct(), layout.env_table())
            .map_err(|e| format!("JNI env struct write failed: {e:?}"))?;
        for index in 0..ENV_TABLE_ENTRIES {
            let address = match index {
                ENV_GET_VERSION => layout.trampoline(JNI_SVC_GET_VERSION),
                ENV_FIND_CLASS => layout.trampoline(JNI_SVC_FIND_CLASS),
                ENV_GET_OBJECT_CLASS => layout.trampoline(JNI_SVC_GET_OBJECT_CLASS),
                ENV_POP_LOCAL_FRAME => layout.trampoline(JNI_SVC_POP_LOCAL_FRAME),
                ENV_NEW_GLOBAL_REF | ENV_NEW_LOCAL_REF => layout.trampoline(JNI_SVC_IDENTITY_REF),
                ENV_IS_SAME_OBJECT => layout.trampoline(JNI_SVC_IS_SAME_OBJECT),
                ENV_GET_STATIC_FIELD_ID => layout.trampoline(JNI_SVC_GET_STATIC_FIELD_ID),
                ENV_GET_STATIC_OBJECT_FIELD => layout.trampoline(JNI_SVC_GET_STATIC_OBJECT_FIELD),
                ENV_GET_STATIC_INT_FIELD => layout.trampoline(JNI_SVC_GET_STATIC_INT_FIELD),
                ENV_SET_STATIC_OBJECT_FIELD => layout.trampoline(JNI_SVC_SET_STATIC_OBJECT_FIELD),
                ENV_NEW_STRING_UTF => layout.trampoline(JNI_SVC_NEW_STRING_UTF),
                ENV_GET_STRING_UTF_LENGTH => layout.trampoline(JNI_SVC_GET_STRING_UTF_LENGTH),
                ENV_GET_STRING_UTF_CHARS => layout.trampoline(JNI_SVC_GET_STRING_UTF_CHARS),
                ENV_RELEASE_STRING_UTF_CHARS => layout.trampoline(JNI_SVC_RELEASE_STRING_UTF_CHARS),
                ENV_REGISTER_NATIVES => layout.trampoline(JNI_SVC_REGISTER_NATIVES),
                ENV_GET_JAVA_VM => layout.trampoline(JNI_SVC_GET_JAVA_VM),
                ENV_EXCEPTION_CHECK => layout.trampoline(JNI_SVC_EXCEPTION_CHECK),
                _ => layout.env_slot_trampoline(index),
            };
            memory.write_u64(layout.env_table() + index * 8, address)
                .map_err(|e| format!("JNI env table write failed: {e:?}"))?;
        }
        // Zero the string scratch once.
        let zero_page = [0u8; STRING_SCRATCH_BYTES];
        memory.write_bytes(layout.string_scratch(), &zero_page)
            .map_err(|e| format!("JNI string scratch init failed: {e:?}"))?;
        self.layout = Some(layout);
        Ok(layout)
    }

    fn layout(&self) -> Result<JniGuestLayout, String> {
        self.layout.ok_or_else(|| "JNI guest boundary has not been installed".to_owned())
    }

    /// Guest-side class-name -> descriptor conversion for FindClass.
    fn find_class_descriptor(name: &str) -> String {
        if name.starts_with('[') {
            // Array classes: "[Ljava.lang.String;" style, dots to slashes.
            name.replace('.', "/")
        } else {
            format!("L{};", name.replace('.', "/"))
        }
    }

    fn allocate_class_handle(&mut self, descriptor: String) -> u64 {
        let handle = self.next_class_handle;
        self.next_class_handle = self.next_class_handle.wrapping_add(1).max(0x1_0000);
        self.class_handles.insert(handle, descriptor);
        handle
    }

    fn allocate_string_handle(&mut self, contents: String) -> u64 {
        let handle = self.next_string_handle;
        self.next_string_handle = self.next_string_handle.wrapping_add(1).max(0x2_0000);
        self.string_handles.insert(handle, contents);
        handle
    }

    /// Register a host-known string with the boundary so DEX-side String
    /// arguments can be handed to native code as jstring handles (the DEX→
    /// native bridge uses this; GetStringUTFChars then serves the contents).
    pub fn adopt_string(&mut self, contents: String) -> u64 {
        self.allocate_string_handle(contents)
    }

    /// Register a class descriptor and get a stable jclass handle for it
    /// (used by the DEX→native bridge for static method calls).
    pub fn adopt_class(&mut self, descriptor: String) -> u64 {
        self.allocate_class_handle(descriptor)
    }

    /// Mirror the interpreter's static-field store into the guest JNI state so
    /// native readers (GetStaticObjectField/GetStaticIntField) observe current
    /// Java values, and object ids stay resolvable to their classes. Values
    /// written earlier by native SetStaticObjectField are preserved for keys
    /// the managed side has not touched.
    pub fn refresh_managed_statics(
        &mut self,
        statics: &HashMap<(String, String), crate::types::Value>,
        heap: &crate::heap::ManagedHeap,
    ) {
        for (key, value) in statics {
            if let crate::types::Value::Object(id) = value {
                if *id != 0 {
                    if let Ok(object) = heap.get(*id) {
                        self.object_classes.insert(*id, object.class_descriptor().to_owned());
                    }
                }
            }
            self.managed_statics.insert(key.clone(), value.clone());
        }
    }

    /// Dispatch one JNI SVC. Registers are AAPCS64: x0 is the first JNI
    /// argument (env/vm/void), x1.. are the remaining JNI parameters.
    /// Every dispatch is recorded into the guest memory's native-call ring so
    /// fault reports name the JNI calls that led into a failing sequence.
    pub fn dispatch(&mut self, svc: u16, cpu: &mut Arm64Cpu, memory: &mut GuestMemory) -> Result<(), String> {
        // Fault attribution: the registration trio names its guest caller (lr)
        // so non-terminating registration loops are locatable in fault reports.
        let entry = if matches!(svc, JNI_SVC_FIND_CLASS | JNI_SVC_REGISTER_NATIVES | JNI_SVC_GET_ENV) {
            format!("{}@lr={:#x}", svc_name(svc), cpu.x[30])
        } else {
            svc_name(svc)
        };
        memory.record_native_call(&entry);
        if jni_trace_enabled() {
            let args_preview: Vec<String> = cpu.x.iter().take(4)
                .map(|v| format!("{:#x}", v)).collect();
            eprintln!("NATIVE jni:{} lr={:#x} args=[{}]", svc_name(svc), cpu.x[30], args_preview.join(","));
        }
        match svc {
            JNI_SVC_ZERO => {
                // Generic benign completion: void completes with x0 zeroed.
                cpu.x[0] = 0;
                Ok(())
            }
            JNI_SVC_GET_VERSION => {
                cpu.x[0] = 0x0001_0006; // JNI_VERSION_1_6
                Ok(())
            }
            JNI_SVC_FIND_CLASS => {
                let name = read_c_string(memory, cpu.x[1])?;
                if name.is_empty() {
                    cpu.x[0] = 0;
                    memory.record_native_call("jni:FindClass→0(empty name)");
                    return Ok(());
                }
                let descriptor = Self::find_class_descriptor(&name);
                let handle = self.allocate_class_handle(descriptor);
                cpu.x[0] = handle;
                memory.record_native_call(&format!("jni:FindClass({name})→{handle:#x}"));
                Ok(())
            }
            JNI_SVC_GET_ENV => {
                // JavaVM::GetEnv(vm, void** env, jint version) and
                // AttachCurrentThread(vm, JNIEnv** env, void* args).
                // Write the JNIEnv struct address through x1 and return JNI_OK.
                let layout = self.layout()?;
                let env_slot = cpu.x[1];
                if env_slot == 0 {
                    cpu.x[0] = u64::from(!0u32); // JNI_ERR
                    return Ok(());
                }
                memory.write_u64(env_slot, layout.env_struct())
                    .map_err(|e| format!("GetEnv env write failed: {e:?}"))?;
                cpu.x[0] = 0; // JNI_OK
                Ok(())
            }
            JNI_SVC_GET_JAVA_VM => {
                // JNIEnv::GetJavaVM(env, JavaVM** vm).
                let layout = self.layout()?;
                let vm_slot = cpu.x[1];
                if vm_slot == 0 {
                    cpu.x[0] = u64::from(!0u32);
                    return Ok(());
                }
                memory.write_u64(vm_slot, layout.vm_struct())
                    .map_err(|e| format!("GetJavaVM vm write failed: {e:?}"))?;
                cpu.x[0] = 0;
                Ok(())
            }
            JNI_SVC_REGISTER_NATIVES => {
                // RegisterNatives(env, jclass clazz, JNINativeMethod* methods, jint n).
                let class_handle = cpu.x[1];
                let methods = cpu.x[2];
                let count = cpu.x[3] as usize;
                let Some(descriptor) = self.class_handles.get(&class_handle).cloned() else {
                    // Unknown class handle: report failure without crashing the guest.
                    cpu.x[0] = u64::from(!0u32);
                    memory.record_native_call(&format!("jni:RegisterNatives(class={class_handle:#x}, n={count})→-1 unknown class"));
                    return Ok(());
                };
                if count > 4096 || (count > 0 && methods == 0) {
                    cpu.x[0] = u64::from(!0u32);
                    memory.record_native_call(&format!("jni:RegisterNatives({descriptor}, n={count})→-1 bad table"));
                    return Ok(());
                }
                for index in 0..count {
                    let record = methods.checked_add((index as u64) * 24)
                        .ok_or("RegisterNatives record overflow")?;
                    let name_ptr = memory.read_u64(record).map_err(|e| format!("RegisterNatives name read failed: {e:?}"))?;
                    let signature_ptr = memory.read_u64(record + 8).map_err(|e| format!("RegisterNatives signature read failed: {e:?}"))?;
                    let function = memory.read_u64(record + 16).map_err(|e| format!("RegisterNatives function read failed: {e:?}"))?;
                    if name_ptr == 0 || signature_ptr == 0 || function == 0 {
                        cpu.x[0] = u64::from(!0u32);
                        return Ok(());
                    }
                    let name = read_c_string(memory, name_ptr)?;
                    let signature = read_c_string(memory, signature_ptr)?;
                    if name.is_empty() || signature.is_empty() {
                        cpu.x[0] = u64::from(!0u32);
                        return Ok(());
                    }
                    self.registered_natives.insert((descriptor.clone(), name, signature), function);
                }
                self.registered_native_count = self.registered_natives.len();
                cpu.x[0] = 0; // success
                memory.record_native_call(&format!("jni:RegisterNatives({descriptor}, n={count})→0"));
                Ok(())
            }
            JNI_SVC_NEW_STRING_UTF => {
                // NewStringUTF(env, const char* bytes).
                let contents = read_c_string(memory, cpu.x[1])?;
                let handle = self.allocate_string_handle(contents);
                cpu.x[0] = handle;
                Ok(())
            }
            JNI_SVC_GET_STRING_UTF_LENGTH => {
                let contents = self.string_handles.get(&cpu.x[1]).cloned().unwrap_or_default();
                cpu.x[0] = contents.len() as u64;
                Ok(())
            }
            JNI_SVC_GET_STRING_UTF_CHARS => {
                // GetStringUTFChars(env, jstring, jboolean* isCopy): copy the
                // handle's bytes into the RW scratch region and return a
                // pointer; the pointer is only valid until the next call.
                let layout = self.layout()?;
                let contents = self.string_handles.get(&cpu.x[1]).cloned().unwrap_or_default();
                let bytes = contents.as_bytes();
                if bytes.len() + 1 > MAX_STRING_SCRATCH {
                    cpu.x[0] = 0;
                    return Ok(());
                }
                let scratch = layout.string_scratch();
                let mut buffer = bytes.to_vec();
                buffer.push(0);
                memory.write_bytes(scratch, &buffer)
                    .map_err(|e| format!("GetStringUTFChars scratch write failed: {e:?}"))?;
                if cpu.x[2] != 0 {
                    // isCopy = JNI_TRUE
                    memory.write_u8(cpu.x[2], 1).map_err(|e| format!("GetStringUTFChars isCopy write failed: {e:?}"))?;
                }
                cpu.x[0] = scratch;
                Ok(())
            }
            JNI_SVC_RELEASE_STRING_UTF_CHARS => {
                // No-op: the scratch buffer is per-environment and rewritten on
                // the next GetStringUTFChars call.
                cpu.x[0] = 0;
                Ok(())
            }
            JNI_SVC_IDENTITY_REF => {
                // NewGlobalRef / NewLocalRef: pass the reference through.
                Ok(())
            }
            JNI_SVC_IS_SAME_OBJECT => {
                cpu.x[0] = u64::from(cpu.x[1] == cpu.x[2]);
                Ok(())
            }
            JNI_SVC_GET_STATIC_FIELD_ID => {
                // GetStaticFieldID(env, jclass, const char* name, const char* sig).
                let name = read_c_string(memory, cpu.x[2])?;
                let Some(descriptor) = self.class_handles.get(&cpu.x[1]).cloned() else {
                    cpu.x[0] = 0;
                    return Ok(());
                };
                if name.is_empty() {
                    cpu.x[0] = 0;
                    return Ok(());
                }
                let handle = self.next_field_handle;
                self.next_field_handle = self.next_field_handle.wrapping_add(1).max(0x3_0000);
                self.field_handles.insert(handle, (descriptor, name));
                cpu.x[0] = handle;
                Ok(())
            }
            JNI_SVC_GET_STATIC_OBJECT_FIELD => {
                // GetStaticObjectField(env, jclass, jfieldID): hand back the
                // managed heap object id as the opaque jobject (this is the
                // same id form the registered-native marshalling uses), or 0.
                let Some((class, field)) = self.field_handles.get(&cpu.x[2]).cloned() else {
                    cpu.x[0] = 0;
                    return Ok(());
                };
                cpu.x[0] = match self.managed_statics.get(&(class, field)) {
                    Some(crate::types::Value::Object(id)) if *id != 0 => u64::from(*id),
                    _ => 0,
                };
                Ok(())
            }
            JNI_SVC_SET_STATIC_OBJECT_FIELD => {
                // SetStaticObjectField(env, jclass, jfieldID, jobject): store
                // into the mirrored static store (objects are heap ids).
                if let Some((class, field)) = self.field_handles.get(&cpu.x[2]).cloned() {
                    self.managed_statics.insert((class, field), crate::types::Value::Object(cpu.x[3] as u32));
                }
                Ok(())
            }
            JNI_SVC_GET_STATIC_INT_FIELD => {
                let Some((class, field)) = self.field_handles.get(&cpu.x[2]).cloned() else {
                    cpu.x[0] = 0;
                    return Ok(());
                };
                cpu.x[0] = match self.managed_statics.get(&(class, field)) {
                    Some(crate::types::Value::Int(value)) => u64::from(*value as u32),
                    Some(crate::types::Value::Long(value)) => (*value) as u64,
                    _ => 0,
                };
                Ok(())
            }
            JNI_SVC_GET_OBJECT_CLASS => {
                // GetObjectClass(env, jobject): the jobject is a managed heap id
                // mirrored from the static-field snapshot; recover its class.
                let object = cpu.x[1] as u32;
                if object == 0 {
                    cpu.x[0] = 0;
                    return Ok(());
                }
                let Some(descriptor) = self.object_classes.get(&object).cloned() else {
                    cpu.x[0] = 0;
                    return Ok(());
                };
                let handle = self
                    .class_handles
                    .iter()
                    .find(|(_, class)| **class == descriptor)
                    .map(|(handle, _)| *handle)
                    .unwrap_or_else(|| self.allocate_class_handle(descriptor));
                cpu.x[0] = handle;
                Ok(())
            }
            JNI_SVC_EXCEPTION_CHECK => {
                // This boundary never raises pending exceptions; report none.
                cpu.x[0] = 0;
                Ok(())
            }
            JNI_SVC_POP_LOCAL_FRAME => {
                // PopLocalFrame(env, jobject result) returns the result.
                Ok(())
            }
            JNI_SVC_ENV_SLOT_BASE..=JNI_SVC_ENV_SLOT_LAST => {
                // Unimplemented JNIEnv slot: benign zero completion. The slot's
                // standard JNI name was recorded above by `svc_name`.
                cpu.x[0] = 0;
                Ok(())
            }
            JNI_SVC_VM_SLOT_BASE..=JNI_SVC_VM_SLOT_LAST => {
                // Unimplemented JavaVM slot: benign zero completion.
                cpu.x[0] = 0;
                Ok(())
            }
            other => Err(format!("unknown JNI SVC id {other:#06x}")),
        }
    }
}

fn read_c_string(memory: &GuestMemory, address: u64) -> Result<String, String> {
    if address == 0 {
        return Ok(String::new());
    }
    let mut bytes = Vec::new();
    let mut current = address;
    while bytes.len() < MAX_UTF_STRING {
        let byte = memory.read_u8(current).map_err(|e| format!("c-string read at {current:#x} failed: {e:?}"))?;
        if byte == 0 {
            break;
        }
        bytes.push(byte);
        current += 1;
    }
    String::from_utf8(bytes).map_err(|_| "JNI string is not valid UTF-8".to_owned())
}

/// Write one 8-byte guest thunk (`SVC #svc; RET`) at `address`.
fn write_svc_thunk(memory: &mut GuestMemory, address: u64, svc: u16) -> Result<(), String> {
    let insn: u32 = 0xD400_0001 | ((svc as u32) << 5);
    let mut bytes = [0u8; 8];
    bytes[..4].copy_from_slice(&insn.to_le_bytes());
    bytes[4..].copy_from_slice(&0xD65F_03C0u32.to_le_bytes());
    memory.write_bytes(address, &bytes)
        .map_err(|e| format!("JNI trampoline write failed: {e:?}"))
}

/// Human-readable name for a JNI SVC id as recorded into the native-call ring.
fn svc_name(svc: u16) -> String {
    match svc {
        JNI_SVC_ZERO => "jni:zero_thunk".to_owned(),
        JNI_SVC_GET_VERSION => "jni:GetVersion".to_owned(),
        JNI_SVC_FIND_CLASS => "jni:FindClass".to_owned(),
        JNI_SVC_REGISTER_NATIVES => "jni:RegisterNatives".to_owned(),
        JNI_SVC_GET_ENV => "jni:GetEnv_or_AttachCurrentThread".to_owned(),
        JNI_SVC_GET_JAVA_VM => "jni:GetJavaVM".to_owned(),
        JNI_SVC_NEW_STRING_UTF => "jni:NewStringUTF".to_owned(),
        JNI_SVC_GET_STRING_UTF_CHARS => "jni:GetStringUTFChars".to_owned(),
        JNI_SVC_GET_STRING_UTF_LENGTH => "jni:GetStringUTFLength".to_owned(),
        JNI_SVC_RELEASE_STRING_UTF_CHARS => "jni:ReleaseStringUTFChars".to_owned(),
        JNI_SVC_IDENTITY_REF => "jni:NewGlobalRef_or_NewLocalRef".to_owned(),
        JNI_SVC_IS_SAME_OBJECT => "jni:IsSameObject".to_owned(),
        JNI_SVC_POP_LOCAL_FRAME => "jni:PopLocalFrame".to_owned(),
        JNI_SVC_GET_STATIC_FIELD_ID => "jni:GetStaticFieldID".to_owned(),
        JNI_SVC_GET_STATIC_OBJECT_FIELD => "jni:GetStaticObjectField".to_owned(),
        JNI_SVC_SET_STATIC_OBJECT_FIELD => "jni:SetStaticObjectField".to_owned(),
        JNI_SVC_GET_STATIC_INT_FIELD => "jni:GetStaticIntField".to_owned(),
        JNI_SVC_GET_OBJECT_CLASS => "jni:GetObjectClass".to_owned(),
        JNI_SVC_EXCEPTION_CHECK => "jni:ExceptionCheck".to_owned(),
        JNI_SVC_ENV_SLOT_BASE..=JNI_SVC_ENV_SLOT_LAST => {
            format!("jni:{}", env_slot_name(u64::from(svc - JNI_SVC_ENV_SLOT_BASE)))
        }
        JNI_SVC_VM_SLOT_BASE..=JNI_SVC_VM_SLOT_LAST => {
            format!("jni_vm:{}", vm_slot_name(u64::from(svc - JNI_SVC_VM_SLOT_BASE)))
        }
        other => format!("jni:unknown({other:#06x})"),
    }
}

/// Standard JNINativeInterface (JNI 1.6) function names by table index, for
/// fault attribution of unimplemented slots. Indices follow the Oracle JNI
/// spec table (the implemented ENV_* constants sit at these same indices).
pub fn env_slot_name(index: u64) -> String {
    const TYPES: [&str; 9] = ["Object", "Boolean", "Byte", "Char", "Short", "Int", "Long", "Float", "Double"];
    const PRIMS: [&str; 8] = ["Boolean", "Byte", "Char", "Short", "Int", "Long", "Float", "Double"];
    let call_family = |base: u64, prefix: &str| -> String {
        let offset = index - base;
        let kind = (offset / 3) as usize;
        let form = ["", "V", "A"][(offset % 3) as usize];
        let ty = if kind == 9 { "Void" } else { TYPES[kind] };
        format!("{prefix}{ty}Method{form}")
    };
    match index {
        0..=3 => format!("reserved{index}"),
        4 => "GetVersion".into(),
        5 => "DefineClass".into(),
        6 => "FindClass".into(),
        7 => "FromReflectedMethod".into(),
        8 => "FromReflectedField".into(),
        9 => "ToReflectedMethod".into(),
        10 => "GetSuperclass".into(),
        11 => "IsAssignableFrom".into(),
        12 => "ToReflectedField".into(),
        13 => "Throw".into(),
        14 => "ThrowNew".into(),
        15 => "ExceptionOccurred".into(),
        16 => "ExceptionDescribe".into(),
        17 => "ExceptionClear".into(),
        18 => "FatalError".into(),
        19 => "PushLocalFrame".into(),
        20 => "PopLocalFrame".into(),
        21 => "NewGlobalRef".into(),
        22 => "DeleteGlobalRef".into(),
        23 => "DeleteLocalRef".into(),
        24 => "IsSameObject".into(),
        25 => "NewLocalRef".into(),
        26 => "EnsureLocalCapacity".into(),
        27 => "AllocObject".into(),
        28 => "NewObject".into(),
        29 => "NewObjectV".into(),
        30 => "NewObjectA".into(),
        31 => "GetObjectClass".into(),
        32 => "IsInstanceOf".into(),
        33 => "GetMethodID".into(),
        34..=63 => call_family(34, "Call"),
        64..=93 => call_family(64, "CallNonvirtual"),
        94 => "GetFieldID".into(),
        95..=103 => format!("Get{}Field", TYPES[(index - 95) as usize]),
        104..=112 => format!("Set{}Field", TYPES[(index - 104) as usize]),
        113 => "GetStaticMethodID".into(),
        114..=143 => call_family(114, "CallStatic"),
        144 => "GetStaticFieldID".into(),
        145..=153 => format!("GetStatic{}Field", TYPES[(index - 145) as usize]),
        154..=162 => format!("SetStatic{}Field", TYPES[(index - 154) as usize]),
        163 => "NewString".into(),
        164 => "GetStringLength".into(),
        165 => "GetStringChars".into(),
        166 => "ReleaseStringChars".into(),
        167 => "NewStringUTF".into(),
        168 => "GetStringUTFLength".into(),
        169 => "GetStringUTFChars".into(),
        170 => "ReleaseStringUTFChars".into(),
        171 => "GetArrayLength".into(),
        172 => "NewObjectArray".into(),
        173 => "GetObjectArrayElement".into(),
        174 => "SetObjectArrayElement".into(),
        175..=182 => format!("New{}Array", PRIMS[(index - 175) as usize]),
        183..=190 => format!("Get{}ArrayElements", PRIMS[(index - 183) as usize]),
        191..=198 => format!("Release{}ArrayElements", PRIMS[(index - 191) as usize]),
        199..=206 => format!("Get{}ArrayRegion", PRIMS[(index - 199) as usize]),
        207..=214 => format!("Set{}ArrayRegion", PRIMS[(index - 207) as usize]),
        215 => "RegisterNatives".into(),
        216 => "UnregisterNatives".into(),
        217 => "MonitorEnter".into(),
        218 => "MonitorExit".into(),
        219 => "GetJavaVM".into(),
        220 => "GetStringRegion".into(),
        221 => "GetStringUTFRegion".into(),
        222 => "GetPrimitiveArrayCritical".into(),
        223 => "ReleasePrimitiveArrayCritical".into(),
        224 => "GetStringCritical".into(),
        225 => "ReleaseStringCritical".into(),
        226 => "NewWeakGlobalRef".into(),
        227 => "DeleteWeakGlobalRef".into(),
        228 => "ExceptionCheck".into(),
        229 => "NewDirectByteBuffer".into(),
        230 => "GetDirectBufferAddress".into(),
        231 => "GetDirectBufferCapacity".into(),
        232 => "GetObjectRefType".into(),
        _ => format!("env_slot_{index}"),
    }
}

/// Standard JNIInvokeInterface function names by table index.
pub fn vm_slot_name(index: u64) -> String {
    match index {
        3 => "DestroyJavaVM".into(),
        4 => "AttachCurrentThread".into(),
        5 => "DetachCurrentThread".into(),
        6 => "GetEnv".into(),
        7 => "AttachCurrentThreadAsDaemon".into(),
        other => format!("vm_slot_{other}"),
    }
}

/// Map the 4-page JNI boundary region with the correct permissions:
/// RX thunk pages at +0x0000 (dedicated SVC thunks) and +0x3000 (per-slot
/// thunks), RW data pages (tables + string scratch) between them.
pub fn map_boundary_pages(memory: &mut GuestMemory, base: u64) -> Result<(), String> {
    use crate::arm64_guest::MemoryProtection;
    let rx = MemoryProtection { readable: true, writable: false, executable: true };
    let rw = MemoryProtection { readable: true, writable: true, executable: false };
    memory.map_protection(base, 0x1000, rx)
        .map_err(|e| format!("JNI boundary RX map failed: {e:?}"))?;
    memory.map_protection(base + 0x1000, 0x2000, rw)
        .map_err(|e| format!("JNI boundary RW map failed: {e:?}"))?;
    memory.map_protection(base + 0x3000, 0x1000, rx)
        .map_err(|e| format!("JNI boundary slot-thunk map failed: {e:?}"))?;
    Ok(())
}

/// Page count the executors must map for the boundary region (RX trampoline
/// page plus RW data pages), starting at the region base.
pub const JNI_BOUNDARY_PAGES: u64 = 1 + (0x3000 / PAGE);

#[cfg(test)]
mod tests {
    use super::*;

    fn memory_with_region() -> (GuestMemory, u64) {
        // 4-page boundary region (RX thunk pages + RW data pages), base 0x7000_0000_1000.
        let base = 0x7000_0000_1000u64;
        let mut memory = GuestMemory::new(base, 0x4000).expect("guest memory");
        map_boundary_pages(&mut memory, base).expect("boundary map");
        (memory, base)
    }

    #[test]
    fn install_populates_every_table_slot_with_trampolines() {
        let (mut memory, base) = memory_with_region();
        let mut state = JniGuestState::default();
        let layout = state.install(&mut memory, base).expect("install");
        memory.enable_strict_protections();
        // vm struct points at its table; every vm table slot is a trampoline
        // (dedicated SVC thunk page or per-slot thunk page).
        assert_eq!(memory.read_u64(layout.vm_struct()).unwrap(), layout.vm_table());
        for index in 0..VM_TABLE_ENTRIES {
            let slot = memory.read_u64(layout.vm_table() + index * 8).unwrap();
            let dedicated = slot >= layout.region_base && slot < layout.region_base + 0x1000;
            let per_slot = slot >= layout.region_base + 0x3000 && slot < layout.region_base + 0x4000;
            assert!(dedicated || per_slot,
                "vm slot {index} is not a trampoline: {slot:#x}");
        }
        for index in 0..ENV_TABLE_ENTRIES {
            let slot = memory.read_u64(layout.env_table() + index * 8).unwrap();
            let dedicated = slot >= layout.region_base && slot < layout.region_base + 0x1000;
            let per_slot = slot >= layout.region_base + 0x3000 && slot < layout.region_base + 0x4000;
            assert!(dedicated || per_slot,
                "env slot {index} is not a trampoline: {slot:#x}");
        }
        // The thunk at the GetEnv slot really is SVC #0x9004; RET.
        let get_env_thunk = memory.read_u64(layout.vm_table() + VM_GET_ENV * 8).unwrap();
        let insn = memory.read_u32(get_env_thunk).unwrap();
        assert_eq!(insn, 0xD400_0001 | ((JNI_SVC_GET_ENV as u32) << 5));
        let ret = memory.read_u32(get_env_thunk + 4).unwrap();
        assert_eq!(ret, 0xD65F_03C0);
    }

    #[test]
    fn get_env_writes_env_struct_and_returns_ok() {
        let (mut memory, base) = memory_with_region();
        let mut state = JniGuestState::default();
        let layout = state.install(&mut memory, base).expect("install");
        let env_slot = layout.string_scratch();
        let mut cpu = Arm64Cpu::default();
        cpu.x[1] = env_slot;
        cpu.x[2] = 0x0001_0006;
        state.dispatch(JNI_SVC_GET_ENV, &mut cpu, &mut memory).expect("dispatch");
        assert_eq!(cpu.x[0], 0);
        assert_eq!(memory.read_u64(env_slot).unwrap(), layout.env_struct());
    }

    #[test]
    fn find_class_then_register_natives_parses_guest_method_table() {
        let (mut memory, base) = memory_with_region();
        let mut state = JniGuestState::default();
        let layout = state.install(&mut memory, base).expect("install");
        // FindClass("androidx/core/graphics/PathSegment").
        let class_name_addr = layout.string_scratch();
        memory.write_bytes(class_name_addr, b"androidx/core/graphics/PathSegment\0").unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[1] = class_name_addr;
        state.dispatch(JNI_SVC_FIND_CLASS, &mut cpu, &mut memory).expect("find class");
        let class_handle = cpu.x[0];
        assert_ne!(class_handle, 0);
        // Build a JNINativeMethod record { name*, signature*, fnPtr }:
        // strings live in scratch; the record stores pointers to them.
        let record = class_name_addr + 0x100;
        let name_addr = class_name_addr + 0x120;
        let signature_addr = class_name_addr + 0x140;
        memory.write_bytes(name_addr, b"nParsePath\0").unwrap();
        memory.write_bytes(signature_addr, b"(Ljava/lang/String;)J\0").unwrap();
        memory.write_u64(record, name_addr).unwrap();
        memory.write_u64(record + 8, signature_addr).unwrap();
        memory.write_u64(record + 16, 0x7000_0000_0200).unwrap();
        cpu.x[1] = class_handle;
        cpu.x[2] = record;
        cpu.x[3] = 1;
        state.dispatch(JNI_SVC_REGISTER_NATIVES, &mut cpu, &mut memory).expect("register natives");
        assert_eq!(cpu.x[0], 0);
        assert_eq!(
            state.registered_natives.get(&(
                "Landroidx/core/graphics/PathSegment;".to_owned(),
                "nParsePath".to_owned(),
                "(Ljava/lang/String;)J".to_owned(),
            )),
            Some(&0x7000_0000_0200),
        );
    }

    #[test]
    fn new_string_utf_round_trips_through_get_string_utf_chars() {
        let (mut memory, base) = memory_with_region();
        let mut state = JniGuestState::default();
        let layout = state.install(&mut memory, base).expect("install");
        let source = layout.string_scratch();
        memory.write_bytes(source, b"hello path\0").unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[1] = source;
        state.dispatch(JNI_SVC_NEW_STRING_UTF, &mut cpu, &mut memory).expect("new string");
        let string_handle = cpu.x[0];
        assert_ne!(string_handle, 0);
        cpu.x[1] = string_handle;
        cpu.x[2] = 0;
        state.dispatch(JNI_SVC_GET_STRING_UTF_CHARS, &mut cpu, &mut memory).expect("get chars");
        let chars_ptr = cpu.x[0];
        assert_eq!(read_c_string(&memory, chars_ptr).unwrap(), "hello path");
    }

    #[test]
    fn zero_svc_returns_zero_without_touching_memory() {
        let (mut memory, base) = memory_with_region();
        let mut state = JniGuestState::default();
        state.install(&mut memory, base).expect("install");
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 42;
        state.dispatch(JNI_SVC_ZERO, &mut cpu, &mut memory).expect("zero dispatch");
        assert_eq!(cpu.x[0], 0);
    }

    #[test]
    fn per_slot_thunks_attribute_unimplemented_slots() {
        let (mut memory, base) = memory_with_region();
        let mut state = JniGuestState::default();
        let layout = state.install(&mut memory, base).expect("install");
        // Slot 33 = GetMethodID (unimplemented): its table entry points at the
        // per-slot thunk firing SVC #0x9100 + 33, not the shared zero thunk.
        let thunk = memory.read_u64(layout.env_table() + 33 * 8).unwrap();
        assert_eq!(thunk, layout.env_slot_trampoline(33));
        assert_eq!(
            memory.read_u32(thunk).unwrap(),
            0xD400_0001 | ((JNI_SVC_ENV_SLOT_BASE as u32 + 33) << 5)
        );
        // Dispatching that SVC completes with zero and records the JNI name.
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 42;
        state.dispatch(JNI_SVC_ENV_SLOT_BASE + 33, &mut cpu, &mut memory).expect("dispatch");
        assert_eq!(cpu.x[0], 0);
        assert_eq!(memory.recent_native_calls(), vec!["jni:GetMethodID".to_owned()]);
        // A JavaVM slot is attributed too.
        state.dispatch(JNI_SVC_VM_SLOT_BASE + 3, &mut cpu, &mut memory).expect("vm dispatch");
        assert_eq!(cpu.x[0], 0);
        assert_eq!(memory.recent_native_calls().last().unwrap(), "jni_vm:DestroyJavaVM");
    }

    #[test]
    fn env_slot_names_follow_the_standard_jni_table() {
        // Indices cross-checked against the implemented ENV_* constants and
        // the Oracle JNI 1.6 function-table order.
        assert_eq!(env_slot_name(4), "GetVersion");
        assert_eq!(env_slot_name(6), "FindClass");
        assert_eq!(env_slot_name(20), "PopLocalFrame");
        assert_eq!(env_slot_name(31), "GetObjectClass");
        assert_eq!(env_slot_name(33), "GetMethodID");
        assert_eq!(env_slot_name(37), "CallBooleanMethod");
        assert_eq!(env_slot_name(61), "CallVoidMethod");
        assert_eq!(env_slot_name(64), "CallNonvirtualObjectMethod");
        assert_eq!(env_slot_name(94), "GetFieldID");
        assert_eq!(env_slot_name(113), "GetStaticMethodID");
        assert_eq!(env_slot_name(144), "GetStaticFieldID");
        assert_eq!(env_slot_name(150), "GetStaticIntField");
        assert_eq!(env_slot_name(167), "NewStringUTF");
        assert_eq!(env_slot_name(215), "RegisterNatives");
        assert_eq!(env_slot_name(219), "GetJavaVM");
        assert_eq!(env_slot_name(228), "ExceptionCheck");
    }

    #[test]
    fn static_field_bridge_roundtrips_managed_values() {
        // The Firebase/libil2cpp path: FindClass(UnityPlayer) ->
        // GetStaticFieldID("currentActivity") -> GetStaticObjectField.
        let (mut memory, base) = memory_with_region();
        let mut state = JniGuestState::default();
        let layout = state.install(&mut memory, base).expect("install");
        let name_addr = layout.string_scratch();
        memory.write_bytes(name_addr, b"currentActivity\0").unwrap();

        // FindClass("com/unity3d/player/UnityPlayer").
        let class_addr = layout.string_scratch() + 0x40;
        memory.write_bytes(class_addr, b"com/unity3d/player/UnityPlayer\0").unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[1] = class_addr;
        state.dispatch(JNI_SVC_FIND_CLASS, &mut cpu, &mut memory).expect("FindClass");
        let class_handle = cpu.x[0];
        assert!(class_handle != 0);

        // GetStaticFieldID(env, clazz, "currentActivity", "Landroid/app/Activity;").
        let signature_addr = class_addr + 0x40;
        memory.write_bytes(signature_addr, b"Landroid/app/Activity;\0").unwrap();
        cpu.x[1] = class_handle;
        cpu.x[2] = name_addr;
        cpu.x[3] = signature_addr;
        state.dispatch(JNI_SVC_GET_STATIC_FIELD_ID, &mut cpu, &mut memory).expect("GetStaticFieldID");
        let field_id = cpu.x[0];
        assert!(field_id != 0);

        // Before any Java assignment the field reads as null (0).
        cpu.x[1] = class_handle;
        cpu.x[2] = field_id;
        state.dispatch(JNI_SVC_GET_STATIC_OBJECT_FIELD, &mut cpu, &mut memory).expect("get null");
        assert_eq!(cpu.x[0], 0);

        // Mirror the interpreter static store (heap object id 77) and read it back.
        let mut statics = std::collections::HashMap::new();
        statics.insert(
            ("Lcom/unity3d/player/UnityPlayer;".to_owned(), "currentActivity".to_owned()),
            crate::types::Value::Object(77),
        );
        state.refresh_managed_statics(&statics, &crate::heap::ManagedHeap::default());
        cpu.x[1] = class_handle;
        cpu.x[2] = field_id;
        state.dispatch(JNI_SVC_GET_STATIC_OBJECT_FIELD, &mut cpu, &mut memory).expect("get value");
        assert_eq!(cpu.x[0], 77);

        // Native writes flow back into the mirrored store.
        cpu.x[1] = class_handle;
        cpu.x[2] = field_id;
        cpu.x[3] = 99;
        state.dispatch(JNI_SVC_SET_STATIC_OBJECT_FIELD, &mut cpu, &mut memory).expect("set");
        cpu.x[1] = class_handle;
        cpu.x[2] = field_id;
        state.dispatch(JNI_SVC_GET_STATIC_OBJECT_FIELD, &mut cpu, &mut memory).expect("get after set");
        assert_eq!(cpu.x[0], 99);
    }
}
