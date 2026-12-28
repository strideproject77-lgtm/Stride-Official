import Foundation
import ZIPFoundation
import StrideDexFFI
import UIKit

/// The execution boundary connecting iOS application requests to the ART managed runtime.
protocol AndroidExecutionBackend {
    func launch(packageAt url: URL, displayWidth: Int, displayHeight: Int, executionMode: StrideExecutionMode, jitAvailable: Bool, allowJitlessFallback: Bool, onLog: @escaping (String) -> Void) async throws -> APKExecutionResult
}

enum RuntimeAvailability: Equatable {
    case unavailable(reason: String)
    case available(version: String)
}

struct RuntimeCapabilityReport {
    let availability: RuntimeAvailability
    let supportedABIs: [String]
    let supportedAndroidAPIs: ClosedRange<Int>?
}

struct GuestFrameUpdate {
    let status: Int32
    let delivered: UInt32
    let touchMilliseconds: Float?
    let frameCount: UInt64
    let fps: Float?
    let pumpMilliseconds: Float
    let framebufferCopyMilliseconds: Float
    let totalMilliseconds: Float
    let framebuffer: (data: Data, width: Int, height: Int)?
}

/// Keeps process-wide host devices alive while at least one guest owns them.
/// The Rust audio and sensor FFI endpoints are process-global, so one guest closing
/// must never stop devices still needed by another retained guest.
private enum GuestHostResourceCoordinator {
    private static let lock = NSLock()
    private static var activeLeases = 0

    static func acquire() -> GuestHostResourceLease {
        lock.lock()
        defer { lock.unlock() }
        if activeLeases == 0 {
            GuestSensorFeed.shared.start()
            GuestAudioOutput.shared.start()
        }
        activeLeases += 1
        return GuestHostResourceLease()
    }

    static func release() {
        lock.lock()
        defer { lock.unlock() }
        guard activeLeases > 0 else { return }
        activeLeases -= 1
        if activeLeases == 0 {
            GuestSensorFeed.shared.stop()
            GuestAudioOutput.shared.stop()
        }
    }
}

final class GuestHostResourceLease: @unchecked Sendable {
    private let lock = NSLock()
    private var isReleased = false

    func release() {
        lock.lock()
        guard !isReleased else { lock.unlock(); return }
        isReleased = true
        lock.unlock()
        GuestHostResourceCoordinator.release()
    }

    deinit { release() }
}

/// Owns the Rust runtime beyond the one-shot launch call. The handle is
/// released only when the user closes the app session or the result is discarded.
final class APKRuntimeSession: @unchecked Sendable {
    private let lock = NSLock()
    private let workerQueue = DispatchQueue(label: "com.strideproject.stride.guest-runtime", qos: .userInteractive)
    private var runtime: OpaquePointer?
    private var hostResourceLease: GuestHostResourceLease?
    private var lastCopiedGuestFrameCount: UInt64 = 0

    init(runtime: OpaquePointer, hostResourceLease: GuestHostResourceLease) {
        self.runtime = runtime
        self.hostResourceLease = hostResourceLease
    }

    func dispatchTouch(action: Int32, x: Float, y: Float) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        guard let runtime else { return false }
        return stride_runtime_dispatch_touch(runtime, action, x, y) == 0
    }

    /// Enqueues guest input away from the main thread. The serial queue preserves
    /// touch ordering relative to frame pumps and framebuffer reads.
    func dispatchTouchAsync(action: Int32, x: Float, y: Float, completion: @escaping (Bool) -> Void) {
        workerQueue.async {
            let accepted = self.dispatchTouch(action: action, x: x, y: y)
            DispatchQueue.main.async { completion(accepted) }
        }
    }

    /// Copies the initial surface on the same serial worker used by later frames.
    func copyFramebufferAsync(completion: @escaping ((data: Data, width: Int, height: Int)?) -> Void) {
        workerQueue.async {
            let frame = self.copyFramebuffer()
            if frame != nil { self.lastCopiedGuestFrameCount = self.guestFrameStats().count }
            DispatchQueue.main.async { completion(frame) }
        }
    }

    /// Runs guest interpreter work and any required pixel copy off the UI thread.
    func pumpGuestFrame(completion: @escaping (GuestFrameUpdate) -> Void) {
        workerQueue.async {
            let totalStarted = CACurrentMediaTime()
            let pumpStarted = CACurrentMediaTime()
            let pump = self.pumpGuestEvents()
            let pumpMilliseconds = Float((CACurrentMediaTime() - pumpStarted) * 1_000)
            let frames = self.guestFrameStats()

            // A framebuffer is dirty only after the guest successfully presents a
            // new frame. Copying on every touch (including MOVE) needlessly moves
            // 8+ MiB through the host queue; even-count throttling also delayed
            // odd-numbered state changes. Copy each newly presented frame once.
            let shouldCopy = frames.count > self.lastCopiedGuestFrameCount
            let copyStarted = CACurrentMediaTime()
            let frame = shouldCopy ? self.copyFramebuffer() : nil
            let framebufferCopyMilliseconds = Float((CACurrentMediaTime() - copyStarted) * 1_000)
            if frame != nil { self.lastCopiedGuestFrameCount = frames.count }

            let update = GuestFrameUpdate(
                status: pump.status,
                delivered: pump.delivered,
                touchMilliseconds: pump.touchMilliseconds,
                frameCount: frames.count,
                fps: frames.fps,
                pumpMilliseconds: pumpMilliseconds,
                framebufferCopyMilliseconds: framebufferCopyMilliseconds,
                totalMilliseconds: Float((CACurrentMediaTime() - totalStarted) * 1_000),
                framebuffer: frame
            )
            DispatchQueue.main.async { completion(update) }
        }
    }

    func setFocusedGuestTextAsync(_ text: String, completion: @escaping (Int32) -> Void) {
        workerQueue.async {
            let status = self.setFocusedGuestText(text)
            DispatchQueue.main.async { completion(status) }
        }
    }

    func setFocusedGuestText(_ text: String) -> Int32 {
        lock.lock()
        defer { lock.unlock() }
        guard let runtime else { return 1 }
        let bytes = Array(text.utf8)
        return bytes.withUnsafeBufferPointer { buffer in
            stride_runtime_set_focused_text(runtime, buffer.baseAddress, buffer.count)
        }
    }

    func pumpGuestEvents(maxEvents: UInt32 = 32, instructionBudget: Int = 50_000) -> (status: Int32, delivered: UInt32, touchMilliseconds: Float?) {
        lock.lock()
        defer { lock.unlock() }
        guard let runtime else { return (1, 0, nil) }
        var delivered: UInt32 = 0
        let status = stride_runtime_pump_guest_events(runtime, maxEvents, instructionBudget, &delivered)
        guard status == 0 else { return (status, delivered, nil) }
        let measured = stride_runtime_last_touch_processing_ms(runtime)
        return (status, delivered, measured >= 0 ? measured : nil)
    }

    /// Exports the live Rust diagnostic timeline after guest input has been pumped.
    /// Launch-time diagnostics alone cannot show callbacks that happen later.
    func diagnosticsSnapshot() -> String? {
        lock.lock()
        defer { lock.unlock() }
        guard let runtime else { return nil }
        let required = stride_runtime_diagnostics_export(runtime, nil, 0)
        guard required > 1, required <= 8 * 1_048_576 else { return nil }
        var buffer = [CChar](repeating: 0, count: Int(required))
        let written = buffer.withUnsafeMutableBufferPointer { storage in
            stride_runtime_diagnostics_export(runtime, storage.baseAddress, storage.count)
        }
        guard written > 1 else { return nil }
        return String(cString: buffer)
    }

    func diagnosticsSnapshotAsync(completion: @escaping (String?) -> Void) {
        workerQueue.async {
            let snapshot = self.diagnosticsSnapshot()
            DispatchQueue.main.async { completion(snapshot) }
        }
    }

    func guestFrameStats() -> (count: UInt64, fps: Float?) {
        lock.lock()
        defer { lock.unlock() }
        guard let runtime else { return (0, nil) }
        let count = stride_runtime_guest_frame_count(runtime)
        let measured = stride_runtime_guest_fps(runtime)
        return (count, measured >= 0 ? measured : nil)
    }

    func copyFramebuffer() -> (data: Data, width: Int, height: Int)? {
        lock.lock();defer{lock.unlock()}
        guard let runtime else{return nil}
        var width:UInt32=0;var height:UInt32=0
        guard stride_runtime_copy_framebuffer(runtime,&width,&height,nil,0)==3,width>0,height>0 else{return nil}
        let count=Int(width)*Int(height);guard count>0,count<=16_777_216 else{return nil}
        let pixels=UnsafeMutablePointer<UInt32>.allocate(capacity:count)
        guard stride_runtime_copy_framebuffer(runtime,&width,&height,pixels,count)==0 else{
            pixels.deallocate()
            return nil
        }
        // bytesNoCopy hands the buffer to Data directly: one copy per presented
        // guest frame instead of two (surface -> buffer -> Data). The custom
        // deallocator releases with the same allocator that created the buffer.
        return(Data(bytesNoCopy:pixels,count:count*MemoryLayout<UInt32>.size,deallocator:.custom{pointer,_ in
            pointer.deallocate()
        }),Int(width),Int(height))
    }
    func recordFrame(durationMilliseconds: Float) -> Float {
        lock.lock()
        defer { lock.unlock() }
        guard let runtime else { return 0 }
        return stride_runtime_record_frame(runtime, durationMilliseconds)
    }

    func close() {
        lock.lock()
        defer { lock.unlock() }
        guard let runtime else { return }
        self.runtime = nil
        stride_runtime_destroy(runtime)
        hostResourceLease?.release()
        hostResourceLease = nil
    }

    deinit {
        close()
    }
}

/// Drives the guest input queue from the iOS display cadence. It is deliberately
/// separate from the runtime session so Close can stop callbacks before freeing
/// the Rust handle.
@MainActor
final class GuestFrameScheduler {
    private var displayLink: CADisplayLink?
    private var previousTimestamp: CFTimeInterval?
    private var minimumFrameInterval: CFTimeInterval = 1.0 / 60.0
    private let onFrame: (Float) -> Void

    init(onFrame: @escaping (Float) -> Void) {
        self.onFrame = onFrame
    }

    func start() {
        guard displayLink == nil else { return }
        let link = CADisplayLink(target: self, selector: #selector(tick(_:)))
        link.preferredFramesPerSecond = 60
        link.add(to: .main, forMode: .common)
        displayLink = link
    }

    func stop() {
        displayLink?.invalidate()
        displayLink = nil
        previousTimestamp = nil
    }

    @objc private func tick(_ link: CADisplayLink) {
        // A ProMotion display can report 120 Hz ticks; never run the guest pump
        // faster than the 60 Hz target the runtime budgets for (16.7 ms).
        if let previousTimestamp,
           link.timestamp - previousTimestamp < 1.0 / 60.0 - 0.0005 {
            return
        }
        let duration: CFTimeInterval
        if let previousTimestamp {
            duration = max(0.001, link.timestamp - previousTimestamp)
        } else {
            duration = max(0.001, link.duration)
        }
        previousTimestamp = link.timestamp
        let callbackStarted = CACurrentMediaTime()
        onFrame(Float(duration * 1_000))
        let callbackCost = CACurrentMediaTime() - callbackStarted
        // Aim for the device's 60 Hz display cadence. Only the synchronous slice of
        // onFrame counts: the guest pump itself runs on the serial worker queue,
        // so an in-flight pump must never force a 30 Hz backoff.
        minimumFrameInterval = callbackCost > (1.0 / 60.0) ? (1.0 / 30.0) : (1.0 / 60.0)
    }
}

struct APKExecutionResult {
    let statusCode: Int32
    let totalClassesLoaded: UInt32
    let instructionsExecuted: UInt32
    let lifecycleState: String
    let missingApisCount: UInt32
    let averageFps: Float
    let heapAllocatedBytes: UInt32
    let screenOrientation: Int32
    let session: APKRuntimeSession
}

enum RuntimeExecutionError: LocalizedError {
    case unreadableArchive
    case missingManifest
    case missingDex
    case dexLoadFailed(index: Int, status: Int32, detail: String?)
    case nativeLibraryLoadFailed(name: String, status: Int32)
    case runtimeInitializationFailed
    case uncaughtException(String)
    case activityNotFound(String)
    case manifestError(String)

    var errorDescription: String? {
        switch self {
        case .unreadableArchive:
            return "Cannot open APK archive for execution."
        case .missingManifest:
            return "APK is missing AndroidManifest.xml."
        case .missingDex:
            return "APK does not contain a DEX executable."
        case .dexLoadFailed(let index, let status, let detail):
            let reason = detail?.isEmpty == false ? detail! : "Runtime did not provide a detailed diagnostic."
            return "Failed to load DEX file #\(index + 1) (runtime status \(status)): \(reason)"
        case .nativeLibraryLoadFailed(let name, let status):
            return "Failed to load native library \(name) (runtime status \(status))."
        case .runtimeInitializationFailed:
            return "Failed to initialize the ART runtime engine."
        case .uncaughtException(let detail):
            return "Android application crashed with uncaught exception: \(detail)"
        case .activityNotFound(let detail):
            return "Main launcher activity could not be resolved: \(detail)"
        case .manifestError(let detail):
            return "Android manifest parsing error: \(detail)"
        }
    }
}

/// Real ART-compatible managed execution backend for Android applications on iOS.
struct StrideArtExecutionBackend: AndroidExecutionBackend {
    let capabilityReport = RuntimeCapabilityReport(
        availability: .available(version: "ART-Compat-2.0"),
        supportedABIs: ["arm64-v8a"],
        supportedAndroidAPIs: 21...34
    )

    func launch(packageAt url: URL, displayWidth: Int, displayHeight: Int, executionMode: StrideExecutionMode = .jitless, jitAvailable: Bool = false, allowJitlessFallback: Bool = false, onLog: @escaping (String) -> Void = { _ in }) async throws -> APKExecutionResult {
        try Task.checkCancellation()
        onLog("[INFO] Launch requested for \(url.lastPathComponent)")
        onLog("[INFO] Opening APK archive")
        guard let archive = Archive(url: url, accessMode: .read) else {
            onLog("[ERROR] Cannot open APK archive for execution")
            throw RuntimeExecutionError.unreadableArchive
        }

        var manifestData = Data()
        var dexDataList: [(source: String, path: String, data: Data)] = []
        var soDataList: [(source: String, name: String, data: Data)] = []
        var assetDataList: [(source: String, path: String, data: Data)] = []
        var assetTotalBytes = 0
        let maxPackageAssetBytes = 256 * 1024 * 1024
        let maxSingleAssetBytes = 64 * 1024 * 1024
        let maxPackageAssetCount = 20_000
        var resourceTableData: [(source: String, data: Data)] = []
        var splitManifestData: [(source: String, data: Data)] = []

        // XAPK/APKS/APKM imports are normalized to <package>/base.apk and
        // <package>/components/*.apk. Read the base first, then each retained split.
        var packageArchives: [Archive] = [archive]
        var packageArchiveNames = [url.lastPathComponent]
        let componentsURL = url.deletingLastPathComponent().appendingPathComponent("components", isDirectory: true)
        let componentIndexURL = url.deletingLastPathComponent().appendingPathComponent("components.json")
        let splitSelection: AndroidSplitSelection?
        if FileManager.default.fileExists(atPath: componentIndexURL.path) {
            do {
                let data = try Data(contentsOf: componentIndexURL)
                let components = try JSONDecoder().decode([AndroidPackageComponent].self, from: data)
                let profile = AndroidSplitDeviceProfile.current()
                let selection = try AndroidSplitSelector().select(components: components, profile: profile)
                splitSelection = selection
                for line in selection.logLines { onLog(line) }
                onLog("[SPLIT] Profile ABI=\(profile.supportedABIs.joined(separator: ",")) density=\(profile.densityDPI)dpi locale=\(profile.languageTags.joined(separator: ","))")
                onLog("[SPLIT] Selected \(selection.selected.count)/\(components.count) components")
            } catch {
                onLog("[ERROR] Split index/selection failed: \(error.localizedDescription)")
                throw RuntimeExecutionError.manifestError("Android split selection failed: \(error.localizedDescription)")
            }
        } else {
            splitSelection = nil
            onLog("[WARN] components.json missing; legacy package uses all-splits fallback")
        }
        let selectedPaths = splitSelection?.selectedArchivePaths
        let splitURLs: [URL] = {
            guard let enumerator = FileManager.default.enumerator(
                at: componentsURL,
                includingPropertiesForKeys: [.isRegularFileKey],
                options: [.skipsHiddenFiles]
            ) else { return [] }
            var found: [URL] = []
            for case let candidate as URL in enumerator where candidate.pathExtension.lowercased() == "apk" {
                let regular = (try? candidate.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile) ?? false
                guard regular else { continue }
                let relative = candidate.path.replacingOccurrences(of: componentsURL.path + "/", with: "")
                if let selectedPaths, !selectedPaths.contains(relative) {
                    onLog("[SPLIT] Skip incompatible component archive: \(relative)")
                    continue
                }
                found.append(candidate)
            }
            return found.sorted {
                let left = $0.path.replacingOccurrences(of: componentsURL.path + "/", with: "")
                let right = $1.path.replacingOccurrences(of: componentsURL.path + "/", with: "")
                return left.localizedStandardCompare(right) == .orderedAscending
            }
        }()
        if let splitSelection {
            let expected = Set(splitSelection.selected.filter { !$0.isBase }.map(\.archivePath))
            let actual = Set(splitURLs.map { $0.path.replacingOccurrences(of: componentsURL.path + "/", with: "") })
            let missing = expected.subtracting(actual)
            guard missing.isEmpty else {
                throw RuntimeExecutionError.manifestError("Selected split archives are missing: \(missing.sorted().joined(separator: ", "))")
            }
        }
        for splitURL in splitURLs {
            try Task.checkCancellation()
            if let splitArchive = Archive(url: splitURL, accessMode: .read) {
                packageArchives.append(splitArchive)
                let relativePath = splitURL.path.replacingOccurrences(of: componentsURL.path + "/", with: "")
                packageArchiveNames.append(relativePath)
            } else {
                onLog("[ERROR] Could not open preserved split APK: \(splitURL.lastPathComponent); refusing partial package execution")
                throw RuntimeExecutionError.unreadableArchive
            }
        }
        onLog("[INFO] Package components discovered: \(packageArchives.count) APK(s), \(max(0, packageArchives.count - 1)) split(s)")

        for (archiveIndex, packageArchive) in packageArchives.enumerated() {
            try Task.checkCancellation()
            for entry in packageArchive {
                try Task.checkCancellation()
                if entry.path == "resources.arsc" {
                    var table = Data()
                    _ = try packageArchive.extract(entry) { chunk in table.append(chunk) }
                    let sourceName = packageArchiveNames.indices.contains(archiveIndex)
                        ? packageArchiveNames[archiveIndex]
                        : "package-component-\(archiveIndex)"
                    resourceTableData.append((source: sourceName, data: table))
                } else if entry.path == "AndroidManifest.xml" {
                    if archiveIndex == 0 && manifestData.isEmpty {
                        _ = try packageArchive.extract(entry) { chunk in manifestData.append(chunk) }
                    } else if archiveIndex > 0 {
                        var splitManifest = Data()
                        _ = try packageArchive.extract(entry) { chunk in splitManifest.append(chunk) }
                        let sourceName = packageArchiveNames.indices.contains(archiveIndex)
                            ? packageArchiveNames[archiveIndex]
                            : "package-component-\(archiveIndex)"
                        splitManifestData.append((source: sourceName, data: splitManifest))
                    }
                } else if entry.path == "classes.dex" || entry.path.range(of: #"^classes[0-9]+\.dex$"#, options: .regularExpression) != nil {
                    var dex = Data()
                    _ = try packageArchive.extract(entry) { chunk in dex.append(chunk) }
                    let sourceName = packageArchiveNames.indices.contains(archiveIndex)
                        ? packageArchiveNames[archiveIndex]
                        : "package-component-\(archiveIndex)"
                    dexDataList.append((source: sourceName, path: entry.path, data: dex))
                } else if (entry.path.hasPrefix("assets/") && entry.path.count > "assets/".count)
                    || (entry.path.hasPrefix("res/drawable") && entry.path.hasSuffix(".xml")) {
                    let isDrawableResourceXML = entry.path.hasPrefix("res/drawable") && entry.path.hasSuffix(".xml")
                    let declaredSize = Int(entry.uncompressedSize)
                    guard assetDataList.count < maxPackageAssetCount,
                          declaredSize >= 0,
                          declaredSize <= maxSingleAssetBytes,
                          declaredSize <= maxPackageAssetBytes - assetTotalBytes else {
                        onLog("[WARN] Skipping oversized or excess package asset: \(entry.path)")
                        continue
                    }
                    var asset = Data()
                    _ = try packageArchive.extract(entry) { chunk in asset.append(chunk) }
                    guard asset.count <= maxSingleAssetBytes,
                          asset.count <= maxPackageAssetBytes - assetTotalBytes else {
                        onLog("[WARN] Extracted package asset exceeded memory budget: \(entry.path)")
                        continue
                    }
                    let relativeAssetPath = isDrawableResourceXML
                        ? entry.path
                        : String(entry.path.dropFirst("assets/".count))
                    let sourceName = packageArchiveNames.indices.contains(archiveIndex)
                        ? packageArchiveNames[archiveIndex]
                        : "package-component-\(archiveIndex)"
                    assetTotalBytes += asset.count
                    assetDataList.append((source: sourceName, path: relativeAssetPath, data: asset))
                } else if entry.path.hasPrefix("lib/arm64-v8a/") && entry.path.hasSuffix(".so") {
                    var so = Data()
                    _ = try packageArchive.extract(entry) { chunk in so.append(chunk) }
                    let name = URL(fileURLWithPath: entry.path).lastPathComponent
                    let sourceName = packageArchiveNames.indices.contains(archiveIndex)
                        ? packageArchiveNames[archiveIndex]
                        : "package-component-\(archiveIndex)"
                    soDataList.append((source: sourceName, name: name, data: so))
                } else if entry.path.hasPrefix("lib/") && entry.path.hasSuffix(".so") {
                    onLog("[WARN] Skipping native library for non-selected ABI: \(entry.path)")
                }
            }
        }

        onLog("[INFO] Archive scan complete: manifest=\(!manifestData.isEmpty), manifest_bytes=\(manifestData.count), DEX=\(dexDataList.count), native libraries=\(soDataList.count), assets=\(assetDataList.count) (\(assetTotalBytes) bytes), APK components=\(packageArchives.count)")
        guard !manifestData.isEmpty else {
            onLog("[ERROR] AndroidManifest.xml is absent or empty")
            throw RuntimeExecutionError.missingManifest
        }

        try Task.checkCancellation()
        var packageName = url.deletingPathExtension().lastPathComponent
        var packageNameBuffer = [CChar](repeating: 0, count: 512)
        let packageNameLength = manifestData.withUnsafeBytes { manifestBuffer -> Int in
            guard let manifestBytes = manifestBuffer.baseAddress?.assumingMemoryBound(to: UInt8.self) else { return 0 }
            return packageNameBuffer.withUnsafeMutableBufferPointer { output in
                Int(stride_manifest_package_name(
                    manifestBytes, manifestBuffer.count, output.baseAddress, output.count
                ))
            }
        }
        if packageNameLength > 1, packageNameLength <= packageNameBuffer.count {
            let parsedPackageName = String(cString: packageNameBuffer)
            if !parsedPackageName.isEmpty {
                packageName = parsedPackageName
                onLog("[INFO] Android package identity: \(parsedPackageName)")
            }
        } else {
            onLog("[WARN] Could not resolve package identity from manifest; using archive fallback")
        }
        // A split APK is part of the base package only when its manifest identity
        // matches. Never feed DEX/native code from an unrelated or accidentally
        // mixed archive into this package's runtime.
        for splitManifest in splitManifestData {
            var splitPackageNameBuffer = [CChar](repeating: 0, count: 512)
            let splitPackageNameLength = splitManifest.data.withUnsafeBytes { manifestBuffer -> Int in
                guard let manifestBytes = manifestBuffer.baseAddress?.assumingMemoryBound(to: UInt8.self) else { return 0 }
                return splitPackageNameBuffer.withUnsafeMutableBufferPointer { output in
                    Int(stride_manifest_package_name(
                        manifestBytes, manifestBuffer.count, output.baseAddress, output.count
                    ))
                }
            }
            guard splitPackageNameLength > 1, splitPackageNameLength <= splitPackageNameBuffer.count else {
                onLog("[ERROR] Could not verify package identity for split \(splitManifest.source)")
                throw RuntimeExecutionError.manifestError("Could not verify package identity for split \(splitManifest.source)")
            }
            let splitPackageName = String(cString: splitPackageNameBuffer)
            guard splitPackageName == packageName else {
                onLog("[ERROR] Split package mismatch: \(splitManifest.source) belongs to \(splitPackageName), expected \(packageName)")
                throw RuntimeExecutionError.manifestError("Split \(splitManifest.source) belongs to \(splitPackageName), expected \(packageName)")
            }
            onLog("[INFO] Split package identity verified: \(splitManifest.source) -> \(splitPackageName)")
        }
        let preferredLanguage = Locale.current.languageCode ?? "en"
        let baseResourceTable = resourceTableData.first(where: { $0.source == url.lastPathComponent })
            ?? resourceTableData.first
        let preferredLocaleTable = resourceTableData.first(where: { $0.source.contains("config.\(preferredLanguage)") })
            ?? resourceTableData.first(where: { $0.source.contains("config.en") })
        let densityTable = resourceTableData.first(where: { $0.source.contains("config.xxhdpi") })
        var resourceTablesToLoad: [(source: String, data: Data)] = []
        for candidate in [baseResourceTable, preferredLocaleTable, densityTable].compactMap({ $0 }) {
            if !resourceTablesToLoad.contains(where: { $0.source == candidate.source }) {
                resourceTablesToLoad.append(candidate)
            }
        }
        let resourceTableBytes = resourceTablesToLoad.reduce(0) { $0 + $1.data.count }
        onLog("[INFO] Selected Android resource tables: \(resourceTablesToLoad.map { $0.source }.joined(separator: ", ")) (\(resourceTableBytes) bytes)")
        onLog("[INFO] Initializing ART-compatible runtime")
        guard let runtime = packageName.withCString({ stride_runtime_create($0) }) else {
            onLog("[FATAL] Rust runtime creation returned null")
            throw RuntimeExecutionError.runtimeInitializationFailed
        }
        // Host devices are process-wide FFI endpoints. A lease keeps them alive
        // until this guest closes, without allowing one session to stop another's I/O.
        let hostResourceLease = GuestHostResourceCoordinator.acquire()
        var runtimeOwnershipTransferred = false
        var hostResourcesTransferred = false
        defer {
            if !runtimeOwnershipTransferred {
                stride_runtime_destroy(runtime)
            }
            if !hostResourcesTransferred {
                hostResourceLease.release()
            }
        }
        // One runtime serves both modes; only native ARM64 execution differs. The JIT capability
        // comes from the host probe, never from an assumption.
        _ = stride_runtime_set_jit_available(runtime, jitAvailable ? 1 : 0)
        guard stride_runtime_set_mode(runtime, executionMode.ffiValue, allowJitlessFallback ? 1 : 0) == 0 else {
            onLog("[FATAL] Could not select execution mode \(executionMode.title)")
            throw RuntimeExecutionError.runtimeInitializationFailed
        }
        var modeStatus = StrideModeStatus()
        if stride_runtime_mode_status(runtime, &modeStatus) == 0 {
            let reason = withUnsafePointer(to: &modeStatus.reason) { pointer in
                pointer.withMemoryRebound(to: CChar.self, capacity: 160) { String(cString: $0) }
            }
            let backendName = ["interpreter", "block JIT", "unavailable"][min(Int(modeStatus.native_backend), 2)]
            let effective = modeStatus.effective == 255 ? "none" : (modeStatus.effective == 1 ? "JIT" : "JIT-less")
            onLog("[MODE] effective=\(effective) native=\(backendName) jitAvailable=\(modeStatus.jit_available != 0)" + (reason.isEmpty ? "" : " · \(reason)"))
        }
        let displayStatus = stride_runtime_set_display_size(runtime, UInt32(clamping: displayWidth), UInt32(clamping: displayHeight))
        guard displayStatus == 0 else {
            onLog("[FATAL] Could not configure guest display surface \(displayWidth)x\(displayHeight) (status \(displayStatus))")
            throw RuntimeExecutionError.runtimeInitializationFailed
        }
        onLog("[DISPLAY] Guest Android surface matched host display: \(displayWidth)x\(displayHeight) pixels")
        let appSupport = try FileManager.default.url(
            for: .applicationSupportDirectory,
            in: .userDomainMask,
            appropriateFor: nil,
            create: true
        )
        let packageKey = Data(packageName.utf8).base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
        let packageStorage = appSupport
            .appendingPathComponent("Stride", isDirectory: true)
            .appendingPathComponent("Apps", isDirectory: true)
            .appendingPathComponent(packageKey, isDirectory: true)
            .appendingPathComponent("data", isDirectory: true)
        try FileManager.default.createDirectory(at: packageStorage, withIntermediateDirectories: true)
        let storageStatus = packageStorage.path.withCString { stride_runtime_set_storage_dir(runtime, $0) }
        guard storageStatus >= 0 else {
            onLog("[WARN] SharedPreferences storage setup failed for package \(packageName) (status \(storageStatus))")
            throw RuntimeExecutionError.runtimeInitializationFailed
        }
        onLog("[INFO] Package-isolated app data ready: \(packageName) (\(storageStatus) preference file(s) restored)")
        try Task.checkCancellation()
        var registeredAssets = 0
        for index in assetDataList.indices {
            try Task.checkCancellation()
            let asset = assetDataList[index]
            // The runtime keeps its own copy; holding the extracted bytes too
            // doubles hundreds of MB and gets large games jetsammed.
            defer { assetDataList[index].data = Data() }
            let status = asset.path.withCString { pathPointer in
                asset.data.withUnsafeBytes { raw in
                    stride_runtime_add_asset(
                        runtime, pathPointer,
                        raw.baseAddress?.assumingMemoryBound(to: UInt8.self),
                        raw.count
                    )
                }
            }
            if status == 0 {
                registeredAssets += 1
            } else {
                onLog("[WARN] Could not register package file \(asset.source)!\(asset.path) (status \(status))")
            }
            if (index + 1).isMultiple(of: 256) {
                onLog("[INFO] Package asset registration progress: \(index + 1)/\(assetDataList.count)")
            }
        }
        onLog("[INFO] Registered \(registeredAssets)/\(assetDataList.count) package assets for Android AssetManager (\(assetTotalBytes) bytes scanned)")
        for table in resourceTablesToLoad {
            try Task.checkCancellation()
            let resourceStatus = table.data.withUnsafeBytes { raw in
                stride_runtime_load_resource_table(runtime, raw.bindMemory(to: UInt8.self).baseAddress, table.data.count)
            }
            if resourceStatus == 0 {
                onLog("[INFO] Android resource table merged: \(table.source)")
            } else {
                onLog("[WARN] Resource table decode unavailable for \(table.source) (status \(resourceStatus))")
            }
        }
        // Native game packages already carry their own engine assets and native
        // libraries. Eagerly decoding hundreds of Android UI drawable entries before
        // DEX/native initialization delays the actual launch and duplicates work the
        // guest engine performs through AssetManager. Keep this optional predecode for
        // managed-only apps; native/asset-heavy packages proceed directly to DEX load.
        let shouldPredecodeResourceImages = !(soDataList.count > 0 && assetDataList.count > 128)
        if !resourceTablesToLoad.isEmpty && shouldPredecodeResourceImages {
            let fileCount = stride_runtime_resource_file_count(runtime)
            let maxResourceFilesToScan = 1_024
            let maxDecodedResourceImages = 128
            let maxTotalResourceImagePixels = 8_388_608
            let scanCount = min(fileCount, maxResourceFilesToScan)
            var decodedImages = 0
            var decodedImagePixels = 0
            var scannedResourceFiles = 0
            onLog("[INFO] Resource image scan: \(fileCount) entries; bounded to \(scanCount) entries, \(maxDecodedResourceImages) images and \(maxTotalResourceImagePixels) pixels")
            for index in 0..<scanCount {
                try Task.checkCancellation()
                scannedResourceFiles += 1
                if scannedResourceFiles.isMultiple(of: 128) {
                    onLog("[INFO] Resource image scan progress: \(scannedResourceFiles)/\(scanCount)")
                }
                var resourceID: UInt32 = 0
                var pathBuffer = [UInt8](repeating: 0, count: 1024)
                let pathLength = pathBuffer.withUnsafeMutableBufferPointer { buffer in
                    stride_runtime_resource_file_entry(runtime, index, &resourceID, buffer.baseAddress, buffer.count)
                }
                guard pathLength > 1, pathLength <= pathBuffer.count,
                      let path = String(bytes: pathBuffer.prefix(pathLength - 1), encoding: .utf8),
                      let located = packageArchives.lazy.compactMap({ candidate -> (Archive, Entry)? in
                          guard let match = candidate.first(where: { $0.path == path }) else { return nil }
                          return (candidate, match)
                      }).first else { continue }
                let (resourceArchive, entry) = located
                var encoded = Data()
                _ = try resourceArchive.extract(entry) { encoded.append($0) }
                guard let image = UIImage(data: encoded), let cgImage = image.cgImage else { continue }
                let width = cgImage.width, height = cgImage.height
                let pixelCountResult = width.multipliedReportingOverflow(by: height)
                guard width > 0, height > 0, !pixelCountResult.overflow,
                      pixelCountResult.partialValue <= 4_194_304 else { continue }
                let pixelCount = pixelCountResult.partialValue
                guard decodedImages < maxDecodedResourceImages,
                      pixelCount <= maxTotalResourceImagePixels - decodedImagePixels else { continue }
                var rgba = [UInt8](repeating: 0, count: pixelCount * 4)
                let rendered = rgba.withUnsafeMutableBytes { raw -> Bool in
                    guard let context = CGContext(data: raw.baseAddress, width: width, height: height,
                        bitsPerComponent: 8, bytesPerRow: width * 4,
                        space: CGColorSpaceCreateDeviceRGB(),
                        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue | CGBitmapInfo.byteOrder32Big.rawValue) else { return false }
                    context.draw(cgImage, in: CGRect(x: 0, y: 0, width: width, height: height))
                    return true
                }
                guard rendered else { continue }
                var argb = [UInt32](repeating: 0, count: pixelCount)
                for pixel in 0..<pixelCount {
                    let p = pixel * 4
                    argb[pixel] = (UInt32(rgba[p + 3]) << 24) | (UInt32(rgba[p]) << 16) | (UInt32(rgba[p + 1]) << 8) | UInt32(rgba[p + 2])
                }
                let status = argb.withUnsafeBufferPointer { buffer in
                    stride_runtime_set_resource_image(runtime, resourceID, UInt32(width), UInt32(height), buffer.baseAddress, buffer.count)
                }
                if status == 0 {
                    decodedImages += 1
                    decodedImagePixels += pixelCount
                }
            }
            let skippedEntries = fileCount - scanCount
            onLog("[INFO] Decoded \(decodedImages) Android image resources (\(decodedImagePixels) pixels); scanned \(scannedResourceFiles)/\(fileCount), deferred \(skippedEntries) entries")
        } else if !resourceTablesToLoad.isEmpty {
            onLog("[INFO] Deferred eager Android image predecode for native/asset-heavy package (native libraries=\(soDataList.count), assets=\(assetDataList.count)); proceeding to DEX initialization")
        }
        // A manifest without executable DEX code cannot enter the managed runtime.
        guard !dexDataList.isEmpty else {
            onLog("[ERROR] No classes*.dex entries found in APK")
            throw RuntimeExecutionError.missingDex
        }

        // Load every DEX and stop immediately if the runtime rejects one.
        for index in dexDataList.indices {
            try Task.checkCancellation()
            let dexEntry = dexDataList[index]
            defer { dexDataList[index].data = Data() }
            let dex = dexEntry.data
            let dexLabel = "\(dexEntry.source)!\(dexEntry.path)"
            onLog("[INFO] Loading DEX file \(index + 1)/\(dexDataList.count): \(dexLabel) (\(dex.count) bytes)")
            let dexStatus = dex.withUnsafeBytes { rawBuffer -> Int32 in
                guard let ptr = rawBuffer.baseAddress?.assumingMemoryBound(to: UInt8.self) else {
                    return 1
                }
                return stride_runtime_load_dex(runtime, ptr, rawBuffer.count)
            }
            try Task.checkCancellation()
            guard dexStatus == 0 else {
                onLog("[ERROR] DEX \(index + 1) \(dexLabel) load failed with status \(dexStatus)")

                // Rust records the underlying parser/loader error in the runtime's
                // bounded diagnostic timeline. Export it before destroying runtime.
                let required = stride_runtime_diagnostics_export(runtime, nil, 0)
                var report = ""
                if required > 1 {
                    var buffer = [CChar](repeating: 0, count: Int(required))
                    let written = buffer.withUnsafeMutableBufferPointer { storage in
                        stride_runtime_diagnostics_export(runtime, storage.baseAddress, storage.count)
                    }
                    if written > 1 {
                        report = String(cString: buffer)
                        for line in report.components(separatedBy: .newlines) where !line.isEmpty {
                            onLog("[RUNTIME] \(line)")
                        }
                    }
                }
                let detail = report.components(separatedBy: .newlines)
                    .last(where: { $0.contains("DEX load failed") || $0.contains("DEX class inspection failed") })
                    ?? "No detailed DEX diagnostic was recorded."
                throw RuntimeExecutionError.dexLoadFailed(index: index, status: dexStatus, detail: "\(dexLabel): \(detail)")
            }
            onLog("[INFO] DEX file \(index + 1) loaded successfully: \(dexLabel) (\(dex.count) bytes)")
        }

        // Load native shared libraries (.so) into the Bionic/ELF linker
        for index in soDataList.indices {
            try Task.checkCancellation()
            let nativeEntry = soDataList[index]
            defer { soDataList[index].data = Data() }
            let soName = nativeEntry.name
            let soData = nativeEntry.data
            let nativeLabel = "\(nativeEntry.source)!lib/arm64-v8a/\(soName)"
            onLog("[INFO] Loading native library \(nativeLabel) (\(soData.count) bytes)")
            let nativeStatus = soData.withUnsafeBytes { rawBuffer -> Int32 in
                guard let ptr = rawBuffer.baseAddress?.assumingMemoryBound(to: UInt8.self) else {
                    return 1
                }
                return soName.withCString { namePtr in
                    stride_runtime_load_so(runtime, namePtr, ptr, rawBuffer.count)
                }
            }
            try Task.checkCancellation()
            guard nativeStatus == 0 else {
                // Best-effort launch: a failed optional/unsupported .so must not
                // prevent trying the remaining libraries and managed Activity.
                // Apps that require this library may still fail later at the call site.
                onLog("[WARN] Native library \(nativeLabel) could not be materialized (status \(nativeStatus)); continuing best-effort execution")
                continue
            }
            onLog("[INFO] Native ELF image \(nativeLabel) materialized; guest entry points and JNI_OnLoad are not yet executed")
        }
        let unresolvedNativeModules = stride_runtime_finish_native_loading(runtime)
        if unresolvedNativeModules == UInt32.max {
            onLog("[ERROR] Native dependency finalization failed")
        } else if unresolvedNativeModules > 0 {
            onLog("[WARN] Native dependency scan found \(unresolvedNativeModules) module(s) with unloaded DT_NEEDED libraries")
        } else {
            onLog("[INFO] Native dependency scan completed with no unresolved DT_NEEDED entries. Per-library initialization/JNI results are in runtime diagnostics; native method invocation is not yet fully supported.")
        }

        var screenOrientation: Int32 = -1
        let orientationStatus = manifestData.withUnsafeBytes { rawBuffer -> Int32 in
            guard let ptr = rawBuffer.baseAddress?.assumingMemoryBound(to: UInt8.self) else { return 1 }
            return stride_manifest_screen_orientation(ptr, rawBuffer.count, &screenOrientation)
        }
        if orientationStatus == 0 {
            onLog("[INFO] APK launcher screenOrientation enum=\(screenOrientation)")
        } else {
            onLog("[WARN] Could not read APK screenOrientation (status=\(orientationStatus)); using automatic iPhone orientation")
            screenOrientation = -1
        }

        onLog("[INFO] Dispatching launcher Activity; instruction budget=200000")
        var report = StrideLaunchReport()
        let status = manifestData.withUnsafeBytes { rawBuffer -> Int32 in
            guard let ptr = rawBuffer.baseAddress?.assumingMemoryBound(to: UInt8.self) else {
                return 1
            }
            return stride_runtime_launch_apk(runtime, ptr, rawBuffer.count, 200_000, &report)
        }

        // Export the complete Rust-side timeline after every launch attempt,
        // not only when DEX loading fails. This includes missing APIs, lifecycle
        // diagnostics, interpreter faults and bounded-history overflow.
        let diagnosticBytesRequired = stride_runtime_diagnostics_export(runtime, nil, 0)
        if diagnosticBytesRequired > 1 {
            var diagnosticBuffer = [CChar](repeating: 0, count: Int(diagnosticBytesRequired))
            let diagnosticBytesWritten = diagnosticBuffer.withUnsafeMutableBufferPointer { storage in
                stride_runtime_diagnostics_export(runtime, storage.baseAddress, storage.count)
            }
            if diagnosticBytesWritten > 1 {
                let diagnosticReport = String(cString: diagnosticBuffer)
                for line in diagnosticReport.components(separatedBy: .newlines) where !line.isEmpty {
                    onLog("[RUNTIME] \(line)")
                }
            }
        }

        guard status == 0 else {
            onLog("[ERROR] Runtime launch bridge failed with status \(status)")
            throw RuntimeExecutionError.runtimeInitializationFailed
        }

        let lifecycleDescription: String
        switch report.lifecycle_state {
        case 0: lifecycleDescription = "NotStarted"
        case 1: lifecycleDescription = "Created"
        case 2: lifecycleDescription = "Started"
        case 3: lifecycleDescription = "Resumed"
        case 4: lifecycleDescription = "Paused"
        case 5: lifecycleDescription = "Stopped"
        default: lifecycleDescription = "Destroyed"
        }

        let runtimeStatusDescription: String
        switch report.status_code {
        case 0: runtimeStatusDescription = "GuestRuntimeActive"
        case 1: runtimeStatusDescription = "FinishedNormally"
        case 2: runtimeStatusDescription = "UncaughtException"
        case 3: runtimeStatusDescription = "ActivityNotFound"
        case 4: runtimeStatusDescription = "ManifestError"
        case 5: runtimeStatusDescription = "LifecycleReady (guest loop inactive)"
        default: runtimeStatusDescription = "UnknownRuntimeStatus"
        }
        onLog("[INFO] Runtime returned status=\(runtimeStatusDescription)[\(report.status_code)], lifecycle=\(lifecycleDescription), classes=\(report.total_classes_loaded), instructions=\(report.instructions_executed), missing APIs=\(report.missing_apis_count)")
        if report.status_code == 2 {
            onLog("[CRASH] Runtime reported an uncaught Activity lifecycle exception")
            throw RuntimeExecutionError.uncaughtException("Runtime reported uncaught exception during Activity lifecycle")
        } else if report.status_code == 3 {
            onLog("[ERROR] Launcher Activity was not found")
            throw RuntimeExecutionError.activityNotFound("Launcher Activity not found in DEX")
        } else if report.status_code == 4 {
            onLog("[ERROR] Binary Android manifest parsing failed")
            throw RuntimeExecutionError.manifestError("Failed to parse AndroidManifest binary XML")
        }

        // Transfer ownership to the UI so the Rust heap, class loader, graphics
        // surface and input queue are not destroyed when this launch function returns.
        // This retains runtime state; it does not yet imply a guest instruction scheduler.
        let session = APKRuntimeSession(runtime: runtime, hostResourceLease: hostResourceLease)
        runtimeOwnershipTransferred = true
        hostResourcesTransferred = true
        onLog("[INFO] Runtime handle retained after lifecycle dispatch")
        onLog("[INFO] Runtime session retained; host display-link will pump queued guest input and refresh the guest surface")
        return APKExecutionResult(
            statusCode: report.status_code,
            totalClassesLoaded: report.total_classes_loaded,
            instructionsExecuted: report.instructions_executed,
            lifecycleState: lifecycleDescription,
            missingApisCount: report.missing_apis_count,
            averageFps: report.average_fps,
            heapAllocatedBytes: report.heap_allocated_bytes,
            screenOrientation: screenOrientation,
            session: session
        )
    }
}
