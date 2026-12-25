import XCTest
import ZIPFoundation
@testable import Stride

final class APKInspectionTests: XCTestCase {
    func testAppLibraryCategorizerGroupsCommonGameLabels() {
        XCTAssertEqual(StrideAppLibraryCategorizer.group(for: "Subway Surfers"), .games)
        XCTAssertEqual(StrideAppLibraryCategorizer.group(for: "Hill Climb Racing"), .games)
        XCTAssertEqual(StrideAppLibraryCategorizer.group(for: "Beach Buggy Racing 2"), .games)
        XCTAssertEqual(StrideAppLibraryCategorizer.group(for: "2048"), .games)
    }

    func testAppLibraryCategorizerUsesPurposeRatherThanOneHardCodedAppList() {
        XCTAssertEqual(StrideAppLibraryCategorizer.group(for: "WhatsApp Messenger"), .social)
        XCTAssertEqual(StrideAppLibraryCategorizer.group(for: "Google Photos"), .creativity)
        XCTAssertEqual(StrideAppLibraryCategorizer.group(for: "Spotify Music"), .entertainment)
        XCTAssertEqual(StrideAppLibraryCategorizer.group(for: "Microsoft Excel"), .productivityFinance)
        XCTAssertEqual(StrideAppLibraryCategorizer.group(for: "Wikipedia"), .informationReading)
        XCTAssertEqual(StrideAppLibraryCategorizer.group(for: "Calculator"), .utilities)
    }

    func testAppLibraryCategorizerDoesNotMatchPartialArtTokenInsideParty() {
        XCTAssertEqual(StrideAppLibraryCategorizer.group(for: "Party Planner"), .productivityFinance)
    }

    func testAppLibraryCategorizerFallsBackToOtherForUnknownLabels() {
        XCTAssertEqual(StrideAppLibraryCategorizer.group(for: "Orchid Companion"), .other)
    }

    func testInvalidFileIsNotReportedAsRunnable() throws {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString)
            .appendingPathExtension("apk")
        try Data("not a zip archive".utf8).write(to: url)
        defer { try? FileManager.default.removeItem(at: url) }

        XCTAssertThrowsError(try APKArchiveInspector().inspect(url))
    }

    @MainActor
    func testImportRejectsNonAPKFileBeforeCopying() throws {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString)
            .appendingPathExtension("txt")
        try Data("not an APK".utf8).write(to: url)
        defer { try? FileManager.default.removeItem(at: url) }

        XCTAssertThrowsError(try APKLibraryStore().importPackage(from: url)) { error in
            guard let importError = error as? APKLibraryImportError,
                  case .unsupportedFile = importError else {
                return XCTFail("Expected unsupportedFile, got: \(error)")
            }
        }
    }

    func testInspectorExtractsLauncherIconFromAPKResources() throws {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString)
            .appendingPathExtension("apk")
        defer { try? FileManager.default.removeItem(at: url) }

        let archive = try XCTUnwrap(Archive(url: url, accessMode: .create))
        let manifest = Data([0x01])
        let icon = try XCTUnwrap(Data(base64Encoded: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jVZsAAAAASUVORK5CYII="))

        try archive.addEntry(
            with: "AndroidManifest.xml",
            type: .file,
            uncompressedSize: UInt32(manifest.count),
            provider: { position, size in
                manifest.subdata(in: Int(position)..<(Int(position) + size))
            }
        )
        try archive.addEntry(
            with: "res/mipmap-xhdpi/ic_launcher.png",
            type: .file,
            uncompressedSize: UInt32(icon.count),
            provider: { position, size in
                icon.subdata(in: Int(position)..<(Int(position) + size))
            }
        )

        let report = try APKArchiveInspector().inspect(url)
        XCTAssertEqual(report.iconData, icon)
    }

    func testInspectorFindsGameIconInDrawableResourcesAndSkipsNotificationIcon() throws {
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString)
            .appendingPathExtension("apk")
        defer { try? FileManager.default.removeItem(at: url) }

        let archive = try XCTUnwrap(Archive(url: url, accessMode: .create))
        let manifest = Data([0x01])
        let gameIcon = try XCTUnwrap(Data(base64Encoded: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jVZsAAAAASUVORK5CYII="))
        let notificationIcon = try XCTUnwrap(Data(base64Encoded: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jVZsAAAAASUVORK5CYII="))

        for (path, data) in [
            ("AndroidManifest.xml", manifest),
            ("res/drawable-xxhdpi/game_icon.png", gameIcon),
            ("res/drawable-xxhdpi/notification_icon.png", notificationIcon)
        ] {
            try archive.addEntry(
                with: path,
                type: .file,
                uncompressedSize: UInt32(data.count),
                provider: { position, size in data.subdata(in: Int(position)..<(Int(position) + size)) }
            )
        }

        let report = try APKArchiveInspector().inspect(url)
        XCTAssertEqual(report.iconData, gameIcon, "The game icon should be selected instead of a notification glyph.")
    }

    func testUnnamedMipmapRasterIsAcceptedAsLauncherIconFallback() {
        XCTAssertTrue(APKArchiveInspector.isLauncherIconCandidate("res/mipmap-xxxhdpi/launcher_artwork.webp"))
        XCTAssertFalse(APKArchiveInspector.isLauncherIconCandidate("res/drawable-xxxhdpi/background_texture.png"))
        XCTAssertFalse(APKArchiveInspector.isLauncherIconCandidate("res/mipmap-xxxhdpi/notification_status.png"))
    }

    func testTwentyFortyEightDeclaredLauncherLogoOutranksAdaptiveForeground() {
        let declaredIcon = "res/drawable-xxxhdpi/logo_2048.png"
        let adaptiveForeground = "res/mipmap-xxxhdpi/icon_foreground.png"

        XCTAssertTrue(APKArchiveInspector.isLauncherIconCandidate(declaredIcon))
        XCTAssertGreaterThan(
            APKArchiveInspector.iconScore(declaredIcon),
            APKArchiveInspector.iconScore(adaptiveForeground),
            "The declared @drawable/logo_2048 artwork must be selected ahead of the adaptive foreground-only layer."
        )
    }


    func testCompleteLauncherArtworkOutranksSingleAdaptiveIconLayers() {
        let completeLauncher = "res/mipmap-xxxhdpi/publisher_artwork.png"
        let adaptiveForeground = "res/mipmap-xxxhdpi/ic_launcher_foreground.png"
        let adaptiveBackground = "res/mipmap-xxxhdpi/ic_launcher_background.png"

        XCTAssertTrue(APKArchiveInspector.isLauncherIconCandidate(completeLauncher))
        XCTAssertGreaterThan(APKArchiveInspector.iconScore(completeLauncher), APKArchiveInspector.iconScore(adaptiveForeground))
        XCTAssertGreaterThan(APKArchiveInspector.iconScore(completeLauncher), APKArchiveInspector.iconScore(adaptiveBackground))
    }

    func testConventionalLauncherIconOutranksAdaptiveForeground() {
        XCTAssertGreaterThan(
            APKArchiveInspector.iconScore("res/mipmap-xxxhdpi/ic_launcher.png"),
            APKArchiveInspector.iconScore("res/mipmap-xxxhdpi/ic_launcher_foreground.png")
        )
    }

    func testMultidexSequenceGapIsReported() {
        XCTAssertEqual(
            APKArchiveInspector.multidexSequenceGaps(["classes.dex", "classes3.dex"]),
            ["classes2.dex"]
        )
    }

    func testContinuousMultidexSequenceHasNoGap() {
        XCTAssertTrue(
            APKArchiveInspector.multidexSequenceGaps(["classes.dex", "classes2.dex", "classes3.dex"]).isEmpty
        )
    }

    func testSecondaryDexWithoutPrimaryDoesNotInventPrimaryGap() {
        XCTAssertEqual(
            APKArchiveInspector.multidexSequenceGaps(["classes2.dex", "classes3.dex"]),
            []
        )
    }

    func testRuntimeBackendNeverClaimsExecution() async {
        do {
            try await UnavailableExecutionBackend().launch(
                packageAt: URL(fileURLWithPath: "/nonexistent.apk")
            )
            XCTFail("An unavailable runtime must not report a successful launch.")
        } catch is RuntimeNotImplementedError {
            // Expected until a real execution backend is implemented.
        } catch {
            XCTFail("Unexpected error: \(error)")
        }
    }
}
