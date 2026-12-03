import SwiftUI
import UIKit

/// iPhone-only App Library. Kept separate from Stride's own Library screen.
struct StrideIOSAppLibraryScreen: View {
    let packages: [ImportedAPK]
    let accent: Color
    let onSelect: (ImportedAPK) -> Void
    let onQuickLaunch: (ImportedAPK) -> Void
    let onDelete: (ImportedAPK) -> Void
    let onImport: () -> Void

    @State private var searchText = ""
    @State private var selectedCategory: LibraryCategory?
    @FocusState private var searchFocused: Bool

    private let columns = [GridItem(.flexible(), spacing: 12), GridItem(.flexible(), spacing: 12)]
    private let miniColumns = [GridItem(.flexible(), spacing: 5), GridItem(.flexible(), spacing: 5)]

    private struct LibraryCategory: Identifiable {
        let title: String
        let symbol: String
        let apps: [ImportedAPK]
        var id: String { title }
    }

    private var categories: [LibraryCategory] {
        let rules: [(String, String, [String])] = [
            ("Suggestions", "sparkles", []),
            ("Recently Added", "clock", []),
            ("Utilities", "wrench.and.screwdriver.fill", ["tool", "file", "calculator", "clock", "settings", "browser", "vpn"]),
            ("Creativity", "paintpalette.fill", ["camera", "photo", "draw", "editor", "design", "paint"]),
            ("Social", "person.2.fill", ["chat", "social", "message", "telegram", "discord", "whatsapp", "instagram", "facebook"]),
            ("Entertainment", "play.rectangle.fill", ["video", "music", "player", "stream", "movie", "tv", "media"]),
            ("Productivity", "briefcase.fill", ["office", "document", "sheet", "finance", "bank", "wallet", "pay"]),
            ("Information", "book.fill", ["book", "news", "reader", "wiki"]),
            ("Games", "gamecontroller.fill", ["game", "racing", "surfer", "hill", "driving", "2048", "pool", "clash", "subway", "angry", "car", "football", "soccer"])
        ]
        var assigned = Set<String>()
        var output: [LibraryCategory] = []
        let sorted = packages.sorted { $0.displayName.localizedCaseInsensitiveCompare($1.displayName) == .orderedAscending }
        let recent = Array(packages.sorted {
            let a = (try? $0.packageDirectoryURL.resourceValues(forKeys: [.creationDateKey]).creationDate) ?? .distantPast
            let b = (try? $1.packageDirectoryURL.resourceValues(forKeys: [.creationDateKey]).creationDate) ?? .distantPast
            return a > b
        }.prefix(4))
        let suggested = Array(packages.sorted {
            let a = UserDefaults.standard.object(forKey: lastPlayedKey(for: $0)) as? Date ?? .distantPast
            let b = UserDefaults.standard.object(forKey: lastPlayedKey(for: $1)) as? Date ?? .distantPast
            return a > b
        }.prefix(4))
        if !suggested.isEmpty { output.append(LibraryCategory(title: "Suggestions", symbol: "sparkles", apps: suggested)) }
        if !recent.isEmpty { output.append(LibraryCategory(title: "Recently Added", symbol: "clock", apps: recent)) }
        for (name, symbol, terms) in rules where !terms.isEmpty {
            let matches = sorted.filter { item in
                let key = item.packageDirectoryURL.standardizedFileURL.path
                guard !assigned.contains(key), terms.contains(where: { item.displayName.localizedCaseInsensitiveContains($0) }) else { return false }
                assigned.insert(key)
                return true
            }
            if !matches.isEmpty { output.append(LibraryCategory(title: name, symbol: symbol, apps: matches)) }
        }
        let others = sorted.filter { !assigned.contains($0.packageDirectoryURL.standardizedFileURL.path) }
        if !others.isEmpty { output.append(LibraryCategory(title: "Other", symbol: "square.grid.2x2.fill", apps: others)) }
        return output
    }

    private var matchingApps: [ImportedAPK] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines)
        return packages.filter { query.isEmpty || $0.displayName.localizedCaseInsensitiveContains(query) }
            .sorted { $0.displayName.localizedCaseInsensitiveCompare($1.displayName) == .orderedAscending }
    }

    private func lastPlayedKey(for item: ImportedAPK) -> String {
        "stride.lastPlayed.\(item.packageDirectoryURL.standardizedFileURL.path)"
    }

    var body: some View {
        ZStack {
            Color(uiColor: .systemBackground).ignoresSafeArea()
            ScrollView(showsIndicators: false) {
                VStack(alignment: .leading, spacing: 20) {
                    HStack(alignment: .firstTextBaseline) {
                        Text("App Library")
                            .font(.system(size: 31, weight: .bold, design: .rounded))
                            .foregroundStyle(.primary)
                        Spacer()
                        Button(action: onImport) {
                            Image(systemName: "plus")
                                .font(.system(size: 15, weight: .semibold))
                                .foregroundStyle(.primary)
                                .frame(width: 32, height: 32)
                                .background(.thinMaterial, in: Circle())
                        }
                        .accessibilityLabel("Add app")
                    }
                    searchBar
                    if searchFocused || !searchText.isEmpty {
                        searchResults
                    } else if packages.isEmpty {
                        emptyState
                    } else {
                        LazyVGrid(columns: columns, spacing: 13) {
                            ForEach(categories) { category in categoryTile(category) }
                        }
                    }
                }
                .padding(.horizontal, 16)
                .padding(.top, 12)
                .padding(.bottom, 36)
            }
        }
        .preferredColorScheme(.dark)
        .sheet(item: $selectedCategory) { categoryDetail($0) }
    }

    private var searchBar: some View {
        HStack(spacing: 9) {
            Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
            TextField("App Library", text: $searchText)
                .focused($searchFocused)
                .autocorrectionDisabled()
                .textInputAutocapitalization(.never)
                .foregroundStyle(.primary)
            if !searchText.isEmpty {
                Button { searchText = "" } label: {
                    Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
            }
        }
        .font(.system(size: 16))
        .padding(.horizontal, 14)
        .frame(height: 43)
        .background(.regularMaterial, in: Capsule())
    }

    private func categoryTile(_ category: LibraryCategory) -> some View {
        Button { selectedCategory = category } label: {
            VStack(alignment: .leading, spacing: 9) {
                LazyVGrid(columns: miniColumns, spacing: 7) {
                    ForEach(Array(category.apps.prefix(4))) { item in
                        StrideLauncherIcon(data: item.iconData, accent: accent, size: 43)
                            .frame(maxWidth: .infinity)
                    }
                    ForEach(0..<max(0, 4 - min(4, category.apps.count)), id: \.self) { _ in
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .fill(Color.primary.opacity(0.055))
                            .frame(width: 43, height: 43)
                            .frame(maxWidth: .infinity)
                    }
                }
                HStack(spacing: 5) {
                    Text(category.title)
                        .font(.system(size: 12, weight: .semibold))
                        .lineLimit(1)
                    Spacer(minLength: 0)
                    Text("\(category.apps.count)")
                        .font(.system(size: 10, weight: .medium))
                        .foregroundStyle(.secondary)
                }
                .foregroundStyle(.primary)
            }
            .padding(11)
            .frame(maxWidth: .infinity, minHeight: 126, alignment: .topLeading)
            .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 21, style: .continuous))
            .overlay(RoundedRectangle(cornerRadius: 21, style: .continuous).stroke(Color.primary.opacity(0.08), lineWidth: 0.7))
        }
        .buttonStyle(.plain)
    }

    private var searchResults: some View {
        VStack(spacing: 0) {
            ForEach(matchingApps) { item in
                Button { onSelect(item) } label: {
                    HStack(spacing: 12) {
                        StrideLauncherIcon(data: item.iconData, accent: accent, size: 40)
                        Text(item.displayName).font(.system(size: 15, weight: .medium)).foregroundStyle(.primary)
                        Spacer()
                        Image(systemName: "chevron.right").font(.system(size: 11, weight: .semibold)).foregroundStyle(.tertiary)
                    }
                    .padding(.vertical, 9)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .contextMenu {
                    Button { onQuickLaunch(item) } label: { Label("Open", systemImage: "play.fill") }
                    Button(role: .destructive) { onDelete(item) } label: { Label("Delete", systemImage: "trash") }
                }
                if item.id != matchingApps.last?.id { Divider().opacity(0.45) }
            }
            if matchingApps.isEmpty {
                Text("No apps found").font(.system(size: 14)).foregroundStyle(.secondary).padding(22)
            }
        }
        .padding(.horizontal, 13)
        .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 19, style: .continuous))
    }

    private func categoryDetail(_ category: LibraryCategory) -> some View {
        NavigationView {
            ScrollView {
                LazyVGrid(columns: columns, spacing: 22) {
                    ForEach(category.apps) { item in
                        Button { onSelect(item) } label: {
                            VStack(spacing: 7) {
                                StrideLauncherIcon(data: item.iconData, accent: accent, size: 58)
                                Text(item.displayName)
                                    .font(.system(size: 12, weight: .medium))
                                    .foregroundStyle(.primary)
                                    .lineLimit(2)
                                    .multilineTextAlignment(.center)
                            }
                            .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.plain)
                        .contextMenu {
                            Button { onQuickLaunch(item) } label: { Label("Open", systemImage: "play.fill") }
                            Button(role: .destructive) { onDelete(item) } label: { Label("Delete", systemImage: "trash") }
                        }
                    }
                }
                .padding(18)
            }
            .background(Color(uiColor: .systemBackground))
            .navigationTitle(category.title)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .navigationBarTrailing) {
                    Button("Done") { selectedCategory = nil }
                }
            }
        }
        .preferredColorScheme(.dark)
    }

    private var emptyState: some View {
        VStack(spacing: 12) {
            Image(systemName: "square.grid.2x2").font(.system(size: 34, weight: .light)).foregroundStyle(.secondary)
            Text("Your App Library is empty").font(.system(size: 17, weight: .semibold))
            Text("Imported Android apps will appear here.").font(.system(size: 13)).foregroundStyle(.secondary)
            Button(action: onImport) { Label("Import App", systemImage: "plus").font(.system(size: 14, weight: .semibold)).padding(.horizontal, 18).padding(.vertical, 11).background(accent, in: Capsule()).foregroundStyle(.white) }
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, 55)
    }
}
