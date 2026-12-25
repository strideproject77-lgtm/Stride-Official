//! Runs translated ARM64 blocks on behalf of the guest interpreter.
//!
//! The interpreter stays the reference: it calls [`run_blocks`] only at basic-block heads, and
//! anything the translator cannot do (system calls, SIMD/FP, partial pages, faults) leaves the
//! block *before* that instruction so the interpreter executes it exactly as it always did.
//!
//! Nothing here is active unless [`enable`] succeeded on this device (it executes a real stub
//! first) or a test attached an executor to one `GuestMemory`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::arm64_guest::{Arm64Cpu, GuestMemory};
use crate::arm64_jit::*;

/// Words of the state block shared with generated code.
pub const STATE_WORDS: usize = STATE_SIZE_BYTES / 8;
/// Visits to a block head before it is translated.
const HOT_THRESHOLD: u32 = 16;

/// Installs and runs host code. The device implementation uses executable memory; tests use the
/// interpreter itself as the "host CPU", so the same dispatcher is verified on any machine.
pub trait BlockExecutor: Send {
    /// Copies `code` into executable storage. `None` means the arena is full.
    fn install(&mut self, code: &[u8]) -> Option<u64>;
    /// Drops all installed code and changes [`BlockExecutor::epoch`].
    fn reset(&mut self);
    fn epoch(&self) -> u64;
    /// Runs the block at `handle`. `state[16..]` pointer words are filled in by the executor.
    fn execute(&mut self, handle: u64, state: &mut [u64; STATE_WORDS], guest: &mut [u8], guest_base: u64, pages: &[u8]);
}

pub type SharedExecutor = Arc<Mutex<dyn BlockExecutor>>;

static DEFAULT_EXECUTOR: Mutex<Option<SharedExecutor>> = Mutex::new(None);

static BLOCKS_COMPILED: AtomicU64 = AtomicU64::new(0);
static NATIVE_INSTRUCTIONS: AtomicU64 = AtomicU64::new(0);
static BLOCK_ENTRIES: AtomicU64 = AtomicU64::new(0);
static SIDE_EXITS: AtomicU64 = AtomicU64::new(0);
static FLUSHES: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Cold(u32),
    Ready { handle: u64, instructions: u64 },
    Untranslatable,
}

/// JIT state owned by one `GuestMemory`: translations are only valid for its bytes.
#[derive(Clone)]
pub struct JitAttachment {
    executor: SharedExecutor,
    slots: HashMap<u64, Slot>,
    epoch: u64,
    /// One permission byte per 4 KiB guest page; empty until first use.
    pub(crate) pages: Vec<u8>,
}

impl std::fmt::Debug for JitAttachment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "JitAttachment({} blocks)", self.slots.len())
    }
}
impl PartialEq for JitAttachment {
    fn eq(&self, _: &Self) -> bool { true }
}
impl Eq for JitAttachment {}

impl JitAttachment {
    pub fn new(executor: SharedExecutor) -> Self {
        Self { executor, slots: HashMap::new(), epoch: 0, pages: Vec::new() }
    }

    /// Permissions or mappings changed: every translation and the page table are stale.
    pub(crate) fn invalidate(&mut self) {
        self.slots.clear();
        self.pages.clear();
    }
}

/// The attachment new guest memories receive (`None` until [`enable_with`]).
pub fn default_attachment() -> Option<Box<JitAttachment>> {
    let executor = DEFAULT_EXECUTOR.lock().unwrap_or_else(|p| p.into_inner()).clone()?;
    Some(Box::new(JitAttachment::new(executor)))
}

pub fn enable_with(executor: SharedExecutor) {
    *DEFAULT_EXECUTOR.lock().unwrap_or_else(|p| p.into_inner()) = Some(executor);
}

/// Memories created afterwards run interpreter-only.
pub fn disable() {
    *DEFAULT_EXECUTOR.lock().unwrap_or_else(|p| p.into_inner()) = None;
}

pub fn is_enabled() -> bool {
    DEFAULT_EXECUTOR.lock().unwrap_or_else(|p| p.into_inner()).is_some()
}

/// Allocates device executable memory, proves it by running a stub, and enables the engine.
/// `debugger_protocol` selects the iOS 26 TXM path (only after the capability probe proved it).
pub fn enable(debugger_protocol: bool) -> Result<(), String> {
    let executor = host::DeviceExecutor::new(debugger_protocol)?;
    enable_with(Arc::new(Mutex::new(executor)));
    Ok(())
}

pub fn stats_line() -> String {
    format!(
        "[EVENT] JIT_ENGINE enabled={} blocks={} entries={} native_instructions={} side_exits={} flushes={}",
        is_enabled(),
        BLOCKS_COMPILED.load(Ordering::Relaxed),
        BLOCK_ENTRIES.load(Ordering::Relaxed),
        NATIVE_INSTRUCTIONS.load(Ordering::Relaxed),
        SIDE_EXITS.load(Ordering::Relaxed),
        FLUSHES.load(Ordering::Relaxed),
    )
}

/// What one dispatch did.
pub struct BlockRun {
    pub instructions: u64,
    /// The instruction at the new PC is one the translator cannot run, so the one after it is a
    /// block head again.
    pub side_exit: bool,
}

/// Runs as many translated blocks as possible starting at `cpu.pc`.
pub(crate) fn run_blocks(
    cpu: &mut Arm64Cpu,
    memory: &mut GuestMemory,
    return_address: Option<u64>,
    budget: u64,
) -> BlockRun {
    let none = BlockRun { instructions: 0, side_exit: false };
    // Without enforced protections a guest store could rewrite code under a translation.
    if !memory.strict_protections_enabled() {
        return none;
    }
    let Some(mut jit) = memory.take_jit() else { return none };
    let run = dispatch(&mut jit, cpu, memory, return_address, budget);
    memory.put_jit(jit);
    run
}

fn dispatch(
    jit: &mut JitAttachment,
    cpu: &mut Arm64Cpu,
    memory: &mut GuestMemory,
    return_address: Option<u64>,
    budget: u64,
) -> BlockRun {
    let executor = jit.executor.clone();
    let mut executor = executor.lock().unwrap_or_else(|p| p.into_inner());
    if jit.epoch != executor.epoch() {
        jit.slots.clear();
        jit.epoch = executor.epoch();
    }
    if jit.pages.is_empty() {
        jit.pages = memory.jit_page_table();
    }

    let mut state = [0u64; STATE_WORDS];
    state[..31].copy_from_slice(&cpu.x);
    state[STATE_OFF_SP / 8] = cpu.sp;
    state[STATE_OFF_PC / 8] = cpu.pc;
    state[STATE_OFF_NZCV / 8] = Arm64BlockState::pack_flags(cpu.flags);

    let guest_base = memory.base();
    let mut done = 0u64;
    let mut side_exit = false;
    loop {
        let pc = state[STATE_OFF_PC / 8];
        if return_address == Some(pc) || done >= budget || pc & 3 != 0 {
            break;
        }
        let slot = jit.slots.entry(pc).or_insert(Slot::Cold(0));
        if let Slot::Cold(visits) = slot {
            *visits += 1;
            if *visits < HOT_THRESHOLD {
                break;
            }
            *slot = translate(&mut *executor, memory, pc, return_address);
            if executor.epoch() != jit.epoch {
                // The arena was flushed while installing: only the new block survives.
                let fresh = *slot;
                jit.slots.clear();
                jit.epoch = executor.epoch();
                jit.slots.insert(pc, fresh);
            }
        }
        let (handle, instructions) = match jit.slots.get(&pc) {
            Some(&Slot::Ready { handle, instructions }) => (handle, instructions),
            Some(Slot::Untranslatable) => { side_exit = true; break; }
            _ => break,
        };
        if instructions > budget - done {
            break;
        }
        state[STATE_OFF_BUDGET / 8] = budget - done;
        executor.execute(handle, &mut state, memory.jit_bytes(), guest_base, &jit.pages);
        BLOCK_ENTRIES.fetch_add(1, Ordering::Relaxed);
        let ran = (budget - done).saturating_sub(state[STATE_OFF_BUDGET / 8]);
        done += ran;
        NATIVE_INSTRUCTIONS.fetch_add(ran, Ordering::Relaxed);
        if BlockExitReason::from_u64(state[STATE_OFF_EXIT / 8]) == BlockExitReason::DeoptUnsupported {
            SIDE_EXITS.fetch_add(1, Ordering::Relaxed);
            side_exit = true;
            break;
        }
    }

    cpu.x.copy_from_slice(&state[..31]);
    cpu.sp = state[STATE_OFF_SP / 8];
    cpu.pc = state[STATE_OFF_PC / 8];
    cpu.flags = Arm64BlockState::unpack_flags(state[STATE_OFF_NZCV / 8]);
    cpu.instructions_executed = cpu.instructions_executed.saturating_add(done);
    BlockRun { instructions: done, side_exit }
}

fn translate(
    executor: &mut dyn BlockExecutor,
    memory: &GuestMemory,
    pc: u64,
    return_address: Option<u64>,
) -> Slot {
    let mut words = Vec::with_capacity(64);
    for index in 0..64u64 {
        let address = pc.wrapping_add(index * 4);
        if return_address == Some(address) {
            break;
        }
        match memory.jit_fetch(address) {
            Some(word) => words.push(word),
            None => break,
        }
    }
    if words.is_empty() {
        return Slot::Untranslatable;
    }
    let block = compile_arm64_block(pc, &words);
    // Entering native code costs more than interpreting a couple of instructions.
    if block.guest_instructions == 0 || (block.terminates_with_deopt && block.guest_instructions < 4) {
        return Slot::Untranslatable;
    }
    let handle = match executor.install(&block.code) {
        Some(handle) => handle,
        None => {
            executor.reset();
            FLUSHES.fetch_add(1, Ordering::Relaxed);
            match executor.install(&block.code) {
                Some(handle) => handle,
                None => return Slot::Untranslatable,
            }
        }
    };
    BLOCKS_COMPILED.fetch_add(1, Ordering::Relaxed);
    Slot::Ready { handle, instructions: block.guest_instructions as u64 }
}

/// Times the same guest loop (load, add, store, branch) interpreted and translated.
pub fn benchmark_line() -> String {
    use crate::arm64_guest::{run_aarch64, MemoryProtection};
    const ITERATIONS: u64 = 300_000;
    let words: [u32; 7] = [
        0xF940_0022, // LDR  X2, [X1]
        0x8B00_0042, // ADD  X2, X2, X0
        0xF900_0022, // STR  X2, [X1]
        0xF100_0400, // SUBS X0, X0, #1
        0x54FF_FF81, // B.NE -16
        0xF940_0020, // LDR  X0, [X1]
        0xD65F_03C0, // RET
    ];
    let run = |attachment: Option<Box<JitAttachment>>| -> Result<(u64, std::time::Duration), String> {
        let mut bytes = vec![0u8; 0x3000];
        for (i, word) in words.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        let mut memory = GuestMemory::from_bytes(0x10000, bytes).map_err(|e| format!("{e:?}"))?;
        memory.set_jit(attachment);
        memory.map_protection(0x10000, 0x1000, MemoryProtection { readable: true, writable: false, executable: true }).map_err(|e| format!("{e:?}"))?;
        memory.map_protection(0x11000, 0x2000, MemoryProtection { readable: true, writable: true, executable: false }).map_err(|e| format!("{e:?}"))?;
        memory.enable_strict_protections();
        let mut cpu = Arm64Cpu { pc: 0x10000, ..Default::default() };
        cpu.x[0] = ITERATIONS;
        cpu.x[1] = 0x11000;
        let started = std::time::Instant::now();
        run_aarch64(&mut cpu, &mut memory, 0x10000, ITERATIONS * 5 + 16).map_err(|e| format!("{e:?}"))?;
        Ok((cpu.x[0], started.elapsed()))
    };
    let interpreted = run(None);
    let translated = match default_attachment() {
        Some(attachment) => run(Some(attachment)),
        None => return match interpreted {
            Ok((_, time)) => format!("[EVENT] JIT_BENCHMARK interpreter_ms={:.2} jit=disabled", time.as_secs_f64() * 1000.0),
            Err(error) => format!("[EVENT] JIT_BENCHMARK failed={error}"),
        },
    };
    match (interpreted, translated) {
        (Ok((a, slow)), Ok((b, fast))) => format!(
            "[EVENT] JIT_BENCHMARK interpreter_ms={:.2} jit_ms={:.2} speedup={:.2}x results_match={}",
            slow.as_secs_f64() * 1000.0,
            fast.as_secs_f64() * 1000.0,
            slow.as_secs_f64() / fast.as_secs_f64().max(1e-9),
            a == b
        ),
        (a, b) => format!("[EVENT] JIT_BENCHMARK failed={:?}/{:?}", a.err(), b.err()),
    }
}

/// Executable memory on arm64 Apple hosts.
pub mod host {
    use super::{BlockExecutor, STATE_WORDS};

    #[cfg(not(all(target_arch = "aarch64", any(target_os = "macos", target_os = "ios"))))]
    pub struct DeviceExecutor;

    #[cfg(not(all(target_arch = "aarch64", any(target_os = "macos", target_os = "ios"))))]
    impl DeviceExecutor {
        pub fn new(_debugger_protocol: bool) -> Result<Self, String> {
            Err("JIT needs an arm64 Apple device".into())
        }
    }

    #[cfg(not(all(target_arch = "aarch64", any(target_os = "macos", target_os = "ios"))))]
    impl BlockExecutor for DeviceExecutor {
        fn install(&mut self, _code: &[u8]) -> Option<u64> { None }
        fn reset(&mut self) {}
        fn epoch(&self) -> u64 { 0 }
        fn execute(&mut self, _: u64, _: &mut [u64; STATE_WORDS], _: &mut [u8], _: u64, _: &[u8]) {}
    }

    #[cfg(all(target_arch = "aarch64", any(target_os = "macos", target_os = "ios")))]
    pub use apple::DeviceExecutor;

    #[cfg(all(target_arch = "aarch64", any(target_os = "macos", target_os = "ios")))]
    mod apple {
        use super::{BlockExecutor, STATE_WORDS};
        use crate::arm64_jit::{STATE_OFF_GUEST_BASE, STATE_OFF_HOST_BASE, STATE_OFF_PAGES, STATE_OFF_TABLE};
        use std::os::raw::{c_int, c_void};

        const ARENA_BYTES: usize = 16 * 1024 * 1024;
        const PROT_READ: c_int = 1;
        const PROT_WRITE: c_int = 2;
        const PROT_EXEC: c_int = 4;
        const MAP_PRIVATE: c_int = 0x0002;
        const MAP_ANON: c_int = 0x1000;
        const MAP_JIT: c_int = 0x0800;
        const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;

        extern "C" {
            fn mmap(addr: *mut c_void, length: usize, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void;
            fn munmap(addr: *mut c_void, length: usize) -> c_int;
            fn mprotect(addr: *mut c_void, length: usize, prot: c_int) -> c_int;
            fn dlsym(handle: *mut c_void, symbol: *const u8) -> *mut c_void;
            fn getpagesize() -> c_int;
            fn sys_icache_invalidate(start: *mut c_void, length: usize);
            static mach_task_self_: u32;
            fn vm_remap(
                target_task: u32, target_address: *mut usize, size: usize, mask: usize, flags: c_int,
                source_task: u32, source_address: usize, copy: u32,
                current_protection: *mut i32, maximum_protection: *mut i32, inheritance: u32,
            ) -> c_int;
        }

        #[derive(Clone, Copy)]
        enum Mode {
            /// One RWX MAP_JIT mapping (entitlement-style installs).
            MapJit,
            /// RW while writing, RX while running (debugger attached, jailbreak).
            Toggle,
            /// Separate writable and executable views (iOS 26 TXM, debugger-prepared region).
            DualView,
        }

        pub struct DeviceExecutor {
            write: *mut u8,
            exec: *mut u8,
            used: usize,
            epoch: u64,
            mode: Mode,
        }

        // The pointers refer to process-wide mappings; all access is behind the engine mutex.
        unsafe impl Send for DeviceExecutor {}

        impl DeviceExecutor {
            pub fn new(debugger_protocol: bool) -> Result<Self, String> {
                let mut executor = if debugger_protocol {
                    Self::dual_view()?
                } else {
                    Self::mapped()?
                };
                // mov x0, #42 ; ret
                let stub = [0x40u8, 0x05, 0x80, 0xD2, 0xC0, 0x03, 0x5F, 0xD6];
                let handle = executor.install(&stub).ok_or("could not write executable memory")?;
                let entry: extern "C" fn() -> u64 = unsafe { std::mem::transmute(handle as usize) };
                if entry() != 42 {
                    return Err("executable memory returned a wrong value".into());
                }
                executor.used = 0;
                Ok(executor)
            }

            fn mapped() -> Result<Self, String> {
                unsafe {
                    let failed = -1isize as *mut c_void;
                    let rwx = mmap(std::ptr::null_mut(), ARENA_BYTES, PROT_READ | PROT_WRITE | PROT_EXEC, MAP_PRIVATE | MAP_ANON | MAP_JIT, -1, 0);
                    if rwx != failed {
                        return Ok(Self { write: rwx.cast(), exec: rwx.cast(), used: 0, epoch: 1, mode: Mode::MapJit });
                    }
                    let rw = mmap(std::ptr::null_mut(), ARENA_BYTES, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0);
                    if rw == failed {
                        return Err("mmap refused the code arena".into());
                    }
                    if mprotect(rw, ARENA_BYTES, PROT_READ | PROT_EXEC) != 0 {
                        munmap(rw, ARENA_BYTES);
                        return Err("the system refused to make memory executable (JIT is not enabled)".into());
                    }
                    Ok(Self { write: rw.cast(), exec: rw.cast(), used: 0, epoch: 1, mode: Mode::Toggle })
                }
            }

            fn dual_view() -> Result<Self, String> {
                let exec = crate::jit_capability::txm_prepare_region(std::ptr::null_mut(), ARENA_BYTES);
                if exec.is_null() || exec as isize == -1 {
                    return Err("the debug server did not prepare a code region".into());
                }
                let mut write = 0usize;
                let (mut current, mut maximum) = (0i32, 0i32);
                unsafe {
                    let status = vm_remap(mach_task_self_, &mut write, ARENA_BYTES, 0, 1, mach_task_self_, exec as usize, 0, &mut current, &mut maximum, 2);
                    if status != 0 || mprotect(write as *mut c_void, ARENA_BYTES, PROT_READ | PROT_WRITE) != 0 {
                        return Err(format!("could not create a writable view of the code region (status {status})"));
                    }
                }
                Ok(Self { write: write as *mut u8, exec: exec.cast(), used: 0, epoch: 1, mode: Mode::DualView })
            }

            fn write_protect(&self, executable: bool) {
                unsafe {
                    let symbol = dlsym(RTLD_DEFAULT, b"pthread_jit_write_protect_np\0".as_ptr());
                    if !symbol.is_null() {
                        let toggle: extern "C" fn(c_int) = std::mem::transmute(symbol);
                        toggle(executable as c_int);
                    }
                }
            }
        }

        impl BlockExecutor for DeviceExecutor {
            fn install(&mut self, code: &[u8]) -> Option<u64> {
                let start = (self.used + 15) & !15;
                let end = start.checked_add(code.len())?;
                if end > ARENA_BYTES {
                    return None;
                }
                unsafe {
                    let page = getpagesize() as usize;
                    let first = start & !(page - 1);
                    let length = ((end + page - 1) & !(page - 1)) - first;
                    match self.mode {
                        Mode::MapJit => self.write_protect(false),
                        Mode::Toggle => {
                            if mprotect(self.write.add(first).cast(), length, PROT_READ | PROT_WRITE) != 0 {
                                return None;
                            }
                        }
                        Mode::DualView => {}
                    }
                    std::ptr::copy_nonoverlapping(code.as_ptr(), self.write.add(start), code.len());
                    match self.mode {
                        Mode::MapJit => self.write_protect(true),
                        Mode::Toggle => {
                            if mprotect(self.write.add(first).cast(), length, PROT_READ | PROT_EXEC) != 0 {
                                return None;
                            }
                        }
                        Mode::DualView => {}
                    }
                    sys_icache_invalidate(self.exec.add(start).cast(), code.len());
                }
                self.used = end;
                Some(self.exec as u64 + start as u64)
            }

            fn reset(&mut self) {
                self.used = 0;
                self.epoch += 1;
            }

            fn epoch(&self) -> u64 {
                self.epoch
            }

            fn execute(&mut self, handle: u64, state: &mut [u64; STATE_WORDS], guest: &mut [u8], guest_base: u64, pages: &[u8]) {
                state[STATE_OFF_HOST_BASE / 8] = guest.as_mut_ptr() as u64;
                state[STATE_OFF_GUEST_BASE / 8] = guest_base;
                state[STATE_OFF_PAGES / 8] = pages.len() as u64;
                state[STATE_OFF_TABLE / 8] = pages.as_ptr() as u64;
                // SAFETY: `handle` is a block installed in this arena by `install`; blocks follow
                // the C ABI, use only caller-saved registers and touch only the state block and
                // guest pages the table permits.
                unsafe {
                    let entry: extern "C" fn(*mut u64) -> u64 = std::mem::transmute(handle as usize);
                    entry(state.as_mut_ptr());
                }
            }
        }

        impl Drop for DeviceExecutor {
            fn drop(&mut self) {
                unsafe {
                    munmap(self.write.cast(), ARENA_BYTES);
                    if matches!(self.mode, Mode::DualView) {
                        munmap(self.exec.cast(), ARENA_BYTES);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
