import Foundation
import Combine
import SwiftUI

enum APKLibraryImportError: LocalizedError {
    case unsupportedFile, unreadableSource, invalidPackageArchive, missingBaseAPK
    case packageArchiveTooLarge, packageArchiveTooManyComponents, duplicatePackageEntry(String)
    var errorDescription: String? {
        switch self {
        case .unsupportedFile: return "Supported Android packages are APK, XAPK, APKS and APKM."
        case .unreadableSource: return "iOS could not access this file. Save it in Files and try importing it again."
        case .invalidPackageArchive: return "The Android package archive is damaged or contains an invalid APK entry."
        case .missingBaseAPK: return "No base APK was found. A configuration split cannot be imported by itself."
        case .packageArchiveTooLarge: return "The package exceeds Stride's safe extraction limits."
        case .packageArchiveTooManyComponents: return "The package contains too many APK split components."
        case .duplicatePackageEntry(let name): return "The package contains duplicate APK filenames: \(name)."
        }
    }
}

@MainActor
final class APKLibraryStore: ObservableObject {
    @Published private(set) var packages: [ImportedAPK] = []
    @Published private(set) var isLoading = true
    private var removedPaths = Set<String>()
    private let inspector = APKArchiveInspector()
    private let packageImporter = AndroidPackageImporter()
    private let fileManager = FileManager.default

    init() { startReload() }

    func importPackage(from sourceURL: URL) throws {
        StrideDiagnostics.shared.record(.info, stage: "IMPORT", code: "IMPORT_START", "Starting Android package import: \(sourceURL.lastPathComponent)")
        let prepared = try preparePackage(from: sourceURL)
        do {
            let report = try inspector.inspect(prepared.baseAPKURL, including: prepared.splitAPKURLs)
            let item = ImportedAPK(fileURL: prepared.baseAPKURL, packageDirectoryURL: prepared.packageDirectoryURL,
                packageFormat: prepared.format, splitAPKURLs: prepared.splitAPKURLs, components: prepared.components, inspection: report,
                iconDataOverride: packageIconData(in: prepared.packageDirectoryURL))
            APKLibraryScanner.writeCache(report, base: prepared.baseAPKURL, splits: prepared.splitAPKURLs,
                                         in: prepared.packageDirectoryURL)
            removedPaths.remove(prepared.packageDirectoryURL.path)
            packages.removeAll { $0.packageDirectoryURL == prepared.packageDirectoryURL }
            packages.insert(item, at: 0)
            StrideDiagnostics.shared.record(.info, stage: "IMPORT", code: "IMPORT_COMPLETE",
                "Imported \(sourceURL.lastPathComponent) as \(prepared.format.rawValue.uppercased()); DEX=\(report.dexFileCount), splits=\(prepared.splitAPKURLs.count), classes=\(report.dexClassCount)")
        } catch {
            try? fileManager.removeItem(at: prepared.packageDirectoryURL)
            StrideDiagnostics.shared.record(.error, stage: "IMPORT", code: "IMPORT_FAILED", error.localizedDescription,
                recovery: "The incomplete package was removed; existing library entries remain available")
            throw error
        }
    }

    func importPackageAsync(from sourceURL: URL) async throws {
        StrideDiagnostics.shared.record(.info, stage: "IMPORT", code: "IMPORT_START", "Starting Android package import: \(sourceURL.lastPathComponent)")
        let prepared = try await preparePackageAsync(from: sourceURL)
        do {
            let archiveInspector = inspector
            let report = try await Task.detached(priority: .userInitiated) {
                try archiveInspector.inspect(prepared.baseAPKURL, including: prepared.splitAPKURLs)
            }.value
            let item = ImportedAPK(fileURL: prepared.baseAPKURL, packageDirectoryURL: prepared.packageDirectoryURL,
                packageFormat: prepared.format, splitAPKURLs: prepared.splitAPKURLs, components: prepared.components, inspection: report,
                iconDataOverride: packageIconData(in: prepared.packageDirectoryURL))
            APKLibraryScanner.writeCache(report, base: prepared.baseAPKURL, splits: prepared.splitAPKURLs,
                                         in: prepared.packageDirectoryURL)
            removedPaths.remove(prepared.packageDirectoryURL.path)
            packages.removeAll { $0.packageDirectoryURL == prepared.packageDirectoryURL }
            packages.insert(item, at: 0)
            StrideDiagnostics.shared.record(.info, stage: "IMPORT", code: "IMPORT_COMPLETE",
                "Imported \(sourceURL.lastPathComponent) as \(prepared.format.rawValue.uppercased()); DEX=\(report.dexFileCount), splits=\(prepared.splitAPKURLs.count), classes=\(report.dexClassCount)")
        } catch {
            try? fileManager.removeItem(at: prepared.packageDirectoryURL)
            StrideDiagnostics.shared.record(.error, stage: "IMPORT", code: "IMPORT_FAILED", error.localizedDescription,
                recovery: "The incomplete package was removed; existing library entries remain available")
            throw error
        }
    }

    func deletePackage(_ package: ImportedAPK) throws {
        try fileManager.removeItem(at: package.packageDirectoryURL)
        removedPaths.insert(package.packageDirectoryURL.path)
        packages.removeAll { $0.id == package.id || $0.packageDirectoryURL == package.packageDirectoryURL }
        StrideDiagnostics.shared.record(.info, stage: "LIBRARY", code: "PACKAGE_DELETED",
            "Removed \(package.displayName) and its package components")
    }

    private func preparePackage(from sourceURL: URL) throws -> PreparedAndroidPackage {
        try packageImporter.prepare(sourceURL, in: libraryFolder())
    }

    /// ZIP extraction and component validation run away from the main actor.
    private func preparePackageAsync(from sourceURL: URL) async throws -> PreparedAndroidPackage {
        let importer = packageImporter
        let folder = try libraryFolder()
        return try await Task.detached(priority: .userInitiated) {
            try importer.prepare(sourceURL, in: folder)
        }.value
    }

    /// Restores the library without blocking app start. Each package is inspected once; the result
    /// is cached next to the package so later launches only read a small file instead of
    /// re-extracting and re-parsing every DEX of every installed game.
    private func startReload() {
        Task { [weak self] in
            let scanner = APKLibraryScanner()
            guard let folder = try? self?.libraryFolder() else { self?.isLoading = false; return }
            let children = await Task.detached(priority: .userInitiated) { scanner.candidates(in: folder) }.value
            for child in children {
                let item = await Task.detached(priority: .userInitiated) { scanner.load(child) }.value
                if let item { self?.merge(item) }
            }
            self?.isLoading = false
        }
    }

    private func merge(_ item: ImportedAPK) {
        guard !removedPaths.contains(item.packageDirectoryURL.path),
              !packages.contains(where: { $0.packageDirectoryURL == item.packageDirectoryURL }) else { return }
        let index = packages.firstIndex {
            $0.displayName.localizedCaseInsensitiveCompare(item.displayName) == .orderedDescending
        } ?? packages.count
        packages.insert(item, at: index)
    }

    private func packageIconData(in directory: URL) -> Data? {
        try? Data(contentsOf: directory.appendingPathComponent("launcher-icon.bin"))
    }

    private func libraryFolder() throws -> URL {
        let documents = fileManager.urls(for: .documentDirectory, in: .userDomainMask)[0]
        let folder = documents.appendingPathComponent("APKs", isDirectory: true)
        try fileManager.createDirectory(at: folder, withIntermediateDirectories: true)
        return folder
    }
}


/// Background-safe loader for library entries. Holds no UI state.
struct APKLibraryScanner: Sendable {
    private static let cacheName = "inspection-cache.plist"
    /// Bump when `APKInspection` fields or inspection rules change so stale caches are rebuilt.
    private static let cacheVersion = "v1"

    private struct CacheFile: Codable {
        let signature: String
        let inspection: APKInspection
    }

    func candidates(in folder: URL) -> [URL] {
        (try? FileManager.default.contentsOfDirectory(at: folder, includingPropertiesForKeys: [.isDirectoryKey])) ?? []
    }

    func load(_ child: URL) -> ImportedAPK? {
        let fileManager = FileManager.default
        let isDirectory = (try? child.resourceValues(forKeys: [.isDirectoryKey]).isDirectory) ?? false
        let base = isDirectory ? child.appendingPathComponent("base.apk") : child
        guard base.pathExtension.lowercased() == "apk", fileManager.fileExists(atPath: base.path) else { return nil }
        let components = child.appendingPathComponent("components", isDirectory: true)
        var splits: [URL] = []
        if let enumerator = fileManager.enumerator(at: components, includingPropertiesForKeys: [.isRegularFileKey],
                                                   options: [.skipsHiddenFiles]) {
            for case let url as URL in enumerator where url.pathExtension.lowercased() == "apk" {
                if (try? url.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) ?? false { splits.append(url) }
            }
        }
        splits.sort { $0.path.localizedStandardCompare($1.path) == .orderedAscending }

        let report: APKInspection
        if isDirectory, let cached = Self.readCache(base: base, splits: splits, in: child) {
            report = cached
        } else {
            guard let fresh = try? APKArchiveInspector().inspect(base, including: splits) else { return nil }
            report = fresh
            if isDirectory { Self.writeCache(fresh, base: base, splits: splits, in: child) }
        }

        let storedComponents = (try? Data(contentsOf: child.appendingPathComponent("components.json")))
            .flatMap { try? JSONDecoder().decode([AndroidPackageComponent].self, from: $0) } ?? []
        let format: AndroidPackageFormat = {
            guard isDirectory,
                  let source = (try? fileManager.contentsOfDirectory(at: child, includingPropertiesForKeys: nil))?
                    .first(where: { $0.lastPathComponent.hasPrefix("source.") }),
                  let value = AndroidPackageFormat(rawValue: source.pathExtension.lowercased()) else { return .apk }
            return value
        }()
        let icon = try? Data(contentsOf: child.appendingPathComponent("launcher-icon.bin"))
        return ImportedAPK(fileURL: base, packageDirectoryURL: isDirectory ? child : base,
                           packageFormat: format, splitAPKURLs: splits, components: storedComponents,
                           inspection: report, iconDataOverride: icon)
    }

    /// Size + modification time of every component. A replaced or edited APK changes it.
    private static func signature(base: URL, splits: [URL]) -> String {
        ([base] + splits).map { url -> String in
            let values = try? url.resourceValues(forKeys: [.fileSizeKey, .contentModificationDateKey])
            let size = values?.fileSize ?? -1
            let time = Int((values?.contentModificationDate ?? .distantPast).timeIntervalSince1970)
            return "\(url.lastPathComponent):\(size):\(time)"
        }.joined(separator: "|") + "#" + cacheVersion
    }

    static func readCache(base: URL, splits: [URL], in directory: URL) -> APKInspection? {
        guard let data = try? Data(contentsOf: directory.appendingPathComponent(cacheName)),
              let file = try? PropertyListDecoder().decode(CacheFile.self, from: data),
              file.signature == signature(base: base, splits: splits) else { return nil }
        return file.inspection
    }

    static func writeCache(_ inspection: APKInspection, base: URL, splits: [URL], in directory: URL) {
        let file = CacheFile(signature: signature(base: base, splits: splits), inspection: inspection)
        let encoder = PropertyListEncoder()
        encoder.outputFormat = .binary
        if let data = try? encoder.encode(file) {
            try? data.write(to: directory.appendingPathComponent(cacheName), options: .atomic)
        }
    }
}
