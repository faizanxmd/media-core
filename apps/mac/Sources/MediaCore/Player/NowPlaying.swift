import Foundation
import MediaPlayer

/// The Mac's Now Playing (Control Center, the menu bar) and its media keys.
@MainActor
final class NowPlaying {
    private var targets: [(MPRemoteCommand, Any)] = []
    private var lastPush = Date.distantPast

    func attach(_ m: PlayerModel) {
        let c = MPRemoteCommandCenter.shared()
        func on(_ cmd: MPRemoteCommand, _ f: @escaping (MPRemoteCommandEvent) -> MPRemoteCommandHandlerStatus) {
            cmd.isEnabled = true
            targets.append((cmd, cmd.addTarget(handler: f)))
        }
        on(c.playCommand) { [weak m] _ in Task { @MainActor in m?.play() }; return .success }
        on(c.pauseCommand) { [weak m] _ in Task { @MainActor in m?.pause() }; return .success }
        on(c.togglePlayPauseCommand) { [weak m] _ in Task { @MainActor in m?.togglePlay() }; return .success }
        c.skipForwardCommand.preferredIntervals = [10]
        c.skipBackwardCommand.preferredIntervals = [10]
        on(c.skipForwardCommand) { [weak m] _ in Task { @MainActor in m?.skip(seconds: 10) }; return .success }
        on(c.skipBackwardCommand) { [weak m] _ in Task { @MainActor in m?.skip(seconds: -10) }; return .success }
        on(c.changePlaybackPositionCommand) { [weak m] e in
            guard let e = e as? MPChangePlaybackPositionCommandEvent else { return .commandFailed }
            let ms = Int64(e.positionTime * 1000)
            Task { @MainActor in m?.seek(toMs: ms) }
            return .success
        }
        on(c.nextTrackCommand) { [weak m] _ in Task { @MainActor in m?.playNext() }; return .success }
        update(m)
    }

    func detach() {
        for (cmd, t) in targets { cmd.removeTarget(t) }
        targets = []
        MPNowPlayingInfoCenter.default().nowPlayingInfo = nil
        MPNowPlayingInfoCenter.default().playbackState = .stopped
    }

    func update(_ m: PlayerModel) {
        var info: [String: Any] = [
            MPMediaItemPropertyTitle: m.subtitle ?? m.title,
            MPNowPlayingInfoPropertyMediaType: MPNowPlayingInfoMediaType.video.rawValue,
            MPMediaItemPropertyPlaybackDuration: Double(m.durationMs) / 1000,
            MPNowPlayingInfoPropertyElapsedPlaybackTime: Double(m.positionMs) / 1000,
            MPNowPlayingInfoPropertyPlaybackRate: m.playing ? 1.0 : 0.0,
        ]
        if m.subtitle != nil { info[MPMediaItemPropertyArtist] = m.title }
        MPNowPlayingInfoCenter.default().nowPlayingInfo = info
        MPNowPlayingInfoCenter.default().playbackState = m.playing ? .playing : .paused
        lastPush = Date()
    }

    /// Keeps the elapsed time current, every few seconds.
    func position(_ m: PlayerModel) {
        if Date().timeIntervalSince(lastPush) > 5 { update(m) }
    }
}
