import Foundation

enum StrideExecutionMode: String, CaseIterable, Identifiable {
    case jitless
    case jitlessP12
    case jit
    case externalJIT

    var id: String { rawValue }
    var ffiValue: UInt8 {
        switch self {
        case .jit, .externalJIT: return 1
        case .jitless, .jitlessP12: return 0
        }
    }
    var title: String {
        switch self {
        case .jitless: return "Fully JIT-less"
        case .jitlessP12: return "JIT-less P12"
        case .jit: return "JIT"
        case .externalJIT: return "External JIT"
        }
    }
    var shortTitle: String {
        switch self {
        case .jitless: return "JIT-less"
        case .jitlessP12: return "JIT-less P12"
        case .jit: return "JIT"
        case .externalJIT: return "External JIT"
        }
    }
    var detail: String {
        switch self {
        case .jitless:
            return "Uses Stride's managed interpreter path without requiring executable memory."
        case .jitlessP12:
            return "Uses the managed interpreter path with the P12/PFX identity option."
        case .jit:
            return "Uses the authorized native execution backend when the device probe and translator are available."
        case .externalJIT:
            return "Uses an external JIT provider only when explicitly enabled and supported."
        }
    }

    static func fromStored(_ raw: String) -> StrideExecutionMode? {
        switch raw {
        case "jitless", "jitLess", "fullyJitLess": return .jitless
        case "jitlessP12", "jitless+p12": return .jitlessP12
        case "jit", "fullyJit": return .jit
        case "externalJIT": return .externalJIT
        default: return nil
        }
    }
}

enum StrideExecutionPreferences {
    static let defaultModeKey = "stride.execution.defaultMode"
    static var defaultMode: StrideExecutionMode {
        fromStored(UserDefaults.standard.string(forKey: defaultModeKey) ?? "") ?? .jitless
    }
    static func overrideKey(for url: URL) -> String {
        "stride.execution.override.\(url.standardizedFileURL.path)"
    }
    static func override(for url: URL) -> StrideExecutionMode? {
        guard let raw = UserDefaults.standard.string(forKey: overrideKey(for: url)) else { return nil }
        return fromStored(raw)
    }
    static func mode(for url: URL) -> StrideExecutionMode { override(for: url) ?? defaultMode }
    static func setOverride(_ mode: StrideExecutionMode, for url: URL) {
        UserDefaults.standard.set(mode.rawValue, forKey: overrideKey(for: url))
    }
    static func clearOverride(for url: URL) {
        UserDefaults.standard.removeObject(forKey: overrideKey(for: url))
    }
    static func heavyWarningKey(for url: URL) -> String {
        "stride.execution.heavyWarning.\(url.standardizedFileURL.path)"
    }
    static func heavyWarningAcknowledged(for url: URL) -> Bool {
        UserDefaults.standard.bool(forKey: heavyWarningKey(for: url))
    }
    static func acknowledgeHeavyWarning(for url: URL) {
        UserDefaults.standard.set(true, forKey: heavyWarningKey(for: url))
    }
}
