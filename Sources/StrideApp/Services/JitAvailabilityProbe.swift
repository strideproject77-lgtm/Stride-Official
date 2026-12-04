import Foundation
import Darwin

@_silgen_name("sys_icache_invalidate")
private func stride_sys_icache_invalidate(_ start: UnsafeMutableRawPointer, _ length: Int)

/// Real JIT capability probe. It never assumes availability: it asks the OS for an
/// executable region, writes a two-instruction stub (`mov x0, #42; ret`) and runs it.
/// On a stock iOS install without a JIT enabler `mmap` refuses the executable mapping,
/// so the probe reports "not available" without ever executing generated code.
///
/// `pthread_jit_write_protect_np` is marked unavailable in the iOS SDK, so it is looked up
/// with `dlsym` and only used when the system really exports it. `MAP_JIT` is declared here
/// because it is not guaranteed to be visible to Swift on iOS.
enum JitAvailabilityProbe {
    struct Result {
        let available: Bool
        let detail: String
    }

    private static let mapJit: Int32 = 0x0800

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
            return Result(available: false,
                          detail: "The system refused an executable memory mapping (errno \(errno)).")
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
        return value == 42
            ? Result(available: true, detail: "Executable memory is available; the probe stub ran.")
            : Result(available: false, detail: "Executable memory mapped, but the probe stub returned \(value).")
        #else
        return Result(available: false, detail: "JIT probing requires a physical arm64 iOS device.")
        #endif
    }
}
