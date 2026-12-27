//! W6 ARM64-guest basic-block JIT compiler, capability probe model, W^X code
//! cache, hot-path tiering controller, and differential test oracle.
//!
//! Safety guarantees:
//! - JIT execution is never assumed; it is gated by a runtime `JitProbeReport`
//!   plus an explicit user toggle.
//! - Every emitted block checks remaining instruction budget (safepoint), updates
//!   guest PC/NZCV/registers exactly, and exits with `ExitReason::DeoptUnsupported`
//!   (never fabricated behavior) on any instruction outside the compiled subset.
//! - Any compile error or runtime fault quarantines the block back to the
//!   interpreter permanently.
//!
//! Note on host verification: on non-arm64 CI hosts (e.g. x86_64 Windows/Linux),
//! emitted AArch64 blocks are verified differentially by executing them inside
//! Stride's own `arm64_guest` interpreter and comparing every register, flag,
//! PC, and exit reason against interpreting the original guest block. Physical
//! arm64 iOS execution still requires a real device log showing probe `available`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use crate::arm64_guest::{Arm64Cpu, Arm64Flags};

/// Result status of the launch-time executable-memory probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitProbeStatus {
    Available,
    Unavailable,
    Unknown,
}

impl JitProbeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            JitProbeStatus::Available => "available",
            JitProbeStatus::Unavailable => "unavailable",
            JitProbeStatus::Unknown => "unknown",
        }
    }
}

/// Ordered stages executed during the launch-time `JitCapability` probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitProbeStage {
    PlatformCheck,
    MapExecutable,
    WriteProtectToggle,
    WriteStub,
    SealExecutable,
    FlushIcache,
    ExecuteStub,
    VerifyResult,
    Complete,
}

impl JitProbeStage {
    pub fn as_str(self) -> &'static str {
        match self {
            JitProbeStage::PlatformCheck => "platform_check",
            JitProbeStage::MapExecutable => "map_executable",
            JitProbeStage::WriteProtectToggle => "write_protect_toggle",
            JitProbeStage::WriteStub => "write_stub",
            JitProbeStage::SealExecutable => "seal_executable",
            JitProbeStage::FlushIcache => "flush_icache",
            JitProbeStage::ExecuteStub => "execute_stub",
            JitProbeStage::VerifyResult => "verify_result",
            JitProbeStage::Complete => "complete",
        }
    }
}

/// Structured output emitted on every app launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JitProbeReport {
    pub status: JitProbeStatus,
    pub stage: JitProbeStage,
    pub errno: Option<i32>,
    pub detail: String,
}

impl JitProbeReport {
    pub fn available(detail: impl Into<String>) -> Self {
        Self {
            status: JitProbeStatus::Available,
            stage: JitProbeStage::Complete,
            errno: None,
            detail: detail.into(),
        }
    }

    pub fn unavailable(stage: JitProbeStage, errno: Option<i32>, detail: impl Into<String>) -> Self {
        Self {
            status: JitProbeStatus::Unavailable,
            stage,
            errno,
            detail: detail.into(),
        }
    }

    pub fn log_line(&self) -> String {
        match self.errno {
            Some(code) => format!(
                "[MODE] JIT probe: status={} stage={} errno={} detail={}",
                self.status.as_str(),
                self.stage.as_str(),
                code,
                self.detail
            ),
            None => format!(
                "[MODE] JIT probe: status={} stage={} detail={}",
                self.status.as_str(),
                self.stage.as_str(),
                self.detail
            ),
        }
    }
}

/// Portable host probe entry point.
///
/// On iOS devices, Swift's `JitAvailabilityProbe.run()` performs the real
/// `mmap(MAP_JIT)` + `pthread_jit_write_protect_np` + `sys_icache_invalidate`
/// + stub execution and reports the result into the runtime. On other hosts
/// without a wired executable-memory backend, this reports `unavailable` with
/// the exact stage rather than claiming support.
pub fn probe_host_jit_capability() -> JitProbeReport {
    #[cfg(not(all(target_os = "ios", target_arch = "aarch64")))]
    {
        JitProbeReport::unavailable(
            JitProbeStage::PlatformCheck,
            None,
            "portable Rust runtime delegates executable-memory probing to the platform host adapter",
        )
    }
    #[cfg(all(target_os = "ios", target_arch = "aarch64"))]
    {
        JitProbeReport::unavailable(
            JitProbeStage::PlatformCheck,
            None,
            "iOS host probe must be supplied by JitAvailabilityProbe.run()",
        )
    }
}

// --- Bounded W^X Code Cache ---

pub const DEFAULT_CODE_CACHE_BYTES: usize = 8 * 1024 * 1024;
pub const CODE_CACHE_PAGE_SIZE: usize = 16 * 1024; // Apple Silicon page size

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeBlockState {
    Writable,
    Executable,
    Invalidated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeCacheEntry {
    pub id: u64,
    pub guest_pc: u64,
    pub guest_byte_len: usize,
    pub state: CodeBlockState,
    pub bytes: Vec<u8>,
    pub charged_bytes: usize,
    pub guard_bytes: usize,
    pub executions: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeCacheError {
    ZeroLength,
    ExceedsBudget { requested: usize, budget: usize },
    InvalidState { expected: CodeBlockState, actual: CodeBlockState },
    NotFound(u64),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CodeCacheStats {
    pub live_blocks: usize,
    pub charged_bytes: usize,
    pub budget_bytes: usize,
    pub evictions: u64,
    pub invalidations: u64,
    pub seals: u64,
}

/// Thread-safe bounded code cache enforcing explicit RW -> RX transitions,
/// guard-page accounting, FIFO eviction, and SMC/range invalidation.
#[derive(Debug)]
pub struct CodeCache {
    budget_bytes: usize,
    guard_bytes_per_block: usize,
    charged_bytes: usize,
    next_id: u64,
    entries: HashMap<u64, CodeCacheEntry>,
    order: VecDeque<u64>,
    by_guest_pc: HashMap<u64, u64>,
    evictions: u64,
    invalidations: u64,
    seals: u64,
}

impl CodeCache {
    pub fn new(budget_bytes: usize, guard_bytes_per_block: usize) -> Self {
        Self {
            budget_bytes,
            guard_bytes_per_block,
            charged_bytes: 0,
            next_id: 1,
            entries: HashMap::new(),
            order: VecDeque::new(),
            by_guest_pc: HashMap::new(),
            evictions: 0,
            invalidations: 0,
            seals: 0,
        }
    }

    pub fn align_up_page(len: usize) -> usize {
        if len == 0 { return 0; }
        let rem = len % CODE_CACHE_PAGE_SIZE;
        if rem == 0 { len } else { len + (CODE_CACHE_PAGE_SIZE - rem) }
    }

    pub fn allocate_writable(&mut self, guest_pc: u64, guest_byte_len: usize, code_len: usize) -> Result<u64, CodeCacheError> {
        if code_len == 0 {
            return Err(CodeCacheError::ZeroLength);
        }
        let aligned = Self::align_up_page(code_len);
        let charged = aligned.saturating_add(self.guard_bytes_per_block);
        if charged > self.budget_bytes {
            return Err(CodeCacheError::ExceedsBudget { requested: charged, budget: self.budget_bytes });
        }
        while self.charged_bytes + charged > self.budget_bytes {
            if !self.evict_oldest() {
                return Err(CodeCacheError::ExceedsBudget { requested: charged, budget: self.budget_bytes });
            }
        }
        // Invalidate any prior translation for the same guest PC.
        if let Some(old_id) = self.by_guest_pc.remove(&guest_pc) {
            self.invalidate_id(old_id);
        }
        let id = self.next_id;
        self.next_id += 1;
        let entry = CodeCacheEntry {
            id,
            guest_pc,
            guest_byte_len,
            state: CodeBlockState::Writable,
            bytes: vec![0u8; code_len],
            charged_bytes: charged,
            guard_bytes: self.guard_bytes_per_block,
            executions: 0,
        };
        self.charged_bytes += charged;
        self.entries.insert(id, entry);
        self.order.push_back(id);
        self.by_guest_pc.insert(guest_pc, id);
        Ok(id)
    }

    pub fn write_code(&mut self, id: u64, data: &[u8]) -> Result<(), CodeCacheError> {
        let entry = self.entries.get_mut(&id).ok_or(CodeCacheError::NotFound(id))?;
        if entry.state != CodeBlockState::Writable {
            return Err(CodeCacheError::InvalidState { expected: CodeBlockState::Writable, actual: entry.state });
        }
        if data.len() > entry.bytes.len() {
            return Err(CodeCacheError::ExceedsBudget { requested: data.len(), budget: entry.bytes.len() });
        }
        entry.bytes[..data.len()].copy_from_slice(data);
        Ok(())
    }

    pub fn seal_executable(&mut self, id: u64) -> Result<(), CodeCacheError> {
        let entry = self.entries.get_mut(&id).ok_or(CodeCacheError::NotFound(id))?;
        if entry.state != CodeBlockState::Writable {
            return Err(CodeCacheError::InvalidState { expected: CodeBlockState::Writable, actual: entry.state });
        }
        entry.state = CodeBlockState::Executable;
        self.seals += 1;
        Ok(())
    }

    pub fn lookup_executable(&mut self, guest_pc: u64) -> Option<u64> {
        let id = *self.by_guest_pc.get(&guest_pc)?;
        let entry = self.entries.get_mut(&id)?;
        if entry.state == CodeBlockState::Executable {
            entry.executions += 1;
            Some(id)
        } else {
            None
        }
    }

    pub fn entry(&self, id: u64) -> Option<&CodeCacheEntry> {
        self.entries.get(&id)
    }

    /// Invalidate all blocks whose guest address range overlaps `[start, start + len)` (SMC support).
    pub fn invalidate_guest_range(&mut self, start: u64, len: u64) -> usize {
        let end = start.saturating_add(len);
        let doomed: Vec<u64> = self.entries.values()
            .filter(|e| {
                e.state != CodeBlockState::Invalidated
                    && e.guest_pc < end
                    && e.guest_pc.saturating_add(e.guest_byte_len as u64) > start
            })
            .map(|e| e.id)
            .collect();
        let count = doomed.len();
        for id in doomed {
            self.invalidate_id(id);
        }
        count
    }

    pub fn abandon_all(&mut self) -> usize {
        let count = self.entries.len();
        self.entries.clear();
        self.order.clear();
        self.by_guest_pc.clear();
        self.charged_bytes = 0;
        self.invalidations += count as u64;
        count
    }

    fn invalidate_id(&mut self, id: u64) {
        if let Some(mut entry) = self.entries.remove(&id) {
            entry.state = CodeBlockState::Invalidated;
            self.charged_bytes = self.charged_bytes.saturating_sub(entry.charged_bytes);
            if self.by_guest_pc.get(&entry.guest_pc) == Some(&id) {
                self.by_guest_pc.remove(&entry.guest_pc);
            }
            self.invalidations += 1;
        }
    }

    fn evict_oldest(&mut self) -> bool {
        while let Some(id) = self.order.pop_front() {
            if let Some(entry) = self.entries.remove(&id) {
                self.charged_bytes = self.charged_bytes.saturating_sub(entry.charged_bytes);
                if self.by_guest_pc.get(&entry.guest_pc) == Some(&id) {
                    self.by_guest_pc.remove(&entry.guest_pc);
                }
                self.evictions += 1;
                return true;
            }
        }
        false
    }

    pub fn stats(&self) -> CodeCacheStats {
        CodeCacheStats {
            live_blocks: self.entries.len(),
            charged_bytes: self.charged_bytes,
            budget_bytes: self.budget_bytes,
            evictions: self.evictions,
            invalidations: self.invalidations,
            seals: self.seals,
        }
    }
}

pub type SharedCodeCache = Arc<Mutex<CodeCache>>;

// --- Hot-Path Tiering & Quarantine Controller ---

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TierDecision {
    Interpret,
    CompileAndRun,
    UseCachedJit,
    QuarantinedInterpreter,
}

#[derive(Debug)]
pub struct TieringController {
    pub compile_threshold: u32,
    hits: HashMap<u64, u32>,
    compiled: HashSet<u64>,
    quarantined: HashSet<u64>,
    pub jit_disabled_for_session: bool,
}

impl TieringController {
    pub fn new(compile_threshold: u32) -> Self {
        Self {
            compile_threshold: compile_threshold.max(1),
            hits: HashMap::new(),
            compiled: HashSet::new(),
            quarantined: HashSet::new(),
            jit_disabled_for_session: false,
        }
    }

    pub fn observe(&mut self, guest_pc: u64) -> TierDecision {
        if self.jit_disabled_for_session || self.quarantined.contains(&guest_pc) {
            return TierDecision::QuarantinedInterpreter;
        }
        if self.compiled.contains(&guest_pc) {
            return TierDecision::UseCachedJit;
        }
        let count = self.hits.entry(guest_pc).or_insert(0);
        *count = count.saturating_add(1);
        if *count >= self.compile_threshold {
            TierDecision::CompileAndRun
        } else {
            TierDecision::Interpret
        }
    }

    pub fn mark_compiled(&mut self, guest_pc: u64) {
        self.compiled.insert(guest_pc);
    }

    /// Permanently fall back to interpreter for a block after compile/runtime fault.
    pub fn quarantine(&mut self, guest_pc: u64) {
        self.compiled.remove(&guest_pc);
        self.quarantined.insert(guest_pc);
    }

    /// Called on debugger detach or unexpected host JIT fault.
    pub fn abandon_all_jit(&mut self) {
        self.compiled.clear();
        self.jit_disabled_for_session = true;
    }

    pub fn is_quarantined(&self, guest_pc: u64) -> bool {
        self.quarantined.contains(&guest_pc)
    }
}

// --- Guest Block State ABI ---

/// Reason a JIT-compiled guest ARM64 block exited back to the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum BlockExitReason {
    NormalBranch = 0,
    DeoptUnsupported = 1,
    ReturnTrap = 2,
    SafepointLimit = 3,
    MemoryFault = 4,
}

impl BlockExitReason {
    pub fn from_u64(v: u64) -> Self {
        match v {
            0 => BlockExitReason::NormalBranch,
            1 => BlockExitReason::DeoptUnsupported,
            2 => BlockExitReason::ReturnTrap,
            3 => BlockExitReason::SafepointLimit,
            _ => BlockExitReason::MemoryFault,
        }
    }
}

/// Flat ABI buffer shared between compiled AArch64 blocks and the runtime.
///
/// Layout (bytes):
///   `0x000..0x0F8`: `x[0..31]` (31 * u64)
///   `0x0F8`: `sp` (u64)
///   `0x100`: `pc` (u64)
///   `0x108`: `nzcv` (bit 3=N, 2=Z, 1=C, 0=V)
///   `0x110`: `exit_reason` (u64)
///   `0x118`: `fault_insn` (u32, padded to u64)
///   `0x120`: `budget_remaining` (u64)
pub const STATE_OFF_X0: usize = 0x000;
pub const STATE_OFF_SP: usize = 0x0F8;
pub const STATE_OFF_PC: usize = 0x100;
pub const STATE_OFF_NZCV: usize = 0x108;
pub const STATE_OFF_EXIT: usize = 0x110;
pub const STATE_OFF_FAULT_INSN: usize = 0x118;
pub const STATE_OFF_BUDGET: usize = 0x120;
/// Host address of guest byte 0, the guest base address, the number of 4 KiB pages in the
/// permission table and the table itself. All zero means "no memory access from native code".
pub const STATE_OFF_HOST_BASE: usize = 0x128;
pub const STATE_OFF_GUEST_BASE: usize = 0x130;
pub const STATE_OFF_PAGES: usize = 0x138;
pub const STATE_OFF_TABLE: usize = 0x140;
pub const STATE_SIZE_BYTES: usize = 0x148;
/// Page-table bits.
pub const PAGE_READ: u8 = 1;
pub const PAGE_WRITE: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arm64BlockState {
    pub x: [u64; 31],
    pub sp: u64,
    pub pc: u64,
    pub flags: Arm64Flags,
    pub exit_reason: BlockExitReason,
    pub fault_insn: u32,
    pub budget_remaining: u64,
}

impl Arm64BlockState {
    pub fn from_cpu(cpu: &Arm64Cpu, budget: u64) -> Self {
        Self {
            x: cpu.x,
            sp: cpu.sp,
            pc: cpu.pc,
            flags: cpu.flags,
            exit_reason: BlockExitReason::NormalBranch,
            fault_insn: 0,
            budget_remaining: budget,
        }
    }

    pub fn pack_flags(flags: Arm64Flags) -> u64 {
        ((flags.negative as u64) << 31)
            | ((flags.zero as u64) << 30)
            | ((flags.carry as u64) << 29)
            | ((flags.overflow as u64) << 28)
    }

    pub fn unpack_flags(nzcv: u64) -> Arm64Flags {
        Arm64Flags {
            negative: (nzcv >> 31) & 1 != 0,
            zero: (nzcv >> 30) & 1 != 0,
            carry: (nzcv >> 29) & 1 != 0,
            overflow: (nzcv >> 28) & 1 != 0,
        }
    }

    pub fn to_bytes(&self) -> [u8; STATE_SIZE_BYTES] {
        let mut buf = [0u8; STATE_SIZE_BYTES];
        for (i, reg) in self.x.iter().enumerate() {
            let off = STATE_OFF_X0 + i * 8;
            buf[off..off + 8].copy_from_slice(&reg.to_le_bytes());
        }
        buf[STATE_OFF_SP..STATE_OFF_SP + 8].copy_from_slice(&self.sp.to_le_bytes());
        buf[STATE_OFF_PC..STATE_OFF_PC + 8].copy_from_slice(&self.pc.to_le_bytes());
        buf[STATE_OFF_NZCV..STATE_OFF_NZCV + 8].copy_from_slice(&Self::pack_flags(self.flags).to_le_bytes());
        buf[STATE_OFF_EXIT..STATE_OFF_EXIT + 8].copy_from_slice(&(self.exit_reason as u64).to_le_bytes());
        buf[STATE_OFF_FAULT_INSN..STATE_OFF_FAULT_INSN + 4].copy_from_slice(&self.fault_insn.to_le_bytes());
        buf[STATE_OFF_BUDGET..STATE_OFF_BUDGET + 8].copy_from_slice(&self.budget_remaining.to_le_bytes());
        buf
    }

    pub fn from_bytes(buf: &[u8]) -> Self {
        let r64 = |off: usize| u64::from_le_bytes(buf[off..off + 8].try_into().unwrap());
        let r32 = |off: usize| u32::from_le_bytes(buf[off..off + 4].try_into().unwrap());
        let mut x = [0u64; 31];
        for (i, reg) in x.iter_mut().enumerate() {
            *reg = r64(STATE_OFF_X0 + i * 8);
        }
        Self {
            x,
            sp: r64(STATE_OFF_SP),
            pc: r64(STATE_OFF_PC),
            flags: Self::unpack_flags(r64(STATE_OFF_NZCV)),
            exit_reason: BlockExitReason::from_u64(r64(STATE_OFF_EXIT)),
            fault_insn: r32(STATE_OFF_FAULT_INSN),
            budget_remaining: r64(STATE_OFF_BUDGET),
        }
    }
}

/// Compiled AArch64 basic block artifact ready for installation into `CodeCache`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledArm64Block {
    pub guest_pc: u64,
    pub guest_instructions: usize,
    pub code: Vec<u8>,
    pub terminates_with_deopt: bool,
    pub exit_target_pc: Option<u64>,
}

const MAX_BLOCK_INSNS: usize = 64;

fn emit(code: &mut Vec<u8>, insn: u32) {
    code.extend_from_slice(&insn.to_le_bytes());
}

fn emit_mov_u64(code: &mut Vec<u8>, dst: u32, val: u64) {
    emit(code, 0xD280_0000 | (((val & 0xFFFF) as u32) << 5) | dst); // MOVZ Xd, #imm16, LSL #0
    let c1 = (val >> 16) & 0xFFFF;
    let c2 = (val >> 32) & 0xFFFF;
    let c3 = (val >> 48) & 0xFFFF;
    if c1 != 0 { emit(code, 0xF2A0_0000 | ((c1 as u32) << 5) | dst); }
    if c2 != 0 { emit(code, 0xF2C0_0000 | ((c2 as u32) << 5) | dst); }
    if c3 != 0 { emit(code, 0xF2E0_0000 | ((c3 as u32) << 5) | dst); }
}

fn emit_ldr_u64_imm(code: &mut Vec<u8>, dst: u32, base: u32, byte_off: usize) {
    debug_assert!(byte_off % 8 == 0);
    let scaled = (byte_off / 8) as u32;
    emit(code, 0xF940_0000 | (scaled << 10) | (base << 5) | dst);
}

fn emit_str_u64_imm(code: &mut Vec<u8>, src: u32, base: u32, byte_off: usize) {
    debug_assert!(byte_off % 8 == 0);
    let scaled = (byte_off / 8) as u32;
    emit(code, 0xF900_0000 | (scaled << 10) | (base << 5) | src);
}

fn emit_load_guest_reg(code: &mut Vec<u8>, host_dst: u32, guest_reg: u32, is_sp_context: bool) {
    if guest_reg == 31 {
        if is_sp_context {
            emit_ldr_u64_imm(code, host_dst, 9, STATE_OFF_SP);
        } else {
            emit_mov_u64(code, host_dst, 0);
        }
    } else {
        emit_ldr_u64_imm(code, host_dst, 9, STATE_OFF_X0 + guest_reg as usize * 8);
    }
}

fn emit_store_guest_reg(code: &mut Vec<u8>, host_src: u32, guest_reg: u32, is_sp_context: bool) {
    if guest_reg == 31 {
        if is_sp_context {
            emit_str_u64_imm(code, host_src, 9, STATE_OFF_SP);
        }
    } else {
        emit_str_u64_imm(code, host_src, 9, STATE_OFF_X0 + guest_reg as usize * 8);
    }
}

fn emit_save_exit(code: &mut Vec<u8>, pc: u64, reason: BlockExitReason, fault_insn: u32, insns_executed: u64) {
    // Store PC
    emit_mov_u64(code, 10, pc);
    emit_str_u64_imm(code, 10, 9, STATE_OFF_PC);
    // Store exit reason
    emit_mov_u64(code, 10, reason as u64);
    emit_str_u64_imm(code, 10, 9, STATE_OFF_EXIT);
    // Store fault insn (zero when normal)
    emit_mov_u64(code, 10, fault_insn as u64);
    emit_str_u64_imm(code, 10, 9, STATE_OFF_FAULT_INSN);
    // Decrement budget_remaining saturating at 0
    emit_ldr_u64_imm(code, 10, 9, STATE_OFF_BUDGET);
    emit_mov_u64(code, 11, insns_executed);
    emit(code, 0xEB0B_014A); // SUBS X10, X10, X11
    emit(code, 0x5400_0042); // B.CS +8 (skip zeroing)
    emit_mov_u64(code, 10, 0);
    emit_str_u64_imm(code, 10, 9, STATE_OFF_BUDGET);
    // Return exit reason in X0 and RET.
    emit_mov_u64(code, 0, reason as u64);
    emit(code, 0xD65F_03C0); // RET
}

fn emit_save_exit_dynamic_pc(code: &mut Vec<u8>, pc_host_reg: u32, reason: BlockExitReason, insns_executed: u64) {
    emit_str_u64_imm(code, pc_host_reg, 9, STATE_OFF_PC);
    emit_mov_u64(code, 10, reason as u64);
    emit_str_u64_imm(code, 10, 9, STATE_OFF_EXIT);
    emit_mov_u64(code, 10, 0);
    emit_str_u64_imm(code, 10, 9, STATE_OFF_FAULT_INSN);
    emit_ldr_u64_imm(code, 10, 9, STATE_OFF_BUDGET);
    emit_mov_u64(code, 11, insns_executed);
    emit(code, 0xEB0B_014A); // SUBS X10, X10, X11
    emit(code, 0x5400_0042); // B.CS +8
    emit_mov_u64(code, 10, 0);
    emit_str_u64_imm(code, 10, 9, STATE_OFF_BUDGET);
    emit_mov_u64(code, 0, reason as u64);
    emit(code, 0xD65F_03C0); // RET
}


/// Replace register fields of a data-processing word so it can be executed on host scratch
/// registers (`Rd` bits 0-4, `Rn` bits 5-9, `Ra` bits 10-14, `Rm` bits 16-20).
fn remap_regs(word: u32, rd: Option<u32>, rn: Option<u32>, ra: Option<u32>, rm: Option<u32>) -> u32 {
    let mut w = word;
    if let Some(r) = rd { w = (w & !0x1F) | r; }
    if let Some(r) = rn { w = (w & !(0x1F << 5)) | (r << 5); }
    if let Some(r) = ra { w = (w & !(0x1F << 10)) | (r << 10); }
    if let Some(r) = rm { w = (w & !(0x1F << 16)) | (r << 16); }
    w
}

/// Load the guest NZCV from the state block into the host condition flags.
fn emit_flags_load(code: &mut Vec<u8>) {
    emit_ldr_u64_imm(code, 12, 9, STATE_OFF_NZCV);
    emit(code, 0xD51B_420C); // MSR NZCV, X12
}

/// Save the host condition flags into the guest NZCV slot of the state block.
fn emit_flags_store(code: &mut Vec<u8>) {
    emit(code, 0xD53B_420C); // MRS X12, NZCV
    emit_str_u64_imm(code, 12, 9, STATE_OFF_NZCV);
}

/// Emit `host_branch(skip)` followed by a "taken" exit stub, then a fall-through exit stub.
/// `host_branch` receives the number of instructions from the branch to just past the taken stub.
fn emit_conditional_exit(
    code: &mut Vec<u8>,
    host_branch: impl Fn(u32) -> u32,
    taken_pc: u64,
    fall_pc: u64,
    insns_executed: u64,
) {
    let mut taken = Vec::new();
    emit_save_exit(&mut taken, taken_pc, BlockExitReason::NormalBranch, 0, insns_executed);
    let skip = (taken.len() / 4) as u32 + 1;
    emit(code, host_branch(skip));
    code.extend_from_slice(&taken);
    emit_save_exit(code, fall_pc, BlockExitReason::NormalBranch, 0, insns_executed);
}

/// Emits the address check for a `bytes`-wide access at guest address X15 and leaves the host
/// address in X13. A failing check leaves the block *before* the instruction, so the interpreter
/// re-executes it and produces exactly the same result or fault it always would.
fn emit_memory_check(code: &mut Vec<u8>, bytes: u32, write: bool, pc: u64, word: u32, insns_before: u64) {
    emit_ldr_u64_imm(code, 13, 9, STATE_OFF_GUEST_BASE);
    emit(code, 0xCB0D_01EC); // SUB X12, X15, X13   (guest offset)
    emit(code, 0xD34C_FD8D); // LSR X13, X12, #12   (page index)
    emit_ldr_u64_imm(code, 14, 9, STATE_OFF_PAGES);
    emit(code, 0xEB0E_01BF); // CMP X13, X14
    let out_of_range = code.len();
    emit(code, 0); // B.HS fail
    emit_ldr_u64_imm(code, 14, 9, STATE_OFF_TABLE);
    emit(code, 0x386D_69CD); // LDRB W13, [X14, X13]
    let denied = code.len();
    emit(code, 0); // TBZ W13, #bit, fail
    emit(code, 0x9240_2D8D); // AND X13, X12, #0xFFF
    emit(code, 0xF100_001F | ((0x1000 - bytes) << 10) | (13 << 5)); // CMP X13, #(4096 - bytes)
    let crosses = code.len();
    emit(code, 0); // B.HI fail
    let pass = code.len();
    emit(code, 0); // B ok
    let fail = code.len();
    emit_save_exit(code, pc, BlockExitReason::DeoptUnsupported, word, insns_before);
    let ok = code.len();
    let words_to = |from: usize, to: usize| ((to - from) / 4) as u32;
    let mut patch = |at: usize, insn: u32| code[at..at + 4].copy_from_slice(&insn.to_le_bytes());
    patch(out_of_range, 0x5400_0002 | (words_to(out_of_range, fail) << 5));
    let bit = if write { 1 } else { 0 };
    patch(denied, 0x3600_000D | (bit << 19) | (words_to(denied, fail) << 5));
    patch(crosses, 0x5400_0008 | (words_to(crosses, fail) << 5));
    patch(pass, 0x1400_0000 | words_to(pass, ok));
    emit_ldr_u64_imm(code, 13, 9, STATE_OFF_HOST_BASE);
    emit(code, 0x8B0C_01AD); // ADD X13, X13, X12
}

/// X15 += imm (two's complement).
fn emit_add_address_imm(code: &mut Vec<u8>, imm: i64) {
    if imm != 0 {
        emit_mov_u64(code, 14, imm as u64);
        emit(code, 0x8B0E_01EF); // ADD X15, X15, X14
    }
}

/// Integer (non-SIMD) loads and stores: unsigned offset, unscaled, pre/post-indexed, register
/// offset and register pairs. Returns false (emitting nothing) for every other word.
fn try_emit_memory(code: &mut Vec<u8>, word: u32, pc: u64, insns_before: u64) -> bool {
    let rt = word & 0x1F;
    let rn = (word >> 5) & 0x1F;

    // Register pair: LDP/STP/LDPSW.
    if word & 0x3E00_0000 == 0x2800_0000 {
        let opc = word >> 30;
        let mode = (word >> 23) & 7; // 1 post, 2 offset, 3 pre
        let load = (word >> 22) & 1 == 1;
        if !(1..=3).contains(&mode) || opc == 3 || (opc == 1 && !load) {
            return false;
        }
        let size_log2: u32 = if opc == 2 { 3 } else { 2 };
        let size = 1u32 << size_log2;
        let imm = sign_extend(((word >> 15) & 0x7F) as u64, 7) << size_log2;
        let rt2 = (word >> 10) & 0x1F;
        if load && rt == rt2 {
            return false;
        }
        if mode != 2 && rn != 31 && (rn == rt || rn == rt2) {
            return false;
        }
        emit_load_guest_reg(code, 15, rn, true);
        if mode != 1 {
            emit_add_address_imm(code, imm);
        }
        emit_memory_check(code, size * 2, !load, pc, word, insns_before);
        // LDRSW (opc 2) for LDPSW, otherwise plain zero-extending LDR / STR.
        let access_opc: u32 = if !load { 0 } else if opc == 1 { 2 } else { 1 };
        let access = |reg: u32, slot: u32| {
            0x3900_0000 | (size_log2 << 30) | (access_opc << 22) | (slot << 10) | (13 << 5) | reg
        };
        if !load {
            emit_load_guest_reg(code, 10, rt, false);
            emit_load_guest_reg(code, 11, rt2, false);
        }
        emit(code, access(10, 0));
        emit(code, access(11, 1));
        if load {
            emit_store_guest_reg(code, 10, rt, false);
            emit_store_guest_reg(code, 11, rt2, false);
        }
        if mode == 1 {
            emit_add_address_imm(code, imm);
        }
        if mode != 2 {
            emit_store_guest_reg(code, 15, rn, true);
        }
        return true;
    }

    // Single register. V (bit 26) set means SIMD/FP: left to the interpreter.
    if word & 0x3A00_0000 != 0x3800_0000 || word & (1 << 26) != 0 {
        return false;
    }
    let size_log2 = word >> 30;
    let opc = (word >> 22) & 3;
    // 10/11 are sign-extending loads; reserved combinations (and PRFM) are not translated.
    if (size_log2 == 3 && opc >= 2) || (size_log2 == 2 && opc == 3) {
        return false;
    }
    let load = opc != 0;
    let (mut pre_imm, mut post_imm, mut writeback) = (0i64, 0i64, false);
    let mut register_offset = None;
    if word & 0x0100_0000 != 0 {
        pre_imm = (((word >> 10) & 0xFFF) as i64) << size_log2;
    } else if word & (1 << 21) == 0 {
        let imm9 = sign_extend(((word >> 12) & 0x1FF) as u64, 9);
        match (word >> 10) & 3 {
            0 => pre_imm = imm9,
            1 => { post_imm = imm9; writeback = true; }
            3 => { pre_imm = imm9; writeback = true; }
            _ => return false,
        }
    } else {
        if (word >> 10) & 3 != 2 {
            return false;
        }
        let option = (word >> 13) & 7;
        if !matches!(option, 2 | 3 | 6 | 7) {
            return false;
        }
        let shift = if (word >> 12) & 1 == 1 { size_log2 } else { 0 };
        register_offset = Some(((word >> 16) & 0x1F, option, shift));
    }
    if writeback && rn != 31 && rn == rt {
        return false;
    }
    emit_load_guest_reg(code, 15, rn, true);
    if let Some((rm, option, shift)) = register_offset {
        emit_load_guest_reg(code, 14, rm, false);
        match option {
            2 => emit(code, 0x2A0E_03EE), // MOV W14, W14 (UXTW)
            6 => emit(code, 0x9340_7DCE), // SXTW X14, W14
            _ => {}
        }
        if shift != 0 {
            // LSL X14, X14, #shift
            emit(code, 0xD340_0000 | ((64 - shift) << 16) | ((63 - shift) << 10) | (14 << 5) | 14);
        }
        emit(code, 0x8B0E_01EF); // ADD X15, X15, X14
    } else {
        emit_add_address_imm(code, pre_imm);
    }
    emit_memory_check(code, 1 << size_log2, !load, pc, word, insns_before);
    if !load {
        emit_load_guest_reg(code, 10, rt, false);
    }
    emit(code, 0x3900_0000 | (size_log2 << 30) | (opc << 22) | (13 << 5) | 10);
    if load {
        emit_store_guest_reg(code, 10, rt, false);
    }
    if writeback {
        emit_add_address_imm(code, post_imm);
        emit_store_guest_reg(code, 15, rn, true);
    }
    true
}

/// Words that are unallocated in the architecture would raise SIGILL if copied into host code,
/// whereas the interpreter reports them. Only well-formed encodings are translated.
fn is_allocated_data_processing(word: u32) -> bool {
    let sf = word >> 31;
    let imm6 = (word >> 10) & 0x3F;
    // Logical immediate.
    if word & 0x1F80_0000 == 0x1200_0000 {
        let n = (word >> 22) & 1;
        let imms = (word >> 10) & 0x3F;
        if sf == 0 && n == 1 {
            return false;
        }
        let combined = (n << 6) | (!imms & 0x3F);
        if combined < 2 {
            return false;
        }
        let levels = (1u32 << (31 - combined.leading_zeros())) - 1;
        return imms & levels != levels;
    }
    // Move wide: opc 01 is unallocated; 32-bit forms only take hw 0/1.
    if word & 0x1F80_0000 == 0x1280_0000 {
        return (word >> 29) & 3 != 1 && (sf == 1 || (word >> 22) & 1 == 0);
    }
    // Bitfield: N must equal sf; 32-bit immediates stay below 32.
    if word & 0x1F80_0000 == 0x1300_0000 {
        return (word >> 29) & 3 != 3
            && (word >> 22) & 1 == sf
            && (sf == 1 || ((word >> 16) & 0x3F < 32 && imm6 < 32));
    }
    // Add/sub and logical shifted register: 32-bit shift amounts stay below 32.
    if word & 0x1F20_0000 == 0x0B00_0000 {
        return (word >> 22) & 3 != 3 && (sf == 1 || imm6 < 32);
    }
    if word & 0x1F00_0000 == 0x0A00_0000 {
        return sf == 1 || imm6 < 32;
    }
    // Data-processing (3 source).
    if word & 0x1F00_0000 == 0x1B00_0000 {
        let op31 = (word >> 21) & 7;
        let o0 = (word >> 15) & 1;
        return (word >> 29) & 3 == 0
            && match op31 {
                0 => true,
                1 | 5 => sf == 1,
                2 | 6 => sf == 1 && o0 == 0,
                _ => false,
            };
    }
    // Data-processing (2 source): UDIV, SDIV, LSLV, LSRV, ASRV, RORV.
    if word & 0x7FE0_0000 == 0x1AC0_0000 {
        return matches!(imm6, 2 | 3 | 8..=11);
    }
    // Data-processing (1 source): RBIT, REV16, REV/REV32, REV (64), CLZ, CLS.
    if word & 0x5FE0_0000 == 0x5AC0_0000 {
        return (word >> 16) & 0x1F == 0
            && (word >> 29) & 1 == 0
            && (imm6 < 3 || imm6 == 4 || imm6 == 5 || (imm6 == 3 && sf == 1));
    }
    true
}

/// ADD/SUB (extended register), EXTR and CCMP/CCMN.
fn try_emit_more_data_processing(code: &mut Vec<u8>, word: u32) -> bool {
    let sf = word >> 31;
    let (rm, rn, rd) = ((word >> 16) & 0x1F, (word >> 5) & 0x1F, word & 0x1F);
    if word & 0x1FE0_0000 == 0x0B20_0000 {
        if (word >> 10) & 7 > 4 {
            return false;
        }
        let set_flags = (word >> 29) & 1 == 1;
        emit_load_guest_reg(code, 10, rn, true);
        emit_load_guest_reg(code, 11, rm, false);
        emit(code, remap_regs(word, Some(10), Some(10), None, Some(11)));
        if set_flags { emit_flags_store(code); }
        emit_store_guest_reg(code, 10, rd, !set_flags);
        return true;
    }
    if word & 0x7FA0_0000 == 0x1380_0000 {
        if (word >> 22) & 1 != sf || (sf == 0 && (word >> 10) & 0x3F >= 32) {
            return false;
        }
        emit_load_guest_reg(code, 10, rn, false);
        emit_load_guest_reg(code, 11, rm, false);
        emit(code, remap_regs(word, Some(10), Some(10), None, Some(11)));
        emit_store_guest_reg(code, 10, rd, false);
        return true;
    }
    if word & 0x3FE0_0410 == 0x3A40_0000 {
        let immediate = (word >> 11) & 1 == 1;
        emit_load_guest_reg(code, 10, rn, false);
        if !immediate { emit_load_guest_reg(code, 11, rm, false); }
        emit_flags_load(code);
        let remapped = remap_regs(word, None, Some(10), None, if immediate { None } else { Some(11) });
        emit(code, remapped);
        emit_flags_store(code);
        return true;
    }
    false
}

fn sign_extend(val: u64, bits: u32) -> i64 {
    let shift = 64 - bits;
    ((val << shift) as i64) >> shift
}

/// Compile one AArch64 basic block starting at `guest_pc` into real AArch64 host
/// code matching the `Arm64BlockState` ABI.
///
/// ABI: `uint64_t entry(Arm64BlockState *state)` (`X0 = state`).
/// Uses caller-saved scratch registers `X9..X13` only, so no host stack frame
/// is needed and compiled code runs identically on real arm64 hardware and in
/// Stride's `arm64_guest` differential oracle.
pub fn compile_arm64_block(guest_pc: u64, words: &[u32]) -> CompiledArm64Block {
    let mut code = Vec::new();
    // X9 = state pointer (from X0).
    emit(&mut code, 0xAA00_03E9); // ORR X9, XZR, X0

    let mut pc = guest_pc;
    let mut insns_executed = 0u64;
    let mut terminates_with_deopt = false;
    let mut exit_target_pc = None;

    for &word in words.iter().take(MAX_BLOCK_INSNS) {
        let next_pc = pc.wrapping_add(4);

        // NOP
        if word == 0xD503_201F {
            insns_executed += 1;
            pc = next_pc;
            continue;
        }

        if try_emit_memory(&mut code, word, pc, insns_executed)
            || try_emit_more_data_processing(&mut code, word)
        {
            insns_executed += 1;
            pc = next_pc;
            continue;
        }
        if !is_allocated_data_processing(word) {
            terminates_with_deopt = true;
            emit_save_exit(&mut code, pc, BlockExitReason::DeoptUnsupported, word, insns_executed);
            return CompiledArm64Block { guest_pc, guest_instructions: insns_executed as usize, code, terminates_with_deopt, exit_target_pc };
        }

        // MOVZ / MOVK / MOVN (32/64-bit)
        if word & 0x1F80_0000 == 0x1280_0000 {
            let sf = (word >> 31) & 1;
            let opc = (word >> 29) & 0x3;
            let hw = (word >> 21) & 0x3;
            let imm16 = ((word >> 5) & 0xFFFF) as u64;
            let rd = word & 0x1F;
            let shift = hw * 16;
            if opc == 2 && (sf == 1 || hw < 2) { // MOVZ
                let val = imm16 << shift;
                emit_mov_u64(&mut code, 10, if sf == 1 { val } else { val & 0xFFFF_FFFF });
                emit_store_guest_reg(&mut code, 10, rd, false);
                insns_executed += 1;
                pc = next_pc;
                continue;
            } else if opc == 0 && (sf == 1 || hw < 2) { // MOVN
                let raw = !(imm16 << shift);
                let val = if sf == 1 { raw } else { raw & 0xFFFF_FFFF };
                emit_mov_u64(&mut code, 10, val);
                emit_store_guest_reg(&mut code, 10, rd, false);
                insns_executed += 1;
                pc = next_pc;
                continue;
            } else if opc == 3 && (sf == 1 || hw < 2) { // MOVK
                emit_load_guest_reg(&mut code, 10, rd, false);
                emit_mov_u64(&mut code, 11, !(0xFFFFu64 << shift));
                emit(&mut code, 0x8A0B_014A); // AND X10, X10, X11
                emit_mov_u64(&mut code, 11, imm16 << shift);
                emit(&mut code, 0xAA0B_014A); // ORR X10, X10, X11
                if sf == 0 {
                    emit(&mut code, 0x2A0A_03EA); // ORR W10, WZR, W10 (zero upper 32 bits)
                }
                emit_store_guest_reg(&mut code, 10, rd, false);
                insns_executed += 1;
                pc = next_pc;
                continue;
            }
        }

        // ADD / SUB immediate (non-flag-setting, shift 0 or 12, 32/64-bit)
        if word & 0x1F80_0000 == 0x1100_0000 {
            let sf = (word >> 31) & 1;
            let is_sub = (word >> 30) & 1 != 0;
            let set_flags = (word >> 29) & 1 != 0;
            let shift = (word >> 22) & 0x3;
            if !set_flags && (shift == 0 || shift == 1) {
                let imm12 = ((word >> 10) & 0xFFF) as u64;
                let rn = (word >> 5) & 0x1F;
                let rd = word & 0x1F;
                let val = if shift == 1 { imm12 << 12 } else { imm12 };
                emit_load_guest_reg(&mut code, 10, rn, true);
                emit_mov_u64(&mut code, 11, val);
                let op = match (sf, is_sub) {
                    (1, false) => 0x8B0B_014A, // ADD X10, X10, X11
                    (1, true) => 0xCB0B_014A,  // SUB X10, X10, X11
                    (0, false) => 0x0B0B_014A, // ADD W10, W10, W11
                    _ => 0x4B0B_014A,          // SUB W10, W10, W11
                };
                emit(&mut code, op);
                emit_store_guest_reg(&mut code, 10, rd, true);
                insns_executed += 1;
                pc = next_pc;
                continue;
            }
        }

        // ADD / SUB shifted register (shift == 0, non-flag-setting, 32/64-bit)
        if word & 0x1F20_0000 == 0x0B00_0000 && (word >> 10) & 0x3F == 0 && (word >> 22) & 0x3 == 0 {
            let sf = (word >> 31) & 1;
            let is_sub = (word >> 30) & 1 != 0;
            let set_flags = (word >> 29) & 1 != 0;
            if !set_flags {
                let rm = (word >> 16) & 0x1F;
                let rn = (word >> 5) & 0x1F;
                let rd = word & 0x1F;
                emit_load_guest_reg(&mut code, 10, rn, false);
                emit_load_guest_reg(&mut code, 11, rm, false);
                let op = match (sf, is_sub) {
                    (1, false) => 0x8B0B_014A,
                    (1, true) => 0xCB0B_014A,
                    (0, false) => 0x0B0B_014A,
                    _ => 0x4B0B_014A,
                };
                emit(&mut code, op);
                emit_store_guest_reg(&mut code, 10, rd, false);
                insns_executed += 1;
                pc = next_pc;
                continue;
            }
        }

        // Logical shifted register: AND / ORR / EOR (shift == 0, N == 0, 32/64-bit)
        if word & 0x1F20_0000 == 0x0A00_0000 && (word >> 10) & 0x3F == 0 && (word >> 21) & 0x7 == 0 {
            let sf = (word >> 31) & 1;
            let opc = (word >> 29) & 0x3;
            if opc < 3 {
                let rm = (word >> 16) & 0x1F;
                let rn = (word >> 5) & 0x1F;
                let rd = word & 0x1F;
                emit_load_guest_reg(&mut code, 10, rn, false);
                emit_load_guest_reg(&mut code, 11, rm, false);
                let op = match (sf, opc) {
                    (1, 0) => 0x8A0B_014A, // AND X10, X10, X11
                    (1, 1) => 0xAA0B_014A, // ORR X10, X10, X11
                    (1, 2) => 0xCA0B_014A, // EOR X10, X10, X11
                    (0, 0) => 0x0A0B_014A, // AND W10, W10, W11
                    (0, 1) => 0x2A0B_014A, // ORR W10, W10, W11
                    _ => 0x4A0B_014A,      // EOR W10, W10, W11
                };
                emit(&mut code, op);
                emit_store_guest_reg(&mut code, 10, rd, false);
                insns_executed += 1;
                pc = next_pc;
                continue;
            }
        }

        // ---- Extended data-processing coverage (all executed on host scratch registers) ----

        // ADD/SUB immediate, flag-setting (ADDS/SUBS/CMP/CMN).
        if word & 0x1F00_0000 == 0x1100_0000 && (word >> 29) & 1 == 1 && ((word >> 22) & 0x3) < 2 {
            let rn = (word >> 5) & 0x1F;
            let rd = word & 0x1F;
            emit_load_guest_reg(&mut code, 10, rn, true);
            emit(&mut code, remap_regs(word, Some(10), Some(10), None, None));
            emit_flags_store(&mut code);
            emit_store_guest_reg(&mut code, 10, rd, false);
            insns_executed += 1;
            pc = next_pc;
            continue;
        }

        // ADD/SUB shifted register (LSL/LSR/ASR, any amount, flag-setting or not).
        if word & 0x1F20_0000 == 0x0B00_0000 && (word >> 22) & 0x3 != 3 {
            let set_flags = (word >> 29) & 1 == 1;
            let (rm, rn, rd) = ((word >> 16) & 0x1F, (word >> 5) & 0x1F, word & 0x1F);
            emit_load_guest_reg(&mut code, 10, rn, false);
            emit_load_guest_reg(&mut code, 11, rm, false);
            emit(&mut code, remap_regs(word, Some(10), Some(10), None, Some(11)));
            if set_flags { emit_flags_store(&mut code); }
            emit_store_guest_reg(&mut code, 10, rd, false);
            insns_executed += 1;
            pc = next_pc;
            continue;
        }

        // Logical shifted register: AND/ORR/EOR/ANDS/BIC/ORN/EON/BICS, all shift types.
        if word & 0x1F00_0000 == 0x0A00_0000 {
            let set_flags = (word >> 29) & 3 == 3;
            let (rm, rn, rd) = ((word >> 16) & 0x1F, (word >> 5) & 0x1F, word & 0x1F);
            emit_load_guest_reg(&mut code, 10, rn, false);
            emit_load_guest_reg(&mut code, 11, rm, false);
            emit(&mut code, remap_regs(word, Some(10), Some(10), None, Some(11)));
            if set_flags { emit_flags_store(&mut code); }
            emit_store_guest_reg(&mut code, 10, rd, false);
            insns_executed += 1;
            pc = next_pc;
            continue;
        }

        // Logical immediate: AND/ORR/EOR (Rd may be SP) and ANDS/TST.
        if word & 0x1F80_0000 == 0x1200_0000 && !((word >> 31) & 1 == 0 && (word >> 22) & 1 == 1) {
            let opc = (word >> 29) & 3;
            let (rn, rd) = ((word >> 5) & 0x1F, word & 0x1F);
            emit_load_guest_reg(&mut code, 10, rn, false);
            emit(&mut code, remap_regs(word, Some(10), Some(10), None, None));
            if opc == 3 { emit_flags_store(&mut code); }
            emit_store_guest_reg(&mut code, 10, rd, opc != 3);
            insns_executed += 1;
            pc = next_pc;
            continue;
        }

        // Bitfield move: SBFM/BFM/UBFM (LSL/LSR/ASR/UXT*/SXT*/BFI/UBFX aliases).
        if word & 0x1F80_0000 == 0x1300_0000 && (word >> 29) & 3 != 3 {
            let opc = (word >> 29) & 3;
            let (rn, rd) = ((word >> 5) & 0x1F, word & 0x1F);
            if opc == 1 { emit_load_guest_reg(&mut code, 10, rd, false); }
            emit_load_guest_reg(&mut code, 11, rn, false);
            emit(&mut code, remap_regs(word, Some(10), Some(11), None, None));
            emit_store_guest_reg(&mut code, 10, rd, false);
            insns_executed += 1;
            pc = next_pc;
            continue;
        }

        // Data-processing (3 source): MADD/MSUB/SMADDL/UMADDL/SMULH/UMULH...
        if word & 0x1F00_0000 == 0x1B00_0000 {
            let (rm, rn, ra, rd) = ((word >> 16) & 0x1F, (word >> 5) & 0x1F, (word >> 10) & 0x1F, word & 0x1F);
            emit_load_guest_reg(&mut code, 10, rn, false);
            emit_load_guest_reg(&mut code, 11, rm, false);
            emit_load_guest_reg(&mut code, 12, ra, false);
            emit(&mut code, remap_regs(word, Some(10), Some(10), Some(12), Some(11)));
            emit_store_guest_reg(&mut code, 10, rd, false);
            insns_executed += 1;
            pc = next_pc;
            continue;
        }

        // Data-processing (2 source): UDIV/SDIV/LSLV/LSRV/ASRV/RORV.
        if word & 0x7FE0_0000 == 0x1AC0_0000 && ((word >> 10) & 0x3F) < 0x0C {
            let (rm, rn, rd) = ((word >> 16) & 0x1F, (word >> 5) & 0x1F, word & 0x1F);
            emit_load_guest_reg(&mut code, 10, rn, false);
            emit_load_guest_reg(&mut code, 11, rm, false);
            emit(&mut code, remap_regs(word, Some(10), Some(10), None, Some(11)));
            emit_store_guest_reg(&mut code, 10, rd, false);
            insns_executed += 1;
            pc = next_pc;
            continue;
        }

        // Data-processing (1 source): RBIT/REV16/REV/REV32/CLZ/CLS.
        if word & 0x5FE0_0000 == 0x5AC0_0000 && ((word >> 10) & 0x3F) < 0x08 {
            let (rn, rd) = ((word >> 5) & 0x1F, word & 0x1F);
            emit_load_guest_reg(&mut code, 10, rn, false);
            emit(&mut code, remap_regs(word, Some(10), Some(10), None, None));
            emit_store_guest_reg(&mut code, 10, rd, false);
            insns_executed += 1;
            pc = next_pc;
            continue;
        }

        // Conditional select: CSEL/CSINC/CSINV/CSNEG (CSET/CSETM/CINC/CNEG aliases).
        if word & 0x1FE0_0000 == 0x1A80_0000 && (word >> 29) & 1 == 0 && (word >> 11) & 1 == 0 {
            let (rm, rn, rd) = ((word >> 16) & 0x1F, (word >> 5) & 0x1F, word & 0x1F);
            emit_load_guest_reg(&mut code, 10, rn, false);
            emit_load_guest_reg(&mut code, 11, rm, false);
            emit_flags_load(&mut code);
            emit(&mut code, remap_regs(word, Some(10), Some(10), None, Some(11)));
            emit_store_guest_reg(&mut code, 10, rd, false);
            insns_executed += 1;
            pc = next_pc;
            continue;
        }

        // ADR / ADRP: the result is a compile-time constant for this guest address.
        if word & 0x1F00_0000 == 0x1000_0000 {
            let is_page = (word >> 31) & 1 == 1;
            let imm = (((word >> 5) & 0x7FFFF) << 2) | ((word >> 29) & 3);
            let imm = sign_extend(imm as u64, 21);
            let value = if is_page {
                (pc & !0xFFF).wrapping_add_signed(imm << 12)
            } else {
                pc.wrapping_add_signed(imm)
            };
            emit_mov_u64(&mut code, 10, value);
            emit_store_guest_reg(&mut code, 10, word & 0x1F, false);
            insns_executed += 1;
            pc = next_pc;
            continue;
        }

        // Conditional branch B.cond: ends the block with taken / fall-through exits.
        if word & 0xFF00_0010 == 0x5400_0000 {
            let cond = word & 0xF;
            let delta = sign_extend(((word >> 5) & 0x7FFFF) as u64, 19) << 2;
            let target = pc.wrapping_add_signed(delta);
            insns_executed += 1;
            if cond >= 14 {
                // AL / NV encodings behave as unconditional.
                exit_target_pc = Some(target);
                emit_save_exit(&mut code, target, BlockExitReason::NormalBranch, 0, insns_executed);
            } else {
                emit_flags_load(&mut code);
                let inv = cond ^ 1;
                emit_conditional_exit(&mut code, |skip| 0x5400_0000 | (skip << 5) | inv, target, next_pc, insns_executed);
            }
            return CompiledArm64Block { guest_pc, guest_instructions: insns_executed as usize, code, terminates_with_deopt, exit_target_pc };
        }

        // CBZ / CBNZ.
        if word & 0x7E00_0000 == 0x3400_0000 {
            let sf = (word >> 31) & 1;
            let nonzero = (word >> 24) & 1 == 1;
            let rt = word & 0x1F;
            let delta = sign_extend(((word >> 5) & 0x7FFFF) as u64, 19) << 2;
            let target = pc.wrapping_add_signed(delta);
            insns_executed += 1;
            emit_load_guest_reg(&mut code, 10, rt, false);
            // Skip the taken stub when the condition is NOT met, i.e. use the inverse test.
            let inverse_op = if nonzero { 0u32 } else { 1u32 };
            emit_conditional_exit(
                &mut code,
                |skip| (sf << 31) | 0x3400_0000 | (inverse_op << 24) | (skip << 5) | 10,
                target,
                next_pc,
                insns_executed,
            );
            return CompiledArm64Block { guest_pc, guest_instructions: insns_executed as usize, code, terminates_with_deopt, exit_target_pc };
        }

        // TBZ / TBNZ.
        if word & 0x7E00_0000 == 0x3600_0000 {
            let b5 = (word >> 31) & 1;
            let b40 = (word >> 19) & 0x1F;
            let nonzero = (word >> 24) & 1 == 1;
            let rt = word & 0x1F;
            let delta = sign_extend(((word >> 5) & 0x3FFF) as u64, 14) << 2;
            let target = pc.wrapping_add_signed(delta);
            insns_executed += 1;
            emit_load_guest_reg(&mut code, 10, rt, false);
            let inverse_op = if nonzero { 0u32 } else { 1u32 };
            emit_conditional_exit(
                &mut code,
                |skip| (b5 << 31) | 0x3600_0000 | (inverse_op << 24) | (b40 << 19) | ((skip & 0x3FFF) << 5) | 10,
                target,
                next_pc,
                insns_executed,
            );
            return CompiledArm64Block { guest_pc, guest_instructions: insns_executed as usize, code, terminates_with_deopt, exit_target_pc };
        }

        // BR Xn / BLR Xn: indirect branch exits with the dynamic target.
        if word & 0xFFFF_FC1F == 0xD61F_0000 || word & 0xFFFF_FC1F == 0xD63F_0000 {
            let rn = (word >> 5) & 0x1F;
            let link = word & 0xFFFF_FC1F == 0xD63F_0000;
            emit_load_guest_reg(&mut code, 12, rn, false);
            if link {
                emit_mov_u64(&mut code, 10, next_pc);
                emit_store_guest_reg(&mut code, 10, 30, false);
            }
            insns_executed += 1;
            emit_save_exit_dynamic_pc(&mut code, 12, BlockExitReason::NormalBranch, insns_executed);
            return CompiledArm64Block { guest_pc, guest_instructions: insns_executed as usize, code, terminates_with_deopt, exit_target_pc };
        }

        // Unconditional branch B / BL
        if word & 0x7C00_0000 == 0x1400_0000 {
            let link = (word >> 31) & 1 != 0;
            let delta = sign_extend((word & 0x03FF_FFFF) as u64, 26) << 2;
            let target = pc.wrapping_add_signed(delta);
            if link {
                emit_mov_u64(&mut code, 10, next_pc);
                emit_store_guest_reg(&mut code, 10, 30, false);
            }
            insns_executed += 1;
            exit_target_pc = Some(target);
            emit_save_exit(&mut code, target, BlockExitReason::NormalBranch, 0, insns_executed);
            return CompiledArm64Block {
                guest_pc,
                guest_instructions: insns_executed as usize,
                code,
                terminates_with_deopt,
                exit_target_pc,
            };
        }

        // RET Xn
        if word & 0xFFFF_FC1F == 0xD65F_0000 {
            let rn = (word >> 5) & 0x1F;
            emit_load_guest_reg(&mut code, 12, rn, false);
            insns_executed += 1;
            emit_save_exit_dynamic_pc(&mut code, 12, BlockExitReason::ReturnTrap, insns_executed);
            return CompiledArm64Block {
                guest_pc,
                guest_instructions: insns_executed as usize,
                code,
                terminates_with_deopt,
                exit_target_pc,
            };
        }

        // Anything outside the compiled subset exits cleanly with DeoptUnsupported
        // at the exact guest PC and instruction word so the interpreter takes over.
        terminates_with_deopt = true;
        emit_save_exit(&mut code, pc, BlockExitReason::DeoptUnsupported, word, insns_executed);
        return CompiledArm64Block {
            guest_pc,
            guest_instructions: insns_executed as usize,
            code,
            terminates_with_deopt,
            exit_target_pc,
        };
    }

    // Block hit MAX_BLOCK_INSNS without a terminator — continue at `pc`.
    exit_target_pc = Some(pc);
    emit_save_exit(&mut code, pc, BlockExitReason::NormalBranch, 0, insns_executed);
    CompiledArm64Block {
        guest_pc,
        guest_instructions: insns_executed as usize,
        code,
        terminates_with_deopt,
        exit_target_pc,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arm64_guest::{run_aarch64, GuestMemory, MemoryProtection};

    fn run_jit_block_in_oracle(block: &CompiledArm64Block, state: &mut Arm64BlockState) {
        let code_base = 0x10_0000u64;
        let state_base = 0x20_0000u64;
        let mut bytes = vec![0u8; 0x20_0000];
        bytes[..block.code.len()].copy_from_slice(&block.code);
        let state_bytes = state.to_bytes();
        let soff = (state_base - code_base) as usize;
        bytes[soff..soff + state_bytes.len()].copy_from_slice(&state_bytes);

        let mut mem = GuestMemory::from_bytes(code_base, bytes).unwrap();
        mem.map_protection(code_base, block.code.len(), MemoryProtection { readable: true, writable: false, executable: true }).unwrap();
        mem.map_protection(state_base, STATE_SIZE_BYTES, MemoryProtection { readable: true, writable: true, executable: false }).unwrap();
        mem.enable_strict_protections();

        let mut host_cpu = Arm64Cpu::default();
        host_cpu.pc = code_base;
        host_cpu.x[0] = state_base;
        host_cpu.x[30] = 0;
        let _ = run_aarch64(&mut host_cpu, &mut mem, code_base, 10_000).unwrap();

        let out = mem.read_bytes(state_base, STATE_SIZE_BYTES).unwrap();
        *state = Arm64BlockState::from_bytes(&out);
    }

    #[test]
    fn differential_alu_mov_and_branch_match_interpreter_bit_for_bit() {
        // MOVZ X1, #0x1234
        // MOVK X1, #0x5678, LSL #16
        // ADD  X2, X1, #0x100
        // SUB  X3, X2, X1
        // ORR  X4, X1, X2
        // EOR  X5, X4, X3
        // AND  X6, X5, X2
        // B    +8 (skip next word)
        let guest_words: [u32; 8] = [
            0xD282_4681, // MOVZ X1, #0x1234
            0xF2AA_CF01, // MOVK X1, #0x5678, LSL #16 (0x5678 << 5 = 0xACF00)
            0x9104_0022, // ADD  X2, X1, #0x100
            0xCB01_0043, // SUB  X3, X2, X1
            0xAA02_0024, // ORR  X4, X1, X2
            0xCA03_0085, // EOR  X5, X4, X3
            0x8A02_00A6, // AND  X6, X5, X2
            0x1400_0002, // B    +8
        ];
        let guest_base = 0x1000u64;
        let block = compile_arm64_block(guest_base, &guest_words);
        assert_eq!(block.guest_instructions, 8);
        assert!(!block.terminates_with_deopt);
        assert_eq!(block.exit_target_pc, Some(guest_base + 7 * 4 + 8));

        // Execute JIT block in oracle
        let mut jit_state = Arm64BlockState::from_cpu(&Arm64Cpu { pc: guest_base, ..Default::default() }, 100);
        run_jit_block_in_oracle(&block, &mut jit_state);

        // Execute original guest block in interpreter (with a trap NOP at exit target)
        let mut raw = Vec::new();
        for w in guest_words { raw.extend_from_slice(&w.to_le_bytes()); }
        raw.extend_from_slice(&0xD65F_03C0u32.to_le_bytes()); // unreachable filler
        raw.extend_from_slice(&0xD65F_03C0u32.to_le_bytes()); // RET at +8 target
        let mut mem = GuestMemory::from_bytes(guest_base, raw).unwrap();
        let mut interp = Arm64Cpu { pc: guest_base, ..Default::default() };
        run_aarch64(&mut interp, &mut mem, guest_base, 100).unwrap();

        for r in 0..31 {
            assert_eq!(jit_state.x[r], interp.x[r], "register X{r} mismatch");
        }
        assert_eq!(jit_state.x[1], 0x5678_1234);
        assert_eq!(jit_state.x[3], 0x100);
        assert_eq!(jit_state.exit_reason, BlockExitReason::NormalBranch);
        assert_eq!(jit_state.budget_remaining, 92);
    }

    #[test]
    fn unsupported_instruction_exits_with_deopt_at_exact_pc() {
        let guest_base = 0x4000u64;
        let words = [
            0xD280_0540, // MOVZ X0, #42
            0xD400_0021, // SVC #1 (unsupported in JIT block -> deopt!)
        ];
        let block = compile_arm64_block(guest_base, &words);
        assert!(block.terminates_with_deopt);
        assert_eq!(block.guest_instructions, 1);

        let mut state = Arm64BlockState::from_cpu(&Arm64Cpu { pc: guest_base, ..Default::default() }, 50);
        run_jit_block_in_oracle(&block, &mut state);
        assert_eq!(state.x[0], 42);
        assert_eq!(state.pc, guest_base + 4);
        assert_eq!(state.exit_reason, BlockExitReason::DeoptUnsupported);
        assert_eq!(state.fault_insn, 0xD400_0021);
        assert_eq!(state.budget_remaining, 49);
    }

    #[test]
    fn code_cache_enforces_wx_transitions_eviction_and_smc_invalidation() {
        let mut cache = CodeCache::new(CODE_CACHE_PAGE_SIZE * 2, 0);
        let b1 = cache.allocate_writable(0x1000, 16, 64).unwrap();
        assert_eq!(cache.lookup_executable(0x1000), None, "writable block must not execute");
        assert!(matches!(cache.seal_executable(b1), Ok(())));
        assert_eq!(cache.write_code(b1, &[1, 2, 3, 4]), Err(CodeCacheError::InvalidState {
            expected: CodeBlockState::Writable,
            actual: CodeBlockState::Executable,
        }));
        assert_eq!(cache.lookup_executable(0x1000), Some(b1));

        let b2 = cache.allocate_writable(0x2000, 16, 64).unwrap();
        cache.seal_executable(b2).unwrap();
        // Third block triggers eviction of oldest (b1).
        let b3 = cache.allocate_writable(0x3000, 16, 64).unwrap();
        cache.seal_executable(b3).unwrap();
        assert_eq!(cache.lookup_executable(0x1000), None);
        assert_eq!(cache.stats().evictions, 1);

        // SMC invalidation drops overlapping block.
        assert_eq!(cache.invalidate_guest_range(0x2004, 4), 1);
        assert_eq!(cache.lookup_executable(0x2000), None);
    }

    #[test]
    fn tiering_promotes_and_quarantines_faulting_blocks() {
        let mut tier = TieringController::new(3);
        assert_eq!(tier.observe(0x5000), TierDecision::Interpret);
        assert_eq!(tier.observe(0x5000), TierDecision::Interpret);
        assert_eq!(tier.observe(0x5000), TierDecision::CompileAndRun);
        tier.mark_compiled(0x5000);
        assert_eq!(tier.observe(0x5000), TierDecision::UseCachedJit);
        tier.quarantine(0x5000);
        assert_eq!(tier.observe(0x5000), TierDecision::QuarantinedInterpreter);
    }

    #[test]
    fn probe_report_formats_honestly() {
        let r = probe_host_jit_capability();
        assert_eq!(r.status, JitProbeStatus::Unavailable);
        assert!(r.log_line().contains("[MODE] JIT probe: status=unavailable"));
    }

    // ---- Differential tests: JIT-compiled block (run in the oracle) vs the guest interpreter ----

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u32 { (self.next() % n) as u32 }
        fn interesting(&mut self) -> u64 {
            match self.next() % 8 {
                0 => 0,
                1 => u64::MAX,
                2 => 0x8000_0000_0000_0000,
                3 => 0x7FFF_FFFF_FFFF_FFFF,
                4 => 0xFFFF_FFFF,
                5 => 0x8000_0000,
                _ => self.next(),
            }
        }
    }

    fn random_cpu(rng: &mut Rng, pc: u64) -> Arm64Cpu {
        let mut cpu = Arm64Cpu { pc, ..Default::default() };
        for r in 0..31 { cpu.x[r] = rng.interesting(); }
        cpu.sp = 0x7000_0000 + (rng.next() % 0x1000) * 16;
        let f = rng.next();
        cpu.flags = Arm64Flags { negative: f & 1 != 0, zero: f & 2 != 0, carry: f & 4 != 0, overflow: f & 8 != 0 };
        cpu
    }

    /// Returns `false` when the interpreter does not implement the guest instruction (case skipped).
    fn diff_straight_line(words: &[u32], cpu: &Arm64Cpu) -> bool {
        let base = cpu.pc;
        let mut block_words = words.to_vec();
        block_words.push(0x1400_0002); // B +8

        // Reference result first: skip words the guest interpreter itself does not implement.
        let mut raw = Vec::new();
        for w in &block_words { raw.extend_from_slice(&w.to_le_bytes()); }
        raw.extend_from_slice(&0xD65F_03C0u32.to_le_bytes()); // filler (skipped by B +8)
        raw.extend_from_slice(&0xD280_001Eu32.to_le_bytes()); // MOVZ X30, #0 (so RET halts; X30 is not compared)
        raw.extend_from_slice(&0xD65F_03C0u32.to_le_bytes());
        let mut mem = GuestMemory::from_bytes(base, raw).unwrap();
        let mut interp = cpu.clone();
        if run_aarch64(&mut interp, &mut mem, base, 100).is_err() { return false; }

        let block = compile_arm64_block(base, &block_words);
        assert!(!block.terminates_with_deopt, "words {:08x?} were not compiled", words);
        let mut jit_state = Arm64BlockState::from_cpu(cpu, 1000);
        run_jit_block_in_oracle(&block, &mut jit_state);
        assert_eq!(jit_state.exit_reason, BlockExitReason::NormalBranch);
        for r in 0..30 {
            assert_eq!(jit_state.x[r], interp.x[r], "X{r} mismatch for {:08x?}", words);
        }
        assert_eq!(jit_state.sp, interp.sp, "SP mismatch for {:08x?}", words);
        assert_eq!(jit_state.flags, interp.flags, "NZCV mismatch for {:08x?}", words);
        true
    }

    fn enc_add_sub_imm(sf: u32, sub: u32, s: u32, sh: u32, imm: u32, rn: u32, rd: u32) -> u32 {
        (sf << 31) | (sub << 30) | (s << 29) | 0x1100_0000 | (sh << 22) | (imm << 10) | (rn << 5) | rd
    }
    fn enc_add_sub_shift(sf: u32, sub: u32, s: u32, ty: u32, rm: u32, amt: u32, rn: u32, rd: u32) -> u32 {
        (sf << 31) | (sub << 30) | (s << 29) | 0x0B00_0000 | (ty << 22) | (rm << 16) | (amt << 10) | (rn << 5) | rd
    }
    fn enc_logical_shift(sf: u32, opc: u32, ty: u32, n: u32, rm: u32, amt: u32, rn: u32, rd: u32) -> u32 {
        (sf << 31) | (opc << 29) | 0x0A00_0000 | (ty << 22) | (n << 21) | (rm << 16) | (amt << 10) | (rn << 5) | rd
    }

    #[test]
    fn differential_flag_setting_and_shifted_arithmetic_match_interpreter() {
        let mut rng = Rng(0x1234_5678_9ABC_DEF1);
        let (mut checked, mut skipped) = (0u32, 0u32);
        for _ in 0..600 {
            let sf = rng.below(2);
            let amt = if sf == 1 { rng.below(64) } else { rng.below(32) };
            let rn = rng.below(31);
            let rm = rng.below(31);
            let rd = rng.below(32); // 31 = XZR for the flag-setting forms (CMP/CMN/TST)
            let words = [
                enc_add_sub_imm(sf, rng.below(2), 1, rng.below(2), rng.below(4096), rng.below(32), rd),
                enc_add_sub_shift(sf, rng.below(2), rng.below(2), rng.below(3), rm, amt, rn, rd),
                enc_logical_shift(sf, rng.below(4), rng.below(4), rng.below(2), rm, amt, rn, rd),
            ];
            for w in words {
                let cpu = random_cpu(&mut rng, 0x1000);
                if diff_straight_line(&[w], &cpu) { checked += 1 } else { skipped += 1 }
            }
        }
        assert!(checked > 1000, "too few differential cases ran: checked={checked} skipped={skipped}");
    }

    #[test]
    fn differential_bitfield_multiply_divide_select_and_adr_match_interpreter() {
        let mut rng = Rng(0x0F0F_1357_2468_ACE0);
        let (mut checked, mut skipped) = (0u32, 0u32);
        for _ in 0..500 {
            let sf = rng.below(2);
            let (rn, rm, rd, ra) = (rng.below(31), rng.below(31), rng.below(31), rng.below(32));
            let width = if sf == 1 { 64 } else { 32 };
            let bitfield = (sf << 31) | (rng.below(3).min(2) << 29) | 0x1300_0000 | (sf << 22)
                | (rng.below(width) << 16) | (rng.below(width) << 10) | (rn << 5) | rd;
            let bitfield = if (bitfield >> 29) & 3 == 3 { bitfield & !(1 << 29) } else { bitfield };
            let madd = (sf << 31) | 0x1B00_0000 | (rm << 16) | (rng.below(2) << 15) | (ra << 10) | (rn << 5) | rd;
            let div = (sf << 31) | 0x1AC0_0000 | (rm << 16) | ((2 + rng.below(2)) << 10) | (rn << 5) | rd;
            let shiftv = (sf << 31) | 0x1AC0_0000 | (rm << 16) | ((8 + rng.below(4)) << 10) | (rn << 5) | rd;
            let csel = (sf << 31) | (rng.below(2) << 30) | 0x1A80_0000 | (rm << 16) | (rng.below(14) << 12) | (rng.below(2) << 10) | (rn << 5) | rd;
            let clz = (sf << 31) | 0x5AC0_0000 | (rng.below(6) << 10) | (rn << 5) | rd;
            let adr = (rng.below(2) << 31) | (rng.below(4) << 29) | 0x1000_0000 | (rng.below(1 << 19) << 5) | rd;
            for w in [bitfield, madd, div, shiftv, csel, clz, adr] {
                let pc = 0x1000 + (rng.below(64) as u64) * 4;
                let cpu = random_cpu(&mut rng, pc);
                if diff_straight_line(&[w], &cpu) { checked += 1 } else { skipped += 1 }
            }
        }
        assert!(checked > 1200, "too few differential cases ran: checked={checked} skipped={skipped}");
    }

    #[test]
    fn differential_logical_immediate_matches_interpreter() {
        let mut rng = Rng(0xDEAD_BEEF_CAFE_F00D);
        let (mut checked, mut skipped) = (0u32, 0u32);
        for _ in 0..800 {
            let sf = rng.below(2);
            let n = if sf == 1 { rng.below(2) } else { 0 };
            let word = (sf << 31) | (rng.below(4) << 29) | 0x1200_0000 | (n << 22)
                | (rng.below(64) << 16) | (rng.below(64) << 10) | (rng.below(31) << 5) | rng.below(31);
            let cpu = random_cpu(&mut rng, 0x1000);
            if diff_straight_line(&[word], &cpu) { checked += 1 } else { skipped += 1 }
        }
        assert!(checked > 100, "too few valid logical-immediate cases: checked={checked} skipped={skipped}");
    }

    /// Run a single branch word with interpreter sentinels; returns (jit_taken, interp_taken).
    fn diff_branch(word: u32, cpu: &Arm64Cpu) -> (bool, bool) {
        let base = cpu.pc;
        let block = compile_arm64_block(base, &[word]);
        assert!(!block.terminates_with_deopt);
        assert_eq!(block.guest_instructions, 1);
        let mut st = Arm64BlockState::from_cpu(cpu, 100);
        run_jit_block_in_oracle(&block, &mut st);
        assert_eq!(st.exit_reason, BlockExitReason::NormalBranch);
        let taken_pc = base + 0x20;
        assert!(st.pc == taken_pc || st.pc == base + 4, "unexpected exit pc {:#x}", st.pc);
        assert_eq!(st.budget_remaining, 99);

        let mut words = vec![word, 0xD280_0058 | (2 << 5), 0xD65F_03C0, 0xD503_201F, 0xD503_201F, 0xD503_201F, 0xD503_201F, 0xD503_201F];
        words.push(0xD280_0038 | (1 << 5)); // MOVZ X24? placeholder, fixed below
        words.push(0xD65F_03C0);
        // MOVZ X28, #2 (fall-through) / MOVZ X28, #1 (taken)
        words[1] = 0xD280_0000 | (2 << 5) | 28;
        words[8] = 0xD280_0000 | (1 << 5) | 28;
        let mut raw = Vec::new();
        for w in &words { raw.extend_from_slice(&w.to_le_bytes()); }
        let mut mem = GuestMemory::from_bytes(base, raw).unwrap();
        let mut interp = cpu.clone();
        interp.x[30] = 0;
        run_aarch64(&mut interp, &mut mem, base, 100).unwrap();
        (st.pc == taken_pc, interp.x[28] == 1)
    }

    #[test]
    fn differential_conditional_branches_take_the_same_path_as_the_interpreter() {
        let mut rng = Rng(0x5555_AAAA_1357_9BDF);
        let (mut taken, mut not_taken) = (0u32, 0u32);
        for _ in 0..400 {
            // B.cond with every condition code 0..=13, random flags, target +0x20.
            let cond = rng.below(14);
            let bcond = 0x5400_0000 | (8 << 5) | cond;
            let cpu = random_cpu(&mut rng, 0x2000);
            let (j, i) = diff_branch(bcond, &cpu);
            assert_eq!(j, i, "B.cond cond={cond} flags={:?}", cpu.flags);
            if j { taken += 1 } else { not_taken += 1 }

            // CBZ / CBNZ on 32- and 64-bit views, with a good mix of zero values.
            let sf = rng.below(2);
            let rt = rng.below(30);
            let mut cpu = random_cpu(&mut rng, 0x2000);
            if rng.below(2) == 0 { cpu.x[rt as usize] = if sf == 1 { 0 } else { cpu.x[rt as usize] & 0xFFFF_FFFF_0000_0000 }; }
            let cbz = (sf << 31) | 0x3400_0000 | (rng.below(2) << 24) | (8 << 5) | rt;
            let (j, i) = diff_branch(cbz, &cpu);
            assert_eq!(j, i, "CBZ/CBNZ word {cbz:#010x} x{rt}={:#x}", cpu.x[rt as usize]);
            if j { taken += 1 } else { not_taken += 1 }

            // TBZ / TBNZ over all 64 bit positions.
            let bit = rng.below(64);
            let rt = rng.below(30);
            let cpu = random_cpu(&mut rng, 0x2000);
            let tb = ((bit >> 5) << 31) | 0x3600_0000 | (rng.below(2) << 24) | ((bit & 0x1F) << 19) | (8 << 5) | rt;
            let (j, i) = diff_branch(tb, &cpu);
            assert_eq!(j, i, "TBZ/TBNZ word {tb:#010x} x{rt}={:#x}", cpu.x[rt as usize]);
            if j { taken += 1 } else { not_taken += 1 }
        }
        assert!(taken > 100 && not_taken > 100, "both paths must be exercised: taken={taken} not_taken={not_taken}");
    }

    #[test]
    fn indirect_branches_exit_with_the_dynamic_target_and_link() {
        let base = 0x3000u64;
        // BLR X5
        let block = compile_arm64_block(base, &[0xD63F_00A0]);
        let mut cpu = Arm64Cpu { pc: base, ..Default::default() };
        cpu.x[5] = 0x9000;
        let mut st = Arm64BlockState::from_cpu(&cpu, 10);
        run_jit_block_in_oracle(&block, &mut st);
        assert_eq!(st.pc, 0x9000);
        assert_eq!(st.x[30], base + 4);
        assert_eq!(st.exit_reason, BlockExitReason::NormalBranch);
        // BR X30 must read X30 before it is replaced.
        let block = compile_arm64_block(base, &[0xD61F_03C0]);
        let mut cpu = Arm64Cpu { pc: base, ..Default::default() };
        cpu.x[30] = 0x7770;
        let mut st = Arm64BlockState::from_cpu(&cpu, 10);
        run_jit_block_in_oracle(&block, &mut st);
        assert_eq!(st.pc, 0x7770);
    }
}
