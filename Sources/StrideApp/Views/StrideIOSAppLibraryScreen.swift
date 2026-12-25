import SwiftUI
import UIKit
import LiquidGlass

/// iPhone-style App Library (iOS 27 look). It is drawn over the Home Screen wallpaper with a
/// blur, shows category tiles with a 2x2 icon grid, and switches to an A-Z list while searching.
/// Kept separate from Stride's own Library screen.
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

    private struct LibraryCategory: Identifiable {
        let title: String
        let symbol: String
        let apps: [ImportedAPK]
        var id: String { title }
    }

    private struct AlphabetSection: Identifiable {
        let letter: String
        let apps: [ImportedAPK]
        var id: String { letter }
    }

    private static var creationDates: [String: Date] = [:]

    /// File-system lookups are cached; the category list is rebuilt on every keystroke.
    private static func creationDate(of item: ImportedAPK) -> Date {
        let path = item.packageDirectoryURL.path
        if let cached = creationDates[path] { return cached }
        let date = (try? item.packageDirectoryURL.resourceValues(forKeys: [.creationDateKey]).creationDate) ?? .distantPast
        creationDates[path] = date
        return date
    }

    private var isSearching: Bool { searchFocused || !searchText.isEmpty }

    // MARK: Data

    private var categories: [LibraryCategory] {
        let sorted = packages.sorted {
            $0.displayName.localizedCaseInsensitiveCompare($1.displayName) == .orderedAscending
        }
        let suggested = Array(packages.sorted {
            let lhsPlayed = UserDefaults.standard.object(forKey: lastPlayedKey(for: $0)) as? Date ?? .distantPast
            let rhsPlayed = UserDefaults.standard.object(forKey: lastPlayedKey(for: $1)) as? Date ?? .distantPast
            if lhsPlayed != rhsPlayed { return lhsPlayed > rhsPlayed }
            return Self.creationDate(of: $0) > Self.creationDate(of: $1)
        }.prefix(8))
        let recent = Array(packages.sorted { Self.creationDate(of: $0) > Self.creationDate(of: $1) }.prefix(8))
        var output: [LibraryCategory] = []
        if !suggested.isEmpty { output.append(LibraryCategory(title: "Suggestions", symbol: "sparkles", apps: suggested)) }
        if !recent.isEmpty { output.append(LibraryCategory(title: "Recently Added", symbol: "clock", apps: recent)) }
        let groups = Dictionary(grouping: sorted) { item in
            StrideAppLibraryCategorizer.group(for: item.displayName, sourceName: item.packageDirectoryURL.deletingPathExtension().lastPathComponent)
        }
        let orderedGroups: [StrideAppLibraryGroup] = [.utilities, .creativity, .social, .entertainment, .productivityFinance, .informationReading, .games, .other]
        for group in orderedGroups {
            let apps = groups[group, default: []]
            guard !apps.isEmpty else { continue }
            output.append(LibraryCategory(title: group.title, symbol: group.symbol, apps: apps))
        }
        return output
    }

    private var matchingApps: [ImportedAPK] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines)
        return packages.filter { query.isEmpty || $0.displayName.localizedCaseInsensitiveContains(query) }
            .sorted { $0.displayName.localizedCaseInsensitiveCompare($1.displayName) == .orderedAscending }
    }

    private var alphabetSections: [AlphabetSection] {
        var buckets: [String: [ImportedAPK]] = [:]
        for item in matchingApps {
            buckets[sectionLetter(for: item.displayName), default: []].append(item)
        }
        let letters = buckets.keys.sorted { lhs, rhs in
            if lhs == "#" { return false }
            if rhs == "#" { return true }
            return lhs < rhs
        }
        return letters.map { AlphabetSection(letter: $0, apps: buckets[$0] ?? []) }
    }

    private func sectionLetter(for name: String) -> String {
        guard let first = name.trimmingCharacters(in: .whitespacesAndNewlines).uppercased().first,
              first.isLetter else { return "#" }
        return String(first)
    }

    private func lastPlayedKey(for item: ImportedAPK) -> String {
        "stride.lastPlayed.\(item.packageDirectoryURL.standardizedFileURL.path)"
    }

    // MARK: Body

    var body: some View {
        GlassScene(material: .regular, appearance: .dark, motion: .full) {
            GlassContent {
                ZStack {
                    LinearGradient(
                        colors: [Color(red: 0.025, green: 0.035, blue: 0.075),
                                 Color(red: 0.075, green: 0.085, blue: 0.15),
                                 Color(red: 0.025, green: 0.03, blue: 0.065)],
                        startPoint: .topLeading, endPoint: .bottomTrailing
                    )
                    RadialGradient(colors: [Color.white.opacity(0.18), .clear],
                                   center: .topLeading, startRadius: 2, endRadius: 470)
                    RadialGradient(colors: [accent.opacity(0.26), .clear],
                                   center: .bottomTrailing, startRadius: 8, endRadius: 390)
                    RadialGradient(colors: [Color.blue.opacity(0.12), .clear],
                                   center: .center, startRadius: 4, endRadius: 300)
                }
            }
            .ignoresSafeArea()

            ZStack {
                ScrollViewReader { proxy in
                    ZStack(alignment: .trailing) {
                        ScrollView(showsIndicators: false) {
                            VStack(alignment: .leading, spacing: 19) {
                                appLibraryHeading
                                topBar
                                if isSearching {
                                    searchResults
                                } else if packages.isEmpty {
                                    emptyState
                                } else {
                                    categoryGrid
                                }
                            }
                            .padding(.horizontal, 18)
                            .padding(.top, 10)
                            .padding(.bottom, 40)
                        }
                        if isSearching && !alphabetSections.isEmpty {
                            indexRail(proxy: proxy).padding(.trailing, 3)
                        }
                    }
                }

                if let category = selectedCategory {
                    categoryOverlay(category)
                        .transition(.opacity.combined(with: .scale(scale: 0.97)))
                        .zIndex(2)
                }
            }
        }
        .preferredColorScheme(.dark)
        .animation(.spring(response: 0.38, dampingFraction: 0.86), value: selectedCategory?.id)
        .animation(.easeInOut(duration: 0.2), value: isSearching)
    }

    // MARK: Top bar

    private var appLibraryHeading: some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(alignment: .firstTextBaseline) {
                Text("App Library")
                    .font(.system(size: 31, weight: .bold, design: .rounded))
                    .foregroundStyle(.white)
                Spacer()
                Text("\(packages.count) APPS")
                    .font(.system(size: 9, weight: .heavy))
                    .tracking(1.2)
                    .foregroundStyle(.white.opacity(0.7))
            }
            Text(isSearching ? "Search all imported apps" : "Everything you have installed in Stride")
                .font(.system(size: 12, weight: .regular))
                .foregroundStyle(.white.opacity(0.74))
        }
        .padding(.top, 8)
    }

    private var topBar: some View {
        HStack(spacing: 10) {
            HStack(spacing: 8) {
                Image(systemName: "magnifyingglass")
                    .font(.system(size: 15, weight: .medium))
                    .foregroundStyle(.white.opacity(0.62))
                TextField("App Library", text: $searchText)
                    .focused($searchFocused)
                    .autocorrectionDisabled()
                    .textInputAutocapitalization(.never)
                    .submitLabel(.search)
                    .foregroundStyle(.white)
                    .tint(.white)
                if !searchText.isEmpty {
                    Button { searchText = "" } label: {
                        Image(systemName: "xmark.circle.fill").foregroundStyle(.white.opacity(0.55))
                    }
                    .buttonStyle(.plain)
                }
            }
            .font(.system(size: 16))
            .padding(.horizontal, 14)
            .frame(height: 44)
            .background {
                libraryGlass(Capsule())
                    .overlay(Capsule().fill(
                        LinearGradient(colors: [.white.opacity(0.075), .clear, .black.opacity(0.08)],
                                       startPoint: .top, endPoint: .bottom)
                    ))
            }
            .overlay(Capsule().strokeBorder(
                LinearGradient(colors: [.white.opacity(0.34), .white.opacity(0.10), .black.opacity(0.12)],
                               startPoint: .topLeading, endPoint: .bottomTrailing), lineWidth: 0.8
            ))
            .shadow(color: .black.opacity(0.13), radius: 14, y: 6)

            if isSearching {
                Button("Cancel") {
                    searchText = ""
                    searchFocused = false
                }
                .font(.system(size: 16))
                .foregroundStyle(.white)
            } else {
                Menu {
                    Button(action: onImport) {
                        Label("Import App", systemImage: "plus")
                    }
                    Button {
                        if let recent = categories.first(where: { $0.title == "Recently Added" }) {
                            withAnimation(.spring(response: 0.34, dampingFraction: 0.82)) { selectedCategory = recent }
                        }
                    } label: { Label("Recently Added", systemImage: "clock") }
                    Button {
                        if let games = categories.first(where: { $0.title == "Games" }) {
                            withAnimation(.spring(response: 0.34, dampingFraction: 0.82)) { selectedCategory = games }
                        }
                    } label: { Label("Games", systemImage: "gamecontroller") }
                } label: {
                    Image(systemName: "ellipsis")
                        .font(.system(size: 16, weight: .semibold))
                        .foregroundStyle(.white)
                        .frame(width: 44, height: 44)
                        .background { libraryGlass(Circle()) }
                        .overlay(Circle().strokeBorder(Color.white.opacity(0.22), lineWidth: 0.8))
                        .shadow(color: .black.opacity(0.14), radius: 10, y: 4)
                }
                .accessibilityLabel("App Library options")
            }
        }
    }

    // MARK: Category tiles

    private var categoryGrid: some View {
        StrideAppIconGrid(columns: 2, columnSpacing: 12, rowSpacing: 17) {
            ForEach(categories) { category in categoryTile(category) }
        }
    }

    private func categoryTile(_ category: LibraryCategory) -> some View {
        VStack(alignment: .leading, spacing: 7) {
            GeometryReader { geometry in
                let gap: CGFloat = 10
                let pad: CGFloat = 12
                let icon = min(54, max(30, (geometry.size.height - pad * 2 - gap) / 2))
                let apps = category.apps
                let direct = apps.count > 4 ? Array(apps.prefix(3)) : Array(apps.prefix(4))
                let overflow = apps.count > 4 ? Array(apps.dropFirst(3).prefix(4)) : []
                let slots = direct.count + (overflow.isEmpty ? 0 : 1)
                ZStack {
                    libraryGlass(RoundedRectangle(cornerRadius: 23, style: .continuous))
                        .contentShape(RoundedRectangle(cornerRadius: 23, style: .continuous))
                        .onTapGesture {
                            withAnimation(.spring(response: 0.34, dampingFraction: 0.82)) {
                                selectedCategory = category
                            }
                        }
                    RoundedRectangle(cornerRadius: 23, style: .continuous)
                        .fill(LinearGradient(
                            colors: [.white.opacity(0.075), .clear, .black.opacity(0.10)],
                            startPoint: .topLeading, endPoint: .bottomTrailing
                        ))
                        .allowsHitTesting(false)
                    RoundedRectangle(cornerRadius: 23, style: .continuous)
                        .strokeBorder(LinearGradient(
                            colors: [.white.opacity(0.34), .white.opacity(0.13), .black.opacity(0.12)],
                            startPoint: .topLeading, endPoint: .bottomTrailing
                        ), lineWidth: 0.85)
                        .allowsHitTesting(false)
                    RoundedRectangle(cornerRadius: 23, style: .continuous)
                        .trim(from: 0.02, to: 0.43)
                        .stroke(.white.opacity(0.20), style: StrokeStyle(lineWidth: 0.65, lineCap: .round))
                        .padding(1)
                        .allowsHitTesting(false)
                    VStack(spacing: gap) {
                        HStack(spacing: gap) {
                            tileSlot(index: 0, direct: direct, overflow: overflow, category: category, size: icon)
                            tileSlot(index: 1, direct: direct, overflow: overflow, category: category, size: icon)
                        }
                        HStack(spacing: gap) {
                            tileSlot(index: 2, direct: direct, overflow: overflow, category: category, size: icon)
                            tileSlot(index: 3, direct: direct, overflow: overflow, category: category, size: icon)
                        }
                    }
                    .padding(pad)
                    .opacity(slots == 0 ? 0 : 1)
                }
            }
            .aspectRatio(1.28, contentMode: .fit)

            Text(category.title)
                .font(.system(size: 13, weight: .medium))
                .foregroundStyle(.white.opacity(0.96))
                .lineLimit(1)
                .padding(.leading, 4)
        }
    }

    /// Slot `index` of the 2x2 tile: a launchable icon, the mini-folder cluster, or empty space.
    @ViewBuilder
    private func tileSlot(index: Int, direct: [ImportedAPK], overflow: [ImportedAPK],
                          category: LibraryCategory, size: CGFloat) -> some View {
        if index < direct.count {
            let item = direct[index]
            Button { onSelect(item) } label: {
                StrideLauncherIcon(data: item.iconData, accent: accent, size: size)
                    .shadow(color: .black.opacity(0.22), radius: 3, y: 1)
            }
            .buttonStyle(StrideIconPressStyle())
            .contextMenu {
                Button { onQuickLaunch(item) } label: { Label("Open", systemImage: "play.fill") }
                Button(role: .destructive) { onDelete(item) } label: { Label("Delete", systemImage: "trash") }
            }
            .accessibilityLabel(item.displayName)
        } else if index == direct.count && !overflow.isEmpty {
            Button { selectedCategory = category } label: {
                let mini = (size - 5) / 2
                VStack(spacing: 5) {
                    HStack(spacing: 5) { miniIcon(overflow, 0, mini); miniIcon(overflow, 1, mini) }
                    HStack(spacing: 5) { miniIcon(overflow, 2, mini); miniIcon(overflow, 3, mini) }
                }
                .frame(width: size, height: size)
            }
            .buttonStyle(StrideIconPressStyle())
            .accessibilityLabel("\(category.title), \(category.apps.count) apps")
        } else {
            Color.clear.frame(width: size, height: size)
        }
    }

    @ViewBuilder
    private func miniIcon(_ apps: [ImportedAPK], _ index: Int, _ size: CGFloat) -> some View {
        if index < apps.count {
            StrideLauncherIcon(data: apps[index].iconData, accent: accent, size: size)
        } else {
            Color.clear.frame(width: size, height: size)
        }
    }

    // MARK: Expanded category

    private func categoryOverlay(_ category: LibraryCategory) -> some View {
        ZStack {
            Color.black.opacity(0.38)
                .ignoresSafeArea()
                .onTapGesture { selectedCategory = nil }
            VStack(spacing: 12) {
                HStack(spacing: 8) {
                    Image(systemName: category.symbol)
                        .font(.system(size: 14, weight: .semibold))
                    Text(category.title)
                        .font(.system(size: 17, weight: .semibold))
                    Spacer()
                    Button { selectedCategory = nil } label: {
                        Image(systemName: "xmark")
                            .font(.system(size: 12, weight: .bold))
                            .frame(width: 28, height: 28)
                            .background(Color.white.opacity(0.16), in: Circle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel("Close")
                }
                .foregroundStyle(.white)
                ScrollView(showsIndicators: false) {
                    StrideAppIconGrid(columns: 4, columnSpacing: 12, rowSpacing: 18) {
                        ForEach(category.apps) { item in
                            Button { onSelect(item) } label: {
                                VStack(spacing: 5) {
                                    StrideLauncherIcon(data: item.iconData, accent: accent, size: 58)
                                    Text(item.displayName)
                                        .font(.system(size: 11, weight: .medium))
                                        .foregroundStyle(.white)
                                        .lineLimit(2)
                                        .multilineTextAlignment(.center)
                                }
                                .frame(maxWidth: .infinity)
                            }
                            .buttonStyle(StrideIconPressStyle())
                            .contextMenu {
                                Button { onQuickLaunch(item) } label: { Label("Open", systemImage: "play.fill") }
                                Button(role: .destructive) { onDelete(item) } label: { Label("Delete", systemImage: "trash") }
                            }
                        }
                    }
                    .padding(.vertical, 4)
                }
                .frame(maxHeight: 420)
            }
            .padding(18)
            .background {
                let panel = RoundedRectangle(cornerRadius: 34, style: .continuous)
                libraryGlass(panel)
                panel.fill(LinearGradient(
                    colors: [.white.opacity(0.075), .clear, .black.opacity(0.12)],
                    startPoint: .topLeading, endPoint: .bottomTrailing
                ))
            }
            .overlay(RoundedRectangle(cornerRadius: 34, style: .continuous)
                .strokeBorder(LinearGradient(
                    colors: [.white.opacity(0.38), .white.opacity(0.12), .black.opacity(0.12)],
                    startPoint: .topLeading, endPoint: .bottomTrailing
                ), lineWidth: 0.9))
            .padding(.horizontal, 22)
            .shadow(color: .black.opacity(0.3), radius: 24, y: 10)
        }
    }

    // MARK: Search list (A-Z)

    private var searchResults: some View {
        VStack(alignment: .leading, spacing: 0) {
            ForEach(alphabetSections) { section in
                Text(section.letter)
                    .font(.system(size: 13, weight: .semibold))
                    .foregroundStyle(.white.opacity(0.62))
                    .padding(.top, 14)
                    .padding(.bottom, 4)
                    .padding(.leading, 4)
                    .id("section-\(section.letter)")
                VStack(spacing: 0) {
                    ForEach(section.apps) { item in
                        Button { onSelect(item) } label: {
                            HStack(spacing: 12) {
                                StrideLauncherIcon(data: item.iconData, accent: accent, size: 42)
                                Text(item.displayName)
                                    .font(.system(size: 16, weight: .regular))
                                    .foregroundStyle(.white)
                                    .lineLimit(1)
                                Spacer()
                            }
                            .padding(.vertical, 8)
                            .padding(.horizontal, 12)
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(StrideIconPressStyle())
                        .contextMenu {
                            Button { onQuickLaunch(item) } label: { Label("Open", systemImage: "play.fill") }
                            Button(role: .destructive) { onDelete(item) } label: { Label("Delete", systemImage: "trash") }
                        }
                        if item.id != section.apps.last?.id {
                            Divider().overlay(Color.white.opacity(0.10)).padding(.leading, 66)
                        }
                    }
                }
                .background {
                    let rowShape = RoundedRectangle(cornerRadius: 20, style: .continuous)
                    libraryGlass(rowShape)
                }
                .overlay(RoundedRectangle(cornerRadius: 20, style: .continuous)
                    .strokeBorder(.white.opacity(0.16), lineWidth: 0.7))
                .padding(.trailing, 14)
            }
            if matchingApps.isEmpty {
                Text("No apps found")
                    .font(.system(size: 15))
                    .foregroundStyle(.white.opacity(0.7))
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 40)
            }
        }
    }

    private func indexRail(proxy: ScrollViewProxy) -> some View {
        VStack(spacing: 1) {
            ForEach(alphabetSections) { section in
                Button {
                    withAnimation(.easeInOut(duration: 0.15)) {
                        proxy.scrollTo("section-\(section.letter)", anchor: .top)
                    }
                } label: {
                    Text(section.letter)
                        .font(.system(size: 10, weight: .bold))
                        .foregroundStyle(.white.opacity(0.85))
                        .frame(width: 18, height: 15)
                }
                .buttonStyle(.plain)
            }
        }
    }

    private var emptyState: some View {
        VStack(spacing: 12) {
            Image(systemName: "square.grid.2x2")
                .font(.system(size: 34, weight: .light))
                .foregroundStyle(.white.opacity(0.7))
            Text("Your App Library is empty")
                .font(.system(size: 17, weight: .semibold))
                .foregroundStyle(.white)
            Text("Imported Android apps will appear here.")
                .font(.system(size: 13))
                .foregroundStyle(.white.opacity(0.7))
            Button(action: onImport) {
                Label("Import App", systemImage: "plus")
                    .font(.system(size: 14, weight: .semibold))
                    .padding(.horizontal, 18)
                    .padding(.vertical, 11)
                    .background(accent, in: Capsule())
                    .foregroundStyle(.white)
            }
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, 55)
    }
}


/// Glass renderer: the Metal package powers iOS 17–25; iOS 26+ uses
/// Apple's native glass material while preserving the same shape and layout.
@ViewBuilder
private func libraryGlass<S: InsettableShape>(_ shape: S) -> some View {
    if #available(iOS 26.0, *) {
        Color.clear
            .glassEffect(.regular, in: shape)
            .overlay {
                shape.strokeBorder(
                    LinearGradient(
                        colors: [.white.opacity(0.30), .white.opacity(0.09), .black.opacity(0.12)],
                        startPoint: .topLeading, endPoint: .bottomTrailing
                    ),
                    lineWidth: 0.7
                )
            }
    } else {
        GlassSurface(material: .regular, appearance: .dark, radius: 23, interactive: true) {
            Color.clear
        }
        .clipShape(shape)
        .overlay {
            shape.strokeBorder(
                LinearGradient(
                    colors: [.white.opacity(0.34), .white.opacity(0.12), .black.opacity(0.12)],
                    startPoint: .topLeading, endPoint: .bottomTrailing
                ),
                lineWidth: 0.8
            )
        }
    }
}
