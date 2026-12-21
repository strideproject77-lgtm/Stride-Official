import CoreMotion
import Foundation
import StrideDexFFI

/// Feeds the device accelerometer to the guest as an Android `TYPE_ACCELEROMETER` sensor.
/// CoreMotion reports acceleration in g with the opposite sign of Android's convention
/// (face-up at rest is z = -1 g), so samples are negated and scaled to m/s^2.
final class GuestSensorFeed {
    static let shared = GuestSensorFeed()

    private let motion = CMMotionManager()
    private let queue: OperationQueue = {
        let queue = OperationQueue()
        queue.name = "com.strideproject.stride.guest-sensors"
        queue.maxConcurrentOperationCount = 1
        return queue
    }()

    func start() {
        guard motion.isAccelerometerAvailable else {
            stride_runtime_set_sensor_support(0)
            return
        }
        stride_runtime_set_sensor_support(1)
        guard !motion.isAccelerometerActive else { return }
        motion.accelerometerUpdateInterval = 1.0 / 60.0
        motion.startAccelerometerUpdates(to: queue) { data, _ in
            guard let data else { return }
            let gravity = 9.80665
            stride_runtime_set_accelerometer(
                Float(-data.acceleration.x * gravity),
                Float(-data.acceleration.y * gravity),
                Float(-data.acceleration.z * gravity),
                Int64(data.timestamp * 1_000_000_000)
            )
        }
    }

    func stop() {
        if motion.isAccelerometerActive { motion.stopAccelerometerUpdates() }
    }
}
