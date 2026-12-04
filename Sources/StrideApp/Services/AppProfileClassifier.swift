import Foundation
import ZIPFoundation
import StrideDexFFI

enum AppNativeWeight: Int {
    case light = 0
    case medium = 1
    case heavy = 2

    var title: String {
        switch self {
        case .light: return "Light native payload"
        case .medium: return "Moderate native payload"
        case .heavy: return "Heavy native payload"
        }
    }
}

struct AppNativeProfile {
    let weight: AppNativeWeight
    let needsNative: Bool
    let hasArm64: Bool
    let arm64NativeBytes: UInt64
    let summary: String
}

enum AppProfileClassifier {
    static func classify(packageURLs: [URL]) -> AppNativeProfile {
        var rows: [String] = []
        for url in packageURLs {
            guard let archive = Archive(url: url, accessMode: .read) else { continue }
            for entry in archive where entry.path.lowercased().hasSuffix(".so") {
                rows.append("\(entry.path)\t\(entry.uncompressedSize)")
            }
        }

        let listing = Array(rows.joined(separator: "\n").utf8)
        var nativeProfile = StrideAppProfile()
        let status = listing.withUnsafeBufferPointer { buffer -> Int32 in
            stride_app_profile_classify(buffer.baseAddress, buffer.count, &nativeProfile)
        }
        guard status == 0 else {
            return AppNativeProfile(weight: .light, needsNative: false, hasArm64: false,
                                    arm64NativeBytes: 0,
                                    summary: "Native payload scan was unavailable; classification is unknown.")
        }

        let weight = AppNativeWeight(rawValue: Int(nativeProfile.native_weight)) ?? .light
        let bytes = nativeProfile.arm64_native_bytes
        let sizeMB = Double(bytes) / 1_048_576
        let summary = "\(weight.title). ARM64 native payload: \(sizeMB.formatted(.number.precision(.fractionLength(1)))) MB."
        return AppNativeProfile(weight: weight,
                                needsNative: nativeProfile.needs_native != 0,
                                hasArm64: nativeProfile.has_arm64 != 0,
                                arm64NativeBytes: bytes,
                                summary: summary)
    }
}
