import SwiftUI

/// Compact in-game control strip: two floating glass capsules instead of a full-width debug bar.
/// The left capsule shows status + FPS/ms and expands (tap) to the device telemetry card; the right capsule
/// holds the multitasking and input controls, with a separate close button.
struct StrideExecutionHUD: View {
    struct Metric: Identifiable {
        let id = UUID()
        let title: String
        let value: String
    }

    let statusColor: Color
    let statusText: String
    let fps: String
    let milliseconds: String
    let performanceColor: Color
    let performanceLabel: String
    let isPaused: Bool
    let isFloating: Bool
    let topInset: CGFloat
    let sideInset: CGFloat
    let metrics: [Metric]
    let onSwitcher: () -> Void
    let onFloat: () -> Void
    let onTogglePause: () -> Void
    let onKeyboard: () -> Void
    let onHide: () -> Void
    let onClose: () -> Void

    @State private var expanded = false

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(alignment: .center, spacing: 8) {
                statusCapsule
                Spacer(minLength: 6)
                controlCapsule
                closeButton
            }
            if expanded { telemetryCard.transition(.move(edge: .top).combined(with: .opacity)) }
        }
        .padding(.horizontal, sideInset + 12)
        .padding(.top, topInset + 6)
        .padding(.bottom, 6)
        .animation(.spring(response: 0.32, dampingFraction: 0.86), value: expanded)
    }

    private var statusCapsule: some View {
        Button { expanded.toggle() } label: {
            HStack(spacing: 7) {
                Circle().fill(statusColor).frame(width: 8, height: 8)
                Text(statusText)
                    .font(.system(size: 12, weight: .semibold))
                    .lineLimit(1)
                Text("\(fps) FPS")
                    .font(.system(size: 11, weight: .medium, design: .monospaced))
                    .foregroundStyle(.white.opacity(0.7))
                Image(systemName: expanded ? "chevron.up" : "chevron.down")
                    .font(.system(size: 9, weight: .bold))
                    .foregroundStyle(.white.opacity(0.55))
            }
            .foregroundStyle(.white)
            .padding(.horizontal, 12)
            .frame(height: 34)
            .glassCapsule()
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Performance details")
    }

    private var controlCapsule: some View {
        HStack(spacing: 2) {
            iconButton("rectangle.on.rectangle", "Open App Switcher", onSwitcher)
            iconButton(isFloating ? "arrow.up.left.and.arrow.down.right" : "macwindow", "Toggle floating window", onFloat)
            iconButton(isPaused ? "play.fill" : "pause.fill", isPaused ? "Resume" : "Pause", onTogglePause)
            iconButton("keyboard", "Open keyboard", onKeyboard)
            iconButton("eye.slash", "Hide controls", onHide)
        }
        .padding(.horizontal, 4)
        .frame(height: 34)
        .glassCapsule()
    }

    private var closeButton: some View {
        Button(action: onClose) {
            Image(systemName: "xmark")
                .font(.system(size: 12, weight: .bold))
                .foregroundStyle(.white)
                .frame(width: 34, height: 34)
                .background(Color.red.opacity(0.78), in: Circle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("Close app")
    }

    private func iconButton(_ symbol: String, _ label: String, _ action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: 13, weight: .semibold))
                .foregroundStyle(.white.opacity(0.92))
                .frame(width: 34, height: 34)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(label)
    }

    private var telemetryCard: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text("Performance").font(.system(size: 13, weight: .semibold))
                Spacer()
                HStack(spacing: 5) {
                    Circle().fill(performanceColor).frame(width: 7, height: 7)
                    Text(performanceLabel).font(.system(size: 11, weight: .semibold))
                }.foregroundStyle(performanceColor)
            }
            HStack(spacing: 0) {
                metricCell("FPS", fps)
                metricCell("Frame", milliseconds + " ms")
                ForEach(metrics) { metric in metricCell(metric.title, metric.value) }
            }
        }
        .foregroundStyle(.white)
        .padding(14)
        .frame(maxWidth: 420, alignment: .leading)
        .background(.ultraThinMaterial, in: RoundedRectangle(cornerRadius: 20, style: .continuous))
        .background(Color.black.opacity(0.35), in: RoundedRectangle(cornerRadius: 20, style: .continuous))
        .overlay(RoundedRectangle(cornerRadius: 20, style: .continuous).stroke(Color.white.opacity(0.14), lineWidth: 0.8))
    }

    private func metricCell(_ title: String, _ value: String) -> some View {
        VStack(spacing: 3) {
            Text(value).font(.system(size: 13, weight: .semibold, design: .monospaced)).lineLimit(1).minimumScaleFactor(0.7)
            Text(title).font(.system(size: 9, weight: .medium)).foregroundStyle(.white.opacity(0.55))
        }
        .frame(maxWidth: .infinity)
    }
}

private extension View {
    func glassCapsule() -> some View {
        self
            .background(.ultraThinMaterial, in: Capsule())
            .background(Color.black.opacity(0.35), in: Capsule())
            .overlay(Capsule().stroke(Color.white.opacity(0.14), lineWidth: 0.8))
    }
}
