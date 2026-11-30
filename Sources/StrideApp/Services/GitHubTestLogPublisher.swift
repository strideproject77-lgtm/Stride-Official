#if STRIDE_DEVELOPER_MODE
import Foundation
import Security

/// Publishes completed Developer Mode reports to a dedicated branch in the Stride repository.
/// The fine-grained GitHub token is stored only in the iOS Keychain, never in UserDefaults or logs.
enum GitHubTestLogPublisher {
    static let repository = "strideproject77-lgtm/Stride-Official"
    static let branch = "stride-developer-test-logs"
    private static let keychainService = "com.strideproject.stride.developer-test-logs"
    private static let keychainAccount = "github-token"
    private static let apiRoot = "https://api.github.com"

    enum PublishError: LocalizedError {
        case tokenMissing
        case emptyReport
        case invalidResponse
        case api(String)
        case missingValue(String)

        var errorDescription: String? {
            switch self {
            case .tokenMissing:
                return "Add a GitHub fine-grained token with Contents read/write access to Stride-Official."
            case .emptyReport:
                return "The latest Developer Mode report is empty; nothing was uploaded. Run the app tests again and verify captured output first."
            case .invalidResponse:
                return "GitHub returned an unreadable response."
            case .api(let message):
                return "GitHub upload failed: \(message)"
            case .missingValue(let name):
                return "GitHub response did not include \(name)."
            }
        }
    }

    static func loadToken() -> String? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: keychainService,
            kSecAttrAccount as String: keychainAccount,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne
        ]
        var result: CFTypeRef?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let data = result as? Data,
              let token = String(data: data, encoding: .utf8),
              !token.isEmpty else { return nil }
        return token
    }

    @discardableResult
    static func saveToken(_ token: String) -> Bool {
        let trimmed = token.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, let data = trimmed.data(using: .utf8) else { return false }
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: keychainService,
            kSecAttrAccount as String: keychainAccount
        ]
        let update: [String: Any] = [kSecValueData as String: data]
        let status = SecItemUpdate(query as CFDictionary, update as CFDictionary)
        if status == errSecSuccess { return true }
        guard status == errSecItemNotFound else { return false }
        var insert = query
        insert[kSecValueData as String] = data
        insert[kSecAttrAccessible as String] = kSecAttrAccessibleWhenUnlockedThisDeviceOnly
        return SecItemAdd(insert as CFDictionary, nil) == errSecSuccess
    }

    static func removeToken() {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: keychainService,
            kSecAttrAccount as String: keychainAccount
        ]
        SecItemDelete(query as CFDictionary)
    }

    /// Splits the single in-app log into UTF-8-safe 5 MiB chunks only on demand.
    /// The local master log remains one file; only chunks and metadata are committed.
    static func publish(fullReport: String, startedAt: Date, finishedAt: Date) async throws -> (commit: String, url: URL, chunkCount: Int) {
        guard let token = loadToken() else { throw PublishError.tokenMissing }
        guard !fullReport.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw PublishError.emptyReport
        }
        let chunks = splitUTF8(fullReport, maximumBytes: 5 * 1024 * 1024)

        let headSHA = try await ensureBranch(token: token)
        let headCommit = try await request("GET", path: "/repos/\(repository)/git/commits/\(headSHA)", token: token)
        guard let baseTree = (headCommit["tree"] as? [String: Any])?["sha"] as? String else {
            throw PublishError.missingValue("base tree SHA")
        }

        // Keep exactly one current report in the branch. Each upload replaces every
        // previously published file under developer-tests/ before writing this run.
        let prefix = "developer-tests/latest"
        let runID = UUID().uuidString.lowercased()

        let metadata: [String: Any] = [
            "project": "Stride",
            "repository": repository,
            "branch": branch,
            "run_id": runID,
            "started_at": ISO8601DateFormatter().string(from: startedAt),
            "finished_at": ISO8601DateFormatter().string(from: finishedAt),
            "part_count": chunks.count,
            "maximum_part_bytes": 5 * 1024 * 1024,
            "full_report": "Reconstruct by concatenating files in parts/ in numeric order",
            "parts_directory": "parts",
            "publisher": "Stride iOS Developer Mode",
            "retention": "latest-run-only"
        ]
        let metadataData = try JSONSerialization.data(withJSONObject: metadata, options: [.prettyPrinted, .sortedKeys])
        var files: [(String, Data)] = [("metadata.json", metadataData)]
        for (index, chunk) in chunks.enumerated() {
            files.append(("parts/part-\(String(format: "%03d", index + 1)).txt", chunk))
        }

        // Delete every previous report file so obsolete part numbers cannot remain.
        let existingTree = try await request(
            "GET",
            path: "/repos/\(repository)/git/trees/\(headSHA)?recursive=1",
            token: token
        )
        let existingEntries = existingTree["tree"] as? [[String: Any]] ?? []
        var treeEntries: [[String: Any]] = existingEntries.compactMap { entry in
            guard (entry["type"] as? String) == "blob",
                  let path = entry["path"] as? String,
                  path.hasPrefix("developer-tests/") else { return nil }
            return ["path": path, "mode": "100644", "type": "blob", "sha": NSNull()]
        }

        for (relativePath, data) in files {
            let blob = try await request("POST", path: "/repos/\(repository)/git/blobs", token: token, body: [
                "content": data.base64EncodedString(),
                "encoding": "base64"
            ])
            guard let blobSHA = blob["sha"] as? String else { throw PublishError.missingValue("blob SHA") }
            treeEntries.append([
                "path": "\(prefix)/\(relativePath)",
                "mode": "100644",
                "type": "blob",
                "sha": blobSHA
            ])
        }

        let tree = try await request("POST", path: "/repos/\(repository)/git/trees", token: token, body: [
            "base_tree": baseTree,
            "tree": treeEntries
        ])
        guard let treeSHA = tree["sha"] as? String else { throw PublishError.missingValue("tree SHA") }

        let commit = try await request("POST", path: "/repos/\(repository)/git/commits", token: token, body: [
            "message": "test-logs: replace latest Developer Mode report",
            "tree": treeSHA,
            "parents": [headSHA]
        ])
        guard let commitSHA = commit["sha"] as? String else { throw PublishError.missingValue("commit SHA") }

        _ = try await request("PATCH", path: "/repos/\(repository)/git/refs/heads/\(branch)", token: token, body: [
            "sha": commitSHA,
            "force": false
        ])

        let commitURL = URL(string: "https://github.com/\(repository)/commit/\(commitSHA)")!
        return (commitSHA, commitURL, chunks.count)
    }

    /// Splits on Unicode scalar boundaries so every uploaded text chunk remains valid UTF-8.
    /// The byte cap is enforced on encoded data, not character count.
    private static func splitUTF8(_ text: String, maximumBytes: Int) -> [Data] {
        let limit = max(1, maximumBytes)
        var chunks: [Data] = []
        var current = Data()
        for scalar in text.unicodeScalars {
            let encoded = Data(String(scalar).utf8)
            if !current.isEmpty && current.count + encoded.count > limit {
                chunks.append(current)
                current = Data()
            }
            current.append(encoded)
        }
        if !current.isEmpty || chunks.isEmpty {
            chunks.append(current)
        }
        return chunks
    }

    private static func ensureBranch(token: String) async throws -> String {
        do {
            let ref = try await request("GET", path: "/repos/\(repository)/git/ref/heads/\(branch)", token: token)
            guard let sha = (ref["object"] as? [String: Any])?["sha"] as? String else {
                throw PublishError.missingValue("branch head SHA")
            }
            return sha
        } catch let error as PublishError {
            if case .api(let message) = error, message.hasPrefix("HTTP 404") {
                let main = try await request("GET", path: "/repos/\(repository)/git/ref/heads/main", token: token)
                guard let mainSHA = (main["object"] as? [String: Any])?["sha"] as? String else {
                    throw PublishError.missingValue("main branch SHA")
                }
                _ = try await request("POST", path: "/repos/\(repository)/git/refs", token: token, body: [
                    "ref": "refs/heads/\(branch)",
                    "sha": mainSHA
                ])
                return mainSHA
            }
            throw error
        }
    }

    private static func request(_ method: String, path: String, token: String, body: [String: Any]? = nil) async throws -> [String: Any] {
        guard let url = URL(string: apiRoot + path) else { throw PublishError.invalidResponse }
        var request = URLRequest(url: url)
        request.httpMethod = method
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        request.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
        request.setValue("2022-11-28", forHTTPHeaderField: "X-GitHub-Api-Version")
        if let body {
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = try JSONSerialization.data(withJSONObject: body)
        }
        let (data, response) = try await URLSession.shared.data(for: request)
        guard let http = response as? HTTPURLResponse else { throw PublishError.invalidResponse }
        guard (200..<300).contains(http.statusCode) else {
            let payload = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any]
            let message = payload?["message"] as? String ?? String(data: data, encoding: .utf8) ?? "Unknown error"
            throw PublishError.api("HTTP \(http.statusCode): \(message)")
        }
        guard let object = try JSONSerialization.jsonObject(with: data) as? [String: Any] else {
            throw PublishError.invalidResponse
        }
        return object
    }
}
#endif
