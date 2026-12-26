import AppKit
import SwiftUI

@main
struct MediaCoreApp: App {
    @StateObject private var app = AppModel()

    init() {
        // Media Core is dark everywhere, whatever the Mac uses.
        NSApplication.shared.appearance = NSAppearance(named: .darkAqua)
        // Run straight from `swift run`, the binary needs telling it is a regular app.
        NSApplication.shared.setActivationPolicy(.regular)
        let saved = UserDefaults.standard.string(forKey: "accent")
        (saved.flatMap(BrandAccent.init(rawValue:)) ?? .mulberry).applyDockIcon()
    }

    var body: some Scene {
        WindowGroup("Media Core", id: "main") {
            RootView()
                .environmentObject(app)
                .frame(minWidth: 900, minHeight: 580)
        }
        .defaultSize(width: 1280, height: 820)
        .commands {
            CommandGroup(replacing: .newItem) {}
            SidebarCommands()
            LibraryCommands(app: app)
            PlaybackCommands(players: app.players)
        }

        Settings {
            SettingsView()
                .environmentObject(app)
        }
    }
}

struct RootView: View {
    @EnvironmentObject private var app: AppModel
    @AppStorage("accent") private var accent = BrandAccent.neutral

    var body: some View {
        content
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .containerBackground(Theme.background, for: .window)
            .tint(accent.ink)
            .task { await app.start() }
    }

    @ViewBuilder
    private var content: some View {
        switch app.connection {
        case .ready:
            if !app.profilesLoaded {
                Waiting()
                    .task { await app.refreshProfiles() }
            } else if !app.profilePicked && app.profiles.count > 1 {
                ProfilePickerView()
                    .task { await app.refreshProfiles() }
            } else {
                MainView()
            }
        case .starting:
            Waiting(message: "Looking for your server…")
        case .needsServer(let message):
            ConnectView(message: message)
        case .pairing(let code, let url):
            PairingView(code: code, url: url)
        }
    }
}

private struct Waiting: View {
    var message: String?

    var body: some View {
        VStack(spacing: 18) {
            DiscMark(size: 72)
            ProgressView().controlSize(.small)
            if let message { Text(message).foregroundStyle(Theme.secondary) }
        }
    }
}
