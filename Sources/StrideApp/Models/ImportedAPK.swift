import Foundation

struct ImportedAPK: Identifiable, Hashable {
    let id: UUID
    let fileURL: URL
    let packageDirectoryURL: URL
    let packageFormat: AndroidPackageFormat
    let splitAPKURLs: [URL]
    let components: [AndroidPackageComponent]
    let inspection: APKInspection
    let iconDataOverride: Data?

    var iconData: Data? { iconDataOverride ?? inspection.iconData }
    var displayName: String {
        if let label = inspection.applicationLabel?.trimmingCharacters(in: .whitespacesAndNewlines),
           !label.isEmpty {
            return label
        }
        return packageDirectoryURL.pathExtension.lowercased() == "apk"
            ? packageDirectoryURL.deletingPathExtension().lastPathComponent
            : packageDirectoryURL.lastPathComponent
    }

    init(id: UUID = UUID(), fileURL: URL, packageDirectoryURL: URL? = nil,
         packageFormat: AndroidPackageFormat = .apk, splitAPKURLs: [URL] = [], components: [AndroidPackageComponent] = [], inspection: APKInspection, iconDataOverride: Data? = nil) {
        self.id = id
        self.fileURL = fileURL
        self.packageDirectoryURL = packageDirectoryURL ?? fileURL
        self.packageFormat = packageFormat
        self.splitAPKURLs = splitAPKURLs
        self.components = components
        self.inspection = inspection
        self.iconDataOverride = iconDataOverride
    }

    static func == (lhs: ImportedAPK, rhs: ImportedAPK) -> Bool {
        lhs.packageDirectoryURL == rhs.packageDirectoryURL
    }
    func hash(into hasher: inout Hasher) { hasher.combine(packageDirectoryURL) }
}
