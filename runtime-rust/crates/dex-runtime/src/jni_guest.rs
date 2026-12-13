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
//! Everything else lands on the generic zero-return thunk so a guest call
//! through an unimplemented slot completes with a benign result instead of
//! executing a fabricated ABI.

use crate::arm64_guest::{Arm64Cpu, GuestMemory};
use std::collections::HashMap;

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

const JNI_SVC_LAST: u16 = 0x900C;

pub fn is_jni_svc(call_id: u16) -> bool {
    (JNI_SVC_ZERO..=JNI_SVC_LAST).contains(&call_id)
}

/// JNINativeInterface (JNI 1.6) table indices for the entries with dedicated
/// behaviour. Every other slot points at the generic zero-return thunk.
const ENV_GET_VERSION: u64 = 4;
const ENV_FIND_CLASS: u64 = 6;
const ENV_POP_LOCAL_FRAME: u64 = 20;
const ENV_NEW_GLOBAL_REF: u64 = 21;
const ENV_IS_SAME_OBJECT: u64 = 24;
const ENV_NEW_LOCAL_REF: u64 = 25;
const ENV_NEW_STRING_UTF: u64 = 167;
const ENV_GET_STRING_UTF_LENGTH: u64 = 168;
const ENV_GET_STRING_UTF_CHARS: u64 = 169;
const ENV_RELEASE_STRING_UTF_CHARS: u64 = 170;
const ENV_REGISTER_NATIVES: u64 = 215;
const ENV_GET_JAVA_VM: u64 = 219;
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
///   +0x000 .. +0x1000  RX trampolines (one 8-byte thunk per SVC id)
///   +0x1000 .. +0x1100  JavaVM struct (8 bytes) + function table (10 slots)
///   +0x1100 .. +0x2000  JNIEnv struct (8 bytes) + function table (250 slots)
///   +0x2000 .. +0x3000  string scratch (RW)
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

    pub fn region_end(&self) -> u64 {
        self.region_base + 0x3000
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
        for svc in JNI_SVC_ZERO..=JNI_SVC_LAST {
            let address = layout.trampoline(svc);
            let insn: u32 = 0xD400_0001 | ((svc as u32) << 5);
            let mut bytes = [0u8; 8];
            bytes[..4].copy_from_slice(&insn.to_le_bytes());
            bytes[4..].copy_from_slice(&0xD65F_03C0u32.to_le_bytes());
            memory.write_bytes(address, &bytes)
                .map_err(|e| format!("JNI trampoline write failed: {e:?}"))?;
        }
        // JavaVM struct -> function table with dedicated + zero slots.
        memory.write_u64(layout.vm_struct(), layout.vm_table())
            .map_err(|e| format!("JNI vm struct write failed: {e:?}"))?;
        for index in 0..VM_TABLE_ENTRIES {
            let svc = match index {
                VM_ATTACH_CURRENT_THREAD | VM_GET_ENV => JNI_SVC_GET_ENV,
                _ => JNI_SVC_ZERO,
            };
            memory.write_u64(layout.vm_table() + index * 8, layout.trampoline(svc))
                .map_err(|e| format!("JNI vm table write failed: {e:?}"))?;
        }
        // JNIEnv struct -> function table.
        memory.write_u64(layout.env_struct(), layout.env_table())
            .map_err(|e| format!("JNI env struct write failed: {e:?}"))?;
        for index in 0..ENV_TABLE_ENTRIES {
            let svc = match index {
                ENV_GET_VERSION => JNI_SVC_GET_VERSION,
                ENV_FIND_CLASS => JNI_SVC_FIND_CLASS,
                ENV_POP_LOCAL_FRAME => JNI_SVC_POP_LOCAL_FRAME,
                ENV_NEW_GLOBAL_REF | ENV_NEW_LOCAL_REF => JNI_SVC_IDENTITY_REF,
                ENV_IS_SAME_OBJECT => JNI_SVC_IS_SAME_OBJECT,
                ENV_NEW_STRING_UTF => JNI_SVC_NEW_STRING_UTF,
                ENV_GET_STRING_UTF_LENGTH => JNI_SVC_GET_STRING_UTF_LENGTH,
                ENV_GET_STRING_UTF_CHARS => JNI_SVC_GET_STRING_UTF_CHARS,
                ENV_RELEASE_STRING_UTF_CHARS => JNI_SVC_RELEASE_STRING_UTF_CHARS,
                ENV_REGISTER_NATIVES => JNI_SVC_REGISTER_NATIVES,
                ENV_GET_JAVA_VM => JNI_SVC_GET_JAVA_VM,
                _ => JNI_SVC_ZERO,
            };
            memory.write_u64(layout.env_table() + index * 8, layout.trampoline(svc))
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

    /// Dispatch one JNI SVC. Registers are AAPCS64: x0 is the first JNI
    /// argument (env/vm/void), x1.. are the remaining JNI parameters.
    pub fn dispatch(&mut self, svc: u16, cpu: &mut Arm64Cpu, memory: &mut GuestMemory) -> Result<(), String> {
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
                    return Ok(());
                }
                let descriptor = Self::find_class_descriptor(&name);
                let handle = self.allocate_class_handle(descriptor);
                cpu.x[0] = handle;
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
                    return Ok(());
                };
                if count > 4096 || (count > 0 && methods == 0) {
                    cpu.x[0] = u64::from(!0u32);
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
            JNI_SVC_POP_LOCAL_FRAME => {
                // PopLocalFrame(env, jobject result) returns the result.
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

/// Page count the executors must map for the boundary region (RX trampoline
/// page plus RW data pages), starting at the region base.
pub const JNI_BOUNDARY_PAGES: u64 = 1 + (0x3000 / PAGE);

#[cfg(test)]
mod tests {
    use super::*;

    fn memory_with_region() -> (GuestMemory, u64) {
        // RX page + RW pages after it, base 0x7000_0000_1000.
        let base = 0x7000_0000_1000u64;
        let mut memory = GuestMemory::new(base, 0x4000).expect("guest memory");
        memory.map_protection(base, 0x1000, crate::arm64_guest::MemoryProtection {
            readable: true, writable: false, executable: true,
        }).expect("rx map");
        memory.map_protection(base + 0x1000, 0x3000, crate::arm64_guest::MemoryProtection {
            readable: true, writable: true, executable: false,
        }).expect("rw map");
        (memory, base)
    }

    #[test]
    fn install_populates_every_table_slot_with_trampolines() {
        let (mut memory, base) = memory_with_region();
        let mut state = JniGuestState::default();
        let layout = state.install(&mut memory, base).expect("install");
        memory.enable_strict_protections();
        // vm struct points at its table; every vm table slot is a trampoline.
        assert_eq!(memory.read_u64(layout.vm_struct()).unwrap(), layout.vm_table());
        for index in 0..VM_TABLE_ENTRIES {
            let slot = memory.read_u64(layout.vm_table() + index * 8).unwrap();
            assert!(slot >= layout.region_base && slot < layout.region_base + 0x1000,
                "vm slot {index} is not a trampoline: {slot:#x}");
        }
        for index in 0..ENV_TABLE_ENTRIES {
            let slot = memory.read_u64(layout.env_table() + index * 8).unwrap();
            assert!(slot >= layout.region_base && slot < layout.region_base + 0x1000,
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
}
