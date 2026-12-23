import SwiftUI
import UIKit

/// iPhone-style App Switcher card for the running guest app.
///
/// Behaviour mirrors the system switcher: a blurred, dimmed backdrop; the app's live preview as a
/// continuous-corner card with its icon and name above it; the card follows the finger vertically and a
/// swipe up (by distance or flick velocity) closes the app; tapping the card returns to the app; tapping the
/// backdrop dismisses the switcher. Public SwiftUI materials are used for the blur.
struct StrideAppSwitcherView<Icon: View, Preview: View>: View {
    let title: String
    let status: String
    let isPaused: Bool
    let onResume: () -> Void
    let onClose: () -> Void
    let onFloat: () -> Void
    let onDismiss: () -> Void
    @ViewBuilder let icon: () -> Icon
    @ViewBuilder let preview: () -> Preview

    @State private var appeared = false
    @State private var dragOffset: CGFloat = 0
    @State private var isClosing = false

    private let cardCornerRadius: CGFloat = 36
    private let closeDistance: CGFloat = 110
    private let closeVelocity: CGFloat = 520

    var body: some View {
        GeometryReader { proxy in
            let screen = proxy.size
            let cardWidth = min(screen.width * 0.66, 400)
            let aspect = screen.height / max(screen.width, 1)
            let cardHeight = min(cardWidth * aspect, screen.height * 0.70)
            let progress = min(1, max(0, -dragOffset / max(screen.height * 0.5, 1)))

            ZStack {
                backdrop
                    .opacity(isClosing ? 0 : 1)
                    .onTapGesture { dismissSwitcher() }

                VStack(spacing: 14) {
                    header
                        .opacity(Double(1 - progress * 1.4))

                    card(width: cardWidth, height: cardHeight)
                        .offset(y: dragOffset)
                        .scaleEffect(CGFloat(1 - progress * 0.10))
                        .opacity(Double(1 - progress * 0.55))
                        .gesture(dragGesture(screenHeight: screen.height))
                        .onTapGesture { onResume() }
                        .accessibilityElement(children: .ignore)
                        .accessibilityLabel("\(title), \(status)")
                        .accessibilityHint("Double tap to return to the app")
                        .accessibilityAction(named: "Close app") { closeApp(screenHeight: screen.height) }

                    controls
                        .opacity(Double(1 - progress * 1.6))
                        .padding(.top, 6)
                }
                .scaleEffect(appeared ? 1 : 1.16)
                .opacity(appeared ? 1 : 0)
            }
            .frame(width: screen.width, height: screen.height)
        }
        .ignoresSafeArea()
        .onAppear {
            withAnimation(.spring(response: 0.42, dampingFraction: 0.84)) { appeared = true }
        }
    }

    private var backdrop: some View {
        ZStack {
            Rectangle().fill(.ultraThinMaterial)
            Color.black.opacity(0.42)
        }
        .ignoresSafeArea()
    }

    private var header: some View {
        HStack(spacing: 8) {
            icon()
                .frame(width: 30, height: 30)
                .clipShape(RoundedRectangle(cornerRadius: 7, style: .continuous))
            VStack(alignment: .leading, spacing: 1) {
                Text(title)
                    .font(.system(size: 14, weight: .semibold))
                    .foregroundStyle(.white)
                    .lineLimit(1)
                Text(status)
                    .font(.system(size: 11, weight: .regular))
                    .foregroundStyle(.white.opacity(0.62))
                    .lineLimit(1)
            }
        }
    }

    private func card(width: CGFloat, height: CGFloat) -> some View {
        preview()
            .frame(width: width, height: height)
            .background(Color.black)
            .clipShape(RoundedRectangle(cornerRadius: cardCornerRadius, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: cardCornerRadius, style: .continuous)
                    .stroke(Color.white.opacity(0.16), lineWidth: 0.8)
            )
            .shadow(color: .black.opacity(0.45), radius: 24, x: 0, y: 14)
            .contentShape(RoundedRectangle(cornerRadius: cardCornerRadius, style: .continuous))
    }

    private var controls: some View {
        VStack(spacing: 12) {
            HStack(spacing: 14) {
                glassButton(systemName: "macwindow", label: "Float", action: onFloat)
                glassButton(systemName: isPaused ? "play.fill" : "arrow.uturn.backward", label: isPaused ? "Resume" : "Return", action: onResume)
            }
            Text("Swipe up on the card to close")
                .font(.system(size: 12, weight: .regular))
                .foregroundStyle(.white.opacity(0.5))
        }
    }

    private func glassButton(systemName: String, label: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack(spacing: 7) {
                Image(systemName: systemName).font(.system(size: 14, weight: .semibold))
                Text(label).font(.system(size: 14, weight: .semibold))
            }
            .foregroundStyle(.white)
            .padding(.horizontal, 18)
            .frame(height: 40)
            .background(.ultraThinMaterial, in: Capsule())
            .overlay(Capsule().stroke(Color.white.opacity(0.16), lineWidth: 0.7))
        }
        .buttonStyle(.plain)
    }

    private func dragGesture(screenHeight: CGFloat) -> some Gesture {
        DragGesture(minimumDistance: 6)
            .onChanged { value in
                guard !isClosing else { return }
                let up = value.translation.height
                // Free movement upwards; a small rubber band when pulled down.
                dragOffset = up < 0 ? up : up * 0.18
            }
            .onEnded { value in
                guard !isClosing else { return }
                let velocity = value.predictedEndTranslation.height - value.translation.height
                if value.translation.height < -closeDistance || velocity < -closeVelocity {
                    closeApp(screenHeight: screenHeight)
                } else {
                    withAnimation(.spring(response: 0.34, dampingFraction: 0.78)) { dragOffset = 0 }
                }
            }
    }

    private func closeApp(screenHeight: CGFloat) {
        guard !isClosing else { return }
        isClosing = true
        UIImpactFeedbackGenerator(style: .light).impactOccurred()
        withAnimation(.easeIn(duration: 0.22)) { dragOffset = -screenHeight }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.24) { onClose() }
    }

    private func dismissSwitcher() {
        guard !isClosing else { return }
        withAnimation(.spring(response: 0.34, dampingFraction: 0.86)) { appeared = false }
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.18) { onDismiss() }
    }
}
