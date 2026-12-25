import SwiftUI

/// Settings "JIT status" row (Phase 1 Part A + Phase 1B Milestone 1). Shows the
/// latest probe result for this process (or the persistent crash sentinel)
/// without ever probing on a redraw; tapping runs the real probe on demand.
/// The tap is also the documented manual retry past the crash sentinel
/// (docs/JIT_ENVIRONMENTS.md 5.6). Attribution never gates: only the executed
/// stub grants Available (docs/JIT_ENVIRONMENTS.md section 7). No
/// SideStore/Husk references anywhere in UI or docs.
struct JitStatusSettingsRow: View {
    @State private var headline = "Not checked this session"
    @State private var detail = "Tap to run the real probe: it asks the OS for executable memory, writes and runs a stub, and reports how it was made possible."
    @State private var available: Bool?
    @State private var checking = false

    var body: some View {
        Button {
            runProbe()
        } label: {
            HStack(spacing: 14) {
                Image(systemName: icon)
                    .font(.system(size: 15, weight: .semibold)).foregroundStyle(.white)
                    .frame(width: 30, height: 30)
                    .background(tint, in: RoundedRectangle(cornerRadius: 7, style: .continuous))
                VStack(alignment: .leading, spacing: 2) {
                    Text(checking ? "Checking\u{2026}" : headline)
                        .font(.system(size: 16)).foregroundStyle(.white)
                    Text(detail)
                        .font(.system(size: 12)).foregroundStyle(.white.opacity(0.6))
                        .fixedSize(horizontal: false, vertical: true)
                }
                Spacer(minLength: 8)
                Image(systemName: "arrow.clockwise")
                    .font(.system(size: 13, weight: .semibold)).foregroundStyle(.white.opacity(0.6))
            }
            .padding(.horizontal, 14).padding(.vertical, 11)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(checking)
        .onAppear { reflectLatestResult() }
    }

    private var icon: String {
        guard let available else { return "bolt.badge.clock" }
        return available ? "bolt.fill" : "bolt.slash"
    }

    private var tint: Color {
        guard let available else { return .gray }
        return available ? .green : .gray
    }

    /// Reflect the launch probe without probing: reads the process-wide result
    /// (or the persistent crash sentinel). A SwiftUI redraw never probes
    /// (Phase 1B Milestone 1: once per process launch, off the main thread).
    private func reflectLatestResult() {
        if JitAvailabilityProbe.sentinelActive() {
            available = false
            headline = "JIT unavailable — execution test failed"
            detail = "The last probe crashed or was killed while testing executable memory. Automatic probing stays off for safety. Tap the row to retry manually."
            return
        }
        guard let last = JitAvailabilityProbe.lastResult else { return }
        apply(last)
    }

    private func apply(_ result: JitAvailabilityProbe.Result) {
        let summary = Self.summarize(result)
        headline = summary.headline
        detail = summary.detail
        available = result.available
    }

    private func runProbe() {
        checking = true
        Task.detached(priority: .userInitiated) {
            // Manual retry: the documented escape hatch past the crash sentinel
            // and the once-per-launch cache. It records the result in the Rust
            // core and logs the canonical [EVENT] JIT_CAPABILITY line (NSLog here).
            let result = JitAvailabilityProbe.run(manualRetry: true, log: { _ in })
            let summary = Self.summarize(result)
            var report = summary.detail
            if result.available {
                // Proof for the tester: the engine status and a measured speed comparison.
                report += "\n" + JitAvailabilityProbe.enableEngine()
                report += "\n" + JitAvailabilityProbe.benchmarkLine()
            }
            let text = report
            await MainActor.run {
                headline = summary.headline
                detail = text
                available = result.available
                checking = false
            }
        }
    }

    /// Per-method help text (docs/JIT_ENVIRONMENTS.md section 7). Pure static
    /// copy only, safe to call from a detached task.
    private nonisolated static func summarize(_ result: JitAvailabilityProbe.Result) -> (headline: String, detail: String) {
        if result.available {
            switch result.method {
            case "debugger_attached":
                return ("JIT active — debugger attach",
                        "JIT is enabled via an attached debugger (StikDebug/StikJIT-style). Keep the debugger attached while playing.")
            case "entitlement_install":
                return ("JIT active — entitlement install",
                        "This install of Stride carries an entitlement that permits executable memory (e.g. a TrollStore-style install).")
            case "jailbreak":
                return ("JIT active — jailbreak",
                        "JIT is enabled because this device is jailbroken.")
            default:
                return ("JIT active",
                        "Executable memory works on this device; the enabling mechanism could not be identified.")
            }
        }
        return ("JIT unavailable — interpreter running",
                "Stock iOS does not allow JIT. To enable it: attach a debugger with a StikDebug-style tool (iOS 17.4+, Stride must be sideloaded with get-task-allow), install via TrollStore (iOS 14–17.0), or use a jailbreak.")
    }
}
