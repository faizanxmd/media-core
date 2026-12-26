import SwiftUI

struct SettingsView: View {
    @EnvironmentObject private var app: AppModel
    @Environment(\.openURL) private var openURL
    @AppStorage("accent") private var accent = BrandAccent.neutral
    @AppStorage("subtitlesOn") private var subtitlesOn = false

    var body: some View {
        Form {
            Section("Server") {
                LabeledContent("Name", value: app.serverName.isEmpty ? "—" : app.serverName)
                LabeledContent("Address", value: app.api?.base.absoluteString ?? "—")
                LabeledContent("This Mac", value: app.isAdmin ? "Admin" : "Player")
                LabeledContent("Streaming", value: "core:// on port \(app.corePort)")
                if app.isAdmin, let manager = app.api?.base {
                    Button("Open Web Manager…") { openURL(manager) }
                }
                Button("Forget This Server…", role: .destructive) { app.forget() }
            }
            Section("Appearance") {
                Picker("Accent colour", selection: $accent) {
                    ForEach(BrandAccent.allCases, id: \.self) { choice in
                        Text(choice.label).tag(choice)
                    }
                }
                .onChange(of: accent) { _, choice in choice.applyDockIcon() }
                Wordmark(size: 20)
            }
            Section("Playback") {
                Toggle("Show subtitles", isOn: $subtitlesOn)
                LabeledContent("Core Player", value: RustPlayer.version)
            }
        }
        .formStyle(.grouped)
        .frame(width: 460)
    }
}
