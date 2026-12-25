import XCTest
@testable import Stride

/// Pure crash-sentinel gate logic for the JIT capability probe (Phase 1B
/// Milestone 1). These tests cover the decision function only: the real ladder
/// touches executable memory and needs a physical arm64 iOS device, where it
/// is verified through the canonical `[EVENT] JIT_CAPABILITY` session log
/// (docs/JIT_ENVIRONMENTS.md 8). Run in Xcode on macOS; the Linux sandbox has
/// no Swift toolchain and CI compiles the app without executing unit tests.
final class JitAvailabilityProbeTests: XCTestCase {

    /// A previous crash blocks every automatic probe: the next launch must
    /// report `execution_test_failed` and must not retry on its own.
    func testSentinelBlocksAutomaticProbesAfterACrash() {
        XCTAssertEqual(JitAvailabilityProbe.gate(sentinelActive: true, manualRetry: false),
                       .blockedPreviousCrash)
    }

    /// A manual retry from Settings is the only documented way past the
    /// sentinel: it may probe again immediately.
    func testManualRetryIsTheOnlyWayPastTheSentinel() {
        XCTAssertEqual(JitAvailabilityProbe.gate(sentinelActive: true, manualRetry: true),
                       .proceed)
    }

    /// With no witness of a crash, automatic probes proceed normally.
    func testCleanHistoryNeverBlocks() {
        XCTAssertEqual(JitAvailabilityProbe.gate(sentinelActive: false, manualRetry: false), .proceed)
        XCTAssertEqual(JitAvailabilityProbe.gate(sentinelActive: false, manualRetry: true), .proceed)
    }
}
