import SwiftUI
import UIKit

@main
struct StrideApp: App {
    @UIApplicationDelegateAdaptor(StrideAppDelegate.self) private var appDelegate
    @Environment(\.scenePhase) private var scenePhase
    @StateObject private var library = APKLibraryStore()

    init() {
        // One-time default migration: use Stride's own launcher and the neutral
        // pure-black surface instead of the previous iPhone-style/espresso defaults.
        let defaults = UserDefaults.standard
        if !defaults.bool(forKey: "stride.defaults.classicBlack.v1") {
            defaults.set("classic", forKey: "stride.homeExperience")
            defaults.set("pureBlack", forKey: "stride.surfaceTheme")
            defaults.set(true, forKey: "stride.defaults.classicBlack.v1")
        }
        // v2: make the iPhone-style Home Screen the default experience (still switchable in Settings).
        if !defaults.bool(forKey: "stride.defaults.iosHome.v2") {
            defaults.set("ios", forKey: "stride.homeExperience")
            defaults.set(true, forKey: "stride.defaults.iosHome.v2")
        }
        // v1: iOS 27-style "Celosia" wallpaper becomes the default Home Screen wallpaper.
        if !defaults.bool(forKey: "stride.defaults.celosiaWallpaper.v1") {
            defaults.set("celosia", forKey: "stride.iosHome.wallpaper")
            defaults.set(true, forKey: "stride.defaults.celosiaWallpaper.v1")
        }
        _ = StrideDiagnostics.shared
    }

    var body: some Scene {
        WindowGroup {
            Group {
                if #available(iOS 16.0, *) {
                    // Home indicator hidden, and the bottom-edge system gesture deferred: the first swipe up
                    // from the bottom is delivered to Stride and makes iOS reveal its real indicator; only a
                    // second swipe performs the system Home gesture (same behaviour as full-screen games).
                    ContentView()
                        .fullScreenCover(isPresented: Binding(
                            get: { StrideDiagnostics.shared.recoveryAvailable },
                            set: { if !$0 { StrideDiagnostics.shared.dismissRecovery() } }
                        )) {
                            CrashRecoveryCenter()
                        }
                        .persistentSystemOverlays(.hidden)
                        .defersSystemGestures(on: .bottom)
                } else {
                    ContentView()
                }
            }
                .environmentObject(library)
                .preferredColorScheme(.dark)
                .onChange(of: scenePhase) { phase in
                    if phase == .background || phase == .inactive {
                        StrideDiagnostics.shared.flush()
                    }
                }
        }
    }
}
