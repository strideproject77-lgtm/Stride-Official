import SwiftUI

/// First-launch onboarding: a hero header, an iOS-style grouped selection list for the execution mode and a
/// pinned primary button. Behaviour (binding, completion callback, wording of the modes) is unchanged.
struct StrideWelcomeView: View {
    @Binding var selectedModeRaw: String
    let accent: Color
    let background: Color
    let panel: Color
    let muted: Color
    let onComplete: () -> Void

    private var selectedMode: StrideExecutionMode {
        StrideExecutionMode(rawValue: selectedModeRaw) ?? .jitless
    }

    var body: some View {
        ZStack(alignment: .bottom) {
            background.ignoresSafeArea()
            ScrollView(showsIndicators: false) {
                VStack(alignment: .leading, spacing: 26) {
                    hero
                    VStack(alignment: .leading, spacing: 10) {
                        Text("How do you want to use Stride?")
                            .font(.system(size: 13, weight: .semibold))
                            .foregroundStyle(muted)
                            .padding(.horizontal, 4)
                        VStack(spacing: 0) {
                            ForEach(Array(StrideExecutionMode.allCases.enumerated()), id: \.element.id) { index, mode in
                                if index > 0 { Divider().overlay(Color.white.opacity(0.08)).padding(.leading, 54) }
                                modeRow(mode)
                            }
                        }
                        .background(panel, in: RoundedRectangle(cornerRadius: 18, style: .continuous))
                        .overlay(RoundedRectangle(cornerRadius: 18, style: .continuous).stroke(Color.white.opacity(0.08), lineWidth: 0.8))
                    }
                    Text("Compatibility is still in development. Not every app or game will run, and Stride reports exactly what happens in each session log.")
                        .font(.system(size: 12))
                        .foregroundStyle(muted)
                        .fixedSize(horizontal: false, vertical: true)
                        .padding(.horizontal, 4)
                }
                .padding(.horizontal, 22)
                .padding(.top, 56)
                .padding(.bottom, 120)
            }
            continueBar
        }
        .preferredColorScheme(.dark)
    }

    private var hero: some View {
        VStack(alignment: .leading, spacing: 14) {
            ZStack {
                RoundedRectangle(cornerRadius: 18, style: .continuous)
                    .fill(LinearGradient(colors: [accent, accent.opacity(0.55)], startPoint: .topLeading, endPoint: .bottomTrailing))
                Image(systemName: "figure.walk.motion")
                    .font(.system(size: 28, weight: .semibold))
                    .foregroundStyle(.white)
            }
            .frame(width: 64, height: 64)
            .shadow(color: accent.opacity(0.4), radius: 14, y: 6)
            Text("Welcome to Stride")
                .font(.system(size: 32, weight: .bold))
                .foregroundStyle(.white)
            Text("Keep your Android apps in one iPhone-style library and try them on Stride's managed runtime.")
                .font(.system(size: 16))
                .foregroundStyle(muted)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private func modeRow(_ mode: StrideExecutionMode) -> some View {
        let isSelected = selectedMode == mode
        return Button {
            withAnimation(.spring(response: 0.3, dampingFraction: 0.85)) { selectedModeRaw = mode.rawValue }
        } label: {
            HStack(alignment: .top, spacing: 14) {
                Image(systemName: mode == .jit ? "bolt.fill" : "shield.lefthalf.filled")
                    .font(.system(size: 16, weight: .semibold))
                    .foregroundStyle(.white)
                    .frame(width: 28, height: 28)
                    .background(isSelected ? accent : Color.white.opacity(0.16), in: RoundedRectangle(cornerRadius: 7, style: .continuous))
                VStack(alignment: .leading, spacing: 4) {
                    Text(mode.title)
                        .font(.system(size: 16, weight: .semibold))
                        .foregroundStyle(.white)
                    Text(mode.detail)
                        .font(.system(size: 13))
                        .foregroundStyle(muted)
                        .fixedSize(horizontal: false, vertical: true)
                }
                Spacer(minLength: 8)
                Image(systemName: "checkmark")
                    .font(.system(size: 15, weight: .bold))
                    .foregroundStyle(accent)
                    .opacity(isSelected ? 1 : 0)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 13)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(isSelected ? .isSelected : [])
    }

    private var continueBar: some View {
        VStack(spacing: 0) {
            Button(action: onComplete) {
                Text("Continue")
                    .font(.system(size: 17, weight: .semibold))
                    .foregroundStyle(.white)
                    .frame(maxWidth: .infinity)
                    .frame(height: 52)
                    .background(accent, in: RoundedRectangle(cornerRadius: 16, style: .continuous))
            }
            .buttonStyle(.plain)
            .padding(.horizontal, 22)
            .padding(.top, 14)
            .padding(.bottom, 12)
        }
        .frame(maxWidth: .infinity)
        .background(.ultraThinMaterial)
        .overlay(alignment: .top) { Rectangle().fill(Color.white.opacity(0.08)).frame(height: 0.5) }
    }
}
