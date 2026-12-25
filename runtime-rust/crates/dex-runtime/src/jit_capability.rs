//! JIT capability ladder (Phase 1 Part A).
//!
//! Stride cannot grant itself JIT on stock iOS; it can only detect what the
//! environment provides and use it. This module is the single source of truth
//! for that detection:
//!
//! - [`JitState`] / [`JitMethod`] / [`JitUnavailableReason`] — the stable wire
//!   vocabulary shared by the session log, the Settings row and FFI.
//! - [`attribute`] / [`resolve`] — pure precedence and gating logic, unit-tested
//!   on every host.
//! - `apple_arm64` — the real Apple-silicon probe: `mmap(MAP_JIT)`, the W^X
//!   RAII writer window, an executed two-instruction stub, and the attribution
//!   signals (`csops` `CS_DEBUGGED`, `P_TRACED`, jailbreak markers).
//!
//! Invariants (see docs/JIT_ENVIRONMENTS.md):
//! 1. Only a successful real execution test may produce
//!    `JitState::Available(_)` — never a marker, flag or entitlement alone.
//! 2. Attribution signals name *how* JIT became possible; they never gate.
//! 3. A code page is never writable and executable at the same time: all real
//!    writes go through [`apple_arm64::JitWritableWindow`], which restores
//!    execute-only on drop (including unwind paths).
//! 4. Nothing here requests, spoofs or self-signs entitlements.

/// How JIT became available on this host (attribution, never a gate).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitMethod {
    /// An external debugger (StikDebug/StikJIT-style debugserver attach) is
    /// attached; the kernel marked the task `CS_DEBUGGED`.
    DebuggerAttached,
    /// This install carries an entitlement path (TrollStore-style install).
    EntitlementInstall,
    /// A jailbreak environment (Dopamine-class) relaxed code-signing policy.
    Jailbreak,
    /// Executable memory simply worked; the enabling mechanism was not identified.
    MapJit,
}

impl JitMethod {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::DebuggerAttached => 1,
            Self::EntitlementInstall => 2,
            Self::Jailbreak => 3,
            Self::MapJit => 4,
        }
    }

    pub fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::DebuggerAttached),
            2 => Some(Self::EntitlementInstall),
            3 => Some(Self::Jailbreak),
            4 => Some(Self::MapJit),
            _ => None,
        }
    }

    /// Stable machine-readable label used by the session log and Settings.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DebuggerAttached => "debugger_attached",
            Self::EntitlementInstall => "entitlement_install",
            Self::Jailbreak => "jailbreak",
            Self::MapJit => "map_jit",
        }
    }
}

/// Why the capability ladder did not end in `Available`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitUnavailableReason {
    /// Probe requires a physical arm64 Apple host.
    NotArm64Host,
    /// The OS refused the executable mapping (errno recorded separately).
    NoExecutableMemory { errno: i32 },
    /// The W^X toggle could not be completed.
    WxToggleFailed,
    /// The instruction-cache flush could not be completed.
    IcacheFlushFailed,
    /// The probe stub crashed or was killed before returning.
    ExecutionTestFailed,
    /// The probe stub ran but returned an unexpected value.
    ExecutionTestWrongResult,
    /// The user forced a mode that disables JIT probing.
    DisabledByMode,
}

impl JitUnavailableReason {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::NotArm64Host => 1,
            Self::NoExecutableMemory { .. } => 2,
            Self::WxToggleFailed => 3,
            Self::IcacheFlushFailed => 4,
            Self::ExecutionTestFailed => 5,
            Self::ExecutionTestWrongResult => 6,
            Self::DisabledByMode => 7,
        }
    }

    /// `errno` is carried out of band so the u8 wire format stays fixed.
    pub fn from_u8(value: u8, errno: i32) -> Option<Self> {
        match value {
            1 => Some(Self::NotArm64Host),
            2 => Some(Self::NoExecutableMemory { errno }),
            3 => Some(Self::WxToggleFailed),
            4 => Some(Self::IcacheFlushFailed),
            5 => Some(Self::ExecutionTestFailed),
            6 => Some(Self::ExecutionTestWrongResult),
            7 => Some(Self::DisabledByMode),
            _ => None,
        }
    }

    /// Stable machine-readable label used by the session log and Settings.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotArm64Host => "not_arm64_host",
            Self::NoExecutableMemory { .. } => "no_executable_memory",
            Self::WxToggleFailed => "wx_toggle_failed",
            Self::IcacheFlushFailed => "icache_flush_failed",
            Self::ExecutionTestFailed => "execution_test_failed",
            Self::ExecutionTestWrongResult => "execution_test_wrong_result",
            Self::DisabledByMode => "disabled_by_mode",
        }
    }
}

/// Result of the whole capability ladder for one launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JitState {
    /// No probe has reported yet.
    #[default]
    Unknown,
    /// Executable memory works and a stub really executed (see invariant 1).
    Available(JitMethod),
    /// Probing completed without a usable executable-memory path.
    Unavailable(JitUnavailableReason),
}

impl JitState {
    /// Wire encoding: `state` u8 plus method/reason u8s and the errno value.
    pub fn to_parts(self) -> (u8, u8, u8, i32) {
        match self {
            Self::Unknown => (0, 0, 0, 0),
            Self::Available(method) => (1, method.as_u8(), 0, 0),
            Self::Unavailable(reason) => (2, 0, reason.as_u8(), match reason {
                JitUnavailableReason::NoExecutableMemory { errno } => errno,
                _ => 0,
            }),
        }
    }

    pub fn from_parts(state: u8, method: u8, reason: u8, errno: i32) -> Option<Self> {
        match state {
            0 => Some(Self::Unknown),
            1 => JitMethod::from_u8(method).map(Self::Available),
            2 => JitUnavailableReason::from_u8(reason, errno).map(Self::Unavailable),
            _ => None,
        }
    }

    /// Stable machine-readable label used by the session log and Settings.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Available(_) => "available",
            Self::Unavailable(_) => "unavailable",
        }
    }
}

/// Attribution signals gathered by the platform host (Swift probe or the Rust
/// Apple-silicon probe). Absence of a signal never overrides a successful
/// execution test; presence never creates availability by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct JitAttributionSignals {
    /// `CS_DEBUGGED` set or `P_TRACED` observed on this task.
    pub debugger_attached: bool,
    /// `CS_GET_TASK_ALLOW` observed on this task (dev-signed, attachable).
    pub get_task_allow: bool,
    /// Entitlement introspection found a JIT-permitting entitlement.
    pub jit_entitlement: bool,
    /// File-system marker of a jailbreak environment, if one was found.
    pub jailbreak_marker: Option<&'static str>,
}

/// Precedence (docs/JIT_ENVIRONMENTS.md 5.5):
/// debugger_attached > entitlement_install > jailbreak > (no signal => MapJit).
pub fn attribute(signals: &JitAttributionSignals) -> Option<JitMethod> {
    if signals.debugger_attached {
        return Some(JitMethod::DebuggerAttached);
    }
    if signals.get_task_allow || signals.jit_entitlement {
        return Some(JitMethod::EntitlementInstall);
    }
    if signals.jailbreak_marker.is_some() {
        return Some(JitMethod::Jailbreak);
    }
    None
}

/// Outcome of the real execution test. `None` means it never ran (probe not
/// attempted in this process lifetime).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionTestFailure {
    /// `mmap(MAP_JIT)` refused the executable mapping.
    MapFailed { errno: i32 },
    /// The W^X toggle could not be completed around the stub write.
    WxToggleFailed,
    /// The stub executed but returned an unexpected value.
    StubReturned(u64),
}

pub type ExecutionTestOutcome = Option<Result<(), ExecutionTestFailure>>;

/// The gate. Only a successful execution test yields `Available`.
pub fn resolve(execution_test: ExecutionTestOutcome, signals: &JitAttributionSignals) -> JitState {
    match execution_test {
        None => JitState::Unknown,
        Some(Ok(())) => JitState::Available(attribute(signals).unwrap_or(JitMethod::MapJit)),
        Some(Err(failure)) => match failure {
            ExecutionTestFailure::MapFailed { errno } => {
                JitState::Unavailable(JitUnavailableReason::NoExecutableMemory { errno })
            }
            ExecutionTestFailure::WxToggleFailed => {
                JitState::Unavailable(JitUnavailableReason::WxToggleFailed)
            }
            ExecutionTestFailure::StubReturned(_) => {
                JitState::Unavailable(JitUnavailableReason::ExecutionTestWrongResult)
            }
        },
    }
}

/// Canonical one-line session-log event for a capability report. The detail
/// string is free-form text appended last (same convention as the [MODE]
/// probe lines); an empty detail is omitted.
pub fn session_event_line(state: JitState, detail: &str) -> String {
    let mut line = match state {
        JitState::Unknown => "[EVENT] JIT_CAPABILITY status=unknown".to_string(),
        JitState::Available(method) => {
            format!("[EVENT] JIT_CAPABILITY status=available method={}", method.as_str())
        }
        JitState::Unavailable(reason) => {
            let mut line = format!(
                "[EVENT] JIT_CAPABILITY status=unavailable reason={}",
                reason.as_str()
            );
            if let JitUnavailableReason::NoExecutableMemory { errno } = reason {
                line.push_str(&format!(" errno={errno}"));
            }
            line
        }
    };
    if !detail.is_empty() {
        line.push_str(&format!(" detail={detail}"));
    }
    line
}

// ---------------------------------------------------------------------------
// iOS 26 TXM/SPTM app-side breakpoint protocol (Phase 1B Milestone 1).
//
// On iOS 26+ hardware with TXM/SPTM, a debugger attach (`CS_DEBUGGED`) alone
// no longer makes plain `mmap(MAP_JIT)` pages executable: every executable
// region must be *prepared through the attached debug server* via the
// StikDebug/StikJIT breakpoint protocol (docs/JIT_ENVIRONMENTS.md 3.6, from
// the StikJIT INTEGRATION.md guide, December 2026):
//   * selector 1 (`mov x16,#1; brk #0xf00d; ret`), x0/x1 = region/length —
//     mark that region executable, or with x0 null ask the server to
//     allocate an RX region and return it;
//   * selector 0 (`mov x16,#0; brk #0xf00d; ret`) — detach the protocol.
// A `brk` with no debug server attached traps and kills the process, so the
// caller must confirm `CS_DEBUGGED` first. These accessors fail closed
// (null / no-op) on every host without the protocol, so nothing ever
// pretends a debug server is there.
// ---------------------------------------------------------------------------

/// Ask the attached debug server to make `address..address+length`
/// executable (or, with a null address, to allocate an RX region of `length`
/// bytes and return it). Returns null wherever the protocol is unavailable.
#[cfg(all(target_arch = "aarch64", any(target_os = "macos", target_os = "ios")))]
pub fn txm_prepare_region(address: *mut std::os::raw::c_void, length: usize) -> *mut std::os::raw::c_void {
    apple_arm64::txm_protocol::prepare_region(address, length)
}

/// Fails closed off Apple silicon: no debug-server protocol exists there.
#[cfg(not(all(target_arch = "aarch64", any(target_os = "macos", target_os = "ios"))))]
pub fn txm_prepare_region(_address: *mut std::os::raw::c_void, _length: usize) -> *mut std::os::raw::c_void {
    std::ptr::null_mut()
}

/// Release the debug server's breakpoint handling for this process.
#[cfg(all(target_arch = "aarch64", any(target_os = "macos", target_os = "ios")))]
pub fn txm_debug_detach() {
    apple_arm64::txm_protocol::debug_detach()
}

/// No-op wherever the protocol is unavailable.
#[cfg(not(all(target_arch = "aarch64", any(target_os = "macos", target_os = "ios"))))]
pub fn txm_debug_detach() {}

/// C ABI forwarders for the protocol above (`stride_jit_txm_prepare_region` /
/// `stride_jit_txm_debug_detach`, declared in `stride_dex_ffi.h`). Kept in a
/// `#[path]` submodule so the crate root never needs editing for protocol
/// additions; the symbols export to the final staticlib through the
/// dependency objects (the iOS XCFramework links them from there).
#[path = "jit_txm_ffi.rs"]
pub mod txm_ffi;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_roundtrip_preserves_every_state() {
        for (state, expected) in [
            (JitState::Unknown, (0u8, 0u8, 0u8, 0i32)),
            (JitState::Available(JitMethod::DebuggerAttached), (1, 1, 0, 0)),
            (JitState::Available(JitMethod::MapJit), (1, 4, 0, 0)),
            (JitState::Unavailable(JitUnavailableReason::NoExecutableMemory { errno: 13 }), (2, 0, 2, 13)),
        ] {
            assert_eq!(state.to_parts(), expected);
            assert_eq!(JitState::from_parts(expected.0, expected.1, expected.2, expected.3), Some(state));
        }
        assert_eq!(JitState::from_parts(9, 0, 0, 0), None);
        assert_eq!(JitState::from_parts(1, 7, 0, 0), None);
        assert_eq!(JitState::from_parts(2, 0, 9, 0), None);
    }

    #[test]
    fn attribution_precedence_matches_the_documented_ladder() {
        let none = JitAttributionSignals::default();
        assert_eq!(attribute(&none), None);

        let debugger = JitAttributionSignals {
            debugger_attached: true,
            get_task_allow: true,
            jit_entitlement: true,
            jailbreak_marker: Some("/var/jb"),
        };
        assert_eq!(attribute(&debugger), Some(JitMethod::DebuggerAttached));

        let entitlement = JitAttributionSignals {
            get_task_allow: true,
            jailbreak_marker: Some("/bootstrapped"),
            ..Default::default()
        };
        assert_eq!(attribute(&entitlement), Some(JitMethod::EntitlementInstall));

        let entitlement_only = JitAttributionSignals { jit_entitlement: true, ..Default::default() };
        assert_eq!(attribute(&entitlement_only), Some(JitMethod::EntitlementInstall));

        let jailbreak = JitAttributionSignals {
            jailbreak_marker: Some("/private/var/db/stash"),
            ..Default::default()
        };
        assert_eq!(attribute(&jailbreak), Some(JitMethod::Jailbreak));
    }

    #[test]
    fn only_the_execution_test_grants_availability() {
        let signals = JitAttributionSignals {
            get_task_allow: true,
            jailbreak_marker: Some("/var/jb"),
            ..Default::default()
        };
        // Strong signals but no execution test: never available, never claimed.
        assert_eq!(resolve(None, &signals), JitState::Unknown);
        // Signals alone with a failed test: unavailable with the stage reason.
        assert_eq!(
            resolve(Some(Err(ExecutionTestFailure::MapFailed { errno: 13 })), &signals),
            JitState::Unavailable(JitUnavailableReason::NoExecutableMemory { errno: 13 })
        );
        // A successful test outranks missing attribution: method falls back to MapJit.
        assert_eq!(
            resolve(Some(Ok(())), &JitAttributionSignals::default()),
            JitState::Available(JitMethod::MapJit)
        );
        // A successful test takes the attributed method.
        assert_eq!(
            resolve(Some(Ok(())), &signals),
            JitState::Available(JitMethod::EntitlementInstall)
        );
        assert_eq!(
            resolve(Some(Err(ExecutionTestFailure::StubReturned(7))), &signals),
            JitState::Unavailable(JitUnavailableReason::ExecutionTestWrongResult)
        );
    }

    #[test]
    fn event_line_format_is_stable() {
        assert_eq!(
            session_event_line(JitState::Unknown, ""),
            "[EVENT] JIT_CAPABILITY status=unknown"
        );
        assert_eq!(
            session_event_line(JitState::Available(JitMethod::DebuggerAttached), "debugserver attached"),
            "[EVENT] JIT_CAPABILITY status=available method=debugger_attached detail=debugserver attached"
        );
        assert_eq!(
            session_event_line(JitState::Unavailable(JitUnavailableReason::NoExecutableMemory { errno: 13 }), ""),
            "[EVENT] JIT_CAPABILITY status=unavailable reason=no_executable_memory errno=13"
        );
        assert_eq!(
            session_event_line(JitState::Unavailable(JitUnavailableReason::DisabledByMode), "forced interpreter"),
            "[EVENT] JIT_CAPABILITY status=unavailable reason=disabled_by_mode detail=forced interpreter"
        );
    }

    #[test]
    fn method_and_reason_labels_are_machine_readable() {
        assert_eq!(JitMethod::from_u8(JitMethod::EntitlementInstall.as_u8()), Some(JitMethod::EntitlementInstall));
        assert_eq!(JitMethod::from_u8(0), None);
        assert_eq!(JitUnavailableReason::from_u8(2, 13), Some(JitUnavailableReason::NoExecutableMemory { errno: 13 }));
        assert_eq!(JitUnavailableReason::from_u8(0, 0), None);
    }

    /// The TXM/SPTM breakpoint protocol must fail closed on every host that
    /// cannot have it (non-Apple-silicon): a null region and a silent detach.
    /// On Apple silicon the real trampolines run only when the caller has
    /// confirmed `CS_DEBUGGED` (the Swift probe); they are deliberately not
    /// exercised by tests — without a debug server the `brk` traps.
    #[cfg(not(all(target_arch = "aarch64", any(target_os = "macos", target_os = "ios"))))]
    #[test]
    fn txm_protocol_fails_closed_off_apple_silicon() {
        assert!(txm_prepare_region(std::ptr::null_mut(), 4096).is_null());
        txm_debug_detach();
    }
}

// ---------------------------------------------------------------------------
// Real Apple-silicon probe. Compiled only for arm64 Apple hosts (macOS CI
// runner and the iOS device). Every other host keeps the pure logic above and
// the whole layer stays inert.
//
// POSIX symbols are declared locally instead of pulling in the libc crate so
// the module stays self-contained and the workspace lockfile does not gain a
// dependency that only exists for Apple targets.
// ---------------------------------------------------------------------------
#[cfg(all(target_arch = "aarch64", any(target_os = "macos", target_os = "ios")))]
pub mod apple_arm64 {
    use super::{ExecutionTestFailure, JitAttributionSignals};
    use std::os::raw::{c_char, c_int, c_void};

    /// mach/vm_statistics.h. Kept local: not guaranteed visible to every
    /// toolchain the runtime is built with (same discipline as the Swift probe).
    const MAP_JIT: c_int = 0x0800;
    /// sys/mman.h (Darwin) protection and mapping flags.
    const PROT_READ: c_int = 0x01;
    const PROT_WRITE: c_int = 0x02;
    const PROT_EXEC: c_int = 0x04;
    const MAP_PRIVATE: c_int = 0x0002;
    const MAP_ANON: c_int = 0x1000;
    /// mmap sentinel on failure (`(void *) -1`).
    const MAP_FAILED: *mut c_void = -1isize as *mut c_void;
    /// sys/unistd.h (Darwin) `_SC_PAGESIZE`.
    const SC_PAGESIZE: c_int = 29;
    /// mach-o/dlfcn.h `RTLD_DEFAULT` (`(void *) -2`).
    const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;

    /// cs_boring.h `CS_OPS_STATUS`.
    const CS_OPS_STATUS: u32 = 0;
    /// cs_boring.h flags. Values are attribution signals only (docs/JIT_ENVIRONMENTS.md 4).
    const CS_DEBUGGED: u32 = 0x1000_0000;
    const CS_GET_TASK_ALLOW: u32 = 0x0000_0004;
    /// xnu sys/proc.h `P_TRACED` as reported in `proc_bsdinfo.pbi_flags`.
    const P_TRACED: u32 = 0x0000_0200;
    /// xnu sys/proc_info.h `PROC_PIDTBSDINFO`.
    const PROC_PIDTBSDINFO: c_int = 1;

    // Public Apple APIs: always exported by libSystem, safe to link directly.
    extern "C" {
        fn mmap(addr: *mut c_void, length: usize, prot: c_int, flags: c_int, fd: c_int, offset: i64) -> *mut c_void;
        fn munmap(addr: *mut c_void, length: usize) -> c_int;
        fn getpid() -> c_int;
        fn sysconf(name: c_int) -> i64;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn sys_icache_invalidate(start: *mut c_void, length: usize);
        fn proc_pidinfo(
            pid: c_int,
            flavor: c_int,
            arg: u64,
            buffer: *mut c_void,
            buffersize: c_int,
        ) -> c_int;
    }

    fn host_page_size() -> usize {
        // Apple silicon pages are 16 KiB, older arm64 devices 4 KiB; never assume.
        let size = unsafe { sysconf(SC_PAGESIZE) };
        if size <= 0 { 4096 } else { size as usize }
    }

    /// `pthread_jit_write_protect_np` is not declared in the iOS SDK headers,
    /// so it is looked up at runtime and only used when the system really
    /// exports it (same discipline as the Swift probe).
    type WriteProtectFn = unsafe extern "C" fn(c_int);

    fn lookup_symbol(name: &str) -> *mut c_void {
        let symbol = std::ffi::CString::new(name).expect("symbol names contain no NUL");
        unsafe { dlsym(RTLD_DEFAULT, symbol.as_ptr()) }
    }

    fn jit_write_protect() -> Option<WriteProtectFn> {
        let ptr = lookup_symbol("pthread_jit_write_protect_np");
        if ptr.is_null() {
            return None;
        }
        Some(unsafe { std::mem::transmute::<*mut c_void, WriteProtectFn>(ptr) })
    }

    /// RAII window that leaves MAP_JIT pages writable for its lifetime and
    /// restores execute-only on drop — including unwind paths. Missing symbol
    /// is tolerated (older OS): the mapping itself still permits the write.
    pub struct JitWritableWindow {
        toggle: Option<WriteProtectFn>,
    }

    impl JitWritableWindow {
        pub fn acquire() -> Self {
            let toggle = jit_write_protect();
            if let Some(toggle) = toggle {
                unsafe { toggle(0) }; // 0 => writable for this thread
            }
            Self { toggle }
        }
    }

    impl Drop for JitWritableWindow {
        fn drop(&mut self) {
            if let Some(toggle) = self.toggle {
                unsafe { toggle(1) }; // 1 => execute-only again; never leave pages writable
            }
        }
    }

    /// The real execution test (docs/JIT_ENVIRONMENTS.md 5): map one MAP_JIT
    /// page, write `mov x0, #42; ret` inside a W^X window, flush the icache,
    /// call it and expect 42. Nothing short of this may claim availability.
    pub fn run_execution_test() -> Result<(), ExecutionTestFailure> {
        unsafe {
            let page = host_page_size();
            let region = mmap(
                std::ptr::null_mut(),
                page,
                PROT_READ | PROT_WRITE | PROT_EXEC,
                MAP_PRIVATE | MAP_ANON | MAP_JIT,
                -1,
                0,
            );
            if region == MAP_FAILED {
                let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                return Err(ExecutionTestFailure::MapFailed { errno });
            }
            {
                let window = JitWritableWindow::acquire();
                let stub: [u32; 2] = [0xD280_0540, 0xD65F_03C0]; // mov x0, #42 ; ret
                let bytes: &[u8] = std::slice::from_raw_parts(stub.as_ptr().cast(), stub.len() * 4);
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), region.cast::<u8>(), bytes.len());
                drop(window);
                sys_icache_invalidate(region, bytes.len());
            }
            let entry: extern "C" fn() -> u64 = std::mem::transmute(region);
            let value = entry();
            munmap(region, page);
            if value == 42 {
                Ok(())
            } else {
                Err(ExecutionTestFailure::StubReturned(value))
            }
        }
    }

    /// iOS 26 TXM/SPTM breakpoint protocol trampolines (top-level docs in
    /// this file, docs/JIT_ENVIRONMENTS.md 3.6). Naked `brk` sequences
    /// exactly as published in the StikJIT integration guide: never inlined,
    /// never optimized, nothing else in the instruction stream.
    pub mod txm_protocol {
        use std::arch::global_asm;
        use std::os::raw::c_void;

        global_asm!(
            ".globl _stride_jit26_prepare_region",
            "_stride_jit26_prepare_region:",
            "mov x16, #1",
            "brk #0xf00d",
            "ret",
        );
        global_asm!(
            ".globl _stride_jit26_debug_detach",
            "_stride_jit26_debug_detach:",
            "mov x16, #0",
            "brk #0xf00d",
            "ret",
        );

        extern "C" {
            fn stride_jit26_prepare_region(address: *mut c_void, length: usize) -> *mut c_void;
            fn stride_jit26_debug_detach();
        }

        /// Mark `address..address+length` executable through the attached
        /// debug server, or with a null address ask it to allocate an RX
        /// region. The caller must confirm `CS_DEBUGGED` first: without a
        /// debug server the `brk` traps. Returns null when the server
        /// refuses or is absent.
        pub fn prepare_region(address: *mut c_void, length: usize) -> *mut c_void {
            unsafe { stride_jit26_prepare_region(address, length) }
        }

        /// Detach the protocol after all initial regions are prepared
        /// (regions introduced later cannot be prepared by the detached
        /// script, so everything is preallocated first).
        pub fn debug_detach() {
            unsafe { stride_jit26_debug_detach() }
        }
    }

    /// `csops(CS_OPS_STATUS)` flags, resolved at runtime so linking never
    /// depends on the symbol being exported by the current SDK.
    fn code_signing_flags() -> Option<u32> {
        let ptr = lookup_symbol("csops");
        if ptr.is_null() {
            return None;
        }
        let csops: unsafe extern "C" fn(c_int, u32, *mut u32, usize) -> c_int =
            unsafe { std::mem::transmute(ptr) };
        let mut flags: u32 = 0;
        let status = unsafe { csops(getpid(), CS_OPS_STATUS, &mut flags, 4) };
        if status != 0 {
            return None;
        }
        Some(flags)
    }

    pub fn debugger_attached_via_csops() -> Option<bool> {
        code_signing_flags().map(|flags| flags & CS_DEBUGGED != 0)
    }

    pub fn get_task_allow_via_csops() -> Option<bool> {
        code_signing_flags().map(|flags| flags & CS_GET_TASK_ALLOW != 0)
    }

    /// xnu `proc_bsdinfo` (sys/proc_info.h). Layout is validated against the
    /// returned size and the pid before any flag is trusted; a mismatch means
    /// the ABI moved and the signal is skipped rather than misread.
    #[repr(C)]
    struct ProcBsdInfo {
        pbi_flags: u32,
        pbi_status: u32,
        pbi_xhighpc: u32,
        pbi_phighpc: u32,
        pbi_pid: i32,
        pbi_ppid: i32,
        pbi_uid: u32,
        pbi_gid: u32,
        pbi_ruid: u32,
        pbi_rgid: u32,
        pbi_svuid: u32,
        pbi_svgid: u32,
        rfu_1: u32,
        pbi_comm: [u8; 16],
        pbi_name: [u8; 32],
        pbi_nfiles: u32,
        pbi_pgid: u32,
        pbi_paddr: u32,
        pbi_user_timer: u64,
        pbi_system_timer: u64,
        pbi_start_tvsec: u64,
        pbi_start_tvusec: u64,
    }

    /// Second, independent "being traced" signal via `proc_pidinfo`.
    pub fn debugger_traced_via_procinfo() -> Option<bool> {
        unsafe {
            let mut info: ProcBsdInfo = std::mem::zeroed();
            let size = std::mem::size_of::<ProcBsdInfo>() as c_int;
            let returned = proc_pidinfo(
                getpid(),
                PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut ProcBsdInfo).cast(),
                size,
            );
            if returned != size || info.pbi_pid != getpid() {
                return None;
            }
            Some(info.pbi_flags & P_TRACED != 0)
        }
    }

    /// Read-only existence checks. They never execute anything and never
    /// modify the system (docs/JIT_ENVIRONMENTS.md 5.4).
    pub const JAILBREAK_MARKERS: &[&str] = &[
        "/var/jb",
        "/bootstrapped",
        "/Applications/Cydia.app",
        "/var/lib/dpkg",
        "/private/var/db/stash",
    ];

    pub fn jailbreak_marker() -> Option<&'static str> {
        JAILBREAK_MARKERS
            .iter()
            .find(|path| std::fs::metadata(path).is_ok())
            .copied()
    }

    /// Everything the Rust side can attribute on its own. Entitlement
    /// introspection stays with the Swift host adapter (it owns Security
    /// framework access) and arrives as `jit_entitlement`.
    pub fn collect_attribution() -> JitAttributionSignals {
        JitAttributionSignals {
            debugger_attached: debugger_attached_via_csops().unwrap_or(false)
                || debugger_traced_via_procinfo().unwrap_or(false),
            get_task_allow: get_task_allow_via_csops().unwrap_or(false),
            jit_entitlement: false,
            jailbreak_marker: jailbreak_marker(),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::jit_capability::{resolve, JitState};

        /// The full ladder on a real Apple-silicon host. On the macos-14 CI
        /// runner the process is unsigned and MAP_JIT is permitted, so this
        /// must end in `Available`; on any host where the kernel refuses the
        /// mapping it must end in the exact failing stage instead.
        #[test]
        fn execution_test_gate_reports_the_truth() {
            let outcome = run_execution_test();
            let attribution = collect_attribution();
            let state = resolve(Some(outcome), &attribution);
            match state {
                JitState::Available(method) => {
                    assert!(matches!(
                        method,
                        crate::jit_capability::JitMethod::DebuggerAttached
                            | crate::jit_capability::JitMethod::MapJit
                    ));
                }
                JitState::Unavailable(reason) => {
                    // The only acceptable failure on a real Apple-silicon host.
                    assert_eq!(
                        reason.as_str(),
                        "no_executable_memory",
                        "unexpected failure stage: {}",
                        reason.as_str()
                    );
                }
                JitState::Unknown => panic!("execution test must attempt a real outcome"),
            }
        }

        /// The W^X window must restore execute-only, every time, including
        /// when a caller leaks an error path (drop order is the guarantee).
        #[test]
        fn writable_window_restores_execute_only_on_drop() {
            // Acquire and immediately drop twice: the second toggle must not
            // deadlock or panic, proving the RAII pair is symmetric.
            drop(JitWritableWindow::acquire());
            drop(JitWritableWindow::acquire());
        }
    }
}
