import SwiftUI
import UniformTypeIdentifiers
import UIKit
import Darwin
import os

struct ContentView: View {
    @EnvironmentObject private var library: APKLibraryStore
    @State private var showingImporter = false
    @State private var selectedPackage: ImportedAPK?
    @State private var quickLaunchPackagePath: String?
    @State private var selectedTab = 0
    @AppStorage("stride.homeExperience") private var homeExperience = "classic"
    @AppStorage("stride.multitasking.backgroundPolicy") private var backgroundRuntimePolicy = "pause"
    @AppStorage("stride.iosHome.wallpaper") private var iosHomeWallpaper = "iphone"
    @State private var importError: String?
    @State private var importAlertTitle = "Import failed"
    @State private var isImporting = false
    @State private var pendingDelete: ImportedAPK?
    @State private var searchText = ""
    @State private var showingAbout = false
    @State private var showingAppearancePage = false
    @State private var showingDeveloperIdentityPage = false
    @State private var showingRuntimeStatusPage = false
    @State private var showingOverallLogsPage = false
    @State private var showingOverallLogsShare = false
    #if STRIDE_DEVELOPER_MODE
    @State private var showingDeveloperTestingPage = false
    #endif
    @State private var overallLogsShareText = ""
    @State private var showingWelcome = !UserDefaults.standard.bool(forKey: "stride.onboarding.completed")
    @AppStorage("stride.execution.defaultMode") private var defaultExecutionModeRaw = StrideExecutionMode.jitless.rawValue
    @AppStorage("stride.accentColorHex") private var accentColorHex = "A855F7"
    @AppStorage("stride.surfaceTheme") private var surfaceTheme = "pureBlack"
    @ObservedObject private var diagnostics = StrideDiagnostics.shared

    private var background: Color {
        switch surfaceTheme {
        case "pureBlack": return .black
        case "midnight": return Color(red: 0.018, green: 0.022, blue: 0.038)
        case "graphite": return Color(red: 0.035, green: 0.038, blue: 0.045)
        default: return Color(red: 0.045, green: 0.027, blue: 0.020)
        }
    }
    private var panel: Color {
        switch surfaceTheme {
        case "pureBlack": return Color(white: 0.035)
        case "midnight": return Color(red: 0.055, green: 0.064, blue: 0.095)
        case "graphite": return Color(red: 0.075, green: 0.080, blue: 0.092)
        default: return Color(red: 0.090, green: 0.055, blue: 0.038)
        }
    }
    private var raised: Color {
        switch surfaceTheme {
        case "pureBlack": return Color(white: 0.075)
        case "midnight": return Color(red: 0.090, green: 0.105, blue: 0.150)
        case "graphite": return Color(red: 0.115, green: 0.122, blue: 0.138)
        default: return Color(red: 0.135, green: 0.082, blue: 0.055)
        }
    }
    private var accent: Color { Color(hex: accentColorHex) ?? Color(red: 0.68, green: 0.25, blue: 0.98) }
    private var muted: Color { Color(red: 0.59, green: 0.60, blue: 0.64) }
    private var line: Color { Color.white.opacity(0.10) }

    var body: some View {
        ZStack {
            background.ignoresSafeArea()
            VStack(spacing: 0) {
                if selectedTab == 0 && homeExperience == "classic" { header }
                Group {
                    if selectedTab == 0 {
                        if homeExperience == "ios" {
                            StrideIOSHomeScreen(
                                packages: library.packages,
                                accent: accent,
                                onSelect: { selectedPackage = $0 },
                                onQuickLaunch: {
                                    quickLaunchPackagePath = $0.packageDirectoryURL.standardizedFileURL.path
                                    selectedPackage = $0
                                },
                                onDelete: { pendingDelete = $0 },
                                onImport: { showingImporter = true },
                                onSettings: { selectedTab = 2 },
                                onStore: { selectedTab = 1 },
                                onExitHomeScreen: { homeExperience = "classic"; selectedTab = 0 }
                            )
                        } else {
                            home.transition(.opacity)
                        }
                    } else if selectedTab == 1 {
                        StrideStoreView(accent: accent, background: background, panel: panel, muted: muted)
                            .transition(.opacity)
                    } else {
                        settingsView.transition(.opacity)
                    }
                }
                .animation(.easeInOut(duration: 0.22), value: selectedTab)
                .fullScreenCover(item: $selectedPackage, onDismiss: { quickLaunchPackagePath = nil }) { item in
                    APKDetailSheet(item: item, accent: accent, canvas: background, panel: panel, raised: raised, muted: muted, autoLaunchOnAppear: quickLaunchPackagePath == item.packageDirectoryURL.standardizedFileURL.path)
                        .interactiveDismissDisabled(true)
                }
                .fullScreenCover(isPresented: $showingAbout) {
                    AboutStrideView(accent: accent, panel: panel, muted: muted)
                }
                .fullScreenCover(isPresented: $showingAppearancePage) {
                    appearanceSettingsPage
                }
                .fullScreenCover(isPresented: $showingDeveloperIdentityPage) {
                    DeveloperIdentitySettingsView(accent: accent, background: background, panel: panel, muted: muted)
                }
                .fullScreenCover(isPresented: $showingRuntimeStatusPage) {
                    runtimeStatusPage
                }
                .fullScreenCover(isPresented: $showingOverallLogsPage) {
                    overallLogsPage
                }
                #if STRIDE_DEVELOPER_MODE
                .fullScreenCover(isPresented: $showingDeveloperTestingPage) {
                    DeveloperTestingView(packages: library.packages, accent: accent, background: background, panel: panel, muted: muted)
                        .environmentObject(library)
                }
                #endif
                .fullScreenCover(isPresented: $showingWelcome) {
                    StrideWelcomeView(
                        selectedModeRaw: $defaultExecutionModeRaw,
                        accent: accent,
                        background: background,
                        panel: panel,
                        muted: muted,
                        onComplete: {
                            UserDefaults.standard.set(true, forKey: "stride.onboarding.completed")
                            showingWelcome = false
                        }
                    )
                    .interactiveDismissDisabled(true)
                }
                if !(selectedTab == 0 && homeExperience == "ios") {
                    Spacer(minLength: 12)
                    tabBar
                }
            }
        }
        .sheet(isPresented: $showingImporter) {
            APKDocumentPicker { result in handleImport(result) }
        }
        .sheet(isPresented: $showingOverallLogsShare) {
            ActivityViewController(activityItems: [overallLogsShareText])
        }
        .confirmationDialog("Delete this app from Stride?", isPresented: Binding(
            get: { pendingDelete != nil },
            set: { if !$0 { pendingDelete = nil } }
        ), titleVisibility: .visible) {
            Button("Delete App", role: .destructive) {
                if let item = pendingDelete {
                    do { try library.deletePackage(item) }
                    catch {
                        importAlertTitle = "Delete failed"
                        importError = error.localizedDescription
                    }
                }
                pendingDelete = nil
            }
            Button("Cancel", role: .cancel) { pendingDelete = nil }
        } message: {
            Text(pendingDelete?.displayName ?? "")
        }
        .alert(importAlertTitle, isPresented: Binding(
            get: { importError != nil },
            set: { if !$0 { importError = nil } }
        )) {
            Button("OK", role: .cancel) { importError = nil }
        } message: {
            Text(importError ?? "Please try another Android package file.")
        }
        .overlay(alignment: .bottomTrailing) {
            if selectedTab == 0 && homeExperience == "classic" {
                Button { showingImporter = true } label: {
                    Image(systemName: "plus").font(.system(size: 25, weight: .semibold))
                        .foregroundStyle(Color.black).frame(width: 62, height: 62)
                        .background(accent, in: Circle())
                        .shadow(color: accent.opacity(0.28), radius: 14, y: 5)
                }
                .buttonStyle(.plain).disabled(isImporting)
                .accessibilityLabel("Import game")
                .padding(.trailing, 22).padding(.bottom, 82)
            }
        }
        .preferredColorScheme(.dark)
    }

    private var header: some View {
        HStack(alignment: .center, spacing: 14) {
            Text("Stride")
                .font(.system(size: 37, weight: .heavy, design: .default))
                .italic()
                .tracking(-2.2)
                .foregroundStyle(Color.white)
            Spacer()
            if isImporting {
                ProgressView().tint(accent).frame(width: 38, height: 38)
            } else {
                headerIcon("magnifyingglass", label: "Search games") { selectedTab = 0 }
                headerIcon("gearshape", label: "Settings") { selectedTab = 2 }
            }
        }
        .padding(.horizontal, 22)
        .padding(.top, 10)
        .padding(.bottom, 12)
    }

    private func headerIcon(_ symbol: String, label: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: 21, weight: .medium))
                .foregroundStyle(.white)
                .frame(width: 42, height: 42)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(label)
    }

    /// The single Stride Library surface replaces the former duplicate Home + Library tabs.
    private var home: some View {
        ScrollView(showsIndicators: false) {
            VStack(alignment: .leading, spacing: 22) {
                featuredCard
                HStack(alignment: .center) {
                    VStack(alignment: .leading, spacing: 4) {
                        Text(searchText.isEmpty ? "YOUR LIBRARY" : "SEARCH RESULTS")
                            .font(.system(size: 10, weight: .heavy)).tracking(1.5).foregroundStyle(muted)
                        Text(searchText.isEmpty ? "All apps" : "Matching apps")
                            .font(.system(size: 25, weight: .bold, design: .rounded)).foregroundStyle(.white)
                    }
                    Spacer()
                    Text("\(filteredPackages.count)")
                        .font(.system(size: 13, weight: .bold, design: .rounded))
                        .foregroundStyle(accent)
                        .padding(.horizontal, 13).padding(.vertical, 8)
                        .background(accent.opacity(0.12), in: Capsule())
                }
                HStack(spacing: 10) {
                    Image(systemName: "magnifyingglass").foregroundStyle(muted)
                    TextField("Search apps and games", text: $searchText)
                        .font(.system(size: 14)).tint(accent).autocorrectionDisabled()
                    if !searchText.isEmpty {
                        Button { searchText = "" } label: {
                            Image(systemName: "xmark.circle.fill").foregroundStyle(muted)
                        }.buttonStyle(.plain)
                    }
                }
                .padding(.horizontal, 15).frame(height: 48)
                .background(panel, in: RoundedRectangle(cornerRadius: 15, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: 15).stroke(line, lineWidth: 1))
                if filteredPackages.isEmpty { homeEmptyState } else { appIconGrid(filteredPackages) }
            }
            .padding(.horizontal, 20).padding(.top, 8).padding(.bottom, 30)
        }
        .background(gamingBackdrop)
    }

    private var featuredCard: some View {
        ZStack(alignment: .leading) {
            RoundedRectangle(cornerRadius: 22)
                .fill(Color(red: 0.075, green: 0.075, blue: 0.09))
            if let featured = recentlyPlayedPackages.first {
                HStack(spacing: 14) {
                    VStack(alignment: .leading, spacing: 9) {
                        Text("LAST PLAYED")
                            .font(.system(size: 9, weight: .heavy)).tracking(1.5)
                            .foregroundStyle(accent)
                        Text(featured.displayName)
                            .font(.system(size: 22, weight: .bold, design: .rounded))
                            .foregroundStyle(.white).lineLimit(2)
                        Text(lastPlayedLabel(for: featured))
                            .font(.system(size: 11)).foregroundStyle(.white.opacity(0.65))
                        Button { selectedPackage = featured } label: {
                            Text("View Game").font(.system(size: 11, weight: .bold))
                                .foregroundStyle(.white).padding(.horizontal, 14).padding(.vertical, 9)
                                .background(accent, in: Capsule())
                        }.buttonStyle(.plain)
                    }
                    Spacer(minLength: 0)
                    APKIconView(data: featured.iconData, accent: accent, size: 104)
                }.padding(18)
            } else {
                VStack(alignment: .leading, spacing: 9) {
                    Text("WELCOME TO STRIDE")
                        .font(.system(size: 9, weight: .heavy)).tracking(1.5).foregroundStyle(accent)
                    Text("Your games.\nOne library.")
                        .font(.system(size: 27, weight: .bold, design: .rounded)).foregroundStyle(.white)
                    Text("Import an Android package to get started.")
                        .font(.system(size: 11)).foregroundStyle(.white.opacity(0.68))
                    Button { showingImporter = true } label: {
                        Label("Import your first game", systemImage: "plus")
                            .font(.system(size: 11, weight: .bold)).foregroundStyle(.white)
                            .padding(.horizontal, 13).padding(.vertical, 9).background(accent, in: Capsule())
                    }.buttonStyle(.plain)
                }.padding(20)
            }
        }
        .frame(height: 198)
        .clipShape(RoundedRectangle(cornerRadius: 22))
        .overlay(RoundedRectangle(cornerRadius: 22).stroke(Color.white.opacity(0.08), lineWidth: 1))
    }

    private var gamingBackdrop: some View {
        background.ignoresSafeArea()
    }

    private var libraryView: some View {
        ScrollView(showsIndicators: false) {
            VStack(alignment: .leading, spacing: 20) {
                HStack(spacing: 12) {
                    Text("Library")
                        .font(.system(size: 31, weight: .bold, design: .rounded))
                        .italic().foregroundStyle(.white)
                    Spacer()
                    Button { showingImporter = true } label: {
                        Label("Import", systemImage: "plus")
                            .font(.system(size: 13, weight: .bold))
                            .foregroundStyle(.white)
                            .padding(.horizontal, 14).padding(.vertical, 10)
                            .background(accent, in: Capsule())
                    }
                    .buttonStyle(.plain)
                    .disabled(isImporting)
                }
                HStack(spacing: 10) {
                    Image(systemName: "magnifyingglass").foregroundStyle(muted)
                    TextField("Search your games...", text: $searchText)
                        .font(.system(size: 14)).tint(accent).autocorrectionDisabled()
                    if !searchText.isEmpty {
                        Button { searchText = "" } label: {
                            Image(systemName: "xmark.circle.fill").foregroundStyle(muted)
                        }.buttonStyle(.plain)
                    }
                }
                .padding(.horizontal, 15).frame(height: 46)
                .background(Color.white.opacity(0.055), in: Capsule())
                .overlay(Capsule().stroke(Color.white.opacity(0.10), lineWidth: 1))
                HStack {
                    Text("YOUR GAMES").font(.system(size: 10, weight: .heavy)).tracking(1.4).foregroundStyle(muted)
                    Spacer()
                    Text("\(filteredPackages.count) GAMES").font(.system(size: 10, weight: .bold)).foregroundStyle(muted)
                }
                if filteredPackages.isEmpty {
                    if library.packages.isEmpty {
                        if library.isLoading {
                            ProgressView().tint(accent).frame(maxWidth: .infinity).padding(.top, 40)
                        } else { emptyState }
                    } else { homeEmptyState }
                } else { appIconGrid(filteredPackages) }
            }
            .padding(.horizontal, 20)
            .padding(.top, 12)
            .padding(.bottom, 28)
        }
        .background(gamingBackdrop)
    }

    private func surfaceThemeOption(_ title: String, value: String, swatch: Color) -> some View {
        Button {
            surfaceTheme = value
        } label: {
            VStack(spacing: 8) {
                RoundedRectangle(cornerRadius: 9)
                    .fill(swatch)
                    .frame(height: 34)
                    .overlay(alignment: .topTrailing) {
                        if surfaceTheme == value {
                            Image(systemName: "checkmark.circle.fill")
                                .font(.system(size: 13, weight: .bold))
                                .foregroundStyle(.white)
                                .padding(5)
                        }
                    }
                Text(title)
                    .font(.system(size: 10, weight: .semibold))
                    .foregroundStyle(.white.opacity(0.9))
            }
            .frame(maxWidth: .infinity)
            .padding(9)
            .background(raised.opacity(surfaceTheme == value ? 1 : 0.55), in: RoundedRectangle(cornerRadius: 12))
            .overlay(RoundedRectangle(cornerRadius: 12).stroke(surfaceTheme == value ? accent.opacity(0.8) : line, lineWidth: 1))
        }
        .buttonStyle(.plain)
        .accessibilityLabel("\(title) app surface theme")
        .accessibilityAddTraits(surfaceTheme == value ? .isSelected : [])
    }

    private var homeEmptyState: some View {
        VStack(spacing: 10) {
            Image(systemName: searchText.isEmpty ? "square.grid.2x2" : "magnifyingglass")
                .font(.system(size: 27, weight: .medium))
                .foregroundStyle(accent)
            Text(searchText.isEmpty ? "No apps yet" : "No matching apps")
                .font(.system(size: 15, weight: .semibold))
                .foregroundStyle(.white)
            Text(searchText.isEmpty ? "Import an APK, XAPK, APKS or APKM to add its app icon here." : "Try another app name.")
                .font(.system(size: 12, weight: .medium))
                .foregroundStyle(muted)
                .multilineTextAlignment(.center)
            if !searchText.isEmpty {
                Button("Clear Search") { searchText = "" }
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(accent)
            }
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, 35)
    }

    private func dockAction(_ title: String, symbol: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            VStack(spacing: 6) {
                Image(systemName: symbol)
                    .font(.system(size: 19, weight: .semibold))
                    .foregroundStyle(accent)
                    .frame(width: 48, height: 43)
                    .background(Color.white.opacity(0.08), in: RoundedRectangle(cornerRadius: 14, style: .continuous))
                Text(title)
                    .font(.system(size: 10, weight: .medium))
                    .foregroundStyle(.white.opacity(0.86))
            }
            .frame(maxWidth: .infinity)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }

    private func appIconGrid(_ items: [ImportedAPK]) -> some View {
        LazyVGrid(columns: Array(repeating: GridItem(.flexible(), spacing: 12), count: 3), alignment: .center, spacing: 20) {
            ForEach(items) { item in packageButton(item) }
        }
    }

    private var filteredPackages: [ImportedAPK] {
        guard !searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return library.packages
        }
        return library.packages.filter {
            $0.displayName.localizedCaseInsensitiveContains(searchText)
        }
    }

    private var recentlyPlayedPackages: [ImportedAPK] {
        library.packages
            .filter { UserDefaults.standard.object(forKey: lastPlayedKey(for: $0)) != nil }
            .sorted {
                let a = UserDefaults.standard.object(forKey: lastPlayedKey(for: $0)) as? Date ?? .distantPast
                let b = UserDefaults.standard.object(forKey: lastPlayedKey(for: $1)) as? Date ?? .distantPast
                return a > b
            }
            .prefix(3).map { $0 }
    }

    private func lastPlayedKey(for item: ImportedAPK) -> String {
        "stride.lastPlayed.\(item.packageDirectoryURL.standardizedFileURL.path)"
    }

    private func lastPlayedLabel(for item: ImportedAPK) -> String {
        guard let date = UserDefaults.standard.object(forKey: lastPlayedKey(for: item)) as? Date else { return "Not played yet" }
        return date.formatted(date: .abbreviated, time: .shortened)
    }

    private var settingsView: some View {
        ScrollView(showsIndicators: false) {
            VStack(alignment: .leading, spacing: 20) {
                VStack(alignment: .leading, spacing: 7) {
                    HStack(alignment: .center) {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("Settings").font(.system(size: 31, weight: .bold, design: .rounded)).foregroundStyle(.white)
                            Text("Personalize Stride and manage your runtime.").font(.system(size: 12, weight: .medium)).foregroundStyle(muted)
                        }
                        Spacer()
                        Image(systemName: "slider.horizontal.3").font(.system(size: 20, weight: .semibold))
                            .foregroundStyle(accent).frame(width: 48, height: 48)
                            .background(accent.opacity(0.14), in: RoundedRectangle(cornerRadius: 16))
                    }
                    HStack(spacing: 8) {
                        Label("\(library.packages.count) imported apps", systemImage: "square.grid.2x2")
                        Spacer()
                        Text("STRIDE").font(.system(size: 9, weight: .heavy)).tracking(1.5).foregroundStyle(accent)
                    }.font(.system(size: 10, weight: .semibold)).foregroundStyle(muted).padding(.top, 5)
                }
                .padding(17)
                .background(LinearGradient(colors: [accent.opacity(0.18), panel, panel], startPoint: .topLeading, endPoint: .bottomTrailing), in: RoundedRectangle(cornerRadius: 22, style: .continuous))
                .overlay(RoundedRectangle(cornerRadius: 22).stroke(line, lineWidth: 1))

                settingsSectionTitle("RUNTIME", subtitle: "How Android apps are launched")
                VStack(spacing: 0) {
                    VStack(alignment: .leading, spacing: 9) {
                        Text("DEFAULT EXECUTION MODE").font(.system(size: 9, weight: .heavy)).tracking(1.2).foregroundStyle(muted)
                        Picker("Default mode", selection: $defaultExecutionModeRaw) {
                            ForEach(StrideExecutionMode.allCases) { mode in Text(mode.shortTitle).tag(mode.rawValue) }
                        }.pickerStyle(.menu).tint(accent)
                        Text(StrideExecutionMode.fromStored(defaultExecutionModeRaw)?.detail ?? StrideExecutionMode.jitless.detail)
                            .font(.system(size: 10, weight: .medium)).foregroundStyle(muted)
                    }.padding(15)
                    Rectangle().fill(line).frame(height: 1).padding(.leading, 15)
                    VStack(alignment: .leading, spacing: 11) {
                        HStack {
                            Label("Background behavior", systemImage: "rectangle.on.rectangle")
                                .font(.system(size: 13, weight: .semibold)).foregroundStyle(.white)
                            Spacer()
                            Text("GUEST APP").font(.system(size: 8, weight: .heavy)).tracking(1).foregroundStyle(accent)
                        }
                        Picker("When Stride enters background", selection: $backgroundRuntimePolicy) {
                            Text("Keep").tag("keep")
                            Text("Pause").tag("pause")
                            Text("Close").tag("close")
                        }.pickerStyle(.segmented)
                        Text(backgroundPolicyDescription).font(.system(size: 10, weight: .medium)).foregroundStyle(muted)
                            .fixedSize(horizontal: false, vertical: true)
                    }.padding(15)
                }
                .background(panel, in: RoundedRectangle(cornerRadius: 18))
                .overlay(RoundedRectangle(cornerRadius: 18).stroke(line, lineWidth: 1))

                settingsSectionTitle("PERSONALIZATION", subtitle: "Make Stride feel like your device")
                settingsAction("Appearance & Colors", detail: "Accent, Pure Black, Midnight and Graphite themes", symbol: "paintpalette.fill") {
                    showingAppearancePage = true
                }
                VStack(alignment: .leading, spacing: 11) {
                    Label("Home Screen", systemImage: "house.fill").font(.system(size: 13, weight: .semibold)).foregroundStyle(.white)
                    Picker("Home Screen", selection: $homeExperience) {
                        Text("Stride").tag("classic")
                        Text("iPhone").tag("ios")
                    }.pickerStyle(.segmented)
                    Text(homeExperience == "ios"
                         ? "iPhone-style launcher is active. Swipe between app pages and App Library."
                         : "Classic Stride Library is active. Your iPhone-style layout and icon arrangement remain saved.")
                        .font(.system(size: 10, weight: .medium)).foregroundStyle(muted)
                    if homeExperience == "ios" {
                        HStack {
                            Text("Wallpaper").font(.system(size: 11, weight: .semibold)).foregroundStyle(muted)
                            Spacer()
                            Picker("Wallpaper", selection: $iosHomeWallpaper) {
                                Text("Dynamic").tag("iphone")
                                Text("Dusk").tag("dusk")
                                Text("Ocean").tag("ocean")
                                Text("Forest").tag("forest")
                                Text("Black").tag("black")
                            }.pickerStyle(.menu).tint(accent)
                        }
                    }
                }.padding(15).background(panel, in: RoundedRectangle(cornerRadius: 18))
                    .overlay(RoundedRectangle(cornerRadius: 18).stroke(line, lineWidth: 1))

                settingsSectionTitle("DEVELOPER & DIAGNOSTICS", subtitle: "Signing identity and execution evidence")
                settingsAction("Developer Identity", detail: DeveloperIdentityStore.shared.hasStoredIdentity() ? "PKCS#12 identity stored securely" : "Import a .p12 / .pfx certificate", symbol: "checkmark.shield.fill") {
                    showingDeveloperIdentityPage = true
                }
                settingsAction("Runtime Status", detail: "Implemented components and known limitations", symbol: "cpu") {
                    showingRuntimeStatusPage = true
                }
                settingsAction("Overall Logs", detail: "\(diagnostics.entries.count) diagnostic events · copy or export", symbol: "waveform.path") {
                    showingOverallLogsPage = true
                }
                #if STRIDE_DEVELOPER_MODE
                settingsAction("Developer Mode", detail: "Batch-test APKs and inspect live guest output", symbol: "hammer.fill") {
                    showingDeveloperTestingPage = true
                }
                #endif

                settingsSectionTitle("LIBRARY & APP", subtitle: "Manage imported packages and project details")
                settingsAction("Import Android Game", detail: "APK, XAPK, APKS or APKM", symbol: "plus.square.fill") { showingImporter = true }
                settingsAction("Recently Played", detail: recentlyPlayedPackages.first?.displayName ?? "No recent games yet", symbol: "clock.arrow.circlepath") {
                    if let recent = recentlyPlayedPackages.first { selectedPackage = recent } else { selectedTab = 0 }
                }
                settingsAction("About Stride", detail: "Project information and version", symbol: "info.circle.fill") { showingAbout = true }
                Text("Stride is experimental software. Background execution, Android compatibility and runtime availability remain subject to iOS system limits.")
                    .font(.system(size: 10, weight: .medium)).foregroundStyle(muted)
                    .fixedSize(horizontal: false, vertical: true).padding(.horizontal, 3).padding(.top, 2)
            }
            .padding(.horizontal, 18).padding(.top, 17).padding(.bottom, 30)
        }
        .background(gamingBackdrop)
    }

    private func settingsSectionTitle(_ title: String, subtitle: String) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            Text(title).font(.system(size: 10, weight: .heavy)).tracking(1.35).foregroundStyle(accent)
            Text(subtitle).font(.system(size: 10, weight: .medium)).foregroundStyle(muted)
        }.padding(.horizontal, 2).padding(.top, 1)
    }

    private var backgroundPolicyDescription: String {
        switch backgroundRuntimePolicy {
        case "keep": return "Keep the guest frame scheduler active; iOS may still suspend Stride in the background."
        case "close": return "Safely release the guest runtime when Stride enters the background."
        default: return "Stop guest frame pumping in the background and resume when Stride becomes active."
        }
    }

    private func settingsAction(_ title: String, detail: String, symbol: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack(spacing: 13) {
                Image(systemName: symbol)
                    .font(.system(size: 18, weight: .semibold))
                    .foregroundStyle(accent)
                    .frame(width: 44, height: 44)
                    .background(accent.opacity(0.13), in: RoundedRectangle(cornerRadius: 13))
                VStack(alignment: .leading, spacing: 4) {
                    Text(title).font(.system(size: 14, weight: .bold)).foregroundStyle(.white)
                    Text(detail).font(.system(size: 10, weight: .medium)).foregroundStyle(muted).lineLimit(2)
                }
                Spacer(minLength: 8)
                Image(systemName: "chevron.right")
                    .font(.system(size: 11, weight: .bold))
                    .foregroundStyle(muted)
            }
            .padding(13)
            .background(panel, in: RoundedRectangle(cornerRadius: 16))
            .overlay(RoundedRectangle(cornerRadius: 16).stroke(line, lineWidth: 1))
            .contentShape(RoundedRectangle(cornerRadius: 16))
        }
        .buttonStyle(.plain)
    }

    private var appearanceSettingsPage: some View {
        NavigationView {
            ScrollView(showsIndicators: false) {
                VStack(alignment: .leading, spacing: 20) {
                    VStack(alignment: .leading, spacing: 5) {
                        Text("ACCENT COLOR")
                            .font(.system(size: 10, weight: .heavy)).tracking(1.3).foregroundStyle(muted)
                        Text("Choose the color used for buttons, icons and highlights.")
                            .font(.system(size: 11, weight: .medium)).foregroundStyle(muted)
                    }
                    LazyVGrid(columns: Array(repeating: GridItem(.flexible(), spacing: 10), count: 4), spacing: 12) {
                        ForEach(StrideAccentPalette.colors) { option in
                            let color = Color(hex: option.hex) ?? accent
                            Button { accentColorHex = option.hex } label: {
                                VStack(spacing: 8) {
                                    ZStack {
                                        Circle().fill(color).frame(width: 34, height: 34)
                                        if accentColorHex == option.hex {
                                            Circle().stroke(Color.white, lineWidth: 2).frame(width: 42, height: 42)
                                            Image(systemName: "checkmark").font(.system(size: 12, weight: .black))
                                                .foregroundStyle(Color.black.opacity(0.82))
                                        }
                                    }
                                    Text(option.name).font(.system(size: 10, weight: .semibold))
                                        .foregroundStyle(.white.opacity(0.9)).lineLimit(1)
                                }
                                .frame(maxWidth: .infinity).padding(.vertical, 12)
                                .background(panel, in: RoundedRectangle(cornerRadius: 13))
                                .overlay(RoundedRectangle(cornerRadius: 13).stroke(accentColorHex == option.hex ? color : line, lineWidth: 1))
                            }
                            .buttonStyle(.plain)
                            .accessibilityLabel("\(option.name) accent color")
                            .accessibilityAddTraits(accentColorHex == option.hex ? .isSelected : [])
                        }
                    }

                    Divider().overlay(line)

                    VStack(alignment: .leading, spacing: 5) {
                        Text("APP SURFACE")
                            .font(.system(size: 10, weight: .heavy)).tracking(1.3).foregroundStyle(muted)
                        Text("Choose the overall background and panel tone.")
                            .font(.system(size: 11, weight: .medium)).foregroundStyle(muted)
                    }
                    VStack(spacing: 10) {
                        surfaceThemeOption("Espresso", value: "espresso", swatch: Color(red: 0.20, green: 0.12, blue: 0.08))
                        surfaceThemeOption("Pure Black", value: "pureBlack", swatch: .black)
                        surfaceThemeOption("Midnight", value: "midnight", swatch: Color(red: 0.08, green: 0.10, blue: 0.18))
                        surfaceThemeOption("Graphite", value: "graphite", swatch: Color(red: 0.14, green: 0.15, blue: 0.17))
                    }
                }
                .padding(20)
            }
            .background(background.ignoresSafeArea())
            .navigationTitle("Appearance")
            .navigationBarTitleDisplayMode(.inline)
            .navigationBarItems(trailing: Button("Done") { showingAppearancePage = false }.foregroundColor(accent))
        }
        .preferredColorScheme(.dark)
    }

    private var overallLogsPage: some View {
        NavigationView {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    Text("\(diagnostics.entries.count) events")
                        .font(.system(size: 11, weight: .semibold)).foregroundStyle(muted)
                    Spacer()
                    Button {
                        UIPasteboard.general.string = diagnostics.entries.map(\.line).joined(separator: "\n")
                    } label: {
                        Label("Copy", systemImage: "doc.on.doc").font(.system(size: 11, weight: .semibold))
                    }
                    .foregroundColor(accent)
                    Button {
                        overallLogsShareText = diagnostics.entries.map(\.line).joined(separator: "\n")
                        showingOverallLogsShare = true
                    } label: {
                        Label("Export", systemImage: "square.and.arrow.up").font(.system(size: 11, weight: .semibold))
                    }
                    .foregroundColor(accent)
                }
                Text("App-wide diagnostics from imports, startup and runtime. Individual game session logs are inside each app's details.")
                    .font(.system(size: 10, weight: .medium)).foregroundStyle(muted)
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 7) {
                        ForEach(diagnostics.entries) { entry in
                            Text(entry.line)
                                .font(.system(size: 10, design: .monospaced))
                                .foregroundStyle(entry.severity == .error || entry.severity == .fatal ? Color.red : muted)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .textSelection(.enabled)
                        }
                    }
                }
                .padding(12)
                .background(panel, in: RoundedRectangle(cornerRadius: 14))
            }
            .padding(16)
            .background(background.ignoresSafeArea())
            .navigationTitle("Overall Logs")
            .navigationBarTitleDisplayMode(.inline)
            .navigationBarItems(trailing: Button("Done") { showingOverallLogsPage = false }.foregroundColor(accent))
        }
        .preferredColorScheme(.dark)
    }

    private var runtimeStatusPage: some View {
        NavigationView {
            ScrollView(showsIndicators: false) {
                VStack(alignment: .leading, spacing: 12) {
                    Text("RUNTIME STATUS")
                        .font(.system(size: 10, weight: .heavy)).tracking(1.3).foregroundStyle(muted)
                    statusCard("APK archive inspection", detail: "Available", symbol: "checkmark.circle.fill", good: true)
                    statusCard("DEX parsing and method loading", detail: "Integrated foundations", symbol: "curlybraces", good: true)
                    statusCard("Manifest → Context bootstrap", detail: "Parsed package identity initializes JNI Context", symbol: "app.badge", good: true)
                    statusCard("PackageInfo metadata mapping", detail: "Versions, SDK levels, permissions and components", symbol: "shippingbox", good: true)
                    statusCard("PackageManager lookup", detail: "Manifest-backed current-app package query", symbol: "magnifyingglass", good: true)
                    statusCard("Guest Java PackageManager", detail: "getPackageInfo + getApplicationInfo JNI bridge", symbol: "shippingbox.fill", good: true)
                    statusCard("Context app storage paths", detail: "Files, cache, no-backup and code-cache paths · no disk persistence", symbol: "folder", good: true)
                    statusCard("Launcher Intent resolution", detail: "Manifest-backed MAIN / LAUNCHER Intent and ComponentName", symbol: "arrow.up.right.square", good: true)
                    statusCard("Intent construction and mutation", detail: "Action, package, class, categories and flags", symbol: "arrow.left.arrow.right", good: true)
                    statusCard("Intent extras", detail: "String, integer, long and boolean values with Bundle reads", symbol: "tray.full", good: true)
                    statusCard("URI and Intent data", detail: "android.net.Uri parsing, scheme/host/path/query and MIME data", symbol: "link", good: true)
                    statusCard("Bundle management", detail: "containsKey, remove, clear, size and typed defaults", symbol: "shippingbox", good: true)
                    statusCard("Intent filter semantics", detail: "Data/type exclusivity, categories and filterEquals", symbol: "line.3.horizontal.decrease.circle", good: true)
                    statusCard("In-process Activity backstack", detail: "Runtime dispatch, Back restoration & guest Context.startActivity/finish JNI routing integrated", symbol: "arrow.triangle.2.circlepath", good: true)
                    statusCard("ART / Android framework", detail: "Partial implementation · not full compatibility", symbol: "cpu", good: false)
                    statusCard("Native execution pipeline", detail: "AArch64 PT_LOAD memory mapping, topological initializers, and JNI_OnLoad integration", symbol: "memorychip", good: true)
                    statusCard("Native libraries and graphics", detail: "GLES2/EGL and Cocos2d-x render loop integration in progress", symbol: "square.stack.3d.up", good: false)
                }
                .padding(18)
            }
            .background(background.ignoresSafeArea())
            .navigationTitle("Runtime Status")
            .navigationBarTitleDisplayMode(.inline)
            .navigationBarItems(trailing: Button("Done") { showingRuntimeStatusPage = false }.foregroundColor(accent))
        }
        .preferredColorScheme(.dark)
    }

    private var emptyState: some View {
        VStack(spacing: 10) {
            Image(systemName: "square.stack.3d.up")
                .font(.system(size: 29, weight: .medium))
                .foregroundStyle(accent)
            Text("No APKs yet")
                .font(.system(size: 15, weight: .bold))
            Text("Import an APK to inspect its package structure.")
                .font(.system(size: 11, weight: .medium))
                .foregroundStyle(muted)
                .multilineTextAlignment(.center)
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, 32)
        .padding(.horizontal, 16)
        .background(panel, in: RoundedRectangle(cornerRadius: 18))
        .overlay(RoundedRectangle(cornerRadius: 18).stroke(line, lineWidth: 1))
    }

    private var platformNote: some View {
        HStack(alignment: .top, spacing: 10) {
            Image(systemName: "info.circle.fill")
                .font(.system(size: 14))
                .foregroundStyle(accent)
            Text("Stride is experimental. Package inspection is available; Android app compatibility must be verified through real runtime tests.")
                .font(.system(size: 10, weight: .medium))
                .foregroundStyle(muted)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(panel, in: RoundedRectangle(cornerRadius: 15))
        .overlay(RoundedRectangle(cornerRadius: 15).stroke(line, lineWidth: 1))
    }

    private var tabBar: some View {
        HStack(spacing: 0) {
            tab("square.grid.2x2.fill", title: "Library", index: 0)
            tab("storefront.fill", title: "Store", index: 1)
            tab("gearshape", title: "Settings", index: 2)
        }
        .padding(.top, 8).padding(.bottom, 5)
        .background(Color(red: 0.025, green: 0.025, blue: 0.035))
        .overlay(alignment: .top) { Rectangle().fill(Color.white.opacity(0.08)).frame(height: 1) }
    }

    private func tab(_ symbol: String, title: String, index: Int) -> some View {
        Button {
            guard selectedTab != index else { return }
            UISelectionFeedbackGenerator().selectionChanged()
            withAnimation(.easeInOut(duration: 0.22)) { selectedTab = index }
        } label: {
            VStack(spacing: 5) {
                Image(systemName: symbol).font(.system(size: 17, weight: .semibold))
                Text(title).font(.system(size: 10, weight: .semibold))
            }
            .foregroundStyle(selectedTab == index ? accent : muted)
            .animation(.easeInOut(duration: 0.18), value: selectedTab)
            .frame(maxWidth: .infinity)
            .frame(height: 43)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(selectedTab == index ? .isSelected : [])
    }

    private func statusCard(_ title: String, detail: String, symbol: String, good: Bool) -> some View {
        HStack(spacing: 12) {
            Image(systemName: symbol)
                .font(.system(size: 16, weight: .semibold))
                .foregroundStyle(good ? accent : muted)
                .frame(width: 38, height: 38)
                .background((good ? accent : muted).opacity(0.11), in: RoundedRectangle(cornerRadius: 11))
            VStack(alignment: .leading, spacing: 4) {
                Text(title)
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(.primary)
                Text(detail)
                    .font(.system(size: 10, weight: .medium))
                    .foregroundStyle(muted)
                    .fixedSize(horizontal: false, vertical: true)
                    .lineSpacing(1)
            }
            Spacer(minLength: 5)
            Text(good ? "READY" : "IN PROGRESS")
                .font(.system(size: 8, weight: .heavy))
                .tracking(0.55)
                .foregroundStyle(good ? accent : muted)
                .padding(.horizontal, 8)
                .padding(.vertical, 6)
                .background((good ? accent : muted).opacity(0.10), in: Capsule())
        }
        .padding(.horizontal, 13)
        .padding(.vertical, 12)
        .background(panel, in: RoundedRectangle(cornerRadius: 15))
        .overlay(RoundedRectangle(cornerRadius: 15).stroke(line, lineWidth: 1))
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("\(title), \(good ? "Ready" : "In progress"). \(detail)")
    }

    private func packageButton(_ item: ImportedAPK) -> some View {
        Button { selectedPackage = item } label: {
            APKGridCard(item: item, accent: accent)
        }
        .buttonStyle(.plain)
        .accessibilityLabel(item.displayName)
        .accessibilityHint("Opens app details and launch controls")
        .contextMenu {
            Button {
                quickLaunchPackagePath = item.packageDirectoryURL.standardizedFileURL.path
                selectedPackage = item
            } label: {
                Label("Launch", systemImage: "play.fill")
            }
            Button(role: .destructive) {
                pendingDelete = item
            } label: {
                Label("Delete App", systemImage: "trash")
            }
        }
    }

    private func handleImport(_ result: Result<[URL], Error>) {
        switch result {
        case .success(let urls):
            guard !urls.isEmpty else { return }
            isImporting = true
            Task { @MainActor in
                var imported: [String] = []
                var failures: [String] = []

                // Each archive is prepared off the main actor and committed before
                // the next starts. One invalid file never cancels the remaining batch.
                for url in urls {
                    do {
                        try await library.importPackageAsync(from: url)
                        imported.append(url.lastPathComponent)
                    } catch {
                        failures.append("\(url.lastPathComponent): \(error.localizedDescription)")
                    }
                }

                if !imported.isEmpty { selectedTab = 1 }
                if failures.isEmpty {
                    importAlertTitle = imported.count == 1 ? "Import complete" : "Batch import complete"
                    importError = imported.count == 1
                        ? "\(imported[0]) was added to your Stride library."
                        : "\(imported.count) packages were imported successfully."
                } else if imported.isEmpty {
                    importAlertTitle = "Import failed"
                    importError = failures.joined(separator: "\n")
                } else {
                    importAlertTitle = "Import partially complete"
                    importError = "\(imported.count) imported successfully.\n\nFailed (\(failures.count)):\n" + failures.joined(separator: "\n")
                }
                isImporting = false
            }
        case .failure(let error):
            importAlertTitle = "Import failed"
            importError = error.localizedDescription
        }
    }
}


private extension Color {
    init?(hex: String) {
        let value = hex.trimmingCharacters(in: CharacterSet.alphanumerics.inverted)
        guard value.count == 6, let rgb = UInt64(value, radix: 16) else { return nil }
        self.init(.sRGB, red: Double((rgb >> 16) & 255) / 255, green: Double((rgb >> 8) & 255) / 255, blue: Double(rgb & 255) / 255, opacity: 1)
    }
    var hexString: String {
        guard let c = UIColor(self).cgColor.components, c.count >= 3 else { return "#4F46E5" }
        return String(format: "#%02X%02X%02X", Int(c[0] * 255), Int(c[1] * 255), Int(c[2] * 255))
    }
}

private struct StrideAccentOption: Identifiable {
    let name: String
    let hex: String
    var id: String { hex }
}

private enum StrideAccentPalette {
    static let colors: [StrideAccentOption] = [
        .init(name: "Amber", hex: "E8AB64"),
        .init(name: "Lime", hex: "C5F477"),
        .init(name: "Violet", hex: "A855F7"),
        .init(name: "Blue", hex: "668CFF"),
        .init(name: "Cyan", hex: "63D9E8"),
        .init(name: "Rose", hex: "F28EAD"),
        .init(name: "Red", hex: "F07878"),
        .init(name: "White", hex: "E8EAF0")
    ]
}
private struct StrideCoreMark: View {
    let size: CGFloat
    let accent: Color

    var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: size * 0.29)
                .fill(LinearGradient(colors: [accent.opacity(0.18), accent.opacity(0.045)],
                                     startPoint: .topLeading, endPoint: .bottomTrailing))
            Image(systemName: "speedometer")
                .font(.system(size: size * 0.54, weight: .bold))
                .foregroundStyle(accent)
            Image(systemName: "bolt.fill")
                .font(.system(size: size * 0.19, weight: .black))
                .foregroundStyle(.white)
                .offset(x: size * 0.17, y: size * 0.16)
        }
        .frame(width: size, height: size)
        .accessibilityLabel("Stride Dynamic Speed logo")
    }
}

private struct APKRow: View {
    let item: ImportedAPK
    let accent: Color
    let panel: Color
    let raised: Color
    let muted: Color
    let line: Color

    var body: some View {
        HStack(spacing: 13) {
            APKIconView(data: item.iconData, accent: accent, size: 49)
                .background(raised, in: RoundedRectangle(cornerRadius: 14))
                .clipShape(RoundedRectangle(cornerRadius: 14))
            VStack(alignment: .leading, spacing: 5) {
                Text(item.displayName)
                    .font(.system(size: 13, weight: .semibold))
                    .lineLimit(1)
                    .foregroundStyle(.white)
                Text("Tap to open")
                    .font(.system(size: 10, weight: .medium))
                    .foregroundStyle(muted)
                HStack(spacing: 5) {
                    Circle().fill(accent).frame(width: 5, height: 5)
                    Text("PACKAGE INSPECTED")
                        .font(.system(size: 7, weight: .heavy))
                        .kerning(0.8)
                        .foregroundStyle(accent.opacity(0.9))
                }
            }
            Spacer(minLength: 4)
            Image(systemName: "arrow.up.right")
                .font(.system(size: 11, weight: .bold))
                .foregroundStyle(muted)
                .frame(width: 29, height: 29)
                .background(raised, in: Circle())
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(panel, in: RoundedRectangle(cornerRadius: 17))
        .overlay(RoundedRectangle(cornerRadius: 17).stroke(line, lineWidth: 1))
        .contentShape(RoundedRectangle(cornerRadius: 17))
    }
}

private struct APKGridCard: View {
    let item: ImportedAPK
    let accent: Color

    var body: some View {
        VStack(spacing: 8) {
            APKIconView(data: item.iconData, accent: accent, size: 84)
                .frame(width: 84, height: 84)
            Text(item.displayName)
                .font(.system(size: 12, weight: .semibold))
                .foregroundStyle(.white)
                .lineLimit(2)
                .multilineTextAlignment(.center)
                .frame(maxWidth: .infinity)
                .frame(minHeight: 30, alignment: .top)
        }
        .frame(maxWidth: .infinity)
        .contentShape(Rectangle())
    }
}

private struct AboutStrideView: View {
    @Environment(\.dismiss) private var dismiss
    let accent: Color
    let panel: Color
    let muted: Color

    private var appVersion: String {
        let info = Bundle.main.infoDictionary ?? [:]
        let version = info["CFBundleShortVersionString"] as? String ?? "—"
        let build = info["CFBundleVersion"] as? String ?? "—"
        return "\(version) (\(build))"
    }

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()
            ScrollView(showsIndicators: false) {
                VStack(alignment: .leading, spacing: 22) {
                    HStack {
                        Text("ABOUT STRIDE")
                            .font(.system(size: 11, weight: .heavy))
                            .tracking(1.4)
                            .foregroundStyle(muted)
                        Spacer()
                        Button("Done") { dismiss() }
                            .font(.system(size: 13, weight: .bold))
                            .foregroundStyle(accent)
                    }

                    VStack(alignment: .leading, spacing: 12) {
                        StrideCoreMark(size: 76, accent: accent)
                        Text("Stride")
                            .font(.system(size: 34, weight: .black, design: .rounded))
                            .foregroundStyle(.white)
                        Text("An experimental Android compatibility layer for iOS, focused on inspecting and executing Android app packages through native runtime components.")
                            .font(.system(size: 13, weight: .medium))
                            .foregroundStyle(muted)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .padding(.top, 12)

                    VStack(alignment: .leading, spacing: 12) {
                        HStack(spacing: 12) {
                            ZStack {
                                Circle().fill(accent.opacity(0.14))
                                Image(systemName: "person.crop.circle.fill")
                                    .font(.system(size: 25, weight: .medium))
                                    .foregroundStyle(accent)
                            }
                            .frame(width: 48, height: 48)
                            VStack(alignment: .leading, spacing: 4) {
                                Text("CREATED BY")
                                    .font(.system(size: 8, weight: .heavy))
                                    .tracking(1.2)
                                    .foregroundStyle(muted)
                                Text("AhmiiDev")
                                    .font(.system(size: 18, weight: .bold, design: .rounded))
                                    .foregroundStyle(accent)
                                Text("Original project creator & developer")
                                    .font(.system(size: 10, weight: .medium))
                                    .foregroundStyle(muted)
                            }
                            Spacer(minLength: 0)
                        }
                        Divider().overlay(Color.white.opacity(0.07))
                        Text("© 2026 AhmiiDev. Stride project attribution.")
                            .font(.system(size: 10, weight: .medium))
                            .foregroundStyle(muted)
                    }
                    .padding(16)
                    .background(panel, in: RoundedRectangle(cornerRadius: 18))
                    .overlay(RoundedRectangle(cornerRadius: 18).stroke(accent.opacity(0.22), lineWidth: 1))

                    VStack(alignment: .leading, spacing: 12) {
                        aboutRow("Execution model", "Native iOS runtime components")
                        aboutRow("Package formats", "APK · XAPK · APKS · APKM")
                        aboutRow("Compatibility", "Experimental; app support requires real-device verification")
                        aboutRow("App version", appVersion)
                    }
                    .padding(16)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(panel, in: RoundedRectangle(cornerRadius: 18))

                    Link(destination: URL(string: "https://github.com/strideproject77-lgtm/Stride-Official")!) {
                        HStack(spacing: 10) {
                            Image(systemName: "chevron.left.forwardslash.chevron.right")
                                .font(.system(size: 15, weight: .bold))
                            Text("View Stride on GitHub")
                                .font(.system(size: 12, weight: .bold))
                            Spacer()
                            Image(systemName: "arrow.up.right")
                                .font(.system(size: 10, weight: .bold))
                        }
                        .foregroundStyle(accent)
                        .padding(15)
                        .background(accent.opacity(0.10), in: RoundedRectangle(cornerRadius: 14))
                        .overlay(RoundedRectangle(cornerRadius: 14).stroke(accent.opacity(0.2), lineWidth: 1))
                    }

                    Text("STRIDE · EXPERIMENTAL BUILD")
                        .font(.system(size: 9, weight: .bold))
                        .tracking(1.1)
                        .foregroundStyle(muted.opacity(0.75))
                        .frame(maxWidth: .infinity)
                        .padding(.top, 4)
                }
                .padding(22)
            }
        }
        .preferredColorScheme(.dark)
    }

    private func aboutRow(_ title: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            Text(title.uppercased())
                .font(.system(size: 8, weight: .heavy))
                .tracking(1)
                .foregroundStyle(muted)
            Text(value)
                .font(.system(size: 12, weight: .semibold))
                .foregroundStyle(.white)
        }
    }
}
private struct APKDetailSheet: View {
    @State private var showingLogShare = false
    @State private var showingSessionLogs = false
    @State private var showingPackageAnalysis = false
    @State private var showingExecutionScreen = false
    @State private var showingAppSwitcher = false
    @State private var isRuntimePaused = false
    @State private var isFloatingGuestWindow = false
    @State private var floatingWindowOffset = CGSize.zero
    @State private var floatingWindowScale: CGFloat = 0.72
    @AppStorage("stride.multitasking.backgroundPolicy") private var backgroundRuntimePolicy = "pause"
    @State private var didAutoLaunch = false
    @State private var isExecutionChromeHidden = false
    @State private var launchTask: Task<Void, Never>?
    @State private var frameScheduler: GuestFrameScheduler?
    @State private var guestFramebufferData: Data?
    @State private var guestFramebufferWidth = 0
    @State private var guestFramebufferHeight = 0
    @State private var guestTouchActive = false
    @State private var touchResponseMilliseconds: Double?
    @State private var liveGuestFPS: Float?
    /// True when guest cycles complete normally but the guest presented no new frame this second (static scene).
    @State private var liveGuestIdle = false
    @State private var liveFrameMilliseconds: Float?
    @State private var guestPumpInFlight = false
    @State private var liveResourceSnapshot: StrideResourceSnapshot?
    @State private var lastGuestTouchDiagnostic = ""
    @State private var showingGuestKeyboard = false
    @State private var guestInputText = ""
    @FocusState private var guestKeyboardFocused: Bool
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var scenePhase
    @ObservedObject private var diagnostics = StrideDiagnostics.shared
    let item: ImportedAPK
    @State private var isExecuting = false
    @State private var executionResult: APKExecutionResult?
    @State private var executionError: String?
    @State private var sessionLogLines: [String] = []
    @State private var logExportURL: URL?
    @State private var diagnosticReportURL: URL?
    @State private var didFinalizeDiagnosticReport = false
    @State private var hasStartedDiagnosticSession = false
    @State private var lastGuestDiagnosticLineCount = 0
    @State private var guestDiagnosticPollTicks = 0
    @State private var lastRunLabel = "No previous launch recorded"
    @State private var selectedExecutionModeRaw = "default"
    @State private var showingJitUnavailableAlert = false
    @State private var jitUnavailableDetail = ""
    /// One-shot: set by "Launch JIT-less anyway"; never changes the saved mode for the app.
    @State private var jitlessFallbackOnce = false
    @State private var showingHeavyAppAlert = false
    @State private var isPreparingLaunch = false
    @State private var heavyAppDetail = ""
    @State private var appNativeProfile: AppNativeProfile?
    @State private var activeExecutionMode: StrideExecutionMode = .jitless
    @State private var slowRunMonitor = SlowRunMonitor()
    @State private var slowRunAlert: SlowRunMonitor.Alert?
    @State private var showingIdentitySettings = false
    let accent: Color
    let canvas: Color
    let panel: Color
    let raised: Color
    let muted: Color
    var autoLaunchOnAppear: Bool = false

    private var executionWindowSafeAreaInsets: UIEdgeInsets {
        UIApplication.shared.connectedScenes
            .compactMap { $0 as? UIWindowScene }
            .flatMap(\.windows)
            .first(where: \.isKeyWindow)?.safeAreaInsets ?? .zero
    }

    private var packageSizeLabel: String {
        let manager = FileManager.default
        let root = item.packageDirectoryURL
        var total: Int64 = 0
        var directory: ObjCBool = false
        if manager.fileExists(atPath: root.path, isDirectory: &directory), directory.boolValue,
           let iterator = manager.enumerator(at: root, includingPropertiesForKeys: [.isRegularFileKey, .fileSizeKey], options: [.skipsHiddenFiles]) {
            for case let url as URL in iterator {
                guard let values = try? url.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey]), values.isRegularFile == true else { continue }
                total += Int64(values.fileSize ?? 0)
            }
        } else {
            total = Int64((try? root.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0)
        }
        return total > 0 ? ByteCountFormatter.string(fromByteCount: total, countStyle: .file) : "Unknown size"
    }

    private var lastPlayedLabel: String {
        let key = "stride.lastPlayed.\(item.packageDirectoryURL.standardizedFileURL.path)"
        guard let date = UserDefaults.standard.object(forKey: key) as? Date else { return "Never played" }
        return date.formatted(date: .abbreviated, time: .shortened)
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack {
                Text("APP OVERVIEW")
                    .font(.system(size: 9, weight: .heavy))
                    .kerning(1.5)
                    .foregroundStyle(muted)
                Spacer()
                Button { dismiss() } label: {
                    Image(systemName: "xmark")
                        .font(.system(size: 11, weight: .bold))
                        .foregroundStyle(.white)
                        .frame(width: 33, height: 33)
                        .background(raised, in: Circle())
                }
                .buttonStyle(.plain)
                .accessibilityLabel("Close package details")
            }
            .padding(.horizontal, 20)
            .padding(.top, 17)
            .padding(.bottom, 10)

            ScrollView(showsIndicators: false) {
                VStack(alignment: .leading, spacing: 18) {
                    HStack(alignment: .center, spacing: 15) {
                        APKIconView(data: item.iconData, accent: accent, size: 86)
                            .background(raised, in: RoundedRectangle(cornerRadius: 20))
                            .clipShape(RoundedRectangle(cornerRadius: 20))
                        VStack(alignment: .leading, spacing: 7) {
                            Text(item.displayName)
                                .font(.system(size: 22, weight: .bold, design: .rounded))
                                .lineLimit(2)
                                .fixedSize(horizontal: false, vertical: true)
                            Text("Package information")
                                .font(.system(size: 11, weight: .medium))
                                .foregroundStyle(muted)
                            HStack(spacing: 7) {
                                Label(packageSizeLabel, systemImage: "internaldrive")
                                Label(lastPlayedLabel, systemImage: "clock")
                            }
                            .font(.system(size: 9, weight: .medium))
                            .foregroundStyle(muted)
                            .lineLimit(1)
                            Button { startGame() } label: {
                                HStack(spacing: 8) {
                                    if isExecuting || isPreparingLaunch {
                                        ProgressView().tint(.black)
                                        Text("Preparing…")
                                    } else {
                                        Image(systemName: "play.fill")
                                        Text("Launch")
                                    }
                                }
                                .font(.system(size: 14, weight: .semibold))
                                .foregroundStyle(Color.black)
                                .padding(.horizontal, 19)
                                .frame(height: 42)
                                .background(
                                    LinearGradient(colors: [accent, accent.opacity(0.84)],
                                                   startPoint: .topLeading, endPoint: .bottomTrailing),
                                    in: Capsule()
                                )
                                .overlay(Capsule().stroke(Color.white.opacity(0.20), lineWidth: 1))
                            }
                            .buttonStyle(.plain)
                            .disabled(isExecuting)
                            .accessibilityLabel(isExecuting ? "Launching app" : "Launch app")
                        }
                        Spacer(minLength: 0)
                    }
                    DisclosureGroup(isExpanded: $showingPackageAnalysis) {
                        VStack(spacing: 0) {
                            detailRow("Archive", value: item.inspection.isValidPackage ? "Valid APK" : "Invalid", symbol: "archivebox")
                            Divider().overlay(Color.white.opacity(0.05))
                            detailRow("Manifest", value: item.inspection.hasAndroidManifest ? "Found" : "Missing", symbol: "doc.text")
                            Divider().overlay(Color.white.opacity(0.05))
                            detailRow("DEX files", value: item.inspection.hasDEX ? "\(item.inspection.analyzedDexFileCount)/\(item.inspection.dexFileCount) analyzed" : "None found", symbol: "curlybraces")
                            Divider().overlay(Color.white.opacity(0.05))
                            detailRow("DEX classes", value: "\(item.inspection.dexClassCount)", symbol: "square.stack.3d.up")
                            Divider().overlay(Color.white.opacity(0.05))
                            detailRow("DEX methods", value: "\(item.inspection.dexMethodCount)", symbol: "function")
                            if item.inspection.skippedDexFileCount > 0 {
                                Divider().overlay(Color.white.opacity(0.05))
                                detailRow("DEX files skipped", value: "\(item.inspection.skippedDexFileCount)", symbol: "exclamationmark.triangle")
                            }
                            Divider().overlay(Color.white.opacity(0.05))
                            detailRow("Resource table", value: item.inspection.hasResourceTable ? "Found" : "Not found", symbol: "square.grid.3x3")
                            Divider().overlay(Color.white.opacity(0.05))
                            detailRow("Archive entries", value: "\(item.inspection.archiveEntryCount)", symbol: "list.number")
                            Divider().overlay(Color.white.opacity(0.05))
                            VStack(alignment: .leading, spacing: 10) {
                                Text("NATIVE ARCHITECTURES")
                                    .font(.system(size: 9, weight: .heavy)).kerning(1.2).foregroundStyle(muted)
                                if item.inspection.nativeABIs.isEmpty {
                                    Text("No native libraries detected")
                                        .font(.system(size: 12, weight: .medium)).foregroundStyle(muted)
                                } else {
                                    FlowABIList(values: item.inspection.nativeABIs, accent: accent, raised: raised)
                                }
                            }
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(.vertical, 13)
                        }
                        .padding(.horizontal, 15)
                    } label: {
                        HStack(spacing: 12) {
                            Image(systemName: "doc.text.magnifyingglass")
                                .font(.system(size: 16, weight: .semibold)).foregroundStyle(accent)
                                .frame(width: 38, height: 38)
                                .background(accent.opacity(0.12), in: RoundedRectangle(cornerRadius: 11))
                            VStack(alignment: .leading, spacing: 4) {
                                Text("Package Analysis").font(.system(size: 13, weight: .bold)).foregroundStyle(.white)
                                Text("DEX, manifest, resources and native architecture")
                                    .font(.system(size: 10, weight: .medium)).foregroundStyle(muted)
                            }
                            Spacer(minLength: 6)
                        }
                        .contentShape(Rectangle())
                    }
                    .tint(accent)
                    .padding(14)
                    .background(panel, in: RoundedRectangle(cornerRadius: 18))
                    .overlay(RoundedRectangle(cornerRadius: 18).stroke(Color.white.opacity(0.075), lineWidth: 1))

                    VStack(alignment: .leading, spacing: 10) {
                        VStack(alignment: .leading, spacing: 8) {
                            Text("EXECUTION MODE")
                                .font(.system(size: 9, weight: .heavy)).tracking(1.2).foregroundStyle(muted)
                            Picker("Execution mode", selection: $selectedExecutionModeRaw) {
                                Text("Use global default").tag("default")
                                ForEach(StrideExecutionMode.allCases) { mode in
                                    Text(mode.shortTitle).tag(mode.rawValue)
                                }
                            }
                            .pickerStyle(.menu)
                            .tint(accent)
                            Text(StrideExecutionMode.fromStored(selectedExecutionModeRaw)?.detail ?? StrideExecutionMode.jitless.detail)
                                .font(.system(size: 10, weight: .medium)).foregroundStyle(muted)
                            Text("This setting applies only to this app. Choose Default to follow the global setting.")
                                .font(.system(size: 9, weight: .medium)).foregroundStyle(muted)
                        }
                        .padding(13)
                        .background(panel, in: RoundedRectangle(cornerRadius: 14))
                        .onChange(of: selectedExecutionModeRaw, perform: { newValue in
                            if newValue == "default" {
                                StrideExecutionPreferences.clearOverride(for: item.fileURL)
                            } else if let mode = StrideExecutionMode.fromStored(newValue) {
                                StrideExecutionPreferences.setOverride(mode, for: item.fileURL)
                            }
                        })
                        HStack {
                            VStack(alignment: .leading, spacing: 3) {
                                Text("How was this app run last time?")
                                    .font(.system(size: 13, weight: .bold))
                                    .foregroundStyle(.white)
                                Text(lastRunLabel)
                                    .font(.system(size: 10, weight: .medium))
                                    .foregroundStyle(muted)
                            }
                            Spacer()
                            Image(systemName: "clock.arrow.circlepath").foregroundStyle(accent)
                        }
                        Button { showingSessionLogs = true } label: {
                            HStack(spacing: 12) {
                                Image(systemName: "doc.text.magnifyingglass")
                                    .font(.system(size: 16, weight: .semibold)).foregroundStyle(accent)
                                    .frame(width: 38, height: 38).background(accent.opacity(0.12), in: RoundedRectangle(cornerRadius: 11))
                                VStack(alignment: .leading, spacing: 3) {
                                    Text("Session Logs").font(.system(size: 13, weight: .bold)).foregroundStyle(.white)
                                    Text("View this game's launch history, copy or export")
                                        .font(.system(size: 10, weight: .medium)).foregroundStyle(muted)
                                }
                                Spacer()
                                Text(String(sessionLogLines.count)).font(.system(size: 10, weight: .semibold)).foregroundStyle(muted)
                                Image(systemName: "chevron.right").font(.system(size: 10, weight: .bold)).foregroundStyle(muted)
                            }.padding(14).contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .background(panel, in: RoundedRectangle(cornerRadius: 16))
                        .overlay(RoundedRectangle(cornerRadius: 16).stroke(Color.white.opacity(0.075), lineWidth: 1))
                    }
                    if let res = executionResult {
                        VStack(alignment: .leading, spacing: 7) {
                            HStack {
                                Image(systemName: (res.statusCode == 0 || res.statusCode == 5) ? "checkmark.circle.fill" : "exclamationmark.triangle.fill")
                                    .foregroundStyle((res.statusCode == 0 || res.statusCode == 5) ? accent : .red)
                                Text((res.statusCode == 0 || res.statusCode == 5) ? "Runtime report" : "Startup blocked")
                                    .font(.system(size: 13, weight: .bold))
                            }
                            Text("Launch result: \((res.statusCode == 0 || res.statusCode == 5) ? "Lifecycle reached" : "Lifecycle incomplete") · State: \(res.lifecycleState)")
                                .font(.system(size: 10, weight: .medium))
                                .foregroundStyle(muted)
                            Text("Classes: \(res.totalClassesLoaded) · Instructions: \(res.instructionsExecuted) · Missing APIs: \(res.missingApisCount)")
                                .font(.system(size: 10, weight: .medium))
                                .foregroundStyle(muted)
                            if res.instructionsExecuted == 0 {
                                Text("No guest bytecode executed. Open Session Logs to inspect the first unresolved framework call.")
                                    .font(.system(size: 10, weight: .semibold))
                                    .foregroundStyle((res.statusCode == 0 || res.statusCode == 5) ? muted : .red.opacity(0.9))
                            }
                            if let blocker = sessionLogLines.first(where: { $0.contains("[MISSING_API]") }) {
                                VStack(alignment: .leading, spacing: 4) {
                                    Text("FIRST STARTUP BLOCKER")
                                        .font(.system(size: 8, weight: .heavy))
                                        .tracking(0.8)
                                        .foregroundStyle(.red.opacity(0.9))
                                    HStack(alignment: .top, spacing: 8) {
                                        Text(blocker.replacingOccurrences(of: "[RUNTIME] ", with: ""))
                                            .font(.system(size: 9, weight: .medium, design: .monospaced))
                                            .foregroundStyle(muted)
                                            .lineLimit(4)
                                            .textSelection(.enabled)
                                        Spacer(minLength: 0)
                                        Button {
                                            UIPasteboard.general.string = blocker.replacingOccurrences(of: "[RUNTIME] ", with: "")
                                        } label: {
                                            Label("Copy", systemImage: "doc.on.doc")
                                                .font(.system(size: 9, weight: .bold))
                                                .foregroundStyle(.white)
                                                .padding(.horizontal, 8)
                                                .padding(.vertical, 6)
                                                .background(Color.red.opacity(0.18), in: Capsule())
                                        }
                                        .buttonStyle(.plain)
                                        .accessibilityLabel("Copy first startup blocker")
                                    }
                                }
                                .padding(9)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(Color.red.opacity(0.07), in: RoundedRectangle(cornerRadius: 9))
                            }
                            Text("Performance: \(String(format: "%.1f", res.averageFps)) FPS · RAM: \(res.heapAllocatedBytes / 1024) KB")
                                .font(.system(size: 10, weight: .medium))
                                .foregroundStyle(muted)
                        }
                        .padding(14)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(((res.statusCode == 0 || res.statusCode == 5) ? accent : Color.red).opacity(0.09), in: RoundedRectangle(cornerRadius: 14))
                    } else if let err = executionError {
                        VStack(alignment: .leading, spacing: 6) {
                            HStack {
                                Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(.red)
                                Text("Runtime launch error").font(.system(size: 13, weight: .bold))
                            }
                            Text(err).font(.system(size: 11, weight: .medium)).foregroundStyle(muted)
                        }
                        .padding(14)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(Color.red.opacity(0.09), in: RoundedRectangle(cornerRadius: 14))
                    }
                }
                .padding(.horizontal, 20)
                .padding(.top, 12)
                .padding(.bottom, 30)
            }
        }
        .background(canvas.ignoresSafeArea())
        .background(canvas.ignoresSafeArea())
        // Alerts and the log share sheet must live on the app detail screen. They used to be attached
        // to `executionScreen`, which is not on screen until launch succeeds, so the heavy-app alert
        // could never appear and the launch sat at "Waiting for heavy-app confirmation".
        .sheet(isPresented: $showingLogShare) { if let logExportURL { ActivityViewController(activityItems: [logExportURL]) } }
        .background(Color.clear.alert("Heavy native app", isPresented: $showingHeavyAppAlert) {
            Button("Launch anyway") {
                StrideExecutionPreferences.acknowledgeHeavyWarning(for: item.fileURL)
                writeLaunchGateLog("Heavy-app warning: user chose Launch anyway (JIT-less)")
                startGameAfterAlertDismissal()
            }
            Button("Use JIT mode") {
                StrideExecutionPreferences.setOverride(.jit, for: item.fileURL)
                selectedExecutionModeRaw = StrideExecutionMode.jit.rawValue
                writeLaunchGateLog("Heavy-app warning: user chose Use JIT mode")
                startGameAfterAlertDismissal()
            }
            Button("Save log only") {
                writeLaunchGateLog("Heavy-app warning shown; user saved the launch log without launching", share: true)
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("This app uses heavy native code. JIT-less mode may run slowly. Enable JIT for best results. \(heavyAppDetail)")
        })
        .background(Color.clear.alert("JIT is not enabled", isPresented: $showingJitUnavailableAlert) {
            Button("Launch JIT-less anyway") {
                // Only this launch falls back; the app keeps its JIT preference.
                jitlessFallbackOnce = true
                writeLaunchGateLog("JIT unavailable: user chose JIT-less fallback for this launch")
                startGameAfterAlertDismissal()
            }
            Button("Save log only") {
                writeLaunchGateLog("JIT unavailable; user saved the launch log without launching", share: true)
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("Enable JIT with your JIT enabler, then retry. \(jitUnavailableDetail)")
        })
        .fullScreenCover(isPresented: $showingExecutionScreen) {
            executionScreen
                .statusBarHidden(true)
                .interactiveDismissDisabled(true)
        }
        .sheet(isPresented: $showingSessionLogs) {
            NavigationView {
                VStack(alignment: .leading, spacing: 12) {
                    HStack {
                        Text(item.displayName).font(.system(size: 13, weight: .semibold)).foregroundStyle(muted)
                        Spacer()
                        Text(String(sessionLogLines.count) + " lines").font(.system(size: 10, weight: .medium)).foregroundStyle(muted)
                    }
                    HStack(spacing: 8) {
                        Button { exportCompleteDiagnosticReport() } label: {
                            Label("Report", systemImage: "doc.badge.gearshape")
                                .font(.system(size: 12, weight: .semibold))
                                .foregroundStyle(Color.black)
                                .frame(maxWidth: .infinity)
                                .frame(height: 44)
                                .background(accent, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel("Export Complete Diagnostic Report")
                        .disabled(!hasStartedDiagnosticSession && diagnosticReportURL == nil)
                        .opacity(!hasStartedDiagnosticSession && diagnosticReportURL == nil ? 0.45 : 1)

                        Button { copySessionLog() } label: {
                            Label("Copy", systemImage: "doc.on.doc")
                                .font(.system(size: 12, weight: .medium))
                                .foregroundStyle(.white)
                                .frame(maxWidth: .infinity)
                                .frame(height: 44)
                                .background(raised, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel("Copy Raw Log")

                        Button { exportSessionLog() } label: {
                            Label("Export", systemImage: "square.and.arrow.up")
                                .font(.system(size: 12, weight: .medium))
                                .foregroundStyle(.white)
                                .frame(maxWidth: .infinity)
                                .frame(height: 44)
                                .background(raised, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel("Export Raw Log")
                    }
                    ScrollView {
                        LazyVStack(alignment: .leading, spacing: 6) {
                            if sessionLogLines.isEmpty {
                                Text("No session logs saved for this app yet.")
                                    .font(.system(size: 12, weight: .medium)).foregroundStyle(muted)
                                    .frame(maxWidth: .infinity, alignment: .leading).padding(.top, 18)
                            } else {
                                ForEach(Array(sessionLogLines.suffix(300).enumerated()), id: \.offset) { _, line in
                                    Text(line).font(.system(size: 10, design: .monospaced))
                                        .foregroundStyle(line.contains("[ERROR]") || line.contains("[CRASH]") || line.contains("FAILED") ? Color.red : muted)
                                        .frame(maxWidth: .infinity, alignment: .leading).textSelection(.enabled)
                                }
                            }
                        }
                    }
                    .padding(12).background(raised, in: RoundedRectangle(cornerRadius: 12))
                }
                .padding(16).background(canvas.ignoresSafeArea())
                .navigationTitle("Session Logs")
                .navigationBarTitleDisplayMode(.inline)
                .navigationBarItems(trailing: Button("Done") { showingSessionLogs = false }.foregroundColor(accent))
            }
            .preferredColorScheme(.dark)
        }
        .onAppear {
            loadPreviousSession()
            diagnosticReportURL = diagnostics.latestDiagnosticReportURL(apkName: item.displayName)
            if autoLaunchOnAppear && !didAutoLaunch {
                didAutoLaunch = true
                DispatchQueue.main.asyncAfter(deadline: .now() + 0.25) { startGame() }
            }
        }
        .onChange(of: scenePhase) { phase in
            guard showingExecutionScreen else { return }
            switch phase {
            case .active:
                appendSessionLog("[HOST] Stride returned to foreground")
                if backgroundRuntimePolicy == "pause", isRuntimePaused { resumeGuestFramePump() }
            case .inactive:
                appendSessionLog("[HOST] Stride became inactive; guest session is retained")
            case .background:
                switch backgroundRuntimePolicy {
                case "close":
                    appendSessionLog("[HOST] Background policy=close; releasing guest session")
                    closeExecutionSession()
                case "keep":
                    appendSessionLog("[HOST] Background policy=keep; scheduler retained; iOS may still suspend Stride")
                default:
                    appendSessionLog("[HOST] Background policy=pause; stopping guest frame pump until foreground")
                    pauseGuestFramePump()
                }
            @unknown default:
                appendSessionLog("[HOST] Host scene phase changed; guest session remains retained")
            }
        }
    }

    private var executionScreen: some View {
        // GeometryReader is the viewport authority for the guest session. The
        // previous layout ignored safe areas only on the framebuffer child;
        // its parent ZStack still received the safe-area-constrained proposal.
        // That left the guest canvas at a narrower 9:16 size on notched iPhones.
        GeometryReader { viewport in
            ZStack(alignment: .top) {
                Color.black

                if isFloatingGuestWindow {
                    VStack {
                        Spacer(minLength: 30)
                        HStack {
                            Spacer(minLength: 18)
                            VStack(spacing: 0) {
                                HStack {
                                    Text(item.displayName).font(.system(size: 10, weight: .bold)).lineLimit(1)
                                    Spacer()
                                    Button { isFloatingGuestWindow = false; floatingWindowOffset = .zero } label: {
                                        Image(systemName: "arrow.up.left.and.arrow.down.right").font(.system(size: 10, weight: .bold))
                                    }.buttonStyle(.plain)
                                }.padding(9).background(.ultraThinMaterial)
                                guestFramebufferSurface.frame(height: max(190, viewport.size.height * 0.34))
                                    .clipShape(RoundedRectangle(cornerRadius: 15))
                                    .onTapGesture { isFloatingGuestWindow = false; floatingWindowOffset = .zero }
                                Slider(value: $floatingWindowScale, in: 0.55...0.95)
                                    .tint(accent).padding(.horizontal, 12).padding(.vertical, 5)
                            }
                            .frame(width: viewport.size.width * floatingWindowScale)
                            .background(Color.black.opacity(0.92), in: RoundedRectangle(cornerRadius: 18))
                            .overlay(RoundedRectangle(cornerRadius: 18).stroke(Color.white.opacity(0.2), lineWidth: 1))
                            .offset(floatingWindowOffset)
                            .gesture(DragGesture().onChanged { floatingWindowOffset = $0.translation })
                            Spacer(minLength: 18)
                        }
                        Spacer()
                    }.transition(.scale.combined(with: .opacity))
                } else {
                    guestFramebufferSurface.frame(width: viewport.size.width, height: viewport.size.height)
                        .overlay { guestTouchSurface.frame(width: viewport.size.width, height: viewport.size.height) }
                }
                if isRuntimePaused {
                    VStack(spacing: 10) {
                        Image(systemName: "pause.circle.fill").font(.system(size: 38))
                        Text("Guest paused").font(.system(size: 16, weight: .bold))
                        Button("Resume") { resumeGuestFramePump() }
                            .font(.system(size: 13, weight: .bold)).padding(.horizontal, 18).padding(.vertical, 9)
                            .background(accent, in: Capsule()).foregroundStyle(.black)
                    }.padding(22).background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 20))
                        .transition(.opacity)
                }
                if showingAppSwitcher {
                    appSwitcherOverlay.transition(.opacity.combined(with: .scale(scale: 0.96))).zIndex(100)
                }

                if let slow = slowRunAlert {
                    VStack {
                        Spacer()
                        HStack(spacing: 10) {
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Slow in JIT-less. Try JIT mode.")
                                    .font(.system(size: 12, weight: .bold)).foregroundStyle(.white)
                                Text(String(format: "Measured %.1f FPS · %.0f ms/frame · %d s", slow.averageFPS, slow.averageFrameMilliseconds, Int(slow.windowSeconds)))
                                    .font(.system(size: 10, weight: .medium)).foregroundStyle(.white.opacity(0.8))
                            }
                            Spacer(minLength: 6)
                            Button("Use JIT") {
                                StrideExecutionPreferences.setOverride(.jit, for: item.fileURL)
                                selectedExecutionModeRaw = StrideExecutionMode.jit.rawValue
                                slowRunAlert = nil
                                closeExecutionSession()
                            }
                            .font(.system(size: 12, weight: .bold)).foregroundStyle(.black)
                            .padding(.horizontal, 12).frame(height: 32)
                            .background(accent, in: Capsule())
                            Button { slowRunAlert = nil } label: {
                                Image(systemName: "xmark").font(.system(size: 11, weight: .bold)).foregroundStyle(.white.opacity(0.8))
                                    .frame(width: 32, height: 32)
                            }
                        }
                        .padding(.horizontal, 14).padding(.vertical, 10)
                        .background(Color.black.opacity(0.82), in: RoundedRectangle(cornerRadius: 14))
                        .padding(.horizontal, 12).padding(.bottom, 18)
                    }
                }

                if !isExecutionChromeHidden {
                    VStack(spacing: 6) {
                        HStack(spacing: 6) {
                            Button { showingAppSwitcher = true } label: {
                                Image(systemName: "rectangle.3.group").font(.system(size: 14, weight: .semibold))
                                    .foregroundStyle(.white).frame(minWidth: 40, minHeight: 44)
                            }.buttonStyle(.plain).accessibilityLabel("Open Stride App Switcher")
                            Button { isFloatingGuestWindow.toggle(); floatingWindowOffset = .zero } label: {
                                Image(systemName: isFloatingGuestWindow ? "arrow.up.left.and.arrow.down.right" : "macwindow")
                                    .font(.system(size: 14, weight: .semibold)).foregroundStyle(.white).frame(minWidth: 40, minHeight: 44)
                            }.buttonStyle(.plain).accessibilityLabel("Toggle floating guest window")
                            Button { isRuntimePaused ? resumeGuestFramePump() : pauseGuestFramePump() } label: {
                                Image(systemName: isRuntimePaused ? "play.fill" : "pause.fill")
                                    .font(.system(size: 14, weight: .semibold)).foregroundStyle(.white).frame(minWidth: 40, minHeight: 44)
                            }.buttonStyle(.plain).accessibilityLabel(isRuntimePaused ? "Resume guest" : "Pause guest")
                            Button { closeExecutionSession() } label: {
                                HStack(spacing: 5) {
                                    Image(systemName: "xmark").font(.system(size: 11, weight: .bold))
                                    Text("Close").font(.system(size: 12, weight: .semibold))
                                }.foregroundStyle(.white)
                                    .frame(minWidth: 44, minHeight: 44).contentShape(Rectangle())
                            }.buttonStyle(.plain)
                            Circle().fill(executionStatusColor).frame(width: 7, height: 7)
                            Text(executionStatusText).font(.system(size: 10, weight: .semibold))
                                .foregroundStyle(.white.opacity(0.88)).lineLimit(1).minimumScaleFactor(0.75)
                            Spacer(minLength: 6)
                            executionMetric("FPS", value: liveFPSLabel)
                            executionMetric("MS", value: liveFrameMillisecondsLabel)
                            Button { guestInputText = ""; showingGuestKeyboard = true; guestKeyboardFocused = true } label: {
                                Image(systemName: "keyboard").font(.system(size: 14, weight: .medium))
                                    .foregroundStyle(.white.opacity(0.85)).frame(minWidth: 44, minHeight: 44)
                                    .contentShape(Rectangle())
                            }.buttonStyle(.plain).accessibilityLabel("Open guest text keyboard")
                            Button { withAnimation(.easeInOut(duration: 0.18)) { isExecutionChromeHidden = true } } label: {
                                Image(systemName: "eye.slash").font(.system(size: 14, weight: .medium))
                                    .foregroundStyle(.white.opacity(0.85)).frame(minWidth: 44, minHeight: 44)
                                    .contentShape(Rectangle())
                            }.buttonStyle(.plain).accessibilityLabel("Hide execution status bar")
                        }
                        HStack(spacing: 10) {
                            Text("DEVICE \(resourceMemoryLabel(liveResourceSnapshot?.totalBytes))")
                            Text("HEADROOM \(resourceMemoryLabel(liveResourceSnapshot?.availableBytes))")
                            Text("STRIDE \(resourceMemoryLabel(liveResourceSnapshot?.residentBytes))")
                            Text("CPU \(liveResourceSnapshot?.cpuPercent.map { String(format: "%.0f%%", $0) } ?? "--")")
                            Spacer(minLength: 0)
                            HStack(spacing: 4) {
                                Circle().fill(performanceStatusColor).frame(width: 6, height: 6)
                                Text(performanceStatusLabel).font(.system(size: 8, weight: .heavy))
                            }.foregroundStyle(performanceStatusColor)
                        }
                        .font(.system(size: 7, weight: .bold, design: .monospaced))
                        .foregroundStyle(.white.opacity(0.78))
                        .lineLimit(1).minimumScaleFactor(0.65)
                    }
                    .padding(.horizontal, max(executionWindowSafeAreaInsets.left, executionWindowSafeAreaInsets.right) + 14)
                    .padding(.top, executionWindowSafeAreaInsets.top + 8)
                    .padding(.bottom, 8)
                    .background(.ultraThinMaterial).background(Color.black.opacity(0.56))
                    .contentShape(Rectangle())
                    .allowsHitTesting(true)
                    .zIndex(20)
                    .transition(.move(edge: .top).combined(with: .opacity))
                }
            }
            .frame(width: viewport.size.width, height: viewport.size.height)
            .background(Color.black)
        }
        .ignoresSafeArea()
        .statusBarHidden(true)
        .overlay(alignment: .bottom) {
            if showingGuestKeyboard {
                HStack(spacing: 8) {
                    TextField("Type into Android app", text: $guestInputText)
                        .textFieldStyle(.roundedBorder).focused($guestKeyboardFocused).submitLabel(.done)
                        .onSubmit { showingGuestKeyboard = false; guestKeyboardFocused = false }
                    Button("Done") { showingGuestKeyboard = false; guestKeyboardFocused = false }
                        .font(.system(size: 13, weight: .semibold))
                }.padding(12).background(Color(white: 0.08))
                    .onChange(of: guestInputText) { newValue in
                        guard let session = executionResult?.session else { return }
                        session.setFocusedGuestTextAsync(newValue) { status in
                            if status == 4 { appendSessionLog("[INPUT] Keyboard text ignored: tap an Android EditText first") }
                            else if status != 0 { appendSessionLog("[INPUT] Guest text injection failed (status=\(status))") }
                        }
                    }
            }
        }
        .contentShape(Rectangle())
        .background {
            ThreeFingerTouchToggle { withAnimation(.easeInOut(duration: 0.18)) { isExecutionChromeHidden.toggle() } }
                .frame(width: 0, height: 0).allowsHitTesting(false)
        }
        .preferredColorScheme(.dark)
        .onAppear { selectedExecutionModeRaw = StrideExecutionPreferences.override(for: item.fileURL)?.rawValue ?? "default" }
        .sheet(isPresented: $showingIdentitySettings) {
            DeveloperIdentitySettingsView(accent: accent, background: canvas, panel: panel, muted: muted)
        }
    }

    private var appSwitcherOverlay: some View {
        ZStack {
            Color.black.opacity(0.72).ignoresSafeArea().onTapGesture {
                withAnimation(.spring(response: 0.34, dampingFraction: 0.86)) { showingAppSwitcher = false }
            }
            VStack(spacing: 18) {
                HStack {
                    Text("APP SWITCHER").font(.system(size: 11, weight: .heavy)).tracking(1.4)
                    Spacer()
                    Button { withAnimation(.spring(response: 0.34, dampingFraction: 0.86)) { showingAppSwitcher = false } } label: {
                        Image(systemName: "xmark").font(.system(size: 12, weight: .bold))
                            .frame(width: 32, height: 32).background(Color.white.opacity(0.13), in: Circle())
                    }.buttonStyle(.plain)
                }
                VStack(alignment: .leading, spacing: 10) {
                    HStack {
                        APKIconView(data: item.iconData, accent: accent, size: 38)
                        VStack(alignment: .leading, spacing: 3) {
                            Text(item.displayName).font(.system(size: 15, weight: .bold)).lineLimit(1)
                            Text(isRuntimePaused ? "Paused" : executionStatusText).font(.system(size: 10, weight: .medium)).foregroundStyle(muted)
                        }
                        Spacer()
                        Circle().fill(isRuntimePaused ? Color.orange : Color.green).frame(width: 8, height: 8)
                    }
                    guestFramebufferSurface.frame(height: 300).clipShape(RoundedRectangle(cornerRadius: 18))
                        .overlay(RoundedRectangle(cornerRadius: 18).stroke(Color.white.opacity(0.15), lineWidth: 1))
                    HStack(spacing: 9) {
                        Button { showingAppSwitcher = false; isFloatingGuestWindow = true } label: {
                            Label("Float", systemImage: "macwindow").frame(maxWidth: .infinity).frame(height: 42)
                                .background(raised, in: Capsule())
                        }.buttonStyle(.plain)
                        Button {
                            showingAppSwitcher = false
                            if isRuntimePaused { resumeGuestFramePump() }
                        } label: {
                            Label("Resume", systemImage: "play.fill").frame(maxWidth: .infinity).frame(height: 42)
                                .background(accent, in: Capsule()).foregroundStyle(.black)
                        }.buttonStyle(.plain)
                    }
                    Button(role: .destructive) {
                        showingAppSwitcher = false
                        closeExecutionSession()
                    } label: {
                        Label("Close guest app", systemImage: "xmark.circle")
                            .font(.system(size: 12, weight: .semibold)).foregroundStyle(.red)
                            .frame(maxWidth: .infinity).padding(.top, 5)
                    }.buttonStyle(.plain)
                }.padding(16).background(.regularMaterial, in: RoundedRectangle(cornerRadius: 26, style: .continuous))
                    .overlay(RoundedRectangle(cornerRadius: 26).stroke(Color.white.opacity(0.18), lineWidth: 1))
            }.padding(.horizontal, 22)
        }.foregroundStyle(.white).preferredColorScheme(.dark)
    }

    private func pauseGuestFramePump() {
        guard !isRuntimePaused else { return }
        frameScheduler?.stop()
        isRuntimePaused = true
        guestTouchActive = false
        appendSessionLog("[MULTITASKING] Guest frame pump paused; session retained")
    }

    private func resumeGuestFramePump() {
        guard isRuntimePaused, executionResult != nil else { return }
        isRuntimePaused = false
        frameScheduler?.start()
        appendSessionLog("[MULTITASKING] Guest frame pump resumed; existing session retained")
    }

    private func closeExecutionSession() {
        launchTask?.cancel()
        launchTask = nil
        frameScheduler?.stop()
        frameScheduler = nil
        appendSessionLog("[SESSION] Runtime closed safely by user")
        finalizeDiagnosticReport(status: "runtime released safely by user")
        guestTouchActive = false
        guestPumpInFlight = false
        liveResourceSnapshot = nil
        touchResponseMilliseconds = nil
        liveGuestFPS = nil; liveGuestIdle = false
        liveFrameMilliseconds = nil
        showingGuestKeyboard = false
        guestKeyboardFocused = false
        guestFramebufferData = nil
        guestFramebufferWidth = 0
        guestFramebufferHeight = 0
        showingExecutionScreen = false
        showingAppSwitcher = false
        isRuntimePaused = false
        isFloatingGuestWindow = false
        floatingWindowOffset = .zero
        isExecutionChromeHidden = false
        executionResult?.session.close()
        executionResult = nil
        StrideOrientationController.shared.reset()
        // Close only the execution cover; retain the app detail screen underneath.
    }

    /// Presenting the full-screen execution cover while a SwiftUI alert is still dismissing
    /// makes iOS drop the presentation silently, so the app never launched and no log existed.
    /// Wait for the alert animation to finish first.
    private func startGameAfterAlertDismissal() {
        lastRunLabel = "Preparing…"
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.6) { startGame() }
    }

    /// Writes a small log even when a launch is gated by an alert, so the user can always export evidence.
    private func writeLaunchGateLog(_ message: String, share: Bool = false) {
        let stamp = ISO8601DateFormatter().string(from: Date())
        var lines = ["[\(stamp)] [LAUNCH-GATE] \(message)",
                     "[\(stamp)] [LAUNCH-GATE] app=\(item.displayName) file=\(item.fileURL.lastPathComponent)",
                     "[\(stamp)] [LAUNCH-GATE] mode=\(selectedExecutionModeRaw) status=\(lastRunLabel)"]
        if let profile = appNativeProfile { lines.append("[\(stamp)] [LAUNCH-GATE] profile=\(profile.summary)") }
        sessionLogLines.append(contentsOf: lines)
        let folder = FileManager.default.urls(for: .documentDirectory, in: .userDomainMask)[0]
        let url = folder.appendingPathComponent("stride-launch-gate-\(item.fileURL.deletingPathExtension().lastPathComponent).txt")
        if (try? lines.joined(separator: "\n").appending("\n").write(to: url, atomically: true, encoding: .utf8)) != nil, share {
            logExportURL = url
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.6) { showingLogShare = true }
        }
    }

    private func startGame() {
        guard !isPreparingLaunch, !isExecuting else { return }
        isPreparingLaunch = true
        lastRunLabel = "Preparing…"
        let mode = selectedExecutionModeRaw == "default"
            ? StrideExecutionPreferences.defaultMode
            : (StrideExecutionMode.fromStored(selectedExecutionModeRaw) ?? StrideExecutionPreferences.defaultMode)
        let packageURLs = [item.fileURL] + item.splitAPKURLs
        // Scanning the ZIP directories of a 200+ MB package must never run on the main thread:
        // it froze the Launch button and made large games look like they ignored the tap.
        Task {
            let profile = await Task.detached(priority: .userInitiated) {
                AppProfileClassifier.classify(packageURLs: packageURLs)
            }.value
            isPreparingLaunch = false
            beginLaunch(mode: mode, nativeProfile: profile)
        }
    }

    private func beginLaunch(mode: StrideExecutionMode, nativeProfile: AppNativeProfile) {
                        appNativeProfile = nativeProfile
                        if mode == .jitless, nativeProfile.weight == .heavy,
                           !StrideExecutionPreferences.heavyWarningAcknowledged(for: item.fileURL) {
                            heavyAppDetail = nativeProfile.summary
                            lastRunLabel = "Waiting for heavy-app confirmation"
                            writeLaunchGateLog("Heavy native app detected; waiting for user confirmation")
                            showingHeavyAppAlert = true
                            return
                        }
                        // Real capability probe at launch time; never assumed.
                        let allowFallback = jitlessFallbackOnce
                        jitlessFallbackOnce = false
                        let jitProbe = mode == .jit ? JitAvailabilityProbe.run() : nil
                        if mode == .jit, jitProbe?.available != true, !allowFallback {
                            jitUnavailableDetail = jitProbe?.detail ?? ""
                            lastRunLabel = "Blocked · JIT is not enabled"
                            writeLaunchGateLog("JIT requested but not available: \(jitUnavailableDetail)")
                            showingJitUnavailableAlert = true
                            return
                        }
                        activeExecutionMode = (mode == .jit && jitProbe?.available != true) ? .jitless : mode
                        slowRunMonitor.reset()
                        slowRunAlert = nil
                        showingExecutionScreen = true
                        launchTask = Task {
                            isExecuting = true
                            executionError = nil
                            frameScheduler?.stop()
                            frameScheduler = nil
                            guestTouchActive = false
                            touchResponseMilliseconds = nil
                            liveGuestFPS = nil; liveGuestIdle = false
                            lastGuestTouchDiagnostic = ""
                            executionResult = nil
                            sessionLogLines = []
                            diagnosticReportURL = nil
                            didFinalizeDiagnosticReport = false
                            hasStartedDiagnosticSession = true
                            lastGuestDiagnosticLineCount = 0
                            guestDiagnosticPollTicks = 0
                            diagnostics.beginSession(
                                apkName: item.displayName,
                                apkURL: item.fileURL,
                                packageFormat: item.packageFormat.rawValue,
                                splitAPKURLs: item.splitAPKURLs
                            )
                            logExportURL = diagnostics.currentSessionLogURL
                            appendSessionLog("[SESSION] Force execution requested for \(item.displayName)")
                            appendSessionLog("[MODE] requested=\(mode.title) · managed backend=interpreter")
                            if let jitProbe {
                                appendSessionLog("[MODE] JIT probe: \(jitProbe.available ? "available" : "unavailable") — \(jitProbe.detail)")
                            }
                            appendSessionLog("[SESSION] Started: \(Date().formatted(date: .abbreviated, time: .standard))")
                            do {
                                let backend = StrideArtExecutionBackend()
                                // Resolve the active scene's coordinate space rather than the
                                // deprecated global UIScreen bounds. This keeps the Android guest
                                // framebuffer aligned with the actual full-screen iPhone viewport,
                                // including the current orientation and device scale.
                                let activeScene = UIApplication.shared.connectedScenes
                                    .compactMap { $0 as? UIWindowScene }
                                    .first { $0.activationState == .foregroundActive }
                                let screenBounds = activeScene?.coordinateSpace.bounds ?? UIScreen.main.bounds
                                let screenScale = activeScene?.screen.scale ?? UIScreen.main.scale
                                let guestDisplayWidth = Int((screenBounds.width * screenScale).rounded())
                                let guestDisplayHeight = Int((screenBounds.height * screenScale).rounded())
                                appendSessionLog("[DISPLAY] Active viewport=\(Int(screenBounds.width))x\(Int(screenBounds.height)) pt @\(screenScale)x → guest=\(guestDisplayWidth)x\(guestDisplayHeight) px")
                                let res = try await backend.launch(
                                    packageAt: item.fileURL,
                                    displayWidth: guestDisplayWidth,
                                    displayHeight: guestDisplayHeight,
                                    executionMode: mode,
                                    jitAvailable: jitProbe?.available ?? false,
                                    allowJitlessFallback: allowFallback
                                ) { line in
                                    Task { @MainActor in appendSessionLog(line) }
                                }
                                guard !Task.isCancelled else {
                                    res.session.close()
                                    return
                                }
                                executionResult = res
                                captureRuntimeDiagnosticDeltaAsync(res.session, includeExisting: true)
                                UserDefaults.standard.set(Date(), forKey: "stride.lastPlayed.\(item.packageDirectoryURL.standardizedFileURL.path)")
                                // Runtime work and framebuffer copies stay on the session's
                                // serial worker queue so a slow guest frame cannot block SwiftUI.
                                liveResourceSnapshot = StrideResourceSnapshot.capture()
                                guestPumpInFlight = false
                                res.session.copyFramebufferAsync { initialFrame in
                                    guard showingExecutionScreen, executionResult != nil else { return }
                                    if let initialFrame {
                                        guestFramebufferData = initialFrame.data
                                        guestFramebufferWidth = initialFrame.width
                                        guestFramebufferHeight = initialFrame.height
                                        appendSessionLog("[FRAMEBUFFER] Initial guest surface ready (\(initialFrame.width)x\(initialFrame.height))")
                                    } else {
                                        appendSessionLog("[WARN] Initial guest framebuffer is not ready; input mapping will wait for the first guest surface")
                                    }
                                }
                                appendSessionLog("[SESSION] APK screenOrientation=\(res.screenOrientation) recorded; iOS auto-rotation remains enabled")
                                lastRunLabel = "Runtime retained · \(Date().formatted(date: .abbreviated, time: .shortened))"
                                var lastResourceSampleAt = CACurrentMediaTime()
                                var previousResourceSample: StrideResourceSnapshot? = liveResourceSnapshot
                                var lastTelemetrySampleAt = CACurrentMediaTime()
                                // Real per-frame cost (pump + framebuffer copy) accumulated between one-second samples,
                                // so MS refreshes every second whether or not the screen is touched.
                                var windowFrameCostMilliseconds = 0.0
                                var windowFrameCostSamples = 0      // guest frames actually PRESENTED this window
                                var windowPumpCycles = 0            // pump cycles completed (presented or not)
                                var lastSeenGuestFrameCount: UInt64 = 0
                                let scheduler = GuestFrameScheduler { _ in
                                    guestDiagnosticPollTicks += 1
                                    if guestDiagnosticPollTicks >= 120 {
                                        guestDiagnosticPollTicks = 0
                                        captureRuntimeDiagnosticDeltaAsync(res.session)
                                    }
                                    let now = CACurrentMediaTime()
                                    if now - lastTelemetrySampleAt >= 1.0 {
                                        let elapsed = max(0.001, now - lastTelemetrySampleAt)
                                        // Like an emulator: FPS is how many guest frame cycles completed this second, even when
                                        // the picture is unchanged. It drops to 0 only when the guest stops completing cycles
                                        // (hung or blocked), not when the scene is static.
                                        // Real rendered FPS: only frames the guest actually presented are counted. Empty pump
                                        // cycles on a static scene are not frames, so they can no longer inflate FPS or shrink MS.
                                        let measuredFPS = Float(windowFrameCostSamples) / Float(elapsed)
                                        liveGuestIdle = windowFrameCostSamples == 0 && windowPumpCycles > 0
                                        liveGuestFPS = measuredFPS
                                        liveFrameMilliseconds = windowFrameCostSamples > 0
                                            ? Float(windowFrameCostMilliseconds / Double(windowFrameCostSamples)) : nil
                                        windowFrameCostMilliseconds = 0
                                        windowFrameCostSamples = 0
                                        windowPumpCycles = 0
                                        lastTelemetrySampleAt = now
                                        if activeExecutionMode == .jitless, !liveGuestIdle,
                                           let profile = appNativeProfile, profile.weight != .light,
                                           let slow = slowRunMonitor.record(fps: measuredFPS, at: ProcessInfo.processInfo.systemUptime) {
                                            slowRunAlert = slow
                                            appendSessionLog(String(format: "[PERF] Slow in JIT-less: average %.1f FPS (%.0f ms/frame) over %d s; suggesting JIT mode",
                                                                    slow.averageFPS, slow.averageFrameMilliseconds, Int(slow.windowSeconds)))
                                        }
                                    }
                                    if now - lastResourceSampleAt >= 1.0 {
                                        if var sample = StrideResourceSnapshot.capture() {
                                            if let previous = previousResourceSample {
                                                let elapsed = max(0.001, now - lastResourceSampleAt)
                                                let cpuDelta = sample.processCPUTimeNanoseconds >= previous.processCPUTimeNanoseconds
                                                    ? sample.processCPUTimeNanoseconds - previous.processCPUTimeNanoseconds : 0
                                                sample.cpuPercent = Double(cpuDelta) / 1_000_000_000.0 / elapsed * 100.0
                                            }
                                            previousResourceSample = sample
                                            liveResourceSnapshot = sample
                                        }
                                        lastResourceSampleAt = now
                                    }
                                    guard !guestPumpInFlight else { return }
                                    guestPumpInFlight = true
                                    res.session.pumpGuestFrame { update in
                                        guard showingExecutionScreen, executionResult != nil else {
                                            guestPumpInFlight = false
                                            return
                                        }
                                        guestPumpInFlight = false
                                        if update.status == 0 {
                                            windowPumpCycles += 1
                                            if update.frameCount > lastSeenGuestFrameCount {
                                                let presented = update.frameCount - lastSeenGuestFrameCount
                                                lastSeenGuestFrameCount = update.frameCount
                                                windowFrameCostSamples += Int(presented)
                                                windowFrameCostMilliseconds += Double(update.totalMilliseconds)
                                            }
                                            if update.delivered > 0 {
                                                appendSessionLog("[INPUT] Delivered \(update.delivered) Android touch event(s) to the guest Activity")
                                            }
                                            if let measured = update.touchMilliseconds {
                                                touchResponseMilliseconds = Double(measured)
                                            }
                                            if let frame = update.framebuffer {
                                                guestFramebufferData = frame.data
                                                guestFramebufferWidth = frame.width
                                                guestFramebufferHeight = frame.height
                                            }
                                            // Record only budget violations to keep normal session logs compact.
                                            if update.totalMilliseconds > 15.0 {
                                                appendSessionLog(String(
                                                    format: "[PERF] Frame budget exceeded: pump=%.2fms framebuffer_copy=%.2fms total=%.2fms guest_frames=%llu",
                                                    update.pumpMilliseconds,
                                                    update.framebufferCopyMilliseconds,
                                                    update.totalMilliseconds,
                                                    update.frameCount
                                                ))
                                            }
                                        } else {
                                            appendSessionLog("[ERROR] Guest input pump failed with status \(update.status)")
                                            if update.status != 2 { frameScheduler?.stop() }
                                        }
                                    }
                                }
                                frameScheduler = scheduler
                                scheduler.start()
                                appendSessionLog("[SESSION] Guest pump targets the 60 Hz display cadence; actual guest FPS and the 15 ms frame budget are measured independently")
                                appendSessionLog("[SESSION] RAM and performance telemetry uses live iOS process measurements")
                            } catch {
                                guard !Task.isCancelled else { return }
                                executionError = error.localizedDescription
                                lastRunLabel = "Failed · \(Date().formatted(date: .abbreviated, time: .shortened))"
                                appendSessionLog("[SESSION] FAILED: \(error.localizedDescription)")
                                finalizeDiagnosticReport(status: "failed: \(error.localizedDescription)")
                            }
                            if !Task.isCancelled { isExecuting = false }
                        }
    }

    private var executionStatusText: String {
        if isExecuting { return "Starting…" }
        if executionError != nil { return "Could not start — see the log" }
        if executionResult != nil {
            guard let fps = liveGuestFPS else { return "Runtime session ready · waiting for first guest frame" }
            return fps > 0 ? "Guest rendering active" : "Guest renderer idle"
        }
        return "Ready"
    }

    private var guestFramebufferSurface: some View {
        GeometryReader { geometry in
            Group {
                if let data = guestFramebufferData, guestFramebufferWidth > 0, guestFramebufferHeight > 0,
                   let provider = CGDataProvider(data: data as CFData),
                   let cg = CGImage(width: guestFramebufferWidth, height: guestFramebufferHeight,
                    bitsPerComponent: 8, bitsPerPixel: 32, bytesPerRow: guestFramebufferWidth * 4,
                    space: CGColorSpaceCreateDeviceRGB(),
                    bitmapInfo: CGBitmapInfo(rawValue: CGBitmapInfo.byteOrder32Little.rawValue | CGImageAlphaInfo.premultipliedFirst.rawValue),
                    provider: provider, decode: nil, shouldInterpolate: true, intent: .defaultIntent) {
                    // The guest framebuffer is scaled from Android's logical surface
                    // to the iPhone display. Nearest-neighbour scaling made every
                    // glyph look like block pixels even when rendered by CoreGraphics.
                    Image(uiImage: UIImage(cgImage: cg)).resizable().interpolation(.high)
                        .frame(width: geometry.size.width, height: geometry.size.height)
                } else { Color.black }
            }.frame(width: geometry.size.width, height: geometry.size.height).background(Color.black)
        }.background(Color.black).accessibilityLabel("Android guest framebuffer")
    }

    private var guestTouchSurface: some View {
        GeometryReader { geometry in
            Color.clear
                .contentShape(Rectangle())
                .simultaneousGesture(
                    DragGesture(minimumDistance: 0, coordinateSpace: .local)
                        .onChanged { value in
                            guard let point = guestSurfacePoint(
                                value.location,
                                container: geometry.size,
                                surfaceWidth: guestFramebufferWidth,
                                surfaceHeight: guestFramebufferHeight
                            ) else { return }
                            let action: Int32 = guestTouchActive ? 2 : 0
                            guestTouchActive = true
                            measureGuestTouchDispatch(action: action, point: point)
                        }
                        .onEnded { value in
                            if let point = guestSurfacePoint(
                                value.location,
                                container: geometry.size,
                                surfaceWidth: guestFramebufferWidth,
                                surfaceHeight: guestFramebufferHeight
                            ) {
                                measureGuestTouchDispatch(action: 1, point: point)
                            }
                            guestTouchActive = false
                        }
                )
                .frame(width: geometry.size.width, height: geometry.size.height)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .accessibilityLabel("Android app touch surface")
    }

    /// Maps touch coordinates across the full-screen guest surface. The runtime
    /// is initialized with the host display's pixel dimensions, so no letterbox
    /// offset or aspect-fit coordinate correction is required.
    private func guestSurfacePoint(
        _ point: CGPoint,
        container: CGSize,
        surfaceWidth: Int,
        surfaceHeight: Int
    ) -> CGPoint? {
        guard container.width > 0, container.height > 0, surfaceWidth > 0, surfaceHeight > 0 else { return nil }
        guard CGRect(origin: .zero, size: container).contains(point) else { return nil }
        return CGPoint(
            x: point.x / container.width * CGFloat(surfaceWidth),
            y: point.y / container.height * CGFloat(surfaceHeight)
        )
    }

    private var performanceStatus: StridePerformanceLevel {
        guard let metrics = liveResourceSnapshot else { return .measuring }
        let total = max(metrics.totalBytes, 1)
        let residentRatio = Double(metrics.residentBytes) / Double(total)
        let headroomIsKnown = metrics.availableBytes > 0
        let headroom = metrics.availableBytes
        let thermal = metrics.thermalState
        let fps = liveGuestFPS
        let touch = touchResponseMilliseconds ?? 0
        if thermal == .critical || thermal == .serious ||
            (headroomIsKnown && headroom < 160 * 1_048_576) ||
            residentRatio > 0.62 || (metrics.cpuPercent ?? 0) > 120 ||
            (fps != nil && fps! > 0 && fps! < 5 && !liveGuestIdle) || touch > 500 {
            return .serious
        }
        if thermal == .fair ||
            (headroomIsKnown && headroom < 350 * 1_048_576) ||
            residentRatio > 0.45 || (metrics.cpuPercent ?? 0) > 65 ||
            (fps != nil && !liveGuestIdle && (fps! == 0 || fps! < 20)) || touch > 120 {
            return .load
        }
        return .fair
    }

    private var performanceStatusLabel: String {
        switch performanceStatus {
        case .measuring: return "MEASURING"
        case .fair: return "FAIR"
        case .load: return "LOAD"
        case .serious: return "SERIOUS"
        }
    }

    private var performanceStatusColor: Color {
        switch performanceStatus {
        case .measuring: return .white.opacity(0.65)
        case .fair: return .green
        case .load: return .orange
        case .serious: return .red
        }
    }

    private func resourceMemoryLabel(_ bytes: UInt64?) -> String {
        guard let bytes, bytes > 0 else { return "--" }
        let megabytes = Double(bytes) / 1_048_576.0
        return megabytes >= 1024
            ? String(format: "%.1fG", megabytes / 1024.0)
            : String(format: "%.0fM", megabytes)
    }

    private var executionStatusColor: Color {
        if executionError != nil { return .red }
        if isExecuting { return .orange }
        // Green means the guest has produced real rendered frames, not merely
        // that the host session object was created successfully.
        if let fps = liveGuestFPS, fps > 0 || liveGuestIdle { return .green }
        if executionResult != nil { return .orange }
        return .secondary
    }

    // FPS counts completed guest frame cycles (pump + render decision) per second, as emulators do:
    // a static image still shows the live rate, and 0 means the guest is not completing cycles.
    private var liveFPSLabel: String {
        guard let fps = liveGuestFPS else { return "--" }
        if liveGuestIdle { return "IDLE" }
        return String(format: "%.0f", fps)
    }

    private var liveFrameMillisecondsLabel: String {
        guard let value = liveFrameMilliseconds, value.isFinite, value > 0 else { return "--" }
        return String(format: "%.1f", value)
    }

    private func measureGuestTouchDispatch(action: Int32, point: CGPoint) {
        guard let session = executionResult?.session else { return }
        if action != 2 {
            appendSessionLog("[INPUT] Host touch queued: action=\(action) x=\(Int(point.x)) y=\(Int(point.y))")
        }
        session.dispatchTouchAsync(action: action, x: Float(point.x), y: Float(point.y)) { accepted in
            if !accepted {
                appendSessionLog("[ERROR] Host touch could not be queued: action=\(action)")
            }
        }
    }

    private func executionMetric(_ title: String, value: String) -> some View {
        VStack(alignment: .trailing, spacing: 2) {
            Text(value)
                .font(.system(size: 11, weight: .bold, design: .monospaced))
                .foregroundStyle(.white)
                .lineLimit(1)
            Text(title)
                .font(.system(size: 7, weight: .heavy))
                .foregroundStyle(.white.opacity(0.48))
        }
        .frame(minWidth: 35, alignment: .trailing)
        .accessibilityElement(children: .combine)
    }

    private func logFileURL() -> URL? {
        // Never fall back to the app-wide diagnostics file: that would display overall events as this game's session.
        diagnostics.latestSessionLogURL(apkName: item.displayName)
    }

    private func captureRuntimeDiagnosticDeltaAsync(_ session: APKRuntimeSession, includeExisting: Bool = false) {
        session.diagnosticsSnapshotAsync { snapshot in
            guard let snapshot else { return }
            let lines = snapshot.components(separatedBy: .newlines).filter { !$0.isEmpty }
            if lines.count < lastGuestDiagnosticLineCount { lastGuestDiagnosticLineCount = 0 }
            let startIndex = includeExisting ? 0 : min(lastGuestDiagnosticLineCount, lines.count)
            for line in lines.dropFirst(startIndex) {
                appendSessionLog("[RUST] \(line)")
            }
            lastGuestDiagnosticLineCount = lines.count
            if let latest = lines.last(where: {
                $0.contains("ACTIVITY_TOUCH_CALLBACK_EXECUTED") || $0.contains("GUEST_TOUCH_DISPATCH_FAILED")
            }) {
                lastGuestTouchDiagnostic = latest
            }
        }
    }

    private func createCompleteDiagnosticReport(status: String, finishSession: Bool) -> URL? {
        let runtimeSnapshot = executionResult?.session.diagnosticsSnapshot() ?? ""
        let frameStats = executionResult?.session.guestFrameStats()
        let resultMetrics: [String] = {
            guard let result = executionResult else {
                return [
                    "Launch result: no runtime result returned",
                    "Guest framebuffer: \(guestFramebufferWidth)x\(guestFramebufferHeight)",
                    "Touch response: \(touchResponseMilliseconds.map { String(format: "%.2f ms", $0) } ?? "Not measured")"
                ]
            }
            return [
                "Runtime status code: \(result.statusCode)",
                "Guest instructions executed: \(result.instructionsExecuted)",
                "DEX classes loaded: \(result.totalClassesLoaded)",
                "Lifecycle state: \(result.lifecycleState)",
                "Missing Android APIs: \(result.missingApisCount)",
                "Average FPS reported at launch: \(String(format: "%.2f", result.averageFps))",
                "Guest frame count: \(frameStats?.count ?? 0)",
                "Current guest FPS: \(frameStats?.fps.map { String(format: "%.2f", $0) } ?? "Unavailable")",
                "Guest heap allocated bytes: \(result.heapAllocatedBytes)",
                "Framebuffer: \(guestFramebufferWidth)x\(guestFramebufferHeight)",
                "Latest touch processing: \(touchResponseMilliseconds.map { String(format: "%.2f ms", $0) } ?? "Not measured")"
            ]
        }()
        let packageName = sessionLogLines.first(where: { $0.contains("Android package identity:") })?
            .components(separatedBy: "Android package identity:").last?
            .trimmingCharacters(in: .whitespacesAndNewlines) ?? "Not resolved"
        if finishSession {
            diagnostics.finishSession(status: status)
        }
        let runtimeEvidence = runtimeSnapshot.isEmpty
            ? "No Rust runtime snapshot was available at report time."
            : "FULL RUST RUNTIME SNAPSHOT\n==============================\n\(runtimeSnapshot)"
        let url = diagnostics.exportSessionReport(
            apkName: item.displayName,
            apkURL: item.fileURL,
            status: status,
            rawLog: runtimeEvidence,
            packageName: packageName,
            inspection: item.inspection,
            packageFormat: item.packageFormat.rawValue,
            splitCount: item.splitAPKURLs.count,
            runtimeMetrics: resultMetrics.joined(separator: "\n"),
            splitAPKURLs: item.splitAPKURLs
        )
        if let url {
            diagnosticReportURL = url
            logExportURL = url
            lastRunLabel = "Complete diagnostic report saved · \(Date().formatted(date: .abbreviated, time: .shortened))"
        } else {
            appendSessionLog("[ERROR] Complete diagnostic report could not be created")
        }
        return url
    }

    private func finalizeDiagnosticReport(status: String) {
        guard !didFinalizeDiagnosticReport else { return }
        didFinalizeDiagnosticReport = true
        _ = createCompleteDiagnosticReport(status: status, finishSession: true)
    }

    private func exportCompleteDiagnosticReport() {
        guard hasStartedDiagnosticSession || diagnosticReportURL != nil else { return }
        let existingReport = isExecuting ? nil :
            (diagnosticReportURL ?? (didFinalizeDiagnosticReport
                ? diagnostics.latestDiagnosticReportURL(apkName: item.displayName) : nil))
        if let existingReport {
            logExportURL = existingReport
            showingLogShare = true
            return
        }
        if !didFinalizeDiagnosticReport {
            _ = createCompleteDiagnosticReport(
                status: isExecuting ? "report captured while session was active" : "manual diagnostic export",
                finishSession: !isExecuting
            )
            if !isExecuting { didFinalizeDiagnosticReport = true }
        } else {
            _ = createCompleteDiagnosticReport(status: "diagnostic report regenerated", finishSession: false)
        }
        if let url = diagnosticReportURL {
            logExportURL = url
            showingLogShare = true
        }
    }

    private func sessionLogExportText() -> String {
        diagnostics.flush()
        let inMemoryLog = sessionLogLines.joined(separator: "\n")
        let persistedLog = diagnostics.currentSessionLogURL
            .flatMap { try? String(contentsOf: $0, encoding: .utf8) } ?? ""
        let sessionText = inMemoryLog.isEmpty ? persistedLog : inMemoryLog
        return [
            "STRIDE APP SESSION LOG",
            "APK: \(item.displayName)",
            "Exported: \(Date().formatted(date: .abbreviated, time: .standard))",
            "",
            "SESSION EVENTS",
            sessionText.isEmpty ? "(No session events were captured for this app.)" : sessionText
        ].joined(separator: "\n") + "\n"
    }

    private func copySessionLog() {
        UIPasteboard.general.string = sessionLogExportText()
    }

    private func exportSessionLog() {
        let report = sessionLogExportText()
        let safeName = item.displayName.replacingOccurrences(
            of: "[^A-Za-z0-9._-]", with: "_", options: .regularExpression
        )
        let timestamp = ISO8601DateFormatter().string(from: Date())
            .replacingOccurrences(of: ":", with: "-")
            .replacingOccurrences(of: ".", with: "-")
        let url = FileManager.default.temporaryDirectory
            .appendingPathComponent("Stride-\(safeName)-\(timestamp)-Session-Log.txt")
        do {
            try report.write(to: url, atomically: true, encoding: .utf8)
            let attributes = try FileManager.default.attributesOfItem(atPath: url.path)
            guard ((attributes[.size] as? NSNumber)?.intValue ?? 0) > 0 else {
                throw CocoaError(.fileWriteUnknown)
            }
            logExportURL = url
            showingLogShare = true
        } catch {
            appendSessionLog("[ERROR] Session log export failed: \(error.localizedDescription)")
        }
    }

    private func appendSessionLog(_ message: String) {
        let stamp = ISO8601DateFormatter().string(from: Date())
        sessionLogLines.append("[\(stamp)] \(message)")
        if sessionLogLines.count > 32_768 {
            sessionLogLines.removeFirst(sessionLogLines.count - 32_768)
        }
        let upper = message.uppercased()
        let isNativeCrash = upper.contains("FATAL SIGNAL") || upper.contains("SIGSEGV") ||
            upper.contains("SIGABRT") || upper.contains("SIGBUS") || upper.contains("SIGILL") || upper.contains("SIGFPE")
        let isSyscall = upper.contains("SYSTEM CALL") && (upper.contains("ENOSYS") || upper.contains("NOT PROVIDED"))
        let isUnresolvedImport = upper.contains("UNRESOLVED IMPORT")
        let isNetworkTelemetry = upper.contains("FIREBASELOGGING") ||
            (upper.contains("CONNECTEXCEPTION") && upper.contains(":443"))
        let isRelocation = upper.contains("RELOCATION") && (upper.contains("FAILED") || upper.contains("UNRESOLVED"))
        let isInterpreterFailure = upper.contains("UNSUPPORTED OPCODE") || upper.contains("INTERPRETER FAULT")
        let severity: StrideDiagnostics.Severity =
            isNativeCrash || upper.contains("[FATAL]") || upper.contains("[CRASH]") ? .fatal :
            (upper.contains("[ERROR]") || upper.contains("FAILED") ? .error :
            (upper.contains("[WARN]") || isSyscall || isUnresolvedImport || isNetworkTelemetry ? .warning : .info))
        let code = isNativeCrash ? "NATIVE_CRASH" :
            (isSyscall ? "UNSUPPORTED_SYSCALL" :
            (isUnresolvedImport ? "UNRESOLVED_NATIVE_IMPORT" :
            (isNetworkTelemetry ? "NETWORK_TELEMETRY_FAILURE" :
            (isRelocation ? "RELOCATION_FAILURE" :
            (isInterpreterFailure ? "RUNTIME_INTERPRETER_FAILURE" : "RUNTIME_EVENT")))))
        let stage: String
        switch true {
        case isNativeCrash: stage = "NATIVE_CRASH"
        case isNetworkTelemetry: stage = "NETWORK"
        case message.hasPrefix("[SESSION]"): stage = "SESSION"
        case upper.contains("MANIFEST"): stage = "MANIFEST"
        case upper.contains("DEX") || isInterpreterFailure: stage = "DEX"
        case upper.contains("ELF") || upper.contains("NATIVE LIBRARY"): stage = "ELF"
        case upper.contains("JNI"): stage = "JNI"
        case upper.contains("TOUCH") || upper.contains("INPUT"): stage = "INPUT"
        case upper.contains("FRAME") || upper.contains("RENDER") || upper.contains("CANVAS"): stage = "GRAPHICS"
        case upper.contains("PACKAGEINFO") || upper.contains("PACKAGEMANAGER") || upper.contains("APPLICATIONINFO"): stage = "PACKAGEMANAGER"
        case upper.contains("ACTIVITY") || upper.contains("LIFECYCLE"): stage = "LIFECYCLE"
        case upper.contains("ARCHIVE") || upper.contains("APK"): stage = "ARCHIVE"
        case upper.contains("CLASS") || upper.contains("METHOD"): stage = "DEX_LINKER"
        case upper.contains("RUNTIME"): stage = "ART_RUNTIME"
        default: stage = "EXECUTION"
        }
        let recovery: String? = isNativeCrash ? "Preserve signal, fault address, registers, module offsets and backtrace; symbolize against the exact library build." :
            (isSyscall ? "Check syscall compatibility and implement only understood guest semantics." :
            (isUnresolvedImport ? "Resolve against compatible Bionic/libc behavior; do not silently bind unsafe stubs." : nil))
        diagnostics.record(severity, stage: stage, code: code,
                           message.replacingOccurrences(of: "[RUNTIME] ", with: ""),
                           recovery: recovery)
        logExportURL = diagnostics.currentSessionLogURL ?? logFileURL()
    }

    private func loadPreviousSession() {
        diagnostics.flush()
        guard let url = logFileURL(),
              let content = try? String(contentsOf: url, encoding: .utf8), !content.isEmpty else { return }
        sessionLogLines = content.components(separatedBy: .newlines).filter { !$0.isEmpty }
        logExportURL = url
        diagnosticReportURL = diagnostics.latestDiagnosticReportURL(apkName: item.displayName)
        if let last = sessionLogLines.last { lastRunLabel = "Saved session · \(last)" }
    }

    private func metricRow(_ title: String, value: String) -> some View {
        HStack {
            Text(title)
            Spacer()
            Text(value).monospacedDigit().foregroundStyle(muted)
        }
        .font(.system(size: 11, weight: .medium))
    }

    private func detailRow(_ title: String, value: String, symbol: String) -> some View {
        HStack(spacing: 11) {
            Image(systemName: symbol)
                .font(.system(size: 12, weight: .medium))
                .foregroundStyle(accent)
                .frame(width: 22)
            Text(title)
                .font(.system(size: 12, weight: .medium))
                .foregroundStyle(muted)
            Spacer()
            Text(value)
                .font(.system(size: 12, weight: .semibold))
                .multilineTextAlignment(.trailing)
        }
        .padding(.vertical, 13)
    }
}

private struct FlowABIList: View {
    let values: [String]
    let accent: Color
    let raised: Color

    var body: some View {
        LazyVGrid(columns: [GridItem(.adaptive(minimum: 85), alignment: .leading)], alignment: .leading, spacing: 8) {
            ForEach(values, id: \.self) { value in
                Text(value)
                    .font(.system(size: 10, weight: .semibold, design: .monospaced))
                    .foregroundStyle(accent)
                    .padding(.horizontal, 11)
                    .padding(.vertical, 8)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(raised, in: Capsule())
            }
        }
    }
}

/// Thin wrapper: Stride Home now uses exactly the same icon pipeline as the iOS Home Screen.
private struct APKIconView: View {
    let data: Data?
    let accent: Color
    let size: CGFloat

    var body: some View {
        StrideLauncherIcon(data: data, accent: accent, size: size)
            .accessibilityHidden(true)
    }
}


/// Uses the iOS document provider in copy mode so Stride receives a sandbox-local file.
private struct APKDocumentPicker: UIViewControllerRepresentable {
    let onPick: (Result<[URL], Error>) -> Void

    func makeCoordinator() -> Coordinator { Coordinator(onPick: onPick) }

    func makeUIViewController(context: Context) -> UIDocumentPickerViewController {
        let picker = UIDocumentPickerViewController(forOpeningContentTypes: [.item], asCopy: true)
        picker.allowsMultipleSelection = true
        picker.delegate = context.coordinator
        return picker
    }

    func updateUIViewController(_ controller: UIDocumentPickerViewController, context: Context) {}

    final class Coordinator: NSObject, UIDocumentPickerDelegate {
        private let onPick: (Result<[URL], Error>) -> Void

        init(onPick: @escaping (Result<[URL], Error>) -> Void) { self.onPick = onPick }

        func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) {
            onPick(.success(urls))
        }

        func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) {
            onPick(.success([]))
        }
    }
}


private struct ActivityViewController: UIViewControllerRepresentable {
    let activityItems: [Any]

    func makeUIViewController(context: Context) -> UIActivityViewController {
        UIActivityViewController(activityItems: activityItems, applicationActivities: nil)
    }

    func updateUIViewController(_ controller: UIActivityViewController, context: Context) {}
}





private struct ThreeFingerTouchToggle: UIViewRepresentable {
    let onToggle: () -> Void

    func makeCoordinator() -> Coordinator {
        Coordinator(onToggle: onToggle)
    }

    func makeUIView(context: Context) -> GestureAnchorView {
        let view = GestureAnchorView()
        view.onWindowChange = { [weak coordinator = context.coordinator] window in
            coordinator?.install(on: window)
        }
        return view
    }

    func updateUIView(_ uiView: GestureAnchorView, context: Context) {
        context.coordinator.onToggle = onToggle
        context.coordinator.install(on: uiView.window)
    }

    static func dismantleUIView(_ uiView: GestureAnchorView, coordinator: Coordinator) {
        coordinator.remove()
    }

    final class Coordinator {
        var onToggle: () -> Void
        private let recognizer: ThreeFingerChordRecognizer

        init(onToggle: @escaping () -> Void) {
            self.onToggle = onToggle
            self.recognizer = ThreeFingerChordRecognizer()
            self.recognizer.onRecognized = { [weak self] in self?.onToggle() }
        }

        func install(on window: UIWindow?) {
            guard let window else { return }
            if recognizer.view !== window {
                recognizer.view?.removeGestureRecognizer(recognizer)
                window.addGestureRecognizer(recognizer)
            }
        }

        func remove() {
            recognizer.view?.removeGestureRecognizer(recognizer)
        }
    }
}

private final class GestureAnchorView: UIView {
    var onWindowChange: ((UIWindow?) -> Void)?

    override func didMoveToWindow() {
        super.didMoveToWindow()
        onWindowChange?(window)
    }
}

private final class ThreeFingerChordRecognizer: UIGestureRecognizer, UIGestureRecognizerDelegate {
    var onRecognized: (() -> Void)?
    private var touchStartTimes: [ObjectIdentifier: TimeInterval] = [:]
    private var didFire = false
    private let maximumFingerArrivalSpread: TimeInterval = 0.22

    override init(target: Any?, action: Selector?) {
        super.init(target: target, action: action)
        delegate = self
        cancelsTouchesInView = false
        delaysTouchesBegan = false
        delaysTouchesEnded = false
    }

    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent) {
        guard !didFire else { return }
        for touch in touches {
            touchStartTimes[ObjectIdentifier(touch)] = touch.timestamp
        }

        guard touchStartTimes.count >= 3 else { return }
        let starts = Array(touchStartTimes.values)
        guard let earliest = starts.min(), let latest = starts.max(),
              latest - earliest <= maximumFingerArrivalSpread else {
            state = .failed
            return
        }

        didFire = true
        state = .recognized
        onRecognized?()
    }

    override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent) {
        for touch in touches {
            touchStartTimes.removeValue(forKey: ObjectIdentifier(touch))
        }
        if touchStartTimes.isEmpty && state == .possible {
            state = .failed
        }
    }

    override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent) {
        state = .cancelled
    }

    override func reset() {
        super.reset()
        touchStartTimes.removeAll(keepingCapacity: true)
        didFire = false
    }

    func gestureRecognizer(_ gestureRecognizer: UIGestureRecognizer,
                           shouldRecognizeSimultaneouslyWith otherGestureRecognizer: UIGestureRecognizer) -> Bool {
        true
    }

    override func canPrevent(_ preventedGestureRecognizer: UIGestureRecognizer) -> Bool {
        false
    }

    override func canBePrevented(by preventingGestureRecognizer: UIGestureRecognizer) -> Bool {
        false
    }
}


private enum StridePerformanceLevel {
    case measuring
    case fair
    case load
    case serious
}

private struct StrideResourceSnapshot {
    let totalBytes: UInt64
    let availableBytes: UInt64
    let residentBytes: UInt64
    let processCPUTimeNanoseconds: UInt64
    var cpuPercent: Double?
    let thermalState: ProcessInfo.ThermalState

    static func capture() -> StrideResourceSnapshot? {
        var info = mach_task_basic_info()
        var count = mach_msg_type_number_t(
            MemoryLayout<mach_task_basic_info>.size / MemoryLayout<natural_t>.size
        )
        let result = withUnsafeMutablePointer(to: &info) { pointer in
            pointer.withMemoryRebound(to: integer_t.self, capacity: Int(count)) {
                task_info(mach_task_self_, task_flavor_t(MACH_TASK_BASIC_INFO), $0, &count)
            }
        }
        guard result == KERN_SUCCESS else { return nil }
        let userNanoseconds =
            UInt64(max(0, Int(info.user_time.seconds))) * 1_000_000_000 +
            UInt64(max(0, Int(info.user_time.microseconds))) * 1_000
        let systemNanoseconds =
            UInt64(max(0, Int(info.system_time.seconds))) * 1_000_000_000 +
            UInt64(max(0, Int(info.system_time.microseconds))) * 1_000
        return StrideResourceSnapshot(
            totalBytes: ProcessInfo.processInfo.physicalMemory,
            availableBytes: UInt64(os_proc_available_memory()),
            residentBytes: UInt64(info.resident_size),
            processCPUTimeNanoseconds: userNanoseconds &+ systemNanoseconds,
            cpuPercent: nil,
            thermalState: ProcessInfo.processInfo.thermalState
        )
    }
}

