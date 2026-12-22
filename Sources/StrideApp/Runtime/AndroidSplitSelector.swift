import Foundation
import UIKit

enum AndroidSplitKind: String, Equatable {
    case base, abi, density, language, feature, universal, unknown
}

struct AndroidSplitDeviceProfile: Equatable {
    let supportedABIs: [String]
    let densityDPI: Int
    let languageTags: [String]
    let sdkVersion: Int

    static func current(locale: Locale = .current, scale: CGFloat = UIScreen.main.scale) -> Self {
        let language = locale.languageCode?.lowercased() ?? "en"
        let region = locale.regionCode?.lowercased()
        let density = scale >= 3 ? 480 : (scale >= 2 ? 320 : 160)
        let tags = region.map { ["\(language)-\($0)", language] } ?? [language]
        return Self(supportedABIs: ["arm64-v8a"], densityDPI: density, languageTags: tags, sdkVersion: 34)
    }
}

struct AndroidSplitDecision: Equatable {
    let component: AndroidPackageComponent
    let kind: AndroidSplitKind
    let selected: Bool
    let reason: String
}

struct AndroidSplitSelection: Equatable {
    let selected: [AndroidPackageComponent]
    let decisions: [AndroidSplitDecision]
    var excluded: [AndroidSplitDecision] { decisions.filter { !$0.selected } }
    var selectedArchivePaths: Set<String> { Set(selected.map(\.archivePath)) }
    var logLines: [String] {
        decisions.map { "[SPLIT] \($0.selected ? "SELECT" : "SKIP") \($0.component.localPath) [\($0.kind.rawValue)] \($0.reason)" }
    }
}

enum AndroidSplitSelectionError: LocalizedError, Equatable {
    case missingBase
    case unsupportedABI([String], [String])
    case duplicatePath(String)
    case duplicateID(String)
    case unsafePath(String)
    case missingDependency(String, String)
    case dependencyCycle(String)

    var errorDescription: String? {
        switch self {
        case .missingBase: return "Package must contain exactly one base APK."
        case .unsupportedABI(let available, let supported):
            let packageABIs = available.joined(separator: ", ")
            let deviceABIs = supported.joined(separator: ", ")
            return "No compatible ABI split is available. Package ABIs: \(packageABIs); device ABIs: \(deviceABIs)."
        case .duplicatePath(let path): return "Duplicate component path: \(path)"
        case .duplicateID(let id): return "Duplicate split identifier: \(id)"
        case .unsafePath(let path): return "Unsafe component path: \(path)"
        case .missingDependency(let split, let dependency): return "Split \(split) requires missing split \(dependency)."
        case .dependencyCycle(let chain): return "Split dependency cycle: \(chain)"
        }
    }
}

/// Selects compatible APK splits using importer metadata. No app/package-name
/// special cases are used; unclassified components remain included conservatively.
struct AndroidSplitSelector {
    private let densities: [(String, Int)] = [
        ("ldpi",120),("mdpi",160),("tvdpi",213),("hdpi",240),
        ("xhdpi",320),("xxhdpi",480),("xxxhdpi",640)
    ]

    func select(components: [AndroidPackageComponent], profile: AndroidSplitDeviceProfile) throws -> AndroidSplitSelection {
        guard components.filter(\.isBase).count == 1, let base = components.first(where: \.isBase) else {
            throw AndroidSplitSelectionError.missingBase
        }
        var paths = Set<String>()
        var ids: [String: AndroidPackageComponent] = [:]
        for component in components {
            let path = component.localPath
            let parts = path.split(separator: "/", omittingEmptySubsequences: false)
            guard !path.isEmpty, !path.hasPrefix("/"), !path.contains("\\"),
                  !parts.isEmpty, parts.allSatisfy({ !$0.isEmpty && $0 != "." && $0 != ".." }) else {
                throw AndroidSplitSelectionError.unsafePath(path)
            }
            guard paths.insert(path.lowercased()).inserted else { throw AndroidSplitSelectionError.duplicatePath(path) }
            if let id = component.splitID, !id.isEmpty {
                guard ids[id] == nil else { throw AndroidSplitSelectionError.duplicateID(id) }
                ids[id] = component
            }
        }

        let kinds = Dictionary(uniqueKeysWithValues: components.map { ($0.localPath, classify($0)) })
        var chosen: Set<String> = [base.localPath]
        var reasons = [base.localPath: "base APK is mandatory"]
        let others = components.filter { !$0.isBase }

        let abiSplits = others.filter { kinds[$0.localPath] == .abi }
        if !abiSplits.isEmpty {
            let winner = profile.supportedABIs.lazy.compactMap { abi in
                abiSplits.filter { normalizedABI($0.abi ?? inferredABI($0)) == normalizedABI(abi) }
                    .sorted { $0.localPath < $1.localPath }.first
            }.first
            guard let winner else {
                let available = Array(Set(abiSplits.compactMap { normalizedABI($0.abi ?? inferredABI($0)) })).sorted()
                throw AndroidSplitSelectionError.unsupportedABI(available, profile.supportedABIs.map { normalizedABI($0) ?? $0 })
            }
            chosen.insert(winner.localPath)
            reasons[winner.localPath] = "matches preferred device ABI \(winner.abi ?? inferredABI(winner) ?? "unknown")"
            for split in abiSplits where split.localPath != winner.localPath {
                reasons[split.localPath] = "ABI split is not selected for this device"
            }
        }

        let densitySplits = others.filter { kinds[$0.localPath] == .density }
        if let winner = densitySplits.min(by: {
            let left = densityDistance($0, target: profile.densityDPI)
            let right = densityDistance($1, target: profile.densityDPI)
            return left == right ? $0.localPath < $1.localPath : left < right
        }) {
            chosen.insert(winner.localPath)
            reasons[winner.localPath] = "closest available density to \(profile.densityDPI) dpi"
            for split in densitySplits where split.localPath != winner.localPath {
                reasons[split.localPath] = "another density split is a closer match"
            }
        }

        let languageSplits = others.filter { kinds[$0.localPath] == .language }
        let ranked = languageSplits.compactMap { split -> (AndroidPackageComponent, Int)? in
            guard let language = normalizedLanguage(split.language ?? inferredLanguage(split)),
                  let rank = languageRank(language, preferences: profile.languageTags) else { return nil }
            return (split, rank)
        }.sorted { $0.1 == $1.1 ? $0.0.localPath < $1.0.localPath : $0.1 < $1.1 }
        if let winner = ranked.first {
            chosen.insert(winner.0.localPath)
            reasons[winner.0.localPath] = "matches device locale preference (rank \(winner.1))"
        }
        for split in languageSplits where split.localPath != ranked.first?.0.localPath {
            reasons[split.localPath] = "language split does not match preferred locale"
        }

        for split in others {
            switch kinds[split.localPath] ?? .unknown {
            case .feature, .universal, .unknown:
                chosen.insert(split.localPath)
                reasons[split.localPath] = "retained conservatively; index lacks delivery constraints"
            default: break
            }
        }

        try resolveDependencies(components, ids: ids, chosen: &chosen, reasons: &reasons)
        let decisions = components.map { split in
            let include = chosen.contains(split.localPath)
            return AndroidSplitDecision(
                component: split,
                kind: kinds[split.localPath] ?? .unknown,
                selected: include,
                reason: reasons[split.localPath] ?? (include ? "required dependency" : "configuration not selected")
            )
        }
        return AndroidSplitSelection(selected: components.filter { chosen.contains($0.localPath) }, decisions: decisions)
    }

    func classify(_ split: AndroidPackageComponent) -> AndroidSplitKind {
        if split.isBase { return .base }
        if split.abi != nil { return .abi }
        if split.density != nil { return .density }
        if split.language != nil { return .language }
        let value = "\(split.splitID ?? "") \(split.archivePath) \(split.componentType ?? "")".lowercased()
            .replacingOccurrences(of: "_", with: "-")
        if ["arm64-v8a","armeabi-v7a","x86-64","x86"].contains(where: { value.contains($0) }) { return .abi }
        if value.contains("nodpi") { return .universal }
        if densities.contains(where: { value.contains($0.0) }) { return .density }
        if value.contains("config.") || value.contains("locale") || value.contains("language") { return .language }
        if (split.componentType ?? "").lowercased().contains("feature") { return .feature }
        if (split.componentType ?? "").lowercased().contains("universal") { return .universal }
        return .unknown
    }

    private func resolveDependencies(
        _ components: [AndroidPackageComponent],
        ids: [String: AndroidPackageComponent],
        chosen: inout Set<String>,
        reasons: inout [String: String]
    ) throws {
        let paths = Dictionary(uniqueKeysWithValues: components.map { ($0.localPath, $0) })
        var visiting = Set<String>(), visited = Set<String>(), chain: [String] = []
        func visit(_ item: AndroidPackageComponent) throws {
            if visited.contains(item.localPath) { return }
            if visiting.contains(item.localPath) {
                throw AndroidSplitSelectionError.dependencyCycle((chain + [item.localPath]).joined(separator: " -> "))
            }
            visiting.insert(item.localPath); chain.append(item.localPath)
            for dependency in item.dependencies {
                guard let required = ids[dependency] ?? paths[dependency] else {
                    throw AndroidSplitSelectionError.missingDependency(item.splitID ?? item.localPath, dependency)
                }
                chosen.insert(required.localPath)
                reasons[required.localPath] = "required dependency of \(item.splitID ?? item.localPath)"
                try visit(required)
            }
            _ = chain.popLast(); visiting.remove(item.localPath); visited.insert(item.localPath)
        }
        for path in Array(chosen) {
            if let item = paths[path] { try visit(item) }
        }
    }

    private func normalizedABI(_ value: String?) -> String? {
        guard let value else { return nil }
        switch value.lowercased().replacingOccurrences(of: "-", with: "_") {
        case "arm64_v8a": return "arm64-v8a"
        case "armeabi_v7a": return "armeabi-v7a"
        case "x86_64": return "x86_64"
        default: return value.lowercased()
        }
    }
    private func inferredABI(_ split: AndroidPackageComponent) -> String? {
        let value = "\(split.splitID ?? "") \(split.archivePath)".lowercased()
        return ["arm64-v8a","armeabi-v7a","x86_64","x86"].first(where: value.contains)
    }
    private func inferredLanguage(_ split: AndroidPackageComponent) -> String? {
        guard let id = split.splitID?.lowercased(), id.hasPrefix("config.") else { return nil }
        return String(id.dropFirst(7)).replacingOccurrences(of: "_", with: "-")
    }
    private func normalizedLanguage(_ value: String?) -> String? {
        value?.lowercased().replacingOccurrences(of: "_", with: "-").replacingOccurrences(of: "-r", with: "-")
    }
    private func languageRank(_ value: String, preferences: [String]) -> Int? {
        for (index, raw) in preferences.enumerated() {
            let preferred = raw.lowercased().replacingOccurrences(of: "_", with: "-")
            if value == preferred { return index * 2 }
            if value.split(separator: "-").first == preferred.split(separator: "-").first { return index * 2 + 1 }
        }
        return nil
    }
    private func densityDistance(_ split: AndroidPackageComponent, target: Int) -> Int {
        let raw = (split.density ?? inferredDensity(split)).lowercased()
        return abs((Int(raw) ?? densities.first(where: { $0.0 == raw })?.1 ?? target) - target)
    }
    private func inferredDensity(_ split: AndroidPackageComponent) -> String {
        let value = "\(split.splitID ?? "") \(split.archivePath)".lowercased()
        return densities.first(where: { value.contains($0.0) })?.0 ?? ""
    }
}
