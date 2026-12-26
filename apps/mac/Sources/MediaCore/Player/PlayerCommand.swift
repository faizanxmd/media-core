import AppKit

/// What the player's keys and the Playback menu can ask for.
enum PlayerCommand: Equatable {
    case playPause, back, forward, louder, quieter, mute, fullScreen, floatOnTop
    case subtitles, audio, copies, stats, escape

    /// The command for a key pressed on its own (or with Shift).
    init?(keyCode: UInt16, characters: String?, modifiers: NSEvent.ModifierFlags) {
        guard modifiers.isDisjoint(with: [.command, .control, .option]) else { return nil }
        switch keyCode {
        case 49: self = .playPause
        case 123: self = .back
        case 124: self = .forward
        case 126: self = .louder
        case 125: self = .quieter
        case 53: self = .escape
        default:
            switch characters?.lowercased() {
            case "m": self = .mute
            case "f": self = .fullScreen
            case "s": self = .subtitles
            case "a": self = .audio
            case "i": self = .stats
            default: return nil
            }
        }
    }

    /// Whether holding the key down keeps doing it.
    var repeats: Bool { [.back, .forward, .louder, .quieter].contains(self) }
}
