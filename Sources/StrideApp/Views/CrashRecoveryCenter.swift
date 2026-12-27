import SwiftUI
import UIKit

/// First-launch recovery surface shown when the previous guest session did not
/// write its clean end marker. It reports evidence, never guesses a termination cause.
struct CrashRecoveryCenter: View {
    @ObservedObject private var diagnostics = StrideDiagnostics.shared
    @State private var copied = false

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 18) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .font(.system(size: 42))
                        .foregroundStyle(.orange)
                    Text("Previous session ended unexpectedly")
                        .font(.title2.bold())
                    Text("Stride detected that the previous session did not record a clean exit.")
                        .foregroundStyle(.secondary)
                    Group {
                        detail("App", diagnostics.recoveredAPKName)
                        detail("Last session started", diagnostics.recoveryStartedAt)
                        detail("Termination reason", diagnostics.recoveryReason)
                    }
                    .padding()
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(.white.opacity(0.06), in: RoundedRectangle(cornerRadius: 14))
                    Text("The missing end marker does not prove a crash or memory termination. The saved logs below contain the available evidence.")
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                    Button {
                        UIPasteboard.general.string = diagnostics.recoveryLogText()
                        copied = true
                    } label: {
                        Label(copied ? "Logs copied" : "Copy complete recovery logs",
                              systemImage: copied ? "checkmark" : "doc.on.doc")
                            .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                    Button("Open Stride") { diagnostics.dismissRecovery() }
                        .frame(maxWidth: .infinity)
                        .buttonStyle(.bordered)
                }
                .padding(24)
            }
            .background(Color.black.ignoresSafeArea())
            .toolbar(.hidden, for: .navigationBar)
        }
        .preferredColorScheme(.dark)
    }

    private func detail(_ title: String, _ value: String) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(title).font(.caption).foregroundStyle(.secondary)
            Text(value).font(.subheadline)
                .textSelection(.enabled)
        }
        .padding(.vertical, 5)
    }
}
