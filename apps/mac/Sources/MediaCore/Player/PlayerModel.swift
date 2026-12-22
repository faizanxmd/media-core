import AppKit
import CCorePlayer
import Combine
import Foundation
import MediaPlayer

/// One player window: the film, its state for the HUD, and what it reports to the server.
@MainActor
final class PlayerModel: ObservableObject, RustPlayerDelegate {
    @Published var item: Item?
    @Published var next: Item?
    @Published var phase = "opening"
    @Published var playing = false
    @Published var positionMs: Int64 = 0
    @Published var durationMs: Int64 = 0
    @Published var bufferedMs: Int64 = 0
    @Published var scrubMs: Int64?
    @Published var audioTracks: [TrackInfo] = []
    @Published var textTracks: [TrackInfo] = []
    @Published var audioID: Int32?
    @Published var textID: Int32?
    @Published var cues: [CuePiece] = []
    /// The picture's display shape: coded size with its pixel aspect applied (16:9 until the
    /// Rust player says).
    @Published var videoSize = CGSize(width: 16, height: 9)
    /// True once the Rust player has said the picture's size, so the layer can be shaped to it.
    @Published var videoSizeKnown = false
    /// The pixel aspect the Rust player reported (1: square pixels).
    @Published var pixelAspect: Double = 1
    /// Non-square pixels the stream may not flag itself: the layer is stretched to `videoSize`.
    var anamorphic: Bool { videoSizeKnown && abs(pixelAspect - 1) > 0.01 }
    @Published var error: String?
    @Published var networkTrouble = false
    /// The server is there but waits for the film itself.
    @Published var filmLate = false
    /// TorBox doesn't answer the server, but up to here (ms) the server has the film.
    @Published var savedUntilMs: Int64?
    @Published var volume: Float = 1
    @Published var muted = false
    @Published var hudVisible = true
    @Published var showAudio = false
    @Published var showSubtitles = false
    @Published var showStats = false
    @Published var stats = ""
    @Published var upNextCountdown: Int?
    @Published var nextError: String?
    private var nextTask: Task<Void, Never>?
    @Published var thumbsReady = false

    let app: AppModel
    let profileID: String
    private let progressAPI: APIClient?
    private let progressSession = UUID().uuidString
    private var progressSequence: Int64 = 0
    private var lastFinal: PendingProgress?
    /// Where final reports wait for the server (replaced in tests).
    var outbox = ProgressOutbox.shared
    var hoveringTimeline = false
    private(set) var request: PlayRequest
    private(set) var rustPlayer: RustPlayer!
    weak var window: NSWindow?
    private var thumbStrip: ThumbStrip?
    private var thumbTask: Task<Void, Never>?

    private var ticker: Timer?
    private var lastReport = Date.distantPast
    private var lastActivity = Date()
    private var upNextTimer: Timer?
    private var activity: NSObjectProtocol?
    private var closed = false
    private let nowPlaying = NowPlaying()

    init(app: AppModel, request: PlayRequest) {
        self.app = app
        self.profileID = app.profileID
        self.progressAPI = app.api
        self.request = request
        rustPlayer = RustPlayer(delegate: self)
        volume = Float(UserDefaults.standard.object(forKey: "volume") as? Double ?? 1)
    }

    var title: String {
        guard let item else { return "Media Core" }
        if item.isEpisode { return "\(item.show ?? item.title) · \(item.episodeCode)" }
        return item.displayTitle
    }

    var subtitle: String? {
        guard let item, item.isEpisode else { return nil }
        return item.title
    }

    var shownMs: Int64 { scrubMs ?? positionMs }

    var outageNote: String? {
        guard let until = savedUntilMs else { return nil }
        let left = (until - positionMs) / 1000
        if left <= 0 { return "TorBox isn't answering" }
        return "TorBox isn't answering · \(left >= 60 ? "\(left / 60) min" : "\(left) s") saved"
    }

    var skipIntro: Span? {
        guard let s = item?.intro, scrubMs == nil else { return nil }
        let p = Double(positionMs) / 1000
        return p >= s.start && p < s.end - 1 ? s : nil
    }

    /// The next episode shows once the credits start (or in the last 30 s).
    var upNextVisible: Bool {
        guard next != nil, durationMs > 0, scrubMs == nil else { return false }
        if let c = item?.credits, Double(positionMs) / 1000 >= c.start { return true }
        return durationMs - positionMs < 30_000 || phase == "ended"
    }

    func thumb(atMs ms: Int64) -> NSImage? {
        thumbStrip?.image(atMs: ms)
    }

    /// Gets the scrub pictures, and asks again now and then until the server has made them all.
    private func loadThumbs(_ id: String) {
        thumbTask?.cancel()
        thumbStrip = nil
        thumbsReady = false
        guard let api = app.api else { return }
        thumbTask = Task { @MainActor [weak self] in
            var have = 0
            while !Task.isCancelled {
                let new = try? await api.thumbs(id, have: have)
                guard let self, !self.closed, !Task.isCancelled, self.item?.id == id else { return }
                if let new, let strip = ThumbStrip(data: new.strip) {
                    self.thumbStrip = strip
                    self.thumbsReady = true
                    if new.whole { return }
                    have = strip.count
                }
                try? await Task.sleep(for: .seconds(have > 0 ? 15 : 30))
            }
        }
    }

    // ---- opening ----

    func start() async {
        guard let api = app.api else { error = "Not connected to a server."; return }
        // An item the library screens just loaded opens at once (matching what they
        // with a head start); the server is asked again alongside, for what plays next.
        let stashed = ItemStash.shared.get(request.itemID)
        if let stashed {
            item = stashed
            open()
            loadThumbs(stashed.id)
            began()
        }
        do {
            let page = try await api.item(request.itemID, profile: profileID)
            if closed { return }
            next = page.next
            if stashed == nil {
                item = page.item
                open()
                loadThumbs(page.item.id)
                began()
            } else if item?.id == page.item.id {
                item = page.item
            }
        } catch {
            app.handle(error)
            if stashed == nil { self.error = error.localizedDescription }
        }
    }

    private func began() {
        ticker = Timer.scheduledTimer(withTimeInterval: 0.1, repeats: true) { [weak self] _ in
            MainActor.assumeIsolated { self?.tick() }
        }
        activity = ProcessInfo.processInfo.beginActivity(options: [.idleDisplaySleepDisabled, .userInitiated],
                                                         reason: "Playing a film")
        nowPlaying.attach(self)
    }

    /// Where Play starts: as asked, else where it was left (from the start once watched).
    private var startMs: Int64 {
        if let s = request.startMs { return s }
        guard let item else { return 0 }
        return Self.resumeMs(item)
    }

    static func options(app: AppModel, item: Item, startMs: Int64) -> OpenOptions? {
        guard let url = app.playbackURL(item.id) else { return nil }
        let langs = Locale.preferredLanguages.compactMap { Locale(identifier: $0).language.languageCode?.identifier }
        let audio = UserDefaults.standard.stringArray(forKey: "audioLanguages") ?? Array(langs.prefix(2))
        let subsOn = UserDefaults.standard.object(forKey: "subtitlesOn") as? Bool
        return OpenOptions(url: url, authorization: app.api?.authorization, startMs: startMs,
                           audioLanguages: audio.isEmpty ? ["en"] : audio,
                           subtitleLanguages: subsOn == true ? (audio.isEmpty ? ["en"] : audio) : [],
                           subtitlesOn: subsOn, sidecars: app.sidecars(item))
    }

    static func headStartKey(_ id: String, _ startMs: Int64) -> String { "\(id)@\(startMs / 1000)" }

    /// Where Play (no start asked) begins for `item`: where it was left, less 3 s.
    static func resumeMs(_ item: Item) -> Int64 { item.inProgress ? max(0, item.positionMs - 3000) : 0 }

    /// Gets `item` (a full one, from its item page) ready to play: the Rust player opens and buffers
    /// it, and the player window takes it over without asking the server first.
    /// `owner` is the screen asking: it lets go with `HeadStarts.release(owner:)` on leaving.
    static func giveHeadStart(app: AppModel, item: Item, owner: UUID? = nil) {
        let ms = resumeMs(item)
        guard let opts = options(app: app, item: item, startMs: ms) else { return }
        ItemStash.shared.put(item)
        HeadStarts.shared.start(key: headStartKey(item.id, ms), options: opts, owner: owner)
    }

    private func open(prepared: OpenOptions? = nil) {
        guard let item, let opts = prepared ?? Self.options(app: app, item: item, startMs: startMs) else {
            error = "This server can't stream that."
            return
        }
        phase = "opening"
        positionMs = startMs
        durationMs = item.durationMs
        cues = []
        error = nil
        // The film this replaces (the next episode) has had its last say.
        sendDiag(closing: true)
        if let warm = HeadStarts.shared.take(key: Self.headStartKey(item.id, startMs)) {
            rustPlayer.openPrepared(warm, opts)
        } else {
            rustPlayer.open(opts)
        }
        rustPlayer.setVolume(muted ? 0 : volume)
        rustPlayer.play()
        playing = true
        nowPlaying.update(self)
    }

    var completesOnNext: Bool {
        if phase == "ended" { return true }
        guard let credits = item?.credits else { return false }
        return Double(positionMs) / 1000 >= credits.start
    }

    func playNext() {
        guard !closed, nextTask == nil, let target = next else { return }
        cancelUpNext()
        guard let api = progressAPI, app.api === api else {
            nextError = "Reconnect to the original server to play the next episode."
            return
        }
        nextError = nil
        nextTask = Task {
            defer { if !Task.isCancelled { nextTask = nil } }
            await switchEpisode(to: target.id) {
                try await api.item(target.id, profile: profileID)
            }
        }
    }

    /// Keep the current Rust player, controls and progress owner until the new page is usable.
    func switchEpisode(to id: String, load: () async throws -> ItemPage) async {
        let complete = completesOnNext
        do {
            let page = try await load()
            guard !closed, !Task.isCancelled, next?.id == id else { return }
            guard app.api === progressAPI, page.item.id == id,
                  let options = Self.options(app: app, item: page.item, startMs: 0) else {
                nextError = "The next episode is unavailable."
                return
            }
            // Natural end already reported completion while the request was in flight.
            if phase != "ended" { report(ended: complete, final: true) }
            cancelUpNext()
            request = PlayRequest(itemID: id, startMs: 0)
            item = page.item
            next = page.next
            open(prepared: options)
            loadThumbs(id)
        } catch {
            guard !closed, !Task.isCancelled else { return }
            if app.api === progressAPI { app.handle(error) }
            nextError = "Couldn’t load the next episode."
        }
    }

    private func cancelAdvance() {
        cancelUpNext()
        nextTask?.cancel()
        nextTask = nil
        nextError = nil
    }

    func close() {
        guard !closed else { return }
        closed = true
        cancelAdvance()
        report(ended: phase == "ended", final: true)
        thumbTask?.cancel()
        thumbStrip = nil
        thumbsReady = false
        ticker?.invalidate()
        NSCursor.setHiddenUntilMouseMoves(false)
        sendDiag(closing: true)
        rustPlayer.stop()
        nowPlaying.detach()
        if let a = activity { ProcessInfo.processInfo.endActivity(a) }
        app.reloadToken += 1
    }

    // ---- the Rust player ----

    func engineEvent(_ kind: Int32, _ j: [String: Any]) {
        switch Int(kind) {
        case Int(CORE_EVENT_OPENED):
            if let d = (j["duration"] as? NSNumber)?.int64Value, d > 0 {
                durationMs = d / 1000
            }
            let tracks = (j["tracks"] as? [[String: Any]] ?? []).compactMap(TrackInfo.init)
            audioTracks = tracks.filter { $0.kind == "audio" }
            textTracks = tracks.filter { $0.kind == "text" }
            audioID = (j["audio"] as? Int).map(Int32.init)
            textID = (j["text"] as? Int).map(Int32.init)
        case Int(CORE_EVENT_PHASE):
            let p = j["phase"] as? String ?? phase
            phase = p
            if p == "ended" { ended() }
            if p == "failed" { sendDiag() }
            nowPlaying.update(self)
        case Int(CORE_EVENT_VIDEO_SIZE):
            let w = j["width"] as? Double ?? 16, h = j["height"] as? Double ?? 9
            // `aspect` is the pixel aspect ratio (1 for square pixels, 4/3 for anamorphic
            // 1440×1080 HDV, ...): it widens the coded width, it isn't a picture ratio.
            let aspect = j["aspect"] as? Double ?? 0
            let size = Self.displaySize(width: w, height: h, pixelAspect: aspect)
            videoSize = size
            videoSizeKnown = size.width > 0 && size.height > 0
            pixelAspect = aspect.isFinite && aspect > 0 ? aspect : 1
        case Int(CORE_EVENT_NETWORK):
            networkTrouble = j["trouble"] as? Bool ?? false
            filmLate = j["film_late"] as? Bool ?? false
            savedUntilMs = (j["saved_until_ms"] as? NSNumber)?.int64Value
        case Int(CORE_EVENT_ERROR):
            error = j["message"] as? String ?? "Playback failed."
        case Int(CORE_EVENT_TRACKS):
            audioID = (j["audio"] as? Int).map(Int32.init)
            textID = (j["text"] as? Int).map(Int32.init)
        default:
            break
        }
    }

    func engineCues(_ c: [CuePiece]) { cues = c }

    /// A coded picture size shown with pixel aspect `par` (0, NaN or negative: square pixels).
    nonisolated static func displaySize(width w: Double, height h: Double, pixelAspect par: Double) -> CGSize {
        let par = par.isFinite && par > 0 ? par : 1
        return CGSize(width: w * par, height: h)
    }

    private func tick() {
        if let s = rustPlayer.snapshot() {
            if scrubMs == nil { positionMs = s.position_us / 1000 }
            if s.duration_us > 0 { durationMs = s.duration_us / 1000 }
            bufferedMs = s.buffered_us / 1000
            playing = s.playing
        }
        if playing, Date().timeIntervalSince(lastReport) > 10 { report(ended: false) }
        if Date().timeIntervalSince(lastDiag) > 30 { sendDiag() }
        if playing, hudVisible, scrubMs == nil, !hoveringTimeline, !showAudio, !showSubtitles,
           Date().timeIntervalSince(lastActivity) > 3 {
            hudVisible = false
            if window?.isKeyWindow == true {
                NSCursor.setHiddenUntilMouseMoves(true)
            }
        }
        if showStats, Int(Date().timeIntervalSince1970 * 10) % 5 == 0 { stats = rustPlayer.stats() ?? "" }
        nowPlaying.position(self)
    }

    private var lastDiag = Date()

    /// This playback attempt's diagnostics for the server's admin view (`/api/v1/diag`): best
    /// effort, fire and forget, never retried.
    private func sendDiag(closing: Bool = false) {
        lastDiag = Date()
        guard let api = app.api, let rep = rustPlayer.diagnostics(closing: closing),
              let data = rep.data(using: .utf8),
              let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any],
              let attempt = obj["attempt"] as? String else { return }
        let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? ""
        api.postDetached("/api/v1/diag", ["attempt": attempt, "platform": "mac", "app_version": version, "report": obj])
    }

    /// Tells the server where the film is (`/api/v1/progress`). A `final` report (close, end,
    /// episode switch) goes through `ProgressOutbox`, kept on disk until the original server
    /// takes it for the original profile; only periodic reports are fire-and-forget.
    func report(ended: Bool, final: Bool = false) {
        guard let item, let api = progressAPI, durationMs > 0, positionMs > 0 || ended else { return }
        let pos = ended ? durationMs : positionMs
        // Closing a paused window must not supersede a later TV session.
        if final, lastFinal?.matchesStop(id: item.id, position: pos, ended: ended) == true { return }
        lastReport = Date()
        progressSequence += 1
        let report = PendingProgress(server: api.base.absoluteString, profile: profileID, id: item.id, pos: pos,
                                     dur: durationMs, ended: ended, session: progressSession, seq: progressSequence,
                                     at: lastReport.timeIntervalSince1970)
        guard final else {
            lastFinal = nil
            api.postDetached("/api/v1/progress", report.body, profile: profileID)
            return
        }
        lastFinal = report
        outbox.add(report)
        outbox.flush(using: api)
    }

    private func ended() {
        report(ended: true, final: true)
        playing = false
        if next != nil {
            guard nextTask == nil else { return }
            cancelUpNext()
            upNextCountdown = 10
            upNextTimer = Timer.scheduledTimer(withTimeInterval: 1, repeats: true) { [weak self] _ in
                MainActor.assumeIsolated {
                    guard let self, let n = self.upNextCountdown else { return }
                    if n <= 1 { self.playNext() } else { self.upNextCountdown = n - 1 }
                }
            }
        } else {
            window?.close()
        }
    }

    func cancelUpNext() {
        upNextTimer?.invalidate()
        upNextTimer = nil
        upNextCountdown = nil
    }

    // ---- controls ----

    func poke() {
        lastActivity = Date()
        if !hudVisible { hudVisible = true }
    }

    func togglePlay() {
        cancelAdvance()
        poke()
        if playing {
            rustPlayer.pause()
            playing = false
            report(ended: false, final: true)
        } else {
            lastFinal = nil
            rustPlayer.play()
            playing = true
        }
        nowPlaying.update(self)
    }

    func play() { if !playing { togglePlay() } }
    func pause() { if playing { togglePlay() } }

    func skip(seconds: Int64) {
        cancelAdvance()
        poke()
        rustPlayer.skip(ms: seconds * 1000)
        positionMs = max(0, min(durationMs, positionMs + seconds * 1000))
    }

    func seek(toMs ms: Int64) {
        cancelAdvance()
        poke()
        rustPlayer.seek(ms: ms)
        positionMs = ms
    }

    func scrub(toMs ms: Int64) {
        cancelAdvance()
        poke()
        let t = max(0, min(durationMs, ms))
        scrubMs = t
        rustPlayer.scrub(ms: t)
    }

    func endScrub() {
        guard var t = scrubMs else { return }
        // Land on the very picture the preview shows, when the strip knows its time (MCT2).
        if thumbsReady, let at = thumbStrip?.landing(atMs: t) { t = max(0, min(durationMs, at)) }
        rustPlayer.commitScrub(ms: t)
        positionMs = t
        scrubMs = nil
    }

    func setVolume(_ v: Float) {
        volume = max(0, min(1, v))
        muted = false
        rustPlayer.setVolume(volume)
        UserDefaults.standard.set(Double(volume), forKey: "volume")
        poke()
    }

    func toggleMute() {
        muted.toggle()
        rustPlayer.setVolume(muted ? 0 : volume)
        poke()
    }

    func selectAudio(_ t: TrackInfo) {
        rustPlayer.selectAudio(t.id)
        audioID = t.id
        if !t.lang.isEmpty { UserDefaults.standard.set([t.lang], forKey: "audioLanguages") }
    }

    func selectSubtitle(_ t: TrackInfo?) {
        rustPlayer.selectSubtitle(t?.id)
        textID = t?.id
        UserDefaults.standard.set(t != nil, forKey: "subtitlesOn")
        if t == nil { cues = [] }
    }

    func toggleFullScreen() { window?.toggleFullScreen(nil) }

    var isFullScreen: Bool { window?.styleMask.contains(.fullScreen) == true }

    /// The player's keys; true when handled.
    func key(_ e: NSEvent) -> Bool {
        if e.modifierFlags.intersection([.command, .control, .option]) != [] { return false }
        switch e.keyCode {
        case 49: togglePlay()                                   // space
        case 123: skip(seconds: -10)                            // ←
        case 124: skip(seconds: 10)                             // →
        case 126: setVolume(volume + 0.1)                       // ↑
        case 125: setVolume(volume - 0.1)                       // ↓
        case 53:                                                // esc
            if showAudio || showSubtitles { showAudio = false; showSubtitles = false }
            else if isFullScreen { toggleFullScreen() } else { window?.close() }
        default:
            switch e.charactersIgnoringModifiers?.lowercased() {
            case "m": toggleMute()
            case "f": toggleFullScreen()
            case "s": poke(); showSubtitles.toggle(); showAudio = false
            case "a": poke(); showAudio.toggle(); showSubtitles = false
            case "i": showStats.toggle(); stats = rustPlayer.stats() ?? ""
            default: return false
            }
        }
        return true
    }
}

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

/// Parses an `MCT1` or `MCT2` binary thumbnail strip from `/api/v1/thumbs/{id}?v=2` and decodes frames
/// on demand. `MCT2` adds each picture's exact time (µs, a real keyframe) after the offsets.
private final class ThumbStrip {
    private let data: Data
    private let everySecs: Int
    private let offsets: [Int]
    private let pts: [Int64]?
    private let cache = NSCache<NSNumber, NSImage>()
    /// A picture never shows for a place further from it than this (µs).
    private static let farthest: Int64 = 61_000_000

    init?(data: Data) {
        guard data.count >= 12,
              data[0] == 0x4D, data[1] == 0x43, data[2] == 0x54,
              data[3] == 0x31 || data[3] == 0x32 else { return nil } // "MCT1" or "MCT2"
        let v2 = data[3] == 0x32
        let every = Self.readI32(data, 4)
        let n = Self.readI32(data, 8)
        guard every > 0, n > 0 else { return nil }
        let offsetsEnd = 12 + (n + 1) * 8
        let tableEnd = offsetsEnd + (v2 ? n * 8 : 0)
        guard data.count >= tableEnd else { return nil }
        var offs: [Int] = []
        offs.reserveCapacity(n + 1)
        for i in 0...n {
            let o = Self.readI64(data, 12 + i * 8)
            guard o >= tableEnd, o <= data.count else { return nil }
            offs.append(o)
        }
        var times: [Int64]? = nil
        if v2 {
            let t = (0..<n).map { Int64(Self.readI64(data, offsetsEnd + $0 * 8)) }
            guard zip(t, t.dropFirst()).allSatisfy({ $0 < $1 }) else { return nil }
            times = t
        }
        self.data = data
        self.everySecs = every
        self.offsets = offs
        self.pts = times
        cache.countLimit = 48
    }

    var count: Int { offsets.count - 1 }

    /// The picture shown for `ms`: the one nearest in time (MCT2), else the one of its step.
    private func slot(_ ms: Int64) -> Int {
        guard let p = pts else { return max(0, min(count - 1, Int(ms / 1000) / everySecs)) }
        let us = ms * 1000
        var lo = 0, hi = p.count // first index with p[i] >= us
        while lo < hi {
            let mid = (lo + hi) / 2
            if p[mid] < us { lo = mid + 1 } else { hi = mid }
        }
        if lo == 0 { return 0 }
        if lo >= p.count { return p.count - 1 }
        return us - p[lo - 1] <= p[lo] - us ? lo - 1 : lo
    }

    /// Where a scrub showing the picture for `ms` should land: that picture's time in ms, rounded up so a
    /// keyframe seek lands on it. Nil when the strip doesn't know its pictures' times (MCT1).
    func landing(atMs ms: Int64) -> Int64? {
        guard let p = pts, !p.isEmpty else { return nil }
        let at = p[slot(ms)]
        // While pictures are still being made, one from nearby stands in: that is no place to land.
        guard abs(at - ms * 1000) <= Int64(everySecs) * 1_000_000 else { return nil }
        return (at + 999) / 1000
    }

    func image(atMs ms: Int64) -> NSImage? {
        guard count > 0 else { return nil }
        let idx = slot(ms)
        if let p = pts, abs(p[idx] - ms * 1000) > Self.farthest { return nil }
        let key = NSNumber(value: idx)
        if let hit = cache.object(forKey: key) { return hit }
        let start = offsets[idx], end = offsets[idx + 1]
        guard end > start else { return nil }
        guard let img = NSImage(data: data.subdata(in: start..<end)) else { return nil }
        cache.setObject(img, forKey: key)
        return img
    }

    private static func readI32(_ d: Data, _ at: Int) -> Int {
        Int(Int32(bigEndian: d.subdata(in: at..<(at + 4)).withUnsafeBytes { $0.load(as: Int32.self) }))
    }

    private static func readI64(_ d: Data, _ at: Int) -> Int {
        Int(Int64(bigEndian: d.subdata(in: at..<(at + 8)).withUnsafeBytes { $0.load(as: Int64.self) }))
    }
}
