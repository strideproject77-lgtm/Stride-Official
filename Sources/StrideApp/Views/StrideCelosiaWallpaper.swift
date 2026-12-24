import SwiftUI

/// Procedural "Celosia"-style wallpaper: sweeping, overlapping petal curves with soft shadows,
/// drawn in SwiftUI so it stays resolution independent and ships no copied artwork.
/// It is an original approximation of the iOS 27 stock look described in public coverage
/// (layered curves, soft shadows, Light and Dark variants) — not Apple's actual image.
struct StrideCelosiaWallpaper: View {
    var isDark: Bool = true

    private struct Petal {
        let rotation: Double
        let offsetX: CGFloat
        let offsetY: CGFloat
        let width: CGFloat
        let height: CGFloat
        let hueShift: Double
    }

    private let petals: [Petal] = [
        Petal(rotation: -28, offsetX: -0.30, offsetY: -0.30, width: 1.15, height: 0.62, hueShift: 0.00),
        Petal(rotation: 18, offsetX: 0.32, offsetY: -0.12, width: 1.10, height: 0.58, hueShift: 0.04),
        Petal(rotation: -12, offsetX: -0.22, offsetY: 0.12, width: 1.20, height: 0.60, hueShift: 0.08),
        Petal(rotation: 30, offsetX: 0.28, offsetY: 0.30, width: 1.12, height: 0.56, hueShift: 0.12),
        Petal(rotation: -34, offsetX: -0.20, offsetY: 0.50, width: 1.18, height: 0.58, hueShift: 0.16)
    ]

    var body: some View {
        GeometryReader { geometry in
            let size = geometry.size
            ZStack {
                LinearGradient(
                    colors: isDark
                        ? [Color(red: 0.10, green: 0.03, blue: 0.14), Color(red: 0.22, green: 0.05, blue: 0.20)]
                        : [Color(red: 1.00, green: 0.93, blue: 0.94), Color(red: 0.99, green: 0.80, blue: 0.84)],
                    startPoint: .top, endPoint: .bottom
                )
                ForEach(Array(petals.enumerated()), id: \.offset) { index, petal in
                    Ellipse()
                        .fill(LinearGradient(colors: petalColors(index: index, shift: petal.hueShift),
                                             startPoint: .topLeading, endPoint: .bottomTrailing))
                        .frame(width: size.width * petal.width, height: size.height * petal.height)
                        .rotationEffect(.degrees(petal.rotation))
                        .offset(x: size.width * petal.offsetX, y: size.height * petal.offsetY)
                        .shadow(color: Color.black.opacity(isDark ? 0.45 : 0.18), radius: 28, x: 0, y: 14)
                }
            }
            .frame(width: size.width, height: size.height)
            .clipped()
        }
        .ignoresSafeArea()
    }

    private func petalColors(index: Int, shift: Double) -> [Color] {
        let t = Double(index) / Double(max(petals.count - 1, 1))
        if isDark {
            return [
                Color(hue: 0.93 + shift * 0.25, saturation: 0.72, brightness: 0.62 + 0.20 * t),
                Color(hue: 0.99 + shift * 0.20, saturation: 0.78, brightness: 0.34 + 0.16 * t)
            ]
        }
        return [
            Color(hue: 0.96 + shift * 0.15, saturation: 0.30 + 0.12 * t, brightness: 1.0),
            Color(hue: 0.02 + shift * 0.15, saturation: 0.46 + 0.14 * t, brightness: 0.96)
        ]
    }
}
