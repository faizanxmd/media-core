import AppKit
import SwiftUI

@main
struct MediaCoreApp: App {
    @StateObject private var app = AppModel()

    init() {
        // Run straight from `swift run`, the binary needs telling it is a regular app.
        NSApplication.shared.setActivationPolicy(.regular)
    }

    var body: some Scene {
        WindowGroup("Media Core", id: "main") {
            RootView()
                .environmentObject(app)
                .preferredColorScheme(.dark)
                .frame(minWidth: 900, minHeight: 580)
        }
        .defaultSize(width: 1280, height: 820)
        .windowStyle(.hiddenTitleBar)
        .commands {
            CommandGroup(after: .toolbar) {
                Button("Refresh") { app.reload() }
                    .keyboardShortcut("r", modifiers: .command)
                    .disabled(app.connection != .ready)
            }
            CommandGroup(replacing: .newItem) {}
        }

        WindowGroup("Player", id: "player", for: PlayRequest.self) { $request in
            if let request {
                PlayerWindow(request: request)
                    .environmentObject(app)
                    .preferredColorScheme(.dark)
            }
        }
        .windowStyle(.hiddenTitleBar)
        .defaultSize(width: 1280, height: 720)
        .windowResizability(.contentMinSize)

        Settings {
            SettingsView()
                .environmentObject(app)
                .preferredColorScheme(.dark)
        }
    }
}

struct RootView: View {
    @EnvironmentObject private var app: AppModel

    var body: some View {
        ZStack {
            Theme.background.ignoresSafeArea()
            switch app.connection {
            case .ready:
                if !app.profilesLoaded {
                    VStack(spacing: 18) {
                        DiscMark(size: 72)
                        ProgressView().controlSize(.small)
                    }
                    .task { await app.refreshProfiles() }
                } else if !app.profilePicked && app.profiles.count > 1 {
                    ProfilePickerView()
                        .task { await app.refreshProfiles() }
                } else {
                    MainView()
                }
            case .starting:
                VStack(spacing: 18) {
                    DiscMark(size: 72)
                    ProgressView().controlSize(.small)
                    Text("Looking for your server…").foregroundStyle(Theme.secondary)
                }
            case .needsServer(let message):
                ConnectView(message: message)
            case .pairing(let code, let url):
                PairingView(code: code, url: url)
            }
        }
        .background(WindowAccessor { w in
            w.titlebarAppearsTransparent = true
            w.titleVisibility = .hidden
            w.styleMask.insert(.fullSizeContentView)
            w.standardWindowButton(.closeButton)?.isHidden = false
            w.standardWindowButton(.miniaturizeButton)?.isHidden = false
            w.standardWindowButton(.zoomButton)?.isHidden = false
        })
        .task { await app.start() }
    }
}

struct SettingsView: View {
    @EnvironmentObject private var app: AppModel
    @AppStorage("subtitlesOn") private var subtitlesOn = false

    var body: some View {
        Form {
            Section("Server") {
                LabeledContent("Name", value: app.serverName.isEmpty ? "—" : app.serverName)
                LabeledContent("Address", value: app.api?.base.absoluteString ?? "—")
                LabeledContent("This Mac", value: app.isAdmin ? "Admin" : "Player")
                LabeledContent("Streaming", value: app.corePort > 0 ? "core:// on port \(app.corePort)" : "HTTP")
                Button("Forget This Server…", role: .destructive) { app.forget() }
            }
            Section("Playback") {
                Toggle("Show subtitles", isOn: $subtitlesOn)
                LabeledContent("Core Player", value: CoreEngine.version)
            }
        }
        .formStyle(.grouped)
        .frame(width: 460)
        .padding(.vertical, 8)
    }
}
