import Foundation
import CryptoKit
import Combine
import os
import UIKit
import Darwin

/// Unified append-only diagnostics shared by import, preflight and runtime execution.
@MainActor
final class StrideDiagnostics: ObservableObject {
    static let shared = StrideDiagnostics()

    enum Severity: String, Sendable, Codable {
        case info = "INFO"
        case warning = "WARN"
        case error = "ERROR"
        case fatal = "FATAL"
    }

    struct Entry: Identifiable, Codable {
        let id: UUID
        let timestamp: Date
        let sequence: UInt64
        let sessionID: String
        let uptimeSeconds: TimeInterval
        let severity: Severity
        let stage: String
        let code: String
        let message: String
        let recovery: String?
        var line: String {
            let stamp = ISO8601DateFormatter().string(from: timestamp)
            let suffix = recovery.map { " | recovery: \($0)" } ?? ""
            return "[\(stamp)] [#\(sequence)] [S:\(sessionID.prefix(8))] [\(severity.rawValue)] [\(stage)] [\(code)] \(message)\(suffix)"
        }
    }

    @Published private(set) var entries: [Entry] = []
    @Published private(set) var currentAPK: String?
    @Published private(set) var issueCount = 0
    @Published private(set) var sessionID = UUID().uuidString
    @Published private(set) var recoveryAvailable = false
    @Published private(set) var recoveredAPKName = "Unknown app"
    @Published private(set) var recoveryStartedAt = "Unknown"
    @Published private(set) var recoveryReason = "Termination reason unavailable"

    private let logger = Logger(subsystem: "com.strideproject.stride", category: "diagnostics")
    private let fileManager = FileManager.default
    private var handle: FileHandle?
    private var structuredHandle: FileHandle?
    private var sessionHandle: FileHandle?
    private var pendingText = Data()
    private var pendingStructured = Data()
    private var pendingSession = Data()
    private var sessionFileURL: URL?
    private var lastSessionFileURL: URL?
    private var lastSessionAPKName: String?
    private let flushBatchSize = 16
    private var sequence: UInt64 = 0
    private let capacity = 32_768
    private var sessionStartedAt = Date()
    private var sessionIsActive = false
    private var lifecycleObservers: [NSObjectProtocol] = []

    private var documentsURL: URL {
        fileManager.urls(for: .documentDirectory, in: .userDomainMask)[0]
    }

    private var markerURL: URL {
        documentsURL.appendingPathComponent("StrideLogs/active-session.json")
    }

    var logFileURL: URL {
        documentsURL.appendingPathComponent("stride-diagnostics.log")
    }

    var structuredLogFileURL: URL {
        documentsURL.appendingPathComponent("stride-diagnostics.jsonl")
    }

    var currentSessionLogURL: URL? { sessionFileURL }

    func latestSessionLogURL(apkName: String) -> URL? {
        let folder = documentsURL.appendingPathComponent("StrideLogs/Sessions", isDirectory: true)
        let safeName = apkName.replacingOccurrences(of: "[^A-Za-z0-9._-]", with: "_", options: .regularExpression)
        let prefix = String(safeName.prefix(72)) + "-"
        let files = (try? fileManager.contentsOfDirectory(at: folder, includingPropertiesForKeys: [.contentModificationDateKey])) ?? []
        return files.filter { $0.lastPathComponent.hasPrefix(prefix) && $0.pathExtension == "log" }
            .sorted {
                let a = (try? $0.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate) ?? .distantPast
                let b = (try? $1.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate) ?? .distantPast
                return a > b
            }.first
    }

    func latestDiagnosticReportURL(apkName: String) -> URL? {
        let safeName = apkName.replacingOccurrences(of: "[^A-Za-z0-9._-]", with: "_", options: .regularExpression)
        let prefix = String(safeName.prefix(72)) + "-"
        let files = (try? fileManager.contentsOfDirectory(at: reportsFolder, includingPropertiesForKeys: [.contentModificationDateKey])) ?? []
        return files.filter { $0.lastPathComponent.hasPrefix(prefix) && $0.lastPathComponent.hasSuffix("-Diagnostic-Report.txt") }
            .sorted {
                let a = (try? $0.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate) ?? .distantPast
                let b = (try? $1.resourceValues(forKeys: [.contentModificationDateKey]).contentModificationDate) ?? .distantPast
                return a > b
            }.first
    }

    private var reportsFolder: URL {
        documentsURL.appendingPathComponent("StrideLogs/Reports", isDirectory: true)
    }

    private init() {
        openLog()
        detectUncleanPreviousSession()
        installLifecycleObservers()
        record(.info, stage: "BOOT", code: "DIAG_READY",
               "Unified diagnostics initialized; persistent log: stride-diagnostics.log")
    }

    private func installLifecycleObservers() {
        let center = NotificationCenter.default
        let watched: [(Notification.Name, String, Severity, String)] = [
            (UIApplication.willResignActiveNotification, "APP_WILL_RESIGN_ACTIVE", .info,
             "Host app is about to resign active; guest execution may be interrupted"),
            (UIApplication.didEnterBackgroundNotification, "APP_ENTERED_BACKGROUND", .warning,
             "Host app entered background; iOS may suspend guest execution"),
            (UIApplication.willEnterForegroundNotification, "APP_WILL_ENTER_FOREGROUND", .info,
             "Host app is returning to foreground"),
            (UIApplication.didReceiveMemoryWarningNotification, "HOST_MEMORY_WARNING", .warning,
             "iOS delivered a memory warning to Stride"),
            (UIApplication.willTerminateNotification, "HOST_WILL_TERMINATE", .warning,
             "iOS notified Stride that the host process is terminating")
        ]
        for (name, code, severity, message) in watched {
            lifecycleObservers.append(center.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
                Task { @MainActor [weak self] in
                    guard let self, self.sessionIsActive else { return }
                    self.record(severity, stage: "HOST_LIFECYCLE", code: code, message)
                    self.flush()
                }
            })
        }
        lifecycleObservers.append(center.addObserver(
            forName: ProcessInfo.thermalStateDidChangeNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self, self.sessionIsActive else { return }
                self.record(.warning, stage: "HOST_RESOURCE", code: "THERMAL_STATE_CHANGED",
                            "Thermal state changed during guest session: \(ProcessInfo.processInfo.thermalState)")
                self.flush()
            }
        })
    }

    nonisolated static func recordAsync(severity: String, stage: String, code: String,
                                        message: String, recovery: String? = nil) {
        Task { @MainActor in
            guard let level = Severity(rawValue: severity) else { return }
            shared.record(level, stage: stage, code: code, message, recovery: recovery)
        }
    }

    func beginSession(apkName: String, apkURL: URL? = nil,
                      packageFormat: String = "APK", splitAPKURLs: [URL] = []) {
        if sessionIsActive { finishSession(status: "replaced by a new launch") }
        resetStoredDiagnosticsForLatestSession()
        sessionIsActive = true
        currentAPK = apkName
        lastSessionAPKName = apkName
        issueCount = 0
        sequence = 0
        pendingSession.removeAll(keepingCapacity: true)
        entries.removeAll(keepingCapacity: true)
        sessionID = UUID().uuidString
        sessionStartedAt = Date()
        do {
            let folder = documentsURL.appendingPathComponent("StrideLogs/Sessions", isDirectory: true)
            try fileManager.createDirectory(at: folder, withIntermediateDirectories: true)
            let safeName = apkName.replacingOccurrences(of: "[^A-Za-z0-9._-]", with: "_", options: .regularExpression)
            let apkFingerprint = apkURL.flatMap { sha256(of: $0) }?.prefix(12) ?? "unknown"
            let file = folder.appendingPathComponent("\(safeName.prefix(60))-\(apkFingerprint)-\(sessionID.prefix(8)).log")
            _ = fileManager.createFile(atPath: file.path, contents: nil)
            sessionHandle = try FileHandle(forWritingTo: file)
            sessionFileURL = file
            lastSessionFileURL = file
        } catch {
            record(.error, stage: "SESSION", code: "SESSION_LOG_OPEN_FAILED",
                   "Could not open per-session log: \(error.localizedDescription)",
                   recovery: "Global diagnostics remain active; check app storage.")
        }
        let marker: [String: String] = [
            "session_id": sessionID,
            "apk": apkName,
            "started_at": ISO8601DateFormatter().string(from: sessionStartedAt),
            "app_version": Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "unknown",
            "app_build": Bundle.main.infoDictionary?["CFBundleVersion"] as? String ?? "unknown",
            "ios_version": UIDevice.current.systemVersion,
            "apk_path": apkURL?.path ?? "",
            "apk_sha256": apkURL.flatMap { sha256(of: $0) } ?? "Unavailable",
            "session_log_path": sessionFileURL?.path ?? "",
            "package_format": packageFormat,
            "split_paths": splitAPKURLs.map(\.path).joined(separator: "\n")
        ]
        do {
            try fileManager.createDirectory(at: markerURL.deletingLastPathComponent(), withIntermediateDirectories: true)
            let data = try JSONSerialization.data(withJSONObject: marker, options: [.prettyPrinted, .sortedKeys])
            try data.write(to: markerURL, options: .atomic)
        } catch {
            record(.error, stage: "SESSION", code: "MARKER_WRITE_FAILED",
                   "Could not persist unclean-session marker: \(error.localizedDescription)")
        }
        record(.info, stage: "SESSION", code: "START", "Diagnostic session started for \(apkName)")
    }

    func record(_ severity: Severity, stage: String, code: String,
                _ message: String, recovery: String? = nil) {
        sequence &+= 1
        let entry = Entry(id: UUID(), timestamp: Date(), sequence: sequence, sessionID: sessionID,
                          uptimeSeconds: ProcessInfo.processInfo.systemUptime,
                          severity: severity, stage: stage, code: code,
                          message: message, recovery: recovery)
        entries.append(entry)
        if entries.count > capacity { entries.removeFirst(entries.count - capacity) }
        if severity == .error || severity == .fatal { issueCount += 1 }
        logger.log("\(entry.line, privacy: .public)")
        guard let data = (entry.line + "\n").data(using: .utf8) else { return }
        pendingText.append(data)
        pendingSession.append(data)
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        if let structured = try? encoder.encode(entry) {
            pendingStructured.append(structured)
            pendingStructured.append(0x0A)
        }
        if severity != .info || sequence % UInt64(flushBatchSize) == 0 { flush() }
    }

    func finishSession(status: String) {
        // Lifecycle callbacks can converge (launch failure, explicit Close, and view dismissal).
        // Finalize exactly once, even when the per-session file could not be opened.
        guard sessionIsActive else { return }
        sessionIsActive = false
        record(.info, stage: "SESSION", code: "END",
               "Session ended: \(status); collected \(issueCount) error(s)")
        flush()
        lastSessionFileURL = sessionFileURL ?? lastSessionFileURL
        lastSessionAPKName = currentAPK ?? lastSessionAPKName
        try? sessionHandle?.close()
        sessionHandle = nil
        sessionFileURL = nil
        try? fileManager.removeItem(at: markerURL)
    }


    /// Batch routine events to reduce disk I/O; flush on warnings, failures and app backgrounding.
    func flush() {
        writeBuffered(&pendingText, to: handle, label: "text")
        writeBuffered(&pendingStructured, to: structuredHandle, label: "structured")
        writeBuffered(&pendingSession, to: sessionHandle, label: "session")
        do {
            try handle?.synchronize()
            try structuredHandle?.synchronize()
            try sessionHandle?.synchronize()
        } catch {
            logger.error("Could not synchronize diagnostic logs: \(error.localizedDescription, privacy: .public)")
        }
    }

    private func writeBuffered(_ data: inout Data, to file: FileHandle?, label: String) {
        guard !data.isEmpty, let file else { return }
        do {
            try file.write(contentsOf: data)
            data.removeAll(keepingCapacity: true)
        } catch {
            logger.error("Could not append \(label, privacy: .public) diagnostics: \(error.localizedDescription, privacy: .public)")
        }
    }

    /// Creates a portable, per-APK report while preserving the unmodified raw session log.
    func exportSessionReport(apkName: String, apkURL: URL, status: String,
                             rawLog: String, packageName: String = "Not resolved",
                             inspection: APKInspection? = nil,
                             packageFormat: String = "APK", splitCount: Int = 0,
                             runtimeMetrics: String = "Not captured",
                             splitAPKURLs: [URL] = []) -> URL? {
        do {
            try fileManager.createDirectory(at: reportsFolder, withIntermediateDirectories: true)
            let attrs = try? fileManager.attributesOfItem(atPath: apkURL.path)
            let fileSize = (attrs?[.size] as? NSNumber)?.int64Value ?? -1
            let appVersion = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "unknown"
            let appBuild = Bundle.main.infoDictionary?["CFBundleVersion"] as? String ?? "unknown"
            let duration = max(0, Date().timeIntervalSince(sessionStartedAt))
            let apkSHA256 = sha256(of: apkURL) ?? "Unavailable (file could not be read)"
            let splitInventory = splitAPKURLs.enumerated().map { index, url in
                let splitAttributes = try? fileManager.attributesOfItem(atPath: url.path)
                let size = (splitAttributes?[.size] as? NSNumber)?.int64Value ?? -1
                let hash = sha256(of: url) ?? "Unavailable"
                return "Split \(index + 1): \(url.lastPathComponent) · \(size >= 0 ? ByteCountFormatter.string(fromByteCount: size, countStyle: .file) : "size unavailable") · SHA-256 \(hash)"
            }
            let deviceEnvironment = environmentSnapshot()
            flush()
            // Keep both sources: the per-session diagnostics file contains structured host
            // events, while rawLog carries the screen's launch output and final Rust snapshot.
            // Previously, a readable session file caused rawLog to be discarded, silently
            // omitting the guest runtime evidence from otherwise "complete" reports.
            let matchingSessionURL = currentAPK == apkName || lastSessionAPKName == apkName
                ? (sessionFileURL ?? lastSessionFileURL) : nil
            let persistedSessionLog = matchingSessionURL
                .flatMap { try? String(contentsOf: $0, encoding: .utf8) } ?? ""
            let suppliedSessionLog = rawLog.trimmingCharacters(in: .whitespacesAndNewlines)
            let combinedSessionLog: String
            if !persistedSessionLog.isEmpty && !suppliedSessionLog.isEmpty {
                combinedSessionLog = persistedSessionLog + "\n\n--- HOST SESSION LOG / FINAL RUNTIME SNAPSHOT ---\n" + suppliedSessionLog
            } else {
                combinedSessionLog = persistedSessionLog.isEmpty ? suppliedSessionLog : persistedSessionLog
            }
            let lines = combinedSessionLog.components(separatedBy: .newlines).filter { !$0.isEmpty }
            let findings = classify(lines)
            let assessment = primaryAssessment(findings)
            let observedStages = stageCoverage(lines)
            let stageCounts = Dictionary(grouping: entries, by: { $0.stage })
                .map { (stage: $0.key, count: $0.value.count,
                        errors: $0.value.filter { $0.severity == .error || $0.severity == .fatal }.count) }
                .sorted { $0.stage < $1.stage }
            let structuredStageSummary = stageCounts.isEmpty
                ? "(No structured host-stage events were retained.)"
                : stageCounts.map { "\($0.stage): \($0.count) event(s), \($0.errors) error/fatal" }.joined(separator: "\n")
            let hostLifecycleSignals = entries.filter { $0.stage == "HOST_LIFECYCLE" || $0.stage == "HOST_RESOURCE" }
            let lifecycleSummary = hostLifecycleSignals.isEmpty
                ? "(No host lifecycle or thermal interruption signals were recorded.)"
                : hostLifecycleSignals.map(\.line).joined(separator: "\n")
            let resolvedPackage = packageName != "Not resolved" ? packageName :
                (lines.first(where: { $0.contains("Android package identity:") })?
                    .components(separatedBy: "Android package identity:").last?
                    .trimmingCharacters(in: .whitespacesAndNewlines) ?? "Not resolved")
            let runtimeTimeline = lines.filter {
                $0.contains("[RUNTIME]") || $0.localizedCaseInsensitiveContains("missing api") ||
                $0.localizedCaseInsensitiveContains("unresolved method") ||
                $0.localizedCaseInsensitiveContains("unlinked class")
            }
            // Fast triage extract: preserve chronology and cap only this convenience
            // section. The complete raw session log remains untouched below.
            let faultTimeline = lines.filter { line in
                let upper = line.uppercased()
                let markers = [
                    "[ERROR]", "[FATAL]", "[CRASH]", "MISSING_API", "UNRESOLVED",
                    "REJECTED", "FAILED", "UNSUPPORTED OPCODE", "EXCEPTION",
                    "PANIC", "ANR", "WATCHDOG", "SIGSEGV", "SIGABRT", "SIGBUS",
                    "REGISTER_LAYOUT", "INVOKE_KIND_MISMATCH"
                ]
                return markers.contains { upper.contains($0) }
            }
            let stamp = ISO8601DateFormatter().string(from: sessionStartedAt)
            let safeName = apkName.replacingOccurrences(of: "[^A-Za-z0-9._-]", with: "_", options: .regularExpression)
            let apkFingerprint = sha256(of: apkURL)?.prefix(12) ?? "unknown"
            let url = reportsFolder.appendingPathComponent("\(safeName.prefix(60))-\(apkFingerprint)-\(sessionID.prefix(8))-Diagnostic-Report.txt")

            var report = """
            STRIDE COMPLETE DIAGNOSTIC REPORT
            ========================================
            Session ID: \(sessionID)
            Result: \(status)
            APK: \(apkName)
            Package: \(resolvedPackage)
            Package format: \(packageFormat)
            Split components: \(splitCount)
            APK size: \(fileSize >= 0 ? ByteCountFormatter.string(fromByteCount: fileSize, countStyle: .file) : "Unavailable")
            APK SHA-256: \(apkSHA256)
            Archive entries: \(inspection?.archiveEntryCount.description ?? "Not captured")
            Manifest present: \(inspection?.hasAndroidManifest.description ?? "Not captured")
            DEX files: \(inspection?.dexFileCount.description ?? "Not captured") (analyzed: \(inspection?.analyzedDexFileCount.description ?? "Not captured"), skipped: \(inspection?.skippedDexFileCount.description ?? "Not captured"))
            DEX inventory: \(inspection.map { "\($0.dexClassCount) classes / \($0.dexMethodCount) method references" } ?? "Not captured")
            Native ABIs: \(inspection?.nativeABIs.joined(separator: ", ") ?? "Not captured")
            Resource table: \(inspection?.hasResourceTable.description ?? "Not captured")
            Split file fingerprints:
            \(splitInventory.isEmpty ? "No separate split files supplied" : splitInventory.joined(separator: "\n"))
            Started: \(stamp)
            Duration: \(String(format: "%.1f", duration)) seconds
            Stride version: \(appVersion) (build \(appBuild))
            Device: \(UIDevice.current.model)
            OS: iOS \(UIDevice.current.systemVersion)
            Physical memory: \(ByteCountFormatter.string(fromByteCount: Int64(ProcessInfo.processInfo.physicalMemory), countStyle: .memory))
            Runtime metrics: \(runtimeMetrics)
            Retained structured events: \(entries.count)
            Structured errors/fatals: \(issueCount)

            DEVICE / EXECUTION ENVIRONMENT
            ========================================
            \(deviceEnvironment)

            HOST LIFECYCLE / RESOURCE INTERRUPTIONS
            ========================================
            \(lifecycleSummary)

            STRUCTURED HOST EVENT COUNTS BY STAGE
            ========================================
            \(structuredStageSummary)

            LAUNCH STAGE COVERAGE (presence of log evidence only; not proof of successful completion)
            ========================================
            \(observedStages)

            LEADING DIAGNOSTIC SIGNAL (heuristic; not a proven root cause)
            ========================================
            \(assessment)

            FINDINGS (heuristic classification; raw evidence follows)
            ========================================
            """
            if findings.isEmpty {
                report += "\nNo recognized crash signature was found in the captured log. This does not prove the app exited normally."
            } else {
                for item in findings {
                    report += "\n[\(item.category)] \(item.count)x — \(item.example)"
                }
            }
            report += "\n\nFIRST FAILURE / DEGRADATION EVENTS (chronological; first 40 matches)\n========================================\n"
            report += faultTimeline.isEmpty
                ? "(No recognized error/degradation markers were captured.)\n"
                : faultTimeline.prefix(40).joined(separator: "\n") + "\n"
            if faultTimeline.count > 40 {
                report += "... \(faultTimeline.count - 40) additional matching lines remain in the full raw log.\n"
            }
            report += "\nRUNTIME DIAGNOSTIC EXTRACT (all matching lines; raw log remains authoritative)\n========================================\n"
            report += runtimeTimeline.isEmpty ? "(No runtime diagnostic markers were captured.)\n" : runtimeTimeline.joined(separator: "\n") + "\n"
            report += "\nIMPORTANT INTERPRETATION NOTES\n"
            report += "- A missing end marker on next launch means possible previous-run termination only; it does not prove a crash or jetsam.\n"
            report += "- Unsupported syscalls and unresolved imports are compatibility findings, not proof of the crash cause by themselves.\n"
            report += "- Available-memory samples, virtual address-space mappings, and physical memory are different measurements.\n"
            report += "- Native signal/register/backtrace details appear only if the runtime supplied them; this report does not install a competing signal handler.\n"
            report += "- Device thermal and low-power values are point-in-time snapshots taken during report export, not historical measurements from the crash moment.\n"
            report += "- Split APK fingerprints identify the exact supplied split files; a missing split URL cannot be reconstructed from the base APK.\n"
            report += "\nFULL RAW SESSION LOG (preserved)\n========================================\n"
            report += combinedSessionLog.isEmpty ? "(No raw session lines were captured.)\n" : combinedSessionLog + (combinedSessionLog.hasSuffix("\n") ? "" : "\n")
            report += "\nSTRUCTURED DIAGNOSTIC TIMELINE\n========================================\n"
            report += entries.map(\.line).joined(separator: "\n")
            report += "\n"
            try report.write(to: url, atomically: true, encoding: .utf8)
            record(.info, stage: "REPORT", code: "DIAGNOSTIC_REPORT_EXPORTED",
                   "Saved session report: \(url.lastPathComponent)")
            return url
        } catch {
            record(.error, stage: "REPORT", code: "EXPORT_FAILED",
                   "Could not create session report: \(error.localizedDescription)")
            return nil
        }
    }


    /// Captures the device/build context needed to compare reports across hardware and OS releases.
    private func environmentSnapshot() -> String {
        let machine = sysctlString("hw.machine")
        let osBuild = sysctlString("kern.osversion")
        let screen = UIScreen.main
        let points = screen.bounds.size
        let pixels = screen.nativeBounds.size
        let freeBytes = (try? fileManager.attributesOfFileSystem(forPath: documentsURL.path)[.systemFreeSize] as? NSNumber)?.int64Value
        let thermal: String
        switch ProcessInfo.processInfo.thermalState {
        case .nominal: thermal = "Nominal"
        case .fair: thermal = "Fair"
        case .serious: thermal = "Serious"
        case .critical: thermal = "Critical"
        @unknown default: thermal = "Unknown"
        }
        return [
            "Hardware identifier: \(machine)",
            "OS build: \(osBuild)",
            "Display: \(Int(points.width))x\(Int(points.height)) pt / \(Int(pixels.width))x\(Int(pixels.height)) px @\(screen.scale)x",
            "CPU cores: \(ProcessInfo.processInfo.activeProcessorCount) active / \(ProcessInfo.processInfo.processorCount) logical",
            "Thermal state at export: \(thermal)",
            "Low Power Mode at export: \(ProcessInfo.processInfo.isLowPowerModeEnabled ? "On" : "Off")",
            "Host application state: \(UIApplication.shared.applicationState == .active ? "Active" : (UIApplication.shared.applicationState == .inactive ? "Inactive" : "Background"))",
            "Maximum display refresh rate: \(screen.maximumFramesPerSecond) Hz",
            "Display gamut: \(screen.traitCollection.displayGamut == .P3 ? "Display P3" : "sRGB / other")",
            "Free app-container filesystem space: \(freeBytes.map { ByteCountFormatter.string(fromByteCount: $0, countStyle: .file) } ?? "Unavailable")",
            "Preferred language: \(Locale.preferredLanguages.first ?? "Unknown")",
            "Time zone: \(TimeZone.current.identifier)"
        ].joined(separator: "\n")
    }

    private func sysctlString(_ key: String) -> String {
        var size = 0
        guard sysctlbyname(key, nil, &size, nil, 0) == 0, size > 0 else { return "Unavailable" }
        var value = [CChar](repeating: 0, count: size)
        guard sysctlbyname(key, &value, &size, nil, 0) == 0 else { return "Unavailable" }
        return String(cString: value)
    }

    private func primaryAssessment(_ findings: [(category: String, count: Int, example: String)]) -> String {
        let priority = [
            "NATIVE_CRASH", "OUT_OF_MEMORY_EVIDENCE", "GUEST_HANG_OR_ANR_EVIDENCE",
            "JAVA_UNCAUGHT_EXCEPTION", "DEX_REGISTER_LAYOUT_FAILURE",
            "DEX_INVOKE_COMPATIBILITY_FAILURE", "CLASS_LINKAGE_FAILURE",
            "JNI_BRIDGE_FAILURE", "RUNTIME_INTERPRETER_FAILURE", "DEX_OR_INTERPRETER_FAILURE",
            "RELOCATION_FAILURE", "UNRESOLVED_NATIVE_IMPORT", "NATIVE_DEPENDENCY_FAILURE",
            "PACKAGE_COMPONENT_FAILURE", "RESOURCE_OR_ASSET_FAILURE",
            "MISSING_ANDROID_API_OR_CLASS", "GRAPHICS_OR_RENDERING",
            "GRAPHICS_STARTUP_NOT_READY", "INPUT_DISPATCH_FAILURE",
            "INPUT_OR_LIFECYCLE_FAILURE", "UNSUPPORTED_SYSCALL", "NETWORK_TELEMETRY_FAILURE"
        ]
        guard let leading = priority.compactMap({ category in findings.first { $0.category == category } }).first else {
            return "No recognized failure signature. Review the chronological raw log and stage coverage; a silent exit may have no captured cause."
        }
        let action: String
        switch leading.category {
        case "NATIVE_CRASH":
            action = "Inspect the signal, fault address, module and backtrace evidence. Match offsets to the exact native-library build."
        case "OUT_OF_MEMORY_EVIDENCE":
            action = "Compare heap trend, allocation failures and OS termination evidence. Do not infer jetsam from a low guest-heap reading alone."
        case "JAVA_UNCAUGHT_EXCEPTION":
            action = "Trace the first uncaught guest exception to its DEX method and missing framework dependency."
        case "DEX_REGISTER_LAYOUT_FAILURE":
            action = "Compare registers_size, ins_size, outs_size, access flags and method prototype; validate the DEX register encoding before changing interpreter behavior."
        case "DEX_INVOKE_COMPATIBILITY_FAILURE":
            action = "Check invoke opcode kind against the resolved method's static/instance, direct/virtual and class/interface declaration."
        case "CLASS_LINKAGE_FAILURE":
            action = "Trace the exact class descriptor, defining DEX, superclass/interface chain and loader resolution result."
        case "GUEST_HANG_OR_ANR_EVIDENCE":
            action = "Inspect the last progress event, instruction-budget/watchdog evidence and main-thread dispatch duration; distinguish a guest hang from iOS process termination."
        case "PACKAGE_COMPONENT_FAILURE":
            action = "Verify base/split APK inventory, package identity, ABI/density split selection and each component's archive integrity."
        case "RESOURCE_OR_ASSET_FAILURE":
            action = "Trace the exact resource or asset path, resource-table lookup and split/resource configuration; do not treat optional assets as fatal without evidence."
        case "GRAPHICS_STARTUP_NOT_READY":
            action = "Check whether the guest produced a framebuffer, its dimensions, EGL/GLES initialization and first successful presentation."
        case "INPUT_DISPATCH_FAILURE":
            action = "Compare host touch receipt, coordinate mapping, queued guest event count and the Activity callback result."
        case "JNI_BRIDGE_FAILURE":
            action = "Trace the JNI call signature, argument types, pending exception and native-to-managed transition."
        case "RUNTIME_INTERPRETER_FAILURE", "DEX_OR_INTERPRETER_FAILURE":
            action = "Map the failing opcode/instruction offset to the DEX method, then implement or validate that opcode semantics."
        case "RELOCATION_FAILURE", "UNRESOLVED_NATIVE_IMPORT", "NATIVE_DEPENDENCY_FAILURE":
            action = "Resolve the exact ELF dependency, symbol/version and relocation type; do not substitute unsafe no-op stubs."
        case "MISSING_ANDROID_API_OR_CLASS":
            action = "Implement the exact missing Android class/method signature and required behavior, then add a focused regression."
        case "GRAPHICS_OR_RENDERING":
            action = "Trace surface creation, graphics API calls, framebuffer dimensions and renderer initialization order."
        case "INPUT_OR_LIFECYCLE_FAILURE":
            action = "Trace Activity lifecycle ordering and the first failed callback/input dispatch."
        case "UNSUPPORTED_SYSCALL":
            action = "Identify the syscall number and arguments, then implement only the required safe guest semantics."
        default:
            action = "Check whether this is optional telemetry or a required app dependency before changing runtime behavior."
        }
        return "Candidate: \(leading.category) (\(leading.count) matching event(s))\nEvidence: \(leading.example)\nNext engineering action: \(action)\nConfidence: heuristic only; verify chronology and correlated events before treating this as the root cause."
    }

    private func stageCoverage(_ lines: [String]) -> String {
        let stages: [(String, [String])] = [
            ("Archive/import", ["ARCHIVE", "APK", "SPLIT"]),
            ("Manifest", ["MANIFEST", "AXML"]),
            ("DEX/class loading", ["DEX", "CLASS", "METHOD"]),
            ("Native ELF/linker", ["ELF", "NATIVE LIBRARY", "DT_NEEDED"]),
            ("JNI", ["JNI"]),
            ("Activity lifecycle", ["ACTIVITY", "LIFECYCLE", "ONCREATE", "ONRESUME"]),
            ("Graphics/framebuffer", ["FRAMEBUFFER", "RENDER", "GLES", "EGL", "SURFACE"]),
            ("Input", ["TOUCH", "INPUT", "KEY EVENT"])
        ]
        return stages.map { label, tokens in
            let matchingLines = lines.filter { line in
                let upper = line.uppercased()
                return tokens.contains { upper.contains($0) }
            }
            return matchingLines.isEmpty
                ? "[NO MATCHING LOG EVIDENCE] \(label)"
                : "[\(matchingLines.count) MATCHING LINE(S)] \(label)"
        }.joined(separator: "\n")
    }

    private func sha256(of url: URL) -> String? {
        guard let file = try? FileHandle(forReadingFrom: url) else { return nil }
        defer { try? file.close() }
        var hasher = SHA256()
        do {
            while let chunk = try file.read(upToCount: 1_048_576), !chunk.isEmpty {
                hasher.update(data: chunk)
            }
            return hasher.finalize().map { String(format: "%02x", $0) }.joined()
        } catch {
            return nil
        }
    }

    func clearVisibleEntries() {
        entries.removeAll()
    }

    private func classify(_ lines: [String]) -> [(category: String, count: Int, example: String)] {
        let rules: [(String, (String) -> Bool)] = [
            ("NATIVE_CRASH", { $0.contains("FATAL signal") || $0.contains("SIGSEGV") || $0.contains("SIGABRT") || $0.contains("SIGBUS") || $0.contains("SIGILL") || $0.contains("SIGFPE") }),
            ("JAVA_UNCAUGHT_EXCEPTION", { $0.localizedCaseInsensitiveContains("uncaught exception") }),
            ("UNSUPPORTED_SYSCALL", { $0.localizedCaseInsensitiveContains("system call") && ($0.localizedCaseInsensitiveContains("not provided") || $0.localizedCaseInsensitiveContains("ENOSYS")) }),
            ("UNRESOLVED_NATIVE_IMPORT", { $0.localizedCaseInsensitiveContains("unresolved import") }),
            ("RELOCATION_FAILURE", { $0.localizedCaseInsensitiveContains("relocation") && ($0.localizedCaseInsensitiveContains("failed") || $0.localizedCaseInsensitiveContains("unresolved")) }),
            ("NETWORK_TELEMETRY_FAILURE", { $0.localizedCaseInsensitiveContains("firebaselogging") || ($0.localizedCaseInsensitiveContains("connectexception") && $0.localizedCaseInsensitiveContains("443")) }),
            ("DEX_REGISTER_LAYOUT_FAILURE", { $0.localizedCaseInsensitiveContains("DEX_METHOD_REGISTER_LAYOUT_REJECTED") || ($0.localizedCaseInsensitiveContains("register layout") && ($0.localizedCaseInsensitiveContains("rejected") || $0.localizedCaseInsensitiveContains("invalid"))) }),
            ("DEX_INVOKE_COMPATIBILITY_FAILURE", { $0.localizedCaseInsensitiveContains("INVOKE_KIND_MISMATCH") || $0.localizedCaseInsensitiveContains("invoke-kind mismatch") || $0.localizedCaseInsensitiveContains("static/instance mismatch") }),
            ("CLASS_LINKAGE_FAILURE", { $0.localizedCaseInsensitiveContains("class not found") || $0.localizedCaseInsensitiveContains("class resolution failed") || $0.localizedCaseInsensitiveContains("unlinked class") }),
            ("RUNTIME_INTERPRETER_FAILURE", { $0.localizedCaseInsensitiveContains("unsupported opcode") || $0.localizedCaseInsensitiveContains("interpreter fault") }),
            ("OUT_OF_MEMORY_EVIDENCE", { $0.localizedCaseInsensitiveContains("out of memory") || $0.localizedCaseInsensitiveContains("jetsam") || $0.localizedCaseInsensitiveContains("allocation failed") }),
            ("GUEST_HANG_OR_ANR_EVIDENCE", { ($0.localizedCaseInsensitiveContains("anr") || $0.localizedCaseInsensitiveContains("watchdog")) && ($0.localizedCaseInsensitiveContains("timeout") || $0.localizedCaseInsensitiveContains("blocked") || $0.localizedCaseInsensitiveContains("hang") || $0.localizedCaseInsensitiveContains("dispatch")) }),
            ("MISSING_ANDROID_API_OR_CLASS", { $0.localizedCaseInsensitiveContains("missing_api") || $0.localizedCaseInsensitiveContains("unresolved method") }),
            ("DEX_OR_INTERPRETER_FAILURE", { $0.localizedCaseInsensitiveContains("instruction budget") || $0.localizedCaseInsensitiveContains("verifier") }),
            ("PACKAGE_COMPONENT_FAILURE", { $0.localizedCaseInsensitiveContains("split apk") && ($0.localizedCaseInsensitiveContains("failed") || $0.localizedCaseInsensitiveContains("missing") || $0.localizedCaseInsensitiveContains("mismatch") || $0.localizedCaseInsensitiveContains("could not open")) }),
            ("RESOURCE_OR_ASSET_FAILURE", { ($0.localizedCaseInsensitiveContains("resource") || $0.localizedCaseInsensitiveContains("asset")) && ($0.localizedCaseInsensitiveContains("not found") || $0.localizedCaseInsensitiveContains("lookup failed") || $0.localizedCaseInsensitiveContains("load failed")) }),
            ("GRAPHICS_STARTUP_NOT_READY", { $0.localizedCaseInsensitiveContains("framebuffer") && ($0.localizedCaseInsensitiveContains("not ready") || $0.localizedCaseInsensitiveContains("unavailable")) }),
            ("INPUT_DISPATCH_FAILURE", { ($0.localizedCaseInsensitiveContains("touch") || $0.localizedCaseInsensitiveContains("input")) && ($0.localizedCaseInsensitiveContains("dispatch failed") || $0.localizedCaseInsensitiveContains("pump failed") || $0.localizedCaseInsensitiveContains("not delivered")) }),
            ("JNI_BRIDGE_FAILURE", { $0.localizedCaseInsensitiveContains("jni") && ($0.localizedCaseInsensitiveContains("failed") || $0.localizedCaseInsensitiveContains("exception") || $0.localizedCaseInsensitiveContains("unresolved")) }),
            ("NATIVE_DEPENDENCY_FAILURE", { $0.localizedCaseInsensitiveContains("dt_needed") || $0.localizedCaseInsensitiveContains("unresolved dependency") || $0.localizedCaseInsensitiveContains("native library load failed") }),
            ("GRAPHICS_OR_RENDERING", { ($0.localizedCaseInsensitiveContains("egl") || $0.localizedCaseInsensitiveContains("gles") || $0.localizedCaseInsensitiveContains("surface")) && ($0.localizedCaseInsensitiveContains("failed") || $0.localizedCaseInsensitiveContains("unsupported")) }),
            ("INPUT_OR_LIFECYCLE_FAILURE", { ($0.localizedCaseInsensitiveContains("touch") || $0.localizedCaseInsensitiveContains("activity") || $0.localizedCaseInsensitiveContains("lifecycle")) && ($0.localizedCaseInsensitiveContains("failed") || $0.localizedCaseInsensitiveContains("exception")) })
        ]
        var output: [(String, Int, String)] = []
        for (category, matches) in rules {
            let found = lines.filter(matches)
            if let first = found.first {
                output.append((category, found.count, String(first.prefix(320))))
            }
        }
        return output
    }

    private func detectUncleanPreviousSession() {
        guard fileManager.fileExists(atPath: markerURL.path),
              let data = try? Data(contentsOf: markerURL),
              let marker = try? JSONSerialization.jsonObject(with: data) as? [String: String] else { return }

        let apk = marker["apk"] ?? "unknown APK"
        let started = marker["started_at"] ?? "unknown"
        let sessionPath = marker["session_log_path"] ?? ""
        let apkPath = marker["apk_path"] ?? ""
        let packageFormat = marker["package_format"] ?? "APK"
        let splitPaths = (marker["split_paths"] ?? "").components(separatedBy: .newlines).filter { !$0.isEmpty }
        if let sessionID = marker["session_id"] { self.sessionID = sessionID }
        if let parsedStart = ISO8601DateFormatter().date(from: started) { sessionStartedAt = parsedStart }
        if !sessionPath.isEmpty {
            lastSessionFileURL = URL(fileURLWithPath: sessionPath)
        }
        currentAPK = apk
        lastSessionAPKName = apk

        let warning = "Previous session did not write a clean end marker (APK: \(apk), started: \(started)). Cause is unknown; this is not proof of a crash or jetsam."
        recoveryAvailable = true
        recoveredAPKName = apk
        recoveryStartedAt = started
        recoveryReason = "Previous process ended without a clean session marker. iOS did not provide a confirmed termination reason."
        record(.warning, stage: "SESSION", code: "POSSIBLE_PREVIOUS_RUN_TERMINATION", warning)

        // Generate a recovery report immediately, before a new APK launch can rotate or
        // replace the session context. The original session log remains the evidence source.
        let previousRunEvidence = """
        [CRASH RECOVERY] \(warning)
        [CRASH RECOVERY] iOS did not provide a confirmed termination reason to this process.
        [CRASH RECOVERY] Treat this as an unclean end marker, not proof of a native crash or jetsam.
        """
        let apkURL = URL(fileURLWithPath: apkPath.isEmpty ? documentsURL.path : apkPath)
        _ = exportSessionReport(
            apkName: apk,
            apkURL: apkURL,
            status: "Previous process ended without a clean session marker; cause unknown",
            rawLog: previousRunEvidence,
            packageFormat: packageFormat,
            splitCount: splitPaths.count,
            splitAPKURLs: splitPaths.map { URL(fileURLWithPath: $0) }
        )
        try? fileManager.removeItem(at: markerURL)
    }

    func recoveryLogText() -> String {
        flush()
        let urls = [lastSessionFileURL, latestDiagnosticReportURL(apkName: recoveredAPKName), Optional(logFileURL)].compactMap { $0 }
        var sections: [String] = []
        for url in urls {
            guard let value = try? String(contentsOf: url, encoding: .utf8), !value.isEmpty else { continue }
            sections.append("===== \(url.lastPathComponent) =====\n\(value)")
        }
        return sections.isEmpty ? "No persisted recovery log was available." : sections.joined(separator: "\n\n")
    }

    func dismissRecovery() {
        recoveryAvailable = false
    }

    /// Reset rolling host logs for a new run while preserving the last completed
    /// session and report until the user has had a chance to export them.
    private func resetStoredDiagnosticsForLatestSession() {
        flush()
        try? handle?.close()
        try? structuredHandle?.close()
        handle = nil
        structuredHandle = nil
        try? fileManager.removeItem(at: logFileURL)
        try? fileManager.removeItem(at: structuredLogFileURL)
        // Keep per-session logs and complete reports. A new launch must not erase
        // evidence from the previous run before it can be shared or diagnosed.
        pendingText.removeAll(keepingCapacity: true)
        pendingStructured.removeAll(keepingCapacity: true)
        pendingSession.removeAll(keepingCapacity: true)
        entries.removeAll(keepingCapacity: true)
        issueCount = 0
        openLog()
    }

    private func rotateLogIfNeeded(_ url: URL) {
        guard let attributes = try? fileManager.attributesOfItem(atPath: url.path),
              let size = attributes[.size] as? NSNumber,
              size.int64Value > 8 * 1024 * 1024 else { return }
        // Never create timestamped diagnostic archives: the app keeps a single
        // rolling log and the exported one-shot report for the latest launch.
        do {
            let file = try FileHandle(forWritingTo: url)
            try file.truncate(atOffset: 0)
            try file.close()
        } catch {
            logger.error("Could not reset oversized diagnostics file: \(error.localizedDescription, privacy: .public)")
        }
    }

    private func openLog() {
        rotateLogIfNeeded(logFileURL)
        rotateLogIfNeeded(structuredLogFileURL)
        let url = logFileURL
        if !fileManager.fileExists(atPath: url.path) {
            fileManager.createFile(atPath: url.path, contents: nil)
        }
        do {
            handle = try FileHandle(forWritingTo: url)
            try handle?.seekToEnd()
            if !fileManager.fileExists(atPath: structuredLogFileURL.path) {
                _ = fileManager.createFile(atPath: structuredLogFileURL.path, contents: nil)
            }
            structuredHandle = try FileHandle(forWritingTo: structuredLogFileURL)
            try structuredHandle?.seekToEnd()
        } catch {
            logger.error("Could not open diagnostics file: \(error.localizedDescription, privacy: .public)")
        }
    }
}
