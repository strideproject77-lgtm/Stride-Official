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
            VStack(spacing: 0) {
                HStack(spacing: 9) {
                    Image(systemName: "person.crop.circle.badge.checkmark").foregroundStyle(accent)
                    VStack(alignment: .leading, spacing: 2) {
                        Text("Guest mode").font(.system(size: 12, weight: .bold)).foregroundStyle(.white)
                        Text("Browse public apps without an account").font(.system(size: 10)).foregroundStyle(muted)
                    }
                    Spacer()
                    Text("NO SIGN-IN").font(.system(size: 8, weight: .heavy)).foregroundStyle(accent)
                        .padding(7).background(accent.opacity(0.12), in: Capsule())
                }.padding(12).background(panel, in: RoundedRectangle(cornerRadius: 13))
                    .padding(.horizontal, 15).padding(.top, 10)

                HStack(alignment: .top, spacing: 9) {
                    Image(systemName: "exclamationmark.shield.fill").foregroundStyle(.orange)
                    Text("Catalogue signature and APK signer are not verified by Stride yet. Check the publisher before installing downloaded files.")
                        .font(.system(size: 10, weight: .medium)).foregroundStyle(.orange)
                        .fixedSize(horizontal: false, vertical: true)
                    Spacer(minLength: 0)
                }.padding(11).frame(maxWidth: .infinity, alignment: .leading)
                    .background(Color.orange.opacity(0.09), in: RoundedRectangle(cornerRadius: 11))
                    .padding(.horizontal, 15).padding(.top, 9)

                HStack(spacing: 9) {
                    Image(systemName: "magnifyingglass").foregroundStyle(muted)
                    TextField("Search apps and games", text: $search).font(.system(size: 14)).tint(accent)
                        .autocorrectionDisabled()
                }.padding(13).background(panel, in: Capsule()).padding(.horizontal, 15).padding(.top, 12)

                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        ForEach(categories, id: \.self) { item in
                            Button { category = item } label: {
                                Text(item).font(.system(size: 10, weight: .semibold))
                                    .foregroundStyle(category == item ? .black : .white)
                                    .padding(.horizontal, 12).padding(.vertical, 8)
                                    .background(category == item ? accent : panel, in: Capsule())
                            }.buttonStyle(.plain)
                        }
                    }.padding(.horizontal, 15).padding(.vertical, 11)
                }

                if catalog.isLoading && catalog.apps.isEmpty {
                    ProgressView("Loading live catalogue…").tint(accent).foregroundStyle(muted)
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                } else if results.isEmpty {
                    VStack(spacing: 10) {
                        Image(systemName: catalog.errorMessage == nil ? "magnifyingglass" : "wifi.exclamationmark")
                            .font(.system(size: 28)).foregroundStyle(accent)
                        Text(catalog.errorMessage == nil ? "No matching apps" : "Catalogue unavailable")
                            .font(.system(size: 15, weight: .bold)).foregroundStyle(.white)
                        Text(catalog.errorMessage ?? "Try another search or category.")
                            .font(.system(size: 11)).foregroundStyle(muted).multilineTextAlignment(.center)
                        Button("Refresh catalogue") { Task { await catalog.refresh() } }
                            .font(.system(size: 12, weight: .bold)).foregroundStyle(accent)
                    }.padding(25).frame(maxWidth: .infinity, maxHeight: .infinity)
                } else {
                    ScrollView {
                        LazyVStack(spacing: 9) {
                            HStack {
                                Text("F-DROID CATALOGUE · NOT SIGNATURE-VERIFIED").font(.system(size: 9, weight: .heavy))
                                    .tracking(1).foregroundStyle(muted)
                                Spacer()
                                Text("\(results.count) APPS").font(.system(size: 9, weight: .bold)).foregroundStyle(accent)
                            }.padding(.horizontal, 15).padding(.top, 4)
                            ForEach(results) { app in
                                Button { selected = app } label: {
                                    HStack(spacing: 12) {
                                        Image(systemName: "app.fill").font(.system(size: 22)).foregroundStyle(accent)
                                            .frame(width: 48, height: 48).background(accent.opacity(0.10), in: RoundedRectangle(cornerRadius: 12))
                                        VStack(alignment: .leading, spacing: 4) {
                                            Text(app.name).font(.system(size: 12, weight: .bold)).foregroundStyle(.white).lineLimit(1)
                                            Text(app.summary.isEmpty ? app.packageName : app.summary)
                                                .font(.system(size: 10)).foregroundStyle(muted).lineLimit(2)
                                            Text(app.categories.prefix(2).joined(separator: " · "))
                                                .font(.system(size: 9)).foregroundStyle(accent)
                                        }
                                        Spacer()
                                        Image(systemName: "chevron.right").font(.system(size: 10)).foregroundStyle(muted)
                                    }.padding(11).background(panel, in: RoundedRectangle(cornerRadius: 15))
                                        .padding(.horizontal, 15)
                                }.buttonStyle(.plain)
                            }
                        }.padding(.bottom, 22)
                    }
                }
            }
            .background(background.ignoresSafeArea())
            .navigationTitle("Stride Store").navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .navigationBarTrailing) {
                    Button { Task { await catalog.refresh() } } label: { Image(systemName: "arrow.clockwise") }
                        .disabled(catalog.isLoading)
                }
            }
            .task { if catalog.apps.isEmpty { await catalog.refresh() } }
            .sheet(item: $selected) { StoreAppDetailSheet(app: $0, accent: accent, panel: panel, muted: muted, catalog: catalog) }
        }.preferredColorScheme(.dark)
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
                        Image(systemName: "app.fill").font(.system(size: 36)).foregroundStyle(accent)
                            .frame(width: 70, height: 70).background(panel, in: RoundedRectangle(cornerRadius: 17))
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
