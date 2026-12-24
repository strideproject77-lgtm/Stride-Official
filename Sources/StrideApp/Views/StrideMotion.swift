import SwiftUI

/// Shared motion helpers that make the launcher feel alive: icons spring in with a short stagger
/// the first time a page appears, and every icon carries a faint glass rim like a real iOS icon.
struct StrideStaggeredAppear: ViewModifier {
    let index: Int
    @State private var shown = false

    func body(content: Content) -> some View {
        content
            .scaleEffect(shown ? 1 : 0.6)
            .opacity(shown ? 1 : 0)
            .offset(y: shown ? 0 : 14)
            .onAppear {
                guard !shown else { return }
                let delay = Double(min(index, 24)) * 0.028
                withAnimation(.spring(response: 0.46, dampingFraction: 0.72).delay(delay)) {
                    shown = true
                }
            }
    }
}

struct StrideIconGlassRim: ViewModifier {
    let size: CGFloat

    func body(content: Content) -> some View {
        content.overlay(
            RoundedRectangle(cornerRadius: size * 0.2237, style: .continuous)
                .strokeBorder(
                    LinearGradient(
                        colors: [Color.white.opacity(0.42), Color.white.opacity(0.04), Color.white.opacity(0.14)],
                        startPoint: .topLeading,
                        endPoint: .bottomTrailing
                    ),
                    lineWidth: 0.6
                )
                .allowsHitTesting(false)
        )
    }
}

extension View {
    func strideStaggeredAppear(index: Int) -> some View { modifier(StrideStaggeredAppear(index: index)) }
    func strideIconGlassRim(size: CGFloat) -> some View { modifier(StrideIconGlassRim(size: size)) }
}
