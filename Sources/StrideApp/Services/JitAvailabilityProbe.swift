import Foundation
import Darwin
import StrideDexFFI

@_silgen_name("sys_icache_invalidate")
private func stride_sys_icache_invalidate(_ start: UnsafeMutableRawPointer, _ length: Int)

/// Real JIT capability probe (Phase 1 Part A + Phase 1B Milestone 1). It never
/// assumes availability: it asks the OS for an executable region, writes a
/// two-instruction stub (`mov x0, #42; ret`) and runs it. Only the executed
/// stub grants "available"; the attribution signals gathered alongside only
/// name *how* executable memory became possible (docs/JIT_ENVIRONMENTS.md 5.5):
/// debugger attach > entitlement install > jailbreak > unidentified.
///
/// The probe result is recorded into the Rust core via `stride_jit_capability_report`,
/// which resolves the stable `JitState` and builds the canonical
/// `[EVENT] JIT_CAPABILITY` session-log line — one source of truth for the format.
///
/// Phase 1B Milestone 1:
/// - Probes at most once per process launch per session (automatic callers share
///   a cached result); a manual retry is the documented escape hatch.
/// - A persistent crash sentinel brackets every dangerous operation. A SIGKILL
///   during the execution test cannot be caught, so the sentinel file is the
///   only witness: if it is still present on the next launch, the probe died
///   and every automatic probe reports `execution_test_failed` without
///   retrying. Only a manual retry (Settings) may attempt again.
/// - On iOS 26 TXM/SPTM hardware a debugger attach alone is not enough: when
///   the plain `mmap(MAP_JIT)` mapping is refused while `CS_DEBUGGED` is set,
///   the probe asks the attached debug server to prepare (or allocate) the
///   executable region through the StikDebug/StikJIT breakpoint protocol
///   (docs/JIT_ENVIRONMENTS.md 3.6).
///
/// `pthread_jit_write_protect_np` and `csops` are not declared in the iOS SDK
/// headers, so both are looked up with `dlsym` and only used when the system
/// really exports them. `MAP_JIT` is declared here because it is not guaranteed
/// to be visible to Swift on iOS.
enum JitAvailabilityProbe {
    struct Result {
        let available: Bool
        /// "debugger_attached" | "entitlement_install" | "jailbreak" | "map_jit" | "" when unavailable.
        let method: String
        let detail: String
        /// Canonical `[EVENT] JIT_CAPABILITY ...` line built by the Rust core for this
        /// report. Empty when the FFI is unavailable. Callers append it to the session
        /// log so the device log carries the exact wire-format event.
        let eventLine: String
    }

    private static let mapJit: Int32 = 0x0800
    /// cs_boring.h `CS_OPS_STATUS` and the two flags attributed from it.
    private static let csOpsStatus: UInt32 = 0
    private static let csDebugged: UInt32 = 0x1000_0000
    private static let csGetTaskAllow: UInt32 = 0x0000_0004

    /// Read-only jailbreak markers (docs/JIT_ENVIRONMENTS.md 5.4). Existence
    /// checks only: nothing is executed and nothing on the system is modified.
    private static let jailbreakMarkers = [
        "/var/jb", "/bootstrapped", "/Applications/Cydia.app", "/var/lib/dpkg", "/private/var/db/stash",
    ]

    /// Stable wire codes shared with stride_dex_runtime::jit_capability.
    private static let methodCodes: [String: UInt8] = [
        "debugger_attached": 1, "entitlement_install": 2, "jailbreak": 3, "map_jit": 4,
    ]
    private static let reasonNotArm64Host: UInt8 = 1
    private static let reasonNoExecutableMemory: UInt8 = 2
    private static let reasonExecutionTestFailed: UInt8 = 5
    private static let reasonExecutionTestWrongResult: UInt8 = 6
    private static let reasonDisabledByMode: UInt8 = 7

    // MARK: - Crash sentinel (Phase 1B Milestone 1)

    /// Decision of the pure crash-sentinel gate. Unit-tested in
    /// Tests/StrideTests/JitAvailabilityProbeTests.swift.
    enum GateDecision: Equatable {
        /// No witness of a previous crash (or the caller is a manual retry): probe.
        case proceed
        /// The last probe died during the execution test and this is not a
        /// manual retry: report `execution_test_failed`, do not probe.
        case blockedPreviousCrash
    }

    /// Pure gate: a previous crash blocks every automatic probe; only a manual
    /// retry from Settings may attempt again (docs/JIT_ENVIRONMENTS.md 5.6).
    static func gate(sentinelActive: Bool, manualRetry: Bool) -> GateDecision {
        sentinelActive && !manualRetry ? .blockedPreviousCrash : .proceed
    }

    /// Persistent "probe in progress" witness. A SIGKILL during the execution
    /// test cannot be caught, so the file's presence on the next launch is the
    /// only honest evidence that the probe died. Atomic write, plain delete;
    /// nothing here ever trusts a positive result across launches.
    static var sentinelFileURL: URL? {
        FileManager.default.urls(for: .documentDirectory, in: .userDomainMask).first
            .map { $0.appendingPathComponent("jit-probe-in-progress.sentinel") }
    }

    private static func armSentinel() {
        guard let url = sentinelFileURL else { return }
        try? Data("in-progress".utf8).write(to: url, options: .atomic)
    }

    private static func clearSentinel() {
        guard let url = sentinelFileURL else { return }
        try? FileManager.default.removeItem(at: url)
    }

    /// True when a previous probe armed the sentinel and never came back.
    static func sentinelActive() -> Bool {
        guard let url = sentinelFileURL else { return false }
        return FileManager.default.fileExists(atPath: url.path)
    }

    // MARK: - Once-per-launch cache (Phase 1B Milestone 1)

    private static let cacheLock = NSLock()
    private static var cachedResult: Result?

    private static func storeCached(_ result: Result) {
        cacheLock.lock()
        cachedResult = result
        cacheLock.unlock()
    }

    /// Latest probe result in this process (automatic result or last manual
    /// retry). The Settings row reads it without ever probing; a SwiftUI
    /// redraw never probes.
    static var lastResult: Result? {
        cacheLock.lock()
        defer { cacheLock.unlock() }
        return cachedResult
    }

    // MARK: - Block JIT engine

    private static var usedDebugProtocol = false
    private static var engineLine: String?

    /// Turns translation on after a successful probe and returns the session-log line.
    /// Armed with the crash sentinel: it executes a stub from the code arena.
    static func enableEngine() -> String {
        if let line = engineLine { return line }
        armSentinel()
        var buffer = [CChar](repeating: 0, count: 256)
        let status = stride_jit_engine_enable(usedDebugProtocol ? 1 : 0, &buffer, UInt32(buffer.count))
        if usedDebugProtocol { stride_jit_txm_debug_detach() }
        clearSentinel()
        let line = String(cString: buffer)
        if status == 0 { engineLine = line }
        return line
    }

    static func disableEngine() {
        stride_jit_engine_disable()
        engineLine = nil
    }

    static func engineStatsLine() -> String {
        var buffer = [CChar](repeating: 0, count: 256)
        _ = stride_jit_engine_stats_line(&buffer, UInt32(buffer.count))
        return String(cString: buffer)
    }

    static func benchmarkLine() -> String {
        var buffer = [CChar](repeating: 0, count: 256)
        armSentinel()
        _ = stride_jit_benchmark_line(&buffer, UInt32(buffer.count))
        clearSentinel()
        return String(cString: buffer)
    }

    // MARK: - Entry points

    /// Run the real capability ladder. Automatic callers (launch path) get the
    /// once-per-process result; `manualRetry: true` bypasses the cache and the
    /// crash-sentinel block and is the documented way to probe again from
    /// Settings after a failure.
    static func run(manualRetry: Bool = false, log: (String) -> Void = { NSLog("%@", $0) }) -> Result {
        if manualRetry {
            log("[MODE] JIT probe: manual retry requested")
        } else if let cached = lastResult {
            // Probe once per process launch per session; never on a redraw.
            return cached
        }
        if gate(sentinelActive: sentinelActive(), manualRetry: manualRetry) == .blockedPreviousCrash {
            let detail = "A previous probe crashed or was killed during the execution test. Automatic probing stays off for safety; retry manually from Settings when the environment changes."
            let result = Result(available: false, method: "", eventLine: "", detail: detail)
            let line = report(result, reason: reasonExecutionTestFailed, errnoValue: 0, log: log)
            let outcome = Result(available: false, method: "", eventLine: line, detail: detail)
            storeCached(outcome)
            return outcome
        }
        let outcome = runLadder(manualRetry: manualRetry, log: log)
        storeCached(outcome)
        return outcome
    }

    /// Force-interpreter mode: never probes; records the honest `disabled_by_mode`
    /// event and returns its canonical session-log line (docs/JIT_ENVIRONMENTS.md 7:
    /// "JIT never probed beyond a disabled-by-mode log line").
    static func reportDisabledByMode(log: (String) -> Void = { NSLog("%@", $0) }) -> String {
        let detail = "Force interpreter mode: JIT probing disabled by mode selection."
        let result = Result(available: false, method: "", eventLine: "", detail: detail)
        return report(result, reason: reasonDisabledByMode, errnoValue: 0, log: log)
    }

    /// The platform ladder. Phase 1B Milestone 1: the crash sentinel is armed
    /// around every dangerous operation (the TXM/SPTM breakpoint call, the
    /// stub write, the stub execution) and cleared only after a clean return.
    private static func runLadder(manualRetry: Bool, log: (String) -> Void) -> Result {
        #if arch(arm64) && !targetEnvironment(simulator)
        let pageSize = Int(getpagesize())
        let failed = UnsafeMutableRawPointer(bitPattern: -1)
        // Logged before anything that could terminate the process, so a crash on a newer iOS
        // is still attributable to the probe in the session log.
        log("[MODE] JIT probe: requesting executable memory")
        let mapping = mmap(nil, pageSize, PROT_READ | PROT_WRITE | PROT_EXEC,
                           MAP_PRIVATE | MAP_ANON | mapJit, -1, 0)
        var region: UnsafeMutableRawPointer?
        if let mapping = mapping, mapping != failed { region = mapping }
        var serverAllocated = false
        let debugged = (codeSigningFlags() ?? 0) & csDebugged != 0

        // Before iOS 26 an attached debugger (CS_DEBUGGED) lets an ordinary page be written
        // and then made executable with mprotect; no MAP_JIT and no breakpoint protocol.
        let needsTXM = ProcessInfo.processInfo.isOperatingSystemAtLeast(
            OperatingSystemVersion(majorVersion: 26, minorVersion: 0, patchVersion: 0))
        var protectAfterWrite = false
        if region == nil, debugged, !needsTXM {
            let writable = mmap(nil, pageSize, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANON, -1, 0)
            if let writable = writable, writable != failed {
                region = writable
                protectAfterWrite = true
            }
        }

        if region == nil, debugged, needsTXM {
            // iOS 26 TXM/SPTM: where the hardware protects page tables, a debugger
            // attach alone is not enough — every executable region must be prepared
            // through the attached debug server first (docs/JIT_ENVIRONMENTS.md 3.6).
            // The sentinel is armed across the brk: if no script handles it, the trap
            // kills the process and the next launch reports execution_test_failed
            // instead of retrying blindly.
            log("[MODE] JIT probe: mapping refused; trying the iOS 26 TXM/SPTM breakpoint protocol")
            armSentinel()
            let prepared = stride_jit_txm_prepare_region(nil, pageSize)
            if let prepared = prepared, prepared != failed {
                region = prepared
                serverAllocated = true
                usedDebugProtocol = true // detached after the engine has its arena
                clearSentinel()
                log("[MODE] JIT probe: debug server prepared an executable region")
            } else {
                clearSentinel()
                log("[MODE] JIT probe: TXM/SPTM protocol returned no region")
            }
        }

        guard let region else {
            let osErrno = errno
            let result = Result(available: false, method: "", eventLine: "",
                                detail: "The system refused an executable memory mapping (errno \(osErrno)).")
            let line = report(result, reason: reasonNoExecutableMemory, errnoValue: osErrno, log: log)
            return Result(available: false, method: "", eventLine: line, detail: result.detail)
        }
        defer { munmap(region, pageSize) }

        // A manual retry after a crash with the mapping already present: on TXM
        // hardware the mapping can exist and still not be executable, so the
        // retry asks the debug server to prepare this very region first.
        if manualRetry && !serverAllocated && debugged && needsTXM {
            armSentinel()
            let prepared = stride_jit_txm_prepare_region(region, pageSize)
            if let prepared = prepared, prepared != failed {
                usedDebugProtocol = true
                clearSentinel()
                log("[MODE] JIT probe: debug server prepared the mapped region (TXM/SPTM)")
            } else {
                clearSentinel()
                log("[MODE] JIT probe: TXM/SPTM prepare of the mapped region returned nothing")
            }
        }

        typealias WriteProtect = @convention(c) (Int32) -> Void
        let writeProtect: WriteProtect? = dlsym(UnsafeMutableRawPointer(bitPattern: -2), "pthread_jit_write_protect_np")
            .map { unsafeBitCast($0, to: WriteProtect.self) }

        let stub: [UInt32] = [0xD280_0540, 0xD65F_03C0] // mov x0, #42 ; ret
        armSentinel() // a kill during the write or the stub leaves the witness behind
        writeProtect?(0)
        stub.withUnsafeBytes { bytes in
            if let base = bytes.baseAddress { memcpy(region, base, bytes.count) }
        }
        writeProtect?(1)
        if protectAfterWrite && mprotect(region, pageSize, PROT_READ | PROT_EXEC) != 0 {
            let osErrno = errno
            clearSentinel()
            let detail = "The system refused to make memory executable (errno \(osErrno))."
            let result = Result(available: false, method: "", eventLine: "", detail: detail)
            let line = report(result, reason: reasonNoExecutableMemory, errnoValue: osErrno, log: log)
            return Result(available: false, method: "", eventLine: line, detail: detail)
        }
        stride_sys_icache_invalidate(region, stub.count * MemoryLayout<UInt32>.size)

        log("[MODE] JIT probe: running stub")
        typealias Stub = @convention(c) () -> Int
        let function = unsafeBitCast(region, to: Stub.self)
        let value = function()
        clearSentinel() // survived the execution test
        if value == 42 {
            let suffix = serverAllocated ? " (debug-server-prepared region)" : ""
            let result = Result(available: true, method: attributedMethodName(), eventLine: "",
                                detail: "Executable memory is available; the probe stub ran\(suffix).")
            let line = report(result, reason: 0, errnoValue: 0, log: log)
            return Result(available: true, method: result.method, eventLine: line, detail: result.detail)
        }
        let result = Result(available: false, method: "", eventLine: "",
                            detail: "Executable memory mapped, but the probe stub returned \(value).")
        let line = report(result, reason: reasonExecutionTestWrongResult, errnoValue: 0, log: log)
        return Result(available: false, method: "", eventLine: line, detail: result.detail)
        #else
        let result = Result(available: false, method: "", eventLine: "",
                            detail: "JIT probing requires a physical arm64 iOS device.")
        let line = report(result, reason: reasonNotArm64Host, errnoValue: 0, log: log)
        return Result(available: false, method: "", eventLine: line, detail: result.detail)
        #endif
    }

    // MARK: - Attribution (never gates availability; names the mechanism only)

    /// csops(CS_OPS_STATUS) flags, resolved at runtime so linking never depends
    /// on the symbol being exported by the current SDK.
    private static func codeSigningFlags() -> UInt32? {
        typealias CSOps = @convention(c) (Int32, UInt32, UnsafeMutableRawPointer, Int) -> Int32
        guard let handle = dlsym(UnsafeMutableRawPointer(bitPattern: -2), "csops") else { return nil }
        let csops = unsafeBitCast(handle, to: CSOps.self)
        var flags: UInt32 = 0
        guard csops(getpid(), csOpsStatus, &flags, MemoryLayout<UInt32>.size) == 0 else { return nil }
        return flags
    }

    /// Precedence per docs/JIT_ENVIRONMENTS.md 5.5:
    /// debugger_attached > entitlement_install > jailbreak > map_jit.
    private static func attributedMethodName() -> String {
        if let flags = codeSigningFlags() {
            if flags & csDebugged != 0 { return "debugger_attached" }
            if flags & csGetTaskAllow != 0 { return "entitlement_install" }
        }
        if jailbreakMarkers.contains(where: { FileManager.default.fileExists(atPath: $0) }) {
            return "jailbreak"
        }
        return "map_jit"
    }

    // MARK: - Rust-core reporting (single source of truth for the session event)

    /// Records the probe into the Rust core, which resolves the stable JitState and
    /// builds the canonical `[EVENT] JIT_CAPABILITY` line. Invalid wire codes are
    /// rejected there (status 2) rather than coerced, so this call can never turn a
    /// failed probe into a claim. Returns the canonical line for the session log.
    private static func report(_ result: Result, reason: UInt8, errnoValue: Int32, log: (String) -> Void) -> String {
        let methodCode = methodCodes[result.method] ?? 0
        let available: UInt8 = result.available ? 1 : 0
        let status = result.detail.withCString { detail in
            stride_jit_capability_report(available, methodCode, reason, errnoValue, detail)
        }
        guard status == 0 else { return "" }
        var buffer = [CChar](repeating: 0, count: 256)
        guard stride_jit_capability_event_line(&buffer, UInt32(buffer.count)) == 0 else { return "" }
        let line = String(cString: buffer)
        log(line)
        return line
    }
}
