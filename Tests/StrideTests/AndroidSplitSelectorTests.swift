import XCTest
@testable import Stride

final class AndroidSplitSelectorTests: XCTestCase {
    private let selector = AndroidSplitSelector()
    private let profile = AndroidSplitDeviceProfile(
        supportedABIs: ["arm64-v8a", "armeabi-v7a"],
        densityDPI: 480, languageTags: ["en-us", "en"], sdkVersion: 34
    )

    private func item(_ name: String, id: String? = nil, type: String? = nil,
                      dependencies: [String] = [], abi: String? = nil,
                      density: String? = nil, language: String? = nil,
                      base: Bool = false) -> AndroidPackageComponent {
        AndroidPackageComponent(
            archivePath: name, localPath: base ? "base.apk" : "components/\(name)",
            splitID: id, componentType: type, configForSplit: nil,
            dependencies: dependencies, abi: abi, density: density,
            language: language, isBase: base
        )
    }

    private func run(_ values: [AndroidPackageComponent]) throws -> AndroidSplitSelection {
        try selector.select(components: values, profile: profile)
    }

    func testRequiresExactlyOneBase() {
        XCTAssertThrowsError(try run([item("config.en.apk", language: "en")]))
        XCTAssertThrowsError(try run([item("base.apk", base: true), item("other.apk", base: true)]))
    }

    func testBaseAlwaysSelected() throws {
        let result = try run([item("base.apk", base: true)])
        XCTAssertEqual(result.selected.map(\.localPath), ["base.apk"])
    }

    func testPreferredArm64SplitWins() throws {
        let result = try run([
            item("base.apk", base: true),
            item("config.arm64_v8a.apk", id: "config.arm64_v8a"),
            item("config.armeabi_v7a.apk", id: "config.armeabi_v7a")
        ])
        XCTAssertTrue(result.selectedArchivePaths.contains("config.arm64_v8a.apk"))
        XCTAssertFalse(result.selectedArchivePaths.contains("config.armeabi_v7a.apk"))
    }

    func testUnsupportedABIIsRejectedInsteadOfSilentlyDroppingNativeCode() {
        let incompatible = AndroidSplitDeviceProfile(supportedABIs: ["arm64-v8a"], densityDPI: 480, languageTags: ["en"], sdkVersion: 34)
        XCTAssertThrowsError(try selector.select(components: [
            item("base.apk", base: true), item("config.x86_64.apk", id: "config.x86_64")
        ], profile: incompatible)) { error in
            guard case AndroidSplitSelectionError.unsupportedABI(let available, let supported) = error else {
                return XCTFail("Expected an explicit unsupported ABI error, got: \\(error)")
            }
            XCTAssertEqual(available, ["x86_64"])
            XCTAssertEqual(supported, ["arm64-v8a"])
        }
    }

    func testX8664ABIUsesCanonicalAndroidIdentifier() throws {
        let x86Profile = AndroidSplitDeviceProfile(supportedABIs: ["x86_64"], densityDPI: 480, languageTags: ["en"], sdkVersion: 34)
        let result = try selector.select(components: [
            item("base.apk", base: true), item("config.x86_64.apk", id: "config.x86_64")
        ], profile: x86Profile)
        XCTAssertTrue(result.selectedArchivePaths.contains("config.x86_64.apk"))
    }

    func testNoDPIAssetsAreRetainedAlongsideBestDensitySplit() throws {
        let result = try run([
            item("base.apk", base: true),
            item("config.nodpi.apk", density: "nodpi"),
            item("config.xxhdpi.apk", density: "xxhdpi"),
            item("config.xhdpi.apk", density: "xhdpi")
        ])
        XCTAssertTrue(result.selectedArchivePaths.contains("config.nodpi.apk"))
        XCTAssertTrue(result.selectedArchivePaths.contains("config.xxhdpi.apk"))
        XCTAssertFalse(result.selectedArchivePaths.contains("config.xhdpi.apk"))
    }

    func testExplicitABIMetadataWinsOverNameGuess() throws {
        let result = try run([
            item("renamed.apk", abi: "arm64-v8a"),
            item("base.apk", base: true),
            item("other.apk", abi: "x86_64")
        ])
        XCTAssertTrue(result.selectedArchivePaths.contains("renamed.apk"))
        XCTAssertFalse(result.selectedArchivePaths.contains("other.apk"))
    }

    func testClosestDensitySelected() throws {
        let result = try run([
            item("base.apk", base: true),
            item("mdpi.apk", density: "mdpi"),
            item("xxhdpi.apk", density: "xxhdpi"),
            item("xxxhdpi.apk", density: "xxxhdpi")
        ])
        XCTAssertTrue(result.selectedArchivePaths.contains("xxhdpi.apk"))
        XCTAssertFalse(result.selectedArchivePaths.contains("mdpi.apk"))
        XCTAssertFalse(result.selectedArchivePaths.contains("xxxhdpi.apk"))
    }

    func testLanguageRegionPreferenceSelected() throws {
        let result = try run([
            item("base.apk", base: true),
            item("config.en.apk", language: "en"),
            item("config.en_us.apk", language: "en-US"),
            item("config.fr.apk", language: "fr")
        ])
        XCTAssertTrue(result.selectedArchivePaths.contains("config.en_us.apk"))
        XCTAssertFalse(result.selectedArchivePaths.contains("config.fr.apk"))
    }

    func testUnmatchedLanguageIsNotLoaded() throws {
        let result = try run([
            item("base.apk", base: true),
            item("config.ja.apk", language: "ja"),
            item("config.de.apk", language: "de")
        ])
        XCTAssertEqual(result.selected.count, 1)
        XCTAssertEqual(result.excluded.count, 2)
    }

    func testUnknownAndFeatureSplitsAreKeptConservatively() throws {
        let result = try run([
            item("base.apk", base: true),
            item("opaque.apk"),
            item("feature.apk", type: "feature")
        ])
        XCTAssertEqual(result.selected.count, 3)
    }

    func testDependencyClosureIncludesRequiredSplit() throws {
        let result = try run([
            item("base.apk", id: "base", base: true),
            item("feature.apk", id: "feature", type: "feature", dependencies: ["config.arm64"]),
            item("arm.apk", id: "config.arm64", abi: "arm64-v8a")
        ])
        XCTAssertTrue(result.selectedArchivePaths.contains("arm.apk"))
    }

    func testMissingDependencyFailsInsteadOfPartialLaunch() {
        XCTAssertThrowsError(try run([
            item("base.apk", base: true),
            item("feature.apk", id: "feature", type: "feature", dependencies: ["absent"])
        ]))
    }

    func testDependencyCycleFails() {
        XCTAssertThrowsError(try run([
            item("base.apk", base: true),
            item("a.apk", id: "a", type: "feature", dependencies: ["b"]),
            item("b.apk", id: "b", type: "feature", dependencies: ["a"])
        ]))
    }

    func testDuplicateIdentifiersFail() {
        XCTAssertThrowsError(try run([
            item("base.apk", base: true),
            item("a.apk", id: "same"), item("b.apk", id: "same")
        ]))
    }

    func testDuplicatePathsFailCaseInsensitively() {
        XCTAssertThrowsError(try run([
            item("base.apk", base: true), item("same.apk"), item("SAME.apk")
        ]))
    }

    func testTraversalPathFails() {
        let bad = AndroidPackageComponent(
            archivePath: "../outside.apk", localPath: "components/../outside.apk",
            splitID: nil, componentType: nil, configForSplit: nil,
            dependencies: [], abi: nil, density: nil, language: nil, isBase: false
        )
        XCTAssertThrowsError(try run([item("base.apk", base: true), bad]))
    }

    func testEveryDecisionHasAnExplainableLogLine() throws {
        let result = try run([
            item("base.apk", base: true),
            item("config.en.apk", language: "en"),
            item("config.fr.apk", language: "fr")
        ])
        XCTAssertEqual(result.logLines.count, 3)
        XCTAssertTrue(result.logLines.contains { $0.contains("SELECT") && $0.contains("base.apk") })
        XCTAssertTrue(result.logLines.contains { $0.contains("SKIP") && $0.contains("config.fr.apk") })
    }

    func testInputOrderingDoesNotChangeSelection() throws {
        let values = [
            item("base.apk", base: true),
            item("config.en.apk", language: "en"),
            item("config.fr.apk", language: "fr")
        ]
        XCTAssertEqual(try run(values).selectedArchivePaths, try run(Array(values.reversed())).selectedArchivePaths)
    }

    func testCurrentProfileMapsDeviceLocaleAndABI() {
        let value = AndroidSplitDeviceProfile.current(locale: Locale(identifier: "en_US"), scale: 3)
        XCTAssertEqual(value.supportedABIs, ["arm64-v8a"])
        XCTAssertEqual(value.languageTags.first, "en-us")
        XCTAssertEqual(value.densityDPI, 480)
    }
}
