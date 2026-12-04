import Foundation

/// Watches real guest FPS samples and decides, once per session, whether to suggest JIT mode.
/// It only reports measured values; nothing is estimated.
struct SlowRunMonitor {
    struct Alert: Equatable {
        let averageFPS: Float
        let averageFrameMilliseconds: Double
        let windowSeconds: TimeInterval
    }

    static let windowSeconds: TimeInterval = 5
    /// 100 ms per frame.
    static let slowFPSThreshold: Float = 10
    private static let minimumSamples = 3

    private var samples: [(time: TimeInterval, fps: Float)] = []
    private(set) var hasPrompted = false
    private var started = false

    mutating func reset() {
        samples.removeAll()
        hasPrompted = false
        started = false
    }

    /// Records one measured FPS sample. Returns an alert the first time the average over a
    /// full window falls below the threshold; never more than once per session.
    mutating func record(fps: Float, at time: TimeInterval) -> Alert? {
        guard !hasPrompted else { return nil }
        // Loading shows up as 0 FPS; sampling starts at the first real frame so start-up time
        // is never mistaken for slow execution.
        if !started {
            guard fps > 0 else { return nil }
            started = true
        }
        samples.append((time, fps))
        samples.removeAll { time - $0.time > Self.windowSeconds }
        guard samples.count >= Self.minimumSamples,
              let first = samples.first,
              time - first.time >= Self.windowSeconds - 0.5 else { return nil }
        let average = samples.reduce(Float(0)) { $0 + $1.fps } / Float(samples.count)
        guard average < Self.slowFPSThreshold else { return nil }
        hasPrompted = true
        let frameMilliseconds = average > 0 ? Double(1000 / average) : .infinity
        return Alert(averageFPS: average, averageFrameMilliseconds: frameMilliseconds,
                     windowSeconds: Self.windowSeconds)
    }
}
