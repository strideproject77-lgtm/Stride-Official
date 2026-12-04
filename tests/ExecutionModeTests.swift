import XCTest
@testable import Stride

final class ExecutionModeTests: XCTestCase {
    func testRetiredStoredValuesMigrateToTheTwoModes() {
        for raw in ["jitless", "jitLess", "fullyJitLess", "jitlessP12"] {
            XCTAssertEqual(StrideExecutionMode.fromStored(raw), .jitless, raw)
        }
        for raw in ["jit", "fullyJit", "externalJIT"] {
            XCTAssertEqual(StrideExecutionMode.fromStored(raw), .jit, raw)
        }
        XCTAssertNil(StrideExecutionMode.fromStored(""))
        XCTAssertNil(StrideExecutionMode.fromStored(nil))
        XCTAssertEqual(StrideExecutionMode.jitless.ffiValue, 0)
        XCTAssertEqual(StrideExecutionMode.jit.ffiValue, 1)
    }

    func testMigrationRewritesGlobalAndPerAppValuesAndDropsUnknownOnes() {
        let suite = "stride.tests.mode.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suite)!
        defer { defaults.removePersistentDomain(forName: suite) }
        defaults.set("jitlessP12", forKey: StrideExecutionPreferences.defaultModeKey)
        defaults.set("externalJIT", forKey: "stride.execution.override./apps/a.apk")
        defaults.set("bogus", forKey: "stride.execution.override./apps/b.apk")
        StrideExecutionPreferences.migrateRetiredValues(defaults: defaults)
        XCTAssertEqual(defaults.string(forKey: StrideExecutionPreferences.defaultModeKey), "jitless")
        XCTAssertEqual(defaults.string(forKey: "stride.execution.override./apps/a.apk"), "jit")
        XCTAssertNil(defaults.string(forKey: "stride.execution.override./apps/b.apk"))
    }

    func testClassifierThroughTheRuntimeFFI() {
        XCTAssertEqual(AppProfileClassifier.classify(listing: "").weight, .light)
        let medium = AppProfileClassifier.classify(listing: "lib/arm64-v8a/libhelper.so\t1000\n")
        XCTAssertEqual(medium.weight, .medium)
        XCTAssertTrue(medium.hasArm64)
        let heavy = AppProfileClassifier.classify(listing: "lib/arm64-v8a/libunity.so\t5\nlib/arm64-v8a/libil2cpp.so\t5\n")
        XCTAssertEqual(heavy.weight, .heavy)
        XCTAssertEqual(heavy.engines, ["unity", "il2cpp"])
    }

    func testSlowRunMonitorNeedsAFullWindowAndPromptsOnlyOnce() {
        var monitor = SlowRunMonitor()
        XCTAssertNil(monitor.record(fps: 4, at: 0))
        XCTAssertNil(monitor.record(fps: 4, at: 1))
        XCTAssertNil(monitor.record(fps: 4, at: 2), "window not yet covered")
        let alert = monitor.record(fps: 4, at: 5)
        XCTAssertEqual(alert?.averageFPS, 4)
        XCTAssertEqual(alert?.averageFrameMilliseconds ?? 0, 250, accuracy: 0.001)
        XCTAssertNil(monitor.record(fps: 4, at: 6), "never nags twice in one session")
        monitor.reset()
        XCTAssertNil(monitor.record(fps: 4, at: 100))
    }

    func testSlowRunMonitorStaysQuietWhenFramesAreHealthy() {
        var monitor = SlowRunMonitor()
        for second in 0...10 {
            XCTAssertNil(monitor.record(fps: 30, at: TimeInterval(second)))
        }
        XCTAssertFalse(monitor.hasPrompted)
    }

    func testSlowRunMonitorIgnoresLoadingFramesAtZeroFPS() {
        var monitor = SlowRunMonitor()
        for second in 0..<8 { XCTAssertNil(monitor.record(fps: 0, at: TimeInterval(second))) }
        XCTAssertNil(monitor.record(fps: 4, at: 8))
        XCTAssertNil(monitor.record(fps: 4, at: 10))
        XCTAssertNil(monitor.record(fps: 4, at: 12))
        XCTAssertNotNil(monitor.record(fps: 4, at: 13))
    }
}
