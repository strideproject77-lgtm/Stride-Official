import SwiftUI

struct StrideStoreView: View {
    let accent: Color
    let background: Color
    let panel: Color
    let muted: Color
    @StateObject private var catalog = StrideStoreCatalog()
    @EnvironmentObject private var library: APKLibraryStore
    @State private var search = ""
    @State private var category = "All"
    @State private var selected: StrideStoreApp?
    private var categories: [String] { ["All"] + Array(Set(catalog.apps.flatMap(\.categories))).sorted() }
    private var results: [StrideStoreApp] {
        catalog.apps.filter {
            (search.isEmpty || $0.name.localizedCaseInsensitiveContains(search) ||
             $0.packageName.localizedCaseInsensitiveContains(search) || $0.summary.localizedCaseInsensitiveContains(search)) &&
            (category == "All" || $0.categories.contains(category))
        }
    }

    var body: some View {
        NavigationView {
            ScrollView(showsIndicators: false) {
                LazyVStack(alignment: .leading, spacing: 18, pinnedViews: []) {
                    searchField
                    categoryChips
                    trustFootnote
                    content
                }
                .padding(.horizontal, 18)
                .padding(.top, 6)
                .padding(.bottom, 30)
            }
            .background(background.ignoresSafeArea())
            .navigationTitle("Store")
            .toolbar {
                ToolbarItem(placement: .navigationBarTrailing) {
                    Button { Task { await catalog.refresh() } } label: { Image(systemName: "arrow.clockwise") }
                        .disabled(catalog.isLoading)
                }
            }
            .task { if catalog.apps.isEmpty { await catalog.refresh() } }
            .sheet(item: $selected) { StoreAppDetailSheet(app: $0, accent: accent, panel: panel, muted: muted, catalog: catalog) }
        }
        .navigationViewStyle(.stack)
        .preferredColorScheme(.dark)
    }

    private var searchField: some View {
        HStack(spacing: 8) {
            Image(systemName: "magnifyingglass").foregroundStyle(muted)
            TextField("Search apps and games", text: $search)
                .font(.system(size: 16)).tint(accent).autocorrectionDisabled()
            if !search.isEmpty {
                Button { search = "" } label: { Image(systemName: "xmark.circle.fill").foregroundStyle(muted) }
                    .buttonStyle(.plain)
            }
        }
        .padding(.horizontal, 12).frame(height: 40)
        .background(panel, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
    }

    private var categoryChips: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            HStack(spacing: 8) {
                ForEach(categories, id: \.self) { item in
                    Button { withAnimation(.easeInOut(duration: 0.15)) { category = item } } label: {
                        Text(item).font(.system(size: 14, weight: .semibold))
                            .foregroundStyle(category == item ? Color.white : muted)
                            .padding(.horizontal, 14).frame(height: 34)
                            .background(category == item ? accent : panel, in: Capsule())
                    }.buttonStyle(.plain)
                }
            }
        }
    }

    private var trustFootnote: some View {
        HStack(alignment: .top, spacing: 8) {
            Image(systemName: "exclamationmark.shield.fill").foregroundStyle(.orange).font(.system(size: 14))
            Text("Guest mode: no account needed. The F-Droid catalogue and APK signer are not verified by Stride yet, so check the publisher before running downloaded files.")
                .font(.system(size: 12)).foregroundStyle(muted)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.orange.opacity(0.10), in: RoundedRectangle(cornerRadius: 14, style: .continuous))
    }

    @ViewBuilder private var content: some View {
        if catalog.isLoading && catalog.apps.isEmpty {
            VStack(spacing: 12) {
                ProgressView().tint(accent)
                Text("Loading live catalogue…").font(.system(size: 14)).foregroundStyle(muted)
            }.frame(maxWidth: .infinity).padding(.top, 60)
        } else if results.isEmpty {
            VStack(spacing: 10) {
                Image(systemName: catalog.errorMessage == nil ? "magnifyingglass" : "wifi.exclamationmark")
                    .font(.system(size: 34)).foregroundStyle(muted)
                Text(catalog.errorMessage == nil ? "No Results" : "Catalogue Unavailable")
                    .font(.system(size: 20, weight: .semibold)).foregroundStyle(.white)
                Text(catalog.errorMessage ?? "Try another search or category.")
                    .font(.system(size: 14)).foregroundStyle(muted).multilineTextAlignment(.center)
                Button("Refresh catalogue") { Task { await catalog.refresh() } }
                    .font(.system(size: 15, weight: .semibold)).foregroundStyle(accent).padding(.top, 4)
            }.frame(maxWidth: .infinity).padding(.top, 50).padding(.horizontal, 20)
        } else {
            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Text(category == "All" ? "All Apps" : category).font(.system(size: 22, weight: .bold)).foregroundStyle(.white)
                    Spacer()
                    Text("\(results.count)").font(.system(size: 14)).foregroundStyle(muted)
                }
                VStack(spacing: 0) {
                    ForEach(Array(results.enumerated()), id: \.element.id) { index, app in
                        if index > 0 { Rectangle().fill(Color.white.opacity(0.08)).frame(height: 0.5).padding(.leading, 78) }
                        storeRow(app)
                    }
                }
                .background(panel, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
            }
        }
    }

    private func storeRow(_ app: StrideStoreApp) -> some View {
        Button { selected = app } label: {
            HStack(spacing: 14) {
                StoreAppTile(name: app.name, seed: app.packageName, size: 52)
                VStack(alignment: .leading, spacing: 3) {
                    Text(app.name).font(.system(size: 16, weight: .semibold)).foregroundStyle(.white).lineLimit(1)
                    Text(app.summary.isEmpty ? app.packageName : app.summary)
                        .font(.system(size: 13)).foregroundStyle(muted).lineLimit(2)
                    if let first = app.categories.first {
                        Text(first).font(.system(size: 11, weight: .medium)).foregroundStyle(accent)
                    }
                }
                Spacer(minLength: 6)
                Text("View").font(.system(size: 14, weight: .bold)).foregroundStyle(accent)
                    .padding(.horizontal, 16).frame(height: 30)
                    .background(accent.opacity(0.16), in: Capsule())
            }
            .padding(.horizontal, 14).padding(.vertical, 10)
            .contentShape(Rectangle())
        }.buttonStyle(.plain)
    }
}

/// Stable letter tile used when the catalogue provides no bitmap icon: hue derives from the package name.
struct StoreAppTile: View {
    let name: String
    let seed: String
    let size: CGFloat

    private var hue: Double {
        let total = seed.unicodeScalars.reduce(0) { ($0 &* 31 &+ Int($1.value)) % 360 }
        return Double(total) / 360.0
    }

    var body: some View {
        ZStack {
            RoundedRectangle(cornerRadius: size * 0.2237, style: .continuous)
                .fill(LinearGradient(colors: [Color(hue: hue, saturation: 0.55, brightness: 0.95),
                                              Color(hue: hue, saturation: 0.75, brightness: 0.62)],
                                     startPoint: .topLeading, endPoint: .bottomTrailing))
            Text(String(name.trimmingCharacters(in: .whitespaces).prefix(1)).uppercased())
                .font(.system(size: size * 0.46, weight: .bold)).foregroundStyle(.white)
        }
        .frame(width: size, height: size)
    }
}

private struct StoreAppDetailSheet: View {
    let app: StrideStoreApp
    let accent: Color
    let panel: Color
    let muted: Color
    @Environment(\.dismiss) private var dismiss
    @EnvironmentObject private var library: APKLibraryStore
    @ObservedObject var catalog: StrideStoreCatalog
    @State private var isInstalling = false
    @State private var installError: String?
    @State private var installComplete = false
    var body: some View {
        NavigationView {
            ScrollView {
                VStack(alignment: .leading, spacing: 15) {
                    HStack(spacing: 13) {
                        StoreAppTile(name: app.name, seed: app.packageName, size: 84)
                        VStack(alignment: .leading, spacing: 5) {
                            Text(app.name).font(.system(size: 19, weight: .bold)).foregroundStyle(.white)
                            Text(app.packageName).font(.system(size: 9, design: .monospaced)).foregroundStyle(muted)
                            Text(app.currentVersion ?? "Version unavailable").font(.system(size: 11)).foregroundStyle(accent)
                        }
                    }
                    detail("License", app.license)
                    detail("Categories", app.categories.joined(separator: ", "))
                    detail("APK file", app.apkName ?? "Unavailable")
                    detail("Download size", app.apkSize.map { ByteCountFormatter.string(fromByteCount: Int64($0), countStyle: .file) } ?? "Unknown")
                    Text(app.summary).font(.system(size: 14, weight: .semibold)).foregroundStyle(.white)
                    Text(app.description).font(.system(size: 11)).foregroundStyle(muted).lineSpacing(3)
                    if app.downloadURL != nil {
                        Button {
                            guard !isInstalling else { return }
                            isInstalling = true
                            installError = nil
                            installComplete = false
                            Task {
                                do {
                                    try await catalog.downloadAndImport(app, into: library)
                                    installComplete = true
                                } catch {
                                    installError = error.localizedDescription
                                }
                                isInstalling = false
                            }
                        } label: {
                            HStack(spacing: 8) {
                                if isInstalling { ProgressView().tint(.black) }
                                else { Image(systemName: installComplete ? "checkmark.circle.fill" : "arrow.down.to.line") }
                                Text(isInstalling ? "Downloading and importing…" : (installComplete ? "Imported to Library" : "Download & Import APK"))
                            }
                            .font(.system(size: 13, weight: .bold)).foregroundStyle(.black)
                            .frame(maxWidth: .infinity).padding(13).background(accent, in: Capsule())
                        }.disabled(isInstalling || installComplete)
                        if let installError {
                            Text(installError).font(.system(size: 10, weight: .medium)).foregroundStyle(.red)
                                .fixedSize(horizontal: false, vertical: true)
                        } else {
                            Text("Stride downloads the APK, checks the repository SHA-256 and file size, then validates and imports it into your Library. It does not automatically execute the app.")
                                .font(.system(size: 10)).foregroundStyle(muted)
                        }
                    }
                    if let source = app.sourceCode, let url = URL(string: source) {
                        Link("Source code", destination: url).font(.system(size: 11, weight: .semibold)).foregroundStyle(accent)
                    }
                    if let site = app.webSite, let url = URL(string: site) {
                        Link("Project website", destination: url).font(.system(size: 11, weight: .semibold)).foregroundStyle(accent)
                    }
                }.padding(20)
            }.background(Color.black.ignoresSafeArea())
                .navigationTitle("App details").navigationBarTitleDisplayMode(.inline)
                .navigationBarItems(trailing: Button("Done") { dismiss() }.foregroundColor(accent))
        }.preferredColorScheme(.dark)
    }
    private func detail(_ title: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title.uppercased()).font(.system(size: 9, weight: .heavy)).foregroundStyle(muted)
            Text(value.isEmpty ? "Not provided" : value).font(.system(size: 11)).foregroundStyle(.white)
        }
    }
}
