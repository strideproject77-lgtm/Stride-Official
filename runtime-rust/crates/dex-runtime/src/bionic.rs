//! Android Bionic libc and native library dynamic linker emulation.
//!
//! Provides the symbol resolution table, Bionic runtime environment,
//! and native library relocation resolution for ELF ARM/ARM64 shared libraries.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use stride_elf_inspector::{inspect_elf, inspect_elf_dynamic, DynamicSymbol, ElfArchitecture, ElfClass, ElfByteOrder};
use stride_native_loader::{materialize_native_image, plan_native_image, NativeImagePlan, PageProtection, PlannedPage, SegmentCopy, TlsTemplate, IOS_PAGE_SIZE, MAX_NATIVE_IMAGE_BYTES};
use stride_elf_inspector::{Relocation, RelocationKind};
use crate::types::Value;
use crate::jni::JniEnv;
use crate::native_exec::NativeExecutor;
use crate::arm64_guest::{
    read_aapcs64_arguments, write_aapcs64_return, run_aarch64_with_trap_handler,
    Arm64AbiType, Arm64AbiValue, Arm64Cpu, Arm64Error, GuestMemory,
};

pub type BionicFn = Arc<dyn Fn(&[Value]) -> Result<Value, String> + Send + Sync>;

/// STRIDE_TRACE_NATIVE: unbounded stderr trace of every runtime-dispatched native
/// (bionic ABI/SVC) call. Read once; an environment lookup per call is too slow.
fn native_trace_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("STRIDE_TRACE_NATIVE").is_some())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CxaExitCallback {
    function: u64,
    argument: u64,
    dso_handle: u64,
}


/// Bounded guest address space used by Bionic pointer-taking functions.
/// Addresses are opaque guest integers; host pointers are never exposed.
#[derive(Debug)]
struct GuestAddressSpace {
    allocations: BTreeMap<u64, Vec<u8>>,
    next_address: u64,
    allocated_bytes: usize,
}

impl Default for GuestAddressSpace {
    fn default() -> Self {
        Self {
            allocations: BTreeMap::new(),
            next_address: 0x0000_6000_0000_0000,
            allocated_bytes: 0,
        }
    }
}

impl GuestAddressSpace {
    const MAX_ALLOCATION: usize = 64 * 1024 * 1024;
    const MAX_TOTAL: usize = 256 * 1024 * 1024;
    const MAX_C_STRING: usize = 1024 * 1024;

    fn allocate(&mut self, requested: usize) -> Result<u64, String> {
        let size = requested.max(1);
        if size > Self::MAX_ALLOCATION
            || self.allocated_bytes.checked_add(size).filter(|n| *n <= Self::MAX_TOTAL).is_none()
        {
            return Err("guest allocation exceeds Bionic memory limit".into());
        }
        let aligned = self.next_address.checked_add(15).map(|v| v & !15)
            .ok_or("guest address space exhausted")?;
        let next = aligned.checked_add(size as u64).and_then(|v| v.checked_add(16))
            .ok_or("guest address space exhausted")?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(|_| "guest allocation failed")?;
        bytes.resize(size, 0);
        self.allocations.insert(aligned, bytes);
        self.allocated_bytes += size;
        self.next_address = next;
        Ok(aligned)
    }

    fn allocation_range(&self, address: u64, length: usize) -> Result<(u64, usize), String> {
        let (&base, bytes) = self.allocations.range(..=address).next_back()
            .ok_or_else(|| format!("invalid guest pointer {address:#x}"))?;
        let offset = usize::try_from(address - base).map_err(|_| "guest pointer offset overflow")?;
        let end = offset.checked_add(length).ok_or("guest memory range overflow")?;
        if end > bytes.len() {
            return Err(format!("guest memory range {address:#x}+{length} is out of bounds"));
        }
        Ok((base, offset))
    }

    fn read(&self, address: u64, length: usize) -> Result<&[u8], String> {
        let (base, offset) = self.allocation_range(address, length)?;
        Ok(&self.allocations.get(&base).ok_or("guest allocation disappeared")?[offset..offset + length])
    }

    fn write(&mut self, address: u64, data: &[u8]) -> Result<(), String> {
        let (base, offset) = self.allocation_range(address, data.len())?;
        let bytes = self.allocations.get_mut(&base).ok_or("guest allocation disappeared")?;
        bytes[offset..offset + data.len()].copy_from_slice(data);
        Ok(())
    }

    fn free(&mut self, address: u64) -> Result<(), String> {
        if address == 0 { return Ok(()); }
        let bytes = self.allocations.remove(&address)
            .ok_or_else(|| format!("free requires an allocation base, got {address:#x}"))?;
        self.allocated_bytes = self.allocated_bytes.saturating_sub(bytes.len());
        Ok(())
    }

    fn realloc(&mut self, address: u64, requested: usize) -> Result<u64, String> {
        if address == 0 { return self.allocate(requested); }
        if requested == 0 { self.free(address)?; return Ok(0); }
        let old = self.allocations.get(&address)
            .ok_or_else(|| format!("realloc requires an allocation base, got {address:#x}"))?
            .clone();
        let new_size = requested.max(1);
        if new_size > Self::MAX_ALLOCATION {
            return Err("guest reallocation exceeds per-allocation limit".into());
        }
        self.free(address)?;
        match self.allocate(new_size) {
            Ok(new_address) => {
                let copy_len = old.len().min(new_size);
                self.write(new_address, &old[..copy_len])?;
                Ok(new_address)
            }
            Err(error) => {
                self.allocations.insert(address, old.clone());
                self.allocated_bytes = self.allocated_bytes.saturating_add(old.len());
                Err(error)
            }
        }
    }

    fn c_string(&self, address: u64) -> Result<Vec<u8>, String> {
        if address == 0 { return Err("null guest C string".into()); }
        let (&base, bytes) = self.allocations.range(..=address).next_back()
            .ok_or_else(|| format!("invalid guest C string pointer {address:#x}"))?;
        let offset = usize::try_from(address - base).map_err(|_| "guest string offset overflow")?;
        let available = bytes.len().saturating_sub(offset).min(Self::MAX_C_STRING);
        let slice = &bytes[offset..offset + available];
        let end = slice.iter().position(|byte| *byte == 0)
            .ok_or("guest C string is not terminated within the readable allocation")?;
        Ok(slice[..end].to_vec())
    }
}

fn guest_pointer(value: Option<&Value>) -> Result<u64, String> {
    let pointer = value.map(Value::as_long).unwrap_or(0);
    u64::try_from(pointer).map_err(|_| "negative guest pointer".into())
}

fn guest_length(value: Option<&Value>) -> Result<usize, String> {
    let length = value.map(Value::as_long).unwrap_or(0);
    usize::try_from(length).map_err(|_| "negative or oversized guest length".into())
}

/// Builds an explicit failure for symbols whose guest ABI implementation is not
/// available. Returning a plausible pointer/status here would corrupt guest state.
fn unsupported_symbol(name: &'static str) -> impl Fn(&[Value]) -> Result<Value, String> + Send + Sync + 'static {
    move |_args| Err(format!(
        "Bionic symbol {} is not implemented; refusing placeholder success",
        name
    ))
}


const ASSET_MANAGER_TOKEN: u64 = 0xA55E_7000_0000_0001;
const ASSET_HANDLE_BASE: u64 = 0xA55E_7000_0000_1000;

#[derive(Debug)]
struct GuestAssetHandle {
    data: Arc<[u8]>,
    cursor: usize,
    buffer_address: Option<u64>,
}

#[derive(Debug, Default)]
struct GuestAssetStore {
    assets: HashMap<String, Arc<[u8]>>,
    handles: HashMap<u64, GuestAssetHandle>,
    next_handle: u64,
}

impl GuestAssetStore {
    const MAX_SINGLE_ASSET: usize = 64 * 1024 * 1024;
    const MAX_TOTAL_ASSETS: usize = 256 * 1024 * 1024;
    const MAX_ASSET_COUNT: usize = 20_000;

    fn add_asset(&mut self, path: &str, data: Arc<[u8]>) -> Result<(), String> {
        if path.is_empty() || path.starts_with('/') || path.contains('\\')
            || path.as_bytes().contains(&0)
            || path.split('/').any(|part| part.is_empty() || part == "." || part == "..")
        {
            return Err("invalid Android asset path".into());
        }
        if data.len() > Self::MAX_SINGLE_ASSET {
            return Err("Android asset exceeds the per-file memory limit".into());
        }
        let replaced = self.assets.get(path).map(|value| value.len()).unwrap_or(0);
        let total = self.assets.values().try_fold(0usize, |sum, value| sum.checked_add(value.len()))
            .ok_or("Android asset store size overflow")?;
        let updated = total.checked_sub(replaced)
            .and_then(|value| value.checked_add(data.len()))
            .filter(|value| *value <= Self::MAX_TOTAL_ASSETS)
            .ok_or("Android asset store exceeds the package memory limit")?;
        let new_count = self.assets.len() + usize::from(!self.assets.contains_key(path));
        if new_count > Self::MAX_ASSET_COUNT {
            return Err("Android asset store exceeds the package entry limit".into());
        }
        let _ = updated;
        self.assets.insert(path.to_owned(), data);
        Ok(())
    }

    fn open(&mut self, path: &str) -> Option<u64> {
        let data = self.assets.get(path)?.clone();
        let id = if self.next_handle == 0 { ASSET_HANDLE_BASE } else { self.next_handle };
        let next = id.checked_add(16)?;
        self.next_handle = next;
        self.handles.insert(id, GuestAssetHandle { data, cursor: 0, buffer_address: None });
        Some(id)
    }
}

/// Bionic libc/libm/liblog/libdl symbol emulation environment.
#[derive(Clone)]
pub struct BionicEnvironment {
    symbols: HashMap<String, BionicFn>,
    memory: Arc<Mutex<GuestAddressSpace>>,
    abi_calls: HashMap<u16, (String, Vec<Arm64AbiType>, Arm64AbiType)>,
    abi_call_names: HashMap<String, u16>,
    next_abi_call_id: u16,
    cxa_callbacks: Arc<Mutex<Vec<CxaExitCallback>>>,
    clock_origin: Arc<Instant>,
    assets: Arc<Mutex<GuestAssetStore>>,
    libc: Arc<crate::libc_shim::SharedLibcState>,
}

impl std::fmt::Debug for BionicEnvironment {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let symbol_names: Vec<&String> = self.symbols.keys().collect();
        formatter.debug_struct("BionicEnvironment")
            .field("symbols", &symbol_names)
            .field("abi_calls", &self.abi_calls)
            .finish()
    }
}

impl Default for BionicEnvironment {
    fn default() -> Self {
        Self {
            symbols: HashMap::new(),
            memory: Arc::new(Mutex::new(GuestAddressSpace::default())),
            abi_calls: HashMap::new(),
            abi_call_names: HashMap::new(),
            next_abi_call_id: 1,
            cxa_callbacks: Arc::new(Mutex::new(Vec::new())),
            clock_origin: Arc::new(Instant::now()),
            assets: Arc::new(Mutex::new(GuestAssetStore::default())),
            libc: Arc::new(Mutex::new(crate::libc_shim::LibcState::default())),
        }
    }
}

impl BionicEnvironment {
    pub fn new() -> Self {
        let mut env = Self::default();
        env.register_core_symbols();
        env
    }

    pub fn register<F>(&mut self, name: &str, handler: F)
    where
        F: Fn(&[Value]) -> Result<Value, String> + Send + Sync + 'static,
    {
        self.symbols.insert(name.to_string(), Arc::new(handler));
    }

    pub fn resolve_symbol(&self, name: &str) -> Option<&BionicFn> {
        self.symbols.get(name)
    }

    /// Register a scalar AAPCS64-callable Bionic symbol. A Rust closure alone
    /// is not a guest function address or an ABI contract.
    pub fn register_abi<F>(
        &mut self,
        name: &str,
        arguments: &[Arm64AbiType],
        returns: Arm64AbiType,
        handler: F,
    ) -> Result<u16, String>
    where
        F: Fn(&[Value]) -> Result<Value, String> + Send + Sync + 'static,
    {
        if let Some(existing) = self.abi_call_names.get(name) {
            return Ok(*existing);
        }
        let id = self.next_abi_call_id;
        if id == 0 {
            return Err("Bionic ABI call ID space exhausted".into());
        }
        self.next_abi_call_id = id.checked_add(1).unwrap_or(0);
        self.register(name, handler);
        self.abi_calls.insert(id, (name.to_owned(), arguments.to_vec(), returns));
        self.abi_call_names.insert(name.to_owned(), id);
        Ok(id)
    }

    /// Native log lines (logcat and stdout) captured from guest code, oldest first.
    pub fn native_log_lines(&self) -> Vec<String> {
        self.libc.lock().map(|state| state.log_lines.iter().cloned().collect()).unwrap_or_default()
    }

    /// Removes and returns native log lines produced since the last call (oldest first).
    pub fn drain_native_log_lines(&self) -> Vec<String> {
        self.libc.lock().map(|mut state| state.log_lines.drain(..).collect()).unwrap_or_default()
    }

    /// Points native file I/O at the app's private storage. Without it every path is refused.
    pub fn set_sandbox(&self, root: crate::sandbox_fs::StorageRoot, package: &str) {
        if let Ok(mut state) = self.libc.lock() {
            state.fs.sandbox = Some(crate::libc_fs::Sandbox { root, package: package.to_owned() });
        }
    }

    /// Shared libc state handle: lets the native-process builder publish the
    /// loaded-module registry that guest `dlopen`/`dlsym` resolve against.
    pub fn libc_state(&self) -> &Arc<crate::libc_shim::SharedLibcState> {
        &self.libc
    }

    pub fn abi_call_id(&self, name: &str) -> Option<u16> {
        self.abi_call_names.get(name).copied()
    }

    /// Add package-backed assets to the process-wide native AssetManager store.
    pub fn add_package_asset(&self, path: &str, data: &[u8]) -> Result<(), String> {
        self.add_shared_package_asset(path, data.into())
    }

    /// Like `add_package_asset`, without copying bytes the runtime already holds.
    pub fn add_shared_package_asset(&self, path: &str, data: Arc<[u8]>) -> Result<(), String> {
        self.assets.lock().map_err(|_| "Android asset store lock poisoned")?.add_asset(path, data)
    }

    /// Register a native-memory operation without replacing the existing
    /// BionicAddressSpace handler used by managed-runtime callers.
    fn register_guest_memory_abi(
        &mut self,
        name: &str,
        arguments: &[Arm64AbiType],
        returns: Arm64AbiType,
    ) -> Result<u16, String> {
        if let Some(existing) = self.abi_call_names.get(name) {
            return Ok(*existing);
        }
        let id = self.next_abi_call_id;
        if id == 0 { return Err("Bionic ABI call ID space exhausted".into()); }
        self.next_abi_call_id = id.checked_add(1).unwrap_or(0);
        self.abi_calls.insert(id, (name.to_owned(), arguments.to_vec(), returns));
        self.abi_call_names.insert(name.to_owned(), id);
        Ok(id)
    }

    /// Calls a guest function from inside a Bionic call (e.g. a `qsort` comparator) on a nested
    /// interpreter run. The caller's registers are untouched; the callee gets a fresh frame below
    /// the caller's stack pointer and returns through the halting `ret` to address 0.
    pub fn call_guest(
        &self,
        caller: &Arm64Cpu,
        memory: &mut GuestMemory,
        target: u64,
        arguments: &[u64],
        budget: u64,
    ) -> Result<u64, String> {
        if arguments.len() > 8 { return Err("guest callback supports at most 8 arguments".into()); }
        if target == 0 || target & 3 != 0 { return Err(format!("guest callback target {target:#x} is not a valid function")); }
        let mut cpu = caller.clone();
        cpu.halted = false;
        cpu.pc = target;
        cpu.x[30] = 0;
        // 512-byte gap keeps clear of the caller's red zone; AAPCS64 needs 16-byte alignment.
        cpu.sp = caller.sp.checked_sub(512).ok_or("guest stack exhausted")? & !0xF;
        for (index, value) in arguments.iter().enumerate() { cpu.x[index] = *value; }
        let report = crate::arm64_guest::run_aarch64_with_trap_handler(
            &mut cpu, memory, target, budget,
            |call_id, guest_cpu, guest_memory| {
                self.invoke_abi(call_id, guest_cpu, guest_memory)
                    .map_err(|reason| {
                        guest_memory.record_fault(format!("Bionic ABI call {} failed: {}", call_id, reason));
                        Arm64Error::ProcessAbiCallFailed { call_id }
                    })
            },
        ).map_err(|error| format!("guest callback at {target:#x} failed: {error:?}"))?;
        if report.stop_reason != crate::arm64_guest::Arm64StopReason::Halted {
            return Err(format!("guest callback at {target:#x} exceeded its {budget} instruction budget"));
        }
        Ok(cpu.x[0])
    }

    fn run_callback_function(
        &self,
        name: &str,
        cpu: &Arm64Cpu,
        memory: &mut GuestMemory,
    ) -> Result<u64, String> {
        const PER_COMPARE_BUDGET: u64 = 200_000;
        let x = |index: usize| cpu.x[index];
        match name {
            "qsort" => {
                let comparator = x(3);
                let mut compare = |m: &mut GuestMemory, a: u64, b: u64| -> Result<i32, String> {
                    Ok(self.call_guest(cpu, m, comparator, &[a, b], PER_COMPARE_BUDGET)? as u32 as i32)
                };
                crate::libc_callback::qsort(memory, x(0), x(1), x(2), &mut compare)?;
                Ok(0)
            }
            "bsearch" => {
                let comparator = x(4);
                let mut compare = |m: &mut GuestMemory, a: u64, b: u64| -> Result<i32, String> {
                    Ok(self.call_guest(cpu, m, comparator, &[a, b], PER_COMPARE_BUDGET)? as u32 as i32)
                };
                crate::libc_callback::bsearch(memory, x(0), x(1), x(2), x(3), &mut compare)
            }
            "pthread_once" => {
                // pthread_once_t is a 32-bit word: 0 = not run. Mark it before running so a
                // recursive call from inside the initializer does not run it twice.
                let control = x(0);
                if memory.read_u32(control).map_err(|e| format!("pthread_once read failed: {e:?}"))? == 0 {
                    memory.write_u32(control, 1).map_err(|e| format!("pthread_once write failed: {e:?}"))?;
                    self.call_guest(cpu, memory, x(1), &[], 2_000_000)?;
                }
                Ok(0)
            }
            other => Err(format!("{other} is not a guest-callback function")),
        }
    }

    /// Runs due OpenSL ES buffer-queue callbacks in guest context between guest calls. Callbacks that
    /// themselves call into the runtime (e.g. `Enqueue`) never trigger a nested service pass.
    fn service_opensl(&self, cpu: &Arm64Cpu, guest_memory: &mut GuestMemory) {
        use std::sync::atomic::{AtomicBool, Ordering};
        static IN_CALLBACK: AtomicBool = AtomicBool::new(false);
        if !crate::opensl::service_needed() || IN_CALLBACK.load(Ordering::Relaxed) { return; }
        let due = crate::opensl::take_ready_work(&self.libc, guest_memory);
        if due.is_empty() { return; }
        if IN_CALLBACK.swap(true, Ordering::Acquire) { return; }
        for callback in due {
            if self.call_guest(cpu, guest_memory, callback.function, &[callback.interface, callback.context], 2_000_000).is_err() {
                break; // the fault is recorded in guest memory diagnostics by the nested run
            }
        }
        IN_CALLBACK.store(false, Ordering::Release);
    }

    /// Minimal Linux AArch64 syscall surface for guest code that issues `svc #0` itself.
    /// Anything that would touch the host or needs real kernel semantics fails with a
    /// negative errno (never a fabricated success); harmless identity/time queries work.
    pub(crate) fn raw_linux_syscall(cpu: &mut Arm64Cpu, memory: &mut GuestMemory) -> Result<(), String> {
        const ENOENT: i64 = -2;
        const EBADF: i64 = -9;
        const ENOSYS: i64 = -38;
        let number = cpu.x[8];
        let pid = std::process::id() as i64;
        let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let result: i64 = match number {
            56 | 48 | 79 | 80 | 61 | 78 => ENOENT, // openat, faccessat, newfstatat, fstat, getdents64, readlinkat
            57 => 0,                               // close
            63 | 62 | 65 | 66 => EBADF,            // read, lseek, readv, writev
            64 => if matches!(cpu.x[0], 1 | 2) { cpu.x[2] as i64 } else { EBADF },
            172 | 178 | 173 => pid,                // getpid, gettid, getppid
            174 | 175 | 176 | 177 => 10_000,       // uid/euid/gid/egid
            113 => { // clock_gettime(clk, timespec*)
                let (secs, nanos) = (now().as_secs(), now().subsec_nanos() as u64);
                match memory.write_u64(cpu.x[1], secs).and_then(|_| memory.write_u64(cpu.x[1] + 8, nanos)) {
                    Ok(()) => 0,
                    Err(_) => -14,
                }
            }
            169 => { // gettimeofday(timeval*, tz*)
                if cpu.x[0] == 0 { 0 } else {
                    let (secs, micros) = (now().as_secs(), now().subsec_micros() as u64);
                    match memory.write_u64(cpu.x[0], secs).and_then(|_| memory.write_u64(cpu.x[0] + 8, micros)) {
                        Ok(()) => 0,
                        Err(_) => -14,
                    }
                }
            }
            93 | 94 => return Err(format!("guest called raw exit syscall({})", cpu.x[0] as u32 as i32)),
            129 | 130 | 131 => return Err(format!("guest raised signal {} via raw syscall", cpu.x[1] as u32 as i32)),
            132 | 133 | 134 | 135 | 167 | 233 | 98 | 101 | 124 => 0, // sigaltstack, sigsuspend, rt_sigaction, rt_sigprocmask, prctl, madvise, futex, nanosleep, sched_yield
            _ => ENOSYS,
        };
        // Fault attribution: name every raw syscall (futex excluded — it can
        // spin in tight loops and would flood the ring).
        if number != 98 {
            memory.record_native_call(&format!("raw:syscall({number})={result}"));
        }
        cpu.x[0] = result as u64;
        Ok(())
    }

    /// Dispatch a runtime-owned SVC ID using AAPCS64 marshalling. Pointer-based
    /// memory functions operate on the active guest image, never host pointers.
    pub fn invoke_abi(
        &self,
        id: u16,
        cpu: &mut Arm64Cpu,
        guest_memory: &mut GuestMemory,
    ) -> Result<(), String> {
        if id == 0 {
            // `svc #0` is the raw AArch64 Linux syscall gate (x8 = number), used directly by
            // anti-tamper/loader code that bypasses libc.
            return Self::raw_linux_syscall(cpu, guest_memory);
        }
        self.service_opensl(cpu, guest_memory);
        let (name, argument_types, return_type) = self.abi_calls.get(&id)
            .ok_or_else(|| format!("unknown Bionic ABI call ID {}", id))?;
        if let Ok(mut state) = self.libc.lock() {
            if state.recent_abi.len() >= 16 { state.recent_abi.pop_front(); }
            state.recent_abi.push_back(name.clone());
        }
        // Guest-memory ring: lets any fault report (not just abort()) name the
        // bionic ABI calls that preceded the failing instruction sequence.
        guest_memory.record_native_call(&format!("abi:{name}"));
        // STRIDE_TRACE_NATIVE: unbounded stderr trace of every runtime-dispatched
        // native call with caller PC, for triage runs (never enabled in production).
        if native_trace_enabled() {
            let args_preview: Vec<String> = cpu.x.iter().take(4)
                .map(|v| format!("{:#x}", v)).collect();
            eprintln!("NATIVE abi:{} lr={:#x} args=[{}]", name, cpu.x[30], args_preview.join(","));
        }
        // Caller attribution for memory-shape calls: the SVC's lr names the
        // guest code that made the call (fault triage).
        if matches!(name.as_str(), "mmap" | "munmap" | "madvise" | "mprotect" | "brk" | "sbrk") {
            guest_memory.record_native_call(&format!("abi:{name}@lr={:#x}", cpu.x[30]));
        }
        let raw_arguments = read_aapcs64_arguments(cpu, guest_memory, argument_types)
            .map_err(|error| format!("{} argument marshalling failed: {:?}", name, error))?;

        if crate::printf::handles(name) {
            let result = crate::printf::call(name, cpu, guest_memory, &self.libc)?;
            return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(result))
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if crate::libc_callback::handles(name) {
            let result = self.run_callback_function(name, cpu, guest_memory)?;
            return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(result))
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if crate::libc_extra::handles(name) {
            let result = crate::libc_extra::call(name, cpu, &raw_arguments, guest_memory, &self.libc)?;
            let value = match result {
                crate::libc_extra::Ret::Int(v) => Arm64AbiValue::Integer(v),
                crate::libc_extra::Ret::F32(v) => Arm64AbiValue::Float32(v),
                crate::libc_extra::Ret::F64(v) => Arm64AbiValue::Float64(v),
            };
            return write_aapcs64_return(cpu, *return_type, value)
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if crate::libc_stdio::handles(name) {
            let integer_arguments: Vec<u64> = raw_arguments.iter().map(|value| match value {
                Arm64AbiValue::Integer(v) => *v,
                _ => 0,
            }).collect();
            let result = crate::libc_stdio::call(name, &integer_arguments, guest_memory, &self.libc)?;
            return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(result))
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if crate::libc_posix::handles(name) {
            let result = crate::libc_posix::call(name, cpu, &raw_arguments, guest_memory, &self.libc)?;
            let value = match result {
                crate::libc_extra::Ret::Int(v) => Arm64AbiValue::Integer(v),
                crate::libc_extra::Ret::F32(v) => Arm64AbiValue::Float32(v),
                crate::libc_extra::Ret::F64(v) => Arm64AbiValue::Float64(v),
            };
            return write_aapcs64_return(cpu, *return_type, value)
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if crate::gles_api::handles(name) {
            let result = crate::gles_api::call(name, &raw_arguments, guest_memory, &self.libc)?;
            let value = match result {
                crate::libc_extra::Ret::Int(v) => Arm64AbiValue::Integer(v),
                crate::libc_extra::Ret::F32(v) => Arm64AbiValue::Float32(v),
                crate::libc_extra::Ret::F64(v) => Arm64AbiValue::Float64(v),
            };
            return write_aapcs64_return(cpu, *return_type, value)
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if crate::libc_sys::handles(name) {
            let result = crate::libc_sys::call(name, cpu, &raw_arguments, guest_memory, &self.libc)?;
            let value = match result {
                crate::libc_extra::Ret::Int(v) => Arm64AbiValue::Integer(v),
                crate::libc_extra::Ret::F32(v) => Arm64AbiValue::Float32(v),
                crate::libc_extra::Ret::F64(v) => Arm64AbiValue::Float64(v),
            };
            return write_aapcs64_return(cpu, *return_type, value)
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if crate::scanf::handles(name) {
            let result = crate::scanf::call(name, cpu, guest_memory)?;
            return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(result))
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if crate::libc_more::handles(name) {
            let result = crate::libc_more::call(name, cpu, &raw_arguments, guest_memory, &self.libc)?;
            let value = match result {
                crate::libc_extra::Ret::Int(v) => Arm64AbiValue::Integer(v),
                crate::libc_extra::Ret::F32(v) => Arm64AbiValue::Float32(v),
                crate::libc_extra::Ret::F64(v) => Arm64AbiValue::Float64(v),
            };
            return write_aapcs64_return(cpu, *return_type, value)
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if crate::egl_api::handles(name) {
            let result = crate::egl_api::call(name, &raw_arguments, guest_memory, &self.libc)?;
            let value = match result {
                crate::libc_extra::Ret::Int(v) => Arm64AbiValue::Integer(v),
                crate::libc_extra::Ret::F32(v) => Arm64AbiValue::Float32(v),
                crate::libc_extra::Ret::F64(v) => Arm64AbiValue::Float64(v),
            };
            return write_aapcs64_return(cpu, *return_type, value)
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if crate::opensl::handles(name) {
            let result = crate::opensl::call(name, &raw_arguments, guest_memory, &self.libc)?;
            let value = match result {
                crate::libc_extra::Ret::Int(v) => Arm64AbiValue::Integer(v),
                crate::libc_extra::Ret::F32(v) => Arm64AbiValue::Float32(v),
                crate::libc_extra::Ret::F64(v) => Arm64AbiValue::Float64(v),
            };
            return write_aapcs64_return(cpu, *return_type, value)
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if crate::ndk_media::handles(name) {
            let result = crate::ndk_media::call(name, &raw_arguments, guest_memory, &self.libc)?;
            let value = match result {
                crate::libc_extra::Ret::Int(v) => Arm64AbiValue::Integer(v),
                crate::libc_extra::Ret::F32(v) => Arm64AbiValue::Float32(v),
                crate::libc_extra::Ret::F64(v) => Arm64AbiValue::Float64(v),
            };
            return write_aapcs64_return(cpu, *return_type, value)
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if name == "__cxa_atexit" {
            let integer = |index: usize| -> Result<u64, String> {
                match raw_arguments.get(index) {
                    Some(Arm64AbiValue::Integer(value)) => Ok(*value),
                    _ => Err(format!("__cxa_atexit received invalid argument {}", index)),
                }
            };
            let callback = integer(0)?;
            if callback == 0 { return Err("__cxa_atexit callback pointer is null".into()); }
            let entry = CxaExitCallback {
                function: callback,
                argument: integer(1)?,
                dso_handle: integer(2)?,
            };
            self.cxa_callbacks.lock().map_err(|_| "__cxa_atexit registry lock poisoned")?.push(entry);
            return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(0))
                .map_err(|error| format!("__cxa_atexit return marshalling failed: {:?}", error));
        }

        if name == "__cxa_finalize" {
            let dso_handle = match raw_arguments.first() {
                Some(Arm64AbiValue::Integer(value)) => *value,
                _ => return Err("__cxa_finalize received an invalid DSO handle".into()),
            };
            let callbacks = {
                let mut registry = self.cxa_callbacks.lock().map_err(|_| "__cxa_finalize registry lock poisoned")?;
                let mut selected = Vec::new();
                registry.retain(|entry| {
                    if dso_handle == 0 || entry.dso_handle == dso_handle {
                        selected.push(*entry);
                        false
                    } else {
                        true
                    }
                });
                selected
            };
            let original_cpu = cpu.clone();
            let execution = (|| -> Result<(), String> {
                for callback in callbacks.into_iter().rev() {
                    let mut callback_cpu = original_cpu.clone();
                    callback_cpu.x[0] = callback.argument;
                    callback_cpu.x[30] = 0;
                    callback_cpu.pc = callback.function;
                    callback_cpu.halted = false;
                    // Finalizer callbacks always use the interpreter executor; the trait lets a
                    // future executor take over without touching this call.
                    crate::native_exec::InterpreterExecutor.run(
                        &mut callback_cpu,
                        guest_memory,
                        callback.function,
                        1_000_000,
                        &mut |nested_id, nested_cpu, nested_memory| {
                            self.invoke_abi(nested_id, nested_cpu, nested_memory).map_err(|reason| {
                                nested_memory.record_fault(format!("Bionic ABI call {} failed: {}", nested_id, reason));
                                Arm64Error::ProcessAbiCallFailed { call_id: nested_id }
                            })
                        },
                    ).map_err(|error| format!("__cxa_finalize callback {:#x} failed: {:?}", callback.function, error))?;
                }
                Ok(())
            })();
            *cpu = original_cpu;
            execution?;
            return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(0))
                .map_err(|error| format!("__cxa_finalize return marshalling failed: {:?}", error));
        }


        if matches!(name.as_str(), "AAssetManager_fromJava" | "AAssetManager_open" | "AAsset_read"
            | "AAsset_seek" | "AAsset_seek64" | "AAsset_getLength" | "AAsset_getLength64"
            | "AAsset_getRemainingLength" | "AAsset_getRemainingLength64" | "AAsset_getBuffer" | "AAsset_close") {
            let integer = |index: usize| -> Result<u64, String> {
                match raw_arguments.get(index) {
                    Some(Arm64AbiValue::Integer(value)) => Ok(*value),
                    _ => Err(format!("{} received an invalid pointer/integer argument {}", name, index)),
                }
            };
            let result = match name.as_str() {
                "AAssetManager_fromJava" => {
                    if integer(0)? != 0 && integer(1)? != 0 { ASSET_MANAGER_TOKEN } else { 0 }
                }
                "AAssetManager_open" => {
                    if integer(0)? != ASSET_MANAGER_TOKEN || integer(2)? > 3 { 0 }
                    else {
                        let path_bytes = guest_memory.read_c_string(integer(1)?, 4096)
                            .map_err(|error| format!("AAssetManager_open path read failed: {:?}", error))?;
                        let path = std::str::from_utf8(&path_bytes)
                            .map_err(|_| "AAssetManager_open path is not valid UTF-8")?;
                        self.assets.lock().map_err(|_| "Android asset store lock poisoned")?
                            .open(path).unwrap_or(0)
                    }
                }
                "AAsset_read" => {
                    let handle = integer(0)?;
                    let destination = integer(1)?;
                    let requested = usize::try_from(integer(2)?).map_err(|_| "AAsset_read count overflow")?;
                    if requested > 64 * 1024 * 1024 { return Err("AAsset_read exceeds the per-call byte limit".into()); }
                    if requested != 0 && destination == 0 { return Err("AAsset_read received a null destination".into()); }
                    let (chunk, new_cursor) = {
                        let store = self.assets.lock().map_err(|_| "Android asset store lock poisoned")?;
                        let asset = match store.handles.get(&handle) { Some(asset) => asset, None => {
                            return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(u64::MAX))
                                .map_err(|error| format!("AAsset_read return marshalling failed: {:?}", error));
                        }};
                        let end = asset.cursor.saturating_add(requested).min(asset.data.len());
                        (asset.data[asset.cursor..end].to_vec(), end)
                    };
                    for (offset, byte) in chunk.iter().copied().enumerate() {
                        let address = destination.checked_add(offset as u64).ok_or("AAsset_read destination overflow")?;
                        guest_memory.write_u8(address, byte)
                            .map_err(|error| format!("AAsset_read guest write failed: {:?}", error))?;
                    }
                    let mut store = self.assets.lock().map_err(|_| "Android asset store lock poisoned")?;
                    if let Some(asset) = store.handles.get_mut(&handle) { asset.cursor = new_cursor; }
                    chunk.len() as u64
                }
                "AAsset_seek" | "AAsset_seek64" => {
                    let handle = integer(0)?;
                    let offset = integer(1)? as i64;
                    let whence = integer(2)? as i32;
                    let mut store = self.assets.lock().map_err(|_| "Android asset store lock poisoned")?;
                    match store.handles.get_mut(&handle) {
                        None => u64::MAX,
                        Some(asset) => {
                            let origin = match whence {
                                0 => Some(0i128),
                                1 => Some(asset.cursor as i128),
                                2 => Some(asset.data.len() as i128),
                                _ => None,
                            };
                            match origin.and_then(|base| base.checked_add(offset as i128))
                                .filter(|position| *position >= 0 && *position <= asset.data.len() as i128) {
                                Some(position) => { asset.cursor = position as usize; position as u64 },
                                None => u64::MAX,
                            }
                        }
                    }
                }
                "AAsset_getLength" | "AAsset_getLength64" => {
                    let store = self.assets.lock().map_err(|_| "Android asset store lock poisoned")?;
                    store.handles.get(&integer(0)?).map(|asset| asset.data.len() as u64).unwrap_or(u64::MAX)
                }
                "AAsset_getRemainingLength" | "AAsset_getRemainingLength64" => {
                    let store = self.assets.lock().map_err(|_| "Android asset store lock poisoned")?;
                    store.handles.get(&integer(0)?)
                        .map(|asset| asset.data.len().saturating_sub(asset.cursor) as u64)
                        .unwrap_or(u64::MAX)
                }
                "AAsset_getBuffer" => {
                    let handle = integer(0)?;
                    let mut store = self.assets.lock().map_err(|_| "Android asset store lock poisoned")?;
                    if let Some(asset) = store.handles.get_mut(&handle) {
                        if let Some(address) = asset.buffer_address {
                            address
                        } else {
                            let address = guest_memory.heap_allocate(asset.data.len().max(1))
                                .map_err(|error| format!("AAsset_getBuffer guest allocation failed: {:?}", error))?;
                            for (offset, byte) in asset.data.iter().copied().enumerate() {
                                let destination = address.checked_add(offset as u64)
                                    .ok_or("AAsset_getBuffer destination address overflow")?;
                                guest_memory.write_u8(destination, byte)
                                    .map_err(|error| format!("AAsset_getBuffer guest write failed: {:?}", error))?;
                            }
                            asset.buffer_address = Some(address);
                            address
                        }
                    } else { 0 }
                }
                "AAsset_close" => {
                    let handle = integer(0)?;
                    let removed = self.assets.lock().map_err(|_| "Android asset store lock poisoned")?
                        .handles.remove(&handle);
                    if let Some(address) = removed.and_then(|asset| asset.buffer_address) {
                        guest_memory.heap_free(address)
                            .map_err(|error| format!("AAsset_close buffer release failed: {:?}", error))?;
                    }
                    0
                }
                _ => unreachable!(),
            };
            return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(result))
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if matches!(name.as_str(), "clock_gettime" | "gettimeofday" | "time") {
            let integer = |index: usize| -> Result<u64, String> {
                match raw_arguments.get(index) {
                    Some(Arm64AbiValue::Integer(value)) => Ok(*value),
                    _ => Err(format!("{} received an invalid pointer/integer argument {}", name, index)),
                }
            };
            let realtime = SystemTime::now().duration_since(UNIX_EPOCH)
                .map_err(|_| format!("{} system clock is before the Unix epoch", name))?;
            let (seconds, subsecond_nanos) = if name == "clock_gettime" && matches!(integer(0)? as i32, 1 | 7) {
                let elapsed = self.clock_origin.elapsed();
                (elapsed.as_secs(), elapsed.subsec_nanos())
            } else {
                (realtime.as_secs(), realtime.subsec_nanos())
            };
            let result = match name.as_str() {
                "clock_gettime" => {
                    let clock_id = integer(0)? as i32;
                    let output = integer(1)?;
                    if !matches!(clock_id, 0 | 1 | 7) || output == 0 {
                        u64::MAX
                    } else {
                        guest_memory.write_u64(output, seconds)
                            .and_then(|_| guest_memory.write_u64(output + 8, subsecond_nanos as u64))
                            .map_err(|error| format!("clock_gettime timespec write failed: {:?}", error))?;
                        0
                    }
                }
                "gettimeofday" => {
                    let output = integer(0)?;
                    if output == 0 {
                        u64::MAX
                    } else {
                        guest_memory.write_u64(output, seconds)
                            .and_then(|_| guest_memory.write_u64(output + 8, (subsecond_nanos / 1_000) as u64))
                            .map_err(|error| format!("gettimeofday timeval write failed: {:?}", error))?;
                        0
                    }
                }
                "time" => {
                    let output = integer(0)?;
                    if output != 0 {
                        guest_memory.write_u64(output, seconds)
                            .map_err(|error| format!("time_t write failed: {:?}", error))?;
                    }
                    seconds
                }
                _ => unreachable!(),
            };
            return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(result))
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if matches!(name.as_str(), "__android_log_print" | "__android_log_write") {
            let integer = |index: usize| -> Result<u64, String> {
                match raw_arguments.get(index) {
                    Some(Arm64AbiValue::Integer(value)) => Ok(*value),
                    _ => Err(format!("{} received an invalid argument {}", name, index)),
                }
            };
            let priority = integer(0)? as i32;
            let tag = integer(1)?;
            let message = integer(2)?;
            if !(2..=7).contains(&priority) || tag == 0 || message == 0 {
                return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(u64::MAX))
                    .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
            }
            guest_memory.read_c_string(tag, 4096)
                .map_err(|error| format!("{} tag read failed: {:?}", name, error))?;
            guest_memory.read_c_string(message, 64 * 1024)
                .map_err(|error| format!("{} message read failed: {:?}", name, error))?;
            // Logging is intentionally a no-op at the host boundary. Validate
            // guest pointers and return Android's success value without exposing
            // host logging APIs or interpreting unsafe variadic format strings.
            return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(0))
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if matches!(name.as_str(), "strtod" | "__system_property_get") {
            let integer = |index: usize| -> Result<u64, String> {
                match raw_arguments.get(index) {
                    Some(Arm64AbiValue::Integer(value)) => Ok(*value),
                    _ => Err(format!("{} received an invalid pointer argument {}", name, index)),
                }
            };
            let result = match name.as_str() {
                "strtod" => {
                    let input = integer(0)?;
                    if input == 0 { return Err("strtod received a null input string".into()); }
                    let bytes = guest_memory.read_c_string(input, 1024 * 1024)
                        .map_err(|error| format!("strtod input read failed: {:?}", error))?;
                    let text = std::str::from_utf8(&bytes)
                        .map_err(|_| "strtod input is not valid UTF-8")?;
                    let trimmed = text.trim_start();
                    let leading = text.len() - trimmed.len();
                    let mut parsed = None;
                    let mut consumed = 0usize;
                    let mut boundaries: Vec<usize> = trimmed.char_indices()
                        .map(|(index, character)| index + character.len_utf8())
                        .collect();
                    boundaries.sort_unstable_by(|left, right| right.cmp(left));
                    for end in boundaries {
                        if let Ok(value) = trimmed[..end].parse::<f64>() {
                            parsed = Some(value);
                            consumed = end;
                            break;
                        }
                    }
                    let value = parsed.unwrap_or(0.0);
                    let end_pointer = if parsed.is_some() { input.checked_add((leading + consumed) as u64).ok_or("strtod end pointer overflow")? } else { input };
                    let end_slot = integer(1)?;
                    if end_slot != 0 {
                        guest_memory.write_u64(end_slot, end_pointer)
                            .map_err(|error| format!("strtod end pointer write failed: {:?}", error))?;
                    }
                    return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Float64(value))
                        .map_err(|error| format!("strtod return marshalling failed: {:?}", error));
                }
                "__system_property_get" => {
                    let key_address = integer(0)?;
                    let value_address = integer(1)?;
                    if key_address == 0 || value_address == 0 {
                        return Err("__system_property_get received a null pointer".into());
                    }
                    let key_bytes = guest_memory.read_c_string(key_address, 256)
                        .map_err(|error| format!("system property key read failed: {:?}", error))?;
                    let key = std::str::from_utf8(&key_bytes)
                        .map_err(|_| "system property key is not valid UTF-8")?;
                    let value = match key {
                        "ro.build.version.sdk" => "35",
                        "ro.build.version.release" => "15",
                        "ro.product.cpu.abi" => "arm64-v8a",
                        "ro.product.cpu.abilist" => "arm64-v8a",
                        "ro.build.characteristics" => "phone",
                        "ro.hardware" => "stride",
                        _ => "",
                    };
                    let bytes = value.as_bytes();
                    for (offset, byte) in bytes.iter().copied().enumerate() {
                        let address = value_address.checked_add(offset as u64).ok_or("system property output overflow")?;
                        guest_memory.write_u8(address, byte)
                            .map_err(|error| format!("system property output write failed: {:?}", error))?;
                    }
                    let terminator = value_address.checked_add(bytes.len() as u64).ok_or("system property terminator overflow")?;
                    guest_memory.write_u8(terminator, 0)
                        .map_err(|error| format!("system property terminator write failed: {:?}", error))?;
                    bytes.len() as u64
                }
                _ => unreachable!(),
            };
            return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(result))
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if matches!(name.as_str(), "strnlen" | "strcpy" | "strncpy" | "strcat" | "strcmp" | "strncmp" | "strchr" | "strrchr" | "strstr") {
            let integer = |index: usize| -> Result<u64, String> {
                match raw_arguments.get(index) {
                    Some(Arm64AbiValue::Integer(value)) => Ok(*value),
                    _ => Err(format!("{} received an invalid pointer/integer argument {}", name, index)),
                }
            };
            let result = match name.as_str() {
                "strnlen" => {
                    let pointer = integer(0)?;
                    let limit = usize::try_from(integer(1)?).map_err(|_| "strnlen limit overflow")?;
                    let mut length = 0usize;
                    while length < limit {
                        let address = pointer.checked_add(length as u64).ok_or("strnlen address overflow")?;
                        if guest_memory.read_u8(address).map_err(|error| format!("strnlen guest read failed: {:?}", error))? == 0 { break; }
                        length += 1;
                    }
                    length as u64
                }
                "strcpy" => {
                    let destination = integer(0)?;
                    let source = integer(1)?;
                    let length = guest_memory.c_string_length(source)
                        .map_err(|error| format!("strcpy source scan failed: {:?}", error))?;
                    let copy_length = length.checked_add(1).ok_or("strcpy length overflow")?;
                    guest_memory.copy(destination, source, copy_length)
                        .map_err(|error| format!("strcpy guest copy failed: {:?}", error))?;
                    destination
                }
                "strncpy" => {
                    let destination = integer(0)?;
                    let source = integer(1)?;
                    let limit = usize::try_from(integer(2)?).map_err(|_| "strncpy limit overflow")?;
                    if limit != 0 {
                        let source_length = guest_memory.c_string_length(source)
                            .map_err(|error| format!("strncpy source scan failed: {:?}", error))?;
                        let copied = source_length.min(limit);
                        if copied != 0 {
                            guest_memory.copy(destination, source, copied)
                                .map_err(|error| format!("strncpy guest copy failed: {:?}", error))?;
                        }
                        if copied < limit {
                            let padding_start = destination.checked_add(copied as u64).ok_or("strncpy destination overflow")?;
                            guest_memory.fill(padding_start, limit - copied, 0)
                                .map_err(|error| format!("strncpy padding failed: {:?}", error))?;
                        }
                    }
                    destination
                }
                "strcat" => {
                    let destination = integer(0)?;
                    let source = integer(1)?;
                    let destination_length = guest_memory.c_string_length(destination)
                        .map_err(|error| format!("strcat destination scan failed: {:?}", error))?;
                    let source_length = guest_memory.c_string_length(source)
                        .map_err(|error| format!("strcat source scan failed: {:?}", error))?;
                    let source_bytes = source_length.checked_add(1).ok_or("strcat length overflow")?;
                    let append_at = destination.checked_add(destination_length as u64).ok_or("strcat destination overflow")?;
                    guest_memory.copy(append_at, source, source_bytes)
                        .map_err(|error| format!("strcat guest copy failed: {:?}", error))?;
                    destination
                }
                "strcmp" | "strncmp" => {
                    let left = integer(0)?;
                    let right = integer(1)?;
                    let limit = if name == "strncmp" {
                        usize::try_from(integer(2)?).map_err(|_| "strncmp limit overflow")?
                    } else {
                        1024 * 1024
                    };
                    let mut comparison = 0i32;
                    for offset in 0..limit {
                        let left_address = left.checked_add(offset as u64).ok_or("string compare left address overflow")?;
                        let right_address = right.checked_add(offset as u64).ok_or("string compare right address overflow")?;
                        let a = guest_memory.read_u8(left_address)
                            .map_err(|error| format!("{} left string read failed: {:?}", name, error))?;
                        let b = guest_memory.read_u8(right_address)
                            .map_err(|error| format!("{} right string read failed: {:?}", name, error))?;
                        if a != b { comparison = a as i32 - b as i32; break; }
                        if a == 0 { break; }
                    }
                    comparison as i64 as u64
                }
                "strchr" | "strrchr" => {
                    let pointer = integer(0)?;
                    let needle = integer(1)? as u8;
                    let length = guest_memory.c_string_length(pointer)
                        .map_err(|error| format!("{} source scan failed: {:?}", name, error))?;
                    let mut found = 0u64;
                    for offset in 0..=length {
                        let address = pointer.checked_add(offset as u64).ok_or("string search address overflow")?;
                        let byte = guest_memory.read_u8(address)
                            .map_err(|error| format!("{} guest read failed: {:?}", name, error))?;
                        if byte == needle { found = address; }
                        if byte == 0 { break; }
                        if name == "strchr" && found != 0 { break; }
                    }
                    found
                }
                "strstr" => {
                    let haystack = integer(0)?;
                    let needle = integer(1)?;
                    let haystack_length = guest_memory.c_string_length(haystack)
                        .map_err(|error| format!("strstr haystack scan failed: {:?}", error))?;
                    let needle_length = guest_memory.c_string_length(needle)
                        .map_err(|error| format!("strstr needle scan failed: {:?}", error))?;
                    if needle_length == 0 {
                        haystack
                    } else if needle_length > haystack_length {
                        0
                    } else {
                        let mut found = 0u64;
                        for offset in 0..=haystack_length - needle_length {
                            let mut matches = true;
                            for index in 0..needle_length {
                                let a = haystack.checked_add((offset + index) as u64).ok_or("strstr haystack address overflow")?;
                                let b = needle.checked_add(index as u64).ok_or("strstr needle address overflow")?;
                                if guest_memory.read_u8(a).map_err(|error| format!("strstr haystack read failed: {:?}", error))?
                                    != guest_memory.read_u8(b).map_err(|error| format!("strstr needle read failed: {:?}", error))? {
                                    matches = false;
                                    break;
                                }
                            }
                            if matches {
                                found = haystack.checked_add(offset as u64).ok_or("strstr result address overflow")?;
                                break;
                            }
                        }
                        found
                    }
                }
                _ => unreachable!(),
            };
            return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(result))
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if matches!(name.as_str(), "malloc" | "calloc" | "realloc" | "free" | "memset" | "memcpy" | "memmove" | "memcmp" | "strlen") {
            let integer = |index: usize| -> Result<u64, String> {
                match raw_arguments.get(index) {
                    Some(Arm64AbiValue::Integer(value)) => Ok(*value),
                    _ => Err(format!("{} received an invalid integer/pointer argument {}", name, index)),
                }
            };
            let result = match name.as_str() {
                "malloc" => {
                    let size = usize::try_from(integer(0)?).map_err(|_| "malloc size overflow")?;
                    guest_memory.heap_allocate(size)
                        .map_err(|error| format!("malloc guest heap allocation failed: {:?}", error))?
                }
                "calloc" => {
                    let count = usize::try_from(integer(0)?).map_err(|_| "calloc count overflow")?;
                    let size = usize::try_from(integer(1)?).map_err(|_| "calloc element size overflow")?;
                    let total = count.checked_mul(size).ok_or("calloc size overflow")?;
                    guest_memory.heap_allocate(total)
                        .map_err(|error| format!("calloc guest heap allocation failed: {:?}", error))?
                }
                "realloc" => {
                    let pointer = integer(0)?;
                    let size = usize::try_from(integer(1)?).map_err(|_| "realloc size overflow")?;
                    guest_memory.heap_reallocate(pointer, size)
                        .map_err(|error| format!("realloc guest heap operation failed: {:?}", error))?
                }
                "free" => {
                    guest_memory.heap_free(integer(0)?)
                        .map_err(|error| format!("free guest heap operation failed: {:?}", error))?;
                    0
                }
                "memset" => {
                    let destination = integer(0)?;
                    let value = integer(1)? as u8;
                    let length = usize::try_from(integer(2)?).map_err(|_| "memset length overflow")?;
                    guest_memory.fill(destination, length, value)
                        .map_err(|error| format!("memset guest-memory write failed: {:?}", error))?;
                    destination
                }
                "memcpy" | "memmove" => {
                    let destination = integer(0)?;
                    let source = integer(1)?;
                    let length = usize::try_from(integer(2)?).map_err(|_| "copy length overflow")?;
                    guest_memory.copy(destination, source, length)
                        .map_err(|error| format!("{} guest-memory copy failed: {:?}", name, error))?;
                    destination
                }
                "memcmp" => {
                    let left = integer(0)?;
                    let right = integer(1)?;
                    let length = usize::try_from(integer(2)?).map_err(|_| "memcmp length overflow")?;
                    guest_memory.compare(left, right, length)
                        .map_err(|error| format!("memcmp guest-memory read failed: {:?}", error))? as i64 as u64
                }
                "strlen" => {
                    let pointer = integer(0)?;
                    guest_memory.c_string_length(pointer)
                        .map_err(|error| format!("strlen guest-memory read failed: {:?}", error))? as u64
                }
                _ => unreachable!(),
            };
            return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(result))
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if crate::libc_shim::handles(name) {
            let integers: Vec<u64> = raw_arguments.iter().map(|value| match value {
                Arm64AbiValue::Integer(value) => *value,
                _ => 0,
            }).collect();
            let result = crate::libc_shim::call(name, &integers, guest_memory, &self.libc)?;
            return write_aapcs64_return(cpu, *return_type, Arm64AbiValue::Integer(result))
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        if crate::zlib::handles(name) {
            let result = crate::zlib::call(name, &raw_arguments, guest_memory, &self.libc)?;
            let value = match result {
                crate::libc_extra::Ret::Int(v) => Arm64AbiValue::Integer(v),
                crate::libc_extra::Ret::F32(v) => Arm64AbiValue::Float32(v),
                crate::libc_extra::Ret::F64(v) => Arm64AbiValue::Float64(v),
            };
            return write_aapcs64_return(cpu, *return_type, value)
                .map_err(|error| format!("{} return marshalling failed: {:?}", name, error));
        }

        let handler = self.symbols.get(name)
            .ok_or_else(|| format!("Bionic ABI handler {} is not registered", name))?;
        let mut arguments = Vec::with_capacity(raw_arguments.len());
        for (kind, value) in argument_types.iter().zip(raw_arguments) {
            let value = match (kind, value) {
                (Arm64AbiType::I32, Arm64AbiValue::Integer(value)) => Value::Int(value as u32 as i32),
                (Arm64AbiType::U32, Arm64AbiValue::Integer(value)) => Value::Int(value as u32 as i32),
                (Arm64AbiType::I64 | Arm64AbiType::U64 | Arm64AbiType::Pointer, Arm64AbiValue::Integer(value)) => Value::Long(value as i64),
                (Arm64AbiType::F32, Arm64AbiValue::Float32(value)) => Value::Float(value),
                (Arm64AbiType::F64, Arm64AbiValue::Float64(value)) => Value::Double(value),
                _ => return Err(format!("{} received an invalid ABI argument class", name)),
            };
            arguments.push(value);
        }
        let result = handler(&arguments)?;
        let result = match return_type {
            Arm64AbiType::I32 | Arm64AbiType::U32 | Arm64AbiType::I64
            | Arm64AbiType::U64 | Arm64AbiType::Pointer =>
                Arm64AbiValue::Integer(result.as_long() as u64),
            Arm64AbiType::F32 => Arm64AbiValue::Float32(result.as_float()),
            Arm64AbiType::F64 => Arm64AbiValue::Float64(result.as_double()),
        };
        write_aapcs64_return(cpu, *return_type, result)
            .map_err(|error| format!("{} return marshalling failed: {:?}", name, error))
    }

    fn register_core_symbols(&mut self) {
        // --- liblog ---
        self.register("__android_log_print", |args| {
            // prio, tag, fmt, ...
            let prio = args.get(0).map(|v| v.as_int()).unwrap_or(4); // INFO
            Ok(Value::Int(prio))
        });

        self.register("__android_log_write", |args| {
            let prio = args.get(0).map(|v| v.as_int()).unwrap_or(4);
            Ok(Value::Int(prio))
        });

        // --- libm ---
        self.register_abi("sin", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Value::Double(x.sin()))
        }).expect("unique Bionic ABI registration");

        self.register_abi("cos", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Value::Double(x.cos()))
        }).expect("unique Bionic ABI registration");

        self.register_abi("tan", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Value::Double(x.tan()))
        }).expect("unique Bionic ABI registration");

        self.register_abi("sqrt", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Value::Double(x.sqrt()))
        }).expect("unique Bionic ABI registration");

        self.register_abi("atan2", &[Arm64AbiType::F64, Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let y = args.get(0).map(|v| v.as_double()).unwrap_or(0.0);
            let x = args.get(1).map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Value::Double(y.atan2(x)))
        }).expect("unique Bionic ABI registration");

        self.register_abi("pow", &[Arm64AbiType::F64, Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let base = args.get(0).map(|v| v.as_double()).unwrap_or(0.0);
            let exp = args.get(1).map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Value::Double(base.powf(exp)))
        }).expect("unique Bionic ABI registration");

        self.register_abi("floor", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Value::Double(x.floor()))
        }).expect("unique Bionic ABI registration");

        self.register_abi("ceil", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Value::Double(x.ceil()))
        }).expect("unique Bionic ABI registration");

        // --- libc memory ---
        // These functions operate only on Stride-owned guest allocations. A
        // bad pointer/range is an error; host process memory is never dereferenced.
        let memory = self.memory.clone();
        self.register("malloc", move |args| {
            let size = guest_length(args.first())?;
            let address = memory.lock().map_err(|_| "guest memory lock poisoned")?.allocate(size)?;
            Ok(Value::Long(address as i64))
        });
        let memory = self.memory.clone();
        self.register("calloc", move |args| {
            let count = guest_length(args.first())?;
            let size = guest_length(args.get(1))?;
            let total = count.checked_mul(size).ok_or("calloc size overflow")?;
            let address = memory.lock().map_err(|_| "guest memory lock poisoned")?.allocate(total)?;
            Ok(Value::Long(address as i64))
        });
        let memory = self.memory.clone();
        self.register("realloc", move |args| {
            let address = guest_pointer(args.first())?;
            let size = guest_length(args.get(1))?;
            let updated = memory.lock().map_err(|_| "guest memory lock poisoned")?.realloc(address, size)?;
            Ok(Value::Long(updated as i64))
        });
        let memory = self.memory.clone();
        self.register("free", move |args| {
            let address = guest_pointer(args.first())?;
            memory.lock().map_err(|_| "guest memory lock poisoned")?.free(address)?;
            Ok(Value::Int(0))
        });
        let memory = self.memory.clone();
        self.register("memset", move |args| {
            let address = guest_pointer(args.first())?;
            let byte = args.get(1).map(Value::as_int).unwrap_or(0) as u8;
            let length = guest_length(args.get(2))?;
            if length > GuestAddressSpace::MAX_ALLOCATION {
                return Err("memset length exceeds guest memory limit".into());
            }
            let mut data = Vec::new();
            data.try_reserve_exact(length).map_err(|_| "memset allocation failed")?;
            data.resize(length, byte);
            memory.lock().map_err(|_| "guest memory lock poisoned")?.write(address, &data)?;
            Ok(Value::Long(address as i64))
        });
        for name in ["memcpy", "memmove"] {
            let memory = self.memory.clone();
            self.register(name, move |args| {
                let destination = guest_pointer(args.first())?;
                let source = guest_pointer(args.get(1))?;
                let length = guest_length(args.get(2))?;
                let mut space = memory.lock().map_err(|_| "guest memory lock poisoned")?;
                let copied = space.read(source, length)?.to_vec();
                space.write(destination, &copied)?;
                Ok(Value::Long(destination as i64))
            });
        }
        let memory = self.memory.clone();
        self.register("memcmp", move |args| {
            let left = guest_pointer(args.first())?;
            let right = guest_pointer(args.get(1))?;
            let length = guest_length(args.get(2))?;
            let space = memory.lock().map_err(|_| "guest memory lock poisoned")?;
            let a = space.read(left, length)?;
            let b = space.read(right, length)?;
            let result = a.iter().zip(b).find_map(|(x, y)| (x != y).then_some(*x as i32 - *y as i32)).unwrap_or(0);
            Ok(Value::Int(result))
        });

        // --- libc strings ---
        let memory = self.memory.clone();
        self.register("strlen", move |args| {
            let address = guest_pointer(args.first())?;
            let bytes = memory.lock().map_err(|_| "guest memory lock poisoned")?.c_string(address)?;
            Ok(Value::Long(bytes.len() as i64))
        });
        for name in ["strcmp", "strncmp"] {
            let memory = self.memory.clone();
            self.register(name, move |args| {
                let left = guest_pointer(args.first())?;
                let right = guest_pointer(args.get(1))?;
                let limit = if name == "strncmp" { guest_length(args.get(2))? } else { GuestAddressSpace::MAX_C_STRING };
                let space = memory.lock().map_err(|_| "guest memory lock poisoned")?;
                let a = space.c_string(left)?;
                let b = space.c_string(right)?;
                let result = a.iter().copied().chain(std::iter::once(0))
                    .zip(b.iter().copied().chain(std::iter::once(0)))
                    .take(limit)
                    .find_map(|(x, y)| (x != y).then_some(x as i32 - y as i32))
                    .unwrap_or(0);
                Ok(Value::Int(result))
            });
        }
        for name in ["strcpy", "strncpy"] {
            let memory = self.memory.clone();
            self.register(name, move |args| {
                let destination = guest_pointer(args.first())?;
                let source = guest_pointer(args.get(1))?;
                let mut space = memory.lock().map_err(|_| "guest memory lock poisoned")?;
                let source_bytes = space.c_string(source)?;
                let limit = if name == "strncpy" { guest_length(args.get(2))? } else { source_bytes.len() + 1 };
                if limit > GuestAddressSpace::MAX_ALLOCATION {
                    return Err("string copy length exceeds guest memory limit".into());
                }
                let mut copied = source_bytes;
                if name == "strncpy" {
                    copied.truncate(limit);
                    copied.resize(limit, 0);
                } else {
                    copied.push(0);
                }
                space.write(destination, &copied)?;
                Ok(Value::Long(destination as i64))
            });
        }
        self.register("strcat", unsupported_symbol("strcat"));
        self.register("strchr", unsupported_symbol("strchr"));
        self.register("strstr", unsupported_symbol("strstr"));

        // --- libc stdio ---
        self.register("printf", unsupported_symbol("printf"));
        self.register("fprintf", unsupported_symbol("fprintf"));
        self.register("sprintf", unsupported_symbol("sprintf"));
        self.register("snprintf", unsupported_symbol("snprintf"));
        self.register("sscanf", unsupported_symbol("sscanf"));
        self.register("fopen", unsupported_symbol("fopen"));
        self.register("fclose", unsupported_symbol("fclose"));
        self.register("fread", unsupported_symbol("fread"));
        self.register("fwrite", unsupported_symbol("fwrite"));
        self.register("fseek", unsupported_symbol("fseek"));
        self.register("ftell", unsupported_symbol("ftell"));
        self.register("fflush", unsupported_symbol("fflush"));

        // --- libm extras ---
        self.register_abi("fabs", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Value::Double(x.abs()))
        }).expect("unique Bionic ABI registration");
        self.register_abi("fmod", &[Arm64AbiType::F64, Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.get(0).map(|v| v.as_double()).unwrap_or(0.0);
            let y = args.get(1).map(|v| v.as_double()).unwrap_or(1.0);
            Ok(Value::Double(x % y))
        }).expect("unique Bionic ABI registration");
        self.register_abi("log", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(1.0);
            Ok(Value::Double(x.ln()))
        }).expect("unique Bionic ABI registration");
        self.register_abi("log2", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(1.0);
            Ok(Value::Double(x.log2()))
        }).expect("unique Bionic ABI registration");
        self.register_abi("log10", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(1.0);
            Ok(Value::Double(x.log10()))
        }).expect("unique Bionic ABI registration");
        self.register_abi("exp", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Value::Double(x.exp()))
        }).expect("unique Bionic ABI registration");
        self.register_abi("asin", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Value::Double(x.asin()))
        }).expect("unique Bionic ABI registration");
        self.register_abi("acos", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Value::Double(x.acos()))
        }).expect("unique Bionic ABI registration");
        self.register_abi("atan", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Value::Double(x.atan()))
        }).expect("unique Bionic ABI registration");
        self.register_abi("round", &[Arm64AbiType::F64], Arm64AbiType::F64, |args| {
            let x = args.first().map(|v| v.as_double()).unwrap_or(0.0);
            Ok(Value::Double(x.round()))
        }).expect("unique Bionic ABI registration");

        // Single-precision libm entry points use the independent SIMD F32 class.
        self.register_abi("fabsf", &[Arm64AbiType::F32], Arm64AbiType::F32, |args| {
            let x = args.first().map(|v| v.as_float()).unwrap_or(0.0);
            Ok(Value::Float(x.abs()))
        }).expect("unique Bionic ABI registration");
        self.register_abi("roundf", &[Arm64AbiType::F32], Arm64AbiType::F32, |args| {
            let x = args.first().map(|v| v.as_float()).unwrap_or(0.0);
            Ok(Value::Float(x.round()))
        }).expect("unique Bionic ABI registration");
        self.register_abi("sinf", &[Arm64AbiType::F32], Arm64AbiType::F32, |args| {
            let x = args.first().map(|v| v.as_float()).unwrap_or(0.0);
            Ok(Value::Float(x.sin()))
        }).expect("unique Bionic ABI registration");
        self.register_abi("cosf", &[Arm64AbiType::F32], Arm64AbiType::F32, |args| {
            let x = args.first().map(|v| v.as_float()).unwrap_or(0.0);
            Ok(Value::Float(x.cos()))
        }).expect("unique Bionic ABI registration");
        self.register_abi("sqrtf", &[Arm64AbiType::F32], Arm64AbiType::F32, |args| {
            let x = args.first().map(|v| v.as_float()).unwrap_or(0.0);
            Ok(Value::Float(x.sqrt()))
        }).expect("unique Bionic ABI registration");

        // More single-precision libm. Rust's f32 methods are the correctly-rounded libm results.
        for (name, function) in [
            ("tanf", f32::tan as fn(f32) -> f32), ("logf", f32::ln), ("log10f", f32::log10),
            ("asinf", f32::asin), ("acosf", f32::acos), ("atanf", f32::atan),
            ("exp2f", f32::exp2), ("expf", f32::exp),
        ] {
            self.register_abi(name, &[Arm64AbiType::F32], Arm64AbiType::F32, move |args| {
                Ok(Value::Float(function(args.first().map(|v| v.as_float()).unwrap_or(0.0))))
            }).expect("unique Bionic ABI registration");
        }
        for (name, function) in [
            ("powf", f32::powf as fn(f32, f32) -> f32), ("atan2f", f32::atan2),
            ("fmodf", |x: f32, y: f32| x % y),
        ] {
            self.register_abi(name, &[Arm64AbiType::F32, Arm64AbiType::F32], Arm64AbiType::F32, move |args| {
                let x = args.first().map(|v| v.as_float()).unwrap_or(0.0);
                let y = args.get(1).map(|v| v.as_float()).unwrap_or(0.0);
                Ok(Value::Float(function(x, y)))
            }).expect("unique Bionic ABI registration");
        }

        // --- libc time ---

        self.register("nanosleep", unsupported_symbol("nanosleep"));
        self.register("usleep", unsupported_symbol("usleep"));

        // --- pthreads ---
        // Threading and synchronization require a guest-thread scheduler and
        // per-thread state. Returning success without creating/synchronizing a
        // thread can deadlock or corrupt native game state.
        for name in [
            "pthread_self", "pthread_create", "pthread_join", "pthread_detach",
            "pthread_mutex_init", "pthread_mutex_lock", "pthread_mutex_unlock",
            "pthread_mutex_destroy", "pthread_mutex_trylock", "pthread_cond_init",
            "pthread_cond_wait", "pthread_cond_signal", "pthread_cond_broadcast",
            "pthread_cond_destroy", "pthread_key_create", "pthread_getspecific",
            "pthread_setspecific", "pthread_once",
        ] {
            self.register(name, unsupported_symbol(match name {
                "pthread_self" => "pthread_self", "pthread_create" => "pthread_create",
                "pthread_join" => "pthread_join", "pthread_detach" => "pthread_detach",
                "pthread_mutex_init" => "pthread_mutex_init", "pthread_mutex_lock" => "pthread_mutex_lock",
                "pthread_mutex_unlock" => "pthread_mutex_unlock", "pthread_mutex_destroy" => "pthread_mutex_destroy",
                "pthread_mutex_trylock" => "pthread_mutex_trylock", "pthread_cond_init" => "pthread_cond_init",
                "pthread_cond_wait" => "pthread_cond_wait", "pthread_cond_signal" => "pthread_cond_signal",
                "pthread_cond_broadcast" => "pthread_cond_broadcast", "pthread_cond_destroy" => "pthread_cond_destroy",
                "pthread_key_create" => "pthread_key_create", "pthread_getspecific" => "pthread_getspecific",
                "pthread_setspecific" => "pthread_setspecific", _ => "pthread_once",
            }));
        }
        self.register("pthread_rwlock_init", unsupported_symbol("pthread_rwlock_init"));
        self.register("pthread_rwlock_rdlock", unsupported_symbol("pthread_rwlock_rdlock"));
        self.register("pthread_rwlock_wrlock", unsupported_symbol("pthread_rwlock_wrlock"));
        self.register("pthread_rwlock_unlock", unsupported_symbol("pthread_rwlock_unlock"));
        self.register("pthread_rwlock_destroy", unsupported_symbol("pthread_rwlock_destroy"));

        // --- libdl ---
        self.register("dlopen", unsupported_symbol("dlopen"));
        self.register("dlsym", unsupported_symbol("dlsym"));
        self.register("dlclose", unsupported_symbol("dlclose"));
        self.register("dlerror", unsupported_symbol("dlerror"));

        // --- libc misc ---
        self.register("exit", |_args| Err("Native library called exit()".into()));
        self.register("raise", unsupported_symbol("raise"));
        self.register("signal", unsupported_symbol("signal"));
        self.register("getpid", unsupported_symbol("getpid"));
        self.register("getenv", unsupported_symbol("getenv"));
        self.register("setenv", unsupported_symbol("setenv"));
        self.register("rand", unsupported_symbol("rand"));
        self.register("srand", unsupported_symbol("srand"));
        self.register("atoi", unsupported_symbol("atoi"));
        self.register("atof", unsupported_symbol("atof"));
        self.register("strtol", unsupported_symbol("strtol"));
        self.register("strtod", unsupported_symbol("strtod"));

        // --- NDK system properties and APIs not yet backed by guest state ---
        for name in [
            "__system_property_get", "__system_property_find",
            "AAssetDir_open", "AAssetDir_getNextFileName", "AAssetDir_close", "slCreateEngine",
        ] {
            self.register(name, unsupported_symbol(match name {
                "__system_property_get" => "__system_property_get",
                "__system_property_find" => "__system_property_find",
                "AAssetManager_fromJava" => "AAssetManager_fromJava",
                "AAssetManager_open" => "AAssetManager_open", "AAsset_read" => "AAsset_read",
                "AAsset_seek" => "AAsset_seek", "AAsset_getLength" => "AAsset_getLength",
                "AAsset_getLength64" => "AAsset_getLength64", "AAsset_getBuffer" => "AAsset_getBuffer", "AAsset_close" => "AAsset_close",
                "AAssetDir_open" => "AAssetDir_open",
                "AAssetDir_getNextFileName" => "AAssetDir_getNextFileName",
                "AAssetDir_close" => "AAssetDir_close", _ => "slCreateEngine",
            }));
        }
        self.register("android_get_device_api_level", |_args| Ok(Value::Int(33)));

        // --- abort ---
        self.register("abort", |_args| {
            Err("Native library called Bionic abort()".into())
        });

        // Keep unresolved function imports linkable only through explicit,
        // fail-closed guest thunks. These entries do not claim that the required
        // scheduler or process-startup semantics are implemented: invocation
        // returns a runtime error instead of a fabricated success value.
        self.register_abi("__libc_init",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer, Arm64AbiType::Pointer, Arm64AbiType::Pointer],
            Arm64AbiType::U64,
            |_| Err("__libc_init requires Android process-startup and structor orchestration".into()))
            .expect("static Bionic ABI table fits");
        self.register_abi("pthread_create",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer, Arm64AbiType::Pointer, Arm64AbiType::Pointer],
            Arm64AbiType::I32,
            |_| Err("pthread_create requires the guest-thread scheduler".into()))
            .expect("static Bionic ABI table fits");
        self.register_abi("pthread_join",
            &[Arm64AbiType::U64, Arm64AbiType::Pointer],
            Arm64AbiType::I32,
            |_| Err("pthread_join requires the guest-thread scheduler".into()))
            .expect("static Bionic ABI table fits");
        self.register_abi("pthread_detach",
            &[Arm64AbiType::U64],
            Arm64AbiType::I32,
            |_| Err("pthread_detach requires the guest-thread scheduler".into()))
            .expect("static Bionic ABI table fits");

        // These APIs receive pointers into the currently executing guest image.
        // Their guest thunks use GuestMemory, while the older managed-runtime
        // handlers above continue using the isolated BionicAddressSpace.
        self.register_guest_memory_abi("AAssetManager_fromJava",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer], Arm64AbiType::Pointer)
            .expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("AAssetManager_open",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer, Arm64AbiType::I32], Arm64AbiType::Pointer)
            .expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("AAsset_read",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer, Arm64AbiType::U64], Arm64AbiType::I64)
            .expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("AAsset_seek",
            &[Arm64AbiType::Pointer, Arm64AbiType::I64, Arm64AbiType::I32], Arm64AbiType::I64)
            .expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("AAsset_seek64",
            &[Arm64AbiType::Pointer, Arm64AbiType::I64, Arm64AbiType::I32], Arm64AbiType::I64)
            .expect("static Bionic ABI table fits");
        for name in ["AAsset_getLength", "AAsset_getLength64", "AAsset_getRemainingLength", "AAsset_getRemainingLength64"] {
            self.register_guest_memory_abi(name, &[Arm64AbiType::Pointer], Arm64AbiType::I64)
                .expect("static Bionic ABI table fits");
        }
        self.register_guest_memory_abi("AAsset_getBuffer",
            &[Arm64AbiType::Pointer], Arm64AbiType::Pointer)
            .expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("AAsset_close",
            &[Arm64AbiType::Pointer], Arm64AbiType::U64)
            .expect("static Bionic ABI table fits");

        self.register_guest_memory_abi("clock_gettime",
            &[Arm64AbiType::I32, Arm64AbiType::Pointer], Arm64AbiType::I32)
            .expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("gettimeofday",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer], Arm64AbiType::I32)
            .expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("time",
            &[Arm64AbiType::Pointer], Arm64AbiType::I64)
            .expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("strtod",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer], Arm64AbiType::F64)
            .expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("__system_property_get",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer], Arm64AbiType::I32)
            .expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("__android_log_print",
            &[Arm64AbiType::I32, Arm64AbiType::Pointer, Arm64AbiType::Pointer], Arm64AbiType::I32)
            .expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("__android_log_write",
            &[Arm64AbiType::I32, Arm64AbiType::Pointer, Arm64AbiType::Pointer], Arm64AbiType::I32)
            .expect("static Bionic ABI table fits");

        for (name, arguments, returns) in crate::printf::PRINTF_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static printf ABI table fits");
        }
        for (name, arguments, returns) in crate::libc_callback::CALLBACK_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static callback ABI table fits");
        }
        for (name, arguments, returns) in crate::libc_extra::EXTRA_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static libc extra ABI table fits");
        }
        for (name, arguments, returns) in crate::libc_stdio::STDIO_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static libc stdio ABI table fits");
        }
        for (name, arguments, returns) in crate::libc_posix::POSIX_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static libc posix ABI table fits");
        }
        for (name, arguments, returns) in crate::gles_api::GLES_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static GLES ABI table fits");
        }
        for (name, arguments, returns) in crate::libc_sys::SYS_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static libc sys ABI table fits");
        }
        for (name, arguments, returns) in crate::scanf::SCANF_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static scanf ABI table fits");
        }
        for (name, arguments, returns) in crate::libc_fs::LIBC_FS_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static libc fs ABI table fits");
        }
        for (name, arguments, returns) in crate::libc_shim::LIBC_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static libc ABI table fits");
        }

        for (name, arguments, returns) in crate::zlib::ZLIB_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static zlib ABI table fits");
        }
        for (name, arguments, returns) in crate::libc_more::MORE_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static libc more ABI table fits");
        }
        for (name, arguments, returns) in crate::egl_api::EGL_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static EGL ABI table fits");
        }
        for (name, arguments, returns) in crate::ndk_media::NDK_MEDIA_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static NDK media ABI table fits");
        }
        for (name, arguments, returns) in crate::opensl::SL_ABI {
            self.register_guest_memory_abi(name, arguments, *returns).expect("static OpenSL ABI table fits");
        }

        self.register_guest_memory_abi("__cxa_atexit",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer, Arm64AbiType::Pointer],
            Arm64AbiType::I32).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("__cxa_finalize",
            &[Arm64AbiType::Pointer], Arm64AbiType::U64).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("malloc",
            &[Arm64AbiType::U64], Arm64AbiType::Pointer).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("calloc",
            &[Arm64AbiType::U64, Arm64AbiType::U64], Arm64AbiType::Pointer).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("realloc",
            &[Arm64AbiType::Pointer, Arm64AbiType::U64], Arm64AbiType::Pointer).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("free",
            &[Arm64AbiType::Pointer], Arm64AbiType::U64).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("memset",
            &[Arm64AbiType::Pointer, Arm64AbiType::I32, Arm64AbiType::U64],
            Arm64AbiType::Pointer).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("memcpy",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer, Arm64AbiType::U64],
            Arm64AbiType::Pointer).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("memmove",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer, Arm64AbiType::U64],
            Arm64AbiType::Pointer).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("memcmp",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer, Arm64AbiType::U64],
            Arm64AbiType::I32).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("strlen",
            &[Arm64AbiType::Pointer],
            Arm64AbiType::U64).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("strnlen",
            &[Arm64AbiType::Pointer, Arm64AbiType::U64],
            Arm64AbiType::U64).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("strcpy",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer],
            Arm64AbiType::Pointer).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("strncpy",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer, Arm64AbiType::U64],
            Arm64AbiType::Pointer).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("strcat",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer],
            Arm64AbiType::Pointer).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("strcmp",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer],
            Arm64AbiType::I32).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("strncmp",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer, Arm64AbiType::U64],
            Arm64AbiType::I32).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("strchr",
            &[Arm64AbiType::Pointer, Arm64AbiType::I32],
            Arm64AbiType::Pointer).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("strrchr",
            &[Arm64AbiType::Pointer, Arm64AbiType::I32],
            Arm64AbiType::Pointer).expect("static Bionic ABI table fits");
        self.register_guest_memory_abi("strstr",
            &[Arm64AbiType::Pointer, Arm64AbiType::Pointer],
            Arm64AbiType::Pointer).expect("static Bionic ABI table fits");
    }
}

/// A loaded Android shared library module.
#[derive(Debug, Clone)]
pub struct PlannedNativeRelocation {
    pub relocation: Relocation,
    /// Offset of r_offset inside the materialized image. None is reserved for
    /// architecture-specific NONE relocations, which do not write memory.
    pub image_offset: Option<u64>,
}

/// A loaded Android shared library module.
#[derive(Debug)]
pub struct LoadedNativeModule {
    pub name: String,
    pub architecture: ElfArchitecture,
    pub plan: NativeImagePlan,
    /// Zero-filled guest image with PT_LOAD file bytes copied into place.
    /// This is not executable host memory and is not invoked directly.
    pub mapped_image: Vec<u8>,
    pub relocations: Vec<PlannedNativeRelocation>,
    pub dynamic_symbols: Vec<DynamicSymbol>,
    pub load_bias: u64,
    pub exported_symbols: HashMap<String, u64>,
    pub needed_libraries: Vec<String>,
    /// Preserved DT_* values needed for native constructor execution.
    pub dynamic_tags: Vec<(i64, u64)>,
    pub has_jni_onload: bool,
    pub jni_onload_address: Option<u64>,
    /// PT_TLS template location inside `mapped_image` (None when the module has no TLS section).
    pub tls_template: Option<TlsTemplate>,
    /// STT_TLS symbols defined by this module: name -> st_value (offset within the TLS template).
    pub tls_symbols: HashMap<String, u64>,
}

const ELF_SHN_ABS: u16 = 0xfff1;
const ELF_SHN_COMMON: u16 = 0xfff2;

/// Convert a defined dynamic symbol to its guest address. SHN_ABS is already
/// absolute; SHN_COMMON needs allocated storage and deliberately has no address
/// until a real common-block allocator exists.
fn defined_symbol_address(load_bias: u64, symbol: &DynamicSymbol) -> Option<u64> {
    match symbol.section_index {
        0 => None,
        ELF_SHN_ABS => Some(symbol.value),
        ELF_SHN_COMMON => None,
        _ => load_bias.checked_add(symbol.value),
    }
}

/// Native shared library linker coordinating ELF loading and symbol resolution.
pub struct NativeLinker {
    pub bionic: BionicEnvironment,
    pub modules: HashMap<String, LoadedNativeModule>,
    pub loaded_order: Vec<String>,
    /// Guest addresses of per-module SVC thunks for typed Bionic ABI symbols.
    bionic_thunks: HashMap<(String, String), u64>,
    /// Shared libc data symbols (`__sF`, `_ctype_`...), allocated once in the first loaded image.
    data_symbols: HashMap<String, u64>,
    /// Per-module guest address of the 2-instruction TLSDESC resolver thunk
    /// (`ldr x0,[x0,#8]; ret`, bionic's `__tlsdesc_static` semantics).
    pub tlsdesc_resolvers: HashMap<String, u64>,
    /// Process-wide static TLS layout: module -> (tls module id, block offset from
    /// region start, block size). Computed once in apply_relocations.
    pub tls_layout: HashMap<String, (u64, u64, u64)>,
    /// Total bytes of all module TLS blocks (the negative-offset area below TP).
    pub tls_total_size: u64,
    /// Set once the shared guest process has been built and this linker's
    /// per-module staging buffers were dropped; any later use of a staging
    /// image fails with a clear error instead of a confusing size mismatch.
    pub staging_images_released: bool,
    next_guest_base: u64,
}

impl Default for NativeLinker {
    fn default() -> Self {
        Self::new()
    }
}

/// System libraries whose imports are satisfied by the Bionic shim rather than by a loaded ELF.
/// Listing a library here only stops it from being reported as an unloaded dependency; every
/// individual import is still checked by relocation, so a symbol the shim lacks stays a blocker.
const SHIM_PROVIDED_LIBRARIES: &[&str] = &[
    "libc.so", "libm.so", "libdl.so", "liblog.so", "libz.so", "libstdc++.so", "libandroid.so",
    "libGLESv1_CM.so", "libGLESv2.so", "libGLESv3.so", "libEGL.so", "libOpenSLES.so", "libjnigraphics.so",
    "libmediandk.so",
];

fn is_system_library_provided_by_shim(soname: &str) -> bool {
    SHIM_PROVIDED_LIBRARIES.contains(&soname)
}

impl NativeLinker {
    pub fn new() -> Self {
        Self {
            bionic: BionicEnvironment::new(),
            modules: HashMap::new(),
            loaded_order: Vec::new(),
            bionic_thunks: HashMap::new(),
            data_symbols: HashMap::new(),
            tlsdesc_resolvers: HashMap::new(),
            tls_layout: HashMap::new(),
            tls_total_size: 0,
            staging_images_released: false,
            next_guest_base: 0x0000_7000_0000_0000,
        }
    }

    /// Inspects and links an ELF shared library binary into the native environment.
    pub fn load_library(&mut self, soname: &str, elf_bytes: &[u8]) -> Result<&LoadedNativeModule, String> {
        if self.modules.contains_key(soname) {
            return Err(format!("Native library {} is already loaded in this process", soname));
        }
        let elf_info = inspect_elf(elf_bytes)
            .map_err(|e| format!("ELF inspection failed for {}: {:?}", soname, e))?;
        if elf_info.identity.class != ElfClass::Elf64
            || elf_info.identity.architecture != ElfArchitecture::Aarch64
            || elf_info.byte_order != ElfByteOrder::Little {
            return Err(format!(
                "{} is not a little-endian ELF64 AArch64 library (found {:?}/{:?}/{:?})",
                soname, elf_info.identity.class, elf_info.identity.architecture, elf_info.byte_order
            ));
        }

        let unbased_plan = plan_native_image(&elf_info, 0)
            .map_err(|e| format!("Native image planning failed for {}: {:?}", soname, e))?;
        let guest_base = self.next_guest_base;
        let load_bias = guest_base.checked_sub(unbased_plan.image_virtual_start)
            .ok_or_else(|| format!("Cannot allocate guest address range for {}", soname))?;
        let mut plan = plan_native_image(&elf_info, load_bias)
            .map_err(|e| format!("Native image planning failed for {}: {:?}", soname, e))?;
        let mut mapped_image = materialize_native_image(elf_bytes, &plan)
            .map_err(|e| format!("Native image materialization failed for {}: {:?}", soname, e))?;
        let tls_template = plan.tls_template;

        // Each typed Bionic ABI symbol receives a real guest-side AArch64
        // entrypoint: SVC #runtime_id; RET. The thunk bytes occupy a dedicated
        // RX segment appended to the guest image, never host executable memory.
        // Modules with a PT_TLS template also get a TLSDESC resolver thunk:
        // `ldr x0,[x0,#8]; ret` - bionic's __tlsdesc_static equivalent, which
        // returns the descriptor's value word. It is real guest code.
        let mut module_thunks: HashMap<String, u64> = HashMap::new();
        let mut abi_symbols: Vec<(String, u16)> = self.bionic.abi_call_names
            .iter().map(|(name, id)| (name.clone(), *id)).collect();
        abi_symbols.sort_by(|left, right| left.0.cmp(&right.0));
        let needs_tlsdesc_thunk = tls_template.is_some();
        if !abi_symbols.is_empty() || needs_tlsdesc_thunk {
            let mut thunk_bytes = abi_symbols.len().checked_mul(8)
                .ok_or_else(|| format!("Bionic thunk table size overflow for {}", soname))?;
            if needs_tlsdesc_thunk {
                thunk_bytes = thunk_bytes.checked_add(8)
                    .ok_or_else(|| format!("Bionic thunk table size overflow for {}", soname))?;
            }
            let page_size = usize::try_from(IOS_PAGE_SIZE)
                .map_err(|_| format!("Invalid guest page size while loading {}", soname))?;
            let thunk_region_size = thunk_bytes.checked_add(page_size - 1)
                .map(|value| value / page_size * page_size)
                .ok_or_else(|| format!("Bionic thunk page size overflow for {}", soname))?;
            let old_image_size = usize::try_from(plan.image_size)
                .map_err(|_| format!("Native image size overflow for {}", soname))?;
            let new_image_size = old_image_size.checked_add(thunk_region_size)
                .ok_or_else(|| format!("Native image plus Bionic thunks overflow for {}", soname))?;
            if u64::try_from(new_image_size)
                .map_err(|_| format!("Native image size overflow for {}", soname))? > MAX_NATIVE_IMAGE_BYTES {
                return Err(format!("Native image plus Bionic thunks exceeds the guest image limit for {}", soname));
            }
            mapped_image.try_reserve_exact(thunk_region_size)
                .map_err(|_| format!("Could not reserve Bionic thunk page for {}", soname))?;
            mapped_image.resize(new_image_size, 0);

            let thunk_guest_base = guest_base.checked_add(old_image_size as u64)
                .ok_or_else(|| format!("Bionic thunk guest address overflow for {}", soname))?;
            for (index, (symbol_name, call_id)) in abi_symbols.iter().enumerate() {
                let offset = old_image_size + index * 8;
                let svc = 0xD400_0001u32 | ((*call_id as u32) << 5);
                mapped_image[offset..offset + 4].copy_from_slice(&svc.to_le_bytes());
                mapped_image[offset + 4..offset + 8].copy_from_slice(&0xD65F_03C0u32.to_le_bytes());
                let address = thunk_guest_base.checked_add((index * 8) as u64)
                    .ok_or_else(|| format!("Bionic thunk address overflow for {}", soname))?;
                module_thunks.insert(symbol_name.clone(), address);
            }
            if needs_tlsdesc_thunk {
                let offset = old_image_size + abi_symbols.len() * 8;
                // ldr x0, [x0, #8]; ret - the TLSDESC "return descriptor value" resolver.
                mapped_image[offset..offset + 4].copy_from_slice(&0xF940_0800u32.to_le_bytes());
                mapped_image[offset + 4..offset + 8].copy_from_slice(&0xD65F_03C0u32.to_le_bytes());
                let address = thunk_guest_base.checked_add((abi_symbols.len() * 8) as u64)
                    .ok_or_else(|| format!("TLSDESC thunk address overflow for {}", soname))?;
                self.tlsdesc_resolvers.insert(soname.to_string(), address);
            }

            plan.segment_copies.push(SegmentCopy {
                file_offset: 0,
                image_offset: old_image_size as u64,
                file_size: 0,
                memory_size: thunk_region_size as u64,
                protection: PageProtection { readable: true, writable: false, executable: true },
            });
            plan.pages.push(PlannedPage {
                image_offset: old_image_size as u64,
                protection: PageProtection { readable: true, writable: false, executable: true },
            });
            plan.image_size = new_image_size as u64;
        }

        // One shared, writable data region for libc data symbols lives in the first loaded image.
        let mut new_data_symbols: HashMap<String, u64> = HashMap::new();
        if self.data_symbols.is_empty() {
            let page_size = usize::try_from(IOS_PAGE_SIZE)
                .map_err(|_| format!("Invalid guest page size while loading {}", soname))?;
            let old_image_size = usize::try_from(plan.image_size)
                .map_err(|_| format!("Native image size overflow for {}", soname))?;
            let region = crate::libc_data::build(guest_base + old_image_size as u64);
            let region_size = region.bytes.len().checked_add(page_size - 1)
                .map(|value| value / page_size * page_size)
                .ok_or_else(|| format!("libc data region size overflow for {}", soname))?;
            let new_image_size = old_image_size.checked_add(region_size)
                .ok_or_else(|| format!("Native image plus libc data overflow for {}", soname))?;
            if new_image_size as u64 > MAX_NATIVE_IMAGE_BYTES {
                return Err(format!("Native image plus libc data exceeds the guest image limit for {}", soname));
            }
            mapped_image.resize(new_image_size, 0);
            mapped_image[old_image_size..old_image_size + region.bytes.len()].copy_from_slice(&region.bytes);
            plan.segment_copies.push(SegmentCopy {
                file_offset: 0,
                image_offset: old_image_size as u64,
                file_size: 0,
                memory_size: region_size as u64,
                protection: PageProtection { readable: true, writable: true, executable: false },
            });
            plan.pages.push(PlannedPage {
                image_offset: old_image_size as u64,
                protection: PageProtection { readable: true, writable: true, executable: false },
            });
            plan.image_size = new_image_size as u64;
            new_data_symbols = region.symbols;
        }

        let next_base = guest_base.checked_add(plan.image_size)
            .and_then(|v| v.checked_add(0x1_0000))
            .and_then(|v| v.checked_add(0xffff).map(|sum| sum & !0xffff))
            .ok_or_else(|| format!("Guest address space exhausted while loading {}", soname))?;

        // Keep address allocation transactional: malformed dynamic metadata or
        // relocation records must not consume guest address space when the module
        // is rejected before registration.
        let mut exported_symbols = HashMap::new();
        let mut has_jni_onload = false;
        let mut jni_onload_address = None;

        let dynamic_info = inspect_elf_dynamic(elf_bytes, &elf_info)
            .map_err(|error| format!("ELF dynamic inspection failed for {}: {:?}", soname, error))?;

        let dynamic_tags = dynamic_info.dynamic_tags.clone();
        let needed_libraries = dynamic_info.needed_libraries;
        let dynamic_symbols = dynamic_info.symbols.clone();
        let mut relocations = Vec::with_capacity(dynamic_info.relocations.len());
        for relocation in dynamic_info.relocations {
            let image_offset = if relocation.relocation_type == 0 {
                None
            } else {
                let belongs_to_load_segment = elf_info.segments.iter().any(|segment| {
                    segment.virtual_address.checked_add(segment.memory_size)
                        .map(|end| relocation.offset >= segment.virtual_address && relocation.offset < end)
                        .unwrap_or(false)
                });
                if !belongs_to_load_segment {
                    return Err(format!(
                        "Relocation target {:#x} in {} is outside every PT_LOAD segment",
                        relocation.offset, soname
                    ));
                }
                let offset = relocation.offset.checked_sub(plan.image_virtual_start)
                    .filter(|value| *value < plan.image_size)
                    .ok_or_else(|| format!(
                        "Relocation target {:#x} in {} is outside its mapped image",
                        relocation.offset, soname
                    ))?;
                let width = match (plan.architecture, relocation.relocation_type) {
                    (ElfArchitecture::Aarch64, 1027 | 257 | 1025 | 1026 | 260 | 1028 | 1029 | 1030) => Some(8u64),
                    (ElfArchitecture::Aarch64, 1031) => Some(16),
                    (ElfArchitecture::Aarch64, 258 | 261) => Some(4),
                    (ElfArchitecture::Aarch64, 259 | 262) => Some(2),
                    (ElfArchitecture::Arm, 23) => Some(4),
                    (ElfArchitecture::Arm, 2 | 21 | 22) => Some(4),
                    _ => None,
                };
                if let Some(width) = width {
                    let write_end = offset.checked_add(width)
                        .ok_or_else(|| format!("Relocation write overflow in {}", soname))?;
                    let in_writable_segment = plan.segment_copies.iter().any(|segment| {
                        segment.protection.writable
                            && segment.image_offset.checked_add(segment.memory_size)
                                .map(|segment_end| offset >= segment.image_offset && write_end <= segment_end)
                                .unwrap_or(false)
                    });
                    if !in_writable_segment {
                        return Err(format!(
                            "Relocation write at {:#x} in {} is outside a writable PT_LOAD segment",
                            relocation.offset, soname
                        ));
                    }
                    let first_page = (offset / IOS_PAGE_SIZE) * IOS_PAGE_SIZE;
                    let last_page = ((write_end - 1) / IOS_PAGE_SIZE) * IOS_PAGE_SIZE;
                    let mut page_offset = first_page;
                    loop {
                        let writable = plan.pages.iter().any(|page| page.image_offset == page_offset && page.protection.writable);
                        if !writable {
                            return Err(format!("Relocation target {:#x} in {} touches a non-writable ELF page", relocation.offset, soname));
                        }
                        if page_offset == last_page { break; }
                        page_offset = page_offset.checked_add(IOS_PAGE_SIZE)
                            .ok_or_else(|| format!("Relocation page overflow in {}", soname))?;
                    }
                }
                Some(offset)
            };
            relocations.push(PlannedNativeRelocation { relocation, image_offset });
        }

        let mut tls_symbols: HashMap<String, u64> = HashMap::new();
        for symbol in &dynamic_info.symbols {
            // STT_TLS: st_value is an offset within the module's PT_TLS template,
            // never a guest address. Keep them out of exported_symbols.
            if symbol.symbol_type == 6 && symbol.section_index != 0 && !symbol.name.is_empty() {
                tls_symbols.insert(symbol.name.clone(), symbol.value);
            }
        }
        for symbol in dynamic_info.symbols {
            if !symbol.name.is_empty() && symbol.section_index != 0 && symbol.section_index != ELF_SHN_COMMON
                && symbol.binding != 0 && symbol.symbol_type != 6 {
                let address = defined_symbol_address(load_bias, &symbol);
                if symbol.name == "JNI_OnLoad" {
                    has_jni_onload = address.is_some();
                    jni_onload_address = address;
                }
                if let Some(address) = address {
                    exported_symbols.insert(symbol.name, address);
                }
            }
        }

        let module = LoadedNativeModule {
            name: soname.to_string(),
            architecture: plan.architecture,
            plan,
            mapped_image,
            relocations,
            dynamic_symbols,
            load_bias,
            exported_symbols,
            needed_libraries,
            dynamic_tags,
            has_jni_onload,
            jni_onload_address,
            tls_template,
            tls_symbols,
        };

        if !new_data_symbols.is_empty() {
            if let (Some(base), Ok(mut libc)) = (new_data_symbols.get("__sF").copied(), self.bionic.libc.lock()) {
                libc.stdio.std_base = base;
            }
            self.data_symbols = new_data_symbols;
        }
        if let Ok(mut libc) = self.bionic.libc.lock() {
            for (name, address) in &module_thunks {
                if name.starts_with("stride_sl_") || name == "slCreateEngine" {
                    libc.sl.thunks.entry(name.clone()).or_insert(*address);
                }
            }
        }
        self.bionic_thunks.extend(module_thunks.into_iter().map(|(name, address)| ((soname.to_owned(), name), address)));
        self.modules.insert(soname.to_string(), module);
        self.next_guest_base = next_base;
        if !self.loaded_order.contains(&soname.to_string()) {
            self.loaded_order.push(soname.to_string());
        }

        Ok(self.modules.get(soname).unwrap())
    }

    /// Sum of all per-module staging image sizes currently held by this linker.
    /// These buffers are the host-side copy that doubles native memory until
    /// the shared guest process has been built.
    pub fn staging_bytes(&self) -> u64 {
        self.modules.values()
            .map(|module| module.mapped_image.len() as u64)
            .try_fold(0u64, |total, bytes| total.checked_add(bytes))
            .unwrap_or(u64::MAX)
    }

    /// Drop every per-module staging image buffer after the shared guest
    /// process has been built (the process memory owns the mapped bytes by
    /// then). This halves the runtime's native-image residency on iOS, where
    /// a duplicate 80 MiB module copy is what gets Stride killed by jetsam.
    /// Rebuilding the shared process afterwards fails closed: call this only
    /// when the process build succeeded.
    pub fn release_staging_images(&mut self) -> u64 {
        let mut released = 0u64;
        for module in self.modules.values_mut() {
            released = released.saturating_add(module.mapped_image.len() as u64);
            module.mapped_image = Vec::new();
        }
        self.staging_images_released = true;
        released
    }

    /// Resolves an undefined symbol through the requester's DT_NEEDED closure first,
    /// preserving dependency order, then through the process-wide loaded-module scope.
    fn resolve_dependency_symbol(&self, requester: &str, symbol_name: &str) -> Option<u64> {
        let root = self.modules.get(requester)?;
        let mut pending: Vec<String> = root.needed_libraries.iter().rev().cloned().collect();
        let mut visited = HashSet::new();

        while let Some(name) = pending.pop() {
            if !visited.insert(name.clone()) {
                continue;
            }
            if let Some(module) = self.modules.get(&name) {
                if let Some(address) = module.exported_symbols.get(symbol_name) {
                    return Some(*address);
                }
                let _ = module.tls_symbols.get(symbol_name); // TLS offsets are never plain addresses.
                for dependency in module.needed_libraries.iter().rev() {
                    pending.push(dependency.clone());
                }
            }
        }

        // Android's global linker scope can expose already-loaded global modules
        // outside the direct dependency closure. Keep this deterministic.
        for name in &self.loaded_order {
            if name == requester || visited.contains(name) {
                continue;
            }
            if let Some(address) = self.modules.get(name)
                .and_then(|module| module.exported_symbols.get(symbol_name)) {
                return Some(*address);
            }
        }

        // Only explicitly typed ABI registrations are callable guest symbols.
        // A Rust closure without a guest entrypoint must remain unresolved.
        self.bionic_thunks.get(&(requester.to_owned(), symbol_name.to_owned())).copied()
            .or_else(|| self.data_symbols.get(symbol_name).copied())
    }

    /// Applies supported ARM/AArch64 relocations transactionally per module.
    /// If any relocation in a module cannot be resolved, none of that module's
    /// staged relocation writes are committed.
    pub fn apply_relocations(&mut self) -> Vec<String> {
        let mut issues = Vec::new();
        let order = self.loaded_order.clone();

        // Compute the process-wide static TLS layout once: one block per module
        // with a PT_TLS template, in load order, at each template's alignment.
        // Every thread's TP sits tls_total_size bytes above its block region, so
        // all modules' variables share one set of TP-relative offsets.
        if self.tls_layout.is_empty() && self.modules.values().any(|module| module.tls_template.is_some()) {
            let mut cursor: u64 = 0;
            let mut next_tls_id: u64 = 1;
            for name in &order {
                let Some(module) = self.modules.get(name) else { continue };
                let Some(template) = module.tls_template else { continue };
                let alignment = template.alignment.max(1);
                let aligned_start = match cursor.checked_add(alignment - 1).map(|v| v & !(alignment - 1)) {
                    Some(value) => value,
                    None => {
                        issues.push(format!("{}: TLS layout offset overflow while placing module TLS block", name));
                        continue;
                    }
                };
                let block_size = match template.memory_size.checked_add(15).map(|v| v & !15) {
                    Some(value) => value,
                    None => {
                        issues.push(format!("{}: TLS block size overflow", name));
                        continue;
                    }
                };
                self.tls_layout.insert(name.clone(), (next_tls_id, aligned_start, block_size));
                next_tls_id = match next_tls_id.checked_add(1) {
                    Some(value) => value,
                    None => {
                        issues.push(format!("{}: TLS module ID space exhausted", name));
                        continue;
                    }
                };
                cursor = match aligned_start.checked_add(block_size) {
                    Some(value) => value,
                    None => {
                        issues.push(format!("{}: TLS layout total size overflow", name));
                        continue;
                    }
                };
            }
            self.tls_total_size = cursor;
        }

        for soname in &order {
            let soname: &str = soname.as_str();
            let Some(snapshot) = self.modules.get(soname) else { continue };
            let architecture = snapshot.architecture;
            let base = snapshot.load_bias;
            let relocations = snapshot.relocations.clone();
            let symbols = snapshot.dynamic_symbols.clone();
            let mut patches: Vec<(usize, Vec<u8>)> = Vec::with_capacity(relocations.len());
            let mut module_issues = Vec::new();

            for planned in relocations {
                let Some(offset) = planned.image_offset else { continue };
                let kind = planned.relocation.relocation_type;
                let relocation_context = format!(
                    "relocation type {} ({:?}) at {:#x}, symbol index {}, addend {:?}",
                    kind,
                    planned.relocation.kind,
                    planned.relocation.offset,
                    planned.relocation.symbol_index,
                    planned.relocation.addend
                );
                if architecture == ElfArchitecture::Aarch64 && matches!(kind, 1028 | 1029 | 1030 | 1031) {
                    // AArch64 TLS relocations produce static-TLS offsets, not
                    // guest addresses; they are resolved from the owning module's
                    // PT_TLS placement and never fall back to zero.
                    let tls_width = if kind == 1031 { 8usize + 8 } else { 8 };
                    let Ok(start) = usize::try_from(offset) else {
                        module_issues.push(format!("{}: TLS relocation offset conversion overflow ({})", soname, relocation_context));
                        continue;
                    };
                    let image_len = self.modules.get(soname).map(|module| module.mapped_image.len()).unwrap_or(0);
                    let Some(_write_end) = start.checked_add(tls_width).filter(|end| *end <= image_len) else {
                        module_issues.push(format!("{}: TLS relocation target {:#x} is outside image ({})", soname, offset, relocation_context));
                        continue;
                    };
                    let (defining_module, tls_symbol_value) = if planned.relocation.symbol_index == 0 {
                        (soname.to_string(), 0u64)
                    } else {
                        let Some(symbol) = symbols.get(planned.relocation.symbol_index as usize) else {
                            module_issues.push(format!(
                                "{}: missing TLS relocation symbol index {} ({})",
                                soname, planned.relocation.symbol_index, relocation_context
                            ));
                            continue;
                        };
                        if symbol.symbol_type != 6 {
                            module_issues.push(format!(
                                "{}: TLS relocation references non-TLS symbol {} ({})",
                                soname, symbol.name, relocation_context
                            ));
                            continue;
                        }
                        if symbol.section_index != 0 {
                            (soname.to_string(), symbol.value)
                        } else {
                            let mut defining: Option<(String, u64)> = None;
                            for other in &order {
                                if other.as_str() == soname { continue }
                                if let Some(module) = self.modules.get(other) {
                                    if let Some(value) = module.tls_symbols.get(&symbol.name) {
                                        defining = Some((other.clone(), *value));
                                        break;
                                    }
                                }
                            }
                            match defining {
                                Some((module, value)) => (module, value),
                                None => {
                                    module_issues.push(format!(
                                        "{}: TLS relocation symbol {} is not defined by any loaded module ({})",
                                        soname, symbol.name, relocation_context
                                    ));
                                    continue;
                                }
                            }
                        }
                    };
                    let Some(&(tls_id, block_offset, _block_size)) = self.tls_layout.get(&defining_module) else {
                        module_issues.push(format!(
                            "{}: TLS relocation references module {} which has no PT_TLS template ({})",
                            soname, defining_module, relocation_context
                        ));
                        continue;
                    };
                    let tls_addend: i128 = match planned.relocation.addend {
                        Some(explicit) => explicit as i128,
                        None => {
                            // AArch64 TLS relocs are RELA; a missing addend means zero.
                            0
                        }
                    };
                    let tp_offset = block_offset as i128 + tls_symbol_value as i128
                        + tls_addend - self.tls_total_size as i128;
                    let patch: Vec<u8> = if kind == 1031 {
                        // The resolver thunk is module-independent; use this module's
                        // first, or the first available one deterministically.
                        let resolver = self.tlsdesc_resolvers.get(soname).copied()
                            .or_else(|| order.iter().find_map(|name| self.tlsdesc_resolvers.get(name).copied()));
                        let Some(resolver) = resolver else {
                            module_issues.push(format!(
                                "{}: TLSDESC relocation has no guest resolver thunk ({})",
                                soname, relocation_context
                            ));
                            continue;
                        };
                        let mut bytes = Vec::with_capacity(16);
                        bytes.extend_from_slice(&resolver.to_le_bytes());
                        bytes.extend_from_slice(&(tp_offset as u64).to_le_bytes());
                        bytes
                    } else {
                        let value: u64 = match kind {
                            1028 => tls_id,
                            1029 => (tls_symbol_value as i128 + tls_addend) as u64,
                            _ => tp_offset as u64,
                        };
                        value.to_le_bytes().to_vec()
                    };
                    patches.push((start, patch));
                    continue;
                }

                let (width, relative, pc_relative) = match architecture {
                    ElfArchitecture::Aarch64 => match kind {
                        1027 => (8usize, true, false), // R_AARCH64_RELATIVE
                        257 | 1025 | 1026 => (8, false, false), // ABS64, GLOB_DAT, JUMP_SLOT
                        258 => (4, false, false), // ABS32
                        259 => (2, false, false), // ABS16
                        260 => (8, false, true), // PREL64
                        261 => (4, false, true), // PREL32
                        262 => (2, false, true), // PREL16
                        _ => {
                            module_issues.push(format!("{}: unsupported AArch64 {}", soname, relocation_context));
                            continue;
                        }
                    },
                    ElfArchitecture::Arm => match kind {
                        23 => (4usize, true, false), // R_ARM_RELATIVE
                        2 | 21 | 22 => (4, false, false), // ABS32, GLOB_DAT, JUMP_SLOT
                        _ => {
                            module_issues.push(format!("{}: unsupported ARM {}", soname, relocation_context));
                            continue;
                        }
                    },
                    other => {
                        module_issues.push(format!("{}: unsupported ELF architecture {:?} for {}", soname, other, relocation_context));
                        continue;
                    }
                };

                let Ok(start) = usize::try_from(offset) else {
                    module_issues.push(format!("{}: relocation offset conversion overflow", soname));
                    continue;
                };
                let Some(end) = start.checked_add(width) else {
                    module_issues.push(format!("{}: relocation target range overflow", soname));
                    continue;
                };
                let Some(image_len) = self.modules.get(soname).map(|module| module.mapped_image.len()) else {
                    module_issues.push(format!("{}: module disappeared during relocation", soname));
                    continue;
                };
                if end > image_len {
                    module_issues.push(format!("{}: relocation target {:#x} is outside image", soname, offset));
                    continue;
                }

                let addend = if let Some(explicit) = planned.relocation.addend {
                    explicit
                } else {
                    let image = &self.modules.get(soname).unwrap().mapped_image;
                    match width {
                        8 => i64::from_le_bytes(image[start..end].try_into().unwrap()),
                        4 => i32::from_le_bytes(image[start..end].try_into().unwrap()) as i64,
                        2 => i16::from_le_bytes(image[start..end].try_into().unwrap()) as i64,
                        _ => unreachable!(),
                    }
                };

                let symbol_address = if relative {
                    Some(base)
                } else {
                    let Some(symbol) = symbols.get(planned.relocation.symbol_index as usize) else {
                        module_issues.push(format!(
                            "{}: missing relocation symbol index {} for {}",
                            soname, planned.relocation.symbol_index, relocation_context
                        ));
                        continue;
                    };
                    if symbol.section_index == ELF_SHN_COMMON {
                        // SHN_COMMON requires common-block allocation/alignment, not load-bias math.
                        module_issues.push(format!(
                            "{}: unsupported SHN_COMMON symbol {} (size {}, alignment/value {:#x})",
                            soname, symbol.name, symbol.size, symbol.value
                        ));
                        None
                    } else if symbol.section_index != 0 {
                        defined_symbol_address(base, symbol)
                    } else {
                        // Weak undefined symbols still participate in normal ELF lookup.
                        // Only use the ABI-mandated zero fallback after dependency/global lookup fails.
                        self.resolve_dependency_symbol(&soname, &symbol.name)
                            .or_else(|| {
                                if symbol.binding == 2 && self.bionic.resolve_symbol(&symbol.name).is_none() {
                                    Some(0)
                                } else {
                                    None
                                }
                            })
                    }
                };

                let Some(symbol_address) = symbol_address else {
                    let symbol_name = symbols.get(planned.relocation.symbol_index as usize)
                        .map(|symbol| symbol.name.as_str()).unwrap_or("<invalid>");
                    if self.bionic.resolve_symbol(symbol_name).is_some() {
                        module_issues.push(format!(
                            "{}: Bionic builtin {} has a host handler but no guest ABI thunk/address ({})",
                            soname, symbol_name, relocation_context
                        ));
                    } else {
                        module_issues.push(format!(
                            "{}: unresolved relocation symbol {} ({})",
                            soname, symbol_name, relocation_context
                        ));
                    }
                    continue;
                };

                let value = if relative {
                    base as i128 + addend as i128
                } else if pc_relative {
                    symbol_address as i128 + addend as i128
                        - (base as i128 + planned.relocation.offset as i128)
                } else if matches!((architecture, kind),
                    (ElfArchitecture::Aarch64, 1025 | 1026) | (ElfArchitecture::Arm, 21 | 22))
                {
                    // GLOB_DAT and JUMP_SLOT use S, not S+A. Applying a RELA addend
                    // corrupts function pointers and can branch into low unmapped memory.
                    symbol_address as i128
                } else {
                    symbol_address as i128 + addend as i128
                };
                let in_range = if pc_relative {
                    match width {
                        8 => value >= i64::MIN as i128 && value <= i64::MAX as i128,
                        4 => value >= i32::MIN as i128 && value <= i32::MAX as i128,
                        2 => value >= i16::MIN as i128 && value <= i16::MAX as i128,
                        _ => false,
                    }
                } else {
                    match width {
                        8 => value >= 0 && value <= u64::MAX as i128,
                        4 => value >= 0 && value <= u32::MAX as i128,
                        2 => value >= 0 && value <= u16::MAX as i128,
                        _ => false,
                    }
                };
                if !in_range {
                    module_issues.push(format!(
                        "{}: relocation result overflow for {}",
                        soname, relocation_context
                    ));
                    continue;
                }

                let patch = match width {
                    8 => (value as u64).to_le_bytes().to_vec(),
                    4 => (value as u32).to_le_bytes().to_vec(),
                    2 => (value as u16).to_le_bytes().to_vec(),
                    _ => unreachable!(),
                };
                patches.push((start, patch));
            }

            module_issues.sort();
            module_issues.dedup();

            if !module_issues.is_empty() {
                // Preserve the original image on any unresolved/unsupported entry.
                issues.extend(module_issues);
                continue;
            }

            if let Some(module) = self.modules.get_mut(soname) {
                for (start, patch) in patches {
                    let end = start + patch.len();
                    module.mapped_image[start..end].copy_from_slice(&patch);
                }
            }
        }
        issues
    }

    /// Return the loaded dependency closure in constructor order (dependencies
    /// before the requested module). Missing DT_NEEDED entries are not silently
    /// treated as initialized; callers must inspect unresolved_dependencies()
    /// for every returned module before executing constructors.
    pub fn dependency_initialization_order(&self, root_soname: &str) -> Result<Vec<String>, String> {
        if !self.modules.contains_key(root_soname) {
            return Err(format!("Native module {} is not loaded", root_soname));
        }

        fn visit(
            linker: &NativeLinker,
            soname: &str,
            visiting: &mut HashSet<String>,
            visited: &mut HashSet<String>,
            order: &mut Vec<String>,
        ) -> Result<(), String> {
            if visited.contains(soname) { return Ok(()); }
            // ELF dependency cycles are tolerated: finish the current DFS edge
            // without recursing forever, then emit each module exactly once.
            if !visiting.insert(soname.to_owned()) { return Ok(()); }
            let module = linker.modules.get(soname)
                .ok_or_else(|| format!("Native module {} disappeared during dependency walk", soname))?;
            for dependency in &module.needed_libraries {
                if linker.modules.contains_key(dependency) {
                    visit(linker, dependency, visiting, visited, order)?;
                }
            }
            visiting.remove(soname);
            if visited.insert(soname.to_owned()) {
                order.push(soname.to_owned());
            }
            Ok(())
        }

        let mut visiting = HashSet::new();
        let mut visited = HashSet::new();
        let mut order = Vec::new();
        visit(self, root_soname, &mut visiting, &mut visited, &mut order)?;
        Ok(order)
    }

    /// Returns every DT_NEEDED library that is not backed by a loaded module.
    /// A recognized Android SONAME is not itself a provider: until a real
    /// system-library module/ABI provider is registered, the dependency remains
    /// unresolved and native process construction must stay blocked.
    pub fn unresolved_dependencies(&self, soname: &str) -> Result<Vec<String>, String> {
        let module = self.modules.get(soname)
            .ok_or_else(|| format!("Native module {} is not loaded", soname))?;
        Ok(module.needed_libraries.iter()
            .filter(|dependency| !self.modules.contains_key(dependency.as_str()))
            .filter(|dependency| !is_system_library_provided_by_shim(dependency))
            .cloned()
            .collect())
    }

    /// Resolves a symbol across all loaded native modules and Bionic environment.
    pub fn resolve_symbol(&self, name: &str) -> Option<ResolvedSymbol<'_>> {
        for soname in self.loaded_order.iter().rev() {
            if let Some(m) = self.modules.get(soname) {
                if let Some(&addr) = m.exported_symbols.get(name) {
                    return Some(ResolvedSymbol::NativeFunction {
                        soname: &m.name,
                        address: addr,
                    });
                }
            }
        }

        if let Some(bionic_fn) = self.bionic.resolve_symbol(name) {
            return Some(ResolvedSymbol::BionicBuiltin(bionic_fn));
        }

        None
    }

    /// Finds a JNI native method using the short symbol first and the
    /// signature-qualified symbol required for overloaded native methods second.
    pub fn find_jni_binding(&self, class_descriptor: &str, method_name: &str) -> Option<ResolvedSymbol<'_>> {
        let class = jni_mangle_component(class_descriptor.trim_start_matches('L').trim_end_matches(';'));
        let method = jni_mangle_component(method_name);
        self.resolve_symbol(&format!("Java_{}_{}", class, method))
    }

    pub fn find_jni_binding_with_signature(
        &self, class_descriptor: &str, method_name: &str, prototype: &str
    ) -> Option<ResolvedSymbol<'_>> {
        if let Some(symbol) = self.find_jni_binding(class_descriptor, method_name) { return Some(symbol); }
        let close = prototype.find(')')?;
        let parameter_start = if prototype.starts_with('(') { 1 } else { 0 };
        if parameter_start > close { return None; }
        let parameters = &prototype[parameter_start..close];
        let class = jni_mangle_component(class_descriptor.trim_start_matches('L').trim_end_matches(';'));
        let method = jni_mangle_component(method_name);
        let signature = jni_mangle_component(parameters);
        self.resolve_symbol(&format!("Java_{}_{}__{}", class, method, signature))
    }
}

fn jni_mangle_component(input: &str) -> String {
    let mut output = String::new();
    for ch in input.chars() {
        match ch {
            '/' | '.' => output.push('_'),
            '_' => output.push_str("_1"),
            ';' => output.push_str("_2"),
            '[' => output.push_str("_3"),
            c if c.is_ascii_alphanumeric() => output.push(c),
            c => output.push_str(&format!("_0{:04x}", c as u32)),
        }
    }
    output
}

/// Known Android platform SONAMEs. Recognition is diagnostic metadata only;
/// it does not satisfy DT_NEEDED until a compatible provider is actually loaded.
fn is_known_android_system_soname(soname: &str) -> bool {
    matches!(
        soname,
        "libc.so"
            | "libm.so"
            | "libdl.so"
            | "liblog.so"
            | "libz.so"
            | "libandroid.so"
            | "libmediandk.so"
            | "libGLESv1_CM.so"
            | "libGLESv2.so"
            | "libOpenSLES.so"
    )
}

pub enum ResolvedSymbol<'a> {
    NativeFunction { soname: &'a str, address: u64 },
    BionicBuiltin(&'a BionicFn),
}

#[cfg(test)]
mod tests {
    #[test]
    fn raw_svc0_syscalls_fail_closed_with_errno_and_serve_identity_queries() {
        let mut memory = GuestMemory::from_bytes(0x1000, vec![0u8; 0x1000]).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[8] = 56; // openat
        BionicEnvironment::raw_linux_syscall(&mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.x[0] as i64, -2);
        cpu.x[8] = 9999; // unknown
        BionicEnvironment::raw_linux_syscall(&mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.x[0] as i64, -38);
        cpu.x[8] = 113; cpu.x[0] = 1; cpu.x[1] = 0x1100;
        BionicEnvironment::raw_linux_syscall(&mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.x[0], 0);
        assert!(memory.read_u64(0x1100).unwrap() > 1_000_000_000);
        cpu.x[8] = 94; cpu.x[0] = 3;
        assert!(BionicEnvironment::raw_linux_syscall(&mut cpu, &mut memory).is_err());
    }


    /// Every libc/GLES import the Hill Climb, Dr. Driving and Crashlytics libraries reported as unlinkable
    /// in real device logs must now have a guest ABI thunk.
    #[test]
    fn imports_reported_unlinkable_in_device_logs_have_guest_thunks() {
        let environment = BionicEnvironment::new();
        let missing: Vec<&str> = LOGGED_IMPORTS.iter().copied().filter(|name| environment.abi_call_id(name).is_none()).collect();
        assert!(missing.is_empty(), "no guest ABI thunk for: {missing:?}");
    }

    const LOGGED_IMPORTS: &[&str] = &[
        "__android_log_buf_write",
        "__cmsg_nxthdr",
        "__get_h_errno",
        "__register_atfork",
        "__strcat_chk",
        "__strcpy_chk",
        "__strncpy_chk2",
        "abort",
        "atof",
        "atoi",
        "bind",
        "connect",
        "compress",
        "compressBound",
        "deflate",
        "deflateEnd",
        "deflateInit2_",
        "deflateInit_",
        "dl_iterate_phdr",
        "dladdr",
        "dlerror",
        "dlopen",
        "dlsym",
        "epoll_create1",
        "epoll_ctl",
        "epoll_wait",
        "eventfd",
        "execv",
        "execve",
        "exit",
        "fclose",
        "ferror",
        "fflush",
        "fgets",
        "fopen",
        "fork",
        "fprintf",
        "fputc",
        "fputs",
        "fread",
        "freeaddrinfo",
        "fseek",
        "fseeko",
        "fsync",
        "ftell",
        "ftello",
        "fwrite",
        "gai_strerror",
        "getaddrinfo",
        "getc",
        "getenv",
        "geteuid",
        "gethostbyname",
        "getnameinfo",
        "getopt_long",
        "getpid",
        "getppid",
        "getpriority",
        "getsockname",
        "getsockopt",
        "gettid",
        "getuid",
        "glActiveTexture",
        "glAttachShader",
        "glBindAttribLocation",
        "glBindBuffer",
        "glBindFramebuffer",
        "glBindRenderbuffer",
        "glBindTexture",
        "glBlendFunc",
        "glBufferData",
        "glBufferSubData",
        "glCheckFramebufferStatus",
        "glClear",
        "glClearColor",
        "glCompileShader",
        "glCreateProgram",
        "glCreateShader",
        "glDeleteBuffers",
        "glDeleteFramebuffers",
        "glDeleteProgram",
        "glDeleteRenderbuffers",
        "glDeleteShader",
        "glDeleteTextures",
        "glDepthMask",
        "glDisable",
        "glDisableVertexAttribArray",
        "glDrawArrays",
        "glDrawElements",
        "glEnable",
        "glEnableVertexAttribArray",
        "glFramebufferRenderbuffer",
        "glFramebufferTexture2D",
        "glGenBuffers",
        "glGenFramebuffers",
        "glGenRenderbuffers",
        "glGenTextures",
        "glGenerateMipmap",
        "glGetError",
        "glGetFloatv",
        "glGetIntegerv",
        "glGetProgramInfoLog",
        "glGetProgramiv",
        "glGetShaderInfoLog",
        "glGetShaderiv",
        "glGetString",
        "glGetUniformLocation",
        "glHint",
        "glIsEnabled",
        "glIsProgram",
        "glLineWidth",
        "glLinkProgram",
        "glPixelStorei",
        "glReadPixels",
        "glRenderbufferStorage",
        "glScissor",
        "glShaderSource",
        "glTexImage2D",
        "glTexParameteri",
        "glTexSubImage2D",
        "glUniform1f",
        "glUniform1i",
        "glUniform2f",
        "glUniform2fv",
        "glUniform3f",
        "glUniform3fv",
        "glUniform4f",
        "glUniform4fv",
        "glUniformMatrix2fv",
        "glUniformMatrix4fv",
        "glUseProgram",
        "glValidateProgram",
        "glVertexAttribPointer",
        "glViewport",
        "inflate",
        "inflateEnd",
        "inflateInit2_",
        "inflateInit_",
        "listen",
        "localeconv",
        "mbrlen",
        "mbsnrtowcs",
        "mbsrtowcs",
        "mbtowc",
        "mprotect",
        "nanosleep",
        "poll",
        "prctl",
        "pread64",
        "pthread_cond_broadcast",
        "pthread_cond_destroy",
        "pthread_cond_signal",
        "pthread_cond_timedwait",
        "pthread_cond_wait",
        "pthread_getspecific",
        "pthread_key_create",
        "pthread_key_delete",
        "pthread_mutex_destroy",
        "pthread_mutex_init",
        "pthread_mutex_lock",
        "pthread_mutex_trylock",
        "pthread_mutex_unlock",
        "pthread_once",
        "pthread_rwlock_rdlock",
        "pthread_rwlock_unlock",
        "pthread_rwlock_wrlock",
        "pthread_self",
        "pthread_setspecific",
        "pthread_sigmask",
        "ptrace",
        "putchar",
        "puts",
        "raise",
        "rand",
        "readlink",
        "recv",
        "recvmsg",
        "remove",
        "res_search",
        "rewind",
        "sched_getparam",
        "sched_getscheduler",
        "select",
        "sem_destroy",
        "sem_init",
        "sem_post",
        "sem_wait",
        "send",
        "sendmsg",
        "setegid",
        "setenv",
        "seteuid",
        "setgid",
        "setgroups",
        "setregid",
        "setresgid",
        "setresuid",
        "setreuid",
        "setsockopt",
        "setuid",
        "sigaddset",
        "sigfillset",
        "sigismember",
        "socket",
        "srand",
        "statfs",
        "strcoll_l",
        "strftime_l",
        "strsignal",
        "strtol",
        "strtold",
        "strtold_l",
        "strtoll_l",
        "strtoull_l",
        "strxfrm_l",
        "swprintf",
        "uname",
        "uncompress",
        "ungetc",
        "unsetenv",
        "vfprintf",
        "waitpid",
        "wcscoll_l",
        "wcsnrtombs",
        "wcstod",
        "wcstof",
        "wcstol",
        "wcstold",
        "wcstoll",
        "wcstoul",
        "wcstoull",
        "wcsxfrm_l",
        "writev",
        "zlibVersion",
    ];
    use super::*;

    #[test]
    fn android_platform_soname_recognition_does_not_claim_a_loaded_provider() {
        for soname in ["libc.so", "libm.so", "libdl.so", "liblog.so", "libz.so",
            "libandroid.so", "libGLESv1_CM.so", "libGLESv2.so", "libOpenSLES.so"] {
            assert!(is_known_android_system_soname(soname), "{soname}");
        }
        for soname in ["libc++_shared.so", "libmain.so", "libunknown.so", "libEGL.so"] {
            assert!(!is_known_android_system_soname(soname), "{soname}");
        }
    }

    #[test]
    fn bionic_evaluates_math_and_logging() {
        let bionic = BionicEnvironment::new();
        let sin_fn = bionic.resolve_symbol("sin").unwrap();
        let res = sin_fn(&[Value::Double(0.0)]).unwrap();
        assert_eq!(res, Value::Double(0.0));

        let log_fn = bionic.resolve_symbol("__android_log_print").unwrap();
        let log_res = log_fn(&[Value::Int(3)]).unwrap();
        assert_eq!(log_res, Value::Int(3));
    }

    #[test]
    fn guest_malloc_memset_strlen_memcpy_memcmp_and_free_work_on_guest_memory() {
        let bionic = BionicEnvironment::new();
        let malloc = bionic.resolve_symbol("malloc").unwrap();
        let first = malloc(&[Value::Long(16)]).unwrap().as_long() as u64;
        let second = malloc(&[Value::Long(16)]).unwrap().as_long() as u64;
        assert_ne!(first, second);

        let memset = bionic.resolve_symbol("memset").unwrap();
        memset(&[Value::Long(first as i64), Value::Int(b'c' as i32), Value::Long(3)]).unwrap();
        memset(&[Value::Long((first + 3) as i64), Value::Int(0), Value::Long(1)]).unwrap();
        assert_eq!(
            bionic.resolve_symbol("strlen").unwrap()(&[Value::Long(first as i64)]).unwrap(),
            Value::Long(3)
        );

        bionic.resolve_symbol("memcpy").unwrap()(&[
            Value::Long(second as i64), Value::Long(first as i64), Value::Long(4)
        ]).unwrap();
        assert_eq!(
            bionic.resolve_symbol("memcmp").unwrap()(&[
                Value::Long(first as i64), Value::Long(second as i64), Value::Long(4)
            ]).unwrap(),
            Value::Int(0)
        );

        let free = bionic.resolve_symbol("free").unwrap();
        assert_eq!(free(&[Value::Long(first as i64)]).unwrap(), Value::Int(0));
        assert!(free(&[Value::Long(first as i64)]).is_err());
        free(&[Value::Long(second as i64)]).unwrap();
    }

    #[test]
    fn unsupported_native_thread_symbols_fail_explicitly_and_asset_api_is_guest_callable() {
        let bionic = BionicEnvironment::new();
        for name in ["pthread_create", "pthread_mutex_lock"] {
            let result = bionic.resolve_symbol(name).expect("symbol should be discoverable")(&[]);
            assert!(result.unwrap_err().contains(name));
        }
        for name in ["strtod", "__system_property_get", "__android_log_print", "__android_log_write"] {
            assert!(bionic.abi_call_id(name).is_some(), "{name} must have a guest-callable ABI thunk");
        }
        for name in ["AAssetManager_fromJava", "AAssetManager_open", "AAsset_read",
                     "AAsset_seek", "AAsset_getLength64", "AAsset_getBuffer", "AAsset_close"] {
            assert!(bionic.abi_call_id(name).is_some(), "{name} must have a guest-callable ABI thunk");
        }
    }

    #[test]
    fn native_linker_resolves_jni_binding_name() {
        let mut linker = NativeLinker::new();
        let mut syms = HashMap::new();
        syms.insert("Java_com_example_app_NativeLib_stringFromJNI".to_string(), 0x1000);

        let mod_plan = NativeImagePlan {
            load_bias: 0,
            image_virtual_start: 0,
            image_size: 4096,
            pages: Vec::new(),
            segment_copies: Vec::new(),
            architecture: ElfArchitecture::Aarch64,
        
        tls_template: None
};

        linker.modules.insert(
            "libnative-lib.so".to_string(),
            LoadedNativeModule {
                name: "libnative-lib.so".to_string(),
                architecture: ElfArchitecture::Aarch64,
                plan: mod_plan,
                mapped_image: Vec::new(),
                relocations: Vec::new(),
                dynamic_symbols: Vec::new(),
                load_bias: 0,
                exported_symbols: syms,
                needed_libraries: Vec::new(),
                dynamic_tags: Vec::new(),
                has_jni_onload: true,
                jni_onload_address: Some(0x1100),
                tls_template: None,
                tls_symbols: HashMap::new(),
            },
        );
        linker.loaded_order.push("libnative-lib.so".to_string());

        let resolved = linker.find_jni_binding("Lcom/example/app/NativeLib;", "stringFromJNI");
        assert!(matches!(resolved, Some(ResolvedSymbol::NativeFunction { soname: "libnative-lib.so", address: 0x1000 })));
    }
    #[test]
    fn applies_aarch64_relative_relocation_to_guest_image() {
        let mut linker = NativeLinker::new();
        let load_bias = 0x0000_7000_0000_0000u64;
        linker.modules.insert(
            "libfixture.so".to_string(),
            LoadedNativeModule {
                name: "libfixture.so".to_string(),
                architecture: ElfArchitecture::Aarch64,
                plan: NativeImagePlan {
                    load_bias,
                    image_virtual_start: 0x1000,
                    image_size: 16,
                    pages: Vec::new(),
                    segment_copies: Vec::new(),
                    architecture: ElfArchitecture::Aarch64,
                
                tls_template: None
},
                mapped_image: vec![0; 16],
                relocations: vec![PlannedNativeRelocation {
                    relocation: Relocation {
                        kind: RelocationKind::Rela,
                        offset: 0x1000,
                        symbol_index: 0,
                        relocation_type: 1027,
                        addend: Some(0x20),
                    },
                    image_offset: Some(0),
                }],
                dynamic_symbols: Vec::new(),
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
        linker.loaded_order.push("libfixture.so".to_string());
        assert!(linker.apply_relocations().is_empty());
        let image = &linker.modules["libfixture.so"].mapped_image;
        assert_eq!(u64::from_le_bytes(image[0..8].try_into().unwrap()), load_bias + 0x20);
    }

    #[test]
    fn unsupported_thread_and_process_startup_apis_are_linkable_but_fail_closed() {
        let env = BionicEnvironment::new();
        let mut memory = GuestMemory::new(0x1000, 64).unwrap();
        let mut cpu = Arm64Cpu::default();

        let pthread_create = env.abi_call_id("pthread_create").expect("typed pthread thunk");
        assert!(env.invoke_abi(pthread_create, &mut cpu, &mut memory)
            .unwrap_err().contains("guest-thread scheduler"));

        let libc_init = env.abi_call_id("__libc_init").expect("typed libc-init thunk");
        assert!(env.invoke_abi(libc_init, &mut cpu, &mut memory)
            .unwrap_err().contains("process-startup"));
    }

    #[test]
    fn bionic_math_symbols_expose_typed_scalar_abi_signatures() {
        let env = BionicEnvironment::new();
        for name in ["sin", "cos", "tan", "sqrt", "floor", "ceil"] {
            assert!(env.abi_call_id(name).is_some(), "{name} must have a scalar ABI thunk ID");
        }
        for name in ["atan2", "pow", "fmod"] {
            assert!(env.abi_call_id(name).is_some(), "{name} must have a two-argument scalar ABI thunk ID");
        }
        for name in ["fabs", "log", "log2", "log10", "exp", "asin", "acos", "atan", "round",
                     "fabsf", "roundf", "sinf", "cosf", "sqrtf"] {
            assert!(env.abi_call_id(name).is_some(), "{name} must have a typed scalar ABI registration");
        }
    }

    #[test]
    fn native_linker_resolves_typed_bionic_import_to_guest_thunk_address() {
        let mut linker = NativeLinker::new();
        let load_bias = 0x0000_7000_0000_0000u64;
        let thunk_address = 0x0000_7000_0000_4000u64;
        linker.bionic_thunks.insert(("libmath-user.so".to_owned(), "sin".to_owned()), thunk_address);
        linker.modules.insert("libmath-user.so".to_owned(), LoadedNativeModule {
            name: "libmath-user.so".to_owned(),
            architecture: ElfArchitecture::Aarch64,
            plan: NativeImagePlan { load_bias, image_virtual_start: 0x1000, image_size: 24, pages: Vec::new(), segment_copies: Vec::new(), architecture: ElfArchitecture::Aarch64 , tls_template: None},
            mapped_image: vec![0; 24],
            relocations: vec![
                PlannedNativeRelocation { relocation: Relocation { kind: RelocationKind::Rela, offset: 0x1000, symbol_index: 1, relocation_type: 257, addend: Some(0) }, image_offset: Some(0) },
                PlannedNativeRelocation { relocation: Relocation { kind: RelocationKind::Rela, offset: 0x1008, symbol_index: 1, relocation_type: 1025, addend: Some(0x14) }, image_offset: Some(8) },
                PlannedNativeRelocation { relocation: Relocation { kind: RelocationKind::Rela, offset: 0x1010, symbol_index: 1, relocation_type: 1026, addend: Some(0x14) }, image_offset: Some(16) },
            ],
            dynamic_symbols: vec![
                DynamicSymbol { index: 0, name: String::new(), value: 0, size: 0, binding: 0, symbol_type: 0, section_index: 0 },
                DynamicSymbol { index: 1, name: "sin".to_owned(), value: 0, size: 0, binding: 1, symbol_type: 2, section_index: 0 },
            ],
            load_bias, exported_symbols: HashMap::new(), needed_libraries: Vec::new(), dynamic_tags: Vec::new(),
            has_jni_onload: false, jni_onload_address: None,
            tls_template: None, tls_symbols: HashMap::new(),
});
        linker.loaded_order.push("libmath-user.so".to_owned());

        let issues = linker.apply_relocations();
        assert!(issues.is_empty(), "{issues:?}");
        let patched = u64::from_le_bytes(linker.modules["libmath-user.so"].mapped_image[0..8].try_into().unwrap());
        assert_eq!(patched, thunk_address);
        for offset in [8usize, 16usize] {
            let actual = u64::from_le_bytes(linker.modules["libmath-user.so"].mapped_image[offset..offset + 8].try_into().unwrap());
            assert_eq!(actual, thunk_address, "GLOB_DAT/JUMP_SLOT must ignore RELA addend");
        }
    }

    #[test]
    fn native_linker_thunk_executes_from_guest_blr_and_dispatches_bionic_math() {
        use crate::native_execution::NativeGuestImage;
        use stride_native_loader::{PageProtection, PlannedPage, SegmentCopy};

        let mut linker = NativeLinker::new();
        let soname = "libguest-thunk-test.so";
        let load_bias = 0x8000u64;
        let call_id = linker.bionic.abi_call_id("sin").unwrap();
        let mut image = vec![0u8; 40];
        for (offset, instruction) in [
            (0usize, 0x5800_0090u32), (4, 0xD63F_0200u32), (8, 0x1400_0004u32),
            (24, 0xAA1F_03FEu32), (28, 0xD65F_03C0u32),
        ] {
            image[offset..offset + 4].copy_from_slice(&instruction.to_le_bytes());
        }
        let thunk_address = load_bias + 32;
        image[16..24].copy_from_slice(&thunk_address.to_le_bytes());
        let svc = 0xD400_0001u32 | ((call_id as u32) << 5);
        image[32..36].copy_from_slice(&svc.to_le_bytes());
        image[36..40].copy_from_slice(&0xD65F_03C0u32.to_le_bytes());

        let plan = NativeImagePlan {
            load_bias, image_virtual_start: 0, image_size: image.len() as u64,
            pages: vec![PlannedPage { image_offset: 0, protection: PageProtection { readable: true, writable: false, executable: true } }],
            segment_copies: vec![
                SegmentCopy { file_offset: 0, image_offset: 0, file_size: 0, memory_size: 32, protection: PageProtection { readable: true, writable: false, executable: true } },
                SegmentCopy { file_offset: 0, image_offset: 32, file_size: 0, memory_size: 8, protection: PageProtection { readable: true, writable: false, executable: true } },
            ],
            architecture: ElfArchitecture::Aarch64,
        
        tls_template: None
};
        linker.modules.insert(soname.to_owned(), LoadedNativeModule {
            name: soname.to_owned(), architecture: ElfArchitecture::Aarch64, plan, mapped_image: image,
            relocations: Vec::new(), dynamic_symbols: Vec::new(), load_bias,
            exported_symbols: HashMap::from([("guest_entry".to_owned(), load_bias)]),
            needed_libraries: Vec::new(), dynamic_tags: Vec::new(), has_jni_onload: false, jni_onload_address: None,
            tls_template: None, tls_symbols: HashMap::new(),
});
        linker.loaded_order.push(soname.to_owned());
        linker.bionic_thunks.insert((soname.to_owned(), "sin".to_owned()), thunk_address);

        let mut guest = NativeGuestImage::from_native_linker(&linker, soname).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.v[0] = 0.5f64.to_bits() as u128;
        guest.run_export("guest_entry", &[], &mut cpu, 32).unwrap();
        let actual = f64::from_bits(cpu.v[0] as u64);
        assert!((actual - 0.5f64.sin()).abs() < 1e-12);
    }

    #[test]
    fn native_blr_calls_guest_svc_thunk_and_returns_through_aapcs64() {
        let env = BionicEnvironment::new();
        let call_id = env.abi_call_id("sin").expect("sin has a typed guest ABI");
        let mut memory = GuestMemory::new(0x1000, 0x200).unwrap();

        // Guest caller: MOVZ X16,#0x1100; BLR X16; MOVZ X30,#0; RET.
        memory.write_u32(0x1000, 0xD2822010).unwrap();
        memory.write_u32(0x1004, 0xD63F0200).unwrap();
        memory.write_u32(0x1008, 0xD280001E).unwrap();
        memory.write_u32(0x100C, 0xD65F03C0).unwrap();
        // Guest thunk: SVC #call_id; RET.
        memory.write_u32(0x1100, 0xD4000001 | ((call_id as u32) << 5)).unwrap();
        memory.write_u32(0x1104, 0xD65F03C0).unwrap();

        let mut cpu = Arm64Cpu::default();
        cpu.v[0] = 0.5f64.to_bits() as u128;
        let report = run_aarch64_with_trap_handler(
            &mut cpu, &mut memory, 0x1000, 32,
            |id, guest_cpu, guest_memory| env.invoke_abi(id, guest_cpu, guest_memory)
                .map_err(|reason| {
                    guest_memory.record_fault(format!("Bionic ABI call {} failed: {}", id, reason));
                    Arm64Error::ProcessAbiCallFailed { call_id: id }
                }),
        ).unwrap();

        assert_eq!(report.stop_reason, crate::arm64_guest::Arm64StopReason::Halted);
        let actual = f64::from_bits(cpu.v[0] as u64);
        assert!((actual - 0.5f64.sin()).abs() < 1e-12);
    }

    #[test]
    fn bionic_cxa_finalize_runs_matching_callbacks_in_reverse_order() {
        let env = BionicEnvironment::new();
        let mut memory = GuestMemory::new(0x1000, 0x1000).unwrap();
        // MOVZ X1,#0x1020; STR X0,[X1]; RET
        memory.write_u32(0x1000, 0xD2820401).unwrap();
        memory.write_u32(0x1004, 0xF9000020).unwrap();
        memory.write_u32(0x1008, 0xD65F03C0).unwrap();
        let mut cpu = Arm64Cpu::default();

        let register = env.abi_call_id("__cxa_atexit").unwrap();
        cpu.x[0] = 0x1000;
        cpu.x[1] = 0xABCD;
        cpu.x[2] = 0x55;
        env.invoke_abi(register, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.x[0], 0);

        let finalize = env.abi_call_id("__cxa_finalize").unwrap();
        cpu.x[0] = 0x77; // Different DSO: callback must remain registered.
        env.invoke_abi(finalize, &mut cpu, &mut memory).unwrap();
        assert_eq!(memory.read_u64(0x1020).unwrap(), 0);

        cpu.x[0] = 0x55;
        env.invoke_abi(finalize, &mut cpu, &mut memory).unwrap();
        assert_eq!(memory.read_u64(0x1020).unwrap(), 0xABCD);
    }

    #[test]
    fn libc_shim_functions_are_reachable_through_the_guest_abi() {
        let env = BionicEnvironment::new();
        let mut memory = GuestMemory::new(0x1000, 128).unwrap();
        memory.configure_heap(4096).unwrap();
        let mut cpu = Arm64Cpu::default();
        for name in ["__errno", "strdup", "strtoul", "sysconf", "memchr", "__stack_chk_fail"] {
            assert!(env.abi_call_id(name).is_some(), "{name} must be linkable");
        }
        let id = env.abi_call_id("getpagesize").unwrap();
        env.invoke_abi(id, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.x[0], 4096);
        let errno = env.abi_call_id("__errno").unwrap();
        env.invoke_abi(errno, &mut cpu, &mut memory).unwrap();
        assert_ne!(cpu.x[0], 0);
        let chk = env.abi_call_id("__stack_chk_fail").unwrap();
        assert!(env.invoke_abi(chk, &mut cpu, &mut memory).is_err());
    }

    #[test]
    fn bionic_native_heap_apis_allocate_reallocate_and_free_guest_memory() {
        let env = BionicEnvironment::new();
        let mut memory = GuestMemory::new(0x1000, 128).unwrap();
        memory.configure_heap(4096).unwrap();
        let mut cpu = Arm64Cpu::default();

        let malloc = env.abi_call_id("malloc").unwrap();
        cpu.x[0] = 12;
        env.invoke_abi(malloc, &mut cpu, &mut memory).unwrap();
        let first = cpu.x[0];
        assert_ne!(first, 0);
        assert_eq!(first & 15, 0);
        memory.write_u8(first, 0x5a).unwrap();

        let realloc = env.abi_call_id("realloc").unwrap();
        cpu.x[0] = first;
        cpu.x[1] = 64;
        env.invoke_abi(realloc, &mut cpu, &mut memory).unwrap();
        let grown = cpu.x[0];
        assert_eq!(memory.read_u8(grown).unwrap(), 0x5a);

        let free = env.abi_call_id("free").unwrap();
        cpu.x[0] = grown;
        env.invoke_abi(free, &mut cpu, &mut memory).unwrap();
        let reused = memory.heap_allocate(32).unwrap();
        assert_eq!(reused, first);
    }

    #[test]
    fn bionic_guest_memory_apis_use_active_guest_memory() {
        let env = BionicEnvironment::new();
        let mut memory = GuestMemory::new(0x1000, 128).unwrap();
        let mut cpu = Arm64Cpu::default();

        let memset = env.abi_call_id("memset").unwrap();
        cpu.x[0] = 0x1010;
        cpu.x[1] = 0x41;
        cpu.x[2] = 8;
        env.invoke_abi(memset, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.x[0], 0x1010);
        assert_eq!(memory.read_u8(0x1017).unwrap(), 0x41);

        let memcpy = env.abi_call_id("memcpy").unwrap();
        cpu.x[0] = 0x1020;
        cpu.x[1] = 0x1010;
        cpu.x[2] = 8;
        env.invoke_abi(memcpy, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.x[0], 0x1020);
        assert_eq!(memory.read_u8(0x1027).unwrap(), 0x41);

        let memcmp = env.abi_call_id("memcmp").unwrap();
        cpu.x[0] = 0x1010;
        cpu.x[1] = 0x1020;
        cpu.x[2] = 8;
        env.invoke_abi(memcmp, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.x[0], 0);

        memory.write_u8(0x1030, b's').unwrap();
        memory.write_u8(0x1031, b't').unwrap();
        memory.write_u8(0x1032, b'r').unwrap();
        memory.write_u8(0x1033, 0).unwrap();
        let strlen = env.abi_call_id("strlen").unwrap();
        cpu.x[0] = 0x1030;
        env.invoke_abi(strlen, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.x[0], 3);

        // Overlapping ranges are supported for memmove semantics.
        let memmove = env.abi_call_id("memmove").unwrap();
        cpu.x[0] = 0x1012;
        cpu.x[1] = 0x1010;
        cpu.x[2] = 6;
        env.invoke_abi(memmove, &mut cpu, &mut memory).unwrap();
        assert_eq!(memory.read_u8(0x1017).unwrap(), 0x41);
    }

    #[test]
    fn bionic_scalar_abi_dispatch_runs_through_guest_svc() {
        use crate::arm64_guest::{run_aarch64_with_trap_handler, Arm64StopReason};

        let env = BionicEnvironment::new();
        let call_id = env.abi_call_id("sin").expect("sin has a scalar ABI registration");
        let svc = 0xD400_0001 | ((call_id as u32) << 5);
        let bytes = [svc.to_le_bytes(), 0xD65F03C0u32.to_le_bytes()].concat();
        let mut guest_memory = GuestMemory::from_bytes(0x8000, bytes).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.v[0] = 0.5f64.to_bits() as u128;
        cpu.x[30] = 0;

        let report = run_aarch64_with_trap_handler(
            &mut cpu, &mut guest_memory, 0x8000, 8,
            |id, guest_cpu, memory| {
                env.invoke_abi(id, guest_cpu, memory)
                    .map_err(|reason| {
                        memory.record_fault(format!("Bionic ABI call {} failed: {}", id, reason));
                        Arm64Error::ProcessAbiCallFailed { call_id: id }
                    })
            },
        ).unwrap();

        assert_eq!(report.stop_reason, Arm64StopReason::Halted);
        let actual = f64::from_bits(cpu.v[0] as u64);
        assert!((actual - 0.5f64.sin()).abs() < 1e-12);
    }

    #[test]
    fn unresolved_weak_undefined_symbol_uses_zero_only_after_lookup() {
        let mut linker = NativeLinker::new();
        let load_bias = 0x0000_7000_0000_0000u64;
        let module = LoadedNativeModule {
            name: "libweak_fallback.so".to_string(),
            architecture: ElfArchitecture::Aarch64,
            plan: NativeImagePlan { load_bias, image_virtual_start: 0x1000, image_size: 8, pages: Vec::new(), segment_copies: Vec::new(), architecture: ElfArchitecture::Aarch64 , tls_template: None},
            mapped_image: vec![0; 8],
            relocations: vec![PlannedNativeRelocation {
                relocation: Relocation { kind: RelocationKind::Rela, offset: 0x1000, symbol_index: 1, relocation_type: 257, addend: Some(0x55) },
                image_offset: Some(0),
            }],
            dynamic_symbols: vec![
                DynamicSymbol { index: 0, name: String::new(), value: 0, size: 0, binding: 0, symbol_type: 0, section_index: 0 },
                DynamicSymbol { index: 1, name: "optional_missing".into(), value: 0, size: 0, binding: 2, symbol_type: 2, section_index: 0 },
            ],
            load_bias,
            exported_symbols: HashMap::new(),
            needed_libraries: Vec::new(),
            dynamic_tags: Vec::new(),
            has_jni_onload: false,
            jni_onload_address: None,
            tls_template: None,
            tls_symbols: HashMap::new(),
        };
        linker.modules.insert("libweak_fallback.so".to_string(), module);
        linker.loaded_order.push("libweak_fallback.so".to_string());
        let issues = linker.apply_relocations();
        assert!(issues.is_empty(), "{issues:?}");
        let value = u64::from_le_bytes(linker.modules["libweak_fallback.so"].mapped_image[0..8].try_into().unwrap());
        assert_eq!(value, 0x55, "weak unresolved symbol contributes S=0, preserving RELA addend");
    }

    #[test]
    fn weak_undefined_known_bionic_symbol_does_not_hide_missing_guest_thunk() {
        let mut linker = NativeLinker::new();
        let load_bias = 0x0000_7000_0000_0000u64;
        let module = LoadedNativeModule {
            name: "libweak_bionic.so".to_string(),
            architecture: ElfArchitecture::Aarch64,
            plan: NativeImagePlan {
                load_bias,
                image_virtual_start: 0x1000,
                image_size: 8,
                pages: Vec::new(),
                segment_copies: Vec::new(),
                architecture: ElfArchitecture::Aarch64,
            
            tls_template: None
},
            mapped_image: vec![0; 8],
            relocations: vec![PlannedNativeRelocation {
                relocation: Relocation {
                    kind: RelocationKind::Rela,
                    offset: 0x1000,
                    symbol_index: 1,
                    relocation_type: 257,
                    addend: Some(0),
                },
                image_offset: Some(0),
            }],
            dynamic_symbols: vec![
                DynamicSymbol { index: 0, name: String::new(), value: 0, size: 0, binding: 0, symbol_type: 0, section_index: 0 },
                DynamicSymbol { index: 1, name: "pthread_join".into(), value: 0, size: 0, binding: 2, symbol_type: 2, section_index: 0 },
            ],
            load_bias,
            exported_symbols: HashMap::new(),
            needed_libraries: Vec::new(),
            dynamic_tags: Vec::new(),
            has_jni_onload: false,
            jni_onload_address: None,
            tls_template: None,
            tls_symbols: HashMap::new(),
        };
        linker.modules.insert("libweak_bionic.so".to_string(), module);
        linker.loaded_order.push("libweak_bionic.so".to_string());

        let issues = linker.apply_relocations();
        assert!(issues.iter().any(|issue|
            issue.contains("Bionic builtin pthread_join")
                && issue.contains("no guest ABI thunk/address")
        ), "{issues:?}");
        assert_eq!(
            linker.modules["libweak_bionic.so"].mapped_image,
            vec![0; 8],
            "a known but unimplemented Bionic import must not be silently relocated to zero"
        );
    }

    #[test]
    fn defined_symbol_address_respects_absolute_and_common_section_indices() {
        let absolute = DynamicSymbol { index: 1, name: "absolute".into(), value: 0x1234, size: 0, binding: 1, symbol_type: 1, section_index: ELF_SHN_ABS };
        let common = DynamicSymbol { index: 2, name: "common".into(), value: 16, size: 32, binding: 1, symbol_type: 1, section_index: ELF_SHN_COMMON };
        let regular = DynamicSymbol { index: 3, name: "regular".into(), value: 0x2000, size: 0, binding: 1, symbol_type: 1, section_index: 4 };
        assert_eq!(defined_symbol_address(0x7000_0000, &absolute), Some(0x1234));
        assert_eq!(defined_symbol_address(0x7000_0000, &common), None);
        assert_eq!(defined_symbol_address(0x7000_0000, &regular), Some(0x7000_2000));
    }

    #[test]
    fn weak_undefined_symbol_resolves_from_needed_dependency_before_zero_fallback() {
        let mut linker = NativeLinker::new();
        let load_bias = 0x0000_7000_0000_0000u64;
        let provider_address = 0x0000_7100_0000_1234u64;

        let consumer = LoadedNativeModule {
            name: "libconsumer.so".to_string(),
            architecture: ElfArchitecture::Aarch64,
            plan: NativeImagePlan {
                load_bias,
                image_virtual_start: 0x1000,
                image_size: 8,
                pages: Vec::new(),
                segment_copies: Vec::new(),
                architecture: ElfArchitecture::Aarch64,
            
            tls_template: None
},
            mapped_image: vec![0; 8],
            relocations: vec![PlannedNativeRelocation {
                relocation: Relocation {
                    kind: RelocationKind::Rela,
                    offset: 0x1000,
                    symbol_index: 1,
                    relocation_type: 257,
                    addend: Some(0),
                },
                image_offset: Some(0),
            }],
            dynamic_symbols: vec![
                DynamicSymbol { index: 0, name: String::new(), value: 0, size: 0, binding: 0, symbol_type: 0, section_index: 0 },
                DynamicSymbol { index: 1, name: "optional_api".into(), value: 0, size: 0, binding: 2, symbol_type: 2, section_index: 0 },
            ],
            load_bias,
            exported_symbols: HashMap::new(),
            needed_libraries: vec!["libprovider.so".to_string()],
            dynamic_tags: Vec::new(),
            has_jni_onload: false,
            jni_onload_address: None,
            tls_template: None,
            tls_symbols: HashMap::new(),
        };
        let provider = LoadedNativeModule {
            name: "libprovider.so".to_string(),
            architecture: ElfArchitecture::Aarch64,
            plan: NativeImagePlan {
                load_bias: provider_address,
                image_virtual_start: 0,
                image_size: 8,
                pages: Vec::new(),
                segment_copies: Vec::new(),
                architecture: ElfArchitecture::Aarch64,
            
            tls_template: None
},
            mapped_image: vec![0; 8],
            relocations: Vec::new(),
            dynamic_symbols: Vec::new(),
            load_bias: provider_address,
            exported_symbols: HashMap::from([("optional_api".to_string(), provider_address)]),
            needed_libraries: Vec::new(),
            dynamic_tags: Vec::new(),
            has_jni_onload: false,
            jni_onload_address: None,
            tls_template: None,
            tls_symbols: HashMap::new(),
        };

        linker.modules.insert("libconsumer.so".to_string(), consumer);
        linker.modules.insert("libprovider.so".to_string(), provider);
        linker.loaded_order = vec!["libprovider.so".to_string(), "libconsumer.so".to_string()];

        let issues = linker.apply_relocations();
        assert!(issues.is_empty(), "weak symbol should resolve from DT_NEEDED dependency: {issues:?}");
        let patched = u64::from_le_bytes(
            linker.modules["libconsumer.so"].mapped_image[0..8].try_into().unwrap()
        );
        assert_eq!(patched, provider_address);
    }

    #[test]
    fn absolute_symbol_is_not_rebased() {
        let mut linker = NativeLinker::new();
        let load_bias = 0x0000_7000_0000_0000u64;
        let module = LoadedNativeModule {
            name: "libabsolute.so".to_string(),
            architecture: ElfArchitecture::Aarch64,
            plan: NativeImagePlan { load_bias, image_virtual_start: 0x1000, image_size: 8, pages: Vec::new(), segment_copies: Vec::new(), architecture: ElfArchitecture::Aarch64 , tls_template: None},
            mapped_image: vec![0; 8],
            relocations: vec![PlannedNativeRelocation {
                relocation: Relocation { kind: RelocationKind::Rela, offset: 0x1000, symbol_index: 1, relocation_type: 257, addend: Some(0) },
                image_offset: Some(0),
            }],
            dynamic_symbols: vec![
                DynamicSymbol { index: 0, name: String::new(), value: 0, size: 0, binding: 0, symbol_type: 0, section_index: 0 },
                DynamicSymbol { index: 1, name: "absolute_value".into(), value: 0x1234, size: 0, binding: 1, symbol_type: 1, section_index: 0xfff1 },
            ],
            load_bias,
            exported_symbols: HashMap::new(),
            needed_libraries: Vec::new(),
            dynamic_tags: Vec::new(),
            has_jni_onload: false,
            jni_onload_address: None,
            tls_template: None,
            tls_symbols: HashMap::new(),
        };
        linker.modules.insert("libabsolute.so".to_string(), module);
        linker.loaded_order.push("libabsolute.so".to_string());
        let issues = linker.apply_relocations();
        assert!(issues.is_empty(), "{issues:?}");
        let image = &linker.modules["libabsolute.so"].mapped_image;
        assert_eq!(u64::from_le_bytes(image[0..8].try_into().unwrap()), 0x1234);
    }

    #[test]
    fn common_symbol_fails_closed_without_committing_module_relocations() {
        let mut linker = NativeLinker::new();
        let load_bias = 0x0000_7000_0000_0000u64;
        let module = LoadedNativeModule {
            name: "libcommon.so".to_string(),
            architecture: ElfArchitecture::Aarch64,
            plan: NativeImagePlan { load_bias, image_virtual_start: 0x1000, image_size: 8, pages: Vec::new(), segment_copies: Vec::new(), architecture: ElfArchitecture::Aarch64 , tls_template: None},
            mapped_image: vec![0; 8],
            relocations: vec![PlannedNativeRelocation {
                relocation: Relocation { kind: RelocationKind::Rela, offset: 0x1000, symbol_index: 1, relocation_type: 257, addend: Some(0) },
                image_offset: Some(0),
            }],
            dynamic_symbols: vec![
                DynamicSymbol { index: 0, name: String::new(), value: 0, size: 0, binding: 0, symbol_type: 0, section_index: 0 },
                DynamicSymbol { index: 1, name: "common_value".into(), value: 8, size: 16, binding: 1, symbol_type: 1, section_index: 0xfff2 },
            ],
            load_bias,
            exported_symbols: HashMap::new(),
            needed_libraries: Vec::new(),
            dynamic_tags: Vec::new(),
            has_jni_onload: false,
            jni_onload_address: None,
            tls_template: None,
            tls_symbols: HashMap::new(),
        };
        linker.modules.insert("libcommon.so".to_string(), module);
        linker.loaded_order.push("libcommon.so".to_string());
        let issues = linker.apply_relocations();
        assert!(issues.iter().any(|issue| issue.contains("SHN_COMMON") && issue.contains("common_value")), "{issues:?}");
        assert_eq!(linker.modules["libcommon.so"].mapped_image, vec![0; 8],
            "unsupported common allocation must not partially relocate the module");
    }

    #[test]
    fn relocation_scan_reports_all_distinct_unresolved_symbols_transactionally() {
        let mut linker = NativeLinker::new();
        let load_bias = 0x0000_7000_0000_0000u64;
        linker.modules.insert(
            "libunresolved.so".to_string(),
            LoadedNativeModule {
                name: "libunresolved.so".to_string(),
                architecture: ElfArchitecture::Aarch64,
                plan: NativeImagePlan {
                    load_bias,
                    image_virtual_start: 0x1000,
                    image_size: 16,
                    pages: Vec::new(),
                    segment_copies: Vec::new(),
                    architecture: ElfArchitecture::Aarch64,
                
                tls_template: None
},
                mapped_image: vec![0; 16],
                relocations: vec![
                    PlannedNativeRelocation {
                        relocation: Relocation {
                            kind: RelocationKind::Rela,
                            offset: 0x1000,
                            symbol_index: 1,
                            relocation_type: 257,
                            addend: Some(0),
                        },
                        image_offset: Some(0),
                    },
                    PlannedNativeRelocation {
                        relocation: Relocation {
                            kind: RelocationKind::Rela,
                            offset: 0x1008,
                            symbol_index: 2,
                            relocation_type: 257,
                            addend: Some(0),
                        },
                        image_offset: Some(8),
                    },
                ],
                dynamic_symbols: vec![
                    DynamicSymbol { index: 0, name: String::new(), value: 0, size: 0, binding: 0, symbol_type: 0, section_index: 0 },
                    DynamicSymbol { index: 1, name: "free".into(), value: 0, size: 0, binding: 1, symbol_type: 0, section_index: 0 },
                    DynamicSymbol { index: 2, name: "missing_two".into(), value: 0, size: 0, binding: 1, symbol_type: 0, section_index: 0 },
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
        linker.loaded_order.push("libunresolved.so".to_string());

        let original = linker.modules["libunresolved.so"].mapped_image.clone();
        let issues = linker.apply_relocations();
        assert!(issues.iter().any(|issue| issue.contains("free") && issue.contains("no guest ABI thunk")), "{issues:?}");
        assert!(issues.iter().any(|issue| issue.contains("missing_two")), "{issues:?}");
        assert_eq!(linker.modules["libunresolved.so"].mapped_image, original,
            "relocation writes must remain transactional when any symbol is unresolved");
    }

    #[test]
    fn jni_mangles_overloaded_parameter_descriptors() {
        assert_eq!(
            jni_mangle_component("I[Ljava/lang/String;"),
            "I_3Ljava_lang_String_2"
        );
    }

    #[test]
    fn rejects_truncated_native_library_without_registering_a_module() {
        let mut linker = NativeLinker::new();
        let error = linker.load_library("libtruncated.so", &[0u8; 8]).unwrap_err();
        assert!(error.contains("ELF inspection failed"), "{error}");
        assert!(linker.modules.is_empty());
    }

    #[test]
    fn failed_dynamic_metadata_does_not_consume_guest_address_space() {
        let mut elf = vec![0u8; 0x200];
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // ELF64
        elf[5] = 1; // little endian
        elf[6] = 1; // ELF version
        elf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        elf[18..20].copy_from_slice(&183u16.to_le_bytes()); // AArch64
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        elf[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        elf[52..54].copy_from_slice(&64u16.to_le_bytes());
        elf[54..56].copy_from_slice(&56u16.to_le_bytes());
        elf[56..58].copy_from_slice(&2u16.to_le_bytes());

        // One file-backed PT_LOAD segment containing the dynamic table.
        let load = 64usize;
        elf[load..load + 4].copy_from_slice(&1u32.to_le_bytes());
        elf[load + 4..load + 8].copy_from_slice(&5u32.to_le_bytes());
        elf[load + 8..load + 16].copy_from_slice(&0u64.to_le_bytes());
        elf[load + 16..load + 24].copy_from_slice(&0x1000u64.to_le_bytes());
        elf[load + 32..load + 40].copy_from_slice(&0x200u64.to_le_bytes());
        elf[load + 40..load + 48].copy_from_slice(&0x200u64.to_le_bytes());
        elf[load + 48..load + 56].copy_from_slice(&0x1000u64.to_le_bytes());

        // PT_DYNAMIC contains only DT_NULL, so dynamic metadata validation fails
        // after the image plan has been prepared but before module registration.
        let dynamic = load + 56;
        elf[dynamic..dynamic + 4].copy_from_slice(&2u32.to_le_bytes());
        elf[dynamic + 4..dynamic + 8].copy_from_slice(&4u32.to_le_bytes());
        elf[dynamic + 8..dynamic + 16].copy_from_slice(&0x100u64.to_le_bytes());
        elf[dynamic + 16..dynamic + 24].copy_from_slice(&0x1100u64.to_le_bytes());
        elf[dynamic + 32..dynamic + 40].copy_from_slice(&16u64.to_le_bytes());
        elf[dynamic + 40..dynamic + 48].copy_from_slice(&16u64.to_le_bytes());
        elf[dynamic + 48..dynamic + 56].copy_from_slice(&8u64.to_le_bytes());

        let mut linker = NativeLinker::new();
        let initial_base = linker.next_guest_base;
        let error = linker.load_library("libbad-dynamic.so", &elf).unwrap_err();
        assert!(error.contains("ELF dynamic inspection failed"), "{error}");
        assert!(linker.modules.is_empty());
        assert_eq!(linker.next_guest_base, initial_base);
    }

}


/// Guest-memory ABI coverage for Android time functions used by native runtimes.
#[cfg(test)]
mod bionic_time_abi_tests {
    use super::*;

    #[test]
    fn clock_gettime_writes_a_valid_64_bit_timespec() {
        let env = BionicEnvironment::new();
        let mut memory = GuestMemory::new(0x1000, 64).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 1; // CLOCK_MONOTONIC
        cpu.x[1] = 0x1010;
        let id = env.abi_call_id("clock_gettime").unwrap();
        env.invoke_abi(id, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.x[0], 0);
        let seconds = memory.read_u64(0x1010).unwrap();
        let nanos = memory.read_u64(0x1018).unwrap();
        assert!(seconds < 60 * 60 * 24);
        assert!(nanos < 1_000_000_000);
    }

    #[test]
    fn gettimeofday_and_time_write_guest_owned_values() {
        let env = BionicEnvironment::new();
        let mut memory = GuestMemory::new(0x1000, 64).unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.x[0] = 0x1010;
        cpu.x[1] = 0;
        let gettimeofday = env.abi_call_id("gettimeofday").unwrap();
        env.invoke_abi(gettimeofday, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.x[0], 0);
        assert!(memory.read_u64(0x1010).unwrap() > 1_700_000_000);
        assert!(memory.read_u64(0x1018).unwrap() < 1_000_000);

        cpu.x[0] = 0x1020;
        let time = env.abi_call_id("time").unwrap();
        env.invoke_abi(time, &mut cpu, &mut memory).unwrap();
        assert_eq!(memory.read_u64(0x1020).unwrap(), cpu.x[0]);
    }
}

/// Guest-memory ABI coverage for native C string routines.
#[cfg(test)]
mod bionic_string_abi_tests {
    use super::*;

    fn write_c_string(memory: &mut GuestMemory, address: u64, value: &[u8]) {
        for (offset, byte) in value.iter().copied().chain(std::iter::once(0)).enumerate() {
            memory.write_u8(address + offset as u64, byte).unwrap();
        }
    }

    fn invoke(env: &BionicEnvironment, memory: &mut GuestMemory, name: &str, args: &[u64]) -> u64 {
        let mut cpu = Arm64Cpu::default();
        for (index, value) in args.iter().copied().enumerate() {
            cpu.x[index] = value;
        }
        let id = env.abi_call_id(name).unwrap();
        env.invoke_abi(id, &mut cpu, memory).unwrap();
        cpu.x[0]
    }

    #[test]
    fn qsort_and_bsearch_run_a_real_guest_comparator() {
        let env = BionicEnvironment::new();
        let mut memory = GuestMemory::new(0x1000, 0x2000).unwrap();
        // int cmp(const int *a, const int *b) { return *a - *b; }  (ldr w0,[x0]; ldr w1,[x1]; sub w0,w0,w1; ret)
        for (i, word) in [0xB940_0000u32, 0xB940_0021, 0x4B01_0000, 0xD65F_03C0].iter().enumerate() {
            memory.write_u32(0x1000 + i as u64 * 4, *word).unwrap();
        }
        let values = [9i32, -4, 7, 7, 0, 100, -50, 3];
        for (i, v) in values.iter().enumerate() { memory.write_u32(0x1800 + i as u64 * 4, *v as u32).unwrap(); }
        let id = env.abi_call_id("qsort").unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.sp = 0x2F00;
        cpu.x[0] = 0x1800; cpu.x[1] = 8; cpu.x[2] = 4; cpu.x[3] = 0x1000;
        env.invoke_abi(id, &mut cpu, &mut memory).unwrap();
        let mut expected = values; expected.sort();
        let sorted: Vec<i32> = (0..8).map(|i| memory.read_u32(0x1800 + i * 4).unwrap() as i32).collect();
        assert_eq!(sorted, expected);

        memory.write_u32(0x1900, 100).unwrap();
        let id = env.abi_call_id("bsearch").unwrap();
        let mut cpu = Arm64Cpu::default();
        cpu.sp = 0x2F00;
        cpu.x[0] = 0x1900; cpu.x[1] = 0x1800; cpu.x[2] = 8; cpu.x[3] = 4; cpu.x[4] = 0x1000;
        env.invoke_abi(id, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.x[0], 0x1800 + 7 * 4);
        memory.write_u32(0x1900, 55).unwrap();
        cpu.x[0] = 0x1900; cpu.x[1] = 0x1800; cpu.x[2] = 8; cpu.x[3] = 4; cpu.x[4] = 0x1000;
        env.invoke_abi(id, &mut cpu, &mut memory).unwrap();
        assert_eq!(cpu.x[0], 0);
    }

    #[test]
    fn bounded_length_and_copy_routines_obey_c_string_termination() {
        let env = BionicEnvironment::new();
        let mut memory = GuestMemory::new(0x1000, 512).unwrap();
        write_c_string(&mut memory, 0x1010, b"stride");
        assert_eq!(invoke(&env, &mut memory, "strnlen", &[0x1010, 3]), 3);
        assert_eq!(invoke(&env, &mut memory, "strnlen", &[0x1010, 20]), 6);

        assert_eq!(invoke(&env, &mut memory, "strcpy", &[0x1080, 0x1010]), 0x1080);
        assert_eq!(memory.read_c_string(0x1080, 32).unwrap(), b"stride");

        write_c_string(&mut memory, 0x10C0, b"");
        assert_eq!(invoke(&env, &mut memory, "strncpy", &[0x10C0, 0x1010, 9]), 0x10C0);
        assert_eq!(memory.read_c_string(0x10C0, 16).unwrap(), b"stride");
        assert_eq!(memory.read_u8(0x10C7).unwrap(), 0);
        assert_eq!(memory.read_u8(0x10C8).unwrap(), 0);
    }

    #[test]
    fn concatenation_comparison_and_search_return_guest_addresses() {
        let env = BionicEnvironment::new();
        let mut memory = GuestMemory::new(0x2000, 512).unwrap();
        write_c_string(&mut memory, 0x2010, b"hello ");
        write_c_string(&mut memory, 0x2040, b"world");
        assert_eq!(invoke(&env, &mut memory, "strcat", &[0x2010, 0x2040]), 0x2010);
        assert_eq!(memory.read_c_string(0x2010, 32).unwrap(), b"hello world");

        write_c_string(&mut memory, 0x2080, b"hello world");
        write_c_string(&mut memory, 0x20B0, b"hello");
        assert_eq!(invoke(&env, &mut memory, "strcmp", &[0x2010, 0x2080]), 0);
        assert_eq!(invoke(&env, &mut memory, "strncmp", &[0x2010, 0x20B0, 5]), 0);
        assert_eq!(invoke(&env, &mut memory, "strchr", &[0x2010, b'w' as u64]), 0x2016);
        assert_eq!(invoke(&env, &mut memory, "strrchr", &[0x2010, b'l' as u64]), 0x2019);
        assert_eq!(invoke(&env, &mut memory, "strstr", &[0x2010, 0x2040]), 0x2016);
        write_c_string(&mut memory, 0x20E0, b"");
        assert_eq!(invoke(&env, &mut memory, "strstr", &[0x2010, 0x20E0]), 0x2010);
    }
}

/// Package-backed NDK AssetManager ABI regression coverage.
#[cfg(test)]
mod bionic_asset_abi_tests {
    use super::*;

    fn write_string(memory: &mut GuestMemory, address: u64, value: &[u8]) {
        for (index, byte) in value.iter().copied().chain(std::iter::once(0)).enumerate() {
            memory.write_u8(address + index as u64, byte).unwrap();
        }
    }

    fn call(env: &BionicEnvironment, memory: &mut GuestMemory, name: &str, args: &[u64]) -> u64 {
        let mut cpu = Arm64Cpu::default();
        for (index, value) in args.iter().copied().enumerate() { cpu.x[index] = value; }
        let id = env.abi_call_id(name).expect("typed NDK AssetManager ABI");
        env.invoke_abi(id, &mut cpu, memory).unwrap();
        cpu.x[0]
    }

    #[test]
    fn package_assets_open_read_seek_length_and_close_through_guest_abi() {
        let env = BionicEnvironment::new();
        env.add_package_asset("levels/track.bin", b"abcdefghij").unwrap();
        let mut memory = GuestMemory::new(0x1000, 512).unwrap();
        memory.configure_heap(1024).unwrap();
        write_string(&mut memory, 0x1010, b"levels/track.bin");

        let manager = call(&env, &mut memory, "AAssetManager_fromJava", &[0x2000, 0x3000]);
        assert_eq!(manager, ASSET_MANAGER_TOKEN);
        let asset = call(&env, &mut memory, "AAssetManager_open", &[manager, 0x1010, 2]);
        assert_ne!(asset, 0);
        assert_eq!(call(&env, &mut memory, "AAsset_getLength64", &[asset]), 10);
        assert_eq!(call(&env, &mut memory, "AAsset_getRemainingLength64", &[asset]), 10);

        let buffer = call(&env, &mut memory, "AAsset_getBuffer", &[asset]);
        assert_ne!(buffer, 0);
        assert_eq!(memory.read_u8(buffer).unwrap(), b'a');
        assert_eq!(memory.read_u8(buffer + 9).unwrap(), b'j');
        assert_eq!(call(&env, &mut memory, "AAsset_getBuffer", &[asset]), buffer);

        assert_eq!(call(&env, &mut memory, "AAsset_read", &[asset, 0x1100, 4]), 4);
        assert_eq!(memory.read_u8(0x1100).unwrap(), b'a');
        assert_eq!(memory.read_u8(0x1103).unwrap(), b'd');
        assert_eq!(call(&env, &mut memory, "AAsset_getRemainingLength", &[asset]), 6);

        assert_eq!(call(&env, &mut memory, "AAsset_seek64", &[asset, (-2i64) as u64, 2]), 8);
        assert_eq!(call(&env, &mut memory, "AAsset_read", &[asset, 0x1110, 8]), 2);
        assert_eq!(memory.read_u8(0x1110).unwrap(), b'i');
        assert_eq!(memory.read_u8(0x1111).unwrap(), b'j');

        assert_eq!(call(&env, &mut memory, "AAsset_close", &[asset]), 0);
        assert_eq!(call(&env, &mut memory, "AAsset_getLength64", &[asset]), u64::MAX);
        assert_eq!(call(&env, &mut memory, "AAsset_getBuffer", &[asset]), 0);
    }

    #[test]
    fn asset_manager_rejects_invalid_handles_and_invalid_asset_paths() {
        let env = BionicEnvironment::new();
        assert!(env.add_package_asset("../escape", b"x").is_err());
        let mut memory = GuestMemory::new(0x1000, 128).unwrap();
        write_string(&mut memory, 0x1010, b"missing.file");
        let manager = call(&env, &mut memory, "AAssetManager_fromJava", &[0x2000, 0x3000]);
        assert_eq!(call(&env, &mut memory, "AAssetManager_open", &[manager, 0x1010, 0]), 0);
        assert_eq!(call(&env, &mut memory, "AAssetManager_open", &[manager + 1, 0x1010, 0]), 0);
        assert_eq!(call(&env, &mut memory, "AAssetManager_fromJava", &[0, 0x3000]), 0);
    }
}


/// A2 static-TLS coverage: PT_TLS templates, TLS relocations (TPOFF/DTPMOD/DTPREL/
/// TLSDESC), per-module layout, per-thread TLS blocks and real guest execution
/// of TLS access code through MRS TPIDR_EL0.
#[cfg(test)]
mod bionic_tls_tests {
    use super::*;
    use crate::native_execution::NativeGuestProcess;
    use crate::native_process_linker::build_native_guest_process;
    use stride_elf_inspector::TlsSegment;

    const LOAD_BIAS: u64 = 0x0000_7000_0000_0000;

    fn tls_module(name: &str, template: Option<(u64, u64, u64, u64)>, tls_symbols: &[(&str, u64)]) -> LoadedNativeModule {
        // image layout: [0x0000..0x1000 RX code][0x1000..0x2000 RW data]
        let mut mapped_image = vec![0u8; 0x2000];
        let plan = NativeImagePlan {
            load_bias: LOAD_BIAS,
            image_virtual_start: 0x1000,
            image_size: 0x2000,
            pages: Vec::new(),
            segment_copies: Vec::new(),
            architecture: ElfArchitecture::Aarch64,
            tls_template: template.map(|(image_offset, file_size, memory_size, alignment)| TlsTemplate {
                image_offset, file_size, memory_size, alignment,
            }),
        };
        let mut symbols = HashMap::new();
        for (symbol, value) in tls_symbols {
            symbols.insert(symbol.to_string(), *value);
        }
        LoadedNativeModule {
            name: name.to_string(),
            architecture: ElfArchitecture::Aarch64,
            plan,
            mapped_image,
            relocations: Vec::new(),
            dynamic_symbols: Vec::new(),
            load_bias: LOAD_BIAS,
            exported_symbols: HashMap::new(),
            needed_libraries: Vec::new(),
            dynamic_tags: Vec::new(),
            has_jni_onload: false,
            jni_onload_address: None,
            tls_template: template.map(|(image_offset, file_size, memory_size, alignment)| TlsTemplate {
                image_offset, file_size, memory_size, alignment,
            }),
            tls_symbols: symbols,
        }
    }

    fn tls_relocation(kind: u32, image_offset: u64, symbol_index: u32, addend: i64) -> PlannedNativeRelocation {
        PlannedNativeRelocation {
            relocation: Relocation {
                kind: RelocationKind::Rela,
                offset: 0x1000 + image_offset,
                symbol_index,
                relocation_type: kind,
                addend: Some(addend),
            },
            image_offset: Some(image_offset),
        }
    }

    #[test]
    fn tpoff_dtpmod_dtprel_and_tlsdesc_compute_static_tls_offsets() {
        let mut linker = NativeLinker::new();
        // One module with a 32-byte TLS template and a counter at template offset 4.
        let mut module = tls_module("libtls.so", Some((0x1800, 16, 32, 16)), &[("counter", 4)]);
        module.dynamic_symbols = vec![
            DynamicSymbol { index: 0, name: String::new(), value: 0, size: 0, binding: 0, symbol_type: 0, section_index: 0 },
            DynamicSymbol { index: 1, name: "counter".into(), value: 4, size: 4, binding: 1, symbol_type: 6, section_index: 1 },
        ];
        // TLSDESC resolver thunk bytes at image offset 0x1000 (real guest code):
        // ldr x0,[x0,#8]; ret
        module.mapped_image[0x1000..0x1004].copy_from_slice(&0xF940_0800u32.to_le_bytes());
        module.mapped_image[0x1004..0x1008].copy_from_slice(&0xD65F_03C0u32.to_le_bytes());
        let resolver_address = LOAD_BIAS + 0x1000 + 0x1000;
        linker.tlsdesc_resolvers.insert("libtls.so".to_string(), resolver_address);
        module.relocations = vec![
            tls_relocation(1030, 0x1100, 1, 0), // TPOFF
            tls_relocation(1028, 0x1108, 1, 0), // DTPMOD
            tls_relocation(1029, 0x1110, 1, 0), // DTPREL
            tls_relocation(1031, 0x1118, 1, 0), // TLSDESC (16 bytes)
        ];
        linker.modules.insert("libtls.so".to_string(), module);
        linker.loaded_order.push("libtls.so".to_string());

        let issues = linker.apply_relocations();
        assert!(issues.is_empty(), "{issues:?}");
        let module = &linker.modules["libtls.so"];
        assert_eq!(linker.tls_layout["libtls.so"], (1, 0, 32), "id 1, block at 0, 32 bytes");
        assert_eq!(linker.tls_total_size, 32);
        let image = &module.mapped_image;
        let tpoff = u64::from_le_bytes(image[0x1100..0x1108].try_into().unwrap());
        assert_eq!(tpoff, (0i64 + 4 - 32) as u64, "TPOFF = block_offset + st_value - tls_total");
        let dtpmod = u64::from_le_bytes(image[0x1108..0x1110].try_into().unwrap());
        assert_eq!(dtpmod, 1, "DTPMOD is the 1-based TLS module id");
        let dtprel = u64::from_le_bytes(image[0x1110..0x1118].try_into().unwrap());
        assert_eq!(dtprel, 4, "DTPREL is the offset within the module block");
        let resolver = u64::from_le_bytes(image[0x1118..0x1120].try_into().unwrap());
        assert_eq!(resolver, resolver_address, "TLSDESC word0 points at the resolver thunk");
        let value_word = u64::from_le_bytes(image[0x1120..0x1128].try_into().unwrap());
        assert_eq!(value_word, tpoff, "TLSDESC word1 carries the TP-relative offset");
        // Resolver thunk bytes are executable guest code, not a host pointer.
        assert_eq!(&image[0x1000..0x1008], &[0x00, 0x08, 0x40, 0xF9, 0xC0, 0x03, 0x5F, 0xD6]);
    }

    #[test]
    fn two_modules_get_separate_tls_blocks_and_ids() {
        let mut linker = NativeLinker::new();
        let mut first = tls_module("libfirst.so", Some((0x1800, 16, 32, 16)), &[("a", 0)]);
        first.dynamic_symbols = vec![
            DynamicSymbol { index: 0, name: String::new(), value: 0, size: 0, binding: 0, symbol_type: 0, section_index: 0 },
            DynamicSymbol { index: 1, name: "a".into(), value: 0, size: 4, binding: 1, symbol_type: 6, section_index: 1 },
        ];
        first.relocations = vec![tls_relocation(1030, 0x1100, 1, 0)];
        linker.modules.insert("libfirst.so".to_string(), first);
        let mut second = tls_module("libsecond.so", Some((0x1800, 32, 48, 32)), &[("b", 8)]);
        second.dynamic_symbols = vec![
            DynamicSymbol { index: 0, name: String::new(), value: 0, size: 0, binding: 0, symbol_type: 0, section_index: 0 },
            DynamicSymbol { index: 1, name: "b".into(), value: 8, size: 4, binding: 1, symbol_type: 6, section_index: 1 },
        ];
        second.relocations = vec![tls_relocation(1030, 0x1100, 1, 0)];
        linker.modules.insert("libsecond.so".to_string(), second);
        linker.loaded_order.push("libfirst.so".to_string());
        linker.loaded_order.push("libsecond.so".to_string());

        let issues = linker.apply_relocations();
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(linker.tls_layout["libfirst.so"], (1, 0, 32));
        assert_eq!(linker.tls_layout["libsecond.so"], (2, 32, 48), "second block starts at the 16-aligned end of the first");
        assert_eq!(linker.tls_total_size, 80);
        let first_tpoff = i64::from_le_bytes(linker.modules["libfirst.so"].mapped_image[0x1100..0x1108].try_into().unwrap());
        assert_eq!(first_tpoff, -80, "symbol a sits at block 0 + st_value 0 - tls_total 80");
        let second_tpoff = i64::from_le_bytes(linker.modules["libsecond.so"].mapped_image[0x1100..0x1108].try_into().unwrap());
        assert_eq!(second_tpoff, 32 + 8 - 80, "second module's symbol sits 40 bytes below TP");
    }

    #[test]
    fn unresolved_tls_import_fails_closed_and_keeps_image_transactional() {
        let mut linker = NativeLinker::new();
        let mut module = tls_module("libimporter.so", None, &[]);
        module.dynamic_symbols = vec![
            DynamicSymbol { index: 0, name: String::new(), value: 0, size: 0, binding: 0, symbol_type: 0, section_index: 0 },
            DynamicSymbol { index: 1, name: "foreign_counter".into(), value: 0, size: 4, binding: 1, symbol_type: 6, section_index: 0 },
        ];
        module.relocations = vec![tls_relocation(1030, 0x1100, 1, 0)];
        linker.modules.insert("libimporter.so".to_string(), module);
        linker.loaded_order.push("libimporter.so".to_string());
        let original = linker.modules["libimporter.so"].mapped_image.clone();

        let issues = linker.apply_relocations();
        assert!(issues.iter().any(|issue| issue.contains("foreign_counter")
            && issue.contains("not defined by any loaded module")), "{issues:?}");
        assert_eq!(linker.modules["libimporter.so"].mapped_image, original,
            "unresolved TLS relocation must not patch the image");
    }

    #[test]
    fn tls_relocation_referencing_module_without_template_fails_closed() {
        let mut linker = NativeLinker::new();
        let mut module = tls_module("libnotls.so", None, &[]);
        module.dynamic_symbols = vec![
            DynamicSymbol { index: 0, name: String::new(), value: 0, size: 0, binding: 0, symbol_type: 0, section_index: 0 },
            DynamicSymbol { index: 1, name: "local_counter".into(), value: 0, size: 4, binding: 1, symbol_type: 6, section_index: 1 },
        ];
        module.relocations = vec![tls_relocation(1030, 0x1100, 1, 0)];
        linker.modules.insert("libnotls.so".to_string(), module);
        linker.loaded_order.push("libnotls.so".to_string());
        let issues = linker.apply_relocations();
        assert!(issues.iter().any(|issue| issue.contains("no PT_TLS template")), "{issues:?}");
    }

    /// Builds a complete, valid little-endian ELF64 AArch64 shared library with a
    /// PT_TLS template, STT_TLS symbol, four TLS relocations and real TLS access
    /// code (MRS TPIDR_EL0), exercising the full load_library path.
    fn build_tls_test_elf() -> Vec<u8> {
        // PT_LOAD2 spans 0x2000..0x2810; the buffer must cover its full file range.
        let mut elf = vec![0u8; 0x2900];

        // ---- ELF header
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 2; // ELF64
        elf[5] = 1; // little endian
        elf[6] = 1; // version
        elf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        elf[18..20].copy_from_slice(&183u16.to_le_bytes()); // EM_AARCH64
        elf[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
        elf[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        elf[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
        elf[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        elf[56..58].copy_from_slice(&4u16.to_le_bytes()); // e_phnum

        fn phdr(elf: &mut [u8], index: usize, kind: u32, flags: u32, offset: u64, vaddr: u64, filesz: u64, memsz: u64, align: u64) {
            let p = 64 + index * 56;
            elf[p..p + 4].copy_from_slice(&kind.to_le_bytes());
            elf[p + 4..p + 8].copy_from_slice(&flags.to_le_bytes());
            elf[p + 8..p + 16].copy_from_slice(&offset.to_le_bytes());
            elf[p + 16..p + 24].copy_from_slice(&vaddr.to_le_bytes());
            elf[p + 24..p + 32].copy_from_slice(&vaddr.to_le_bytes()); // paddr = vaddr
            elf[p + 32..p + 40].copy_from_slice(&filesz.to_le_bytes());
            elf[p + 40..p + 48].copy_from_slice(&memsz.to_le_bytes());
            elf[p + 48..p + 56].copy_from_slice(&align.to_le_bytes());
        }
        phdr(&mut elf, 0, 1, 5, 0x1000, 0x1000, 0x200, 0x200, 0x1000); // PT_LOAD R+X
        phdr(&mut elf, 1, 1, 6, 0x2000, 0x2000, 0x810, 0x810, 0x1000); // PT_LOAD R+W
        phdr(&mut elf, 2, 2, 0, 0x2400, 0x2400, 0xA0, 0xA0, 8);        // PT_DYNAMIC
        phdr(&mut elf, 3, 7, 0, 0x2700, 0x2700, 0x10, 0x20, 0x10);     // PT_TLS

        // ---- guest code (vaddr 0x1000)
        // get_counter: ldr GOT; mrs TP; add; ldr w0; ret
        let code: [(usize, u32); 14] = [
            (0x1000, 0xD2CE_0010), // movz x16, #0x7000, lsl #32
            (0x1004, 0xF284_4010), // movk x16, #0x2200
            (0x1008, 0xF940_0200), // ldr x0, [x16]
            (0x100C, 0xD53B_D041), // mrs x1, tpidr_el0
            (0x1010, 0x8B00_0021), // add x1, x1, x0
            (0x1014, 0xB940_0020), // ldr w0, [x1]
            (0x1018, 0xD65F_03C0), // ret
            // set_counter: ldr TPOFF into x3 (the AAPCS argument in x0/w0 is
            // never touched); mrs TP; add; str w0; ret
            (0x1020, 0xD2CE_0010), // movz x16, #0x7000, lsl #32
            (0x1024, 0xF284_4010), // movk x16, #0x2200
            (0x1028, 0xF940_0203), // ldr x3, [x16]
            (0x102C, 0xD53B_D041), // mrs x1, tpidr_el0
            (0x1030, 0x8B03_0021), // add x1, x1, x3
            (0x1034, 0xB900_0020), // str w0, [x1]
            (0x1038, 0xD65F_03C0), // ret
        ];
        for (address, word) in code {
            elf[address..address + 4].copy_from_slice(&word.to_le_bytes());
        }

        // ---- dynamic symbols (vaddr 0x2000): null, counter(STT_TLS), get_counter, set_counter
        let symbols: [(usize, u32, u8, u16, u64, u64); 4] = [
            (0x2000, 0, 0, 0, 0, 0),
            (0x2018, 1, 0x16, 1, 4, 4),    // counter: GLOBAL|TLS, shndx=1, value=4
            (0x2030, 9, 0x12, 1, 0x1000, 0x1C), // get_counter
            (0x2048, 21, 0x12, 1, 0x1020, 0x20), // set_counter
        ];
        for (offset, name, info, shndx, value, size) in symbols {
            elf[offset..offset + 4].copy_from_slice(&name.to_le_bytes());
            elf[offset + 4] = info;
            elf[offset + 6..offset + 8].copy_from_slice(&shndx.to_le_bytes());
            elf[offset + 8..offset + 16].copy_from_slice(&value.to_le_bytes());
            elf[offset + 16..offset + 24].copy_from_slice(&size.to_le_bytes());
        }

        // ---- dynamic strings (vaddr 0x2060)
        let strings = b"\0counter\0get_counter\0set_counter\0";
        elf[0x2060..0x2060 + strings.len()].copy_from_slice(strings);

        // ---- DT_HASH (vaddr 0x20A0): nbucket=1, nchain=4
        elf[0x20A0..0x20A4].copy_from_slice(&1u32.to_le_bytes());
        elf[0x20A4..0x20A8].copy_from_slice(&4u32.to_le_bytes());

        // ---- RELA (vaddr 0x20C0): TPOFF, DTPMOD, DTPREL, TLSDESC against counter
        let relas: [(usize, u64, u64, i64); 4] = [
            (0x20C0, 0x2200, (1u64 << 32) | 1030, 0),
            (0x20D8, 0x2208, (1u64 << 32) | 1028, 0),
            (0x20F0, 0x2210, (1u64 << 32) | 1029, 0),
            (0x2200 - 0x20C0 + 0x20C0, 0x2218, (1u64 << 32) | 1031, 0),
        ];
        for (index, (entry, r_offset, r_info, r_addend)) in relas.iter().enumerate() {
            let offset = 0x20C0 + index * 24;
            elf[offset..offset + 8].copy_from_slice(&r_offset.to_le_bytes());
            elf[offset + 8..offset + 16].copy_from_slice(&r_info.to_le_bytes());
            elf[offset + 16..offset + 24].copy_from_slice(&r_addend.to_le_bytes());
        }

        // ---- dynamic table (file offset 0x2400)
        let tags: [(usize, i64, u64); 9] = [
            (0x2400, 4, 0x20A0),   // DT_HASH
            (0x2410, 5, 0x2060),   // DT_STRTAB
            (0x2420, 10, 0x40),    // DT_STRSZ
            (0x2430, 6, 0x2000),   // DT_SYMTAB
            (0x2440, 11, 24),      // DT_SYMENT
            (0x2450, 7, 0x20C0),   // DT_RELA
            (0x2460, 8, 96),       // DT_RELASZ
            (0x2470, 9, 24),      // DT_RELAENT
            (0x2480, 0, 0),        // DT_NULL
        ];
        for (offset, tag, value) in tags {
            elf[offset..offset + 8].copy_from_slice(&(tag as u64).to_le_bytes());
            elf[offset + 8..offset + 16].copy_from_slice(&value.to_le_bytes());
        }

        // ---- PT_TLS template (file/vaddr 0x2700): counter = 0x11223344 at offset 4
        elf[0x2704..0x2708].copy_from_slice(&0x1122_3344u32.to_le_bytes());

        elf
    }

    #[test]
    fn full_elf_library_with_pt_tls_loads_and_relocates() {
        let elf = build_tls_test_elf();
        let mut linker = NativeLinker::new();
        linker.load_library("libtls.so", &elf).expect("library loads");

        let (template, counter_offset, has_get_counter, exported_counter) = {
            let module = &linker.modules["libtls.so"];
            let template = module.tls_template.expect("PT_TLS recorded in the plan");
            (template, module.tls_symbols["counter"],
             module.exported_symbols.contains_key("get_counter"),
             module.exported_symbols.contains_key("counter"))
        };
        assert_eq!(template.image_offset, 0x2700, "image_virtual_start is 0 (16 KiB page floor)");
        assert_eq!(template.file_size, 0x10);
        assert_eq!(template.memory_size, 0x20);
        assert_eq!(template.alignment, 16);
        assert_eq!(counter_offset, 4, "STT_TLS symbol value is its template offset");
        assert!(!exported_counter, "TLS symbols must not be exported as guest addresses");
        assert!(has_get_counter);
        assert!(linker.tlsdesc_resolvers.contains_key("libtls.so"));

        let issues = linker.apply_relocations();
        assert!(issues.is_empty(), "{issues:?}");
        assert_eq!(linker.tls_layout["libtls.so"], (1, 0, 32));
        assert_eq!(linker.tls_total_size, 32);

        let image = linker.modules["libtls.so"].mapped_image.clone();
        let tpoff = i64::from_le_bytes(image[0x2200..0x2208].try_into().unwrap());
        assert_eq!(tpoff, 4 - 32, "TPOFF = st_value + block_offset - tls_total");
        let dtpmod = u64::from_le_bytes(image[0x2208..0x2210].try_into().unwrap());
        assert_eq!(dtpmod, 1);
        let dtprel = u64::from_le_bytes(image[0x2210..0x2218].try_into().unwrap());
        assert_eq!(dtprel, 4);
        let resolver = u64::from_le_bytes(image[0x2218..0x2220].try_into().unwrap());
        assert_eq!(resolver, *linker.tlsdesc_resolvers.get("libtls.so").unwrap());
        let resolver_offset = (resolver - LOAD_BIAS) as usize;
        assert_eq!(&image[resolver_offset..resolver_offset + 8],
            &[0x00, 0x08, 0x40, 0xF9, 0xC0, 0x03, 0x5F, 0xD6],
            "TLSDESC resolver is ldr x0,[x0,#8]; ret guest code");
        let descriptor_value = i64::from_le_bytes(image[0x2220..0x2228].try_into().unwrap());
        assert_eq!(descriptor_value, tpoff);
    }

    #[test]
    fn shared_process_runs_real_tls_access_code_on_main_and_guest_threads() {
        let elf = build_tls_test_elf();
        let mut linker = NativeLinker::new();
        linker.load_library("libtls.so", &elf).expect("library loads");
        assert!(linker.apply_relocations().is_empty());
        let mut process = build_native_guest_process(&linker).expect("process builds");

        // Main thread TP: launcher sets native_cpu.tpidr_el0 = process.tls_tp.
        assert!(process.tls_tp != 0);
        assert_eq!(process.tls_total_size, 32);
        assert_eq!(process.tls_region_base, process.tls_tp - 32);

        // The template value must be live at TP + TPOFF (= region_base + st_value).
        let counter_address = process.tls_tp.wrapping_add((4 - 32) as u64);
        assert_eq!(process.memory.read_u32(counter_address).unwrap(), 0x1122_3344,
            "main-thread TLS block carries the initialized template");

        let mut cpu = crate::arm64_guest::Arm64Cpu::default();
        cpu.tpidr_el0 = process.tls_tp;
        process.run_export("libtls.so", "get_counter", &[], &mut cpu, 64).expect("get_counter runs");
        assert_eq!(cpu.x[0] as u32, 0x1122_3344, "MRS TPIDR_EL0 + TPOFF resolves the counter");

        cpu = crate::arm64_guest::Arm64Cpu::default();
        cpu.tpidr_el0 = process.tls_tp;
        process.run_export("libtls.so", "set_counter", &[0x55AA_66BB], &mut cpu, 64).expect("set_counter runs");
        assert_eq!(process.memory.read_u32(counter_address).unwrap(), 0x55AA_66BB);

        cpu = crate::arm64_guest::Arm64Cpu::default();
        cpu.tpidr_el0 = process.tls_tp;
        process.run_export("libtls.so", "get_counter", &[], &mut cpu, 64).expect("get_counter re-runs");
        assert_eq!(cpu.x[0] as u32, 0x55AA_66BB, "the write through the TLS descriptor went to the main-thread block");

        // A guest thread gets its OWN block with a fresh template copy and its own TP.
        let entry = process.module_exports["libtls.so"]["get_counter"];
        let thread_id = process.create_guest_thread(entry, 0, 16 * 1024, 4096).expect("guest thread created");
        let (thread_tp, thread_tls_base) = process.guest_thread_tls(thread_id).expect("thread record");
        assert_eq!(thread_tp, thread_tls_base + 32, "thread TP sits above its TLS block");
        let thread_counter = thread_tp.wrapping_add((4 - 32) as u64);
        assert_eq!(process.memory.read_u32(thread_counter).unwrap(), 0x1122_3344,
            "per-thread template copy, not the main thread's value 0x55AA66BB");
    }
}

/// A3 staging-image release coverage.
#[cfg(test)]
mod staging_release_tests {
    use super::*;
    use crate::native_execution::NativeExecutionError;
    use crate::native_process_linker::build_native_guest_process;
    use stride_native_loader::NativeImagePlan;

    fn module(name: &str) -> LoadedNativeModule {
        let load_bias = 0x0000_7000_0000_0000u64;
        LoadedNativeModule {
            name: name.to_string(),
            architecture: ElfArchitecture::Aarch64,
            plan: NativeImagePlan { load_bias, image_virtual_start: 0, image_size: 16, pages: Vec::new(), segment_copies: Vec::new(), architecture: ElfArchitecture::Aarch64, tls_template: None },
            mapped_image: vec![0x42; 16],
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
        }
    }

    #[test]
    fn release_staging_images_drops_buffers_and_blocks_rebuilds() {
        let mut linker = NativeLinker::new();
        linker.modules.insert("liba.so".to_string(), module("liba.so"));
        linker.modules.insert("libb.so".to_string(), module("libb.so"));
        linker.loaded_order.push("liba.so".to_string());
        linker.loaded_order.push("libb.so".to_string());
        assert_eq!(linker.staging_bytes(), 32);

        // A process built before the release owns the bytes and reports residency.
        let process = build_native_guest_process(&linker).expect("process builds");
        assert!(process.resident_bytes() >= 32);

        let released = linker.release_staging_images();
        assert_eq!(released, 32, "exact released byte count");
        assert_eq!(linker.staging_bytes(), 0);
        assert!(linker.staging_images_released);
        assert!(linker.modules["liba.so"].mapped_image.is_empty());

        // Rebuilding from released buffers fails closed with a clear reason.
        let error = build_native_guest_process(&linker).unwrap_err();
        assert!(matches!(error, NativeExecutionError::DynamicInfo(ref message)
            if message.contains("staging image was already released")), "{error:?}");
    }

    #[test]
    fn release_reports_saturating_totals_for_oversized_images() {
        let mut linker = NativeLinker::new();
        let mut huge = module("libhuge.so");
        huge.mapped_image = vec![0u8; 64 * 1024 * 1024];
        huge.plan.image_size = huge.mapped_image.len() as u64;
        linker.modules.insert("libhuge.so".to_string(), huge);
        linker.loaded_order.push("libhuge.so".to_string());
        assert_eq!(linker.staging_bytes(), 64 * 1024 * 1024);
        let released = linker.release_staging_images();
        assert_eq!(released, 64 * 1024 * 1024);
    }
}
