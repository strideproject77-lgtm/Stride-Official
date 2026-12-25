import Foundation

enum StrideExecutionMode: String, CaseIterable, Identifiable {
    case auto
    case jitless
    case jit

    var id: String { rawValue }
    var ffiValue: UInt8 {
        switch self {
        case .jitless: return 0
        case .jit: return 1
        case .auto: return 2
        }
    }
    var title: String {
        switch self {
        case .auto: return "Auto"
        case .jit: return "JIT"
        case .jitless: return "Fully JIT-less"
        }
    }
    var shortTitle: String {
        switch self {
        case .auto: return "Auto"
        case .jit: return "JIT"
        case .jitless: return "JIT-less"
        }
    }
    var detail: String {
        switch self {
        case .auto:
            return "Probes the device every launch: JIT when executable memory genuinely works and the translator ships, otherwise the interpreter — never blocks."
        case .jit:
            return "Uses the authorized native execution backend when the device probe and translator are available."
        case .jitless:
            return "Uses Stride's managed interpreter path without requiring executable memory."
        }
    }

    static func fromStored(_ raw: String) -> StrideExecutionMode? {
        switch raw {
        case "auto", "automatic": return .auto
        case "jitless", "jitLess", "fullyJitLess", "jitlessP12", "jitless+p12": return .jitless
        case "jit", "fullyJit", "externalJIT": return .jit
        default: return nil
        }
    }
}

enum StrideExecutionPreferences {
    static let defaultModeKey = "stride.execution.defaultMode"
    static var defaultMode: StrideExecutionMode {
        StrideExecutionMode.fromStored(UserDefaults.standard.string(forKey: defaultModeKey) ?? "") ?? .jitless
    }
    static func overrideKey(for url: URL) -> String {
        "stride.execution.override.\(url.standardizedFileURL.path)"
    }
    static func override(for url: URL) -> StrideExecutionMode? {
        guard let raw = UserDefaults.standard.string(forKey: overrideKey(for: url)) else { return nil }
        return StrideExecutionMode.fromStored(raw)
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
