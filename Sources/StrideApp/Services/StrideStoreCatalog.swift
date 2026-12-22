import Foundation
import Combine
import CryptoKit
import ZIPFoundation

struct StrideStoreApp: Identifiable, Hashable {
    let packageName, name, summary, description, license: String
    let categories: [String]
    let icon, webSite, sourceCode, currentVersion, apkName, apkHash, apkHashType: String?
    let apkSize: Int?
    var id: String { packageName }
    var downloadURL: URL? {
        guard let apkName,
              !apkName.isEmpty,
              !apkName.contains(".."),
              apkName.lowercased().hasSuffix(".apk"),
              apkName.rangeOfCharacter(from: CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._+-").inverted) == nil,
              let repositoryURL = URL(string: "https://f-droid.org/repo/") else { return nil }
        return repositoryURL.appendingPathComponent(apkName)
    }
    static func == (lhs: Self, rhs: Self) -> Bool { lhs.id == rhs.id }
    func hash(into hasher: inout Hasher) { hasher.combine(id) }
}

private struct StrideStoreIndex: Decodable {
    private struct Metadata: Decodable {
        let packageName: String
        let name: String
        let summary: String?
        let description: String?
        let license: String?
        let categories: [String]?
        let icon: String?
        let webSite: String?
        let sourceCode: String?
    }
    private struct Version: Decodable {
        let apkName: String?
        let size: Int?
        let hash: String?
        let hashType: String?
        let versionName: String?
        let versionCode: Int?
    }
    let apps: [StrideStoreApp]
    private enum Keys: String, CodingKey { case apps, packages }
    init(from decoder: Decoder) throws {
        let root = try decoder.container(keyedBy: Keys.self)
        let metadata = try root.decode([Metadata].self, forKey: .apps)
        let packages = try root.decode([String: [Version]].self, forKey: .packages)
        apps = metadata.compactMap { item in
            guard let version = packages[item.packageName]?.max(by: { ($0.versionCode ?? 0) < ($1.versionCode ?? 0) }) else { return nil }
            return StrideStoreApp(packageName: item.packageName, name: item.name,
                summary: item.summary ?? "", description: item.description ?? "",
                license: item.license ?? "Unknown", categories: item.categories ?? [],
                icon: item.icon, webSite: item.webSite, sourceCode: item.sourceCode,
                currentVersion: version.versionName, apkName: version.apkName,
                apkHash: version.hash, apkHashType: version.hashType, apkSize: version.size)
        }
    }
}

@MainActor
final class StrideStoreCatalog: ObservableObject {
    @Published private(set) var apps: [StrideStoreApp] = []
    @Published private(set) var isLoading = false
    @Published var errorMessage: String?
    private let cacheURL = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)[0]
        .appendingPathComponent("StrideStore/index-v1.json")

    init() { loadCache() }

    func refresh() async {
        guard !isLoading else { return }
        isLoading = true
        errorMessage = nil
        defer { isLoading = false }
        do {
            var request = URLRequest(url: URL(string: "https://f-droid.org/repo/index-v1.jar")!)
            request.timeoutInterval = 45
            let (data, response) = try await URLSession.shared.data(for: request)
            guard let http = response as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
                throw CatalogError.http((response as? HTTPURLResponse)?.statusCode ?? -1)
            }
            let folder = cacheURL.deletingLastPathComponent()
            try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
            let jar = folder.appendingPathComponent("index-v1.jar")
            try data.write(to: jar, options: .atomic)
            guard let archive = Archive(url: jar, accessMode: .read), let entry = archive["index-v1.json"] else {
                throw CatalogError.missingIndex
            }
            var json = Data()
            _ = try archive.extract(entry) { json.append($0) }
            let parsed = try JSONDecoder().decode(StrideStoreIndex.self, from: json)
            let fresh = parsed.apps.filter { $0.downloadURL != nil }.sorted {
                $0.name.localizedCaseInsensitiveCompare($1.name) == .orderedAscending
            }
            guard !fresh.isEmpty else { throw CatalogError.empty }
            try json.write(to: cacheURL, options: .atomic)
            apps = fresh
            UserDefaults.standard.set(Date().timeIntervalSince1970, forKey: "stride.store.catalogUpdated")
            try? FileManager.default.removeItem(at: jar)
            StrideDiagnostics.recordAsync(severity: "INFO", stage: "STORE", code: "CATALOG_READY",
                message: "Loaded \(fresh.count) real F-Droid app entries")
        } catch {
            errorMessage = error.localizedDescription
            StrideDiagnostics.recordAsync(severity: "ERROR", stage: "STORE", code: "CATALOG_ERROR",
                message: error.localizedDescription, recovery: "Cached catalogue is retained; retry when network returns")
        }
    }

    func downloadAndImport(_ app: StrideStoreApp, into library: APKLibraryStore) async throws {
        guard let url = app.downloadURL else { throw StoreDownloadError.invalidURL }
        guard app.apkHashType?.lowercased().replacingOccurrences(of: "-", with: "") == "sha256",
              let expectedHash = app.apkHash?.lowercased(), expectedHash.count == 64 else {
            throw StoreDownloadError.unsupportedIntegrity
        }

        StrideDiagnostics.recordAsync(severity: "INFO", stage: "STORE", code: "DOWNLOAD_START",
            message: "Downloading \(app.packageName) from the configured F-Droid repository")
        let (temporaryURL, response) = try await URLSession.shared.download(from: url)
        guard let http = response as? HTTPURLResponse, (200..<300).contains(http.statusCode) else {
            throw StoreDownloadError.http((response as? HTTPURLResponse)?.statusCode ?? -1)
        }
        let attributes = try FileManager.default.attributesOfItem(atPath: temporaryURL.path)
        let actualSize = (attributes[.size] as? NSNumber)?.intValue ?? -1
        guard actualSize > 0 else { throw StoreDownloadError.emptyFile }
        if let expectedSize = app.apkSize, actualSize != expectedSize {
            throw StoreDownloadError.sizeMismatch(expected: expectedSize, actual: actualSize)
        }

        let handle = try FileHandle(forReadingFrom: temporaryURL)
        defer { try? handle.close() }
        var hasher = SHA256()
        while let chunk = try handle.read(upToCount: 1_048_576), !chunk.isEmpty {
            hasher.update(data: chunk)
        }
        let actualHash = hasher.finalize().map { String(format: "%02x", $0) }.joined()
        guard actualHash == expectedHash else { throw StoreDownloadError.hashMismatch }

        let staging = FileManager.default.temporaryDirectory
            .appendingPathComponent("StrideStore-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: staging, withIntermediateDirectories: true)
        let apkURL = staging.appendingPathComponent(app.apkName ?? "download.apk")
        do {
            try FileManager.default.moveItem(at: temporaryURL, to: apkURL)
            try await library.importPackageAsync(from: apkURL)
            try? FileManager.default.removeItem(at: staging)
            StrideDiagnostics.recordAsync(severity: "INFO", stage: "STORE", code: "DOWNLOAD_IMPORTED",
                message: "Verified and imported \(app.packageName) (SHA-256 \(actualHash))")
        } catch {
            try? FileManager.default.removeItem(at: staging)
            throw error
        }
    }

    private enum StoreDownloadError: LocalizedError {
        case invalidURL, unsupportedIntegrity, http(Int), emptyFile
        case sizeMismatch(expected: Int, actual: Int), hashMismatch
        var errorDescription: String? {
            switch self {
            case .invalidURL: return "This catalogue entry has no safe APK download URL."
            case .unsupportedIntegrity: return "Stride cannot safely verify this entry: a supported SHA-256 checksum is missing."
            case .http(let code): return "APK download failed (HTTP \(code))."
            case .emptyFile: return "The repository returned an empty APK file."
            case .sizeMismatch(let expected, let actual):
                return "APK size verification failed (expected \(expected) bytes, received \(actual))."
            case .hashMismatch: return "APK SHA-256 verification failed. The file was not imported."
            }
        }
    }

    private func loadCache() {
        guard let data = try? Data(contentsOf: cacheURL),
              let index = try? JSONDecoder().decode(StrideStoreIndex.self, from: data) else { return }
        apps = index.apps.filter { $0.downloadURL != nil }
    }

    private enum CatalogError: LocalizedError {
        case http(Int), missingIndex, empty
        var errorDescription: String? {
            switch self {
            case .http(let code): return "Store catalogue request failed (HTTP \(code))."
            case .missingIndex: return "Repository archive has no index-v1.json."
            case .empty: return "Repository index has no downloadable APK entries."
            }
        }
    }
}
