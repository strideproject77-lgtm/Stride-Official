import SwiftUI

/// Built-in wallpapers for the iPhone-style Home Screen. Stored names are kept stable so a
/// wallpaper chosen in an earlier build still resolves; unknown names fall back to Aurora.
struct StrideWallpaperSpec {
    let name: String
    let title: String
    let palette: [Color]
    let glow: Color
    let accent: Color
    var showsStars = false
    var showsDunes = false
    var isCelosia = false
}

enum StrideWallpaperCatalog {
    private static func rgb(_ r: Double, _ g: Double, _ b: Double) -> Color {
        Color(red: r, green: g, blue: b)
    }

    static let all: [StrideWallpaperSpec] = [
        StrideWallpaperSpec(name: "celosia", title: "Celosia",
                            palette: [rgb(0.22, 0.05, 0.20), rgb(0.10, 0.03, 0.14)],
                            glow: rgb(0.80, 0.25, 0.45), accent: rgb(0.95, 0.45, 0.40), isCelosia: true),
        StrideWallpaperSpec(name: "aurora", title: "Aurora",
                            palette: [rgb(0.015, 0.23, 0.28), rgb(0.12, 0.055, 0.32)],
                            glow: rgb(0.18, 0.92, 0.74), accent: rgb(0.32, 0.48, 1)),
        StrideWallpaperSpec(name: "bloom", title: "Bloom",
                            palette: [rgb(0.16, 0.20, 0.78), rgb(0.52, 0.16, 0.62)],
                            glow: rgb(0.45, 0.62, 1.0), accent: rgb(1.0, 0.45, 0.75)),
        StrideWallpaperSpec(name: "ocean", title: "Ocean",
                            palette: [rgb(0.015, 0.35, 0.48), rgb(0.008, 0.055, 0.20)],
                            glow: .cyan, accent: rgb(0.12, 0.66, 0.82)),
        StrideWallpaperSpec(name: "glacier", title: "Glacier",
                            palette: [rgb(0.55, 0.85, 0.95), rgb(0.10, 0.30, 0.55)],
                            glow: rgb(0.90, 1.0, 1.0), accent: rgb(0.30, 0.70, 1.0)),
        StrideWallpaperSpec(name: "mint", title: "Mint",
                            palette: [rgb(0.55, 0.92, 0.80), rgb(0.05, 0.35, 0.40)],
                            glow: rgb(0.85, 1.0, 0.90), accent: rgb(0.20, 0.75, 0.70)),
        StrideWallpaperSpec(name: "forest", title: "Forest",
                            palette: [rgb(0.05, 0.30, 0.20), rgb(0.02, 0.10, 0.14)],
                            glow: rgb(0.30, 0.85, 0.55), accent: rgb(0.10, 0.55, 0.50)),
        StrideWallpaperSpec(name: "sunset", title: "Sunset",
                            palette: [rgb(0.98, 0.42, 0.34), rgb(0.28, 0.08, 0.34)],
                            glow: .orange, accent: .pink),
        StrideWallpaperSpec(name: "peach", title: "Peach",
                            palette: [rgb(1.0, 0.67, 0.52), rgb(0.62, 0.24, 0.42)],
                            glow: rgb(1.0, 0.85, 0.62), accent: rgb(1.0, 0.40, 0.50)),
        StrideWallpaperSpec(name: "rose", title: "Rose",
                            palette: [rgb(0.95, 0.45, 0.60), rgb(0.30, 0.08, 0.22)],
                            glow: rgb(1.0, 0.70, 0.75), accent: rgb(0.80, 0.20, 0.50)),
        StrideWallpaperSpec(name: "ember", title: "Ember",
                            palette: [rgb(0.95, 0.35, 0.10), rgb(0.20, 0.04, 0.06)],
                            glow: rgb(1.0, 0.65, 0.20), accent: rgb(0.90, 0.15, 0.20)),
        StrideWallpaperSpec(name: "lavender", title: "Lavender",
                            palette: [rgb(0.55, 0.50, 0.92), rgb(0.18, 0.14, 0.45)],
                            glow: rgb(0.85, 0.75, 1.0), accent: rgb(0.40, 0.60, 1.0)),
        StrideWallpaperSpec(name: "twilight", title: "Twilight",
                            palette: [rgb(0.20, 0.14, 0.45), rgb(0.04, 0.06, 0.20)],
                            glow: rgb(0.95, 0.50, 0.60), accent: rgb(0.30, 0.40, 0.90)),
        StrideWallpaperSpec(name: "cosmic", title: "Cosmic",
                            palette: [rgb(0.025, 0.035, 0.16), rgb(0.20, 0.08, 0.38)],
                            glow: .purple, accent: rgb(0.55, 0.30, 1), showsStars: true),
        StrideWallpaperSpec(name: "dunes", title: "Dunes",
                            palette: [rgb(0.78, 0.52, 0.34), rgb(0.24, 0.12, 0.20)],
                            glow: rgb(1, 0.76, 0.48), accent: rgb(0.90, 0.42, 0.28), showsDunes: true),
        StrideWallpaperSpec(name: "midnight", title: "Midnight",
                            palette: [rgb(0.015, 0.025, 0.075), rgb(0.035, 0.12, 0.22)],
                            glow: .blue, accent: rgb(0.10, 0.38, 0.62)),
        StrideWallpaperSpec(name: "graphite", title: "Graphite",
                            palette: [rgb(0.30, 0.32, 0.36), rgb(0.04, 0.05, 0.07)],
                            glow: rgb(0.55, 0.60, 0.68), accent: rgb(0.20, 0.25, 0.35)),
        StrideWallpaperSpec(name: "black", title: "Black",
                            palette: [.black, .black], glow: .black, accent: .black)
    ]

    static var names: [String] { all.map { $0.name } }

    static func spec(_ name: String) -> StrideWallpaperSpec {
        all.first(where: { $0.name == name }) ?? all[0]
    }
}
