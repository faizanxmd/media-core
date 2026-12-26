import SwiftUI

/// The Playback menu, for the player window in front.
struct PlaybackCommands: Commands {
    let players: PlayerCoordinator

    var body: some Commands {
        CommandMenu("Playback") {
            PlaybackMenu(players: players)
        }
    }
}

private struct PlaybackMenu: View {
    let players: PlayerCoordinator

    var body: some View {
        let model = players.model
        Group {
            item(model?.playing == true ? "Pause" : "Play", .playPause, .space)
            item("Skip Back 10 Seconds", .back, .leftArrow)
            item("Skip Forward 10 Seconds", .forward, .rightArrow)
            Divider()
            item("Increase Volume", .louder, .upArrow)
            item("Decrease Volume", .quieter, .downArrow)
            item(model?.muted == true ? "Unmute" : "Mute", .mute, "m")
            Divider()
            item(model?.isFullScreen == true ? "Exit Full Screen" : "Full Screen", .fullScreen, "f")
            Toggle("Float on Top", isOn: Binding(get: { model?.isFloatingOnTop == true },
                                                 set: { _ in model?.perform(.floatOnTop) }))
                .keyboardShortcut("p", modifiers: [.command, .option])
                .disabled(model?.isFullScreen == true)
            item("Subtitles", .subtitles, "s")
            item("Audio", .audio, "a")
        }
        .disabled(!players.isKey)
    }

    /// The key belongs to the menu only while the player is in front: a plain letter must still
    /// reach the library's search field.
    private func item(_ title: String, _ command: PlayerCommand, _ key: KeyEquivalent) -> some View {
        Button(title) { players.model?.perform(command) }
            .keyboardShortcut(players.isKey ? KeyboardShortcut(key, modifiers: []) : nil)
    }
}
