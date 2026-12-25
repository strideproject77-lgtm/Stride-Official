import Foundation
import Darwin
import StrideDexFFI

@_silgen_name("sys_icache_invalidate")
private func stride_sys_icache_invalidate(_ start: UnsafeMutableRawPointer, _ length: Int)

/// Real JIT capability probe (Phase 1 Part A). It never assumes availability: it
/// asks the OS for an executable region, writes a two-instruction stub
/// (`mov x0, #42; ret`) and runs it. Only the executed stub grants "available";
/// the attribution signals gathered alongside only name *how* executable memory
/// became possible (docs/JIT_ENVIRONMENTS.md 5.5):
/// debugger attach > entitlement install > jailbreak > unidentified.
///
/// The probe result is recorded into the Rust core via `stride_jit_capability_report`,
/// which resolves the stable `JitState` and builds the canonical
/// `[EVENT] JIT_CAPABILITY` session-log line — one source of truth for the format.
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
    private static let reasonExecutionTestWrongResult: UInt8 = 6
    private static let reasonDisabledByMode: UInt8 = 7

    static func run(log: (String) -> Void = { NSLog("%@", $0) }) -> Result {
        #if arch(arm64) && !targetEnvironment(simulator)
        let pageSize = Int(getpagesize())
        let failed = UnsafeMutableRawPointer(bitPattern: -1)
        // Logged before anything that could terminate the process, so a crash on a newer iOS
        // is still attributable to the probe in the session log.
        log("[MODE] JIT probe: requesting executable memory")
        let mapping = mmap(nil, pageSize, PROT_READ | PROT_WRITE | PROT_EXEC,
                           MAP_PRIVATE | MAP_ANON | mapJit, -1, 0)
        guard let region = mapping, region != failed else {
            let osErrno = errno
            let result = Result(available: false, method: "", eventLine: "",
                                detail: "The system refused an executable memory mapping (errno \(osErrno)).")
            let line = report(result, reason: reasonNoExecutableMemory, errnoValue: osErrno, log: log)
            return Result(available: false, method: "", eventLine: line,
                          detail: result.detail)
        }
        defer { munmap(region, pageSize) }

        typealias WriteProtect = @convention(c) (Int32) -> Void
        let writeProtect: WriteProtect? = dlsym(UnsafeMutableRawPointer(bitPattern: -2), "pthread_jit_write_protect_np")
            .map { unsafeBitCast($0, to: WriteProtect.self) }

        let stub: [UInt32] = [0xD280_0540, 0xD65F_03C0] // mov x0, #42 ; ret
        writeProtect?(0)
        stub.withUnsafeBytes { bytes in
            if let base = bytes.baseAddress { memcpy(region, base, bytes.count) }
        }
        writeProtect?(1)
        stride_sys_icache_invalidate(region, stub.count * MemoryLayout<UInt32>.size)

        log("[MODE] JIT probe: running stub")
        typealias Stub = @convention(c) () -> Int
        let function = unsafeBitCast(region, to: Stub.self)
        let value = function()
        if value == 42 {
            let result = Result(available: true, method: attributedMethodName(), eventLine: "",
                                detail: "Executable memory is available; the probe stub ran.")
            let line = report(result, reason: 0, errnoValue: 0, log: log)
            return Result(available: true, method: result.method, eventLine: line,
                          detail: result.detail)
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

    /// Force-interpreter mode: never probes; records the honest `disabled_by_mode`
    /// event and returns its canonical session-log line (docs/JIT_ENVIRONMENTS.md 7:
    /// "JIT never probed beyond a disabled-by-mode log line").
    static func reportDisabledByMode(log: (String) -> Void = { NSLog("%@", $0) }) -> String {
        let detail = "Force interpreter mode: JIT probing disabled by mode selection."
        let result = Result(available: false, method: "", eventLine: "", detail: detail)
        return report(result, reason: reasonDisabledByMode, errnoValue: 0, log: log)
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
